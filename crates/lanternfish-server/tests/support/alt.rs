//! Shared pieces of the alt-backend tests (design alt-backends §11): the
//! fixture catalog, cores with and without a backend, token-normalized
//! tool calls, and the request batteries.

#![allow(dead_code)]

use std::path::PathBuf;
use std::sync::atomic::AtomicU64;
use std::sync::{Arc, OnceLock};

use lanternfish_core::{Engine, Manifest, fixtures};
use lanternfish_index::SpikeEngine;
use lanternfish_server::admission::{CancelToken, Class};
use lanternfish_server::alt::{AltBackend, BackendPlan, CatalogOnly, SearchBackend};
use lanternfish_server::clock::{Clock, ManualClock};
use lanternfish_server::core::{Core, CoreConfig, RunOpts};
use lanternfish_server::principal::Principal;
use lanternfish_server::search_code::{SearchCodeArgs, compile};
use lanternfish_server::snapshot::{IndexSnapshot, SpikeSnapshot, StaticSource};
use lanternfish_server::tools;
use lanternfish_server::toolset::{Arm, Toolset};
use lanternfish_server::visibility::AllVisible;
use serde_json::{Value, json};

pub struct Fx {
    pub root: PathBuf,
    pub manifest: Manifest,
    pub snap: Arc<dyn IndexSnapshot>,
}

/// The fixture corpus and its lanternfish index (once per test binary).
pub fn fixture() -> &'static Fx {
    static F: OnceLock<Fx> = OnceLock::new();
    F.get_or_init(|| {
        let root = crate::fixture_dir();
        let m = fixtures::build(&root.join("fixtures")).unwrap();
        let idx = root.join("idx");
        std::fs::create_dir_all(&idx).unwrap();
        SpikeEngine::legacy_d2().index(&m, &idx).unwrap();
        let snap: Arc<dyn IndexSnapshot> = Arc::new(SpikeSnapshot::open(&m, &idx, 1).unwrap());
        Fx {
            root,
            manifest: m,
            snap,
        }
    })
}

fn config(backend: Option<AltBackend>) -> CoreConfig {
    CoreConfig {
        toolset: Toolset::new(Arm::Search, None).unwrap(),
        backend,
        ..Default::default()
    }
}

/// The lanternfish engine, `--arm search`, AllVisible.
pub fn native_core(snap: &Arc<dyn IndexSnapshot>) -> Core {
    let clock = Arc::new(ManualClock::fixed());
    Core::with_config(
        Arc::new(StaticSource::new(snap.clone())),
        Arc::new(AllVisible::new(clock.now())),
        clock,
        config(None),
    )
}

/// `backend` over the catalog-only `snap`; returns the blocked-call
/// counter too.
pub fn alt_core(snap: &Arc<dyn IndexSnapshot>, b: AltBackend) -> (Core, Arc<AtomicU64>) {
    let clock = Arc::new(ManualClock::fixed());
    let cat = CatalogOnly::new(snap.clone());
    let counter = cat.counter();
    let core = Core::with_config(
        Arc::new(StaticSource::new(Arc::new(cat))),
        Arc::new(AllVisible::new(clock.now())),
        clock,
        config(Some(b)),
    );
    (core, counter)
}

pub fn alt(b: Arc<dyn SearchBackend>) -> AltBackend {
    AltBackend::new(b)
}

/// The backend plan `explain_query` logs for `args` (operator-only; never
/// in tool output).
pub fn plan(core: &Core, args: &Value) -> BackendPlan {
    let a: SearchCodeArgs = serde_json::from_value(args.clone()).unwrap();
    let c = compile(&a).unwrap();
    let ctx = core.begin(&Principal::user("alice"), None).unwrap();
    let repos = a.scope.as_ref().and_then(|s| s.repos.as_deref());
    let scope = ctx
        .scope_where(repos, a.refs.as_deref(), &|r| c.program.repo_may_pass(r))
        .unwrap();
    ctx.backend_plan(&c.program, &scope, c.class)
        .expect("an alt core")
        .unwrap()
}

/// A line's number and its own bytes.
pub type RawLine = (u64, Vec<u8>);

