//! `list_tree`'s cursor (lane `list-tree-cursor`, web UI roadmap 1.2; the
//! pattern of the search and navigation cursors and of
//! `compare_revisions`).
//!
//! - **Coverage.** Following `results.cursor` from the first page gives,
//!   concatenated, exactly the entries of the one uncut listing, each once
//!   and in order: at every depth, under the entry cap (1,000), under
//!   response caps down to one entry a page, and under the text cap of an
//!   agent transport. Every page carries one snapshot token, `before`
//!   (entries on the earlier pages) on every later page, and
//!   `complete: false` with the cursor hint until the last, which is the
//!   uncut listing's completeness.
//! - **Errors.** Garbage, foreign, expired and snapshot-token cursors are
//!   one `snapshot_expired`; the owner's live cursor with other arguments,
//!   another tool or another lease's snapshot is `invalid_argument`;
//!   argument errors come first.
//! - **Revocation** between pages answers exactly as a fresh call: of the
//!   repo, or of the listed ref (named, or omitted and the default branch)
//!   while the repo stays visible, also exactly as for a principal who
//!   never saw it and, the name aside, as for a ref that never existed.
//! - **Evaluation arms** and the web UI's calls neither list nor accept
//!   nor return a cursor, and answer as before.

#[path = "support/fixture_dir.rs"]
mod fixture_dirs;

#[path = "support/corpus.rs"]
mod corpus;

use std::collections::BTreeSet;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use corpus::{RepoSpec, build_index, make_corpus};
use lanternfish_server::admission::{Budgets, CancelToken};
use lanternfish_server::clock::{Clock, ManualClock};
use lanternfish_server::core::{Core, CoreConfig};
use lanternfish_server::file_tools::{TREE_CAP_HINT, TREE_CURSOR_HINT};
use lanternfish_server::page::PAGE_BYTES;
use lanternfish_server::principal::Principal;
use lanternfish_server::snapshot::{IndexSnapshot, StaticSource};
use lanternfish_server::tools;
use lanternfish_server::toolset::{Arm, Toolset};
use lanternfish_server::visibility::{RefSetVisibility, Visibility, VisibleView};
use serde_json::{Value, json};

const GARBAGE: &str = "lfc1.AAAAAAAAAAAAAAAAAAAAAA";
const TREE: &str = "h/acme/tree";
const OTHER: &str = "h/acme/other";
/// Two branches, `main` (the default) and `dev`: a ref revoked while the
/// repo stays visible.
const REFS: &str = "h/acme/refs";
/// Files in `big/`: over the 1,000-entry cap.
const BIG: usize = 1_150;
/// Files in `long/`: their concise text is over the 48 KiB text cap, their
/// JSON under the default response cap.
const LONG: usize = 420;

fn leak(s: String) -> &'static str {
    Box::leak(s.into_boxed_str())
}

fn long_name(i: usize) -> String {
    format!("long/{i:04}_{}.txt", "n".repeat(120))
}

/// Every file of `h/acme/tree`.
fn tree_files() -> Vec<(&'static str, String)> {
    let mut v: Vec<(&'static str, String)> = Vec::new();
    for i in 0..BIG {
        v.push((leak(format!("big/f{i:04}.txt")), format!("{i}\n")));
    }
    for i in 0..LONG {
        v.push((leak(long_name(i)), "x\n".into()));
    }
    for p in [
        "README.md",
        "src/a.go",
        "src/b/c.go",
        "src/b/d/e.go",
        "src/b/d/f/g.go",
        "src/b/d/f/h/i.go",
        "src/x.go",
        "src/y/z.go",
        "src-other/q.go",
        "src.d/r.go",
    ] {
        v.push((p, format!("package {}\n", p.len())));
    }
    for i in 0..30 {
        v.push((leak(format!("src/m/m{i:02}.go")), "package m\n".into()));
    }
    v
}

fn specs() -> Vec<RepoSpec> {
    let mut other: Vec<(&'static str, String)> = Vec::new();
    for i in 0..40 {
        other.push((leak(format!("d/o{i:02}.txt")), "o\n".into()));
    }
    let branch = |b: &str| -> Vec<(&'static str, String)> {
        (0..40)
            .map(|i| (leak(format!("d/{b}{i:02}.txt")), format!("{b}\n")))
            .collect()
    };
    vec![
        (TREE, "main", vec![("main", tree_files())]),
        (OTHER, "main", vec![("main", other)]),
        (
            REFS,
            "main",
            vec![("main", branch("main")), ("dev", branch("dev"))],
        ),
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
        let m = make_corpus(&dir.path().join("mirrors"), "treecur", specs());
        let snap = build_index(&m, &dir.path().join("idx"));
        Fx { _dir: dir, snap }
    })
}

/// Alice and bob see everything until `revoked`; then alice loses
/// `h/acme/other`.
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
    vis_with(&[TREE])
}

