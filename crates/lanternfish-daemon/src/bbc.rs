//! Bitbucket Cloud hosts in the daemon (SCM design §21, cited `§21.n`):
//! workspace pins, seeding, moves, and the permission round (the bulk
//! effective-permission sweep, per-repo syncs, and the delegated users).
//! Moved out of `engine.rs` by R78 so the Bitbucket work stays in one file.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::Result;
use lanternfish_scm::cost::{Budget, Cost, Tier};
use lanternfish_scm::cred::CredentialRecord;
use lanternfish_scm::error::{ErrorClass, HostError};
use lanternfish_scm::guard::{GuardConfig, SweepObservation, assess};
use lanternfish_scm::host::{CodeHost, Identity, Op, UserCredHandle};
use lanternfish_scm::hosts::bbcloud::wire::norm_uuid;
use lanternfish_scm::hosts::bbcloud::{BbcHost, BbcRole, MoveKind, RepoGrants, deny_evidence};
use lanternfish_scm::model::{
    HostAccount, LossReason, PermSnapshot, RepoKey, SnapshotScope, Subject, UnixMillis,
};
use lanternfish_scm::store::{PermState, RepoState, SnapshotCommit, Store};
use serde_json::Value;

use crate::engine::{
    assess_round, block_on, commit_user_snaps, coverage_unknown, info, keep_suspensions,
    user_failed, warn,
};
use crate::estimate::{
    SweepBand, SweepSizing, WorkspaceSize, first_page_sizes, other_load, sweep_calls, sweep_margin,
    sweep_sizing,
};
use crate::sync::{Adapter, HostSync};

/// Total waiting one round may do before it stops **[T]** (as GitLab's).
pub const PERM_ROUND_WAIT_MAX: Duration = Duration::from_secs(600);

/// A Bitbucket Cloud host and the daemon's own state for it.
#[derive(Debug)]
pub struct BbcSync {
    pub host: BbcHost,
    /// What the operator listener reports (gauges), shared with it.
    pub status: Arc<Mutex<BbcStatus>>,
    /// `perms.repo_sweep_interval_s`, for the sweep's hourly cost.
    pub sweep_every: Duration,
    /// R119: the sweep's size was read at start (once per process).
    sized: AtomicBool,
    /// The pause a 429 without `Retry-After` gets (Bitbucket documents
    /// none, §21.7): the reconciler's default.
    throttle_default: Duration,
    /// The sync identities checked at start and daily (S1).
    checks: Vec<CredCheck>,
    /// R112 review L3: the calls the last complete inventory listing
    /// sent (0: none yet). The next listing charges that many before page
    /// 1, so a bucket without room defers it before anything is sent.
    pub listing_calls: std::sync::atomic::AtomicU64,
    /// Total waiting one round may do for budget room before it stops:
    /// [`PERM_ROUND_WAIT_MAX`]. A field so a test can stop at once.
    pub round_wait_max: Duration,
    /// R115: the host's `max_staleness` (a suspect repo that cannot
    /// resolve leaves the pass when its evidence ages out, N6; a pass
    /// older than it is not resumed at a restart).
    pub max_staleness: Duration,
    /// R115: the permission pass in progress (`None` before the first
    /// round of this process, and between passes).
    pass: Mutex<Option<crate::bbc_pass::Pass>>,
    /// R115: a restart's unfinished pass has been looked for (once).
    resume_checked: AtomicBool,
    /// R115 step (f): the §4 bound has been checked at start (once), or a
    /// pass this process finished has judged it (R151, NIT-1).
    bound_checked: AtomicBool,
    /// R115: workspaces read in mode R (per repo, across rounds).
    per_repo: Mutex<BTreeSet<usize>>,
    /// R115 (d), §3.7: costs learned from reads the budget stopped part
    /// way, until the repo's next committed snapshot gives its reader
    /// count. In memory: a restart loses only the learning.
    costs: Mutex<BTreeMap<RepoKey, u64>>,
    /// R115 (d), §3.7 N4: the one open reservation of the host.
    reservation: Mutex<Option<Reservation>>,
    /// A reservation that has not fired by then is a failed attempt
    /// (§3.7: 1 h + the round interval). A field so a test can expire it.
    pub reserve_deadline: Duration,
    /// R132: the workspaces (configured slugs, lowercase) the latest
    /// inventory attempt did not list. `None`: no attempt has ended in a
    /// listing since it began (or since the process started), so none is
    /// known listed. Read at the attempt's end
    /// ([`crate::engine::inventory_metered`]).
    inventory_unlisted: Mutex<Option<BTreeSet<String>>>,
    /// R132: whether an inventory attempt has begun in this process.
    inventory_attempted: AtomicBool,
}

/// R115 (d), §3.7: room held on the perms bucket for one oversized repo.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Reservation {
    repo: RepoKey,
    cost: u64,
    opened: UnixMillis,
}

impl std::ops::Deref for BbcSync {
    type Target = BbcHost;
    fn deref(&self) -> &BbcHost {
        &self.host
    }
}

impl BbcSync {
    pub fn new(
        host: BbcHost,
        sweep_every: Duration,
        throttle_default: Duration,
        checks: Vec<CredCheck>,
    ) -> Self {
        Self {
            host,
            status: Default::default(),
            sweep_every: sweep_every.max(Duration::from_secs(1)),
            throttle_default,
            checks,
            listing_calls: Default::default(),
            round_wait_max: PERM_ROUND_WAIT_MAX,
            sized: AtomicBool::new(false),
            max_staleness: Duration::from_secs(4 * 3600),
            pass: Default::default(),
            resume_checked: AtomicBool::new(false),
            bound_checked: AtomicBool::new(false),
            per_repo: Default::default(),
            costs: Default::default(),
            reservation: Default::default(),
            reserve_deadline: Duration::from_secs(3600) + sweep_every.max(Duration::from_secs(1)),
            inventory_unlisted: Default::default(),
            inventory_attempted: Default::default(),
        }
    }

    /// R132: an inventory attempt begins. Until it ends in a listing
    /// ([`Self::inventory_listed`]) no workspace counts as listed, so a
    /// failed, deferred or refused attempt, whatever path it leaves by,
    /// leaves every workspace unlisted (fail closed).
    /// Returns whether it is the process's first attempt.
    pub fn inventory_began(&self) -> bool {
        *self.inventory_unlisted.lock().expect("inventory unlisted") = None;
        !self.inventory_attempted.swap(true, Ordering::SeqCst)
    }

    /// R132: the attempt listed every workspace but `failed` (configured
    /// slugs; R110's per-workspace failures).
    pub fn inventory_listed(&self, failed: &[String]) {
        *self.inventory_unlisted.lock().expect("inventory unlisted") =
            Some(failed.iter().map(|w| w.to_ascii_lowercase()).collect());
    }

    /// R132: the workspaces the latest inventory attempt did not list
    /// (every workspace before one has listed).
    pub fn inventory_unlisted(&self) -> BTreeSet<String> {
        self.inventory_unlisted
            .lock()
            .expect("inventory unlisted")
            .clone()
            .unwrap_or_else(|| {
                (0..self.host.workspace_count())
                    .filter_map(|ws| self.host.workspace_slug(ws))
                    .map(str::to_ascii_lowercase)
                    .collect()
            })
    }

    /// R115: read workspace `ws` in mode R (per repo, across rounds) from
    /// the next round on. The round does this itself when the budget stops
    /// a workspace's bulk sweep; operators and tests may ask for it.
    pub fn sweep_per_repo(&self, ws: usize) {
        self.per_repo.lock().expect("per_repo").insert(ws);
    }

    /// R115: whether workspace `ws` is read in mode R.
    pub fn is_per_repo(&self, ws: usize) -> bool {
        self.per_repo.lock().expect("per_repo").contains(&ws)
    }

    /// R115: the pass in progress, as `(started, repos settled)`.
    pub fn pass_progress(&self) -> Option<(UnixMillis, usize)> {
        self.pass
            .lock()
            .expect("pass")
            .as_ref()
            .map(|p| (p.started, p.done.len() + p.failed.len()))
    }
}

/// The daemon's view of a Bitbucket Cloud host, for the operator listener.
/// Counts and roles only: no repo, account or workspace is named.
#[derive(Debug, Default)]
pub struct BbcStatus {
    /// Repos the last sweep that every workspace answered named, that the
    /// inventory does not list (S3). `None`: no such sweep yet.
    pub discovery_hints: Option<u64>,
    /// The uuids behind it, to tell a persisting hint from a repo created
    /// mid-sweep. A pass whose listings did not all answer adds to it and
    /// never replaces it (R154 review MEDIUM-2). Never exported.
    hinted: BTreeSet<String>,
    /// R154 review MEDIUM-1: per workspace (configured slug, lowercase),
    /// how many finished passes in a row its sweep or discovery listing
    /// has not answered in. Absent: it answered in the last one. Never
    /// exported.
    unanswered: BTreeMap<String, u32>,
    /// `hinted` and `unanswered` were loaded from the store's memo (R154
    /// review LOW-1), once a process, at its first finished pass.
    memo_loaded: bool,
    /// Per role (`perms`, `inventory`, `hooks`): the last credential check.
    pub creds: BTreeMap<&'static str, CredState>,
    /// R115 step (f) (§7, redefining R111's A8 flag): the corrected
    /// revocation bound in seconds (§4: D + I + W + L in mode R, D the
    /// last pass's measured duration) when it exceeds the host's
    /// `max_staleness`, the only case in which the sweep's evidence goes
    /// stale before its next read. `None`: the bound fits, or no pass has
    /// been measured. A budget stop alone no longer sets it: under passes
    /// it is normal for a large workspace.
    pub sweep_over_budget: Option<u64>,
    /// R115 (§7): the share of live repositories settled in the pass now
    /// running, 0 to 1. `None` before the first round.
    pub pass_progress: Option<f64>,
    /// R115 (§7): the last finished pass's duration in seconds (the D of
    /// §4). `None` until a pass of this process finishes.
    pub pass_seconds: Option<u64>,
    /// R119: the sweep's size and band, from one `pagelen=1` call per
    /// workspace at process start, then from the calls each completed
    /// sweep counted. `None`: not measured yet.
    pub sweep_sizing: Option<crate::estimate::SweepSizing>,
}

impl BbcStatus {
    /// The operator listener's copy (counts and roles only).
    pub fn ops(&self, host: &str) -> crate::ops::BbcOps {
        let now = UnixMillis::now();
        crate::ops::BbcOps {
            host: host.to_string(),
            discovery_hints: self.discovery_hints,
            sweep_over_budget: self.sweep_over_budget.is_some(),
            pass_progress: self.pass_progress,
            pass_seconds: self.pass_seconds,
            sweep_size_band: self.sweep_sizing.as_ref().map(|z| z.band),
            tokens: self
                .creds
                .iter()
                .map(|(role, c)| crate::ops::BbcToken {
                    role: role.to_string(),
                    days_left: c.days_left(now),
                    ok: c.ok(now),
                })
                .collect(),
        }
    }
}

/// Why the budget stopped a round.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Stop {
    /// The bucket is paused after a 429.
    Throttled,
    /// Held after a 429 (§21.7, review M2): no throttle is running.
    Held,
    /// No room within the round's waiting allowance.
    Budget,
    /// The budget refused the charge outright (a malformed cost or bucket:
    /// a configuration or code error, `perm_round_budget_refused`), not a
    /// sweep too large for its bucket (R111 review L2).
    Refused,
    /// The daemon is stopping.
    Shutdown,
    /// The perms token failed mid-round.
    Credential,
    /// A host-level fault (a 5xx, a network failure, a BBC 410 or
    /// brownout): no repo is to blame, so nothing is settled and nothing
    /// more is asked this round (R115 review M1).
    HostFault,
}

impl Stop {
    fn as_str(self) -> &'static str {
        match self {
            Self::Throttled => "throttled",
            Self::Held => "held",
            Self::Budget => "budget",
            Self::Refused => "budget_refused",
            Self::Shutdown => "shutdown",
            Self::Credential => "credential",
            Self::HostFault => "host_fault",
        }
    }
}

fn now_s() -> f64 {
    UnixMillis::now().0 as f64 / 1000.0
}

/// Learned limits and throttle signals of the adapter, into the loop's
/// budget. The reconciler drains the same signals at its tick; draining
/// them here, right after each permission call, is what makes the next
/// charge of this round see a 429.
fn absorb(s: &BbcSync, budget: &mut Budget) {
    lanternfish_scm::hosts::bbcloud::apply_limit_signals(budget, &s.drain_limit_signals());
    for (b, d) in s.drain_throttle() {
        budget.throttle(&b, d.unwrap_or(s.throttle_default), now_s());
    }
}

/// Pacing of the round: every REST call of the permission round is
/// charged to the loop's budget before it is sent (R78, B4), through the
/// one budget gate (R115 (a), R112 review L5), with the round's waiting
/// allowance.
struct Pacer<'a> {
    s: &'a BbcSync,
    gate: crate::gate::BudgetGate<'a>,
    /// Review M1: the budget is saved after every charge (at the
    /// cadence), so a crash mid-round forgets at most a few calls.
    saved: &'a mut crate::sync::SavedBudget,
}

impl Pacer<'_> {
    /// Charge `cost` on `tier`. A throttled bucket stops the round at once
    /// (the host asked us to back off; the next round's first charge
    /// decides again). A full bucket is waited for in short slices that
    /// honour the stop flag, up to the round's allowance
    /// ([`PERM_ROUND_WAIT_MAX`] by default).
    fn charge(
        &mut self,
        hs: &HostSync,
        store: &mut Store,
        budget: &mut Budget,
        tier: Tier,
        cost: &Cost,
    ) -> std::result::Result<(), Stop> {
        // The calls before this one are spent: saved at the cadence.
        if let Err(e) =
            crate::sync::save_budget(store, hs.id(), budget, self.saved, UnixMillis::now())
        {
            warn(
                hs,
                "budget_save_failed",
                &[("error", Value::from(e.to_string()))],
            );
        }
        let s = self.s;
        use crate::gate::GateStop;
        match self.gate.charge(budget, tier, cost, &mut |b| absorb(s, b)) {
            Ok(()) => Ok(()),
            Err(GateStop::Throttled) => Err(Stop::Throttled),
            Err(GateStop::Held) => Err(Stop::Held),
            Err(GateStop::Budget) => Err(Stop::Budget),
            Err(GateStop::Shutdown) => Err(Stop::Shutdown),
            Err(GateStop::Refused(e)) => {
                warn(
                    hs,
                    "perm_round_budget_refused",
                    &[("error", Value::from(e))],
                );
                Err(Stop::Refused)
            }
        }
    }
}

/// R111 (audit A8): the loop's budget stopped the bulk sweep of workspace
/// `ws` after `pages` calls. A bulk sweep is one offset-paged listing, so
/// it is never resumed: pages read in different rounds would describe
/// different states and could commit a mixed snapshot. R115: from the
/// next round the workspace is read per repo across rounds (mode R), so
/// its pass finishes over several rounds; this says so (a warning), since
/// this round committed nothing of it. The gauge is §4's bound now
/// (step (f), [`BbcStatus::sweep_over_budget`]).
fn sweep_stopped(
    hs: &HostSync,
    s: &BbcSync,
    budget: &Budget,
    pages: u64,
    ws: usize,
    perms: &Identity,
) {
    let bucket = s.cost(&Op::SyncPermsRepo).0.first().map(|(b, _)| b.clone());
    let limit = bucket.as_ref().and_then(|b| budget.limit(b));
    warn(
        hs,
        "bbc_sweep_over_budget",
        &[
            ("stopped", Value::from("budget")),
            ("pages", Value::from(pages)),
            ("workspace", Value::from(ws)),
            (
                "bucket_limit_per_hour",
                Value::from(limit.map(|l| l.round() as u64)),
            ),
            ("round_wait_max_s", Value::from(s.round_wait_max.as_secs())),
            ("identity", Value::from(perms.id.0.as_str())),
            (
                "action",
                Value::from(
                    "the bulk sweep did not finish within one round's budget; from the next round \
                     this workspace's permissions are read one repository at a time, oldest \
                     evidence first, over as many rounds as the budget needs (R115 mode R). Its \
                     repositories are refused once their own evidence passes max_staleness_s, so \
                     a workspace whose pass takes longer than that is out of the supported \
                     scope; give the perms role its own token on its own Bitbucket account, or \
                     raise max_staleness_s deliberately (the daemon never does; operator \
                     guide §2.2.3)",
                ),
            ),
        ],
    );
}

