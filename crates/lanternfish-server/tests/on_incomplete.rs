//! R92 (design `docs/design/r92-on-incomplete.md`): `on_incomplete` on the
//! default arm's agent tools, and the deployment default.
//!
//! - **Schema.** The default arm's tools each offer `on_incomplete`; no
//!   evaluation arm's does.
//! - **Disclose** (the default) is today's answer byte for byte.
//! - **Error** refuses an answer with a shortfall (D41's rule: anything but
//!   the caller's own `k` / `per_repo_limit` stop) with the `incomplete`
//!   error naming the answer's own `skipped[]`, never a row; a complete
//!   answer or a requested k stop passes unchanged.
//! - **Resolution** follows `[serve.api_search]`'s table, refusals are
//!   data-free, unknown values are refused.
//! - **Scope.** The evaluation arms and the web UI's calls are unchanged.
//!
//! The hidden-equals-absent differential is in the daemon crate's
//! `leak_synced.rs` (`tools_on_incomplete_hidden_equals_absent`).

#[path = "support/corpus.rs"]
mod corpus;
#[path = "support/repo_copies.rs"]
mod repo_copies;
#[path = "support/web.rs"]
mod web;

use std::collections::BTreeSet;
use std::sync::{Arc, OnceLock};

use lanternfish_core::{Engine, Manifest, fixtures};
use lanternfish_index::SpikeEngine;
use lanternfish_server::admission::{Budgets, CancelToken};
use lanternfish_server::clock::{Clock, ManualClock};
use lanternfish_server::core::{Core, CoreConfig};
use lanternfish_server::error::{ErrorCode, ToolError};
use lanternfish_server::on_incomplete::OnIncompletePolicy;
use lanternfish_server::principal::Principal;
use lanternfish_server::snapshot::{IndexSnapshot, SpikeSnapshot, StaticSource};
use lanternfish_server::tools::{self, ToolOutput};
use lanternfish_server::toolset::{ARMS, Arm, Toolset};
use lanternfish_server::visibility::{AllVisible, PendingView, PermStale, Visibility, VisibleView};
use lanternfish_server::zoekt_api::PartialMode;
use serde_json::{Value, json};

struct Fixture {
    _dir: tempfile::TempDir,
    _manifest: Manifest,
    snap: Arc<dyn IndexSnapshot>,
}

fn fixture() -> &'static Fixture {
    static F: OnceLock<Fixture> = OnceLock::new();
    F.get_or_init(|| {
        let dir = crate::web::dirs::static_tempdir();
        let m = fixtures::build(&dir.path().join("fixtures")).unwrap();
        let idx = dir.path().join("idx");
        std::fs::create_dir_all(&idx).unwrap();
        SpikeEngine::legacy_d2().index(&m, &idx).unwrap();
        let snap: Arc<dyn IndexSnapshot> = Arc::new(SpikeSnapshot::open(&m, &idx, 1).unwrap());
        Fixture {
            _dir: dir,
            _manifest: m,
            snap,
        }
    })
}

/// A repo id the pending view lists as visible and not indexed yet.
const NEW: &str = "fixtures/new";

/// `AllVisible` plus a pending view, every entry visible to everyone.
#[derive(Debug)]
struct Pending {
    inner: AllVisible,
    pending: PendingView,
    perm_stale: Option<PermStale>,
}

impl Visibility for Pending {
    fn view(&self, p: &Principal, snap: &dyn IndexSnapshot) -> anyhow::Result<VisibleView> {
        Ok(self
            .inner
            .view(p, snap)?
            .with_pending(snap, self.pending.clone())
            .with_freshness(0, self.perm_stale.clone()))
    }
}

fn not_indexed_view() -> PendingView {
    PendingView {
        unindexed_repos: BTreeSet::from([NEW.to_string()]),
        lag_s: [(NEW.to_string(), 300)].into_iter().collect(),
        ..PendingView::default()
    }
}

#[derive(Clone, Copy)]
struct Cfg {
    arm: Arm,
    broken: bool,
    budgets_tight: bool,
    /// The response-size cap, when not the default.
    response_bytes: Option<usize>,
    policy: OnIncompletePolicy,
}

