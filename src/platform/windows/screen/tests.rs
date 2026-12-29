//! Real pictures on the real graphics card. Computers without one skip these tests.

use super::{
    super::wide,
    Source, Viewer,
    codec::{Decoded, Decoder, Encoder, PatientDecoder, Stuck},
    gpu::{Converter, Direction, Gpu},
    libraries::Media,
    menu::Painter,
    viewer::draw_on,
};
use crate::{
    geometry::Screen,
    menu::{Look, Menu, Part, Visitor},
    platform::input::desktop,
    proto::Video,
    screen::{Assembler, Item, Picture, PointerImage, Size, encoded_size},
};
use std::{
    collections::VecDeque,
    process::{Command, Stdio},
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU32, Ordering::Relaxed},
        mpsc::{Receiver, RecvTimeoutError, Sender, channel},
    },
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};
use windows::Win32::Graphics::{Direct3D11::*, Dxgi::Common::*};
use windows_sys::Win32::System::Diagnostics::Debug::{SEM_NOGPFAULTERRORBOX, SetErrorMode};

pub(in super::super) const SIZE: Size = (1280, 720);

pub(super) fn gpu() -> Option<(Gpu, Media)> {
    let media = Media::start().ok()?;
    let gpu = Gpu::for_screen(desktop().screens.first()?).ok()?;
    let works = Converter::new(&gpu, SIZE, SIZE, Direction::ToVideo).is_ok();
    if !works {
        eprintln!("skipped: this graphics card does not support video");
    }
    works.then_some((gpu, media))
}

/// Runs an ignored test in a program of its own, because it may crash.
#[track_caller]
pub(super) fn passes_alone(test: &str) {
    let test = format!("platform::windows::screen::{test}");
    let mut child = Command::new(std::env::current_exe().unwrap())
        .args(["--ignored", "--exact", "--show-output", &test])
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let start = Instant::now();
    while child.try_wait().unwrap().is_none() {
        if start.elapsed() > Duration::from_secs(60) {
            let _ = child.kill();
            panic!("it does not come to an end");
        }
        thread::sleep(Duration::from_millis(10));
    }
    let ended = child.wait_with_output().unwrap();
    let (code, said) = (ended.status.code(), String::from_utf8_lossy(&ended.stdout));
    let is_fine = ended.status.success() && said.contains("1 passed");
    assert!(is_fine, "exit code {:#x}: {said}", code.unwrap_or(-1));
    println!("{said}"); // It may have been skipped.
}

/// For a test in a program of its own. There is no `Media` there any more.
pub(super) fn gpu_alone() -> Option<Gpu> {
    // A crash is only for the other program, and not for the reports of Windows.
    unsafe { SetErrorMode(SEM_NOGPFAULTERRORBOX) };
    Some(gpu()?.0)
}

/// Gray lines like those of text, colored areas, and a box that moves.
pub(in super::super) fn pattern(step: usize) -> Vec<u8> {
    let (w, h) = (SIZE.0 as usize, SIZE.1 as usize);
    let mut data = vec![255; w * h * 4];
    for y in 0..h {
        for x in 0..w {
            let color = if (300..400).contains(&y) && (x / 100) == 3 + step {
                [200, 60, 20]
            } else if y < 200 {
                [(x * 255 / w) as u8, 128, (y * 255 / 200) as u8]
            } else if y % 16 < 10 && (x / 3 + y / 5) % 4 == 0 {
                [40; 3]
            } else {
                [240; 3]
            };
            data[(y * w + x) * 4..][..3].copy_from_slice(&color);
        }
    }
    data
}

pub(in super::super) fn read(gpu: &Gpu, texture: &ID3D11Texture2D) -> Vec<u8> {
    let size = size_of_texture(texture);
    let copy = gpu.readable(size, DXGI_FORMAT_B8G8R8A8_UNORM).unwrap();
    let row = size.0 as usize * 4;
    let mut data = vec![];
    unsafe {
        gpu.context.CopyResource(&copy, texture);
        let mut mapped = Default::default();
        let read = D3D11_MAP_READ;
        gpu.context
            .Map(&copy, 0, read, 0, Some(&mut mapped))
            .unwrap();
        for y in 0..size.1 as usize {
            let from = mapped.pData.cast::<u8>().add(y * mapped.RowPitch as usize);
            data.extend_from_slice(std::slice::from_raw_parts(from, row));
        }
        gpu.context.Unmap(&copy, 0);
    }
    data
}

pub(in super::super) fn size_of_texture(texture: &ID3D11Texture2D) -> Size {
    let mut desc = D3D11_TEXTURE2D_DESC::default();
    unsafe { texture.GetDesc(&mut desc) };
    (desc.Width, desc.Height)
}

/// Average difference between two pictures, per color of each pixel.
fn difference(a: &[u8], b: &[u8]) -> f64 {
    let colors = a.iter().zip(b).enumerate().filter(|(i, _)| i % 4 != 3);
    let sum: u64 = colors.map(|(_, (a, b))| a.abs_diff(*b) as u64).sum();
    sum as f64 / (a.len() / 4 * 3) as f64
}

/// What a viewer of this size shows.
pub(super) fn shown(gpu: &Gpu, decoded: &Decoded) -> Vec<u8> {
    let screen = gpu.texture(SIZE, DXGI_FORMAT_B8G8R8A8_UNORM).unwrap();
    let from = size_of_texture(&decoded.texture);
    let to_screen = Converter::new(gpu, from, SIZE, Direction::ToScreen).unwrap();
    let (slice, whole) = (decoded.slice, (0, 0, SIZE.0, SIZE.1));
    to_screen
        .convert(&decoded.texture, slice, SIZE, &screen, whole)
        .unwrap();
    read(gpu, &screen)
}

