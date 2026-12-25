//! The groups a run holds until it answers.
//!
//! Two bounds: the count that was asked for, and bytes: the search's own
//! part, or [`Budgets::held_bytes`](crate::admission::Budgets::held_bytes)
//! when there is room for them ([`super::room`]). Both cut
//! at the end of the run's own order (canonical, or by rank), which only
//! what the caller can see decides. What the count drops is `k_limit`. What
//! the bytes drop is counted per ref: a shortfall the answer must say.

use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;

use super::room::{Room, Taken, WAIT};
use super::{Ctx, Group, Key};
use crate::admission::CancelToken;
use crate::principal::PrincipalId;
use crate::snapshot::DocId;

/// Fixed cost of a held group next to its path: its place in the map, which
/// is half full at worst, and what the allocator adds.
const GROUP_BYTES: usize = 224;
/// Fixed cost of a document next to its lines.
const DOC_BYTES: usize = 224;

/// How many bytes a run may hold.
#[derive(Debug, Clone, Copy)]
pub(super) struct Bytes<'a> {
    /// Without asking.
    pub free: usize,
    /// At most.
    pub most: usize,
    /// Whose room the rest is (`None`: nobody's).
    pub of: Option<(&'a Arc<Room>, &'a PrincipalId, &'a CancelToken)>,
}

impl<'a> Bytes<'a> {
    /// The bounds of a run of `ctx`.
    pub(super) fn of(ctx: &'a Ctx, cancel: &'a CancelToken) -> Self {
        let b = &ctx.budgets;
        let free = b.held_free_bytes.min(b.held_bytes);
        if b.held_shared_bytes == usize::MAX {
            return Bytes {
                free: b.held_bytes,
                most: b.held_bytes,
                of: None,
            };
        }
        Bytes {
            free,
            most: b.held_bytes.min(free.saturating_add(ctx.room.each())),
            of: Some((&ctx.room, &ctx.who, cancel)),
        }
    }
}

/// An order of groups; [`Order::rank`] is the canonical rank of the ref.
pub(super) trait Order: Ord + Copy {
    fn rank(&self) -> u32;
}

impl Order for Key {
    fn rank(&self) -> u32 {
        self.0
    }
}

impl Order for super::ranked::RankKey {
    fn rank(&self) -> u32 {
        self.1.0
    }
}

#[derive(Debug)]
struct OfDoc {
    groups: usize,
    bytes: usize,
}

/// The first groups in the order `K`.
#[derive(Debug)]
pub(super) struct Held<'a, K> {
    /// Most groups (`None`: no bound).
    target: Option<usize>,
    bytes: Bytes<'a>,
    /// The bytes it may hold now: `bytes.free` or `bytes.most`.
    room: usize,
    /// What it has of the shared room; `None` before it asked.
    taken: Option<Taken>,
    /// It asked and there was none.
    refused: bool,
    used: usize,
    groups: BTreeMap<K, (Group, DocId)>,
    /// A document's text is shared by its groups, and paid once.
    docs: HashMap<DocId, OfDoc>,
    /// Since the bytes ran out: the first key dropped. Nothing at or past
    /// it is ever held again, so what is held stays a prefix.
    end: Option<K>,
    /// Groups the bytes dropped, per rank of their ref.
    dropped: BTreeMap<u32, u64>,
}

fn text_bytes(g: &Group) -> usize {
    let spans = g.spans.as_ref().map_or(0, |s| s.bytes());
    // An altered line is held twice: its text, and its own bytes.
    DOC_BYTES + g.lines.bytes() + g.raw_lines.bytes() + spans
}

impl<'a, K: Order> Held<'a, K> {
    pub(super) fn new(target: Option<usize>, bytes: Bytes<'a>) -> Self {
        Held {
            target,
            bytes,
            room: bytes.free,
            taken: None,
            refused: false,
            used: 0,
            groups: BTreeMap::new(),
            docs: HashMap::new(),
            end: None,
            dropped: BTreeMap::new(),
        }
    }

