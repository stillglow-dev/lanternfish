//! End-to-end tests of the spike engine over the synthetic git fixtures:
//! the 28 golden cases (exhaustive and top-k), reopening, determinism,
//! corruption detection, and skip accounting; and the same golden and
//! edge-case fixtures through the sparse-gram scheme (format v2).

use std::path::Path;

use lanternfish_core::fixtures::{self, GoldenCase};
use lanternfish_core::{Engine, HitSet, Manifest, Query, SearchOpts, SkipReason, TruncationReason};
use lanternfish_index::format::{CONTENT_FILE, FORMAT_VERSION, FORMAT_VERSION_V2, INDEX_FILE};
use lanternfish_index::scheme::{AnyScheme, GramScheme};
use lanternfish_index::sparse::SparseScheme;
use lanternfish_index::{Index, SpikeEngine};

struct Built {
    _dir: tempfile::TempDir,
    manifest: Manifest,
    index_dir: std::path::PathBuf,
    engine: SpikeEngine,
    stats: lanternfish_core::IndexStats,
}

fn build() -> Built {
    build_with(AnyScheme::Trigram)
}

fn sparse(max_len: usize) -> AnyScheme {
    AnyScheme::Sparse(SparseScheme::default_trained(max_len).unwrap())
}

fn build_with(scheme: AnyScheme) -> Built {
    let dir = tempfile::tempdir().unwrap();
    let manifest = fixtures::build(&dir.path().join("fixtures")).unwrap();
    let index_dir = dir.path().join("index");
    std::fs::create_dir_all(&index_dir).unwrap();
    let mut engine = SpikeEngine::with_scheme(scheme, lanternfish_core::SkipRules::LEGACY_D2);
    let stats = engine.index(&manifest, &index_dir).unwrap();
    Built {
        _dir: dir,
        manifest,
        index_dir,
        engine,
        stats,
    }
}

fn query(json: &str) -> Query {
    serde_json::from_str(json).unwrap()
}

fn check_golden(engine: &dyn Engine, cases: &[GoldenCase]) {
    for case in cases {
        let q = &case.query;
        let truth = case.expected_set();
        let r = engine.search(q, &SearchOpts::exhaustive()).unwrap();
        assert!(r.complete, "{}: exhaustive result not complete", q.id);
        let got: HitSet = r.hits.into_iter().collect();
        let diff = HitSet::diff(&truth, &got);
        assert!(
            diff.is_exact(),
            "{} ({}): missing {:?} extra {:?}",
            q.id,
            case.note,
            diff.missing,
            diff.extra
        );
        let groups = truth.groups().len();
        for k in 1..=3 {
            let opts = SearchOpts {
                k: Some(k),
                ..Default::default()
            };
            let r = engine.search(q, &opts).unwrap();
            let more = groups > k;
            assert_eq!(r.complete, !more, "{} k={k}: complete flag", q.id);
            if more {
                assert_eq!(r.truncation_reason, Some(TruncationReason::KLimit));
            }
            let got: HitSet = r.hits.into_iter().collect();
            let check = HitSet::check_topk(&truth, &got, k);
            assert!(check.is_sound(), "{} k={k}: {check:?}", q.id);
        }
    }
}

#[test]
fn golden_cases_exhaustive_topk_and_reopen() {
    let b = build();
    let cases = fixtures::golden().unwrap();
    assert_eq!(cases.len(), 28);
    check_golden(&b.engine, &cases);

    // A fresh engine reopens the index without rebuilding.
    let mut fresh = SpikeEngine::legacy_d2();
    fresh.open(&b.manifest, &b.index_dir).unwrap();
    check_golden(&fresh, &cases);
}

#[test]
fn query_k_is_honoured_unless_exhaustive() {
    let b = build();
    let cases = fixtures::golden().unwrap();
    let g25 = cases.iter().find(|c| c.query.k == Some(2)).unwrap();
    let r = b.engine.search(&g25.query, &SearchOpts::default()).unwrap();
    let got: HitSet = r.hits.into_iter().collect();
    assert!(HitSet::check_topk(&g25.expected_set(), &got, 2).is_sound());
    assert!(!r.complete);
}

