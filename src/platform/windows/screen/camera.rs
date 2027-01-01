//! Watches the main monitor of this device, for everybody who wants to see it.
//!
//! A program can only capture a monitor once at a time, but several other devices can show it. So
//! they share what has been captured, and the graphics card that it is on.

use super::{
    super::lock::{
        self,
        picture::{News, Picture},
    },
    gpu::Gpu,
    pointer, viewer,
};
use crate::{
    lock::Session,
    screen::{Item, PointerImage, Size},
};
use anyhow::{Context, Result, ensure};
use std::{
    fmt, mem,
    sync::{Arc, Condvar, Mutex, MutexGuard},
    time::{Duration, Instant},
};
use windows::{
    Win32::{
        Foundation::{E_ACCESSDENIED, E_INVALIDARG},
        Graphics::{
            Direct3D11::{D3D11_TEXTURE2D_DESC, ID3D11DeviceContext, ID3D11Texture2D},
            Dxgi::{Common::*, *},
        },
    },
    core::{Error, Interface},
};

pub struct Camera {
    state: Mutex<State>,
    changed: Condvar,
    context: ID3D11DeviceContext,
    size: Size,
    /// The latest picture.
    picture: ID3D11Texture2D,
    _privacy: viewer::OutOfPicture,
}

/// Everything here belongs to the device of a `Gpu`, which is safe to use on several threads.
unsafe impl Send for Camera {}
unsafe impl Sync for Camera {}

struct State {
    /// Nothing if it does not work any more. There can be no other one while this exists.
    way: Option<Way>,
    /// Somebody waits for the system to report a change, and the others wait for them.
    is_watched: bool,
    /// How many pictures there have been.
    pictures: u64,
    /// When the latest wait for something new has begun, or when capturing has started.
    looked: Instant,
    /// The latest picture is from after this, but it is not known how much.
    newer_than: Option<Instant>,
    /// The latest image of the pointer, and how many there have been.
    pointer: Option<PointerImage>,
    pointers: u64,
    pointer_visible: Option<bool>,
}

/// Where the pictures come from.
#[derive(Clone)]
enum Way {
    Windows(IDXGIOutputDuplication),
    /// Only for the field for the PIN.
    Helper(Arc<Picture>),
}

/// What the system has reported.
pub struct Frame {
    info: DXGI_OUTDUPL_FRAME_INFO,
    resource: Option<IDXGIResource>,
}

/// What is new on the screen.
#[derive(Default)]
pub struct Seen {
    pub pointer: Option<PointerImage>,
    pub pointer_visible: Option<bool>,
    /// It belongs to the system, and is only there until the frame is released.
    pub picture: Option<ID3D11Texture2D>,
}

/// The screen as one other device sees it. It is captured as long as there is one of these.
pub struct Capture {
    gpu: Arc<Gpu>,
    camera: Arc<Camera>,
    /// The number of the last picture and of the last image of the pointer that it knows.
    pictures: u64,
    pointers: u64,
    pointer_visible: Option<bool>,
}

/// What decides where the pictures come from. The one in the tests is not real.
trait System {
    fn duplicate(&self, gpu: &Gpu) -> Result<IDXGIOutputDuplication>;
    fn session(&self) -> Session;
    /// The field for the PIN, from the helper with the rights of the system.
    fn open(&self, gpu: &Gpu, size: Size) -> Result<Picture>;
}

struct Windows;

impl System for Windows {
    fn duplicate(&self, gpu: &Gpu) -> Result<IDXGIOutputDuplication> {
        duplicate(gpu)
    }

    fn session(&self) -> Session {
        lock::own_session()
    }

    fn open(&self, gpu: &Gpu, size: Size) -> Result<Picture> {
        Picture::open(gpu, size)
    }
}

impl Capture {
    /// `size` is how large the monitor is.
    pub fn start(gpu: &Arc<Gpu>, size: Size) -> Result<Self> {
        Self::start_with(&Windows, gpu, size)
    }

