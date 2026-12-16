//! GitHub hosts in the daemon (design `docs/design/scm-github.md` §12,
//! slice 3): config, construction, seed and moves, the token refresh before
//! every tick, the permission round and the PR sources. Kept in one file so
//! the shared daemon files only gain one-line match arms.
//!
//! - **Config** (`[host.github]`, §12.1–§12.2): every organisation is
//!   pinned by its numeric id for every credential kind (R3). Credentials:
//!   `github_app` (recommended), `pat` or `fine_grained_pat`; OAuth app
//!   tokens, passwords, basic auth and deploy keys are refused with a
//!   reason (§5.2). `deployment` must be stated unless `base_url` is
//!   `https://api.github.com`; `git_base` is required for a `cloud`
//!   deployment on any other origin. The host-level `anonymous_public` is
//!   accepted on `deployment = "server"` only (R8). On `server`, every
//!   operator link to the host is a `check-config` warning (§7.7, R15).
//! - **Tokens** (§5.5, R11): installation tokens are refreshed before
//!   **every** `lp.tick`, the ticks of the first round's drain included
//!   ([`refresh_tokens`]); the adapter's git credential never mints and
//!   refuses a token with less than 15 min left. The credential is
//!   validated once (it also learns a PAT owner's login, the git username),
//!   retried until accepted.
//! - **Round** (§7.4, §12.3): targeted per-repo syncs first (pending,
//!   moved and refreshed repos, at most [`TARGETED_MAX`]), then the
//!   rotation, oldest snapshot first, charged to the sync loop's budget.
//!   A refused charge or a `Throttled` answer ends the round. Every round
//!   commits its snapshots with `complete = false`; the round that
//!   completes the rotation passes the **rotation start** as `started`
//!   (R7), so the host's freshness never claims a repo read hours ago was
//!   read this round. A rotation longer than `max_staleness` is a health
//!   warning. `PermsUnreadable` marks a repo `unsynced` (denied to
//!   everyone, disclosed); it comes back `active` once a snapshot commits.
//! - **Users** (§7.5, §7.6): delegated tokens, deny evidence as
//!   suspensions when `user_listing_denies` is on (off by default), kept
//!   across incomplete listings, and a one-time retraction when a user's
//!   token leaves the config.
//!
//! Webhooks stay adapter-level (§9.5): GitHub hosts are poll-only in the
//! daemon, like every other host.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::{Context, Result, bail, ensure};
use lanternfish_scm::cost::{Budget, Cost, Tier};
use lanternfish_scm::cred::{CredKind, CredentialRecord, IdentityRole, SecretRef};
use lanternfish_scm::error::{ErrorClass, HostError};
use lanternfish_scm::guard::{GuardConfig, SweepObservation, assess};
use lanternfish_scm::host::{CodeHost, Identity, Op, UserCredHandle};
use lanternfish_scm::hosts::github::{
    self, AppKey, Clock, Deployment, GhCred, GhOrg, GhRole, GitHubConfig, GitHubHost,
    GitHubIdentity, InternalAudience, RepoGrants, deny_evidence,
};
use lanternfish_scm::http::{Transport, origin_of};
use lanternfish_scm::model::{
    Granularity, HostAccount, HostId, IdentityId, LossReason, PermSnapshot, RepoEvent, RepoKey,
    RepoMeta, SnapshotScope, Subject, UnixMillis, Visibility,
};
use lanternfish_scm::reconcile::{GitLocation, PrSources};
use lanternfish_scm::store::{PermState, RepoRecord, RepoState, Store};
use serde::Deserialize;
use serde_json::Value;

use crate::config::{Config, HostConfig, LinkTarget, LogLevel, SyncIdentity, check_secret};
use crate::engine::block_on;
use crate::log;
use crate::sync::{Adapter, HostSync, IDENTITY};

/// The GitHub.com REST origin: the only `base_url` that implies
/// `deployment = "cloud"`.
pub const API_GITHUB_COM: &str = "https://api.github.com";
/// The git origin of GitHub.com.
pub const GIT_GITHUB_COM: &str = "https://github.com";

/// `cred_kind` values of `[host.sync_identity]` on a GitHub host.
pub const CRED_APP: &str = "github_app";
pub const CRED_PAT: &str = "pat";
pub const CRED_FINE_GRAINED_PAT: &str = "fine_grained_pat";

/// The hooks identity's name.
pub const HOOKS: &str = "hooks";

/// Per-repo permission syncs per round outside the rotation (new
/// `pending` repos, moves, refreshes) **[T]**.
pub const TARGETED_MAX: usize = 32;

/// REST calls one repo's permission sync makes at least (repository,
/// one collaborator page, repository again, §7.4). The adapter has no call
/// counter, so each repo is charged this estimate before it is read
/// **[T]**; collaborator pages beyond the first and member-list pages are
/// not charged.
pub const PERM_CALLS_PER_REPO: f64 = 3.0;

/// Suspension reason of GitHub user-listing deny evidence (§7.6).
pub const USER_DENY: &str = "github_user_listing";

/// Loss reason of the empty user snapshot that retracts an account's
/// user-scope grants once its delegated token is no longer configured.
pub const USER_TOKEN_REMOVED: &str = "github_user_token_removed";
/// The delegated identity failed authentication in this user round.
pub const USER_TOKEN_REJECTED: &str = "github_user_token_rejected";

/// After a failed token refresh, the next attempt waits this long, so a
/// refused mint is not retried every tick **[T]**.
pub const REFRESH_RETRY: Duration = Duration::from_secs(60);

/// A refused or failed credential validation is retried after this long
/// **[T]**.
pub const VALIDATE_RETRY: Duration = Duration::from_secs(300);

/// `deployment` (§4.1).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum GitHubDeployment {
    /// GitHub.com, or a GHE.com origin given explicitly.
    Cloud,
    /// GitHub Enterprise Server (REST under `/api/v3`).
    Server,
}

/// `internal_audience` (§7.3, OD5).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum InternalAudienceConfig {
    /// The listed rows plus every member of the owning organisation.
    OwningOrg,
    /// Only the rows GitHub lists.
    Listed,
}

