//! Shows the screen of another device on one of this device's monitors.
//!
//! The window never becomes active and takes no input, so that everything here is as it was
//! when it disappears. It is an ordinary window without a frame, and does not switch the
//! monitor to another mode.

use super::{
    super::{input, power, wide},
    codec::{Decoded, PatientDecoder, Stuck},
    gpu::{Converter, Direction, Gpu},
    libraries::{self, Media},
    menu::Painter,
};
use crate::{
    geometry::Screen,
    log,
    menu::{Look, Menu, Part, Visitor},
    proto::Video,
    screen::{Counter, Item, PointerImage, Size, encoded_size, placed},
};
use anyhow::{Context, Result, ensure};
use std::{
    collections::VecDeque,
    mem::ManuallyDrop,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU64, Ordering::Relaxed},
        mpsc::Sender,
    },
    thread,
    time::{Duration, Instant},
};
use windows::{
    Win32::{
        Foundation::{CloseHandle, HANDLE, HWND, LPARAM, LRESULT, WPARAM},
        Graphics::{
            Direct2D::{Common::*, *},
            Direct3D11::{D3D11_TEXTURE2D_DESC, ID3D11Texture2D},
            Dxgi::{Common::*, *},
        },
        System::{
            LibraryLoader::GetModuleHandleW,
            Threading::{CreateEventW, INFINITE, SetEvent, WaitForSingleObject},
        },
        UI::WindowsAndMessaging::*,
    },
    core::{Interface, PCWSTR, w},
};
use windows_sys::Win32::Graphics::Dwm::{
    DWMWA_TRANSITIONS_FORCEDISABLED, DwmFlush, DwmSetWindowAttribute,
};

/// The pointer can move much more often than a monitor can show.
const DRAW_EVERY: Duration = Duration::from_millis(4);
const RETRY: Duration = Duration::from_secs(1);
/// The same for a screen that is pinned, if trying again right away did not help.
const RETRY_PINNED: Duration = Duration::from_secs(10);
/// How often to look after a screen that is pinned.
const CHECK_EVERY: Duration = Duration::from_secs(1);
/// A pinned screen that is interrupted stays for this long. It is often back in a moment, for
/// example when a program there fills the screen.
const PATIENCE: Duration = Duration::from_secs(2);
/// How often to ask again for a pinned screen that was refused.
const ASK_EVERY: Duration = Duration::from_secs(3);
/// How often the other device is told that somebody is here. Its screen is on for at least a
/// minute after that.
const KEEP_AWAKE_EVERY: Duration = Duration::from_secs(20);
/// The other device never sends more ahead than this, unless something is wrong with it.
const MAX_WAITING: usize = 64 << 20;
/// Every request for pictures gets another number. See `Video::Play`.
static VISITS: AtomicU64 = AtomicU64::new(1);

/// Exists as long as the other device's screen may have to be shown.
pub struct Viewer {
    shared: Arc<Shared>,
}

struct Shared {
    inbox: Mutex<Inbox>,
    wake: Wake,
    link: Sender<Video>,
    is_visible: AtomicBool,
}

struct Inbox {
    items: VecDeque<Item>,
    /// How many bytes those are.
    waiting: usize,
    /// The pointer on the other device. The screen is shown while it is there.
    visitor: Option<Visitor>,
    /// The screen is also shown while the pointer is elsewhere.
    is_pinned: bool,
    /// How often there was a new reason to show it. The pointer can leave and come back before
    /// anyone looks here.
    visits: u64,
    menu: Menu,
    /// What the other device is called in it.
    name: Arc<str>,
    closed: bool,
}

impl Inbox {
    fn is_wanted(&self) -> bool {
        self.visitor.is_some() || self.is_pinned
    }
}

/// The windows of all viewers, and how many cameras there are.
static WINDOWS: Mutex<(Vec<isize>, usize)> = Mutex::new((vec![], 0));

/// As long as this exists, whoever sees this device's screen does not see those of others on it.
/// Those have not agreed to that, and the menu and the pointer there are of no use to them.
pub struct OutOfPicture(());

