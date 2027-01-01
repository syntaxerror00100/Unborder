//! Asks the user, and keeps the answers, so that programs without administrator rights can neither
//! answer nor change them. See `crate::guard`.

use super::{is_elevated, wide};
use crate::{guard::Guard, id::DeviceId};
use anyhow::{Context, Result, ensure};
use std::{
    collections::BTreeSet,
    io,
    ptr::null_mut,
    slice,
    sync::{Arc, Mutex},
    thread,
    time::Duration,
};
use windows_sys::Win32::{
    Foundation::{ERROR_FILE_NOT_FOUND, ERROR_SUCCESS, LocalFree},
    Security::{Authorization::ConvertSidToStringSidW, TOKEN_USER},
    System::Registry::{
        HKEY, HKEY_LOCAL_MACHINE, REG_SZ, RRF_RT_REG_SZ, RegGetValueW, RegSetKeyValueW,
    },
    System::Threading::GetCurrentThreadId,
    UI::WindowsAndMessaging::{
        FindWindowExW, GetWindowThreadProcessId, IDOK, MB_DEFBUTTON2, MB_ICONQUESTION, MB_OKCANCEL,
        MB_SETFOREGROUND, MB_TOPMOST, MessageBoxW, PostMessageW, WM_CLOSE,
    },
};

const VALUE: &str = "Devices";
/// The question is found again by this.
const TITLE: &str = "Connect with Unborder";

struct Administrators {
    root: HKEY,
    key: String,
    questions: Mutex<Questions>,
}

/// There is only one pairing at a time, so the last one of each is enough.
#[derive(Default)]
struct Questions {
    /// The one that is there or about to open, and the thread that it is on.
    open: Option<(u64, u32)>,
    withdrawn: Option<u64>,
}

// The root is not a real handle but one of a few fixed numbers.
unsafe impl Send for Administrators {}
unsafe impl Sync for Administrators {}

/// Nothing if this program has no more rights than the others.
pub fn guard() -> Result<Option<Arc<dyn Guard>>> {
    if !is_elevated() {
        return Ok(None);
    }
    let user = user_id().context("finding out who the user is")?;
    // Everybody can read what is in there, but only administrators can change it.
    let (root, key) = (HKEY_LOCAL_MACHINE, format!("SOFTWARE\\Unborder\\{user}"));
    Ok(Some(Arc::new(Administrators::new(root, key))))
}

impl Guard for Administrators {
    fn approved(&self) -> Result<BTreeSet<DeviceId>> {
        let (key, value) = (wide(&self.key), wide(VALUE));
        let read = |into: *mut u16, size: &mut u32| unsafe {
            let (key, value, into) = (key.as_ptr(), value.as_ptr(), into.cast());
            RegGetValueW(self.root, key, value, RRF_RT_REG_SZ, null_mut(), into, size)
        };
        let mut size = 0;
        match read(null_mut(), &mut size) {
            ERROR_SUCCESS => {}
            ERROR_FILE_NOT_FOUND => return Ok(BTreeSet::new()), // Never stored.
            error => return Err(io::Error::from_raw_os_error(error as i32).into()),
        }
        let mut text = vec![0; size as usize / 2];
        check(read(text.as_mut_ptr(), &mut size))?;
        let text = String::from_utf16_lossy(&text[..size as usize / 2]);
        let ids = text.trim_end_matches('\0').split_whitespace();
        Ok(ids.filter_map(DeviceId::parse).collect())
    }

    fn set_approved(&self, devices: &BTreeSet<DeviceId>) -> Result<()> {
        let ids: Vec<_> = devices.iter().map(DeviceId::to_string).collect();
        let (key, value, text) = (wide(&self.key), wide(VALUE), wide(&ids.join(" ")));
        let (key, value) = (key.as_ptr(), value.as_ptr());
        let (data, size) = (text.as_ptr().cast(), size_of_val(&text[..]) as u32);
        check(unsafe { RegSetKeyValueW(self.root, key, value, REG_SZ, data, size) })?;
        Ok(())
    }

    fn ask(&self, id: u64, question: &str) -> bool {
        self.open(id, || show(question))
    }

