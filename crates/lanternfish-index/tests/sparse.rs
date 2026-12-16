//! Soundness invariant G1 for sparse n-grams (strategy §4.2, design note
//! section 10, tests 1 and 4), as seeded randomized property tests (the
//! workspace has no `proptest` dependency; this follows `property.rs`).
//!
//! For random documents `D` and random **non-token-aligned** substrings `L`
//! of them (any byte offset, any length, no `\n`), plus random ASCII case
//! variants `L'` of `L` (which `L` matches under `(?i-u)`):
//!
//! ```text
//! covering(fold(L')) ⊆ doc_keys(D)
//! ```
//!
//! over trained, hashed, degenerate and adversarial weight tables and
//! `max_ngram_len` in {3, 4, 8, 16, 32, 100}.
//!
//! A case is one (document, substring variant) pair, checked under each of
//! the 43 schemes. The fast default runs `LANTERNFISH_SPARSE_CASES` cases
//! (default 2,000); the `#[ignore]`d long test runs
//! `LANTERNFISH_SPARSE_LONG_CASES` (default 10^6):
//! `cargo test --release -p lanternfish-index --test sparse -- --ignored`.

use std::collections::HashSet;

use lanternfish_core::{BlobKey, Query, QueryClass, SearchOpts};
use lanternfish_index::fold::fold;
use lanternfish_index::plan::{GramQuery, plan_with};
use lanternfish_index::scheme::GramScheme;
use lanternfish_index::sparse::{KeyFn, N_PAIRS, SparseScheme, TRIGRAM_KEY_BIT, WeightTable};
use lanternfish_index::{Index, IndexBuilder};
use rand::{Rng, SeedableRng};
use rand_chacha::ChaCha8Rng;

const MAX_LENS: [usize; 6] = [3, 4, 8, 16, 32, 100];

fn tables() -> Vec<(&'static str, WeightTable)> {
    let mut rng = ChaCha8Rng::seed_from_u64(0xA11CE);
    vec![
        ("trained", WeightTable::default_trained().unwrap()),
        ("hashed", WeightTable::hashed()),
        (
            "equal",
            WeightTable::from_weights(vec![9; N_PAIRS], "").unwrap(),
        ),
        (
            "ascending",
            WeightTable::from_weights((0..N_PAIRS).map(|p| p as u16).collect(), "").unwrap(),
        ),
        (
            "descending",
            WeightTable::from_weights((0..N_PAIRS).map(|p| !(p as u16)).collect(), "").unwrap(),
        ),
        (
            "random",
            WeightTable::from_weights((0..N_PAIRS).map(|_| rng.random()).collect(), "").unwrap(),
        ),
        (
            "random3",
            WeightTable::from_weights((0..N_PAIRS).map(|_| rng.random_range(0..3)).collect(), "")
                .unwrap(),
        ),
    ]
}

fn schemes() -> Vec<(String, SparseScheme)> {
    let mut out = Vec::new();
    for (name, t) in tables() {
        for ml in MAX_LENS {
            out.push((
                format!("{name}-m{ml}"),
                SparseScheme::new(t.clone(), ml).unwrap(),
            ));
        }
    }
    out.push((
        "trained-m16-collide".into(),
        SparseScheme::with_key_fn(
            WeightTable::default_trained().unwrap(),
            16,
            KeyFn::Collapse16,
        )
        .unwrap(),
    ));
    out
}

/// Code-like tokens, mixed case, so long grams actually occur.
const TOKENS: &[&[u8]] = &[
    b"func",
    b"return",
    b"err",
    b" != ",
    b"nil",
    b"HttpClient",
    b"fooClient",
    b"FOO_CLIENT",
    b"self.",
    b"::",
    b"->",
    b"(",
    b")",
    b"{",
    b"}",
    b";",
    b" ",
    b"    ",
    b"\t",
    b"\n",
    b"\r\n",
    b"getElementById",
    b"std::vector<int>",
    b"0x7fff",
    b"#include <stdio.h>",
    b"\xc3\xa9",
    b"\xe2\x84\xaa",
    b"\xff",
    b"\0",
    b"aaaa",
    b"====",
    b"k",
    b"K",
    b"s",
    b"S",
];

fn random_doc(rng: &mut ChaCha8Rng) -> Vec<u8> {
    let n = rng.random_range(0..120);
    let mut d = Vec::new();
    for _ in 0..n {
        if rng.random_bool(0.1) {
            // A random byte, anything at all.
            d.push(rng.random());
        } else {
            d.extend_from_slice(TOKENS[rng.random_range(0..TOKENS.len())]);
        }
    }
    d
}

/// A random substring at an arbitrary byte offset, without `\n`.
fn random_sub(rng: &mut ChaCha8Rng, d: &[u8]) -> Option<Vec<u8>> {
    if d.is_empty() {
        return None;
    }
    for _ in 0..8 {
        let a = rng.random_range(0..d.len());
        let len = rng.random_range(1..=(d.len() - a).min(48));
        let s = &d[a..a + len];
        if !s.contains(&b'\n') {
            return Some(s.to_vec());
        }
    }
    None
}

