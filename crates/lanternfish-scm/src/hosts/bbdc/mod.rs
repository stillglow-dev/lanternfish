//! The Bitbucket Data Center adapter (design §18; research §1.2).
//!
//! - **Transport**: REST under `/rest/api/latest/…` on the configured
//!   origin, through the [`Transport`] seam. A body's `links` are never used:
//!   clone URLs are built as `{origin}/scm/{key}/{slug}.git` from validated
//!   segments (S7).
//! - **Inventory**: `/repos?archived=ALL` (the default is `ACTIVE`, so
//!   without `ALL` archived repos would look deleted). The numeric repo id is
//!   the [`HostRepoId`]; the display name is `<host>/<KEY>/<slug>`. Personal
//!   (`~USER`) repos are listed; the branch policy excludes them by default.
//! - **Repo locations**: BBDC has no lookup by repo id, so `{key}/{slug}`
//!   comes from the last listing (or [`BbdcHost::remember`] after a restart).
//!   An unknown id is `Transient`, never `ResourceGone`; an answer for a
//!   different id is `ResourceGone{confirmed:false}` until the next listing.
//! - **Paging guard**: `isLastPage` must be present; the echoed `start` must
//!   match; a non-last page must be non-empty and its `nextPageStart` must
//!   advance; an id repeated with different content and the page cap fail
//!   the listing. Every later page is asked for one entry early and must
//!   begin with the previous page's last entry, so an entry deleted before
//!   the cursor mid-listing (which shifts the window and would skip one)
//!   fails the listing as `Transient`. None of these ever yields a shorter
//!   list.
//! - **Repo-centric permissions** (§18.4): the explicit union of repo and
//!   project users and groups, the project default, and public access only
//!   when the operator declares it. `/permissions/search`, global admin
//!   implied read, unknown levels and an undeclared public flag never grant;
//!   they mark the snapshot `complete = false`. A 401/403 on a permission
//!   endpoint is [`HostError::PermsUnreadable`].
//! - **User-centric permissions** (§18.5): `/repos` listed with the user's
//!   own OAuth2 token (`REPO_READ`), charged to that identity's bucket.
//! - **Webhooks** (§18.6): project or repo hooks with a non-empty secret;
//!   health from the hook itself plus `/statistics/summary`.

pub mod wire;

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use serde::de::DeserializeOwned;

use crate::caps::{HostCaps, HostKind, Transport as GitTransport};
use crate::cost::{Bucket, BucketKind, Cost, LimitSource};
use crate::cred::{CredKind, CredentialRecord, CredentialReport, IdentityRole, Secret, SecretRef};
use crate::error::{
    BucketId, Classified, HostError, Observation, RequestContext, ResourceRef, classify,
};
use crate::gitx::GitCred;
use crate::host::{
    BoxFut, CodeHost, Delivery, GitRemote, GroupSnapshot, Hint, Identity, Op, Page, PageToken,
    PrMeta, ReceiverTarget, RefAccess, SubHealth, SubScope, Subscription, UserCredHandle,
    Watermark,
};
use crate::http::{HeaderValue, Method, Request, Response, Transport, TransportError, origin_of};
use crate::model::{
    AclUnit, Grant, Granularity, HostAccount, HostGroup, HostId, HostRepoId, IdentityId,
    LossReason, PermSnapshot, RepoKey, RepoMeta, SnapshotScope, Subject, UnixMillis, Visibility,
    valid_ref_name,
};
use wire::{
    Paged, WAppProps, WGroup, WHook, WMinimalRef, WPayload, WPermitted, WPermittedGroup,
    WPermittedUser, WPull, WRepo, WSearchEntry, WStats, WToken, WUser, base64, encode_query,
    major_minor, valid_group, valid_key, valid_slug, valid_user_slug,
};

/// The REST + git-over-HTTP token bucket (one per (host, identity), [BD25]).
pub const BUCKET: &str = "rest";
/// The `scm-refs` concurrency bucket for git operations.
pub const SCM_REFS_BUCKET: &str = "scm-refs";

/// Hook events always registered (§18.6).
pub const HOOK_EVENTS: [&str; 2] = ["repo:refs_changed", "repo:modified"];
/// Added only when a policy uses `open_pr_sources` (`pr:to_ref_updated` is
/// never relied on [BD17]).
pub const PR_HOOK_EVENTS: [&str; 5] = [
    "pr:opened",
    "pr:from_ref_updated",
    "pr:merged",
    "pr:declined",
    "pr:deleted",
];

/// The OAuth2 scope a delegated user token needs [BD9].
pub const REPO_READ_SCOPE: &str = "REPO_READ";

/// Loss reasons this adapter reports (stable strings for metrics).
pub mod loss {
    /// Global ADMIN/SYS_ADMIN implied read is not a grant source (§16 N4).
    pub const GLOBAL_IMPLIED: &str = "global_implied_unverified";
    /// `/permissions/search` named a principal the union lacks.
    pub const SEARCH_DIVERGENCE: &str = "search_divergence";
    /// `/permissions/search` answered a shape we cannot read.
    pub const SEARCH_UNREADABLE: &str = "search_unreadable";
    /// The repo or project is public, and the operator has not declared
    /// `public_access` (§16 N3).
    pub const PUBLIC_UNDECLARED: &str = "public_undeclared";
    /// A permission level we do not know to imply read (`PROJECT_VIEW`,
    /// `REPO_CREATE`, anything new).
    pub const LEVEL_UNVERIFIED: &str = "bbdc_level_unverified";
    /// A personal project's owner reads it without a listed grant.
    pub const PERSONAL_OWNER: &str = "personal_owner_implied";
    /// A user listing named repos whose location the adapter does not know
    /// (cold cache, or not inventoried yet): they grant nothing, so the
    /// snapshot under-grants and must not serve as deny evidence.
    pub const UNKNOWN_LISTED: &str = "unknown_repos_listed";
    /// A permission names an account that `/admin/users` did not list
    /// (created after the cached listing, or an inconsistent answer): it
    /// grants nothing until the next site-account read.
    pub const ACCOUNT_UNKNOWN: &str = "bbdc_account_unknown";
}

/// How the sync identity authenticates REST calls.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RestAuth {
    /// An HTTP access token sent as `Bearer` [BD7].
    Bearer,
    /// HTTP basic auth. Refused unless [`BbdcConfig::basic_auth_upgraded`].
    Basic { username: String },
}

/// How git over HTTPS authenticates (§16 N1 is open, so this is a setting).
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum GitAuth {
    /// `Authorization: Bearer <token>`.
    Bearer,
    /// `Authorization: Basic <user:token>` (the default until N1 is answered).
    #[default]
    BasicToken,
}

/// A credential the adapter may act with.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BbdcIdentity {
    pub secret: SecretRef,
    pub role: IdentityRole,
    pub auth: RestAuth,
    /// The account's user slug (git basic auth, token expiry lookup).
    pub username: Option<String>,
    /// The access token's id, to find its expiry (§18.2).
    pub token_id: Option<String>,
    /// Delegated OAuth2 scopes (user role).
    pub scopes: Vec<String>,
    pub git_auth: GitAuth,
}

/// Adapter configuration.
#[derive(Debug, Clone)]
pub struct BbdcConfig {
    /// The operator declares that anonymous public access is enabled
    /// (`feature.public.access` cannot be read over REST). Default false:
    /// public repos then grant nothing and are lossy.
    pub public_access: bool,
    /// The operator declares an upgraded instance where basic auth for REST
    /// is still enabled (`basic_auth = "upgraded_instance"`).
    pub basic_auth_upgraded: bool,
    /// Register the PR events (a policy uses `open_pr_sources`).
    pub pr_events: bool,
    /// Requested page size (server cap 1000 [BD19]).
    pub page_limit: u32,
    /// Pages per listing before it fails (never truncates).
    pub max_pages: u32,
    /// How long site accounts (users, global permissions) are reused.
    pub accounts_ttl: Duration,
    /// How long project-level permission answers are reused when no sweep
    /// boundary ([`BbdcHost::begin_sweep`]) clears them first.
    pub project_ttl: Duration,
    /// Run `/permissions/search` as a divergence check.
    pub search_divergence: bool,
    /// Cluster nodes the operator lists; each has its own rate bucket.
    pub nodes: u32,
}

impl Default for BbdcConfig {
    fn default() -> Self {
        Self {
            public_access: false,
            basic_auth_upgraded: false,
            pr_events: false,
            page_limit: 500,
            max_pages: 2000,
            accounts_ttl: Duration::from_secs(300),
            project_ttl: Duration::from_secs(900),
            search_divergence: true,
            nodes: 1,
        }
    }
}

/// Where a repo lives (`{key}/{slug}`); learned from listings.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RepoLoc {
    pub key: String,
    pub slug: String,
}

