//! Visibility (design §3.3): which refs of a snapshot a principal can see.
//!
//! - A repo is visible iff at least one of its refs is visible.
//! - An invisible repo or ref is treated *exactly* like a nonexistent one.
//! - The view is evaluated per request, never cached in a lease, so a
//!   revocation applies at once (D4).
//!
//! Every response row that names a ref is built from a [`RefHandle`], and
//! the only way to get one is [`VisibleView::handle`], which returns `None`
//! for an invisible ref:
//!
//! ```compile_fail
//! // RefHandle has no public constructor.
//! let h = lanternfish_server::visibility::RefHandle { id: 0, _priv: () };
//! ```
//!
//! ```compile_fail
//! // Nor a conversion from a raw id.
//! let h: lanternfish_server::visibility::RefHandle = 0u32.into();
//! ```

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::time::SystemTime;

use anyhow::{Context, Result, bail};
use roaring::RoaringBitmap;
use serde::{Deserialize, Serialize};

use crate::canon::{self, PathGlob, RefGlob};
use crate::principal::Principal;
use crate::snapshot::IndexSnapshot;

/// Where permissions came from (D4 `perm_source`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum PermSource {
    /// Static configuration (`AllVisible`, `RefSetVisibility`).
    Static,
    /// Synced from the code hosts (P7, design `e2e.md` §4).
    Synced,
}

/// The host-level under-grant disclosure of a view (design `e2e.md` §4.4):
/// rendered as one `perm_stale` entry of `skipped[]` with an empty scope.
/// Built only from host-wide facts and the principal's own state, so it
/// never names a repo or ref.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PermStale {
    /// How many hosts the hint covers.
    pub hosts: u64,
    /// `host <id>: <condition>[, ...]; host <id>: ...`, hosts sorted.
    pub hint: String,
    /// Every condition clears with time alone: the principal's permissions
    /// are not yet probed (a link made since the host's last user round,
    /// R124 operator UX P12). Only retrying later helps: the entry's hint
    /// says so (`meta::perm_stale_entry`). Internal: never serialized.
    pub wait_only: bool,
}

/// An open sync error of a repo the principal can see (TM-G8,
/// security-gaps §3.4): the host's latest objects failed the fetch-time
/// integrity checks and the repo serves older content. Rendered as one
/// `sync_error` entry of `skipped[]` scoped to the repo; it names no ref,
/// object or msg-id.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RepoSyncError {
    /// The snapshot's repo id (a repo with at least one visible ref).
    pub repo: String,
    /// The first failure.
    pub since: SystemTime,
}

/// Why a visible ref is not served (security-gaps §5.1).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NotIndexed {
    /// Synced into the store, not yet in the served generation.
    Indexing,
    /// Dropped by policy, a cap or the object checks (`ref_dropped`; the
    /// wire reason, e.g. `ref_cap`). Disclosed only where a caller names
    /// the ref exactly, never under a glob or a whole-repo scope (§9 O4).
    Dropped(&'static str),
}

/// One pending ref of a visible repo.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PendingRef {
    /// Why it is not served.
    pub why: NotIndexed,
    /// It is the repo's default branch in the store (what `HEAD` names).
    pub default: bool,
}

