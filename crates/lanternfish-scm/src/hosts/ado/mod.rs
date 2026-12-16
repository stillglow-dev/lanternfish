//! The Azure DevOps adapter, Services and Server (design §20).
//!
//! Slices A1–A4, A6 and A8: wire types, the version probe, credentials,
//! the client (paging, classification, the TSTU cost model), inventory
//! with its lifecycle, repo-centric permissions ([`perms`], evaluator in
//! [`acl`]) and service hooks ([`hooks`]). Identity resolution from
//! (`tid`, `oid`) or UPN (A5) and user-centric sync (A7) are not built:
//! links are storage keys, and `sync_perms_user` returns an error, never
//! an empty snapshot.
//!
//! - **One adapter, two flavours** ([`AdoFlavor`]). Services talks to fixed
//!   origins only ([`SERVICES_ORIGIN`], [`LOGIN_ORIGIN`], [`IMDS_ORIGIN`]),
//!   never to a `url` or `_links` from a response (the wire types do not
//!   even declare them). Server talks to one configured origin plus a
//!   validated collection path. Both path prefixes are held here and
//!   prepended to every request, because the transport takes a bare origin.
//! - **Versions**: Services uses `7.1`. Server probes `7.1` and falls back
//!   to `7.0` once, only on a 400 that names an unsupported version; the
//!   choice is cached and re-probed after any later version error (§20.1).
//! - **Inventory**: projects (`stateFilter=wellFormed`) are listed whole,
//!   with `$top`/`$skip` pages that overlap by one entry, so a concurrent
//!   insert or delete is seen as a shift and fails the listing instead of
//!   skipping a project. Then one [`Page`] per project (sorted by GUID) of
//!   that project's repos; the page token is the next project's GUID, so a
//!   resumed listing after a restart never skips a project. Any error
//!   fails the whole listing, never a shorter list: the daemon marks a
//!   repo missing from two listings as gone.
//! - **Repo records**: the repo GUID is the [`HostRepoId`]; the display
//!   name is `<host>/<project>/<repo>`, so a rename or a transfer between
//!   projects is a `Renamed` event. `isDisabled` is `RepoMeta::disabled`
//!   (a policy hard exclusion). `isInMaintenance` is tracked here and only
//!   makes [`CodeHost::skip_reconcile`] true: the repo keeps its last tips
//!   and permissions. Visibility is the project's; only an explicit
//!   `public` is public. A project or repo name that cannot be put in a git
//!   URL safely keeps the repo listed but unsyncable ([`AdoHost::unsyncable`]).
//! - **Tips** come only from `ls-remote` (S2). [`AdoHost::list_refs_rest`]
//!   is for diagnostics; [`CodeHost::list_prs`] reads open PR metadata.
//! - **Cost**: Services charges one TSTU bucket per identity (200 per
//!   sliding 5 min [AD24], metered at 80 %), with a per-operation EWMA of
//!   `X-RateLimit-Cost` and pessimistic priors; Server uses a configured
//!   request window. A 200 with `Retry-After` is used and pauses the bucket.

pub mod acl;
pub mod auth;
pub mod client;
pub mod hooks;
pub mod perms;
pub mod wire;

use std::collections::{BTreeMap, BTreeSet};
use std::sync::atomic::AtomicU64;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde::de::DeserializeOwned;

use crate::caps::{HostCaps, HostKind, Transport as GitTransport};
use crate::cost::{Bucket, BucketKind, Cost, LimitSource};
use crate::cred::{CredentialRecord, CredentialReport, IdentityRole, Secret};
use crate::error::{BucketId, Classified, HostError, RequestContext, ResourceRef};
use crate::gitx::GitCred;
use crate::host::{
    BoxFut, CodeHost, Delivery, GitRemote, GroupSnapshot, Hint, Identity, Op, Page, PageToken,
    PrMeta, ReceiverTarget, RefAccess, SubHealth, SubScope, Subscription, UserCredHandle,
    Watermark,
};
use crate::http::{HeaderValue, Request, Response, Transport, TransportError, origin_of};
use crate::model::{
    HostAccount, HostGroup, HostId, HostRepoId, IdentityId, PermSnapshot, RepoKey, RepoMeta,
    UnixMillis, Visibility, valid_ref_name,
};

use auth::{AdoCred, CachedToken};
use client::{BodyFacts, Flags, body_facts, classify_ado, rate_facts};
use wire::{List, WDeletedRepo, WProject, WPull, WRef, WRepo};

/// The Services origin for Git, Core, Security and Hooks.
pub const SERVICES_ORIGIN: &str = "https://dev.azure.com";
/// The Entra token origin.
pub const LOGIN_ORIGIN: &str = "https://login.microsoftonline.com";
/// The Services origin for Identities and Graph.
pub const VSSPS_ORIGIN: &str = "https://vssps.dev.azure.com";
/// The Services origin for user entitlements.
pub const VSAEX_ORIGIN: &str = "https://vsaex.dev.azure.com";
/// The Azure instance metadata endpoint (managed identity). The only
/// plain-http origin any adapter may call; a constant, never configured.
pub const IMDS_ORIGIN: &str = "http://169.254.169.254";
/// REST timeout for ADO hosts: ADO delays a throttled request by up to
/// 30 s and still answers 200 [AD24], so the daemon's 30 s default would
/// turn the delay into a retry storm (design §20.1, A-M6).
pub const REST_TIMEOUT: Duration = Duration::from_secs(75);
/// The TSTU bucket (Services).
pub const TSTU_BUCKET: &str = "tstu";
/// The request-window bucket (Server).
pub const REST_BUCKET: &str = "rest";
/// The git concurrency bucket.
pub const GIT_BUCKET: &str = "git";
/// TSTU limit per identity per sliding 5 minutes [AD24].
pub const TSTU_LIMIT: f64 = 200.0;
/// Fraction of a learned or documented limit the client meters to.
pub const METER_FRACTION: f64 = 0.8;
/// Learned `X-RateLimit-Limit` values below this are ignored **[T]**
/// (the documented limit is 200; scaled, the floor stays well above
/// [`MAX_OP_TSTU`]).
pub const MIN_LEARNED_TSTU_LIMIT: f64 = 50.0;
/// Ceiling on the learned TSTU cost of one operation **[T]** (one header
/// cannot make an operation cost more than a bucket holds).
pub const MAX_OP_TSTU: f64 = 10.0;
/// Prior TSTU cost of one REST call before any `X-RateLimit-Cost`.
pub const PRIOR_REST_TSTU: f64 = 0.05;
/// Prior TSTU cost of one `ls-remote` or fetch (deliberately pessimistic).
pub const PRIOR_GIT_TSTU: f64 = 0.5;
/// Pause of permission REST after a throttle signal without a
/// `Retry-After` **[T]**.
pub const THROTTLE_DEFAULT: Duration = Duration::from_secs(30);
/// Refs listing page size (the documented maximum).
const REFS_TOP: u32 = 1000;

/// The product behind a host.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum AdoFlavor {
    Services,
    Server,
}

impl AdoFlavor {
    pub fn kind(self) -> HostKind {
        match self {
            Self::Services => HostKind::AdoServices,
            Self::Server => HostKind::AdoServer,
        }
    }
}

/// A REST API version this adapter speaks.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ApiVersion {
    V7_1,
    V7_0,
}

impl ApiVersion {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::V7_1 => "7.1",
            Self::V7_0 => "7.0",
        }
    }
}