/// Site-wide account facts (`/admin/users`, `/admin/permissions/*`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SiteAccounts {
    /// Every account: id → (name, slug, active).
    pub users: BTreeMap<i64, (String, String, bool)>,
    /// Active accounts holding LICENSED_USER or higher, directly or through
    /// a group. `AllAuthenticated` reaches only these (§18.4).
    pub licensed_active: BTreeSet<i64>,
    /// Accounts with global ADMIN or SYS_ADMIN, directly or through a group.
    pub admins: BTreeSet<i64>,
    /// Groups holding ADMIN or SYS_ADMIN globally.
    pub admin_groups: BTreeSet<String>,
    pub as_of: UnixMillis,
}

impl SiteAccounts {
    /// `name` of the account with this id.
    pub fn name_of(&self, id: i64) -> Option<&str> {
        self.users.get(&id).map(|(n, _, _)| n.as_str())
    }

    /// Whether an account can read anything at all: active and licensed
    /// (§18.4, §16 N2). A deactivated or unlicensed account is still
    /// listed in repo and project permissions and in group members, but it
    /// cannot log in, and its own delegated token fails with a 401 (a
    /// credential failure, never deny evidence), so a grant to it must not
    /// come from those listings.
    pub fn can_read(&self, id: i64) -> bool {
        self.licensed_active.contains(&id)
    }
}

/// Project-level permission answers, shared by a project's repos in a sweep.
#[derive(Debug, Clone, PartialEq, Eq)]
struct ProjectPerms {
    users: Vec<WPermittedUser>,
    groups: Vec<WPermittedGroup>,
    default_read: bool,
    as_of: UnixMillis,
}

/// A Bitbucket Data Center host.
#[derive(Debug)]
pub struct BbdcHost {
    id: HostId,
    caps: HostCaps,
    transport: Arc<dyn Transport>,
    identities: BTreeMap<IdentityId, BbdcIdentity>,
    cfg: BbdcConfig,
    locs: Mutex<BTreeMap<i64, RepoLoc>>,
    /// Ids seen in the inventory listing in progress (repeat detection).
    listing: Mutex<BTreeMap<i64, WRepo>>,
    accounts: Mutex<Option<(Instant, SiteAccounts)>>,
    projects: Mutex<BTreeMap<String, (Instant, ProjectPerms)>>,
    discovered: Mutex<BTreeSet<i64>>,
    throttle: crate::host::ThrottleSignals,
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

/// Offset paging skips an entry when one before the cursor is deleted
/// between two pages. Each later page is therefore asked for one entry
/// early (`nextPageStart - 1`) and must contain the previous page's last
/// entry, preceded only by entries already listed (an insertion before the
/// cursor shifts the window forward: duplicates, never a skip). Anything
/// else means the window shifted back, and the listing fails `Transient`
/// instead of coming back silently shorter. `is_prev` recognizes the
/// previous last entry, `already` an entry listed before with the same
/// content. Returns the page after the overlap; a non-last page must still
/// carry something new.
fn check_overlap<T>(
    mut items: Vec<T>,
    is_prev: impl Fn(&T) -> bool,
    already: impl Fn(&T) -> bool,
    last_page: bool,
    path: &str,
) -> Result<Vec<T>, HostError> {
    let shifted = || HostError::Transient {
        detail: format!("{path}: listing shifted between pages; retry"),
    };
    let i = items.iter().position(is_prev).ok_or_else(shifted)?;
    if !items[..i].iter().all(already) {
        return Err(shifted());
    }
    items.drain(..=i);
    if items.is_empty() && !last_page {
        return Err(protocol(format!(
            "{path}: page carries only the overlap but is not the last"
        )));
    }
    Ok(items)
}

/// The authenticated account a response was answered for (`X-AUSERID`).
pub const AUTH_USER_ID_HEADER: &str = "X-AUSERID";
/// The authenticated account's name (`X-AUSERNAME`).
pub const AUTH_USER_NAME_HEADER: &str = "X-AUSERNAME";

/// The account id BBDC says answered `resp`, if readable.
fn answered_for(resp: &Response) -> Option<i64> {
    resp.header(AUTH_USER_ID_HEADER)
        .and_then(|v| v.trim().parse::<i64>().ok())
        .filter(|n| *n > 0)
}

/// A delegated token must belong to the account it is paired with: a
/// misrouted OAuth callback, a reused numeric id or an operator error
/// would otherwise grant one account everything another can read.
fn check_owner(iid: &IdentityId, resp: &Response, want: i64) -> Result<(), HostError> {
    match answered_for(resp) {
        Some(n) if n == want => Ok(()),
        Some(n) => Err(HostError::CredentialFailure {
            identity: iid.clone(),
            detail: format!("token belongs to account {n}, not the paired account {want}"),
        }),
        None => Err(HostError::CredentialFailure {
            identity: iid.clone(),
            detail: format!("response does not name its account ({AUTH_USER_ID_HEADER})"),
        }),
    }
}

fn num_id(repo: &HostRepoId) -> Result<i64, HostError> {
    repo.as_str()
        .parse::<i64>()
        .ok()
        .filter(|i| *i > 0)
        .ok_or_else(|| protocol(format!("bbdc repo id {:?} is not numeric", repo.as_str())))
}

/// Levels known to imply read of the repo's code (§18.4).
fn level_reads(p: &str) -> Option<bool> {
    match p {
        "REPO_READ" | "REPO_WRITE" | "REPO_ADMIN" | "PROJECT_READ" | "PROJECT_WRITE"
        | "PROJECT_ADMIN" => Some(true),
        _ => None,
    }
}

/// Global levels, weakest first; `None` for anything else.
fn global_rank(p: &str) -> Option<u8> {
    match p {
        "LICENSED_USER" => Some(1),
        "PROJECT_CREATE" => Some(2),
        "ADMIN" => Some(3),
        "SYS_ADMIN" => Some(4),
        _ => None,
    }
}

fn check_user(u: &WUser) -> Result<(), HostError> {
    if u.id > 0 && !u.name.is_empty() && valid_user_slug(&u.slug) {
        Ok(())
    } else {
        Err(protocol(format!("user {}: invalid name or slug", u.id)))
    }
}

fn check_group(g: &WGroup) -> Result<(), HostError> {
    if valid_group(&g.name) {
        Ok(())
    } else {
        Err(protocol("invalid group name"))
    }
}

fn check_repo(w: &WRepo) -> Result<(), HostError> {
    if w.id > 0 && w.project.id > 0 && valid_key(&w.project.key) && valid_slug(&w.slug) {
        Ok(())
    } else {
        Err(protocol(format!("repo {}: invalid key or slug", w.id)))
    }
}

/// What a request is, for classification.
#[derive(Clone, Copy, Default)]
struct Flags {
    perm_endpoint: bool,
}

const PERM: Flags = Flags {
    perm_endpoint: true,
};
const PLAIN: Flags = Flags {
    perm_endpoint: false,
};

impl BbdcHost {
    pub fn new(
        id: HostId,
        transport: Arc<dyn Transport>,
        identities: BTreeMap<IdentityId, BbdcIdentity>,
        cfg: BbdcConfig,
    ) -> Result<Self, HostError> {
        if origin_of(transport.origin()).as_deref() != Some(transport.origin()) {
            return Err(protocol("transport origin must be a bare http(s) origin"));
        }
        if cfg.page_limit < 2 || cfg.page_limit > 1000 || cfg.max_pages == 0 || cfg.nodes == 0 {
            return Err(protocol(
                "page_limit must be 2..=1000 (pages overlap by one); max_pages and nodes positive",
            ));
        }
        for (iid, i) in &identities {
            if let Some(u) = &i.username
                && !valid_user_slug(u)
            {
                return Err(protocol(format!("identity {}: invalid username", iid.0)));
            }
            if let RestAuth::Basic { username } = &i.auth
                && !valid_user_slug(username)
            {
                return Err(protocol(format!("identity {}: invalid username", iid.0)));
            }
        }
        Ok(Self {
            id,
            caps: HostCaps::defaults(HostKind::Bbdc),
            transport,
            identities,
            cfg,
            locs: Mutex::new(BTreeMap::new()),
            listing: Mutex::new(BTreeMap::new()),
            accounts: Mutex::new(None),
            projects: Mutex::new(BTreeMap::new()),
            discovered: Mutex::new(BTreeSet::new()),
            throttle: crate::host::ThrottleSignals::default(),
        })
    }

    /// Bucket definitions for this host's budget (§18.7): one `rest`
    /// token bucket of 60 with a 5/s refill per node, metered at 80 %
    /// because 429s carry no `Retry-After`, and `scm-refs` concurrency 4.
    pub fn default_buckets(&self) -> Vec<Bucket> {
        let n = f64::from(self.cfg.nodes);
        vec![
            Bucket {
                id: BucketId(BUCKET.into()),
                kind: BucketKind::TokenBucket {
                    capacity: 60.0 * n * 0.8,
                    refill_per_s: 5.0 * n * 0.8,
                },
                source: LimitSource::Documented,
            },
            Bucket {
                id: BucketId(SCM_REFS_BUCKET.into()),
                kind: BucketKind::Concurrency { slots: 4 },
                source: LimitSource::Documented,
            },
        ]
    }

