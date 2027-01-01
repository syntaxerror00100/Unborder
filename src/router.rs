//! Decides where input goes. Every local mouse and key event passes through `handle`,
//! which either leaves it alone or sends it to the device the pointer is currently on.
//!
//! The device whose mouse is being moved does all the thinking. The others only replay
//! what they are sent, which keeps them simple and the pointer responsive.

use crate::{
    geometry::{Desktop, Point, Screen, Side},
    id::{DeviceId, random_u64},
    layout::Layout,
    outbox::Outbox,
    pins::{Fit, Pins},
    proto::{Button, Input, Key, Msg},
};
use std::{
    collections::{HashMap, HashSet},
    sync::Arc,
    time::{Duration, Instant},
};

/// A physical input event on this device.
#[derive(Clone, Copy, Debug)]
pub enum Event {
    /// The pointer is at `from` and is about to move to `to`, which may be off screen.
    Move {
        from: (i32, i32),
        to: (i32, i32),
    },
    Button {
        button: Button,
        down: bool,
    },
    Wheel {
        dx: i16,
        dy: i16,
    },
    Key {
        key: Key,
        down: bool,
    },
}

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Outcome {
    /// Keep the event from reaching local applications.
    pub swallow: bool,
    pub pointer: Option<Pointer>,
    pub lock_all: bool,
    /// Files are being dragged to this device. The number identifies them there.
    pub drag: Option<(DeviceId, u64)>,
    /// The screen of this device should stay here from now on, or no longer.
    pub pin: Option<DeviceId>,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Pointer {
    Hide,
    /// Without moving it away, because a drag is going on.
    HideAt(i32, i32),
    ShowAt(i32, i32),
    /// It is on this device and has to stay, no further than here.
    KeepAt(i32, i32),
}

const PASS: Outcome = Outcome {
    swallow: false,
    pointer: None,
    lock_all: false,
    drag: None,
    pin: None,
};
const SWALLOW: Outcome = Outcome {
    swallow: true,
    pointer: None,
    lock_all: false,
    drag: None,
    pin: None,
};

struct Peer {
    outbox: Arc<Outbox>,
    desktop: Desktop,
}

#[derive(Clone, Copy, PartialEq)]
enum Focus {
    Here,
    On { id: DeviceId, at: Point },
}

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
enum Held {
    Button(Button),
    Key(u16, bool),
}

/// Somebody who types does not pause for longer than this without looking.
const PAUSE: Duration = Duration::from_secs(2);
/// The same after a pinned screen has disappeared. It may have shown a lock screen, and before
/// typing a PIN there, people do pause.
const PINNED_PAUSE: Duration = Duration::from_secs(30);
/// Typing can shake the mouse a little.
const SHAKE: f64 = 10.0;
const LEFT: Held = Held::Button(Button::Left);
/// The P key.
const PIN: u16 = 0x50;

pub struct Router {
    me: DeviceId,
    /// All monitors of this device.
    monitors: Desktop,
    /// Those that always show the screen of another device.
    pins: Pins,
    /// The others, where this device's own pointer can be.
    desktop: Desktop,
    layout: Layout,
    peers: HashMap<DeviceId, Peer>,
    focus: Focus,
    /// Where the local pointer was when it left.
    left_at: Point,
    /// Pressed while the pointer was here: their release must stay here too, whatever the
    /// pointer has done since. Otherwise a key would be stuck down.
    held_here: HashSet<Held>,
    /// Pressed while the pointer was on another device.
    held_there: HashSet<Held>,
    /// Pressed on something that this device shows on top of the other one's screen.
    held_between: HashSet<Held>,
    /// Identifies what is being dragged across devices, while the left button is held. It
    /// was pressed here, so its release ends the drag here, and drops the files there.
    dragging: Option<u64>,
    /// The shortcut for that is being held down. It must not go back and forth meanwhile.
    pinning: bool,
    /// When a key was pressed for another device the last time.
    typed: Option<Instant>,
    /// The pointer has come back to this position without the user doing anything. They may still
    /// be typing something that is not meant for this device, and not know yet.
    surprised: Option<Point>,
    /// When that was, if a pinned screen has disappeared. It only means something while there is
    /// `surprised`, because it stays when the wait is over.
    pinned_gone: Option<Instant>,
    /// The device whose screen the user is unpinning right now. That a screen is not pinned any more
    /// can have other reasons, too, and then the user does not expect it.
    pub unpinning: Option<DeviceId>,
    /// The screen of the device that the pointer is on is pinned, or was when it got there.
    on_pinned: bool,
    pub switch_at_edges: bool,
}

impl Router {
    pub fn new(me: DeviceId, desktop: Desktop, layout: Layout, switch_at_edges: bool) -> Self {
        Self {
            me,
            left_at: desktop.center(),
            monitors: desktop.clone(),
            pins: Pins::new(),
            desktop,
            layout,
            peers: HashMap::new(),
            focus: Focus::Here,
            held_here: HashSet::new(),
            held_there: HashSet::new(),
            held_between: HashSet::new(),
            dragging: None,
            pinning: false,
            typed: None,
            surprised: None,
            pinned_gone: None,
            unpinning: None,
            on_pinned: false,
            switch_at_edges,
        }
    }

    pub fn focus(&self) -> Option<DeviceId> {
        match self.focus {
            Focus::Here => None,
            Focus::On { id, .. } => Some(id),
        }
    }

    /// The device the pointer is on, if it is not this one, and where it is there.
    pub fn position(&self) -> Option<(DeviceId, (i32, i32))> {
        match self.focus {
            Focus::Here => None,
            Focus::On { id, at } => Some((id, (at.0 as i32, at.1 as i32))),
        }
    }

    /// The monitors that are left for this device. Other devices need not know about the rest.
    pub fn desktop(&self) -> &Desktop {
        &self.desktop
    }

    /// `monitors` includes those that show the screen of another device.
    pub fn set_monitors(&mut self, monitors: Desktop) {
        self.monitors = monitors;
        self.share_monitors();
    }

    /// Whether this monitor always shows the screen of another device.
    pub fn is_taken(&self, monitor: &Screen) -> bool {
        self.pins.values().any(|taken| taken == monitor)
    }

    /// Which monitors always show the screen of another device. The pointer comes back from one
    /// that is not pinned any more if its screen `is_shown` no longer, or if no edge leads back.
    #[must_use]
    pub fn set_pins(&mut self, pins: Pins, is_shown: impl Fn(DeviceId) -> bool) -> Option<Pointer> {
        self.pins = pins;
        self.share_monitors();
        let id = self.focus()?;
        if self.pins.contains_key(&id) {
            self.on_pinned = true;
            return None;
        }
        let is_shown = is_shown(id);
        let has_way_back = self.switch_at_edges && self.layout.side_of(id, self.me).is_some();
        if self.on_pinned && !(is_shown && has_way_back) {
            let pointer = self.release();
            if is_shown && self.unpinning == Some(id) {
                self.pinned_gone = None; // It has not disappeared.
            }
            pointer
        } else {
            self.on_pinned = false;
            None
        }
    }

    fn share_monitors(&mut self) {
        // They may have been moved or unplugged since.
        self.pins
            .retain(|_, monitor| self.monitors.screens.contains(monitor));
        let mut left = self.monitors.clone();
        left.screens.retain(|monitor| !self.is_taken(monitor));
        if left.screens.is_empty() {
            // This device cannot do without any.
            self.pins.clear();
            left = self.monitors.clone();
        }
        self.desktop = left;
    }

    pub fn set_layout(&mut self, layout: Layout) {
        self.layout = layout;
    }

    /// A device can be reached once its screens are known.
    pub fn set_peer(&mut self, id: DeviceId, outbox: Arc<Outbox>, desktop: Desktop) {
        // The monitor the pointer is on may have been unplugged, or pinned there.
        if let Focus::On { id: on, at } = &mut self.focus
            && *on == id
        {
            *at = desktop.clamp(*at);
        }
        self.peers.insert(id, Peer { outbox, desktop });
    }

    #[must_use]
    pub fn remove_peer(&mut self, id: DeviceId) -> Option<Pointer> {
        self.peers.remove(&id);
        self.pins.remove(&id);
        self.share_monitors();
        if self.focus() == Some(id) {
            self.release()
        } else {
            None
        }
    }

    /// Brings the pointer back to this device, if it is elsewhere, although the user has not asked
    /// for that.
    #[must_use]
    pub fn release(&mut self) -> Option<Pointer> {
        let id = self.focus()?;
        let pointer = self.come_home(self.left_at);
        self.surprised = Some(self.desktop.clamp(self.left_at));
        // If another device's pointer has come here, the screen is still pinned, and stays.
        let is_gone = self.on_pinned && !self.pins.contains_key(&id);
        self.pinned_gone = is_gone.then(Instant::now);
        pointer
    }

    /// Key releases are not seen while the screen is locked, so start over.
    pub fn forget_held(&mut self) {
        self.surprised = None;
        self.held_here.clear();
        self.held_there.clear();
        self.held_between.clear();
        self.dragging = None;
        self.pinning = false;
    }

    /// This button was pressed, but on something that this device shows on top of the other one's
    /// screen. Neither of them must notice when it is released.
    pub fn keep_press(&mut self, button: Button) {
        self.held_between.insert(Held::Button(button));
    }

    /// `confined` tells whether a program is holding the pointer inside its window, and
    /// `dragging` whether something is being dragged that could be dropped elsewhere.
    pub fn handle(
        &mut self,
        event: Event,
        confined: impl Fn() -> bool,
        dragging: impl Fn() -> bool,
    ) -> Outcome {
        let is_noticed = match event {
            Event::Move { to, .. } => self.surprised.is_some_and(|(x, y)| {
                (to.0 as f64 - x).abs() > SHAKE || (to.1 as f64 - y).abs() > SHAKE
            }),
            Event::Button { .. } | Event::Wheel { .. } => true,
            Event::Key { .. } => {
                let pause = if self.pinned_gone.is_some() {
                    PINNED_PAUSE
                } else {
                    PAUSE
                };
                let last = self.typed.max(self.pinned_gone);
                last.is_none_or(|at| at.elapsed() > pause)
            }
        };
        if is_noticed {
            self.surprised = None;
        }
        match event {
            Event::Move { from, to } => self.on_move(from, to, confined, dragging),
            Event::Button { button, down } => {
                self.on_press(Held::Button(button), down, Input::Button { button, down })
            }
            Event::Wheel { dx, dy } => {
                if self.focus == Focus::Here {
                    return PASS;
                }
                self.send(Msg::Input(Input::Wheel { dx, dy }));
                SWALLOW
            }
            Event::Key { key, down } => {
                // It repeats while it is held down, also when the others have been released.
                if down && key.vk == PIN && self.pinning {
                    return SWALLOW;
                }
                if down && let Some(outcome) = self.on_shortcut(key) {
                    return outcome;
                }
                self.pinning &= down || key.vk != PIN;
                let held = Held::Key(key.vk, key.extended);
                if self.focus != Focus::Here || self.surprised.is_some() {
                    self.typed = Some(Instant::now());
                }
                if down && self.surprised.is_some() {
                    // It was meant for the other device, and could be part of a password.
                    self.held_there.insert(held);
                    return SWALLOW;
                }
                self.on_press(held, down, Input::Key { key, down })
            }
        }
    }

    fn on_move(
        &mut self,
        from: (i32, i32),
        to: (i32, i32),
        confined: impl Fn() -> bool,
        dragging: impl Fn() -> bool,
    ) -> Outcome {
        let from = (from.0 as f64, from.1 as f64);
        let to = (to.0 as f64, to.1 as f64);
        let Focus::On { id, at } = self.focus else {
            // Not an edge like the others: it is a monitor of this device, and the system would
            // move the pointer there.
            if let Some((next, at)) = self.pinned_at(to) {
                if confined() {
                    return PASS; // The system does not let it get there.
                }
                if !self.may_leave(dragging) {
                    // A window that is being moved would disappear behind that screen.
                    let (x, y) = self.desktop.clamp(to);
                    return Outcome {
                        pointer: Some(Pointer::KeepAt(x as i32, y as i32)),
                        ..SWALLOW
                    };
                }
                return self.leave(next, from, |_| at);
            }
            if self.switch_at_edges
                && let Some(side) = self.desktop.exit(from, to)
                && let Some(next) = self.across(self.me, side)
                && self.may_leave(dragging)
                && !confined()
            {
                let fraction = self.desktop.fraction(side, self.desktop.clamp(from));
                return self.leave(next, from, |desktop| desktop.entry(side, fraction));
            }
            return PASS;
        };

        let Some(peer) = self.peers.get(&id) else {
            return Outcome {
                pointer: self.release(),
                ..SWALLOW
            };
        };
        let by = (to.0 - from.0, to.1 - from.1);
        let may_leave = self.dragging.is_some() || !self.is_button_held();
        // It can also be on a screen of that device that is not shown here.
        let fit = self.fit(id).filter(|fit| fit.shows(at));
        let target = if let Some(fit) = &fit {
            fit.moved(at, by)
        } else {
            // Keep the same feel when the screens have different pixel densities.
            let speed = peer.desktop.scale() / self.desktop.scale();
            (at.0 + by.0 * speed, at.1 + by.1 * speed)
        };

        if let Some(past) = fit
            .and_then(|fit| fit.past_edge(target))
            .filter(|_| may_leave)
        {
            // Whatever is on the monitor next to it. If there is none, this is the same one.
            let past = self.monitors.clamp(past);
            if self.pinned_at(past).is_none_or(|(next, _)| next != id) {
                return self.arrive(past);
            }
        }
        if self.switch_at_edges
            && may_leave
            && let Some(side) = peer.desktop.exit(at, target)
            && let Some(next) = self.across(id, side)
        {
            let fraction = peer.desktop.fraction(side, at);
            if self.is_here(next) {
                return self.arrive(self.monitors.entry(side, fraction));
            }
            return Outcome {
                pointer: self.go_to(next, |desktop| desktop.entry(side, fraction)),
                drag: self.dragging.map(|token| (next, token)),
                ..SWALLOW
            };
        }

        let at = peer.desktop.clamp(target);
        self.focus = Focus::On { id, at };
        self.send(Msg::Input(Input::Move {
            x: at.0 as i32,
            y: at.1 as i32,
        }));
        SWALLOW
    }

    fn on_press(&mut self, held: Held, down: bool, input: Input) -> Outcome {
        if self.held_between.remove(&held) && !down {
            return SWALLOW;
        }
        if self.held_here.contains(&held) {
            if !down {
                self.held_here.remove(&held);
                if held == LEFT && self.dragging.take().is_some() {
                    self.send(Msg::Input(input));
                }
                return PASS;
            }
            // Key repeat for a key that was already down when the pointer moved away.
            return if self.focus == Focus::Here {
                PASS
            } else {
                SWALLOW
            };
        }
        if self.focus == Focus::Here {
            if down && self.held_there.contains(&held) {
                return SWALLOW; // It has been held down since the pointer was there.
            }
            if down {
                self.held_here.insert(held);
                return PASS;
            }
            // The other device released this when the pointer left it.
            return if self.held_there.remove(&held) {
                SWALLOW
            } else {
                PASS
            };
        }
        if down {
            self.held_there.insert(held);
        } else if !self.held_there.remove(&held) {
            // Pressed as part of a shortcut, or before we started: not the other device's.
            return PASS;
        }
        self.send(Msg::Input(input));
        SWALLOW
    }

    /// Ctrl+Alt+Shift with an arrow moves to that side, Home comes back, L locks everything, and
    /// P makes the screen that the pointer is on stay here.
    fn on_shortcut(&mut self, key: Key) -> Option<Outcome> {
        const HOME: u16 = 0x24;
        const ARROWS: [(u16, Side); 4] = [
            (0x25, Side::Left),
            (0x26, Side::Up),
            (0x27, Side::Right),
            (0x28, Side::Down),
        ];
        const LOCK: u16 = 0x4C;
        // Generic, left and right variants.
        const MODIFIERS: [[u16; 3]; 3] =
            [[0x11, 0xA2, 0xA3], [0x12, 0xA4, 0xA5], [0x10, 0xA0, 0xA1]];

        let is_down = |vk: &u16| {
            [true, false].iter().any(|ext| {
                let held = Held::Key(*vk, *ext);
                self.held_here.contains(&held) || self.held_there.contains(&held)
            })
        };
        if !MODIFIERS.iter().all(|group| group.iter().any(is_down)) {
            return None;
        }

        if key.vk == LOCK {
            return Some(Outcome {
                lock_all: true,
                pointer: self.come_home(self.left_at),
                ..SWALLOW
            });
        }
        if key.vk == HOME {
            self.surprised = None;
            return Some(Outcome {
                pointer: self.come_home(self.left_at),
                ..SWALLOW
            });
        }
        if key.vk == PIN {
            let id = self.focus()?;
            let is_repeat = std::mem::replace(&mut self.pinning, true);
            return Some(Outcome {
                pin: (!is_repeat).then_some(id),
                ..SWALLOW
            });
        }
        let (_, side) = ARROWS.iter().find(|(vk, _)| *vk == key.vk)?;
        let from = self.focus().unwrap_or(self.me);
        let pointer = match self.neighbor(from, *side) {
            Some(next) if next == self.me => self.come_home(self.left_at),
            Some(next) => self.go_to(next, Desktop::center),
            None => None,
        };
        Some(Outcome { pointer, ..SWALLOW })
    }

    fn neighbor(&self, from: DeviceId, side: Side) -> Option<DeviceId> {
        self.layout.neighbor(from, side, |id| {
            *id == self.me || self.peers.contains_key(id)
        })
    }

    /// The same for the pointer when it crosses an edge. A screen that stays here belongs to this
    /// device then, whatever the arrangement says. Behind it is what is next to this device, and
    /// from elsewhere, the pointer gets to the monitors of this device.
    fn across(&self, from: DeviceId, side: Side) -> Option<DeviceId> {
        let next = |start| {
            self.layout.neighbor(start, side, |id| {
                if self.is_here(*id) {
                    !self.is_here(from)
                } else {
                    self.peers.contains_key(id)
                }
            })
        };
        if self.is_here(from) {
            // Some may only be next to the other device.
            next(self.me).or_else(|| next(from))
        } else {
            next(from)
        }
    }

    /// Whether this is the device itself, or one whose screen stays on a monitor of it.
    fn is_here(&self, id: DeviceId) -> bool {
        id == self.me || self.pins.contains_key(&id)
    }

    /// How the screen of a device lies on the monitor that always shows it, if there is one. That
    /// is its main screen, which is the first one.
    fn fit(&self, id: DeviceId) -> Option<Fit> {
        let screen = self.peers.get(&id)?.desktop.screens.first()?;
        Some(Fit::new(*screen, *self.pins.get(&id)?))
    }

    /// If this position, or the nearest one on a monitor, shows the screen of another device: which
    /// one, and where that is there.
    fn pinned_at(&self, at: Point) -> Option<(DeviceId, Point)> {
        if self.pins.is_empty() {
            return None;
        }
        let at = self.monitors.clamp(at);
        let (id, _) = self.pins.iter().find(|(_, monitor)| monitor.contains(at))?;
        Some((*id, self.fit(*id)?.there(at)))
    }

    /// From this device to another one.
    fn leave(&mut self, next: DeviceId, from: Point, entry: impl Fn(&Desktop) -> Point) -> Outcome {
        self.left_at = self.desktop.clamp(from);
        let mut pointer = self.go_to(next, entry);
        if self.dragging.is_some() {
            let (x, y) = self.left_at;
            pointer = Some(Pointer::HideAt(x as i32, y as i32));
        }
        Outcome {
            pointer,
            drag: self.dragging.map(|token| (next, token)),
            ..SWALLOW
        }
    }

    fn go_to(&mut self, id: DeviceId, entry: impl Fn(&Desktop) -> Point) -> Option<Pointer> {
        let peer = self.peers.get(&id)?;
        let at = entry(&peer.desktop);
        let was_here = self.focus == Focus::Here;
        self.send(Msg::Leave);
        self.held_there.clear();
        self.surprised = None;
        self.on_pinned = self.pins.contains_key(&id);
        self.focus = Focus::On { id, at };
        self.send(Msg::Enter {
            x: at.0 as i32,
            y: at.1 as i32,
        });
        if let Some(token) = self.dragging {
            let (x, y) = (at.0 as i32, at.1 as i32);
            self.send(Msg::Drag { token, x, y });
        }
        was_here.then_some(Pointer::Hide)
    }

    /// From another device to this position on the monitors of this one. That can be the screen of
    /// yet another one.
    fn arrive(&mut self, at: Point) -> Outcome {
        let pointer = match self.pinned_at(at) {
            Some((next, at)) => self.go_to(next, |_| at),
            None => self.come_home(at),
        };
        let drag = self.dragging.zip(self.focus());
        Outcome {
            pointer,
            drag: drag.map(|(token, on)| (on, token)),
            ..SWALLOW
        }
    }

    fn come_home(&mut self, at: Point) -> Option<Pointer> {
        if self.focus == Focus::Here {
            return None;
        }
        self.send(Msg::Leave);
        self.focus = Focus::Here;
        // The monitor it was on may show another device's screen by now.
        let at = self.desktop.clamp(at);
        Some(Pointer::ShowAt(at.0 as i32, at.1 as i32))
    }

    /// Dragging a window or selecting text must not carry the pointer off, but files can be
    /// taken along.
    fn may_leave(&mut self, dragging: impl Fn() -> bool) -> bool {
        if !self.is_button_held() {
            return true;
        }
        if self.dragging.is_none() && self.held_here.contains(&LEFT) && dragging() {
            self.dragging = Some(random_u64());
        }
        self.dragging.is_some()
    }

    /// Whether any button of the mouse is held down, here or there.
    pub fn is_button_held(&self) -> bool {
        self.held_here
            .iter()
            .chain(&self.held_there)
            .any(|h| matches!(h, Held::Button(_)))
    }

    /// Sends to the device the pointer is on, if any.
    fn send(&self, message: Msg) {
        if let Some(peer) = self.focus().and_then(|id| self.peers.get(&id)) {
            peer.outbox.push(message);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{geometry::Screen, outbox::Next};
    use std::time::Duration;

    const A: DeviceId = DeviceId([1; 32]);
    const B: DeviceId = DeviceId([2; 32]);
    const C: DeviceId = DeviceId([3; 32]);

    fn desktop(w: i32, h: i32, scale: f32) -> Desktop {
        Desktop {
            screens: vec![Screen {
                x: 0,
                y: 0,
                w,
                h,
                scale,
            }],
        }
    }

    struct Rig {
        router: Router,
        b: Arc<Outbox>,
        c: Arc<Outbox>,
        dragging: bool,
    }

    /// A, B and C in a row, seen from A.
    fn rig() -> Rig {
        let mut layout = Layout::default();
        layout.add(A, B);
        layout.add(A, C);
        let mut router = Router::new(A, desktop(1920, 1080, 1.0), layout, true);
        let (b, c) = (Arc::new(Outbox::default()), Arc::new(Outbox::default()));
        router.set_peer(B, b.clone(), desktop(2560, 1440, 1.0));
        router.set_peer(C, c.clone(), desktop(1000, 1000, 2.0));
        Rig {
            router,
            b,
            c,
            dragging: false,
        }
    }

    impl Rig {
        fn go(&mut self, from: (i32, i32), to: (i32, i32)) -> Outcome {
            let dragging = self.dragging;
            self.router
                .handle(Event::Move { from, to }, || false, || dragging)
        }
        /// Relative movement while the local pointer is parked.
        fn push(&mut self, dx: i32, dy: i32) -> Outcome {
            self.go((960, 540), (960 + dx, 540 + dy))
        }
        fn pin(&mut self, pins: Pins) {
            assert_eq!(self.router.set_pins(pins, |_| true), None);
        }
        fn key(&mut self, vk: u16, down: bool) -> Outcome {
            let key = Key {
                vk,
                scan: 1,
                extended: false,
            };
            self.router
                .handle(Event::Key { key, down }, || false, || false)
        }
        fn button(&mut self, down: bool) -> Outcome {
            self.router.handle(
                Event::Button {
                    button: Button::Left,
                    down,
                },
                || false,
                || false,
            )
        }
        /// As if this much time had passed.
        fn wait(&mut self, seconds: u64) {
            let times = [&mut self.router.typed, &mut self.router.pinned_gone];
            for at in times.into_iter().flatten() {
                *at -= Duration::from_secs(seconds);
            }
        }
    }

    fn drain(outbox: &Outbox) -> Vec<Msg> {
        let mut all = vec![];
        while let Next::Message(m) = outbox.pop(Duration::ZERO) {
            all.push(m);
        }
        all
    }

    #[test]
    fn crossing_the_edge_and_coming_back() {
        let mut r = rig();
        assert_eq!(r.go((100, 100), (110, 100)), PASS);
        let out = r.go((1919, 540), (1930, 540));
        assert_eq!(
            out,
            Outcome {
                pointer: Some(Pointer::Hide),
                ..SWALLOW
            }
        );
        assert_eq!(r.router.focus(), Some(B));
        assert!(matches!(drain(&r.b)[..], [Msg::Enter { x: 0, y: 720 }]));

        r.push(100, 5);
        assert_eq!(drain(&r.b), [Msg::Input(Input::Move { x: 100, y: 725 })]);
        assert_eq!(r.router.position(), Some((B, (100, 725))));

        let out = r.push(-200, 0);
        assert!(
            matches!(out.pointer, Some(Pointer::ShowAt(1919, 543))),
            "{out:?}"
        );
        assert_eq!(drain(&r.b), [Msg::Leave]);
        assert_eq!(r.router.focus(), None);
        assert_eq!(r.router.position(), None);
    }

    #[test]
    fn continues_to_a_third_device() {
        let mut r = rig();
        r.go((1919, 540), (1930, 540));
        r.push(2559, 0);
        let out = r.push(50, 0);
        assert_eq!(out, SWALLOW, "the pointer is already hidden");
        assert_eq!(r.router.focus(), Some(C));
        assert_eq!(drain(&r.b).last(), Some(&Msg::Leave));
        assert!(matches!(drain(&r.c)[..], [Msg::Enter { x: 0, .. }]));
        // C has twice the pixel density, so the pointer covers twice the pixels.
        r.push(10, 0);
        assert!(matches!(
            drain(&r.c)[..],
            [Msg::Input(Input::Move { x: 20, .. })]
        ));
    }

    #[test]
    fn nothing_happens_without_a_neighbor() {
        let mut r = rig();
        assert_eq!(r.go((0, 540), (-5, 540)), PASS);
        let _ = r.router.remove_peer(B);
        let _ = r.router.remove_peer(C);
        assert_eq!(r.go((1919, 540), (1930, 540)), PASS);
    }

    #[test]
    fn confined_pointers_and_drags_stay_put() {
        let mut r = rig();
        let e = Event::Move {
            from: (1919, 540),
            to: (1930, 540),
        };
        assert_eq!(r.router.handle(e, || true, || false), PASS);
        r.button(true);
        assert_eq!(r.go((1919, 540), (1930, 540)), PASS);
        r.button(false);
        assert!(r.go((1919, 540), (1930, 540)).swallow);
    }

    #[test]
    fn files_are_dragged_along() {
        let mut r = rig();
        r.button(true);
        r.dragging = true;
        let out = r.go((1919, 540), (1930, 540));
        assert_eq!(out.pointer, Some(Pointer::HideAt(1919, 540)));
        let Some((B, token)) = out.drag else {
            panic!("{out:?}")
        };
        let enter = Msg::Enter { x: 0, y: 720 };
        let drag = Msg::Drag {
            token,
            x: 0,
            y: 720,
        };
        assert_eq!(drain(&r.b), [enter.clone(), drag.clone()]);

        // Coming back takes the files away again.
        assert!(r.push(-50, 0).drag.is_none());
        assert_eq!(drain(&r.b), [Msg::Leave]);
        r.go((1919, 540), (1930, 540));
        assert_eq!(drain(&r.b), [enter, drag]);

        // On to the third device.
        r.push(2559, 0);
        assert_eq!(r.push(50, 0).drag, Some((C, token)));
        assert_eq!(drain(&r.b).last(), Some(&Msg::Leave));
        assert!(matches!(
            drain(&r.c)[..],
            [Msg::Enter { .. }, Msg::Drag { .. }]
        ));

        // The release ends the drag here and drops the files there.
        assert_eq!(r.button(false), PASS);
        let release = Input::Button {
            button: Button::Left,
            down: false,
        };
        assert_eq!(drain(&r.c), [Msg::Input(release)]);
        assert_eq!(r.button(true), SWALLOW);
        assert_eq!(r.push(-3000, 0), SWALLOW, "an ordinary press stays there");
    }

    #[test]
    fn keys_are_released_where_they_were_pressed() {
        let mut r = rig();
        const SHIFT: u16 = 0xA0;
        assert_eq!(r.key(SHIFT, true), PASS);
        r.go((1919, 540), (1930, 540));
        drain(&r.b);
        assert_eq!(r.key(SHIFT, true), SWALLOW, "repeat stays quiet");
        assert_eq!(
            r.key(SHIFT, false),
            PASS,
            "released here, where it was pressed"
        );
        assert_eq!(drain(&r.b), []);

        assert_eq!(r.key(0x41, true), SWALLOW);
        assert_eq!(drain(&r.b).len(), 1);
        r.push(-50, 0);
        assert_eq!(r.key(0x41, false), SWALLOW, "already released there");
        assert_eq!(r.key(0x41, true), PASS);
    }

    const LEFT_MONITOR: Screen = Screen {
        x: 0,
        y: 0,
        w: 1920,
        h: 1080,
        scale: 1.0,
    };
    const RIGHT_MONITOR: Screen = Screen {
        x: 1920,
        ..LEFT_MONITOR
    };

    /// The same devices, but A has a second monitor on the right that always shows B.
    fn pinned_rig() -> Rig {
        let mut r = rig();
        r.router.set_monitors(Desktop {
            screens: vec![LEFT_MONITOR, RIGHT_MONITOR],
        });
        r.pin([(B, RIGHT_MONITOR)].into());
        assert_eq!(r.router.desktop().screens, [LEFT_MONITOR]);
        r
    }

    #[test]
    fn a_pinned_screen_is_like_a_second_monitor() {
        let mut r = pinned_rig();
        // B's screen has 4 pixels for every 3 of the monitor.
        let out = r.go((1919, 300), (1950, 300));
        assert_eq!(out.pointer, Some(Pointer::Hide));
        assert_eq!(drain(&r.b), [Msg::Enter { x: 40, y: 400 }]);
        r.push(30, 30);
        assert_eq!(r.router.position(), Some((B, (80, 440))), "just as quick");
        let out = r.push(-70, 0);
        assert_eq!(out.pointer, Some(Pointer::ShowAt(1910, 330)));
        assert_eq!(r.router.focus(), None);

        // Up to the corners, unlike an edge that leads to another device.
        assert!(r.go((1919, 0), (1925, 0)).swallow);
        assert!(matches!(
            r.push(-20, 0).pointer,
            Some(Pointer::ShowAt(_, 0))
        ));
    }

    #[test]
    fn a_pinned_screen_is_where_its_monitor_is() {
        // In the arrangement, B is on the right, but the monitor that shows it is on the left.
        let mut r = pinned_rig();
        let far_left = Screen {
            x: -1920,
            ..LEFT_MONITOR
        };
        r.router.set_monitors(Desktop {
            screens: vec![LEFT_MONITOR, far_left],
        });
        assert_eq!(r.router.desktop().screens.len(), 2, "it was moved");
        r.pin([(B, far_left)].into());
        r.go((0, 540), (-5, 540));
        assert_eq!(r.router.focus(), Some(B));
        r.push(50, 0);
        assert_eq!(r.router.focus(), None);
        // The edge on the right is free for the device behind it.
        r.go((1919, 540), (1930, 540));
        assert_eq!(r.router.focus(), Some(C));
        let out = r.push(-50, 0);
        assert_eq!(r.router.focus(), None, "and leads back to the same edge");
        assert!(matches!(out.pointer, Some(Pointer::ShowAt(1919, _))));
    }

    #[test]
    fn other_devices_are_still_reached_from_a_pinned_screen() {
        let mut r = pinned_rig();
        r.go((1919, 540), (1950, 540));
        r.push(1880, 0);
        assert_eq!(r.router.focus(), Some(B));
        r.push(50, 0);
        assert_eq!(r.router.focus(), Some(C), "where no other monitor is");
        let _ = r.router.release();
        let _ = r.router.remove_peer(C);
        r.go((1919, 540), (1950, 540));
        r.push(5000, 0);
        assert_eq!(r.router.position(), Some((B, (2559, 720))), "it ends there");
    }

    #[test]
    fn two_pinned_screens_next_to_each_other() {
        let mut r = pinned_rig();
        let third = Screen {
            x: 3840,
            ..LEFT_MONITOR
        };
        r.router.set_monitors(Desktop {
            screens: vec![LEFT_MONITOR, RIGHT_MONITOR, third],
        });
        r.pin([(B, RIGHT_MONITOR), (C, third)].into());
        r.go((1919, 540), (1950, 540));
        assert_eq!(r.router.focus(), Some(B));
        r.push(3000, 0);
        assert_eq!(r.router.focus(), Some(C));
        r.push(-1000, 0);
        assert_eq!(r.router.focus(), Some(B));
        r.push(-3000, 0);
        assert_eq!(r.router.focus(), None);
    }

    #[test]
    fn pinned_screens_do_not_need_switching_at_the_edges() {
        let mut r = pinned_rig();
        r.router.switch_at_edges = false;
        assert!(r.go((1919, 540), (1950, 540)).swallow);
        assert!(r.push(-50, 0).pointer.is_some());
        assert_eq!(r.go((500, 0), (500, -20)), PASS);
    }

    #[test]
    fn windows_are_not_dragged_behind_a_pinned_screen() {
        let mut r = pinned_rig();
        r.button(true);
        let out = r.go((1900, 540), (1950, 545));
        assert!(out.swallow);
        assert_eq!(out.pointer, Some(Pointer::KeepAt(1919, 545)));
        // A game that holds the pointer wants to know about every movement.
        let (from, to) = ((1900, 540), (1950, 545));
        let out = r.router.handle(Event::Move { from, to }, || true, || false);
        assert_eq!(out, PASS);
        r.button(false);

        r.button(true);
        r.dragging = true;
        let out = r.go((1900, 540), (1950, 540));
        assert_eq!(out.pointer, Some(Pointer::HideAt(1900, 540)));
        assert!(matches!(out.drag, Some((B, _))), "files can be taken there");
        r.button(false);

        // The same on the other device: what is dragged there stays there.
        assert_eq!(r.button(true), SWALLOW);
        r.push(-500, 0);
        assert_eq!(r.router.position(), Some((B, (0, 720))));
    }

    #[test]
    fn a_pointer_behind_a_pinned_screen_gets_on_it() {
        let mut r = rig();
        r.router.set_monitors(Desktop {
            screens: vec![LEFT_MONITOR, RIGHT_MONITOR],
        });
        assert_eq!(r.go((2880, 540), (2883, 540)), PASS);
        r.pin([(B, RIGHT_MONITOR)].into());
        assert!(r.go((2880, 540), (2883, 540)).swallow);
        assert_eq!(r.router.position(), Some((B, (1284, 720))));
        // It was pinned while the pointer was there, so where it came from is not free any more.
        let back = r.router.release();
        assert_eq!(back, Some(Pointer::ShowAt(1919, 540)));
    }

    #[test]
    fn a_pinned_screen_that_is_gone_leaves_its_monitor() {
        let mut r = pinned_rig();
        r.go((1919, 540), (1950, 540));
        assert!(r.router.remove_peer(B).is_some());
        assert_eq!(r.router.desktop().screens.len(), 2);
        assert_eq!(r.go((1919, 540), (1950, 540)), PASS);

        let mut r = pinned_rig();
        r.router.set_monitors(Desktop {
            screens: vec![RIGHT_MONITOR],
        });
        assert_eq!(
            r.router.desktop().screens,
            [RIGHT_MONITOR],
            "the only one that is left is needed here"
        );
    }

    #[test]
    fn the_pointer_is_not_left_behind_when_a_pin_ends() {
        let over = |switch_at_edges| {
            let mut r = pinned_rig();
            r.router.switch_at_edges = switch_at_edges;
            r.go((1919, 540), (1950, 540));
            assert_eq!(r.router.focus(), Some(B));
            r
        };
        let back = Some(Pointer::ShowAt(1919, 540));
        // The screen is gone, for example because the other device was locked.
        let mut r = over(true);
        assert_eq!(r.router.set_pins(Pins::new(), |_| false), back);
        // It was unpinned: the screen stays until the pointer leaves, if it can.
        let mut r = over(true);
        r.pin(Pins::new());
        assert_eq!(r.router.focus(), Some(B));
        assert_eq!(
            r.router.set_pins(Pins::new(), |_| false),
            None,
            "it is an ordinary visit now"
        );
        let mut r = over(false);
        assert_eq!(r.router.set_pins(Pins::new(), |_| true), back);
        // The monitor is gone first.
        let mut r = over(true);
        r.router.set_monitors(desktop(1920, 1080, 1.0));
        assert_eq!(r.router.set_pins(Pins::new(), |_| false), back);
        // Ordinary visits are not affected.
        let mut r = rig();
        r.go((1919, 540), (1930, 540));
        assert_eq!(r.router.set_pins(Pins::new(), |_| false), None);
        assert_eq!(r.router.focus(), Some(B));
    }

    #[test]
    fn a_pinned_screen_is_not_in_the_way_of_other_devices() {
        // B is above this device, C on the right, and B's screen on the monitor on the right.
        let mut r = pinned_rig();
        let mut layout = Layout::default();
        layout.add(A, C);
        layout.cells.insert(B, (0, -1));
        r.router.set_layout(layout.clone());
        r.go((1919, 540), (1950, 540));
        assert_eq!(r.router.focus(), Some(B));
        r.push(5000, 0);
        assert_eq!(r.router.focus(), Some(C), "past its monitor");
        r.push(-50, 0);
        assert_eq!(r.router.focus(), Some(B), "and back over it");
        let out = r.push(-5000, 0);
        assert!(matches!(out.pointer, Some(Pointer::ShowAt(..))));

        // C can only be reached from there, and also leads back.
        layout.cells.insert(C, (0, -2));
        layout.cells.insert(B, (1, 0));
        layout.cells.insert(C, (1, 1));
        r.router.set_layout(layout);
        r.go((1919, 540), (1950, 540));
        r.push(0, 5000);
        assert_eq!(r.router.focus(), Some(C));
        r.push(0, -5000);
        assert_ne!(r.router.focus(), Some(C));
    }

    #[test]
    fn the_pointer_stays_on_a_device_that_loses_a_monitor() {
        let mut r = rig();
        let (left, right) = (LEFT_MONITOR, RIGHT_MONITOR);
        let both = vec![left, right];
        let of = |screens| Desktop { screens };
        r.router.set_peer(B, r.b.clone(), of(both));
        r.go((1919, 540), (1930, 540));
        r.push(3000, 0);
        assert_eq!(r.router.position(), Some((B, (3000, 540))));
        r.router.set_peer(C, r.c.clone(), desktop(800, 600, 1.0));
        assert_eq!(r.router.position(), Some((B, (3000, 540))));
        r.router.set_peer(B, r.b.clone(), of(vec![left]));
        r.push(-1, 0);
        assert_eq!(r.router.position(), Some((B, (1918, 540))));
    }

    #[test]
    fn a_shortcut_pins_the_screen_that_the_pointer_is_on() {
        const P: u16 = 0x50;
        let mut r = rig();
        for vk in [0xA2, 0xA4, 0xA0] {
            r.key(vk, true);
        }
        assert_eq!(r.key(P, true), PASS, "this device has nothing to pin");
        r.key(P, false);
        r.go((1919, 540), (1930, 540));
        drain(&r.b);
        for _ in 0..2 {
            assert_eq!(r.key(P, true).pin, Some(B));
            assert_eq!(r.key(P, true), SWALLOW, "once until it is released");
            r.key(P, false);
        }
        r.key(P, true);
        for vk in [0xA2, 0xA4, 0xA0] {
            r.key(vk, false);
            assert_eq!(r.key(P, true), SWALLOW, "it still repeats");
        }
        r.key(P, false);
        assert_eq!(drain(&r.b), [], "no part of the shortcut is sent");
        r.key(P, true);
        assert_eq!(drain(&r.b).len(), 1, "now it is an ordinary key");
    }

    #[test]
    fn a_press_in_between_is_released_there() {
        let mut r = pinned_rig();
        r.go((1919, 540), (1950, 540));
        drain(&r.b);
        r.router.keep_press(Button::Left);
        assert!(!r.router.is_button_held(), "nothing is being dragged");
        assert_eq!(r.button(false), SWALLOW);
        assert_eq!(drain(&r.b), []);
        assert_eq!(r.button(true), SWALLOW);
        assert_eq!(drain(&r.b).len(), 1, "the next one is an ordinary one");
        assert_eq!(r.button(false), SWALLOW);

        r.router.keep_press(Button::Left);
        assert!(r.router.release().is_some());
        assert_eq!(r.button(false), SWALLOW, "also if the pointer is back");
        assert_eq!(r.button(true), PASS);
    }

    #[test]
    fn what_is_typed_when_a_screen_disappears_does_not_go_elsewhere() {
        const KEYS: [u16; 3] = [0x41, 0x42, 0x43];
        let typing = |pinned: bool| {
            let mut r = rig();
            if pinned {
                let (left, right) = (desktop(1920, 1080, 1.0), desktop(1920, 1080, 1.0));
                let right = Screen {
                    x: 1920,
                    ..right.screens[0]
                };
                r.router.set_monitors(Desktop {
                    screens: vec![left.screens[0], right],
                });
                r.pin([(B, right)].into());
            }
            r.go((1919, 540), (1930, 540));
            assert_eq!(r.router.focus(), Some(B));
            assert_eq!(r.key(KEYS[0], true), SWALLOW);
            // The connection is lost, or there is nothing to see any more.
            let pointer = if pinned {
                r.router.set_pins(Pins::new(), |_| false)
            } else {
                r.router.remove_peer(B)
            };
            assert!(matches!(pointer, Some(Pointer::ShowAt(..))));
            r
        };
        for pinned in [false, true] {
            let mut r = typing(pinned);
            assert_eq!(r.key(KEYS[0], true), SWALLOW, "it repeats");
            assert_eq!(r.key(KEYS[1], true), SWALLOW);
            assert_eq!(r.go((1919, 540), (1917, 541)), PASS, "the table shakes");
            assert_eq!(r.key(KEYS[1], false), SWALLOW);
            assert_eq!(r.key(KEYS[1], true), SWALLOW);
            assert_eq!(r.key(KEYS[1], false), SWALLOW);
            // The user moves the mouse, so they know where they are.
            assert_eq!(r.go((1917, 541), (1890, 541)), PASS);
            assert_eq!(r.key(KEYS[1], true), PASS);
            assert_eq!(r.key(KEYS[1], false), PASS);
            assert_eq!(r.key(KEYS[0], true), SWALLOW, "still the same press");
            assert_eq!(r.key(KEYS[0], false), SWALLOW);
            assert_eq!(r.key(KEYS[0], true), PASS);

            let mut r = typing(pinned);
            assert_eq!(r.button(true), PASS);
            assert_eq!(r.key(KEYS[1], true), PASS, "a click is as good");

            let mut r = typing(pinned);
            r.wait(if pinned { 31 } else { 3 });
            assert_eq!(r.key(KEYS[1], true), PASS, "and so is a pause");
            assert_eq!(r.key(KEYS[2], true), PASS);

            let mut r = typing(pinned);
            r.router.forget_held();
            assert_eq!(r.key(KEYS[1], true), PASS, "it was locked meanwhile");
        }
        // Whoever comes back on their own goes on typing here.
        let mut r = rig();
        r.go((1919, 540), (1930, 540));
        r.key(KEYS[0], true);
        r.key(KEYS[0], false);
        r.push(-200, 0);
        assert_eq!(r.key(KEYS[1], true), PASS);
    }

    #[test]
    fn a_pin_does_not_end_up_here_after_a_pinned_screen_is_gone() {
        const DIGITS: [u16; 3] = [0x31, 0x32, 0x33];
        // Whatever the reason is.
        let ways: [fn(&mut Router) -> Option<Pointer>; 5] = [
            |router| router.set_pins(Pins::new(), |_| false),
            |router| router.remove_peer(B),
            |router| {
                // It is not pinned any more, but the user has only unpinned another one.
                router.switch_at_edges = false;
                router.unpinning = Some(C);
                router.set_pins(Pins::new(), |_| true)
            },
            |router| {
                // It was disappearing already when the user unpinned it.
                router.unpinning = Some(B);
                router.set_pins(Pins::new(), |_| false)
            },
            |router| {
                router.set_monitors(desktop(1920, 1080, 1.0));
                router.set_pins(Pins::new(), |_| false)
            },
        ];
        let runs = (0..ways.len()).flat_map(|way| [(way, false), (way, true)]);
        for (way, was_typing) in runs {
            let gone = || {
                let mut r = pinned_rig();
                r.go((1919, 540), (1950, 540));
                if was_typing {
                    assert_eq!(r.key(DIGITS[0], true), SWALLOW);
                    assert_eq!(r.key(DIGITS[0], false), SWALLOW);
                }
                // This opens the field for the PIN.
                assert_eq!(r.button(true), SWALLOW);
                assert_eq!(r.button(false), SWALLOW);
                r.wait(60);
                let pointer = ways[way](&mut r.router);
                assert_eq!(pointer, Some(Pointer::ShowAt(1919, 540)), "way {way}");
                r.wait(3);
                r
            };
            let mut r = gone();
            assert_eq!(r.key(DIGITS[0], true), SWALLOW, "way {way}");
            assert_eq!(r.key(DIGITS[0], false), SWALLOW);
            r.wait(29);
            assert_eq!(r.key(DIGITS[1], true), SWALLOW, "each one counts");
            assert_eq!(r.key(DIGITS[1], false), SWALLOW);
            r.wait(31);
            assert_eq!(r.key(DIGITS[2], true), PASS);
            assert_eq!(r.key(DIGITS[2], false), PASS);

            let mut r = gone();
            r.wait(28);
            assert_eq!(r.key(DIGITS[0], true), PASS, "it is over without any, too");

            // The mouse is enough at once.
            let mut r = gone();
            assert_eq!(r.key(DIGITS[0], true), SWALLOW);
            assert_eq!(r.go((1919, 540), (1892, 540)), PASS);
            assert_eq!(r.key(DIGITS[1], true), PASS);
            let mut r = gone();
            assert_eq!(r.button(true), PASS);
            assert_eq!(r.key(DIGITS[0], true), PASS);
        }

        // What was typed before does not make it shorter, and is let go of as usual.
        let mut r = pinned_rig();
        assert_eq!(r.key(DIGITS[0], true), PASS);
        r.go((1919, 540), (1950, 540));
        assert_eq!(r.key(DIGITS[1], true), SWALLOW);
        r.wait(20);
        assert!(r.router.remove_peer(B).is_some());
        r.wait(20);
        assert_eq!(r.key(DIGITS[0], false), PASS, "it was pressed here");
        assert_eq!(r.key(DIGITS[1], false), SWALLOW, "and this one there");
        assert_eq!(r.key(DIGITS[2], true), SWALLOW);
    }

    #[test]
    fn typing_goes_on_here_if_a_pinned_screen_stays_without_the_pointer() {
        // Another device's pointer has come here, and the pinned screen is still there.
        let visited = |seconds| {
            let mut r = pinned_rig();
            r.go((1919, 540), (1950, 540));
            if let Some(seconds) = seconds {
                assert_eq!(r.key(0x31, true), SWALLOW);
                assert_eq!(r.key(0x31, false), SWALLOW);
                r.wait(seconds);
            }
            assert_eq!(r.router.release(), Some(Pointer::ShowAt(1919, 540)));
            assert!(r.router.is_taken(&RIGHT_MONITOR));
            r
        };
        let mut r = visited(None);
        assert_eq!(r.key(0x32, true), PASS, "nothing was typed there");
        let mut r = visited(Some(3));
        assert_eq!(r.key(0x32, true), PASS);

        let mut r = visited(Some(0));
        assert_eq!(r.key(0x32, true), SWALLOW, "they are still typing");
        assert_eq!(r.key(0x32, false), SWALLOW);
        r.wait(3);
        assert_eq!(r.key(0x32, true), PASS);
    }

    #[test]
    fn typing_goes_on_here_soon_after_the_user_has_unpinned_a_screen() {
        let unpinned = |was_typing: bool| {
            let mut r = pinned_rig();
            r.router.switch_at_edges = false;
            r.go((1919, 540), (1950, 540));
            if was_typing {
                assert_eq!(r.key(0x31, true), SWALLOW);
                assert_eq!(r.key(0x31, false), SWALLOW);
            }
            r.router.unpinning = Some(B);
            let pointer = r.router.set_pins(Pins::new(), |_| true);
            assert_eq!(pointer, Some(Pointer::ShowAt(1919, 540)));
            r.router.unpinning = None;
            r
        };
        let mut r = unpinned(false);
        assert_eq!(r.key(0x32, true), PASS, "nothing was typed there");

        let mut r = unpinned(true);
        assert_eq!(r.key(0x32, true), SWALLOW, "they are still typing");
        assert_eq!(r.key(0x32, false), SWALLOW);
        r.wait(3);
        assert_eq!(r.key(0x32, true), PASS);
    }

    #[test]
    fn a_screen_that_is_not_pinned_does_not_stop_typing_for_long() {
        // It is an ordinary visit, also if there was a pinned screen right before it.
        let visit = || {
            let mut r = pinned_rig();
            r.go((1919, 540), (1950, 540));
            assert!(r.router.remove_peer(B).is_some());
            r.go((3839, 540), (3850, 540));
            assert_eq!(r.router.focus(), Some(C));
            r
        };
        let mut r = visit();
        assert!(r.router.remove_peer(C).is_some());
        assert_eq!(r.key(0x31, true), PASS, "nothing was typed");

        let mut r = visit();
        r.key(0x31, true);
        r.key(0x31, false);
        assert!(r.router.remove_peer(C).is_some());
        r.wait(1);
        assert_eq!(r.key(0x31, true), SWALLOW);
        assert_eq!(r.key(0x31, false), SWALLOW);
        r.wait(3);
        assert_eq!(r.key(0x31, true), PASS);

        // The same if it was unpinned, and stayed until now.
        let mut r = pinned_rig();
        r.go((1919, 540), (1950, 540));
        r.pin(Pins::new());
        assert!(r.router.remove_peer(B).is_some());
        assert_eq!(r.key(0x31, true), PASS);
    }

    #[test]
    fn losing_the_connection_returns_the_pointer() {
        let mut r = rig();
        r.go((1919, 540), (1930, 540));
        assert_eq!(r.router.remove_peer(C), None);
        assert_eq!(r.router.remove_peer(B), Some(Pointer::ShowAt(1919, 540)));
        assert_eq!(r.key(0x41, true), PASS);
    }

    #[test]
    fn shortcuts_move_between_devices() {
        let mut r = rig();
        r.router.switch_at_edges = false;
        assert_eq!(r.go((1919, 540), (1930, 540)), PASS);
        for vk in [0xA2, 0xA4, 0xA0] {
            r.key(vk, true);
        }
        assert_eq!(r.key(0x27, true).pointer, Some(Pointer::Hide));
        assert_eq!(r.router.focus(), Some(B));
        r.key(0x27, false);
        assert!(
            matches!(drain(&r.b)[..], [Msg::Enter { .. }]),
            "no part of the shortcut is sent"
        );
        r.key(0x27, true);
        assert_eq!(r.router.focus(), Some(C));
        assert!(matches!(
            r.key(0x24, true).pointer,
            Some(Pointer::ShowAt(..))
        ));
        assert_eq!(r.router.focus(), None);
        assert!(r.key(0x4C, true).lock_all);
        for vk in [0xA2, 0xA4, 0xA0] {
            assert_eq!(r.key(vk, false), PASS);
        }
        assert_eq!(r.key(0x27, true), PASS);
    }

    #[test]
    fn shortcut_works_with_modifiers_pressed_on_the_other_device() {
        let mut r = rig();
        r.go((1919, 540), (1930, 540));
        for vk in [0xA2, 0xA4, 0xA0] {
            assert_eq!(r.key(vk, true), SWALLOW);
        }
        assert!(matches!(
            r.key(0x24, true).pointer,
            Some(Pointer::ShowAt(..))
        ));
        for vk in [0xA2, 0xA4, 0xA0] {
            assert_eq!(r.key(vk, false), SWALLOW);
        }
    }
}
