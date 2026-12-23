//! The sync role (design `e2e.md` §2.3, §3.1, §4.6).
//!
//! One loop per host: inventory into the store, the scheduler →
//! reconciler → commit cycle of `lanternfish_scm::driver`, the outbox
//! drained into the [`Wake`] sinks (wake-ups only, E2), and a permission
//! round:
//!
//! - **plain git** has no inventory or permission API: the inventory is
//!   the config's `[[host.repo]]`, and each sweep commits one empty (or
//!   `Anonymous`, for a public repo) complete repo snapshot per repo. That
//!   is what moves a repo out of `pending` (S1); its readers come only from
//!   the config's explicit grants.
//! - **Gitea / Forgejo and Gerrit** list their repos through the adapter
//!   and run the permission engine of [`crate::engine`]: repo sweeps,
//!   user-centric sync for linked principals, Gerrit structures.
//! - **GitLab** ([`crate::gitlab`]) lists through the adapter too; after
//!   each successful listing its disabled repositories are closed
//!   (`gitlab::after_inventory`), and its reconciler gets open-MR sources.
//! - **GitHub** ([`crate::github`]) lists through the adapter too; it
//!   tracks transfers (`github::seed`, `github::moves`), refreshes its
//!   installation tokens before every tick (`run_tick`), and its
//!   reconciler gets open-PR sources and a git-location check.
//!
//! Git runs through `lanternfish_scm`'s hardened helpers only. The
//! [`GitOptions`] are built in one place ([`git_options`]); `file://` is
//! never allowed there (tests pass their own options in-process). A host's
//! `ca_file` is the only CA its git and REST calls trust.

use std::collections::BTreeSet;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use anyhow::{Context, Result, bail};
use lanternfish_scm::advertise::{AdvertCaps, GitAdvertiser};
use lanternfish_scm::caps::HostKind;
use lanternfish_scm::cost::{Bucket, BucketKind, BucketMemo, Budget, LimitSource, TierShares};
use lanternfish_scm::cred::IdentityRole;
use lanternfish_scm::driver::{SyncLoop, TickReport};
use lanternfish_scm::error::BucketId;
use lanternfish_scm::fetch::{FetcherConfig, HardenedFetcher};
use lanternfish_scm::gitx::{GitCred, GitOptions};
use lanternfish_scm::guard::{GuardConfig, SweepObservation, assess};
use lanternfish_scm::host::{CodeHost, Identity};
use lanternfish_scm::hosts::ado::AdoHost;
use lanternfish_scm::hosts::bbcloud::{
    BbcConfig, BbcCred, BbcHost, BbcIdentity, BbcRole, OAuthGrant,
};
use lanternfish_scm::hosts::gerrit::{GerritConfig, GerritHost, GerritIdentity, MirrorRefs};
use lanternfish_scm::hosts::gitea::{GiteaConfig, GiteaHost, GiteaIdentity};
use lanternfish_scm::hosts::plain_git::{self, PlainGitHost, PlainGitRepo};
use lanternfish_scm::http::{Transport, UreqTransport};
use lanternfish_scm::model::{
    AclUnit, Grant, Granularity, HostId, IdentityId, PermSnapshot, SnapshotScope, Subject,
    UnixMillis, Visibility,
};
use lanternfish_scm::policy::PolicySet;
use lanternfish_scm::reconcile::{GitLocation, PrSources, ReconcileConfig, Reconciler};
use lanternfish_scm::schedule::{ScheduleConfig, Scheduler};
use lanternfish_scm::store::{RepoState, Sinks, Store};
use serde_json::Value;

use crate::config::{
    BBC_ACCESS_TOKEN, BbcHostConfig, Config, HostConfig, LogLevel, RepoVisibilityConfig,
    SyncConfig, SyncIdentity,
};
use crate::indexer::Wake;
use crate::log;

/// The sync identity name recorded on plain-git snapshots and sweeps.
pub const IDENTITY: &str = "sync";
/// Bitbucket Cloud: the separate inventory identity's name.
pub const BBC_INVENTORY: &str = "inventory";
/// Bitbucket Cloud: the webhook identity's name.
pub const BBC_HOOKS: &str = "hooks";

/// The git options of one host: hardened, https only (`git://` when the
/// host sets `allow_insecure_git_protocol`, TM-G11), with a private scratch
/// directory under `data_dir/tmp`.
pub fn git_options(cfg: &Config, h: &HostConfig) -> GitOptions {
    let mut o = GitOptions::new(cfg.data_dir.join("tmp").join("git"));
    o.allow_git_protocol = h.allow_insecure_git_protocol;
    o
}

/// The adapter of one host.
#[derive(Debug)]
pub enum Adapter {
    Plain(PlainGitHost),
    Gitea(GiteaHost),
    /// Gerrit keeps its listing, structures and probe cache in memory:
    /// inventory, `apply_structure` and user probes share this one host.
    Gerrit {
        host: Arc<GerritHost>,
        refs: Arc<MirrorRefs>,
    },
    /// Azure DevOps Services or Server ([`crate::ado`]).
    Ado(Box<AdoHost>),
    /// Bitbucket Cloud: the adapter keeps the workspace uuids, repo
    /// locations and visibility of the last listing in memory, which the
    /// permission sweep reads (SCM design §21.4).
    Bbc(Box<crate::bbc::BbcSync>),
    /// GitHub.com or GitHub Enterprise Server ([`crate::github`]): the
    /// adapter plus the daemon's round state (rotation, targeted repos).
    GitHub(Box<crate::github::GhSync>),
    /// GitLab ([`crate::gitlab`]): the adapter with the time of this
    /// process's last successful listing, which the user round reads.
    GitLab(Box<crate::gitlab::GitLabSync>),
}

/// Everything one host's loop needs, owned.
#[derive(Debug)]
pub struct HostSync {
    pub adapter: Adapter,
    pub policy: PolicySet,
    pub identity: Identity,
    pub advertiser: GitAdvertiser,
    pub fetcher: HardenedFetcher,
    pub schedule: ScheduleConfig,
    pub reconcile: ReconcileConfig,
    /// The sync identity's git credential (never in a URL, S7).
    pub cred: GitCred,
    /// The stable account ids principals are linked to on this host (the
    /// user-centric sync covers exactly these).
    pub links: Vec<String>,
    pub mirrors_root: std::path::PathBuf,
    /// How often user-centric sync runs (`perms.user_sync_interval_s`).
    pub user_sync_every: Duration,
    /// Reconciles per tick ([`TICK_MAX`]; tests lower it).
    pub tick_max: usize,
    /// Calls metered between writes of the budget's spent figures
    /// ([`SPENT_SAVE_CALLS`]; tests lower it to see every save point).
    pub spent_save_calls: f64,
    /// The longest throttle the host can impose: `MAX_THROTTLE` (1 h) or a
    /// quarter of the host's `max_staleness`, whichever is shorter (M2).
    pub max_throttle: Duration,
    /// R83: repos a complete listing confirmed at their git URL, for the
    /// reconciler's gate before the advertisement (§3.1). Kept across
    /// `run_host` calls, in memory only.
    pub confirmations: crate::confirm::ListingConfirmations,
}

/// Reconciles per tick of a host loop **[T]**.
pub const TICK_MAX: usize = 64;

/// REST timeout and body cap of the adapters **[T]**.
const REST_TIMEOUT: Duration = Duration::from_secs(30);
const REST_MAX_BODY: u64 = 16 << 20;

impl HostSync {
    /// A plain-git host from its config, with `git` options.
    pub fn plain(cfg: &Config, h: &HostConfig, git: GitOptions) -> Result<Self> {
        let id = HostId::new(h.id.clone()).map_err(|e| anyhow::anyhow!("host {}: {e}", h.id))?;
        let repos = h
            .repos
            .iter()
            .map(|r| PlainGitRepo {
                repo_id: format!("{}/{}", h.display_prefix(), r.path),
                url: r.url.clone(),
                default_branch: r.default_branch.clone(),
                visibility: match r.visibility {
                    RepoVisibilityConfig::Private => Visibility::Private,
                    RepoVisibilityConfig::Public => Visibility::Public,
                },
            })
            .collect();
        let host = PlainGitHost::new(id.clone(), repos, git.clone())
            .map_err(|e| anyhow::anyhow!("host {}: {e}", h.id))?;
        Self::assemble(cfg, h, git, Adapter::Plain(host), GitCred::none())
    }

    /// Any supported host from its config. API hosts get the host's
    /// `ca_file` on git and REST.
    pub fn from_config(cfg: &Config, h: &HostConfig) -> Result<Self> {
        let kind = h
            .host_kind()
            .with_context(|| format!("host {}: kind {:?}", h.id, h.kind))?;
        if kind == HostKind::PlainGit {
            return Self::plain(cfg, h, git_options(cfg, h));
        }
        HostId::new(h.id.clone()).map_err(|e| anyhow::anyhow!("host {}: {e}", h.id))?;
        let mut git = git_options(cfg, h);
        git.ca_file = h.ca_file.clone();
        if matches!(kind, HostKind::AdoServices | HostKind::AdoServer) {
            let (host, cred) = crate::ado::build(h, &git)?;
            return Self::assemble(cfg, h, git, Adapter::Ado(Box::new(host)), cred);
        }
        let transport = rest_transport(h)?;
        if kind == HostKind::Bbc {
            return Self::bbc(cfg, h, transport, git);
        }
        if kind == HostKind::GitHub {
            return Self::github(cfg, h, transport, git, None);
        }
        if kind == HostKind::GitLab {
            return Self::gitlab(cfg, h, transport, git);
        }
        Self::rest(cfg, h, transport, git)
    }

