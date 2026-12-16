//! TM-G8 end to end in the sync layer: corrupt objects built in the test
//! with `git hash-object --literally`, served over `file://` (tests only),
//! fetched through the hardened fetcher and the sync loop.

use std::collections::BTreeMap;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};

use crate::advertise::{AdvertCaps, GitAdvertiser};
use crate::driver::SyncLoop;
use crate::error::HostError;
use crate::fetch::{FetchOutcome, FetcherConfig, HardenedFetcher, MirrorHandle, RefFetcher};
use crate::fsck::{FsckPolicy, FsckSkip};
use crate::gitx::GitCred;
use crate::hosts::plain_git::{BUCKET, PlainGitHost, PlainGitRepo, sync_inventory};
use crate::model::{DropReason, HostId, HostRepoId, RepoKey, RepoMeta, UnixMillis, Visibility};
use crate::reconcile::{ReconcileConfig, Reconciler};
use crate::schedule::{ScheduleConfig, Scheduler};
use crate::store::{Sinks, Store};
use crate::testgit::{Remote, opts};
use crate::testkit;

/// Run git in `dir` with optional stdin; stdout trimmed.
fn git(dir: &Path, args: &[&str], stdin: Option<&[u8]>) -> String {
    let mut c: Command = lanternfish_core::git::git_cmd(dir);
    c.args(args)
        .stdin(if stdin.is_some() {
            Stdio::piped()
        } else {
            Stdio::null()
        })
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut child = c.spawn().unwrap();
    if let Some(b) = stdin {
        child.stdin.take().unwrap().write_all(b).unwrap();
    }
    let out = child.wait_with_output().unwrap();
    assert!(
        out.status.success(),
        "{args:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8(out.stdout).unwrap().trim().to_string()
}

fn raw(dir: &Path, ty: &str, body: &[u8]) -> String {
    git(
        dir,
        &["hash-object", "-t", ty, "-w", "--literally", "--stdin"],
        Some(body),
    )
}

fn hex(s: &str) -> Vec<u8> {
    (0..s.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(&s[i..i + 2], 16).unwrap())
        .collect()
}

/// A raw tree of `(mode, name, oid)` entries in the order given.
fn tree(dir: &Path, entries: &[(&str, &str, &str)]) -> String {
    let mut b = Vec::new();
    for (mode, name, oid) in entries {
        b.extend_from_slice(format!("{mode} {name}\0").as_bytes());
        b.extend(hex(oid));
    }
    raw(dir, "tree", &b)
}

/// A raw commit of `tree` with the given timezone (synthetic identity).
fn commit(dir: &Path, tree: &str, parent: Option<&str>, tz: &str, msg: &str) -> String {
    let mut b = format!("tree {tree}\n");
    if let Some(p) = parent {
        b.push_str(&format!("parent {p}\n"));
    }
    b.push_str(&format!(
        "author Fixture <fixture@example.test> 1700000000 {tz}\n\
         committer Fixture <fixture@example.test> 1700000000 {tz}\n\n{msg}\n"
    ));
    raw(dir, "commit", b.as_bytes())
}

/// The fixture's corrupt commits.
struct Bad {
    dotgit: String,
    dotgit_tree: String,
    dup: String,
    badtz: String,
}

fn bad_commits(r: &Remote, parent: &str) -> Bad {
    let blob = git(&r.dir, &["hash-object", "-w", "--stdin"], Some(b"hi\n"));
    let dotgit_tree = tree(&r.dir, &[("100644", ".git", &blob)]);
    let dup_tree = tree(&r.dir, &[("100644", "a", &blob), ("100644", "a", &blob)]);
    let ok_tree = tree(&r.dir, &[("100644", "ok", &blob)]);
    Bad {
        dotgit: commit(&r.dir, &dotgit_tree, Some(parent), "+0000", "dotgit"),
        dotgit_tree,
        dup: commit(&r.dir, &dup_tree, Some(parent), "+0000", "dup"),
        badtz: commit(&r.dir, &ok_tree, Some(parent), "+99999", "badtz"),
    }
}

fn key(s: &str) -> RepoKey {
    RepoKey::new(HostId::new("plain").unwrap(), HostRepoId::new(s).unwrap())
}

fn fetcher(root: &Path, fsck: FsckPolicy) -> HardenedFetcher {
    let mut cfg = FetcherConfig::new(root.join("mirrors"), opts(&root.join("tmp")));
    cfg.stale_lock_age = std::time::Duration::ZERO;
    cfg.fsck = fsck;
    HardenedFetcher::new(cfg)
}

/// Every file under `objects/` (names only) and every ref.
fn state(m: &MirrorHandle, f: &HardenedFetcher) -> (Vec<PathBuf>, BTreeMap<String, String>) {
    let mut files = Vec::new();
    let mut stack = vec![m.dir.join("objects")];
    while let Some(d) = stack.pop() {
        for e in std::fs::read_dir(&d).unwrap().flatten() {
            if e.file_type().unwrap().is_dir() {
                stack.push(e.path());
            } else {
                files.push(e.path());
            }
        }
    }
    files.sort();
    let refs = f
        .local_tips(m)
        .unwrap()
        .into_iter()
        .map(|(n, t)| (n, t.tip.oid.as_str().to_string()))
        .collect();
    (files, refs)
}

fn meta(path: &str) -> RepoMeta {
    RepoMeta {
        key: key(path),
        repo_id: format!("plain/{path}"),
        clone_url: String::new(),
        default_branch: None,
        visibility: Visibility::Private,
        archived: false,
        disabled: false,
        fork_of: None,
        repository_access_private: false,
        guest_audience: Default::default(),
        etag: None,
        updated_at: None,
    }
}

/// `hasDotgit` is refused before any ref moves: the mirror's refs and its
/// object files are exactly as before, and no temporary pack is left.
#[test]
fn a_tree_with_dotgit_is_refused_and_the_mirror_is_unchanged() {
    let d = tempfile::tempdir().unwrap();
    let r = Remote::init(&d.path().join("remote.git"));
    let good = r.advance("refs/heads/main");
    let f = fetcher(d.path(), FsckPolicy::default());
    let m = f.ensure_mirror(&key("a")).unwrap();
    let _l = f.lock(&m).unwrap();
    let main = vec!["refs/heads/main".to_string()];
    f.fetch_refs(&m, &r.url(), &main, &GitCred::none(), u64::MAX)
        .unwrap();
    let before = state(&m, &f);
    assert_eq!(before.1["refs/heads/main"], good);
    let bad = bad_commits(&r, &good);
    r.set("refs/heads/main", &bad.dotgit);
    let e = f
        .fetch_refs(&m, &r.url(), &main, &GitCred::none(), u64::MAX)
        .unwrap_err();
    assert_eq!(
        e,
        HostError::ObjectCheck {
            msg_id: "hasDotgit".into(),
            object: bad.dotgit_tree.clone()
        }
    );
    assert_eq!(state(&m, &f), before, "refs and objects unchanged");
    // Never downgradable, even by a matching fsck_skip of another id.
    let lax = fetcher(
        &d.path().join("lax"),
        FsckPolicy {
            enabled: true,
            skip: vec![FsckSkip::new("**", &["duplicateEntries".into()]).unwrap()],
        },
    );
    let m2 = lax.ensure_mirror(&key("a")).unwrap();
    assert!(matches!(
        lax.fetch_refs_for(&m2, &meta("a"), &r.url(), &main, &GitCred::none(), u64::MAX),
        Err(HostError::ObjectCheck { .. })
    ));
}

/// Duplicate tree entries are refused by default and accepted for a repo
/// a matching `fsck_skip` covers (and only that repo); a malformed
/// timezone is accepted by default (a built-in downgrade); with the check
/// off, everything is accepted.
#[test]
fn duplicate_entries_need_fsck_skip_and_bad_timezone_passes() {
    let d = tempfile::tempdir().unwrap();
    let r = Remote::init(&d.path().join("remote.git"));
    let good = r.advance("refs/heads/main");
    let bad = bad_commits(&r, &good);
    r.set("refs/heads/dup", &bad.dup);
    r.set("refs/heads/tz", &bad.badtz);
    let dup = vec!["refs/heads/dup".to_string()];
    let tz = vec!["refs/heads/tz".to_string()];
    let policy = FsckPolicy {
        enabled: true,
        skip: vec![FsckSkip::new("legacy/**", &["duplicateEntries".into()]).unwrap()],
    };
    let f = fetcher(d.path(), policy);
    let m = f.ensure_mirror(&key("team/new")).unwrap();
    let e = f
        .fetch_refs_for(
            &m,
            &meta("team/new"),
            &r.url(),
            &dup,
            &GitCred::none(),
            u64::MAX,
        )
        .unwrap_err();
    assert!(
        matches!(&e, HostError::ObjectCheck { msg_id, .. } if msg_id == "duplicateEntries"),
        "{e}"
    );
    let m2 = f.ensure_mirror(&key("legacy/old")).unwrap();
    assert_eq!(
        f.fetch_refs_for(
            &m2,
            &meta("legacy/old"),
            &r.url(),
            &dup,
            &GitCred::none(),
            u64::MAX
        )
        .unwrap(),
        FetchOutcome::Done
    );
    assert_eq!(
        f.fetch_refs(&m, &r.url(), &tz, &GitCred::none(), u64::MAX)
            .unwrap(),
        FetchOutcome::Done
    );
    let off = fetcher(
        &d.path().join("off"),
        FsckPolicy {
            enabled: false,
            skip: vec![],
        },
    );
    let m3 = off.ensure_mirror(&key("team/new")).unwrap();
    assert_eq!(
        off.fetch_refs(&m3, &r.url(), &dup, &GitCred::none(), u64::MAX)
            .unwrap(),
        FetchOutcome::Done
    );
}

/// A fetcher that counts fetches.
struct Counting<'a> {
    inner: &'a HardenedFetcher,
    fetches: AtomicUsize,
}