impl OutOfPicture {
    /// Has to be there before the first picture is taken.
    pub fn new() -> Result<Self> {
        let changed = change_windows(|_, cameras| *cameras += 1);
        let this = Self(());
        if changed? > 0 {
            // They are gone from what others see when the system has put the screen together again.
            unsafe { DwmFlush() };
        }
        Ok(this)
    }
}

impl Drop for OutOfPicture {
    fn drop(&mut self) {
        let _ = change_windows(|_, cameras| *cameras -= 1);
    }
}

/// Otherwise they can be captured as usual, so that the user can take pictures of them. Returns how
/// many of them can be seen here now, and fails if one of them could be seen by others.
fn change_windows(change: impl FnOnce(&mut Vec<isize>, &mut usize)) -> Result<usize> {
    let mut both = WINDOWS.lock().unwrap();
    let (windows, cameras) = &mut *both;
    change(windows, cameras);
    let mut visible = 0;
    let mut result = Ok(());
    for window in windows {
        let window = HWND(*window as _);
        unsafe {
            visible += IsWindowVisible(window).as_bool() as usize;
            if *cameras == 0 {
                let _ = SetWindowDisplayAffinity(window, WDA_NONE);
            } else if SetWindowDisplayAffinity(window, WDA_EXCLUDEFROMCAPTURE).is_err() {
                // Older versions of Windows can only make them black.
                result = result.and(SetWindowDisplayAffinity(window, WDA_MONITOR));
            }
        }
    }
    result.context("the screen of another computer cannot be left out of the picture")?;
    Ok(visible)
}

struct Wake(HANDLE);

unsafe impl Send for Wake {}
unsafe impl Sync for Wake {}

impl Drop for Wake {
    fn drop(&mut self) {
        let _ = unsafe { CloseHandle(self.0) };
    }
}

impl Viewer {
    /// Gets everything ready to show a screen in `area`. `report` is told if that is not
    /// possible, and whether it will not be tried again. `appeared` is called when `is_visible` has
    /// changed.
    pub fn open(
        area: Screen,
        link: Sender<Video>,
        report: impl Fn(String, bool) + Send + 'static,
        appeared: impl Fn() + Send + 'static,
    ) -> Result<Self> {
        let shared = Arc::new(Shared {
            inbox: Mutex::new(Inbox {
                items: VecDeque::new(),
                waiting: 0,
                visitor: None,
                is_pinned: false,
                visits: 0,
                menu: Menu::new(area),
                name: "".into(),
                closed: false,
            }),
            wake: Wake(unsafe { CreateEventW(None, false, false, None)? }),
            link,
            is_visible: AtomicBool::new(false),
        });
        let copy = shared.clone();
        thread::Builder::new()
            .name("screen-viewer".into())
            .spawn(move || copy.run(area, report, appeared))?;
        Ok(Self { shared })
    }

    /// Something arrived from the other device.
    pub fn receive(&self, item: Item) -> Result<()> {
        {
            let mut inbox = self.shared.inbox.lock().unwrap();
            inbox.waiting += item.memory();
            ensure!(inbox.waiting <= MAX_WAITING, "more than was asked for");
            inbox.items.push_back(item);
        }
        self.shared.wake();
        Ok(())
    }

    /// The pointer on the other device, or nothing if it is not there, and whether to show the
    /// screen in any case. Called on the input thread for every movement.
    pub fn follow(&self, visitor: Option<Visitor>, is_pinned: bool) {
        {
            let mut inbox = self.shared.inbox.lock().unwrap();
            if (inbox.visitor, inbox.is_pinned) == (visitor, is_pinned) {
                return;
            }
            let was_wanted = inbox.is_wanted();
            (inbox.visitor, inbox.is_pinned) = (visitor, is_pinned);
            inbox.visits += (inbox.is_wanted() && !was_wanted) as u64;
            inbox.menu.follow(visitor, is_pinned, Instant::now());
        }
        self.shared.wake();
    }

    /// Offers a menu for the device with this name, or none.
    pub fn set_menu(&self, name: Option<&str>) {
        {
            let mut inbox = self.shared.inbox.lock().unwrap();
            inbox.menu.set_useful(name.is_some());
            if let Some(name) = name {
                inbox.name = name.into();
            }
        }
        self.shared.wake();
    }

