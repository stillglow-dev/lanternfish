//! D1 owner decision (lane index-robust): a doc's sum is checked the
//! first time it is read through a mapping, not again; a background
//! scrub re-checks every doc of every open segment. Here: a second read
//! does not hash; a doc flipped on disk after its first read is served
//! through the same mapping until the scrub (the accepted window), then
//! every read and query fails; a new mapping checks again; a disabled
//! scrub leaves first-read checking; the scrub thread finds a flip on its
//! own and does not keep a retired segment alive.

mod common;

use std::io::{Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Weak};
use std::time::{Duration, Instant};

use common::{query, ref_at, repo_entry, tree_commit};
use lanternfish_core::{Engine, Manifest, Query, SearchOpts};
use lanternfish_index::format::CONTENT_FILE;
use lanternfish_index::generation::{Generation, Segment, SegmentCache};
use lanternfish_index::reader::ContentCorrupt;
use lanternfish_index::scrub::{ScrubConfig, ScrubSource, Scrubber, scrub_once};
use lanternfish_index::{Snapshot, SpikeEngine};

const A_RS: &[u8] = b"pub fn alpha() -> u32 { 1 }\n// needle in alpha\n";
const B_RS: &[u8] = b"pub fn beta() -> u32 { 2 }\n// needle in beta\nfn more() {}\n";

struct Fx {
    _tmp: tempfile::TempDir,
    dir: PathBuf,
}

/// One ref, two docs with `needle`, indexed (format 7, `CURRENT`).
fn fixture() -> Fx {
    let tmp = tempfile::tempdir().unwrap();
    let mirror = tmp.path().join("m.git");
    let one = tree_commit(
        &mirror,
        "refs/heads/main",
        &[("a.rs", A_RS), ("b.rs", B_RS)],
    );
    let mut m = Manifest {
        format_version: 1,
        tier: "once".into(),
        repos: vec![repo_entry(
            "x/one",
            &mirror,
            vec![ref_at("refs/heads/main", &one)],
        )],
    };
    m.sort();
    let dir = tmp.path().join("idx");
    std::fs::create_dir_all(&dir).unwrap();
    SpikeEngine::legacy_d2().index(&m, &dir).unwrap();
    Fx { _tmp: tmp, dir }
}

fn needle() -> Query {
    query("N", "needle", false, true, None)
}

/// The base segment's directory.
fn base_dir(dir: &Path) -> PathBuf {
    let rec = lanternfish_index::snapshot::read_record(dir)
        .unwrap()
        .unwrap();
    dir.join(&rec.base.dir)
}

/// Flip one byte of `content` in the base's `content.bin` **in place**
/// (no truncation: a live mapping sees the change, as it would see a
/// byte go bad on disk).
fn flip_in_place(dir: &Path, content: &[u8]) {
    let path = base_dir(dir).join(CONTENT_FILE);
    let bytes = std::fs::read(&path).unwrap();
    let at = bytes
        .windows(content.len())
        .position(|w| w == content)
        .expect("doc in content.bin")
        + content.len() / 2;
    let mut f = std::fs::OpenOptions::new().write(true).open(&path).unwrap();
    f.seek(SeekFrom::Start(at as u64)).unwrap();
    f.write_all(&[bytes[at] ^ 0x20]).unwrap();
    f.sync_all().unwrap();
}

/// The segments of one snapshot, for [`scrub_once`].
struct Segs(Vec<Weak<Segment>>);

impl ScrubSource for Segs {
    fn segments(&self) -> Vec<Weak<Segment>> {
        self.0.clone()
    }
}

fn segs(s: &Snapshot) -> Segs {
    let g = s.as_generation();
    let mut v = vec![Arc::downgrade(g.base_segment())];
    v.extend(g.overlay_segment().map(Arc::downgrade));
    Segs(v)
}

