//! TM-G5 end to end (security-gaps §6, `deploy.md` §7.2): a restored store
//! cannot re-grant revoked access. A serve-only daemon over a fixture
//! index; the test plays the sync role by writing the store (repo sweeps,
//! user rounds) the way the sync role does.
//!
//! Revoke a direct grant and a team grant (user scope only, as Gitea team
//! grants are) after a backup, restore the backup (with `restore`, and by
//! copying the file into place by hand), and check: nothing the backup
//! granted is visible, the gap is disclosed (`complete:false`), `/readyz`
//! is 503 until every host has resynced, and the revoked grants stay
//! revoked after the resync.

mod common;

use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant};

use common::{Daemon, eventually, hash, private_file, request, spawn, tool};
use lanternfish_core::{Engine, fixtures};
use lanternfish_index::SpikeEngine;
use lanternfish_scm::caps::{HostCaps, HostKind};
use lanternfish_scm::fetch::{MARKER, mirror_dir};
use lanternfish_scm::guard::{GuardConfig, GuardMode, SweepObservation, assess};
use lanternfish_scm::model::{
    AclUnit, Grant, Granularity, HostAccount, HostId, HostRepoId, IdentityId, PermSnapshot,
    RepoKey, RepoMeta, SnapshotScope, Subject, UnixMillis, Visibility,
};
use lanternfish_scm::store::{HostRecord, Store, default_path};
use serde_json::{Value, json};

const ALICE: &str = "alice-token-5a1c3e";
const BOB: &str = "bob-token-7d02b4";
const GITEA: &str = "gitea-e2e";
const LOCAL: &str = "local";

fn key(h: &str, n: &str) -> RepoKey {
    RepoKey::new(HostId::new(h).unwrap(), HostRepoId::new(n).unwrap())
}

struct World {
    data: PathBuf,
    config: PathBuf,
    /// `fixtures/edge`: alice's direct (repo-scope) grant.
    edge: RepoKey,
    /// `fixtures/vendorer`: alice's team grant (user scope only).
    vendorer: RepoKey,
    /// `fixtures/alpha`: public, on a plain-git host.
    alpha: RepoKey,
}

fn world(root: &Path) -> World {
    let data = root.join("data");
    let mut m = fixtures::build(&root.join("fixtures")).unwrap();
    let edge = key(GITEA, "edge");
    let vendorer = key(GITEA, "vendorer");
    let alpha = key(LOCAL, "file:///srv/git/alpha.git");
    for r in &mut m.repos {
        let k = match r.repo_id.as_str() {
            "fixtures/edge" => edge.clone(),
            "fixtures/vendorer" => vendorer.clone(),
            "fixtures/alpha" => alpha.clone(),
            _ => continue,
        };
        let dest = mirror_dir(&data.join("mirrors"), &k);
        std::fs::create_dir_all(dest.parent().unwrap()).unwrap();
        std::fs::rename(&r.mirror_path, &dest).unwrap();
        std::fs::write(
            dest.join(MARKER),
            json!({"repo_key": k.encode()}).to_string(),
        )
        .unwrap();
        r.mirror_path = dest;
    }
    let idx = data.join("index");
    std::fs::create_dir_all(&idx).unwrap();
    SpikeEngine::legacy_d2().index(&m, &idx).unwrap();
    {
        let mut st = Store::open(&default_path(&data)).unwrap();
        for (h, k) in [(GITEA, HostKind::Gitea), (LOCAL, HostKind::PlainGit)] {
            st.upsert_host(
                &HostRecord {
                    id: HostId::new(h).unwrap(),
                    base_url: "https://127.0.0.1:18443".into(),
                    caps: HostCaps::defaults(k),
                    guard_mode: GuardMode::FailClosed,
                },
                UnixMillis::now(),
            )
            .unwrap();
        }
        for (k, id, vis) in [
            (&edge, "fixtures/edge", Visibility::Private),
            (&vendorer, "fixtures/vendorer", Visibility::Private),
            (&alpha, "fixtures/alpha", Visibility::Public),
        ] {
            st.upsert_repo(
                &RepoMeta {
                    key: k.clone(),
                    repo_id: id.into(),
                    clone_url: "https://127.0.0.1:18443/x.git".into(),
                    default_branch: Some("refs/heads/main".into()),
                    visibility: vis,
                    archived: false,
                    disabled: false,
                    fork_of: None,
                    repository_access_private: false,
                    guest_audience: Default::default(),
                    etag: None,
                    updated_at: None,
                },
                UnixMillis::now(),
            )
            .unwrap();
        }
    }
    let tokens = root.join("tokens.json");
    private_file(
        &tokens,
        &json!({"tokens": [
            {"blake3": hash(ALICE), "principal": {"id": "alice", "display": "alice@example.test"}},
            {"blake3": hash(BOB), "principal": {"id": "bob", "display": "bob@example.test"}},
        ]})
        .to_string(),
    );
    let config = root.join("lanternfish.toml");
    std::fs::write(
        &config,
        format!(
            r#"
data_dir = "{data}"
roles = ["serve"]

[serve]
listen = "127.0.0.1:0"

[ops]
listen = "127.0.0.1:0"

[auth]
mode = "static"
static_tokens = "{tokens}"

[perms]
view_cache_ttl_s = 1

[[host]]
id = "{GITEA}"
kind = "gitea"
base_url = "https://127.0.0.1:18443"

[[host]]
id = "{LOCAL}"
kind = "plain_git"
base_url = "file:///srv/git"

[[principal]]
id = "alice"
links = {{ {GITEA} = {{ id = "7" }} }}

[[principal]]
id = "bob"
"#,
            data = data.display(),
            tokens = tokens.display(),
        ),
    )
    .unwrap();
    World {
        data,
        config,
        edge,
        vendorer,
        alpha,
    }
}

