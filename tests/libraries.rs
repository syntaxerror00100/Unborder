//! The program must not start with libraries that somebody has put next to it.
#![cfg(windows)]

use std::{collections::BTreeSet, fs, path::Path, process::Command};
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

#[test]
fn all_libraries_come_from_the_system() {
    // No messages on the screen if it does not start. The copy inherits this.
    unsafe {
        SetErrorMode(SEM_FAILCRITICALERRORS | SEM_NOGPFAULTERRORBOX | SEM_NOOPENFILEERRORBOX)
    };
    let program = Path::new(env!("CARGO_BIN_EXE_unborder"));
    let id = unborder::id::random_u64();
    let folder = std::env::temp_dir().join(format!("unborder-test-{id:x}"));
    let home = folder.join("home");
    fs::create_dir_all(&home).unwrap();
    // It ends right after it has started, because it believes that it is already running.
    let lock = fs::File::create(home.join("lock")).unwrap();
    lock.lock().unwrap();
    let copy = folder.join("copy.exe");
    fs::copy(program, &copy).unwrap();
    let starts = || {
        let mut command = Command::new(&copy);
        let command = command.arg("--background").env("UNBORDER_HOME", &home);
        command.status().unwrap().success()
    };
    assert!(starts(), "with nothing next to it");

    let names = libraries(&fs::read(program).unwrap());
    assert!(names.contains("winhttp.dll"), "{names:?}");
    let taken: Vec<_> = names
        .iter()
        .filter(|name| {
            let planted = folder.join(name);
            fs::write(&planted, "not a library").unwrap();
            let is_taken = !starts();
            fs::remove_file(planted).unwrap();
            is_taken
        })
        .collect();
    drop(lock);
    fs::remove_dir_all(folder).unwrap();
    let list = "assets/unborder.manifest";
    assert!(taken.is_empty(), "these have to be in {list}: {taken:?}");
}
