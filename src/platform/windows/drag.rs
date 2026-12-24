//! Dragging files from one device to another.
//!
//! Where a drag starts, it goes on under our cover window (see `input`) until the button is
//! released, and the system then tells the cover which files were dropped on it. The device
//! the pointer has moved to meanwhile starts a drag of its own, so that the files can be
//! dropped on anything there. They are fetched once that happens.

use super::{clipboard::file_list, input::HANDLER, wide};
use crate::{platform::Handler, transfer::Received};
use std::{
    cell::OnceCell,
    path::PathBuf,
    ptr::null_mut,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering::Relaxed},
        mpsc,
    },
    thread,
    time::{Duration, Instant},
};
use windows::{
    Win32::{
        Foundation::{
            DRAGDROP_S_CANCEL, DRAGDROP_S_DROP, DRAGDROP_S_USEDEFAULTCURSORS, DV_E_FORMATETC,
            E_NOTIMPL, HGLOBAL, OLE_E_ADVISENOTSUPPORTED, S_OK,
        },
        System::{
            Com::{
                DATADIR_GET, DVASPECT_CONTENT, FORMATETC, IAdviseSink, IDataObject,
                IDataObject_Impl, IEnumFORMATETC, IEnumSTATDATA, STGMEDIUM, STGMEDIUM_0,
                TYMED_HGLOBAL,
            },
            Ole::{
                CF_HDROP, DROPEFFECT, DROPEFFECT_COPY, DROPEFFECT_NONE, DoDragDrop, IDropSource,
                IDropSource_Impl, OleInitialize, OleUninitialize,
            },
            SystemServices::{MK_LBUTTON, MODIFIERKEYS_FLAGS},
        },
        UI::Shell::SHCreateStdEnumFmtEtc,
    },
    core::{BOOL, HRESULT, Ref, Result, implement},
};
use windows_sys::Win32::UI::{
    Shell::{DragFinish, HDROP},
    WindowsAndMessaging::*,
};

const NOT_READY: HRESULT = HRESULT(0x8000_000A_u32 as i32);

/// Without this style, a window of the class "Static" lets clicks through.
const SS_NOTIFY: u32 = 0x100;

/// Set to end the drag in progress without dropping anything.
static CANCELLED: AtomicBool = AtomicBool::new(false);

/// Whether something is being dragged with the mouse, in any program.
pub fn is_dragging() -> bool {
    // The system's own drag and drop holds on to the mouse with a window of this kind.
    let expected = wide("CLIPBRDWNDCLASS");
    unsafe {
        let mut info = GUITHREADINFO {
            cbSize: size_of::<GUITHREADINFO>() as u32,
            ..std::mem::zeroed()
        };
        if GetGUIThreadInfo(0, &mut info) == 0 || info.hwndCapture.is_null() {
            return false;
        }
        let mut class = [0; 32];
        let len = GetClassNameW(info.hwndCapture, class.as_mut_ptr(), 32) as usize;
        class[..len] == expected[..expected.len() - 1]
    }
}

/// Something was dropped on the cover.
pub(super) fn dropped_on_cover(drop: HDROP) {
    let files = super::clipboard::files_in(drop);
    unsafe { DragFinish(drop) };
    if let Some(handler) = HANDLER.get() {
        handler.dragged_out(files);
    }
}

/// Starts dragging at this position. The files are what `token` refers to. Returns when the
/// left button has to be pressed for it, or false if that failed.
pub fn begin(token: u64, at: (i32, i32)) -> bool {
    let Some(handler) = HANDLER.get().cloned() else {
        return false;
    };
    CANCELLED.store(false, Relaxed);
    let (ready, is_ready) = mpsc::channel();
    let run = move || {
        if let Err(e) = unsafe { drag(handler, token, at, ready) } {
            crate::log!("dragging files: {e}");
        }
    };
    let started = thread::Builder::new().name("drag".into()).spawn(run);
    started.is_ok() && is_ready.recv_timeout(Duration::from_secs(1)).is_ok()
}

pub fn cancel() {
    CANCELLED.store(true, Relaxed);
}

unsafe fn drag(
    handler: Arc<dyn Handler>,
    token: u64,
    (x, y): (i32, i32),
    ready: mpsc::Sender<()>,
) -> Result<()> {
    unsafe {
        OleInitialize(None)?;
        // The button has to go down on a window of ours.
        let class = wide("Static");
        let style = WS_EX_LAYERED | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE | WS_EX_TOPMOST;
        let window = CreateWindowExW(
            style,
            class.as_ptr(),
            class.as_ptr(),
            WS_POPUP | SS_NOTIFY,
            x - 2,
            y - 2,
            5,
            5,
            null_mut(),
            null_mut(),
            null_mut(),
            std::ptr::null(),
        );
        SetLayeredWindowAttributes(window, 0, 1, LWA_ALPHA);
        ShowWindow(window, SW_SHOWNOACTIVATE);
        let _ = ready.send(());

        if wait_for_press() {
            let dropped = Arc::new(AtomicBool::new(false));
            let data: IDataObject = Files {
                handler,
                token,
                dropped: dropped.clone(),
                fetched: OnceCell::new(),
            }
            .into();
            let source: IDropSource = Source {
                window: window as isize,
                dropped: dropped.clone(),
            }
            .into();
            let mut effect = DROPEFFECT_NONE;
            let _ = DoDragDrop(&data, &source, DROPEFFECT_COPY, &mut effect);
        } else {
            crate::log!("dragging files: another window got the button press");
        }
        DestroyWindow(window);
        OleUninitialize();
        Ok(())
    }
}

