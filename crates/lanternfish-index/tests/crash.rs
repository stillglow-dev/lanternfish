//! Crash test for incremental updates: `lanternfish update` is killed with
//! SIGKILL at seeded random points, at least 50 times, and after every kill
//! the index must open as exactly the old or the new generation and pass
//! verification (every segment's CRCs, the occurrence multiset, and the
//! answers of a query sample equal a fresh build of that generation's
//! manifest).
//!
//! The update alternates between two manifests A and B (whichever the index
//! holds is the old state), so killed and finished runs both feed the next
//! one, and the orphans a kill leaves are cleaned by a later update. The
//! test-only [`TEST_PAUSE_ENV`] widens each durable step of the update so
//! that the kills land in all of them; kills are spread over the measured
//! duration of an unkilled run. If load slows the runs after that
//! measurement so that one side (before or after the publish) gets no
//! kill, the update test re-times unkilled runs and aims further kills at
//! that side, up to a bounded budget.
//!
//! This covers process crashes. It does not simulate power loss: on macOS,
//! `fsync` is not `F_FULLFSYNC`.

mod common;

use std::collections::BTreeMap;
use std::os::unix::process::ExitStatusExt;
use std::path::Path;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use common::{exhaustive, query, ref_at, repo_entry, synth_repo, wait_for_writer_lock};
use lanternfish_core::{Engine, HitKey, Manifest, Query};
use lanternfish_index::snapshot::{CURRENT_FILE, SEGMENTS_DIR, read_record};
use lanternfish_index::update::{TEST_COUNT_FAULTS_ENV, TEST_CRASH_AT_ENV, TEST_PAUSE_ENV};
use lanternfish_index::{SpikeEngine, manifest_fingerprint};
use rand::{Rng, SeedableRng};
use rand_chacha::ChaCha8Rng;

type Answers = Vec<Vec<(HitKey, Option<String>)>>;

struct Expected {
    occurrences: Vec<(String, String, String, String)>,
    answers: Answers,
}

fn expected(m: &Manifest, dir: &Path, qs: &[Query]) -> Expected {
    std::fs::create_dir_all(dir).unwrap();
    let mut e = SpikeEngine::legacy_d2();
    e.index(m, dir).unwrap();
    Expected {
        occurrences: e.snapshot().unwrap().occurrences().unwrap(),
        answers: qs.iter().map(|q| exhaustive(&e, q)).collect(),
    }
}

/// Orphans: `CURRENT.tmp` and segment directories `CURRENT` does not name.
fn orphans(dir: &Path) -> usize {
    orphans_except(dir, &[])
}

/// As [`orphans`], not counting the segment directories in `pinned`.
fn orphans_except(dir: &Path, pinned: &[String]) -> usize {
    let rec = read_record(dir).unwrap().unwrap();
    let mut n = usize::from(dir.join(format!("{CURRENT_FILE}.tmp")).exists());
    if let Ok(rd) = std::fs::read_dir(dir.join(SEGMENTS_DIR)) {
        for e in rd {
            let name = format!(
                "{SEGMENTS_DIR}/{}",
                e.unwrap().file_name().to_string_lossy()
            );
            if name != rec.base.dir
                && rec.overlay.as_ref().is_none_or(|o| o.dir != name)
                && !pinned.contains(&name)
            {
                n += 1;
            }
        }
    }
    n
}

fn update_cmd(manifest: &Path, dir: &Path, pause_ms: u64) -> Command {
    writer_cmd("update", manifest, dir, pause_ms)
}

fn writer_cmd(verb: &str, manifest: &Path, dir: &Path, pause_ms: u64) -> Command {
    let mut c = Command::new(env!("CARGO_BIN_EXE_lanternfish"));
    c.args([verb, "--manifest"])
        .arg(manifest)
        .arg("--index-dir")
        .arg(dir)
        .env(TEST_PAUSE_ENV, pause_ms.to_string())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    c
}