fn corrupt(e: &anyhow::Error) -> Option<ContentCorrupt> {
    e.chain()
        .find_map(|c| c.downcast_ref::<ContentCorrupt>())
        .cloned()
}

#[test]
fn a_second_read_through_the_same_mapping_does_not_hash() {
    let fx = fixture();
    let s = Snapshot::open(&fx.dir, None).unwrap();
    let first = s.search(&needle(), &SearchOpts::exhaustive()).unwrap();
    let after_first = s.base().hashed_bytes();
    assert!(after_first > 0);
    assert_eq!(after_first, first.stats.bytes_scanned.unwrap());
    let second = s.search(&needle(), &SearchOpts::exhaustive()).unwrap();
    assert_eq!(
        s.base().hashed_bytes(),
        after_first,
        "the second query hashed"
    );
    assert_eq!(first.hits, second.hits);
    for d in 0..s.base().n_docs() {
        s.base().content(d).unwrap();
    }
    let all = s.base().hashed_bytes();
    for d in 0..s.base().n_docs() {
        s.base().content(d).unwrap();
    }
    assert_eq!(s.base().hashed_bytes(), all, "a second content() hashed");
}

/// The accepted window, then the scrub: a doc flipped on disk after it
/// was verified is served through the same mapping (the query still
/// answers, from the changed bytes) until the scrub re-hashes it; from
/// then on every read of it and every query that reads it fails with
/// `ContentCorrupt`, never a complete answer. A new mapping checks again
/// at its first read.
#[test]
fn a_doc_flipped_after_verification_is_served_until_the_scrub_then_fails() {
    let fx = fixture();
    let s = Snapshot::open(&fx.dir, None).unwrap();
    let before = s.search(&needle(), &SearchOpts::exhaustive()).unwrap();
    assert!(before.complete);
    flip_in_place(&fx.dir, A_RS);

    // The window: served unchecked through this mapping.
    let during = s.search(&needle(), &SearchOpts::exhaustive());
    assert!(during.is_ok(), "the accepted window: {during:?}");

    // A new mapping checks at its first read.
    let fresh = Snapshot::open(&fx.dir, None).unwrap();
    let e = fresh
        .search(&needle(), &SearchOpts::exhaustive())
        .unwrap_err();
    assert!(corrupt(&e).is_some(), "{e:#}");

    // The scrub finds it, marks it bad in this mapping.
    let pass = scrub_once(&segs(&s));
    assert_eq!(pass.corrupt.len(), 1, "{pass:?}");
    assert!(s.base().scrubbed_bytes() > 0);
    let bad = pass.corrupt[0].doc;
    let e = s.base().content(bad).unwrap_err();
    assert!(corrupt(&e).is_some(), "{e:#}");
    let e = s.search(&needle(), &SearchOpts::exhaustive()).unwrap_err();
    assert!(corrupt(&e).is_some(), "{e:#}");
    // And stays bad (the mark is sticky, the bytes still differ).
    assert!(s.base().content(bad).is_err());
    // The other doc still reads.
    let other = (0..s.base().n_docs()).find(|&d| d != bad).unwrap();
    s.base().content(other).unwrap();
}

/// With the scrub disabled nothing changes from first-read checking.
#[test]
fn a_disabled_scrub_does_not_run() {
    for cfg in [
        ScrubConfig {
            interval: Duration::ZERO,
            ..ScrubConfig::default()
        },
        ScrubConfig {
            max_bytes_per_sec: 0,
            ..ScrubConfig::default()
        },
    ] {
        assert!(!cfg.enabled());
        let src: Arc<dyn ScrubSource> = Arc::new(SegmentCache::new());
        assert!(Scrubber::spawn(cfg, src).is_none());
    }
    let d = ScrubConfig::default();
    assert!(d.enabled());
    assert_eq!(d.interval, Duration::from_secs(24 * 3600));
}