/// The own bytes of the altered lines that a query finds in one file: of
/// the search's groups, and the first line of its tally.
pub fn raw_lines(core: &Core, query: &str) -> (Vec<RawLine>, RawLine) {
    let a: SearchCodeArgs = serde_json::from_value(json!({"query": query})).unwrap();
    let c = compile(&a).unwrap();
    let ctx = core.begin(&Principal::user("alice"), None).unwrap();
    let scope = ctx.scope_where(None, None, &|_| true).unwrap();
    let o = ctx.run(&c.program, &scope, &RunOpts::new(Some(5))).unwrap();
    assert_eq!(o.groups.len(), 1);
    let raw = o.groups[0].raw_lines.iter();
    let raw = raw.map(|(n, l)| (n, l.to_vec())).collect();
    let o = ctx
        .tally(&c.program, &scope, Class::Batch, CancelToken::new())
        .unwrap();
    assert_eq!(o.tally.len(), 1);
    let (_, n, first) = o.tally[0].first.clone();
    (raw, (n, first))
}

/// Replace the per-call tokens (`snapshot`, cursors) by placeholders, in
/// the structured content and in the text.
fn normalize(mut v: Value, text: &mut String) -> Value {
    fn walk(v: &mut Value, tokens: &mut Vec<String>) {
        match v {
            Value::Object(m) => {
                for (k, x) in m.iter_mut() {
                    if (k == "snapshot" || k == "cursor")
                        && let Some(s) = x.as_str()
                    {
                        tokens.push(s.to_string());
                        *x = json!("TOKEN");
                    } else {
                        walk(x, tokens);
                    }
                }
            }
            Value::Array(a) => a.iter_mut().for_each(|x| walk(x, tokens)),
            _ => {}
        }
    }
    let mut tokens = Vec::new();
    walk(&mut v, &mut tokens);
    for t in tokens {
        *text = text.replace(&t, "TOKEN");
    }
    v
}

/// Words that name an engine or its machinery (thesis-test §17.2), and
/// the phrase the old alt-only hints used: none may reach the agent from an
/// alt core, outside the caller's own input.
const ENGINE_WORDS: [&str; 7] = [
    "zoekt",
    "ripgrep",
    "rg",
    "re2",
    "webserver",
    "checkout",
    "search backend",
];

/// Alt-core tool outputs [`call`] checked with [`assert_neutral`].
pub static NEUTRAL_CHECKS: AtomicU64 = AtomicU64::new(0);

/// Panic if the serialized `out` (structured, text, error detail and hint)
/// names an engine. The caller's own `query` and a `syntax: "zoekt"` echo
/// are removed first (the query only when it holds an engine word); `rg`
/// counts only as a whole word.
pub fn assert_neutral(out: &Value, args: &Value) {
    let mut s = out.to_string().to_ascii_lowercase();
    if let Some(q) = args.get("query").and_then(Value::as_str) {
        let q = Value::from(q).to_string();
        let q = q[1..q.len() - 1].to_ascii_lowercase();
        // Only a query that itself holds an engine word is stripped: a
        // short one (`e`) would otherwise blank the whole answer.
        if ENGINE_WORDS.iter().any(|w| q.contains(w)) {
            s = s.replace(&q, " ");
        }
    }
    if args.get("syntax").and_then(Value::as_str) == Some("zoekt") {
        // The echo, compact in the structured form and pretty in the text
        // (escaped once more inside the serialized `text` string).
        for echo in ["\"syntax\":\"zoekt\"", "\\\"syntax\\\": \\\"zoekt\\\""] {
            s = s.replace(echo, " ");
        }
    }
    for w in ENGINE_WORDS {
        let hit = s.match_indices(w).any(|(i, _)| {
            if w != "rg" {
                return true;
            }
            let b = s.as_bytes();
            let word = |c: u8| c.is_ascii_alphanumeric() || c == b'_';
            !(i > 0 && word(b[i - 1])) && !b.get(i + 2).is_some_and(|&c| word(c))
        });
        assert!(!hit, "an alt-core answer names the engine ({w:?}): {out}");
    }
    NEUTRAL_CHECKS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
}

/// `{"ok": structured, "text": …}` or `{"err": …}`, tokens normalized.
/// On an alt core every answer is checked with [`assert_neutral`].
pub fn call(core: &Core, tool: &str, args: &Value) -> Value {
    let out = call_raw(core, tool, args);
    if core.backend_name().is_some() {
        assert_neutral(&out, args);
    }
    out
}

fn call_raw(core: &Core, tool: &str, args: &Value) -> Value {
    match tools::call(
        core,
        &Principal::user("alice"),
        tool,
        args,
        CancelToken::new(),
    ) {
        Ok(o) => {
            let mut text = o.text;
            let s = normalize(o.structured, &mut text);
            json!({"ok": s, "text": text})
        }
        Err(e) => json!({"err": e.to_json(), "text": tools::error_text(&e)}),
    }
}