/// R119: the band of `ws` against the perms bucket, or `None` while its
/// limit is unknown.
/// - The room is the bucket less what other demand keeps from the sweep
///   ([`other_load`]): every tier but the sweep's and the targeted syncs'
///   that spent in the trailing hour, at no less than its reserve (the
///   budget keeps an active tier's unused reserve from the sweep, review
///   H1).
/// - When the inventory spends the same bucket (one token, or two of one
///   account), that usage is its whole demand: polls, reads and its
///   listings (charged on Meta since R112). It is measured only once a
///   listing has completed and the budget has recorded a whole hour;
///   until then a fine or intermittent band is unknown (review H2).
/// - Fine also needs the round's margin ([`sweep_margin`], review M4), and
///   a sweep the budget stopped is never fine (review M3).
fn size_band(
    s: &BbcSync,
    budget: &mut Budget,
    ws: Vec<WorkspaceSize>,
    stopped: bool,
) -> Option<SweepSizing> {
    let bucket = s
        .cost(&Op::SyncPermsRepo)
        .0
        .first()
        .map(|(b, _)| b.clone())?;
    let limit = budget.limit(&bucket)?;
    let inv = s.cost(&Op::ListRepos).0.first().map(|(b, _)| b.clone());
    let shared = inv.as_ref() == Some(&bucket);
    let now = now_s();
    let tiers: Vec<(f64, f64)> = Tier::ALL
        .into_iter()
        .filter(|t| !matches!(t, Tier::PermSweep | Tier::PermActive))
        .map(|t| {
            (
                budget.usage(&bucket, t, now),
                budget.reserve(&bucket, t).unwrap_or(0.0),
            )
        })
        .collect();
    // The listings are charged on Meta (R112), so the usage counts them.
    let load = other_load(0.0, &tiers);
    let other = if shared {
        let measured = now - budget.since() >= DEMAND_WINDOW_S;
        (measured && s.host.last_listing_calls().is_some()).then_some(load)
    } else {
        Some(load)
    };
    let margin = sweep_margin(
        shared,
        s.host.hooks_share_perms_bucket(),
        s.host.workspace_count() as u64,
    );
    // R149: each workspace of unknown size that the sweep reads (its pin
    // not refused) needs one call at the least.
    let floor = ws
        .iter()
        .enumerate()
        .filter(|(i, w)| w.calls.is_none() && !s.host.workspace_refused(*i))
        .count() as u64;
    let z = sweep_sizing(ws, limit, s.sweep_every.as_secs())
        .with_margin(margin)
        .with_other(other, shared)
        .with_unknown_floor(floor);
    Some(if stopped { z.stopped_by_budget() } else { z })
}

/// R119: how long the budget must have recorded before a shared bucket's
/// other demand counts as measured: its window, an hour.
const DEMAND_WINDOW_S: f64 = 3600.0;

/// R119: a sweep that did not run to the end still read its workspaces'
/// first pages, whose `size` gives the row count at no extra call: the
/// band follows them, the other workspaces keep their last entry
/// ([`first_page_sizes`]). This is how a sweep too large to ever complete
/// reads never, not unknown; one the budget stopped is never fine.
///
/// R149: a sweep the budget stopped before its first page, with no size
/// known yet, records a band only when it is never: a bucket that cannot
/// give even one call a workspace (the start-up sizing call is refused
/// too, every round). A stop the bucket can clear records nothing; the
/// sizing call reads the size once it fits.
fn size_from_first_pages(
    hs: &HostSync,
    s: &BbcSync,
    budget: &mut Budget,
    first: &[(usize, u64)],
    stopped: bool,
) {
    if first.is_empty() && !stopped {
        return;
    }
    let prev = s.status.lock().expect("bbc status").sweep_sizing.clone();
    let blind = first.is_empty() && prev.is_none();
    let ws = first_page_sizes(
        s.host.workspace_count(),
        first,
        prev.as_ref(),
        s.host.page_len(),
    );
    if let Some(z) = size_band(s, budget, ws, stopped)
        && (!blind || z.band == SweepBand::Never)
    {
        record_sizing(hs, s, z, "sweep");
    }
}

/// R119: record the sweep's size and band, and log `bbc_sweep_sizing`
/// (info when fine, warn otherwise). A refresh from a completed sweep
/// logs only when the band changed. Workspaces are named by position, as
/// in every `bbc_*` event.
fn record_sizing(hs: &HostSync, s: &BbcSync, z: SweepSizing, source: &'static str) {
    let refresh = source != "size";
    let mut st = s.status.lock().expect("bbc status");
    let changed = st.sweep_sizing.as_ref().map(|p| p.band) != Some(z.band);
    st.sweep_sizing = Some(z.clone());
    drop(st);
    if refresh && !changed {
        return;
    }
    let ws: Vec<Value> = z
        .workspaces
        .iter()
        .map(|w| {
            serde_json::json!({
                "workspace": w.workspace, "rows": w.rows, "source": w.source, "calls": w.calls,
            })
        })
        .collect();
    let fields = [
        ("band", Value::from(z.band.as_str())),
        ("calls", Value::from(z.calls)),
        ("calls_at_least", Value::from(z.calls_at_least())),
        (
            "bucket_limit_per_hour",
            Value::from(z.metered_per_hour.round() as u64),
        ),
        ("interval_s", Value::from(z.interval_s)),
        ("source", Value::from(source)),
        (
            "shared_with_inventory",
            Value::from(z.shared_with_inventory),
        ),
        (
            "other_per_hour",
            Value::from(z.other_per_hour.map(|o| o.round() as u64)),
        ),
        ("margin", Value::from(z.margin)),
        ("budget_stopped", Value::from(z.budget_stopped)),
        ("workspaces", Value::from(ws)),
        ("action", Value::from(z.text())),
    ];
    if z.band == SweepBand::Fine {
        info(hs, "bbc_sweep_sizing", &fields);
    } else {
        warn(hs, "bbc_sweep_sizing", &fields);
    }
}

/// After a sweep every workspace answered: its cost against the perms
/// bucket (B4), and the repos the perms account sees that the inventory
/// does not list (S3, a gauge and a warning while they persist; R154, a
/// host-wide disclosure in every answer). `unanswered`: the workspaces
/// (configured slugs) whose sweep or discovery listing did not answer in
/// the pass; empty, the hints are the whole set.
#[allow(clippy::too_many_arguments)]
fn sweep_report(
    store: &mut Store,
    hs: &HostSync,
    s: &BbcSync,
    budget: &mut Budget,
    pages: u64,
    ws_calls: &[u64],
    perms: &Identity,
    one_round: bool,
    hints: BTreeSet<String>,
    unanswered: BTreeSet<String>,
) -> Result<()> {
    if one_round {
        sweep_cost(hs, s, budget, pages, ws_calls, perms);
    }
    sweep_hints(store, s, hs, hints, unanswered)
}

/// A single-round sweep's cost against the perms bucket (B4) and its size
/// (R119).
fn sweep_cost(
    hs: &HostSync,
    s: &BbcSync,
    budget: &mut Budget,
    pages: u64,
    ws_calls: &[u64],
    perms: &Identity,
) {
    // R119: every completed sweep refreshes the size from what it counted
    // (no extra call), so a long-running daemon's band follows the host.
    let ws = ws_calls
        .iter()
        .enumerate()
        .map(|(i, c)| WorkspaceSize {
            workspace: i.to_string(),
            rows: None,
            source: "counted",
            calls: Some(*c),
        })
        .collect();
    if let Some(z) = size_band(s, budget, ws, false) {
        record_sizing(hs, s, z, "counted");
    }
    let per_hour = pages as f64 * 3600.0 / s.sweep_every.as_secs_f64();
    let bucket = s.cost(&Op::SyncPermsRepo).0.first().map(|(b, _)| b.clone());
    let limit = bucket.as_ref().and_then(|b| budget.limit(b));
    let fields = [
        ("pages", Value::from(pages)),
        (
            "sweeps_per_hour_calls",
            Value::from(per_hour.round() as u64),
        ),
        (
            "bucket_limit_per_hour",
            Value::from(limit.map(|l| l.round() as u64)),
        ),
        ("identity", Value::from(perms.id.0.as_str())),
    ];
    if limit.is_some_and(|l| per_hour > l) {
        // The sweeps alone would spend more than the bucket allows: they
        // will be deferred, evidence ages, and past max_staleness every
        // repo is refused. Lengthen repo_sweep_interval_s.
        warn(hs, "bbc_sweep_over_budget", &fields);
    } else {
        info(hs, "bbc_sweep_cost", &fields);
    }
}

/// A finished pass's discovery hints (S3): the gauge, and a warning while
/// they persist.
///
/// R154 (R142 audit MEDIUM-1, "nothing silently partial"): the store's
/// host-wide `undiscovered` flag, so every answer on the host discloses
/// it, is set by
/// - hints that persist from an earlier finished pass, or
/// - (R154 review MEDIUM-1) a workspace whose sweep or discovery listing
///   has not answered for two finished passes in a row: coverage unknown
///   twice is disclosed like a hint seen twice (a mode R listing is the
///   workspace's last call, so a budget-bound workspace can lose it on
///   every pass).
///
/// R132: the inventory's own failures are not counted here. They are the
/// flag's second source, set and cleared at each inventory attempt
/// ([`crate::engine::inventory_metered`], [`Store::set_undiscovered_inventory`]).
///
/// Only a finished pass whose every listing answered with no hints clears
/// it. Anything else leaves it as it is (fail closed). A pass whose
/// listings did not all answer adds its hints to the memory and never
/// replaces it (review MEDIUM-2), and the memory is kept in the store, so
/// a restart does not reset the window (review LOW-1).
fn sweep_hints(
    store: &mut Store,
    s: &BbcSync,
    hs: &HostSync,
    hints: BTreeSet<String>,
    unanswered: BTreeSet<String>,
) -> Result<()> {
    let listed = unanswered.is_empty();
    // R154 re-read LOW-A: read the memo before taking the status lock, and
    // never return before this pass's evidence is folded in.
    let loaded = if s.status.lock().expect("bbc status").memo_loaded {
        None
    } else {
        Some(store.undiscovered_memo(hs.id()))
    };
    // R154 re-read NIT-1: an unreadable memo sets the flag (fail closed);
    // a pass whose every listing answers with no hints clears it.
    let mut memo_bad = false;
    // R132 review LOW-1: after a read fault the store's memo may hold
    // counts this process lacks (a restart): it is not overwritten.
    let mut keep_memo = false;
    let mut st = s.status.lock().expect("bbc status");
    match loaded {
        None => {}
        Some(Err(e)) => {
            // A store fault: go on with the in-memory state, set the flag
            // (fail closed, as for a memo that does not parse), leave the
            // store's memo as it is, and read it again at the next
            // finished pass.
            memo_bad = true;
            keep_memo = true;
            warn(
                hs,
                "bbc_discovery_memo_unreadable",
                &[("error", Value::from(e.to_string()))],
            );
        }
        Some(Ok(v)) => {
            if let Some(v) = v {
                match memo_parse(&v) {
                    // Merged, not replaced: after an earlier read error the
                    // memory may hold passes the store's memo lacks.
                    Some((h, u)) => merge_memo(&mut st, h, u),
                    None => {
                        memo_bad = true;
                        warn(hs, "bbc_discovery_memo_unreadable", &[]);
                    }
                }
            }
            st.memo_loaded = true;
        }
    }
    let persisting = hints.intersection(&st.hinted).count();
    let n = hints.len();
    st.discovery_hints = Some(n as u64);
    if listed {
        st.hinted = hints;
    } else {
        st.hinted.extend(hints);
    }
    let counts: BTreeMap<String, u32> = unanswered
        .into_iter()
        .map(|w| {
            let c = st
                .unanswered
                .get(&w)
                .copied()
                .unwrap_or(0)
                .saturating_add(1);
            (w, c)
        })
        .collect();
    st.unanswered = counts;
    let stale = st.unanswered.values().filter(|c| **c >= 2).count();
    let passes = st.unanswered.values().copied().max().unwrap_or(0);
    let memo = memo_json(&st.hinted, &st.unanswered);
    drop(st);
    // The operator's log lines first (review LOW-2): a store fault below
    // must not lose the one signal that names the problem.
    if n > 0 {
        let fields = [
            ("repos", Value::from(n)),
            ("persisting", Value::from(persisting)),
            ("source", Value::from("perm_sweep")),
            (
                "action",
                Value::from(
                    "the permission account sees repositories the inventory account cannot list: \
                     they are never indexed; give the inventory account read on every project",
                ),
            ),
        ];
        if persisting > 0 {
            warn(hs, "discovery_hints", &fields);
        } else {
            // A repo created during the sweep is listed next round.
            info(hs, "discovery_hints", &fields);
        }
    }
    if stale > 0 {
        warn(
            hs,
            "bbc_discovery_unanswered",
            &[
                ("workspaces", Value::from(stale)),
                ("passes", Value::from(passes)),
                (
                    "action",
                    Value::from(
                        "the permission account's repository listing has not answered for two \
                         passes: answers say repositories may be missing until it does; see \
                         bbc_discovery_deferred and bbc_discovery_failed",
                    ),
                ),
            ],
        );
    }
    if persisting > 0 || stale > 0 || memo_bad {
        store.set_undiscovered(hs.id(), true, UnixMillis::now())?;
    } else if n == 0 && listed {
        store.set_undiscovered(hs.id(), false, UnixMillis::now())?;
    }
    if !keep_memo {
        store.set_undiscovered_memo(hs.id(), &memo)?;
        // The store now holds this memory: no need to read it again.
        s.status.lock().expect("bbc status").memo_loaded = true;
    }
    Ok(())
}

/// Folds the store's memo into the in-memory window: merged, not
/// replaced.
fn merge_memo(st: &mut BbcStatus, h: BTreeSet<String>, u: BTreeMap<String, u32>) {
    st.hinted.extend(h);
    for (w, c) in u {
        let e = st.unanswered.entry(w).or_insert(0);
        *e = (*e).max(c);
    }
}

/// R142 final pass A fixes, LOW-1: repos the inventory has just set
/// `Gone` ("not in the host listing", two complete listings without
/// them) count as already hinted, so the first finished pass whose sweep
/// names one of them discloses it (R154's clause), with no second pass.
/// R154's two-pass window damps hints from repos created during a sweep;
/// a repo the daemon itself dropped from the index is not one. A repo
/// with no row (deleted, moved out of the configured workspaces) is
/// never a hint, so nothing fires for it; one listed again is revived
/// and known to the adapter, so its rows are not hints and the next
/// fully answered pass replaces the window.
///
/// The seed is kept in the store's memo too, so a restart keeps it. The
/// memo is read and merged first if this process has not read it yet,
/// so its counts are never overwritten; if it cannot be read or parsed,
/// the seed is kept in memory only and [`sweep_hints`] handles the memo
/// at the next finished pass (fail closed, as before).
pub(crate) fn seed_gone_hints(
    store: &mut Store,
    s: &BbcSync,
    hs: &HostSync,
    uuids: BTreeSet<String>,
) -> Result<()> {
    if uuids.is_empty() {
        return Ok(());
    }
    let loaded = if s.status.lock().expect("bbc status").memo_loaded {
        None
    } else {
        Some(store.undiscovered_memo(hs.id()))
    };
    let mut st = s.status.lock().expect("bbc status");
    let write = match loaded {
        None => true,
        Some(Ok(None)) => {
            st.memo_loaded = true;
            true
        }
        Some(Ok(Some(v))) => match memo_parse(&v) {
            Some((h, u)) => {
                merge_memo(&mut st, h, u);
                st.memo_loaded = true;
                true
            }
            None => false,
        },
        Some(Err(_)) => false,
    };
    st.hinted.extend(uuids);
    let memo = memo_json(&st.hinted, &st.unanswered);
    drop(st);
    if write {
        store.set_undiscovered_memo(hs.id(), &memo)?;
    }
    Ok(())
}

/// The store memo of [`sweep_hints`]'s window: the hint uuids and the
/// unanswered counts, as JSON (the sync role's own value; never served).
fn memo_json(hinted: &BTreeSet<String>, unanswered: &BTreeMap<String, u32>) -> String {
    serde_json::json!({ "hints": hinted, "unanswered": unanswered }).to_string()
}

/// [`memo_json`] read back; `None` if it is not that shape.
#[allow(clippy::type_complexity)]
fn memo_parse(v: &str) -> Option<(BTreeSet<String>, BTreeMap<String, u32>)> {
    let v: Value = serde_json::from_str(v).ok()?;
    let hints = v
        .get("hints")?
        .as_array()?
        .iter()
        .map(|h| h.as_str().map(String::from))
        .collect::<Option<BTreeSet<String>>>()?;
    let unanswered = v
        .get("unanswered")?
        .as_object()?
        .iter()
        .map(|(w, c)| Some((w.clone(), u32::try_from(c.as_u64()?).ok()?)))
        .collect::<Option<BTreeMap<String, u32>>>()?;
    Some((hints, unanswered))
}