    fn start_with(system: &impl System, gpu: &Arc<Gpu>, size: Size) -> Result<Self> {
        let mut current = gpu.camera.lock().unwrap();
        let works = |camera: &&Arc<Camera>| camera.state.lock().unwrap().way.is_some();
        let camera = match current.as_ref().filter(works) {
            Some(camera) => camera.clone(),
            None => {
                let camera = Arc::new(Camera::start(system, gpu, size)?);
                *current = Some(camera.clone());
                camera
            }
        };
        let capture = Self {
            gpu: gpu.clone(),
            camera,
            pictures: 0,
            pointers: 0,
            pointer_visible: None,
        };
        drop(current);
        // The resolution has just changed, and not everybody knows yet.
        ensure!(capture.camera.size == size, lost());
        Ok(capture)
    }

    /// The latest picture. It may already be a newer one than `next` has told about.
    pub fn picture(&self) -> &ID3D11Texture2D {
        &self.camera.picture
    }

    /// Whether the latest picture is from after this time. False if that is not certain, or if there
    /// is no picture. The first one is what was on the screen when capturing has started.
    pub fn is_newer_than(&self, time: Option<Instant>) -> bool {
        let newer_than = self.camera.state.lock().unwrap().newer_than;
        time.is_some_and(|time| newer_than >= Some(time))
    }

    /// Waits for something to change. True if it was the screen, and not just the pointer, which
    /// `tell` hears about. Its position is not told: the other device is the one that moves it.
    pub fn next(&mut self, wait: Duration, mut tell: impl FnMut(Item)) -> Result<bool> {
        let until = Instant::now() + wait;
        let camera = self.camera.clone();
        let mut state = camera.state.lock().unwrap();
        loop {
            if self.pointers != state.pointers {
                self.pointers = state.pointers;
                state.pointer.clone().map(Item::Pointer).map(&mut tell);
            }
            if self.pointer_visible != state.pointer_visible {
                self.pointer_visible = state.pointer_visible;
                state
                    .pointer_visible
                    .map(Item::PointerVisible)
                    .map(&mut tell);
            }
            if self.pictures != state.pictures {
                self.pictures = state.pictures;
                return Ok(true);
            }
            let Some(way) = state.way.clone() else {
                return Err(lost());
            };
            let left = until.saturating_duration_since(Instant::now());
            if state.is_watched {
                if left.is_zero() {
                    return Ok(false);
                }
                state = camera.changed.wait_timeout(state, left).unwrap().0;
                continue;
            }

            state.is_watched = true;
            // What was there when the last wait began was taken by that one.
            let looked = mem::replace(&mut state.looked, Instant::now());
            let pictures = state.pictures;
            drop(state);
            let (after, seen) = camera.watch(&way, left);
            state = after;
            state.is_watched = false;
            if state.pictures != pictures {
                state.newer_than = Some(looked);
            }
            if seen.is_err() {
                state.way = None;
            }
            camera.changed.notify_all();
            if !seen? {
                return Ok(false);
            }
        }
    }
}

impl Drop for Capture {
    fn drop(&mut self) {
        let mut current = self.gpu.camera.lock().unwrap();
        let is_current = current
            .as_ref()
            .is_some_and(|c| Arc::ptr_eq(c, &self.camera));
        // This one, and the current one, which is the same.
        if is_current && Arc::strong_count(&self.camera) == 2 {
            *current = None;
            // Gone before anybody can start another one.
            self.camera.state.lock().unwrap().way = None;
        }
    }
}