    fn withdraw(&self, id: u64) {
        self.questions.lock().unwrap().withdrawn = Some(id);
        // If it is just opening, its window is there in a moment.
        while let Some(thread) = self.thread_of(id)
            && !close(thread)
        {
            thread::sleep(Duration::from_millis(1));
        }
    }
}

impl Administrators {
    fn new(root: HKEY, key: String) -> Self {
        let questions = Mutex::default();
        Self {
            root,
            key,
            questions,
        }
    }

    /// `show` waits for the answer. It is left out if the question has been withdrawn already.
    fn open(&self, id: u64, show: impl FnOnce() -> bool) -> bool {
        {
            let mut questions = self.questions.lock().unwrap();
            if questions.withdrawn == Some(id) {
                return false;
            }
            questions.open = Some((id, unsafe { GetCurrentThreadId() }));
        }
        let answer = show();
        let mut questions = self.questions.lock().unwrap();
        questions.open.take_if(|(open, _)| *open == id);
        answer
    }

    fn thread_of(&self, id: u64) -> Option<u32> {
        let open = self.questions.lock().unwrap().open;
        open.filter(|(open, _)| *open == id)
            .map(|(_, thread)| thread)
    }
}

/// Closes the question of this thread. False if it is not there yet.
fn close(thread: u32) -> bool {
    let (class, title) = (wide("#32770"), wide(TITLE));
    let mut window = null_mut();
    loop {
        unsafe {
            window = FindWindowExW(null_mut(), window, class.as_ptr(), title.as_ptr());
            if window.is_null() {
                return false;
            }
            // Another program can have a window that looks like it.
            if GetWindowThreadProcessId(window, null_mut()) == thread {
                return PostMessageW(window, WM_CLOSE, 0, 0) != 0;
            }
        }
    }
}

/// The system keeps programs with fewer rights from clicking in this window. Cancel is chosen at
/// first, because the user may be typing when it appears.
fn show(question: &str) -> bool {
    let (text, title) = (wide(question), wide(TITLE));
    let look = MB_OKCANCEL | MB_ICONQUESTION | MB_DEFBUTTON2 | MB_TOPMOST | MB_SETFOREGROUND;
    unsafe { MessageBoxW(null_mut(), text.as_ptr(), title.as_ptr(), look) == IDOK }
}

fn check(error: u32) -> io::Result<()> {
    if error != ERROR_SUCCESS {
        return Err(io::Error::from_raw_os_error(error as i32));
    }
    Ok(())
}

