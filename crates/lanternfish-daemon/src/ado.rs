//! Azure DevOps hosts in the daemon (design `p7-scm.md` §20, slice A8):
//! config, construction, the permission round and the project-change
//! guard. Kept in one file so the shared daemon files only gain one-line
//! match arms.
//!
//! - **Config** (`[host.ado]`): Services `base_url` is exactly
//!   `https://dev.azure.com/{org}`; Server `base_url` is the collection URL
//!   (`https://ado.example.test/tfs/DefaultCollection`). Credentials:
//!   `scoped_pat` (Services) or `pat` (Server). Entra service principals
//!   and managed identities work in the adapter but are refused here: the
//!   reconciler holds one static git credential and Entra tokens expire
//!   (a refreshing source is a merge item). The certificate form, global
//!   PATs, Azure DevOps OAuth and NTLM/Kerberos are refused with a reason
//!   (§20.2). Server
//!   access levels must be declared for any account grant (§20.5).
//! - **Transports**: Services gets one per fixed origin (core, Identities,
//!   entitlements), all with the 75 s ADO timeout (§20.1);
//!   `ca_file` is refused there (public roots). Server gets one, honouring
//!   `ca_file`.
//! - **Round**: links (storage-key GUIDs: the config's and the store's,
//!   enrolled ones included, read each round, R124 B1) are handed to the
//!   adapter, the sweep cache is reset, every live repo is evaluated, the
//!   one evaluated longest ago first. A round that evaluated every repo
//!   gives each of those accounts a complete, empty user snapshot (its
//!   access is the sweep's; the view then stops saying "not yet
//!   probed"). A `PermsUnreadable` repo, or one whose names cannot go in a
//!   git URL, is marked `unsynced` (denied to everyone, disclosed); it
//!   comes back `active` once a snapshot commits again.
//! - **Metering** (§20.9): the round's REST calls are charged to the sync
//!   loop's budget (`perm_sweep` tier of the TSTU or Server REST bucket,
//!   the pool the reconciler's git ops draw on) after each repo, waiting
//!   for room; learned `X-RateLimit-Limit`s and throttle signals go into
//!   the same budget. A delayed 200 pauses the round before the next repo;
//!   a 429 blocks permission calls (they fail fast) and the repo is retried
//!   after `Retry-After`, at most [`PERM_THROTTLE_TRIES`] blocks, after
//!   which the round stops calling and the sweep stays incomplete. Total
//!   waiting is bounded by [`PERM_ROUND_WAIT_MAX`].
//! - **Project change** (a transfer, or a project rename, seen as a
//!   different project segment in the display name): the repo's current
//!   grants came from the old project's ACL, so an empty, incomplete
//!   snapshot is committed at once, before the next sweep re-derives it.
//!
//! Webhooks: `webhooks = true` needs an https `receiver.public_base_url`
//! (Basic auth requires https [AD5]). The daemon has no subscription
//! driver yet for any host; the adapter's `subscribe`/health/`parse_hint`
//! are ready for it.

use std::collections::BTreeMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use anyhow::{Context, Result, bail, ensure};
use std::time::Duration;

use lanternfish_scm::caps::HostKind;
use lanternfish_scm::cost::{Budget, Cost, Tier};
use lanternfish_scm::cred::IdentityRole;
use lanternfish_scm::error::ErrorClass;
use lanternfish_scm::gitx::{GitCred, GitOptions};
use lanternfish_scm::guard::{GuardConfig, SweepObservation, assess};
use lanternfish_scm::host::{CodeHost, Op};
use lanternfish_scm::hosts::ado::auth::AdoCred;
use lanternfish_scm::hosts::ado::perms::ServerAccess;
use lanternfish_scm::hosts::ado::{
    self, AdoConfig, AdoHost, AdoIdentity, AdoTransports, SERVICES_ORIGIN, VSAEX_ORIGIN,
    VSSPS_ORIGIN,
};
use lanternfish_scm::http::{Transport, UreqTransport, origin_of};
use lanternfish_scm::model::{
    Granularity, HostAccount, HostId, IdentityId, LossReason, PermSnapshot, RepoKey, SnapshotScope,
    UnixMillis,
};
use lanternfish_scm::store::{RepoState, Store};
use serde::Deserialize;
use serde_json::Value;

