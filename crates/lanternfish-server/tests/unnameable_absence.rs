//! R121 (R117 review M1, design decision): an absence answer under a
//! ref glob (or every ref) of a repo whose code host advertised refs
//! lanternfish cannot name is not complete. Those refs were never
//! searched, so "nothing found" (no rows, or an absence verdict) says
//! `complete: false` with the `refs_unnameable` entry, and its count, as
//! the reason. An answer that found something, or a request naming exact
//! refs, keeps the entry informational (R117).
//!
//! Hidden equals absent: the count and the reason describe visible repos
//! only, and a hidden repo with unnameable refs answers byte for byte as
//! a repo that does not exist.
//!
//! The pending view is built here by hand, as in `nav_pending.rs`; the
//! daemon builds it from its store (and fills `unnameable_refs` only for
//! a reader of the whole repo).

#[path = "support/fixture_dir.rs"]
mod fixture_dirs;

#[path = "support/corpus.rs"]
mod corpus;

use std::sync::{Arc, OnceLock};

use corpus::{RepoSpec, build_graph, make_corpus};
use lanternfish_core::Engine;
use lanternfish_index::SpikeEngine;
use lanternfish_index::nav::NavBuild;
use lanternfish_server::admission::CancelToken;
use lanternfish_server::clock::{Clock, ManualClock};
use lanternfish_server::core::{Core, CoreConfig};
use lanternfish_server::deps::DepsDb;
use lanternfish_server::principal::Principal;
use lanternfish_server::snapshot::{IndexSnapshot, SpikeSnapshot, StaticSource};
use lanternfish_server::tools;
use lanternfish_server::toolset::{Arm, Toolset};
use lanternfish_server::visibility::{PendingView, RefSetVisibility, Visibility, VisibleView};
use serde_json::{Value, json};

const TARGET: &str = "target";
const API: &str = "h/acme/api";
const LIB: &str = "h/acme/lib";
/// Hidden from the target (or, in the other corpus, absent).
const HID: &str = "h/acme/hid";
/// Unnameable refs of the visible api repo.
const N_API: u32 = 3;
/// Unnameable refs of the hidden repo: never told.
const N_HID: u32 = 7;

const MAIN_GO: &str = "package main\n\nfunc parseConfig() error { return nil }\n";

fn specs(with_hidden: bool) -> Vec<RepoSpec> {
    let mut v: Vec<RepoSpec> = vec![
        (
            API,
            "main",
            vec![
                ("main", vec![("src/main.go", MAIN_GO.into())]),
                (
                    "dev",
                    vec![("src/main.go", MAIN_GO.replace("parse", "load"))],
                ),
            ],
        ),
        (
            LIB,
            "main",
            vec![("main", vec![("lib.go", MAIN_GO.replace("main", "lib"))])],
        ),
    ];
    if with_hidden {
        v.push((
            HID,
            "main",
            vec![(
                "main",
                vec![("hid.go", "package hid\n// HIDDENWORD\n".into())],
            )],
        ));
    }
    v
}

#[derive(Debug)]
struct Unnameable {
    inner: RefSetVisibility,
    pending: PendingView,
}

impl Visibility for Unnameable {
    fn view(&self, p: &Principal, snap: &dyn IndexSnapshot) -> anyhow::Result<VisibleView> {
        Ok(self
            .inner
            .view(p, snap)?
            .with_pending(snap, self.pending.clone()))
    }
}

struct Fx {
    _dir: tempfile::TempDir,
    snap: Arc<dyn IndexSnapshot>,
    graph: std::path::PathBuf,
}

fn build(with_hidden: bool) -> Fx {
    let dir = fixture_dirs::static_tempdir();
    let m = make_corpus(
        &dir.path().join("mirrors"),
        "unnameable",
        specs(with_hidden),
    );
    let idx = dir.path().join("idx");
    std::fs::create_dir_all(&idx).unwrap();
    let nb = NavBuild::in_process();
    let scheme = nb.scheme();
    SpikeEngine::legacy_d2()
        .with_nav(nb)
        .index(&m, &idx)
        .unwrap();
    let snap = SpikeSnapshot::open(&m, &idx, 1)
        .unwrap()
        .with_nav(scheme)
        .unwrap();
    let graph = build_graph(&m, &dir.path().join("deps.db"));
    Fx {
        _dir: dir,
        snap: Arc::new(snap),
        graph,
    }
}