impl RefFetcher for Counting<'_> {
    fn ensure_mirror(&self, key: &RepoKey) -> Result<MirrorHandle, HostError> {
        self.inner.ensure_mirror(key)
    }
    fn lock(&self, m: &MirrorHandle) -> Result<crate::fetch::MirrorLock, HostError> {
        self.inner.lock(m)
    }
    fn local_tips(
        &self,
        m: &MirrorHandle,
    ) -> Result<BTreeMap<String, crate::fetch::LocalTip>, HostError> {
        self.inner.local_tips(m)
    }
    fn fetch_refs(
        &self,
        m: &MirrorHandle,
        url: &str,
        refs: &[String],
        cred: &GitCred,
        max_bytes: u64,
    ) -> Result<FetchOutcome, HostError> {
        self.fetches.fetch_add(1, Ordering::SeqCst);
        self.inner.fetch_refs(m, url, refs, cred, max_bytes)
    }
    fn fetch_refs_for(
        &self,
        m: &MirrorHandle,
        repo: &RepoMeta,
        url: &str,
        refs: &[String],
        cred: &GitCred,
        max_bytes: u64,
    ) -> Result<FetchOutcome, HostError> {
        self.fetches.fetch_add(1, Ordering::SeqCst);
        self.inner
            .fetch_refs_for(m, repo, url, refs, cred, max_bytes)
    }
    fn delete_local_refs(&self, m: &MirrorHandle, refs: &[String]) -> Result<(), HostError> {
        self.inner.delete_local_refs(m, refs)
    }
    fn ensure_lossless_refs(&self, m: &MirrorHandle) -> Result<bool, HostError> {
        self.inner.ensure_lossless_refs(m)
    }
}

