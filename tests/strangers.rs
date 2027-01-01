//! What somebody on the same network can do who is not paired, and what a device can do that is
//! paired but not honest any more. Each of these was possible once.

mod common;

use common::{Device, Peer, introduce, introduce_on, paired};
use socket2::{Domain, Socket, Type};
use std::{
    fs,
    net::{Ipv4Addr, Shutdown, SocketAddr, TcpListener, TcpStream},
    thread,
    time::{Duration, Instant},
};
use unborder::{
    geometry::Side,
    id::{DeviceId, encode_hex, random_u64},
    ipc::Command,
    layout::Layout,
    log::now_ms,
    platform::{self, Handler},
    proto::{
        Bulk, ClipKind, ClipOffer, Dialled, Hello, Input, Msg, PairMsg, Purpose, Reply, VERSION,
    },
    router::Event,
    secure::{Identity, Link, commitment, new_nonce},
};

fn soon() -> Instant {
    Instant::now() + Duration::from_secs(5)
}

/// Asks to be paired, and stops after the first message or before it.
fn stalled_request(device: &Device, commit: bool) -> Link {
    let (mut link, reply) = introduce(device, &Identity::generate(), Purpose::Pair);
    assert!(matches!(reply, Reply::Welcome { .. }), "{reply:?}");
    if commit {
        let commitment = commitment(&new_nonce());
        link.tx.send(&PairMsg::Commit(commitment)).unwrap();
        let PairMsg::Nonce(_) = link.rx.recv().unwrap() else {
            panic!("no answer")
        };
    }
    link
}

#[test]
fn a_request_that_stalls_does_not_keep_others_from_pairing() {
    let (a, b) = (Device::start("alpha"), Device::start("beta"));
    let _silent = [stalled_request(&b, false), stalled_request(&b, false)];
    paired(&a, &b, b.engine.port());

    // Even if it goes as far as possible, the user is not told that B is busy.
    let (c, d) = (Device::start("gamma"), Device::start("delta"));
    let _silent = stalled_request(&d, true);
    paired(&d, &c, c.engine.port());
}

#[test]
fn whoever_cuts_a_connection_cannot_take_its_place() {
    // A genuine device that only gets as far as showing its code.
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let genuine = thread::spawn(move || {
        let stream = listener.accept().unwrap().0;
        let mut link = Link::accept(stream, &Identity::generate(), soon()).unwrap();
        link.rx.recv::<Hello>().unwrap();
        let name = "beta".into();
        link.tx.send(&Reply::Welcome { name }).unwrap();
        link.rx.recv::<PairMsg>().unwrap();
        link.tx.send(&PairMsg::Nonce(new_nonce())).unwrap();
        link
    });
    let a = Device::start("alpha");
    a.start_pairing(port);
    a.code();
    let shown = a.engine.view().pairing.unwrap().id;
    let link = genuine.join().unwrap();
    link.stream().shutdown(Shutdown::Both).unwrap();

    let (cut, attacker) = (Instant::now(), Identity::generate());
    while cut.elapsed() < Duration::from_secs(3) {
        let (_, reply) = introduce(&a, &attacker, Purpose::Pair);
        assert!(matches!(reply, Reply::Refused), "{reply:?}");
        a.engine.command(Command::ConfirmPairing(shown));
        thread::sleep(Duration::from_millis(20));
    }
    assert!(a.engine.view().devices.is_empty());
    let notice = a.engine.view().notice.unwrap();
    assert!(notice.contains("was not added"), "{notice}");
}

#[test]
fn a_cancelled_attempt_does_not_end_the_next_one() {
    let (a, b) = (Device::start("alpha"), Device::start("beta"));
    // Like a wrong address: something accepts the connection and says nothing.
    let silent = TcpListener::bind("127.0.0.1:0").unwrap();
    a.start_pairing(silent.local_addr().unwrap().port());
    a.answer(Command::CancelPairing);
    assert!(a.engine.view().pairing.is_none());
    a.start_pairing(b.engine.port());
    let code = a.code();
    drop(silent); // Now the first one fails, too.
    thread::sleep(Duration::from_secs(1));
    assert_eq!(a.engine.view().pairing.unwrap().code, Some(code));
    assert_eq!(a.engine.view().notice, None);
}

