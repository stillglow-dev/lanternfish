//! The `lf_nav_*` tools under a pending view (TM-G10, security-gaps §5;
//! docs/design/nav.md §7.3; fixture-verified only).
//!
//! The nav tools resolve their scope through the same `Ctx` calls as
//! `search_code` and build their envelope with `Envelope::of`, so a nav
//! answer discloses a lagging visible ref exactly as search does: the same
//! `index_lag_s`, the same `ref_not_indexed` entries and `complete: false`.
//! A hidden ref answers as an absent one, with no lag and no pending entry.
//!
//! One documented difference: `scope: "repo"` with a `ref` resolves that
//! ref first, so a pending `ref` is the `ref_not_indexed` *error*, the
//! same one `read_file` gives, where `search_code`'s `refs` list skips it.
//!
//! The pending view is built here by hand (the daemon builds it from its
//! store); every entry in it is visible to the target, as the daemon
//! guarantees.

#[path = "support/fixture_dir.rs"]
mod fixture_dirs;

#[path = "support/corpus.rs"]
mod corpus;

use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, OnceLock};

use corpus::{RepoSpec, make_corpus};
use lanternfish_core::Engine;
use lanternfish_index::SpikeEngine;
use lanternfish_index::nav::NavBuild;
use lanternfish_server::admission::CancelToken;
use lanternfish_server::clock::{Clock, ManualClock};
use lanternfish_server::core::{Core, CoreConfig};
use lanternfish_server::principal::Principal;
use lanternfish_server::snapshot::{IndexSnapshot, SpikeSnapshot, StaticSource};
use lanternfish_server::tools;
use lanternfish_server::toolset::{Arm, Toolset};
use lanternfish_server::visibility::{
    NotIndexed, PendingRef, PendingView, RefSetVisibility, Visibility, VisibleView,
};
use serde_json::{Value, json};

const TARGET: &str = "target";
const API: &str = "h/acme/api";
const LIB: &str = "h/acme/lib";
/// A visible repo with no served ref yet.
const NEW: &str = "h/acme/new";

const CONFIG_GO: &str = "package config\n\nfunc parseConfig() error { return nil }\n\nfunc run() { _ = parseConfig() }\n";

fn specs() -> Vec<RepoSpec> {
    vec![
        (
            API,
            "main",
            vec![
                ("main", vec![("src/config.go", CONFIG_GO.into())]),
                // Hidden from the target.
                (
                    "dev",
                    vec![("src/config.go", CONFIG_GO.replace("run()", "runDev()"))],
                ),
            ],
        ),
        (
            LIB,
            "main",
            vec![("main", vec![("lib.go", CONFIG_GO.replace("config", "lib"))])],
        ),
    ]
}

/// The target's served view, plus a pending view: `refs/heads/next` of
/// the api repo (visible, being indexed, 42 s behind), a policy-dropped
/// `refs/heads/huge` of the api repo, and the visible unindexed repo
/// [`NEW`] (300 s behind).
#[derive(Debug)]
struct Lagging {
    inner: RefSetVisibility,
    pending: PendingView,
}

impl Visibility for Lagging {
    fn view(&self, p: &Principal, snap: &dyn IndexSnapshot) -> anyhow::Result<VisibleView> {
        Ok(self
            .inner
            .view(p, snap)?
            .with_pending(snap, self.pending.clone()))
    }
}

fn pending() -> PendingView {
    let mut api = BTreeMap::new();
    api.insert(
        "refs/heads/next".to_string(),
        PendingRef {
            why: NotIndexed::Indexing,
            default: false,
        },
    );
    api.insert(
        "refs/heads/huge".to_string(),
        PendingRef {
            why: NotIndexed::Dropped("ref_cap"),
            default: false,
        },
    );
    PendingView {
        refs: [(API.to_string(), api)].into_iter().collect(),
        unindexed_repos: BTreeSet::from([NEW.to_string()]),
        lag_s: [(API.to_string(), 42), (NEW.to_string(), 300)]
            .into_iter()
            .collect(),
        ..PendingView::default()
    }
}