#[test]
fn stats_match_fixture_totals() {
    let b = build();
    let s = &b.stats;
    assert_eq!((s.repos, s.refs, s.occurrences), (4, 10, 62));
    assert_eq!(s.unique_blobs, 22);
    let skipped = |r| s.skipped.get(&r).copied().unwrap_or(0);
    assert_eq!(skipped(SkipReason::Symlink), 2);
    assert_eq!(skipped(SkipReason::LfsPointer), 1);
    assert_eq!(skipped(SkipReason::Binary), 1);
    assert_eq!(skipped(SkipReason::TooLarge), 1);
    assert_eq!(skipped(SkipReason::NonUtf8Path), 1);
    assert_eq!(skipped(SkipReason::Submodule), 1);
    let idx = b.engine.index_handle().unwrap();
    assert_eq!(idx.n_docs(), 22);
    assert!(s.index_bytes > 0);
}

#[test]
fn line_text_keeps_cr_and_mechanism_metrics_are_filled() {
    let b = build();
    let q = query(
        r#"{"id":"x","class":"C1","pattern":"CRLF_MARKER","is_regex":false,"case_sensitive":true}"#,
    );
    let r = b.engine.search(&q, &SearchOpts::exhaustive()).unwrap();
    assert_eq!(r.hits.len(), 1);
    assert_eq!(r.hits[0].line_text.as_deref(), Some("CRLF_MARKER end\r"));
    assert!(r.stats.candidates.unwrap() >= 1);
    assert_eq!(r.stats.matched_docs, Some(1));
    assert!(r.stats.bytes_scanned.unwrap() > 0);
    assert!(r.stats.planning.is_some());
}

#[test]
fn text_anchors_match_at_every_line_edge() {
    // `\A` and `\z` behave like `^`/`$` under per-line matching.
    let b = build();
    for (pat, want) in [
        (r"\Aif err != nil \{", "if err != nil {"),
        (r"NO_EOL_MARKER\z", "NO_EOL_MARKER"),
    ] {
        let q = query(&format!(
            r#"{{"id":"x","class":"C6","pattern":{},"is_regex":true,"case_sensitive":true}}"#,
            serde_json::to_string(pat).unwrap()
        ));
        let r = b.engine.search(&q, &SearchOpts::exhaustive()).unwrap();
        assert!(!r.hits.is_empty(), "{pat}");
        for h in &r.hits {
            assert!(h.line_text.as_deref().unwrap().contains(want), "{pat}");
        }
    }
}

#[test]
fn rebuild_is_byte_identical() {
    let b = build();
    let other = b.index_dir.with_file_name("index2");
    std::fs::create_dir_all(&other).unwrap();
    SpikeEngine::legacy_d2().index(&b.manifest, &other).unwrap();
    for f in [INDEX_FILE, CONTENT_FILE] {
        let a = std::fs::read(b.index_dir.join(f)).unwrap();
        let c = std::fs::read(other.join(f)).unwrap();
        assert!(a == c, "{f} differs between builds");
    }
}

fn copy_dir(from: &Path, to: &Path) {
    std::fs::create_dir_all(to).unwrap();
    for f in [INDEX_FILE, CONTENT_FILE] {
        std::fs::copy(from.join(f), to.join(f)).unwrap();
    }
}