use crate::config::{Config, HostConfig, LogLevel};
use crate::engine::block_on;
use crate::log;
use crate::sync::{HostSync, IDENTITY};

/// Loss reason of the snapshot committed on a project change.
pub const LOSS_PROJECT_CHANGED: &str = "ado_project_changed";
/// Body cap of ADO REST answers **[T]**.
const REST_MAX_BODY: u64 = 16 << 20;

/// Server access-level declaration (`server_access_levels`).
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(untagged)]
pub enum ServerAccessConfig {
    /// `"operator_attests_basic"`.
    Attest(String),
    Groups {
        stakeholder_groups: Vec<String>,
    },
}

/// `[host.ado]`.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AdoHostConfig {
    /// Services, service principals: the Entra tenant.
    #[serde(default)]
    pub tenant_id: Option<String>,
    /// Services, service principals: the application (client) id.
    #[serde(default)]
    pub client_id: Option<String>,
    /// Server: how access levels are known (§20.5).
    #[serde(default)]
    pub server_access_levels: Option<ServerAccessConfig>,
    /// Group descriptors the operator declares complete (§20.5).
    #[serde(default)]
    pub complete_groups: Vec<String>,
    /// §20.11 N1 answered "includes groups" (only ever removes grants).
    #[serde(default)]
    pub host_effective_includes_groups: bool,
    /// Subscribe to PR events (a policy uses `open_pr_sources`).
    #[serde(default)]
    pub pr_events: bool,
}

fn is_ado(h: &HostConfig) -> bool {
    matches!(
        h.host_kind(),
        Some(HostKind::AdoServices | HostKind::AdoServer)
    )
}

/// Services: the organization in `https://dev.azure.com/{org}`.
fn services_org(base: &str) -> Option<String> {
    let rest = base.strip_prefix(&format!("{SERVICES_ORIGIN}/"))?;
    let org = rest.strip_suffix('/').unwrap_or(rest);
    ado::wire::valid_org(org).then(|| org.to_string())
}

/// Server: (origin, collection path) of the collection URL.
fn server_parts(base: &str) -> Option<(String, String)> {
    let origin = origin_of(base)?;
    let rest = base.get(origin.len()..)?;
    let path = rest.strip_suffix('/').unwrap_or(rest);
    (base.starts_with("https://") && ado::wire::valid_collection_path(path))
        .then(|| (origin, path.to_string()))
}

fn cred(kind: HostKind, h: &HostConfig) -> Result<AdoCred> {
    let si = h
        .sync_identity
        .as_ref()
        .with_context(|| format!("host {}: sync_identity is required", h.id))?;
    let services = kind == HostKind::AdoServices;
    Ok(match si.cred_kind.as_str() {
        "scoped_pat" if services => AdoCred::Pat {
            secret: si.secret.clone(),
        },
        "pat" if !services => AdoCred::Pat {
            secret: si.secret.clone(),
        },
        "pat" => bail!(
            "host {}: declare cred_kind = \"scoped_pat\": a PAT cannot be probed for global vs organization scope, so the scope must be declared (design §20.2)",
            h.id
        ),
        // The adapter supports both (slice A2), but Entra access tokens
        // expire within hours and the reconciler holds one static git
        // credential, built at start: refused here until the daemon has a
        // refreshing credential source (merge item).
        "entra_sp_secret" | "entra_sp_federated" if services => {
            bail!(
                "host {}: Entra service principals need a refreshing git credential source in the daemon, which is not wired yet; use cred_kind = \"scoped_pat\"",
                h.id
            )
        }
        "entra_sp_secret" | "entra_sp_federated" => bail!(
            "host {}: Entra credentials are Services-only [AD18]; Azure DevOps Server takes a PAT",
            h.id
        ),
        "entra_managed_identity" => bail!(
            "host {}: managed identity is not wired in the daemon yet (it needs the instance metadata endpoint and no stored secret); use a service principal",
            h.id
        ),
        "entra_sp_cert" => bail!(
            "host {}: the Entra certificate form needs a JWT signer the workspace does not ship (design §20.13 A-M8)",
            h.id
        ),
        "global_pat" => bail!(
            "host {}: global PATs stop working on 2027-01-27 [AD26]; use an organization-scoped PAT or Entra",
            h.id
        ),
        "oauth" => bail!(
            "host {}: Azure DevOps OAuth is scheduled for removal in 2026 [AD28]; use Entra",
            h.id
        ),
        "ntlm" | "negotiate" => bail!(
            "host {}: NTLM and Kerberos are out of scope in v1 (design §20.2)",
            h.id
        ),
        other => bail!(
            "host {}: cred_kind {other:?} is not accepted on Azure DevOps",
            h.id
        ),
    })
}

