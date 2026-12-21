//! GitLab hosts in the daemon (design `docs/design/scm-gitlab.md`, cited
//! `GL§n`; slice 12-gl-b). Config, construction, the post-inventory step,
//! the permission round and the open-MR sources, kept in one file so the
//! shared daemon files only gain match arms. Run end to end against CE
//! 19.6.2 in part (`docs/status/gitlab-live.md`).
//!
//! - **Config** (`[host.gitlab]`, GL§12.1): an administrator's personal
//!   access token (`cred_kind = "pat"`) with the `sudo`, `read_api` (or
//!   `api`) and `read_repository` (or `api`) scopes; `base_url` is the bare
//!   https origin (no relative URL root). Links are numeric user ids.
//! - **After each successful listing** ([`after_inventory`], GL§12.3 step
//!   0): the listing's start time is remembered (in memory only, so after a
//!   restart nothing is derived until a listing succeeds), and every live
//!   repo whose repository feature is disabled is made `unsynced` with its
//!   leftover repo-scope grants cleared (an empty, complete snapshot,
//!   through the guard). Nobody reads it and no principal keeps a
//!   "pending" disclosure for it. When the feature returns, its
//!   permissions are `pending` and the round's targeted sync brings it
//!   back.
//! - **Round** ([`round`]): the per-round self-check (a demoted or swapped
//!   token stops the round, nothing is committed), then pending repos (at
//!   most [`GITLAB_TARGETED_MAX`]) or, when due, the full repo sweep, then
//!   the user round: `t_r` is taken first, `internal_readable` is read from
//!   the store once (GL§7.5), every linked account (operator links and
//!   live IdP links, GL§7.8) is synced with `as_of = t_r`, expanded with
//!   the internal path, checked for deny evidence against the expanded
//!   snapshot (GL§7.7), and committed. A credential failure anywhere in the
//!   user round commits nothing.
//! - **Metering** (GL§9): each REST operation is charged to the loop's
//!   budget before it runs (`perm_active` for pending repos and users,
//!   `perm_sweep` for the sweep), waiting for room in short slices that
//!   honour the stop flag, at most [`PERM_ROUND_WAIT_MAX`] per round. The
//!   charge is the adapter's `cost` per operation; extra pages of a long
//!   listing are not charged (an under-count, stated in GL§21).
//! - **Open-MR sources** ([`GitLabPrSources`], GL§6.2) for policies with
//!   `open_pr_sources`; other hosts keep none.
//!
//! Webhooks: system hooks are not wired (no receiver driver exists for any
//! host). Configuration refuses `webhooks = true` until a receiver is wired.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::{Context, Result, bail, ensure};
use lanternfish_scm::cost::{Budget, Cost, Tier};
use lanternfish_scm::cred::CredKind;
use lanternfish_scm::error::HostError;
use lanternfish_scm::gitx::GitCred;
use lanternfish_scm::guard::{GuardConfig, SweepObservation, assess};
use lanternfish_scm::host::{CodeHost, Identity, Op, UserCredHandle};
use lanternfish_scm::hosts::gitlab::{
    GitLabConfig, GitLabHost, GitLabIdentity, KnownRepo, RepoGrants, RepoObservation, UserOutcome,
    cut_reason, deny_evidence, effective_visibility, expand_internal, guest_audience,
    restrict_to_read, wire::parse_id,
};
use lanternfish_scm::http::{Transport, origin_of};
use lanternfish_scm::model::{
    Granularity, HostAccount, HostId, HostRepoId, IdentityId, LossReason, PermSnapshot, RepoKey,
    RepoMeta, SnapshotScope, Subject, UnixMillis, Visibility,
};
use lanternfish_scm::reconcile::PrSources;
use lanternfish_scm::store::{PermState, RepoRecord, RepoState, Store};
use serde::Deserialize;
use serde_json::Value;

use crate::config::{Config, HostConfig, LinkTarget, LogLevel};
use crate::engine::block_on;
use crate::log;
use crate::sync::{Adapter, HostSync, IDENTITY};

pub use lanternfish_scm::hosts::gitlab::GITLAB_TARGETED_MAX;

/// Suspension reason of GitLab user-listing deny evidence (GL§7.7).
pub const GITLAB_USER_DENY: &str = "gitlab_user_listing";
/// Loss reason of a user snapshot that could not derive the internal path
/// because the last successful listing is too old or unknown (GL§7.5 a).
pub const LOSS_INVENTORY_STALE: &str = "gitlab_inventory_stale";
/// The `unsynced` detail of a repo whose repository feature is disabled.
pub const REPOSITORY_DISABLED: &str = "repository disabled";
/// The `cred_kind` GitLab accepts (GL§11).
pub const GITLAB_PAT: &str = "pat";

/// Longest single wait of the round for budget room **[T]**.
const PERM_WAIT_MAX: Duration = Duration::from_secs(60);
/// Total waiting one round may do before it stops **[T]**.
pub const PERM_ROUND_WAIT_MAX: Duration = Duration::from_secs(600);
/// Attempts per repo the host may throttle before the round moves on
/// **[T]**.
const PERM_THROTTLE_TRIES: u32 = 3;
/// Default pause after a 429 without `Retry-After` **[T]**.
const THROTTLE_DEFAULT: Duration = Duration::from_secs(60);
/// The stop flag is looked at this often while waiting.
const STOP_SLICE: Duration = Duration::from_millis(100);
/// Most newly linked accounts one sync tick probes ([`probe_new_links`])
/// **[T]**; the rest are probed at the following ticks.
pub const LINK_PROBE_MAX: usize = 10;

fn d_true() -> bool {
    true
}

/// `[host.gitlab]` (GL§12.1). Every key has a default.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GitLabHostConfig {
    /// A complete user listing of an active account that omits a repo is
    /// deny evidence (GL§7.7, O4). Default on (fail closed). Off or on, a
    /// blocked, deactivated, locked or deleted account loses its repo-scope
    /// grants at its next user round.
    #[serde(default = "d_true")]
    pub user_listing_denies: bool,
    /// `members/all` calls per minute (F18 default 200).
    #[serde(default)]
    pub members_per_minute: Option<f64>,
    /// `GET /projects` calls per 10 minutes (F18 default 2000).
    #[serde(default)]
    pub projects_per_10min: Option<f64>,
    /// `GET /projects/:id` calls per minute (F18 default 400).
    #[serde(default)]
    pub project_gets_per_minute: Option<f64>,
    /// Every REST call, per hour (default 36000) **[T]**.
    #[serde(default)]
    pub api_per_hour: Option<f64>,
    /// `per_page` of every listing, 1..=100 (default 100).
    #[serde(default)]
    pub page_size: Option<u32>,
}

impl Default for GitLabHostConfig {
    fn default() -> Self {
        Self {
            user_listing_denies: true,
            members_per_minute: None,
            projects_per_10min: None,
            project_gets_per_minute: None,
            api_per_hour: None,
            page_size: None,
        }
    }
}

/// Whether `id` is a valid GitLab link target: a numeric user id in
/// canonical decimal (GL§7.9).
pub fn valid_link(id: &str) -> bool {
    id.parse::<i64>()
        .is_ok_and(|n| n > 0 && n.to_string() == id)
}

