//! The memory all searches of a server share.
//!
//! The first [`Budgets::held_free_bytes`](crate::admission::Budgets) of
//! what a search holds are its own: an ordinary search never comes here.
//! One that holds more first takes all it may come to hold, at once: it
//! waits with none of the room in hand, so searches never wait for each
//! other in a circle. When the run ends it gives back what it did not use,
//! and the rest when the answer is dropped, on every path.
//!
//! One caller has at most half of the room. Of those who wait, the caller
//! who has least is next, and then the first who came: a caller with many
//! searches does not keep out one with a single search.
//!
//! A reply counts here until it was sent or its client is gone. Of all
//! replies of one caller that wait, whatever the calls they came from, the
//! first `held_free_bytes` are free and the rest is taken from the room, so
//! many small replies are bounded like one large one.
//!
//! What is charged is what the caller sees; what others hold decides
//! whether there is room, as with any memory that is shared.

use std::collections::HashMap;
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use super::{Core, Ctx};
use crate::admission::{Budgets, CancelToken, no_room};
use crate::error::ToolError;
use crate::principal::PrincipalId;

/// How long a search waits for room [T].
pub(crate) const WAIT: Duration = Duration::from_secs(5);
/// How often one that waits looks whether it should stop.
const LOOK: Duration = Duration::from_millis(50);

#[derive(Debug, Default)]
struct Used {
    all: usize,
    of: HashMap<PrincipalId, usize>,
    /// Bytes of each caller's replies that are not sent yet, the free ones
    /// included.
    replies: HashMap<PrincipalId, usize>,
    /// Who waits, in the order they came, and for how much.
    waiting: Vec<(u64, PrincipalId, usize)>,
    ticket: u64,
}

impl Used {
    fn by(&self, who: &PrincipalId) -> usize {
        self.of.get(who).copied().unwrap_or(0)
    }

    fn give_back(&mut self, who: &PrincipalId, bytes: usize) {
        self.all -= bytes;
        if let Some(n) = self.of.get_mut(who) {
            *n -= bytes;
            if *n == 0 {
                self.of.remove(who);
            }
        }
    }

    fn reply_sent(&mut self, who: &PrincipalId, bytes: usize, free: usize) {
        let Some(n) = self.replies.get_mut(who) else {
            return;
        };
        let before = *n;
        *n -= bytes;
        let after = *n;
        if after == 0 {
            self.replies.remove(who);
        }
        let less = before.saturating_sub(free) - after.saturating_sub(free);
        self.give_back(who, less);
    }
}

/// See the module docs.
#[derive(Debug)]
pub(crate) struct Room {
    most: usize,
    used: Mutex<Used>,
    freed: Condvar,
}

impl Room {
    pub(crate) fn new(most: usize) -> Self {
        Room {
            most,
            used: Mutex::default(),
            freed: Condvar::new(),
        }
    }

    /// The most one caller may have.
    pub(crate) fn each(&self) -> usize {
        self.most / 2
    }

    fn lock(&self) -> MutexGuard<'_, Used> {
        // Plain numbers, changed together: a panic elsewhere leaves them
        // right.
        self.used.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// `bytes` for a reply to `who`, of whose waiting replies the first
    /// `free` bytes take no room; `None` when there is no room now. It does
    /// not wait: what the reply is made of is held already.
    fn reply(self: &Arc<Self>, who: &PrincipalId, bytes: usize, free: usize) -> Option<Taken> {
        let mut u = self.lock();
        let before = u.replies.get(who).copied().unwrap_or(0);
        let after = before.checked_add(bytes)?;
        let more = after.saturating_sub(free) - before.saturating_sub(free);
        if more > 0 {
            if !self.fits(&u, who, more) {
                return None;
            }
            u.all += more;
            *u.of.entry(who.clone()).or_default() += more;
        }
        u.replies.insert(who.clone(), after);
        Some(Taken(Some(Part {
            room: self.clone(),
            who: who.clone(),
            bytes,
            reply: Some(free),
        })))
    }

    fn fits(&self, u: &Used, who: &PrincipalId, bytes: usize) -> bool {
        bytes <= self.most - u.all && bytes <= self.each().saturating_sub(u.by(who))
    }

    /// Whether `ticket` is the next of those there is room for.
    fn next(&self, u: &Used, ticket: u64) -> bool {
        u.waiting
            .iter()
            .filter(|(_, who, bytes)| self.fits(u, who, *bytes))
            .min_by_key(|(t, who, _)| (u.by(who), *t))
            .is_some_and(|(t, ..)| *t == ticket)
    }