    /// A Gitea, Forgejo or Gerrit host over `transport` (the REST origin)
    /// with `git` options; tests pass a scripted transport.
    pub fn rest(
        cfg: &Config,
        h: &HostConfig,
        transport: Arc<dyn Transport>,
        git: GitOptions,
    ) -> Result<Self> {
        let kind = h
            .host_kind()
            .with_context(|| format!("host {}: kind {:?}", h.id, h.kind))?;
        let id = HostId::new(h.id.clone()).map_err(|e| anyhow::anyhow!("host {}: {e}", h.id))?;
        let si = h
            .sync_identity
            .as_ref()
            .with_context(|| format!("host {}: sync_identity is required", h.id))?;
        let iid = IdentityId(IDENTITY.into());
        let sweep = Duration::from_secs(cfg.perms.repo_sweep_interval_s.max(1));
        let user = Duration::from_secs(cfg.perms.user_sync_interval_s.max(1));
        let (adapter, cred) = match kind {
            HostKind::Gitea | HostKind::Forgejo => {
                let host = gitea_host(cfg, h, transport)?;
                let cred = host
                    .git_cred(&IdentityId(IDENTITY.into()))
                    .map_err(|e| anyhow::anyhow!("host {}: {e}", h.id))?;
                (Adapter::Gitea(host), cred)
            }
            HostKind::Gerrit => {
                let refs = Arc::new(MirrorRefs::new(git.clone()));
                let host = GerritHost::new(
                    id,
                    transport,
                    [(
                        iid.clone(),
                        GerritIdentity {
                            secret: si.secret.clone(),
                            role: IdentityRole::Sync,
                            username: si.username.clone().unwrap_or_default(),
                        },
                    )]
                    .into(),
                    GerritConfig {
                        // Group membership changes move no config revision,
                        // so a cached probe answer would outlive a
                        // revocation: every user round probes again **[T]**.
                        probe_ttl: (user / 2).max(Duration::from_secs(1)),
                        access_ttl: sweep,
                        ..GerritConfig::default()
                    },
                    refs.clone(),
                )
                .map_err(|e| anyhow::anyhow!("host {}: {e}", h.id))?;
                let cred = host
                    .git_cred(&iid)
                    .map_err(|e| anyhow::anyhow!("host {}: {e}", h.id))?;
                (
                    Adapter::Gerrit {
                        host: Arc::new(host),
                        refs,
                    },
                    cred,
                )
            }
            other => bail!(
                "host {}: kind {other:?} is not available in this build",
                h.id
            ),
        };
        Self::assemble(cfg, h, git, adapter, cred)
    }

    /// A Bitbucket Cloud host over `transport` (the REST origin) with `git`
    /// options (SCM design §21.2). Identities: `sync` is the perms API
    /// token (and the inventory one unless `bbc.inventory_identity` is
    /// set, then `inventory`), `hooks`, and `user:<uuid>` per delegated
    /// token. The loop's identity is the inventory one.
    pub fn bbc(
        cfg: &Config,
        h: &HostConfig,
        transport: Arc<dyn Transport>,
        git: GitOptions,
    ) -> Result<Self> {
        let id = HostId::new(h.id.clone()).map_err(|e| anyhow::anyhow!("host {}: {e}", h.id))?;
        let b: &BbcHostConfig = h
            .bbc
            .as_ref()
            .with_context(|| format!("host {}: [host.bbc] is required", h.id))?;
        let si = h
            .sync_identity
            .as_ref()
            .with_context(|| format!("host {}: sync_identity is required", h.id))?;
        // The sync identities checked at start and daily (R78, S1).
        let mut checks = Vec::new();
        let mut check = |role: &'static str, iid: &str, s: &SyncIdentity| -> Result<()> {
            checks.push(crate::bbc::CredCheck {
                role,
                record: lanternfish_scm::cred::CredentialRecord {
                    id: IdentityId(iid.into()),
                    host: id.clone(),
                    role: lanternfish_scm::cred::IdentityRole::Sync,
                    principal: None,
                    kind: if s.cred_kind == BBC_ACCESS_TOKEN {
                        lanternfish_scm::cred::CredKind::GroupOrProjectToken
                    } else {
                        lanternfish_scm::cred::CredKind::ApiToken
                    },
                    secret: s.secret.clone(),
                    scopes: Vec::new(),
                    expires_at: s
                        .expires_at_ms()
                        .with_context(|| format!("host {}: {role} identity", h.id))?,
                },
            });
            Ok(())
        };
        check("perms", IDENTITY, si)?;
        if let Some(i) = &b.inventory_identity {
            check("inventory", BBC_INVENTORY, i)?;
        }
        if let Some(i) = &b.hooks_identity {
            check("hooks", BBC_HOOKS, i)?;
        }
        let host = bbc_host(h, transport)?;
        let inv = host
            .identity_for(BbcRole::Inventory)
            .with_context(|| format!("host {}: no inventory identity", h.id))?;
        let cred = host
            .git_cred(&inv.id)
            .map_err(|e| anyhow::anyhow!("host {}: {e}", h.id))?;
        let mut hs = Self::assemble(
            cfg,
            h,
            git,
            Adapter::Bbc(Box::new({
                let mut b = crate::bbc::BbcSync::new(
                    host,
                    Duration::from_secs(cfg.perms.repo_sweep_interval_s),
                    ReconcileConfig::default().throttle_default,
                    checks,
                );
                b.max_staleness = Duration::from_secs(cfg.max_staleness_s(&h.id));
                b
            })),
            cred,
        )?;
        hs.identity = inv;
        Ok(hs)
    }

    /// A GitHub host over `transport` (the REST origin) with `git` options
    /// (design `scm-github.md` §12.3). The static git credential is empty:
    /// the adapter answers a per-repo, expiring one (`git_cred_for`).
    /// `clock` replaces the adapter's clock (tests).
    pub fn github(
        cfg: &Config,
        h: &HostConfig,
        transport: Arc<dyn Transport>,
        git: GitOptions,
        clock: Option<lanternfish_scm::hosts::github::Clock>,
    ) -> Result<Self> {
        let g = crate::github::build(cfg, h, transport, clock)?;
        Self::assemble(cfg, h, git, Adapter::GitHub(Box::new(g)), GitCred::none())
    }

    /// A GitLab host over `transport` (the bare origin) with `git` options
    /// (GL§12.3).
    pub fn gitlab(
        cfg: &Config,
        h: &HostConfig,
        transport: Arc<dyn Transport>,
        git: GitOptions,
    ) -> Result<Self> {
        let (host, cred) = crate::gitlab::build(h, transport)?;
        let s = crate::gitlab::GitLabSync::new(host, cfg, h);
        Self::assemble(cfg, h, git, Adapter::GitLab(Box::new(s)), cred)
    }

    /// An Azure DevOps host from a built adapter and its git credential,
    /// with `git` options; tests pass a scripted adapter.
    pub fn ado(
        cfg: &Config,
        h: &HostConfig,
        host: AdoHost,
        cred: GitCred,
        git: GitOptions,
    ) -> Result<Self> {
        Self::assemble(cfg, h, git, Adapter::Ado(Box::new(host)), cred)
    }

    fn assemble(
        cfg: &Config,
        h: &HostConfig,
        git: GitOptions,
        adapter: Adapter,
        cred: GitCred,
    ) -> Result<Self> {
        let id = HostId::new(h.id.clone()).map_err(|e| anyhow::anyhow!("host {}: {e}", h.id))?;
        let mut fcfg = FetcherConfig::new(cfg.mirrors_root(), git.clone());
        fcfg.stale_lock_age = Duration::from_secs(cfg.sync.stale_lock_age_s);
        fcfg.fsck = h.fsck_policy(&cfg.sync)?;
        // R53: a mirror that could not be switched to reftable is held; the
        // operator log says which step failed and why (git's error,
        // scrubbed of ref names; the mirror is named by its hash path).
        let host_id = h.id.clone();
        fcfg.on_ref_format_failure = Some(lanternfish_scm::fetch::RefFormatLog(Arc::new(
            move |dir: &Path, step: &str, error: &str| {
                log::event(
                    LogLevel::Warn,
                    "sync",
                    "mirror_ref_format_failed",
                    &[
                        ("host", serde_json::Value::from(host_id.clone())),
                        ("dir", serde_json::Value::from(dir.display().to_string())),
                        ("step", serde_json::Value::from(step)),
                        ("error", serde_json::Value::from(error)),
                    ],
                );
            },
        )));
        // An optional commit-graph write that failed: the fetch is kept;
        // the operator log says which step failed and why (scrubbed; the
        // mirror is named by its hash path).
        let host_id = h.id.clone();
        fcfg.on_commit_graph_failure = Some(lanternfish_scm::fetch::RefFormatLog(Arc::new(
            move |dir: &Path, step: &str, error: &str| {
                log::event(
                    LogLevel::Warn,
                    "sync",
                    "mirror_commit_graph_failed",
                    &[
                        ("host", serde_json::Value::from(host_id.clone())),
                        ("dir", serde_json::Value::from(dir.display().to_string())),
                        ("step", serde_json::Value::from(step)),
                        ("error", serde_json::Value::from(error)),
                    ],
                );
            },
        )));
        // A killed fetch whose processes took long to end: the run waited for
        // them (the mirror is named by its hash path).
        let host_id = h.id.clone();
        fcfg.on_slow_end = Some(lanternfish_scm::fetch::RefFormatLog(Arc::new(
            move |dir: &Path, step: &str, error: &str| {
                log::event(
                    LogLevel::Warn,
                    "sync",
                    "mirror_git_slow_to_end",
                    &[
                        ("host", serde_json::Value::from(host_id.clone())),
                        ("dir", serde_json::Value::from(dir.display().to_string())),
                        ("step", serde_json::Value::from(step)),
                        ("error", serde_json::Value::from(error)),
                    ],
                );
            },
        )));
        let links = crate::identity::desired_links(cfg, &crate::identity::NoResolver)?
            .into_iter()
            .filter(|l| l.host == id)
            .map(|l| l.account)
            .collect();
        Ok(HostSync {
            adapter,
            policy: h.policy()?,
            identity: Identity {
                id: IdentityId(IDENTITY.into()),
                host: id,
            },
            advertiser: GitAdvertiser {
                opts: git,
                caps: AdvertCaps::default(),
            },
            fetcher: HardenedFetcher::new(fcfg),
            schedule: schedule_config(&cfg.sync),
            reconcile: ReconcileConfig {
                confirm_lag_max: Duration::from_secs(cfg.sync.confirm_lag_max_s),
                ..ReconcileConfig::default()
            },
            cred,
            links,
            mirrors_root: cfg.mirrors_root(),
            user_sync_every: Duration::from_secs(cfg.perms.user_sync_interval_s.max(1)),
            max_throttle: lanternfish_scm::cost::MAX_THROTTLE
                .min(Duration::from_secs(cfg.max_staleness_s(&h.id)) / 4),
            tick_max: TICK_MAX,
            spent_save_calls: SPENT_SAVE_CALLS,
            confirmations: crate::confirm::ListingConfirmations::new(Duration::from_secs(
                cfg.sync.location_max_age_s,
            )),
        })
    }

    pub fn host(&self) -> &dyn CodeHost {
        match &self.adapter {
            Adapter::Plain(h) => h,
            Adapter::Gitea(h) => h,
            Adapter::Gerrit { host, .. } => host.as_ref(),
            Adapter::Ado(h) => h.as_ref(),
            Adapter::Bbc(h) => &h.host,
            Adapter::GitHub(g) => &g.host,
            Adapter::GitLab(s) => &s.host,
        }
    }

    pub fn id(&self) -> &HostId {
        self.host().id()
    }

    pub fn plain_host(&self) -> Result<&PlainGitHost> {
        match &self.adapter {
            Adapter::Plain(h) => Ok(h),
            _ => bail!("host {}: not a plain-git host", self.id()),
        }
    }

    /// The host's budget: generous configured token buckets for plain git
    /// and Gitea **[T]**, the adapter's own buckets for Gerrit.
    pub fn budget(&self) -> Result<Budget> {
        match &self.adapter {
            Adapter::Plain(_) => plain_budget(),
            Adapter::Gitea(_) => generous_budget(&[
                lanternfish_scm::hosts::gitea::BUCKET,
                lanternfish_scm::hosts::gitea::GIT_BUCKET,
            ]),
            Adapter::Gerrit { host, .. } => {
                Budget::new(host.default_buckets(), TierShares::default(), 0.0)
                    .map_err(|e| anyhow::anyhow!("budget: {e}"))
            }
            Adapter::Ado(h) => Budget::new(h.default_buckets(), TierShares::default(), 0.0)
                .map_err(|e| anyhow::anyhow!("budget: {e}")),
            // R112: a 429 names no reset, so the low tiers wait after one
            // until metered use is below half (§21.7).
            Adapter::Bbc(h) => Budget::new(h.default_buckets(), TierShares::default(), 0.0)
                .map(Budget::with_throttle_hold)
                .map_err(|e| anyhow::anyhow!("budget: {e}")),
            Adapter::GitHub(g) => Budget::new(g.host.default_buckets(), TierShares::default(), 0.0)
                .map_err(|e| anyhow::anyhow!("budget: {e}")),
            Adapter::GitLab(s) => Budget::new(s.host.default_buckets(), TierShares::default(), 0.0)
                .map_err(|e| anyhow::anyhow!("budget: {e}")),
        }
    }
}
/// The REST transport of an API host: ureq on its bare origin, with the
/// host's `ca_file` when set. No redirects, no proxy, a bounded body
/// (`lanternfish_scm::http`).
pub fn rest_transport(h: &HostConfig) -> Result<Arc<dyn Transport>> {
    Ok(Arc::new(
        match &h.ca_file {
            Some(ca) => {
                let pem = crate::config::read_public_file(&format!("host {}: ca_file", h.id), ca)?;
                UreqTransport::with_ca(&h.base_url, REST_TIMEOUT, REST_MAX_BODY, &pem)
            }
            None => UreqTransport::new(&h.base_url, REST_TIMEOUT, REST_MAX_BODY),
        }
        .map_err(|e| anyhow::anyhow!("host {}: transport: {e}", h.id))?,
    ))
}

