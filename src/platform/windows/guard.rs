//! Asks the user, and keeps the answers, so that programs without administrator rights can neither
//! answer nor change them. See `crate::guard`.

use super::{is_elevated, wide};
use crate::{guard::Guard, id::DeviceId};
use anyhow::{Context, Result, ensure};
use std::{collections::BTreeSet, io, ptr::null_mut, slice, sync::Arc};
use windows_sys::Win32::{
    Foundation::{ERROR_FILE_NOT_FOUND, ERROR_SUCCESS, LocalFree},
    Security::{Authorization::ConvertSidToStringSidW, TOKEN_USER},
    System::Registry::{
        HKEY, HKEY_LOCAL_MACHINE, REG_SZ, RRF_RT_REG_SZ, RegGetValueW, RegSetKeyValueW,
    },
    UI::WindowsAndMessaging::{
        FindWindowW, IDOK, MB_DEFBUTTON2, MB_ICONQUESTION, MB_OKCANCEL, MB_SETFOREGROUND,
        MB_TOPMOST, MessageBoxW, PostMessageW, WM_CLOSE,
    },
};

const VALUE: &str = "Devices";
/// The question is found again by this.
const TITLE: &str = "Connect with Unborder";

struct Administrators {
    root: HKEY,
    key: String,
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
    Ok(Some(Arc::new(Administrators { root, key })))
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

    /// The system keeps programs with fewer rights from clicking in this window. Cancel is chosen
    /// at first, because the user may be typing when it appears.
    fn ask(&self, question: &str) -> bool {
        let (text, title) = (wide(question), wide(TITLE));
        let look = MB_OKCANCEL | MB_ICONQUESTION | MB_DEFBUTTON2 | MB_TOPMOST | MB_SETFOREGROUND;
        unsafe { MessageBoxW(null_mut(), text.as_ptr(), title.as_ptr(), look) == IDOK }
    }

    fn withdraw(&self) {
        // Another program can have a window that looks like it, but then ours just stays open, and
        // its answer has no effect.
        unsafe {
            let window = FindWindowW(wide("#32770").as_ptr(), wide(TITLE).as_ptr());
            if !window.is_null() {
                PostMessageW(window, WM_CLOSE, 0, 0);
            }
        }
    }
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
        thread,
        time::{Duration, Instant},
    };
    use windows_sys::Win32::{
        Foundation::{GENERIC_ALL, HWND},
        System::{
            Registry::{HKEY_CURRENT_USER, RegDeleteTreeW},
            StationsAndDesktops::{CreateDesktopW, SetThreadDesktop},
        },
        UI::WindowsAndMessaging::{GetDlgItem, IDCANCEL, SendMessageW},
    };

    /// Uses a key that is gone afterwards.
    struct Temporary(Administrators);

    impl Temporary {
        fn new(root: HKEY) -> Self {
            let key = format!("SOFTWARE\\Unborder test {:x}\\someone", random_u64());
            Self(Administrators { root, key })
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

    /// Everything here happens on a desktop that nobody sees.
    #[test]
    fn a_question_is_answered_or_withdrawn() {
        let name = format!("unborder-test-{:x}", random_u64());
        let desktop =
            unsafe { CreateDesktopW(wide(&name).as_ptr(), null(), null(), 0, GENERIC_ALL, null()) }
                as usize;
        assert_ne!(desktop, 0);
        let there = move || assert!(unsafe { SetThreadDesktop(desktop as _) } != 0);
        let guard = || Administrators {
            root: HKEY_CURRENT_USER,
            key: String::new(),
        };
        let click = |button| {
            move |window: HWND| unsafe {
                let button = GetDlgItem(window, button);
                SendMessageW(button, 0xF5 /* BM_CLICK */, 0, 0);
            }
        };
        let answers: [(&(dyn Fn(HWND) + Sync), bool); 3] = [
            (&click(IDOK), true),
            (&click(IDCANCEL), false),
            (&|_| guard().withdraw(), false),
        ];
        for (act, expected) in answers {
            let asking = thread::spawn(move || {
                there();
                guard().ask("Is this a test?")
            });
            thread::scope(|scope| {
                scope.spawn(|| {
                    there();
                    let start = Instant::now();
                    loop {
                        let title = wide(TITLE);
                        let window =
                            unsafe { FindWindowW(wide("#32770").as_ptr(), title.as_ptr()) };
                        if !window.is_null() {
                            // It shows up a moment before it can be closed.
                            thread::sleep(Duration::from_millis(100));
                            return act(window);
                        }
                        assert!(start.elapsed() < Duration::from_secs(5), "no question");
                        thread::sleep(Duration::from_millis(10));
                    }
                });
            });
            assert_eq!(asking.join().unwrap(), expected);
        }
    }
}
