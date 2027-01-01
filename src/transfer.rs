//! Sending and receiving files and large clipboard contents over a bulk link.

use crate::{platform, proto::Bulk};
use anyhow::{Context, Result, anyhow, bail, ensure};
use std::{
    collections::HashMap,
    fs::{self, File},
    io::{self, ErrorKind, Read, Write},
    iter,
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU64, Ordering::Relaxed},
        mpsc::SyncSender,
    },
    time::{Duration, SystemTime},
};

const CHUNK: usize = 60 * 1024;
/// How many folders can be inside each other. Nobody needs more, and each one makes everything
/// in it take longer.
const MAX_DEPTH: usize = 100;
/// How many files and folders can be next to each other at the top.
const MAX_TOPS: usize = 10_000;
/// How many numbers are tried for a name that is taken.
const MAX_NAMES: usize = 10_000;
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

    fn go_on(&self) -> Result<()> {
        ensure!(!self.stopped.load(Relaxed), "stopped");
        Ok(())
    }

    fn advance(&self, bytes: usize) -> Result<()> {
        self.go_on()?;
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
            plan.add(path, name.to_string(), 0)?;
        }
        let first = paths.first().context("nothing to send")?;
        let first = first.file_name().unwrap_or_default().to_string_lossy();
        plan.label = match paths.len() {
            1 => first.to_string(),
            n => format!("{first} and {} more", n - 1),
        };
        Ok(plan)
    }

    fn add(&mut self, source: &Path, path: String, depth: usize) -> Result<()> {
        ensure!(depth <= MAX_DEPTH, "too many folders inside each other");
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
                    depth + 1,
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
    /// Top-level folders as sent, and where they ended up.
    folders: HashMap<String, PathBuf>,
    /// Everything that has arrived at the top level.
    tops: Vec<PathBuf>,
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
            folders: HashMap::new(),
            tops: vec![],
        }
    }

    /// Whether at least some of the files or folders are there.
    pub fn has_files(&self) -> bool {
        !self.tops.is_empty()
    }

    pub fn folder(&mut self, path: &str) -> Result<()> {
        self.progress.go_on()?;
        let names = safe_path(path)?;
        if let [top] = &names[..] {
            // Two that are called the same can come from different places.
            self.claim_folder(top)?;
            return Ok(());
        }
        Ok(fs::create_dir_all(self.place(names)?)?)
    }

    pub fn file(&mut self, path: &str, size: u64, modified: u64) -> Result<()> {
        self.progress.go_on()?;
        ensure!(self.open.is_none(), "a file is still open");
        ensure!(self.tops.len() < MAX_TOPS, "too many items");
        let path = self.place(safe_path(path)?)?;
        fs::create_dir_all(path.parent().context("no parent folder")?)?;
        let (path, part, file) = create_part(&path)?;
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

    /// If it ends too early, `has_files` still tells whether some are there.
    pub fn finish(&mut self) -> Result<Received> {
        ensure!(self.open.is_none(), "ended in the middle of a file");
        if self.tops.is_empty() {
            return Ok(Received::Bytes(std::mem::take(&mut self.memory)));
        }
        let mut files = std::mem::take(&mut self.tops);
        files.sort();
        Ok(Received::Files(files))
    }

    fn finish_file_if_complete(&mut self) -> Result<()> {
        let Some(open) = self.open.take_if(|open| open.left == 0) else {
            return Ok(());
        };
        platform::mark_as_received(&open.part, &open.path);
        // The other device can send any number, also one that is not a date.
        let modified = Duration::from_secs(open.modified);
        if let Some(modified) = SystemTime::UNIX_EPOCH.checked_add(modified)
            && open.modified > 0
        {
            let _ = open.file.set_modified(modified);
        }
        drop(open.file);
        let path = move_to_unused(&open.part, &open.path)
            .inspect_err(|_| drop(fs::remove_file(&open.part)))?;
        if path.parent() == Some(&self.root) {
            self.tops.push(path);
        }
        Ok(())
    }

    /// Where something goes, below our folder.
    fn place(&mut self, names: Vec<String>) -> Result<PathBuf> {
        let (top, rest) = names.split_first().context("empty path")?;
        if rest.is_empty() {
            return Ok(self.root.join(top));
        }
        let folder = match self.folders.get(top) {
            Some(folder) => folder.clone(),
            None => self.claim_folder(top)?,
        };
        Ok(rest.iter().fold(folder, |path, name| path.join(name)))
    }

    /// Makes a new folder at the top level that nobody else puts anything into.
    fn claim_folder(&mut self, name: &str) -> Result<PathBuf> {
        ensure!(self.tops.len() < MAX_TOPS, "too many items");
        fs::create_dir_all(&self.root)?;
        let path = first_unused(&self.root.join(name), |path| fs::create_dir(path))?.0;
        self.folders.insert(name.to_owned(), path.clone());
        self.tops.push(path.clone());
        Ok(path)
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

/// The harmless names of folders, and of what is in the last one.
fn safe_path(path: &str) -> Result<Vec<String>> {
    let names: Vec<String> = path.split('/').take(MAX_DEPTH + 2).map(safe_name).collect();
    let is_deep = names.len() > MAX_DEPTH + 1;
    ensure!(!is_deep, "too many folders inside each other");
    Ok(names)
}

/// Existing files are never overwritten: the name gets a number instead. Whether one is free only
/// shows when `claim` takes it. If somebody looked first, another transfer or program could take
/// it right after that.
fn first_unused<T>(path: &Path, claim: impl Fn(&Path) -> io::Result<T>) -> Result<(PathBuf, T)> {
    let name = path.file_name().context("no name")?.to_string_lossy();
    let (stem, extension) = match name.rsplit_once('.') {
        Some((stem, ext)) if !stem.is_empty() => (stem, format!(".{ext}")),
        _ => (&*name, String::new()),
    };
    let numbered = |n| path.with_file_name(format!("{stem} ({n}){extension}"));
    for path in iter::once(path.to_owned()).chain((2..MAX_NAMES).map(numbered)) {
        match claim(&path) {
            Ok(claimed) => return Ok((path, claimed)),
            Err(e) if e.kind() == ErrorKind::AlreadyExists => {}
            Err(e) => return Err(e).with_context(|| format!("creating {}", path.display())),
        }
    }
    bail!("too many files with the same name")
}

/// Creates the file that everything is written to until it is complete, so that a half-received
/// one is never mistaken for a whole one.
fn create_part(path: &Path) -> Result<(PathBuf, PathBuf, File)> {
    let part_of = |path: &Path| {
        let mut part = path.to_owned().into_os_string();
        part.push(".unborder-part");
        PathBuf::from(part)
    };
    let (path, file) = first_unused(path, |path| {
        if path.exists() {
            return Err(ErrorKind::AlreadyExists.into());
        }
        File::create_new(part_of(path))
    })?;
    let part = part_of(&path);
    Ok((path, part, file))
}

/// Gives a complete file its name, or a similar one if that has been taken since. Returns it.
fn move_to_unused(part: &Path, path: &Path) -> Result<PathBuf> {
    // Moving replaces whatever is there, so there has to be something that is ours.
    let (path, empty) = first_unused(path, |path| File::create_new(path))?;
    drop(empty);
    fs::rename(part, &path).inspect_err(|_| drop(fs::remove_file(&path)))?;
    Ok(path)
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
            let resolved = incoming.place(safe_path(path).unwrap()).unwrap();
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

    fn receive(incoming: &mut Incoming, path: &str, content: &[u8]) {
        incoming.file(path, content.len() as u64, 0).unwrap();
        if !content.is_empty() {
            incoming.data(content).unwrap();
        }
    }

    #[test]
    fn a_name_that_is_taken_meanwhile_gets_a_number() {
        let root = temp_dir();
        let new = || Incoming::new(Progress::new(1, String::new(), 1000), root.clone(), 0);
        let (mut a, mut b) = (new(), new());
        a.file("report.txt", 6, 0).unwrap();
        receive(&mut b, "report.txt", b"from b");
        // The user saves something under this name while it is on its way.
        fs::write(root.join("report.txt"), b"my own").unwrap();
        a.data(b"from a").unwrap();
        let mut texts: Vec<_> = fs::read_dir(&root)
            .unwrap()
            .map(|entry| fs::read_to_string(entry.unwrap().path()).unwrap())
            .collect();
        texts.sort();
        assert_eq!(texts, ["from a", "from b", "my own"]);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn things_that_are_called_the_same_do_not_mix() {
        let root = temp_dir();
        let new = || Incoming::new(Progress::new(1, String::new(), 1000), root.clone(), 0);
        let (mut a, mut b) = (new(), new());
        for incoming in [&mut a, &mut b] {
            incoming.folder("photos").unwrap();
        }
        receive(&mut a, "photos/1.jpg", b"a");
        receive(&mut b, "photos/1.jpg", b"b");
        // Two folders and two files from different places, in one transfer.
        a.folder("photos").unwrap();
        receive(&mut a, "photos/1.jpg", b"c");
        receive(&mut a, "note", b"d");
        receive(&mut a, "note", b"e");
        // These are different names only over there.
        receive(&mut a, "photos/a:b", b"f");
        receive(&mut a, "photos/A_B", b"g");
        for (path, content) in [
            ("photos/1.jpg", "a"),
            ("photos (2)/1.jpg", "b"),
            ("photos (3)/1.jpg", "c"),
            ("note", "d"),
            ("note (2)", "e"),
            ("photos (3)/a_b", "f"),
            ("photos (3)/A_B (2)", "g"),
        ] {
            assert_eq!(fs::read_to_string(root.join(path)).unwrap(), content);
        }
        let expected = ["note", "note (2)", "photos", "photos (3)"];
        let expected = expected.map(|name| root.join(name)).to_vec();
        assert_eq!(a.finish().unwrap(), Received::Files(expected));
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn any_date_is_fine() {
        let root = temp_dir();
        let mut incoming = Incoming::new(Progress::new(1, String::new(), 0), root.clone(), 0);
        incoming.file("a.txt", 0, u64::MAX).unwrap();
        incoming.file("b.txt", 0, 1_000_000_000).unwrap();
        let modified = fs::metadata(root.join("b.txt")).unwrap().modified();
        let since = modified.unwrap().duration_since(SystemTime::UNIX_EPOCH);
        assert_eq!(since.unwrap().as_secs(), 1_000_000_000);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn folders_cannot_be_too_deep() {
        let root = temp_dir();
        let deep = |levels| vec!["a"; levels].join("/");
        let mut incoming = Incoming::new(Progress::new(1, String::new(), 0), root.clone(), 0);
        incoming.folder(&deep(MAX_DEPTH + 1)).unwrap();
        assert!(incoming.folder(&deep(MAX_DEPTH + 2)).is_err());
        assert!(incoming.folder(&deep(60_000)).is_err());

        let plan = Plan::new(&[root.join("a")]).unwrap();
        assert_eq!(plan.items.len(), MAX_DEPTH + 1);
        fs::create_dir(root.join(deep(MAX_DEPTH + 1)).join("a")).unwrap();
        assert!(Plan::new(&[root.join("a")]).is_err());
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

    /// Some files can be there already, and the user has to know.
    #[test]
    fn what_ends_too_early_still_has_its_files() {
        let root = temp_dir();
        let progress = Progress::new(1, String::new(), 10);
        let mut incoming = Incoming::new(progress, root.clone(), 0);
        incoming.file("whole.txt", 3, 0).unwrap();
        incoming.data(b"abc").unwrap();
        incoming.file("half.txt", 3, 0).unwrap();
        assert!(incoming.finish().is_err());
        assert!(incoming.has_files());
        fs::remove_dir_all(root).unwrap();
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