struct Fx {
    _dir: tempfile::TempDir,
    snap: Arc<dyn IndexSnapshot>,
}

fn fx() -> &'static Fx {
    static F: OnceLock<Fx> = OnceLock::new();
    F.get_or_init(|| {
        let dir = fixture_dirs::static_tempdir();
        let m = make_corpus(&dir.path().join("mirrors"), "navpend", specs());
        let nb = NavBuild::in_process();
        let scheme = nb.scheme();
        let idx = dir.path().join("idx");
        std::fs::create_dir_all(&idx).unwrap();
        SpikeEngine::legacy_d2()
            .with_nav(nb)
            .index(&m, &idx)
            .unwrap();
        let snap = SpikeSnapshot::open(&m, &idx, 1)
            .unwrap()
            .with_nav(scheme)
            .unwrap();
        assert!(snap.nav_available());
        Fx {
            _dir: dir,
            snap: Arc::new(snap),
        }
    })
}

fn core() -> Core {
    let rules: &[&str] = &["h/acme/api@refs/heads/main", "h/acme/lib@refs/heads/main"];
    let vis = Lagging {
        inner: RefSetVisibility::from_rules([(TARGET, rules)], ManualClock::fixed().now()).unwrap(),
        pending: pending(),
    };
    Core::with_config(
        Arc::new(StaticSource::new(fx().snap.clone())),
        Arc::new(vis),
        Arc::new(ManualClock::fixed()),
        CoreConfig {
            toolset: Toolset::new(Arm::Default, None)
                .unwrap()
                .with_nav(true)
                .unwrap(),
            ..Default::default()
        },
    )
}

fn call(core: &Core, tool: &str, args: &Value) -> Result<Value, Value> {
    tools::call(
        core,
        &Principal::user(TARGET),
        tool,
        args,
        CancelToken::new(),
    )
    .map(|o| o.structured)
    .map_err(|e| e.to_json())
}

/// The view-disclosure part of an envelope: `index_lag_s`, the
/// `ref_not_indexed` entries, and whether any exist.
fn disclosure(v: &Value) -> (Value, Vec<Value>) {
    let pend: Vec<Value> = v["skipped"]
        .as_array()
        .unwrap_or_else(|| panic!("{v}"))
        .iter()
        .filter(|s| s["reason"] == "ref_not_indexed")
        .cloned()
        .collect();
    (v["index_lag_s"].clone(), pend)
}

/// Nav (both tools) and `search_code` over the same scope disclose the
/// same pending state.
fn same_as_search(c: &Core, nav: Value, search: Value, want_lag: u64, want_pending: usize) {
    let s = call(c, "search_code", &search).unwrap_or_else(|e| panic!("{search}: {e}"));
    let (lag, pend) = disclosure(&s);
    assert_eq!(lag, json!(want_lag), "search {search}: {s}");
    assert_eq!(pend.len(), want_pending, "search {search}: {pend:?}");
    if want_pending > 0 {
        assert_eq!(s["complete"], false, "search {search}");
    }
    for tool in ["lf_nav_definitions", "lf_nav_references"] {
        let n = call(c, tool, &nav).unwrap_or_else(|e| panic!("{tool} {nav}: {e}"));
        assert_eq!(disclosure(&n), (lag.clone(), pend.clone()), "{tool} {nav}");
        if want_pending > 0 {
            assert_eq!(n["complete"], false, "{tool} {nav}");
        }
        assert!(
            !n["results"]["results"].as_array().unwrap().is_empty(),
            "{tool} {nav}: no rows"
        );
    }
}

