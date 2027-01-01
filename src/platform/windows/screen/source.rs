//! Captures this device's screen for another one.

use super::{
    super::{input, lock, power},
    camera::{Capture, OtherCard},
    codec::{Encoder, MAX_PENDING},
    gpu::{Converter, Direction, Gpu},
    libraries::Media,
};
use crate::{
    geometry::Screen,
    lock::Session,
    log,
    proto::Video,
    screen::{Failure, Item, Outage, Pace, Picture, Size, encoded_size, max_ahead, picture_rate},
};
use anyhow::{Context, Result};
use std::{
    sync::{Arc, Condvar, Mutex, mpsc::Sender},
    thread,
    time::{Duration, Instant},
};
use windows::Win32::{
    Foundation::E_ACCESSDENIED,
    Graphics::{
        Direct3D11::ID3D11Texture2D,
        Dxgi::{Common::*, *},
    },
};

/// How long to wait for something new, if that is not urgent.
const LOOK: Duration = Duration::from_millis(100);

/// What this needs from the computer. The one in the tests is not real.
trait System: Send + Sync {
    /// The graphics card that this screen is connected to.
    fn gpu(&self, screen: &Screen) -> Result<Arc<Gpu>>;
    fn capture(&self, gpu: &Arc<Gpu>, size: Size) -> Result<Capture>;
    fn is_screen_on(&self) -> bool;
    fn session(&self) -> Session;
    /// See `lock::locked_since`.
    fn locked_since(&self) -> Option<Instant>;
    /// The time, for everything that the other device may only see for so long. In the tests it
    /// passes quicker.
    fn time(&self) -> Instant;
    /// See `lock::can_show`. Takes longer than the others, so it is only asked while the computer
    /// is locked. Without the service, everything is as before there was one.
    fn can_show(&self) -> bool;
    /// See `power::show_to_other`.
    fn show_to_other(&self);
}

struct Windows;

impl System for Windows {
    fn gpu(&self, screen: &Screen) -> Result<Arc<Gpu>> {
        Gpu::to_capture(screen)
    }

    fn capture(&self, gpu: &Arc<Gpu>, size: Size) -> Result<Capture> {
        Capture::start(gpu, size)
    }

    fn is_screen_on(&self) -> bool {
        power::is_screen_on()
    }

    fn session(&self) -> Session {
        lock::own_session()
    }

    fn locked_since(&self) -> Option<Instant> {
        lock::locked_since()
    }

    fn time(&self) -> Instant {
        Instant::now()
    }

    fn can_show(&self) -> bool {
        lock::can_show()
    }

    fn show_to_other(&self) {
        power::show_to_other();
    }
}

/// Exists as long as the other device may ask for the screen.
pub struct Source {
    shared: Arc<Shared>,
}

struct Shared {
    system: Box<dyn System>,
    state: Mutex<State>,
    changed: Condvar,
    link: Sender<Video>,
}

#[derive(Default)]
struct State {
    /// How much room there is for the picture at the other end.
    room: Size,
    prepare: bool,
    playing: bool,
    /// See `Video::Play`.
    visit: u64,
    /// The other device has stopped looking since the last task, even if it looks again by now. What
    /// it was not told until then does not count for the next visit.
    has_left: bool,
    /// The screen may be another one, or have another size, than when everything was set up.
    outdated: bool,
    /// How many pictures are on their way.
    ahead: u32,
    closed: bool,
}

struct Task {
    room: Size,
    playing: bool,
    visit: u64,
    has_left: bool,
    outdated: bool,
}

enum Turn {
    Send,
    Wait,
    Stop,
}

impl Source {
    /// `main` tells which screen to capture.
    pub fn start(link: Sender<Video>, main: impl Fn() -> Result<Screen> + Send + 'static) -> Self {
        Self::start_with(Box::new(Windows), link, main)
    }

    fn start_with(
        system: Box<dyn System>,
        link: Sender<Video>,
        main: impl Fn() -> Result<Screen> + Send + 'static,
    ) -> Self {
        let shared = Arc::new(Shared {
            system,
            state: Mutex::default(),
            changed: Condvar::new(),
            link,
        });
        let copy = shared.clone();
        let spawned = thread::Builder::new()
            .name("screen-source".into())
            .spawn(move || copy.run(main));
        if let Err(e) = spawned {
            log!("starting a thread: {e}");
        }
        Self { shared }
    }

    /// The other device asks for something.
    pub fn handle(&self, request: &Video) {
        if let Video::Play { visit, .. } = request
            && !self.may_go_dark(*visit)
        {
            self.shared.system.show_to_other();
        }
        let mut state = self.shared.state.lock().unwrap();
        match request {
            Video::Prepare(room) => {
                state.room = *room;
                state.prepare = true;
            }
            Video::Play { room, visit } => {
                let is_repeated = state.playing && (state.room, state.visit) == (*room, *visit);
                if is_repeated {
                    return;
                }
                state.room = *room;
                state.playing = true;
                state.visit = *visit;
                state.ahead = 0;
            }
            Video::Pause => (state.playing, state.has_left) = (false, true),
            Video::Taken => state.ahead = state.ahead.saturating_sub(1),
            _ => return,
        }
        self.shared.changed.notify_all();
    }

    /// Whether the display may turn off although somebody looks at it. A lock screen that stays on
    /// is of no use to them. It comes back when they do.
    fn may_go_dark(&self, visit: u64) -> bool {
        let is_known = {
            let state = self.shared.state.lock().unwrap();
            state.playing && state.visit == visit
        };
        let system = &self.shared.system;
        is_known && system.session() == Session::Locked && system.can_show()
    }

    /// Something about this device's monitors is different now.
    pub fn screens_changed(&self) {
        let mut state = self.shared.state.lock().unwrap();
        state.outdated = true;
        // Get ready again, if anybody has asked for that before.
        state.prepare |= state.room != Size::default();
        self.shared.changed.notify_all();
    }
}

impl Drop for Source {
    fn drop(&mut self) {
        self.shared.state.lock().unwrap().closed = true;
        self.shared.changed.notify_all();
    }
}