/// A link to a GitLab host: the numeric user id only (GL§7.8), through
/// [`crate::config::Config::check_link`].
pub fn check_link(principal: &str, host: &str, target: &LinkTarget) -> Result<()> {
    match target {
        LinkTarget::Id { id: a } => ensure!(
            valid_link(a),
            "principal {principal}: id {a:?} on host {host} is not a canonical GitLab user id (a \
             positive integer without sign or leading zeros)"
        ),
        LinkTarget::Username(_) => bail!(
            "principal {principal}: link on gitlab host {host} by username; link by numeric user id \
             with {{ id = \"<n>\" }} (GET /api/v4/users?username=<name> answers it)"
        ),
    }
    Ok(())
}

/// `check-config` rules of a GitLab host (GL§12.2), called from
/// `Config::validate`. `[host.gitlab]` on another kind, `anonymous_public`,
/// `[host.ado]`, `[host.bbc]` and `[[host.repo]]` are refused by the shared
/// rules there.
pub fn validate(h: &HostConfig, syncs: bool) -> Result<()> {
    let id = &h.id;
    ensure!(
        origin_of(&h.base_url).as_deref() == Some(h.base_url.as_str()),
        "host {id}: base_url must be the bare https origin of the GitLab instance \
         (https://gitlab.example.test, no path, no trailing slash): instances under a \
         relative URL root are not supported (GL§1)"
    );
    ensure!(
        !h.webhooks,
        "host {id}: webhooks = true is unsupported for GitLab. Set webhooks = false to use polling"
    );
    if let Some(g) = &h.gitlab {
        for (k, v) in [
            ("members_per_minute", g.members_per_minute),
            ("projects_per_10min", g.projects_per_10min),
            ("project_gets_per_minute", g.project_gets_per_minute),
            ("api_per_hour", g.api_per_hour),
        ] {
            if let Some(v) = v {
                ensure!(
                    v.is_finite() && v > 0.0,
                    "host {id}: gitlab.{k} must be a finite number > 0"
                );
            }
        }
        ensure!(
            g.page_size.is_none_or(|n| (1..=100).contains(&n)),
            "host {id}: gitlab.page_size must be 1..=100"
        );
    }
    if !syncs {
        return Ok(());
    }
    let si = h.sync_identity.as_ref().with_context(|| {
        format!("host {id}: sync_identity is required for gitlab (an administrator's PAT)")
    })?;
    ensure!(
        si.cred_kind == GITLAB_PAT,
        "host {id}: sync_identity.cred_kind {:?} is refused: GitLab admin mode needs an \
         administrator's personal access token (cred_kind = \"pat\"); deploy tokens cannot use \
         the API, and group, project and service-account tokens cannot carry sudo (group mode is \
         not built, GL§4.4)",
        si.cred_kind
    );
    let has = |s: &str| si.scopes.iter().any(|x| x == s);
    ensure!(
        has("sudo"),
        "host {id}: sync_identity.scopes must declare \"sudo\" (user-centric sync impersonates \
         linked accounts)"
    );
    ensure!(
        has("read_api") || has("api"),
        "host {id}: sync_identity.scopes must declare \"read_api\" (or \"api\")"
    );
    ensure!(
        has("read_repository") || has("api"),
        "host {id}: sync_identity.scopes must declare \"read_repository\" (or \"api\") for git"
    );
    Ok(())
}

/// The adapter over `transport` and the sync identity's git credential.
pub fn build(h: &HostConfig, transport: Arc<dyn Transport>) -> Result<(GitLabHost, GitCred)> {
    let id = HostId::new(h.id.clone()).map_err(|e| anyhow::anyhow!("host {}: {e}", h.id))?;
    let si = h
        .sync_identity
        .as_ref()
        .with_context(|| format!("host {}: sync_identity is required", h.id))?;
    ensure!(
        si.cred_kind == GITLAB_PAT,
        "host {}: cred_kind must be \"pat\"",
        h.id
    );
    let g = h.gitlab.clone().unwrap_or_default();
    let d = GitLabConfig::default();
    let cfg = GitLabConfig {
        page_size: g.page_size.unwrap_or(d.page_size),
        user_listing_denies: g.user_listing_denies,
        projects_per_10min: g.projects_per_10min.unwrap_or(d.projects_per_10min),
        project_gets_per_minute: g
            .project_gets_per_minute
            .unwrap_or(d.project_gets_per_minute),
        members_per_minute: g.members_per_minute.unwrap_or(d.members_per_minute),
        api_per_hour: g.api_per_hour.unwrap_or(d.api_per_hour),
        ..d
    };
    let iid = IdentityId(IDENTITY.into());
    let mut host = GitLabHost::new(
        id,
        transport,
        [(
            iid.clone(),
            GitLabIdentity {
                secret: si.secret.clone(),
                kind: CredKind::Pat,
                scopes: si.scopes.clone(),
            },
        )]
        .into(),
        cfg,
    )
    .map_err(|e| anyhow::anyhow!("host {}: {e}", h.id))?;
    let cred = host
        .pin_git_cred(&iid)
        .map_err(|e| anyhow::anyhow!("host {}: {e}", h.id))?;
    Ok((host, cred))
}

/// The GitLab adapter with the daemon-side state its round needs (GL§7.5):
/// when this process's last successful listing started, the round cadence
/// that bounds its age, and the host's D4 bound.
#[derive(Debug)]
pub struct GitLabSync {
    pub host: GitLabHost,
    pub(crate) credential: Arc<Mutex<CredentialStatus>>,
    last_inventory: Mutex<Option<UnixMillis>>,
    /// The start of the listing of the round now running, when it
    /// succeeded: set by [`after_inventory`], taken by [`round`] (GL§7.5 a,
    /// amended by the live run: a round's own listing is fresh however
    /// long its reconcile and repo sweep take).
    round_listing: Mutex<Option<UnixMillis>>,
    /// Per repo, the start of the last successful listing that returned it
    /// (in memory, like `last_inventory`).
    listed_at: Mutex<BTreeMap<RepoKey, UnixMillis>>,
    /// How often the loop lists the host (the sooner of the repo-sweep and
    /// user-sync intervals: every round lists).
    inventory_every: Duration,
    /// `max_staleness` of this host (D4).
    max_staleness: Duration,
    /// Accounts [`probe_new_links`] tried since the last user round: each
    /// is tried once, so an account whose probe fails (refused, throttled
    /// by the host, a failed self-check) waits for the user round instead
    /// of costing the host a call at every tick. An account the budget had
    /// no room for made no host call and is not in it: a later tick tries
    /// it. A user round clears it.
    link_probed: Mutex<BTreeSet<String>>,
    /// The accounts the last `gitlab_link_probe_deferred` line named: the
    /// line is written when that set changes, not at every tick the budget
    /// still has no room. Cleared by a charge that fits and by a user round.
    link_deferred: Mutex<BTreeSet<String>>,
}

impl GitLabSync {
    pub fn new(host: GitLabHost, cfg: &Config, h: &HostConfig) -> Self {
        let every = cfg
            .perms
            .repo_sweep_interval_s
            .min(cfg.perms.user_sync_interval_s)
            .max(1);
        Self {
            host,
            credential: Default::default(),
            last_inventory: Mutex::new(None),
            round_listing: Mutex::new(None),
            listed_at: Mutex::new(BTreeMap::new()),
            inventory_every: Duration::from_secs(every),
            max_staleness: Duration::from_secs(cfg.max_staleness_s(&h.id)),
            link_probed: Mutex::new(BTreeSet::new()),
            link_deferred: Mutex::new(BTreeSet::new()),
        }
    }

    /// When the last successful listing of this process started.
    pub fn last_inventory(&self) -> Option<UnixMillis> {
        *self.last_inventory.lock().expect("last_inventory")
    }