/// Adapter configuration.
#[derive(Debug, Clone)]
pub struct AdoConfig {
    pub flavor: AdoFlavor,
    /// Services: the organization name.
    pub organization: Option<String>,
    /// Services: the Entra tenant (GUID or domain) for service principals.
    pub tenant_id: Option<String>,
    /// Server: the collection path (`/tfs/DefaultCollection`).
    pub collection_path: Option<String>,
    /// `$top` for project and PR pages (pages overlap by one entry).
    pub page_limit: u32,
    /// Pages per listing before it fails (never truncates).
    pub max_pages: u32,
    /// A repo listing this large is refused as possibly cut (§20.3). Keep
    /// it below the transport's body cap.
    pub repo_list_cap: u64,
    /// Server: configured request rate (no limits are documented).
    pub server_rate_per_s: f64,
    /// Concurrent git operations per identity.
    pub git_concurrency: u32,
    /// Server: how access levels are known (§20.5).
    pub server_access: perms::ServerAccess,
    /// Group descriptors the operator declares complete (§20.5).
    pub complete_groups: Vec<String>,
    /// §20.11 N1 answered "effectiveAllow includes groups": a grant then
    /// needs the host path's Allow too. Default false (no host Deny only).
    pub host_effective_includes_groups: bool,
    /// Descriptors or ids per Identities / ACL Query call **[T]**.
    pub descriptor_batch: usize,
    /// Longest a permission-sweep cache is reused **[T]**.
    pub perm_cache_ttl: Duration,
    /// Subscribe to PR events (a policy uses `open_pr_sources`).
    pub pr_events: bool,
}

impl AdoConfig {
    pub fn services(organization: &str) -> Self {
        Self {
            flavor: AdoFlavor::Services,
            organization: Some(organization.into()),
            tenant_id: None,
            collection_path: None,
            page_limit: 100,
            max_pages: 2000,
            repo_list_cap: 16 << 20,
            server_rate_per_s: 10.0,
            git_concurrency: 4,
            server_access: perms::ServerAccess::Undeclared,
            complete_groups: Vec::new(),
            host_effective_includes_groups: false,
            descriptor_batch: 40,
            perm_cache_ttl: Duration::from_secs(600),
            pr_events: false,
        }
    }
    pub fn server(collection_path: &str) -> Self {
        Self {
            flavor: AdoFlavor::Server,
            organization: None,
            collection_path: Some(collection_path.into()),
            ..Self::services("x")
        }
    }
}

/// The transports an ADO host uses. Services needs `vssps` (Identities)
/// and `vsaex` (entitlements) for permissions, `login` for service
/// principals and `imds` for a managed identity; Server uses `core` only.
#[derive(Debug, Clone)]
pub struct AdoTransports {
    pub core: Arc<dyn Transport>,
    pub login: Option<Arc<dyn Transport>>,
    pub imds: Option<Arc<dyn Transport>>,
    pub vssps: Option<Arc<dyn Transport>>,
    pub vsaex: Option<Arc<dyn Transport>>,
}

/// Which ADO service a request goes to (Server: always the collection).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Svc {
    Core,
    Vssps,
    Vsaex,
}

/// A configured identity.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AdoIdentity {
    pub role: IdentityRole,
    pub cred: AdoCred,
}

/// A monotonic clock in milliseconds (injectable for token-cache tests).
pub type Clock = Arc<dyn Fn() -> u64 + Send + Sync>;

fn system_clock() -> Clock {
    let start = Instant::now();
    Arc::new(move || start.elapsed().as_millis() as u64)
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

fn parse_list<T: DeserializeOwned>(r: &Response, endpoint: &str) -> Result<Vec<T>, HostError> {
    parse_json::<List<T>>(r, endpoint)?
        .items()
        .map_err(|e| protocol(format!("{endpoint}: {e}")))
}

/// Operations whose REST calls belong to the permission round.
fn is_perm_op(op: &str) -> bool {
    matches!(op, "sync_perms_repo" | "expand_group")
}

fn op_key(op: &Op) -> &'static str {
    match op {
        Op::ListRepos => "list_repos",
        Op::GetRepo => "get_repo",
        Op::ListPrs => "list_prs",
        Op::Advertise => "advertise",
        Op::Fetch => "fetch",
        Op::Subscribe => "subscribe",
        Op::SubscriptionHealth => "subscription_health",
        Op::SyncPermsRepo => "sync_perms_repo",
        Op::SyncPermsUser => "sync_perms_user",
        Op::ExpandGroup => "expand_group",
        Op::CheckRefAccess => "check_ref_access",
        Op::ValidateCredential => "validate_credential",
    }
}

/// An Azure DevOps host (Services or Server).
pub struct AdoHost {
    id: HostId,
    caps: HostCaps,
    cfg: AdoConfig,
    t: AdoTransports,
    /// `/{org}` or the collection path: prepended to every REST path.
    base: String,
    identities: BTreeMap<IdentityId, AdoIdentity>,
    version: Mutex<Option<ApiVersion>>,
    tokens: Mutex<BTreeMap<IdentityId, CachedToken>>,
    clock: Clock,
    /// The last complete project listing, sorted by GUID, with the time
    /// its read started: a permission snapshot that takes a project's
    /// visibility from it is no fresher than that (F1, perm-freshness).
    projects: Mutex<Option<(Vec<WProject>, UnixMillis)>>,
    /// Repo GUID → project GUID for the listing in progress.
    listing: Mutex<BTreeMap<String, String>>,
    maintenance: Mutex<BTreeSet<String>>,
    unsyncable: Mutex<BTreeSet<String>>,
    /// Learned TSTU cost per operation (EWMA of `X-RateLimit-Cost`).
    costs: Mutex<BTreeMap<&'static str, f64>>,
    limits: Mutex<Vec<(BucketId, f64)>>,
    remaining: Mutex<Option<f64>>,
    throttle: crate::host::ThrottleSignals,
    /// (GenericRead, GENERIC_READ), resolved by name once.
    bits: Mutex<Option<(i64, i64)>>,
    perm_cache: Mutex<perms::PermCache>,
    links: Mutex<Option<BTreeSet<String>>>,
    eval_disagree: AtomicU64,
    cross_project_events: AtomicU64,
    /// Permission REST requests sent (the daemon charges them to the
    /// budget after each repo).
    perm_calls: AtomicU64,
    /// Permission REST requests the host blocked (429).
    perm_blocked: AtomicU64,
    /// Clock times (ms): (pause, block). The pause is set by any throttle
    /// signal (429, or a delayed 200 with `Retry-After`); the daemon waits
    /// it out between repos. The block is set by a 429 only: until then a
    /// permission call fails fast without touching the network.
    perm_paused_until: Mutex<(u64, u64)>,
}

impl std::fmt::Debug for AdoHost {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AdoHost")
            .field("id", &self.id)
            .field("flavor", &self.cfg.flavor)
            .field("base", &self.base)
            .finish_non_exhaustive()
    }
}

