//! The menu at the top of another device's screen while it is shown here. It must not be in the way
//! of what is there, so it only slides in when the pointer rests at the edge for a moment. Until
//! then there is a small tab, so that it can be found.
//!
//! The other device knows nothing about it. It is drawn over the picture, and whoever clicks on it
//! does not click there.

use crate::{
    geometry::{Point, Screen},
    pins::Fit,
};
use std::time::{Duration, Instant};

/// Sizes at 96 DPI.
const WIDTH: f64 = 340.0;
const HEIGHT: f64 = 40.0;
const BUTTON: f64 = 88.0;
const MARGIN: f64 = 6.0;
const TAB_WIDTH: f64 = 48.0;
const TAB_HEIGHT: f64 = 9.0;
/// The pointer has to be this close to the edge, and within the width of the menu.
const EDGE: f64 = 5.0;
/// The menu stays if the pointer is only a little next to it.
const NEAR: f64 = 10.0;

/// How long the pointer has to rest at the edge. Somebody who wants to click on something there,
/// like the tab of a browser, is quicker.
const REST: Duration = Duration::from_millis(350);
/// How long the menu stays when the pointer has left it.
const LINGER: Duration = Duration::from_millis(500);
/// How long it shows up by itself to tell that it is there, or what has changed.
const GREETING: Duration = Duration::from_millis(2500);
const SLIDE: Duration = Duration::from_millis(140);
/// How often to draw it while it slides.
const FRAME: Duration = Duration::from_millis(8);

/// Left, top, right and bottom in pixels of the monitor.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Area {
    pub left: f32,
    pub top: f32,
    pub right: f32,
    pub bottom: f32,
}

/// What there is to draw.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Look {
    /// The tab that shows where the menu is.
    Tab(Area),
    Bar(Bar),
}

/// The menu itself.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Bar {
    /// All of it, some of which can still be above the picture.
    pub area: Area,
    pub button: Area,
    /// The upper edge of the picture. Nothing is drawn above it.
    pub top: f32,
    pub is_pinned: bool,
    /// The pointer is on the button.
    pub is_lit: bool,
}

/// A part of the menu that was clicked.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Part {
    Pin,
    Rest,
}

/// The pointer while it is on the other device.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Visitor {
    pub at: (i32, i32),
    /// A button is held down there.
    pub is_pressing: bool,
}

pub struct Menu {
    /// The monitor it is on, with the corner at zero.
    monitor: Screen,
    /// Whether there is anything to choose.
    is_useful: bool,
    is_pinned: bool,
    /// The screen of the other device that can be seen right now.
    screen: Option<Screen>,
    visitor: Option<Visitor>,
    /// A program there can hide the pointer, for example while a film is playing.
    is_pointer_hidden: bool,
    is_open: bool,
    /// When that has changed last.
    since: Option<Instant>,
    /// When it will change next, if the pointer stays where it is.
    due: Option<Instant>,
    /// Something at the edge was clicked, so that is what the pointer is there for.
    is_unwanted: bool,
    has_greeted: bool,
}

impl Menu {
    pub fn new(monitor: Screen) -> Self {
        Self {
            monitor: Screen {
                x: 0,
                y: 0,
                ..monitor
            },
            is_useful: false,
            is_pinned: false,
            screen: None,
            visitor: None,
            is_pointer_hidden: false,
            is_open: false,
            since: None,
            due: None,
            is_unwanted: false,
            has_greeted: false,
        }
    }

    pub fn set_useful(&mut self, is_useful: bool) {
        self.is_useful = is_useful;
    }

    /// The screen that can be seen now, if any.
    pub fn set_screen(&mut self, screen: Option<Screen>) {
        self.screen = screen;
    }

    /// While it is hidden, there is no tab, and the menu does not open by itself.
    pub fn hide_pointer(&mut self, is_hidden: bool) {
        self.is_pointer_hidden = is_hidden;
        if is_hidden && !self.is_open {
            self.due = None;
        }
    }

    pub fn follow(&mut self, visitor: Option<Visitor>, is_pinned: bool, now: Instant) {
        self.visitor = visitor;
        let has_changed = std::mem::replace(&mut self.is_pinned, is_pinned) != is_pinned;
        self.update(now);
        if has_changed && self.pointer().is_some() {
            self.greet(now); // It may have been the shortcut, and this confirms it.
        }
    }

