//! The alt-backend seam (design alt-backends §11.2, §11.4, §11.5, §7):
//!
//! - **`select` against `Ctx::run`**: a test backend hands `select` the
//!   lanternfish engine's *exhaustive* groups; every `search_code` answer of
//!   the battery (modes, k, `per_repo_limit`, scopes, refs, D8 strings) must
//!   equal the native one byte for byte (tokens aside).
//! - **Catalog-only guard**: no call on an alt core reaches the engine's
//!   search methods.
//! - **Navigation identity (I2)**: glob, list_tree, read_file, list_refs and
//!   compare_revisions are identical on both cores.
//! - **`explain_query`**: lanternfish output keeps its exact fields; an alt
//!   backend leaves the index facts out and adds nothing: its plan goes to
//!   the operator log, never to the answer (thesis-test §17.2).

#[path = "support/alt.rs"]
mod alt;
#[path = "support/cached.rs"]
mod cached;
#[path = "support/fixture_dir.rs"]
mod dirs;
use dirs::fixture_dir;

use std::collections::{BTreeSet, HashMap};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use alt::{alt_core, call, fixture, native_core, nav_battery, search_battery};
use lanternfish_server::admission::{Budgets, CancelToken, Class};
use lanternfish_server::alt::{BackendPlan, Found, SearchBackend, Shortfall, ShortfallKind};
use lanternfish_server::clock::{Clock, ManualClock};
use lanternfish_server::core::{BUDGET_HINT, Core, CoreConfig, Ctx, RunOpts, Scope};
use lanternfish_server::error::ToolError;
use lanternfish_server::explain::explain_query;
use lanternfish_server::principal::Principal;
use lanternfish_server::program::Program;
use lanternfish_server::search_code::SearchCodeArgs;
use lanternfish_server::snapshot::{IndexSnapshot, StaticSource};
use lanternfish_server::toolset::{Arm, Toolset};
use lanternfish_server::visibility::AllVisible;
use serde_json::json;

/// The deadline the last `explain` call was given, in seconds.
static LAST_PLAN_DEADLINE_S: AtomicU64 = AtomicU64::new(0);

/// The lanternfish engine as a backend: exhaustive groups from a native
/// core over the same snapshot, mapped onto the alt scope's refs.
#[derive(Debug)]
struct NativeAsBackend {
    native: Core,
}

impl SearchBackend for NativeAsBackend {
    fn name(&self) -> &'static str {
        "native-test"
    }

    fn served_refs(&self) -> Vec<(String, String, String)> {
        self.native.catalog_pins()
    }

    fn identity_config(&self) -> serde_json::Map<String, serde_json::Value> {
        serde_json::Map::new()
    }

    fn find(
        &self,
        ctx: &Ctx,
        prog: &Program,
        scope: &Scope,
        opts: &RunOpts,
        _deadline: Duration,
    ) -> Result<Found, ToolError> {
        let mut by_name = HashMap::new();
        let mut repos = BTreeSet::new();
        let mut refs = BTreeSet::new();
        for h in scope.refs() {
            let (r, n) = ctx.ref_name(h);
            by_name.insert((r.to_string(), n.to_string()), *h);
            repos.insert(r.to_string());
            refs.insert(n.to_string());
        }
        let nctx = self.native.begin(&Principal::user("alice"), None)?;
        let repos: Vec<String> = repos.into_iter().collect();
        let refs: Vec<String> = refs.into_iter().collect();
        let nscope = nctx.scope_where(Some(&repos), Some(&refs), &|_| true)?;
        let o = nctx.run(
            prog,
            &nscope,
            &RunOpts {
                k: None,
                class: Class::Batch,
                line_text: opts.line_text,
                shown: None,
                cancel: CancelToken::new(),
                per_repo_limit: None,
                post: None,
                rank: None,
            },
        )?;
        assert!(o.complete, "the native exhaustive run must be complete");
        let mut found = Found::default();
        for mut g in o.groups {
            let (r, n) = nctx.ref_name(&g.rf);
            if let Some(h) = by_name.get(&(r.to_string(), n.to_string())) {
                g.rf = *h;
                found.groups.push(g);
            }
        }
        // Any order is allowed.
        found.groups.reverse();
        Ok(found)
    }

    fn explain(
        &self,
        _ctx: &Ctx,
        _prog: &Program,
        _scope: &Scope,
        deadline: Duration,
    ) -> Result<BackendPlan, ToolError> {
        LAST_PLAN_DEADLINE_S.store(deadline.as_secs(), Ordering::SeqCst);
        Ok(BackendPlan {
            name: "native-test",
            query: None,
            pin: None,
            deadline_s: deadline.as_secs(),
            note: "test".into(),
            ..Default::default()
        })
    }
}