    /// Start a permission sweep: project-level answers are fetched again.
    pub fn begin_sweep(&self) {
        self.projects.lock().expect("project cache").clear();
    }

    /// Seed a repo's location from a stored record (`repo_id` is
    /// `<host>/<KEY>/<slug>`), e.g. after a restart. Ignored when malformed.
    pub fn remember(&self, m: &RepoMeta) -> bool {
        let Ok(n) = num_id(&m.key.repo) else {
            return false;
        };
        let Some(rest) = m
            .repo_id
            .strip_prefix(self.id.as_str())
            .and_then(|r| r.strip_prefix('/'))
        else {
            return false;
        };
        match rest.split_once('/') {
            Some((k, s)) if valid_key(k) && valid_slug(s) && m.key.host == self.id => {
                self.locs.lock().expect("locs").insert(
                    n,
                    RepoLoc {
                        key: k.into(),
                        slug: s.into(),
                    },
                );
                true
            }
            _ => false,
        }
    }

    /// Repo ids a user listing named that the inventory does not know yet
    /// (discovery hints for the sync identity, never grants; §18.5).
    pub fn take_discovered(&self) -> BTreeSet<i64> {
        std::mem::take(&mut *self.discovered.lock().expect("discovered"))
    }

    fn ident(&self, id: &IdentityId) -> Result<&BbdcIdentity, HostError> {
        self.identities
            .get(id)
            .ok_or_else(|| HostError::CredentialFailure {
                identity: id.clone(),
                detail: "identity not configured for this host".into(),
            })
    }

    fn repo_key(&self, n: i64) -> Result<RepoKey, HostError> {
        HostRepoId::new(n.to_string())
            .map(|r| RepoKey::new(self.id.clone(), r))
            .map_err(|e| protocol(e.to_string()))
    }

    fn repo_ref(&self, repo: &HostRepoId) -> ResourceRef {
        ResourceRef::Repo {
            repo: RepoKey::new(self.id.clone(), repo.clone()),
        }
    }

    fn group_ref(&self, g: &str) -> ResourceRef {
        ResourceRef::Group {
            host: self.id.clone(),
            group: g.to_string(),
        }
    }

    fn loc(&self, repo: &HostRepoId) -> Result<(i64, RepoLoc), HostError> {
        let n = num_id(repo)?;
        self.locs
            .lock()
            .expect("locs")
            .get(&n)
            .cloned()
            .map(|l| (n, l))
            .ok_or_else(|| HostError::Transient {
                detail: format!("bbdc repo {n}: location unknown until the next listing"),
            })
    }

    /// The `Authorization` header value for `ident`.
    fn auth_header(&self, iid: &IdentityId, ident: &BbdcIdentity) -> Result<String, HostError> {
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
        match &ident.auth {
            RestAuth::Bearer => Ok(format!("Bearer {}", token.expose())),
            RestAuth::Basic { username } => {
                if !self.cfg.basic_auth_upgraded {
                    return Err(HostError::CredentialFailure {
                        identity: iid.clone(),
                        detail: "basic auth refused: Bitbucket 10.0 disables it for REST by default [BD5]; declare basic_auth = \"upgraded_instance\" to use it".into(),
                    });
                }
                Ok(format!(
                    "Basic {}",
                    base64(format!("{username}:{}", token.expose()).as_bytes())
                ))
            }
        }
    }

