//! The Gerrit adapter (design §19; research §1.3).
//!
//! - **Transport**: REST through the authenticated `/a/` prefix with HTTP
//!   Basic (account name + 3.13 auth token). Every body must carry the
//!   `)]}'` prefix, which is stripped before parsing [GR28].
//! - **Inventory** (§19.3): `GET /a/projects/?type=CODE&state=<s>` for
//!   ACTIVE, READ_ONLY and HIDDEN, paged with `n`/`S`. Each later page
//!   re-reads the previous page's last project; if it is not there the
//!   window shifted (a delete before the cursor) and the listing fails,
//!   because skipping a project would make the listing silently shorter.
//!   All-Projects and All-Users are dropped. The project name is the
//!   [`HostRepoId`]. HIDDEN projects are `disabled` (kept, not reconciled)
//!   and their permissions are `ResourceGone{confirmed:false}`.
//! - **Units** (§19.5): `sync_perms_repo` reads the access chain up to
//!   All-Projects, derives ref classes ([`acl`]) from the indexed refs
//!   ([`GerritRefs`], a seam the store/mirror side implements), runs the
//!   sync account's own `check.access` on the project and on every class
//!   representative (§19.2), and returns a **structure snapshot**: no
//!   grants (§4.7 amendment). [`GerritHost::structure`] holds the derived
//!   assignment; [`apply_structure`] commits both to the store.
//! - **Grants** (§19.6): user-centric only. `sync_perms_user` probes
//!   `check.access?account=<id>&perm=read&ref=<rep>` per (candidate project,
//!   class). Candidates are narrowed with a Run-As listing when the sync
//!   account holds Run As. Anything not probed grants nothing and makes the
//!   snapshot incomplete.
//! - **Events** (§19.7): [`stream`]; `parse_hint` reads webhooks-plugin
//!   deliveries, which carry the same JSON.

pub mod acl;
mod reach;
pub(crate) mod saved;
pub mod stream;
pub mod wire;

use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde::de::DeserializeOwned;

use crate::caps::{HostCaps, HostKind, Transport as GitTransport};
use crate::cost::{Bucket, BucketKind, Cost, LimitSource};
use crate::cred::{CredKind, CredentialRecord, CredentialReport, IdentityRole, Secret, SecretRef};
use crate::error::{
    BucketId, Classified, HostError, Observation, RequestContext, ResourceRef, classify,
};
use crate::gitx::{GitCred, GitOptions};
use crate::guard::Assessment;
use crate::host::{
    BoxFut, CodeHost, Delivery, GitRemote, GroupSnapshot, Hint, Identity, Op, Page, PageToken,
    PrMeta, ReceiverTarget, RefAccess, SubHealth, SubScope, Subscription, UserCredHandle,
    Watermark,
};
use crate::http::{HeaderValue, Request, Response, Transport, TransportError, origin_of};
use crate::model::{
    AclMode, AclUnit, Grant, Granularity, HostAccount, HostGroup, HostId, HostRepoId, IdentityId,
    LossReason, Oid, PermSnapshot, RefTip, RepoKey, RepoMeta, SnapshotScope, Subject, UnixMillis,
    Visibility,
};
use crate::store::{SnapshotCommit, Store};
use acl::{ALL_PROJECTS, ALL_USERS, Chain, DeriveError, REPO_PROBE, Structure};
use wire::{
    WAccess, WAccessCheck, WAccount, WProject, WToken, base64, enc, enc_git_path, major_minor,
    parse_timestamp, strip_xssi, valid_project,
};

/// The REST bucket (none documented: a configured window, §19.6).
pub const BUCKET: &str = "rest";
/// Git concurrency (`sshd.batchThreads`, BATCH priority [GR6]).
pub const GIT_BUCKET: &str = "git";

/// The states listed, in order (§19.3).
pub const STATES: [&str; 3] = ["ACTIVE", "READ_ONLY", "HIDDEN"];

/// Loss reasons this adapter reports (stable strings for metrics).
pub mod loss {
    /// A Read ALLOW for Anonymous Users exists in the chain; anonymous
    /// readers cannot be probed, so they are not granted.
    pub const ANONYMOUS_UNPROBED: &str = "gerrit_anonymous_unprobed";
    /// Candidate (project, class) pairs that were not probed.
    pub const UNPROBED: &str = "gerrit_unprobed_pairs";
    /// The Run-As listing failed; every in-scope project was a candidate.
    pub const RUN_AS_FAILED: &str = "gerrit_run_as_listing_failed";
    /// A project's ACL changed while its classes were probed: no grants
    /// until its structure is derived again.
    pub const STALE_STRUCTURE: &str = "gerrit_structure_stale";
    /// A ref moved between deriving the structure and committing it: the
    /// tags whose classes depended on it were not assigned (visible to
    /// nobody) until the structure is derived again.
    pub const TAGS_WITHHELD: &str = "gerrit_tags_withheld";
}

/// A credential the adapter may act with.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GerritIdentity {
    pub secret: SecretRef,
    pub role: IdentityRole,
    /// The account's username (HTTP Basic).
    pub username: String,
}

/// Adapter configuration.
#[derive(Debug, Clone)]
pub struct GerritConfig {
    pub page_limit: u32,
    pub max_pages: u32,
    /// Probe classes per project before it is `unsynced` (§19.5).
    pub max_probe_refs: usize,
    /// How long a probe answer is reused (≤ the perm-poll bound).
    pub probe_ttl: Duration,
    /// How long `/access` answers are reused without a sweep boundary.
    pub access_ttl: Duration,
    /// Longest parent chain accepted.
    pub max_chain: usize,
    /// The configured REST rate (none documented).
    pub rest_per_s: f64,
    /// Narrow user candidates with a Run-As listing when possible.
    pub use_run_as: bool,
}

impl Default for GerritConfig {
    fn default() -> Self {
        Self {
            page_limit: 500,
            max_pages: 2000,
            max_probe_refs: 200,
            probe_ttl: Duration::from_secs(900),
            access_ttl: Duration::from_secs(900),
            max_chain: 32,
            rest_per_s: 10.0,
            use_run_as: true,
        }
    }
}

/// The indexed refs of a project and their reachability: the seam the
/// store and the mirrors implement (the adapter never fetches).
pub trait GerritRefs: Send + Sync + std::fmt::Debug {
    /// The refs currently indexed for `repo` (`None`: not mirrored yet).
    fn indexed_refs(&self, repo: &RepoKey) -> Result<Option<Vec<RefTip>>, HostError>;
    fn check_history(&self, _repo: &RepoKey, _start: Instant) -> Result<(), DeriveError> {
        Ok(())
    }

    fn reached(
        &self,
        repo: &RepoKey,
        groups: &acl::BranchGroups,
        tags: &[&RefTip],
        walks: &mut u64,
        start: Instant,
    ) -> Result<acl::Reached, DeriveError>;
}

/// [`GerritRefs`] over local mirrors with hardened git
/// over pinned commits. The caller sets each repo's mirror and
/// indexed tips (from the store) before a structure sync.
#[derive(Debug)]
pub struct MirrorRefs {
    opts: GitOptions,
    repos: Mutex<BTreeMap<RepoKey, (PathBuf, Vec<RefTip>)>>,
}

impl MirrorRefs {
    pub fn new(opts: GitOptions) -> Self {
        Self {
            opts,
            repos: Mutex::new(BTreeMap::new()),
        }
    }
    fn directory(&self, repo: &RepoKey) -> Result<PathBuf, DeriveError> {
        self.repos
            .lock()
            .expect("mirror refs")
            .get(repo)
            .map(|(d, _)| d.clone())
            .ok_or_else(reach::unavailable)
    }

    pub fn set(&self, repo: RepoKey, mirror: PathBuf, tips: Vec<RefTip>) {
        self.repos
            .lock()
            .expect("mirror refs")
            .insert(repo, (mirror, tips));
    }
}

impl GerritRefs for MirrorRefs {
    fn indexed_refs(&self, repo: &RepoKey) -> Result<Option<Vec<RefTip>>, HostError> {
        Ok(self
            .repos
            .lock()
            .expect("mirror refs")
            .get(repo)
            .map(|(_, t)| t.clone()))
    }
    fn check_history(&self, repo: &RepoKey, start: Instant) -> Result<(), DeriveError> {
        reach::check_history(&self.opts, &self.directory(repo)?, start)
    }

    fn reached(
        &self,
        repo: &RepoKey,
        groups: &acl::BranchGroups,
        tags: &[&RefTip],
        walks: &mut u64,
        start: Instant,
    ) -> Result<acl::Reached, DeriveError> {
        reach::mirror(
            &self.opts,
            &self.directory(repo)?,
            groups,
            tags,
            walks,
            reach::MAX_WORK,
            start,
        )
    }
}

/// [`GerritRefs`] from fixed data (fixture tests, replay harnesses).
#[derive(Debug, Default)]
pub struct StaticRefs {
    refs: Mutex<BTreeMap<RepoKey, Vec<RefTip>>>,
    /// (ancestor, tip) pairs that are reachable; everything else is not.
    reach: Mutex<BTreeMap<Oid, BTreeSet<Oid>>>,
    limits: Mutex<BTreeMap<RepoKey, (u64, u64)>>,
}

impl StaticRefs {
    pub fn set(&self, repo: RepoKey, tips: Vec<RefTip>) {
        self.refs.lock().expect("static refs").insert(repo, tips);
    }
    /// Fixture history size and deterministic budget for this repository.
    pub fn set_reach_budget(&self, repo: RepoKey, history: u64, work: u64) {
        self.limits
            .lock()
            .expect("static limits")
            .insert(repo, (history, work));
    }

    pub fn reachable(&self, ancestor: Oid, tip: Oid) {
        self.reach
            .lock()
            .expect("static reach")
            .entry(ancestor)
            .or_default()
            .insert(tip);
    }
}

impl GerritRefs for StaticRefs {
    fn indexed_refs(&self, repo: &RepoKey) -> Result<Option<Vec<RefTip>>, HostError> {
        Ok(self.refs.lock().expect("static refs").get(repo).cloned())
    }
    fn reached(
        &self,
        repo: &RepoKey,
        groups: &acl::BranchGroups,
        tags: &[&RefTip],
        walks: &mut u64,
        _start: Instant,
    ) -> Result<acl::Reached, DeriveError> {
        let planned = reach::planned_walks(groups);
        if let Some(&(history, limit)) = self.limits.lock().expect("static limits").get(repo) {
            let work = (planned + 1).saturating_mul(history);
            if work > limit {
                return Err(DeriveError::Held(StructureHold::ReachBudget {
                    walks: planned,
                    work,
                }));
            }
        }
        let relation = self.reach.lock().expect("static reach");
        let mut reached = acl::Reached::new();
        for (class, heads) in groups {
            *walks += heads.len().div_ceil(reach::CHUNK) as u64;
            for tag in tags {
                if heads.contains(tag.commit())
                    || relation
                        .get(tag.commit())
                        .is_some_and(|ancestors| !ancestors.is_disjoint(heads))
                {
                    reached
                        .entry(tag.commit().clone())
                        .or_default()
                        .insert(class.clone());
                }
            }
        }
        Ok(reached)
    }
}

