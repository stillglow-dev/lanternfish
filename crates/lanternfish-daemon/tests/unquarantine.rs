//! R50: `lanternfish-daemon unquarantine` on a real store, quarantined by a
//! real sync over a `file://` fixture remote (in process, as
//! `pipeline.rs`: `Config::load` refuses `file://`).
//!
//! Every world starts the same way: a remote with a small `main` and a
//! `big` branch holding a ~64 KiB incompressible blob is synced with no
//! policy cap (active, both refs stored), then the policy cap is lowered
//! to 16 KiB and a new `main` commit is fetched: the whole mirror is over
//! the cap, so the repository is quarantined. The scheduler is always
//! loaded from the store (`SyncLoop::load`), so the persisted schedule is
//! what decides whether the repository is fetched.

mod common;

use std::os::unix::fs::DirBuilderExt;
use std::path::{Path, PathBuf};

use common::Remote;
use lanternfish_daemon::config::Config;
use lanternfish_daemon::identity::{self, NoResolver};
use lanternfish_daemon::indexer::Wake;
use lanternfish_daemon::restore::{LockMode, lock_data_dir};
use lanternfish_daemon::sync::{HostSync, inventory, plain_budget, revive};
use lanternfish_daemon::unquarantine::{Request, backup_path, unquarantine};
use lanternfish_scm::caps::{HostCaps, HostKind};
use lanternfish_scm::driver::{SyncLoop, TickReport};
use lanternfish_scm::fetch::{
    MARKER, marker_repo_key, mirror_dir, mirror_object_bytes, mirror_temp_bytes,
};
use lanternfish_scm::gitx::{GitCred, GitOptions};
use lanternfish_scm::guard::GuardMode;
use lanternfish_scm::model::{HostId, HostRepoId, RepoKey, RepoMeta, UnixMillis, Visibility};
use lanternfish_scm::reconcile::Reconciler;
use lanternfish_scm::schedule::{ScheduleConfig, Scheduler};
use lanternfish_scm::store::{HostRecord, RepoRefState, RepoState, Sinks, Store};
use rand::{Rng, SeedableRng};

const REPO: &str = "plain/w";
const SMALL_CAP: u64 = 16 << 10;

fn test_git(root: &Path) -> GitOptions {
    let mut o = GitOptions::new(root.join("tmp"));
    o.extra_config.push("protocol.file.allow=always".into());
    o
}

struct World {
    root: PathBuf,
    remote: Remote,
    policy: PathBuf,
    cfg: Config,
    key: RepoKey,
    main: String,
}

impl World {
    fn mirror(&self) -> PathBuf {
        mirror_dir(&self.cfg.mirrors_root(), &self.key)
    }

    fn store(&self) -> Store {
        Store::open(&self.cfg.store_path()).unwrap()
    }

    fn state(&self) -> RepoState {
        self.store().repo(&self.key).unwrap().unwrap().state
    }

    /// The policy cap (`None`: no policy cap).
    fn set_cap(&self, cap: Option<&str>) {
        let text = cap.map_or(String::new(), |c| {
            format!("[default.budget]\nmax_mirror_bytes = \"{c}\"\n")
        });
        std::fs::write(&self.policy, text).unwrap();
    }

    /// One sync round of the host, its scheduler resumed from the store;
    /// every reconcile must work.
    fn sync(&self) -> TickReport {
        let r = self.sync_any();
        assert!(r.failed.is_empty(), "{r:?}");
        r
    }

    /// [`World::sync`], failures allowed.
    fn sync_any(&self) -> TickReport {
        let hs = HostSync::plain(&self.cfg, &self.cfg.hosts[0], test_git(&self.root)).unwrap();
        let mut store = self.store();
        let now = UnixMillis::now();
        let keys = inventory(&mut store, &hs, now).unwrap();
        revive(&mut store, &keys, now).unwrap();
        let mut lp = SyncLoop {
            reconciler: Reconciler {
                host: hs.host(),
                identity: &hs.identity,
                policy: &hs.policy,
                advertiser: &hs.advertiser,
                fetcher: &hs.fetcher,
                cred: GitCred::none(),
                cfg: hs.reconcile,
                hook: None,
                pr_sources: None,
                location: None,
            },
            scheduler: Scheduler::new(hs.schedule, 1),
            budget: plain_budget().unwrap(),
        };
        lp.load(&store, now).unwrap();
        let wake = Wake::default();
        let sinks = Sinks {
            refs: &wake,
            repos: &wake,
            acl: &wake,
        };
        lp.tick(&mut store, &sinks, now, 1000).unwrap()
    }