/// `[host.github]`.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GitHubHostConfig {
    /// GitHub App only: the App's client id or numeric app id (the JWT
    /// `iss`).
    #[serde(default)]
    pub app_id: Option<String>,
    /// Required unless `base_url` is `https://api.github.com`.
    #[serde(default)]
    pub deployment: Option<GitHubDeployment>,
    /// The git origin clone URLs are built on.
    #[serde(default)]
    pub git_base: Option<String>,
    #[serde(default)]
    pub internal_audience: Option<InternalAudienceConfig>,
    /// The sync identity's hourly REST limit (60..=15000).
    #[serde(default)]
    pub rest_per_hour: Option<f64>,
    /// GitHub App only: mint read-only installation tokens (default true).
    #[serde(default)]
    pub downscope_token: Option<bool>,
    /// Complete user listings raise deny evidence on private repos
    /// (default off until live Q5, R9).
    #[serde(default)]
    pub user_listing_denies: bool,
    /// The adapter's cap on each delegated user's hourly REST calls.
    #[serde(default)]
    pub user_calls_per_hour: Option<u32>,
    /// Rows per REST page, 1..=100 (default 100).
    #[serde(default)]
    pub page_len: Option<u32>,
    /// Organisation hook management (optional; webhooks are not wired in
    /// the daemon yet).
    #[serde(default)]
    pub hooks_identity: Option<SyncIdentity>,
    /// `[[host.github.org]]`: the organisations to index; never discovered.
    #[serde(default, rename = "org")]
    pub orgs: Vec<GitHubOrgConfig>,
    /// `[[host.github.user_token]]`: delegated user tokens.
    #[serde(default, rename = "user_token")]
    pub user_tokens: Vec<GitHubUserToken>,
}

/// One organisation, pinned by id (§4.4, R3).
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GitHubOrgConfig {
    pub login: String,
    /// The organisation's numeric id; required for every credential kind.
    #[serde(default)]
    pub id: Option<i64>,
}

/// One delegated user token (§7.5). The secret is read again on every use.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GitHubUserToken {
    /// The GitHub numeric account id (canonical decimal).
    pub account: String,
    pub secret: SecretRef,
}

fn trimmed(u: &str) -> &str {
    u.trim_end_matches('/')
}

/// A bare https origin (`https://host[:port]`, no path).
fn bare_https_origin(u: &str) -> bool {
    u.starts_with("https://") && origin_of(u).as_deref() == Some(trimmed(u))
}

/// The deployment of a GitHub host: stated, or `cloud` for
/// `https://api.github.com`; `None` when it must be stated.
pub fn deployment_of(h: &HostConfig) -> Option<GitHubDeployment> {
    match h.github.as_ref().and_then(|g| g.deployment) {
        Some(d) => Some(d),
        None if trimmed(&h.base_url) == API_GITHUB_COM => Some(GitHubDeployment::Cloud),
        None => None,
    }
}

/// Whether a host is a GitHub Enterprise Server host.
pub fn is_server(h: &HostConfig) -> bool {
    deployment_of(h) == Some(GitHubDeployment::Server)
}

/// The git origin: configured, else `https://github.com` for
/// `api.github.com`, else the instance origin on `server`.
fn git_base_of(h: &HostConfig) -> Option<String> {
    if let Some(g) = h.github.as_ref().and_then(|g| g.git_base.clone()) {
        return Some(trimmed(&g).to_string());
    }
    match deployment_of(h)? {
        GitHubDeployment::Cloud if trimmed(&h.base_url) == API_GITHUB_COM => {
            Some(GIT_GITHUB_COM.to_string())
        }
        GitHubDeployment::Cloud => None,
        GitHubDeployment::Server => Some(trimmed(&h.base_url).to_string()),
    }
}

/// Whether `id` is a valid link target on a GitHub host: the numeric user
/// id as a canonical positive integer (§7.8). Never a login.
pub fn valid_link(id: &str) -> bool {
    id.parse::<i64>()
        .is_ok_and(|n| n > 0 && n.to_string() == id)
}

/// The `cred_kind` of an identity, refused with the reason of §5.2.
fn cred_kind_ok(id: &str, what: &str, si: &SyncIdentity) -> Result<()> {
    match si.cred_kind.as_str() {
        CRED_APP | CRED_PAT | CRED_FINE_GRAINED_PAT => Ok(()),
        "oauth_app" | "oauth" => bail!(
            "host {id}: {what}.cred_kind {:?}: an OAuth app token acts as a user with coarse scopes and has no advantage over a PAT; use \"github_app\" (recommended), \"pat\" or \"fine_grained_pat\"",
            si.cred_kind
        ),
        "password" | "basic" => bail!(
            "host {id}: {what}.cred_kind {:?}: GitHub does not accept username and password for the API; use \"github_app\", \"pat\" or \"fine_grained_pat\"",
            si.cred_kind
        ),
        "deploy_key" => bail!(
            "host {id}: {what}.cred_kind \"deploy_key\": a deploy key reads one repository over SSH and cannot list repositories or permissions; use \"github_app\", \"pat\" or \"fine_grained_pat\""
        ),
        other => bail!(
            "host {id}: {what}.cred_kind {other:?} is not accepted on GitHub; use \"github_app\", \"pat\" or \"fine_grained_pat\""
        ),
    }
}

