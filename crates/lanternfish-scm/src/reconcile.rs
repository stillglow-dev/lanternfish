//! The reconciler (design §6): the only thing that moves stored tips.
//!
//! For one repo it takes the mirror lease, advertises, applies the branch
//! policy, diffs against the **stored** tips (with the delete guard),
//! fetches only the refs whose local mirror tip differs, reads the local
//! tips back, and commits tips, `RefChange` outbox rows, held deletes and
//! the schedule row in one transaction (§6.5).
//!
//! Crash safety (S6) follows from the order: nothing before the commit
//! moves a stored tip, every step is idempotent against the store, and the
//! recorded tip is the oid that is **locally present** after the fetch, so
//! a stored tip always names objects the mirror has.

use std::collections::{BTreeMap, BTreeSet};
use std::time::Duration;

use crate::advertise::{Advertisement, Advertiser};
use crate::cost::{Budget, Denied, Tier};
use crate::error::HostError;
use crate::fetch::{FetchOutcome, MirrorHandle, RefFetcher, df_conflicts};
use crate::gitx::GitCred;
use crate::host::{CodeHost, GitRemote, Identity, Op};
use crate::model::{
    ChangeCause, DropReason, Oid, RefChange, RefTip, RepoKey, RepoMeta, UnixMillis,
    has_control_byte,
};
use crate::policy::{EvalError, EvalInput, PolicySet};
use crate::store::{
    HeadUpdate, RefBatch, RepoRecord, RepoState, ScheduleRow, Store, StoreError, TipUpdate,
};

/// Delete-guard and retry settings (design §6.3).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ReconcileConfig {
    /// Deletes above this fraction of the stored refs are suspect...
    pub delete_fraction: f64,
    /// ...when there are also more than this many.
    pub delete_min: usize,
    /// A held delete is applied once it has been seen for this long.
    pub confirm_gap: Duration,
    /// Advertise-and-fetch attempts per reconcile (a ref deleted between
    /// advertise and fetch fails the whole fetch; one re-advertise usually
    /// settles it).
    pub attempts: u32,
    /// How long a git-level throttle (HTTP 429, no `Retry-After` visible
    /// through git) blocks the operation's buckets.
    pub throttle_default: Duration,
    /// R83 §3.5: the longest a quiet poll may skip the gate G against a
    /// listing confirmation; past it G runs anyway (`confirm_lag_max_s`).
    pub confirm_lag_max: Duration,
}

impl Default for ReconcileConfig {
    fn default() -> Self {
        Self {
            delete_fraction: 0.5,
            delete_min: 10,
            confirm_gap: Duration::from_secs(60),
            attempts: 2,
            throttle_default: Duration::from_secs(60),
            confirm_lag_max: Duration::from_secs(3600),
        }
    }
}

/// Why an advertisement's deletes were held.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Suspect {
    TooManyDeletes,
    DefaultBranchAbsent,
    EmptyAdvertisement,
}

/// Facts the schedule needs before the commit (so its row commits with
/// the tips).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CommitFacts {
    /// Number of stored refs that move in this commit.
    pub changes: usize,
    pub now: UnixMillis,
    /// R83 §3.5: the time of the last advertisement taken while the
    /// location was confirmed: `now` when a location check passed in the
    /// attempt (or the host has none), else the listing confirmation's
    /// `t` (a quiet poll that skipped G).
    pub confirmed_at: UnixMillis,
}

/// What one reconcile did.
#[derive(Debug, Clone, PartialEq)]
pub enum Outcome {
    Committed {
        changes: Vec<RefChange>,
        /// Deletes held by the guard (stored tips kept).
        held: Vec<String>,
        suspect: Option<Suspect>,
        /// Advertised refs not selected (by reason), recorded for S5.
        dropped: usize,
        protocol_version: Option<u8>,
        /// The advertisement was over a cap (R49): new refs were dropped
        /// unrecorded and the `ref_cap` hold is set.
        over_cap: bool,
    },
    /// The budget refused a request; nothing moved. Retry at `denied.retry_at`.
    Deferred { denied: Denied },
    /// The repo went over its mirror cap and was quarantined.
    Quarantined { reason: String },
    /// The repo is not active (quarantined, unsynced, suspended, gone).
    Skipped { state: RepoState },
}

/// R53: why a reconcile is held when its mirror cannot store ref names that
/// differ only in case or normalization (a folding filesystem, and neither
/// `git refs migrate` nor re-creating the mirror as reftable worked). Fixed
/// text: no ref or repo name. The operator log (`mirror_ref_format_failed`)
/// has the step and git's scrubbed error.
pub const LOSSY_MIRROR_HOLD: &str = "the mirror cannot store ref names that differ only in case: \
     its filesystem folds case, and switching it to the reftable ref format failed (by `git refs \
     migrate` and by re-creating the mirror); see the operator log (mirror_ref_format_failed)";