// ---- Credential checks (R78, S1) ------------------------------------------

const DAY_MS: i64 = 86_400_000;
/// A failed or deferred check is tried again after this long **[T]**.
const VALIDATE_RETRY_MS: i64 = 600_000;

/// One sync identity to validate at start and daily: its role (the gauge
/// label: never an account) and the record the adapter checks.
#[derive(Debug, Clone)]
pub struct CredCheck {
    pub role: &'static str,
    pub record: CredentialRecord,
}

/// The last check of one identity.
#[derive(Debug, Clone, Default)]
pub struct CredState {
    checked_at: Option<UnixMillis>,
    accepted: bool,
    expires_at: Option<UnixMillis>,
    /// The host refused this token since the last check (a sweep or a
    /// listing answered 401/403): reported as not ok until a check passes.
    failing: bool,
    /// A refusal was cleared by calls that worked ([`token_worked`]) but no
    /// check has passed since: not ok until one does (fail closed), and
    /// checked again at the next round.
    recheck: bool,
    /// Milliseconds since the epoch: not checked again before this.
    retry_at: i64,
}

impl CredState {
    fn due(&self, now: UnixMillis) -> bool {
        match self.checked_at {
            None => now.0 >= self.retry_at,
            Some(t) => {
                now.0.saturating_sub(t.0) >= DAY_MS
                    || self.expires_at.is_some_and(|e| e <= now)
                    || ((!self.accepted || self.failing || self.recheck) && now.0 >= self.retry_at)
            }
        }
    }

    /// Whether the token passed its last check (within a day) and the host
    /// has not refused it since. `None`: never checked.
    pub fn ok(&self, now: UnixMillis) -> Option<bool> {
        let t = self.checked_at?;
        Some(
            self.accepted
                && !self.failing
                && !self.recheck
                && now.0.saturating_sub(t.0) < DAY_MS
                && self.expires_at.is_none_or(|e| e > now),
        )
    }

    /// Whole days left on a declared expiry of a token that is [`ok`]
    /// (`None`: unknown, undeclared, unchecked, stale or failing).
    ///
    /// [`ok`]: Self::ok
    pub fn days_left(&self, now: UnixMillis) -> Option<i64> {
        self.expires_at
            .filter(|_| self.ok(now) == Some(true))
            .map(|e| e.0.saturating_sub(now.0) / DAY_MS)
    }
}

/// What an identity's check is charged: its calls, to that identity's own
/// REST bucket (R87, R78 review L3 iii: a hooks token's check is REST on
/// the hooks token, not hooks management).
fn check_cost(s: &BbcSync, c: &CredCheck) -> Cost {
    // `/2.0/user`, the workspace listing, then a lookup and one probe per
    // workspace (`validate_credential`; the daemon gives each identity one
    // role, so one probe).
    let calls = 2.0 + 2.0 * s.workspace_count() as f64;
    Cost(vec![(s.rest_bucket(&c.record.id), calls)])
}

/// Validate each sync identity that is due: at the first round, then
/// daily, sooner after a failure or when the host refused it (R78, S1).
/// Logged per role (`bbc_credential_check`, the role as `identity_role`:
/// a field named `role` would overwrite the line's own, `sync`) and
/// exported as gauges.
///
/// Not a gate. A dead perms token already fails closed on its own: the
/// sweep answers 401/403 and every repo of the workspace becomes
/// `unsynced` at once. A dead inventory token fails the listing, and
/// evidence ages to the D4 bound. Gating the loop on a check that is
/// itself throttled or transiently failing would turn a REST hiccup into
/// an outage (or need GitLab's long waits on this host's hourly budget).
/// The check's job is to *name* the failing token, and the expiry, before
/// and when it happens.
fn credential_checks(hs: &HostSync, s: &BbcSync, budget: &mut Budget) {
    let now = UnixMillis::now();
    for c in &s.checks {
        let due = s
            .status
            .lock()
            .expect("bbc status")
            .creds
            .get(c.role)
            .is_none_or(|st| st.due(now));
        if !due {
            continue;
        }
        let cost = check_cost(s, c);
        // Through the one budget gate (R115 (a)), with no waiting: a check
        // without room now is deferred, never waited for.
        let never = AtomicBool::new(false);
        let mut gate = crate::gate::BudgetGate::new(&never, Duration::ZERO);
        if gate
            .charge(budget, Tier::PermActive, &cost, &mut |b| absorb(s, b))
            .is_err()
        {
            let mut st = s.status.lock().expect("bbc status");
            st.creds.entry(c.role).or_default().retry_at = now.0.saturating_add(VALIDATE_RETRY_MS);
            drop(st);
            info(
                hs,
                "bbc_credential_check_deferred",
                &[("identity_role", Value::from(c.role))],
            );
            continue;
        }
        let r = block_on(s.host.validate_credential(&c.record));
        absorb(s, budget);
        let done = UnixMillis::now();
        let mut st = s.status.lock().expect("bbc status");
        let e = st.creds.entry(c.role).or_default();
        e.retry_at = done.0.saturating_add(VALIDATE_RETRY_MS);
        let fields: Vec<(&str, Value)> = match r {
            Ok(rep) => {
                *e = CredState {
                    checked_at: Some(done),
                    accepted: rep.accepted,
                    expires_at: rep.expires_at,
                    failing: false,
                    recheck: false,
                    retry_at: e.retry_at,
                };
                vec![
                    ("identity_role", Value::from(c.role)),
                    ("accepted", Value::from(rep.accepted)),
                    ("days_left", Value::from(e.days_left(done))),
                    ("warnings", serde_json::json!(rep.warnings)),
                    ("rejections", serde_json::json!(rep.rejections)),
                ]
            }
            Err(err) if err.class() == ErrorClass::CredentialFailure => {
                // The token itself was refused: as good as a rejection.
                *e = CredState {
                    checked_at: Some(done),
                    accepted: false,
                    expires_at: c.record.expires_at,
                    failing: true,
                    recheck: false,
                    retry_at: e.retry_at,
                };
                vec![
                    ("identity_role", Value::from(c.role)),
                    ("accepted", Value::from(false)),
                    ("reason", serde_json::json!(err.class())),
                    ("error", Value::from(err.to_string())),
                ]
            }
            Err(err) => {
                // Not an answer about the token: keep what was known, try
                // again soon.
                vec![
                    ("identity_role", Value::from(c.role)),
                    ("accepted", Value::Null),
                    ("reason", serde_json::json!(err.class())),
                    ("error", Value::from(err.to_string())),
                ]
            }
        };
        let clean = e.ok(done) == Some(true)
            && fields
                .iter()
                .any(|(k, v)| *k == "warnings" && v.as_array().is_some_and(Vec::is_empty));
        drop(st);
        if clean {
            info(hs, "bbc_credential_check", &fields);
        } else {
            warn(hs, "bbc_credential_check", &fields);
        }
    }
}

/// The host refused `role`'s token mid-round (401/403 on its calls):
/// report it as not ok. The first refusal is checked at the next round
/// (to name the reason); while it keeps failing, the retry interval holds.
fn token_refused(s: &BbcSync, role: &'static str) {
    let mut st = s.status.lock().expect("bbc status");
    let e = st.creds.entry(role).or_default();
    if !e.failing {
        e.retry_at = 0;
    }
    e.failing = true;
}

/// `role`'s token just worked for the calls it exists for (every
/// workspace's sweep answered): no longer refused. A token whose last
/// check rejected it, or that was refused since its last check, is checked
/// again at the next round, and is not ok until that check passes (a
/// check that is deferred or answers nothing leaves it not ok).
fn token_worked(s: &BbcSync, role: &'static str) {
    let mut st = s.status.lock().expect("bbc status");
    if let Some(e) = st.creds.get_mut(role) {
        if e.failing {
            e.recheck = true;
            e.retry_at = 0;
        }
        e.failing = false;
        if !e.accepted {
            e.retry_at = 0;
        }
    }
}

/// A listing of a Bitbucket Cloud host failed with `e` (from
/// [`crate::engine::inventory`]): a refused token names the inventory
/// identity. A no-op for other hosts and other errors.
pub fn inventory_failed(hs: &HostSync, e: &HostError) -> Option<&'static str> {
    let Adapter::Bbc(s) = &hs.adapter else {
        return None;
    };
    if e.class() != ErrorClass::CredentialFailure {
        return None;
    }
    let role = if s.checks.iter().any(|c| c.role == "inventory") {
        "inventory"
    } else {
        "perms"
    };
    token_refused(s, role);
    Some(role)
}

/// R74 Track A F7: a listing of a Bitbucket Cloud host answered for every
/// configured workspace (from [`crate::engine::inventory`]): the inventory
/// token works for the calls it exists for, so a refusal of it is cleared
/// and, if its last check rejected it, it is checked again at this
/// iteration's round (the listing runs first) instead of after
/// [`VALIDATE_RETRY_MS`]. As the perms token after a sweep
/// ([`token_worked`]); the gauge reads ok only once a check passes (fail
/// closed), including when the last check had passed and only the refusal
/// stood: the check is forced and the gauge stays 0 until it passes.
/// Only the inventory identity: a perms token that also lists is
/// cleared by its sweep, not by the listing (its refusal may be the
/// sweep's). A token that is not refused is left alone, so a check that
/// rejected it for another reason (scopes) is not repeated every round.
/// A no-op for other hosts.
pub fn inventory_worked(hs: &HostSync) {
    let Adapter::Bbc(s) = &hs.adapter else {
        return;
    };
    if !s.checks.iter().any(|c| c.role == "inventory") {
        return;
    }
    let failing = s
        .status
        .lock()
        .expect("bbc status")
        .creds
        .get("inventory")
        .is_some_and(|e| e.failing);
    if failing {
        token_worked(s, "inventory");
    }
}

/// Per-repo permission syncs per round outside a sweep (new `pending`
/// repos, project and workspace moves) **[T]**.
pub const BBC_TARGETED_MAX: usize = 32;

/// Suspension reason for Bitbucket Cloud user-listing deny evidence.
pub const BBC_USER_DENY: &str = "bbc_user_listing";

/// Loss reason of the empty user snapshot that retracts an account's
/// user-scope grants once its delegated token is no longer configured.
pub const BBC_USER_TOKEN_REMOVED: &str = "bbc_user_token_removed";

/// Loss reason of the empty user snapshot that replaces a token-less one
/// once a delegated token is configured and its first listing failed
/// (R87, R78 review L1).
pub const BBC_USER_TOKEN_UNPROBED: &str = "bbc_user_token_unprobed";

/// Seed a Bitbucket Cloud adapter's repo locations from the store, before
/// the first listing after a (re)start (SCM design §21.3). Without it the
/// adapter knows no repo until a listing succeeds: a workspace move made
/// while the daemon was down would go unseen, the `PermsUnreadable`
/// fail-closed step could not place a repo in its workspace, and a sweep
/// would cover nothing yet count as complete. Seeded repos have no
/// visibility, so a sweep skips them (incomplete) until a listing names
/// them. Returns how many were seeded; a no-op for other hosts.
pub fn bbc_seed(store: &Store, hs: &HostSync) -> Result<usize> {
    let Adapter::Bbc(h) = &hs.adapter else {
        return Ok(0);
    };
    // Stored workspace pins first (R61 follow-up), before anything can
    // resolve a slug; the operator's own pins are already in place. A pin
    // refused here leaves its workspace refused in the adapter (never
    // resolved by name, review g1); the first listing logs it and fails
    // closed.
    let stored = store.workspace_pins(hs.id())?;
    let configured: BTreeSet<String> = h
        .config_pins()
        .keys()
        .map(|w| w.to_ascii_lowercase())
        .collect();
    for (old, _) in bbc_pin_conflicts(h, &stored) {
        h.refuse_workspace(&old);
    }
    for (slug, _) in h.workspace_uuids() {
        let key = slug.to_ascii_lowercase();
        if let Some(u) = stored.get(&key)
            && !configured.contains(&key)
        {
            // An error has refused the workspace in the adapter.
            let _ = h.pin_workspace(&slug, u);
        }
    }
    let mut n = 0usize;
    let mut rejected = 0usize;
    for r in store.repos_for_host(hs.id())? {
        if r.state == RepoState::Gone {
            continue;
        }
        let m = lanternfish_scm::model::RepoMeta {
            key: r.key,
            repo_id: r.repo_id,
            clone_url: r.clone_url,
            default_branch: r.default_branch,
            visibility: r.visibility,
            archived: r.archived,
            disabled: r.disabled,
            fork_of: r.fork_of,
            repository_access_private: false,
            guest_audience: Default::default(),
            etag: None,
            updated_at: None,
        };
        if h.remember(&m) {
            n += 1;
        } else {
            rejected += 1;
        }
    }
    info(
        hs,
        "bbc_seeded",
        &[
            ("repos", Value::from(n)),
            ("rejected", Value::from(rejected)),
        ],
    );
    Ok(n)
}

/// Bitbucket Cloud workspace pins (R61 follow-up), before anything reads
/// a workspace: at start ([`bbc_seed`]) and before each listing. A
/// workspace slug is resolved to its uuid once, and that uuid is kept in
/// the store, so a restart never resolves a pinned slug again: whoever
/// holds the slug now (our workspace renamed, the slug claimed) is never
/// listed. The operator's pin (`workspace_uuids`) wins over a stored one:
/// a difference is the operator confirming a change, logged at warn
/// (operator log only) and stored; the new uuid is then listed like a
/// fresh host's, and repos under the old one are not relabelled (they
/// are absent from its listing and take the gone path). `Ok(false)`: a
/// pin was refused, the listing must not run (fail closed). A no-op for
/// other hosts.
pub fn bbc_pins(store: &mut Store, hs: &HostSync, now: UnixMillis) -> Result<bool> {
    let Adapter::Bbc(h) = &hs.adapter else {
        return Ok(true);
    };
    let stored = store.workspace_pins(hs.id())?;
    // A renamed workspace kept under its old slug as well (review g1): the
    // old slug is refused, never resolved by name, and nothing is listed
    // until the operator removes it.
    let conflicts = bbc_pin_conflicts(h, &stored);
    for (old, new) in &conflicts {
        h.refuse_workspace(old);
        warn(
            hs,
            "bbc_workspace_pin_conflict",
            &[
                ("workspace", Value::from(old.as_str())),
                ("pinned_as", Value::from(new.as_str())),
                (
                    "action",
                    Value::from(
                        "workspace_uuids pins another configured workspace to this one's \
                         stored uuid: the workspace was renamed; replace the old slug with \
                         the new one in workspaces",
                    ),
                ),
            ],
        );
    }
    if !conflicts.is_empty() {
        return Ok(false);
    }
    let config: BTreeMap<String, String> = h
        .config_pins()
        .iter()
        .filter_map(|(w, u)| Some((w.to_ascii_lowercase(), norm_uuid(u)?)))
        .collect();
    for (slug, _) in h.workspace_uuids() {
        let key = slug.to_ascii_lowercase();
        match (config.get(&key), stored.get(&key)) {
            (Some(c), Some(s)) if c != s => {
                warn(
                    hs,
                    "bbc_workspace_repinned",
                    &[
                        ("workspace", Value::from(slug.as_str())),
                        ("from_uuid", Value::from(s.as_str())),
                        ("to_uuid", Value::from(c.as_str())),
                    ],
                );
                store.set_workspace_pin(hs.id(), &slug, c, true, now)?;
            }
            (Some(c), None) => store.set_workspace_pin(hs.id(), &slug, c, true, now)?,
            // The operator confirmed a first-use pin (review g5).
            (Some(c), Some(_)) => {
                if store.workspace_pin_from_config(hs.id(), &slug)? != Some(true) {
                    store.set_workspace_pin(hs.id(), &slug, c, true, now)?;
                }
            }
            (None, Some(s)) => {
                if let Err(e) = h.pin_workspace(&slug, s) {
                    warn(
                        hs,
                        "bbc_workspace_pin_refused",
                        &[
                            ("workspace", Value::from(slug.as_str())),
                            ("error", Value::from(e.to_string())),
                        ],
                    );
                    return Ok(false);
                }
            }
            (None, None) => {}
        }
    }
    Ok(true)
}

