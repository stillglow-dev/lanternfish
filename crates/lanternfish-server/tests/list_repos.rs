//! `list_repos` (web UI v2, design `web-ui.md` §15.3): rows, states and
//! notes under a hand-built pending view (the daemon builds it from its
//! store; every entry in it is visible to the target, as the daemon
//! guarantees), filters, paging, hostile ids, refusals, and that a
//! repository's state outside the listed window never reaches the answer.
//! The A-versus-R oracle and the daemon's per-state differentials are in
//! `leak.rs` and `lanternfish-daemon/tests/leak_synced.rs`.

#[path = "support/corpus.rs"]
mod corpus;
#[path = "support/fixture_dir.rs"]
mod fixture_dir;
#[path = "support/repo_copies.rs"]
mod repo_copies;

use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, SystemTime};

use corpus::{Branch, RepoSpec, build_index};
use fixture_dir::fixture_dir;
use lanternfish_server::admission::CancelToken;
use lanternfish_server::clock::{Clock, ManualClock};
use lanternfish_server::core::{Core, CoreConfig};
use lanternfish_server::principal::Principal;
use lanternfish_server::snapshot::{IndexSnapshot, StaticSource};
use lanternfish_server::tools;
use lanternfish_server::visibility::{
    HeldWhy, NotIndexed, PendingRef, PendingView, RefSetVisibility, RepoHeld, RepoStale, StaleWhy,
    Unavailable, Visibility, VisibleView,
};
use repo_copies::{assert_copies_match, make_corpus_copying};
use serde_json::{Value, json};

const TARGET: &str = "target";

/// A 2-segment id whose name holds `@refs/` twice.
const AT2: &str = "h/x@refs/heads/y@refs/tags/z";

fn long_id() -> &'static str {
    static S: OnceLock<String> = OnceLock::new();
    S.get_or_init(|| format!("h/{}", "l".repeat(230)))
}

/// Served repos: `(id, branches, readable refs)`.
fn served() -> Vec<(String, Vec<&'static str>, Vec<&'static str>)> {
    let mut v: Vec<(String, Vec<&str>, Vec<&str>)> = vec![
        ("g/x/y".into(), vec!["main"], vec!["main"]),
        ("h/a/err".into(), vec!["main"], vec!["main"]),
        ("h/a/held".into(), vec!["main"], vec!["main"]),
        ("h/a/hidden".into(), vec!["main"], vec![]),
        ("h/a/nodef".into(), vec!["main", "side"], vec!["side"]),
        ("h/a/ok".into(), vec!["main"], vec!["main"]),
        ("h/a/pend".into(), vec!["main"], vec!["main"]),
        ("h/a/rs".into(), vec!["main"], vec!["main"]),
        ("h/a/stale".into(), vec!["main"], vec!["main"]),
        (AT2.into(), vec!["main"], vec!["main"]),
        (long_id().into(), vec!["main"], vec!["main"]),
    ];
    // 55 repos whose default branch the target cannot read, every fifth
    // with a sync error: more than one `skipped[]` cap's worth.
    for i in 0..55 {
        v.push((format!("h/n/r{i:02}"), vec!["main", "side"], vec!["side"]));
    }
    v
}

/// Repos only the pending view names.
const NEW: &str = "h/b/new";
const UNF: &str = "h/b/unf";
const HELDX: &str = "h/b/heldx";
const GONE: &str = "h/b/gone";
const EMPTY: &str = "h/b/empty";

struct Fx {
    snap: Arc<dyn IndexSnapshot>,
}

/// The repository specs of `served()`, or of the ids `only` names.
fn specs(only: Option<&[&str]>) -> Vec<RepoSpec> {
    served()
        .into_iter()
        .filter(|(id, _, _)| only.is_none_or(|o| o.contains(&id.as_str())))
        .map(|(id, branches, _)| {
            let id: &'static str = Box::leak(id.into_boxed_str());
            let b: Vec<Branch> = branches
                .into_iter()
                .map(|n| (n, vec![("a.txt", format!("{n}\n"))]))
                .collect();
            (id, "main", b)
        })
        .collect()
}