/// Sends moving pictures and checks that what comes out is what went in, right away.
fn round_trip(gpu: &Gpu, mut encoder: Encoder) {
    let to_video = Converter::new(gpu, SIZE, SIZE, Direction::ToVideo).unwrap();
    let mut decoder = Decoder::new(&gpu.device, SIZE).unwrap();
    let screen = gpu.texture(SIZE, DXGI_FORMAT_B8G8R8A8_UNORM).unwrap();
    let whole = (0, 0, SIZE.0, SIZE.1);
    let mut times = vec![];
    let mut last = 0.0;
    for step in 0..6 {
        let pattern = pattern(step);
        unsafe {
            let data = pattern.as_ptr().cast();
            gpu.context
                .UpdateSubresource(&screen, 0, None, data, SIZE.0 * 4, 0);
        }
        let mut decoded = None;
        // Repeated the way `source` does it.
        for repeat in 0..8 {
            let video = gpu.texture(SIZE, DXGI_FORMAT_NV12).unwrap();
            to_video.convert(&screen, 0, SIZE, &video, whole).unwrap();
            let start = Instant::now();
            let complete = repeat == 0 && step < 2;
            for data in encoder.encode(gpu, &video, complete).unwrap() {
                assert_eq!(
                    super::codec::is_complete(&data),
                    complete,
                    "only when asked"
                );
                decoded = decoder.decode(&data).unwrap().or(decoded);
            }
            times.push(start.elapsed());
        }
        let decoded = decoded.expect("a picture comes out for every one that goes in");
        last = difference(&pattern, &shown(gpu, &decoded));
        assert!(last < 6.0, "picture {step} differs by {last}");
    }
    times.sort();
    let (middle, worst) = (times[times.len() / 2], times[times.len() - 1]);
    println!("differs by {last:.2}, {middle:.1?} to encode and decode, at most {worst:.1?}");
    assert!(middle < Duration::from_millis(100));
}

#[test]
fn pictures_look_the_same_at_the_other_end() {
    let Some((gpu, _media)) = gpu() else { return };
    for rate in [60, 144] {
        round_trip(&gpu, Encoder::new(&gpu, SIZE, rate).unwrap());
    }
}

/// The decoder of Windows never comes back from the last one of these, if nobody holds on to the
/// pictures before it.
const TRAP: [&str; 6] = [
    "00000001674d0036da0280be400000000168ce38800000000165889393939393",
    "12",
    "000000010910000000016764001fac2b405017d80880000003008000003c06d04423500000000168ce3830000000016588\
     802023cb",
    "0000",
    "00",
    "00000001093000000001619a078191",
];

fn trap() -> impl Iterator<Item = Vec<u8>> {
    TRAP.iter().map(|hex| bytes(hex))
}

fn bytes(hex: &str) -> Vec<u8> {
    let byte = |i| u8::from_str_radix(&hex[i..i + 2], 16).unwrap();
    (0..hex.len()).step_by(2).map(byte).collect()
}

#[test]
fn nobody_waits_forever_for_a_decoder() {
    let Some((gpu, _media)) = gpu() else { return };
    let start = Instant::now();
    let mut decoder = PatientDecoder::new(&gpu, SIZE).unwrap();
    // Windows may be able to cope with it one day.
    let is_stuck = trap().any(|data| decoder.decode(data).is_err_and(|e| e.is::<Stuck>()));
    println!("stuck: {is_stuck}, after {:.1?}", start.elapsed());
    assert!(start.elapsed() < Duration::from_secs(8));
    if is_stuck {
        std::mem::forget(gpu); // The decoder may never let go of it.
    }
}

/// With the last `Media` of a program, the system would unload the decoder. If that is still in use
/// then, the program crashes. So this needs a program of its own, where no other test has a `Media`.
///
/// `Decoder` has a `Media` of its own, and there is `keep_libraries`. Each of them is enough, so this
/// only fails if both are gone.
#[test]
fn a_decoder_is_not_unloaded_while_it_is_in_use() {
    passes_alone("tests::many_screens_are_no_longer_shown");
}

#[test]
#[ignore = "only runs in a process that the test above has started"]
fn many_screens_are_no_longer_shown() {
    let Some(gpu) = gpu_alone() else { return };
    for _ in 0..50 {
        // What the viewer has, and lets go of in this order.
        let media = Media::start().unwrap();
        let decoder = PatientDecoder::new(&gpu, SIZE).unwrap();
        drop(decoder);
        drop(media);
    }
}

#[test]
fn a_huge_video_is_refused() {
    let Some((gpu, _media)) = gpu() else { return };
    let mut decoder = Decoder::new(&gpu.device, SIZE).unwrap();
    // 8192 by 4320 pixels, and each picture can be made from any of the last 16.
    let start = "00000001674d003ed84400800021d90000000168ce3880000000016588849393";
    let error = decoder.decode(&bytes(start)).err().unwrap().to_string();
    assert!(error.contains("larger"), "{error}");
}

#[test]
fn encoding_works_without_help_from_the_graphics_card() {
    let Some((gpu, _media)) = gpu() else { return };
    round_trip(&gpu, Encoder::on_processor(&gpu, SIZE, 60).unwrap());
}

#[test]
fn an_encoder_that_was_late_catches_up() {
    let Some((gpu, _media)) = gpu() else { return };
    let mut encoder = Encoder::new(&gpu, SIZE, 60).unwrap();
    let video = gpu.texture(SIZE, DXGI_FORMAT_NV12).unwrap();
    let mut encode = |patience: u64, complete| {
        encoder.patience = Duration::from_millis(patience);
        encoder.encode(&gpu, &video, complete).unwrap()
    };
    // Does not wait for the results, as if the graphics card were busy.
    let (mut sent, mut got) = (0, 0);
    for i in 0..10 {
        got += encode(0, i == 0).len();
        sent += 1;
    }
    println!("{got} of {sent} pictures were ready");
    got += encode(500, false).len();
    assert_eq!(got, sent + 1, "nothing is lost, and nothing is held back");
    assert_eq!(encode(500, false).len(), 1);

    // Those that are late when somebody comes back are from the last time.
    for _ in 0..3 {
        encode(0, false);
    }
    let ready = encode(500, true);
    assert_eq!(ready.len(), 1);
    assert!(super::codec::is_complete(&ready[0]));
}

