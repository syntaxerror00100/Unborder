//! Screens of other devices that stay on monitors of this one. Such a monitor is no longer part
//! of this device's own desktop: whatever is there belongs to the other device. So the pointer
//! gets there and back where the monitor stands, as if it were connected to that device.

use crate::{
    config::{Config, Show},
    geometry::{Point, Screen, Side},
    id::DeviceId,
    screen::{Monitor, choose_monitor, placed},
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

fn edge_of(config: &Config, me: DeviceId, id: DeviceId) -> Side {
    config.layout.side_of(me, id).unwrap_or(Side::Right)
}

/// The monitor that the screen of a device is shown on, if it is.
pub fn monitor_for<'a>(
    config: &Config,
    me: DeviceId,
    monitors: &'a [Monitor],
    id: DeviceId,
) -> Option<&'a Monitor> {
    let show = config.paired.get(&id)?.show.as_ref()?;
    choose_monitor(monitors, show.monitor.as_deref(), edge_of(config, me, id))
}

/// The monitor that it is pinned to. If a certain one was chosen and is not connected, that is
/// none: the screen would cover another one all the time that nobody has chosen for it.
pub fn pinned_to<'a>(
    config: &Config,
    me: DeviceId,
    monitors: &'a [Monitor],
    id: DeviceId,
) -> Option<&'a Monitor> {
    let monitor = monitor_for(config, me, monitors, id)?;
    let show = config.paired[&id].show.as_ref()?;
    let is_right = show.monitor.as_ref().is_none_or(|m| *m == monitor.id);
    (show.pinned && is_right).then_some(monitor)
}

/// For a screen that is being pinned right now. If the monitor that was chosen earlier is not
/// connected, it gets the one that is used instead, because the user expects to see something.
pub fn use_connected(config: &mut Config, me: DeviceId, monitors: &[Monitor], id: DeviceId) {
    let edge = edge_of(config, me, id);
    let Some(show) = config.paired.get_mut(&id).and_then(|p| p.show.as_mut()) else {
        return;
    };
    let is_connected = |chosen: &String| monitors.iter().any(|m| m.id == *chosen);
    if monitors.len() > 1 && show.monitor.as_ref().is_some_and(|m| !is_connected(m)) {
        show.monitor = choose_monitor(monitors, None, edge).map(|m| m.id.clone());
    }
}

/// Remembers on which monitor each pinned screen is, if that was left to the arrangement. Every
/// paired device can change that one, and a screen that stays must not move because of it. It could
/// get to where the user is just typing something. True if there was one.
pub fn fix_places(config: &mut Config, me: DeviceId, monitors: &[Monitor]) -> bool {
    if monitors.len() < 2 {
        return false; // It is not shown now, and belongs on one that is not there.
    }
    let is_open = |show: &Show| show.pinned && show.monitor.is_none();
    let open = config.paired.iter();
    let open = open.filter(|(_, paired)| paired.show.as_ref().is_some_and(is_open));
    let open: Vec<DeviceId> = open.map(|(id, _)| *id).collect();
    for id in open.iter().copied() {
        let place = monitor_for(config, me, monitors, id).map(|m| m.id.clone());
        if let Some(show) = config.paired.get_mut(&id).and_then(|p| p.show.as_mut()) {
            show.monitor = place;
        }
    }
    !open.is_empty()
}