impl Camera {
    fn start(system: &impl System, gpu: &Gpu, size: Size) -> Result<Self> {
        let privacy = viewer::OutOfPicture::new()?;
        let looked = Instant::now();
        Ok(Self {
            state: Mutex::new(State {
                way: Some(Way::find(system, gpu, size)?),
                is_watched: false,
                pictures: 0,
                looked,
                newer_than: None,
                pointer: None,
                pointers: 0,
                pointer_visible: None,
            }),
            changed: Condvar::new(),
            context: gpu.context.clone(),
            size,
            picture: gpu.texture(size, DXGI_FORMAT_B8G8R8A8_UNORM)?,
            _privacy: privacy,
        })
    }

    /// Waits for something new, and keeps it for everybody. False if there is nothing in time.
    fn watch(&self, way: &Way, wait: Duration) -> (MutexGuard<'_, State>, Result<bool>) {
        match way {
            Way::Windows(duplication) => {
                let frame = wait_for_frame(duplication, wait);
                let mut state = self.state.lock().unwrap();
                let seen = frame.and_then(|frame| match frame {
                    Some(frame) => self.take(&mut state, duplication, frame).map(|()| true),
                    None => Ok(false),
                });
                (state, seen)
            }
            Way::Helper(picture) => {
                let news = picture.next(wait, &self.picture);
                let mut state = self.state.lock().unwrap();
                // Most of the time, the field is just gone, and Windows allows it again.
                let seen = news.map(|news| state.keep(news)).map_err(|_| lost());
                (state, seen)
            }
        }
    }

    /// Keeps what is new for everybody.
    fn take(
        &self,
        state: &mut State,
        duplication: &IDXGIOutputDuplication,
        frame: Frame,
    ) -> Result<()> {
        let seen = frame.look(duplication, self.size)?;
        if seen.pointer.is_some() {
            state.pointer = seen.pointer;
            state.pointers += 1;
        }
        state.pointer_visible = seen.pointer_visible.or(state.pointer_visible);
        if let Some(picture) = seen.picture {
            unsafe { self.context.CopyResource(&self.picture, &picture) };
            state.pictures += 1;
        }
        unsafe { duplication.ReleaseFrame()? };
        Ok(())
    }
}

impl State {
    /// The same for what the helper says. False if that is nothing.
    fn keep(&mut self, news: News) -> bool {
        match news {
            News::Nothing => return false,
            News::Changed => self.pictures += 1,
            News::Pointer(image) => {
                self.pointer = Some(image);
                self.pointers += 1;
            }
            News::PointerVisible(is_visible) => self.pointer_visible = Some(is_visible),
        }
        true
    }
}

impl Way {
    fn find(system: &impl System, gpu: &Gpu, size: Size) -> Result<Self> {
        let error = match system.duplicate(gpu) {
            Ok(duplication) => return Ok(Self::Windows(duplication)),
            Err(error) => error,
        };
        let code = error.downcast_ref::<Error>().map(Error::code);
        if code == Some(E_ACCESSDENIED)
            && system.session() == Session::Locked
            && let Ok(picture) = system.open(gpu, size)
        {
            return Ok(Self::Helper(Arc::new(picture)));
        }
        // The log has said by now what is wrong with the helper. For everybody else, it is as if
        // there was none.
        Err(error)
    }
}

impl Frame {
    /// `size` is how large the monitor was when everything was made.
    pub fn look(self, duplication: &IDXGIOutputDuplication, size: Size) -> Result<Seen> {
        let Self { info, resource } = self;
        let mut seen = Seen::default();
        if info.LastMouseUpdateTime != 0 {
            if info.PointerShapeBufferSize > 0 {
                seen.pointer = pointer_image(duplication, info.PointerShapeBufferSize);
            }
            seen.pointer_visible = Some(info.PointerPosition.Visible.as_bool());
        }
        // The very first one often comes without a time, and is black. The real one follows.
        if info.LastPresentTime != 0 {
            let texture: ID3D11Texture2D = resource.context("no picture")?.cast()?;
            let mut desc = D3D11_TEXTURE2D_DESC::default();
            unsafe { texture.GetDesc(&mut desc) };
            // Copying between different sizes does nothing, without an error. The resolution has
            // just changed, and `screens_changed` is about to be called.
            ensure!((desc.Width, desc.Height) == size, lost());
            seen.picture = Some(texture);
        }
        Ok(seen)
    }
}