    /// A button of the mouse is pressed there. Tells which part of the menu that is on, if any.
    pub fn press(&self) -> Option<Part> {
        let part = {
            let mut inbox = self.shared.inbox.lock().unwrap();
            inbox.menu.press(Instant::now())
        };
        if part.is_some() {
            self.shared.wake(); // It may open.
        }
        part
    }

    /// Whether the monitor shows the other screen right now.
    pub fn is_visible(&self) -> bool {
        self.shared.is_visible.load(Relaxed)
    }
}

impl Drop for Viewer {
    fn drop(&mut self) {
        let mut inbox = self.shared.inbox.lock().unwrap();
        inbox.closed = true;
        let _ = self.shared.link.send(Video::Pause);
        drop(inbox);
        self.shared.wake();
    }
}

impl Shared {
    fn wake(&self) {
        let _ = unsafe { SetEvent(self.wake.0) };
    }

    /// Nothing is sent after this has been closed. It could disturb the next viewer, which
    /// uses the same link.
    fn send(&self, message: Video) {
        let inbox = self.inbox.lock().unwrap();
        if !inbox.closed {
            let _ = self.link.send(message);
        }
    }

    fn set_visible(&self, visible: bool, appeared: &impl Fn()) {
        if self.is_visible.swap(visible, Relaxed) != visible {
            appeared();
        }
    }

    fn run(&self, area: Screen, report: impl Fn(String, bool), appeared: impl Fn()) {
        input::raise_thread_priority();
        let mut reported = String::new();
        let mut failures = 0;
        loop {
            let start = Instant::now();
            let Err(error) = self.show(area, &appeared) else {
                return;
            };
            // Its window is gone.
            self.inbox.lock().unwrap().menu.set_screen(None);
            self.set_visible(false, &appeared);
            let text = format!("{error:#}");
            if error.is::<Stuck>() {
                log!("showing a screen: {text}");
                return report(text, true);
            }
            // A graphics card can be reset at any time. Everything is made again after that, and
            // only if it does not help is there something to report.
            let had_worked = start.elapsed() > Duration::from_secs(10);
            failures = if had_worked { 1 } else { failures + 1 };
            if failures <= 2 {
                log!("showing a screen: {text}");
            }
            if failures > 1 && text != reported {
                reported.clone_from(&text);
                report(text, false);
            }
            thread::sleep(RETRY);
            if !self.start_over(failures > 1) {
                return;
            }
        }
    }

    /// Forgets what has arrived. If `needed`, waits until there is a reason to try again, which
    /// is the pointer being there, or some time having passed if the screen is pinned. False if
    /// this has been closed.
    fn start_over(&self, needed: bool) -> bool {
        let start = Instant::now();
        loop {
            let left = {
                let mut inbox = self.inbox.lock().unwrap();
                inbox.items.clear();
                inbox.waiting = 0;
                if inbox.closed {
                    return false;
                }
                if !needed || inbox.visitor.is_some() {
                    return true;
                }
                let left = RETRY_PINNED.saturating_sub(start.elapsed());
                if inbox.is_pinned && left.is_zero() {
                    return true;
                }
                inbox.is_pinned.then_some(left)
            };
            let wait = left.map_or(INFINITE, |left| left.as_millis() as u32 + 1);
            unsafe { WaitForSingleObject(self.wake.0, wait) };
        }
    }

