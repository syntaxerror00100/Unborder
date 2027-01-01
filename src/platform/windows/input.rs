//! Capturing and replaying mouse and keyboard input.

use super::lock;
use crate::{
    geometry::{Desktop, Screen},
    lock::{Hands, Session},
    platform::Handler,
    proto::{Button, Input, Key},
    router::{Event, Pointer},
};
use std::{
    ptr::{null, null_mut},
    sync::{
        Arc, Mutex, OnceLock,
        atomic::{AtomicBool, AtomicI32, AtomicPtr, AtomicU32, Ordering::Relaxed},
    },
    thread,
    time::{Duration, Instant},
};
use windows_sys::Win32::{
    Foundation::{HWND, LPARAM, LRESULT, POINT, RECT, TRUE, WPARAM},
    Graphics::Gdi::{EnumDisplayMonitors, GetMonitorInfoW, HDC, HMONITOR, MONITORINFOEXW},
    System::{
        LibraryLoader::GetModuleHandleW,
        SystemInformation::GetTickCount,
        Threading::{
            GetCurrentThread, GetCurrentThreadId, SetThreadPriority, THREAD_PRIORITY_HIGHEST,
            THREAD_PRIORITY_TIME_CRITICAL,
        },
    },
    UI::{
        Accessibility::MOUSEKEYS,
        HiDpi::{GetDpiForMonitor, MDT_EFFECTIVE_DPI},
        Input::KeyboardAndMouse::*,
        WindowsAndMessaging::*,
    },
};

/// Marks input we generated, so our own hook leaves it alone.
const OURS: usize = 0x554E_4252;
const WM_REHOOK: u32 = WM_APP + 1;
const MONITORINFOF_PRIMARY: u32 = 1;

pub(super) static HANDLER: OnceLock<Arc<dyn Handler>> = OnceLock::new();
static HOOK_THREAD: AtomicU32 = AtomicU32::new(0);
static COVER: AtomicPtr<core::ffi::c_void> = AtomicPtr::new(null_mut());

// ---------------------------------------------------------------------------------------
// Screens

/// All monitors, the primary one first.
pub fn desktop() -> Desktop {
    Desktop {
        screens: monitors().into_iter().map(|(screen, _)| screen).collect(),
    }
}

/// The same, with the system's names for what they are connected to.
pub(super) fn monitors() -> Vec<(Screen, String)> {
    unsafe extern "system" fn each(m: HMONITOR, _: HDC, _: *mut RECT, out: LPARAM) -> i32 {
        unsafe {
            let out = &mut *(out as *mut Vec<(Screen, String)>);
            let mut named: MONITORINFOEXW = std::mem::zeroed();
            named.monitorInfo.cbSize = size_of::<MONITORINFOEXW>() as u32;
            if GetMonitorInfoW(m, (&raw mut named).cast()) != 0 {
                let info = named.monitorInfo;
                let (mut dpi, mut dpi_y) = (96, 96);
                GetDpiForMonitor(m, MDT_EFFECTIVE_DPI, &mut dpi, &mut dpi_y);
                let r = info.rcMonitor;
                let screen = Screen {
                    x: r.left,
                    y: r.top,
                    w: r.right - r.left,
                    h: r.bottom - r.top,
                    scale: dpi as f32 / 96.0,
                };
                let primary = info.dwFlags & MONITORINFOF_PRIMARY != 0;
                let name = super::screen::text(&named.szDevice);
                out.insert(if primary { 0 } else { out.len() }, (screen, name));
            }
        }
        TRUE
    }
    let mut found: Vec<(Screen, String)> = vec![];
    unsafe { EnumDisplayMonitors(null_mut(), null(), Some(each), &raw mut found as LPARAM) };
    found
}

// ---------------------------------------------------------------------------------------
// Capture

/// Starts watching input on its own high-priority thread.
pub fn capture(handler: Arc<dyn Handler>) {
    let _ = HANDLER.set(handler);
    thread::Builder::new()
        .name("input".into())
        .spawn(hook_loop)
        .expect("starting a thread");
}

