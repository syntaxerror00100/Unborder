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
    engine::Engine,
    id::{DeviceId, random_u64},
    ipc::{self, Command, ToWindow, View},
    platform,
};

struct Device {
    engine: Arc<Engine>,
    dir: PathBuf,
}

impl Device {
    fn start(name: &str) -> Self {
        let dir = std::env::temp_dir().join(format!("unborder-{name}-{:x}", random_u64()));
        fs::create_dir_all(dir.join("received")).unwrap();
        let config = serde_json::json!({
            "name": name, "listen_on": "127.0.0.1", "port": 0, "save_to": dir.join("received"),
        });
        fs::write(dir.join("config.json"), config.to_string()).unwrap();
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

    fn set(&self, up: bool) {
        self.up.store(up, SeqCst);
        for stream in self.open.lock().unwrap().drain(..) {
            let _ = stream.shutdown(Shutdown::Both);
        }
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