fn server_access(h: &HostConfig) -> Result<ServerAccess> {
    Ok(
        match h.ado.as_ref().and_then(|a| a.server_access_levels.clone()) {
            None => ServerAccess::Undeclared,
            Some(ServerAccessConfig::Attest(s)) if s == "operator_attests_basic" => {
                ServerAccess::OperatorAttestsBasic
            }
            Some(ServerAccessConfig::Attest(s)) => bail!(
                "host {}: ado.server_access_levels {s:?}: use \"operator_attests_basic\" or {{ stakeholder_groups = [...] }}",
                h.id
            ),
            Some(ServerAccessConfig::Groups { stakeholder_groups }) => {
                ensure!(
                    !stakeholder_groups.is_empty(),
                    "host {}: ado.server_access_levels.stakeholder_groups is empty",
                    h.id
                );
                ServerAccess::StakeholderGroups(stakeholder_groups)
            }
        },
    )
}

/// `check-config` rules for an ADO host (called from `Config::validate`).
pub fn validate(cfg: &Config, h: &HostConfig, syncs: bool) -> Result<()> {
    let kind = h.host_kind().expect("validated kind");
    match kind {
        HostKind::AdoServices => {
            ensure!(
                services_org(&h.base_url).is_some(),
                "host {}: base_url must be {SERVICES_ORIGIN}/<organization>",
                h.id
            );
            ensure!(
                h.ca_file.is_none(),
                "host {}: ca_file is for Azure DevOps Server; Services uses public roots",
                h.id
            );
            if let Some(t) = h.ado.as_ref().and_then(|a| a.tenant_id.as_deref()) {
                ensure!(
                    ado::wire::valid_tenant(t),
                    "host {}: ado.tenant_id is not a GUID or a domain",
                    h.id
                );
            }
            ensure!(
                h.ado
                    .as_ref()
                    .is_none_or(|a| a.server_access_levels.is_none()),
                "host {}: ado.server_access_levels is for Azure DevOps Server",
                h.id
            );
        }
        _ => {
            ensure!(
                server_parts(&h.base_url).is_some(),
                "host {}: base_url must be the https collection URL (https://host/tfs/DefaultCollection)",
                h.id
            );
            server_access(h)?;
        }
    }
    if let Some(c) = h.ado.as_ref().and_then(|a| a.client_id.as_deref()) {
        ensure!(
            ado::wire::guid(c).is_some(),
            "host {}: ado.client_id must be a GUID",
            h.id
        );
    }
    if h.webhooks {
        ensure!(
            cfg.receiver
                .as_ref()
                .is_some_and(|r| r.public_base_url.starts_with("https://")),
            "host {}: Azure DevOps hooks use basic auth, which needs an https receiver.public_base_url [AD5]",
            h.id
        );
    }
    if syncs {
        cred(kind, h)?;
        if kind == HostKind::AdoServices
            && let Some(a) = &h.ado
            && a.client_id.is_some()
        {
            ensure!(
                a.tenant_id.is_some(),
                "host {}: a service principal needs ado.tenant_id",
                h.id
            );
        }
    }
    Ok(())
}

/// Whether `id` is a valid link target on an ADO host (a storage key).
pub fn valid_link(id: &str) -> bool {
    ado::wire::guid(id).is_some_and(|g| g == id)
}

fn transport(origin: &str, ca: Option<&[u8]>) -> Result<Arc<dyn Transport>> {
    let t = match ca {
        Some(pem) => UreqTransport::with_ca(origin, ado::REST_TIMEOUT, REST_MAX_BODY, pem),
        None => UreqTransport::new(origin, ado::REST_TIMEOUT, REST_MAX_BODY),
    }
    .map_err(|e| anyhow::anyhow!("transport {origin}: {e}"))?;
    Ok(Arc::new(t))
}