/// Waits until the left button goes down on this thread's window. False if it does not.
unsafe fn wait_for_press() -> bool {
    let start = Instant::now();
    unsafe {
        let timer = SetTimer(null_mut(), 0, 100, None);
        let mut msg: MSG = std::mem::zeroed();
        while msg.message != WM_LBUTTONDOWN && start.elapsed() < Duration::from_secs(1) {
            GetMessageW(&mut msg, null_mut(), 0, 0);
            DispatchMessageW(&msg);
        }
        KillTimer(null_mut(), timer);
        msg.message == WM_LBUTTONDOWN
    }
}

#[implement(IDropSource)]
struct Source {
    window: isize,
    dropped: Arc<AtomicBool>,
}

impl IDropSource_Impl for Source_Impl {
    fn QueryContinueDrag(&self, escape: BOOL, keys: MODIFIERKEYS_FLAGS) -> HRESULT {
        if escape.as_bool() || CANCELLED.load(Relaxed) {
            return DRAGDROP_S_CANCEL;
        }
        // Out of the way, so that what is below can be dropped on.
        unsafe { ShowWindow(self.window as _, SW_HIDE) };
        if keys.contains(MK_LBUTTON) {
            return S_OK;
        }
        self.dropped.store(true, Relaxed);
        DRAGDROP_S_DROP
    }

    fn GiveFeedback(&self, _: DROPEFFECT) -> HRESULT {
        DRAGDROP_S_USEDEFAULTCURSORS
    }
}

/// The files being dragged, which are still on the other device.
#[implement(IDataObject)]
struct Files {
    handler: Arc<dyn Handler>,
    token: u64,
    dropped: Arc<AtomicBool>,
    /// Once they are here. Programs tend to ask several times.
    fetched: OnceCell<Option<Vec<PathBuf>>>,
}

const FORMAT: FORMATETC = FORMATETC {
    cfFormat: CF_HDROP.0,
    ptd: null_mut(),
    dwAspect: DVASPECT_CONTENT.0,
    lindex: -1,
    tymed: TYMED_HGLOBAL.0 as u32,
};

impl IDataObject_Impl for Files_Impl {
    fn GetData(&self, format: *const FORMATETC) -> Result<STGMEDIUM> {
        self.QueryGetData(format).ok()?;
        // Programs also look while the files are only passing over them.
        if !self.dropped.load(Relaxed) {
            return Err(NOT_READY.into());
        }
        let fetch = || match self.handler.drop_here(self.token) {
            Some(Received::Files(files)) => Some(files),
            _ => None,
        };
        let files = self.fetched.get_or_init(fetch).as_ref();
        let list = files
            .and_then(|files| file_list(files))
            .ok_or(DV_E_FORMATETC)?;
        Ok(STGMEDIUM {
            tymed: TYMED_HGLOBAL.0 as u32,
            u: STGMEDIUM_0 {
                hGlobal: HGLOBAL(list),
            },
            ..Default::default()
        })
    }

    fn QueryGetData(&self, format: *const FORMATETC) -> HRESULT {
        // Any program that something is dragged over can ask, with or without one.
        let Some(format) = (unsafe { format.as_ref() }) else {
            return DV_E_FORMATETC;
        };
        if format.cfFormat == FORMAT.cfFormat && format.tymed & FORMAT.tymed != 0 {
            S_OK
        } else {
            DV_E_FORMATETC
        }
    }

    fn EnumFormatEtc(&self, direction: u32) -> Result<IEnumFORMATETC> {
        if direction != DATADIR_GET.0 as u32 {
            return Err(E_NOTIMPL.into());
        }
        unsafe { SHCreateStdEnumFmtEtc(&[FORMAT]) }
    }

    fn GetDataHere(&self, _: *const FORMATETC, _: *mut STGMEDIUM) -> Result<()> {
        Err(E_NOTIMPL.into())
    }
    fn GetCanonicalFormatEtc(&self, _: *const FORMATETC, _: *mut FORMATETC) -> HRESULT {
        E_NOTIMPL
    }
    fn SetData(&self, _: *const FORMATETC, _: *const STGMEDIUM, _: BOOL) -> Result<()> {
        Err(E_NOTIMPL.into())
    }
    fn DAdvise(&self, _: *const FORMATETC, _: u32, _: Ref<IAdviseSink>) -> Result<u32> {
        Err(OLE_E_ADVISENOTSUPPORTED.into())
    }
    fn DUnadvise(&self, _: u32) -> Result<()> {
        Err(OLE_E_ADVISENOTSUPPORTED.into())
    }
    fn EnumDAdvise(&self) -> Result<IEnumSTATDATA> {
        Err(OLE_E_ADVISENOTSUPPORTED.into())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Nobody;

    impl Handler for Nobody {
        fn input(&self, _: crate::router::Event) -> crate::router::Outcome {
            Default::default()
        }
        fn paste(&self, _: u64, _: crate::proto::ClipKind) -> Option<Received> {
            None
        }
        fn drop_here(&self, _: u64) -> Option<Received> {
            None
        }
        fn copied(&self, _: crate::proto::ClipOffer) {}
        fn dragged_out(&self, _: Vec<PathBuf>) {}
        fn screens_changed(&self) {}
        fn locked(&self) {}
        fn open_window(&self) {}
        fn show_received(&self) {}
    }

    #[test]
    fn programs_can_ask_for_nothing_in_particular() {
        let files: IDataObject = Files {
            handler: Arc::new(Nobody),
            token: 1,
            dropped: Arc::new(AtomicBool::new(true)),
            fetched: OnceCell::new(),
        }
        .into();
        unsafe {
            assert_eq!(files.QueryGetData(&FORMAT), S_OK);
            assert_eq!(files.QueryGetData(std::ptr::null()), DV_E_FORMATETC);
            assert!(files.GetData(std::ptr::null()).is_err());
        }
    }
}
