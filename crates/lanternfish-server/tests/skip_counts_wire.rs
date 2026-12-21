//! R114 stage B (audit S4): a path-less answer discloses the generation's
//! stored per-ref skip counts as path-only `skipped[]` entries, exactly,
//! on `search_code` and on `where_else` snippet and near (absence audit
//! A4), keeps `complete: true` (D2, D16) and drops the generic
//! `skipped_hint`. `non_utf8_path` is stored but not emitted as a count:
//! it is R107's shortfall, emitted (`complete: false`) only when such a
//! file's content matches, and the stored count gates that check. A
//! generation that records counts must never answer a match in such a
//! file with 0 rows, `complete: true` and no disclosure (R114 review
//! HIGH 1). A stored reason this binary does not know keeps the hint.
//!
//! The expected counts are the fixtures' walk under the index's own rules,
//! tallied per (repo, ref, wire reason); this tests the disclosure, not
//! the verdicts (`harness/tests/content_rules.rs` and core's `skip.rs`
//! tests pin those against hand-computed expectations).

#[path = "support/fixture_dir.rs"]
mod dirs;

use std::collections::BTreeMap;
use std::sync::{Arc, OnceLock};

use lanternfish_core::{Engine, Manifest, SkipReason, SkipRules, fixtures, walk_manifest};
use lanternfish_index::SpikeEngine;
use lanternfish_server::admission::{Budgets, CancelToken};
use lanternfish_server::clock::{Clock, ManualClock};
use lanternfish_server::core::{Core, CoreConfig};
use lanternfish_server::principal::Principal;
use lanternfish_server::search_code::{SearchCodeArgs, search_code};
use lanternfish_server::snapshot::{self, IndexSnapshot, SpikeSnapshot, StaticSource};
use lanternfish_server::tools;
use lanternfish_server::visibility::AllVisible;
use serde_json::{Value, json};

type Counts = BTreeMap<(String, String), BTreeMap<String, u64>>;

struct Fixture {
    manifest: Manifest,
    snap: Arc<dyn IndexSnapshot>,
}

fn fixture() -> &'static Fixture {
    static F: OnceLock<Fixture> = OnceLock::new();
    F.get_or_init(|| {
        let root = dirs::fixture_dir();
        let manifest = fixtures::build(&root.join("fixtures")).unwrap();
        let idx = root.join("idx");
        std::fs::create_dir_all(&idx).unwrap();
        SpikeEngine::legacy_d2().index(&manifest, &idx).unwrap();
        let snap = SpikeSnapshot::open(&manifest, &idx, 1).unwrap();
        Fixture {
            manifest,
            snap: Arc::new(snap),
        }
    })
}

fn core() -> Core {
    let clock = Arc::new(ManualClock::fixed());
    Core::with_config(
        Arc::new(StaticSource::new(fixture().snap.clone())),
        Arc::new(AllVisible::new(clock.now())),
        clock,
        CoreConfig {
            budgets: Budgets::default(),
            ..Default::default()
        },
    )
}

/// The wire name of a reason, written out (not `SkipReason::wire_name`).
fn wire(r: SkipReason) -> &'static str {
    match r {
        SkipReason::TooLarge => "file_too_large",
        SkipReason::Excluded => "excluded_by_config",
        other => other.as_str(),
    }
}

/// What the answers must disclose: every left-out occurrence of the walk,
/// per (repo, ref, reason), but `non_utf8_path` (R107's).
fn expected() -> &'static Counts {
    static E: OnceLock<Counts> = OnceLock::new();
    E.get_or_init(|| {
        let mut out = Counts::new();
        walk_manifest(&fixture().manifest, &SkipRules::LEGACY_D2, |item| {
            if let Some(r) = item.verdict.reason()
                && r != SkipReason::NonUtf8Path
            {
                *out.entry((item.occ.repo_id.clone(), item.occ.ref_name.clone()))
                    .or_default()
                    .entry(wire(r).to_owned())
                    .or_default() += 1;
            }
            Ok(())
        })
        .unwrap();
        out
    })
}

