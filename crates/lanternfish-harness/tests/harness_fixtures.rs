//! End-to-end harness self-tests on the fixture corpus (strategy P0.4 exit:
//! the stub plugs in unchanged, a faithful replay passes, and every injected
//! fault is caught; the rg adapter reproduces the oracle exactly).

use std::collections::BTreeMap;
use std::path::Path;

use lanternfish_core::{DataLayout, Engine, HitSet};
use lanternfish_harness::runner::{self, EngineReport, OracleChoice, RunConfig, Status};
use lanternfish_harness::stub::{Fault, StubEngine};

fn fixture_data(dir: &Path) -> DataLayout {
    let data = DataLayout::new(dir);
    lanternfish_core::fixtures::build(&data.fixtures()).expect("building fixtures");
    data
}

fn golden_truth() -> BTreeMap<String, HitSet> {
    lanternfish_core::fixtures::golden()
        .unwrap()
        .into_iter()
        .map(|c| (c.query.id.clone(), c.expected_set()))
        .collect()
}

/// A compact truth cache entry as a [`HitSet`].
fn read_truth(dir: &Path, id: &str) -> HitSet {
    use lanternfish_oracle::truth::{GroupLines, TruthReader};
    let mut set = HitSet::new();
    for g in TruthReader::open(&dir.join(format!("{id}.truth.zst"))).unwrap() {
        let (g, lines) = g.unwrap();
        let GroupLines::Lines(lines) = lines else {
            panic!("{id}: oversized entry has no lines");
        };
        for line_number in lines {
            set.insert(lanternfish_core::Hit {
                repo: g.repo.clone(),
                ref_name: g.ref_name.clone(),
                path: g.path.clone(),
                line_number,
                line_text: None,
            });
        }
    }
    set
}

fn run_one(cfg: &RunConfig, engine: Box<dyn Engine>) -> EngineReport {
    let mut out = runner::run_with(cfg, vec![engine]).unwrap();
    assert_eq!(out.reports.len(), 1);
    out.reports.remove(0)
}

fn failing(r: &EngineReport, mode: &str) -> Vec<String> {
    r.queries
        .iter()
        .filter(|q| {
            let o = if mode == "exhaustive" {
                &q.exhaustive
            } else {
                &q.topk
            };
            o.as_ref().is_some_and(|o| o.status != Status::Pass)
        })
        .map(|q| q.id.clone())
        .collect()
}

#[test]
fn faithful_stub_passes_and_reports_are_written() {
    let dir = tempfile::tempdir().unwrap();
    let cfg = RunConfig::new(fixture_data(dir.path()), "fixtures").unwrap();
    let mut out = runner::run_with(&cfg, vec![Box::new(StubEngine::golden().unwrap())]).unwrap();
    let r = out.reports.remove(0);
    assert!(r.pass, "{:?}", failing(&r, "exhaustive"));
    assert_eq!(r.totals.exhaustive.queries, 28);
    assert_eq!(r.totals.topk.queries, 28);
    assert_eq!(r.false_negatives(), 0);
    assert_eq!(r.label, lanternfish_harness::NON_GATING_LABEL);
    assert_eq!(
        r.totals.exhaustive.latency.label,
        lanternfish_harness::NON_GATING_LABEL
    );

    let reports = cfg.data.reports();
    let json = reports.join("bench-fixtures-stub.json");
    let md = reports.join("bench-fixtures-stub.md");
    assert!(out.written.contains(&json) && out.written.contains(&md));
    let back: EngineReport =
        serde_json::from_str(&std::fs::read_to_string(&json).unwrap()).unwrap();
    assert!(back.pass);
    let text = std::fs::read_to_string(&md).unwrap();
    assert!(text.contains(lanternfish_harness::NON_GATING_LABEL));
    assert!(text.contains("PASS"));
}

#[test]
fn injected_faults_are_caught() {
    let dir = tempfile::tempdir().unwrap();
    let cfg = RunConfig::new(fixture_data(dir.path()), "fixtures").unwrap();

    // A dropped hit is a false negative in both modes.
    let r = run_one(
        &cfg,
        Box::new(StubEngine::new(golden_truth(), Fault::DropOneHit)),
    );
    assert!(!r.pass);
    assert!(r.totals.exhaustive.false_negatives > 0);
    assert!(failing(&r, "exhaustive").contains(&"G13".to_string()));
    // Zero-hit queries have nothing to drop.
    assert!(!failing(&r, "exhaustive").contains(&"G02".to_string()));

    // A phantom hit fails every query (it is never in the truth).
    let r = run_one(
        &cfg,
        Box::new(StubEngine::new(golden_truth(), Fault::AddOneHit)),
    );
    assert_eq!(failing(&r, "exhaustive").len(), 28);
    assert_eq!(r.false_negatives(), 0);

    // Claiming completeness after a k cut is caught on G25 (k = 2).
    let r = run_one(
        &cfg,
        Box::new(StubEngine::new(golden_truth(), Fault::LieAboutCompleteness)),
    );
    assert!(failing(&r, "exhaustive").is_empty());
    assert!(failing(&r, "topk").contains(&"G25".to_string()));

    // Budget-truncated answers are failures.
    let r = run_one(
        &cfg,
        Box::new(StubEngine::new(golden_truth(), Fault::Budget)),
    );
    assert_eq!(failing(&r, "exhaustive").len(), 28);
    assert_eq!(failing(&r, "topk").len(), 28);
}

