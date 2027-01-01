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
    geometry::{Desktop, Side},
    guard::Guard,
    id::{DeviceId, clean_name, random_u64},
    layout::Cell,
    log,
    log::now_ms,
    outbox::{Next, Outbox},
    pins, platform,
    proto::{
        Bulk, Button, Checked, ClipKind, ClipOffer, Dialled, Hello, Input, Key, Msg, Purpose,
        Reply, VERSION, Video,
    },
    router::{Event, Outcome, Pointer, Router},
    screen::Monitor,
    secure::{Identity, Link},
    transfer::Received,
};
use anyhow::{Context, Result, anyhow, bail, ensure};
use std::{
    collections::{BTreeSet, HashMap, HashSet},
    net::{IpAddr, Shutdown, SocketAddr, TcpListener, TcpStream},
    path::{Path, PathBuf},
    sync::{
        Arc, Condvar, Mutex, MutexGuard,
        atomic::{AtomicU32, AtomicU64, Ordering::Relaxed},
        mpsc::{Sender, SyncSender},
    },
    thread,
    time::{Duration, Instant},
};

const BEACON_EVERY: Duration = Duration::from_secs(3);
const NEARBY_FOR: Duration = Duration::from_secs(10);
/// After this long, a device that could be reached without anybody in between would have been heard.
const NO_OTHER_WAY: Duration = Duration::from_secs(10);
const PING_EVERY: Duration = Duration::from_secs(1);
/// Nothing received for this long means the other device is gone.
const SILENCE: Duration = Duration::from_secs(4);
/// A device that was removed has this long to receive the message about it and hang up.
const GOODBYE: Duration = Duration::from_secs(2);
const MAX_NEARBY: usize = 64;
/// How many addresses are kept for each of them.
const MAX_ADDRESSES: usize = 4;
/// How long the user has to read what has happened to the arrangement before they are told more.
const TELL_EVERY: Duration = Duration::from_secs(10);
/// How often to answer devices that ask who is there. Every device hears each answer.
const ANSWER_EVERY: Duration = Duration::from_millis(500);
/// Anyone on the network can connect, so limit how many are talked to at once, and for how long.
/// None of them can take up all the places, and there is always one for devices that are paired.
const MAX_GREETING: usize = 32;
const MAX_GREETING_EACH: usize = 8;
const GREET_FOR: Duration = Duration::from_secs(10);
/// How many failed connections are logged per minute.
const MAX_LOGGED: u32 = 10;

pub struct Engine {
    identity: Identity,
    /// Only if the background process has more rights than the user's other programs.
    guard: Option<Arc<dyn Guard>>,
    dir: PathBuf,
    port: u16,
    config: Mutex<Config>,
    router: Mutex<Router>,
    peers: Mutex<HashMap<DeviceId, Peer>>,
    redial: Mutex<HashMap<DeviceId, Redial>>,
    /// Those that could only be reached through somebody in between, since the program was started,
    /// and where that one is. It takes a while to find that out.
    behind_router: Mutex<HashMap<DeviceId, SocketAddr>>,
    nearby: Mutex<HashMap<DeviceId, Nearby>>,
    pairing: Mutex<pairing::Pairings>,
    transfers: Mutex<Vec<transfers::Transfer>>,
    /// Clipboard contents we asked for, by transfer id.
    pulls: Mutex<HashMap<u64, transfers::Pull>>,
    /// Token of the current clipboard offer, and the device it came from. That is this one if
    /// something was copied here, so that nobody can offer the same to it again.
    clip_source: Mutex<Option<(u64, DeviceId)>>,
    /// The same for files being dragged here.
    drag_source: Mutex<Option<(u64, DeviceId)>>,
    dragged: (Mutex<Option<transfers::Dragged>>, Condvar),
    /// Screens of other devices that are ready to be shown here.
    shown_screens: Mutex<HashMap<DeviceId, screen::Shown>>,
    /// Devices whose video this one cannot cope with.
    hopeless_screens: Mutex<HashSet<DeviceId>>,
    /// Held while those that are shown are changed to match the settings.
    viewer_update: Mutex<()>,
    /// This device's screen, by the video link that asked for it.
    shared_screens: Mutex<HashMap<u64, screen::Shared>>,
    monitors: Mutex<Vec<Monitor>>,
    /// The monitors that other devices know about. Held while they are told, so that the latest
    /// ones arrive last.
    told_screens: Mutex<Desktop>,
    telling: Mutex<Telling>,
    window: view::Window,
    /// Set to make `maintain` look for devices right away.
    look: (Mutex<bool>, Condvar),
    /// How many connections from each address have not introduced themselves yet.
    greeting: Mutex<HashMap<IpAddr, usize>>,
    /// When this minute began, and how many connections have failed in it.
    failed: Mutex<(Option<Instant>, u32)>,
    /// When a device that asked who is there was answered last.
    answered: Mutex<Option<Instant>>,
    last_awake: AtomicU64,
}