/// What the principal could see but the served generation does not hold
/// yet (TM-G10, security-gaps §5.2). Built by the daemon from the one
/// visibility predicate, so **every entry is visible to the principal**:
/// a hidden ref or repo is never here and stays indistinguishable from an
/// absent one, and never contributes to the lag.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct PendingView {
    /// Repo id → visible refs that are not served, by full name.
    pub refs: BTreeMap<String, BTreeMap<String, PendingRef>>,
    /// Visible repos that have no served visible ref but a ref being
    /// indexed or an open sync error: listed under `repos = None`.
    pub unindexed_repos: BTreeSet<String>,
    /// Repo id → seconds the served state trails the store (rounded up;
    /// only repos with a nonzero lag).
    pub lag_s: BTreeMap<String, u64>,
    /// The repos of `unindexed_repos` that were never fetched from the
    /// host (no stored ref, no successful reconcile yet: discovered, first
    /// fetch deferred or failing). Index-lag port A1; `Repo` mode only.
    pub unfetched_repos: BTreeSet<String>,
    /// Visible repos that were fetched and hold no branch or tag (a repo
    /// with no commits on its host). Nothing is
    /// missing, so this is **not** a shortfall; it only keeps the repo
    /// from looking absent (A1). `Repo` mode only.
    pub empty_repos: BTreeSet<String>,
    /// Repos lanternfish itself is not indexing or has frozen (D37: a
    /// shortfall named with its cause, never "retry later"), served or
    /// not. `Repo` mode only (a cap or a default branch can derive from
    /// refs a `Classes` reader cannot see, L4).
    pub held_repos: BTreeMap<String, RepoHeld>,
    /// D79: readable repositories behind their host, with the last commit day.
    pub behind_repos: BTreeMap<String, Option<SystemTime>>,
    /// Repos the code host itself has made unavailable (D37, reason
    /// `repo_unavailable`): nothing of them is served. Informational, not
    /// a shortfall. Disclosed to a principal holding any unit of the repo
    /// (a class too: the state is the host's, not derived from refs).
    pub unavailable_repos: BTreeMap<String, Unavailable>,
    /// D37: served visible refs trailing the store past the bound, with
    /// their age (seconds since the store's tip left the served commit;
    /// `u64::MAX`: not recorded, counted as past any bound).
    /// Reason `ref_stale`: a shortfall for a query over the ref.
    pub ref_stale: BTreeMap<String, BTreeMap<String, u64>>,
    /// `[serve] index_lag_bound_s` (for the hint).
    pub lag_bound_s: u64,
    /// Repo id → served, visible refs whose store tip has moved past the
    /// served commit (A5: a negative over one of them is not definite).
    pub stale_refs: BTreeMap<String, BTreeSet<String>>,
    /// Repo id → the store's default branch (full name) where it is not
    /// the served generation's default and is visible to the principal
    /// (A4: `HEAD` and the default scope follow the store's default).
    pub default_moved: BTreeMap<String, String>,
    /// R117: repo id → how many branches and tags its code host advertised
    /// under names lanternfish cannot store (not UTF-8, over the name
    /// limit, or a control byte), so they are not indexed. A count, never
    /// a name. `Repo` mode only: the count spans refs a `Classes` reader
    /// may not see. Told under ref globs and in `list_refs`
    /// (`refs_unnameable`), not as a shortfall.
    pub unnameable_refs: BTreeMap<String, u32>,
}

impl PendingView {
    /// The pending refs of `repo`.
    pub fn refs_of(&self, repo: &str) -> Option<&BTreeMap<String, PendingRef>> {
        self.refs.get(repo)
    }

    /// The lag of `repo` (0: caught up).
    pub fn lag_of(&self, repo: &str) -> u64 {
        self.lag_s.get(repo).copied().unwrap_or(0)
    }

    /// Is the served, visible ref `name` of `repo` behind the store?
    pub fn is_stale(&self, repo: &str, name: &str) -> bool {
        self.stale_refs.get(repo).is_some_and(|s| s.contains(name))
    }
}

/// Why a visible, served repo may be behind its code host with a lag
/// nobody can measure (index-lag port A3, reason `index_stale`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StaleWhy {
    /// A repository behind its host. The disclosure shows only the UTC day.
    Overdue,
    /// The repo is served, but the store has never checked it on its code
    /// host and holds none of its refs. For example, a store recreated over
    /// an existing index whose first fetches have not succeeded yet (third
    /// leak review, follow-up LOW 1).
    NeverChecked,
}

