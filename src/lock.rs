//! The rules for input from other devices while this computer is locked: where it goes, and what
//! may be pressed on the lock screen. Nothing here calls the system.
//!
//! PINs pass through here. So no type that holds what is typed has `Debug`.

use crate::proto::{Button, Input, Key};
use std::{
    sync::mpsc::Sender,
    time::{Duration, Instant},
};

/// Whether the session is locked, as far as the system tells.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Session {
    Locked,
    Unlocked,
    Unknown,
}

/// What can be held down.
#[derive(Clone, Copy, PartialEq)]
enum Held {
    Button(Button),
    Key(Key),
}

impl Held {
    fn release(self) -> Input {
        match self {
            Self::Button(button) => Input::Button {
                button,
                down: false,
            },
            Self::Key(key) => Input::Key { key, down: false },
        }
    }

    fn is_modifier(self) -> bool {
        matches!(self, Self::Key(key) if is_modifier(key))
    }

    fn is_windows(self) -> bool {
        matches!(self, Self::Key(key) if is_windows(key))
    }
}

/// What this presses or lets go of, and which of the two.
fn held(input: Input) -> Option<(Held, bool)> {
    match input {
        Input::Button { button, down } => Some((Held::Button(button), down)),
        Input::Key { key, down } => Some((Held::Key(key), down)),
        Input::Move { .. } | Input::Wheel { .. } => None,
    }
}

// ---------------------------------------------------------------------------------------
// The background process

/// Somebody who is still typing a PIN does not pause for longer than this. Windows takes many of
/// them without Enter, and the Enter that follows must not press anything.
const KEY_REST: Duration = Duration::from_secs(2);
/// A click that was meant for the lock screen comes sooner than this after a face has unlocked.
const CLICK_REST: Duration = Duration::from_secs(1);
/// The message that the computer is locked comes sooner than this after it has locked.
const LOCK_NEWS: Duration = Duration::from_secs(2);

#[derive(Clone, Copy, PartialEq)]
enum State {
    Unlocked,
    Locked,
    /// Not locked any more, but the user has not rested yet.
    Resting {
        since: Instant,
        last_key: Instant,
    },
}

/// Where a press has gone.
#[derive(Clone, Copy, PartialEq)]
enum Place {
    Desktop,
    Helper,
    Nowhere,
}

/// What another device is holding down. It is also kept if it went nowhere, so that neither a
/// repeat nor letting go of it ever gets to the desktop.
struct Press {
    what: Held,
    /// It is down on the desktop.
    here: bool,
    /// The helper that there is now has it.
    there: bool,
    /// The L of Windows + L, so the computer locks because of it.
    locks: bool,
}

/// Where input from other devices goes. In the background process.
pub struct Hands {
    state: State,
    helper: Option<Sender<Input>>,
    pressed: Vec<Press>,
    /// Let go of before the user has rested, and down on the desktop until then. That this has got
    /// through is not certain: the helper may end, and the system may say too early that the
    /// computer is unlocked. So it is sent again and again. Nothing is owed while unlocked.
    owed: Vec<Input>,
    /// Modifiers, the left button and the L of Windows + L that were just let go of on the desktop
    /// while unlocked, and when. The computer may have been locked by then, and the desktop may not
    /// have got it.
    ///
    /// Nothing else, because this is sent again. Letting go of the right button once more can open
    /// a menu, and a digit may have been typed after the lock, but before the message about it.
    released: Vec<(Held, Instant)>,
}

impl Default for Hands {
    fn default() -> Self {
        Self::new()
    }
}

impl Hands {
    /// Of a computer that is not locked.
    pub const fn new() -> Self {
        Self {
            state: State::Unlocked,
            helper: None,
            pressed: Vec::new(),
            owed: Vec::new(),
            released: Vec::new(),
        }
    }

    /// `session` is asked at most once for each input, and only from locking until the user has
    /// rested.
    pub fn put(
        &mut self,
        input: Input,
        session: impl FnOnce() -> Session,
        now: Instant,
        here: impl Fn(Input),
    ) {
        let is_move = matches!(input, Input::Move { .. });
        // Moving always works. For the rest, the message about unlocking may still be on its way.
        if !is_move && self.state != State::Unlocked {
            self.set_session(session(), now, &here);
        }
        match held(input) {
            Some((what, true)) => self.press(what, input, now, here),
            Some((what, false)) => self.let_go_of(what, input, now, here),
            None if is_move => {
                if !(self.state == State::Locked && self.give(input)) {
                    here(input);
                }
            }
            None => {
                self.forward(input, now, here);
            }
        }
    }

    pub fn set_session(&mut self, session: Session, now: Instant, here: impl Fn(Input)) {
        match session {
            Session::Locked => {
                // There is only something if it was unlocked until now.
                for (what, at) in std::mem::take(&mut self.released) {
                    let is_down_again = self.pressed.iter().any(|p| p.what == what && p.here);
                    if now.duration_since(at) <= LOCK_NEWS && !is_down_again {
                        self.owed.push(what.release());
                        self.give(what.release());
                    }
                }
                self.state = State::Locked;
            }
            Session::Unlocked => {
                if self.state == State::Locked {
                    self.state = State::Resting {
                        since: now,
                        last_key: now,
                    };
                }
                self.owed.iter().copied().for_each(here);
            }
            Session::Unknown => {}
        }
    }

    /// Nobody can use the lock screen from another device. So until the next lock, everything is as
    /// if this one had never been, and the user does not have to rest after it.
    pub fn forget_lock(&mut self, here: impl Fn(Input)) {
        let before = std::mem::take(self);
        before.owed.into_iter().for_each(here);
    }

    /// `None` if the helper is gone.
    pub fn set_helper(&mut self, helper: Option<Sender<Input>>) {
        self.helper = helper;
        for press in &mut self.pressed {
            press.there = false;
        }
        for &input in &self.owed {
            self.give(input);
        }
    }

    /// False if there is no helper that takes it. One that is gone takes nothing any more.
    fn give(&self, input: Input) -> bool {
        self.helper.as_ref().is_some_and(|h| h.send(input).is_ok())
    }

    /// Sends a press or a turn of the wheel where it belongs now.
    fn forward(&mut self, input: Input, now: Instant, here: impl Fn(Input)) -> Place {
        if self.state == State::Locked {
            return if self.give(input) {
                Place::Helper
            } else {
                Place::Nowhere
            };
        }
        if let State::Resting { since, last_key } = &mut self.state {
            if matches!(input, Input::Key { .. }) {
                if now.duration_since(*last_key) < KEY_REST {
                    *last_key = now;
                    return Place::Nowhere;
                }
            } else if now.duration_since(*since) < CLICK_REST {
                return Place::Nowhere;
            }
            self.state = State::Unlocked;
            self.owed.clear();
        }
        here(input);
        Place::Desktop
    }

