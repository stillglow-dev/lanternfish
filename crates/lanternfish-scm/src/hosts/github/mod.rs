//! The GitHub adapter: GitHub.com organisations and GitHub Enterprise
//! Server, one kind with the deployment configured (`docs/design/
//! scm-github.md`; cited `§n`). Slice 1: the client core, credentials,
//! inventory, PR sources and the git credential. Slice 2: permissions
//! ([`perms`]: the bracketed collaborator read, the audience table,
//! user-centric listings, deny evidence) and webhooks ([`hooks`]).
//!
//! - **Transport** (§4.2): REST through the [`Transport`] seam,
//!   `Authorization: Bearer` only, with `Accept: application/vnd.github+json`,
//!   the pinned `X-GitHub-Api-Version: 2022-11-28` and a `User-Agent` on
//!   every request. GHES paths carry `/api/v3` (F3).
//! - **Organisations are configured and pinned by id** for every credential
//!   kind (§4.4, R3): the configured id is checked against `GET /orgs/{org}`
//!   at the start of each organisation's listing, against the
//!   installation's `account.id` at every token mint, and against every
//!   row's `owner.id`. A renamed and re-registered login fails as
//!   `Protocol`.
//! - **Paging guard** (§4.3): the `link` header is never followed. Its
//!   `next` only says that another page exists; it must name the configured
//!   origin (and `/api/v3` on a server) and `page = n + 1`, and the adapter
//!   builds page `n + 1` from its own path. An empty page with `next`, an
//!   id seen twice, a `total_count` that moves or disagrees with the rows,
//!   the page cap, or any failure mid-sequence fails the whole listing.
//!   None of these ever yields a shorter list.
//! - **Names are never trusted** (§4.4): REST paths use `/{org}/{name}` from
//!   the last listing, so every repository answer must echo the expected
//!   id; a redirect on a repository call (a 3xx response from a replay, or
//!   `TransportError::Refused("redirect…")` from the real transport) means
//!   "moved": `Transient` and an inventory refresh, never "gone" (R6).
//! - **Rate limits** (§8): `x-ratelimit-*` headers can only lower what the
//!   adapter believes; a rate-limited answer blocks that credential's
//!   calls (no network) until the reset, `retry-after` (capped at 1 h) or a
//!   60 s backoff doubling to 15 min. A reset more than 65 min ahead is
//!   clamped, a learned limit below 60/h ignored. No ETag cache (R10): a
//!   304 is `Protocol`.
//! - **App tokens** (§5.3–§5.5): a JWT signed with the App key reads the
//!   organisation's installation and mints an hourly installation token,
//!   narrowed to read-only permissions by default, cached per organisation
//!   in memory, replaced below 30 min of life and refused for git below
//!   15 min. A 401 re-mints once before it is classified.

mod auth;
pub mod hooks;
mod lookup;
pub mod perms;
pub mod wire;

pub use auth::{AppKey, InstallToken, MAX_TOKEN_LIFE, REFUSE_BELOW, REPLACE_BELOW};
pub use hooks::{DeliveryStats, HOOK_SIGNATURE_HEADER, MIN_SECRET_LEN, verifier};
pub use perms::{RepoGrants, deny_evidence, loss};

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde::de::DeserializeOwned;

use crate::caps::{HostCaps, HostKind, Transport as GitTransport};
use crate::cost::{Bucket, BucketKind, Budget, Cost, LimitSource};
use crate::cred::{CredKind, CredentialRecord, CredentialReport, IdentityRole, Secret, SecretRef};
use crate::error::{BucketId, Classified, HostError, Observation, RequestContext, ResourceRef};
use crate::gitx::GitCred;
use crate::host::{
    BoxFut, CodeHost, Delivery, GitRemote, GroupSnapshot, Hint, Identity, Op, Page, PageToken,
    PrMeta, ReceiverTarget, RefAccess, SubHealth, SubScope, Subscription, ThrottleSignals,
    UserCredHandle, Watermark,
};
use crate::hosts::bbcloud::wire::{split_query, split_url};
use crate::hosts::bbdc::wire::base64;
use crate::hosts::gitea::wire::parse_rfc3339;
use crate::http::{HeaderValue, Method, Request, Response, Transport, TransportError, origin_of};
use crate::model::{
    HostAccount, HostGroup, HostId, HostRepoId, IdentityId, PermSnapshot, RepoEvent, RepoKey,
    RepoMeta, UnixMillis, valid_ref_name,
};
use wire::{
    ACCEPT, API_VERSION, MAX_PER_PAGE, SERVER_PREFIX, USER_AGENT, WAccessToken, WInstallation,
    WInstallationRepos, WOrg, WPull, WRepo, WUser, api_version_unsupported, error_text, link_next,
    perm_rank, rate_limited, spammed, valid_org_login, valid_repo_name,
};

/// REST bucket: every REST call of the sync identity (§8).
pub const REST: &str = "rest";
/// Per-minute REST bucket, below the 900 points/min per endpoint (F51).
pub const REST_MINUTE: &str = "rest-minute";
/// Git bucket (no git limit is documented for GitHub.com, ND).
pub const GIT: &str = "git";
/// Host-wide git concurrency bucket.
pub const GIT_CONCURRENCY: &str = "git-concurrency";
/// Delegated-user REST bucket (§7.5); a throttle on one user's token is
/// recorded as `user-rest:<identity>`.
pub const USER_REST: &str = "user-rest";
/// Throttles on App-JWT calls are recorded as `app-jwt:<identity>` (not a
/// loop bucket, §8).
pub const APP_JWT: &str = "app-jwt";

/// Client-side metering target: 80 % of the hourly limit [T].
pub const TARGET: f64 = 0.8;
/// The documented hourly limit of a user or an installation (F43, F50).
pub const REST_PER_HOUR: f64 = 5000.0;
/// The largest configurable limit (GHEC installations, F43).
pub const MAX_REST_PER_HOUR: f64 = 15_000.0;
/// Learned limits below this are ignored (hostile-header hardening, §8).
pub const MIN_LEARNED_PER_HOUR: f64 = 60.0;
/// GET points per minute the adapter allows itself (F51: 900) [T].
pub const REST_PER_MINUTE: f64 = 600.0;
/// Points a write costs against the per-minute limit (F51).
pub const WRITE_POINTS: f64 = 5.0;
/// Git operations per hour, client side [T].
pub const GIT_PER_HOUR: f64 = 3600.0;
/// A delegated user's share of their own hourly allowance [T] (§8).
pub const USER_REST_PER_HOUR: f64 = 50.0;

/// A reset further ahead than this is clamped (§8) [T].
pub const MAX_RESET_AHEAD: Duration = Duration::from_secs(65 * 60);
/// `retry-after` is capped at this (§8) [T].
pub const MAX_RETRY_AFTER: Duration = Duration::from_secs(3600);
/// Backoff for a rate-limited answer with no guidance (F53) [T].
pub const BACKOFF_START: Duration = Duration::from_secs(60);
/// The backoff doubles up to this [T].
pub const BACKOFF_MAX: Duration = Duration::from_secs(15 * 60);
/// The git location check (§5.5) reads with the cached installation token
/// only while it has at least this much life left [T].
pub const CHECK_MIN_LEFT: Duration = Duration::from_secs(60);

/// Git username for installation tokens over HTTPS (F40).
pub const APP_GIT_USER: &str = "x-access-token";

/// Where the host runs (§4.1).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Deployment {
    /// GitHub.com (or a GHE.com origin given explicitly): no path prefix.
    Cloud,
    /// GitHub Enterprise Server: REST under `/api/v3`.
    Server,
}

/// Who reads an internal repository (§7.3, OD5): the owning
/// organisation's members (read once per permission round) plus the listed
/// rows, or only the listed rows. Also decides whether `members: read` is
/// required of an App (R14).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InternalAudience {
    OwningOrg,
    Listed,
}

/// A configured organisation: login and pinned id (§4.4, R3).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GhOrg {
    pub login: String,
    pub id: u64,
}

/// What an identity is used for (§5.1). Adapter-local: the store's
/// [`IdentityRole`] only knows sync vs user.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum GhRole {
    /// Inventory, permissions, PRs, git.
    Sync,
    /// Organisation hook management (slice 2).
    Hooks,
    /// A user's own delegated token (slice 2).
    User,
}

/// The credential behind an identity (§5.2).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GhCred {
    /// A GitHub App: the secret is the PEM private key; `app_id` is the
    /// client id or the numeric app id (the JWT `iss`).
    App { app_id: String },
    /// A classic personal access token.
    Pat,
    /// A fine-grained personal access token (one organisation).
    FineGrainedPat,
    /// A user's delegated token (GitHub App user access token).
    UserToken,
}

impl GhCred {
    fn kind(&self) -> CredKind {
        match self {
            Self::App { .. } => CredKind::GitHubApp,
            Self::Pat => CredKind::Pat,
            Self::FineGrainedPat => CredKind::FineGrainedPat,
            Self::UserToken => CredKind::OAuth,
        }
    }
}

/// A credential the adapter may act with.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GitHubIdentity {
    pub secret: SecretRef,
    pub cred: GhCred,
    pub role: GhRole,
    /// The numeric account id a user token must belong to.
    pub account_id: Option<u64>,
}

/// Adapter configuration.
#[derive(Debug, Clone)]
pub struct GitHubConfig {
    pub deployment: Deployment,
    /// The git origin; clone URLs are built on it (§4.1).
    pub git_base: String,
    /// Organisations to index, with their pinned ids (never discovered).
    pub orgs: Vec<GhOrg>,
    pub internal_audience: InternalAudience,
    /// Mint installation tokens with read-only permissions (§5.3, OD10).
    pub downscope_token: bool,
    /// A policy uses `open_pr_sources`: the App needs `pull_requests: read`.
    pub pr_sources: bool,
    /// The sync identity's hourly REST limit (60..=15000).
    pub rest_per_hour: f64,
    pub git_per_hour: f64,
    /// `per_page` (1..=100; tests use small pages).
    pub per_page: u32,
    /// Pages per listing before it fails (never truncates).
    pub max_pages: u32,
    pub user_calls_per_hour: u32,
    /// GHES only (OD6, R8): the operator states the instance is not in
    /// private mode, so public repositories are anonymous. Refused on
    /// `cloud`, where public is always anonymous.
    pub anonymous_public: bool,
    /// Complete user listings may raise deny evidence on private
    /// repositories (§7.6). Off by default until live Q5 (R9, OD13).
    pub user_listing_denies: bool,
}