    /// Whether a listing started at `t` is recent enough at `t_r` for the
    /// internal path to be derived (two inventory intervals, GL§7.5 a).
    pub fn inventory_fresh(&self, t_r: UnixMillis) -> bool {
        let bound = 2 * self.inventory_every.as_millis() as i64;
        self.last_inventory()
            .is_some_and(|t| t.0 <= t_r.0 && t_r.0 - t.0 <= bound)
    }
}

const DAY_MS: i64 = 86_400_000;

#[derive(Debug, Default)]
pub(crate) struct CredentialStatus {
    checked_at: Option<UnixMillis>,
    expires_at: Option<UnixMillis>,
}

impl CredentialStatus {
    fn current(&self, now: UnixMillis) -> bool {
        self.checked_at
            .is_some_and(|t| (0..DAY_MS).contains(&now.0.saturating_sub(t.0)))
            && self.expires_at.is_none_or(|t| t > now)
    }

    pub(crate) fn days_left(&self, now: UnixMillis) -> Option<i64> {
        self.expires_at
            .filter(|_| self.current(now))
            .map(|t| t.0.saturating_sub(now.0) / DAY_MS)
    }
}

/// Gate host work on full validation at startup, daily and at known expiry.
/// Under a low hourly quota the next permit may be hours away. Service the
/// sync loop through `wait` while retaining earlier probes on this stack.
/// A false return from `wait` cancels the check without granting access.
pub fn credential_ready(
    hs: &HostSync,
    clock: impl Fn() -> UnixMillis,
    budget: &mut Budget,
    stop: &AtomicBool,
    wait: &mut impl FnMut(&mut Budget, Duration) -> bool,
) -> bool {
    let now = clock();
    let Adapter::GitLab(s) = &hs.adapter else {
        return true;
    };
    let current = s.credential.lock().expect("credential").current(now);
    if current && s.host.check_sync_token(&hs.identity.id).is_ok() {
        return true;
    }
    *s.credential.lock().expect("credential") = CredentialStatus::default();
    let mut charge = || {
        let api = lanternfish_scm::hosts::gitlab::API;
        let id = lanternfish_scm::cost::BucketId(api.into());
        let cost = Cost::one(api, budget.limit(&id).unwrap_or(1.0).min(1.0));
        loop {
            if stop.load(Ordering::SeqCst) {
                break;
            }
            absorb(&s.host, budget);
            let seconds = clock().0 as f64 / 1000.0;
            match budget.try_charge(Tier::PermActive, &cost, seconds) {
                Ok(Ok(())) => return Ok(()),
                Ok(Err(denied)) => {
                    let delay = denied
                        .retry_at
                        .map_or(Duration::from_secs(1), |t| {
                            Duration::from_secs_f64((t - seconds).max(0.0))
                        })
                        .clamp(Duration::from_millis(10), crate::sync::HEARTBEAT_EVERY);
                    if !wait(budget, delay) {
                        break;
                    }
                }
                Err(e) => {
                    warn(
                        hs,
                        "perm_round_budget_refused",
                        &[("error", Value::from(e.to_string()))],
                    );
                    break;
                }
            }
        }
        Err(HostError::Throttled {
            bucket: id,
            retry_after: None,
        })
    };
    let report = block_on(
        s.host
            .validate_sync_credential(&hs.identity.id, &mut charge),
    );
    absorb(&s.host, budget);
    // Shutdown can interrupt a permit wait. It says nothing about the PAT.
    if stop.load(Ordering::SeqCst) {
        return false;
    }
    let done = clock();
    let (accepted, days_left, warnings, rejections, reason) = match report {
        Ok(report) => {
            let status = CredentialStatus {
                checked_at: Some(now),
                expires_at: report.expires_at,
            };
            let accepted = report.accepted && status.current(done);
            let days = report
                .expires_at
                .map(|t| t.0.saturating_sub(done.0).div_euclid(DAY_MS));
            if accepted {
                *s.credential.lock().expect("credential") = status;
            }
            (
                accepted,
                days,
                report.warnings,
                report.rejections,
                (!accepted).then(|| Value::from("credential_rejected")),
            )
        }
        Err(e) => (
            false,
            None,
            Vec::new(),
            Vec::new(),
            Some(serde_json::json!(e.class())),
        ),
    };
    let fields = [
        ("accepted", Value::from(accepted)),
        ("days_left", Value::from(days_left)),
        ("warnings", serde_json::json!(warnings)),
        ("rejections", serde_json::json!(rejections)),
        ("reason", Value::from(reason)),
    ];
    if accepted && warnings.is_empty() {
        info(hs, "gitlab_credential_check", &fields);
    } else {
        warn(hs, "gitlab_credential_check", &fields);
    }
    accepted
}

fn warn(hs: &HostSync, event: &str, fields: &[(&str, Value)]) {
    let mut f = vec![("host", Value::from(hs.id().as_str()))];
    f.extend(fields.iter().cloned());
    log::event(LogLevel::Warn, "sync", event, &f);
}

fn info(hs: &HostSync, event: &str, fields: &[(&str, Value)]) {
    let mut f = vec![("host", Value::from(hs.id().as_str()))];
    f.extend(fields.iter().cloned());
    log::event(LogLevel::Info, "sync", event, &f);
}

/// GL§12.3 step 0, run by `sync::run_host` right after a listing (and
/// after `revive`). `listed`: the listing succeeded. A no-op for other
/// hosts and after a failed listing (nothing is re-read, nothing moves).
///
/// Records `started` as the last successful listing, then, for every live
/// repo the listing shows with its repository feature disabled that is
/// still `active`/`quarantined` or still holds repo-scope grants: commits
/// an empty, complete repo snapshot (so no principal keeps a grant path to
/// it, and no "pending" disclosure), then sets it `unsynced`, which resets
/// its permissions to `pending`. The clearing passes the fleet guard: when
/// it would remove a suspect share of the host at once, only the `unsynced`
/// step runs (fail closed, nothing deleted). Returns how many repos were
/// closed.
pub fn after_inventory(
    store: &mut Store,
    hs: &HostSync,
    started: UnixMillis,
    listed: Option<&[RepoKey]>,
) -> Result<usize> {
    let Adapter::GitLab(s) = &hs.adapter else {
        return Ok(0);
    };
    *s.round_listing.lock().expect("round_listing") = listed.map(|_| started);
    let Some(listed) = listed else {
        return Ok(0);
    };
    *s.last_inventory.lock().expect("last_inventory") = Some(started);
    {
        // Per repo, the start of the last listing that returned it (review
        // M-C): a repo a listing omits keeps its earlier date.
        let mut m = s.listed_at.lock().expect("listed_at");
        for k in listed {
            m.insert(k.clone(), started);
        }
    }
    let live: Vec<RepoRecord> = store
        .repos_for_host(hs.id())?
        .into_iter()
        .filter(|r| r.state != RepoState::Gone)
        .collect();
    let mut close = Vec::new();
    let mut clear = Vec::new();
    for r in live.iter().filter(|r| r.disabled) {
        let open = matches!(r.state, RepoState::Active | RepoState::Quarantined);
        let leftover = store
            .current_snapshot(&SnapshotScope::Repo {
                repo: r.key.clone(),
            })?
            .is_some_and(|c| !c.grants.is_empty());
        if leftover {
            clear.push(r.key.clone());
        }
        if open || leftover {
            close.push(r.key.clone());
        }
    }
    if close.is_empty() {
        return Ok(0);
    }
    let now = UnixMillis::now();
    if !clear.is_empty() {
        let a = assess(
            &GuardConfig::default(),
            &SweepObservation {
                covered: live.len() as u64,
                deny_transitions: clear.len() as u64,
                ..Default::default()
            },
        );
        if a.is_suspect() {
            warn(
                hs,
                "gitlab_disabled_suspect",
                &[("repos", Value::from(clear.len()))],
            );
        } else {
            for k in &clear {
                store.commit_perm_snapshot(
                    &PermSnapshot {
                        scope: SnapshotScope::Repo { repo: k.clone() },
                        as_of: now,
                        granularity: Granularity::Repo,
                        grants: Vec::new(),
                        visibility: Some(Visibility::Private),
                        complete: true,
                        lossy: Vec::new(),
                        identity: hs.identity.id.clone(),
                    },
                    &a,
                    None,
                    now,
                )?;
            }
        }
    }
    for k in &close {
        store.set_repo_state(k, RepoState::Unsynced, REPOSITORY_DISABLED, now)?;
    }
    info(
        hs,
        "gitlab_repos_disabled",
        &[
            ("closed", Value::from(close.len())),
            ("cleared", Value::from(clear.len())),
        ],
    );
    Ok(close.len())
}

