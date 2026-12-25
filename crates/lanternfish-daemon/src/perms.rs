//! Where the synced view's facts come from (design `e2e.md` §4.1).
//!
//! [`PermFactsSource`] is the read seam: the SQLite store
//! ([`StorePermSource`], the production path) and an in-memory store
//! ([`MemPermStore`], the test double the unit and leak tests drive) both
//! implement it. The rules that turn facts into a view live in
//! [`crate::visibility`], once, so both sources are judged the same way.

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::sync::Mutex;

use anyhow::{Context, Result};
use lanternfish_scm::caps::HostKind;
use lanternfish_scm::model::DropReason;
use lanternfish_scm::model::{
    AclMode, AclUnit, HostId, PrincipalId, RepoKey, Subject, UnixMillis, Visibility,
};
use lanternfish_scm::store::{
    ExplicitFact, GrantFact, HostPermFacts, LinkFacts, LinkSource, ObservedTip, PermFacts,
    PermState, PollFacts, RepoPermFacts, RepoRefState, RepoState, Store,
};

/// The read side the synced view is computed from.
pub trait PermFactsSource: Send + Sync + std::fmt::Debug {
    /// The current ACL epoch (one cheap read per request).
    fn acl_epoch(&self) -> Result<u64>;
    /// `p`'s facts, read at one epoch ([`PermFacts::epoch`]).
    fn facts(&self, p: &PrincipalId) -> Result<PermFacts>;
    /// Every known repo key (for the per-generation binding).
    fn repo_keys(&self) -> Result<Vec<RepoKey>>;
    /// The store's current commit (peeled) of a tag. Read per request:
    /// tip moves do not bump the epoch (design §4.2).
    fn tag_tip(&self, repo: &RepoKey, name: &str) -> Result<Option<String>>;
    /// Repos with an open sync error, its `since` and the refs whose
    /// fetch failed (TM-G8). Read per request: a reconcile records and
    /// clears them without bumping the epoch, so they never travel in
    /// cached facts.
    fn sync_errors(&self) -> Result<BTreeMap<RepoKey, OpenSyncError>>;
    /// A version of [`PermFactsSource::ref_state`]: equal versions mean
    /// an equal state (TM-G10). `None`: unknown, so every request re-reads.
    fn ref_state_version(&self) -> Result<Option<i64>>;
    /// Every repo's stored tips (with when they were observed), dropped
    /// refs, display id and default branch, read in one transaction.
    fn ref_state(&self) -> Result<BTreeMap<RepoKey, RepoRefState>>;
    /// D37: for each `(repo, ref, commit)`, when the stored tip last
    /// stopped being `commit`; `None` when not recorded.
    fn tip_left_at(&self, q: &[(RepoKey, String, String)]) -> Result<Vec<Option<UnixMillis>>>;
}

/// An open sync error as the visibility layer sees it (TM-G8).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OpenSyncError {
    /// The first failure.
    pub since: UnixMillis,
    /// The refs whose fetch failed (`repo_sync_error.advertised_json`):
    /// on a `Classes` repo only a principal who can see one of them may
    /// learn of the error.
    pub refs: BTreeSet<String>,
}

/// The SQLite store, read-only (the serve role's connection).
#[derive(Debug)]
pub struct StorePermSource {
    store: Mutex<Store>,
}

impl StorePermSource {
    /// Open the store at `path` read-only.
    pub fn open(path: &Path) -> Result<Self> {
        Ok(StorePermSource {
            store: Mutex::new(
                Store::open_read_only(path)
                    .with_context(|| format!("opening the scm store {}", path.display()))?,
            ),
        })
    }

    /// R152: the reads every principal's facts make whatever the
    /// principal ([`Store::perm_probe`]): the serve role is ready only
    /// while they succeed.
    pub fn probe(&self) -> Result<()> {
        self.with(|s| Ok(s.perm_probe()?))
    }

