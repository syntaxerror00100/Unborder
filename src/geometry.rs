//! Screens, and how a pointer moves across and off them. Pure maths, no OS calls, so the
//! same code drives the local pointer and the pointer on a remote device.

use serde::{Deserialize, Serialize};

/// Pushing into a corner is usually an attempt to reach something *in* the corner.
const CORNER: f64 = 10.0;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Side {
    Left,
    Right,
    Up,
    Down,
}

/// One monitor, in physical pixels. `scale` is 1.0 at 96 DPI.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub struct Screen {
    pub x: i32,
    pub y: i32,
    pub w: i32,
    pub h: i32,
    pub scale: f32,
}

impl Screen {
    /// Rejects geometry that would break the maths below. Screens come from other devices.
    pub fn is_valid(&self) -> bool {
        (1..=65_536).contains(&self.w)
            && (1..=65_536).contains(&self.h)
            && self.x.unsigned_abs() <= 1_000_000
            && self.y.unsigned_abs() <= 1_000_000
            && (0.25..=10.0).contains(&self.scale)
    }

    fn left(&self) -> f64 {
        self.x as f64
    }
    fn top(&self) -> f64 {
        self.y as f64
    }
    /// Last addressable column and row.
    fn right(&self) -> f64 {
        (self.x + self.w - 1) as f64
    }
    fn bottom(&self) -> f64 {
        (self.y + self.h - 1) as f64
    }
    pub fn contains(&self, (x, y): Point) -> bool {
        x >= self.left() && x < self.right() + 1.0 && y >= self.top() && y < self.bottom() + 1.0
    }
    /// The nearest point that is on it.
    pub fn clamp(&self, (x, y): Point) -> Point {
        (
            x.clamp(self.left(), self.right()),
            y.clamp(self.top(), self.bottom()),
        )
    }
}

pub type Point = (f64, f64);

/// All monitors of one device.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Desktop {
    pub screens: Vec<Screen>,
}

impl Desktop {
    pub fn is_valid(&self) -> bool {
        !self.screens.is_empty()
            && self.screens.len() <= 32
            && self.screens.iter().all(Screen::is_valid)
    }

    pub fn scale(&self) -> f64 {
        self.screens.first().map_or(1.0, |s| s.scale as f64)
    }

    /// The nearest point that is on a screen.
    pub fn clamp(&self, p: Point) -> Point {
        self.screens
            .iter()
            .map(|s| s.clamp(p))
            .min_by(|a, b| distance(*a, p).total_cmp(&distance(*b, p)))
            .unwrap_or(p)
    }

    /// If moving from `from` to `to` leaves the desktop, the side it leaves through.
    pub fn exit(&self, from: Point, to: Point) -> Option<Side> {
        if self.screens.iter().any(|s| s.contains(to)) {
            return None;
        }
        let from = self.clamp(from);
        let screen = self.screens.iter().find(|s| s.contains(from))?;

        let over_x = overshoot(to.0, screen.left(), screen.right());
        let over_y = overshoot(to.1, screen.top(), screen.bottom());
        let (side, along, start, end) = if over_x.abs() >= over_y.abs() {
            let side = if over_x < 0.0 {
                Side::Left
            } else {
                Side::Right
            };
            (side, from.1, screen.top(), screen.bottom())
        } else {
            let side = if over_y < 0.0 { Side::Up } else { Side::Down };
            (side, from.0, screen.left(), screen.right())
        };

        if along - start < CORNER || end - along < CORNER {
            return None;
        }
        // Another of this device's own monitors lies further that way.
        let blocked = self.screens.iter().any(|s| match side {
            Side::Left => s.right() < screen.left() && from.1 >= s.top() && from.1 <= s.bottom(),
            Side::Right => s.left() > screen.right() && from.1 >= s.top() && from.1 <= s.bottom(),
            Side::Up => s.bottom() < screen.top() && from.0 >= s.left() && from.0 <= s.right(),
            Side::Down => s.top() > screen.bottom() && from.0 >= s.left() && from.0 <= s.right(),
        });
        (!blocked).then_some(side)
    }

    /// How far along the edge `p` sits, from 0 to 1, when leaving through `side`.
    pub fn fraction(&self, side: Side, p: Point) -> f64 {
        let (l, t, r, b) = self.bounds();
        let f = match side {
            Side::Left | Side::Right => (p.1 - t) / (b - t).max(1.0),
            Side::Up | Side::Down => (p.0 - l) / (r - l).max(1.0),
        };
        f.clamp(0.0, 1.0)
    }