impl Default for Cfg {
    fn default() -> Self {
        Cfg {
            arm: Arm::Default,
            broken: false,
            budgets_tight: false,
            response_bytes: None,
            policy: OnIncompletePolicy::default(),
        }
    }
}

fn core(c: Cfg) -> Core {
    let clock = Arc::new(ManualClock::fixed());
    let vis: Arc<dyn Visibility> = if c.broken {
        Arc::new(Pending {
            inner: AllVisible::new(clock.now()),
            pending: not_indexed_view(),
            perm_stale: None,
        })
    } else {
        Arc::new(AllVisible::new(clock.now()))
    };
    let mut budgets = if c.budgets_tight {
        Budgets {
            verify_bytes_batch: 64,
            verify_bytes_interactive: 64,
            ..Budgets::default()
        }
    } else {
        Budgets::default()
    };
    if let Some(n) = c.response_bytes {
        budgets.response_bytes = n;
    }
    Core::with_config(
        Arc::new(StaticSource::new(fixture().snap.clone())),
        vis,
        clock,
        CoreConfig {
            budgets,
            toolset: Toolset::new(c.arm, None).unwrap(),
            on_incomplete: c.policy,
            ..Default::default()
        },
    )
}

fn broken() -> Core {
    core(Cfg {
        broken: true,
        ..Cfg::default()
    })
}

fn plain() -> Core {
    core(Cfg::default())
}

fn pol(on_incomplete: PartialMode, allow_partial_request: bool) -> OnIncompletePolicy {
    OnIncompletePolicy {
        on_incomplete,
        allow_partial_request,
    }
}

fn call(core: &Core, tool: &str, args: &Value) -> Result<ToolOutput, ToolError> {
    tools::call(
        core,
        &Principal::user("alice"),
        tool,
        args,
        CancelToken::new(),
    )
}

fn call_ui(core: &Core, tool: &str, args: &Value) -> Result<ToolOutput, ToolError> {
    tools::call_as(
        core,
        &Principal::user("alice"),
        tool,
        args,
        CancelToken::new(),
        true,
    )
}

fn with_mode(args: &Value, mode: Value) -> Value {
    let mut a = args.clone();
    a["on_incomplete"] = mode;
    a
}

fn health() -> Value {
    json!({"query": "healthHandler", "case_sensitive": true})
}

/// The answer, as comparable bytes (structured, then text), its snapshot
/// and cursor tokens (fresh per call) normalized.
fn bytes(r: &Result<ToolOutput, ToolError>) -> String {
    match r {
        Ok(o) => {
            let mut out = format!("ok {}\n{}", o.structured, o.text);
            for (k, name) in [("snapshot", "SNAPSHOT"), ("cursor", "CURSOR")] {
                if let Some(tok) = o.structured[k].as_str() {
                    out = out.replace(tok, name);
                }
            }
            out
        }
        Err(e) => format!("err {}", tools::error_text(e)),
    }
}

fn err(r: Result<ToolOutput, ToolError>) -> ToolError {
    match r {
        Ok(o) => panic!("expected an error, got {}", o.structured),
        Err(e) => e,
    }
}

// ------------------------------------------------------------------ schema

#[test]
fn the_default_arm_offers_on_incomplete_and_no_evaluation_arm_does() {
    for nav in [false, true] {
        let mut set = Toolset::new(Arm::Default, None).unwrap();
        if nav {
            set = set.with_nav(true).unwrap();
        }
        for d in set.definitions() {
            let p = &d["inputSchema"]["properties"]["on_incomplete"];
            assert_eq!(p["type"], "string", "{}: {d}", d["name"]);
            assert_eq!(p["enum"], json!(["disclose", "error"]), "{}", d["name"]);
            assert!(p.get("default").is_none(), "the deployment's default");
            assert!(
                !d["inputSchema"]["required"]
                    .as_array()
                    .unwrap()
                    .contains(&json!("on_incomplete"))
            );
        }
    }
    // `lean` is no evaluation arm: it answers as the default arm does and
    // lists the argument on each of its tools (`lean_arm.rs`).
    for arm in ARMS.into_iter().filter(|a| !a.answers_as_default()) {
        let Ok(set) = Toolset::new(arm, None) else {
            continue;
        };
        for d in set.definitions() {
            assert!(
                d["inputSchema"]["properties"]
                    .get("on_incomplete")
                    .is_none(),
                "{arm}: {}",
                d["name"]
            );
        }
    }
}