/// Configured workspaces whose stored pin is the uuid another configured
/// slug is pinned to in `workspace_uuids` (review g1): `(old, new)`, both
/// as configured. The operator renamed the workspace and kept the old
/// slug; the old slug's name may now belong to someone else.
fn bbc_pin_conflicts(h: &BbcHost, stored: &BTreeMap<String, String>) -> Vec<(String, String)> {
    let configured: BTreeMap<String, String> = h
        .workspace_uuids()
        .into_iter()
        .map(|(w, _)| (w.to_ascii_lowercase(), w))
        .collect();
    let mut out = Vec::new();
    for (new, u) in h.config_pins() {
        let Some(u) = norm_uuid(u) else { continue };
        for (old_key, s) in stored {
            if *s == u
                && *old_key != new.to_ascii_lowercase()
                && let Some(old) = configured.get(old_key)
            {
                out.push((old.clone(), new.clone()));
            }
        }
    }
    out
}

/// Store the first resolution of each workspace slug that has no pin yet
/// (trust on first use, R61 follow-up). It pins whatever the slug meant
/// then; the operator guide says to set `workspace_uuids` where the uuid
/// is known, and each first-use pin is logged at warn.
///
/// A slug the store already holds live repositories under (a store from
/// before the pins) is pinned only when `listed` (this round's complete
/// listing) holds at least one of them (review g2): a slug taken over
/// before the upgrade lists none of them under the slug (a repository
/// listed under another configured workspace does not count), so its
/// first use is refused,
/// the workspace is refused in the adapter (never read again in this
/// process) and `Ok(false)` tells the caller to fail the listing closed.
/// Without a listing (`None`, a failed one) such a slug waits. A no-op
/// for other hosts.
pub fn bbc_record_pins(
    store: &mut Store,
    hs: &HostSync,
    now: UnixMillis,
    listed: Option<&[lanternfish_scm::model::RepoMeta]>,
) -> Result<bool> {
    record_pins(store, hs, now, listed, &[])
}

/// [`bbc_record_pins`], leaving out the workspaces in `unlisted` (their
/// listing failed this time, R110): neither pinned nor refused on a
/// listing that did not read them.
pub(crate) fn record_pins(
    store: &mut Store,
    hs: &HostSync,
    now: UnixMillis,
    listed: Option<&[lanternfish_scm::model::RepoMeta]>,
    unlisted: &[String],
) -> Result<bool> {
    let Adapter::Bbc(h) = &hs.adapter else {
        return Ok(true);
    };
    let stored = store.workspace_pins(hs.id())?;
    let repos = store.repos_for_host(hs.id())?;
    let mut ok = true;
    for (slug, u) in h.workspace_uuids() {
        let Some(u) = u else { continue };
        if stored.contains_key(&slug.to_ascii_lowercase())
            || unlisted.iter().any(|w| w.eq_ignore_ascii_case(&slug))
        {
            continue;
        }
        let prefix = format!("{}/{}/", hs.id().as_str(), slug).to_ascii_lowercase();
        let live: Vec<&RepoKey> = repos
            .iter()
            .filter(|r| {
                r.state != RepoState::Gone && r.repo_id.to_ascii_lowercase().starts_with(&prefix)
            })
            .map(|r| &r.key)
            .collect();
        if !live.is_empty() {
            let Some(listed) = listed else { continue };
            // Only a repo listed under this slug vouches for it: one moved
            // to another configured workspace keeps its key (re-read LOW 2).
            if !listed.iter().any(|m| {
                m.repo_id.to_ascii_lowercase().starts_with(&prefix) && live.contains(&&m.key)
            }) {
                h.refuse_workspace(&slug);
                warn(
                    hs,
                    "bbc_workspace_first_use_refused",
                    &[
                        ("workspace", Value::from(slug.as_str())),
                        (
                            "action",
                            Value::from(
                                "the workspace this slug names now lists none of the \
                                 repositories stored under it: it may have been renamed and \
                                 the slug taken; set its uuid in workspace_uuids",
                            ),
                        ),
                    ],
                );
                ok = false;
                continue;
            }
        }
        store.set_workspace_pin(hs.id(), &slug, &u, false, now)?;
        warn(
            hs,
            "bbc_workspace_pinned",
            &[
                ("workspace", Value::from(slug.as_str())),
                ("uuid", Value::from(u.as_str())),
                ("source", Value::from("first_use")),
            ],
        );
    }
    Ok(ok)
}

/// Whether a stored Bitbucket Cloud `repo_id` (`host/workspace/slug`)
/// changing from `old` to `new` moves the repo to another workspace (R110,
/// audit A1): the inventory resets its permissions in the same write as
/// the new location. A repo_id that does not parse counts as moved (fail
/// closed).
pub(crate) fn bbc_workspace_moved(
    host: &lanternfish_scm::model::HostId,
    old: &str,
    new: &str,
) -> bool {
    let ws = |id: &str| {
        id.strip_prefix(host.as_str())
            .and_then(|r| r.strip_prefix('/'))
            .and_then(|r| r.split_once('/'))
            .map(|(w, _)| w.to_ascii_lowercase())
    };
    match (ws(old), ws(new)) {
        (Some(a), Some(b)) => a != b,
        _ => true,
    }
}

/// Apply the moves the last listing saw (SCM design §21.3), right after
/// the inventory and before any fetch, so no generation built from the
/// repo's new location is published under its old workspace's grants: a
/// workspace move resets an `active` or `quarantined` repo's permissions to
/// `pending` (another workspace's grants apply). Every moved repo is
/// queued for a per-repo permission sync in the next permission round.
pub fn bbc_moves(store: &mut Store, hs: &HostSync) -> Result<()> {
    let Adapter::Bbc(h) = &hs.adapter else {
        return Ok(());
    };
    let now = UnixMillis::now();
    let mut moved = Vec::new();
    for m in h.take_moves() {
        let lanternfish_scm::model::RepoEvent::Transferred { repo, from, to } = &m.event else {
            continue;
        };
        let Some(rec) = store.repo(repo)? else {
            continue;
        };
        if rec.state == RepoState::Gone {
            continue;
        }
        if m.kind == MoveKind::Workspace
            && matches!(rec.state, RepoState::Active | RepoState::Quarantined)
        {
            // Through `suspended`, which resets the permissions to pending
            // and withholds older user-scope grants; then back.
            store.set_repo_state(repo, RepoState::Suspended, "moved workspace", now)?;
            store.set_repo_state(repo, rec.state, "moved workspace", now)?;
        }
        info(
            hs,
            "repo_moved",
            &[
                ("repo", Value::from(repo.repo.as_str())),
                ("from", Value::from(from.as_str())),
                ("to", Value::from(to.as_str())),
            ],
        );
        moved.push(repo.clone());
    }
    h.retarget(moved);
    Ok(())
}

// ---- R115: passes that span rounds ----------------------------------------

/// What one round's workspace reads share (R115 mode R).
struct RoundIo<'a, 'b> {
    pacer: &'a mut Pacer<'b>,
    budget: &'a mut Budget,
    /// The round's batch, judged and committed once at its end (§3.5).
    snaps: &'a mut Vec<PermSnapshot>,
    /// Repos read this round.
    swept: &'a mut BTreeSet<RepoKey>,
    /// Calls sent this round.
    pages: &'a mut u64,
    stopped: &'a mut Option<Stop>,
    /// Cleared when anything failed or stopped.
    clean: &'a mut bool,
    /// Workspaces whose every read this round answered 403 (R91).
    perms_unreadable: &'a mut usize,
    /// R115 (d): the round's room on the perms bucket at its start (ρ,
    /// §3.7), the reservation's included.
    rho: f64,
    /// Per-repo reads that answered this round, every workspace.
    answered: &'a mut usize,
}

/// R115 (d), §3.7: the most one read may ever spend on the perms account,
/// 0.75 of its limit (600 of 800): a repo costing more is never attempted.
const RESERVE_SHARE_MAX: f64 = 0.75;

/// A reservation's terms on bucket `b` (§3.7): `cost` held, and the
/// others' allowance for the rest of the round, (1 − f) × ρ less what the
/// round already spent, f = cost ÷ limit (at most 0.75).
fn reserve_terms(
    budget: &mut Budget,
    b: &lanternfish_scm::cost::BucketId,
    cost: u64,
    rho: f64,
    spent: u64,
    now: f64,
) -> (f64, f64) {
    // Review Q2: in a round whose room covers the reserved read, the
    // others may spend only what leaves it free, whatever runs first.
    // Review 2 LOW-3 (b): "covers" is the reserved read's own view
    // (available ≥ cᵢ, the other tiers' unused shares not held against
    // it), not ρ, which subtracts them.
    budget.set_reservation(b, Some((cost as f64, 0.0)));
    budget.reserved_read(true);
    let own = budget.room(b, Tier::PermSweep, now);
    budget.reserved_read(false);
    budget.set_reservation(b, None);
    if rho >= cost as f64 || own >= cost as f64 {
        return (cost as f64, 0.0);
    }
    let limit = budget.limit(b).unwrap_or(cost as f64).max(1.0);
    let f = (cost as f64 / limit).min(RESERVE_SHARE_MAX);
    (cost as f64, ((1.0 - f) * rho - spent as f64).max(0.0))
}

/// The perms bucket (the per-repo read's cost names it).
fn perm_bucket(h: &BbcHost) -> Option<lanternfish_scm::cost::BucketId> {
    h.cost(&Op::SyncPermsRepo).0.first().map(|(b, _)| b.clone())
}

/// A per-repo read's calls for `rows` permission rows: R111's re-read at
/// every page boundary, 2⌈rows/pagelen⌉ − 1, at least 1.
fn read_cost(h: &BbcHost, rows: usize) -> u64 {
    let pages = rows.max(1).div_ceil(h.page_len().max(1) as usize) as u64;
    2 * pages - 1
}

/// The pass a round advances when none is in progress (§3.6). At the
/// first round of a process, the host's newest unfinished, non-suspect
/// `repo` sweep since any restore (and since its last finished one), if it
/// is younger than `max_staleness`, is resumed: what it committed is
/// settled, and a workspace it read only in part was in mode R, so it
/// stays there (a bulk sweep commits all of a workspace or none of it).
/// Otherwise a new pass begins now. An unfinished row is never finished
/// later than its own pass, so nothing claims a pass that did not
/// complete.
fn begin_pass(
    store: &mut Store,
    hs: &HostSync,
    s: &BbcSync,
    live: &BTreeMap<RepoKey, lanternfish_scm::store::RepoRecord>,
    started: UnixMillis,
) -> Result<crate::bbc_pass::Pass> {
    // §4: the bound is checked at start from the last finished pass the
    // store holds (its start and finish), then after each pass.
    // The check is advisory: a store error is logged and the pass begins
    // (step 3, re-read LOW-A). Nothing is marked checked and the gauge is
    // not touched, so the check runs again at the next pass (review LOW-2),
    // unless a pass finished here has judged the bound since (R151).
    if !s.bound_checked.load(Ordering::SeqCst) {
        match store.perm_freshness() {
            Ok(fresh) => {
                if !s.bound_checked.swap(true, Ordering::SeqCst)
                    && let Some(f) = fresh.get(hs.id())
                    && let (Some(a), Some(b)) = (f.pass_started, f.pass_finished)
                {
                    pass_bound(hs, s, millis_s(b.0.saturating_sub(a.0)), "start");
                }
            }
            Err(e) => warn(
                hs,
                "bbc_pass_bound_unchecked",
                &[
                    ("error", Value::from(e.to_string())),
                    (
                        "action",
                        Value::from(
                            "the store could not report the last pass, so the revocation \
                             bound was not checked at start; it is checked after this pass, and \
                             at the next one's start if no pass has judged it by then. Check the \
                             store's health",
                        ),
                    ),
                ],
            ),
        }
    }
    if !s.resume_checked.swap(true, Ordering::SeqCst)
        && let Some((id, at)) = store.unfinished_repo_sweep(hs.id())?
        && started.0.saturating_sub(at.0) <= s.max_staleness.as_millis() as i64
    {
        let mut p = crate::bbc_pass::Pass::new(id, at);
        p.done = store
            .repos_in_sweep(id)?
            .into_iter()
            .filter(|k| live.contains_key(k))
            .collect();
        pending_into(store, hs, live, &mut p)?;
        for ws in 0..s.host.workspace_count() {
            let mine: Vec<&RepoKey> = live
                .keys()
                .filter(|k| s.host.workspace_of(&k.repo) == Some(ws))
                .collect();
            let read = mine.iter().filter(|k| p.done.contains(**k)).count();
            if read > 0 && read < mine.len() {
                s.sweep_per_repo(ws);
            }
        }
        info(
            hs,
            "perm_sweep_pass_resumed",
            &[
                ("settled", Value::from(p.done.len())),
                (
                    "age_s",
                    Value::from(started.0.saturating_sub(at.0).max(0) / 1000),
                ),
            ],
        );
        return Ok(p);
    }
    let id = store.begin_sweep(hs.id(), crate::sync::IDENTITY, "repo", started)?;
    let mut p = crate::bbc_pass::Pass::new(id, started);
    pending_into(store, hs, live, &mut p)?;
    Ok(p)
}

/// R115 (M3): repos with pending deny keys are unresolved in any pass, and
/// go first (a restart keeps them, `perm_deny_pending`); one an agreeing
/// re-read committed under the resumed row is not settled by it.
fn pending_into(
    store: &Store,
    hs: &HostSync,
    live: &BTreeMap<RepoKey, lanternfish_scm::store::RepoRecord>,
    p: &mut crate::bbc_pass::Pass,
) -> Result<()> {
    for (k, joined) in store.deny_pending_repos(hs.id())? {
        if !live.contains_key(&k) {
            continue;
        }
        p.done.remove(&k);
        p.mark_suspect(&k, joined);
    }
    Ok(())
}