impl Default for GitHubConfig {
    fn default() -> Self {
        Self {
            deployment: Deployment::Cloud,
            git_base: "https://github.com".into(),
            orgs: Vec::new(),
            internal_audience: InternalAudience::OwningOrg,
            downscope_token: true,
            pr_sources: false,
            rest_per_hour: REST_PER_HOUR,
            git_per_hour: GIT_PER_HOUR,
            per_page: MAX_PER_PAGE,
            max_pages: 2000,
            user_calls_per_hour: USER_REST_PER_HOUR as u32,
            anonymous_public: false,
            user_listing_denies: false,
        }
    }
}

/// A rate-limit fact from response headers; the daemon applies it with
/// [`apply_limit_signals`].
#[derive(Debug, Clone, PartialEq)]
pub struct LimitSignal {
    pub bucket: BucketId,
    /// `x-ratelimit-limit` (per hour), already at least
    /// [`MIN_LEARNED_PER_HOUR`].
    pub limit: f64,
}

/// Apply header-learned limits: each can only lower the effective limit
/// (the 80 % target applies to the learned value too).
pub fn apply_limit_signals(budget: &mut Budget, signals: &[LimitSignal]) {
    for s in signals {
        budget.learn_limit(&s.bucket, s.limit * TARGET);
    }
}

/// Milliseconds since the epoch; injectable for tests.
#[derive(Clone)]
pub struct Clock(Arc<dyn Fn() -> i64 + Send + Sync>);

impl Clock {
    pub fn system() -> Self {
        Self(Arc::new(|| UnixMillis::now().0))
    }
    pub fn fixed(f: impl Fn() -> i64 + Send + Sync + 'static) -> Self {
        Self(Arc::new(f))
    }
    fn now(&self) -> i64 {
        (self.0)()
    }
}

impl std::fmt::Debug for Clock {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Clock")
    }
}

/// What the adapter remembers per repository id.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Rec {
    /// Index into [`GitHubConfig::orgs`].
    org: usize,
    name: String,
}

/// What the rate state knows about one credential scope (§8).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct RateState {
    blocked_until: i64,
    backoff_ms: i64,
}

impl Default for RateState {
    fn default() -> Self {
        Self {
            blocked_until: 0,
            backoff_ms: BACKOFF_START.as_millis() as i64,
        }
    }
}

/// The rate state a call reads and writes (see `GitHubHost::scope`).
#[derive(Debug, Clone, PartialEq, Eq)]
struct RateScope {
    /// The fail-fast key (`install:<org>`, `jwt:<id>`, `token:<id>`).
    key: String,
    /// Where its throttles are recorded.
    bucket: BucketId,
    /// The sync identity's `rest` bucket: header-learned limits apply.
    sync: bool,
}

/// Which credential authenticates a call.
#[derive(Debug, Clone)]
enum Auth {
    /// The sync identity for one organisation: its installation token
    /// (App) or the PAT.
    Org(IdentityId, usize),
    /// The App JWT of an identity.
    Jwt(IdentityId),
    /// The identity's own token (a PAT, or a user's delegated token).
    Own(IdentityId),
    /// An explicit installation token of an organisation (validation's
    /// narrowed token); it shares the installation's rate state.
    Token(usize, Secret),
}

#[derive(Debug, Clone, Copy, Default)]
struct Flags {
    perm_endpoint: bool,
    /// A redirect means "moved" (a repository-scoped call).
    repo_scoped: bool,
    /// Bypass the fail-fast block (the token mint itself).
    write: bool,
}

const PLAIN: Flags = Flags {
    perm_endpoint: false,
    repo_scoped: false,
    write: false,
};
const REPO: Flags = Flags {
    perm_endpoint: false,
    repo_scoped: true,
    write: false,
};
const COLLAB: Flags = Flags {
    perm_endpoint: true,
    repo_scoped: true,
    write: false,
};

/// Position in an inventory listing (one organisation).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Cursor {
    page: u64,
    total: Option<u64>,
    count: u64,
}

/// A GitHub host (GitHub.com or GHES).
#[derive(Debug)]
pub struct GitHubHost {
    id: HostId,
    caps: HostCaps,
    transport: Arc<dyn Transport>,
    prefix: &'static str,
    git_base: String,
    identities: BTreeMap<IdentityId, GitHubIdentity>,
    cfg: GitHubConfig,
    sync: IdentityId,
    clock: Clock,
    recs: Mutex<BTreeMap<i64, Rec>>,
    /// Ids of the inventory pass in progress (repeat detection).
    listing: Mutex<BTreeSet<i64>>,
    moves: Mutex<Vec<RepoEvent>>,
    /// Repos a repository call found moved or renamed: the next inventory
    /// pass (or a targeted `get_repo` after it) supplies the new location.
    refresh: Mutex<BTreeSet<HostRepoId>>,
    /// Installation ids per organisation index (App mode).
    installations: Mutex<BTreeMap<usize, i64>>,
    tokens: Mutex<BTreeMap<usize, InstallToken>>,
    /// The PAT owner's login, read at validation (the git username, §5.5).
    pat_login: Mutex<Option<String>>,
    rate: Mutex<BTreeMap<String, RateState>>,
    throttle: ThrottleSignals,
    limits: Mutex<Vec<LimitSignal>>,
    /// The owning organisations' member lists of the current permission
    /// round (§7.3, R4), by organisation index.
    members: Mutex<BTreeMap<usize, perms::MemberList>>,
    /// Repo ids user listings named but the inventory does not know.
    discovered: Mutex<BTreeSet<i64>>,
    /// Call times per delegated identity (the per-user cap, §7.5).
    user_calls: Mutex<BTreeMap<IdentityId, VecDeque<i64>>>,
    deliveries: Mutex<hooks::DeliveryLog>,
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
    serde_json::from_slice(&r.body)
        .map_err(|e| protocol(format!("{endpoint}: bad JSON ({})", super::json_error(&e))))
}

fn ms(d: Duration) -> i64 {
    i64::try_from(d.as_millis()).unwrap_or(i64::MAX)
}

impl GitHubHost {
    pub fn new(
        id: HostId,
        transport: Arc<dyn Transport>,
        identities: BTreeMap<IdentityId, GitHubIdentity>,
        cfg: GitHubConfig,
    ) -> Result<Self, HostError> {
        if origin_of(transport.origin()).as_deref() != Some(transport.origin()) {
            return Err(protocol("base_url must be a bare http(s) origin"));
        }
        let git_base = cfg.git_base.trim_end_matches('/').to_string();
        if origin_of(&git_base).as_deref() != Some(git_base.as_str()) {
            return Err(protocol("git_base must be a bare http(s) origin"));
        }
        if cfg.per_page == 0 || cfg.per_page > MAX_PER_PAGE || cfg.max_pages == 0 {
            return Err(protocol("per_page must be 1..=100 and max_pages positive"));
        }
        if !(cfg.rest_per_hour.is_finite()
            && (MIN_LEARNED_PER_HOUR..=MAX_REST_PER_HOUR).contains(&cfg.rest_per_hour))
        {
            return Err(protocol("rest_per_hour must be 60..=15000"));
        }
        if !(cfg.git_per_hour.is_finite() && cfg.git_per_hour > 0.0) || cfg.user_calls_per_hour == 0
        {
            return Err(protocol(
                "git_per_hour and user_calls_per_hour must be positive",
            ));
        }
        if cfg.orgs.is_empty() {
            return Err(protocol("at least one organisation must be configured"));
        }
        if cfg.anonymous_public && cfg.deployment == Deployment::Cloud {
            return Err(protocol(
                "anonymous_public is for deployment = server; public is always anonymous on cloud",
            ));
        }
        let mut logins = BTreeSet::new();
        let mut ids = BTreeSet::new();
        for o in &cfg.orgs {
            if !valid_org_login(&o.login) || !logins.insert(o.login.to_ascii_lowercase()) {
                return Err(protocol(format!(
                    "organisation {:?}: invalid or repeated login",
                    o.login
                )));
            }
            if o.id == 0 || o.id > i64::MAX as u64 || !ids.insert(o.id) {
                return Err(protocol(format!(
                    "organisation {:?}: the pinned id must be positive and unique",
                    o.login
                )));
            }
        }
        let mut sync = None;
        for (iid, i) in &identities {
            let ok = match (&i.cred, i.role) {
                (GhCred::App { app_id }, GhRole::Sync | GhRole::Hooks) => !app_id.trim().is_empty(),
                (GhCred::Pat | GhCred::FineGrainedPat, GhRole::Sync | GhRole::Hooks) => true,
                (GhCred::UserToken, GhRole::User) => i.account_id.is_some_and(|a| a > 0),
                _ => false,
            };
            if !ok {
                return Err(protocol(format!(
                    "identity {}: {:?} cannot hold the {:?} role (a user role needs the user's own token and account id; an App needs app_id)",
                    iid.0, i.cred, i.role
                )));
            }
            if i.cred == GhCred::FineGrainedPat && cfg.orgs.len() > 1 {
                return Err(protocol(format!(
                    "identity {}: a fine-grained PAT reads one organisation; {} are configured (F44)",
                    iid.0,
                    cfg.orgs.len()
                )));
            }
            if i.role == GhRole::Sync {
                if sync.is_some() {
                    return Err(protocol("more than one identity holds the sync role"));
                }
                sync = Some(iid.clone());
            }
        }
        let sync = sync.ok_or_else(|| protocol("a sync identity is required"))?;
        Ok(Self {
            id,
            caps: HostCaps::defaults(HostKind::GitHub),
            transport,
            prefix: match cfg.deployment {
                Deployment::Cloud => "",
                Deployment::Server => SERVER_PREFIX,
            },
            git_base,
            identities,
            cfg,
            sync,
            clock: Clock::system(),
            recs: Mutex::new(BTreeMap::new()),
            listing: Mutex::new(BTreeSet::new()),
            moves: Mutex::new(Vec::new()),
            refresh: Mutex::new(BTreeSet::new()),
            installations: Mutex::new(BTreeMap::new()),
            tokens: Mutex::new(BTreeMap::new()),
            pat_login: Mutex::new(None),
            rate: Mutex::new(BTreeMap::new()),
            throttle: ThrottleSignals::default(),
            limits: Mutex::new(Vec::new()),
            members: Mutex::new(BTreeMap::new()),
            discovered: Mutex::new(BTreeSet::new()),
            user_calls: Mutex::new(BTreeMap::new()),
            deliveries: Mutex::new(hooks::DeliveryLog::default()),
        })
    }

