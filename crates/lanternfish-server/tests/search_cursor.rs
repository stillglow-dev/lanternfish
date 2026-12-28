//! `search_code`'s cursor (lane `search-cursor`; the pattern of the
//! navigation cursors, D47 item 3, and of `compare_revisions`).
//!
//! - **Coverage.** Following the envelope's `cursor` from the first page
//!   gives, concatenated, exactly the rows of the one large-`k` answer on
//!   the same snapshot, each once and in order: in canonical and ranked
//!   order, with `per_repo_limit`, with score ties, at every `k` from 1 to
//!   n + 1, under response caps down to one row, and under the text cap
//!   of an agent transport. Every page carries one snapshot token,
//!   `before` (rows of the earlier pages) on every later page, and
//!   `complete: false` with a cursor hint until the last, which carries
//!   the one-page answer's completeness fields.
//! - **Errors.** Garbage, foreign, expired and snapshot-token cursors are
//!   one `snapshot_expired`; the owner's live cursor with other arguments
//!   or another lease's snapshot is `invalid_argument`; argument errors
//!   come first; a ranked cursor is refused when the rank profile changed.
//! - **Revocation** between pages applies to the next page; after a
//!   **grant** the next pages are never short or empty while rows remain.
//! - **Evaluation arms** neither list nor accept `cursor`, and answer
//!   without one; the web UI's calls page on every arm.

#[path = "support/fixture_dir.rs"]
mod fixture_dirs;

#[path = "support/corpus.rs"]
mod corpus;

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use corpus::{RepoSpec, build_index, make_corpus};
use lanternfish_server::admission::{BudgetProfile, Budgets, CancelToken};
use lanternfish_server::clock::{Clock, ManualClock};
use lanternfish_server::core::{Core, CoreConfig};
use lanternfish_server::page::PAGE_BYTES;
use lanternfish_server::principal::Principal;
use lanternfish_server::rank::{ProfileSetting, RankConfig};
use lanternfish_server::search_code::{CAP_CURSOR_HINT, MORE_FILES_CURSOR_HINT, PAGE_HINT};
use lanternfish_server::snapshot::{IndexSnapshot, StaticSource};
use lanternfish_server::tools;
use lanternfish_server::toolset::{Arm, Toolset};
use lanternfish_server::visibility::{RefSetVisibility, Visibility, VisibleView};
use serde_json::{Value, json};

const GARBAGE: &str = "lfc1.AAAAAAAAAAAAAAAAAAAAAA";

fn leak(s: String) -> &'static str {
    Box::leak(s.into_boxed_str())
}

/// `n` lines naming the needle, then a filler line.
fn needles(n: usize, tag: &str) -> String {
    let mut s = format!("// {tag}\n");
    for i in 0..n {
        s.push_str(&format!("let x{i} = needle({i});\n"));
    }
    s.push_str("fn other() {}\n");
    s
}

/// A text file whose concise rendering is large: `n` long matching lines.
fn big(n: usize, tag: &str) -> String {
    let mut s = String::new();
    for i in 0..n {
        s.push_str(&format!(
            "bulkterm {tag} line {i:04} {}\n",
            "padding ".repeat(6)
        ));
    }
    s
}