    fn show(&self, area: Screen, appeared: &impl Fn()) -> Result<()> {
        let _media = Media::start().context("the media features of Windows are not installed")?;
        let room = (area.w as u32, area.h as u32);
        let window = Window::new(area)?;
        let mut stage = Stage::new(&window, area)?;
        self.send(Video::Prepare(room));

        let (mut pointer, mut wanted, mut visit) = (None, false, 0);
        // The number of the latest request for pictures, if there is one, and when it was sent last.
        let (mut asked, mut asked_at) = (None, Instant::now());
        // Nothing is shown until the first new picture is there.
        let (mut fresh, mut changed) = (false, false);
        let (mut refused, mut interrupted) = (false, None::<Instant>);
        let mut drawn = None::<Instant>;
        let mut checked = Instant::now();
        let mut counter = Counter::default();
        // What the menu looks like and what it is called, and when that changes by itself.
        let (mut menu, mut menu_due) = (None, None::<Duration>);
        // After starting over, what there is to do was already there before.
        let mut is_first = true;
        loop {
            let due = drawn.map_or(Duration::ZERO, |d| DRAW_EVERY.saturating_sub(d.elapsed()));
            let wait = if std::mem::take(&mut is_first) {
                0
            } else if changed && fresh {
                due.as_millis() as u32
            } else if wanted {
                CHECK_EVERY.as_millis() as u32
            } else {
                INFINITE
            };
            let wait = menu_due.map_or(wait, |due| wait.min(due.as_millis() as u32 + 1));
            window.wait(self.wake.0, wait);

            let (items, now, is_wanted, is_pinned, visits) = {
                let mut inbox = self.inbox.lock().unwrap();
                if inbox.closed {
                    return Ok(());
                }
                let items = std::mem::take(&mut inbox.items);
                inbox.waiting = 0;
                let is_wanted = inbox.is_wanted();
                (
                    items,
                    inbox.visitor.map(|visitor| visitor.at),
                    is_wanted,
                    inbox.is_pinned,
                    inbox.visits,
                )
            };
            let hide = || {
                window.hide();
                self.set_visible(false, appeared);
            };
            if (is_wanted, visits) != (wanted, visit) {
                (wanted, visit) = (is_wanted, visits);
                (fresh, refused, interrupted) = (false, false, None);
                if !wanted {
                    hide();
                }
                let Counter { total, most, .. } = std::mem::take(&mut counter);
                if total > 0 {
                    log!("showed {total} pictures of a screen, up to {most} per second");
                }
                asked = None;
                if !wanted {
                    self.send(Video::Pause);
                }
            }
            // Asking turns the other screen on. That must not happen just because the two devices
            // have found each other again, while this one is locked or nobody is here.
            if wanted && asked.is_none() && (now.is_some() || power::is_watched()) {
                let visit = VISITS.fetch_add(1, Relaxed);
                (asked, asked_at) = (Some(visit), Instant::now());
                self.send(Video::Play { room, visit });
            }
            changed |= now != pointer;
            pointer = now;

            for item in items {
                match item {
                    Item::Picture(picture) => {
                        // The next one may build on it, so it is decoded in any case.
                        let decoded = match stage.decoder.decode(picture.data) {
                            Err(error) if error.is::<Stuck>() => {
                                hide();
                                // Whoever touches anything that the decoder also uses may have to
                                // wait for it.
                                std::mem::forget(stage);
                                return Err(error);
                            }
                            decoded => decoded?,
                        };
                        if let Some(decoded) = decoded
                            && wanted
                            && Some(picture.visit) == asked
                        {
                            stage.picture = Some((decoded, picture.size, picture.screen));
                            (fresh, refused, interrupted) = (true, false, None);
                            counter.add(Instant::now());
                        }
                        self.send(Video::Taken);
                    }
                    Item::Pointer(image) => stage.set_pointer(&image)?,
                    Item::PointerVisible(visible) => stage.pointer_visible = visible,
                    Item::Interrupted if is_pinned && fresh && interrupted.is_none() => {
                        interrupted = Some(Instant::now());
                    }
                    Item::Interrupted | Item::Failed(_) | Item::Refused => {
                        // Rather show nothing than something that no longer reacts.
                        refused = matches!(item, Item::Refused);
                        fresh = false;
                        hide();
                    }
                }
                changed = true;
            }
            if interrupted.is_some_and(|since| since.elapsed() >= PATIENCE) {
                (fresh, interrupted) = (false, None);
                hide();
            }

            let new_menu = {
                let mut inbox = self.inbox.lock().unwrap();
                let is_usable = wanted && fresh && stage.painter.is_some();
                let picture = stage.picture.as_ref().filter(|_| is_usable);
                inbox.menu.set_screen(picture.map(|(_, _, screen)| *screen));
                inbox.menu.hide_pointer(!stage.pointer_visible);
                let (look, due) = inbox.menu.look(Instant::now());
                menu_due = due;
                look.map(|look| (look, inbox.name.clone()))
            };
            changed |= new_menu != menu;
            menu = new_menu;

            let is_due = drawn.is_none_or(|d| d.elapsed() >= DRAW_EVERY);
            if wanted && fresh && changed && is_due {
                window.show();
                let menu = menu.as_ref().map(|(look, name)| (look, &**name));
                stage.draw(pointer, menu)?;
                drawn = Some(Instant::now());
                changed = false;
                self.set_visible(true, appeared);
            }

            if wanted && checked.elapsed() >= CHECK_EVERY {
                checked = Instant::now();
                let since = asked_at.elapsed();
                // To whoever sits here, the screen is one of this device's monitors. It should turn
                // itself off when the others do, and not before.
                let is_due =
                    (fresh && since >= KEEP_AWAKE_EVERY) || (refused && since >= ASK_EVERY);
                if let Some(visit) = asked
                    && is_pinned
                    && is_due
                    && power::is_watched()
                {
                    asked_at = Instant::now();
                    self.send(Video::Play { room, visit });
                }
                if fresh {
                    window.stay_on_top(pointer.is_some());
                }
            }
        }
    }
}