/// The adapter and the sync identity's git credential.
pub fn build(h: &HostConfig, _git: &GitOptions) -> Result<(AdoHost, GitCred)> {
    let kind = h.host_kind().expect("validated kind");
    let id = HostId::new(h.id.clone()).map_err(|e| anyhow::anyhow!("host {}: {e}", h.id))?;
    let a = h.ado.clone().unwrap_or_default();
    let c = cred(kind, h)?;
    let (mut acfg, t) = if kind == HostKind::AdoServices {
        let org = services_org(&h.base_url).context("base_url")?;
        let mut acfg = AdoConfig::services(&org);
        acfg.tenant_id = a.tenant_id.clone();
        (
            acfg,
            AdoTransports {
                core: transport(SERVICES_ORIGIN, None)?,
                login: None,
                imds: None,
                vssps: Some(transport(VSSPS_ORIGIN, None)?),
                vsaex: Some(transport(VSAEX_ORIGIN, None)?),
            },
        )
    } else {
        let (origin, path) = server_parts(&h.base_url).context("base_url")?;
        let pem = match &h.ca_file {
            Some(ca) => Some(crate::config::read_public_file(
                &format!("host {}: ca_file", h.id),
                ca,
            )?),
            None => None,
        };
        let mut acfg = AdoConfig::server(&path);
        acfg.server_access = server_access(h)?;
        (
            acfg,
            AdoTransports {
                core: transport(&origin, pem.as_deref())?,
                login: None,
                imds: None,
                vssps: None,
                vsaex: None,
            },
        )
    };
    acfg.complete_groups = a.complete_groups.clone();
    acfg.host_effective_includes_groups = a.host_effective_includes_groups;
    acfg.pr_events = a.pr_events;
    let iid = IdentityId(IDENTITY.into());
    let host = AdoHost::new(
        id,
        acfg,
        t,
        [(
            iid.clone(),
            AdoIdentity {
                role: IdentityRole::Sync,
                cred: c,
            },
        )]
        .into(),
    )
    .map_err(|e| anyhow::anyhow!("host {}: {e}", h.id))?;
    let gc = block_on(host.git_cred(&iid)).map_err(|e| anyhow::anyhow!("host {}: {e}", h.id))?;
    Ok((host, gc))
}

fn warn(hs: &HostSync, event: &str, fields: &[(&str, Value)]) {
    let mut f = vec![("host", Value::from(hs.id().as_str()))];
    f.extend(fields.iter().cloned());
    log::event(LogLevel::Warn, "sync", event, &f);
}

/// Longest single wait of the permission round for budget room or a
/// throttle pause **[T]**.
const PERM_WAIT_MAX: Duration = Duration::from_secs(60);
/// Total waiting one permission round may do before it stops, leaving the
/// sweep incomplete (the next round starts with the repos evaluated
/// longest ago) **[T]**.
const PERM_ROUND_WAIT_MAX: Duration = Duration::from_secs(600);
/// Attempts per repo the host may block (429) before the round stops
/// **[T]**. An attempt cut short by a delayed 200 still made progress (the
/// call that was delayed succeeded and is cached), so it is not counted;
/// [`PERM_ATTEMPTS_MAX`] bounds those.
const PERM_THROTTLE_TRIES: u32 = 3;
/// Attempts per repo, whatever the cause **[T]**.
const PERM_ATTEMPTS_MAX: u32 = 64;

fn now_s() -> f64 {
    UnixMillis::now().0 as f64 / 1000.0
}

/// Learned limits and throttle signals the adapter recorded, into the
/// budget the reconciler shares (same identity, same TSTU pool).
fn absorb(host: &AdoHost, budget: &mut Budget) {
    for (b, l) in host.drain_learned_limits() {
        budget.learn_limit(&b, l);
    }
    for (b, d) in host.drain_throttle() {
        budget.throttle(&b, d.unwrap_or(ado::THROTTLE_DEFAULT), now_s());
    }
}

/// Pacing of the permission round: charge the REST calls the adapter made
/// to the budget's `perm_sweep` tier, waiting for room, and wait out a
/// throttle pause. `false` once the round has waited its whole allowance.
struct Pacer<'a> {
    charged: u64,
    waited: Duration,
    /// The daemon's shutdown flag. A wait returns `false` within
    /// [`STOP_SLICE`] of it being set.
    stop: &'a AtomicBool,
}