/// The answer's path-only entries, per (repo, ref, reason).
fn path_only(v: &Value) -> Counts {
    let mut d = Counts::new();
    for s in v["skipped"].as_array().unwrap_or_else(|| panic!("{v}")) {
        let reason = s["reason"].as_str().unwrap();
        // R107's shortfall (a match, not a count) and any other
        // non-path-only entry are not counts.
        if !lanternfish_server::meta::is_path_only(reason) {
            continue;
        }
        let key = (
            s["scope"]["repo"].as_str().unwrap().to_owned(),
            s["scope"]["ref"].as_str().unwrap().to_owned(),
        );
        assert!(s["scope"]["path"].is_null(), "a count names no path: {v}");
        let n = s["count"].as_u64().unwrap_or_else(|| panic!("{v}"));
        assert!(n > 0, "a zero count is omitted: {v}");
        let slot = d
            .entry(key)
            .or_default()
            .entry(reason.to_owned())
            .or_default();
        assert_eq!(*slot, 0, "one entry per (repo, ref, reason): {v}");
        *slot = n;
    }
    d
}

fn assert_counts(what: &str, v: &Value) {
    assert!(v.get("skipped_hint").is_none(), "{what}: {v}");
    let got = path_only(v);
    assert_eq!(&got, expected(), "{what}: {v}");
}

#[test]
fn the_fixtures_hold_every_path_only_class() {
    let reasons: std::collections::BTreeSet<&str> = expected()
        .values()
        .flat_map(|m| m.keys().map(String::as_str))
        .collect();
    for r in [
        "file_too_large",
        "binary",
        "lfs_pointer",
        "symlink",
        "submodule",
    ] {
        assert!(reasons.contains(r), "{r}: {reasons:?}");
    }
}

/// A path-less `search_code` lists every visible ref's stored counts,
/// whatever the query matched, and stays complete.
#[test]
fn path_less_search_reports_the_stored_counts() {
    let core = core();
    for q in ["TOO_LARGE_MARKER", "zzz_r114_no_such_token"] {
        let args: SearchCodeArgs = serde_json::from_value(json!({
            "query": q, "refs": ["refs/**"], "k": null,
        }))
        .unwrap();
        let v = serde_json::to_value(
            search_code(&core, &Principal::user("alice"), &args, CancelToken::new()).unwrap(),
        )
        .unwrap();
        assert_eq!(v["complete"], true, "{q}: {v}");
        assert_counts(q, &v);
    }
}

fn where_else(core: &Core, args: &Value) -> Value {
    match tools::call(
        core,
        &Principal::user("alice"),
        "where_else",
        args,
        CancelToken::new(),
    ) {
        Ok(o) => o.structured,
        Err(e) => panic!("{args}: {}", e.to_json()),
    }
}

/// Absence audit A4: a path-less `where_else` snippet answer discloses
/// the path-only files the content search did not read.
#[test]
fn where_else_snippet_reports_the_stored_counts() {
    let core = core();
    for m in ["TOO_LARGE_MARKER", "BINARY_MARKER"] {
        let v = where_else(
            &core,
            &json!({"target": {"snippet": m}, "refs": ["refs/**"], "k": 10000}),
        );
        assert_counts(m, &v);
    }
}

/// A4 for `near`: a near copy in a path-only file is not seen by the
/// content search, so the answer carries the same entries.
#[test]
fn where_else_near_reports_the_stored_counts() {
    let core = core();
    let v = where_else(
        &core,
        &json!({"target": {"file": {"repo": "fixtures/alpha", "path": "src/http_client.go"}},
                "mode": "near", "refs": ["refs/**"], "k": 10000}),
    );
    assert_counts("near", &v);
}

fn search(core: &Core, args: Value) -> Value {
    let args: SearchCodeArgs = serde_json::from_value(args).unwrap();
    serde_json::to_value(
        search_code(core, &Principal::user("alice"), &args, CancelToken::new()).unwrap(),
    )
    .unwrap()
}