#[test]
fn kill_9_during_update_leaves_old_or_new() {
    let kills_wanted: usize = std::env::var("LANTERNFISH_CRASH_KILLS")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(60);
    let tmp = tempfile::tempdir().unwrap();
    let synth = synth_repo(&tmp.path().join("synth.git"), 11, 600, 3, 150, 2);
    let c = |i: usize| &synth.commits[i];
    let last_main = *synth.main.last().unwrap();
    // A: an old main and a side branch. B: main advanced, the side branch
    // deleted, a new branch, and a second repo sharing the history.
    let mut a = Manifest {
        format_version: 1,
        tier: "crash".into(),
        repos: vec![repo_entry(
            "synth/one",
            &synth.dir,
            vec![
                ref_at("refs/heads/main", c(synth.main[0])),
                ref_at("refs/heads/side", c(last_main + 1)),
            ],
        )],
    };
    a.sort();
    let mut b = Manifest {
        format_version: 1,
        tier: "crash".into(),
        repos: vec![
            repo_entry(
                "synth/one",
                &synth.dir,
                vec![
                    ref_at("refs/heads/main", c(last_main)),
                    ref_at("refs/heads/new", c(last_main + 2)),
                ],
            ),
            repo_entry(
                "synth/two",
                &synth.dir,
                vec![ref_at("refs/heads/main", c(synth.main[1]))],
            ),
        ],
    };
    b.sort();
    let (pa, pb) = (tmp.path().join("a.json"), tmp.path().join("b.json"));
    a.save(&pa).unwrap();
    b.save(&pb).unwrap();
    let (fa, fb) = (manifest_fingerprint(&a), manifest_fingerprint(&b));
    let qs: Vec<Query> = [
        ("TOKEN_7", false, true),
        ("TOKEN_1[0-9]\\b", true, true),
        ("^line (alpha|beta) ", true, true),
        ("kelvin", false, false),
        ("nil", false, true),
    ]
    .iter()
    .enumerate()
    .map(|(i, (p, re, cs))| query(&format!("K{i}"), p, *re, *cs, None))
    .chain([query(
        "K9",
        "gamma",
        false,
        true,
        Some(vec!["synth/two".into()]),
    )])
    .collect();
    let want: BTreeMap<String, Expected> = [
        (fa.clone(), expected(&a, &tmp.path().join("fresh-a"), &qs)),
        (fb.clone(), expected(&b, &tmp.path().join("fresh-b"), &qs)),
    ]
    .into_iter()
    .collect();

    let dir = tmp.path().join("index");
    std::fs::create_dir_all(&dir).unwrap();
    SpikeEngine::legacy_d2().index(&a, &dir).unwrap();
    let pause_ms = 4;
    // Calibrate each direction on an unkilled run (A -> B, then B -> A).
    let mut full = Vec::new();
    for p in [&pb, &pa] {
        let t = Instant::now();
        assert!(update_cmd(p, &dir, pause_ms).status().unwrap().success());
        full.push(t.elapsed());
    }
    let calibrated = full.clone();

    #[derive(Default)]
    struct Tally {
        killed: usize,
        finished: usize,
        old: usize,
        new: usize,
        killed_new: usize,
        orphaned: usize,
    }
    impl Tally {
        fn covered(&self) -> bool {
            self.old > 0 && self.killed_new > 0 && self.orphaned > 0
        }
    }
    // One update towards the other manifest: killed after `delay`, or run
    // to the end when `delay` is `None`. After it, the index is exactly
    // the old or the new generation, and it verifies. Returns the run's
    // wall time when it was not killed.
    let run_once = |state: &mut String, t: &mut Tally, delay: Option<Duration>| {
        let (target_path, target_fp) = if *state == fa { (&pb, &fb) } else { (&pa, &fa) };
        let started = Instant::now();
        let log = tmp.path().join("update.stderr");
        let mut child = update_cmd(target_path, &dir, pause_ms)
            .stderr(std::fs::File::create(&log).unwrap())
            .spawn()
            .unwrap();
        let mut was_finished = match delay {
            Some(d) => {
                std::thread::sleep(d);
                child.try_wait().unwrap().is_some()
            }
            None => true,
        };
        if !was_finished {
            child.kill().unwrap();
        }
        let st = child.wait().unwrap();
        let took = started.elapsed();
        // A run can still finish between the check and the kill.
        if st.success() {
            was_finished = true;
            t.finished += 1;
        } else {
            assert!(
                !was_finished && st.signal() == Some(9),
                "update failed: {st}: {}",
                std::fs::read_to_string(&log).unwrap()
            );
            wait_for_writer_lock(&dir);
            t.killed += 1;
        }
        // Exactly the old or the new generation, and it verifies.
        let mut e = SpikeEngine::legacy_d2();
        let snap = e.open_current(&dir).unwrap();
        let fp = snap.manifest_fingerprint().to_owned();
        assert!(fp == *state || fp == *target_fp, "unknown state {fp}");
        snap.verify_content().unwrap();
        let w = &want[&fp];
        assert_eq!(
            snap.occurrences().unwrap(),
            w.occurrences,
            "occurrences after a kill"
        );
        for (q, ans) in qs.iter().zip(&w.answers) {
            assert_eq!(&exhaustive(&e, q), ans, "{} after a kill", q.id);
        }
        if fp == *state {
            t.old += 1;
        } else {
            t.new += 1;
            t.killed_new += usize::from(!was_finished);
        }
        t.orphaned += usize::from(orphans(&dir) > 0);
        *state = fp;
        was_finished.then_some(took)
    };
    // The direction the next run takes: 0 is A -> B, 1 is B -> A.
    let dir_of = |state: &String| usize::from(*state != fa);

    let mut rng = ChaCha8Rng::seed_from_u64(0xC2A5_4E55);
    let mut state = fa.clone();
    let mut t = Tally::default();
    let mut iterations = 0;
    while t.killed < kills_wanted {
        iterations += 1;
        assert!(
            iterations < kills_wanted * 4,
            "too few kills landed ({})",
            t.killed
        );
        let delay = full[dir_of(&state)].mul_f64(rng.random_range(0.0..1.1));
        run_once(&mut state, &mut t, Some(delay));
    }
    // Gate flake 2026-12-15: load that rises after the calibration makes
    // every run slower than measured, and every kill above lands before
    // the publish. While a side is not covered, re-time an unkilled run
    // under the load as it is now, then aim the kills at the missing side
    // (late in the span for a kill after the publish, early for one
    // before it), within a bounded budget. The safety checks are the
    // same for these kills as for the ones above.
    let extra_budget = kills_wanted;
    let mut extra = 0;
    let mut retimed = Vec::new();
    while !t.covered() && extra < extra_budget {
        if extra % 8 == 0 {
            // Both directions, one unkilled run each.
            for _ in 0..2 {
                let d = dir_of(&state);
                let took = run_once(&mut state, &mut t, None).expect("an unkilled run finishes");
                full[d] = took;
                retimed.push(took);
            }
        }
        extra += 1;
        let frac = if t.killed_new == 0 {
            rng.random_range(0.5..1.2)
        } else if t.old == 0 {
            rng.random_range(0.0..0.5)
        } else {
            rng.random_range(0.0..1.1)
        };
        let delay = full[dir_of(&state)].mul_f64(frac);
        run_once(&mut state, &mut t, Some(delay));
    }
    // A last unkilled update cleans every orphan.
    let next = if state == fa { &pb } else { &pa };
    assert!(update_cmd(next, &dir, 0).status().unwrap().success());
    assert_eq!(orphans(&dir), 0, "orphans after a clean update");
    let Tally {
        killed,
        finished,
        old,
        new,
        killed_new,
        orphaned,
    } = t;
    eprintln!(
        "{killed} kills ({old} old, {killed_new} new), {finished} finished, {new} new in all, \
         {orphaned} left orphans; unkilled updates {calibrated:?}; {extra} extra kills, re-timed \
         {retimed:?}"
    );
    assert!(
        old > 0 && killed_new > 0 && orphaned > 0,
        "kills must land before and after the publish, and leave orphans"
    );
}