/// Longest uninterrupted sleep while waiting: the stop flag is looked at
/// this often.
const STOP_SLICE: Duration = Duration::from_millis(100);

#[cfg(not(test))]
use std::thread::sleep as pause;
/// The unit tests count the slices on a clock of their own.
#[cfg(test)]
use tests::pause;

impl Pacer<'_> {
    /// Wait `d` (clamped), in slices so `stop` is honoured promptly.
    /// `false` when stopped or when the round's whole allowance is spent;
    /// the time actually slept is what counts against the allowance.
    fn wait(&mut self, d: Duration) -> bool {
        let d = d.clamp(Duration::from_millis(10), PERM_WAIT_MAX);
        if self.waited + d > PERM_ROUND_WAIT_MAX {
            return false;
        }
        let mut left = d;
        while !left.is_zero() {
            if self.stop.load(Ordering::SeqCst) {
                return false;
            }
            let step = left.min(STOP_SLICE);
            pause(step);
            self.waited += step;
            left -= step;
        }
        !self.stop.load(Ordering::SeqCst)
    }

    /// Charge every permission call made since the last charge. `Err` is
    /// a budget that refuses the charge as malformed (the caller stops the
    /// round, never the host's loop).
    fn settle(&mut self, host: &AdoHost, budget: &mut Budget) -> Result<bool, String> {
        let issued = host.perm_calls_issued();
        while self.charged < issued {
            absorb(host, budget);
            // Never more than the bucket holds (header-derived costs and
            // limits are untrusted).
            let cost = Cost(
                host.cost(&Op::SyncPermsRepo)
                    .0
                    .into_iter()
                    .map(|(b, a)| {
                        let cap = budget.limit(&b).unwrap_or(a);
                        (b, a.min(cap))
                    })
                    .collect(),
            );
            match budget
                .try_charge(Tier::PermSweep, &cost, now_s())
                .map_err(|e| format!("budget: {e}"))?
            {
                Ok(()) => self.charged += 1,
                Err(denied) => {
                    let d = denied
                        .retry_at
                        .map(|t| Duration::from_secs_f64((t - now_s()).max(0.0)))
                        .unwrap_or(Duration::from_secs(1));
                    if !self.wait(d) {
                        return Ok(false);
                    }
                }
            }
        }
        Ok(true)
    }

    /// Before the next repo: settle, then wait out a throttle pause.
    fn ready(&mut self, host: &AdoHost, budget: &mut Budget) -> Result<bool, String> {
        if !self.settle(host, budget)? {
            return Ok(false);
        }
        while let Some(d) = host.perm_paused_for() {
            if !self.wait(d) {
                return Ok(false);
            }
        }
        Ok(true)
    }
}

