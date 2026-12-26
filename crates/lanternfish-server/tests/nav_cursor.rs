//! Cursors of the navigation tools and the `/symbol` next page (decision
//! D47 item 3; design `docs/design/nav.md` §19.2).
//!
//! - **Coverage.** Following `results.cursor` from the first page gives,
//!   concatenated, exactly the rows of the whole answer, each once, in
//!   order: for both tools, with and without `roles`, at every `limit`
//!   from 1 to n + 1, and under small response caps. Every page carries
//!   the whole answer's counts, `counts.before`, the same snapshot token,
//!   and `complete: false` with `truncation_reason: cap` until the last.
//! - **Errors.** A garbage, foreign, expired or snapshot-token cursor is
//!   the one `snapshot_expired` of `compare_revisions` (lease.rs); the
//!   owner's live cursor with other arguments, the other tool or another
//!   lease's snapshot is `invalid_argument`; argument errors come first.
//! - **Revocation** between pages applies to the next page.
//! - **Evaluation arms** neither offer nor accept a cursor, and answer as
//!   before; the web UI's calls page on every arm.
//! - **Outline** pages the same way.

#[path = "support/fixture_dir.rs"]
mod fixture_dirs;

#[path = "support/corpus.rs"]
mod corpus;

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use corpus::{RepoSpec, make_corpus};
use lanternfish_core::{Engine, Manifest};
use lanternfish_index::SpikeEngine;
use lanternfish_index::nav::NavBuild;
use lanternfish_server::admission::{Budgets, CancelToken};
use lanternfish_server::clock::{Clock, ManualClock};
use lanternfish_server::core::{Core, CoreConfig};
use lanternfish_server::nav::{self, MORE_ROWS_CURSOR_HINT, NAV_TOOL_NAMES, NO_CURSOR};
use lanternfish_server::principal::Principal;
use lanternfish_server::snapshot::{IndexSnapshot, SpikeSnapshot, StaticSource};
use lanternfish_server::tools;
use lanternfish_server::toolset::{Arm, Toolset};
use lanternfish_server::visibility::{RefSetVisibility, Visibility, VisibleView};
use serde_json::{Value, json};

const GARBAGE: &str = "lfc1.AAAAAAAAAAAAAAAAAAAAAA";

/// A Go file with `n` uses of `parseConfig`, one definition, a comment
/// and a string.
fn go(n: usize, tag: &str) -> String {
    let mut s = format!(
        "package {tag}\n\n// parseConfig is here too.\nfunc parseConfig() string {{ return \"parseConfig\" }}\n"
    );
    for i in 0..n {
        s.push_str(&format!("func use{i}() {{ _ = parseConfig() }}\n"));
    }
    s
}

/// A Go file with `n` function definitions (the outline).
fn many_defs(n: usize) -> String {
    let mut s = "package many\n\n".to_string();
    for i in 0..n {
        s.push_str(&format!("func f{i:03}() {{}}\n"));
    }
    s
}

fn specs() -> Vec<RepoSpec> {
    vec![
        (
            "h/acme/api",
            "main",
            vec![
                (
                    "main",
                    vec![
                        ("src/a.go", go(4, "a")),
                        ("src/b.go", go(2, "b")),
                        (
                            "docs/notes.md",
                            "Call parseConfig, then parseConfig.\n".into(),
                        ),
                        ("src/many.go", many_defs(40)),
                    ],
                ),
                ("dev", vec![("src/a.go", go(3, "a"))]),
            ],
        ),
        (
            "h/acme/lib",
            "main",
            vec![("main", vec![("lib/c.go", go(5, "c"))])],
        ),
    ]
}

struct Fx {
    _dir: tempfile::TempDir,
    _m: Manifest,
    snap: Arc<dyn IndexSnapshot>,
}

fn fx() -> &'static Fx {
    static F: OnceLock<Fx> = OnceLock::new();
    F.get_or_init(|| {
        let dir = fixture_dirs::static_tempdir();
        let m = make_corpus(&dir.path().join("mirrors"), "navcur", specs());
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
            _m: m,
            snap: Arc::new(snap),
        }
    })
}

