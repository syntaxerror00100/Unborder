//! The system clipboard. Contents from other devices are only *promised* to it: the system
//! asks us for the data when something is pasted, and only then is it transferred.

use super::{from_wide, wide};
use crate::{
    id::random_u64,
    platform::Handler,
    proto::{ClipKind, ClipOffer},
    transfer::Received,
};
use std::{
    cell::RefCell,
    path::PathBuf,
    ptr::{null, null_mut},
    slice,
    sync::{
        Arc, Mutex, MutexGuard,
        atomic::{AtomicPtr, AtomicU64, Ordering::Relaxed},
    },
    thread,
    time::Duration,
};
use windows_sys::Win32::{
    Foundation::{GlobalFree, HGLOBAL, HWND, LPARAM, LRESULT, WPARAM},
    System::{
        DataExchange::*,
        LibraryLoader::GetModuleHandleW,
        Memory::{GMEM_MOVEABLE, GlobalAlloc, GlobalLock, GlobalSize, GlobalUnlock},
        Ole::{CF_DIB, CF_HDROP, CF_UNICODETEXT},
    },
    UI::{
        Shell::{DROPFILES, DragQueryFileW, HDROP},
        WindowsAndMessaging::*,
    },
};

/// Text up to this size is sent along with the offer, so it can be pasted even after the
/// other device has gone to sleep.
const INLINE_TEXT: usize = 16 * 1024;
const WM_OFFER: u32 = WM_APP + 1;
const SETTLE_TIMER: usize = 1;

static WINDOW: AtomicPtr<core::ffi::c_void> = AtomicPtr::new(null_mut());
/// Identifies what is on the clipboard now, so that late requests do not get newer data. Zero
/// while that is something nobody was told about, because it was there before this program.
static CURRENT: AtomicU64 = AtomicU64::new(0);

thread_local! {
    static STATE: RefCell<Option<State>> = const { RefCell::new(None) };
}

struct State {
    handler: Arc<dyn Handler>,
    offer: Option<ClipOffer>,
}

const KINDS: [ClipKind; 6] = [
    ClipKind::Text,
    ClipKind::Html,
    ClipKind::Rtf,
    ClipKind::Png,
    ClipKind::Bitmap,
    ClipKind::Files,
];

fn format_of(kind: ClipKind) -> u32 {
    match kind {
        ClipKind::Text => CF_UNICODETEXT as u32,
        ClipKind::Bitmap => CF_DIB as u32,
        ClipKind::Files => CF_HDROP as u32,
        ClipKind::Html => registered("HTML Format"),
        ClipKind::Rtf => registered("Rich Text Format"),
        ClipKind::Png => registered("PNG"),
    }
}

fn registered(name: &str) -> u32 {
    unsafe { RegisterClipboardFormatW(wide(name).as_ptr()) }
}

pub fn start(handler: Arc<dyn Handler>) {
    let run = move || unsafe {
        STATE.set(Some(State {
            handler,
            offer: None,
        }));
        let class = wide("UnborderClipboard");
        let module = GetModuleHandleW(null());
        RegisterClassW(&WNDCLASSW {
            lpfnWndProc: Some(window_proc),
            hInstance: module,
            lpszClassName: class.as_ptr(),
            ..std::mem::zeroed()
        });
        let (name, parent) = (class.as_ptr(), HWND_MESSAGE);
        let window = CreateWindowExW(
            0,
            name,
            name,
            0,
            0,
            0,
            0,
            0,
            parent,
            null_mut(),
            module,
            null(),
        );
        WINDOW.store(window, Relaxed);
        AddClipboardFormatListener(window);
        let mut msg = std::mem::zeroed();
        while GetMessageW(&mut msg, null_mut(), 0, 0) > 0 {
            DispatchMessageW(&msg);
        }
    };
    thread::Builder::new()
        .name("clipboard".into())
        .spawn(run)
        .expect("starting a thread");
}

/// Puts another device's offer on this clipboard.
pub fn set_offer(offer: ClipOffer) {
    let window = WINDOW.load(Relaxed);
    if window.is_null() {
        return; // Not started.
    }
    let offer = Box::into_raw(Box::new(offer));
    unsafe {
        if PostMessageW(window, WM_OFFER, 0, offer as LPARAM) == 0 {
            drop(Box::from_raw(offer));
        }
    }
}