/// The Gitea or Forgejo adapter of `h` over `transport`, with the sync
/// identity.
pub fn gitea_host(
    cfg: &Config,
    h: &HostConfig,
    transport: Arc<dyn Transport>,
) -> Result<GiteaHost> {
    let kind = h
        .host_kind()
        .with_context(|| format!("host {}: kind {:?}", h.id, h.kind))?;
    let id = HostId::new(h.id.clone()).map_err(|e| anyhow::anyhow!("host {}: {e}", h.id))?;
    let si = h
        .sync_identity
        .as_ref()
        .with_context(|| format!("host {}: sync_identity is required", h.id))?;
    let sweep = Duration::from_secs(cfg.perms.repo_sweep_interval_s.max(1));
    GiteaHost::new(
        id,
        kind,
        transport,
        [(
            IdentityId(IDENTITY.into()),
            GiteaIdentity {
                secret: si.secret.clone(),
                scopes: si.scopes.clone(),
            },
        )]
        .into(),
        GiteaConfig {
            anonymous_public: h.anonymous_public.unwrap_or(false),
            // Site admins and the login ↔ id map are read again
            // within half a sweep **[T]**.
            admin_ttl: (sweep / 2).min(Duration::from_secs(300)),
            ..GiteaConfig::default()
        },
    )
    .map_err(|e| anyhow::anyhow!("host {}: {e}", h.id))
}

/// The Bitbucket Cloud adapter of `h` over `transport`, with its
/// identities (SCM design §21.2): `sync` is the perms API token (and the
/// inventory one unless `bbc.inventory_identity` is set, then
/// `inventory`), `hooks`, and `user:<uuid>` per delegated token.
pub fn bbc_host(h: &HostConfig, transport: Arc<dyn Transport>) -> Result<BbcHost> {
    let id = HostId::new(h.id.clone()).map_err(|e| anyhow::anyhow!("host {}: {e}", h.id))?;
    let b: &BbcHostConfig = h
        .bbc
        .as_ref()
        .with_context(|| format!("host {}: [host.bbc] is required", h.id))?;
    let si = h
        .sync_identity
        .as_ref()
        .with_context(|| format!("host {}: sync_identity is required", h.id))?;
    let cred_of = |s: &SyncIdentity| {
        if s.cred_kind == BBC_ACCESS_TOKEN {
            BbcCred::AccessToken
        } else {
            BbcCred::ApiToken
        }
    };
    let ident = |s: &SyncIdentity, role: BbcRole| BbcIdentity {
        secret: s.secret.clone(),
        cred: cred_of(s),
        roles: [role].into(),
        account_uuid: None,
    };
    let mut ids = std::collections::BTreeMap::new();
    ids.insert(IdentityId(IDENTITY.into()), ident(si, BbcRole::Perms));
    if let Some(i) = &b.inventory_identity {
        ids.insert(
            IdentityId(BBC_INVENTORY.into()),
            ident(i, BbcRole::Inventory),
        );
    }
    if let Some(i) = &b.hooks_identity {
        ids.insert(IdentityId(BBC_HOOKS.into()), ident(i, BbcRole::Hooks));
    }
    for u in &b.user_tokens {
        ids.insert(
            IdentityId(format!("user:{}", u.account)),
            BbcIdentity {
                secret: u.secret.clone(),
                cred: BbcCred::OAuth(OAuthGrant::AuthorizationCode),
                roles: [BbcRole::User].into(),
                account_uuid: Some(u.account.clone()),
            },
        );
    }
    let defaults = BbcConfig::default();
    let host = BbcHost::new(
        id,
        transport,
        ids,
        BbcConfig {
            workspaces: b.workspaces.clone(),
            pinned: b.workspace_uuids.clone(),
            git_base: b.git_base.clone().unwrap_or(defaults.git_base.clone()),
            scaled_rest_per_hour: b.scaled_rest_per_hour,
            perms_rest_per_hour: b.perms_rest_per_hour,
            user_calls_per_hour: b
                .user_calls_per_hour
                .unwrap_or(defaults.user_calls_per_hour),
            user_listing_denies: b.user_listing_denies,
            page_len: b.page_len.unwrap_or(defaults.page_len),
            pr_page_len: b
                .page_len
                .unwrap_or(defaults.pr_page_len)
                .min(defaults.pr_page_len),
            ..defaults
        },
    )
    .map_err(|e| anyhow::anyhow!("host {}: {e}", h.id))?;
    Ok(host)
}

/// The scheduler constants with the config's interval bounds.
pub fn schedule_config(s: &SyncConfig) -> ScheduleConfig {
    ScheduleConfig {
        min_interval: Duration::from_secs_f64(s.min_interval_s),
        max_interval: Duration::from_secs_f64(s.max_interval_s),
        ..ScheduleConfig::default()
    }
}

/// The budget of a plain-git host: one generous token bucket on the git
/// transport **[T]** (plain git has no API rate limit to learn).
pub fn plain_budget() -> Result<Budget> {
    generous_budget(&[plain_git::BUCKET])
}

fn generous_budget(buckets: &[&str]) -> Result<Budget> {
    Budget::new(
        buckets
            .iter()
            .map(|b| Bucket {
                id: BucketId((*b).into()),
                kind: BucketKind::TokenBucket {
                    capacity: 1e9,
                    refill_per_s: 1e9,
                },
                source: LimitSource::Configured,
            })
            .collect(),
        TierShares::default(),
        0.0,
    )
    .map_err(|e| anyhow::anyhow!("budget: {e}"))
}

/// Bring the store's inventory of a plain-git host to the config: upsert
/// every configured repo (new ones arrive `pending`, S1) and mark repos
/// that left the config `gone` (purged by the next index run). Returns the
/// keys now configured.
pub fn inventory(
    store: &mut Store,
    hs: &HostSync,
    now: UnixMillis,
) -> Result<Vec<lanternfish_scm::model::RepoKey>> {
    let host = hs.plain_host()?;
    plain_git::sync_inventory(store, host, now)?;
    let want: BTreeSet<_> = host.metas().into_iter().map(|m| m.key).collect();
    for r in store.repos_for_host(hs.id())? {
        if !want.contains(&r.key) && r.state != RepoState::Gone {
            store.set_repo_state(&r.key, RepoState::Gone, "removed from the config", now)?;
        }
    }
    Ok(want.into_iter().collect())
}

/// Bring back every `gone` repo among `keys` (listed or configured
/// again): `active`, its permissions still `pending` from when it went
/// (the next sweep commits a fresh snapshot), so the scheduler fetches it
/// and the index takes it back. Returns how many came back.
pub fn revive(
    store: &mut Store,
    keys: &[lanternfish_scm::model::RepoKey],
    now: UnixMillis,
) -> Result<usize> {
    let mut n = 0;
    for k in keys {
        if store.repo(k)?.is_some_and(|r| r.state == RepoState::Gone) {
            store.set_repo_state(k, RepoState::Active, "listed again", now)?;
            n += 1;
        }
    }
    Ok(n)
}

/// The plain-git permission sweep: one complete repo snapshot per
/// configured repo (no grants for a private repo; `Anonymous` for a public
/// one), inside one recorded sweep. Returns the repos covered.
pub fn plain_perm_sweep(store: &mut Store, hs: &HostSync, now: UnixMillis) -> Result<u64> {
    let metas = hs.plain_host()?.metas();
    let sweep = store.begin_sweep(hs.id(), IDENTITY, "repo", now)?;
    let a = assess(
        &GuardConfig::default(),
        &SweepObservation {
            covered: metas.len() as u64,
            ..Default::default()
        },
    );
    for m in &metas {
        let grants = if m.visibility == Visibility::Public {
            vec![Grant {
                subject: Subject::Anonymous,
                unit: AclUnit::Repo {
                    repo: m.key.clone(),
                },
                level: None,
                evidence_as_of: None,
            }]
        } else {
            Vec::new()
        };
        store.commit_perm_snapshot(
            &PermSnapshot {
                scope: SnapshotScope::Repo {
                    repo: m.key.clone(),
                },
                as_of: now,
                granularity: Granularity::Repo,
                grants,
                visibility: Some(m.visibility),
                complete: true,
                lossy: Vec::new(),
                identity: IdentityId(IDENTITY.into()),
            },
            &a,
            Some(sweep),
            now,
        )?;
    }
    store.finish_sweep(sweep, metas.len() as u64, now)?;
    Ok(metas.len() as u64)
}

/// The clock, once it reads later than `t` (at most a millisecond's
/// wait, unless the clock stepped back).
pub fn strictly_after(t: UnixMillis) -> UnixMillis {
    for _ in 0..1000 {
        let n = UnixMillis::now();
        if n > t {
            return n;
        }
        std::thread::sleep(Duration::from_micros(200));
    }
    // A clock stepped back: stamp it just after (the sweep's evidence is
    // the configuration, read in this process).
    UnixMillis(t.0 + 1)
}