/// Mode R for workspace `ws` this round (§3.2): its unsettled live repos,
/// suspect ones first (§3.7), then oldest evidence first, each one read on
/// its own and buffered for the round's end. Its discovery listing runs
/// once every read of the workspace is settled, so it never takes room
/// from them; it is not needed for the pass to finish. A pass it did not
/// answer in never clears the undiscovered disclosure its hints drive
/// (R154, `sweep_hints`).
#[allow(clippy::too_many_arguments)]
fn mode_r_workspace(
    store: &mut Store,
    hs: &HostSync,
    s: &BbcSync,
    perms: &Identity,
    ws: usize,
    mine: &[RepoKey],
    live: &BTreeMap<RepoKey, lanternfish_scm::store::RepoRecord>,
    p: &mut crate::bbc_pass::Pass,
    io: &mut RoundIo<'_, '_>,
) -> Result<()> {
    use crate::bbc_pass::cause;
    let h = &s.host;
    let cost = h.cost(&Op::SyncPermsRepo);
    let now = UnixMillis::now();
    // §3.7: suspect and pending re-reads first, then oldest evidence
    // first; a repo whose last read failed with a host fault goes after
    // the rest of its workspace (L-a), so it never holds the head.
    // The reserved repo goes first of all, so the room that has settled at
    // its cost is not spent below it by reads ahead of it in the round
    // ("the reserved read then runs first in the round where it fits").
    let resv = s
        .reservation
        .lock()
        .expect("reservation")
        .as_ref()
        .map(|r| r.repo.clone());
    let mut order: Vec<(bool, bool, bool, i64, RepoKey, u64)> = Vec::new();
    let learned = s.costs.lock().expect("costs").clone();
    for k in mine {
        if p.settled(k) {
            continue;
        }
        let cur = store.current_snapshot(&SnapshotScope::Repo { repo: k.clone() })?;
        let as_of = cur.as_ref().map_or(i64::MIN, |c| c.as_of.0);
        let rows = cur.as_ref().map_or(0, |c| {
            c.grants
                .iter()
                .map(|g| &g.subject)
                .collect::<BTreeSet<_>>()
                .len()
        });
        let c = learned
            .get(k)
            .copied()
            .unwrap_or_else(|| read_cost(h, rows));
        order.push((
            resv.as_ref() != Some(k),
            !p.suspect.contains(k),
            p.faulted.contains(k),
            as_of,
            k.clone(),
            c,
        ));
    }
    order.sort();
    let bucket = perm_bucket(h);
    let line = bucket
        .as_ref()
        .and_then(|b| io.budget.limit(b))
        .map_or(u64::MAX, |l| (l * RESERVE_SHARE_MAX).floor() as u64);
    // L-c: when every read left in the workspace is one held by its own
    // failure, a repo the pass already committed is read first, so an
    // answer of the workspace can tell the repo's fault from the host's.
    // Review M-2 (a): priced at its own cost (learned, else its snapshot's
    // rows), the cheapest that fits the room now, the oldest of equals; if
    // none fits, no probe this round (one that cannot fit would be stopped
    // every round and learn nothing).
    let mut probe: Option<RepoKey> = None;
    if !order.is_empty()
        && order
            .iter()
            .all(|(_, _, f, _, k, _)| *f || p.held.contains(k))
    {
        let room = bucket.as_ref().map_or(f64::INFINITY, |b| {
            io.budget.room(b, Tier::PermSweep, now_s())
        });
        let mut best: Option<(u64, i64, RepoKey)> = None;
        for k in mine {
            if !p.done.contains(k) || h.listed_facts(&k.repo).is_none() {
                continue;
            }
            let cur = store.current_snapshot(&SnapshotScope::Repo { repo: k.clone() })?;
            let as_of = cur.as_ref().map_or(i64::MIN, |c| c.as_of.0);
            let rows = cur.as_ref().map_or(0, |c| {
                c.grants
                    .iter()
                    .map(|g| &g.subject)
                    .collect::<BTreeSet<_>>()
                    .len()
            });
            let c = learned
                .get(k)
                .copied()
                .unwrap_or_else(|| read_cost(h, rows));
            if c as f64 > room || c > line {
                continue;
            }
            if best
                .as_ref()
                .is_none_or(|(bc, ba, _)| (c, as_of) < (*bc, *ba))
            {
                best = Some((c, as_of, k.clone()));
            }
        }
        if let Some((c, _, k)) = best {
            // After the reserved read, which keeps the head.
            let at = usize::from(resv.as_ref() == Some(&order[0].4));
            order.insert(at, (false, false, false, i64::MIN, k.clone(), c));
            probe = Some(k);
        }
    }
    let (mut reads, mut unreadable) = (0usize, 0usize);
    // R115 review M1 and M1': the 403s and the repos' own errors (a 404, a
    // protocol error) of this workspace this round. They settle only if
    // reads of it answered, at least as many as failed (L-d): a workspace
    // whose every read is refused (the perms account lost admin on it), or
    // whose reads mostly fail (an endpoint removed without a retirement
    // flag, an edge answering HTML), holds the pass open, as the bulk
    // path's does.
    let (mut answered, mut refused_here, mut errored_here) = (0usize, Vec::new(), Vec::new());
    // Review M-2 (b): the probe answered, so the workspace's endpoint
    // works and its held repos' failures are their own, however many.
    let mut probe_answered = false;
    for (_, _, _, as_of, k, c) in order {
        if io.stopped.is_some() {
            break;
        }
        let is_probe = probe.as_ref() == Some(&k);
        // L2: no listing row (visibility unknown): not read; the pass
        // waits for the inventory.
        let Some((_, _, seen)) = h.listed_facts(&k.repo) else {
            continue;
        };
        if !is_probe && seen.0 < as_of {
            // L4: its read would be older than its committed snapshot, so
            // it could not commit. Not read until the inventory's
            // `seen_at` moves; a per-repo failure for this pass.
            p.failed.insert(k.clone(), cause::STALE);
            continue;
        }
        // §3.7: the cost rule.
        let mine_resv = s
            .reservation
            .lock()
            .expect("reservation")
            .as_ref()
            .is_some_and(|r| r.repo == k);
        if c > line && !is_probe {
            // More than the account can ever give one read: never
            // attempted, out of service until it reads (its grants age out).
            p.failed.insert(k.clone(), cause::TOO_LARGE);
            over_round(hs, &k, c, io.rho, false, "too_large");
            continue;
        }
        if c as f64 > io.rho && !mine_resv && !is_probe {
            // Oversized: read only through a reservation, one at a time
            // per host, the oldest first (this order).
            let mut r = s.reservation.lock().expect("reservation");
            if r.is_none() {
                *r = Some(Reservation {
                    repo: k.clone(),
                    cost: c,
                    opened: UnixMillis::now(),
                });
                if let Some(b) = &bucket {
                    let t = reserve_terms(io.budget, b, c, io.rho, *io.pages, now_s());
                    io.budget.set_reservation(b, Some(t));
                }
                over_round_warn(hs, &k, c, io.rho);
            }
            continue;
        }
        if let Some(b) = &bucket {
            io.budget.reserved_read(mine_resv);
            let room = io.budget.room(b, Tier::PermSweep, now_s());
            io.budget.reserved_read(false);
            if c > 1 && c as f64 > room {
                // It does not fit the room now: passed over, so it never
                // holds the head of the order.
                continue;
            }
        }
        let mut sent = 0u64;
        let mut refused: Option<Stop> = None;
        io.budget.reserved_read(mine_resv);
        let r = {
            let pacer = &mut *io.pacer;
            let budget = &mut *io.budget;
            let mut gate = || match pacer.charge(hs, store, budget, Tier::PermSweep, &cost) {
                Ok(()) => {
                    sent += 1;
                    Ok(())
                }
                Err(why) => {
                    refused = Some(why);
                    Err(HostError::Throttled {
                        retry_after: None,
                        bucket: lanternfish_scm::cost::BucketId("budget".into()),
                    })
                }
            };
            block_on(h.read_perms_repo(perms, &k.repo, &mut gate))
        };
        io.budget.reserved_read(false);
        if mine_resv {
            // The reservation fired: closed whatever the read gives.
            *s.reservation.lock().expect("reservation") = None;
            if let Some(b) = &bucket {
                io.budget.set_reservation(b, None);
            }
        }
        *io.pages += sent;
        absorb(s, io.budget);
        if let Some(why) = refused {
            // Nothing more is sent this round; the partial read commits
            // nothing.
            *io.stopped = Some(why);
            *io.clean = false;
            if sent > 0 {
                // N1: its cost is at least doubled (to the 600-call line).
                // A stopped probe learns it too, so it is not picked again
                // at a price it cannot meet ((d) re-read LOW-2).
                let grown = (2 * c).min(line).max(sent + 1);
                s.costs.lock().expect("costs").insert(k.clone(), grown);
                // A failed attempt: a stopped reservation, or a read that
                // should have fitted the round. A read that only learned
                // the repo is oversized goes to a reservation instead. A
                // probe's stop is never one (it is not the probe's turn).
                if !is_probe && (mine_resv || grown as f64 <= io.rho) && p.attempt_failed(&k) {
                    over_round(hs, &k, grown, io.rho, mine_resv, "budget");
                }
            }
            break;
        }
        reads += 1;
        match r {
            Ok(snap) => {
                answered += 1;
                probe_answered |= is_probe;
                *io.answered += 1;
                p.faulted.remove(&k);
                p.held.remove(&k);
                s.costs.lock().expect("costs").remove(&k);
                if live.get(&k).is_some_and(|r| r.state == RepoState::Unsynced) {
                    // Readable again: back to active; its permissions stay
                    // pending until this commits.
                    store.set_repo_state(&k, RepoState::Active, "perms readable", now)?;
                }
                io.swept.insert(k.clone());
                io.snaps.push(snap);
            }
            Err(HostError::PermsUnreadable { .. }) => {
                // Fail closed at once (§21.4): nobody may read what we
                // cannot see the ACL of.
                unreadable += 1;
                *io.clean = false;
                warn(
                    hs,
                    "perm_repo_unreadable",
                    &[("repo", Value::from(k.repo.as_str()))],
                );
                if live
                    .get(&k)
                    .is_some_and(|r| matches!(r.state, RepoState::Active | RepoState::Quarantined))
                {
                    store.set_repo_state(&k, RepoState::Unsynced, "permissions unreadable", now)?;
                }
                if !is_probe {
                    refused_here.push(k.clone());
                }
            }
            Err(e) if coverage_unknown(&e) => {
                // A 429 or a dead token: coverage unknown, the repo stays
                // unsettled, and nothing more is asked this round.
                *io.clean = false;
                warn(
                    hs,
                    "perm_repo_failed",
                    &[
                        ("repo", Value::from(k.repo.as_str())),
                        ("error", Value::from(e.to_string())),
                    ],
                );
                *io.stopped = Some(if e.class() == ErrorClass::Throttled {
                    Stop::Throttled
                } else {
                    token_refused(s, "perms");
                    Stop::Credential
                });
                break;
            }
            Err(e) if host_fault(&e) => {
                // R115 review M1: a fault of the host, not of this repo (a
                // 5xx, a network failure, a BBC 410 or brownout). Nothing
                // is settled, the pass stays open, and nothing more is
                // asked this round.
                *io.clean = false;
                warn(
                    hs,
                    "perm_repo_failed",
                    &[
                        ("repo", Value::from(k.repo.as_str())),
                        ("error", Value::from(e.to_string())),
                    ],
                );
                // L-a: a repo that faults again after others of its
                // workspace answered in this round, having gone after them,
                // faults on its own: a failed attempt (N1). The first read
                // of a round never counts, so a host outage settles nothing.
                if !is_probe {
                    if answered > 0 && p.faulted.contains(&k) && p.attempt_failed(&k) {
                        over_round(hs, &k, sent, io.rho, false, "host_fault");
                    }
                    p.faulted.insert(k.clone());
                }
                *io.stopped = Some(Stop::HostFault);
                break;
            }
            Err(e) => {
                // Review 3 nit: a failed read clears the round's clean flag.
                *io.clean = false;
                warn(
                    hs,
                    "perm_repo_failed",
                    &[
                        ("repo", Value::from(k.repo.as_str())),
                        ("error", Value::from(e.to_string())),
                    ],
                );
                if is_probe {
                    continue;
                }
                if lanternfish_scm::hosts::bbcloud::is_listing_shift(&e) {
                    // R111's boundary re-read refused it: retried once.
                    if p.attempt_failed(&k) {
                        over_round(hs, &k, sent, io.rho, false, "reread");
                    }
                } else {
                    // Its own error (a 404 for a repo moved away, L3; a
                    // protocol error): the pass finishes over it, and its
                    // grants age out on their own clock (M7), but only
                    // beside answered reads of the workspace (M1', L-d).
                    errored_here.push(k.clone());
                }
            }
        }
    }
    if reads > 0 && unreadable == reads {
        *io.perms_unreadable += 1;
    }
    let failed_here = refused_here.len() + errored_here.len();
    if answered > 0 && (answered >= failed_here || probe_answered) {
        for k in refused_here {
            p.held.remove(&k);
            p.failed.insert(k, cause::UNREADABLE);
        }
        for k in errored_here {
            p.held.remove(&k);
            p.failed.insert(k, cause::ERROR);
        }
    } else {
        p.held.extend(refused_here);
        p.held.extend(errored_here);
    }
    // S3: the perms account's own listing of the workspace, once a pass,
    // after its reads.
    if io.stopped.is_none()
        && !p.answered.contains(&ws)
        && mine.iter().all(|k| p.settled(k) || io.swept.contains(k))
    {
        let mut sent = 0u64;
        let mut refused: Option<Stop> = None;
        let r = {
            let pacer = &mut *io.pacer;
            let budget = &mut *io.budget;
            let mut gate = || match pacer.charge(hs, store, budget, Tier::PermSweep, &cost) {
                Ok(()) => {
                    sent += 1;
                    Ok(())
                }
                Err(why) => {
                    refused = Some(why);
                    Err(HostError::Throttled {
                        retry_after: None,
                        bucket: lanternfish_scm::cost::BucketId("budget".into()),
                    })
                }
            };
            block_on(h.discover_repos(perms, ws, &mut gate))
        };
        *io.pages += sent;
        absorb(s, io.budget);
        match (refused, r) {
            (Some(why), _) => {
                *io.stopped = Some(why);
                *io.clean = false;
                info(
                    hs,
                    "bbc_discovery_deferred",
                    &[("workspace", Value::from(ws))],
                );
            }
            (None, Ok(hints)) => {
                p.hints.extend(hints);
                p.answered.insert(ws);
            }
            (None, Err(e)) => {
                *io.clean = false;
                warn(
                    hs,
                    "bbc_discovery_failed",
                    &[
                        ("workspace", Value::from(ws)),
                        ("error", Value::from(e.to_string())),
                    ],
                );
                if coverage_unknown(&e) {
                    *io.stopped = Some(if e.class() == ErrorClass::Throttled {
                        Stop::Throttled
                    } else {
                        Stop::Credential
                    });
                } else if host_fault(&e) {
                    *io.stopped = Some(Stop::HostFault);
                }
            }
        }
    }
    Ok(())
}

/// R115 review M1: an error that says nothing about the repo read (a 5xx, a
/// network failure, an unresolved workspace, a BBC 410 or brownout,
/// `PlatformRetired`). Only a listing shift is N1's failed attempt.
fn host_fault(e: &HostError) -> bool {
    match e {
        HostError::PlatformRetired { .. } => true,
        HostError::Transient { .. } => !lanternfish_scm::hosts::bbcloud::is_listing_shift(e),
        _ => false,
    }
}

/// `bbc_perm_repo_over_round` (§7) at error: the repo failed twice in this
/// pass, or costs more than the account can ever give one read, and is
/// out of service until it reads (its grants age out; §3.7).
fn over_round(hs: &HostSync, k: &RepoKey, cost: u64, rho: f64, reserved: bool, why: &str) {
    crate::log::event(
        crate::config::LogLevel::Error,
        "sync",
        "bbc_perm_repo_over_round",
        &[
            ("host", Value::from(hs.id().as_str())),
            ("repo", Value::from(k.repo.as_str())),
            ("cost", Value::from(cost)),
            ("round_room", Value::from(rho.floor() as u64)),
            ("reserved", Value::from(reserved)),
            ("cause", Value::from(why)),
            (
                "action",
                Value::from(
                    "this repository's permissions cannot be read in this pass; it is refused \
                     once its evidence passes max_staleness_s, and the pass finishes over it",
                ),
            ),
        ],
    );
}

/// `bbc_perm_repo_over_round` at warn (§7): the repo costs more than one
/// round's room and is read through a reservation (§3.7).
fn over_round_warn(hs: &HostSync, k: &RepoKey, cost: u64, rho: f64) {
    warn(
        hs,
        "bbc_perm_repo_over_round",
        &[
            ("repo", Value::from(k.repo.as_str())),
            ("cost", Value::from(cost)),
            ("round_room", Value::from(rho.floor() as u64)),
            ("reserved", Value::from(true)),
            ("cause", Value::from("oversized")),
        ],
    );
}

/// Judge the round's batch once and commit it (§3.5). A suspect batch is
/// committed in one transaction under its own `repo` sweep row, begun,
/// marked suspect and finished, so the pass's row is never tainted (H1,
/// N5); a mass-deny batch's deny keys are recorded as pending (M3), and
/// its repos are re-read first next round and hold the pass open. A clean
/// batch commits under the pass's row: `Committed` settles a repo unless
/// it still has pending deny keys (an agreeing re-read short of
/// `confirm`, N2), `Stale` is a per-repo failure (M6). Returns (repos
/// committed, suspect).
fn commit_round(
    store: &mut Store,
    hs: &HostSync,
    p: &mut crate::bbc_pass::Pass,
    snaps: &[PermSnapshot],
    started: UnixMillis,
) -> Result<(usize, bool)> {
    if snaps.is_empty() {
        return Ok((0, false));
    }
    let a = assess_round(store, snaps)?;
    let now = UnixMillis::now();
    let confirm = lanternfish_scm::guard::GuardConfig::default().confirm;
    if a.is_suspect() {
        let (_, keys) = store.commit_suspect_batch(
            hs.id(),
            crate::sync::IDENTITY,
            snaps,
            &a,
            started,
            confirm,
            now,
        )?;
        for snap in snaps {
            if let SnapshotScope::Repo { repo } = &snap.scope {
                p.mark_suspect(repo, now);
            }
        }
        deny_pending_report(store, hs, p, keys)?;
        return Ok((0, true));
    }
    let (mut n, mut agreed) = (0, false);
    for snap in snaps {
        let SnapshotScope::Repo { repo } = &snap.scope else {
            continue;
        };
        match store.commit_perm_snapshot(snap, &a, Some(p.sweep), now)? {
            SnapshotCommit::Committed { .. } => {
                p.failed.remove(repo);
                if store.deny_pending(repo)?.is_empty() {
                    p.done.insert(repo.clone());
                    p.clear_suspect(repo);
                    n += 1;
                } else {
                    // N2: agreed, not yet confirmed. Still unresolved.
                    p.mark_suspect(repo, now);
                    agreed = true;
                }
            }
            SnapshotCommit::Stale { .. } => {
                p.failed.insert(repo.clone(), crate::bbc_pass::cause::STALE);
            }
            SnapshotCommit::Suspect { .. } => {
                p.mark_suspect(repo, now);
            }
        }
    }
    if agreed {
        deny_pending_report(store, hs, p, 0)?;
    }
    Ok((n, false))
}