    /// What it looks like now, and how long it stays like that. Nothing means that there is no
    /// menu, or that it stays until something else happens.
    pub fn look(&mut self, now: Instant) -> (Option<Look>, Option<Duration>) {
        self.update(now);
        let part = self.visible_part(now);
        let is_sliding = part != self.is_open as u8 as f64;
        let next = if is_sliding {
            Some(FRAME)
        } else {
            self.due.map(|due| due.saturating_duration_since(now))
        };
        let can_be_seen = part > 0.0 || !self.is_pointer_hidden;
        let look = self.pointer().filter(|_| can_be_seen).map(|(at, top)| {
            let hidden = (1.0 - part) * HEIGHT * self.scale();
            let [bar, button, tab] = self.areas(top);
            let place = |[left, top, right, bottom]: [f64; 4]| Area {
                left: left.round() as f32,
                top: (top - hidden).round() as f32,
                right: right.round() as f32,
                bottom: (bottom - hidden).round() as f32,
            };
            if part == 0.0 {
                let [left, top, right, bottom] = tab.map(|edge| edge.round() as f32);
                return Look::Tab(Area {
                    left,
                    top,
                    right,
                    bottom,
                });
            }
            Look::Bar(Bar {
                area: place(bar),
                button: place(button),
                top: top as f32,
                is_pinned: self.is_pinned,
                is_lit: !is_sliding && contains(button, at),
            })
        });
        (look, next)
    }

    /// A button is pressed. If that is on the menu, the other device must not know about it.
    pub fn press(&mut self, now: Instant) -> Option<Part> {
        self.update(now);
        let (at, top) = self.pointer()?;
        let [bar, button, tab] = self.areas(top);
        // Not while it slides in: that click was meant for what was there before.
        if self.visible_part(now) == 1.0 && contains(bar, at) {
            return Some(if contains(button, at) {
                Part::Pin
            } else {
                Part::Rest
            });
        }
        // Except for the tab, which may be clicked twice.
        (contains(tab, at) && !self.is_pointer_hidden).then(|| {
            self.is_unwanted = false;
            self.turn(true, now);
            Part::Rest
        })
    }

    fn greet(&mut self, now: Instant) {
        self.has_greeted = true;
        self.turn(true, now);
        self.due = Some(now + GREETING);
    }

    fn turn(&mut self, open: bool, now: Instant) {
        if self.is_open != open {
            self.is_open = open;
            self.since = Some(now);
        }
        self.due = None;
    }

    fn update(&mut self, now: Instant) {
        let Some((at, top)) = self.pointer() else {
            // There is nothing that it could be a menu for, or nobody who could use it.
            (self.is_open, self.since, self.due) = (false, None, None);
            self.is_unwanted = false;
            return;
        };
        if let Some(due) = self.due.filter(|due| *due <= now) {
            self.turn(!self.is_open, due);
        }
        if !self.has_greeted {
            self.greet(now);
        }

        let [bar, _, tab] = self.areas(top);
        let scale = self.scale();
        let is_pressing = self.visitor.is_some_and(|v| v.is_pressing);
        if self.is_open {
            let [left, top, right, bottom] = bar;
            let near = NEAR * scale;
            if is_pressing {
                self.turn(false, now); // Something is being dragged there.
                self.is_unwanted = true;
            } else if contains([left - near, top, right + near, bottom + near], at) {
                self.due = None;
            } else {
                self.due.get_or_insert(now + LINGER);
            }
            return;
        }
        let edge = [bar[0], top, bar[2], top + EDGE * scale];
        let is_at_edge = contains(edge, at) || contains(tab, at);
        self.is_unwanted = is_at_edge && (self.is_unwanted || is_pressing);
        if is_at_edge && !self.is_unwanted && !self.is_pointer_hidden {
            self.due.get_or_insert(now + REST);
        } else {
            self.due = None;
        }
    }

    /// Where the pointer is on the monitor, and where the picture starts. Nothing if there is no
    /// use for a menu.
    fn pointer(&self) -> Option<(Point, f64)> {
        let (visitor, screen) = (self.visitor?, self.screen?);
        let fit = Fit::new(screen, self.monitor);
        let at = (visitor.at.0 as f64, visitor.at.1 as f64);
        let top = fit.here((screen.x as f64, screen.y as f64)).1;
        (self.is_useful && fit.shows(at)).then(|| (fit.here(at), top))
    }

    fn scale(&self) -> f64 {
        self.monitor.scale as f64
    }

