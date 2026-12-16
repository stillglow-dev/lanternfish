//! Seeded randomized property tests (a stand-in for `proptest`, which is not
//! a workspace dependency yet).
//!
//! 1. **Planner soundness, codec excluded:** for random documents and random
//!    literals/regexes, every document with a matching line satisfies the
//!    plan over that document's own gram set.
//! 2. **End-to-end zero false negatives:** an index built from random
//!    documents returns exactly the hits of a naive `split_lines` +
//!    `regex::bytes` scan, exhaustively, with repo filters, and soundly at
//!    top-k.
//!
//! Literals are random, non-token-aligned substrings of the documents; both
//! case modes are exercised. Set `LANTERNFISH_PROPTEST_CASES` to scale up.
//!
//! Both properties run for the trigram scheme and for several sparse-gram
//! schemes (trained, hashed, degenerate and adversarial weight tables, a
//! colliding key function, `max_ngram_len` from 4 to 100).

use std::collections::BTreeSet;

use lanternfish_core::{BlobKey, Filters, Hit, HitSet, Query, QueryClass, SearchOpts, split_lines};
use lanternfish_index::fold::doc_grams;
use lanternfish_index::format::FORMAT_VERSION_V2;
use lanternfish_index::plan::{plan, plan_with};
use lanternfish_index::scheme::{GramScheme, TrigramScheme};
use lanternfish_index::sparse::{KeyFn, N_PAIRS, SparseScheme, WeightTable};
use lanternfish_index::{Index, IndexBuilder};
use rand::{Rng, SeedableRng};
use rand_chacha::ChaCha8Rng;
use regex::bytes::Regex;

/// The sparse schemes every property runs under.
fn sparse_schemes() -> Vec<(&'static str, SparseScheme)> {
    let trained = || WeightTable::default_trained().unwrap();
    let mut rng = ChaCha8Rng::seed_from_u64(0x5EED_7AB1);
    let small: Vec<u16> = (0..N_PAIRS).map(|_| rng.random_range(0..3u16)).collect();
    vec![
        ("trained-m16", SparseScheme::new(trained(), 16).unwrap()),
        ("trained-m4", SparseScheme::new(trained(), 4).unwrap()),
        ("trained-m100", SparseScheme::new(trained(), 100).unwrap()),
        (
            "hashed-m32",
            SparseScheme::new(WeightTable::hashed(), 32).unwrap(),
        ),
        (
            "equal-m8",
            SparseScheme::new(WeightTable::from_weights(vec![1; N_PAIRS], "").unwrap(), 8).unwrap(),
        ),
        (
            "random3-m100-collide",
            SparseScheme::with_key_fn(
                WeightTable::from_weights(small, "").unwrap(),
                100,
                KeyFn::Collapse16,
            )
            .unwrap(),
        ),
    ]
}

/// Byte "atoms" documents are made of: ASCII letters in both cases (incl. the
/// Kelvin/long-s ASCII partners), punctuation, whitespace, CR/LF, a NUL, and
/// multi-byte UTF-8 (Kelvin sign, long s, é) plus a stray high byte.
const ATOMS: &[&[u8]] = &[
    b"a",
    b"A",
    b"b",
    b"B",
    b"c",
    b"C",
    b"k",
    b"K",
    b"s",
    b"S",
    b"e",
    b"E",
    b"_",
    b"-",
    b"(",
    b")",
    b"{",
    b"}",
    b"!",
    b"=",
    b":",
    b".",
    b" ",
    b" ",
    b"\t",
    b"\n",
    b"\n",
    b"\r\n",
    b"\0",
    "\u{212A}".as_bytes(),
    "\u{17F}".as_bytes(),
    "\u{e9}".as_bytes(),
    b"\xff",
    b"0",
    b"1",
    b"9",
    b"err",
    b"nil",
    b"Foo",
    b"new",
];

fn cases() -> usize {
    std::env::var("LANTERNFISH_PROPTEST_CASES")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(400)
}

