//! The notification area icon, notifications, and other small things the desktop provides.

use super::{copy_wide, input, is_elevated, lock, wide, with_normal_rights};
use crate::{lock::Session, platform::Handler};
use std::{
    os::windows::process::CommandExt,
    path::Path,
    process::Command,
    ptr::{null, null_mut},
    sync::{
        Arc, Mutex, OnceLock,
        atomic::{AtomicPtr, AtomicU32, Ordering::Relaxed},
    },
};
use windows_sys::Win32::{
    Foundation::{HWND, LPARAM, LRESULT, POINT, WPARAM},
    System::{
        LibraryLoader::GetModuleHandleW, Shutdown::LockWorkStation, Threading::CREATE_NO_WINDOW,
    },
    UI::{
        Shell::{
            NIF_ICON, NIF_INFO, NIF_MESSAGE, NIF_TIP, NIIF_LARGE_ICON, NIIF_USER, NIM_ADD,
            NIM_DELETE, NIM_MODIFY, NIN_BALLOONUSERCLICK, NOTIFYICONDATAW, Shell_NotifyIconW,
            ShellExecuteW,
        },
        WindowsAndMessaging::*,
    },
};

const WM_TRAY: u32 = WM_APP + 1;
const MENU_OPEN: usize = 1;
const MENU_FILES: usize = 2;
const MENU_QUIT: usize = 3;
/// Resource number of the program icon, see build.rs.
const ICON: u16 = 1;

static HANDLER: OnceLock<Arc<dyn Handler>> = OnceLock::new();
static WINDOW: AtomicPtr<core::ffi::c_void> = AtomicPtr::new(null_mut());
/// What to do when the latest notification is clicked.
static CLICKED: Mutex<fn(&dyn Handler)> = Mutex::new(|handler| handler.open_window());
static TASKBAR_CREATED: AtomicU32 = AtomicU32::new(0);

/// Shows the icon and handles system events until the user quits.
pub fn run(handler: Arc<dyn Handler>) {
    let _ = HANDLER.set(handler);
    unsafe {
        let class = wide("UnborderMain");
        let module = GetModuleHandleW(null());
        RegisterClassW(&WNDCLASSW {
            lpfnWndProc: Some(window_proc),
            hInstance: module,
            lpszClassName: class.as_ptr(),
            ..std::mem::zeroed()
        });
        // Sent to all windows when the taskbar starts, which may be after we do.
        TASKBAR_CREATED.store(
            RegisterWindowMessageW(wide("TaskbarCreated").as_ptr()),
            Relaxed,
        );
        let name = class.as_ptr();
        let window = CreateWindowExW(
            0,
            name,
            name,
            WS_OVERLAPPED,
            0,
            0,
            0,
            0,
            null_mut(),
            null_mut(),
            module,
            null(),
        );
        WINDOW.store(window, Relaxed);
        ChangeWindowMessageFilterEx(
            window,
            TASKBAR_CREATED.load(Relaxed),
            MSGFLT_ALLOW,
            null_mut(),
        );
        super::sessions::tell_about_locking(window);
        // Only now, so that the message about unlocking cannot be missed.
        follow_lock();
        notify_icon(NIM_ADD, |_| {});

        let mut msg = std::mem::zeroed();
        while GetMessageW(&mut msg, null_mut(), 0, 0) > 0 {
            DispatchMessageW(&msg);
        }
        notify_icon(NIM_DELETE, |_| {});
    }
}

/// Ends `run`. Can be called from any thread.
pub fn quit() {
    unsafe { PostMessageW(WINDOW.load(Relaxed), WM_CLOSE, 0, 0) };
}

/// Shows a notification, and calls `clicked` if the user clicks it.
pub fn notify(title: &str, text: &str, clicked: fn(&dyn Handler)) {
    *CLICKED.lock().unwrap() = clicked;
    notify_icon(NIM_MODIFY, |data| {
        data.uFlags |= NIF_INFO;
        data.dwInfoFlags = NIIF_USER | NIIF_LARGE_ICON;
        copy_wide(&mut data.szInfoTitle, title);
        copy_wide(&mut data.szInfo, text);
    });
}

