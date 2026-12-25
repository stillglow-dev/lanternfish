//! `search_code` end to end on the synthetic fixtures (design §10.2):
//!
//! - **Golden**: every mode returns exactly the golden truth, over all refs
//!   and over default branches; top-k is the canonical prefix.
//! - **rg truth**: exhaustive `matches` (keys and line text) equal
//!   `RgOracle` on the full manifest and, for bob, on his visible-only
//!   manifest (zero false negatives under restriction).
//! - **git grep**: `repo_counts` equals per-(repo, ref) line and file counts
//!   from `git grep` on the pinned commits.
//! - **D8**: every golden query rendered by the harness's Zoekt adapter
//!   parses back to the identical answer; boolean queries equal truth
//!   combined from per-atom `RgOracle` sets by an independent evaluator.
//! - **Restricted-corpus oracle**: bob's and carol's whole responses on the
//!   full index equal the responses on an index of only their visible refs
//!   (tokens normalized to first-appearance order), across modes, refs,
//!   scopes, D8 strings, budgets and the response cap.

use std::collections::{BTreeMap, BTreeSet, HashMap};
#[path = "support/fixture_dir.rs"]
mod dirs;
#[path = "support/non_utf8.rs"]
mod non_utf8;

use std::path::PathBuf;
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

use lanternfish_core::fixtures;
use lanternfish_core::{Engine, Hit, Manifest, Query, QueryClass, SearchOpts};
use lanternfish_index::SpikeEngine;
use lanternfish_oracle::RgOracle;
use lanternfish_oracle::gitgrep::{self, GitGrepOutcome};
use lanternfish_server::admission::{Budgets, CancelToken};
use lanternfish_server::clock::{Clock, ManualClock};
use lanternfish_server::core::{Core, CoreConfig};
use lanternfish_server::lang;
use lanternfish_server::principal::Principal;
use lanternfish_server::search_code::{SearchCodeArgs, search_code};
use lanternfish_server::snapshot::{IndexSnapshot, SpikeSnapshot, StaticSource};
use lanternfish_server::visibility::{AllVisible, RefSetVisibility, Visibility};
use rand::{Rng, SeedableRng};
use serde_json::{Value, json};

struct Built {
    manifest: Manifest,
    snap: Arc<dyn IndexSnapshot>,
    rg_dir: PathBuf,
    rg: OnceLock<RgOracle>,
}

struct Fixture {
    root: PathBuf,
    full: Built,
    bob: OnceLock<Built>,
    carol: OnceLock<Built>,
}

const BOB: &[&str] = &[
    "fixtures/*",
    "!fixtures/alpha-fork",
    "!fixtures/alpha@refs/heads/feature-x",
];
const CAROL: &[&str] = &["fixtures/alpha@refs/heads/main"];

fn bob_sees(repo: &str, rf: &str) -> bool {
    repo.starts_with("fixtures/")
        && repo != "fixtures/alpha-fork"
        && !(repo == "fixtures/alpha" && rf == "refs/heads/feature-x")
}

fn carol_sees(repo: &str, rf: &str) -> bool {
    repo == "fixtures/alpha" && rf == "refs/heads/main"
}

fn restrict(m: &Manifest, keep: fn(&str, &str) -> bool) -> Manifest {
    let mut r = m.clone();
    for repo in &mut r.repos {
        let id = repo.repo_id.clone();
        repo.refs.retain(|rf| keep(&id, &rf.name));
    }
    r.repos.retain(|repo| !repo.refs.is_empty());
    r.validate().unwrap();
    r
}

impl Built {
    fn rg(&self) -> &RgOracle {
        self.rg.get_or_init(|| {
            std::fs::create_dir_all(&self.rg_dir).unwrap();
            let mut rg = RgOracle::legacy_d2();
            rg.index(&self.manifest, &self.rg_dir).unwrap();
            rg
        })
    }
}

fn build(manifest: Manifest, dir: PathBuf) -> Built {
    let idx = dir.join("idx");
    std::fs::create_dir_all(&idx).unwrap();
    SpikeEngine::legacy_d2().index(&manifest, &idx).unwrap();
    let snap = SpikeSnapshot::open(&manifest, &idx, 1).unwrap();
    Built {
        manifest,
        snap: Arc::new(snap),
        rg_dir: dir.join("rg"),
        rg: OnceLock::new(),
    }
}

impl Fixture {
    fn bob(&self) -> &Built {
        self.bob.get_or_init(|| {
            build(
                restrict(&self.full.manifest, bob_sees),
                self.root.join("bob"),
            )
        })
    }

    fn carol(&self) -> &Built {
        self.carol.get_or_init(|| {
            build(
                restrict(&self.full.manifest, carol_sees),
                self.root.join("carol"),
            )
        })
    }
}

fn fixture() -> &'static Fixture {
    static F: OnceLock<Fixture> = OnceLock::new();
    F.get_or_init(|| {
        let root = dirs::fixture_dir();
        let manifest = fixtures::build(&root.join("fixtures")).unwrap();
        Fixture {
            full: build(manifest, root.join("full")),
            bob: OnceLock::new(),
            carol: OnceLock::new(),
            root,
        }
    })
}

fn clock() -> Arc<ManualClock> {
    Arc::new(ManualClock::fixed())
}

fn core(snap: &Arc<dyn IndexSnapshot>, vis: Arc<dyn Visibility>, budgets: Budgets) -> Core {
    Core::with_config(
        Arc::new(StaticSource::new(snap.clone())),
        vis,
        clock(),
        CoreConfig {
            budgets,
            ..Default::default()
        },
    )
}

fn all_visible(snap: &Arc<dyn IndexSnapshot>, budgets: Budgets) -> Core {
    core(snap, Arc::new(AllVisible::new(clock().now())), budgets)
}

fn ref_sets(snap: &Arc<dyn IndexSnapshot>, budgets: Budgets) -> Core {
    let v = RefSetVisibility::from_rules([("bob", BOB), ("carol", CAROL)], clock().now()).unwrap();
    core(snap, Arc::new(v), budgets)
}

/// The response (or `{"error": …}`) as JSON.
fn call(core: &Core, who: &str, args: &Value) -> Value {
    let a: SearchCodeArgs = serde_json::from_value(args.clone()).expect("args");
    match search_code(core, &Principal::user(who), &a, CancelToken::new()) {
        Ok(r) => serde_json::to_value(r).unwrap(),
        Err(e) => e.to_json(),
    }
}

/// R107: whether `q` matches the fixtures' file at a non-UTF-8 path
/// (its pattern matches the line and its repo filter admits edge).
fn query_hits_non_utf8(q: &Query) -> bool {
    non_utf8::hit(&q.pattern, q.is_regex, q.case_sensitive)
        && q.filters
            .repo
            .as_ref()
            .is_none_or(|r| r.iter().any(|x| x == non_utf8::REPO))
}

fn args_of(q: &Query) -> Value {
    let mut a = json!({
        "query": q.pattern,
        "regex": q.is_regex,
        "case_sensitive": q.case_sensitive,
        "k": null,
    });
    if let Some(r) = &q.filters.repo {
        a["scope"] = json!({ "repos": r });
    }
    a
}

/// A query whose repo filter is the empty list (core semantics: matches
/// nothing) maps to `scope.repos: []`, which the server refuses (LOW 4).
/// Asserts the refusal and returns true, so the caller skips the truth
/// comparison.
fn refused_empty_scope(core: &Core, who: &str, q: &Query, a: &Value) -> bool {
    if !q.filters.repo.as_ref().is_some_and(Vec::is_empty) {
        return false;
    }
    let v = call(core, who, a);
    assert_eq!(v["error"]["code"], "invalid_argument", "{}: {v}", q.id);
    true
}

type Key = (String, String, String, u64);

fn match_keys(v: &Value) -> BTreeMap<Key, String> {
    let mut out = BTreeMap::new();
    for row in v["results"].as_array().unwrap_or_else(|| panic!("{v}")) {
        for l in row["lines"].as_array().unwrap() {
            out.insert(
                (
                    row["repo"].as_str().unwrap().to_string(),
                    row["ref"].as_str().unwrap().to_string(),
                    row["path"].as_str().unwrap().to_string(),
                    l[0].as_u64().unwrap(),
                ),
                l[1].as_str().unwrap().to_string(),
            );
        }
    }
    out
}

/// The text a response shows for a line: cut at the line budget on a
/// character boundary.
fn shown(text: &str) -> String {
    let max = Budgets::default().line_bytes;
    if text.len() <= max {
        return text.to_string();
    }
    let mut end = max;
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    text[..end].to_string()
}

fn keys_of(hits: impl IntoIterator<Item = Hit>) -> BTreeMap<Key, String> {
    hits.into_iter()
        .map(|h| {
            (
                (h.repo, h.ref_name, h.path, h.line_number),
                shown(h.line_text.as_deref().unwrap_or("")),
            )
        })
        .collect()
}

/// `(repo, ref, path) -> line count`.
fn file_counts(keys: impl IntoIterator<Item = Key>) -> BTreeMap<(String, String, String), u64> {
    let mut m = BTreeMap::new();
    for (r, f, p, _) in keys {
        *m.entry((r, f, p)).or_insert(0) += 1;
    }
    m
}

/// `(repo, ref) -> (lines, files)`.
fn ref_counts(keys: impl IntoIterator<Item = Key>) -> BTreeMap<(String, String), (u64, u64)> {
    let mut m: BTreeMap<(String, String), (u64, u64)> = BTreeMap::new();
    for ((r, f, _), n) in file_counts(keys) {
        let e = m.entry((r, f)).or_default();
        e.0 += n;
        e.1 += 1;
    }
    m
}