    fn with<T>(&self, f: impl FnOnce(&Store) -> Result<T>) -> Result<T> {
        let s = self
            .store
            .lock()
            .map_err(|_| anyhow::anyhow!("store lock poisoned"))?;
        f(&s)
    }
}

impl PermFactsSource for StorePermSource {
    fn acl_epoch(&self) -> Result<u64> {
        self.with(|s| Ok(s.acl_epoch()?))
    }
    fn facts(&self, p: &PrincipalId) -> Result<PermFacts> {
        self.with(|s| Ok(s.perm_facts(p)?))
    }
    fn repo_keys(&self) -> Result<Vec<RepoKey>> {
        self.with(|s| Ok(s.repo_keys()?))
    }
    fn tag_tip(&self, repo: &RepoKey, name: &str) -> Result<Option<String>> {
        self.with(|s| {
            Ok(s.ref_tips(repo)?
                .get(name)
                .map(|t| t.commit().as_str().to_string()))
        })
    }
    fn sync_errors(&self) -> Result<BTreeMap<RepoKey, OpenSyncError>> {
        self.with(|s| {
            Ok(s.sync_errors()?
                .into_iter()
                .map(|(k, e)| {
                    let o = OpenSyncError {
                        since: e.since,
                        refs: e.advertised.into_keys().collect(),
                    };
                    (k, o)
                })
                .collect())
        })
    }
    fn ref_state_version(&self) -> Result<Option<i64>> {
        // Changes on every commit of another connection: the sync role's
        // writer, in this process or another (split roles).
        self.with(|s| Ok(Some(s.data_version()?)))
    }
    fn ref_state(&self) -> Result<BTreeMap<RepoKey, RepoRefState>> {
        self.with(|s| Ok(s.ref_state()?))
    }
    fn tip_left_at(&self, q: &[(RepoKey, String, String)]) -> Result<Vec<Option<UnixMillis>>> {
        self.with(|s| Ok(s.tip_left_at(q)?))
    }
}

// ---------------------------------------------------------------- in-memory

#[derive(Debug, Clone)]
struct MemRepo {
    state: RepoState,
    perm_state: PermState,
    visibility: Visibility,
    acl_mode: Option<AclMode>,
    ref_classes: BTreeMap<String, String>,
    tips: BTreeMap<String, String>,
    /// When each tip was observed (TM-G10; absent: the epoch).
    tip_at: BTreeMap<String, UnixMillis>,
    dropped: BTreeMap<String, DropReason>,
    /// (ref, commit) → when the tip last left that commit (D37).
    left: BTreeMap<(String, String), UnixMillis>,
    repo_id: String,
    default_branch: Option<String>,
    discovered_at: UnixMillis,
    /// Schedule facts (`None`: not tracked, so no repo-level lag claim).
    poll: Option<PollFacts>,
    host_off: Option<lanternfish_scm::store::HostOff>,
    /// `repo_structure_hold.since`, if held.
    structure_held_since: Option<UnixMillis>,
    /// `repo_sync_hold` (D37): cause and since.
    sync_hold: Option<(lanternfish_scm::store::StoredHoldCause, UnixMillis)>,
    /// `repo_unnameable` (R117): unnameable branches and tags.
    unnameable: u32,
}

#[derive(Debug, Clone)]
struct MemGrant {
    unit: AclUnit,
    subject: Subject,
    as_of: UnixMillis,
    /// From a repo snapshot (else from a user snapshot).
    repo_scope: bool,
}

#[derive(Debug, Default)]
struct Mem {
    epoch: u64,
    hosts: BTreeMap<HostId, HostPermFacts>,
    repos: BTreeMap<RepoKey, MemRepo>,
    /// (host, account) → (principal, source, IdP expiry).
    links: BTreeMap<(HostId, String), (PrincipalId, LinkSource, Option<UnixMillis>)>,
    /// (host, account) → (as_of, complete).
    user_snapshots: BTreeMap<(HostId, String), (UnixMillis, bool)>,
    /// (host, group) → accounts.
    groups: BTreeMap<(HostId, String), BTreeSet<String>>,
    grants: Vec<MemGrant>,
    /// (unit id, subject kind, subject id).
    suspensions: BTreeSet<(String, String, String)>,
    explicit: Vec<(PrincipalId, ExplicitFact)>,
    sync_errors: BTreeMap<RepoKey, OpenSyncError>,
    clock_high_water: Option<UnixMillis>,
}