    /// As many groups as were asked for: no later key can enter.
    pub(super) fn full(&self) -> bool {
        self.target.is_some_and(|t| self.groups.len() >= t)
    }

    /// The last key that is or could still be held, once there is one:
    /// a run in canonical order is done when it is past it.
    pub(super) fn last(&self) -> Option<K> {
        if self.full() {
            self.groups.last_key_value().map(|(k, _)| *k)
        } else {
            self.end
        }
    }

    /// Did the bytes drop anything that was asked for? Not when all that
    /// was asked for is held: what they dropped comes after it.
    pub(super) fn cut(&self) -> bool {
        self.end.is_some() && !self.full()
    }

    /// Past its own part: all it may come to need, at once.
    fn ask(&mut self) {
        let Bytes { free, most, of } = self.bytes;
        if self.taken.is_some() || self.refused || most <= free {
            return;
        }
        let Some((room, who, cancel)) = of else {
            return;
        };
        self.taken = room.take(who, most - free, WAIT, cancel);
        match self.taken {
            Some(_) => self.room = most,
            None => self.refused = true,
        }
    }

    /// Was there no room for what it could have held?
    pub(super) fn refused(&self) -> bool {
        self.refused
    }

    /// No room for even one group: there is nothing to answer with.
    pub(super) fn too_little(&self) -> bool {
        self.refused && self.used > self.room
    }

    fn drop_last(&mut self) -> Option<K> {
        let (k, (g, doc)) = self.groups.pop_last()?;
        self.refund(&g, doc);
        Some(k)
    }

    fn refund(&mut self, g: &Group, doc: DocId) {
        self.used -= GROUP_BYTES + g.path.len();
        if let Some(d) = self.docs.get_mut(&doc) {
            d.groups -= 1;
            if d.groups == 0 {
                self.used -= d.bytes;
                self.docs.remove(&doc);
            }
        }
    }

    /// Hold a group of `doc` at `k`, if it is among the first; `make`
    /// builds it only then.
    pub(super) fn insert(&mut self, k: K, doc: DocId, make: impl FnOnce() -> Group) {
        if self.full()
            && self
                .groups
                .last_key_value()
                .is_some_and(|(last, _)| k > *last)
        {
            return;
        }
        if self.end.is_some_and(|end| k >= end) {
            *self.dropped.entry(k.rank()).or_default() += 1;
            return;
        }
        let g = make();
        self.used += GROUP_BYTES + g.path.len();
        let d = self.docs.entry(doc).or_insert_with(|| OfDoc {
            groups: 0,
            bytes: text_bytes(&g),
        });
        d.groups += 1;
        if d.groups == 1 {
            self.used += d.bytes;
        }
        if let Some((old, doc)) = self.groups.insert(k, (g, doc)) {
            self.refund(&old, doc);
        }
        if self.target.is_some_and(|t| self.groups.len() > t) {
            self.drop_last();
        }
        if self.used > self.room {
            self.ask();
        }
        // One group is always held, so that an answer makes progress.
        while self.used > self.room && self.groups.len() > 1 {
            if let Some(k) = self.drop_last() {
                *self.dropped.entry(k.rank()).or_default() += 1;
                self.end = Some(k);
            }
        }
    }

    /// `k` is no longer wanted (another group of its repo took its place).
    pub(super) fn remove(&mut self, k: &K) {
        if let Some((g, doc)) = self.groups.remove(k) {
            self.refund(&g, doc);
        } else if self.end.is_some_and(|end| *k >= end)
            && let Some(n) = self.dropped.get_mut(&k.rank())
        {
            *n = n.saturating_sub(1);
            if *n == 0 {
                self.dropped.remove(&k.rank());
            }
        }
    }

    /// Groups the bytes dropped of what was asked for ([`Held::cut`]), per
    /// rank of their ref.
    pub(super) fn dropped(&self) -> &BTreeMap<u32, u64> {
        static NONE: BTreeMap<u32, u64> = BTreeMap::new();
        if self.cut() { &self.dropped } else { &NONE }
    }

