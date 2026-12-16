//! The browse pages over every D37 state (web UI v2, design `web-ui.md`
//! §15.3, §15.4): `/repos` rows and `/tree` pages for a repository held,
//! unavailable, empty, not indexed, not fetched, with a sync error, index
//! stale, ref stale, a pending default and an unreadable default, under a
//! hand-built pending view (the daemon builds it from its store; every
//! entry is visible to the target). The browser stand runs in static mode
//! (no pending view), so these renderings are checked here only. Also: a
//! hostile repository id in a state is escaped, paging is calm unless
//! something is short, and the UI's tools work on a non-default arm.

#[path = "support/corpus.rs"]
mod corpus;
#[path = "support/repo_copies.rs"]
mod repo_copies;
#[path = "support/web.rs"]
mod web;

use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, SystemTime};

use corpus::{Branch, RepoSpec, build_index};
use lanternfish_server::admission::CancelToken;
use lanternfish_server::clock::{Clock, ManualClock};
use lanternfish_server::core::{Core, CoreConfig};
use lanternfish_server::principal::Principal;
use lanternfish_server::snapshot::{IndexSnapshot, StaticSource};
use lanternfish_server::tools;
use lanternfish_server::toolset::{Arm, Toolset};
use lanternfish_server::visibility::{
    HeldWhy, NotIndexed, PendingRef, PendingView, RefSetVisibility, RepoHeld, RepoStale, StaleWhy,
    Unavailable, Visibility, VisibleView,
};
use repo_copies::{assert_copies_match, make_corpus_copying};
use serde_json::json;
use web::*;

/// A served id with markup characters, in a sync-error state.
const HOSTILE: &str = "h/<b>\"x'&y";

/// Served repos `(id, branches, readable branches)`; `p/rNNN` pad the list
/// past one page.
fn served() -> Vec<(String, Vec<&'static str>, Vec<&'static str>)> {
    let mut v: Vec<(String, Vec<&str>, Vec<&str>)> = vec![
        ("h/a/err".into(), vec!["main"], vec!["main"]),
        ("h/a/held".into(), vec!["main"], vec!["main"]),
        ("h/a/nodef".into(), vec!["main", "side"], vec!["side"]),
        ("h/a/ok".into(), vec!["main"], vec!["main"]),
        ("h/a/pend".into(), vec!["main"], vec!["main"]),
        ("h/a/rs".into(), vec!["main"], vec!["main"]),
        ("h/a/stale".into(), vec!["main"], vec!["main"]),
        (HOSTILE.into(), vec!["main"], vec!["main"]),
    ];
    for i in 0..105 {
        v.push((format!("p/r{i:03}"), vec!["main"], vec!["main"]));
    }
    v
}

const NEW: &str = "h/b/new";
const UNF: &str = "h/b/unf";
const HELDX: &str = "h/b/heldx";
const GONE: &str = "h/b/gone";
const EMPTY: &str = "h/b/empty";

/// The repository specs of `served()`, or of the ids `only` names.
fn specs(only: Option<&[&str]>) -> Vec<RepoSpec> {
    served()
        .into_iter()
        .filter(|(id, _, _)| only.is_none_or(|o| o.contains(&id.as_str())))
        .map(|(id, branches, _)| {
            let id: &'static str = Box::leak(id.into_boxed_str());
            let b: Vec<Branch> = branches
                .into_iter()
                .map(|n| {
                    (
                        n,
                        vec![
                            ("a.txt", format!("{n}\n")),
                            ("src/b.txt", "b\n".to_string()),
                        ],
                    )
                })
                .collect();
            (id, "main", b)
        })
        .collect()
}

/// Every repository but `h/a/nodef` has the same content, so each
/// distinct one is built once and copied (R41);
/// `copies_match_the_built_corpus` checks the copies.
fn snap() -> &'static Arc<dyn IndexSnapshot> {
    static F: OnceLock<Arc<dyn IndexSnapshot>> = OnceLock::new();
    F.get_or_init(|| {
        let dir = web::fixture_dir();
        let m = make_corpus_copying(&dir.join("m"), "ws", specs(None));
        build_index(&m, &dir.join("idx"))
    })
}

/// The fixture's copied repositories are the ones `make_corpus` builds
/// (R41), on a sample of each shape, the hostile id included.
#[test]
fn copies_match_the_built_corpus() {
    assert_copies_match(|| specs(Some(&["h/a/ok", "h/a/nodef", HOSTILE, "p/r000", "p/r001"])));
}