#[test]
fn incomplete_is_a_422() {
    assert_eq!(tools::http_status(ErrorCode::Incomplete), 422);
    assert_eq!(ErrorCode::Incomplete.as_str(), "incomplete");
}

/// Every default-arm tool answers with a boolean `complete`, so the
/// error-mode check always has one to read.
#[test]
fn every_default_tool_answer_carries_complete() {
    let c = plain();
    let calls = [
        ("search_code", health()),
        ("glob", json!({"pattern": "**/*.go"})),
        ("list_tree", json!({"repo": "fixtures/alpha"})),
        (
            "read_file",
            json!({"repo": "fixtures/alpha", "path": "src/main.go", "limit": 5}),
        ),
        ("list_refs", json!({"repo": "fixtures/alpha"})),
        ("list_repos", json!({})),
        (
            "compare_revisions",
            json!({"repo": "fixtures/alpha", "base": "main", "head": "main"}),
        ),
        (
            "where_else",
            json!({"target": {"file": {"repo": "fixtures/alpha", "path": "src/main.go"}}}),
        ),
        ("explain_query", health()),
    ];
    let names: BTreeSet<&str> = calls.iter().map(|(t, _)| *t).collect();
    assert_eq!(
        names,
        tools::TOOL_NAMES.into_iter().collect::<BTreeSet<_>>(),
        "every default tool is called"
    );
    for (tool, a) in calls {
        let o = call(&c, tool, &a).unwrap_or_else(|e| panic!("{tool}: {e}"));
        assert!(o.structured["complete"].is_boolean(), "{tool}");
        // And each takes the argument.
        let o = call(&c, tool, &with_mode(&a, json!("error")))
            .unwrap_or_else(|e| panic!("{tool} error mode: {e}"));
        assert_eq!(o.structured["complete"], true, "{tool}");
    }
    // A shortfall of the tool's own, not the view's: `fixtures/edge`'s
    // root holds a path that is not UTF-8 (`non_utf8_path`), so its
    // listing is incomplete and error mode refuses it.
    let edge = json!({"repo": "fixtures/edge"});
    let d = call(&c, "list_tree", &edge).unwrap();
    assert_eq!(d.structured["complete"], false, "{}", d.structured);
    let e = err(call(&c, "list_tree", &with_mode(&edge, json!("error"))));
    assert_eq!(e.code, ErrorCode::Incomplete);
    assert_eq!(e.to_json()["error"]["skipped"], d.structured["skipped"]);
}

// ----------------------------------------------------------------- modes

#[test]
fn disclose_and_absent_are_todays_answer_byte_for_byte() {
    for c in [plain(), broken()] {
        for a in [
            health(),
            json!({"query": "e", "k": 1}),
            json!({"pattern": "**"}),
        ] {
            let tool = if a.get("pattern").is_some() {
                "glob"
            } else {
                "search_code"
            };
            let base = bytes(&call(&c, tool, &a));
            assert!(base.starts_with("ok "), "{base}");
            let d = bytes(&call(&c, tool, &with_mode(&a, json!("disclose"))));
            assert_eq!(base, d, "{tool} {a}");
        }
    }
}

