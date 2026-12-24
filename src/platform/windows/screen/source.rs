//! Captures this device's screen for another one.

use super::{
    super::{input, power},
    codec::{Encoder, MAX_PENDING},
    gpu::{Converter, Direction, Gpu},
    libraries::Media,
    pointer,
};
use crate::{
    geometry::Screen,
    log,
    proto::Video,
    screen::{Item, Pace, Picture, Size, encoded_size, max_ahead, picture_rate},
};
use anyhow::{Context, Result, ensure};
use std::{
    sync::{Arc, Condvar, Mutex, mpsc::Sender},
    thread,
    time::{Duration, Instant},
};
use windows::{
    Win32::{
        Foundation::E_ACCESSDENIED,
        Graphics::{
            Direct3D11::{D3D11_TEXTURE2D_DESC, ID3D11Texture2D},
            Dxgi::{Common::*, *},
        },
    },
    core::Interface,
};

/// How long to wait if capturing does not work. Most of the time, it does again in a moment. If
/// not, it may be a while, for example because the device is locked.
const RETRY: Duration = Duration::from_millis(500);
const RETRY_LATER: Duration = Duration::from_secs(3);
const MOMENT: Duration = Duration::from_secs(10);

/// Exists as long as the other device may ask for the screen.
pub struct Source {
    shared: Arc<Shared>,
}