/// Alice and bob see everything until `revoked`; then alice loses
/// `h/acme/lib`.
#[derive(Debug)]
struct Revocable {
    revoked: AtomicBool,
    all: RefSetVisibility,
    some: RefSetVisibility,
}

impl Visibility for Revocable {
    fn view(&self, p: &Principal, snap: &dyn IndexSnapshot) -> anyhow::Result<VisibleView> {
        if self.revoked.load(Ordering::SeqCst) {
            self.some.view(p, snap)
        } else {
            self.all.view(p, snap)
        }
    }
}

fn vis() -> Arc<Revocable> {
    let now = ManualClock::fixed().now();
    let all: &[&str] = &["h/acme/*"];
    let some: &[&str] = &["h/acme/api"];
    Arc::new(Revocable {
        revoked: AtomicBool::new(false),
        all: RefSetVisibility::from_rules([("alice", all), ("bob", all)], now).unwrap(),
        some: RefSetVisibility::from_rules([("alice", some), ("bob", all)], now).unwrap(),
    })
}

fn core(arm: Arm, budgets: Budgets, v: Arc<Revocable>, clock: Arc<ManualClock>) -> Core {
    Core::with_config(
        Arc::new(StaticSource::new(fx().snap.clone())),
        v,
        clock,
        CoreConfig {
            toolset: Toolset::new(arm, None).unwrap().with_nav(true).unwrap(),
            budgets,
            ..Default::default()
        },
    )
}

fn default_core(budgets: Budgets) -> Core {
    core(Arm::Default, budgets, vis(), Arc::new(ManualClock::fixed()))
}

fn call_as(core: &Core, who: &str, tool: &str, args: &Value, ui: bool) -> Value {
    match tools::call_as(
        core,
        &Principal::user(who),
        tool,
        args,
        CancelToken::new(),
        ui,
    ) {
        Ok(o) => json!({"ok": o.structured, "text": o.text}),
        Err(e) => json!({"err": e.to_json(), "text": tools::error_text(&e)}),
    }
}

fn call(core: &Core, who: &str, tool: &str, args: &Value) -> Value {
    call_as(core, who, tool, args, false)
}

fn ok(v: &Value) -> &Value {
    assert!(v.get("ok").is_some(), "{v}");
    &v["ok"]
}

fn code(v: &Value) -> &str {
    v["err"]["error"]["code"]
        .as_str()
        .unwrap_or_else(|| panic!("{v}"))
}

fn with(a: &Value, extra: Value) -> Value {
    let mut x = a.clone();
    for (k, v) in extra.as_object().unwrap() {
        x[k] = v.clone();
    }
    x
}

/// The rows of the whole answer (one page, the largest limit).
fn whole(core: &Core, who: &str, tool: &str, a: &Value) -> Value {
    let v = call(core, who, tool, &with(a, json!({"limit": 200})));
    let e = ok(&v);
    assert_eq!(e["complete"], json!(true), "{v}");
    assert!(e["results"].get("cursor").is_none(), "{v}");
    e.clone()
}

/// Follow every cursor from the first page; check each page's envelope
/// and return the concatenated rows and the number of pages.
fn follow(core: &Core, who: &str, tool: &str, a: &Value, all: &Value) -> (Vec<Value>, usize) {
    let mut out: Vec<Value> = Vec::new();
    let mut args = a.clone();
    let mut token: Option<String> = None;
    for pages in 1.. {
        let v = call(core, who, tool, &args);
        let e = ok(&v);
        let r = &e["results"];
        // The whole answer's counts on every page.
        for k in ["rows", "selected", "by_role", "by_tier"] {
            assert_eq!(r["counts"][k], all["results"]["counts"][k], "{k}: {v}");
        }
        assert_eq!(r["coverage"], all["results"]["coverage"], "{v}");
        let before = r["counts"].get("before").and_then(Value::as_u64);
        assert_eq!(
            before,
            (pages > 1).then_some(out.len() as u64),
            "before: {v}"
        );
        let rows = r["results"].as_array().unwrap();
        assert!(
            !rows.is_empty() || all["results"]["counts"]["selected"] == 0,
            "{v}"
        );
        assert_eq!(r["counts"]["returned"], json!(rows.len()));
        out.extend(rows.iter().cloned());
        let tok = e["snapshot"].as_str().unwrap().to_string();
        if let Some(t) = &token {
            assert_eq!(&tok, t, "one lease across the pages");
        }
        token = Some(tok);
        match r.get("cursor").and_then(Value::as_str) {
            Some(cur) => {
                assert!(cur.starts_with("lfc1.") && cur.len() == 27, "{cur}");
                assert_eq!(e["complete"], json!(false), "{v}");
                assert_eq!(e["truncation_reason"]["kind"], "cap", "{v}");
                assert_eq!(e["truncation_reason"]["hint"], MORE_ROWS_CURSOR_HINT);
                assert!(v["text"].as_str().unwrap().contains(cur), "{v}");
                args["cursor"] = json!(cur);
            }
            None => {
                assert_eq!(e["complete"], all["complete"], "{v}");
                return (out, pages);
            }
        }
    }
    unreachable!()
}

