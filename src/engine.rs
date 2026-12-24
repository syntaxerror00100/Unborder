//! The background process: keeps paired devices connected and passes everything between the
//! network, the router and the platform. Pairing, file transfers and the window's view of
//! all this are in the submodules.

mod pairing;
mod screen;
mod transfers;
mod view;

use crate::{
    config::{Config, Paired},
    discovery::{self, Beacon},
    geometry::Desktop,
    id::{DeviceId, clean_name, random_u64},
    log,
    log::now_ms,
    outbox::{Next, Outbox},
    platform,
    proto::{
        Bulk, Button, ClipKind, ClipOffer, Hello, Input, Key, Msg, Purpose, Reply, VERSION, Video,
    },
    router::{Event, Outcome, Pointer, Router},
    screen::Monitor,
    secure::{Identity, Link},
    transfer::Received,
};
use anyhow::{Context, Result, anyhow, bail, ensure};
use std::{
    collections::{HashMap, HashSet},
    net::{IpAddr, Shutdown, SocketAddr, TcpListener, TcpStream},
    path::{Path, PathBuf},
    sync::{
        Arc, Condvar, Mutex, MutexGuard,
        atomic::{AtomicU32, AtomicU64, AtomicUsize, Ordering::Relaxed},
        mpsc::{Sender, SyncSender},
    },
    thread,
    time::{Duration, Instant},
};

const BEACON_EVERY: Duration = Duration::from_secs(3);
const NEARBY_FOR: Duration = Duration::from_secs(10);
const PING_EVERY: Duration = Duration::from_secs(1);
/// Nothing received for this long means the other device is gone.
const SILENCE: Duration = Duration::from_secs(4);
/// A device that was removed has this long to receive the message about it and hang up.
const GOODBYE: Duration = Duration::from_secs(2);
const MAX_NEARBY: usize = 64;
/// Anyone on the network can connect, so limit how many are talked to at once.
const MAX_GREETING: usize = 16;

pub struct Engine {
    identity: Identity,
    dir: PathBuf,
    port: u16,
    config: Mutex<Config>,
    router: Mutex<Router>,
    peers: Mutex<HashMap<DeviceId, Peer>>,
    redial: Mutex<HashMap<DeviceId, Redial>>,
    nearby: Mutex<HashMap<DeviceId, Nearby>>,
    pairing: Mutex<Option<pairing::Pairing>>,
    patience: Mutex<pairing::Patience>,
    transfers: Mutex<Vec<transfers::Transfer>>,
    /// Clipboard contents we asked for, by transfer id.
    pulls: Mutex<HashMap<u64, transfers::Pull>>,
    /// Token of the current clipboard offer, and the device it came from.
    clip_source: Mutex<Option<(u64, DeviceId)>>,
    /// The same for files being dragged here.
    drag_source: Mutex<Option<(u64, DeviceId)>>,
    dragged: (Mutex<Option<transfers::Dragged>>, Condvar),
    /// Screens of other devices that are ready to be shown here.
    shown_screens: Mutex<HashMap<DeviceId, screen::Shown>>,
    /// Held while those are changed to match the settings.
    viewer_update: Mutex<()>,
    /// This device's screen, by the video link that asked for it.
    shared_screens: Mutex<HashMap<u64, screen::Shared>>,
    monitors: Mutex<Vec<Monitor>>,
    /// The monitors that other devices know about. Held while they are told, so that the latest
    /// ones arrive last.
    told_screens: Mutex<Desktop>,
    window: view::Window,
    /// Set to make `maintain` look for devices right away.
    look: (Mutex<bool>, Condvar),
    greeting: AtomicUsize,
    last_awake: AtomicU64,
}

/// A connected device.
struct Peer {
    session: u64,
    outbox: Arc<Outbox>,
    bulk: Option<SyncSender<Bulk>>,
    video: Option<VideoLink>,
    /// How to open that link, on the device that opened the others.
    video_dial: Option<(SocketAddr, Redial)>,
    /// The control link, and the others except for video.
    control: TcpStream,
    streams: Vec<TcpStream>,
    latency: Arc<AtomicU32>,
}

