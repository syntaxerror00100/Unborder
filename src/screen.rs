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

/// How long to wait if capturing does not work. Most of the time, it does again in a moment. If
/// not, it may be a while, for example because the device is locked.
const RETRY: Duration = Duration::from_millis(500);
const RETRY_LATER: Duration = Duration::from_secs(3);
const MOMENT: Duration = Duration::from_secs(10);
/// When the field for the PIN opens or closes, its pictures come from somewhere else. That takes a
/// moment, but not longer than this. If the other device heard about it, a pinned screen would
/// disappear, and the PIN could end up in a program there.
const CHANGE: Duration = Duration::from_secs(2);
const RETRY_SOON: Duration = Duration::from_millis(50);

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

/// The screen cannot be captured. Decides what the other device hears about that, and when to try
/// again.
#[derive(Default)]
pub struct Outage {
    /// When it was still known to work, or when somebody has begun to look.
    since: Option<Instant>,
    /// What the other device was told last.
    told: Option<Item>,
    /// Whether it knows that it will take longer.
    told_locked: bool,
    /// It does not show the picture from before any more.
    is_hidden: bool,
    /// The last picture was a black one.
    is_black: bool,
}

pub struct Failure {
    /// `Interrupted` or `Failed`
    pub item: Item,
    /// The session is locked, or that is not known.
    pub is_locked: bool,
    /// The session is locked for certain, and the lock screen can be shown.
    pub can_return: bool,
}

impl Outage {
    /// There is a picture again.
    pub fn end(&mut self) {
        *self = Self::default();
    }

    /// The same, but it is black. That can stay for as long as it takes.
    pub fn end_with_black(&mut self) {
        self.end();
        self.is_black = true;
    }

    /// Nobody looks any more, so what they were not told does not count for the next visit.
    pub fn leave(&mut self) {
        if self.told.is_none() {
            self.end();
        }
    }

    /// Whether the other device was told this last.
    pub fn is_told(&self, item: &Item) -> bool {
        self.told.as_ref() == Some(item)
    }

    /// Whether the other device has hidden the screen. Somebody may be working on that monitor by
    /// now. If it was told only once, a pinned screen stays there for a moment.
    pub fn is_given_up(&self, now: Instant) -> bool {
        let is_long = |since| now.duration_since(since) >= CHANGE;
        self.is_hidden || self.told.is_some() && self.since.is_some_and(is_long)
    }

    /// Capturing has started at that time, and nothing has come yet. Whether an old picture has
    /// stayed for too long by now, together with the time that it has failed before.
    pub fn is_overdue(&self, start: Instant, now: Instant) -> bool {
        let since = self.since.unwrap_or(start);
        self.told.is_none() && !self.is_black && now.duration_since(since) >= CHANGE
    }

    /// It has not worked since then, although nobody knew that until now.
    pub fn count_from(&mut self, start: Instant) {
        self.since.get_or_insert(start);
    }