    /// Replace the clock (tests: JWTs, token margins and rate resets are
    /// all read from it).
    pub fn with_clock(mut self, clock: Clock) -> Self {
        self.clock = clock;
        self
    }

    /// The sync identity.
    pub fn sync_identity(&self) -> Identity {
        Identity {
            id: self.sync.clone(),
            host: self.id.clone(),
        }
    }

    /// Bucket definitions (§8): `rest` at 80 % of the configured hourly
    /// limit, `rest-minute`, `git`, host-wide git concurrency 4, and the
    /// delegated-user window.
    pub fn default_buckets(&self) -> Vec<Bucket> {
        let window = |id: &str, limit: f64, secs: u64, source| Bucket {
            id: BucketId(id.into()),
            kind: BucketKind::Window {
                limit,
                window: Duration::from_secs(secs),
            },
            source,
        };
        let rest_source = if self.cfg.rest_per_hour == REST_PER_HOUR {
            LimitSource::Documented
        } else {
            LimitSource::Configured
        };
        vec![
            window(REST, self.cfg.rest_per_hour * TARGET, 3600, rest_source),
            window(REST_MINUTE, REST_PER_MINUTE, 60, LimitSource::Configured),
            window(GIT, self.cfg.git_per_hour, 3600, LimitSource::Configured),
            Bucket {
                id: BucketId(GIT_CONCURRENCY.into()),
                kind: BucketKind::Concurrency { slots: 4 },
                source: LimitSource::Configured,
            },
            window(
                USER_REST,
                f64::from(self.cfg.user_calls_per_hour),
                3600,
                LimitSource::Configured,
            ),
        ]
    }

    /// Header-learned limits seen since the last call.
    pub fn drain_limit_signals(&self) -> Vec<LimitSignal> {
        std::mem::take(&mut *self.limits.lock().expect("limits"))
    }

    /// Transfers between configured organisations seen since the last call
    /// (always [`RepoEvent::Transferred`], §6.3).
    pub fn take_moves(&self) -> Vec<RepoEvent> {
        std::mem::take(&mut *self.moves.lock().expect("moves"))
    }

    /// Repos a repository call found renamed, moved or answered by another
    /// repository, since the last call (§4.4 rules 1 and 3).
    pub fn take_refresh(&self) -> BTreeSet<HostRepoId> {
        std::mem::take(&mut *self.refresh.lock().expect("refresh"))
    }

    /// The configured organisation (index) of a known repo.
    pub fn org_of(&self, repo: &HostRepoId) -> Option<usize> {
        let id = canonical_id(repo.as_str())?;
        self.recs.lock().expect("recs").get(&id).map(|r| r.org)
    }

    /// Seed a repo's location from a stored record (`repo_id` is
    /// `<host>/<org>/<name>`), e.g. after a restart. Ignored when
    /// malformed or not in a configured organisation.
    pub fn remember(&self, m: &RepoMeta) -> bool {
        let Some(id) = canonical_id(m.key.repo.as_str()) else {
            return false;
        };
        if m.key.host != self.id {
            return false;
        }
        let Some((org, name)) = self.split_repo_id(&m.repo_id) else {
            return false;
        };
        self.recs
            .lock()
            .expect("recs")
            .entry(id)
            .or_insert(Rec { org, name });
        true
    }

    fn split_repo_id(&self, repo_id: &str) -> Option<(usize, String)> {
        let rest = repo_id
            .strip_prefix(self.id.as_str())
            .and_then(|r| r.strip_prefix('/'))?;
        let (o, n) = rest.split_once('/')?;
        let org = self.cfg.orgs.iter().position(|c| c.login == o)?;
        valid_repo_name(n).then(|| (org, n.to_string()))
    }

    fn ident(&self, iid: &IdentityId) -> Result<&GitHubIdentity, HostError> {
        self.identities
            .get(iid)
            .ok_or_else(|| HostError::CredentialFailure {
                identity: iid.clone(),
                detail: "identity not configured for this host".into(),
            })
    }

    fn require_sync(&self, iid: &IdentityId) -> Result<&GitHubIdentity, HostError> {
        let i = self.ident(iid)?;
        if *iid == self.sync {
            Ok(i)
        } else {
            Err(HostError::CredentialFailure {
                identity: iid.clone(),
                detail: "identity does not hold the sync role".into(),
            })
        }
    }

    fn secret(&self, iid: &IdentityId) -> Result<Secret, HostError> {
        let cred = |detail: String| HostError::CredentialFailure {
            identity: iid.clone(),
            detail,
        };
        let i = self.ident(iid)?;
        let s = i.secret.resolve().map_err(|e| cred(e.to_string()))?;
        if matches!(i.cred, GhCred::App { .. }) {
            return Ok(s);
        }
        if s.expose().is_empty()
            || s.expose()
                .bytes()
                .any(|b| b.is_ascii_control() || b == b' ')
        {
            return Err(cred("token is empty or malformed".into()));
        }
        Ok(s)
    }

    fn jwt(&self, iid: &IdentityId) -> Result<Secret, HostError> {
        let cred = |detail: String| HostError::CredentialFailure {
            identity: iid.clone(),
            detail,
        };
        let GhCred::App { app_id } = &self.ident(iid)?.cred else {
            return Err(cred("not a GitHub App identity".into()));
        };
        let pem = self.secret(iid)?;
        let key = AppKey::from_pem(pem.expose()).map_err(cred)?;
        key.jwt(app_id, self.clock.now().div_euclid(1000))
            .map_err(cred)
    }

    fn repo_ref(&self, id: i64) -> ResourceRef {
        ResourceRef::Repo {
            repo: RepoKey::new(
                self.id.clone(),
                HostRepoId::new(id.to_string())
                    .unwrap_or_else(|_| HostRepoId::new("0").expect("id")),
            ),
        }
    }

    fn path(&self, p: &str) -> String {
        format!("{}{p}", self.prefix)
    }

    /// The rate state of a call (§8): an App installation per
    /// organisation, the App JWT, or one token; and the budget bucket its
    /// throttles go to. Only the sync identity's calls (installation
    /// tokens, or the sync PAT) are the loop's `rest` bucket; a delegated
    /// user's or another identity's token is `user-rest:<identity>`, the
    /// App JWT `app-jwt:<identity>` (neither is a loop bucket: they never
    /// block or lower the sync budget).
    fn scope(&self, auth: &Auth) -> RateScope {
        let rest = |key: String| RateScope {
            key,
            bucket: BucketId(REST.into()),
            sync: true,
        };
        let own = |iid: &IdentityId| RateScope {
            key: format!("token:{}", iid.0),
            bucket: BucketId(format!("{USER_REST}:{}", iid.0)),
            sync: false,
        };
        match auth {
            Auth::Org(iid, org) => match self.identities.get(iid).map(|i| &i.cred) {
                Some(GhCred::App { .. }) => rest(format!("install:{org}")),
                _ if *iid == self.sync => rest(format!("token:{}", iid.0)),
                _ => own(iid),
            },
            Auth::Token(org, _) => rest(format!("install:{org}")),
            Auth::Jwt(iid) => RateScope {
                key: format!("jwt:{}", iid.0),
                bucket: BucketId(format!("{APP_JWT}:{}", iid.0)),
                sync: false,
            },
            Auth::Own(iid) if *iid == self.sync => rest(format!("token:{}", iid.0)),
            Auth::Own(iid) => own(iid),
        }
    }

    /// Fail fast while a scope is blocked: `Throttled` on the scope's
    /// bucket, no network (F53: calling on while limited risks a ban).
    fn check_blocked(&self, sc: &RateScope) -> Result<(), HostError> {
        let now = self.clock.now();
        let until = self
            .rate
            .lock()
            .expect("rate")
            .get(&sc.key)
            .map_or(0, |s| s.blocked_until);
        if until > now {
            let d = Duration::from_millis((until - now) as u64);
            self.throttle.record(sc.bucket.clone(), Some(d));
            return Err(HostError::Throttled {
                retry_after: Some(d),
                bucket: sc.bucket.clone(),
            });
        }
        Ok(())
    }

    /// Read the rate headers of one answer (§8). Headers only lower what
    /// the adapter believes; the clamps apply. Returns the wait when the
    /// answer is a rate limit.
    fn note_rate(&self, sc: &RateScope, r: &Response, limited: bool) -> Option<Duration> {
        let now = self.clock.now();
        let num = |h: &str| r.header(h).and_then(|v| v.trim().parse::<f64>().ok());
        // Only the sync identity's limit is the loop's `rest` limit: a
        // user's 5,000/h never lowers a configured 15,000/h.
        if sc.sync
            && let Some(l) = num("x-ratelimit-limit").filter(|l| l.is_finite())
            && l >= MIN_LEARNED_PER_HOUR
        {
            self.limits.lock().expect("limits").push(LimitSignal {
                bucket: BucketId(REST.into()),
                limit: l,
            });
        }
        let remaining_zero = r
            .header("x-ratelimit-remaining")
            .is_some_and(|v| v.trim() == "0");
        let reset = num("x-ratelimit-reset")
            .filter(|v| v.is_finite())
            .map(|s| ((s * 1000.0) as i64).clamp(now, now + ms(MAX_RESET_AHEAD)));
        let retry = num("retry-after")
            .filter(|v| v.is_finite() && *v >= 0.0)
            .map(|s| ((s * 1000.0) as i64).min(ms(MAX_RETRY_AFTER)));
        let mut rate = self.rate.lock().expect("rate");
        let st = rate.entry(sc.key.clone()).or_default();
        if limited {
            let wait = match (retry, remaining_zero, reset) {
                (Some(w), _, _) => w,
                (None, true, Some(at)) => at - now,
                _ => {
                    let w = st.backoff_ms;
                    st.backoff_ms = (w * 2).min(ms(BACKOFF_MAX));
                    w
                }
            }
            .max(1000);
            st.blocked_until = st.blocked_until.max(now + wait);
            return Some(Duration::from_millis(wait as u64));
        }
        if (200..300).contains(&r.status) {
            st.backoff_ms = ms(BACKOFF_START);
            // The last call of the window: use the body, block the next.
            if remaining_zero && let Some(at) = reset {
                st.blocked_until = st.blocked_until.max(at);
            }
        }
        None
    }