impl AdoHost {
    pub fn new(
        id: HostId,
        cfg: AdoConfig,
        t: AdoTransports,
        identities: BTreeMap<IdentityId, AdoIdentity>,
    ) -> Result<Self, HostError> {
        if cfg.page_limit < 2 || cfg.max_pages == 0 || cfg.repo_list_cap == 0 {
            return Err(protocol(
                "page_limit must be at least 2 (pages overlap by one); max_pages and repo_list_cap positive",
            ));
        }
        if !(cfg.server_rate_per_s.is_finite() && cfg.server_rate_per_s > 0.0)
            || cfg.git_concurrency == 0
        {
            return Err(protocol(
                "server_rate_per_s and git_concurrency must be positive",
            ));
        }
        let base = match cfg.flavor {
            AdoFlavor::Services => {
                if t.core.origin() != SERVICES_ORIGIN {
                    return Err(protocol(format!(
                        "Services REST goes to {SERVICES_ORIGIN} only (origins are configured, never learned)"
                    )));
                }
                if t.login.as_ref().is_some_and(|l| l.origin() != LOGIN_ORIGIN) {
                    return Err(protocol(format!(
                        "Entra tokens come from {LOGIN_ORIGIN} only"
                    )));
                }
                if t.imds.as_ref().is_some_and(|l| l.origin() != IMDS_ORIGIN) {
                    return Err(protocol(format!(
                        "managed-identity tokens come from {IMDS_ORIGIN} only"
                    )));
                }
                if t.vssps.as_ref().is_some_and(|l| l.origin() != VSSPS_ORIGIN) {
                    return Err(protocol(format!("Identities go to {VSSPS_ORIGIN} only")));
                }
                if t.vsaex.as_ref().is_some_and(|l| l.origin() != VSAEX_ORIGIN) {
                    return Err(protocol(format!("entitlements go to {VSAEX_ORIGIN} only")));
                }
                if let Some(tn) = &cfg.tenant_id
                    && !wire::valid_tenant(tn)
                {
                    return Err(protocol("tenant_id is not a GUID or a domain name"));
                }
                match &cfg.organization {
                    Some(o) if wire::valid_org(o) => format!("/{o}"),
                    _ => return Err(protocol("Services needs a valid organization name")),
                }
            }
            AdoFlavor::Server => {
                if origin_of(t.core.origin()).as_deref() != Some(t.core.origin()) {
                    return Err(protocol("transport origin must be a bare http(s) origin"));
                }
                if t.login.is_some() || t.imds.is_some() {
                    return Err(protocol(
                        "Azure DevOps Server takes a PAT; no Entra transports",
                    ));
                }
                if t.vssps.is_some() || t.vsaex.is_some() {
                    return Err(protocol(
                        "Azure DevOps Server serves Identities from the collection; no Services origins",
                    ));
                }
                match &cfg.collection_path {
                    Some(p) if wire::valid_collection_path(p) => p.clone(),
                    _ => {
                        return Err(protocol(
                            "Server needs a plain collection path such as /tfs/DefaultCollection",
                        ));
                    }
                }
            }
        };
        if cfg.descriptor_batch == 0 {
            return Err(protocol("descriptor_batch must be positive"));
        }
        let mut caps = HostCaps::defaults(cfg.flavor.kind());
        // Design §20.13 A-M2, set here rather than in caps.rs: the host
        // path is unverified (N1), so the adapter evaluates itself.
        caps.repo_centric_perms = crate::caps::RepoCentric::SelfEvaluated;
        Ok(Self {
            id,
            caps,
            cfg,
            t,
            base,
            identities,
            version: Mutex::new(None),
            tokens: Mutex::new(BTreeMap::new()),
            clock: system_clock(),
            projects: Mutex::new(None),
            listing: Mutex::new(BTreeMap::new()),
            maintenance: Mutex::new(BTreeSet::new()),
            unsyncable: Mutex::new(BTreeSet::new()),
            costs: Mutex::new(BTreeMap::new()),
            limits: Mutex::new(Vec::new()),
            remaining: Mutex::new(None),
            throttle: crate::host::ThrottleSignals::default(),
            bits: Mutex::new(None),
            perm_cache: Mutex::new(perms::PermCache::default()),
            links: Mutex::new(None),
            eval_disagree: AtomicU64::new(0),
            cross_project_events: AtomicU64::new(0),
            perm_calls: AtomicU64::new(0),
            perm_blocked: AtomicU64::new(0),
            perm_paused_until: Mutex::new((0, 0)),
        })
    }

    /// Replace the token-cache clock (tests).
    pub fn with_clock(mut self, clock: Clock) -> Self {
        self.clock = clock;
        self
    }

    pub fn flavor(&self) -> AdoFlavor {
        self.cfg.flavor
    }

    /// Bucket definitions for one identity's budget (§20.9).
    pub fn default_buckets(&self) -> Vec<Bucket> {
        let git = Bucket {
            id: BucketId(GIT_BUCKET.into()),
            kind: BucketKind::Concurrency {
                slots: self.cfg.git_concurrency,
            },
            source: LimitSource::Configured,
        };
        match self.cfg.flavor {
            AdoFlavor::Services => vec![
                Bucket {
                    id: BucketId(TSTU_BUCKET.into()),
                    kind: BucketKind::SlidingWindow {
                        limit: TSTU_LIMIT * METER_FRACTION,
                        window: Duration::from_secs(300),
                    },
                    source: LimitSource::Documented,
                },
                git,
            ],
            AdoFlavor::Server => vec![
                Bucket {
                    id: BucketId(REST_BUCKET.into()),
                    kind: BucketKind::Window {
                        limit: self.cfg.server_rate_per_s,
                        window: Duration::from_secs(1),
                    },
                    source: LimitSource::Configured,
                },
                git,
            ],
        }
    }

    /// Limits learned from `X-RateLimit-Limit` since the last call, already
    /// scaled to the metering fraction, for `Budget::learn_limit` (which
    /// only ever lowers a limit).
    pub fn drain_learned_limits(&self) -> Vec<(BucketId, f64)> {
        std::mem::take(&mut *self.limits.lock().expect("limits"))
    }

    /// Permission REST requests sent so far (ACL Query, Identities,
    /// entitlements, namespaces). The daemon charges the difference to the
    /// budget's `perm_sweep` tier after each repo.
    pub fn perm_calls_issued(&self) -> u64 {
        self.perm_calls.load(std::sync::atomic::Ordering::Relaxed)
    }

    /// Permission REST requests the host blocked with a 429 so far (the
    /// fail-fast of a paused call is not counted).
    pub fn perm_blocked_count(&self) -> u64 {
        self.perm_blocked.load(std::sync::atomic::Ordering::Relaxed)
    }

    /// How long permission REST stays paused after the last throttle
    /// signal (`None`: not paused). The daemon waits this out between
    /// repos.
    pub fn perm_paused_for(&self) -> Option<Duration> {
        let until = self.perm_paused_until.lock().expect("pause").0;
        let now = (self.clock)();
        (until > now).then(|| Duration::from_millis(until - now))
    }

    /// How long a 429 blocks permission calls (they fail fast meanwhile).
    fn perm_blocked_for(&self) -> Option<Duration> {
        let until = self.perm_paused_until.lock().expect("pause").1;
        let now = (self.clock)();
        (until > now).then(|| Duration::from_millis(until - now))
    }

    /// Record a throttle signal: `block` for a 429.
    fn pause_perm(&self, retry_after: Option<Duration>, block: bool) {
        let d = retry_after.unwrap_or(THROTTLE_DEFAULT);
        let until = (self.clock)().saturating_add(d.as_millis() as u64);
        let mut p = self.perm_paused_until.lock().expect("pause");
        p.0 = p.0.max(until);
        if block {
            p.1 = p.1.max(until);
        }
    }

    /// The last `X-RateLimit-Remaining` seen (TSTUs before delays start).
    pub fn rate_remaining(&self) -> Option<f64> {
        *self.remaining.lock().expect("remaining")
    }

    /// The api-version in use, once known (Services: always `7.1`).
    pub fn api_version_known(&self) -> Option<ApiVersion> {
        match self.cfg.flavor {
            AdoFlavor::Services => Some(ApiVersion::V7_1),
            AdoFlavor::Server => *self.version.lock().expect("version"),
        }
    }

