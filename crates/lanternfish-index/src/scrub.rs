//! Background scrub of open segments (lane index-robust, D1 owner
//! decision): [`crate::reader::Index::content`] checks a doc's sum the
//! first time it is read through a mapping and not again, so a byte that
//! goes bad on disk afterwards would be served through that mapping. The
//! scrub re-hashes every doc of every open segment, whatever its check
//! state, at a capped rate; a mismatch marks the doc bad in that mapping
//! (every later read fails with [`ContentCorrupt`]), logs the operator
//! line ([`crate::reader::log_corrupt`]) and is counted, so the daemon's
//! index role can compact.
//!
//! **Window.** A doc that goes bad after its first read is served
//! through the same mapping until the scrub reaches it: at most one
//! interval plus one pass (index bytes / the byte cap) after it went bad,
//! or two passes when a pass outlasts the interval (the next then starts
//! at once), or until the segment is reopened (a new mapping checks
//! again).
//!
//! **Lifetime.** The scrubber holds the [`ScrubSource`] (for the server, its
//! [`crate::generation::SegmentCache`], which holds only weak references)
//! and, per chunk of about 1 MiB, one strong reference to the segment it
//! is reading, dropped before it sleeps: a retired segment outlives its
//! last user by at most one chunk. (If the scrub held the last reference,
//! the segment, and its pin, is dropped on the scrub thread.)
//!
//! **Priority.** "Low priority" is the byte cap and the sleeps between
//! chunks; the thread's scheduling priority is not lowered. It takes no
//! lock a query or refresh takes beyond the cache's map lock, held only to
//! copy the weak list. Dropping the [`Scrubber`] stops it at its next chunk
//! boundary; nothing joins it, so shutdown never waits for it.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, Weak};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant, SystemTime};

use crate::generation::{Segment, SegmentCache};
use crate::reader::{ContentCorrupt, ContentVerify, log_corrupt};

/// Default time between the starts of two full passes.
pub const DEFAULT_INTERVAL: Duration = Duration::from_secs(24 * 3600);

/// Default byte cap (bytes hashed per second).
pub const DEFAULT_MAX_BYTES_PER_SEC: u64 = 32 << 20;

/// Bytes hashed between two looks at the clock, the stop flag and the
/// segment's liveness.
const CHUNK: u64 = 1 << 20;

/// Scrub settings. An `interval` or `max_bytes_per_sec` of 0 disables it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ScrubConfig {
    /// Time between the starts of two full passes; the first pass starts
    /// one interval after [`Scrubber::spawn`] (nothing is verified at open,
    /// so an earlier pass would add only I/O).
    pub interval: Duration,
    /// Bytes hashed per second, at most.
    pub max_bytes_per_sec: u64,
}

impl Default for ScrubConfig {
    fn default() -> Self {
        ScrubConfig {
            interval: DEFAULT_INTERVAL,
            max_bytes_per_sec: DEFAULT_MAX_BYTES_PER_SEC,
        }
    }
}

impl ScrubConfig {
    /// Whether a scrubber runs at all.
    pub fn enabled(&self) -> bool {
        !self.interval.is_zero() && self.max_bytes_per_sec > 0
    }
}

/// What the scrub walks: the open segments, as weak references.
pub trait ScrubSource: Send + Sync {
    /// The segments open now.
    fn segments(&self) -> Vec<Weak<Segment>>;
    /// How the segments read: with [`ContentVerify::Off`] nothing is
    /// checked, so no scrub runs.
    fn content_verify(&self) -> ContentVerify {
        ContentVerify::FirstRead
    }
}

impl ScrubSource for SegmentCache {
    fn segments(&self) -> Vec<Weak<Segment>> {
        SegmentCache::segments(self)
    }
    fn content_verify(&self) -> ContentVerify {
        SegmentCache::content_verify(self)
    }
}

/// Counters of a [`Scrubber`] (for ops and the index role).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ScrubStats {
    /// Full passes completed.
    pub passes: u64,
    /// When the last full pass ended.
    pub last_full_pass: Option<SystemTime>,
    /// Corrupt docs found, ever (a doc found in two passes counts twice).
    pub corrupt_docs: u64,
    /// Bytes hashed.
    pub bytes: u64,
    /// Passes that took longer than the interval (the next one started at
    /// once).
    pub overruns: u64,
}

/// One pass's result ([`scrub_once`]).
#[derive(Debug, Default)]
pub struct ScrubPass {
    /// Bytes hashed.
    pub bytes: u64,
    /// The docs found corrupt, now marked bad in their mapping.
    pub corrupt: Vec<ContentCorrupt>,
    /// The pass was stopped before the end.
    pub stopped: bool,
}

/// One full pass over `source`'s segments now, without a rate cap (tests,
/// and an operator's one-shot check). Logs a corrupt doc as the
/// background scrub does.
pub fn scrub_once(source: &dyn ScrubSource) -> ScrubPass {
    pass(source, &AtomicBool::new(false), None, |_| {})
}