/// The corpus with the hidden repo.
fn fx() -> &'static Fx {
    static F: OnceLock<Fx> = OnceLock::new();
    F.get_or_init(|| build(true))
}

/// The same corpus without it.
fn fx_absent() -> &'static Fx {
    static F: OnceLock<Fx> = OnceLock::new();
    F.get_or_init(|| build(false))
}

/// The target sees every ref of api and lib's main; never the hidden repo.
/// `unnameable`: repo → count in the pending view.
fn core_of(f: &Fx, unnameable: &[(&str, u32)]) -> Core {
    let rules: &[&str] = &["h/acme/api", "h/acme/lib@refs/heads/main"];
    let pending = PendingView {
        unnameable_refs: unnameable
            .iter()
            .map(|(r, n)| ((*r).to_string(), *n))
            .collect(),
        ..PendingView::default()
    };
    let vis = Unnameable {
        inner: RefSetVisibility::from_rules([(TARGET, rules)], ManualClock::fixed().now()).unwrap(),
        pending,
    };
    Core::with_config(
        Arc::new(StaticSource::new(f.snap.clone())),
        Arc::new(vis),
        Arc::new(ManualClock::fixed()),
        CoreConfig {
            toolset: Toolset::new(Arm::Full, Some(DepsDb::open(&f.graph).unwrap()))
                .unwrap()
                .with_nav(true)
                .unwrap(),
            ..Default::default()
        },
    )
}

fn core() -> Core {
    core_of(fx(), &[(API, N_API), (HID, N_HID)])
}

fn call(core: &Core, tool: &str, args: &Value) -> Value {
    tools::call(
        core,
        &Principal::user(TARGET),
        tool,
        args,
        CancelToken::new(),
    )
    .map(|o| o.structured)
    .unwrap_or_else(|e| panic!("{tool} {args}: {}", e.to_json()))
}

/// The answer's `refs_unnameable` entries.
fn unnameable(v: &Value) -> Vec<Value> {
    v["skipped"]
        .as_array()
        .unwrap_or_else(|| panic!("{v}"))
        .iter()
        .filter(|s| s["reason"] == "refs_unnameable")
        .cloned()
        .collect()
}

/// The one `refs_unnameable` entry, of the api repo, with its count.
fn told_api(v: &Value) {
    let e = unnameable(v);
    assert_eq!(e.len(), 1, "{v}");
    assert_eq!(e[0]["scope"], json!({"repo": API}), "{v}");
    assert_eq!(e[0]["count"], json!(N_API), "{v}");
}

/// Absence under a glob: `complete: false`, `refs_unnameable` the reason
/// (the only entry, no truncation). Every tool that answers "nothing
/// found" over a ref glob.
#[test]
fn absence_under_a_glob_is_not_complete() {
    let c = core();
    let mut wrong = Vec::new();
    for (tool, a) in [
        (
            "search_code",
            json!({"query": "NoSuchThingAnywhere", "k": null, "refs": ["refs/heads/**"]}),
        ),
        (
            "search_code",
            json!({"query": "NoSuchThingAnywhere", "k": null,
                   "scope": {"repos": [API]}, "refs": ["refs/**"]}),
        ),
        (
            "search_code",
            json!({"query": "NoSuchThingAnywhere", "k": null,
                   "scope": {"repos": [API]}, "refs": ["!refs/tags/**"]}),
        ),
        (
            "search_code",
            json!({"query": "NoSuchThingAnywhere", "mode": "repo_counts",
                   "refs": ["refs/heads/*"]}),
        ),
        (
            "glob",
            json!({"pattern": "**/*.rs", "scope": {"repos": [API]}, "refs": ["refs/**"]}),
        ),
        // where_else's default refs are every ref.
        (
            "where_else",
            json!({"target": {"snippet": "NoSuchThingAnywhere"}}),
        ),
        (
            "where_else",
            json!({"target": {"snippet": "NoSuchThingAnywhere"}, "refs": ["refs/heads/*"]}),
        ),
        (
            "search_sets",
            json!({"terms": {"A": {"query": "NoSuchThingAnywhere"}}, "expr": "A",
                   "refs": ["refs/heads/*"]}),
        ),
        (
            "lf_nav_definitions",
            json!({"symbol": "noSuchSymbol", "repos": [API], "refs": ["refs/heads/*"]}),
        ),
        (
            "lf_nav_references",
            json!({"symbol": "noSuchSymbol", "refs": ["refs/**"]}),
        ),
    ] {
        let v = call(&c, tool, &a);
        assert_eq!(v["truncation_reason"], Value::Null, "{tool} {a}: {v}");
        told_api(&v);
        // search_sets under `within: repo` also lists api's row as
        // unknown (`unknown_membership`, why `refs_unnameable`).
        let reasons: Vec<&Value> = v["skipped"]
            .as_array()
            .unwrap()
            .iter()
            .map(|s| &s["reason"])
            .filter(|r| !(tool == "search_sets" && *r == "unknown_membership"))
            .collect();
        assert_eq!(reasons, vec!["refs_unnameable"], "{tool} {a}: {v}");
        if v["complete"] != json!(false) {
            wrong.push(format!("{tool} {a}: complete {}", v["complete"]));
        }
    }
    assert!(
        wrong.is_empty(),
        "absence answers said complete:\n{}",
        wrong.join("\n")
    );
}

