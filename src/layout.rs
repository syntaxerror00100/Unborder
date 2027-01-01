//! Where devices sit relative to each other, on a simple grid. Every device holds the same
//! layout; the most recent edit wins.

use crate::{geometry::Side, id::DeviceId, log::now_ms};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};

/// Column and row.
pub type Cell = (i32, i32);

const MAX_DEVICES: usize = 64;
const MAX_COORD: u32 = 1000;
/// Milliseconds in a hundred years. No clock is further ahead than that.
const CENTURY: u64 = 100 * 366 * 24 * 3600 * 1000;
/// No device gets here by itself.
const MAX_REV: u64 = u64::MAX / 2;

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Layout {
    /// Time of the last edit, in milliseconds. Decides which layout is newer. If the clock of
    /// another device is ahead, it can be later than now.
    pub rev: u64,
    pub cells: BTreeMap<DeviceId, Cell>,
}

impl Layout {
    pub fn is_valid(&self) -> bool {
        let is_near = |c: &Cell| c.0.unsigned_abs().max(c.1.unsigned_abs()) <= MAX_COORD;
        self.cells.len() <= MAX_DEVICES && self.cells.values().all(is_near)
    }

    /// Whether this one from another device replaces ours. If it claims to be from much too far
    /// in the future, it does not: nobody could ever edit it again.
    pub fn is_replaced_by(&self, other: &Layout) -> bool {
        let limit = now_ms().max(self.rev).saturating_add(CENTURY);
        self.rev < other.rev && other.rev <= limit
    }

    /// It has just been edited here.
    pub fn touch(&mut self) {
        self.rev = now_ms().max(self.rev.saturating_add(1));
    }

    /// Forgets devices that are not `known`, and brings the others back into sight if there is
    /// more room between them than anybody needs. Which one is next to which stays the same.
    pub fn tidy(&mut self, known: impl Fn(&DeviceId) -> bool) {
        self.cells.retain(|id, _| known(id));
        if self.rev > MAX_REV {
            self.rev = now_ms();
        }
        // Room for every device, wherever they are put next to each other.
        let enough = 2 * self.cells.len() as i64 + 8;
        let axes: [fn(&mut Cell) -> &mut i32; 2] = [|cell| &mut cell.0, |cell| &mut cell.1];
        for axis in axes {
            let used: BTreeSet<i32> = self.cells.values_mut().map(|cell| *axis(cell)).collect();
            let (Some(first), Some(last)) = (used.first(), used.last()) else {
                return;
            };
            let is_far = first.unsigned_abs().max(last.unsigned_abs()) > MAX_COORD / 2;
            if is_far || *last as i64 - *first as i64 > enough {
                for cell in self.cells.values_mut() {
                    let place = axis(cell);
                    *place = used.range(..*place).count() as i32;
                }
            }
        }
    }

    /// The nearest usable device on that side. Devices that are off are skipped over.
    pub fn neighbor(
        &self,
        from: DeviceId,
        side: Side,
        usable: impl Fn(&DeviceId) -> bool,
    ) -> Option<DeviceId> {
        let (x, y) = *self.cells.get(&from)?;
        self.cells
            .iter()
            .filter(|(id, _)| **id != from && usable(id))
            .filter_map(|(id, &(cx, cy))| {
                let ahead = match side {
                    Side::Left if cy == y => x - cx,
                    Side::Right if cy == y => cx - x,
                    Side::Up if cx == x => y - cy,
                    Side::Down if cx == x => cy - y,
                    _ => return None,
                };
                (ahead > 0).then_some((ahead, *id))
            })
            .min()
            .map(|(_, id)| id)
    }

    /// Adds a device in the first free cell to the right of `me`.
    pub fn add(&mut self, me: DeviceId, id: DeviceId) {
        let (x, y) = *self.cells.entry(me).or_insert((0, 0));
        if !self.cells.contains_key(&id) {
            let cell = (x + 1..).map(|x| (x, y)).find(|c| self.at(*c).is_none());
            self.cells.insert(id, cell.expect("the row is unbounded"));
        }
    }