#[test]
fn error_mode_refuses_an_in_scope_shortfall_with_the_answers_skips() {
    let c = broken();
    let disclosed = call(&c, "search_code", &health()).unwrap().structured;
    assert_eq!(disclosed["complete"], false);
    let e = err(call(
        &c,
        "search_code",
        &with_mode(&health(), json!("error")),
    ));
    assert_eq!(e.code, ErrorCode::Incomplete);
    let j = e.to_json();
    let inner = &j["error"];
    assert_eq!(inner["code"], "incomplete");
    assert_eq!(inner["complete"], false);
    assert_eq!(inner["truncation"], Value::Null);
    assert_eq!(
        inner["skipped"], disclosed["skipped"],
        "the answer's own list"
    );
    assert_eq!(inner["index_lag_s"], disclosed["index_lag_s"]);
    assert!(
        inner["detail"]
            .as_str()
            .unwrap()
            .starts_with("incomplete: ref_not_indexed"),
        "{j}"
    );
    // Never a row, a snapshot or any other envelope field.
    for k in ["results", "snapshot", "generation", "cursor", "rows"] {
        assert!(inner.get(k).is_none(), "{k}: {j}");
    }
    let text = serde_json::to_string(&j).unwrap();
    assert!(!text.contains("healthHandler(ctx"), "{text}");
    // The same for glob.
    let e = err(call(
        &c,
        "glob",
        &json!({"pattern": "**", "on_incomplete": "error"}),
    ));
    assert_eq!(e.code, ErrorCode::Incomplete);
}

#[test]
fn error_mode_passes_complete_answers_and_requested_k_stops() {
    let c = plain();
    for a in [health(), json!({"query": "e", "k": 1})] {
        let base = bytes(&call(&c, "search_code", &a));
        let strict = bytes(&call(&c, "search_code", &with_mode(&a, json!("error"))));
        assert_eq!(base, strict, "{a}");
    }
    let k = call(&c, "search_code", &json!({"query": "e", "k": 1})).unwrap();
    assert_eq!(k.structured["truncation_reason"]["kind"], "k_limit");
    // `per_repo_limit` is the caller's bound too.
    let a = json!({"query": "e", "per_repo_limit": 1, "k": null});
    let r = call(&c, "search_code", &a).unwrap();
    assert_eq!(
        r.structured["truncation_reason"]["kind"], "repo_cap",
        "{}",
        r.structured
    );
    assert_eq!(
        bytes(&Ok(r)),
        bytes(&call(&c, "search_code", &with_mode(&a, json!("error"))))
    );
}

#[test]
fn error_mode_refuses_a_k_stop_next_to_a_shortfall() {
    let c = broken();
    let e = err(call(
        &c,
        "search_code",
        &json!({"query": "e", "k": 1, "on_incomplete": "error"}),
    ));
    assert_eq!(e.code, ErrorCode::Incomplete);
    let j = e.to_json();
    assert_eq!(j["error"]["truncation"], "k_limit");
    assert!(
        j["error"]["detail"]
            .as_str()
            .unwrap()
            .starts_with("incomplete: ref_not_indexed"),
        "{j}"
    );
}

#[test]
fn error_mode_refuses_a_budget_stop() {
    let c = core(Cfg {
        budgets_tight: true,
        ..Cfg::default()
    });
    let a = json!({"query": "e", "k": null});
    let d = call(&c, "search_code", &a).unwrap();
    assert_eq!(
        d.structured["truncation_reason"]["kind"], "budget",
        "{}",
        d.structured
    );
    let e = err(call(&c, "search_code", &with_mode(&a, json!("error"))));
    assert_eq!(e.code, ErrorCode::Incomplete);
    let j = e.to_json();
    assert_eq!(j["error"]["truncation"], "budget");
    assert!(
        j["error"]["detail"]
            .as_str()
            .unwrap()
            .starts_with("incomplete: budget"),
        "{j}"
    );
    assert_eq!(j["error"]["skipped"], d.structured["skipped"]);
}

/// D37 scoping is unchanged: a broken repo outside the call's scope
/// leaves the answer complete, so error mode passes it.
#[test]
fn error_mode_passes_an_out_of_scope_shortfall() {
    let c = broken();
    let a = json!({"query": "healthHandler", "scope": {"repos": ["fixtures/alpha"]}});
    let base = call(&c, "search_code", &a).unwrap();
    assert_eq!(base.structured["complete"], true, "{}", base.structured);
    assert_eq!(
        bytes(&Ok(base)),
        bytes(&call(&c, "search_code", &with_mode(&a, json!("error"))))
    );
}

