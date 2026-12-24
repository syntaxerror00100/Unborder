//! Keeps this device awake while it is used together with others.

use super::input;
use crate::log;
use std::{
    ffi::c_void,
    ptr::null_mut,
    sync::{
        Mutex, Once,
        atomic::{AtomicBool, Ordering::Relaxed},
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
        SystemServices::GUID_CONSOLE_DISPLAY_STATE,
    },
    UI::WindowsAndMessaging::{DEVICE_NOTIFY_CALLBACK, PBT_POWERSETTINGCHANGE},
};

const STAY: Duration = Duration::from_secs(60);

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

/// Turns the screen on if it is off. Staying awake is not enough for that, but input is.
pub(super) fn wake_screen() {
    if !is_screen_on() {
        input::nudge();
    }
}

/// Whether the monitors of this device are on, as far as the system has told. The first answer is
/// only a guess.
pub(super) fn is_screen_on() -> bool {
    static IS_ON: AtomicBool = AtomicBool::new(true);
    static ASK: Once = Once::new();
    unsafe extern "system" fn told(_: *const c_void, kind: u32, setting: *const c_void) -> u32 {
        if kind == PBT_POWERSETTINGCHANGE && !setting.is_null() {
            // Off, on or dimmed.
            let state = unsafe { (*setting.cast::<POWERBROADCAST_SETTING>()).Data[0] };
            IS_ON.store(state != 0, Relaxed);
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
    IS_ON.load(Relaxed)
}

#[cfg(test)]
mod tests {
    use super::*;
    use windows_sys::Win32::System::Power::{CallNtPowerInformation, SystemExecutionState};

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