/// The repos an active, non-external account reads through the internal
/// path at `t_r` (GL§7.5): `active` or `quarantined`, permissions `ok`,
/// stored visibility `Internal` or `Public`, not disabled, and a current
/// (committed) repo snapshot that grants `NonExternalAuthenticated` and is
/// at most `max_staleness` older than `t_r`.
///
/// Each with the time of its evidence (review M-C, perm-freshness): the
/// newer of the last successful listing that returned the repo (`listed`,
/// its start; a listing that omitted the repo says nothing about it) and
/// that repo snapshot, at most `t_r`. Both are reads of the project's
/// visibility, and a narrowing seen by either takes the repo out of this
/// set (a listing resets its permissions; a repo sweep commits its
/// snapshot without the internal subject), so the project was internal at
/// that time; nothing says it still is at `t_r`. The derived
/// grant counts as of it, so it is never honoured past `max_staleness`
/// after the newest read that saw the project internal.
///
/// `Public` covers an internal project made public: the listing stores the
/// widening without a reset, and until the repo's next snapshot (which
/// carries `Anonymous` and no internal subject) its internal-path readers
/// keep it. Everyone active reads a public project's code on the host, so
/// this grants nobody the host does not let read it.
pub fn internal_readable(
    store: &Store,
    host: &HostId,
    t_r: UnixMillis,
    listed: &BTreeMap<RepoKey, UnixMillis>,
    max_staleness: Duration,
) -> Result<BTreeMap<RepoKey, UnixMillis>> {
    let floor = t_r.0.saturating_sub(max_staleness.as_millis() as i64);
    let mut out = BTreeMap::new();
    for r in store.repos_for_host(host)? {
        if !matches!(r.state, RepoState::Active | RepoState::Quarantined)
            || r.perm_state != PermState::Ok
            || !matches!(r.visibility, Visibility::Internal | Visibility::Public)
            || r.disabled
        {
            continue;
        }
        let Some(c) = store.current_snapshot(&SnapshotScope::Repo {
            repo: r.key.clone(),
        })?
        else {
            continue;
        };
        if c.as_of.0 >= floor
            && c.grants
                .iter()
                .any(|g| g.subject == Subject::NonExternalAuthenticated)
        {
            let at = listed.get(&r.key).map_or(c.as_of, |l| (*l).max(c.as_of));
            out.insert(r.key, at.min(t_r));
        }
    }
    Ok(out)
}

/// Open-MR source branches over `list_prs` (GL§6.2): same-project MRs
/// only. A throttle is passed through (the reconciler pauses the bucket);
/// any other error is "not known right now", which keeps stored branches.
#[derive(Debug, Clone, Copy)]
pub struct GitLabPrSources<'a> {
    host: &'a GitLabHost,
    identity: &'a Identity,
}

impl PrSources for GitLabPrSources<'_> {
    fn open_pr_sources(&self, repo: &RepoMeta) -> Result<Option<Vec<String>>, HostError> {
        if &repo.key.host != self.host.id() {
            return Ok(None);
        }
        match block_on(self.host.list_prs(self.identity, &repo.key.repo, None)) {
            Ok(p) => {
                let mut v: Vec<String> = p
                    .items
                    .into_iter()
                    .filter(|m| m.same_repo)
                    .map(|m| m.source_ref)
                    .collect();
                v.sort();
                v.dedup();
                Ok(Some(v))
            }
            Err(e @ HostError::Throttled { .. }) => Err(e),
            Err(_) => Ok(None),
        }
    }
}

/// The open-MR sources of a GitLab host; `None` for every other host.
pub fn pr_sources(hs: &HostSync) -> Option<GitLabPrSources<'_>> {
    match &hs.adapter {
        Adapter::GitLab(s) => Some(GitLabPrSources {
            host: &s.host,
            identity: &hs.identity,
        }),
        _ => None,
    }
}

fn now_s() -> f64 {
    UnixMillis::now().0 as f64 / 1000.0
}

/// Throttle signals into the loop's budget; header limits are drained and
/// dropped (their unit is unverified, GL§21: recorded, not applied).
pub fn absorb(host: &GitLabHost, budget: &mut Budget) {
    for (b, d) in host.drain_throttle() {
        budget.throttle(&b, d.unwrap_or(THROTTLE_DEFAULT), now_s());
    }
    drop(host.drain_limit_signals());
}

/// Pacing of the round (module docs).
struct Pacer<'a> {
    waited: Duration,
    stop: &'a AtomicBool,
}

impl Pacer<'_> {
    fn stopped(&self) -> bool {
        self.stop.load(Ordering::SeqCst)
    }

    /// Wait `d` (clamped) in slices; `false` when stopped or out of
    /// allowance.
    fn wait(&mut self, d: Duration) -> bool {
        let d = d.clamp(Duration::from_millis(10), PERM_WAIT_MAX);
        if self.waited + d > PERM_ROUND_WAIT_MAX {
            return false;
        }
        let mut left = d;
        while !left.is_zero() {
            if self.stopped() {
                return false;
            }
            let step = left.min(STOP_SLICE);
            std::thread::sleep(step);
            self.waited += step;
            left -= step;
        }
        !self.stopped()
    }

    /// Charge `op` on `tier`, waiting for room. `false`: the round must
    /// stop calling the host (stopped, allowance spent, or the budget
    /// refused the charge as malformed).
    fn charge(
        &mut self,
        hs: &HostSync,
        host: &GitLabHost,
        budget: &mut Budget,
        tier: Tier,
        op: &Op,
    ) -> bool {
        loop {
            if self.stopped() {
                return false;
            }
            absorb(host, budget);
            // Never more than a bucket holds (a small configured limit
            // must not block the round for good).
            let cost = Cost(
                host.cost(op)
                    .0
                    .into_iter()
                    .map(|(b, a)| {
                        let cap = budget.limit(&b).unwrap_or(a);
                        (b, a.min(cap))
                    })
                    .collect(),
            );
            match budget.try_charge(tier, &cost, now_s()) {
                Err(e) => {
                    warn(
                        hs,
                        "perm_round_budget_refused",
                        &[("error", Value::from(e.to_string()))],
                    );
                    return false;
                }
                Ok(Ok(())) => return true,
                Ok(Err(denied)) => {
                    let d = denied
                        .retry_at
                        .map(|t| Duration::from_secs_f64((t - now_s()).max(0.0)))
                        .unwrap_or(Duration::from_secs(1));
                    if !self.wait(d) {
                        return false;
                    }
                }
            }
        }
    }
}

