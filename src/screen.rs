//! Showing the screen of one device on another. This is the part that does not depend on the
//! operating system: sizes, and how pictures travel over the video link.

use crate::{
    geometry::{Screen, Side},
    proto::Video,
};
use anyhow::{Result, ensure};
use serde::{Deserialize, Serialize};
use std::{
    collections::VecDeque,
    sync::mpsc::Sender,
    time::{Duration, Instant},
};

/// Pictures per second if nothing else is known. Every encoder can do this.
pub const USUAL_RATE: u32 = 60;
/// More is hardly visible, but takes more of the network and of both computers.
const MAX_RATE: u32 = 144;
/// Blocks of 16 by 16 pixels per second. This is the limit of level 5.2 of H.264, and many
/// encoders refuse to start with more.
const MAX_BLOCKS: u32 = 2_073_600;

/// Size of one message, which has to fit in an encrypted frame.
const PART: usize = 60_000;
/// Far more than any real picture needs. It comes from another device, so there is a limit.
const MAX_BYTES: usize = 16 << 20;
const MAX_POINTER: u32 = 512;
/// The most that H.264 encoders and decoders support everywhere. The decoder of Windows refuses
/// to start with more.
pub const MAX_ENCODED: Size = (4096, 2304);

/// Width and height.
pub type Size = (u32, u32);

/// One of this device's monitors.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Monitor {
    /// Stays the same after a restart, or when monitors are rearranged.
    pub id: String,
    pub name: String,
    pub area: Screen,
}

/// An encoded picture of a screen.
#[derive(Clone, Debug, PartialEq)]
pub struct Picture {
    pub data: Vec<u8>,
    pub size: Size,
    /// The monitor it shows. Pointer positions refer to the same coordinates.
    pub screen: Screen,
    /// See `Video::Play`. Zero if nobody has asked for it.
    pub visit: u64,
}

/// What the pointer looks like: blue, green, red and alpha, already multiplied by alpha.
#[derive(Clone, Debug, PartialEq)]
pub struct PointerImage {
    pub data: Vec<u8>,
    pub size: Size,
    /// The pixel that is at the position of the pointer.
    pub hot: (i32, i32),
}

impl PointerImage {
    /// It can come from somewhere else, and then it may be anything.
    pub fn is_valid(&self) -> bool {
        let Self { data, size, hot } = self;
        let range = 1..=MAX_POINTER;
        range.contains(&size.0)
            && range.contains(&size.1)
            && data.len() == (size.0 * size.1 * 4) as usize
            && hot.0.unsigned_abs() <= MAX_POINTER
            && hot.1.unsigned_abs() <= MAX_POINTER
    }
}

/// What the device whose screen is shown sends.
#[derive(Clone, Debug, PartialEq)]
pub enum Item {
    Picture(Picture),
    Pointer(PointerImage),
    PointerVisible(bool),
    /// Nothing can be shown for the moment.
    Interrupted,
    /// Nothing can be shown at all, and why.
    Failed(String),
    /// Nothing may be shown, or not any more.
    Refused,
}

impl Item {
    /// Roughly how much memory it takes.
    pub fn memory(&self) -> usize {
        size_of::<Self>()
            + match self {
                Item::Picture(picture) => picture.data.len(),
                Item::Pointer(image) => image.data.len(),
                Item::Failed(reason) => reason.len(),
                Item::PointerVisible(_) | Item::Interrupted | Item::Refused => 0,
            }
    }

    /// False if the link is gone.
    pub fn send(self, link: &Sender<Video>) -> bool {
        let parts = |data: &[u8]| {
            data.chunks(PART)
                .all(|part| link.send(Video::Part(part.to_vec())).is_ok())
        };
        let last = match self {
            Item::Picture(picture) => {
                if !parts(&picture.data) {
                    return false;
                }
                Video::Picture {
                    size: picture.size,
                    screen: picture.screen,
                    visit: picture.visit,
                }
            }
            Item::Pointer(image) => {
                if !parts(&image.data) {
                    return false;
                }
                Video::Pointer {
                    size: image.size,
                    hot: image.hot,
                }
            }
            Item::PointerVisible(visible) => Video::PointerVisible(visible),
            Item::Interrupted => Video::Interrupted,
            Item::Failed(reason) => Video::Failed(reason),
            Item::Refused => Video::Refused,
        };
        link.send(last).is_ok()
    }
}

/// Puts the parts back together at the other end.
#[derive(Default)]
pub struct Assembler {
    data: Vec<u8>,
}