/// Compaction kill loop, with a reader pin held throughout: `lanternfish
/// compact` is killed at seeded random points (`LANTERNFISH_CRASH_KILLS`,
/// default 60, halved here). After every kill the index opens as exactly
/// the old or the new generation of the same manifest and verifies, and
/// the generation the reader pinned before the loop is still on disk and
/// reads byte for byte as before. A last unkilled run, after the pin is
/// released, leaves no orphans.
#[test]
fn kill_9_during_compaction_leaves_old_or_new_and_keeps_pins() {
    let kills_wanted: usize = std::env::var("LANTERNFISH_CRASH_KILLS")
        .ok()
        .and_then(|v| v.parse::<usize>().ok())
        .unwrap_or(60)
        .div_ceil(2);
    let tmp = tempfile::tempdir().unwrap();
    let synth = synth_repo(&tmp.path().join("synth.git"), 13, 400, 3, 100, 2);
    let c = |i: usize| &synth.commits[i];
    let last_main = *synth.main.last().unwrap();
    let mut a = Manifest {
        format_version: 1,
        tier: "crash".into(),
        repos: vec![repo_entry(
            "synth/one",
            &synth.dir,
            vec![ref_at("refs/heads/main", c(synth.main[0]))],
        )],
    };
    a.sort();
    let mut b = a.clone();
    b.repos[0].refs = vec![
        ref_at("refs/heads/main", c(last_main)),
        ref_at("refs/heads/side", c(last_main + 1)),
    ];
    b.sort();
    let pb = tmp.path().join("b.json");
    b.save(&pb).unwrap();
    let fb = manifest_fingerprint(&b);
    let qs: Vec<Query> = [
        ("TOKEN_7", false, true),
        ("^line (alpha|beta) ", true, true),
    ]
    .iter()
    .enumerate()
    .map(|(i, (p, re, cs))| query(&format!("K{i}"), p, *re, *cs, None))
    .collect();
    let want = expected(&b, &tmp.path().join("fresh-b"), &qs);

    let dir = tmp.path().join("index");
    std::fs::create_dir_all(&dir).unwrap();
    SpikeEngine::legacy_d2().index(&a, &dir).unwrap();
    SpikeEngine::legacy_d2().update(&b, &dir).unwrap();
    // A reader pins the overlay generation for the whole loop.
    let (pinned_rec, pins) = lanternfish_index::locks::read_current_pinned(&dir, |_, _| None)
        .unwrap()
        .unwrap();
    let pinned: Vec<String> = std::iter::once(pinned_rec.base.dir.clone())
        .chain(pinned_rec.overlay.as_ref().map(|o| o.dir.clone()))
        .collect();
    let pinned_digest = || {
        let mut h = blake3::Hasher::new();
        let base = lanternfish_index::Index::open(
            &dir.join(&pinned_rec.base.dir),
            Some(&pinned_rec.base.manifest_fingerprint),
        )
        .unwrap();
        base.verify_content().unwrap();
        for d in 0..base.n_docs() {
            h.update(base.content(d).unwrap());
        }
        let o = pinned_rec.overlay.as_ref().unwrap();
        h.update(&std::fs::read(dir.join(&o.dir).join("overlay.json")).unwrap());
        if o.docs > 0 {
            let ov = lanternfish_index::Index::open(
                &dir.join(&o.dir),
                Some(&pinned_rec.manifest_fingerprint),
            )
            .unwrap();
            ov.verify_content().unwrap();
            for d in 0..ov.n_docs() {
                h.update(ov.content(d).unwrap());
            }
        }
        h.finalize()
    };
    let before = pinned_digest();
    let pause_ms = 4;
    // Calibrate on the fastest of three unkilled runs, so that load noise
    // does not push most kills past the end of the run.
    let full = (0..3)
        .map(|_| {
            let t = Instant::now();
            assert!(
                writer_cmd("compact", &pb, &dir, pause_ms)
                    .status()
                    .unwrap()
                    .success()
            );
            t.elapsed()
        })
        .min()
        .unwrap();

    let mut rng = ChaCha8Rng::seed_from_u64(0xC0_AC7);
    let (mut killed, mut finished, mut iterations) = (0, 0, 0);
    let mut gen_before = read_record(&dir).unwrap().unwrap().generation;
    let (mut old, mut new, mut killed_new) = (0, 0, 0);
    while killed < kills_wanted {
        iterations += 1;
        assert!(
            iterations < kills_wanted * 8,
            "too few kills landed ({killed})"
        );
        let delay = full.mul_f64(rng.random_range(0.0..1.0));
        let mut child = writer_cmd("compact", &pb, &dir, pause_ms).spawn().unwrap();
        std::thread::sleep(delay);
        if child.try_wait().unwrap().is_none() {
            child.kill().unwrap();
        }
        let st = child.wait().unwrap();
        let was_killed = st.signal() == Some(9);
        if was_killed {
            wait_for_writer_lock(&dir);
            killed += 1;
        } else {
            assert!(st.success(), "compaction failed: {st}");
            finished += 1;
        }
        let mut e = SpikeEngine::legacy_d2();
        let snap = e.open_current(&dir).unwrap();
        assert_eq!(snap.manifest_fingerprint(), fb);
        let g = snap.generation();
        assert!(
            g == gen_before || g == gen_before + 1,
            "generation {g} after {gen_before}"
        );
        if g == gen_before {
            old += 1;
        } else {
            new += 1;
            killed_new += usize::from(was_killed);
        }
        gen_before = g;
        snap.verify_content().unwrap();
        assert_eq!(snap.occurrences().unwrap(), want.occurrences);
        for (q, ans) in qs.iter().zip(&want.answers) {
            assert_eq!(&exhaustive(&e, q), ans, "{} after a kill", q.id);
        }
        // The pinned generation survives every kill.
        for p in &pinned {
            assert!(dir.join(p).exists(), "pinned {p} removed");
        }
    }
    assert_eq!(pinned_digest(), before, "pinned generation changed");
    drop(pins);
    assert!(
        writer_cmd("compact", &pb, &dir, 0)
            .status()
            .unwrap()
            .success()
    );
    assert_eq!(
        orphans_except(&dir, &[]),
        0,
        "orphans after a clean compaction"
    );
    for p in &pinned {
        if p != "." {
            assert!(!dir.join(p).exists(), "released {p} not collected");
        }
    }
    assert!(
        !dir.join("lanternfish.idx").exists(),
        "released in-place base not collected"
    );
    eprintln!(
        "{killed} compaction kills ({old} old, {killed_new} new), {finished} finished, \
         {new} new in all"
    );
    // No assertion on `old`/`killed_new`: where timed kills land depends on
    // machine load. That every step is killed at, on both sides of the
    // publish, is proved deterministically by the fault-point test below.
}