/// What the sync account may do (`/accounts/self/capabilities`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct SyncCaps {
    pub view_access: bool,
    pub administrate_server: bool,
    pub run_as: bool,
    pub stream_events: bool,
}

type MemberLayouts = BTreeMap<(String, Option<String>), BTreeSet<String>>;

/// Index both pending and committed layouts by the exact member observation
/// that authorized them. An unchanged shared parent costs one indexed lookup.
#[derive(Debug, Default)]
struct Layouts {
    repos: BTreeMap<String, Structure>,
    members: BTreeMap<String, MemberLayouts>,
}

impl Layouts {
    fn insert(&mut self, name: String, s: Structure) {
        self.remove(&name);
        for (i, (member, rev)) in s.members.iter().zip(&s.member_revisions).enumerate() {
            let observation = (rev.clone(), s.members.get(i + 1).cloned());
            self.members
                .entry(member.clone())
                .or_default()
                .entry(observation)
                .or_default()
                .insert(name.clone());
        }
        self.repos.insert(name, s);
    }

    fn remove(&mut self, name: &str) -> Option<Structure> {
        let s = self.repos.remove(name)?;
        for (i, (member, rev)) in s.members.iter().zip(&s.member_revisions).enumerate() {
            let groups = self.members.get_mut(member).expect("indexed member");
            let key = (rev.clone(), s.members.get(i + 1).cloned());
            let repos = groups.get_mut(&key).expect("indexed revision");
            repos.remove(name);
            if repos.is_empty() {
                groups.remove(&key);
            }
            if groups.is_empty() {
                self.members.remove(member);
            }
        }
        Some(s)
    }

    fn obsolete(
        &self,
        member: &str,
        revision: Option<&str>,
        parent: Option<&str>,
        out: &mut BTreeSet<String>,
    ) {
        if let Some(groups) = self.members.get(member) {
            for ((saved_rev, saved_parent), projects) in groups {
                if Some(saved_rev.as_str()) != revision || saved_parent.as_deref() != parent {
                    out.extend(projects.iter().cloned());
                }
            }
        }
    }
}

#[derive(Debug, Default)]
struct State {
    /// Project → listed state, from the last complete or in-progress listing.
    projects: BTreeMap<String, String>,
    /// The listing in progress: name → state.
    listing: BTreeMap<String, String>,
    access: BTreeMap<String, (Instant, WAccess)>,
    /// Committed structures: the ones whose ref → class assignment the
    /// store holds. User probes are computed only against these, because
    /// readers resolve refs through the store (design §19.5, M9).
    structures: Layouts,
    /// Derived by `sync_perms_repo`, not yet committed by
    /// [`apply_structure`].
    pending: Layouts,
    /// child → parent, from every chain read.
    parents: BTreeMap<String, String>,
    /// (account, project, class, chain key) → (at, allowed).
    /// Probe answers: when stored, when the check was sent, allowed.
    probes: BTreeMap<ProbeKey, (Instant, UnixMillis, bool)>,
    /// A listing has completed at least once (the candidate set is known).
    listed: bool,
    self_id: BTreeMap<IdentityId, i64>,
    caps: BTreeMap<IdentityId, SyncCaps>,
    /// Committed structures that grant nothing until verified again (R52
    /// part 3): marked by [`GerritHost::expire_acl`] and by a load from
    /// the store, with the [`State::acl_gen`] they were marked at. A user
    /// sync verifies one with fresh probes and a fresh `chain_key` read.
    unverified: BTreeMap<String, u64>,
    /// Bumped by every `expire_acl`: a verification only clears a mark
    /// made before it started.
    acl_gen: u64,
    /// Projects whose last derivation hit `max_probe_refs`: their last
    /// good structure (if any) stays, and their new refs wait.
    held: BTreeMap<String, StructureHold>,
    invalidated: BTreeSet<HostRepoId>,
    reach_walks: u64,
    /// The persisted structures were loaded (once per process).
    loaded: bool,
}

/// Operator-only details of the most recent structure hold.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StructureHold {
    Classes,
    ReachBudget {
        walks: u64,
        work: u64,
    },
    ReachTimeout {
        walks: u64,
        work: u64,
        elapsed_ms: u64,
    },
}

/// A Gerrit host.
#[derive(Debug)]
pub struct GerritHost {
    id: HostId,
    caps: HostCaps,
    transport: Arc<dyn Transport>,
    identities: BTreeMap<IdentityId, GerritIdentity>,
    cfg: GerritConfig,
    refs: Arc<dyn GerritRefs>,
    state: Mutex<State>,
    throttle: crate::host::ThrottleSignals,
}

/// A read dated in the same millisecond as a durable reset is stale. Wait
/// once on a tie before starting a replacement read. Never advance a
/// snapshot timestamp by hand, or wait on a frozen/rolled-back clock.
pub fn after_layout_reset(reset: UnixMillis) -> Result<(), HostError> {
    check_reset_clock(reset, UnixMillis::now, || {
        std::thread::sleep(Duration::from_millis(2))
    })
}

fn check_reset_clock(
    reset: UnixMillis,
    now: impl Fn() -> UnixMillis,
    wait: impl FnOnce(),
) -> Result<(), HostError> {
    match now().cmp(&reset) {
        std::cmp::Ordering::Greater => return Ok(()),
        std::cmp::Ordering::Equal => {
            wait();
            if now() > reset {
                return Ok(());
            }
        }
        std::cmp::Ordering::Less => {}
    }
    Err(HostError::Transient {
        detail: "Gerrit permission read is waiting for a fresh timestamp".into(),
    })
}

fn protocol(detail: impl Into<String>) -> HostError {
    HostError::Protocol {
        detail: detail.into(),
    }
}

pub(crate) fn parse_json<T: DeserializeOwned>(
    r: &Response,
    endpoint: &str,
) -> Result<T, HostError> {
    let body = strip_xssi(&r.body).map_err(|e| protocol(format!("{endpoint}: {e}")))?;
    serde_json::from_slice(body)
        .map_err(|e| protocol(format!("{endpoint}: bad JSON ({})", super::json_error(&e))))
}

fn account_id(a: &HostAccount) -> Result<i64, HostError> {
    a.account
        .parse::<i64>()
        .ok()
        .filter(|n| *n > 0)
        .ok_or_else(|| protocol(format!("gerrit account {:?} is not numeric", a.account)))
}

fn valid_username(u: &str) -> bool {
    !u.is_empty()
        && u.len() <= 255
        && !u.contains(':')
        && !u.chars().any(|c| c.is_control() || c.is_whitespace())
}

/// (account, project, class, chain revisions).
type ProbeKey = (i64, String, String, String);

/// One project's probe outcome for a user.
#[derive(Debug)]
enum ProjectProbe {
    /// The probe keys Gerrit allowed (possibly none), and when the oldest
    /// cached answer among them was probed (`None`: all probed now).
    Allowed(BTreeSet<String>, Option<UnixMillis>),
    /// Not (fully) probed: no grant, the snapshot is incomplete.
    Unprobed,
    /// The chain changed while probing: no grant until the structure is
    /// derived again.
    Stale,
}

/// One probe's answer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Probe {
    Allowed,
    Denied,
}

impl GerritHost {
    pub fn new(
        id: HostId,
        transport: Arc<dyn Transport>,
        identities: BTreeMap<IdentityId, GerritIdentity>,
        cfg: GerritConfig,
        refs: Arc<dyn GerritRefs>,
    ) -> Result<Self, HostError> {
        if origin_of(transport.origin()).as_deref() != Some(transport.origin()) {
            return Err(protocol("transport origin must be a bare http(s) origin"));
        }
        if cfg.page_limit == 0 || cfg.max_pages == 0 || cfg.max_chain == 0 {
            return Err(protocol(
                "page_limit, max_pages and max_chain must be positive",
            ));
        }
        if cfg.rest_per_s.is_nan() || cfg.rest_per_s <= 0.0 {
            return Err(protocol("rest_per_s must be positive"));
        }
        for (iid, i) in &identities {
            if !valid_username(&i.username) {
                return Err(protocol(format!("identity {}: invalid username", iid.0)));
            }
        }
        Ok(Self {
            id,
            caps: HostCaps::defaults(HostKind::Gerrit),
            transport,
            identities,
            cfg,
            refs,
            state: Mutex::new(State::default()),
            throttle: crate::host::ThrottleSignals::default(),
        })
    }

    /// Bucket definitions (§5.1): the configured REST rate and git
    /// concurrency 2.
    pub fn default_buckets(&self) -> Vec<Bucket> {
        vec![
            Bucket {
                id: BucketId(BUCKET.into()),
                kind: BucketKind::TokenBucket {
                    capacity: self.cfg.rest_per_s * 6.0,
                    refill_per_s: self.cfg.rest_per_s,
                },
                source: LimitSource::Configured,
            },
            Bucket {
                id: BucketId(GIT_BUCKET.into()),
                kind: BucketKind::Concurrency { slots: 2 },
                source: LimitSource::Documented,
            },
        ]
    }

    /// Start a permission sweep: `/access` answers are read again.
    pub fn begin_sweep(&self) {
        self.state.lock().expect("gerrit state").access.clear();
    }

    /// The committed structure of a project (the one the store holds).
    pub fn structure(&self, repo: &HostRepoId) -> Option<Structure> {
        self.state
            .lock()
            .expect("gerrit state")
            .structures
            .repos
            .get(repo.as_str())
            .cloned()
    }

    /// The structure `sync_perms_repo` derived last, if not committed yet.
    pub fn pending_structure(&self, repo: &HostRepoId) -> Option<Structure> {
        self.state
            .lock()
            .expect("gerrit state")
            .pending
            .repos
            .get(repo.as_str())
            .cloned()
    }

    /// Mark `s` as the structure the store now holds for `repo`, and
    /// verified. That is sound only while derivation, commit and
    /// `expire_acl` run in sequence (today: one sync thread per host, the
    /// stream not wired). An expiry drops `pending`, but a derivation
    /// already under way can insert `pending` after it and be promoted
    /// here, clearing the `unverified` mark set by that expiry; the same
    /// race lets `forget` drop a structure just promoted. Under today's
    /// ordering the cleared probe cache still forces fresh probes and the
    /// chain check before any grant.
    // TODO(R52 review L4): before the event stream drives `expire_acl`
    // concurrently, record the `acl_gen` a derivation started under and
    // promote it verified only if no expiry came in since.
    fn promote(&self, repo: &HostRepoId, s: &Structure) {
        let mut st = self.state.lock().expect("gerrit state");
        if st.pending.repos.get(repo.as_str()) == Some(s) {
            st.pending.remove(repo.as_str());
        }
        st.unverified.remove(repo.as_str());
        st.held.remove(repo.as_str());
        let mut committed = s.clone();
        committed.pending_record = None;
        st.structures.insert(repo.as_str().to_string(), committed);
    }

