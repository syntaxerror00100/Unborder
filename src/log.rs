//! A small log file for troubleshooting. Never log keys, clipboard contents or typed text.

use std::{fs::File, io::Write, path::Path, sync::Mutex, time::SystemTime};

static FILE: Mutex<Option<File>> = Mutex::new(None);

/// Starts a new log, keeping the previous one.
pub fn start(dir: &Path) {
    let path = dir.join("unborder.log");
    let _ = std::fs::rename(&path, dir.join("unborder.previous.log"));
    *FILE.lock().unwrap() = File::create(path).ok();
}

pub fn write(line: std::fmt::Arguments) {
    if let Some(file) = FILE.lock().unwrap().as_mut() {
        let _ = writeln!(file, "{} {line}", now_ms());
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
