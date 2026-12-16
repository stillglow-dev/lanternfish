//! The postings memory budget never changes the index: builds with budgets
//! small enough to force many sorted runs and multi-level merges
//! ([`lanternfish_index::spill::MAX_FAN_IN`]) are byte-identical to the
//! in-RAM build, for trigrams (format v1) and sparse grams (format v2), on a
//! seeded synthetic corpus and on the git fixtures through the engine.

use std::path::Path;

use lanternfish_core::{BlobKey, Engine, fixtures};
use lanternfish_index::format::{CONTENT_FILE, INDEX_FILE};
use lanternfish_index::scheme::{AnyScheme, GramScheme, TrigramScheme};
use lanternfish_index::sparse::SparseScheme;
use lanternfish_index::spill::SPILL_DIR;
use lanternfish_index::{IndexBuilder, SpikeEngine};
use rand::{Rng, SeedableRng};
use rand_chacha::ChaCha8Rng;

fn docs(seed: u64, n: usize) -> Vec<Vec<u8>> {
    let mut rng = ChaCha8Rng::seed_from_u64(seed);
    let alphabet = b"abcdefghijklmnopqrstuvwxyzABCDEFGHIJ_ (){};=.\n\t0123456789\xff";
    let mut out: Vec<Vec<u8>> = Vec::new();
    while out.len() < n {
        let len = rng.random_range(0..400usize);
        let d: Vec<u8> = (0..len)
            .map(|_| alphabet[rng.random_range(0..alphabet.len())])
            .collect();
        if !out.contains(&d) {
            out.push(d);
        }
    }
    out
}

/// Build `docs` with `scheme` under `budget` (None: in RAM); return both
/// files' bytes and the spill stats.
fn build<S: GramScheme>(
    dir: &Path,
    scheme: S,
    budget: Option<usize>,
    docs: &[Vec<u8>],
) -> (Vec<u8>, Vec<u8>, lanternfish_index::spill::SpillStats) {
    let mut b =
        IndexBuilder::with_scheme(dir, scheme, lanternfish_core::SkipRules::LEGACY_D2).unwrap();
    b.set_memory_budget(budget.unwrap_or(usize::MAX)).unwrap();
    for r in ["h/r0", "h/r1"] {
        b.add_repo(r);
    }
    for (i, d) in docs.iter().enumerate() {
        let key = BlobKey::sha1(&format!("{i:040x}")).unwrap();
        b.add_doc(&key, d).unwrap();
        let repo = if i % 3 == 0 { "h/r1" } else { "h/r0" };
        b.add_occurrence(repo, "refs/heads/main", &format!("d{}/f{i}", i % 7), &key)
            .unwrap();
    }
    let out = b.finish("fp", "t").unwrap();
    assert!(!dir.join(SPILL_DIR).exists(), "spill dir left behind");
    (
        std::fs::read(dir.join(INDEX_FILE)).unwrap(),
        std::fs::read(dir.join(CONTENT_FILE)).unwrap(),
        out.spill,
    )
}

fn assert_budget_invariant<S: GramScheme + Clone>(scheme: S) {
    let docs = docs(11, 600);
    let tmp = tempfile::tempdir().unwrap();
    let (idx0, content0, s0) = build(&tmp.path().join("ram"), scheme.clone(), None, &docs);
    assert_eq!(s0.runs, 0);
    assert!(s0.pairs > 10_000, "corpus too small: {} pairs", s0.pairs);
    let pair = s0.pairs as usize;
    // From 64-128 pairs per run (hundreds of runs, two merge levels) to
    // half the corpus (two runs).
    for (i, budget) in [1_024, 8 * 1_024, 64 * 1_024, pair * 8 / 2]
        .into_iter()
        .enumerate()
    {
        let d = tmp.path().join(format!("b{i}"));
        let (idx, content, s) = build(&d, scheme.clone(), Some(budget), &docs);
        assert!(s.runs >= 2, "budget {budget}: {} runs", s.runs);
        assert_eq!(content, content0, "budget {budget}: content.bin differs");
        assert!(idx == idx0, "budget {budget}: lanternfish.idx differs");
        if i == 0 {
            assert!(s.merged_runs > 0, "budget {budget}: no multi-level merge");
        }
    }
}

#[test]
fn trigram_index_is_independent_of_the_budget() {
    assert_budget_invariant(TrigramScheme);
}

#[test]
fn sparse_index_is_independent_of_the_budget() {
    assert_budget_invariant(SparseScheme::default_trained(16).unwrap());
}

#[test]
fn engine_build_of_fixtures_is_independent_of_the_budget() {
    let tmp = tempfile::tempdir().unwrap();
    let manifest = fixtures::build(&tmp.path().join("fixtures")).unwrap();
    for scheme in [
        AnyScheme::Trigram,
        AnyScheme::Sparse(SparseScheme::default_trained(16).unwrap()),
    ] {
        let a = tmp.path().join("a");
        let b = tmp.path().join("b");
        let sa = SpikeEngine::with_scheme(scheme.clone(), lanternfish_core::SkipRules::LEGACY_D2)
            .with_memory_budget(usize::MAX)
            .index(&manifest, &a)
            .unwrap();
        let sb = SpikeEngine::with_scheme(scheme, lanternfish_core::SkipRules::LEGACY_D2)
            .with_memory_budget(64)
            .index(&manifest, &b)
            .unwrap();
        assert_eq!(sa.extra["spill_runs"], 0);
        assert!(sb.extra["spill_runs"].as_u64().unwrap() > 1);
        for f in [INDEX_FILE, CONTENT_FILE] {
            assert!(
                std::fs::read(a.join(f)).unwrap() == std::fs::read(b.join(f)).unwrap(),
                "{f} differs"
            );
        }
        std::fs::remove_dir_all(&a).unwrap();
        std::fs::remove_dir_all(&b).unwrap();
    }
}

#[test]
fn a_failed_build_leaves_no_spill_dir() {
    let tmp = tempfile::tempdir().unwrap();
    let mut b = IndexBuilder::new(tmp.path(), lanternfish_core::SkipRules::LEGACY_D2).unwrap();
    b.set_memory_budget(16).unwrap();
    for (i, d) in docs(5, 50).iter().enumerate() {
        let key = BlobKey::sha1(&format!("{i:040x}")).unwrap();
        b.add_doc(&key, d).unwrap();
    }
    assert!(tmp.path().join(SPILL_DIR).exists());
    let key = BlobKey::sha1(&format!("{:040x}", 0)).unwrap();
    assert!(b.add_doc(&key, b"dup").is_err());
    drop(b);
    assert!(!tmp.path().join(SPILL_DIR).exists());
}
