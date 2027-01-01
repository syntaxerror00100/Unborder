//! A small log file for troubleshooting. Never log keys, clipboard contents or typed text.

use crate::platform;
use std::{
    fs::{self, File},
    io::Write,
    path::{Path, PathBuf},
    sync::Mutex,
    time::SystemTime,
};

/// Devices that are not paired can cause entries, too, so this must not grow forever.
const MAX_BYTES: usize = 1 << 20;

static LOG: Mutex<Option<Log>> = Mutex::new(None);

struct Log {
    file: File,
    written: usize,
    dir: PathBuf,
}

impl Log {
    /// Starts a new file, keeping the previous one.
    fn new(dir: &Path) -> Option<Self> {
        let path = dir.join("unborder.log");
        let create = || {
            let _ = fs::rename(&path, dir.join("unborder.previous.log"));
            Ok(File::create(&path)?)
        };
        Some(Self {
            file: platform::with_normal_rights(create).ok()?,
            written: 0,
            dir: dir.to_owned(),
        })
    }

    fn write(&mut self, line: &str) {
        self.written += line.len();
        let _ = self.file.write_all(line.as_bytes());
    }
}

pub fn start(dir: &Path) {
    *LOG.lock().unwrap() = Log::new(dir);
}

pub fn write(line: std::fmt::Arguments) {
    let mut log = LOG.lock().unwrap();
    if let Some(full) = log.take_if(|log| log.written >= MAX_BYTES) {
        let dir = full.dir.clone();
        drop(full); // Files that are open cannot be renamed.
        *log = Log::new(&dir);
    }
    if let Some(log) = log.as_mut() {
        log.write(&format!("{} {line}\n", now_ms()));
    }
}

#[macro_export]
macro_rules! log {
    ($($arg:tt)*) => { $crate::log::write(format_args!($($arg)*)) };
}

/// Milliseconds since 1970.
pub fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as u64)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_log_does_not_grow_forever() {
        let dir = std::env::temp_dir().join(format!("unborder-test-{:x}", crate::id::random_u64()));
        fs::create_dir_all(&dir).unwrap();
        start(&dir);
        let line = "x".repeat(1000);
        for _ in 0..3 * MAX_BYTES / line.len() {
            write(format_args!("{line}"));
        }
        *LOG.lock().unwrap() = None;
        let sizes = ["unborder.log", "unborder.previous.log"]
            .map(|name| fs::metadata(dir.join(name)).unwrap().len() as usize);
        assert!(
            sizes.iter().all(|size| *size < MAX_BYTES + 2000),
            "{sizes:?}"
        );
        assert!(sizes[1] >= MAX_BYTES, "the previous one is kept");
        fs::remove_dir_all(dir).unwrap();
    }
}