/// `check-config` rules for a GitHub host (§12.2), called from
/// `Config::validate`. Credentials are checked only when this process
/// runs the sync role.
pub fn validate(cfg: &Config, h: &HostConfig, syncs: bool) -> Result<()> {
    let id = &h.id;
    let _ = cfg;
    let g = h
        .github
        .as_ref()
        .with_context(|| format!("host {id}: [host.github] is required for kind \"github\""))?;
    ensure!(
        bare_https_origin(&h.base_url),
        "host {id}: base_url must be a bare https origin (GitHub.com: {API_GITHUB_COM}; GHES: the instance origin, without /api/v3)"
    );
    let dep = deployment_of(h).with_context(|| {
        format!(
            "host {id}: github.deployment must be stated (\"cloud\" or \"server\") unless base_url is {API_GITHUB_COM}"
        )
    })?;
    if let Some(b) = &g.git_base {
        ensure!(
            bare_https_origin(b),
            "host {id}: github.git_base must be a bare https origin"
        );
    }
    ensure!(
        git_base_of(h).is_some(),
        "host {id}: github.git_base is required for a cloud deployment on {} (the git origin of a GHE.com tenant is not derived)",
        h.base_url
    );
    if h.anonymous_public.is_some() {
        ensure!(
            dep == GitHubDeployment::Server,
            "host {id}: anonymous_public is for deployment = \"server\" (GHES); public repositories are always anonymous on GitHub.com"
        );
    }
    ensure!(
        !g.orgs.is_empty(),
        "host {id}: at least one [[host.github.org]] is required"
    );
    let mut logins = BTreeSet::new();
    let mut ids = BTreeSet::new();
    for o in &g.orgs {
        ensure!(
            github::wire::valid_org_login(&o.login) && logins.insert(o.login.to_ascii_lowercase()),
            "host {id}: github organisation login {:?} is invalid or repeated",
            o.login
        );
        let oid = o.id.with_context(|| {
            format!(
                "host {id}: github organisation {:?}: id is required for every cred_kind (the login can be renamed and re-registered by someone else; read it once with GET /orgs/{})",
                o.login, o.login
            )
        })?;
        ensure!(
            oid > 0 && ids.insert(oid),
            "host {id}: github organisation {:?}: id must be positive and unique",
            o.login
        );
    }
    if let Some(r) = g.rest_per_hour {
        ensure!(
            r.is_finite() && (60.0..=15000.0).contains(&r),
            "host {id}: github.rest_per_hour must be 60..=15000"
        );
    }
    ensure!(
        g.user_calls_per_hour != Some(0),
        "host {id}: github.user_calls_per_hour must be > 0"
    );
    ensure!(
        g.page_len.is_none_or(|n| (1..=100).contains(&n)),
        "host {id}: github.page_len must be 1..=100"
    );
    let mut accounts = BTreeSet::new();
    for u in &g.user_tokens {
        ensure!(
            valid_link(&u.account),
            "host {id}: github.user_token account {:?} is not a canonical numeric account id (a positive integer without sign or leading zeros; never a login)",
            u.account
        );
        ensure!(
            accounts.insert(u.account.clone()),
            "host {id}: two github.user_token entries for {}",
            u.account
        );
    }
    if !syncs {
        return Ok(());
    }
    let si = h
        .sync_identity
        .as_ref()
        .with_context(|| format!("host {id}: sync_identity is required for github"))?;
    cred_kind_ok(id, "sync_identity", si)?;
    let app = si.cred_kind == CRED_APP;
    match (&g.app_id, app) {
        (None, true) => bail!("host {id}: github.app_id is required for cred_kind \"github_app\""),
        (Some(a), true) => ensure!(
            !a.trim().is_empty() && !a.chars().any(|c| c.is_whitespace() || c.is_control()),
            "host {id}: github.app_id is empty or malformed"
        ),
        (Some(_), false) => bail!("host {id}: github.app_id is for cred_kind \"github_app\" only"),
        (None, false) => {}
    }
    ensure!(
        app || g.downscope_token.is_none(),
        "host {id}: github.downscope_token is for cred_kind \"github_app\" only"
    );
    if si.cred_kind == CRED_FINE_GRAINED_PAT {
        ensure!(
            g.orgs.len() == 1,
            "host {id}: a fine-grained PAT reads one organisation; {} are configured (use a GitHub App or one host per organisation)",
            g.orgs.len()
        );
    }
    if let Some(hi) = &g.hooks_identity {
        cred_kind_ok(id, "github.hooks_identity", hi)?;
        ensure!(
            hi.expires_at.is_none(),
            "host {id}: github.hooks_identity.expires_at is only read for kind = \"bbc\""
        );
        ensure!(
            hi.cred_kind != CRED_APP || g.app_id.is_some(),
            "host {id}: github.hooks_identity as a GitHub App needs github.app_id"
        );
        ensure!(
            hi.cred_kind != CRED_FINE_GRAINED_PAT || g.orgs.len() == 1,
            "host {id}: a fine-grained PAT reads one organisation"
        );
        check_secret(
            &format!("host {id}: github.hooks_identity.secret"),
            &hi.secret,
        )?;
    }
    for u in &g.user_tokens {
        check_secret(
            &format!("host {id}: github.user_token {} secret", u.account),
            &u.secret,
        )?;
    }
    Ok(())
}

/// A GitHub App's private key, read and parsed as `run` does at start
/// ([`build`]). Errors name the host, never the key (`AppKey::from_pem`'s
/// are fixed text).
fn app_key(host: &str, secret: &SecretRef) -> Result<AppKey> {
    let pem = secret
        .resolve()
        .with_context(|| format!("host {host}: the App private key"))?;
    AppKey::from_pem(pem.expose())
        .map_err(|e| anyhow::anyhow!("host {host}: the App private key: {e}"))
}

/// For `check-config` and `run` ([`Config::check_startup_files`], R46):
/// parse the App private key of a GitHub host whose `sync_identity` is a
/// GitHub App, with the function [`build`] uses, so a malformed key fails
/// both commands alike. Any other host: nothing.
pub fn check_app_key(h: &HostConfig) -> Result<()> {
    match (&h.github, &h.sync_identity) {
        (Some(_), Some(si)) if si.cred_kind == CRED_APP => app_key(&h.id, &si.secret).map(drop),
        _ => Ok(()),
    }
}

/// Advisory findings of `check-config` for GitHub hosts: on a `server`
/// deployment, each operator link to the host (§7.7, R15, OD17).
pub fn warnings(cfg: &Config) -> Vec<String> {
    let mut w = Vec::new();
    for h in &cfg.hosts {
        if h.host_kind() != Some(lanternfish_scm::caps::HostKind::GitHub) || !is_server(h) {
            continue;
        }
        for p in &cfg.principals {
            if p.links.contains_key(&h.id) {
                w.push(format!(
                    "principal {}: operator link to GitHub Enterprise Server host {}: a suspended GHES account keeps reading through an operator link (suspension is not visible to the adapter); prefer an IdP link claim",
                    p.id, h.id
                ));
            }
        }
    }
    w
}

/// Whether a principal's link target is acceptable on a GitHub host.
pub fn check_link(principal: &str, host: &str, target: &LinkTarget) -> Result<()> {
    match target {
        LinkTarget::Id { id } => ensure!(
            valid_link(id),
            "principal {principal}: id {id:?} on github host {host} is not a canonical account id (the numeric user id: a positive integer without sign or leading zeros)"
        ),
        LinkTarget::Username(_) => bail!(
            "principal {principal}: link on github host {host} by login; link by account id with {{ id = \"<numeric user id>\" }} (logins are renamed and reused)"
        ),
    }
    Ok(())
}

/// Whether any policy of the host uses `open_pr_sources` (the App token
/// then needs `pull_requests: read`).
fn uses_open_pr_sources(h: &HostConfig) -> Result<bool> {
    let Some(p) = &h.policy_file else {
        return Ok(false);
    };
    let text = std::fs::read_to_string(p)
        .with_context(|| format!("host {}: policy_file {}", h.id, p.display()))?;
    let doc: lanternfish_scm::policy::PolicyDoc = crate::config::parse_toml(&text)
        .map_err(|e| anyhow::anyhow!("host {}: policy_file: {e:#}", h.id))?;
    Ok(doc.policy.iter().any(|p| p.refs.open_pr_sources)
        || doc.default.as_ref().is_some_and(|d| d.refs.open_pr_sources))
}