fn ok() -> lanternfish_scm::guard::Assessment {
    assess(
        &GuardConfig::default(),
        &SweepObservation {
            covered: 3,
            ..Default::default()
        },
    )
}

fn snap(scope: SnapshotScope, as_of: UnixMillis, grants: Vec<(Subject, &RepoKey)>) -> PermSnapshot {
    PermSnapshot {
        scope,
        as_of,
        granularity: Granularity::Repo,
        grants: grants
            .into_iter()
            .map(|(subject, k)| Grant {
                subject,
                unit: AclUnit::Repo { repo: k.clone() },
                level: None,
                evidence_as_of: None,
            })
            .collect(),
        visibility: None,
        complete: true,
        lossy: vec![],
        identity: IdentityId("sync".into()),
    }
}

/// One repo sweep on both hosts, as the sync role commits it: alice's
/// direct grant on `edge` iff `direct`; `alpha` public.
fn repo_sweep(w: &World, direct: bool) {
    std::thread::sleep(Duration::from_millis(5));
    let mut st = Store::open(&default_path(&w.data)).unwrap();
    let now = UnixMillis::now();
    let a = ok();
    let g = st
        .begin_sweep(&HostId::new(GITEA).unwrap(), "sync", "repo", now)
        .unwrap();
    let edge_grants = if direct {
        vec![(Subject::Account("7".into()), &w.edge)]
    } else {
        vec![]
    };
    for (k, grants) in [(&w.edge, edge_grants), (&w.vendorer, vec![])] {
        st.commit_perm_snapshot(
            &snap(SnapshotScope::Repo { repo: k.clone() }, now, grants),
            &a,
            Some(g),
            now,
        )
        .unwrap();
    }
    st.finish_sweep(g, 2, now).unwrap();
    let l = st
        .begin_sweep(&HostId::new(LOCAL).unwrap(), "sync", "repo", now)
        .unwrap();
    st.commit_perm_snapshot(
        &snap(
            SnapshotScope::Repo {
                repo: w.alpha.clone(),
            },
            now,
            vec![(Subject::Anonymous, &w.alpha)],
        ),
        &a,
        Some(l),
        now,
    )
    .unwrap();
    st.finish_sweep(l, 1, now).unwrap();
}

/// One Gitea user round: alice's account sees `vendorer` through a team
/// iff `team`.
fn user_round(w: &World, team: bool) {
    std::thread::sleep(Duration::from_millis(5));
    let mut st = Store::open(&default_path(&w.data)).unwrap();
    let now = UnixMillis::now();
    let u = st
        .begin_sweep(&HostId::new(GITEA).unwrap(), "sync", "user", now)
        .unwrap();
    let grants = if team {
        vec![(Subject::Account("7".into()), &w.vendorer)]
    } else {
        vec![]
    };
    st.commit_perm_snapshot(
        &snap(
            SnapshotScope::User {
                account: HostAccount {
                    host: HostId::new(GITEA).unwrap(),
                    account: "7".into(),
                },
            },
            now,
            grants,
        ),
        &ok(),
        None,
        now,
    )
    .unwrap();
    st.finish_sweep(u, 1, now).unwrap();
}

