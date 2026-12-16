//! Reader pins and the GC that honours them (design
//! `serving-incremental.md` §2): a segment that a reader pinned through
//! [`read_current_pinned`] survives updates and compactions, stays
//! readable with its exact content, and is collected by the next writer
//! once released; a writer's own snapshot never blocks its GC; no pin lock
//! files accumulate; and a reader resolving `CURRENT` in a loop while
//! updates publish never sees a half-collected generation.

mod common;

use std::collections::BTreeSet;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use common::{ref_at, repo_entry, synth_repo};
use lanternfish_core::{Engine, Lease, Manifest};
use lanternfish_index::locks::{PINS_DIR, read_current_pinned};
use lanternfish_index::snapshot::{
    BASE_IN_PLACE, CURRENT_FILE, OVERLAY_FILE, SEGMENTS_DIR, SnapshotRecord,
};
use lanternfish_index::{Index, SpikeEngine};

struct Fx {
    _tmp: tempfile::TempDir,
    a: Manifest,
    b: Manifest,
    c: Manifest,
    dir: std::path::PathBuf,
}

fn fixture() -> Fx {
    let tmp = tempfile::tempdir().unwrap();
    let synth = synth_repo(&tmp.path().join("synth.git"), 5, 200, 6, 40, 2);
    let c = |i: usize| &synth.commits[i];
    let m = |refs: Vec<(&str, usize)>, two: Option<usize>| {
        let mut repos = vec![repo_entry(
            "synth/one",
            &synth.dir,
            refs.into_iter().map(|(n, i)| ref_at(n, c(i))).collect(),
        )];
        if let Some(i) = two {
            repos.push(repo_entry(
                "synth/two",
                &synth.dir,
                vec![ref_at("refs/heads/main", c(i))],
            ));
        }
        let mut m = Manifest {
            format_version: 1,
            tier: "pins".into(),
            repos,
        };
        m.sort();
        m.validate().unwrap();
        m
    };
    let main = &synth.main;
    let last = *main.last().unwrap();
    let a = m(
        vec![("refs/heads/main", main[0]), ("refs/heads/side", last + 1)],
        None,
    );
    let b = m(
        vec![("refs/heads/main", main[3]), ("refs/heads/new", last + 2)],
        Some(main[1]),
    );
    let cm = m(vec![("refs/heads/main", last)], Some(main[2]));
    let dir = tmp.path().join("index");
    std::fs::create_dir_all(&dir).unwrap();
    Fx {
        _tmp: tmp,
        a,
        b,
        c: cm,
        dir,
    }
}

/// Every file of a pinned generation, opened from its record (not from
/// `CURRENT`), with a fingerprint of its content.
struct Opened {
    base: Index,
    overlay: Option<Index>,
    overlay_json: Option<Vec<u8>>,
}

fn open_record(dir: &Path, rec: &SnapshotRecord) -> Opened {
    let base = Index::open(
        &dir.join(&rec.base.dir),
        Some(&rec.base.manifest_fingerprint),
    )
    .unwrap();
    let (overlay, overlay_json) = match &rec.overlay {
        None => (None, None),
        Some(o) => {
            let seg = dir.join(&o.dir);
            let json = std::fs::read(seg.join(OVERLAY_FILE)).unwrap();
            assert_eq!(
                blake3::hash(&json).to_hex().as_str(),
                o.data_blake3,
                "overlay.json changed under a pin"
            );
            let ix =
                (o.docs > 0).then(|| Index::open(&seg, Some(&rec.manifest_fingerprint)).unwrap());
            (ix, Some(json))
        }
    };
    Opened {
        base,
        overlay,
        overlay_json,
    }
}

fn digest(o: &Opened) -> blake3::Hash {
    let mut h = blake3::Hasher::new();
    for ix in std::iter::once(&o.base).chain(o.overlay.as_ref()) {
        ix.verify_content().unwrap();
        for d in 0..ix.n_docs() {
            h.update(&ix.meta().blobs[d as usize].clone().into_bytes());
            h.update(ix.content(d).unwrap());
        }
    }
    if let Some(j) = &o.overlay_json {
        h.update(j);
    }
    h.finalize()
}