#[test]
fn pages_cover_the_answer_exactly_once() {
    let full = default_core(Budgets::default());
    let mut paged = 0;
    for tool in NAV_TOOL_NAMES {
        for a in [
            json!({"symbol": "parseConfig"}),
            json!({"symbol": "parseConfig", "refs": ["refs/heads/*"]}),
            json!({"symbol": "parseConfig", "roles": ["code", "string"], "refs": ["refs/heads/*"]}),
            json!({"symbol": "parseConfig", "repo": "h/acme/api", "ref": "dev"}),
            json!({"symbol": "parseConfig", "path": "src/**", "response_format": "detailed"}),
            json!({"symbol": "zzNoSuch"}),
        ] {
            let all = whole(&full, "alice", tool, &a);
            let want = all["results"]["results"].as_array().unwrap().clone();
            let n = want.len();
            for limit in 1..=n + 1 {
                let x = with(&a, json!({"limit": limit}));
                let (got, pages) = follow(&full, "alice", tool, &x, &all);
                assert_eq!(got, want, "{tool} {x}");
                assert_eq!(pages, n.div_ceil(limit).max(1), "{tool} {x}");
                paged += usize::from(pages > 1);
            }
            // Small response caps cut pages by bytes; the progress rule
            // keeps one row per page even under a cap of 1 byte.
            for response_bytes in [1, 700, 2 << 10] {
                let c = default_core(Budgets {
                    response_bytes,
                    ..Budgets::default()
                });
                let (got, _) = follow(&c, "alice", tool, &with(&a, json!({"limit": 200})), &all);
                assert_eq!(got, want, "{tool} {a} response_bytes={response_bytes}");
            }
        }
    }
    assert!(paged > 50, "{paged}");
}

/// The limit may change between pages; the rows still follow on.
#[test]
fn the_limit_may_change_between_pages() {
    let c = default_core(Budgets::default());
    let a = json!({"symbol": "parseConfig", "refs": ["refs/heads/*"]});
    let all = whole(&c, "alice", "lf_nav_references", &a);
    let want = all["results"]["results"].as_array().unwrap();
    let mut got = Vec::new();
    let mut args = with(&a, json!({"limit": 1}));
    for limit in [2u64, 3, 5, 200] {
        let v = call(&c, "alice", "lf_nav_references", &args);
        got.extend(ok(&v)["results"]["results"].as_array().unwrap().clone());
        match ok(&v)["results"].get("cursor") {
            Some(cur) => {
                args["cursor"] = cur.clone();
                args["limit"] = json!(limit);
            }
            None => break,
        }
    }
    let v = call(&c, "alice", "lf_nav_references", &args);
    got.extend(ok(&v)["results"]["results"].as_array().unwrap().clone());
    assert!(ok(&v)["results"].get("cursor").is_none());
    assert_eq!(&got, want);
}