/// Installs the hooks again. The system drops them without notice if they ever respond too
/// slowly, for example while waking from sleep.
pub fn rehook() {
    unsafe { PostThreadMessageW(HOOK_THREAD.load(Relaxed), WM_REHOOK, 0, 0) };
}

/// Time and position of the last mouse event the hook saw.
static LAST_SEEN: AtomicU32 = AtomicU32::new(0);
static LAST_POS: [AtomicI32; 2] = [AtomicI32::new(0), AtomicI32::new(0)];

fn hook_loop() {
    unsafe {
        SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_TIME_CRITICAL);
        HOOK_THREAD.store(GetCurrentThreadId(), Relaxed);
        COVER.store(create_cover(), Relaxed);

        let module = GetModuleHandleW(null());
        let install = || {
            let mouse = SetWindowsHookExW(WH_MOUSE_LL, Some(mouse_hook), module, 0);
            let keys = SetWindowsHookExW(WH_KEYBOARD_LL, Some(key_hook), module, 0);
            if mouse.is_null() || keys.is_null() {
                crate::log!("installing input hooks failed");
            }
            LAST_SEEN.store(GetTickCount(), Relaxed);
            hook_missed_movement(); // Remembers where the pointer is now.
            [mouse, keys]
        };
        let mut hooks = install();
        SetTimer(null_mut(), 0, 3000, None);

        let mut msg = std::mem::zeroed();
        while GetMessageW(&mut msg, null_mut(), 0, 0) > 0 {
            let dead = msg.message == WM_TIMER && msg.hwnd.is_null() && hook_missed_movement();
            if dead || msg.message == WM_REHOOK {
                if dead {
                    crate::log!("input hooks stopped responding, installing them again");
                }
                for hook in hooks {
                    UnhookWindowsHookEx(hook);
                }
                hooks = install();
            }
            DispatchMessageW(&msg);
        }
    }
}

/// True if the pointer has been moved by hand without the hook noticing.
fn hook_missed_movement() -> bool {
    unsafe {
        let mut p = POINT { x: 0, y: 0 };
        if GetCursorPos(&mut p) == 0 {
            return false; // Another desktop, such as the lock screen, is showing.
        }
        let mut last = LASTINPUTINFO {
            cbSize: size_of::<LASTINPUTINFO>() as u32,
            dwTime: 0,
        };
        GetLastInputInfo(&mut last);
        let moved = LAST_POS[0].swap(p.x, Relaxed) != p.x || LAST_POS[1].swap(p.y, Relaxed) != p.y;
        let quiet = last.dwTime.wrapping_sub(LAST_SEEN.load(Relaxed)) as i32;
        moved && quiet > 2000
    }
}

unsafe extern "system" fn mouse_hook(code: i32, w: WPARAM, l: LPARAM) -> LRESULT {
    unsafe {
        LAST_SEEN.store(GetTickCount(), Relaxed);
        let data = &*(l as *const MSLLHOOKSTRUCT);
        if code == HC_ACTION as i32
            && data.dwExtraInfo != OURS
            && let Some(event) = mouse_event(w as u32, data)
            && dispatch(event)
        {
            return 1;
        }
        CallNextHookEx(null_mut(), code, w, l)
    }
}

fn mouse_event(message: u32, data: &MSLLHOOKSTRUCT) -> Option<Event> {
    let high = (data.mouseData >> 16) as i16;
    let side = if high == 1 {
        Button::Back
    } else {
        Button::Forward
    };
    let button = |button, down| Some(Event::Button { button, down });
    match message {
        WM_MOUSEMOVE => {
            let mut now = POINT { x: 0, y: 0 };
            (unsafe { GetCursorPos(&mut now) } != 0).then_some(Event::Move {
                from: (now.x, now.y),
                to: (data.pt.x, data.pt.y),
            })
        }
        WM_LBUTTONDOWN => button(Button::Left, true),
        WM_LBUTTONUP => button(Button::Left, false),
        WM_RBUTTONDOWN => button(Button::Right, true),
        WM_RBUTTONUP => button(Button::Right, false),
        WM_MBUTTONDOWN => button(Button::Middle, true),
        WM_MBUTTONUP => button(Button::Middle, false),
        WM_XBUTTONDOWN => button(side, true),
        WM_XBUTTONUP => button(side, false),
        WM_MOUSEWHEEL => Some(Event::Wheel { dx: 0, dy: high }),
        WM_MOUSEHWHEEL => Some(Event::Wheel { dx: high, dy: 0 }),
        _ => None,
    }
}