/// The same requests over a repo with no unnameable refs are complete
/// (the rule is the entry, nothing else), as is every one under the
/// glob of a repo that has none.
#[test]
fn absence_without_unnameable_refs_stays_complete() {
    let c = core_of(fx(), &[]);
    for (tool, a) in [
        (
            "search_code",
            json!({"query": "NoSuchThingAnywhere", "k": null, "refs": ["refs/heads/**"]}),
        ),
        (
            "where_else",
            json!({"target": {"snippet": "NoSuchThingAnywhere"}}),
        ),
        ("glob", json!({"pattern": "**/*.rs", "refs": ["refs/**"]})),
    ] {
        let v = call(&c, tool, &a);
        assert!(unnameable(&v).is_empty(), "{tool} {a}: {v}");
        assert_eq!(v["complete"], json!(true), "{tool} {a}: {v}");
    }
    // Lib has none: an absence over lib alone is complete.
    let v = call(
        &core(),
        "search_code",
        &json!({"query": "NoSuchThingAnywhere", "k": null,
                "scope": {"repos": [LIB]}, "refs": ["refs/heads/**"]}),
    );
    assert!(unnameable(&v).is_empty(), "{v}");
    assert_eq!(v["complete"], json!(true), "{v}");
}

/// An answer that found rows keeps the entry informational (R117), and a
/// request naming exact refs carries no entry: both complete.
#[test]
fn found_rows_and_exact_refs_keep_it_informational() {
    let c = core();
    for (tool, a) in [
        (
            "search_code",
            json!({"query": "parseConfig", "k": null, "refs": ["refs/heads/**"]}),
        ),
        (
            "search_code",
            json!({"query": "parseConfig", "mode": "repo_counts", "refs": ["refs/heads/*"]}),
        ),
        (
            "glob",
            json!({"pattern": "**/*.go", "scope": {"repos": [API]}, "refs": ["refs/**"]}),
        ),
        ("where_else", json!({"target": {"snippet": "parseConfig"}})),
        (
            "search_sets",
            json!({"terms": {"A": {"query": "parseConfig"}}, "expr": "A",
                   "refs": ["refs/heads/*"]}),
        ),
        (
            "lf_nav_definitions",
            json!({"symbol": "parseConfig", "repos": [API], "refs": ["refs/heads/*"]}),
        ),
    ] {
        let v = call(&c, tool, &a);
        told_api(&v);
        assert_eq!(v["complete"], json!(true), "{tool} {a}: {v}");
    }
    for (tool, a) in [
        (
            "search_code",
            json!({"query": "NoSuchThingAnywhere", "k": null,
                   "scope": {"repos": [API]}, "refs": ["main", "refs/heads/dev"]}),
        ),
        (
            "where_else",
            json!({"target": {"snippet": "NoSuchThingAnywhere"},
                   "scope": {"repos": [API]}, "refs": ["main"]}),
        ),
        // The default scope: default branches only.
        (
            "search_code",
            json!({"query": "NoSuchThingAnywhere", "k": null}),
        ),
    ] {
        let v = call(&c, tool, &a);
        assert!(unnameable(&v).is_empty(), "{tool} {a}: {v}");
        assert_eq!(v["complete"], json!(true), "{tool} {a}: {v}");
    }
}

