//! Lists that many snapshots of a repository have in common.
//!
//! A snapshot has a note for each submodule without an entry in
//! `.gitmodules` and for each symbolic link with the name of a manifest, and
//! its tree can list a great many of these. The refs of a repository mostly
//! agree on them. A [`Shared`] list that went through a [`Pool`] holds each
//! item once, however many refs have it, and each run of items once: a ref
//! that differs from another in one item adds that item and its run.
//!
//! Nothing is left out: the list has the same items in the same order as
//! before.

use std::borrow::Cow;
use std::collections::HashSet;
use std::fmt;
use std::hash::{DefaultHasher, Hash, Hasher};
use std::sync::Arc;

/// Items in a row that lists have in common.
type Run<T> = Arc<[Arc<T>]>;

/// A run ends after an item whose hash ends in this many zero bits, so that
/// an item more or less moves only the ends beside it: 64 items on average.
const END_BITS: u32 = 6;
/// The longest run.
const MAX_RUN: usize = 512;

/// A list whose items can be shared with other lists. It is added to at the
/// end and read in order.
#[derive(Clone)]
pub struct Shared<T> {
    runs: Vec<Run<T>>,
    /// The items after the runs, which are this list's own.
    own: Vec<T>,
}

/// What the lists of a build have in common ([`Shared::share`]).
#[derive(Debug)]
pub struct Pool<T> {
    items: HashSet<Arc<T>>,
    runs: HashSet<Run<T>>,
}

impl<T> Default for Pool<T> {
    fn default() -> Self {
        Pool {
            items: HashSet::new(),
            runs: HashSet::new(),
        }
    }
}

impl<T> Default for Shared<T> {
    fn default() -> Self {
        Shared {
            runs: Vec::new(),
            own: Vec::new(),
        }
    }
}

impl<T> Shared<T> {
    /// Add an item at the end.
    pub fn push(&mut self, item: T) {
        self.own.push(item);
    }

    /// Add the items of `other` at the end; those that it shares stay shared.
    pub fn append(&mut self, other: Shared<T>) {
        if other.runs.is_empty() {
            self.own.extend(other.own);
            return;
        }
        if !self.own.is_empty() {
            let own = std::mem::take(&mut self.own);
            self.runs.push(own.into_iter().map(Arc::new).collect());
        }
        self.runs.extend(other.runs);
        self.own = other.own;
    }

    /// Take the items after the first `n` out of those that this list does not
    /// share: a parser takes back what it has just added.
    pub fn take_back(&mut self, n: usize) -> Vec<T> {
        let shared: usize = self.runs.iter().map(|r| r.len()).sum();
        let at = n.saturating_sub(shared).min(self.own.len());
        self.own.split_off(at)
    }

    /// How many items there are.
    pub fn len(&self) -> usize {
        self.runs.iter().map(|r| r.len()).sum::<usize>() + self.own.len()
    }

    /// Whether there is no item.
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// The items in order.
    pub fn iter(&self) -> Iter<'_, T> {
        let runs: fn(&Run<T>) -> std::slice::Iter<'_, Arc<T>> = |r| r.iter();
        let item: fn(&Arc<T>) -> &T = |i| i;
        self.runs
            .iter()
            .flat_map(runs)
            .map(item)
            .chain(self.own.iter())
    }
}

impl<T: Clone> Shared<T> {
    /// All items as a slice: this list's own memory as long as it shares
    /// nothing, else a copy.
    pub fn as_slice(&self) -> Cow<'_, [T]> {
        match self.runs.is_empty() {
            true => Cow::Borrowed(&self.own),
            false => Cow::Owned(self.iter().cloned().collect()),
        }
    }
}

impl<T: Hash + Eq> Shared<T> {
    /// Replace each item, and each run of them, by the equal one in `pool`,
    /// which learns those that it does not have.
    pub fn share(&mut self, pool: &mut Pool<T>) {
        if self.own.is_empty() {
            return;
        }
        let mut run: Vec<Arc<T>> = Vec::new();
        for item in std::mem::take(&mut self.own) {
            let mut h = DefaultHasher::new();
            item.hash(&mut h);
            let ends = h.finish().trailing_zeros() >= END_BITS;
            let item = match pool.items.get(&item) {
                Some(known) => Arc::clone(known),
                None => {
                    let item = Arc::new(item);
                    pool.items.insert(Arc::clone(&item));
                    item
                }
            };
            run.push(item);
            if ends || run.len() >= MAX_RUN {
                self.runs.push(pool.run(std::mem::take(&mut run)));
            }
        }
        if !run.is_empty() {
            self.runs.push(pool.run(run));
        }
    }
}

impl<T: Hash + Eq> Pool<T> {
    fn run(&mut self, items: Vec<Arc<T>>) -> Run<T> {
        if let Some(known) = self.runs.get(&items[..]) {
            return Arc::clone(known);
        }
        let run: Run<T> = items.into();
        self.runs.insert(Arc::clone(&run));
        run
    }
}