fn t0() -> SystemTime {
    ManualClock::fixed().now()
}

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
    let held = |served| RepoHeld {
        why: HeldWhy::Cap,
        served,
        checked_at: Some(t0()),
    };
    PendingView {
        refs: [(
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
        )]
        .into_iter()
        .collect(),
        unindexed_repos: BTreeSet::from([NEW.to_string(), UNF.to_string()]),
        unfetched_repos: BTreeSet::from([UNF.to_string()]),
        empty_repos: BTreeSet::from([EMPTY.to_string()]),
        held_repos: [
            ("h/a/held".to_string(), held(true)),
            (HELDX.to_string(), held(false)),
        ]
        .into_iter()
        .collect(),
        unavailable_repos: [(GONE.to_string(), Unavailable::Disabled)]
            .into_iter()
            .collect(),
        ref_stale: [(
            "h/a/rs".to_string(),
            [("refs/heads/main".to_string(), 400u64)]
                .into_iter()
                .collect::<BTreeMap<_, _>>(),
        )]
        .into_iter()
        .collect(),
        default_moved: [("h/a/pend".to_string(), "refs/heads/next".to_string())]
            .into_iter()
            .collect(),
        lag_bound_s: 30,
        // R117: two refs of a held repo cannot be named.
        unnameable_refs: [("h/a/held".to_string(), 2)].into_iter().collect(),
        ..PendingView::default()
    }
}

fn core_arm(arm: Arm) -> Core {
    let mut rules: Vec<String> = Vec::new();
    for (id, _, readable) in served() {
        for r in readable {
            rules.push(format!("{id}@refs/heads/{r}"));
        }
    }
    let r: Vec<&str> = rules.iter().map(String::as_str).collect();
    let vis = States {
        inner: RefSetVisibility::from_rules([("alice", &r[..])], t0()).unwrap(),
        pending: pending(),
        sync: vec!["h/a/err".into(), HOSTILE.into()],
        stale: vec!["h/a/stale".into()],
    };
    Core::with_config(
        Arc::new(StaticSource::new(snap().clone())),
        Arc::new(vis),
        Arc::new(ManualClock::fixed()),
        CoreConfig {
            toolset: Toolset::new(arm, None).unwrap(),
            ..CoreConfig::default()
        },
    )
}

/// The `<tr class="r">` of `/repos` naming `id` (escaped as the page has
/// it), up to its end.
fn row_of<'a>(t: &'a str, id_html: &str) -> &'a str {
    let want = format!(">{id_html}</");
    t.match_indices("<tr class=\"r\"")
        .map(|(i, _)| {
            let end = i + t[i..].find("</tr>").unwrap();
            &t[i..end]
        })
        .find(|r| r.contains(&want))
        .unwrap_or_else(|| panic!("no row {id_html}"))
}

#[test]
fn repos_rows_name_each_state() {
    let s = serve(core_arm(Arm::Default), tokens(), None, |_| {});
    let a = s.sign_in(ALICE);
    let t = s.get("/repos?host=h", Some(&a), &[]).text();
    // Healthy: nothing in the state column, no mark.
    let ok = row_of(&t, "h/a/ok");
    assert!(ok.contains("<td class=\"state\"></td>"), "{ok}");
    assert!(!ok.contains("attn"));
    for (id, words, code) in [
        ("h/a/err", "fetch from the code host failing", "sync_error"),
        ("h/a/held", "held by lanternfish", "repo_held"),
        (HELDX, "held by lanternfish", "repo_held"),
        (GONE, "unavailable on the code host", "repo_unavailable"),
        (EMPTY, "no branches or tags on the code host", "empty"),
        (NEW, "not indexed yet", "ref_not_indexed"),
        (UNF, "not indexed yet", "ref_not_indexed"),
        ("h/a/stale", "may be behind the code host", "index_stale"),
        (
            "h/a/rs",
            "behind the commit lanternfish fetched",
            "ref_stale",
        ),
        ("h/a/pend", "not indexed yet", "ref_not_indexed"),
        (
            "h/a/nodef",
            "default branch not readable",
            "no_visible_default",
        ),
    ] {
        let r = row_of(&t, id);
        assert!(r.contains("<td class=\"attn\">"), "{id}: marked: {r}");
        assert!(r.contains(words), "{id}: {r}");
        assert!(r.contains(&format!("<code>{code}</code>")), "{id}: {r}");
    }
    // The ref a note is about, by its short name; a hint is shown.
    assert!(row_of(&t, "h/a/pend").contains(" (next)"));
    assert!(row_of(&t, UNF).contains("not fetched yet"));
    // Only served content links.
    for id in [GONE, EMPTY, NEW, UNF, HELDX] {
        assert!(
            row_of(&t, id).contains("<span class=\"repo nolink\">"),
            "{id}"
        );
    }
    // States in the window make the page incomplete, open and amber.
    assert!(t.contains("<details class=\"honesty\" open>"), "{t}");
}

#[test]
fn a_hostile_id_in_a_state_is_escaped() {
    let s = serve(core_arm(Arm::Default), tokens(), None, |_| {});
    let a = s.sign_in(ALICE);
    let esc = "h/&lt;b&gt;&quot;x&#39;&amp;y";
    for u in ["/repos?host=h", &format!("/tree?repo={}", enc(HOSTILE))] {
        let t = s.get(u, Some(&a), &[]).text();
        assert!(t.contains(esc), "{u}: {t}");
        assert!(!t.contains("<b>\"x"), "{u}: raw markup");
        for x in urls(&t) {
            assert!(same_origin(&x), "{u}: {x}");
        }
    }
    let t = s.get("/repos?host=h", Some(&a), &[]).text();
    assert!(row_of(&t, esc).contains("<code>sync_error</code>"));
}