/// `bbc_perm_deny_pending` (§7, warn): deny keys of a mass-deny batch
/// await confirmation; their readers stay suspended meanwhile.
fn deny_pending_report(
    store: &Store,
    hs: &HostSync,
    p: &crate::bbc_pass::Pass,
    recorded: usize,
) -> Result<()> {
    let repos = store.deny_pending_repos(hs.id())?;
    if repos.is_empty() && recorded == 0 {
        return Ok(());
    }
    let mut keys = 0usize;
    for k in repos.keys() {
        keys += store.deny_pending(k)?.len();
    }
    warn(
        hs,
        "bbc_perm_deny_pending",
        &[
            ("count", Value::from(keys)),
            ("repos", Value::from(repos.len())),
            ("recorded", Value::from(recorded)),
            (
                "confirm",
                Value::from(lanternfish_scm::guard::GuardConfig::default().confirm),
            ),
            ("unresolved", Value::from(p.suspect.len())),
            (
                "action",
                Value::from(
                    "a mass revocation is being confirmed by re-reads in later rounds; its \
                     readers stay suspended meanwhile",
                ),
            ),
        ],
    );
    Ok(())
}

/// N6: a suspect repo that has not resolved by the time `max_staleness`
/// has passed since it became suspect (L7: not its snapshot's `as_of`,
/// which an agreeing re-read advances) leaves the pass as a per-repo
/// failure, logged at error, so it cannot hold the pass open for good.
/// Also once the pass is `max_staleness` less one round interval old
/// (LOW-4), whenever the repo joined. Its pending keys are dropped: a
/// later read starts again.
fn age_out_suspects(
    store: &mut Store,
    hs: &HostSync,
    s: &BbcSync,
    p: &mut crate::bbc_pass::Pass,
) -> Result<()> {
    let now = UnixMillis::now();
    let bound = s.max_staleness.as_millis() as i64;
    // LOW-4 (review 2c): bounded by the pass as well, at its start plus
    // `max_staleness` less one round interval (at most half the bound), so
    // a repo that turned suspect late does not hold the pass open past the
    // age of the evidence the pass committed first.
    let margin = (s.sweep_every.as_millis() as i64).min(bound / 2);
    let pass_due = now.0.saturating_sub(p.started.0) > bound - margin;
    for k in p.suspect.clone() {
        let since = p.suspect_since.get(&k).map_or(now.0, |t| t.0);
        if pass_due || now.0.saturating_sub(since) > bound {
            p.clear_suspect(&k);
            store.drop_deny_pending(&k)?;
            p.failed
                .insert(k.clone(), crate::bbc_pass::cause::SUSPECT_AGED);
            crate::log::event(
                crate::config::LogLevel::Error,
                "sync",
                "bbc_perm_deny_pending",
                &[
                    ("host", Value::from(hs.id().as_str())),
                    ("repo", Value::from(k.repo.as_str())),
                    ("cause", Value::from("aged_out")),
                ],
            );
        }
    }
    Ok(())
}

/// A pass finished: `perm_sweep_pass` (§7), and what the old single-round
/// sweep reported when every workspace answered: its cost (only for a
/// pass of one round; a longer pass spends each round's room by design)
/// and the pass's discovery hints (S3).
fn pass_finished(
    store: &mut Store,
    hs: &HostSync,
    s: &BbcSync,
    budget: &mut Budget,
    perms: &Identity,
    p: crate::bbc_pass::Pass,
) -> Result<()> {
    let calls: u64 = p.ws_calls.values().sum();
    let now = UnixMillis::now();
    let d = millis_s(now.0.saturating_sub(p.started.0));
    {
        let mut st = s.status.lock().expect("bbc status");
        st.pass_seconds = Some(d);
        st.pass_progress = Some(0.0);
    }
    // R151 (R115 step 3 review NIT-1): a pass this process finished
    // supersedes the start check, so a store that recovers does not have
    // it judge the same pass again.
    s.bound_checked.store(true, Ordering::SeqCst);
    pass_bound(hs, s, d, "pass");
    info(
        hs,
        "perm_sweep_pass",
        &[
            ("mode", Value::from(pass_mode(s))),
            ("rounds", Value::from(p.rounds)),
            ("calls", Value::from(calls)),
            (
                "duration_s",
                Value::from(now.0.saturating_sub(p.started.0).max(0) / 1000),
            ),
            ("repos", Value::from(p.done.len())),
            ("failed", Value::from(p.failed.len())),
        ],
    );
    let ws_calls: Vec<u64> = (0..s.host.workspace_count())
        .map(|ws| p.ws_calls.get(&ws).copied().unwrap_or(0))
        .collect();
    let unanswered: BTreeSet<String> = (0..s.host.workspace_count())
        .filter(|ws| !p.answered.contains(ws))
        .map(|ws| {
            s.host
                .workspace_slug(ws)
                .map_or_else(|| ws.to_string(), str::to_ascii_lowercase)
        })
        .collect();
    sweep_report(
        store,
        hs,
        s,
        budget,
        calls,
        &ws_calls,
        perms,
        p.rounds == 1,
        p.hints,
        unanswered,
    )
}

/// Whole seconds in a span of milliseconds (0 when negative).
fn millis_s(ms: i64) -> u64 {
    ms.max(0) as u64 / 1000
}

/// §4's round wait allowance (W) and inventory interval (L), seconds.
pub const BOUND_W_S: u64 = 600;
pub const BOUND_L_S: u64 = 900;

/// R115 step (f), §4 and §7 (item 16): the corrected revocation bound
/// for a pass of `d` seconds, D + I + W + L (mode R; the bulk path is a
/// pass of one round and has the same bound). When it exceeds the host's
/// `max_staleness` the oldest repositories go stale before their next
/// read and are refused (fail closed, unchanged; the daemon never raises
/// `max_staleness_s`): `bbc_sweep_pass_over_staleness` says so, and
/// `lf_bbc_sweep_over_budget` reads 1. Otherwise the gauge clears.
fn pass_bound(hs: &HostSync, s: &BbcSync, d: u64, at: &'static str) {
    let bound = bound_for(s, d);
    let over = bound > s.max_staleness.as_secs();
    s.status.lock().expect("bbc status").sweep_over_budget = over.then_some(bound);
    if over {
        over_staleness(hs, s, d, bound, at);
    }
}

/// §4's bound for a pass of `d` seconds: D + I + W + L.
fn bound_for(s: &BbcSync, d: u64) -> u64 {
    d + bound_floor_s(s.sweep_every.as_secs())
}

/// R74 Track A F9: the bound's fixed floor I + W + L for a round
/// interval of `interval_s` (`perms.repo_sweep_interval_s`), the bound of
/// a pass of no time at all. A `max_staleness_s` at or below it is over
/// the bound at every pass, whatever the workspace's size
/// (`check-config` warns, [`Config::warnings`]).
///
/// [`Config::warnings`]: crate::config::Config::warnings
pub fn bound_floor_s(interval_s: u64) -> u64 {
    interval_s + BOUND_W_S + BOUND_L_S
}

/// What `bbc_sweep_pass_over_staleness` tells the operator to do, for a
/// host whose `max_staleness_s` is `max_s` and whose bound's floor is
/// `floor_s` ([`bound_floor_s`]). At or below the floor no workspace size
/// fits, so the size advice would mislead (R74 Track A F9).
pub fn over_staleness_action(max_s: u64, floor_s: u64) -> String {
    if max_s <= floor_s {
        format!(
            "the configured max_staleness_s ({max_s} s) is at or below the bound's fixed floor \
             of {floor_s} s (repo_sweep_interval_s + the {BOUND_W_S} s round wait + the \
             {BOUND_L_S} s inventory interval): no workspace size fits, so repositories are refused between reads \
             (fail closed). Raise max_staleness_s above {floor_s} s, or shorten \
             repo_sweep_interval_s (check-config warns; the daemon never raises it; operator \
             guide §2.2.3)"
        )
    } else {
        "a repository's permissions can go longer than max_staleness_s between \
         reads, so the oldest repositories are refused until their next read \
         (fail closed); a workspace of this size is outside the supported scope \
         until the permission endpoint's limit is measured. Give the perms role \
         its own token on its own Bitbucket account, or raise max_staleness_s \
         deliberately (the daemon never does; operator guide §2.2.3)"
            .to_string()
    }
}

/// Review LOW-1: a round that leaves the pass open checks the bound from
/// the time the pass has run so far. Past `max_staleness` it raises the
/// gauge (never lowers it: the pass's finish decides that) and warns
/// once per pass (`checked: running`), before the pass finishes.
fn running_bound(hs: &HostSync, s: &BbcSync, p: &mut crate::bbc_pass::Pass) {
    let e = millis_s(UnixMillis::now().0.saturating_sub(p.started.0));
    let bound = bound_for(s, e);
    if bound <= s.max_staleness.as_secs() {
        return;
    }
    {
        let mut st = s.status.lock().expect("bbc status");
        st.sweep_over_budget = Some(st.sweep_over_budget.map_or(bound, |b| b.max(bound)));
    }
    if !p.over_bound_warned {
        p.over_bound_warned = true;
        over_staleness(hs, s, e, bound, "running");
    }
}

/// `bbc_sweep_pass_over_staleness` (warn): item 16's bound is over.
fn over_staleness(hs: &HostSync, s: &BbcSync, d: u64, bound: u64, at: &'static str) {
    let max_s = s.max_staleness.as_secs();
    let floor_s = bound_floor_s(s.sweep_every.as_secs());
    warn(
        hs,
        "bbc_sweep_pass_over_staleness",
        &[
            ("bound_s", Value::from(bound)),
            ("pass_s", Value::from(d)),
            ("floor_s", Value::from(floor_s)),
            ("max_staleness_s", Value::from(max_s)),
            ("mode", Value::from(pass_mode(s))),
            ("checked", Value::from(at)),
            ("action", Value::from(over_staleness_action(max_s, floor_s))),
        ],
    );
}

/// `R` when any workspace is read per repo, else `bulk`.
fn pass_mode(s: &BbcSync) -> &'static str {
    if s.per_repo.lock().expect("per_repo").is_empty() {
        "bulk"
    } else {
        "R"
    }
}

