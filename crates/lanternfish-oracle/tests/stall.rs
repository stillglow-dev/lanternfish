//! PCRE2 backtracking stalls on long lines. Each test writes its own blob
//! (never `fixtures/make_fixtures.sh`, whose totals are frozen).
//!
//! A stalled tool must be killed and the answer reported incomplete
//! (`TruncationReason::Budget`), never returned as a (partial) answer.
//! Timings here are non-gating (macOS dev box); the bounds only catch a
//! process that is never killed.

mod common;

use std::time::{Duration, Instant};

use common::{query, synthetic_repo};
use lanternfish_core::{Engine, QueryClass, SearchOpts, TruncationReason};
use lanternfish_oracle::GrepOracle;

fn grep_over(dir: &std::path::Path, files: &[(&str, &[u8])]) -> GrepOracle {
    let m = synthetic_repo(dir, files);
    let index_dir = dir.join("index");
    std::fs::create_dir_all(&index_dir).unwrap();
    let mut grep = GrepOracle::legacy_d2();
    grep.index(&m, &index_dir).unwrap();
    grep
}

fn long_line(n: usize) -> Vec<u8> {
    let mut v = vec![b'a'; n];
    v.push(b'\n');
    v
}

/// Overlapping adjacent classes cannot be auto-possessified; PCRE2 runs for
/// tens of seconds on a 900 kB line. The query budget must kill it. (The
/// leading `a` keeps the repetitions out of leading position, where the
/// translation would reduce `[a-z]+` to `[a-z]` and remove the stall.)
#[test]
fn stalled_grep_is_killed_at_the_query_budget() {
    let dir = tempfile::tempdir().unwrap();
    let line = long_line(900_000);
    let grep = grep_over(dir.path(), &[("long.txt", &line)]);
    let q = query(
        "stall",
        QueryClass::C7,
        "a[a-z]+[a-z0-9]+X",
        true,
        true,
        None,
    );
    let started = Instant::now();
    let opts = SearchOpts {
        budget: Some(Duration::from_secs(1)),
        ..SearchOpts::exhaustive()
    };
    let r = grep.search(&q, &opts).unwrap();
    let took = started.elapsed();
    assert!(!r.complete, "a killed run must not be complete");
    assert_eq!(r.truncation_reason, Some(TruncationReason::Budget));
    assert!(r.hits.is_empty());
    assert!(took < Duration::from_secs(15), "not killed: {took:?}");
}

/// Without a query budget (truth generation), the per-run cap applies.
#[test]
fn stalled_grep_is_killed_at_the_batch_cap() {
    let dir = tempfile::tempdir().unwrap();
    let line = long_line(900_000);
    let mut grep = grep_over(dir.path(), &[("long.txt", &line)]);
    grep.inner_mut().set_batch_timeout(Duration::from_secs(1));
    let q = query(
        "stall",
        QueryClass::C7,
        "a[a-z]+[a-z0-9]+X",
        true,
        true,
        None,
    );
    let started = Instant::now();
    let r = grep.search(&q, &SearchOpts::exhaustive()).unwrap();
    assert!(!r.complete);
    assert_eq!(r.truncation_reason, Some(TruncationReason::Budget));
    assert_eq!(r.stats.extra["unfinished_batches"], 1);
    assert!(started.elapsed() < Duration::from_secs(15));
}

/// The same oracle still answers normally when it finishes in time.
#[test]
fn fast_queries_are_unaffected_by_the_cap() {
    let dir = tempfile::tempdir().unwrap();
    let mut line = long_line(900_000);
    line.pop();
    line.extend_from_slice(b"1X\n");
    let mut grep = grep_over(dir.path(), &[("long.txt", &line)]);
    grep.inner_mut().set_batch_timeout(Duration::from_secs(30));
    let q = query("fast", QueryClass::C7, "[a-z]+[a-z0-9]+X", true, true, None);
    let r = grep.search(&q, &SearchOpts::exhaustive()).unwrap();
    assert!(r.complete);
    assert_eq!(r.hits.len(), 1);
}

/// A repeated alternation of single bytes is folded into one class, which
/// PCRE2 auto-possessifies: `(a|b)+Bcd` on a 600 kB line of `a` used to run
/// for minutes as `(?:(?:(?:a|b)))+Bcd`. The answer must also stay right.
#[test]
fn repeated_single_byte_alternation_is_fast_and_correct() {
    let dir = tempfile::tempdir().unwrap();
    let line = long_line(600_000);
    let mut hit = vec![b'b'; 1000];
    hit.extend_from_slice(b"aBcd\n");
    let m = synthetic_repo(dir.path(), &[("long.txt", &line), ("hit.txt", &hit)]);
    let index_dir = dir.path().join("index");
    std::fs::create_dir_all(&index_dir).unwrap();
    let mut grep = GrepOracle::legacy_d2();
    grep.index(&m, &index_dir).unwrap();
    grep.inner_mut().set_batch_timeout(Duration::from_secs(20));
    let reference = common::Reference::new(&m);
    for (pattern, ci) in [("(a|b)+Bcd", false), ("(?:a|B)+bcd", true)] {
        let q = query("alt", QueryClass::C7, pattern, true, !ci, None);
        let started = Instant::now();
        let r = grep.search(&q, &SearchOpts::exhaustive()).unwrap();
        assert!(r.complete, "{pattern}: {:?}", r.truncation_reason);
        assert!(started.elapsed() < Duration::from_secs(10), "{pattern}");
        let got: lanternfish_core::HitSet = r.hits.into_iter().collect();
        assert_eq!(got, reference.search(&q), "{pattern}");
        assert_eq!(got.len(), 1, "{pattern}");
    }
}

/// Round-2 finding: a repeated multi-byte group in leading position,
/// `(ab)+c` / `(ab)+ZC` on a 1 MiB `abab…ZC` line, backtracked
/// quadratically in PCRE2 (over a minute per line). The translation now
/// reduces a leading repetition to its minimum count (`(?:ab)c`), which is
/// equivalent for line matching; the answer is fast and equals the
/// reference matcher's.
#[test]
fn leading_repeated_group_is_fast_and_correct() {
    let dir = tempfile::tempdir().unwrap();
    let mut line = b"ab".repeat((1 << 20) / 2 - 2);
    line.extend_from_slice(b"ZC\n");
    let m = synthetic_repo(
        dir.path(),
        &[
            ("long.txt", &line),
            ("short.txt", b"xababc\nZC\nabZC\nbc\n"),
        ],
    );
    let index_dir = dir.path().join("index");
    std::fs::create_dir_all(&index_dir).unwrap();
    let mut grep = GrepOracle::legacy_d2();
    grep.index(&m, &index_dir).unwrap();
    grep.inner_mut().set_batch_timeout(Duration::from_secs(20));
    let reference = common::Reference::new(&m);
    for pattern in ["(ab)+c", "(ab)+ZC", "(?:ab|ba)*ZC$", "(ab){2,}c"] {
        let q = query("lead", QueryClass::C7, pattern, true, true, None);
        let started = Instant::now();
        let r = grep.search(&q, &SearchOpts::exhaustive()).unwrap();
        assert!(r.complete, "{pattern}: {:?}", r.truncation_reason);
        assert!(started.elapsed() < Duration::from_secs(10), "{pattern}");
        let got: lanternfish_core::HitSet = r.hits.into_iter().collect();
        assert_eq!(got, reference.search(&q), "{pattern}");
    }
}
