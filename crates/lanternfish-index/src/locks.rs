//! The snapshot lock protocol (design `serving-incremental.md` §2): three
//! advisory locks, all [`lanternfish_core::Lease`]s, none of which waits
//! for long.
//!
//! | Lock | Lock file | Held by |
//! |---|---|---|
//! | **writer** | `<index>/writer.lock` | `update`, `compact` and `index`, exclusive, for the whole run: one writer at a time |
//! | **publish** | `<index>.lock` (the data-root lease of the index directory) | exclusive: a writer, only around publish and GC; shared: a reader, only while it reads `CURRENT` and pins what it names |
//! | **pin** | `<index>/pins/<segment>.lock` | shared: every open pinned generation that uses the segment; exclusive: GC, just before it removes the segment |
//!
//! - A reader takes the publish lock shared, reads `CURRENT`, pins every
//!   segment it names, and releases the publish lock
//!   ([`read_current_pinned`]). GC runs only under the publish lock held
//!   exclusive, so it never sees a half-made pin, and it removes a segment
//!   only after taking that segment's pin exclusive: a pinned segment is
//!   never removed.
//! - Pins live in `pins/`, not under `segments/`, so that the segment sweep
//!   never touches a pin's lock file.
//! - A writer never pins: `flock` is per open file description, so the
//!   writer's own pin would block its own GC. The writer lock already
//!   excludes every other GC.
//! - GC unlinks a pin's lock file while holding it exclusive. That is safe
//!   here (unlike the general rule in `lanternfish_core::lease`) because
//!   pin files are only opened under the publish lock, which GC holds
//!   exclusive, so no other process can hold or be about to lock that
//!   inode.
//!
//! **Caller-held publish lock.** Code that already holds the index
//! directory's exclusive data-root lease for its whole run (the bench
//! harness, `lanternfish index` on a directory without `CURRENT`) passes
//! [`PublishMode::CallerHeld`]: taking the publish lock again from the same
//! process would conflict with the caller's own lock. `lanternfish index`
//! on a directory with `CURRENT` holds no lease and rebuilds through
//! [`crate::SpikeEngine::rebuild`], taking the publish lock only around
//! publish and GC.

use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{Context, Result, bail};
use lanternfish_core::{Lease, LeaseError, LeaseMode};

use crate::snapshot::{BASE_IN_PLACE, SEGMENTS_DIR, SnapshotRecord, read_record};

/// Directory of the per-segment pin lock files.
pub const PINS_DIR: &str = "pins";
/// Name (under the index directory) whose lock file is the writer lock.
pub const WRITER_LOCK: &str = "writer";
/// Pin name of the base built in place ([`BASE_IN_PLACE`]).
pub const BASE_IN_PLACE_PIN: &str = "base-inplace";
/// Prefix of the segment directories GC has unlinked from the namespace
/// but not yet deleted.
pub const TRASH_PREFIX: &str = "trash-";
/// Attempts to take the publish lock before giving up [T].
pub const PUBLISH_LOCK_TRIES: u32 = 20;
/// Pause between publish-lock attempts [T].
pub const PUBLISH_LOCK_PAUSE: Duration = Duration::from_millis(50);
/// How long a writer with finished work waits for the publish lock before
/// giving up ([`PublishGuard::take_to_publish`]) [T]: a reader holds it
/// shared only while resolving `CURRENT`, so a finished build (a full
/// rebuild, possibly) is not discarded for a momentary reader.
pub const PUBLISH_WAIT: Duration = Duration::from_secs(30);

/// The pin name of a segment directory as `CURRENT` records it:
/// [`BASE_IN_PLACE_PIN`] for `.`, else the directory name under
/// `segments/`.
pub fn segment_name(rel_dir: &str) -> Result<String> {
    if rel_dir == BASE_IN_PLACE {
        return Ok(BASE_IN_PLACE_PIN.to_owned());
    }
    let name = rel_dir
        .strip_prefix(SEGMENTS_DIR)
        .and_then(|r| r.strip_prefix('/'))
        .with_context(|| format!("segment directory {rel_dir:?} is not under {SEGMENTS_DIR}/"))?;
    let ok = (name.starts_with("ov-") || name.starts_with("base-"))
        && name != BASE_IN_PLACE_PIN
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_');
    if !ok {
        bail!("bad segment directory {rel_dir:?}");
    }
    Ok(name.to_owned())
}

/// The names of the segments `rec` uses: the base, then the overlay.
pub fn record_segments(rec: &SnapshotRecord) -> Result<Vec<String>> {
    let mut v = vec![segment_name(&rec.base.dir)?];
    if let Some(o) = &rec.overlay {
        v.push(segment_name(&o.dir)?);
    }
    Ok(v)
}

/// `<dir>/pins/<name>`: the path whose lock file is `name`'s pin.
pub fn pin_path(dir: &Path, name: &str) -> PathBuf {
    dir.join(PINS_DIR).join(name)
}

fn lease_err(e: LeaseError) -> anyhow::Error {
    anyhow::Error::new(e)
}