fn random_doc(rng: &mut ChaCha8Rng, max_atoms: usize) -> Vec<u8> {
    let n = rng.random_range(0..max_atoms);
    let mut d = Vec::new();
    for _ in 0..n {
        d.extend_from_slice(ATOMS[rng.random_range(0..ATOMS.len())]);
    }
    d
}

/// A random substring of a random doc that is valid UTF-8, has no `\n`, and
/// is 1..=8 bytes long. Not token aligned.
fn random_substring(rng: &mut ChaCha8Rng, docs: &[Vec<u8>]) -> Option<String> {
    for _ in 0..20 {
        let d = &docs[rng.random_range(0..docs.len())];
        if d.is_empty() {
            continue;
        }
        let start = rng.random_range(0..d.len());
        let len = rng.random_range(1..=8usize).min(d.len() - start);
        let s = &d[start..start + len];
        if s.contains(&b'\n') {
            continue;
        }
        if let Ok(s) = std::str::from_utf8(s) {
            return Some(s.to_owned());
        }
    }
    None
}

fn random_atom_regex(rng: &mut ChaCha8Rng, docs: &[Vec<u8>]) -> String {
    match rng.random_range(0..10) {
        0..=3 => random_substring(rng, docs)
            .map(|s| regex_syntax::escape(&s))
            .unwrap_or_else(|| "e".into()),
        4 => "[a-c]".into(),
        5 => "[^x]".into(),
        6 => "[kK_]".into(),
        7 => ".".into(),
        8 => r"\w".into(),
        _ => "[0-9]".into(),
    }
}

fn random_regex(rng: &mut ChaCha8Rng, docs: &[Vec<u8>]) -> String {
    let mut out = String::new();
    if rng.random_bool(0.15) {
        out.push_str(["^", r"\A", r"\b"][rng.random_range(0..3)]);
    }
    for _ in 0..rng.random_range(1..=4) {
        let mut piece = random_atom_regex(rng, docs);
        if rng.random_bool(0.2) {
            piece = format!("(?:{piece}|{})", random_atom_regex(rng, docs));
        }
        if rng.random_bool(0.3) {
            let rep = ["?", "*", "+", "{1,3}", "{2}", "{0,2}"][rng.random_range(0..6)];
            piece = format!("(?:{piece}){rep}");
        }
        out.push_str(&piece);
    }
    if rng.random_bool(0.15) {
        out.push_str(["$", r"\z", r"\b", r"\B"][rng.random_range(0..4)]);
    }
    out
}

fn random_query(rng: &mut ChaCha8Rng, docs: &[Vec<u8>], i: usize) -> Option<Query> {
    let is_regex = rng.random_bool(0.5);
    let pattern = if is_regex {
        random_regex(rng, docs)
    } else {
        random_substring(rng, docs)?
    };
    let q = Query {
        id: format!("p{i}"),
        class: QueryClass::C1,
        pattern,
        is_regex,
        case_sensitive: rng.random_bool(0.5),
        filters: Filters::default(),
        k: None,
    };
    q.validate().ok().map(|_| q)
}

fn matching_lines(re: &Regex, doc: &[u8]) -> Vec<u64> {
    split_lines(doc)
        .filter(|(_, l)| re.is_match(l))
        .map(|(n, _)| n)
        .collect()
}

#[test]
fn planner_is_sound_over_doc_grams() {
    let mut rng = ChaCha8Rng::seed_from_u64(0x5EED_0001);
    let mut checked = 0usize;
    let mut matched = 0usize;
    for i in 0..cases() {
        let docs: Vec<Vec<u8>> = (0..8).map(|_| random_doc(&mut rng, 60)).collect();
        let Some(q) = random_query(&mut rng, &docs, i) else {
            continue;
        };
        let re = Regex::new(&q.effective_regex()).unwrap();
        let gq = plan(&q.hir().unwrap());
        for d in &docs {
            checked += 1;
            if matching_lines(&re, d).is_empty() {
                continue;
            }
            matched += 1;
            let grams: BTreeSet<u32> = doc_grams(d).into_iter().collect();
            assert!(
                gq.eval(&|g| grams.contains(&g)),
                "false negative in plan for {:?} (case_sensitive={}) on doc {:?}\nplan: {gq:?}",
                q.pattern,
                q.case_sensitive,
                d.escape_ascii().to_string()
            );
        }
    }
    assert!(
        checked > 1000 && matched > 200,
        "{checked} checked, {matched} matched"
    );
}