struct Window {
    handle: HWND,
    area: Screen,
}

impl Window {
    fn new(area: Screen) -> Result<Self> {
        unsafe extern "system" fn proc(window: HWND, msg: u32, w: WPARAM, l: LPARAM) -> LRESULT {
            match msg {
                WM_SETCURSOR => {
                    unsafe { SetCursor(None) };
                    LRESULT(1)
                }
                WM_MOUSEACTIVATE => LRESULT(MA_NOACTIVATE as isize),
                WM_ERASEBKGND => LRESULT(1),
                _ => unsafe { DefWindowProcW(window, msg, w, l) },
            }
        }
        unsafe {
            let class = w!("UnborderScreen");
            let module = GetModuleHandleW(None)?.into();
            // This fails if it is already there, which is fine.
            RegisterClassW(&WNDCLASSW {
                lpfnWndProc: Some(proc),
                hInstance: module,
                lpszClassName: class,
                ..Default::default()
            });
            let title = wide("Unborder");
            let handle = CreateWindowExW(
                WS_EX_TOPMOST | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE,
                class,
                PCWSTR(title.as_ptr()),
                WS_POPUP,
                area.x,
                area.y,
                area.w,
                area.h,
                None,
                None,
                Some(module),
                None,
            )?;
            // Otherwise it fades in and out, and is late both times.
            let no_animation: i32 = 1;
            DwmSetWindowAttribute(
                handle.0,
                DWMWA_TRANSITIONS_FORCEDISABLED as u32,
                (&raw const no_animation).cast(),
                size_of_val(&no_animation) as u32,
            );
            let this = Self { handle, area };
            change_windows(|windows, _| windows.push(handle.0 as isize))?;
            Ok(this)
        }
    }

    fn show(&self) {
        unsafe {
            if !IsWindowVisible(self.handle).as_bool() {
                self.place(SWP_SHOWWINDOW);
            }
        }
    }

    /// Puts it in front of everything else.
    fn place(&self, flags: SET_WINDOW_POS_FLAGS) {
        unsafe {
            // Below the window that hides the pointer, which also receives dragged files.
            let cover = HWND(input::cover());
            let above = if IsWindowVisible(cover).as_bool() {
                cover
            } else {
                HWND_TOPMOST
            };
            let Screen { x, y, w, h, .. } = self.area;
            let flags = flags | SWP_NOACTIVATE;
            let _ = SetWindowPos(self.handle, Some(above), x, y, w, h, flags);
        }
    }

    /// The taskbar of this monitor comes to the front now and then, for example when another one
    /// is used. While the pointer is on another device whose screen is on the same monitor, that
    /// one has to be in front. `is_there` if it is this one.
    fn stay_on_top(&self, is_there: bool) {
        let is_elsewhere = unsafe { IsWindowVisible(HWND(input::cover())) }.as_bool();
        if is_there || !is_elsewhere {
            self.place(SET_WINDOW_POS_FLAGS(0));
        }
    }

