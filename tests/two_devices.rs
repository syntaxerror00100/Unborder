//! Two complete engines talking to each other over the loopback network.
//!
//! Input and the clipboard are not exercised here, because they would act on the desktop of
//! whoever runs the tests.

use std::{
    fs,
    io::copy,
    net::{Shutdown, TcpListener, TcpStream},
    path::PathBuf,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering::SeqCst},
    },
    thread,
    time::{Duration, Instant},
};
use unborder::{
    config::Show,
    engine::Engine,
    geometry::Side,
    id::{DeviceId, encode_hex, random_u64},
    ipc::{self, Command, DeviceView, ToWindow, View},
    layout::Layout,
    platform::{self, Handler},
    proto::{Bulk, Button, Hello, Key, Msg, Purpose, Reply, VERSION, Video},
    router::Event,
    secure::{Identity, Link},
};

struct Device {
    engine: Arc<Engine>,
    dir: PathBuf,
}

impl Device {
    fn start(name: &str) -> Self {
        Self::start_with(name, serde_json::json!({}))
    }

    /// Already paired with a device that is not an engine, but part of the test.
    fn start_paired_with(name: &str, other: DeviceId) -> Self {
        let me = Identity::generate();
        let key = platform::protect(&me.to_bytes()).unwrap();
        let settings = serde_json::json!({
            "key": encode_hex(&key),
            "paired": { other.to_string(): { "name": "other", "address": null } },
            "layout": { "rev": 1, "cells": { me.id.to_string(): [0, 0], other.to_string(): [1, 0] } },
        });
        Self::start_with(name, settings)
    }

    fn start_with(name: &str, more: serde_json::Value) -> Self {
        let dir = std::env::temp_dir().join(format!("unborder-{name}-{:x}", random_u64()));
        fs::create_dir_all(dir.join("received")).unwrap();
        let mut config = serde_json::json!({
            "name": name, "listen_on": "127.0.0.1", "port": 0, "save_to": dir.join("received"),
        });
        let config = config.as_object_mut().unwrap();
        config.extend(more.as_object().unwrap().clone());
        let config = serde_json::to_string(config).unwrap();
        fs::write(dir.join("config.json"), config).unwrap();
        let engine = Engine::start(&dir, platform::input::desktop()).unwrap();
        // With a window "open", the engine does not start one of its own.
        engine.window_opened().unwrap();
        Self { engine, dir }
    }

    fn until<T>(&self, what: &str, check: impl Fn(View) -> Option<T>) -> T {
        let start = Instant::now();
        loop {
            if let Some(found) = check(self.engine.view()) {
                return found;
            }
            assert!(
                start.elapsed() < Duration::from_secs(15),
                "timed out: {what}"
            );
            thread::sleep(Duration::from_millis(10));
        }
    }

    fn code(&self) -> String {
        self.until("code", |v| v.pairing?.code)
    }

    fn id(&self) -> DeviceId {
        self.engine.id()
    }

    fn wait_online(&self, online: bool) {
        self.until("online", |v| {
            v.devices.iter().any(|d| d.online == online).then_some(())
        });
    }

    /// What this device knows about the only other one.
    fn other(&self) -> DeviceView {
        self.engine.view().devices[0].clone()
    }

    fn allow_screen(&self, allowed: bool) {
        let mut settings = self.engine.view().settings;
        settings.share_screen = allowed;
        self.engine.command(Command::Change(settings));
    }

    fn start_pairing(&self, port: u16) {
        self.engine
            .command(Command::PairAddress(format!("127.0.0.1:{port}")));
    }
}

impl Drop for Device {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.dir);
    }
}

fn paired(a: &Device, b: &Device, port: u16) {
    a.start_pairing(port);
    assert_eq!(a.code(), b.code(), "both screens show the same code");
    a.engine.command(Command::ConfirmPairing);
    a.until("confirmed", |v| v.pairing?.confirmed.then_some(()));
    assert!(
        a.engine.view().devices.is_empty(),
        "one side alone is not enough"
    );
    b.engine.command(Command::ConfirmPairing);
    a.wait_online(true);
    b.wait_online(true);
}