/// There is only room for one screen on a monitor, and one monitor has to be left for this device.
/// Unpins those that are in the way of others, beginning with the ones that `yields` is true for.
pub fn settle(
    config: &mut Config,
    me: DeviceId,
    monitors: &[Monitor],
    yields: impl Fn(&DeviceId) -> bool,
) {
    if monitors.len() < 2 {
        return; // Nothing can be pinned now, but that is no reason to forget it.
    }
    let mut ids: Vec<DeviceId> = config.paired.keys().copied().collect();
    ids.sort_by_key(yields);
    let pinned = |id| Some((id, pinned_to(config, me, monitors, id)?.area));
    let pinned: Vec<_> = ids.into_iter().filter_map(pinned).collect();
    let stay = choose(pinned.iter().copied(), monitors.len());
    for (id, _) in pinned {
        if !stay.contains_key(&id)
            && let Some(show) = config.paired.get_mut(&id).and_then(|p| p.show.as_mut())
        {
            show.pinned = false;
        }
    }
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
    use crate::config::Paired;

    const A: DeviceId = DeviceId([1; 32]);
    const B: DeviceId = DeviceId([2; 32]);
    const C: DeviceId = DeviceId([3; 32]);

    /// Three monitors in a row. B is arranged on the left of A, and C on the right.
    fn docked() -> (Vec<Monitor>, Config) {
        let monitor = |i: i32| Monitor {
            id: i.to_string(),
            name: String::new(),
            area: screen(i * 1920, 0, 1920, 1080),
        };
        let mut config = Config::default();
        for (id, side) in [(B, Side::Left), (C, Side::Right)] {
            let paired = Paired {
                name: String::new(),
                address: None,
                show: Some(pinned(None)),
                show_offered: true,
            };
            config.paired.insert(id, paired);
            config.layout.add(A, id);
            config.layout.place(A, id, side);
        }
        ((0..3).map(monitor).collect(), config)
    }

    fn pinned(monitor: Option<&str>) -> Show {
        Show {
            monitor: monitor.map(str::to_string),
            pinned: true,
        }
    }

    fn show(config: &mut Config, id: DeviceId) -> &mut Show {
        config.paired.get_mut(&id).unwrap().show.as_mut().unwrap()
    }

    /// Where B and C are pinned.
    fn places(config: &Config, monitors: &[Monitor]) -> [Option<String>; 2] {
        [B, C].map(|id| Some(pinned_to(config, A, monitors, id)?.id.clone()))
    }

    fn at(monitors: [Option<&str>; 2]) -> [Option<String>; 2] {
        monitors.map(|m| m.map(str::to_string))
    }

    #[test]
    fn the_last_one_that_is_pinned_to_a_monitor_wins() {
        let (monitors, mut config) = docked();
        settle(&mut config, A, &monitors, |id| *id != B);
        assert_eq!(places(&config, &monitors), at([Some("0"), Some("2")]));
        *show(&mut config, C) = pinned(Some("0"));
        settle(&mut config, A, &monitors, |id| *id != C);
        assert_eq!(places(&config, &monitors), at([None, Some("0")]));

        // With two monitors, one of them has to be left.
        let (monitors, mut config) = docked();
        settle(&mut config, A, &monitors[..2], |id| *id != C);
        assert_eq!(places(&config, &monitors[..2]), at([None, Some("1")]));
    }

    /// Every device that is paired can change the arrangement.
    #[test]
    fn a_pinned_screen_does_not_move_with_the_arrangement() {
        let (monitors, mut config) = docked();
        fix_places(&mut config, A, &monitors[..1]);
        assert_eq!(show(&mut config, C).monitor, None, "that is not where");
        fix_places(&mut config, A, &monitors);
        assert_eq!(places(&config, &monitors), at([Some("0"), Some("2")]));
        config.layout.place(A, C, Side::Left);
        config.layout.place(A, B, Side::Right);
        assert_eq!(places(&config, &monitors), at([Some("0"), Some("2")]));

        // Those that are only shown while the pointer is there go along.
        *show(&mut config, C) = Show::default();
        fix_places(&mut config, A, &monitors);
        assert_eq!(show(&mut config, C).monitor, None);
        assert_eq!(monitor_for(&config, A, &monitors, C).unwrap().id, "0");
    }

    #[test]
    fn a_single_monitor_does_not_unpin_anything() {
        let (monitors, mut config) = docked();
        settle(&mut config, A, &monitors[..1], |id| *id != B);
        assert_eq!(places(&config, &monitors), at([Some("0"), Some("2")]));
    }

    #[test]
    fn a_screen_is_not_pinned_to_a_monitor_that_is_gone() {
        let (monitors, mut config) = docked();
        *show(&mut config, C) = pinned(Some("elsewhere"));
        assert_eq!(places(&config, &monitors), at([Some("0"), None]));
        use_connected(&mut config, A, &monitors[..1], C);
        assert_eq!(show(&mut config, C).monitor.as_deref(), Some("elsewhere"));
        use_connected(&mut config, A, &monitors, C);
        assert_eq!(places(&config, &monitors), at([Some("0"), Some("2")]));
        *show(&mut config, C) = pinned(Some("1"));
        use_connected(&mut config, A, &monitors, C);
        assert_eq!(places(&config, &monitors), at([Some("0"), Some("1")]));
    }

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