/// Reads what is on the clipboard now, if it is still what `token` refers to.
pub fn read(token: u64, kind: ClipKind) -> Option<Received> {
    // Several devices can ask at the same time, and each of them can do so several times.
    static READING: Mutex<()> = Mutex::new(());
    let _one_at_a_time = READING.lock().unwrap();
    if token == 0 || CURRENT.load(Relaxed) != token {
        return None;
    }
    let _open = Open::new(null_mut())?;
    if is_private() {
        return None; // Copied a moment ago and not announced yet.
    }
    match kind {
        ClipKind::Text => read_text().map(|t| Received::Bytes(t.into_bytes())),
        ClipKind::Files => Some(Received::Files(read_files())),
        _ => read_bytes(format_of(kind)).map(Received::Bytes),
    }
}

unsafe extern "system" fn window_proc(hwnd: HWND, msg: u32, w: WPARAM, l: LPARAM) -> LRESULT {
    match msg {
        // Programs often write several formats one after another; wait until they are done.
        WM_CLIPBOARDUPDATE => unsafe {
            SetTimer(hwnd, SETTLE_TIMER, 50, None);
        },
        WM_TIMER if w == SETTLE_TIMER => {
            unsafe { KillTimer(hwnd, SETTLE_TIMER) };
            announce_copy(hwnd);
        }
        WM_OFFER => {
            let offer = unsafe { *Box::from_raw(l as *mut ClipOffer) };
            accept_offer(hwnd, offer);
        }
        WM_RENDERFORMAT => render(w as u32),
        _ => return unsafe { DefWindowProcW(hwnd, msg, w, l) },
    }
    0
}

/// Tells the other devices about something that was copied here.
fn announce_copy(hwnd: HWND) {
    if unsafe { GetClipboardOwner() } == hwnd {
        return; // This is an offer we put there ourselves.
    }
    let Some(_open) = Open::new(hwnd) else { return };
    let has = |format| unsafe { IsClipboardFormatAvailable(format) } != 0;
    let kinds: Vec<_> = KINDS.into_iter().filter(|k| has(format_of(*k))).collect();
    let text = if kinds.contains(&ClipKind::Text) {
        read_text()
    } else {
        None
    };
    let offer = ClipOffer {
        token: random_u64(),
        kinds,
        text: text.filter(|t| t.len() <= INLINE_TEXT),
        sensitive: is_private(),
    };
    drop(_open);
    CURRENT.store(offer.token, Relaxed);
    STATE.with_borrow_mut(|state| {
        let state = state.as_mut().expect("set when the thread starts");
        state.offer = None;
        state.handler.copied(offer);
    });
}

fn accept_offer(hwnd: HWND, offer: ClipOffer) {
    let Some(_open) = Open::new(hwnd) else { return };
    unsafe {
        EmptyClipboard();
        for kind in KINDS.iter().filter(|kind| offer.kinds.contains(kind)) {
            match (kind, &offer.text) {
                (ClipKind::Text, Some(text)) => put_text(text),
                // No data yet: we will be asked for it with WM_RENDERFORMAT.
                _ => {
                    SetClipboardData(format_of(*kind), null_mut());
                }
            }
        }
    }
    CURRENT.store(offer.token, Relaxed);
    STATE.with_borrow_mut(|s| s.as_mut().expect("set when the thread starts").offer = Some(offer));
}

/// Something is being pasted. The clipboard is already open on behalf of that program.
fn render(format: u32) {
    let wanted = STATE.with_borrow(|state| {
        let state = state.as_ref()?;
        let offer = state.offer.as_ref()?;
        let kind = offer.kinds.iter().find(|k| format_of(**k) == format)?;
        Some((state.handler.clone(), offer.token, *kind))
    });
    let Some((handler, token, kind)) = wanted else {
        return;
    };
    match handler.paste(token, kind) {
        Some(Received::Bytes(bytes)) if kind == ClipKind::Text => {
            put_text(&String::from_utf8_lossy(&bytes));
        }
        Some(Received::Bytes(bytes)) if kind != ClipKind::Files => put(format, &bytes),
        Some(Received::Files(files)) if kind == ClipKind::Files => {
            if let Some(list) = file_list(&files) {
                unsafe { SetClipboardData(CF_HDROP as u32, list) };
            }
        }
        _ => {}
    }
}

/// Keeps the clipboard open until dropped.
///
/// The system only keeps programs apart, and not the threads of one: with two of them in here, one
/// can read memory that the other has just freed.
struct Open {
    _only_one: MutexGuard<'static, ()>,
}

