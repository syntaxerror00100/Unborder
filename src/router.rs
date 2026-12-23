//! Decides where input goes. Every local mouse and key event passes through `handle`,
//! which either leaves it alone or sends it to the device the pointer is currently on.
//!
//! The device whose mouse is being moved does all the thinking. The others only replay
//! what they are sent, which keeps them simple and the pointer responsive.

use crate::{
    geometry::{Desktop, Point, Side},
    id::{DeviceId, random_u64},
    layout::Layout,
    outbox::Outbox,
    proto::{Button, Input, Key, Msg},
};
use std::{
    collections::{HashMap, HashSet},
    sync::Arc,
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
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Pointer {
    Hide,
    /// Without moving it away, because a drag is going on.
    HideAt(i32, i32),
    ShowAt(i32, i32),
}

const PASS: Outcome = Outcome {
    swallow: false,
    pointer: None,
    lock_all: false,
    drag: None,
};
const SWALLOW: Outcome = Outcome {
    swallow: true,
    pointer: None,
    lock_all: false,
    drag: None,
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

const LEFT: Held = Held::Button(Button::Left);

pub struct Router {
    me: DeviceId,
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
    /// Identifies what is being dragged across devices, while the left button is held. It
    /// was pressed here, so its release ends the drag here, and drops the files there.
    dragging: Option<u64>,
    pub switch_at_edges: bool,
}

impl Router {
    pub fn new(me: DeviceId, desktop: Desktop, layout: Layout, switch_at_edges: bool) -> Self {
        Self {
            me,
            left_at: desktop.center(),
            desktop,
            layout,
            peers: HashMap::new(),
            focus: Focus::Here,
            held_here: HashSet::new(),
            held_there: HashSet::new(),
            dragging: None,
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

    pub fn set_desktop(&mut self, desktop: Desktop) {
        self.desktop = desktop;
    }

    pub fn set_layout(&mut self, layout: Layout) {
        self.layout = layout;
    }

    /// A device can be reached once its screens are known.
    pub fn set_peer(&mut self, id: DeviceId, outbox: Arc<Outbox>, desktop: Desktop) {
        self.peers.insert(id, Peer { outbox, desktop });
    }

    #[must_use]
    pub fn remove_peer(&mut self, id: DeviceId) -> Option<Pointer> {
        self.peers.remove(&id);
        if self.focus() == Some(id) {
            self.come_home(self.left_at)
        } else {
            None
        }
    }

    /// Brings the pointer back to this device, if it is elsewhere.
    #[must_use]
    pub fn release(&mut self) -> Option<Pointer> {
        self.come_home(self.left_at)
    }

    /// Key releases are not seen while the screen is locked, so start over.
    pub fn forget_held(&mut self) {
        self.held_here.clear();
        self.held_there.clear();
        self.dragging = None;
    }

    /// `confined` tells whether a program is holding the pointer inside its window, and
    /// `dragging` whether something is being dragged that could be dropped elsewhere.
    pub fn handle(
        &mut self,
        event: Event,
        confined: impl Fn() -> bool,
        dragging: impl Fn() -> bool,
    ) -> Outcome {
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
                if down && let Some(outcome) = self.on_shortcut(key) {
                    return outcome;
                }
                self.on_press(
                    Held::Key(key.vk, key.extended),
                    down,
                    Input::Key { key, down },
                )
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
            if self.switch_at_edges
                && let Some(side) = self.desktop.exit(from, to)
                && let Some(next) = self.neighbor(self.me, side)
                && self.may_leave(dragging)
                && !confined()
            {
                self.left_at = self.desktop.clamp(from);
                let fraction = self.desktop.fraction(side, self.left_at);
                let mut pointer = self.go_to(next, |desktop| desktop.entry(side, fraction));
                if self.dragging.is_some() {
                    let (x, y) = self.left_at;
                    pointer = Some(Pointer::HideAt(x as i32, y as i32));
                }
                return Outcome {
                    pointer,
                    drag: self.dragging.map(|token| (next, token)),
                    ..SWALLOW
                };
            }
            return PASS;
        };

        let Some(peer) = self.peers.get(&id) else {
            return Outcome {
                pointer: self.release(),
                ..SWALLOW
            };
        };
        // Keep the same feel when the screens have different pixel densities.
        let speed = peer.desktop.scale() / self.desktop.scale();
        let target = (
            at.0 + (to.0 - from.0) * speed,
            at.1 + (to.1 - from.1) * speed,
        );

        if self.switch_at_edges
            && (self.dragging.is_some() || !self.is_button_held())
            && let Some(side) = peer.desktop.exit(at, target)
            && let Some(next) = self.neighbor(id, side)
        {
            let fraction = peer.desktop.fraction(side, at);
            let pointer = if next == self.me {
                self.come_home(self.desktop.entry(side, fraction))
            } else {
                self.go_to(next, |desktop| desktop.entry(side, fraction))
            };
            let drag = self.dragging.filter(|_| next != self.me);
            return Outcome {
                pointer,
                drag: drag.map(|token| (next, token)),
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

    /// Ctrl+Alt+Shift with an arrow moves to that side, Home comes back, L locks everything.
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
                pointer: self.release(),
                ..SWALLOW
            });
        }
        if key.vk == HOME {
            return Some(Outcome {
                pointer: self.release(),
                ..SWALLOW
            });
        }
        let (_, side) = ARROWS.iter().find(|(vk, _)| *vk == key.vk)?;
        let from = self.focus().unwrap_or(self.me);
        let pointer = match self.neighbor(from, *side) {
            Some(next) if next == self.me => self.release(),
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

    fn go_to(&mut self, id: DeviceId, entry: impl Fn(&Desktop) -> Point) -> Option<Pointer> {
        let peer = self.peers.get(&id)?;
        let at = entry(&peer.desktop);
        let was_here = self.focus == Focus::Here;
        self.send(Msg::Leave);
        self.held_there.clear();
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

    fn come_home(&mut self, at: Point) -> Option<Pointer> {
        if self.focus == Focus::Here {
            return None;
        }
        self.send(Msg::Leave);
        self.focus = Focus::Here;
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

    fn is_button_held(&self) -> bool {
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