unsafe extern "system" fn key_hook(code: i32, w: WPARAM, l: LPARAM) -> LRESULT {
    unsafe {
        let data = &*(l as *const KBDLLHOOKSTRUCT);
        // Scan codes above 0xFF are not real keys: some layouts add a fake Ctrl to AltGr.
        // The other device's own layout does that again if it needs to.
        if code == HC_ACTION as i32 && data.dwExtraInfo != OURS && data.scanCode <= 0xFF {
            let key = Key {
                vk: data.vkCode as u16,
                scan: data.scanCode as u16,
                extended: data.flags & LLKHF_EXTENDED != 0,
            };
            if dispatch(Event::Key {
                key,
                down: data.flags & LLKHF_UP == 0,
            }) {
                return 1;
            }
        }
        CallNextHookEx(null_mut(), code, w, l)
    }
}

fn dispatch(event: Event) -> bool {
    let Some(handler) = HANDLER.get() else {
        return false;
    };
    let outcome = handler.input(event);
    if let Some(pointer) = outcome.pointer {
        set_pointer(pointer);
    }
    outcome.swallow
}

// ---------------------------------------------------------------------------------------
// The local pointer

/// While the pointer is on another device, the local one is parked under a tiny invisible
/// window that has no cursor. Unlike changing the system cursor, this undoes itself if the
/// program ends unexpectedly.
unsafe fn create_cover() -> HWND {
    unsafe extern "system" fn proc(hwnd: HWND, msg: u32, w: WPARAM, l: LPARAM) -> LRESULT {
        unsafe {
            if msg == WM_SETCURSOR {
                SetCursor(null_mut());
                return 1;
            }
            if msg == WM_DROPFILES {
                super::drag::dropped_on_cover(w as _);
                return 0;
            }
            DefWindowProcW(hwnd, msg, w, l)
        }
    }
    unsafe {
        let class = super::wide("UnborderCover");
        let module = GetModuleHandleW(null());
        RegisterClassW(&WNDCLASSW {
            lpfnWndProc: Some(proc),
            hInstance: module,
            lpszClassName: class.as_ptr(),
            ..std::mem::zeroed()
        });
        let style = WS_EX_LAYERED | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE | WS_EX_TOPMOST;
        let style = style | WS_EX_ACCEPTFILES;
        let cover = CreateWindowExW(
            style,
            class.as_ptr(),
            class.as_ptr(),
            WS_POPUP,
            0,
            0,
            5,
            5,
            null_mut(),
            null_mut(),
            module,
            null(),
        );
        SetLayeredWindowAttributes(cover, 0, 1, LWA_ALPHA);
        // Programs with fewer rights than ours may drop files here, too.
        const WM_COPYGLOBALDATA: u32 = 0x49;
        for message in [WM_DROPFILES, WM_COPYDATA, WM_COPYGLOBALDATA] {
            ChangeWindowMessageFilterEx(cover, message, MSGFLT_ALLOW, null_mut());
        }
        cover
    }
}

/// See `create_cover`. Null until input is being captured.
pub(super) fn cover() -> HWND {
    COVER.load(Relaxed)
}

pub fn set_pointer(pointer: Pointer) {
    let cover = cover();
    let hide_at = |x, y| unsafe {
        let flags = SWP_NOACTIVATE | SWP_SHOWWINDOW;
        SetWindowPos(cover, HWND_TOPMOST, x - 2, y - 2, 5, 5, flags);
        SetCursorPos(x, y);
    };
    unsafe {
        match pointer {
            Pointer::Hide => {
                let (x, y) = desktop().center();
                hide_at(x as i32, y as i32);
            }
            Pointer::HideAt(x, y) => hide_at(x, y),
            Pointer::ShowAt(x, y) => {
                SetCursorPos(x, y);
                ShowWindowAsync(cover, SW_HIDE);
            }
            Pointer::KeepAt(x, y) => {
                SetCursorPos(x, y);
            }
        }
    }
}

