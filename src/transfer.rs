//! Sending and receiving files and large clipboard contents over a bulk link.

use crate::proto::Bulk;
use anyhow::{Context, Result, anyhow, bail, ensure};
use std::{
    collections::HashMap,
    fs::{self, File},
    io::{Read, Write},
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU64, Ordering::Relaxed},
        mpsc::SyncSender,
    },
    time::{Duration, SystemTime},
};

const CHUNK: usize = 60 * 1024;
/// Largest clipboard item kept in memory.
pub const MAX_IN_MEMORY: u64 = 256 * 1024 * 1024;

/// Live progress of one transfer, shared with the window.
#[derive(Debug)]
pub struct Progress {
    pub id: u64,
    pub label: String,
    pub total: u64,
    pub done: AtomicU64,
    pub stopped: AtomicBool,
}

impl Progress {
    pub fn new(id: u64, label: String, total: u64) -> Arc<Self> {
        Arc::new(Self {
            id,
            label,
            total,
            done: 0.into(),
            stopped: false.into(),
        })
    }

    fn advance(&self, bytes: usize) -> Result<()> {
        ensure!(!self.stopped.load(Relaxed), "stopped");
        let done = self.done.fetch_add(bytes as u64, Relaxed) + bytes as u64;
        ensure!(done <= self.total, "more data than announced");
        Ok(())
    }
}

// ---------------------------------------------------------------------------------------
// Sending

enum Item {
    Folder(String),
    File {
        source: PathBuf,
        path: String,
        size: u64,
        modified: u64,
    },
}

/// Everything to be sent, worked out up front so progress is accurate.
pub struct Plan {
    items: Vec<Item>,
    pub label: String,
    pub total: u64,
}

impl Plan {
    pub fn new(paths: &[PathBuf]) -> Result<Self> {
        let mut plan = Plan {
            items: vec![],
            label: String::new(),
            total: 0,
        };
        for path in paths {
            let name = path
                .file_name()
                .context("not a file or folder")?
                .to_string_lossy();
            plan.add(path, name.to_string())?;
        }
        let first = paths.first().context("nothing to send")?;
        let first = first.file_name().unwrap_or_default().to_string_lossy();
        plan.label = match paths.len() {
            1 => first.to_string(),
            n => format!("{first} and {} more", n - 1),
        };
        Ok(plan)
    }

    fn add(&mut self, source: &Path, path: String) -> Result<()> {
        let meta = fs::symlink_metadata(source).with_context(|| format!("reading {path}"))?;
        if meta.is_symlink() {
            return Ok(()); // A link could point anywhere, including back at its own folder.
        }
        if meta.is_dir() {
            self.items.push(Item::Folder(path.clone()));
            for entry in fs::read_dir(source)? {
                let entry = entry?;
                self.add(
                    &entry.path(),
                    format!("{path}/{}", entry.file_name().to_string_lossy()),
                )?;
            }
        } else {
            let modified = meta
                .modified()
                .ok()
                .and_then(|t| t.duration_since(SystemTime::UNIX_EPOCH).ok())
                .map_or(0, |d| d.as_secs());
            self.total += meta.len();
            let source = source.to_owned();
            self.items.push(Item::File {
                source,
                path,
                size: meta.len(),
                modified,
            });
        }
        Ok(())
    }
}