/// Why the code host makes a repo unavailable (D37).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Unavailable {
    /// The host reports it disabled (Bitbucket DC not `AVAILABLE`, Azure
    /// DevOps disabled, GitHub disabled, Gerrit `HIDDEN`, Bitbucket Cloud
    /// not git, GitLab repository access disabled).
    Disabled,
    /// The host gives no clone URL for it.
    NoCloneUrl,
}

/// Why lanternfish holds a repo (D37, reason `repo_held`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HeldWhy {
    /// Quarantined: over the size cap for one repository (a fetch took its
    /// mirror over it); its reconciles are parked until an operator runs
    /// `lanternfish-daemon unquarantine` (R50).
    Cap,
    /// The code host reports no default branch while the repo has
    /// branches or tags (the indexer's `unknown_default_branch` hold).
    NoDefault,
    /// The store's default branch is not among the refs lanternfish
    /// stores (`default_branch_not_among_refs`): `dropped` is the policy or
    /// cap reason when it was dropped, `None` when it was never fetched
    /// (not fetched yet, or missing on the code host).
    DefaultNotIndexed {
        name: String,
        dropped: Option<&'static str>,
    },
    /// Every branch and tag is excluded by the policy or a cap.
    Excluded,
    /// The sync role skips it: its code host reports it in maintenance
    /// (Azure DevOps). Frozen while the host may move on: a shortfall.
    HostMaintenance,
    /// Its code host's list of branches and tags is over lanternfish's
    /// advertisement caps (R49): the ones already indexed keep updating,
    /// new ones are not indexed. A shortfall; `Repo` mode only.
    RefCap,
    /// Its new content is over a limit on what one repository may cost the
    /// index: left out until it fits, not until a retry. A shortfall;
    /// `Repo` mode only, since refs the reader cannot see count too.
    IndexLimit,
    /// The sync role holds it for a cause this version does not know (a
    /// newer version recorded it; R68 review L1). Told with no cause, since
    /// a newer cause may derive from refs the reader cannot see. A
    /// shortfall, `Repo` mode only like every hold, and treated like
    /// `RefCap` otherwise: it freezes nothing, so it never suppresses
    /// another disclosure.
    Unknown,
}

/// A repo lanternfish holds (D37).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RepoHeld {
    pub why: HeldWhy,
    /// Some of its content is served to this view (frozen at its last
    /// indexed state); else nothing of it is.
    pub served: bool,
    /// The last successful check of the host, when known.
    pub checked_at: Option<SystemTime>,
}

/// A visible, served repo whose content may trail the host (A3).
/// Rendered as one `index_stale` entry of `skipped[]` scoped to the repo;
/// it names no ref and no cause beyond the kind.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RepoStale {
    /// The snapshot's repo id (a repo with at least one visible ref).
    pub repo: String,
    pub why: StaleWhy,
    /// The last successful check of the host, when known.
    pub checked_at: Option<SystemTime>,
}

/// A visible ref of one snapshot. Only [`VisibleView::handle`] mints one.
/// Not `Deserialize`, no `From<u32>`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct RefHandle {
    id: u32,
    _priv: (),
}

impl RefHandle {
    /// The snapshot ref id (internal; for [`IndexSnapshot`] calls).
    pub fn id(&self) -> u32 {
        self.id
    }

    #[cfg(test)]
    pub(crate) fn for_test(id: u32) -> Self {
        RefHandle { id, _priv: () }
    }
}

/// The principal's view of one snapshot: VR(P) ∩ refs of that snapshot.
#[derive(Debug, Clone, PartialEq)]
pub struct VisibleView {
    refs: RoaringBitmap,
    class_key: [u8; 32],
    perm_as_of: SystemTime,
    perm_source: PermSource,
    perm_staleness_s: u64,
    perm_stale: Option<PermStale>,
    sync_errors: Vec<RepoSyncError>,
    stale_repos: Vec<RepoStale>,
    pending: Option<PendingView>,
    setup_skipped: Option<u64>,
}