/// Most repositories repeat (all the `h/n/*` ones do), so each distinct
/// one is built once and copied (R41); `copies_match_the_built_corpus`
/// checks the copies.
fn fx() -> &'static Fx {
    static F: OnceLock<Fx> = OnceLock::new();
    F.get_or_init(|| {
        let dir = fixture_dir();
        let m = make_corpus_copying(&dir.join("m"), "lr", specs(None));
        let snap = build_index(&m, &dir.join("idx"));
        Fx { snap }
    })
}

/// The fixture's copied repositories are the ones `make_corpus` builds
/// (R41), on a sample of each shape, the hostile ids included.
#[test]
fn copies_match_the_built_corpus() {
    let long = long_id();
    assert_copies_match(|| {
        specs(Some(&[
            "g/x/y",
            "h/a/ok",
            "h/a/nodef",
            AT2,
            long,
            "h/n/r00",
            "h/n/r01",
        ]))
    });
}

fn t0() -> SystemTime {
    ManualClock::fixed().now()
}

/// The target's view plus the D37 states of the fixture.
#[derive(Debug)]
struct States {
    inner: RefSetVisibility,
    pending: PendingView,
    sync: Vec<String>,
    stale: Vec<String>,
}

impl Visibility for States {
    fn view(&self, p: &Principal, snap: &dyn IndexSnapshot) -> anyhow::Result<VisibleView> {
        let idx = |id: &str| snap.repo_by_id(id).unwrap();
        Ok(self
            .inner
            .view(p, snap)?
            .with_pending(snap, self.pending.clone())
            .with_sync_errors(snap, self.sync.iter().map(|r| (idx(r), t0())).collect())
            .with_stale_repos(
                snap,
                self.stale
                    .iter()
                    .map(|r| {
                        (
                            idx(r),
                            RepoStale {
                                repo: r.clone(),
                                why: StaleWhy::Overdue,
                                checked_at: Some(t0() - Duration::from_secs(9000)),
                            },
                        )
                    })
                    .collect(),
            ))
    }
}

fn pending() -> PendingView {
    let mut refs = BTreeMap::new();
    refs.insert(
        "h/a/pend".to_string(),
        [(
            "refs/heads/next".to_string(),
            PendingRef {
                why: NotIndexed::Indexing,
                default: true,
            },
        )]
        .into_iter()
        .collect(),
    );
    PendingView {
        refs,
        unindexed_repos: BTreeSet::from([NEW.to_string(), UNF.to_string()]),
        unfetched_repos: BTreeSet::from([UNF.to_string()]),
        empty_repos: BTreeSet::from([EMPTY.to_string()]),
        held_repos: [
            (
                "h/a/held".to_string(),
                RepoHeld {
                    why: HeldWhy::Cap,
                    served: true,
                    checked_at: Some(t0()),
                },
            ),
            (
                HELDX.to_string(),
                RepoHeld {
                    why: HeldWhy::NoDefault,
                    served: false,
                    checked_at: None,
                },
            ),
        ]
        .into_iter()
        .collect(),
        unavailable_repos: [(GONE.to_string(), Unavailable::Disabled)]
            .into_iter()
            .collect(),
        // The default of h/a/rs, and a readable non-default ref of
        // h/a/nodef (LOW-3: not this answer's).
        ref_stale: [
            (
                "h/a/rs".to_string(),
                [("refs/heads/main".to_string(), 400u64)]
                    .into_iter()
                    .collect(),
            ),
            (
                "h/a/nodef".to_string(),
                [("refs/heads/side".to_string(), 400u64)]
                    .into_iter()
                    .collect(),
            ),
        ]
        .into_iter()
        .collect(),
        default_moved: [("h/a/pend".to_string(), "refs/heads/next".to_string())]
            .into_iter()
            .collect(),
        lag_bound_s: 30,
        ..PendingView::default()
    }
}

fn core_with(pending: PendingView, sync: &[&str]) -> Core {
    core_cfg(pending, sync, CoreConfig::default())
}