fn until(what: &str, mut f: impl FnMut() -> bool) {
    let t = Instant::now();
    while !f() {
        assert!(t.elapsed() < Duration::from_secs(30), "timed out: {what}");
        std::thread::sleep(Duration::from_millis(10));
    }
}

/// The thread: it scrubs the cache's segments on its own schedule, marks
/// a flipped doc bad (a query then fails), counts it, and a generation
/// dropped by its users is not kept alive by it.
#[test]
fn the_scrub_thread_finds_a_flip_and_lets_a_retired_segment_go() {
    let fx = fixture();
    let cache = Arc::new(SegmentCache::new());
    let g = Generation::open_current(&fx.dir, &cache).unwrap();
    let ix = g.base_index();
    for d in 0..ix.n_docs() {
        ix.content(d).unwrap();
    }
    let src: Arc<dyn ScrubSource> = cache.clone();
    let scrub = Scrubber::spawn(
        ScrubConfig {
            interval: Duration::from_millis(20),
            max_bytes_per_sec: 1 << 30,
        },
        src,
    )
    .unwrap();
    until("a full pass", || scrub.stats().passes >= 1);
    assert_eq!(scrub.stats().corrupt_docs, 0);
    flip_in_place(&fx.dir, B_RS);
    until("the flip is found", || scrub.stats().corrupt_docs >= 1);
    assert!(scrub.stats().last_full_pass.is_some());
    let bad = (0..ix.n_docs()).filter(|&d| ix.content(d).is_err()).count();
    assert_eq!(bad, 1);
    drop(g);
    until("the retired segment is dropped", || cache.is_empty());
    drop(scrub);
}

/// D40 `content_verify = "off"`: reads never hash (no counter moves, no
/// bitsets), a flipped byte is served (the documented trade: a wrong
/// answer can be marked complete), and the scrub does not start. The same
/// files reopened with `first-read` check again: no rebuild.
#[test]
fn off_never_hashes_and_first_read_needs_no_rebuild() {
    use lanternfish_index::reader::ContentVerify;
    let fx = fixture();
    flip_in_place(&fx.dir, A_RS);
    let off = Arc::new(SegmentCache::with_verify(ContentVerify::Off));
    let g = Generation::open_current(&fx.dir, &off).unwrap();
    let ix = g.base_index();
    assert!(ix.has_doc_sums() && !ix.checks_content());
    for d in 0..ix.n_docs() {
        ix.content(d).unwrap();
    }
    assert_eq!(ix.hashed_bytes(), 0);
    assert_eq!(off.verify_totals(), Default::default());
    assert!(scrub_once(&*off).corrupt.is_empty());
    assert_eq!(ix.scrubbed_bytes(), 0);
    let src: Arc<dyn ScrubSource> = off.clone();
    assert!(Scrubber::spawn(ScrubConfig::default(), src).is_none());
    // The flipped doc is served from its changed bytes.
    let flipped = (0..ix.n_docs())
        .map(|d| ix.content(d).unwrap().to_vec())
        .find(|c| c.len() == A_RS.len())
        .unwrap();
    assert_ne!(flipped, A_RS);
    drop(g);

    // Switched back: the same files, checked, no rebuild.
    let on = Arc::new(SegmentCache::with_verify(ContentVerify::FirstRead));
    let g = Generation::open_current(&fx.dir, &on).unwrap();
    let ix = g.base_index();
    assert!(ix.checks_content());
    let failed = (0..ix.n_docs()).filter(|&d| ix.content(d).is_err()).count();
    assert_eq!(failed, 1);
    let t = on.verify_totals();
    assert_eq!((t.docs_verified, t.read_failures), (1, 1), "{t:?}");
    assert_eq!(t.bytes_verified, B_RS.len() as u64);
}