/// How often a host's sync loop records its heartbeat **[T]** (F2). A
/// permission round runs inside one loop pass, so the heartbeat can be as
/// old as the longest round.
pub const HEARTBEAT_EVERY: Duration = Duration::from_secs(30);

/// A host's git location check (R61 B2): before and after each git
/// exchange, the clone URL still serves the repository it was stored for.
/// Every host whose clone URL is built from names (an owner, a path, a
/// project) while its repos are keyed by an id must have one: a rename
/// followed by a new repository under the old name, or a delete and
/// re-create, would otherwise fetch another repository's refs under this
/// repo's grants.
#[derive(Debug)]
pub enum Location<'a> {
    GitHub(&'a crate::github::GhSync),
    GitLab(&'a lanternfish_scm::hosts::gitlab::GitLabHost, &'a Identity),
    Ado(&'a AdoHost, &'a Identity),
    Gitea(&'a GiteaHost, &'a Identity),
    Bbc(
        &'a BbcHost,
        &'a Identity,
        &'a crate::confirm::ListingConfirmations,
    ),
}

impl GitLocation for Location<'_> {
    fn confirm_location(
        &self,
        repo: &lanternfish_scm::model::RepoMeta,
        url: &str,
    ) -> Result<(), lanternfish_scm::error::HostError> {
        match self {
            Location::GitHub(g) => g.confirm_location(repo, url),
            Location::GitLab(h, id) => {
                crate::engine::block_on(h.confirm_git_location(id, repo, url))
            }
            Location::Ado(h, id) => crate::engine::block_on(h.confirm_git_location(id, repo, url)),
            Location::Gitea(h, id) => {
                crate::engine::block_on(h.confirm_git_location(id, repo, url))
            }
            Location::Bbc(h, id, c) => {
                let r = crate::engine::block_on(h.confirm_git_location(id, repo, url));
                // R83 §3.1 (f): any non-`Ok` answer evicts, on every path
                // that asks (G, P, 5a, the early returns, 5c).
                if r.is_err() {
                    c.evict(&repo.key);
                }
                r
            }
        }
    }

    fn confirmed_since(
        &self,
        repo: &lanternfish_scm::model::RepoMeta,
        url: &str,
    ) -> Option<lanternfish_scm::model::UnixMillis> {
        match self {
            Location::Bbc(_, _, c) => c.confirmed_since(&repo.key, url),
            _ => None,
        }
    }

    fn evict(&self, repo: &lanternfish_scm::model::RepoMeta) {
        if let Location::Bbc(_, _, c) = self {
            c.evict(&repo.key);
        }
    }
}

/// R83 §3.1 (g): whether `a`'s complete listing confirms a repo's
/// location, so the gate before the advertisement may be skipped. An
/// adapter joins only once its listing URL is shown to be built by the
/// same function as its check's.
pub fn confirms_by_listing(a: &Adapter) -> bool {
    match a {
        // The listing's clone URL and the check's are built by the same
        // function (`hosts/bbcloud/mod.rs`, `meta()` for both).
        Adapter::Bbc(_) => true,
        Adapter::GitHub(_)
        | Adapter::GitLab(_)
        | Adapter::Ado(_)
        | Adapter::Gitea(_)
        | Adapter::Gerrit { .. }
        | Adapter::Plain(_) => false,
    }
}

/// The location check of `hs`'s adapter. The match is exhaustive on
/// purpose: a new adapter does not compile until its arm decides.
/// Bitbucket Data Center has no `Adapter` yet; when it gets one, its arm is
/// `BbdcHost::confirm_git_location` (fixture-tested in the scm crate).
pub fn location(hs: &HostSync) -> Option<Location<'_>> {
    match &hs.adapter {
        Adapter::GitHub(g) => Some(Location::GitHub(g)),
        Adapter::GitLab(s) => Some(Location::GitLab(&s.host, &hs.identity)),
        Adapter::Ado(h) => Some(Location::Ado(h, &hs.identity)),
        Adapter::Gitea(h) => Some(Location::Gitea(h, &hs.identity)),
        // The loop's identity is the inventory one, which reads repos.
        Adapter::Bbc(h) => Some(Location::Bbc(&h.host, &hs.identity, &hs.confirmations)),
        // Not needed: the repo key is the project name and the clone URL
        // is built from the key (`git_remote` refuses any other), so the
        // URL never names another key's repository. A project deleted and
        // re-created under the same name is the same key: its content is
        // served under that key's grants, so this relies on the permission
        // sync being fresh, not on a location check.
        Adapter::Gerrit { .. } => None,
        // Not needed: the configured URL is the repository's identity.
        Adapter::Plain(_) => None,
        // TODO(R61 B2): Bitbucket Data Center gets its arm
        // (`BbdcHost::confirm_git_location`) with its `Adapter` variant.
        // Its check answers `ResourceGone { confirmed: false }` when
        // another repository holds the id's location; that answer must
        // only fail the attempt (as here, `plan_failure`), never drive a
        // gone or suspend transition: only a complete listing decides those.
    }
}

/// One host's sync loop over its own store connection, until `stop`.
///
/// Each pass: due reconciles (at most 64), then the outbox drained into
/// `wake`. Every round (the sooner of `sweep_every` and the host's user
/// sync interval), the inventory, a reconcile pass, the permission round
/// and `after_inventory` (the config grants, which wait for their repos)
/// run first. A store error ends the loop (the daemon exits; E7 makes the
/// restart safe); host errors are logged and retried next round, or are
/// the scheduler's to retry.
pub fn run_host(
    hs: &HostSync,
    store_path: &Path,
    wake: &Wake,
    stop: &AtomicBool,
    tick: Duration,
    sweep_every: Duration,
    after_inventory: &dyn Fn(&mut Store) -> Result<()>,
) -> Result<()> {
    run_host_observed(
        hs,
        store_path,
        wake,
        stop,
        tick,
        sweep_every,
        RoundHooks {
            first_attempt: &|| {},
            after_inventory,
        },
    )
}

/// Notifications for the cold-index barrier and completed rounds, respectively.
pub struct RoundHooks<'a> {
    pub first_attempt: &'a dyn Fn(),
    pub after_inventory: &'a dyn Fn(&mut Store) -> Result<()>,
}

impl std::fmt::Debug for RoundHooks<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RoundHooks").finish_non_exhaustive()
    }
}

