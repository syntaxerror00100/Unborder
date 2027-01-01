//! The programs must not start with libraries that somebody has put next to them, or in a folder that
//! they claim to be that of Windows.
#![cfg(windows)]

use std::{
    collections::BTreeSet,
    fs::{self, File},
    path::{Path, PathBuf},
    process::Command,
};
use windows_sys::Win32::System::Diagnostics::Debug::{
    SEM_FAILCRITICALERRORS, SEM_NOGPFAULTERRORBOX, SEM_NOOPENFILEERRORBOX, SetErrorMode,
};

/// The names of all libraries in a program, and of all that the system has. Those that it starts with
/// need some of them.
fn libraries(program: &[u8]) -> BTreeSet<String> {
    let texts = program.split(|c| !(c.is_ascii_alphanumeric() || b"-_.".contains(c)));
    let texts = texts.map(|text| String::from_utf8_lossy(text).to_lowercase());
    let names = texts.filter(|text| text.len() > 4 && text.ends_with(".dll"));
    let system = Path::new(&std::env::var("SystemRoot").unwrap()).join("System32");
    let files = fs::read_dir(system).unwrap().flatten();
    let files = files.map(|file| file.file_name().to_string_lossy().to_lowercase());
    names
        .chain(files.filter(|name| name.ends_with(".dll")))
        .collect()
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
        self.starts_with(|command| command)
    }

    fn starts_with(&self, change: impl Fn(&mut Command) -> &mut Command) -> bool {
        let mut command = Command::new(self.folder.join("copy.exe"));
        let command = command.args(self.args);
        let command = command.env("UNBORDER_HOME", self.folder.join("home"));
        change(command).status().unwrap().code() == Some(self.code)
    }

    /// Whether it starts with false libraries next to it.
    fn starts_next_to(&self, names: &[String]) -> bool {
        let plant = |name| fs::write(self.folder.join(name), "not a library").unwrap();
        names.iter().for_each(plant);
        let starts = self.starts();
        let remove = |name| fs::remove_file(self.folder.join(name)).unwrap();
        names.iter().for_each(remove);
        starts
    }

    fn assert_all_come_from_the_system(self) {
        assert!(self.starts(), "with nothing next to it");
        let names: Vec<_> = libraries(&fs::read(self.program).unwrap())
            .into_iter()
            .collect();
        assert!(names.len() > 1000, "{names:?}");

        // Programs of the user decide about these variables, also for a program that the system
        // starts as administrator.
        let made_up = self.folder.join("made up");
        let system = made_up.join("system32");
        fs::create_dir_all(&system).unwrap();
        for name in &names {
            fs::write(system.join(name), "not a library").unwrap();
        }
        let is_fine = self.starts_with(|command| {
            let command = command.env("SystemRoot", &made_up).env("windir", &made_up);
            command.env("PATH", &system)
        });
        assert!(
            is_fine,
            "with another folder that is said to be that of Windows"
        );

        let mut taken = &names[..];
        let are_fine = self.starts_next_to(taken);
        while !are_fine && taken.len() > 1 {
            let (one, other) = taken.split_at(taken.len() / 2);
            taken = if self.starts_next_to(one) { other } else { one };
        }
        assert!(are_fine, "this one does not: {taken:?}");
        drop(self.lock);
        fs::remove_dir_all(self.folder).unwrap();
    }
}

#[test]
fn all_libraries_come_from_the_system() {
    let program = env!("CARGO_BIN_EXE_unborder");
    CopiedProgram::new(program, &["--background"], 0).assert_all_come_from_the_system();
}

/// It has the rights of the system later. Without them, it ends with an error.
#[test]
fn those_of_the_lock_screen_do_too() {
    let program = env!("CARGO_BIN_EXE_unborder-lock");
    CopiedProgram::new(program, &["--helper", "1"], 1).assert_all_come_from_the_system();
}