#[test]
fn pair_and_exchange_files_both_ways() {
    let (a, b) = (Device::start("alpha"), Device::start("beta"));
    paired(&a, &b, b.engine.port());

    let (va, vb) = (a.engine.view(), b.engine.view());
    assert_eq!(va.devices[0].name, "beta");
    assert_eq!(vb.devices[0].name, "alpha");
    let same = |v: &View, w: &View| v.cell == w.devices[0].cell;
    b.until("same arrangement", |v| {
        (same(&v, &va) && same(&va, &v)).then_some(())
    });

    for (from, to) in [(&a, &b), (&b, &a)] {
        let file = from.dir.join("photo.jpg");
        let content: Vec<u8> = (0..3_000_000u32).map(|i| (i * 31 % 251) as u8).collect();
        fs::write(&file, &content).unwrap();
        // The bulk link opens right after the control link.
        let received = to.dir.join("received/photo.jpg");
        to.until("file", |_| {
            let idle = from.engine.view().transfers.is_empty();
            if idle && !received.exists() {
                from.engine
                    .command(Command::SendFiles(to.id(), vec![file.clone()]));
                thread::sleep(Duration::from_millis(300));
            }
            received.exists().then_some(())
        });
        assert_eq!(fs::read(received).unwrap(), content);
    }
    let latency = a.until("latency", |v| v.devices[0].latency);
    assert!(latency < 50_000, "{latency} µs");
}

