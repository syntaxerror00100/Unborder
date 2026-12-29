//! Keeps this device awake while it is used together with others.

use super::{input, lock};
use crate::{lock::Session, log};
use std::{
    ffi::c_void,
    io,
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
            ES_SYSTEM_REQUIRED, EXECUTION_STATE, GetSystemPowerStatus, POWERBROADCAST_SETTING,
            PowerSettingRegisterNotification, SYSTEM_POWER_STATUS, SetThreadExecutionState,
        },
        SystemServices::GUID_CONSOLE_DISPLAY_STATE,
    },
    UI::WindowsAndMessaging::{DEVICE_NOTIFY_CALLBACK, PBT_POWERSETTINGCHANGE},
};

const STAY: Duration = Duration::from_secs(60);
/// Somebody who has not touched this device for so long may have left without locking it, even if
/// its screen is still on. Some never turn off.
const PRESENT: Duration = Duration::from_secs(60 * 60);
/// A locked computer stays awake for others for so long at most.
const REACHABLE: Duration = Duration::from_secs(4 * 60 * 60);
/// So often it looks whether it still has to.
const LOOK: Duration = Duration::from_secs(30);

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

/// What one call of `stay_reachable` wants.
struct Wish {
    since: Instant,
    is_wanted: Box<dyn Fn() -> bool + Send>,
}

/// For the thread of `stay_reachable`. `None` if there is none, and `Some(None)` if there is nothing
/// new for it.
type Inbox = Mutex<Option<Option<Wish>>>;

/// Keeps the computer awake, so that others can reach it, but lets the screen turn off. It does so
/// while it is plugged in, `is_wanted` says so and four hours have not passed. A later call takes
/// the place of this one, and the four hours start again.
pub(super) fn stay_reachable(is_wanted: impl Fn() -> bool + Send + 'static) {
    static INBOX: Inbox = Mutex::new(None);
    let wish = Wish {
        since: Instant::now(),
        is_wanted: Box::new(is_wanted),
    };
    hand_over(&INBOX, wish, |mut wish| {
        let hold = move || {
            while let Some(state) = look(&INBOX, &mut wish, Instant::now(), is_plugged_in()) {
                // This belongs to the thread that asks for it.
                unsafe { SetThreadExecutionState(state) };
                thread::sleep(LOOK);
            }
            unsafe { SetThreadExecutionState(ES_CONTINUOUS) };
        };
        let thread = thread::Builder::new().name("stay-reachable".into());
        thread.spawn(hold).map(drop)
    });
}

/// Gives the wish to the thread that is there, or has one started with it.
fn hand_over(inbox: &Inbox, wish: Wish, start: impl FnOnce(Wish) -> io::Result<()>) {
    let mut inbox = inbox.lock().unwrap();
    // The thread of a lock can be held up, and call this after the one of the next lock has. Asking
    // takes the lock of the client, which is never held during a call to `stay_reachable`.
    if !(wish.is_wanted)() {
        return;
    }
    if let Some(new) = inbox.as_mut() {
        *new = Some(wish);
        return;
    }
    match start(wish) {
        Ok(()) => *inbox = Some(None),
        Err(e) => log!("starting a thread: {e}"),
    }
}

/// What the thread asks the system for until it looks again, or `None` if it has to end.
fn look(
    inbox: &Inbox,
    wish: &mut Wish,
    now: Instant,
    is_plugged_in: bool,
) -> Option<EXECUTION_STATE> {
    loop {
        if let Some(new) = inbox.lock().unwrap().as_mut().and_then(Option::take) {
            *wish = new;
        }
        let locked_for = now.saturating_duration_since(wish.since);
        let is_wanted = (wish.is_wanted)();
        if is_reachable(locked_for, is_wanted, is_plugged_in) {
            return Some(ES_CONTINUOUS | ES_SYSTEM_REQUIRED);
        }
        // Only the power is missing.
        if is_reachable(locked_for, is_wanted, true) {
            return Some(ES_CONTINUOUS);
        }
        // Unless another wish has come in the meantime, this is the end.
        if inbox.lock().unwrap().take_if(|new| new.is_none()).is_some() {
            return None;
        }
    }
}

fn is_reachable(locked_for: Duration, is_wanted: bool, is_plugged_in: bool) -> bool {
    is_wanted && is_plugged_in && locked_for < REACHABLE
}