// ------------------------------------------------------------ resolution

/// `api-search-partial.md` §1.3's table over (default, allow, request):
/// the effective mode, or a refusal.
#[test]
fn resolution_table() {
    use PartialMode::{Disclose as D, Error as E};
    // (default, allow, request, expected): Some(mode) or None (refused).
    let rows: [(PartialMode, bool, Option<&str>, Option<PartialMode>); 12] = [
        (E, true, None, Some(E)),
        (E, true, Some("error"), Some(E)),
        (E, true, Some("disclose"), Some(D)),
        (E, false, None, Some(E)),
        (E, false, Some("error"), Some(E)),
        (E, false, Some("disclose"), None),
        (D, true, None, Some(D)),
        (D, true, Some("error"), Some(E)),
        (D, true, Some("disclose"), Some(D)),
        (D, false, None, Some(D)),
        (D, false, Some("error"), Some(E)),
        (D, false, Some("disclose"), Some(D)),
    ];
    for (i, (default, allow, req, want)) in rows.into_iter().enumerate() {
        let c = core(Cfg {
            broken: true,
            policy: pol(default, allow),
            ..Cfg::default()
        });
        let a = match req {
            Some(m) => with_mode(&health(), json!(m)),
            None => health(),
        };
        let r = call(&c, "search_code", &a);
        match want {
            Some(D) => assert!(r.is_ok(), "row {}: {}", i + 1, bytes(&r)),
            Some(E) => assert_eq!(err(r).code, ErrorCode::Incomplete, "row {}", i + 1),
            None => {
                let e = err(r);
                assert_eq!(e.code, ErrorCode::InvalidArgument, "row {}", i + 1);
                assert!(
                    e.detail
                        .as_deref()
                        .unwrap()
                        .contains("not enabled on this server"),
                    "{e}"
                );
            }
        }
    }
}

/// Row 6's refusal is the same bytes whether the call would have been
/// complete or not.
#[test]
fn a_refused_relaxation_is_data_free() {
    let strict = pol(PartialMode::Error, false);
    let a = with_mode(&health(), json!("disclose"));
    let on = |broken: bool| {
        bytes(&call(
            &core(Cfg {
                broken,
                policy: strict,
                ..Cfg::default()
            }),
            "search_code",
            &a,
        ))
    };
    assert_eq!(on(false), on(true));
    assert!(on(false).contains("invalid_argument"));
}

#[test]
fn unknown_values_are_invalid_argument() {
    let c = plain();
    for bad in [
        json!("Error"),
        json!("DISCLOSE"),
        json!(""),
        json!(null),
        json!(1),
        json!(true),
        json!(["error"]),
    ] {
        let e = err(call(&c, "search_code", &with_mode(&health(), bad.clone())));
        assert_eq!(e.code, ErrorCode::InvalidArgument, "{bad}");
        assert!(
            e.detail.as_deref().unwrap().contains("on_incomplete"),
            "{e}"
        );
    }
}

/// An `"error"` deployment default applies to calls that name no mode.
#[test]
fn the_deployment_default_applies_to_calls_that_name_none() {
    let c = core(Cfg {
        broken: true,
        policy: pol(PartialMode::Error, true),
        ..Cfg::default()
    });
    assert_eq!(
        err(call(&c, "search_code", &health())).code,
        ErrorCode::Incomplete
    );
    // Complete answers are unaffected.
    let ok = call(
        &c,
        "search_code",
        &json!({"query": "healthHandler", "scope": {"repos": ["fixtures/alpha"]}}),
    );
    assert!(ok.is_ok(), "{}", bytes(&ok));
}

// ----------------------------------------------------------------- scope