#[test]
fn the_menu_is_drawn_over_the_picture() {
    let Some((gpu, _media)) = gpu() else { return };
    let (pattern, stride) = (pattern(0), SIZE.0 as usize * 4);
    for (scale, name) in [(1.0, "Laptop"), (2.0, "A computer with a very long name")] {
        let monitor = Screen {
            x: 0,
            y: 0,
            w: SIZE.0 as i32,
            h: SIZE.1 as i32,
            scale,
        };
        for (is_pinned, is_open) in [(false, true), (true, true), (true, false)] {
            let (mut menu, start) = (Menu::new(monitor), Instant::now());
            menu.set_useful(true);
            menu.set_screen(Some(monitor));
            let visitor = Visitor {
                at: (640, if is_open { 1 } else { 500 }),
                is_pressing: false,
            };
            menu.follow(Some(visitor), is_pinned, start);
            menu.look(start);
            let later = Duration::from_secs(if is_open { 1 } else { 5 });
            menu.look(start + later); // It starts to close.
            let look = menu.look(start + later + Duration::from_secs(1)).0;
            let look = look.unwrap();

            let picture = gpu.texture(SIZE, DXGI_FORMAT_B8G8R8A8_UNORM).unwrap();
            let (data, row) = (pattern.as_ptr().cast(), stride as u32);
            unsafe {
                gpu.context
                    .UpdateSubresource(&picture, 0, None, data, row, 0)
            };
            let drawing = draw_on(&gpu, &picture).unwrap();
            let painter = Painter::new(&drawing, scale).unwrap();
            unsafe { drawing.BeginDraw() };
            painter.draw(&drawing, &look, name);
            unsafe { drawing.EndDraw(None, None).unwrap() };

            let drawn = read(&gpu, &picture);
            if let Some(dir) = std::env::var_os("UNBORDER_TEST_PICTURES") {
                let mut file = format!("P6 {} {} 255\n", SIZE.0, SIZE.1).into_bytes();
                file.extend(drawn.chunks(4).flat_map(|p| [p[2], p[1], p[0]]));
                let name = format!("menu-{scale}-{is_pinned}-{is_open}.ppm");
                std::fs::write(std::path::Path::new(&dir).join(name), file).unwrap();
            }
            let bar = match look {
                Look::Tab(area) => area,
                Look::Bar(bar) => bar.area,
            };
            for (i, (new, old)) in drawn.chunks(4).zip(pattern.chunks(4)).enumerate() {
                let (x, y) = ((i % SIZE.0 as usize) as f32, (i / SIZE.0 as usize) as f32);
                let is_outside = x < bar.left || x >= bar.right || y >= bar.bottom;
                assert!(!is_outside || new[..3] == old[..3], "nothing at {x}, {y}");
            }
            let light = |left: f32, right: f32| {
                let row = |y: usize| &drawn[y * stride..][left as usize * 4..right as usize * 4];
                let rows = (bar.top as usize + 8)..(bar.bottom as usize - 8);
                let is_light = |p: &&[u8]| p[..3].iter().all(|c| *c > 200);
                rows.flat_map(|y| row(y).chunks(4)).filter(is_light).count()
            };
            let Look::Bar(look) = look else {
                assert!(!is_open);
                continue;
            };
            assert!(is_open);
            let button = look.button;
            assert!(light(bar.left, button.left) > 50, "the name can be read");
            assert!(light(button.left, button.right) > 50, "and the button");
            assert_eq!(light(button.left - 7.0 * scale, button.left), 0);
        }
    }
}

#[test]
fn very_large_monitors_can_show_screens() {
    let Some((gpu, _media)) = gpu() else { return };
    for room in [(5120, 1440), (5120, 2880), (7680, 4320), (2160, 3840)] {
        let largest = encoded_size(room, room);
        assert!(Decoder::new(&gpu.device, largest).is_ok(), "{room:?}");
    }
}

#[test]
fn monitors_have_names_and_lasting_ids() {
    let monitors = super::monitors();
    assert_eq!(monitors.len(), desktop().screens.len());
    for monitor in &monitors {
        println!("{monitor:?}");
        assert!(!monitor.id.is_empty() && !monitor.name.is_empty());
        assert!(monitor.area.is_valid());
    }
    let again: Vec<_> = super::monitors().into_iter().map(|m| m.id).collect();
    assert!(monitors.iter().map(|m| &m.id).eq(&again));
}

// ---------------------------------------------------------------------------------------
// These use the desktop of whoever runs them, so they only run when asked for:
//   cargo test --lib screen -- --ignored --nocapture --test-threads 1

/// A plain white window in the top right corner of the main screen, while this exists.
struct White(windows_sys::Win32::Foundation::HWND);

impl White {
    const AT: (i32, i32) = (320, 180);

    fn show(area: Screen) -> Self {
        use windows_sys::Win32::UI::WindowsAndMessaging::*;
        const SS_WHITERECT: u32 = 6;
        let class = wide("Static");
        let window = unsafe {
            CreateWindowExW(
                WS_EX_TOPMOST | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE,
                class.as_ptr(),
                class.as_ptr(),
                WS_POPUP | SS_WHITERECT,
                area.x,
                area.y,
                area.w,
                area.h,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                std::ptr::null(),
            )
        };
        unsafe {
            ShowWindow(window, SW_SHOWNOACTIVATE);
            windows_sys::Win32::Graphics::Gdi::UpdateWindow(window);
        }
        std::thread::sleep(Duration::from_millis(100));
        Self(window)
    }
}

impl Drop for White {
    fn drop(&mut self) {
        unsafe { windows_sys::Win32::UI::WindowsAndMessaging::DestroyWindow(self.0) };
    }
}

/// Text that scrolls through the same corner, a bit further every time the screen is drawn.
struct Moving {
    stop: Arc<AtomicBool>,
    drawn: Arc<AtomicU32>,
    thread: Option<JoinHandle<()>>,
}