/// D63 item 8: a pending ref named by `rev:` is the `ref_not_indexed`
/// entry it is under `refs`, and `complete` is false.
#[test]
fn rev_in_the_query_discloses_pending_refs_as_refs_does() {
    let c = core();
    for (rev, refs) in [
        ("(rev:main or rev:next)", json!(["main", "next"])),
        ("rev:refs/heads/*", json!(["refs/heads/*"])),
        ("(rev:main or rev:huge)", json!(["main", "huge"])),
        ("rev:next", json!(["next"])),
    ] {
        let by_refs = call(
            &c,
            "search_code",
            &json!({"query": "parseConfig", "syntax": "zoekt", "k": null,
                    "scope": {"repos": [API]}, "refs": refs}),
        )
        .unwrap_or_else(|e| panic!("{rev}: {e}"));
        let by_rev = call(
            &c,
            "search_code",
            &json!({"query": format!("{rev} parseConfig"), "syntax": "zoekt", "k": null,
                    "scope": {"repos": [API]}}),
        )
        .unwrap_or_else(|e| panic!("{rev}: {e}"));
        assert_eq!(by_rev, by_refs, "{rev}");
        let (_, pend) = disclosure(&by_rev);
        assert_eq!(pend.len(), 1, "{rev}: {by_rev}");
        assert_eq!(by_rev["complete"], false, "{rev}");
    }
}

#[test]
fn nav_discloses_pending_refs_and_lag_as_search_does() {
    let c = core();
    // A pending ref named in refs: one `ref_not_indexed` (ref scope).
    same_as_search(
        &c,
        json!({"symbol": "parseConfig", "repos": [API], "refs": ["main", "next"]}),
        json!({"query": "parseConfig", "scope": {"repos": [API]}, "refs": ["main", "next"]}),
        42,
        1,
    );
    // A glob selects the indexing ref, never the dropped one (§9 O4).
    same_as_search(
        &c,
        json!({"symbol": "parseConfig", "repos": [API], "refs": ["refs/heads/*"]}),
        json!({"query": "parseConfig", "scope": {"repos": [API]}, "refs": ["refs/heads/*"]}),
        42,
        1,
    );
    // The dropped ref named exactly: disclosed with its reason.
    same_as_search(
        &c,
        json!({"symbol": "parseConfig", "repos": [API], "refs": ["main", "huge"]}),
        json!({"query": "parseConfig", "scope": {"repos": [API]}, "refs": ["main", "huge"]}),
        42,
        1,
    );
    // Every repo: the unindexed repo is a repo-scope entry; the lag is the
    // largest over the scope.
    same_as_search(
        &c,
        json!({"symbol": "parseConfig"}),
        json!({"query": "parseConfig"}),
        300,
        1,
    );
    // A caught-up repo: lag 0, nothing pending, still not `null`.
    same_as_search(
        &c,
        json!({"symbol": "parseConfig", "repos": [LIB]}),
        json!({"query": "parseConfig", "scope": {"repos": [LIB]}}),
        0,
        0,
    );
    // The unindexed repo named in repos (beside a served one).
    same_as_search(
        &c,
        json!({"symbol": "parseConfig", "repos": [LIB, NEW]}),
        json!({"query": "parseConfig", "scope": {"repos": [LIB, NEW]}}),
        300,
        1,
    );
    // `scope: "repo"` without a ref: the default branch, the repo's lag.
    same_as_search(
        &c,
        json!({"symbol": "parseConfig", "repo": API}),
        json!({"query": "parseConfig", "scope": {"repos": [API]}}),
        42,
        0,
    );
}

#[test]
fn repo_scope_errors_are_read_files() {
    let c = core();
    let pairs: [(Value, Value); 3] = [
        // A pending ref: `ref_not_indexed`, how far behind.
        (
            json!({"symbol": "parseConfig", "repo": API, "ref": "next"}),
            json!({"repo": API, "ref": "next", "path": "src/config.go"}),
        ),
        // A repo with no served ref.
        (
            json!({"symbol": "parseConfig", "repo": NEW}),
            json!({"repo": NEW, "path": "src/config.go"}),
        ),
        // A policy drop, named exactly.
        (
            json!({"symbol": "parseConfig", "repo": API, "ref": "huge"}),
            json!({"repo": API, "ref": "huge", "path": "src/config.go"}),
        ),
    ];
    for (nav, read) in pairs {
        let r = call(&c, "read_file", &read).expect_err("read_file");
        assert_eq!(r["error"]["code"], "ref_not_indexed", "{read}: {r}");
        for tool in ["lf_nav_definitions", "lf_nav_references"] {
            let n = call(&c, tool, &nav).expect_err(tool);
            assert_eq!(n, r, "{tool} {nav}");
        }
    }
}