/// One permission round of a Bitbucket Cloud host (SCM design §21.4,
/// §21.5). Moves first (normally already applied after the inventory),
/// then the bulk sweep per workspace (all-or-nothing per workspace;
/// `PermsUnreadable` makes every repo of that workspace, and every repo
/// whose workspace is unknown, `unsynced`), then per-repo syncs for moved
/// repos and repos still `pending`, then the delegated users with their
/// deny evidence (suspensions, never deletions). A sweep is complete only
/// if every live stored repo got a snapshot.
///
/// **Metering (R78, B4).** Every REST call of the sweep (each page) and of
/// the per-repo syncs (the repo read and its rows) is charged to the
/// loop's budget before it is sent: `perm_sweep` for the sweep,
/// `perm_active` for per-repo syncs, as GitLab's round does. Throttle
/// signals are drained into the budget after each call, so a 429 pauses
/// the perms bucket at once: the round stops (the next workspace is not
/// asked), and while the pause lasts the next round's first charge is
/// refused before anything is sent. A stopped round commits what it read,
/// never finishes the sweep (coverage unknown), and closes nothing: the
/// evidence ages, D4 refuses it at `max_staleness`, and the view discloses
/// the age. Repos not reached are queued for the next round. A full bucket
/// is waited for, up to [`PERM_ROUND_WAIT_MAX`] per round. Every page of
/// one repo's rows in a per-repo sync is charged (R87), and so is each
/// page boundary's re-read (R111).
#[allow(clippy::too_many_arguments)]
pub(crate) fn round(
    store: &mut Store,
    hs: &HostSync,
    s: &BbcSync,
    repo_due: bool,
    user_due: bool,
    budget: &mut Budget,
    stop: &AtomicBool,
    saved: &mut crate::sync::SavedBudget,
) -> Result<()> {
    let h = &s.host;
    // R87 review LOW-1: before anything can wait on the budget.
    bbc_retract_tokenless(store, hs)?;
    let Some(perms) = h.identity_for(BbcRole::Perms) else {
        warn(hs, "no_perms_identity", &[]);
        return Ok(());
    };
    credential_checks(hs, s, budget);
    let mut pacer = Pacer {
        s,
        gate: crate::gate::BudgetGate::new(stop, s.round_wait_max),
        saved,
    };
    // R115 (d), §3.7 N4: an open reservation caps every charge on the
    // perms bucket this round (the budget may have been rebuilt since). ρ
    // is the round's room at its start, as the sweep's tier sees it with
    // no reservation (review LOW-b: not the reserved read's view, which
    // counts the other tiers' shares).
    let rho = match perm_bucket(h) {
        Some(b) => {
            let r = s.reservation.lock().expect("reservation").clone();
            budget.set_reservation(&b, None);
            let rho = budget.room(&b, Tier::PermSweep, now_s());
            if let Some(r) = r {
                let t = reserve_terms(budget, &b, r.cost, rho, 0, now_s());
                budget.set_reservation(&b, Some(t));
            }
            rho
        }
        None => 0.0,
    };
    let mut answered_reads = 0usize;
    // Moves the store cannot see (§21.3); idempotent if already applied.
    bbc_moves(store, hs)?;
    let mut targeted: BTreeSet<RepoKey> = h.take_retargeted();
    let now = UnixMillis::now();
    let live: BTreeMap<RepoKey, lanternfish_scm::store::RepoRecord> = store
        .repos_for_host(hs.id())?
        .into_iter()
        .filter(|r| r.state != RepoState::Gone)
        .map(|r| (r.key.clone(), r))
        .collect();
    // R142 final pass A, MEDIUM-1 (the class): the adapter knows only
    // repos the store holds live, however the others went and whatever
    // read taught the adapter their uuid since (a workspace listing that
    // fails part way has learned its earlier pages' rows, but the store
    // keeps the workspace as it was: a `Gone` repo stays gone, a new one
    // stays unstored). A permission row naming any other repo is then a
    // discovery hint (R154 discloses it), never a repo silently swept and
    // never searched. A listing that names it again stores or revives it
    // before the next round (`sync::revive`).
    let uuids: BTreeSet<&str> = live.keys().map(|k| k.repo.as_str()).collect();
    h.forget_unless(&|u| uuids.contains(u));
    // Hints left by the last user round's listings (a user's own token
    // sees a repo the inventory does not list): logged as before. The
    // sweep's own hints are counted below (S3).
    let discovered = h.take_discovered();
    if !discovered.is_empty() {
        info(
            hs,
            "discovery_hints",
            &[
                ("repos", Value::from(discovered.len())),
                ("source", Value::from("user_listing")),
            ],
        );
    }
    let mut swept: BTreeSet<RepoKey> = BTreeSet::new();
    // Set when the budget stops the round (R78, B4): nothing more is asked
    // of the host this round.
    let mut stopped: Option<Stop> = None;
    // Workspaces whose sweep this round answered `PermsUnreadable` (R91):
    // when it is every configured one, the per-repo syncs are skipped.
    let mut perms_unreadable = 0usize;
    if repo_due {
        let started = UnixMillis::now();
        // R115: the pass this round advances (§3.1): resumed after a
        // restart, else begun now.
        let mut p = match s.pass.lock().expect("pass").take() {
            Some(p) => p,
            None => begin_pass(store, hs, s, &live, started)?,
        };
        p.rounds += 1;
        // R115 (d), §3.7: a reservation whose repo left the pass is
        // closed; one that has not fired by its deadline is a failed
        // attempt (the second ends the repo's turn, at error).
        {
            let mut r = s.reservation.lock().expect("reservation");
            let close = r.as_ref().map(|v| {
                let gone = !live.contains_key(&v.repo) || p.settled(&v.repo);
                let late = now.0.saturating_sub(v.opened.0) > s.reserve_deadline.as_millis() as i64;
                (v.clone(), gone, late)
            });
            if let Some((v, gone, late)) = close
                && (gone || late)
            {
                *r = None;
                if let Some(b) = perm_bucket(h) {
                    budget.set_reservation(&b, None);
                }
                if late && !gone && p.attempt_failed(&v.repo) {
                    over_round(hs, &v.repo, v.cost, rho, true, "deadline");
                }
            }
        }
        let mut snaps = Vec::new();
        // Every workspace this round reached answered, and nothing was
        // stopped: the perms token worked.
        let mut round_clean = true;
        let mut pages = 0u64;
        let mut first_pages: Vec<(usize, u64)> = Vec::new();
        let sweep_cost = h.cost(&Op::SyncPermsRepo);
        // R119: the sweep's size, once per process: one `pagelen=1` call a
        // workspace, charged like a sweep page. It waits until every
        // workspace's uuid is known (after the first listing), so it never
        // asks a lookup of its own. A budget stop leaves it for the next
        // round; any other failure is an unknown size, and a refused token
        // or a 429 stops it there, as it stops the sweep.
        if !s.sized.load(Ordering::SeqCst) && h.workspaces_resolved() {
            let mut sizes = Vec::new();
            let mut held = false;
            for ws in 0..h.workspace_count() {
                if h.workspace_refused(ws) {
                    // Review L3: its pin was refused, so it is not read
                    // (and its error would name it): unknown.
                    sizes.push(WorkspaceSize {
                        workspace: ws.to_string(),
                        rows: None,
                        source: "unknown",
                        calls: None,
                    });
                    continue;
                }
                let mut refused = false;
                let r = {
                    let mut gate =
                        || match pacer.charge(hs, store, budget, Tier::PermSweep, &sweep_cost) {
                            Ok(()) => Ok(()),
                            Err(_) => {
                                refused = true;
                                Err(HostError::Throttled {
                                    retry_after: None,
                                    bucket: lanternfish_scm::cost::BucketId("budget".into()),
                                })
                            }
                        };
                    block_on(h.sweep_rows(&perms, ws, &mut gate))
                };
                absorb(s, budget);
                if refused {
                    held = true;
                    break;
                }
                let mut halt = false;
                let rows = r.unwrap_or_else(|e| {
                    halt = coverage_unknown(&e);
                    warn(
                        hs,
                        "bbc_sweep_sizing_failed",
                        &[
                            ("workspace", Value::from(ws)),
                            ("error", Value::from(e.to_string())),
                        ],
                    );
                    None
                });
                sizes.push(WorkspaceSize {
                    workspace: ws.to_string(),
                    rows,
                    source: if rows.is_some() { "size" } else { "unknown" },
                    calls: rows.map(|n| sweep_calls(n, h.page_len())),
                });
                if halt {
                    break;
                }
            }
            // Workspaces not asked (after a stop) are unknown.
            for ws in sizes.len()..h.workspace_count() {
                if held {
                    break;
                }
                sizes.push(WorkspaceSize {
                    workspace: ws.to_string(),
                    rows: None,
                    source: "unknown",
                    calls: None,
                });
            }
            if !held {
                // Once per process whatever the outcome: no limit known
                // (no perms bucket) records nothing, and the first
                // completed sweep's count fills it in.
                s.sized.store(true, Ordering::SeqCst);
                if let Some(z) = size_band(s, budget, sizes, false) {
                    record_sizing(hs, s, z, "size");
                }
            }
        }
        let ws_of: BTreeMap<RepoKey, Option<usize>> = live
            .keys()
            .map(|k| (k.clone(), h.workspace_of(&k.repo)))
            .collect();
        // §3.7: the reserved read runs first in the round where it fits,
        // so its workspace goes first.
        let mut ws_order = p.ws_order(&ws_of, h.workspace_count());
        let resv_ws = s
            .reservation
            .lock()
            .expect("reservation")
            .as_ref()
            .and_then(|r| h.workspace_of(&r.repo.repo));
        if let Some(i) = resv_ws.and_then(|w| ws_order.iter().position(|x| *x == w)) {
            let w = ws_order.remove(i);
            ws_order.insert(0, w);
        }
        for ws in ws_order {
            if stopped.is_some() {
                break;
            }
            let mine: Vec<RepoKey> = ws_of
                .iter()
                .filter(|(_, w)| **w == Some(ws))
                .map(|(k, _)| k.clone())
                .collect();
            if p.answered.contains(&ws) && mine.iter().all(|k| p.settled(k)) {
                // Its part of the pass is done: the rest get the room.
                continue;
            }
            p.reached.insert(ws, started);
            let calls_before = pages;
            if s.is_per_repo(ws) {
                mode_r_workspace(
                    store,
                    hs,
                    s,
                    &perms,
                    ws,
                    &mine,
                    &live,
                    &mut p,
                    &mut RoundIo {
                        pacer: &mut pacer,
                        budget,
                        snaps: &mut snaps,
                        swept: &mut swept,
                        pages: &mut pages,
                        stopped: &mut stopped,
                        clean: &mut round_clean,
                        perms_unreadable: &mut perms_unreadable,
                        rho,
                        answered: &mut answered_reads,
                    },
                )?;
                *p.ws_calls.entry(ws).or_default() += pages - calls_before;
                continue;
            }
            let mut refused: Option<Stop> = None;
            let r = {
                let mut gate =
                    || match pacer.charge(hs, store, budget, Tier::PermSweep, &sweep_cost) {
                        Ok(()) => {
                            pages += 1;
                            Ok(())
                        }
                        Err(why) => {
                            refused = Some(why);
                            Err(HostError::Throttled {
                                retry_after: None,
                                bucket: lanternfish_scm::cost::BucketId("budget".into()),
                            })
                        }
                    };
                block_on(h.sweep_perms_metered(&perms, ws, &mut gate))
            };
            *p.ws_calls.entry(ws).or_default() += pages - calls_before;
            if let Some(rows) = h.take_sweep_size(ws) {
                first_pages.push((ws, rows));
            }
            absorb(s, budget);
            match r {
                Ok(sw) => {
                    p.answered.insert(ws);
                    for s in sw.snapshots {
                        let SnapshotScope::Repo { repo } = &s.scope else {
                            continue;
                        };
                        let Some(rec) = live.get(repo) else {
                            continue;
                        };
                        if rec.state == RepoState::Unsynced {
                            // Readable again: back to active; its
                            // permissions stay pending until this commits.
                            store.set_repo_state(repo, RepoState::Active, "perms readable", now)?;
                        }
                        swept.insert(repo.clone());
                        snaps.push(s);
                    }
                }
                Err(_) if refused.is_some() => {
                    // Our own budget said no before the call: nothing was
                    // sent. Nothing of this workspace's listing is
                    // committed (pages from different rounds would mix
                    // states); the pass stays open.
                    round_clean = false;
                    stopped = refused;
                    if matches!(refused, Some(Stop::Budget)) {
                        // R115: from the next round this workspace is read
                        // per repo, across rounds (mode R), so its pass
                        // finishes; disclosed here.
                        sweep_stopped(hs, s, budget, pages, ws, &perms);
                        s.sweep_per_repo(ws);
                    }
                    break;
                }
                Err(e) => {
                    round_clean = false;
                    if let HostError::PermsUnreadable { .. } = e {
                        perms_unreadable += 1;
                        // Fail closed: nobody may read what we cannot see the
                        // ACL of (§21.4). A repo the adapter cannot place
                        // in a workspace may be in this one: closed too.
                        for (k, r) in &live {
                            // Quarantined repos stay readable while their
                            // permissions are ok: fail them closed too.
                            if h.workspace_of(&k.repo).is_none_or(|w| w == ws)
                                && matches!(r.state, RepoState::Active | RepoState::Quarantined)
                            {
                                store.set_repo_state(
                                    k,
                                    RepoState::Unsynced,
                                    "permissions unreadable",
                                    now,
                                )?;
                            }
                        }
                    }
                    let refused = matches!(
                        e.class(),
                        ErrorClass::CredentialFailure | ErrorClass::PermsUnreadable
                    );
                    let mut fields = vec![
                        ("workspace", Value::from(ws)),
                        ("error", Value::from(e.to_string())),
                    ];
                    if refused {
                        // Name the token (S1): the whole workspace is now
                        // unsynced (or unread) because of it.
                        token_refused(s, "perms");
                        fields.push(("identity_role", Value::from("perms")));
                        fields.push((
                            "action",
                            Value::from(
                                "the perms token (sync_identity) was refused: check its expiry \
                                 and revocation, and that its account is still a workspace \
                                 admin; this workspace serves nothing until it works",
                            ),
                        ));
                    }
                    warn(hs, "perm_sweep_failed", &fields);
                    if coverage_unknown(&e) {
                        // A 429 (now in the budget) or a dead token: the
                        // next workspace would get the same answer. Stop
                        // calling; the next round's first charge decides.
                        stopped = Some(if e.class() == ErrorClass::Throttled {
                            Stop::Throttled
                        } else {
                            Stop::Credential
                        });
                        break;
                    }
                }
            }
        }
        // A bulk sweep's discovery hints wait for the pass's end (R87).
        p.hints.extend(h.take_discovered());
        // The round's batch, judged once and committed (§3.5).
        let res = commit_round(store, hs, &mut p, &snaps, started);
        // Review NIT-3: the stop is logged even when the commit failed
        // (at warn: nothing was committed).
        let committed = res.as_ref().map_or(0, |(c, _)| *c);
        if let Some(why) = stopped {
            let fields = [
                ("reason", Value::from(why.as_str())),
                ("part", Value::from("repo_sweep")),
            ];
            // R115 §7: a budget stop is normal for a large workspace, so it
            // is info when the pass advanced in this round.
            if matches!(why, Stop::Budget) && committed > 0 {
                info(hs, "perm_round_deferred", &fields);
            } else {
                warn(hs, "perm_round_deferred", &fields);
            }
        }
        let (committed, suspect) = res?;
        age_out_suspects(store, hs, s, &mut p)?;
        // Live repos no read can reach yet (the adapter has no listing row
        // for them): the pass waits for the inventory, and says so.
        let uncovered = live
            .keys()
            .filter(|k| !p.settled(k))
            .filter(|k| h.workspace_of(&k.repo).is_none() || h.listed_facts(&k.repo).is_none())
            .count();
        if uncovered > 0 {
            warn(
                hs,
                "perm_sweep_uncovered",
                &[("repos", Value::from(uncovered))],
            );
        }
        let bulk_unanswered =
            (0..h.workspace_count()).any(|ws| !s.is_per_repo(ws) && !p.answered.contains(&ws));
        let finish = p.finishes(live.keys(), bulk_unanswered);
        if !finish {
            let settled = live.keys().filter(|k| p.settled(k)).count();
            s.status.lock().expect("bbc status").pass_progress =
                Some(settled as f64 / live.len().max(1) as f64);
            running_bound(hs, s, &mut p);
        }
        if finish {
            store.finish_sweep(p.sweep, p.done.len() as u64, UnixMillis::now())?;
        }
        info(
            hs,
            "perm_sweep",
            &[
                ("covered", Value::from(committed)),
                ("complete", Value::from(finish)),
                ("failed", Value::from(p.failed.len())),
                ("suspect", Value::from(suspect)),
            ],
        );
        if !round_clean && answered_reads > 0 && stopped != Some(Stop::Credential) {
            // L3: a perms read answered and no credential stop: the token
            // works, though the round was not clean.
            token_worked(s, "perms");
        }
        if round_clean {
            token_worked(s, "perms");
        } else {
            size_from_first_pages(
                hs,
                s,
                budget,
                &first_pages,
                matches!(stopped, Some(Stop::Budget)),
            );
        }
        if finish {
            pass_finished(store, hs, s, budget, &perms, p)?;
        } else {
            *s.pass.lock().expect("pass") = Some(p);
        }
    }
    // Repos still pending (new since the last sweep, or reset): their own
    // per-repo sync, so they do not wait for the next sweep.
    for r in store.repos_for_host(hs.id())? {
        if r.state == RepoState::Active && r.perm_state == PermState::Pending {
            targeted.insert(r.key);
        }
    }
    let mut targeted_snaps = Vec::new();
    let mut deferred = Vec::new();
    // R91 (R87 review): every configured workspace (at least one) refused
    // this round's sweep with `PermsUnreadable`: the perms token is refused,
    // and every live repo is already `unsynced`, which only a sweep undoes.
    // A per-repo sync would be refused the same way and could reopen
    // nothing, so none is sent. The repos stay queued (`deferred`, so a
    // moved one is not lost), and the user round still runs (it does not
    // use the perms token). A throttled or otherwise failed workspace does
    // not count.
    if repo_due && h.workspace_count() > 0 && perms_unreadable == h.workspace_count() {
        let skipped: Vec<RepoKey> = targeted
            .iter()
            .filter(|k| !swept.contains(*k))
            .cloned()
            .collect();
        if !skipped.is_empty() {
            warn(
                hs,
                "perm_round_deferred",
                &[
                    ("reason", Value::from(Stop::Credential.as_str())),
                    ("part", Value::from("repo_syncs")),
                ],
            );
        }
        deferred.extend(skipped);
        targeted.clear();
    }
    // A per-repo sync reads the repo with the inventory identity, then its
    // rows with the perms identity: both buckets, before the call.
    let repo_cost = Cost(
        h.cost(&Op::GetRepo)
            .0
            .into_iter()
            .chain(h.cost(&Op::SyncPermsRepo).0)
            .collect(),
    );
    for (i, k) in targeted
        .into_iter()
        .filter(|k| !swept.contains(k))
        .enumerate()
    {
        if i >= BBC_TARGETED_MAX || stopped.is_some() {
            deferred.push(k);
            continue;
        }
        if let Err(why) = pacer.charge(hs, store, budget, Tier::PermActive, &repo_cost) {
            stopped = Some(why);
            warn(
                hs,
                "perm_round_deferred",
                &[
                    ("reason", Value::from(why.as_str())),
                    ("part", Value::from("repo_syncs")),
                ],
            );
            deferred.push(k);
            continue;
        }
        // The first page is in `repo_cost`, charged above; each further
        // page of rows is charged before it is sent (R87, R78 review L3 i).
        let page_cost = h.cost(&Op::SyncPermsRepo);
        let mut first = true;
        let mut refused: Option<Stop> = None;
        let r = {
            let mut gate = || {
                if std::mem::take(&mut first) {
                    return Ok(());
                }
                pacer
                    .charge(hs, store, budget, Tier::PermActive, &page_cost)
                    .map_err(|why| {
                        refused = Some(why);
                        HostError::Throttled {
                            retry_after: None,
                            bucket: lanternfish_scm::cost::BucketId("budget".into()),
                        }
                    })
            };
            block_on(h.sync_perms_repo_metered(&perms, &k.repo, &mut gate))
        };
        absorb(s, budget);
        if let Some(why) = refused {
            // Our own budget stopped it mid-repo: nothing more is sent this
            // round; the repo waits for the next one.
            stopped = Some(why);
            warn(
                hs,
                "perm_round_deferred",
                &[
                    ("reason", Value::from(why.as_str())),
                    ("part", Value::from("repo_syncs")),
                ],
            );
            deferred.push(k);
            continue;
        }
        match r {
            Ok(s) => targeted_snaps.push(s),
            Err(HostError::PermsUnreadable { .. }) => {
                // R110 (audit A2, A4): fail closed, as the sweep does and
                // the other hosts' per-repo syncs do; only a sweep that
                // reads the repo's permissions again reopens it.
                warn(
                    hs,
                    "perm_repo_unreadable",
                    &[("repo", Value::from(k.repo.as_str()))],
                );
                if let Some(rec) = store.repo(&k)?
                    && matches!(rec.state, RepoState::Active | RepoState::Quarantined)
                {
                    store.set_repo_state(
                        &k,
                        RepoState::Unsynced,
                        "permissions unreadable",
                        UnixMillis::now(),
                    )?;
                }
            }
            Err(e) => {
                if e.class() == ErrorClass::Throttled {
                    stopped = Some(Stop::Throttled);
                }
                // R110 (audit A2, A4): any other failure keeps the repo
                // queued, so a moved repo's resync is asked again next
                // round rather than dropped until the next sweep. A gone
                // repo is not (it would be asked forever).
                if live.contains_key(&k) {
                    deferred.push(k.clone());
                }
                warn(
                    hs,
                    "perm_repo_failed",
                    &[
                        ("repo", Value::from(k.repo.as_str())),
                        ("error", Value::from(e.to_string())),
                    ],
                )
            }
        }
    }
    // Over the per-round cap, stopped by the budget, or failed: the next
    // round (pending repos are found again from the store; moved ones
    // would not be, so they are queued here).
    h.retarget(deferred);
    if !targeted_snaps.is_empty() {
        // Not a sweep: the host's permission freshness does not advance.
        let a = assess_round(store, &targeted_snaps)?;
        let mut pass = s.pass.lock().expect("pass");
        for snap in &targeted_snaps {
            let c = store.commit_perm_snapshot(snap, &a, None, UnixMillis::now())?;
            // R115 (§3.1): a targeted sync read the repo on its own, after
            // the pass began: it counts toward finishing the pass.
            if let (Some(p), SnapshotCommit::Committed { .. }, SnapshotScope::Repo { repo }) =
                (pass.as_mut(), &c, &snap.scope)
            {
                p.failed.remove(repo);
                if store.deny_pending(repo)?.is_empty() {
                    p.done.insert(repo.clone());
                    p.clear_suspect(repo);
                }
            }
        }
    }
    if user_due {
        // Delegated users spend their own capped allowance (the adapter's
        // `user-rest`), not the perms bucket; token-less accounts call
        // nothing. So the user round runs while the perms bucket waits.
        bbc_users(store, hs, h)?;
    }
    Ok(())
}