impl Moving {
    fn start() -> Self {
        use windows_sys::Win32::Graphics::{Dwm::DwmFlush, Gdi::*};
        // It does not handle any messages, and Windows would stop it from moving after a while.
        unsafe { windows_sys::Win32::UI::WindowsAndMessaging::DisableProcessWindowsGhosting() };
        let (stop, drawn) = (Arc::new(AtomicBool::new(false)), Arc::default());
        let (stopped, count) = (stop.clone(), Arc::<AtomicU32>::clone(&drawn));
        let draw = move || {
            let area = corner();
            let window = White::show(area);
            let pattern = pattern(0);
            let (w, h) = (area.w as u32, area.h as u32);
            let mut step = 0;
            unsafe {
                let mut info: BITMAPINFO = std::mem::zeroed();
                info.bmiHeader = BITMAPINFOHEADER {
                    biSize: size_of::<BITMAPINFOHEADER>() as u32,
                    biWidth: SIZE.0 as i32,
                    biHeight: -area.h, // From top to bottom.
                    biPlanes: 1,
                    biBitCount: 32,
                    ..std::mem::zeroed()
                };
                let dc = GetDC(window.0);
                while !stopped.load(Relaxed) {
                    let from = &pattern[step * SIZE.0 as usize * 4..];
                    let bits = from.as_ptr().cast();
                    SetDIBitsToDevice(dc, 0, 0, w, h, 0, 0, 0, h, bits, &info, DIB_RGB_COLORS);
                    DwmFlush();
                    step = (step + 5) % (SIZE.1 - h) as usize;
                    count.fetch_add(1, Relaxed);
                }
                ReleaseDC(window.0, dc);
            }
        };
        let thread = Some(thread::spawn(draw));
        thread::sleep(Duration::from_millis(500));
        Self {
            stop,
            drawn,
            thread,
        }
    }
}

impl Drop for Moving {
    fn drop(&mut self) {
        self.stop.store(true, Relaxed);
        let _ = self.thread.take().map(JoinHandle::join);
    }
}

/// Whether the window of a viewer is visible, if there is one.
fn find() -> Option<bool> {
    use windows_sys::Win32::UI::WindowsAndMessaging::*;
    let (class, none) = (wide("UnborderScreen"), std::ptr::null_mut());
    let mut window = none;
    loop {
        unsafe {
            window = FindWindowExW(none, window, class.as_ptr(), std::ptr::null());
            let mut process = 0;
            GetWindowThreadProcessId(window, &mut process);
            // Unborder itself may be running, and have such a window, too.
            if window.is_null() || process == std::process::id() {
                return (!window.is_null()).then(|| IsWindowVisible(window) != 0);
            }
        }
    }
}

/// The color of the main screen at this position, as the system reports it.
fn pixel(x: i32, y: i32) -> [u8; 3] {
    use windows_sys::Win32::Graphics::Gdi::{GetDC, GetPixel, ReleaseDC};
    unsafe {
        let dc = GetDC(std::ptr::null_mut());
        let color = GetPixel(dc, x, y);
        ReleaseDC(std::ptr::null_mut(), dc);
        [color as u8, (color >> 8) as u8, (color >> 16) as u8]
    }
}

/// Somewhere small, out of the way.
fn corner() -> Screen {
    let screen = desktop().screens[0];
    Screen {
        x: screen.x + screen.w - 640,
        y: screen.y,
        w: 640,
        h: 360,
        scale: 1.0,
    }
}

#[test]
#[ignore = "captures the screen"]
fn captured_colors_are_right() {
    crate::platform::init();
    let area = corner();
    let _white = White::show(area);
    let at = (area.x + White::AT.0, area.y + White::AT.1);
    println!("the system reports {:?}", pixel(at.0, at.1));

    let (gpu, _media) = gpu().unwrap();
    let output = gpu.output.clone().unwrap();
    unsafe {
        use windows::{Win32::Graphics::Dxgi::IDXGIOutput6, core::Interface};
        let desc = output.cast::<IDXGIOutput6>().unwrap().GetDesc1().unwrap();
        println!(
            "color space {:?}, {} bits, up to {} nits",
            desc.ColorSpace, desc.BitsPerColor, desc.MaxLuminance
        );
    }
    let color = seen_by_others(&gpu, at);
    println!("captured, sent and decoded as {color:?}");
    assert!(is_white(color), "white stays white: {color:?}");
}

fn is_white(color: [u8; 3]) -> bool {
    color.iter().all(|c| *c > 245)
}

/// The color that is shown on another device for this position on the main screen.
fn seen_by_others(gpu: &Gpu, at: (i32, i32)) -> [u8; 3] {
    let screen = desktop().screens[0];
    let room = (screen.w as u32, screen.h as u32);
    let mut watcher = Watcher::start();
    let mut decoder = Decoder::new(&gpu.device, room).unwrap();
    watcher.source.handle(&Video::Play { room, visit: 1 });
    let mut decoded = None;
    while let Some(picture) = watcher.picture(Duration::from_secs(3)) {
        decoded = decoder.decode(&picture.data).unwrap().or(decoded);
        if decoded.is_some() {
            break;
        }
    }
    let decoded = decoded.expect("a picture");
    let mut desc = D3D11_TEXTURE2D_DESC::default();
    unsafe { decoded.texture.GetDesc(&mut desc) };
    let shown = gpu.texture(room, DXGI_FORMAT_B8G8R8A8_UNORM).unwrap();
    let back = Converter::new(gpu, (desc.Width, desc.Height), room, Direction::ToScreen).unwrap();
    back.convert(
        &decoded.texture,
        decoded.slice,
        room,
        &shown,
        (0, 0, room.0, room.1),
    )
    .unwrap();
    let copy = gpu.readable(room, DXGI_FORMAT_B8G8R8A8_UNORM).unwrap();
    unsafe {
        gpu.context.CopyResource(&copy, &shown);
        let mut mapped = Default::default();
        gpu.context
            .Map(&copy, 0, D3D11_MAP_READ, 0, Some(&mut mapped))
            .unwrap();
        let (x, y) = ((at.0 - screen.x) as usize, (at.1 - screen.y) as usize);
        let from = mapped
            .pData
            .cast::<u8>()
            .add(y * mapped.RowPitch as usize + x * 4);
        let color = [*from, *from.add(1), *from.add(2)];
        gpu.context.Unmap(&copy, 0);
        color
    }
}