/// Reconcile errors. None of them moves a stored tip.
#[derive(Debug, thiserror::Error)]
pub enum ReconcileError {
    #[error(transparent)]
    Host(#[from] HostError),
    #[error(transparent)]
    Store(#[from] StoreError),
    #[error("policy: {0}")]
    Policy(#[from] EvalError),
    #[error("cost model: {0}")]
    Cost(#[from] crate::cost::CostError),
    #[error("unknown repo {0}")]
    UnknownRepo(String),
    /// The repo belongs to another host. Nothing was touched: no mirror,
    /// no store write, no git process (its credential would go to the
    /// other host's server).
    #[error("repo {repo} is not on host {host}")]
    WrongHost { repo: String, host: String },
}

/// Step boundaries of a reconcile (design §6.5), for kill-injection tests
/// and tracing. The hook runs after the named step completes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Step {
    /// Step 1: the mirror lease is held.
    Locked,
    /// Step 2: the advertisement is read.
    Advertised,
    /// Step 5: the changed refs are fetched (local refs moved, store not).
    Fetched,
    /// Step 7: local deletes are applied (store not yet committed).
    LocalDeleted,
    /// Step 8: tips and outbox rows are committed.
    Committed,
}

impl Step {
    pub const ALL: [Step; 5] = [
        Self::Locked,
        Self::Advertised,
        Self::Fetched,
        Self::LocalDeleted,
        Self::Committed,
    ];
}

/// Everything a reconcile needs besides the store and budget.
pub struct Reconciler<'a> {
    pub host: &'a dyn CodeHost,
    pub identity: &'a Identity,
    pub policy: &'a PolicySet,
    pub advertiser: &'a dyn Advertiser,
    pub fetcher: &'a dyn RefFetcher,
    pub cred: GitCred,
    pub cfg: ReconcileConfig,
    /// Called at each [`Step`] boundary (tests inject crashes here).
    pub hook: Option<&'a (dyn Fn(Step) + Sync)>,
    /// Open-PR source branches, for policies with `open_pr_sources`.
    /// `None`: unknown (stored branches such a policy would drop as not
    /// included are kept instead).
    pub pr_sources: Option<&'a dyn PrSources>,
    /// Confirms, before the advertisement and again after a fetch, that
    /// the git URL still serves this repo (hosts whose clone URL is
    /// addressed by name, `scm-github.md` §5.5). `None`: no check.
    pub location: Option<&'a dyn GitLocation>,
}

impl std::fmt::Debug for Reconciler<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Reconciler")
            .field("host", self.host.id())
            .field("cfg", &self.cfg)
            .finish_non_exhaustive()
    }
}

/// Open-PR source branches for the policy's `open_pr_sources` (design
/// §10.2 step 4), from REST metadata (`CodeHost::list_prs`) or a cache of
/// it. A seam so the sync loop can serve it from wherever it keeps PR
/// state; the reconciler charges `Op::ListPrs` before each call.
pub trait PrSources: Send + Sync {
    /// Full `refs/heads/*` names of the source branches of open PRs in the
    /// same repo. `Ok(None)`: not known right now.
    fn open_pr_sources(&self, repo: &RepoMeta) -> Result<Option<Vec<String>>, HostError>;
}

/// A host's check that the name-addressed git URL `url` still serves the
/// repository `repo.key` names (same numeric id, inside the configured
/// scope), from REST metadata. A seam like [`PrSources`]; the reconciler
/// charges `Op::GetRepo` before each call. Any error refuses the attempt:
/// nothing is advertised, or nothing fetched is committed (a deleted and
/// re-created name, or a reclaimed organisation login, would otherwise
/// put another repository's refs under this repo's grants).
pub trait GitLocation: Send + Sync {
    fn confirm_location(&self, repo: &RepoMeta, url: &str) -> Result<(), HostError>;
    /// R83 §3.1: the last poll at or before a fresh, complete listing
    /// that confirmed `url` for `repo`, if any. `Some` lets the reconciler
    /// skip the check before the advertisement (G) on a repo that is not
    /// suspect. Only that check: every check after the advertisement still
    /// runs. `None` (the default): always check.
    fn confirmed_since(&self, _repo: &RepoMeta, _url: &str) -> Option<UnixMillis> {
        None
    }
    /// R83 §3.1 (f): drop any confirmation of `repo`. Called when an
    /// attempt fails or any check does not end `Ok`.
    fn evict(&self, _repo: &RepoMeta) {}
}

/// One attempt's location bookkeeping (R83).
#[derive(Debug, Default)]
struct AttemptState {
    /// `GetRepo` reads whose metered cost is already reserved (§3.4).
    reads: u32,
    /// Advertisements (R) whose metered cost is already reserved.
    adverts: u32,
    /// The fetch's metered cost is already reserved.
    fetch: bool,
    /// A location check passed in this attempt.
    checked: bool,
    /// A check ended without `Ok`, or the pin or R refused: the repo's
    /// listing confirmation is evicted.
    evict: bool,
}

/// One policy evaluation with the reconciler's adjustments.
struct Selected {
    desired: BTreeMap<String, RefTip>,
    dropped: BTreeMap<String, DropReason>,
    needs_tip_time: Vec<String>,
    max_mirror_bytes: Option<u64>,
}

/// A [`RepoMeta`] view of a stored repo.
pub fn meta_of(r: &RepoRecord) -> RepoMeta {
    RepoMeta {
        key: r.key.clone(),
        repo_id: r.repo_id.clone(),
        clone_url: r.clone_url.clone(),
        default_branch: r.default_branch.clone(),
        visibility: r.visibility,
        archived: r.archived,
        disabled: r.disabled,
        fork_of: r.fork_of.clone(),
        repository_access_private: false,
        guest_audience: Default::default(),
        etag: None,
        updated_at: None,
    }
}

fn secs(t: UnixMillis) -> f64 {
    t.0 as f64 / 1000.0
}

/// The diff of desired against stored (design §6.3), before fetching.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Diff {
    /// Creates and updates, by name, with the advertised tip.
    pub upserts: BTreeMap<String, RefTip>,
    /// Deletes to apply now, with the drop reason (`None`: gone from the
    /// advertisement).
    pub deletes: BTreeMap<String, Option<DropReason>>,
    /// Deletes the guard holds, with their first-seen time.
    pub held: BTreeMap<String, UnixMillis>,
    pub suspect: Option<Suspect>,
}