    /// Send one request and classify the answer (§10). Statuses in `raw`
    /// are returned unclassified for probes, unless the answer is a rate
    /// limit (which is never read as a refusal).
    async fn call(
        &self,
        auth: Auth,
        mut req: Request,
        ctx: RequestContext,
        flags: Flags,
        raw: &[u16],
    ) -> Result<Response, HostError> {
        let endpoint = format!(
            "{} {}",
            req.method.as_str(),
            req.path_and_query.split('?').next().unwrap_or("")
        );
        let scope = self.scope(&auth);
        if !flags.write {
            self.check_blocked(&scope)?;
        }
        let base_headers = std::mem::take(&mut req.headers);
        let mut retried = false;
        loop {
            let token = match &auth {
                // Boxed: minting calls back into `call` (JWT requests).
                Auth::Org(iid, org) => Box::pin(self.org_token(iid, *org)).await?,
                Auth::Jwt(iid) => self.jwt(iid)?,
                Auth::Own(iid) => self.secret(iid)?,
                Auth::Token(_, t) => t.clone(),
            };
            let mut r = req.clone();
            r.headers = base_headers.clone();
            r.headers.push((
                "Authorization".into(),
                HeaderValue::sensitive(format!("Bearer {}", token.expose())),
            ));
            r.headers
                .push(("Accept".into(), HeaderValue::plain(ACCEPT)));
            r.headers.push((
                "X-GitHub-Api-Version".into(),
                HeaderValue::plain(API_VERSION),
            ));
            r.headers
                .push(("User-Agent".into(), HeaderValue::plain(USER_AGENT)));
            let resp = match self.transport.send(r).await {
                Ok(r) => r,
                Err(TransportError::Connection(d)) => {
                    return Err(HostError::Transient {
                        detail: format!("{endpoint}: {d}"),
                    });
                }
                Err(TransportError::Refused(d)) if d.starts_with("redirect") => {
                    return Err(self.redirected(&ctx, flags, &endpoint));
                }
                Err(e) => return Err(protocol(format!("{endpoint}: {e}"))),
            };
            let message = if (200..300).contains(&resp.status) {
                String::new()
            } else {
                error_text(&resp.body)
            };
            let limited = rate_limited(&resp, &message);
            let wait = self.note_rate(&scope, &resp, limited);
            if (300..400).contains(&resp.status) && resp.status != 304 {
                return Err(self.redirected(&ctx, flags, &endpoint));
            }
            // One fresh installation token before a 401 is classified
            // (§5.4).
            if resp.status == 401
                && !retried
                && let Auth::Org(iid, org) = &auth
                && matches!(self.ident(iid)?.cred, GhCred::App { .. })
            {
                retried = true;
                self.tokens.lock().expect("tokens").remove(org);
                continue;
            }
            if raw.contains(&resp.status) && !limited {
                return Ok(resp);
            }
            if resp.status == 403 && !limited && resp.header("x-github-sso").is_some() {
                // A user's installation listing is scoped to one organisation.
                // Its SSO refusal says nothing about the token elsewhere.
                if let RequestContext::Resource {
                    identity,
                    resource: resource @ ResourceRef::Group { .. },
                } = &ctx
                    && self.ident(identity)?.role == GhRole::User
                {
                    return Err(HostError::PermsUnreadable {
                        resource: resource.clone(),
                    });
                }
                return Err(HostError::CredentialFailure {
                    identity: ctx_identity(&ctx).clone(),
                    detail: format!(
                        "{endpoint}: the token is not authorised for SAML SSO on this organisation (F45)"
                    ),
                });
            }
            if spammed(resp.status, &message) {
                return Err(HostError::Transient {
                    detail: format!("{endpoint}: 422 endpoint spammed; retry later"),
                });
            }
            let mut o = Observation::new(resp.status, ctx.clone(), endpoint.clone());
            o.bucket = scope.bucket.clone();
            o.perm_endpoint = flags.perm_endpoint;
            o.rate_limited = limited;
            o.retry_after = wait;
            if api_version_unsupported(resp.status, &message) {
                o.retirement_code = Some("api-version".into());
            }
            return match crate::error::classify(HostKind::GitHub, &o) {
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
                    Err(with_message(e, &message))
                }
            };
        }
    }

    /// A redirect: on a repository call, "moved" (`Transient` and an
    /// inventory refresh, never gone); elsewhere `Protocol` (§10 row 7).
    fn redirected(&self, ctx: &RequestContext, flags: Flags, endpoint: &str) -> HostError {
        if flags.repo_scoped
            && let RequestContext::Resource {
                resource: ResourceRef::Repo { repo },
                ..
            } = ctx
        {
            self.refresh
                .lock()
                .expect("refresh")
                .insert(repo.repo.clone());
            return HostError::Transient {
                detail: format!("{endpoint}: redirected (repository moved); refresh inventory"),
            };
        }
        protocol(format!("{endpoint}: unexpected redirect"))
    }

    /// The `next` link must name this origin (and `/api/v3` on a server)
    /// and `page + 1`; its path is not compared (F6: GitHub may answer in
    /// the by-id form). It is never followed.
    fn check_next(&self, next: &str, path: &str, page: u64) -> Result<(), HostError> {
        let bad = |why: &str| protocol(format!("{path}: next link {why}"));
        let (origin, npath, q) = split_url(next).ok_or_else(|| bad("unparseable"))?;
        if origin != self.transport.origin() {
            return Err(bad("is off-origin"));
        }
        if !self.prefix.is_empty() && !npath.starts_with(&format!("{}/", self.prefix)) {
            return Err(bad("leaves the API prefix"));
        }
        let pages: Vec<&String> = q
            .iter()
            .filter(|(k, _)| k == "page")
            .map(|(_, v)| v)
            .collect();
        match pages.as_slice() {
            [n] if n.parse::<u64>().ok() == Some(page + 1) => Ok(()),
            _ => Err(bad("does not name the next page")),
        }
    }

    /// One page of a listing: the response and whether another page
    /// exists (after the guard).
    async fn page(
        &self,
        auth: Auth,
        path: &str,
        params: &[(&str, String)],
        page: u64,
        ctx: &RequestContext,
        flags: Flags,
    ) -> Result<(Response, bool), HostError> {
        let mut q: Vec<String> = params.iter().map(|(k, v)| format!("{k}={v}")).collect();
        q.push(format!("per_page={}", self.cfg.per_page));
        q.push(format!("page={page}"));
        let url = format!("{path}?{}", q.join("&"));
        let resp = self
            .call(auth, Request::get(url), ctx.clone(), flags, &[])
            .await?;
        if resp.status != 200 {
            return Err(protocol(format!(
                "{path}: status {} for a listing",
                resp.status
            )));
        }
        let next = link_next(resp.header("link")).map_err(|e| protocol(format!("{path}: {e}")))?;
        let has_next = match next {
            Some(n) => {
                self.check_next(&n, path, page)?;
                if u64::from(self.cfg.max_pages) <= page {
                    return Err(protocol(format!(
                        "{path}: more than {} pages; refusing a partial listing",
                        self.cfg.max_pages
                    )));
                }
                true
            }
            None => false,
        };
        Ok((resp, has_next))
    }

    /// One bounded array response, with its validated continuation link.
    async fn array_page<T: DeserializeOwned>(
        &self,
        auth: Auth,
        path: &str,
        params: &[(&str, String)],
        page: u64,
        ctx: &RequestContext,
        flags: Flags,
    ) -> Result<(Vec<T>, bool), HostError> {
        let (resp, next) = self.page(auth, path, params, page, ctx, flags).await?;
        let rows: Vec<T> = parse_json(&resp, path)?;
        if rows.len() > self.cfg.per_page as usize {
            return Err(protocol(format!("{path}: page larger than asked")));
        }
        if next && rows.is_empty() {
            return Err(protocol(format!("{path}: empty page that is not the last")));
        }
        Ok((rows, next))
    }

    /// Collect every page of an array listing.
    async fn collect<T: DeserializeOwned>(
        &self,
        auth: Auth,
        path: &str,
        params: &[(&str, String)],
        ctx: &RequestContext,
        flags: Flags,
    ) -> Result<Vec<T>, HostError> {
        let mut out = Vec::new();
        let mut page = 1;
        loop {
            let (rows, next) = self
                .array_page::<T>(auth.clone(), path, params, page, ctx, flags)
                .await?;
            out.extend(rows);
            if !next {
                return Ok(out);
            }
            page += 1;
        }
    }

    // ---- App installations and tokens (§5.3, §5.4) -------------------------

    /// Read organisation `org`'s installation with the App JWT and check it
    /// against the pin: `account.id` must equal the configured id (R3), and
    /// a suspended installation fails (F39).
    async fn installation(&self, iid: &IdentityId, org: usize) -> Result<WInstallation, HostError> {
        let o = &self.cfg.orgs[org];
        let path = self.path(&format!("/orgs/{}/installation", o.login));
        let ctx = RequestContext::SyncIdentity {
            identity: iid.clone(),
        };
        let cred = |detail: String| HostError::CredentialFailure {
            identity: iid.clone(),
            detail,
        };
        let r = self
            .call(
                Auth::Jwt(iid.clone()),
                Request::get(path),
                ctx,
                PLAIN,
                &[403, 404],
            )
            .await?;
        if r.status != 200 {
            return Err(cred(format!(
                "the App is not installed on {:?} or cannot read it (status {})",
                o.login, r.status
            )));
        }
        let inst: WInstallation = parse_json(&r, "GET /orgs/{org}/installation")?;
        if inst.id <= 0 {
            return Err(protocol("installation id"));
        }
        let account = inst.account.as_ref().map(|a| a.id);
        if account != Some(o.id as i64) {
            return Err(protocol(format!(
                "the installation on {:?} belongs to account {account:?}, not the configured {}; re-register the organisation",
                o.login, o.id
            )));
        }
        if inst.suspended_at.is_some() {
            return Err(cred(format!(
                "the App installation on {:?} is suspended",
                o.login
            )));
        }
        // Only the sync App's installation addresses user listings (§7.5).
        if *iid == self.sync {
            self.installations
                .lock()
                .expect("installations")
                .insert(org, inst.id);
        }
        Ok(inst)
    }

    /// The read-only permission set the product needs (§5.3 step 3, R14).
    fn needed_permissions(&self) -> BTreeMap<&'static str, &'static str> {
        let mut p = BTreeMap::from([("contents", "read"), ("metadata", "read")]);
        if self.cfg.internal_audience == InternalAudience::OwningOrg {
            p.insert("members", "read");
        }
        if self.cfg.pr_sources {
            p.insert("pull_requests", "read");
        }
        p
    }

    /// Mint an installation token for `org` (narrowed unless
    /// `downscope_token` is off). Any refusal is a credential failure of
    /// the sync identity: state ages, nothing is gone (§10 row 5).
    async fn mint(&self, iid: &IdentityId, org: usize) -> Result<InstallToken, HostError> {
        let perms = self.cfg.downscope_token.then(|| self.needed_permissions());
        self.mint_with(iid, org, perms).await
    }

    /// Mint an installation token for `org`, narrowed to `perms` when
    /// given (F38), else with every permission the App holds.
    async fn mint_with(
        &self,
        iid: &IdentityId,
        org: usize,
        perms: Option<BTreeMap<&'static str, &'static str>>,
    ) -> Result<InstallToken, HostError> {
        let inst = self.installation(iid, org).await?;
        let path = self.path(&format!("/app/installations/{}/access_tokens", inst.id));
        let mut req = Request::get(path);
        req.method = Method::Post;
        let narrowed = perms.is_some();
        if let Some(p) = perms {
            let body = serde_json::json!({ "permissions": p });
            req.body = Some(serde_json::to_vec(&body).map_err(|e| protocol(e.to_string()))?);
            req.headers.push((
                "Content-Type".into(),
                HeaderValue::plain("application/json"),
            ));
        }
        let ctx = RequestContext::SyncIdentity {
            identity: iid.clone(),
        };
        let flags = Flags {
            write: true,
            ..PLAIN
        };
        let r = self
            .call(
                Auth::Jwt(iid.clone()),
                req,
                ctx,
                flags,
                &[401, 403, 404, 422],
            )
            .await?;
        if r.status != 201 && r.status != 200 {
            return Err(HostError::CredentialFailure {
                identity: iid.clone(),
                detail: with_text(
                    format!(
                        "minting an installation token for {:?} was refused (status {})",
                        self.cfg.orgs[org].login, r.status,
                    ),
                    &error_text(&r.body),
                ),
            });
        }
        let t: WAccessToken = parse_json(&r, "POST /app/installations/{id}/access_tokens")?;
        let token = t
            .token
            .filter(|t| !t.is_empty() && !t.bytes().any(|b| b.is_ascii_control() || b == b' '))
            .ok_or_else(|| protocol("minted token missing or malformed"))?;
        let expires_at = auth::minted_expiry(t.expires_at.as_deref(), self.clock.now())
            .map_err(|e| protocol(format!("minted token: {e}")))?;
        Ok(InstallToken {
            token: Secret::from_owned(token),
            expires_at,
            narrowed,
        })
    }

    /// The token for organisation `org`: the App's cached installation
    /// token (minted when missing or below 30 min of life), or the PAT.
    async fn org_token(&self, iid: &IdentityId, org: usize) -> Result<Secret, HostError> {
        let i = self.ident(iid)?;
        if !matches!(i.cred, GhCred::App { .. }) {
            return self.secret(iid);
        }
        let now = self.clock.now();
        if let Some(t) = self.tokens.lock().expect("tokens").get(&org)
            && t.fresh(now)
        {
            return Ok(t.token.clone());
        }
        let t = self.mint(iid, org).await?;
        let s = t.token.clone();
        self.tokens.lock().expect("tokens").insert(org, t);
        Ok(s)
    }

    /// Make sure every organisation's installation token has at least
    /// 30 min of life (the daemon calls this before every tick, §5.5).
    /// A no-op for PATs.
    pub async fn refresh_tokens(&self, id: &Identity) -> Result<(), HostError> {
        match self.refresh_tokens_by_org(id).await?.into_iter().next() {
            Some((_, first)) => Err(first),
            None => Ok(()),
        }
    }

    /// Refresh every installation and report each failed organisation to
    /// the daemon. An invalid sync identity fails before any request.
    pub async fn refresh_tokens_by_org(
        &self,
        id: &Identity,
    ) -> Result<Vec<(&str, HostError)>, HostError> {
        let identity = self.require_sync(&id.id)?;
        let mut failures = Vec::new();
        if matches!(identity.cred, GhCred::App { .. }) {
            for (index, org) in self.cfg.orgs.iter().enumerate() {
                if let Err(error) = self.org_token(&id.id, index).await {
                    failures.push((org.login.as_str(), error));
                }
            }
        }
        Ok(failures)
    }

    /// The cached installation token of an organisation (diagnostics and
    /// tests).
    pub fn cached_token(&self, org: usize) -> Option<InstallToken> {
        self.tokens.lock().expect("tokens").get(&org).cloned()
    }

    /// Put a token in the cache (tests of the margins).
    #[doc(hidden)]
    pub fn seed_token(&self, org: usize, t: InstallToken) {
        self.tokens.lock().expect("tokens").insert(org, t);
    }

    // ---- inventory (§6) ------------------------------------------------------

    /// Check organisation `org`'s login still answers with the pinned id
    /// (§4.4, L3).
    async fn check_pin(&self, iid: &IdentityId, org: usize) -> Result<(), HostError> {
        let o = &self.cfg.orgs[org];
        let ctx = RequestContext::SyncIdentity {
            identity: iid.clone(),
        };
        let r = self
            .call(
                Auth::Org(iid.clone(), org),
                Request::get(self.path(&format!("/orgs/{}", o.login))),
                ctx,
                PLAIN,
                &[],
            )
            .await?;
        let w: WOrg = parse_json(&r, "GET /orgs/{org}")?;
        if w.id != o.id as i64 {
            return Err(protocol(format!(
                "organisation {:?} now answers with id {}, not the configured {}; re-register it",
                o.login, w.id, o.id
            )));
        }
        Ok(())
    }

    fn org_index_of_owner(&self, owner: i64) -> Option<usize> {
        self.cfg.orgs.iter().position(|o| o.id as i64 == owner)
    }

    /// Validate one repository row of organisation `org`.
    fn meta(
        &self,
        org: usize,
        w: &WRepo,
        fork_of: Option<RepoKey>,
    ) -> Result<(RepoMeta, Rec), HostError> {
        let o = &self.cfg.orgs[org];
        if w.id <= 0 {
            return Err(protocol(format!("repository id {} is not positive", w.id)));
        }
        let bad = |why: String| protocol(format!("repository {}: {why}", w.id));
        if w.owner.as_ref().map(|a| a.id) != Some(o.id as i64) {
            return Err(bad(format!("row is not owned by organisation {}", o.id)));
        }
        let name = w
            .name
            .as_deref()
            .filter(|n| valid_repo_name(n))
            .ok_or_else(|| bad("invalid name".into()))?;
        let visibility = wire::visibility(w.private, w.visibility.as_deref()).map_err(bad)?;
        let default_branch = match w.default_branch.as_deref() {
            Some(b) => {
                let r = format!("refs/heads/{b}");
                if !valid_ref_name(&r) {
                    return Err(bad("invalid default branch".into()));
                }
                Some(r)
            }
            None => None,
        };
        let meta = RepoMeta {
            key: RepoKey::new(
                self.id.clone(),
                HostRepoId::new(w.id.to_string()).map_err(|e| protocol(e.to_string()))?,
            ),
            repo_id: format!("{}/{}/{name}", self.id, o.login),
            clone_url: format!("{}/{}/{name}.git", self.git_base, o.login),
            default_branch,
            visibility,
            archived: w.archived.unwrap_or(false),
            disabled: w.disabled.unwrap_or(false),
            fork_of,
            repository_access_private: false,
            guest_audience: Default::default(),
            etag: None,
            updated_at: w
                .pushed_at
                .as_deref()
                .and_then(parse_rfc3339)
                .map(UnixMillis),
        };
        Ok((
            meta,
            Rec {
                org,
                name: name.to_string(),
            },
        ))
    }

    /// Record a repo's location; report a transfer between configured
    /// organisations (§6.3).
    fn learn(&self, key: &RepoKey, id: i64, rec: Rec) {
        let prev = self.recs.lock().expect("recs").insert(id, rec.clone());
        if let Some(prev) = prev
            && prev.org != rec.org
        {
            self.moves
                .lock()
                .expect("moves")
                .push(RepoEvent::Transferred {
                    repo: key.clone(),
                    from: self.cfg.orgs[prev.org].login.clone(),
                    to: self.cfg.orgs[rec.org].login.clone(),
                });
        }
    }

    async fn list_repos_inner(
        &self,
        id: &Identity,
        page: Option<PageToken>,
    ) -> Result<Page<RepoMeta>, HostError> {
        let ident = self.require_sync(&id.id)?;
        // Token `org:page:total|-:count`.
        let (org, cur) = match &page {
            None => (
                0usize,
                Cursor {
                    page: 1,
                    total: None,
                    count: 0,
                },
            ),
            Some(p) => {
                let parts: Vec<&str> = p.0.split(':').collect();
                let parsed = match parts.as_slice() {
                    [o, pg, t, c] => (|| {
                        let total = match *t {
                            "-" => None,
                            t => Some(t.parse::<u64>().ok()?),
                        };
                        Some((
                            o.parse::<usize>().ok()?,
                            Cursor {
                                page: pg.parse::<u64>().ok().filter(|n| *n >= 1)?,
                                total,
                                count: c.parse::<u64>().ok()?,
                            },
                        ))
                    })(),
                    _ => None,
                };
                parsed
                    .filter(|(o, _)| *o < self.cfg.orgs.len())
                    .ok_or_else(|| protocol("bad page token"))?
            }
        };
        if page.is_none() {
            self.listing.lock().expect("listing").clear();
        }
        if cur.page == 1 {
            self.check_pin(&id.id, org).await?;
        }
        let ctx = RequestContext::SyncIdentity {
            identity: id.id.clone(),
        };
        let auth = Auth::Org(id.id.clone(), org);
        let shifted = |path: &str| HostError::Transient {
            detail: format!("{path}: listing changed between pages; retry"),
        };
        let (rows, has_next, total, path) = if matches!(ident.cred, GhCred::App { .. }) {
            let path = self.path("/installation/repositories");
            let (resp, has_next) = self.page(auth, &path, &[], cur.page, &ctx, PLAIN).await?;
            let body: WInstallationRepos = parse_json(&resp, &path)?;
            let total = body
                .total_count
                .ok_or_else(|| protocol(format!("{path}: total_count missing")))?;
            if cur.total.is_some_and(|t| t != total) {
                return Err(shifted(&path));
            }
            let rows = body
                .repositories
                .ok_or_else(|| protocol(format!("{path}: repositories missing")))?;
            (rows, has_next, Some(total), path)
        } else {
            let o = &self.cfg.orgs[org];
            let path = self.path(&format!("/orgs/{}/repos", o.login));
            let params = [
                ("type", "all".to_string()),
                ("sort", "created".to_string()),
                ("direction", "asc".to_string()),
            ];
            let (resp, has_next) = self
                .page(auth, &path, &params, cur.page, &ctx, PLAIN)
                .await?;
            let rows: Vec<WRepo> = parse_json(&resp, &path)?;
            (rows, has_next, None, path)
        };
        if rows.len() > self.cfg.per_page as usize {
            return Err(protocol(format!("{path}: page larger than asked")));
        }
        if has_next && rows.is_empty() {
            return Err(protocol(format!("{path}: empty page that is not the last")));
        }
        let count = cur.count + rows.len() as u64;
        match (total, has_next) {
            (Some(t), true) if count >= t => return Err(shifted(&path)),
            (Some(t), false) if count != t => return Err(shifted(&path)),
            _ => {}
        }
        let mut metas = Vec::with_capacity(rows.len());
        let mut recs = Vec::with_capacity(rows.len());
        {
            let mut seen = self.listing.lock().expect("listing");
            for w in &rows {
                let (m, rec) = self.meta(org, w, None)?;
                if !seen.insert(w.id) {
                    return Err(shifted(&path));
                }
                recs.push((m.key.clone(), w.id, rec));
                metas.push(m);
            }
        }
        for (k, i, rec) in recs {
            self.learn(&k, i, rec);
        }
        let next = if has_next {
            Some(PageToken(format!(
                "{org}:{}:{}:{count}",
                cur.page + 1,
                total.map_or("-".to_string(), |t| t.to_string()),
            )))
        } else if org + 1 < self.cfg.orgs.len() {
            Some(PageToken(format!("{}:1:-:0", org + 1)))
        } else {
            None
        };
        Ok(Page { items: metas, next })
    }

    fn rec(&self, repo: &HostRepoId) -> Result<(i64, Rec), HostError> {
        let id = canonical_id(repo.as_str()).ok_or_else(|| {
            protocol(format!(
                "github repo id {:?} is not a positive integer",
                repo.as_str()
            ))
        })?;
        let rec = self
            .recs
            .lock()
            .expect("recs")
            .get(&id)
            .cloned()
            .ok_or_else(|| HostError::Transient {
                detail: format!("github repo {id}: location unknown until the next listing"),
            })?;
        Ok((id, rec))
    }

    async fn get_repo_inner(&self, id: &Identity, key: &HostRepoId) -> Result<RepoMeta, HostError> {
        self.repo_read(id, key, false).await
    }

    /// The credential of a git-side REST read: the cached installation
    /// token while it has [`CHECK_MIN_LEFT`] of life (never a mint, like
    /// the git credential, §5.5; the 15 min floor of a fetch is the git
    /// credential's, and the read after a long fetch still needs a valid
    /// token only), or the PAT.
    fn git_auth(&self, iid: &IdentityId, org: usize) -> Result<Auth, HostError> {
        match &self.ident(iid)?.cred {
            GhCred::App { .. } => {
                let now = self.clock.now();
                match self.tokens.lock().expect("tokens").get(&org) {
                    Some(t) if t.left_ms(now) >= ms(CHECK_MIN_LEFT) => {
                        Ok(Auth::Token(org, t.token.clone()))
                    }
                    _ => Err(HostError::CredentialFailure {
                        identity: iid.clone(),
                        detail: format!(
                            "no installation token for {:?} with {} s left; refresh before the tick",
                            self.cfg.orgs[org].login,
                            CHECK_MIN_LEFT.as_secs()
                        ),
                    }),
                }
            }
            _ => Ok(Auth::Org(iid.clone(), org)),
        }
    }

    /// Before and after every git exchange (§5.5, §4.4 rule 1 on the git
    /// side): the repository read by the name the adapter knows answers
    /// with this repo's id, owned by a pinned organisation, and the clone
    /// URL that read derives is `url`, the one git uses. Otherwise the URL
    /// may serve another repository (a deleted and re-created name, a
    /// rename followed by a new repository under the old name, or a
    /// reclaimed organisation login): `Transient` and an inventory
    /// refresh, never a fetch. Uses the cached token only.
    pub async fn confirm_git_location(
        &self,
        id: &Identity,
        repo: &RepoMeta,
        url: &str,
    ) -> Result<(), HostError> {
        if repo.key.host != self.id {
            return Err(protocol("repo belongs to another host"));
        }
        let m = self.repo_read(id, &repo.key.repo, true).await?;
        if m.key != repo.key || m.clone_url != url {
            self.refresh
                .lock()
                .expect("refresh")
                .insert(repo.key.repo.clone());
            return Err(HostError::Transient {
                detail: format!(
                    "github repo {}: the git URL no longer names this repository; refresh inventory",
                    repo.key.repo.as_str()
                ),
            });
        }
        Ok(())
    }

    /// `GET /repos/{org}/{name}` with the id and owner echo. `git`: with
    /// [`Self::git_auth`].
    async fn repo_read(
        &self,
        id: &Identity,
        key: &HostRepoId,
        git: bool,
    ) -> Result<RepoMeta, HostError> {
        self.require_sync(&id.id)?;
        let (rid, rec) = self.rec(key)?;
        let o = &self.cfg.orgs[rec.org];
        let ctx = RequestContext::Resource {
            identity: id.id.clone(),
            resource: self.repo_ref(rid),
        };
        let auth = if git {
            self.git_auth(&id.id, rec.org)?
        } else {
            Auth::Org(id.id.clone(), rec.org)
        };
        let path = self.path(&format!("/repos/{}/{}", o.login, rec.name));
        let r = self.call(auth, Request::get(path), ctx, REPO, &[]).await?;
        let w: WRepo = parse_json(&r, "GET /repos/{org}/{name}")?;
        if w.id != rid {
            // The name now belongs to another repository (§4.4 rule 1): no
            // result for ours, and an inventory refresh.
            self.refresh.lock().expect("refresh").insert(key.clone());
            return Err(HostError::Transient {
                detail: format!(
                    "github repo {rid}: {}/{} now names another repository; refresh inventory",
                    o.login, rec.name
                ),
            });
        }
        let owner = w.owner.as_ref().map(|a| a.id).unwrap_or(0);
        let Some(org) = self.org_index_of_owner(owner) else {
            // Answered from outside every configured organisation: it has
            // left scope. Fail closed (suspend) until the listing decides.
            return Err(HostError::ResourceGone {
                resource: self.repo_ref(rid),
                confirmed: false,
            });
        };
        let fork_of = w
            .parent
            .as_ref()
            .filter(|p| p.id > 0)
            .filter(|p| {
                p.owner
                    .as_ref()
                    .is_some_and(|a| self.org_index_of_owner(a.id).is_some())
            })
            .and_then(|p| HostRepoId::new(p.id.to_string()).ok())
            .map(|r| RepoKey::new(self.id.clone(), r));
        let (m, rec) = self.meta(org, &w, fork_of)?;
        self.learn(&m.key, rid, rec);
        Ok(m)
    }

    async fn list_prs_inner(
        &self,
        id: &Identity,
        repo: &HostRepoId,
    ) -> Result<Page<PrMeta>, HostError> {
        self.require_sync(&id.id)?;
        let (rid, rec) = self.rec(repo)?;
        let o = &self.cfg.orgs[rec.org];
        let ctx = RequestContext::Resource {
            identity: id.id.clone(),
            resource: self.repo_ref(rid),
        };
        let path = self.path(&format!("/repos/{}/{}/pulls", o.login, rec.name));
        let auth = Auth::Org(id.id.clone(), rec.org);
        let params = [
            ("state", "open".to_string()),
            ("sort", "created".to_string()),
            ("direction", "asc".to_string()),
        ];
        let pull_page =
            |page| self.array_page::<WPull>(auth.clone(), &path, &params, page, &ctx, REPO);
        let mut pages = Vec::new();
        loop {
            let (rows, next) = pull_page(pages.len() as u64 + 1).await?;
            if !pages.is_empty() && rows.is_empty() {
                return Err(HostError::Transient {
                    detail: format!("{path}: linked PR page is now empty"),
                });
            }
            pages.push(rows);
            if !next {
                break;
            }
        }
        let mut seen = BTreeSet::new();
        let mut items = Vec::new();
        for p in pages.iter().flatten() {
            if p.number <= 0 || !seen.insert(p.number) {
                return Err(protocol(format!(
                    "{path}: bad or repeated PR number {}",
                    p.number
                )));
            }
            if p.state.as_deref().is_some_and(|s| s != "open") {
                return Err(protocol(format!("{path}: PR {} is not open", p.number)));
            }
            // Every row must target this repository: another id means the
            // name now belongs to another repository (§6.5, §4.4 rule 2).
            if p.base.repo.as_ref().map(|r| r.id) != Some(rid) {
                self.refresh.lock().expect("refresh").insert(repo.clone());
                return Err(HostError::Transient {
                    detail: format!(
                        "{path}: PR {} targets another repository; refresh inventory",
                        p.number
                    ),
                });
            }
            let src = p
                .head
                .git_ref
                .as_deref()
                .map(|b| format!("refs/heads/{b}"))
                .filter(|r| valid_ref_name(r))
                .ok_or_else(|| protocol(format!("{path}: PR {} source branch", p.number)))?;
            items.push(PrMeta {
                id: p.number.to_string(),
                source_ref: src,
                // A null or foreign `head.repo` is a fork: never a source.
                same_repo: p.head.repo.as_ref().is_some_and(|r| r.id == rid),
                updated_at: p
                    .updated_at
                    .as_deref()
                    .and_then(parse_rfc3339)
                    .map(UnixMillis),
            });
        }
        // A multi-page listing is not an atomic snapshot: closing and
        // reopening a PR can temporarily shift a row off the terminal
        // page while all earlier pages appear unchanged. Verify the
        // membership and continuation flag of each observed page.
        if pages.len() > 1 {
            for (index, original) in pages.iter().enumerate() {
                let (check, next) = pull_page(index as u64 + 1).await?;
                if check
                    .iter()
                    .any(|p| p.base.repo.as_ref().map(|r| r.id) != Some(rid))
                {
                    self.refresh.lock().expect("refresh").insert(repo.clone());
                    return Err(HostError::Transient {
                        detail: format!("{path}: PR targets another repository; refresh inventory"),
                    });
                }
                if next != (index + 1 < pages.len())
                    || !check
                        .iter()
                        .map(|p| p.number)
                        .eq(original.iter().map(|p| p.number))
                {
                    return Err(HostError::Transient {
                        detail: format!("{path}: open PR listing changed between pages"),
                    });
                }
            }
        }
        if items.is_empty() {
            // An empty listing proves nothing about whose it is: one
            // id-echo read, or the sources stay unknown (§6.5, R16).
            self.get_repo_inner(id, repo).await?;
        }
        Ok(Page { items, next: None })
    }

    // ---- git (§5.5) ----------------------------------------------------------

    fn git_cred_inner(&self, repo: &RepoMeta, id: &Identity) -> Result<GitCred, HostError> {
        let ident = self.require_sync(&id.id)?;
        if repo.key.host != self.id {
            return Err(protocol("repo belongs to another host"));
        }
        let cred = |detail: String| HostError::CredentialFailure {
            identity: id.id.clone(),
            detail,
        };
        let basic = |user: &str, token: &str| GitCred {
            authorization: Some(Secret::from_owned(format!(
                "Basic {}",
                base64(format!("{user}:{token}").as_bytes())
            ))),
        };
        match &ident.cred {
            GhCred::App { .. } => {
                let org = self
                    .org_of(&repo.key.repo)
                    .or_else(|| self.split_repo_id(&repo.repo_id).map(|(o, _)| o))
                    .ok_or_else(|| HostError::Transient {
                        detail: format!(
                            "github repo {}: organisation unknown until the next listing",
                            repo.key.repo.as_str()
                        ),
                    })?;
                let now = self.clock.now();
                let tokens = self.tokens.lock().expect("tokens");
                match tokens.get(&org) {
                    Some(t) if t.usable_for_git(now) => Ok(basic(APP_GIT_USER, t.token.expose())),
                    Some(t) => Err(cred(format!(
                        "the installation token for {:?} has {} s left (< {} s); refresh before the tick",
                        self.cfg.orgs[org].login,
                        t.left_ms(now) / 1000,
                        REFUSE_BELOW.as_secs()
                    ))),
                    None => Err(cred(format!(
                        "no installation token for {:?} yet; refresh before the tick",
                        self.cfg.orgs[org].login
                    ))),
                }
            }
            GhCred::Pat | GhCred::FineGrainedPat => {
                let login = self
                    .pat_login
                    .lock()
                    .expect("login")
                    .clone()
                    .ok_or_else(|| {
                        cred(
                            "the PAT owner's login is unknown; validate the credential first"
                                .into(),
                        )
                    })?;
                let token = self.secret(&id.id)?;
                Ok(basic(&login, token.expose()))
            }
            GhCred::UserToken => Err(cred("a user token is never used for git".into())),
        }
    }

    // ---- credential validation (§5.3) ---------------------------------------

    /// The first repository of organisation `org` the identity lists, for
    /// the collaborator probe; `None` when there is none.
    async fn first_repo(
        &self,
        auth: Auth,
        org: usize,
        app: bool,
    ) -> Result<Option<(i64, String)>, HostError> {
        let ctx = RequestContext::SyncIdentity {
            identity: self.sync.clone(),
        };
        let o = &self.cfg.orgs[org];
        let (path, params) = if app {
            (self.path("/installation/repositories"), vec![])
        } else {
            (
                self.path(&format!("/orgs/{}/repos", o.login)),
                vec![
                    ("type", "all".to_string()),
                    ("sort", "created".to_string()),
                    ("direction", "asc".to_string()),
                ],
            )
        };
        let mut q: Vec<String> = params.iter().map(|(k, v)| format!("{k}={v}")).collect();
        q.push("per_page=1".into());
        q.push("page=1".into());
        let r = self
            .call(
                auth,
                Request::get(format!("{path}?{}", q.join("&"))),
                ctx,
                PLAIN,
                &[],
            )
            .await?;
        let rows: Vec<WRepo> = if app {
            parse_json::<WInstallationRepos>(&r, &path)?
                .repositories
                .unwrap_or_default()
        } else {
            parse_json(&r, &path)?
        };
        match rows.first() {
            None => Ok(None),
            Some(w) => Ok(Some((w.id, self.meta(org, w, None)?.1.name))),
        }
    }

    /// One collaborator page of `name` with `auth` (§5.3 step 4, R12):
    /// `Ok(None)` when readable, `Ok(Some(why))` when refused. A rate limit
    /// is never read as a refusal: it is returned as `Throttled`.
    async fn collaborator_probe(
        &self,
        auth: Auth,
        org: usize,
        (rid, name): (i64, String),
    ) -> Result<Option<String>, HostError> {
        let o = &self.cfg.orgs[org];
        let path = self.path(&format!(
            "/repos/{}/{name}/collaborators?per_page=1&page=1",
            o.login
        ));
        let ctx = RequestContext::Resource {
            identity: self.sync.clone(),
            resource: self.repo_ref(rid),
        };
        match self
            .call(auth, Request::get(path.clone()), ctx, COLLAB, &[])
            .await
        {
            Ok(r) => {
                let _: Vec<wire::WCollaborator> =
                    parse_json(&r, "GET /repos/{o}/{r}/collaborators")?;
                Ok(None)
            }
            Err(HostError::PermsUnreadable { .. }) => Ok(Some(format!(
                "cannot list the collaborators of {}/{name}",
                o.login
            ))),
            Err(e) => Err(e),
        }
    }

    async fn validate_inner(&self, cred: &CredentialRecord) -> Result<CredentialReport, HostError> {
        let mut rej: Vec<String> = Vec::new();
        let mut warn: Vec<String> = Vec::new();
        if cred.host != self.id {
            rej.push("credential belongs to another host".into());
        }
        match cred.kind {
            CredKind::GitHubApp | CredKind::Pat | CredKind::FineGrainedPat | CredKind::OAuth => {}
            CredKind::HttpPassword | CredKind::BasicAuth | CredKind::AppPassword => rej.push(
                "GitHub does not accept username and password for the API (F46); use a GitHub App or a personal access token".into(),
            ),
            k => rej.push(format!(
                "{k:?} is not a GitHub credential; use a GitHub App or a personal access token"
            )),
        }
        let ident = self.identities.get(&cred.id);
        match ident {
            None => rej.push("identity not configured for this host".into()),
            Some(i) => {
                if i.secret != cred.secret {
                    rej.push("record does not match the configured identity".into());
                }
                if i.cred.kind() != cred.kind {
                    rej.push(format!(
                        "declared {:?}, configured as {:?}",
                        cred.kind, i.cred
                    ));
                }
                if (cred.role == IdentityRole::User) != (i.role == GhRole::User) {
                    rej.push("record role does not match the configured role".into());
                }
                if cred.kind == CredKind::OAuth && i.role != GhRole::User {
                    rej.push(
                        "an OAuth token acts as a user with coarse scopes; the sync role takes a GitHub App or a PAT (§5.2)".into(),
                    );
                }
            }
        }
        let (Some(ident), true) = (ident, rej.is_empty()) else {
            return Ok(CredentialReport {
                accepted: false,
                warnings: warn,
                rejections: rej,
                expires_at: cred.expires_at,
                scope_full: None,
            });
        };
        let iid = &cred.id;
        let mut expires_at = cred.expires_at;
        match &ident.cred {
            GhCred::App { .. } => {
                let needed = self.needed_permissions();
                let mut earliest: Option<UnixMillis> = None;
                for (org, o) in self.cfg.orgs.iter().enumerate() {
                    let inst = match self.installation(iid, org).await {
                        Ok(i) => i,
                        Err(HostError::CredentialFailure { detail, .. }) => {
                            rej.push(detail);
                            continue;
                        }
                        // The installation's account is not the pinned id.
                        Err(HostError::Protocol { detail }) => {
                            rej.push(detail);
                            continue;
                        }
                        Err(e) => return Err(e),
                    };
                    let perms = inst.permissions.clone().unwrap_or_default();
                    for p in needed.keys() {
                        if perm_rank(perms.get(*p).map(String::as_str)) < 1 {
                            rej.push(format!(
                                "the App installation on {:?} lacks {p}: read",
                                o.login
                            ));
                        }
                    }
                    let extra: Vec<&String> = perms
                        .iter()
                        .filter(|(_, v)| perm_rank(Some(v.as_str())) >= 2)
                        .map(|(k, _)| k)
                        .collect();
                    if !extra.is_empty() {
                        warn.push(format!(
                            "the App holds write or admin on {:?} ({extra:?}): more than this product needs",
                            o.login
                        ));
                    }
                    if inst.repository_selection.as_deref() == Some("selected") {
                        warn.push(format!(
                            "the App is installed on selected repositories of {:?}: others are not indexed",
                            o.login
                        ));
                    }
                    if !rej.is_empty() {
                        continue;
                    }
                    let tok = match self.mint(iid, org).await {
                        Ok(t) => t,
                        Err(HostError::CredentialFailure { detail, .. }) => {
                            rej.push(if self.cfg.downscope_token {
                                format!("{detail}; set downscope_token = false if the narrowed request is the cause")
                            } else {
                                detail
                            });
                            continue;
                        }
                        Err(e) => return Err(e),
                    };
                    earliest = Some(earliest.map_or(tok.expires_at, |e| e.min(tok.expires_at)));
                    let token = tok.token.clone();
                    self.tokens.lock().expect("tokens").insert(org, tok);
                    let auth = Auth::Token(org, token);
                    match self.first_repo(auth.clone(), org, true).await? {
                        None => warn.push(format!(
                            "no repository to test a collaborator read on {:?}",
                            o.login
                        )),
                        Some(first) => {
                            if let Some(why) = self.collaborator_probe(auth, org, first).await? {
                                rej.push(if self.cfg.downscope_token {
                                    format!(
                                        "{why}: the narrowed token cannot read collaborators; set downscope_token = false"
                                    )
                                } else {
                                    format!("{why}: the App needs Metadata (read)")
                                });
                            }
                        }
                    }
                }
                if !self.cfg.downscope_token {
                    warn.push("downscope_token = false: the installation token carries every permission the App holds".into());
                }
                expires_at = earliest;
            }
            GhCred::Pat | GhCred::FineGrainedPat => {
                let ctx = RequestContext::SyncIdentity {
                    identity: iid.clone(),
                };
                let r = self
                    .call(
                        Auth::Own(iid.clone()),
                        Request::get(self.path("/user")),
                        ctx,
                        PLAIN,
                        &[],
                    )
                    .await?;
                let u: WUser = parse_json(&r, "GET /user")?;
                let login = u
                    .login
                    .filter(|l| valid_org_login(l))
                    .ok_or_else(|| protocol("GET /user: login"))?;
                if u.id <= 0 {
                    return Err(protocol("GET /user: id"));
                }
                if ident.role == GhRole::Sync {
                    *self.pat_login.lock().expect("login") = Some(login);
                    for (org, o) in self.cfg.orgs.iter().enumerate() {
                        match self.check_pin(iid, org).await {
                            Ok(()) => {}
                            Err(HostError::CredentialFailure { detail, .. }) => {
                                rej.push(detail);
                                continue;
                            }
                            Err(HostError::Protocol { detail }) => {
                                rej.push(detail);
                                continue;
                            }
                            Err(e) => return Err(e),
                        }
                        match self.first_repo(Auth::Own(iid.clone()), org, false).await? {
                            None => warn.push(format!(
                                "no repository to test a collaborator read on {:?}",
                                o.login
                            )),
                            Some(first) => {
                                if let Some(why) = self
                                    .collaborator_probe(Auth::Own(iid.clone()), org, first)
                                    .await?
                                {
                                    rej.push(format!(
                                        "{why}: the token's owner needs write, maintain or admin (an organisation owner for full coverage), and a classic PAT the repo and read:org scopes (F27)"
                                    ));
                                }
                            }
                        }
                    }
                    warn.push(
                        "a personal access token is tied to a person and shares their 5,000/h; a GitHub App is recommended (§5.2)".into(),
                    );
                }
                // The prefixes are unverified (F49): a contradiction warns.
                let tok = self.secret(iid)?;
                let t = tok.expose();
                let contradicted = match ident.cred {
                    GhCred::Pat => t.starts_with("github_pat_"),
                    _ => t.starts_with("ghp_"),
                };
                if contradicted {
                    warn.push(format!(
                        "declared {:?} but the token prefix suggests the other PAT kind (prefixes unverified, F49)",
                        cred.kind
                    ));
                }
                if cred.expires_at.is_none() {
                    warn.push("expiry unknown: PAT expiry cannot be read over REST; declare expires_at (F49)".into());
                }
            }
            GhCred::UserToken => {
                let ctx = RequestContext::SyncIdentity {
                    identity: iid.clone(),
                };
                let r = self
                    .call(
                        Auth::Own(iid.clone()),
                        Request::get(self.path("/user")),
                        ctx,
                        PLAIN,
                        &[],
                    )
                    .await?;
                let u: WUser = parse_json(&r, "GET /user")?;
                if Some(u.id) != ident.account_id.map(|a| a as i64) {
                    rej.push(format!(
                        "the token belongs to account {}, not the bound {:?}",
                        u.id, ident.account_id
                    ));
                }
            }
        }
        if let Some(w) = crate::cred::expiry_warning(expires_at, UnixMillis(self.clock.now()))
            && !matches!(ident.cred, GhCred::App { .. })
        {
            if w == "expired" {
                rej.push("token expired".into());
            } else {
                warn.push(format!("token {w}"));
            }
        }
        Ok(CredentialReport {
            accepted: rej.is_empty(),
            warnings: warn,
            rejections: rej,
            expires_at,
            scope_full: None,
        })
    }
}