    /// The facts the serve role's disclosures key on for this repository.
    fn facts(&self) -> RepoRefState {
        self.store().ref_state().unwrap().remove(&self.key).unwrap()
    }

    /// Whether the persisted schedule makes the repository due now.
    fn due_now(&self) -> bool {
        let mut s = Scheduler::new(ScheduleConfig::default(), 1);
        s.load(self.store().schedule_rows_for_host(&self.key.host).unwrap());
        s.due(UnixMillis::now()).iter().any(|d| d.repo == self.key)
    }

    fn drop_reason(&self, name: &str) -> Option<String> {
        self.store()
            .dropped_refs(&self.key)
            .unwrap()
            .into_iter()
            .find(|(n, _)| n == name)
            .map(|(_, r)| r.as_str().to_string())
    }

    /// The outbox's repo events of kind `kind`.
    fn events(&self, kind: &str) -> usize {
        let c = rusqlite::Connection::open(self.cfg.store_path()).unwrap();
        c.query_row(
            "SELECT COUNT(*) FROM outbox WHERE kind = 'repo' AND payload_json LIKE ?1",
            [format!("%\"kind\":\"{kind}\"%")],
            |r| r.get::<_, i64>(0),
        )
        .unwrap() as usize
    }

    fn run(&self, delete_mirror: bool, now: UnixMillis) -> anyhow::Result<serde_json::Value> {
        run_cfg(&self.cfg, REPO, delete_mirror, now)
    }

    /// The rows the command may change, and the tables next to them.
    fn rows(&self) -> Vec<String> {
        // Read only in effect (no statement writes); a read-only open of
        // a WAL database would need its `-shm` file to exist.
        let c = rusqlite::Connection::open(self.cfg.store_path()).unwrap();
        let mut out = Vec::new();
        for t in [
            "repo",
            "schedule",
            "acl_epoch",
            "acl_unit",
            "ref_tip",
            "ref_tip_left",
            "ref_dropped",
            "delete_hold",
            "repo_sync_error",
            "repo_sync_hold",
            "outbox",
            "perm_snapshot",
            "perm_grant",
            "explicit_grant",
            "account_link",
            "suspension",
            "sweep",
            "store_meta",
        ] {
            let mut st = c.prepare(&format!("SELECT * FROM {t} ORDER BY 1")).unwrap();
            let n = st.column_count();
            let mut q = st.query([]).unwrap();
            while let Some(r) = q.next().unwrap() {
                let vals: Vec<String> = (0..n)
                    .map(|i| format!("{:?}", r.get_ref(i).unwrap()))
                    .collect();
                out.push(format!("{t}: {}", vals.join("|")));
            }
        }
        assert!(out.iter().any(|r| r.starts_with("repo: ")));
        out
    }

    /// Files the command writes beside the store and the mirror.
    fn leftovers(&self) -> Vec<String> {
        let mut out = Vec::new();
        for dir in [
            self.cfg.store_path().parent().unwrap().to_path_buf(),
            self.mirror().parent().unwrap().to_path_buf(),
        ] {
            for e in std::fs::read_dir(&dir).unwrap() {
                let n = e.unwrap().file_name().to_string_lossy().into_owned();
                if n.contains(".unquarantine-") {
                    out.push(n);
                }
            }
        }
        out
    }
}

/// Run the command in process. A child process forked by a concurrent
/// test before its `exec` holds a copy of every open descriptor, the
/// data_dir lock of this test's previous run included, so the lock can read
/// as held for a moment after that run returned: retry that refusal
/// briefly (a lock this test really holds stays held throughout).
fn run_cfg(
    cfg: &Config,
    repo: &str,
    delete_mirror: bool,
    now: UnixMillis,
) -> anyhow::Result<serde_json::Value> {
    let req = Request {
        repo: repo.into(),
        delete_mirror,
    };
    let mut tries = 0;
    loop {
        let r = unquarantine(cfg, &req, now);
        match &r {
            Err(e) if tries < 40 && format!("{e:#}").contains(".lock is held:") => {
                tries += 1;
                std::thread::sleep(std::time::Duration::from_millis(25));
            }
            _ => return r,
        }
    }
}

fn config(root: &Path, url: &str, policy: &Path) -> Config {
    config_with(root, url, policy, "")
}