    /// Whether `repo`'s committed structure waits for verification.
    pub fn is_unverified(&self, repo: &HostRepoId) -> bool {
        self.state
            .lock()
            .expect("gerrit state")
            .unverified
            .contains_key(repo.as_str())
    }

    /// Whether `repo`'s last derivation hit `max_probe_refs` (R52): the
    /// project keeps its last good structure, if any; its new refs wait.
    /// Cleared at the start of every derivation, so it describes the
    /// latest attempt only.
    pub fn is_held(&self, repo: &HostRepoId) -> bool {
        self.structure_hold(repo).is_some()
    }

    pub fn structure_hold(&self, repo: &HostRepoId) -> Option<StructureHold> {
        self.state
            .lock()
            .expect("gerrit state")
            .held
            .get(repo.as_str())
            .copied()
    }

    pub fn reach_walks_total(&self) -> u64 {
        self.state.lock().expect("gerrit state").reach_walks
    }

    /// Install a structure loaded from the store as committed and
    /// **unverified**: it grants nothing until a user sync's fresh probes
    /// and fresh `chain_key` read verify it. Never replaces a structure
    /// this process derived.
    fn restore(&self, repo: &HostRepoId, s: Structure) -> bool {
        let mut st = self.state.lock().expect("gerrit state");
        if st.structures.repos.contains_key(repo.as_str()) {
            return false;
        }
        for (c, p) in &s.parents {
            st.parents.entry(c.clone()).or_insert_with(|| p.clone());
        }
        let g = st.acl_gen;
        st.unverified.insert(repo.as_str().to_string(), g);
        st.structures.insert(repo.as_str().to_string(), s);
        true
    }

    /// A verification failed (the chain changed): the structure is gone.
    fn forget(&self, repo: &HostRepoId) {
        let mut st = self.state.lock().expect("gerrit state");
        if st.structures.remove(repo.as_str()).is_some() {
            st.invalidated.insert(repo.clone());
        }
        st.pending.remove(repo.as_str());
        st.probes.retain(|(_, p, _, _), _| p != repo.as_str());
        st.unverified.remove(repo.as_str());
    }

    /// Known-obsolete durable layouts, retained until the write succeeds.
    pub fn invalidated_layouts(&self) -> Vec<HostRepoId> {
        self.state
            .lock()
            .expect("gerrit state")
            .invalidated
            .iter()
            .cloned()
            .collect()
    }

    pub fn ack_layout_invalidation(&self, repo: &HostRepoId) {
        self.state
            .lock()
            .expect("gerrit state")
            .invalidated
            .remove(repo);
    }

    /// The indexed tips the structure derivation reads for `repo` (the
    /// [`GerritRefs`] seam), e.g. to compare with the store.
    pub fn indexed_refs(&self, repo: &RepoKey) -> Result<Option<Vec<RefTip>>, HostError> {
        self.refs.indexed_refs(repo)
    }

    /// The known parent links (`child → parent`), for event mapping.
    pub fn parents(&self) -> BTreeMap<String, String> {
        self.state.lock().expect("gerrit state").parents.clone()
    }

    /// Act on an ACL hint: expire `/access` answers and probes for the
    /// project and every known descendant (`None`: the whole host).
    ///
    /// Classes derived under the old rules must not meet probe answers
    /// under the new ones. The committed structures are kept but marked
    /// **unverified** (R52 part 3): a user sync grants from one only after
    /// fresh probes and a fresh `chain_key` read that equals the
    /// structure's; a different key drops it. A hard clear would make an
    /// ACL edit anywhere (or a stream gap) take every project whose
    /// structure cannot be derived again away from its readers.
    /// Underived (`pending`) structures are dropped: they were read
    /// before the expiry and are never promoted.
    pub fn expire_acl(&self, repo: Option<&HostRepoId>) {
        let mut st = self.state.lock().expect("gerrit state");
        st.acl_gen += 1;
        let g = st.acl_gen;
        let ps: BTreeSet<String> = match repo {
            None => {
                st.access.clear();
                st.probes.clear();
                st.pending = Layouts::default();
                st.structures.repos.keys().cloned().collect()
            }
            Some(r) => {
                let mut ps = stream::descendants(r.as_str(), &st.parents);
                ps.insert(r.as_str().to_string());
                st.access.retain(|p, _| !ps.contains(p));
                st.probes.retain(|(_, p, _, _), _| !ps.contains(p));
                for name in &ps {
                    st.pending.remove(name);
                }
                ps
            }
        };
        for p in ps {
            if st.structures.repos.contains_key(&p) {
                st.unverified.insert(p, g);
            }
        }
    }

    /// The sync account's capabilities, once validated.
    pub fn sync_caps(&self, iid: &IdentityId) -> Option<SyncCaps> {
        self.state
            .lock()
            .expect("gerrit state")
            .caps
            .get(iid)
            .copied()
    }

    fn ident(&self, id: &IdentityId) -> Result<&GerritIdentity, HostError> {
        self.identities
            .get(id)
            .ok_or_else(|| HostError::CredentialFailure {
                identity: id.clone(),
                detail: "identity not configured for this host".into(),
            })
    }

    fn repo_key(&self, name: &str) -> Result<RepoKey, HostError> {
        HostRepoId::new(name)
            .map(|r| RepoKey::new(self.id.clone(), r))
            .map_err(|e| protocol(e.to_string()))
    }

    fn repo_ref(&self, repo: &HostRepoId) -> ResourceRef {
        ResourceRef::Repo {
            repo: RepoKey::new(self.id.clone(), repo.clone()),
        }
    }

    fn basic(&self, iid: &IdentityId) -> Result<Secret, HostError> {
        let ident = self.ident(iid)?;
        let token = ident
            .secret
            .resolve()
            .map_err(|e| HostError::CredentialFailure {
                identity: iid.clone(),
                detail: e.to_string(),
            })?;
        if token.expose().is_empty() {
            return Err(HostError::CredentialFailure {
                identity: iid.clone(),
                detail: "token is empty".into(),
            });
        }
        Ok(Secret::from_owned(format!(
            "Basic {}",
            base64(format!("{}:{}", ident.username, token.expose()).as_bytes())
        )))
    }

    /// Git credentials for `iid` (Basic with the same token, §19.1).
    pub fn git_cred(&self, iid: &IdentityId) -> Result<GitCred, HostError> {
        Ok(GitCred {
            authorization: Some(self.basic(iid)?),
        })
    }

    /// Send one request; `check` answers carry their embedded status into
    /// the classifier (§19.8). Statuses in `raw` are returned unclassified.
    async fn call(
        &self,
        iid: &IdentityId,
        mut req: Request,
        ctx: RequestContext,
        check: bool,
        raw: &[u16],
    ) -> Result<Response, HostError> {
        let auth = self.basic(iid)?;
        req.headers.push((
            "Authorization".into(),
            HeaderValue::sensitive(auth.expose()),
        ));
        req.headers
            .push(("Accept".into(), HeaderValue::plain("application/json")));
        let endpoint = format!(
            "{} {}",
            req.method.as_str(),
            req.path_and_query.split('?').next().unwrap_or("")
        );
        let resp = match self.transport.send(req).await {
            Ok(r) => r,
            Err(TransportError::Connection(d)) => {
                return Err(HostError::Transient {
                    detail: format!("{endpoint}: {d}"),
                });
            }
            Err(e) => return Err(protocol(format!("{endpoint}: {e}"))),
        };
        if raw.contains(&resp.status) {
            return Ok(resp);
        }
        let mut o = Observation::new(resp.status, ctx, endpoint.clone());
        o.bucket = BucketId(BUCKET.into());
        o.retry_after = resp
            .header("retry-after")
            .and_then(crate::cost::parse_retry_after);
        if (200..300).contains(&resp.status) {
            let body = strip_xssi(&resp.body);
            if body.is_err() {
                o.body_invalid = true;
            }
            if check {
                match body.map(serde_json::from_slice::<WAccessCheck>) {
                    Ok(Ok(c)) => o.body_status = c.status,
                    _ => o.body_invalid = true,
                }
            }
        }
        match classify(HostKind::Gerrit, &o) {
            Classified::Ok => Ok(resp),
            Classified::OkThrottled {
                retry_after,
                bucket,
            } => {
                self.throttle.record(bucket, Some(retry_after));
                Ok(resp)
            }
            Classified::Err(e) => {
                if let HostError::Throttled {
                    retry_after,
                    bucket,
                } = &e
                {
                    self.throttle.record(bucket.clone(), *retry_after);
                }
                Err(e)
            }
        }
    }

    /// One page of `GET /a/projects/` (`state` and `run_as` optional).
    /// Returns the page's entries (minus the overlap entry) and the next
    /// skip, `None` on the last page.
    async fn project_page(
        &self,
        iid: &IdentityId,
        state: Option<&str>,
        run_as: Option<i64>,
        skip: u64,
        last: Option<&str>,
    ) -> Result<(BTreeMap<String, WProject>, Option<u64>), HostError> {
        let start = if last.is_some() {
            skip.saturating_sub(1)
        } else {
            skip
        };
        let mut path = format!("/a/projects/?type=CODE&n={}&S={start}", self.cfg.page_limit);
        if let Some(s) = state {
            path.push_str(&format!("&state={s}"));
        }
        let mut req = Request::get(path);
        if let Some(a) = run_as {
            req.headers
                .push(("X-Gerrit-RunAs".into(), HeaderValue::plain(a.to_string())));
        }
        let ctx = RequestContext::SyncIdentity {
            identity: iid.clone(),
        };
        let resp = self.call(iid, req, ctx, false, &[]).await?;
        let mut page: BTreeMap<String, WProject> = parse_json(&resp, "/a/projects/")?;
        let n = page.len() as u64;
        let more = page.values().any(|p| p.more == Some(true));
        if n > u64::from(self.cfg.page_limit) {
            return Err(protocol("/a/projects/: page larger than requested"));
        }
        if let Some(l) = last {
            // The overlap entry must still be there; otherwise a project
            // before the cursor went away and one after it was skipped.
            if page.remove(l).is_none() {
                return Err(HostError::Transient {
                    detail: "/a/projects/: listing shifted while paging; retry".into(),
                });
            }
        }
        if more && page.is_empty() {
            return Err(protocol("/a/projects/: empty page with _more_projects"));
        }
        Ok((page, more.then_some(start + n)))
    }