/// The ADO permission round (module docs). Its REST calls are charged to
/// `budget` (the reconciler's, so git and REST share one TSTU pool), and a
/// throttle signal pauses the round instead of letting it keep calling.
///
/// `stop` is the daemon's shutdown flag. It is checked before every repo
/// and in every wait (so a throttle pause of up to a minute no longer
/// delays shutdown). A stopped round is a cut-short round: the repos it
/// did not evaluate count as `failed`, the snapshots it did evaluate are
/// committed, and the sweep is not finished, so unevaluated repos keep
/// their previous grants (neither cleared nor widened). It cannot cancel a
/// REST call already in flight; that is bounded by the HTTP client's own
/// timeout.
pub fn round(
    store: &mut Store,
    hs: &HostSync,
    host: &AdoHost,
    repo_due: bool,
    budget: &mut Budget,
    stop: &AtomicBool,
) -> Result<()> {
    if !repo_due {
        return Ok(());
    }
    // R124 B1: every linked account, enrolled ones included, read each
    // round. A link that is not a storage key is skipped alone (it stays
    // "not yet probed"), so one bad store row cannot empty everyone's set.
    let mut links = Vec::new();
    for a in crate::engine::round_accounts(store, hs, UnixMillis::now())? {
        if valid_link(&a) {
            links.push(a);
        } else {
            warn(
                hs,
                "linked_account_invalid",
                &[("account", Value::from(a.as_str()))],
            );
        }
    }
    if let Err(e) = host.set_links(&links) {
        warn(
            hs,
            "ado_links_invalid",
            &[("error", Value::from(e.to_string()))],
        );
        host.set_links(&[]).expect("empty links");
        links.clear();
    }
    host.begin_perm_sweep();
    let started = UnixMillis::now();
    let unsyncable = host.unsyncable();
    let mut repos: Vec<_> = store
        .repos_for_host(hs.id())?
        .into_iter()
        .filter(|r| r.state != RepoState::Gone)
        .collect();
    // Oldest evaluation first, so a round cut short by throttling does
    // not starve the same tail every time.
    let mut last = BTreeMap::new();
    for r in &repos {
        let t = store
            .current_snapshot(&SnapshotScope::Repo {
                repo: r.key.clone(),
            })?
            .map_or(i64::MIN, |s| s.as_of.0);
        last.insert(r.key.clone(), t);
    }
    repos.sort_by_key(|r| (last[&r.key], r.key.clone()));
    let mut snaps = Vec::with_capacity(repos.len());
    let mut back = Vec::new();
    let mut failed = 0usize;
    // Coverage unknown (R52 part 2): stopped, refused or throttled before
    // every repo was attempted, or the credential failed.
    let mut unknown = false;
    let mut pacer = Pacer {
        charged: host.perm_calls_issued(),
        waited: Duration::ZERO,
        stop,
    };
    absorb(host, budget);
    let mut i = 0usize;
    let (mut tries, mut attempts) = (0u32, 0u32);
    while i < repos.len() {
        let r = &repos[i];
        if stop.load(Ordering::SeqCst) {
            stopped(hs, repos.len() - i, &mut failed);
            unknown = true;
            break;
        }
        let ready = match pacer.ready(host, budget) {
            Ok(v) => v,
            Err(e) => {
                let left = repos.len() - i;
                failed += left;
                unknown = true;
                warn(
                    hs,
                    "perm_round_budget_refused",
                    &[("left", Value::from(left)), ("error", Value::from(e))],
                );
                break;
            }
        };
        if !ready && stop.load(Ordering::SeqCst) {
            stopped(hs, repos.len() - i, &mut failed);
            unknown = true;
            break;
        }
        if !ready {
            let left = repos.len() - i;
            failed += left;
            unknown = true;
            warn(
                hs,
                "perm_round_throttled",
                &[
                    ("left", Value::from(left)),
                    ("waited_s", Value::from(pacer.waited.as_secs())),
                ],
            );
            break;
        }
        i += 1;
        if unsyncable.contains(r.key.repo.as_str()) {
            if r.state != RepoState::Unsynced {
                store.set_repo_state(
                    &r.key,
                    RepoState::Unsynced,
                    "project or repo name cannot be put in a git URL safely",
                    UnixMillis::now(),
                )?;
            }
            continue;
        }
        let blocked = host.perm_blocked_count();
        attempts += 1;
        match block_on(host.sync_perms_repo(&hs.identity, &r.key.repo)) {
            Err(e) if e.class() == ErrorClass::Throttled => {
                absorb(host, budget);
                if host.perm_blocked_count() > blocked {
                    tries += 1;
                }
                if tries < PERM_THROTTLE_TRIES && attempts < PERM_ATTEMPTS_MAX {
                    i -= 1; // the same repo, after the pause
                    continue;
                }
                // The host keeps blocking: stop calling it this round.
                let left = repos.len() - (i - 1);
                failed += left;
                unknown = true;
                warn(
                    hs,
                    "perm_round_throttled",
                    &[
                        ("repo", Value::from(r.repo_id.as_str())),
                        ("left", Value::from(left)),
                    ],
                );
                break;
            }
            Ok(s) => {
                if r.state == RepoState::Unsynced {
                    back.push(r.key.clone());
                }
                snaps.push(s);
            }
            Err(e) if e.class() == ErrorClass::PermsUnreadable => {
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
                failed += 1;
                unknown |= crate::engine::coverage_unknown(&e);
                warn(
                    hs,
                    "perm_repo_failed",
                    &[
                        ("repo", Value::from(r.repo_id.as_str())),
                        ("error", Value::from(e.to_string())),
                    ],
                );
            }
        }
        (tries, attempts) = (0, 0);
    }
    if let Err(e) = pacer.settle(host, budget) {
        warn(
            hs,
            "perm_round_budget_refused",
            &[("left", Value::from(0)), ("error", Value::from(e))],
        );
    }
    absorb(host, budget);
    crate::engine::commit_repo_sweep(
        store,
        hs,
        &snaps,
        started,
        crate::engine::Coverage {
            known: !unknown,
            failed,
        },
    )?;
    for k in back {
        store.set_repo_state(
            &k,
            RepoState::Active,
            "permissions readable again",
            UnixMillis::now(),
        )?;
    }
    if !unknown && failed == 0 {
        probed(store, hs, &links, started)?;
    }
    if host.eval_disagreements() > 0 {
        warn(
            hs,
            "ado_eval_disagree",
            &[("total", Value::from(host.eval_disagreements()))],
        );
    }
    Ok(())
}