/// Segment directories and in-place base files present on disk.
fn on_disk(dir: &Path) -> BTreeSet<String> {
    let mut out = BTreeSet::new();
    if let Ok(rd) = std::fs::read_dir(dir.join(SEGMENTS_DIR)) {
        for e in rd {
            out.insert(format!(
                "{SEGMENTS_DIR}/{}",
                e.unwrap().file_name().to_string_lossy()
            ));
        }
    }
    if dir.join(lanternfish_index::format::INDEX_FILE).exists() {
        out.insert(BASE_IN_PLACE.to_owned());
    }
    out
}

fn named(rec: &SnapshotRecord) -> BTreeSet<String> {
    std::iter::once(rec.base.dir.clone())
        .chain(rec.overlay.as_ref().map(|o| o.dir.clone()))
        .collect()
}

fn pin_files(dir: &Path) -> Vec<String> {
    std::fs::read_dir(dir.join(PINS_DIR))
        .map(|rd| {
            rd.map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
                .collect()
        })
        .unwrap_or_default()
}

fn current(dir: &Path) -> SnapshotRecord {
    lanternfish_index::snapshot::read_record(dir)
        .unwrap()
        .unwrap()
}

#[test]
fn gc_never_frees_a_pinned_segment() {
    let fx = fixture();
    let dir = &fx.dir;
    let mut e = SpikeEngine::legacy_d2();
    e.index(&fx.a, dir).unwrap();
    e.update(&fx.b, dir).unwrap();
    // A reader pins generation 1: the in-place base and ov-1.
    let (rec, pins) = read_current_pinned(dir, |_, _| None).unwrap().unwrap();
    assert!(rec.overlay.is_some() && rec.base.dir == BASE_IN_PLACE);
    let opened = open_record(dir, &rec);
    let want = digest(&opened);
    drop(opened);
    let pinned = named(&rec);

    // Two updates and a compaction: the pinned overlay and the in-place
    // base become garbage, and GC must skip them.
    let s = e.update(&fx.c, dir).unwrap();
    assert_eq!(s.extra["segments_pinned"], 1, "{:?}", s.extra);
    let s = e.update(&fx.a, dir).unwrap();
    assert_eq!(s.extra["segments_pinned"], 1, "{:?}", s.extra);
    let s = e.compact(&fx.a, dir).unwrap();
    assert_eq!(s.extra["segments_pinned"], 2, "{:?}", s.extra);
    let now = current(dir);
    assert_ne!(now.base.dir, BASE_IN_PLACE, "compaction moved the base");
    let disk = on_disk(dir);
    for p in &pinned {
        assert!(disk.contains(p), "pinned {p} was removed: {disk:?}");
    }
    // Only the pinned garbage is left besides the current generation.
    let expected: BTreeSet<String> = named(&now).union(&pinned).cloned().collect();
    assert_eq!(disk, expected);
    // The pinned generation still reads byte for byte as before.
    assert_eq!(digest(&open_record(dir, &rec)), want);

    // Released: the next writer collects it, and no pin file is left.
    drop(pins);
    let s = e.update(&fx.b, dir).unwrap();
    assert_eq!(s.extra["segments_pinned"], 0);
    assert_eq!(on_disk(dir), named(&current(dir)));
    assert!(pin_files(dir).is_empty(), "{:?}", pin_files(dir));
    assert!(!dir.join(format!("{CURRENT_FILE}.tmp")).exists());
}

#[test]
fn a_writer_never_blocks_its_own_gc_and_lock_files_do_not_accumulate() {
    let fx = fixture();
    let dir = &fx.dir;
    let mut e = SpikeEngine::legacy_d2();
    e.index(&fx.a, dir).unwrap();
    for (i, m) in [&fx.b, &fx.c, &fx.a, &fx.b].into_iter().enumerate() {
        // The engine keeps the previous generation open while it updates.
        let s = e.update(m, dir).unwrap();
        assert_eq!(s.extra["segments_pinned"], 0, "step {i}");
        assert_eq!(on_disk(dir), named(&current(dir)), "step {i}");
        // Pin and release each generation; its pin file goes with it.
        drop(read_current_pinned(dir, |_, _| None).unwrap().unwrap());
    }
    e.compact(&fx.b, dir).unwrap();
    assert_eq!(on_disk(dir), named(&current(dir)));
    e.update(&fx.c, dir).unwrap();
    assert!(pin_files(dir).is_empty(), "{:?}", pin_files(dir));
}