/// As [`vis`], with alice left `some` once revoked; carol sees `some`
/// throughout (a principal for whom the revoked refs never existed).
fn vis_with(some: &[&str]) -> Arc<Revocable> {
    let now = ManualClock::fixed().now();
    let all: &[&str] = &["h/acme/*"];
    Arc::new(Revocable {
        revoked: AtomicBool::new(false),
        all: RefSetVisibility::from_rules([("alice", all), ("bob", all), ("carol", some)], now)
            .unwrap(),
        some: RefSetVisibility::from_rules([("alice", some), ("bob", all), ("carol", some)], now)
            .unwrap(),
    })
}

fn core_with(arm: Arm, budgets: Budgets, v: Arc<Revocable>, clock: Arc<ManualClock>) -> Core {
    Core::with_config(
        Arc::new(StaticSource::new(fx().snap.clone())),
        v,
        clock,
        CoreConfig {
            toolset: Toolset::new(arm, None).unwrap(),
            budgets: budgets.without_wall_time(),
            ..Default::default()
        },
    )
}

fn default_core(budgets: Budgets) -> Core {
    core_with(Arm::Default, budgets, vis(), Arc::new(ManualClock::fixed()))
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
    call_as(core, who, "list_tree", args, false)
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

fn entries(e: &Value) -> Vec<Value> {
    e["results"]["entries"].as_array().unwrap().clone()
}

fn paths(rows: &[Value]) -> Vec<String> {
    rows.iter()
        .map(|r| r["path"].as_str().unwrap().to_string())
        .collect()
}

/// The listing of `dir` at `depth`, from the corpus itself: every file
/// and every directory under `dir`, at most `depth` levels down, by path
/// bytewise.
fn expected(dir: &str, depth: usize) -> Vec<String> {
    let mut all: BTreeSet<String> = BTreeSet::new();
    for (p, _) in tree_files() {
        let parts: Vec<&str> = p.split('/').collect();
        for i in 1..=parts.len() {
            all.insert(parts[..i].join("/"));
        }
    }
    let prefix = if dir.is_empty() {
        String::new()
    } else {
        format!("{dir}/")
    };
    let mut v: Vec<String> = all
        .into_iter()
        .filter(|p| {
            p.strip_prefix(prefix.as_str())
                .is_some_and(|rest| !rest.is_empty() && rest.matches('/').count() < depth)
        })
        .collect();
    v.sort_by(|a, b| a.as_bytes().cmp(b.as_bytes()));
    v
}

/// Follow every cursor from the first page; check each page's envelope
/// and return the concatenated entries and the page count.
fn follow(core: &Core, who: &str, a: &Value) -> (Vec<Value>, usize) {
    let mut out: Vec<Value> = Vec::new();
    let mut args = a.clone();
    let mut token: Option<String> = None;
    for pages in 1.. {
        let v = call(core, who, &args);
        let e = ok(&v);
        let before = e["results"].get("before").and_then(Value::as_u64);
        assert_eq!(
            before,
            (pages > 1).then_some(out.len() as u64),
            "before: {v}"
        );
        let page = entries(e);
        assert!(!page.is_empty(), "progress: {v}");
        out.extend(page.iter().cloned());
        let tok = e["snapshot"].as_str().unwrap().to_string();
        if let Some(t) = &token {
            assert_eq!(&tok, t, "one lease across the pages");
        }
        token = Some(tok);
        let text = v["text"].as_str().unwrap();
        // The text shows the whole page: the next page starts after the
        // last entry an agent read.
        assert!(!text.contains("text truncated"), "{text}");
        if pages > 1 {
            let b = before.unwrap();
            assert!(
                text.contains(&format!(
                    "page: entries {}-{} of the listing",
                    b + 1,
                    b + page.len() as u64
                )),
                "{text}"
            );
        }
        match e["results"].get("cursor").and_then(Value::as_str) {
            Some(cur) => {
                assert!(cur.starts_with("lfc1.") && cur.len() == 27, "{cur}");
                assert!(e.get("cursor").is_none(), "results.cursor only: {v}");
                assert_eq!(e["complete"], json!(false), "{v}");
                assert_eq!(e["truncation_reason"]["kind"], "cap", "{v}");
                assert_eq!(e["truncation_reason"]["hint"], TREE_CURSOR_HINT, "{v}");
                assert!(text.contains(cur), "{v}");
                args["cursor"] = json!(cur);
            }
            None => {
                assert_eq!(e["complete"], json!(true), "{v}");
                assert!(e["truncation_reason"].is_null(), "{v}");
                return (out, pages);
            }
        }
    }
    unreachable!()
}

/// Every directory and depth of the corpus that is worth listing.
fn listings() -> Vec<(&'static str, usize)> {
    let mut v = Vec::new();
    for depth in 1..=3 {
        for dir in ["", "src", "src/b", "big", "long", "src/m"] {
            v.push((dir, depth));
        }
    }
    v
}

#[test]
fn pages_concatenate_to_the_one_uncut_listing() {
    let mut cut_by_entries = false;
    let mut cut_by_text = false;
    for cap in [usize::MAX, 1, 200, 700, 2_048, 16 << 10] {
        let budgets = if cap == usize::MAX {
            Budgets::default()
        } else {
            Budgets {
                response_bytes: cap,
                ..Budgets::default()
            }
        };
        let c = default_core(budgets);
        for (dir, depth) in listings() {
            let a = json!({"repo": TREE, "path": dir, "depth": depth});
            let want = expected(dir, depth);
            let (got, pages) = follow(&c, "alice", &a);
            assert_eq!(paths(&got), want, "{dir:?} depth {depth} cap {cap}");
            if cap == 1 {
                // One entry a page, over the cap, said by `cap`.
                assert_eq!(pages, want.len(), "{dir:?} depth {depth}");
            }
            if cap == usize::MAX && dir == "big" {
                // One page of the client (`page::PAGE_BYTES`) is full
                // before the entry cap of 1,000: its JSON holds fewer.
                assert_eq!(pages, 3, "{dir:?} depth {depth}");
                cut_by_entries = true;
            }
            if cap == usize::MAX && dir == "long" {
                // The page's size: the response size cap would hold it.
                assert!(pages > 1, "{dir:?} depth {depth}");
                cut_by_text = true;
            }
            // Under the default caps a small listing is one page, with the
            // rows of the uncut answer, byte for byte.
            if pages == 1 {
                let v = call(&c, "alice", &a);
                assert_eq!(entries(ok(&v)), got);
            }
        }
    }
    assert!(cut_by_entries && cut_by_text);
    // Rows are the one-page answer's, byte for byte: a listing small
    // enough for one page, paged under a tight cap.
    let a = json!({"repo": TREE, "path": "src", "depth": 3});
    let whole = entries(ok(&call(&default_core(Budgets::default()), "alice", &a)));
    let tight = default_core(Budgets {
        response_bytes: 300,
        ..Budgets::default()
    });
    assert_eq!(follow(&tight, "alice", &a).0, whole);
}

#[test]
fn response_format_and_snapshot_may_change_between_pages() {
    let c = default_core(Budgets {
        response_bytes: 400,
        ..Budgets::default()
    });
    let a = json!({"repo": TREE, "path": "src", "depth": 3});
    let want = expected("src", 3);
    let first = call(&c, "alice", &a);
    let tok = ok(&first)["snapshot"].clone();
    let mut got = paths(&entries(ok(&first)));
    let mut cur = ok(&first)["results"]["cursor"].clone();
    let mut i = 0;
    while cur.is_string() {
        let mut x = with(&a, json!({"cursor": cur}));
        match i % 3 {
            0 => x["response_format"] = json!("detailed"),
            1 => x["snapshot"] = tok.clone(),
            _ => {}
        }
        let v = call(&c, "alice", &x);
        let e = ok(&v);
        assert_eq!(e["snapshot"], tok);
        got.extend(paths(&entries(e)));
        cur = e["results"]["cursor"].clone();
        i += 1;
    }
    assert!(i >= 3, "{i}");
    assert_eq!(got, want);
    // The digest holds the effective depth: absent is 1.
    let one = json!({"repo": TREE, "path": "src/m"});
    let v = call(&c, "alice", &one);
    let cur = ok(&v)["results"]["cursor"].clone();
    let p2 = call(&c, "alice", &with(&one, json!({"depth": 1, "cursor": cur})));
    assert_eq!(ok(&p2)["results"]["before"], json!(entries(ok(&v)).len()));
}

#[test]
fn cursor_errors_are_uniform() {
    let ck = Arc::new(ManualClock::fixed());
    let c = core_with(
        Arm::Default,
        Budgets {
            response_bytes: 400,
            ..Budgets::default()
        },
        vis(),
        ck.clone(),
    );
    let a = json!({"repo": TREE, "path": "src", "depth": 2});
    let first = call(&c, "bob", &a);
    let cur = ok(&first)["results"]["cursor"]
        .as_str()
        .unwrap()
        .to_string();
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
    // A cursor with an invisible or nonexistent repo: the cursor is checked
    // first, so the answer is the garbage cursor's, whatever the repo.
    for repo in ["h/acme/nope", "h/secret/x"] {
        assert_eq!(
            call(
                &c,
                "bob",
                &with(&a, json!({"repo": repo, "cursor": GARBAGE}))
            ),
            garbage
        );
    }
    // Alice's live cursor is garbage to bob, and stays alice's.
    let alice = call(&c, "alice", &a);
    let acur = ok(&alice)["results"]["cursor"].clone();
    assert_eq!(call(&c, "bob", &with(&a, json!({"cursor": acur}))), garbage);
    ok(&call(&c, "alice", &with(&a, json!({"cursor": acur}))));
    // The owner's live cursor with other arguments, or another lease's
    // snapshot: invalid_argument (only its owner reaches this).
    for x in [
        json!({"repo": OTHER}),
        json!({"ref": "main"}),
        json!({"ref": "HEAD"}),
        json!({"path": "src/b"}),
        json!({"path": ""}),
        json!({"depth": 3}),
        json!({"depth": 1}),
        json!({"snapshot": "lfs1.AAAAAAAAAAAAAAAAAAAAAA"}),
    ] {
        let args = with(&with(&a, json!({"cursor": cur})), x.clone());
        assert_eq!(code(&call(&c, "bob", &args)), "invalid_argument", "{x}");
    }
    // Its own snapshot and another response format: fine.
    for x in [
        json!({"response_format": "detailed"}),
        json!({"snapshot": tok}),
    ] {
        let args = with(&with(&a, json!({"cursor": cur})), x.clone());
        let v = call(&c, "bob", &args);
        assert_eq!(ok(&v)["snapshot"], json!(tok), "{x}");
        assert!(ok(&v)["results"]["before"].as_u64().unwrap() > 0, "{x}");
    }
    // Replaying a cursor gives the same page.
    let p2 = call(&c, "bob", &with(&a, json!({"cursor": cur})));
    let p3 = call(&c, "bob", &with(&a, json!({"cursor": cur})));
    assert_eq!(ok(&p2)["results"]["entries"], ok(&p3)["results"]["entries"]);
    // Another tool's use of the cursor: the cursor table binds the tool.
    let sc = call_as(
        &c,
        "bob",
        "search_code",
        &json!({"query": "package", "cursor": cur}),
        false,
    );
    assert_eq!(code(&sc), "invalid_argument", "{sc}");
    // And a search cursor is not a listing's.
    let s = call_as(
        &c,
        "bob",
        "search_code",
        &json!({"query": "package", "k": 1}),
        false,
    );
    let scur = ok(&s)["cursor"].clone();
    assert!(scur.is_string(), "{s}");
    assert_eq!(
        code(&call(&c, "bob", &with(&a, json!({"cursor": scur})))),
        "invalid_argument"
    );
    // Argument errors come before any lease.
    let bad = call(
        &c,
        "bob",
        &json!({"repo": TREE, "depth": 4, "cursor": GARBAGE}),
    );
    assert_eq!(code(&bad), "invalid_argument", "{bad}");
    assert!(bad["text"].as_str().unwrap().contains("depth must be"));
    let bad = call(
        &c,
        "bob",
        &json!({"repo": TREE, "path": "../x", "cursor": GARBAGE}),
    );
    assert_ne!(code(&bad), "snapshot_expired", "{bad}");
    let bad = call(&c, "bob", &json!({"repo": TREE, "cursor": 7}));
    assert_eq!(code(&bad), "invalid_argument", "{bad}");
    // `null` is absent.
    let n = call(&c, "bob", &with(&a, json!({"cursor": null})));
    assert_eq!(entries(ok(&n)), entries(ok(&first)));
    // Expired with its lease: the same as garbage.
    ck.advance(Duration::from_secs(31 * 60));
    assert_eq!(call(&c, "bob", &with(&a, json!({"cursor": cur}))), garbage);
}

#[test]
fn a_revocation_applies_between_pages() {
    let v = vis();
    let c = core_with(
        Arm::Default,
        Budgets {
            response_bytes: 400,
            ..Budgets::default()
        },
        v.clone(),
        Arc::new(ManualClock::fixed()),
    );
    // A listing of the repo alice loses: the next page is the fresh call's
    // refusal, byte for byte, as for a repo that does not exist.
    let a = json!({"repo": OTHER, "path": "d"});
    let first = call(&c, "alice", &a);
    let cur = ok(&first)["results"]["cursor"].clone();
    assert!(cur.is_string(), "{first}");
    // And a listing of the repo alice keeps.
    let b = json!({"repo": TREE, "path": "src/m"});
    let kept = call(&c, "alice", &b);
    let kcur = ok(&kept)["results"]["cursor"].clone();
    assert!(kcur.is_string(), "{kept}");
    v.revoked.store(true, Ordering::SeqCst);
    let next = call(&c, "alice", &with(&a, json!({"cursor": cur})));
    let fresh = call(&c, "alice", &a);
    assert_eq!(code(&fresh), "unknown_repo", "{fresh}");
    assert_eq!(next, fresh);
    let nope = call(&c, "alice", &json!({"repo": "h/acme/nope", "path": "d"}));
    assert_eq!(
        next["err"]["error"]["code"], nope["err"]["error"]["code"],
        "{nope}"
    );
    // The kept listing pages on to its end.
    let mut got = paths(&entries(ok(&kept)));
    let mut cur = kcur;
    while cur.is_string() {
        let p = call(&c, "alice", &with(&b, json!({"cursor": cur})));
        got.extend(paths(&entries(ok(&p))));
        cur = ok(&p)["results"]["cursor"].clone();
    }
    assert_eq!(got, expected("src/m", 1));
}

/// A ref revoked between pages while its repo stays visible: the next page
/// answers exactly as a fresh call, and exactly as for a principal who
/// never saw the ref; with `ref` naming it, also as a ref that never
/// existed (same code and detail, the name aside). Both with the ref
/// named (`dev` revoked) and with `ref` omitted (the default branch,
/// `main`, revoked).
#[test]
fn a_ref_revocation_applies_between_pages() {
    let main = format!("{REFS}@refs/heads/main");
    let dev = format!("{REFS}@refs/heads/dev");
    for (keep, args) in [
        (&main, json!({"repo": REFS, "ref": "dev", "path": "d"})),
        (&dev, json!({"repo": REFS, "path": "d"})),
    ] {
        let v = vis_with(&[TREE, keep.as_str()]);
        let c = core_with(
            Arm::Default,
            Budgets {
                response_bytes: 400,
                ..Budgets::default()
            },
            v.clone(),
            Arc::new(ManualClock::fixed()),
        );
        let first = call(&c, "alice", &args);
        let cur = ok(&first)["results"]["cursor"].clone();
        assert!(cur.is_string(), "{first}");
        v.revoked.store(true, Ordering::SeqCst);
        let next = call(&c, "alice", &with(&args, json!({"cursor": cur})));
        let fresh = call(&c, "alice", &args);
        assert!(fresh.get("err").is_some(), "{args}: {fresh}");
        assert_eq!(next, fresh, "{args}");
        let never = call(&c, "carol", &args);
        assert_eq!(next, never, "{args}");
        // The repo itself stays visible: its kept ref still lists.
        let kept = keep.rsplit('/').next().unwrap();
        let other = call(
            &c,
            "alice",
            &json!({"repo": REFS, "ref": kept, "path": "d"}),
        );
        assert!(other.get("ok").is_some(), "{other}");
        // A ref that never existed: the same error, the name aside (an
        // omitted ref is named `HEAD`).
        let name = args["ref"].as_str().unwrap_or("HEAD");
        let nope = call(&c, "alice", &with(&args, json!({"ref": "nope"})));
        assert_eq!(code(&next), "unknown_ref", "{next}");
        assert_eq!(code(&nope), "unknown_ref", "{nope}");
        let detail = |v: &Value| v["err"]["error"]["detail"].as_str().unwrap().to_string();
        assert_eq!(
            detail(&next).replace(&format!("\"{name}\""), "\"nope\""),
            detail(&nope),
            "{next} {nope}"
        );
        assert_eq!(next["err"]["error"]["hint"], nope["err"]["error"]["hint"]);
        assert_eq!(
            next["text"]
                .as_str()
                .unwrap()
                .replace(&format!("\\\"{name}\\\""), "\\\"nope\\\""),
            nope["text"].as_str().unwrap(),
            "{next} {nope}"
        );
    }
}

#[test]
fn evaluation_arms_and_the_ui_neither_offer_nor_accept_a_cursor() {
    let def = default_core(Budgets::default());
    assert!(
        def.toolset()
            .instructions()
            .contains("list_tree answer has results.cursor")
    );
    let d = def
        .toolset()
        .definitions()
        .into_iter()
        .find(|d| d["name"] == "list_tree")
        .unwrap();
    assert!(d["inputSchema"]["properties"].get("cursor").is_some());
    let big = json!({"repo": TREE, "path": "big"});
    let long = json!({"repo": TREE, "path": "long"});
    // The web UI's calls on the default arm: no cursor yet (`web/view.rs`
    // refuses unknown fields; TODO(web) in tools.rs).
    let ui_def = call_as(&def, "alice", "list_tree", &big, true);
    for arm in [Arm::Search, Arm::SearchRanked1] {
        let c = core_with(
            arm,
            Budgets::default(),
            vis(),
            Arc::new(ManualClock::fixed()),
        );
        for d in c.toolset().definitions() {
            if d["name"] == "list_tree" {
                assert!(
                    d["inputSchema"]["properties"].get("cursor").is_none(),
                    "{arm:?} {d}"
                );
            }
        }
        assert!(
            !c.toolset()
                .instructions()
                .contains("list_tree answer has results.cursor"),
            "{arm:?}"
        );
        for ui in [false, true] {
            // A capped listing says what it said before, with no cursor.
            let v = call_as(&c, "alice", "list_tree", &big, ui);
            let e = ok(&v);
            assert!(
                e["results"].get("cursor").is_none() && e["results"].get("before").is_none(),
                "{v}"
            );
            assert_eq!(e["complete"], json!(false));
            assert_eq!(e["truncation_reason"]["kind"], "cap");
            assert_eq!(e["truncation_reason"]["hint"], TREE_CAP_HINT);
            assert!(!v["text"].as_str().unwrap().contains("cursor"), "{v}");
            let l = call_as(&c, "alice", "list_tree", &long, ui);
            if !ui && !arm.is_frozen() {
                // A live arm's agent gets the entries that fit one page of
                // its client (`page::PAGE_BYTES`), the first of the
                // listing, and the same words; the text is whole.
                let n = entries(e).len();
                assert!((100..1_000).contains(&n), "{arm:?}: {n}");
                assert_eq!(entries(e), entries(ok(&ui_def))[..n]);
                assert!(v["text"].as_str().unwrap().len() <= PAGE_BYTES);
                assert_eq!(ok(&l)["complete"], json!(false), "{l}");
                assert_eq!(ok(&l)["truncation_reason"]["hint"], TREE_CAP_HINT);
                assert!(entries(ok(&l)).len() < LONG);
                assert!(!l["text"].as_str().unwrap().contains("text truncated"));
                continue;
            }
            assert_eq!(entries(e).len(), 1_000);
            // The same answer as the UI's call on the default arm, token
            // aside.
            let mut x = e.clone();
            x["snapshot"] = ok(&ui_def)["snapshot"].clone();
            assert_eq!(&x, ok(&ui_def), "{arm:?} ui={ui}");
            // Over the text cap the text is cut as before, not paged.
            assert_eq!(ok(&l)["complete"], json!(true), "{l}");
            assert_eq!(entries(ok(&l)).len(), LONG);
            assert!(l["text"].as_str().unwrap().contains("text truncated"));
        }
        // A cursor argument is the unknown field it always was, on the
        // agent transport and on the UI's.
        for ui in [false, true] {
            for cur in [json!(GARBAGE), json!("x"), json!(null)] {
                let r = call_as(
                    &c,
                    "alice",
                    "list_tree",
                    &with(&big, json!({"cursor": cur})),
                    ui,
                );
                assert_eq!(code(&r), "invalid_argument", "{r}");
                assert!(
                    r["err"]["error"]["detail"]
                        .as_str()
                        .unwrap()
                        .starts_with("unknown field `cursor`"),
                    "{r}"
                );
            }
        }
    }
    let r = call_as(
        &def,
        "alice",
        "list_tree",
        &with(&big, json!({"cursor": GARBAGE})),
        true,
    );
    assert!(
        r["err"]["error"]["detail"]
            .as_str()
            .unwrap()
            .starts_with("unknown field `cursor`"),
        "{r}"
    );
}

/// Without a cursor argument and with nothing cut, the default arm's
/// answer has neither `cursor` nor `before`: an answer that is not paged
/// is the answer it was.
#[test]
fn an_answer_that_is_not_cut_has_no_cursor() {
    let c = default_core(Budgets::default());
    let v = call(
        &c,
        "alice",
        &json!({"repo": TREE, "path": "src", "depth": 3}),
    );
    let e = ok(&v);
    assert_eq!(e["complete"], json!(true));
    assert!(e["results"].get("cursor").is_none(), "{v}");
    assert!(e["results"].get("before").is_none(), "{v}");
    assert!(!v["text"].as_str().unwrap().contains("cursor"), "{v}");
    let search = core_with(
        Arm::Search,
        Budgets::default(),
        vis(),
        Arc::new(ManualClock::fixed()),
    );
    let w = call(
        &search,
        "alice",
        &json!({"repo": TREE, "path": "src", "depth": 3}),
    );
    let mut x = ok(&w).clone();
    x["snapshot"] = e["snapshot"].clone();
    assert_eq!(&x, e);
    assert_eq!(
        w["text"].as_str().unwrap().replace(
            ok(&w)["snapshot"].as_str().unwrap(),
            e["snapshot"].as_str().unwrap()
        ),
        v["text"].as_str().unwrap()
    );
}