/// The compaction pre-state: an index of manifest A updated to B (so that
/// the current generation has an overlay), with a reader pin on it.
struct CompactFixture {
    pb: std::path::PathBuf,
    fb: String,
    qs: Vec<Query>,
    want: Expected,
    a: Manifest,
    b: Manifest,
}

struct PreState {
    dir: std::path::PathBuf,
    pinned_rec: lanternfish_index::snapshot::SnapshotRecord,
    pinned: Vec<String>,
    pins: Box<dyn std::any::Any>,
    generation: u64,
}

fn compact_fixture(tmp: &Path) -> CompactFixture {
    let synth = synth_repo(&tmp.join("synth.git"), 13, 400, 3, 100, 2);
    let c = |i: usize| &synth.commits[i];
    let last_main = *synth.main.last().unwrap();
    let mut a = Manifest {
        format_version: 1,
        tier: "crash".into(),
        repos: vec![repo_entry(
            "synth/one",
            &synth.dir,
            vec![ref_at("refs/heads/main", c(synth.main[0]))],
        )],
    };
    a.sort();
    let mut b = a.clone();
    b.repos[0].refs = vec![
        ref_at("refs/heads/main", c(last_main)),
        ref_at("refs/heads/side", c(last_main + 1)),
    ];
    b.sort();
    let pb = tmp.join("b.json");
    b.save(&pb).unwrap();
    let fb = manifest_fingerprint(&b);
    let qs: Vec<Query> = [
        ("TOKEN_7", false, true),
        ("^line (alpha|beta) ", true, true),
    ]
    .iter()
    .enumerate()
    .map(|(i, (p, re, cs))| query(&format!("K{i}"), p, *re, *cs, None))
    .collect();
    let want = expected(&b, &tmp.join("fresh-b"), &qs);
    CompactFixture {
        pb,
        fb,
        qs,
        want,
        a,
        b,
    }
}