/// A canonical positive decimal repository id.
fn canonical_id(s: &str) -> Option<i64> {
    s.parse::<i64>()
        .ok()
        .filter(|n| *n > 0 && n.to_string() == s)
}

fn ctx_identity(ctx: &RequestContext) -> &IdentityId {
    match ctx {
        RequestContext::SyncIdentity { identity }
        | RequestContext::Resource { identity, .. }
        | RequestContext::UserProbe { identity, .. }
        | RequestContext::Git { identity, .. }
        | RequestContext::SelfCheck { identity, .. } => identity,
    }
}

/// Add the bounded host message to a credential failure (it names the
/// missing permission, F7). Other classes keep their own detail.
/// `head`, then `: message` when the host sent a JSON `message` (R118:
/// otherwise the status in `head` is all that is kept).
fn with_text(head: String, message: &str) -> String {
    if message.is_empty() {
        head
    } else {
        format!("{head}: {message}")
    }
}

fn with_message(e: HostError, message: &str) -> HostError {
    match e {
        HostError::CredentialFailure { identity, detail } if !message.is_empty() => {
            HostError::CredentialFailure {
                identity,
                detail: format!("{detail}: {message}"),
            }
        }
        other => other,
    }
}

/// Query pairs of a path (tests).
#[doc(hidden)]
pub fn query_of(path_and_query: &str) -> Vec<(String, String)> {
    split_query(path_and_query.split_once('?').map_or("", |(_, q)| q)).unwrap_or_default()
}