    /// Moves a device, swapping places with whatever is already there.
    pub fn move_to(&mut self, id: DeviceId, cell: Cell) {
        let Some(old) = self.cells.get(&id).copied() else {
            return;
        };
        if let Some(other) = self.at(cell) {
            self.cells.insert(other, old);
        }
        self.cells.insert(id, cell);
    }

    /// The side of `me` on which the pointer leaves for `id`, unless it is diagonally away.
    pub fn side_of(&self, me: DeviceId, id: DeviceId) -> Option<Side> {
        let (from, to) = (self.cells.get(&me)?, self.cells.get(&id)?);
        match (to.0 - from.0, to.1 - from.1) {
            (0, 0) => None,
            (x, 0) if x < 0 => Some(Side::Left),
            (_, 0) => Some(Side::Right),
            (0, y) if y < 0 => Some(Side::Up),
            (0, _) => Some(Side::Down),
            _ => None,
        }
    }

    /// Moves a device right next to `me`. Whatever is there already takes its place.
    pub fn place(&mut self, me: DeviceId, id: DeviceId, side: Side) {
        let Some(&(x, y)) = self.cells.get(&me).filter(|_| me != id) else {
            return;
        };
        let cell = match side {
            Side::Left => (x - 1, y),
            Side::Right => (x + 1, y),
            Side::Up => (x, y - 1),
            Side::Down => (x, y + 1),
        };
        self.move_to(id, cell);
    }

    /// Takes over a newer layout from another device. Devices only we know about keep their
    /// position relative to us where possible.
    pub fn adopt(&mut self, me: DeviceId, newer: Layout) {
        let (Some(&to), Some(&from)) = (newer.cells.get(&me), self.cells.get(&me)) else {
            return;
        };
        let old = std::mem::replace(self, newer);
        for (id, (x, y)) in old.cells {
            if self.cells.contains_key(&id) {
                continue;
            }
            let cell = (x - from.0 + to.0, y - from.1 + to.1);
            if self.at(cell).is_none() {
                self.cells.insert(id, cell);
            } else {
                self.add(me, id);
            }
        }
    }

    /// Where the others are if `me` is in the middle.
    pub fn seen_from(&self, me: DeviceId) -> BTreeMap<DeviceId, Cell> {
        let (x, y) = self.cells.get(&me).copied().unwrap_or_default();
        let others = self.cells.iter().filter(|(id, _)| **id != me);
        others.map(|(id, c)| (*id, (c.0 - x, c.1 - y))).collect()
    }

    pub fn remove(&mut self, id: DeviceId) {
        self.cells.remove(&id);
    }