impl Shared {
    fn run(&self, main: impl Fn() -> Result<Screen>) {
        input::raise_thread_priority();
        let mut studio = None::<Studio>;
        let mut outage = Outage::default();
        while let Some(task) = self.next_task() {
            if task.has_left {
                outage.leave();
            }
            let mut work = || -> Result<()> {
                studio = studio
                    .take()
                    .filter(|s| s.room == task.room && !task.outdated);
                let studio = match &mut studio {
                    Some(studio) => studio,
                    // The old encoder is gone by now. Some graphics cards only allow a few.
                    none => none.insert(Studio::new(&*self.system, task.room, main()?)?),
                };
                if task.playing {
                    studio.play(self, task.visit, &mut outage)
                } else {
                    studio.warm_up(self)
                }
            };
            let Err(error) = work() else { continue };
            let session = self.system.session();
            let failure = Failure {
                item: if will_pass(&error) {
                    Item::Interrupted
                } else {
                    Item::Failed(reason(&error))
                },
                is_locked: session != Session::Unlocked,
                // If nobody looks, there is no picture that could stay, and no other try.
                can_return: task.playing && session == Session::Locked && self.system.can_show(),
            };
            studio = studio.filter(|studio| studio.is_fine(&error, failure.can_return));
            let retry = self.tell(&mut outage, failure, &format!("{error:#}"));
            let state = self.state.lock().unwrap();
            // Not if somebody has just come back, or something about the screens has changed.
            let is_same = |s: &mut State| !(s.closed || s.outdated) && s.visit == task.visit;
            let _ = self.changed.wait_timeout_while(state, retry, is_same);
        }
    }

    /// Tells the other device as much as it has to know. Gives how long to wait before the next try.
    fn tell(&self, outage: &mut Outage, failure: Failure, why: &str) -> Duration {
        let is_new = !outage.is_told(&failure.item);
        let (items, retry) = outage.failed(failure, self.system.time());
        if is_new && !items.is_empty() {
            log!("capturing the screen: {why}");
        }
        items.into_iter().for_each(|item| self.send(item));
        retry
    }

    /// For when nothing has failed, but nothing comes either. `start` is when that has begun. An old
    /// picture must not stay for longer because of that.
    fn check(&self, outage: &mut Outage, start: &mut Instant) {
        let now = self.system.time();
        if !outage.is_overdue(*start, now) {
            return;
        }
        if self.system.session() != Session::Locked || !self.system.can_show() {
            // A screen that is not locked may stay the same for as long as it likes.
            *start = now;
            return;
        }
        outage.count_from(*start);
        let failure = Failure {
            item: Item::Interrupted,
            is_locked: true,
            can_return: true,
        };
        self.tell(outage, failure, "nothing comes");
    }

    /// Waits until there is something to do. Nothing if this has been closed.
    fn next_task(&self) -> Option<Task> {
        let state = self.state.lock().unwrap();
        let mut state = self
            .changed
            .wait_while(state, |s| !(s.closed || s.playing || s.prepare))
            .unwrap();
        state.prepare = false;
        (!state.closed).then(|| Task {
            room: state.room,
            playing: state.playing,
            visit: state.visit,
            has_left: std::mem::take(&mut state.has_left),
            outdated: std::mem::take(&mut state.outdated),
        })
    }

    /// Whether another picture can be sent now.
    fn turn(&self, room: Size, visit: u64, max_ahead: u32) -> Turn {
        let state = self.state.lock().unwrap();
        let goes_on = state.playing && (state.room, state.visit) == (room, visit);
        if state.closed || state.outdated || !goes_on {
            return Turn::Stop;
        }
        if state.ahead >= max_ahead {
            // The other device or the network is busy. Pictures that cannot be sent in time
            // are never made; the next one shows everything that has changed since.
            drop(self.changed.wait_timeout(state, LOOK).unwrap());
            return Turn::Wait;
        }
        Turn::Send
    }

    /// Nothing is sent after this has been closed, because the other device would show it.
    fn send(&self, item: Item) {
        let mut state = self.state.lock().unwrap();
        if !state.closed {
            state.ahead += matches!(item, Item::Picture(_)) as u32;
            // If the link is gone, this will be closed any moment.
            item.send(&self.link);
        }
    }
}

/// What the other device tells its user. The log here says everything.
fn reason(error: &anyhow::Error) -> String {
    if error.is::<OtherCard>() {
        error.to_string()
    } else {
        format!("{error:#}")
    }
}

/// If the screen cannot be captured: whether that is because of what it shows, which can be the
/// lock screen, or how it is rotated. Otherwise the system wants to have everything made again.
fn is_only_forbidden(error: &anyhow::Error) -> bool {
    let code = error.downcast_ref::<windows::core::Error>();
    code.is_none_or(|e| e.code() == E_ACCESSDENIED)
}

/// The system does not go on capturing, for example because it shows another desktop.
fn is_lost(error: &anyhow::Error) -> bool {
    let code = error.downcast_ref::<windows::core::Error>();
    code.is_some_and(|e| e.code() == DXGI_ERROR_ACCESS_LOST)
}

/// Takes what nobody has seen yet. Everything after that is newer than the time that this gives.
fn catch_up(capture: &mut Capture, shared: &Shared) -> Result<Instant> {
    let now = Instant::now();
    while capture.next(Duration::ZERO, |item| shared.send(item))? {}
    Ok(now)
}

/// Things that happen now and then, like the lock screen or a new resolution.
fn will_pass(error: &anyhow::Error) -> bool {
    let code = error.downcast_ref::<windows::core::Error>();
    code.is_some_and(|e| {
        [
            E_ACCESSDENIED,
            DXGI_ERROR_ACCESS_LOST,
            DXGI_ERROR_ACCESS_DENIED,
            DXGI_ERROR_DEVICE_REMOVED,
            DXGI_ERROR_DEVICE_RESET,
            DXGI_ERROR_MODE_CHANGE_IN_PROGRESS,
            DXGI_ERROR_SESSION_DISCONNECTED,
        ]
        .contains(&e.code())
    })
}

/// Everything that takes a while to set up. It is kept while the pointer is elsewhere, so that
/// the first picture is there right away when it comes back.
struct Studio {
    room: Size,
    screen: Screen,
    size: Size,
    encoder: Encoder,
    converter: Converter,
    /// The screen, ready to be encoded. An encoder may still be reading the previous one.
    pictures: [ID3D11Texture2D; MAX_PENDING + 1],
    current: usize,
    /// The screen cannot be captured now, but nothing is wrong with any of this. It takes a lot of
    /// work to set up, so it is not done again and again while the device is locked.
    is_waiting: bool,
    /// The screen has been captured and sent since it was tried the last time.
    has_worked: bool,
    gpu: Arc<Gpu>,
    /// Has to be the last one to go.
    _media: Media,
}

impl Studio {
    fn new(system: &dyn System, room: Size, screen: Screen) -> Result<Self> {
        let media = Media::start().context("the media features of Windows are not installed")?;
        let gpu = system.gpu(&screen)?;
        let whole = (screen.w as u32, screen.h as u32);
        let size = encoded_size(whole, room);
        let rate = picture_rate(gpu.refresh_rate(), size);
        let picture = || gpu.texture(size, DXGI_FORMAT_NV12);
        Ok(Self {
            room,
            screen,
            size,
            encoder: Encoder::new(&gpu, size, rate)?,
            converter: Converter::new(&gpu, whole, size, Direction::ToVideo)?,
            pictures: [picture()?, picture()?, picture()?, picture()?],
            current: 0,
            is_waiting: false,
            has_worked: false,
            gpu,
            _media: media,
        })
    }