    /// Send one request and classify the answer (§3.1, §18.7). Statuses in
    /// `raw` are returned unclassified, for health checks.
    async fn call(
        &self,
        iid: &IdentityId,
        mut req: Request,
        ctx: RequestContext,
        flags: Flags,
        raw: &[u16],
    ) -> Result<Response, HostError> {
        let ident = self.ident(iid)?;
        let auth = self.auth_header(iid, ident)?;
        req.headers
            .push(("Authorization".into(), HeaderValue::sensitive(auth)));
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
        let mut o = Observation::new(resp.status, ctx, endpoint);
        o.bucket = BucketId(BUCKET.into());
        o.perm_endpoint = flags.perm_endpoint;
        o.basic_auth = matches!(ident.auth, RestAuth::Basic { .. });
        o.retry_after = resp
            .header("retry-after")
            .and_then(crate::cost::parse_retry_after);
        match classify(HostKind::Bbdc, &o) {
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

    fn page_path(&self, path: &str, start: u64) -> String {
        let sep = if path.contains('?') { '&' } else { '?' };
        format!("{path}{sep}start={start}&limit={}", self.cfg.page_limit)
    }

    /// Check one page against the paging guard (module docs); returns the
    /// items and the next start (`None` on the last page).
    fn guard_page<T>(
        page: Paged<T>,
        start: u64,
        path: &str,
    ) -> Result<(Vec<T>, Option<u64>), HostError> {
        let last = page
            .is_last_page
            .ok_or_else(|| protocol(format!("{path}: isLastPage missing")))?;
        if let Some(s) = page.start
            && s != start
        {
            return Err(protocol(format!("{path}: asked start={start}, got {s}")));
        }
        let values = page
            .values
            .ok_or_else(|| protocol(format!("{path}: values missing")))?;
        if last {
            return Ok((values, None));
        }
        if values.is_empty() {
            return Err(protocol(format!("{path}: empty page that is not the last")));
        }
        match page.next_page_start {
            Some(n) if n > start => Ok((values, Some(n))),
            _ => Err(protocol(format!(
                "{path}: nextPageStart does not advance past {start}"
            ))),
        }
    }

    /// Collect a whole paged listing; any anomaly fails it (never shorter).
    async fn collect<T: DeserializeOwned + PartialEq>(
        &self,
        iid: &IdentityId,
        path: &str,
        ctx: &RequestContext,
        flags: Flags,
        key: fn(&T) -> String,
    ) -> Result<Vec<T>, HostError> {
        self.collect_as(iid, path, ctx, flags, key, None).await
    }

    /// [`Self::collect`], and when `owner` is given, every page must have
    /// been answered for that account: BBDC names the authenticated user
    /// of a request in the `X-AUSERID` response header. A missing,
    /// unreadable or different id fails the listing with
    /// [`HostError::CredentialFailure`] for `iid`.
    async fn collect_as<T: DeserializeOwned + PartialEq>(
        &self,
        iid: &IdentityId,
        path: &str,
        ctx: &RequestContext,
        flags: Flags,
        key: fn(&T) -> String,
        owner: Option<i64>,
    ) -> Result<Vec<T>, HostError> {
        let mut out: Vec<T> = Vec::new();
        let mut seen: BTreeMap<String, usize> = BTreeMap::new();
        let mut start = 0u64;
        // Index in `out` of the previous page's last item: each later page
        // is asked for one entry early and must start with it.
        let mut overlap: Option<usize> = None;
        for _ in 0..self.cfg.max_pages {
            let resp = self
                .call(
                    iid,
                    Request::get(self.page_path(path, start)),
                    ctx.clone(),
                    flags,
                    &[],
                )
                .await?;
            if let Some(want) = owner {
                check_owner(iid, &resp, want)?;
            }
            let page: Paged<T> = parse_json(&resp, path)?;
            let (mut items, next) = Self::guard_page(page, start, path)?;
            if let Some(i) = overlap {
                let prev = &out[i];
                items = check_overlap(
                    items,
                    |it| it == prev,
                    |it| seen.get(&key(it)).is_some_and(|&j| &out[j] == it),
                    next.is_none(),
                    path,
                )?;
            }
            let mut last = None;
            for it in items {
                let k = key(&it);
                match seen.get(&k) {
                    Some(&i) if out[i] == it => last = Some(i),
                    Some(_) => {
                        return Err(protocol(format!(
                            "{path}: {k} repeated with different content"
                        )));
                    }
                    None => {
                        seen.insert(k, out.len());
                        last = Some(out.len());
                        out.push(it);
                    }
                }
            }
            match next {
                None => return Ok(out),
                Some(n) => {
                    // guard_page: a non-last page is non-empty and n > start.
                    let Some(i) = last else {
                        return Err(protocol(format!("{path}: empty page that is not the last")));
                    };
                    if n - 1 <= start {
                        return Err(protocol(format!(
                            "{path}: nextPageStart does not advance past the overlap at {start}"
                        )));
                    }
                    overlap = Some(i);
                    start = n - 1;
                }
            }
        }
        Err(protocol(format!(
            "{path}: more than {} pages; refusing a partial listing",
            self.cfg.max_pages
        )))
    }

    fn meta(&self, w: &WRepo) -> Result<RepoMeta, HostError> {
        check_repo(w)?;
        let key = &w.project.key;
        Ok(RepoMeta {
            key: self.repo_key(w.id)?,
            repo_id: format!("{}/{key}/{}", self.id, w.slug),
            clone_url: format!(
                "{}/scm/{}/{}.git",
                self.transport.origin(),
                key.to_ascii_lowercase(),
                w.slug
            ),
            // HEAD from ls-remote is authoritative (§18.3).
            default_branch: None,
            visibility: if w.public || w.project.public {
                Visibility::Public
            } else {
                Visibility::Private
            },
            archived: w.archived,
            // OFFLINE, INITIALISING, …: the reconcile skips it and keeps its
            // last tips and permissions (§18.3).
            disabled: w.state.as_deref().is_some_and(|s| s != "AVAILABLE"),
            fork_of: match &w.origin {
                Some(o) if o.id > 0 => Some(self.repo_key(o.id)?),
                _ => None,
            },
            repository_access_private: false,
            guest_audience: Default::default(),
            etag: None,
            updated_at: None,
        })
    }

    fn learn(&self, w: &WRepo) {
        self.locs.lock().expect("locs").insert(
            w.id,
            RepoLoc {
                key: w.project.key.clone(),
                slug: w.slug.clone(),
            },
        );
    }

    async fn list_repos_inner(
        &self,
        id: &Identity,
        page: Option<PageToken>,
    ) -> Result<Page<RepoMeta>, HostError> {
        // Token `start:pages:last_id`: the next page is asked for one entry
        // early and must begin with repo `last_id` (see `check_overlap`).
        let (start, n, prev): (u64, u32, Option<i64>) = match &page {
            None => (0, 0, None),
            Some(p) => {
                let mut it = p.0.split(':');
                match (
                    it.next().map(str::parse),
                    it.next().map(str::parse),
                    it.next().map(str::parse),
                    it.next(),
                ) {
                    (Some(Ok(s)), Some(Ok(n)), Some(Ok(l)), None) if s > 0 && n > 0 && l > 0 => {
                        (s, n, Some(l))
                    }
                    _ => return Err(protocol("bad page token")),
                }
            }
        };
        if n >= self.cfg.max_pages {
            return Err(protocol("inventory page cap reached"));
        }
        if start == 0 {
            self.listing.lock().expect("listing").clear();
        }
        let ctx = RequestContext::SyncIdentity {
            identity: id.id.clone(),
        };
        let path = "/rest/api/latest/repos?archived=ALL";
        let resp = self
            .call(
                &id.id,
                Request::get(self.page_path(path, start)),
                ctx,
                PLAIN,
                &[],
            )
            .await?;
        let p: Paged<WRepo> = parse_json(&resp, path)?;
        let (mut items, next) = Self::guard_page(p, start, path)?;
        if let Some(l) = prev {
            // The token's id is enough to see a shift, so a token persisted
            // across a restart (empty `listing`) still resumes. When this
            // process listed the earlier pages, content must match too.
            let seen = self.listing.lock().expect("listing").clone();
            items = check_overlap(
                items,
                |w| w.id == l && seen.get(&l).is_none_or(|p| p == w),
                |w| seen.get(&w.id) == Some(w),
                next.is_none(),
                path,
            )?;
        }
        let mut metas = Vec::with_capacity(items.len());
        {
            let mut seen = self.listing.lock().expect("listing");
            for w in &items {
                metas.push(self.meta(w)?);
                match seen.get(&w.id) {
                    Some(prev) if prev != w => {
                        return Err(protocol(format!(
                            "{path}: repo {} repeated with different content",
                            w.id
                        )));
                    }
                    _ => {
                        seen.insert(w.id, w.clone());
                    }
                }
            }
        }
        for w in &items {
            self.learn(w);
        }
        let next = match (next, items.last()) {
            (None, _) => None,
            (Some(s), Some(last)) if s - 1 > start => {
                Some(PageToken(format!("{}:{}:{}", s - 1, n + 1, last.id)))
            }
            (Some(_), _) => {
                return Err(protocol(format!(
                    "{path}: nextPageStart does not advance past the overlap at {start}"
                )));
            }
        };
        Ok(Page { items: metas, next })
    }

    async fn repo_raw(&self, iid: &IdentityId, repo: &HostRepoId) -> Result<WRepo, HostError> {
        let (n, loc) = self.loc(repo)?;
        let ctx = RequestContext::Resource {
            identity: iid.clone(),
            resource: self.repo_ref(repo),
        };
        let path = format!("/rest/api/latest/projects/{}/repos/{}", loc.key, loc.slug);
        let resp = self.call(iid, Request::get(path), ctx, PLAIN, &[]).await?;
        let w: WRepo = parse_json(&resp, "/projects/{key}/repos/{slug}")?;
        check_repo(&w)?;
        if w.id != n {
            // The location now names another repo: ours moved or was
            // deleted. Unconfirmed until a complete listing says which.
            return Err(HostError::ResourceGone {
                resource: self.repo_ref(repo),
                confirmed: false,
            });
        }
        self.learn(&w);
        Ok(w)
    }

    /// Before and after every git exchange (R61 B2): the repo the adapter
    /// knows at `key/slug` still answers with this repo's id, and the
    /// clone URL built from that answer is `url`, the one git uses. The
    /// URL is built from the project key and slug, and only a listing
    /// rewrites the stored one, so after a rename (or a move) and a new
    /// repo under the old name the URL serves another repository. Then
    /// `Transient` (naming no repository or ref), never a fetch; the next
    /// listing stores the new location. A location that now answers with
    /// another id is `ResourceGone` (unconfirmed) from [`Self::repo_raw`],
    /// which fails the attempt too: the daemon's arm must treat it as a
    /// failed attempt only, never as a gone or suspend transition (only a
    /// complete listing decides those). The URL is rebuilt as
    /// [`Self::meta`] builds it.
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
        let here = format!(
            "{}/scm/{}/{}.git",
            self.transport.origin(),
            w.project.key.to_ascii_lowercase(),
            w.slug
        );
        if here != url {
            return Err(HostError::Transient {
                detail: "the git URL no longer names this repository; waiting for the next listing"
                    .into(),
            });
        }
        Ok(())
    }

    /// The default branch over REST, for when `HEAD` has no symref (§18.3).
    pub async fn default_branch(
        &self,
        id: &Identity,
        repo: &HostRepoId,
    ) -> Result<Option<String>, HostError> {
        let (_, loc) = self.loc(repo)?;
        let ctx = RequestContext::Resource {
            identity: id.id.clone(),
            resource: self.repo_ref(repo),
        };
        let path = format!(
            "/rest/api/latest/projects/{}/repos/{}/default-branch",
            loc.key, loc.slug
        );
        let resp = self
            .call(&id.id, Request::get(path), ctx, PLAIN, &[204])
            .await?;
        if resp.status == 204 {
            return Ok(None);
        }
        let r: WMinimalRef = parse_json(&resp, "default-branch")?;
        Ok((r.id.starts_with("refs/heads/") && valid_ref_name(&r.id)).then_some(r.id))
    }

    /// Site accounts, reused for [`BbdcConfig::accounts_ttl`].
    pub async fn site_accounts(&self, iid: &IdentityId) -> Result<SiteAccounts, HostError> {
        if let Some((at, acc)) = self.accounts.lock().expect("accounts").as_ref()
            && at.elapsed() < self.cfg.accounts_ttl
        {
            return Ok(acc.clone());
        }
        let as_of = UnixMillis::now();
        let ctx = RequestContext::SyncIdentity {
            identity: iid.clone(),
        };
        let users: Vec<WUser> = self
            .collect(
                iid,
                "/rest/api/latest/admin/users",
                &ctx,
                PLAIN,
                |u: &WUser| u.id.to_string(),
            )
            .await?;
        for u in &users {
            check_user(u)?;
        }
        let direct: Vec<WPermittedUser> = self
            .collect(
                iid,
                "/rest/api/latest/admin/permissions/users",
                &ctx,
                PLAIN,
                |p: &WPermittedUser| format!("{}:{}", p.user.id, p.permission),
            )
            .await?;
        let groups: Vec<WPermittedGroup> = self
            .collect(
                iid,
                "/rest/api/latest/admin/permissions/groups",
                &ctx,
                PLAIN,
                |p: &WPermittedGroup| format!("{}:{}", p.group.name, p.permission),
            )
            .await?;
        let mut acc = SiteAccounts {
            users: BTreeMap::new(),
            licensed_active: BTreeSet::new(),
            admins: BTreeSet::new(),
            admin_groups: BTreeSet::new(),
            as_of,
        };
        for u in &users {
            acc.users.insert(
                u.id,
                (u.name.clone(), u.slug.clone(), u.active.unwrap_or(false)),
            );
        }
        let mut rank: BTreeMap<i64, u8> = BTreeMap::new();
        for p in &direct {
            check_user(&p.user)?;
            if let Some(r) = global_rank(&p.permission) {
                let e = rank.entry(p.user.id).or_default();
                *e = (*e).max(r);
            }
        }
        for p in &groups {
            check_group(&p.group)?;
            let Some(r) = global_rank(&p.permission) else {
                continue;
            };
            if r >= 3 {
                acc.admin_groups.insert(p.group.name.clone());
            }
            for m in self.group_members(iid, &p.group.name).await? {
                let e = rank.entry(m).or_default();
                *e = (*e).max(r);
            }
        }
        for (uid, r) in rank {
            if r >= 3 {
                acc.admins.insert(uid);
            }
            if r >= 1 && acc.users.get(&uid).is_some_and(|(_, _, active)| *active) {
                acc.licensed_active.insert(uid);
            }
        }
        *self.accounts.lock().expect("accounts") = Some((Instant::now(), acc.clone()));
        Ok(acc)
    }

    async fn group_members(&self, iid: &IdentityId, g: &str) -> Result<Vec<i64>, HostError> {
        if !valid_group(g) {
            return Err(protocol("invalid group name"));
        }
        let ctx = RequestContext::Resource {
            identity: iid.clone(),
            resource: self.group_ref(g),
        };
        let path = format!(
            "/rest/api/latest/admin/groups/more-members?context={}",
            encode_query(g)
        );
        let users: Vec<WUser> = self
            .collect(iid, &path, &ctx, PLAIN, |u: &WUser| u.id.to_string())
            .await?;
        for u in &users {
            check_user(u)?;
        }
        Ok(users.into_iter().map(|u| u.id).collect())
    }

    async fn project_perms(
        &self,
        iid: &IdentityId,
        key: &str,
        repo: &HostRepoId,
    ) -> Result<ProjectPerms, HostError> {
        if let Some((at, p)) = self.projects.lock().expect("project cache").get(key)
            && at.elapsed() < self.cfg.project_ttl
        {
            return Ok(p.clone());
        }
        let as_of = UnixMillis::now();
        // Errors are about the repo being synced: an unreadable project ACL
        // makes this repo unsynced.
        let ctx = RequestContext::Resource {
            identity: iid.clone(),
            resource: self.repo_ref(repo),
        };
        let base = format!("/rest/api/latest/projects/{key}/permissions");
        let users: Vec<WPermittedUser> = self
            .collect(
                iid,
                &format!("{base}/users"),
                &ctx,
                PERM,
                |p: &WPermittedUser| format!("{}:{}", p.user.id, p.permission),
            )
            .await?;
        let groups: Vec<WPermittedGroup> = self
            .collect(
                iid,
                &format!("{base}/groups"),
                &ctx,
                PERM,
                |p: &WPermittedGroup| format!("{}:{}", p.group.name, p.permission),
            )
            .await?;
        let mut default_read = false;
        for level in ["PROJECT_READ", "PROJECT_WRITE"] {
            let r = self
                .call(
                    iid,
                    Request::get(format!("{base}/{level}/all")),
                    ctx.clone(),
                    PERM,
                    &[],
                )
                .await?;
            let p: WPermitted = parse_json(&r, "/permissions/{p}/all")?;
            default_read |= p.permitted;
        }
        let p = ProjectPerms {
            users,
            groups,
            default_read,
            as_of,
        };
        self.projects
            .lock()
            .expect("project cache")
            .insert(key.to_string(), (Instant::now(), p.clone()));
        Ok(p)
    }

    async fn sync_perms_repo_inner(
        &self,
        id: &Identity,
        repo: &HostRepoId,
    ) -> Result<PermSnapshot, HostError> {
        let mut as_of = UnixMillis::now();
        let w = self.repo_raw(&id.id, repo).await?;
        let (key, slug) = (w.project.key.clone(), w.slug.clone());
        let ctx = RequestContext::Resource {
            identity: id.id.clone(),
            resource: self.repo_ref(repo),
        };
        let base = format!("/rest/api/latest/projects/{key}/repos/{slug}/permissions");
        let users: Vec<WPermittedUser> = self
            .collect(
                &id.id,
                &format!("{base}/users"),
                &ctx,
                PERM,
                |p: &WPermittedUser| format!("{}:{}", p.user.id, p.permission),
            )
            .await?;
        let groups: Vec<WPermittedGroup> = self
            .collect(
                &id.id,
                &format!("{base}/groups"),
                &ctx,
                PERM,
                |p: &WPermittedGroup| format!("{}:{}", p.group.name, p.permission),
            )
            .await?;
        let project = self.project_perms(&id.id, &key, repo).await?;
        let site = self.site_accounts(&id.id).await?;
        as_of = UnixMillis(as_of.0.min(project.as_of.0).min(site.as_of.0));

        let mut subjects: BTreeSet<Subject> = BTreeSet::new();
        // Listed accounts that cannot read (deactivated, unlicensed): not
        // granted, and not a divergence when the search names them.
        let mut excluded: BTreeSet<Subject> = BTreeSet::new();
        let mut lossy: BTreeSet<LossReason> = BTreeSet::new();
        let other = |s: &str| LossReason::Other(s.to_string());
        for p in users.iter().chain(&project.users) {
            check_user(&p.user)?;
            match level_reads(&p.permission) {
                Some(_) => {
                    let subject = Subject::Account(p.user.id.to_string());
                    if site.can_read(p.user.id) {
                        subjects.insert(subject);
                    } else if site.users.contains_key(&p.user.id) {
                        excluded.insert(subject);
                    } else {
                        lossy.insert(other(loss::ACCOUNT_UNKNOWN));
                        excluded.insert(subject);
                    }
                }
                None => {
                    lossy.insert(other(loss::LEVEL_UNVERIFIED));
                }
            }
        }
        for p in groups.iter().chain(&project.groups) {
            check_group(&p.group)?;
            match level_reads(&p.permission) {
                Some(_) => {
                    subjects.insert(Subject::Group(p.group.name.clone()));
                }
                None => {
                    lossy.insert(other(loss::LEVEL_UNVERIFIED));
                }
            }
        }
        if project.default_read {
            subjects.insert(Subject::AllAuthenticated);
        }
        let public = w.public || w.project.public;
        if public {
            if self.cfg.public_access {
                subjects.insert(Subject::Anonymous);
            } else {
                lossy.insert(other(loss::PUBLIC_UNDECLARED));
            }
        }
        if w.project.personal() {
            lossy.insert(other(loss::PERSONAL_OWNER));
        }
        if !site.admins.is_empty() {
            lossy.insert(other(loss::GLOBAL_IMPLIED));
        }
        if self.cfg.search_divergence {
            match self.search(&id.id, &key, &slug, &ctx).await? {
                Some(found) => {
                    if found
                        .iter()
                        .any(|s| !subjects.contains(s) && !excluded.contains(s))
                    {
                        lossy.insert(other(loss::SEARCH_DIVERGENCE));
                    }
                }
                None => {
                    lossy.insert(other(loss::SEARCH_UNREADABLE));
                }
            }
        }
        let visibility = if public && self.cfg.public_access {
            Visibility::Public
        } else if project.default_read || public {
            Visibility::Internal
        } else {
            Visibility::Private
        };
        let unit = AclUnit::Repo {
            repo: RepoKey::new(self.id.clone(), repo.clone()),
        };
        Ok(PermSnapshot {
            scope: SnapshotScope::Repo {
                repo: RepoKey::new(self.id.clone(), repo.clone()),
            },
            as_of,
            granularity: Granularity::Repo,
            grants: subjects
                .into_iter()
                .map(|subject| Grant {
                    subject,
                    unit: unit.clone(),
                    level: None,
                    evidence_as_of: None,
                })
                .collect(),
            visibility: Some(visibility),
            complete: lossy.is_empty(),
            lossy: lossy.into_iter().collect(),
            identity: id.id.clone(),
        })
    }

    /// `/permissions/search` as a divergence check only (§18.4). `None`
    /// when the answer cannot be read. Its semantics are undocumented and it
    /// may not exist on every version, so only `Throttled` and `Transient`
    /// fail the snapshot; any other error makes it `search_unreadable`
    /// (never `PermsUnreadable` or a gone repo: the union itself was read).
    async fn search(
        &self,
        iid: &IdentityId,
        key: &str,
        slug: &str,
        ctx: &RequestContext,
    ) -> Result<Option<Vec<Subject>>, HostError> {
        let path = format!(
            "/rest/api/latest/projects/{key}/repos/{slug}/permissions/search?permission=REPO_READ"
        );
        let resp = match self
            .call(iid, Request::get(path), ctx.clone(), PLAIN, &[])
            .await
        {
            Ok(r) => r,
            Err(e @ (HostError::Throttled { .. } | HostError::Transient { .. })) => return Err(e),
            Err(_) => return Ok(None),
        };
        let Ok(page) = serde_json::from_slice::<Paged<WSearchEntry>>(&resp.body) else {
            return Ok(None);
        };
        if page.is_last_page != Some(true) {
            // Not documented as paged; a partial answer is unreadable.
            return Ok(None);
        }
        let mut out = Vec::new();
        for e in page.values.unwrap_or_default() {
            match (e.user, e.group) {
                (Some(u), None) if check_user(&u).is_ok() => {
                    out.push(Subject::Account(u.id.to_string()))
                }
                (None, Some(g)) if check_group(&g).is_ok() => out.push(Subject::Group(g.name)),
                _ => return Ok(None),
            }
        }
        Ok(Some(out))
    }

    async fn sync_perms_user_inner(
        &self,
        user: &UserCredHandle,
    ) -> Result<PermSnapshot, HostError> {
        let as_of = UnixMillis::now();
        let ident = self.ident(&user.identity)?;
        if user.account.host != self.id {
            return Err(protocol("account belongs to another host"));
        }
        let account: i64 = user
            .account
            .account
            .parse()
            .ok()
            .filter(|n| *n > 0)
            .ok_or_else(|| protocol("bbdc accounts are numeric user ids"))?;
        let cred_failure = |detail: &str| HostError::CredentialFailure {
            identity: user.identity.clone(),
            detail: detail.to_string(),
        };
        if ident.role != IdentityRole::User {
            return Err(cred_failure(
                "user-centric sync needs the user's own delegated token; BBDC has no impersonation [BD10]",
            ));
        }
        if !ident.scopes.iter().any(|s| s == REPO_READ_SCOPE) {
            return Err(cred_failure(
                "delegated token lacks the REPO_READ scope [BD9]",
            ));
        }
        // The user's own identity: a 401/403 is that user's credential
        // failure, never a revocation (§18.5).
        let ctx = RequestContext::SyncIdentity {
            identity: user.identity.clone(),
        };
        // Every page must be answered for the paired account (the token
        // owner), or the listing is that credential's failure.
        let repos: Vec<WRepo> = self
            .collect_as(
                &user.identity,
                "/rest/api/latest/repos?archived=ALL",
                &ctx,
                PLAIN,
                |w: &WRepo| w.id.to_string(),
                Some(account),
            )
            .await?;
        let known = self.locs.lock().expect("locs").clone();
        let mut grants = BTreeSet::new();
        let mut unknown = false;
        for w in &repos {
            check_repo(w)?;
            if known.contains_key(&w.id) {
                grants.insert(Grant {
                    subject: Subject::Account(account.to_string()),
                    unit: AclUnit::Repo {
                        repo: self.repo_key(w.id)?,
                    },
                    level: None,
                    evidence_as_of: None,
                });
            } else {
                unknown = true;
                self.discovered.lock().expect("discovered").insert(w.id);
            }
        }
        Ok(PermSnapshot {
            scope: SnapshotScope::User {
                account: user.account.clone(),
            },
            as_of,
            granularity: Granularity::Repo,
            grants: grants.into_iter().collect(),
            visibility: None,
            complete: !unknown,
            lossy: if unknown {
                vec![LossReason::Other(loss::UNKNOWN_LISTED.into())]
            } else {
                vec![]
            },
            identity: user.identity.clone(),
        })
    }

    async fn expand_group_inner(
        &self,
        id: &Identity,
        g: &HostGroup,
    ) -> Result<GroupSnapshot, HostError> {
        let as_of = UnixMillis::now();
        if g.host != self.id {
            return Err(protocol("group belongs to another host"));
        }
        let members = self.group_members(&id.id, &g.group).await?;
        // `more-members` lists every member whatever its status: only
        // accounts that can read are members for permission purposes.
        let site = self.site_accounts(&id.id).await?;
        Ok(GroupSnapshot {
            group: g.clone(),
            members: members
                .into_iter()
                .filter(|m| site.can_read(*m))
                .map(|m| m.to_string())
                .collect(),
            as_of: UnixMillis(as_of.0.min(site.as_of.0)),
            // Nesting and LDAP semantics are undocumented (caps default).
            complete: false,
        })
    }

    fn hook_base(&self, scope: &SubScope) -> Result<(String, ResourceRef), HostError> {
        match scope {
            SubScope::Project(k) if valid_key(k) => Ok((
                format!("/rest/api/latest/projects/{k}/webhooks"),
                self.group_ref(&format!("project:{k}")),
            )),
            SubScope::Repo(r) => {
                let (_, loc) = self.loc(r)?;
                Ok((
                    format!(
                        "/rest/api/latest/projects/{}/repos/{}/webhooks",
                        loc.key, loc.slug
                    ),
                    self.repo_ref(r),
                ))
            }
            _ => Err(protocol("bbdc hooks are per project or per repo")),
        }
    }

    fn events(&self) -> Vec<&'static str> {
        let mut e: Vec<&'static str> = HOOK_EVENTS.to_vec();
        if self.cfg.pr_events {
            e.extend(PR_HOOK_EVENTS);
        }
        e
    }