/// An in-memory permission store with the SQLite store's selection
/// semantics (what [`Store::perm_facts`] returns). A test double: every
/// mutation bumps the epoch, like the store's writers.
#[derive(Debug, Default)]
pub struct MemPermStore {
    m: Mutex<Mem>,
    /// What it answers as its version; none until a test sets one.
    version: Mutex<Option<i64>>,
}

impl MemPermStore {
    pub fn new() -> Self {
        Self::default()
    }

    /// The refs are at version `v` until told otherwise, whatever changes.
    pub fn at_version(&self, v: Option<i64>) {
        *self.version.lock().unwrap_or_else(|e| e.into_inner()) = v;
    }

    fn edit<T>(&self, f: impl FnOnce(&mut Mem) -> T) -> T {
        let mut m = self.m.lock().unwrap_or_else(|e| e.into_inner());
        let out = f(&mut m);
        m.epoch += 1;
        out
    }

    /// Add or replace a host.
    pub fn host(&self, id: &HostId, kind: HostKind) {
        self.edit(|m| {
            m.hosts.insert(
                id.clone(),
                HostPermFacts {
                    kind,
                    ref_read_acl: kind == HostKind::Gerrit,
                    last_repo_sweep: None,
                    pass_finished: None,
                    pass_started: None,
                    lossy: false,
                    undiscovered: false,
                },
            );
        })
    }

    /// Record a finished repo sweep of `host` that started and finished
    /// at `at`.
    pub fn sweep(&self, host: &HostId, at: UnixMillis) {
        self.finish_pass(host, at, at)
    }

    /// R115: record a finished repo sweep (a pass) of `host` that started
    /// at `started` and finished at `finished`.
    pub fn finish_pass(&self, host: &HostId, started: UnixMillis, finished: UnixMillis) {
        self.edit(|m| {
            if let Some(h) = m.hosts.get_mut(host) {
                h.last_repo_sweep = h.last_repo_sweep.max(Some(started));
                // The store's one-row pair (review LOW-4): the newest
                // finished pass's own start, never the newest start.
                if h.pass_finished.is_none_or(|f| finished >= f) {
                    h.pass_finished = Some(finished);
                    h.pass_started = Some(started);
                }
            }
        })
    }

    /// R115: open a repo sweep (a pass) of `host` at `at`, not yet
    /// finished. Like the store, no host fact moves with it (review
    /// HIGH-1: an opened row is no evidence that the sync is healthy).
    pub fn open_pass(&self, _host: &HostId, _at: UnixMillis) {
        self.edit(|_| {})
    }

    /// Mark a host's repo snapshots lossy (or not).
    pub fn set_host_lossy(&self, host: &HostId, lossy: bool) {
        self.edit(|m| {
            if let Some(h) = m.hosts.get_mut(host) {
                h.lossy = lossy;
            }
        })
    }

    /// Add a repo (pending, like a newly discovered one).
    pub fn repo(&self, key: &RepoKey, visibility: Visibility) {
        self.edit(|m| {
            m.repos.insert(
                key.clone(),
                MemRepo {
                    state: RepoState::Active,
                    perm_state: PermState::Pending,
                    visibility,
                    acl_mode: None,
                    ref_classes: BTreeMap::new(),
                    tips: BTreeMap::new(),
                    tip_at: BTreeMap::new(),
                    dropped: BTreeMap::new(),
                    left: BTreeMap::new(),
                    sync_hold: None,
                    unnameable: 0,
                    structure_held_since: None,
                    repo_id: String::new(),
                    default_branch: None,
                    discovered_at: UnixMillis(0),
                    poll: None,
                    host_off: None,
                },
            );
        })
    }