/// A connection that has not introduced itself yet.
struct Greeting {
    engine: Arc<Engine>,
    from: IpAddr,
}

impl Drop for Greeting {
    fn drop(&mut self) {
        let mut greeting = self.engine.greeting.lock().unwrap();
        if let Some(count) = greeting.get_mut(&self.from) {
            *count -= 1;
            if *count == 0 {
                greeting.remove(&self.from);
            }
        }
    }
}

/// A connected device.
struct Peer {
    session: u64,
    outbox: Arc<Outbox>,
    bulk: Option<SyncSender<Bulk>>,
    video: Option<VideoLink>,
    /// How to open that link, on the device that opened the others.
    video_dial: Option<(SocketAddr, Redial)>,
    control: TcpStream,
    bulk_stream: Option<TcpStream>,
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
    /// Since when somebody is in between at the address where the device was last time.
    passed_on_since: Option<Instant>,
}

/// The other device does not want to be reached this way.
#[derive(Debug)]
struct Refused;

impl std::fmt::Display for Refused {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        f.write_str("refused")
    }
}

impl std::error::Error for Refused {}

/// Whether the user is being told that another device has changed the arrangement.
#[derive(Default)]
struct Telling {
    is_on: bool,
    next: Option<Changes>,
}

#[derive(Default)]
struct Changes {
    by: BTreeSet<DeviceId>,
    /// How the arrangement was after each of them. It may have been changed back.
    seen: BTreeSet<String>,
    has_more: bool,
}

/// A device that announces itself. Anybody can announce any device, so each address could be that of
/// somebody else, and none of them makes the others be forgotten.
struct Nearby {
    /// What it has said last.
    beacon: Beacon,
    /// Where it has done so, and when. The last address is the newest one.
    addresses: Vec<(SocketAddr, Instant)>,
}

impl Nearby {
    fn address(&self) -> SocketAddr {
        self.addresses.last().expect("there is always one").0
    }

    fn heard_at(&mut self, address: SocketAddr) {
        self.addresses.retain(|(old, _)| old.ip() != address.ip());
        if self.addresses.len() >= MAX_ADDRESSES {
            self.addresses.remove(0);
        }
        self.addresses.push((address, Instant::now()));
    }
}