fn notify_icon(action: u32, change: impl Fn(&mut NOTIFYICONDATAW)) {
    unsafe {
        let mut data = NOTIFYICONDATAW {
            cbSize: size_of::<NOTIFYICONDATAW>() as u32,
            hWnd: WINDOW.load(Relaxed),
            uID: 1,
            uFlags: NIF_ICON | NIF_MESSAGE | NIF_TIP,
            uCallbackMessage: WM_TRAY,
            hIcon: LoadIconW(GetModuleHandleW(null()), ICON as usize as *const u16),
            ..std::mem::zeroed()
        };
        copy_wide(&mut data.szTip, "Unborder");
        change(&mut data);
        Shell_NotifyIconW(action, &data);
    }
}

unsafe extern "system" fn window_proc(hwnd: HWND, msg: u32, w: WPARAM, l: LPARAM) -> LRESULT {
    let Some(handler) = HANDLER.get() else {
        return unsafe { DefWindowProcW(hwnd, msg, w, l) };
    };
    match msg {
        WM_TRAY => match l as u32 {
            WM_LBUTTONUP => handler.open_window(),
            WM_RBUTTONUP => show_menu(hwnd),
            NIN_BALLOONUSERCLICK => {
                let clicked = *CLICKED.lock().unwrap();
                clicked(&**handler);
            }
            _ => {}
        },
        WM_COMMAND => match w & 0xFFFF {
            MENU_OPEN => handler.open_window(),
            MENU_FILES => handler.show_received(),
            MENU_QUIT => unsafe { PostQuitMessage(0) },
            _ => {}
        },
        WM_DISPLAYCHANGE | WM_DPICHANGED => handler.screens_changed(),
        WM_WTSSESSION_CHANGE => match w as u32 {
            WTS_SESSION_LOCK => {
                // First, because until then input from other devices still goes to the desktop.
                lock::locked();
                handler.locked();
            }
            WTS_CONSOLE_DISCONNECT => handler.locked(),
            WTS_SESSION_UNLOCK => {
                input::rehook();
                lock::unlocked();
            }
            WTS_CONSOLE_CONNECT => {
                input::rehook();
                follow_lock();
            }
            _ => {}
        },
        WM_POWERBROADCAST if w as u32 == PBT_APMRESUMEAUTOMATIC => input::rehook(),
        WM_CLOSE => unsafe { PostQuitMessage(0) },
        _ if msg == TASKBAR_CREATED.load(Relaxed) => notify_icon(NIM_ADD, |_| {}),
        _ => return unsafe { DefWindowProcW(hwnd, msg, w, l) },
    }
    0
}

/// For when there is no message about it, because the computer was locked before.
fn follow_lock() {
    if lock::own_session() == Session::Locked {
        lock::locked();
    }
}

fn show_menu(hwnd: HWND) {
    unsafe {
        let menu = CreatePopupMenu();
        let add = |id, text: &str| AppendMenuW(menu, MF_STRING, id, wide(text).as_ptr());
        add(MENU_OPEN, "Open Unborder");
        add(MENU_FILES, "Show received files");
        AppendMenuW(menu, MF_SEPARATOR, 0, null());
        add(MENU_QUIT, "Quit");
        SetMenuDefaultItem(menu, MENU_OPEN as u32, 0);
        let mut p = POINT { x: 0, y: 0 };
        GetCursorPos(&mut p);
        // Without this the menu stays open when clicking elsewhere.
        SetForegroundWindow(hwnd);
        TrackPopupMenu(menu, TPM_RIGHTBUTTON, p.x, p.y, 0, hwnd, null());
        DestroyMenu(menu);
    }
}

/// The program's own icon.
pub fn window_icon() -> Option<winit::window::Icon> {
    use winit::platform::windows::IconExtWindows;
    winit::window::Icon::from_resource(ICON, None).ok()
}

fn handle_of(window: &winit::window::Window) -> Option<HWND> {
    use winit::raw_window_handle::{HasWindowHandle, RawWindowHandle};
    match window.window_handle().ok()?.as_raw() {
        RawWindowHandle::Win32(handle) => Some(handle.hwnd.get() as HWND),
        _ => None,
    }
}

