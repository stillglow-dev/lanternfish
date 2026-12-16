//! Memory regression test for judging T0-sized answers.
//!
//! Before streaming, the runner read every query's truth into a `HitSet`
//! (`BTreeMap<HitKey, Option<String>>`, ~250 B per line) up front and
//! diffed it by cloning every missing key, so a 200-query T0 sample reached
//! a 35 GB footprint. This test counts heap bytes with a global allocator
//! (exact and deterministic, unlike RSS; this binary holds only this test)
//! and asserts that judging a million-line truth costs a bounded amount on
//! top of the answer, and that the answer itself is ~8 bytes per line.
#![allow(unsafe_code)]

use std::alloc::{GlobalAlloc, Layout, System};
use std::sync::atomic::{AtomicUsize, Ordering};

use lanternfish_core::Hit;
use lanternfish_harness::judge::{self, Answer};
use lanternfish_oracle::truth::{TruthKind, TruthReader, TruthWriter};

struct Counting;

static CURRENT: AtomicUsize = AtomicUsize::new(0);
static PEAK: AtomicUsize = AtomicUsize::new(0);

// SAFETY: forwards to the system allocator; only counts bytes.
unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        // SAFETY: same contract as the caller's.
        let p = unsafe { System.alloc(layout) };
        if !p.is_null() {
            let now = CURRENT.fetch_add(layout.size(), Ordering::Relaxed) + layout.size();
            PEAK.fetch_max(now, Ordering::Relaxed);
        }
        p
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        // SAFETY: same contract as the caller's.
        unsafe { System.dealloc(ptr, layout) };
        CURRENT.fetch_sub(layout.size(), Ordering::Relaxed);
    }
}

#[global_allocator]
static GLOBAL: Counting = Counting;

const GROUPS: u64 = 10_000;
const LINES: u64 = 100;

fn hit(g: u64, line: u64) -> Hit {
    Hit {
        repo: format!("github.com/example/repo-{:03}", g % 50),
        ref_name: "refs/heads/main".into(),
        path: format!("src/some/fairly/deep/directory/tree/module_{g:06}.rs"),
        line_number: line,
        line_text: Some("x".repeat(60)),
    }
}

#[test]
fn judging_a_million_line_truth_is_bounded() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("truth.truth.zst");
    let truth = Answer::from_hits(
        (0..GROUPS)
            .flat_map(|g| (1..=LINES).map(move |l| hit(g, l)))
            .collect(),
    );
    let mut w = TruthWriter::create(&path, TruthKind::Lines).unwrap();
    for (g, l) in truth.groups() {
        w.push(&g.repo, &g.ref_name, &g.path, l).unwrap();
    }
    let (summary, bytes) = w.finish().unwrap();
    assert_eq!(summary.hits, GROUPS * LINES);
    // Compact: well under 1 byte per line on disk (format 1 was ~120).
    assert!(
        bytes < GROUPS * LINES,
        "{bytes} bytes for {} lines",
        summary.hits
    );
    drop(truth);

    // The engine's answer: every truth line but the last line of group 0,
    // plus one extra line.
    let base = CURRENT.load(Ordering::Relaxed);
    let mut answer: Vec<Hit> = (0..GROUPS)
        .flat_map(|g| (1..=LINES).map(move |l| hit(g, l)))
        .filter(|h| !(h.path.ends_with("000000.rs") && h.line_number == LINES))
        .collect();
    answer.push(hit(7, LINES + 1));
    let answer = Answer::from_hits(answer);
    let answer_bytes = CURRENT.load(Ordering::Relaxed) - base;
    // ~8 B per line plus one key per group (a HitSet would be ~250 B/line).
    let budget = (GROUPS * LINES * 8 + GROUPS * 256) as usize;
    assert!(
        answer_bytes < budget,
        "answer holds {answer_bytes} B for {} lines (budget {budget})",
        answer.len()
    );

    let before = CURRENT.load(Ordering::Relaxed);
    PEAK.store(before, Ordering::Relaxed);
    let m = judge::merge(TruthReader::open(&path).unwrap(), &answer).unwrap();
    let judged_peak = PEAK.load(Ordering::Relaxed) - before;
    assert_eq!(m.truth_hits as u64, GROUPS * LINES);
    assert_eq!(m.missing, 1);
    assert_eq!(m.extra, 1);
    assert_eq!(m.incomplete_groups, 1);
    assert_eq!(m.sample_missing.len(), 1);
    // A read buffer, one truth group and a few samples; never the truth.
    assert!(
        judged_peak < 8 << 20,
        "judging allocated {judged_peak} B on top of the answer"
    );

    // An answer that misses everything keeps counts, not keys.
    let before = CURRENT.load(Ordering::Relaxed);
    PEAK.store(before, Ordering::Relaxed);
    let m = judge::merge(TruthReader::open(&path).unwrap(), &Answer::default()).unwrap();
    assert_eq!(m.missing as u64, GROUPS * LINES);
    assert!(PEAK.load(Ordering::Relaxed) - before < 8 << 20);
}