/// A second writer is refused at once by the writer lock; a writer whose
/// publish lock is held by a lifetime reader (an old server) fails at
/// publish and changes nothing.
#[test]
fn writers_are_serialized_and_a_held_publish_lock_blocks_publishing() {
    let fx = fixture();
    let dir = &fx.dir;
    SpikeEngine::legacy_d2().index(&fx.a, dir).unwrap();
    let w = lanternfish_index::locks::writer_lock(dir, "test writer").unwrap();
    let err = format!(
        "{:#}",
        SpikeEngine::legacy_d2().update(&fx.b, dir).unwrap_err()
    );
    assert!(err.contains("another writer"), "{err}");
    drop(w);
    let before = current(dir);
    let reader = Lease::shared(dir, "lifetime reader").unwrap();
    let err = format!(
        "{:#}",
        SpikeEngine::legacy_d2().update(&fx.b, dir).unwrap_err()
    );
    assert!(err.contains("publish lock"), "{err}");
    assert_eq!(current(dir), before);
    drop(reader);
    SpikeEngine::legacy_d2().update(&fx.b, dir).unwrap();
    assert_eq!(current(dir).generation, before.generation + 1);
}

/// A reader resolving `CURRENT` in a loop while updates and compactions
/// publish never opens a half-collected generation and never runs out of
/// publish-lock retries.
#[test]
fn reader_resolve_loop_races_updates() {
    let fx = fixture();
    let dir = fx.dir.clone();
    SpikeEngine::legacy_d2().index(&fx.a, &dir).unwrap();
    let stop = Arc::new(AtomicBool::new(false));
    let reader = {
        let (dir, stop) = (dir.clone(), stop.clone());
        std::thread::spawn(move || {
            let mut opened = 0u32;
            let mut gens = BTreeSet::new();
            while !stop.load(Ordering::Relaxed) || opened == 0 {
                let (rec, pins) = read_current_pinned(&dir, |_, _| None).unwrap().unwrap();
                let o = open_record(&dir, &rec);
                digest(&o);
                gens.insert(rec.generation);
                drop(o);
                drop(pins);
                opened += 1;
            }
            (opened, gens.len())
        })
    };
    let mut e = SpikeEngine::legacy_d2();
    let ms = [&fx.b, &fx.c, &fx.a];
    for i in 0..30 {
        let m = ms[i % 3];
        e.update(m, &dir).unwrap();
        if i % 7 == 6 {
            e.compact(m, &dir).unwrap();
        }
    }
    stop.store(true, Ordering::Relaxed);
    let (opened, gens) = reader.join().unwrap();
    eprintln!("reader opened {opened} times, {gens} distinct generations");
    assert!(gens > 1, "the reader saw only {gens} generation(s)");
    // Nothing pinned now: one more update leaves only the current one.
    e.update(&fx.b, &dir).unwrap();
    assert_eq!(on_disk(&dir), named(&current(&dir)));
    // At most the current generation's pin files remain (a reader may pin
    // it again at any time); every older one was collected.
    let cur: BTreeSet<String> = lanternfish_index::locks::record_segments(&current(&dir))
        .unwrap()
        .into_iter()
        .map(|n| format!("{n}.lock"))
        .collect();
    let left: BTreeSet<String> = pin_files(&dir).into_iter().collect();
    assert!(left.is_subset(&cur), "{left:?} vs {cur:?}");
}

/// Every occurrence of a generation with its content, for comparison.
fn gen_fingerprint(g: &lanternfish_index::generation::Generation) -> blake3::Hash {
    let mut ex = g.expander().unwrap();
    let mut buf = Vec::new();
    let mut h = blake3::Hasher::new();
    for d in 0..g.n_docs() {
        buf.clear();
        ex.occurrences(d, &mut buf).unwrap();
        for &(s, p) in &buf {
            let r = &g.live_refs()[s as usize];
            for part in [&r.repo, &r.name, g.path(p).unwrap(), g.blob_key(d).unwrap()] {
                h.update(part.as_bytes());
                h.update(&[0]);
            }
            h.update(g.content(d).unwrap());
        }
    }
    h.finalize()
}

