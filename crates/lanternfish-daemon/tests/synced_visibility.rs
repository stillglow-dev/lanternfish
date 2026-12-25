//! `SyncedVisibility` over the in-memory store (design `e2e.md` §8,
//! "Visibility unit tests" and "D4"). Each test names the invariants it
//! covers (E3 binding, E4 fail closed, E5 own-state disclosures, E6
//! request-time freshness).

mod log_sink;

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, SystemTime};

use anyhow::{Result, bail};
use lanternfish_core::{BlobKey, HashAlgo, Query};
use lanternfish_daemon::perms::{MemPermStore, PermFactsSource, StorePermSource};
use lanternfish_daemon::visibility::{SyncedConfig, SyncedVisibility};
use lanternfish_scm::caps::HostKind;
use lanternfish_scm::fetch::{MARKER, mirror_dir};
use lanternfish_scm::model::{
    AclMode, AclUnit, HostId, HostRepoId, RepoKey, Subject, UnixMillis, Visibility as RepoVis,
};
use lanternfish_scm::store::{HostOff, PermState, RepoState};
use lanternfish_server::clock::{Clock, ManualClock};
use lanternfish_server::principal::Principal;
use lanternfish_server::snapshot::{DocId, IndexSnapshot, OccExpander, Plan, RefInfo, RepoInfo};
use lanternfish_server::visibility::{PermSource, Visibility, VisibleView};
use roaring::RoaringBitmap;

// ------------------------------------------------------------ stub snapshot

#[derive(Debug)]
struct Snap {
    generation: u64,
    repos: Vec<RepoInfo>,
    refs: Vec<RefInfo>,
}

impl IndexSnapshot for Snap {
    fn internal_generation(&self) -> u64 {
        self.generation
    }
    fn content_rules(&self) -> &lanternfish_core::SkipRules {
        &lanternfish_core::SkipRules::LEGACY_D2
    }
    fn repos(&self) -> &[RepoInfo] {
        &self.repos
    }
    fn refs(&self) -> &[RefInfo] {
        &self.refs
    }
    fn repo_by_id(&self, id: &str) -> Option<u32> {
        self.repos.iter().position(|r| r.id == id).map(|i| i as u32)
    }
    fn ref_by_name(&self, repo: u32, full: &str) -> Option<u32> {
        self.refs
            .iter()
            .position(|r| r.repo == repo && r.name == full)
            .map(|i| i as u32)
    }
    fn plan(&self, _q: &Query) -> Result<Plan> {
        bail!("not used")
    }
    fn docs_of_refs(&self, _refs: &RoaringBitmap) -> Result<Arc<RoaringBitmap>> {
        bail!("not used")
    }
    fn content(&self, _doc: DocId) -> Result<&[u8]> {
        bail!("not used")
    }
    fn expander(&self) -> Result<Box<dyn OccExpander + '_>> {
        bail!("not used")
    }
    fn path(&self, _path_id: u32) -> Result<&str> {
        bail!("not used")
    }
    fn group_order_key(&self, _occ: lanternfish_server::snapshot::Occ) -> Result<(u32, u32)> {
        bail!("not used")
    }
    fn blob_key(&self, _doc: DocId) -> Result<BlobKey> {
        bail!("not used")
    }
    fn doc_of_blob(&self, _key: &BlobKey) -> Option<DocId> {
        None
    }
    fn lookup(&self, _ref_id: u32, _path: &str) -> Result<Option<DocId>> {
        bail!("not used")
    }
}

fn hid(h: &str) -> HostId {
    HostId::new(h).unwrap()
}
fn key(h: &str, n: &str) -> RepoKey {
    RepoKey::new(hid(h), HostRepoId::new(n).unwrap())
}
fn unit(k: &RepoKey) -> AclUnit {
    AclUnit::Repo { repo: k.clone() }
}
fn class(k: &RepoKey, c: &str) -> AclUnit {
    AclUnit::RepoRefClass {
        repo: k.clone(),
        class: c.into(),
    }
}
fn acct(a: &str) -> Subject {
    Subject::Account(a.into())
}
fn commit(c: char) -> String {
    std::iter::repeat_n(c, 40).collect()
}

/// Write a mirror directory with a marker naming `marker_key`.
fn mirror(root: &Path, at: &RepoKey, marker_key: Option<&RepoKey>) -> PathBuf {
    let d = mirror_dir(root, at);
    std::fs::create_dir_all(&d).unwrap();
    if let Some(k) = marker_key {
        std::fs::write(
            d.join(MARKER),
            serde_json::json!({ "repo_key": k.encode() }).to_string(),
        )
        .unwrap();
    }
    d
}

/// `(key, mirror path, [(ref, commit)])`.
type RepoSpec<'a> = (&'a RepoKey, PathBuf, &'a [(&'a str, char)]);