struct NullSinks;
impl crate::sink::RefChangeSink for NullSinks {
    fn deliver(&self, _b: &[crate::model::RefChange]) -> anyhow::Result<()> {
        Ok(())
    }
}
impl crate::sink::RepoEventSink for NullSinks {
    fn deliver(&self, _b: &[crate::model::RepoEvent]) -> anyhow::Result<()> {
        Ok(())
    }
}
impl crate::sink::AclSink for NullSinks {
    fn publish(&self, _d: &crate::sink::AclDelta) -> anyhow::Result<()> {
        Ok(())
    }
}

fn alerts(store: &Store) -> usize {
    store.alert_count("object_check").unwrap() as usize
}

/// The sync loop records a refused fetch (stored tips kept, the open
/// sync-error row with `since`, one alert, a never-indexed ref in
/// `ref_dropped` as `object_check`), backs off without contacting the host
/// before `next_due` and without throttling the budget, keeps `since`
/// across retries, and clears the row when a fixed history is pushed.
#[test]
fn object_check_failure_is_recorded_backed_off_and_cleared() {
    let d = tempfile::tempdir().unwrap();
    let r = Remote::init(&d.path().join("remote.git"));
    let good = r.advance("refs/heads/main");
    let hid = HostId::new("plain").unwrap();
    let host = PlainGitHost::new(
        hid.clone(),
        vec![PlainGitRepo {
            repo_id: "plain/team/a".into(),
            url: r.url(),
            default_branch: Some("refs/heads/main".into()),
            visibility: Visibility::Private,
        }],
        opts(&d.path().join("tmp")),
    )
    .unwrap();
    let mut store = testkit::open_store(d.path(), &hid);
    let t0 = UnixMillis(1_700_000_000_000);
    sync_inventory(&mut store, &host, t0).unwrap();
    let rk = host.metas()[0].key.clone();
    let inner = fetcher(d.path(), FsckPolicy::default());
    let fetch = Counting {
        inner: &inner,
        fetches: AtomicUsize::new(0),
    };
    let adv = GitAdvertiser {
        opts: opts(&d.path().join("tmp")),
        caps: AdvertCaps::default(),
    };
    let policy = testkit::default_policy();
    let ident = testkit::identity(&hid);
    let cfg = ScheduleConfig::default();
    let min = cfg.min_interval;
    let mut lp = SyncLoop {
        reconciler: Reconciler {
            host: &host,
            identity: &ident,
            policy: &policy,
            advertiser: &adv,
            fetcher: &fetch,
            cred: GitCred::none(),
            cfg: ReconcileConfig::default(),
            hook: None,
            pr_sources: None,
            location: None,
        },
        scheduler: Scheduler::new(cfg, 7),
        budget: testkit::budget(BUCKET),
    };
    lp.load(&store, t0).unwrap();
    let null = NullSinks;
    let sinks = Sinks {
        refs: &null,
        repos: &null,
        acl: &null,
    };
    let rep = lp.tick(&mut store, &sinks, t0, 10).unwrap();
    assert_eq!(rep.reconciled.len(), 1, "{rep:?}");
    assert_eq!(
        store.ref_tips(&rk).unwrap()["refs/heads/main"].oid.as_str(),
        good
    );

    // The host now serves a `.git` tree on main and a new bad branch.
    let bad = bad_commits(&r, &good);
    r.set("refs/heads/main", &bad.dotgit);
    r.set("refs/heads/new", &bad.dotgit);
    let n0 = fetch.fetches.load(Ordering::SeqCst);
    let t1 = lp.scheduler.row(&rk).unwrap().next_due;
    let rep = lp.tick(&mut store, &sinks, t1, 10).unwrap();
    assert_eq!(rep.failed.len(), 1, "{rep:?}");
    assert!(rep.failed[0].1.contains("hasDotgit"), "{rep:?}");
    // One fetch: an object check is never retried at once.
    assert_eq!(fetch.fetches.load(Ordering::SeqCst), n0 + 1);
    assert_eq!(
        store.ref_tips(&rk).unwrap()["refs/heads/main"].oid.as_str(),
        good,
        "the previous good tip keeps serving"
    );
    let row = store.sync_error(&rk).unwrap().expect("row recorded");
    assert_eq!(row.kind, "object_check");
    assert_eq!(row.msg_id, "hasDotgit");
    assert_eq!(row.object, bad.dotgit_tree);
    assert_eq!(row.since, t1);
    assert_eq!(row.attempts, 1);
    assert_eq!(row.advertised["refs/heads/main"], bad.dotgit);
    assert_eq!(alerts(&store), 1);
    assert!(
        store
            .dropped_refs(&rk)
            .unwrap()
            .contains(&("refs/heads/new".into(), DropReason::ObjectCheck))
    );
    // Backoff: the next attempt is no earlier than the floor; nothing
    // contacts the host before it, and the budget is not throttled.
    let due = lp.scheduler.row(&rk).unwrap().next_due;
    assert!(due.0 >= t1.0 + min.as_millis() as i64, "{due:?}");
    let before = fetch.fetches.load(Ordering::SeqCst);
    let mut now = UnixMillis(t1.0 + 1000);
    while now.0 < due.0 {
        let rep = lp.tick(&mut store, &sinks, now, 10).unwrap();
        assert!(
            rep.failed.is_empty() && rep.reconciled.is_empty(),
            "{rep:?}"
        );
        now = UnixMillis(now.0 + 5000);
    }
    assert_eq!(fetch.fetches.load(Ordering::SeqCst), before, "no hammering");
    let cost = crate::host::CodeHost::cost(&host, &crate::host::Op::Fetch);
    assert!(
        lp.budget
            .try_charge(crate::cost::Tier::WarmCold, &cost, (due.0 / 1000) as f64)
            .unwrap()
            .is_ok(),
        "the budget is not throttled"
    );
    // The retry fails again: `since` kept, attempts counted, no new alert,
    // and a longer backoff.
    let rep = lp.tick(&mut store, &sinks, due, 10).unwrap();
    assert_eq!(rep.failed.len(), 1, "{rep:?}");
    let row2 = store.sync_error(&rk).unwrap().unwrap();
    assert_eq!((row2.since, row2.attempts), (t1, 2));
    assert_eq!(alerts(&store), 1);
    let due2 = lp.scheduler.row(&rk).unwrap().next_due;
    assert!(due2.0 - due.0 > due.0 - t1.0, "backoff grows");

    // A fixed history clears the row in the commit.
    let fixed = r.commit(Some(&good));
    r.set("refs/heads/main", &fixed);
    r.delete("refs/heads/new");
    let rep = lp.tick(&mut store, &sinks, due2, 10).unwrap();
    assert_eq!(rep.reconciled.len(), 1, "{rep:?}");
    assert_eq!(
        store.ref_tips(&rk).unwrap()["refs/heads/main"].oid.as_str(),
        fixed
    );
    assert!(store.sync_error(&rk).unwrap().is_none());
}