impl Assembler {
    /// Nothing while more parts are needed, or if this is not a message about the picture.
    pub fn add(&mut self, message: Video) -> Result<Option<Item>> {
        Ok(Some(match message {
            Video::Part(part) => {
                ensure!(
                    self.data.len() + part.len() <= MAX_BYTES,
                    "picture too large"
                );
                self.data.extend_from_slice(&part);
                return Ok(None);
            }
            Video::Picture {
                size,
                screen,
                visit,
            } => {
                let fits =
                    (2..=MAX_ENCODED.0).contains(&size.0) && (2..=MAX_ENCODED.1).contains(&size.1);
                ensure!(fits && screen.is_valid(), "invalid picture");
                Item::Picture(Picture {
                    data: std::mem::take(&mut self.data),
                    size,
                    screen,
                    visit,
                })
            }
            Video::Pointer { size, hot } => {
                let data = std::mem::take(&mut self.data);
                let image = PointerImage { data, size, hot };
                ensure!(image.is_valid(), "invalid pointer");
                Item::Pointer(image)
            }
            Video::PointerVisible(visible) => Item::PointerVisible(visible),
            Video::Interrupted => Item::Interrupted,
            Video::Failed(reason) => Item::Failed(reason.chars().take(200).collect()),
            Video::Refused => Item::Refused,
            _ => return Ok(None),
        }))
    }
}

/// How large to encode a screen that will be shown in `room`. Sending more pixels than can be
/// shown would only take longer.
pub fn encoded_size(screen: Size, room: Size) -> Size {
    let limit = |have: u32, room: u32, max: u32| room.min(max) as f64 / have.max(1) as f64;
    let scale = limit(screen.0, room.0, MAX_ENCODED.0)
        .min(limit(screen.1, room.1, MAX_ENCODED.1))
        .min(1.0);
    // Colors are stored for two by two pixels, so both have to be even.
    let even = |v: u32| (((v as f64 * scale).round() as u32) & !1).max(2);
    (even(screen.0), even(screen.1))
}

/// Left, top, width and height of a picture that fills `room` as far as its shape allows.
pub fn placed(picture: Size, room: Size) -> (i32, i32, u32, u32) {
    let scale = (room.0 as f64 / picture.0 as f64).min(room.1 as f64 / picture.1 as f64);
    // A row or column lost to rounding would show as a black line.
    let fill = |v: u32, room: u32| {
        let v = (v as f64 * scale).round() as u32;
        if v + 4 >= room { room } else { v.max(1) }
    };
    let (w, h) = (fill(picture.0, room.0), fill(picture.1, room.1));
    (((room.0 - w) / 2) as i32, ((room.1 - h) / 2) as i32, w, h)
}

/// How many pictures of this size to send per second: one every time the monitor is drawn, as
/// far as that is possible. `refresh` is how often that is, or 0 or 1 if the system cannot tell.
pub fn picture_rate(refresh: u32, size: Size) -> u32 {
    if refresh <= 1 {
        return USUAL_RATE;
    }
    let blocks = size.0.div_ceil(16) * size.1.div_ceil(16);
    let possible = (MAX_BLOCKS / blocks.max(1)).max(USUAL_RATE);
    refresh.min(possible).min(MAX_RATE)
}

/// How many pictures may be on their way, which is as many as fit in 50 milliseconds. More would
/// not make it smoother, only later.
pub fn max_ahead(rate: u32) -> u32 {
    (rate / 20).max(3)
}

/// Bits per second. Text needs more than films do, and a local network can carry it. If there are
/// more pictures, less changes from one to the next, so they do not need as much each.
pub fn bit_rate(size: Size, rate: u32) -> u32 {
    let pixels = size.0 as f64 * size.1 as f64;
    let pictures = (USUAL_RATE as f64 * rate as f64).sqrt();
    (pixels * pictures * 0.12).clamp(4e6, 40e6) as u32
}

/// Decides when it is time for the next picture.
pub struct Pace {
    pub every: Duration,
    next: Option<Instant>,
}

impl Pace {
    /// A little faster than asked for. This way it is the monitor that sets the pace, and none
    /// of its pictures is missed. The system says 59 for the common 59.94, too.
    pub fn new(rate: u32) -> Self {
        Self {
            every: Duration::from_secs(1) / (rate + 1),
            next: None,
        }
    }

    pub fn wait(&self, now: Instant) -> Duration {
        let next = self.next.unwrap_or(now);
        next.saturating_duration_since(now)
    }