fn files_of(v: &Value) -> BTreeMap<(String, String, String), u64> {
    v["results"]
        .as_array()
        .unwrap_or_else(|| panic!("{v}"))
        .iter()
        .map(|r| {
            (
                (
                    r["repo"].as_str().unwrap().to_string(),
                    r["ref"].as_str().unwrap().to_string(),
                    r["path"].as_str().unwrap().to_string(),
                ),
                r["match_count"].as_u64().unwrap(),
            )
        })
        .collect()
}

fn counts_of(v: &Value) -> BTreeMap<(String, String), (u64, u64)> {
    v["results"]
        .as_array()
        .unwrap_or_else(|| panic!("{v}"))
        .iter()
        .map(|r| {
            assert_eq!(r["exact"], true, "{r}");
            (
                (
                    r["repo"].as_str().unwrap().to_string(),
                    r["ref"].as_str().unwrap().to_string(),
                ),
                (
                    r["match_count"].as_u64().unwrap(),
                    r["file_count"].as_u64().unwrap(),
                ),
            )
        })
        .collect()
}

fn default_branches(m: &Manifest) -> HashMap<String, String> {
    m.repos
        .iter()
        .map(|r| (r.repo_id.clone(), r.default_branch.clone()))
        .collect()
}

fn q(pattern: &str, regex: bool, cs: bool) -> Query {
    Query {
        id: format!("b-{pattern}"),
        class: QueryClass::C1,
        pattern: pattern.into(),
        is_regex: regex,
        case_sensitive: cs,
        filters: Default::default(),
        k: None,
    }
}

fn battery() -> Vec<Query> {
    let mut v: Vec<Query> = fixtures::golden()
        .unwrap()
        .into_iter()
        .map(|c| c.query)
        .collect();
    for (p, re, cs) in [
        ("retries", false, false),
        ("feature", false, false),
        ("release", false, false),
        ("func", false, true),
        ("e", false, false),
        ("[a-z]+", true, false),
        ("package", false, true),
        ("Handler", false, true),
        ("main", false, false),
    ] {
        v.push(q(p, re, cs));
    }
    v
}

// ------------------------------------------------------------------ golden

#[test]
fn golden_every_mode_all_refs_and_default() {
    let f = fixture();
    let core = all_visible(&f.full.snap, Budgets::default());
    let defaults = default_branches(&f.full.manifest);
    for case in fixtures::golden().unwrap() {
        let id = &case.query.id;
        for all_refs in [true, false] {
            let want: Vec<Key> = case
                .expected
                .iter()
                .filter(|h| all_refs || defaults[&h.repo] == h.ref_name)
                .map(|h| {
                    (
                        h.repo.clone(),
                        h.ref_name.clone(),
                        h.path.clone(),
                        h.line_number,
                    )
                })
                .collect();
            let mut a = args_of(&case.query);
            if all_refs {
                a["refs"] = json!(["refs/**"]);
            }
            if refused_empty_scope(&core, "alice", &case.query, &a) {
                assert!(want.is_empty(), "{id}");
                continue;
            }
            let m = call(&core, "alice", &a);
            // R107: a match in the file at a non-UTF-8 path is disclosed.
            let hit = query_hits_non_utf8(&case.query);
            assert_eq!(m["complete"], !hit, "{id}: {m}");
            assert_eq!(m["truncation_reason"], Value::Null, "{id}");
            assert_eq!(
                non_utf8::entries(&m["skipped"]),
                non_utf8::want(hit),
                "{id}"
            );
            let got: BTreeSet<Key> = match_keys(&m).into_keys().collect();
            let want_set: BTreeSet<Key> = want.iter().cloned().collect();
            assert_eq!(got, want_set, "{id} all_refs={all_refs}");

            a["mode"] = json!("files");
            let fl = call(&core, "alice", &a);
            assert_eq!(files_of(&fl), file_counts(want.clone()), "{id} files");
            assert_eq!(fl["complete"], !hit);
            assert_eq!(
                non_utf8::entries(&fl["skipped"]),
                non_utf8::want(hit),
                "{id}"
            );

            let mut c = a.clone();
            c["mode"] = json!("repo_counts");
            c.as_object_mut().unwrap().remove("k");
            let rc = call(&core, "alice", &c);
            assert_eq!(counts_of(&rc), ref_counts(want.clone()), "{id} repo_counts");

            // Top-k: the canonical prefix, k_limit exactly when more matched.
            let n_groups = file_counts(want.clone()).len();
            for k in [1usize, 2, 3, 5] {
                for mode in ["matches", "files"] {
                    let mut t = a.clone();
                    t["mode"] = json!(mode);
                    t["k"] = json!(k);
                    let mut full = a.clone();
                    full["mode"] = json!(mode);
                    let full = call(&core, "alice", &full);
                    let top = call(&core, "alice", &t);
                    let rows = full["results"].as_array().unwrap();
                    assert_eq!(
                        top["results"].as_array().unwrap()[..],
                        rows[..k.min(rows.len())],
                        "{id} k={k} {mode}"
                    );
                    assert_eq!(top["complete"], n_groups <= k && !hit, "{id} k={k}");
                    assert_eq!(
                        top["truncation_reason"]["kind"],
                        if n_groups > k {
                            json!("k_limit")
                        } else {
                            Value::Null
                        },
                        "{id} k={k}"
                    );
                    assert_eq!(top["exact_topk"], true);
                }
            }
        }
    }
}

// --------------------------------------------------------------- rg truth

fn rg_truth(b: &Built, q: &Query) -> BTreeMap<Key, String> {
    keys_of(b.rg().search(q, &SearchOpts::exhaustive()).unwrap().hits)
}

#[test]
fn exhaustive_matches_equal_rg_with_text() {
    let f = fixture();
    let core = all_visible(&f.full.snap, Budgets::default());
    for query in battery() {
        let mut a = args_of(&query);
        a["refs"] = json!(["refs/**"]);
        if refused_empty_scope(&core, "alice", &query, &a) {
            assert!(rg_truth(&f.full, &query).is_empty(), "{}", query.id);
            continue;
        }
        let got = match_keys(&call(&core, "alice", &a));
        assert_eq!(got, rg_truth(&f.full, &query), "{}", query.id);
    }
}

#[test]
fn restricted_truth_equals_rg_on_the_visible_manifest() {
    let f = fixture();
    let a_core = ref_sets(&f.full.snap, Budgets::default());
    for (who, built) in [("bob", f.bob()), ("carol", f.carol())] {
        for query in battery() {
            let mut a = args_of(&query);
            a["refs"] = json!(["refs/**"]);
            if refused_empty_scope(&a_core, who, &query, &a) {
                continue;
            }
            let got = match_keys(&call(&a_core, who, &a));
            assert_eq!(got, rg_truth(built, &query), "{who} {}", query.id);
            let mut c = a.clone();
            c["mode"] = json!("repo_counts");
            c.as_object_mut().unwrap().remove("k");
            let rc = call(&a_core, who, &c);
            assert_eq!(
                counts_of(&rc),
                ref_counts(rg_truth(built, &query).into_keys()),
                "{who} {} counts",
                query.id
            );
        }
    }
}

// --------------------------------------------------------------- git grep

#[test]
fn repo_counts_equal_git_grep() {
    let f = fixture();
    let core = all_visible(&f.full.snap, Budgets::default());
    let deadline = Instant::now() + Duration::from_secs(120);
    for query in battery() {
        if query.filters.repo.is_some() {
            continue;
        }
        let mut want: BTreeMap<(String, String), (u64, u64)> = BTreeMap::new();
        for repo in &f.full.manifest.repos {
            for rf in &repo.refs {
                match gitgrep::search_ref(
                    repo,
                    rf,
                    &lanternfish_core::SkipRules::LEGACY_D2,
                    &query,
                    deadline,
                )
                .unwrap()
                {
                    GitGrepOutcome::Done(keys) => {
                        let paths: BTreeSet<&str> = keys.iter().map(|k| k.path.as_str()).collect();
                        if !keys.is_empty() {
                            want.insert(
                                (repo.repo_id.clone(), rf.name.clone()),
                                (keys.len() as u64, paths.len() as u64),
                            );
                        }
                    }
                    other => panic!("{}: git grep {other:?}", query.id),
                }
            }
        }
        let a = json!({
            "query": query.pattern, "regex": query.is_regex,
            "case_sensitive": query.case_sensitive,
            "mode": "repo_counts", "refs": ["refs/**"],
        });
        let got = call(&core, "alice", &a);
        // R107: git grep names the file at a non-UTF-8 path; the index
        // has no row for it and discloses it instead.
        let hit = query_hits_non_utf8(&query);
        assert_eq!(got["complete"], !hit, "{}", query.id);
        assert_eq!(
            non_utf8::entries(&got["skipped"]),
            non_utf8::want(hit),
            "{}",
            query.id
        );
        assert_eq!(counts_of(&got), want, "{} {:?}", query.id, query.pattern);
    }
}

// --------------------------------------------------------------------- D8

#[test]
fn harness_zoekt_strings_round_trip() {
    let f = fixture();
    let core = all_visible(&f.full.snap, Budgets::default());
    let mut checked = 0;
    for query in battery() {
        let Some(s) = lanternfish_harness::zoekt::zoekt_query(&query) else {
            continue;
        };
        for refs in [json!(["refs/**"]), Value::Null] {
            for mode in ["matches", "files", "repo_counts"] {
                let mut structured = args_of(&query);
                let mut zoekt = json!({ "query": s, "syntax": "zoekt", "k": null });
                for a in [&mut structured, &mut zoekt] {
                    a["mode"] = json!(mode);
                    if !refs.is_null() {
                        a["refs"] = refs.clone();
                    }
                    if mode == "repo_counts" {
                        a.as_object_mut().unwrap().remove("k");
                    }
                }
                // The harness puts the repo filter in the string.
                structured.as_object_mut().unwrap().remove("scope");
                if let Some(r) = &query.filters.repo {
                    let mut kept = call(&core, "alice", &structured);
                    let rows = kept["results"].as_array_mut().unwrap();
                    rows.retain(|row| r.iter().any(|x| row["repo"] == json!(x)));
                    // So are the per-ref path-only counts (R114 stage B).
                    if let Some(sk) = kept["skipped"].as_array_mut() {
                        sk.retain(|e| {
                            e["scope"]["repo"].is_null()
                                || r.iter().any(|x| e["scope"]["repo"] == json!(x))
                        });
                    }
                    assert_eq!(call(&core, "alice", &zoekt), kept, "{s}");
                } else {
                    assert_eq!(
                        call(&core, "alice", &zoekt),
                        call(&core, "alice", &structured),
                        "{s} {mode} {refs}"
                    );
                }
                checked += 1;
            }
        }
    }
    assert!(checked > 100);
}

