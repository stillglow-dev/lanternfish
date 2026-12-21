//! A paged history search (`search_code` with `type:commit`) whose page
//! reads nothing before its deadline: no repository enumerated, no commit
//! walked. Its cursor would resume exactly where the page began, so under
//! `on_incomplete: "error"` an agent following cursors could page forever
//! without being answered or refused. Such a page continues nothing: error
//! mode refuses it (`incomplete: budget`, with the narrowing hint), while
//! disclose mode answers it as before, with a cursor whose chain still
//! returns every row. A page that makes any progress is still answered.
//!
//! The deadline is `CancelToken::deadline_after_checks(0)`: the first
//! check of the page sees it.

#[path = "support/fixture_dir.rs"]
mod fixture_dirs;

use std::process::Stdio;
use std::sync::{Arc, OnceLock};

use lanternfish_core::fixtures::history::{self as hfx, Hidden, HistoryFixture};
use lanternfish_core::git::hardened_git;
use lanternfish_core::{Engine, HashAlgo, Manifest, RefEntry, RepoEntry};
use lanternfish_index::SpikeEngine;
use lanternfish_server::admission::CancelToken;
use lanternfish_server::clock::{Clock, ManualClock};
use lanternfish_server::core::{Core, CoreConfig};
use lanternfish_server::principal::Principal;
use lanternfish_server::snapshot::{IndexSnapshot, SpikeSnapshot, StaticSource};
use lanternfish_server::tools;
use lanternfish_server::toolset::Toolset;
use lanternfish_server::visibility::RefSetVisibility;
use serde_json::{Value, json};

const REPO: &str = "fixtures/history";
const COPY: &str = "fixtures/history-copy";

struct World {
    _dir: tempfile::TempDir,
    fx: HistoryFixture,
}

fn world() -> &'static World {
    static W: OnceLock<World> = OnceLock::new();
    W.get_or_init(|| {
        let dir = fixture_dirs::static_tempdir();
        let fx = hfx::build(&dir.path().join("repo"), HashAlgo::Sha1, Hidden::Base).unwrap();
        World { _dir: dir, fx }
    })
}

/// An index of `repos`, each the fixture's `main` (one shared mirror).
fn snapshot(repos: &[&str]) -> (tempfile::TempDir, Arc<dyn IndexSnapshot>) {
    let fx = &world().fx;
    let tree = |c: &str| {
        let out = hardened_git()
            .arg("--git-dir")
            .arg(&fx.git_dir)
            .args(["rev-parse", &format!("{c}^{{tree}}")])
            .stderr(Stdio::null())
            .output()
            .unwrap();
        assert!(out.status.success());
        String::from_utf8(out.stdout).unwrap().trim().to_owned()
    };
    let refs = vec![RefEntry {
        name: "refs/heads/main".into(),
        commit: fx.main.clone(),
        root_tree: tree(&fx.main),
    }];
    let m = Manifest {
        format_version: lanternfish_core::manifest::MANIFEST_FORMAT_VERSION,
        tier: "fixtures".into(),
        repos: repos
            .iter()
            .map(|id| RepoEntry {
                repo_id: (*id).into(),
                host: "fixtures.local".into(),
                clone_url: String::new(),
                mirror_path: fx.git_dir.clone(),
                hash_algo: HashAlgo::Sha1,
                default_branch: "refs/heads/main".into(),
                refs: refs.clone(),
            })
            .collect(),
    };
    m.validate().unwrap();
    let dir = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).unwrap();
    let idx = dir.path().join("index");
    std::fs::create_dir_all(&idx).unwrap();
    SpikeEngine::legacy_d2().index(&m, &idx).unwrap();
    let snap: Arc<dyn IndexSnapshot> = Arc::new(SpikeSnapshot::open(&m, &idx, 1).unwrap());
    (dir, snap)
}