/// How long nobody has touched the mouse or the keyboard.
pub(super) fn idle() -> Duration {
    let mut last = LASTINPUTINFO {
        cbSize: size_of::<LASTINPUTINFO>() as u32,
        dwTime: 0,
    };
    let since = unsafe {
        GetLastInputInfo(&mut last);
        GetTickCount().wrapping_sub(last.dwTime)
    };
    Duration::from_millis(since as u64)
}

/// A game or other full-screen program is holding the pointer inside its window.
pub fn is_pointer_confined() -> bool {
    unsafe {
        let mut clip: RECT = std::mem::zeroed();
        GetClipCursor(&mut clip) != 0
            && (clip.right - clip.left < GetSystemMetrics(SM_CXVIRTUALSCREEN)
                || clip.bottom - clip.top < GetSystemMetrics(SM_CYVIRTUALSCREEN))
    }
}

// ---------------------------------------------------------------------------------------
// Replay

pub fn raise_thread_priority() {
    unsafe { SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_HIGHEST) };
}

/// Knows whether the computer is locked. It is held while the system presses something, and the
/// system waits for our own hooks then. So they must never need it.
pub(super) static HANDS: Mutex<Hands> = Mutex::new(Hands::new());

/// Where another device has moved the pointer the last time, and when. Only for those who hold
/// `HANDS`.
static MOVED: Mutex<Option<(Instant, (i32, i32))>> = Mutex::new(None);

/// Does what another device says. While the computer is locked, only the helper can.
pub fn inject(input: Input) {
    put(&mut HANDS.lock().unwrap(), input);
}

fn put(hands: &mut Hands, input: Input) {
    let now = Instant::now();
    if let Input::Move { x, y } = input {
        *MOVED.lock().unwrap() = Some((now, (x, y)));
    }
    let here = |input| {
        press(input);
    };
    hands.put(input, lock::own_session, now, here);
}

/// The same, but always here. False if it has not arrived, for example because this thread is not
/// on the desktop that gets the input.
pub(super) fn press(input: Input) -> bool {
    send(&[record(input)])
}

/// Presses a key and lets go of it in one step, so that nothing can come in between.
pub(super) fn tap(key: Key) -> bool {
    send(&[true, false].map(|down| record(Input::Key { key, down })))
}

fn send(records: &[INPUT]) -> bool {
    let (count, size) = (records.len() as u32, size_of::<INPUT>() as i32);
    unsafe { SendInput(count, records.as_ptr(), size) == count }
}