/// Starts to capture the monitor.
pub fn duplicate(gpu: &Gpu) -> Result<IDXGIOutputDuplication> {
    let output = gpu.output.as_ref();
    let output = output.context("the screen is not connected to a graphics card")?;
    let duplication = match unsafe { output.DuplicateOutput(&gpu.device) } {
        // There is still an older one here, which is just about to end.
        Err(e) if e.code() == E_INVALIDARG => Err(lost()),
        result => result.map_err(|e| refusal(e, gpu.cards())),
    }?;
    // Pictures of rotated screens arrive unrotated.
    let rotation = unsafe { duplication.GetDesc() }.Rotation;
    let upright = [DXGI_MODE_ROTATION_IDENTITY, DXGI_MODE_ROTATION_UNSPECIFIED];
    ensure!(
        upright.contains(&rotation),
        "rotated screens are not supported yet"
    );
    Ok(duplication)
}

/// The settings of Windows make this program use another graphics card than the one that the screen
/// is connected to, and Windows does not let it capture the screen then.
#[derive(Debug)]
pub struct OtherCard;

impl fmt::Display for OtherCard {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "Windows is set to run Unborder on another graphics card. In the graphics settings \
             there, choose “Let Windows decide” for Unborder, and start it again"
        )
    }
}

/// Why the screen cannot be captured, on a computer with this many graphics cards.
fn refusal(error: Error, cards: usize) -> anyhow::Error {
    if error.code() == DXGI_ERROR_UNSUPPORTED && cards > 1 {
        anyhow::Error::from(error).context(OtherCard)
    } else {
        anyhow::Error::from(error).context("the screen cannot be captured")
    }
}

/// Everything has to be made again.
fn lost() -> anyhow::Error {
    Error::from(DXGI_ERROR_ACCESS_LOST).into()
}

/// Nothing if there is none in time.
pub fn wait_for_frame(
    duplication: &IDXGIOutputDuplication,
    wait: Duration,
) -> Result<Option<Frame>> {
    let mut info = DXGI_OUTDUPL_FRAME_INFO::default();
    let mut resource = None;
    let wait = wait.as_millis() as u32;
    match unsafe { duplication.AcquireNextFrame(wait, &mut info, &mut resource) } {
        Ok(()) => Ok(Some(Frame { info, resource })),
        Err(e) if e.code() == DXGI_ERROR_WAIT_TIMEOUT => Ok(None),
        Err(e) => Err(e.into()),
    }
}