/// The repos `who` can list refs of, among the three plus a nonexistent
/// one; a hidden repo must answer exactly like the nonexistent one.
fn visible(q: &str, who: &str) -> Vec<&'static str> {
    let (st_nope, nope) = tool(q, who, "list_refs", json!({"repo": "fixtures/nope"}));
    let mut out = Vec::new();
    for r in ["edge", "vendorer", "alpha"] {
        let (st, v) = tool(
            q,
            who,
            "list_refs",
            json!({"repo": format!("fixtures/{r}")}),
        );
        if st == 200 {
            out.push(r);
        } else {
            // Byte-identical up to the caller's own repo name.
            let same = v
                .to_string()
                .replace(&format!("fixtures/{r}"), "fixtures/nope");
            assert_eq!(
                (st, same),
                (st_nope, nope.to_string()),
                "hidden {r} differs from absent"
            );
        }
    }
    out
}

fn readyz(ops: &str) -> (u16, Value) {
    let (st, b) = request(ops, "GET", "/readyz", None, b"");
    (st, serde_json::from_slice(&b).unwrap_or(Value::Null))
}

fn start(config: &Path) -> (Daemon, String, String) {
    // The sync role's config apply (review M3: serve-only does not).
    common::apply_config_identity(config);
    start_serve_only(config)
}

/// A serve-only process over the store as it is (no config apply first).
fn start_serve_only(config: &Path) -> (Daemon, String, String) {
    let mut d = spawn(config, &[]);
    let q = d.wait_query(Duration::from_secs(60));
    let o = d.wait_ops(Duration::from_secs(10));
    (d, q, o)
}

fn run_cli(args: &[&str], config: &Path, file: &Path) -> std::process::Output {
    Command::new(common::bin())
        .args(args)
        .arg("--config")
        .arg(config)
        .arg(if args[0] == "backup" {
            "--out"
        } else {
            "--from"
        })
        .arg(file)
        .output()
        .unwrap()
}

/// How [`restore_cannot_regrant`] takes its backup and puts it back.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Case {
    /// `backup` once the daemon has set the clock mark, then `restore`.
    Restore,
    /// `backup` before any daemon has set a clock mark, then `restore`.
    RestoreWithoutMark,
    /// As [`Case::Restore`], but the file is copied into place by hand.
    HandCopy,
}

/// Whether the backup `file` holds a clock high-water mark. Read as plain
/// SQL: opening it as a [`Store`] would run the restore reset.
fn backup_has_mark(file: &Path) -> bool {
    rusqlite::Connection::open_with_flags(file, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)
        .unwrap()
        .query_row(
            "SELECT EXISTS (SELECT 1 FROM store_meta WHERE key = 'clock_high_water')",
            [],
            |r| r.get(0),
        )
        .unwrap()
}

/// Wait until the running daemon has set the store's clock high-water mark:
/// a thread of its own does, so an answer from its listeners does not mean
/// the mark is there.
fn wait_for_clock_mark(w: &World) -> UnixMillis {
    clock_mark_within(&default_path(&w.data), Duration::from_secs(30))
        .unwrap_or_else(|e| panic!("{e}"))
}

/// The clock high-water mark of the store at `path`, asked for until it is
/// there. A store that cannot be read for a moment is asked again; at the
/// deadline the error says what the last try found.
fn clock_mark_within(path: &Path, within: Duration) -> Result<UnixMillis, String> {
    let deadline = Instant::now() + within;
    loop {
        let last = match Store::open_read_only(path).and_then(|s| s.clock_high_water()) {
            Ok(Some(mark)) => return Ok(mark),
            Ok(None) => "the store has none".to_owned(),
            Err(e) => format!("the store cannot be read: {e}"),
        };
        if Instant::now() >= deadline {
            return Err(format!("no clock mark after {within:?}: {last}"));
        }
        std::thread::sleep(Duration::from_millis(50));
    }
}

/// The wait goes on while the store cannot be opened, and names the last
/// error when it gives up.
#[test]
fn the_wait_for_the_clock_mark_outlasts_a_store_that_cannot_be_opened() {
    let dir = tempfile::tempdir().unwrap();
    let path = default_path(dir.path());
    // A directory in the store's place: it cannot be opened.
    std::fs::create_dir_all(&path).unwrap();
    let opening = Store::open_read_only(&path).expect_err("no store");
    let e = clock_mark_within(&path, Duration::from_millis(120)).unwrap_err();
    assert!(e.contains(&opening.to_string()), "{e}");

    let mark = UnixMillis(1_234);
    std::thread::scope(|s| {
        let waiting = s.spawn(|| clock_mark_within(&path, Duration::from_secs(30)));
        std::thread::sleep(Duration::from_millis(200));
        std::fs::remove_dir(&path).unwrap();
        let mut st = Store::open(&path).unwrap();
        st.raise_clock_high_water(mark).unwrap();
        assert_eq!(waiting.join().unwrap(), Ok(mark));
    });

    // A store without a mark is no error of the store.
    let bare = default_path(&dir.path().join("bare"));
    std::fs::create_dir_all(bare.parent().unwrap()).unwrap();
    drop(Store::open(&bare).unwrap());
    let e = clock_mark_within(&bare, Duration::ZERO).unwrap_err();
    assert!(e.ends_with("the store has none"), "{e}");
}

