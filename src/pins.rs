//! Screens of other devices that stay on monitors of this one. Such a monitor is no longer part
//! of this device's own desktop: whatever is there belongs to the other device. So the pointer
//! gets there and back where the monitor stands, as if it were connected to that device.

use crate::{
    geometry::{Point, Screen},
    id::DeviceId,
    screen::placed,
};
use std::collections::HashMap;

/// The monitor of this device that each of them is on.
pub type Pins = HashMap<DeviceId, Screen>;

/// Which of the wanted ones can stay. Each needs a monitor of its own, and one has to be left for
/// this device. The first ones win.
pub fn choose(wanted: impl IntoIterator<Item = (DeviceId, Screen)>, monitors: usize) -> Pins {
    let mut pins = Pins::new();
    for (id, monitor) in wanted {
        if pins.len() + 1 < monitors && pins.values().all(|taken| *taken != monitor) {
            pins.insert(id, monitor);
        }
    }
    pins
}

/// How a screen of another device lies on the monitor that shows it.
pub struct Fit {
    screen: Screen,
    monitor: Screen,
    /// Left and top of the picture on this device's desktop.
    corner: Point,
    /// Pixels of the monitor for each pixel of the screen.
    scale: Point,
}

impl Fit {
    pub fn new(screen: Screen, monitor: Screen) -> Self {
        let size = |s: &Screen| (s.w as u32, s.h as u32);
        let (left, top, w, h) = placed(size(&screen), size(&monitor));
        Self {
            screen,
            monitor,
            corner: ((monitor.x + left) as f64, (monitor.y + top) as f64),
            scale: (w as f64 / screen.w as f64, h as f64 / screen.h as f64),
        }
    }

    /// Whether this position of the other device is on the screen that is shown.
    pub fn shows(&self, at: Point) -> bool {
        self.screen.contains(at)
    }

    /// The position on the other device that is shown at this one of the monitor, or the nearest
    /// one if it is next to the picture.
    pub fn there(&self, here: Point) -> Point {
        self.screen.clamp((
            self.screen.x as f64 + (here.0 - self.corner.0) / self.scale.0,
            self.screen.y as f64 + (here.1 - self.corner.1) / self.scale.1,
        ))
    }

    /// Where a position of the other device is on this device's desktop.
    pub fn here(&self, there: Point) -> Point {
        (
            self.corner.0 + (there.0 - self.screen.x as f64) * self.scale.0,
            self.corner.1 + (there.1 - self.screen.y as f64) * self.scale.1,
        )
    }

    /// Where the pointer gets to on the other device if the mouse moves it by this much. It covers
    /// the same distance on the monitor as it would on any other one.
    pub fn moved(&self, at: Point, by: Point) -> Point {
        (at.0 + by.0 / self.scale.0, at.1 + by.1 / self.scale.1)
    }

    /// If `to`, on the other device, is past the edge of the screen: how far that is past the edge
    /// of the monitor. If the picture does not fill it, there is nothing in between to cross.
    pub fn past_edge(&self, to: Point) -> Option<Point> {
        let axis = |to: f64, screen: (i32, i32), monitor: (i32, i32), corner: f64, scale: f64| {
            let (first, last) = (screen.0 as f64, (screen.0 + screen.1 - 1) as f64);
            let (start, end) = (monitor.0 as f64, (monitor.0 + monitor.1 - 1) as f64);
            // At least one pixel, because less than that would still be on the monitor.
            if to < first {
                (true, start - ((first - to) * scale).max(1.0))
            } else if to > last {
                (true, end + ((to - last) * scale).max(1.0))
            } else {
                (false, corner + (to - first) * scale)
            }
        };
        let (s, m) = (&self.screen, &self.monitor);
        let x = axis(to.0, (s.x, s.w), (m.x, m.w), self.corner.0, self.scale.0);
        let y = axis(to.1, (s.y, s.h), (m.y, m.h), self.corner.1, self.scale.1);
        (x.0 || y.0).then_some((x.1, y.1))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const A: DeviceId = DeviceId([1; 32]);
    const B: DeviceId = DeviceId([2; 32]);

    fn screen(x: i32, y: i32, w: i32, h: i32) -> Screen {
        Screen {
            x,
            y,
            w,
            h,
            scale: 1.0,
        }
    }

    #[test]
    fn each_needs_a_monitor_and_one_is_left() {
        let (left, middle) = (screen(0, 0, 1920, 1080), screen(1920, 0, 1920, 1080));
        let both = [(A, left), (B, middle)];
        assert!(choose(both, 0).is_empty());
        assert!(choose(both, 1).is_empty(), "the only one is needed here");
        assert_eq!(choose(both, 2), [(A, left)].into());
        assert_eq!(choose(both, 3), both.into());
        assert_eq!(choose([(A, left), (B, left)], 3), [(A, left)].into());
    }

    #[test]
    fn positions_match_what_is_shown_there() {
        // Half the size, somewhere else on both desktops.
        let fit = Fit::new(screen(100, 200, 3840, 2160), screen(-1920, 50, 1920, 1080));
        assert_eq!(fit.there((-1920.0, 50.0)), (100.0, 200.0));
        assert_eq!(fit.there((-960.0, 590.0)), (2020.0, 1280.0));
        assert_eq!(fit.here((2020.0, 1280.0)), (-960.0, 590.0));
        assert_eq!(fit.there((500.0, 5000.0)), (3939.0, 2359.0), "the nearest");
        assert!(fit.shows((100.0, 200.0)) && !fit.shows((99.0, 200.0)));
        // The pointer is as quick as on the monitor next to it.
        assert_eq!(fit.moved((500.0, 500.0), (10.0, -5.0)), (520.0, 490.0));
    }

    #[test]
    fn the_edge_is_where_the_monitor_ends() {
        let fit = Fit::new(screen(0, 0, 1920, 1080), screen(1920, 0, 1920, 1080));
        assert_eq!(fit.past_edge((0.0, 300.0)), None);
        assert_eq!(fit.past_edge((1919.0, 1079.0)), None);
        assert_eq!(fit.past_edge((-7.0, 300.0)), Some((1913.0, 300.0)));
        assert_eq!(fit.past_edge((1925.0, 300.0)), Some((3845.0, 300.0)));
        assert_eq!(fit.past_edge((5.0, -3.0)), Some((1925.0, -3.0)));
        assert_eq!(
            fit.past_edge((1919.1, 300.0)),
            Some((3840.0, 300.0)),
            "the slightest movement is enough"
        );
    }

    #[test]
    fn black_bars_are_not_in_the_way() {
        // 16:10 on 16:9 leaves 96 pixels on both sides.
        let fit = Fit::new(screen(0, 0, 1728, 1080), screen(1920, 0, 1920, 1080));
        assert_eq!(fit.there((1920.0, 300.0)), (0.0, 300.0));
        assert_eq!(fit.there((1920.0 + 96.0, 300.0)), (0.0, 300.0));
        assert_eq!(fit.there((1920.0 + 106.0, 300.0)), (10.0, 300.0));
        assert_eq!(fit.past_edge((-5.0, 300.0)), Some((1915.0, 300.0)));
        assert_eq!(fit.past_edge((1730.0, 300.0)), Some((3842.0, 300.0)));
    }
}