/// The evaluation arms are the measuring instrument: they ignore an
/// `"error"` deployment default and keep refusing the argument as the
/// unknown field it always was.
#[test]
fn evaluation_arms_are_unchanged() {
    for arm in [Arm::Search, Arm::Search1] {
        let strict = core(Cfg {
            arm,
            broken: true,
            policy: pol(PartialMode::Error, false),
            ..Cfg::default()
        });
        let base = core(Cfg {
            arm,
            broken: true,
            ..Cfg::default()
        });
        let r = call(&strict, "search_code", &health());
        assert!(r.is_ok(), "{arm}: {}", bytes(&r));
        assert_eq!(bytes(&r), bytes(&call(&base, "search_code", &health())));
        let e = err(call(
            &base,
            "search_code",
            &with_mode(&health(), json!("error")),
        ));
        assert_eq!(e.code, ErrorCode::InvalidArgument, "{arm}");
        assert!(
            e.detail.as_deref().unwrap().contains("unknown field"),
            "{e}"
        );
    }
}

/// The web UI's pages always render `complete` and `skipped[]`: an
/// `"error"` deployment default never reaches them.
#[test]
fn the_web_uis_calls_are_unchanged() {
    let strict = core(Cfg {
        broken: true,
        policy: pol(PartialMode::Error, false),
        ..Cfg::default()
    });
    let r = call_ui(&strict, "search_code", &health());
    assert!(r.is_ok(), "{}", bytes(&r));
    assert_eq!(
        bytes(&r),
        bytes(&call_ui(&broken(), "search_code", &health()))
    );
}

// ------------------------------------------------- pages (review MEDIUM 1)

/// The structured answer with its fresh tokens (snapshot, cursors)
/// normalized, for comparing two calls.
fn norm(v: &Value) -> Value {
    let mut v = v.clone();
    for k in ["snapshot", "cursor"] {
        if v[k].is_string() {
            v[k] = json!(k);
        }
    }
    if v["results"]["cursor"].is_string() {
        v["results"]["cursor"] = json!("cursor");
    }
    v
}

/// A page cut by the response cap that carries its continuation passes
/// error mode unchanged; the next page does too.
fn assert_page_passes(c: &Core, tool: &str, a: &Value) -> Value {
    let d = call(c, tool, a).unwrap().structured;
    assert_eq!(d["complete"], false, "{tool}: {d}");
    assert_eq!(d["truncation_reason"]["kind"], "cap", "{tool}: {d}");
    let o = call(c, tool, &with_mode(a, json!("error")))
        .unwrap_or_else(|e| panic!("{tool} {a}: {e}"))
        .structured;
    assert_eq!(norm(&o), norm(&d), "{tool} {a}");
    o
}

#[test]
fn error_mode_passes_cap_pages_with_their_continuation() {
    let c = core(Cfg {
        response_bytes: Some(300),
        ..Cfg::default()
    });
    // read_file: `next_offset`.
    let a = json!({"repo": "fixtures/alpha", "path": "src/main.go"});
    let o = assert_page_passes(&c, "read_file", &a);
    let next = o["results"]["next_offset"].as_u64().expect("next_offset");
    let mut b = a.clone();
    b["offset"] = json!(next);
    assert!(call(&c, "read_file", &with_mode(&b, json!("error"))).is_ok());
    // list_tree: `results.cursor`.
    let a = json!({"repo": "fixtures/alpha", "depth": 3});
    let o = assert_page_passes(&c, "list_tree", &a);
    let cur = o["results"]["cursor"].as_str().expect("results.cursor");
    let mut b = with_mode(&a, json!("error"));
    b["cursor"] = json!(cur);
    assert!(call(&c, "list_tree", &b).is_ok());
    // list_repos: the caller's own `limit`, `next_after`.
    let c = plain();
    let a = json!({"limit": 1});
    let o = assert_page_passes(&c, "list_repos", &a);
    assert!(o["results"]["next_after"].is_string(), "{o}");
}