#[test]
fn a_hidden_ref_answers_as_an_absent_one() {
    let c = core();
    // `dev` is served but hidden from the target; `nope` does not exist.
    for tool in ["lf_nav_definitions", "lf_nav_references"] {
        let hid = call(
            &c,
            tool,
            &json!({"symbol": "parseConfig", "repo": API, "ref": "dev"}),
        )
        .expect_err("hidden");
        let abs = call(
            &c,
            tool,
            &json!({"symbol": "parseConfig", "repo": API, "ref": "nope"}),
        )
        .expect_err("absent");
        assert_eq!(hid["error"]["code"], "unknown_ref", "{hid}");
        assert_eq!(
            hid.to_string().replace("dev", "nope"),
            abs.to_string(),
            "{tool}"
        );
        // In a refs list: the same skip either way, never `ref_not_indexed`.
        let skips = |rf: &str| {
            let v = call(
                &c,
                tool,
                &json!({"symbol": "parseConfig", "repos": [API], "refs": ["main", rf]}),
            )
            .unwrap();
            assert_eq!(v["index_lag_s"], 42, "{v}");
            v["skipped"].to_string().replace(rf, "<ref>")
        };
        assert_eq!(skips("dev"), skips("nope"), "{tool}");
        assert!(!skips("dev").contains("ref_not_indexed"), "{tool}");
    }
}

/// R123 (absence audit A5, D37): inside the lag bound an answer over a
/// lagging repo is `complete: true`, so the lag is the only sign that the
/// newest commits were not searched. The agent's text says it, for a hit
/// and for "no match"; a scope with no lag says nothing.
#[test]
fn agent_text_names_a_nonzero_index_lag_inside_the_bound() {
    let c = core();
    let text = |tool: &str, args: Value| -> (Value, String) {
        let o = tools::call(
            &c,
            &Principal::user(TARGET),
            tool,
            &args,
            CancelToken::new(),
        )
        .unwrap_or_else(|e| panic!("{tool} {args}: {}", e.to_json()));
        (o.structured, o.text)
    };
    let lagging = "index lag: 42 s (a change fetched 42 s ago is not searched yet";
    for (tool, args) in [
        (
            "search_code",
            json!({"query": "parseConfig", "scope": {"repos": [API]}}),
        ),
        (
            "search_code",
            json!({"query": "NoSuchThingAnywhere", "scope": {"repos": [API]}}),
        ),
        (
            "glob",
            json!({"pattern": "**/*.go", "scope": {"repos": [API]}}),
        ),
        (
            "glob",
            json!({"pattern": "nothing/**", "scope": {"repos": [API]}}),
        ),
    ] {
        let (env, t) = text(tool, args.clone());
        assert_eq!(env["complete"], true, "{tool} {args}: {env}");
        assert_eq!(env["index_lag_s"], 42, "{tool} {args}: {env}");
        assert!(t.contains(lagging), "{tool} {args}: {t}");
        // Detailed text is the JSON, which holds the figure itself.
        let mut d = args.clone();
        d["response_format"] = json!("detailed");
        let (_, t) = text(tool, d);
        assert!(t.contains("\"index_lag_s\": 42"), "{tool} {args}: {t}");
    }
    let (env, t) = text(
        "search_code",
        json!({"query": "parseLib", "scope": {"repos": [LIB]}}),
    );
    assert_eq!(env["index_lag_s"], 0, "{env}");
    assert!(!t.contains("index lag"), "{t}");
}
