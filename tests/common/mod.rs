//! Engines that are complete, but only talk over the loopback network.
#![allow(dead_code)] // Not every file with tests needs everything.

use anyhow::Result;
use std::{
    fs,
    net::TcpStream,
    path::PathBuf,
    sync::{Arc, mpsc},
    thread,
    time::{Duration, Instant},
};
use unborder::{
    engine::Engine,
    guard::Guard,
    id::{DeviceId, encode_hex, random_u64},
    ipc::{Command, DeviceView, View},
    platform,
    proto::{Bulk, Dialled, Hello, Msg, Purpose, Reply, VERSION},
    secure::{Identity, Link},
};

pub struct Device {
    pub engine: Arc<Engine>,
    pub dir: PathBuf,
}

impl Device {
    pub fn start(name: &str) -> Self {
        Self::start_with(name, serde_json::json!({}))
    }

    /// Already paired with a device that is not an engine, but part of the test.
    pub fn start_paired_with(name: &str, other: DeviceId) -> Self {
        Self::start_with(name, Self::paired_with(other))
    }

    pub fn start_paired_and_guarded(name: &str, other: DeviceId, guard: Arc<dyn Guard>) -> Self {
        Self::start_guarded(name, Self::paired_with(other), Some(guard))
    }

    fn paired_with(other: DeviceId) -> serde_json::Value {
        let me = Identity::generate();
        let key = platform::protect(&me.to_bytes()).unwrap();
        serde_json::json!({
            "key": encode_hex(&key),
            "paired": { other.to_string(): { "name": "other", "address": null } },
            "layout": { "rev": 1, "cells": { me.id.to_string(): [0, 0], other.to_string(): [1, 0] } },
        })
    }

    pub fn start_with(name: &str, more: serde_json::Value) -> Self {
        Self::start_guarded(name, more, None)
    }

    /// As if it was running as administrator.
    pub fn start_guarded(
        name: &str,
        more: serde_json::Value,
        guard: Option<Arc<dyn Guard>>,
    ) -> Self {
        let dir = std::env::temp_dir().join(format!("unborder-{name}-{:x}", random_u64()));
        fs::create_dir_all(dir.join("received")).unwrap();
        let mut config = serde_json::json!({
            "name": name, "listen_on": "127.0.0.1", "port": 0, "save_to": dir.join("received"),
        });
        let config = config.as_object_mut().unwrap();
        config.extend(more.as_object().unwrap().clone());
        let config = serde_json::to_string(config).unwrap();
        fs::write(dir.join("config.json"), config).unwrap();
        let engine = Engine::start(&dir, platform::input::desktop(), guard).unwrap();
        // With a window "open", the engine does not start one of its own.
        engine.window_opened().unwrap();
        Self { engine, dir }
    }

    pub fn until<T>(&self, what: &str, check: impl Fn(View) -> Option<T>) -> T {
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

    pub fn code(&self) -> String {
        self.until("code", |v| v.pairing?.code)
    }

    pub fn id(&self) -> DeviceId {
        self.engine.id()
    }

    pub fn wait_online(&self, online: bool) {
        self.until("online", |v| {
            v.devices.iter().any(|d| d.online == online).then_some(())
        });
    }

    /// What this device knows about the only other one.
    pub fn other(&self) -> DeviceView {
        self.engine.view().devices[0].clone()
    }

    pub fn allow_screen(&self, allowed: bool) {
        let mut settings = self.engine.view().settings;
        settings.share_screen = allowed;
        self.engine.command(Command::Change(settings));
    }

    /// To the request that is shown.
    pub fn answer(&self, answer: impl Fn(u64) -> Command) {
        let id = self.until("request", |v| Some(v.pairing?.id));
        self.engine.command(answer(id));
    }

    pub fn start_pairing(&self, port: u16) {
        self.engine
            .command(Command::PairAddress(format!("127.0.0.1:{port}")));
    }
}

impl Drop for Device {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.dir);
    }
}

pub fn paired(a: &Device, b: &Device, port: u16) {
    a.start_pairing(port);
    assert_eq!(a.code(), b.code(), "both screens show the same code");
    a.answer(Command::ConfirmPairing);
    a.until("confirmed", |v| v.pairing?.confirmed.then_some(()));
    assert!(
        a.engine.view().devices.is_empty(),
        "one side alone is not enough"
    );
    b.answer(Command::ConfirmPairing);
    a.wait_online(true);
    b.wait_online(true);
}

/// Connects the way another device does, except that it is only part of the test.
pub fn introduce(device: &Device, me: &Identity, purpose: Purpose) -> (Link, Reply) {
    let stream = TcpStream::connect(("127.0.0.1", device.engine.port())).unwrap();
    introduce_on(stream, me, purpose).unwrap()
}

/// The same on a connection that may not lead anywhere.
pub fn introduce_on(stream: TcpStream, me: &Identity, purpose: Purpose) -> Result<(Link, Reply)> {
    let dialled = Dialled {
        at: stream.peer_addr()?.ip(),
        directly: true,
    };
    let mut link = Link::connect(stream, me, Instant::now() + Duration::from_secs(5))?;
    let hello = Hello {
        version: VERSION,
        name: "other".into(),
        port: 1,
        purpose,
    };
    link.tx.send(&(hello, dialled))?;
    let reply = link.rx.recv::<Reply>()?;
    Ok((link, reply))
}

/// A paired device that is part of the test, so that it can send whatever it likes.
pub struct Peer {
    pub control: mpsc::Sender<Msg>,
    pub heard: mpsc::Receiver<Msg>,
    pub bulk: Link,
}

impl Peer {
    pub fn connect(device: &Device, me: &Identity) -> Self {
        let session = random_u64();
        let introduce = |purpose| {
            let mut link = introduce(device, me, purpose).0;
            // Being introduced has a deadline.
            link.rx.set_timeout(Some(Duration::from_secs(60))).unwrap();
            link
        };
        let Link { mut tx, mut rx, .. } = introduce(Purpose::Control { session });
        let (control, queue) = mpsc::channel();
        thread::spawn(move || {
            let mut result = Ok(());
            while result.is_ok() {
                // Whoever is silent counts as gone.
                let next = queue.recv_timeout(Duration::from_millis(500));
                result = tx.send(&next.unwrap_or(Msg::Ping { sent: 0 }));
            }
        });
        let (hear, heard) = mpsc::channel();
        thread::spawn(move || while rx.recv().is_ok_and(|message| hear.send(message).is_ok()) {});
        let bulk = introduce(Purpose::Bulk { session });
        Self {
            control,
            heard,
            bulk,
        }
    }

    pub fn send(&mut self, messages: impl IntoIterator<Item = Bulk>) {
        for message in messages {
            self.bulk.tx.send(&message).unwrap();
        }
    }

    pub fn hear<T>(&self, what: impl Fn(Msg) -> Option<T>) -> T {
        let next = || self.heard.recv_timeout(Duration::from_secs(5)).unwrap();
        std::iter::repeat_with(next).find_map(what).unwrap()
    }
}