    async fn subscribe_inner(
        &self,
        id: &Identity,
        scope: &SubScope,
        target: &ReceiverTarget,
    ) -> Result<Subscription, HostError> {
        if origin_of(&target.url).is_none() {
            return Err(protocol("receiver URL must be http(s) without userinfo"));
        }
        let secret = target
            .secret
            .as_ref()
            .ok_or_else(|| protocol("bbdc hooks require an HMAC secret"))?
            .resolve()
            .map_err(|e| protocol(format!("hook secret: {e}")))?;
        if secret.expose().is_empty() {
            return Err(protocol("hook secret is empty; refusing to register"));
        }
        let (path, resource) = self.hook_base(scope)?;
        let body = serde_json::json!({
            "name": "lanternfish",
            "active": true,
            "events": self.events(),
            "url": target.url,
            "configuration": { "secret": secret.expose() },
        });
        let mut req = Request::get(path);
        req.method = Method::Post;
        req.headers.push((
            "Content-Type".into(),
            HeaderValue::plain("application/json"),
        ));
        req.body = Some(serde_json::to_vec(&body).map_err(|e| protocol(e.to_string()))?);
        let ctx = RequestContext::Resource {
            identity: id.id.clone(),
            resource,
        };
        let resp = self.call(&id.id, req, ctx, PLAIN, &[]).await?;
        let h: WHook = parse_json(&resp, "webhooks")?;
        if h.id <= 0 {
            return Err(protocol("hook id"));
        }
        Ok(Subscription {
            id: format!("{}:hook:{}", self.id, h.id),
            host: self.id.clone(),
            host_sub_id: Some(h.id.to_string()),
            scope: scope.clone(),
            target_url: Some(target.url.clone()),
        })
    }