/// A generation opened through `Generation::open_current` holds its pins
/// for as long as it lives: it answers identically after updates and a
/// compaction, and its segments are collected once it is dropped. A
/// refresh through the same cache reuses the live base segment.
#[test]
fn a_pinned_generation_keeps_answering_and_the_cache_reuses_segments() {
    use lanternfish_index::generation::{Generation, SegmentCache};
    let fx = fixture();
    let dir = &fx.dir;
    let mut e = SpikeEngine::legacy_d2();
    e.index(&fx.a, dir).unwrap();
    e.update(&fx.b, dir).unwrap();
    let cache = SegmentCache::new();
    let g1 = Generation::open_current(dir, &cache).unwrap();
    assert!(g1.base_segment().is_pinned() && g1.overlay_segment().unwrap().is_pinned());
    let want = gen_fingerprint(&g1);
    e.update(&fx.c, dir).unwrap();
    let g2 = Generation::open_current(dir, &cache).unwrap();
    assert!(
        Arc::ptr_eq(g1.base_segment(), g2.base_segment()),
        "the base was re-opened"
    );
    assert!(!Arc::ptr_eq(
        g1.overlay_segment().unwrap(),
        g2.overlay_segment().unwrap()
    ));
    e.compact(&fx.c, dir).unwrap();
    let rec1 = g1.record().unwrap().clone();
    for p in named(&rec1) {
        assert!(on_disk(dir).contains(&p), "{p} removed under a pin");
    }
    assert_eq!(gen_fingerprint(&g1), want);
    g1.verify_content().unwrap();
    drop(g1);
    drop(g2);
    assert!(cache.is_empty());
    e.update(&fx.a, dir).unwrap();
    assert_eq!(on_disk(dir), named(&current(dir)));
    assert!(pin_files(dir).is_empty(), "{:?}", pin_files(dir));
    // Without CURRENT, open_current refuses (it never guesses).
    let legacy = fx.dir.with_file_name("legacy");
    std::fs::create_dir_all(&legacy).unwrap();
    let mut b =
        lanternfish_index::IndexBuilder::new(&legacy, lanternfish_core::SkipRules::LEGACY_D2)
            .unwrap();
    b.add_repo("r");
    b.finish("fp", "t").unwrap();
    assert!(Generation::open_current(&legacy, &cache).is_err());
    assert!(Generation::open(&legacy, None).is_ok());
}

/// `index` over an existing generation builds a new base segment and
/// publishes it (lane index-robust R2): it never rewrites the in-place base,
/// so a reader pinning it (directly, or as garbage a compaction left
/// pinned) keeps byte-identical files, and once the pin is released the
/// next run collects them.
#[test]
fn index_next_to_a_pinned_in_place_base_leaves_it_intact() {
    for compacted in [false, true] {
        let fx = fixture();
        let dir = &fx.dir;
        SpikeEngine::legacy_d2().index(&fx.a, dir).unwrap();
        let mut e = SpikeEngine::legacy_d2();
        e.update(&fx.b, dir).unwrap();
        let (rec, pins) = read_current_pinned(dir, |_, _| None).unwrap().unwrap();
        assert_eq!(rec.base.dir, BASE_IN_PLACE);
        let before_digest = digest(&open_record(dir, &rec));
        if compacted {
            e.compact(&fx.b, dir).unwrap();
            assert_ne!(current(dir).base.dir, BASE_IN_PLACE);
        }
        let before = current(dir);
        SpikeEngine::legacy_d2().index(&fx.c, dir).unwrap();
        let now = current(dir);
        assert_eq!(now.generation, before.generation + 1);
        assert_ne!(now.base.dir, BASE_IN_PLACE, "compacted={compacted}");
        assert_eq!(digest(&open_record(dir, &rec)), before_digest);
        drop(pins);
        SpikeEngine::legacy_d2().index(&fx.a, dir).unwrap();
        let now = current(dir);
        assert_ne!(now.base.dir, BASE_IN_PLACE);
        assert_eq!(on_disk(dir), named(&now), "compacted={compacted}");
        assert!(pin_files(dir).is_empty(), "{:?}", pin_files(dir));
    }
}