/// Shows black in the corner, as if that was the screen of another device.
fn viewer_in_corner(gpu: &Gpu) -> Viewer {
    let (link, requests) = channel();
    let viewer = Viewer::open(corner(), link, |e, _| panic!("{e}"), || ()).unwrap();
    viewer.follow(None, true);
    let start = Instant::now();
    let visit = loop {
        // It does not ask for anything while nobody is here. An earlier test may have asked for
        // this screen, which does not count as somebody.
        super::super::input::nudge();
        match requests.recv_timeout(Duration::from_millis(500)) {
            Ok(Video::Play { visit, .. }) => break visit,
            _ => assert!(start.elapsed() < Duration::from_secs(5), "it does not ask"),
        }
    };
    let mut encoder = Encoder::new(gpu, SIZE, 60).unwrap();
    let source = gpu.texture(SIZE, DXGI_FORMAT_B8G8R8A8_UNORM).unwrap();
    let video = gpu.texture(SIZE, DXGI_FORMAT_NV12).unwrap();
    let to_video = Converter::new(gpu, SIZE, SIZE, Direction::ToVideo).unwrap();
    let (black, whole) = (vec![0u8; 1280 * 720 * 4], (0, 0, SIZE.0, SIZE.1));
    let data = black.as_ptr().cast();
    let (target, pitch) = (&source, SIZE.0 * 4);
    unsafe {
        gpu.context
            .UpdateSubresource(target, 0, None, data, pitch, 0)
    };
    to_video.convert(&source, 0, SIZE, &video, whole).unwrap();
    for i in 0..8 {
        for data in encoder.encode(gpu, &video, i == 0).unwrap() {
            let (size, screen) = (SIZE, corner());
            let picture = Picture {
                data,
                size,
                screen,
                visit,
            };
            viewer.receive(Item::Picture(picture)).unwrap();
        }
    }
    thread::sleep(Duration::from_millis(300));
    assert!(viewer.is_visible());
    viewer
}

#[test]
#[ignore = "captures the screen and shows a small window for a moment"]
fn others_do_not_see_the_screens_that_are_shown_here() {
    crate::platform::init();
    let (gpu, _media) = gpu().unwrap();
    let area = corner();
    let _white = White::show(area);
    let at = (area.x + White::AT.0, area.y + White::AT.1);
    let viewer = viewer_in_corner(&gpu);
    assert_eq!(pixel(at.0, at.1), [0, 0, 0], "it is shown here");
    // Not even in the very first picture, which shows what was there before anybody watched.
    let colors: Vec<_> = (0..12).map(|_| seen_by_others(&gpu, at)).collect();
    println!("others see {colors:?}");
    let is_hidden = colors.iter().all(|color| is_white(*color));
    assert!(is_hidden, "others see what is behind it");
    thread::sleep(Duration::from_millis(100));
    let color = pixel(at.0, at.1);
    assert_eq!(color, [0, 0, 0], "the user can take pictures of it");
    drop(viewer);
}

#[test]
#[ignore = "captures the screen"]
fn several_devices_can_see_the_screen_at_the_same_time() {
    crate::platform::init();
    let screen = desktop().screens[0];
    let room = (screen.w as u32, screen.h as u32);
    let moving = Moving::start();
    // Each of them comes, watches for a while, and leaves. All rates are from the time in which
    // all of them were there.
    let watch = |from: u64, until: u64, room: Size, start: Instant| {
        move || {
            let mut watcher = Watcher::start();
            watcher.source.handle(&Video::Prepare(room));
            watcher.picture(Duration::from_secs(5)).expect("to warm up");
            thread::sleep(Duration::from_millis(from).saturating_sub(start.elapsed()));
            let came = Instant::now();
            watcher.source.handle(&Video::Play { room, visit: 1 });
            let first = watcher.picture(Duration::from_secs(2)).expect("a picture");
            assert!(super::codec::is_complete(&first.data));
            let (first, mut count) = (came.elapsed(), 0);
            while start.elapsed() < Duration::from_millis(until) {
                watcher.picture(Duration::from_secs(1)).expect("a picture");
                let now = start.elapsed().as_millis();
                count += (3500..5500).contains(&now) as u32;
            }
            (first, count as f64 / 2.0)
        }
    };
    let start = Instant::now();
    let watchers = [
        thread::spawn(watch(2000, 5600, room, start)),
        thread::spawn(watch(2500, 8000, (1280, 720), start)),
        thread::spawn(watch(3000, 7000, room, start)),
    ];
    thread::sleep(Duration::from_millis(3500).saturating_sub(start.elapsed()));
    let before = moving.drawn.load(Relaxed);
    thread::sleep(Duration::from_secs(2));
    let drawn = (moving.drawn.load(Relaxed) - before) as f64 / 2.0;
    for watcher in watchers {
        let (first, sent) = watcher.join().unwrap();
        println!("first after {first:.1?}, then {sent:.1} of {drawn:.1} per second");
        assert!(sent > drawn.min(144.0) * 0.9);
    }
}

/// Receives what `Source` sends, the way a viewer on another device would.
pub(super) struct Watcher {
    pub(super) source: Source,
    incoming: Receiver<Video>,
    assembler: Assembler,
    /// How long pictures and the answers to them are on their way, together.
    delay: Duration,
    /// When the next answers arrive.
    answers: VecDeque<Instant>,
}

impl Watcher {
    fn start() -> Self {
        Self::of(|link| Source::start(link, || Ok(desktop().screens[0])))
    }

    pub(super) fn of(start: impl FnOnce(Sender<Video>) -> Source) -> Self {
        let (link, incoming) = channel();
        Self {
            source: start(link),
            incoming,
            assembler: Assembler::default(),
            delay: Duration::ZERO,
            answers: VecDeque::new(),
        }
    }

    pub(super) fn next(&mut self, wait: Duration) -> Option<Item> {
        let end = Instant::now() + wait;
        loop {
            let now = Instant::now();
            while self.answers.front().is_some_and(|at| *at <= now) {
                self.answers.pop_front();
                self.source.handle(&Video::Taken);
            }
            let until = self.answers.front().map_or(end, |at| end.min(*at));
            let left = until.saturating_duration_since(now);
            let message = match self.incoming.recv_timeout(left) {
                Ok(message) => message,
                Err(RecvTimeoutError::Timeout) if Instant::now() < end => continue,
                Err(_) => return None,
            };
            if let Some(item) = self.assembler.add(message).unwrap() {
                if matches!(item, Item::Picture(_)) && self.delay.is_zero() {
                    self.source.handle(&Video::Taken);
                } else if matches!(item, Item::Picture(_)) {
                    self.answers.push_back(Instant::now() + self.delay);
                }
                return Some(item);
            }
        }
    }