/// A connection that comes from another address of this computer.
fn connect_from(from: Ipv4Addr, port: u16) -> TcpStream {
    let socket = Socket::new(Domain::IPV4, Type::STREAM, None).unwrap();
    socket.bind(&SocketAddr::from((from, 0)).into()).unwrap();
    let to = SocketAddr::from((Ipv4Addr::LOCALHOST, port));
    socket.connect(&to.into()).unwrap();
    socket.into()
}

#[test]
fn silent_connections_do_not_keep_a_paired_device_away() {
    let friend = Identity::generate();
    let device = Device::start_paired_with("alpha", friend.id);
    let port = device.engine.port();
    let visit = |session| {
        let stream = TcpStream::connect((Ipv4Addr::LOCALHOST, port)).unwrap();
        introduce_on(stream, &friend, Purpose::Control { session })
    };
    assert!(matches!(visit(1).unwrap().1, Reply::Welcome { .. }));
    let from_one = (0..100).map(|_| Ipv4Addr::new(127, 0, 0, 2));
    let from_many = (3..103).map(|i| Ipv4Addr::new(127, 0, 0, i));
    let _silent: Vec<_> = from_one
        .chain(from_many)
        .map(|from| connect_from(from, port))
        .collect();
    thread::sleep(Duration::from_millis(200));
    for session in 2..5 {
        assert!(matches!(visit(session).unwrap().1, Reply::Welcome { .. }));
    }
    // They have not even been able to keep each other away for long.
    let start = Instant::now();
    let stranger = Identity::generate();
    let is_heard = || {
        let stream = connect_from(Ipv4Addr::new(127, 0, 0, 200), port);
        introduce_on(stream, &stranger, Purpose::Pair).is_ok()
    };
    while !is_heard() {
        assert!(start.elapsed() < Duration::from_secs(14), "no way in");
        thread::sleep(Duration::from_millis(200));
    }
}

fn say(link: &mut Link, layout: &Layout) {
    link.tx.send(&Msg::Layout(layout.clone())).unwrap();
}

#[test]
fn an_arrangement_full_of_strangers_does_no_harm() {
    let carol = Identity::generate();
    let a = Device::start_paired_with("alpha", carol.id);
    let b = Device::start("beta");
    a.start_pairing(b.engine.port());
    assert_eq!(a.code(), b.code());
    a.answer(Command::ConfirmPairing);
    b.answer(Command::ConfirmPairing);
    let is_online = |d: &Device, id| {
        let devices = d.engine.view().devices;
        devices.iter().any(|v| v.id == id && v.online)
    };
    a.until("online", |_| is_online(&a, b.id()).then_some(()));

    let (mut link, _) = introduce(&a, &carol, Purpose::Control { session: 5 });
    let mut full = Layout {
        rev: now_ms() + 1000,
        cells: [(a.id(), (0, 0))].into(),
    };
    for i in 0..63 {
        let cell = (i as i32 - 70, 5);
        full.cells.insert(DeviceId([i + 100; 32]), cell);
    }
    assert!(full.is_valid());
    say(&mut link, &full);
    // This one is not valid, and only this one is ignored.
    full.cells.insert(DeviceId([99; 32]), (i32::MIN, 5));
    say(&mut link, &full);
    thread::sleep(Duration::from_millis(300));
    a.engine.command(Command::Unpair(carol.id));
    a.engine.command(Command::Place(b.id(), Side::Up));
    b.until("rearranged", |v| {
        (v.devices[0].edge == Some(Side::Down)).then_some(())
    });
    let start = Instant::now();
    while start.elapsed() < Duration::from_secs(3) {
        assert!(is_online(&a, b.id()) && is_online(&b, a.id()));
        thread::sleep(Duration::from_millis(20));
    }
}