type Combine = fn(&[bool]) -> bool;
type OccFilter = fn(&str, &str) -> bool;
/// `(query string, atoms, formula, positive atoms, occurrence filter)`.
type D8Case = (&'static str, Vec<Query>, Combine, Vec<bool>, OccFilter);

/// Hand-written D8 cases: the atoms (pattern, regex, case), the formula,
/// which atoms are positive, and the occurrence filter. Truth is computed
/// from per-atom `RgOracle` sets, independently of the parser.
fn d8_cases() -> Vec<D8Case> {
    let lit = |p: &str| q(p, false, true);
    let rx = |p: &str| q(p, true, true);
    let ci = |p: &str| q(p, true, false);
    vec![
        (
            "case:yes err nil",
            vec![rx("err"), rx("nil")],
            |t| t[0] && t[1],
            vec![true, true],
            |_, _| true,
        ),
        (
            "case:yes err -nil",
            vec![rx("err"), rx("nil")],
            |t| t[0] && !t[1],
            vec![true, false],
            |_, _| true,
        ),
        (
            "case:yes fooClient or HttpClient",
            vec![rx("fooClient"), rx("HttpClient")],
            |t| t[0] || t[1],
            vec![true, true],
            |_, _| true,
        ),
        (
            "case:yes (fooClient or HttpClient) lang:go",
            vec![rx("fooClient"), rx("HttpClient")],
            |t| t[0] || t[1],
            vec![true, true],
            |_, p| lang::by_name("go").unwrap().matches(p),
        ),
        (
            "httpclient -file:^vendor/",
            vec![ci("httpclient")],
            |t| t[0],
            vec![true],
            |_, p| !p.starts_with("vendor/"),
        ),
        (
            "case:yes Handler repo:alpha -repo:fork",
            vec![rx("Handler")],
            |t| t[0],
            vec![true],
            |r, _| r.contains("alpha") && !r.contains("fork"),
        ),
        (
            r"case:yes func (file:\.go$ or file:\.rs$) (main or health)",
            vec![rx("func"), rx("main"), rx("health")],
            |t| t[0] && (t[1] || t[2]),
            vec![true, true, true],
            |_, p| p.ends_with(".go") || p.ends_with(".rs"),
        ),
        (
            r#"case:yes package -(healthHandler or "func main")"#,
            vec![rx("package"), rx("healthHandler"), rx("func main")],
            |t| t[0] && !(t[1] || t[2]),
            vec![true, false, false],
            |_, _| true,
        ),
        (
            // Inside quotes a backslash escapes the next character, so the
            // regex `\(` is written `\\(` (as in Zoekt).
            r#"case:yes content:"ctx == nil" regex:"func \\(c \\*[A-Z]""#,
            vec![lit("ctx == nil"), rx(r"func \(c \*[A-Z]")],
            |t| t[0] && t[1],
            vec![true, true],
            |_, _| true,
        ),
        (
            // case:auto: lowercase term is insensitive, mixed-case is not.
            "stop or Kelvin",
            vec![ci("stop"), rx("Kelvin")],
            |t| t[0] || t[1],
            vec![true, true],
            |_, _| true,
        ),
    ]
}

#[test]
fn d8_boolean_queries_equal_combined_rg_truth() {
    let f = fixture();
    let core = all_visible(&f.full.snap, Budgets::default());
    for (s, atoms, combine, positive, filter) in d8_cases() {
        let truths: Vec<BTreeMap<Key, String>> =
            atoms.iter().map(|a| rg_truth(&f.full, a)).collect();
        let groups: Vec<BTreeSet<(String, String, String)>> = truths
            .iter()
            .map(|t| {
                t.keys()
                    .map(|(r, f, p, _)| (r.clone(), f.clone(), p.clone()))
                    .collect()
            })
            .collect();
        let mut want: BTreeMap<Key, String> = BTreeMap::new();
        let all: BTreeSet<_> = groups.iter().flatten().cloned().collect();
        for g in all {
            let t: Vec<bool> = groups.iter().map(|s| s.contains(&g)).collect();
            if !combine(&t) || !filter(&g.0, &g.2) {
                continue;
            }
            for (i, truth) in truths.iter().enumerate() {
                if positive[i] {
                    for (k, v) in truth {
                        if (&k.0, &k.1, &k.2) == (&g.0, &g.1, &g.2) {
                            want.insert(k.clone(), v.clone());
                        }
                    }
                }
            }
        }
        let a = json!({ "query": s, "syntax": "zoekt", "refs": ["refs/**"], "k": null });
        let got = call(&core, "alice", &a);
        assert_eq!(got["complete"], true, "{s}: {got}");
        assert_eq!(match_keys(&got), want, "{s}");
        assert!(!want.is_empty(), "{s}: a case should match something");
    }
}

#[test]
fn select_maps_to_modes() {
    let f = fixture();
    let core = all_visible(&f.full.snap, Budgets::default());
    let z = |s: &str| json!({"query": s, "syntax": "zoekt", "refs": ["refs/**"]});
    let r1 = call(&core, "alice", &z("select:repo case:yes nil"));
    let mut a = z("case:yes nil");
    a["mode"] = json!("repo_counts");
    assert_eq!(r1, call(&core, "alice", &a));
    let r2 = call(&core, "alice", &z("select:file case:yes nil"));
    a["mode"] = json!("files");
    assert_eq!(r2, call(&core, "alice", &a));
    a["mode"] = json!("matches");
    a["query"] = json!("select:file nil");
    assert_eq!(call(&core, "alice", &a)["error"]["code"], "invalid_query");
}

// ------------------------------------------------------- scope and errors

/// D63: `rev:` in a `syntax: "zoekt"` query is the `refs` parameter. Every
/// answer equals the answer to the same query with the values in `refs`.
#[test]
fn rev_in_the_query_is_the_refs_parameter() {
    use lanternfish_server::explain::explain_query;
    use lanternfish_server::search_code::{compile, compile_unscoped};
    let f = fixture();
    let core = all_visible(&f.full.snap, Budgets::default());
    let z = |q: &str, refs: Value, mode: &str| {
        let mut a = json!({"query": q, "syntax": "zoekt", "mode": mode,
                           "scope": {"repos": ["fixtures/alpha"]}});
        if mode != "repo_counts" {
            a["k"] = Value::Null;
        }
        if !refs.is_null() {
            a["refs"] = refs;
        }
        a
    };
    let refs_of = |v: &Value| -> BTreeSet<String> {
        v["results"]
            .as_array()
            .unwrap_or_else(|| panic!("{v}"))
            .iter()
            .map(|r| r["ref"].as_str().unwrap().to_string())
            .collect()
    };
    let s = |xs: &[&str]| xs.iter().map(|x| x.to_string()).collect::<BTreeSet<_>>();
    // (the rev: part, the same list as `refs`, the refs with rows)
    let cases: &[(&str, Value, &[&str])] = &[
        ("rev:main", json!(["main"]), &["refs/heads/main"]),
        ("revision:HEAD", json!(["HEAD"]), &["refs/heads/main"]),
        ("rev:v1.0", json!(["v1.0"]), &["refs/tags/v1.0"]),
        (
            "rev:refs/heads/feature-x",
            json!(["refs/heads/feature-x"]),
            &["refs/heads/feature-x"],
        ),
        (
            "rev:heads/*",
            json!(["heads/*"]),
            &[
                "refs/heads/feature-x",
                "refs/heads/main",
                "refs/heads/release-1.0",
            ],
        ),
        (
            "(rev:v1.0 or rev:HEAD or rev:heads/feature-x)",
            json!(["v1.0", "HEAD", "heads/feature-x"]),
            &["refs/tags/v1.0", "refs/heads/main", "refs/heads/feature-x"],
        ),
        // A list of only `!` globs starts from every visible ref (item 3).
        (
            "rev:!refs/heads/*",
            json!(["!refs/heads/*"]),
            &["refs/tags/v0.9", "refs/tags/v1.0"],
        ),
        // Negated globs beside the positive group go after it.
        (
            "rev:!refs/tags/* rev:refs/** rev:!refs/heads/main",
            json!(["refs/**", "!refs/tags/*", "!refs/heads/main"]),
            &["refs/heads/feature-x", "refs/heads/release-1.0"],
        ),
        (
            r#"rev:"refs/**" rev:"!refs/tags/*""#,
            json!(["refs/**", "!refs/tags/*"]),
            &[
                "refs/heads/feature-x",
                "refs/heads/main",
                "refs/heads/release-1.0",
            ],
        ),
    ];
    for (rev, refs, want) in cases {
        for mode in ["repo_counts", "files", "matches"] {
            let with_rev = call(
                &core,
                "alice",
                &z(&format!("{rev} case:no e"), Value::Null, mode),
            );
            let with_refs = call(&core, "alice", &z("case:no e", refs.clone(), mode));
            assert!(with_rev.get("error").is_none(), "{rev} {mode}: {with_rev}");
            assert_eq!(with_rev, with_refs, "{rev} {mode}");
            // The term may sit anywhere among the top-level terms.
            let after = call(
                &core,
                "alice",
                &z(&format!("case:no e {rev}"), Value::Null, mode),
            );
            assert_eq!(after, with_refs, "{rev} {mode} (after)");
            assert_eq!(refs_of(&with_rev), s(want), "{rev} {mode}");
        }
    }
    // Without rev: or refs, the default branch.
    assert_eq!(
        refs_of(&call(&core, "alice", &z("case:no e", Value::Null, "files"))),
        s(&["refs/heads/main"])
    );

    // Item 8: unknown refs are the same `unknown_ref` entries, echoing the
    // caller's string. A value is a name or a glob, never a regex or a
    // substring: `rev:beta` (a Sourcebot regex, a Zoekt substring) names the
    // ref `beta`, which does not exist, and `rev:release` does not select
    // `release-1.0`. Nothing is matched silently on another ref.
    for (rev, name) in [
        ("rev:beta", "beta"),
        ("rev:release", "release"),
        ("rev:ain", "ain"),
        ("rev:refs/tags/x*", "refs/tags/x*"),
    ] {
        for mode in ["repo_counts", "files", "matches"] {
            let r = call(
                &core,
                "alice",
                &z(&format!("{rev} case:no e"), Value::Null, mode),
            );
            assert_eq!(r["results"], json!([]), "{rev} {mode}: {r}");
            let sk = r["skipped"].as_array().unwrap();
            assert_eq!(sk.len(), 1, "{rev} {mode}: {r}");
            assert_eq!(sk[0]["reason"], "unknown_ref", "{rev} {mode}: {r}");
            assert_eq!(sk[0]["scope"]["ref"], name, "{rev} {mode}: {r}");
            assert_eq!(
                r,
                call(&core, "alice", &z("case:no e", json!([name]), mode)),
                "{rev} {mode}"
            );
        }
    }
    // One known and one unknown: the known one answers, the other is named.
    let r = call(
        &core,
        "alice",
        &z("(rev:main or rev:beta) case:no e", Value::Null, "files"),
    );
    assert_eq!(refs_of(&r), s(&["refs/heads/main"]));
    assert!(r["skipped"].to_string().contains(r#""ref":"beta""#), "{r}");

    // Syntax errors are errors, as for the parameter.
    for (rev, refs) in [("rev:a..b", json!(["a..b"])), ("rev:rel*", json!(["rel*"]))] {
        let a = call(
            &core,
            "alice",
            &z(&format!("{rev} e"), Value::Null, "files"),
        );
        let b = call(&core, "alice", &z("e", refs, "files"));
        assert_eq!(a["error"]["code"], "invalid_ref", "{rev}: {a}");
        assert_eq!(b["error"]["code"], "invalid_ref", "{rev}: {b}");
    }

    // Item 5: with a `refs` parameter it is refused, never merged, even
    // when the two are equal.
    for refs in [json!(["main"]), json!(["refs/**"])] {
        let e = call(&core, "alice", &z("rev:main e", refs, "files"));
        assert_eq!(e["error"]["code"], "invalid_argument", "{e}");
        let text = e.to_string();
        assert!(
            text.contains("rev: in the query and the refs parameter are both set")
                && text.contains("use one: drop refs, or move the rev: values into refs"),
            "{text}"
        );
    }
    // An empty `refs` list beside rev: is the empty-list refusal:
    // `check_lists` runs first (P5 section 5).
    let e = call(&core, "alice", &z("rev:main e", json!([]), "files"));
    assert_eq!(e["error"]["code"], "invalid_argument", "{e}");
    assert_eq!(e["error"]["detail"], "refs is empty", "{e}");
    // The default syntax is one pattern: `rev:main` is searched as text.
    let lit = call(
        &core,
        "alice",
        &json!({"query": "rev:main", "refs": ["refs/**"]}),
    );
    assert!(lit.get("error").is_none(), "{lit}");

    // `compile` carries the list; a caller that resolves refs from its own
    // arguments (search_sets terms, verify_claims subjects) refuses it.
    let args = |q: &str| -> SearchCodeArgs {
        serde_json::from_value(json!({"query": q, "syntax": "zoekt"})).unwrap()
    };
    let c = compile(&args("(rev:main or rev:tags/*) rev:!tags/*-rc* e")).unwrap();
    assert_eq!(
        c.rev.as_deref(),
        Some(&["main".to_string(), "tags/*".into(), "!tags/*-rc*".into()][..])
    );
    assert!(compile(&args("e")).unwrap().rev.is_none());
    assert!(compile_unscoped(&args("e")).is_ok());
    let e = compile_unscoped(&args("rev:main e")).unwrap_err();
    assert_eq!(e.code.as_str(), "unsupported_query");
    assert!(e.hint.is_some());

    // explain_query shows the rev: entries where it shows refs.
    let ex = |a: Value| {
        let a: SearchCodeArgs = serde_json::from_value(a).unwrap();
        serde_json::to_value(
            explain_query(&core, &Principal::user("alice"), &a, &CancelToken::new())
                .unwrap()
                .results,
        )
        .unwrap()
    };
    let scope = |q: &str, refs: Value| {
        let mut a = json!({"query": q, "syntax": "zoekt",
                           "scope": {"repos": ["fixtures/alpha"]}});
        if !refs.is_null() {
            a["refs"] = refs;
        }
        ex(a)["scope"].clone()
    };
    let by_rev = scope("(rev:main or rev:tags/*) e", Value::Null);
    assert_eq!(by_rev, scope("e", json!(["main", "tags/*"])));
    assert_eq!(by_rev["ref_count"], 3, "{by_rev}");
    assert_ne!(by_rev, scope("e", Value::Null));
}

/// R31 (D69), and R6's L3 and L4: a term of a query migrated from another
/// product is refused by `search_code` and `explain_query` with its code,
/// detail and hint, the same for every principal and the same from both
/// tools, and is never searched as text. The hint's rewrite, run as it is
/// given, is the text search. (`tests/search_migrated.rs` shows that
/// search finding real lines.)
#[test]
fn migrated_terms_are_refused_not_searched_as_text() {
    use lanternfish_server::qs::{RESERVED, Reserved};
    use lanternfish_server::search_code::{compile, compile_unscoped};
    use lanternfish_server::tools;
    const TYPE: &str = "use mode: \"files\" (type:file) or mode: \"repo_counts\" (type:repo)";
    const AT: &str = "name the revision apart from repo: (search_code takes a `rev:` term or \
         the refs parameter); to match a repo id that contains `@`, write it as `[@]`";
    let lead = |t: &str| format!("to search for this text, write `\"{t}\"`");
    let context = |t: &str| {
        format!(
            "{}; search contexts are not available, so otherwise drop the term and name the \
             repos with repo: terms, or with scope.repos and refs where the call has them",
            lead(t)
        )
    };
    let commit = |t: &str| {
        format!(
            "{}; commit and diff search is not available on this server's tool set; otherwise \
             drop the term (compare_revisions lists the changes between two refs)",
            lead(t)
        )
    };
    let lower = |t: &str, f: &str| {
        format!(
            "{}; field names are lower-case, so for the field write `{f}:`",
            lead(t)
        )
    };
    let subset = |n: &str| format!("`{n}:` is not in the query subset");
    // (the term, the detail, the hint, whether quoting it is the way out)
    let mut cases: Vec<(String, String, String, bool)> = Vec::new();
    // Every R31 name, from the parser's own table.
    for (name, kind) in RESERVED {
        let t = format!("{name}:fix");
        match kind {
            Reserved::Context => cases.push((t.clone(), subset(name), context(&t), true)),
            Reserved::Commit => cases.push((t.clone(), subset(name), commit(&t), true)),
            _ => {}
        }
    }
    assert_eq!(cases.len(), 10, "context: and the nine commit names");
    for (t, n, h) in [
        ("type:diff", "type", commit("type:diff")),
        ("type:commit", "type", commit("type:commit")),
        ("t:diff", "t", commit("t:diff")),
        ("t:commit", "t", commit("t:commit")),
        ("m:oMath", "m", commit("m:oMath")),
        ("before:absolute", "before", commit("before:absolute")),
        ("Repo:alpha", "", lower("Repo:alpha", "repo")),
        ("FILE:x", "", lower("FILE:x", "file")),
        (
            "Rev:main",
            "",
            "to search for this text, write `\"Rev:main\"`; field names are lower-case, and the \
             field is `rev:` where the call takes it (search_code and explain_query; elsewhere \
             the refs are the call's own)"
                .to_string(),
        ),
    ] {
        let detail = if n.is_empty() {
            format!("`{}:` is not a field", t.split(':').next().unwrap())
        } else {
            subset(n)
        };
        cases.push((t.to_string(), detail, h, true));
    }
    for (t, d, h) in [
        ("type:file", subset("type"), TYPE),
        ("type:repo", subset("type"), TYPE),
        (
            "repo:^fixtures/[a-z]+$@v1.0",
            "`repo:^fixtures/[a-z]+$@v1.0` names a revision".to_string(),
            AT,
        ),
        (
            "repo:fixtures/[a-z]+@main",
            "`repo:fixtures/[a-z]+@main` names a revision".to_string(),
            AT,
        ),
    ] {
        cases.push((t.to_string(), d, h.to_string(), false));
    }
    let f = fixture();
    let core = ref_sets(&f.full.snap, Budgets::default());
    let all = all_visible(&f.full.snap, Budgets::default());
    for (term, detail, hint, quotable) in &cases {
        let want = json!({"error": {"code": "unsupported_query", "detail": detail, "hint": hint}});
        for tool in ["search_code", "explain_query"] {
            for who in ["bob", "carol", "nobody"] {
                for q in [
                    format!("{term} e"),
                    format!("e {term}"),
                    format!("-{term} e"),
                    format!("(e {term})"),
                ] {
                    let x = json!({"query": q, "syntax": "zoekt"});
                    let e = tools::call(&core, &Principal::user(who), tool, &x, CancelToken::new())
                        .expect_err(&format!("{tool} {q:?} answered"));
                    // A negated term's rewrite keeps its `-` (backlog R60).
                    let mut want = want.clone();
                    if q.starts_with('-') {
                        let h = hint.replacen("write `\"", "write `-\"", 1);
                        want["error"]["hint"] = json!(h);
                    }
                    assert_eq!(e.to_json(), want, "{tool} {who} {q:?}");
                }
            }
        }
        // The callers that compile a query for its program only.
        let a: SearchCodeArgs =
            serde_json::from_value(json!({"query": format!("{term} e"), "syntax": "zoekt"}))
                .unwrap();
        assert_eq!(compile(&a).unwrap_err().to_json(), want, "{term}");
        assert_eq!(compile_unscoped(&a).unwrap_err().to_json(), want, "{term}");
        if !quotable {
            continue;
        }
        // The rewrite the hint gives, as it is given: a text search, the
        // answer of the same pattern, and `explain_query` shows the term
        // as the one content atom.
        let rewrite = hint
            .strip_prefix("to search for this text, write `")
            .and_then(|r| r.split_once("`; "))
            .map(|(r, _)| r)
            .unwrap_or_else(|| panic!("{term}: no rewrite in {hint}"));
        assert_eq!(rewrite, format!("\"{term}\""));
        let z = call(
            &all,
            "alice",
            &json!({"query": rewrite, "syntax": "zoekt", "case_sensitive": true,
                    "mode": "files", "k": null}),
        );
        let p = call(
            &all,
            "alice",
            &json!({"query": term, "regex": true, "mode": "files", "k": null}),
        );
        assert!(z.get("error").is_none(), "{term}: {z}");
        assert_eq!(z["results"], p["results"], "{term}");
        assert_eq!(z["complete"], json!(true), "{term}: {z}");
        let ex = tools::call(
            &all,
            &Principal::user("alice"),
            "explain_query",
            &json!({"query": rewrite, "syntax": "zoekt"}),
            CancelToken::new(),
        )
        .unwrap_or_else(|e| panic!("{term}: {}", e.to_json()));
        let atoms = ex.structured["results"]["atoms"].as_array().unwrap();
        assert_eq!(atoms.len(), 1, "{term}");
        assert_eq!(atoms[0]["pattern"], json!(term), "{term}");
    }
}

/// D63 item 5: the rev:-with-refs refusal reads the request alone, so it
/// is the same for every principal and comes before the lease.
#[test]
fn rev_with_refs_is_refused_before_any_lease() {
    use lanternfish_server::tools;
    let f = fixture();
    let core = ref_sets(&f.full.snap, Budgets::default());
    for tool in ["search_code", "explain_query"] {
        let mut seen = Vec::new();
        for who in ["bob", "carol", "nobody"] {
            for snap in [None, Some("garbage")] {
                let mut x = json!({"query": "rev:main x", "syntax": "zoekt", "refs": ["main"]});
                if let Some(s) = snap {
                    x["snapshot"] = json!(s);
                }
                let e = tools::call(&core, &Principal::user(who), tool, &x, CancelToken::new())
                    .unwrap_err();
                seen.push(tools::error_text(&e));
            }
        }
        assert!(seen.windows(2).all(|w| w[0] == w[1]), "{tool}: {seen:?}");
        assert!(seen[0].contains("invalid_argument"), "{tool}: {}", seen[0]);
        assert!(seen[0].contains("both set"), "{tool}: {}", seen[0]);
    }
    // What bob may not read is absent under rev: as under refs: the hidden
    // ref by name is the same `unknown_ref` entry as a ref that is not there.
    let hidden = |q: &str| {
        call(
            &core,
            "bob",
            &json!({"query": q, "syntax": "zoekt", "mode": "files", "k": null,
                    "scope": {"repos": ["fixtures/alpha"]}}),
        )
    };
    let a = hidden("rev:feature-x case:no e");
    let b = hidden("rev:nope case:no e");
    assert_eq!(a["results"], json!([]), "{a}");
    assert_eq!(
        a.to_string().replace("feature-x", "nope"),
        b.to_string(),
        "a hidden ref and an absent one differ"
    );
}

#[test]
fn refs_and_scope_parameters() {
    let f = fixture();
    let core = all_visible(&f.full.snap, Budgets::default());
    let refs_of = |v: &Value| -> BTreeSet<String> {
        v["results"]
            .as_array()
            .unwrap_or_else(|| panic!("{v}"))
            .iter()
            .map(|r| {
                format!(
                    "{}@{}",
                    r["repo"].as_str().unwrap(),
                    r["ref"].as_str().unwrap()
                )
            })
            .collect()
    };
    let a = |refs: Value, repos: Value| {
        let mut a = json!({"query": "e", "case_sensitive": false, "mode": "repo_counts"});
        if !refs.is_null() {
            a["refs"] = refs;
        }
        if !repos.is_null() {
            a["scope"] = json!({ "repos": repos });
        }
        call(&core, "alice", &a)
    };
    let alpha = json!(["fixtures/alpha"]);
    let s = |xs: &[&str]| {
        xs.iter()
            .map(|x| format!("fixtures/alpha@{x}"))
            .collect::<BTreeSet<_>>()
    };
    assert_eq!(
        refs_of(&a(Value::Null, alpha.clone())),
        s(&["refs/heads/main"])
    );
    assert_eq!(
        refs_of(&a(json!(["refs/heads/*"]), alpha.clone())),
        s(&[
            "refs/heads/feature-x",
            "refs/heads/main",
            "refs/heads/release-1.0"
        ])
    );
    assert_eq!(
        refs_of(&a(json!(["!refs/heads/*"]), alpha.clone())),
        s(&["refs/tags/v0.9", "refs/tags/v1.0"])
    );
    assert_eq!(
        refs_of(&a(
            json!(["refs/**", "!refs/tags/*", "!refs/heads/main"]),
            alpha.clone()
        )),
        s(&["refs/heads/feature-x", "refs/heads/release-1.0"])
    );
    assert_eq!(
        refs_of(&a(
            json!(["v1.0", "HEAD", "heads/feature-x"]),
            alpha.clone()
        )),
        s(&["refs/tags/v1.0", "refs/heads/main", "refs/heads/feature-x"])
    );
    // Unknown refs are skips echoing the caller's string.
    let r = a(json!(["nope", "refs/tags/x*"]), alpha.clone());
    let sk = r["skipped"].to_string();
    assert!(
        sk.contains(r#""ref":"nope""#) && sk.contains(r#""ref":"refs/tags/x*""#),
        "{sk}"
    );
    // R122 (absence audit A3): and the answer is not complete.
    assert_eq!(r["complete"], false);
    // Across repos, a ref that exists somewhere is not a skip.
    let r = a(json!(["release-1.0"]), Value::Null);
    assert_eq!(r["skipped"], json!([]), "{r}");
    assert_eq!(
        refs_of(&r),
        [
            "fixtures/alpha@refs/heads/release-1.0",
            "fixtures/alpha-fork@refs/heads/release-1.0"
        ]
        .into_iter()
        .map(String::from)
        .collect()
    );
    // Syntax errors are errors.
    assert_eq!(
        a(json!(["refs/heads/a..b"]), Value::Null)["error"]["code"],
        "invalid_ref"
    );
    // scope.path filters occurrences; repo: drops repos before skips.
    let m = call(
        &core,
        "alice",
        &json!({"query": "e", "case_sensitive": false, "refs": ["refs/**"], "k": null,
                "scope": {"path": "src/*.go"}}),
    );
    for row in m["results"].as_array().unwrap() {
        let p = row["path"].as_str().unwrap();
        assert!(
            p.starts_with("src/") && p.ends_with(".go") && !p[4..].contains('/'),
            "{p}"
        );
    }
    assert_eq!(
        call(
            &core,
            "alice",
            &json!({"query": "e", "scope": {"path": "./src"}})
        )["error"]["code"],
        "invalid_glob"
    );
}

#[test]
fn argument_errors() {
    let f = fixture();
    let core = all_visible(&f.full.snap, Budgets::default());
    for (a, code) in [
        (
            json!({"query": "x", "mode": "repo_counts", "per_repo_limit": 2}),
            "invalid_argument",
        ),
        (
            json!({"query": "x", "per_repo_limit": 0}),
            "invalid_argument",
        ),
        (
            json!({"query": "x", "per_repo_limit": 1_000_000}),
            "invalid_argument",
        ),
        (
            json!({"query": "x", "mode": "repo_counts", "k": 3}),
            "invalid_query",
        ),
        (json!({"query": "x", "k": 0}), "invalid_query"),
        (json!({"query": "x", "k": 1_000_000}), "invalid_query"),
        (
            json!({"query": "x", "mode": "files", "lines_per_file": 2}),
            "invalid_query",
        ),
        (
            json!({"query": "(?=x)y", "regex": true}),
            "unsupported_regex",
        ),
        (
            json!({"query": "x{1000}{1000}", "regex": true}),
            "regex_too_complex",
        ),
        (
            json!({"query": "branch:main x", "syntax": "zoekt"}),
            "unsupported_query",
        ),
        (
            json!({"query": "file:x", "syntax": "zoekt"}),
            "invalid_query",
        ),
        (json!({"query": "x", "refs": ["a b"]}), "invalid_ref"),
        (
            json!({"query": "x", "scope": {"repos": ["/abs"]}}),
            "invalid_repo",
        ),
    ] {
        assert_eq!(call(&core, "alice", &a)["error"]["code"], code, "{a}");
    }
    let bad: Result<SearchCodeArgs, _> =
        serde_json::from_value(json!({"query": "x", "principal": "bob"}));
    assert!(bad.is_err(), "unknown fields are refused");
}

#[test]
fn lines_per_file_and_line_cuts_are_reported() {
    let f = fixture();
    let core = all_visible(&f.full.snap, Budgets::default());
    let v = call(
        &core,
        "alice",
        &json!({"query": "err", "refs": ["refs/**"], "k": null, "lines_per_file": 1}),
    );
    let mut omitted = 0;
    for row in v["results"].as_array().unwrap() {
        assert!(row["lines"].as_array().unwrap().len() <= 1);
        let n = row["match_count"].as_u64().unwrap();
        assert_eq!(row["lines_omitted"].as_u64().unwrap_or(0), n - 1);
        omitted += n - 1;
    }
    assert!(omitted > 0);
    let v = call(
        &core,
        "alice",
        &json!({"query": "NEEDLE_IN_LONG_LINE", "refs": ["refs/**"]}),
    );
    let row = &v["results"][0];
    assert_eq!(row["cut_lines"], 1);
    assert_eq!(
        row["lines"][0][1].as_str().unwrap().len(),
        Budgets::default().line_bytes
    );
}

// ------------------------------------------------------- budgets and caps

#[test]
fn verification_budget_is_reported_never_silent() {
    let f = fixture();
    let full = all_visible(&f.full.snap, Budgets::default());
    let tight = all_visible(
        &f.full.snap,
        Budgets {
            verify_bytes_interactive: 4 << 10,
            verify_bytes_batch: 4 << 10,
            ..Budgets::default()
        },
    );
    // Rescoped (R107): case-sensitive, as "e" (any case) matches edge's
    // file at a non-UTF-8 path; edge's large files still meet the budget.
    let a = json!({"query": "e", "case_sensitive": true, "refs": ["refs/**"], "k": null});
    let all = call(&full, "alice", &a);
    let cut = call(&tight, "alice", &a);
    assert_eq!(all["complete"], true);
    assert_eq!(cut["complete"], false);
    assert_eq!(cut["truncation_reason"]["kind"], "budget");
    assert_eq!(cut["exact_topk"], false);
    // What was returned is true, and every unreturned group is counted.
    let got = match_keys(&cut);
    let truth = match_keys(&all);
    assert!(got.iter().all(|(k, v)| truth.get(k) == Some(v)));
    let returned = file_counts(got.into_keys()).len() as u64;
    let skipped: u64 = cut["skipped"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|s| s["reason"] == "budget")
        .map(|s| s["count"].as_u64().unwrap())
        .sum();
    assert!(returned + skipped >= file_counts(truth.into_keys()).len() as u64);
    // repo_counts marks the cut refs inexact.
    let mut c = a.clone();
    c["mode"] = json!("repo_counts");
    c.as_object_mut().unwrap().remove("k");
    let rc = call(&tight, "alice", &c);
    assert_eq!(rc["complete"], false);
    let inexact: Vec<&Value> = rc["results"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|r| r["exact"] == false)
        .collect();
    assert!(!inexact.is_empty());
    for s in rc["skipped"].as_array().unwrap() {
        assert!(
            inexact
                .iter()
                .any(|r| r["repo"] == s["scope"]["repo"] && r["ref"] == s["scope"]["ref"]),
            "{s}"
        );
    }
}

#[test]
fn response_cap_truncates_with_a_reason() {
    let f = fixture();
    let full = all_visible(&f.full.snap, Budgets::default());
    let capped = all_visible(
        &f.full.snap,
        Budgets {
            response_bytes: 2 << 10,
            ..Budgets::default()
        },
    );
    let a = json!({"query": "e", "case_sensitive": false, "refs": ["refs/**"], "k": null});
    let all = call(&full, "alice", &a);
    let cut = call(&capped, "alice", &a);
    assert_eq!(cut["complete"], false);
    assert_eq!(cut["truncation_reason"]["kind"], "cap");
    let rows = cut["results"].as_array().unwrap();
    assert!(!rows.is_empty());
    assert_eq!(rows[..], all["results"].as_array().unwrap()[..rows.len()]);
}

/// Context (web-ui.md §16.2) never displaces a row or a matched line and
/// never changes the envelope: with context, every field but the rows'
/// context fields equals the call without it, under budgets from roomy to
/// tight enough to cut; `context: 0` is byte-identical to no context; the
/// rows from the one flagged `context_cut` on have no context; context
/// lines are the file's own lines near shown matches and never matches.
#[test]
fn context_is_cut_before_matches_and_leaves_the_envelope_alone() {
    let f = fixture();
    let strip = |v: &Value| {
        let mut v = v.clone();
        for r in v["results"].as_array_mut().into_iter().flatten() {
            let o = r.as_object_mut().unwrap();
            o.remove("context");
            o.remove("context_cut");
            o.remove("context_cut_lines");
        }
        v
    };
    let (mut flagged, mut with_ctx) = (0, 0);
    for rb in [256 << 10, 6 << 10, 3 << 10, 1 << 10, 300] {
        let c = all_visible(
            &f.full.snap,
            Budgets {
                response_bytes: rb,
                ..Budgets::default()
            },
        );
        for q in ["e", "HttpClient", "func", "return"] {
            for lpf in [None, Some(1)] {
                let mut base = json!({"query": q, "refs": ["refs/**"], "k": 50});
                if let Some(l) = lpf {
                    base["lines_per_file"] = json!(l);
                }
                let plain = call(&c, "alice", &base);
                let mut zero = base.clone();
                zero["context"] = json!(0);
                assert_eq!(
                    serde_json::to_string(&call(&c, "alice", &zero)).unwrap(),
                    serde_json::to_string(&plain).unwrap()
                );
                for n in [1, 2, 5] {
                    let mut a = base.clone();
                    a["context"] = json!(n);
                    let got = call(&c, "alice", &a);
                    assert_eq!(strip(&got), plain, "rb={rb} {a}");
                    let rows = got["results"].as_array().unwrap();
                    let mut cut = false;
                    for r in rows {
                        if r["context_cut"] == json!("response_size") {
                            assert!(!cut, "one flag only");
                            cut = true;
                            flagged += 1;
                        }
                        let ctx = r["context"].as_array();
                        if cut {
                            assert!(ctx.is_none(), "no context from the flag on: {r}");
                            continue;
                        }
                        let shown: Vec<u64> = r["lines"]
                            .as_array()
                            .unwrap()
                            .iter()
                            .map(|l| l[0].as_u64().unwrap())
                            .collect();
                        for l in ctx.into_iter().flatten() {
                            with_ctx += 1;
                            let no = l[0].as_u64().unwrap();
                            assert!(
                                !shown.contains(&no),
                                "a context line is never a shown match"
                            );
                            assert!(
                                shown.iter().any(|s| s.abs_diff(no) <= n),
                                "context lies within n of a shown match: {r}"
                            );
                        }
                    }
                    let len = serde_json::to_vec(&got["results"]).unwrap().len();
                    let plain_len = serde_json::to_vec(&plain["results"]).unwrap().len();
                    assert!(
                        len <= rb.max(plain_len) + r#","context_cut":"response_size""#.len(),
                        "rb={rb}: results {len} bytes"
                    );
                }
            }
        }
    }
    assert!(flagged > 0, "the budgets must cut context");
    assert!(with_ctx > 0, "some context must be shown");
}

/// Context lines are the file's own lines: an exhaustive check against
/// the fixture contents for one query, and the mode refusals.
#[test]
fn context_lines_are_the_files_lines() {
    let f = fixture();
    let c = all_visible(&f.full.snap, Budgets::default());
    let got = call(
        &c,
        "alice",
        &json!({"query": "HttpClient", "refs": ["refs/**"], "k": 20, "context": 2}),
    );
    let mut checked = 0;
    for r in got["results"].as_array().unwrap() {
        let read = lanternfish_server::tools::call(
            &c,
            &Principal::user("alice"),
            "read_file",
            &json!({"repo": r["repo"], "ref": r["ref"], "path": r["path"]}),
            CancelToken::new(),
        )
        .unwrap();
        let lines = read.structured["results"]["lines"]
            .as_array()
            .unwrap()
            .clone();
        for l in r["context"].as_array().into_iter().flatten() {
            let no = l[0].as_u64().unwrap() as usize;
            assert_eq!(lines[no - 1][1], l[1], "{r}");
            checked += 1;
        }
    }
    assert!(checked > 0);
    for (a, want) in [
        (
            json!({"query": "x", "mode": "files", "context": 1}),
            "context applies to mode matches only",
        ),
        (
            json!({"query": "x", "mode": "repo_counts", "context": 1}),
            "context applies to mode matches only",
        ),
        (json!({"query": "x", "context": 6}), "context: 0 to 5"),
    ] {
        let e = call(&c, "alice", &a);
        assert!(e["error"].to_string().contains(want), "{e}");
    }
}

// ------------------------------------------- restricted-corpus oracle

/// Replace each distinct snapshot token by its first-appearance index.
fn normalize(seq: &mut [Value]) {
    let mut seen: Vec<String> = Vec::new();
    for v in seq {
        if let Some(t) = v.get("snapshot").and_then(Value::as_str).map(String::from) {
            let i = seen.iter().position(|x| *x == t).unwrap_or_else(|| {
                seen.push(t.clone());
                seen.len() - 1
            });
            v["snapshot"] = json!(format!("T{i}"));
        }
    }
}

fn leak_battery(n: usize) -> Vec<Value> {
    let mut queries: Vec<(String, &str, Option<bool>, Option<bool>)> = battery()
        .into_iter()
        .map(|q| {
            (
                q.pattern,
                "pattern",
                Some(q.is_regex),
                Some(q.case_sensitive),
            )
        })
        .collect();
    for s in [
        "case:yes Handler -test",
        "retries or feature",
        r"case:yes (file:\.go$ or file:\.rs$) func",
        "repo:fork e",
        "-repo:alpha$ main",
        "lang:go err",
        "select:repo e",
        "case:yes HttpClient file:vendor",
        "case:yes package -(main or http)",
        "stop or Kelvin",
    ] {
        queries.push((s.to_string(), "zoekt", None, None));
    }
    let refs = [
        Value::Null,
        json!(["refs/**"]),
        json!(["main"]),
        json!(["feature-x"]),
        json!(["refs/heads/*"]),
        json!(["!refs/tags/*"]),
        json!(["v1.0", "refs/heads/feature-x"]),
        json!(["nope"]),
        json!(["HEAD", "release-1.0"]),
    ];
    let repos = [
        Value::Null,
        json!(["fixtures/alpha"]),
        json!(["fixtures/alpha-fork"]),
        json!(["alpha-fork"]),
        json!(["alpha"]),
        json!(["fixtures/alpha", "fixtures/nope"]),
        json!([]),
    ];
    let paths = [
        Value::Null,
        json!("src/**"),
        json!("**/*.go"),
        json!("{README.md,go.mod}"),
    ];
    let modes: [(&str, Option<Value>); 6] = [
        ("matches", Some(json!(1))),
        ("matches", Some(json!(3))),
        ("matches", Some(Value::Null)),
        ("matches", None),
        ("files", Some(json!(2))),
        ("repo_counts", None),
    ];
    let mut rng = rand_chacha::ChaCha8Rng::seed_from_u64(0x005e_edd8);
    let mut out = Vec::new();
    for i in 0..n {
        // The first pass covers every query with all refs, exhaustively.
        let (qs, syntax, re, cs) = &queries[i % queries.len()];
        let mut a = json!({"query": qs, "syntax": syntax});
        if let Some(re) = re {
            a["regex"] = json!(re);
        }
        if let Some(cs) = cs {
            a["case_sensitive"] = json!(cs);
        }
        if i < queries.len() {
            a["refs"] = json!(["refs/**"]);
            a["k"] = Value::Null;
            out.push(a);
            continue;
        }
        let (mode, k) = &modes[rng.random_range(0..modes.len())];
        a["mode"] = json!(mode);
        if let Some(k) = k {
            a["k"] = k.clone();
        }
        let r = &refs[rng.random_range(0..refs.len())];
        if !r.is_null() {
            a["refs"] = r.clone();
        }
        let mut scope = serde_json::Map::new();
        let rp = &repos[rng.random_range(0..repos.len())];
        if !rp.is_null() {
            scope.insert("repos".into(), rp.clone());
        }
        let p = &paths[rng.random_range(0..paths.len())];
        if !p.is_null() {
            scope.insert("path".into(), p.clone());
        }
        if !scope.is_empty() {
            a["scope"] = Value::Object(scope);
        }
        if *mode == "matches" && rng.random_bool(0.2) {
            a["lines_per_file"] = json!(1);
        }
        if *mode != "repo_counts" && rng.random_bool(0.3) {
            a["per_repo_limit"] = json!(rng.random_range(1..=3));
        }
        // Context (web-ui.md §16.2) on a third of the matches calls, with
        // no extra draw so the rest of the battery is unchanged.
        if *mode == "matches" && i % 3 == 0 {
            a["context"] = json!(i % 6);
        }
        out.push(a);
    }
    out
}

fn restricted_oracle(who: &str, restricted: &Built) {
    let f = fixture();
    let budgets = [
        Budgets::default(),
        Budgets {
            verify_bytes_interactive: 2 << 10,
            verify_bytes_batch: 3 << 10,
            ..Budgets::default()
        },
        Budgets {
            verify_bytes_interactive: 300,
            verify_bytes_batch: 600,
            response_bytes: 1 << 10,
            ..Budgets::default()
        },
        Budgets {
            verify_bytes_interactive: 40 << 10,
            verify_bytes_batch: 40 << 10,
            response_bytes: 3 << 10,
            ..Budgets::default()
        },
    ];
    let battery = leak_battery(700);
    let mut cuts = 0;
    for b in budgets {
        let a = ref_sets(&f.full.snap, b);
        let r = all_visible(&restricted.snap, b);
        let mut sa: Vec<Value> = battery.iter().map(|x| call(&a, who, x)).collect();
        let mut sr: Vec<Value> = battery.iter().map(|x| call(&r, "anyone", x)).collect();
        normalize(&mut sa);
        normalize(&mut sr);
        for ((x, va), vr) in battery.iter().zip(&sa).zip(&sr) {
            assert_eq!(va, vr, "{who} budgets={b:?} args={x}");
            if va["truncation_reason"]["kind"] == "budget"
                || va["truncation_reason"]["kind"] == "cap"
            {
                cuts += 1;
            }
        }
    }
    assert!(
        cuts > 0,
        "{who}: the battery must exercise budget and cap cuts"
    );
}

#[test]
fn restricted_oracle_bob() {
    restricted_oracle("bob", fixture().bob());
}

#[test]
fn restricted_oracle_carol() {
    restricted_oracle("carol", fixture().carol());
}

/// A private-only token: zero hits, complete, identical to a token that
/// exists nowhere.
#[test]
fn private_only_content_is_absent_for_bob() {
    let f = fixture();
    let a = ref_sets(&f.full.snap, Budgets::default());
    let alice = all_visible(&f.full.snap, Budgets::default());
    // Pick a line that exists only on refs bob cannot see.
    let bob_lines: BTreeSet<String> = rg_truth(f.bob(), &q("[a-z]+", true, false))
        .into_values()
        .collect();
    let private = rg_truth(&f.full, &q("[a-z]+", true, false))
        .into_iter()
        .find(|(k, v)| {
            !bob_sees(&k.0, &k.1)
                && v.len() > 8
                && !bob_lines.iter().any(|b| b.contains(v.as_str()))
        })
        .map(|(_, v)| v)
        .expect("a private-only line");
    let args = json!({"query": private, "refs": ["refs/**"], "k": null});
    let seen = call(&alice, "alice", &args);
    assert!(!seen["results"].as_array().unwrap().is_empty());
    let mut b1 = call(&a, "bob", &args);
    let mut b2 = call(
        &a,
        "bob",
        &json!({"query": "zz-no-such-line-zz", "refs": ["refs/**"], "k": null}),
    );
    assert_eq!(b1["results"], json!([]));
    assert_eq!(b1["complete"], true);
    b1["snapshot"] = json!("T");
    b2["snapshot"] = json!("T");
    assert_eq!(b1, b2);
}

/// LOW 4 (design §17.1): an empty `refs` or `scope.repos` list is refused
/// with `invalid_argument` by every tool that takes one, before any lease
/// or visibility work, so the answer depends on the request alone.
#[test]
fn empty_lists_are_refused() {
    use lanternfish_server::tools;
    let f = fixture();
    let a = ref_sets(&f.full.snap, Budgets::default());
    let cases = [
        ("search_code", json!({"query": "x", "refs": []})),
        ("search_code", json!({"query": "x", "scope": {"repos": []}})),
        (
            "search_code",
            json!({"query": "x", "mode": "repo_counts", "refs": []}),
        ),
        ("explain_query", json!({"query": "x", "refs": []})),
        (
            "explain_query",
            json!({"query": "x", "scope": {"repos": []}}),
        ),
        ("glob", json!({"pattern": "**", "refs": []})),
        ("glob", json!({"pattern": "**", "scope": {"repos": []}})),
        (
            "where_else",
            json!({"target": {"snippet": "x"}, "scope": {"repos": []}}),
        ),
        (
            "where_else",
            json!({"target": {"snippet": "x"}, "refs": []}),
        ),
    ];
    for (tool, args) in &cases {
        let mut seen = Vec::new();
        // Same answer for every principal, with or without a garbage
        // snapshot (the refusal comes before the lease).
        for who in ["bob", "carol", "nobody"] {
            for snap in [None, Some("garbage")] {
                let mut x = args.clone();
                if let Some(s) = snap {
                    x["snapshot"] = json!(s);
                }
                let e = tools::call(&a, &Principal::user(who), tool, &x, CancelToken::new())
                    .unwrap_err();
                seen.push(tools::error_text(&e));
            }
        }
        assert!(seen.windows(2).all(|w| w[0] == w[1]), "{tool}: {seen:?}");
        assert!(seen[0].contains("invalid_argument"), "{tool}: {}", seen[0]);
        assert!(seen[0].contains("is empty"), "{tool}: {}", seen[0]);
    }
    // The schemas say so.
    for d in tools::definitions() {
        let props = &d["inputSchema"]["properties"];
        if props.get("refs").is_some() {
            assert_eq!(props["refs"]["minItems"], json!(1), "{}", d["name"]);
        }
        if let Some(r) = props
            .get("scope")
            .and_then(|s| s["properties"].get("repos"))
        {
            assert_eq!(r["minItems"], json!(1), "{}", d["name"]);
        }
    }
}

// --------------------------------------------------------- per_repo_limit

type Row = (String, String, String);

fn file_rows(v: &Value) -> Vec<Row> {
    v["results"]
        .as_array()
        .unwrap_or_else(|| panic!("{v}"))
        .iter()
        .map(|r| {
            (
                r["repo"].as_str().unwrap().to_string(),
                r["ref"].as_str().unwrap().to_string(),
                r["path"].as_str().unwrap().to_string(),
            )
        })
        .collect()
}

fn repo_caps(v: &Value) -> BTreeSet<String> {
    v["skipped"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|s| s["reason"] == "repo_cap")
        .map(|s| {
            assert!(s.get("count").is_none(), "{s}");
            assert!(s["scope"].get("ref").is_none(), "{s}");
            s["scope"]["repo"].as_str().unwrap().to_string()
        })
        .collect()
}

/// Truth for `per_repo_limit` N (design §17.2): per repo, the first N
/// groups of the exhaustive canonical answer; then the first k of what
/// survives. Repos with more than N groups are capped.
fn capped_truth(all: &[Row], n: usize) -> (Vec<Row>, BTreeSet<String>) {
    let mut per: BTreeMap<&str, usize> = BTreeMap::new();
    let mut keep = Vec::new();
    let mut capped = BTreeSet::new();
    for r in all {
        let c = per.entry(&r.0).or_default();
        *c += 1;
        if *c <= n {
            keep.push(r.clone());
        } else {
            capped.insert(r.0.clone());
        }
    }
    (keep, capped)
}

#[test]
fn per_repo_limit_is_the_first_n_groups_of_each_repo() {
    let f = fixture();
    let core = all_visible(&f.full.snap, Budgets::default());
    let mut capped_seen = 0;
    let mut exact_n_seen = 0;
    for q in battery() {
        for refs in [json!(["refs/**"]), Value::Null] {
            let mut base = json!({"query": q.pattern, "regex": q.is_regex,
                "case_sensitive": q.case_sensitive, "mode": "files", "k": null});
            if !refs.is_null() {
                base["refs"] = refs.clone();
            }
            let all = call(&core, "alice", &base);
            if all.get("error").is_some() {
                continue;
            }
            // R107: a match in the file at a non-UTF-8 path is disclosed.
            let hit = query_hits_non_utf8(&q);
            assert_eq!(all["complete"], !hit, "{base}");
            assert_eq!(
                non_utf8::entries(&all["skipped"]),
                non_utf8::want(hit),
                "{base}"
            );
            let all = file_rows(&all);
            for n in 1..=4usize {
                let (keep, capped) = capped_truth(&all, n);
                let mut per: BTreeMap<&str, usize> = BTreeMap::new();
                for r in &all {
                    *per.entry(&r.0).or_default() += 1;
                }
                exact_n_seen += per.values().filter(|&&c| c == n).count();
                for k in [None, Some(1usize), Some(2), Some(5), Some(50)] {
                    for mode in ["files", "matches"] {
                        let mut a = base.clone();
                        a["per_repo_limit"] = json!(n);
                        a["mode"] = json!(mode);
                        a["k"] = k.map_or(Value::Null, |k| json!(k));
                        let v = call(&core, "alice", &a);
                        let want: Vec<Row> =
                            keep.iter().take(k.unwrap_or(usize::MAX)).cloned().collect();
                        assert_eq!(file_rows(&v), want, "{a}");
                        let over_k = k.is_some_and(|k| keep.len() > k);
                        let kind = &v["truncation_reason"]["kind"];
                        if over_k {
                            assert_eq!(kind, "k_limit", "{a}: {v}");
                            // Every repo_cap entry is a real cap.
                            assert!(repo_caps(&v).is_subset(&capped), "{a}: {v}");
                        } else {
                            // Nothing stopped early: every capped repo, and
                            // only those, is reported.
                            assert_eq!(repo_caps(&v), capped, "{a}: {v}");
                            if capped.is_empty() {
                                assert_eq!(v["complete"], !hit, "{a}: {v}");
                                assert!(kind.is_null(), "{a}: {v}");
                            } else {
                                capped_seen += 1;
                                assert_eq!(kind, "repo_cap", "{a}: {v}");
                            }
                        }
                        assert_eq!(
                            v["complete"],
                            json!(!over_k && capped.is_empty() && !hit),
                            "{a}"
                        );
                        assert_eq!(non_utf8::entries(&v["skipped"]), non_utf8::want(hit), "{a}");
                        assert_eq!(v["exact_topk"], json!(repo_caps(&v).is_empty()), "{a}: {v}");
                    }
                }
            }
        }
    }
    assert!(capped_seen > 0 && exact_n_seen > 0);
}

/// Under a small verification budget, `per_repo_limit` never returns a
/// group that is not a match, never more than N per repo, and the cut is
/// reported (`budget` wins over `repo_cap`).
#[test]
fn per_repo_limit_under_a_budget_is_never_silent() {
    let f = fixture();
    let full = all_visible(&f.full.snap, Budgets::default());
    let mut cuts = 0;
    for cap in [300u64, 1 << 10, 3 << 10] {
        let tight = all_visible(
            &f.full.snap,
            Budgets {
                verify_bytes_interactive: cap,
                verify_bytes_batch: cap,
                ..Budgets::default()
            },
        );
        for q in battery() {
            let base = json!({"query": q.pattern, "regex": q.is_regex,
                "case_sensitive": q.case_sensitive, "mode": "files", "k": null,
                "refs": ["refs/**"]});
            let all = call(&full, "alice", &base);
            if all.get("error").is_some() {
                continue;
            }
            let all: BTreeSet<Row> = file_rows(&all).into_iter().collect();
            for n in 1..=3usize {
                let mut a = base.clone();
                a["per_repo_limit"] = json!(n);
                let v = call(&tight, "alice", &a);
                let got = file_rows(&v);
                let mut per: BTreeMap<&str, usize> = BTreeMap::new();
                for r in &got {
                    assert!(all.contains(r), "{a}: {r:?}");
                    *per.entry(&r.0).or_default() += 1;
                }
                assert!(per.values().all(|&c| c <= n), "{a}: {v}");
                if v["truncation_reason"]["kind"] == "budget" {
                    cuts += 1;
                    assert_eq!(v["complete"], false);
                    assert_eq!(v["exact_topk"], false);
                    assert!(
                        v["skipped"]
                            .as_array()
                            .unwrap()
                            .iter()
                            .any(|s| s["reason"] == "budget")
                    );
                }
            }
        }
    }
    assert!(cuts > 0, "the budgets must cut");
}

/// A hidden-ref group that sorts first never takes a slot: bob cannot see
/// alpha's `feature-x`, which sorts before `main`, and his answer equals
/// the one on an index of only his refs.
#[test]
fn per_repo_limit_hidden_groups_take_no_slot() {
    let f = fixture();
    let a = ref_sets(&f.full.snap, Budgets::default());
    let r = all_visible(&f.bob().snap, Budgets::default());
    let alice = all_visible(&f.full.snap, Budgets::default());
    let mut hidden_first = 0;
    for q in battery() {
        for n in 1..=2 {
            let args = json!({"query": q.pattern, "regex": q.is_regex,
                "case_sensitive": q.case_sensitive, "mode": "files", "k": null,
                "refs": ["refs/**"], "per_repo_limit": n, "scope": {"repos": ["fixtures/alpha"]}});
            let mut va = call(&a, "bob", &args);
            let mut vr = call(&r, "bob", &args);
            va["snapshot"] = json!("T");
            vr["snapshot"] = json!("T");
            assert_eq!(va, vr, "{args}");
            let al = call(&alice, "alice", &args);
            if al.get("error").is_none()
                && file_rows(&al)
                    .first()
                    .is_some_and(|r| r.1 == "refs/heads/feature-x")
            {
                hidden_first += 1;
                assert!(file_rows(&va).iter().all(|r| r.1 != "refs/heads/feature-x"));
            }
        }
    }
    assert!(
        hidden_first > 0,
        "some query must have a hidden group first"
    );
}

/// R99: `lfrg` (crates/lanternfish-client, `search::AMBIGUOUS_HINT`)
/// reads an `unknown_ref` skip whose hint starts with
/// `ambiguous shorthand` as "this `owner/name` names more than one
/// visible repository", a shortfall for its positional `REPO/PATH`
/// reading; any other `unknown_ref` hint it ignores there. Changing this
/// hint's start silently turns that shortfall into a false negative in
/// the client: change both together (design `rg-client.md` §4.1a, §11).
/// Only visible repositories make a shorthand ambiguous.
#[test]
fn ambiguous_shorthand_hint_is_pinned_for_lfrg() {
    let dir = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).unwrap();
    let mut m = fixtures::build(&dir.path().join("fixtures")).unwrap();
    let alpha = m
        .repos
        .iter()
        .find(|r| r.repo_id == "fixtures/alpha")
        .unwrap()
        .clone();
    for id in ["h1/acme/alpha", "h2/acme/alpha"] {
        let mut r = alpha.clone();
        r.repo_id = id.to_string();
        m.repos.push(r);
    }
    m.repos.sort_by(|a, b| a.repo_id.cmp(&b.repo_id));
    let idx = dir.path().join("idx");
    std::fs::create_dir_all(&idx).unwrap();
    SpikeEngine::legacy_d2().index(&m, &idx).unwrap();
    let snap: Arc<dyn IndexSnapshot> = Arc::new(SpikeSnapshot::open(&m, &idx, 1).unwrap());
    let args = json!({"query": "alpha", "mode": "files", "scope": {"repos": ["acme/alpha"]}});

    let r = call(&all_visible(&snap, Budgets::default()), "alice", &args);
    let sk = r["skipped"].as_array().expect("skipped");
    assert_eq!(sk.len(), 1, "{r}");
    assert_eq!(sk[0]["reason"], "unknown_ref", "{r}");
    assert_eq!(sk[0]["scope"]["repo"], "acme/alpha", "{r}");
    let hint = sk[0]["suggested"]["hint"].as_str().unwrap();
    assert!(
        hint.starts_with("ambiguous shorthand; use one of: "),
        "lfrg depends on this prefix: {hint}"
    );
    assert!(
        hint.contains("h1/acme/alpha") && hint.contains("h2/acme/alpha"),
        "{hint}"
    );

    // One of the two hidden: the shorthand names the visible one alone.
    let v =
        RefSetVisibility::from_rules([("dave", &["h1/acme/alpha"][..])], clock().now()).unwrap();
    let r = call(&core(&snap, Arc::new(v), Budgets::default()), "dave", &args);
    let text = r.to_string();
    assert!(!text.contains("ambiguous"), "{r}");
    assert!(!text.contains("h2/acme/alpha"), "{r}");
    assert!(text.contains("h1/acme/alpha"), "{r}");
}