fn record(input: Input) -> INPUT {
    match input {
        Input::Move { x, y } => unsafe {
            // Positions run from 0 to 65536 across all monitors. Rounding up makes the
            // system's own division land on exactly the pixel we asked for.
            let scale = |v: i32, start, size| {
                let size = GetSystemMetrics(size).max(1) as i64;
                ((v - GetSystemMetrics(start)) as i64 * 65536 + size - 1) / size
            };
            let flags = MOUSEEVENTF_MOVE | MOUSEEVENTF_ABSOLUTE | MOUSEEVENTF_VIRTUALDESK;
            mouse_record(
                scale(x, SM_XVIRTUALSCREEN, SM_CXVIRTUALSCREEN) as i32,
                scale(y, SM_YVIRTUALSCREEN, SM_CYVIRTUALSCREEN) as i32,
                0,
                flags,
            )
        },
        Input::Button { button, down } => {
            // The system swaps injected buttons too, so undo that for left-handed setups.
            let swapped = unsafe { GetSystemMetrics(SM_SWAPBUTTON) } != 0;
            let button = match button {
                Button::Left if swapped => Button::Right,
                Button::Right if swapped => Button::Left,
                other => other,
            };
            let (data, press, release) = match button {
                Button::Left => (0, MOUSEEVENTF_LEFTDOWN, MOUSEEVENTF_LEFTUP),
                Button::Right => (0, MOUSEEVENTF_RIGHTDOWN, MOUSEEVENTF_RIGHTUP),
                Button::Middle => (0, MOUSEEVENTF_MIDDLEDOWN, MOUSEEVENTF_MIDDLEUP),
                Button::Back => (1, MOUSEEVENTF_XDOWN, MOUSEEVENTF_XUP),
                Button::Forward => (2, MOUSEEVENTF_XDOWN, MOUSEEVENTF_XUP),
            };
            mouse_record(0, 0, data, if down { press } else { release })
        }
        Input::Wheel { dx: 0, dy } => mouse_record(0, 0, dy as i32, MOUSEEVENTF_WHEEL),
        Input::Wheel { dx, .. } => mouse_record(0, 0, dx as i32, MOUSEEVENTF_HWHEEL),
        Input::Key { key, down } => {
            let mut flags = if down { 0 } else { KEYEVENTF_KEYUP };
            if key.extended {
                flags |= KEYEVENTF_EXTENDEDKEY;
            }
            INPUT {
                r#type: INPUT_KEYBOARD,
                Anonymous: INPUT_0 {
                    ki: KEYBDINPUT {
                        wVk: key.vk,
                        wScan: key.scan,
                        dwFlags: flags,
                        time: 0,
                        dwExtraInfo: OURS,
                    },
                },
            }
        }
    }
}

fn mouse_record(dx: i32, dy: i32, data: i32, flags: u32) -> INPUT {
    INPUT {
        r#type: INPUT_MOUSE,
        Anonymous: INPUT_0 {
            mi: MOUSEINPUT {
                dx,
                dy,
                mouseData: data as u32,
                dwFlags: flags,
                time: 0,
                dwExtraInfo: OURS,
            },
        },
    }
}

/// Moves the pointer by one pixel and back, so that the system notices somebody.
pub(super) fn nudge() {
    if lock::own_session() != Session::Locked {
        send(&[1, -1].map(|by| mouse_record(by, 0, 0, MOUSEEVENTF_MOVE)));
        return;
    }
    // Only the helper gets to the field for the PIN, and it has to know the place.
    let desktop = desktop();
    // Held until the end. Otherwise this could undo what another device does meanwhile.
    let mut hands = HANDS.lock().unwrap();
    let moved = MOVED.lock().unwrap().map(|(at, to)| (at.elapsed(), to));
    let mut p = POINT { x: 0, y: 0 };
    let told = (unsafe { GetCursorPos(&mut p) } != 0).then_some((p.x, p.y));
    let place = place_of_pointer(moved, idle(), told, &desktop);
    for input in there_and_back(place, &desktop) {
        put(&mut hands, input);
    }
}

/// Where the pointer is on a locked computer. While the field for the PIN is there, the system does
/// not tell, or only where it was before. `moved` is how long ago another device has moved it, and
/// where to.
fn place_of_pointer(
    moved: Option<(Duration, (i32, i32))>,
    idle: Duration,
    told: Option<(i32, i32)>,
    desktop: &Desktop,
) -> (i32, i32) {
    match moved {
        // Nobody has touched anything since then. The helper may even be about to do it.
        Some((ago, to)) if ago <= idle + Duration::from_secs(1) => to,
        // If nobody knows, it goes where it does no harm: on the lock screen, moving does nothing,
        // and another device that uses it has moved it before.
        _ => told.or(moved.map(|(_, to)| to)).unwrap_or_else(|| {
            let (x, y) = desktop.center();
            (x as i32, y as i32)
        }),
    }
}

/// The system would not move the pointer off the screens, so it goes to a pixel that is there.
fn there_and_back((x, y): (i32, i32), desktop: &Desktop) -> [Input; 2] {
    let (x, y) = desktop.clamp((x as f64, y as f64));
    let is_there = |x| desktop.screens.iter().any(|s| s.contains((x, y)));
    let beside = if is_there(x + 1.0) { x + 1.0 } else { x - 1.0 };
    let y = y as i32;
    [beside, x].map(|x| Input::Move { x: x as i32, y })
}