/// The planner soundness property over any scheme's own doc keys.
fn check_planner_sound<S: GramScheme>(name: &str, sc: &S, seed: u64) -> (usize, usize) {
    let mut rng = ChaCha8Rng::seed_from_u64(seed);
    let mut checked = 0usize;
    let mut matched = 0usize;
    for i in 0..cases() {
        let docs: Vec<Vec<u8>> = (0..8).map(|_| random_doc(&mut rng, 60)).collect();
        let Some(q) = random_query(&mut rng, &docs, i) else {
            continue;
        };
        let re = Regex::new(&q.effective_regex()).unwrap();
        let gq = plan_with(sc, &q.hir().unwrap());
        for d in &docs {
            checked += 1;
            if matching_lines(&re, d).is_empty() {
                continue;
            }
            matched += 1;
            let grams: BTreeSet<S::Key> = sc.doc_keys(d).into_iter().collect();
            assert!(
                gq.eval(&|g| grams.contains(&g)),
                "{name}: false negative in plan for {:?} (case_sensitive={}) on doc {:?}\nplan: {gq:?}",
                q.pattern,
                q.case_sensitive,
                d.escape_ascii().to_string()
            );
        }
    }
    (checked, matched)
}

#[test]
fn generic_planner_matches_trigram_planner() {
    let (c, m) = check_planner_sound("trigram", &TrigramScheme, 0x5EED_0001);
    assert!(c > 1000 && m > 200, "{c} checked, {m} matched");
}

#[test]
fn sparse_planner_is_sound_over_doc_keys() {
    for (k, (name, sc)) in sparse_schemes().iter().enumerate() {
        let (c, m) = check_planner_sound(name, sc, 0x5EED_1001 + k as u64);
        assert!(c > 1000 && m > 200, "{name}: {c} checked, {m} matched");
    }
}

struct Corpus {
    _dir: tempfile::TempDir,
    index: Index,
    docs: Vec<Vec<u8>>,
    /// (repo, ref, path, doc index)
    occs: Vec<(String, String, String, usize)>,
}

fn build_corpus(rng: &mut ChaCha8Rng, n_docs: usize) -> Corpus {
    build_corpus_with(rng, n_docs, TrigramScheme)
}

fn build_corpus_with<S: GramScheme>(rng: &mut ChaCha8Rng, n_docs: usize, scheme: S) -> Corpus {
    let dir = tempfile::tempdir().unwrap();
    let mut docs: Vec<Vec<u8>> = Vec::new();
    while docs.len() < n_docs {
        let d = random_doc(rng, 200);
        // Unique blobs only: content is the document identity.
        if !docs.contains(&d) {
            docs.push(d);
        }
    }
    let repos = ["h/r0", "h/r1", "h/r2"];
    let refs = ["refs/heads/main", "refs/tags/v1"];
    let mut b =
        IndexBuilder::with_scheme(dir.path(), scheme, lanternfish_core::SkipRules::LEGACY_D2)
            .unwrap();
    for r in repos {
        b.add_repo(r);
    }
    let mut occs = Vec::new();
    for (i, d) in docs.iter().enumerate() {
        let key = BlobKey::sha1(&format!("{i:040x}")).unwrap();
        b.add_doc(&key, d).unwrap();
        // 1-3 occurrences across repos/refs, sometimes the same path.
        for j in 0..rng.random_range(1..=3usize) {
            let repo = repos[rng.random_range(0..repos.len())];
            let rf = refs[j % refs.len()];
            let path = format!("dir{}/f{i}.txt", i % 3);
            if occs
                .iter()
                .any(|(a, b, c, _): &(String, String, String, usize)| {
                    a == repo && b == rf && *c == path
                })
            {
                continue;
            }
            b.add_occurrence(repo, rf, &path, &key).unwrap();
            occs.push((repo.to_owned(), rf.to_owned(), path, i));
        }
    }
    b.finish("test", "prop").unwrap();
    let index = Index::open(dir.path(), Some("test")).unwrap();
    Corpus {
        _dir: dir,
        index,
        docs,
        occs,
    }
}