impl VisibleView {
    /// A view of the given ref ids. `class_key` is derived from them: it is a
    /// cache key for VB(P) built from snapshot-internal ids, and is never
    /// exposed or used as a generation.
    pub fn new(refs: RoaringBitmap, perm_as_of: SystemTime, perm_source: PermSource) -> Self {
        let mut h = blake3::Hasher::new_derive_key("lanternfish-server acl-class v1");
        for r in &refs {
            h.update(&r.to_le_bytes());
        }
        VisibleView {
            class_key: *h.finalize().as_bytes(),
            refs,
            perm_as_of,
            perm_source,
            perm_staleness_s: 0,
            perm_stale: None,
            sync_errors: Vec::new(),
            stale_repos: Vec::new(),
            pending: None,
            setup_skipped: None,
        }
    }

    /// The pending view (TM-G10): visible refs and repos the served
    /// generation does not hold, and the per-repo lag. Entries for refs
    /// this view already serves are dropped (served wins), as are
    /// unindexed-repo entries for repos with a served visible ref.
    /// `index_lag_s` is reported (not `null`) once this is set.
    pub fn with_pending(mut self, snap: &dyn IndexSnapshot, mut p: PendingView) -> Self {
        let served_repo = |id: &str| {
            snap.repo_by_id(id).is_some_and(|i| {
                snap.repos()[i as usize]
                    .refs
                    .iter()
                    .any(|&r| self.refs.contains(r))
            })
        };
        for (repo, refs) in p.refs.iter_mut() {
            if let Some(i) = snap.repo_by_id(repo) {
                refs.retain(|name, _| {
                    snap.ref_by_name(i, name)
                        .is_none_or(|r| !self.refs.contains(r))
                });
            }
        }
        p.refs.retain(|_, r| !r.is_empty());
        p.unindexed_repos.retain(|r| !served_repo(r));
        p.unfetched_repos.retain(|r| p.unindexed_repos.contains(r));
        for (r, h) in p.held_repos.iter_mut() {
            h.served = served_repo(r);
        }
        p.empty_repos.retain(|r| !served_repo(r));
        // Only served, visible refs can be stale; a moved default only
        // matters where the repo is served to this view.
        for (repo, refs) in p.stale_refs.iter_mut() {
            match snap.repo_by_id(repo) {
                Some(i) => refs.retain(|name| {
                    snap.ref_by_name(i, name)
                        .is_some_and(|r| self.refs.contains(r))
                }),
                None => refs.clear(),
            }
        }
        p.stale_refs.retain(|_, r| !r.is_empty());
        p.default_moved.retain(|r, _| served_repo(r));
        p.lag_s.retain(|_, s| *s > 0);
        self.pending = Some(p);
        self
    }

    /// Open sync errors of repos this view can see (TM-G8). Entries for a
    /// repo with no visible ref in the view are dropped here, so a caller
    /// can never disclose a hidden repo through this path.
    pub fn with_sync_errors(
        mut self,
        snap: &dyn IndexSnapshot,
        mut errors: Vec<(u32, SystemTime)>,
    ) -> Self {
        errors.sort();
        errors.dedup_by_key(|e| e.0);
        let repos = snap.repos();
        self.sync_errors = errors
            .into_iter()
            .filter_map(|(i, since)| {
                let r = repos.get(i as usize)?;
                r.refs
                    .iter()
                    .any(|&x| self.refs.contains(x))
                    .then(|| RepoSyncError {
                        repo: r.id.clone(),
                        since,
                    })
            })
            .collect();
        self.sync_errors.sort_by(|a, b| a.repo.cmp(&b.repo));
        self
    }