    /// Repo GUIDs whose project or repo name cannot be put in a git URL
    /// safely (§20.3): listed, never fetched, to be disclosed as unsynced.
    pub fn unsyncable(&self) -> BTreeSet<String> {
        self.unsyncable.lock().expect("unsyncable").clone()
    }

    /// Repo GUIDs the last listing reported as in maintenance.
    pub fn in_maintenance(&self) -> BTreeSet<String> {
        self.maintenance.lock().expect("maintenance").clone()
    }

    /// Forget cached access tokens (a credential rotation).
    pub fn expire_tokens(&self) {
        self.tokens.lock().expect("tokens").clear();
    }

    fn ident(&self, iid: &IdentityId) -> Result<&AdoIdentity, HostError> {
        self.identities
            .get(iid)
            .ok_or_else(|| HostError::CredentialFailure {
                identity: iid.clone(),
                detail: "identity not configured for this host".into(),
            })
    }

    fn repo_key(&self, guid: &str) -> Result<RepoKey, HostError> {
        HostRepoId::new(guid)
            .map(|r| RepoKey::new(self.id.clone(), r))
            .map_err(|e| protocol(e.to_string()))
    }

    fn repo_ref(&self, repo: &HostRepoId) -> ResourceRef {
        ResourceRef::Repo {
            repo: RepoKey::new(self.id.clone(), repo.clone()),
        }
    }

    fn repo_guid(repo: &HostRepoId) -> Result<String, HostError> {
        wire::guid(repo.as_str())
            .ok_or_else(|| protocol(format!("ado repo id {:?} is not a GUID", repo.as_str())))
    }

    /// `{base}{rel}?{query}&api-version={ver}`: one deterministic builder.
    fn url(&self, rel: &str, query: &[(&str, &str)], ver: &str) -> String {
        let mut s = format!("{}{rel}?", self.base);
        for (k, v) in query {
            s.push_str(k);
            s.push('=');
            s.push_str(&wire::encode_segment(v));
            s.push('&');
        }
        s.push_str("api-version=");
        s.push_str(ver);
        s
    }

    /// An access token for an Entra identity, from the cache or the token
    /// endpoint.
    async fn token(&self, iid: &IdentityId, cred: &AdoCred) -> Result<Secret, HostError> {
        let now = (self.clock)();
        if let Some(c) = self.tokens.lock().expect("tokens").get(iid)
            && c.fresh(now)
        {
            return Ok(c.token.clone());
        }
        let fail = |d: &str| HostError::CredentialFailure {
            identity: iid.clone(),
            detail: d.into(),
        };
        let (transport, req) = match cred {
            AdoCred::EntraManagedIdentity { client_id } => (
                self.t
                    .imds
                    .as_ref()
                    .ok_or_else(|| fail("no managed-identity endpoint configured"))?,
                auth::imds_request(client_id.as_deref()),
            ),
            AdoCred::EntraSecret { .. } | AdoCred::EntraFederated { .. } => {
                let tenant = self
                    .cfg
                    .tenant_id
                    .as_deref()
                    .ok_or_else(|| fail("a service principal needs tenant_id"))?;
                (
                    self.t
                        .login
                        .as_ref()
                        .ok_or_else(|| fail("no Entra token endpoint configured"))?,
                    auth::entra_request(iid, tenant, cred)?,
                )
            }
            _ => return Err(fail("not a token credential")),
        };
        let resp = match transport.send(req).await {
            Ok(r) => r,
            Err(TransportError::Connection(d)) => {
                return Err(HostError::Transient {
                    detail: format!("token endpoint: {d}"),
                });
            }
            Err(e) => return Err(protocol(format!("token endpoint: {e}"))),
        };
        let (tok, secs) = match auth::parse_token(iid, &resp) {
            Ok(v) => v,
            Err(e) => {
                if let HostError::Throttled {
                    retry_after,
                    bucket,
                } = &e
                {
                    self.throttle.record(bucket.clone(), *retry_after);
                }
                return Err(e);
            }
        };
        self.tokens.lock().expect("tokens").insert(
            iid.clone(),
            CachedToken::new(tok.clone(), secs, (self.clock)()),
        );
        Ok(tok)
    }

    /// The `Authorization` value for `iid` (REST and git share it [AD38]).
    async fn authorization(&self, iid: &IdentityId) -> Result<Secret, HostError> {
        let ident = self.ident(iid)?;
        let fail = |d: String| HostError::CredentialFailure {
            identity: iid.clone(),
            detail: d,
        };
        if let Some(r) = ident.cred.refusal(self.cfg.flavor) {
            return Err(fail(r));
        }
        match &ident.cred {
            AdoCred::Pat { secret } => {
                let pat = secret.resolve().map_err(|e| fail(e.to_string()))?;
                if pat.expose().is_empty()
                    || !pat.expose().bytes().all(|b| (0x21..0x7f).contains(&b))
                {
                    return Err(fail("PAT is empty or not printable ASCII".into()));
                }
                Ok(auth::pat_header(&pat))
            }
            c => Ok(auth::bearer_header(&self.token(iid, c).await?)),
        }
    }

    /// Git credentials for `iid`: the same `Authorization` as REST, in the
    /// `extraHeader`, never in argv or the URL (S7). Under an Entra token
    /// this is Bearer, which is unverified for git (§20.11 N2): a git 401
    /// then is a credential failure, so tips age and nothing is granted.
    pub async fn git_cred(&self, iid: &IdentityId) -> Result<GitCred, HostError> {
        Ok(GitCred {
            authorization: Some(self.authorization(iid).await?),
        })
    }

    fn learn(&self, op: &'static str, resp: &Response) {
        let r = rate_facts(resp);
        if let Some(c) = r.cost {
            let mut m = self.costs.lock().expect("costs");
            m.entry(op)
                .and_modify(|v| *v = 0.8 * *v + 0.2 * c)
                .or_insert(c);
        }
        // Header values are untrusted: a tiny limit would let one answer
        // push the shared budget's limit below a single call's cost (and
        // `try_charge` then refuses every charge as malformed).
        if let Some(l) = r.limit
            && self.cfg.flavor == AdoFlavor::Services
            && l >= MIN_LEARNED_TSTU_LIMIT
        {
            self.limits
                .lock()
                .expect("limits")
                .push((BucketId(TSTU_BUCKET.into()), l * METER_FRACTION));
        }
        if r.remaining.is_some() {
            *self.remaining.lock().expect("remaining") = r.remaining;
        }
    }

    fn bucket(&self) -> BucketId {
        BucketId(
            match self.cfg.flavor {
                AdoFlavor::Services => TSTU_BUCKET,
                AdoFlavor::Server => REST_BUCKET,
            }
            .into(),
        )
    }

    /// Send with `iid`'s credentials; learn the cost headers. Unclassified.
    fn transport(&self, svc: Svc) -> Result<&Arc<dyn Transport>, HostError> {
        let t = match (self.cfg.flavor, svc) {
            (AdoFlavor::Server, _) | (_, Svc::Core) => Some(&self.t.core),
            (AdoFlavor::Services, Svc::Vssps) => self.t.vssps.as_ref(),
            (AdoFlavor::Services, Svc::Vsaex) => self.t.vsaex.as_ref(),
        };
        t.ok_or_else(|| {
            protocol(format!(
                "no {svc:?} transport configured (Services needs {VSSPS_ORIGIN} and {VSAEX_ORIGIN} for permissions)"
            ))
        })
    }