impl CompactFixture {
    /// A fresh, identical pre-state in `dir`; with `hold_pin` a reader pin
    /// on the current generation is held, without it the pin is released at
    /// once, so the older generation is collectable by the compaction's GC.
    fn pre_state(&self, dir: &Path, hold_pin: bool) -> PreState {
        std::fs::create_dir_all(dir).unwrap();
        SpikeEngine::legacy_d2().index(&self.a, dir).unwrap();
        SpikeEngine::legacy_d2().update(&self.b, dir).unwrap();
        let (pinned_rec, pins) = lanternfish_index::locks::read_current_pinned(dir, |_, _| None)
            .unwrap()
            .unwrap();
        let pinned = std::iter::once(pinned_rec.base.dir.clone())
            .chain(pinned_rec.overlay.as_ref().map(|o| o.dir.clone()))
            .collect();
        let generation = pinned_rec.generation;
        let pins: Box<dyn std::any::Any> = if hold_pin {
            Box::new(pins)
        } else {
            drop(pins);
            Box::new(())
        };
        PreState {
            dir: dir.to_owned(),
            pinned_rec,
            pinned,
            pins,
            generation,
        }
    }
}

/// Digest of the pinned generation's files, read through the reader API.
fn pinned_digest_of(dir: &Path, rec: &lanternfish_index::snapshot::SnapshotRecord) -> blake3::Hash {
    let mut h = blake3::Hasher::new();
    let base = lanternfish_index::Index::open(
        &dir.join(&rec.base.dir),
        Some(&rec.base.manifest_fingerprint),
    )
    .unwrap();
    base.verify_content().unwrap();
    for d in 0..base.n_docs() {
        h.update(base.content(d).unwrap());
    }
    let o = rec.overlay.as_ref().unwrap();
    h.update(&std::fs::read(dir.join(&o.dir).join("overlay.json")).unwrap());
    if o.docs > 0 {
        let ov = lanternfish_index::Index::open(&dir.join(&o.dir), Some(&rec.manifest_fingerprint))
            .unwrap();
        ov.verify_content().unwrap();
        for d in 0..ov.n_docs() {
            h.update(ov.content(d).unwrap());
        }
    }
    h.finalize()
}

