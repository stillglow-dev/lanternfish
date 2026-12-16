//! Listing confirmations (R83, `docs/design/location-check-cost.md` §3.1):
//! which repos a complete, successful repo listing saw at the git URL the
//! reconciler will use. The reconciler's gate before the advertisement
//! (G) may be skipped for a repo confirmed here; every check after the
//! advertisement still runs.
//!
//! The rules (H-2):
//! - filled only from a complete listing, never page by page;
//! - timestamped at the listing's **start**, and aged by `Instant` at the
//!   moment of the question; an entry whose wall time is ahead of the
//!   clock is stale;
//! - replaced whole by each listing, never merged; only listings confirm;
//! - evicted on any check that does not end `Ok`.
//!
//! `confirmed_since` answers the repo's last successful poll at or before
//! the listing's start (§3.5, R-2): the newest advertisement taken while
//! the location was confirmed.

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use lanternfish_scm::model::{RepoKey, UnixMillis};

/// `max_age` default **[T]**: a confirmation is fresh this long after its
/// listing's start.
pub const MAX_AGE_DEFAULT: Duration = Duration::from_secs(1800);
/// `max_age` ceiling, enforced by config validation.
pub const MAX_AGE_CEILING: Duration = Duration::from_secs(3600);

/// The clocks a confirmation is aged by (a seam for tests).
pub trait ConfirmClock: Send + Sync + std::fmt::Debug {
    fn wall(&self) -> UnixMillis;
    fn mono(&self) -> Instant;
}

/// The system clocks.
#[derive(Debug, Default)]
pub struct SystemClocks;

impl ConfirmClock for SystemClocks {
    fn wall(&self) -> UnixMillis {
        UnixMillis::now()
    }
    fn mono(&self) -> Instant {
        Instant::now()
    }
}

/// What a listing captured at its start.
#[derive(Debug, Clone)]
pub struct ListingStart {
    pub at: UnixMillis,
    pub mono: Instant,
    /// Each repo's `last_poll_at` as the store held it at the start.
    pub polls: BTreeMap<RepoKey, Option<UnixMillis>>,
    /// Each repo's git URL as the store held it at the start (review
    /// L-4): the poll above was taken there, so it confirms nothing at
    /// another URL.
    pub urls: BTreeMap<RepoKey, String>,
}

#[derive(Debug)]
struct Entry {
    url: String,
    last_poll: Option<UnixMillis>,
}

#[derive(Debug)]
struct Listing {
    at: UnixMillis,
    mono: Instant,
    entries: BTreeMap<RepoKey, Entry>,
}

/// One host's listing confirmations (in memory; a restart starts empty).
#[derive(Debug)]
pub struct ListingConfirmations {
    max_age: Duration,
    clock: Mutex<Arc<dyn ConfirmClock>>,
    state: Mutex<Option<Listing>>,
}

impl Default for ListingConfirmations {
    fn default() -> Self {
        Self::new(MAX_AGE_DEFAULT)
    }
}

impl ListingConfirmations {
    pub fn new(max_age: Duration) -> Self {
        Self {
            max_age,
            clock: Mutex::new(Arc::new(SystemClocks)),
            state: Mutex::new(None),
        }
    }

    /// Replace the clocks (tests).
    pub fn set_clock(&self, c: Arc<dyn ConfirmClock>) {
        *self.clock.lock().unwrap() = c;
    }

    pub fn max_age(&self) -> Duration {
        self.max_age
    }

    /// Capture a listing's start: the time, and each repo's last poll
    /// and the URL it was taken at.
    pub fn start(
        &self,
        polls: BTreeMap<RepoKey, Option<UnixMillis>>,
        urls: BTreeMap<RepoKey, String>,
    ) -> ListingStart {
        let c = self.clock.lock().unwrap().clone();
        ListingStart {
            at: c.wall(),
            mono: c.mono(),
            polls,
            urls,
        }
    }