    fn meta(&self, name: &str, state: &str) -> Result<RepoMeta, HostError> {
        if !valid_project(name) {
            return Err(protocol(format!("invalid project name {name:?}")));
        }
        Ok(RepoMeta {
            key: self.repo_key(name)?,
            repo_id: format!("{}/{name}", self.id),
            clone_url: format!("{}/a/{}", self.transport.origin(), enc_git_path(name)),
            // HEAD from ls-remote is authoritative.
            default_branch: None,
            // Gerrit visibility is per ref; grants come only from probes.
            visibility: Visibility::Private,
            archived: false,
            // HIDDEN: keep the last tips, reconcile nothing (§19.3).
            disabled: state == "HIDDEN",
            fork_of: None,
            repository_access_private: false,
            guest_audience: Default::default(),
            etag: None,
            updated_at: None,
        })
    }

    async fn list_repos_inner(
        &self,
        id: &Identity,
        page: Option<PageToken>,
    ) -> Result<Page<RepoMeta>, HostError> {
        // Token: `<state index>:<skip>:<page count>:<last name>`.
        let (si, skip, n, last): (usize, u64, u32, Option<String>) = match &page {
            None => (0, 0, 0, None),
            Some(p) => {
                let mut it = p.0.splitn(4, ':');
                let parsed = (|| {
                    let si: usize = it.next()?.parse().ok()?;
                    let skip: u64 = it.next()?.parse().ok()?;
                    let n: u32 = it.next()?.parse().ok()?;
                    let last = it.next()?;
                    Some((si, skip, n, (!last.is_empty()).then(|| last.to_string())))
                })();
                match parsed {
                    Some(t) if t.0 < STATES.len() && t.2 > 0 => t,
                    _ => return Err(protocol("bad page token")),
                }
            }
        };
        if n >= self.cfg.max_pages {
            return Err(protocol(
                "inventory page cap reached; refusing a partial listing",
            ));
        }
        if page.is_none() {
            self.state.lock().expect("gerrit state").listing.clear();
        }
        let state = STATES[si];
        let (entries, next) = self
            .project_page(&id.id, Some(state), None, skip, last.as_deref())
            .await?;
        let mut metas = Vec::new();
        let mut last_name = None;
        {
            let mut st = self.state.lock().expect("gerrit state");
            for (name, w) in &entries {
                last_name = Some(name.clone());
                if name == ALL_PROJECTS || name == ALL_USERS {
                    continue;
                }
                if let Some(s) = &w.state
                    && s != state
                {
                    return Err(protocol(format!(
                        "{name}: listed under state={state} as {s}"
                    )));
                }
                let m = self.meta(name, state)?;
                match st.listing.get(name) {
                    // A project that moved state mid-listing is listed under
                    // both; HIDDEN wins (fail closed).
                    Some(prev) if prev == "HIDDEN" => {}
                    _ => {
                        st.listing.insert(name.clone(), state.to_string());
                    }
                }
                metas.push(m);
            }
        }
        let next_token = match next {
            Some(s) => Some(PageToken(format!(
                "{si}:{s}:{}:{}",
                n + 1,
                last_name.unwrap_or_default()
            ))),
            None if si + 1 < STATES.len() => Some(PageToken(format!("{}:0:{}:", si + 1, n + 1))),
            None => {
                let mut st = self.state.lock().expect("gerrit state");
                st.projects = std::mem::take(&mut st.listing);
                st.listed = true;
                None
            }
        };
        Ok(Page {
            items: metas,
            next: next_token,
        })
    }

    async fn get_repo_inner(&self, id: &Identity, key: &HostRepoId) -> Result<RepoMeta, HostError> {
        let name = key.as_str();
        if !valid_project(name) || name == ALL_PROJECTS || name == ALL_USERS {
            return Err(protocol(format!("not an indexable project: {name:?}")));
        }
        let ctx = RequestContext::Resource {
            identity: id.id.clone(),
            resource: self.repo_ref(key),
        };
        let resp = self
            .call(
                &id.id,
                Request::get(format!("/a/projects/{}", enc(name))),
                ctx,
                false,
                &[],
            )
            .await?;
        let w: WProject = parse_json(&resp, "/a/projects/{name}")?;
        if let Some(n) = &w.name
            && n != name
        {
            return Err(protocol(format!("asked for {name}, got {n}")));
        }
        let state = w.state.clone().unwrap_or_else(|| "ACTIVE".into());
        if !STATES.contains(&state.as_str()) {
            return Err(protocol(format!("{name}: unknown state {state}")));
        }
        self.state
            .lock()
            .expect("gerrit state")
            .projects
            .insert(name.to_string(), state.clone());
        self.meta(name, &state)
    }

    async fn self_id(&self, iid: &IdentityId) -> Result<i64, HostError> {
        if let Some(n) = self.state.lock().expect("gerrit state").self_id.get(iid) {
            return Ok(*n);
        }
        let ctx = RequestContext::SyncIdentity {
            identity: iid.clone(),
        };
        let resp = self
            .call(iid, Request::get("/a/accounts/self"), ctx, false, &[])
            .await?;
        let a: WAccount = parse_json(&resp, "/a/accounts/self")?;
        if a.account_id <= 0 {
            return Err(protocol("account id must be positive"));
        }
        self.state
            .lock()
            .expect("gerrit state")
            .self_id
            .insert(iid.clone(), a.account_id);
        Ok(a.account_id)
    }

    async fn fetch_caps(&self, iid: &IdentityId) -> Result<SyncCaps, HostError> {
        let ctx = RequestContext::SyncIdentity {
            identity: iid.clone(),
        };
        let resp = self
            .call(
                iid,
                Request::get("/a/accounts/self/capabilities"),
                ctx,
                false,
                &[],
            )
            .await?;
        let m: BTreeMap<String, serde_json::Value> =
            parse_json(&resp, "/a/accounts/self/capabilities")?;
        let on = |k: &str| matches!(m.get(k), Some(serde_json::Value::Bool(true)));
        // Administrate Server implies every capability.
        let admin = on("administrateServer");
        let c = SyncCaps {
            view_access: on("viewAccess") || admin,
            administrate_server: admin,
            run_as: on("runAs"),
            stream_events: on("streamEvents") || admin,
        };
        self.state
            .lock()
            .expect("gerrit state")
            .caps
            .insert(iid.clone(), c);
        Ok(c)
    }

    async fn caps_for(&self, iid: &IdentityId) -> Result<SyncCaps, HostError> {
        let c = match self.sync_caps(iid) {
            Some(c) => c,
            None => self.fetch_caps(iid).await?,
        };
        if !c.view_access {
            return Err(HostError::CredentialFailure {
                identity: iid.clone(),
                detail: "the sync account lacks View Access: check.access is impossible, so no ref ACL can be read (§19.2)".into(),
            });
        }
        Ok(c)
    }

    /// Acts on the reply before another member can fail or be fetched. A
    /// changed shared ancestor retires every dependent project in the same
    /// batch, including projects outside the current targeted tick.
    fn observe_access(&self, member: &str, revision: Option<&str>, parent: Option<&str>) -> bool {
        let mut st = self.state.lock().expect("gerrit state");
        let mut obsolete = BTreeSet::new();
        st.structures
            .obsolete(member, revision, parent, &mut obsolete);
        st.pending.obsolete(member, revision, parent, &mut obsolete);
        if obsolete.is_empty() {
            return false;
        }
        for name in &obsolete {
            st.structures.remove(name);
            st.pending.remove(name);
            st.unverified.remove(name);
            st.invalidated
                .insert(HostRepoId::new(name.clone()).expect("indexed Gerrit project"));
        }
        st.probes.retain(|(_, p, _, _), _| !obsolete.contains(p));
        true
    }

    /// `/access` of one chain member, cached until the sweep boundary or
    /// the TTL. A 403/404 anywhere in the chain means we cannot read the
    /// project's ACL: `PermsUnreadable` for `repo`.
    async fn access(
        &self,
        iid: &IdentityId,
        repo: &HostRepoId,
        x: &str,
        force: bool,
    ) -> Result<WAccess, HostError> {
        let cached = if force {
            None
        } else {
            self.state
                .lock()
                .expect("gerrit state")
                .access
                .get(x)
                .filter(|(at, _)| at.elapsed() < self.cfg.access_ttl)
                .map(|(_, a)| a.clone())
        };
        if let Some(a) = cached {
            if self.observe_access(x, a.revision.as_deref(), a.parent()) {
                return Err(HostError::PermsUnreadable {
                    resource: self.repo_ref(repo),
                });
            }
            return Ok(a);
        }
        if !valid_project(x) {
            return Err(protocol(format!("invalid parent name {x:?}")));
        }
        let ctx = RequestContext::Resource {
            identity: iid.clone(),
            resource: self.repo_ref(repo),
        };
        // Stamped with the send time, never the arrival time.
        let sent = Instant::now();
        let resp = self
            .call(
                iid,
                Request::get(format!("/a/projects/{}/access", enc(x))),
                ctx,
                false,
                &[],
            )
            .await
            .map_err(|e| match e {
                HostError::ResourceGone { resource, .. } => HostError::PermsUnreadable { resource },
                other => other,
            })?;
        let a: WAccess = match parse_json(&resp, "/a/projects/{name}/access") {
            Ok(access) => access,
            Err(e) => {
                self.state.lock().expect("gerrit state").access.remove(x);
                // A malformed permissions section cannot erase a revision or
                // parent change already present in the same authentic reply.
                #[derive(serde::Deserialize)]
                struct Header {
                    revision: Option<serde_json::Value>,
                    inherits_from: Option<serde_json::Value>,
                }
                if let Ok(header) = parse_json::<Header>(&resp, "/a/projects/{name}/access") {
                    let parent = header.inherits_from.as_ref().and_then(|p| {
                        p.get("name")
                            .and_then(serde_json::Value::as_str)
                            .or_else(|| p.get("id").and_then(serde_json::Value::as_str))
                    });
                    let revision = header.revision.as_ref().and_then(serde_json::Value::as_str);
                    self.observe_access(x, revision, parent);
                }
                return Err(e);
            }
        };
        let parent = a.parent();
        let retired = self.observe_access(x, a.revision.as_deref(), parent);
        self.state
            .lock()
            .expect("gerrit state")
            .access
            .insert(x.to_string(), (sent, a.clone()));
        if retired {
            return Err(HostError::PermsUnreadable {
                resource: self.repo_ref(repo),
            });
        }
        Ok(a)
    }

