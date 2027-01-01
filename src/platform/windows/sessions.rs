//! What `wtsapi32.dll` knows about the sessions of this computer.
//!
//! It is loaded when it is first needed. If the program started with it, Windows would look for
//! another library that it needs next to the program first. See `_load_config_used`.

use std::{
    ffi::{CStr, c_void},
    mem::transmute,
    ptr::null_mut,
    sync::OnceLock,
};
use windows_sys::{
    Win32::{
        Foundation::{HANDLE, HWND},
        System::{
            LibraryLoader::{GetProcAddress, LOAD_LIBRARY_SEARCH_SYSTEM32, LoadLibraryExW},
            RemoteDesktop::{
                NOTIFY_FOR_THIS_SESSION, WTS_INFO_CLASS, WTSINFOEXW, WTSSessionInfoEx,
            },
        },
    },
    core::{BOOL, PWSTR, w},
};

type Register = unsafe extern "system" fn(HWND, u32) -> BOOL;
type Query = unsafe extern "system" fn(HANDLE, u32, WTS_INFO_CLASS, *mut PWSTR, *mut u32) -> BOOL;
type Free = unsafe extern "system" fn(*mut c_void);
type Any = unsafe extern "system" fn() -> isize;

struct Library {
    register: Register,
    query: Query,
    free: Free,
}

/// `None` if this edition of Windows does not have it.
fn library() -> Option<&'static Library> {
    static LIBRARY: OnceLock<Option<Library>> = OnceLock::new();
    let load = || unsafe {
        let flags = LOAD_LIBRARY_SEARCH_SYSTEM32;
        let library = LoadLibraryExW(w!("wtsapi32.dll"), null_mut(), flags);
        if library.is_null() {
            return None;
        }
        let find = |name: &CStr| GetProcAddress(library, name.as_ptr().cast());
        Some(Library {
            register: transmute::<Any, Register>(find(c"WTSRegisterSessionNotification")?),
            query: transmute::<Any, Query>(find(c"WTSQuerySessionInformationW")?),
            free: transmute::<Any, Free>(find(c"WTSFreeMemory")?),
        })
    };
    LIBRARY.get_or_init(load).as_ref()
}

/// The window gets a message when this session is locked or unlocked.
pub(super) fn tell_about_locking(window: HWND) {
    if let Some(library) = library() {
        unsafe { (library.register)(window, NOTIFY_FOR_THIS_SESSION) };
    }
}

pub(super) fn info_about(session: u32) -> Option<WTSINFOEXW> {
    let library = library()?;
    let (mut info, mut size) = (null_mut(), 0);
    unsafe {
        let (here, what) = (null_mut(), WTSSessionInfoEx);
        if (library.query)(here, session, what, &mut info, &mut size) == 0 {
            return None;
        }
        let is_complete = size as usize >= size_of::<WTSINFOEXW>();
        let found = is_complete.then(|| info.cast::<WTSINFOEXW>().read_unaligned());
        (library.free)(info.cast());
        found
    }
}