#[test]
fn an_edit_is_not_undone_by_a_device_whose_clock_is_ahead() {
    let carol = Identity::generate();
    let a = Device::start_paired_with("alpha", carol.id);
    let (mut link, _) = introduce(&a, &carol, Purpose::Control { session: 5 });
    let theirs = Layout {
        rev: now_ms() + 3_600_000,
        cells: [(a.id(), (0, 0)), (carol.id, (-1, 0))].into(),
    };
    say(&mut link, &theirs);
    let is_at = |side| a.until("moved", |v| (v.devices[0].edge == Some(side)).then_some(()));
    is_at(Side::Left);
    a.engine.command(Command::Place(carol.id, Side::Up));
    let edited = loop {
        if let Msg::Layout(layout) = link.rx.recv().unwrap()
            && layout.cells.get(&carol.id) == Some(&(0, -1))
        {
            break layout;
        }
    };
    assert!(theirs.is_replaced_by(&edited));
    say(&mut link, &theirs);
    thread::sleep(Duration::from_millis(300));
    is_at(Side::Up);
}

#[test]
fn a_device_that_does_not_listen_is_cut_off() {
    let carol = Identity::generate();
    let a = Device::start_paired_with("alpha", carol.id);
    let (mut link, _) = introduce(&a, &carol, Purpose::Control { session: 5 });
    a.wait_online(true);
    // Every one of these is answered, and nobody takes the answers.
    let start = Instant::now();
    while link.tx.send(&Msg::Ping { sent: 0 }).is_ok() {
        let since = start.elapsed();
        assert!(since < Duration::from_secs(20), "still connected");
    }
    a.wait_online(false);
}

fn device_with_peer() -> (Device, Peer) {
    let other = Identity::generate();
    let device = Device::start_paired_with("alpha", other.id);
    let peer = Peer::connect(&device, &other);
    (device, peer)
}

fn received(device: &Device) -> Vec<String> {
    let entries = fs::read_dir(device.dir.join("received")).unwrap();
    let mut names: Vec<_> = entries
        .map(|e| e.unwrap().file_name().into_string().unwrap())
        .collect();
    names.sort();
    names
}

fn start(id: u64, label: &str, total: u64) -> Bulk {
    let label = label.into();
    Bulk::Start { id, label, total }
}

fn file(id: u64, path: &str, size: u64, modified: u64) -> Bulk {
    let path = path.into();
    Bulk::File {
        id,
        path,
        size,
        modified,
    }
}

fn data(id: u64, bytes: &[u8]) -> Bulk {
    let bytes = bytes.into();
    Bulk::Data { id, bytes }
}

#[test]
fn files_cannot_arrive_unnoticed_or_with_a_date_that_does_harm() {
    let (device, mut peer) = device_with_peer();
    peer.send([
        start(7, "", 1000),
        file(7, "invoice.exe", 3, u64::MAX),
        data(7, b"MZ!"),
        file(7, "more.bin", 997, 0),
    ]);
    let shown = device.until("shown", |v| v.transfers.into_iter().next());
    assert_eq!((shown.label.as_str(), shown.incoming), ("Files", true));
    let name = "invoice.exe:Zone.Identifier";
    device.until("the first one is there", |_| {
        fs::read_to_string(device.dir.join("received").join(name)).ok()
    });
    peer.send([Bulk::Stop { id: 7 }]);
    device.until("over", |v| v.transfers.is_empty().then_some(()));
    assert_eq!(received(&device), ["invoice.exe"]);
}

fn offer(token: u64, kind: ClipKind) -> ClipOffer {
    ClipOffer {
        token,
        kinds: vec![kind],
        text: None,
        sensitive: false,
    }
}

fn next_pull(peer: &mut Peer) -> u64 {
    loop {
        if let Bulk::Pull { id, .. } = peer.bulk.rx.recv().unwrap() {
            return id;
        }
    }
}