    /// The menu and its button when it is open, and the tab when it is not.
    fn areas(&self, top: f64) -> [[f64; 4]; 3] {
        let scale = self.scale();
        let (room, width) = (self.monitor.w as f64, WIDTH * scale);
        let width = width.min(room);
        let left = (room - width) / 2.0;
        let (right, bottom) = (left + width, top + HEIGHT * scale);
        let margin = MARGIN * scale;
        let button = [
            right - margin - BUTTON * scale,
            top + margin,
            right - margin,
            bottom - margin,
        ];
        let tab_left = (room - TAB_WIDTH * scale) / 2.0;
        let tab = [
            tab_left,
            top,
            tab_left + TAB_WIDTH * scale,
            top + TAB_HEIGHT * scale,
        ];
        [[left, top, right, bottom], button, tab]
    }

    fn visible_part(&self, now: Instant) -> f64 {
        let time = self
            .since
            .map_or(Duration::MAX, |since| now.saturating_duration_since(since));
        let left = 1.0 - (time.as_secs_f64() / SLIDE.as_secs_f64()).min(1.0);
        let moved = 1.0 - left * left; // Quick at first, then slower.
        if self.is_open { moved } else { 1.0 - moved }
    }
}

fn contains([left, top, right, bottom]: [f64; 4], (x, y): Point) -> bool {
    (left..right).contains(&x) && (top..bottom).contains(&y)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Twice as many pixels as the monitor, and somewhere else.
    const SCREEN: Screen = Screen {
        x: 100,
        y: 200,
        w: 3840,
        h: 2160,
        scale: 2.0,
    };
    const MONITOR: Screen = Screen {
        x: 1920,
        y: 0,
        w: 1920,
        h: 1080,
        scale: 1.0,
    };

    struct Rig {
        menu: Menu,
        now: Instant,
        is_pinned: bool,
    }

    impl Rig {
        /// Where the pointer is on the monitor, relative to the middle of its upper edge.
        fn go(&mut self, x: i32, y: i32, is_pressing: bool) {
            let at = (SCREEN.x + (960 + x) * 2, SCREEN.y + y * 2);
            let visitor = Some(Visitor { at, is_pressing });
            self.menu.follow(visitor, self.is_pinned, self.now);
        }
        /// Whether it is open then.
        fn after(&mut self, ms: u64) -> bool {
            self.now += Duration::from_millis(ms);
            self.bar().is_some()
        }
        fn bar(&mut self) -> Option<Bar> {
            match self.menu.look(self.now).0 {
                Some(Look::Bar(bar)) => Some(bar),
                _ => None,
            }
        }
        fn press(&mut self) -> Option<Part> {
            self.menu.press(self.now)
        }
    }

    /// The greeting is over, and the pointer is in the middle of the screen.
    fn rig() -> Rig {
        let mut menu = Menu::new(MONITOR);
        menu.set_useful(true);
        menu.set_screen(Some(SCREEN));
        let mut r = Rig {
            menu,
            now: Instant::now(),
            is_pinned: false,
        };
        r.go(0, 500, false);
        assert!(r.after(500), "it shows once that it is there");
        assert!(r.after(1900));
        assert!(!r.after(300));
        r
    }

    #[test]
    fn it_appears_when_the_pointer_rests_at_the_edge() {
        let mut r = rig();
        r.go(0, 0, false);
        assert!(!r.after(200));
        r.go(5, 1, false);
        assert!(!r.after(100), "not yet");
        assert!(r.after(200));
        r.go(100, 30, false);
        assert!(r.after(5000), "it stays while the pointer is on it");
        r.go(100, 45, false);
        assert!(r.after(5000), "or almost on it");
        r.go(100, 300, false);
        assert!(r.after(400));
        r.go(100, 310, false);
        assert!(!r.after(400), "movement elsewhere does not keep it");
        let tab = Area {
            left: 936.0,
            top: 0.0,
            right: 984.0,
            bottom: 9.0,
        };
        let look = r.menu.look(r.now);
        assert_eq!(look, (Some(Look::Tab(tab)), None), "nothing more to do");
    }

    #[test]
    fn a_click_on_the_tab_opens_it() {
        let mut r = rig();
        r.go(-23, 8, false);
        assert_eq!(r.press(), Some(Part::Rest), "not for the other device");
        assert!(r.after(50));
        assert_eq!(r.press(), Some(Part::Rest), "clicked twice");
        assert!(r.after(5000));
        r.go(0, 300, false);
        assert!(!r.after(1000));
        r.go(0, 9, false);
        assert_eq!(r.press(), None, "below it");
        r.go(-25, 8, false);
        assert_eq!(r.press(), None, "next to it");

        // Also if something next to it was clicked before.
        r.go(-40, 0, true);
        r.go(0, 0, false);
        assert!(!r.after(1000));
        assert_eq!(r.press(), Some(Part::Rest));
        assert!(r.after(200));
    }

    #[test]
    fn it_is_not_in_the_way() {
        let mut r = rig();
        r.go(300, 0, false);
        assert!(!r.after(5000), "next to where it would be");
        r.go(0, 0, false);
        assert!(!r.after(300));
        r.go(0, 20, false);
        assert!(!r.after(5000), "only passing by");

        // Clicking something that is there, and leaving the pointer on it.
        r.go(50, 0, false);
        assert_eq!(r.press(), None);
        r.go(50, 0, true);
        r.go(50, 0, false);
        assert!(!r.after(5000));
        r.go(50, 100, false);
        r.go(50, 0, false);
        assert!(r.after(500), "until the pointer comes again");
        r.go(50, 0, true);
        assert!(!r.after(200), "dragging something there closes it");
    }

    #[test]
    fn it_is_not_there_while_the_pointer_is_hidden() {
        let mut r = rig();
        r.go(0, 0, false);
        r.menu.hide_pointer(true);
        assert!(!r.after(5000));
        assert_eq!(r.menu.look(r.now), (None, None), "not even the tab");
        assert_eq!(r.press(), None, "a click is meant for the film");
        r.menu.hide_pointer(false);
        assert!(!r.after(0));
        assert!(r.after(500));
        // Once it is open, the pointer is needed there.
        r.menu.hide_pointer(true);
        assert!(r.after(500));
        assert_eq!(r.press(), Some(Part::Rest));
    }

    #[test]
    fn only_what_can_be_seen_can_be_clicked() {
        let mut r = rig();
        r.go(120, 0, false);
        r.after(355);
        assert_eq!(r.press(), None, "it is still sliding in");
        r.after(200);
        assert_eq!(r.press(), Some(Part::Rest), "above the button");
        r.go(120, 20, false);
        assert!(r.bar().unwrap().is_lit);
        assert_eq!(r.press(), Some(Part::Pin));
        r.go(-100, 20, false);
        assert_eq!(r.press(), Some(Part::Rest));
        r.go(-100, 45, false);
        assert_eq!(r.press(), None, "below it");
        r.menu.follow(None, false, r.now);
        assert_eq!(r.press(), None);
        let look = r.menu.look(r.now);
        assert_eq!(look, (None, None), "it is gone at once with the pointer");
    }

    #[test]
    fn it_confirms_what_has_changed() {
        let mut r = rig();
        r.is_pinned = true;
        r.go(0, 500, false);
        assert!(r.after(1000));
        assert!(r.bar().unwrap().is_pinned);
        assert!(!r.after(1700));
        // Nobody is there to see it.
        r.menu.follow(None, true, r.now);
        r.menu.follow(None, false, r.now);
        assert!(!r.after(200));
        r.is_pinned = false;
        r.go(0, 500, false);
        assert!(!r.after(200), "arriving again is nothing new");
    }

    #[test]
    fn there_is_none_without_something_to_choose_or_to_see() {
        for (is_useful, screen) in [(false, Some(SCREEN)), (true, None)] {
            let mut r = rig();
            r.menu.set_useful(is_useful);
            r.menu.set_screen(screen);
            r.go(120, 0, false);
            assert!(!r.after(5000));
            assert_eq!(r.menu.look(r.now), (None, None), "not even a tab");
            r.go(0, 0, false);
            assert_eq!(r.press(), None);
        }
    }

    #[test]
    fn it_hangs_from_the_picture() {
        // The picture is less high than the monitor, so there is black above it.
        let mut menu = Menu::new(MONITOR);
        menu.set_useful(true);
        menu.set_screen(Some(Screen { h: 1080, ..SCREEN }));
        let mut now = Instant::now();
        let visitor = Visitor {
            at: (2020, 200),
            is_pressing: false,
        };
        menu.follow(Some(visitor), false, now);
        now += Duration::from_secs(1);
        let Some(Look::Bar(bar)) = menu.look(now).0 else {
            panic!("it greets");
        };
        assert_eq!(
            (bar.top, bar.area.top, bar.area.bottom),
            (270.0, 270.0, 310.0)
        );
        assert_eq!((bar.area.left, bar.area.right), (790.0, 1130.0));
        assert_eq!(menu.press(now), Some(Part::Rest));
    }
}