    pub fn set_repo_state(&self, key: &RepoKey, state: RepoState) {
        self.edit(|m| {
            if let Some(r) = m.repos.get_mut(key) {
                r.state = state;
            }
        })
    }

    pub fn set_perm_state(&self, key: &RepoKey, perm: PermState) {
        self.edit(|m| {
            if let Some(r) = m.repos.get_mut(key) {
                r.perm_state = perm;
            }
        })
    }

    /// Set a `ref_read_acl` repo's layout and ref → class assignment.
    pub fn classes(&self, key: &RepoKey, mode: Option<AclMode>, classes: &[(&str, &str)]) {
        self.edit(|m| {
            if let Some(r) = m.repos.get_mut(key) {
                r.acl_mode = mode;
                r.ref_classes = classes
                    .iter()
                    .map(|(a, b)| (a.to_string(), b.to_string()))
                    .collect();
            }
        })
    }

    /// The code host makes the repo unavailable (D37), or no longer. No
    /// epoch bump (inventory writes it).
    pub fn host_off(&self, key: &RepoKey, off: Option<lanternfish_scm::store::HostOff>) {
        let mut m = self.m.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(r) = m.repos.get_mut(key) {
            r.host_off = off;
        }
    }

    /// Record the display id and default branch unless recorded (the
    /// sync role's first reconcile). No epoch bump.
    pub fn meta_if_absent(&self, key: &RepoKey, repo_id: &str, default_branch: &str) {
        let mut m = self.m.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(r) = m.repos.get_mut(key) {
            // Only a repo whose metadata was never recorded (a recorded
            // absent default stays absent).
            if r.repo_id.is_empty() {
                r.repo_id = repo_id.to_string();
                r.default_branch = Some(default_branch.to_string());
            }
        }
    }

    /// Record the store's tip of a ref unless one is recorded (a store
    /// that matches what is served, as after a reconcile the indexer has
    /// caught up with). No epoch bump.
    pub fn tip_if_absent(&self, key: &RepoKey, name: &str, commit: &str) {
        let mut m = self.m.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(r) = m.repos.get_mut(key) {
            r.tips
                .entry(name.to_string())
                .or_insert_with(|| commit.to_string());
        }
    }

    /// Set the store's tip (commit) of a ref. Does **not** bump the epoch,
    /// like a reconcile.
    pub fn tip(&self, key: &RepoKey, name: &str, commit: &str) {
        let mut m = self.m.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(r) = m.repos.get_mut(key) {
            r.tips.insert(name.to_string(), commit.to_string());
        }
    }

    /// The display id and default branch the store records (TM-G10: what
    /// a repo not in the served generation is disclosed under).
    pub fn repo_meta(&self, key: &RepoKey, repo_id: &str, default_branch: Option<&str>) {
        let mut m = self.m.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(r) = m.repos.get_mut(key) {
            r.repo_id = repo_id.to_string();
            r.default_branch = default_branch.map(str::to_string);
        }
    }

    /// The repo's schedule facts as the sync role persists them, and when
    /// inventory discovered it (no epoch bump: a reconcile writes them).
    /// `None` (the default) makes no repo-level lag claim.
    pub fn poll(&self, key: &RepoKey, discovered_at: UnixMillis, poll: Option<PollFacts>) {
        let mut m = self.m.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(r) = m.repos.get_mut(key) {
            r.discovered_at = discovered_at;
            r.poll = poll;
        }
    }

    /// A stored tip deleted with no record of when it left its commit (a
    /// store from before `ref_tip_left`, or past its 64-move cap).
    pub fn forget_tip(&self, key: &RepoKey, name: &str) {
        let mut m = self.m.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(r) = m.repos.get_mut(key) {
            r.tips.remove(name);
            r.tip_at.remove(name);
            r.left.retain(|(n, _), _| n != name);
        }
    }