/// The answer's `non_utf8_path` entries, as (repo, ref, count).
fn non_utf8(v: &Value) -> Vec<(String, String, u64)> {
    v["skipped"]
        .as_array()
        .unwrap_or_else(|| panic!("{v}"))
        .iter()
        .filter(|s| s["reason"] == "non_utf8_path")
        .map(|s| {
            (
                s["scope"]["repo"].as_str().unwrap().to_owned(),
                s["scope"]["ref"].as_str().unwrap().to_owned(),
                s["count"].as_u64().unwrap(),
            )
        })
        .collect()
}

/// R114 review HIGH 1: with known counts the generic hint is gone, so a
/// path-less search whose only match is in a file at a non-UTF-8 path
/// (`fixtures/edge@main`'s `bad-\xff.txt`) must say so itself: a
/// `non_utf8_path` shortfall and `complete: false`, never 0 rows with
/// `complete: true`. The stored count is what lets R107's check run.
#[test]
fn a_known_counts_answer_discloses_a_non_utf8_match() {
    let core = core();
    let want = vec![("fixtures/edge".to_owned(), "refs/heads/main".to_owned(), 1)];
    // Positive control: this generation has counts, and the edge ref's
    // stored `non_utf8_path` count is the one file.
    let snap = &fixture().snap;
    let repo = snap.repo_by_id("fixtures/edge").unwrap();
    let rf = snap.ref_by_name(repo, "refs/heads/main").unwrap();
    assert_eq!(
        snap.ref_skip_counts(rf)
            .and_then(|c| c.get("non_utf8_path").copied()),
        Some(1)
    );
    for args in [
        json!({"query": "NON_UTF8_PATH_MARKER"}),
        json!({"query": "NON_UTF8_PATH_MARKER", "refs": ["refs/**"], "k": null}),
    ] {
        let v = search(&core, args.clone());
        assert_eq!(v["results"], json!([]), "{args}: {v}");
        assert_eq!(v["complete"], false, "{args}: {v}");
        assert_eq!(non_utf8(&v), want, "{args}: {v}");
        // Counts are known: no hint, the stored counts listed.
        assert_counts(&args.to_string(), &v);
    }
    let v = where_else(
        &core,
        &json!({"target": {"snippet": "NON_UTF8_PATH_MARKER"}, "refs": ["refs/**"], "k": 10000}),
    );
    assert_eq!(v["complete"], false, "{v}");
    assert_eq!(non_utf8(&v), want, "{v}");
    assert_counts("where_else non-UTF-8", &v);
}

/// R114 review HIGH 1, fix (a), defence in depth: a stored count under a
/// reason this binary does not know (a later binary's, or a tampered
/// one) is not disclosed by any entry, so it makes the counts unknown and
/// the generic hint stays. `non_utf8_path` is not such a reason: R107
/// discloses it (above).
#[test]
fn an_unknown_stored_reason_keeps_the_hint() {
    let base = fixture().snap.clone();
    let repo = base.repo_by_id("fixtures/alpha").unwrap();
    let rf = base.ref_by_name(repo, "refs/heads/main").unwrap();
    let mut counts: Vec<Option<lanternfish_index::SkipCounts>> = (0..base.refs().len() as u32)
        .map(|i| base.ref_skip_counts(i).cloned())
        .collect();
    counts[rf as usize]
        .as_mut()
        .expect("this generation has counts")
        .insert("r114_future_reason".to_owned(), 2);
    let snap: Arc<dyn IndexSnapshot> = Arc::new(Planted(base, counts));
    let clock = Arc::new(ManualClock::fixed());
    let core = Core::with_config(
        Arc::new(StaticSource::new(snap)),
        Arc::new(AllVisible::new(clock.now())),
        clock,
        CoreConfig::default(),
    );
    for args in [
        json!({"query": "TOO_LARGE_MARKER", "refs": ["refs/**"]}),
        json!({"query": "TOO_LARGE_MARKER", "scope": {"repos": ["fixtures/alpha"]}}),
    ] {
        let v = search(&core, args.clone());
        assert!(v.get("skipped_hint").is_some(), "{args}: {v}");
        assert!(
            !v.to_string().contains("r114_future_reason"),
            "an unknown reason is never named: {v}"
        );
    }
    // Control: a scope without the planted ref keeps the counts.
    let v = search(
        &core,
        json!({"query": "TOO_LARGE_MARKER", "scope": {"repos": ["fixtures/edge"]}}),
    );
    assert!(v.get("skipped_hint").is_none(), "{v}");
}

