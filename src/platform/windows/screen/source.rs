//! Captures this device's screen for another one.

use super::{
    super::{input, lock, power},
    camera::Capture,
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
            Video::Pause => state.playing = false,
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
                    Item::Failed(format!("{error:#}"))
                },
                is_locked: session != Session::Unlocked,
                // If nobody looks, there is no picture that could stay, and no other try.
                can_return: task.playing && session == Session::Locked && self.system.can_show(),
            };
            studio = studio.filter(|studio| studio.is_fine(&error, failure.can_return));
            let (items, retry) = outage.failed(failure, Instant::now());
            if !items.is_empty() {
                log!("capturing the screen: {error:#}");
            }
            items.into_iter().for_each(|item| self.send(item));
            let state = self.state.lock().unwrap();
            // Not if somebody has just come back, or something about the screens has changed.
            let is_same = |s: &mut State| !(s.closed || s.outdated) && s.visit == task.visit;
            let _ = self.changed.wait_timeout_while(state, retry, is_same);
        }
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
        // Whether anything has been captured yet, and how often to repeat it.
        let (mut captured, mut repeats) = (false, 0);
        let mut complete = true;
        // The other device shows a black picture.
        let mut is_black = false;
        loop {
            match shared.turn(self.room, visit, max_ahead(rate)) {
                Turn::Send => {}
                Turn::Wait => continue,
                Turn::Stop => return Ok(()),
            }
            thread::sleep(pace.wait(Instant::now()));
            // Windows does not say anything when the display turns off. There are just no more
            // pictures, and the last one could be seen for hours.
            let is_dark = !system.is_screen_on()
                && system.session() == Session::Locked
                && (is_black || system.can_show());
            if is_dark {
                if is_black {
                    thread::sleep(LOOK);
                } else {
                    let mut is_sent = self.send_black(shared, visit)?;
                    // An encoder that is late holds it back until the next one, but never more
                    // than this many.
                    for _ in 0..MAX_PENDING {
                        is_sent = is_sent || self.send(shared, visit, None, false)?;
                    }
                    outage.end();
                    (is_black, complete) = (true, true);
                }
                continue;
            }
            is_black = false;
            let capture = match &mut capture {
                Some(capture) => capture,
                // Not before, because it may not work while the display is off.
                none => {
                    let new = system.capture(&self.gpu, self.converter.from);
                    self.is_waiting = new.as_ref().is_err_and(is_only_forbidden);
                    none.insert(new?)
                }
            };
            let wait = match repeats {
                _ if complete && captured => Duration::ZERO,
                0 => LOOK,
                _ => pace.every,
            };
            // After it was dark, the latest picture counts as new, too.
            let changed = capture.next(wait, |item| shared.send(item))? || (complete && captured);
            if changed {
                captured = true;
                // After a change, the same picture is sent a few more times, for an eighth of a
                // second. Each time adds detail that there was no room for at first, so that text
                // is sharp a moment after it stops moving.
                repeats = rate.div_ceil(8);
            } else if repeats > 0 {
                repeats -= 1;
            } else {
                continue;
            }
            pace.picture(Instant::now());
            let new = changed.then(|| capture.picture());
            self.send(shared, visit, new, complete)?;
            outage.end();
            self.has_worked = true;
            complete = false;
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
        sync::{MutexGuard, PoisonError, mpsc::channel},
    };
    use windows::core::{Error, HRESULT};

    /// Whatever is sent has arrived by then. A busy computer may take longer, so this is only for
    /// what must not come.
    const SOON: Duration = Duration::from_millis(300);
    const PATIENCE: Duration = Duration::from_secs(10);

    /// A computer that is not real.
    #[derive(Clone)]
    struct Computer(Arc<Mutex<Now>>);

    struct Now {
        /// A real one. Nothing on a computer without one.
        gpu: Option<Arc<Gpu>>,
        screen: LockScreen,
        /// Why capturing does not work the next times.
        refusals: VecDeque<HRESULT>,
        is_screen_on: bool,
        session: Session,
        has_service: bool,
        /// How often each of these has happened.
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
                is_screen_on: true,
                session: Session::Locked,
                has_service: true,
                studios: 0,
                captures: 0,
                shows: 0,
            })))
        }

        fn now(&self) -> MutexGuard<'_, Now> {
            self.0.lock().unwrap()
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
            let screen = now.screen.clone();
            drop(now);
            look_at(&screen, gpu, size)
        }

        fn is_screen_on(&self) -> bool {
            self.now().is_screen_on
        }

        fn session(&self) -> Session {
            self.now().session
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

    /// The device that looks at it. Only one test at a time has one, because an encoder that has too
    /// much to do is late, and other tests measure that.
    struct Other {
        gpu: Arc<Gpu>,
        watcher: Watcher,
        decoder: Decoder,
        _media: Media,
        _turn: MutexGuard<'static, ()>,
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
            static TURN: Mutex<()> = Mutex::new(());
            let turn = TURN.lock().unwrap_or_else(PoisonError::into_inner);
            let (gpu, media) = gpu()?;
            let gpu = Arc::new(gpu);
            let computer = Computer::new(Some(gpu.clone()), screen);
            let watcher = Watcher::of(|link| start(computer.clone(), link));
            let this = Self {
                decoder: Decoder::new(&gpu.device, SIZE).unwrap(),
                gpu,
                watcher,
                _media: media,
                _turn: turn,
            };
            Some((this, computer))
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

        /// It has become black, and that was all. If the encoder was late, it is there twice.
        fn stays_black(&mut self) -> bool {
            let heard = self.hears_within(SOON);
            let is_black = matches!(heard, Some(Heard::Picture { number: None, .. }));
            heard.is_none() || is_black && self.hears_nothing()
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

    /// Also with a black one, because the other device shows that, too.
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