/// One rotation of the repo sweep (§7.4, R7).
#[derive(Debug, Clone)]
struct Rotation {
    started: UnixMillis,
    /// The live repos when it started: all must be read (or gone) for it
    /// to complete.
    want: BTreeSet<RepoKey>,
    /// Repos read since it started.
    done: BTreeSet<RepoKey>,
}

#[derive(Debug, Default)]
struct GhState {
    rotation: Option<Rotation>,
    /// Moved or refreshed repos waiting for a targeted sync.
    targeted: BTreeSet<RepoKey>,
    /// Duration of the last completed rotation.
    last_rotation: Option<Duration>,
    validated: bool,
    validate_after: i64,
    refresh_after: i64,
}

/// An observed withdrawal waiting for its local store transaction.
#[derive(Debug)]
struct Withdrawal {
    account: HostAccount,
    identity: IdentityId,
    reason: &'static str,
}

/// A GitHub host and the daemon's round state.
#[derive(Debug)]
pub struct GhSync {
    pub host: GitHubHost,
    identity: Identity,
    record: CredentialRecord,
    max_staleness: Duration,
    state: Mutex<GhState>,
    pending_withdrawal: Mutex<Option<Withdrawal>>,
}

impl GhSync {
    /// A rejected or removed credential whose store withdrawal failed.
    pub fn withdrawal_pending(&self) -> bool {
        self.pending_withdrawal
            .lock()
            .expect("github withdrawal")
            .is_some()
    }

    /// Duration of the last completed rotation (health).
    pub fn last_rotation(&self) -> Option<Duration> {
        self.state.lock().expect("github state").last_rotation
    }

    /// The start of the rotation in progress, if any.
    pub fn rotation_started(&self) -> Option<UnixMillis> {
        self.state
            .lock()
            .expect("github state")
            .rotation
            .as_ref()
            .map(|r| r.started)
    }

    /// Whether the sync credential has been validated and accepted.
    pub fn validated(&self) -> bool {
        self.state.lock().expect("github state").validated
    }
}

fn cred_of(kind: &str, app_id: Option<&String>) -> Result<GhCred> {
    Ok(match kind {
        CRED_APP => GhCred::App {
            app_id: app_id.cloned().context("github.app_id")?,
        },
        CRED_PAT => GhCred::Pat,
        CRED_FINE_GRAINED_PAT => GhCred::FineGrainedPat,
        other => bail!("cred_kind {other:?} is not accepted on GitHub"),
    })
}

/// The adapter for a GitHub host over `transport` (the REST origin). The
/// App private key is parsed here, so a bad key
/// fails at start with a message that never quotes it. No network.
/// `clock` replaces the adapter's clock (tests).
pub fn build(
    cfg: &Config,
    h: &HostConfig,
    transport: Arc<dyn Transport>,
    clock: Option<Clock>,
) -> Result<GhSync> {
    let id = HostId::new(h.id.clone()).map_err(|e| anyhow::anyhow!("host {}: {e}", h.id))?;
    let g = h
        .github
        .as_ref()
        .with_context(|| format!("host {}: [host.github] is required", h.id))?;
    let si = h
        .sync_identity
        .as_ref()
        .with_context(|| format!("host {}: sync_identity is required", h.id))?;
    let deployment = match deployment_of(h).context("github.deployment")? {
        GitHubDeployment::Cloud => Deployment::Cloud,
        GitHubDeployment::Server => Deployment::Server,
    };
    let cred =
        cred_of(&si.cred_kind, g.app_id.as_ref()).with_context(|| format!("host {}", h.id))?;
    if matches!(cred, GhCred::App { .. }) {
        app_key(&h.id, &si.secret)?;
    }
    let sync = IdentityId(IDENTITY.into());
    let mut ids = BTreeMap::new();
    ids.insert(
        sync.clone(),
        GitHubIdentity {
            secret: si.secret.clone(),
            cred: cred.clone(),
            role: GhRole::Sync,
            account_id: None,
        },
    );
    if let Some(hi) = &g.hooks_identity {
        ids.insert(
            IdentityId(HOOKS.into()),
            GitHubIdentity {
                secret: hi.secret.clone(),
                cred: cred_of(&hi.cred_kind, g.app_id.as_ref())
                    .with_context(|| format!("host {}: hooks_identity", h.id))?,
                role: GhRole::Hooks,
                account_id: None,
            },
        );
    }
    for u in &g.user_tokens {
        let n: u64 = u
            .account
            .parse()
            .with_context(|| format!("host {}: user_token account", h.id))?;
        ids.insert(
            IdentityId(format!("user:{}", u.account)),
            GitHubIdentity {
                secret: u.secret.clone(),
                cred: GhCred::UserToken,
                role: GhRole::User,
                account_id: Some(n),
            },
        );
    }
    let defaults = GitHubConfig::default();
    let gcfg = GitHubConfig {
        deployment,
        git_base: git_base_of(h).context("github.git_base")?,
        orgs: g
            .orgs
            .iter()
            .map(|o| GhOrg {
                login: o.login.clone(),
                id: o.id.unwrap_or(0).max(0) as u64,
            })
            .collect(),
        internal_audience: match g.internal_audience {
            None | Some(InternalAudienceConfig::OwningOrg) => InternalAudience::OwningOrg,
            Some(InternalAudienceConfig::Listed) => InternalAudience::Listed,
        },
        downscope_token: g.downscope_token.unwrap_or(true),
        pr_sources: uses_open_pr_sources(h)?,
        rest_per_hour: g.rest_per_hour.unwrap_or(defaults.rest_per_hour),
        per_page: g.page_len.unwrap_or(defaults.per_page),
        user_calls_per_hour: g
            .user_calls_per_hour
            .unwrap_or(defaults.user_calls_per_hour),
        anonymous_public: h.anonymous_public.unwrap_or(false),
        user_listing_denies: g.user_listing_denies,
        ..defaults
    };
    let mut host = GitHubHost::new(id.clone(), transport, ids, gcfg)
        .map_err(|e| anyhow::anyhow!("host {}: {e}", h.id))?;
    if let Some(c) = clock {
        host = host.with_clock(c);
    }
    let record = CredentialRecord {
        id: sync.clone(),
        host: id.clone(),
        role: IdentityRole::Sync,
        principal: None,
        kind: match cred {
            GhCred::App { .. } => CredKind::GitHubApp,
            GhCred::FineGrainedPat => CredKind::FineGrainedPat,
            _ => CredKind::Pat,
        },
        secret: si.secret.clone(),
        scopes: vec![],
        expires_at: None,
    };
    Ok(GhSync {
        host,
        identity: Identity { id: sync, host: id },
        record,
        max_staleness: Duration::from_secs(cfg.max_staleness_s(&h.id).max(1)),
        state: Mutex::new(GhState::default()),
        pending_withdrawal: Mutex::default(),
    })
}