    /// There is a picture now. If it is a little late, the next one is not. But those that were
    /// missed are not made up for.
    pub fn picture(&mut self, now: Instant) {
        let on_time = self.next.filter(|next| now < *next + self.every);
        self.next = Some(on_time.unwrap_or(now) + self.every);
    }
}

/// Counts pictures, to find out how smooth it was.
#[derive(Default)]
pub struct Counter {
    pub total: usize,
    /// In any one second.
    pub most: usize,
    recent: VecDeque<Instant>,
}

impl Counter {
    pub fn add(&mut self, now: Instant) {
        let is_old = |t: &Instant| now.duration_since(*t) >= Duration::from_secs(1);
        while self.recent.front().is_some_and(is_old) {
            self.recent.pop_front();
        }
        self.recent.push_back(now);
        self.total += 1;
        self.most = self.most.max(self.recent.len());
    }
}

/// The monitor to show a screen on: the chosen one or, if there is none or it is not
/// connected, the one at the edge the pointer leaves through.
pub fn choose_monitor<'a>(
    monitors: &'a [Monitor],
    chosen: Option<&str>,
    edge: Side,
) -> Option<&'a Monitor> {
    let outermost = |m: &&Monitor| match edge {
        Side::Left => -m.area.x,
        Side::Right => m.area.x + m.area.w,
        Side::Up => -m.area.y,
        Side::Down => m.area.y + m.area.h,
    };
    monitors
        .iter()
        .find(|m| chosen == Some(m.id.as_str()))
        .or_else(|| monitors.iter().max_by_key(outermost))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::mpsc::channel;

    fn screen(x: i32, y: i32, w: i32, h: i32) -> Screen {
        Screen {
            x,
            y,
            w,
            h,
            scale: 1.0,
        }
    }

    fn travel(item: Item) -> Result<Option<Item>> {
        let (tx, rx) = channel();
        assert!(item.send(&tx));
        drop(tx);
        let mut assembler = Assembler::default();
        let mut last = None;
        for message in rx {
            assert!(last.is_none(), "only the last message completes it");
            last = assembler.add(message)?;
        }
        Ok(last)
    }

    #[test]
    fn large_pictures_arrive_in_one_piece() {
        let picture = |len: usize| {
            Item::Picture(Picture {
                data: (0..len).map(|i| (i % 251) as u8).collect(),
                size: (1920, 1080),
                screen: screen(0, 0, 2560, 1440),
                visit: 7,
            })
        };
        for len in [0, 1, PART, PART + 1, 500_000] {
            assert_eq!(travel(picture(len)).unwrap(), Some(picture(len)));
        }
    }

    #[test]
    fn hostile_messages_are_refused() {
        let pointer = |size, len| {
            Item::Pointer(PointerImage {
                data: vec![0; len],
                size,
                hot: (0, 0),
            })
        };
        assert!(travel(pointer((32, 32), 4096)).is_ok());
        assert!(travel(pointer((32, 32), 4000)).is_err());
        assert!(travel(pointer((0, 32), 0)).is_err());
        assert!(travel(pointer((40_000, 40_000), 0)).is_err());
        for (size, area) in [
            ((0, 1080), screen(0, 0, 10, 10)),
            ((9000, 1080), screen(0, 0, 10, 10)),
            ((1920, 1080), screen(0, 0, 0, 10)),
        ] {
            let mut assembler = Assembler::default();
            let message = Video::Picture {
                size,
                screen: area,
                visit: 1,
            };
            assert!(assembler.add(message).is_err());
        }
        let mut assembler = Assembler::default();
        let endless = (0..).map(|_| assembler.add(Video::Part(vec![0; PART])));
        assert!(endless.take(1000).any(|r| r.is_err()));
    }

    #[test]
    fn pictures_are_no_larger_than_needed() {
        assert_eq!(encoded_size((2560, 1440), (2560, 1440)), (2560, 1440));
        assert_eq!(encoded_size((2560, 1440), (1920, 1080)), (1920, 1080));
        assert_eq!(
            encoded_size((1920, 1080), (3840, 2160)),
            (1920, 1080),
            "never enlarged"
        );
        assert_eq!(encoded_size((1366, 767), (1920, 1080)), (1366, 766));
        assert_eq!(encoded_size((2560, 1600), (1920, 1080)), (1728, 1080));
        let (w, h) = encoded_size((5120, 2880), (5120, 2880));
        assert!(w <= 4096 && h <= 2304 && w % 2 == 0 && h % 2 == 0);
    }

    #[test]
    fn pictures_fill_the_monitor_without_distortion() {
        assert_eq!(placed((1920, 1080), (1920, 1080)), (0, 0, 1920, 1080));
        assert_eq!(placed((2560, 1440), (3840, 2160)), (0, 0, 3840, 2160));
        assert_eq!(placed((1366, 766), (1920, 1080)), (0, 0, 1920, 1080));
        assert_eq!(placed((1728, 1080), (1920, 1080)), (96, 0, 1728, 1080));
        assert_eq!(placed((1080, 1920), (1920, 1080)), (656, 0, 608, 1080));
    }

    #[test]
    fn there_are_as_many_pictures_as_the_monitor_shows() {
        let full_hd = (1920, 1080);
        for (refresh, rate) in [(60, 60), (59, 59), (48, 48), (120, 120), (144, 144)] {
            assert_eq!(picture_rate(refresh, full_hd), rate);
        }
        assert_eq!(picture_rate(240, full_hd), 144, "there is a limit");
        for unknown in [0, 1] {
            assert_eq!(picture_rate(unknown, full_hd), 60);
        }
        // What encoders can do depends on the size.
        assert_eq!(picture_rate(144, (2560, 1440)), 144);
        assert_eq!(picture_rate(165, (2560, 1600)), 129);
        assert_eq!(picture_rate(144, MAX_ENCODED), 60);
    }

    #[test]
    fn more_pictures_do_not_need_as_many_more_bits() {
        let size = (1920, 1080);
        assert_eq!(bit_rate(size, 60), 14_929_920);
        assert_eq!(bit_rate(size, 120), 21_114_095);
        assert_eq!(bit_rate((4096, 2304), 144), 40_000_000);
    }

    #[test]
    fn pictures_are_on_their_way_for_the_same_time_at_any_rate() {
        let ahead = [30, 60, 120, 144].map(max_ahead);
        assert_eq!(ahead, [3, 3, 6, 7]);
    }

    #[test]
    fn no_picture_of_the_monitor_is_missed() {
        // The system rounds, and waiting always takes a little longer than asked for.
        for (refresh, told) in [(59.94, 59), (60.0, 60), (119.88, 119), (143.97, 143)] {
            let start = Instant::now();
            let drawn = |i: u32| start + Duration::from_secs_f64(i as f64 / refresh);
            let mut pace = Pace::new(told);
            let mut now = start;
            for i in 0..5000 {
                now += pace.wait(now) + Duration::from_micros(200);
                assert!(now < drawn(i + 1), "picture {i} at {refresh} was missed");
                now = now.max(drawn(i));
                pace.picture(now);
            }
        }
    }

    #[test]
    fn being_late_does_not_add_up() {
        let mut pace = Pace::new(59);
        let start = Instant::now();
        let mut now = start;
        for _ in 0..=600 {
            now += pace.wait(now) + Duration::from_micros(700);
            pace.picture(now);
        }
        let took = (now - start).as_secs_f64();
        assert!((took - 10.0).abs() < 0.01, "{took}");

        // After a long break, there is no rush to catch up.
        now += Duration::from_secs(3);
        pace.picture(now);
        assert_eq!(pace.wait(now), pace.every);
    }

    #[test]
    fn the_smoothest_second_is_found() {
        let start = Instant::now();
        let mut counter = Counter::default();
        for ms in (0..1000).step_by(100).chain((2000..3500).step_by(20)) {
            counter.add(start + Duration::from_millis(ms));
        }
        assert_eq!((counter.total, counter.most), (85, 50));
    }

    #[test]
    fn monitors_are_chosen_by_id_or_by_edge() {
        let monitor = |id: &str, x| Monitor {
            id: id.into(),
            name: id.into(),
            area: screen(x, 0, 1920, 1080),
        };
        // The primary monitor comes first, wherever it stands.
        let monitors = [
            monitor("main", 0),
            monitor("side", 1920),
            monitor("far", -1920),
        ];
        let choose = |id, edge| choose_monitor(&monitors, id, edge).unwrap().id.as_str();
        assert_eq!(choose(Some("main"), Side::Right), "main");
        assert_eq!(choose(None, Side::Right), "side");
        assert_eq!(choose(None, Side::Left), "far");
        assert_eq!(choose(Some("unplugged"), Side::Right), "side");
        assert!(choose_monitor(&[], None, Side::Right).is_none());
    }
}
