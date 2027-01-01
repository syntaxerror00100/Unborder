//! The programs must not start with libraries that somebody has put next to them.
#![cfg(windows)]

use std::{
    collections::BTreeSet,
    fs::{self, File},
    path::PathBuf,
    process::Command,
};
use windows_sys::Win32::System::Diagnostics::Debug::{
    SEM_FAILCRITICALERRORS, SEM_NOGPFAULTERRORBOX, SEM_NOOPENFILEERRORBOX, SetErrorMode,
};

/// The names of all libraries in a program, and `sspicli.dll`, which one of them needs.
fn libraries(program: &[u8]) -> BTreeSet<String> {
    let texts = program.split(|c| !(c.is_ascii_alphanumeric() || b"-_.".contains(c)));
    let texts = texts.map(|text| String::from_utf8_lossy(text).to_lowercase());
    let names = texts.filter(|text| text.len() > 4 && text.ends_with(".dll"));
    names.chain(["sspicli.dll".into()]).collect()
}

/// A copy of a program in a folder of its own.
struct CopiedProgram {
    program: &'static str,
    folder: PathBuf,
    /// Unborder believes that it is already running because of this, and ends right away.
    lock: File,
    args: &'static [&'static str],
    /// How it ends by itself. If Windows does not start it, that is a large number instead.
    code: i32,
}

impl CopiedProgram {
    fn new(program: &'static str, args: &'static [&'static str], code: i32) -> Self {
        // No messages on the screen if it does not start. The copy inherits this.
        unsafe {
            SetErrorMode(SEM_FAILCRITICALERRORS | SEM_NOGPFAULTERRORBOX | SEM_NOOPENFILEERRORBOX)
        };
        let id = unborder::id::random_u64();
        let folder = std::env::temp_dir().join(format!("unborder-test-{id:x}"));
        fs::create_dir_all(folder.join("home")).unwrap();
        let lock = File::create(folder.join("home").join("lock")).unwrap();
        lock.lock().unwrap();
        fs::copy(program, folder.join("copy.exe")).unwrap();
        Self {
            program,
            folder,
            lock,
            args,
            code,
        }
    }

    fn starts(&self) -> bool {
        let mut command = Command::new(self.folder.join("copy.exe"));
        let command = command.args(self.args);
        let command = command.env("UNBORDER_HOME", self.folder.join("home"));
        command.status().unwrap().code() == Some(self.code)
    }

    /// `known` is one that it is linked to.
    fn assert_all_come_from_the_system(self, known: &str) {
        assert!(self.starts(), "with nothing next to it");
        let names = libraries(&fs::read(self.program).unwrap());
        assert!(names.contains(known), "{names:?}");
        let taken: Vec<_> = names
            .iter()
            .filter(|name| {
                let planted = self.folder.join(name);
                fs::write(&planted, "not a library").unwrap();
                let is_taken = !self.starts();
                fs::remove_file(planted).unwrap();
                is_taken
            })
            .collect();
        drop(self.lock);
        fs::remove_dir_all(self.folder).unwrap();
        let list = "assets/unborder.manifest";
        assert!(taken.is_empty(), "these have to be in {list}: {taken:?}");
    }
}

#[test]
fn all_libraries_come_from_the_system() {
    let program = env!("CARGO_BIN_EXE_unborder");
    CopiedProgram::new(program, &["--background"], 0)
        .assert_all_come_from_the_system("winhttp.dll");
}

/// It has the rights of the system later. Without them, it ends with an error.
#[test]
fn those_of_the_lock_screen_do_too() {
    let program = env!("CARGO_BIN_EXE_unborder-lock");
    CopiedProgram::new(program, &["--helper", "1"], 1)
        .assert_all_come_from_the_system("wtsapi32.dll");
}