/// The link for the picture of a screen. Older versions do not have it, and it can break and come
/// back while the others last.
struct VideoLink {
    id: u64,
    queue: Sender<Video>,
    stream: TcpStream,
}

#[derive(Default)]
struct Redial {
    busy: bool,
    failures: u32,
    next: Option<Instant>,
}

struct Nearby {
    beacon: Beacon,
    address: SocketAddr,
    seen: Instant,
}

impl Engine {
    pub fn start(dir: &Path, desktop: Desktop) -> Result<Arc<Self>> {
        let (config, identity) = Config::load(dir)?;
        log!(
            "starting {} as {:?}",
            env!("CARGO_PKG_VERSION"),
            identity.id
        );
        let _ = std::fs::remove_dir_all(dir.join(transfers::PASTE_FOLDER));

        // The port is announced, so any free one will do if the usual one is taken.
        let listen_on = config.listen_on;
        let listener = TcpListener::bind((listen_on, config.port))
            .or_else(|_| TcpListener::bind((listen_on, 0)))
            .context("opening a network port")?;

        let engine = Arc::new(Self {
            port: listener.local_addr()?.port(),
            told_screens: Mutex::new(desktop.clone()),
            router: Mutex::new(Router::new(
                identity.id,
                desktop,
                config.layout.clone(),
                config.settings.switch_at_edges,
            )),
            config: Mutex::new(config),
            identity,
            dir: dir.to_owned(),
            peers: Default::default(),
            redial: Default::default(),
            nearby: Default::default(),
            pairing: Default::default(),
            patience: Default::default(),
            transfers: Default::default(),
            pulls: Default::default(),
            clip_source: Default::default(),
            drag_source: Default::default(),
            dragged: Default::default(),
            shown_screens: Default::default(),
            viewer_update: Default::default(),
            shared_screens: Default::default(),
            monitors: Mutex::new(platform::screen::monitors()),
            window: Default::default(),
            look: Default::default(),
            greeting: 0.into(),
            last_awake: 0.into(),
        });

        engine.spawn("listen", move |e| {
            for stream in listener.incoming().flatten() {
                e.spawn("accept", move |e| e.accept(stream));
            }
        });
        if !listen_on.is_loopback() {
            match discovery::listen() {
                Ok(socket) => engine.spawn("discover", move |e| {
                    while let Ok((beacon, ip)) = discovery::receive(&socket) {
                        e.heard(beacon, ip);
                    }
                }),
                Err(e) => engine.notice(format!("Nearby devices cannot be found: {e}")),
            }
        }
        engine.spawn("maintain", Self::maintain);
        Ok(engine)
    }

    pub fn id(&self) -> DeviceId {
        self.identity.id
    }

    pub fn port(&self) -> u16 {
        self.port
    }

    fn spawn(self: &Arc<Self>, name: &str, run: impl FnOnce(Arc<Self>) + Send + 'static) {
        let engine = self.clone();
        thread::Builder::new()
            .name(name.into())
            .spawn(move || run(engine))
            .expect("starting a thread");
    }