    /// Where a pointer travelling towards `side` appears when it arrives on this desktop.
    pub fn entry(&self, side: Side, fraction: f64) -> Point {
        let (l, t, r, b) = self.bounds();
        self.clamp(match side {
            Side::Right => (l, t + fraction * (b - t)),
            Side::Left => (r, t + fraction * (b - t)),
            Side::Down => (l + fraction * (r - l), t),
            Side::Up => (l + fraction * (r - l), b),
        })
    }

    pub fn center(&self) -> Point {
        self.screens.first().map_or((0.0, 0.0), |s| {
            (s.left() + s.w as f64 / 2.0, s.top() + s.h as f64 / 2.0)
        })
    }

    /// Left, top, right and bottom of the rectangle around every screen.
    fn bounds(&self) -> (f64, f64, f64, f64) {
        self.screens.iter().fold(
            (f64::MAX, f64::MAX, f64::MIN, f64::MIN),
            |(l, t, r, b), s| {
                (
                    l.min(s.left()),
                    t.min(s.top()),
                    r.max(s.right()),
                    b.max(s.bottom()),
                )
            },
        )
    }
}

fn overshoot(v: f64, min: f64, max: f64) -> f64 {
    if v < min {
        v - min
    } else if v > max {
        v - max
    } else {
        0.0
    }
}

fn distance(a: Point, b: Point) -> f64 {
    (a.0 - b.0).powi(2) + (a.1 - b.1).powi(2)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn screen(x: i32, y: i32, w: i32, h: i32) -> Screen {
        Screen {
            x,
            y,
            w,
            h,
            scale: 1.0,
        }
    }

    fn single() -> Desktop {
        Desktop {
            screens: vec![screen(0, 0, 1920, 1080)],
        }
    }

    #[test]
    fn leaves_through_each_side() {
        let d = single();
        assert_eq!(d.exit((1919.0, 500.0), (1925.0, 500.0)), Some(Side::Right));
        assert_eq!(d.exit((0.0, 500.0), (-1.0, 500.0)), Some(Side::Left));
        assert_eq!(d.exit((900.0, 0.0), (900.0, -4.0)), Some(Side::Up));
        assert_eq!(d.exit((900.0, 1079.0), (900.0, 1080.0)), Some(Side::Down));
        assert_eq!(d.exit((900.0, 500.0), (1000.0, 500.0)), None);
    }

    #[test]
    fn corners_do_not_switch() {
        let d = single();
        assert_eq!(d.exit((1919.0, 2.0), (1960.0, -30.0)), None);
        assert_eq!(d.exit((1919.0, 1075.0), (1960.0, 1075.0)), None);
    }

    #[test]
    fn inner_edges_between_own_monitors_do_not_switch() {
        // A small monitor, a gap in the arrangement, then another monitor further right.
        let d = Desktop {
            screens: vec![screen(0, 0, 1000, 800), screen(1200, 0, 1000, 800)],
        };
        assert_eq!(d.exit((999.0, 400.0), (1100.0, 400.0)), None);
        assert_eq!(d.exit((2199.0, 400.0), (2210.0, 400.0)), Some(Side::Right));
        // Below the short neighbour there is nothing to the right.
        let d = Desktop {
            screens: vec![screen(0, 0, 1000, 1000), screen(1000, 0, 1000, 500)],
        };
        assert_eq!(d.exit((999.0, 300.0), (1010.0, 300.0)), None);
        assert_eq!(d.exit((999.0, 800.0), (1010.0, 800.0)), Some(Side::Right));
    }

    #[test]
    fn entry_keeps_relative_height_and_lands_on_a_screen() {
        let small = single();
        let big = Desktop {
            screens: vec![screen(-3840, -100, 3840, 2160)],
        };
        let f = small.fraction(Side::Right, (1919.0, 539.5));
        assert!((f - 0.5).abs() < 0.001);
        let (x, y) = big.entry(Side::Right, f);
        assert_eq!(x, -3840.0);
        assert!((y - 979.5).abs() < 1.0);
        assert_eq!(big.entry(Side::Left, 0.0), (-1.0, -100.0));
    }

    #[test]
    fn hostile_geometry_is_rejected() {
        assert!(single().is_valid());
        assert!(!Desktop::default().is_valid());
        assert!(
            !Desktop {
                screens: vec![screen(0, 0, 0, 10)]
            }
            .is_valid()
        );
        assert!(
            !Desktop {
                screens: vec![screen(i32::MAX, 0, 10, 10)]
            }
            .is_valid()
        );
        // There is no positive number for this one.
        for (x, y) in [(i32::MIN, 0), (0, i32::MIN)] {
            let screens = vec![screen(x, y, 10, 10)];
            assert!(!Desktop { screens }.is_valid());
        }
        let nan = Screen {
            scale: f32::NAN,
            ..screen(0, 0, 10, 10)
        };
        assert!(!Desktop { screens: vec![nan] }.is_valid());
    }
}