#[test]
fn window_stays_connected_while_nothing_happens() {
    let dir = std::env::temp_dir().join(format!("unborder-window-{:x}", random_u64()));
    fs::create_dir_all(&dir).unwrap();
    let config = r#"{"name":"alpha","listen_on":"127.0.0.1","port":0}"#;
    fs::write(dir.join("config.json"), config).unwrap();
    let engine = Engine::start(&dir, platform::input::desktop()).unwrap();
    ipc::serve(engine, &dir).unwrap();

    let (mut updates, mut commands) = ipc::connect(&dir).unwrap();
    thread::sleep(Duration::from_secs(3));
    ipc::write_line(&mut commands, &Command::Rename("omega".into())).unwrap();
    let renamed = |m: ToWindow| matches!(m, ToWindow::View(view) if view.name == "omega");
    while !renamed(ipc::read_line(&mut updates).expect("still connected")) {}
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn declining_adds_nothing() {
    let (a, b) = (Device::start("alpha"), Device::start("beta"));
    a.start_pairing(b.engine.port());
    a.code();
    b.code();
    a.engine.command(Command::ConfirmPairing);
    b.engine.command(Command::CancelPairing);
    let notice = a.until("notice", |v| v.notice);
    assert!(notice.contains("did not confirm"), "{notice}");
    b.until("closed", |v| v.pairing.is_none().then_some(()));
    assert!(a.engine.view().devices.is_empty() && b.engine.view().devices.is_empty());

    // Asking again right away does not bother anybody, but B itself can still start.
    a.engine.command(Command::DismissNotice);
    a.start_pairing(b.engine.port());
    assert!(a.until("refused", |v| v.notice).contains("not accepting"));
    assert!(b.engine.view().pairing.is_none());
    b.start_pairing(a.engine.port());
    assert_eq!(a.code(), b.code());
}

#[test]
fn hidden_devices_refuse_pairing() {
    let (a, b) = (Device::start("alpha"), Device::start("beta"));
    let mut settings = b.engine.view().settings;
    settings.discoverable = false;
    b.engine.command(Command::Change(settings));
    a.start_pairing(b.engine.port());
    assert!(a.until("notice", |v| v.notice).contains("not accepting"));
    assert!(b.engine.view().pairing.is_none());
}

#[test]
fn removing_a_device_removes_it_on_both_sides() {
    let (a, b) = (Device::start("alpha"), Device::start("beta"));
    paired(&a, &b, b.engine.port());
    a.engine.command(Command::Unpair(b.id()));
    assert!(a.engine.view().devices.is_empty());
    b.until("removed", |v| v.devices.is_empty().then_some(()));
}

/// Connects the way another device does, except that it is only part of the test.
fn introduce(device: &Device, me: &Identity, purpose: Purpose) -> (Link, Reply) {
    let stream = TcpStream::connect(("127.0.0.1", device.engine.port())).unwrap();
    let mut link = Link::connect(stream, me).unwrap();
    let hello = Hello {
        version: VERSION,
        name: "other".into(),
        port: 1,
        purpose,
    };
    link.tx.send(&hello).unwrap();
    let reply = link.rx.recv::<Reply>().unwrap();
    (link, reply)
}

/// Says goodbye to a device that does not care and just goes on.
#[test]
fn a_removed_device_is_cut_off_even_if_it_does_not_hang_up() {
    let me = Identity::generate();
    let device = Device::start_paired_with("alpha", me.id);
    let open = |purpose| introduce(&device, &me, purpose);
    let session = random_u64();
    let (control, reply) = open(Purpose::Control { session });
    assert!(matches!(reply, Reply::Welcome { .. }), "{reply:?}");
    let (mut bulk, _) = open(Purpose::Bulk { session });
    let (mut video, _) = open(Purpose::Video { session });
    device.until("connected", |v| v.devices[0].has_video.then_some(()));

    let Link { mut tx, mut rx, .. } = control;
    let reader = thread::spawn(move || {
        let mut seen = vec![];
        while let Ok(message) = rx.recv::<Msg>() {
            seen.push(message);
        }
        seen
    });
    device.engine.command(Command::Unpair(me.id));
    let removed = Instant::now();
    assert!(device.engine.view().devices.is_empty());

    // Anything that is still listened to would show up in the settings.
    let cells = [(device.id(), (0, 0)), (me.id, (1, 0))].into();
    let takeover = Msg::Layout(Layout {
        rev: u64::MAX,
        cells,
    });
    while tx.send(&takeover).is_ok() && tx.send(&Msg::Ping { sent: 0 }).is_ok() {
        let since = removed.elapsed();
        assert!(since < Duration::from_secs(4), "still connected");
        thread::sleep(Duration::from_millis(20));
    }
    println!("cut off after {:.1?}", removed.elapsed());
    let settings = fs::read_to_string(device.dir.join("config.json")).unwrap();
    assert!(!settings.contains(&me.id.to_string()), "nobody listened");
    let seen = reader.join().unwrap();
    assert!(seen.contains(&Msg::Unpair), "it was told why: {seen:?}");

    // The other links are gone, too, and there is no way back.
    for ended in [
        bulk.rx.recv::<Bulk>().is_err(),
        video.rx.recv::<Video>().is_err(),
    ] {
        assert!(ended);
    }
    assert!(removed.elapsed() < Duration::from_secs(4));
    let (_, reply) = open(Purpose::Control { session });
    assert!(matches!(reply, Reply::NotPaired), "{reply:?}");
}

#[test]
fn screens_are_only_shown_if_that_is_allowed() {
    let (a, b) = (Device::start("alpha"), Device::start("beta"));
    paired(&a, &b, b.engine.port());
    for device in [&a, &b] {
        device.until("video link", |v| v.devices[0].has_video.then_some(()));
        assert_eq!(device.other().show, None);
    }

    a.engine
        .command(Command::Show(b.id(), Some(Show::default())));
    assert_eq!(a.other().show, Some(Show::default()));
    let notice = a.until("refused", |v| v.notice);
    assert!(notice.contains("beta does not show its screen"), "{notice}");
    assert!(b.engine.view().notice.is_none());

    a.engine.command(Command::Show(b.id(), None));
    assert_eq!(a.other().show, None);
}

/// The same, for a device that the pointer can go to.
fn introduce_with_screens(device: &Device, me: &Identity, session: u64) -> Link {
    let (mut control, reply) = introduce(device, me, Purpose::Control { session });
    assert!(matches!(reply, Reply::Welcome { .. }), "{reply:?}");
    let screens = Msg::Screens(platform::input::desktop());
    control.tx.send(&screens).unwrap();
    control
}

/// Pushes the pointer over the right edge and back again. The real one stays where it is, because
/// only the engine is told about this and the other device is part of the test.
fn visit(device: &Device) {
    let screens = platform::input::desktop().screens;
    let last = screens.iter().max_by_key(|s| s.x + s.w).unwrap();
    let edge = (last.x + last.w - 1, last.y + last.h / 2);
    let push = |from: (i32, i32), dx| {
        let to = (from.0 + dx, from.1);
        device.engine.input(Event::Move { from, to })
    };
    device.until("a way there", |_| push(edge, 20).swallow.then_some(()));
    assert!(push((500, 500), -500).pointer.is_some(), "it comes back");
}

/// What the user is told now, or a moment later.
fn told(device: &Device) -> Option<String> {
    thread::sleep(Duration::from_millis(300));
    device.engine.view().notice
}

#[test]
fn the_first_visit_tells_that_the_screen_can_be_shown() {
    let me = Identity::generate();
    let device = Device::start_paired_with("alpha", me.id);
    let session = random_u64();
    let _control = introduce_with_screens(&device, &me, session);
    visit(&device);
    assert_eq!(told(&device), None, "it is not able to show its screen");

    let _video = introduce(&device, &me, Purpose::Video { session });
    visit(&device);
    let notice = told(&device).expect("a hint");
    assert!(
        notice.contains("“Show the screen of other here”"),
        "{notice}"
    );

    device.engine.command(Command::DismissNotice);
    visit(&device);
    assert_eq!(told(&device), None, "once is enough");

    let session = random_u64();
    let _control = introduce_with_screens(&device, &me, session);
    let _video = introduce(&device, &me, Purpose::Video { session });
    visit(&device);
    assert_eq!(told(&device), None, "also after connecting again");
    let saved = fs::read_to_string(device.dir.join("config.json")).unwrap();
    assert!(saved.contains(r#""show_offered": true"#), "and restarting");
}

#[test]
fn whoever_turned_it_off_is_not_told_that_the_screen_can_be_shown() {
    let me = Identity::generate();
    let device = Device::start_paired_with("alpha", me.id);
    for show in [Some(Show::default()), None] {
        device.engine.command(Command::Show(me.id, show));
    }
    let session = random_u64();
    let _control = introduce_with_screens(&device, &me, session);
    let _video = introduce(&device, &me, Purpose::Video { session });
    visit(&device);
    assert_eq!(told(&device), None);
}

#[test]
fn only_one_screen_is_pinned_to_a_monitor() {
    let me = Identity::generate();
    let key = platform::protect(&me.to_bytes()).unwrap();
    let others = [DeviceId([1; 32]), DeviceId([2; 32])];
    let paired = |name: &str| serde_json::json!({ "name": name, "address": null });
    let config = serde_json::json!({
        "key": encode_hex(&key),
        "paired": { others[0].to_string(): paired("one"), others[1].to_string(): paired("two") },
    });
    let device = Device::start_with("alpha", config);
    let pinned = || {
        let devices = device.engine.view().devices;
        others.map(|id| {
            let found = devices.iter().find(|d| d.id == id).unwrap();
            found.show.as_ref().is_some_and(|show| show.pinned)
        })
    };
    let pin = |id, pinned| {
        let show = Show {
            pinned,
            ..Show::default()
        };
        device.engine.command(Command::Show(id, Some(show)));
    };
    pin(others[0], true);
    assert_eq!(pinned(), [true, false]);
    pin(others[1], false);
    assert_eq!(pinned(), [true, false], "shown there now and then");
    pin(others[1], true);
    assert_eq!(pinned(), [false, true], "the last one counts");
    let saved = fs::read_to_string(device.dir.join("config.json")).unwrap();
    assert_eq!(saved.matches(r#""pinned": true"#).count(), 1);

    // They do not get in each other's way on different monitors, but one has to be left.
    let monitors = platform::screen::monitors();
    if monitors.len() < 2 {
        return;
    }
    for (id, monitor) in others.iter().zip(&monitors) {
        let show = Show {
            monitor: Some(monitor.id.clone()),
            pinned: true,
        };
        device.engine.command(Command::Show(*id, Some(show)));
    }
    assert_eq!(pinned(), [monitors.len() > 2, true]);
}

#[test]
fn the_edge_can_be_chosen_on_either_device() {
    let (a, b) = (Device::start("alpha"), Device::start("beta"));
    paired(&a, &b, b.engine.port());
    assert_eq!(a.other().edge, Some(Side::Right), "where new devices go");
    for (side, opposite) in [
        (Side::Left, Side::Right),
        (Side::Up, Side::Down),
        (Side::Right, Side::Left),
    ] {
        // Edits are ordered by the time they were made.
        thread::sleep(Duration::from_millis(5));
        a.engine.command(Command::Place(b.id(), side));
        assert_eq!(a.other().edge, Some(side));
        b.until("same arrangement", |v| {
            (v.devices[0].edge == Some(opposite)).then_some(())
        });
    }
}

/// The whole thing, with both devices being this computer. The pointer and the screen are the
/// real ones, so it only runs when asked for:
///   cargo test --test two_devices -- --ignored --nocapture
#[test]
#[ignore = "moves the pointer and covers the main screen for a few seconds"]
fn crossing_the_edge_shows_the_screen_and_coming_back_hides_it() {
    use windows_sys::Win32::UI::WindowsAndMessaging::*;
    platform::init();
    if let Some(dir) = std::env::var_os("UNBORDER_LOG") {
        unborder::log::start(dir.as_ref());
    }
    let is_shown = || unsafe {
        let class: Vec<u16> = "UnborderScreen\0".encode_utf16().collect();
        let window = FindWindowW(class.as_ptr(), std::ptr::null());
        !window.is_null() && IsWindowVisible(window) != 0
    };
    let active = || unsafe { GetForegroundWindow() };

    let (a, b) = (Device::start("alpha"), Device::start("beta"));
    paired(&a, &b, b.engine.port());
    b.allow_screen(true);
    a.engine
        .command(Command::Show(b.id(), Some(Show::default())));
    a.until("video link", |v| v.devices[0].has_video.then_some(()));
    thread::sleep(Duration::from_secs(2)); // Everything gets ready.
    assert!(!is_shown());
    assert_eq!(a.engine.view().notice, None);

    let wait = |what: &str, shown| {
        let start = Instant::now();
        while is_shown() != shown {
            if start.elapsed() > Duration::from_secs(5) {
                let notices = [&a, &b].map(|d| d.engine.view().notice);
                panic!("not {what}, notices: {notices:?}");
            }
            thread::sleep(Duration::from_micros(200));
        }
        println!("{what} after {:.1?}", start.elapsed());
    };
    // No other monitor may be in the way.
    let screens = platform::input::desktop().screens;
    let screen = screens.iter().max_by_key(|s| s.x + s.w).unwrap();
    let (right, middle) = (screen.x + screen.w - 1, screen.y + screen.h / 2);
    let push = |from: (i32, i32), dx| {
        let to = (from.0 + dx, from.1);
        a.engine.input(Event::Move { from, to })
    };
    let before = active();
    for _ in 0..5 {
        assert!(push((right, middle), 20).swallow, "the pointer leaves");
        wait("shown", true);
        // Move around there for a while.
        for i in 0..60 {
            push((500, 500), if i < 30 { 10 } else { -8 });
            thread::sleep(Duration::from_millis(8));
        }
        assert!(is_shown());
        assert_eq!(active(), before, "the active window stays active");
        push((500, 500), -500);
        wait("hidden", false);
        thread::sleep(Duration::from_millis(100));
        assert!(!is_shown(), "it stays hidden");
    }

    // The other ways to come back.
    push((right, middle), 20);
    wait("shown", true);
    b.allow_screen(false);
    wait("hidden because it is no longer allowed", false);
    b.allow_screen(true);
    push((500, 500), -500);
    push((right, middle), 20);
    wait("shown", true);
    a.engine.locked();
    wait("hidden when this device is locked", false);
    push((right, middle), 20);
    wait("shown", true);
    b.engine.command(Command::Unpair(a.id()));
    wait("hidden when the connection ends", false);
    assert_eq!(active(), before);
}

/// The same with a screen that stays, on a computer with at least two monitors:
///   cargo test --test two_devices pinned -- --ignored --nocapture
#[test]
#[ignore = "moves the pointer and covers one monitor for a few seconds"]
fn a_pinned_screen_stays_when_the_pointer_leaves() {
    use windows_sys::Win32::UI::{
        Input::KeyboardAndMouse::{GetAsyncKeyState, VK_LBUTTON},
        WindowsAndMessaging::*,
    };
    platform::init();
    let monitors = platform::screen::monitors();
    let main = platform::input::desktop().screens[0];
    let Some(monitor) = monitors.iter().find(|m| m.area != main) else {
        println!("skipped: there is only one monitor");
        return;
    };
    let area = monitor.area;
    let is_shown = || unsafe {
        let class: Vec<u16> = "UnborderScreen\0".encode_utf16().collect();
        let (mut window, none) = (std::ptr::null_mut(), std::ptr::null_mut());
        loop {
            window = FindWindowExW(none, window, class.as_ptr(), std::ptr::null());
            let mut process = 0;
            GetWindowThreadProcessId(window, &mut process);
            if window.is_null() || process == std::process::id() {
                break !window.is_null() && IsWindowVisible(window) != 0;
            }
        }
    };
    let wait = |what: &str, shown| {
        let start = Instant::now();
        while is_shown() != shown {
            assert!(start.elapsed() < Duration::from_secs(6), "not {what}");
            thread::sleep(Duration::from_millis(1));
        }
        println!("{what} after {:.1?}", start.elapsed());
        thread::sleep(Duration::from_millis(100)); // The engine is told a moment later.
    };

    let (a, b) = (Device::start("alpha"), Device::start("beta"));
    paired(&a, &b, b.engine.port());
    a.until("video link", |v| v.devices[0].has_video.then_some(()));
    let show = |pinned| {
        let monitor = Some(monitor.id.clone());
        let show = Show { monitor, pinned };
        a.engine.command(Command::Show(b.id(), Some(show)));
    };
    show(true);
    let notice = a.until("refused", |v| v.notice);
    assert!(notice.contains("does not show its screen"), "{notice}");
    a.engine.command(Command::DismissNotice);
    thread::sleep(Duration::from_secs(4));
    assert_eq!(a.engine.view().notice, None, "told once");
    b.allow_screen(true);
    wait("pinned as soon as it is allowed", true);

    // From the main monitor to the other one and back, wherever that is.
    let clamp = |v: i32, from: i32, size: i32| v.clamp(from + 20, from + size - 20);
    let middle = (area.x + area.w / 2, area.y + area.h / 2);
    let near = (
        clamp(middle.0, main.x, main.w),
        clamp(middle.1, main.y, main.h),
    );
    let go = |from, to| a.engine.input(Event::Move { from, to });
    let focus = || a.engine.view().focus;
    for _ in 0..3 {
        assert!(go(near, middle).swallow);
        assert_eq!(focus(), Some(b.id()));
        thread::sleep(Duration::from_millis(300));
        assert!(go(middle, near).pointer.is_some());
        assert_eq!(focus(), None);
        thread::sleep(Duration::from_millis(300));
        assert!(is_shown(), "it stays");
    }

    // The menu does the same as the pin in the window. The other device must not notice the
    // clicks. If it did, they would end up on this window and not on something important.
    let catcher = unsafe {
        let none = std::ptr::null_mut();
        let class: Vec<u16> = "Static\0".encode_utf16().collect();
        let style = WS_POPUP | WS_VISIBLE;
        let extended = WS_EX_TOPMOST | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE;
        let (x, name) = (main.x + main.w / 2 - 600, class.as_ptr());
        CreateWindowExW(
            extended,
            name,
            name,
            style,
            x,
            main.y,
            1200,
            300,
            none,
            none,
            none,
            std::ptr::null(),
        )
    };
    let is_pinned = |v: View| v.devices[0].show.as_ref().is_some_and(|s| s.pinned);
    let click = |down| {
        let button = Button::Left;
        let outcome = a.engine.input(Event::Button { button, down });
        assert!(outcome.swallow, "this device does not notice it, either");
        thread::sleep(Duration::from_millis(100));
        let is_down = unsafe { GetAsyncKeyState(VK_LBUTTON.into()) } < 0;
        assert!(!is_down, "it was clicked there");
    };
    go(near, (middle.0, area.y));
    thread::sleep(Duration::from_millis(700));
    let to_button = [118.0, 20.0].map(|by| (by * area.scale) as i32);
    go((500, 500), (500 + to_button[0], 500 + to_button[1]));
    for wanted in [false, true] {
        click(true);
        click(false);
        a.until("pin clicked", |v| (is_pinned(v) == wanted).then_some(()));
        thread::sleep(Duration::from_millis(300));
        assert!(is_shown());
        assert_eq!(focus(), Some(b.id()), "the pointer stays where it is");
    }
    unsafe { DestroyWindow(catcher) };
    // It is not in the middle now, so it has further to go.
    let far = (2 * near.0 - middle.0, 2 * near.1 - middle.1);
    assert!(go(middle, far).pointer.is_some());

    // The shortcut lets go of it, but not before the pointer has left.
    let key = |vk, down| {
        let key = Key {
            vk,
            scan: 1,
            extended: false,
        };
        a.engine.input(Event::Key { key, down });
    };
    let modifiers = [0xA2, 0xA4, 0xA0];
    for vk in modifiers {
        key(vk, true); // Before the pointer leaves, because the other device would press them.
    }
    go(near, middle);
    key(0x50, true);
    key(0x50, false);
    for vk in modifiers {
        key(vk, false);
    }
    a.until("unpinned", |v| {
        (!v.devices[0].show.as_ref()?.pinned).then_some(())
    });
    thread::sleep(Duration::from_millis(200));
    assert!(is_shown());
    a.engine.locked();
    wait("hidden", false);
    assert!(!go(near, middle).swallow, "it is an ordinary monitor again");

    show(true);
    wait("pinned again", true);
    b.engine.command(Command::Unpair(a.id()));
    wait("hidden when the connection ends", false);
    assert!(!go(near, middle).swallow);
}

/// Passes connections on, and can cut all of them like a failing network would.
struct Network {
    port: u16,
    up: Arc<AtomicBool>,
    open: Arc<Mutex<Vec<TcpStream>>>,
}

impl Network {
    fn to(target: u16) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let (up, open) = (
            Arc::new(AtomicBool::new(true)),
            Arc::new(Mutex::new(vec![])),
        );
        let (is_up, streams) = (up.clone(), open.clone());
        thread::spawn(move || {
            for near in listener.incoming().flatten() {
                if !is_up.load(SeqCst) {
                    continue;
                }
                let far = TcpStream::connect(("127.0.0.1", target)).unwrap();
                for (from, to) in [(&near, &far), (&far, &near)] {
                    let (mut from, mut to) = (from.try_clone().unwrap(), to.try_clone().unwrap());
                    thread::spawn(move || {
                        let _ = copy(&mut from, &mut to);
                        let _ = to.shutdown(Shutdown::Write);
                    });
                }
                streams.lock().unwrap().extend([near, far]);
            }
        });
        Self { port, up, open }
    }

    /// Cuts the connection that was made last.
    fn cut_last(&self) {
        let mut open = self.open.lock().unwrap();
        let near = open.len() - 2;
        for stream in open.drain(near..) {
            let _ = stream.shutdown(Shutdown::Both);
        }
    }

    fn set(&self, up: bool) {
        self.up.store(up, SeqCst);
        for stream in self.open.lock().unwrap().drain(..) {
            let _ = stream.shutdown(Shutdown::Both);
        }
    }
}

#[test]
fn the_video_link_comes_back_without_disturbing_the_others() {
    let (a, b) = (Device::start("alpha"), Device::start("beta"));
    // Only the one that dials can do it again.
    let (a, b) = if a.id() < b.id() { (a, b) } else { (b, a) };
    let network = Network::to(b.engine.port());
    paired(&a, &b, network.port);
    let both = |what: &str, ready: bool| {
        for device in [&a, &b] {
            device.until(what, |v| {
                assert!(v.devices[0].online, "the other links stay");
                (v.devices[0].has_video == ready).then_some(())
            });
        }
    };
    both("video link", true);
    for _ in 0..2 {
        network.cut_last();
        both("noticed", false);
        both("video link again", true);
    }
}

#[test]
fn paired_devices_reconnect_by_themselves() {
    let (a, b) = (Device::start("alpha"), Device::start("beta"));
    // The lower id dials first. The other one would go around our network.
    let (a, b) = if a.id() < b.id() { (a, b) } else { (b, a) };
    let network = Network::to(b.engine.port());
    paired(&a, &b, network.port);
    for _ in 0..2 {
        network.set(false);
        a.until("noticed", |v| (!v.devices[0].online).then_some(()));
        network.set(true);
        a.wait_online(true);
        b.wait_online(true);
    }
}