/// Run the normal sync loop with separate first-attempt and completed-round notifications.
pub fn run_host_observed(
    hs: &HostSync,
    store_path: &Path,
    wake: &Wake,
    stop: &AtomicBool,
    tick: Duration,
    sweep_every: Duration,
    hooks: RoundHooks<'_>,
) -> Result<()> {
    let mut first_attempt = Some(hooks.first_attempt);
    let mut store =
        Store::open(store_path).with_context(|| format!("opening {}", store_path.display()))?;
    // GitLab: open-MR sources for `open_pr_sources` policies (GL§6.2).
    let prs = crate::gitlab::pr_sources(hs);
    let location = location(hs);
    let mut lp = SyncLoop {
        reconciler: Reconciler {
            host: hs.host(),
            identity: &hs.identity,
            policy: &hs.policy,
            advertiser: &hs.advertiser,
            fetcher: &hs.fetcher,
            cred: hs.cred.clone(),
            cfg: hs.reconcile,
            hook: None,
            // Open-PR source branches for policies with `open_pr_sources`:
            // GitHub (OD15) or GitLab open-MR sources (GL§6.2). Each
            // answers only for its own adapter, so at most one is `Some`.
            pr_sources: crate::github::pr_sources(hs)
                .or_else(|| prs.as_ref().map(|p| p as &dyn PrSources)),
            // The name-addressed clone URL still serves the repo's id,
            // before and after each git exchange (R61 B2).
            location: location.as_ref().map(|l| l as &dyn GitLocation),
        },
        scheduler: Scheduler::new(hs.schedule, seed(hs.id())),
        // A restart honours the host's throttles and learned limits (F6).
        budget: start_budget(
            hs.budget()?.with_max_throttle(hs.max_throttle),
            &store,
            hs.id(),
            UnixMillis::now(),
        )?,
    };
    let mut saved_budget = SavedBudget {
        every_calls: Some(hs.spent_save_calls),
        ..Default::default()
    };
    let sinks = Sinks {
        refs: wake,
        repos: wake,
        acl: wake,
    };
    let plain = matches!(hs.adapter, Adapter::Plain(_));
    let user_every = if plain {
        sweep_every
    } else {
        hs.user_sync_every
    };
    // R83: a listing confirmation older than `location_max_age_s` is not
    // used, so with listings further apart than that, the later polls of
    // each round check the location before the advertisement again.
    let round = sweep_every.min(user_every);
    if confirms_by_listing(&hs.adapter) && round > hs.confirmations.max_age() {
        log::event(
            LogLevel::Info,
            "sync",
            "location_confirmations_lapse",
            &[
                ("host", serde_json::Value::from(hs.id().as_str())),
                ("round_s", serde_json::Value::from(round.as_secs())),
                (
                    "location_max_age_s",
                    serde_json::Value::from(hs.confirmations.max_age().as_secs()),
                ),
            ],
        );
    }
    let (mut next_sweep, mut next_user) = (UnixMillis(0), UnixMillis(0));
    let mut first = true;
    let mut first_round = true;
    let mut unlisted = BTreeSet::new();
    // Bitbucket Cloud: the adapter learns repo locations from listings;
    // after a restart it starts from the store's (SCM design §21.3).
    crate::engine::bbc_seed(&store, hs)?;
    // R132: every workspace counts as unlisted until the first listing.
    crate::engine::bbc_inventory_startup(&mut store, hs)?;
    // A delegated token configured since the last run: its account's
    // token-less snapshot is no longer evidence (R87 review LOW-1).
    crate::engine::bbc_retract_tokenless(&mut store, hs)?;
    // GitHub: the same, so a transfer made while down is still seen.
    crate::github::seed(&store, hs)?;
    let after = |t: UnixMillis, d: Duration| UnixMillis(t.0.saturating_add(d.as_millis() as i64));
    // After a restart, stagger the first round of API hosts (F6). Plain
    // git has no API to spare, and its start keeps the quick start's retry.
    if !plain {
        let restart = store
            .perm_freshness()
            // R151: fail closed and loudly; the role's exit names the cause.
            .context("reading permission freshness at start")?
            .get(hs.id())
            .is_some_and(|f| f.last_repo_sweep.is_some());
        sleep_unless(
            stop,
            first_round_delay(hs.id(), restart, sweep_every.min(user_every)),
        );
    }
    let mut beat = UnixMillis(i64::MIN);
    // R112 review M1: every exit (a stop, an error) saves the budget
    // without the cadence. `run.rs` holds no budget: this is the save for
    // its sync threads too.
    let res = (|| -> Result<()> {
        while !stop.load(Ordering::SeqCst) {
            let now = UnixMillis::now();
            // The sync role is alive for this host (F2): read by the operator
            // listener of any process on this data_dir. Not on every tick.
            heartbeat_if_due(&mut store, hs.id(), &mut beat, now)?;
            let mut wait_error = None;
            let credential_ready = crate::gitlab::credential_ready(
                hs,
                UnixMillis::now,
                &mut lp.budget,
                stop,
                &mut |budget, delay| {
                    // One host can wait through several hourly windows. Let healthy
                    // hosts index while this host's startup report remains pending.
                    if let Some(notify) = first_attempt.take() {
                        notify();
                    }
                    let now = UnixMillis::now();
                    if let Err(e) =
                        heartbeat_if_due(&mut store, hs.id(), &mut beat, now).and_then(|()| {
                            save_budget(&mut store, hs.id(), budget, &mut saved_budget, now)
                        })
                    {
                        wait_error = Some(e);
                        return false;
                    }
                    sleep_unless(stop, delay);
                    !stop.load(Ordering::SeqCst)
                },
            );
            if let Some(e) = wait_error {
                return Err(e);
            }
            if !credential_ready {
                if let Some(notify) = first_attempt.take() {
                    notify();
                }
                save_budget(
                    &mut store,
                    hs.id(),
                    &mut lp.budget,
                    &mut saved_budget,
                    UnixMillis::now(),
                )?;
                // Retry without advancing inventory, reconciles, permission rounds or startup readiness.
                sleep_unless(stop, Duration::from_secs(60));
                continue;
            }
            // A credential check can span multiple quota windows. Date subsequent
            // inventory and scheduling from the actual start of that work.
            let now = UnixMillis::now();
            if now >= next_sweep || now >= next_user {
                let repo_due = now >= next_sweep;
                let user_due = now >= next_user;
                let moved_from = crate::ado::project_segments(&store, hs)?;
                let keys = if plain {
                    Some(inventory(&mut store, hs, now)?)
                } else {
                    crate::engine::inventory_metered(
                        &mut store,
                        hs,
                        now,
                        &mut unlisted,
                        &mut lp.budget,
                        stop,
                        &mut saved_budget,
                    )?
                };
                save_budget(
                    &mut store,
                    hs.id(),
                    &mut lp.budget,
                    &mut saved_budget,
                    UnixMillis::now(),
                )?;
                crate::ado::reset_moved(&mut store, hs, &moved_from)?;
                // Bitbucket Cloud moves the listing saw: reset before any fetch
                // from the new location (no-op for other hosts).
                crate::engine::bbc_moves(&mut store, hs)?;
                crate::github::moves(&mut store, hs)?;
                if let Some(k) = &keys
                    && revive(&mut store, k, now)? > 0
                {
                    // A revived repo's tips may be unchanged (no ref change
                    // to wake the index): wake it here.
                    wake.signal();
                }
                // GitLab: remember the listing and close disabled repositories
                // before anything is fetched or swept (GL§12.3 step 0; a no-op
                // for other hosts and after a failed listing).
                crate::gitlab::after_inventory(&mut store, hs, now, keys.as_deref())?;
                if first {
                    lp.load(&store, now)?;
                    // The quick start's retry at a start (see
                    // `STARTUP_RETRY_CAP`): plain git only, never-fetched
                    // repositories only, at most the cap. Every other row keeps
                    // its stored backoff.
                    if plain {
                        let retry = startup_retry(lp.scheduler.rows(), now, STARTUP_RETRY_CAP);
                        lp.scheduler.load(retry);
                    }
                    first = false;
                }
                for k in keys.iter().flatten() {
                    lp.scheduler.add_repo(k, now);
                }
                for r in store.repos_for_host(hs.id())? {
                    if r.state == RepoState::Gone {
                        lp.scheduler.forget(&r.key);
                    }
                }
                // Reconcile before the permission round, so the first snapshot
                // (and Gerrit's ref classes) find the repo with its tips. On a
                // first start the index role waits for this round (`run`), so
                // the first round drains every due reconcile (not one capped
                // tick): the sweep below makes every repo visible, and the first
                // generation must hold them all. Later rounds race the index
                // (index lag, not yet disclosed: e2e.md §14).
                if first_round {
                    first_round = false;
                    drain(
                        &mut lp,
                        &mut store,
                        &sinks,
                        hs,
                        stop,
                        tick,
                        &mut saved_budget,
                    )?;
                } else {
                    let report = run_tick(&mut lp, &mut store, &sinks, hs, now, &mut saved_budget)?;
                    log_report(hs.id(), &report);
                    crate::engine::gerrit_new_refs(
                        &mut store,
                        hs,
                        &crate::engine::moved_refs(&report.changes),
                    )?;
                }
                if stop.load(Ordering::SeqCst) {
                    break;
                }
                if plain {
                    // Strictly after this round's inventory: a narrowing it
                    // applied reset the repo at `now`, and a snapshot from the
                    // same millisecond is withheld (F4, perm-freshness).
                    let n = plain_perm_sweep(&mut store, hs, strictly_after(now))?;
                    log::event(
                        LogLevel::Info,
                        "sync",
                        "perm_sweep",
                        &[
                            ("host", Value::from(hs.id().as_str())),
                            ("covered", Value::from(n)),
                        ],
                    );
                } else {
                    let r = crate::engine::perm_round_saving(
                        &mut store,
                        hs,
                        repo_due,
                        user_due,
                        &mut lp.budget,
                        stop,
                        &mut saved_budget,
                    );
                    save_budget(
                        &mut store,
                        hs.id(),
                        &mut lp.budget,
                        &mut saved_budget,
                        UnixMillis::now(),
                    )?;
                    if let Err(error) = r {
                        crate::github::retry_withdrawal(&mut store, hs, stop, error)?;
                        // The original round ended early. Keep its due times so
                        // the remaining accounts and its completion hooks run.
                        continue;
                    }
                }
                (hooks.after_inventory)(&mut store)?;
                if let Some(notify) = first_attempt.take() {
                    notify();
                }
                save_budget(
                    &mut store,
                    hs.id(),
                    &mut lp.budget,
                    &mut saved_budget,
                    UnixMillis::now(),
                )?;
                if repo_due {
                    next_sweep = after(now, sweep_every);
                }
                if user_due {
                    next_user = after(now, user_every);
                }
                continue;
            }
            // R145: an account first linked since the last user round
            // (an IdP claim at first sign-in) and with no delegated token
            // gets its token-less snapshot now, not at the next user round;
            // R150: a returning user's aged one is re-dated.
            crate::engine::bbc_tokenless_top_up(&mut store, hs)?;
            // GitLab: an account linked since the last user round with no
            // user snapshot yet is probed now (a Sudo listing), not at the
            // next user round. It never waits for budget room (an account
            // the budget has no room for is left for a later tick), and an
            // account it reached the host for is tried once per user round.
            crate::gitlab::probe_new_links(&mut store, hs, &mut lp.budget, stop)?;
            let report = run_tick(&mut lp, &mut store, &sinks, hs, now, &mut saved_budget)?;
            log_report(hs.id(), &report);
            save_budget(&mut store, hs.id(), &mut lp.budget, &mut saved_budget, now)?;
            // A new branch or tag on Gerrit needs its ref class before any
            // reader can see it, and any move cleared the repo's tag classes
            // (OD-20): derive them now, not at the next repo sweep.
            crate::engine::gerrit_new_refs(
                &mut store,
                hs,
                &crate::engine::moved_refs(&report.changes),
            )?;
            sleep_unless(stop, tick);
        }
        Ok(())
    })();
    let fin = save_budget_final(
        &mut store,
        hs.id(),
        &mut lp.budget,
        &mut saved_budget,
        UnixMillis::now(),
    );
    match (res, fin) {
        (Err(e), Err(f)) => {
            // The loop's own error is the one to report.
            log::event(
                LogLevel::Warn,
                "sync",
                "budget_save_failed",
                &[
                    ("host", Value::from(hs.id().as_str())),
                    ("error", Value::from(f.to_string())),
                ],
            );
            Err(e)
        }
        (Err(e), Ok(())) => Err(e),
        (Ok(()), fin) => fin,
    }
}

fn heartbeat_if_due(
    store: &mut Store,
    host: &HostId,
    beat: &mut UnixMillis,
    now: UnixMillis,
) -> Result<()> {
    if now.0.saturating_sub(beat.0) >= HEARTBEAT_EVERY.as_millis() as i64 || now < *beat {
        store.sync_heartbeat(host, now)?;
        *beat = now;
    }
    Ok(())
}

/// Header-learned rate limits of a Bitbucket Cloud or GitHub host,
/// applied to the loop's budget (they can only lower a limit, SCM design
/// §21.7, GitHub §8), and a GitLab host's throttles (GL§8).
fn learn_limits(hs: &HostSync, budget: &mut Budget) {
    match &hs.adapter {
        Adapter::Bbc(h) => {
            lanternfish_scm::hosts::bbcloud::apply_limit_signals(budget, &h.drain_limit_signals())
        }
        Adapter::GitHub(g) => lanternfish_scm::hosts::github::apply_limit_signals(
            budget,
            &g.host.drain_limit_signals(),
        ),
        // GitLab: throttles into the budget; header limits drained, not
        // applied.
        Adapter::GitLab(s) => crate::gitlab::absorb(&s.host, budget),
        Adapter::Plain(_) | Adapter::Gitea(_) | Adapter::Gerrit { .. } | Adapter::Ado(_) => {}
    }
}

/// One tick of the loop: every `lp.tick` goes through here (the main loop,
/// the round's own tick and each tick of the first round's [`drain`]), so a
/// GitHub host's installation tokens are refreshed before every one
/// (design `scm-github.md` §5.5, R11), and learned limits are applied
/// after it. The budget is saved after every reconcile, at the cadence
/// (R112 review M1: a tick runs up to `tick_max` of them).
fn run_tick(
    lp: &mut SyncLoop<'_>,
    store: &mut Store,
    sinks: &Sinks<'_>,
    hs: &HostSync,
    now: UnixMillis,
    saved: &mut SavedBudget,
) -> Result<TickReport> {
    crate::github::refresh_tokens(hs);
    let report = lp.tick_with(store, sinks, now, hs.tick_max, &mut |st, b| {
        save_budget(st, hs.id(), b, saved, UnixMillis::now())
    })?;
    learn_limits(hs, &mut lp.budget);
    Ok(report)
}

/// At most this many repositories are retried at once when a daemon
/// starts, although their stored backoff (10-300 s after a failure) has
/// not run out. Only on `plain_git` hosts (the quick start's), and only
/// repositories that have never been fetched successfully (so never
/// served): the case of an operator who fixes the network, or a server,
/// and runs `quickstart.sh up` again at once. The cap bounds what a
/// restart, or a supervisor's crash loop, adds against a host that is
/// down: 16 reconciles per start, through the host's budget like any
/// other; the failure count, and the backoff after the retry, are kept.
/// Every other failing repository waits out its backoff, and the start
/// reports it as failed before this start (`run.rs` `report_startup`).
pub const STARTUP_RETRY_CAP: usize = 16;