#[test]
fn corruption_and_manifest_mismatch_are_detected() {
    let b = build();
    let clean = b.index_dir.with_file_name("clean");
    copy_dir(&b.index_dir, &clean);
    Index::open(&clean, None).unwrap().verify_content().unwrap();

    // Flip one byte at several points of the metadata file: the header,
    // the section table, and inside sections.
    let len = std::fs::metadata(b.index_dir.join(INDEX_FILE))
        .unwrap()
        .len() as usize;
    for (i, at) in [3usize, 40, 300, len / 2, len - 1].into_iter().enumerate() {
        let bad = b.index_dir.with_file_name(format!("bad{i}"));
        copy_dir(&b.index_dir, &bad);
        let p = bad.join(INDEX_FILE);
        let mut bytes = std::fs::read(&p).unwrap();
        bytes[at] ^= 0x5A;
        std::fs::write(&p, bytes).unwrap();
        assert!(
            Index::open(&bad, None).is_err(),
            "corruption at {at} undetected"
        );
    }

    // Content corruption is caught by verify_content.
    let bad = b.index_dir.with_file_name("badc");
    copy_dir(&b.index_dir, &bad);
    let p = bad.join(CONTENT_FILE);
    let mut bytes = std::fs::read(&p).unwrap();
    bytes[10] ^= 0x01;
    std::fs::write(&p, bytes).unwrap();
    assert!(Index::open(&bad, None).unwrap().verify_content().is_err());

    // A different manifest is refused.
    let mut m = b.manifest.clone();
    m.repos.pop();
    let mut e = SpikeEngine::legacy_d2();
    let err = e.open(&m, &b.index_dir).unwrap_err().to_string();
    assert!(err.contains("different manifest"), "{err}");
}