    fn picture(&mut self, wait: Duration) -> Option<Picture> {
        let end = Instant::now() + wait;
        loop {
            match self.next(end.saturating_duration_since(Instant::now()))? {
                Item::Picture(picture) => return Some(picture),
                Item::Failed(reason) => panic!("{reason}"),
                Item::Pointer(image) => println!("  pointer of {:?}", image.size),
                other => println!("  {other:?}"),
            }
        }
    }
}

#[test]
#[ignore = "captures the screen"]
fn this_screen_is_captured_right_away() {
    crate::platform::init();
    let (gpu, _media) = gpu().unwrap();
    let screen = desktop().screens[0];
    let room = (screen.w as u32, screen.h as u32);
    let mut watcher = Watcher::start();
    let mut decoder = Decoder::new(&gpu.device, room).unwrap();
    let start = Instant::now();
    watcher.source.handle(&Video::Prepare(room));
    let blank = watcher.picture(Duration::from_secs(5)).expect("to warm up");
    decoder.decode(&blank.data).unwrap();
    println!("ready after {:.0?}", start.elapsed());
    assert_eq!(blank.visit, 0);
    let quiet = watcher.picture(Duration::from_millis(500));
    assert!(quiet.is_none(), "nothing else without asking");
    // It gets ready again if anything about the monitors changes.
    watcher.source.screens_changed();
    let again = watcher.picture(Duration::from_secs(5)).expect("to warm up");
    assert_eq!(again.visit, 0);
    decoder.decode(&again.data).unwrap();

    let mut first = vec![];
    for round in 0..12 {
        let start = Instant::now();
        let visit = round + 1;
        watcher.source.handle(&Video::Play { room, visit });
        let picture = watcher.picture(Duration::from_secs(2)).expect("a picture");
        let decoded = decoder.decode(&picture.data).unwrap();
        first.push(start.elapsed());
        assert_eq!((picture.screen, picture.visit), (screen, visit));
        assert!(
            super::codec::is_complete(&picture.data),
            "needs no earlier one"
        );
        assert!(decoded.is_some(), "shown right away");
        let (mut count, mut bytes) = (0, 0);
        while start.elapsed() < Duration::from_millis(400) {
            if let Some(next) = watcher.picture(Duration::from_millis(50)) {
                decoder.decode(&next.data).unwrap();
                (count, bytes) = (count + 1, bytes + next.data.len());
            }
        }
        let size = picture.data.len() / 1024;
        println!(
            "{round}: first {size} KB, then {count} with {} KB",
            bytes / 1024
        );
        watcher.source.handle(&Video::Pause);
        while watcher.picture(Duration::from_millis(150)).is_some() {}
    }
    // Also while somebody is watching, and if they leave and come back at once.
    let mut visit = 100;
    watcher.source.handle(&Video::Play { room, visit });
    for i in 0..4 {
        if i % 2 == 0 {
            watcher.source.screens_changed();
        } else {
            visit += 1;
            watcher.source.handle(&Video::Pause);
            watcher.source.handle(&Video::Play { room, visit });
        }
        let start = Instant::now();
        loop {
            let picture = watcher.picture(Duration::from_secs(5)).expect("a picture");
            decoder.decode(&picture.data).unwrap();
            if picture.visit == visit && super::codec::is_complete(&picture.data) {
                break;
            }
        }
        println!("went on after {:.0?}", start.elapsed());
    }
    watcher.source.handle(&Video::Pause);

    first.sort();
    println!("first picture decoded after {first:.0?}");
    assert!(first[first.len() / 2] < Duration::from_millis(100));
}

#[test]
#[ignore = "captures the screen"]
fn a_moving_screen_is_sent_as_often_as_it_changes() {
    crate::platform::init();
    let screen = desktop().screens[0];
    let room = (screen.w as u32, screen.h as u32);
    let moving = Moving::start();
    let mut results = vec![];
    for delay in [0, 30] {
        let mut watcher = Watcher::start();
        watcher.delay = Duration::from_millis(delay);
        watcher.source.handle(&Video::Prepare(room));
        watcher.picture(Duration::from_secs(5)).expect("to warm up");
        watcher.source.handle(&Video::Play { room, visit: 1 });
        watcher.picture(Duration::from_secs(2)).expect("a picture");

        let (start, before) = (Instant::now(), moving.drawn.load(Relaxed));
        let (mut count, mut bytes, mut last, mut gaps) = (0, 0, start, vec![]);
        while start.elapsed() < Duration::from_secs(3) {
            let picture = watcher.picture(Duration::from_secs(1)).expect("a picture");
            (count, bytes) = (count + 1, bytes + picture.data.len());
            gaps.push(last.elapsed());
            last = Instant::now();
        }
        let seconds = start.elapsed().as_secs_f64();
        let changed = (moving.drawn.load(Relaxed) - before) as f64 / seconds;
        let sent = count as f64 / seconds;
        gaps.sort();
        println!(
            "{delay} ms away: {sent:.1} of {changed:.1} per second, {:.1?} apart and rarely \
             {:.1?}, {:.0} Mbit/s",
            gaps[gaps.len() / 2],
            gaps[gaps.len() * 99 / 100],
            bytes as f64 * 8e-6 / seconds
        );
        results.push((sent, changed.min(144.0)));
    }
    for (sent, wanted) in results {
        assert!(sent > wanted * 0.95, "{sent:.1} instead of {wanted:.1}");
    }
}