/// What a pass over repos produced.
struct RepoPass {
    snaps: Vec<PermSnapshot>,
    /// Repos not answered (error, gone, or not reached).
    failed: usize,
    /// Not every repo was attempted, or the credential failed: the
    /// sweep's coverage is unknown (R52 part 2).
    unknown: bool,
    /// Repos this pass found with the repository feature disabled that
    /// are not closed yet (the store does not know, or they are open).
    closed: Vec<RepoKey>,
}

/// Close the repos a permission read found disabled (GL§12.3 step 3),
/// after their empty, complete snapshots were committed: flag them
/// disabled and set them `unsynced`, which resets their permissions. This
/// does not wait for an inventory listing, so a disabled repository is
/// closed in one round even while listings fail.
fn close_observed(store: &mut Store, hs: &HostSync, keys: &[RepoKey]) -> Result<()> {
    if keys.is_empty() {
        return Ok(());
    }
    let now = UnixMillis::now();
    for k in keys {
        store.set_repo_disabled(k, true)?;
        store.set_repo_state(k, RepoState::Unsynced, REPOSITORY_DISABLED, now)?;
    }
    info(
        hs,
        "gitlab_repos_disabled_observed",
        &[("closed", Value::from(keys.len()))],
    );
    Ok(())
}

/// F7 review: a repo read that found the code's visibility or the
/// project's Guest audience narrower than the store's (an internal project
/// made private, a project leaving a Guest cell) before any listing saw it
/// resets the repo now, before the read's snapshot commits, so no
/// user-scope grant from the old state (a Guest's, an internal-path one)
/// outlives the read ([`Store::narrow_on_read`]). Both come from the
/// adapter's newest read of the project (this one, or a narrower one that
/// overlapped it); the read's start is the snapshot's `as_of`. The
/// snapshot, built from this read alone, is cut to what that kept read
/// supports (re-review L2, [`restrict_to_read`]), so it never grants more
/// than the store records. R9: only when the kept read answers
/// differently from the sweep's own ([`cut_reason`], which also names
/// overlapping and newer reads apart), and on the version the sweep built
/// the snapshot with, never a later (possibly unreadable) read of it.
fn narrow_observed(
    store: &mut Store,
    hs: &HostSync,
    host: &GitLabHost,
    key: &RepoKey,
    snap: &mut PermSnapshot,
    obs: &RepoObservation,
) -> Result<()> {
    let Ok(id) = key.repo.as_str().parse::<i64>() else {
        return Ok(());
    };
    // The sweep's own read was recorded; if it is gone, it is its own.
    let kept = host.seen_read(id).unwrap_or(obs.read);
    let (v, r) = (kept.v, kept.r);
    if let Some(reason) = cut_reason(&obs.read, &kept)
        && restrict_to_read(snap, v, r, obs.version, reason)
    {
        warn(
            hs,
            "gitlab_snapshot_cut_to_narrower_read",
            &[("repo", Value::from(key.repo.as_str()))],
        );
    }
    let (visibility, _, _) = effective_visibility(v, r);
    if store.narrow_on_read(
        key,
        visibility,
        guest_audience(v, r),
        snap.as_of,
        UnixMillis::now(),
    )? {
        info(
            hs,
            "gitlab_narrowed_on_read",
            &[("repo", Value::from(key.repo.as_str()))],
        );
    }
    Ok(())
}

/// `sync_perms_repo` over `repos` in order. A repo whose repository is
/// disabled and already `unsynced` is not asked (the listing answered for
/// it). `PermsUnreadable` makes a repo `unsynced` (an answer: fail closed).
/// An `unsynced` repo with the feature enabled goes back to `active` just
/// before its snapshot is committed; its permissions stay `pending` until
/// then.
fn sync_repos(
    store: &mut Store,
    hs: &HostSync,
    host: &GitLabHost,
    repos: &[RepoRecord],
    tier: Tier,
    budget: &mut Budget,
    pacer: &mut Pacer<'_>,
) -> Result<RepoPass> {
    let mut out = RepoPass {
        snaps: Vec::new(),
        failed: 0,
        unknown: false,
        closed: Vec::new(),
    };
    let mut back = Vec::new();
    let mut i = 0usize;
    let mut tries = 0u32;
    while i < repos.len() {
        let r = &repos[i];
        if r.disabled && r.state == RepoState::Unsynced {
            i += 1;
            continue;
        }
        if !pacer.charge(hs, host, budget, tier, &Op::SyncPermsRepo) {
            let left = repos.len() - i;
            out.failed += left;
            out.unknown = true;
            warn(hs, "perm_round_stopped", &[("left", Value::from(left))]);
            break;
        }
        match block_on(host.sync_perms_repo_observed(&hs.identity, &r.key.repo)) {
            Ok((mut s, true, obs)) => {
                narrow_observed(store, hs, host, &r.key, &mut s, &obs)?;
                // Disabled on the host now, whatever the store says: its
                // empty snapshot is committed, then it is closed.
                if !(r.disabled && r.state == RepoState::Unsynced) {
                    out.closed.push(r.key.clone());
                }
                out.snaps.push(s);
            }
            Ok((mut s, false, obs)) => {
                narrow_observed(store, hs, host, &r.key, &mut s, &obs)?;
                if r.state == RepoState::Unsynced && !r.disabled {
                    back.push(r.key.clone());
                }
                out.snaps.push(s);
            }
            Err(HostError::Throttled { .. }) if tries + 1 < PERM_THROTTLE_TRIES => {
                absorb(host, budget);
                tries += 1;
                continue;
            }
            Err(HostError::PermsUnreadable { .. }) => {
                warn(
                    hs,
                    "perm_repo_unreadable",
                    &[("repo", Value::from(r.repo_id.as_str()))],
                );
                if r.state != RepoState::Unsynced {
                    store.set_repo_state(
                        &r.key,
                        RepoState::Unsynced,
                        "permissions unreadable",
                        UnixMillis::now(),
                    )?;
                }
            }
            Err(e) => {
                out.failed += 1;
                out.unknown |= crate::engine::coverage_unknown(&e);
                warn(
                    hs,
                    "perm_repo_failed",
                    &[
                        ("repo", Value::from(r.repo_id.as_str())),
                        ("error", Value::from(e.to_string())),
                    ],
                );
                if matches!(e, HostError::CredentialFailure { .. }) {
                    // The token stopped working mid-pass: stop calling.
                    let left = repos.len() - i - 1;
                    out.failed += left;
                    break;
                }
            }
        }
        absorb(host, budget);
        tries = 0;
        i += 1;
    }
    for k in back {
        store.set_repo_state(
            &k,
            RepoState::Active,
            "permissions readable again",
            UnixMillis::now(),
        )?;
    }
    Ok(out)
}