    fn config(&self) -> MutexGuard<'_, Config> {
        self.config.lock().unwrap()
    }

    fn name_of(&self, id: DeviceId) -> String {
        self.config()
            .paired
            .get(&id)
            .map_or_else(|| "A device".into(), |p| p.name.clone())
    }

    fn is_connected(&self, id: DeviceId) -> bool {
        self.peers.lock().unwrap().contains_key(&id)
    }

    // -----------------------------------------------------------------------------------
    // Finding devices and staying connected

    /// Announces this device and reconnects paired ones, for as long as the program runs.
    fn maintain(self: Arc<Self>) {
        let mut announced = None::<Instant>;
        let mut query = true;
        loop {
            let missing: Vec<DeviceId> = {
                let config = self.config();
                let peers = self.peers.lock().unwrap();
                config
                    .paired
                    .keys()
                    .filter(|id| !peers.contains_key(id))
                    .copied()
                    .collect()
            };
            if query || announced.is_none_or(|t| t.elapsed() >= BEACON_EVERY) {
                announced = Some(Instant::now());
                self.announce(query, !missing.is_empty());
            }
            for id in missing {
                self.redial_if_due(id);
            }
            self.redial_videos();
            self.drop_stale_nearby();

            let (flag, wake) = &self.look;
            let wait = Duration::from_secs(1);
            let (mut flag, _) = wake
                .wait_timeout_while(flag.lock().unwrap(), wait, |look| !*look)
                .unwrap();
            query = std::mem::take(&mut *flag);
        }
    }

    fn look_around(&self) {
        *self.look.0.lock().unwrap() = true;
        self.look.1.notify_one();
    }

    /// A hidden device only announces itself while a paired one is missing, and then without
    /// its name.
    fn announce(&self, query: bool, missing: bool) {
        let beacon = {
            let config = self.config();
            let open = config.settings.discoverable;
            if config.listen_on.is_loopback() || !(open || missing || query) {
                return;
            }
            let name = if open {
                config.name.clone()
            } else {
                String::new()
            };
            Beacon {
                id: self.identity.id,
                name,
                port: self.port,
                query,
                open,
            }
        };
        discovery::announce(&beacon);
    }

    fn heard(self: &Arc<Self>, beacon: Beacon, ip: IpAddr) {
        let id = beacon.id;
        let paired = self.config().paired.contains_key(&id);
        if id == self.identity.id || !(beacon.open || paired) {
            return;
        }
        let query = beacon.query;
        let appeared = {
            let mut nearby = self.nearby.lock().unwrap();
            let known = nearby
                .get(&id)
                .is_some_and(|n| n.beacon.name == beacon.name);
            if nearby.len() >= MAX_NEARBY && !nearby.contains_key(&id) {
                return;
            }
            let address = SocketAddr::new(ip, beacon.port);
            nearby.insert(
                id,
                Nearby {
                    beacon,
                    address,
                    seen: Instant::now(),
                },
            );
            !known
        };
        if appeared {
            self.refresh();
        }
        let missing = paired && !self.is_connected(id);
        if query {
            self.announce(false, missing);
        }
        if missing {
            if appeared {
                // It was just switched on: forget earlier failures.
                self.redial.lock().unwrap().entry(id).or_default().next = None;
            }
            self.redial_if_due(id);
        }
    }

    fn drop_stale_nearby(&self) {
        let removed = {
            let mut nearby = self.nearby.lock().unwrap();
            let before = nearby.len();
            nearby.retain(|_, n| n.seen.elapsed() < NEARBY_FOR);
            nearby.len() != before
        };
        if removed {
            self.refresh();
        }
    }

    fn redial_if_due(self: &Arc<Self>, id: DeviceId) {
        {
            let mut redial = self.redial.lock().unwrap();
            let state = redial.entry(id).or_default();
            // Both devices want to reconnect. The one with the lower id goes first; the
            // other steps in only if that does not work, for example because of a firewall.
            let wait = if self.identity.id < id {
                Duration::ZERO
            } else {
                Duration::from_secs(3)
            };
            let now = Instant::now();
            let next = *state.next.get_or_insert(now + wait);
            if state.busy || now < next {
                return;
            }
            state.busy = true;
        }
        self.spawn("dial", move |e| {
            let result = e.dial(id);
            if let Err(error) = &result {
                log!("connecting to {id:?}: {error:#}");
            }
            let mut redial = e.redial.lock().unwrap();
            let state = redial.entry(id).or_default();
            state.busy = false;
            state.failures = if result.is_ok() {
                0
            } else {
                state.failures + 1
            };
            let delay = Duration::from_secs(1 << state.failures.min(3));
            state.next = Some(Instant::now() + delay);
        });
    }

    fn dial(self: &Arc<Self>, id: DeviceId) -> Result<()> {
        let announced = self.nearby.lock().unwrap().get(&id).map(|n| n.address);
        let saved = self
            .config()
            .paired
            .get(&id)
            .context("no longer paired")?
            .address;
        let mut addresses: Vec<_> = announced.into_iter().chain(saved).collect();
        addresses.dedup();

        let mut last = anyhow!("no known address");
        for address in addresses {
            match self.dial_at(id, address) {
                Ok(()) => return Ok(()),
                Err(e) => last = e,
            }
        }
        Err(last)
    }

    fn dial_at(self: &Arc<Self>, id: DeviceId, address: SocketAddr) -> Result<()> {
        let session = random_u64();
        let (control, reply) = self.open(address, Some(id), Purpose::Control { session })?;
        match reply {
            Reply::Welcome { name } => self.remember(id, &name, address),
            Reply::NotPaired => {
                // It has proven its identity, so this really is the device that forgot us.
                let name = self.name_of(id);
                self.forget(id);
                self.notice(format!("{name} is no longer paired with this device."));
                bail!("not paired any more");
            }
            Reply::WrongVersion => {
                self.notice(format!(
                    "{} uses a different version of Unborder.",
                    self.name_of(id)
                ));
                bail!("different version");
            }
            Reply::Refused => bail!("refused"),
        }
        self.add_peer(control, session, None)?;

        let bulk = self
            .open(address, Some(id), Purpose::Bulk { session })
            .and_then(|(link, reply)| {
                ensure!(matches!(reply, Reply::Welcome { .. }), "refused: {reply:?}");
                self.add_bulk(link, session, None)
            });
        if bulk.is_err() {
            self.remove_peer(id, session); // Half a connection is no use; try again.
        }
        bulk.context("opening the bulk link")?;

        if let Some(peer) = self.peers.lock().unwrap().get_mut(&id)
            && peer.session == session
        {
            peer.video_dial = Some((address, Redial::default()));
        }
        self.redial_videos();
        Ok(())
    }

    /// Connects and introduces this device.
    fn open(
        &self,
        address: SocketAddr,
        expected: Option<DeviceId>,
        purpose: Purpose,
    ) -> Result<(Link, Reply)> {
        let stream = TcpStream::connect_timeout(&address, Duration::from_secs(2))?;
        let mut link = Link::connect(stream, &self.identity)?;
        ensure!(
            expected.is_none_or(|id| id == link.peer),
            "another device answered"
        );
        let name = self.config().name.clone();
        link.tx.send(&Hello {
            version: VERSION,
            name,
            port: self.port,
            purpose,
        })?;
        let reply = link.rx.recv()?;
        Ok((link, reply))
    }

    fn accept(self: Arc<Self>, stream: TcpStream) {
        if self.greeting.fetch_add(1, Relaxed) < MAX_GREETING
            && let Err(e) = self.greet(stream)
        {
            log!("incoming connection: {e:#}");
        }
        self.greeting.fetch_sub(1, Relaxed);
    }

    fn greet(self: &Arc<Self>, stream: TcpStream) -> Result<()> {
        let ip = stream.peer_addr()?.ip();
        let mut link = Link::accept(stream, &self.identity)?;
        let hello: Hello = link.rx.recv()?;
        if hello.version != VERSION {
            return link.tx.send(&Reply::WrongVersion);
        }
        let id = link.peer;
        let name = clean_name(&hello.name);
        let address = SocketAddr::new(ip, hello.port);
        let welcome = Reply::Welcome {
            name: self.config().name.clone(),
        };
        let paired = self.config().paired.contains_key(&id);
        match hello.purpose {
            Purpose::Pair => self.accept_pairing(link, welcome, name, address),
            _ if !paired => link.tx.send(&Reply::NotPaired),
            Purpose::Control { session } => {
                self.remember(id, &name, address);
                self.add_peer(link, session, Some(welcome))
            }
            Purpose::Bulk { session } => self.add_bulk(link, session, Some(welcome)),
            Purpose::Video { session } => self.add_video(link, session, Some(welcome)),
        }
    }

    fn remember(&self, id: DeviceId, name: &str, address: SocketAddr) {
        let mut config = self.config();
        if let Some(paired) = config.paired.get_mut(&id) {
            let new = Paired {
                name: clean_name(name),
                address: Some(address),
                ..paired.clone()
            };
            if *paired != new {
                *paired = new;
                config.save();
            }
        }
    }

    /// Removes a device from this side only.
    fn forget(self: &Arc<Self>, id: DeviceId) {
        let layout = {
            let mut config = self.config();
            config.paired.remove(&id);
            config.layout.remove(id);
            config.save();
            config.layout.clone()
        };
        self.router.lock().unwrap().set_layout(layout);
        // The device should hang up when it is told. That is not left to it, though: from here on,
        // nothing it sends has any effect, and soon it cannot send anything either.
        let peer = self.peers.lock().unwrap().remove(&id);
        let Some(peer) = peer else {
            self.update_viewers();
            self.refresh();
            return;
        };
        if let Some(video) = &peer.video {
            self.shared_screens.lock().unwrap().remove(&video.id);
        }
        let control = peer.dismiss();
        self.spawn("goodbye", move |_| {
            thread::sleep(GOODBYE);
            let _ = control.shutdown(Shutdown::Both);
        });
        self.clean_up_after(id);
    }

    // -----------------------------------------------------------------------------------
    // Connected devices

    /// `greeting` is sent once the device is registered, so that whatever it does next finds
    /// it there.
    fn add_peer(
        self: &Arc<Self>,
        mut link: Link,
        session: u64,
        greeting: Option<Reply>,
    ) -> Result<()> {
        let id = link.peer;
        let outbox = Arc::new(Outbox::default());
        let latency = Arc::new(AtomicU32::new(0));
        link.rx.set_timeout(Some(SILENCE))?;
        let peer = Peer {
            session,
            outbox: outbox.clone(),
            bulk: None,
            video: None,
            video_dial: None,
            control: link.stream().try_clone()?,
            streams: vec![],
            latency: latency.clone(),
        };
        {
            // It may have been removed since it introduced itself. Checked while holding the lock,
            // so that `forget` comes either before this or finds the new connection.
            let config = self.config();
            ensure!(config.paired.contains_key(&id), "no longer paired");
            // The newest connection wins: an older one may be dead without us knowing yet.
            if let Some(old) = self.peers.lock().unwrap().insert(id, peer) {
                old.disconnect();
            }
        }
        if let Some(Err(e)) = greeting.map(|reply| link.tx.send(&reply)) {
            self.remove_peer(id, session);
            return Err(e);
        }
        log!("{id:?} connected");
        {
            let _told = self.told_screens.lock().unwrap();
            let desktop = self.router.lock().unwrap().desktop().clone();
            outbox.push(Msg::Screens(desktop));
        }
        outbox.push(Msg::Layout(self.config().layout.clone()));

        let (mut tx, mut rx) = (link.tx, link.rx);
        let queue = outbox.clone();
        self.spawn("send", move |_| {
            platform::input::raise_thread_priority();
            loop {
                let message = match queue.pop(PING_EVERY) {
                    Next::Message(message) => message,
                    Next::Idle => Msg::Ping { sent: now_us() },
                    Next::Closed => break,
                };
                if tx.send(&message).is_err() {
                    break;
                }
            }
            tx.close();
        });
        self.spawn("receive", move |e| {
            platform::input::raise_thread_priority();
            let mut held = Held::default();
            let error = loop {
                let message = rx.recv::<Msg>();
                let handled = message.and_then(|m| {
                    ensure!(!outbox.is_closed(), "closed by this device");
                    e.received(id, m, &outbox, &latency, &mut held)
                });
                if let Err(error) = handled {
                    break error;
                }
            };
            held.release();
            log!("{id:?} disconnected: {error:#}");
            e.remove_peer(id, session);
        });
        self.refresh();
        Ok(())
    }

    fn remove_peer(self: &Arc<Self>, id: DeviceId, session: u64) {
        {
            let mut peers = self.peers.lock().unwrap();
            if peers.get(&id).is_none_or(|p| p.session != session) {
                return; // Already replaced by a newer connection.
            }
            peers.remove(&id).expect("just found").disconnect();
        }
        self.clean_up_after(id);
    }

    /// For a device that is no longer connected.
    fn clean_up_after(self: &Arc<Self>, id: DeviceId) {
        let pointer = self.router.lock().unwrap().remove_peer(id);
        self.set_pointer(pointer);
        // Whatever it had promised cannot be delivered any more.
        self.pulls.lock().unwrap().retain(|_, pull| pull.from != id);
        self.redial.lock().unwrap().remove(&id);
        self.update_viewers();
        self.refresh();
    }

    fn received(
        self: &Arc<Self>,
        id: DeviceId,
        message: Msg,
        outbox: &Arc<Outbox>,
        latency: &AtomicU32,
        held: &mut Held,
    ) -> Result<()> {
        match message {
            Msg::Input(input) => {
                held.track(input);
                platform::input::inject(input);
                self.stay_awake();
            }
            Msg::Enter { x, y } => {
                // Someone else is steering now, so this device's own pointer comes home.
                let pointer = self.router.lock().unwrap().release();
                self.set_pointer(pointer);
                platform::input::show_pointer_without_mouse(true);
                platform::input::inject(Input::Move { x, y });
                self.last_awake.store(0, Relaxed);
                self.stay_awake();
            }
            Msg::Leave => held.release(),
            Msg::Ping { sent } => outbox.push(Msg::Pong { sent }),
            Msg::Pong { sent } => {
                let measured = now_us().saturating_sub(sent).min(10_000_000) as u32;
                let old = latency.load(Relaxed);
                let smooth = if old == 0 {
                    measured
                } else {
                    (old * 3 + measured) / 4
                };
                latency.store(smooth.max(1), Relaxed);
                self.refresh();
            }
            Msg::Screens(desktop) => {
                ensure!(desktop.is_valid(), "invalid screens");
                self.router
                    .lock()
                    .unwrap()
                    .set_peer(id, outbox.clone(), desktop);
            }
            Msg::Layout(layout) => {
                ensure!(layout.is_valid(), "invalid layout");
                let layout = {
                    let mut config = self.config();
                    ensure!(config.paired.contains_key(&id), "no longer paired");
                    if layout.rev <= config.layout.rev {
                        return Ok(());
                    }
                    let old = config.layout.clone();
                    config.layout.adopt(self.identity.id, layout);
                    self.settle_pins(&mut config, &old);
                    config.save();
                    config.layout.clone()
                };
                self.router.lock().unwrap().set_layout(layout);
                self.update_viewers();
                self.refresh();
            }
            Msg::Clipboard(offer) => self.offered(id, offer),
            Msg::Drag { token, x, y } => {
                *self.drag_source.lock().unwrap() = Some((token, id));
                if platform::drag::begin(token, (x, y)) {
                    let press = Input::Button {
                        button: Button::Left,
                        down: true,
                    };
                    held.track(press);
                    platform::input::inject(press);
                }
            }
            Msg::Lock => platform::lock_screen(),
            Msg::Unpair => {
                let name = self.name_of(id);
                self.forget(id);
                self.notice(format!("{name} removed this device."));
            }
            Msg::Name(name) => {
                let mut config = self.config();
                if let Some(paired) = config.paired.get_mut(&id) {
                    paired.name = clean_name(&name);
                    config.save();
                }
                drop(config);
                self.refresh();
            }
        }
        Ok(())
    }

    /// Sends to every connected device except the given one.
    fn broadcast(&self, message: &Msg, except: Option<DeviceId>) {
        for (id, peer) in self.peers.lock().unwrap().iter() {
            if Some(*id) != except {
                peer.outbox.push(message.clone());
            }
        }
    }

    /// Never call this while holding the router: moving the pointer can wait for the input
    /// thread, which may itself be waiting for the router.
    fn set_pointer(&self, pointer: Option<Pointer>) {
        if let Some(pointer) = pointer {
            platform::input::set_pointer(pointer);
            self.refresh();
        }
        self.follow_pointer();
    }

    fn stay_awake(&self) {
        let now = now_ms();
        if now.saturating_sub(self.last_awake.load(Relaxed)) > 20_000 {
            self.last_awake.store(now, Relaxed);
            platform::power::stay_awake();
        }
    }
}