    /// A stored tip observed at `at`, as a reconcile writes it (no epoch
    /// bump). `None` deletes it.
    pub fn tip_observed(&self, key: &RepoKey, name: &str, commit: Option<&str>, at: UnixMillis) {
        let mut m = self.m.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(r) = m.repos.get_mut(key) {
            if let Some(old) = r.tips.get(name)
                && commit != Some(old.as_str())
            {
                r.left.insert((name.to_string(), old.clone()), at);
            }
            match commit {
                Some(c) => {
                    r.tips.insert(name.to_string(), c.to_string());
                    r.tip_at.insert(name.to_string(), at);
                    r.dropped.remove(name);
                }
                None => {
                    r.tips.remove(name);
                    r.tip_at.remove(name);
                }
            }
        }
    }

    /// D37: the sync role skips `key` for `cause` since `since`
    /// (`repo_sync_hold`; `None` clears it). No epoch bump. The cause is
    /// the stored string, read as the store reads it (an unknown one is
    /// `StoredHoldCause::Unknown`, R68 review L1).
    pub fn sync_hold(&self, key: &RepoKey, hold: Option<(&str, UnixMillis)>) {
        let mut m = self.m.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(r) = m.repos.get_mut(key) {
            r.sync_hold = hold.map(|(c, t)| (lanternfish_scm::store::StoredHoldCause::parse(c), t));
        }
    }

    /// R117: `key`'s last advertisement named `n` branches or tags that
    /// cannot be stored (`repo_unnameable`; 0 clears it). No epoch bump.
    pub fn unnameable_refs(&self, key: &RepoKey, n: u32) {
        let mut m = self.m.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(r) = m.repos.get_mut(key) {
            r.unnameable = n;
        }
    }

    /// Mirror the persisted Gerrit structure hold for a fixture repository,
    /// first held at `since` (kept by a later call, as the store keeps it).
    pub fn hold_structure(&self, key: &RepoKey, since: UnixMillis) {
        let mut m = self.m.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(r) = m.repos.get_mut(key) {
            r.structure_held_since.get_or_insert(since);
        }
    }

    /// D37: every recorded (ref, commit, when the tip left it) of `key`.
    pub fn tip_left(&self, key: &RepoKey) -> Vec<(String, String, UnixMillis)> {
        let m = self.m.lock().unwrap_or_else(|e| e.into_inner());
        m.repos.get(key).map_or_else(Vec::new, |r| {
            r.left
                .iter()
                .map(|((n, c), at)| (n.clone(), c.clone(), *at))
                .collect()
        })
    }

    /// A ref dropped by policy (`ref_dropped`; no epoch bump).
    pub fn drop_ref(&self, key: &RepoKey, name: &str, reason: DropReason) {
        let mut m = self.m.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(r) = m.repos.get_mut(key) {
            r.tips.remove(name);
            r.tip_at.remove(name);
            r.dropped.insert(name.to_string(), reason);
        }
    }

    /// Open (`Some(since)`, with the refs whose fetch failed) or clear a
    /// repo's sync error. Does **not** bump the epoch, like a reconcile.
    pub fn sync_error(&self, key: &RepoKey, since: Option<UnixMillis>, refs: &[&str]) {
        let mut m = self.m.lock().unwrap_or_else(|e| e.into_inner());
        match since {
            Some(t) => m.sync_errors.insert(
                key.clone(),
                OpenSyncError {
                    since: t,
                    refs: refs.iter().map(|r| r.to_string()).collect(),
                },
            ),
            None => m.sync_errors.remove(key),
        };
    }

    /// Commit a repo snapshot: replaces every grant on the repo's units and
    /// moves it out of `pending` (S1).
    pub fn repo_snapshot(&self, key: &RepoKey, as_of: UnixMillis, grants: &[(Subject, AclUnit)]) {
        self.edit(|m| {
            m.grants.retain(|g| !(g.repo_scope && g.unit.repo() == key));
            for (s, u) in grants {
                assert_eq!(u.repo(), key, "grant outside the snapshot's repo");
                m.grants.push(MemGrant {
                    unit: u.clone(),
                    subject: s.clone(),
                    as_of,
                    repo_scope: true,
                });
            }
            if let Some(r) = m.repos.get_mut(key) {
                r.perm_state = PermState::Ok;
            }
        })
    }