    /// Visible repos whose content may trail the host by an unknown amount
    /// (A3: overdue or quarantined). Entries for a repo with no visible
    /// ref in the view are dropped here, as for sync errors, and a repo
    /// with an open sync error keeps that one disclosure only.
    pub fn with_stale_repos(
        mut self,
        snap: &dyn IndexSnapshot,
        stale: Vec<(u32, RepoStale)>,
    ) -> Self {
        let repos = snap.repos();
        let mut v: Vec<RepoStale> = stale
            .into_iter()
            .filter_map(|(i, mut st)| {
                let r = repos.get(i as usize)?;
                if !r.refs.iter().any(|&x| self.refs.contains(x)) {
                    return None;
                }
                st.repo = r.id.clone();
                Some(st)
            })
            .filter(|st| !self.sync_errors.iter().any(|e| e.repo == st.repo))
            .collect();
        v.sort_by(|a, b| a.repo.cmp(&b.repo));
        v.dedup_by(|a, b| a.repo == b.repo);
        self.stale_repos = v;
        self
    }

    /// Visible repos that may trail the host (A3), by repo id.
    pub fn stale_repos(&self) -> &[RepoStale] {
        &self.stale_repos
    }

    /// Request-time freshness (design `e2e.md` §4.4, E6): the staleness at
    /// the request's clock and the host-level disclosure. Views without it
    /// report `0` and no disclosure (static permissions).
    pub fn with_freshness(mut self, perm_staleness_s: u64, perm_stale: Option<PermStale>) -> Self {
        self.perm_staleness_s = perm_staleness_s;
        self.perm_stale = perm_stale;
        self
    }

    /// R175: the setup that wrote this deployment's configuration skipped
    /// `n` directories that may hold repositories (the quick start's scan:
    /// names it cannot index, shallow and partial clones, symlinks...).
    /// Set by the daemon only for the one principal the configuration
    /// names (`[quickstart] principal`): no other principal's view carries
    /// it. Rendered as one `setup_skipped` entry of `skipped[]` with an
    /// empty scope; a shortfall of every answer. `0` sets nothing.
    pub fn with_setup_skipped(mut self, n: u64) -> Self {
        self.setup_skipped = (n > 0).then_some(n);
        self
    }

    /// See [`VisibleView::with_setup_skipped`].
    pub fn setup_skipped(&self) -> Option<u64> {
        self.setup_skipped
    }

    /// A handle for `ref_id` iff it is visible.
    pub fn handle(&self, ref_id: u32) -> Option<RefHandle> {
        self.refs.contains(ref_id).then_some(RefHandle {
            id: ref_id,
            _priv: (),
        })
    }

    /// Is `ref_id` visible?
    pub fn contains(&self, ref_id: u32) -> bool {
        self.refs.contains(ref_id)
    }

    /// The visible ref ids.
    pub fn ref_ids(&self) -> &RoaringBitmap {
        &self.refs
    }

    /// ACL equivalence class key (internal cache key).
    pub fn class_key(&self) -> &[u8; 32] {
        &self.class_key
    }

    /// When the permissions were last known good.
    pub fn perm_as_of(&self) -> SystemTime {
        self.perm_as_of
    }

    /// Where they came from.
    pub fn perm_source(&self) -> PermSource {
        self.perm_source
    }

    /// Seconds since `perm_as_of` that matter (0 for static permissions).
    pub fn perm_staleness_s(&self) -> u64 {
        self.perm_staleness_s
    }

    /// The host-level under-grant disclosure, if any.
    pub fn perm_stale(&self) -> Option<&PermStale> {
        self.perm_stale.as_ref()
    }

    /// Open sync errors of visible repos, by repo id (TM-G8).
    pub fn sync_errors(&self) -> &[RepoSyncError] {
        &self.sync_errors
    }

    /// The pending view, when the visibility source tracks index lag.
    pub fn pending(&self) -> Option<&PendingView> {
        self.pending.as_ref()
    }

    /// May a negative about `repo`'s served ref `name` rest on stale
    /// content (A5)? The ref trails the store, or the repo has an open
    /// sync error or may trail the host (`index_stale`).
    pub fn ref_may_lag(&self, repo: &str, name: &str) -> bool {
        self.pending.as_ref().is_some_and(|p| {
            p.is_stale(repo, name)
                || p.held_repos.contains_key(repo)
                || p.behind_repos.contains_key(repo)
        }) || self.sync_errors.iter().any(|e| e.repo == repo)
            || self.stale_repos.iter().any(|e| e.repo == repo)
    }