fn cores() -> (Core, Core, Arc<std::sync::atomic::AtomicU64>) {
    let f = fixture();
    let native = native_core(&f.snap);
    let backend = NativeAsBackend {
        native: native_core(&f.snap),
    };
    let (alt, counter) = alt_core(&f.snap, alt::alt(Arc::new(backend)));
    (native, alt, counter)
}

#[test]
fn select_equals_ctx_run_on_the_battery() {
    let (native, alt, counter) = cores();
    let battery = search_battery();
    let (mut ok, mut repo_cap, mut k_limit) = (0, 0, 0);
    for a in &battery {
        let n = call(&native, "search_code", a);
        let z = call(&alt, "search_code", a);
        assert_eq!(n, z, "request {a}");
        ok += usize::from(n.get("ok").is_some());
        let s = n.to_string();
        repo_cap += usize::from(s.contains("\"repo_cap\""));
        k_limit += usize::from(s.contains("\"k_limit\""));
    }
    assert!(ok > battery.len() / 2, "most requests succeed ({ok})");
    // Not vacuous: the limits and truncations were exercised.
    assert!(
        repo_cap > 10 && k_limit > 10,
        "repo_cap {repo_cap}, k_limit {k_limit}"
    );
    assert_eq!(
        counter.load(Ordering::Relaxed),
        0,
        "alt core reached the engine"
    );
}

#[test]
fn navigation_is_identical() {
    let (native, alt, counter) = cores();
    for (tool, a) in nav_battery(&fixture().manifest) {
        assert_eq!(call(&native, tool, &a), call(&alt, tool, &a), "{tool} {a}");
    }
    assert_eq!(counter.load(Ordering::Relaxed), 0);
}

#[test]
fn explain_query_fields() {
    let (native, alt, counter) = cores();
    let a = json!({"query": "healthHandler", "refs": ["refs/**"]});
    let n = call(&native, "explain_query", &a);
    // The lanternfish output keeps every field, in its serialization order
    // (serialized from the struct: `Value` would sort the keys).
    let args: SearchCodeArgs = serde_json::from_value(a.clone()).unwrap();
    let s = serde_json::to_string(
        &explain_query(
            &native,
            &Principal::user("alice"),
            &args,
            &CancelToken::new(),
        )
        .unwrap()
        .results,
    )
    .unwrap();
    let keys = [
        "\"syntax\"",
        "\"mode\"",
        "\"k\"",
        "\"class\"",
        "\"atoms\"",
        "\"grams\"",
        "\"full_scan\"",
        "\"scope\"",
        "\"budgets\"",
        "\"candidates\"",
        "\"warnings\"",
    ];
    let pos: Vec<usize> = keys
        .iter()
        .map(|k| s.find(k).unwrap_or_else(|| panic!("{k} missing in {s}")))
        .collect();
    assert!(pos.windows(2).all(|w| w[0] < w[1]), "{s}");
    assert!(!s.contains("\"backend\""), "{s}");
    assert!(n["ok"]["results"]["atoms"][0]["grams"].as_u64().unwrap() > 0);

    let z = call(&alt, "explain_query", &a);
    let zo = &z["ok"]["results"];
    let no = &n["ok"]["results"];
    // The same keys minus the index facts; no key only an alt arm has.
    let keys_of = |v: &serde_json::Value| -> BTreeSet<String> {
        v.as_object().unwrap().keys().cloned().collect()
    };
    let mut want = keys_of(no);
    want.remove("budgets");
    want.remove("candidates");
    assert_eq!(keys_of(zo), want, "{z}");
    assert_eq!(keys_of(&z["ok"]), keys_of(&n["ok"]), "{z}");
    assert!(!z.to_string().contains("native-test"), "{z}");
    assert_eq!(LAST_PLAN_DEADLINE_S.load(Ordering::SeqCst), 60);
    for gone in ["budgets", "candidates"] {
        assert!(zo.get(gone).is_none(), "{gone} on an alt backend: {z}");
    }
    assert!(zo["atoms"][0].get("grams").is_none());
    assert!(zo["atoms"][0].get("full_scan").is_none());
    for same in ["syntax", "mode", "k", "class", "scope"] {
        assert_eq!(zo[same], no[same], "{same}");
    }
    assert_eq!(
        zo["atoms"][0]["effective_regex"],
        no["atoms"][0]["effective_regex"]
    );
    // Batch class: five times the deadline.
    let b = call(&alt, "explain_query", &json!({"query": "x", "k": null}));
    assert!(b["ok"]["results"].get("backend").is_none(), "{b}");
    assert_eq!(LAST_PLAN_DEADLINE_S.load(Ordering::SeqCst), 300, "{b}");
    assert_eq!(counter.load(Ordering::Relaxed), 0);
}