/// HIGH 1 of the R121 review: under `within: repo`, a repo's row is
/// three-valued, and a repo left out of `matched` and `unknown` is a
/// definite false (an absence claim per repo). A term that is false on
/// every named ref of a repo with unnameable refs under the glob is not
/// false for the repo: the unnameable refs were never searched. Such a
/// term is unknown (`why: refs_unnameable`), as for a ref not indexed yet,
/// and the row lands in `unknown` with an `unknown_membership` skip. A
/// term true on a named ref stays true. `within: ref` rows are per named
/// ref and stay definite.
#[test]
fn search_sets_within_repo_never_asserts_false_over_unnameable_refs() {
    let c = core();
    let api_row = |v: &Value, bucket: &str| -> Option<Value> {
        v["results"][bucket]
            .as_array()
            .unwrap_or_else(|| panic!("no results.{bucket}: {v}"))
            .iter()
            .find(|r| r["repo"] == API)
            .cloned()
    };
    // `A AND NOT B`: api holds A on main; B is nowhere on its named refs,
    // but may sit on an unnameable one.
    let v = call(
        &c,
        "search_sets",
        &json!({"terms": {"A": {"query": "func"}, "B": {"query": "NoSuchThingAnywhere"}},
                "expr": "A AND NOT B", "refs": ["refs/heads/*"]}),
    );
    assert!(api_row(&v, "matched").is_none(), "api matched: {v}");
    let u = api_row(&v, "unknown").unwrap_or_else(|| panic!("api not unknown: {v}"));
    assert_eq!(u["terms"]["A"]["holds"], json!(true), "{v}");
    assert_eq!(u["terms"]["B"]["holds"], json!("unknown"), "{v}");
    assert_eq!(u["terms"]["B"]["why"], json!("refs_unnameable"), "{v}");
    // Lib has no unnameable refs: its false B stands, so it matches.
    assert!(
        v["results"]["matched"]
            .as_array()
            .unwrap()
            .iter()
            .any(|r| r["repo"] == LIB),
        "{v}"
    );
    let reasons = |v: &Value| -> Vec<(String, Value)> {
        v["skipped"]
            .as_array()
            .unwrap()
            .iter()
            .map(|s| {
                (
                    s["reason"].as_str().unwrap().to_string(),
                    s["scope"].clone(),
                )
            })
            .collect()
    };
    assert_eq!(
        reasons(&v),
        vec![
            ("refs_unnameable".to_string(), json!({"repo": API})),
            ("unknown_membership".to_string(), json!({"repo": API})),
        ],
        "{v}"
    );
    assert_eq!(v["truncation_reason"], Value::Null, "{v}");
    told_api(&v);
    // `A` alone, true only in lib: api is not a silent definite false.
    let v = call(
        &c,
        "search_sets",
        &json!({"terms": {"A": {"query": "package lib"}}, "expr": "A",
                "refs": ["refs/heads/*"]}),
    );
    let u = api_row(&v, "unknown").unwrap_or_else(|| panic!("api a definite false: {v}"));
    assert_eq!(u["terms"]["A"]["why"], json!("refs_unnameable"), "{v}");
    assert_eq!(v["truncation_reason"], Value::Null, "{v}");
    // A term true on a named ref of api stays true: a positive answer.
    let v = call(
        &c,
        "search_sets",
        &json!({"terms": {"A": {"query": "parseConfig"}}, "expr": "A",
                "refs": ["refs/heads/*"]}),
    );
    assert!(api_row(&v, "matched").is_some(), "{v}");
    assert_eq!(v["complete"], json!(true), "{v}");
    // Without unnameable refs, api's false stands.
    let v = call(
        &core_of(fx(), &[]),
        "search_sets",
        &json!({"terms": {"A": {"query": "package lib"}}, "expr": "A",
                "refs": ["refs/heads/*"]}),
    );
    assert!(api_row(&v, "unknown").is_none(), "{v}");
    assert_eq!(v["complete"], json!(true), "{v}");
    // `within: ref`: rows are per named ref, definite.
    let v = call(
        &c,
        "search_sets",
        &json!({"terms": {"A": {"query": "package lib"}}, "expr": "A",
                "within": "ref", "refs": ["refs/heads/*"]}),
    );
    assert!(api_row(&v, "unknown").is_none(), "{v}");
}