/// [`config`] with `extra` TOML appended (another host).
fn config_with(root: &Path, url: &str, policy: &Path, extra: &str) -> Config {
    let t = format!(
        r#"
data_dir = "{data}"
[serve]
listen = "127.0.0.1:0"
[auth]
mode = "static"
static_tokens = "/nonexistent"
[[host]]
id = "local"
kind = "plain_git"
display = "plain"
base_url = "file:///"
policy_file = "{policy}"
[[host.repo]]
path = "w"
url = "{url}"
[[principal]]
id = "alice"
{extra}"#,
        data = root.join("data").display(),
        policy = policy.display(),
    );
    // Parsed, not validated: validation refuses `file://`.
    Config::parse(&t).unwrap()
}

/// An empty world: the remote, the config, a `0700` data_dir, no store.
fn bare(root: &Path) -> World {
    let remote = Remote::init(&root.join("remotes/w.git"));
    let url = format!("file://{}", remote.dir.display());
    let policy = root.join("policy.toml");
    std::fs::write(&policy, "").unwrap();
    let cfg = config(root, &url, &policy);
    std::fs::DirBuilder::new()
        .mode(0o700)
        .create(&cfg.data_dir)
        .unwrap();
    let key = RepoKey::new(HostId::new("local").unwrap(), HostRepoId::new(url).unwrap());
    World {
        root: root.to_path_buf(),
        remote,
        policy,
        cfg,
        key,
        main: String::new(),
    }
}

/// Synced once, active, both refs stored.
fn active(root: &Path) -> World {
    let mut w = bare(root);
    let main = w.remote.commit(None, &[("a.txt", "lft_small_main")]);
    w.remote.set_ref("refs/heads/main", &main);
    let mut rng = rand_chacha::ChaCha8Rng::seed_from_u64(50);
    let big: String = (0..64 * 1024)
        .map(|_| format!("{:02x}", rng.random::<u8>()))
        .collect();
    let b = w.remote.commit(Some(&main), &[("big.txt", &big)]);
    w.remote.set_ref("refs/heads/big", &b);
    {
        let mut st = w.store();
        identity::apply(&mut st, &w.cfg, &NoResolver, UnixMillis::now()).unwrap();
    }
    let r = w.sync();
    assert!(r.reconciled.iter().any(|(k, _)| k == &w.key), "{r:?}");
    assert_eq!(w.state(), RepoState::Active);
    assert!(
        mirror_object_bytes(&w.mirror()) > SMALL_CAP,
        "the fixture is larger than the cap the worlds set"
    );
    w.main = main;
    w
}

/// Active, then quarantined by a real fetch over a 16 KiB policy cap.
fn quarantined(root: &Path) -> World {
    let mut w = active(root);
    w.set_cap(Some("16KiB"));
    let next = w
        .remote
        .commit(Some(&w.main), &[("a.txt", "lft_small_main_2")]);
    w.remote.set_ref("refs/heads/main", &next);
    // A ref the quarantine keeps from ever being stored (`repo_cap`).
    w.remote.set_ref("refs/heads/feature", &next);
    w.main = next;
    // The poll comes due (the test does not wait out the interval).
    {
        let mut st = w.store();
        for mut r in st.schedule_rows_for_host(&w.key.host).unwrap() {
            r.next_due = UnixMillis(0);
            st.put_schedule(&r).unwrap();
        }
    }
    let r = w.sync();
    assert_eq!(r.quarantined, vec![w.key.clone()], "{r:?}");
    assert_eq!(w.state(), RepoState::Quarantined);
    assert!(mirror_object_bytes(&w.mirror()) > SMALL_CAP);
    assert_eq!(
        w.drop_reason("refs/heads/feature").as_deref(),
        Some("repo_cap")
    );
    // Parked: the persisted schedule alone would never fetch it now.
    assert!(!w.due_now());
    w
}

fn tmp() -> tempfile::TempDir {
    tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).unwrap()
}