    /// `bytes` for `who`, now or after at most `wait`; `None` when there is
    /// no room by then, or `cancel` says to stop.
    pub(crate) fn take(
        self: &Arc<Self>,
        who: &PrincipalId,
        bytes: usize,
        wait: Duration,
        cancel: &CancelToken,
    ) -> Option<Taken> {
        if bytes > self.each() {
            return None;
        }
        let until = Instant::now().checked_add(wait);
        let mut u = self.lock();
        let ticket = u.ticket;
        u.ticket += 1;
        u.waiting.push((ticket, who.clone(), bytes));
        let got = loop {
            if self.next(&u, ticket) {
                break true;
            }
            let left = until.map_or(LOOK, |t| t.saturating_duration_since(Instant::now()));
            if left.is_zero() || cancel.check().is_some() {
                break false;
            }
            u = self
                .freed
                .wait_timeout(u, left.min(LOOK))
                .unwrap_or_else(|e| e.into_inner())
                .0;
        };
        u.waiting.retain(|(t, ..)| *t != ticket);
        if got {
            u.all += bytes;
            *u.of.entry(who.clone()).or_default() += bytes;
        }
        drop(u);
        // Another may be next now.
        self.freed.notify_all();
        got.then(|| {
            Taken(Some(Part {
                room: self.clone(),
                who: who.clone(),
                bytes,
                reply: None,
            }))
        })
    }

    /// Bytes taken now.
    #[cfg(test)]
    pub(crate) fn taken(&self) -> usize {
        self.lock().all
    }
}

#[derive(Debug)]
struct Part {
    room: Arc<Room>,
    who: PrincipalId,
    bytes: usize,
    /// It is a reply's, and this much of all the caller's replies is free.
    reply: Option<usize>,
}

/// Bytes of a [`Room`], given back when dropped. It is no part of an
/// answer's value: any two are equal, and a clone has none.
#[derive(Debug, Default)]
pub struct Taken(Option<Part>);

impl Clone for Taken {
    fn clone(&self) -> Self {
        Taken(None)
    }
}

impl PartialEq for Taken {
    fn eq(&self, _: &Self) -> bool {
        true
    }
}

impl Eq for Taken {}

fn take_reply(
    room: &Arc<Room>,
    b: &Budgets,
    who: &PrincipalId,
    bytes: usize,
) -> Result<Taken, ToolError> {
    if b.held_shared_bytes == usize::MAX {
        return Ok(Taken::default());
    }
    room.reply(who, bytes, b.held_free_bytes)
        .ok_or_else(no_room)
}

impl Ctx {
    /// Room for a reply of `bytes`, until it was sent.
    pub(crate) fn take_reply(&self, bytes: usize) -> Result<Taken, ToolError> {
        take_reply(&self.room, &self.budgets, &self.who, bytes)
    }
}

impl Core {
    /// Room for a reply of `bytes` to `who`, until it was sent.
    pub(crate) fn take_reply(&self, who: &PrincipalId, bytes: usize) -> Result<Taken, ToolError> {
        take_reply(&self.room, &self.budgets, who, bytes)
    }
}

impl Taken {
    /// Give back all but `bytes`.
    pub(crate) fn keep(&mut self, bytes: usize) {
        let Some(p) = &mut self.0 else {
            return;
        };
        if p.bytes <= bytes {
            return;
        }
        let less = p.bytes - bytes;
        p.bytes = bytes;
        let mut u = p.room.lock();
        match p.reply {
            None => u.give_back(&p.who, less),
            Some(free) => u.reply_sent(&p.who, less, free),
        }
        drop(u);
        p.room.freed.notify_all();
    }
}