impl Engine {
    pub fn start(dir: &Path, desktop: Desktop, guard: Option<Arc<dyn Guard>>) -> Result<Arc<Self>> {
        let approved = guard.as_ref().map(|g| g.approved()).transpose();
        let approved = approved.context("reading which devices are approved")?;
        let (mut config, identity) = Config::load(dir, approved.as_ref())?;
        let unapproved = config.unapproved.join(", ");
        if let (Some(guard), Some(mut devices)) = (&guard, approved) {
            // Whoever was removed while this could not write there would be trusted again if another
            // program put them back into the settings.
            let count = devices.len();
            devices.retain(|id| config.paired.contains_key(id));
            if devices.len() < count
                && let Err(e) = guard.set_approved(&devices)
            {
                log!("removed devices are still approved: {e:#}");
            }
        }
        let monitors = platform::screen::monitors();
        if pins::fix_places(&mut config, identity.id, &monitors) {
            config.save();
        }
        log!(
            "starting {} as {:?}",
            env!("CARGO_PKG_VERSION"),
            identity.id
        );
        let old = dir.join(transfers::PASTE_FOLDER);
        let _ = platform::with_normal_rights(|| Ok(std::fs::remove_dir_all(old)?));

        // The port is announced, so any free one will do if the usual one is taken.
        let listen_on = config.listen_on;
        let listener = TcpListener::bind((listen_on, config.port))
            .or_else(|_| TcpListener::bind((listen_on, 0)))
            .context("opening a network port")?;

        let engine = Arc::new(Self {
            port: listener.local_addr()?.port(),
            told_screens: Mutex::new(desktop.clone()),
            telling: Default::default(),
            router: Mutex::new(Router::new(
                identity.id,
                desktop,
                config.layout.clone(),
                config.settings.switch_at_edges,
            )),
            config: Mutex::new(config),
            identity,
            guard,
            dir: dir.to_owned(),
            peers: Default::default(),
            redial: Default::default(),
            behind_router: Default::default(),
            nearby: Default::default(),
            pairing: Default::default(),
            transfers: Default::default(),
            pulls: Default::default(),
            clip_source: Default::default(),
            drag_source: Default::default(),
            dragged: Default::default(),
            shown_screens: Default::default(),
            hopeless_screens: Default::default(),
            viewer_update: Default::default(),
            shared_screens: Default::default(),
            monitors: Mutex::new(monitors),
            window: Default::default(),
            look: Default::default(),
            greeting: Default::default(),
            failed: Default::default(),
            answered: Default::default(),
            last_awake: 0.into(),
        });

        if !unapproved.is_empty() {
            log!("removed devices that are not approved");
            engine.notice(format!(
                "These devices were removed, because another program could have added them: \
                 {unapproved}. Connect them again if they are yours."
            ));
        }

        engine.spawn("listen", move |e| {
            for stream in listener.incoming().flatten() {
                if let Ok(address) = stream.peer_addr()
                    && let Some(greeting) = e.begin_greeting(address.ip())
                {
                    e.spawn("accept", move |e| e.accept(stream, greeting));
                }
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
    /// its name. The others would not answer it, so there is no use in asking them either.
    fn announce(&self, query: bool, missing: bool) {
        let beacon = {
            let config = self.config();
            let open = config.settings.discoverable;
            if config.listen_on.is_loopback() || !(open || missing) {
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
            // Anybody can make up any number of devices. That must not hide the paired ones.
            if nearby.len() >= MAX_NEARBY && !nearby.contains_key(&id) && !paired {
                return;
            }
            let address = SocketAddr::new(ip, beacon.port);
            let new = Nearby {
                beacon: beacon.clone(),
                addresses: vec![],
            };
            let nearby = nearby.entry(id).or_insert(new);
            nearby.beacon = beacon;
            nearby.heard_at(address);
            !known
        };
        if appeared {
            self.refresh();
        }
        let missing = paired && !self.is_connected(id);
        if query && self.may_answer() {
            self.announce(false, missing);
        }
        if missing {
            if appeared
                && let Some(state) = self.redial.lock().unwrap().get_mut(&id)
                && let Some(next) = &mut state.next
            {
                // It was just switched on: forget earlier failures. This never postpones anything,
                // because it may be somebody else who only pretends to be that device.
                state.failures = 0;
                *next = (*next).min(Instant::now() + self.head_start(id).max(PING_EVERY));
            }
            self.redial_if_due(id);
        }
    }

    fn may_answer(&self) -> bool {
        let mut answered = self.answered.lock().unwrap();
        let is_due = answered.is_none_or(|at| at.elapsed() >= ANSWER_EVERY);
        if is_due {
            *answered = Some(Instant::now());
        }
        is_due
    }

    /// Both devices want to reconnect. The one with the lower id goes first; the other steps in
    /// only if that does not work, for example because of a firewall.
    fn head_start(&self, id: DeviceId) -> Duration {
        if self.identity.id < id {
            Duration::ZERO
        } else {
            Duration::from_secs(3)
        }
    }

    fn drop_stale_nearby(&self) {
        let removed = {
            let mut nearby = self.nearby.lock().unwrap();
            let before = nearby.len();
            nearby.retain(|_, n| {
                n.addresses.retain(|(_, seen)| seen.elapsed() < NEARBY_FOR);
                !n.addresses.is_empty()
            });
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
            let now = Instant::now();
            let next = *state.next.get_or_insert(now + self.head_start(id));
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
        let announced = || -> Vec<_> {
            let nearby = self.nearby.lock().unwrap();
            let addresses = nearby.get(&id).into_iter().flat_map(|n| &n.addresses);
            addresses.map(|(address, _)| *address).collect()
        };
        let saved = self
            .config()
            .paired
            .get(&id)
            .context("no longer paired")?
            .address;
        // Anybody can announce any device. Where it was last time comes first, because there it has
        // proven who it is.
        let others = announced().into_iter().filter(|a| Some(*a) != saved);
        let mut last = anyhow!("no known address");
        let mut is_passed_on = false;
        for address in saved.into_iter().chain(others) {
            match self.dial_at(id, address, true) {
                Ok(()) => {
                    self.behind_router.lock().unwrap().remove(&id);
                    return Ok(());
                }
                Err(_) if self.is_connected(id) => return Ok(()), // The other one was faster.
                Err(e) => {
                    is_passed_on |= Some(address) == saved && e.is::<Refused>();
                    last = e;
                }
            }
            if !self.config().paired.contains_key(&id) {
                return Err(last);
            }
        }

        // The user may have typed in the address of a router that passes this on. But it can also be
        // somebody who has taken over that address. Then the device announces another one.
        let is_long = {
            let mut redial = self.redial.lock().unwrap();
            let since = &mut redial.entry(id).or_default().passed_on_since;
            *since = is_passed_on.then(|| since.unwrap_or_else(Instant::now));
            since.is_some_and(|since| since.elapsed() >= NO_OTHER_WAY)
        };
        let Some(saved) = saved.filter(|_| is_passed_on) else {
            return Err(last);
        };
        if announced().iter().any(|a| a.ip() != saved.ip()) {
            self.behind_router.lock().unwrap().remove(&id);
            return Err(last);
        }
        let known = self.behind_router.lock().unwrap().get(&id).copied();
        if !is_long && known != Some(saved) {
            return Err(last);
        }
        self.dial_at(id, saved, false)?;
        self.behind_router.lock().unwrap().insert(id, saved);
        Ok(())
    }

    fn dial_at(self: &Arc<Self>, id: DeviceId, address: SocketAddr, directly: bool) -> Result<()> {
        let session = random_u64();
        let purpose = Purpose::Control { session };
        let (control, reply, checked) = self.open(address, directly, Some(id), purpose)?;
        match reply {
            Reply::Welcome { name } => {
                let is_there = checked == Some(Checked(true));
                self.remember(id, &name, is_there.then_some(address));
            }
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
            Reply::Refused => return Err(Refused.into()),
        }
        self.add_peer(control, session, None)?;

        let bulk = self
            .open(address, directly, Some(id), Purpose::Bulk { session })
            .and_then(|(link, reply, _)| {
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
    /// `directly` if nobody may be in between. See `Dialled`.
    fn open(
        &self,
        address: SocketAddr,
        directly: bool,
        expected: Option<DeviceId>,
        purpose: Purpose,
    ) -> Result<(Link, Reply, Option<Checked>)> {
        let stream = TcpStream::connect_timeout(&address, Duration::from_secs(2))?;
        let mut link = Link::connect(stream, &self.identity, Instant::now() + GREET_FOR)?;
        ensure!(
            expected.is_none_or(|id| id == link.peer),
            "another device answered"
        );
        // The newest connection wins, and this one may have been held up by somebody in between.
        let is_late = matches!(purpose, Purpose::Control { .. }) && self.is_connected(link.peer);
        ensure!(!is_late, "it is connected already");
        let name = self.config().name.clone();
        let hello = Hello {
            version: VERSION,
            name,
            port: self.port,
            purpose,
        };
        let at = address.ip();
        link.tx.send(&(hello, Dialled { at, directly }))?;
        let (reply, checked) = link.rx.recv_with()?;
        Ok((link, reply, checked))
    }

    /// Nothing if there are too many already.
    fn begin_greeting(self: &Arc<Self>, from: IpAddr) -> Option<Greeting> {
        let is_known = {
            let config = self.config();
            let mut addresses = config.paired.values().filter_map(|p| p.address);
            addresses.any(|address| address.ip() == from)
        };
        let mut greeting = self.greeting.lock().unwrap();
        let all: usize = greeting.values().sum();
        let same = greeting.get(&from).copied().unwrap_or(0);
        if same >= MAX_GREETING_EACH || (all >= MAX_GREETING && !is_known) {
            return None;
        }
        greeting.insert(from, same + 1);
        Some(Greeting {
            engine: self.clone(),
            from,
        })
    }

    fn accept(self: Arc<Self>, stream: TcpStream, greeting: Greeting) {
        let Err(error) = self.greet(stream, greeting) else {
            return;
        };
        // Anybody can cause this, so they must not be able to fill the log.
        let mut failed = self.failed.lock().unwrap();
        let (since, count) = &mut *failed;
        if since.is_none_or(|t| t.elapsed() > Duration::from_secs(60)) {
            (*since, *count) = (Some(Instant::now()), 0);
        }
        *count += 1;
        match *count {
            ..=MAX_LOGGED => log!("incoming connection: {error:#}"),
            count if count == MAX_LOGGED + 1 => log!("more incoming connections have failed"),
            _ => {}
        }
    }

    fn greet(self: &Arc<Self>, stream: TcpStream, greeting: Greeting) -> Result<()> {
        let ip = stream.peer_addr()?.ip();
        let mut link = Link::accept(stream, &self.identity, Instant::now() + GREET_FOR)?;
        let (hello, dialled) = link.rx.recv_with::<Hello, Dialled>()?;
        if hello.version != VERSION {
            return link.tx.send(&Reply::WrongVersion);
        }
        // Anybody can announce this device, or take over the address that it had before, and pass
        // everything on to it. They cannot read it, but could cut it off at any time.
        let here = link.stream().local_addr()?.ip().to_canonical();
        let is_direct = dialled.is_some_and(|d| d.at.to_canonical() == here);
        if !is_direct && dialled.is_some_and(|d| d.directly) {
            link.tx.send(&Reply::Refused)?;
            bail!("somebody is in between");
        }
        let id = link.peer;
        let name = clean_name(&hello.name);
        // Otherwise, this is where the one in between is.
        let address = is_direct.then(|| SocketAddr::new(ip, hello.port));
        let welcome = Reply::Welcome {
            name: self.config().name.clone(),
        };
        let paired = self.config().paired.contains_key(&id);
        match hello.purpose {
            Purpose::Pair => {
                let welcome = (welcome, Checked(is_direct));
                self.accept_pairing(link, welcome, name, address, greeting)
            }
            _ if !paired => link.tx.send(&Reply::NotPaired),
            Purpose::Control { session } => {
                self.remember(id, &name, address);
                self.add_peer(link, session, Some((welcome, Checked(is_direct))))
            }
            Purpose::Bulk { session } => self.add_bulk(link, session, Some(welcome)),
            Purpose::Video { session } => self.add_video(link, session, Some(welcome)),
        }
    }

    /// `address` is where it is, if that is certain enough to look there first the next time.
    fn remember(&self, id: DeviceId, name: &str, address: Option<SocketAddr>) {
        let mut config = self.config();
        let name = config.name_for(id, name);
        if let Some(paired) = config.paired.get_mut(&id) {
            let new = Paired {
                name,
                address: address.or(paired.address),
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
            if let Err(e) = self.approve(id, false) {
                log!("{id:?} is still approved: {e:#}");
            }
            config.paired.remove(&id);
            config.layout.remove(id);
            config.save();
            config.layout.clone()
        };
        self.behind_router.lock().unwrap().remove(&id);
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
        greeting: Option<(Reply, Checked)>,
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
            bulk_stream: None,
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
                    return tx.abort();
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
                self.come_home_from(id);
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
            // Without it, the two still work together. Hanging up would not make it any better,
            // because the next thing the other device sends is the same again.
            Msg::Layout(layout) if !layout.is_valid() => log!("{id:?} sent an invalid layout"),
            Msg::Layout(layout) => {
                let me = self.identity.id;
                let (layout, is_different) = {
                    let mut config = self.config();
                    ensure!(config.paired.contains_key(&id), "no longer paired");
                    if !config.layout.is_replaced_by(&layout) {
                        return Ok(());
                    }
                    let before = config.layout.seen_from(me);
                    config.layout.adopt(me, layout);
                    config.tidy_layout(me);
                    config.save();
                    // With only one other device, there is none that it could take the place of.
                    let is_different =
                        config.paired.len() > 1 && config.layout.seen_from(me) != before;
                    (config.layout.clone(), is_different)
                };
                self.router.lock().unwrap().set_layout(layout);
                self.update_viewers();
                self.refresh();
                if is_different {
                    self.tell_arrangement(id);
                }
            }
            Msg::Clipboard(offer) => self.offered(id, offer),
            Msg::Drag { token, x, y } => {
                self.come_home_from(id);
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
                let name = config.name_for(id, &name);
                if let Some(paired) = config.paired.get_mut(&id) {
                    paired.name = name;
                    config.save();
                }
                drop(config);
                self.refresh();
            }
        }
        Ok(())
    }

    /// The user does not see that the keyboard leads to another device now than it did before, and
    /// could type a password there. So they are told, whoever has changed it.
    fn tell_arrangement(self: &Arc<Self>, by: DeviceId) {
        {
            let now = self.places();
            let mut telling = self.telling.lock().unwrap();
            let changes = telling.next.get_or_insert_default();
            changes.by.insert(by);
            if changes.seen.len() < 8 {
                changes.seen.insert(now);
            } else {
                changes.has_more |= !changes.seen.contains(&now);
            }
            if std::mem::replace(&mut telling.is_on, true) {
                return; // The user needs the time to read what they have just been told.
            }
        }
        self.spawn("arrangement", move |e| {
            loop {
                let next = {
                    let mut telling = e.telling.lock().unwrap();
                    telling.is_on = telling.next.is_some();
                    telling.next.take()
                };
                let Some(changes) = next else { return };
                e.show_arrangement(changes);
                thread::sleep(TELL_EVERY);
            }
        });
    }

    /// What is on which side of this device, the nearest one first. The others count, too: the
    /// pointer gets there if that one is off.
    fn places(&self) -> String {
        let config = self.config();
        let places = config.layout.seen_from(self.identity.id);
        let distance = |side, (x, y): Cell| match side {
            Side::Left if y == 0 => -x,
            Side::Right if y == 0 => x,
            Side::Up if x == 0 => -y,
            Side::Down if x == 0 => y,
            _ => 0,
        };
        let sides = [
            (Side::Left, "On the left"),
            (Side::Right, "On the right"),
            (Side::Up, "Above"),
            (Side::Down, "Below"),
        ];
        let sides = sides.into_iter().filter_map(|(side, label)| {
            let there = places.iter().map(|(id, cell)| (distance(side, *cell), id));
            let mut there: Vec<_> = there.filter(|(distance, _)| *distance > 0).collect();
            there.sort();
            let names = there.iter().filter_map(|(_, id)| config.paired.get(id));
            let names: Vec<_> = names.map(|paired| format!("“{}”", paired.name)).collect();
            (!names.is_empty()).then(|| format!("{label}: {}.", names.join(", ")))
        });
        let sides: Vec<_> = sides.collect();
        if sides.is_empty() {
            return "No computer is next to this one.".into();
        }
        sides.join(" ")
    }

    fn show_arrangement(&self, mut changes: Changes) {
        let by = changes
            .by
            .iter()
            .map(|id| format!("“{}”", self.name_of(*id)));
        let (by, now) = (by.collect::<Vec<_>>().join(" and "), self.places());
        // The system cuts off long messages, so what matters most comes first.
        let mut text = format!(
            "{by} sent this, but it may come from another computer. If it was not you, remove the one that did it. Now: {now}"
        );
        changes.seen.remove(&now);
        for places in changes.seen {
            text += &format!(" Before that: {places}");
        }
        if changes.has_more {
            text += " There were even more changes.";
        }
        let title = "Your computers were rearranged";
        platform::notify(title, &text, |h| h.open_window());
        self.notice(text);
    }

    /// Brings the pointer and the keyboard back if they are on this device. What it gets from here
    /// must not come back as its own input, or it could read along without anybody noticing.
    fn come_home_from(&self, id: DeviceId) {
        let pointer = {
            let mut router = self.router.lock().unwrap();
            if router.focus() != Some(id) {
                return;
            }
            router.release()
        };
        self.set_pointer(pointer);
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
            *self.clip_source.lock().unwrap() = Some((offer.token, self.identity.id));
            self.broadcast(&Msg::Clipboard(offer.without_private()), None);
        }
    }

    fn paste(&self, token: u64, kind: ClipKind) -> Option<Received> {
        let source = *self.clip_source.lock().unwrap();
        self.fetch(source, token, kind, Some(transfers::PASTE_FOR))
    }

    fn drop_here(&self, token: u64) -> Option<Received> {
        let source = *self.drag_source.lock().unwrap();
        self.fetch(source, token, ClipKind::Files, None)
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
            let pointer = router.release();
            router.forget_held();
            pointer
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
        for stream in self
            .bulk_stream
            .into_iter()
            .chain(self.video.map(|v| v.stream))
        {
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{id::encode_hex, ipc::ToWindow};
    use serde::Serialize;
    use std::net::Ipv4Addr;

    /// Anybody on the network can claim to be a paired device that is somewhere else.
    #[test]
    fn made_up_announcements_do_not_keep_a_paired_device_away() {
        // Whoever has the lower id is the first to connect. This one has to wait, which used to
        // start over with every announcement.
        let friend = DeviceId([0; 32]);
        let there = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = there.local_addr().unwrap();
        let elsewhere = TcpListener::bind("127.0.0.1:0").unwrap();

        let dir = std::env::temp_dir().join(format!("unborder-test-{:x}", random_u64()));
        std::fs::create_dir_all(&dir).unwrap();
        let key = platform::protect(&Identity::generate().to_bytes()).unwrap();
        let config = serde_json::json!({
            "name": "alpha", "listen_on": "127.0.0.1", "port": 0, "key": encode_hex(&key),
            "paired": { friend.to_string(): { "name": "beta", "address": address } },
        });
        std::fs::write(dir.join("config.json"), config.to_string()).unwrap();
        let engine = Engine::start(&dir, platform::input::desktop(), None).unwrap();

        let start = Instant::now();
        there.set_nonblocking(true).unwrap();
        for i in 0.. {
            let beacon = Beacon {
                id: friend,
                name: i.to_string(),
                port: elsewhere.local_addr().unwrap().port(),
                query: true,
                open: true,
            };
            engine.heard(beacon, address.ip());
            if there.accept().is_ok() {
                break;
            }
            assert!(start.elapsed() < Duration::from_secs(6), "never tried");
            thread::sleep(Duration::from_millis(50));
        }
        for i in 0..2 * MAX_NEARBY as u8 {
            let beacon = Beacon {
                id: DeviceId([i + 1; 32]),
                name: "stranger".into(),
                port: 1,
                query: false,
                open: true,
            };
            engine.heard(beacon, address.ip());
        }
        assert!(engine.nearby.lock().unwrap().len() <= MAX_NEARBY);
        std::fs::remove_dir_all(dir).unwrap();
    }

    /// Paired with a device that is part of the test.
    fn paired_with(friend: DeviceId) -> (Arc<Engine>, PathBuf) {
        paired_with_one_at(friend, None)
    }

    fn paired_with_one_at(friend: DeviceId, address: Option<SocketAddr>) -> (Arc<Engine>, PathBuf) {
        let dir = std::env::temp_dir().join(format!("unborder-test-{:x}", random_u64()));
        std::fs::create_dir_all(&dir).unwrap();
        let key = platform::protect(&Identity::generate().to_bytes()).unwrap();
        let config = serde_json::json!({
            "name": "alpha", "listen_on": "127.0.0.1", "port": 0, "key": encode_hex(&key),
            "paired": { friend.to_string(): { "name": "beta", "address": address } },
        });
        std::fs::write(dir.join("config.json"), config.to_string()).unwrap();
        let engine = Engine::start(&dir, platform::input::desktop(), None).unwrap();
        (engine, dir)
    }

    fn announce(engine: &Arc<Engine>, id: DeviceId, at: &TcpListener) {
        let address = at.local_addr().unwrap();
        let beacon = Beacon {
            id,
            name: "beta".into(),
            port: address.port(),
            query: false,
            open: true,
        };
        engine.heard(beacon, address.ip());
    }

    fn accept_within(listener: &TcpListener, limit: Duration) -> Option<TcpStream> {
        listener.set_nonblocking(true).unwrap();
        let start = Instant::now();
        while start.elapsed() < limit {
            if let Ok((stream, _)) = listener.accept() {
                stream.set_nonblocking(false).unwrap();
                return Some(stream);
            }
            thread::sleep(Duration::from_millis(10));
        }
        None
    }

    #[test]
    fn a_made_up_address_does_not_replace_the_real_one() {
        let friend = DeviceId([0; 32]);
        let (engine, dir) = paired_with(friend);
        let real = TcpListener::bind("127.0.0.1:0").unwrap();
        let strangers: Vec<_> = (2..5)
            .map(|i| TcpListener::bind((format!("127.0.0.{i}"), 0)).unwrap())
            .collect();
        announce(&engine, friend, &real);
        for _ in 0..10 {
            strangers.iter().for_each(|s| announce(&engine, friend, s));
        }
        assert!(accept_within(&real, Duration::from_secs(8)).is_some());
        std::fs::remove_dir_all(dir).unwrap();
    }

    /// As the other device would answer. Returns what it has been told about where it is.
    fn answer(at: &TcpListener, me: &Identity, reply: &impl Serialize) -> Option<Dialled> {
        let stream = accept_within(at, Duration::from_secs(10))?;
        let until = Instant::now() + Duration::from_secs(5);
        let mut link = Link::accept(stream, me, until).unwrap();
        let (_, dialled) = link.rx.recv_with::<Hello, Dialled>().unwrap();
        link.tx.send(reply).unwrap();
        // It stays open until the other end has read this.
        let _ = link.rx.recv::<Hello>();
        dialled
    }

    fn welcome() -> Reply {
        Reply::Welcome {
            name: "beta".into(),
        }
    }

    /// The user can have typed in the address of a router that passes everything on. But it could
    /// also be somebody who has taken over the address, so it takes a while.
    #[test]
    fn somebody_in_between_is_only_fine_if_there_is_no_other_way() {
        let friend = Identity::generate();
        let there = TcpListener::bind("127.0.0.1:0").unwrap();
        let (_, dir) = paired_with_one_at(friend.id, Some(there.local_addr().unwrap()));
        let refused = || answer(&there, &friend, &Reply::Refused).unwrap();
        assert!(refused().directly);
        let start = Instant::now();
        while refused().directly {}
        assert!(start.elapsed() > NO_OTHER_WAY - Duration::from_secs(1));
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn whoever_has_the_old_address_does_not_get_in_between() {
        let friend = Identity::generate();
        let stranger = TcpListener::bind("127.0.0.2:0").unwrap();
        let real = TcpListener::bind("127.0.0.1:0").unwrap();
        let saved = stranger.local_addr().unwrap();
        let (engine, dir) = paired_with_one_at(friend.id, Some(saved));
        let passed_on = || answer(&stranger, &friend, &Reply::Refused).unwrap();
        assert!(passed_on().directly);
        // Nothing has been heard of the real one until now.
        announce(&engine, friend.id, &real);
        assert!(passed_on().directly);
        assert!(answer(&real, &friend, &(welcome(), Checked(true))).is_some());
        std::fs::remove_dir_all(dir).unwrap();
    }

    /// Versions before 1.0.1 do not check whether somebody is in between.
    #[test]
    fn an_address_is_only_stored_if_the_device_itself_is_there() {
        let friend = Identity::generate();
        for (reply, is_stored) in [(Checked(true), true), (Checked(false), false)] {
            let there = TcpListener::bind("127.0.0.1:0").unwrap();
            let (engine, dir) = paired_with(friend.id);
            announce(&engine, friend.id, &there);
            answer(&there, &friend, &(welcome(), reply)).unwrap();
            let stored = engine.config().paired[&friend.id].address;
            assert_eq!(stored.is_some(), is_stored);
            std::fs::remove_dir_all(dir).unwrap();
        }
        let there = TcpListener::bind("127.0.0.1:0").unwrap();
        let (engine, dir) = paired_with(friend.id);
        announce(&engine, friend.id, &there);
        answer(&there, &friend, &welcome()).unwrap();
        assert_eq!(engine.config().paired[&friend.id].address, None);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn a_device_that_has_removed_this_one_is_only_asked_once() {
        let friend = Identity::generate();
        let one = TcpListener::bind("127.0.0.1:0").unwrap();
        let other = TcpListener::bind("127.0.0.2:0").unwrap();
        let (engine, dir) = paired_with(friend.id);
        announce(&engine, friend.id, &one);
        announce(&engine, friend.id, &other);
        answer(&one, &friend, &Reply::NotPaired).unwrap();
        assert!(accept_within(&other, Duration::from_secs(3)).is_none());
        let notice = engine.view().notice.unwrap();
        assert!(notice.starts_with("beta is no longer paired"), "{notice}");
        std::fs::remove_dir_all(dir).unwrap();
    }

    /// The request can be over before the window is there. It still must not take the keyboard.
    #[test]
    fn a_window_that_nobody_has_opened_knows_that() {
        let (engine, dir) = paired_with(DeviceId([0; 32]));
        let first = |engine: &Arc<Engine>| {
            let window = engine.window_opened().unwrap();
            let first = engine.next_update(window);
            engine.window_closed(window);
            first
        };
        assert!(!engine.call_window(ToWindow::Appear));
        assert!(matches!(first(&engine), Some(ToWindow::Appear)));
        assert!(matches!(first(&engine), Some(ToWindow::View(_))));
        // The user was faster.
        assert!(!engine.call_window(ToWindow::Appear));
        assert!(!engine.call_window(ToWindow::Focus));
        assert!(matches!(first(&engine), Some(ToWindow::View(_))));
        // It was closed before it could be told.
        let window = engine.window_opened().unwrap();
        assert!(engine.call_window(ToWindow::Appear));
        engine.window_closed(window);
        assert!(matches!(first(&engine), Some(ToWindow::View(_))));
        std::fs::remove_dir_all(dir).unwrap();
    }

    /// Somebody can hold up a connection until the two have found each other, and would be in between
    /// if it was still used then.
    #[test]
    fn a_connection_that_comes_too_late_replaces_nothing() {
        let friend = Identity::generate();
        let (engine, dir) = paired_with(friend.id);
        let soon = || Instant::now() + Duration::from_secs(5);
        let stranger = TcpListener::bind("127.0.0.2:0").unwrap();
        announce(&engine, friend.id, &stranger);
        let held_up = accept_within(&stranger, Duration::from_secs(8)).expect("a connection");

        let direct = TcpStream::connect(("127.0.0.1", engine.port())).unwrap();
        let mut direct = Link::connect(direct, &friend, soon()).unwrap();
        let hello = Hello {
            version: VERSION,
            name: "beta".into(),
            port: 1,
            purpose: Purpose::Control { session: 1 },
        };
        let (at, directly) = (Ipv4Addr::LOCALHOST.into(), true);
        direct.tx.send(&(hello, Dialled { at, directly })).unwrap();
        let reply: Reply = direct.rx.recv().unwrap();
        assert!(matches!(reply, Reply::Welcome { .. }), "{reply:?}");

        let mut late = Link::accept(held_up, &friend, soon()).unwrap();
        assert!(late.rx.recv::<Hello>().is_err(), "it hangs up");
        assert!(engine.is_connected(friend.id));
        let address = engine.config().paired[&friend.id].address;
        assert_eq!(address, Some("127.0.0.1:1".parse().unwrap()));
        std::fs::remove_dir_all(dir).unwrap();
    }
}