/// One permission round of a GitLab host (module docs; GL§12.3 steps 1–4).
pub fn round(
    store: &mut Store,
    hs: &HostSync,
    s: &GitLabSync,
    repo_due: bool,
    user_due: bool,
    budget: &mut Budget,
    stop: &AtomicBool,
) -> Result<()> {
    let host = &s.host;
    // This round's own listing, if it succeeded: taken now, so a later
    // round without one falls back to the two-interval bound. Only
    // `sync::run_host` sets it, right before this round (a failed listing
    // clears it), so it never carries over to another round. Its age is
    // not bounded here: derived grants are dated by their evidence
    // (`internal_readable`, M-C), and D4 refuses them at `max_staleness`.
    let own = s.round_listing.lock().expect("round_listing").take();
    let mut pacer = Pacer {
        waited: Duration::ZERO,
        stop,
    };
    // Step 1: the token is still the same active administrator.
    if !pacer.charge(hs, host, budget, Tier::PermActive, &Op::ValidateCredential) {
        return Ok(());
    }
    if let Err(e) = block_on(host.self_check(&hs.identity.id)) {
        warn(
            hs,
            "gitlab_self_check_failed",
            &[("error", Value::from(e.to_string()))],
        );
        absorb(host, budget);
        return Ok(());
    }
    let live: Vec<RepoRecord> = store
        .repos_for_host(hs.id())?
        .into_iter()
        .filter(|r| r.state != RepoState::Gone)
        .collect();
    // Repos this round re-read and found not internally readable, whether
    // or not their snapshot committed (the fleet guard may hold it, the
    // reset rule may withhold it): the freshest evidence wins, so the user
    // round derives no internal grant for them from the older listing or
    // snapshot (review of 0eb1b54, M2 b). Defence in depth: today a held
    // snapshot already leaves the repo `suspect` and a withheld one
    // `pending`, and `internal_readable` needs `ok`.
    let mut not_internal: BTreeSet<RepoKey> = BTreeSet::new();
    if repo_due {
        // Step 3: every live repo, the one evaluated longest ago first.
        let started = UnixMillis::now();
        let mut repos = live;
        let mut last = BTreeMap::new();
        for r in &repos {
            let t = store
                .current_snapshot(&SnapshotScope::Repo {
                    repo: r.key.clone(),
                })?
                .map_or(i64::MIN, |c| c.as_of.0);
            last.insert(r.key.clone(), t);
        }
        repos.sort_by_key(|r| (last[&r.key], r.key.clone()));
        let pass = sync_repos(store, hs, host, &repos, Tier::PermSweep, budget, &mut pacer)?;
        observed_not_internal(&pass.snaps, &mut not_internal);
        crate::engine::commit_repo_sweep(
            store,
            hs,
            &pass.snaps,
            started,
            crate::engine::Coverage {
                known: !pass.unknown,
                failed: pass.failed,
            },
        )?;
        close_observed(store, hs, &pass.closed)?;
    } else {
        // Step 2: pending repos (new, reset, or re-enabled), capped.
        let targeted: Vec<RepoRecord> = live
            .into_iter()
            .filter(|r| {
                matches!(
                    r.state,
                    RepoState::Active | RepoState::Quarantined | RepoState::Unsynced
                ) && r.perm_state == PermState::Pending
                    && !r.disabled
            })
            .take(GITLAB_TARGETED_MAX)
            .collect();
        if !targeted.is_empty() {
            let pass = sync_repos(
                store,
                hs,
                host,
                &targeted,
                Tier::PermActive,
                budget,
                &mut pacer,
            )?;
            observed_not_internal(&pass.snaps, &mut not_internal);
            // Not a sweep: the host's permission freshness does not advance.
            let a = crate::engine::assess_round(store, &pass.snaps)?;
            for snap in &pass.snaps {
                store.commit_perm_snapshot(snap, &a, None, UnixMillis::now())?;
            }
            close_observed(store, hs, &pass.closed)?;
        }
    }
    if user_due && !pacer.stopped() {
        users(store, hs, s, own, &not_internal, None, budget, &mut pacer)?;
    }
    absorb(host, budget);
    Ok(())
}

/// A linked account with no user snapshot yet (an IdP claim's first link at
/// a new colleague's first sign-in; also an enrolled link, whose
/// `account_link` row `principal add` writes in its own transaction) is
/// probed at the sync loop's next tick, not at the next user round
/// (`perms.user_sync_interval_s` away). Runs between rounds, after the
/// loop's credential check.
///
/// The probe is the user round's own per-account work ([`users`] with an
/// account filter: the Sudo listing, the internal path, deny evidence), so
/// it grants exactly what that round would, and fails closed the same way:
/// a failed or refused listing commits nothing and the account stays "not
/// yet probed". Before it, the token is checked as at a round's start (the
/// same active administrator). It is not a user round: it records no
/// `user` sweep (restore readiness counts those, security-gaps §6), and it
/// never waits for budget room, so the tick is not held up: an account the
/// budget has no room for is left for a later tick (it cost the host no
/// call; `gitlab_link_probe_deferred`). Each account the probe reached the
/// host for is tried once until the next user round
/// ([`GitLabSync::link_probed`]), at most [`LINK_PROBE_MAX`] per tick; with
/// nothing new to probe it makes no host call. Returns the number of user
/// snapshots committed.
pub fn probe_new_links(
    store: &mut Store,
    hs: &HostSync,
    budget: &mut Budget,
    stop: &AtomicBool,
) -> Result<usize> {
    let Adapter::GitLab(s) = &hs.adapter else {
        return Ok(0);
    };
    let host = &s.host;
    let now = UnixMillis::now();
    let mut fresh = BTreeSet::new();
    {
        let tried = s.link_probed.lock().expect("link_probed");
        for acct in crate::engine::round_accounts(store, hs, now)? {
            if fresh.len() >= LINK_PROBE_MAX {
                break;
            }
            if tried.contains(&acct) {
                continue;
            }
            let scope = SnapshotScope::User {
                account: HostAccount {
                    host: hs.id().clone(),
                    account: acct.clone(),
                },
            };
            if store.current_snapshot(&scope)?.is_none() {
                fresh.insert(acct);
            }
        }
    }
    if fresh.is_empty() {
        return Ok(0);
    }
    // No waiting at a tick: any denied charge stops the probe.
    let mut pacer = Pacer {
        waited: PERM_ROUND_WAIT_MAX,
        stop,
    };
    if !pacer.charge(hs, host, budget, Tier::PermActive, &Op::ValidateCredential) {
        // No host call was made: the accounts stay untried, so a later
        // tick probes them (still at most LINK_PROBE_MAX per tick).
        link_probe_deferred(hs, s, &fresh);
        return Ok(0);
    }
    s.link_deferred.lock().expect("link_deferred").clear();
    // Tried from here, whatever the host answers: one attempt per user
    // interval.
    s.link_probed
        .lock()
        .expect("link_probed")
        .extend(fresh.iter().cloned());
    if let Err(e) = block_on(host.self_check(&hs.identity.id)) {
        warn(
            hs,
            "gitlab_link_probe_self_check_failed",
            &[("error", Value::from(e.to_string()))],
        );
        absorb(host, budget);
        return Ok(0);
    }
    let n = users(
        store,
        hs,
        s,
        None,
        &BTreeSet::new(),
        Some(&fresh),
        budget,
        &mut pacer,
    )?;
    absorb(host, budget);
    info(
        hs,
        "gitlab_link_probe",
        &[
            ("accounts", Value::from(fresh.len())),
            ("probed", Value::from(n)),
        ],
    );
    Ok(n)
}

/// Log that the budget had no room to probe `accounts`, once per change of
/// the deferred set (the probe retries at every tick while it has none).
fn link_probe_deferred(hs: &HostSync, s: &GitLabSync, accounts: &BTreeSet<String>) {
    let mut last = s.link_deferred.lock().expect("link_deferred");
    if *last != *accounts {
        info(
            hs,
            "gitlab_link_probe_deferred",
            &[("accounts", Value::from(accounts.len()))],
        );
        last.clone_from(accounts);
    }
}