#[test]
#[ignore = "shows a small window for a moment"]
fn a_viewer_shows_pictures_without_getting_in_the_way() {
    use windows_sys::Win32::{Graphics::Gdi::*, UI::WindowsAndMessaging::*};
    crate::platform::init();
    let (gpu, _media) = gpu().unwrap();
    let screen = desktop().screens[0];
    // The size of the test picture, in half.
    let area = Screen {
        x: screen.x + screen.w - 640,
        y: screen.y,
        w: 640,
        h: 360,
        scale: 1.0,
    };
    let at = |x, y| {
        Some(Visitor {
            at: (x, y),
            is_pressing: false,
        })
    };
    let active = || unsafe { GetForegroundWindow() };
    let before = active();
    super::super::input::nudge(); // It does not ask for anything while nobody is here.

    let (link, requests) = channel();
    let (appeared, changes) = channel();
    let changed = move || appeared.send(()).unwrap_or_default();
    let viewer = Viewer::open(area, link, |e, _| panic!("{e}"), changed).unwrap();
    let wait = Duration::from_secs(3);
    assert_eq!(requests.recv_timeout(wait), Ok(Video::Prepare((640, 360))));
    assert_eq!(find(), Some(false), "ready, but not visible");

    let mut encoder = Encoder::new(&gpu, SIZE, 60).unwrap();
    let to_video = Converter::new(&gpu, SIZE, SIZE, Direction::ToVideo).unwrap();
    let pattern = pattern(0);
    let source = gpu.texture(SIZE, DXGI_FORMAT_B8G8R8A8_UNORM).unwrap();
    let video = gpu.texture(SIZE, DXGI_FORMAT_NV12).unwrap();
    let (data, whole) = (pattern.as_ptr().cast(), (0, 0, SIZE.0, SIZE.1));
    unsafe {
        gpu.context
            .UpdateSubresource(&source, 0, None, data, SIZE.0 * 4, 0)
    };
    to_video.convert(&source, 0, SIZE, &video, whole).unwrap();

    // The other device's screen is somewhere else on its desktop.
    let theirs = Screen {
        x: 100,
        y: 200,
        w: 1280,
        h: 720,
        scale: 1.0,
    };
    let mut send = |visit, complete| {
        for data in encoder.encode(&gpu, &video, complete).unwrap() {
            let picture = Picture {
                data,
                size: SIZE,
                screen: theirs,
                visit,
            };
            viewer.receive(Item::Picture(picture)).unwrap();
            assert_eq!(requests.recv_timeout(wait), Ok(Video::Taken));
        }
    };
    let red = PointerImage {
        data: [0, 0, 255, 255].repeat(32 * 32),
        size: (32, 32),
        hot: (0, 0),
    };
    viewer.receive(Item::Pointer(red)).unwrap();

    for round in 0..3 {
        viewer.follow(at(740, 700), false);
        let Ok(Video::Play { room, visit }) = requests.recv_timeout(wait) else {
            panic!("it asks for the screen");
        };
        assert_eq!(room, (640, 360));
        send(visit - 1, true);
        std::thread::sleep(Duration::from_millis(50));
        assert_eq!(find(), Some(false), "not before there is something new");
        let start = Instant::now();
        for i in 0..8 {
            send(visit, i == 0);
        }
        while find() != Some(true) {
            assert!(start.elapsed() < wait, "the window appears");
        }
        std::thread::sleep(Duration::from_millis(40));
        let pixel = |x, y| unsafe {
            let dc = GetDC(std::ptr::null_mut());
            let color = GetPixel(dc, area.x + x, area.y + y);
            ReleaseDC(std::ptr::null_mut(), dc);
            [color as u8, (color >> 8) as u8, (color >> 16) as u8]
        };
        let near = |a: [u8; 3], b: [u8; 3]| a.iter().zip(b).all(|(a, b)| a.abs_diff(b) < 24);
        // The box at 300 to 400, the light background, and the pointer in between.
        let (boxed, light, pointer) = (pixel(175, 175), pixel(20, 106), pixel(325, 255));
        println!("round {round}: box {boxed:?}, light {light:?}, pointer {pointer:?}");
        assert!(near(boxed, [20, 60, 200]), "{boxed:?}");
        assert!(near(pointer, [255, 0, 0]), "{pointer:?}");

        // The pointer moves without a new picture.
        viewer.follow(at(740 + 100, 700), false);
        std::thread::sleep(Duration::from_millis(100));
        assert!(near(pixel(375, 255), [255, 0, 0]), "it follows");
        assert!(
            !near(pixel(325, 255), [255, 0, 0]),
            "and leaves nothing behind"
        );
        assert_eq!(active(), before, "the active window stays active");

        let start = Instant::now();
        viewer.follow(None, false);
        while find() != Some(false) {
            assert!(start.elapsed() < wait, "the window disappears");
        }
        println!("  gone after {:.1?}", start.elapsed());
        assert_eq!(requests.recv_timeout(wait), Ok(Video::Pause));
        send(visit, false);
        assert_eq!(find(), Some(false), "a late picture does not bring it back");
        assert_eq!(active(), before);
        assert!(!viewer.is_visible());
        assert_eq!(changes.try_iter().count(), 2, "it appeared and disappeared");
    }

    // It asks for the screen, and stops when it is let go of before anything has arrived.
    viewer.follow(None, true);
    let play = requests.recv_timeout(wait);
    assert!(matches!(play, Ok(Video::Play { .. })));
    viewer.follow(None, false);
    assert_eq!(requests.recv_timeout(wait), Ok(Video::Pause));

    // A pinned one does not need the pointer.
    let pixel = |x, y| pixel(area.x + x, area.y + y);
    let is_red = |[r, g, b]: [u8; 3]| r > 230 && g < 24 && b < 24;
    let appears = |shown| {
        let start = Instant::now();
        while find() != Some(shown) {
            assert!(start.elapsed() < wait * 2, "visible: {shown}");
            std::thread::sleep(Duration::from_millis(1));
        }
        assert!(changes.recv_timeout(wait).is_ok(), "it is told");
        assert_eq!(viewer.is_visible(), shown);
        start.elapsed()
    };
    viewer.follow(None, true);
    let Ok(Video::Play { visit, .. }) = requests.recv_timeout(wait) else {
        panic!("it asks for the screen");
    };
    for i in 0..8 {
        send(visit, i == 0);
    }
    appears(true);
    std::thread::sleep(Duration::from_millis(40));
    assert!(!is_red(pixel(325, 255)), "the pointer is not there");
    for _ in 0..3 {
        viewer.follow(at(740, 700), true);
        std::thread::sleep(Duration::from_millis(60));
        assert!(is_red(pixel(325, 255)), "the pointer has arrived");
        viewer.follow(None, true);
        std::thread::sleep(Duration::from_millis(60));
        assert!(!is_red(pixel(325, 255)), "and left");
        assert_eq!(find(), Some(true));
    }
    assert!(requests.try_recv().is_err(), "it just goes on");

    // The menu shows up once with the pointer, and later when the pointer rests at the edge. The
    // middle of its button is 118 pixels to the right of the middle.
    let background = [pixel(320, 25), pixel(320, 1)];
    let is_open = || pixel(320, 25) != background[0];
    let has_tab = || !is_open() && pixel(320, 1) != background[1];
    viewer.set_menu(Some("Laptop"));
    viewer.follow(at(740, 700), true);
    std::thread::sleep(Duration::from_millis(400));
    assert!(is_open());
    std::thread::sleep(Duration::from_millis(2700));
    assert!(!is_open(), "it does not stay in the way");
    assert!(has_tab(), "but it can be found");
    let button = at(100 + 2 * (320 + 118), 200 + 2 * 20);
    viewer.follow(button, true);
    assert_eq!(viewer.press(), None, "there is nothing to click on yet");
    viewer.follow(at(740, 201), true);
    std::thread::sleep(Duration::from_millis(700));
    assert!(is_open());
    viewer.follow(button, true);
    assert_eq!(viewer.press(), Some(Part::Pin));
    viewer.follow(None, true);
    std::thread::sleep(Duration::from_millis(60));
    assert!(!is_open() && !has_tab(), "there is only the screen");
    assert_eq!(viewer.press(), None);
    viewer.set_menu(None);

    // Something else comes to the front, like the taskbar.
    let other = White::show(area);
    let boxed = |[r, g, b]: [u8; 3]| r < 60 && g < 100 && b > 160;
    assert!(!boxed(pixel(175, 175)), "it is covered");
    std::thread::sleep(Duration::from_millis(1300));
    assert!(boxed(pixel(175, 175)), "it is in front again");
    drop(other);

    // A short interruption does not matter, but a long one does.
    viewer.receive(Item::Interrupted).unwrap();
    std::thread::sleep(Duration::from_millis(800));
    assert_eq!(find(), Some(true));
    send(visit, true);
    std::thread::sleep(Duration::from_millis(2500));
    assert_eq!(find(), Some(true));
    viewer.receive(Item::Interrupted).unwrap();
    println!("given up after {:.1?}", appears(false));
    send(visit, true);
    appears(true);
    // Nor does one that the other device knows to be long.
    viewer.receive(Item::Interrupted).unwrap();
    viewer.receive(Item::Interrupted).unwrap();
    assert!(appears(false) < Duration::from_millis(500));
    send(visit, true);
    appears(true);

    // If it is not allowed any more, it is gone at once, and asked for again later.
    viewer.receive(Item::Refused).unwrap();
    assert!(appears(false) < Duration::from_millis(500));
    let again = requests.recv_timeout(Duration::from_secs(5));
    let room = (640, 360);
    assert_eq!(again, Ok(Video::Play { room, visit }));
    send(visit, true);
    appears(true);

    viewer.follow(None, false);
    appears(false);
    assert_eq!(requests.recv_timeout(wait), Ok(Video::Pause));
    assert_eq!(active(), before, "the active window stays active");
    drop(viewer);
    std::thread::sleep(Duration::from_millis(300));
    assert_eq!(find(), None, "nothing is left");
}