    /// A complete, successful listing that started at `start` saw each of
    /// `listed` at its URL. Replaces every earlier confirmation.
    pub fn complete(
        &self,
        start: ListingStart,
        listed: impl IntoIterator<Item = (RepoKey, String)>,
    ) {
        let entries = listed
            .into_iter()
            .map(|(k, url)| {
                // A poll taken at another URL than the listed one is not
                // bracketed by the listings at this URL (review L-4).
                let last_poll = if start.urls.get(&k) == Some(&url) {
                    start.polls.get(&k).copied().flatten()
                } else {
                    None
                };
                (k, Entry { url, last_poll })
            })
            .collect();
        *self.state.lock().unwrap() = Some(Listing {
            at: start.at,
            mono: start.mono,
            entries,
        });
    }

    /// The last poll at or before the confirming listing's start, when a
    /// fresh listing confirmed `url` for `key`.
    pub fn confirmed_since(&self, key: &RepoKey, url: &str) -> Option<UnixMillis> {
        let c = self.clock.lock().unwrap().clone();
        let st = self.state.lock().unwrap();
        let l = st.as_ref()?;
        // (c): aged by `Instant` now, at the question; a start ahead of
        // the wall clock is not trusted.
        if l.at > c.wall() || c.mono().saturating_duration_since(l.mono) > self.max_age {
            return None;
        }
        let e = l.entries.get(key)?;
        if e.url != url {
            return None;
        }
        // The last poll at or before the listing's start (§3.5): a repo
        // never polled before it has no confirmed advertisement.
        e.last_poll.filter(|p| *p <= l.at)
    }