#[test]
fn search_without_index_errors_and_bad_query_errors() {
    let e = SpikeEngine::legacy_d2();
    let q =
        query(r#"{"id":"x","class":"C1","pattern":"abc","is_regex":false,"case_sensitive":true}"#);
    assert!(e.search(&q, &SearchOpts::exhaustive()).is_err());
    let b = build();
    let bad =
        query(r#"{"id":"x","class":"C7","pattern":"a*","is_regex":true,"case_sensitive":true}"#);
    assert!(b.engine.search(&bad, &SearchOpts::exhaustive()).is_err());
}

#[test]
fn zero_budget_reports_budget_truncation() {
    let b = build();
    let q =
        query(r#"{"id":"x","class":"C3","pattern":"e","is_regex":false,"case_sensitive":true}"#);
    let opts = SearchOpts {
        exhaustive: true,
        budget: Some(std::time::Duration::ZERO),
        ..Default::default()
    };
    let r = b.engine.search(&q, &opts).unwrap();
    assert!(!r.complete);
    assert_eq!(r.truncation_reason, Some(TruncationReason::Budget));
}

#[test]
fn empty_manifest_round_trips() {
    let dir = tempfile::tempdir().unwrap();
    let m = Manifest {
        format_version: 1,
        tier: "empty".into(),
        repos: vec![],
    };
    let mut e = SpikeEngine::legacy_d2();
    let s = e.index(&m, dir.path()).unwrap();
    assert_eq!(s.unique_blobs, 0);
    let mut fresh = SpikeEngine::legacy_d2();
    fresh.open(&m, dir.path()).unwrap();
    fresh.index_handle().unwrap().verify_content().unwrap();
    for (pat, re) in [("abc", false), ("[A-Z]{3}", true)] {
        let q = query(&format!(
            r#"{{"id":"x","class":"C1","pattern":"{pat}","is_regex":{re},"case_sensitive":true}}"#
        ));
        let r = fresh.search(&q, &SearchOpts::exhaustive()).unwrap();
        assert!(r.complete && r.hits.is_empty());
    }
}

// ---------------------------------------------------------------------------
// Sparse-gram scheme (P2.1) over the same fixtures.

#[test]
fn sparse_golden_cases_exhaustive_topk_and_reopen() {
    let cases = fixtures::golden().unwrap();
    for ml in [4, 16, 100] {
        let b = build_with(sparse(ml));
        let idx = b.engine.index_handle().unwrap();
        assert_eq!(idx.format_version(), FORMAT_VERSION_V2);
        match idx.scheme() {
            AnyScheme::Sparse(s) => assert_eq!(s.max_gram_len(), ml),
            other => panic!("{other:?}"),
        }
        check_golden(&b.engine, &cases);
        // A fresh trigram-default engine reopens it with the header's scheme.
        let mut fresh = SpikeEngine::legacy_d2();
        fresh.open(&b.manifest, &b.index_dir).unwrap();
        assert_eq!(fresh.index_handle().unwrap().scheme(), &sparse(ml));
        check_golden(&fresh, &cases);
    }
}

#[test]
fn sparse_candidates_never_exceed_trigram_candidates() {
    // Every trigram of a literal lies inside one of its covering grams, so
    // (absent long-gram hash collisions) the sparse plan admits a subset of
    // the trigram plan's documents.
    let t = build();
    let s = build_with(sparse(16));
    let (mut ct, mut cs) = (0u64, 0u64);
    for case in fixtures::golden().unwrap() {
        let a = t
            .engine
            .search(&case.query, &SearchOpts::exhaustive())
            .unwrap();
        let b = s
            .engine
            .search(&case.query, &SearchOpts::exhaustive())
            .unwrap();
        let (a, b) = (a.stats.candidates.unwrap(), b.stats.candidates.unwrap());
        assert!(b <= a, "{}: sparse {b} > trigram {a}", case.query.id);
        ct += a;
        cs += b;
    }
    eprintln!("golden candidates: trigram {ct}, sparse-m16 {cs}");
}

#[test]
fn sparse_stats_and_edge_cases() {
    let b = build_with(sparse(16));
    let s = &b.stats;
    assert_eq!((s.repos, s.refs, s.occurrences), (4, 10, 62));
    assert_eq!(s.unique_blobs, 22);
    let t = build();
    let (gs, gt) = (
        s.extra["grams"].as_u64().unwrap(),
        t.stats.extra["grams"].as_u64().unwrap(),
    );
    // Sparse grams are a superset of trigrams.
    assert!(gs > gt, "sparse {gs} grams, trigram {gt}");
    let q = query(
        r#"{"id":"x","class":"C1","pattern":"CRLF_MARKER","is_regex":false,"case_sensitive":true}"#,
    );
    let r = b.engine.search(&q, &SearchOpts::exhaustive()).unwrap();
    assert_eq!(r.hits.len(), 1);
    assert_eq!(r.hits[0].line_text.as_deref(), Some("CRLF_MARKER end\r"));
    for (pat, want) in [
        (r"\Aif err != nil \{", "if err != nil {"),
        (r"NO_EOL_MARKER\z", "NO_EOL_MARKER"),
    ] {
        let q = query(&format!(
            r#"{{"id":"x","class":"C6","pattern":{},"is_regex":true,"case_sensitive":true}}"#,
            serde_json::to_string(pat).unwrap()
        ));
        let r = b.engine.search(&q, &SearchOpts::exhaustive()).unwrap();
        assert!(!r.hits.is_empty(), "{pat}");
        for h in &r.hits {
            assert!(h.line_text.as_deref().unwrap().contains(want), "{pat}");
        }
    }
}

#[test]
fn sparse_rebuild_is_byte_identical_and_trigram_stays_v1() {
    let b = build_with(sparse(16));
    let other = b.index_dir.with_file_name("index2");
    std::fs::create_dir_all(&other).unwrap();
    SpikeEngine::with_scheme(sparse(16), lanternfish_core::SkipRules::LEGACY_D2)
        .index(&b.manifest, &other)
        .unwrap();
    for f in [INDEX_FILE, CONTENT_FILE] {
        let a = std::fs::read(b.index_dir.join(f)).unwrap();
        let c = std::fs::read(other.join(f)).unwrap();
        assert!(a == c, "{f} differs between builds");
    }
    let v = |dir: &Path| {
        let b = std::fs::read(dir.join(INDEX_FILE)).unwrap();
        u32::from_le_bytes([b[8], b[9], b[10], b[11]])
    };
    assert_eq!(v(&b.index_dir), FORMAT_VERSION_V2);
    assert_eq!(v(&build().index_dir), FORMAT_VERSION);
    // Another max_ngram_len is another table hash: different bytes.
    let m8 = b.index_dir.with_file_name("index-m8");
    std::fs::create_dir_all(&m8).unwrap();
    SpikeEngine::with_scheme(sparse(8), lanternfish_core::SkipRules::LEGACY_D2)
        .index(&b.manifest, &m8)
        .unwrap();
    assert_ne!(
        std::fs::read(m8.join(INDEX_FILE)).unwrap(),
        std::fs::read(b.index_dir.join(INDEX_FILE)).unwrap()
    );
}

#[test]
fn sparse_corruption_is_detected() {
    let b = build_with(sparse(16));
    let len = std::fs::metadata(b.index_dir.join(INDEX_FILE))
        .unwrap()
        .len() as usize;
    // Header scheme fields (36: max_ngram_len, 48: table hash), the section
    // table, the embedded weight table (near the end), and the middle.
    for (i, at) in [36usize, 48, 60, 300, len / 2, len - 1000, len - 1]
        .into_iter()
        .enumerate()
    {
        let bad = b.index_dir.with_file_name(format!("bad{i}"));
        copy_dir(&b.index_dir, &bad);
        let p = bad.join(INDEX_FILE);
        let mut bytes = std::fs::read(&p).unwrap();
        bytes[at] ^= 0x5A;
        std::fs::write(&p, bytes).unwrap();
        assert!(
            Index::open(&bad, None).is_err(),
            "corruption at {at} undetected"
        );
    }
}

/// The streamed exhaustive answer (canonical order, no `Hit`s) equals the
/// returned one on every golden case, with repo filters, through trigrams
/// and sparse grams.
#[test]
fn streamed_answers_equal_returned_answers() {
    struct Collect(
        Vec<lanternfish_core::Hit>,
        Option<lanternfish_core::GroupKey>,
    );
    impl lanternfish_core::HitSink for Collect {
        fn group(&mut self, r: &str, f: &str, p: &str, l: &[u64]) -> anyhow::Result<()> {
            lanternfish_core::check_group_order(&mut self.1, r, f, p, l)?;
            for &n in l {
                self.0.push(lanternfish_core::Hit {
                    repo: r.into(),
                    ref_name: f.into(),
                    path: p.into(),
                    line_number: n,
                    line_text: None,
                });
            }
            Ok(())
        }
    }
    for scheme in [AnyScheme::Trigram, sparse(16)] {
        let b = build_with(scheme);
        let mut queries: Vec<Query> = fixtures::golden()
            .unwrap()
            .into_iter()
            .map(|c| c.query)
            .collect();
        let mut filtered = queries[0].clone();
        filtered.id = "filtered".into();
        filtered.filters.repo = Some(vec![b.manifest.repos[0].repo_id.clone()]);
        queries.push(filtered);
        let opts = SearchOpts::exhaustive();
        for q in &queries {
            let want: HitSet = b
                .engine
                .search(q, &opts)
                .unwrap()
                .hits
                .into_iter()
                .collect();
            let mut c = Collect(Vec::new(), None);
            let r = b.engine.search_stream(q, &opts, &mut c).unwrap();
            assert!(r.complete && r.hits.is_empty(), "{}", q.id);
            let got: HitSet = c.0.into_iter().collect();
            assert!(HitSet::diff(&want, &got).is_exact(), "{}", q.id);
        }
    }
}

/// The tree catalog of the fixtures expands to exactly the walk's indexed
/// occurrences, under both schemes, and reports the walk's count.
#[test]
fn catalog_expansion_matches_the_fixture_walk() {
    for b in [build(), build_with(sparse(16))] {
        let idx = b.engine.index_handle().unwrap();
        let c = lanternfish_index::check::catalog(
            &b.manifest,
            &lanternfish_core::SkipRules::LEGACY_D2,
            idx,
        )
        .unwrap();
        assert!(c.is_exact(), "{c:#?}");
        assert_eq!(c.walk_occurrences, b.stats.indexed_occurrences);
        assert_eq!(
            b.stats.extra["catalog_occurrences"].as_u64(),
            Some(b.stats.indexed_occurrences)
        );
        // Paths are sorted, so the path id is the canonical path rank.
        let p = &idx.meta().paths;
        assert!(p.windows(2).all(|w| w[0] < w[1]));
    }
}