/// Deterministic compaction crash test: `lanternfish compact` is SIGKILLed
/// at every fault point (`LANTERNFISH_TEST_CRASH_AT=k`, k over all points a
/// run passes) from an identical pre-state each time, independent of timing
/// and machine load. The points before the publish must leave generation g,
/// the points from the one right after it on must leave g + 1; after every
/// kill the index verifies and answers like a fresh build, the reader's pin
/// survives intact, and a later clean compaction collects every orphan.
#[test]
fn kill_9_at_every_compaction_fault_point() {
    let tmp = tempfile::tempdir().unwrap();
    let fx = compact_fixture(tmp.path());
    // With a reader pin on the current generation: the pin must survive.
    let pinned_names = every_fault_point(&fx, &tmp.path().join("pinned"), true);
    // Without one, the older generation is collectable, so the GC reaches
    // its trash step: a kill must also be delivered right after a released
    // segment is moved to trash (the pinned run collects nothing).
    let free_names = every_fault_point(&fx, &tmp.path().join("free"), false);
    assert!(
        free_names.iter().any(|n| n == "trash_moved"),
        "no kill was delivered at trash_moved: {free_names:?}"
    );
    assert!(
        !pinned_names.iter().any(|n| n == "trash_moved"),
        "a pinned run must not collect: {pinned_names:?}"
    );
}