    /// Whether nothing is wrong with any of this, although capturing has failed.
    fn is_fine(&self, error: &anyhow::Error, can_return: bool) -> bool {
        // Another desktop has the input, and making everything again would take too long. If more
        // than that has changed, it does not work the next time either.
        let is_other_desktop = can_return && is_lost(error);
        self.is_waiting || is_other_desktop && self.has_worked
    }

    /// Sends a black picture. Nobody sees it, but the first one takes ten times as long as the
    /// others at both ends, and this way it is not the one that somebody is waiting for.
    fn warm_up(&mut self, shared: &Shared) -> Result<()> {
        self.send_black(shared, 0)?;
        Ok(())
    }

    /// This is a complete picture, so that nothing shines through of what was there before.
    fn send_black(&mut self, shared: &Shared, visit: u64) -> Result<bool> {
        let (w, h) = self.converter.from;
        let picture = self.gpu.texture((w, h), DXGI_FORMAT_B8G8R8A8_UNORM)?;
        let black = vec![0; w as usize * h as usize * 4];
        unsafe {
            let data = black.as_ptr().cast();
            let context = &self.gpu.context;
            context.UpdateSubresource(&picture, 0, None, data, w * 4, 0);
        }
        self.send(shared, visit, Some(&picture), true)
    }

    /// Encodes this picture of the screen, or the last one once more. `complete` if it must not
    /// depend on earlier ones. False if nothing was ready to be sent.
    fn send(
        &mut self,
        shared: &Shared,
        visit: u64,
        new: Option<&ID3D11Texture2D>,
        complete: bool,
    ) -> Result<bool> {
        if let Some(new) = new {
            self.current = (self.current + 1) % self.pictures.len();
            let (picture, (w, h)) = (&self.pictures[self.current], self.size);
            let (from, place) = (self.converter.from, (0, 0, w, h));
            self.converter.convert(new, 0, from, picture, place)?;
        }
        let picture = &self.pictures[self.current];
        let ready = self.encoder.encode(&self.gpu, picture, complete)?;
        let is_sent = !ready.is_empty();
        for data in ready {
            shared.send(Item::Picture(Picture {
                data,
                size: self.size,
                screen: self.screen,
                visit,
            }));
        }
        Ok(is_sent)
    }