/// (a) Under the cap (the operator raised it): no mirror deleted; state,
/// schedule, overdue interval and epoch changed in one go; a backup
/// exists; the next sync round, scheduled from the store, fetches it and
/// it is active and synced.
#[test]
fn under_the_cap_it_is_active_due_and_syncs_again() {
    let d = tmp();
    let w = quarantined(d.path());
    w.set_cap(Some("1MiB"));
    let epoch = w.store().acl_epoch().unwrap();
    let now = UnixMillis::now();

    let v = w.run(false, now).unwrap();
    assert_eq!(v["repo"], REPO);
    assert_eq!(v["host"], "local");
    assert_eq!(v["previous_state"], "quarantined");
    assert_eq!(v["state"], "active");
    assert_eq!(v["mirror_deleted"], false);
    assert_eq!(v["cap_bytes"], 1u64 << 20);
    assert_eq!(
        v["mirror_bytes"].as_u64().unwrap(),
        mirror_object_bytes(&w.mirror())
    );
    let backup = backup_path(&w.cfg, now);
    assert_eq!(v["backup"], backup.display().to_string());
    lanternfish_scm::store::integrity_check(&backup).unwrap();
    assert!(v["next"].as_str().unwrap().contains("next sync round"));
    assert!(!v.to_string().contains("file://"), "no clone URL: {v}");

    let st = w.store();
    assert_eq!(st.repo(&w.key).unwrap().unwrap().state, RepoState::Active);
    assert!(st.acl_epoch().unwrap() > epoch, "the epoch is bumped");
    assert_eq!(v["acl_epoch"], st.acl_epoch().unwrap());
    let row = st
        .schedule_rows_for_host(&w.key.host)
        .unwrap()
        .into_iter()
        .find(|r| r.repo == w.key)
        .unwrap();
    assert_eq!(row.next_due, UnixMillis(0));
    assert_eq!(row.interval_s, 0.0, "the parked 8 h interval is gone");
    drop(st);
    // MEDIUM-1: the repo stores refs, so the never-stored ref keeps its
    // still-true `repo_cap` disclosure until a fetch succeeds.
    assert_eq!(
        w.drop_reason("refs/heads/feature").as_deref(),
        Some("repo_cap")
    );
    // No outbox event: an older daemon could not decode a new kind.
    assert_eq!(w.events("unquarantined"), 0);
    // What the overdue rule (A3) reads: a last check and interval 0, so the
    // deadline is that check + 300 s.
    let f = w.facts();
    let poll = f.poll.unwrap();
    assert_eq!(poll.interval_s, Some(0.0));
    assert!(poll.last_poll_at.is_some());
    assert!(f.tips.contains_key("refs/heads/main"));
    assert!(w.mirror().join(MARKER).is_file(), "mirror kept");
    assert!(w.due_now());

    let r = w.sync();
    assert!(r.reconciled.iter().any(|(k, _)| k == &w.key), "{r:?}");
    assert!(r.quarantined.is_empty(), "{r:?}");
    let st = w.store();
    assert_eq!(st.repo(&w.key).unwrap().unwrap().state, RepoState::Active);
    let tips = st.ref_tips(&w.key).unwrap();
    assert_eq!(tips["refs/heads/main"].oid.as_str(), w.main);
    assert!(tips.contains_key("refs/heads/big"));
    assert!(tips.contains_key("refs/heads/feature"));
    assert_eq!(
        w.drop_reason("refs/heads/feature"),
        None,
        "replaced by the fetch"
    );
    let row = st
        .schedule_rows_for_host(&w.key.host)
        .unwrap()
        .into_iter()
        .find(|r| r.repo == w.key)
        .unwrap();
    assert!(
        row.last_poll_at.is_some() && row.interval_s > 0.0,
        "{row:?}"
    );
    assert!(!w.due_now(), "replanned by the successful reconcile");
}

/// (b) Still over the cap without the flag: refused, nothing changed, no
/// backup. (c) Once the big ref is gone on the host, `--delete-mirror`
/// removes exactly that mirror, and the next sync re-clones it under the
/// cap.
#[test]
fn over_the_cap_needs_the_flag_and_then_reclones() {
    let d = tmp();
    let w = quarantined(d.path());
    w.remote.delete_ref("refs/heads/big");
    let before = w.rows();
    let bytes = mirror_object_bytes(&w.mirror());

    let e = format!("{:#}", w.run(false, UnixMillis::now()).unwrap_err());
    assert!(
        e.contains(&format!(
            "its mirror is {bytes} bytes against a cap of {SMALL_CAP} bytes"
        )) && e.contains("would be quarantined again")
            && e.contains("--delete-mirror")
            && e.contains("nothing was changed")
            && !e.contains('\n'),
        "{e}"
    );
    assert_eq!(w.rows(), before);
    assert!(w.leftovers().is_empty(), "{:?}", w.leftovers());
    assert!(w.mirror().join(MARKER).is_file());

    let lock = lanternfish_core::lease::lock_path(&w.mirror());
    let lock_existed = lock.exists();
    let now = UnixMillis::now();
    let v = w.run(true, now).unwrap();
    assert_eq!(v["mirror_deleted"], true);
    assert_eq!(v["mirror_bytes"], bytes);
    assert_eq!(v["cap_bytes"], SMALL_CAP);
    assert!(backup_path(&w.cfg, now).is_file());
    assert!(!w.mirror().exists(), "mirror removed");
    // The serve role binds a served repo only through its mirror marker:
    // none now, so the old generation's entry is unbound until a sync
    // recreates the mirror.
    assert_eq!(marker_repo_key(&w.mirror()), None);
    assert_eq!(w.events("unquarantined"), 0);
    assert_eq!(
        w.leftovers(),
        vec![
            backup_path(&w.cfg, now)
                .file_name()
                .unwrap()
                .to_string_lossy()
                .into_owned()
        ],
        "nothing left aside"
    );
    assert_eq!(lock.exists(), lock_existed, "the lease file is left alone");
    assert_eq!(w.state(), RepoState::Active);
    assert!(w.due_now());

    let r = w.sync();
    assert!(r.reconciled.iter().any(|(k, _)| k == &w.key), "{r:?}");
    assert!(r.quarantined.is_empty(), "{r:?}");
    assert_eq!(w.state(), RepoState::Active);
    assert_eq!(marker_repo_key(&w.mirror()).as_ref(), Some(&w.key));
    assert!(mirror_object_bytes(&w.mirror()) <= SMALL_CAP);
    assert_eq!(
        w.store().ref_tips(&w.key).unwrap()["refs/heads/main"]
            .oid
            .as_str(),
        w.main
    );
}