    fn hide(&self) {
        let _ = unsafe { ShowWindow(self.handle, SW_HIDE) };
    }

    /// Waits for `wake` or for messages, and handles those.
    fn wait(&self, wake: HANDLE, milliseconds: u32) {
        unsafe {
            MsgWaitForMultipleObjectsEx(
                Some(&[wake]),
                milliseconds,
                QS_ALLINPUT,
                MWMO_INPUTAVAILABLE,
            );
            let mut msg = MSG::default();
            while PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE).as_bool() {
                DispatchMessageW(&msg);
            }
        }
    }
}

impl Drop for Window {
    fn drop(&mut self) {
        let is_other = |window: &isize| *window != self.handle.0 as isize;
        let _ = change_windows(|windows, _| windows.retain(is_other));
        let _ = unsafe { DestroyWindow(self.handle) };
    }
}

/// Everything needed to draw.
pub(super) struct Stage {
    room: Size,
    pub decoder: PatientDecoder,
    /// The latest picture, its size without padding, and the monitor it shows.
    pub picture: Option<(Decoded, Size, Screen)>,
    pointer: Option<(ID2D1Bitmap1, PointerImage)>,
    pub pointer_visible: bool,
    converter: Option<Converter>,
    /// For the menu. Everything else works without it.
    painter: Option<Painter>,
    drawing: ID2D1DeviceContext,
    chain: IDXGISwapChain1,
    surface: ID3D11Texture2D,
    gpu: Gpu,
}

impl Stage {
    fn new(window: &Window, area: Screen) -> Result<Self> {
        let gpu = Gpu::for_screen(&area)?;
        let room = (area.w as u32, area.h as u32);
        let desc = DXGI_SWAP_CHAIN_DESC1 {
            Width: room.0,
            Height: room.1,
            Format: DXGI_FORMAT_B8G8R8A8_UNORM,
            SampleDesc: DXGI_SAMPLE_DESC {
                Count: 1,
                Quality: 0,
            },
            BufferUsage: DXGI_USAGE_RENDER_TARGET_OUTPUT,
            BufferCount: 3,
            Scaling: DXGI_SCALING_STRETCH,
            // Always shows the newest picture that is ready, without tearing.
            SwapEffect: DXGI_SWAP_EFFECT_FLIP_DISCARD,
            AlphaMode: DXGI_ALPHA_MODE_IGNORE,
            ..Default::default()
        };
        unsafe {
            let handle = window.handle;
            let chain =
                gpu.factory
                    .CreateSwapChainForHwnd(&gpu.device, handle, &desc, None, None)?;
            let leave_alone = DXGI_MWA_NO_WINDOW_CHANGES | DXGI_MWA_NO_ALT_ENTER;
            gpu.factory.MakeWindowAssociation(handle, leave_alone)?;
            let surface: ID3D11Texture2D = chain.GetBuffer(0)?;

            let drawing = draw_on(&gpu, &surface)?;
            // On a very large monitor, the pictures are smaller than the room.
            let largest = encoded_size(room, room);
            let painter = Painter::new(&drawing, area.scale)
                .inspect_err(|e| log!("there is no menu on screens: {e:#}"))
                .ok();
            Ok(Self {
                room,
                decoder: PatientDecoder::new(&gpu, largest).context("starting the decoder")?,
                picture: None,
                pointer: None,
                pointer_visible: true,
                converter: None,
                painter,
                drawing,
                chain,
                surface,
                gpu,
            })
        }
    }

    fn set_pointer(&mut self, image: &PointerImage) -> Result<()> {
        let (width, height) = image.size;
        let size = D2D_SIZE_U { width, height };
        let properties = bitmap(D2D1_ALPHA_MODE_PREMULTIPLIED, D2D1_BITMAP_OPTIONS_NONE);
        let data = image.data.as_ptr().cast();
        let made = unsafe {
            self.drawing
                .CreateBitmap(size, Some(data), width * 4, &properties)?
        };
        self.pointer = Some((made, image.clone()));
        Ok(())
    }