/// The queue to the bulk link is short, so this blocks when the network is busy and
/// several transfers take turns.
pub fn send_files(plan: Plan, progress: &Progress, out: &SyncSender<Bulk>) -> Result<()> {
    let id = progress.id;
    send(
        out,
        Bulk::Start {
            id,
            label: plan.label,
            total: plan.total,
        },
    )?;
    let mut buf = vec![0; CHUNK];
    for item in plan.items {
        match item {
            Item::Folder(path) => send(out, Bulk::Folder { id, path })?,
            Item::File {
                source,
                path,
                size,
                modified,
            } => {
                let mut file = File::open(&source).with_context(|| format!("opening {path}"))?;
                send(
                    out,
                    Bulk::File {
                        id,
                        path,
                        size,
                        modified,
                    },
                )?;
                let mut left = size;
                while left > 0 {
                    let want = buf.len().min(left as usize);
                    let n = file.read(&mut buf[..want])?;
                    ensure!(n > 0, "a file became shorter while it was being sent");
                    progress.advance(n)?;
                    send(
                        out,
                        Bulk::Data {
                            id,
                            bytes: buf[..n].to_vec(),
                        },
                    )?;
                    left -= n as u64;
                }
            }
        }
    }
    send(out, Bulk::Done { id })
}

pub fn send_bytes(id: u64, bytes: &[u8], out: &SyncSender<Bulk>) -> Result<()> {
    send(
        out,
        Bulk::Start {
            id,
            label: String::new(),
            total: bytes.len() as u64,
        },
    )?;
    for chunk in bytes.chunks(CHUNK) {
        send(
            out,
            Bulk::Data {
                id,
                bytes: chunk.to_vec(),
            },
        )?;
    }
    send(out, Bulk::Done { id })
}

fn send(out: &SyncSender<Bulk>, message: Bulk) -> Result<()> {
    out.send(message)
        .map_err(|_| anyhow!("the connection was lost"))
}

// ---------------------------------------------------------------------------------------
// Receiving

/// What arrived: clipboard bytes, or the top-level files and folders.
#[derive(Debug, PartialEq)]
pub enum Received {
    Bytes(Vec<u8>),
    Files(Vec<PathBuf>),
}

pub struct Incoming {
    pub progress: Arc<Progress>,
    root: PathBuf,
    memory: Vec<u8>,
    memory_limit: u64,
    open: Option<OpenFile>,
    /// Top-level names as sent, and where they ended up.
    tops: HashMap<String, PathBuf>,
}

struct OpenFile {
    file: File,
    part: PathBuf,
    path: PathBuf,
    left: u64,
    modified: u64,
}

impl Incoming {
    /// `memory_limit` is how much may arrive that is not a file.
    pub fn new(progress: Arc<Progress>, root: PathBuf, memory_limit: u64) -> Self {
        Self {
            progress,
            root,
            memory: vec![],
            memory_limit,
            open: None,
            tops: HashMap::new(),
        }
    }

    pub fn folder(&mut self, path: &str) -> Result<()> {
        let path = self.resolve(path)?;
        Ok(fs::create_dir_all(path)?)
    }

    pub fn file(&mut self, path: &str, size: u64, modified: u64) -> Result<()> {
        ensure!(self.open.is_none(), "a file is still open");
        let path = self.resolve(path)?;
        fs::create_dir_all(path.parent().context("no parent folder")?)?;
        // Written under another name until complete, so a half-received file is never
        // mistaken for a whole one.
        let mut part = path.clone().into_os_string();
        part.push(".unborder-part");
        let part = PathBuf::from(part);
        let file = File::create(&part).with_context(|| format!("creating {}", path.display()))?;
        self.open = Some(OpenFile {
            file,
            part,
            path,
            left: size,
            modified,
        });
        self.finish_file_if_complete()
    }

    pub fn data(&mut self, bytes: &[u8]) -> Result<()> {
        self.progress.advance(bytes.len())?;
        let Some(open) = &mut self.open else {
            ensure!(self.tops.is_empty(), "data without a file");
            ensure!(
                (self.memory.len() + bytes.len()) as u64 <= self.memory_limit,
                "too large"
            );
            self.memory.extend_from_slice(bytes);
            return Ok(());
        };
        ensure!(bytes.len() as u64 <= open.left, "more data than announced");
        open.file.write_all(bytes)?;
        open.left -= bytes.len() as u64;
        self.finish_file_if_complete()
    }