/// R124 B1: after a round that evaluated every repo with `links` set, each
/// of those accounts gets a complete, empty user snapshot dated at the
/// round's start (committed by the perms identity outside the guard: it
/// observes the round, not the host). ADO has no user-centric source: an
/// account's access is the repo sweep's, so this is what lets the view
/// stop reporting it "not yet probed" (Bitbucket Cloud's R78 rule). A link
/// added after the round started, or a round cut short, gets none, and the
/// principal keeps the disclosure until a full round has evaluated it. A
/// link the adapter could not resolve is disclosed on every repo snapshot
/// (`ado_link_unresolved`, host-level lossy).
fn probed(store: &mut Store, hs: &HostSync, links: &[String], started: UnixMillis) -> Result<()> {
    let a = assess(&GuardConfig::default(), &SweepObservation::default());
    let now = UnixMillis::now();
    for acct in links {
        let scope = SnapshotScope::User {
            account: HostAccount {
                host: hs.id().clone(),
                account: acct.clone(),
            },
        };
        let cur = store.current_snapshot(&scope)?;
        if !store.suspensions_owned_by(&scope)?.is_empty() {
            continue;
        }
        let snap = PermSnapshot {
            as_of: cur.as_ref().map_or(started, |c| {
                started.max(UnixMillis(c.as_of.0.saturating_add(1)))
            }),
            scope,
            granularity: Granularity::Repo,
            grants: Vec::new(),
            visibility: None,
            complete: true,
            lossy: Vec::new(),
            identity: hs.identity.id.clone(),
        };
        store.commit_perm_snapshot(&snap, &a, None, now)?;
    }
    if !links.is_empty() {
        crate::engine::info(
            hs,
            "ado_links_probed",
            &[("users", Value::from(links.len()))],
        );
    }
    Ok(())
}

/// The round was cut short by the shutdown flag: `left` repos were not
/// evaluated.
fn stopped(hs: &HostSync, left: usize, failed: &mut usize) {
    *failed += left;
    warn(hs, "perm_round_stopped", &[("left", Value::from(left))]);
}

fn project_segment(repo_id: &str) -> Option<&str> {
    repo_id.split('/').nth(1)
}

/// Before inventory: each stored ADO repo's project segment.
pub fn project_segments(store: &Store, hs: &HostSync) -> Result<BTreeMap<RepoKey, String>> {
    if !is_ado_sync(hs) {
        return Ok(BTreeMap::new());
    }
    Ok(store
        .repos_for_host(hs.id())?
        .into_iter()
        .filter(|r| r.state != RepoState::Gone)
        .filter_map(|r| Some((r.key.clone(), project_segment(&r.repo_id)?.to_string())))
        .collect())
}

fn is_ado_sync(hs: &HostSync) -> bool {
    matches!(hs.adapter, crate::sync::Adapter::Ado(_))
}