/// Flip the case of random ASCII letters: still a `(?i-u)` match of `s`.
fn case_variant(rng: &mut ChaCha8Rng, s: &[u8]) -> Vec<u8> {
    s.iter()
        .map(|&b| {
            if b.is_ascii_alphabetic() && rng.random_bool(0.5) {
                b ^ 0x20
            } else {
                b
            }
        })
        .collect()
}

#[derive(Debug, Default)]
struct Tally {
    /// (document, substring variant) cases; each is checked under every scheme.
    cases: usize,
    /// Covering checks (cases x schemes).
    checks: usize,
    /// Covering grams longer than 3 bytes seen.
    long_cover: usize,
}

fn run_g1(cases: usize, seed: u64) -> Tally {
    let schemes = schemes();
    let mut rng = ChaCha8Rng::seed_from_u64(seed);
    let mut t = Tally::default();
    let mut cov = Vec::new();
    // Each doc is reused for several substrings and every scheme.
    while t.cases < cases {
        let d = random_doc(&mut rng);
        let keys: Vec<HashSet<u64>> = schemes
            .iter()
            .map(|(_, s)| s.doc_keys(&d).into_iter().collect())
            .collect();
        for _ in 0..8 {
            let Some(sub) = random_sub(&mut rng, &d) else {
                continue;
            };
            let variants = [sub.clone(), case_variant(&mut rng, &sub)];
            for v in &variants {
                t.cases += 1;
                let f = fold(v);
                for ((name, sc), dk) in schemes.iter().zip(&keys) {
                    cov.clear();
                    sc.covering(&f, &mut cov);
                    assert_eq!(cov.is_empty(), f.len() < 3, "{name}");
                    t.long_cover += cov.iter().filter(|&&k| k & TRIGRAM_KEY_BIT == 0).count();
                    for k in &cov {
                        assert!(
                            dk.contains(k),
                            "G1 violated ({name}): covering gram {} of {:?} not in doc {:?}",
                            sc.display_key(*k),
                            v.escape_ascii().to_string(),
                            d.escape_ascii().to_string()
                        );
                    }
                    t.checks += 1;
                }
            }
        }
    }
    t
}

fn env_cases(var: &str, default: usize) -> usize {
    std::env::var(var)
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(default)
}

#[test]
fn g1_covering_subset_of_doc_keys_fast() {
    let n = env_cases("LANTERNFISH_SPARSE_CASES", 2_000);
    let t = run_g1(n, 0x51_0001);
    eprintln!("g1 fast: {t:?}");
    assert!(t.cases >= n);
    assert!(t.long_cover > n, "too few long covering grams: {t:?}");
}

#[test]
#[ignore = "long: >= 10^6 cases; run with --release -- --ignored"]
fn g1_covering_subset_of_doc_keys_long() {
    let n = env_cases("LANTERNFISH_SPARSE_LONG_CASES", 1_000_000);
    let t = run_g1(n, 0x51_0002);
    eprintln!("g1 long: {t:?}");
    assert!(t.cases >= n);
}

fn query(pattern: &str, is_regex: bool, case_sensitive: bool) -> Query {
    Query {
        id: "q".into(),
        class: QueryClass::C1,
        pattern: pattern.into(),
        is_regex,
        case_sensitive,
        filters: Default::default(),
        k: None,
    }
}

/// A small index over code-like docs with the trained m16 scheme.
fn small_index(sc: SparseScheme) -> (tempfile::TempDir, Index, Vec<Vec<u8>>) {
    let dir = tempfile::tempdir().unwrap();
    let docs: Vec<Vec<u8>> = vec![
        b"func (c *HttpClient) Do(req *Request) error {\n\treturn nil\n}\n".to_vec(),
        b"if err != nil { return fooClient.Do(req) }\n".to_vec(),
        b"ab\nxy ab\n".to_vec(),
        b"FOO_CLIENT = getElementById('x')\n".to_vec(),
    ];
    let mut b =
        IndexBuilder::with_scheme(dir.path(), sc, lanternfish_core::SkipRules::LEGACY_D2).unwrap();
    b.add_repo("h/r");
    for (i, d) in docs.iter().enumerate() {
        let key = BlobKey::sha1(&format!("{i:040x}")).unwrap();
        b.add_doc(&key, d).unwrap();
        b.add_occurrence("h/r", "refs/heads/main", &format!("f{i}"), &key)
            .unwrap();
    }
    b.finish("fp", "t").unwrap();
    let idx = Index::open(dir.path(), Some("fp")).unwrap();
    (dir, idx, docs)
}