    async fn send(
        &self,
        svc: Svc,
        iid: &IdentityId,
        op: &'static str,
        mut req: Request,
    ) -> Result<(Response, BodyFacts, String), HostError> {
        let transport = self.transport(svc)?;
        let auth = self.authorization(iid).await?;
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
        let resp = match transport.send(req).await {
            Ok(r) => r,
            Err(TransportError::Connection(d)) => {
                return Err(HostError::Transient {
                    detail: format!("{endpoint}: {d}"),
                });
            }
            Err(e) => return Err(protocol(format!("{endpoint}: {e}"))),
        };
        self.learn(op, &resp);
        let facts = body_facts(&resp);
        if facts.version_error && self.cfg.flavor == AdoFlavor::Server {
            // Re-probe on the next call (§20.1).
            *self.version.lock().expect("version") = None;
        }
        Ok((resp, facts, endpoint))
    }

    /// Send and classify (design §3.1, §20.10).
    async fn call(
        &self,
        iid: &IdentityId,
        op: &'static str,
        req: Request,
        ctx: RequestContext,
        flags: Flags,
    ) -> Result<Response, HostError> {
        self.call_on(Svc::Core, iid, op, req, ctx, flags).await
    }

    /// [`Self::call`] on another service's transport.
    async fn call_on(
        &self,
        svc: Svc,
        iid: &IdentityId,
        op: &'static str,
        req: Request,
        ctx: RequestContext,
        flags: Flags,
    ) -> Result<Response, HostError> {
        let perm = is_perm_op(op);
        if perm {
            // Fail fast while ADO blocks the identity: the permission
            // round must not keep a blocked identity busy [AD24]. The fast
            // path does not extend the block. A delayed 200 does not block
            // (ADO's delay already slows the calls of the repo in hand);
            // the daemon waits its pause out before the next repo.
            if let Some(d) = self.perm_blocked_for() {
                return Err(HostError::Throttled {
                    retry_after: Some(d),
                    bucket: self.bucket(),
                });
            }
            self.perm_calls
                .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        }
        let (resp, facts, endpoint) = self.send(svc, iid, op, req).await?;
        match classify_ado(
            self.cfg.flavor.kind(),
            &resp,
            &facts,
            ctx,
            endpoint,
            flags,
            self.bucket(),
        ) {
            Classified::Ok => Ok(resp),
            Classified::OkThrottled {
                retry_after,
                bucket,
            } => {
                self.throttle.record(bucket, Some(retry_after));
                self.pause_perm(Some(retry_after), false);
                Ok(resp)
            }
            Classified::Err(e) => {
                if let HostError::Throttled {
                    retry_after,
                    bucket,
                } = &e
                {
                    self.throttle.record(bucket.clone(), *retry_after);
                    // A block pauses at least a second, so a `Retry-After:
                    // 0` cannot turn the round into a tight loop.
                    self.pause_perm(
                        Some(
                            retry_after
                                .unwrap_or(THROTTLE_DEFAULT)
                                .max(Duration::from_secs(1)),
                        ),
                        true,
                    );
                    if perm {
                        self.perm_blocked
                            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                    }
                }
                if matches!(e, HostError::Transient { .. })
                    && matches!(op, "subscribe" | "subscription_health")
                    && let Some(delay) = client::retry_after(&resp)
                {
                    self.throttle.record(self.bucket(), Some(delay));
                }
                Err(e)
            }
        }
    }

    /// The api-version to use, probing Server once (§20.1).
    pub async fn api_version(&self, iid: &IdentityId) -> Result<ApiVersion, HostError> {
        if let Some(v) = self.api_version_known() {
            return Ok(v);
        }
        let ctx = RequestContext::SyncIdentity {
            identity: iid.clone(),
        };
        for v in [ApiVersion::V7_1, ApiVersion::V7_0] {
            let req = Request::get(self.url("/_apis/projects", &[("$top", "1")], v.as_str()));
            let (resp, facts, endpoint) = self.send(Svc::Core, iid, "probe_version", req).await?;
            if facts.version_error && v == ApiVersion::V7_1 {
                continue;
            }
            return match classify_ado(
                self.cfg.flavor.kind(),
                &resp,
                &facts,
                ctx.clone(),
                endpoint,
                Flags::default(),
                self.bucket(),
            ) {
                Classified::Ok | Classified::OkThrottled { .. } => {
                    *self.version.lock().expect("version") = Some(v);
                    Ok(v)
                }
                Classified::Err(e) => Err(e),
            };
        }
        Err(protocol(
            "the server supports neither api-version 7.1 nor 7.0",
        ))
    }

    /// Every well-formed project, sorted by GUID (module docs: paging).
    pub async fn list_projects(&self, iid: &IdentityId) -> Result<Vec<WProject>, HostError> {
        self.list_projects_op(iid, "list_repos").await
    }

    async fn list_projects_op(
        &self,
        iid: &IdentityId,
        op: &'static str,
    ) -> Result<Vec<WProject>, HostError> {
        let ver = self.api_version(iid).await?.as_str();
        let ctx = RequestContext::SyncIdentity {
            identity: iid.clone(),
        };
        let top = self.cfg.page_limit.to_string();
        let endpoint = "/_apis/projects";
        let mut out: Vec<WProject> = Vec::new();
        let mut seen: BTreeSet<String> = BTreeSet::new();
        for page in 0..self.cfg.max_pages {
            let skip = out.len().saturating_sub(1).to_string();
            let path = self.url(
                endpoint,
                &[
                    ("stateFilter", "wellFormed"),
                    ("$top", &top),
                    ("$skip", &skip),
                ],
                ver,
            );
            let resp = self
                .call(iid, op, Request::get(path), ctx.clone(), Flags::default())
                .await?;
            let mut items: Vec<WProject> = parse_list(&resp, endpoint)?;
            if page > 0 {
                // Asked one entry early: the page must start with the
                // previous page's last project, or the listing shifted.
                let prev = out.last().expect("page > 0 has items");
                match items.first() {
                    Some(f) if wire::guid(&f.id).as_deref() == Some(prev.id.as_str()) => {
                        items.remove(0);
                    }
                    _ => {
                        return Err(HostError::Transient {
                            detail: format!(
                                "{endpoint}: listing shifted between pages (concurrent change); retried on the next pass"
                            ),
                        });
                    }
                }
            }
            if items.is_empty() {
                out.retain(WProject::well_formed);
                out.sort_by(|a, b| a.id.cmp(&b.id));
                return Ok(out);
            }
            for mut p in items {
                let g = wire::guid(&p.id)
                    .ok_or_else(|| protocol(format!("{endpoint}: project id is not a GUID")))?;
                if !seen.insert(g.clone()) {
                    return Err(protocol(format!("{endpoint}: project {g} repeated")));
                }
                p.id = g;
                out.push(p);
            }
        }
        Err(protocol(format!(
            "{endpoint}: more than {} pages; refusing a partial listing",
            self.cfg.max_pages
        )))
    }

