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

use std::path::Path;
use std::process::Stdio;
use std::sync::{Arc, OnceLock};

use lanternfish_core::fixtures::history::{self as hfx, Hidden, HistoryFixture};
use lanternfish_core::git::hardened_git;
use lanternfish_core::{Engine, HashAlgo, Manifest, RefEntry, RepoEntry};
use lanternfish_index::SpikeEngine;
use lanternfish_server::admission::CancelToken;
use lanternfish_server::clock::{Clock, ManualClock};
use lanternfish_server::core::{Core, CoreConfig};
use lanternfish_server::history::HistoryConfig;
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
    let pairs: Vec<_> = repos.iter().map(|r| (*r, fx.git_dir.as_path())).collect();
    snapshot_of(&pairs)
}

/// An index of `repos`, each the fixture's `main` served from its mirror.
fn snapshot_of(repos: &[(&str, &Path)]) -> (tempfile::TempDir, Arc<dyn IndexSnapshot>) {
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
            .map(|(id, mirror)| RepoEntry {
                repo_id: (*id).into(),
                host: "fixtures.local".into(),
                clone_url: String::new(),
                mirror_path: mirror.to_path_buf(),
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
    core_with(snap, HistoryConfig::default())
}

fn core_with(snap: &Arc<dyn IndexSnapshot>, history: HistoryConfig) -> Core {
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
            history,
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
}

/// Hidden equals absent with a `repo:` filter that leaves bob a non-empty
/// scope, so the page reaches the stall check rather than the early answer
/// for an empty scope: a filter that also matches the hidden copy, and one
/// that names it next to the visible repository, give the same bytes as
/// in an index without the copy and as naming a repository that does not
/// exist. Disclose mode answers the stall, error mode refuses it.
#[test]
fn a_stalled_filtered_page_is_the_same_for_hidden_and_absent() {
    let (_a, with) = snapshot(&[REPO, COPY]);
    let (_b, without) = snapshot(&[REPO]);
    // A fresh core per page: each disclosed stall holds a cursor slot.
    let (hidden, absent) = (&with, &without);
    let stalled = |snap: &Arc<dyn IndexSnapshot>, args: &Value| {
        normalize(page(
            &core(snap),
            "bob",
            args,
            CancelToken::deadline_after_checks(0),
        ))
    };
    for mode in [json!("disclose"), json!("error")] {
        let filtered = |repo: &str| {
            json!({"query": format!("repo:{repo} type:commit"), "syntax": "zoekt",
                   "k": 7, "on_incomplete": mode})
        };
        let prefix = filtered("^fixtures/history");
        let a = stalled(absent, &prefix);
        if mode == "error" {
            assert_refused(&a, &[REPO]);
        } else {
            assert_eq!(rows_of(&a), [], "{a}");
            assert_eq!(ok(&a)["truncation_reason"]["kind"], "budget", "{a}");
            assert_eq!(budget_repos(&ok(&a)["skipped"]), [REPO], "{a}");
        }
        assert_eq!(stalled(hidden, &prefix), a, "{mode}");
        let named = filtered(&format!("^({REPO}|{COPY})$"));
        let nowhere = filtered(&format!("^({REPO}|fixtures/nowhere)$"));
        assert_eq!(stalled(hidden, &named), a, "{mode}");
        assert_eq!(stalled(absent, &named), a, "{mode}");
        assert_eq!(stalled(hidden, &nowhere), a, "{mode}");
    }
}

/// The repository that sorts first, so its commits come first in a batch.
const EARLY: &str = "fixtures/early";

/// A page whose only progress is retiring a repository whose history
/// cannot be read on its first encounter: page one enumerates `EARLY` (a
/// copy of the fixture in its own mirror) and `REPO` and walks nothing;
/// then `EARLY`'s metadata reads fail, and the next page reads them, retires
/// `EARLY` and stops before walking `REPO`. That page continues `REPO`, so
/// error mode names the real shortfall (`history_unavailable`), not a
/// stall (`budget`); disclose mode answers it with a cursor whose chain
/// returns every row of `REPO`.
#[test]
fn a_page_that_only_retires_an_unreadable_repo_is_not_a_stall() {
    let fx = &world().fx;
    let dir = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).unwrap();
    let mirror = dir.path().join("early-mirror");
    let status = std::process::Command::new("cp")
        .arg("-Rp")
        .arg(&fx.git_dir)
        .arg(&mirror)
        .status()
        .unwrap();
    assert!(status.success());
    let marker = dir.path().join("meta-broken");
    let git = dir.path().join("git");
    std::fs::write(
        &git,
        format!(
            "#!/bin/sh\nearly=; batch=; for a in \"$@\"; do case \"$a\" in \
             *early-mirror*) early=1;; --batch) batch=1;; esac; done\n\
             if [ -n \"$early\" ] && [ -n \"$batch\" ] && [ -e '{}' ]; then \
             /bin/cat >/dev/null; exit 1; fi\nexec '{}' \"$@\"\n",
            marker.display(),
            lanternfish_core::git::git_binary().display()
        ),
    )
    .unwrap();
    let mut perm = std::fs::metadata(&git).unwrap().permissions();
    std::os::unix::fs::PermissionsExt::set_mode(&mut perm, 0o755);
    std::fs::set_permissions(&git, perm).unwrap();
    let (_d, snap) = snapshot_of(&[(EARLY, mirror.as_path()), (REPO, fx.git_dir.as_path())]);
    let history = || HistoryConfig {
        git: Some(git.clone()),
        ..Default::default()
    };
    let q = query(7);
    let full = core_with(&snap, history());
    let want: Vec<_> = chain_rows(
        &full,
        "alice",
        &q,
        &page(&full, "alice", &q, CancelToken::new()),
    )
    .into_iter()
    .filter(|(repo, _)| repo == REPO)
    .collect();
    assert!(want.len() > 7, "{}", want.len());
    // Separate cores: each chain's page two meets `EARLY` for the first time.
    let (loose, tight) = (core_with(&snap, history()), core_with(&snap, history()));
    // Page one: both enumerated, nothing walked.
    let first = page(&loose, "alice", &q, CancelToken::deadline_after_checks(2));
    let start = page(
        &tight,
        "alice",
        &strict(&q),
        CancelToken::deadline_after_checks(2),
    );
    for p in [&first, &start] {
        assert_eq!(rows_of(p), [], "{p}");
        let cov = &ok(p)["history"];
        assert_eq!(cov[0]["repo"], EARLY, "{p}");
        assert_eq!(cov[1]["repo"], REPO, "{p}");
        for c in cov.as_array().unwrap() {
            assert_eq!(c["commits_walked"], 0, "{p}");
            assert!(c["commits_in_scope"].as_u64().unwrap() > 0, "{p}");
        }
    }
    std::fs::write(&marker, b"").unwrap();
    // Page two: retires `EARLY`, then stops before `REPO`'s first read.
    let second = page(
        &loose,
        "alice",
        &resume(&q, &first),
        CancelToken::deadline_after_checks(2),
    );
    assert_eq!(rows_of(&second), [], "{second}");
    let env = ok(&second);
    assert_eq!(env["truncation_reason"]["kind"], "budget", "{second}");
    assert_eq!(budget_repos(&env["skipped"]), [REPO], "{second}");
    let unreadable: Vec<_> = env["skipped"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|s| s["reason"] == "history_unavailable")
        .map(|s| s["scope"]["repo"].as_str().unwrap())
        .collect();
    assert_eq!(unreadable, [EARLY], "{second}");
    assert_eq!(env["history"][1]["commits_walked"], 0, "{second}");
    let rest: Vec<_> = chain_rows(&loose, "alice", &q, &second);
    assert_eq!(rest, want);
    let refused = page(
        &tight,
        "alice",
        &resume(&strict(&q), &start),
        CancelToken::deadline_after_checks(2),
    );
    let e = &refused["err"]["error"];
    assert_eq!(e["code"], "incomplete", "{refused}");
    assert!(
        e["detail"]
            .as_str()
            .unwrap()
            .starts_with("incomplete: history_unavailable"),
        "{refused}"
    );
}