impl platform::Handler for Arc<Engine> {
    fn input(&self, event: Event) -> Outcome {
        if let Event::Button { button, down: true } = event
            && self.press_menu(button)
        {
            self.stay_awake();
            return Outcome {
                swallow: true,
                ..Default::default()
            };
        }
        let (outcome, arrived) = {
            let mut router = self.router.lock().unwrap();
            let before = router.focus();
            let outcome = router.handle(
                event,
                platform::input::is_pointer_confined,
                platform::drag::is_dragging,
            );
            let now = router.focus();
            (outcome, now.filter(|_| now != before))
        };
        if let Some((to, token)) = outcome.drag {
            *self.dragged.0.lock().unwrap() = Some(transfers::Dragged::new(to, token));
        }
        if outcome.swallow {
            self.follow_pointer();
            self.stay_awake();
        }
        if let Some(id) = arrived {
            // This may write a file, and the input thread must not wait for that.
            self.spawn("offer-screen", move |e| e.offer_screen(id));
        }
        if let Some(id) = outcome.pin {
            self.spawn("pin-screen", move |e| e.toggle_pin(id));
        }
        if !matches!(outcome.pointer, None | Some(Pointer::KeepAt(..))) {
            self.refresh();
        }
        if outcome.lock_all {
            self.broadcast(&Msg::Lock, None);
            platform::lock_screen();
        }
        outcome
    }