/// The rows [`STARTUP_RETRY_CAP`] retries at `now`, made due at `now`:
/// failed, never fetched (`last_poll_at` unset), not yet due; the earliest
/// due first, at most `cap`. Every other row is left as it is.
pub fn startup_retry<'a>(
    rows: impl Iterator<Item = &'a lanternfish_scm::store::ScheduleRow>,
    now: UnixMillis,
    cap: usize,
) -> Vec<lanternfish_scm::store::ScheduleRow> {
    let mut c: Vec<_> = rows
        .filter(|r| r.consecutive_failures > 0 && r.last_poll_at.is_none() && r.next_due.0 > now.0)
        .cloned()
        .collect();
    c.sort_by_key(|r| (r.next_due.0, r.repo.encode()));
    c.truncate(cap);
    for r in &mut c {
        r.next_due = now;
    }
    c
}

/// Repositories this process's first sync round attempted (fetched,
/// failed, quarantined or skipped), so the startup report can tell this
/// start's failures from stored ones (`run.rs` `report_startup`).
static FIRST_ROUND_TRIED: std::sync::Mutex<BTreeSet<lanternfish_scm::model::RepoKey>> =
    std::sync::Mutex::new(BTreeSet::new());

/// Whether this process's first sync round attempted `key`.
pub fn tried_this_start(key: &lanternfish_scm::model::RepoKey) -> bool {
    FIRST_ROUND_TRIED
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .contains(key)
}

/// The first round's reconciles: tick until nothing that was due has been
/// left unattempted (reconciled, failed, quarantined or skipped). A repo
/// the budget defers stays due; the loop then sleeps one `tick` and tries
/// again, until `stop`.
fn drain(
    lp: &mut SyncLoop<'_>,
    store: &mut Store,
    sinks: &Sinks<'_>,
    hs: &HostSync,
    stop: &AtomicBool,
    tick: Duration,
    saved: &mut SavedBudget,
) -> Result<()> {
    let mut tried: BTreeSet<lanternfish_scm::model::RepoKey> = BTreeSet::new();
    while !stop.load(Ordering::SeqCst) {
        let now = UnixMillis::now();
        let left = lp
            .scheduler
            .due(now)
            .into_iter()
            .any(|d| !tried.contains(&d.repo));
        if !left {
            break;
        }
        let report = run_tick(lp, store, sinks, hs, now, saved)?;
        log_report(hs.id(), &report);
        // Review M1: the first round can spend a whole window; a crash in
        // it must not forget that.
        save_budget(store, hs.id(), &mut lp.budget, saved, UnixMillis::now())?;
        let before = tried.len();
        tried.extend(report.reconciled.iter().map(|(k, _)| k.clone()));
        tried.extend(report.failed.iter().map(|(k, _)| k.clone()));
        tried.extend(report.quarantined.iter().cloned());
        tried.extend(report.skipped.iter().cloned());
        if tried.len() == before {
            sleep_unless(stop, tick);
        }
    }
    FIRST_ROUND_TRIED
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .extend(tried);
    Ok(())
}

/// How long a learned limit is honoured at start after it was last saved
/// **[T]** (F6). Hosts teach it again with every response; past this the
/// configured limit applies until they do.
pub const LEARNED_LIMIT_TTL: Duration = Duration::from_secs(86_400);

/// The longest first-round stagger after a restart **[T]** (F6).
pub const FIRST_ROUND_STAGGER: Duration = Duration::from_secs(30);

/// How long a host's first round waits after a restart (F6): a per-host
/// fraction of [`FIRST_ROUND_STAGGER`], at most a tenth of the round
/// interval `every`, so hosts restarted together do not all list and sweep
/// at once. A first start (`restart` false: no sweep yet) is not delayed:
/// the index role waits for that round. The delay is far below
/// `max_staleness`, and while it runs the stored permissions keep their own
/// age (nothing is refreshed early, nothing is kept longer).
pub fn first_round_delay(h: &HostId, restart: bool, every: Duration) -> Duration {
    if !restart {
        return Duration::ZERO;
    }
    let bound = FIRST_ROUND_STAGGER.min(every / 10);
    bound.mul_f64((seed(h) % 1000) as f64 / 1000.0)
}

/// The budget a host's loop starts with: `fresh` with what the store
/// remembers of the host's throttles and learned limits (F6). A memo that
/// does not parse is ignored (the configured budget is the safe default:
/// the host throttles it again).
pub fn start_budget(
    mut fresh: Budget,
    store: &Store,
    host: &HostId,
    now: UnixMillis,
) -> Result<Budget> {
    if let Some((json, saved)) = store.host_budget(host)?
        && let Ok(memo) = serde_json::from_str::<Vec<BucketMemo>>(&json)
    {
        let learned = now.0.saturating_sub(saved.0) <= LEARNED_LIMIT_TTL.as_millis() as i64;
        fresh.apply_memo(&memo, learned, now.0 as f64 / 1000.0);
        if !memo.is_empty() {
            log::event(
                LogLevel::Info,
                "sync",
                "budget_restored",
                &[
                    ("host", Value::from(host.as_str())),
                    ("buckets", Value::from(memo.len())),
                ],
            );
        }
    }
    Ok(fresh)
}

/// What [`save_budget`] last wrote for a host.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct SavedBudget {
    json: Option<String>,
    /// The memo without its `spent` figures, as last written.
    core: Option<String>,
    at: Option<UnixMillis>,
    /// [`Budget::charged_total`] when the spent figures were last written.
    charged: f64,
    /// Calls between writes of the spent figures; `None` is
    /// [`SPENT_SAVE_CALLS`].
    every_calls: Option<f64>,
}

/// The spent figures alone are rewritten at least this often while they
/// change (R112, A10).
pub const SPENT_SAVE_EVERY: Duration = Duration::from_secs(60);

/// ...and as soon as this many calls were metered since the last write
/// (R112 review M1), whatever the time. With saves after every page, every
/// reconcile tick, the listing and the permission round, a crash forgets
/// at most this many calls plus the one page or tick in flight: well
/// inside the 20 % the 80 % target leaves below Bitbucket's 1000/h.
pub const SPENT_SAVE_CALLS: f64 = 20.0;

/// Persist the budget's throttles, holds, learned limits (F6) and the
/// window's metered use (R112, A10) for `host`. A throttle, a hold or a
/// learned limit is written as soon as it changes; the metered use alone
/// once [`SPENT_SAVE_CALLS`] calls were metered since the last write, or
/// [`SPENT_SAVE_EVERY`] passed. Also logs the holds that started or ended
/// (§21.7).
pub fn save_budget(
    store: &mut Store,
    host: &HostId,
    budget: &mut Budget,
    last: &mut SavedBudget,
    now: UnixMillis,
) -> Result<()> {
    write_budget(store, host, budget, last, now, false)
}

/// [`save_budget`] without the cadence: on every exit of the sync loop
/// (R112 review M1), so a stop or an error forgets nothing it metered.
pub fn save_budget_final(
    store: &mut Store,
    host: &HostId,
    budget: &mut Budget,
    last: &mut SavedBudget,
    now: UnixMillis,
) -> Result<()> {
    write_budget(store, host, budget, last, now, true)
}

fn write_budget(
    store: &mut Store,
    host: &HostId,
    budget: &mut Budget,
    last: &mut SavedBudget,
    now: UnixMillis,
    force: bool,
) -> Result<()> {
    for (bucket, started) in budget.take_hold_changes() {
        // §21.7, review M2: the low tiers wait while use is at half or
        // more, for at most one window after the last 429.
        log::event(
            LogLevel::Info,
            "sync",
            if started {
                "budget_hold_started"
            } else {
                "budget_hold_ended"
            },
            &[
                ("host", Value::from(host.as_str())),
                ("bucket", Value::from(bucket.0.as_str())),
            ],
        );
    }
    let n = budget.take_clamped();
    if n > 0 {
        log::event(
            LogLevel::Warn,
            "sync",
            "throttle_clamped",
            &[
                ("host", Value::from(host.as_str())),
                ("count", Value::from(n)),
            ],
        );
    }
    let memo = budget.memo(now.0 as f64 / 1000.0);
    let json = serde_json::to_string(&memo)?;
    let core: Vec<BucketMemo> = memo
        .into_iter()
        .filter(|m| {
            m.blocked_until.is_some() || m.learned_limit.is_some() || m.held_until.is_some()
        })
        .map(|m| BucketMemo {
            spent: Vec::new(),
            ..m
        })
        .collect();
    let core = serde_json::to_string(&core)?;
    let charged = budget.charged_total();
    let due = force
        || charged - last.charged >= last.every_calls.unwrap_or(SPENT_SAVE_CALLS)
        || last
            .at
            .is_none_or(|t| now.0.saturating_sub(t.0) >= SPENT_SAVE_EVERY.as_millis() as i64);
    if last.core.as_deref() != Some(core.as_str())
        || (due && last.json.as_deref() != Some(json.as_str()))
    {
        store.set_host_budget(host, &json, now)?;
        last.json = Some(json);
        last.core = Some(core);
        last.at = Some(now);
        last.charged = charged;
    }
    Ok(())
}

fn seed(h: &HostId) -> u64 {
    let b = blake3::hash(h.as_str().as_bytes());
    u64::from_le_bytes(b.as_bytes()[..8].try_into().expect("8 bytes"))
}

/// Sleep for `d` in short steps, returning early once `stop` is set.
pub fn sleep_unless(stop: &AtomicBool, d: Duration) {
    let step = Duration::from_millis(50);
    let mut left = d;
    while !left.is_zero() && !stop.load(Ordering::SeqCst) {
        let s = left.min(step);
        std::thread::sleep(s);
        left = left.saturating_sub(s);
    }
}

/// Fetches refused by git's object checks in this process (TM-G8,
/// `lf_sync_object_check_failures_total`).
pub static OBJECT_CHECK_FAILURES: std::sync::atomic::AtomicU64 =
    std::sync::atomic::AtomicU64::new(0);

/// Once-per-label logging of held outbox rows (R55), with a bound: at most
/// `cap` labels are ever logged in a process, then one line says further
/// labels are not, and nothing more is logged. Rows stay held whether or
/// not their label was logged.
#[derive(Debug)]
pub struct LogOnce {
    seen: BTreeSet<String>,
    cap: usize,
    full_noted: bool,
}

/// What [`LogOnce::admit`] says to log.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Admit {
    /// The label's first line.
    Log,
    /// The label was logged before, or the bound was reached and noted.
    Quiet,
    /// The first label over the bound: log that further labels are not.
    Full,
}

impl LogOnce {
    pub const fn new(cap: usize) -> Self {
        LogOnce {
            seen: BTreeSet::new(),
            cap,
            full_noted: false,
        }
    }