/// Compute the diff with the delete guard. Pure.
#[allow(clippy::too_many_arguments)]
pub fn diff(
    desired: &BTreeMap<String, RefTip>,
    dropped: &BTreeMap<String, DropReason>,
    stored: &BTreeMap<String, RefTip>,
    advertised: &BTreeSet<String>,
    default_branch: Option<&str>,
    holds: &BTreeMap<String, UnixMillis>,
    cfg: &ReconcileConfig,
    now: UnixMillis,
) -> Diff {
    let mut d = Diff::default();
    for (n, t) in desired {
        if stored.get(n) != Some(t) {
            d.upserts.insert(n.clone(), t.clone());
        }
    }
    let deletes: Vec<&String> = stored
        .keys()
        .filter(|n| !desired.contains_key(*n))
        .collect();
    d.suspect = if !stored.is_empty() && advertised.is_empty() {
        Some(Suspect::EmptyAdvertisement)
    } else if !stored.is_empty() && default_branch.is_some_and(|b| !advertised.contains(b)) {
        Some(Suspect::DefaultBranchAbsent)
    } else if deletes.len() > cfg.delete_min
        && deletes.len() as f64 > cfg.delete_fraction * stored.len() as f64
    {
        Some(Suspect::TooManyDeletes)
    } else {
        None
    };
    let gap = i64::try_from(cfg.confirm_gap.as_millis()).unwrap_or(i64::MAX);
    for n in deletes {
        let reason = dropped.get(n).copied();
        if d.suspect.is_none() {
            d.deletes.insert(n.clone(), reason);
            continue;
        }
        let first = holds.get(n).copied().unwrap_or(now);
        if now.0.saturating_sub(first.0) >= gap {
            d.deletes.insert(n.clone(), reason);
        } else {
            d.held.insert(n.clone(), first);
        }
    }
    d
}