/// Brings the window back if it is minimised. The user goes on with what they are doing elsewhere.
pub fn show_without_focus(window: &winit::window::Window) {
    let Some(window) = handle_of(window) else {
        return;
    };
    unsafe {
        if IsIconic(window) != 0 {
            ShowWindow(window, SW_SHOWNOACTIVATE);
        }
    }
}

/// Of all other windows, without getting the keyboard.
pub fn keep_on_top(window: &winit::window::Window, is_on_top: bool) {
    let Some(window) = handle_of(window) else {
        return;
    };
    let after = if is_on_top {
        HWND_TOPMOST
    } else {
        HWND_NOTOPMOST
    };
    let flags = SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE;
    unsafe { SetWindowPos(window, after, 0, 0, 0, 0, flags) };
}

/// Starts this program again to show its window.
pub fn launch_window() {
    let Ok(exe) = std::env::current_exe() else {
        return;
    };
    // The window must not run as administrator, or files could not be dropped onto it.
    // Starting it through the desktop gives it the user's normal rights.
    let mut command = if is_elevated() {
        Command::new("explorer.exe")
    } else {
        Command::new(&exe)
    };
    if is_elevated() {
        command.arg(&exe);
    }
    if let Err(e) = command.spawn() {
        crate::log!("opening the window failed: {e}");
    }
}

/// Starts the background process the way the installer has set it up, which can be with
/// administrator rights. False if there is no such setup.
pub fn start_as_installed() -> bool {
    Command::new("schtasks.exe")
        .args(["/run", "/tn", "Unborder"])
        .creation_flags(CREATE_NO_WINDOW)
        .status()
        .is_ok_and(|status| status.success())
}

/// Lets another process of ours come to the front. Only the foreground process may do this.
pub fn allow_focus_handover() {
    unsafe { AllowSetForegroundWindow(ASFW_ANY) };
}

pub fn lock_screen() {
    unsafe { LockWorkStation() };
}

pub fn open_folder(path: &Path) {
    let _ = with_normal_rights(|| Ok(std::fs::create_dir_all(path)?));
    if let Some(mut command) = show_folder(path)
        && let Err(e) = command.spawn()
    {
        crate::log!("opening a folder failed: {e}");
    }
}

/// How to have the desktop show this folder. Opening it from here would start whatever the user's
/// programs have registered for folders, and this program may run as administrator.
fn show_folder(path: &Path) -> Option<Command> {
    // Explorer also takes options, and starts files. The path comes from the settings, which any
    // program can change.
    if !path.is_absolute() || !path.is_dir() {
        return None;
    }
    let mut command = Command::new("explorer.exe");
    command.raw_arg(format!("\"{}\"", path.display()));
    Some(command)
}

/// Shows a website in the user's browser. Only for the window, which has the user's normal rights:
/// this starts whatever is registered for websites.
pub fn open_page(url: &str) {
    let (how, what) = (wide("open"), wide(url));
    unsafe {
        ShellExecuteW(
            null_mut(),
            how.as_ptr(),
            what.as_ptr(),
            null(),
            null(),
            SW_SHOWNORMAL,
        )
    };
}

pub fn show_error(text: &str) {
    let (text, title) = (wide(text), wide("Unborder"));
    unsafe { MessageBoxW(null_mut(), text.as_ptr(), title.as_ptr(), MB_ICONERROR) };
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{env, fs};

    #[test]
    fn folders_are_shown_by_the_desktop() {
        let dir = env::temp_dir().join(format!("unborder, test {:x}", crate::id::random_u64()));
        fs::create_dir_all(&dir).unwrap();
        let command = show_folder(&dir).unwrap();
        // This passes it on to the desktop, and does not look up what the user's programs have
        // registered for folders.
        assert_eq!(command.get_program(), "explorer.exe");
        // Without quotes, a comma would end the path.
        let quoted = format!("\"{}\"", dir.display());
        assert_eq!(command.get_args().collect::<Vec<_>>(), [quoted.as_str()]);
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn only_folders_are_shown() {
        // The settings can contain anything, and Explorer has options that do more than that.
        for text in [
            "/root,C:\\",
            "C:\\\" /factory,{0}",
            "https://example.com",
            "",
        ] {
            assert!(show_folder(Path::new(text)).is_none(), "{text}");
        }
        let file = env::current_exe().unwrap();
        assert!(show_folder(&file).is_none(), "it would be started");
    }
}