impl CodeHost for GitHubHost {
    fn id(&self) -> &HostId {
        &self.id
    }
    fn caps(&self) -> &HostCaps {
        &self.caps
    }
    fn cost(&self, op: &Op) -> Cost {
        let rest = |minute: f64| {
            Cost(vec![
                (BucketId(REST.into()), 1.0),
                (BucketId(REST_MINUTE.into()), minute),
            ])
        };
        match op {
            Op::Advertise | Op::Fetch => Cost(vec![
                (BucketId(GIT.into()), 1.0),
                (BucketId(GIT_CONCURRENCY.into()), 1.0),
            ]),
            Op::SyncPermsUser => Cost::one(USER_REST, 1.0),
            Op::Subscribe => rest(WRITE_POINTS),
            Op::ListRepos
            | Op::GetRepo
            | Op::ListPrs
            | Op::SubscriptionHealth
            | Op::SyncPermsRepo
            | Op::ExpandGroup
            | Op::CheckRefAccess
            | Op::ValidateCredential => rest(1.0),
        }
    }
    /// Inventory owns `default_branch` (the listing carries it, F11).
    fn head_is_authoritative(&self, _repo: &RepoMeta) -> bool {
        false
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
    /// All open PRs (the watermark is ignored).
    fn list_prs<'a>(
        &'a self,
        id: &'a Identity,
        repo: &'a HostRepoId,
        _since: Option<Watermark>,
    ) -> BoxFut<'a, Result<Page<PrMeta>, HostError>> {
        Box::pin(self.list_prs_inner(id, repo))
    }
    /// `{git_base}/{org}/{name}.git`, only for a configured organisation
    /// and a valid name; URLs from bodies are never used (S7).
    fn git_remote(&self, repo: &RepoMeta, _id: &Identity) -> Result<GitRemote, HostError> {
        let rest = repo
            .clone_url
            .strip_prefix(self.git_base.as_str())
            .and_then(|r| r.strip_prefix('/'))
            .and_then(|r| r.strip_suffix(".git"))
            .ok_or_else(|| protocol("clone URL is not on this host's git_base"))?;
        match rest.split_once('/') {
            Some((o, n)) if self.cfg.orgs.iter().any(|c| c.login == o) && valid_repo_name(n) => {
                Ok(GitRemote {
                    url: repo.clone_url.clone(),
                    transport: GitTransport::Https,
                })
            }
            _ => Err(protocol("clone URL path is not org/name")),
        }
    }
    /// The organisation's installation token (App, refused below 15 min of
    /// life) or the PAT, as a Basic header (§5.5). Never mints: the daemon
    /// refreshes before each tick.
    fn git_cred_for(&self, repo: &RepoMeta, id: &Identity) -> Result<Option<GitCred>, HostError> {
        self.git_cred_inner(repo, id).map(Some)
    }
    fn subscribe<'a>(
        &'a self,
        id: &'a Identity,
        scope: &'a SubScope,
        target: &'a ReceiverTarget,
    ) -> BoxFut<'a, Result<Subscription, HostError>> {
        Box::pin(self.subscribe_inner(id, scope, target))
    }
    fn subscription_health<'a>(
        &'a self,
        id: &'a Identity,
        sub: &'a Subscription,
    ) -> BoxFut<'a, Result<SubHealth, HostError>> {
        Box::pin(self.subscription_health_inner(id, sub))
    }
    /// Pure apart from delivery counters: reads only the event name,
    /// `action` and numeric ids (§9.3, S2).
    fn parse_hint(&self, d: &Delivery) -> Vec<Hint> {
        self.parse_hint_inner(d)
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
    /// No group subject is ever emitted (§7.1).
    fn expand_group<'a>(
        &'a self,
        _id: &'a Identity,
        _g: &'a HostGroup,
    ) -> BoxFut<'a, Result<GroupSnapshot, HostError>> {
        Box::pin(std::future::ready(Err(protocol(
            "github emits no group subjects (effective collaborator listing)",
        ))))
    }
    fn check_ref_access<'a>(
        &'a self,
        _id: &'a Identity,
        _acct: &'a HostAccount,
        _repo: &'a HostRepoId,
        _r: &'a str,
    ) -> BoxFut<'a, Result<RefAccess, HostError>> {
        Box::pin(std::future::ready(Err(protocol(
            "github has no ref-level read ACL",
        ))))
    }
    fn validate_credential<'a>(
        &'a self,
        cred: &'a CredentialRecord,
    ) -> BoxFut<'a, Result<CredentialReport, HostError>> {
        Box::pin(self.validate_inner(cred))
    }
}

#[cfg(test)]
mod tests;