fn restore_cannot_regrant(case: Case) {
    let hand_copy = case == Case::HandCopy;
    let without_mark = case == Case::RestoreWithoutMark;
    let _serial = common::serial();
    let dir = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).unwrap();
    let w = world(dir.path());
    repo_sweep(&w, true);
    user_round(&w, true);

    let backup = dir.path().join("state.backup");
    let take_backup = || -> Value {
        let out = run_cli(&["backup"], &w.config, &backup);
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        serde_json::from_slice(&out.stdout).unwrap()
    };
    // A backup taken while the daemon starts can come before the daemon's
    // first clock mark. Taken before the daemon starts, it always does.
    let early = without_mark.then(|| {
        common::apply_config_identity(&w.config);
        common::private_data_dir(&w.config);
        take_backup()
    });

    let (d, q, ops) = start(&w.config);
    assert_eq!(visible(&q, ALICE), ["edge", "vendorer", "alpha"]);
    assert_eq!(visible(&q, BOB), ["alpha"]);

    // Otherwise an online backup while the daemon runs.
    let summary = early.unwrap_or_else(|| {
        wait_for_clock_mark(&w);
        take_backup()
    });
    assert_eq!(backup_has_mark(&backup), !without_mark);
    assert!(summary["source_instance"].is_string(), "{summary}");
    use std::os::unix::fs::PermissionsExt;
    assert_eq!(
        std::fs::metadata(&backup).unwrap().permissions().mode() & 0o777,
        0o600
    );

    // The host revokes both grants; the next sweep and round say so.
    repo_sweep(&w, false);
    user_round(&w, false);
    eventually(Duration::from_secs(10), "revocation served", || {
        (visible(&q, ALICE) == ["alpha"]).then_some(())
    });

    // `restore` refuses while any daemon process holds data_dir.
    let out = run_cli(&["restore"], &w.config, &backup);
    assert!(!out.status.success());
    assert!(
        String::from_utf8_lossy(&out.stderr).contains("is held"),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    drop(d);
    drop(ops);

    let store = default_path(&w.data);
    if hand_copy {
        for ext in ["-wal", "-shm"] {
            let _ = std::fs::remove_file(format!("{}{ext}", store.display()));
        }
        std::fs::copy(&backup, &store).unwrap();
    } else {
        let out = run_cli(&["restore"], &w.config, &backup);
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        let v: Value = serde_json::from_slice(&out.stdout).unwrap();
        assert_eq!(v["repos_reset"], 3, "{v}");
        // Review L-i: the backup's clock mark lags; the output says so, and
        // says when there is no mark instead of giving it an age.
        let note = v["clock_note"].as_str().unwrap();
        assert!(note.contains("reset-clock-mark"), "{v}");
        assert_eq!(v["clock_mark_lag_s"].is_u64(), !without_mark, "{v}");
        assert_eq!(v["clock_mark_lag_s"].is_null(), without_mark, "{v}");
        assert_eq!(note.contains("as old as the backup"), !without_mark, "{v}");
        assert_eq!(
            note.contains("holds no clock high-water mark"),
            without_mark,
            "{v}"
        );
        assert_ne!(v["instance"], summary["source_instance"], "{v}");
    }

    // The daemon opens the restored store first (its open runs the
    // reset); the sync role's config apply follows, as it would.
    let started = UnixMillis::now();
    let (mut d, q, ops) = start_serve_only(&w.config);
    common::apply_config_identity(&w.config);
    if without_mark {
        // As the note says: this start sets the mark from the clock.
        let mark = wait_for_clock_mark(&w);
        assert!(mark >= started && mark <= UnixMillis::now(), "{mark:?}");
    }
    if hand_copy {
        // The writable open at start ran the reset.
        assert!(
            d.wait_event(0, Duration::from_secs(5), |v| v["event"]
                == "store_restored")
                .is_some(),
            "{}",
            d.log.lock().unwrap()
        );
    }
    // Nothing from the backup is visible, not even the public repo, and
    // the gap is disclosed for every host.
    assert!(visible(&q, ALICE).is_empty());
    assert!(visible(&q, BOB).is_empty());
    let (st, s) = tool(&q, ALICE, "search_code", json!({"query": "func"}));
    assert_eq!(st, 200, "{s}");
    assert_eq!(s["complete"], false, "{s}");
    assert!(s["results"].as_array().is_none_or(|r| r.is_empty()), "{s}");
    let hint = s["skipped"].to_string();
    for h in [GITEA, LOCAL] {
        assert!(
            hint.contains(&format!("host {h}: never synced")),
            "{h}: {s}"
        );
    }
    let (st, r) = readyz(&ops);
    assert_eq!(st, 503, "{r}");
    assert_eq!(r["perms"]["restore"], "restored", "{r}");

    // The repo sweep after the restore: the public repo is back, the
    // direct grant stays revoked, and the team grant (user scope) is not
    // there before the user round.
    repo_sweep(&w, false);
    eventually(Duration::from_secs(10), "repo sweep served", || {
        (visible(&q, ALICE) == ["alpha"]).then_some(())
    });
    assert_eq!(visible(&q, BOB), ["alpha"]);
    let (st, r) = readyz(&ops);
    assert_eq!(st, 503, "a Gitea host also needs a user round: {r}");

    // The user round: still revoked; now ready.
    user_round(&w, false);
    eventually(Duration::from_secs(10), "ready after resync", || {
        let (st, r) = readyz(&ops);
        (st == 200 && r["perms"]["restore"].is_null()).then_some(())
    });
    assert_eq!(visible(&q, ALICE), ["alpha"]);
    drop(d);
}