/// Alice sees both repositories; bob only the first.
fn core(snap: &Arc<dyn IndexSnapshot>) -> Core {
    let clock = Arc::new(ManualClock::fixed());
    let rules = RefSetVisibility::from_rules(
        [
            ("alice", &["fixtures/*"][..]),
            ("bob", &["fixtures/history@refs/heads/main"][..]),
        ],
        clock.now(),
    )
    .unwrap();
    Core::with_config(
        Arc::new(StaticSource::new(snap.clone())),
        Arc::new(rules),
        clock,
        CoreConfig {
            toolset: Toolset::default().with_history(true).unwrap(),
            ..Default::default()
        },
    )
}

fn page(core: &Core, who: &str, args: &Value, cancel: CancelToken) -> Value {
    match tools::call(core, &Principal::user(who), "search_code", args, cancel) {
        Ok(o) => json!({"ok": o.structured}),
        Err(e) => json!({"err": e.to_json()}),
    }
}

fn ok(v: &Value) -> &Value {
    assert!(v.get("ok").is_some(), "expected an answer, got {v}");
    &v["ok"]
}

fn query(k: u64) -> Value {
    json!({"query":"type:commit","syntax":"zoekt","k":k})
}

fn strict(args: &Value) -> Value {
    let mut a = args.clone();
    a["on_incomplete"] = json!("error");
    a
}

fn resume(args: &Value, from: &Value) -> Value {
    let mut a = args.clone();
    a["cursor"] = ok(from)["cursor"].clone();
    assert!(a["cursor"].is_string(), "{from}");
    a
}

fn rows_of(p: &Value) -> Vec<(String, String)> {
    ok(p)["results"]
        .as_array()
        .unwrap()
        .iter()
        .map(|r| {
            (
                r["repo"].as_str().unwrap().to_owned(),
                r["commit"].as_str().unwrap().to_owned(),
            )
        })
        .collect()
}

/// Every row of `from` and of the chain its cursor starts, unhurried.
fn chain_rows(core: &Core, who: &str, args: &Value, from: &Value) -> Vec<(String, String)> {
    let mut rows = rows_of(from);
    let mut p = from.clone();
    for _ in 0..200 {
        if !ok(&p)["cursor"].is_string() {
            return rows;
        }
        p = page(core, who, &resume(args, &p), CancelToken::new());
        rows.extend(rows_of(&p));
    }
    panic!("no progress")
}

/// The `budget` entries a page or a refusal names, by repository.
fn budget_repos(skipped: &Value) -> Vec<&str> {
    let mut out: Vec<&str> = skipped
        .as_array()
        .unwrap()
        .iter()
        .filter(|s| s["reason"] == "budget")
        .map(|s| s["scope"]["repo"].as_str().unwrap())
        .collect();
    out.sort();
    out.dedup();
    out
}

fn assert_refused(p: &Value, repos: &[&str]) {
    let e = &p["err"]["error"];
    assert_eq!(e["code"], "incomplete", "{p}");
    assert!(
        e["detail"]
            .as_str()
            .unwrap()
            .starts_with("incomplete: budget;"),
        "{p}"
    );
    assert_eq!(budget_repos(&e["skipped"]), repos, "{p}");
    assert!(
        e.get("cursor").is_none() && e.get("results").is_none(),
        "{p}"
    );
}