#[test]
fn catalog_only_blocks_the_engine() {
    let f = fixture();
    let cat = lanternfish_server::alt::CatalogOnly::new(f.snap.clone());
    let q = lanternfish_core::Query {
        id: "t".into(),
        class: lanternfish_core::QueryClass::C1,
        pattern: "x".into(),
        is_regex: false,
        case_sensitive: true,
        filters: Default::default(),
        k: None,
    };
    assert!(cat.plan(&q).is_err());
    assert!(cat.docs_of_refs(&roaring::RoaringBitmap::new()).is_err());
    assert!(cat.expander().is_err());
    assert_eq!(cat.blocked_calls(), 3);
    assert_eq!(cat.provenance(), f.snap.provenance());
    assert_eq!(cat.internal_generation(), f.snap.internal_generation());
}

#[test]
fn api_search_is_not_served_on_an_alt_backend() {
    let (native, alt, _) = cores();
    assert_eq!(native.backend_name(), None);
    assert_eq!(alt.backend_name(), Some("native-test"));
}

/// A backend that finds nothing and reports one shortfall of `kind` over
/// the whole scope.
#[derive(Debug)]
struct ShortBackend(ShortfallKind);

impl SearchBackend for ShortBackend {
    fn name(&self) -> &'static str {
        "short-test"
    }

    fn served_refs(&self) -> Vec<(String, String, String)> {
        Vec::new()
    }

    fn identity_config(&self) -> serde_json::Map<String, serde_json::Value> {
        serde_json::Map::new()
    }

    fn find(
        &self,
        _ctx: &Ctx,
        _prog: &Program,
        _scope: &Scope,
        _opts: &RunOpts,
        _deadline: Duration,
    ) -> Result<Found, ToolError> {
        Ok(Found {
            groups: Vec::new(),
            shortfall: vec![Shortfall {
                kind: self.0,
                rf: None,
                count: None,
            }],
        })
    }

    fn explain(
        &self,
        _ctx: &Ctx,
        _prog: &Program,
        _scope: &Scope,
        _deadline: Duration,
    ) -> Result<BackendPlan, ToolError> {
        Ok(BackendPlan::default())
    }
}

/// `(reason, hint)` of every skipped entry but the path-only counts a
/// path-less answer carries (R114 stage B; the same for every arm).
fn hints(v: &serde_json::Value) -> BTreeSet<(String, String)> {
    v["ok"]["skipped"]
        .as_array()
        .unwrap_or_else(|| panic!("{v}"))
        .iter()
        .filter(|s| !lanternfish_server::meta::is_path_only(s["reason"].as_str().unwrap()))
        .map(|s| {
            (
                s["reason"].as_str().unwrap().to_string(),
                s["suggested"]["hint"].as_str().unwrap().to_string(),
            )
        })
        .collect()
}