    async fn subscription_health_inner(
        &self,
        id: &Identity,
        sub: &Subscription,
    ) -> Result<SubHealth, HostError> {
        let hid: i64 = sub
            .host_sub_id
            .as_deref()
            .and_then(|s| s.parse().ok())
            .filter(|n| *n > 0)
            .ok_or_else(|| protocol("subscription has no bbdc hook id"))?;
        let (base, _) = self.hook_base(&sub.scope)?;
        let ctx = RequestContext::Resource {
            identity: id.id.clone(),
            resource: ResourceRef::Subscription {
                host: self.id.clone(),
                id: sub.id.clone(),
            },
        };
        let r = self
            .call(
                &id.id,
                Request::get(format!("{base}/{hid}")),
                ctx.clone(),
                PLAIN,
                &[403, 404],
            )
            .await?;
        match r.status {
            404 => return Ok(SubHealth::Missing),
            403 => return Ok(SubHealth::Unmanaged),
            _ => {}
        }
        let h: WHook = parse_json(&r, "webhook")?;
        if h.id != hid {
            return Err(protocol("hook id mismatch"));
        }
        if !h.active {
            return Ok(SubHealth::Disabled { by_host: false });
        }
        if let Some(want) = &sub.target_url
            && h.url.as_ref() != Some(want)
        {
            return Ok(SubHealth::Degraded("hook points at another URL".into()));
        }
        if !h.events.iter().any(|e| e == "repo:refs_changed") {
            return Ok(SubHealth::Degraded(
                "hook does not send repo:refs_changed".into(),
            ));
        }
        let r = self
            .call(
                &id.id,
                Request::get(format!("{base}/{hid}/statistics/summary")),
                ctx,
                PLAIN,
                &[204, 403, 404],
            )
            .await?;
        match r.status {
            404 => return Ok(SubHealth::Missing),
            403 => return Ok(SubHealth::Unmanaged),
            204 => return Ok(SubHealth::Healthy),
            _ if r.body.iter().all(u8::is_ascii_whitespace) => return Ok(SubHealth::Healthy),
            _ => {}
        }
        let Ok(s) = serde_json::from_slice::<WStats>(&r.body) else {
            return Ok(SubHealth::Degraded("statistics unreadable".into()));
        };
        let ok = s.last_success.and_then(|i| i.at());
        let bad = [s.last_failure, s.last_error]
            .into_iter()
            .flatten()
            .filter_map(|i| i.at())
            .max();
        match (ok, bad) {
            (_, None) => Ok(SubHealth::Healthy),
            (Some(o), Some(b)) if o >= b => Ok(SubHealth::Healthy),
            _ => Ok(SubHealth::Degraded(
                "last delivery failed after the last success; the host may back off".into(),
            )),
        }
    }