#[test]
fn cursor_errors_are_uniform() {
    let ck = Arc::new(ManualClock::fixed());
    let c = core(Arm::Default, Budgets::default(), vis(), ck.clone());
    let tool = "lf_nav_definitions";
    let a = json!({"symbol": "parseConfig", "limit": 2});
    let first = call(&c, "bob", tool, &a);
    let cur = ok(&first)["results"]["cursor"]
        .as_str()
        .unwrap()
        .to_string();
    let tok = ok(&first)["snapshot"].as_str().unwrap().to_string();
    let garbage = call(&c, "bob", tool, &with(&a, json!({"cursor": GARBAGE})));
    assert_eq!(code(&garbage), "snapshot_expired");
    for junk in ["", "x", "lfs1.AAAAAAAAAAAAAAAAAAAAAA", tok.as_str()] {
        assert_eq!(
            call(&c, "bob", tool, &with(&a, json!({"cursor": junk}))),
            garbage,
            "{junk:?}"
        );
    }
    // Alice's live cursor is garbage to bob, and stays alice's.
    let alice = call(&c, "alice", tool, &a);
    let acur = ok(&alice)["results"]["cursor"].clone();
    assert_eq!(
        call(&c, "bob", tool, &with(&a, json!({"cursor": acur}))),
        garbage
    );
    ok(&call(&c, "alice", tool, &with(&a, json!({"cursor": acur}))));
    // The outline's cursor table is the same: a nav cursor is not one.
    assert_eq!(
        code(&call(
            &c,
            "bob",
            nav::OUTLINE,
            &json!({"repo": "h/acme/api", "path": "src/many.go", "cursor": GARBAGE})
        )),
        "snapshot_expired"
    );
    // The owner's live cursor with other arguments, the other tool or
    // another lease's snapshot: invalid_argument (only its owner can reach
    // this). Another limit and its own snapshot: fine.
    for (t, x) in [
        (tool, json!({"cursor": cur, "symbol": "parseConfig2"})),
        (tool, json!({"cursor": cur, "roles": ["code"]})),
        (tool, json!({"cursor": cur, "refs": ["refs/heads/*"]})),
        (tool, json!({"cursor": cur, "path": "**"})),
        (tool, json!({"cursor": cur, "repo": "h/acme/api"})),
        (
            tool,
            json!({"cursor": cur, "snapshot": "lfs1.AAAAAAAAAAAAAAAAAAAAAA"}),
        ),
        ("lf_nav_references", json!({"cursor": cur})),
        (
            nav::OUTLINE,
            json!({"cursor": cur, "repo": "h/acme/api", "path": "src/a.go", "symbol": null}),
        ),
    ] {
        let mut args = with(&a, x.clone());
        if t == nav::OUTLINE {
            args = json!({"repo": "h/acme/api", "path": "src/a.go", "cursor": cur});
        }
        assert_eq!(
            code(&call(&c, "bob", t, &args)),
            "invalid_argument",
            "{t} {x}"
        );
    }
    let p2 = call(
        &c,
        "bob",
        tool,
        &with(&a, json!({"cursor": cur, "limit": 3})),
    );
    assert_eq!(ok(&p2)["snapshot"], json!(tok));
    assert_eq!(ok(&p2)["results"]["counts"]["before"], json!(2));
    ok(&call(
        &c,
        "bob",
        tool,
        &with(&a, json!({"cursor": cur, "snapshot": tok})),
    ));
    // Replaying a cursor gives the same page (with a fresh next cursor).
    let p3 = call(
        &c,
        "bob",
        tool,
        &with(&a, json!({"cursor": cur, "limit": 3})),
    );
    assert_eq!(ok(&p3)["results"]["results"], ok(&p2)["results"]["results"]);
    // Argument errors come before any lease: a garbage cursor with a bad
    // symbol is the symbol's error.
    let bad = call(
        &c,
        "bob",
        tool,
        &json!({"symbol": "a b", "cursor": GARBAGE}),
    );
    assert_eq!(code(&bad), "invalid_argument");
    // Expired with its lease: the same as garbage.
    ck.advance(Duration::from_secs(31 * 60));
    assert_eq!(
        call(&c, "bob", tool, &with(&a, json!({"cursor": cur}))),
        garbage
    );
}