impl Open {
    fn new(owner: HWND) -> Option<Self> {
        static OPEN: Mutex<()> = Mutex::new(());
        // Only one program can have it open, so give others a moment to finish. The same goes for
        // our own threads. One of them may be waiting for this one to deliver something, so this
        // does not wait forever.
        for _ in 0..20 {
            if let Ok(only_one) = OPEN.try_lock()
                && unsafe { OpenClipboard(owner) } != 0
            {
                return Some(Self {
                    _only_one: only_one,
                });
            }
            thread::sleep(Duration::from_millis(10));
        }
        crate::log!("the clipboard is busy");
        None
    }
}

impl Drop for Open {
    fn drop(&mut self) {
        unsafe { CloseClipboard() };
    }
}

/// Whether the program that copied this asked to keep it on this device. Password managers
/// do. The clipboard must be open.
fn is_private() -> bool {
    let excluded = registered("ExcludeClipboardContentFromMonitorProcessing");
    let excluded = unsafe { IsClipboardFormatAvailable(excluded) } != 0;
    let shareable = read_bytes(registered("CanUploadToCloudClipboard"));
    excluded || shareable.is_some_and(|value| value.starts_with(&[0; 4]))
}

fn read_bytes(format: u32) -> Option<Vec<u8>> {
    unsafe {
        let handle: HGLOBAL = GetClipboardData(format);
        let data = if handle.is_null() {
            null_mut()
        } else {
            GlobalLock(handle)
        };
        if data.is_null() {
            return None;
        }
        let bytes = slice::from_raw_parts(data.cast::<u8>(), GlobalSize(handle)).to_vec();
        GlobalUnlock(handle);
        Some(bytes)
    }
}

fn read_text() -> Option<String> {
    let bytes = read_bytes(CF_UNICODETEXT as u32)?;
    let units = bytes
        .as_chunks()
        .0
        .iter()
        .map(|pair| u16::from_le_bytes(*pair));
    let units: Vec<u16> = units.take_while(|u| *u != 0).collect();
    Some(String::from_utf16_lossy(&units))
}

fn read_files() -> Vec<PathBuf> {
    files_in(unsafe { GetClipboardData(CF_HDROP as u32) })
}

pub(super) fn files_in(drop: HDROP) -> Vec<PathBuf> {
    if drop.is_null() {
        return vec![];
    }
    unsafe {
        let count = DragQueryFileW(drop, u32::MAX, null_mut(), 0);
        (0..count)
            .map(|i| {
                let mut path = vec![0; DragQueryFileW(drop, i, null_mut(), 0) as usize + 1];
                DragQueryFileW(drop, i, path.as_mut_ptr(), path.len() as u32);
                from_wide(path.as_ptr())
            })
            .collect()
    }
}

fn put(format: u32, bytes: &[u8]) {
    let Some(handle) = allocate(bytes) else {
        return;
    };
    unsafe {
        // On success the system takes ownership of the memory.
        if SetClipboardData(format, handle).is_null() {
            GlobalFree(handle);
        }
    }
}

fn allocate(bytes: &[u8]) -> Option<HGLOBAL> {
    unsafe {
        let handle = GlobalAlloc(GMEM_MOVEABLE, bytes.len().max(1));
        let data = if handle.is_null() {
            null_mut()
        } else {
            GlobalLock(handle)
        };
        if data.is_null() {
            return None;
        }
        data.cast::<u8>()
            .copy_from_nonoverlapping(bytes.as_ptr(), bytes.len());
        GlobalUnlock(handle);
        Some(handle)
    }
}

fn put_text(text: &str) {
    let bytes: Vec<u8> = wide(text).into_iter().flat_map(u16::to_le_bytes).collect();
    put(CF_UNICODETEXT as u32, &bytes);
}

/// A list of files the way programs expect it.
pub(super) fn file_list(files: &[PathBuf]) -> Option<HGLOBAL> {
    let header = DROPFILES {
        pFiles: size_of::<DROPFILES>() as u32,
        fWide: 1,
        ..unsafe { std::mem::zeroed() }
    };
    let header =
        unsafe { slice::from_raw_parts((&raw const header).cast::<u8>(), size_of::<DROPFILES>()) };
    let mut bytes = header.to_vec();
    for file in files {
        bytes.extend(
            wide(&file.to_string_lossy())
                .into_iter()
                .flat_map(u16::to_le_bytes),
        );
    }
    bytes.extend([0, 0]);
    allocate(&bytes)
}
