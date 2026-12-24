//! Keeps this device awake while it is used together with others.

use super::input;
use crate::log;
use std::{
    ffi::c_void,
    ptr::null_mut,
    sync::{
        Mutex, Once,
        atomic::{AtomicU8, Ordering::Relaxed},
    },
    thread,
    time::{Duration, Instant},
};
use windows_sys::Win32::{
    System::{
        Power::{
            DEVICE_NOTIFY_SUBSCRIBE_PARAMETERS, ES_CONTINUOUS, ES_DISPLAY_REQUIRED,
            ES_SYSTEM_REQUIRED, POWERBROADCAST_SETTING, PowerSettingRegisterNotification,
            SetThreadExecutionState,
        },
        RemoteDesktop::{
            WTS_CURRENT_SESSION, WTS_SESSIONSTATE_UNLOCK, WTSActive, WTSFreeMemory, WTSINFOEXW,
            WTSQuerySessionInformationW, WTSSessionInfoEx,
        },
        SystemServices::GUID_CONSOLE_DISPLAY_STATE,
    },
    UI::WindowsAndMessaging::{DEVICE_NOTIFY_CALLBACK, PBT_POWERSETTINGCHANGE},
};

const STAY: Duration = Duration::from_secs(60);
/// Somebody who has not touched this device for so long may have left without locking it, even if
/// its screen is still on. Some never turn off.
const PRESENT: Duration = Duration::from_secs(60 * 60);

/// When another device has asked for this one's screen the last time.
static ASKED: Mutex<Option<Instant>> = Mutex::new(None);

/// Keeps the screen on and the computer awake for the next minute. Input that goes to, or comes
/// from, another device does not do that reliably by itself.
///
/// There is a simpler way, which only restarts the timers. Windows 11 is said to ignore it.
pub fn stay_awake() {
    static UNTIL: Mutex<Option<Instant>> = Mutex::new(None);
    let mut until = UNTIL.lock().unwrap();
    if until.replace(Instant::now() + STAY).is_some() {
        return; // The thread below is still there.
    }
    let hold = || {
        // This belongs to the thread that asks for it.
        unsafe {
            SetThreadExecutionState(ES_CONTINUOUS | ES_DISPLAY_REQUIRED | ES_SYSTEM_REQUIRED)
        };
        loop {
            let left = {
                let mut until = UNTIL.lock().unwrap();
                let left = until.map_or(Duration::ZERO, |u| {
                    u.saturating_duration_since(Instant::now())
                });
                if left.is_zero() {
                    *until = None;
                    break;
                }
                left
            };
            thread::sleep(left);
        }
        unsafe { SetThreadExecutionState(ES_CONTINUOUS) };
    };
    if let Err(e) = thread::Builder::new().name("stay-awake".into()).spawn(hold) {
        log!("starting a thread: {e}");
        *until = None;
    }
}

/// Somebody looks at this device's screen on another one, so it has to be on.
pub(super) fn show_to_other() {
    let mut asked = ASKED.lock().unwrap();
    if asked.is_some_and(|at| at.elapsed() < Duration::from_secs(5)) {
        return; // Others can ask as often as they like, but that changes nothing.
    }
    stay_awake();
    if display() != Display::On {
        input::nudge(); // Staying awake does not turn it on, but input does.
    }
    *asked = Some(Instant::now());
}

/// Whether somebody may be looking at the monitors of this device, so that the screens of others
/// on them have to stay on. They turn off at some point if nobody is there.
///
/// Two devices can show each other's screens. If each stayed on because the other one is, they
/// would never turn off and never lock. So it does not count if this one is on for another one.
pub(super) fn is_watched() -> bool {
    let asked = ASKED.lock().unwrap().map(|at| at.elapsed());
    is_screen_on() && is_on_for_itself(asked, input::idle()) && is_unlocked()
}

/// Whether somebody has touched this device since another one has asked for its screen. Turning it
/// on for that looks like input, too, so it takes a bit more.
fn is_on_for_itself(asked: Option<Duration>, idle: Duration) -> bool {
    idle < PRESENT && asked.is_none_or(|asked| asked > idle + Duration::from_secs(1))
}