/// An adapter error fails the run but is never folded into the false
/// negatives (Zoekt's multi-GB response errors once made up 96% of its
/// "FN" totals).
#[test]
fn adapter_errors_are_counted_apart_from_false_negatives() {
    let dir = tempfile::tempdir().unwrap();
    let cfg = RunConfig::new(fixture_data(dir.path()), "fixtures").unwrap();
    let r = run_one(
        &cfg,
        Box::new(StubEngine::new(golden_truth(), Fault::Error)),
    );
    assert!(!r.pass);
    assert_eq!(r.false_negatives(), 0);
    assert_eq!(r.errors(), 2 * r.queries.len());
    let o = r.queries[0].exhaustive.as_ref().unwrap();
    assert_eq!(o.status, lanternfish_harness::runner::Status::Error);
    assert_eq!(o.false_negatives, 0);
    let truth = golden_truth();
    assert_eq!(o.truth_hits, truth[&r.queries[0].id].len());
    let md = lanternfish_harness::report::markdown(&r);
    assert!(md.contains("- Errors: **"), "{md}");
}

#[test]
fn null_engine_fails_with_false_negatives() {
    let dir = tempfile::tempdir().unwrap();
    let cfg = RunConfig::new(fixture_data(dir.path()), "fixtures").unwrap();
    let r = run_one(&cfg, Box::new(lanternfish_core::NullEngine));
    assert!(!r.pass);
    // Exactly the zero-hit cases pass.
    let zero: Vec<String> = lanternfish_core::fixtures::golden()
        .unwrap()
        .into_iter()
        .filter(|c| c.expected.is_empty())
        .map(|c| c.query.id)
        .collect();
    assert_eq!(r.totals.exhaustive.pass, zero.len());
    let total: usize = golden_truth().values().map(HitSet::len).sum();
    assert_eq!(r.totals.exhaustive.false_negatives, total);
}

#[test]
fn class_filter_and_single_mode() {
    let dir = tempfile::tempdir().unwrap();
    let mut cfg = RunConfig::new(fixture_data(dir.path()), "fixtures").unwrap();
    cfg.classes = Some(vec![lanternfish_core::QueryClass::C4]);
    cfg.topk = false;
    let r = run_one(&cfg, Box::new(StubEngine::golden().unwrap()));
    assert!(r.pass);
    assert_eq!(r.totals.exhaustive.queries, 3);
    assert_eq!(r.totals.topk.queries, 0);
    assert!(r.queries.iter().all(|q| q.topk.is_none()));
}

#[test]
fn lanternfish_spike_passes_golden_through_make_engine() {
    let dir = tempfile::tempdir().unwrap();
    let cfg = RunConfig::new(fixture_data(dir.path()), "fixtures").unwrap();
    let r = run_one(
        &cfg,
        lanternfish_harness::make_engine("lanternfish").unwrap(),
    );
    assert_eq!(r.engine, "lanternfish");
    assert!(r.index_error.is_none(), "{:?}", r.index_error);
    assert!(r.pass, "exhaustive: {:?}", failing(&r, "exhaustive"));
    assert!(r.pass, "topk: {:?}", failing(&r, "topk"));
    assert_eq!(r.totals.exhaustive.queries, 28);
    assert_eq!(r.totals.topk.queries, 28);
}

/// An engine whose index always fails.
#[derive(Debug)]
struct BrokenIndex;

impl lanternfish_core::Engine for BrokenIndex {
    fn name(&self) -> &str {
        "broken"
    }
    fn index(
        &mut self,
        _: &lanternfish_core::Manifest,
        _: &std::path::Path,
    ) -> anyhow::Result<lanternfish_core::IndexStats> {
        anyhow::bail!("deliberately broken index")
    }
    fn open(&mut self, _: &lanternfish_core::Manifest, _: &std::path::Path) -> anyhow::Result<()> {
        anyhow::bail!("deliberately broken open")
    }
    fn search(
        &self,
        _: &lanternfish_core::Query,
        _: &lanternfish_core::SearchOpts,
    ) -> anyhow::Result<lanternfish_core::SearchResult> {
        anyhow::bail!("search before index")
    }
}

#[test]
fn index_errors_are_reported_not_fatal() {
    let dir = tempfile::tempdir().unwrap();
    let cfg = RunConfig::new(fixture_data(dir.path()), "fixtures").unwrap();
    let r = run_one(&cfg, Box::new(BrokenIndex));
    assert!(!r.pass);
    let e = r.index_error.as_deref().unwrap();
    assert!(e.contains("deliberately broken index"), "{e}");
}

fn rg_present() -> bool {
    let ok = lanternfish_harness::rg_direct::rg_binary().is_file();
    if !ok {
        eprintln!("skipping: ripgrep not installed");
    }
    ok
}