    /// What to send now, in this order, and how long to wait before the next try.
    pub fn failed(&mut self, failure: Failure, now: Instant) -> (Vec<Item>, Duration) {
        let Failure {
            item,
            is_locked,
            can_return,
        } = failure;
        // Only the lock screen is waited for in silence. For anything else, that does not count.
        if self.told.is_none() && !can_return {
            self.since = None;
        }
        let since = now.duration_since(*self.since.get_or_insert(now));
        // Nothing old can be seen while it is black, and a graphics card that wakes up with the
        // display may need longer. But each try can start a helper.
        let limit = if self.is_black { MOMENT } else { CHANGE };
        if can_return && since < limit {
            return (vec![], if since < CHANGE { RETRY_SOON } else { RETRY });
        }
        let mut items = vec![];
        if !self.is_told(&item) {
            items.push(item.clone());
            self.is_hidden |= item != Item::Interrupted;
            self.told = Some(item);
        }
        // The second time means that it is not worth waiting. Nothing of what was there before may
        // be seen for longer than necessary.
        if self.told == Some(Item::Interrupted) && is_locked && !self.told_locked {
            items.push(Item::Interrupted);
            (self.told_locked, self.is_hidden) = (true, true);
        }
        (items, if since < MOMENT { RETRY } else { RETRY_LATER })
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

    /// Milliseconds.
    type Time = u64;

    fn failure(item: Item, is_locked: bool, can_return: bool) -> Failure {
        Failure {
            item,
            is_locked,
            can_return,
        }
    }

    /// Fails at each try from one time until the other. Gives what was sent and when, and how long
    /// each wait was.
    fn fail(
        outage: &mut Outage,
        start: Instant,
        (from, until): (Time, Time),
        how: impl Fn(Time) -> Failure,
    ) -> (Vec<(Time, Vec<Item>)>, Vec<Time>) {
        let (mut sent, mut waits, mut now) = (vec![], vec![], from);
        while now < until {
            let (items, wait) = outage.failed(how(now), start + Duration::from_millis(now));
            if !items.is_empty() {
                sent.push((now, items));
            }
            let wait = wait.as_millis() as Time;
            assert!(wait > 0);
            waits.push(wait);
            now += wait;
        }
        (sent, waits)
    }

    const INTERRUPTED: Item = Item::Interrupted;

    #[test]
    fn an_outage_is_told_as_before() {
        let start = Instant::now();
        let broken = || Item::Failed("it is broken".into());
        let told = |how: &dyn Fn(Time) -> Failure| {
            let (sent, waits) = fail(&mut Outage::default(), start, (0, 12_000), how);
            let quick_ones = waits.iter().take_while(|wait| **wait == 500).count();
            assert_eq!(quick_ones, 20, "for ten seconds: {waits:?}");
            assert_eq!(waits[20..], [3000]);
            sent
        };
        // It takes 12 seconds.
        let sent = told(&|_| failure(INTERRUPTED, false, false));
        assert_eq!(sent, [(0, vec![INTERRUPTED])]);
        let sent = told(&|_| failure(broken(), false, false));
        assert_eq!(sent, [(0, vec![broken()])]);

        // Something else is wrong from the third try on, for a while.
        let sent = told(&|now| {
            let is_broken = (1000..3000).contains(&now);
            let item = if is_broken { broken() } else { INTERRUPTED };
            failure(item, false, false)
        });
        let expected = [
            (0, vec![INTERRUPTED]),
            (1000, vec![broken()]),
            (3000, vec![INTERRUPTED]),
        ];
        assert_eq!(sent, expected);

        // It is locked from the first try on, or from the third.
        let sent = told(&|_| failure(INTERRUPTED, true, false));
        assert_eq!(sent, [(0, vec![INTERRUPTED; 2])]);
        let sent = told(&|now| failure(INTERRUPTED, now >= 1000, false));
        assert_eq!(sent, [(0, vec![INTERRUPTED]), (1000, vec![INTERRUPTED])]);

        // That is only told together with `Interrupted`, and only once.
        let sent = told(&|now| {
            let is_broken = now < 1000 || (2000..3000).contains(&now);
            let item = if is_broken { broken() } else { INTERRUPTED };
            failure(item, true, false)
        });
        let expected = [
            (0, vec![broken()]),
            (1000, vec![INTERRUPTED; 2]),
            (2000, vec![broken()]),
            (3000, vec![INTERRUPTED]),
        ];
        assert_eq!(sent, expected);
    }

    #[test]
    fn the_other_device_does_not_notice_the_field_opening() {
        let (mut outage, start) = (Outage::default(), Instant::now());
        for now in [0, 50, 100] {
            let failure = failure(INTERRUPTED, true, true);
            let (sent, wait) = outage.failed(failure, start + Duration::from_millis(now));
            assert_eq!(sent, []);
            assert_eq!(wait, Duration::from_millis(50), "it tries again soon");
        }
        outage.end();
    }

    #[test]
    fn it_is_told_after_two_seconds() {
        let start = Instant::now();
        let broken = || Item::Failed("it is broken".into());
        for (item, told) in [
            (INTERRUPTED, vec![INTERRUPTED; 2]),
            (broken(), vec![broken()]),
        ] {
            let mut outage = Outage::default();
            let how = |_| failure(item.clone(), true, true);
            let (sent, waits) = fail(&mut outage, start, (0, 2000), how);
            assert_eq!(sent, [], "nothing until 1.9 seconds");
            assert_eq!(waits, [50; 40]);
            // From then on, everything is as without the service.
            let (sent, waits) = fail(&mut outage, start, (2000, 14_000), how);
            assert_eq!(sent, [(2000, told)]);
            assert_eq!(waits[..16], [500; 16]);
            assert_eq!(waits[16..], [3000, 3000]);
        }
        // Trying can take that long, too.
        let mut outage = Outage::default();
        fail(&mut outage, start, (0, 50), |_| {
            failure(INTERRUPTED, true, true)
        });
        let late = start + Duration::from_millis(2050);
        let (sent, _) = outage.failed(failure(INTERRUPTED, true, true), late);
        assert_eq!(sent, [INTERRUPTED; 2]);
    }

    /// Nobody can see anything old then, and a graphics card that wakes up with the display may need
    /// longer than two seconds.
    #[test]
    fn after_black_it_is_only_told_after_ten_seconds() {
        let start = Instant::now();
        let at = |time| start + Duration::from_millis(time);
        let black = || {
            let mut outage = Outage::default();
            outage.end_with_black();
            outage
        };
        let how = |_| failure(INTERRUPTED, true, true);

        let mut outage = black();
        for (now, wait) in [(0, 50), (3000, 500)] {
            let expected = (vec![], Duration::from_millis(wait));
            assert_eq!(outage.failed(how(now), at(now)), expected, "after {now} ms");
            assert!(!outage.is_given_up(at(now)));
        }

        // It fails again and again, and each try can start a helper.
        let mut outage = black();
        let (sent, waits) = fail(&mut outage, start, (0, 14_000), how);
        assert_eq!(sent, [(10_000, vec![INTERRUPTED; 2])]);
        assert_eq!(waits[..40], [50; 40]);
        assert_eq!(waits[40..56], [500; 16]);
        assert_eq!(waits[56..], [3000; 2]);
        assert!(outage.is_given_up(at(10_000)));

        // Nothing is waited for in silence if the lock screen cannot be shown.
        for from in [0, 3000] {
            let mut outage = black();
            fail(&mut outage, start, (0, from), how);
            let failure = failure(INTERRUPTED, true, false);
            let (sent, _) = outage.failed(failure, at(from));
            assert_eq!(sent, [INTERRUPTED; 2], "after {from} ms");
        }
    }

    /// The other device waits for two seconds, too, but only if it is not told twice.
    #[test]
    fn a_lock_that_is_noticed_late_does_not_hide_a_pinned_screen() {
        let (mut outage, start) = (Outage::default(), Instant::now());
        let how = |now| failure(INTERRUPTED, now > 0, now > 0);
        let (sent, waits) = fail(&mut outage, start, (0, 2000), how);
        assert_eq!(sent, [(0, vec![INTERRUPTED])]);
        assert_eq!(waits[0], 500);
        assert_eq!(waits[1..], [50; 30]);
        let (sent, _) = fail(&mut outage, start, (2000, 8000), how);
        assert_eq!(sent, [(2000, vec![INTERRUPTED])]);
    }

    #[test]
    fn each_outage_starts_over() {
        let (mut outage, start) = (Outage::default(), Instant::now());
        let how = |_| failure(INTERRUPTED, true, true);
        for (from, until) in [(0, 1900), (1950, 3900), (3950, 6100), (6200, 8100)] {
            let (sent, _) = fail(&mut outage, start, (from, until), how);
            let is_long = until - from > 2000;
            let told = is_long.then_some((from + 2000, vec![INTERRUPTED; 2]));
            assert_eq!(sent, Vec::from_iter(told), "from {from}");
            outage.end();
        }
    }

    /// Capturing has started, but nothing comes. That is no error.
    #[test]
    fn an_old_picture_may_stay_for_two_seconds_in_all() {
        let start = Instant::now();
        let at = |time| start + Duration::from_millis(time);
        let first_overdue = |outage: &Outage, from: Time| {
            (from..from + 10_000).find(|now| outage.is_overdue(at(from), at(*now)))
        };
        let mut outage = Outage::default();
        assert_eq!(first_overdue(&outage, 500), Some(2500));
        // Part of the time has passed with trying.
        fail(&mut outage, start, (0, 300), |_| {
            failure(INTERRUPTED, true, true)
        });
        assert_eq!(first_overdue(&outage, 300), Some(2000));
        // It counts as if it had failed since then, so nobody waits for two more seconds.
        for (from, now) in [(300, 2000), (0, 2000)] {
            let mut outage = Outage::default();
            if from > 0 {
                fail(&mut outage, start, (0, from), |_| {
                    failure(INTERRUPTED, true, true)
                });
            }
            outage.count_from(at(from));
            let (sent, _) = outage.failed(failure(INTERRUPTED, true, true), at(now));
            assert_eq!(sent, [INTERRUPTED; 2]);
            // Now it is gone there.
            assert_eq!(first_overdue(&outage, 3000), None);
        }
        // Black is nothing old. The next picture is.
        outage.end_with_black();
        assert_eq!(first_overdue(&outage, 5000), None);
        outage.end();
        assert_eq!(first_overdue(&outage, 5000), Some(7000));
        // Somebody stops looking, and comes back much later.
        fail(&mut outage, start, (8000, 8100), |_| {
            failure(INTERRUPTED, true, true)
        });
        outage.leave();
        assert_eq!(first_overdue(&outage, 60_000), Some(62_000));
    }

    #[test]
    fn it_is_known_when_the_other_device_gives_the_monitor_back() {
        let start = Instant::now();
        let at = |time| start + Duration::from_millis(time);
        let first_given_up = |outage: &Outage| (0..10_000).find(|now| outage.is_given_up(at(*now)));
        let broken = || Item::Failed("it is broken".into());
        for (item, is_locked, can_return, until, given_up) in [
            // It hides a pinned screen by itself after two seconds, and at once if it hears more.
            (INTERRUPTED, false, false, 100, Some(2000)),
            (INTERRUPTED, true, false, 100, Some(0)),
            (broken(), false, false, 100, Some(0)),
            // It was not told.
            (INTERRUPTED, true, true, 2000, None),
            (INTERRUPTED, true, true, 2100, Some(0)),
        ] {
            let mut outage = Outage::default();
            assert_eq!(first_given_up(&outage), None);
            let how = |_| failure(item.clone(), is_locked, can_return);
            fail(&mut outage, start, (0, until), how);
            let case = format!("{item:?}, {is_locked}, {can_return}, {until}");
            assert_eq!(first_given_up(&outage), given_up, "{case}");
            // It is still gone if nobody has looked for a while.
            outage.leave();
            assert_eq!(first_given_up(&outage), given_up, "{case}");
            outage.end();
            assert_eq!(first_given_up(&outage), None);
        }
        // What comes later does not bring it back.
        let mut outage = Outage::default();
        outage.failed(failure(broken(), false, false), at(0));
        outage.failed(failure(INTERRUPTED, false, false), at(500));
        assert_eq!(first_given_up(&outage), Some(0));
    }

    /// Nobody has looked any more, so it was not tried again.
    #[test]
    fn what_was_never_told_does_not_count_later() {
        let (mut outage, start) = (Outage::default(), Instant::now());
        let (sent, _) = fail(&mut outage, start, (0, 100), |_| {
            failure(INTERRUPTED, true, true)
        });
        assert_eq!(sent, []);
        let how = |_| failure(INTERRUPTED, false, false);
        let (sent, waits) = fail(&mut outage, start, (60_000, 61_000), how);
        assert_eq!(sent, [(60_000, vec![INTERRUPTED])]);
        assert_eq!(waits, [500, 500], "as for any other outage");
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