impl Reconciler<'_> {
    fn step(&self, s: Step) {
        if let Some(h) = self.hook {
            h(s);
        }
    }

    fn charge(
        &self,
        budget: &mut Budget,
        tier: Tier,
        op: Op,
        now: UnixMillis,
    ) -> Result<Option<Denied>, ReconcileError> {
        let cost = self.host.cost(&op);
        match budget.try_charge(tier, &cost, secs(now))? {
            Ok(()) => {
                // Git subprocesses are synchronous: release concurrency
                // slots once the call returns (callers hold no slot across
                // a reconcile).
                Ok(None)
            }
            Err(d) => Ok(Some(d)),
        }
    }

    fn release(&self, budget: &mut Budget, tier: Tier, op: Op) {
        budget.release(tier, &self.host.cost(&op));
    }

    /// Open-PR sources for a policy that wants them, and whether they are
    /// unknown. Never fails the reconcile: a denied charge, a throttle or
    /// a host error makes them unknown (fail toward indexing).
    fn open_pr_sources(
        &self,
        budget: &mut Budget,
        tier: Tier,
        meta: &RepoMeta,
        now: UnixMillis,
    ) -> Result<(Vec<String>, bool), ReconcileError> {
        let Some(p) = self.pr_sources else {
            return Ok((Vec::new(), true));
        };
        if self.charge(budget, tier, Op::ListPrs, now)?.is_some() {
            return Ok((Vec::new(), true));
        }
        let r = p.open_pr_sources(meta);
        self.release(budget, tier, Op::ListPrs);
        Ok(match r {
            Ok(Some(v)) => (v, false),
            Ok(None) => (Vec::new(), true),
            Err(HostError::Throttled { retry_after, .. }) => {
                let d = retry_after.unwrap_or(self.cfg.throttle_default);
                for (b, _) in &self.host.cost(&Op::ListPrs).0 {
                    budget.throttle(b, d, secs(now));
                }
                (Vec::new(), true)
            }
            Err(_) => (Vec::new(), true),
        })
    }

    /// Charge `op`, or only its concurrency slots when its metered cost
    /// was reserved (`reserved` counts down) (R83 §3.4).
    fn charge_reserved(
        &self,
        budget: &mut Budget,
        tier: Tier,
        op: Op,
        now: UnixMillis,
        reserved: &mut u32,
    ) -> Result<Option<Denied>, ReconcileError> {
        let cost = self.host.cost(&op);
        let cost = if *reserved > 0 {
            *reserved -= 1;
            budget.concurrency_part(&cost)
        } else {
            cost
        };
        Ok(budget.try_charge(tier, &cost, secs(now))?.err())
    }

    /// The location check, charged as `Op::GetRepo` (from the reservation
    /// when one is held). `Ok(Some(o))`: stop with `o` (a denied charge or
    /// a throttle defers the repo); `Err`: the check refused (the attempt
    /// fails, nothing is committed). Anything but a pass marks the repo
    /// for eviction (R83 §3.1 (f)).
    fn confirm_location(
        &self,
        budget: &mut Budget,
        tier: Tier,
        meta: &RepoMeta,
        url: &str,
        now: UnixMillis,
        st: &mut AttemptState,
    ) -> Result<Option<Outcome>, ReconcileError> {
        let Some(l) = self.location else {
            return Ok(None);
        };
        if let Some(denied) = self.charge_reserved(budget, tier, Op::GetRepo, now, &mut st.reads)? {
            st.evict = true;
            return Ok(Some(Outcome::Deferred { denied }));
        }
        let r = l.confirm_location(meta, url);
        self.release(budget, tier, Op::GetRepo);
        match r {
            Ok(()) => {
                st.checked = true;
                Ok(None)
            }
            Err(HostError::Throttled { retry_after, .. }) => {
                st.evict = true;
                Ok(Some(self.throttled(budget, Op::GetRepo, retry_after, now)))
            }
            Err(e) => {
                st.evict = true;
                Err(e.into())
            }
        }
    }

    /// R (R83 §3.6): advertise again after the last check that gates a
    /// write, and require the same names and oids, `HEAD`, `over_cap` and
    /// invalid names as the advertisement the attempt used. A URL that
    /// served another repository at the first advertisement and this one
    /// again at the check fails here. `Ok(Some(o))`: stop with `o` (a
    /// throttle); `Err`: refused. Hosts without a location check skip it.
    #[allow(clippy::too_many_arguments)]
    fn readvertise(
        &self,
        budget: &mut Budget,
        tier: Tier,
        remote: &GitRemote,
        cred: &GitCred,
        known: &std::sync::Arc<BTreeSet<String>>,
        first: &Advertisement,
        now: UnixMillis,
        st: &mut AttemptState,
    ) -> Result<Option<Outcome>, ReconcileError> {
        if self.location.is_none() {
            return Ok(None);
        }
        if let Some(denied) =
            self.charge_reserved(budget, tier, Op::Advertise, now, &mut st.adverts)?
        {
            st.evict = true;
            return Ok(Some(Outcome::Deferred { denied }));
        }
        let again = self.advertiser.advertise(remote, cred, known);
        self.release(budget, tier, Op::Advertise);
        let again = match again {
            Ok(a) => a,
            Err(HostError::Throttled { retry_after, .. }) => {
                st.evict = true;
                return Ok(Some(self.throttled(
                    budget,
                    Op::Advertise,
                    retry_after,
                    now,
                )));
            }
            Err(e) => {
                st.evict = true;
                return Err(e.into());
            }
        };
        if again.tips != first.tips
            || again.head != first.head
            || again.over_cap != first.over_cap
            || again.invalid != first.invalid
        {
            st.evict = true;
            // No ref name (R43): the operator log has the repo.
            return Err(HostError::Transient {
                detail:
                    "the advertisement changed during the attempt; retrying with a location check"
                        .into(),
            }
            .into());
        }
        Ok(None)
    }

    /// The host throttled `op`: block every bucket it charges until the
    /// delay passes (so the rest of the tier defers in `try_charge`
    /// without contacting the host, design §7.1), and defer this repo.
    /// No immediate re-attempt.
    fn throttled(
        &self,
        budget: &mut Budget,
        op: Op,
        retry_after: Option<Duration>,
        now: UnixMillis,
    ) -> Outcome {
        let d = retry_after.unwrap_or(self.cfg.throttle_default);
        let cost = self.host.cost(&op);
        for (b, _) in &cost.0 {
            budget.throttle(b, d, secs(now));
        }
        let bucket = cost
            .0
            .first()
            .map(|(b, _)| b.clone())
            .unwrap_or_else(|| crate::error::BucketId(crate::gitx::GIT_THROTTLE_BUCKET.into()));
        Outcome::Deferred {
            denied: Denied {
                bucket,
                retry_at: Some(secs(now) + d.as_secs_f64()),
                throttled: true,
                held: false,
            },
        }
    }

    /// Reconcile one repo. `plan` computes the schedule row committed with
    /// the tips (return `None` to leave the schedule alone).
    #[allow(clippy::too_many_arguments)]
    pub fn reconcile(
        &self,
        store: &mut Store,
        budget: &mut Budget,
        key: &RepoKey,
        cause: ChangeCause,
        tier: Tier,
        now: UnixMillis,
        plan: &mut dyn FnMut(&CommitFacts) -> Option<ScheduleRow>,
    ) -> Result<Outcome, ReconcileError> {
        // First, before any mirror, store or git work: this reconciler's
        // adapter, identity, policy and credential belong to one host.
        if &key.host != self.host.id() {
            return Err(ReconcileError::WrongHost {
                repo: key.encode(),
                host: self.host.id().to_string(),
            });
        }
        let rec = store
            .repo(key)?
            .ok_or_else(|| ReconcileError::UnknownRepo(key.encode()))?;
        if rec.state != RepoState::Active {
            return Ok(Outcome::Skipped { state: rec.state });
        }
        if self.host.skip_reconcile(&meta_of(&rec)) {
            // D37: a skip the store does not otherwise record is persisted
            // so the serve role can name the frozen content.
            if let Some(c) = self.host.skip_cause(&meta_of(&rec)) {
                store.set_sync_hold(key, c, now)?;
            }
            return Ok(Outcome::Skipped { state: rec.state });
        }
        let m = self.fetcher.ensure_mirror(key)?;
        if rec.mirror_path.as_deref() != Some(m.dir.as_path()) {
            store.set_mirror_path(key, &m.dir)?;
        }
        let _lock = self.fetcher.lock(&m)?;
        self.step(Step::Locked);
        let meta = meta_of(&rec);
        let remote = self.host.git_remote(&meta, self.identity)?;

        let mut attempt = 0;
        // R83 §3.1: an earlier failed attempt makes the next one run G.
        let mut failed_before = false;
        loop {
            attempt += 1;
            let mut st = AttemptState::default();
            let r = self.attempt(
                store,
                budget,
                &rec,
                &meta,
                &m,
                &remote,
                cause,
                tier,
                now,
                plan,
                failed_before,
                &mut st,
            );
            if (st.evict || r.is_err())
                && let Some(l) = self.location
            {
                l.evict(&meta);
            }
            match r {
                Err(ReconcileError::Host(HostError::Transient { .. }))
                    if attempt < self.cfg.attempts.max(1) =>
                {
                    failed_before = true;
                    continue;
                }
                other => return other,
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn attempt(
        &self,
        store: &mut Store,
        budget: &mut Budget,
        rec: &RepoRecord,
        meta: &RepoMeta,
        m: &MirrorHandle,
        remote: &GitRemote,
        cause: ChangeCause,
        tier: Tier,
        now: UnixMillis,
        plan: &mut dyn FnMut(&CommitFacts) -> Option<ScheduleRow>,
        failed_before: bool,
        st: &mut AttemptState,
    ) -> Result<Outcome, ReconcileError> {
        let key = &rec.key;
        let url = remote.url.as_str();
        // G (R83 §3.1). The URL still serves this repo (a name-addressed
        // clone URL may now name another repository), before any git
        // exchange, unless a fresh complete listing confirmed it and the
        // repo is not suspect (no failure since its last success, none in
        // this reconcile). The invariant: a cached confirmation only ever
        // replaces this check; P, 5a, the early returns and 5c are never
        // answered from it. Past `confirm_lag_max` G runs anyway, so the
        // confirmed time a quiet poll records never lags far (§3.5).
        let since = match self.location {
            Some(l) if !failed_before && store.schedule_failures(key)? == 0 => {
                let lag = i64::try_from(self.cfg.confirm_lag_max.as_millis()).unwrap_or(i64::MAX);
                l.confirmed_since(meta, url)
                    .filter(|t| now.0.saturating_sub(t.0) <= lag)
            }
            _ => None,
        };
        let g_ran = self.location.is_some() && since.is_none();
        if g_ran && let Some(o) = self.confirm_location(budget, tier, meta, url, now, st)? {
            return Ok(o);
        }
        // The credential for this attempt: the host's per-repo one where it
        // has one (an expiring App token, `scm-github.md` §5.5), else the
        // loop's. Resolved once, used for the advertisement and the fetch.
        let cred = match self.host.git_cred_for(meta, self.identity)? {
            Some(c) => c,
            None => self.cred.clone(),
        };
        // 2. Advertise (charged first, S8).
        if let Some(denied) = self.charge(budget, tier, Op::Advertise, now)? {
            return Ok(Outcome::Deferred { denied });
        }
        // The refs the store holds: over an advertisement cap they keep
        // updating, and every other ref is dropped (R49). Kept for R.
        let stored = store.ref_tips(key)?;
        let known = std::sync::Arc::new(stored.keys().cloned().collect::<BTreeSet<String>>());
        let adv: Result<Advertisement, HostError> =
            self.advertiser.advertise(remote, &cred, &known);
        self.release(budget, tier, Op::Advertise);
        let adv = match adv {
            Err(HostError::Throttled { retry_after, .. }) => {
                return Ok(self.throttled(budget, Op::Advertise, retry_after, now));
            }
            other => other?,
        };
        self.step(Step::Advertised);

        // 3. Policy, with its inputs: tip times known without fetching
        // (refs the mirror holds at the advertised tip, and dropped refs
        // whose time was recorded at an unchanged oid) and open-PR
        // source branches.
        // R53: the mirror must store every ref name losslessly before any
        // ref is selected: refs that differ only in case (or normalization)
        // must never decide what happens to another ref, since one of them
        // may be hidden from a reader who sees the other. Asked on every
        // reconcile, whatever refs exist; a mirror that cannot is held
        // (retried with backoff) with a reason that names no ref.
        if !self.fetcher.ensure_lossless_refs(m)? {
            return Err(HostError::Transient {
                detail: LOSSY_MIRROR_HOLD.into(),
            }
            .into());
        }
        let local = self.fetcher.local_tips(m)?;
        let dropped_info = store.dropped_ref_info(key)?;
        let pol = self.policy.select(meta);
        // R47: no `max_refs` cut on a host with per-ref read, so no times
        // are wanted for it there.
        let wants_times = pol.active_within.is_some()
            || (pol.max_refs.is_some() && crate::policy::ref_caps_apply(self.host.caps().kind));
        let mut times: BTreeMap<String, UnixMillis> = BTreeMap::new();
        if wants_times {
            let present: Vec<String> = adv
                .tips
                .iter()
                .filter(|t| local.get(&t.name).map(|l| &l.tip) == Some(*t))
                .map(|t| t.name.clone())
                .collect();
            times.extend(self.fetcher.tip_times(m, &present)?);
            for t in &adv.tips {
                if let Some(dr) = dropped_info.get(&t.name)
                    && dr.oid.as_ref() == Some(&t.oid)
                    && let Some(at) = dr.tip_time
                {
                    times.entry(t.name.clone()).or_insert(at);
                }
            }
        }
        // A tag already found to name a non-commit, at the same oid, is
        // not fetched again just to be dropped again.
        let known_not_commit: BTreeSet<String> = adv
            .tips
            .iter()
            .filter(|t| {
                dropped_info.get(&t.name).is_some_and(|dr| {
                    dr.reason == DropReason::NotCommit && dr.oid.as_ref() == Some(&t.oid)
                })
            })
            .map(|t| t.name.clone())
            .collect();
        let (prs, prs_unknown) = if pol.open_pr_sources {
            self.open_pr_sources(budget, tier, meta, now)?
        } else {
            (Vec::new(), false)
        };
        let advertised_by_name: BTreeMap<&str, &RefTip> =
            adv.tips.iter().map(|t| (t.name.as_str(), t)).collect();
        let select = |times: &BTreeMap<String, UnixMillis>,
                      defer: bool|
         -> Result<Selected, ReconcileError> {
            let input = EvalInput {
                host_kind: self.host.caps().kind,
                repo: meta,
                advertised: &adv.tips,
                head_target: adv.head.as_deref(),
                open_pr_sources: &prs,
                tip_times: times,
                now,
            };
            let sel = if defer {
                self.policy.evaluate_deferring(&input)?
            } else {
                self.policy.evaluate(&input)?
            };
            let mut desired: BTreeMap<String, RefTip> = sel
                .selected
                .iter()
                .map(|t| (t.name.clone(), t.clone()))
                .collect();
            let mut dropped: BTreeMap<String, DropReason> = sel.dropped.iter().cloned().collect();
            for (n, r) in &adv.invalid {
                dropped.insert(n.clone(), *r);
            }
            // Open-PR sources unknown (no provider, or it failed): a stored
            // branch the policy would now drop as not included may be a PR
            // source; keep indexing it rather than delete it.
            if prs_unknown {
                let keep: Vec<String> = dropped
                    .iter()
                    .filter(|(n, r)| {
                        **r == DropReason::NotIncluded
                            && n.starts_with("refs/heads/")
                            && stored.contains_key(*n)
                    })
                    .map(|(n, _)| n.clone())
                    .collect();
                for n in keep {
                    if let Some(t) = advertised_by_name.get(n.as_str()) {
                        dropped.remove(&n);
                        desired.insert(n, (*t).clone());
                    }
                }
            }
            for n in &known_not_commit {
                if desired.remove(n).is_some() {
                    dropped.insert(n.clone(), DropReason::NotCommit);
                }
            }
            // Refs that differ only in case are all kept: the mirror stores
            // every name losslessly (`ensure_lossless_refs` above), so no
            // ref is ever dropped for another's name (R53; `CaseCollision`
            // is no longer produced).
            Ok(Selected {
                desired,
                dropped,
                needs_tip_time: sel.needs_tip_time,
                max_mirror_bytes: sel.max_mirror_bytes,
            })
        };
        let first = select(&times, wants_times)?;
        let mut desired = first.desired;
        let mut dropped = first.dropped;

        // 5. Fetch every desired ref the mirror does not hold at the
        // advertised tip (also repairs a mirror ref a killed run moved).
        let to_fetch: Vec<String> = desired
            .iter()
            .filter(|(n, t)| local.get(*n).map(|l| &l.tip) != Some(*t))
            .map(|(n, _)| n.clone())
            .collect();
        if !to_fetch.is_empty() {
            // R83 §3.4: one all-or-nothing reservation before any fetch:
            // P's read when G was skipped, the read after the fetch, the
            // fetch, and R's advertisement. Denied: defer before P and the
            // fetch, so a tight budget never spends P and then defers.
            if self.location.is_some() {
                let reads = if g_ran { 1 } else { 2 };
                let mut costs = vec![self.host.cost(&Op::Fetch), self.host.cost(&Op::Advertise)];
                costs.extend((0..reads).map(|_| self.host.cost(&Op::GetRepo)));
                let sum = budget.metered_sum(&costs);
                if let Err(denied) = budget.try_charge(tier, &sum, secs(now))? {
                    // Review M-1 (§3.1 f): with G skipped, this denial is
                    // P's, so the confirmation goes and the next poll
                    // checks before it advertises.
                    if !g_ran {
                        st.evict = true;
                    }
                    return Ok(Outcome::Deferred { denied });
                }
                st.reads = reads;
                st.adverts = 1;
                st.fetch = true;
            }
            // P (R83 §3.2): G was skipped, so the location is checked after
            // the advertisement and before the first git side effect.
            if !g_ran && let Some(o) = self.confirm_location(budget, tier, meta, url, now, st)? {
                return Ok(o);
            }
            // R61 B2 (accepted): these names come from an advertisement
            // not yet confirmed by 5a, and must go before the fetch (git
            // cannot fetch a ref while a directory/file-conflicting one
            // exists). Only mirror refs are deleted, never a stored tip; no
            // read is served from a mirror ref, and a ref deleted for a URL
            // that turned is fetched again at the next confirmed attempt.
            // With a location check, G or P has passed by now.
            let conflicts = df_conflicts(local.keys(), &to_fetch);
            self.fetcher.delete_local_refs(m, &conflicts)?;
            let mut fetch_reserved = u32::from(st.fetch);
            if let Some(denied) =
                self.charge_reserved(budget, tier, Op::Fetch, now, &mut fetch_reserved)?
            {
                return Ok(Outcome::Deferred { denied });
            }
            let max = first.max_mirror_bytes.unwrap_or(u64::MAX);
            let res = self
                .fetcher
                .fetch_refs_for(m, meta, url, &to_fetch, &cred, max);
            self.release(budget, tier, Op::Fetch);
            let res = match res {
                Err(HostError::Throttled { retry_after, .. }) => {
                    return Ok(self.throttled(budget, Op::Fetch, retry_after, now));
                }
                Err(HostError::ObjectCheck { msg_id, object }) => {
                    // TM-G8: git refused the pack before any ref moved.
                    // Record and disclose it; the stored tips keep serving.
                    // The caller backs off (`plan_failure`); the budget is
                    // not throttled (a content fault, not a rate limit).
                    // R61 B2: the record names advertised refs, so the URL
                    // must still have served this repo (as 5a, below).
                    if let Some(o) = self.confirm_location(budget, tier, meta, url, now, st)? {
                        return Ok(o);
                    }
                    if let Some(o) =
                        self.readvertise(budget, tier, remote, &cred, &known, &adv, now, st)?
                    {
                        return Ok(o);
                    }
                    let advertised: BTreeMap<String, String> = to_fetch
                        .iter()
                        .filter_map(|n| Some((n.clone(), desired.get(n)?.oid.as_str().to_string())))
                        .collect();
                    let never: Vec<(String, Option<Oid>)> = to_fetch
                        .iter()
                        .filter(|n| !stored.contains_key(*n))
                        .map(|n| (n.clone(), desired.get(n).map(|t| t.oid.clone())))
                        .collect();
                    store.record_sync_error(key, &msg_id, &object, &advertised, &never, now)?;
                    return Err(HostError::ObjectCheck { msg_id, object }.into());
                }
                other => other?,
            };
            if let FetchOutcome::OverCap(reason) = res {
                // R61 B2: a quarantine records advertised names and the
                // repo's state, so it is bracketed like 5a: another
                // repository's size never quarantines this one.
                let after = self.confirm_location(budget, tier, meta, url, now, st);
                let after = match after {
                    Ok(None) => {
                        self.readvertise(budget, tier, remote, &cred, &known, &adv, now, st)
                    }
                    other => other,
                };
                if !matches!(after, Ok(None)) {
                    self.fetcher.delete_local_refs(m, &to_fetch)?;
                    return after.map(|o| o.expect("not None"));
                }
                return self.quarantine(store, key, &stored, &desired, reason, now);
            }
            // The pin (R83 §3.6, R-1): the fetch takes refs by name, so
            // every fetched ref must be at the oid the advertisement gave
            // it. Otherwise the URL served other content at the fetch (or
            // a push landed after the advertisement): what was fetched is
            // dropped, nothing is written, and the retry runs G.
            if self.location.is_some() {
                let fetched = self.fetcher.local_tips(m)?;
                if to_fetch
                    .iter()
                    .any(|n| fetched.get(n).map(|l| &l.tip) != desired.get(n))
                {
                    self.fetcher.delete_local_refs(m, &to_fetch)?;
                    st.evict = true;
                    return Err(HostError::Transient {
                        detail: "a fetched ref is not at the advertised oid; retrying with a location check"
                            .into(),
                    }
                    .into());
                }
            }
            // 5a. Bracket the git exchange: the URL still serves this repo
            // after the fetch, or what was fetched is dropped from the
            // mirror's refs and nothing is committed. Then R, before any
            // write (step 7's deletes, the drop records, the commit).
            let after = self.confirm_location(budget, tier, meta, url, now, st);
            let after = match after {
                Ok(None) => self.readvertise(budget, tier, remote, &cred, &known, &adv, now, st),
                other => other,
            };
            if !matches!(after, Ok(None)) {
                self.fetcher.delete_local_refs(m, &to_fetch)?;
                return after.map(|o| o.expect("not None"));
            }
        }
        // 5b. Times the fetch made readable settle the deferred parts of
        // the policy (design §10.2 step 5); the result is a subset of what
        // was fetched, and refs it drops lose their local ref in step 7.
        if !first.needs_tip_time.is_empty() {
            let local = self.fetcher.local_tips(m)?;
            let readable: Vec<String> = first
                .needs_tip_time
                .iter()
                .filter(|n| local.get(*n).map(|l| &l.tip) == desired.get(*n))
                .cloned()
                .collect();
            times.extend(self.fetcher.tip_times(m, &readable)?);
            let second = select(&times, false)?;
            desired = second.desired;
            dropped = second.dropped;
        }

        // 4. Diff the final selection against the store, with the delete
        // guard (pure; nothing has moved a stored tip yet).
        let holds = store.delete_holds(key)?;
        let advertised: BTreeSet<String> = adv.tips.iter().map(|t| t.name.clone()).collect();
        let default_branch = rec.default_branch.as_deref().or(adv.head.as_deref());
        let d = diff(
            &desired,
            &dropped,
            &stored,
            &advertised,
            default_branch,
            &holds,
            &self.cfg,
            now,
        );

        self.step(Step::Fetched);

        // 6. Read back what is locally present.
        let local = self.fetcher.local_tips(m)?;
        let mut updates = Vec::new();
        let mut not_commit = Vec::new();
        for n in desired.keys() {
            let Some(l) = local.get(n) else {
                // No ref name, by the R43 rule: the detail reaches only the
                // operator log (`schedule.last_error`, read by the startup
                // events, and `reconcile_failed`); no reader-facing state
                // carries error text (R53 review 2 L4).
                return Err(HostError::Transient {
                    detail: "a selected ref is missing from the mirror after fetch".into(),
                }
                .into());
            };
            if !l.is_commit {
                not_commit.push(n.clone());
                if stored.contains_key(n) && !d.deletes.contains_key(n) {
                    updates.push(TipUpdate {
                        name: n.clone(),
                        expected_old: stored.get(n).cloned(),
                        new: None,
                        reason: Some(DropReason::NotCommit),
                    });
                }
                dropped.insert(n.clone(), DropReason::NotCommit);
                continue;
            }
            if stored.get(n) != Some(&l.tip) {
                updates.push(TipUpdate {
                    name: n.clone(),
                    expected_old: stored.get(n).cloned(),
                    new: Some(l.tip.clone()),
                    reason: None,
                });
            }
        }
        // Dropped refs that never had a tip are recorded for S5.
        let fresh_drops: Vec<(String, Option<Oid>, DropReason)> = dropped
            .iter()
            .filter(|(n, _)| !stored.contains_key(*n))
            .map(|(n, r)| {
                let oid = adv
                    .tips
                    .iter()
                    .find(|t| &t.name == n)
                    .map(|t| t.oid.clone());
                (n.clone(), oid, *r)
            })
            .collect();
        // Default-branch moves are repo events (design §6.3), committed
        // with the tips as a compare-and-set of that one column. Only an
        // unknown default, or a repo whose HEAD is authoritative, follows
        // the advertisement; elsewhere inventory owns it.
        let head = adv
            .head
            .as_ref()
            .filter(|h| rec.default_branch.as_ref() != Some(*h))
            .filter(|_| rec.default_branch.is_none() || self.host.head_is_authoritative(meta))
            // R49: over an advertisement cap, a target that was not kept
            // (a new ref) is not followed: the default would name a ref
            // the store does not hold, and the indexer's default hold
            // would freeze the whole repo. The old default stays until a
            // run under the caps.
            .filter(|h| !adv.over_cap || adv.tips.iter().any(|t| &t.name == *h))
            .map(|h| HeadUpdate {
                expected: rec.default_branch.clone(),
                new: h.clone(),
            });
        // 5c. R61 B2: nothing derived from the advertisement is written
        // unless the URL still served this repo after it was read. 5a
        // covers an attempt that fetched; one that fetched nothing but
        // would still write (moved or deleted tips, held deletes, newly
        // dropped names, a default-branch move, a ref-cap marker) is
        // checked here. A quiet poll (the same tips, the same dropped
        // names as recorded) costs no second read; a repo with a delete
        // hold, or over an advertisement cap, reads twice at every poll
        // while that lasts (both rewrite their state at each commit).
        let new_drops = fresh_drops.iter().any(|(n, oid, r)| {
            dropped_info
                .get(n)
                .is_none_or(|k| k.oid != *oid || k.reason != *r)
        });
        // R83 §3.3: also every stored state the commit clears: an open
        // sync error, a sync hold (cleared unless over a cap again), and
        // the delete holds (replaced). A quiet attempt that skipped G has
        // no other check, so it must not clear them unchecked.
        let clears = store.sync_error(key)?.is_some()
            || (!adv.over_cap && store.has_sync_hold(key)?)
            || !holds.is_empty();
        let writes = !updates.is_empty()
            || !d.deletes.is_empty()
            || !d.held.is_empty()
            || new_drops
            || head.is_some()
            || adv.over_cap
            || clears;
        if to_fetch.is_empty() && writes && self.location.is_some() {
            // 5c and R, reserved together, all or nothing (§3.4).
            let sum =
                budget.metered_sum(&[self.host.cost(&Op::GetRepo), self.host.cost(&Op::Advertise)]);
            if let Err(denied) = budget.try_charge(tier, &sum, secs(now))? {
                // Review M-1: 5c's charge denied after G was skipped.
                if !g_ran {
                    st.evict = true;
                }
                return Ok(Outcome::Deferred { denied });
            }
            st.reads = 1;
            st.adverts = 1;
            if let Some(o) = self.confirm_location(budget, tier, meta, url, now, st)? {
                return Ok(o);
            }
            if let Some(o) = self.readvertise(budget, tier, remote, &cred, &known, &adv, now, st)? {
                return Ok(o);
            }
        }
        drop(known);
        // 7. Local deletes: confirmed deletes, non-commits, and orphans a
        // killed run left behind (in the mirror, not in the store).
        let keep: BTreeSet<&String> = desired
            .keys()
            .filter(|n| !not_commit.contains(n))
            .chain(d.held.keys())
            .chain(stored.keys().filter(|n| !d.deletes.contains_key(*n)))
            .collect();
        let local_deletes: Vec<String> = local
            .keys()
            .filter(|n| !keep.contains(n))
            .cloned()
            .collect();
        self.fetcher.delete_local_refs(m, &local_deletes)?;
        self.step(Step::LocalDeleted);
        for (n, reason) in &d.deletes {
            updates.push(TipUpdate {
                name: n.clone(),
                expected_old: stored.get(n).cloned(),
                new: None,
                reason: *reason,
            });
        }

        if !fresh_drops.is_empty() {
            store.record_dropped(key, &fresh_drops, now)?;
        }
        // R19: rows an older version recorded with a control byte in the
        // name (now counted as unnameable, never stored). A local cleanup:
        // nothing derived from the advertisement.
        if dropped_info.keys().any(|n| has_control_byte(n)) {
            store.forget_unnameable_drops(key)?;
        }

        // 8. Commit.
        let changes_n = updates.iter().filter(|u| u.expected_old != u.new).count();
        // §3.5: a check passed in this attempt (or the host has none):
        // this advertisement was taken while confirmed. Else the quiet
        // poll skipped G, and only the listing's `t` is claimed.
        let confirmed_at = if self.location.is_none() || st.checked {
            now
        } else {
            since.unwrap_or(now)
        };
        let row = plan(&CommitFacts {
            changes: changes_n,
            now,
            confirmed_at,
        });
        let changes = store.commit_reconcile(
            key,
            &RefBatch {
                cause,
                observed_at: now,
                mirror: m.dir.clone(),
                updates,
            },
            &d.held,
            row.as_ref(),
            head.as_ref(),
            // R49: over an advertisement cap, new refs were dropped
            // unrecorded; the marker commits with the tips.
            adv.over_cap.then_some(crate::store::SyncHoldCause::RefCap),
            // R117: counted, never named.
            adv.unnameable,
        )?;
        self.step(Step::Committed);
        // Policy times of refs dropped by time (they keep no local ref),
        // so the next poll does not refetch them to learn the time again.
        let drop_times: Vec<(String, Oid, UnixMillis)> = dropped
            .iter()
            .filter(|(_, r)| matches!(r, DropReason::Inactive | DropReason::RefCap))
            .filter_map(|(n, _)| {
                let t = times.get(n)?;
                let oid = adv.tips.iter().find(|a| &a.name == n)?.oid.clone();
                Some((n.clone(), oid, *t))
            })
            .collect();
        store.record_drop_times(key, &drop_times)?;
        Ok(Outcome::Committed {
            changes,
            held: d.held.keys().cloned().collect(),
            suspect: d.suspect,
            dropped: dropped.len(),
            protocol_version: adv.protocol_version,
            over_cap: adv.over_cap,
        })
    }

    fn quarantine(
        &self,
        store: &mut Store,
        key: &RepoKey,
        stored: &BTreeMap<String, RefTip>,
        desired: &BTreeMap<String, RefTip>,
        reason: String,
        now: UnixMillis,
    ) -> Result<Outcome, ReconcileError> {
        // Refs never indexed answer `ref_not_indexed` / `repo_cap` (S5);
        // indexed ones keep their last tips and the repo state says why.
        let never: Vec<(String, Option<Oid>, DropReason)> = desired
            .iter()
            .filter(|(n, _)| !stored.contains_key(*n))
            .map(|(n, t)| (n.clone(), Some(t.oid.clone()), DropReason::RepoCap))
            .collect();
        if !never.is_empty() {
            store.record_dropped(key, &never, now)?;
        }
        store.set_repo_state(key, RepoState::Quarantined, &reason, now)?;
        Ok(Outcome::Quarantined { reason })
    }
}

#[cfg(test)]
mod tests;