fn gh(hs: &HostSync) -> Option<&GhSync> {
    match &hs.adapter {
        Adapter::GitHub(g) => Some(g.as_ref()),
        _ => None,
    }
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

fn ms(d: Duration) -> i64 {
    i64::try_from(d.as_millis()).unwrap_or(i64::MAX)
}

/// The PR sources of a GitHub host (§6.5, OD15); `None` for other hosts.
pub fn pr_sources(hs: &HostSync) -> Option<&dyn PrSources> {
    gh(hs).map(|g| g as &dyn PrSources)
}

/// Open-PR source branches through the adapter's `list_prs`: same-repo
/// heads only (a fork's head is never a source). An incomplete listing is
/// unknown, never empty; a failed one is the reconciler's "unknown".
impl PrSources for GhSync {
    fn open_pr_sources(&self, repo: &RepoMeta) -> Result<Option<Vec<String>>, HostError> {
        let p = block_on(self.host.list_prs(&self.identity, &repo.key.repo, None))?;
        if p.next.is_some() {
            return Ok(None);
        }
        Ok(Some(
            p.items
                .into_iter()
                .filter(|m| m.same_repo)
                .map(|m| m.source_ref)
                .collect(),
        ))
    }
}

/// One repository read with the cached installation token (never a
/// mint): the name in `url` still answers with the repo's id, owned by a
/// pinned organisation.
impl GitLocation for GhSync {
    fn confirm_location(&self, repo: &RepoMeta, url: &str) -> Result<(), HostError> {
        block_on(self.host.confirm_git_location(&self.identity, repo, url))
    }
}

/// Seed the adapter's repo locations from the store before the first
/// listing after a (re)start (§6.3), so a transfer made while the daemon
/// was down is still seen and per-repo calls can be addressed. Returns how
/// many were seeded; a no-op for other hosts.
pub fn seed(store: &Store, hs: &HostSync) -> Result<usize> {
    let Some(g) = gh(hs) else {
        return Ok(0);
    };
    let (mut n, mut rejected) = (0usize, 0usize);
    for r in store.repos_for_host(hs.id())? {
        if r.state == RepoState::Gone {
            continue;
        }
        let m = RepoMeta {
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
        if g.host.remember(&m) {
            n += 1;
        } else {
            rejected += 1;
        }
    }
    info(
        hs,
        "github_seeded",
        &[
            ("repos", Value::from(n)),
            ("rejected", Value::from(rejected)),
        ],
    );
    Ok(n)
}

/// Apply the transfers the adapter saw (§6.3), right after the inventory
/// and before any fetch: a transfer between configured organisations
/// resets an `active` or `quarantined` repo's permissions to `pending`
/// (the new organisation's base permission and teams apply, F17). Moved
/// repos, and repos a repository call found renamed or answered by
/// another repository, are queued for a targeted permission sync.
pub fn moves(store: &mut Store, hs: &HostSync) -> Result<()> {
    let Some(g) = gh(hs) else {
        return Ok(());
    };
    let now = UnixMillis::now();
    let mut queue = Vec::new();
    for ev in g.host.take_moves() {
        let RepoEvent::Transferred { repo, from, to } = &ev else {
            continue;
        };
        let Some(rec) = store.repo(repo)? else {
            continue;
        };
        if rec.state == RepoState::Gone {
            continue;
        }
        if matches!(rec.state, RepoState::Active | RepoState::Quarantined) {
            // Through `suspended`, which resets the permissions to pending
            // and withholds older user-scope grants; then back.
            store.set_repo_state(repo, RepoState::Suspended, "transferred", now)?;
            store.set_repo_state(repo, rec.state, "transferred", now)?;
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
        queue.push(repo.clone());
    }
    for r in g.host.take_refresh() {
        queue.push(RepoKey::new(hs.id().clone(), r));
    }
    g.state.lock().expect("github state").targeted.extend(queue);
    Ok(())
}

/// Before **every** `lp.tick` (§5.5, R11): validate the credential once
/// (it learns a PAT's git username; retried every [`VALIDATE_RETRY`] until
/// accepted), then make sure every organisation's installation token has
/// at least 30 min of life. Failures are logged, never fatal: the adapter's
/// git credential then refuses an expiring or missing token for that
/// organisation (fail closed), and the next attempt waits
/// [`REFRESH_RETRY`]. A no-op for other hosts.
pub fn refresh_tokens(hs: &HostSync) {
    let Some(g) = gh(hs) else {
        return;
    };
    let now = UnixMillis::now().0;
    let mut st = g.state.lock().expect("github state");
    if !st.validated && now >= st.validate_after {
        match block_on(g.host.validate_credential(&g.record)) {
            Ok(r) if r.accepted => {
                st.validated = true;
                for w in &r.warnings {
                    warn(
                        hs,
                        "github_credential_warning",
                        &[("warning", Value::from(w.as_str()))],
                    );
                }
            }
            Ok(r) => {
                st.validate_after = now.saturating_add(ms(VALIDATE_RETRY));
                warn(
                    hs,
                    "github_credential_rejected",
                    &[("rejections", Value::from(r.rejections.join("; ")))],
                );
            }
            Err(e) => {
                st.validate_after = now.saturating_add(ms(VALIDATE_RETRY));
                warn(
                    hs,
                    "github_credential_rejected",
                    &[("error", Value::from(e.to_string()))],
                );
            }
        }
    }
    if now >= st.refresh_after {
        match block_on(g.host.refresh_tokens_by_org(&g.identity)) {
            Ok(failures) if failures.is_empty() => {}
            Ok(failures) => {
                st.refresh_after = now.saturating_add(ms(REFRESH_RETRY));
                for (org, error) in failures {
                    warn(
                        hs,
                        "github_token_refresh_failed",
                        &[
                            ("org", Value::from(org)),
                            ("error", Value::from(error.to_string())),
                        ],
                    );
                }
            }
            Err(error) => {
                st.refresh_after = now.saturating_add(ms(REFRESH_RETRY));
                warn(
                    hs,
                    "github_token_refresh_failed",
                    &[("error", Value::from(error.to_string()))],
                );
            }
        }
    }
}

fn now_s() -> f64 {
    UnixMillis::now().0 as f64 / 1000.0
}

/// Learned limits and throttle signals of the adapter, into the loop's
/// budget (they can only lower a limit, §8).
fn absorb(g: &GhSync, budget: &mut Budget) {
    github::apply_limit_signals(budget, &g.host.drain_limit_signals());
    for (b, d) in g.host.drain_throttle() {
        budget.throttle(&b, d.unwrap_or(github::BACKOFF_START), now_s());
    }
}

/// Charge one repo's permission sync ([`PERM_CALLS_PER_REPO`] REST calls)
/// to the loop's budget. `false`: refused (or malformed); the round ends.
fn charge(g: &GhSync, budget: &mut Budget) -> bool {
    let cost = Cost(
        g.host
            .cost(&Op::SyncPermsRepo)
            .0
            .into_iter()
            .map(|(b, a)| {
                let want = a * PERM_CALLS_PER_REPO;
                let cap = budget.limit(&b).unwrap_or(want);
                (b, want.min(cap))
            })
            .collect(),
    );
    matches!(
        budget.try_charge(Tier::PermSweep, &cost, now_s()),
        Ok(Ok(()))
    )
}

/// What one per-repo read did.
enum Read {
    Snap(PermSnapshot),
    /// `PermsUnreadable`: the repo is now `unsynced`.
    Unreadable,
    /// `Throttled`: the round stops.
    Throttled,
    Failed,
}

/// How wide a visibility's audience is: public (everyone, or every
/// authenticated user) over internal (members) over private (rows only).
fn breadth(v: Visibility) -> u8 {
    match v {
        Visibility::Public => 2,
        Visibility::Internal => 1,
        Visibility::Private | Visibility::Limited => 0,
    }
}

fn read_repo(store: &mut Store, hs: &HostSync, g: &GhSync, r: &RepoRecord) -> Result<Read> {
    Ok(
        match block_on(g.host.sync_perms_repo(&hs.identity, &r.key.repo)) {
            Ok(s) => {
                // The audience is dated by the listing row (§7.3, L8): a
                // read wider than the stored (listed) visibility is not
                // committed, or a public window the inventory never saw
                // would outlive the repo turning private again (the next
                // listing equals the store, so nothing resets it). It
                // waits for the inventory, which resets the permissions
                // when the visibility really changed. A narrower read
                // commits (it only takes readers away).
                let listed = store.repo(&r.key)?.map(|x| x.visibility);
                match (s.visibility, listed) {
                    (Some(read), Some(listed)) if breadth(read) <= breadth(listed) => Read::Snap(s),
                    (read, listed) => {
                        warn(
                            hs,
                            "perm_visibility_ahead_of_listing",
                            &[
                                ("repo", Value::from(r.repo_id.as_str())),
                                ("read", Value::from(read.map(|v| v.as_str()))),
                                ("listed", Value::from(listed.map(|v| v.as_str()))),
                            ],
                        );
                        Read::Failed
                    }
                }
            }
            Err(e) if e.class() == ErrorClass::PermsUnreadable => {
                warn(
                    hs,
                    "perm_repo_unreadable",
                    &[("repo", Value::from(r.repo_id.as_str()))],
                );
                if matches!(r.state, RepoState::Active | RepoState::Quarantined) {
                    store.set_repo_state(
                        &r.key,
                        RepoState::Unsynced,
                        "permissions unreadable",
                        UnixMillis::now(),
                    )?;
                }
                Read::Unreadable
            }
            Err(e) if e.class() == ErrorClass::Throttled => {
                warn(
                    hs,
                    "perm_round_throttled",
                    &[
                        ("repo", Value::from(r.repo_id.as_str())),
                        ("error", Value::from(e.to_string())),
                    ],
                );
                Read::Throttled
            }
            Err(e) => {
                warn(
                    hs,
                    "perm_repo_failed",
                    &[
                        ("repo", Value::from(r.repo_id.as_str())),
                        ("error", Value::from(e.to_string())),
                    ],
                );
                Read::Failed
            }
        },
    )
}

/// Unsynced repos whose snapshot just committed: `active` again (their
/// permissions are what was just committed).
fn back_to_active(store: &mut Store, keys: &[RepoKey]) -> Result<()> {
    for k in keys {
        if store
            .repo(k)?
            .is_some_and(|r| r.state == RepoState::Unsynced)
        {
            store.set_repo_state(
                k,
                RepoState::Active,
                "permissions readable again",
                UnixMillis::now(),
            )?;
        }
    }
    Ok(())
}

/// One permission round of a GitHub host (module docs; §7.4, §12.3).
pub fn round(
    store: &mut Store,
    hs: &HostSync,
    g: &GhSync,
    repo_due: bool,
    user_due: bool,
    budget: &mut Budget,
    stop: &AtomicBool,
) -> Result<()> {
    // Before any read of this round: a rotation that starts in this round
    // starts here, so the targeted reads it counts are not older than its
    // start (R7).
    let round_start = UnixMillis::now();
    flush_withdrawal(store, hs, g)?;
    // Member lists are read again in every round (R4).
    g.host.begin_perm_round();
    moves(store, hs)?;
    absorb(g, budget);
    let live: BTreeMap<RepoKey, RepoRecord> = store
        .repos_for_host(hs.id())?
        .into_iter()
        .filter(|r| r.state != RepoState::Gone)
        .map(|r| (r.key.clone(), r))
        .collect();
    let discovered = g.host.take_discovered();
    if !discovered.is_empty() {
        info(
            hs,
            "discovery_hints",
            &[("repos", Value::from(discovered.len()))],
        );
    }

    // 1. Targeted: moved and refreshed repos, then repos still pending.
    let mut queue: Vec<RepoKey> =
        std::mem::take(&mut g.state.lock().expect("github state").targeted)
            .into_iter()
            .collect();
    for r in live.values() {
        if r.state == RepoState::Active
            && r.perm_state == PermState::Pending
            && !queue.contains(&r.key)
        {
            queue.push(r.key.clone());
        }
    }
    let mut stopped = false;
    let mut deferred = Vec::new();
    let mut snaps = Vec::new();
    let mut read_now = BTreeSet::new();
    for (i, k) in queue.into_iter().enumerate() {
        let Some(r) = live.get(&k) else {
            continue;
        };
        if stopped || i >= TARGETED_MAX || stop.load(Ordering::SeqCst) || !charge(g, budget) {
            stopped = stopped || i < TARGETED_MAX;
            deferred.push(k);
            continue;
        }
        match read_repo(store, hs, g, r)? {
            Read::Snap(s) => {
                read_now.insert(k);
                snaps.push(s);
            }
            Read::Unreadable => {
                read_now.insert(k);
            }
            Read::Throttled => {
                stopped = true;
                deferred.push(k);
            }
            Read::Failed => {}
        }
    }
    g.state
        .lock()
        .expect("github state")
        .targeted
        .extend(deferred);
    if !snaps.is_empty() {
        // Not a sweep: the host's permission freshness does not advance.
        let a = crate::engine::assess_round(store, &snaps)?;
        let now = UnixMillis::now();
        for s in &snaps {
            store.commit_perm_snapshot(s, &a, None, now)?;
        }
        let keys: Vec<RepoKey> = snaps.iter().filter_map(snap_repo).collect();
        back_to_active(store, &keys)?;
    }

    // 2. The rotation, oldest snapshot first, charged to the budget.
    if repo_due && !stopped {
        rotation_step(store, hs, g, &live, &read_now, round_start, budget, stop)?;
    }
    // Repository reads above may have seen transfers or renames.
    moves(store, hs)?;
    absorb(g, budget);
    if user_due {
        users(store, hs, g)?;
    }
    Ok(())
}

fn snap_repo(s: &PermSnapshot) -> Option<RepoKey> {
    match &s.scope {
        SnapshotScope::Repo { repo } => Some(repo.clone()),
        _ => None,
    }
}

#[allow(clippy::too_many_arguments)]
fn rotation_step(
    store: &mut Store,
    hs: &HostSync,
    g: &GhSync,
    live: &BTreeMap<RepoKey, RepoRecord>,
    read_now: &BTreeSet<RepoKey>,
    round_start: UnixMillis,
    budget: &mut Budget,
    stop: &AtomicBool,
) -> Result<()> {
    let mut rot = {
        let mut st = g.state.lock().expect("github state");
        st.rotation.take().unwrap_or_else(|| Rotation {
            started: round_start,
            want: live.keys().cloned().collect(),
            done: BTreeSet::new(),
        })
    };
    // Read by the targeted pass of this round (after the rotation began:
    // a new rotation starts at the round's start).
    rot.done.extend(read_now.iter().cloned());
    let mut order: Vec<(i64, RepoKey)> = Vec::new();
    for k in live.keys().filter(|k| !rot.done.contains(*k)) {
        let t = store
            .current_snapshot(&SnapshotScope::Repo { repo: k.clone() })?
            .map_or(i64::MIN, |s| s.as_of.0);
        order.push((t, k.clone()));
    }
    order.sort();
    let mut snaps = Vec::new();
    let mut ended = None;
    for (_, k) in order {
        if stop.load(Ordering::SeqCst) {
            ended = Some("stopped");
            break;
        }
        if !charge(g, budget) {
            ended = Some("budget");
            break;
        }
        match read_repo(store, hs, g, &live[&k])? {
            Read::Snap(s) => {
                rot.done.insert(k);
                snaps.push(s);
            }
            Read::Unreadable => {
                // Read: the answer is "nobody" (unsynced, disclosed). It
                // counts toward the rotation, as on ADO, or one unreadable
                // repo would freeze the host's freshness for good.
                rot.done.insert(k);
            }
            Read::Throttled => {
                ended = Some("throttled");
                break;
            }
            Read::Failed => {}
        }
    }
    let mut complete = true;
    for k in &rot.want {
        if rot.done.contains(k) {
            continue;
        }
        if store.repo(k)?.is_some_and(|r| r.state != RepoState::Gone) {
            complete = false;
            break;
        }
    }
    crate::engine::commit_repo_sweep(
        store,
        hs,
        &snaps,
        rot.started,
        crate::engine::Coverage::complete(complete),
    )?;
    let keys: Vec<RepoKey> = snaps.iter().filter_map(snap_repo).collect();
    back_to_active(store, &keys)?;
    let elapsed =
        Duration::from_millis(UnixMillis::now().0.saturating_sub(rot.started.0).max(0) as u64);
    if let Some(why) = ended {
        info(
            hs,
            "github_rotation_paused",
            &[
                ("reason", Value::from(why)),
                ("read", Value::from(rot.done.len())),
                ("of", Value::from(rot.want.len())),
            ],
        );
    }
    if elapsed > g.max_staleness {
        warn(
            hs,
            "github_rotation_exceeds_staleness",
            &[
                ("rotation_s", Value::from(elapsed.as_secs())),
                ("max_staleness_s", Value::from(g.max_staleness.as_secs())),
                ("complete", Value::from(complete)),
            ],
        );
    }
    let mut st = g.state.lock().expect("github state");
    if complete {
        st.last_rotation = Some(elapsed);
        info(
            hs,
            "github_rotation_done",
            &[
                ("repos", Value::from(rot.done.len())),
                ("rotation_s", Value::from(elapsed.as_secs())),
            ],
        );
    } else {
        st.rotation = Some(rot);
    }
    Ok(())
}

/// Recover a local withdrawal write in the live host loop, before another
/// inventory or permission read. Propagate unrelated or persistent errors
/// so a permanently unwritable store still stops the daemon.
pub(crate) fn retry_withdrawal(
    store: &mut Store,
    hs: &HostSync,
    stop: &AtomicBool,
    mut error: anyhow::Error,
) -> Result<()> {
    let Some(g) = gh(hs) else {
        return Err(error);
    };
    if !g.withdrawal_pending() {
        return Err(error);
    }
    warn(hs, "github_user_withdrawal_retry", &[]);
    for seconds in [1, 2, 4, 8, 16] {
        crate::sync::sleep_unless(stop, Duration::from_secs(seconds));
        if stop.load(Ordering::SeqCst) {
            return Err(error);
        }
        match flush_withdrawal(store, hs, g) {
            Ok(()) => return Ok(()),
            Err(next) => error = next,
        }
    }
    Err(error.context("persisting GitHub user grant withdrawal after retries"))
}

/// Keep the observed rejection pending until both suspension preservation
/// and the empty snapshot commit succeed. The lock covers local writes only.
fn flush_withdrawal(store: &mut Store, hs: &HostSync, g: &GhSync) -> Result<()> {
    let mut pending = g.pending_withdrawal.lock().expect("github withdrawal");
    let Some(evidence) = pending.as_ref() else {
        return Ok(());
    };
    write_withdrawal(store, hs, evidence)?;
    *pending = None;
    Ok(())
}

fn write_withdrawal(store: &mut Store, hs: &HostSync, evidence: &Withdrawal) -> Result<()> {
    let scope = SnapshotScope::User {
        account: evidence.account.clone(),
    };
    if let Some(cur) = store.current_snapshot(&scope)?
        && (cur.complete || !cur.grants.is_empty())
    {
        let now = UnixMillis::now();
        let withdrawal = PermSnapshot {
            scope,
            as_of: now.max(UnixMillis(cur.as_of.0.saturating_add(1))),
            granularity: Granularity::Repo,
            grants: vec![],
            visibility: None,
            complete: false,
            lossy: vec![LossReason::Other(evidence.reason.into())],
            identity: evidence.identity.clone(),
        };
        crate::engine::keep_suspensions(store, std::iter::once(&withdrawal), USER_DENY)?;
        let assessment = assess(&GuardConfig::default(), &SweepObservation::default());
        store.commit_perm_snapshot(&withdrawal, &assessment, None, now)?;
        warn(
            hs,
            "user_grants_retracted",
            &[
                ("users", Value::from(1)),
                ("reason", Value::from(evidence.reason)),
            ],
        );
    }
    Ok(())
}

/// R124 B1, with Bitbucket Cloud's rule for an account with no delegated
/// token (R78 B3): its access is the repo sweep's alone (the effective
/// collaborator listing, §7.1), so the user source grants nothing, and
/// that is known from the config, not read from the host. Such an account
/// gets a complete, empty user snapshot each user round, committed by the
/// perms identity outside the guard, so the view stops reporting it "not
/// yet probed" (every enrolled member is such an account: a delegated
/// token is config-only). Only when its current user snapshot is none or
/// an earlier one of these, and its scope owns no suspension: any other
/// current snapshot (from a token since removed or rejected) keeps the
/// withdrawal path and its disclosure. Returns whether it committed one.
fn sweep_only_snapshot(store: &mut Store, hs: &HostSync, account: &HostAccount) -> Result<bool> {
    let scope = SnapshotScope::User {
        account: account.clone(),
    };
    let cur = store.current_snapshot(&scope)?;
    let ours = cur.as_ref().is_none_or(|c| {
        c.complete && c.grants.is_empty() && c.lossy.is_empty() && c.identity == hs.identity.id
    });
    if !ours || !store.suspensions_owned_by(&scope)?.is_empty() {
        return Ok(false);
    }
    let now = UnixMillis::now();
    let snap = PermSnapshot {
        scope,
        as_of: cur
            .as_ref()
            .map_or(now, |c| now.max(UnixMillis(c.as_of.0.saturating_add(1)))),
        granularity: Granularity::Repo,
        grants: vec![],
        visibility: None,
        complete: true,
        lossy: vec![],
        identity: hs.identity.id.clone(),
    };
    // Not an observation of the host: nothing for the guard to doubt.
    let a = assess(&GuardConfig::default(), &SweepObservation::default());
    store.commit_perm_snapshot(&snap, &a, None, now)?;
    Ok(true)
}

/// User-centric sync of every linked account with a delegated token and
/// its deny evidence (§7.5, §7.6), with the Bitbucket Cloud round's rules
/// (`engine::bbc_users`): suspensions written before the listing's
/// snapshot commits, kept across incomplete listings, and a one-time
/// retraction of user-scope grants when a delegated token leaves the config
/// or GitHub rejects that identity.
fn users(store: &mut Store, hs: &HostSync, g: &GhSync) -> Result<()> {
    let started = UnixMillis::now();
    let mut snaps = Vec::new();
    let mut sweep_only = 0usize;
    for acct in &crate::engine::round_accounts(store, hs, started)? {
        let account = HostAccount {
            host: hs.id().clone(),
            account: acct.clone(),
        };
        let (reason, evidence_identity) = if let Some(identity) = g.host.user_identity(acct) {
            let handle = UserCredHandle {
                identity,
                account: account.clone(),
            };
            match block_on(g.host.sync_perms_user(&handle)) {
                Ok(snapshot) => {
                    snaps.push(snapshot);
                    continue;
                }
                Err(error) => {
                    crate::engine::user_failed(hs, acct, &error);
                    if !matches!(error, HostError::CredentialFailure { ref identity, .. } if *identity == handle.identity)
                    {
                        continue;
                    }
                    (USER_TOKEN_REJECTED, handle.identity)
                }
            }
        } else {
            if sweep_only_snapshot(store, hs, &account)? {
                sweep_only += 1;
                continue;
            }
            (USER_TOKEN_REMOVED, hs.identity.id.clone())
        };
        // One sync loop owns this host. A failed flush stops the round, so
        // there can only be one pending withdrawal. Retry before any later
        // permission read, independent of GitHub availability.
        let evidence = Withdrawal {
            account,
            reason,
            identity: evidence_identity,
        };
        if let Err(error) = write_withdrawal(store, hs, &evidence) {
            *g.pending_withdrawal.lock().expect("github withdrawal") = Some(evidence);
            return Err(error);
        }
    }
    if sweep_only > 0 {
        info(hs, "user_sweep_only", &[("users", Value::from(sweep_only))]);
    }
    if g.host.user_listing_denies() && !snaps.is_empty() {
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
            let deny = deny_evidence(&g.host, s, &current);
            let since = UnixMillis(s.as_of.0.saturating_add(1));
            let mut suspended = 0usize;
            for repo in &deny {
                if store.suspend_grant(&s.scope, repo, &subject, USER_DENY, since, now)? {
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
    crate::engine::keep_suspensions(store, snaps.iter(), USER_DENY)?;
    crate::engine::commit_user_snaps(store, hs, &snaps, started)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn links_are_canonical_numeric_ids() {
        assert!(valid_link("583231"));
        for bad in ["0", "-1", "+5", "05", "octocat", "", "1.0", " 5"] {
            assert!(!valid_link(bad), "{bad}");
        }
    }

    #[test]
    fn origins() {
        assert!(bare_https_origin("https://api.github.com"));
        assert!(bare_https_origin("https://ghe.example.test/"));
        assert!(!bare_https_origin("https://ghe.example.test/api/v3"));
        assert!(!bare_https_origin("http://ghe.example.test"));
    }
}