    /// One project's repos (no paging is documented [AD8]; a body at the
    /// cap is refused as possibly cut).
    async fn project_repos(
        &self,
        iid: &IdentityId,
        op: &'static str,
        project: &WProject,
    ) -> Result<Vec<WRepo>, HostError> {
        let ver = self.api_version(iid).await?.as_str();
        let endpoint = "/{project}/_apis/git/repositories";
        let path = self.url(
            &format!("/{}/_apis/git/repositories", project.id),
            &[("includeHidden", "true")],
            ver,
        );
        let ctx = RequestContext::SyncIdentity {
            identity: iid.clone(),
        };
        let resp = self
            .call(iid, op, Request::get(path), ctx, Flags::default())
            .await?;
        if resp.body.len() as u64 >= self.cfg.repo_list_cap {
            return Err(protocol(format!(
                "{endpoint}: body at the {} byte cap; refusing a possibly cut listing",
                self.cfg.repo_list_cap
            )));
        }
        let repos: Vec<WRepo> = parse_list(&resp, endpoint)?;
        let mut out = Vec::with_capacity(repos.len());
        let mut seen = BTreeSet::new();
        for mut w in repos {
            let g = wire::guid(&w.id)
                .ok_or_else(|| protocol(format!("{endpoint}: repo id is not a GUID")))?;
            if wire::guid(&w.project.id).as_deref() != Some(project.id.as_str()) {
                return Err(protocol(format!(
                    "{endpoint}: repo {g} names another project"
                )));
            }
            if !seen.insert(g.clone()) {
                return Err(protocol(format!("{endpoint}: repo {g} repeated")));
            }
            w.id = g;
            out.push(w);
        }
        Ok(out)
    }

    /// The git remote for (project name, repo name), or `None` when a name
    /// cannot be put in a URL safely (§20.3).
    fn git_url(&self, project: &str, repo: &str) -> Option<String> {
        (wire::valid_name(project) && wire::valid_name(repo)).then(|| {
            format!(
                "{}{}/{}/_git/{}",
                self.t.core.origin(),
                self.base,
                wire::encode_segment(project),
                wire::encode_segment(repo)
            )
        })
    }

