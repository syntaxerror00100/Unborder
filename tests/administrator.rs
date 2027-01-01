//! What other programs of the user cannot get done through Unborder while it runs as administrator.
//! They change what is in the user's profile, and here that is a link to somewhere else.
//!
//! Only somebody who has those rights can test this: `cargo test --test administrator -- --ignored`

mod common;

use common::Device;
use std::{fs, path::PathBuf, process::Command};
use unborder::{engine::Engine, id::random_u64, ipc, log, platform};

/// A folder that only administrators may change, and a link to it that any program could make.
struct Trap {
    target: PathBuf,
    link: PathBuf,
}

impl Trap {
    fn new() -> Self {
        assert!(platform::is_elevated(), "run this as administrator");
        let name = format!("unborder-test-{:x}", random_u64());
        let windows = std::env::var("SystemRoot").unwrap();
        let (target, link) = (
            PathBuf::from(windows).join(&name),
            std::env::temp_dir().join(&name),
        );
        fs::create_dir(&target).unwrap();
        let mut make = Command::new("cmd");
        make.args(["/c", "mklink", "/j"]).arg(&link).arg(&target);
        assert!(make.output().unwrap().status.success());
        Self { target, link }
    }

    fn assert_untouched(&self, what: &str) {
        let inside = fs::read_dir(&self.target).unwrap();
        let names: Vec<_> = inside.map(|f| f.unwrap().file_name()).collect();
        assert!(names.is_empty(), "{what} has written {names:?}");
    }
}

impl Drop for Trap {
    fn drop(&mut self) {
        let _ = fs::remove_dir(&self.link); // Only the link.
        let _ = fs::remove_dir_all(&self.target);
    }
}

#[test]
#[ignore = "only as administrator"]
fn settings_do_not_end_up_elsewhere() {
    let trap = Trap::new();
    // It starts without saving anything, as it does whenever that is not possible.
    let _ = Engine::start(&trap.link, platform::input::desktop(), None);
    trap.assert_untouched("starting");
}

#[test]
#[ignore = "only as administrator"]
fn the_log_does_not_end_up_elsewhere() {
    let trap = Trap::new();
    log::start(&trap.link);
    log::write(format_args!("something"));
    trap.assert_untouched("the log");
}

#[test]
#[ignore = "only as administrator"]
fn the_way_to_the_window_does_not_end_up_elsewhere() {
    let trap = Trap::new();
    let device = Device::start("alpha");
    assert!(ipc::serve(device.engine.clone(), &trap.link).is_err());
    trap.assert_untouched("the window");
}

#[test]
#[ignore = "only as administrator"]
fn nothing_is_deleted_elsewhere() {
    let trap = Trap::new();
    let precious = trap.target.join("paste").join("precious.txt");
    fs::create_dir(precious.parent().unwrap()).unwrap();
    fs::write(&precious, "keep me").unwrap();
    let _ = Engine::start(&trap.link, platform::input::desktop(), None);
    assert!(precious.exists());
}

/// The same rights have to be enough for everything else.
#[test]
#[ignore = "only as administrator"]
fn it_works_as_administrator() {
    let device = Device::start("alpha");
    ipc::serve(device.engine.clone(), &device.dir).unwrap();
    drop(ipc::connect(&device.dir).unwrap());
    let config = device.dir.join("config.json");
    platform::with_normal_rights(|| Ok(fs::write(&config, "it belongs to the user")?)).unwrap();
}