/// Only if the system says so for certain. A wrong guess would empty the battery.
fn is_plugged_in() -> bool {
    let mut status = SYSTEM_POWER_STATUS::default();
    unsafe { GetSystemPowerStatus(&mut status) != 0 && status.ACLineStatus == 1 }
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
    lock::own_session() == Session::Unlocked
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
    use std::{io::ErrorKind, sync::atomic::AtomicBool};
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
    fn a_locked_computer_stays_reachable_for_four_hours() {
        let after = |minutes: u64| Duration::from_secs(minutes * 60);
        assert!(is_reachable(after(0), true, true));
        assert!(is_reachable(after(3 * 60 + 59), true, true));
        assert!(!is_reachable(after(4 * 60), true, true));
        assert!(!is_reachable(after(0), true, false), "on battery");
        assert!(!is_reachable(after(0), false, true), "not wanted");
    }

    const HOUR: Duration = Duration::from_secs(60 * 60);
    const AWAKE: Option<EXECUTION_STATE> = Some(ES_CONTINUOUS | ES_SYSTEM_REQUIRED);
    /// The thread goes on, but does not keep the computer awake.
    const WAITS: Option<EXECUTION_STATE> = Some(ES_CONTINUOUS);

    fn wish(since: Instant, is_wanted: impl Fn() -> bool + Send + 'static) -> Wish {
        let is_wanted = Box::new(is_wanted);
        Wish { since, is_wanted }
    }

    /// What the thread that has to be started for this gets.
    #[track_caller]
    fn with_thread(inbox: &Inbox, first: Wish) -> Wish {
        let mut got = None;
        hand_over(inbox, first, |wish| {
            got = Some(wish);
            Ok(())
        });
        got.expect("no thread was started")
    }

    #[test]
    fn the_thread_waits_for_power_and_ends_when_it_is_over() {
        static IS_LOCKED: AtomicBool = AtomicBool::new(true);
        let (inbox, start) = (Inbox::default(), Instant::now());
        let is_locked = || IS_LOCKED.load(Relaxed);
        let mut current = with_thread(&inbox, wish(start, is_locked));
        let mut after =
            |hours, is_plugged_in| look(&inbox, &mut current, start + hours * HOUR, is_plugged_in);
        assert_eq!(after(0, true), AWAKE);
        assert_eq!(after(1, false), WAITS);
        assert_eq!(after(2, true), AWAKE);
        assert_eq!(after(4, false), None, "there is nothing left to wait for");

        // Being unlocked ends it, too, also while it waits.
        let mut current = with_thread(&inbox, wish(start, is_locked));
        assert_eq!(look(&inbox, &mut current, start, false), WAITS);
        IS_LOCKED.store(false, Relaxed);
        assert_eq!(look(&inbox, &mut current, start, false), None);
    }

    #[test]
    fn the_next_lock_takes_over_the_thread_and_its_time_starts_again() {
        static IS_FIRST_LOCKED: AtomicBool = AtomicBool::new(true);
        let (inbox, start) = (Inbox::default(), Instant::now());
        let first = wish(start, || IS_FIRST_LOCKED.load(Relaxed));
        let mut current = with_thread(&inbox, first);
        IS_FIRST_LOCKED.store(false, Relaxed);
        let second = wish(start + 3 * HOUR, || true);
        hand_over(&inbox, second, |_| panic!("a second thread"));
        assert_eq!(look(&inbox, &mut current, start + 6 * HOUR, true), AWAKE);
        assert_eq!(look(&inbox, &mut current, start + 7 * HOUR, true), None);
        // Now there is none, so the lock after that needs a new one.
        with_thread(&inbox, wish(start + 8 * HOUR, || true));
    }

    /// The next lock comes while the thread asks about the one before.
    #[test]
    fn a_wish_that_comes_just_before_the_end_is_not_lost() {
        static INBOX: Inbox = Mutex::new(None);
        let start = Instant::now();
        with_thread(&INBOX, wish(start, || true));
        let mut current = wish(start, move || {
            assert!(INBOX.try_lock().is_ok(), "it would wait for itself");
            hand_over(&INBOX, wish(start, || true), |_| panic!("a second thread"));
            false
        });
        assert_eq!(look(&INBOX, &mut current, start, true), AWAKE);
    }

    /// The thread of a lock can be held up for so long that the next one has asked first.
    #[test]
    fn a_wish_that_comes_too_late_changes_nothing() {
        let (inbox, start) = (Inbox::default(), Instant::now());
        hand_over(&inbox, wish(start, || false), |_| panic!("nobody wants it"));
        let mut current = with_thread(&inbox, wish(start, || true));
        let next = wish(start + HOUR, || true);
        hand_over(&inbox, next, |_| panic!("a second thread"));
        let late = wish(start, || false);
        hand_over(&inbox, late, |_| panic!("a second thread"));
        assert_eq!(look(&inbox, &mut current, start + 4 * HOUR, true), AWAKE);
    }

    #[test]
    fn a_thread_that_did_not_start_can_start_at_the_next_lock() {
        let (inbox, start) = (Inbox::default(), Instant::now());
        let no_thread = |_| Err(ErrorKind::OutOfMemory.into());
        hand_over(&inbox, wish(start, || true), no_thread);
        with_thread(&inbox, wish(start, || true));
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