fn core_cfg(pending: PendingView, sync: &[&str], cfg: CoreConfig) -> Core {
    let mut rules: Vec<String> = Vec::new();
    for (id, _, readable) in served() {
        // A rule names its refs after the first `@refs/`, so an id that
        // holds `@refs/` is granted through a glob.
        let rid = id.replace("@refs/", "@ref?/");
        for r in readable {
            rules.push(format!("{rid}@refs/heads/{r}"));
        }
    }
    let r: Vec<&str> = rules.iter().map(String::as_str).collect();
    let mut sync: Vec<String> = sync.iter().map(|s| s.to_string()).collect();
    for i in (0..55).step_by(5) {
        sync.push(format!("h/n/r{i:02}"));
    }
    let vis = States {
        inner: RefSetVisibility::from_rules([(TARGET, &r[..])], t0()).unwrap(),
        pending,
        sync,
        stale: vec!["h/a/stale".into()],
    };
    Core::with_config(
        Arc::new(StaticSource::new(fx().snap.clone())),
        Arc::new(vis),
        Arc::new(ManualClock::fixed()),
        cfg,
    )
}

fn core() -> Core {
    core_with(pending(), &["h/a/err"])
}

fn call(core: &Core, args: Value) -> Value {
    match tools::call(
        core,
        &Principal::user(TARGET),
        "list_repos",
        &args,
        CancelToken::new(),
    ) {
        Ok(o) => json!({"ok": o.structured}),
        Err(e) => e.to_json(),
    }
}

fn ids(v: &Value) -> Vec<String> {
    v["ok"]["results"]["repos"]
        .as_array()
        .unwrap()
        .iter()
        .map(|r| r["repo"].as_str().unwrap().to_string())
        .collect()
}

fn row<'a>(v: &'a Value, id: &str) -> &'a Value {
    v["ok"]["results"]["repos"]
        .as_array()
        .unwrap()
        .iter()
        .find(|r| r["repo"] == id)
        .unwrap_or_else(|| panic!("no row {id}"))
}

fn reasons(r: &Value) -> Vec<String> {
    r["notes"]
        .as_array()
        .unwrap()
        .iter()
        .map(|n| n["reason"].as_str().unwrap().to_string())
        .collect()
}

/// Every readable repository, once, in byte order, with its state and its
/// D37 notes; nothing for the hidden one.
#[test]
fn rows_states_and_notes() {
    let v = call(&core(), json!({"limit": 500}));
    let got = ids(&v);
    let mut want: Vec<String> = served()
        .into_iter()
        .filter(|(_, _, r)| !r.is_empty())
        .map(|(id, _, _)| id)
        .chain([NEW, UNF, HELDX, GONE, EMPTY].map(String::from))
        .collect();
    want.sort();
    assert_eq!(got, want);
    assert!(!got.iter().any(|r| r == "h/a/hidden"));
    let s = |id: &str| row(&v, id)["state"].as_str().unwrap().to_string();
    assert_eq!(s("h/a/ok"), "indexed");
    assert_eq!(row(&v, "h/a/ok")["default_ref"], "refs/heads/main");
    assert_eq!(row(&v, "h/a/ok")["host"], "h");
    assert_eq!(row(&v, "h/a/ok")["notes"], json!([]));
    assert_eq!(s("h/a/nodef"), "no_visible_default");
    assert_eq!(row(&v, "h/a/nodef")["default_ref"], Value::Null);
    assert_eq!(s("h/a/held"), "held");
    assert_eq!(reasons(row(&v, "h/a/held")), ["repo_held"]);
    assert_eq!(s(HELDX), "held");
    assert_eq!(reasons(row(&v, HELDX)), ["repo_held"]);
    assert_eq!(s(GONE), "unavailable");
    assert_eq!(reasons(row(&v, GONE)), ["repo_unavailable"]);
    assert_eq!(s(EMPTY), "empty");
    assert_eq!(s(NEW), "not_indexed");
    assert_eq!(reasons(row(&v, NEW)), ["ref_not_indexed"]);
    assert_eq!(
        row(&v, UNF)["notes"][0]["hint"],
        "known on the code host, not fetched yet; retry later"
    );
    assert_eq!(reasons(row(&v, "h/a/err")), ["sync_error"]);
    assert_eq!(reasons(row(&v, "h/a/stale")), ["index_stale"]);
    assert_eq!(reasons(row(&v, "h/a/rs")), ["ref_stale"]);
    assert_eq!(row(&v, "h/a/rs")["notes"][0]["ref"], "refs/heads/main");
    // A moved default that is not served yet: its own ref_not_indexed.
    assert_eq!(reasons(row(&v, "h/a/pend")), ["ref_not_indexed"]);
    assert_eq!(row(&v, "h/a/pend")["notes"][0]["ref"], "refs/heads/next");
    assert_eq!(row(&v, AT2)["default_ref"], "refs/heads/main");
    // Shortfalls in the window: incomplete, with no cut.
    assert_eq!(v["ok"]["complete"], false);
    assert_eq!(v["ok"]["truncation_reason"], Value::Null);
    assert!(v["ok"]["results"].get("next_after").is_none());
}