/// The fixture generation with planted per-ref counts; everything else
/// delegated.
#[derive(Debug)]
struct Planted(
    Arc<dyn IndexSnapshot>,
    Vec<Option<lanternfish_index::SkipCounts>>,
);

impl IndexSnapshot for Planted {
    fn internal_generation(&self) -> u64 {
        self.0.internal_generation()
    }
    fn content_rules(&self) -> &SkipRules {
        self.0.content_rules()
    }
    fn repos(&self) -> &[snapshot::RepoInfo] {
        self.0.repos()
    }
    fn refs(&self) -> &[snapshot::RefInfo] {
        self.0.refs()
    }
    fn repo_by_id(&self, id: &str) -> Option<u32> {
        self.0.repo_by_id(id)
    }
    fn ref_by_name(&self, repo: u32, full: &str) -> Option<u32> {
        self.0.ref_by_name(repo, full)
    }
    fn plan(&self, q: &lanternfish_core::Query) -> anyhow::Result<snapshot::Plan> {
        self.0.plan(q)
    }
    fn docs_of_refs(
        &self,
        refs: &roaring::RoaringBitmap,
    ) -> anyhow::Result<Arc<roaring::RoaringBitmap>> {
        self.0.docs_of_refs(refs)
    }
    fn content(&self, doc: snapshot::DocId) -> anyhow::Result<&[u8]> {
        self.0.content(doc)
    }
    fn content_len(&self, doc: snapshot::DocId) -> anyhow::Result<u64> {
        self.0.content_len(doc)
    }
    fn expander(&self) -> anyhow::Result<Box<dyn snapshot::OccExpander + '_>> {
        self.0.expander()
    }
    fn path(&self, path_id: u32) -> anyhow::Result<&str> {
        self.0.path(path_id)
    }
    fn group_order_key(&self, occ: snapshot::Occ) -> anyhow::Result<(u32, u32)> {
        self.0.group_order_key(occ)
    }
    fn blob_key(&self, doc: snapshot::DocId) -> anyhow::Result<lanternfish_core::BlobKey> {
        self.0.blob_key(doc)
    }
    fn doc_of_blob(&self, key: &lanternfish_core::BlobKey) -> Option<snapshot::DocId> {
        self.0.doc_of_blob(key)
    }
    fn lookup(&self, ref_id: u32, path: &str) -> anyhow::Result<Option<snapshot::DocId>> {
        self.0.lookup(ref_id, path)
    }
    fn ref_skip_counts(&self, ref_id: u32) -> Option<&lanternfish_index::SkipCounts> {
        self.1.get(ref_id as usize)?.as_ref()
    }
    fn provenance(&self) -> &str {
        self.0.provenance()
    }
}

/// `repo:` filters scope the stored counts: the scope a search builds
/// drops a repository its filters exclude before any count is read, so a
/// negated filter removes that repository's entries, a positive one keeps
/// only its own, and a repository with no stored counts lists none. Only
/// the counts of the refs left in that (visible) scope are disclosed.
#[test]
fn stored_counts_follow_repo_filters() {
    let core = core();
    let edge: Counts = expected()
        .iter()
        .filter(|((repo, _), _)| repo == "fixtures/edge")
        .map(|(k, v)| (k.clone(), v.clone()))
        .collect();
    assert!(!edge.is_empty());
    assert!(expected().keys().all(|(repo, _)| repo == "fixtures/edge"));
    let counts = |filter: &str| {
        let v = search(
            &core,
            json!({"query": format!("{filter} zzz_r146_no_such_token"),
                   "syntax": "zoekt", "refs": ["refs/**"], "k": null}),
        );
        assert!(v.get("skipped_hint").is_none(), "{filter}: {v}");
        path_only(&v)
    };
    assert_eq!(counts(""), edge);
    assert_eq!(counts("repo:^fixtures/edge$"), edge);
    assert_eq!(counts("-repo:^fixtures/edge$"), Counts::new());
    assert_eq!(counts("repo:^fixtures/alpha$"), Counts::new());
}