    async fn list_prs_inner(
        &self,
        id: &Identity,
        repo: &HostRepoId,
    ) -> Result<Page<PrMeta>, HostError> {
        let (n, loc) = self.loc(repo)?;
        let ctx = RequestContext::Resource {
            identity: id.id.clone(),
            resource: self.repo_ref(repo),
        };
        let path = format!(
            "/rest/api/latest/projects/{}/repos/{}/pull-requests?state=OPEN",
            loc.key, loc.slug
        );
        let pulls: Vec<WPull> = self
            .collect(&id.id, &path, &ctx, PLAIN, |p: &WPull| p.id.to_string())
            .await?;
        let items = pulls
            .into_iter()
            .filter(|p| p.to_ref.repository.id == n)
            .filter(|p| p.from_ref.id.starts_with("refs/heads/") && valid_ref_name(&p.from_ref.id))
            .map(|p| PrMeta {
                id: p.id.to_string(),
                // Forks are never sources [BD19].
                same_repo: p.from_ref.repository.id == n,
                source_ref: p.from_ref.id,
                updated_at: p.updated_date.map(UnixMillis),
            })
            .collect();
        Ok(Page { items, next: None })
    }

    /// Git credentials for `iid` (§18.2): the access token as `Bearer`, or as
    /// the password of `Basic` with the account's user slug.
    pub fn git_cred(&self, iid: &IdentityId) -> Result<GitCred, HostError> {
        let ident = self.ident(iid)?;
        let token = ident
            .secret
            .resolve()
            .map_err(|e| HostError::CredentialFailure {
                identity: iid.clone(),
                detail: e.to_string(),
            })?;
        let value = match ident.git_auth {
            GitAuth::Bearer => format!("Bearer {}", token.expose()),
            GitAuth::BasicToken => {
                let user =
                    ident
                        .username
                        .as_deref()
                        .ok_or_else(|| HostError::CredentialFailure {
                            identity: iid.clone(),
                            detail: "git_auth = basic_token needs the account's username".into(),
                        })?;
                format!(
                    "Basic {}",
                    base64(format!("{user}:{}", token.expose()).as_bytes())
                )
            }
        };
        Ok(GitCred {
            authorization: Some(Secret::from_owned(value)),
        })
    }