/// Filters cut before the page; a state outside the window is in no note,
/// no `skipped[]` entry and does not make the answer incomplete (leak
/// review M1); one inside is.
#[test]
fn states_outside_the_window_never_reach_the_answer() {
    let c = core();
    let v = call(&c, json!({"match": "a/OK"}));
    assert_eq!(ids(&v), ["h/a/ok"]);
    assert_eq!(v["ok"]["complete"], true, "{v}");
    assert_eq!(v["ok"]["skipped"], json!([]), "{v}");
    let v = call(&c, json!({"match": "err"}));
    assert_eq!(ids(&v), ["h/a/err"]);
    assert_eq!(v["ok"]["complete"], false);
    assert_eq!(v["ok"]["skipped"][0]["reason"], "sync_error");
    // Prefix (case-sensitive), host (exact first segment), after.
    assert_eq!(
        ids(&call(&c, json!({"prefix": "h/A"}))),
        Vec::<String>::new()
    );
    assert_eq!(ids(&call(&c, json!({"host": "g"}))), ["g/x/y"]);
    assert_eq!(
        call(&c, json!({"host": "g/x"}))["error"]["code"],
        "invalid_argument"
    );
    let v = call(&c, json!({"host": "g"}));
    assert_eq!(v["ok"]["complete"], true);
    let v = call(&c, json!({"after": "h/b/heldx", "prefix": "h/b/"}));
    assert_eq!(ids(&v), ["h/b/new", "h/b/unf"]);
    // A non-ASCII byte is compared exactly.
    assert_eq!(ids(&call(&c, json!({"match": "Ä"}))), Vec::<String>::new());
}

/// Paging over every row with small pages: every row exactly once, in
/// order; every cursor strictly forward; every page but the last cut.
#[test]
fn paging_loses_nothing_and_moves_forward() {
    let c = core();
    let all = ids(&call(&c, json!({"limit": 500})));
    for limit in [1u64, 2, 7, 20] {
        let mut seen: Vec<String> = Vec::new();
        let mut after: Option<String> = None;
        loop {
            let mut a = json!({"limit": limit});
            if let Some(x) = &after {
                a["after"] = json!(x);
            }
            let v = call(&c, a);
            let page = ids(&v);
            assert!(page.len() as u64 <= limit);
            seen.extend(page.iter().cloned());
            match v["ok"]["results"]["next_after"].as_str() {
                Some(n) => {
                    assert_eq!(Some(n), page.last().map(String::as_str));
                    assert!(after.as_deref().is_none_or(|a| n > a), "backwards");
                    assert_eq!(v["ok"]["complete"], false);
                    assert_eq!(v["ok"]["truncation_reason"]["kind"], "cap");
                    after = Some(n.to_string());
                }
                None => break,
            }
        }
        assert_eq!(seen, all, "limit {limit}");
    }
}

/// Hostile ids at a page boundary (leak review L1): an id with `@refs/`
/// twice and a 232-byte id page cleanly; a 1,024-byte cursor is accepted,
/// 1,025 refused.
#[test]
fn hostile_ids_page_cleanly() {
    let c = core();
    for id in [AT2, long_id()] {
        // A page that ends exactly on the id, then the next one.
        let before = call(&c, json!({"prefix": "h/", "limit": 500}));
        let all = ids(&before);
        let i = all.iter().position(|x| x == id).unwrap();
        let start = if i == 0 {
            None
        } else {
            Some(all[i - 1].clone())
        };
        let mut a = json!({"prefix": "h/", "limit": 1});
        if let Some(s) = &start {
            a["after"] = json!(s);
        }
        let v = call(&c, a);
        assert_eq!(ids(&v), [id]);
        let v2 = call(&c, json!({"prefix": "h/", "limit": 1, "after": id}));
        match all.get(i + 1) {
            Some(next) => {
                assert_eq!(v["ok"]["results"]["next_after"], id);
                assert_eq!(&ids(&v2), std::slice::from_ref(next));
            }
            // The last row: no cursor, and nothing after it.
            None => {
                assert!(v["ok"]["results"].get("next_after").is_none());
                assert_eq!(ids(&v2), Vec::<String>::new());
                assert_eq!(v2["ok"]["complete"], true);
            }
        }
    }
    let ok = call(&c, json!({"after": "z".repeat(1024)}));
    assert_eq!(ids(&ok), Vec::<String>::new());
    let bad = call(&c, json!({"after": "z".repeat(1025)}));
    assert_eq!(bad["error"]["code"], "invalid_argument");
}