/// (d) Refused while a daemon process holds the `data_dir` lock.
#[test]
fn refused_while_a_daemon_runs() {
    let d = tmp();
    let w = quarantined(d.path());
    w.set_cap(Some("1MiB"));
    let before = w.rows();
    let held = lock_data_dir(&w.cfg.data_dir, LockMode::Shared).unwrap();
    let e = format!("{:#}", w.run(true, UnixMillis::now()).unwrap_err());
    assert!(
        e.contains(".lock is held") && e.contains("stop every daemon process"),
        "{e}"
    );
    assert_eq!(w.rows(), before);
    assert!(w.leftovers().is_empty());
    assert!(w.mirror().join(MARKER).is_file());
    drop(held);
    w.run(false, UnixMillis::now()).unwrap();
}

/// (e) An active repository, an unknown one, and a data_dir with no
/// store: refused, the state named, nothing changed.
#[test]
fn refuses_what_is_not_quarantined() {
    let d = tmp();
    let w = bare(d.path());
    let e = format!("{:#}", w.run(false, UnixMillis::now()).unwrap_err());
    assert!(e.contains("no store at"), "{e}");
    assert!(!w.cfg.store_path().exists(), "no store created");

    let d = tmp();
    let w = active(d.path());
    let before = w.rows();
    let e = format!("{:#}", w.run(true, UnixMillis::now()).unwrap_err());
    assert!(
        e.contains(&format!("repository {REPO} is active, not quarantined")),
        "{e}"
    );
    let e = format!(
        "{:#}",
        run_cfg(&w.cfg, "plain/nope", false, UnixMillis::now()).unwrap_err()
    );
    assert!(e.contains("no repository plain/nope"), "{e}");
    assert_eq!(w.rows(), before);
    assert!(w.leftovers().is_empty());
}

/// (f) The backup cannot be written (its path is taken): nothing changed,
/// the mirror kept even with `--delete-mirror`.
#[test]
fn a_failed_backup_changes_nothing() {
    let d = tmp();
    let w = quarantined(d.path());
    w.remote.delete_ref("refs/heads/big");
    let now = UnixMillis::now();
    let taken = backup_path(&w.cfg, now);
    std::fs::write(&taken, "not a backup").unwrap();
    let before = w.rows();
    let e = format!("{:#}", w.run(true, now).unwrap_err());
    assert!(
        e.contains("backing up") && e.contains("nothing was changed"),
        "{e}"
    );
    assert_eq!(w.rows(), before);
    assert_eq!(std::fs::read_to_string(&taken).unwrap(), "not a backup");
    assert!(w.mirror().join(MARKER).is_file(), "mirror kept");
    assert_eq!(w.state(), RepoState::Quarantined);
}

/// (g) A mirror path that is a symlink to a directory outside the mirrors
/// root is refused, with or without the flag; the target is untouched.
#[test]
fn a_symlinked_mirror_is_refused() {
    let d = tmp();
    let w = quarantined(d.path());
    let outside = d.path().join("outside.git");
    std::fs::rename(w.mirror(), &outside).unwrap();
    std::os::unix::fs::symlink(&outside, w.mirror()).unwrap();
    let before = w.rows();
    for flag in [true, false] {
        let e = format!("{:#}", w.run(flag, UnixMillis::now()).unwrap_err());
        assert!(e.contains("is a symlink; refusing"), "{e}");
    }
    assert_eq!(w.rows(), before);
    assert!(w.leftovers().is_empty());
    assert!(outside.join(MARKER).is_file(), "target untouched");
    assert!(
        std::fs::symlink_metadata(w.mirror())
            .unwrap()
            .file_type()
            .is_symlink()
    );
}