    async fn validate_inner(&self, cred: &CredentialRecord) -> Result<CredentialReport, HostError> {
        let mut rejections = Vec::new();
        let mut warnings = Vec::new();
        let mut expires_at = cred.expires_at;
        if cred.host != self.id {
            rejections.push("credential belongs to another host".to_string());
        }
        let ident = self.identities.get(&cred.id);
        match ident {
            None => rejections.push("identity not configured for this host".into()),
            Some(i) if i.secret != cred.secret || i.role != cred.role => {
                rejections.push("record does not match the configured identity".into())
            }
            Some(_) => {}
        }
        match (cred.role, cred.kind) {
            (IdentityRole::Sync, CredKind::HttpAccessToken) => {}
            (IdentityRole::Sync, CredKind::BasicAuth) => {
                if self.cfg.basic_auth_upgraded {
                    warnings.push(
                        "basic auth on an upgraded instance: Bitbucket 10.0 disables it by default; move to an HTTP access token".into(),
                    );
                } else {
                    rejections.push(
                        "basic auth refused: Bitbucket 10.0 disables it for REST by default [BD5]; declare basic_auth = \"upgraded_instance\" to use it".into(),
                    );
                }
            }
            (IdentityRole::Sync, CredKind::GroupOrProjectToken) => rejections.push(
                "project- and repo-scope tokens cannot list across projects; use a user-scope access token".into(),
            ),
            (IdentityRole::User, CredKind::OAuth) => {
                if !cred.scopes.iter().any(|s| s == REPO_READ_SCOPE) {
                    rejections.push("delegated token lacks the REPO_READ scope [BD9]".into());
                }
            }
            (r, k) => rejections.push(format!("{k:?} is not accepted for the {r:?} role")),
        }
        if !rejections.is_empty() {
            return Ok(CredentialReport {
                accepted: false,
                warnings,
                rejections,
                expires_at,
                scope_full: None,
            });
        }
        let ctx = RequestContext::SyncIdentity {
            identity: cred.id.clone(),
        };
        let r = self
            .call(
                &cred.id,
                Request::get("/rest/api/latest/application-properties"),
                ctx.clone(),
                PLAIN,
                &[],
            )
            .await?;
        let props: WAppProps = parse_json(&r, "application-properties")?;
        if cred.role == IdentityRole::User {
            // The record names a lanternfish principal, not a BBDC account,
            // so the pairing itself is checked on every user listing; here
            // the token must at least name its account, and match the
            // configured user slug when there is one.
            match (answered_for(&r), r.header(AUTH_USER_NAME_HEADER)) {
                (None, _) => rejections.push(format!(
                    "the server does not name the token's account ({AUTH_USER_ID_HEADER}); user-centric sync cannot bind it"
                )),
                (Some(_), name) => {
                    // Slugs are lowercase names; compare without case.
                    if let Some(want) = ident.and_then(|i| i.username.as_deref())
                        && !name.is_some_and(|n| n.trim().eq_ignore_ascii_case(want))
                    {
                        rejections.push(format!(
                            "token belongs to {:?}, not the configured user {want:?}",
                            name.unwrap_or("")
                        ));
                    }
                }
            }
        }
        match major_minor(&props.version) {
            Some(v) if v < (9, 4) => rejections.push(format!(
                "Bitbucket {} is older than 9.4 LTS",
                props.version
            )),
            Some(v) if v < (10, 2) => warnings.push(format!(
                "Bitbucket {} is accepted until its end of support; 10.2 LTS or later is the target",
                props.version
            )),
            Some(v) if v > (10, 5) => warnings.push(format!(
                "Bitbucket {} is newer than the tested 10.5",
                props.version
            )),
            Some(_) => {}
            None => rejections.push("unreadable Bitbucket version".into()),
        }
        if cred.role == IdentityRole::Sync {
            let r = self
                .call(
                    &cred.id,
                    Request::get("/rest/api/latest/admin/users?start=0&limit=1"),
                    ctx.clone(),
                    PLAIN,
                    &[403],
                )
                .await?;
            if r.status == 403 {
                warnings.push(
                    "sync identity is not a global admin: repos whose permissions it cannot read become unsynced, and licensed-user evidence is unavailable".into(),
                );
            }
            match (
                ident.and_then(|i| i.username.clone()),
                ident.and_then(|i| i.token_id.clone()),
            ) {
                (Some(user), Some(tid)) => {
                    let path = format!("/rest/access-tokens/latest/users/{user}");
                    let toks: Vec<WToken> = self
                        .collect(&cred.id, &path, &ctx, PLAIN, |t: &WToken| t.id.clone())
                        .await?;
                    match toks.iter().find(|t| t.id == tid) {
                        None => rejections
                            .push("configured token_id is not among the account's tokens".into()),
                        Some(WToken {
                            expiry_date: Some(ms),
                            ..
                        }) => expires_at = Some(UnixMillis(*ms)),
                        Some(_) => warnings.push("access token has no expiry (§12.1)".into()),
                    }
                }
                _ => warnings.push(
                    "token expiry unknown: configure username and token_id to read it".into(),
                ),
            }
        }
        if let Some(w) = crate::cred::expiry_warning(expires_at, UnixMillis::now()) {
            if w == "expired" {
                rejections.push("token expired".into());
            } else {
                warnings.push(format!("token {w}"));
            }
        }
        Ok(CredentialReport {
            accepted: rejections.is_empty(),
            warnings,
            rejections,
            expires_at,
            scope_full: None,
        })
    }
}

/// Deny evidence from a complete user listing (§18.5): the repo-scope
/// grants that name this account directly on repos the listing omits.
/// Each becomes a suspension on (unit, account) (S3). A listing that is
/// incomplete, or of another scope, yields nothing.
pub fn deny_evidence(user: &PermSnapshot, repo_snaps: &[PermSnapshot]) -> Vec<(AclUnit, Subject)> {
    let SnapshotScope::User { account } = &user.scope else {
        return vec![];
    };
    if !user.complete {
        return vec![];
    }
    let subject = Subject::Account(account.account.clone());
    let listed: BTreeSet<&AclUnit> = user.grants.iter().map(|g| &g.unit).collect();
    let mut out = BTreeSet::new();
    for s in repo_snaps {
        let SnapshotScope::Repo { repo } = &s.scope else {
            continue;
        };
        if repo.host != account.host {
            continue;
        }
        for g in &s.grants {
            if g.subject == subject && !listed.contains(&g.unit) {
                out.insert((g.unit.clone(), subject.clone()));
            }
        }
    }
    out.into_iter().collect()
}

/// Deny evidence from site accounts (§18.4, §16 N2): every grant of a
/// user-scope snapshot whose account is no longer active and licensed.
/// Such an account's own token fails with a 401, which is a credential
/// failure that only ages its grants; this turns the deactivation the sync
/// identity can see into suspensions (S3) instead. Repo-scope snapshots
/// already omit such accounts ([`SiteAccounts::can_read`]).
pub fn inactive_evidence(user: &PermSnapshot, site: &SiteAccounts) -> Vec<(AclUnit, Subject)> {
    let SnapshotScope::User { account } = &user.scope else {
        return vec![];
    };
    let Ok(n) = account.account.parse::<i64>() else {
        return vec![];
    };
    if site.can_read(n) {
        return vec![];
    }
    let subject = Subject::Account(account.account.clone());
    let units: BTreeSet<&AclUnit> = user.grants.iter().map(|g| &g.unit).collect();
    units
        .into_iter()
        .map(|u| (u.clone(), subject.clone()))
        .collect()
}

impl CodeHost for BbdcHost {
    fn id(&self) -> &HostId {
        &self.id
    }
    fn caps(&self) -> &HostCaps {
        &self.caps
    }
    fn cost(&self, op: &Op) -> Cost {
        // REST and git over HTTP share one bucket per (node, user) [BD25].
        match op {
            Op::Advertise | Op::Fetch => Cost(vec![
                (BucketId(BUCKET.into()), 1.0),
                (BucketId(SCM_REFS_BUCKET.into()), 1.0),
            ]),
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
        Box::pin(async move { self.meta(&self.repo_raw(&id.id, key).await?) })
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
    fn git_remote(&self, repo: &RepoMeta, _id: &Identity) -> Result<GitRemote, HostError> {
        let rest = repo
            .clone_url
            .strip_prefix(self.transport.origin())
            .and_then(|r| r.strip_prefix("/scm/"))
            .and_then(|r| r.strip_suffix(".git"))
            .ok_or_else(|| protocol("clone URL is not this host's /scm/ path"))?;
        match rest.split_once('/') {
            Some((k, s)) if valid_key(k) && valid_slug(s) => Ok(GitRemote {
                url: repo.clone_url.clone(),
                transport: GitTransport::Https,
            }),
            _ => Err(protocol("clone URL path is not key/slug")),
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
    fn parse_hint(&self, d: &Delivery) -> Vec<Hint> {
        let unparsed = || {
            vec![Hint::Unparsed {
                subscription: d.subscription.clone(),
            }]
        };
        if d.truncated {
            return unparsed();
        }
        let header_key = d
            .headers
            .iter()
            .find(|(n, _)| n.eq_ignore_ascii_case("x-event-key"))
            .map(|(_, v)| v.trim().to_string());
        let Ok(p) = serde_json::from_slice::<WPayload>(&d.body_prefix) else {
            return unparsed();
        };
        let key = header_key
            .or_else(|| p.event_key.clone())
            .unwrap_or_default();
        if key == "diagnostics:ping" {
            return vec![];
        }
        let rid = |r: &Option<wire::WRepoId>| {
            r.as_ref()
                .filter(|r| r.id > 0)
                .and_then(|r| HostRepoId::new(r.id.to_string()).ok())
        };
        if key == "repo:modified" {
            return match rid(&p.new)
                .or_else(|| rid(&p.old))
                .or_else(|| rid(&p.repository))
            {
                Some(repo) => vec![Hint::RepoLifecycle { repo }],
                None => unparsed(),
            };
        }
        if key.starts_with("pr:") {
            let mut repos = BTreeSet::new();
            if let Some(pr) = &p.pull_request {
                for r in [&pr.to_ref, &pr.from_ref].into_iter().flatten() {
                    if let Some(id) = rid(&Some(r.repository.clone())) {
                        repos.insert(id);
                    }
                }
            }
            if let Some(id) = rid(&p.repository) {
                repos.insert(id);
            }
            return if repos.is_empty() {
                unparsed()
            } else {
                repos.into_iter().map(|repo| Hint::Refs { repo }).collect()
            };
        }
        match rid(&p.repository) {
            Some(repo) => vec![Hint::Refs { repo }],
            // refs_changed without a repo is unreadable; an unknown key
            // without one is counted and dropped (§18.6).
            None if key == "repo:refs_changed" => unparsed(),
            None => vec![],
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
            "bbdc has no ref-level read ACL (D18)",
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
mod tests {
    use super::*;
    use crate::model::HostAccount;

    fn key(n: i64) -> RepoKey {
        RepoKey::new(
            HostId::new("bb").unwrap(),
            HostRepoId::new(n.to_string()).unwrap(),
        )
    }

    fn snap(scope: SnapshotScope, grants: &[(i64, &str)], complete: bool) -> PermSnapshot {
        PermSnapshot {
            scope,
            as_of: UnixMillis(1),
            granularity: Granularity::Repo,
            grants: grants
                .iter()
                .map(|(r, a)| Grant {
                    subject: Subject::Account(a.to_string()),
                    unit: AclUnit::Repo { repo: key(*r) },
                    level: None,
                    evidence_as_of: None,
                })
                .collect(),
            visibility: None,
            complete,
            lossy: vec![],
            identity: IdentityId("u".into()),
        }
    }

    #[test]
    fn deny_evidence_from_complete_user_listing_only() {
        let acct = HostAccount {
            host: HostId::new("bb").unwrap(),
            account: "7".into(),
        };
        let user = snap(
            SnapshotScope::User {
                account: acct.clone(),
            },
            &[(1, "7")],
            true,
        );
        let repos = vec![
            snap(
                SnapshotScope::Repo { repo: key(1) },
                &[(1, "7"), (1, "8")],
                true,
            ),
            snap(SnapshotScope::Repo { repo: key(2) }, &[(2, "7")], true),
            snap(SnapshotScope::Repo { repo: key(3) }, &[(3, "8")], true),
        ];
        assert_eq!(
            deny_evidence(&user, &repos),
            vec![(AclUnit::Repo { repo: key(2) }, Subject::Account("7".into()))]
        );
        let partial = snap(SnapshotScope::User { account: acct }, &[(1, "7")], false);
        assert!(deny_evidence(&partial, &repos).is_empty());
        assert!(deny_evidence(&repos[0], &repos).is_empty());
    }

    #[test]
    fn levels_and_ranks() {
        for l in [
            "REPO_READ",
            "REPO_WRITE",
            "REPO_ADMIN",
            "PROJECT_READ",
            "PROJECT_WRITE",
            "PROJECT_ADMIN",
        ] {
            assert_eq!(level_reads(l), Some(true), "{l}");
        }
        for l in [
            "PROJECT_VIEW",
            "REPO_CREATE",
            "LICENSED_USER",
            "",
            "repo_read",
        ] {
            assert_eq!(level_reads(l), None, "{l}");
        }
        assert!(global_rank("SYS_ADMIN") > global_rank("ADMIN"));
        assert_eq!(global_rank("PROJECT_READ"), None);
    }

    #[test]
    fn paging_guard() {
        let p = |values: Option<Vec<u8>>, start, last, next| Paged {
            values,
            start,
            is_last_page: last,
            next_page_start: next,
        };
        assert!(BbdcHost::guard_page(p(Some(vec![1]), Some(0), Some(true), None), 0, "x").is_ok());
        assert_eq!(
            BbdcHost::guard_page(p(Some(vec![1]), Some(0), Some(false), Some(1)), 0, "x")
                .unwrap()
                .1,
            Some(1)
        );
        // Each anomaly fails; none yields a shorter list.
        for bad in [
            p(Some(vec![1]), Some(0), None, None),
            p(Some(vec![1]), Some(5), Some(true), None),
            p(Some(vec![]), Some(0), Some(false), Some(1)),
            p(Some(vec![1]), Some(0), Some(false), Some(0)),
            p(Some(vec![1]), Some(0), Some(false), None),
            p(None, Some(0), Some(true), None),
        ] {
            assert!(BbdcHost::guard_page(bad, 0, "x").is_err());
        }
    }
}