    /// Drop `key`'s confirmation.
    pub fn evict(&self, key: &RepoKey) {
        if let Some(l) = self.state.lock().unwrap().as_mut() {
            l.entries.remove(key);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use lanternfish_scm::model::{HostId, HostRepoId};

    #[derive(Debug)]
    struct Fake {
        base: Instant,
        mono_ms: Mutex<u64>,
        wall: Mutex<UnixMillis>,
    }

    impl Fake {
        fn at(wall: UnixMillis) -> Arc<Self> {
            Arc::new(Self {
                base: Instant::now(),
                mono_ms: Mutex::new(0),
                wall: Mutex::new(wall),
            })
        }
        /// Both clocks move by `ms`.
        fn tick(&self, ms: u64) {
            *self.mono_ms.lock().unwrap() += ms;
            let mut w = self.wall.lock().unwrap();
            *w = UnixMillis(w.0 + ms as i64);
        }
        /// The wall clock alone jumps (a step back, or forward).
        fn set_wall(&self, w: UnixMillis) {
            *self.wall.lock().unwrap() = w;
        }
    }

    impl ConfirmClock for Fake {
        fn wall(&self) -> UnixMillis {
            *self.wall.lock().unwrap()
        }
        fn mono(&self) -> Instant {
            self.base + Duration::from_millis(*self.mono_ms.lock().unwrap())
        }
    }

    fn key(n: &str) -> RepoKey {
        RepoKey::new(HostId::new("bbc").unwrap(), HostRepoId::new(n).unwrap())
    }

    const URL: &str = "https://bitbucket.org/acme/app.git";
    const MIN: u64 = 60_000;

    fn map(clock: &Arc<Fake>) -> ListingConfirmations {
        let m = ListingConfirmations::new(Duration::from_secs(1800));
        m.set_clock(clock.clone());
        m
    }

    fn list(
        m: &ListingConfirmations,
        polls: &[(&str, Option<UnixMillis>)],
        clock: &Fake,
        took: u64,
    ) {
        let s = m.start(
            polls.iter().map(|(k, p)| (key(k), *p)).collect(),
            polls
                .iter()
                .map(|(k, _)| (key(k), URL.to_string()))
                .collect(),
        );
        clock.tick(took);
        m.complete(s, polls.iter().map(|(k, _)| (key(k), URL.to_string())));
    }

    /// R83 test 15: an entry is aged from its listing's **start**, not its
    /// completion, and answers the repo's last poll at the start, not the
    /// listing's time.
    #[test]
    fn the_confirmation_time_is_the_listing_start() {
        let t0 = UnixMillis(1_000_000_000);
        let c = Fake::at(t0);
        let m = map(&c);
        let last = UnixMillis(t0.0 - 5 * MIN as i64);
        list(&m, &[("app", Some(last))], &c, 10 * MIN);
        c.tick(15 * MIN); // 25 min after the start
        assert_eq!(m.confirmed_since(&key("app"), URL), Some(last));
        c.tick(6 * MIN); // 31 min after the start, 21 after completion
        assert_eq!(m.confirmed_since(&key("app"), URL), None);
    }

    /// R83 test 16: a listing replaces the map: a repo it did not see is
    /// unconfirmed at once.
    #[test]
    fn a_repo_absent_from_a_successful_listing_is_unconfirmed() {
        let c = Fake::at(UnixMillis(1_000_000_000));
        let m = map(&c);
        let p = Some(UnixMillis(999_000_000));
        list(&m, &[("app", p), ("lib", p)], &c, MIN);
        assert_eq!(m.confirmed_since(&key("lib"), URL), p);
        list(&m, &[("app", p)], &c, MIN);
        assert_eq!(m.confirmed_since(&key("app"), URL), p);
        assert_eq!(m.confirmed_since(&key("lib"), URL), None);
    }

    /// R83 test 17: the URL must be the one the listing confirmed.
    #[test]
    fn confirmed_since_with_another_url_is_none() {
        let c = Fake::at(UnixMillis(1_000_000_000));
        let m = map(&c);
        let p = Some(UnixMillis(999_000_000));
        list(&m, &[("app", p)], &c, MIN);
        assert_eq!(m.confirmed_since(&key("app"), URL), p);
        assert_eq!(
            m.confirmed_since(&key("app"), "https://bitbucket.org/acme/app-old.git"),
            None
        );
    }

    /// R83 test 19: an aged entry is not fresh (by `Instant`), and neither
    /// is one whose wall time is ahead of the clock. A repo with no poll
    /// before the listing has nothing to answer.
    #[test]
    fn an_aged_or_future_entry_is_not_fresh() {
        let t0 = UnixMillis(1_000_000_000);
        let c = Fake::at(t0);
        let m = map(&c);
        let p = Some(UnixMillis(t0.0 - MIN as i64));
        list(&m, &[("app", p), ("new", None)], &c, MIN);
        assert_eq!(m.confirmed_since(&key("app"), URL), p);
        assert_eq!(m.confirmed_since(&key("new"), URL), None, "never polled");
        // The wall clock steps back before the listing's start.
        c.set_wall(UnixMillis(t0.0 - 10 * MIN as i64));
        assert_eq!(m.confirmed_since(&key("app"), URL), None, "future entry");
        c.set_wall(UnixMillis(t0.0 + 2 * MIN as i64));
        assert_eq!(m.confirmed_since(&key("app"), URL), p);
        // Monotonic age past max_age, whatever the wall clock says.
        *c.mono_ms.lock().unwrap() += 31 * MIN;
        assert_eq!(m.confirmed_since(&key("app"), URL), None, "aged");
    }

    /// R83 review L-4: a repo whose stored URL at the listing's start
    /// differs from the listed one (it moved in between) has no
    /// confirmed poll, so G runs.
    #[test]
    fn a_poll_taken_at_another_url_confirms_nothing() {
        let c = Fake::at(UnixMillis(1_000_000_000));
        let m = map(&c);
        let p = Some(UnixMillis(999_000_000));
        let old = "https://bitbucket.org/acme/app-old.git";
        let s = m.start(
            [(key("app"), p), (key("lib"), p)].into(),
            [(key("app"), old.to_string()), (key("lib"), URL.to_string())].into(),
        );
        c.tick(MIN);
        m.complete(
            s,
            [(key("app"), URL.to_string()), (key("lib"), URL.to_string())],
        );
        assert_eq!(m.confirmed_since(&key("app"), URL), None, "moved");
        assert_eq!(m.confirmed_since(&key("lib"), URL), p, "unmoved");
    }

    /// R83 (f): `evict` drops one repo's confirmation only.
    #[test]
    fn evict_drops_one_repo() {
        let c = Fake::at(UnixMillis(1_000_000_000));
        let m = map(&c);
        let p = Some(UnixMillis(999_000_000));
        list(&m, &[("app", p), ("lib", p)], &c, MIN);
        assert_eq!(m.confirmed_since(&key("app"), URL), p);
        m.evict(&key("app"));
        assert_eq!(m.confirmed_since(&key("app"), URL), None);
        assert_eq!(m.confirmed_since(&key("lib"), URL), p);
    }
}