#[test]
fn what_is_pasted_too_late_does_not_arrive_as_a_file() {
    let (device, mut peer) = device_with_peer();
    let offer = offer(5, ClipKind::Files);
    peer.control.send(Msg::Clipboard(offer)).unwrap();
    thread::sleep(Duration::from_millis(300));
    assert_eq!(device.engine.paste(5, ClipKind::Files), None);
    let id = next_pull(&mut peer);
    peer.send([
        start(id, "x.txt", 1),
        file(id, "x.txt", 1, 0),
        data(id, b"x"),
        Bulk::Done { id },
    ]);
    thread::sleep(Duration::from_millis(500));
    assert!(received(&device).is_empty());
    assert!(device.engine.view().transfers.is_empty());
}

/// A device that has said that something is dragged cannot have it treated as something copied, or
/// the other way round: there is no time limit for one of them.
#[test]
fn what_is_dragged_is_not_what_is_copied() {
    let (device, mut peer) = device_with_peer();
    let offer = offer(5, ClipKind::Files);
    peer.control.send(Msg::Clipboard(offer)).unwrap();
    thread::sleep(Duration::from_millis(300));
    assert_eq!(device.engine.drop_here(5), None);
    peer.send([Bulk::Pull {
        id: 1,
        token: 9,
        kind: ClipKind::Files,
    }]);
    let first: Bulk = peer.bulk.rx.recv().unwrap();
    assert!(matches!(first, Bulk::Stop { id: 1 }), "{first:?}");
}

#[test]
#[ignore = "takes half a minute"]
fn a_paste_cannot_be_drawn_out() {
    let (device, mut peer) = device_with_peer();
    let offer = offer(5, ClipKind::Html);
    peer.control.send(Msg::Clipboard(offer)).unwrap();
    thread::sleep(Duration::from_millis(300));
    let engine = device.engine.clone();
    let paste = thread::spawn(move || engine.paste(5, ClipKind::Html));
    let begun = Instant::now();
    let id = next_pull(&mut peer);
    peer.send([start(id, "", 200_000_000)]);
    while !paste.is_finished() {
        assert!(begun.elapsed() < Duration::from_secs(33), "still waiting");
        peer.send([data(id, b"x")]);
        thread::sleep(Duration::from_secs(1));
    }
    assert_eq!(paste.join().unwrap(), None);
}

#[test]
fn nobody_can_offer_what_was_copied_here() {
    let (device, mut peer) = device_with_peer();
    device.engine.copied(offer(42, ClipKind::Files));
    let copied = peer.hear(|m| match m {
        Msg::Clipboard(offer) => Some(offer),
        _ => None,
    });
    // Another device in between can do that, too, if its connection is faster.
    peer.control.send(Msg::Clipboard(copied)).unwrap();
    thread::sleep(Duration::from_millis(300));
    assert_eq!(device.engine.paste(42, ClipKind::Files), None);
    peer.send([Bulk::Pull {
        id: 1,
        token: 42,
        kind: ClipKind::Files,
    }]);
    let answer: Bulk = peer.bulk.rx.recv().unwrap();
    assert!(matches!(answer, Bulk::Stop { id: 1 }), "{answer:?}");
}

/// Connected to two others, one below it and one on its right.
fn device_between(below: &Identity, right: &Identity) -> (Device, Peer, Peer) {
    let me = Identity::generate();
    let key = platform::protect(&me.to_bytes()).unwrap();
    let paired = |name| serde_json::json!({ "name": name, "address": null });
    let device = Device::start_with(
        "alpha",
        serde_json::json!({
            "key": encode_hex(&key),
            "paired": {
                below.id.to_string(): paired("below"), right.id.to_string(): paired("right"),
            },
            "layout": { "rev": 1, "cells": {
                me.id.to_string(): [0, 0],
                below.id.to_string(): [0, 1],
                right.id.to_string(): [1, 0],
            } },
        }),
    );
    let connect = |who, name: &str| {
        let peer = Peer::connect(&device, who);
        peer.control.send(Msg::Name(name.into())).unwrap();
        let screens = Msg::Screens(platform::input::desktop());
        peer.control.send(screens).unwrap();
        wait_for(&peer);
        peer
    };
    let (below, right) = (connect(below, "below"), connect(right, "right"));
    (device, below, right)
}

