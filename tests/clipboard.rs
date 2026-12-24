//! What other devices can do with the clipboard. This one is not the clipboard of the user: the
//! tests run in a process that has a window station of its own, without a screen.
#![cfg(windows)]

mod common;

use common::{Device, Peer};
use std::{
    collections::HashMap,
    os::windows::io::AsRawHandle,
    ptr::{null, null_mut},
    sync::Arc,
    thread,
    time::Duration,
};
use unborder::{
    platform,
    proto::{Bulk, ClipKind, ClipOffer, Msg},
    secure::Identity,
};
use windows_sys::Win32::{
    Foundation::{GENERIC_ALL, HANDLE_FLAG_INHERIT, SetHandleInformation},
    System::{
        DataExchange::*,
        Memory::{GMEM_MOVEABLE, GlobalAlloc, GlobalLock, GlobalUnlock},
        StationsAndDesktops::*,
        Threading::*,
    },
};

const TEXT: u32 = 13;

fn wide(text: &str) -> Vec<u16> {
    text.encode_utf16().chain([0]).collect()
}

fn station_name(station: HWINSTA) -> String {
    let (mut name, mut size) = ([0u16; 128], 0);
    let into = name.as_mut_ptr().cast();
    unsafe { GetUserObjectInformationW(station, UOI_NAME, into, 256, &mut size) };
    String::from_utf16_lossy(&name[..(size as usize / 2).saturating_sub(1)])
}

/// Runs one of the tests below.
unsafe fn run(test: &str, desktop: &str) {
    let program = std::env::current_exe().unwrap();
    let command = format!("\"{}\" --ignored --exact {test}", program.display());
    let (mut command, mut desktop) = (wide(&command), wide(desktop));
    unsafe {
        let errors = std::io::stderr().as_raw_handle();
        SetHandleInformation(errors, HANDLE_FLAG_INHERIT, HANDLE_FLAG_INHERIT);
        let startup = STARTUPINFOW {
            cb: size_of::<STARTUPINFOW>() as u32,
            lpDesktop: desktop.as_mut_ptr(),
            dwFlags: STARTF_USESTDHANDLES,
            hStdOutput: errors,
            hStdError: errors,
            ..std::mem::zeroed()
        };
        let mut process: PROCESS_INFORMATION = std::mem::zeroed();
        let started = CreateProcessW(
            null(),
            command.as_mut_ptr(),
            null(),
            null(),
            1,
            CREATE_NO_WINDOW,
            null(),
            null(),
            &startup,
            &mut process,
        );
        assert_ne!(started, 0, "{}", std::io::Error::last_os_error());
        if WaitForSingleObject(process.hProcess, 60_000) != 0 {
            TerminateProcess(process.hProcess, 99);
            WaitForSingleObject(process.hProcess, 5_000);
        }
        let mut code = 0;
        GetExitCodeProcess(process.hProcess, &mut code);
        assert_eq!(code, 0, "{test}: exit code {code:#x}");
    }
}

#[test]
fn clipboard_with_other_devices() {
    unsafe {
        let own = GetProcessWindowStation();
        let station = CreateWindowStationW(null(), 0, GENERIC_ALL, null());
        assert!(!station.is_null(), "{}", std::io::Error::last_os_error());
        assert_ne!(station_name(station), station_name(own));
        assert_ne!(SetProcessWindowStation(station), 0);
        let name = wide("test");
        let desktop = CreateDesktopW(name.as_ptr(), null(), null(), 0, GENERIC_ALL, null());
        SetProcessWindowStation(own);
        assert!(!desktop.is_null(), "{}", std::io::Error::last_os_error());

        // One after another, because all of them have the same clipboard.
        let desktop = format!("{}\\test", station_name(station));
        run("what_was_copied_before_is_not_given_away", &desktop);
        run("nobody_can_ask_for_what_they_offer", &desktop);
        run("many_requests_at_once_get_the_right_answers", &desktop);
    }
}

/// Nothing here may replace what the user has copied.
fn check_station() {
    let name = station_name(unsafe { GetProcessWindowStation() });
    assert!(name.starts_with("Service-"), "not in {name}");
}

fn copy(text: &str) {
    check_station();
    let text = wide(text);
    unsafe {
        while OpenClipboard(null_mut()) == 0 {
            thread::sleep(Duration::from_millis(5));
        }
        EmptyClipboard();
        let memory = GlobalAlloc(GMEM_MOVEABLE, text.len() * 2);
        let to = GlobalLock(memory).cast::<u16>();
        to.copy_from_nonoverlapping(text.as_ptr(), text.len());
        GlobalUnlock(memory);
        assert!(!SetClipboardData(TEXT, memory).is_null());
        CloseClipboard();
    }
}

fn device_with_peer() -> (Device, Peer) {
    check_station();
    let other = Identity::generate();
    let device = Device::start_paired_with("alpha", other.id);
    platform::clipboard::start(Arc::new(device.engine.clone()));
    let peer = Peer::connect(&device, &other);
    device.wait_online(true);
    thread::sleep(Duration::from_millis(300));
    (device, peer)
}

fn pull(id: u64, token: u64, kind: ClipKind) -> Bulk {
    Bulk::Pull { id, token, kind }
}

fn is_refused(peer: &mut Peer) -> bool {
    matches!(peer.bulk.rx.recv().unwrap(), Bulk::Stop { .. })
}

#[test]
#[ignore = "only runs in a process that the test above has started"]
fn what_was_copied_before_is_not_given_away() {
    copy("a secret");
    let (_device, mut peer) = device_with_peer();
    peer.send([pull(1, 0, ClipKind::Text)]);
    assert!(is_refused(&mut peer));
}

#[test]
#[ignore = "only runs in a process that the test above has started"]
fn nobody_can_ask_for_what_they_offer() {
    let (_device, mut peer) = device_with_peer();
    let offer = ClipOffer {
        token: 77,
        kinds: vec![ClipKind::Html],
        text: None,
        sensitive: false,
    };
    peer.control.send(Msg::Clipboard(offer)).unwrap();
    thread::sleep(Duration::from_millis(500));
    peer.send([pull(1, 77, ClipKind::Html)]);
    assert!(is_refused(&mut peer), "it asks back");
}

/// This used to damage the memory of the program, which then ended.
#[test]
#[ignore = "only runs in a process that the test above has started"]
fn many_requests_at_once_get_the_right_answers() {
    const SIZE: usize = 3_000_000;
    let (_device, mut peer) = device_with_peer();
    copy(&"x".repeat(SIZE));
    let token = peer.hear(|message| match message {
        Msg::Clipboard(offer) => Some(offer.token),
        _ => None,
    });
    let (mut whole, mut refused, mut sizes) = (0, 0, HashMap::new());
    let requests = 200;
    for id in 0..requests {
        // Always 20 at the same time, which is more than are answered.
        peer.send([pull(id, token, ClipKind::Text)]);
        let may_wait = if id + 1 < requests { 19 } else { 0 };
        while id + 1 - (whole + refused) > may_wait {
            match peer.bulk.rx.recv().unwrap() {
                Bulk::Data { id, bytes } => {
                    assert!(bytes.iter().all(|b| *b == b'x'), "wrong contents");
                    *sizes.entry(id).or_default() += bytes.len();
                }
                Bulk::Done { id } => {
                    assert_eq!(sizes.remove(&id), Some(SIZE));
                    whole += 1;
                }
                Bulk::Stop { .. } => refused += 1,
                _ => {}
            }
        }
    }
    assert!(
        whole >= 16 && refused > 0,
        "{whole} whole, {refused} refused"
    );
}