#[test]
fn budget_hint_is_the_engines_and_no_hint_names_an_engine() {
    // A native budget cut (a tight verification budget) ...
    let f = fixture();
    let clock = Arc::new(ManualClock::fixed());
    let tight = Core::with_config(
        Arc::new(StaticSource::new(f.snap.clone())),
        Arc::new(AllVisible::new(clock.now())),
        clock,
        CoreConfig {
            toolset: Toolset::new(Arm::Search, None).unwrap(),
            budgets: Budgets {
                verify_bytes_interactive: 4 << 10,
                verify_bytes_batch: 4 << 10,
                ..Budgets::default()
            },
            ..Default::default()
        },
    );
    // Rescoped (R107): case-sensitive, as "e" (any case) matches edge's
    // file at a non-UTF-8 path; edge's large files still meet the budget.
    let a = json!({"query": "e", "case_sensitive": true, "refs": ["refs/**"], "k": null});
    let n = call(&tight, "search_code", &a);
    assert_eq!(n["ok"]["truncation_reason"]["kind"], "budget", "{n}");
    let native: BTreeSet<(String, String)> = hints(&n);
    assert_eq!(
        native,
        BTreeSet::from([("budget".to_string(), BUDGET_HINT.to_string())])
    );
    // ... carries the very hint an alt backend's budget shortfall does.
    for kind in [
        ShortfallKind::Budget,
        ShortfallKind::RefNotIndexed,
        ShortfallKind::NotIndexed,
        ShortfallKind::BackendError,
    ] {
        let (c, _) = alt_core(&f.snap, alt::alt(Arc::new(ShortBackend(kind))));
        let v = call(&c, "search_code", &a);
        assert_eq!(
            hints(&v),
            BTreeSet::from([(kind.reason().to_string(), kind.hint().to_string())]),
            "{v}"
        );
        assert_eq!(v["ok"]["complete"], false);
        if kind == ShortfallKind::Budget {
            assert_eq!(hints(&v), native);
        }
        // Caught by `call`'s neutrality check as well.
        assert!(!kind.hint().contains("backend"), "{}", kind.hint());
    }
}

#[test]
fn the_neutrality_check_catches_engine_names() {
    for (out, args) in [
        (json!({"ok": {"x": "the rg backend"}}), json!({})),
        (json!({"err": {"detail": "Zoekt drifted"}}), json!({})),
        (json!({"text": "checkouts missing"}), json!({})),
        (json!({"ok": {"x": "RE2 says"}}), json!({"query": "y"})),
        // A short query must not blank the answer.
        (json!({"ok": {"x": "zoekt"}}), json!({"query": "e"})),
    ] {
        let r = std::panic::catch_unwind(|| alt::assert_neutral(&out, &args));
        assert!(r.is_err(), "not caught: {out}");
    }
    // The caller's own input and words that merely contain `rg` pass.
    alt::assert_neutral(
        &json!({"ok": {"atoms": [{"pattern": "zoekt rg"}], "syntax": "zoekt", "x": "large org args"}}),
        &json!({"query": "zoekt rg", "syntax": "zoekt"}),
    );
}

/// [`NativeAsBackend`]'s rows, and a budget shortfall over the scope.
#[derive(Debug)]
struct CutBackend(NativeAsBackend);

impl SearchBackend for CutBackend {
    fn name(&self) -> &'static str {
        "cut-test"
    }

    fn served_refs(&self) -> Vec<(String, String, String)> {
        self.0.served_refs()
    }

    fn identity_config(&self) -> serde_json::Map<String, serde_json::Value> {
        serde_json::Map::new()
    }

    fn find(
        &self,
        ctx: &Ctx,
        prog: &Program,
        scope: &Scope,
        opts: &RunOpts,
        deadline: Duration,
    ) -> Result<Found, ToolError> {
        let mut found = self.0.find(ctx, prog, scope, opts, deadline)?;
        found.shortfall.push(Shortfall {
            kind: ShortfallKind::Budget,
            rf: None,
            count: None,
        });
        Ok(found)
    }

    fn explain(
        &self,
        ctx: &Ctx,
        prog: &Program,
        scope: &Scope,
        deadline: Duration,
    ) -> Result<BackendPlan, ToolError> {
        self.0.explain(ctx, prog, scope, deadline)
    }
}

/// A backend's budget shortfall does not hide that `k` cut its rows.
#[test]
fn a_backend_budget_cut_does_not_hide_the_k_cut() {
    let f = fixture();
    let native = NativeAsBackend {
        native: alt::native_core(&f.snap),
    };
    let (c, _) = alt_core(&f.snap, alt::alt(Arc::new(CutBackend(native))));
    for (k, also) in [(json!(1), Some(json!(["k_limit"]))), (json!(null), None)] {
        let v = call(&c, "search_code", &json!({"query": "package", "k": k}));
        let t = &v["ok"]["truncation_reason"];
        assert_eq!(t["kind"], "budget", "{v}");
        assert_eq!(t.get("also"), also.as_ref(), "{v}");
    }
}