    async fn chain(&self, iid: &IdentityId, repo: &HostRepoId) -> Result<Chain, HostError> {
        let mut list: Vec<(String, WAccess)> = Vec::new();
        let mut x = repo.as_str().to_string();
        for _ in 0..self.cfg.max_chain {
            let a = self.access(iid, repo, &x, false).await?;
            let parent = a
                .inherits_from
                .as_ref()
                .and_then(|p| p.name.clone().or_else(|| p.id.clone()));
            list.push((x.clone(), a));
            match parent {
                None => {
                    let c = Chain::from_access(&list).map_err(protocol)?;
                    let mut st = self.state.lock().expect("gerrit state");
                    for w in c.members.windows(2) {
                        st.parents
                            .insert(w[0].project.clone(), w[1].project.clone());
                    }
                    return Ok(c);
                }
                Some(p) => {
                    if list.iter().any(|(n, _)| n == &p) {
                        return Err(protocol(format!("parent cycle at {p}")));
                    }
                    x = p;
                }
            }
        }
        Err(protocol(format!(
            "{}: parent chain longer than {}",
            repo.as_str(),
            self.cfg.max_chain
        )))
    }

    /// One `check.access`. `account = None` with `ref_name = None` is the
    /// project-level visibility check.
    async fn check(
        &self,
        iid: &IdentityId,
        ctx: RequestContext,
        project: &str,
        account: i64,
        ref_name: Option<&str>,
    ) -> Result<Probe, HostError> {
        let mut path = format!(
            "/a/projects/{}/check.access?account={account}",
            enc(project)
        );
        if let Some(r) = ref_name {
            path.push_str(&format!("&perm=read&ref={}", enc(r)));
        }
        let resp = self.call(iid, Request::get(path), ctx, true, &[]).await?;
        let c: WAccessCheck = parse_json(&resp, "/a/projects/{name}/check.access")?;
        match c.status {
            Some(200) => Ok(Probe::Allowed),
            Some(403) => Ok(Probe::Denied),
            s => Err(protocol(format!("check.access status {s:?}"))),
        }
    }

    async fn sync_perms_repo_inner(
        &self,
        id: &Identity,
        repo: &HostRepoId,
    ) -> Result<PermSnapshot, HostError> {
        let name = repo.as_str();
        // `held` describes this derivation only (review M1): a held
        // project whose next attempt fails otherwise (throttled, a bad
        // credential) must not still read as held.
        self.state.lock().expect("gerrit state").held.remove(name);
        if !valid_project(name) || name == ALL_PROJECTS || name == ALL_USERS {
            return Err(protocol(format!("not an indexable project: {name:?}")));
        }
        let as_of = UnixMillis::now();
        let hidden = self
            .state
            .lock()
            .expect("gerrit state")
            .projects
            .get(name)
            .is_some_and(|s| s == "HIDDEN");
        if hidden {
            return Err(HostError::ResourceGone {
                resource: self.repo_ref(repo),
                confirmed: false,
            });
        }
        self.caps_for(&id.id).await?;
        let me = self.self_id(&id.id).await?;
        let chain = self.chain(&id.id, repo).await?;
        let revision = chain.revisions_key();
        let obsolete = self
            .state
            .lock()
            .expect("gerrit state")
            .structures
            .repos
            .get(name)
            .is_some_and(|s| Some(&s.chain_key) != revision.as_ref());
        if obsolete {
            // This observation invalidates both old grants and cached allows,
            // even if a later read or the replacement derivation fails.
            self.expire_acl(Some(repo));
            self.forget(repo);
            return Err(HostError::PermsUnreadable {
                resource: self.repo_ref(repo),
            });
        }
        let key = self.repo_key(name)?;
        let refs: Vec<RefTip> = self
            .refs
            .indexed_refs(&key)?
            .unwrap_or_default()
            .into_iter()
            .filter(|t| !t.name.starts_with("refs/meta/"))
            .collect();
        let mut work = acl::ClassWork::new();
        let start = work.start;
        let candidate = (|| {
            let digest = work.digest(&chain, &refs, self.cfg.max_probe_refs)?;
            let reusable = revision.and_then(|_| {
                self.state
                    .lock()
                    .expect("gerrit state")
                    .structures
                    .repos
                    .get(name)
                    .filter(|s| s.input_digest == digest)
                    .cloned()
            });
            if let Some(mut saved) = reusable {
                if !saved.tags.is_empty()
                    && saved.assign.keys().any(|n| !n.starts_with("refs/tags/"))
                {
                    self.refs.check_history(&key, start)?;
                }
                saved.tips = refs.iter().map(|t| (t.name.clone(), t.clone())).collect();
                work.charge(0)?;
                return Ok(saved);
            }
            let mut walks = 0;
            let result = acl::derive_bounded(
                &chain,
                &refs,
                self.cfg.max_probe_refs,
                digest,
                &mut work,
                |groups, tags| self.refs.reached(&key, groups, tags, &mut walks, start),
            );
            self.state.lock().expect("gerrit state").reach_walks += walks;
            result
        })();
        let candidate = candidate.and_then(|mut s| {
            let record = saved::encode(&key, &s, saved::MAX_LAYOUT_BYTES)
                .map_err(|_| work.output_overflow(saved::MAX_LAYOUT_BYTES as u64 + 1))?;
            work.charge(0)?;
            s.pending_record = Some(Arc::new(record));
            Ok(s)
        });
        let structure = match candidate {
            Ok(s) => s,
            Err(e @ (DeriveError::TooManyClasses { .. } | DeriveError::Held(_))) => {
                let cause = match e {
                    DeriveError::Held(c) => c,
                    _ => StructureHold::Classes,
                };
                // Held (R52): the last good structure, if any, stays (its
                // readers keep their verified grants); the new refs wait
                // unclassed, visible to nobody. The engine records the
                // hold and does not count it as a sweep failure.
                self.state
                    .lock()
                    .expect("gerrit state")
                    .held
                    .insert(name.to_string(), cause);
                return Err(HostError::PermsUnreadable {
                    resource: self.repo_ref(repo),
                });
            }
            Err(DeriveError::Reach(d)) => {
                return Err(HostError::Transient { detail: d });
            }
            Err(DeriveError::NoRevision { project }) => {
                // Review M3: no structure can be verified against a chain
                // with no revision. Any kept structure is dropped too.
                self.expire_acl(Some(repo));
                self.forget(repo);
                return Err(protocol(format!(
                    "the ACL chain member {project:?} has no config revision"
                )));
            }
        };
        // The self-check (§19.2): the project, then every representative.
        let self_ctx = || RequestContext::SelfCheck {
            identity: id.id.clone(),
            resource: self.repo_ref(repo),
        };
        let unreadable = || HostError::PermsUnreadable {
            resource: self.repo_ref(repo),
        };
        if self.check(&id.id, self_ctx(), name, me, None).await? != Probe::Allowed {
            return Err(unreadable());
        }
        for rep in structure.probes.values() {
            if self.check(&id.id, self_ctx(), name, me, Some(rep)).await? != Probe::Allowed {
                return Err(unreadable());
            }
        }
        let lossy = if structure.anonymous_read {
            vec![LossReason::Other(loss::ANONYMOUS_UNPROBED.into())]
        } else {
            vec![]
        };
        let snap = PermSnapshot {
            scope: SnapshotScope::Repo { repo: key },
            as_of,
            granularity: Granularity::RepoRef {
                patterns: structure.patterns.clone(),
            },
            grants: vec![],
            visibility: Some(Visibility::Private),
            complete: !structure.anonymous_read,
            lossy,
            identity: id.id.clone(),
        };
        // Pending until `apply_structure` has put its assignment in the
        // store: until then user probes keep using the committed one.
        self.state
            .lock()
            .expect("gerrit state")
            .pending
            .insert(name.to_string(), structure);
        Ok(snap)
    }

    /// Every visible project name for `account` through Run As.
    async fn run_as_listing(
        &self,
        iid: &IdentityId,
        account: i64,
    ) -> Result<BTreeSet<String>, HostError> {
        let mut out = BTreeSet::new();
        let mut skip = 0;
        let mut last: Option<String> = None;
        for _ in 0..self.cfg.max_pages {
            let (page, next) = self
                .project_page(iid, None, Some(account), skip, last.as_deref())
                .await?;
            last = page.keys().next_back().cloned().or(last);
            out.extend(page.into_keys());
            match next {
                None => return Ok(out),
                Some(s) => skip = s,
            }
        }
        Err(protocol("run-as listing page cap reached"))
    }

    /// A cached probe answer, if it is still valid for this chain revision.
    fn cached_probe(&self, k: &ProbeKey) -> Option<(Probe, UnixMillis)> {
        let st = self.state.lock().expect("gerrit state");
        let (at, sent, allowed) = st.probes.get(k)?;
        (at.elapsed() < self.cfg.probe_ttl).then_some((
            if *allowed {
                Probe::Allowed
            } else {
                Probe::Denied
            },
            *sent,
        ))
    }

    /// The chain revisions of `members` (`[p, parent, …, All-Projects]`),
    /// each read by a request this call sends itself, after the probes it
    /// vouches for (a cached or concurrent read could predate them).
    async fn chain_key_fresh(
        &self,
        iid: &IdentityId,
        repo: &HostRepoId,
        members: &[String],
    ) -> Result<Option<String>, HostError> {
        let mut revs = Vec::with_capacity(members.len());
        for x in members {
            revs.push(self.access(iid, repo, x, true).await?.revision);
        }
        Ok(acl::revisions_key(
            members
                .iter()
                .map(String::as_str)
                .zip(revs.iter().map(Option::as_deref)),
        ))
    }

