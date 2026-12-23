//! Shows the screen of another device on one of this device's monitors.
//!
//! The window never becomes active and takes no input, so that everything here is as it was
//! when it disappears. It is an ordinary window without a frame, and does not switch the
//! monitor to another mode.

use super::{
    super::{input, wide},
    codec::{Decoded, Decoder},
    gpu::{Converter, Direction, Gpu},
    libraries::{self, Media},
};
use crate::{
    geometry::Screen,
    log,
    proto::Video,
    screen::{Counter, Item, PointerImage, Size, encoded_size, placed},
};
use anyhow::{Context, Result, ensure};
use std::{
    collections::VecDeque,
    mem::ManuallyDrop,
    sync::{
        Arc, Mutex,
        atomic::{AtomicU64, Ordering::Relaxed},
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
use windows_sys::Win32::Graphics::Dwm::{DWMWA_TRANSITIONS_FORCEDISABLED, DwmSetWindowAttribute};

/// The pointer can move much more often than a monitor can show.
const DRAW_EVERY: Duration = Duration::from_millis(4);
const RETRY: Duration = Duration::from_secs(1);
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
}

#[derive(Default)]
struct Inbox {
    items: VecDeque<Item>,
    /// How many bytes those are.
    waiting: usize,
    /// Where the pointer is on the other device. The screen is shown while it is there.
    pointer: Option<(i32, i32)>,
    /// How often it has arrived there. It can leave and come back before anyone looks here.
    visits: u64,
    closed: bool,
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
    /// possible.
    pub fn open(
        area: Screen,
        link: Sender<Video>,
        report: impl Fn(String) + Send + 'static,
    ) -> Result<Self> {
        let shared = Arc::new(Shared {
            inbox: Mutex::default(),
            wake: Wake(unsafe { CreateEventW(None, false, false, None)? }),
            link,
        });
        let copy = shared.clone();
        thread::Builder::new()
            .name("screen-viewer".into())
            .spawn(move || copy.run(area, report))?;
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

    /// Where the pointer is on the other device, or nothing if it is not there. Called on the
    /// input thread for every movement.
    pub fn follow(&self, pointer: Option<(i32, i32)>) {
        {
            let mut inbox = self.shared.inbox.lock().unwrap();
            if inbox.pointer == pointer {
                return;
            }
            inbox.visits += inbox.pointer.is_none() as u64;
            inbox.pointer = pointer;
        }
        self.shared.wake();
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

    fn run(&self, area: Screen, report: impl Fn(String)) {
        input::raise_thread_priority();
        let mut reported = String::new();
        let mut failures = 0;
        loop {
            let start = Instant::now();
            let Err(error) = self.show(area) else { return };
            let text = format!("{error:#}");
            log!("showing a screen: {text}");
            // A graphics card can be reset at any time. Everything is made again after that, and
            // only if it does not help is there something to report.
            let had_worked = start.elapsed() > Duration::from_secs(10);
            failures = if had_worked { 1 } else { failures + 1 };
            if failures > 1 && text != reported {
                reported.clone_from(&text);
                report(text);
            }
            thread::sleep(RETRY);
            if !self.start_over(failures > 1) {
                return;
            }
        }
    }

    /// Forgets what has arrived. If `needed`, waits until there is a reason to try again, which
    /// is the pointer being there. False if this has been closed.
    fn start_over(&self, needed: bool) -> bool {
        loop {
            {
                let mut inbox = self.inbox.lock().unwrap();
                inbox.items.clear();
                inbox.waiting = 0;
                if inbox.closed {
                    return false;
                }
                if !needed || inbox.pointer.is_some() {
                    return true;
                }
            }
            unsafe { WaitForSingleObject(self.wake.0, INFINITE) };
        }
    }

    fn show(&self, area: Screen) -> Result<()> {
        let _media = Media::start().context("the media features of Windows are not installed")?;
        let room = (area.w as u32, area.h as u32);
        let window = Window::new(area)?;
        let mut stage = Stage::new(&window, area)?;
        self.send(Video::Prepare(room));

        let (mut pointer, mut visit) = (None, 0);
        // The number of the latest request for pictures.
        let mut asked = 0;
        // Nothing is shown until the first new picture is there.
        let (mut fresh, mut changed) = (false, false);
        let mut drawn = None::<Instant>;
        let mut counter = Counter::default();
        loop {
            let due = drawn.map_or(Duration::ZERO, |d| DRAW_EVERY.saturating_sub(d.elapsed()));
            let wait = if changed && fresh {
                due.as_millis() as u32
            } else {
                INFINITE
            };
            window.wait(self.wake.0, wait);

            let (items, now, visits) = {
                let mut inbox = self.inbox.lock().unwrap();
                if inbox.closed {
                    return Ok(());
                }
                let items = std::mem::take(&mut inbox.items);
                inbox.waiting = 0;
                (items, inbox.pointer, inbox.visits)
            };
            if (now.is_some(), visits) != (pointer.is_some(), visit) {
                visit = visits;
                fresh = false;
                if now.is_none() {
                    window.hide();
                }
                let Counter { total, most, .. } = std::mem::take(&mut counter);
                if total > 0 {
                    log!("showed {total} pictures of a screen, up to {most} per second");
                }
                self.send(if now.is_some() {
                    asked = VISITS.fetch_add(1, Relaxed);
                    Video::Play { room, visit: asked }
                } else {
                    Video::Pause
                });
            }
            changed |= now != pointer;
            pointer = now;

            for item in items {
                match item {
                    Item::Picture(picture) => {
                        // The next one may build on it, so it is decoded in any case.
                        let decoded = stage.decoder.decode(&picture.data)?;
                        if let Some(decoded) = decoded
                            && pointer.is_some()
                            && picture.visit == asked
                        {
                            stage.picture = Some((decoded, picture.size, picture.screen));
                            fresh = true;
                            counter.add(Instant::now());
                        }
                        self.send(Video::Taken);
                    }
                    Item::Pointer(image) => stage.set_pointer(&image)?,
                    Item::PointerVisible(visible) => stage.pointer_visible = visible,
                    Item::Interrupted | Item::Failed(_) => {
                        // Rather show nothing than something that no longer reacts.
                        fresh = false;
                        window.hide();
                    }
                }
                changed = true;
            }

            let is_due = drawn.is_none_or(|d| d.elapsed() >= DRAW_EVERY);
            if let Some(at) = pointer.filter(|_| fresh && changed && is_due) {
                window.show();
                stage.draw(at)?;
                drawn = Some(Instant::now());
                changed = false;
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
            Ok(Self { handle, area })
        }
    }

    fn show(&self) {
        unsafe {
            if IsWindowVisible(self.handle).as_bool() {
                return;
            }
            // Below the window that hides the pointer, which also receives dragged files.
            let cover = HWND(input::cover());
            let above = if cover.is_invalid() {
                HWND_TOPMOST
            } else {
                cover
            };
            let Screen { x, y, w, h, .. } = self.area;
            let flags = SWP_NOACTIVATE | SWP_SHOWWINDOW;
            let _ = SetWindowPos(self.handle, Some(above), x, y, w, h, flags);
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
        let _ = unsafe { DestroyWindow(self.handle) };
    }
}

/// Everything needed to draw.
pub(super) struct Stage {
    room: Size,
    pub decoder: Decoder,
    /// The latest picture, its size without padding, and the monitor it shows.
    pub picture: Option<(Decoded, Size, Screen)>,
    pointer: Option<(ID2D1Bitmap1, PointerImage)>,
    pub pointer_visible: bool,
    converter: Option<Converter>,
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

            let device = libraries::drawing_device(&gpu.device.cast()?)?;
            let drawing = device.CreateDeviceContext(D2D1_DEVICE_CONTEXT_OPTIONS_NONE)?;
            let options = D2D1_BITMAP_OPTIONS_TARGET | D2D1_BITMAP_OPTIONS_CANNOT_DRAW;
            let properties = bitmap(D2D1_ALPHA_MODE_IGNORE, options);
            let target: IDXGISurface = surface.cast()?;
            let target = drawing.CreateBitmapFromDxgiSurface(&target, Some(&properties))?;
            drawing.SetTarget(&target);
            // On a very large monitor, the pictures are smaller than the room.
            let largest = encoded_size(room, room);
            Ok(Self {
                room,
                decoder: Decoder::new(&gpu, largest).context("starting the decoder")?,
                picture: None,
                pointer: None,
                pointer_visible: true,
                converter: None,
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

    /// Draws the latest picture with the pointer at this position of the other device.
    fn draw(&mut self, at: (i32, i32)) -> Result<()> {
        self.compose(at)?;
        // Without waiting for the monitor: what is newer simply replaces it.
        Ok(unsafe { self.chain.Present(0, DXGI_PRESENT(0)) }.ok()?)
    }

    fn compose(&mut self, at: (i32, i32)) -> Result<()> {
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

        // The pointer is drawn here instead of being part of the video, so it follows the mouse
        // without the delay that the video has.
        let inside = (screen.x..screen.x + screen.w).contains(&at.0)
            && (screen.y..screen.y + screen.h).contains(&at.1);
        if let Some((bitmap, image)) = &self.pointer
            && self.pointer_visible
            && inside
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
            unsafe {
                self.drawing.BeginDraw();
                let rect = Some(&raw const rect);
                self.drawing
                    .DrawBitmap(bitmap, rect, 1.0, smooth, None, None);
                self.drawing.EndDraw(None, None)?;
            }
        }
        Ok(())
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