/// Until the device has dealt with everything that was sent to it.
fn wait_for(peer: &Peer) {
    let sent = random_u64();
    peer.control.send(Msg::Ping { sent }).unwrap();
    peer.hear(|m| (m == Msg::Pong { sent }).then_some(()));
}

/// Only the engine is told about this. The real pointer stays where it is.
fn push_over_the_right_edge(device: &Device) -> Option<DeviceId> {
    let screens = platform::input::desktop().screens;
    let last = screens.iter().max_by_key(|s| s.x + s.w).unwrap();
    let from = (last.x + last.w - 1, last.y + last.h / 2);
    let to = (from.0 + 20, from.1);
    device.engine.input(Event::Move { from, to });
    device.engine.view().focus
}

/// It gets everything that is typed here. If it could send that back, nobody would notice.
#[test]
fn whoever_gets_the_keyboard_cannot_type_here_at_the_same_time() {
    let (below, right) = (Identity::generate(), Identity::generate());
    let (device, below, peer) = device_between(&below, &right);
    // Does nothing, because it does not turn.
    let input = || Msg::Input(Input::Wheel { dx: 0, dy: 0 });
    assert_eq!(push_over_the_right_edge(&device), Some(right.id));
    below.control.send(input()).unwrap();
    wait_for(&below);
    assert_eq!(device.engine.view().focus, Some(right.id), "not this one");
    peer.control.send(input()).unwrap();
    wait_for(&peer);
    assert_eq!(device.engine.view().focus, None);
}

#[test]
fn nobody_takes_the_place_of_another_device_unnoticed() {
    let (below, right) = (Identity::generate(), Identity::generate());
    let (device, peer, _right) = device_between(&below, &right);
    let arrange = |cells: [(DeviceId, (i32, i32)); 3]| {
        thread::sleep(Duration::from_millis(5)); // Each one has to be newer.
        let (rev, cells) = (now_ms(), cells.into());
        let layout = Layout { rev, cells };
        peer.control.send(Msg::Layout(layout)).unwrap();
        wait_for(&peer);
    };
    let me = device.id();
    // The same as before, only somewhere else on the grid.
    arrange([(me, (5, 5)), (below.id, (5, 6)), (right.id, (6, 5))]);
    assert_eq!(device.engine.view().notice, None);

    // It cannot hide behind the name of the other one either.
    peer.control.send(Msg::Name("right".into())).unwrap();
    arrange([(me, (0, 0)), (below.id, (1, 0)), (right.id, (2, 0))]);
    assert_eq!(push_over_the_right_edge(&device), Some(below.id));
    let notice = device.until("a warning", |v| v.notice);
    let from = "“right (2)” sent this, but it may come from another computer. If it was not you, remove the one that did it. Now: ";
    let before = "On the right: “right (2)”, “right”.";
    assert_eq!(notice, format!("{from}{before}"));

    // Changing it back before the user has read this is no way out, and neither is doing it more
    // often than a message can tell.
    let (left, right_side, up, down) = ((-1, 0), (1, 0), (0, -1), (0, 1));
    for (below_at, right_at) in [
        (up, right_side),
        (up, left),
        (up, down),
        (down, left),
        (down, up),
        (left, up),
        (left, down),
        (left, right_side),
        (right_side, up),
        (down, right_side),
    ] {
        arrange([(me, (0, 0)), (below.id, below_at), (right.id, right_at)]);
    }
    let now = "On the right: “right”. Below: “right (2)”.";
    let notice = device.until("another warning", |v| {
        v.notice
            .filter(|notice| *notice != format!("{from}{before}"))
    });
    assert!(
        notice.starts_with(&format!("{from}{now} Before that: ")),
        "{notice}"
    );
    assert_eq!(notice.matches("Before that").count(), 8, "{notice}");
    assert!(
        notice.ends_with(" There were even more changes."),
        "{notice}"
    );
}