    /// Does the whole view carry none of the shortfalls of
    /// [`crate::meta::has_view_shortfall`] (ranking design §5.3)? Read from
    /// the view itself, never from one request's in-scope disclosures: no
    /// `perm_stale`, no `setup_skipped`, no `sync_error`, no `index_stale`, and in the pending
    /// view no ref being indexed, no unindexed repo, no held repo and no
    /// `ref_stale` entry. A ref dropped by policy, `repo_unavailable`,
    /// empty repos and a lag alone are not shortfalls.
    pub fn has_no_shortfall(&self) -> bool {
        self.perm_stale.is_none()
            && self.setup_skipped.is_none()
            && self.sync_errors.is_empty()
            && self.stale_repos.is_empty()
            && self.pending.as_ref().is_none_or(|p| {
                p.unindexed_repos.is_empty()
                    && p.held_repos.is_empty()
                    && p.behind_repos.is_empty()
                    && p.ref_stale.values().all(BTreeMap::is_empty)
                    && p.refs
                        .values()
                        .all(|r| r.values().all(|r| r.why != NotIndexed::Indexing))
            })
    }

    /// May anything served of the visible repo `repo` trail its code host
    /// (review item 4: a repo a graph negative's evidence cites)? A served
    /// ref behind the store, a pending ref being indexed, a nonzero lag, a
    /// moved default, no served ref yet, or a repo-level shortfall.
    pub fn repo_may_lag(&self, repo: &str) -> bool {
        self.sync_errors.iter().any(|e| e.repo == repo)
            || self.stale_repos.iter().any(|e| e.repo == repo)
            || self.pending.as_ref().is_some_and(|p| {
                p.stale_refs.contains_key(repo)
                    || p.held_repos.contains_key(repo)
                    || p.behind_repos.contains_key(repo)
                    || p.unindexed_repos.contains(repo)
                    || p.lag_of(repo) > 0
                    || p.default_moved.contains_key(repo)
                    || p.refs_of(repo)
                        .is_some_and(|r| r.values().any(|r| r.why == NotIndexed::Indexing))
            })
    }
}

/// Is `view` every live ref of `snap` with no shortfall (ranking design
/// §5.3)? The view is a subset of the snapshot's refs by construction, so
/// equal lengths mean every live ref. Judged over the whole view, never a
/// request's scope (a scope holds only visible refs and would always
/// pass).
pub fn sees_every_live_ref(view: &VisibleView, snap: &dyn IndexSnapshot) -> bool {
    view.ref_ids().len() == snap.refs().len() as u64 && view.has_no_shortfall()
}

/// Computes a principal's view of a snapshot.
pub trait Visibility: Send + Sync + std::fmt::Debug {
    /// The view of `snap` for `p`. Evaluated per request.
    fn view(&self, p: &Principal, snap: &dyn IndexSnapshot) -> Result<VisibleView>;

    /// Is `view` (this implementation's view of `snap`) every live ref of
    /// `snap` with no shortfall? It decides the ranked profile under
    /// `[serve.rank] profile = "auto"` (ranking design §5.1). The default
    /// answers `None`, unknown, which resolves to `strict`: a new
    /// implementation (a token-scoped one included) fails closed until it
    /// states how its views are judged.
    fn full_view(&self, view: &VisibleView, snap: &dyn IndexSnapshot) -> Option<bool> {
        let _ = (view, snap);
        None
    }