    /// Probe one candidate project for `account`. Cached answers were
    /// verified against the chain when they were stored. Fresh answers are
    /// only trusted if the chain revisions read **after** them still equal
    /// the ones the classes were derived under: otherwise a probe under a
    /// new config would be applied to classes of the old one, and a ref
    /// merged into a class under the old rules could be granted although
    /// neither config allows it.
    async fn probe_project(
        &self,
        iid: &IdentityId,
        acct: &HostAccount,
        account: i64,
        p: &str,
        s: &Structure,
    ) -> Result<ProjectProbe, HostError> {
        let repo = HostRepoId::new(p).map_err(|e| protocol(e.to_string()))?;
        // An unverified structure (kept across `expire_acl`, or loaded
        // from the store) is probed fresh, never from the cache, and its
        // chain is always read again: it grants only if that read equals
        // the chain it was derived under (R52 part 3).
        let (unverified, gen0) = {
            let st = self.state.lock().expect("gerrit state");
            (st.unverified.contains_key(p), st.acl_gen)
        };
        let mut allowed = BTreeSet::new();
        let mut fresh: Vec<(ProbeKey, UnixMillis, bool)> = Vec::new();
        // The oldest cached answer used (review M-C audit): the grants it
        // yields count as of then, not as of this sync.
        let mut oldest: Option<UnixMillis> = None;
        for (class, rep) in &s.probes {
            let k = (account, p.to_string(), class.clone(), s.chain_key.clone());
            let cached = if unverified {
                None
            } else {
                self.cached_probe(&k)
            };
            let answer = match cached {
                Some((a, sent)) => {
                    oldest = Some(oldest.map_or(sent, |o| o.min(sent)));
                    a
                }
                None => {
                    let sent = UnixMillis::now();
                    let ctx = RequestContext::UserProbe {
                        identity: iid.clone(),
                        principal: acct.clone(),
                        resource: self.repo_ref(&repo),
                    };
                    match self.check(iid, ctx, p, account, Some(rep)).await {
                        Ok(a) => {
                            fresh.push((k, sent, a == Probe::Allowed));
                            a
                        }
                        // Unknown account on this project (§16 N6): no grant
                        // here, never widened to the account. A deny needs no
                        // verification.
                        Err(HostError::PrincipalRevoked { .. }) => {
                            return Ok(ProjectProbe::Allowed(BTreeSet::new(), None));
                        }
                        Err(
                            e @ (HostError::Throttled { .. } | HostError::CredentialFailure { .. }),
                        ) => return Err(e),
                        Err(_) => return Ok(ProjectProbe::Unprobed),
                    }
                }
            };
            if answer == Probe::Allowed {
                allowed.insert(class.clone());
            }
        }
        if !fresh.is_empty() || unverified {
            match self.chain_key_fresh(iid, &repo, &s.members).await {
                Ok(Some(k)) if k == s.chain_key => {}
                // A changed chain, or a member with no revision (review
                // M3: nothing can be verified against it).
                Ok(_) => {
                    // The ACL changed under us: the classes are stale, and
                    // this structure is dropped (fail closed); the next
                    // structure sweep derives the project again.
                    self.expire_acl(Some(&repo));
                    self.forget(&repo);
                    return Ok(ProjectProbe::Stale);
                }
                Err(e @ (HostError::Throttled { .. } | HostError::CredentialFailure { .. })) => {
                    return Err(e);
                }
                Err(_)
                    if !self
                        .state
                        .lock()
                        .expect("gerrit state")
                        .invalidated
                        .is_empty() =>
                {
                    return Ok(ProjectProbe::Stale);
                }
                Err(_) => return Ok(ProjectProbe::Unprobed),
            }
            let now = Instant::now();
            let mut st = self.state.lock().expect("gerrit state");
            for (k, sent, a) in fresh {
                st.probes.insert(k, (now, sent, a));
            }
            // Verified, unless an expiry came after this verification
            // started (its mark is newer).
            if st.unverified.get(p).is_some_and(|g| *g <= gen0) {
                st.unverified.remove(p);
            }
        }
        Ok(ProjectProbe::Allowed(allowed, oldest))
    }

    async fn sync_perms_user_inner(
        &self,
        user: &UserCredHandle,
    ) -> Result<PermSnapshot, HostError> {
        let iid = &user.identity;
        if self.ident(iid)?.role != IdentityRole::Sync {
            return Err(HostError::CredentialFailure {
                identity: iid.clone(),
                detail: "gerrit probes run as the sync account".into(),
            });
        }
        if user.account.host != self.id {
            return Err(protocol("account belongs to another host"));
        }
        let account = account_id(&user.account)?;
        let caps = self.caps_for(iid).await?;
        let as_of = UnixMillis::now();
        let mut lossy = Vec::new();
        let (listed, in_scope, structures): (bool, BTreeSet<String>, BTreeMap<String, Structure>) = {
            let st = self.state.lock().expect("gerrit state");
            (
                st.listed,
                st.projects
                    .iter()
                    .filter(|(_, s)| s.as_str() != "HIDDEN")
                    .map(|(p, _)| p.clone())
                    .collect(),
                st.structures.repos.clone(),
            )
        };
        // Without a complete listing the candidate set is unknown: an empty
        // "complete" snapshot would revoke everything the user holds.
        if !listed {
            return Err(HostError::Transient {
                detail: "gerrit: no complete project listing yet; user grants wait for it".into(),
            });
        }
        let candidates: BTreeSet<String> = if caps.run_as && self.cfg.use_run_as {
            match self.run_as_listing(iid, account).await {
                Ok(listed) => in_scope.intersection(&listed).cloned().collect(),
                Err(e @ (HostError::Throttled { .. } | HostError::CredentialFailure { .. })) => {
                    return Err(e);
                }
                Err(_) => {
                    lossy.push(LossReason::Other(loss::RUN_AS_FAILED.into()));
                    in_scope.clone()
                }
            }
        } else {
            in_scope.clone()
        };
        let mut grants = Vec::new();
        let mut patterns = BTreeSet::new();
        let mut unprobed = 0usize;
        let mut stale = 0usize;
        for p in &candidates {
            let Some(s) = structures.get(p) else {
                unprobed += 1;
                continue;
            };
            patterns.extend(s.patterns.iter().cloned());
            let (allowed, probed) = match self
                .probe_project(iid, &user.account, account, p, s)
                .await?
            {
                ProjectProbe::Allowed(a, at) => (a, at),
                ProjectProbe::Unprobed => {
                    unprobed += 1;
                    continue;
                }
                ProjectProbe::Stale => {
                    stale += 1;
                    break;
                }
            };
            let key = self.repo_key(p)?;
            let subject = Subject::Account(account.to_string());
            match s.mode {
                AclMode::Repo => {
                    if allowed.contains(REPO_PROBE) {
                        grants.push(Grant {
                            subject,
                            unit: AclUnit::Repo { repo: key },
                            level: None,
                            evidence_as_of: probed.map(|t| t.min(as_of)),
                        });
                    }
                }
                AclMode::Classes => {
                    for class in acl::granted_classes(s, &allowed) {
                        grants.push(Grant {
                            subject: subject.clone(),
                            unit: AclUnit::RepoRefClass {
                                repo: key.clone(),
                                class,
                            },
                            level: None,
                            evidence_as_of: probed.map(|t| t.min(as_of)),
                        });
                    }
                }
            }
        }
        if unprobed > 0 {
            lossy.push(LossReason::Other(loss::UNPROBED.into()));
        }
        if stale > 0 {
            lossy.push(LossReason::Other(loss::STALE_STRUCTURE.into()));
        }
        Ok(PermSnapshot {
            scope: SnapshotScope::User {
                account: user.account.clone(),
            },
            as_of,
            granularity: Granularity::RepoRef {
                patterns: patterns.into_iter().collect(),
            },
            grants,
            visibility: None,
            complete: lossy.is_empty(),
            lossy,
            identity: iid.clone(),
        })
    }

    async fn validate_inner(&self, cred: &CredentialRecord) -> Result<CredentialReport, HostError> {
        let mut report = CredentialReport {
            accepted: false,
            warnings: vec![],
            rejections: vec![],
            expires_at: cred.expires_at,
            scope_full: None,
        };
        match cred.kind {
            CredKind::AuthToken => {}
            CredKind::HttpPassword => report
                .warnings
                .push("HTTP passwords are deprecated; use a 3.13 auth token [GR31]".into()),
            k => {
                report.rejections.push(format!(
                    "{k:?} is not a Gerrit credential; use an auth token"
                ));
                return Ok(report);
            }
        }
        if cred.role != IdentityRole::Sync {
            report.rejections.push(
                "Gerrit has no delegated user tokens here; probes use the sync account".into(),
            );
            return Ok(report);
        }
        let iid = &cred.id;
        let ctx = || RequestContext::SyncIdentity {
            identity: iid.clone(),
        };
        if let Ok(r) = self
            .call(
                iid,
                Request::get("/a/config/server/version"),
                ctx(),
                false,
                &[],
            )
            .await
        {
            match parse_json::<String>(&r, "/a/config/server/version")
                .ok()
                .as_deref()
                .and_then(major_minor)
            {
                Some(v) if v < (3, 13) => report.warnings.push(format!(
                    "Gerrit {}.{} is end of life; 3.13+ is supported",
                    v.0, v.1
                )),
                Some(_) => {}
                None => report.warnings.push("unreadable server version".into()),
            }
        }
        let me = self.self_id(iid).await?;
        let caps = self.fetch_caps(iid).await?;
        if !caps.view_access {
            report
                .rejections
                .push("the sync account lacks View Access (check.access needs it)".into());
        }
        if !caps.administrate_server {
            report.warnings.push(
                "no Administrate Server: refs hidden from the sync account are neither fetched nor indexed (degraded)".into(),
            );
        }
        if !caps.run_as {
            report
                .warnings
                .push("no Run As: every in-scope project is probed per user".into());
        }
        if !caps.stream_events {
            report.warnings.push("no Stream Events: poll only".into());
        }
        // Token expiry (3.13+). Not fatal when absent.
        let raw = [404u16, 405];
        if let Ok(r) = self
            .call(
                iid,
                Request::get(format!("/a/accounts/{me}/tokens")),
                ctx(),
                false,
                &raw,
            )
            .await
            && r.status == 200
            && let Ok(tokens) = parse_json::<Vec<WToken>>(&r, "/a/accounts/{id}/tokens")
        {
            let soonest = tokens
                .iter()
                .filter_map(|t| t.expiration.as_deref().and_then(parse_timestamp))
                .min();
            if let Some(ms) = soonest {
                report.expires_at = Some(UnixMillis(ms));
            }
        }
        report.accepted = report.rejections.is_empty();
        Ok(report)
    }
}

/// What one stream output asks of the host's loop (design §19.7).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Routed {
    /// Reconcile these projects' refs (scheduler hints).
    pub refs: BTreeSet<HostRepoId>,
    /// Derive these projects' structures again (their caches are expired).
    pub acl: BTreeSet<HostRepoId>,
    /// Every structure on the host must be derived again.
    pub acl_all: bool,
    /// Run a discovery listing.
    pub discover: bool,
}

impl Routed {
    /// Hint every routed project to the scheduler (which debounces and
    /// charges T-hint); returns how many were accepted.
    pub fn hint(
        &self,
        host: &HostId,
        sched: &mut crate::schedule::Scheduler,
        now: UnixMillis,
    ) -> usize {
        self.refs
            .iter()
            .filter(|r| sched.hint(&RepoKey::new(host.clone(), (*r).clone()), now))
            .count()
    }
}