/// Every golden query (structured form), plus extra patterns.
fn patterns() -> Vec<Value> {
    let mut v: Vec<Value> = fixtures::golden()
        .unwrap()
        .into_iter()
        .filter(|c| c.query.filters.repo.as_ref().is_none_or(|r| !r.is_empty()))
        .map(|c| {
            let q = c.query;
            let mut a = json!({"query": q.pattern, "regex": q.is_regex, "case_sensitive": q.case_sensitive});
            if let Some(r) = q.filters.repo {
                a["scope"] = json!({"repos": r});
            }
            a
        })
        .collect();
    for (p, re, cs) in [
        ("retries", false, false),
        ("feature", false, false),
        ("func", false, true),
        ("e", false, false),
        ("[a-z]+", true, false),
        ("package", false, true),
        ("Handler", false, true),
        ("main", false, false),
    ] {
        v.push(json!({"query": p, "regex": re, "case_sensitive": cs}));
    }
    // D8 strings: AND, OR, NOT, file:, lang:, repo:, case.
    for d8 in [
        "case:yes func -healthHandler",
        r"(file:\.go$ or file:\.rs$) func",
        "lang:go func",
        "-file:test func",
        "retries or feature",
        "repo:alpha func",
        "-repo:fork main",
        "case:no HANDLER",
        "case:yes Handler (ctx or error)",
        "func -(Handler or main)",
        "select:repo func",
    ] {
        v.push(json!({"query": d8, "syntax": "zoekt"}));
    }
    v
}

/// `search_code` requests: every pattern under several modes, k, limits,
/// scopes and refs.
pub fn search_battery() -> Vec<Value> {
    let variants: Vec<Value> = vec![
        json!({"k": null}),
        json!({"k": null, "refs": ["refs/**"]}),
        json!({"mode": "files", "k": null, "refs": ["refs/**"]}),
        json!({"mode": "repo_counts", "refs": ["refs/**"]}),
        json!({"k": 1, "refs": ["refs/**"]}),
        json!({"k": 3, "refs": ["refs/**"], "response_format": "detailed"}),
        json!({"mode": "files", "k": 2, "per_repo_limit": 1, "refs": ["refs/**"]}),
        json!({"mode": "files", "k": 5, "per_repo_limit": 2, "refs": ["refs/**"]}),
        json!({"mode": "files", "k": null, "per_repo_limit": 1, "refs": ["refs/heads/*"]}),
        json!({"lines_per_file": 1, "refs": ["!refs/tags/*"]}),
        json!({"refs": ["main", "refs/tags/v1.0"], "scope": {"path": "src/**"}}),
        json!({"mode": "files", "refs": ["refs/**"], "scope": {"path": "**/*.go"}}),
    ];
    let mut out = Vec::new();
    for p in patterns() {
        for v in &variants {
            let mut a = p.clone();
            for (k, x) in v.as_object().unwrap() {
                if k == "scope" {
                    let mut s = a.get("scope").cloned().unwrap_or(json!({}));
                    for (sk, sx) in x.as_object().unwrap() {
                        s[sk] = sx.clone();
                    }
                    a["scope"] = s;
                } else {
                    a[k] = x.clone();
                }
            }
            out.push(a);
        }
    }
    out
}

/// Navigation calls (I2): glob, list_tree, read_file, list_refs,
/// compare_revisions.
pub fn nav_battery(m: &Manifest) -> Vec<(&'static str, Value)> {
    let mut v = vec![
        (
            "glob",
            json!({"pattern": "**", "refs": ["refs/**"], "k": 10000}),
        ),
        (
            "glob",
            json!({"pattern": "**/*.go", "refs": ["refs/**"], "k": 3}),
        ),
        (
            "glob",
            json!({"pattern": "assets/**", "scope": {"repos": ["fixtures/edge"]}}),
        ),
        ("list_tree", json!({"repo": "fixtures/edge"})),
        (
            "read_file",
            json!({"repo": "fixtures/alpha", "path": "src/main.go"}),
        ),
        (
            "read_file",
            json!({"repo": "fixtures/edge", "path": "binary.bin"}),
        ),
        (
            "read_file",
            json!({"repo": "fixtures/edge", "path": "late_nul.txt"}),
        ),
        (
            "compare_revisions",
            json!({"repo": "fixtures/edge", "base": "main", "head": "next", "patch": true, "k": 10000}),
        ),
    ];
    for r in &m.repos {
        v.push(("list_refs", json!({"repo": r.repo_id})));
        v.push(("list_tree", json!({"repo": r.repo_id, "refs": ["refs/**"]})));
    }
    v
}