/// A later page is checked on its own: paging `list_repos` one row at a
/// time passes every page until the one whose row is not indexed yet.
#[test]
fn a_later_page_with_a_shortfall_is_refused() {
    let c = broken();
    let mut a = json!({"limit": 1, "on_incomplete": "error"});
    let mut passed = 0;
    loop {
        let d = call(&c, "list_repos", &with_mode(&a, json!("disclose")))
            .unwrap()
            .structured;
        let r = call(&c, "list_repos", &a);
        if d["results"]["repos"][0]["repo"] == NEW {
            let e = err(r);
            assert_eq!(e.code, ErrorCode::Incomplete);
            assert_eq!(e.to_json()["error"]["skipped"], d["skipped"]);
            break;
        }
        let o = r
            .unwrap_or_else(|e| panic!("page {passed}: {e}"))
            .structured;
        assert_eq!(norm(&o), norm(&d));
        passed += 1;
        let next = o["results"]["next_after"]
            .as_str()
            .unwrap_or_else(|| panic!("never reached {NEW}: {o}"));
        a["after"] = json!(next);
    }
    assert!(passed > 0);
}

/// `list_repos {}` on a fleet of more than its default `limit` (100):
/// the first page passes with `next_after`, and so does the last.
#[test]
fn list_repos_pages_a_fleet_over_its_default_limit() {
    let dir = web::fixture_dir();
    let specs: Vec<corpus::RepoSpec> = (0..101)
        .map(|i| {
            let id: &'static str = Box::leak(format!("h/r/{i:03}").into_boxed_str());
            let b: corpus::Branch = ("main", vec![("a.txt", "a\n".to_string())]);
            (id, "main", vec![b])
        })
        .collect();
    let m = repo_copies::make_corpus_copying(&dir.join("m"), "oi", specs);
    let snap = corpus::build_index(&m, &dir.join("idx"));
    let clock = Arc::new(ManualClock::fixed());
    let c = Core::with_config(
        Arc::new(StaticSource::new(snap)),
        Arc::new(AllVisible::new(clock.now())),
        clock,
        CoreConfig {
            on_incomplete: pol(PartialMode::Error, false),
            ..Default::default()
        },
    );
    let p1 = call(&c, "list_repos", &json!({})).unwrap().structured;
    assert_eq!(p1["results"]["repos"].as_array().unwrap().len(), 100);
    assert_eq!(p1["truncation_reason"]["kind"], "cap", "{p1}");
    assert_eq!(p1["results"]["next_after"], "h/r/099");
    let p2 = call(&c, "list_repos", &json!({"after": "h/r/099"}))
        .unwrap()
        .structured;
    assert_eq!(p2["complete"], true, "{p2}");
    assert_eq!(p2["results"]["repos"][0]["repo"], "h/r/100");
}

/// R122: a ref that is not there makes the answer incomplete, so error
/// mode refuses it.
#[test]
fn error_mode_refuses_an_unknown_ref() {
    let c = plain();
    let a = json!({"query": "healthHandler", "refs": ["refs/heads/nope"]});
    let d = call(&c, "search_code", &a).unwrap().structured;
    assert_eq!(d["skipped"][0]["reason"], "unknown_ref", "{d}");
    let e = err(call(&c, "search_code", &with_mode(&a, json!("error"))));
    assert_eq!(e.code, ErrorCode::Incomplete);
    assert!(
        e.detail
            .as_deref()
            .unwrap()
            .starts_with("incomplete: unknown_ref;"),
        "{e}"
    );
}

// ------------------------------------------- transports (review LOW 3)