    /// Build a record; `visibility` is the project's (fail closed).
    fn meta(&self, w: &WRepo, project: &WProject) -> Result<RepoMeta, HostError> {
        let clone_url = self.git_url(&project.name, &w.name);
        {
            let mut u = self.unsyncable.lock().expect("unsyncable");
            if clone_url.is_some() {
                u.remove(&w.id);
            } else {
                u.insert(w.id.clone());
            }
            let mut m = self.maintenance.lock().expect("maintenance");
            if w.is_in_maintenance {
                m.insert(w.id.clone());
            } else {
                m.remove(&w.id);
            }
        }
        let fork_of = match (&w.parent, w.is_fork) {
            (Some(p), true) => match wire::guid(&p.id) {
                Some(g) => Some(self.repo_key(&g)?),
                None => None,
            },
            _ => None,
        };
        let name = |s: &str| -> String {
            s.chars()
                .map(|c| if c.is_control() || c == '/' { '_' } else { c })
                .collect()
        };
        Ok(RepoMeta {
            key: self.repo_key(&w.id)?,
            repo_id: format!("{}/{}/{}", self.id, name(&project.name), name(&w.name)),
            clone_url: clone_url.unwrap_or_default(),
            // `HEAD` from our own ls-remote is authoritative (§20.3).
            default_branch: None,
            visibility: if project.public() {
                Visibility::Public
            } else {
                Visibility::Private
            },
            archived: false,
            disabled: w.is_disabled,
            fork_of,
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
        let op = "list_repos";
        let after = match &page {
            None => None,
            Some(t) => Some(wire::guid(&t.0).ok_or_else(|| protocol("bad page token"))?),
        };
        let cached = if after.is_some() {
            self.projects
                .lock()
                .expect("projects")
                .as_ref()
                .map(|(p, _)| p.clone())
        } else {
            None
        };
        let projects = match cached {
            Some(p) => p,
            None => {
                let read_at = UnixMillis::now();
                let p = self.list_projects_op(&id.id, op).await?;
                *self.projects.lock().expect("projects") = Some((p.clone(), read_at));
                p
            }
        };
        if after.is_none() {
            self.listing.lock().expect("listing").clear();
        }
        let start = match &after {
            None => 0,
            Some(g) => projects.partition_point(|p| p.id.as_str() < g.as_str()),
        };
        let Some(project) = projects.get(start) else {
            return Ok(Page {
                items: vec![],
                next: None,
            });
        };
        let repos = self.project_repos(&id.id, op, project).await?;
        let mut items = Vec::with_capacity(repos.len());
        {
            let mut seen = self.listing.lock().expect("listing");
            for w in &repos {
                if let Some(other) = seen.get(&w.id)
                    && other != &project.id
                {
                    return Err(protocol(format!("repo {} listed under two projects", w.id)));
                }
                seen.insert(w.id.clone(), project.id.clone());
            }
        }
        for w in &repos {
            items.push(self.meta(w, project)?);
        }
        Ok(Page {
            items,
            next: projects.get(start + 1).map(|p| PageToken(p.id.clone())),
        })
    }

    async fn repo_raw(&self, iid: &IdentityId, repo: &HostRepoId) -> Result<WRepo, HostError> {
        let g = Self::repo_guid(repo)?;
        let ver = self.api_version(iid).await?.as_str();
        let ctx = RequestContext::Resource {
            identity: iid.clone(),
            resource: self.repo_ref(repo),
        };
        let path = self.url(&format!("/_apis/git/repositories/{g}"), &[], ver);
        let resp = self
            .call(iid, "get_repo", Request::get(path), ctx, Flags::default())
            .await?;
        let mut w: WRepo = parse_json(&resp, "/_apis/git/repositories/{id}")?;
        if wire::guid(&w.id).as_deref() != Some(g.as_str()) {
            // The answer is about another repo: ours is not there.
            return Err(HostError::ResourceGone {
                resource: self.repo_ref(repo),
                confirmed: false,
            });
        }
        w.id = g;
        w.project.id =
            wire::guid(&w.project.id).ok_or_else(|| protocol("repo project id is not a GUID"))?;
        Ok(w)
    }

    /// Before and after every git exchange (R61 B2): repo `repo`, read by
    /// its GUID, is still the one the clone URL names. The URL is built
    /// from the project and repo names, and only a listing rewrites the
    /// stored one, so after a rename and a new repo under the old name (or
    /// a move between projects) the URL serves another repository. Then
    /// `Transient` (naming no repository or ref), never a fetch; the next
    /// listing stores the new location. The URL is rebuilt as
    /// [`Self::git_url`] builds it, without [`Self::meta`]'s bookkeeping
    /// (the unsyncable and maintenance sets stay the listing's). A repo
    /// gone, or answered as another, fails the attempt too.
    pub async fn confirm_git_location(
        &self,
        id: &Identity,
        repo: &RepoMeta,
        url: &str,
    ) -> Result<(), HostError> {
        if repo.key.host != self.id {
            return Err(protocol("repo belongs to another host"));
        }
        let w = self.repo_raw(&id.id, &repo.key.repo).await?;
        if self.git_url(&w.project.name, &w.name).as_deref() != Some(url) {
            return Err(HostError::Transient {
                detail: "the git URL no longer names this repository; waiting for the next listing"
                    .into(),
            });
        }
        Ok(())
    }

    async fn get_repo_inner(
        &self,
        id: &Identity,
        repo: &HostRepoId,
    ) -> Result<RepoMeta, HostError> {
        let w = self.repo_raw(&id.id, repo).await?;
        // Get Repository may omit the project's visibility; the listing's
        // value is used then, and with neither it reads as private.
        let mut project = w.project.clone();
        if project.visibility.is_none()
            && let Some(p) = self
                .projects
                .lock()
                .expect("projects")
                .as_ref()
                .and_then(|(ps, _)| ps.iter().find(|p| p.id == project.id))
        {
            project.visibility = p.visibility.clone();
        }
        self.meta(&w, &project)
    }

    /// Repo GUIDs in a project's recycle bin [AD2]: a cause for a missing
    /// repo, never needed to confirm one (§20.3).
    pub async fn recycle_bin(
        &self,
        id: &Identity,
        project: &str,
    ) -> Result<BTreeSet<String>, HostError> {
        let p = wire::guid(project).ok_or_else(|| protocol("project id is not a GUID"))?;
        let ver = self.api_version(&id.id).await?.as_str();
        let endpoint = "/{project}/_apis/git/recycleBin/repositories";
        let path = self.url(&format!("/{p}/_apis/git/recycleBin/repositories"), &[], ver);
        let ctx = RequestContext::SyncIdentity {
            identity: id.id.clone(),
        };
        let resp = self
            .call(
                &id.id,
                "get_repo",
                Request::get(path),
                ctx,
                Flags::default(),
            )
            .await?;
        let v: Vec<WDeletedRepo> = parse_list(&resp, endpoint)?;
        v.into_iter()
            .map(|d| wire::guid(&d.id).ok_or_else(|| protocol(format!("{endpoint}: bad id"))))
            .collect()
    }

    /// Branches and tags over REST, `(ref, object id)`: diagnostics and
    /// contract tests only, never a tip source (S2). The continuation token
    /// is read from `x-ms-continuationtoken` (location ND [AD10]); a full
    /// page without one cannot be proven last and fails.
    pub async fn list_refs_rest(
        &self,
        id: &Identity,
        repo: &HostRepoId,
    ) -> Result<Vec<(String, String)>, HostError> {
        let g = Self::repo_guid(repo)?;
        let ver = self.api_version(&id.id).await?.as_str();
        let endpoint = "/_apis/git/repositories/{id}/refs";
        let rel = format!("/_apis/git/repositories/{g}/refs");
        let top = REFS_TOP.to_string();
        let ctx = RequestContext::Resource {
            identity: id.id.clone(),
            resource: self.repo_ref(repo),
        };
        let mut out = BTreeMap::new();
        let mut token: Option<String> = None;
        for _ in 0..self.cfg.max_pages {
            let mut q: Vec<(&str, &str)> = vec![("$top", &top)];
            if let Some(t) = &token {
                q.push(("continuationToken", t));
            }
            let path = self.url(&rel, &q, ver);
            let resp = self
                .call(
                    &id.id,
                    "list_prs",
                    Request::get(path),
                    ctx.clone(),
                    Flags::default(),
                )
                .await?;
            let items: Vec<WRef> = parse_list(&resp, endpoint)?;
            let n = items.len();
            for r in items {
                if !valid_ref_name(&r.name) || !wire::valid_oid(&r.object_id) {
                    continue;
                }
                if let Some(prev) = out.insert(r.name.clone(), r.object_id.clone())
                    && prev != r.object_id
                {
                    return Err(protocol(format!(
                        "{endpoint}: ref repeated with another id"
                    )));
                }
            }
            let next = resp
                .header("x-ms-continuationtoken")
                .map(str::trim)
                .filter(|t| !t.is_empty())
                .map(String::from);
            match next {
                None if n >= REFS_TOP as usize => {
                    return Err(protocol(format!(
                        "{endpoint}: a full page without a continuation token cannot be proven last"
                    )));
                }
                None => return Ok(out.into_iter().collect()),
                Some(t)
                    if !wire::valid_continuation(&t) || token.as_deref() == Some(t.as_str()) =>
                {
                    return Err(protocol(format!(
                        "{endpoint}: continuation token does not advance"
                    )));
                }
                Some(_) if n == 0 => {
                    return Err(protocol(format!(
                        "{endpoint}: empty page that is not the last"
                    )));
                }
                Some(t) => token = Some(t),
            }
        }
        Err(protocol(format!(
            "{endpoint}: more than {} pages; refusing a partial listing",
            self.cfg.max_pages
        )))
    }

    async fn list_prs_inner(
        &self,
        id: &Identity,
        repo: &HostRepoId,
    ) -> Result<Page<PrMeta>, HostError> {
        let g = Self::repo_guid(repo)?;
        let ver = self.api_version(&id.id).await?.as_str();
        let endpoint = "/_apis/git/repositories/{id}/pullrequests";
        let rel = format!("/_apis/git/repositories/{g}/pullrequests");
        let top = self.cfg.page_limit.to_string();
        let ctx = RequestContext::Resource {
            identity: id.id.clone(),
            resource: self.repo_ref(repo),
        };
        let mut all: Vec<WPull> = Vec::new();
        let mut seen = BTreeSet::new();
        for page in 0..self.cfg.max_pages {
            let skip = all.len().saturating_sub(1).to_string();
            let path = self.url(
                &rel,
                &[
                    ("searchCriteria.status", "active"),
                    ("$top", &top),
                    ("$skip", &skip),
                ],
                ver,
            );
            let resp = self
                .call(
                    &id.id,
                    "list_prs",
                    Request::get(path),
                    ctx.clone(),
                    Flags::default(),
                )
                .await?;
            let mut items: Vec<WPull> = parse_list(&resp, endpoint)?;
            if page > 0 {
                let prev = all.last().expect("page > 0 has items");
                match items.first() {
                    Some(f) if f == prev => {
                        items.remove(0);
                    }
                    _ => {
                        return Err(HostError::Transient {
                            detail: format!("{endpoint}: listing shifted between pages"),
                        });
                    }
                }
            }
            if items.is_empty() {
                let items = all
                    .into_iter()
                    .filter(|p| p.status.as_deref().is_none_or(|s| s == "active"))
                    .filter(|p| {
                        p.source_ref.starts_with("refs/heads/") && valid_ref_name(&p.source_ref)
                    })
                    .map(|p| {
                        let target_ours = p
                            .repository
                            .as_ref()
                            .and_then(|r| wire::guid(&r.id))
                            .is_some_and(|r| r == g);
                        let fork = p.fork_source.as_ref().is_some_and(|f| {
                            f.repository
                                .as_ref()
                                .is_none_or(|r| wire::guid(&r.id).as_deref() != Some(g.as_str()))
                        });
                        PrMeta {
                            id: p.id.to_string(),
                            same_repo: target_ours && !fork,
                            source_ref: p.source_ref,
                            updated_at: None,
                        }
                    })
                    .collect();
                return Ok(Page { items, next: None });
            }
            for p in items {
                if p.id <= 0 || !seen.insert(p.id) {
                    return Err(protocol(format!("{endpoint}: bad or repeated PR id")));
                }
                all.push(p);
            }
        }
        Err(protocol(format!(
            "{endpoint}: more than {} pages; refusing a partial listing",
            self.cfg.max_pages
        )))
    }

    async fn validate_inner(&self, rec: &CredentialRecord) -> Result<CredentialReport, HostError> {
        let mut rejections = Vec::new();
        let mut warnings = Vec::new();
        let flavor = self.cfg.flavor;
        if rec.host != self.id {
            rejections.push("credential belongs to another host".to_string());
        }
        let ident = self.identities.get(&rec.id);
        match ident {
            None => rejections.push("identity not configured for this host".into()),
            Some(i) => {
                if i.role != rec.role {
                    rejections.push("record role does not match the configured identity".into());
                }
                if let Some(s) = i.cred.secret_ref()
                    && s != &rec.secret
                {
                    rejections
                        .push("record secret handle does not match the configured identity".into());
                }
                if let Some(r) = auth::kind_refusal(rec.kind, flavor, &i.cred) {
                    rejections.push(r);
                }
                if let Some(r) = i.cred.refusal(flavor) {
                    rejections.push(r);
                }
                if let Some(w) = i.cred.warning(flavor) {
                    warnings.push(w.to_string());
                }
                if matches!(i.cred, AdoCred::Pat { .. }) {
                    let (r, w) = auth::pat_expiry(rec.expires_at, UnixMillis::now());
                    rejections.extend(r);
                    warnings.extend(w);
                }
            }
        }
        if rec.role != IdentityRole::Sync {
            rejections.push(
                "user-centric Azure DevOps sync (delegated Entra tokens) lands in slice A7".into(),
            );
        }
        if flavor == AdoFlavor::Server && self.t.core.origin().starts_with("http://") {
            warnings.push(
                "the PAT is sent over plain http; serve Azure DevOps Server over https".into(),
            );
        }
        if !rejections.is_empty() {
            return Ok(CredentialReport {
                accepted: false,
                warnings,
                rejections,
                expires_at: rec.expires_at,
                scope_full: None,
            });
        }
        // Registration probe, slice A1/A2 part: version, projects, one repo
        // listing. ACL, Identities, entitlements and hooks join in A4/A6.
        let probe = async {
            let v = self.api_version(&rec.id).await?;
            let ver = v.as_str();
            let ctx = RequestContext::SyncIdentity {
                identity: rec.id.clone(),
            };
            let path = self.url("/_apis/projects", &[("$top", "1")], ver);
            let resp = self
                .call(
                    &rec.id,
                    "validate_credential",
                    Request::get(path),
                    ctx,
                    Flags::default(),
                )
                .await?;
            let ps: Vec<WProject> = parse_list(&resp, "/_apis/projects")?;
            if let Some(p) = ps.first() {
                let mut p = p.clone();
                p.id = wire::guid(&p.id).ok_or_else(|| protocol("project id is not a GUID"))?;
                self.project_repos(&rec.id, "validate_credential", &p)
                    .await?;
            }
            Ok::<ApiVersion, HostError>(v)
        };
        match probe.await {
            Ok(v) => {
                if flavor == AdoFlavor::Server && v == ApiVersion::V7_0 {
                    warnings
                        .push("Azure DevOps Server answers api-version 7.0 (Server 2022)".into());
                }
            }
            Err(HostError::CredentialFailure { detail, .. }) => rejections.push(detail),
            Err(HostError::PlatformRetired { endpoint, .. }) => rejections.push(format!(
                "{endpoint}: the platform retired this credential or endpoint"
            )),
            Err(e) => return Err(e),
        }
        Ok(CredentialReport {
            accepted: rejections.is_empty(),
            warnings,
            rejections,
            expires_at: rec.expires_at,
            scope_full: None,
        })
    }

    fn not_yet<T: Send + 'static>(
        what: &str,
        slice: &str,
    ) -> BoxFut<'static, Result<T, HostError>> {
        let e = protocol(format!(
            "Azure DevOps {what} lands in slice {slice}; until then every ADO repo stays pending (S1)"
        ));
        Box::pin(std::future::ready(Err(e)))
    }
}