#[test]
fn rg_direct_reproduces_golden_exactly() {
    if !rg_present() {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let cfg = RunConfig::new(fixture_data(dir.path()), "fixtures").unwrap();
    let r = run_one(&cfg, lanternfish_harness::make_engine("rg-direct").unwrap());
    assert!(
        r.pass,
        "exh {:?} topk {:?}",
        failing(&r, "exhaustive"),
        failing(&r, "topk")
    );
    let ix = r.index.as_ref().unwrap();
    assert_eq!(ix.occurrences, 62);
    assert_eq!(ix.unique_blobs, 22);
}

#[test]
fn rg_direct_as_oracle_matches_golden_and_caches_truth() {
    if !rg_present() {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let mut cfg = RunConfig::new(fixture_data(dir.path()), "fixtures").unwrap();
    cfg.oracle = OracleChoice::Engine("rg-direct".into());
    let r = run_one(&cfg, Box::new(StubEngine::golden().unwrap()));
    assert_eq!(r.truth_source, "rg-direct");
    assert!(
        r.pass,
        "rg-direct truth differs from golden: {:?}",
        failing(&r, "exhaustive")
    );

    let truth_dir = cfg.data.truth_dir("fixtures", "golden", "rg-direct");
    assert!(truth_dir.join("G13.meta.json").is_file());
    assert_eq!(read_truth(&truth_dir, "G13"), golden_truth()["G13"]);

    // A second run reads the cache; remove the oracle index to prove it.
    std::fs::remove_dir_all(cfg.data.index_dir("rg-direct", "fixtures")).unwrap();
    let r = run_one(&cfg, Box::new(StubEngine::golden().unwrap()));
    assert!(r.pass);
    assert!(!cfg.data.index_dir("rg-direct", "fixtures").exists());
}

#[test]
fn reuse_index_reopens_rg_direct() {
    if !rg_present() {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let mut cfg = RunConfig::new(fixture_data(dir.path()), "fixtures").unwrap();
    let r = run_one(&cfg, lanternfish_harness::make_engine("rg-direct").unwrap());
    assert!(r.pass);
    cfg.reuse_index = true;
    let r = run_one(&cfg, lanternfish_harness::make_engine("rg-direct").unwrap());
    assert!(r.pass);
    assert_eq!(r.index.unwrap().extra.get("reused"), Some(&true.into()));
}

#[test]
fn golden_queries_require_fixtures_tier() {
    let dir = tempfile::tempdir().unwrap();
    let cfg = RunConfig::new(DataLayout::new(dir.path()), "t0").unwrap();
    assert_eq!(cfg.tier, "T0");
    assert!(runner::load_queries(&cfg).is_err());
    assert!(runner::canonical_tier("t9").is_err());
    assert_eq!(runner::canonical_tier("t2-FAIR").unwrap(), "T2-fair");
}

/// A repeated id (exactly, or ignoring case) must stop the run: truth is
/// keyed by id, so the second query's truth would replace the first's and
/// the null engine would "pass" a query that has real hits.
#[test]
fn duplicate_query_ids_are_refused_before_any_judging() {
    let dir = tempfile::tempdir().unwrap();
    let mut cfg = RunConfig::new(fixture_data(dir.path()), "fixtures").unwrap();
    let golden: Vec<_> = lanternfish_core::fixtures::golden()
        .unwrap()
        .into_iter()
        .map(|c| c.query)
        .collect();
    let qfile = dir.path().join("dup.jsonl");
    for dup_id in ["G01", "g01"] {
        let mut second = golden[1].clone();
        second.id = dup_id.into();
        lanternfish_core::query::write_queries_jsonl(&qfile, &[golden[0].clone(), second]).unwrap();
        cfg.queries = runner::QuerySource::File(qfile.clone());
        let err = format!("{:#}", runner::load_queries(&cfg).unwrap_err());
        assert!(err.contains("dup.jsonl:2: duplicate query id"), "{err}");
        assert!(err.contains("same as line 1 (\"G01\")"), "{err}");
        assert!(runner::run_with(&cfg, vec![Box::new(lanternfish_core::NullEngine)]).is_err());
    }
    // Distinct ids still load.
    lanternfish_core::query::write_queries_jsonl(&qfile, &golden[..2]).unwrap();
    assert_eq!(runner::load_queries(&cfg).unwrap().len(), 2);
}

/// `--queries-file` goes through the dialect validator: patterns core
/// accepts but RE2 or grep cannot run fail before any work starts.
#[test]
fn queries_file_is_dialect_checked() {
    let dir = tempfile::tempdir().unwrap();
    let mut cfg = RunConfig::new(fixture_data(dir.path()), "fixtures").unwrap();
    let base = lanternfish_core::fixtures::golden().unwrap()[0]
        .query
        .clone();
    let qfile = dir.path().join("dialect.jsonl");
    cfg.queries = runner::QuerySource::File(qfile.clone());
    for (pattern, why) in [
        ("q{499999}", "size limit"),
        ("q{1001}", "repetition count above 1000"),
        (r"\<foo", "Rust-only"),
        ("[a-z&&[^x]]oo", "class set operations"),
    ] {
        let q = lanternfish_core::Query {
            id: "D1".into(),
            pattern: pattern.into(),
            is_regex: true,
            ..base.clone()
        };
        lanternfish_core::query::write_queries_jsonl(&qfile, &[q]).unwrap();
        let err = format!("{:#}", runner::load_queries(&cfg).unwrap_err());
        assert!(
            err.contains("dialect error") && err.contains(why),
            "{pattern}: {err}"
        );
    }
    let ok = lanternfish_core::Query {
        id: "D1".into(),
        pattern: "fo+".into(),
        is_regex: true,
        ..base
    };
    lanternfish_core::query::write_queries_jsonl(&qfile, &[ok]).unwrap();
    assert_eq!(runner::load_queries(&cfg).unwrap().len(), 1);
}

#[test]
fn truth_cache_recomputes_when_a_query_changes_under_the_same_id() {
    if !rg_present() {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let mut cfg = RunConfig::new(fixture_data(dir.path()), "fixtures").unwrap();
    let mut g13 = lanternfish_core::fixtures::golden()
        .unwrap()
        .into_iter()
        .find(|c| c.query.id == "G13")
        .unwrap()
        .query;
    let qfile = dir.path().join("one.jsonl");
    lanternfish_core::query::write_queries_jsonl(&qfile, std::slice::from_ref(&g13)).unwrap();
    cfg.queries = runner::QuerySource::File(qfile.clone());
    cfg.oracle = OracleChoice::Engine("rg-direct".into());
    // The stub always answers G13 with the golden G13 truth.
    let r = run_one(&cfg, Box::new(StubEngine::golden().unwrap()));
    assert!(r.pass);

    // Same id, different pattern: the cached truth must not be reused.
    g13.pattern = "::new(".into();
    lanternfish_core::query::write_queries_jsonl(&qfile, std::slice::from_ref(&g13)).unwrap();
    let r = run_one(&cfg, Box::new(StubEngine::golden().unwrap()));
    assert!(!r.pass, "stale truth was reused for a changed query");
    let truth = read_truth(&cfg.data.truth_dir("fixtures", "one", "rg-direct"), "G13");
    assert_eq!(truth, golden_truth()["G14"]);
}

#[test]
fn auto_oracle_falls_back_only_when_rg_cannot_index() {
    if !rg_present() {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let mut cfg = RunConfig::new(fixture_data(dir.path()), "fixtures").unwrap();
    let golden: Vec<_> = lanternfish_core::fixtures::golden()
        .unwrap()
        .into_iter()
        .map(|c| c.query)
        .collect();
    let qfile = dir.path().join("all.jsonl");
    lanternfish_core::query::write_queries_jsonl(&qfile, &golden).unwrap();
    cfg.queries = runner::QuerySource::File(qfile);
    let r = run_one(&cfg, Box::new(StubEngine::golden().unwrap()));
    // Auto truth for a non-golden set is the oracle crate's RgOracle, with
    // no fallback and no notes.
    assert_eq!(r.truth_source, "rg");
    assert!(r.truth_notes.is_empty(), "{:?}", r.truth_notes);
    assert!(r.pass);
}

#[test]
fn oracle_crate_engines_serve_as_harness_truth() {
    let dir = tempfile::tempdir().unwrap();
    let mut cfg = RunConfig::new(fixture_data(dir.path()), "fixtures").unwrap();
    let golden: Vec<_> = lanternfish_core::fixtures::golden()
        .unwrap()
        .into_iter()
        .map(|c| c.query)
        .collect();
    let qfile = dir.path().join("all.jsonl");
    lanternfish_core::query::write_queries_jsonl(&qfile, &golden).unwrap();
    cfg.queries = runner::QuerySource::File(qfile);
    // The stub replays golden.json, so it passes only if the oracle's truth
    // equals golden for every case.
    for oracle in ["rg", "grep"] {
        cfg.oracle = OracleChoice::Engine(oracle.into());
        let r = run_one(&cfg, Box::new(StubEngine::golden().unwrap()));
        assert_eq!(r.truth_source, oracle);
        assert!(r.pass, "{oracle}: {:?}", failing(&r, "exhaustive"));
    }
}

/// `--reuse-index` must never answer from an index built for another
/// manifest: every engine that persists an index refuses to `open` it for
/// a different manifest. `null` (indexes nothing) and `stub` (replays
/// golden truth whatever the manifest) hold no corpus state and are exempt.
#[test]
fn open_refuses_an_index_built_for_another_manifest() {
    let dir = tempfile::tempdir().unwrap();
    let data = fixture_data(dir.path());
    let a = lanternfish_core::Manifest::load(data.fixtures_manifest()).unwrap();
    let mut b = a.clone();
    let repo = b.repos.iter_mut().find(|r| r.refs.len() > 1).unwrap();
    repo.refs.pop();
    let mut checked = Vec::new();
    for &name in lanternfish_harness::engine_names() {
        match name {
            "null" | "stub" => continue,
            "zoekt" if !lanternfish_harness::zoekt::zoekt_available() => continue,
            "rg" | "rg-direct" if !rg_present() => continue,
            _ => {}
        }
        let index_dir = dir.path().join("indexes").join(name);
        std::fs::create_dir_all(&index_dir).unwrap();
        let mut e = lanternfish_harness::make_engine(name).unwrap();
        e.index(&a, &index_dir).unwrap();
        drop(e);
        let mut e = lanternfish_harness::make_engine(name).unwrap();
        assert!(
            e.open(&b, &index_dir).is_err(),
            "{name} opened an index built for another manifest"
        );
        let mut e = lanternfish_harness::make_engine(name).unwrap();
        e.open(&a, &index_dir)
            .unwrap_or_else(|err| panic!("{name} cannot reopen its own index: {err:#}"));
        checked.push(name);
    }
    assert!(checked.contains(&"lanternfish"), "{checked:?}");
}

/// Oracle agreement runs on every run: on fixtures, grep and git grep
/// agree with the golden truth, and a truth with one line removed (or one
/// added) is CRITICAL.
#[test]
fn oracle_agreement_checks_truth_and_flags_disagreement() {
    use lanternfish_harness::agreement::{AgreementConfig, Verdict, run_agreement};
    use lanternfish_harness::runner::Truth;
    let dir = tempfile::tempdir().unwrap();
    let mut cfg = RunConfig::new(fixture_data(dir.path()), "fixtures").unwrap();
    cfg.agreement = AgreementConfig {
        per_class: usize::MAX,
        git_grep_pairs: usize::MAX,
        ..AgreementConfig::default()
    };
    let out = runner::run_with(&cfg, vec![Box::new(StubEngine::golden().unwrap())]).unwrap();
    let a = out.agreement.expect("agreement ran");
    assert_eq!(
        a.critical,
        0,
        "{:#?}",
        a.checks
            .iter()
            .filter(|c| c.verdict != Verdict::Agree)
            .collect::<Vec<_>>()
    );
    assert_eq!(a.inconclusive, 0);
    assert!(a.checks.iter().any(|c| c.against == "grep"));
    assert!(a.checks.iter().filter(|c| c.against == "git-grep").count() > 100);
    assert!(
        out.written
            .iter()
            .any(|p| p.ends_with("agreement-fixtures.md"))
    );

    let manifest = runner::load_manifest(&cfg).unwrap();
    let queries = runner::load_queries(&cfg).unwrap();
    let mut sets = golden_truth();
    let (victim, _) = sets.iter().find(|(_, s)| s.len() > 1).unwrap();
    let victim = victim.clone();
    let kept: HitSet = sets[&victim].iter().skip(1).collect();
    sets.insert(victim.clone(), kept);
    let bad = Truth::in_memory("golden", sets);
    let a = run_agreement(&cfg, &manifest, &queries, &bad).unwrap();
    assert!(a.critical >= 2, "grep and git grep must both disagree");
    assert!(
        a.checks
            .iter()
            .filter(|c| c.verdict == Verdict::Critical)
            .all(|c| c.query_id == victim && c.extra >= 1)
    );
}

/// Truth over `--max-truth-hits` is stored as per-group counts and digests
/// only, flagged oversized and reported in its own row; a faithful engine
/// still passes both modes, and dropped or added hits still fail them.
#[test]
fn oversized_truth_is_judged_by_count_and_digest() {
    if !rg_present() {
        return;
    }
    use lanternfish_harness::stub::Fault;
    use lanternfish_oracle::truth::{TruthKind, read_meta};
    let dir = tempfile::tempdir().unwrap();
    let mut cfg = RunConfig::new(fixture_data(dir.path()), "fixtures").unwrap();
    cfg.oracle = OracleChoice::Engine("rg".into());
    cfg.max_truth_hits = 9;
    // Every agreement check, including git grep per ref against truth
    // groups known only by count and digest.
    cfg.agreement.per_class = usize::MAX;
    cfg.agreement.git_grep_pairs = usize::MAX;
    let mut out = runner::run_with(&cfg, vec![Box::new(StubEngine::golden().unwrap())]).unwrap();
    let a = out.agreement.take().unwrap();
    assert_eq!((a.critical, a.inconclusive), (0, 0), "{:#?}", a.checks);
    assert!(
        a.checks
            .iter()
            .any(|c| c.query_id == "G25" && c.against == "git-grep")
    );
    // The grep agreement store hard-links the rg truth store's blobs.
    {
        use std::os::unix::fs::MetadataExt;
        let rg_store = cfg.data.index_dir("rg", "fixtures").join("blobs");
        let grep_store = cfg.data.index_dir("grep", "fixtures").join("blobs");
        let mut linked = 0;
        for e in walk_files(&grep_store) {
            let twin = rg_store.join(e.strip_prefix(&grep_store).unwrap());
            assert_eq!(std::fs::read(&e).unwrap(), std::fs::read(&twin).unwrap());
            linked += usize::from(
                std::fs::metadata(&e).unwrap().ino() == std::fs::metadata(&twin).unwrap().ino(),
            );
        }
        assert!(linked > 10, "{linked} linked blobs");
    }
    let r = out.reports.remove(0);
    assert!(r.pass, "{:?}", failing(&r, "exhaustive"));
    let over: Vec<_> = r
        .queries
        .iter()
        .filter(|q| q.exhaustive.as_ref().unwrap().oversized)
        .map(|q| q.id.as_str())
        .collect();
    // G14 (10), G21 (62), G25 (62) have more than 9 hits; G13 has 9.
    assert_eq!(over, ["G14", "G21", "G25"]);
    assert_eq!(r.oversized.exhaustive.queries, 3);
    assert_eq!(r.oversized.topk.queries, 3);
    assert_eq!(r.oversized.exhaustive.pass, 3);
    assert_eq!(r.max_truth_hits, 9);
    let dir_rg = cfg.data.truth_dir("fixtures", "golden", "rg");
    assert_eq!(
        read_meta(&dir_rg.join("G21.meta.json")).unwrap().kind,
        TruthKind::GroupDigests
    );
    assert_eq!(
        read_meta(&dir_rg.join("G13.meta.json")).unwrap().kind,
        TruthKind::Lines
    );
    let md = std::fs::read_to_string(cfg.data.reports().join("bench-fixtures-stub.md")).unwrap();
    assert!(md.contains("**oversized** (> 9 truth hits"), "{md}");

    for fault in [Fault::DropOneHit, Fault::AddOneHit] {
        let r = run_one(&cfg, Box::new(StubEngine::new(golden_truth(), fault)));
        assert!(!r.pass);
        for id in ["G14", "G21", "G25"] {
            let q = r.queries.iter().find(|q| q.id == id).unwrap();
            let e = q.exhaustive.as_ref().unwrap();
            assert_eq!(e.status, Status::Fail, "{fault:?} {id} exhaustive");
            assert!(e.oversized, "{fault:?} {id}");
            if fault == Fault::DropOneHit {
                // A line missing from a group known only by its digest.
                assert!(e.lower_bound, "{id}");
                assert!(!e.sample_groups_differ.is_empty(), "{id}");
                assert!(e.false_negatives >= 1, "{id}");
            } else {
                assert!(e.extra >= 1, "{id}");
            }
        }
        assert_eq!(r.oversized.exhaustive.fail, 3, "{fault:?}");
        // (Top-k against group digests is covered by the judge's unit
        // tests: this stub only damages the last group, which top-k omits.)
    }
}

/// The cache key covers provenance: an entry whose key differs (another
/// tool version, oracle code or skip rules) is recomputed, and format-1
/// files are removed.
#[test]
fn truth_cache_is_keyed_on_provenance() {
    if !rg_present() {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let mut cfg = RunConfig::new(fixture_data(dir.path()), "fixtures").unwrap();
    cfg.oracle = OracleChoice::Engine("rg".into());
    let tdir = cfg.data.truth_dir("fixtures", "golden", "rg");
    std::fs::create_dir_all(&tdir).unwrap();
    std::fs::write(tdir.join("G13.jsonl"), "{}\n").unwrap();
    std::fs::write(tdir.join("_manifest.json"), "{}").unwrap();
    assert!(run_one(&cfg, Box::new(StubEngine::golden().unwrap())).pass);
    assert!(!tdir.join("G13.jsonl").exists());
    assert!(!tdir.join("_manifest.json").exists());

    // Pretend G13 was computed by another rg: its key no longer matches.
    let meta_path = tdir.join("G13.meta.json");
    let mut meta = lanternfish_oracle::truth::read_meta(&meta_path).unwrap();
    let key = meta.cache_key.clone();
    meta.cache_key = "0".repeat(64);
    meta.provenance
        .tools
        .insert("rg".into(), "/opt/homebrew/bin/rg: ripgrep 0.0.1".into());
    std::fs::write(&meta_path, serde_json::to_string(&meta).unwrap()).unwrap();
    let g14 = std::fs::metadata(tdir.join("G14.meta.json"))
        .unwrap()
        .modified()
        .unwrap();
    assert!(run_one(&cfg, Box::new(StubEngine::golden().unwrap())).pass);
    let meta = lanternfish_oracle::truth::read_meta(&meta_path).unwrap();
    assert_eq!(meta.cache_key, key, "G13 was not recomputed");
    // G14's entry was reused untouched.
    assert_eq!(
        std::fs::metadata(tdir.join("G14.meta.json"))
            .unwrap()
            .modified()
            .unwrap(),
        g14
    );
}

/// `--sample-per-class N --sample-topk M --seed S`: a deterministic
/// stratified sample, with top-k on a nested subset; truth is computed for
/// the sample only.
#[test]
fn sampling_is_stratified_nested_and_bounds_truth() {
    if !rg_present() {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let mut cfg = RunConfig::new(fixture_data(dir.path()), "fixtures").unwrap();
    cfg.oracle = OracleChoice::Engine("rg".into());
    cfg.sample = lanternfish_harness::sample::Sampling {
        per_class: Some(2),
        topk: Some(1),
        seed: 3,
    };
    let r = run_one(&cfg, Box::new(StubEngine::golden().unwrap()));
    assert!(r.pass);
    // Golden has 10 classes; C2, C3, C7 and C9 have one query each.
    let mut per_class: BTreeMap<_, usize> = BTreeMap::new();
    for q in &r.queries {
        *per_class.entry(q.class).or_default() += 1;
        assert!(q.exhaustive.is_some());
    }
    assert!(per_class.values().all(|&n| n <= 2), "{per_class:?}");
    assert_eq!(per_class.len(), 10);
    let topk = r.queries.iter().filter(|q| q.topk.is_some()).count();
    assert_eq!(topk, 10, "one top-k query per class");
    let truth_files = std::fs::read_dir(cfg.data.truth_dir("fixtures", "golden", "rg"))
        .unwrap()
        .filter(|e| {
            e.as_ref()
                .unwrap()
                .file_name()
                .to_string_lossy()
                .ends_with(".meta.json")
        })
        .count();
    assert_eq!(truth_files, r.queries.len());
    // Same seed, same sample.
    let again = run_one(&cfg, Box::new(StubEngine::golden().unwrap()));
    let ids = |r: &EngineReport| r.queries.iter().map(|q| q.id.clone()).collect::<Vec<_>>();
    assert_eq!(ids(&r), ids(&again));
}

/// The disk guard stops a run before any work, naming the flag.
#[test]
fn disk_guard_stops_a_run_cleanly() {
    let dir = tempfile::tempdir().unwrap();
    let mut cfg = RunConfig::new(fixture_data(dir.path()), "fixtures").unwrap();
    cfg.guard.min_free_gb = 1e12;
    let e = runner::run_with(&cfg, vec![Box::new(StubEngine::golden().unwrap())]).unwrap_err();
    assert!(format!("{e:#}").contains("--min-free-gb"), "{e:#}");
    let mut cfg = RunConfig::new(fixture_data(dir.path()), "fixtures").unwrap();
    let t = cfg.data.root().join("truth/x");
    std::fs::create_dir_all(&t).unwrap();
    std::fs::write(t.join("big"), vec![0u8; 10_000]).unwrap();
    cfg.guard.max_truth_cache_gb = 1e-6;
    let e = runner::run_with(&cfg, vec![Box::new(StubEngine::golden().unwrap())]).unwrap_err();
    assert!(format!("{e:#}").contains("--max-truth-cache-gb"), "{e:#}");
}

/// Inconclusive checks never pass as agreement: with a zero per-check
/// timeout every second-oracle and git grep check is killed, the report
/// shows a 100% inconclusive rate per class, and the run stops before any
/// engine is judged. Lowering the thresholds to zero lets it proceed.
#[test]
fn inconclusive_agreement_blocks_the_run() {
    use lanternfish_harness::agreement::AgreementConfig;
    let dir = tempfile::tempdir().unwrap();
    let mut cfg = RunConfig::new(fixture_data(dir.path()), "fixtures").unwrap();
    cfg.agreement = AgreementConfig {
        timeout_secs: 0,
        ..AgreementConfig::default()
    };
    let e = runner::run_with(&cfg, vec![Box::new(StubEngine::golden().unwrap())]).unwrap_err();
    let msg = format!("{e:#}");
    assert!(msg.contains("oracle agreement inconclusive"), "{msg}");
    assert!(msg.contains("--agree-min-conclusive-pct 90"), "{msg}");
    let md = std::fs::read_to_string(cfg.data.reports().join("agreement-fixtures.md")).unwrap();
    assert!(md.contains("INCONCLUSIVE"), "{md}");
    assert!(md.contains("| C1 |"), "{md}");
    assert!(md.contains("| inconclusive rate |"), "{md}");
    assert!(!cfg.data.reports().join("bench-fixtures-stub.json").exists());

    cfg.agreement.min_conclusive_pct = 0;
    cfg.agreement.min_conclusive_per_class = 0;
    cfg.agreement.min_nonempty_pct = 0;
    let out = runner::run_with(&cfg, vec![Box::new(StubEngine::golden().unwrap())]).unwrap();
    let a = out.agreement.unwrap();
    assert_eq!(a.critical, 0);
    // The second oracle checks its deadline before every tool run, so each
    // of its checks is inconclusive (git grep may rarely beat the kill).
    let grep: Vec<_> = a.checks.iter().filter(|c| c.against == "grep").collect();
    assert!(!grep.is_empty());
    for c in grep {
        assert_eq!(
            c.verdict,
            lanternfish_harness::agreement::Verdict::Inconclusive
        );
        assert!(
            c.detail.as_deref().unwrap().contains("agreement timeout"),
            "{c:?}"
        );
    }
    assert!(a.per_class.values().all(|c| c.inconclusive_rate > 0.0));
    assert!(out.reports[0].pass);
}

/// A second run on the same data root must not rebuild an index (or fill a
/// truth cache) that another run holds (p0-mac open issue #11): it fails
/// with the holder named, and runs once the lease is released.
#[test]
fn a_leased_index_dir_refuses_a_second_writer() {
    let dir = tempfile::tempdir().unwrap();
    let cfg = RunConfig::new(fixture_data(dir.path()), "fixtures").unwrap();
    let stub = StubEngine::golden().unwrap();
    let index_dir = cfg.data.index_dir(stub.name(), "fixtures");
    let held = lanternfish_core::Lease::exclusive(&index_dir, "another bench").unwrap();
    let err = runner::run_with(&cfg, vec![Box::new(stub)]).unwrap_err();
    let msg = format!("{err:#}");
    assert!(msg.contains("leased by another process"), "{msg}");
    assert!(msg.contains("another bench"), "{msg}");
    drop(held);
    let r = run_one(&cfg, Box::new(StubEngine::golden().unwrap()));
    assert!(r.pass);
}

#[test]
fn a_leased_truth_cache_refuses_a_second_writer() {
    if !rg_present() {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let mut cfg = RunConfig::new(fixture_data(dir.path()), "fixtures").unwrap();
    cfg.oracle = OracleChoice::Engine("rg-direct".into());
    let truth_dir = cfg.data.truth_dir("fixtures", "golden", "rg-direct");
    let held = lanternfish_core::Lease::exclusive(&truth_dir, "another truth run").unwrap();
    let err = runner::run_with(&cfg, vec![Box::new(StubEngine::golden().unwrap())]).unwrap_err();
    assert!(format!("{err:#}").contains("another truth run"), "{err:#}");
    drop(held);
    assert!(run_one(&cfg, Box::new(StubEngine::golden().unwrap())).pass);
}

/// A faithful engine whose stream breaks the canonical-order contract (it
/// reverses the groups). Every line it streams is correct, so a judge that
/// trusted the order could pass it; the run must instead report errors.
#[derive(Debug)]
struct Reversed(StubEngine);

impl lanternfish_core::Engine for Reversed {
    fn name(&self) -> &str {
        "reversed"
    }
    fn index(
        &mut self,
        m: &lanternfish_core::Manifest,
        d: &std::path::Path,
    ) -> anyhow::Result<lanternfish_core::IndexStats> {
        self.0.index(m, d)
    }
    fn search(
        &self,
        q: &lanternfish_core::Query,
        o: &lanternfish_core::SearchOpts,
    ) -> anyhow::Result<lanternfish_core::SearchResult> {
        self.0.search(q, o)
    }
    fn search_stream(
        &self,
        q: &lanternfish_core::Query,
        o: &lanternfish_core::SearchOpts,
        sink: &mut dyn lanternfish_core::HitSink,
    ) -> anyhow::Result<lanternfish_core::SearchResult> {
        let mut r = self.0.search(q, o)?;
        let mut groups: BTreeMap<(String, String, String), Vec<u64>> = BTreeMap::new();
        for h in std::mem::take(&mut r.hits) {
            groups
                .entry((h.repo, h.ref_name, h.path))
                .or_default()
                .push(h.line_number);
        }
        for ((repo, rf, path), mut lines) in groups.into_iter().rev() {
            lines.sort_unstable();
            lines.dedup();
            sink.group(&repo, &rf, &path, &lines)?;
        }
        Ok(r)
    }
}

#[test]
fn out_of_order_streams_are_errors_not_passes() {
    let dir = tempfile::tempdir().unwrap();
    let cfg = RunConfig::new(fixture_data(dir.path()), "fixtures").unwrap();
    let r = run_one(&cfg, Box::new(Reversed(StubEngine::golden().unwrap())));
    assert!(!r.pass);
    let multi: Vec<_> = golden_truth()
        .into_iter()
        .filter(|(_, t)| {
            let g: std::collections::BTreeSet<_> =
                t.keys().map(|k| (&k.repo, &k.ref_name, &k.path)).collect();
            g.len() > 1
        })
        .map(|(id, _)| id)
        .collect();
    assert!(!multi.is_empty());
    for q in &r.queries {
        let o = q.exhaustive.as_ref().unwrap();
        if multi.contains(&q.id) {
            assert_eq!(o.status, Status::Error, "{}: {:?}", q.id, o.detail);
            assert!(
                o.detail
                    .as_deref()
                    .unwrap_or("")
                    .contains("canonical order"),
                "{:?}",
                o.detail
            );
        } else {
            assert_eq!(o.status, Status::Pass, "{}: {:?}", q.id, o.detail);
        }
    }
}

fn walk_files(dir: &Path) -> Vec<std::path::PathBuf> {
    let mut out = Vec::new();
    for e in std::fs::read_dir(dir).unwrap() {
        let p = e.unwrap().path();
        if p.is_dir() {
            out.extend(walk_files(&p));
        } else {
            out.push(p);
        }
    }
    out
}

/// Review M4: every engine the harness constructs runs under EVAL_RULES,
/// given explicitly, and an engine under any other rules is refused before
/// a run, since reports and truth are stamped with EVAL_RULES.
#[test]
fn evaluation_engines_run_under_the_rules_they_are_stamped_with() {
    use lanternfish_core::SkipRules;
    for name in ["rg", "grep", "rg-direct", "lanternfish"] {
        let e = lanternfish_harness::make_engine(name).unwrap();
        assert_eq!(
            e.content_rules(),
            Some(&lanternfish_harness::EVAL_RULES),
            "{name}"
        );
    }
    let two = SkipRules::with_max_content_bytes(2 << 20).unwrap();
    let dir = tempfile::tempdir().unwrap();
    let cfg = RunConfig::new(fixture_data(dir.path()), "fixtures").unwrap();
    for e in [
        Box::new(lanternfish_index::SpikeEngine::legacy_d2().with_rules(two.clone()))
            as Box<dyn Engine>,
        Box::new(lanternfish_oracle::RgOracle::legacy_d2().with_rules(two.clone())),
    ] {
        let name = e.name().to_owned();
        let err = runner::run_with(&cfg, vec![e]).unwrap_err();
        assert!(format!("{err:#}").contains("EVAL_RULES"), "{name}: {err:#}");
    }
}