    /// The held groups in order, and the shared room they take.
    pub(super) fn into_groups(self) -> (Vec<Group>, Taken) {
        let mut taken = self.taken.unwrap_or_default();
        taken.keep(self.used.saturating_sub(self.bytes.free));
        (self.groups.into_values().map(|(g, _)| g).collect(), taken)
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::*;
    use crate::core::lines::LINE_BYTES;
    use crate::core::{HeldSpans, Lines, LinesBuf, RawLines};
    use crate::visibility::RefHandle;

    fn group(path: &str, text: &Lines) -> Group {
        Group {
            rf: RefHandle::for_test(0),
            path: path.into(),
            lines: text.clone(),
            raw_lines: RawLines::default(),
            match_count: 1,
            spans: None,
            score: 0,
        }
    }

    fn line(raw: &[u8]) -> (Lines, RawLines) {
        let mut b = LinesBuf::default();
        b.push(1, raw);
        b.finish().unwrap()
    }

    fn text(n: usize) -> Lines {
        line("x".repeat(n).as_bytes()).0
    }

    /// What a document with a line of `n` bytes takes.
    fn doc(n: usize) -> usize {
        DOC_BYTES + LINE_BYTES + n
    }

    fn held<'a, K: Order>(target: Option<usize>, bytes: usize) -> Held<'a, K> {
        Held::new(
            target,
            Bytes {
                free: bytes,
                most: bytes,
                of: None,
            },
        )
    }

    #[test]
    fn nothing_dropped_comes_back() {
        let t = text(10);
        let one = GROUP_BYTES + 1;
        let mut h: Held<Key> = held(None, doc(10) + 2 * one);
        for i in 0..3 {
            h.insert((0, i), 7, || group(&i.to_string(), &t));
        }
        assert_eq!(h.last(), Some((0, 2)));
        // There is room again, but what is held stays the beginning.
        h.remove(&(0, 0));
        h.insert((0, 2), 7, || unreachable!());
        assert_eq!(h.dropped().clone(), BTreeMap::from([(0, 2)]));
        assert_eq!(h.into_groups().0.len(), 1);
    }

    /// Whatever the order of arrival, what is held is the first groups
    /// that fit, and every other one is counted.
    #[test]
    fn the_bytes_cut_at_the_end_of_the_order() {
        let t = text(1000);
        let one = GROUP_BYTES + 1;
        for order in [[0, 1, 2, 3, 4], [4, 3, 2, 1, 0], [2, 4, 0, 3, 1]] {
            // The text once, and three groups.
            let mut h: Held<Key> = held(None, doc(1000) + 3 * one);
            for i in order {
                h.insert((i / 3, i), 7, || group(&i.to_string(), &t));
            }
            assert!(h.cut());
            assert_eq!(h.last(), Some((1, 3)));
            assert_eq!(h.dropped().clone(), BTreeMap::from([(1, 2)]));
            let got: Vec<String> = h.into_groups().0.into_iter().map(|g| g.path).collect();
            assert_eq!(got, ["0", "1", "2"], "{order:?}");
        }
    }

    #[test]
    fn the_count_cuts_without_a_word_and_gives_the_bytes_back() {
        let mut h: Held<Key> = held(Some(2), 1 << 20);
        for i in (0..50u32).rev() {
            h.insert((0, i), i, || group("p", &text(100_000)));
        }
        assert!(h.full() && !h.cut() && h.dropped().is_empty());
        assert_eq!(h.last(), Some((0, 1)));
        assert_eq!(h.used, 2 * (GROUP_BYTES + 1 + doc(100_000)));
        h.remove(&(0, 0));
        h.remove(&(0, 1));
        assert_eq!((h.used, h.docs.len()), (0, 0));
    }

    /// The bytes dropped something, and then as many groups as were asked
    /// for came before it: the answer lacks nothing.
    #[test]
    fn what_was_dropped_after_all_that_was_asked_for_is_no_cut() {
        let one = GROUP_BYTES + 1 + doc(1000);
        let mut h: Held<Key> = held(Some(2), one + 1000);
        h.insert((0, 5), 5, || group("5", &text(1000)));
        h.insert((0, 6), 6, || group("6", &text(1000)));
        assert!(h.cut() && !h.full());
        assert_eq!(h.dropped().len(), 1);
        h.insert((0, 1), 1, || group("1", &text(10)));
        assert!(h.full() && !h.cut());
        assert!(h.dropped().is_empty());
        assert_eq!(h.last(), Some((0, 5)));
    }

    /// The own bytes of altered lines, and where the matches are, count
    /// next to the text, and once for all groups of a document.
    #[test]
    fn altered_lines_and_match_places_count_once() {
        let (text, raw) = line(&[0xe9; 500]);
        let mut spans = HeldSpans::default();
        spans.push(&[(0, 3); 100]);
        spans.push(&[]);
        let spans = Arc::new(spans);
        for (spans, more) in [(None, 0), (Some(spans), 2 * 4 + 8 * 100)] {
            let mut h: Held<Key> = held(None, 1 << 20);
            for i in 0..3 {
                h.insert((0, i), 7, || Group {
                    raw_lines: raw.clone(),
                    spans: spans.clone(),
                    ..group("p", &text)
                });
            }
            let one = doc(1500) + LINE_BYTES + 500 + more;
            assert_eq!(h.used, 3 * (GROUP_BYTES + 1) + one);
            for i in 0..3 {
                h.remove(&(0, i));
            }
            assert_eq!(h.used, 0);
        }
    }

    /// Past its own part a run takes all it may need at once, keeps what it
    /// used, and gives that back with the answer. Without room it is cut at
    /// its own part, and knows why.
    #[test]
    fn more_than_its_own_part_comes_from_the_shared_room() {
        let (who, cancel) = (PrincipalId::new("u"), CancelToken::new());
        let one = GROUP_BYTES + 1 + doc(1000);
        let room = Arc::new(Room::new(20 * one));
        let bytes = Bytes {
            free: 2 * one,
            most: 6 * one,
            of: Some((&room, &who, &cancel)),
        };
        let fill = |n: u32| {
            let mut h: Held<Key> = Held::new(None, bytes);
            for i in 0..n {
                h.insert((0, i), i, || group("p", &text(1000)));
            }
            h
        };
        let h = fill(2);
        assert_eq!((room.taken(), h.refused(), h.cut()), (0, false, false));
        let h = fill(3);
        assert_eq!(
            (room.taken(), h.refused(), h.cut()),
            (4 * one, false, false)
        );
        let (groups, taken) = h.into_groups();
        assert_eq!((groups.len(), room.taken()), (3, one));
        drop(taken);
        let h = fill(9);
        assert_eq!((h.groups.len(), h.refused(), h.cut()), (6, false, true));
        drop(h);
        assert_eq!(room.taken(), 0);

        // Cancelled: it does not wait.
        cancel.cancel();
        let others = room.take(&who, 8 * one, Duration::ZERO, &cancel).unwrap();
        let h = fill(9);
        assert_eq!((h.groups.len(), h.refused(), h.cut()), (2, true, true));
        assert!(!h.too_little());
        assert_eq!(h.dropped().clone(), BTreeMap::from([(0, 7)]));
        let mut h: Held<Key> = Held::new(None, bytes);
        h.insert((0, 0), 0, || group("p", &text(3000)));
        assert!(h.too_little());
        drop(others);
        assert_eq!(room.taken(), 0);
    }

    #[test]
    fn one_group_is_held_whatever_its_size() {
        let mut h: Held<Key> = held(None, 1);
        h.insert((0, 5), 1, || group("p", &text(100)));
        h.insert((0, 6), 1, || group("q", &text(100)));
        assert_eq!(h.dropped().clone(), BTreeMap::from([(0, 1)]));
        // One that comes to take its place.
        h.insert((0, 1), 2, || group("a", &text(100)));
        assert_eq!(h.dropped().clone(), BTreeMap::from([(0, 2)]));
        assert_eq!(h.into_groups().0[0].path, "a");
    }
}