/// If the system does not tell, it may be locked.
pub(super) fn is_unlocked() -> bool {
    let (mut info, mut size) = (null_mut(), 0);
    let (session, what) = (WTS_CURRENT_SESSION, WTSSessionInfoEx);
    unsafe {
        if WTSQuerySessionInformationW(null_mut(), session, what, &mut info, &mut size) == 0 {
            return false;
        }
        let is_complete = size as usize >= size_of::<WTSINFOEXW>();
        let is_unlocked = is_complete && {
            let info = info.cast::<WTSINFOEXW>().read_unaligned();
            let state = info.Data.WTSInfoExLevel1;
            info.Level == 1
                && state.SessionState == WTSActive
                && state.SessionFlags as u32 == WTS_SESSIONSTATE_UNLOCK
        };
        WTSFreeMemory(info.cast());
        is_unlocked
    }
}

/// Whether the monitors of this device are on, also if they are about to turn off.
pub(super) fn is_screen_on() -> bool {
    display() != Display::Off
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum Display {
    Off,
    On,
    /// About to turn off. There may not be any pictures of it any more.
    Dimmed,
}

/// As far as the system has told. The first answer is only a guess.
fn display() -> Display {
    static STATE: AtomicU8 = AtomicU8::new(1);
    static ASK: Once = Once::new();
    unsafe extern "system" fn told(_: *const c_void, kind: u32, setting: *const c_void) -> u32 {
        if kind == PBT_POWERSETTINGCHANGE && !setting.is_null() {
            let state = unsafe { (*setting.cast::<POWERBROADCAST_SETTING>()).Data[0] };
            STATE.store(state, Relaxed);
        }
        0
    }
    // It tells right away how it is, and then whenever that changes.
    ASK.call_once(|| unsafe {
        let mut recipient = DEVICE_NOTIFY_SUBSCRIBE_PARAMETERS {
            Callback: Some(told),
            Context: null_mut(),
        };
        let (mut handle, recipient) = (null_mut(), (&raw mut recipient).cast());
        let (what, how) = (&GUID_CONSOLE_DISPLAY_STATE, DEVICE_NOTIFY_CALLBACK);
        let error = PowerSettingRegisterNotification(what, how, recipient, &mut handle);
        if error != 0 {
            log!("the system does not tell whether the screen is on: {error}");
        }
    });
    match STATE.load(Relaxed) {
        0 => Display::Off,
        1 => Display::On,
        _ => Display::Dimmed,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use windows_sys::Win32::System::Power::{CallNtPowerInformation, SystemExecutionState};

    #[test]
    fn devices_do_not_keep_each_other_on() {
        let of = |asked: Option<u64>, idle| {
            is_on_for_itself(asked.map(Duration::from_secs), Duration::from_secs(idle))
        };
        assert!(of(None, 3000), "somebody may be watching a film");
        assert!(!of(None, 3600), "nobody is there any more");
        assert!(!of(Some(10), 3600), "only the other device is used");
        assert!(!of(Some(10), 10), "this has only turned the screen on");
        assert!(of(Some(10), 2), "somebody is here, too");
        assert!(
            of(Some(3600), 1800),
            "and the other device is not used any more"
        );
    }

    #[test]
    fn the_system_knows_that_it_has_to_stay_awake() {
        stay_awake();
        stay_awake();
        let start = Instant::now();
        loop {
            let mut state = 0u32;
            let (out, size) = ((&raw mut state).cast(), size_of::<u32>() as u32);
            let status =
                unsafe { CallNtPowerInformation(SystemExecutionState, null_mut(), 0, out, size) };
            assert_eq!(status, 0);
            let both = ES_DISPLAY_REQUIRED | ES_SYSTEM_REQUIRED;
            if state & both == both {
                break;
            }
            assert!(start.elapsed() < Duration::from_secs(5), "{state:x}");
            thread::sleep(Duration::from_millis(5));
        }
    }
}