/// HIGH 1's leak counterpart: a hidden repo with unnameable refs never
/// becomes an unknown row; the answer is byte for byte the one without
/// it.
#[test]
fn search_sets_within_repo_hidden_unnameable_is_absent() {
    let hidden = core_of(fx(), &[(API, N_API), (HID, N_HID)]);
    let absent = core_of(fx_absent(), &[(API, N_API)]);
    let same = |mut v: Value| {
        v["snapshot"] = json!("T");
        v["generation"] = json!("G");
        v
    };
    for a in [
        json!({"terms": {"A": {"query": "func"}, "B": {"query": "NoSuchThingAnywhere"}},
               "expr": "A AND NOT B", "refs": ["refs/heads/*"]}),
        json!({"terms": {"A": {"query": "package lib"}}, "expr": "A", "refs": ["refs/**"]}),
        json!({"terms": {"A": {"query": "package lib"}}, "expr": "NOT A", "refs": ["refs/**"]}),
    ] {
        let (h, x) = (
            call(&hidden, "search_sets", &a),
            call(&absent, "search_sets", &a),
        );
        assert!(!h.to_string().contains(HID), "{a}: {h}");
        assert_eq!(same(h), same(x), "{a}");
    }
}

/// MEDIUM 2 of the R121 review: `list_refs` filtered by
/// `contains_commit`, `kind` or `glob` that lists nothing is an absence
/// ("no branch holds X"); an unnameable ref may hold it, so the answer is
/// not complete. An unfiltered listing, or one that lists rows, keeps the
/// entry informational.
#[test]
fn list_refs_filtered_absence_is_not_complete() {
    let c = core();
    let unknown_commit = "0".repeat(40);
    let mut wrong = Vec::new();
    for a in [
        json!({"repo": API, "contains_commit": unknown_commit}),
        json!({"repo": API, "kind": "tag"}),
        json!({"repo": API, "glob": "refs/heads/nosuch*"}),
    ] {
        let v = call(&c, "list_refs", &a);
        assert_eq!(v["results"]["refs"], json!([]), "{a}: {v}");
        told_api(&v);
        if v["complete"] != json!(false) {
            wrong.push(format!("list_refs {a}: complete {}", v["complete"]));
        }
    }
    assert!(
        wrong.is_empty(),
        "filtered absences said complete:\n{}",
        wrong.join("\n")
    );
    for a in [
        json!({"repo": API}),
        json!({"repo": API, "kind": "branch"}),
        json!({"repo": API, "glob": "refs/heads/*"}),
    ] {
        let v = call(&c, "list_refs", &a);
        assert!(
            !v["results"]["refs"].as_array().unwrap().is_empty(),
            "{a}: {v}"
        );
        assert_eq!(v["complete"], json!(true), "{a}: {v}");
    }
    // Without unnameable refs a filtered absence is complete.
    let v = call(
        &core_of(fx(), &[]),
        "list_refs",
        &json!({"repo": API, "kind": "tag"}),
    );
    assert_eq!(v["complete"], json!(true), "{v}");
}

/// `verify_claims` resolves each claim to one exact ref (the review's
/// `claims.rs` `scope_where` call), so a `contradicted` stays definite:
/// the unnameable refs are not the claimed ref.
#[test]
fn verify_claims_names_an_exact_ref() {
    let ask = |c: &Core| {
        call(
            c,
            "verify_claims",
            &json!({"claims": [{"repo": API, "kind": "contains",
                                "subject": {"query": "NoSuchThingAnywhere"}}]}),
        )
    };
    let (none, some) = (ask(&core_of(fx(), &[])), ask(&core()));
    assert_eq!(
        some["results"][0]["verdict"],
        json!("contradicted"),
        "{some}"
    );
    assert!(unnameable(&some).is_empty(), "{some}");
    assert_eq!(some["complete"], json!(true), "{some}");
    assert_eq!(none["results"], some["results"]);
}