fn pointer_image(duplication: &IDXGIOutputDuplication, size: u32) -> Option<PointerImage> {
    let mut data = vec![0; size as usize];
    let mut shape = DXGI_OUTDUPL_POINTER_SHAPE_INFO::default();
    let mut needed = 0;
    unsafe {
        let to = data.as_mut_ptr().cast();
        duplication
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

#[cfg(test)]
pub(super) mod tests {
    use super::{
        super::{
            super::lock::picture::tests::{LockScreen, pointer},
            exchange::tests::gpu,
            tests::{SIZE, pattern, read},
        },
        *,
    };
    use std::{cell::Cell, thread};
    use windows::core::HRESULT;

    const SECOND: Duration = Duration::from_secs(1);

    /// Windows refuses to capture the screen, for this reason.
    struct Refused {
        code: HRESULT,
        session: Session,
        /// Without one, there is no service.
        screen: Option<LockScreen>,
        /// How often it was asked for the duplication, and for the helper.
        asked: Cell<(u32, u32)>,
    }

    impl System for Refused {
        fn duplicate(&self, _: &Gpu) -> Result<IDXGIOutputDuplication> {
            let (windows, helper) = self.asked.get();
            self.asked.set((windows + 1, helper));
            Err(Error::from(self.code)).context("the screen cannot be captured")
        }

        fn session(&self) -> Session {
            self.session
        }

        fn open(&self, gpu: &Gpu, size: Size) -> Result<Picture> {
            let (windows, helper) = self.asked.get();
            assert!(windows > helper, "Windows has to be asked first");
            self.asked.set((windows, helper + 1));
            let screen = self.screen.as_ref().context("there is no service")?;
            screen.open(gpu, size)
        }
    }

    fn refused(code: HRESULT, session: Session, screen: Option<&LockScreen>) -> Refused {
        Refused {
            code,
            session,
            screen: screen.cloned(),
            asked: Cell::default(),
        }
    }

    /// As if Windows had refused, and this was the field for the PIN.
    pub(in super::super) fn look_at(
        screen: &LockScreen,
        gpu: &Arc<Gpu>,
        size: Size,
    ) -> Result<Capture> {
        let system = refused(E_ACCESSDENIED, Session::Locked, Some(screen));
        Capture::start_with(&system, gpu, size)
    }

    fn code_of<T>(result: Result<T>) -> Option<HRESULT> {
        Some(result.err()?.downcast_ref::<Error>()?.code())
    }

    /// The next picture, and what was told until then.
    fn next(capture: &mut Capture) -> (Vec<u8>, Vec<Item>) {
        let mut items = Vec::new();
        let is_new = capture.next(3 * SECOND, |item| items.push(item)).unwrap();
        assert!(is_new, "there is no picture");
        (read(&capture.gpu, capture.picture()), items)
    }

    #[test]
    fn two_who_look_share_one_helper() {
        let Some(gpu) = gpu().map(Arc::new) else {
            return;
        };
        let (screen, image) = (LockScreen::new(), pointer((64, 64)));
        screen.set_pointer(&image);
        let system = refused(E_ACCESSDENIED, Session::Locked, Some(&screen));
        let start = || Capture::start_with(&system, &gpu, SIZE).unwrap();
        let (mut first, mut second) = (start(), start());
        assert!(next(&mut first).0 == pattern(0));
        assert!(next(&mut second).0 == pattern(0));
        // The pointer comes after the picture, and whoever waits for it gets it for both.
        let mut told = [&mut first, &mut second].map(|capture| {
            let mut items = Vec::new();
            let is_new = capture.next(SECOND / 5, |item| items.push(item));
            assert!(!is_new.unwrap());
            items
        });
        assert!(told[0] == told[1]);
        assert_eq!(told[0].pop(), Some(Item::PointerVisible(true)));
        assert!(told[0] == [Item::Pointer(image)]);

        // Both wait at the same time.
        thread::scope(|scope| {
            let waiting = [&mut first, &mut second]
                .map(|capture| scope.spawn(|| next(capture).0 == pattern(1)));
            thread::sleep(SECOND / 5);
            screen.show(1);
            for each in waiting {
                assert!(each.join().unwrap());
            }
        });
        assert_eq!((screen.starts(), screen.ends()), (1, 0));
        assert_eq!(system.asked.get(), (1, 1));

        // Whoever stays still gets pictures.
        drop(first);
        screen.show(2);
        assert!(next(&mut second).0 == pattern(2));
        assert_eq!(screen.ends(), 0);
        drop(second);
        let since = Instant::now();
        while screen.ends() == 0 {
            assert!(since.elapsed() < SECOND / 2, "it goes on");
            thread::sleep(Duration::from_millis(1));
        }
        assert_eq!(screen.starts(), 1);
    }

    #[test]
    fn a_picture_can_be_as_old_as_the_last_time_that_somebody_looked() {
        let Some(gpu) = gpu().map(Arc::new) else {
            return;
        };
        let (screen, before) = (LockScreen::new(), Instant::now());
        let start = || look_at(&screen, &gpu, SIZE).unwrap();
        let mut capture = start();
        assert!(!capture.is_newer_than(Some(before)), "there is none");
        next(&mut capture);
        while capture.next(SECOND / 5, |_| {}).unwrap() {}
        let quiet = Instant::now();
        assert!(capture.is_newer_than(Some(before)));
        assert!(!capture.is_newer_than(Some(quiet)));
        assert!(!capture.is_newer_than(None));

        // Nobody has looked after `quiet`, so it can be from before that.
        screen.show(1);
        assert!(next(&mut capture).0 == pattern(1));
        assert!(!capture.is_newer_than(Some(quiet)));
        screen.show(2);
        assert!(next(&mut capture).0 == pattern(2));
        assert!(capture.is_newer_than(Some(quiet)));

        // It gets the same picture, which is not newer because of that.
        let late = Instant::now();
        let mut second = start();
        assert!(next(&mut second).0 == pattern(2));
        assert!(second.is_newer_than(Some(quiet)));
        assert!(!second.is_newer_than(Some(late)));
    }

    /// The system decides anew where the pictures come from.
    #[test]
    fn everything_is_made_again_when_the_helper_has_ended() {
        let Some(gpu) = gpu().map(Arc::new) else {
            return;
        };
        let screen = LockScreen::new();
        let system = refused(E_ACCESSDENIED, Session::Locked, Some(&screen));
        let start = || Capture::start_with(&system, &gpu, SIZE).unwrap();
        let (mut first, mut second) = (start(), start());
        next(&mut first);
        next(&mut second);
        screen.unlock();
        for capture in [&mut first, &mut second] {
            let ended = capture.next(3 * SECOND, |_| {});
            assert_eq!(code_of(ended), Some(DXGI_ERROR_ACCESS_LOST));
        }
        // They still have the old one when they start again.
        let _third = Capture::start_with(&system, &gpu, SIZE);
        assert_eq!(system.asked.get(), (2, 2));
    }

    /// The user can only do something about it if there is another graphics card.
    #[test]
    fn another_graphics_card_is_a_reason_of_its_own() {
        let error = |code, cards| refusal(Error::from(code), cards);
        let other = error(DXGI_ERROR_UNSUPPORTED, 2);
        assert!(other.is::<OtherCard>());
        assert_eq!(code_of::<()>(Err(other)), Some(DXGI_ERROR_UNSUPPORTED));
        for (code, cards) in [
            (DXGI_ERROR_UNSUPPORTED, 1),
            (E_ACCESSDENIED, 2),
            (DXGI_ERROR_SESSION_DISCONNECTED, 2),
        ] {
            let error = error(code, cards);
            assert_eq!(error.to_string(), "the screen cannot be captured");
            assert_eq!(code_of::<()>(Err(error)), Some(code));
        }
    }

    #[test]
    fn without_the_helper_it_is_as_before() {
        let Some(gpu) = gpu().map(Arc::new) else {
            return;
        };
        let screen = LockScreen::new();
        let lost = DXGI_ERROR_ACCESS_LOST;
        for (code, session, screen, helpers) in [
            // A permission prompt, or it is not certain.
            (E_ACCESSDENIED, Session::Unlocked, Some(&screen), 0),
            (E_ACCESSDENIED, Session::Unknown, Some(&screen), 0),
            // This only takes a moment.
            (lost, Session::Locked, Some(&screen), 0),
            (E_ACCESSDENIED, Session::Locked, None, 1),
        ] {
            let system = refused(code, session, screen);
            let result = Capture::start_with(&system, &gpu, SIZE);
            let error = result.err().unwrap();
            assert_eq!(format!("{error}"), "the screen cannot be captured");
            assert_eq!(code_of::<()>(Err(error)), Some(code));
            assert_eq!(system.asked.get(), (1, helpers));
        }
        assert_eq!(screen.starts(), 0);
    }
}