    /// How a failure of [`Visibility::view`] is named in the operator log
    /// ([`crate::oplog`], R67): a fixed kind, and the error's own text only
    /// when it is fixed text that names no repo, ref, path or principal.
    /// The answer is `internal` whatever this says. The default names
    /// nothing: `other`.
    fn failure_cause(&self, e: &anyhow::Error) -> crate::oplog::Cause {
        let _ = e;
        crate::oplog::Cause::kind("other")
    }
}

/// Every ref is visible (the production default until P7).
#[derive(Debug, Clone)]
pub struct AllVisible {
    as_of: SystemTime,
}

impl AllVisible {
    /// `as_of` is reported as `perm_as_of` (the server's open time).
    pub fn new(as_of: SystemTime) -> Self {
        AllVisible { as_of }
    }
}

impl Visibility for AllVisible {
    fn view(&self, _p: &Principal, snap: &dyn IndexSnapshot) -> Result<VisibleView> {
        let mut refs = RoaringBitmap::new();
        refs.insert_range(0..snap.refs().len() as u32);
        Ok(VisibleView::new(refs, self.as_of, PermSource::Static))
    }

    /// Every ref by construction, and no shortfall field is ever set.
    fn full_view(&self, view: &VisibleView, snap: &dyn IndexSnapshot) -> Option<bool> {
        Some(sees_every_live_ref(view, snap))
    }
}

#[derive(Debug, Clone)]
enum RepoMatch {
    Exact(String),
    Glob(PathGlob),
}

impl RepoMatch {
    fn matches(&self, id: &str) -> bool {
        match self {
            RepoMatch::Exact(s) => s == id,
            RepoMatch::Glob(g) => g.matches(id),
        }
    }
}

#[derive(Debug, Clone)]
struct Rule {
    deny: bool,
    repo: RepoMatch,
    refs: Option<RefGlob>,
}

impl Rule {
    fn parse(s: &str) -> Result<Rule> {
        let (deny, body) = match s.strip_prefix('!') {
            Some(b) => (true, b),
            None => (false, s),
        };
        let (repo, refs) = match body.split_once("@refs/") {
            Some((repo, rest)) => {
                let g = canon::ref_glob(&format!("refs/{rest}"))
                    .map_err(|e| anyhow::anyhow!("rule {s:?}: ref glob: {}", e.rule))?;
                (repo, Some(g))
            }
            None => (body, None),
        };
        let repo = if repo.contains(['*', '?', '[', '{']) {
            RepoMatch::Glob(
                canon::path_glob(repo)
                    .map_err(|e| anyhow::anyhow!("rule {s:?}: repo glob: {}", e.rule))?,
            )
        } else {
            RepoMatch::Exact(
                canon::repo_id(repo)
                    .map_err(|e| anyhow::anyhow!("rule {s:?}: repo: {}", e.rule))?
                    .to_string(),
            )
        };
        Ok(Rule { deny, repo, refs })
    }

    fn matches(&self, repo: &str, rf: &str) -> bool {
        self.repo.matches(repo) && self.refs.as_ref().is_none_or(|g| g.matches(rf))
    }
}

#[derive(Debug, Deserialize)]
struct RefSetFile {
    principals: HashMap<String, Vec<String>>,
}

/// A per-principal allowlist of `repo`, `repo@refs/<glob>` and repo-glob
/// entries; a leading `!` denies and wins over any allow. A principal with
/// no entry sees nothing. The dev-mode stand-in for P7 permission sync, and
/// what the leak suite runs under:
///
/// ```json
/// {"principals": {"bob": ["fixtures/*", "!fixtures/alpha@refs/heads/feature-*"]}}
/// ```
#[derive(Debug, Clone)]
pub struct RefSetVisibility {
    rules: HashMap<String, Vec<Rule>>,
    as_of: SystemTime,
}