/// Take the writer lock (exclusive, for a whole update, compaction or
/// build). Refused at once when another writer holds it.
pub fn writer_lock(dir: &Path, purpose: &str) -> Result<Lease> {
    Lease::exclusive(&dir.join(WRITER_LOCK), purpose)
        .map_err(lease_err)
        .with_context(|| format!("another writer is working on {}", dir.display()))
}

/// Take the publish lock in `mode`, retrying [`PUBLISH_LOCK_PAUSE`] apart
/// while it is held in a conflicting mode, for at most `wait`; the error
/// keeps the [`LeaseError::Held`] cause.
pub fn publish_lock_within(
    dir: &Path,
    mode: LeaseMode,
    purpose: &str,
    wait: Duration,
) -> Result<Lease> {
    let deadline = std::time::Instant::now() + wait;
    loop {
        match Lease::acquire(dir, mode, purpose) {
            Ok(l) => return Ok(l),
            Err(LeaseError::Held { .. }) if std::time::Instant::now() < deadline => {
                std::thread::sleep(PUBLISH_LOCK_PAUSE);
            }
            Err(e) => {
                return Err(lease_err(e)).with_context(|| {
                    format!(
                        "publish lock on {} still held after {} s",
                        dir.display(),
                        wait.as_secs_f64()
                    )
                });
            }
        }
    }
}

/// Take the publish lock in `mode`, retrying [`PUBLISH_LOCK_TRIES`] times
/// [`PUBLISH_LOCK_PAUSE`] apart while it is held in a conflicting mode.
pub fn publish_lock(dir: &Path, mode: LeaseMode, purpose: &str) -> Result<Lease> {
    let mut tries = 0;
    loop {
        match Lease::acquire(dir, mode, purpose) {
            Ok(l) => return Ok(l),
            Err(LeaseError::Held { .. }) if tries + 1 < PUBLISH_LOCK_TRIES => {
                tries += 1;
                std::thread::sleep(PUBLISH_LOCK_PAUSE);
            }
            Err(e) => {
                return Err(lease_err(e)).with_context(|| {
                    format!(
                        "publish lock on {} still held after {PUBLISH_LOCK_TRIES} tries",
                        dir.display()
                    )
                });
            }
        }
    }
}

/// Who holds the publish lock for a writer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PublishMode {
    /// Take it exclusive around publish and GC only.
    Acquire,
    /// The caller holds the index directory's exclusive lease for the
    /// whole run (it must, or pinned readers can race GC).
    CallerHeld,
}

/// Proof that the publish lock is held exclusive, by this guard or by the
/// caller ([`PublishMode::CallerHeld`]). GC takes one.
#[derive(Debug)]
pub struct PublishGuard {
    _lease: Option<Lease>,
}

impl PublishGuard {
    /// Take the publish lock exclusive (with retries), or rely on the
    /// caller's.
    pub fn take(dir: &Path, mode: PublishMode, purpose: &str) -> Result<Self> {
        Ok(PublishGuard {
            _lease: match mode {
                PublishMode::Acquire => Some(publish_lock(dir, LeaseMode::Exclusive, purpose)?),
                PublishMode::CallerHeld => None,
            },
        })
    }

    /// [`PublishGuard::take`] for a writer whose work is finished: waits up
    /// to [`PUBLISH_WAIT`] for readers instead of about one second.
    pub fn take_to_publish(dir: &Path, mode: PublishMode, purpose: &str) -> Result<Self> {
        Ok(PublishGuard {
            _lease: match mode {
                PublishMode::Acquire => Some(publish_lock_within(
                    dir,
                    LeaseMode::Exclusive,
                    purpose,
                    PUBLISH_WAIT,
                )?),
                PublishMode::CallerHeld => None,
            },
        })
    }
}

/// A shared pin on segment `name` of the index in `dir`. Only call this
/// while holding the publish lock (shared or exclusive), so that GC cannot
/// interleave.
pub fn pin_segment(dir: &Path, name: &str) -> Result<Lease> {
    Lease::shared(&pin_path(dir, name), "lanternfish reader pin")
        .map_err(lease_err)
        .with_context(|| format!("pinning segment {name} (GC is removing it)"))
}

/// What [`resolve_current`] returns.
#[derive(Debug)]
pub struct Resolved {
    /// `CURRENT`.
    pub record: SnapshotRecord,
    /// One pin per segment the record names: the base, then the overlay.
    pub pins: Vec<std::sync::Arc<Lease>>,
    /// The generation's manifest copy (`None` for a record written before
    /// generations carried one), read and checked under the publish lock.
    pub manifest: Option<lanternfish_core::Manifest>,
}