/// Repo specs → a snapshot.
fn snap(generation: u64, repos: &[RepoSpec<'_>]) -> Snap {
    let mut s = Snap {
        generation,
        repos: Vec::new(),
        refs: Vec::new(),
    };
    for (i, (k, m, refs)) in repos.iter().enumerate() {
        let mut ids = Vec::new();
        for (name, c) in refs.iter() {
            ids.push(s.refs.len() as u32);
            s.refs.push(RefInfo {
                repo: i as u32,
                name: name.to_string(),
                commit: commit(*c),
                root_tree: commit('f'),
            });
        }
        s.repos.push(RepoInfo {
            id: format!("{}/{}", k.host, k.repo.as_str()),
            default_ref: ids.first().copied(),
            algo: HashAlgo::Sha1,
            mirror: m.clone(),
            refs: ids,
        });
    }
    s
}

const T0: u64 = 1_767_225_600;

fn cfg(root: &Path) -> SyncedConfig {
    SyncedConfig {
        max_staleness: Duration::from_secs(86_400),
        host_max_staleness: Default::default(),
        public_visible_to_all: true,
        cache_ttl: Duration::from_secs(30),
        mirrors_root: root.to_path_buf(),
    }
}

fn at(secs_after_t0: i64) -> UnixMillis {
    UnixMillis((T0 as i64 + secs_after_t0) * 1000)
}

struct World {
    _dir: tempfile::TempDir,
    root: PathBuf,
    mem: Arc<MemPermStore>,
    clock: Arc<ManualClock>,
}

impl World {
    fn new() -> World {
        World::with_hosts(&[
            ("ga", HostKind::Gitea),
            ("ge", HostKind::Gerrit),
            ("pg", HostKind::PlainGit),
        ])
    }
    /// Only these hosts, each swept at `at(0)`.
    fn with_hosts(hosts: &[(&str, HostKind)]) -> World {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("mirrors");
        let mem = Arc::new(MemPermStore::new());
        for (h, kind) in hosts {
            mem.host(&hid(h), *kind);
            mem.sweep(&hid(h), at(0));
        }
        World {
            _dir: dir,
            root,
            mem,
            clock: Arc::new(ManualClock::new(
                SystemTime::UNIX_EPOCH + Duration::from_secs(T0),
            )),
        }
    }
    fn vis_with(&self, c: SyncedConfig) -> SyncedVisibility {
        SyncedVisibility::new(self.mem.clone(), self.clock.clone(), c)
    }
    fn vis(&self) -> SyncedVisibility {
        self.vis_with(cfg(&self.root))
    }
    /// A bound repo (mirror at its key's path with its own marker).
    fn bound(&self, k: &RepoKey) -> PathBuf {
        mirror(&self.root, k, Some(k))
    }
}

fn names(v: &VisibleView, s: &Snap) -> Vec<String> {
    v.ref_ids()
        .iter()
        .map(|r| {
            let info = &s.refs[r as usize];
            format!("{}@{}", s.repos[info.repo as usize].id, info.name)
        })
        .collect()
}

fn p(id: &str) -> Principal {
    Principal::user(id)
}

fn hint(v: &VisibleView) -> String {
    v.perm_stale().map(|d| d.hint.clone()).unwrap_or_default()
}

// ------------------------------------------------------------------- tests

/// S1/E4: a repo is invisible until its first repo snapshot commits, and
/// invisible again when unsynced, suspended or gone.
#[test]
fn pending_and_unsynced_repos_are_invisible() {
    let _log = log_sink::shared();
    let w = World::new();
    let k = key("ga", "r");
    w.mem.repo(&k, RepoVis::Private);
    w.mem.link("alice", &hid("ga"), "7");
    let s = snap(1, &[(&k, w.bound(&k), &[("refs/heads/main", 'a')])]);
    let v = w.vis();
    assert!(v.view(&p("alice"), &s).unwrap().ref_ids().is_empty());
    w.mem.repo_snapshot(&k, at(0), &[(acct("7"), unit(&k))]);
    assert_eq!(
        names(&v.view(&p("alice"), &s).unwrap(), &s),
        ["ga/r@refs/heads/main"]
    );
    for st in [RepoState::Unsynced, RepoState::Suspended] {
        w.mem.set_repo_state(&k, st);
        let view = v.view(&p("alice"), &s).unwrap();
        assert!(view.ref_ids().is_empty(), "{st:?}");
        assert!(hint(&view).contains("host ga: repos pending a permission sync"));
    }
    // A gone repo is invisible, and its leftover repo snapshot does not
    // keep the host pending for good (it is purged from the index).
    w.mem.set_repo_state(&k, RepoState::Gone);
    let view = v.view(&p("alice"), &s).unwrap();
    assert!(view.ref_ids().is_empty());
    assert!(!hint(&view).contains("pending"), "{}", hint(&view));
    w.mem.set_repo_state(&k, RepoState::Quarantined);
    assert_eq!(v.view(&p("alice"), &s).unwrap().ref_ids().len(), 1);
    w.mem.set_repo_state(&k, RepoState::Active);
    w.mem.set_perm_state(&k, PermState::Pending);
    assert!(v.view(&p("alice"), &s).unwrap().ref_ids().is_empty());
    w.mem.set_perm_state(&k, PermState::Suspect);
    assert_eq!(v.view(&p("alice"), &s).unwrap().ref_ids().len(), 1);
    // Someone else's pending repo discloses nothing to a non-reader.
    let other = key("ga", "other");
    w.mem.repo(&other, RepoVis::Private);
    w.mem
        .repo_snapshot(&other, at(0), &[(acct("8"), unit(&other))]);
    w.mem.set_perm_state(&other, PermState::Pending);
    assert!(!hint(&v.view(&p("alice"), &s).unwrap()).contains("pending"));
}

/// Rule 4: a suspension removes exactly the suspended grant path.
#[test]
fn suspension_is_per_subject() {
    let _log = log_sink::shared();
    let w = World::new();
    let k = key("ga", "r");
    w.mem.repo(&k, RepoVis::Private);
    w.mem.link("alice", &hid("ga"), "7");
    w.mem.group(&hid("ga"), "devs", &["7"]);
    w.mem.repo_snapshot(
        &k,
        at(0),
        &[
            (acct("7"), unit(&k)),
            (Subject::Group("devs".into()), unit(&k)),
        ],
    );
    let s = snap(1, &[(&k, w.bound(&k), &[("refs/heads/main", 'a')])]);
    let v = w.vis();
    w.mem.suspend(&unit(&k), &acct("7"));
    assert_eq!(
        v.view(&p("alice"), &s).unwrap().ref_ids().len(),
        1,
        "group path live"
    );
    w.mem.suspend(&unit(&k), &Subject::Group("devs".into()));
    assert!(
        v.view(&p("alice"), &s).unwrap().ref_ids().is_empty(),
        "both suspended"
    );
    // Only the group suspended: the direct path is live.
    let w2 = World::new();
    w2.mem.repo(&k, RepoVis::Private);
    w2.mem.link("alice", &hid("ga"), "7");
    w2.mem.group(&hid("ga"), "devs", &["7"]);
    w2.mem.repo_snapshot(
        &k,
        at(0),
        &[
            (acct("7"), unit(&k)),
            (Subject::Group("devs".into()), unit(&k)),
        ],
    );
    w2.mem.suspend(&unit(&k), &Subject::Group("devs".into()));
    let s2 = snap(1, &[(&k, w2.bound(&k), &[("refs/heads/main", 'a')])]);
    assert_eq!(w2.vis().view(&p("alice"), &s2).unwrap().ref_ids().len(), 1);
}

/// Review M-B (perm-freshness): a clock stepped back behind the clock
/// high-water mark does not revive an expired explicit grant.
#[test]
fn a_stepped_back_clock_does_not_revive_an_expired_explicit_grant() {
    let _log = log_sink::shared();
    let w = World::new();
    let k = key("pg", "file:///srv/a.git");
    w.mem.repo(&k, RepoVis::Private);
    w.mem.repo_snapshot(&k, at(0), &[]);
    w.mem.explicit("alice", &unit(&k), Some(at(100)));
    let s = snap(1, &[(&k, w.bound(&k), &[("refs/heads/main", 'a')])]);
    let v = w.vis();
    assert_eq!(v.view(&p("alice"), &s).unwrap().ref_ids().len(), 1);
    // The clock reached 150 s (the mark), then stepped back to 0.
    w.mem.clock_high_water(at(150));
    assert!(
        v.view(&p("alice"), &s).unwrap().ref_ids().is_empty(),
        "an explicit grant expired by the mark was revived"
    );
}

/// Explicit grants (plain git): visible, expire, and a revocation applies
/// to the very next request despite the view cache (epoch key).
#[test]
fn explicit_grants_expire_and_revoke_at_once() {
    let _log = log_sink::shared();
    let w = World::new();
    let k = key("pg", "file:///srv/a.git");
    w.mem.repo(&k, RepoVis::Private);
    w.mem.repo_snapshot(&k, at(0), &[]);
    w.mem.explicit("alice", &unit(&k), Some(at(100)));
    let s = snap(1, &[(&k, w.bound(&k), &[("refs/heads/main", 'a')])]);
    let v = w.vis();
    let first = v.view(&p("alice"), &s).unwrap();
    assert_eq!(first.ref_ids().len(), 1);
    // Plain git has no accounts: no "not linked" disclosure.
    assert!(!hint(&first).contains("host pg"));
    assert_eq!(v.view(&p("alice"), &s).unwrap().ref_ids().len(), 1);
    assert_eq!(v.stats().0, 1, "second view was a cache hit");
    w.clock.advance(Duration::from_secs(101));
    assert!(
        v.view(&p("alice"), &s).unwrap().ref_ids().is_empty(),
        "expired"
    );
    w.mem.explicit("alice", &unit(&k), None);
    assert_eq!(v.view(&p("alice"), &s).unwrap().ref_ids().len(), 1);
    w.mem.revoke_explicit("alice", &unit(&k));
    assert!(
        v.view(&p("alice"), &s).unwrap().ref_ids().is_empty(),
        "revoked at once"
    );
    assert!(v.view(&p("bob"), &s).unwrap().ref_ids().is_empty());
}

/// Pseudo-subjects resolve per host; restricted/external audiences fail
/// closed.
#[test]
fn pseudo_subjects() {
    let _log = log_sink::shared();
    let w = World::new();
    let (pubr, all, lim) = (key("ga", "pub"), key("ga", "all"), key("ga", "lim"));
    for (k, vis) in [
        (&pubr, RepoVis::Public),
        (&all, RepoVis::Private),
        (&lim, RepoVis::Limited),
    ] {
        w.mem.repo(k, vis);
    }
    w.mem
        .repo_snapshot(&pubr, at(0), &[(Subject::Anonymous, unit(&pubr))]);
    w.mem
        .repo_snapshot(&all, at(0), &[(Subject::AllAuthenticated, unit(&all))]);
    w.mem
        .repo_snapshot(&lim, at(0), &[(Subject::NonRestricted, unit(&lim))]);
    w.mem.link("alice", &hid("ga"), "7");
    let s = snap(
        1,
        &[
            (&all, w.bound(&all), &[("refs/heads/main", 'a')]),
            (&lim, w.bound(&lim), &[("refs/heads/main", 'b')]),
            (&pubr, w.bound(&pubr), &[("refs/heads/main", 'c')]),
        ],
    );
    let v = w.vis();
    assert_eq!(
        names(&v.view(&p("alice"), &s).unwrap(), &s),
        ["ga/all@refs/heads/main", "ga/pub@refs/heads/main"]
    );
    let anon = v.view(&p("anon"), &s).unwrap();
    assert_eq!(names(&anon, &s), ["ga/pub@refs/heads/main"]);
    assert!(hint(&anon).contains("host ga: not linked to an account on this host"));
    let mut c = cfg(&w.root);
    c.public_visible_to_all = false;
    let strict = w.vis_with(c);
    assert!(strict.view(&p("anon"), &s).unwrap().ref_ids().is_empty());
    assert_eq!(strict.view(&p("alice"), &s).unwrap().ref_ids().len(), 2);
}

/// Gerrit `Classes` mode: unassigned refs and unknown layouts are
/// invisible; a tag needs the served commit to equal the store's tip, read
/// per request (a tip move does not bump the epoch).
#[test]
fn gerrit_classes_and_the_tag_tip_check() {
    let _log = log_sink::shared();
    let w = World::new();
    let k = key("ge", "mono");
    w.mem.repo(&k, RepoVis::Private);
    w.mem.link("erin", &hid("ge"), "1000");
    let s = snap(
        1,
        &[(
            &k,
            w.bound(&k),
            &[
                ("refs/heads/main", 'a'),
                ("refs/heads/release/1.0", 'b'),
                ("refs/heads/unassigned", 'c'),
                ("refs/tags/v1.0", 'b'),
            ],
        )],
    );
    w.mem.repo_snapshot(&k, at(0), &[]);
    w.mem
        .user_snapshot(&hid("ge"), "1000", at(0), true, &[class(&k, "c1")]);
    let v = w.vis();
    // Layout not derived yet: nothing, and the own grant path discloses it.
    let view = v.view(&p("erin"), &s).unwrap();
    assert!(view.ref_ids().is_empty());
    assert!(hint(&view).contains("host ge: repos pending a permission sync"));
    w.mem.classes(
        &k,
        Some(AclMode::Classes),
        &[
            ("refs/heads/main", "c1"),
            ("refs/heads/release/1.0", "c2"),
            ("refs/tags/v1.0", "c1"),
        ],
    );
    w.mem.tip(&k, "refs/tags/v1.0", &commit('b'));
    assert_eq!(
        names(&v.view(&p("erin"), &s).unwrap(), &s),
        ["ge/mono@refs/heads/main", "ge/mono@refs/tags/v1.0"]
    );
    // The tag moved in the store (no epoch bump): hidden on the next call.
    let e = w.mem.acl_epoch().unwrap();
    w.mem.tip(&k, "refs/tags/v1.0", &commit('d'));
    assert_eq!(w.mem.acl_epoch().unwrap(), e);
    let view = v.view(&p("erin"), &s).unwrap();
    assert_eq!(names(&view, &s), ["ge/mono@refs/heads/main"]);
    assert!(hint(&view).contains("tags hidden until the index catches up"));
    // Repo mode: the whole repo through the repo unit.
    w.mem.classes(&k, Some(AclMode::Repo), &[]);
    assert!(v.view(&p("erin"), &s).unwrap().ref_ids().is_empty());
    w.mem
        .user_snapshot(&hid("ge"), "1000", at(0), true, &[unit(&k)]);
    assert_eq!(v.view(&p("erin"), &s).unwrap().ref_ids().len(), 4);
    // Unknown layout again: nothing.
    w.mem.classes(&k, None, &[]);
    assert!(v.view(&p("erin"), &s).unwrap().ref_ids().is_empty());
}

/// Gerrit grants come only from user probes: a linked principal never
/// probed sees nothing there and is told so.
#[test]
fn unprobed_gerrit_principal_is_disclosed() {
    let _log = log_sink::shared();
    let w = World::new();
    w.mem.link("frank", &hid("ge"), "1001");
    let s = snap(1, &[]);
    let h = hint(&w.vis().view(&p("frank"), &s).unwrap());
    assert!(
        h.contains("host ge: permissions not yet probed for this principal"),
        "{h}"
    );
}

/// E3: a served repo binds to a store key only through the mirror path
/// derived from that key, confirmed by the mirror's marker.
#[test]
fn binding_by_mirror_path_and_marker() {
    let _log = log_sink::shared();
    let w = World::new();
    let (a, b) = (key("ga", "a"), key("ga", "b"));
    for k in [&a, &b] {
        w.mem.repo(k, RepoVis::Private);
        w.mem.repo_snapshot(k, at(0), &[(acct("7"), unit(k))]);
    }
    w.mem.link("alice", &hid("ga"), "7");
    let good = w.bound(&a);
    // b's mirror names a's key; a stray path; a path with no marker.
    let swapped = mirror(&w.root, &b, Some(&a));
    let stray = w.root.join("elsewhere.git");
    std::fs::create_dir_all(&stray).unwrap();
    let c = key("ga", "c");
    w.mem.repo(&c, RepoVis::Private);
    w.mem.repo_snapshot(&c, at(0), &[(acct("7"), unit(&c))]);
    let unmarked = mirror(&w.root, &c, None);
    // A display name that matches another repo's binds nothing either.
    let s = snap(
        1,
        &[
            (&a, good, &[("refs/heads/main", 'a')]),
            (&b, swapped, &[("refs/heads/main", 'b')]),
            (&a, stray, &[("refs/heads/x", 'c')]),
            (&c, unmarked, &[("refs/heads/main", 'd')]),
        ],
    );
    let v = w.vis();
    assert_eq!(
        names(&v.view(&p("alice"), &s).unwrap(), &s),
        ["ga/a@refs/heads/main"]
    );
    assert_eq!(v.stats().2, 3, "three repos unbound");
    // Another path to the right mirror (a symlink) does not bind: paths
    // are compared exactly, never canonicalized.
    let k = key("ga", "a");
    let alias = w.root.join("alias.git");
    std::os::unix::fs::symlink(mirror_dir(&w.root, &k), &alias).unwrap();
    let s2 = snap(2, &[(&k, alias, &[("refs/heads/main", 'a')])]);
    assert!(v.view(&p("alice"), &s2).unwrap().ref_ids().is_empty());
}

/// D4 and E6: past `max_staleness` private units drop and public ones
/// stay, with a disclosure; staleness is computed per request and grows
/// with no store change, even on a cache hit.
#[test]
fn d4_freshness_at_request_time() {
    let _log = log_sink::shared();
    let w = World::new();
    let (prv, pubr) = (key("ga", "prv"), key("ga", "pub"));
    w.mem.repo(&prv, RepoVis::Private);
    w.mem.repo(&pubr, RepoVis::Public);
    w.mem.repo_snapshot(&prv, at(0), &[(acct("7"), unit(&prv))]);
    w.mem
        .repo_snapshot(&pubr, at(0), &[(Subject::Anonymous, unit(&pubr))]);
    w.mem.link("alice", &hid("ga"), "7");
    w.mem.user_snapshot(&hid("ga"), "7", at(0), true, &[]);
    let s = snap(
        1,
        &[
            (&prv, w.bound(&prv), &[("refs/heads/main", 'a')]),
            (&pubr, w.bound(&pubr), &[("refs/heads/main", 'b')]),
        ],
    );
    let v = w.vis();
    w.clock.advance(Duration::from_secs(10));
    let a = v.view(&p("alice"), &s).unwrap();
    assert_eq!(a.perm_source(), PermSource::Synced);
    assert_eq!(a.perm_staleness_s(), 10);
    assert_eq!(a.ref_ids().len(), 2);
    assert_eq!(hint(&a), "host ge: not linked to an account on this host");
    w.clock.advance(Duration::from_secs(20));
    let b = v.view(&p("alice"), &s).unwrap();
    assert_eq!(b.perm_staleness_s(), 30, "E6: grows on a cache hit");
    assert!(v.stats().0 >= 1);
    w.clock.advance(Duration::from_secs(86_400));
    let c = v.view(&p("alice"), &s).unwrap();
    // F1 (perm-freshness): the public unit goes too; only the repo
    // snapshot that read "public" says it still is.
    assert!(names(&c, &s).is_empty(), "{:?}", names(&c, &s));
    assert_eq!(
        hint(&c),
        "host ga: permissions older than 86400s; host ge: permissions older than 86400s, \
         not linked to an account on this host; host pg: permissions older than 86400s"
    );
    assert_eq!(c.perm_stale().unwrap().hosts, 3);
    // A per-host override applies to its host only.
    let mut cf = cfg(&w.root);
    cf.host_max_staleness
        .insert(hid("ga"), Duration::from_secs(1_000_000));
    let long = w.vis_with(cf);
    assert_eq!(long.view(&p("alice"), &s).unwrap().ref_ids().len(), 2);
    // A fresh sweep and snapshot restore it.
    let now = UnixMillis::from_system(w.clock.now()).unwrap();
    w.mem.sweep(&hid("ga"), now);
    w.mem.repo_snapshot(&prv, now, &[(acct("7"), unit(&prv))]);
    w.mem.user_snapshot(&hid("ga"), "7", now, true, &[]);
    assert_eq!(
        names(&v.view(&p("alice"), &s).unwrap(), &s),
        ["ga/prv@refs/heads/main"]
    );
    w.mem
        .repo_snapshot(&pubr, now, &[(Subject::Anonymous, unit(&pubr))]);
    assert_eq!(v.view(&p("alice"), &s).unwrap().ref_ids().len(), 2);
}

/// F1 (perm-freshness): a public unit is held to `max_staleness` by the
/// repo snapshot that read its visibility, for linked and unlinked
/// callers alike; the boundary is exact; and evidence stamped more than
/// `FUTURE_SKEW` ahead of the clock (a clock stepped backwards) counts as
/// stale, disclosed the same way, until the clock passes it.
#[test]
fn public_units_age_out_and_future_evidence_is_stale() {
    let _log = log_sink::shared();
    let w = World::new();
    let pubr = key("ga", "pub");
    w.mem.repo(&pubr, RepoVis::Public);
    w.mem
        .repo_snapshot(&pubr, at(0), &[(Subject::Anonymous, unit(&pubr))]);
    let s = snap(1, &[(&pubr, w.bound(&pubr), &[("refs/heads/main", 'b')])]);
    let v = w.vis();
    // The host sweep stays fresh: only the unit's own evidence is old.
    let fresh_sweep = |w: &World| {
        let now = UnixMillis::from_system(w.clock.now()).unwrap();
        w.mem.sweep(&hid("ga"), now);
    };
    w.clock.advance(Duration::from_secs(86_400));
    fresh_sweep(&w);
    assert_eq!(
        v.view(&p("anyone"), &s).unwrap().ref_ids().len(),
        1,
        "at the bound"
    );
    w.clock.advance(Duration::from_millis(1));
    fresh_sweep(&w);
    let a = v.view(&p("anyone"), &s).unwrap();
    assert!(a.ref_ids().is_empty(), "one ms past the bound");
    assert!(
        hint(&a).contains("host ga: permissions older than 86400s"),
        "{}",
        hint(&a)
    );
    // A clock stepped back: the snapshot is now from the future.
    let w = World::new();
    w.mem.repo(&pubr, RepoVis::Public);
    let skew = lanternfish_daemon::visibility::FUTURE_SKEW.as_secs() as i64;
    w.mem
        .repo_snapshot(&pubr, at(skew), &[(Subject::Anonymous, unit(&pubr))]);
    let s = snap(1, &[(&pubr, w.bound(&pubr), &[("refs/heads/main", 'b')])]);
    let v = w.vis();
    assert_eq!(
        v.view(&p("anyone"), &s).unwrap().ref_ids().len(),
        1,
        "within the skew"
    );
    w.mem
        .repo_snapshot(&pubr, at(skew + 1), &[(Subject::Anonymous, unit(&pubr))]);
    let b = v.view(&p("anyone"), &s).unwrap();
    assert!(b.ref_ids().is_empty(), "beyond the skew");
    assert!(
        hint(&b).contains("host ga: permissions older than"),
        "{}",
        hint(&b)
    );
    w.clock.advance(Duration::from_secs(1));
    assert_eq!(
        v.view(&p("anyone"), &s).unwrap().ref_ids().len(),
        1,
        "the clock caught up"
    );
}

/// Gitea team grants reach a principal only through the user snapshot
/// (no group membership is synced): a linked account whose user sync has
/// never succeeded is disclosed, never answered as complete.
#[test]
fn unprobed_gitea_principal_is_disclosed() {
    let _log = log_sink::shared();
    let w = World::new();
    let k = key("ga", "r");
    w.mem.repo(&k, RepoVis::Private);
    w.mem
        .repo_snapshot(&k, at(0), &[(Subject::Group("team:3".into()), unit(&k))]);
    w.mem.link("alice", &hid("ga"), "7");
    let s = snap(1, &[(&k, w.bound(&k), &[("refs/heads/main", 'a')])]);
    let v = w.vis();
    let view = v.view(&p("alice"), &s).unwrap();
    assert!(view.ref_ids().is_empty());
    let h = hint(&view);
    assert!(
        h.contains("host ga: permissions not yet probed for this principal"),
        "{h}"
    );
    // Once user sync commits (granting the team's repo), it is visible and
    // the host-level condition clears.
    w.mem
        .user_snapshot(&hid("ga"), "7", at(0), true, &[unit(&k)]);
    let view = v.view(&p("alice"), &s).unwrap();
    assert_eq!(names(&view, &s), ["ga/r@refs/heads/main"]);
    assert!(!hint(&view).contains("host ga"), "{}", hint(&view));
}

/// E5: the disclosure is built from host-wide facts and the principal's
/// own state: another principal's private grant changes nothing, and two
/// principals with the same own state get identical views.
#[test]
fn disclosures_are_own_state_only() {
    let _log = log_sink::shared();
    let w = World::new();
    let k = key("ga", "secret");
    w.mem.repo(&k, RepoVis::Private);
    w.mem.repo_snapshot(&k, at(0), &[]);
    w.mem.link("carol", &hid("ga"), "9");
    w.mem.link("dave", &hid("ga"), "10");
    let s = snap(1, &[(&k, w.bound(&k), &[("refs/heads/main", 'a')])]);
    let v = w.vis();
    w.clock.advance(Duration::from_secs(5));
    let before = v.view(&p("carol"), &s).unwrap();
    w.mem.repo_snapshot(&k, at(3), &[(acct("10"), unit(&k))]);
    w.mem.suspend(&unit(&k), &acct("10"));
    w.mem.set_perm_state(&k, PermState::Suspect);
    let after = v.view(&p("carol"), &s).unwrap();
    assert_eq!(before, after);
    // dave's own state differs only by his (suspended) grant: same view.
    assert_eq!(
        v.view(&p("dave"), &s).unwrap().perm_stale(),
        after.perm_stale()
    );
    assert_eq!(
        v.view(&p("x"), &s).unwrap(),
        v.view(&p("y"), &s).unwrap(),
        "two unlinked principals"
    );
}

/// The SQLite source answers like the in-memory one (the same rules run
/// over both), including a revocation through the operator-link reconcile.
#[test]
fn sqlite_source_agrees_and_revokes() {
    let _log = log_sink::shared();
    use lanternfish_scm::caps::HostCaps;
    use lanternfish_scm::guard::{GuardConfig, GuardMode, SweepObservation, assess};
    use lanternfish_scm::model::{
        Grant, Granularity, IdentityId, PermSnapshot, RepoMeta, SnapshotScope,
    };
    use lanternfish_scm::store::{HostRecord, OperatorLink, Store, default_path};

    let w = World::new();
    let path = default_path(w._dir.path());
    let mut st = Store::open(&path).unwrap();
    st.upsert_host(
        &HostRecord {
            id: hid("ga"),
            base_url: "https://git.example.test".into(),
            caps: HostCaps::defaults(HostKind::Gitea),
            guard_mode: GuardMode::FailClosed,
        },
        at(0),
    )
    .unwrap();
    let k = key("ga", "r");
    st.upsert_repo(
        &RepoMeta {
            key: k.clone(),
            repo_id: "ga/r".into(),
            clone_url: "https://git.example.test/r.git".into(),
            default_branch: Some("refs/heads/main".into()),
            visibility: RepoVis::Private,
            archived: false,
            disabled: false,
            fork_of: None,
            repository_access_private: false,
            guest_audience: Default::default(),
            etag: None,
            updated_at: None,
        },
        at(0),
    )
    .unwrap();
    let ok = assess(
        &GuardConfig::default(),
        &SweepObservation {
            covered: 10,
            ..Default::default()
        },
    );
    st.commit_perm_snapshot(
        &PermSnapshot {
            scope: SnapshotScope::Repo { repo: k.clone() },
            as_of: at(0),
            granularity: Granularity::Repo,
            grants: vec![Grant {
                subject: acct("7"),
                unit: unit(&k),
                level: None,
                evidence_as_of: None,
            }],
            visibility: None,
            complete: true,
            lossy: vec![],
            identity: IdentityId("sync".into()),
        },
        &ok,
        None,
        at(0),
    )
    .unwrap();
    st.commit_perm_snapshot(
        &PermSnapshot {
            scope: SnapshotScope::User {
                account: lanternfish_scm::model::HostAccount {
                    host: hid("ga"),
                    account: "7".into(),
                },
            },
            as_of: at(0),
            granularity: Granularity::Repo,
            grants: vec![],
            visibility: None,
            complete: true,
            lossy: vec![],
            identity: IdentityId("sync".into()),
        },
        &ok,
        None,
        at(0),
    )
    .unwrap();
    let sw = st.begin_sweep(&hid("ga"), "sync", "repo", at(0)).unwrap();
    st.finish_sweep(sw, 1, at(1)).unwrap();
    let alice = OperatorLink {
        principal: lanternfish_scm::model::PrincipalId("alice".into()),
        host: hid("ga"),
        account: "7".into(),
    };
    st.reconcile_operator_links(std::slice::from_ref(&alice), at(1))
        .unwrap();

    let src = Arc::new(StorePermSource::open(&path).unwrap());
    let v = Arc::new(SyncedVisibility::new(src, w.clock.clone(), cfg(&w.root)));
    let s = snap(1, &[(&k, w.bound(&k), &[("refs/heads/main", 'a')])]);
    w.clock.advance(Duration::from_secs(5));
    let seen = v.view(&p("alice"), &s).unwrap();
    assert_eq!(names(&seen, &s), ["ga/r@refs/heads/main"]);
    assert_eq!(seen.perm_staleness_s(), 5);
    assert!(seen.perm_stale().is_none());

    // The in-memory store with the same facts gives the same view.
    w.mem.repo(&k, RepoVis::Private);
    w.mem.repo_snapshot(&k, at(0), &[(acct("7"), unit(&k))]);
    w.mem.link("alice", &hid("ga"), "7");
    let mem_vis = SyncedVisibility::new(
        {
            let m = Arc::new(MemPermStore::new());
            m.host(&hid("ga"), HostKind::Gitea);
            m.sweep(&hid("ga"), at(0));
            m.repo(&k, RepoVis::Private);
            m.repo_snapshot(&k, at(0), &[(acct("7"), unit(&k))]);
            m.link("alice", &hid("ga"), "7");
            m.user_snapshot(&hid("ga"), "7", at(0), true, &[]);
            // The store tracks the schedule: no schedule row reads as
            // never checked (a repo-level claim; `poll: None` makes none).
            m.poll(
                &k,
                at(0),
                Some(lanternfish_scm::store::PollFacts {
                    last_poll_at: None,
                    interval_s: None,
                    consecutive_failures: 0,
                    confirmed_at: None,
                }),
            );
            m
        },
        w.clock.clone(),
        cfg(&w.root),
    );
    assert_eq!(mem_vis.view(&p("alice"), &s).unwrap(), seen);

    // TM-G8: a sync error recorded in the store reaches alice's view (read
    // per request, no epoch bump); a principal who cannot see the repo
    // gets the same view as with no row.
    let stranger = v.view(&p("never-linked"), &s).unwrap();
    st.record_sync_error(
        &k,
        "hasDotgit",
        &"b".repeat(40),
        &Default::default(),
        &[],
        at(3),
    )
    .unwrap();
    let errs = v.view(&p("alice"), &s).unwrap();
    assert_eq!(errs.sync_errors().len(), 1);
    assert_eq!(errs.sync_errors()[0].repo, "ga/r");
    // Third leak review, LOW 4 (was `has_shortfall`, removed when
    // `complete` came to follow the scoped entries): over the SQLite
    // source, an answer over the repo is short, through the server's own
    // rendering.
    let core = lanternfish_server::core::Core::with_config(
        Arc::new(lanternfish_server::snapshot::StaticSource::new(Arc::new(
            snap(1, &[(&k, w.bound(&k), &[("refs/heads/main", 'a')])]),
        ))),
        v.clone(),
        w.clock.clone(),
        lanternfish_server::core::CoreConfig::default(),
    );
    let out = lanternfish_server::tools::call(
        &core,
        &Principal::user("alice"),
        "list_refs",
        &serde_json::json!({"repo": "ga/r"}),
        lanternfish_server::admission::CancelToken::new(),
    )
    .unwrap()
    .structured;
    assert_eq!(out["complete"], false, "{out}");
    assert!(
        out["skipped"]
            .as_array()
            .unwrap()
            .iter()
            .any(|e| e["reason"] == "sync_error" && e["scope"]["repo"] == "ga/r"),
        "{out}"
    );
    assert_eq!(v.view(&p("never-linked"), &s).unwrap(), stranger);
    st.commit_reconcile(
        &k,
        &lanternfish_scm::store::RefBatch {
            cause: lanternfish_scm::model::ChangeCause::Poll,
            observed_at: at(4),
            mirror: w.bound(&k),
            updates: vec![],
        },
        &Default::default(),
        None,
        None,
        None,
        0,
    )
    .unwrap();
    assert!(v.view(&p("alice"), &s).unwrap().sync_errors().is_empty());

    // R83 review L-3: a schedule row whose `confirmed_at` is past the
    // 9 h deadline, with a recent `last_poll_at` on another UTC day. The
    // repo is behind, dated by `confirmed_at`, not by the poll.
    st.put_schedule(&lanternfish_scm::store::ScheduleRow {
        repo: k.clone(),
        tier: lanternfish_scm::cost::Tier::WarmCold,
        next_due: at(36_600),
        interval_s: 600.0,
        lambda: 0.0,
        last_poll_at: Some(at(36_000)),
        last_change_at: None,
        hinted_at: None,
        consecutive_failures: 0,
        last_error: None,
        hook_trusted: false,
        confirmed_at: Some(at(-3_600)),
    })
    .unwrap();
    w.clock.advance(Duration::from_secs(36_000));
    let behind = v.view(&p("alice"), &s).unwrap();
    assert_eq!(
        behind.pending().map(|p| p.behind_repos.clone()),
        Some(
            [(
                "ga/r".to_string(),
                Some(SystemTime::UNIX_EPOCH + Duration::from_secs(T0 - 86_400)),
            )]
            .into()
        ),
        "behind, on confirmed_at's day (2025-12-31), not the poll's"
    );

    // Unlinking alice in the store revokes on the next request.
    st.reconcile_operator_links(&[], at(2)).unwrap();
    let gone = v.view(&p("alice"), &s).unwrap();
    assert!(gone.ref_ids().is_empty());
    assert_eq!(gone, v.view(&p("never-linked"), &s).unwrap());
}

/// TM-G18 (security-gaps §4.1, §2 item 14): host A can never grant host
/// B's repo.
/// 1. The store writer refuses A's snapshots (repo and user scope) that
///    carry a unit on B's repo.
/// 2. Grant rows planted directly in SQLite into A's current snapshot, on
///    B's unit, bypassing the writer (account, group and every pseudo
///    subject), grant nothing on B, even to a principal linked on both
///    hosts with the same account id.
/// 3. The same `group_id` on both hosts: membership on A does not reach
///    B's group grant.
/// 4. An operator link on A does not reach B's account grant.
///
/// Without B's own grants the B repo is invisible; with them it is not
/// (the test can see a grant).
#[test]
fn a_host_cannot_grant_another_hosts_repo() {
    let _log = log_sink::shared();
    use lanternfish_scm::caps::HostCaps;
    use lanternfish_scm::guard::{GuardConfig, GuardMode, SweepObservation, assess};
    use lanternfish_scm::model::{
        Grant, Granularity, HostAccount, IdentityId, PermSnapshot, PrincipalId, RepoMeta,
        SnapshotScope,
    };
    use lanternfish_scm::store::{HostRecord, OperatorLink, Store, StoreError, default_path};

    let w = World::new();
    let path = default_path(w._dir.path());
    let mut st = Store::open(&path).unwrap();
    for h in ["ha", "hb"] {
        st.upsert_host(
            &HostRecord {
                id: hid(h),
                base_url: format!("https://{h}.example.test"),
                caps: HostCaps::defaults(HostKind::Gitea),
                guard_mode: GuardMode::FailClosed,
            },
            at(0),
        )
        .unwrap();
    }
    let ka = key("ha", "r");
    let kb = key("hb", "r");
    for k in [&ka, &kb] {
        st.upsert_repo(
            &RepoMeta {
                key: k.clone(),
                repo_id: format!("{}/r", k.host),
                clone_url: format!("https://{}.example.test/r.git", k.host),
                default_branch: Some("refs/heads/main".into()),
                visibility: RepoVis::Private,
                archived: false,
                disabled: false,
                fork_of: None,
                repository_access_private: false,
                guest_audience: Default::default(),
                etag: None,
                updated_at: None,
            },
            at(0),
        )
        .unwrap();
    }
    let ok = assess(
        &GuardConfig::default(),
        &SweepObservation {
            covered: 10,
            ..Default::default()
        },
    );
    let snapshot = |scope: SnapshotScope, grants: Vec<Grant>| PermSnapshot {
        scope,
        as_of: at(0),
        granularity: Granularity::Repo,
        grants,
        visibility: None,
        complete: true,
        lossy: vec![],
        identity: IdentityId("sync".into()),
    };
    let g = |subject: Subject, k: &RepoKey| Grant {
        subject,
        unit: unit(k),
        level: None,
        evidence_as_of: None,
    };
    let user = |h: &str| SnapshotScope::User {
        account: HostAccount {
            host: hid(h),
            account: "7".into(),
        },
    };

    // 1. The writer refuses a cross-host unit in either scope.
    for (scope, grants) in [
        (
            SnapshotScope::Repo { repo: ka.clone() },
            vec![g(acct("7"), &ka), g(acct("7"), &kb)],
        ),
        (user("ha"), vec![g(acct("7"), &kb)]),
    ] {
        let e = st
            .commit_perm_snapshot(&snapshot(scope, grants), &ok, None, at(0))
            .unwrap_err();
        assert!(matches!(e, StoreError::GrantOutOfScope(_)), "{e}");
    }

    // A's own facts: a repo snapshot granting account 7 and group devs on
    // A's repo, and both users' snapshots. B's repo snapshot grants
    // nothing yet (so B's repo is synced, not pending).
    st.commit_perm_snapshot(
        &snapshot(
            SnapshotScope::Repo { repo: ka.clone() },
            vec![g(acct("7"), &ka), g(Subject::Group("devs".into()), &ka)],
        ),
        &ok,
        None,
        at(0),
    )
    .unwrap();
    for h in ["ha", "hb"] {
        st.commit_perm_snapshot(&snapshot(user(h), vec![]), &ok, None, at(0))
            .unwrap();
        let sw = st.begin_sweep(&hid(h), "sync", "repo", at(0)).unwrap();
        st.finish_sweep(sw, 1, at(1)).unwrap();
    }
    st.commit_perm_snapshot(
        &snapshot(SnapshotScope::Repo { repo: kb.clone() }, vec![]),
        &ok,
        None,
        at(0),
    )
    .unwrap();
    // Alice is linked on both hosts with the same account id (operator
    // links); bob only on A.
    let link = |who: &str, h: &str| OperatorLink {
        principal: PrincipalId(who.into()),
        host: hid(h),
        account: "7".into(),
    };
    st.reconcile_operator_links(&[link("alice", "ha"), link("alice", "hb")], at(1))
        .unwrap();

    // 2 and 3: plant rows behind the writer's back.
    {
        let c = rusqlite::Connection::open(&path).unwrap();
        let a_repo_snap: i64 = c
            .query_row(
                "SELECT snapshot_id FROM perm_snapshot WHERE host_id = 'ha' AND scope_kind = 'repo' AND current = 1",
                [],
                |r| r.get(0),
            )
            .unwrap();
        let a_user_snap: i64 = c
            .query_row(
                "SELECT snapshot_id FROM perm_snapshot WHERE host_id = 'ha' AND scope_kind = 'user' AND current = 1",
                [],
                |r| r.get(0),
            )
            .unwrap();
        let b_unit = unit(&kb).unit_id();
        c.execute(
            "INSERT OR IGNORE INTO acl_unit (unit_id, repo_key, kind) VALUES (?1, ?2, 'repo')",
            rusqlite::params![b_unit, kb.encode()],
        )
        .unwrap();
        for (kind, id) in [
            ("account", "7"),
            ("group", "devs"),
            ("pseudo", "anonymous"),
            ("pseudo", "all_authenticated"),
            ("pseudo", "non_external_authenticated"),
            ("pseudo", "non_restricted"),
        ] {
            c.execute(
                "INSERT INTO perm_grant (snapshot_id, unit_id, subject_kind, subject_id) VALUES (?1, ?2, ?3, ?4)",
                rusqlite::params![a_repo_snap, b_unit, kind, id],
            )
            .unwrap();
        }
        // Alice's account 7 is in `devs` on A only.
        c.execute(
            "INSERT INTO group_member (host_id, group_id, account_id, snapshot_id) VALUES ('ha', 'devs', '7', ?1)",
            rusqlite::params![a_user_snap],
        )
        .unwrap();
        // The epoch moves so no cached facts survive.
        c.execute("UPDATE acl_epoch SET epoch = epoch + 1", [])
            .unwrap();
    }

    let src = Arc::new(StorePermSource::open(&path).unwrap());
    let mut c = cfg(&w.root);
    c.public_visible_to_all = true;
    let v = SyncedVisibility::new(src.clone(), w.clock.clone(), c.clone());
    let s = snap(
        1,
        &[
            (&ka, w.bound(&ka), &[("refs/heads/main", 'a')]),
            (&kb, w.bound(&kb), &[("refs/heads/main", 'b')]),
        ],
    );
    for who in ["alice", "bob", "never-linked"] {
        let seen = v.view(&p(who), &s).unwrap();
        assert!(
            !names(&seen, &s).iter().any(|n| n.starts_with("hb/")),
            "{who}: {:?}",
            names(&seen, &s)
        );
    }
    assert_eq!(
        names(&v.view(&p("alice"), &s).unwrap(), &s),
        ["ha/r@refs/heads/main"],
        "A's own grants still work"
    );

    // 3 and 4: B grants group `devs` (alice is a member on A only) and
    // account 7, and alice is linked on A only: neither her A group
    // membership nor her A link reaches B's grants.
    st.reconcile_operator_links(&[link("alice", "ha")], at(2))
        .unwrap();
    st.commit_perm_snapshot(
        &snapshot(
            SnapshotScope::Repo { repo: kb.clone() },
            vec![g(Subject::Group("devs".into()), &kb), g(acct("7"), &kb)],
        ),
        &ok,
        None,
        at(3),
    )
    .unwrap();
    let v2 = SyncedVisibility::new(src.clone(), w.clock.clone(), c.clone());
    assert_eq!(
        names(&v2.view(&p("alice"), &s).unwrap(), &s),
        ["ha/r@refs/heads/main"],
        "an A link and A group membership reach nothing on B"
    );
    // Control: linked on B again, B's own account grant shows the repo.
    st.reconcile_operator_links(&[link("alice", "ha"), link("alice", "hb")], at(4))
        .unwrap();
    let v3 = SyncedVisibility::new(src, w.clock.clone(), c);
    assert_eq!(
        names(&v3.view(&p("alice"), &s).unwrap(), &s),
        ["ha/r@refs/heads/main", "hb/r@refs/heads/main"]
    );
}

// ---------------------------------------------------------- IdP link claims

mod idp {
    //! Design `deploy.md` §2.6, §2.8 item 5: an IdP link counts only while
    //! the principal's newest token asserts exactly that account, before
    //! its expiry; a host with a link that does not count is "not linked"
    //! for that request (links and groups), with no stale window.

    use super::*;
    use lanternfish_daemon::oidc::links::{AssertedLinks, LinkCounters, LinkMsg, apply};
    use lanternfish_scm::model::PrincipalId as Pid;
    use lanternfish_scm::store::IdpLinkOutcome;
    use std::collections::BTreeMap;

    const ALICE: &str = "oidc:alice";

    fn asserted() -> Arc<AssertedLinks> {
        let mut h = BTreeMap::new();
        h.insert(hid("ga"), ("gitea_id".to_string(), HostKind::Gitea));
        Arc::new(AssertedLinks::new(h, 1000))
    }

    fn says(a: &AssertedLinks, who: &str, account: Option<&str>, issued: f64) {
        let mut m = BTreeMap::new();
        m.insert(hid("ga"), account.map(str::to_string));
        a.record(who, &m, issued, (T0 + 3600) as f64, T0 as f64);
    }

    fn setup(w: &World) -> (RepoKey, Snap) {
        let k = key("ga", "r");
        w.mem.repo(&k, RepoVis::Private);
        w.mem.repo_snapshot(&k, at(0), &[(acct("7"), unit(&k))]);
        w.mem.user_snapshot(&hid("ga"), "7", at(0), true, &[]);
        let s = snap(1, &[(&k, w.bound(&k), &[("refs/heads/main", 'a')])]);
        (k, s)
    }

    /// Review M1 (perm-freshness): two tokens issued at the same instant
    /// that disagree unlink the host, and the next token (a later `iat`)
    /// clears it: a remap or a removal then re-add is never permanent.
    #[test]
    fn a_disagreeing_tie_clears_at_the_next_token() {
        let _log = log_sink::shared();
        let w = World::new();
        let (_k, s) = setup(&w);
        let a = asserted();
        let v = w.vis().with_idp_gate(a.clone());
        w.mem.link_idp(ALICE, &hid("ga"), "7", at(86_400));
        says(&a, ALICE, Some("7"), 100.0);
        assert!(!v.view(&p(ALICE), &s).unwrap().ref_ids().is_empty());
        says(&a, ALICE, Some("8"), 100.0);
        assert!(v.view(&p(ALICE), &s).unwrap().ref_ids().is_empty(), "tie");
        says(&a, ALICE, Some("7"), 100.0);
        assert!(
            v.view(&p(ALICE), &s).unwrap().ref_ids().is_empty(),
            "still the tie"
        );
        says(&a, ALICE, Some("7"), 101.0);
        assert!(
            !v.view(&p(ALICE), &s).unwrap().ref_ids().is_empty(),
            "cleared"
        );
        // Removal, then the same account re-added by a later token.
        says(&a, ALICE, None, 200.0);
        assert!(v.view(&p(ALICE), &s).unwrap().ref_ids().is_empty());
        says(&a, ALICE, Some("7"), 150.0);
        assert!(v.view(&p(ALICE), &s).unwrap().ref_ids().is_empty(), "older");
        says(&a, ALICE, Some("7"), 300.0);
        assert!(
            !v.view(&p(ALICE), &s).unwrap().ref_ids().is_empty(),
            "re-added"
        );
    }

    /// Review M-B (perm-freshness): the clock high-water mark judges stored
    /// evidence, not the token: a mark a few seconds ahead of the wall
    /// clock does not mask a link whose token is still valid by the real
    /// clock (as `claims::check` judged it).
    #[test]
    fn a_mark_a_few_seconds_ahead_does_not_mask_a_valid_link() {
        let _log = log_sink::shared();
        let w = World::new();
        let (_k, s) = setup(&w);
        let a = asserted();
        let v = w.vis().with_idp_gate(a.clone());
        w.mem.link_idp(ALICE, &hid("ga"), "7", at(86_400));
        let mut m = BTreeMap::new();
        m.insert(hid("ga"), Some("7".to_string()));
        // The token is valid for 3 more seconds by the real clock.
        a.record(ALICE, &m, 100.0, (T0 + 3) as f64, T0 as f64);
        assert!(!v.view(&p(ALICE), &s).unwrap().ref_ids().is_empty());
        w.mem.clock_high_water(at(5));
        assert!(
            !v.view(&p(ALICE), &s).unwrap().ref_ids().is_empty(),
            "a mark 5 s ahead masked a valid link"
        );
        // The stored link's own expiry is judged at the mark.
        w.mem.link_idp(ALICE, &hid("ga"), "7", at(4));
        assert!(
            v.view(&p(ALICE), &s).unwrap().ref_ids().is_empty(),
            "a stored link expired by the mark still counted"
        );
    }

    #[test]
    fn idp_link_counts_only_while_the_newest_token_asserts_it() {
        let _log = log_sink::shared();
        let w = World::new();
        let (_k, s) = setup(&w);
        let a = asserted();
        let v = w.vis().with_idp_gate(a.clone());
        w.mem.link_idp(ALICE, &hid("ga"), "7", at(86_400));
        let empty = v.view(&p("oidc:nobody"), &s).unwrap();
        // Committed, but no token of alice seen: not linked.
        let r = v.view(&p(ALICE), &s).unwrap();
        assert!(r.ref_ids().is_empty());
        assert!(hint(&r).contains("not linked"), "{}", hint(&r));
        // Asserted: visible.
        says(&a, ALICE, Some("7"), 100.0);
        assert_eq!(
            names(&v.view(&p(ALICE), &s).unwrap(), &s),
            ["ga/r@refs/heads/main"]
        );
        // A newer token without the claim: the very next view (same epoch,
        // cached facts) is unlinked, byte-equal to a never-linked view.
        let epoch = w.mem.acl_epoch().unwrap();
        says(&a, ALICE, None, 200.0);
        assert_eq!(w.mem.acl_epoch().unwrap(), epoch);
        let r = v.view(&p(ALICE), &s).unwrap();
        assert!(r.ref_ids().is_empty());
        assert_eq!(r.ref_ids(), empty.ref_ids());
        // An older, still-valid token re-asserting the claim changes nothing.
        says(&a, ALICE, Some("7"), 150.0);
        assert!(v.view(&p(ALICE), &s).unwrap().ref_ids().is_empty());
        // A newer token asserting another account: still not this link.
        says(&a, ALICE, Some("8"), 300.0);
        assert!(v.view(&p(ALICE), &s).unwrap().ref_ids().is_empty());
        // Two tokens issued at the same instant that disagree: unlinked.
        says(&a, ALICE, Some("7"), 400.0);
        assert!(!v.view(&p(ALICE), &s).unwrap().ref_ids().is_empty());
        says(&a, ALICE, Some("9"), 400.0);
        assert!(v.view(&p(ALICE), &s).unwrap().ref_ids().is_empty());
        // Without a gate (static mode) no IdP link ever counts.
        says(&a, ALICE, Some("7"), 500.0);
        assert!(w.vis().view(&p(ALICE), &s).unwrap().ref_ids().is_empty());
        // Another principal's assertion of the account does nothing.
        says(&a, "oidc:mallory", Some("7"), 600.0);
        assert!(v.view(&p("oidc:mallory"), &s).unwrap().ref_ids().is_empty());
    }

    /// The first answer after a first sign-in: the token asserts an
    /// account the link writer has not committed yet. The host still grants
    /// nothing (fail closed), but the note says the link is being made, not
    /// that there is none, and the condition clears with time alone. The
    /// note depends only on the caller's own token and the clock: an account
    /// another principal holds (the writer will refuse it) reads the same as
    /// a free one. Past a short window, or for a token that asserts nothing,
    /// it is "not linked" again, as before.
    #[test]
    fn a_first_sign_in_says_linking_until_the_link_is_committed() {
        let _log = log_sink::shared();
        let w = World::with_hosts(&[("ga", HostKind::Gitea)]);
        let (_k, s) = setup(&w);
        let a = asserted();
        let v = w.vis().with_idp_gate(a.clone());
        let linking = "host ga: linking to an account on this host";

        says(&a, ALICE, Some("7"), 100.0);
        let r = v.view(&p(ALICE), &s).unwrap();
        assert!(r.ref_ids().is_empty(), "visible before the commit");
        assert_eq!(hint(&r), linking);
        assert!(r.perm_stale().is_some_and(|d| d.wait_only));

        // Another principal claims the same account (the writer refuses
        // it), a third a free one: the same words.
        says(&a, "oidc:mallory", Some("7"), 100.0);
        says(&a, "oidc:carol", Some("99"), 100.0);
        let m = v.view(&p("oidc:mallory"), &s).unwrap();
        let c = v.view(&p("oidc:carol"), &s).unwrap();
        assert_eq!(hint(&m), linking);
        assert_eq!(hint(&m), hint(&c));
        assert_eq!(m.ref_ids(), c.ref_ids());

        // A token without the claim: not linked, as before.
        says(&a, "oidc:dave", None, 100.0);
        assert!(hint(&v.view(&p("oidc:dave"), &s).unwrap()).contains("not linked"));

        // Committed: visible, no condition left on the host.
        w.mem.link_idp(ALICE, &hid("ga"), "7", at(86_400));
        let r = v.view(&p(ALICE), &s).unwrap();
        assert_eq!(names(&r, &s), ["ga/r@refs/heads/main"]);
        assert_eq!(hint(&r), "");

        // A newer token naming the same account does not restart the
        // window; past it, a link never committed reads as not linked.
        w.clock.advance(Duration::from_secs(61));
        let mut same = BTreeMap::new();
        same.insert(hid("ga"), Some("7".to_string()));
        a.record(
            "oidc:mallory",
            &same,
            160.0,
            (T0 + 3600) as f64,
            (T0 + 61) as f64,
        );
        let m = v.view(&p("oidc:mallory"), &s).unwrap();
        assert!(m.ref_ids().is_empty());
        assert!(hint(&m).contains("not linked"), "{}", hint(&m));
        // A newer token naming another account starts a new window.
        let mut acc = BTreeMap::new();
        acc.insert(hid("ga"), Some("98".to_string()));
        a.record(
            "oidc:carol",
            &acc,
            161.0,
            (T0 + 3600) as f64,
            (T0 + 61) as f64,
        );
        assert_eq!(hint(&v.view(&p("oidc:carol"), &s).unwrap()), linking);
    }

    /// The only grant path is a group of the IdP-linked account: masking
    /// the link must drop the group too.
    #[test]
    fn group_paths_of_a_masked_idp_link_are_dropped() {
        let _log = log_sink::shared();
        let w = World::new();
        let k = key("ga", "g");
        w.mem.repo(&k, RepoVis::Private);
        w.mem.group(&hid("ga"), "team", &["7"]);
        w.mem
            .repo_snapshot(&k, at(0), &[(Subject::Group("team".into()), unit(&k))]);
        w.mem.user_snapshot(&hid("ga"), "7", at(0), true, &[]);
        let s = snap(1, &[(&k, w.bound(&k), &[("refs/heads/main", 'a')])]);
        let a = asserted();
        let v = w.vis().with_idp_gate(a.clone());
        w.mem.link_idp(ALICE, &hid("ga"), "7", at(86_400));
        says(&a, ALICE, Some("7"), 100.0);
        assert_eq!(
            names(&v.view(&p(ALICE), &s).unwrap(), &s),
            ["ga/g@refs/heads/main"]
        );
        says(&a, ALICE, None, 200.0);
        let r = v.view(&p(ALICE), &s).unwrap();
        assert!(
            r.ref_ids().is_empty(),
            "a group path survived the masked link"
        );
        assert!(hint(&r).contains("not linked"));
    }

    /// Expiry is enforced at request time, before any sweep deletes it.
    #[test]
    fn expired_idp_links_do_not_count() {
        let _log = log_sink::shared();
        let w = World::new();
        let (_k, s) = setup(&w);
        let a = asserted();
        let v = w.vis().with_idp_gate(a.clone());
        w.mem.link_idp(ALICE, &hid("ga"), "7", at(100));
        let mut m = BTreeMap::new();
        m.insert(hid("ga"), Some("7".to_string()));
        a.record(ALICE, &m, 1.0, (T0 + 100_000) as f64, T0 as f64);
        assert!(!v.view(&p(ALICE), &s).unwrap().ref_ids().is_empty());
        w.clock.advance(Duration::from_secs(100));
        assert!(v.view(&p(ALICE), &s).unwrap().ref_ids().is_empty());
        // And the assertion's own validity (the token's exp) bounds it too.
        let w = World::new();
        let (_k, s) = setup(&w);
        let v = w.vis().with_idp_gate(a.clone());
        w.mem.link_idp(ALICE, &hid("ga"), "7", at(86_400));
        let a2 = asserted();
        let v2 = w.vis().with_idp_gate(a2.clone());
        a2.record(ALICE, &m, 1.0, (T0 + 10) as f64, T0 as f64);
        assert!(!v2.view(&p(ALICE), &s).unwrap().ref_ids().is_empty());
        w.clock.advance(Duration::from_secs(11));
        assert!(v2.view(&p(ALICE), &s).unwrap().ref_ids().is_empty());
        drop(v);
    }

    /// Operator links are not subject to assertions.
    #[test]
    fn operator_links_are_unaffected() {
        let _log = log_sink::shared();
        let w = World::new();
        let (_k, s) = setup(&w);
        let a = asserted();
        let v = w.vis().with_idp_gate(a.clone());
        w.mem.link(ALICE, &hid("ga"), "7");
        says(&a, ALICE, None, 100.0);
        assert!(!v.view(&p(ALICE), &s).unwrap().ref_ids().is_empty());
    }

    /// The SQLite path: the link writer's step commits through the
    /// conflict rules, and the served view follows.
    #[test]
    fn sqlite_writer_conflicts_and_revocation() {
        let _log = log_sink::shared();
        use lanternfish_scm::caps::HostCaps;
        use lanternfish_scm::guard::{GuardConfig, GuardMode, SweepObservation, assess};
        use lanternfish_scm::model::{
            Grant, Granularity, IdentityId, PermSnapshot, RepoMeta, SnapshotScope,
        };
        use lanternfish_scm::store::{HostRecord, OperatorLink, Store, default_path};

        let w = World::new();
        let path = default_path(w._dir.path());
        let mut st = Store::open(&path).unwrap();
        st.upsert_host(
            &HostRecord {
                id: hid("ga"),
                base_url: "https://git.example.test".into(),
                caps: HostCaps::defaults(HostKind::Gitea),
                guard_mode: GuardMode::FailClosed,
            },
            at(0),
        )
        .unwrap();
        let ok = assess(
            &GuardConfig::default(),
            &SweepObservation {
                covered: 10,
                ..Default::default()
            },
        );
        let mut specs = Vec::new();
        for (n, acc) in [("r7", "7"), ("r8", "8")] {
            let k = key("ga", n);
            st.upsert_repo(
                &RepoMeta {
                    key: k.clone(),
                    repo_id: format!("ga/{n}"),
                    clone_url: "https://git.example.test/r.git".into(),
                    default_branch: Some("refs/heads/main".into()),
                    visibility: RepoVis::Private,
                    archived: false,
                    disabled: false,
                    fork_of: None,
                    repository_access_private: false,
                    guest_audience: Default::default(),
                    etag: None,
                    updated_at: None,
                },
                at(0),
            )
            .unwrap();
            st.commit_perm_snapshot(
                &PermSnapshot {
                    scope: SnapshotScope::Repo { repo: k.clone() },
                    as_of: at(0),
                    granularity: Granularity::Repo,
                    grants: vec![Grant {
                        subject: acct(acc),
                        unit: unit(&k),
                        level: None,
                        evidence_as_of: None,
                    }],
                    visibility: None,
                    complete: true,
                    lossy: vec![],
                    identity: IdentityId("sync".into()),
                },
                &ok,
                None,
                at(0),
            )
            .unwrap();
            specs.push((k.clone(), w.bound(&k)));
        }
        let sw = st.begin_sweep(&hid("ga"), "sync", "repo", at(0)).unwrap();
        st.finish_sweep(sw, 2, at(1)).unwrap();
        // Account 8 is operator-linked to bob.
        st.reconcile_operator_links(
            &[OperatorLink {
                principal: Pid("oidc:bob".into()),
                host: hid("ga"),
                account: "8".into(),
            }],
            at(1),
        )
        .unwrap();
        let s = snap(
            1,
            &[
                (&specs[0].0, specs[0].1.clone(), &[("refs/heads/main", 'a')]),
                (&specs[1].0, specs[1].1.clone(), &[("refs/heads/main", 'b')]),
            ],
        );
        let a = asserted();
        let src = Arc::new(StorePermSource::open(&path).unwrap());
        let v = SyncedVisibility::new(src, w.clock.clone(), cfg(&w.root)).with_idp_gate(a.clone());
        let counters = LinkCounters::default();
        let ttl = Duration::from_secs(86_400);
        let msg = |who: &str, acc: Option<&str>, issued: f64| LinkMsg {
            principal: Pid(who.into()),
            host: hid("ga"),
            account: acc.map(str::to_string),
            issued,
            exp: (T0 + 300) as f64,
        };

        // alice asserts 7: unlinked until the writer commits, then linked.
        says(&a, ALICE, Some("7"), 100.0);
        assert!(v.view(&p(ALICE), &s).unwrap().ref_ids().is_empty());
        assert_eq!(
            apply(
                &mut st,
                &msg(ALICE, Some("7"), 100.0),
                ttl,
                at(2),
                &counters
            )
            .unwrap(),
            Some(IdpLinkOutcome::Inserted)
        );
        assert_eq!(
            names(&v.view(&p(ALICE), &s).unwrap(), &s),
            ["ga/r7@refs/heads/main"]
        );
        // alice asserts bob's operator-linked 8: refused, and she loses 7.
        says(&a, ALICE, Some("8"), 200.0);
        assert_eq!(
            apply(
                &mut st,
                &msg(ALICE, Some("8"), 200.0),
                ttl,
                at(3),
                &counters
            )
            .unwrap(),
            Some(IdpLinkOutcome::ConflictOperator)
        );
        assert!(v.view(&p(ALICE), &s).unwrap().ref_ids().is_empty());
        assert_eq!(
            names(&v.view(&p("oidc:bob"), &s).unwrap(), &s),
            ["ga/r8@refs/heads/main"]
        );
        // alice back on 7; then carol claims 7 too: refused (no transfer).
        says(&a, ALICE, Some("7"), 300.0);
        apply(
            &mut st,
            &msg(ALICE, Some("7"), 300.0),
            ttl,
            at(4),
            &counters,
        )
        .unwrap();
        says(&a, "oidc:carol", Some("7"), 300.0);
        assert_eq!(
            apply(
                &mut st,
                &msg("oidc:carol", Some("7"), 300.0),
                ttl,
                at(4),
                &counters
            )
            .unwrap(),
            Some(IdpLinkOutcome::ConflictIdp)
        );
        assert!(v.view(&p("oidc:carol"), &s).unwrap().ref_ids().is_empty());
        assert!(!v.view(&p(ALICE), &s).unwrap().ref_ids().is_empty());
        assert_eq!(
            counters.conflicts.load(std::sync::atomic::Ordering::SeqCst),
            2
        );
        // The claim removed: unlinked at once, and the writer deletes it.
        says(&a, ALICE, None, 400.0);
        assert!(v.view(&p(ALICE), &s).unwrap().ref_ids().is_empty());
        let e = st.acl_epoch().unwrap();
        apply(&mut st, &msg(ALICE, None, 400.0), ttl, at(5), &counters).unwrap();
        assert!(st.acl_epoch().unwrap() > e);
        // Even a re-assertion now needs a new commit (none happened).
        says(&a, ALICE, Some("7"), 500.0);
        assert!(v.view(&p(ALICE), &s).unwrap().ref_ids().is_empty());
        // Expiry: the link lapses at exp + ttl, then the sweep deletes it.
        apply(
            &mut st,
            &msg(ALICE, Some("7"), 500.0),
            ttl,
            at(6),
            &counters,
        )
        .unwrap();
        assert!(!v.view(&p(ALICE), &s).unwrap().ref_ids().is_empty());
        let lapse = Duration::from_secs(300 + 86_400);
        let mut long = BTreeMap::new();
        long.insert(hid("ga"), Some("7".to_string()));
        a.record(ALICE, &long, 600.0, (T0 + 400_000) as f64, T0 as f64);
        w.clock.advance(lapse);
        assert!(v.view(&p(ALICE), &s).unwrap().ref_ids().is_empty());
        let e = st.acl_epoch().unwrap();
        let now_ms = UnixMillis(((T0 + 300 + 86_400) * 1000) as i64);
        assert_eq!(st.expire_idp_links(now_ms).unwrap(), 1);
        assert!(st.acl_epoch().unwrap() > e);
    }
}

/// Ranking design §5.1, §5.3 and §7.3 (D53 item 3): `full_view`, which
/// decides the ranked profile under `[serve.rank] profile = "auto"`, is
/// `Some(true)` only for a principal who reads every live ref of the
/// snapshot with no shortfall, and `Some(false)` in every state this view
/// withholds or discloses, judged on real store state: another repo
/// hidden, a suspended grant, the repo unsynced, suspended or pending, a
/// host never synced, no linked account on a host, permissions past
/// `max_staleness`, an unprobed principal, a lossy host, a repo its host
/// made unavailable, an unbound repo, and a tag held back.
#[test]
fn full_view_is_true_only_for_every_live_ref_without_shortfall() {
    let _log = log_sink::shared();
    // A fresh `SyncedVisibility` per call: no view cache in between.
    let full = |w: &World, s: &Snap, who: &str| {
        let v = w.vis();
        let view = v.view(&p(who), s).unwrap();
        v.full_view(&view, s)
    };
    // One Gitea host, fully synced; alice reads its one repo.
    let fresh = || {
        let w = World::with_hosts(&[("ga", HostKind::Gitea)]);
        let k = key("ga", "r");
        w.mem.repo(&k, RepoVis::Private);
        w.mem.repo_snapshot(&k, at(0), &[(acct("7"), unit(&k))]);
        w.mem.link("alice", &hid("ga"), "7");
        w.mem.user_snapshot(&hid("ga"), "7", at(0), true, &[]);
        let s = snap(
            1,
            &[(
                &k,
                w.bound(&k),
                &[("refs/heads/main", 'a'), ("refs/tags/v1", 'b')],
            )],
        );
        (w, k, s)
    };
    let (w, _, s) = fresh();
    assert_eq!(full(&w, &s, "alice"), Some(true));
    assert_eq!(
        full(&w, &s, "nobody"),
        Some(false),
        "unlinked, sees nothing"
    );

    // Another repo she cannot read.
    let (w, k, _) = fresh();
    let other = key("ga", "other");
    w.mem.repo(&other, RepoVis::Private);
    w.mem
        .repo_snapshot(&other, at(0), &[(acct("8"), unit(&other))]);
    let s = snap(
        1,
        &[
            (&k, w.bound(&k), &[("refs/heads/main", 'a')]),
            (&other, w.bound(&other), &[("refs/heads/main", 'b')]),
        ],
    );
    assert_eq!(full(&w, &s, "alice"), Some(false), "a hidden repo");

    // A suspended grant.
    let (w, k, s) = fresh();
    w.mem.suspend(&unit(&k), &acct("7"));
    assert_eq!(full(&w, &s, "alice"), Some(false), "suspended grant");

    // The repo unsynced or suspended, or pending a permission sync.
    for st in [RepoState::Unsynced, RepoState::Suspended] {
        let (w, k, s) = fresh();
        w.mem.set_repo_state(&k, st);
        assert_eq!(full(&w, &s, "alice"), Some(false), "{st:?}");
    }
    let (w, k, s) = fresh();
    w.mem.set_perm_state(&k, PermState::Pending);
    assert_eq!(full(&w, &s, "alice"), Some(false), "perm pending");

    // Permissions past `max_staleness`.
    let (w, _, s) = fresh();
    w.clock.advance(Duration::from_secs(86_401));
    assert_eq!(full(&w, &s, "alice"), Some(false), "stale permissions");

    // A second host never synced (alice linked and probed there).
    let (w, _, s) = fresh();
    w.mem.host(&hid("gb"), HostKind::Gitea);
    w.mem.link("alice", &hid("gb"), "70");
    w.mem.user_snapshot(&hid("gb"), "70", at(0), true, &[]);
    assert_eq!(full(&w, &s, "alice"), Some(false), "host never synced");

    // A second, synced host where alice has no linked account.
    let (w, _, s) = fresh();
    w.mem.host(&hid("gb"), HostKind::Gitea);
    w.mem.sweep(&hid("gb"), at(0));
    assert_eq!(full(&w, &s, "alice"), Some(false), "not linked on a host");

    // A linked account never probed (the direct grant still shows).
    let w = World::with_hosts(&[("ga", HostKind::Gitea)]);
    let k = key("ga", "r");
    w.mem.repo(&k, RepoVis::Private);
    w.mem.repo_snapshot(&k, at(0), &[(acct("7"), unit(&k))]);
    w.mem.link("alice", &hid("ga"), "7");
    let s = snap(1, &[(&k, w.bound(&k), &[("refs/heads/main", 'a')])]);
    let v = w.vis();
    assert_eq!(v.view(&p("alice"), &s).unwrap().ref_ids().len(), 1);
    assert_eq!(full(&w, &s, "alice"), Some(false), "unprobed");

    // A lossy host.
    let (w, _, s) = fresh();
    w.mem.set_host_lossy(&hid("ga"), true);
    assert_eq!(full(&w, &s, "alice"), Some(false), "lossy host");

    // The repo made unavailable by its host.
    let (w, k, s) = fresh();
    w.mem.host_off(&k, Some(HostOff::Disabled));
    assert_eq!(
        full(&w, &s, "alice"),
        Some(false),
        "host made it unavailable"
    );

    // An unbound repo (its mirror has no marker).
    let w = World::with_hosts(&[("ga", HostKind::Gitea)]);
    let k = key("ga", "r");
    w.mem.repo(&k, RepoVis::Private);
    w.mem.repo_snapshot(&k, at(0), &[(acct("7"), unit(&k))]);
    w.mem.link("alice", &hid("ga"), "7");
    w.mem.user_snapshot(&hid("ga"), "7", at(0), true, &[]);
    let s = snap(
        1,
        &[(&k, mirror(&w.root, &k, None), &[("refs/heads/main", 'a')])],
    );
    assert_eq!(full(&w, &s, "alice"), Some(false), "unbound");

    // Gerrit classes: a tag whose tip the store has not caught up with.
    let w = World::with_hosts(&[("ge", HostKind::Gerrit)]);
    let k = key("ge", "mono");
    w.mem.repo(&k, RepoVis::Private);
    w.mem.link("erin", &hid("ge"), "1000");
    w.mem.repo_snapshot(&k, at(0), &[]);
    w.mem
        .user_snapshot(&hid("ge"), "1000", at(0), true, &[class(&k, "c1")]);
    w.mem.classes(
        &k,
        Some(AclMode::Classes),
        &[("refs/heads/main", "c1"), ("refs/tags/v1.0", "c1")],
    );
    w.mem.tip(&k, "refs/heads/main", &commit('a'));
    w.mem.tip(&k, "refs/tags/v1.0", &commit('b'));
    let s = snap(
        1,
        &[(
            &k,
            w.bound(&k),
            &[("refs/heads/main", 'a'), ("refs/tags/v1.0", 'b')],
        )],
    );
    assert_eq!(full(&w, &s, "erin"), Some(true), "gerrit, caught up");
    w.mem.tip(&k, "refs/tags/v1.0", &commit('d'));
    assert_eq!(full(&w, &s, "erin"), Some(false), "a tag held back");
}

// ------------------------------------------- D80 (R52 phase A) guards
//
// Phase A lets a host sweep finish while one repo of it failed (design:
// docs/status/hidden-activity-freeze.md, R52 part 2). The rule recorded
// as D80 keeps the reported time D4-conservative: a repo's own time shows
// only when it is OLDER than the host's last complete sweep, never newer.
// These pass on main today; they pin the rule so Phase A cannot break it.

/// D80: a repo whose own snapshot is newer than the host's last complete
/// sweep (a targeted refresh, a sweep that never finished) never reports
/// that newer time.
#[test]
fn d80_a_repo_never_reports_a_newer_time_than_its_hosts_last_sweep() {
    let _log = log_sink::shared();
    let w = World::with_hosts(&[("ga", HostKind::Gitea)]);
    let k = key("ga", "r");
    w.mem.repo(&k, RepoVis::Private);
    w.mem.repo_snapshot(&k, at(500), &[(acct("7"), unit(&k))]);
    w.mem.link("alice", &hid("ga"), "7");
    w.mem.user_snapshot(&hid("ga"), "7", at(500), true, &[]);
    let s = snap(1, &[(&k, w.bound(&k), &[("refs/heads/main", 'a')])]);
    w.clock.advance(Duration::from_secs(510));
    let v = w.vis().view(&p("alice"), &s).unwrap();
    assert_eq!(names(&v, &s), ["ga/r@refs/heads/main"]);
    assert_eq!(
        v.perm_staleness_s(),
        510,
        "the host's last complete sweep (t0) bounds the report, not the repo's t0+500"
    );
}

/// D80: a repo that failed in the host's later sweeps keeps its own older
/// time: the report shows it, and past `max_staleness` its grant goes
/// with a host-level disclosure though the host sweep itself is fresh.
#[test]
fn d80_a_failed_repos_own_older_time_shows_through() {
    let _log = log_sink::shared();
    let w = World::with_hosts(&[("ga", HostKind::Gitea)]);
    let (bad, good) = (key("ga", "bad"), key("ga", "good"));
    w.mem.repo(&bad, RepoVis::Private);
    w.mem.repo(&good, RepoVis::Private);
    w.mem.repo_snapshot(&bad, at(0), &[(acct("7"), unit(&bad))]);
    w.mem.link("alice", &hid("ga"), "7");
    let s = snap(
        1,
        &[
            (&bad, w.bound(&bad), &[("refs/heads/main", 'a')]),
            (&good, w.bound(&good), &[("refs/heads/main", 'b')]),
        ],
    );
    // Later sweeps finish without `bad` (its sync fails); `good` is fresh.
    let later = at(1_000);
    w.mem.sweep(&hid("ga"), later);
    w.mem
        .repo_snapshot(&good, later, &[(acct("7"), unit(&good))]);
    w.mem.user_snapshot(&hid("ga"), "7", later, true, &[]);
    w.clock.advance(Duration::from_secs(1_010));
    let v = w.vis();
    let a = v.view(&p("alice"), &s).unwrap();
    assert_eq!(a.ref_ids().len(), 2);
    assert_eq!(a.perm_staleness_s(), 1_010, "bad's own t0 shows through");
    assert!(a.perm_stale().is_none(), "{}", hint(&a));
    // Past max_staleness of bad's own time (the host sweep is 1000 s
    // younger and still fresh, so is the user snapshot).
    w.mem.sweep(&hid("ga"), at(86_000));
    w.mem
        .repo_snapshot(&good, at(86_000), &[(acct("7"), unit(&good))]);
    w.mem.user_snapshot(&hid("ga"), "7", at(86_000), true, &[]);
    w.clock.advance(Duration::from_secs(85_400));
    let b = v.view(&p("alice"), &s).unwrap();
    assert_eq!(names(&b, &s), ["ga/good@refs/heads/main"]);
    assert_eq!(hint(&b), "host ga: permissions older than 86400s");
}

/// D80, Classes mode: until O22 is decided, a `Classes` reader
/// keeps today's host-level behaviour. The repo's own (structure) time is
/// repo-level state (L4) and must not move the reader's report.
#[test]
fn d80_classes_readers_keep_the_host_level_report() {
    let _log = log_sink::shared();
    let w = World::with_hosts(&[("ge", HostKind::Gerrit)]);
    let k = key("ge", "mono");
    w.mem.repo(&k, RepoVis::Private);
    w.mem.link("erin", &hid("ge"), "1000");
    // The structure was last derived at t0 (later sweeps failed on it).
    w.mem.repo_snapshot(&k, at(0), &[]);
    w.mem
        .classes(&k, Some(AclMode::Classes), &[("refs/heads/main", "c1")]);
    w.mem.tip(&k, "refs/heads/main", &commit('a'));
    let later = at(1_000);
    w.mem.sweep(&hid("ge"), later);
    w.mem
        .user_snapshot(&hid("ge"), "1000", later, true, &[class(&k, "c1")]);
    let s = snap(1, &[(&k, w.bound(&k), &[("refs/heads/main", 'a')])]);
    w.clock.advance(Duration::from_secs(1_010));
    let v = w.vis().view(&p("erin"), &s).unwrap();
    assert_eq!(names(&v, &s), ["ge/mono@refs/heads/main"]);
    assert_eq!(
        v.perm_staleness_s(),
        10,
        "no per-repo time for a Classes reader"
    );
    assert!(v.perm_stale().is_none(), "{}", hint(&v));
}

/// R67 (`status/rollback.md` §3, the store row "enum and JSON columns
/// without a `CHECK`"): a store value this release cannot read (here a
/// repo visibility a newer release might write) makes the view fail. The
/// serve role answers `internal`, as before, the same body for every call;
/// now the operator log gets one bounded line with a fixed kind and no
/// text: the store error's own text could name a repo, and a caller
/// triggers the line.
#[test]
fn an_unreadable_store_row_logs_one_bounded_cause_and_answers_internal() {
    let _log = log_sink::alone();
    use std::sync::Mutex;

    use lanternfish_daemon::visibility::store_failure_cause;
    use lanternfish_scm::caps::HostCaps;
    use lanternfish_scm::guard::{GuardConfig, GuardMode, SweepObservation, assess};
    use lanternfish_scm::model::{
        Grant, Granularity, HostAccount, IdentityId, PermSnapshot, PrincipalId, RepoMeta,
        SnapshotScope,
    };
    use lanternfish_scm::store::{HostRecord, OperatorLink, Store, default_path};
    use lanternfish_server::core::Core;
    use lanternfish_server::error::ToolError;
    use lanternfish_server::oplog::{self, Line};
    use lanternfish_server::snapshot::StaticSource;

    static LINES: Mutex<Vec<Line>> = Mutex::new(Vec::new());
    oplog::set_sink(Box::new(|l| LINES.lock().unwrap().push(l.clone())));

    let w = World::new();
    let path = default_path(w._dir.path());
    let mut st = Store::open(&path).unwrap();
    st.upsert_host(
        &HostRecord {
            id: hid("ha"),
            base_url: "https://ha.example.test".into(),
            caps: HostCaps::defaults(HostKind::Gitea),
            guard_mode: GuardMode::FailClosed,
        },
        at(0),
    )
    .unwrap();
    let k = key("ha", "secret-project");
    st.upsert_repo(
        &RepoMeta {
            key: k.clone(),
            repo_id: "ha/secret-project".into(),
            clone_url: "https://ha.example.test/secret-project.git".into(),
            default_branch: Some("refs/heads/main".into()),
            visibility: RepoVis::Private,
            archived: false,
            disabled: false,
            fork_of: None,
            repository_access_private: false,
            guest_audience: Default::default(),
            etag: None,
            updated_at: None,
        },
        at(0),
    )
    .unwrap();
    let ok = assess(
        &GuardConfig::default(),
        &SweepObservation {
            covered: 10,
            ..Default::default()
        },
    );
    let snapshot = |scope: SnapshotScope, grants: Vec<Grant>| PermSnapshot {
        scope,
        as_of: at(0),
        granularity: Granularity::Repo,
        grants,
        visibility: None,
        complete: true,
        lossy: vec![],
        identity: IdentityId("sync".into()),
    };
    st.commit_perm_snapshot(
        &snapshot(
            SnapshotScope::Repo { repo: k.clone() },
            vec![Grant {
                subject: acct("7"),
                unit: unit(&k),
                level: None,
                evidence_as_of: None,
            }],
        ),
        &ok,
        None,
        at(0),
    )
    .unwrap();
    st.commit_perm_snapshot(
        &snapshot(
            SnapshotScope::User {
                account: HostAccount {
                    host: hid("ha"),
                    account: "7".into(),
                },
            },
            vec![],
        ),
        &ok,
        None,
        at(0),
    )
    .unwrap();
    let sw = st.begin_sweep(&hid("ha"), "sync", "repo", at(0)).unwrap();
    st.finish_sweep(sw, 1, at(1)).unwrap();
    st.reconcile_operator_links(
        &[OperatorLink {
            principal: PrincipalId("alice".into()),
            host: hid("ha"),
            account: "7".into(),
        }],
        at(1),
    )
    .unwrap();

    let src = Arc::new(StorePermSource::open(&path).unwrap());
    let vis = Arc::new(SyncedVisibility::new(src, w.clock.clone(), cfg(&w.root)));
    let mk = || snap(1, &[(&k, w.bound(&k), &[("refs/heads/main", 'a')])]);
    let s: Arc<dyn IndexSnapshot> = Arc::new(mk());
    assert_eq!(
        names(&vis.view(&p("alice"), s.as_ref()).unwrap(), &mk()),
        ["ha/secret-project@refs/heads/main"]
    );

    // A value a newer release could store, behind the writer's back.
    {
        let c = rusqlite::Connection::open(&path).unwrap();
        c.execute("UPDATE repo SET visibility = 'sealed'", [])
            .unwrap();
        c.execute("UPDATE acl_epoch SET epoch = epoch + 1", [])
            .unwrap();
    }
    let e = vis.view(&p("alice"), s.as_ref()).unwrap_err();
    // A principal linked to no account on the host reads no repo row here:
    // its view succeeds, and holds nothing of the repo (fail closed).
    let bob = vis.view(&p("bob"), s.as_ref()).unwrap();
    assert!(names(&bob, &mk()).is_empty());
    assert!(format!("{e:#}").contains("corrupt row"), "{e:#}");
    let cause = store_failure_cause(&e);
    assert_eq!(cause.kind, "store_corrupt_row");
    assert_eq!(cause.text, None);

    let core = Core::new(Arc::new(StaticSource::new(s.clone())), vis, w.clock.clone());
    let want = serde_json::to_string(&ToolError::internal().to_json()).unwrap();
    // Alice's facts read the row (a principal linked to no host reads no
    // repo row, and is served as before).
    for _ in 0..3 {
        let got = core.begin(&p("alice"), None).map(drop).unwrap_err();
        assert_eq!(serde_json::to_string(&got.to_json()).unwrap(), want);
    }
    oplog::flush();
    let lines: Vec<Line> = LINES
        .lock()
        .unwrap()
        .iter()
        .filter(|l| l.site == "core.view")
        .cloned()
        .collect();
    assert_eq!(
        lines,
        [Line {
            site: "core.view",
            kind: "store_corrupt_row",
            text: None,
            suppressed: 0,
        }]
    );
}

/// R124 slice 2 (`team-eval.md` §4 T8, TM P6): a link just enrolled, before
/// the host's first user round for that account, is disclosed as pending
/// at host level ("permissions not yet probed"), naming no repo; once the
/// user snapshot commits the disclosure clears and the grant applies. Per
/// host kind with a host check (GitLab, Bitbucket Cloud, GitHub, Gitea),
/// through the real path: `enroll_add`, the round's
/// `reconcile_operator_links_with`, the SQLite store, `StorePermSource`.
#[test]
fn new_link_is_disclosed_pending_until_snapshot() {
    let _log = log_sink::shared();
    use lanternfish_scm::caps::HostCaps;
    use lanternfish_scm::guard::{GuardConfig, GuardMode, SweepObservation, assess};
    use lanternfish_scm::model::{
        Grant, Granularity, HostAccount, IdentityId, PermSnapshot, RepoMeta, SnapshotScope,
    };
    use lanternfish_scm::store::{EnrollAdd, EnrollKey, EnrolledDesire, HostRecord, Store};

    let ekey = EnrollKey::from_bytes(&[5u8; 32]).unwrap();
    for (h, kind, account) in [
        ("gl", HostKind::GitLab, "17"),
        (
            "bc",
            HostKind::Bbc,
            "{0c0a0c0a-0b0b-4c4c-8d8d-0e0e0e0e0e0e}",
        ),
        ("gh", HostKind::GitHub, "583231"),
        ("ga", HostKind::Gitea, "7"),
    ] {
        let w = World::with_hosts(&[]);
        let path = w._dir.path().join("state.sqlite");
        let mut st = Store::open(&path).unwrap();
        st.upsert_host(
            &HostRecord {
                id: hid(h),
                base_url: format!("https://{h}.example.test"),
                caps: HostCaps::defaults(kind),
                guard_mode: GuardMode::FailClosed,
            },
            at(0),
        )
        .unwrap();
        let k = key(h, "r");
        st.upsert_repo(
            &RepoMeta {
                key: k.clone(),
                repo_id: format!("{h}/r"),
                clone_url: format!("https://{h}.example.test/r.git"),
                default_branch: Some("refs/heads/main".into()),
                visibility: RepoVis::Private,
                archived: false,
                disabled: false,
                fork_of: None,
                repository_access_private: false,
                guest_audience: Default::default(),
                etag: None,
                updated_at: None,
            },
            at(0),
        )
        .unwrap();
        let ok = assess(
            &GuardConfig::default(),
            &SweepObservation {
                covered: 10,
                ..Default::default()
            },
        );
        let grant = Grant {
            subject: acct(account),
            unit: unit(&k),
            level: None,
            evidence_as_of: None,
        };
        st.commit_perm_snapshot(
            &PermSnapshot {
                scope: SnapshotScope::Repo { repo: k.clone() },
                as_of: at(0),
                granularity: Granularity::Repo,
                grants: vec![grant.clone()],
                visibility: None,
                complete: true,
                lossy: vec![],
                identity: IdentityId("sync".into()),
            },
            &ok,
            None,
            at(0),
        )
        .unwrap();
        let sw = st.begin_sweep(&hid(h), "sync", "repo", at(0)).unwrap();
        st.finish_sweep(sw, 1, at(1)).unwrap();
        // Enrolled, and the next round's reconcile puts the link in place.
        st.enroll_add(
            &EnrollAdd {
                principal_id: "eval:jane".into(),
                display: "jane".into(),
                kind: "user".into(),
                token_mac: ekey.token_mac("lfe_jane"),
                expires_at: at(30 * 86_400).0,
                unchecked: false,
                links: vec![(hid(h), account.into())],
            },
            &ekey,
            at(1),
        )
        .unwrap();
        st.reconcile_operator_links_with(
            &[],
            &EnrolledDesire {
                key: Some(&ekey),
                hosts: &[h.to_string()],
            },
            at(1),
        )
        .unwrap();
        let v = SyncedVisibility::new(
            Arc::new(StorePermSource::open(&path).unwrap()),
            w.clock.clone(),
            cfg(&w.root),
        );
        let s = snap(1, &[(&k, w.bound(&k), &[("refs/heads/main", 'a')])]);
        w.clock.advance(Duration::from_secs(2));
        let pending = v.view(&p("eval:jane"), &s).unwrap();
        let hd = hint(&pending);
        assert!(
            hd.contains(&format!(
                "host {h}: permissions not yet probed for this principal"
            )),
            "{h}: {hd}"
        );
        assert!(!hd.contains(&format!("{h}/r")), "{h}: names no repo: {hd}");
        // R124 operator UX P12: only time clears it, so the wire entry
        // suggests a retry, not a narrower scope.
        assert!(
            pending.perm_stale().is_some_and(|d| d.wait_only),
            "{h}: {hd}"
        );
        // The user round commits: the disclosure clears, the grant applies.
        st.commit_perm_snapshot(
            &PermSnapshot {
                scope: SnapshotScope::User {
                    account: HostAccount {
                        host: hid(h),
                        account: account.into(),
                    },
                },
                as_of: at(2),
                granularity: Granularity::Repo,
                grants: vec![grant],
                visibility: None,
                complete: true,
                lossy: vec![],
                identity: IdentityId("sync".into()),
            },
            &ok,
            None,
            at(2),
        )
        .unwrap();
        let done = v.view(&p("eval:jane"), &s).unwrap();
        assert!(
            !hint(&done).contains(&format!("host {h}")),
            "{h}: {}",
            hint(&done)
        );
        assert_eq!(names(&done, &s), [format!("{h}/r@refs/heads/main")], "{h}");
    }
}

/// R124 operator UX review round 1 L2: "not yet probed" makes the
/// `perm_stale` entry wait-only (its hint says to retry later) only when it
/// is the principal's only condition on every host. Mixed with another
/// condition, on the same host (permissions past `max_staleness`) or on
/// another host (never synced, not linked), `wait_only` is false.
#[test]
fn not_yet_probed_mixed_with_another_condition_is_not_wait_only() {
    let _log = log_sink::shared();
    use lanternfish_scm::caps::HostCaps;
    use lanternfish_scm::guard::GuardMode;
    use lanternfish_scm::store::{EnrollAdd, EnrollKey, EnrolledDesire, HostRecord, Store};

    let ekey = EnrollKey::from_bytes(&[5u8; 32]).unwrap();
    for other_host in [false, true] {
        let w = World::with_hosts(&[]);
        let path = w._dir.path().join("state.sqlite");
        let mut st = Store::open(&path).unwrap();
        let mut hosts = vec!["gl"];
        if other_host {
            hosts.push("gx");
        }
        for h in &hosts {
            st.upsert_host(
                &HostRecord {
                    id: hid(h),
                    base_url: format!("https://{h}.example.test"),
                    caps: HostCaps::defaults(HostKind::GitLab),
                    guard_mode: GuardMode::FailClosed,
                },
                at(0),
            )
            .unwrap();
        }
        // Only `gl` is swept; `gx` (when present) never is.
        let sw = st.begin_sweep(&hid("gl"), "sync", "repo", at(0)).unwrap();
        st.finish_sweep(sw, 0, at(1)).unwrap();
        st.enroll_add(
            &EnrollAdd {
                principal_id: "eval:jane".into(),
                display: "jane".into(),
                kind: "user".into(),
                token_mac: ekey.token_mac("lfe_jane"),
                expires_at: at(30 * 86_400).0,
                unchecked: false,
                links: vec![(hid("gl"), "17".into())],
            },
            &ekey,
            at(1),
        )
        .unwrap();
        st.reconcile_operator_links_with(
            &[],
            &EnrolledDesire {
                key: Some(&ekey),
                hosts: &["gl".to_string()],
            },
            at(1),
        )
        .unwrap();
        let v = SyncedVisibility::new(
            Arc::new(StorePermSource::open(&path).unwrap()),
            w.clock.clone(),
            cfg(&w.root),
        );
        let s = snap(1, &[]);
        if other_host {
            w.clock.advance(Duration::from_secs(2));
            let view = v.view(&p("eval:jane"), &s).unwrap();
            let hd = hint(&view);
            assert!(
                hd.contains("host gl: permissions not yet probed for this principal")
                    && hd.contains("host gx: never synced"),
                "{hd}"
            );
            assert!(view.perm_stale().is_some_and(|d| !d.wait_only), "{hd}");
        } else {
            // Alone, it is wait-only (the guard of the case below).
            w.clock.advance(Duration::from_secs(2));
            let view = v.view(&p("eval:jane"), &s).unwrap();
            assert!(
                view.perm_stale().is_some_and(|d| d.wait_only),
                "{}",
                hint(&view)
            );
            // Past max_staleness: the same host has a second condition.
            w.clock.advance(Duration::from_secs(2 * 86_400));
            let view = v.view(&p("eval:jane"), &s).unwrap();
            let hd = hint(&view);
            assert!(
                hd.contains("permissions older than")
                    && hd.contains("permissions not yet probed for this principal"),
                "{hd}"
            );
            assert!(view.perm_stale().is_some_and(|d| !d.wait_only), "{hd}");
        }
    }
}

// ------------------------------------------------- R115 (e): the evidence floor

/// R115 test 28 (§3.6, M2, N3), in its leak-safe form (status note, step
/// (e)). On Bitbucket Cloud a sweep is a pass over many rounds, so the
/// start of the last finished pass ages to about 2D. The host figure is
/// therefore not `last_repo_sweep`:
/// - `perm_as_of` is the principal's own evidence floor: the oldest
///   honoured `as_of` of the units they hold (E5; a host-wide floor over
///   every repo would show a hidden repo's read time);
/// - a unit of theirs that aged out raises "older than" (D4, as before);
/// - the host-wide trigger is the start of the pass now running: once it
///   is past `max_staleness` (the sync stopped), every linked principal is
///   told, with or without a surviving grant.
#[test]
fn the_host_figure_is_the_evidence_floor_during_a_pass() {
    let _log = log_sink::shared();
    // Pass k started at t0 and finished.
    let w = World::with_hosts(&[("bc", HostKind::Bbc)]);
    let bc = hid("bc");
    let (a, b) = (key("bc", "a"), key("bc", "b"));
    for k in [&a, &b] {
        w.mem.repo(k, RepoVis::Private);
    }
    w.mem.repo_snapshot(&a, at(200), &[(acct("7"), unit(&a))]);
    // Pass k finished at 50 000 s; pass k+1 began then and has read `b`
    // so far.
    w.mem.finish_pass(&bc, at(0), at(50_000));
    w.mem.open_pass(&bc, at(50_000));
    w.mem
        .repo_snapshot(&b, at(50_000), &[(acct("7"), unit(&b))]);
    w.mem.link("alice", &bc, "7");
    w.mem.link("bob", &bc, "8");
    w.mem.user_snapshot(&bc, "7", at(86_000), true, &[]);
    w.mem.user_snapshot(&bc, "8", at(86_000), true, &[]);
    let s = snap(
        1,
        &[
            (&a, w.bound(&a), &[("refs/heads/main", 'a')]),
            (&b, w.bound(&b), &[("refs/heads/main", 'b')]),
        ],
    );

    // Midway through pass k+1: pass k's start is 86 500 s old, past the
    // bound, while every repo's evidence is within it.
    w.clock.advance(Duration::from_secs(86_500));
    let v = w.vis().view(&p("alice"), &s).unwrap();
    assert_eq!(
        names(&v, &s),
        ["bc/a@refs/heads/main", "bc/b@refs/heads/main"]
    );
    assert_eq!(v.perm_staleness_s(), 86_300, "alice's floor is a's as_of");
    assert_eq!(hint(&v), "", "no host hint while the pass runs");
    let v = w.vis().view(&p("bob"), &s).unwrap();
    assert!(v.ref_ids().is_empty());
    // Review MEDIUM-1 (a D80 exception on pass hosts): bob holds no unit,
    // so his figure is his own user snapshot's, 500 s, though the evidence
    // that he cannot read `a` is 86 300 s old.
    assert_eq!(v.perm_staleness_s(), 500, "bob's figure is his own");
    assert_eq!(hint(&v), "", "bob: the last pass finished recently");

    // `a` ages out before pass k+1 reaches it again: alice is told (her
    // unit is dropped); bob holds nothing on `a` and is not.
    w.clock.advance(Duration::from_secs(200));
    let v = w.vis().view(&p("alice"), &s).unwrap();
    assert_eq!(names(&v, &s), ["bc/b@refs/heads/main"]);
    assert_eq!(hint(&v), "host bc: permissions older than 86400s");
    assert_eq!(hint(&w.vis().view(&p("bob"), &s).unwrap()), "");

    // The sync stops: the running pass's start passes the bound and every
    // repo ages out. Bob, with no surviving grant, is told.
    let now = at(50_000 + 86_401);
    w.mem
        .user_snapshot(&bc, "7", at(86_000 + 40_000), true, &[]);
    w.mem
        .user_snapshot(&bc, "8", at(86_000 + 40_000), true, &[]);
    w.clock
        .advance(Duration::from_millis((now.0 - at(86_700).0) as u64));
    let v = w.vis().view(&p("bob"), &s).unwrap();
    assert_eq!(hint(&v), "host bc: permissions older than 86400s");
    let v = w.vis().view(&p("alice"), &s).unwrap();
    assert!(v.ref_ids().is_empty());
    assert_eq!(hint(&v), "host bc: permissions older than 86400s");
}

/// R115 (e) review HIGH-1, scenario A: the sync was down for longer than
/// `max_staleness` and a new pass has just opened. Every repo has aged
/// out; bob, holding nothing and with a fresh user snapshot, is still told,
/// until a pass finishes. Red when an opened pass row refreshes the host
/// trigger.
#[test]
fn a_pass_opened_after_an_outage_keeps_the_host_hint() {
    let _log = log_sink::shared();
    let w = World::with_hosts(&[("bc", HostKind::Bbc)]);
    let bc = hid("bc");
    let a = key("bc", "a");
    w.mem.repo(&a, RepoVis::Private);
    w.mem.repo_snapshot(&a, at(100), &[(acct("7"), unit(&a))]);
    w.mem.link("bob", &bc, "8");
    // Pass k finished at 0 (the world's sweep); nothing ran for D + 1 h.
    let reopen = at(86_400 + 3_600);
    w.mem.open_pass(&bc, reopen);
    w.mem.user_snapshot(&bc, "8", reopen, true, &[]);
    let s = snap(1, &[(&a, w.bound(&a), &[("refs/heads/main", 'a')])]);
    w.clock.advance(Duration::from_secs(86_400 + 3_700));
    let v = w.vis().view(&p("bob"), &s).unwrap();
    assert!(v.ref_ids().is_empty());
    assert_eq!(hint(&v), "host bc: permissions older than 86400s");
}

/// R115 (e) review HIGH-1, scenario B (a crash loop): a pass opened at
/// 1 000 s never finished; a restart past `max_staleness` opened another.
/// Bob is still told. Red when an opened pass row refreshes the trigger.
#[test]
fn a_pass_reopened_in_a_crash_loop_keeps_the_host_hint() {
    let _log = log_sink::shared();
    let w = World::with_hosts(&[("bc", HostKind::Bbc)]);
    let bc = hid("bc");
    let a = key("bc", "a");
    w.mem.repo(&a, RepoVis::Private);
    w.mem.repo_snapshot(&a, at(1_000), &[(acct("7"), unit(&a))]);
    w.mem.link("bob", &bc, "8");
    w.mem.open_pass(&bc, at(1_000));
    let reopen = at(1_000 + 86_400 + 3_600);
    w.mem.open_pass(&bc, reopen);
    w.mem.user_snapshot(&bc, "8", reopen, true, &[]);
    let s = snap(1, &[(&a, w.bound(&a), &[("refs/heads/main", 'a')])]);
    w.clock.advance(Duration::from_secs(1_000 + 86_400 + 3_700));
    let v = w.vis().view(&p("bob"), &s).unwrap();
    assert!(v.ref_ids().is_empty());
    assert_eq!(hint(&v), "host bc: permissions older than 86400s");
}

/// R115 (e) re-read N1 (design decision: close it, fail closed): a pass
/// longer than `max_staleness` finishes with the repos it read first
/// already past the bound. Its `finished_at` must not quiet the host hint:
/// bob, holding nothing and with a fresh user snapshot, is told until a
/// pass shorter than the bound finishes. Only the bit moves: bob's figure
/// stays his own user snapshot's (no time from the pass row reaches him).
/// Red when the trigger is `pass_finished` alone.
#[test]
fn a_pass_longer_than_the_bound_keeps_the_host_hint() {
    let _log = log_sink::shared();
    let w = World::with_hosts(&[("bc", HostKind::Bbc)]);
    let bc = hid("bc");
    let a = key("bc", "a");
    w.mem.repo(&a, RepoVis::Private);
    // Pass k started at 0, read `a` first, and finished at D + 10 000 s.
    w.mem.repo_snapshot(&a, at(100), &[(acct("7"), unit(&a))]);
    let finished = at(86_400 + 10_000);
    w.mem.finish_pass(&bc, at(0), finished);
    w.mem.open_pass(&bc, finished);
    w.mem.link("bob", &bc, "8");
    w.mem.user_snapshot(&bc, "8", finished, true, &[]);
    let s = snap(1, &[(&a, w.bound(&a), &[("refs/heads/main", 'a')])]);
    w.clock.advance(Duration::from_secs(86_400 + 10_100));
    let v = w.vis().view(&p("bob"), &s).unwrap();
    assert!(v.ref_ids().is_empty());
    assert_eq!(v.perm_staleness_s(), 100, "bob's figure is his own");
    assert_eq!(
        hint(&v),
        "host bc: permissions older than 86400s",
        "a pass longer than the bound must not quiet the hint"
    );

    // Pass k+1, shorter than the bound, re-reads `a` and finishes: quiet.
    w.mem
        .repo_snapshot(&a, at(86_400 + 10_500), &[(acct("7"), unit(&a))]);
    w.mem.finish_pass(&bc, finished, at(86_400 + 11_000));
    w.clock.advance(Duration::from_secs(1_000));
    let v = w.vis().view(&p("bob"), &s).unwrap();
    assert_eq!(v.perm_staleness_s(), 1_100, "bob's figure is his own");
    assert_eq!(hint(&v), "", "a pass within the bound finished");
}

/// R115 (e), hidden equals absent: the floor and its hints are byte-identical
/// whether a repo alice cannot see exists or not, whatever its evidence:
/// older than hers, aged out, or the only fresh evidence on the host.
#[test]
fn the_evidence_floor_is_the_same_whether_a_hidden_repo_exists_or_not() {
    let _log = log_sink::shared();
    /// `(names, perm_as_of, staleness, hint)` of alice's view at 86 500 s.
    fn alice(hidden: Option<UnixMillis>, own: bool) -> (Vec<String>, SystemTime, u64, String) {
        let w = World::with_hosts(&[("bc", HostKind::Bbc)]);
        let bc = hid("bc");
        let (a, h) = (key("bc", "a"), key("bc", "h"));
        w.mem.finish_pass(&bc, at(0), at(50_000));
        w.mem.link("alice", &bc, "7");
        w.mem.link("bob", &bc, "8");
        w.mem.user_snapshot(&bc, "7", at(86_000), true, &[]);
        let mut specs: Vec<RepoSpec<'_>> = Vec::new();
        w.mem.repo(&a, RepoVis::Private);
        if own {
            w.mem.repo_snapshot(&a, at(200), &[(acct("7"), unit(&a))]);
        } else {
            w.mem.repo_snapshot(&a, at(200), &[(acct("9"), unit(&a))]);
        }
        specs.push((&a, w.bound(&a), &[("refs/heads/main", 'a')]));
        if let Some(t) = hidden {
            w.mem.repo(&h, RepoVis::Private);
            w.mem.repo_snapshot(&h, t, &[(acct("8"), unit(&h))]);
            specs.push((&h, w.bound(&h), &[("refs/heads/main", 'c')]));
        }
        let s = snap(1, &specs);
        w.clock.advance(Duration::from_secs(86_500));
        let v = w.vis().view(&p("alice"), &s).unwrap();
        (
            names(&v, &s),
            v.perm_as_of(),
            v.perm_staleness_s(),
            hint(&v),
        )
    }
    for own in [true, false] {
        let absent = alice(None, own);
        for (case, t) in [
            ("older than alice's", at(150)),
            ("aged out", at(50)),
            ("the only fresh evidence", at(50_000)),
        ] {
            assert_eq!(
                alice(Some(t), own),
                absent,
                "own grant {own}: hidden repo {case}"
            );
        }
    }
}

/// R175: `[quickstart]` tells only the principal it names that the setup
/// skipped directories. Every other principal's view, and the answers
/// built from it, are those of a server with nothing skipped.
#[test]
fn setup_skipped_reaches_only_the_named_principal() {
    let _log = log_sink::shared();
    let w = World::with_hosts(&[("pg", HostKind::PlainGit)]);
    let k = key("pg", "r");
    w.mem.repo(&k, RepoVis::Private);
    w.mem.link("alice", &hid("pg"), "a");
    w.mem.link("bob", &hid("pg"), "b");
    w.mem
        .repo_snapshot(&k, at(0), &[(acct("a"), unit(&k)), (acct("b"), unit(&k))]);
    let s = snap(1, &[(&k, w.bound(&k), &[("refs/heads/main", 'a')])]);
    let plain = w.vis();
    let told = w.vis().with_setup_skipped("alice".into(), 3);
    let alice = told.view(&p("alice"), &s).unwrap();
    assert_eq!(alice.setup_skipped(), Some(3));
    assert!(!alice.has_no_shortfall());
    let entries = lanternfish_server::meta::finish_skipped(vec![
        lanternfish_server::meta::setup_skipped_entry(3),
    ]);
    assert!(lanternfish_server::meta::has_view_shortfall(&entries));
    for who in ["bob", "carol"] {
        let a = told.view(&p(who), &s).unwrap();
        let b = plain.view(&p(who), &s).unwrap();
        assert_eq!(a.setup_skipped(), None, "{who}");
        assert_eq!(a.ref_ids(), b.ref_ids(), "{who}");
        assert_eq!(a.has_no_shortfall(), b.has_no_shortfall(), "{who}");
        assert_eq!(format!("{a:?}"), format!("{b:?}"), "{who}");
    }
}

/// R175 (review M1): the config `init` writes reaches the serving
/// visibility through the code the serve role builds it with
/// (`run::serving_visibility`): with `[quickstart]`, the principal it
/// names gets the count and every other principal's view is that of the
/// same config without the section.
#[test]
fn the_quickstart_section_reaches_the_serving_visibility() {
    let _log = log_sink::shared();
    use lanternfish_daemon::quickstart::{PRINCIPAL, RepoEntry, Spec, render};
    let w = World::with_hosts(&[("local", HostKind::PlainGit)]);
    let data = w.root.parent().unwrap();
    let spec = Spec {
        port: 8443,
        disk_floor_gb: 1,
        local: vec![RepoEntry {
            path: "r".into(),
            url: "git://127.0.0.1:9418/r/.git".into(),
            default_branch: None,
        }],
        urls: Vec::new(),
        skipped: 3,
    };
    let text = render(&spec, Path::new("/etc/lanternfish"), data);
    let told = lanternfish_daemon::config::Config::parse(&text).unwrap();
    assert!(told.quickstart.is_some(), "{text}");
    let mut plain = told.clone();
    plain.quickstart = None;
    let build = |c: &lanternfish_daemon::config::Config| {
        lanternfish_daemon::run::serving_visibility(c, w.mem.clone(), w.clock.clone(), None)
            .unwrap()
    };
    let (told, plain) = (build(&told), build(&plain));
    let k = key("local", "r");
    w.mem.repo(&k, RepoVis::Private);
    let s = snap(1, &[(&k, w.bound(&k), &[("refs/heads/main", 'a')])]);
    let me = told.view(&p(PRINCIPAL), &s).unwrap();
    assert_eq!(me.setup_skipped(), Some(3));
    assert!(!me.has_no_shortfall());
    for who in ["alice", "other"] {
        let a = told.view(&p(who), &s).unwrap();
        let b = plain.view(&p(who), &s).unwrap();
        assert_eq!(a.setup_skipped(), None, "{who}");
        assert_eq!(format!("{a:?}"), format!("{b:?}"), "{who}");
    }
}

/// What the index role says of repositories over its limits reaches a
/// reader of the whole repository, and changes nothing for anyone else:
/// not for a stranger, and not for a reader of some refs, for whom the
/// limit may come from refs that are hidden.
#[test]
fn an_index_limit_is_told_to_readers_of_the_whole_repo_only() {
    let _log = log_sink::shared();
    use lanternfish_daemon::indexer::OVER_LIMIT_FILE;
    use lanternfish_server::visibility::{HeldWhy, NotIndexed};
    let w = World::new();
    let index = w.root.with_file_name("index");
    std::fs::create_dir(&index).unwrap();
    let (r, new, mono) = (key("ga", "r"), key("ga", "new"), key("ge", "mono"));
    for k in [&r, &new, &mono] {
        w.mem.repo(k, RepoVis::Private);
    }
    for k in [&r, &new] {
        w.mem.repo_snapshot(k, at(0), &[(acct("7"), unit(k))]);
        w.mem.tip(k, "refs/heads/main", &commit('d'));
        w.mem.tip(k, "refs/heads/more", &commit('e'));
        let id = format!("ga/{}", k.repo.as_str());
        w.mem.repo_meta(k, &id, Some("refs/heads/main"));
    }
    w.mem.link("alice", &hid("ga"), "7");
    w.mem.user_snapshot(&hid("ga"), "7", at(0), true, &[]);
    w.mem.repo_snapshot(&mono, at(0), &[]);
    w.mem.link("erin", &hid("ge"), "1000");
    let sees = [class(&mono, "c1")];
    w.mem.user_snapshot(&hid("ge"), "1000", at(0), true, &sees);
    let classes = [
        ("refs/heads/main", "c1"),
        ("refs/heads/more", "c1"),
        ("refs/heads/hidden", "c2"),
    ];
    w.mem.classes(&mono, Some(AclMode::Classes), &classes);
    for (name, _) in classes {
        w.mem.tip(&mono, name, &commit('d'));
    }
    // The default moved to a ref erin sees: she is told, held or not.
    w.mem.repo_meta(&mono, "ge/mono", Some("refs/heads/more"));
    let main = [("refs/heads/main", 'a')];
    let s = snap(
        1,
        &[(&r, w.bound(&r), &main), (&mono, w.bound(&mono), &main)],
    );
    let vis = w.vis().with_index_dir(index.clone());
    let view = |who: &str| vis.view(&p(who), &s).unwrap();
    // Only the file changes, and is seen, while the store does not.
    w.mem.at_version(Some(1));
    let who = ["alice", "erin", "nobody"];
    let before = who.map(|x| view(x).pending().cloned().unwrap());
    let (r_id, new_id) = ("ga/r".to_string(), "ga/new".to_string());
    assert!(before[0].held_repos.is_empty());
    assert_eq!(before[1].default_moved["ge/mono"], "refs/heads/more");
    assert!(before[0].unindexed_repos.contains(&new_id));
    let more = &before[1].refs.values().next().unwrap()["refs/heads/more"];
    assert_eq!(more.why, NotIndexed::Indexing);

    let say = |keys: &[&RepoKey]| {
        let text = serde_json::to_vec(keys).unwrap();
        let tmp = index.join("new");
        std::fs::write(&tmp, text).unwrap();
        std::fs::rename(&tmp, index.join(OVER_LIMIT_FILE)).unwrap();
    };
    say(&[&r, &new, &mono]);
    let after = who.map(|x| view(x).pending().cloned().unwrap());
    for (id, served) in [(&r_id, true), (&new_id, false)] {
        let h = &after[0].held_repos[id];
        assert_eq!((&h.why, h.served), (&HeldWhy::IndexLimit, served), "{id}");
    }
    // Not "being indexed", so no advice to retry.
    assert!(after[0].refs.is_empty() && after[0].unindexed_repos.is_empty());
    assert!(!view("alice").has_no_shortfall());
    assert_eq!(after[1..], before[1..]);

    // Up to date, or not named: no hold.
    say(&[&r]);
    assert_eq!(view("alice").pending().unwrap().held_repos.len(), 1);
    w.mem.at_version(None);
    w.mem.tip(&r, "refs/heads/main", &commit('a'));
    w.mem.forget_tip(&r, "refs/heads/more");
    assert!(view("alice").pending().unwrap().held_repos.is_empty());
    // A file that cannot be read hides nothing.
    std::fs::write(index.join(OVER_LIMIT_FILE), "{").unwrap();
    let p = view("alice").pending().cloned().unwrap();
    assert!(p.held_repos.is_empty() && p.unindexed_repos.contains(&new_id));
}