#[test]
fn refusals() {
    let c = core();
    for a in [
        json!({"limit": 0}),
        json!({"limit": 501}),
        json!({"host": "a/b"}),
        json!({"host": ""}),
        json!({"match": "a\u{7}"}),
        json!({"prefix": "\n"}),
        json!({"nope": 1}),
    ] {
        let v = call(&c, a.clone());
        assert_eq!(v["error"]["code"], "invalid_argument", "{a}: {v}");
    }
}

/// The text rendering names each row's state and notes, and the cursor.
#[test]
fn concise_text() {
    let o = tools::call(
        &core(),
        &Principal::user(TARGET),
        "list_repos",
        &json!({"prefix": "h/a/", "limit": 3, "response_format": "concise"}),
        CancelToken::new(),
    )
    .unwrap();
    assert!(
        o.text
            .contains("h/a/err indexed default refs/heads/main; sync_error"),
        "{}",
        o.text
    );
    assert!(o.text.contains("next_after: h/a/nodef"), "{}", o.text);
    assert!(!o.text.contains("hidden"), "{}", o.text);
}

/// LOW-3: a row lists the repository and its default branch only, so a
/// stale non-default ref is no note and does not make the answer short;
/// a stale default is (`h/a/rs`, in `rows_states_and_notes`).
#[test]
fn a_stale_ref_the_row_does_not_list_is_no_note() {
    let v = call(&core(), json!({"match": "nodef"}));
    assert_eq!(ids(&v), ["h/a/nodef"]);
    assert_eq!(row(&v, "h/a/nodef")["notes"], json!([]), "{v}");
    assert_eq!(v["ok"]["complete"], true, "{v}");
    assert_eq!(v["ok"]["skipped"], json!([]));
}

/// LOW-2: pages are sized by their real rows, notes included. Under a
/// small response budget every page fits it (the first row always
/// stays), a cut page says so (`cap`, `next_after`), its `skipped[]`
/// names only listed rows, and walking the pages gives every row once.
#[test]
fn pages_fit_the_response_budget() {
    let mut cfg = CoreConfig::default();
    cfg.budgets.response_bytes = 3000;
    let c = core_cfg(pending(), &["h/a/err"], cfg);
    let all = ids(&call(&core(), json!({"limit": 500})));
    let mut seen: Vec<String> = Vec::new();
    let mut after: Option<String> = None;
    let mut pages = 0;
    loop {
        let mut a = json!({"limit": 500});
        if let Some(x) = &after {
            a["after"] = json!(x);
        }
        let v = call(&c, a);
        pages += 1;
        let page = ids(&v);
        assert!(!page.is_empty());
        let bytes = serde_json::to_vec(&v["ok"]["results"]).unwrap().len();
        assert!(page.len() == 1 || bytes <= 3000, "{bytes} bytes: {v}");
        for s in v["ok"]["skipped"].as_array().unwrap() {
            if let Some(r) = s["scope"]["repo"].as_str() {
                assert!(page.iter().any(|x| x == r), "{r} not listed: {v}");
            }
        }
        seen.extend(page.iter().cloned());
        match v["ok"]["results"]["next_after"].as_str() {
            Some(n) => {
                assert_eq!(v["ok"]["truncation_reason"]["kind"], "cap");
                assert_eq!(v["ok"]["complete"], false);
                after = Some(n.to_string());
            }
            None => break,
        }
    }
    assert!(pages > 3, "the budget cut pages: {pages}");
    assert_eq!(seen, all);
}