/// A repository quarantined on its first fetch has no stored ref, only the
/// quarantine's `repo_cap` drops, which the serve role would read as
/// "excluded, nothing to fetch later": the command deletes them with the
/// state change, and the next sync stores the refs.
#[test]
fn a_first_fetch_quarantine_loses_its_repo_cap_drops() {
    let d = tmp();
    let w = bare(d.path());
    w.set_cap(Some("16KiB"));
    let main = w.remote.commit(None, &[("a.txt", "lft_small_main")]);
    w.remote.set_ref("refs/heads/main", &main);
    let mut rng = rand_chacha::ChaCha8Rng::seed_from_u64(51);
    let big: String = (0..64 * 1024)
        .map(|_| format!("{:02x}", rng.random::<u8>()))
        .collect();
    let b = w.remote.commit(Some(&main), &[("big.txt", &big)]);
    w.remote.set_ref("refs/heads/big", &b);
    {
        let mut st = w.store();
        identity::apply(&mut st, &w.cfg, &NoResolver, UnixMillis::now()).unwrap();
    }
    let r = w.sync();
    assert_eq!(r.quarantined, vec![w.key.clone()], "{r:?}");
    let st = w.store();
    assert!(st.ref_tips(&w.key).unwrap().is_empty());
    assert!(
        st.dropped_refs(&w.key)
            .unwrap()
            .iter()
            .any(|(_, why)| why.as_str() == "repo_cap")
    );
    drop(st);

    w.remote.delete_ref("refs/heads/big");
    let v = w.run(true, UnixMillis::now()).unwrap();
    assert_eq!(v["state"], "active");
    let st = w.store();
    assert!(
        st.dropped_refs(&w.key)
            .unwrap()
            .iter()
            .all(|(_, why)| why.as_str() != "repo_cap"),
        "{:?}",
        st.dropped_refs(&w.key)
    );
    drop(st);
    // No tip, no drop, never checked: the serve role reads "not fetched
    // yet" (A1), no longer "excluded".
    let f = w.facts();
    assert!(f.tips.is_empty() && f.dropped.is_empty(), "{f:?}");
    assert_eq!(f.poll.and_then(|p| p.last_poll_at), None);

    let r = w.sync();
    assert!(r.reconciled.iter().any(|(k, _)| k == &w.key), "{r:?}");
    assert_eq!(w.state(), RepoState::Active);
    assert_eq!(
        w.store().ref_tips(&w.key).unwrap()["refs/heads/main"]
            .oid
            .as_str(),
        main
    );
}