fn specs() -> Vec<RepoSpec> {
    let mut api: Vec<(&'static str, String)> = Vec::new();
    for i in 0..6 {
        api.push((leak(format!("src/a{i}.go")), needles(i % 3 + 1, "api")));
    }
    // Byte-identical files at sibling paths: equal ranked scores, broken
    // by the canonical key.
    for i in 0..4 {
        api.push((leak(format!("src/same{i}.go")), needles(2, "same")));
    }
    api.push(("docs/needle.md", "The needle, documented.\n".into()));
    api.push(("vendor/x/needle.go", needles(3, "vendored")));
    api.push(("src/needle_test.go", needles(1, "test")));
    let mut bigs: Vec<(&'static str, String)> = Vec::new();
    for i in 0..10 {
        bigs.push((leak(format!("b/big{i}.txt")), big(150, &format!("f{i}"))));
    }
    vec![
        (
            "h/acme/api",
            "main",
            vec![
                ("main", api),
                (
                    "dev",
                    vec![
                        ("src/a0.go", needles(4, "dev")),
                        ("src/same0.go", needles(2, "same")),
                    ],
                ),
            ],
        ),
        (
            "h/acme/lib",
            "main",
            vec![(
                "main",
                vec![
                    ("lib/n0.go", needles(5, "lib")),
                    ("lib/n1.go", needles(1, "lib")),
                    ("lib/n2.go", needles(2, "lib")),
                    ("lib/same.go", needles(2, "same")),
                ],
            )],
        ),
        ("h/acme/big", "main", vec![("main", bigs)]),
    ]
}

struct Fx {
    _dir: tempfile::TempDir,
    snap: Arc<dyn IndexSnapshot>,
}

fn fx() -> &'static Fx {
    static F: OnceLock<Fx> = OnceLock::new();
    F.get_or_init(|| {
        let dir = fixture_dirs::static_tempdir();
        let m = make_corpus(&dir.path().join("mirrors"), "searchcur", specs());
        let snap = build_index(&m, &dir.path().join("idx"));
        Fx { _dir: dir, snap }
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

    // The rank profile under `auto` follows the view (ranking §5.1).
    fn full_view(&self, view: &VisibleView, snap: &dyn IndexSnapshot) -> Option<bool> {
        self.all.full_view(view, snap)
    }
}

fn vis() -> Arc<Revocable> {
    let now = ManualClock::fixed().now();
    let all: &[&str] = &["h/acme/*"];
    let some: &[&str] = &["h/acme/api", "h/acme/big"];
    Arc::new(Revocable {
        revoked: AtomicBool::new(false),
        all: RefSetVisibility::from_rules([("alice", all), ("bob", all)], now).unwrap(),
        some: RefSetVisibility::from_rules([("alice", some), ("bob", all)], now).unwrap(),
    })
}

fn core_with(
    arm: Arm,
    budgets: Budgets,
    v: Arc<Revocable>,
    clock: Arc<ManualClock>,
    profile: ProfileSetting,
) -> Core {
    Core::with_config(
        Arc::new(StaticSource::new(fx().snap.clone())),
        v,
        clock,
        CoreConfig {
            toolset: Toolset::new(arm, None).unwrap(),
            budgets: budgets.without_wall_time(),
            rank: RankConfig {
                profile,
                ..RankConfig::default()
            },
            ..Default::default()
        },
    )
}

fn default_core(budgets: Budgets) -> Core {
    core_with(
        Arm::Default,
        budgets,
        vis(),
        Arc::new(ManualClock::fixed()),
        ProfileSetting::Strict,
    )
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

fn call(core: &Core, who: &str, args: &Value) -> Value {
    call_as(core, who, "search_code", args, false)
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

fn rows(e: &Value) -> Vec<Value> {
    e["results"].as_array().unwrap().clone()
}

/// The one large-`k` answer (no cursor: nothing was cut).
fn whole(core: &Core, who: &str, a: &Value) -> Value {
    let v = call(core, who, &with(a, json!({"k": 10_000})));
    let e = ok(&v);
    assert!(e.get("cursor").is_none(), "{v}");
    e.clone()
}

/// Follow every cursor from the first page through `transport`; check each
/// page's envelope and return the concatenated rows and the page count.
fn follow_on(core: &Core, who: &str, a: &Value, all: &Value, ui: bool) -> (Vec<Value>, usize) {
    let mut out: Vec<Value> = Vec::new();
    let mut args = a.clone();
    let mut token: Option<String> = None;
    for pages in 1.. {
        let v = call_as(core, who, "search_code", &args, ui);
        let e = ok(&v);
        assert_eq!(e["order"], all["order"], "{v}");
        assert_eq!(e["rank"], all["rank"], "{v}");
        let before = e.get("before").and_then(Value::as_u64);
        assert_eq!(
            before,
            (pages > 1).then_some(out.len() as u64),
            "before: {v}"
        );
        let page = rows(e);
        assert!(!page.is_empty() || rows(all).is_empty(), "progress: {v}");
        out.extend(page.iter().cloned());
        let tok = e["snapshot"].as_str().unwrap().to_string();
        if let Some(t) = &token {
            assert_eq!(&tok, t, "one lease across the pages");
        }
        token = Some(tok);
        match e.get("cursor").and_then(Value::as_str) {
            Some(cur) => {
                assert!(cur.starts_with("lfc1.") && cur.len() == 27, "{cur}");
                assert_eq!(e["complete"], json!(false), "{v}");
                let t = &e["truncation_reason"];
                match t["kind"].as_str() {
                    Some("k_limit") => assert_eq!(t["hint"], MORE_FILES_CURSOR_HINT),
                    Some("cap") => assert_eq!(t["hint"], CAP_CURSOR_HINT),
                    k => panic!("a page with a cursor cut by {k:?}: {v}"),
                }
                if !ui {
                    let text = v["text"].as_str().unwrap();
                    assert!(text.contains(cur), "{v}");
                    // The text shows the whole page: the next page starts
                    // after the last row an agent read.
                    assert!(!text.contains("text truncated"), "{text}");
                }
                args["cursor"] = json!(cur);
            }
            None => {
                // The last page: the one-page answer's completeness.
                assert_eq!(e["complete"], all["complete"], "{v}");
                assert_eq!(e["truncation_reason"], all["truncation_reason"], "{v}");
                assert_eq!(e["skipped"], all["skipped"], "{v}");
                return (out, pages);
            }
        }
    }
    unreachable!()
}

fn follow(core: &Core, who: &str, a: &Value, all: &Value) -> (Vec<Value>, usize) {
    follow_on(core, who, a, all, false)
}

fn battery() -> Vec<Value> {
    let mut out = Vec::new();
    for q in [
        json!({"query": "needle"}),
        json!({"query": "needle", "refs": ["refs/heads/*"]}),
        json!({"query": "needle", "refs": ["refs/heads/*"], "per_repo_limit": 3}),
        json!({"query": "needle", "refs": ["refs/heads/*"], "per_repo_limit": 1}),
        json!({"query": "needle", "mode": "files", "refs": ["refs/heads/*"]}),
        json!({"query": "needle", "lines_per_file": 1, "context": 1}),
        json!({"query": "needle", "scope": {"path": "src/**"}, "response_format": "detailed"}),
        json!({"query": "needle lang:go", "syntax": "zoekt"}),
    ] {
        for order in ["canonical", "rank"] {
            out.push(with(&q, json!({"order": order})));
        }
    }
    out
}

/// Rows without their context lines and context flags.
fn without_context(rows: &[Value]) -> Vec<Value> {
    rows.iter()
        .map(|r| {
            let mut r = r.clone();
            if let Some(o) = r.as_object_mut() {
                o.remove("context");
                o.remove("context_cut_lines");
                o.remove("context_cut");
            }
            r
        })
        .collect()
}

#[test]
fn pages_concatenate_to_the_one_page_answer() {
    let full = default_core(Budgets::default());
    let mut paged = 0;
    let mut ties = 0;
    for a in battery() {
        let all = whole(&full, "alice", &a);
        let want = rows(&all);
        let n = want.len();
        assert!(n >= 2, "{a}: {n}");
        // Byte-identical sibling files tie under ranked order.
        if a["order"] == "rank" {
            let same: Vec<&Value> = want
                .iter()
                .filter(|r| r["path"].as_str().unwrap().contains("same"))
                .collect();
            ties += same.len();
        }
        for k in 1..=n + 1 {
            let x = with(&a, json!({"k": k}));
            let (got, pages) = follow(&full, "alice", &x, &all);
            assert_eq!(got, want, "{x}");
            assert_eq!(pages, n.div_ceil(k).max(1), "{x}");
            paged += usize::from(pages > 1);
        }
        // Response caps cut pages by bytes; the progress rule keeps one
        // row per page even under a cap of one byte.
        for response_bytes in [1, 400, 900, 2 << 10] {
            let c = default_core(Budgets {
                response_bytes,
                ..Budgets::default()
            });
            for k in [3, 10_000] {
                let (got, pages) = follow(&c, "alice", &with(&a, json!({"k": k})), &all);
                // Context is cut before any match under the cap, and says
                // so (`context_cut`, web-ui.md §16.2): rows compare
                // without it.
                assert_eq!(
                    without_context(&got),
                    without_context(&want),
                    "{a} k={k} response_bytes={response_bytes}"
                );
                if response_bytes == 1 {
                    assert_eq!(pages, n, "one row a page: {a}");
                }
            }
        }
    }
    assert!(paged > 100, "{paged}");
    assert!(ties > 0);
}

/// Page n is the single call with `k` = the rows so far: its rows are that
/// call's last rows, with its envelope.
#[test]
fn a_page_is_the_tail_of_the_larger_call() {
    let c = default_core(Budgets::default());
    for a in battery() {
        let mut args = with(&a, json!({"k": 2}));
        let mut so_far = 0usize;
        loop {
            let v = call(&c, "alice", &args);
            let e = ok(&v);
            let page = rows(e);
            so_far += page.len();
            let single = call(&c, "alice", &with(&a, json!({"k": so_far})));
            let s = ok(&single);
            assert_eq!(rows(s)[so_far - page.len()..], page[..], "{args}");
            for k in ["complete", "exact_topk", "skipped", "order", "rank"] {
                assert_eq!(e[k], s[k], "{k}: {args}");
            }
            match e.get("cursor") {
                Some(cur) => args["cursor"] = cur.clone(),
                None => break,
            }
        }
    }
}

/// The text cap of an agent transport pages too: a page whose rows would
/// not fit the text whole ends earlier, with the cursor after the last
/// row the text shows. The web UI renders the structured answer and is
/// not cut by the text.
#[test]
fn the_text_cap_pages_on_the_agent_transport() {
    let c = default_core(Budgets::default());
    for order in ["canonical", "rank"] {
        for fmt in ["concise", "detailed"] {
            let a = json!({"query": "bulkterm", "order": order, "response_format": fmt});
            // The one page the UI gets (it is not cut by the text).
            let v = call_as(
                &c,
                "alice",
                "search_code",
                &with(&a, json!({"k": 10_000})),
                true,
            );
            let all = ok(&v).clone();
            assert!(all.get("cursor").is_none(), "{v}");
            assert_eq!(all["complete"], json!(true));
            let want = rows(&all);
            assert_eq!(want.len(), 10);
            let (got, pages) = follow(&c, "alice", &a, &all);
            assert_eq!(got, want, "{a}");
            assert!(pages > 2, "{a}: {pages}");
            // The UI's call is one page, as before.
            let ui = call_as(&c, "alice", "search_code", &a, true);
            assert!(ok(&ui).get("cursor").is_none(), "{ui}");
            assert_eq!(rows(ok(&ui)), want);
        }
    }
}

#[test]
fn the_k_may_change_between_pages() {
    let c = default_core(Budgets::default());
    for order in ["canonical", "rank"] {
        let a = json!({"query": "needle", "refs": ["refs/heads/*"], "order": order});
        let want = rows(&whole(&c, "alice", &a));
        let mut got = Vec::new();
        let mut args = with(&a, json!({"k": 1}));
        for k in [2u64, 3, 1, 10_000] {
            let v = call(&c, "alice", &args);
            got.extend(rows(ok(&v)));
            match ok(&v).get("cursor") {
                Some(cur) => {
                    args["cursor"] = cur.clone();
                    args["k"] = json!(k);
                }
                None => break,
            }
        }
        let v = call(&c, "alice", &args);
        got.extend(rows(ok(&v)));
        assert!(ok(&v).get("cursor").is_none());
        assert_eq!(got, want, "{order}");
    }
}

#[test]
fn cursor_errors_are_uniform() {
    let ck = Arc::new(ManualClock::fixed());
    let c = core_with(
        Arm::Default,
        Budgets::default(),
        vis(),
        ck.clone(),
        ProfileSetting::Strict,
    );
    let a = json!({"query": "needle", "k": 2});
    let first = call(&c, "bob", &a);
    let cur = ok(&first)["cursor"].as_str().unwrap().to_string();
    let tok = ok(&first)["snapshot"].as_str().unwrap().to_string();
    let garbage = call(&c, "bob", &with(&a, json!({"cursor": GARBAGE})));
    assert_eq!(code(&garbage), "snapshot_expired");
    for junk in ["", "x", "lfs1.AAAAAAAAAAAAAAAAAAAAAA", tok.as_str()] {
        assert_eq!(
            call(&c, "bob", &with(&a, json!({"cursor": junk}))),
            garbage,
            "{junk:?}"
        );
    }
    // Alice's live cursor is garbage to bob, and stays alice's.
    let alice = call(&c, "alice", &a);
    let acur = ok(&alice)["cursor"].clone();
    assert_eq!(call(&c, "bob", &with(&a, json!({"cursor": acur}))), garbage);
    ok(&call(&c, "alice", &with(&a, json!({"cursor": acur}))));
    // The owner's live cursor with other arguments, or another lease's
    // snapshot: invalid_argument (only its owner reaches this). Another
    // k, a response format and its own snapshot: fine.
    for x in [
        json!({"query": "needle2"}),
        json!({"refs": ["refs/heads/*"]}),
        json!({"per_repo_limit": 1}),
        json!({"order": "rank"}),
        json!({"mode": "files"}),
        json!({"lines_per_file": 1}),
        json!({"context": 1}),
        json!({"case_sensitive": false}),
        json!({"scope": {"path": "src/**"}}),
        json!({"scope": {"repos": ["h/acme/api"]}}),
        json!({"syntax": "zoekt"}),
        json!({"snapshot": "lfs1.AAAAAAAAAAAAAAAAAAAAAA"}),
    ] {
        let args = with(&with(&a, json!({"cursor": cur})), x.clone());
        assert_eq!(code(&call(&c, "bob", &args)), "invalid_argument", "{x}");
    }
    for x in [
        json!({"k": 5}),
        json!({"k": null}),
        json!({"response_format": "detailed"}),
        json!({"snapshot": tok}),
    ] {
        let args = with(&with(&a, json!({"cursor": cur})), x.clone());
        let v = call(&c, "bob", &args);
        assert_eq!(ok(&v)["snapshot"], json!(tok), "{x}");
        assert_eq!(ok(&v)["before"], json!(2), "{x}");
    }
    // Replaying a cursor gives the same page (with a fresh next cursor).
    let p2 = call(&c, "bob", &with(&a, json!({"cursor": cur})));
    let p3 = call(&c, "bob", &with(&a, json!({"cursor": cur})));
    assert_eq!(ok(&p2)["results"], ok(&p3)["results"]);
    // A nav-shaped or another tool's use of the cursor: the cursor table
    // binds the tool, so it is the owner's invalid_argument there.
    let nav_like = call_as(
        &c,
        "bob",
        "compare_revisions",
        &json!({"repo": "h/acme/api", "base": "dev", "head": "main", "cursor": cur}),
        false,
    );
    assert_eq!(code(&nav_like), "invalid_argument", "{nav_like}");
    // Argument errors come before any lease: a garbage cursor with a bad
    // argument is the argument's error.
    let bad = call(
        &c,
        "bob",
        &json!({"query": "needle", "k": 0, "cursor": GARBAGE}),
    );
    assert_eq!(code(&bad), "invalid_query", "{bad}");
    let bad = call(&c, "bob", &json!({"query": "needle", "cursor": 7}));
    assert_eq!(code(&bad), "invalid_argument", "{bad}");
    // repo_counts is never paged: a cursor there is refused before any
    // lease, like `order`.
    let rc = call(
        &c,
        "bob",
        &json!({"query": "needle", "mode": "repo_counts", "cursor": GARBAGE}),
    );
    assert_eq!(code(&rc), "invalid_query", "{rc}");
    // explain_query takes no cursor: the unknown field it always was.
    let ex = call_as(
        &c,
        "bob",
        "explain_query",
        &json!({"query": "needle", "cursor": cur}),
        false,
    );
    assert_eq!(code(&ex), "invalid_argument", "{ex}");
    assert!(
        ex["err"]["error"]["detail"]
            .as_str()
            .unwrap()
            .contains("unknown field `cursor`"),
        "{ex}"
    );
    // Expired with its lease: the same as garbage.
    ck.advance(Duration::from_secs(31 * 60));
    assert_eq!(call(&c, "bob", &with(&a, json!({"cursor": cur}))), garbage);
}

/// D63 item 8: the cursor digest covers `rev:` through the query text, and
/// the both-set refusal comes before the cursor is looked at.
#[test]
fn a_cursor_is_bound_to_the_rev_terms() {
    let c = default_core(Budgets::default());
    let scope = json!({"repos": ["h/acme/api"]});
    let z = |q: &str| json!({"query": q, "syntax": "zoekt", "k": 2, "scope": scope});
    let a = z("rev:main needle");
    let first = call(&c, "bob", &a);
    let cur = ok(&first)["cursor"].as_str().unwrap().to_string();
    // The pages under rev: are the pages under refs.
    let by_refs = with(&z("needle"), json!({"refs": ["main"]}));
    let (pages, _) = follow(&c, "bob", &a, &whole(&c, "bob", &a));
    let (want, _) = follow(&c, "bob", &by_refs, &whole(&c, "bob", &by_refs));
    assert_eq!(pages, want);
    assert!(pages.len() > 2, "{}", pages.len());
    // Page 2 with another rev: value answers as any changed query does.
    let changed_query = call(
        &c,
        "bob",
        &with(&z("rev:main needle2"), json!({"cursor": cur})),
    );
    assert_eq!(code(&changed_query), "invalid_argument");
    for q in [
        "rev:dev needle",
        "(rev:main or rev:dev) needle",
        "rev:main rev:!heads/dev needle",
        "rev:refs/heads/main needle",
        "needle",
    ] {
        let v = call(&c, "bob", &with(&z(q), json!({"cursor": cur})));
        assert_eq!(v, changed_query, "{q}");
    }
    // The same list moved to `refs` is another request too.
    let v = call(&c, "bob", &with(&by_refs, json!({"cursor": cur})));
    assert_eq!(v, changed_query);
    // Page 2 with `refs` added: the both-set refusal, as on a first call
    // and as with a garbage cursor (it reads the request alone).
    let both = with(&a, json!({"refs": ["main"]}));
    let fresh = call(&c, "bob", &both);
    assert_eq!(code(&fresh), "invalid_argument");
    assert_eq!(
        fresh["err"]["error"]["detail"],
        "rev: in the query and the refs parameter are both set"
    );
    assert_eq!(call(&c, "bob", &with(&both, json!({"cursor": cur}))), fresh);
    assert_eq!(
        call(&c, "bob", &with(&both, json!({"cursor": GARBAGE}))),
        fresh
    );
    // The cursor is still good for its own request.
    let p2 = call(&c, "bob", &with(&a, json!({"cursor": cur})));
    assert_eq!(ok(&p2)["before"], json!(2), "{p2}");
}

#[test]
fn a_revocation_applies_between_pages() {
    for order in ["canonical", "rank"] {
        let v = vis();
        let c = core_with(
            Arm::Default,
            Budgets::default(),
            v.clone(),
            Arc::new(ManualClock::fixed()),
            ProfileSetting::Strict,
        );
        let a = json!({"query": "needle", "k": 3, "order": order});
        let first = call(&c, "alice", &a);
        let page1 = rows(ok(&first));
        let all = whole(&c, "alice", &a);
        assert_eq!(rows(&all)[..page1.len()], page1[..]);
        assert!(
            rows(&all)[page1.len()..]
                .iter()
                .any(|r| r["repo"] == "h/acme/lib"),
            "lib's rows are still to come: {all}"
        );
        let cur = ok(&first)["cursor"].clone();
        v.revoked.store(true, Ordering::SeqCst);
        let mut args = with(&a, json!({"cursor": cur}));
        let mut seen = Vec::new();
        loop {
            let p = call(&c, "alice", &args);
            let e = ok(&p);
            assert!(!p.to_string().contains("h/acme/lib"), "a revoked row: {p}");
            seen.extend(rows(e));
            match e.get("cursor") {
                Some(c) => args["cursor"] = c.clone(),
                None => break,
            }
        }
        // The rest is the rows after page one in the same order, less the
        // revoked ones (strict scores do not depend on the view), and
        // exactly the fresh answer's rows that were not on page one.
        let want: Vec<Value> = rows(&all)[page1.len()..]
            .iter()
            .filter(|r| r["repo"] != "h/acme/lib")
            .cloned()
            .collect();
        assert_eq!(seen, want, "{order}");
        let fresh: Vec<Value> = rows(&whole(&c, "alice", &a))
            .into_iter()
            .filter(|r| !page1.contains(r))
            .collect();
        assert_eq!(seen, fresh, "{order}");
    }
}

/// A grant between pages puts more rows before the cursor than the
/// earlier pages returned (alice first sees `h/acme/lib` only, then
/// `h/acme/api` too, whose rows sort before lib's in canonical order and
/// partly score above them). The next pages are never empty or short
/// while more rows exist, and they are exactly the fresh answer's rows
/// after page one's last row.
#[test]
fn a_grant_between_pages_never_leaves_a_page_short() {
    for order in ["canonical", "rank"] {
        let mut deep = false;
        for k in [1u64, 2, 3] {
            let now = ManualClock::fixed().now();
            let all: &[&str] = &["h/acme/*"];
            let some: &[&str] = &["h/acme/big", "h/acme/lib"];
            let v = Arc::new(Revocable {
                revoked: AtomicBool::new(true),
                all: RefSetVisibility::from_rules([("alice", all)], now).unwrap(),
                some: RefSetVisibility::from_rules([("alice", some)], now).unwrap(),
            });
            let c = core_with(
                Arm::Default,
                Budgets::default(),
                v.clone(),
                Arc::new(ManualClock::fixed()),
                ProfileSetting::Strict,
            );
            let a = json!({"query": "needle", "k": k, "order": order});
            let first = call(&c, "alice", &a);
            let page1 = rows(ok(&first));
            assert_eq!(page1.len() as u64, k, "{first}");
            assert!(page1.iter().all(|r| r["repo"] == "h/acme/lib"), "{first}");
            let cur = ok(&first)["cursor"].clone();
            v.revoked.store(false, Ordering::SeqCst);
            let fresh = rows(&whole(&c, "alice", &a));
            let last = page1.last().unwrap();
            let at = fresh.iter().position(|r| r == last).unwrap();
            let want = fresh[at + 1..].to_vec();
            // Granted rows before the cursor: more than a page of them is
            // the dead end the re-run fixes (always in canonical order).
            let granted = fresh[..at]
                .iter()
                .filter(|r| r["repo"] == "h/acme/api")
                .count() as u64;
            if order == "canonical" {
                assert!(granted > 2 * k, "{fresh:?}");
            }
            deep |= granted > k;
            let mut args = with(&a, json!({"cursor": cur}));
            let mut seen = Vec::new();
            loop {
                let p = call(&c, "alice", &args);
                let e = ok(&p);
                let page = rows(e);
                assert!(!page.is_empty(), "progress ({order}, k={k}): {p}");
                let left = want.len() - seen.len();
                assert_eq!(page.len(), left.min(k as usize), "a short page: {p}");
                seen.extend(page);
                match e.get("cursor") {
                    Some(c) => args["cursor"] = c.clone(),
                    None => {
                        assert_eq!(e["complete"], true, "{p}");
                        break;
                    }
                }
            }
            assert_eq!(seen, want, "{order}, k={k}");
        }
        assert!(
            deep,
            "{order}: no k put more than a page of rows before the cursor"
        );
    }
}

/// Under `profile = "auto"` a revocation can move the caller from `open`
/// to `strict` inside one lease; a ranked cursor made under `open` is
/// then refused with a retryable error naming the restart (ranking
/// design §5.4). A canonical cursor carries on.
#[test]
fn a_ranked_cursor_is_refused_when_the_profile_changes() {
    let v = vis();
    let c = core_with(
        Arm::Default,
        Budgets::default(),
        v.clone(),
        Arc::new(ManualClock::fixed()),
        ProfileSetting::Auto,
    );
    let ranked = json!({"query": "needle", "k": 2, "order": "rank"});
    let canonical = json!({"query": "needle", "k": 2, "order": "canonical"});
    let r1 = call(&c, "alice", &ranked);
    assert_eq!(ok(&r1)["rank"]["profile"], "open", "{r1}");
    let c1 = call(&c, "alice", &canonical);
    let (rc, cc) = (ok(&r1)["cursor"].clone(), ok(&c1)["cursor"].clone());
    // Before the change the cursor works under the same profile.
    let again = call(&c, "alice", &with(&ranked, json!({"cursor": rc})));
    assert_eq!(ok(&again)["rank"]["profile"], "open");
    v.revoked.store(true, Ordering::SeqCst);
    let r2 = call(&c, "alice", &with(&ranked, json!({"cursor": rc})));
    assert_eq!(code(&r2), "snapshot_expired", "{r2}");
    assert_eq!(r2["err"]["error"]["hint"], "repeat without cursor");
    // Starting again is ranked under the profile that holds now.
    let fresh = call(&c, "alice", &ranked);
    assert_eq!(ok(&fresh)["rank"]["profile"], "strict");
    ok(&call(&c, "alice", &with(&canonical, json!({"cursor": cc}))));
}

#[test]
fn evaluation_arms_neither_offer_nor_accept_a_cursor() {
    let def = default_core(Budgets::default());
    let def_text = def.toolset().instructions();
    assert!(def_text.contains("search_code answer has `cursor`"));
    let d = def
        .toolset()
        .definitions()
        .into_iter()
        .find(|d| d["name"] == "search_code")
        .unwrap();
    assert!(d["inputSchema"]["properties"].get("cursor").is_some());
    for d in def.toolset().definitions() {
        if d["name"] == "explain_query" {
            assert!(d["inputSchema"]["properties"].get("cursor").is_none());
        }
    }
    for arm in [Arm::Search, Arm::SearchRanked1] {
        let c = core_with(
            arm,
            Budgets::default(),
            vis(),
            Arc::new(ManualClock::fixed()),
            ProfileSetting::Strict,
        );
        for d in c.toolset().definitions() {
            if matches!(d["name"].as_str(), Some("search_code" | "explain_query")) {
                assert!(
                    d["inputSchema"]["properties"].get("cursor").is_none(),
                    "{arm:?} {d}"
                );
            }
        }
        assert!(
            !c.toolset()
                .instructions()
                .contains("search_code answer has `cursor`"),
            "{arm:?}"
        );
        let a = json!({"query": "needle", "k": 1});
        // The answer carries no cursor and says what it said before.
        let v = call(&c, "alice", &a);
        let e = ok(&v);
        assert!(
            e.get("cursor").is_none() && e.get("before").is_none(),
            "{v}"
        );
        assert_eq!(e["truncation_reason"]["kind"], "k_limit");
        assert_eq!(
            e["truncation_reason"]["hint"],
            "more files matched: raise k, or narrow the scope"
        );
        assert!(!v["text"].as_str().unwrap().contains("cursor"), "{v}");
        let b = call(&c, "alice", &json!({"query": "bulkterm"}));
        if arm.is_frozen() {
            // Over the text cap the text is cut as before, not paged.
            assert_eq!(ok(&b)["complete"], json!(true), "{b}");
            assert_eq!(rows(ok(&b)).len(), 10);
            assert!(b["text"].as_str().unwrap().contains("text truncated"));
        } else {
            // A live arm's agent gets the rows that fit one page of its
            // client (`page::PAGE_BYTES`), with no cursor: the cut is
            // `cap` and its hint names what to narrow.
            let e = ok(&b);
            assert_eq!(e["complete"], json!(false), "{b}");
            assert!(e.get("cursor").is_none(), "{b}");
            assert_eq!(e["truncation_reason"]["kind"], "cap", "{b}");
            assert_eq!(e["truncation_reason"]["hint"], PAGE_HINT, "{b}");
            assert!((1..10).contains(&rows(e).len()), "{b}");
            let text = b["text"].as_str().unwrap();
            assert!(!text.contains("text truncated") && text.len() <= PAGE_BYTES);
        }
        // A cursor argument is the unknown field it always was.
        for cur in [json!(GARBAGE), json!("x"), json!(null)] {
            let r = call(&c, "alice", &with(&a, json!({"cursor": cur})));
            assert_eq!(code(&r), "invalid_argument", "{r}");
            assert!(
                r["err"]["error"]["detail"]
                    .as_str()
                    .unwrap()
                    .starts_with("unknown field `cursor`"),
                "{r}"
            );
        }
        // The web UI's own calls page on every arm.
        let ui = call_as(&c, "alice", "search_code", &a, true);
        let cur = ok(&ui)["cursor"].clone();
        assert!(cur.is_string(), "{ui}");
        let p2 = call_as(
            &c,
            "alice",
            "search_code",
            &with(&a, json!({"cursor": cur})),
            true,
        );
        assert_eq!(ok(&p2)["before"], json!(1));
    }
}

/// Without a cursor argument and with nothing cut, the default arm's
/// answer has neither `cursor` nor `before`: an answer that is not paged
/// is the answer it was.
#[test]
fn an_answer_that_is_not_cut_has_no_cursor() {
    let c = default_core(Budgets::default());
    for order in ["canonical", "rank"] {
        let v = call(&c, "alice", &json!({"query": "needle", "order": order}));
        let e = ok(&v);
        assert_eq!(e["complete"], json!(true), "{v}");
        assert!(
            e.get("cursor").is_none() && e.get("before").is_none(),
            "{v}"
        );
    }
    // repo_counts is never paged.
    let v = call(
        &c,
        "alice",
        &json!({"query": "needle", "mode": "repo_counts", "refs": ["refs/**"]}),
    );
    assert!(ok(&v).get("cursor").is_none(), "{v}");
}

/// A budget stop ends paging: the page says `budget` and has no cursor,
/// because the rows after the stop were never verified (D47's rule).
#[test]
fn a_budget_cut_page_has_no_cursor() {
    let c = default_core(Budgets {
        verify_bytes_interactive: 60,
        ..Budgets::default()
    });
    for order in ["canonical", "rank"] {
        let v = call(
            &c,
            "alice",
            &json!({"query": "needle", "k": 1, "order": order, "refs": ["refs/heads/*"]}),
        );
        let e = ok(&v);
        assert_eq!(e["truncation_reason"]["kind"], "budget", "{v}");
        assert!(e.get("cursor").is_none(), "{v}");
    }
}

// ---------------------------------------------------------------------
// R33: a budget-stopped answer cut by the response size cap
// (P5§23.7). `bulkterm` matches only the ten `b/big*.txt` files of
// `h/acme/big`, about 12 KB each as a `matches` row (150 lines): a
// verification budget of 60,000 bytes stops after five of them (in
// canonical verification order, both orders), so the one-page answer is
// `budget` with five rows; a response cap of 30,000 bytes holds two of
// those rows, one of 5,000 bytes none.

/// The verification budget that stops `bulkterm` after five files.
const STOP_BYTES: u64 = 60_000;

fn budget_core(arm: Arm, response_bytes: usize, profile: ProfileSetting) -> Core {
    Core::with_config(
        Arc::new(StaticSource::new(fx().snap.clone())),
        vis(),
        Arc::new(ManualClock::fixed()),
        CoreConfig {
            toolset: Toolset::new(arm, None).unwrap(),
            budgets: Budgets {
                verify_bytes_interactive: STOP_BYTES,
                response_bytes,
                ..Budgets::default()
            }
            .without_wall_time(),
            rank: RankConfig {
                profile,
                eval_variants: true,
                ..RankConfig::default()
            },
            ..Default::default()
        },
    )
}

/// The row names of an answer, in order.
fn names(rows: &[Value]) -> Vec<String> {
    rows.iter()
        .map(|r| format!("{} {} {}", r["repo"], r["ref"], r["path"]))
        .collect()
}

/// Every system the pool serves on the default arm (ranking §7.5),
/// both orders, with and without spans.
fn budget_battery() -> Vec<Value> {
    let mut out = Vec::new();
    for spans in [false, true] {
        for extra in [
            json!({"order": "canonical"}),
            json!({"order": "rank"}),
            json!({"order": "rank", "rank_eval": {"profile": "strict"}}),
            json!({"order": "rank", "rank_eval": {"score": "bm25"}}),
            json!({"order": "rank", "rank_eval": {"weights": "r2"}}),
            json!({"order": "canonical", "context": 5}),
            json!({"order": "rank", "context": 5}),
        ] {
            let mut a = with(&json!({"query": "bulkterm", "k": 20}), extra);
            if spans {
                a["spans"] = json!(true);
            }
            out.push(a);
        }
    }
    out
}

/// Follow a budget-stopped answer's cursors; every page must say both
/// cuts while it has a cursor, and the pages must be the one-page
/// answer's rows, each once and in order.
fn follow_budget(c: &Core, a: &Value, whole: &Value) -> (Vec<Value>, usize) {
    let mut out: Vec<Value> = Vec::new();
    let mut args = a.clone();
    for pages in 1..=20 {
        let v = call(c, "alice", &args);
        let e = ok(&v);
        let page = rows(e);
        assert!(!page.is_empty(), "progress: {v}");
        assert_eq!(e["truncation_reason"]["kind"], "budget", "{v}");
        assert_eq!(e["complete"], json!(false), "{v}");
        assert_eq!(e["exact_topk"], json!(false), "{v}");
        assert_eq!(e["skipped"], whole["skipped"], "the same stop: {v}");
        assert_eq!(e["rank"], whole["rank"], "{v}");
        out.extend(page);
        match e.get("cursor").and_then(Value::as_str) {
            Some(cur) => {
                let also = &e["truncation_reason"]["also"];
                assert_eq!(also, &json!(["cap"]), "{v}");
                let text = v["text"].as_str().unwrap();
                assert!(text.contains("budget + "), "{text}");
                args["cursor"] = json!(cur);
            }
            None => {
                assert!(e["truncation_reason"].get("also").is_none(), "{v}");
                return (out, pages);
            }
        }
    }
    panic!("more pages than rows");
}

/// The defect: a budget stop and then the cap left the answer short or
/// empty, said only `budget`, and carried no cursor. Now every row found
/// is reachable, the first page is never empty, and both cuts are said.
#[test]
fn a_budget_answer_cut_by_the_cap_keeps_a_row_says_both_and_pages() {
    for profile in [ProfileSetting::Strict, ProfileSetting::Auto] {
        let roomy = budget_core(Arm::Default, 256 << 10, profile);
        for response_bytes in [5_000usize, 30_000] {
            let c = budget_core(Arm::Default, response_bytes, profile);
            for a in budget_battery() {
                // The one-page answer's rows, uncut: `files` mode verifies
                // the same documents in the same order (ranking §8.2) and
                // its rows are small.
                let mut f = with(&a, json!({"mode": "files"}));
                for k in ["spans", "context"] {
                    f.as_object_mut().unwrap().remove(k);
                }
                let w = call(&roomy, "alice", &f);
                let whole = ok(&w);
                assert_eq!(whole["truncation_reason"]["kind"], "budget", "{w}");
                assert!(whole.get("cursor").is_none(), "{w}");
                assert_eq!(rows(whole).len(), 5, "{w}");
                if a["order"] == "rank" {
                    // The default arm ranks with r2.
                    assert_eq!(whole["rank"]["version"], "r2", "{w}");
                }
                if a["order"] == "rank" && a.get("rank_eval").is_none() {
                    let want = if profile == ProfileSetting::Strict {
                        "strict"
                    } else {
                        "open"
                    };
                    assert_eq!(whole["rank"]["profile"], want, "{w}");
                }
                let first = call(&c, "alice", &a);
                let e = ok(&first);
                let n = rows(e).len();
                // Two of these rows are 30,000 bytes: more than one page
                // of the client (`page::PAGE_BYTES`, 28,000) holds.
                let fits = 1;
                assert_eq!(n, fits, "{a} at {response_bytes}: {first}");
                let (got, pages) = follow_budget(&c, &a, whole);
                assert_eq!(names(&got), names(&rows(whole)), "{a} at {response_bytes}");
                assert!(pages >= 3, "{a} at {response_bytes}: {pages}");
            }
        }
    }
}

/// `files` rows are small: the same budget stop is not cut by the cap, so
/// it is the plain budget answer, with no cursor (D47's rule).
#[test]
fn a_budget_answer_the_cap_does_not_cut_has_no_cursor() {
    let c = budget_core(Arm::Default, 5_000, ProfileSetting::Strict);
    for order in ["canonical", "rank"] {
        let v = call(
            &c,
            "alice",
            &json!({"query": "bulkterm", "k": 20, "mode": "files", "order": order}),
        );
        let e = ok(&v);
        assert_eq!(rows(e).len(), 5, "{v}");
        assert_eq!(e["truncation_reason"]["kind"], "budget", "{v}");
        assert!(e["truncation_reason"].get("also").is_none(), "{v}");
        assert!(e.get("cursor").is_none(), "{v}");
        // A first page cut by `k` under a budget stop keeps D47's rule
        // too: no cursor (raise k); the second cut is named. Ranked only:
        // canonical order stops on `k` first.
        if order == "canonical" {
            continue;
        }
        let v = call(
            &c,
            "alice",
            &json!({"query": "bulkterm", "k": 2, "mode": "files", "order": order}),
        );
        let e = ok(&v);
        assert_eq!(rows(e).len(), 2, "{v}");
        assert_eq!(e["truncation_reason"]["kind"], "budget", "{v}");
        assert_eq!(e["truncation_reason"]["also"], json!(["k_limit"]), "{v}");
        assert!(e.get("cursor").is_none(), "{v}");
        assert!(v["text"].as_str().unwrap().contains("(budget + k_limit: "));
    }
}

/// The frozen arm `search_ranked1` (r1) answers as before: no `also`, no
/// cursor, and under a cap smaller than one row no row (D44 item 2). The
/// web UI's calls page as before too; on an arm that is not frozen they
/// name both cuts.
#[test]
fn the_frozen_arm_and_the_ui_page_a_budget_cap_cut_as_before() {
    for (profile, want) in [
        (ProfileSetting::Strict, "strict"),
        (ProfileSetting::Auto, "open"),
    ] {
        for response_bytes in [5_000usize, 30_000] {
            let frozen = budget_core(Arm::SearchRanked1, response_bytes, profile);
            let v = call(&frozen, "alice", &json!({"query": "bulkterm", "k": 20}));
            let e = ok(&v);
            assert_eq!(e["rank"]["version"], "r1", "{v}");
            assert_eq!(e["rank"]["profile"], want, "{v}");
            assert_eq!(e["truncation_reason"]["kind"], "budget", "{v}");
            assert!(e["truncation_reason"].get("also").is_none(), "{v}");
            assert!(e.get("cursor").is_none(), "{v}");
            // As before R33: a prefix of the rows found, none under a cap
            // smaller than one row.
            let n = if response_bytes == 5_000 { 0 } else { 2 };
            assert_eq!(rows(e).len(), n, "{v}");
        }
    }
    for arm in [Arm::Default, Arm::SearchRanked1, Arm::Search] {
        let c = budget_core(arm, 5_000, ProfileSetting::Strict);
        for order in ["canonical", "rank"] {
            let a = json!({"query": "bulkterm", "k": 20, "order": order});
            let v = call_as(&c, "alice", "search_code", &a, true);
            let e = ok(&v);
            assert_eq!(e["truncation_reason"]["kind"], "budget", "{v}");
            let named = (arm != Arm::SearchRanked1).then(|| json!(["cap"]));
            assert_eq!(e["truncation_reason"].get("also"), named.as_ref(), "{v}");
            assert!(e.get("cursor").is_none(), "{v}");
            assert_eq!(rows(e).len(), 0, "{v}");
        }
    }
}

/// The text cap cuts a budget answer the response cap does not: on an
/// agent transport the page is fitted to the text whole (P5§23.2), says
/// both cuts and pages through the same five rows.
#[test]
fn the_text_cap_pages_a_budget_answer_through_the_rows_found() {
    let c = budget_core(Arm::Default, 256 << 10, ProfileSetting::Strict);
    for order in ["canonical", "rank"] {
        let a = json!({"query": "bulkterm", "k": 20, "order": order});
        let whole = call(&c, "alice", &with(&a, json!({"mode": "files"})));
        let (got, pages) = follow_budget(&c, &a, ok(&whole));
        assert_eq!(names(&got), names(&rows(ok(&whole))), "{a}");
        assert!(pages >= 2, "{a}");
    }
}

/// A later page asking for fewer rows: ranked order stops at the same
/// place (phase A has no `k` stop); canonical order may stop on `k`
/// first, which verifies a prefix of the same documents, so the page is
/// that smaller call's exact `k_limit` answer and paging carries on.
/// Either way the pages are the one-page answer's rows.
#[test]
fn a_smaller_k_on_a_later_page_keeps_the_same_rows() {
    let c = budget_core(Arm::Default, 30_000, ProfileSetting::Strict);
    let roomy = budget_core(Arm::Default, 256 << 10, ProfileSetting::Strict);
    for order in ["canonical", "rank"] {
        let a = json!({"query": "bulkterm", "k": 20, "order": order});
        let whole = call(&roomy, "alice", &with(&a, json!({"mode": "files"})));
        let mut args = a.clone();
        let mut got = Vec::new();
        let mut kinds = Vec::new();
        for _ in 0..20 {
            let v = call(&c, "alice", &args);
            let e = ok(&v);
            let page = rows(e);
            assert!(!page.is_empty(), "{v}");
            got.extend(page);
            kinds.push(e["truncation_reason"]["kind"].as_str().unwrap().to_string());
            match e.get("cursor").and_then(Value::as_str) {
                Some(cur) => {
                    args["cursor"] = json!(cur);
                    args["k"] = json!(1);
                }
                None => break,
            }
        }
        assert_eq!(names(&got), names(&rows(ok(&whole))), "{order}: {kinds:?}");
        if order == "rank" {
            // Every page stops where the first did.
            assert!(kinds.iter().all(|k| k == "budget"), "{kinds:?}");
        }
        assert_eq!(
            kinds.last().map(String::as_str),
            Some("budget"),
            "{kinds:?}"
        );
    }
}

/// A view change between pages changes where the budget stops: the rows
/// after the cursor would be another set, so the page is refused, never
/// served short or with repeats.
#[test]
fn a_budget_page_is_refused_when_the_view_changes() {
    let v = vis();
    let c = Core::with_config(
        Arc::new(StaticSource::new(fx().snap.clone())),
        v.clone(),
        Arc::new(ManualClock::fixed()),
        CoreConfig {
            toolset: Toolset::new(Arm::Default, None).unwrap(),
            budgets: Budgets {
                verify_bytes_interactive: STOP_BYTES,
                response_bytes: 5_000,
                ..Budgets::default()
            }
            .without_wall_time(),
            rank: RankConfig {
                profile: ProfileSetting::Strict,
                ..RankConfig::default()
            },
            ..Default::default()
        },
    );
    for order in ["canonical", "rank"] {
        v.revoked.store(false, Ordering::SeqCst);
        let a = json!({"query": "bulkterm", "k": 20, "order": order});
        let first = call(&c, "alice", &a);
        let cur = ok(&first)["cursor"].as_str().unwrap().to_string();
        // The same view: the page is served.
        ok(&call(&c, "alice", &with(&a, json!({"cursor": cur}))));
        v.revoked.store(true, Ordering::SeqCst);
        let r = call(&c, "alice", &with(&a, json!({"cursor": cur})));
        assert_eq!(code(&r), "snapshot_expired", "{r}");
        assert_eq!(
            r["err"]["error"]["hint"],
            "repeat without cursor, or narrow the scope"
        );
    }
}

/// A budget answer whose stop cannot be repeated exactly (here: the
/// path-only listing budget, D47 decided rule 3) keeps its first row and
/// says both cuts, without a cursor.
#[test]
fn a_budget_answer_without_a_cursor_still_keeps_a_row_and_says_both_cuts() {
    let c = Core::with_config(
        Arc::new(StaticSource::new(fx().snap.clone())),
        vis(),
        Arc::new(ManualClock::fixed()),
        CoreConfig {
            toolset: Toolset::new(Arm::Default, None).unwrap(),
            budgets: Budgets {
                verify_bytes_interactive: STOP_BYTES,
                response_bytes: 5_000,
                listing_entries: 1,
                ..Budgets::default()
            }
            .without_wall_time(),
            ..Default::default()
        },
    );
    for order in ["canonical", "rank"] {
        let a = json!({"query": "bulkterm", "k": 20, "order": order, "scope": {"path": "b/**"}});
        let v = call(&c, "alice", &a);
        let e = ok(&v);
        assert_eq!(rows(e).len(), 1, "{v}");
        assert_eq!(e["truncation_reason"]["kind"], "budget", "{v}");
        assert_eq!(e["truncation_reason"]["also"], json!(["cap"]), "{v}");
        assert!(e.get("cursor").is_none(), "{v}");
        assert!(
            e["truncation_reason"]["hint"]
                .as_str()
                .unwrap()
                .contains("lower k or lines_per_file"),
            "{v}"
        );
    }
}

// ---------------------------------------------------------------------
// R33 review fixes (P5§23.7).

/// [`budget_core`] on `v`, with both classes' byte budgets at
/// [`STOP_BYTES`].
fn budget_core_on(v: Arc<Revocable>, response_bytes: usize) -> Core {
    Core::with_config(
        Arc::new(StaticSource::new(fx().snap.clone())),
        v,
        Arc::new(ManualClock::fixed()),
        CoreConfig {
            toolset: Toolset::new(Arm::Default, None).unwrap(),
            budgets: Budgets {
                verify_bytes_interactive: STOP_BYTES,
                verify_bytes_batch: STOP_BYTES,
                response_bytes,
                ..Budgets::default()
            }
            .without_wall_time(),
            rank: RankConfig {
                profile: ProfileSetting::Strict,
                ..RankConfig::default()
            },
            ..Default::default()
        },
    )
}

/// The canonical chain of the accepted exception: page 1 (`k` 20, cut by
/// the cap), then page 2 with `k` 1, which stops on `k` after a prefix of
/// the same documents and is served as a `k_limit` page with a cursor.
/// Returns the core, the first two pages' rows and page 2's cursor.
fn exception_chain(v: &Arc<Revocable>) -> (Core, Vec<Value>, String) {
    let c = budget_core_on(v.clone(), 30_000);
    let a = json!({"query": "bulkterm", "k": 20, "order": "canonical"});
    let p1 = call(&c, "alice", &a);
    let e1 = ok(&p1);
    assert_eq!(e1["truncation_reason"]["kind"], "budget", "{p1}");
    let cur = e1["cursor"].as_str().unwrap();
    let p2 = call(&c, "alice", &with(&a, json!({"cursor": cur, "k": 1})));
    let e2 = ok(&p2);
    assert_eq!(e2["truncation_reason"]["kind"], "k_limit", "{p2}");
    let mut got = rows(e1);
    got.extend(rows(e2));
    let cur = e2["cursor"].as_str().unwrap().to_string();
    (c, got, cur)
}

/// MEDIUM of the R33 review: a page of a budget chain served as the
/// canonical `k_limit` exception still carries the chain's stop, so a
/// later page after a revocation or a grant is refused (it would verify
/// another set of documents), and with no view change the chain still
/// concatenates exactly to the one-page budget-stopped answer.
#[test]
fn a_k_limit_page_of_a_budget_chain_keeps_the_stop() {
    let a = json!({"query": "bulkterm", "k": 20, "order": "canonical"});
    for (start, then) in [(false, true), (true, false)] {
        // A revocation (alice loses `h/acme/lib`), then a grant (she gets
        // it back): neither touches `bulkterm`'s rows, so only the stored
        // stop can refuse the page.
        let v = vis();
        v.revoked.store(start, Ordering::SeqCst);
        let (c, _, cur) = exception_chain(&v);
        v.revoked.store(then, Ordering::SeqCst);
        let r = call(&c, "alice", &with(&a, json!({"cursor": cur})));
        assert_eq!(
            code(&r),
            "snapshot_expired",
            "revoked {start} -> {then}: {r}"
        );
        let detail = r["err"]["error"]["detail"].as_str().unwrap();
        assert!(detail.contains("the view changed"), "{r}");
        assert_eq!(
            r["err"]["error"]["hint"],
            "repeat without cursor, or narrow the scope"
        );
    }
    // No view change: the chain carries on to the end, and the pages are
    // exactly the one-page answer's rows.
    let v = vis();
    let roomy = budget_core(Arm::Default, 256 << 10, ProfileSetting::Strict);
    let whole = call(&roomy, "alice", &with(&a, json!({"mode": "files"})));
    assert_eq!(rows(ok(&whole)).len(), 5, "{whole}");
    let (c, mut got, cur) = exception_chain(&v);
    let mut args = with(&a, json!({"cursor": cur}));
    for _ in 0..20 {
        let p = call(&c, "alice", &args);
        let e = ok(&p);
        assert_eq!(e["truncation_reason"]["kind"], "budget", "{p}");
        assert_eq!(e["skipped"], ok(&whole)["skipped"], "{p}");
        got.extend(rows(e));
        match e.get("cursor").and_then(Value::as_str) {
            Some(cur) => args["cursor"] = json!(cur),
            None => break,
        }
    }
    assert_eq!(names(&got), names(&rows(ok(&whole))));
}

/// LOW (b): `k` is not in the digest and the admission class follows the
/// page's own arguments, so `k: null` after a number (or the reverse)
/// would re-run a budget chain under another byte budget. It is refused
/// as the argument change it is (`invalid_argument`, D47 decided rule 1),
/// naming the classes, before any run. A cursor that is not a budget
/// chain's still pages on under either form of `k`.
#[test]
fn a_budget_chain_refuses_a_class_switch_as_an_argument_change() {
    let c = budget_core_on(vis(), 30_000);
    for order in ["canonical", "rank"] {
        for (first, then, was, now) in [
            (json!(20), Value::Null, "interactive", "batch"),
            (Value::Null, json!(20), "batch", "interactive"),
        ] {
            let a = json!({"query": "bulkterm", "k": first, "order": order});
            let p1 = call(&c, "alice", &a);
            let e1 = ok(&p1);
            assert_eq!(e1["truncation_reason"]["kind"], "budget", "{p1}");
            let cur = e1["cursor"].as_str().unwrap();
            let r = call(&c, "alice", &with(&a, json!({"cursor": cur, "k": then})));
            assert_eq!(code(&r), "invalid_argument", "{r}");
            let detail = r["err"]["error"]["detail"].as_str().unwrap();
            assert!(
                detail.contains(&format!("under the {was} byte budget"))
                    && detail.contains(&format!("this call is {now}"))
                    && detail.contains(&format!("belongs to the {was} class"))
                    // An operator may set both classes' byte budgets
                    // equal: the detail never claims they differ.
                    && !detail.contains("differ"),
                "{r}"
            );
            // The cursor is still good with its own class.
            let p2 = call(&c, "alice", &with(&a, json!({"cursor": cur})));
            assert_eq!(ok(&p2)["before"], json!(rows(e1).len()), "{p2}");
            // Another principal still gets the uniform answer.
            let r = call(&c, "bob", &with(&a, json!({"cursor": cur, "k": then})));
            assert_eq!(code(&r), "snapshot_expired", "{r}");
        }
    }
    // Not a budget chain: `k: null` on a later page pages on.
    let c = default_core(Budgets::default());
    for order in ["canonical", "rank"] {
        let a = json!({"query": "needle", "refs": ["refs/heads/*"], "order": order});
        let want = rows(&whole(&c, "alice", &a));
        let p1 = call(&c, "alice", &with(&a, json!({"k": 1})));
        let cur = ok(&p1)["cursor"].as_str().unwrap();
        let p2 = call(&c, "alice", &with(&a, json!({"k": null, "cursor": cur})));
        let mut got = rows(ok(&p1));
        got.extend(rows(ok(&p2)));
        assert!(ok(&p2).get("cursor").is_none(), "{p2}");
        assert_eq!(got, want, "{order}");
    }
}

fn call_with_token(core: &Core, who: &str, args: &Value, cancel: CancelToken) -> Value {
    match tools::call_as(
        core,
        &Principal::user(who),
        "search_code",
        args,
        cancel,
        false,
    ) {
        Ok(o) => json!({"ok": o.structured, "text": o.text}),
        Err(e) => json!({"err": e.to_json(), "text": tools::error_text(&e)}),
    }
}

/// LOW (c): the deadline. A token whose own time budget is already spent
/// stops verification at the first document, as a deadline does (the
/// tests run without the wall-time defaults, so nothing else is timed).
/// (i) A first page stopped by the deadline gets no cursor, and its
/// `skipped[]` names the time budget. (ii) A later page of a byte-budget
/// chain whose re-run the deadline stops is refused, with "narrow the
/// scope" first: repeating without the cursor gives the same first page.
///
/// What this pins, exactly: with a zero budget the first page has no
/// rows, so the caps cut nothing and (i) holds whatever the `timed_out`
/// guard on `BudgetStop` does; and the re-run of (ii) verifies fewer
/// documents than the cursor's stop, so it is refused by the stop
/// comparison with or without the guard. (ii) pins the refusal and its
/// wording; the guard itself is pinned by
/// [`a_deadline_stop_after_rows_were_found_never_pages`].
#[test]
fn a_deadline_stop_never_pages() {
    let c = budget_core(Arm::Default, 5_000, ProfileSetting::Strict);
    let spent = || CancelToken::with_budget(Duration::ZERO);
    for order in ["canonical", "rank"] {
        let a = json!({"query": "bulkterm", "k": 20, "order": order});
        let v = call_with_token(&c, "alice", &a, spent());
        let e = ok(&v);
        assert_eq!(e["truncation_reason"]["kind"], "budget", "{v}");
        assert_eq!(e["complete"], json!(false), "{v}");
        assert!(e.get("cursor").is_none(), "{v}");
        let skipped = e["skipped"].as_array().unwrap();
        assert!(
            !skipped.is_empty()
                && skipped.iter().all(|s| s["reason"] == "budget"
                    && s["suggested"]["hint"]
                        .as_str()
                        .unwrap()
                        .starts_with("the time budget")),
            "{v}"
        );
        let p1 = call(&c, "alice", &a);
        let cur = ok(&p1)["cursor"].as_str().unwrap();
        let r = call_with_token(&c, "alice", &with(&a, json!({"cursor": cur})), spent());
        assert_eq!(code(&r), "snapshot_expired", "{r}");
        assert!(
            r["err"]["error"]["detail"]
                .as_str()
                .unwrap()
                .contains("the time budget"),
            "{r}"
        );
        assert_eq!(
            r["err"]["error"]["hint"],
            "narrow the scope, or repeat without cursor"
        );
        // The cursor still serves its page once the time allows.
        ok(&call(&c, "alice", &with(&a, json!({"cursor": cur}))));
    }
}

/// R33's independent check, LOW (1): a deadline stop **after** rows were
/// found, which the response cap then cuts. The token's deadline passes at
/// a fixed check (`CancelToken::deadline_after_checks`, a test hook), so
/// for each n the run verifies a fixed prefix of `bulkterm`'s files and
/// stops on the time budget before the byte budget (five files). Where it
/// found three or four rows, the 30,000-byte cap holds two: the answer is
/// `budget` with `also: ["cap"]`, its `skipped[]` names the time budget,
/// and it gets **no cursor**: a repeat could stop elsewhere, so the rows
/// it found are not a set a cursor can walk (P5§23.7). Without the
/// `!o.timed_out` guard on `BudgetStop` (`search_code.rs`) such an answer
/// got a cursor; this test fails then (checked by removing the guard).
#[test]
fn a_deadline_stop_after_rows_were_found_never_pages() {
    let c = budget_core(Arm::Default, 30_000, ProfileSetting::Strict);
    for order in ["canonical", "rank"] {
        let a = json!({"query": "bulkterm", "k": 20, "order": order});
        let (mut cut, mut uncut) = (0, 0);
        for n in 0..10_000 {
            let v = call_with_token(&c, "alice", &a, CancelToken::deadline_after_checks(n));
            let e = ok(&v);
            assert_eq!(e["truncation_reason"]["kind"], "budget", "{order} {n}: {v}");
            let skipped = e["skipped"].as_array().unwrap();
            assert!(
                !skipped.is_empty(),
                "{order} {n}: a budget stop names nothing: {v}"
            );
            let timed = skipped.iter().all(|s| {
                s["suggested"]["hint"]
                    .as_str()
                    .unwrap()
                    .starts_with("the time budget")
            });
            if !timed {
                // The byte budget stopped it first: past every deadline
                // stop with rows.
                assert!(e.get("cursor").is_some(), "{order} {n}: {v}");
                break;
            }
            assert!(e.get("cursor").is_none(), "{order} {n}: a cursor: {v}");
            if e["truncation_reason"]["also"] == json!(["cap"]) {
                assert!(!rows(e).is_empty(), "{v}");
                cut += 1;
            } else if !rows(e).is_empty() {
                uncut += 1;
            }
        }
        assert!(cut > 0, "{order}: no deadline stop with rows the cap cut");
        assert!(uncut > 0, "{order}: no deadline stop with rows that fit");
    }
}

/// LOW (d): a first page whose budget-stopped run found more rows than
/// `k`, and that the caps then cut, has a cursor whose chain walks past
/// `k`: `k` keeps no row from the caller, so `also` says `cap` alone,
/// whether the response cap or the text cap cut it. Its chain is the
/// one-page answer's rows.
#[test]
fn a_first_budget_page_that_the_cap_ends_before_k_says_the_cap() {
    for (response_bytes, k) in [(5_000usize, 2u64), (256 << 10, 4)] {
        let c = budget_core(Arm::Default, response_bytes, ProfileSetting::Strict);
        let roomy = budget_core(Arm::Default, 256 << 10, ProfileSetting::Strict);
        let a = json!({"query": "bulkterm", "k": k, "order": "rank"});
        let p1 = call(&c, "alice", &a);
        let e = ok(&p1);
        assert_eq!(e["truncation_reason"]["kind"], "budget", "{p1}");
        assert_eq!(e["truncation_reason"]["also"], json!(["cap"]), "{p1}");
        assert!(e.get("cursor").is_some(), "{p1}");
        assert!(
            p1["text"].as_str().unwrap().contains("(budget + cap: "),
            "{}",
            p1["text"]
        );
        // The chain, at the first page's `k`, walks every row found.
        let whole = call(
            &roomy,
            "alice",
            &with(&a, json!({"mode": "files", "k": 20})),
        );
        let mut got = Vec::new();
        let mut args = a.clone();
        for _ in 0..20 {
            let v = call(&c, "alice", &args);
            let e = ok(&v);
            got.extend(rows(e));
            if let Some(also) = e["truncation_reason"].get("also") {
                assert!(e.get("cursor").is_some(), "{v}");
                assert!(also.as_array().unwrap().len() <= 2, "{v}");
            }
            match e.get("cursor").and_then(Value::as_str) {
                Some(cur) => args["cursor"] = json!(cur),
                None => break,
            }
        }
        assert_eq!(names(&got), names(&rows(ok(&whole))), "{response_bytes}");
    }
}

/// LOW (e): on the default arm's agent transports a row the cap drops no
/// longer charges its bytes against the page, so the kept rows show the
/// context the uncut answer shows whenever it fits beside them. The web
/// UI's calls (and the frozen arms, whose renders share the old
/// accounting) still charge it: on some cap the same page there loses
/// context the agent's page keeps.
#[test]
fn a_cap_cut_page_keeps_its_rows_context() {
    let flag = r#","context_cut":"response_size""#.len();
    let mut checked = 0;
    let mut ui_lost = 0;
    for order in ["canonical", "rank"] {
        let a = json!({"query": "needle", "refs": ["refs/heads/*"], "context": 1,
                       "lines_per_file": 1, "order": order, "k": 100});
        let roomy = default_core(Budgets::default());
        let whole = rows(&whole(&roomy, "alice", &a));
        let len = |r: &Value| serde_json::to_vec(r).unwrap().len() + 1;
        for cap in (200..3_000).step_by(25) {
            let c = default_core(Budgets {
                response_bytes: cap,
                ..Budgets::default()
            });
            let v = call(&c, "alice", &a);
            let e = ok(&v);
            if e["truncation_reason"]["kind"] != "cap" {
                continue;
            }
            let page = rows(e);
            let need: usize = whole[..page.len()].iter().map(len).sum::<usize>() + flag + 80;
            if need > cap {
                continue;
            }
            // The kept rows with all their context fit: they are shown
            // as the uncut answer shows them.
            assert_eq!(page, whole[..page.len()].to_vec(), "{order} at {cap}: {v}");
            checked += 1;
            let u = call_as(&c, "alice", "search_code", &a, true);
            let ue = ok(&u);
            let upage = rows(ue);
            if upage.len() == page.len() && upage != page {
                assert_eq!(without_context(&upage), without_context(&page));
                ui_lost += 1;
            }
        }
    }
    assert!(checked > 0, "no cap-cut page whose context fits");
    assert!(ui_lost > 0, "the UI's accounting never differed");
}

/// What a hidden-only publish does between page one and page two.
#[derive(Debug, Clone, Copy, PartialEq)]
enum HiddenPublish {
    /// The hidden repo is added.
    Add,
    /// The hidden repo is dropped.
    Drop,
}

/// A visible repo whose `bulkterm` rows stop on the byte budget, and a
/// repo hidden from alice (`vis()` gives her `h/acme/*`) with its own.
fn publish_specs() -> Vec<RepoSpec> {
    let bigs = |tag: &str| -> Vec<(&'static str, String)> {
        (0..10)
            .map(|i| {
                (
                    leak(format!("b/big{i}.txt")),
                    big(150, &format!("{tag}{i}")),
                )
            })
            .collect()
    };
    vec![
        ("h/acme/big", "main", vec![("main", bigs("v"))]),
        ("h/zed/hidden", "main", vec![("main", bigs("h"))]),
    ]
}

fn no_hidden(repo: &str, _: &str) -> bool {
    repo != "h/zed/hidden"
}

fn live_budget_core(src: Arc<dyn lanternfish_server::snapshot::SnapshotSource>) -> Core {
    Core::with_config(
        src,
        vis(),
        Arc::new(ManualClock::fixed()),
        CoreConfig {
            toolset: Toolset::new(Arm::Default, None).unwrap(),
            budgets: Budgets {
                verify_bytes_interactive: STOP_BYTES,
                response_bytes: 30_000,
                ..Budgets::default()
            }
            .without_wall_time(),
            rank: RankConfig {
                profile: ProfileSetting::Strict,
                ..RankConfig::default()
            },
            ..Default::default()
        },
    )
}

/// The answer without what names the index rather than the data.
fn data_of(v: &Value) -> Value {
    let mut e = ok(v).clone();
    let o = e.as_object_mut().unwrap();
    o.remove("snapshot");
    o.remove("generation");
    o.remove("cursor");
    e
}

/// Leak review (i): under `strict` and in canonical order, page one of a
/// budget-and-cap answer, then a publish that touches only a repo hidden
/// from the caller, then a tokenless call that moves her lease's pin
/// forward (her view generation is unchanged), then page two. The byte
/// stop the cursor binds is a function of visible data only, so page two
/// is served, and both pages equal those of an index that never had the
/// hidden repo: never `snapshot_expired`.
#[test]
fn a_hidden_only_publish_keeps_a_budget_chain() {
    use lanternfish_core::Engine;
    use lanternfish_index::SpikeEngine;
    use lanternfish_server::snapshot::CurrentSource;
    let dir = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).unwrap();
    let m = make_corpus(&dir.path().join("mirrors"), "budgetpub", publish_specs());
    let visible = corpus::restrict(&m, no_hidden);
    let never = build_index(&visible, &dir.path().join("never"));
    let oracle = live_budget_core(Arc::new(StaticSource::new(never)));
    let mut served = 0;
    for (i, publish) in [HiddenPublish::Add, HiddenPublish::Drop]
        .into_iter()
        .enumerate()
    {
        let (first, second) = match publish {
            HiddenPublish::Add => (&visible, &m),
            HiddenPublish::Drop => (&m, &visible),
        };
        let idx = dir.path().join(format!("idx{i}"));
        std::fs::create_dir_all(&idx).unwrap();
        let mut e = SpikeEngine::legacy_d2();
        e.index(first, &idx).unwrap();
        let src = Arc::new(CurrentSource::open(&idx, None).unwrap());
        let core = live_budget_core(src.clone());
        for a in [
            json!({"query": "bulkterm", "k": 20, "order": "canonical"}),
            json!({"query": "bulkterm", "k": 20, "order": "rank"}),
        ] {
            let p1 = call(&core, "alice", &a);
            let e1 = ok(&p1);
            assert_eq!(e1["truncation_reason"]["kind"], "budget", "{p1}");
            assert_eq!(e1["truncation_reason"]["also"], json!(["cap"]), "{p1}");
            let cur = e1["cursor"].as_str().unwrap().to_string();
            let tok = e1["snapshot"].clone();
            let o1 = call(&oracle, "alice", &a);
            assert_eq!(data_of(&p1), data_of(&o1), "{publish:?} {a}");
            e.update(second, &idx).unwrap();
            core.refresh(src.as_ref()).unwrap();
            // A tokenless call reuses alice's lease and moves its pin
            // forward: the publish was hidden-only for her.
            let again = call(&core, "alice", &json!({"query": "bulkterm", "k": 1}));
            assert_eq!(ok(&again)["snapshot"], tok, "the lease was not forwarded");
            let p2 = call(&core, "alice", &with(&a, json!({"cursor": cur})));
            let e2 = ok(&p2);
            assert_eq!(e2["generation"], e1["generation"], "{p2}");
            let o2 = call(
                &oracle,
                "alice",
                &with(&a, json!({"cursor": ok(&o1)["cursor"]})),
            );
            assert_eq!(data_of(&p2), data_of(&o2), "{publish:?} {a}");
            served += 1;
            // The next pair starts from `first` again.
            e.update(first, &idx).unwrap();
            core.refresh(src.as_ref()).unwrap();
        }
    }
    assert_eq!(served, 4);
}

/// A core on `profile`'s own budgets (no `without_wall_time`), changed by
/// `f`, naming `profile` as `serve --budget-profile` does (D81).
fn profile_core(profile: BudgetProfile, f: impl FnOnce(Budgets) -> Budgets) -> Core {
    Core::with_config(
        Arc::new(StaticSource::new(fx().snap.clone())),
        vis(),
        Arc::new(ManualClock::fixed()),
        CoreConfig {
            toolset: Toolset::new(Arm::Default, None).unwrap(),
            budgets: f(profile.budgets()),
            budget_profile: profile,
            rank: RankConfig {
                profile: ProfileSetting::Strict,
                eval_variants: true,
                ..RankConfig::default()
            },
            ..Default::default()
        },
    )
}

/// A machine so loaded that any wall clock the profile has is already
/// spent: each wall default the profile sets becomes zero; a profile
/// without one keeps none.
fn spent_walls(b: Budgets) -> Budgets {
    Budgets {
        wall_interactive: b.wall_interactive.map(|_| Duration::ZERO),
        wall_batch: b.wall_batch.map(|_| Duration::ZERO),
        ..b
    }
}

/// D81 (R45), defaults unchanged: on the default profile's budgets a
/// search still stops on the server's own wall clock (no time budget of
/// the caller's), with the time budget named and no cursor; on `eval`'s
/// the same search under the same load does not time-stop. Only `eval`
/// names itself in the envelope.
#[test]
fn d81_the_default_profile_stops_on_time_and_eval_does_not() {
    for order in ["canonical", "rank"] {
        // `files` rows are small: the eval answer is the whole set.
        let a = json!({"query": "bulkterm", "k": 20, "order": order, "mode": "files"});
        let d = profile_core(BudgetProfile::Default, spent_walls);
        let v = call_with_token(&d, "alice", &a, CancelToken::new());
        let e = ok(&v);
        assert_eq!(e["truncation_reason"]["kind"], "budget", "{v}");
        assert!(e.get("cursor").is_none(), "{v}");
        let skipped = e["skipped"].as_array().unwrap();
        assert!(
            !skipped.is_empty()
                && skipped.iter().all(|s| s["reason"] == "budget"
                    && s["suggested"]["hint"]
                        .as_str()
                        .unwrap()
                        .starts_with("the time budget")),
            "{v}"
        );
        assert!(e.get("budget_profile").is_none(), "{v}");

        let ev = profile_core(BudgetProfile::Eval, spent_walls);
        let v = call_with_token(&ev, "alice", &a, CancelToken::new());
        let e = ok(&v);
        assert_eq!(e["complete"], json!(true), "{v}");
        assert!(e["truncation_reason"].is_null(), "{v}");
        assert!(
            e["skipped"]
                .as_array()
                .unwrap()
                .iter()
                .all(|s| s["reason"] != "budget"),
            "{v}"
        );
        assert_eq!(e["budget_profile"], "eval", "{v}");
        assert_eq!(rows(e).len(), 10, "{v}");
    }
}

/// D81 (R45): under `eval`, an R33 byte-budget stop pages, and every later
/// page is accepted, however loaded the machine (any wall clock spent):
/// the pages are the one-page answer's rows, each once and in order, the
/// same on a second walk, and each page names the profile.
#[test]
fn d81_an_eval_byte_stop_pages_deterministically() {
    let bytes = |rb: usize| {
        move |b: Budgets| {
            spent_walls(Budgets {
                verify_bytes_interactive: STOP_BYTES,
                response_bytes: rb,
                ..b
            })
        }
    };
    let roomy = profile_core(BudgetProfile::Eval, bytes(256 << 10));
    let c = profile_core(BudgetProfile::Eval, bytes(5_000));
    for a in budget_battery() {
        if a["order"] != "rank" {
            continue;
        }
        let mut f = with(&a, json!({"mode": "files"}));
        for k in ["spans", "context"] {
            f.as_object_mut().unwrap().remove(k);
        }
        let w = call(&roomy, "alice", &f);
        let whole = ok(&w);
        assert_eq!(whole["truncation_reason"]["kind"], "budget", "{w}");
        assert_eq!(rows(whole).len(), 5, "{w}");
        assert_eq!(whole["budget_profile"], "eval", "{w}");
        let first = call(&c, "alice", &a);
        assert!(ok(&first).get("cursor").is_some(), "{a}: {first}");
        assert_eq!(ok(&first)["budget_profile"], "eval", "{first}");
        let (got, pages) = follow_budget(&c, &a, whole);
        assert_eq!(names(&got), names(&rows(whole)), "{a}");
        assert!(pages >= 3, "{a}: {pages}");
        let (again, _) = follow_budget(&c, &a, whole);
        assert_eq!(again, got, "{a}: a second walk differs");
    }
}

/// An answer whose first page is cut by `k` or the caps and whose later
/// pages, which run further, are cut by the byte budget: some of those by
/// `k`, the caps or `per_repo_limit` too. Whatever cut a page, every page but
/// the last has a cursor, names each cut, and the pages together are the
/// rows of the answer without a page limit.
#[test]
fn later_pages_cut_by_the_budget_and_more_lose_no_row() {
    // How many later pages said `budget` alone, and with which other cuts.
    let mut later: std::collections::BTreeMap<String, usize> = Default::default();
    let mut turned = 0;
    let roomy = budget_core(Arm::Default, 256 << 10, ProfileSetting::Strict);
    for response_bytes in [5_000usize, 30_000, 256 << 10] {
        let c = budget_core(Arm::Default, response_bytes, ProfileSetting::Strict);
        for order in ["canonical", "rank"] {
            for per_repo in [None, Some(3), Some(4)] {
                // The `k` of the first page and that of each later one.
                for (first, then) in [(1, 1), (1, 20), (2, 2), (2, 3), (3, 3), (20, 1), (20, 2)] {
                    let mut a = json!({"query": "bulkterm", "k": first, "order": order});
                    if let Some(n) = per_repo {
                        a["per_repo_limit"] = json!(n);
                    }
                    let at = format!("{a} then {then} at {response_bytes}");
                    let w = call(
                        &roomy,
                        "alice",
                        &with(&a, json!({"mode": "files", "k": 20})),
                    );
                    let whole = ok(&w);
                    let p1 = call(&c, "alice", &a);
                    if ok(&p1).get("cursor").is_none() {
                        // A first page that `k` alone cut under a budget
                        // stop has none, on purpose (ranked order).
                        let t = &ok(&p1)["truncation_reason"];
                        assert_eq!((order, &t["kind"]), ("rank", &json!("budget")), "{at}");
                        assert_eq!(t["also"][0], "k_limit", "{at}: {p1}");
                        assert!(!t["also"].as_array().unwrap().contains(&json!("cap")));
                        continue;
                    }
                    let first_kind = ok(&p1)["truncation_reason"]["kind"].clone();
                    let mut got = rows(ok(&p1));
                    let mut e = ok(&p1).clone();
                    while let Some(cur) = e.get("cursor").cloned() {
                        assert_eq!(e["complete"], json!(false), "{at}: {e}");
                        let p = call(&c, "alice", &with(&a, json!({"cursor": cur, "k": then})));
                        e = ok(&p).clone();
                        let page = rows(&e);
                        assert!(!page.is_empty(), "{at}: {e}");
                        got.extend(page);
                        assert!(got.len() <= rows(whole).len(), "{at}: a row twice");
                        let t = &e["truncation_reason"];
                        if t["kind"] == "budget" {
                            turned += usize::from(first_kind != "budget");
                            let also = also(&e).unwrap_or(&Value::Null).to_string();
                            *later.entry(also).or_default() += 1;
                        }
                    }
                    // No cursor: this was the last page.
                    assert_eq!(names(&got), names(&rows(whole)), "{at}: {e}");
                    let kind = |e: &Value| e["truncation_reason"]["kind"].clone();
                    assert_eq!(kind(&e), kind(whole), "{at}: {e}");
                    assert_eq!(also(&e), also(whole), "{at}: {e}");
                }
            }
        }
    }
    assert!(turned > 0, "no chain met the budget after its first page");
    for with in ["null", r#"["cap"]"#, r#"["k_limit"]"#, r#"["repo_cap"]"#] {
        assert!(later.contains_key(with), "{with}: {later:?}");
    }
}

// ---------------------------------------------------------------------
// Every cut of an answer is named.

fn also(e: &Value) -> Option<&Value> {
    e["truncation_reason"].get("also")
}

/// `per_repo_limit`, `k` and the caps together, with no cursor to reach
/// the rest (a live evaluation arm): each is named, in every mode.
#[test]
fn an_unpaged_answer_names_every_cut() {
    let c = |response_bytes| {
        core_with(
            Arm::Search,
            Budgets {
                response_bytes,
                ..Budgets::default()
            },
            vis(),
            Arc::new(ManualClock::fixed()),
            ProfileSetting::Strict,
        )
    };
    let (roomy, tight) = (c(256 << 10), c(400));
    for mode in ["matches", "files"] {
        let a = |extra| with(&json!({"query": "needle", "mode": mode}), extra);
        for (core, args, kind, want) in [
            (&roomy, a(json!({"k": 3})), "k_limit", None),
            (&tight, a(json!({"k": 100})), "cap", None),
            (&tight, a(json!({"k": 3})), "cap", Some(json!(["k_limit"]))),
            (
                &roomy,
                a(json!({"k": 100, "per_repo_limit": 1})),
                "repo_cap",
                None,
            ),
            (
                &roomy,
                a(json!({"k": 1, "per_repo_limit": 1})),
                "k_limit",
                Some(json!(["repo_cap"])),
            ),
        ] {
            let v = call(core, "alice", &args);
            let e = ok(&v);
            assert_eq!(e["complete"], json!(false), "{v}");
            assert_eq!(e["truncation_reason"]["kind"], kind, "{args}: {v}");
            assert_eq!(also(e), want.as_ref(), "{args}: {v}");
        }
    }
}

/// A page that ends on the caps and has a cursor names the cap alone: the
/// cursor reaches the rows after `k` as well, and clients take any `also`
/// on such a page for a cut the cursor does not cover. `per_repo_limit`,
/// which no cursor lifts, is still named.
#[test]
fn a_cap_page_with_a_cursor_does_not_name_k() {
    let c = default_core(Budgets {
        response_bytes: 900,
        ..Budgets::default()
    });
    for ui in [false, true] {
        for order in ["canonical", "rank"] {
            let a = json!({"query": "needle", "k": 8, "order": order, "mode": "files"});
            let v = call_as(&c, "alice", "search_code", &a, ui);
            let e = ok(&v);
            assert!(rows(e).len() < 8, "{v}");
            assert!(e["cursor"].is_string(), "{v}");
            assert_eq!(e["truncation_reason"]["kind"], "cap", "{v}");
            assert_eq!(also(e), None, "{v}");
            let v = call_as(
                &c,
                "alice",
                "search_code",
                &with(&a, json!({"per_repo_limit": 4})),
                ui,
            );
            let e = ok(&v);
            assert!(e["cursor"].is_string(), "{v}");
            assert_eq!(e["truncation_reason"]["kind"], "cap", "{v}");
            assert_eq!(also(e), Some(&json!(["repo_cap"])), "{v}");
        }
    }
    // The text cap cuts the page the response cap does not.
    let c = default_core(Budgets::default());
    let a = json!({"query": "bulkterm", "k": 9});
    let v = call(&c, "alice", &a);
    let e = ok(&v);
    assert!(rows(e).len() < 9 && e["cursor"].is_string(), "{v}");
    assert_eq!(e["truncation_reason"]["kind"], "cap", "{v}");
    assert_eq!(also(e), None, "{v}");
    let v = call(
        &c,
        "alice",
        &with(&a, json!({"per_repo_limit": 9, "k": 20})),
    );
    let e = ok(&v);
    assert!(rows(e).len() < 9 && e["cursor"].is_string(), "{v}");
    assert_eq!(also(e), Some(&json!(["repo_cap"])), "{v}");
}

/// Hidden equals absent with a budget cut and a `k` cut at once: after
/// alice loses `h/acme/lib`, her answers are those of a server that never
/// had it, at every budget and `k`, in both orders.
#[test]
fn two_cuts_at_once_say_nothing_of_a_hidden_repo() {
    let f = fx();
    let dir = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).unwrap();
    let without: Vec<RepoSpec> = specs()
        .into_iter()
        .filter(|(repo, ..)| *repo != "h/acme/lib")
        .collect();
    let m = make_corpus(&dir.path().join("mirrors"), "searchcur", without);
    let absent = build_index(&m, &dir.path().join("idx"));
    let (mut both, mut matters) = (0, 0);
    for verify in [60u64, 200, 400, 800, 1600] {
        let core = |snap: &Arc<dyn IndexSnapshot>, revoked: bool| {
            let v = vis();
            v.revoked.store(revoked, Ordering::SeqCst);
            Core::with_config(
                Arc::new(StaticSource::new(snap.clone())),
                v,
                Arc::new(ManualClock::fixed()),
                CoreConfig {
                    toolset: Toolset::new(Arm::Default, None).unwrap(),
                    budgets: Budgets {
                        verify_bytes_interactive: verify,
                        ..Budgets::default()
                    }
                    .without_wall_time(),
                    rank: RankConfig {
                        profile: ProfileSetting::Strict,
                        ..RankConfig::default()
                    },
                    ..Default::default()
                },
            )
        };
        let (hidden, gone, open) = (
            core(&f.snap, true),
            core(&absent, true),
            core(&f.snap, false),
        );
        for order in ["canonical", "rank"] {
            for k in 1..=8 {
                let a = json!({"query": "needle", "k": k, "order": order, "refs": ["refs/**"]});
                let answer = |c: &Core| {
                    let mut e = ok(&call(c, "alice", &a)).clone();
                    e["snapshot"] = json!("T");
                    if e.get("cursor").is_some() {
                        e["cursor"] = json!("C");
                    }
                    e
                };
                let e = answer(&hidden);
                assert_eq!(e, answer(&gone), "verify {verify} {a}");
                if e["truncation_reason"]["kind"] == "budget" && also(&e).is_some() {
                    both += 1;
                }
                matters +=
                    usize::from(answer(&open)["truncation_reason"] != e["truncation_reason"]);
            }
        }
    }
    assert!(both > 0, "no answer had both cuts");
    assert!(matters > 0, "the hidden repository never mattered");
}

/// `search_code` on a frozen arm names `kind` alone whatever else cut it
/// (D44 item 2).
#[test]
fn a_frozen_arm_names_one_cut() {
    let c = budget_core(Arm::SearchRanked1, 5_000, ProfileSetting::Strict);
    for (args, kind) in [
        (
            json!({"query": "bulkterm", "k": 2, "mode": "files"}),
            "budget",
        ),
        (
            json!({"query": "bulkterm", "k": 2, "mode": "files", "per_repo_limit": 3}),
            "budget",
        ),
        (
            json!({"query": "needle", "k": 1, "mode": "files", "per_repo_limit": 1}),
            "k_limit",
        ),
    ] {
        let v = call(&c, "alice", &args);
        assert_eq!(ok(&v)["truncation_reason"]["kind"], kind, "{v}");
        assert_eq!(also(ok(&v)), None, "{v}");
    }
}

/// A later page whose earlier rows were revoked holds more rows than `k`
/// though its run did not: under a budget stop that `k` cut is named too.
#[test]
fn a_later_page_cut_by_k_after_a_revocation_names_it() {
    let mut both = 0;
    for verify in (100..1500).step_by(25) {
        let now = ManualClock::fixed().now();
        let rules = |r: &'static [&'static str]| RefSetVisibility::from_rules([("alice", r)], now);
        let v = Arc::new(Revocable {
            revoked: AtomicBool::new(false),
            all: rules(&["h/acme/*"]).unwrap(),
            some: rules(&["h/acme/lib"]).unwrap(),
        });
        let c = core_with(
            Arm::Default,
            Budgets {
                verify_bytes_interactive: verify,
                ..Budgets::default()
            },
            v.clone(),
            Arc::new(ManualClock::fixed()),
            ProfileSetting::Strict,
        );
        // The run of page two may hold 2 + 2 rows; `h/acme/lib` has 4.
        let mut a = json!({"query": "needle", "k": 2, "order": "canonical", "mode": "files"});
        let first = call(&c, "alice", &a);
        let Some(cur) = ok(&first)["cursor"].as_str() else {
            continue;
        };
        a["cursor"] = json!(cur);
        v.revoked.store(true, Ordering::SeqCst);
        let second = call(&c, "alice", &a);
        let e = ok(&second);
        assert_eq!(e["before"], json!(0), "{second}");
        if e["truncation_reason"]["kind"] == "budget" {
            let more = also(e).is_some();
            assert!(!more || rows(e).len() == 2, "{second}");
            both += usize::from(more);
        }
    }
    assert!(both > 0, "no page had both cuts");
}