    pub fn admit(&mut self, label: &str) -> Admit {
        if self.seen.contains(label) {
            return Admit::Quiet;
        }
        if self.seen.len() < self.cap {
            self.seen.insert(label.to_string());
            return Admit::Log;
        }
        if self.full_noted {
            Admit::Quiet
        } else {
            self.full_noted = true;
            Admit::Full
        }
    }
}

/// The most held-row labels one process logs (R55).
pub const HELD_LOG_LABELS: usize = 32;

static HELD_LOGGED: std::sync::Mutex<LogOnce> =
    std::sync::Mutex::new(LogOnce::new(HELD_LOG_LABELS));

/// Log the outbox rows a tick held (R55): once per (label, reason) per
/// process ([`LogOnce`]). Never a payload: the label, the reason, the
/// first `seq` and the count of this pass. No host: the outbox is
/// store-wide, and every host loop's pass reads all of it.
fn log_held(held: &[lanternfish_scm::store::HeldRows]) {
    for h in held {
        let admit = HELD_LOGGED
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .admit(&held_log_key(h));
        match admit {
            Admit::Quiet => {}
            Admit::Log => log::event(
                LogLevel::Warn,
                "sync",
                "outbox_row_held",
                &[
                    ("kind", Value::from(h.label.as_str())),
                    ("reason", Value::from(h.reason.as_str())),
                    ("first_seq", Value::from(h.first_seq)),
                    ("count", Value::from(h.count)),
                    (
                        "note",
                        Value::from(
                            "written by a newer release: left undelivered in place for it; \
                             logged once per kind",
                        ),
                    ),
                ],
            ),
            Admit::Full => log::event(
                LogLevel::Warn,
                "sync",
                "outbox_row_held_suppressed",
                &[("labels_logged", Value::from(HELD_LOG_LABELS))],
            ),
        }
    }
}

/// The [`LogOnce`] key of a held group: its label and its reason.
fn held_log_key(h: &lanternfish_scm::store::HeldRows) -> String {
    format!("{} {}", h.label, h.reason.as_str())
}

fn log_report(host: &HostId, r: &TickReport) {
    log_held(&r.held_outbox);
    if r.reconciled.is_empty()
        && r.failed.is_empty()
        && r.quarantined.is_empty()
        && r.delivered == 0
    {
        return;
    }
    log::event(
        LogLevel::Info,
        "sync",
        "tick",
        &[
            ("host", Value::from(host.as_str())),
            ("reconciled", Value::from(r.reconciled.len())),
            ("changes", Value::from(r.changes.len())),
            ("deferred", Value::from(r.deferred.len())),
            ("quarantined", Value::from(r.quarantined.len())),
            ("delivered", Value::from(r.delivered)),
            ("failed", Value::from(r.failed.len())),
        ],
    );
    for (k, id) in &r.object_checks {
        OBJECT_CHECK_FAILURES.fetch_add(1, Ordering::Relaxed);
        // TM-G8: operators get the repo key and the msg-id; the object id
        // is in the alert row.
        log::event(
            LogLevel::Warn,
            "sync",
            "object_check_failed",
            &[
                ("host", Value::from(host.as_str())),
                ("repo_key", Value::from(k.encode())),
                ("msg_id", Value::from(id.as_str())),
            ],
        );
    }
    // R49: committed, but the advertisement was over a cap, so new refs
    // are not admitted. The repo key only (never ref names or counts).
    for k in &r.ref_capped {
        log::event(
            LogLevel::Warn,
            "sync",
            "advert_over_cap",
            &[
                ("host", Value::from(host.as_str())),
                ("repo_key", Value::from(k.encode())),
            ],
        );
    }
    for (k, e) in &r.failed {
        log::event(
            LogLevel::Warn,
            "sync",
            "reconcile_failed",
            &[
                ("host", Value::from(host.as_str())),
                ("repo", Value::from(k.repo.as_str())),
                ("error", Value::from(e.as_str())),
            ],
        );
    }
}

#[cfg(test)]
mod startup_retry_tests {
    use super::*;
    use lanternfish_scm::cost::Tier;
    use lanternfish_scm::model::{HostRepoId, RepoKey};
    use lanternfish_scm::schedule::{ScheduleConfig, Scheduler};
    use lanternfish_scm::store::ScheduleRow;

    fn row(i: usize, failures: u32, polled: bool, due: i64) -> ScheduleRow {
        ScheduleRow {
            repo: RepoKey::new(
                HostId::new("local").unwrap(),
                HostRepoId::new(format!("git://h/r{i:04}.git")).unwrap(),
            ),
            tier: Tier::Bootstrap,
            next_due: UnixMillis(due),
            interval_s: 0.0,
            lambda: 0.0,
            last_poll_at: polled.then_some(UnixMillis(1)),
            last_change_at: None,
            hinted_at: None,
            consecutive_failures: failures,
            last_error: (failures > 0).then(|| "fatal: down".into()),
            hook_trusted: false,
            confirmed_at: None,
        }
    }

    /// Install review (MEDIUM): a restart over many failing rows (a host
    /// that is down) makes at most `STARTUP_RETRY_CAP` of them due, only
    /// never-fetched ones; every other row keeps its stored `next_due`.
    #[test]
    fn a_restart_retries_at_most_the_cap_and_leaves_the_rest_in_backoff() {
        let now = UnixMillis(1_000_000);
        let mut rows = Vec::new();
        for i in 0..3000 {
            rows.push(row(i, 3, false, now.0 + 40_000 + i as i64));
        }
        // Fetched before (served once): never retried early.
        for i in 3000..3010 {
            rows.push(row(i, 1, true, now.0 + 5_000));
        }
        // Healthy, not due yet.
        rows.push(row(9000, 0, true, now.0 + 7_000));
        let mut s = Scheduler::new(ScheduleConfig::default(), 1);
        s.load(rows.clone());
        let retry = startup_retry(s.rows(), now, STARTUP_RETRY_CAP);
        s.load(retry);
        let due = s.due(now);
        assert_eq!(due.len(), STARTUP_RETRY_CAP, "{}", due.len());
        let mut kept = 0;
        for r in &rows {
            let now_row = s.row(&r.repo).unwrap();
            if due.iter().any(|d| d.repo == r.repo) {
                assert!(r.last_poll_at.is_none() && r.consecutive_failures > 0);
                assert_eq!(now_row.consecutive_failures, r.consecutive_failures);
            } else {
                assert_eq!(now_row.next_due, r.next_due, "{:?}", r.repo);
                kept += 1;
            }
        }
        assert_eq!(kept, rows.len() - STARTUP_RETRY_CAP);
        // The earliest due go first.
        assert!(due.iter().all(|d| {
            let i: usize = d.repo.repo.as_str()[9..13].parse().unwrap();
            i < STARTUP_RETRY_CAP
        }));
    }
}

#[cfg(test)]
mod budget_memo_tests {
    use super::*;
    use lanternfish_scm::caps::HostCaps;
    use lanternfish_scm::cost::{Cost, Tier};
    use lanternfish_scm::guard::GuardMode;
    use lanternfish_scm::store::HostRecord;

    fn budget() -> Budget {
        Budget::new(
            vec![Bucket {
                id: BucketId("rest".into()),
                kind: BucketKind::Window {
                    limit: 5000.0,
                    window: Duration::from_secs(3600),
                },
                source: LimitSource::Documented,
            }],
            TierShares::default(),
            0.0,
        )
        .unwrap()
    }

    fn store_with_host(dir: &std::path::Path, h: &HostId) -> Store {
        let mut store = Store::open(&dir.join("s.sqlite")).unwrap();
        store
            .upsert_host(
                &HostRecord {
                    id: h.clone(),
                    base_url: "https://bbc.example.test".into(),
                    caps: HostCaps::defaults(HostKind::Bbc),
                    guard_mode: GuardMode::FailClosed,
                },
                UnixMillis(1),
            )
            .unwrap();
        store
    }

    /// R112 (audit A10): a restart meters against the hour already spent,
    /// not a fresh allowance. The spent figure is written at most once a
    /// minute (a throttle or a learned limit is written at once).
    #[test]
    fn a_restart_meters_against_the_hour_already_spent() {
        let dir = tempfile::tempdir().unwrap();
        let h = HostId::new("bbc").unwrap();
        let mut store = store_with_host(dir.path(), &h);
        let t0 = UnixMillis(1_800_000_000_000);
        let s0 = (t0.0 / 1000) as f64;
        let mut b = budget();
        for i in 0..5 {
            assert!(
                b.try_charge(Tier::Hot, &Cost::one("rest", 1000.0), s0 + f64::from(i))
                    .unwrap()
                    .is_ok()
            );
        }
        let mut last = SavedBudget::default();
        save_budget(&mut store, &h, &mut b, &mut last, t0).unwrap();
        // Restart ten minutes later: the hour is still spent.
        let t1 = UnixMillis(t0.0 + 600_000);
        let mut r = start_budget(budget(), &store, &h, t1).unwrap();
        let d = r
            .try_charge(Tier::Hot, &Cost::one("rest", 1.0), s0 + 600.0)
            .unwrap()
            .expect_err("a restart forgot the hour already spent");
        assert!(!d.throttled);
        // More spending within the minute is not rewritten at once...
        let mut b = budget();
        let mut last = SavedBudget::default();
        assert!(
            b.try_charge(Tier::Hot, &Cost::one("rest", 1.0), s0)
                .unwrap()
                .is_ok()
        );
        save_budget(&mut store, &h, &mut b, &mut last, t0).unwrap();
        let first = store.host_budget(&h).unwrap().unwrap().0;
        assert!(
            b.try_charge(Tier::Hot, &Cost::one("rest", 1.0), s0 + 10.0)
                .unwrap()
                .is_ok()
        );
        save_budget(&mut store, &h, &mut b, &mut last, UnixMillis(t0.0 + 10_000)).unwrap();
        assert_eq!(store.host_budget(&h).unwrap().unwrap().0, first);
        // ...but a throttle is, and a minute later the spending is too.
        b.throttle(&BucketId("rest".into()), Duration::from_secs(60), s0 + 20.0);
        save_budget(&mut store, &h, &mut b, &mut last, UnixMillis(t0.0 + 20_000)).unwrap();
        let throttled = store.host_budget(&h).unwrap().unwrap().0;
        assert_ne!(throttled, first);
        assert!(
            b.try_charge(Tier::Hot, &Cost::one("rest", 1.0), s0 + 90.0)
                .unwrap()
                .is_ok()
        );
        save_budget(&mut store, &h, &mut b, &mut last, UnixMillis(t0.0 + 90_000)).unwrap();
        let later = store.host_budget(&h).unwrap().unwrap().0;
        assert!(later.contains("spent"), "{later}");
        assert_ne!(later, throttled);
    }