/// The items of a [`Shared`] list in order.
pub type Iter<'a, T> = std::iter::Chain<
    std::iter::Map<
        std::iter::FlatMap<
            std::slice::Iter<'a, Run<T>>,
            std::slice::Iter<'a, Arc<T>>,
            fn(&'a Run<T>) -> std::slice::Iter<'a, Arc<T>>,
        >,
        fn(&'a Arc<T>) -> &'a T,
    >,
    std::slice::Iter<'a, T>,
>;

impl<'a, T> IntoIterator for &'a Shared<T> {
    type Item = &'a T;
    type IntoIter = Iter<'a, T>;

    fn into_iter(self) -> Self::IntoIter {
        self.iter()
    }
}

impl<T: Clone> IntoIterator for Shared<T> {
    type Item = T;
    type IntoIter = std::vec::IntoIter<T>;

    fn into_iter(self) -> Self::IntoIter {
        if self.runs.is_empty() {
            return self.own.into_iter();
        }
        self.iter().cloned().collect::<Vec<T>>().into_iter()
    }
}

impl<T> Extend<T> for Shared<T> {
    fn extend<I: IntoIterator<Item = T>>(&mut self, items: I) {
        self.own.extend(items);
    }
}

impl<T> From<Vec<T>> for Shared<T> {
    fn from(own: Vec<T>) -> Self {
        Shared {
            runs: Vec::new(),
            own,
        }
    }
}

impl<T> FromIterator<T> for Shared<T> {
    fn from_iter<I: IntoIterator<Item = T>>(items: I) -> Self {
        items.into_iter().collect::<Vec<T>>().into()
    }
}

impl<T> std::ops::Index<usize> for Shared<T> {
    type Output = T;

    fn index(&self, at: usize) -> &T {
        match self.iter().nth(at) {
            Some(item) => item,
            None => panic!("no item {at} in a list of {}", self.len()),
        }
    }
}

/// Two lists are equal when their items are, shared or not.
impl<T: PartialEq> PartialEq for Shared<T> {
    fn eq(&self, other: &Self) -> bool {
        self.len() == other.len() && self.iter().eq(other.iter())
    }
}

impl<T: Eq> Eq for Shared<T> {}

impl<T: fmt::Debug> fmt::Debug for Shared<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_list().entries(self).finish()
    }
}

impl<T: serde::Serialize> serde::Serialize for Shared<T> {
    fn serialize<S: serde::Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        s.collect_seq(self)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn list(items: impl IntoIterator<Item = u32>) -> Shared<String> {
        items.into_iter().map(|i| format!("item {i}")).collect()
    }

    #[test]
    fn a_shared_list_has_the_items_of_the_plain_one() {
        let mut pool = Pool::default();
        for n in [0, 1, 63, 64, 65, 1000, 5000] {
            let plain = list(0..n);
            let mut shared = plain.clone();
            shared.share(&mut pool);
            assert!(shared.own.is_empty());
            assert_eq!(shared, plain);
            assert_eq!(shared.len(), n as usize);
            assert_eq!(shared.is_empty(), n == 0);
            // Again: nothing is left to share.
            shared.share(&mut pool);
            shared.push("last".into());
            assert_eq!(shared[n as usize], "last");
            assert_ne!(shared, plain);

            let mut both = list(7..9);
            both.append(shared.clone());
            both.append(list(3..4));
            let items = |l: &Shared<String>| l.iter().cloned().collect::<Vec<_>>();
            let want = [items(&list(7..9)), items(&shared), items(&list(3..4))].concat();
            assert_eq!(items(&both), want);
            assert_eq!(both.into_iter().collect::<Vec<_>>(), want);
        }
        // The same item twice is there twice.
        let mut twice = list([1, 1, 2, 1]);
        twice.share(&mut pool);
        assert_eq!(twice, list([1, 1, 2, 1]));
    }

    #[test]
    fn the_last_items_are_taken_back() {
        let mut l = list(0..5);
        assert_eq!(l.take_back(3), ["item 3", "item 4"]);
        assert_eq!(l, list(0..3));
        assert!(l.take_back(7).is_empty());
        l.share(&mut Pool::default());
        l.push("own".into());
        l.push("last".into());
        assert_eq!(l.take_back(4), ["last"]);
        assert_eq!(l.take_back(1), ["own"]);
        assert_eq!(l, list(0..3));
    }

    /// No item of a list needs to end a run, so one of a repository's making
    /// can have none that does: a run ends at its longest all the same.
    #[test]
    fn a_run_has_an_end_whatever_is_in_the_list() {
        let ends = |s: &String| {
            let mut h = DefaultHasher::new();
            s.hash(&mut h);
            h.finish().trailing_zeros() >= END_BITS
        };
        let open: Vec<String> = list(0..5000).into_iter().filter(|s| !ends(s)).collect();
        let mut l: Shared<String> = open.iter().cloned().collect();
        l.share(&mut Pool::default());
        let lengths: Vec<usize> = l.runs.iter().map(|r| r.len()).collect();
        let (last, whole) = lengths.split_last().unwrap();
        assert!(whole.len() > 5 && whole.iter().all(|n| *n == MAX_RUN));
        assert!(*last <= MAX_RUN);
        assert_eq!(l, open.into());
    }

    /// One item more, less or changed costs that item and the run it is in.
    #[test]
    fn a_list_that_differs_in_one_item_adds_little() {
        let mut pool = Pool::default();
        list(0..20_000).share(&mut pool);
        let (items, runs) = (pool.items.len(), pool.runs.len());
        assert_eq!(items, 20_000);
        for at in 0..100 {
            let mut l = list((0..20_000).filter(|i| *i != at * 7));
            l.share(&mut pool);
            let mut l = list((0..at * 7).chain([100_000 + at]).chain(at * 7..20_000));
            l.share(&mut pool);
        }
        assert_eq!(pool.items.len(), items + 100);
        assert!(pool.runs.len() <= runs + 100 * 4, "{}", pool.runs.len());
    }
}