/// What the system calls the user that this program runs as.
fn user_id() -> Result<String> {
    let user = super::rights::user_of_program()?;
    unsafe {
        let mut text = null_mut();
        let sid = user.as_ptr().cast::<TOKEN_USER>().read().User.Sid;
        let done = ConvertSidToStringSidW(sid, &mut text);
        ensure!(done != 0, io::Error::last_os_error());
        let len = (0..).take_while(|i| *text.add(*i) != 0).count();
        let id = String::from_utf16_lossy(slice::from_raw_parts(text, len));
        LocalFree(text.cast());
        Ok(id)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{id::random_u64, platform::with_normal_rights};
    use std::{
        ptr::null,
        sync::mpsc::{Receiver, channel},
        time::Instant,
    };
    use windows_sys::Win32::{
        Foundation::{GENERIC_ALL, HWND},
        System::{
            Registry::{HKEY_CURRENT_USER, RegDeleteTreeW},
            StationsAndDesktops::{CreateDesktopW, SetThreadDesktop},
        },
        UI::WindowsAndMessaging::{FindWindowW, GetDlgItem, IDCANCEL, SendMessageW},
    };

    /// Uses a key that is gone afterwards.
    struct Temporary(Administrators);

    impl Temporary {
        fn new(root: HKEY) -> Self {
            let key = format!("SOFTWARE\\Unborder test {:x}\\someone", random_u64());
            Self(Administrators::new(root, key))
        }
    }

    impl Drop for Temporary {
        fn drop(&mut self) {
            let parent = self.0.key.rsplit_once('\\').unwrap().0;
            unsafe { RegDeleteTreeW(self.0.root, wide(parent).as_ptr()) };
        }
    }

    #[test]
    fn approved_devices_are_remembered() {
        let guard = Temporary::new(HKEY_CURRENT_USER);
        assert!(guard.0.approved().unwrap().is_empty(), "never stored");
        let many: BTreeSet<_> = (0..100).map(|i| DeviceId([i; 32])).collect();
        for devices in [many, [DeviceId([7; 32])].into(), BTreeSet::new()] {
            guard.0.set_approved(&devices).unwrap();
            assert_eq!(guard.0.approved().unwrap(), devices);
        }
    }

    #[test]
    #[ignore = "only as administrator"]
    fn only_administrators_can_approve() {
        let guard = Temporary::new(HKEY_LOCAL_MACHINE);
        let friend = BTreeSet::from([DeviceId([7; 32])]);
        guard.0.set_approved(&friend).unwrap();
        let refused = with_normal_rights(|| guard.0.set_approved(&BTreeSet::new()));
        assert!(refused.is_err());
        assert_eq!(guard.0.approved().unwrap(), friend);
        assert!(super::guard().unwrap().is_some());
    }

    /// What has to come may take longer on a busy computer than anybody thinks.
    const LONG: Duration = Duration::from_secs(20);

    /// Nobody sees it. It is gone with this process.
    fn hidden_desktop() -> usize {
        let name = wide(&format!("unborder-test-{:x}", random_u64()));
        let desktop =
            unsafe { CreateDesktopW(name.as_ptr(), null(), null(), 0, GENERIC_ALL, null()) };
        assert!(!desktop.is_null());
        desktop as usize
    }

    fn run_on(desktop: usize, what: impl FnOnce() + Send + 'static) {
        thread::spawn(move || {
            assert_ne!(unsafe { SetThreadDesktop(desktop as _) }, 0);
            what();
        });
    }

    fn asks() -> Arc<Administrators> {
        Arc::new(Administrators::new(HKEY_CURRENT_USER, String::new()))
    }

    /// The answer. If the question stays, this does not wait for it forever.
    #[track_caller]
    fn answer(answers: &Receiver<bool>) -> bool {
        answers.recv_timeout(LONG).expect("the question stays")
    }

    fn wait_for(window: impl Fn() -> HWND) -> HWND {
        let start = Instant::now();
        loop {
            let window = window();
            if !window.is_null() {
                return window;
            }
            assert!(start.elapsed() < LONG, "it does not appear");
            thread::sleep(Duration::from_millis(1));
        }
    }

    #[test]
    fn a_question_is_answered_or_withdrawn() {
        let desktop = hidden_desktop();
        for (button, expected) in [(Some(IDOK), true), (Some(IDCANCEL), false), (None, false)] {
            let (guard, (answered, answers)) = (asks(), channel());
            run_on(desktop, {
                let guard = guard.clone();
                move || answered.send(guard.ask(1, "Is this a test?")).unwrap()
            });
            run_on(desktop, move || {
                let (class, title) = (wide("#32770"), wide(TITLE));
                let window = wait_for(|| unsafe { FindWindowW(class.as_ptr(), title.as_ptr()) });
                let Some(button) = button else {
                    return guard.withdraw(1);
                };
                // The window is there before its buttons.
                let button = wait_for(|| unsafe { GetDlgItem(window, button) });
                unsafe {
                    SendMessageW(button, 0xF5 /* BM_CLICK */, 0, 0)
                };
            });
            assert_eq!(answer(&answers), expected);
        }
    }

    /// The other device can take its request back at any time.
    #[test]
    fn a_question_that_is_not_there_yet_is_withdrawn_too() {
        let desktop = hidden_desktop();
        let (guard, (answered, answers)) = (asks(), channel());
        guard.withdraw(1);
        run_on(desktop, {
            let (guard, answered) = (guard.clone(), answered.clone());
            move || answered.send(guard.ask(1, "Is this too late?")).unwrap()
        });
        assert!(!answer(&answers));

        let (begin, begun) = channel();
        run_on(desktop, {
            let guard = guard.clone();
            let slowly = move || {
                begin.send(()).unwrap();
                thread::sleep(Duration::from_millis(100));
                show("Is this too early?")
            };
            move || answered.send(guard.open(2, slowly)).unwrap()
        });
        run_on(desktop, move || {
            begun.recv().unwrap();
            guard.withdraw(2);
        });
        assert!(!answer(&answers));
    }
}