#[test]
fn a_revocation_applies_between_pages() {
    let v = vis();
    let c = core(
        Arm::Default,
        Budgets::default(),
        v.clone(),
        Arc::new(ManualClock::fixed()),
    );
    let tool = "lf_nav_references";
    let a = json!({"symbol": "parseConfig", "limit": 2});
    let first = call(&c, "alice", tool, &a);
    let rows = ok(&first)["results"]["results"].as_array().unwrap();
    assert!(rows.iter().all(|r| r["repo"] == "h/acme/api"), "{first}");
    let cur = ok(&first)["results"]["cursor"].clone();
    // Lib's rows are still to come; then alice loses lib.
    v.revoked.store(true, Ordering::SeqCst);
    let mut args = with(&a, json!({"cursor": cur, "limit": 200}));
    let mut seen = Vec::new();
    loop {
        let p = call(&c, "alice", tool, &args);
        let e = ok(&p);
        for r in e["results"]["results"].as_array().unwrap() {
            assert_eq!(r["repo"], "h/acme/api", "a revoked row: {p}");
            seen.push(r.clone());
        }
        assert!(!p.to_string().contains("h/acme/lib"), "{p}");
        match e["results"].get("cursor") {
            Some(c) => args["cursor"] = c.clone(),
            None => break,
        }
    }
    // The rest is exactly what a fresh call now lists after page one.
    let fresh = whole(&c, "alice", tool, &json!({"symbol": "parseConfig"}));
    let want: Vec<Value> = fresh["results"]["results"].as_array().unwrap()[rows.len()..].to_vec();
    assert_eq!(seen, want);
}

#[test]
fn evaluation_arms_neither_offer_nor_accept_a_cursor() {
    let search = core(
        Arm::Search,
        Budgets::default(),
        vis(),
        Arc::new(ManualClock::fixed()),
    );
    for d in search.toolset().definitions() {
        if d["name"].as_str().unwrap().starts_with("lf_nav_") {
            assert!(
                d["inputSchema"]["properties"].get("cursor").is_none(),
                "{d}"
            );
        }
    }
    assert!(!search.toolset().contains(nav::OUTLINE));
    let def = default_core(Budgets::default());
    for tool in NAV_TOOL_NAMES {
        let a = json!({"symbol": "parseConfig", "limit": 1});
        // The answer has no cursor and says what it said before D47.
        let v = call(&search, "alice", tool, &a);
        let e = ok(&v);
        assert!(e["results"].get("cursor").is_none(), "{v}");
        assert!(e["results"]["counts"].get("before").is_none(), "{v}");
        assert_eq!(
            e["truncation_reason"]["hint"],
            "more rows: raise limit (at most 200), filter roles, or narrow path, repos or refs"
        );
        let text = v["text"].as_str().unwrap();
        assert!(!text.contains("cursor"), "{text}");
        assert!(text.contains("more rows (raise limit, filter roles, or narrow the scope)"));
        // The same rows as the default arm's first page.
        let d = call(&def, "alice", tool, &a);
        assert_eq!(e["results"]["results"], ok(&d)["results"]["results"]);
        // A cursor argument is refused before any lease, whatever it is.
        for cur in [GARBAGE, "x"] {
            let r = call(&search, "alice", tool, &with(&a, json!({"cursor": cur})));
            assert_eq!(code(&r), "invalid_argument", "{r}");
            assert_eq!(r["err"]["error"]["detail"], NO_CURSOR);
        }
        // The web UI's own calls page on every arm.
        let ui = call_as(&search, "alice", tool, &a, true);
        let cur = ok(&ui)["results"]["cursor"].clone();
        assert!(cur.is_string(), "{ui}");
        let p2 = call_as(
            &search,
            "alice",
            tool,
            &with(&a, json!({"cursor": cur})),
            true,
        );
        assert_eq!(ok(&p2)["results"]["counts"]["before"], json!(1));
    }
}

#[test]
fn outline_pages_cover_the_file_exactly_once() {
    let a = json!({"repo": "h/acme/api", "path": "src/many.go"});
    let full = default_core(Budgets::default());
    let all = call(&full, "alice", nav::OUTLINE, &a);
    let want = ok(&all)["results"]["symbols"].as_array().unwrap().clone();
    assert_eq!(want.len(), 40);
    assert_eq!(ok(&all)["complete"], json!(true));
    for response_bytes in [1, 300, 1 << 10] {
        let c = default_core(Budgets {
            response_bytes,
            ..Budgets::default()
        });
        let mut args = a.clone();
        let mut got: Vec<Value> = Vec::new();
        let mut pages = 0;
        loop {
            pages += 1;
            let v = call(&c, "alice", nav::OUTLINE, &args);
            let r = &ok(&v)["results"];
            assert_eq!(r["total"], json!(40));
            assert_eq!(
                r.get("before").and_then(Value::as_u64),
                (pages > 1).then_some(got.len() as u64)
            );
            let s = r["symbols"].as_array().unwrap();
            assert!(!s.is_empty(), "progress: {v}");
            got.extend(s.iter().cloned());
            match r.get("cursor") {
                Some(cur) => {
                    assert_eq!(ok(&v)["complete"], json!(false));
                    assert_eq!(ok(&v)["truncation_reason"]["kind"], "cap");
                    args["cursor"] = cur.clone();
                }
                None => {
                    assert_eq!(ok(&v)["complete"], json!(true), "{v}");
                    break;
                }
            }
        }
        assert_eq!(got, want, "response_bytes={response_bytes}");
        assert!(pages > 1, "response_bytes={response_bytes}");
    }
}

