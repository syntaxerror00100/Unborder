//! The window, and what it has to know to reach the background process.
#![cfg(windows)]

mod common;

use common::Device;
use serde_json::json;
use std::{
    fs,
    io::{Read, Write},
    net::TcpListener,
    os::windows::{ffi::OsStrExt, fs::OpenOptionsExt},
    path::Path,
    process::{Child, Command},
    ptr::{null, null_mut},
    slice, thread,
    time::{Duration, Instant},
};
use unborder::ipc::{self, PairingView, ToWindow, View};
use windows_sys::Win32::{
    Foundation::{HWND, LocalFree},
    Security::{
        Authorization::{
            ConvertSecurityDescriptorToStringSecurityDescriptorW, GetNamedSecurityInfoW,
            SDDL_REVISION_1, SE_FILE_OBJECT,
        },
        DACL_SECURITY_INFORMATION,
    },
    UI::WindowsAndMessaging::{
        FindWindowExW, GWL_EXSTYLE, GetForegroundWindow, GetWindowLongPtrW,
        GetWindowThreadProcessId, IsIconic, IsWindowVisible, SW_MINIMIZE, ShowWindow,
        WS_EX_TOPMOST,
    },
};

struct Opened(Child);

impl Drop for Opened {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

impl Opened {
    fn window(&self) -> Option<HWND> {
        let title = concat!("Unborder ", env!("CARGO_PKG_VERSION"), "\0");
        let title: Vec<u16> = title.encode_utf16().collect();
        let mut window = null_mut();
        loop {
            window = unsafe { FindWindowExW(null_mut(), window, null(), title.as_ptr()) };
            let mut process = 0;
            unsafe { GetWindowThreadProcessId(window, &mut process) };
            let is_it = process == self.0.id() && unsafe { IsWindowVisible(window) } != 0;
            if window.is_null() || is_it {
                return (!window.is_null()).then_some(window);
            }
        }
    }
}

fn soon(what: &str, is_true: impl Fn() -> bool) {
    let start = Instant::now();
    while !is_true() {
        assert!(start.elapsed() < Duration::from_secs(10), "{what}");
        thread::sleep(Duration::from_millis(20));
    }
}

/// Who may do what with a file, in the notation of the system.
fn rights_of(file: &Path) -> String {
    let name: Vec<u16> = file.as_os_str().encode_wide().chain([0]).collect();
    let (mut descriptor, mut text, mut len) = (null_mut(), null_mut(), 0);
    unsafe {
        let (what, none) = (DACL_SECURITY_INFORMATION, null_mut());
        let (owner, group) = (null_mut(), null_mut());
        let error = GetNamedSecurityInfoW(
            name.as_ptr(),
            SE_FILE_OBJECT,
            what,
            owner,
            group,
            null_mut(),
            none,
            &mut descriptor,
        );
        assert_eq!(error, 0);
        let done = ConvertSecurityDescriptorToStringSecurityDescriptorW(
            descriptor,
            SDDL_REVISION_1,
            what,
            &mut text,
            &mut len,
        );
        assert_ne!(done, 0);
        let rights = String::from_utf16_lossy(slice::from_raw_parts(text, len as usize));
        LocalFree(text.cast());
        LocalFree(descriptor);
        rights.trim_end_matches('\0').into()
    }
}

/// Whoever can read this file can do everything that the window can. Folders in the profile may be
/// open to other accounts, for example to those that other programs have made for themselves.
#[test]
fn nobody_else_can_read_how_to_reach_the_background_process() {
    let device = Device::start("alpha");
    let file = device.dir.join("window.json");
    // What was there before may be open to others.
    fs::write(&file, "old").unwrap();
    for _ in 0..2 {
        ipc::serve(device.engine.clone(), &device.dir).unwrap();
        // The owner, the system and administrators. Nothing comes from the folder.
        assert_eq!(rights_of(&file), "D:P(A;;FA;;;OW)(A;;FA;;;SY)(A;;FA;;;BA)");
        ipc::connect(&device.dir).unwrap();
    }
}

/// A backup program, for example.
#[test]
fn another_program_can_have_that_file_open_for_a_moment() {
    let device = Device::start("alpha");
    let file = device.dir.join("window.json");
    fs::write(&file, "old").unwrap();
    let (read, write) = (1, 2);
    let mut open = fs::OpenOptions::new();
    let open = open.read(true).share_mode(read | write).open(&file);
    let open = open.unwrap();
    let close = thread::spawn(move || {
        thread::sleep(Duration::from_millis(500));
        drop(open);
    });
    ipc::serve(device.engine.clone(), &device.dir).unwrap();
    close.join().unwrap();
}

/// What the user is writing at that moment must go on where it was.
#[test]
#[ignore = "shows a window for a few seconds"]
fn a_request_is_seen_but_does_not_take_the_keyboard() {
    // Opened by the request, and by the user before.
    for is_asked in [true, false] {
        ask_in_a_window(is_asked);
    }
}

fn ask_in_a_window(is_asked: bool) {
    let dir = std::env::temp_dir().join(format!("unborder-{:x}", unborder::id::random_u64()));
    fs::create_dir_all(&dir).unwrap();
    let background = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = background.local_addr().unwrap().port();
    let endpoint = json!({ "port": port, "token": "secret" });
    fs::write(dir.join("window.json"), endpoint.to_string()).unwrap();

    let before = unsafe { GetForegroundWindow() };
    let has_keyboard = |window| unsafe { GetForegroundWindow() == window };
    let program = env!("CARGO_BIN_EXE_unborder");
    let opened = Command::new(program).env("UNBORDER_HOME", &dir).spawn();
    let opened = Opened(opened.unwrap());
    let (mut connection, _) = background.accept().unwrap();
    let mut token = [0; 6];
    connection.read_exact(&mut token).unwrap();
    let mut say = |message: ToWindow| {
        let mut line = serde_json::to_vec(&message).unwrap();
        line.push(b'\n');
        connection.write_all(&line).unwrap();
    };
    let view = |asks: bool| {
        let mut view = View::default();
        view.settings.look_for_updates = false;
        view.pairing = asks.then(|| PairingView {
            id: 7,
            name: "stranger".into(),
            code: Some("123456".into()),
            incoming: true,
            asking: false,
            confirmed: false,
        });
        ToWindow::View(Box::new(view))
    };
    let is_on_top = |window| {
        let style = unsafe { GetWindowLongPtrW(window, GWL_EXSTYLE) };
        style as u32 & WS_EX_TOPMOST != 0
    };

    say(view(is_asked));
    soon("it opens", || opened.window().is_some());
    let window = opened.window().unwrap();
    if is_asked {
        soon("it is on top", || is_on_top(window));
        thread::sleep(Duration::from_millis(500));
        assert!(
            !has_keyboard(window) && has_keyboard(before),
            "when it opens"
        );
        say(view(false));
        soon("it is like any other window", || !is_on_top(window));
    }

    thread::sleep(Duration::from_millis(500));
    // That gives the keyboard to another window.
    unsafe { ShowWindow(window, SW_MINIMIZE) };
    soon("it is minimised", || unsafe { IsIconic(window) != 0 });
    thread::sleep(Duration::from_millis(500));
    let before = unsafe { GetForegroundWindow() };
    assert!(
        before != window,
        "it has the keyboard although it is minimised"
    );
    for what in ["when it is minimised", "when it is behind others"] {
        say(ToWindow::Appear);
        say(view(true));
        soon(
            what,
            || unsafe { IsIconic(window) == 0 } && is_on_top(window),
        );
        thread::sleep(Duration::from_millis(500));
        assert!(
            !has_keyboard(window),
            "{what}, opened by a request: {is_asked}"
        );
        assert!(has_keyboard(before), "{what}: somebody else has taken it");
        say(view(false));
        soon("it is like any other window again", || !is_on_top(window));
    }

    drop(opened);
    fs::remove_dir_all(dir).unwrap();
}