/// An advertisement that no longer names the refused objects clears the
/// row too (the refused ref was deleted on the host).
#[test]
fn a_deleted_bad_ref_clears_the_row() {
    let d = tempfile::tempdir().unwrap();
    let r = Remote::init(&d.path().join("remote.git"));
    let good = r.advance("refs/heads/main");
    let hid = HostId::new("plain").unwrap();
    let host = PlainGitHost::new(
        hid.clone(),
        vec![PlainGitRepo {
            repo_id: "plain/team/b".into(),
            url: r.url(),
            default_branch: Some("refs/heads/main".into()),
            visibility: Visibility::Private,
        }],
        opts(&d.path().join("tmp")),
    )
    .unwrap();
    let mut store = testkit::open_store(d.path(), &hid);
    let t0 = UnixMillis(1_700_000_000_000);
    sync_inventory(&mut store, &host, t0).unwrap();
    let rk = host.metas()[0].key.clone();
    let f = fetcher(d.path(), FsckPolicy::default());
    let adv = GitAdvertiser {
        opts: opts(&d.path().join("tmp")),
        caps: AdvertCaps::default(),
    };
    let policy = testkit::default_policy();
    let ident = testkit::identity(&hid);
    let rec = Reconciler {
        host: &host,
        identity: &ident,
        policy: &policy,
        advertiser: &adv,
        fetcher: &f,
        cred: GitCred::none(),
        cfg: ReconcileConfig::default(),
        hook: None,
        pr_sources: None,
        location: None,
    };
    let mut budget = testkit::budget(BUCKET);
    let run = |store: &mut Store, budget: &mut crate::cost::Budget, now| {
        rec.reconcile(
            store,
            budget,
            &rk,
            crate::model::ChangeCause::Poll,
            crate::cost::Tier::WarmCold,
            now,
            &mut |_| None,
        )
    };
    run(&mut store, &mut budget, t0).unwrap();
    let bad = bad_commits(&r, &good);
    r.set("refs/heads/feature", &bad.dotgit);
    let e = run(&mut store, &mut budget, UnixMillis(t0.0 + 1000)).unwrap_err();
    assert!(matches!(
        e,
        crate::reconcile::ReconcileError::Host(HostError::ObjectCheck { .. })
    ));
    assert!(store.sync_error(&rk).unwrap().is_some());
    r.delete("refs/heads/feature");
    run(&mut store, &mut budget, UnixMillis(t0.0 + 2000)).unwrap();
    assert!(store.sync_error(&rk).unwrap().is_none());
}