/// R87 review LOW-1: a linked account whose current user snapshot is the
/// token-less one (committed by the perms identity, complete) but which
/// now has a delegated token configured. That snapshot says "the user
/// source grants nothing because none is configured", which is no longer
/// true, and what the token would grant is unknown until its listing
/// succeeds. Replace it once with an empty, incomplete one
/// (`bbc_user_token_unprobed`), so the principal is told at once: at the
/// sync role's start and at each round's start, not only after the token's
/// first listing fails. Fail closed: it withdraws nothing the sweep grants
/// and lifts no suspension.
pub fn bbc_retract_tokenless(store: &mut Store, hs: &HostSync) -> Result<()> {
    let Adapter::Bbc(s) = &hs.adapter else {
        return Ok(());
    };
    let h = &s.host;
    let now = UnixMillis::now();
    let accounts = crate::engine::round_accounts(store, hs, now)?;
    let mut unprobed = Vec::new();
    for acct in &accounts {
        if h.user_identity(acct).is_none() {
            continue;
        }
        let scope = SnapshotScope::User {
            account: HostAccount {
                host: hs.id().clone(),
                account: acct.clone(),
            },
        };
        if let Some(c) = store.current_snapshot(&scope)?
            && c.complete
            && c.identity == hs.identity.id
        {
            unprobed.push(PermSnapshot {
                scope,
                as_of: now.max(UnixMillis(c.as_of.0.saturating_add(1))),
                granularity: lanternfish_scm::model::Granularity::Repo,
                grants: vec![],
                visibility: None,
                complete: false,
                lossy: vec![LossReason::Other(BBC_USER_TOKEN_UNPROBED.into())],
                identity: hs.identity.id.clone(),
            });
        }
    }
    if unprobed.is_empty() {
        return Ok(());
    }
    keep_suspensions(store, unprobed.iter(), BBC_USER_DENY)?;
    // Not an observation of the host: nothing for the guard to doubt.
    let a = assess(&GuardConfig::default(), &SweepObservation::default());
    for snap in &unprobed {
        store.commit_perm_snapshot(snap, &a, None, now)?;
    }
    info(
        hs,
        "bbc_user_token_unprobed",
        &[("users", Value::from(unprobed.len()))],
    );
    Ok(())
}

/// R145: a linked account that has never been probed and has no delegated
/// token (a principal whose IdP claim was first linked after the last user
/// round: every user's first sign-in) gets the token-less complete,
/// empty user snapshot now, not at the next user round
/// (`perms.user_sync_interval_s` away). It is the snapshot `bbc_users`
/// would write: known from the config, not read from the host, so this
/// makes no host call and grants nothing (access stays the repo sweep's,
/// with the sweep's own age still disclosed). Like the round, it writes
/// nothing on a host with no perms identity (R150, R145 review LOW-1: the
/// round returns at `no_perms_identity` before `bbc_users`).
///
/// R150 (R145 review LOW-4): it also re-dates an account's token-less
/// snapshot (complete, empty, committed by the sync identity) once it is
/// older than the user interval. That happens to a returning user: their
/// IdP link lapsed (`idp_link_ttl_s`), the round stopped covering them,
/// and their sign-in links them again. The snapshot states only that no
/// delegated token is configured, which is re-read from the live config
/// at this write, so the new date is no fresher than its evidence. The
/// round would write the same snapshot (`bbc_users`).
///
/// The accounts are [`Store::linked_accounts`] (the round's own set, so the
/// two cannot drift, R145 review LOW-3), each with one point read; at most
/// one write per account per user interval. An account with a delegated
/// token, or whose scope owns a suspension (deny evidence a complete
/// snapshot would lift), is left to the user round (fail closed); any
/// other current snapshot (an incomplete one, or a token's listing) is
/// left as it is. Returns the number written.
pub fn bbc_tokenless_top_up(store: &mut Store, hs: &HostSync) -> Result<usize> {
    let Adapter::Bbc(s) = &hs.adapter else {
        return Ok(0);
    };
    let h = &s.host;
    if h.identity_for(BbcRole::Perms).is_none() {
        return Ok(0);
    }
    let now = UnixMillis::now();
    let every = i64::try_from(hs.user_sync_every.as_millis()).unwrap_or(i64::MAX);
    let mut snaps = Vec::new();
    for acct in store.linked_accounts(hs.id(), now)? {
        if h.user_identity(&acct).is_some() {
            continue;
        }
        let scope = SnapshotScope::User {
            account: HostAccount {
                host: hs.id().clone(),
                account: acct,
            },
        };
        let as_of = match store.current_snapshot(&scope)? {
            None => now,
            Some(c)
                if c.complete
                    && c.grants.is_empty()
                    && c.lossy.is_empty()
                    && c.identity == hs.identity.id
                    && now.0.saturating_sub(c.as_of.0) > every =>
            {
                now.max(UnixMillis(c.as_of.0.saturating_add(1)))
            }
            Some(_) => continue,
        };
        if !store.suspensions_owned_by(&scope)?.is_empty() {
            continue;
        }
        snaps.push(PermSnapshot {
            scope,
            as_of,
            granularity: lanternfish_scm::model::Granularity::Repo,
            grants: vec![],
            visibility: None,
            complete: true,
            lossy: vec![],
            identity: hs.identity.id.clone(),
        });
    }
    if snaps.is_empty() {
        return Ok(0);
    }
    // Not an observation of the host: nothing for the guard to doubt.
    let a = assess(&GuardConfig::default(), &SweepObservation::default());
    for snap in &snaps {
        store.commit_perm_snapshot(snap, &a, None, now)?;
    }
    info(
        hs,
        "bbc_user_tokenless_linked",
        &[("users", Value::from(snaps.len()))],
    );
    Ok(snaps.len())
}

/// User-centric sync of every linked account with a delegated token, and
/// its deny evidence as suspensions (§21.5). A suspension is owned by the
/// user's scope and dated just after the listing, and is written **before**
/// that listing's snapshot commits: only a later listing of the same user
/// that names the repo again lifts it, never a repo sweep (the source the
/// evidence contradicts), and never an incomplete listing that omits it
/// (it is re-dated past that listing). A failed user sync leaves it in
/// place and lets the user's grants age (S4, bounded by D4).
///
/// A linked account (an operator link or an unexpired IdP link, R87) with
/// no delegated token (R78, B3) gets a complete,
/// empty user snapshot every user round: its access is the repo sweep's,
/// and the view then answers it complete while the sweep is fresh (the
/// sweep's own age is still disclosed and still closes access, D4). That
/// snapshot would lift every suspension its scope owns, so an account
/// whose scope owns one (deny evidence from a delegated token since
/// removed) instead has its user-scope grants retracted once (an empty,
/// incomplete snapshot) and keeps the disclosure.
fn bbc_users(store: &mut Store, hs: &HostSync, h: &BbcHost) -> Result<()> {
    let started = UnixMillis::now();
    let mut snaps = Vec::new();
    let mut retracted = Vec::new();
    let mut tokenless: Vec<(PermSnapshot, bool)> = Vec::new();
    // Every linked account: operator links and unexpired IdP links (R87,
    // R78 review L2; as GitLab's user round, GL§7.8).
    let accounts = crate::engine::round_accounts(store, hs, started)?;
    for acct in &accounts {
        let account = HostAccount {
            host: hs.id().clone(),
            account: acct.clone(),
        };
        let Some(iid) = h.user_identity(acct) else {
            // No delegated token: this account's access comes from the
            // repo sweep only (§21.10). The user source grants nothing,
            // and that is known from the config, not read from the host.
            let scope = SnapshotScope::User { account };
            let cur = store.current_snapshot(&scope)?;
            let after = |c: &Option<lanternfish_scm::store::StoredSnapshot>| {
                let now = UnixMillis::now();
                c.as_ref()
                    .map_or(now, |c| now.max(UnixMillis(c.as_of.0.saturating_add(1))))
            };
            if store.suspensions_owned_by(&scope)?.is_empty() {
                // R78 (B3): a complete, empty user snapshot, refreshed every
                // user round, so the view does not report the principal as
                // never probed (or its user evidence as aged) for good. It
                // also retracts any grants a token removed from the config
                // left behind. It lifts no suspension: its scope owns none
                // (checked just now; only this loop writes them).
                let dropped = cur.as_ref().is_some_and(|c| !c.grants.is_empty());
                tokenless.push((
                    PermSnapshot {
                        scope,
                        as_of: after(&cur),
                        granularity: lanternfish_scm::model::Granularity::Repo,
                        grants: vec![],
                        visibility: None,
                        complete: true,
                        lossy: vec![],
                        identity: hs.identity.id.clone(),
                    },
                    dropped,
                ));
            } else if let Some(c) = &cur
                && (c.complete || !c.grants.is_empty())
            {
                // Deny evidence from the removed token's listings is kept
                // (fail closed, `status/scm-bbcloud.md`): a complete
                // snapshot would lift it. Retract the grants once with an
                // empty, incomplete snapshot (an empty incomplete one stays
                // as is), and the principal keeps the disclosure.
                retracted.push(PermSnapshot {
                    scope,
                    as_of: after(&cur),
                    granularity: lanternfish_scm::model::Granularity::Repo,
                    grants: vec![],
                    visibility: None,
                    complete: false,
                    lossy: vec![LossReason::Other(BBC_USER_TOKEN_REMOVED.into())],
                    identity: hs.identity.id.clone(),
                });
            }
            continue;
        };
        let handle = UserCredHandle {
            identity: iid,
            account,
        };
        // A failed listing ages the user's snapshot; a token-less one was
        // already replaced at the round's start (`bbc_retract_tokenless`).
        match block_on(h.sync_perms_user(&handle)) {
            Ok(s) => snaps.push(s),
            Err(e) => user_failed(hs, acct, &e),
        }
    }
    if h.user_listing_denies() && !snaps.is_empty() {
        let mut current = Vec::new();
        for r in store.repos_for_host(hs.id())? {
            if r.state == RepoState::Gone {
                continue;
            }
            if let Some(c) = store.current_snapshot(&SnapshotScope::Repo {
                repo: r.key.clone(),
            })? {
                current.push(RepoGrants {
                    repo: r.key,
                    visibility: r.visibility,
                    as_of: c.as_of,
                    subjects: c.grants.into_iter().map(|g| g.subject).collect(),
                });
            }
        }
        let now = UnixMillis::now();
        for s in &snaps {
            let SnapshotScope::User { account } = &s.scope else {
                continue;
            };
            let subject = Subject::Account(account.account.clone());
            let deny = deny_evidence(h, s, &current);
            let since = UnixMillis(s.as_of.0.saturating_add(1));
            let mut suspended = 0usize;
            for repo in &deny {
                if store.suspend_grant(&s.scope, repo, &subject, BBC_USER_DENY, since, now)? {
                    suspended += 1;
                }
            }
            if !deny.is_empty() {
                warn(
                    hs,
                    "user_deny_evidence",
                    &[
                        ("account", Value::from(account.account.as_str())),
                        ("repos", Value::from(deny.len())),
                        ("suspended", Value::from(suspended)),
                    ],
                );
            }
        }
    }
    // Committing a user snapshot lifts every suspension its scope owns that
    // it postdates. An incomplete snapshot is no evidence about a repo it
    // does not name: keep those suspensions, dated past it.
    keep_suspensions(store, snaps.iter().chain(&retracted), BBC_USER_DENY)?;
    commit_user_snaps(store, hs, &snaps, started)?;
    // Neither is an observation of the host (no delegated token is
    // configured for these accounts): nothing for the guard to doubt.
    let a = assess(&GuardConfig::default(), &SweepObservation::default());
    let now = UnixMillis::now();
    for (s, _) in &tokenless {
        store.commit_perm_snapshot(s, &a, None, now)?;
    }
    for s in &retracted {
        store.commit_perm_snapshot(s, &a, None, now)?;
    }
    let dropped = retracted.len() + tokenless.iter().filter(|(_, d)| *d).count();
    if dropped > 0 {
        warn(
            hs,
            "user_grants_retracted",
            &[
                ("users", Value::from(dropped)),
                ("reason", Value::from(BBC_USER_TOKEN_REMOVED)),
            ],
        );
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use lanternfish_scm::cost::{Bucket, BucketId, BucketKind, LimitSource, TierShares};

    /// R74 Track A F9: at or below the bound's floor the action names the
    /// floor; above it, the size advice is unchanged.
    #[test]
    fn the_over_staleness_action_tells_the_floor_from_the_size() {
        assert_eq!(bound_floor_s(300), 1_800);
        for max_s in [600, 1_800] {
            let a = over_staleness_action(max_s, 1_800);
            assert!(
                a.starts_with(&format!(
                    "the configured max_staleness_s ({max_s} s) is at or below the bound's \
                     fixed floor of 1800 s"
                )),
                "{a}"
            );
            assert!(!a.contains("a workspace of this size"), "{a}");
            // The constants are formatted in, not restated (F9 review LOW-1).
            assert!(
                a.contains(&format!(
                    "the {BOUND_W_S} s round wait + the {BOUND_L_S} s inventory interval"
                )),
                "{a}"
            );
        }
        let a = over_staleness_action(1_801, 1_800);
        assert!(
            a.contains("a workspace of this size is outside the supported scope"),
            "{a}"
        );
    }

    /// Review Q2: in a round whose room covers the reserved read, the
    /// others' allowance is 0, enforced in the bucket gate, so it holds
    /// whatever reaches the gate before the reserved read; below cᵢ they
    /// keep (1 − f) × ρ. Mutation: "the allowance is always (1 − f) × ρ"
    /// (86 of 99 spendable below the reservation).
    #[test]
    fn a_round_that_covers_the_reservation_gives_the_others_no_allowance() {
        let id = BucketId("w".into());
        let mut b = Budget::new(
            vec![Bucket {
                id: id.clone(),
                kind: BucketKind::Window {
                    limit: 800.0,
                    window: Duration::from_secs(3600),
                },
                source: LimitSource::Documented,
            }],
            TierShares::default(),
            0.0,
        )
        .unwrap();
        assert_eq!(reserve_terms(&mut b, &id, 99, 99.0, 0, 0.0), (99.0, 0.0));
        // Review LOW-3 (b): ρ (the sweep's room less the other tiers'
        // unused shares) is below cᵢ, but the reserved read's own view
        // (800 available) covers it: allowance 0. Mutation: "switch on ρ".
        assert_eq!(
            reserve_terms(&mut b, &id, 99, 67.0, 0, 0.0),
            (99.0, 0.0),
            "the reserved read's own view covers cᵢ"
        );
        // 67 available: below cᵢ in its own view too, (1 − f) × ρ.
        let spend = Cost::one("w", 733.0);
        assert!(b.try_charge(Tier::PermSweep, &spend, 0.0).unwrap().is_ok());
        let (_, allow) = reserve_terms(&mut b, &id, 99, 67.0, 0, 0.0);
        assert_eq!(allow.floor(), 58.0, "below cᵢ: (1 − f) × ρ");
        // 99 free and the reservation's terms for a room of 99: nothing
        // passes below it, from any tier.
        let mut b = Budget::new(
            vec![Bucket {
                id: id.clone(),
                kind: BucketKind::Window {
                    limit: 800.0,
                    window: Duration::from_secs(3600),
                },
                source: LimitSource::Documented,
            }],
            TierShares::default(),
            0.0,
        )
        .unwrap();
        let spend = Cost::one("w", 701.0);
        assert!(b.try_charge(Tier::PermSweep, &spend, 0.0).unwrap().is_ok());
        let t = reserve_terms(&mut b, &id, 99, 99.0, 0, 0.0);
        b.set_reservation(&id, Some(t));
        for tier in [Tier::PermSweep, Tier::PermActive, Tier::Hot] {
            assert!(
                b.try_charge(tier, &Cost::one("w", 1.0), 1.0)
                    .unwrap()
                    .is_err(),
                "{tier:?} is held below the reservation"
            );
        }
    }
}