    /// Commit a user snapshot for an account: its account grants are
    /// replaced by `units`.
    pub fn user_snapshot(
        &self,
        host: &HostId,
        account: &str,
        as_of: UnixMillis,
        complete: bool,
        units: &[AclUnit],
    ) {
        self.edit(|m| {
            let subj = Subject::Account(account.to_string());
            m.grants
                .retain(|g| g.repo_scope || !(g.subject == subj && &g.unit.repo().host == host));
            for u in units {
                m.grants.push(MemGrant {
                    unit: u.clone(),
                    subject: subj.clone(),
                    as_of,
                    repo_scope: false,
                });
            }
            m.user_snapshots
                .insert((host.clone(), account.to_string()), (as_of, complete));
        })
    }

    pub fn link(&self, p: &str, host: &HostId, account: &str) {
        self.edit(|m| {
            m.links.insert(
                (host.clone(), account.to_string()),
                (PrincipalId(p.to_string()), LinkSource::Operator, None),
            );
        })
    }

    /// An IdP link (design `deploy.md` §2.6), lapsing at `expires_at`.
    pub fn link_idp(&self, p: &str, host: &HostId, account: &str, expires_at: UnixMillis) {
        self.edit(|m| {
            m.links.insert(
                (host.clone(), account.to_string()),
                (
                    PrincipalId(p.to_string()),
                    LinkSource::Idp,
                    Some(expires_at),
                ),
            );
        })
    }

    pub fn unlink(&self, host: &HostId, account: &str) {
        self.edit(|m| {
            m.links.remove(&(host.clone(), account.to_string()));
        })
    }

    pub fn group(&self, host: &HostId, group: &str, accounts: &[&str]) {
        self.edit(|m| {
            m.groups.insert(
                (host.clone(), group.to_string()),
                accounts.iter().map(|a| a.to_string()).collect(),
            );
        })
    }

    pub fn suspend(&self, unit: &AclUnit, subject: &Subject) {
        self.edit(|m| {
            m.suspensions.insert((
                unit.unit_id(),
                subject.kind_str().to_string(),
                subject.id_str().to_string(),
            ));
        })
    }

    /// Set the clock high-water mark (review L1); the SQLite store only
    /// raises it, this double sets it as given.
    pub fn clock_high_water(&self, t: UnixMillis) {
        self.edit(|m| m.clock_high_water = Some(t))
    }

    pub fn explicit(&self, p: &str, unit: &AclUnit, expires_at: Option<UnixMillis>) {
        self.edit(|m| {
            m.explicit.push((
                PrincipalId(p.to_string()),
                ExplicitFact {
                    unit: unit.clone(),
                    expires_at,
                },
            ));
        })
    }

    pub fn revoke_explicit(&self, p: &str, unit: &AclUnit) {
        self.edit(|m| {
            m.explicit.retain(|(q, e)| !(q.0 == p && &e.unit == unit));
        })
    }
}

impl PermFactsSource for MemPermStore {
    fn acl_epoch(&self) -> Result<u64> {
        Ok(self.m.lock().unwrap_or_else(|e| e.into_inner()).epoch)
    }