/// R92 (review MEDIUM 1): under `on_incomplete: "error"`, an outline page
/// cut by the response cap carries its cursor, so it is a page and
/// passes; every page is the disclose page, and the pages still cover the
/// file.
#[test]
fn outline_pages_pass_error_mode() {
    let a = json!({"repo": "h/acme/api", "path": "src/many.go"});
    let c = default_core(Budgets {
        response_bytes: 300,
        ..Budgets::default()
    });
    let mut args = a.clone();
    let mut got = 0;
    let mut pages = 0;
    loop {
        pages += 1;
        let d = call(&c, "alice", nav::OUTLINE, &args);
        let mut strict = args.clone();
        strict["on_incomplete"] = json!("error");
        let v = call(&c, "alice", nav::OUTLINE, &strict);
        let (o, dd) = (ok(&v), ok(&d));
        assert_eq!(o["results"]["symbols"], dd["results"]["symbols"], "{v}");
        assert_eq!(o["complete"], dd["complete"], "{v}");
        got += o["results"]["symbols"].as_array().unwrap().len();
        match o["results"].get("cursor") {
            Some(cur) => {
                assert_eq!(o["truncation_reason"]["kind"], "cap", "{v}");
                args["cursor"] = cur.clone();
            }
            None => break,
        }
    }
    assert_eq!(got, 40);
    assert!(pages > 1);
}

/// Paths of control characters, six bytes each as shown: every page's text
/// is within its cap, uncut, and the pages hold every row once.
#[test]
fn pages_are_cut_by_the_text_as_shown() {
    let dir = tempfile::tempdir().unwrap();
    let odd = "\u{7f}".repeat(120);
    let files = (0..60)
        .map(|i| -> (&'static str, String) {
            let p = format!("{odd}{i:02}.go").into_boxed_str();
            (Box::leak(p), "package p\n\nfunc oddName() {}\n".into())
        })
        .collect();
    let specs = vec![("h/acme/odd", "main", vec![("main", files)])];
    let m = make_corpus(&dir.path().join("mirrors"), "navodd", specs);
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
    let c = Core::with_config(
        Arc::new(StaticSource::new(Arc::new(snap))),
        vis(),
        Arc::new(ManualClock::fixed()),
        CoreConfig {
            toolset: Toolset::new(Arm::Default, None)
                .unwrap()
                .with_nav(true)
                .unwrap(),
            ..Default::default()
        },
    );
    let mut args = json!({"symbol": "oddName", "limit": 200});
    let mut paths = Vec::new();
    for page in 1.. {
        let v = call(&c, "alice", "lf_nav_references", &args);
        let (r, text) = (&ok(&v)["results"], v["text"].as_str().unwrap());
        assert!(!text.contains("text truncated"), "page {page}");
        let body = text.split("\ncursor: ").next().unwrap();
        assert!(
            body.len() <= lanternfish_server::nav_text::MAX_CONCISE_BYTES,
            "{}",
            body.len()
        );
        for row in r["results"].as_array().unwrap() {
            paths.push(row["path"].as_str().unwrap().to_string());
        }
        let Some(cursor) = r.get("cursor").and_then(Value::as_str) else {
            assert!(page > 1, "one page: the case is gone");
            break;
        };
        args["cursor"] = json!(cursor);
    }
    assert_eq!(paths.len(), 60);
    paths.sort();
    paths.dedup();
    assert_eq!(paths.len(), 60);
}