fn naive(c: &Corpus, q: &Query) -> HitSet {
    let re = Regex::new(&q.effective_regex()).unwrap();
    let per_doc: Vec<Vec<u64>> = c.docs.iter().map(|d| matching_lines(&re, d)).collect();
    let mut out = HitSet::new();
    for (repo, rf, path, doc) in &c.occs {
        if !q.filters.matches_repo(repo) {
            continue;
        }
        for &n in &per_doc[*doc] {
            out.insert(Hit {
                repo: repo.clone(),
                ref_name: rf.clone(),
                path: path.clone(),
                line_number: n,
                line_text: None,
            });
        }
    }
    out
}

#[test]
fn index_search_equals_naive_scan() {
    let n = check_index_vs_naive(0x5EED_0002, (cases() / 40).max(4), |rng, n| {
        build_corpus(rng, n)
    });
    assert!(n > 50, "only {n} queries had hits");
}

#[test]
fn sparse_index_search_equals_naive_scan() {
    for (k, (name, sc)) in sparse_schemes().into_iter().enumerate() {
        let rounds = (cases() / 100).max(2);
        let n = check_index_vs_naive(0x5EED_2002 + k as u64, rounds, |rng, n| {
            let c = build_corpus_with(rng, n, sc.clone());
            assert_eq!(c.index.format_version(), FORMAT_VERSION_V2, "{name}");
            assert_eq!(c.index.scheme().table_hash(), sc.table_hash(), "{name}");
            c
        });
        assert!(n > 20, "{name}: only {n} queries had hits");
    }
}

/// Exhaustive and top-k index results equal a naive scan; returns the number
/// of queries with a non-empty truth.
fn check_index_vs_naive(
    seed: u64,
    rounds: usize,
    mut build: impl FnMut(&mut ChaCha8Rng, usize) -> Corpus,
) -> usize {
    let mut rng = ChaCha8Rng::seed_from_u64(seed);
    let mut nonempty = 0usize;
    for round in 0..rounds {
        // Enough docs that some grams spill past one 128-doc block.
        let corpus = build(&mut rng, if round % 2 == 0 { 300 } else { 40 });
        for i in 0..60 {
            let Some(mut q) = random_query(&mut rng, &corpus.docs, i) else {
                continue;
            };
            if rng.random_bool(0.25) {
                let pick = ["h/r0", "h/r1", "h/r2", "h/missing"];
                q.filters.repo = Some(
                    (0..rng.random_range(0..=2))
                        .map(|_| pick[rng.random_range(0..pick.len())].to_owned())
                        .collect(),
                );
            }
            let truth = naive(&corpus, &q);
            if !truth.is_empty() {
                nonempty += 1;
            }
            let r = corpus.index.search(&q, &SearchOpts::exhaustive()).unwrap();
            assert!(r.complete);
            let got: HitSet = r.hits.into_iter().collect();
            let diff = HitSet::diff(&truth, &got);
            assert!(
                diff.is_exact(),
                "{:?} (cs={}, filters={:?}): missing {} extra {}: {:?} / {:?}",
                q.pattern,
                q.case_sensitive,
                q.filters,
                diff.missing.len(),
                diff.extra.len(),
                diff.missing.first(),
                diff.extra.first()
            );
            let k = rng.random_range(1..=5usize);
            let opts = SearchOpts {
                k: Some(k),
                ..Default::default()
            };
            let r = corpus.index.search(&q, &opts).unwrap();
            assert_eq!(
                r.complete,
                truth.groups().len() <= k,
                "{:?} k={k}",
                q.pattern
            );
            let got: HitSet = r.hits.into_iter().collect();
            let check = HitSet::check_topk(&truth, &got, k);
            assert!(check.is_sound(), "{:?} k={k}: {check:?}", q.pattern);
        }
    }
    nonempty
}