    fn copied(&self, offer: ClipOffer) {
        if self.config().settings.share_clipboard {
            *self.clip_source.lock().unwrap() = None;
            self.broadcast(&Msg::Clipboard(offer.without_private()), None);
        }
    }

    fn paste(&self, token: u64, kind: ClipKind) -> Option<Received> {
        self.fetch(token, kind)
    }

    fn dragged_out(&self, files: Vec<PathBuf>) {
        if let Some(dragged) = self.dragged.0.lock().unwrap().as_mut() {
            dragged.files.get_or_insert(files); // Only the first answer counts.
        }
        self.dragged.1.notify_all();
    }

    fn screens_changed(&self) {
        let desktop = platform::input::desktop();
        if desktop.is_valid() {
            self.router.lock().unwrap().set_monitors(desktop);
            self.announce_screens();
            self.update_monitors();
        }
    }

    fn locked(&self) {
        let pointer = {
            let mut router = self.router.lock().unwrap();
            router.forget_held();
            router.release()
        };
        self.set_pointer(pointer);
    }

    fn open_window(&self) {
        self.show_window();
    }

    fn show_received(&self) {
        platform::open_folder(&self.received_dir());
    }
}

impl Peer {
    fn disconnect(self) {
        let _ = self.dismiss().shutdown(Shutdown::Both);
    }