    pub fn finish(mut self) -> Result<Received> {
        ensure!(self.open.is_none(), "ended in the middle of a file");
        if self.tops.is_empty() {
            return Ok(Received::Bytes(std::mem::take(&mut self.memory)));
        }
        let mut files: Vec<_> = std::mem::take(&mut self.tops).into_values().collect();
        files.sort();
        Ok(Received::Files(files))
    }

    fn finish_file_if_complete(&mut self) -> Result<()> {
        if self.open.as_ref().is_some_and(|o| o.left == 0) {
            let OpenFile {
                file,
                part,
                path,
                modified,
                ..
            } = self.open.take().expect("checked");
            if modified > 0 {
                let _ = file.set_modified(SystemTime::UNIX_EPOCH + Duration::from_secs(modified));
            }
            drop(file);
            fs::rename(part, path)?;
        }
        Ok(())
    }

    /// Turns a received path into a safe one below our folder. Existing files are never
    /// overwritten: the top-level name gets a number instead.
    fn resolve(&mut self, path: &str) -> Result<PathBuf> {
        let mut parts = path.split('/').map(safe_name);
        let top = parts.next().context("empty path")?;
        let top = match self.tops.get(&top) {
            Some(path) => path.clone(),
            None => {
                if self.tops.len() >= 10_000 {
                    bail!("too many items");
                }
                let path = unused_path(&self.root, &top);
                self.tops.insert(top, path.clone());
                path
            }
        };
        Ok(parts.fold(top, |path, part| path.join(part)))
    }
}

impl Drop for Incoming {
    fn drop(&mut self) {
        if let Some(OpenFile { file, part, .. }) = self.open.take() {
            drop(file);
            let _ = fs::remove_file(part);
        }
    }
}

/// Makes one path component harmless on every platform. Names come from another device, so
/// this is what keeps a transfer inside its folder.
fn safe_name(name: &str) -> String {
    let name: String = name
        .chars()
        .map(|c| {
            if c.is_control() || r#"\/:*?"<>|"#.contains(c) {
                '_'
            } else {
                c
            }
        })
        .collect();
    let name = name.trim_end_matches(['.', ' ']);
    let stem = name
        .split('.')
        .next()
        .unwrap_or_default()
        .trim_end()
        .to_ascii_uppercase();
    let is_port = |prefix| {
        stem.strip_prefix(prefix)
            .is_some_and(|n: &str| n.chars().count() == 1 && n != "0")
    };
    let reserved = matches!(
        stem.as_str(),
        "" | "CON" | "PRN" | "AUX" | "NUL" | "CONIN$" | "CONOUT$"
    ) || is_port("COM")
        || is_port("LPT");
    if reserved {
        format!("_{name}")
    } else {
        name.to_owned()
    }
}