/// The dependency graph in `deps/` never outlives the state it was built
/// from: `restore` removes it before it puts the store in place, and fails,
/// with the old store in place, when it cannot.
#[test]
fn restore_removes_the_dependency_graph() {
    let dir = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).unwrap();
    let w = world(dir.path());
    common::private_data_dir(&w.config);
    let backup = dir.path().join("state.backup");
    let run = |cmd: &str| {
        let out = run_cli(&[cmd], &w.config, &backup);
        (
            out.status.success(),
            String::from_utf8_lossy(&out.stderr).into_owned(),
        )
    };
    let deps = w.data.join("deps");
    let fill = |d: &Path| {
        std::fs::create_dir_all(d.join("build")).unwrap();
        for f in ["CURRENT", "graph-1.db", "build/out"] {
            std::fs::write(d.join(f), "x").unwrap();
        }
        std::fs::write(d.join("lock"), lanternfish_daemon::deps_build::LOCK_MARK).unwrap();
    };
    fill(&deps);
    let (ok, err) = run("backup");
    assert!(ok, "{err}");
    assert!(deps.join("graph-1.db").exists(), "backup leaves it");

    // A backup that is not sound changes nothing.
    let bad = dir.path().join("bad.backup");
    std::fs::write(&bad, "not a store").unwrap();
    assert!(!run_cli(&["restore"], &w.config, &bad).status.success());
    assert!(deps.join("graph-1.db").exists());

    // Nor does a restore while a builder still runs, whose daemon may be gone.
    let store = default_path(&w.data);
    let before = std::fs::read(&store).unwrap();
    let held = std::fs::File::open(deps.join("lock")).unwrap();
    held.try_lock().unwrap();
    let (ok, err) = run("restore");
    assert!(!ok && err.contains("another build is running"), "{err}");
    assert!(deps.join("graph-1.db").exists());
    assert_eq!(std::fs::read(&store).unwrap(), before);
    drop(held);

    let (ok, err) = run("restore");
    assert!(ok, "{err}");
    assert!(std::fs::symlink_metadata(&deps).is_err());

    // What is not the program's stays and is named, and that is no failure.
    fill(&deps);
    std::fs::write(deps.join("notes.txt"), "x").unwrap();
    let (ok, err) = run("restore");
    assert!(ok, "{err}");
    assert!(
        err.contains("deps_cleanup_failed") && err.contains("notes.txt"),
        "{err}"
    );
    assert_eq!(std::fs::read_dir(&deps).unwrap().count(), 1);
    std::fs::remove_dir_all(&deps).unwrap();

    // A link is nothing the program made: it stays, and what it names too.
    let elsewhere = dir.path().join("elsewhere");
    fill(&elsewhere);
    std::os::unix::fs::symlink(&elsewhere, &deps).unwrap();
    let (ok, err) = run("restore");
    assert!(ok, "{err}");
    assert!(deps.join("build/out").exists());
    std::fs::remove_file(&deps).unwrap();

    // It cannot be removed (from a directory nobody may write): no restore.
    // Root may remove it all the same.
    if lanternfish_scm::secfile::Ids::current().euid != 0 {
        use std::os::unix::fs::PermissionsExt;
        let mode =
            |m| std::fs::set_permissions(&w.data, std::fs::Permissions::from_mode(m)).unwrap();
        fill(&deps);
        let before = std::fs::read(&store).unwrap();
        mode(0o500);
        let (ok, err) = run("restore");
        mode(0o700);
        assert!(!ok && err.contains("deps"), "{err}");
        assert_eq!(std::fs::read(&store).unwrap(), before);
    }
}