/// After inventory: deny every repo whose project changed (module docs).
pub fn reset_moved(
    store: &mut Store,
    hs: &HostSync,
    before: &BTreeMap<RepoKey, String>,
) -> Result<usize> {
    if before.is_empty() {
        return Ok(0);
    }
    let moved: Vec<RepoKey> = store
        .repos_for_host(hs.id())?
        .into_iter()
        .filter(|r| {
            before
                .get(&r.key)
                .is_some_and(|p| project_segment(&r.repo_id) != Some(p.as_str()))
        })
        .map(|r| r.key)
        .collect();
    let a = assess(
        &GuardConfig::default(),
        &SweepObservation {
            covered: moved.len() as u64,
            ..Default::default()
        },
    );
    let now = UnixMillis::now();
    for k in &moved {
        store.commit_perm_snapshot(
            &PermSnapshot {
                scope: SnapshotScope::Repo { repo: k.clone() },
                as_of: now,
                granularity: Granularity::Repo,
                grants: Vec::new(),
                visibility: None,
                complete: false,
                lossy: vec![LossReason::Other(LOSS_PROJECT_CHANGED.into())],
                identity: IdentityId(IDENTITY.into()),
            },
            &a,
            None,
            now,
        )?;
        warn(
            hs,
            "ado_project_changed",
            &[("repo", Value::from(k.repo.as_str()))],
        );
    }
    Ok(moved.len())
}

/// Whether a host config is an ADO host (for the shared allowlists).
pub fn is_ado_config(h: &HostConfig) -> bool {
    is_ado(h)
}

#[cfg(test)]
mod tests {
    use std::cell::{Cell, RefCell};
    use std::sync::Arc;

    use super::*;

    thread_local! {
        /// What [`Pacer::wait`] has slept, on no real clock.
        static SLEPT: Cell<Duration> = const { Cell::new(Duration::ZERO) };
        /// The flag to set once that much has been slept.
        static STOP_AT: RefCell<Option<(Duration, Arc<AtomicBool>)>> =
            const { RefCell::new(None) };
    }

    /// Stands in for the sleep of one slice. The stop comes while the
    /// slice that reaches its time is being slept.
    pub(super) fn pause(d: Duration) {
        SLEPT.set(SLEPT.get() + d);
        STOP_AT.with_borrow(|s| {
            if let Some((at, stop)) = s
                && SLEPT.get() >= *at
            {
                stop.store(true, Ordering::SeqCst);
            }
        });
    }

    /// A stop ends a wait within a tenth of a second of the wait's own
    /// time, whenever it comes; without one the whole wait is slept.
    #[test]
    fn a_stop_ends_the_wait_within_a_tenth_of_a_second() {
        let wait = |stop_ms: Option<u64>| {
            let stop = Arc::new(AtomicBool::new(false));
            SLEPT.set(Duration::ZERO);
            STOP_AT.set(stop_ms.map(|ms| (Duration::from_millis(ms), stop.clone())));
            let mut pacer = Pacer {
                charged: 0,
                waited: Duration::ZERO,
                stop: &stop,
            };
            let done = pacer.wait(Duration::from_secs(60));
            assert_eq!(pacer.waited, SLEPT.get());
            (done, SLEPT.get())
        };
        for ms in [1, 100, 300, 1_250, 30_010, 59_890] {
            let (done, slept) = wait(Some(ms));
            assert!(!done, "stopped at {ms} ms");
            let late = slept - Duration::from_millis(ms);
            assert!(
                late <= Duration::from_millis(100),
                "slept {late:?} past a stop at {ms} ms"
            );
        }
        assert_eq!(wait(None), (true, Duration::from_secs(60)));
    }

    #[test]
    fn base_urls() {
        assert_eq!(
            services_org("https://dev.azure.com/contoso-eng").as_deref(),
            Some("contoso-eng")
        );
        assert_eq!(
            services_org("https://dev.azure.com/contoso-eng/").as_deref(),
            Some("contoso-eng")
        );
        assert!(services_org("https://dev.azure.com/a/b").is_none());
        assert!(services_org("https://evil.example.test/contoso").is_none());
        assert_eq!(
            server_parts("https://ado.example.test/tfs/DefaultCollection"),
            Some((
                "https://ado.example.test".into(),
                "/tfs/DefaultCollection".into()
            ))
        );
        assert!(server_parts("http://ado.example.test/tfs/DefaultCollection").is_none());
        assert!(server_parts("https://ado.example.test/tfs/../x").is_none());
        assert!(valid_link("00000000-0000-0000-0003-000000000001"));
        assert!(!valid_link("00000000-0000-0000-0003-00000000000A"));
        assert!(!valid_link("alice"));
    }
}