    fn at(&self, cell: Cell) -> Option<DeviceId> {
        self.cells
            .iter()
            .find(|(_, c)| **c == cell)
            .map(|(id, _)| *id)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const A: DeviceId = DeviceId([1; 32]);
    const B: DeviceId = DeviceId([2; 32]);
    const C: DeviceId = DeviceId([3; 32]);

    #[test]
    fn moving_everything_changes_nothing_for_this_one() {
        let mut moved = row();
        for cell in moved.cells.values_mut() {
            *cell = (cell.0 + 7, cell.1 - 3);
        }
        assert_eq!(moved.seen_from(A), row().seen_from(A));
        moved.move_to(C, (8, -3)); // Where B was.
        assert_eq!(moved.seen_from(A), [(B, (2, 0)), (C, (1, 0))].into());
    }

    fn row() -> Layout {
        let mut l = Layout::default();
        l.add(A, B);
        l.add(A, C);
        l
    }

    #[test]
    fn neighbors_skip_devices_that_are_off() {
        let l = row();
        assert_eq!(l.neighbor(A, Side::Right, |_| true), Some(B));
        assert_eq!(l.neighbor(A, Side::Right, |id| *id != B), Some(C));
        assert_eq!(l.neighbor(C, Side::Left, |_| true), Some(B));
        assert_eq!(l.neighbor(A, Side::Left, |_| true), None);
        assert_eq!(l.neighbor(A, Side::Up, |_| true), None);
    }

    #[test]
    fn moving_onto_a_device_swaps() {
        let mut l = row();
        l.move_to(C, (1, 0));
        assert_eq!(l.cells[&C], (1, 0));
        assert_eq!(l.cells[&B], (2, 0));
        l.move_to(B, (0, -1));
        assert_eq!(l.neighbor(A, Side::Up, |_| true), Some(B));
    }

    #[test]
    fn placing_changes_the_edge_that_leads_there() {
        let mut l = row();
        assert_eq!(l.side_of(A, C), Some(Side::Right));
        assert_eq!(l.side_of(C, A), Some(Side::Left));
        for side in [Side::Left, Side::Up, Side::Down, Side::Right] {
            l.place(A, C, side);
            assert_eq!(l.side_of(A, C), Some(side));
            assert_eq!(l.neighbor(A, side, |_| true), Some(C));
        }
        assert_ne!(l.cells[&B], l.cells[&C], "B made room");
        l.move_to(C, (1, 1));
        assert_eq!(l.side_of(A, C), None, "no edge leads there");
        let before = l.clone();
        l.place(A, A, Side::Left);
        assert_eq!(l, before);
    }

    #[test]
    fn adopting_keeps_devices_only_we_know() {
        let mut mine = Layout::default();
        mine.add(A, C); // C is right of A
        let mut theirs = Layout {
            rev: 5,
            ..Default::default()
        };
        theirs.add(B, A); // A is right of B
        mine.adopt(A, theirs);
        assert_eq!(mine.rev, 5);
        assert_eq!(mine.neighbor(A, Side::Left, |_| true), Some(B));
        assert_eq!(mine.neighbor(A, Side::Right, |_| true), Some(C));
    }

    #[test]
    fn devices_cannot_be_moved_out_of_sight() {
        let mut far = row();
        far.cells.insert(B, (900, 0));
        far.cells.insert(C, (900, i32::MIN));
        assert!(!far.is_valid());
        far.tidy(|_| true);
        assert!(far.is_valid());
        assert_eq!(far.cells, [(A, (0, 1)), (B, (1, 1)), (C, (1, 0))].into());

        // Some room is fine, and so is any place in the middle of nowhere.
        let mut near = Layout {
            rev: 1,
            cells: [(A, (-200, 7)), (B, (-196, 5))].into(),
        };
        let before = near.clone();
        near.tidy(|_| true);
        assert_eq!(near, before);
        near.tidy(|id| *id == A);
        assert_eq!(near.cells.len(), 1, "nobody knows the other one");
    }

    #[test]
    fn a_layout_stays_valid_whatever_arrives() {
        let mut mine = row();
        for round in 0..40 {
            let mut theirs = Layout {
                rev: round + 1,
                cells: [(A, (1000, -1000))].into(),
            };
            for i in 0..63 {
                theirs.cells.insert(DeviceId([100 + i; 32]), (i as i32, 0));
            }
            assert!(theirs.is_valid());
            mine.adopt(A, theirs);
            mine.tidy(|id| [A, B, C].contains(id));
            assert!(mine.is_valid(), "{mine:?}");
            assert_eq!(mine.cells.len(), 3);
        }
    }

    #[test]
    fn an_edit_counts_although_another_clock_is_ahead() {
        let ahead = now_ms() + 3_600_000;
        let mut layout = Layout {
            rev: ahead,
            ..row()
        };
        layout.touch();
        assert_eq!(layout.rev, ahead + 1);
        let edited = |rev| Layout { rev, ..row() };
        assert!(edited(5).is_replaced_by(&edited(6)) && !edited(6).is_replaced_by(&edited(6)));
        assert!(edited(5).is_replaced_by(&edited(ahead)));
        assert!(
            !edited(5).is_replaced_by(&edited(u64::MAX)),
            "the last edit ever"
        );
        // From before that was checked.
        layout.rev = u64::MAX;
        layout.tidy(|_| true);
        assert!(layout.rev <= now_ms());
    }

    #[test]
    fn a_layout_without_us_is_ignored() {
        let mut mine = row();
        let before = mine.clone();
        let mut theirs = Layout {
            rev: 9,
            ..Default::default()
        };
        theirs.add(B, C);
        mine.adopt(A, theirs);
        assert_eq!(mine, before);
    }
}