impl GerritHost {
    /// Route one stream output. A gap (every connect, `dropped-output`, an
    /// over-long or unparseable line) has no resume cursor [GR3], so it
    /// expires every ACL cache and structure and asks for every listed,
    /// non-HIDDEN project: changes before the connect are caught by that
    /// full rescan, later ones arrive as events.
    pub fn route_stream(&self, out: &stream::StreamOutput) -> Routed {
        let mut r = Routed::default();
        match out {
            stream::StreamOutput::Rescan { .. } => {
                self.expire_acl(None);
                r.acl_all = true;
                r.discover = true;
                let st = self.state.lock().expect("gerrit state");
                r.refs = st
                    .projects
                    .iter()
                    .filter(|(_, s)| s.as_str() != "HIDDEN")
                    .filter_map(|(p, _)| HostRepoId::new(p).ok())
                    .collect();
            }
            stream::StreamOutput::Event(ev) => {
                for h in stream::hints_for(ev, &self.parents()) {
                    match h {
                        Hint::Refs { repo } => {
                            r.refs.insert(repo);
                        }
                        Hint::Acl { repo } => {
                            self.expire_acl(Some(&repo));
                            r.acl.insert(repo);
                        }
                        Hint::AclHost => {
                            self.expire_acl(None);
                            r.acl_all = true;
                        }
                        Hint::RepoLifecycle { .. } => r.discover = true,
                        Hint::Membership { .. } | Hint::Unparsed { .. } => {}
                    }
                }
            }
        }
        r
    }
}

/// Commit a structure snapshot and the ref → class assignment
/// `sync_perms_repo` derived with it (design §19.5, M9).
///
/// The assignment goes first; a Repo ↔ class transition resets the repo's
/// permissions at the snapshot's `as_of`, so committing the snapshot right
/// after clears `pending` without restoring any old grant. Only then is
/// the structure promoted in `host`, so user probes always use classes the
/// store holds: probing a new class layout while readers still resolve
/// refs through the old one could hand a ref to a class it has left.
/// Under a suspect sweep the assignment is not applied and the committed
/// structure stays (its probes then fail the chain check: an
/// under-grant).
///
/// Tag classes depend on reachability from the tips the structure was
/// derived from ([`acl::Structure::requires`]). The store compares them
/// with its stored tips inside the assignment's transaction; a tag whose
/// tips moved in between is withheld (visible to nobody), and the
/// snapshot is committed `complete = false` with
/// [`loss::TAGS_WITHHELD`], so the engine derives the structure again.
pub fn apply_structure(
    store: &mut Store,
    host: &GerritHost,
    snap: &PermSnapshot,
    assessment: &Assessment,
    now: UnixMillis,
) -> anyhow::Result<SnapshotCommit> {
    let SnapshotScope::Repo { repo } = &snap.scope else {
        anyhow::bail!("a structure snapshot is repo-scoped");
    };
    if !snap.grants.is_empty() {
        anyhow::bail!("a structure snapshot carries no grants (§4.7)");
    }
    if repo.host != host.id {
        anyhow::bail!("snapshot of another host");
    }
    if assessment.is_suspect() {
        return Ok(store.commit_perm_snapshot(snap, assessment, None, now)?);
    }
    let Some(structure) = host.pending_structure(&repo.repo) else {
        anyhow::bail!("{repo}: no derived structure to commit (expired or never derived)");
    };
    // The tips the tag classes were derived from are checked inside the
    // store's transaction: a reconcile that moved one of them since
    // `sync_perms_repo` read them has already cleared those classes, and
    // they must not be written back (a tag could otherwise be granted
    // through a branch class that no longer reaches it).
    // The structure is saved with its class rows, in their transaction
    // (R52 rule 2), so a restarted process can load it unverified.
    let record = structure
        .pending_record
        .as_deref()
        .expect("pending derived layout is encoded");
    let applied = store.apply_guarded_ref_classes(
        repo,
        structure.mode,
        &structure.assign,
        snap.as_of,
        now,
        Some(record),
        true,
        !structure.tags.is_empty(),
        |stored| structure.withheld(stored),
    )?;
    let applied = match applied {
        crate::store::ClassWrite::Published(applied) => applied,
        crate::store::ClassWrite::Stale(at) => {
            host.state
                .lock()
                .expect("gerrit state")
                .pending
                .remove(repo.repo.as_str());
            return Ok(SnapshotCommit::Stale {
                committed_as_of: at,
            });
        }
    };
    let c = if applied.withheld.is_empty() {
        store.commit_perm_snapshot(snap, assessment, None, now)?
    } else {
        // Withheld tags are visible to nobody: disclose it, so the engine
        // re-derives the structure.
        let mut snap = snap.clone();
        snap.complete = false;
        let r = LossReason::Other(loss::TAGS_WITHHELD.into());
        if !snap.lossy.contains(&r) {
            snap.lossy.push(r);
        }
        store.commit_perm_snapshot(&snap, assessment, None, now)?
    };
    if matches!(c, SnapshotCommit::Committed { .. }) {
        host.promote(&repo.repo, &structure);
    }
    Ok(c)
}

/// Format and derivation version of a saved [`Structure`] (R52 rule 5).
/// Bump it whenever `Structure`'s fields or the derivation rules change:
/// a structure saved under another version is dropped on load, so a new
/// binary never grants through classes an older rule set made.
pub const STRUCTURE_VERSION: i64 = 4;

/// What [`load_structures`] did.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct StructureLoad {
    /// Installed, unverified.
    pub loaded: usize,
    /// Dropped by a check (version, format, layout or class rows).
    pub dropped: Vec<(RepoKey, &'static str)>,
}

/// Load `host`'s saved structures from `store`, once per process, as
/// **unverified** (R52 part 3 and persistence): none grants anything
/// until a user sync's fresh probes and fresh `chain_key` read verify it;
/// a different chain drops it. A saved structure is dropped (and its row
/// deleted) when its host `base_url` or `repo_id` changed or the repo is
/// gone ([`Store::acl_structures`]), when its version is not
/// [`STRUCTURE_VERSION`] or it does not parse, when the store's layout
/// (`acl_mode`) differs, or when a stored `ref_class` row disagrees with
/// it (a missing row is fine: a moved tag loses its class until the next
/// derivation, an under-grant).
pub fn load_structures(store: &mut Store, host: &GerritHost) -> anyhow::Result<StructureLoad> {
    let mut out = StructureLoad::default();
    {
        let st = host.state.lock().expect("gerrit state");
        if st.loaded {
            return Ok(out);
        }
    }
    if let Some(stored) = store.host(&host.id)?
        && !crate::http::same_transport_origin(&stored.base_url, host.transport.origin())
    {
        anyhow::bail!("configured Gerrit origin disagrees with the stored origin");
    }
    let checked = store.verify_gerrit_layouts(Some(&host.id))?;
    for (repo, structure) in checked.layouts {
        host.restore(&repo.repo, structure);
        out.loaded += 1;
    }
    out.dropped = checked.dropped;
    host.state.lock().expect("gerrit state").loaded = true;
    Ok(out)
}