/// One round trip each through `/v1/tools/<tool>` (HTTP 422 and the
/// error body) and `/mcp` (`isError`, the same JSON as structured
/// content and as text), equal to the dispatcher's own error.
#[test]
fn the_refusal_over_http_and_mcp() {
    let a = with_mode(&health(), json!("error"));
    let want = err(call(&broken(), "search_code", &a)).to_json();
    assert_eq!(want["error"]["code"], "incomplete");
    let s = web::serve(broken(), web::tokens(), None, |_| {});
    let auth = format!("Bearer {}", web::ALICE);
    let h: Vec<(&str, &str)> = vec![
        ("Host", &s.host),
        ("Content-Type", "application/json"),
        ("Accept", "application/json, text/event-stream"),
        ("MCP-Protocol-Version", "2025-06-18"),
        ("Authorization", &auth),
    ];
    let r = web::raw(
        &s.addr,
        "POST",
        "/v1/tools/search_code",
        &h,
        a.to_string().as_bytes(),
    );
    assert_eq!(r.status, 422, "{}", r.text());
    let body: Value = serde_json::from_slice(&r.body).unwrap();
    assert_eq!(body, want);
    let req = json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call",
        "params": {"name": "search_code", "arguments": a}});
    let r = web::raw(&s.addr, "POST", "/mcp", &h, req.to_string().as_bytes());
    assert_eq!(r.status, 200, "{}", r.text());
    let m: Value = serde_json::from_slice(&r.body).unwrap();
    assert_eq!(m["result"]["isError"], true, "{m}");
    assert_eq!(m["result"]["structuredContent"], want, "{m}");
    let text = m["result"]["content"][0]["text"].as_str().unwrap();
    assert_eq!(serde_json::from_str::<Value>(text).unwrap(), want);
    // A page passes on both.
    let page = json!({"limit": 1, "on_incomplete": "error"});
    let r = web::raw(
        &s.addr,
        "POST",
        "/v1/tools/list_repos",
        &h,
        page.to_string().as_bytes(),
    );
    assert_eq!(r.status, 200, "{}", r.text());
}

/// R175: a view that carries `setup_skipped` (the quick start's scan
/// skipped directories) makes every default tool's answer incomplete with
/// one view-wide `setup_skipped` entry, the web UI's calls included, and
/// error mode refuses it.
#[test]
fn setup_skipped_makes_every_answer_incomplete() {
    #[derive(Debug)]
    struct Skipped(AllVisible);
    impl Visibility for Skipped {
        fn view(&self, p: &Principal, snap: &dyn IndexSnapshot) -> anyhow::Result<VisibleView> {
            Ok(self.0.view(p, snap)?.with_setup_skipped(2))
        }
    }
    let clock = Arc::new(ManualClock::fixed());
    let c = Core::with_config(
        Arc::new(StaticSource::new(fixture().snap.clone())),
        Arc::new(Skipped(AllVisible::new(clock.now()))),
        clock,
        CoreConfig {
            toolset: Toolset::new(Arm::Default, None).unwrap(),
            ..Default::default()
        },
    );
    let calls = [
        ("search_code", health()),
        ("glob", json!({"pattern": "**/*.go"})),
        ("list_tree", json!({"repo": "fixtures/alpha"})),
        (
            "read_file",
            json!({"repo": "fixtures/alpha", "path": "src/main.go", "limit": 5}),
        ),
        ("list_refs", json!({"repo": "fixtures/alpha"})),
        ("list_repos", json!({})),
        (
            "compare_revisions",
            json!({"repo": "fixtures/alpha", "base": "main", "head": "main"}),
        ),
        (
            "where_else",
            json!({"target": {"file": {"repo": "fixtures/alpha", "path": "src/main.go"}}}),
        ),
        ("explain_query", health()),
    ];
    for (tool, a) in calls {
        for o in [call(&c, tool, &a), call_ui(&c, tool, &a)] {
            // The web UI calls only some of the tools.
            if matches!(&o, Err(e) if e.code == ErrorCode::UnknownTool) {
                continue;
            }
            let o = o.unwrap_or_else(|e| panic!("{tool}: {e}"));
            assert_eq!(o.structured["complete"], false, "{tool}: {}", o.structured);
            let s: Vec<&Value> = o.structured["skipped"]
                .as_array()
                .unwrap()
                .iter()
                .filter(|s| s["reason"] == "setup_skipped")
                .collect();
            assert_eq!(s.len(), 1, "{tool}: {}", o.structured);
            assert_eq!(s[0]["count"], 2, "{tool}");
            // A view-wide entry: it names no repository.
            assert!(s[0]["scope"].get("repo").is_none(), "{tool}");
        }
        let e = err(call(&c, tool, &with_mode(&a, json!("error"))));
        assert_eq!(e.code, ErrorCode::Incomplete, "{tool}");
    }
}