/// Repos among `snaps` (this round's repo reads) whose read carries no
/// `NonExternalAuthenticated` grant: re-read, and not internally readable
/// now. Committed or not, that read is newer than any listing or snapshot
/// the internal path would rest on.
fn observed_not_internal(snaps: &[PermSnapshot], out: &mut BTreeSet<RepoKey>) {
    for s in snaps {
        if let SnapshotScope::Repo { repo } = &s.scope
            && !s
                .grants
                .iter()
                .any(|g| g.subject == Subject::NonExternalAuthenticated)
        {
            out.insert(repo.clone());
        }
    }
}

/// The user round (GL§12.3 step 4; module docs). With `only`, the probe of
/// newly linked accounts ([`probe_new_links`]): only those accounts, and
/// committed without recording a `user` sweep. Returns the number of user
/// snapshots committed.
#[allow(clippy::too_many_arguments)]
fn users(
    store: &mut Store,
    hs: &HostSync,
    s: &GitLabSync,
    own: Option<UnixMillis>,
    not_internal: &BTreeSet<RepoKey>,
    only: Option<&BTreeSet<String>>,
    budget: &mut Budget,
    pacer: &mut Pacer<'_>,
) -> Result<usize> {
    let host = &s.host;
    if only.is_none() {
        // This round tries every account: the next probe starts afresh.
        s.link_probed.lock().expect("link_probed").clear();
        s.link_deferred.lock().expect("link_deferred").clear();
    }
    // The round counts as a `user` sweep from here (security-gaps §6).
    let started = UnixMillis::now();
    let t_r = UnixMillis::now();
    // F7: a Guest grant rests on the adapter's visibility read; one older
    // than D4's bound is withheld and disclosed, not written (like
    // `internal_readable`'s floor).
    let guest_floor = UnixMillis(t_r.0.saturating_sub(s.max_staleness.as_millis() as i64));
    // GL§7.5 (a), amended: the round's own successful listing, however long
    // ago its reconcile and sweep began; else one within two intervals.
    let fresh = own.is_some_and(|t| t.0 <= t_r.0) || s.inventory_fresh(t_r);
    let last = s.last_inventory();
    if only.is_none() {
        info(
            hs,
            "gitlab_user_round",
            &[
                ("t_r", Value::from(t_r.0)),
                (
                    "last_inventory",
                    last.map_or(Value::Null, |t| Value::from(t.0)),
                ),
                ("own_listing", Value::from(own.is_some())),
                (
                    "age_ms",
                    last.map_or(Value::Null, |t| Value::from(t_r.0 - t.0)),
                ),
                ("fresh", Value::from(fresh)),
            ],
        );
    }
    let ir = if fresh {
        let listed = s.listed_at.lock().expect("listed_at").clone();
        let mut ir = internal_readable(store, hs.id(), t_r, &listed, s.max_staleness)?;
        ir.retain(|k, _| !not_internal.contains(k));
        ir
    } else {
        // The probe logs under its own name: the round's event describes
        // the round (operator guide, event table).
        warn(
            hs,
            if only.is_some() {
                "gitlab_link_probe_inventory_stale"
            } else {
                "gitlab_inventory_stale"
            },
            &[
                (
                    "last_inventory",
                    last.map_or(Value::Null, |t| Value::from(t.0)),
                ),
                ("t_r", Value::from(t_r.0)),
                (
                    "age_ms",
                    last.map_or(Value::Null, |t| Value::from(t_r.0 - t.0)),
                ),
                (
                    "bound_ms",
                    Value::from(2 * s.inventory_every.as_millis() as i64),
                ),
            ],
        );
        BTreeMap::new()
    };
    let ir_keys: BTreeSet<RepoKey> = ir.keys().cloned().collect();
    let known: BTreeMap<String, KnownRepo> = store
        .repos_for_host(hs.id())?
        .into_iter()
        .map(|r| {
            // A gone repo is purged from the index: nothing to grant, and
            // not an unknown project either.
            let k = if r.disabled || r.state == RepoState::Gone {
                KnownRepo::Disabled
            } else {
                KnownRepo::Indexed
            };
            (r.key.repo.as_str().to_string(), k)
        })
        .collect();
    let lookup = |id: &HostRepoId| {
        known
            .get(id.as_str())
            .copied()
            .unwrap_or(KnownRepo::Unknown)
    };
    let mut accounts = crate::engine::round_accounts(store, hs, t_r)?;
    if let Some(only) = only {
        accounts.retain(|a| only.contains(a));
    }
    // The account synced longest ago first (none yet: first), like the
    // repo sweep: a round cut short by the budget resumes from the
    // accounts it did not reach, so no account is starved.
    let mut order = Vec::with_capacity(accounts.len());
    for acct in accounts {
        let scope = SnapshotScope::User {
            account: HostAccount {
                host: hs.id().clone(),
                account: acct.clone(),
            },
        };
        let t = store
            .current_snapshot(&scope)?
            .map_or(i64::MIN, |c| c.as_of.0);
        order.push((t, acct));
    }
    order.sort();
    let mut got = Vec::new();
    for (_, acct) in &order {
        if parse_id(acct).is_none() {
            warn(
                hs,
                "linked_account_invalid",
                &[("account", Value::from(acct.as_str()))],
            );
            continue;
        }
        if !pacer.charge(hs, host, budget, Tier::PermActive, &Op::SyncPermsUser) {
            // The probe's accounts not reached stay tried: its self-check
            // already cost host calls, so retrying at every tick would
            // repeat them. They wait for the user round.
            warn(
                hs,
                if only.is_some() {
                    "gitlab_link_probe_cut_short"
                } else {
                    "user_round_cut_short"
                },
                &[],
            );
            break;
        }
        let handle = UserCredHandle {
            identity: hs.identity.id.clone(),
            account: HostAccount {
                host: hs.id().clone(),
                account: acct.clone(),
            },
        };
        let r = block_on(host.sync_user(&handle, t_r, guest_floor, &lookup));
        absorb(host, budget);
        match r {
            Ok(UserOutcome::Synced { snapshot, status }) => {
                let mut e = expand_internal(&snapshot, &status, &ir);
                if !fresh && status.reads_internal() {
                    // Rule (a): no derived grant; and no deny evidence on
                    // this listing, or the internal repos the account still
                    // reads would be suspended.
                    e.complete = false;
                    let l = LossReason::Other(LOSS_INVENTORY_STALE.into());
                    if !e.lossy.contains(&l) {
                        e.lossy.push(l);
                    }
                }
                got.push((e, status));
            }
            Ok(UserOutcome::Skipped { detail, .. }) => warn(
                hs,
                "gitlab_user_skipped",
                &[
                    ("account", Value::from(acct.as_str())),
                    ("detail", Value::from(detail)),
                ],
            ),
            Err(e @ HostError::CredentialFailure { .. }) => {
                // The token is at fault (GL§7.4): commit nothing this round.
                warn(
                    hs,
                    if only.is_some() {
                        "gitlab_link_probe_stopped"
                    } else {
                        "gitlab_user_round_stopped"
                    },
                    &[("error", Value::from(e.to_string()))],
                );
                return Ok(0);
            }
            Err(e) => crate::engine::user_failed(hs, acct, &e),
        }
    }
    // Deny evidence: a complete listing's omissions when the flag is on;
    // a blocked, deactivated, locked or deleted account's empty snapshot
    // always (GL§7.7, `deny_evidence` decides per account).
    if !got.is_empty() && (host.user_listing_denies() || got.iter().any(|(_, st)| st.denied())) {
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
        for (snap, status) in &got {
            let SnapshotScope::User { account } = &snap.scope else {
                continue;
            };
            let subject = Subject::Account(account.account.clone());
            let deny = deny_evidence(host, snap, &current, &ir_keys, status);
            let since = UnixMillis(snap.as_of.0.saturating_add(1));
            let mut suspended = 0usize;
            for repo in &deny {
                if store.suspend_grant(&snap.scope, repo, &subject, GITLAB_USER_DENY, since, now)? {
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
    // An incomplete listing keeps its scope's suspensions only when the
    // listing is evidence (flag on). With the flag off the only deny
    // evidence is the account state, and an active account has none left:
    // its snapshot lifts them even when lossy (an administrator's or
    // auditor's always is, GL§24).
    let keep = got
        .iter()
        .filter(|(_, st)| host.user_listing_denies() || st.denied())
        .map(|(s, _)| s);
    crate::engine::keep_suspensions(store, keep, GITLAB_USER_DENY)?;
    let snaps: Vec<PermSnapshot> = got.into_iter().map(|(s, _)| s).collect();
    if only.is_some() {
        // A probe of some accounts, not a user round: no `user` sweep.
        let a = crate::engine::assess_round(store, &snaps)?;
        for snap in &snaps {
            store.commit_perm_snapshot(snap, &a, None, UnixMillis::now())?;
        }
    } else {
        crate::engine::commit_user_snaps(store, hs, &snaps, started)?;
    }
    Ok(snaps.len())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn narrow_observed_uses_the_sweeps_version_for_member_rows() {
        use std::os::unix::fs::PermissionsExt;

        use lanternfish_scm::gitx::GitOptions;
        use lanternfish_scm::guard::GuardMode;
        use lanternfish_scm::hosts::gitlab::{ProjVis, RepoAccess, VisRead, loss};
        use lanternfish_scm::http::{Method, ReplayKey, ReplayTransport, Response};
        use lanternfish_scm::model::{AclUnit, Grant};
        use lanternfish_scm::store::HostRecord;

        let dir = tempfile::tempdir().unwrap();
        let token = dir.path().join("fixture");
        std::fs::write(&token, "fixture").unwrap();
        std::fs::set_permissions(&token, std::fs::Permissions::from_mode(0o600)).unwrap();
        let cfg = Config::parse(&format!(
            r#"
data_dir = "{root}"
roles = ["sync"]
[serve]
listen = "127.0.0.1:0"
[auth]
mode = "static"
static_tokens = "{root}/unused"
[[host]]
id = "gitlab"
kind = "gitlab"
base_url = "https://gitlab.invalid"
[host.sync_identity]
cred_kind = "pat"
secret = "file:{root}/fixture"
scopes = ["read_api", "sudo", "read_repository"]
"#,
            root = dir.path().display(),
        ))
        .unwrap();
        let origin = &cfg.hosts[0].base_url;
        let mut transport = ReplayTransport::new(origin);
        transport.add(
            ReplayKey { method: Method::Get, path_and_query: "/api/v4/projects/1".into(), sudo: None },
            Response { status: 200, headers: vec![], body: br#"{"id":1,"path_with_namespace":"g/p","visibility":"public","repository_access_level":"private"}"#.to_vec() },
        );
        let transport = Arc::new(transport);
        let hs = HostSync::gitlab(
            &cfg,
            &cfg.hosts[0],
            transport.clone(),
            GitOptions::new(dir.path().join("tmp")),
        )
        .unwrap();
        let Adapter::GitLab(sync) = &hs.adapter else {
            unreachable!()
        };
        let meta = block_on(
            sync.host
                .get_repo(&hs.identity, &HostRepoId::new("1").unwrap()),
        )
        .unwrap();
        let mut store = Store::open(&dir.path().join("store.sqlite")).unwrap();
        store
            .upsert_host(
                &HostRecord {
                    id: meta.key.host.clone(),
                    base_url: origin.clone(),
                    caps: sync.host.caps().clone(),
                    guard_mode: GuardMode::FailClosed,
                },
                UnixMillis(1),
            )
            .unwrap();
        store.upsert_repo(&meta, UnixMillis(1)).unwrap();
        let read = VisRead {
            v: ProjVis::Public,
            r: RepoAccess::Enabled,
            start: UnixMillis(1),
            end: UnixMillis(2),
            // Answered before the replayed project read above started
            // (that read took the process's first read-order values).
            start_seq: 0,
            end_seq: 0,
        };
        for (version, levels) in [
            (Some((19, 6, 0)), vec![10, 15, 20]),
            (Some((19, 5, 9)), vec![15, 20]),
            (None, vec![20]),
        ] {
            let mut snap = PermSnapshot {
                scope: SnapshotScope::Repo {
                    repo: meta.key.clone(),
                },
                as_of: read.start,
                granularity: Granularity::Repo,
                grants: [None, Some(10), Some(15), Some(20)]
                    .into_iter()
                    .map(|level| Grant {
                        subject: level
                            .map_or(Subject::Anonymous, |l: i64| Subject::Account(l.to_string())),
                        unit: AclUnit::Repo {
                            repo: meta.key.clone(),
                        },
                        level,
                        evidence_as_of: None,
                    })
                    .collect(),
                visibility: Some(Visibility::Public),
                complete: true,
                lossy: vec![],
                identity: hs.identity.id.clone(),
            };
            narrow_observed(
                &mut store,
                &hs,
                &sync.host,
                &meta.key,
                &mut snap,
                &RepoObservation { read, version },
            )
            .unwrap();
            assert_eq!(
                snap.grants
                    .iter()
                    .map(|g| g.level.unwrap())
                    .collect::<Vec<_>>(),
                levels
            );
            assert!(!snap.complete);
            assert_eq!(
                snap.lossy,
                [LossReason::Other(loss::NEWER_READ_DIFFERS.into())]
            );
        }
        // The single replayed project read supplied the kept observation.
        // A fresh version lookup here would give different evidence.
        assert_eq!(transport.log().len(), 1);
    }

    #[test]
    fn gitlab_credential_daily_and_expiry_boundaries() {
        let mut status = CredentialStatus {
            checked_at: Some(UnixMillis(100)),
            expires_at: Some(UnixMillis(100 + 2 * DAY_MS)),
        };
        assert_eq!(status.days_left(UnixMillis(100)), Some(2));
        assert_eq!(status.days_left(UnixMillis(100 + DAY_MS - 1)), Some(1));
        assert!(!status.current(UnixMillis(100 + DAY_MS)));
        assert!(!status.current(UnixMillis(99)));
        status.expires_at = Some(UnixMillis(110));
        assert_eq!(status.days_left(UnixMillis(109)), Some(0));
        assert!(!status.current(UnixMillis(110)));
        status.expires_at = None;
        assert!(status.current(UnixMillis(101)));
        assert_eq!(status.days_left(UnixMillis(101)), None);
        assert!(!CredentialStatus::default().current(UnixMillis(100)));
    }

    #[test]
    fn links_are_canonical_decimal_ids() {
        assert!(valid_link("17"));
        for bad in ["0", "-3", "017", "+17", "alice", "", "1.0"] {
            assert!(!valid_link(bad), "{bad}");
        }
    }
}