/// L6: every other refusal, each with nothing changed and no backup: a
/// marker naming another repository, a store `mirror_path` that is not the
/// derived one, a symlinked host directory, a gone id, an id two hosts
/// share.
#[test]
fn other_refusals_change_nothing() {
    let refused = |w: &World, cfg: &Config, flag: bool, want: &str| {
        let before = w.rows();
        let e = format!(
            "{:#}",
            run_cfg(cfg, REPO, flag, UnixMillis::now()).unwrap_err()
        );
        assert!(e.contains(want) && !e.contains('\n'), "{e}");
        assert!(!e.contains("file://"), "no clone URL: {e}");
        assert_eq!(w.rows(), before);
        assert!(w.leftovers().is_empty(), "{:?}", w.leftovers());
    };

    // Marker of another repository.
    let d = tmp();
    let w = quarantined(d.path());
    let marker = w.mirror().join(MARKER);
    let original = std::fs::read(&marker).unwrap();
    std::fs::write(&marker, r#"{"repo_key":"local:file:///elsewhere.git"}"#).unwrap();
    refused(
        &w,
        &w.cfg,
        true,
        "does not carry this repository's mirror marker",
    );
    std::fs::write(&marker, &original).unwrap();

    // The store names another mirror path.
    let other = w.mirror().with_file_name("0000000000000000.git");
    w.store().set_mirror_path(&w.key, &other).unwrap();
    refused(&w, &w.cfg, true, "the store names its mirror");
    w.store().set_mirror_path(&w.key, &w.mirror()).unwrap();

    // The host directory is a symlink (to a copy outside the root).
    let host_dir = w.mirror().parent().unwrap().to_path_buf();
    let moved = d.path().join("outside-host");
    std::fs::rename(&host_dir, &moved).unwrap();
    std::os::unix::fs::symlink(&moved, &host_dir).unwrap();
    let before = w.rows();
    for flag in [true, false] {
        let e = format!("{:#}", w.run(flag, UnixMillis::now()).unwrap_err());
        assert!(e.contains("is a symlink or not a directory"), "{e}");
    }
    assert_eq!(w.rows(), before);
    assert!(
        moved
            .join(w.mirror().file_name().unwrap())
            .join(MARKER)
            .is_file()
    );
    std::fs::remove_file(&host_dir).unwrap();
    std::fs::rename(&moved, &host_dir).unwrap();

    // The same id on two configured hosts.
    let url2 = format!("file://{}", d.path().join("remotes/w2.git").display());
    let cfg2 = config_with(
        d.path(),
        &format!("file://{}", w.remote.dir.display()),
        &w.policy,
        &format!(
            "[[host]]\nid = \"other\"\nkind = \"plain_git\"\ndisplay = \"plain\"\n\
             base_url = \"file:///\"\n[[host.repo]]\npath = \"w\"\nurl = \"{url2}\"\n"
        ),
    );
    {
        let mut st = w.store();
        let other = HostId::new("other").unwrap();
        st.upsert_host(
            &HostRecord {
                id: other.clone(),
                base_url: "file:///".into(),
                caps: HostCaps::defaults(HostKind::PlainGit),
                guard_mode: GuardMode::FailClosed,
            },
            UnixMillis::now(),
        )
        .unwrap();
        st.upsert_repo(
            &RepoMeta {
                key: RepoKey::new(other, HostRepoId::new(url2.clone()).unwrap()),
                repo_id: REPO.into(),
                clone_url: url2.clone(),
                default_branch: None,
                visibility: Visibility::Private,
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
    refused(
        &w,
        &cfg2,
        false,
        "2 repositories have the id plain/w (hosts: local, other); refusing to guess",
    );

    // Gone.
    w.store()
        .set_repo_state(&w.key, RepoState::Gone, "test", UnixMillis::now())
        .unwrap();
    refused(
        &w,
        &w.cfg,
        true,
        "repository plain/w is gone, not quarantined",
    );
}

/// L6: `--delete-mirror` under the cap keeps the mirror.
#[test]
fn the_flag_under_the_cap_keeps_the_mirror() {
    let d = tmp();
    let w = quarantined(d.path());
    w.set_cap(Some("1MiB"));
    let v = w.run(true, UnixMillis::now()).unwrap();
    assert_eq!(v["mirror_deleted"], false);
    // No leftover copies, so nothing was removed despite the flag.
    assert_eq!(v["stale_asides"], serde_json::json!([]));
    assert_eq!(v["stale_asides_removed"], false);
    assert!(v["mirror_bytes"].as_u64().unwrap() <= 1 << 20);
    assert_eq!(marker_repo_key(&w.mirror()).as_ref(), Some(&w.key));
    assert_eq!(w.state(), RepoState::Active);
}

/// R75: a killed fetch's temporary pack is not objects. With every daemon
/// stopped it is dead, and the next fetch removes it before it counts, so
/// it neither makes the command refuse nor needs `--delete-mirror`; the
/// command itself only measures it (a refusal changes nothing).
#[test]
fn a_dead_temporary_pack_does_not_count_toward_the_cap() {
    let d = tmp();
    let w = quarantined(d.path());
    w.set_cap(Some("1MiB"));
    let objects_only = mirror_object_bytes(&w.mirror());
    let tmp_pack = w.mirror().join("objects/pack/tmp_pack_Ab12Cd");
    std::fs::write(&tmp_pack, vec![0u8; 2 << 20]).unwrap();
    // Older than the sync's stale age, as a file from before the restart.
    std::fs::File::options()
        .write(true)
        .open(&tmp_pack)
        .unwrap()
        .set_modified(std::time::SystemTime::now() - std::time::Duration::from_secs(3600))
        .unwrap();
    assert!(mirror_object_bytes(&w.mirror()) > 1 << 20);
    assert_eq!(mirror_temp_bytes(&w.mirror()), 2 << 20);

    let v = w.run(false, UnixMillis::now()).unwrap();
    assert_eq!(v["state"], "active");
    assert_eq!(v["mirror_deleted"], false);
    assert_eq!(v["mirror_bytes"].as_u64().unwrap(), objects_only);
    assert!(tmp_pack.exists(), "measured, not removed");

    let r = w.sync();
    assert!(r.quarantined.is_empty(), "{r:?}");
    assert!(r.reconciled.iter().any(|(k, _)| k == &w.key), "{r:?}");
    assert_eq!(w.state(), RepoState::Active);
    assert!(!tmp_pack.exists(), "removed by the fetch");
    assert!(mirror_object_bytes(&w.mirror()) <= 1 << 20);
}

/// After the command, a failing fetch keeps what the overdue rule reads
/// (interval 0, the old last check): still disclosed as behind.
#[test]
fn a_failing_fetch_after_the_command_stays_overdue() {
    let d = tmp();
    let w = quarantined(d.path());
    w.set_cap(Some("1MiB"));
    let last = w.facts().poll.unwrap().last_poll_at;
    w.run(false, UnixMillis::now()).unwrap();
    // The code host goes away.
    let away = d.path().join("remotes/away.git");
    std::fs::rename(&w.remote.dir, &away).unwrap();
    let r = w.sync_any();
    assert_eq!(r.failed.len(), 1, "{r:?}");
    let poll = w.facts().poll.unwrap();
    assert_eq!(poll.interval_s, Some(0.0), "{poll:?}");
    assert_eq!(poll.last_poll_at, last);
    assert_eq!(poll.consecutive_failures, 1);
    assert_eq!(w.state(), RepoState::Active);
}

/// L1: a run killed between moving the mirror aside and its store change.
/// Run again without the flag: it proceeds (the mirror is gone, so nothing
/// is over the cap), says the clone is gone, lists the copy and leaves it;
/// the next sync re-clones. With the flag, a half-removed copy is removed.
#[test]
fn an_interrupted_delete_is_recovered() {
    let aside_of = |w: &World| {
        let mut a = w.mirror().into_os_string();
        a.push(".unquarantine-1");
        PathBuf::from(a)
    };

    let d = tmp();
    let w = quarantined(d.path());
    w.remote.delete_ref("refs/heads/big");
    let aside = aside_of(&w);
    std::fs::rename(w.mirror(), &aside).unwrap();
    let now = UnixMillis::now();
    let v = w.run(false, now).unwrap();
    assert_eq!(v["mirror_deleted"], true, "{v}");
    assert_eq!(v["mirror_bytes"], 0);
    assert_eq!(
        v["stale_asides"],
        serde_json::json!([aside.display().to_string()])
    );
    assert_eq!(v["stale_asides_removed"], false);
    assert!(v["next"].as_str().unwrap().contains("re-clones"), "{v}");
    assert!(
        v["next"].as_str().unwrap().contains("delete them by hand"),
        "{v}"
    );
    assert!(aside.join(MARKER).is_file(), "left in place");
    assert_eq!(w.state(), RepoState::Active);
    let r = w.sync();
    assert!(r.reconciled.iter().any(|(k, _)| k == &w.key), "{r:?}");
    assert_eq!(marker_repo_key(&w.mirror()).as_ref(), Some(&w.key));

    let d = tmp();
    let w = quarantined(d.path());
    w.remote.delete_ref("refs/heads/big");
    let aside = aside_of(&w);
    std::fs::rename(w.mirror(), &aside).unwrap();
    // The removal had begun: the marker is gone already.
    std::fs::remove_file(aside.join(MARKER)).unwrap();
    let v = w.run(true, UnixMillis::now()).unwrap();
    assert_eq!(v["mirror_deleted"], true);
    assert_eq!(v["stale_asides_removed"], true);
    assert!(!aside.exists(), "removed");
    assert_eq!(w.state(), RepoState::Active);
}

/// L1: a moved-aside copy that is a symlink out of the mirrors root is
/// refused with the flag, and its target untouched.
#[test]
fn a_symlinked_aside_is_refused() {
    let d = tmp();
    let w = quarantined(d.path());
    let outside = d.path().join("outside-aside");
    std::fs::create_dir_all(&outside).unwrap();
    std::fs::write(outside.join("keep"), "x").unwrap();
    let mut aside = w.mirror().into_os_string();
    aside.push(".unquarantine-7");
    std::os::unix::fs::symlink(&outside, PathBuf::from(&aside)).unwrap();
    let before = w.rows();
    let e = format!("{:#}", w.run(true, UnixMillis::now()).unwrap_err());
    assert!(
        e.contains("is a symlink or not a directory; refusing"),
        "{e}"
    );
    assert_eq!(w.rows(), before);
    assert!(outside.join("keep").is_file());
    assert!(w.mirror().join(MARKER).is_file());
}