impl CodeHost for GerritHost {
    fn id(&self) -> &HostId {
        &self.id
    }
    fn caps(&self) -> &HostCaps {
        &self.caps
    }
    fn cost(&self, op: &Op) -> Cost {
        match op {
            Op::Advertise | Op::Fetch => Cost::one(GIT_BUCKET, 1.0),
            _ => Cost::one(BUCKET, 1.0),
        }
    }
    fn head_is_authoritative(&self, _repo: &RepoMeta) -> bool {
        true
    }
    fn skip_reconcile(&self, repo: &RepoMeta) -> bool {
        repo.disabled
    }
    fn drain_throttle(&self) -> Vec<(BucketId, Option<Duration>)> {
        self.throttle.drain()
    }
    fn list_repos<'a>(
        &'a self,
        id: &'a Identity,
        page: Option<PageToken>,
    ) -> BoxFut<'a, Result<Page<RepoMeta>, HostError>> {
        Box::pin(self.list_repos_inner(id, page))
    }
    fn get_repo<'a>(
        &'a self,
        id: &'a Identity,
        key: &'a HostRepoId,
    ) -> BoxFut<'a, Result<RepoMeta, HostError>> {
        Box::pin(self.get_repo_inner(id, key))
    }
    /// Gerrit changes are not branches: open-PR sources are known-empty.
    fn list_prs<'a>(
        &'a self,
        _id: &'a Identity,
        _repo: &'a HostRepoId,
        _since: Option<Watermark>,
    ) -> BoxFut<'a, Result<Page<PrMeta>, HostError>> {
        Box::pin(std::future::ready(Ok(Page {
            items: vec![],
            next: None,
        })))
    }
    fn git_remote(&self, repo: &RepoMeta, _id: &Identity) -> Result<GitRemote, HostError> {
        let want = format!(
            "{}/a/{}",
            self.transport.origin(),
            enc_git_path(repo.key.repo.as_str())
        );
        if repo.clone_url != want || repo.key.host != self.id {
            return Err(protocol("clone URL is not this host's /a/<project> path"));
        }
        Ok(GitRemote {
            url: want,
            transport: GitTransport::Https,
        })
    }
    /// Gerrit has no REST hook registration we own: the webhooks plugin is
    /// configured in `refs/meta/config` (which we never write), and the
    /// stream runs through [`stream::StreamConsumer`].
    fn subscribe<'a>(
        &'a self,
        _id: &'a Identity,
        _scope: &'a SubScope,
        _target: &'a ReceiverTarget,
    ) -> BoxFut<'a, Result<Subscription, HostError>> {
        Box::pin(std::future::ready(Err(protocol(
            "gerrit subscriptions are operator-managed (webhooks plugin) or stream-events",
        ))))
    }
    fn subscription_health<'a>(
        &'a self,
        _id: &'a Identity,
        _sub: &'a Subscription,
    ) -> BoxFut<'a, Result<SubHealth, HostError>> {
        Box::pin(std::future::ready(Ok(SubHealth::Unmanaged)))
    }
    fn parse_hint(&self, d: &Delivery) -> Vec<Hint> {
        let unparsed = || {
            vec![Hint::Unparsed {
                subscription: d.subscription.clone(),
            }]
        };
        if d.truncated {
            return unparsed();
        }
        match stream::parse_event(&d.body_prefix) {
            Ok(stream::StreamEvent::DroppedOutput) | Err(_) => unparsed(),
            Ok(ev) => stream::hints_for(&ev, &self.parents()),
        }
    }
    fn sync_perms_repo<'a>(
        &'a self,
        id: &'a Identity,
        repo: &'a HostRepoId,
    ) -> BoxFut<'a, Result<PermSnapshot, HostError>> {
        Box::pin(self.sync_perms_repo_inner(id, repo))
    }
    fn sync_perms_user<'a>(
        &'a self,
        user: &'a UserCredHandle,
    ) -> BoxFut<'a, Result<PermSnapshot, HostError>> {
        Box::pin(self.sync_perms_user_inner(user))
    }
    /// Grants never name groups on Gerrit (user-centric only, §19.6).
    fn expand_group<'a>(
        &'a self,
        _id: &'a Identity,
        _g: &'a HostGroup,
    ) -> BoxFut<'a, Result<GroupSnapshot, HostError>> {
        Box::pin(std::future::ready(Err(protocol(
            "gerrit grants are per account; groups are never expanded",
        ))))
    }
    fn check_ref_access<'a>(
        &'a self,
        id: &'a Identity,
        acct: &'a HostAccount,
        repo: &'a HostRepoId,
        r: &'a str,
    ) -> BoxFut<'a, Result<RefAccess, HostError>> {
        Box::pin(async move {
            let account = account_id(acct)?;
            if !valid_project(repo.as_str()) || !crate::model::valid_ref_name(r) {
                return Err(protocol("invalid project or ref"));
            }
            let ctx = RequestContext::UserProbe {
                identity: id.id.clone(),
                principal: acct.clone(),
                resource: self.repo_ref(repo),
            };
            match self
                .check(&id.id, ctx, repo.as_str(), account, Some(r))
                .await?
            {
                Probe::Allowed => Ok(RefAccess::Allowed),
                Probe::Denied => Ok(RefAccess::Denied),
            }
        })
    }
    fn validate_credential<'a>(
        &'a self,
        cred: &'a CredentialRecord,
    ) -> BoxFut<'a, Result<CredentialReport, HostError>> {
        Box::pin(self.validate_inner(cred))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testgit::{Remote, opts};
    use wire::{WPermission, WProjectRef, WRule, WSection};

    fn access(parent: Option<&str>, rules: &[(&str, &str, &str)]) -> WAccess {
        let mut local: BTreeMap<String, WSection> = BTreeMap::new();
        for (pattern, group, action) in rules {
            local
                .entry(pattern.to_string())
                .or_insert(WSection {
                    permissions: BTreeMap::new(),
                })
                .permissions
                .entry("read".into())
                .or_insert(WPermission {
                    exclusive: None,
                    rules: BTreeMap::new(),
                })
                .rules
                .insert(
                    group.to_string(),
                    WRule {
                        action: action.to_string(),
                        force: None,
                    },
                );
        }
        WAccess {
            revision: Some("r".into()),
            inherits_from: parent.map(|p| WProjectRef {
                id: Some(p.into()),
                name: Some(p.into()),
            }),
            local,
        }
    }

    #[test]
    fn reset_retry_waits_once_only_for_a_tie() {
        let reset = UnixMillis(100);
        for (first, second, waits, ok) in [
            (101, 101, 0, true),
            (100, 101, 1, true),
            (100, 100, 1, false),
            (100, 99, 1, false),
            (99, 99, 0, false),
        ] {
            let time = std::cell::Cell::new(first);
            let waited = std::cell::Cell::new(0);
            let result = check_reset_clock(
                reset,
                || UnixMillis(time.get()),
                || {
                    waited.set(waited.get() + 1);
                    time.set(second);
                },
            );
            assert_eq!(waited.get(), waits);
            assert_eq!(result.is_ok(), ok);
        }
    }

    #[test]
    fn grouped_classes_equal_pairwise_for_every_small_relation() {
        let chain = Chain::from_access(&[
            (
                "p".into(),
                access(Some(ALL_PROJECTS), &[("refs/heads/rel", "team", "BLOCK")]),
            ),
            (
                ALL_PROJECTS.into(),
                access(None, &[("refs/*", "global:Registered-Users", "ALLOW")]),
            ),
        ])
        .unwrap();
        let refs: Vec<_> = [
            "refs/heads/main",
            "refs/heads/dev",
            "refs/heads/rel",
            "refs/tags/x",
            "refs/tags/y",
        ]
        .iter()
        .enumerate()
        .map(|(i, name)| {
            RefTip::new(*name, Oid::new(format!("{:040x}", i + 1)).unwrap(), None).unwrap()
        })
        .collect();
        let repo = RepoKey::new(HostId::new("g").unwrap(), HostRepoId::new("p").unwrap());
        for relation in 0..64 {
            let defined = |t: usize, b: usize| relation & (1 << (3 * t + b)) != 0;
            let oracle = StaticRefs::default();
            for (t, tag) in refs[3..].iter().enumerate() {
                for (b, head) in refs[..3].iter().enumerate() {
                    if defined(t, b) {
                        oracle.reachable(tag.oid.clone(), head.oid.clone());
                    }
                }
            }
            let mut walks = 0;
            let s = acl::derive_grouped(&chain, &refs, 20, |groups, tags| {
                oracle.reached(&repo, groups, tags, &mut walks, Instant::now())
            })
            .unwrap();
            assert_eq!(walks, 2);
            for (t, tag) in refs[3..].iter().enumerate() {
                let expected: BTreeSet<_> = refs[..3]
                    .iter()
                    .enumerate()
                    .filter(|(b, _)| defined(t, *b))
                    .map(|(_, head)| s.assign[&head.name].clone())
                    .collect();
                assert_eq!(s.tags[&s.assign[&tag.name]].any_of, expected);
            }
        }
    }

    /// Tag classes from bounded real reachability (pinned `rev-list` in
    /// a mirror): a tag reachable only from a branch that is force-pushed
    /// back stops being reachable and is visible to nobody.
    #[test]
    fn tag_reachability_on_a_mirror_with_a_force_push() {
        let dir = tempfile::tempdir().unwrap();
        let remote = Remote::init(&dir.path().join("p.git"));
        let a = remote.commit(None);
        let b = remote.commit(Some(&a));
        remote.set("refs/heads/main", &a);
        remote.set("refs/heads/rel", &b);
        let t_main = remote.annotated_tag("refs/tags/v-main", &a);
        let t_rel = remote.annotated_tag("refs/tags/v-rel", &b);
        let oid = |s: &str| Oid::new(s.to_string()).unwrap();
        let tips = |rel: &str| {
            vec![
                RefTip::new("refs/heads/main", oid(&a), None).unwrap(),
                RefTip::new("refs/heads/rel", oid(rel), None).unwrap(),
                RefTip::new("refs/tags/v-main", oid(&t_main), Some(oid(&a))).unwrap(),
                RefTip::new("refs/tags/v-rel", oid(&t_rel), Some(oid(&b))).unwrap(),
            ]
        };
        let key = RepoKey::new(HostId::new("g").unwrap(), HostRepoId::new("p").unwrap());
        let refs = MirrorRefs::new(opts(&dir.path().join("scratch")));
        let chain = Chain::from_access(&[
            (
                "p".into(),
                access(Some(ALL_PROJECTS), &[("refs/heads/rel", "c", "BLOCK")]),
            ),
            (
                ALL_PROJECTS.into(),
                access(None, &[("refs/*", "global:Registered-Users", "ALLOW")]),
            ),
        ])
        .unwrap();
        let derive = |t: Vec<RefTip>| {
            refs.set(key.clone(), remote.dir.clone(), t.clone());
            acl::derive_grouped(&chain, &t, 200, |groups, tags| {
                refs.reached(&key, groups, tags, &mut 0, Instant::now())
            })
            .unwrap()
        };
        let s = derive(tips(&b));
        let main_c = s.assign["refs/heads/main"].clone();
        let rel_c = s.assign["refs/heads/rel"].clone();
        assert_ne!(main_c, rel_c);
        let tag = |s: &Structure, n: &str| s.tags[&s.assign[n]].any_of.clone();
        assert_eq!(
            tag(&s, "refs/tags/v-main"),
            BTreeSet::from([main_c.clone(), rel_c.clone()])
        );
        assert_eq!(tag(&s, "refs/tags/v-rel"), BTreeSet::from([rel_c.clone()]));
        // A reader of main only sees v-main, not v-rel.
        let main_only = acl::granted_classes(&s, &BTreeSet::from([main_c.clone()]));
        assert!(main_only.contains(&s.assign["refs/tags/v-main"]));
        assert!(!main_only.contains(&s.assign["refs/tags/v-rel"]));

        // rel is force-pushed back to a: v-rel is contained by no indexed
        // branch any more, so nobody holds its class.
        remote.set("refs/heads/rel", &a);
        let s = derive(tips(&a));
        assert!(tag(&s, "refs/tags/v-rel").is_empty());
        let everything = acl::granted_classes(&s, &s.probes.keys().cloned().collect());
        assert!(!everything.contains(&s.assign["refs/tags/v-rel"]));
        assert!(everything.contains(&s.assign["refs/tags/v-main"]));
        let pinned = tips(&b);
        let groups = BTreeMap::from([("both".to_string(), BTreeSet::from([oid(&a), oid(&b)]))]);
        let tags: Vec<_> = pinned
            .iter()
            .filter(|t| t.name.starts_with("refs/tags/"))
            .collect();
        let mut walked = 0;
        let query = |max_work, walked: &mut u64| {
            reach::mirror(
                &refs.opts,
                &remote.dir,
                &groups,
                &tags,
                walked,
                max_work,
                Instant::now(),
            )
        };
        assert!(matches!(
            query(3, &mut walked),
            Err(DeriveError::Held(StructureHold::ReachBudget { .. }))
        ));
        assert_eq!(walked, 0);
        assert_eq!(query(4, &mut walked).unwrap().len(), 2);
        assert_eq!(walked, 1);
        // One explicit root, two reachable commits. The root count fits;
        // only the bounded graph preflight can detect the overflow.
        let deeper = BTreeMap::from([("one".into(), BTreeSet::from([oid(&b)]))]);
        assert!(matches!(
            reach::mirror(
                &refs.opts,
                &remote.dir,
                &deeper,
                &[tags[1]],
                &mut walked,
                2,
                Instant::now()
            ),
            Err(DeriveError::Held(StructureHold::ReachBudget {
                walks: 1,
                work: 4
            }))
        ));
        assert_eq!(walked, 1);
        // A shallow boundary can make Git silently truncate a successful
        // walk. Refuse both a fresh traversal and digest reuse on that mirror.
        let shallow = remote.dir.join("shallow");
        std::fs::write(&shallow, format!("{b}\n")).unwrap();
        assert!(matches!(query(4, &mut walked), Err(DeriveError::Reach(_))));
        assert!(refs.check_history(&key, Instant::now()).is_err());
        assert_eq!(walked, 1);
        std::fs::remove_file(shallow).unwrap();
        assert!(refs.check_history(&key, Instant::now()).is_ok());
        assert_eq!(query(4, &mut walked).unwrap().len(), 2);
        assert_eq!(walked, 2);
        remote.set("refs/tags/v-rel", &a);
        assert!(matches!(query(4, &mut walked), Err(DeriveError::Reach(_))));
        assert_eq!(walked, 2);
        let absent = BTreeMap::from([("both".into(), BTreeSet::from([oid(&"1".repeat(40))]))]);
        assert!(matches!(
            refs.reached(&key, &absent, &tags, &mut walked, Instant::now()),
            Err(DeriveError::Reach(_))
        ));
        // An unknown mirror is an error, never "not reachable".
        let other = RepoKey::new(HostId::new("g").unwrap(), HostRepoId::new("q").unwrap());
        assert!(
            refs.reached(&other, &Default::default(), &[], &mut 0, Instant::now())
                .is_err()
        );
    }
}