fn unused_path(root: &Path, name: &str) -> PathBuf {
    let path = root.join(name);
    if !path.exists() {
        return path;
    }
    let (stem, extension) = match name.rsplit_once('.') {
        Some((stem, ext)) if !stem.is_empty() => (stem, format!(".{ext}")),
        _ => (name, String::new()),
    };
    (2..)
        .map(|n| root.join(format!("{stem} ({n}){extension}")))
        .find(|p| !p.exists())
        .expect("some number is free")
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::mpsc::sync_channel;

    fn temp_dir() -> PathBuf {
        let dir = std::env::temp_dir().join(format!("unborder-test-{:x}", crate::id::random_u64()));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn apply(incoming: &mut Incoming, message: Bulk) -> Result<bool> {
        match message {
            Bulk::Folder { path, .. } => incoming.folder(&path)?,
            Bulk::File {
                path,
                size,
                modified,
                ..
            } => incoming.file(&path, size, modified)?,
            Bulk::Data { bytes, .. } => incoming.data(&bytes)?,
            Bulk::Done { .. } => return Ok(true),
            _ => {}
        }
        Ok(false)
    }

    #[test]
    fn folders_arrive_intact_and_nothing_is_overwritten() {
        let (from, to) = (temp_dir(), temp_dir());
        fs::create_dir_all(from.join("trip/empty")).unwrap();
        fs::write(from.join("trip/big.bin"), vec![7u8; 200_000]).unwrap();
        fs::write(from.join("trip/none.txt"), b"").unwrap();
        fs::create_dir_all(to.join("trip")).unwrap();

        let plan = Plan::new(&[from.join("trip")]).unwrap();
        assert_eq!((plan.total, plan.label.as_str()), (200_000, "trip"));
        let (tx, rx) = sync_channel(1000);
        send_files(plan, &Progress::new(1, String::new(), 200_000), &tx).unwrap();

        let progress = Progress::new(1, String::new(), 200_000);
        let mut incoming = Incoming::new(progress.clone(), to.clone(), 0);
        while !apply(&mut incoming, rx.recv().unwrap()).unwrap() {}
        assert_eq!(
            incoming.finish().unwrap(),
            Received::Files(vec![to.join("trip (2)")])
        );
        assert_eq!(
            fs::read(to.join("trip (2)/big.bin")).unwrap(),
            vec![7u8; 200_000]
        );
        assert!(to.join("trip (2)/none.txt").exists());
        assert!(to.join("trip (2)/empty").is_dir());
        assert_eq!(progress.done.load(Relaxed), 200_000);
        fs::remove_dir_all(from).unwrap();
        fs::remove_dir_all(to).unwrap();
    }

    #[test]
    fn hostile_paths_stay_inside_the_folder() {
        let root = temp_dir();
        let hostile = [
            "../../evil.txt",
            "..\\..\\evil.txt",
            "C:\\Windows\\evil.txt",
            "/etc/passwd",
            "a/../../../evil.txt",
            "\\\\server\\share\\evil",
            "file.txt:stream",
            "...",
            "",
        ];
        let mut incoming = Incoming::new(Progress::new(1, String::new(), 0), root.clone(), 0);
        for path in hostile {
            let resolved = incoming.resolve(path).unwrap();
            let rest = resolved.strip_prefix(&root).expect(path);
            assert!(
                rest.components()
                    .all(|c| matches!(c, std::path::Component::Normal(_))),
                "{path} became {resolved:?}"
            );
            assert!(!rest.to_string_lossy().contains(':'));
        }
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn device_names_are_defused() {
        for name in ["CON", "nul.txt", "COM1", "lpt9.log", "aux .txt"] {
            assert!(safe_name(name).starts_with('_'), "{name}");
        }
        assert_eq!(safe_name("console.txt"), "console.txt");
        assert_eq!(safe_name("résumé (1).pdf"), "résumé (1).pdf");
    }

    #[test]
    fn memory_is_limited() {
        let incoming = |limit| {
            let progress = Progress::new(1, String::new(), 10);
            Incoming::new(progress, temp_dir(), limit)
        };
        assert!(incoming(0).data(b"x").is_err(), "nobody asked for this");
        let mut paste = incoming(4);
        paste.data(b"1234").unwrap();
        assert!(paste.data(b"5").is_err());
    }

    #[test]
    fn lying_about_sizes_is_refused_and_leaves_nothing_behind() {
        let root = temp_dir();
        let mut incoming = Incoming::new(Progress::new(1, String::new(), 10), root.clone(), 0);
        incoming.file("a.txt", 5, 0).unwrap();
        assert!(incoming.data(&[0; 6]).is_err());
        drop(incoming);
        assert_eq!(fs::read_dir(&root).unwrap().count(), 0);

        let mut incoming = Incoming::new(Progress::new(1, String::new(), 10), root.clone(), 0);
        assert!(incoming.data(&[0; 11]).is_err());
        fs::remove_dir_all(root).unwrap();
    }
}