#[test]
fn restore_subcommand_cannot_regrant_revoked_access() {
    restore_cannot_regrant(Case::Restore);
}

/// A backup can hold no clock high-water mark. `restore` accepts it, its
/// output does not give the missing mark an age, and revoked access stays
/// revoked all the same.
#[test]
fn restore_of_a_backup_without_a_clock_mark_cannot_regrant_revoked_access() {
    restore_cannot_regrant(Case::RestoreWithoutMark);
}

#[test]
fn hand_copied_backup_cannot_regrant_revoked_access() {
    restore_cannot_regrant(Case::HandCopy);
}

/// A restored store whose sweep floor is no sweep id is not ready, whatever
/// ran since, and the log says so once, with the key and without the value.
#[test]
fn a_restored_store_with_an_unreadable_floor_is_not_ready_and_says_so_once() {
    let _serial = common::serial();
    let dir = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).unwrap();
    let w = world(dir.path());
    common::private_data_dir(&w.config);
    let backup = dir.path().join("state.backup");
    for cmd in ["backup", "restore"] {
        let out = run_cli(&[cmd], &w.config, &backup);
        let err = String::from_utf8_lossy(&out.stderr);
        assert!(out.status.success(), "{cmd}: {err}");
    }
    repo_sweep(&w, true);
    user_round(&w, true);
    let set = |floor: &str| {
        let n = rusqlite::Connection::open(default_path(&w.data))
            .unwrap()
            .execute(
                "UPDATE store_meta SET value = ?1 WHERE key = 'restored_sweep_floor'",
                [floor],
            );
        assert_eq!(n.unwrap(), 1);
    };
    let said = |d: &Daemon| {
        let events = d.events.lock().unwrap();
        let is = |v: &&Value| v["event"] == "restore_floor_unreadable";
        events.iter().filter(is).cloned().collect::<Vec<_>>()
    };

    set("-7 evil\u{1b}[31m");
    let (d, _, ops) = start(&w.config);
    for _ in 0..3 {
        let (st, r) = readyz(&ops);
        assert_eq!(st, 503, "{r}");
        assert_eq!(r["perms"]["restore"], "restored", "{r}");
    }
    let events = said(&d);
    assert_eq!(events.len(), 1, "{events:?}");
    assert_eq!(events[0]["key"], "restored_sweep_floor");
    assert!(!d.log.lock().unwrap().contains("evil"));
    drop(d);

    // The same sweeps count over a floor that is one.
    set("0");
    let (d, _, ops) = start(&w.config);
    eventually(Duration::from_secs(10), "ready", || {
        (readyz(&ops).0 == 200).then_some(())
    });
    assert!(said(&d).is_empty());
}

/// F3 (perm-freshness): at most one process per `data_dir` runs the sync
/// role and one the index role; serve-only processes may be several. The
/// test holds the two role locks as a running `sync` + `index` process
/// would: a second process with either role refuses to start, naming the
/// lock, before it opens the store; two serve-only processes start side
/// by side next to them.
#[test]
fn a_second_writing_role_on_one_data_dir_refuses_to_start() {
    let dir = tempfile::tempdir().unwrap();
    let w = world(dir.path());
    let _sync = lanternfish_daemon::restore::lock_role(&w.data, "sync").unwrap();
    let _index = lanternfish_daemon::restore::lock_role(&w.data, "index").unwrap();
    // The sync role needs hosts it can sync: plain git only.
    let text = std::fs::read_to_string(&w.config)
        .unwrap()
        .replace(
            &format!("[[host]]\nid = \"{GITEA}\"\nkind = \"gitea\"\nbase_url = \"https://127.0.0.1:18443\"\n"),
            "",
        )
        .replace(&format!("links = {{ {GITEA} = {{ id = \"7\" }} }}\n"), "");
    assert!(!text.contains("gitea"), "{text}");
    for (roles, lock) in [
        ("roles = [\"index\"]", ".lock-index"),
        ("roles = [\"sync\"]", ".lock-sync"),
        ("roles = [\"sync\", \"index\", \"serve\"]", ".lock-sync"),
    ] {
        let cfg = dir.path().join("second.toml");
        std::fs::write(&cfg, text.replace("roles = [\"serve\"]", roles)).unwrap();
        let mut d = spawn(&cfg, &[]);
        let status = eventually(Duration::from_secs(30), "the second process exits", || {
            d.child.try_wait().unwrap()
        });
        assert!(!status.success(), "{roles}");
        std::thread::sleep(Duration::from_millis(200));
        let log = d.log.lock().unwrap().clone();
        assert!(
            log.contains(lock) && log.contains("is held"),
            "{roles}: {log}"
        );
        assert!(
            log.contains("one ") && log.contains("process per data_dir"),
            "{log}"
        );
    }
    // Serve-only processes are not limited.
    let (_a, qa, _) = start(&w.config);
    let (_b, qb, _) = start(&w.config);
    assert_ne!(qa, qb);
}