impl CodeHost for AdoHost {
    fn id(&self) -> &HostId {
        &self.id
    }
    fn caps(&self) -> &HostCaps {
        &self.caps
    }
    fn cost(&self, op: &Op) -> Cost {
        let git = matches!(op, Op::Advertise | Op::Fetch);
        match self.cfg.flavor {
            AdoFlavor::Services => {
                let prior = if git { PRIOR_GIT_TSTU } else { PRIOR_REST_TSTU };
                let c = self
                    .costs
                    .lock()
                    .expect("costs")
                    .get(op_key(op))
                    .copied()
                    .unwrap_or(prior)
                    .min(MAX_OP_TSTU);
                let mut v = vec![(BucketId(TSTU_BUCKET.into()), c)];
                if git {
                    v.push((BucketId(GIT_BUCKET.into()), 1.0));
                }
                Cost(v)
            }
            AdoFlavor::Server if git => Cost::one(GIT_BUCKET, 1.0),
            AdoFlavor::Server => Cost::one(REST_BUCKET, 1.0),
        }
    }
    fn head_is_authoritative(&self, _repo: &RepoMeta) -> bool {
        true
    }
    fn skip_reconcile(&self, repo: &RepoMeta) -> bool {
        let g = repo.key.repo.as_str();
        repo.disabled
            || repo.clone_url.is_empty()
            || self.maintenance.lock().expect("maintenance").contains(g)
            || self.unsyncable.lock().expect("unsyncable").contains(g)
    }
    fn skip_cause(&self, repo: &RepoMeta) -> Option<crate::store::SyncHoldCause> {
        let g = repo.key.repo.as_str();
        (!repo.disabled
            && !repo.clone_url.is_empty()
            && self.maintenance.lock().expect("maintenance").contains(g))
        .then_some(crate::store::SyncHoldCause::HostMaintenance)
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
    /// All active PRs (the watermark is ignored).
    fn list_prs<'a>(
        &'a self,
        id: &'a Identity,
        repo: &'a HostRepoId,
        _since: Option<Watermark>,
    ) -> BoxFut<'a, Result<Page<PrMeta>, HostError>> {
        Box::pin(self.list_prs_inner(id, repo))
    }
    fn git_remote(&self, repo: &RepoMeta, _id: &Identity) -> Result<GitRemote, HostError> {
        if self
            .unsyncable
            .lock()
            .expect("unsyncable")
            .contains(repo.key.repo.as_str())
            || repo.clone_url.is_empty()
        {
            return Err(protocol(
                "project or repo name cannot be put in a git URL safely; the repo is unsynced (design §20.3)",
            ));
        }
        let prefix = format!("{}{}/", self.t.core.origin(), self.base);
        let rest = repo
            .clone_url
            .strip_prefix(&prefix)
            .ok_or_else(|| protocol("clone URL is not under this host's base"))?;
        match rest.split_once("/_git/") {
            Some((p, r))
                if !p.is_empty()
                    && !r.is_empty()
                    && !p.contains('/')
                    && !r.contains('/')
                    && !rest.contains("..") =>
            {
                Ok(GitRemote {
                    url: repo.clone_url.clone(),
                    transport: GitTransport::Https,
                })
            }
            _ => Err(protocol("clone URL path is not {project}/_git/{repo}")),
        }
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
    /// Hints only, never tips (S2); see [`hooks`].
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
        _user: &'a UserCredHandle,
    ) -> BoxFut<'a, Result<PermSnapshot, HostError>> {
        Self::not_yet("user-centric permissions", "A7")
    }
    fn expand_group<'a>(
        &'a self,
        id: &'a Identity,
        g: &'a HostGroup,
    ) -> BoxFut<'a, Result<GroupSnapshot, HostError>> {
        Box::pin(self.expand_group_inner(id, g))
    }
    fn check_ref_access<'a>(
        &'a self,
        _id: &'a Identity,
        _acct: &'a HostAccount,
        _repo: &'a HostRepoId,
        _r: &'a str,
    ) -> BoxFut<'a, Result<RefAccess, HostError>> {
        Box::pin(std::future::ready(Err(protocol(
            "Azure DevOps has no documented ref-level read ACL (design §20.4)",
        ))))
    }
    fn validate_credential<'a>(
        &'a self,
        cred: &'a CredentialRecord,
    ) -> BoxFut<'a, Result<CredentialReport, HostError>> {
        Box::pin(self.validate_inner(cred))
    }
}