/// How much processor time this process has used.
fn processor_time() -> Duration {
    use windows_sys::Win32::System::Threading::{GetCurrentProcess, GetProcessTimes};
    let mut times = [windows_sys::Win32::Foundation::FILETIME::default(); 4];
    let [created, ended, system, user] = &mut times;
    unsafe { GetProcessTimes(GetCurrentProcess(), created, ended, system, user) };
    let ticks = |t: &windows_sys::Win32::Foundation::FILETIME| {
        (t.dwHighDateTime as u64) << 32 | t.dwLowDateTime as u64
    };
    Duration::from_nanos((ticks(&times[2]) + ticks(&times[3])) * 100)
}

#[test]
#[ignore = "shows a small window for a few seconds"]
fn a_screen_whose_video_is_a_trap_does_not_stay() {
    crate::platform::init();
    let (gpu, _media) = gpu().unwrap();
    let (area, wait) = (corner(), Duration::from_secs(3));
    let (link, requests) = channel();
    let (report, reports) = channel();
    let report = move |error, is_final| report.send((error, is_final)).unwrap();
    let viewer = Viewer::open(area, link, report, || ()).unwrap();
    viewer.follow(None, true);
    let visit = loop {
        if let Video::Play { visit, .. } = requests.recv_timeout(wait).unwrap() {
            break visit;
        }
    };
    let send = |data, visit| {
        let (size, screen) = (SIZE, corner());
        let picture = Picture {
            data,
            size,
            screen,
            visit,
        };
        viewer.receive(Item::Picture(picture)).unwrap();
    };
    let mut encoder = Encoder::new(&gpu, SIZE, 60).unwrap();
    let video = gpu.texture(SIZE, DXGI_FORMAT_NV12).unwrap();
    for i in 0..8 {
        let ready = encoder.encode(&gpu, &video, i == 0).unwrap();
        ready.into_iter().for_each(|data| send(data, visit));
    }
    thread::sleep(Duration::from_millis(300));
    assert_eq!(find(), Some(true));

    // Those of an older visit are not shown, but let go of right away.
    trap().for_each(|data| send(data, visit - 1));
    let start = Instant::now();
    let (error, is_final) = reports.recv_timeout(Duration::from_secs(20)).unwrap();
    println!("{error}, after {:.1?}, final: {is_final}", start.elapsed());
    assert_ne!(find(), Some(true), "it is gone");
    if is_final {
        thread::sleep(Duration::from_millis(500));
        assert_eq!(find(), None);
        let (start, before) = (Instant::now(), processor_time());
        thread::sleep(Duration::from_secs(2));
        let used = processor_time() - before;
        println!("used {used:.1?} of {:.1?} since then", start.elapsed());
    }
    std::mem::forget(gpu);
}