/// Hidden equals absent: a hidden repo with unnameable refs answers byte
/// for byte as a repo that does not exist, alone (`unknown_ref`) or under
/// a glob over every repo (only the visible repo's count, never its).
#[test]
fn a_hidden_repos_unnameable_refs_are_never_told() {
    let hidden = core_of(fx(), &[(API, N_API), (HID, N_HID)]);
    let absent = core_of(fx_absent(), &[(API, N_API)]);
    let same = |mut v: Value| {
        v["snapshot"] = json!("T");
        v["generation"] = json!("G");
        v
    };
    for (tool, a) in [
        (
            "search_code",
            json!({"query": "NoSuchThingAnywhere", "k": null,
                   "scope": {"repos": [HID]}, "refs": ["refs/**"]}),
        ),
        (
            "search_code",
            json!({"query": "HIDDENWORD", "k": null, "refs": ["refs/**"]}),
        ),
        (
            "search_code",
            json!({"query": "HIDDENWORD", "mode": "repo_counts", "refs": ["refs/heads/*"]}),
        ),
        (
            "glob",
            json!({"pattern": "**/*.rs", "scope": {"repos": [HID]}, "refs": ["refs/**"]}),
        ),
        ("where_else", json!({"target": {"snippet": "HIDDENWORD"}})),
        (
            "where_else",
            json!({"target": {"snippet": "HIDDENWORD"}, "scope": {"repos": [HID]}}),
        ),
        (
            "search_sets",
            json!({"terms": {"A": {"query": "HIDDENWORD"}}, "expr": "A", "refs": ["refs/**"]}),
        ),
    ] {
        let (h, x) = (call(&hidden, tool, &a), call(&absent, tool, &a));
        let text = h.to_string();
        assert!(
            !text.contains(&format!("\"count\":{N_HID}")),
            "{tool} {a}: {h}"
        );
        assert!(!text.contains("7 branches"), "{tool} {a}: {h}");
        for e in unnameable(&h) {
            assert_eq!(e["scope"], json!({"repo": API}), "{tool} {a}: {h}");
        }
        assert_eq!(same(h), same(x), "{tool} {a}");
    }
}

/// R121 with R92: on the default arm, `on_incomplete: "error"` refuses an
/// absence answer that `refs_unnameable` makes short, naming it, and
/// passes an answer with rows that carries the same entry.
#[test]
fn error_mode_follows_absence() {
    let f = fx();
    let pending = PendingView {
        unnameable_refs: [(API.to_string(), N_API)].into_iter().collect(),
        ..PendingView::default()
    };
    let rules: &[&str] = &["h/acme/api", "h/acme/lib@refs/heads/main"];
    let c = Core::with_config(
        Arc::new(StaticSource::new(f.snap.clone())),
        Arc::new(Unnameable {
            inner: RefSetVisibility::from_rules([(TARGET, rules)], ManualClock::fixed().now())
                .unwrap(),
            pending,
        }),
        Arc::new(ManualClock::fixed()),
        CoreConfig::default(),
    );
    let strict = |a: &Value| {
        let mut a = a.clone();
        a["on_incomplete"] = json!("error");
        tools::call(
            &c,
            &Principal::user(TARGET),
            "search_code",
            &a,
            CancelToken::new(),
        )
    };
    let absent = json!({"query": "NoSuchThingAnywhere", "k": null, "refs": ["refs/heads/**"]});
    let d = call(&c, "search_code", &absent);
    assert_eq!(d["complete"], false, "{d}");
    told_api(&d);
    let e = strict(&absent).expect_err("refused");
    let j = e.to_json();
    assert_eq!(j["error"]["code"], "incomplete");
    assert!(
        j["error"]["detail"]
            .as_str()
            .unwrap()
            .starts_with("incomplete: refs_unnameable;"),
        "{j}"
    );
    assert_eq!(j["error"]["skipped"], d["skipped"]);
    for found in [
        json!({"query": "parseConfig", "k": null, "refs": ["refs/heads/**"]}),
        json!({"query": "parseConfig", "k": 1, "refs": ["refs/heads/**"]}),
    ] {
        let d = call(&c, "search_code", &found);
        told_api(&d);
        let o = strict(&found).unwrap_or_else(|e| panic!("{found}: {}", e.to_json()));
        assert_eq!(o.structured["results"], d["results"], "{found}");
        assert_eq!(o.structured["skipped"], d["skipped"], "{found}");
    }
}