/// With no mouse plugged in, the system hides the pointer even when it is moved by us.
/// Turning on Mouse Keys is the supported way to make it appear.
pub fn show_pointer_without_mouse(show: bool) {
    const AVAILABLE: u32 = 0x02;
    const ON: u32 = 0x01;
    const REPLACE_NUMBERS: u32 = 0x80;
    static CHANGED: AtomicBool = AtomicBool::new(false);
    static ORIGINAL: AtomicU32 = AtomicU32::new(0);
    unsafe {
        let has_mouse = GetSystemMetrics(SM_MOUSEPRESENT) != 0;
        if show == CHANGED.load(Relaxed) || (show && has_mouse) {
            return;
        }
        let size = size_of::<MOUSEKEYS>() as u32;
        let mut keys = MOUSEKEYS {
            cbSize: size,
            ..std::mem::zeroed()
        };
        SystemParametersInfoW(SPI_GETMOUSEKEYS, size, (&raw mut keys).cast(), 0);
        if show {
            ORIGINAL.store(keys.dwFlags, Relaxed);
            // Without "replace numbers", the number pad keeps typing digits.
            keys.dwFlags = (keys.dwFlags | AVAILABLE | ON) & !REPLACE_NUMBERS;
        } else {
            keys.dwFlags = ORIGINAL.load(Relaxed);
        }
        SystemParametersInfoW(SPI_SETMOUSEKEYS, size, (&raw mut keys).cast(), 0);
        CHANGED.store(show, Relaxed);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const HERE: (i32, i32) = (300, 400);
    const THERE: (i32, i32) = (700, 200);

    /// Two screens, and the second one is a bit lower.
    fn two_screens() -> Desktop {
        let screen = |x, y| Screen {
            x,
            y,
            w: 1920,
            h: 1080,
            scale: 1.0,
        };
        let screens = vec![screen(0, 0), screen(1920, 100)];
        Desktop { screens }
    }

    #[test]
    fn the_pointer_of_a_locked_computer_is_found() {
        let place = |moved: Option<u64>, idle: u64, told| {
            let moved = moved.map(|ago| (Duration::from_millis(ago), THERE));
            place_of_pointer(moved, Duration::from_millis(idle), told, &two_screens())
        };
        // Nobody has touched anything since another device has moved it. If that was just now, it
        // may not have arrived yet, and what the system tells is old.
        assert_eq!(place(Some(60_000), 60_000, Some(HERE)), THERE);
        assert_eq!(place(Some(60_010), 60_000, Some(HERE)), THERE);
        assert_eq!(place(Some(5), 0, Some(HERE)), THERE);
        assert_eq!(place(Some(5), 90_000, Some(HERE)), THERE);
        // Somebody has used the computer itself after that.
        assert_eq!(place(Some(60_000), 20_000, Some(HERE)), HERE);
        assert_eq!(place(None, 0, Some(HERE)), HERE);
        // The field for the PIN is there, and the system tells nothing.
        assert_eq!(place(Some(60_000), 20_000, None), THERE);
        assert_eq!(place(None, 0, None), (960, 540), "nothing is there");
    }

    #[test]
    fn a_nudge_ends_where_it_starts() {
        let desktop = two_screens();
        let nudge = |at| {
            there_and_back(at, &desktop).map(|input| match input {
                Input::Move { x, y } => (x, y),
                _ => panic!("it does more than move"),
            })
        };
        assert_eq!(nudge((0, 0)), [(1, 0), (0, 0)]);
        assert_eq!(nudge((1919, 500)), [(1920, 500), (1919, 500)]);
        // The system would not move it off the screens.
        assert_eq!(nudge((1919, 50)), [(1918, 50), (1919, 50)]);
        assert_eq!(nudge((3839, 500)), [(3838, 500), (3839, 500)]);
        // It comes from another device, and the screens may have changed since then.
        assert_eq!(nudge((i32::MAX, 500)), [(3838, 500), (3839, 500)]);
        assert_eq!(nudge((-5, i32::MIN)), [(1, 0), (0, 0)]);
    }
}