/// A page cut before it read anything: answered in disclose mode (the
/// budget cut, no row, every repository continued, a cursor), refused in
/// error mode, on the first page and on a resumed one.
#[test]
fn a_page_that_advances_nothing_is_refused_in_error_mode() {
    let (_d, snap) = snapshot(&[REPO, COPY]);
    let core = core(&snap);
    let q = query(7);
    let want = chain_rows(
        &core,
        "alice",
        &q,
        &page(&core, "alice", &q, CancelToken::new()),
    );
    assert!(want.len() > 14, "{}", want.len());

    // First page.
    let first = page(&core, "alice", &q, CancelToken::deadline_after_checks(0));
    let env = ok(&first);
    assert_eq!(env["complete"], false, "{first}");
    assert_eq!(env["truncation_reason"]["kind"], "budget", "{first}");
    assert_eq!(rows_of(&first), []);
    assert_eq!(budget_repos(&env["skipped"]), [REPO, COPY], "{first}");
    assert_eq!(chain_rows(&core, "alice", &q, &first), want);
    let refused = page(
        &core,
        "alice",
        &strict(&q),
        CancelToken::deadline_after_checks(0),
    );
    assert_refused(&refused, &[REPO, COPY]);

    // A resumed page: one page in (the first repository enumerated), then
    // a page that enumerates and walks nothing.
    let start = page(&core, "alice", &q, CancelToken::deadline_after_checks(1));
    let stalled = page(
        &core,
        "alice",
        &resume(&q, &start),
        CancelToken::deadline_after_checks(0),
    );
    assert_eq!(rows_of(&stalled), []);
    assert_eq!(ok(&stalled)["truncation_reason"]["kind"], "budget");
    assert_eq!(chain_rows(&core, "alice", &q, &stalled), want);
    let start = page(
        &core,
        "alice",
        &strict(&q),
        CancelToken::deadline_after_checks(1),
    );
    let refused = page(
        &core,
        "alice",
        &resume(&strict(&q), &start),
        CancelToken::deadline_after_checks(0),
    );
    assert_refused(&refused, &[REPO, COPY]);
}

/// Positive controls: a page that enumerated one repository, and a resumed
/// page that enumerated the other, are answered in error mode, and the
/// error-mode chain returns every row.
#[test]
fn a_page_that_advances_is_still_answered_in_error_mode() {
    let (_d, snap) = snapshot(&[REPO, COPY]);
    let core = core(&snap);
    let q = strict(&query(7));
    let want = chain_rows(
        &core,
        "alice",
        &q,
        &page(&core, "alice", &q, CancelToken::new()),
    );
    let first = page(&core, "alice", &q, CancelToken::deadline_after_checks(1));
    assert_eq!(ok(&first)["truncation_reason"]["kind"], "budget", "{first}");
    let second = page(
        &core,
        "alice",
        &resume(&q, &first),
        CancelToken::deadline_after_checks(1),
    );
    assert_eq!(
        ok(&second)["truncation_reason"]["kind"],
        "budget",
        "{second}"
    );
    assert_eq!(chain_rows(&core, "alice", &q, &second), want);
}

/// Replace the snapshot and cursor handles by first-appearance names.
fn normalize(mut v: Value) -> Value {
    let mut s = v.to_string();
    for t in [&v["ok"]["snapshot"], &v["ok"]["cursor"]] {
        if let Some(t) = t.as_str() {
            s = s.replace(t, "TOKEN");
        }
    }
    v = serde_json::from_str(&s).unwrap();
    v
}

/// Hidden equals absent: bob's stalled page, answer or refusal, is the
/// same bytes whether the repository he cannot see exists or not, and
/// whether a `repo:` filter names it or a repository that does not exist.
#[test]
fn a_stalled_page_is_the_same_for_hidden_and_absent() {
    let (_a, with) = snapshot(&[REPO, COPY]);
    let (_b, without) = snapshot(&[REPO]);
    let (hidden, absent) = (core(&with), core(&without));
    let stalled = |core: &Core, args: &Value| {
        normalize(page(
            core,
            "bob",
            args,
            CancelToken::deadline_after_checks(0),
        ))
    };
    for args in [query(7), strict(&query(7))] {
        let a = stalled(&absent, &args);
        assert_eq!(stalled(&hidden, &args), a, "{args}");
        if args.get("on_incomplete").is_some() {
            assert_refused(&a, &[REPO]);
        }
    }
    for mode in [json!("disclose"), json!("error")] {
        let filtered = |repo: &str| {
            json!({"query": format!("repo:^{repo}$ type:commit"), "syntax": "zoekt",
                   "k": 7, "on_incomplete": mode})
        };
        let a = stalled(&hidden, &filtered("fixtures/nowhere"));
        assert_eq!(stalled(&hidden, &filtered(COPY)), a, "{mode}");
        assert_eq!(stalled(&absent, &filtered(COPY)), a, "{mode}");
    }
}