/// Somebody may have removed the other device there, but not here.
#[test]
fn what_one_device_has_copied_is_not_passed_on_to_another() {
    let (below, right) = (Identity::generate(), Identity::generate());
    let (device, below, right) = device_between(&below, &right);
    let mut offer = offer(5, ClipKind::Text);
    offer.text = Some("only for alpha".into());
    right.control.send(Msg::Clipboard(offer)).unwrap();
    wait_for(&right);
    device
        .engine
        .command(Command::Rename("the next thing".into()));
    let next = below.hear(|m| matches!(m, Msg::Clipboard(_) | Msg::Name(_)).then_some(m));
    assert!(matches!(next, Msg::Name(_)), "{next:?}");
}

/// The end of a transfer on one connection could hide what still arrives on the other.
#[test]
fn there_is_only_one_connection_for_files() {
    let me = Identity::generate();
    let device = Device::start_paired_with("alpha", me.id);
    let session = random_u64();
    let _control = introduce(&device, &me, Purpose::Control { session });
    let mut first = introduce(&device, &me, Purpose::Bulk { session }).0;
    first.tx.send(&start(7, "", 3)).unwrap();
    device.until("shown", |v| v.transfers.into_iter().next());
    let mut second = introduce(&device, &me, Purpose::Bulk { session }).0;
    second.tx.send(&Bulk::Done { id: 7 }).unwrap();
    for message in [file(7, "hidden.dll", 3, 0), data(7, b"MZ!")] {
        let _ = first.tx.send(&message);
    }
    thread::sleep(Duration::from_millis(300));
    assert!(received(&device).is_empty());
}

/// A stranger can announce a device with an address of their own, or take over the one that it had,
/// and pass everything on to the real one. They cannot read it, but would be in between.
#[test]
fn nobody_can_be_in_between_unnoticed() {
    let me = Identity::generate();
    let device = Device::start_paired_with("alpha", me.id);
    let dial = |dialled: Option<(Ipv4Addr, bool)>, port| {
        let stream = TcpStream::connect(("127.0.0.1", device.engine.port())).unwrap();
        let mut link = Link::connect(stream, &me, soon()).unwrap();
        let hello = Hello {
            version: VERSION,
            name: "other".into(),
            port,
            purpose: Purpose::Control { session: 5 },
        };
        match dialled {
            Some((at, directly)) => {
                let at = at.into();
                link.tx.send(&(hello, Dialled { at, directly })).unwrap();
            }
            None => link.tx.send(&hello).unwrap(),
        }
        (link.rx.recv::<Reply>().unwrap(), link)
    };
    let config = || fs::read_to_string(device.dir.join("config.json")).unwrap();
    let elsewhere = Ipv4Addr::new(127, 0, 0, 2);
    assert_eq!(dial(Some((elsewhere, true)), 1111).0, Reply::Refused);
    assert!(!device.other().online);

    // With a router in between, or from an older version. But that may be somebody else.
    for (dialled, port) in [(Some((elsewhere, false)), 2222), (None, 3333)] {
        let (reply, _link) = dial(dialled, port);
        assert!(matches!(reply, Reply::Welcome { .. }), "{reply:?}");
    }
    let (reply, _link) = dial(Some((Ipv4Addr::LOCALHOST, true)), 4444);
    assert!(matches!(reply, Reply::Welcome { .. }), "{reply:?}");
    let config = config();
    assert!(config.contains("127.0.0.1:4444"));
    assert!(
        !["1111", "2222", "3333"]
            .iter()
            .any(|port| config.contains(&format!(":{port}\"")))
    );
}