/// `stats`, when given, counts bytes and corrupt docs as they are found
/// (the index role reads `corrupt_docs` between runs).
fn pass(
    source: &dyn ScrubSource,
    stop: &AtomicBool,
    stats: Option<&Mutex<ScrubStats>>,
    mut pace: impl FnMut(u64),
) -> ScrubPass {
    let count = |bytes: u64, corrupt: u64| {
        if let Some(st) = stats {
            let mut st = st.lock().unwrap_or_else(|e| e.into_inner());
            st.bytes += bytes;
            st.corrupt_docs += corrupt;
        }
    };
    let mut out = ScrubPass::default();
    for w in source.segments() {
        let mut doc = 0u32;
        loop {
            if stop.load(Ordering::Acquire) {
                out.stopped = true;
                return out;
            }
            // One strong reference per chunk, dropped before pacing.
            let Some(seg) = w.upgrade() else { break };
            let Some(ix) = seg.index().filter(|ix| ix.checks_content()) else {
                break;
            };
            let n = ix.n_docs();
            if doc >= n {
                break;
            }
            let mut chunk = 0u64;
            while doc < n && chunk < CHUNK {
                match ix.scrub_doc(doc) {
                    Ok(Ok(b)) => chunk += b,
                    Ok(Err(c)) => {
                        log_corrupt(&c, "the background scrub found a corrupt document");
                        out.corrupt.push(c);
                        count(0, 1);
                    }
                    // The doc table points outside the content (refused
                    // at read time too): nothing more to check here.
                    Err(_) => doc = n,
                }
                doc = doc.saturating_add(1);
            }
            drop(seg);
            out.bytes += chunk;
            count(chunk, 0);
            pace(chunk);
        }
    }
    out
}

struct Shared {
    stop: AtomicBool,
    stats: Mutex<ScrubStats>,
}

/// A background scrub thread. Dropping it stops the thread at its next
/// chunk boundary (without waiting for it).
pub struct Scrubber {
    shared: Arc<Shared>,
    thread: Option<JoinHandle<()>>,
}

impl std::fmt::Debug for Scrubber {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Scrubber")
            .field("stats", &self.stats())
            .finish()
    }
}

impl Scrubber {
    /// Start scrubbing `source` under `cfg`; `None` when `cfg` disables it
    /// or `source` reads with verification off.
    pub fn spawn(cfg: ScrubConfig, source: Arc<dyn ScrubSource>) -> Option<Scrubber> {
        if !cfg.enabled() || source.content_verify() == ContentVerify::Off {
            return None;
        }
        let shared = Arc::new(Shared {
            stop: AtomicBool::new(false),
            stats: Mutex::new(ScrubStats::default()),
        });
        let s = shared.clone();
        let thread = thread::Builder::new()
            .name("lanternfish-scrub".into())
            .spawn(move || run(cfg, &*source, &s));
        let thread = match thread {
            Ok(t) => t,
            Err(e) => {
                // Not silent: without the scrub the window has no bound.
                eprintln!(
                    "lanternfish: the background scrub could not start ({e}); a byte that goes \
                     bad after its document was first read is served until the index is reopened"
                );
                return None;
            }
        };
        Some(Scrubber {
            shared,
            thread: Some(thread),
        })
    }

    /// The counters so far.
    pub fn stats(&self) -> ScrubStats {
        self.shared
            .stats
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }
}

impl Drop for Scrubber {
    fn drop(&mut self) {
        self.shared.stop.store(true, Ordering::Release);
        if let Some(t) = self.thread.take() {
            t.thread().unpark();
        }
    }
}

/// Sleep until `until`, or until stopped; whether stopped.
fn sleep_until(until: Instant, stop: &AtomicBool) -> bool {
    loop {
        if stop.load(Ordering::Acquire) {
            return true;
        }
        let now = Instant::now();
        if now >= until {
            return false;
        }
        thread::park_timeout(until - now);
    }
}

fn run(cfg: ScrubConfig, source: &dyn ScrubSource, s: &Shared) {
    let mut next = Instant::now() + cfg.interval;
    loop {
        if sleep_until(next, &s.stop) {
            return;
        }
        let start = Instant::now();
        let mut paced = Instant::now();
        let r = pass(source, &s.stop, Some(&s.stats), |bytes| {
            // Spend at least bytes / cap seconds per chunk.
            let need = Duration::from_secs_f64(bytes as f64 / cfg.max_bytes_per_sec as f64);
            paced += need;
            if paced < Instant::now() {
                paced = Instant::now();
            }
            sleep_until(paced, &s.stop);
        });
        let mut st = s.stats.lock().unwrap_or_else(|e| e.into_inner());
        if r.stopped {
            return;
        }
        st.passes += 1;
        st.last_full_pass = Some(SystemTime::now());
        if start.elapsed() >= cfg.interval {
            st.overruns += 1;
            // A warning: the window is now two passes, not one interval
            // plus one pass (review LOW 2).
            eprintln!(
                "lanternfish: warning: a scrub pass took {:?}, longer than its interval {:?}; \
                 the next starts now, so a byte that goes bad can be served for up to two \
                 passes (raise the byte cap or the interval)",
                start.elapsed(),
                cfg.interval
            );
            next = Instant::now();
        } else {
            next = start + cfg.interval;
        }
    }
}