struct Shared {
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
    pub fn start(link: Sender<Video>, main: impl Fn() -> Option<Screen> + Send + 'static) -> Self {
        let shared = Arc::new(Shared {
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
        let mut state = self.shared.state.lock().unwrap();
        match request {
            Video::Prepare(room) => {
                state.room = *room;
                state.prepare = true;
            }
            Video::Play { room, visit } => {
                power::stay_awake();
                power::wake_screen();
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
    fn run(&self, main: impl Fn() -> Option<Screen>) {
        input::raise_thread_priority();
        let mut studio = None::<Studio>;
        // What the other device was told last, if capturing does not work.
        let mut told = None::<Item>;
        let mut failing = None::<Instant>;
        while let Some(task) = self.next_task() {
            let mut work = || -> Result<()> {
                studio = studio
                    .take()
                    .filter(|s| s.room == task.room && !task.outdated);
                let studio = match &mut studio {
                    Some(studio) => studio,
                    // The old encoder is gone by now. Some graphics cards only allow a few.
                    none => {
                        none.insert(Studio::new(task.room, main().context("no screen is on")?)?)
                    }
                };
                if task.playing {
                    studio.play(self, task.visit, &mut told)
                } else {
                    studio.warm_up(self)
                }
            };
            let Err(error) = work() else { continue };
            studio = studio.filter(|studio| studio.is_waiting);
            if told.is_none() {
                failing = None; // It has worked since the last time.
            }
            let since = failing.get_or_insert_with(Instant::now).elapsed();
            let retry = if since < MOMENT { RETRY } else { RETRY_LATER };
            let item = if will_pass(&error) {
                Item::Interrupted
            } else {
                Item::Failed(format!("{error:#}"))
            };
            if told.as_ref() != Some(&item) {
                log!("capturing the screen: {error:#}");
                self.send(item.clone());
                told = Some(item);
            }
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
            let wait = Duration::from_millis(100);
            drop(self.changed.wait_timeout(state, wait).unwrap());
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
    output: IDXGIOutput1,
    encoder: Encoder,
    converter: Converter,
    /// The screen as it was captured.
    captured: ID3D11Texture2D,
    /// The same, ready to be encoded. An encoder may still be reading the previous one.
    pictures: [ID3D11Texture2D; MAX_PENDING + 1],
    current: usize,
    /// The screen cannot be captured now, but nothing is wrong with any of this. It takes a lot of
    /// work to set up, so it is not done again and again while the device is locked.
    is_waiting: bool,
    gpu: Gpu,
    /// Has to be the last one to go.
    _media: Media,
}

impl Studio {
    fn new(room: Size, screen: Screen) -> Result<Self> {
        let media = Media::start().context("the media features of Windows are not installed")?;
        let gpu = Gpu::for_screen(&screen)?;
        let output = gpu.output.clone();
        let output = output.context("the screen is not connected to a graphics card")?;
        let whole = (screen.w as u32, screen.h as u32);
        let size = encoded_size(whole, room);
        let rate = picture_rate(gpu.refresh_rate(), size);
        let picture = || gpu.texture(size, DXGI_FORMAT_NV12);
        Ok(Self {
            room,
            screen,
            size,
            output,
            encoder: Encoder::new(&gpu, size, rate)?,
            converter: Converter::new(&gpu, whole, size, Direction::ToVideo)?,
            captured: gpu.texture(whole, DXGI_FORMAT_B8G8R8A8_UNORM)?,
            pictures: [picture()?, picture()?, picture()?, picture()?],
            current: 0,
            is_waiting: false,
            gpu,
            _media: media,
        })
    }

    /// Sends a black picture. Nobody sees it, but the first one takes ten times as long as the
    /// others at both ends, and this way it is not the one that somebody is waiting for.
    fn warm_up(&mut self, shared: &Shared) -> Result<()> {
        let (w, h) = self.converter.from;
        let black = vec![0; w as usize * h as usize * 4];
        unsafe {
            let data = black.as_ptr().cast();
            let context = &self.gpu.context;
            context.UpdateSubresource(&self.captured, 0, None, data, w * 4, 0);
        }
        self.send(shared, 0, true, true)
    }

    /// Encodes the screen as it was captured last. `changed` if that was not sent before, and
    /// `complete` if the picture must not depend on earlier ones.
    fn send(&mut self, shared: &Shared, visit: u64, changed: bool, complete: bool) -> Result<()> {
        if changed {
            self.current = (self.current + 1) % self.pictures.len();
            let (picture, (w, h)) = (&self.pictures[self.current], self.size);
            let (from, place) = (self.converter.from, (0, 0, w, h));
            self.converter
                .convert(&self.captured, 0, from, picture, place)?;
        }
        let picture = &self.pictures[self.current];
        for data in self.encoder.encode(&self.gpu, picture, complete)? {
            shared.send(Item::Picture(Picture {
                data,
                size: self.size,
                screen: self.screen,
                visit,
            }));
        }
        Ok(())
    }

    /// Sends the screen until the other device has seen enough.
    fn play(&mut self, shared: &Shared, visit: u64, told: &mut Option<Item>) -> Result<()> {
        let capture = Capture::start(&self.gpu, &self.output);
        self.is_waiting = capture.as_ref().is_err_and(is_only_forbidden);
        let mut capture = capture?;
        let rate = self.encoder.rate;
        let mut pace = Pace::new(rate);
        // Whether anything has been captured yet, and how often to repeat it.
        let (mut captured, mut repeats) = (false, 0);
        let mut complete = true;
        loop {
            match shared.turn(self.room, visit, max_ahead(rate)) {
                Turn::Send => {}
                Turn::Wait => continue,
                Turn::Stop => return Ok(()),
            }
            thread::sleep(pace.wait(Instant::now()));
            let wait = match repeats {
                _ if complete && captured => Duration::ZERO,
                0 => Duration::from_millis(100),
                _ => pace.every,
            };
            let changed = capture.next(&self.gpu, &self.captured, wait, shared)?;
            if changed {
                captured = true;
                // After a change, the same picture is sent a few more times, for an eighth of a
                // second. Each time adds detail that there was no room for at first, so that text
                // is sharp a moment after it stops moving.
                repeats = rate.div_ceil(8);
            } else if captured && (complete || repeats > 0) {
                repeats = repeats.saturating_sub(1);
            } else {
                continue;
            }
            pace.picture(Instant::now());
            self.send(shared, visit, changed, complete)?;
            *told = None;
            complete = false;
        }
    }
}

struct Capture {
    duplication: IDXGIOutputDuplication,
    pointer_visible: Option<bool>,
}

impl Capture {
    fn start(gpu: &Gpu, output: &IDXGIOutput1) -> Result<Self> {
        let duplication = unsafe { output.DuplicateOutput(&gpu.device) };
        let duplication = duplication.context("the screen cannot be captured")?;
        // Pictures of rotated screens arrive unrotated.
        let rotation = unsafe { duplication.GetDesc() }.Rotation;
        let upright = [DXGI_MODE_ROTATION_IDENTITY, DXGI_MODE_ROTATION_UNSPECIFIED];
        ensure!(
            upright.contains(&rotation),
            "rotated screens are not supported yet"
        );
        Ok(Self {
            duplication,
            pointer_visible: None,
        })
    }

    /// Waits for something to change. True if it was the screen, and not just the pointer.
    fn next(
        &mut self,
        gpu: &Gpu,
        captured: &ID3D11Texture2D,
        wait: Duration,
        shared: &Shared,
    ) -> Result<bool> {
        let mut info = DXGI_OUTDUPL_FRAME_INFO::default();
        let mut resource = None;
        let wait = wait.as_millis() as u32;
        unsafe {
            match self
                .duplication
                .AcquireNextFrame(wait, &mut info, &mut resource)
            {
                Err(e) if e.code() == DXGI_ERROR_WAIT_TIMEOUT => return Ok(false),
                result => result?,
            }
            self.send_pointer(&info, shared);
            // The very first one often comes without a time, and is black. The real one follows.
            let changed = info.LastPresentTime != 0;
            if changed {
                let resource = resource.context("no picture")?;
                let texture: ID3D11Texture2D = resource.cast()?;
                let size = |texture: &ID3D11Texture2D| {
                    let mut desc = D3D11_TEXTURE2D_DESC::default();
                    texture.GetDesc(&mut desc);
                    (desc.Width, desc.Height)
                };
                // Copying between different sizes does nothing, without an error. The resolution
                // has just changed, and `screens_changed` is about to be called.
                if size(&texture) != size(captured) {
                    return Err(windows::core::Error::from(DXGI_ERROR_ACCESS_LOST).into());
                }
                gpu.context.CopyResource(captured, &texture);
            }
            self.duplication.ReleaseFrame()?;
            Ok(changed)
        }
    }

    /// Its position is not sent: the other device is the one that moves it.
    fn send_pointer(&mut self, info: &DXGI_OUTDUPL_FRAME_INFO, shared: &Shared) {
        if info.LastMouseUpdateTime == 0 {
            return;
        }
        if info.PointerShapeBufferSize > 0
            && let Some(image) = self.pointer_image(info.PointerShapeBufferSize)
        {
            shared.send(Item::Pointer(image));
        }
        let visible = info.PointerPosition.Visible.as_bool();
        if self.pointer_visible != Some(visible) {
            self.pointer_visible = Some(visible);
            shared.send(Item::PointerVisible(visible));
        }
    }

    fn pointer_image(&self, size: u32) -> Option<crate::screen::PointerImage> {
        let mut data = vec![0; size as usize];
        let mut shape = DXGI_OUTDUPL_POINTER_SHAPE_INFO::default();
        let mut needed = 0;
        unsafe {
            let to = data.as_mut_ptr().cast();
            let found = &self.duplication;
            found
                .GetFramePointerShape(size, to, &mut needed, &mut shape)
                .ok()?;
        }
        let kind = match DXGI_OUTDUPL_POINTER_SHAPE_TYPE(shape.Type as i32) {
            DXGI_OUTDUPL_POINTER_SHAPE_TYPE_MONOCHROME => pointer::Kind::Monochrome,
            DXGI_OUTDUPL_POINTER_SHAPE_TYPE_COLOR => pointer::Kind::Color,
            _ => pointer::Kind::Masked,
        };
        let hot = (shape.HotSpot.x, shape.HotSpot.y);
        let size = (shape.Width, shape.Height);
        pointer::image(kind, size, shape.Pitch, hot, &data)
    }
}