    fn press(&mut self, what: Held, input: Input, now: Instant, here: impl Fn(Input)) {
        let at = self.pressed.iter().position(|press| press.what == what);
        let is_left_out = at.is_some_and(|i| match self.state {
            // A repeat of what is held since before the lock. The helper would take it for one
            // that was pressed on the lock screen, and not let go of it.
            State::Locked => self.pressed[i].here,
            // A repeat of what the desktop has not seen going down, maybe a digit of a PIN.
            _ => !self.pressed[i].here,
        });
        let place = if is_left_out {
            // Somebody who holds a key down has not rested.
            if let (State::Resting { last_key, .. }, Input::Key { .. }) = (&mut self.state, input) {
                *last_key = now;
            }
            Place::Nowhere
        } else {
            self.forward(input, now, here)
        };
        let at = at.unwrap_or_else(|| {
            let is_l = matches!(what, Held::Key(key) if key.vk == 0x4C);
            let locks = is_l && self.pressed.iter().any(|p| p.here && p.what.is_windows());
            self.pressed.push(Press {
                what,
                here: false,
                there: false,
                locks,
            });
            self.pressed.len() - 1
        });
        self.pressed[at].here |= place == Place::Desktop;
        self.pressed[at].there |= place == Place::Helper;
    }

    /// Letting go goes where the press went.
    fn let_go_of(&mut self, what: Held, input: Input, now: Instant, here: impl Fn(Input)) {
        let Some(at) = self.pressed.iter().position(|press| press.what == what) else {
            // Nothing is known about it. While it may belong to a PIN, it goes nowhere.
            if self.state == State::Unlocked {
                here(input);
            }
            return;
        };
        let press = self.pressed.swap_remove(at);
        let is_locked = self.state == State::Locked;
        // What was pressed on the desktop can be let go of on the lock screen, too.
        if press.there || press.here && is_locked {
            self.give(input);
        }
        if press.here {
            if self.state != State::Unlocked {
                self.owed.push(input);
            } else if what.is_modifier() || what == Held::Button(Button::Left) || press.locks {
                // Only the latest time of each, and only for a while, so that this never grows.
                self.released
                    .retain(|&(other, at)| other != what && now.duration_since(at) <= LOCK_NEWS);
                self.released.push((what, now));
            }
            if !is_locked {
                here(input);
            }
        }
    }
}

// ---------------------------------------------------------------------------------------
// The helper