#[test]
fn tree_pages_name_each_state() {
    let s = serve(core_arm(Arm::Default), tokens(), None, |_| {});
    let a = s.sign_in(ALICE);
    let tree = |id: &str| s.get(&format!("/tree?repo={}", enc(id)), Some(&a), &[]);
    // Served with a state: the listing, with the panel open naming it.
    for (id, code) in [
        ("h/a/err", "sync_error"),
        ("h/a/held", "repo_held"),
        ("h/a/stale", "index_stale"),
        ("h/a/rs", "ref_stale"),
    ] {
        let r = tree(id);
        assert_eq!(r.status, 200, "{id}");
        let t = r.text();
        assert!(t.contains("<details class=\"honesty\" open>"), "{id}: {t}");
        assert!(t.contains(code), "{id}: {t}");
    }
    // R117: the ref list's count of refs that cannot be named, in words,
    // with its code; never a name.
    let t = tree("h/a/held").text();
    assert!(
        t.contains("branches or tags that cannot be named (refs_unnameable)"),
        "{t}"
    );
    assert!(t.contains("2 branches or tags"), "{t}");
    let t = tree("h/a/ok").text();
    assert!(!t.contains("refs_unnameable"), "{t}");
    assert!(t.contains("<details class=\"honesty\"><summary><span class=\"ok\">"));
    // Not served: the tool's error, in words, with its state sentence.
    for (id, code) in [
        (GONE, "unknown_repo"),
        (NEW, "ref_not_indexed"),
        (UNF, "ref_not_indexed"),
        (HELDX, "ref_not_indexed"),
        (EMPTY, "unknown_repo"),
    ] {
        let t = tree(id).text();
        assert!(
            t.contains(&format!("error code <code>{code}</code>")),
            "{id}: {t}"
        );
        assert!(
            t.contains("<section class=\"error\" role=\"alert\">"),
            "{id}"
        );
    }
    assert!(tree(GONE).text().contains("is unavailable"));
    assert!(tree(UNF).text().contains("not fetched yet"));
    // A pending default: the readable refs to choose from.
    let t = tree("h/a/pend").text();
    assert!(t.contains("error code <code>ref_not_indexed</code>"), "{t}");
    assert!(t.contains("Readable branches and tags"), "{t}");
    // An unreadable default: the readable refs.
    let t = tree("h/a/nodef").text();
    assert!(t.contains("Readable branches and tags"), "{t}");
    assert!(t.contains("/tree?repo=h%2Fa%2Fnodef&amp;ref=refs%2Fheads%2Fside"));
}

/// Paging alone is calm; a real shortfall on a page that also has Next is
/// amber and open, with the Next link still there.
#[test]
fn paging_is_calm_unless_something_is_short() {
    let s = serve(core_arm(Arm::Default), tokens(), None, |_| {});
    let a = s.sign_in(ALICE);
    // p/ only: 105 healthy repos, two pages.
    let t = s.get("/repos?host=p", Some(&a), &[]).text();
    assert!(t.contains("<details class=\"honesty\"><summary><span class=\"ok\"><strong>Complete</strong></span> · Showing 100 repositories · more on the next page</summary>"), "{t}");
    assert_eq!(t.matches(">Next page</a>").count(), 2);
    // Everything: the h/ states fall on the first page with a Next link.
    let t = s.get("/repos", Some(&a), &[]).text();
    assert!(t.contains(">Next page</a>"));
    assert!(t.contains("<details class=\"honesty\" open><summary><span class=\"warn\" role=\"status\"><strong>Incomplete: "), "{t}");
    assert!(
        !t.contains("Incomplete: cap"),
        "the cut is not the shortfall named"
    );
}

/// LOW-1: the UI's pages call their tools whatever the agent-facing arm;
/// the arm still limits what agents are offered.
#[test]
fn browse_works_on_a_non_default_arm() {
    let core = core_arm(Arm::Search);
    let agent = tools::call(
        &core,
        &Principal::user("alice"),
        "list_repos",
        &json!({}),
        CancelToken::new(),
    );
    assert_eq!(
        agent.err().map(|e| e.code),
        Some(lanternfish_server::error::ErrorCode::UnknownTool)
    );
    let s = serve(core, tokens(), None, |_| {});
    let a = s.sign_in(ALICE);
    for u in [
        "/repos",
        "/tree?repo=h%2Fa%2Fok",
        "/file?repo=h%2Fa%2Fok&path=a.txt",
        "/search?q=main&repo=h%2Fa%2Fok",
    ] {
        let r = s.get(u, Some(&a), &[]);
        assert_eq!(r.status, 200, "{u}: {}", r.text());
        assert!(!r.text().contains("unknown_tool"), "{u}");
    }
}