    fn facts(&self, p: &PrincipalId) -> Result<PermFacts> {
        let m = self.m.lock().unwrap_or_else(|e| e.into_inner());
        let mut f = PermFacts {
            epoch: m.epoch,
            hosts: m.hosts.clone(),
            clock_high_water: m.clock_high_water,
            ..PermFacts::default()
        };
        for ((h, a), (q, source, expires_at)) in &m.links {
            if q == p {
                f.links.push(LinkFacts {
                    host: h.clone(),
                    account: a.clone(),
                    user_snapshot: m.user_snapshots.get(&(h.clone(), a.clone())).copied(),
                    source: *source,
                    expires_at: *expires_at,
                });
            }
        }
        for ((h, g), members) in &m.groups {
            if f.links
                .iter()
                .any(|l| &l.host == h && members.contains(&l.account))
            {
                f.groups.insert((h.clone(), g.clone()));
            }
        }
        let mut grants = BTreeSet::new();
        for g in &m.grants {
            let host = &g.unit.repo().host;
            let mine = match &g.subject {
                Subject::Account(a) => f.links.iter().any(|l| &l.host == host && &l.account == a),
                Subject::Group(x) => f.groups.contains(&(host.clone(), x.clone())),
                _ => true,
            };
            if mine {
                grants.insert(GrantFact {
                    unit: g.unit.clone(),
                    subject: g.subject.clone(),
                    as_of: g.as_of,
                    suspended: m.suspensions.contains(&(
                        g.unit.unit_id(),
                        g.subject.kind_str().to_string(),
                        g.subject.id_str().to_string(),
                    )),
                });
            }
        }
        f.grants = grants.into_iter().collect();
        f.explicit = m
            .explicit
            .iter()
            .filter(|(q, _)| q == p)
            .map(|(_, e)| e.clone())
            .collect();
        for k in f
            .grants
            .iter()
            .map(|g| g.unit.repo())
            .chain(f.explicit.iter().map(|e| e.unit.repo()))
        {
            if let Some(r) = m.repos.get(k) {
                f.repos.insert(
                    k.clone(),
                    RepoPermFacts {
                        state: r.state,
                        perm_state: r.perm_state,
                        visibility: r.visibility,
                        acl_mode: r.acl_mode,
                        ref_classes: r.ref_classes.clone(),
                        assigned_classes: r.ref_classes.values().cloned().collect(),
                    },
                );
            }
        }
        Ok(f)
    }

    fn repo_keys(&self) -> Result<Vec<RepoKey>> {
        Ok(self
            .m
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .repos
            .keys()
            .cloned()
            .collect())
    }

    fn tag_tip(&self, repo: &RepoKey, name: &str) -> Result<Option<String>> {
        Ok(self
            .m
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .repos
            .get(repo)
            .and_then(|r| r.tips.get(name).cloned()))
    }

    fn sync_errors(&self) -> Result<BTreeMap<RepoKey, OpenSyncError>> {
        Ok(self
            .m
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .sync_errors
            .clone())
    }
    fn ref_state_version(&self) -> Result<Option<i64>> {
        Ok(*self.version.lock().unwrap_or_else(|e| e.into_inner()))
    }
    fn tip_left_at(&self, q: &[(RepoKey, String, String)]) -> Result<Vec<Option<UnixMillis>>> {
        let m = self.m.lock().unwrap_or_else(|e| e.into_inner());
        Ok(q.iter()
            .map(|(k, n, c)| {
                m.repos
                    .get(k)
                    .and_then(|r| r.left.get(&(n.clone(), c.clone())).copied())
            })
            .collect())
    }
    fn ref_state(&self) -> Result<BTreeMap<RepoKey, RepoRefState>> {
        let m = self.m.lock().unwrap_or_else(|e| e.into_inner());
        Ok(m.repos
            .iter()
            .map(|(k, r)| {
                let tips = r
                    .tips
                    .iter()
                    .map(|(n, c)| {
                        let at = r.tip_at.get(n).copied().unwrap_or(UnixMillis(0));
                        (
                            n.clone(),
                            ObservedTip {
                                commit: c.clone(),
                                fetched_at: at,
                            },
                        )
                    })
                    .collect();
                (
                    k.clone(),
                    RepoRefState {
                        repo_id: r.repo_id.clone(),
                        default_branch: r.default_branch.clone(),
                        state: r.state,
                        discovered_at: r.discovered_at,
                        poll: r.poll,
                        tips,
                        dropped: r.dropped.clone(),
                        host_off: r.host_off,
                        sync_hold: r.sync_hold,
                        structure_held_since: r.structure_held_since,
                        unnameable: r.unnameable,
                    },
                )
            })
            .collect())
    }
}