impl Drop for Taken {
    fn drop(&mut self) {
        self.keep(0);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Long enough for any machine; a test that fails ends.
    const LONG: Duration = Duration::from_secs(100);

    fn who(n: &str) -> PrincipalId {
        PrincipalId::new(n)
    }

    fn take(r: &Arc<Room>, n: &str, bytes: usize) -> Option<Taken> {
        r.take(&who(n), bytes, Duration::ZERO, &CancelToken::new())
    }

    #[test]
    fn room_is_given_back_on_every_path() {
        let r = Arc::new(Room::new(100));
        let mut a = take(&r, "a", 40).unwrap();
        assert_eq!(r.taken(), 40);
        a.keep(10);
        a.keep(30);
        assert_eq!(r.taken(), 10);
        assert!(a.clone().0.is_none());
        drop(a.clone());
        assert_eq!(r.taken(), 10);
        let held = r.clone();
        let gone = std::thread::spawn(move || {
            let _b = take(&held, "b", 50).unwrap();
            assert_eq!(held.taken(), 60);
            panic!("a search that ends so");
        });
        assert!(gone.join().is_err());
        assert_eq!(r.taken(), 10);
        drop(a);
        assert_eq!(r.taken(), 0);
        let u = r.lock();
        assert!(u.of.is_empty() && u.waiting.is_empty());
    }

    /// The first bytes of all replies of a caller together are free, in
    /// whatever order they are sent; the rest is in the room, and one
    /// caller has half of it.
    #[test]
    fn replies_that_wait_count_together() {
        let r = Arc::new(Room::new(100));
        let (a, b) = (who("a"), who("b"));
        let mut kept: Vec<Taken> = (0..4).map(|_| r.reply(&a, 10, 30).unwrap()).collect();
        assert_eq!(r.taken(), 10);
        kept.extend((0..4).map(|_| r.reply(&a, 10, 30).unwrap()));
        assert_eq!(r.taken(), 50);
        assert!(r.reply(&a, 1, 30).is_none());
        // What she holds is in no one's way who has a free part.
        let _full = take(&r, "c", 50).unwrap();
        let other = r.reply(&b, 30, 30).unwrap();
        assert!(r.reply(&b, 1, 30).is_none());
        drop(kept.remove(0));
        assert_eq!(r.taken(), 90);
        kept.push(r.reply(&a, 10, 30).unwrap());
        assert_eq!(r.taken(), 100);
        for left in [90, 80, 70, 60, 50, 50, 50, 50] {
            drop(kept.remove(0));
            assert_eq!(r.taken(), left);
        }
        drop(other);
        assert!(r.lock().replies.is_empty());
        assert!(r.reply(&a, usize::MAX, 30).is_none());
    }

    #[test]
    fn one_caller_has_half_at_most() {
        let r = Arc::new(Room::new(100));
        assert!(take(&r, "a", 51).is_none());
        let _a = take(&r, "a", 30).unwrap();
        assert!(take(&r, "a", 21).is_none());
        let _a2 = take(&r, "a", 20).unwrap();
        let _b = take(&r, "b", 50).unwrap();
        assert!(take(&r, "c", 1).is_none());
        assert_eq!(r.taken(), 100);
    }

    /// Of those who wait, the caller who has least comes first.
    #[test]
    fn a_caller_with_one_search_is_next() {
        let r = Arc::new(Room::new(100));
        let a = take(&r, "a", 40).unwrap();
        let b = take(&r, "b", 50).unwrap();
        let (tell, order) = std::sync::mpsc::channel();
        std::thread::scope(|s| {
            for (i, (name, bytes)) in [("b", 40), ("b", 40), ("c", 40)].into_iter().enumerate() {
                let (r2, tell) = (r.clone(), tell.clone());
                s.spawn(move || {
                    let t = r2.take(&who(name), bytes, LONG, &CancelToken::new());
                    tell.send((name, t.is_some())).unwrap();
                });
                while r.lock().waiting.len() <= i {
                    std::thread::yield_now();
                }
            }
            // "b" has 50 yet, so only "c" can be next; then the others.
            drop(a);
            assert_eq!(order.recv().unwrap(), ("c", true));
            drop(b);
            assert_eq!(order.recv().unwrap(), ("b", true));
            assert_eq!(order.recv().unwrap(), ("b", true));
        });
        assert_eq!(r.taken(), 0);
    }

    /// A reply gives back what it took. Bytes of it that were free took
    /// nothing, and what the caller's searches hold stays theirs.
    #[test]
    fn a_reply_gives_back_what_it_took() {
        let r = Arc::new(Room::new(100));
        let a = who("a");
        let search = take(&r, "a", 20).unwrap();
        drop(r.reply(&a, 10, 30).unwrap());
        assert_eq!(r.taken(), 20);
        let (first, second) = (r.reply(&a, 25, 30).unwrap(), r.reply(&a, 25, 30).unwrap());
        assert_eq!(r.taken(), 40);
        drop(first);
        assert_eq!(r.taken(), 20);
        drop(second);
        assert_eq!(r.taken(), 20);
        drop(search);
        assert_eq!(r.taken(), 0);
    }

    /// There is room for one of two: not for the one who came first and
    /// has some already.
    #[test]
    fn the_caller_who_has_least_is_next() {
        let r = Arc::new(Room::new(100));
        let _a = take(&r, "a", 50).unwrap();
        let _b = take(&r, "b", 10).unwrap();
        let d = take(&r, "d", 40).unwrap();
        let (tell, order) = std::sync::mpsc::channel();
        std::thread::scope(|s| {
            for (i, name) in ["b", "c"].into_iter().enumerate() {
                let (r2, tell) = (r.clone(), tell.clone());
                s.spawn(move || {
                    let t = r2.take(&who(name), 30, LONG, &CancelToken::new());
                    tell.send((name, t.is_some())).unwrap();
                });
                while r.lock().waiting.len() <= i {
                    std::thread::yield_now();
                }
            }
            drop(d);
            assert_eq!(order.recv().unwrap(), ("c", true));
            assert_eq!(order.recv().unwrap(), ("b", true));
        });
    }

    #[test]
    fn a_cancelled_search_does_not_wait() {
        let r = Arc::new(Room::new(100));
        let _a = take(&r, "a", 50).unwrap();
        let _b = take(&r, "b", 50).unwrap();
        let stop = CancelToken::new();
        let since = Instant::now();
        std::thread::scope(|s| {
            let waits = s.spawn(|| r.take(&who("c"), 10, LONG, &stop).is_none());
            while r.lock().waiting.is_empty() {
                std::thread::yield_now();
            }
            stop.cancel();
            assert!(waits.join().unwrap());
        });
        assert!(since.elapsed() < LONG && r.lock().waiting.is_empty());
    }
}