    /// R112 review M1: a crash in the middle of a round (the process
    /// killed between two saves) never lets the rolling hour spend more
    /// than Bitbucket's 1000 calls: the loop saves after every call or
    /// tick, and the spent figures are written once 20 calls were metered,
    /// not only once a minute. The store is copied at the crash, as a kill
    /// would leave it.
    #[test]
    fn a_crash_mid_round_never_spends_past_the_vendor_hour() {
        const VENDOR: f64 = 1000.0;
        let metered = || {
            Budget::new(
                vec![Bucket {
                    id: BucketId("rest".into()),
                    kind: BucketKind::Window {
                        limit: 0.8 * VENDOR,
                        window: Duration::from_secs(3600),
                    },
                    source: LimitSource::Documented,
                }],
                TierShares::default(),
                0.0,
            )
            .unwrap()
        };
        for crash_after in [1usize, 19, 20, 21, 333, 799] {
            let dir = tempfile::tempdir().unwrap();
            let h = HostId::new("bbc").unwrap();
            let mut store = store_with_host(dir.path(), &h);
            let t0 = UnixMillis(1_800_000_000_000);
            let s0 = (t0.0 / 1000) as f64;
            let mut b = metered();
            let mut last = SavedBudget::default();
            // A fast round: one call every 50 ms, saved after each.
            for i in 0..crash_after {
                let at = s0 + i as f64 * 0.05;
                assert!(
                    b.try_charge(Tier::PermSweep, &Cost::one("rest", 1.0), at)
                        .unwrap()
                        .is_ok()
                );
                let now = UnixMillis(t0.0 + i as i64 * 50);
                save_budget(&mut store, &h, &mut b, &mut last, now).unwrap();
            }
            // Killed: no final save. Restarted ten seconds later.
            drop(store);
            let store = Store::open(&dir.path().join("s.sqlite")).unwrap();
            let t1 = UnixMillis(t0.0 + 40_000);
            let mut r = start_budget(metered(), &store, &h, t1).unwrap();
            let mut after = 0usize;
            while r
                .try_charge(Tier::PermSweep, &Cost::one("rest", 1.0), s0 + 40.0)
                .unwrap()
                .is_ok()
            {
                after += 1;
            }
            assert!(
                (crash_after + after) as f64 <= VENDOR,
                "crash after {crash_after}: {} calls in the hour",
                crash_after + after
            );
        }
    }

    /// R112 review M1: the final save on a stop writes what the cadence
    /// held back.
    #[test]
    fn the_final_save_writes_everything() {
        let dir = tempfile::tempdir().unwrap();
        let h = HostId::new("bbc").unwrap();
        let mut store = store_with_host(dir.path(), &h);
        let t0 = UnixMillis(1_800_000_000_000);
        let s0 = (t0.0 / 1000) as f64;
        let mut b = budget();
        let mut last = SavedBudget::default();
        assert!(
            b.try_charge(Tier::Hot, &Cost::one("rest", 1.0), s0)
                .unwrap()
                .is_ok()
        );
        save_budget(&mut store, &h, &mut b, &mut last, t0).unwrap();
        // Under both the call count and the minute: the cadence holds it.
        assert!(
            b.try_charge(Tier::Hot, &Cost::one("rest", 10.0), s0 + 1.0)
                .unwrap()
                .is_ok()
        );
        let t1 = UnixMillis(t0.0 + 1_000);
        save_budget(&mut store, &h, &mut b, &mut last, t1).unwrap();
        let rest = BucketId("rest".into());
        let mut r = start_budget(budget(), &store, &h, t1).unwrap();
        assert_eq!(r.usage(&rest, Tier::Hot, s0 + 2.0), 1.0, "held back");
        save_budget_final(&mut store, &h, &mut b, &mut last, t1).unwrap();
        let mut r = start_budget(budget(), &store, &h, t1).unwrap();
        assert_eq!(
            r.usage(&rest, Tier::Hot, s0 + 2.0),
            11.0,
            "the stop forgot what the cadence held back"
        );
    }

    /// F6 (perm-freshness): a restart honours the throttle the host asked
    /// for and the limit it taught, instead of starting with a full budget
    /// against a host that is throttling it. Expired ones are dropped.
    #[test]
    fn a_restart_honours_throttles_and_learned_limits() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = Store::open(&dir.path().join("s.sqlite")).unwrap();
        let h = HostId::new("gh").unwrap();
        store
            .upsert_host(
                &HostRecord {
                    id: h.clone(),
                    base_url: "https://gh.example.test".into(),
                    caps: HostCaps::defaults(HostKind::GitHub),
                    guard_mode: GuardMode::FailClosed,
                },
                UnixMillis(1),
            )
            .unwrap();
        let t0 = UnixMillis(1_800_000_000_000);
        let s0 = (t0.0 / 1000) as f64;
        let id = BucketId("rest".into());
        let mut b = budget();
        b.throttle(&id, Duration::from_secs(600), s0);
        b.learn_limit(&id, 1000.0);
        let mut last = SavedBudget::default();
        save_budget(&mut store, &h, &mut b, &mut last, t0).unwrap();

        // Restart 60 s later: still throttled until t0 + 600 s.
        let t1 = UnixMillis(t0.0 + 60_000);
        let mut r = start_budget(budget(), &store, &h, t1).unwrap();
        let d = r
            .try_charge(Tier::Meta, &Cost::one("rest", 1.0), s0 + 60.0)
            .unwrap()
            .expect_err("a restart forgot the host's throttle");
        assert!(d.throttled && d.retry_at == Some(s0 + 600.0), "{d:?}");
        assert_eq!(
            r.limit(&id),
            Some(1000.0),
            "a restart forgot the learned limit"
        );

        // Long after: the throttle has passed and the learned limit expired.
        let late = UnixMillis(t0.0 + LEARNED_LIMIT_TTL.as_millis() as i64 + 1);
        let r = start_budget(budget(), &store, &h, late).unwrap();
        assert_eq!(r.limit(&id), Some(5000.0));
        // Unchanged state is not rewritten.
        let before = last.clone();
        save_budget(&mut store, &h, &mut b, &mut last, t0).unwrap();
        assert_eq!(last, before);
    }

    /// Review M2: a hostile `Retry-After` cannot stop permission sync for
    /// good. The throttle is clamped when applied and again when a stored
    /// memo is applied at a restart (a memo written before the clamp).
    #[test]
    fn a_hostile_retry_after_is_clamped_across_a_restart() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = Store::open(&dir.path().join("s.sqlite")).unwrap();
        let h = HostId::new("gl").unwrap();
        store
            .upsert_host(
                &HostRecord {
                    id: h.clone(),
                    base_url: "https://gl.example.test".into(),
                    caps: HostCaps::defaults(HostKind::GitLab),
                    guard_mode: GuardMode::FailClosed,
                },
                UnixMillis(1),
            )
            .unwrap();
        let t0 = UnixMillis(1_800_000_000_000);
        let s0 = (t0.0 / 1000) as f64;
        let id = BucketId("rest".into());
        let cap = lanternfish_scm::cost::MAX_THROTTLE.as_secs_f64();
        let mut b = budget();
        b.throttle(&id, Duration::from_secs(9_999_999_999), s0);
        let mut last = SavedBudget::default();
        save_budget(&mut store, &h, &mut b, &mut last, t0).unwrap();
        let mut r = start_budget(budget(), &store, &h, t0).unwrap();
        let d = r
            .try_charge(Tier::Meta, &Cost::one("rest", 1.0), s0 + 1.0)
            .unwrap()
            .unwrap_err();
        assert!(d.retry_at.unwrap() <= s0 + cap, "{d:?}");
        // A memo stored before the clamp existed is clamped at the restart.
        store
            .set_host_budget(&h, r#"[{"bucket":"rest","blocked_until":1e15}]"#, t0)
            .unwrap();
        let mut r = start_budget(budget(), &store, &h, t0).unwrap();
        let d = r
            .try_charge(Tier::Meta, &Cost::one("rest", 1.0), s0 + 1.0)
            .unwrap()
            .unwrap_err();
        assert!(d.retry_at.unwrap() <= s0 + cap, "{d:?}");
    }

    /// F6: the first round after a restart is staggered per host, within
    /// the bound; a first start (no sweep yet) is not delayed.
    #[test]
    fn first_round_stagger_is_bounded_and_per_host() {
        let a = first_round_delay(&HostId::new("a").unwrap(), true, Duration::from_secs(900));
        let b = first_round_delay(&HostId::new("b").unwrap(), true, Duration::from_secs(900));
        assert!(a <= FIRST_ROUND_STAGGER && b <= FIRST_ROUND_STAGGER);
        assert_ne!(a, b);
        assert_eq!(
            first_round_delay(&HostId::new("a").unwrap(), false, Duration::from_secs(900)),
            Duration::ZERO
        );
        // Never longer than a tenth of the round interval.
        assert!(
            first_round_delay(&HostId::new("a").unwrap(), true, Duration::from_secs(10))
                <= Duration::from_secs(1)
        );
    }
}

#[cfg(test)]
mod held_log_tests {
    use super::*;

    /// R55: each held-row label is logged once per process, at most `cap`
    /// labels, then one line notes the bound, then nothing.
    #[test]
    fn held_rows_are_logged_once_per_label_within_a_bound() {
        let mut once = LogOnce::new(2);
        assert_eq!(once.admit("repo/unquarantined"), Admit::Log);
        for _ in 0..100 {
            assert_eq!(once.admit("repo/unquarantined"), Admit::Quiet);
        }
        assert_eq!(once.admit("ref"), Admit::Log);
        assert_eq!(once.admit("ref"), Admit::Quiet);
        assert_eq!(once.admit("acl"), Admit::Full, "the bound is noted once");
        assert_eq!(once.admit("acl"), Admit::Quiet);
        assert_eq!(once.admit("other"), Admit::Quiet);
        assert_eq!(once.admit("repo/unquarantined"), Admit::Quiet);
        // The process-wide instance has the documented bound.
        let mut full = LogOnce::new(HELD_LOG_LABELS);
        let logged = (0..HELD_LOG_LABELS + 10)
            .filter(|i| full.admit(&format!("k{i}")) == Admit::Log)
            .count();
        assert_eq!(logged, HELD_LOG_LABELS);
        // The key is (label, reason): one label held for two reasons is
        // two lines.
        let h = |reason| lanternfish_scm::store::HeldRows {
            label: "x".into(),
            reason,
            first_seq: 1,
            count: 1,
        };
        let a = held_log_key(&h(lanternfish_scm::store::HeldReason::UnknownKind));
        let b = held_log_key(&h(lanternfish_scm::store::HeldReason::NewerPayload));
        assert_ne!(a, b);
        let mut once = LogOnce::new(4);
        assert_eq!(once.admit(&a), Admit::Log);
        assert_eq!(once.admit(&b), Admit::Log);
        assert_eq!(once.admit(&a), Admit::Quiet);
    }
}