    /// Sends the screen until the other device has seen enough.
    fn play(&mut self, shared: &Shared, visit: u64, outage: &mut Outage) -> Result<()> {
        (self.is_waiting, self.has_worked) = (false, false);
        let system = &*shared.system;
        let mut capture = None::<Capture>;
        let rate = self.encoder.rate;
        let mut pace = Pace::new(rate);
        // How often to repeat the latest picture.
        let mut repeats = 0;
        // Nothing was sent yet, or only a black picture.
        let mut complete = true;
        let (mut is_dark, mut is_black) = (false, false);
        // Until when nothing was wrong, and a time when the computer was locked for certain.
        let (mut start, mut locked) = (system.time(), None);
        // Whether the latest picture is from after the lock for certain.
        let is_from_lock = |capture: &Capture, locked| {
            capture.is_newer_than(locked) || capture.is_newer_than(system.locked_since())
        };
        loop {
            match shared.turn(self.room, visit, max_ahead(rate)) {
                Turn::Send => {}
                Turn::Wait => continue,
                Turn::Stop => return Ok(()),
            }
            thread::sleep(pace.wait(Instant::now()));
            // Windows does not say anything when the display turns off. There are just no more
            // pictures, and the last one could be seen for hours.
            let was_dark = is_dark;
            is_dark = !system.is_screen_on()
                && system.session() == Session::Locked
                && (was_dark || system.can_show());
            if is_dark {
                if !was_dark && let Some(capture) = &mut capture {
                    locked = Some(catch_up(capture, shared)?);
                }
                // Whoever has their monitor back does not lose it again just for this.
                if is_black || outage.is_given_up(system.time()) {
                    thread::sleep(LOOK);
                } else {
                    let mut is_sent = self.send_black(shared, visit)?;
                    // An encoder that is late holds it back until the next one, but never more
                    // than this many.
                    for _ in 0..MAX_PENDING {
                        is_sent = is_sent || self.send(shared, visit, None, false)?;
                    }
                    outage.end_with_black();
                    (is_black, complete, repeats) = (true, true, 0);
                }
                continue;
            }
            let capture = match &mut capture {
                Some(capture) => capture,
                // Not before, because it may not work while the display is off.
                none => {
                    start = system.time();
                    locked = (system.session() == Session::Locked).then(Instant::now);
                    let new = system.capture(&self.gpu, self.converter.from);
                    self.is_waiting = new.as_ref().is_err_and(is_only_forbidden);
                    none.insert(new.inspect_err(|_| outage.count_from(start))?)
                }
            };
            if is_black || !complete {
                start = system.time();
            }
            // After it was dark, the latest picture counts as new, too. But nobody may see the
            // desktop from before the lock any more.
            let is_due = complete && is_from_lock(capture, locked);
            let wait = match repeats {
                _ if is_due => Duration::ZERO,
                0 => LOOK,
                _ => pace.every,
            };
            let is_new = capture
                .next(wait, |item| shared.send(item))
                .inspect_err(|_| outage.count_from(start))?;
            if complete
                && is_new
                && !is_from_lock(capture, locked)
                && system.session() == Session::Locked
                && system.can_show()
            {
                // Somebody else has captured this, and it can be the desktop from before the lock.
                continue;
            }
            let changed = is_new || is_due;
            if changed {
                // After a change, the same picture is sent a few more times, for an eighth of a
                // second. Each time adds detail that there was no room for at first, so that text
                // is sharp a moment after it stops moving.
                repeats = rate.div_ceil(8);
            } else if repeats > 0 {
                repeats -= 1;
            } else {
                if complete {
                    // Something else may be in front of the field, like a permission prompt.
                    shared.check(outage, &mut start);
                }
                continue;
            }
            pace.picture(Instant::now());
            let new = changed.then(|| capture.picture());
            self.send(shared, visit, new, complete)?;
            outage.end();
            self.has_worked = true;
            (complete, is_black) = (false, false);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{
        super::{
            super::lock::picture::tests::LockScreen,
            camera::tests::look_at,
            codec::{Decoder, is_complete},
            tests::{SIZE, Watcher, gpu, shown},
        },
        *,
    };
    use anyhow::bail;
    use std::{
        collections::VecDeque,
        mem,
        sync::{
            MutexGuard, PoisonError,
            atomic::{AtomicUsize, Ordering::Relaxed},
            mpsc::channel,
        },
    };
    use windows::{
        Win32::Foundation::E_INVALIDARG,
        core::{Error, HRESULT},
    };

    /// Whatever is sent has arrived by then. A busy computer may take longer, so this is only for
    /// what must not come.
    const SOON: Duration = Duration::from_millis(300);
    const PATIENCE: Duration = Duration::from_secs(10);
    const SECOND: Duration = Duration::from_secs(1);

    /// A computer that is not real.
    #[derive(Clone)]
    struct Computer(Arc<Mutex<Now>>);

    struct Now {
        /// A real one. Nothing on a computer without one.
        gpu: Option<Arc<Gpu>>,
        screen: LockScreen,
        /// Why capturing does not work the next times.
        refusals: VecDeque<HRESULT>,
        /// Starting to capture takes as long as this is set, and then it does not work.
        is_stuck: bool,
        is_screen_on: bool,
        session: Session,
        /// Since the message about it.
        locked_since: Option<Instant>,
        /// So much time has passed only in this test.
        passed: Duration,
        /// This ends as soon as somebody looks at it, but it takes more than a second to notice.
        ends_slowly: Option<LockScreen>,
        has_service: bool,
        /// How often each of these has happened.
        looks: u32,
        studios: u32,
        captures: u32,
        shows: u32,
    }

    impl Computer {
        /// It is locked, and shows this.
        fn new(gpu: Option<Arc<Gpu>>, screen: &LockScreen) -> Self {
            Self(Arc::new(Mutex::new(Now {
                gpu,
                screen: screen.clone(),
                refusals: VecDeque::new(),
                is_stuck: false,
                is_screen_on: true,
                session: Session::Locked,
                locked_since: Some(Instant::now()),
                passed: Duration::ZERO,
                ends_slowly: None,
                has_service: true,
                looks: 0,
                studios: 0,
                captures: 0,
                shows: 0,
            })))
        }

        fn now(&self) -> MutexGuard<'_, Now> {
            self.0.lock().unwrap()
        }

        fn passes(&self, time: Duration) {
            self.now().passed += time;
        }

        /// Waits until it has done everything about how the display is now.
        fn settles(&self) {
            let looks = self.now().looks;
            soon(|| self.now().looks >= looks + 2);
        }
    }

    #[track_caller]
    fn soon(is_done: impl Fn() -> bool) {
        let start = Instant::now();
        while !is_done() {
            assert!(start.elapsed() < PATIENCE, "it does not happen");
            thread::sleep(Duration::from_millis(1));
        }
    }

    impl System for Computer {
        fn gpu(&self, _: &Screen) -> Result<Arc<Gpu>> {
            let mut now = self.now();
            now.studios += 1;
            now.gpu.clone().context("there is no graphics card")
        }

        fn capture(&self, gpu: &Arc<Gpu>, size: Size) -> Result<Capture> {
            let mut now = self.now();
            now.captures += 1;
            if let Some(code) = now.refusals.pop_front() {
                bail!(Error::from(code));
            }
            let (screen, is_stuck) = (now.screen.clone(), now.is_stuck);
            drop(now);
            if is_stuck {
                soon(|| !self.now().is_stuck);
                bail!(Error::from(E_ACCESSDENIED));
            }
            look_at(&screen, gpu, size)
        }

        fn is_screen_on(&self) -> bool {
            let mut now = self.now();
            now.looks += 1;
            now.is_screen_on
        }

        fn session(&self) -> Session {
            self.now().session
        }

        fn locked_since(&self) -> Option<Instant> {
            self.now().locked_since
        }

        fn time(&self) -> Instant {
            let mut now = self.now();
            let time = Instant::now() + now.passed;
            if let Some(screen) = now.ends_slowly.take() {
                screen.unlock();
                now.passed += SECOND * 5 / 4;
            }
            time
        }

        fn can_show(&self) -> bool {
            assert_eq!(self.session(), Session::Locked, "it is asked for nothing");
            self.now().has_service
        }

        fn show_to_other(&self) {
            self.now().shows += 1;
        }
    }

    #[derive(Debug, PartialEq)]
    enum Heard {
        Picture {
            visit: u64,
            is_complete: bool,
            /// See `pattern`. Nothing if all of it is black.
            number: Option<usize>,
        },
        Interrupted,
        Failed,
    }

    /// The first picture of something.
    fn complete(visit: u64, number: Option<usize>) -> Heard {
        Heard::Picture {
            visit,
            is_complete: true,
            number,
        }
    }

    /// As large as the pictures of `LockScreen`.
    fn area() -> Screen {
        Screen {
            x: 0,
            y: 0,
            w: SIZE.0 as i32,
            h: SIZE.1 as i32,
            scale: 1.0,
        }
    }

    /// The device that looks at it. Only a few tests at a time have one, because an encoder that has
    /// too much to do is late, and other tests measure that.
    struct Other {
        gpu: Arc<Gpu>,
        watcher: Watcher,
        decoder: Decoder,
        _media: Media,
        _turn: Option<MutexGuard<'static, ()>>,
    }

    impl Other {
        /// Nothing on a computer without a graphics card for videos.
        fn looks_at(screen: &LockScreen) -> Option<(Self, Computer)> {
            Self::looks_through(screen, |system, link| {
                Source::start_with(Box::new(system), link, || Ok(area()))
            })
        }

        fn looks_through(
            screen: &LockScreen,
            start: impl FnOnce(Computer, Sender<Video>) -> Source,
        ) -> Option<(Self, Computer)> {
            static TURNS: [Mutex<()>; 3] = [const { Mutex::new(()) }; 3];
            static NEXT: AtomicUsize = AtomicUsize::new(0);
            let turn = &TURNS[NEXT.fetch_add(1, Relaxed) % TURNS.len()];
            let turn = turn.lock().unwrap_or_else(PoisonError::into_inner);
            let (gpu, media) = gpu()?;
            let gpu = Arc::new(gpu);
            let computer = Computer::new(Some(gpu.clone()), screen);
            let watcher = Watcher::of(|link| start(computer.clone(), link));
            let this = Self {
                decoder: Decoder::new(&gpu.device, SIZE).unwrap(),
                gpu,
                watcher,
                _media: media,
                _turn: Some(turn),
            };
            Some((this, computer))
        }

        /// Another device that looks at the same screen.
        fn another(&self, computer: &Computer) -> Self {
            let system = Box::new(computer.clone());
            Self {
                gpu: self.gpu.clone(),
                watcher: Watcher::of(|link| Source::start_with(system, link, || Ok(area()))),
                decoder: Decoder::new(&self.gpu.device, SIZE).unwrap(),
                _media: Media::start().unwrap(),
                _turn: None,
            }
        }

        fn play(&self, visit: u64) {
            let room = SIZE;
            self.watcher.source.handle(&Video::Play { room, visit });
        }

        fn hears(&mut self) -> Heard {
            self.hears_within(PATIENCE).expect("nothing comes")
        }

        fn hears_nothing(&mut self) -> bool {
            self.hears_within(SOON).is_none()
        }

        /// It has become black, and that was all. If the encoder was late, it is there again.
        fn stays_black(&mut self) -> bool {
            for _ in 0..=MAX_PENDING {
                match self.hears_within(SOON) {
                    None => return true,
                    Some(Heard::Picture { number: None, .. }) => {}
                    Some(_) => return false,
                }
            }
            false
        }

        /// Nothing if nothing comes in time.
        fn hears_within(&mut self, wait: Duration) -> Option<Heard> {
            loop {
                return Some(match self.watcher.next(wait)? {
                    Item::Picture(picture) => {
                        let decoded = self.decoder.decode(&picture.data).unwrap();
                        let pixels = shown(&self.gpu, &decoded.expect("it is shown at once"));
                        Heard::Picture {
                            visit: picture.visit,
                            is_complete: is_complete(&picture.data),
                            number: number_of(&pixels),
                        }
                    }
                    Item::Interrupted => Heard::Interrupted,
                    Item::Failed(_) => Heard::Failed,
                    Item::Pointer(_) | Item::PointerVisible(_) => continue,
                    other => panic!("{other:?}"),
                });
            }
        }

        /// The next one that is not like this. The same picture is sent a few times.
        fn hears_after(&mut self, number: Option<usize>) -> Heard {
            loop {
                let heard = self.hears();
                let is_same = matches!(
                    heard,
                    Heard::Picture { number: other, is_complete: false, .. } if other == number
                );
                if !is_same {
                    return heard;
                }
            }
        }

        fn waits_until_quiet(&mut self) {
            while let Some(heard) = self.hears_within(SOON) {
                assert_ne!(heard, Heard::Interrupted);
            }
        }
    }

    fn number_of(pixels: &[u8]) -> Option<usize> {
        // Some of the pixels are enough, and much quicker.
        let mut some = pixels.chunks(4).step_by(97);
        if some.all(|pixel| pixel[..3].iter().all(|color| *color < 10)) {
            return None;
        }
        // The box that moves.
        let is_there = |step: &usize| {
            let at = (350 * SIZE.0 as usize + 350 + 100 * step) * 4;
            let color = pixels[at..].iter().zip([200_u8, 60, 20]);
            color.into_iter().all(|(is, was)| is.abs_diff(was) < 40)
        };
        Some((0..5).find(is_there).expect("it is something else"))
    }

    #[test]
    fn a_dark_display_is_shown_as_black_once() {
        let Some((mut other, computer)) = Other::looks_at(&LockScreen::new()) else {
            return;
        };
        other.play(1);
        assert_eq!(other.hears(), complete(1, Some(0)));
        other.waits_until_quiet();
        // It is only dark if the computer is locked for certain. Without the service, all is as
        // before there was one.
        for (session, has_service) in [
            (Session::Unlocked, true),
            (Session::Unknown, true),
            (Session::Locked, false),
        ] {
            {
                let mut now = computer.now();
                (now.session, now.has_service) = (session, has_service);
                now.is_screen_on = false;
            }
            assert!(other.hears_nothing(), "{session:?}, {has_service}");
        }
        computer.now().has_service = true;
        assert_eq!(other.hears(), complete(1, None));
        assert!(other.stays_black(), "once is enough");
    }

    #[test]
    fn it_is_back_with_the_display() {
        let screen = LockScreen::new();
        let Some((mut other, computer)) = Other::looks_at(&screen) else {
            return;
        };
        other.play(1);
        assert_eq!(other.hears(), complete(1, Some(0)));
        for number in [0, 1] {
            other.waits_until_quiet();
            computer.now().is_screen_on = false;
            assert_eq!(other.hears(), complete(1, None));
            // The first time, nothing new comes.
            if number > 0 {
                screen.show(number);
                assert!(other.stays_black(), "it is still dark");
            }
            computer.now().is_screen_on = true;
            assert_eq!(other.hears(), complete(1, Some(number)));
            assert!(!other.hears_nothing(), "it gets sharper, as always");
        }
        assert_eq!(computer.now().captures, 1);
    }

    /// Capturing may not even start then, and the other device would hear about it.
    #[test]
    fn nothing_is_captured_for_a_dark_display() {
        let Some((mut other, computer)) = Other::looks_at(&LockScreen::new()) else {
            return;
        };
        computer.now().is_screen_on = false;
        for visit in [1, 2] {
            other.play(visit);
            assert_eq!(other.hears(), complete(visit, None));
        }
        assert!(other.stays_black());
        assert_eq!(computer.now().captures, 0);
        computer.now().is_screen_on = true;
        assert_eq!(other.hears(), complete(2, Some(0)));
    }

    /// Otherwise the old picture would stay, because no other one follows.
    #[test]
    fn black_arrives_although_the_encoder_is_late() {
        let through = |system, link| {
            let state = State {
                room: SIZE,
                playing: true,
                visit: 1,
                ..Default::default()
            };
            let shared = Arc::new(Shared {
                system: Box::new(system),
                state: Mutex::new(state),
                changed: Condvar::new(),
                link,
            });
            Source { shared }
        };
        let Some((mut other, computer)) = Other::looks_through(&LockScreen::new(), through) else {
            return;
        };
        computer.now().is_screen_on = false;
        let shared = other.watcher.source.shared.clone();
        let playing = thread::spawn(move || {
            let mut studio = Studio::new(&*shared.system, SIZE, area()).unwrap();
            // As if it always took longer than anybody waits for it.
            studio.encoder.patience = Duration::ZERO;
            studio.play(&shared, 1, &mut Outage::default()).unwrap();
        });
        assert_eq!(other.hears(), complete(1, None));
        drop(other);
        playing.join().unwrap();
    }

    /// Also a black one. The other device was told only once, so it still shows the picture from
    /// before.
    #[test]
    fn each_picture_ends_an_outage() {
        let (first, second) = (LockScreen::new(), LockScreen::new());
        let Some((mut other, computer)) = Other::looks_at(&first) else {
            return;
        };
        let lost = |times| VecDeque::from(vec![DXGI_ERROR_ACCESS_LOST; times]);
        let set = |session, is_screen_on, refusals| {
            let mut now = computer.now();
            (now.session, now.is_screen_on) = (session, is_screen_on);
            now.refusals = refusals;
            now.locked_since = (session == Session::Locked).then(Instant::now);
        };
        set(Session::Unlocked, true, lost(100));
        other.play(1);
        assert_eq!(other.hears(), Heard::Interrupted);
        set(Session::Locked, false, lost(0));
        assert_eq!(other.hears(), complete(1, None));
        set(Session::Unlocked, true, lost(1));
        assert_eq!(other.hears(), Heard::Interrupted);
        assert_eq!(other.hears(), complete(1, Some(0)));
        computer.now().screen = second;
        first.unlock();
        assert_eq!(other.hears_after(Some(0)), Heard::Interrupted);
    }

    /// There is no error then, only nothing new. It can be a permission prompt.
    #[test]
    fn an_old_picture_does_not_stay_if_something_is_in_front_of_the_field() {
        // Capturing has failed before, or somebody has just come to a screen that is pinned.
        for has_failed in [true, false] {
            let (clock, field) = (LockScreen::new(), LockScreen::new());
            clock.show(1);
            field.prompt();
            let first = if has_failed { &clock } else { &field };
            let Some((mut other, computer)) = Other::looks_at(first) else {
                return;
            };
            other.play(1);
            if has_failed {
                assert_eq!(other.hears(), complete(1, Some(1)));
                other.waits_until_quiet();
                computer.now().screen = field.clone();
                clock.unlock();
            }
            soon(|| field.starts() == 1);
            computer.settles();
            computer.passes(SECOND / 2);
            computer.settles();
            assert!(other.hears_nothing());
            // Two seconds in all, not two more from now on.
            computer.passes(SECOND * 3 / 2);
            for _ in 0..2 {
                assert_eq!(other.hears_within(SECOND), Some(Heard::Interrupted));
            }
            // It shows nothing old any more, so there is no hurry.
            computer.settles();
            computer.passes(PATIENCE);
            computer.settles();
            assert!(other.hears_nothing());
            field.show(2);
            assert_eq!(other.hears(), complete(1, Some(2)));
            assert_eq!(field.starts(), 1);
        }
    }

    /// The helper may take two seconds to start. That time counts, too.
    #[test]
    fn a_try_that_fails_late_is_told_soon() {
        // The first one is somebody who has just come to a screen that is pinned.
        for (was_seen, millis) in [(false, 1250), (false, 2000), (true, 1250), (true, 2000)] {
            let clock = LockScreen::new();
            let Some((mut other, computer)) = Other::looks_at(&clock) else {
                return;
            };
            if was_seen {
                other.play(1);
                assert_eq!(other.hears(), complete(1, Some(0)));
                other.waits_until_quiet();
            }
            let captures = {
                let mut now = computer.now();
                now.is_stuck = true;
                now.captures
            };
            if was_seen {
                clock.unlock();
            } else {
                other.play(1);
            }
            soon(|| computer.now().captures > captures);
            let blocked = Duration::from_millis(millis);
            computer.passes(blocked);
            {
                let mut now = computer.now();
                (now.is_stuck, now.refusals) = (false, vec![E_ACCESSDENIED; 1000].into());
            }
            if blocked < SECOND * 2 {
                soon(|| computer.now().captures > captures + 2);
                assert_eq!(other.hears_within(Duration::ZERO), None);
                computer.passes(SECOND * 2 - blocked);
            }
            for _ in 0..2 {
                let heard = other.hears_within(SECOND / 2);
                assert_eq!(heard, Some(Heard::Interrupted), "{was_seen}, {millis}");
            }
        }
    }

    /// So does the time until anybody notices.
    #[test]
    fn it_counts_from_when_it_has_worked() {
        let clock = LockScreen::new();
        let Some((mut other, computer)) = Other::looks_at(&clock) else {
            return;
        };
        other.play(1);
        assert_eq!(other.hears(), complete(1, Some(0)));
        other.waits_until_quiet();
        {
            let mut now = computer.now();
            now.refusals = vec![E_ACCESSDENIED; 1000].into();
            now.ends_slowly = Some(clock);
        }
        soon(|| computer.now().captures > 2);
        assert_eq!(other.hears_within(Duration::ZERO), None);
        computer.passes(SECOND * 3 / 4);
        for _ in 0..2 {
            assert_eq!(other.hears_within(SECOND / 2), Some(Heard::Interrupted));
        }
    }

    #[test]
    fn a_screen_that_is_not_locked_may_stay_the_same() {
        let screen = LockScreen::new();
        screen.prompt();
        let Some((mut other, computer)) = Other::looks_at(&screen) else {
            return;
        };
        other.play(1);
        for (session, has_service) in [
            (Session::Unlocked, true),
            (Session::Unknown, true),
            (Session::Locked, false),
        ] {
            {
                let mut now = computer.now();
                (now.session, now.has_service) = (session, has_service);
                now.passed += PATIENCE;
            }
            computer.settles();
            assert!(other.hears_nothing(), "{session:?}, {has_service}");
        }
        // It has just been locked, so the time before that does not count.
        computer.now().has_service = true;
        computer.settles();
        assert!(other.hears_nothing());
        screen.show(1);
        assert_eq!(other.hears(), complete(1, Some(1)));
        assert_eq!(screen.starts(), 1);
    }

    /// Black is nothing old, also if capturing has to start again meanwhile.
    #[test]
    fn it_can_be_black_for_as_long_as_it_takes() {
        let (first, second) = (LockScreen::new(), LockScreen::new());
        second.prompt();
        let Some((mut other, computer)) = Other::looks_at(&first) else {
            return;
        };
        other.play(1);
        assert_eq!(other.hears(), complete(1, Some(0)));
        other.waits_until_quiet();
        computer.now().is_screen_on = false;
        assert_eq!(other.hears(), complete(1, None));
        computer.now().screen = second.clone();
        computer.passes(PATIENCE);
        first.unlock();
        soon(|| first.ends() == 1);
        computer.now().is_screen_on = true;
        soon(|| second.starts() == 1);
        computer.settles();
        computer.passes(PATIENCE);
        computer.settles();
        assert!(other.stays_black());
        second.show(1);
        assert_eq!(other.hears(), complete(1, Some(1)));
    }

    /// The graphics card may have to wake up first. If the other device heard about that, a pinned
    /// screen would disappear.
    #[test]
    fn coming_back_from_the_dark_may_take_a_few_seconds() {
        let (first, second) = (LockScreen::new(), LockScreen::new());
        second.show(1);
        let Some((mut other, computer)) = Other::looks_at(&first) else {
            return;
        };
        other.play(1);
        assert_eq!(other.hears(), complete(1, Some(0)));
        other.waits_until_quiet();
        computer.now().is_screen_on = false;
        assert_eq!(other.hears(), complete(1, None));
        // While it is dark. Otherwise it could be shown once more when the display is on.
        first.unlock();
        {
            let mut now = computer.now();
            (now.screen, now.refusals) = (second, vec![E_ACCESSDENIED; 1000].into());
            now.is_screen_on = true;
        }
        let fails_again = || {
            let captures = computer.now().captures;
            soon(|| computer.now().captures > captures + 1);
        };
        fails_again();
        computer.passes(3 * SECOND);
        fails_again();
        assert!(other.stays_black(), "it is not told");
        computer.now().refusals.clear();
        assert_eq!(other.hears(), complete(1, Some(1)));
    }

    /// It was tried in silence, and then nobody has looked for a while.
    #[test]
    fn an_outage_from_before_does_not_count_for_the_next_visit() {
        let (first, second) = (LockScreen::new(), LockScreen::new());
        second.prompt();
        let Some((mut other, computer)) = Other::looks_at(&first) else {
            return;
        };
        computer.now().refusals = vec![E_ACCESSDENIED; 1000].into();
        other.play(1);
        soon(|| computer.now().captures > 1);
        other.watcher.source.handle(&Video::Pause);
        assert!(other.hears_nothing());
        computer.passes(PATIENCE);
        {
            let mut now = computer.now();
            (now.screen, now.refusals) = (second.clone(), VecDeque::new());
        }
        other.play(2);
        soon(|| second.starts() == 1);
        assert!(other.hears_nothing());
        second.show(1);
        assert_eq!(other.hears(), complete(2, Some(1)));
    }

    /// Somebody may be working there by now.
    #[test]
    fn black_does_not_take_a_monitor_back() {
        let twice = vec![Heard::Interrupted, Heard::Interrupted];
        for (code, session, told, later) in [
            (E_ACCESSDENIED, Session::Unknown, twice, Duration::ZERO),
            (
                E_INVALIDARG,
                Session::Unlocked,
                vec![Heard::Failed],
                Duration::ZERO,
            ),
            // After hearing it once, a pinned screen stays for two seconds.
            (
                E_ACCESSDENIED,
                Session::Unlocked,
                vec![Heard::Interrupted],
                2 * SECOND,
            ),
        ] {
            let screen = LockScreen::new();
            let Some((mut other, computer)) = Other::looks_at(&screen) else {
                return;
            };
            {
                let mut now = computer.now();
                (now.session, now.refusals) = (session, vec![code; 1000].into());
            }
            other.play(1);
            for told in told {
                assert_eq!(other.hears(), told);
            }
            {
                let mut now = computer.now();
                (now.session, now.is_screen_on) = (Session::Locked, false);
                now.locked_since = Some(Instant::now());
                now.passed += later;
            }
            computer.settles();
            assert!(other.hears_nothing(), "{code:?}");
            let captures = computer.now().captures;
            computer.settles();
            {
                let mut now = computer.now();
                assert_eq!(now.captures, captures, "it only waits");
                (now.is_screen_on, now.refusals) = (true, VecDeque::new());
            }
            assert_eq!(other.hears(), complete(1, Some(0)));
        }
    }

    /// The desktop is there, and then the computer is locked and the display turns off, in different
    /// ways.
    #[test]
    fn nothing_from_before_the_lock_comes_after_the_dark() {
        fn lock(now: &mut Now) {
            (now.session, now.locked_since) = (Session::Locked, Some(Instant::now()));
        }
        type Change = fn(&Computer, &LockScreen);
        let ways: [(&str, Change); 5] = [
            ("first dark", |computer, _| {
                computer.now().is_screen_on = false;
                computer.settles();
                lock(&mut computer.now());
            }),
            ("first locked", |computer, _| {
                lock(&mut computer.now());
                computer.settles();
                computer.now().is_screen_on = false;
            }),
            (
                "both at once, with a picture that nobody has seen",
                |computer, desktop| {
                    let mut now = computer.now();
                    // It gets stuck at its next question, so nobody has seen the picture by then.
                    thread::sleep(SOON);
                    desktop.show_now(2);
                    lock(&mut now);
                    now.is_screen_on = false;
                },
            ),
            ("without a message", |computer, _| {
                let mut now = computer.now();
                (now.session, now.is_screen_on) = (Session::Locked, false);
            }),
            ("with a late message", |computer, _| {
                {
                    let mut now = computer.now();
                    (now.session, now.is_screen_on) = (Session::Locked, false);
                }
                computer.settles();
                computer.now().locked_since = Some(Instant::now());
            }),
        ];
        for (way, change) in ways {
            let desktop = LockScreen::new();
            desktop.show(1);
            let Some((mut other, computer)) = Other::looks_at(&desktop) else {
                return;
            };
            {
                let mut now = computer.now();
                (now.session, now.locked_since) = (Session::Unlocked, None);
            }
            other.play(1);
            assert_eq!(other.hears(), complete(1, Some(1)), "{way}");
            other.waits_until_quiet();
            change(&computer, &desktop);
            assert_eq!(other.hears(), complete(1, None), "{way}");
            assert!(other.stays_black(), "{way}");
            {
                let mut now = computer.now();
                now.is_screen_on = true;
                // Waiting for something new is no outage.
                now.passed += PATIENCE;
            }
            computer.settles();
            assert!(other.stays_black(), "{way}");
            desktop.show(0);
            assert_eq!(other.hears(), complete(1, Some(0)), "{way}");
        }
    }

    /// The clock, for example. Nobody has seen it by then.
    #[test]
    fn what_was_drawn_in_the_dark_comes_with_the_display() {
        for has_message in [true, false] {
            let desktop = LockScreen::new();
            let Some((mut other, computer)) = Other::looks_at(&desktop) else {
                return;
            };
            {
                let mut now = computer.now();
                (now.session, now.locked_since) = (Session::Unlocked, None);
            }
            other.play(1);
            assert_eq!(other.hears(), complete(1, Some(0)));
            other.waits_until_quiet();
            {
                let mut now = computer.now();
                (now.session, now.is_screen_on) = (Session::Locked, false);
                now.locked_since = has_message.then(Instant::now);
            }
            assert_eq!(other.hears(), complete(1, None));
            computer.settles();
            desktop.show_now(2);
            assert!(other.stays_black());
            computer.now().is_screen_on = true;
            assert_eq!(other.hears(), complete(1, Some(2)), "{has_message}");
        }
    }

    /// All who look share the pictures, also the latest one.
    #[test]
    fn nobody_else_gets_a_picture_from_before_the_lock() {
        for is_dark in [true, false] {
            let desktop = LockScreen::new();
            desktop.show(1);
            let Some((mut first, computer)) = Other::looks_at(&desktop) else {
                return;
            };
            {
                let mut now = computer.now();
                (now.session, now.locked_since) = (Session::Unlocked, None);
            }
            first.play(1);
            assert_eq!(first.hears(), complete(1, Some(1)));
            first.waits_until_quiet();
            {
                let mut now = computer.now();
                (now.session, now.locked_since) = (Session::Locked, Some(Instant::now()));
                now.is_screen_on = false;
            }
            assert_eq!(first.hears(), complete(1, None));
            let mut second = first.another(&computer);
            computer.now().is_screen_on = !is_dark;
            second.play(2);
            if is_dark {
                assert_eq!(second.hears(), complete(2, None));
                assert!(second.stays_black());
                computer.now().is_screen_on = true;
            }
            assert!(second.stays_black(), "dark: {is_dark}");
            assert!(first.stays_black());
            desktop.show(2);
            assert_eq!(first.hears(), complete(1, Some(2)));
            assert_eq!(second.hears(), complete(2, Some(2)));
        }
    }

    #[test]
    fn without_the_service_everybody_gets_the_latest_picture() {
        let screen = LockScreen::new();
        let Some((mut first, computer)) = Other::looks_at(&screen) else {
            return;
        };
        {
            let mut now = computer.now();
            (now.session, now.locked_since) = (Session::Unlocked, None);
            now.has_service = false;
        }
        first.play(1);
        assert_eq!(first.hears(), complete(1, Some(0)));
        first.waits_until_quiet();
        computer.now().session = Session::Locked;
        let mut second = first.another(&computer);
        second.play(2);
        assert_eq!(second.hears(), complete(2, Some(0)));
    }

    /// The message about it may come late. The picture is there only once if nothing changes.
    #[test]
    fn whoever_comes_right_after_the_lock_sees_it() {
        for has_service in [true, false] {
            let Some((mut other, computer)) = Other::looks_at(&LockScreen::new()) else {
                return;
            };
            {
                let mut now = computer.now();
                (now.locked_since, now.has_service) = (None, has_service);
            }
            other.play(1);
            assert_eq!(other.hears(), complete(1, Some(0)));
        }
    }

    #[test]
    fn asking_again_does_not_keep_a_locked_display_on() {
        let computer = Computer::new(None, &LockScreen::new());
        let (link, _incoming) = channel();
        let system = Box::new(computer.clone());
        let source = Source::start_with(system, link, || bail!("there is no screen"));
        let is_shown = |visit| {
            let room = SIZE;
            source.handle(&Video::Play { room, visit });
            mem::take(&mut computer.now().shows) == 1
        };
        assert!(is_shown(1), "somebody comes");
        assert!(!is_shown(1));
        assert!(!is_shown(1));
        assert!(is_shown(2), "somebody comes back");
        assert!(!is_shown(2));
        for session in [Session::Unlocked, Session::Unknown] {
            computer.now().session = session;
            assert!(is_shown(2), "{session:?}");
        }
        // Without the service, all is as before there was one.
        computer.now().session = Session::Locked;
        assert!(!is_shown(2));
        computer.now().has_service = false;
        assert!(is_shown(2));
    }

    #[test]
    fn the_encoder_is_only_kept_if_it_is_fine() {
        let Some((gpu, _media)) = gpu() else { return };
        let computer = Computer::new(Some(Arc::new(gpu)), &LockScreen::new());
        let mut studio = Studio::new(&computer, SIZE, area()).unwrap();
        for (code, can_return, has_worked, is_fine) in [
            (DXGI_ERROR_ACCESS_LOST, true, true, true),
            (DXGI_ERROR_ACCESS_LOST, true, false, false),
            (DXGI_ERROR_ACCESS_LOST, false, true, false),
            (DXGI_ERROR_DEVICE_REMOVED, true, true, false),
            (E_ACCESSDENIED, true, true, false),
        ] {
            studio.has_worked = has_worked;
            let error = Error::from(code).into();
            let case = format!("{code:?}, {can_return}, {has_worked}");
            assert_eq!(studio.is_fine(&error, can_return), is_fine, "{case}");
        }
        // It could not even start.
        studio.is_waiting = true;
        assert!(studio.is_fine(&Error::from(E_ACCESSDENIED).into(), false));
    }

    /// The number of the error would not help them, and the other device only takes so much text.
    #[test]
    fn the_user_is_told_what_to_do_about_the_other_graphics_card() {
        let error = || anyhow::Error::from(Error::from(DXGI_ERROR_UNSUPPORTED));
        let told = reason(&error().context(OtherCard));
        assert!(told.contains("“Let Windows decide”"), "{told}");
        assert!(!told.contains("0x"), "{told}");
        assert!(told.chars().count() <= 200, "{told}");
        let told = reason(&error().context("the screen cannot be captured"));
        assert!(
            told.starts_with("the screen cannot be captured: "),
            "{told}"
        );
        assert!(told.contains("0x887A0004"), "{told}");
    }

    /// Nobody looks yet, so there is no other try.
    #[test]
    fn it_is_told_at_once_if_getting_ready_does_not_work() {
        let computer = Computer::new(None, &LockScreen::new());
        let mut watcher = Watcher::of(|link| {
            let system = Box::new(computer);
            Source::start_with(system, link, || bail!("there is no screen"))
        });
        watcher.source.handle(&Video::Prepare(SIZE));
        let reason = "there is no screen".to_string();
        assert_eq!(watcher.next(PATIENCE), Some(Item::Failed(reason)));
    }

    /// The clock is gone, and the field comes. Making everything again would take too long.
    #[test]
    fn the_encoder_is_kept_while_the_field_opens() {
        const DENIED: HRESULT = E_ACCESSDENIED;
        const LOST: HRESULT = DXGI_ERROR_ACCESS_LOST;
        let interrupted = |count| (0..count).map(|_| Heard::Interrupted).collect::<Vec<_>>();
        for (session, has_service, refusals, told, studios) in [
            (Session::Locked, true, vec![DENIED; 3], 0, 1),
            // More has changed than the desktop.
            (Session::Locked, true, vec![LOST], 0, 2),
            (Session::Locked, true, vec![DENIED, LOST], 0, 2),
            // As before.
            (Session::Unlocked, true, vec![], 1, 2),
            (Session::Unknown, true, vec![], 2, 2),
            (Session::Locked, false, vec![], 2, 2),
        ] {
            let case = format!("{session:?}, {has_service}, {refusals:?}");
            let (clock, field) = (LockScreen::new(), LockScreen::new());
            clock.show(1);
            let Some((mut other, computer)) = Other::looks_at(&clock) else {
                return;
            };
            other.play(1);
            assert_eq!(other.hears(), complete(1, Some(1)));
            // It does not change for a while, and that is normal.
            computer.passes(PATIENCE);
            computer.settles();
            {
                let mut now = computer.now();
                (now.screen, now.refusals) = (field, refusals.into());
                (now.session, now.has_service) = (session, has_service);
            }
            clock.unlock();
            let mut heard = vec![other.hears_after(Some(1))];
            while heard.last() == Some(&Heard::Interrupted) {
                heard.push(other.hears());
            }
            let mut expected = interrupted(told);
            expected.push(complete(1, Some(0)));
            assert_eq!(heard, expected, "{case}");
            assert_eq!(computer.now().studios, studios, "{case}");
        }
    }
}