/// Review M-A (perm-freshness): a store whose clock high-water mark is far
/// ahead (a first start on a fast clock) serves no permission evidence;
/// `/readyz` and the log say so with the remedy; `reset-clock-mark`
/// refuses while any process holds the data_dir and, run alone, puts the
/// mark at the wall clock, after which access is served again.
#[test]
fn a_mark_set_by_a_fast_first_clock_is_reported_and_reset() {
    let _serial = common::serial();
    let dir = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).unwrap();
    let w = world(dir.path());
    repo_sweep(&w, true);
    user_round(&w, true);
    let store = default_path(&w.data);
    let decade = UnixMillis::now().0 + 10 * 365 * 86_400_000;
    Store::open(&store)
        .unwrap()
        .raise_clock_high_water(UnixMillis(decade))
        .unwrap();

    let (d, q, ops) = start(&w.config);
    assert_eq!(
        visible(&q, ALICE),
        Vec::<&str>::new(),
        "an outage, not a leak"
    );
    let (_, r) = readyz(&ops);
    let behind = r["perms"]["clock_behind_mark_s"].as_u64().unwrap_or(0);
    assert!(behind > 9 * 365 * 86_400, "{r}");
    eventually(Duration::from_secs(10), "the warning", || {
        let log = d.log.lock().unwrap().clone();
        (log.contains("clock_behind_mark") && log.contains("reset-clock-mark")).then_some(())
    });
    let reset = || {
        Command::new(common::bin())
            .args(["reset-clock-mark", "--config"])
            .arg(&w.config)
            .output()
            .unwrap()
    };
    let out = reset();
    assert!(!out.status.success());
    assert!(
        String::from_utf8_lossy(&out.stderr).contains("is held"),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    drop(d);
    drop(ops);

    let before = UnixMillis::now().0;
    let out = reset();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let v: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(v["previous_ms"].as_i64(), Some(decade), "{v}");
    let mark = Store::open(&store)
        .unwrap()
        .clock_high_water()
        .unwrap()
        .unwrap()
        .0;
    assert!(mark >= before && mark <= UnixMillis::now().0, "{mark}");

    let (_d, q, ops) = start(&w.config);
    assert_eq!(visible(&q, ALICE), ["edge", "vendorer", "alpha"]);
    let (_, r) = readyz(&ops);
    assert_eq!(r["perms"]["clock_behind_mark_s"], 0, "{r}");
}