/// Read `CURRENT`, pin every segment it names and load its manifest copy,
/// atomically with respect to GC: under the publish lock held shared (with
/// retries). `None` when the directory has no `CURRENT`. The pins are
/// released when the returned leases drop. `keep(record, name)` returns an
/// existing pin to reuse instead of taking a new one (a segment cache's
/// live pin).
pub fn resolve_current(
    dir: &Path,
    mut keep: impl FnMut(&SnapshotRecord, &str) -> Option<std::sync::Arc<Lease>>,
) -> Result<Option<Resolved>> {
    let _publish = publish_lock(
        dir,
        LeaseMode::Shared,
        "lanternfish reader: resolving CURRENT",
    )?;
    let Some(record) = read_record(dir)? else {
        return Ok(None);
    };
    let mut pins = Vec::new();
    for name in record_segments(&record)? {
        let pin = match keep(&record, &name) {
            Some(p) => p,
            None => std::sync::Arc::new(pin_segment(dir, &name)?),
        };
        pins.push(pin);
    }
    let manifest = crate::snapshot::read_manifest_copy(dir, &record)?;
    Ok(Some(Resolved {
        record,
        pins,
        manifest,
    }))
}

/// [`resolve_current`] without the manifest copy.
pub fn read_current_pinned(
    dir: &Path,
    keep: impl FnMut(&SnapshotRecord, &str) -> Option<std::sync::Arc<Lease>>,
) -> Result<Option<(SnapshotRecord, Vec<std::sync::Arc<Lease>>)>> {
    Ok(resolve_current(dir, keep)?.map(|r| (r.record, r.pins)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn segment_names() {
        assert_eq!(segment_name(".").unwrap(), BASE_IN_PLACE_PIN);
        assert_eq!(segment_name("segments/ov-00000003").unwrap(), "ov-00000003");
        assert_eq!(
            segment_name("segments/base-00000009").unwrap(),
            "base-00000009"
        );
        for bad in [
            "",
            "segments",
            "segments/",
            "segments/../x",
            "segments/ov-1/x",
            "segments/trash-ov-1",
            "segments/base-inplace",
            "other/ov-1",
            "/abs",
        ] {
            assert!(segment_name(bad).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn publish_lock_retries_then_fails_and_pins_conflict_with_gc() {
        let t = tempfile::tempdir().unwrap();
        let dir = t.path().join("idx");
        std::fs::create_dir_all(&dir).unwrap();
        let ex = publish_lock(&dir, LeaseMode::Exclusive, "writer").unwrap();
        let started = std::time::Instant::now();
        assert!(publish_lock(&dir, LeaseMode::Shared, "reader").is_err());
        assert!(started.elapsed() >= PUBLISH_LOCK_PAUSE * (PUBLISH_LOCK_TRIES - 1));
        drop(ex);
        let r1 = publish_lock(&dir, LeaseMode::Shared, "reader").unwrap();
        let _r2 = publish_lock(&dir, LeaseMode::Shared, "reader").unwrap();
        drop(r1);
        let pin = pin_segment(&dir, "ov-00000001").unwrap();
        assert!(Lease::exclusive(&pin_path(&dir, "ov-00000001"), "gc").is_err());
        drop(pin);
        assert!(Lease::exclusive(&pin_path(&dir, "ov-00000001"), "gc").is_ok());
        let w = writer_lock(&dir, "w1").unwrap();
        assert!(writer_lock(&dir, "w2").is_err());
        drop(w);
        assert!(writer_lock(&dir, "w2").is_ok());
    }

    /// Review L1: a writer with finished work outwaits a reader that holds
    /// the publish lock longer than `publish_lock`'s ~1 s of tries, and
    /// still gives up (with the `Held` cause) when the wait runs out.
    #[test]
    fn a_finished_writer_waits_for_a_momentary_reader() {
        let t = tempfile::tempdir().unwrap();
        let dir = t.path().join("idx");
        std::fs::create_dir_all(&dir).unwrap();
        let reader = publish_lock(&dir, LeaseMode::Shared, "reader").unwrap();
        // The reader lets go only once the quick tries have run out, however
        // long they took, and then after as long again as they pause: a wait
        // no longer than theirs fails.
        let (quick_failed, failed) = std::sync::mpsc::channel::<()>();
        let h = std::thread::spawn(move || {
            let _ = failed.recv();
            std::thread::sleep(PUBLISH_LOCK_PAUSE * (PUBLISH_LOCK_TRIES + 10));
            drop(reader);
        });
        assert!(publish_lock(&dir, LeaseMode::Exclusive, "quick").is_err());
        quick_failed.send(()).unwrap();
        let started = std::time::Instant::now();
        let g = PublishGuard::take_to_publish(&dir, PublishMode::Acquire, "writer").unwrap();
        assert!(started.elapsed() < PUBLISH_WAIT);
        drop(g);
        h.join().unwrap();
        let _r = publish_lock(&dir, LeaseMode::Shared, "reader").unwrap();
        let e = publish_lock_within(
            &dir,
            LeaseMode::Exclusive,
            "writer",
            Duration::from_millis(200),
        )
        .unwrap_err();
        assert!(e.chain().any(|c| matches!(
            c.downcast_ref::<LeaseError>(),
            Some(LeaseError::Held { .. })
        )));
    }
}