/// Kills `lanternfish compact` at every fault point of a run from a fresh
/// pre-state each time (see the test above); returns the point names.
fn every_fault_point(fx: &CompactFixture, root: &Path, hold_pin: bool) -> Vec<String> {
    std::fs::create_dir_all(root).unwrap();
    let tmp_path = root;
    // Learn the fault points from one unkilled run.
    let counted = fx.pre_state(&tmp_path.join("count"), hold_pin);
    let out = writer_cmd("compact", &fx.pb, &counted.dir, 0)
        .env(TEST_COUNT_FAULTS_ENV, "1")
        .stderr(Stdio::piped())
        .output()
        .unwrap();
    assert!(out.status.success(), "unkilled compaction failed");
    let points: Vec<(usize, String)> = String::from_utf8_lossy(&out.stderr)
        .lines()
        .filter_map(|l| {
            let mut it = l.strip_prefix("FAULT ")?.splitn(2, ' ');
            Some((it.next()?.parse().ok()?, it.next()?.to_owned()))
        })
        .collect();
    assert!(
        points.iter().enumerate().all(|(i, (n, _))| i == *n),
        "fault points not numbered 0..N in order: {points:?}"
    );
    let names: Vec<&str> = points.iter().map(|(_, p)| p.as_str()).collect();
    let publish_at = names
        .iter()
        .position(|n| *n == "after_publish")
        .expect("an after_publish fault point");
    assert_eq!(
        names.iter().filter(|n| **n == "after_publish").count(),
        1,
        "{names:?}"
    );
    assert!(
        publish_at >= 1 && names[publish_at - 1] == "publish_tmp_written",
        "the publish must sit between publish_tmp_written and after_publish: {names:?}"
    );
    assert!(
        names.len() > publish_at + 1,
        "post-publish cleanup has fault points: {names:?}"
    );
    drop(counted);

    for (k, name) in names.iter().enumerate() {
        let pre = fx.pre_state(&tmp_path.join(format!("k{k}")), hold_pin);
        let dir = &pre.dir;
        let before = hold_pin.then(|| pinned_digest_of(dir, &pre.pinned_rec));
        let st = writer_cmd("compact", &fx.pb, dir, 0)
            .env(TEST_CRASH_AT_ENV, k.to_string())
            .status()
            .unwrap();
        assert_eq!(
            st.signal(),
            Some(9),
            "point {k} ({name}): the run must die from SIGKILL there, not exit or fail ({st:?})"
        );
        wait_for_writer_lock(dir);
        let mut e = SpikeEngine::legacy_d2();
        let snap = e.open_current(dir).unwrap();
        assert_eq!(snap.manifest_fingerprint(), fx.fb, "point {k} ({name})");
        let want_gen = if k < publish_at {
            pre.generation
        } else {
            pre.generation + 1
        };
        assert_eq!(
            snap.generation(),
            want_gen,
            "generation after a kill at point {k} ({name}); publish is point {publish_at}"
        );
        snap.verify_content().unwrap();
        assert_eq!(
            snap.occurrences().unwrap(),
            fx.want.occurrences,
            "point {k} ({name})"
        );
        for (q, ans) in fx.qs.iter().zip(&fx.want.answers) {
            assert_eq!(&exhaustive(&e, q), ans, "{} after a kill at {name}", q.id);
        }
        if hold_pin {
            for p in &pre.pinned {
                assert!(dir.join(p).exists(), "pinned {p} removed at {name}");
            }
            assert_eq!(
                pinned_digest_of(dir, &pre.pinned_rec),
                before.unwrap(),
                "pinned generation changed at {name}"
            );
        }
        drop(pre.pins);
        assert!(
            writer_cmd("compact", &fx.pb, dir, 0)
                .status()
                .unwrap()
                .success(),
            "clean compaction after a kill at {name}"
        );
        assert_eq!(
            orphans_except(dir, &[]),
            0,
            "orphans after a clean compaction following a kill at {name}"
        );
        for p in &pre.pinned {
            if p != "." {
                assert!(!dir.join(p).exists(), "released {p} not collected ({name})");
            }
        }
        std::fs::remove_dir_all(dir).unwrap();
    }
    eprintln!(
        "compaction (pin held: {hold_pin}) killed at all {} fault points {names:?}; publish at {publish_at}",
        points.len()
    );
    names.into_iter().map(str::to_owned).collect()
}