#[test]
fn short_literals_fall_back_to_a_full_scan() {
    let sc = SparseScheme::default_trained(16).unwrap();
    for p in ["ab", "a", "AB"] {
        for cs in [true, false] {
            let q = query(p, false, cs);
            assert_eq!(plan_with(&sc, &q.hir().unwrap()), GramQuery::All, "{p}");
        }
    }
    let (_d, idx, docs) = small_index(sc);
    let r = idx
        .search(&query("ab", false, true), &SearchOpts::exhaustive())
        .unwrap();
    assert_eq!(r.stats.extra["full_scan"], serde_json::json!(true));
    assert_eq!(r.stats.extra["gram_scheme"], serde_json::json!("sparse"));
    assert_eq!(r.stats.candidates, Some(docs.len() as u64));
    assert_eq!(r.hits.len(), 2);
    // Three bytes is enough for a gram.
    let r = idx
        .search(&query("Do(", false, true), &SearchOpts::exhaustive())
        .unwrap();
    assert_eq!(r.stats.extra["full_scan"], serde_json::json!(false));
    assert_eq!(r.hits.len(), 2);
}

#[test]
fn case_modes_plan_identically_and_long_literals_use_long_grams() {
    let sc = SparseScheme::default_trained(16).unwrap();
    let a = plan_with(&sc, &query("HttpClient", false, true).hir().unwrap());
    let b = plan_with(&sc, &query("httpclient", false, false).hir().unwrap());
    assert_eq!(a, b);
    // Fewer leaves than the 8 trigrams of the literal.
    assert!(a.gram_count() < 8, "{a:?}");
    let (_d, idx, _) = small_index(sc);
    for cs in [true, false] {
        let r = idx
            .search(&query("httpclient", false, cs), &SearchOpts::exhaustive())
            .unwrap();
        assert_eq!(r.hits.len(), usize::from(!cs), "cs={cs}");
        assert_eq!(r.stats.candidates, Some(1));
    }
}

#[test]
fn collisions_only_add_candidates() {
    let sc = SparseScheme::with_key_fn(
        WeightTable::default_trained().unwrap(),
        16,
        KeyFn::Collapse16,
    )
    .unwrap();
    let (_d, idx, _) = small_index(sc);
    for (p, re, want) in [
        ("fooClient.Do", false, 1),
        ("getElementById", false, 1),
        (r"return\s+(nil|fooClient)", true, 2),
        ("HttpClient", false, 1),
        ("notpresentanywhere", false, 0),
    ] {
        let r = idx
            .search(&query(p, re, true), &SearchOpts::exhaustive())
            .unwrap();
        assert_eq!(r.hits.len(), want, "{p}");
    }
}

/// Regression (review finding: foreign query scheme). Planning against a
/// trained-m16 index with another table or `max_ngram_len` used to return
/// `Some([])` for a literal the index contains (a silent false negative).
/// `plan_and_eval` now always plans with the index's own scheme, and the
/// explicit-scheme variant refuses any scheme that is not the index's.
#[test]
fn planning_with_a_foreign_scheme_is_refused() {
    let dir = tempfile::tempdir().unwrap();
    let docs: Vec<Vec<u8>> = vec![
        b"    return httpClientFactoryBuilderInstance.configure(options);\n".to_vec(),
        b"other\n".to_vec(),
    ];
    let own = SparseScheme::default_trained(16).unwrap();
    let mut b = IndexBuilder::with_scheme(
        dir.path(),
        own.clone(),
        lanternfish_core::SkipRules::LEGACY_D2,
    )
    .unwrap();
    b.add_repo("h/r");
    for (i, d) in docs.iter().enumerate() {
        let key = BlobKey::sha1(&format!("{i:040x}")).unwrap();
        b.add_doc(&key, d).unwrap();
        b.add_occurrence("h/r", "refs/heads/main", &format!("f{i}"), &key)
            .unwrap();
    }
    b.finish("fp", "t").unwrap();
    let idx = Index::open(dir.path(), Some("fp")).unwrap();

    let q = query(
        "httpClientFactoryBuilderInstance.configure(options)",
        false,
        true,
    );
    let hir = q.hir().unwrap();
    assert_eq!(
        idx.search(&q, &SearchOpts::exhaustive())
            .unwrap()
            .hits
            .len(),
        1
    );
    assert_eq!(idx.plan_and_eval(&hir).unwrap().cands, Some(vec![0]));
    assert_eq!(
        idx.plan_and_eval_with(&own, &hir).unwrap().cands,
        Some(vec![0])
    );

    let t = WeightTable::default_trained().unwrap();
    for (name, sc) in [
        ("trained-m8", SparseScheme::new(t.clone(), 8).unwrap()),
        ("trained-m32", SparseScheme::new(t.clone(), 32).unwrap()),
        ("trained-m256", SparseScheme::new(t.clone(), 256).unwrap()),
        (
            "hashed-m16",
            SparseScheme::new(WeightTable::hashed(), 16).unwrap(),
        ),
    ] {
        assert!(
            idx.plan_and_eval_with(&sc, &hir).is_err(),
            "{name}: a foreign scheme must be refused, not planned"
        );
    }
    assert!(
        idx.plan_and_eval_with(&lanternfish_index::scheme::TrigramScheme, &hir)
            .is_err(),
        "trigram scheme against a sparse index must be refused"
    );
}