    /// Draws the latest picture, with the pointer at this position of the other device if it is
    /// there, and the menu with the name of that device if it is open.
    fn draw(&mut self, at: Option<(i32, i32)>, menu: Option<(&Look, &str)>) -> Result<()> {
        self.compose(at, menu)?;
        // Without waiting for the monitor: what is newer simply replaces it.
        Ok(unsafe { self.chain.Present(0, DXGI_PRESENT(0)) }.ok()?)
    }

    fn compose(&mut self, at: Option<(i32, i32)>, menu: Option<(&Look, &str)>) -> Result<()> {
        let Some((picture, size, screen)) = &self.picture else {
            return Ok(());
        };
        let mut desc = D3D11_TEXTURE2D_DESC::default();
        unsafe { picture.texture.GetDesc(&mut desc) };
        let from = (desc.Width, desc.Height);
        if self.converter.as_ref().is_none_or(|c| c.from != from) {
            let new = Converter::new(&self.gpu, from, self.room, Direction::ToScreen)?;
            self.converter = Some(new);
        }
        let place = placed((screen.w as u32, screen.h as u32), self.room);
        if let Some(converter) = &self.converter {
            let (texture, slice) = (&picture.texture, picture.slice);
            converter.convert(texture, slice, *size, &self.surface, place)?;
        }

        // A program there can hide the pointer, but in the open menu it is needed.
        let is_open = menu.is_some_and(|(look, _)| matches!(look, Look::Bar(_)));
        let has_pointer = self.pointer_visible || is_open;
        unsafe { self.drawing.BeginDraw() };
        if let Some((look, name)) = menu
            && let Some(painter) = &self.painter
        {
            painter.draw(&self.drawing, look, name);
        }
        // The pointer is drawn here instead of being part of the video, so it follows the mouse
        // without the delay that the video has.
        let at = at.filter(|at| screen.contains((at.0 as f64, at.1 as f64)));
        if let Some((bitmap, image)) = &self.pointer
            && has_pointer
            && let Some(at) = at
        {
            let scale = place.2 as f32 / screen.w as f32;
            let left = place.0 as f32 + (at.0 - screen.x - image.hot.0) as f32 * scale;
            let top = place.1 as f32 + (at.1 - screen.y - image.hot.1) as f32 * scale;
            let (left, top) = (left.round(), top.round());
            let rect = D2D_RECT_F {
                left,
                top,
                right: left + image.size.0 as f32 * scale,
                bottom: top + image.size.1 as f32 * scale,
            };
            let smooth = D2D1_INTERPOLATION_MODE_LINEAR;
            let rect = Some(&raw const rect);
            unsafe {
                self.drawing
                    .DrawBitmap(bitmap, rect, 1.0, smooth, None, None)
            };
        }
        unsafe { self.drawing.EndDraw(None, None)? };
        Ok(())
    }
}

/// To draw shapes, text and small pictures on `surface`.
pub(super) fn draw_on(gpu: &Gpu, surface: &ID3D11Texture2D) -> Result<ID2D1DeviceContext> {
    unsafe {
        let device = libraries::drawing_device(&gpu.device.cast()?)?;
        let drawing = device.CreateDeviceContext(D2D1_DEVICE_CONTEXT_OPTIONS_NONE)?;
        let options = D2D1_BITMAP_OPTIONS_TARGET | D2D1_BITMAP_OPTIONS_CANNOT_DRAW;
        let properties = bitmap(D2D1_ALPHA_MODE_IGNORE, options);
        let target: IDXGISurface = surface.cast()?;
        let target = drawing.CreateBitmapFromDxgiSurface(&target, Some(&properties))?;
        drawing.SetTarget(&target);
        Ok(drawing)
    }
}

/// One dot per pixel, whatever the scale of the monitor.
fn bitmap(alpha: D2D1_ALPHA_MODE, options: D2D1_BITMAP_OPTIONS) -> D2D1_BITMAP_PROPERTIES1 {
    D2D1_BITMAP_PROPERTIES1 {
        pixelFormat: D2D1_PIXEL_FORMAT {
            format: DXGI_FORMAT_B8G8R8A8_UNORM,
            alphaMode: alpha,
        },
        dpiX: 96.0,
        dpiY: 96.0,
        bitmapOptions: options,
        colorContext: ManuallyDrop::new(None),
    }
}