/// What the helper sees. `None` for a program that is neither of the two, or not in the Windows
/// folder.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Program {
    LogonUi,
    LockApp,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Desk {
    /// `Default`
    User,
    /// `Winlogon`
    SignIn,
    Other,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Sight {
    pub desk: Desk,
    /// The program of the window in front.
    pub front: Option<Program>,
    /// The program of the window below the pointer.
    pub below: Option<Program>,
}

impl Sight {
    /// The program that keys may go to. Each of the two only counts on its own desktop.
    fn target(self) -> Option<Program> {
        match (self.desk, self.front) {
            (Desk::SignIn, Some(Program::LogonUi)) | (Desk::User, Some(Program::LockApp)) => {
                self.front
            }
            _ => None,
        }
    }

    /// A button or the wheel goes to the window below the pointer, so that has to be it, too.
    fn takes_mouse(self) -> bool {
        self.target().is_some() && self.below == self.target()
    }

    /// Whether others may see it. That is only the field for the PIN: a permission prompt is on the
    /// same desktop.
    pub fn may_show(self) -> bool {
        self.desk == Desk::SignIn && self.front == Some(Program::LogonUi)
    }
}

/// `Tap` is down and up in one step. No `Debug`, because it could tell what is typed.
#[derive(Clone, Copy, PartialEq)]
pub enum Act {
    Do(Input),
    Tap(Key),
    Skip,
}

/// What opens the field for the PIN.
pub const SPACE: Key = Key {
    vk: 0x20,
    scan: 0x39,
    extended: false,
};

/// Shift, Ctrl, Alt and Windows, also the left and right ones.
fn is_modifier(key: Key) -> bool {
    is_windows(key) || matches!(key.vk, 0x10..=0x12 | 0xA0..=0xA5)
}

fn is_windows(key: Key) -> bool {
    matches!(key.vk, 0x5B | 0x5C)
}

/// What the helper has made of something that the user is holding down.
#[derive(Clone, Copy, PartialEq)]
enum Finger {
    /// A modifier or a button that it holds down, too.
    Down,
    /// Tapped or left out. There is nothing to let go of.
    Done,
    /// It has opened the field. It does nothing more until it is let go of.
    Opened,
}

/// What the helper has pressed.
#[derive(Default)]
pub struct Fingers {
    pressed: Vec<(Held, Finger)>,
}

impl Fingers {
    /// This input, and before a key also Shift, Ctrl and Alt if they are held but were left out, as
    /// on the clock. Otherwise the key would arrive without them. Each of them is like a repeat, so
    /// it needs an `act` of its own, and may be left out again.
    pub fn with_left_out(&self, input: Input) -> Vec<Input> {
        let mut inputs = Vec::new();
        if let Input::Key { key, down: true } = input
            && !is_modifier(key)
            && !self.pressed.contains(&(Held::Key(key), Finger::Opened))
        {
            inputs.extend(self.pressed.iter().filter_map(|&held| match held {
                (Held::Key(key), Finger::Done) if is_modifier(key) && !is_windows(key) => {
                    Some(Input::Key { key, down: true })
                }
                _ => None,
            }));
        }
        inputs.push(input);
        inputs
    }

    /// `is_locked` is asked last, right before pressing.
    pub fn act(
        &mut self,
        input: Input,
        sight: impl FnOnce() -> Sight,
        is_locked: impl FnOnce() -> bool,
    ) -> Act {
        match held(input) {
            Some((what, true)) => self.press(what, input, sight, is_locked),
            Some((what, false)) => self.let_go_of(what, input),
            None => {
                // Moving the pointer does nothing by itself.
                let is_allowed = matches!(input, Input::Move { .. }) || sight().takes_mouse();
                if is_allowed && is_locked() {
                    Act::Do(input)
                } else {
                    Act::Skip
                }
            }
        }
    }

    /// The modifiers and buttons that are still down, as input that lets go of them.
    pub fn let_go(&mut self) -> Vec<Input> {
        let down = self
            .pressed
            .extract_if(.., |(_, finger)| *finger == Finger::Down);
        down.map(|(what, _)| what.release()).collect()
    }

    fn press(
        &mut self,
        what: Held,
        input: Input,
        sight: impl FnOnce() -> Sight,
        is_locked: impl FnOnce() -> bool,
    ) -> Act {
        let at = self.pressed.iter().position(|(other, _)| *other == what);
        if at.is_some_and(|i| self.pressed[i].1 == Finger::Opened) {
            return Act::Skip;
        }
        let sight = sight();
        let target = sight.target();
        let mut act = match what {
            Held::Button(_) if sight.takes_mouse() => Act::Do(input),
            Held::Button(_) => Act::Skip,
            Held::Key(key) => match target {
                Some(Program::LogonUi) if is_modifier(key) => Act::Do(input),
                Some(Program::LogonUi) => Act::Tap(key),
                // Other programs of the user can see each key here. So nothing that could be
                // part of a PIN is pressed.
                Some(Program::LockApp) if !is_modifier(key) => Act::Tap(SPACE),
                _ => Act::Skip,
            },
        };
        if act != Act::Skip && !is_locked() {
            act = Act::Skip;
        }
        let finger = match act {
            Act::Do(_) => Finger::Down,
            Act::Tap(_) if target == Some(Program::LockApp) => Finger::Opened,
            _ => Finger::Done,
        };
        match at {
            // What it holds down stays down, whatever becomes of a repeat.
            Some(i) if self.pressed[i].1 == Finger::Down => {}
            Some(i) => self.pressed[i].1 = finger,
            None => self.pressed.push((what, finger)),
        }
        act
    }

    /// Letting go presses nothing, so this does not ask whether it is locked.
    fn let_go_of(&mut self, what: Held, input: Input) -> Act {
        let at = self.pressed.iter().position(|(other, _)| *other == what);
        match at.map(|i| self.pressed.swap_remove(i).1) {
            Some(Finger::Done | Finger::Opened) => Act::Skip,
            // It holds it down, or it was pressed before the computer was locked and could stay
            // down otherwise.
            Some(Finger::Down) | None => Act::Do(input),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        cell::{Cell, RefCell},
        sync::mpsc::{Receiver, channel},
        time::Duration,
    };

    const WIN: u16 = 0x5B;
    const L: u16 = 0x4C;
    const A: u16 = 0x41;
    const FIVE: u16 = 0x35;
    const ONE: u16 = 0x31;
    const SHIFT: u16 = 0x10;
    const CTRL: u16 = 0x11;
    /// Shift, Ctrl, Alt and Windows: generic, left and right.
    const MODIFIERS: [u16; 11] = [
        0x10, 0xA0, 0xA1, 0x11, 0xA2, 0xA3, 0x12, 0xA4, 0xA5, 0x5B, 0x5C,
    ];

    const MOVE: Input = Input::Move { x: 3, y: 4 };
    const WHEEL: Input = Input::Wheel { dx: 0, dy: 120 };
    const CLICK: Input = Input::Button {
        button: Button::Left,
        down: true,
    };
    const UNCLICK: Input = Input::Button {
        button: Button::Left,
        down: false,
    };

    const fn a_key(vk: u16) -> Key {
        Key {
            vk,
            scan: vk,
            extended: false,
        }
    }

    const fn down(vk: u16) -> Input {
        Input::Key {
            key: a_key(vk),
            down: true,
        }
    }

    const fn up(vk: u16) -> Input {
        Input::Key {
            key: a_key(vk),
            down: false,
        }
    }

    // ----------------------------------------------------------------------------------
    // Hands

    /// `Hands` with a list for what gets to the desktop.
    struct Computer {
        hands: Hands,
        desktop: RefCell<Vec<Input>>,
        start: Instant,
    }

    impl Computer {
        fn new() -> Self {
            Self {
                hands: Hands::new(),
                desktop: RefCell::default(),
                start: Instant::now(),
            }
        }

        fn at(&self, ms: u64) -> Instant {
            self.start + Duration::from_millis(ms)
        }

        /// What the system would answer is `session`.
        fn put(&mut self, ms: u64, session: Session, input: Input) {
            let now = self.at(ms);
            let here = |input| self.desktop.borrow_mut().push(input);
            self.hands.put(input, || session, now, here);
        }

        /// The system must not be asked.
        fn put_unasked(&mut self, ms: u64, input: Input) {
            let now = self.at(ms);
            let here = |input| self.desktop.borrow_mut().push(input);
            self.hands.put(input, || panic!("asked"), now, here);
        }

        fn set_session(&mut self, ms: u64, session: Session) {
            let now = self.at(ms);
            let here = |input| self.desktop.borrow_mut().push(input);
            self.hands.set_session(session, now, here);
        }

        fn forget_lock(&mut self) {
            let here = |input| self.desktop.borrow_mut().push(input);
            self.hands.forget_lock(here);
        }

        fn helper(&mut self) -> Receiver<Input> {
            let (sender, receiver) = channel();
            self.hands.set_helper(Some(sender));
            receiver
        }

        /// What has got to the desktop since the last time.
        fn here(&self) -> Vec<Input> {
            self.desktop.take()
        }
    }

    fn got(helper: &Receiver<Input>) -> Vec<Input> {
        helper.try_iter().collect()
    }

    /// The last one lets go of something that was never seen going down.
    const EVERYTHING: [Input; 7] = [down(A), CLICK, WHEEL, MOVE, up(A), UNCLICK, up(FIVE)];

    #[test]
    fn everything_is_pressed_here_while_unlocked() {
        let mut computer = Computer::new();
        computer.set_session(0, Session::Unlocked);
        for input in EVERYTHING {
            computer.put(0, Session::Unlocked, input);
        }
        assert_eq!(computer.here(), EVERYTHING);
    }

    #[test]
    fn it_asks_nothing_while_unlocked() {
        let mut computer = Computer::new();
        for input in EVERYTHING {
            computer.put_unasked(0, input);
        }
        assert_eq!(computer.here(), EVERYTHING);
    }

    #[test]
    fn a_lock_sends_everything_to_the_helper() {
        let mut computer = Computer::new();
        computer.set_session(0, Session::Locked);
        let helper = computer.helper();
        let sent = [down(A), CLICK, WHEEL, MOVE, up(A), UNCLICK];
        for input in sent {
            computer.put(0, Session::Locked, input);
        }
        assert_eq!(got(&helper), sent);
        assert_eq!(computer.here(), []);
    }

    #[test]
    fn without_a_helper_nothing_is_pressed() {
        for is_dropped in [false, true] {
            let mut computer = Computer::new();
            computer.set_session(0, Session::Locked);
            let helper = computer.helper();
            if is_dropped {
                drop(helper);
            } else {
                computer.hands.set_helper(None);
            }
            for input in [down(A), CLICK, WHEEL, MOVE, up(A), UNCLICK] {
                computer.put(0, Session::Locked, input);
            }
            assert_eq!(computer.here(), [MOVE]);
        }
    }

    #[test]
    fn the_rest_of_a_pin_goes_nowhere() {
        let mut computer = Computer::new();
        computer.set_session(0, Session::Locked);
        for ms in [10_000, 11_900, 13_800] {
            computer.put(ms, Session::Unlocked, down(ONE));
            computer.put(ms, Session::Unlocked, up(ONE));
        }
        assert_eq!(computer.here(), []);
        computer.put(15_900, Session::Unlocked, down(A));
        computer.put_unasked(15_900, up(A));
        assert_eq!(computer.here(), [down(A), up(A)]);
    }

    #[test]
    fn it_starts_when_the_helper_is_gone_first() {
        let mut computer = Computer::new();
        computer.set_session(0, Session::Locked);
        let helper = computer.helper();
        computer.hands.set_helper(None);
        computer.put(100, Session::Locked, down(ONE));
        computer.put(150, Session::Locked, up(ONE));
        computer.put(200, Session::Locked, down(FIVE));
        computer.put(300, Session::Unlocked, up(FIVE));
        computer.put(400, Session::Unlocked, down(ONE));
        computer.put(450, Session::Unlocked, up(ONE));
        assert_eq!(computer.here(), []);
        assert_eq!(got(&helper), []);
    }

    #[test]
    fn clicks_end_it_after_a_second() {
        let mut computer = Computer::new();
        computer.set_session(0, Session::Locked);
        computer.set_session(10_000, Session::Unlocked);
        for input in [CLICK, UNCLICK, WHEEL] {
            computer.put(10_900, Session::Unlocked, input);
        }
        assert_eq!(computer.here(), []);
        computer.put(11_100, Session::Unlocked, CLICK);
        computer.put_unasked(11_100, down(A));
        assert_eq!(computer.here(), [CLICK, down(A)]);

        // The wheel is like a click.
        computer.set_session(20_000, Session::Locked);
        computer.set_session(30_000, Session::Unlocked);
        computer.put(31_100, Session::Unlocked, WHEEL);
        computer.put_unasked(31_100, down(L));
        assert_eq!(computer.here(), [WHEEL, down(L)]);
    }

    #[test]
    fn moving_does_not_end_it() {
        let mut computer = Computer::new();
        computer.set_session(0, Session::Locked);
        // The helper has not ended yet.
        let helper = computer.helper();
        computer.set_session(10_000, Session::Unlocked);
        computer.put_unasked(11_500, MOVE);
        assert_eq!(computer.here(), [MOVE]);
        computer.put(11_600, Session::Unlocked, down(ONE));
        assert_eq!(computer.here(), []);
        assert_eq!(got(&helper), []);
    }

    #[test]
    fn the_last_digit_comes_up_unseen() {
        for has_helper in [true, false] {
            // The user rests before letting go, or not.
            for let_go_at in [200, 10_000] {
                let mut computer = Computer::new();
                computer.set_session(0, Session::Locked);
                let helper = has_helper.then(|| computer.helper());
                computer.put(0, Session::Locked, down(FIVE));
                computer.hands.set_helper(None);
                computer.set_session(100, Session::Unlocked);
                if let_go_at > 2000 {
                    computer.put(let_go_at, Session::Unlocked, down(A));
                    assert_eq!(computer.here(), [down(A)]);
                }
                computer.put(let_go_at, Session::Unlocked, up(FIVE));
                assert_eq!(computer.here(), []);
                assert_eq!(helper.map(|h| got(&h).len()), has_helper.then_some(1));
            }
        }
    }

    /// While the helper is still there, it is the one that hears of letting go.
    #[test]
    fn what_the_helper_holds_is_let_go_of_there() {
        let mut computer = Computer::new();
        computer.set_session(0, Session::Locked);
        let helper = computer.helper();
        computer.put(0, Session::Locked, down(SHIFT));
        computer.put(100, Session::Unlocked, up(SHIFT));
        assert_eq!(got(&helper), [down(SHIFT), up(SHIFT)]);
        assert_eq!(computer.here(), []);
    }

    #[test]
    fn windows_and_l_do_not_stay_down() {
        let pressed = || {
            let mut computer = Computer::new();
            computer.put_unasked(0, down(WIN));
            computer.put_unasked(0, down(L));
            assert_eq!(computer.here(), [down(WIN), down(L)]);
            computer.set_session(10, Session::Locked);
            computer
        };
        let let_go = |computer: &mut Computer| {
            computer.put(20, Session::Locked, up(L));
            computer.put(20, Session::Locked, up(WIN));
        };

        let mut computer = pressed();
        let helper = computer.helper();
        let_go(&mut computer);
        assert_eq!(got(&helper), [up(L), up(WIN)]);
        assert_eq!(computer.here(), []);
        // The helper may have ended before it could press them.
        computer.set_session(30, Session::Unlocked);
        assert_eq!(computer.here(), [up(L), up(WIN)]);

        // The next helper gets them, also if it was not known that the last one is gone.
        for is_dropped in [false, true] {
            let mut computer = pressed();
            if is_dropped {
                drop(computer.helper());
            }
            let_go(&mut computer);
            assert_eq!(computer.here(), []);
            let helper = computer.helper();
            assert_eq!(got(&helper), [up(L), up(WIN)]);
            computer.set_session(30, Session::Unlocked);
            assert_eq!(computer.here(), [up(L), up(WIN)]);
        }

        // None comes.
        let mut computer = pressed();
        let_go(&mut computer);
        computer.set_session(30, Session::Unlocked);
        assert_eq!(computer.here(), [up(L), up(WIN)]);

        // The same if an input tells that it is unlocked. They come before it.
        let mut computer = pressed();
        computer.put(20, Session::Locked, up(L));
        computer.put(30, Session::Unlocked, up(WIN));
        assert_eq!(computer.here(), [up(L), up(WIN)]);

        // Let go only after unlocking.
        let mut computer = pressed();
        computer.set_session(30, Session::Unlocked);
        computer.put(40, Session::Unlocked, up(L));
        computer.put(40, Session::Unlocked, up(WIN));
        // The first one comes again with the next answer, which does nothing.
        assert_eq!(computer.here(), [up(L), up(L), up(WIN)]);
    }

    /// With Windows and L down on the desktop, and locked.
    fn locked_with_windows_down() -> Computer {
        let mut computer = Computer::new();
        computer.put_unasked(0, down(WIN));
        computer.put_unasked(0, down(L));
        computer.here();
        computer.set_session(10, Session::Locked);
        computer
    }

    /// Right after locking, the system may still say that it is unlocked. What gets to the desktop
    /// then is lost.
    #[test]
    fn letting_go_outlasts_a_late_answer() {
        let mut computer = locked_with_windows_down();
        computer.put(20, Session::Locked, up(L));
        computer.put(30, Session::Unlocked, up(WIN));
        assert_eq!(computer.here(), [up(L), up(WIN)]);
        // It was locked after all.
        computer.put(40, Session::Locked, down(A));
        let helper = computer.helper();
        assert_eq!(got(&helper), [up(L), up(WIN)]);
        computer.set_session(5000, Session::Unlocked);
        assert_eq!(computer.here(), [up(L), up(WIN)]);
    }

    /// The message about unlocking may be all that comes after such an answer.
    #[test]
    fn letting_go_gets_to_the_desktop_with_the_message_alone() {
        let mut computer = locked_with_windows_down();
        computer.put(20, Session::Unlocked, up(WIN));
        computer.here();
        computer.set_session(5000, Session::Unlocked);
        assert_eq!(computer.here(), [up(WIN)]);
    }

    /// It may only have got into the channel.
    #[test]
    fn letting_go_outlasts_a_helper_that_ends() {
        let mut computer = locked_with_windows_down();
        let first = computer.helper();
        computer.put(20, Session::Locked, up(WIN));
        assert_eq!(got(&first), [up(WIN)]);
        computer.hands.set_helper(None);
        // The next one may end right away, too.
        for _ in 0..2 {
            let next = computer.helper();
            assert_eq!(got(&next), [up(WIN)]);
        }
        computer.set_session(30, Session::Unlocked);
        assert_eq!(computer.here(), [up(WIN)]);
    }

    #[test]
    fn nothing_is_owed_once_the_user_has_rested() {
        let mut computer = locked_with_windows_down();
        computer.put(20, Session::Locked, up(WIN));
        computer.set_session(30, Session::Unlocked);
        assert_eq!(computer.here(), [up(WIN)]);
        // Once more before the key that ends the rest, never after it.
        computer.put(5000, Session::Unlocked, down(A));
        assert_eq!(computer.here(), [up(WIN), down(A)]);
        computer.set_session(6000, Session::Unlocked);
        computer.set_session(7000, Session::Locked);
        let helper = computer.helper();
        computer.set_session(8000, Session::Unlocked);
        assert_eq!(got(&helper), []);
        assert_eq!(computer.here(), []);
    }

    #[test]
    fn only_what_the_desktop_has_seen_is_owed_to_it() {
        for has_helper in [true, false] {
            let mut computer = Computer::new();
            computer.set_session(0, Session::Locked);
            let _first = has_helper.then(|| computer.helper());
            computer.put(0, Session::Locked, down(FIVE));
            computer.put(10, Session::Locked, up(FIVE));
            computer.put(20, Session::Locked, down(ONE));
            computer.set_session(30, Session::Unlocked);
            computer.put(40, Session::Unlocked, up(ONE));
            computer.put(50, Session::Unlocked, down(A));
            computer.put(60, Session::Unlocked, up(A));
            let next = computer.helper();
            computer.set_session(70, Session::Unlocked);
            assert_eq!(got(&next), []);
            assert_eq!(computer.here(), []);
        }
    }

    /// The helper would take it for one that was pressed there, and not let go of it.
    #[test]
    fn what_is_held_since_before_the_lock_is_not_pressed_there() {
        let mut computer = Computer::new();
        computer.put_unasked(0, down(WIN));
        computer.set_session(10, Session::Locked);
        let helper = computer.helper();
        computer.put(500, Session::Locked, down(WIN));
        assert_eq!(got(&helper), []);
        computer.put(600, Session::Locked, up(WIN));
        assert_eq!(got(&helper), [up(WIN)]);
    }

    #[test]
    fn what_was_never_seen_is_only_let_go_of_while_unlocked() {
        let mut computer = Computer::new();
        computer.set_session(0, Session::Locked);
        let helper = computer.helper();
        computer.put(0, Session::Locked, up(FIVE));
        computer.put(100, Session::Unlocked, up(FIVE));
        assert_eq!(got(&helper), []);
        assert_eq!(computer.here(), []);
    }

    #[test]
    fn what_did_not_get_to_the_desktop_does_not_repeat_there() {
        // Given to the helper, left out without one, and left out right after unlocking.
        for (has_helper, pressed_at) in [(true, 0), (false, 0), (false, 10_100)] {
            let mut computer = Computer::new();
            computer.set_session(0, Session::Locked);
            let helper = has_helper.then(|| computer.helper());
            if pressed_at == 0 {
                // While it is locked, a repeat goes where the first one went.
                computer.put(0, Session::Locked, down(FIVE));
                computer.put(500, Session::Locked, down(FIVE));
            }
            computer.set_session(10_000, Session::Unlocked);
            if pressed_at > 0 {
                computer.put(pressed_at, Session::Unlocked, down(FIVE));
            }
            computer.put(11_100, Session::Unlocked, CLICK);
            assert_eq!(computer.here(), [CLICK]);
            computer.put_unasked(11_200, down(FIVE));
            computer.put_unasked(11_300, up(FIVE));
            assert_eq!(computer.here(), []);
            let got = helper.map(|h| got(&h));
            assert_eq!(
                got,
                has_helper.then(|| vec![down(FIVE), down(FIVE), up(FIVE)])
            );
            computer.put_unasked(11_400, down(FIVE));
            assert_eq!(computer.here(), [down(FIVE)]);
        }
    }

    /// Somebody who holds a key down has not rested.
    #[test]
    fn a_repeat_of_what_was_left_out_starts_the_rest_over() {
        let mut computer = Computer::new();
        computer.set_session(0, Session::Locked);
        computer.put(0, Session::Locked, down(FIVE));
        computer.set_session(10_000, Session::Unlocked);
        computer.put(13_000, Session::Unlocked, down(FIVE));
        computer.put(14_900, Session::Unlocked, down(A));
        assert_eq!(computer.here(), []);
    }

    /// Windows locks at once, and the message about it comes later. What is let go of in between
    /// goes to the desktop and is lost.
    #[test]
    fn what_was_let_go_of_just_before_the_message_is_owed() {
        let let_go_and_locked = |later: u64| {
            let mut computer = Computer::new();
            computer.put_unasked(0, down(WIN));
            computer.put_unasked(0, down(L));
            computer.put_unasked(100, up(L));
            computer.put_unasked(100, up(WIN));
            assert_eq!(computer.here(), [down(WIN), down(L), up(L), up(WIN)]);
            computer.set_session(100 + later, Session::Locked);
            computer
        };

        let mut computer = let_go_and_locked(300);
        let helper = computer.helper();
        assert_eq!(got(&helper), [up(L), up(WIN)]);
        computer.set_session(500, Session::Unlocked);
        assert_eq!(computer.here(), [up(L), up(WIN)]);

        // No helper comes.
        let mut computer = let_go_and_locked(300);
        computer.set_session(500, Session::Unlocked);
        assert_eq!(computer.here(), [up(L), up(WIN)]);

        // Long enough before.
        let mut computer = let_go_and_locked(2100);
        let helper = computer.helper();
        assert_eq!(got(&helper), []);
        computer.set_session(3000, Session::Unlocked);
        assert_eq!(computer.here(), []);
    }

    /// Letting go of the right button once more can open a menu. And a digit may have been typed
    /// after the lock, but before the message about it.
    #[test]
    fn only_what_does_harm_while_it_is_down_is_let_go_of_again() {
        let button = |button, down| Input::Button { button, down };
        let mut computer = Computer::new();
        let others = [Button::Right, Button::Middle, Button::Back, Button::Forward];
        for other in others {
            computer.put_unasked(0, button(other, true));
            computer.put_unasked(0, button(other, false));
        }
        for vk in [FIVE, L].into_iter().chain(MODIFIERS) {
            computer.put_unasked(0, down(vk));
            computer.put_unasked(0, up(vk));
        }
        computer.put_unasked(0, CLICK);
        computer.put_unasked(0, UNCLICK);
        computer.here();
        computer.set_session(100, Session::Locked);
        let helper = computer.helper();
        let expected: Vec<_> = MODIFIERS.into_iter().map(up).chain([UNCLICK]).collect();
        assert_eq!(got(&helper), expected);
        computer.set_session(200, Session::Unlocked);
        assert_eq!(computer.here(), expected);
    }

    /// Any other L may belong to a password, typed after the lock, but before the message about it.
    #[test]
    fn an_l_is_only_let_go_of_again_if_it_has_locked_the_computer() {
        let owed_after = |inputs: &[Input]| {
            let mut computer = Computer::new();
            for &input in inputs {
                computer.put_unasked(0, input);
            }
            computer.set_session(100, Session::Locked);
            got(&computer.helper())
        };
        const RIGHT_WIN: u16 = 0x5C;
        for win in [WIN, RIGHT_WIN] {
            let locks = [down(win), down(L), up(win), up(L)];
            assert_eq!(owed_after(&locks), [up(win), up(L)]);
            assert_eq!(owed_after(&[down(win), down(L), down(L), up(L)]), [up(L)]);
            // The Windows key was let go of before it, or came after it.
            assert_eq!(owed_after(&[down(win), up(win), down(L), up(L)]), [up(win)]);
            assert_eq!(owed_after(&[down(L), down(win), up(L), up(win)]), [up(win)]);
            // Another key.
            assert_eq!(owed_after(&[down(win), down(FIVE), up(FIVE)]), []);
        }
        assert_eq!(owed_after(&[down(CTRL), down(L), up(L)]), []);

        // Only the helper has that Windows key.
        let mut computer = Computer::new();
        computer.set_session(0, Session::Locked);
        let _first = computer.helper();
        computer.put(0, Session::Locked, down(WIN));
        computer.set_session(100, Session::Unlocked);
        computer.put(1200, Session::Unlocked, WHEEL);
        computer.put_unasked(1300, down(L));
        computer.put_unasked(1300, up(L));
        computer.set_session(1400, Session::Locked);
        assert_eq!(got(&computer.helper()), []);
    }

    #[test]
    fn a_helper_that_is_there_before_the_message_gets_it_too() {
        let mut computer = Computer::new();
        computer.put_unasked(0, down(WIN));
        computer.put_unasked(100, up(WIN));
        let helper = computer.helper();
        computer.set_session(400, Session::Locked);
        assert_eq!(got(&helper), [up(WIN)]);
    }

    #[test]
    fn what_is_down_again_is_not_owed_yet() {
        let mut computer = Computer::new();
        computer.put_unasked(0, down(WIN));
        computer.put_unasked(100, up(WIN));
        computer.put_unasked(200, down(WIN));
        computer.here();
        computer.set_session(300, Session::Locked);
        let helper = computer.helper();
        assert_eq!(got(&helper), []);
        computer.put(400, Session::Locked, up(WIN));
        assert_eq!(got(&helper), [up(WIN)]);
        computer.set_session(500, Session::Unlocked);
        assert_eq!(computer.here(), [up(WIN)]);
    }

    /// All within two seconds, so that only the lock in between makes the difference.
    #[test]
    fn nothing_is_remembered_from_before_a_lock() {
        let mut computer = Computer::new();
        computer.put_unasked(0, down(WIN));
        computer.put_unasked(0, up(WIN));
        computer.set_session(100, Session::Locked);
        computer.set_session(200, Session::Unlocked);
        computer.put(1300, Session::Unlocked, CLICK);
        computer.here();
        computer.set_session(1400, Session::Locked);
        let helper = computer.helper();
        assert_eq!(got(&helper), []);
    }

    #[test]
    fn only_known_presses_are_remembered() {
        let mut computer = Computer::new();
        // Never seen going down.
        computer.put_unasked(0, up(FIVE));
        computer.set_session(100, Session::Locked);
        let first = computer.helper();
        assert_eq!(got(&first), []);
        // Given to the helper, and let go of once the user has rested.
        computer.put(200, Session::Locked, down(ONE));
        computer.set_session(300, Session::Unlocked);
        computer.put(1400, Session::Unlocked, CLICK);
        computer.put_unasked(1500, up(ONE));
        computer.set_session(1600, Session::Locked);
        let next = computer.helper();
        assert_eq!(got(&next), []);
    }

    #[test]
    fn what_is_remembered_does_not_grow() {
        let mut computer = Computer::new();
        for (ms, vk) in [(0, WIN), (1000, CTRL), (3500, SHIFT), (3600, SHIFT)] {
            computer.put_unasked(ms, down(vk));
            computer.put_unasked(ms, up(vk));
        }
        assert_eq!(computer.hands.released.len(), 1);
    }

    #[test]
    fn a_new_helper_knows_nothing_of_the_old_one() {
        let mut computer = Computer::new();
        computer.set_session(0, Session::Locked);
        let first = computer.helper();
        computer.put(0, Session::Locked, down(A));
        let second = computer.helper();
        computer.put(100, Session::Locked, up(A));
        assert_eq!(got(&first), [down(A)]);
        assert_eq!(got(&second), []);
        assert_eq!(computer.here(), []);
    }

    #[test]
    fn an_unknown_session_changes_nothing() {
        let mut computer = Computer::new();
        computer.set_session(0, Session::Locked);
        computer.set_session(0, Session::Unknown);
        let helper = computer.helper();
        computer.put(0, Session::Unknown, down(A));
        assert_eq!(got(&helper), [down(A)]);
        computer.set_session(100, Session::Unlocked);
        computer.set_session(100, Session::Unknown);
        computer.put(200, Session::Unknown, down(ONE));
        assert_eq!(got(&helper), []);
        assert_eq!(computer.here(), []);

        // It does not lock an unlocked computer either.
        let mut computer = Computer::new();
        computer.set_session(0, Session::Unknown);
        computer.put_unasked(0, down(A));
        assert_eq!(computer.here(), [down(A)]);
    }

    #[test]
    fn a_late_answer_does_no_harm() {
        let mut computer = Computer::new();
        computer.set_session(0, Session::Locked);
        let helper = computer.helper();
        computer.put(10, Session::Unlocked, down(ONE));
        computer.put(20, Session::Locked, down(FIVE));
        computer.put(30, Session::Locked, up(ONE));
        assert_eq!(got(&helper), [down(FIVE)]);
        assert_eq!(computer.here(), []);

        // Locked again before the user has rested: resting starts over afterwards.
        computer.set_session(5000, Session::Unlocked);
        computer.put(6000, Session::Unlocked, down(A));
        assert_eq!(computer.here(), []);
    }

    #[test]
    fn a_forgotten_lock_changes_nothing() {
        let mut computer = locked_with_windows_down();
        computer.put(20, Session::Locked, up(WIN));
        computer.put(20, Session::Locked, down(FIVE));
        assert_eq!(computer.here(), []);
        computer.forget_lock();
        assert_eq!(computer.here(), [up(WIN)]);
        // Also what was held down since before that, repeats, and what went nowhere until then.
        let sent = [up(L), down(FIVE), up(FIVE), CLICK, UNCLICK, WHEEL, MOVE];
        for input in sent {
            computer.put_unasked(30, input);
        }
        assert_eq!(computer.here(), sent);
        // The user does not have to rest after unlocking.
        computer.set_session(40, Session::Unlocked);
        for input in EVERYTHING {
            computer.put_unasked(50, input);
        }
        assert_eq!(computer.here(), EVERYTHING);
    }

    #[test]
    fn the_lock_after_a_forgotten_one_starts_over() {
        let mut computer = locked_with_windows_down();
        let first = computer.helper();
        computer.put(20, Session::Locked, up(WIN));
        computer.forget_lock();
        computer.here();
        got(&first);
        computer.set_session(30, Session::Locked);
        computer.put(40, Session::Locked, down(A));
        assert_eq!(got(&first), [], "that one is gone");
        let next = computer.helper();
        assert_eq!(got(&next), [], "nothing is owed any more");
        computer.put(50, Session::Locked, down(FIVE));
        assert_eq!(got(&next), [down(FIVE)]);
        assert_eq!(computer.here(), []);
    }

    // ----------------------------------------------------------------------------------
    // Sight

    #[test]
    fn only_the_field_may_be_shown() {
        let programs = [None, Some(Program::LogonUi), Some(Program::LockApp)];
        for desk in [Desk::User, Desk::SignIn, Desk::Other] {
            for front in programs {
                for below in programs {
                    let sight = Sight { desk, front, below };
                    let is_field = desk == Desk::SignIn && front == Some(Program::LogonUi);
                    assert_eq!(sight.may_show(), is_field, "{sight:?}");
                }
            }
        }
    }

    // ----------------------------------------------------------------------------------
    // Fingers

    const FIELD: Sight = Sight {
        desk: Desk::SignIn,
        front: Some(Program::LogonUi),
        below: Some(Program::LogonUi),
    };
    const CLOCK: Sight = Sight {
        desk: Desk::User,
        front: Some(Program::LockApp),
        below: Some(Program::LockApp),
    };
    /// A permission prompt, for example.
    const ELSE: Sight = Sight {
        desk: Desk::SignIn,
        front: None,
        below: None,
    };

    /// On a locked computer.
    fn act(fingers: &mut Fingers, sight: Sight, input: Input) -> Act {
        fingers.act(input, || sight, || true)
    }

    #[test]
    fn the_field_gets_every_key() {
        let mut fingers = Fingers::default();
        assert!(act(&mut fingers, FIELD, down(ONE)) == Act::Tap(a_key(ONE)));
        assert!(act(&mut fingers, FIELD, down(ONE)) == Act::Tap(a_key(ONE)));
        for vk in MODIFIERS {
            assert!(
                act(&mut fingers, FIELD, down(vk)) == Act::Do(down(vk)),
                "{vk:X}"
            );
        }
    }

    #[test]
    fn the_clock_only_gets_a_space() {
        let mut fingers = Fingers::default();
        assert!(act(&mut fingers, CLOCK, down(ONE)) == Act::Tap(SPACE));
        for vk in MODIFIERS {
            assert!(act(&mut fingers, CLOCK, down(vk)) == Act::Skip, "{vk:X}");
        }
    }

    #[test]
    fn a_key_that_opened_the_field_does_not_repeat() {
        let mut fingers = Fingers::default();
        assert!(act(&mut fingers, CLOCK, down(ONE)) == Act::Tap(SPACE));
        assert!(act(&mut fingers, CLOCK, down(ONE)) == Act::Skip);
        assert!(act(&mut fingers, FIELD, down(ONE)) == Act::Skip);
        assert!(act(&mut fingers, FIELD, up(ONE)) == Act::Skip);
        assert!(act(&mut fingers, FIELD, down(ONE)) == Act::Tap(a_key(ONE)));
    }

    /// All that is pressed or let go of because of this, on a locked computer.
    fn acts(fingers: &mut Fingers, sight: Sight, input: Input) -> Vec<Act> {
        let inputs = fingers.with_left_out(input).into_iter();
        let acts = inputs.map(|input| act(fingers, sight, input));
        acts.filter(|act| *act != Act::Skip).collect()
    }

    /// Otherwise the next letter would be a small one, and nobody would see why the password is
    /// wrong.
    #[test]
    fn what_was_left_out_goes_down_before_the_next_key() {
        for vk in MODIFIERS
            .into_iter()
            .filter(|vk| !matches!(vk, 0x5B | 0x5C))
        {
            let mut fingers = Fingers::default();
            assert!(acts(&mut fingers, CLOCK, down(vk)).is_empty());
            assert!(acts(&mut fingers, CLOCK, down(ONE)) == [Act::Tap(SPACE)]);
            // The key that has opened the field does nothing more.
            assert!(acts(&mut fingers, FIELD, down(ONE)).is_empty());
            assert!(acts(&mut fingers, FIELD, up(ONE)).is_empty());

            let expected = [Act::Do(down(vk)), Act::Tap(a_key(A))];
            assert!(acts(&mut fingers, FIELD, down(A)) == expected, "{vk:X}");
            // It is down from now on.
            assert!(acts(&mut fingers, FIELD, down(FIVE)) == [Act::Tap(a_key(FIVE))]);
            assert!(acts(&mut fingers, FIELD, up(vk)) == [Act::Do(up(vk))]);
            assert!(acts(&mut fingers, FIELD, down(FIVE)) == [Act::Tap(a_key(FIVE))]);

            // Or it comes up at the end.
            acts(&mut fingers, CLOCK, down(vk));
            acts(&mut fingers, FIELD, down(A));
            assert_eq!(fingers.let_go(), [up(vk)]);
        }
    }

    #[test]
    fn what_was_left_out_goes_down_only_in_the_field() {
        let mut fingers = Fingers::default();
        for vk in [SHIFT, CTRL] {
            acts(&mut fingers, CLOCK, down(vk));
        }
        assert!(acts(&mut fingers, ELSE, down(ONE)).is_empty());
        for input in fingers.with_left_out(down(ONE)) {
            assert!(fingers.act(input, || FIELD, || false) == Act::Skip);
        }
        // It only belongs to keys, and not to each other.
        for input in [CLICK, WHEEL, MOVE] {
            assert!(acts(&mut fingers, FIELD, input) == [Act::Do(input)]);
        }
        const ALT: u16 = 0x12;
        assert!(acts(&mut fingers, FIELD, down(ALT)) == [Act::Do(down(ALT))]);
        assert!(acts(&mut fingers, FIELD, up(ALT)) == [Act::Do(up(ALT))]);
        assert!(acts(&mut fingers, FIELD, up(ONE)).is_empty());

        let both = [SHIFT, CTRL].map(|vk| Act::Do(down(vk)));
        let expected: Vec<_> = both.into_iter().chain([Act::Tap(a_key(ONE))]).collect();
        assert!(acts(&mut fingers, FIELD, down(ONE)) == expected);
    }

    /// Windows and a key would do something else.
    #[test]
    fn a_windows_key_that_was_left_out_stays_so() {
        for vk in [WIN, 0x5C] {
            let mut fingers = Fingers::default();
            acts(&mut fingers, CLOCK, down(vk));
            assert!(acts(&mut fingers, FIELD, down(A)) == [Act::Tap(a_key(A))]);
            assert!(acts(&mut fingers, FIELD, up(vk)).is_empty());
        }
    }

    #[test]
    fn what_was_let_go_of_on_the_clock_does_not_go_down() {
        let mut fingers = Fingers::default();
        acts(&mut fingers, CLOCK, down(SHIFT));
        acts(&mut fingers, CLOCK, up(SHIFT));
        assert!(acts(&mut fingers, FIELD, down(A)) == [Act::Tap(a_key(A))]);
    }

    #[test]
    fn nothing_else_gets_anything() {
        let (logon_ui, lock_app) = (Some(Program::LogonUi), Some(Program::LockApp));
        for (desk, front) in [
            (Desk::SignIn, None),
            (Desk::User, None),
            (Desk::Other, logon_ui),
            (Desk::Other, lock_app),
            (Desk::SignIn, lock_app),
            (Desk::User, logon_ui),
        ] {
            let below = front;
            let sight = Sight { desk, front, below };
            let mut fingers = Fingers::default();
            for input in [down(ONE), down(SHIFT), CLICK, WHEEL] {
                assert!(act(&mut fingers, sight, input) == Act::Skip, "{sight:?}");
            }
        }
    }

    #[test]
    fn a_click_needs_the_right_window_below() {
        for right in [FIELD, CLOCK] {
            let other = if right == FIELD { CLOCK } else { FIELD };
            for input in [CLICK, WHEEL] {
                let mut fingers = Fingers::default();
                for below in [None, other.front] {
                    let sight = Sight { below, ..right };
                    assert!(act(&mut fingers, sight, input) == Act::Skip, "{sight:?}");
                }
                assert!(
                    act(&mut fingers, right, input) == Act::Do(input),
                    "{right:?}"
                );
                // The pointer alone is not enough.
                let sight = Sight {
                    front: None,
                    ..right
                };
                assert!(act(&mut fingers, sight, input) == Act::Skip, "{sight:?}");
            }
        }
    }

    #[test]
    fn letting_go_follows_the_key() {
        let mut fingers = Fingers::default();
        // Held down here.
        for (input, release) in [(down(SHIFT), up(SHIFT)), (CLICK, UNCLICK)] {
            assert!(act(&mut fingers, FIELD, input) == Act::Do(input));
            assert!(act(&mut fingers, ELSE, release) == Act::Do(release));
        }
        // Also if a repeat of it was left out.
        assert!(act(&mut fingers, FIELD, down(SHIFT)) == Act::Do(down(SHIFT)));
        assert!(act(&mut fingers, ELSE, down(SHIFT)) == Act::Skip);
        assert!(act(&mut fingers, FIELD, up(SHIFT)) == Act::Do(up(SHIFT)));
        // Tapped, opened the field, or left out.
        for (sight, input, release) in [
            (FIELD, down(ONE), up(ONE)),
            (CLOCK, down(ONE), up(ONE)),
            (ELSE, down(ONE), up(ONE)),
            (CLOCK, down(SHIFT), up(SHIFT)),
            (ELSE, CLICK, UNCLICK),
        ] {
            act(&mut fingers, sight, input);
            assert!(act(&mut fingers, FIELD, release) == Act::Skip, "{sight:?}");
        }
        // Never seen here, so pressed before the computer was locked. Nothing is pressed by
        // letting go, so the system is not asked.
        for release in [up(WIN), up(L), UNCLICK] {
            let act = fingers.act(release, || ELSE, || panic!("asked"));
            assert!(act == Act::Do(release));
        }
    }

    #[test]
    fn nothing_is_pressed_unless_it_is_locked() {
        let unlocked = |fingers: &mut Fingers, input| fingers.act(input, || FIELD, || false);
        let mut fingers = Fingers::default();
        for input in [down(ONE), down(SHIFT), CLICK, WHEEL, MOVE] {
            assert!(unlocked(&mut fingers, input) == Act::Skip);
        }
        // Otherwise the Windows key could stay down.
        assert!(unlocked(&mut fingers, up(WIN)) == Act::Do(up(WIN)));
        let mut fingers = Fingers::default();
        let clock = fingers.act(down(ONE), || CLOCK, || false);
        assert!(clock == Act::Skip);
        for (input, release) in [(down(SHIFT), up(SHIFT)), (CLICK, UNCLICK)] {
            assert!(act(&mut fingers, FIELD, input) == Act::Do(input));
            assert!(unlocked(&mut fingers, release) == Act::Do(release));
        }
        // Moving only needs a locked session.
        assert!(act(&mut fingers, ELSE, MOVE) == Act::Do(MOVE));
    }

    #[test]
    fn the_lock_is_checked_last() {
        for (sight, input) in [
            (FIELD, down(ONE)),
            (CLOCK, down(ONE)),
            (FIELD, CLICK),
            (FIELD, WHEEL),
        ] {
            let (has_looked, has_asked) = (Cell::new(false), Cell::new(false));
            Fingers::default().act(
                input,
                || {
                    has_looked.set(true);
                    sight
                },
                || {
                    assert!(has_looked.get());
                    has_asked.set(true);
                    true
                },
            );
            assert!(has_asked.get());
        }
    }

    #[test]
    fn it_lets_go_of_everything() {
        let mut fingers = Fingers::default();
        for input in [down(SHIFT), CLICK, down(CTRL), up(CTRL), down(A)] {
            act(&mut fingers, FIELD, input);
        }
        assert_eq!(fingers.let_go(), [up(SHIFT), UNCLICK]);
        assert_eq!(fingers.let_go(), []);
    }
}