impl RefSetVisibility {
    /// Parse the config. `as_of` (its load time) is reported as `perm_as_of`.
    pub fn from_json_str(json: &str, as_of: SystemTime) -> Result<Self> {
        let f: RefSetFile = serde_json::from_str(json).context("visibility config")?;
        let mut rules = HashMap::new();
        for (p, entries) in f.principals {
            if p.is_empty() {
                bail!("visibility config: empty principal id");
            }
            let rs = entries
                .iter()
                .map(|e| Rule::parse(e))
                .collect::<Result<Vec<_>>>()?;
            rules.insert(p, rs);
        }
        Ok(RefSetVisibility { rules, as_of })
    }

    /// Build from `(principal id, entries)` pairs.
    pub fn from_rules<'a>(
        rules: impl IntoIterator<Item = (&'a str, &'a [&'a str])>,
        as_of: SystemTime,
    ) -> Result<Self> {
        let mut out = HashMap::new();
        for (p, entries) in rules {
            let rs = entries
                .iter()
                .map(|e| Rule::parse(e))
                .collect::<Result<Vec<_>>>()?;
            out.insert(p.to_string(), rs);
        }
        Ok(RefSetVisibility { rules: out, as_of })
    }
}

impl Visibility for RefSetVisibility {
    fn view(&self, p: &Principal, snap: &dyn IndexSnapshot) -> Result<VisibleView> {
        let mut refs = RoaringBitmap::new();
        if let Some(rules) = self.rules.get(p.id.as_str()) {
            let repos = snap.repos();
            for (i, r) in snap.refs().iter().enumerate() {
                let repo = &repos[r.repo as usize].id;
                let allowed = rules.iter().any(|x| !x.deny && x.matches(repo, &r.name));
                let denied = rules.iter().any(|x| x.deny && x.matches(repo, &r.name));
                if allowed && !denied {
                    refs.insert(i as u32);
                }
            }
        }
        Ok(VisibleView::new(refs, self.as_of, PermSource::Static))
    }

    /// When the principal's rules admit every ref of the snapshot (no
    /// entry admits nothing); no shortfall field is ever set.
    fn full_view(&self, view: &VisibleView, snap: &dyn IndexSnapshot) -> Option<bool> {
        Some(sees_every_live_ref(view, snap))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rules_parse_and_match() {
        let r = Rule::parse("fixtures/alpha").unwrap();
        assert!(r.matches("fixtures/alpha", "refs/heads/main"));
        assert!(!r.matches("fixtures/alpha-fork", "refs/heads/main"));
        let r = Rule::parse("fixtures/alpha@refs/heads/*").unwrap();
        assert!(r.matches("fixtures/alpha", "refs/heads/main"));
        assert!(!r.matches("fixtures/alpha", "refs/tags/v1.0"));
        let r = Rule::parse("fixtures/*").unwrap();
        assert!(r.matches("fixtures/edge", "refs/heads/main"));
        assert!(!r.matches("other/edge", "refs/heads/main"));
        let r = Rule::parse("!fixtures/alpha@refs/heads/feature-*").unwrap();
        assert!(r.deny);
        for bad in [
            "",
            "fixtures/alpha@refs/pull/*",
            "fixtures//alpha",
            "fixtures/alpha@refs/heads/a..b",
            "/x",
        ] {
            assert!(Rule::parse(bad).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn handles_only_for_visible_refs() {
        let mut b = RoaringBitmap::new();
        b.insert(2);
        let v = VisibleView::new(b, SystemTime::UNIX_EPOCH, PermSource::Static);
        assert!(v.handle(1).is_none());
        assert_eq!(v.handle(2).map(|h| h.id()), Some(2));
    }

    #[test]
    fn class_keys_follow_the_ref_set() {
        let mk = |ids: &[u32]| {
            VisibleView::new(
                ids.iter().copied().collect(),
                SystemTime::UNIX_EPOCH,
                PermSource::Static,
            )
        };
        assert_eq!(mk(&[1, 2]).class_key(), mk(&[2, 1]).class_key());
        assert_ne!(mk(&[1, 2]).class_key(), mk(&[1, 3]).class_key());
        assert_ne!(mk(&[]).class_key(), mk(&[0]).class_key());
    }
}