/// R151: a store that answers but cannot report permission freshness (a
/// `host` row that does not decode, written after start: version skew or
/// a manual edit) still says so on `/metrics` and `/readyz`. The store is
/// up, so `lf_perm_store_up` reads 1 and no store rule fires; before R151
/// every per-host freshness series vanished too, so no age rule fired
/// either. Now `lf_perm_freshness_read_ok{host}` reads 0 for each
/// configured host, and the per-host figures stay absent (unknown, never
/// a healthy placeholder). Refusals are not loosened by the fault.
#[test]
fn an_unreadable_freshness_is_reported_not_dropped() {
    let _serial = common::serial();
    let dir = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).unwrap();
    let w = world(dir.path());
    repo_sweep(&w, true);
    user_round(&w, true);
    let (_d, q, ops) = start(&w.config);
    let metrics =
        || String::from_utf8_lossy(&request(&ops, "GET", "/metrics", None, b"").1).to_string();
    let before = visible(&q, ALICE);
    let m = metrics();
    for h in [GITEA, LOCAL] {
        assert!(
            m.contains(&format!("lf_perm_freshness_read_ok{{host=\"{h}\"}} 1\n")),
            "{h}: {m}"
        );
    }
    assert!(
        m.contains(&format!("lf_perm_evidence_age_seconds{{host=\"{GITEA}\"}}")),
        "{m}"
    );
    let (_, r) = readyz(&ops);
    assert_eq!(r["perms"]["freshness_read_ok"], true, "{r}");

    let c = rusqlite::Connection::open(default_path(&w.data)).unwrap();
    c.execute(
        "INSERT INTO host (host_id, kind, base_url, caps_json) \
         VALUES ('NOT A HOST', 'gitea', 'https://x.example.test', '{}')",
        [],
    )
    .unwrap();
    let m = metrics();
    // R152: every view reads the host rows, so the store cannot serve
    // and says so (it read 1 here before R152).
    assert!(m.contains("lf_perm_store_up 0\n"), "no view loads: {m}");
    for h in [GITEA, LOCAL] {
        assert!(
            m.contains(&format!("lf_perm_freshness_read_ok{{host=\"{h}\"}} 0\n")),
            "{h}: {m}"
        );
    }
    assert!(!m.contains("NOT A HOST"), "configured hosts only: {m}");
    for family in [
        "lf_perm_sweep_age_seconds{",
        "lf_perm_evidence_age_seconds{",
        "lf_perm_evidence_aged_out_repos{",
        "lf_perm_sweep_stale_warning{",
    ] {
        assert!(
            !m.contains(family),
            "unknown, not a placeholder: {family}: {m}"
        );
    }
    let (_, r) = readyz(&ops);
    assert_eq!(r["perms"]["freshness_read_ok"], false, "{r}");
    // Review NIT-B: past the facts cache's TTL (1 s here; the insert does
    // not bump the epoch, so only the TTL ends the cached view) a repo
    // Alice saw answers the internal error, never a 200 or a partial
    // answer: fail closed, and disclosed.
    assert!(!before.is_empty(), "alice sees something: {before:?}");
    std::thread::sleep(Duration::from_millis(1_200));
    let (st, v) = tool(
        &q,
        ALICE,
        "list_refs",
        json!({"repo": format!("fixtures/{}", before[0])}),
    );
    assert_ne!(st, 200, "{v}");
    assert_eq!(
        v,
        lanternfish_server::error::ToolError::internal().to_json(),
        "{st}"
    );

    // The store reports again: so do the gauges.
    c.execute("DELETE FROM host WHERE host_id = 'NOT A HOST'", [])
        .unwrap();
    let m = metrics();
    assert!(
        m.contains(&format!(
            "lf_perm_freshness_read_ok{{host=\"{GITEA}\"}} 1\n"
        )),
        "{m}"
    );
    assert!(
        m.contains(&format!("lf_perm_evidence_age_seconds{{host=\"{GITEA}\"}}")),
        "{m}"
    );
}

/// R152 (R151 review LOW-1): a `host` row this build cannot decode fails
/// every principal's permission read (`Store::perm_facts` decodes every
/// host row), so no uncached view loads. `/readyz` says not ready while it
/// lasts (`perms.store_ok: false`), without naming the row, and ready again
/// once it is gone. Before R152 `store_ok` read only the ACL epoch and
/// `/readyz` stayed ready.
#[test]
fn a_bad_host_row_makes_the_serve_role_not_ready() {
    let _serial = common::serial();
    let dir = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).unwrap();
    let w = world(dir.path());
    repo_sweep(&w, true);
    user_round(&w, true);
    let (_d, _q, ops) = start(&w.config);
    let (st, r) = readyz(&ops);
    assert_eq!((st, &r["ready"]), (200, &json!(true)), "{r}");
    assert_eq!(r["perms"]["store_ok"], true, "{r}");

    let c = rusqlite::Connection::open(default_path(&w.data)).unwrap();
    c.execute(
        "INSERT INTO host (host_id, kind, base_url, caps_json) \
         VALUES ('NOT A HOST', 'gitea', 'https://x.example.test', '{}')",
        [],
    )
    .unwrap();
    let (st, r) = readyz(&ops);
    assert_eq!((st, &r["ready"]), (503, &json!(false)), "{r}");
    assert_eq!(r["perms"]["store_ok"], false, "{r}");
    assert!(!r.to_string().contains("NOT A HOST"), "{r}");

    c.execute("DELETE FROM host WHERE host_id = 'NOT A HOST'", [])
        .unwrap();
    let (st, r) = readyz(&ops);
    assert_eq!((st, &r["ready"]), (200, &json!(true)), "{r}");
    assert_eq!(r["perms"]["store_ok"], true, "{r}");
}