/// The counters an operator reads: verified docs and bytes, read and scrub
/// failures counted separately, each doc once per mapping.
#[test]
fn the_counters_say_what_was_verified_and_found() {
    use lanternfish_index::reader::ContentVerify;
    let fx = fixture();
    let cache = Arc::new(SegmentCache::with_verify(ContentVerify::FirstRead));
    let g = Generation::open_current(&fx.dir, &cache).unwrap();
    let ix = g.base_index();
    for _ in 0..3 {
        for d in 0..ix.n_docs() {
            ix.content(d).unwrap();
        }
    }
    let t = cache.verify_totals();
    assert_eq!(t.docs_verified, 2);
    assert_eq!(t.bytes_verified, (A_RS.len() + B_RS.len()) as u64);
    assert_eq!(t.failures(), 0);
    flip_in_place(&fx.dir, B_RS);
    let pass = scrub_once(&*cache);
    assert_eq!(pass.corrupt.len(), 1);
    let t = cache.verify_totals();
    assert_eq!((t.scrub_docs, t.scrub_failures, t.read_failures), (2, 1, 0));
    assert_eq!(t.scrub_bytes, (A_RS.len() + B_RS.len()) as u64);
    // Reads of the bad doc fail without counting again; a second pass
    // finds it again but it is not new.
    for _ in 0..3 {
        let bad = (0..ix.n_docs()).filter(|&d| ix.content(d).is_err()).count();
        assert_eq!(bad, 1);
    }
    scrub_once(&*cache);
    let t = cache.verify_totals();
    assert_eq!((t.scrub_failures, t.read_failures), (1, 0));
}

/// Review LOW 1: the scrub sets a doc's bad bit, then clears its verified
/// bit; a read between the two must fail. Deterministic: the state is set
/// directly (bad set, verified still set).
#[test]
fn a_doc_marked_bad_but_still_verified_fails() {
    let fx = fixture();
    let s = Snapshot::open(&fx.dir, None).unwrap();
    let ix = s.base();
    for d in 0..ix.n_docs() {
        ix.content(d).unwrap();
    }
    ix.test_mark_bad_only(0);
    let e = ix.content(0).unwrap_err();
    assert!(corrupt(&e).is_some(), "{e:#}");
    ix.content(1).unwrap();
}

/// Review LOW 1, stress (loom-free): readers hammer a verified doc while
/// the scrub finds it corrupt; once `scrub_doc` has returned, no read that
/// starts afterwards is served.
#[test]
fn no_read_after_the_scrub_marks_a_doc_is_served() {
    use std::sync::atomic::{AtomicBool, Ordering};
    for _ in 0..20 {
        let fx = fixture();
        let s = Arc::new(Snapshot::open(&fx.dir, None).unwrap());
        for d in 0..s.base().n_docs() {
            s.base().content(d).unwrap();
        }
        let a = (0..s.base().n_docs())
            .find(|&d| s.base().content_len(d).unwrap() == A_RS.len() as u64)
            .unwrap();
        flip_in_place(&fx.dir, A_RS);
        let done = Arc::new(AtomicBool::new(false));
        let stop = Arc::new(AtomicBool::new(false));
        let readers: Vec<_> = (0..4)
            .map(|_| {
                let (s, done, stop) = (s.clone(), done.clone(), stop.clone());
                std::thread::spawn(move || {
                    let mut late_ok = 0u32;
                    while !stop.load(Ordering::Acquire) {
                        let after = done.load(Ordering::Acquire);
                        if s.base().content(a).is_ok() && after {
                            late_ok += 1;
                        }
                    }
                    late_ok
                })
            })
            .collect();
        std::thread::sleep(Duration::from_millis(2));
        assert!(s.base().scrub_doc(a).unwrap().is_err());
        done.store(true, Ordering::Release);
        std::thread::sleep(Duration::from_millis(5));
        stop.store(true, Ordering::Release);
        let late: u32 = readers.into_iter().map(|r| r.join().unwrap()).sum();
        assert_eq!(late, 0, "reads served after the scrub marked the doc");
    }
}