    /// Ends the connection, except that what is waiting on the control link is still delivered.
    /// Returns that link, which has to be shut down later.
    fn dismiss(self) -> TcpStream {
        self.outbox.close();
        for stream in self.streams.into_iter().chain(self.video.map(|v| v.stream)) {
            let _ = stream.shutdown(Shutdown::Both);
        }
        self.control
    }
}

/// Keys and buttons another device is holding down here. They are released when its pointer
/// leaves or the connection drops, so nothing can get stuck.
#[derive(Default)]
struct Held {
    keys: HashSet<Key>,
    buttons: HashSet<Button>,
}

impl Held {
    fn track(&mut self, input: Input) {
        match input {
            Input::Key { key, down: true } => drop(self.keys.insert(key)),
            Input::Key { key, down: false } => drop(self.keys.remove(&key)),
            Input::Button { button, down: true } => drop(self.buttons.insert(button)),
            Input::Button {
                button,
                down: false,
            } => drop(self.buttons.remove(&button)),
            _ => {}
        }
    }

    fn release(&mut self) {
        if self.buttons.contains(&Button::Left) {
            platform::drag::cancel(); // Otherwise this would drop the files.
        }
        for key in self.keys.drain() {
            platform::input::inject(Input::Key { key, down: false });
        }
        for button in self.buttons.drain() {
            platform::input::inject(Input::Button {
                button,
                down: false,
            });
        }
        platform::input::show_pointer_without_mouse(false);
    }
}

fn now_us() -> u64 {
    static START: std::sync::LazyLock<Instant> = std::sync::LazyLock::new(Instant::now);
    START.elapsed().as_micros() as u64
}
