//! The GitLab adapter, self-managed CE/EE 17.4+ in "admin mode" (design
//! `docs/design/scm-gitlab.md`, cited `GL§n`; `p7-scm.md` as `SCM§n`).
//! Run against GitLab CE 19.6.2: what is verified live, observed, fixed or
//! still open is listed per behaviour in `docs/status/gitlab-live.md`.
//!
//! - **Transport** (GL§4.2): REST under `/api/v4` on the configured bare
//!   origin, `PRIVATE-TOKEN` header (sensitive). Impersonation travels in
//!   the `Sudo` header only, never `?sudo=`. Accounts are numeric user ids
//!   everywhere; no login is stored or compared.
//! - **Inventory** (GL§5.1): `GET /projects` keyset-paged in id order. The
//!   adapter builds every next request itself from the last id it saw; the
//!   `Link` header is never followed. Ids must be positive and strictly
//!   increasing; a repeat, a page over `per_page`, the page cap or any
//!   failure fails the whole listing (never a shorter list). Projects
//!   pending deletion are left out (GL§5.4). Clone URLs are built from the
//!   origin and the validated `path_with_namespace`; body URLs are ignored.
//! - **Effective visibility** (GL§5.2): `visibility` combined with
//!   `repository_access_level`, so a members-only or disabled repository
//!   never maps to a wider audience than its code has.
//! - **Refs** come only from `ls-remote` (S2). [`GitLabHost::list_refs_rest`]
//!   is a diagnostic for contract tests.
//! - **Permissions**: see `perms` (GL§7).
//! - **Events**: system hooks as hints, Standard Webhooks signed; see
//!   `hooks` (GL§8). No daemon consumer exists yet.

mod hooks;
mod lookup;
mod perms;
pub mod wire;

/// The store's view of a repo's current repo-scope grants (shared with the
/// Bitbucket Cloud adapter, so the engine builds it once).
pub use crate::hosts::bbcloud::RepoGrants;
pub use hooks::{HOOK_EVENT_FLAGS, HookStats, MIN_HOOK_VERSION, SYSTEM_HOOK_EVENT, verifier};
pub use perms::{
    AccountState, AccountStatus, GuestListed, KnownRepo, ProjVis, RepoAccess, RepoObservation,
    UserOutcome, cut_reason, deny_evidence, effective_visibility, expand_internal, guest_audience,
    guest_cell, guest_listed, guests_verified, loss, reads, reads_with_guests, restrict_to_read,
};

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde::de::DeserializeOwned;

use crate::caps::{HostCaps, HostKind, Transport as GitTransport};
use crate::cost::{Bucket, BucketKind, Cost, LimitSource};
use crate::cred::{CredKind, CredentialRecord, CredentialReport, IdentityRole, Secret, SecretRef};
use crate::error::{BucketId, Classified, HostError, Observation, RequestContext, ResourceRef};
use crate::gitx::GitCred;
use crate::host::{
    BoxFut, CodeHost, Delivery, GitRemote, GroupSnapshot, Hint, Identity, Op, Page, PageToken,
    PrMeta, ReceiverTarget, RefAccess, SubHealth, SubScope, Subscription, ThrottleSignals,
    UserCredHandle, Watermark,
};
use crate::hosts::bbdc::wire::base64;
use crate::http::{HeaderValue, Request, Response, Transport, TransportError, origin_of};
use crate::model::{
    GuestAudience, HostAccount, HostGroup, HostId, HostRepoId, IdentityId, PermSnapshot, RepoKey,
    RepoMeta, UnixMillis, valid_ref_name,
};
use wire::{
    WMergeRequest, WProject, WRef, WUser, WVersion, is_insufficient_scope, is_sudo_user_not_found,
    parse_date, parse_id, parse_rfc3339, parse_version, valid_path,
};

/// `GET /projects` (inventory and Sudo listings): 2000 per 10 min (F18).
pub const PROJECTS: &str = "projects";
/// `GET /projects/:id`: 400 per minute (F18).
pub const PROJECT: &str = "project";
/// `members/all`: 200 per minute (F18).
pub const MEMBERS: &str = "members";
/// Every REST call, in addition to its own bucket (configured, GL§9).
pub const API: &str = "api";
/// Git transport concurrency.
pub const GIT: &str = "git";

/// Pending repos synced per round (GL§5.4; the value of `BBC_TARGETED_MAX`).
pub const GITLAB_TARGETED_MAX: usize = 32;
/// The oldest GitLab this adapter accepts (GL§4.3, F9).
pub const MIN_VERSION: (u32, u32) = (17, 4);
/// From this version Planners (15) can view private repository code (F6).
pub const PLANNER_READS_FROM: (u32, u32) = (18, 7);
/// From this version Guests (10) are granted where GitLab serves them the
/// code of a members-only repository (F7, D45.1): measured live on 19.6.2
/// only, so older versions keep withholding and disclosing.
pub const GUEST_READS_FROM: (u32, u32) = (19, 6);
/// Git over HTTPS takes any non-empty username with a token (F13).
pub const GIT_USER: &str = "lanternfish";
/// The scope that allows `Sudo` (F12).
pub const SUDO_SCOPE: &str = "sudo";

/// Adapter configuration (GL§12.1 keys; every one has a default).
#[derive(Debug, Clone)]
pub struct GitLabConfig {
    /// `per_page` for every listing (1..=100).
    pub page_size: u32,
    /// Pages per listing before it fails (never truncates).
    pub max_pages: u32,
    /// Whether a complete user listing of an active account is deny
    /// evidence (GL§7.7, O4). A blocked, deactivated, locked or deleted
    /// account is denied either way.
    pub user_listing_denies: bool,
    /// How long a `GET /version` answer is reused (GL§4.3).
    pub version_ttl: Duration,
    pub projects_per_10min: f64,
    pub project_gets_per_minute: f64,
    pub members_per_minute: f64,
    pub api_per_hour: f64,
    pub git_concurrency: u32,
}

impl Default for GitLabConfig {
    fn default() -> Self {
        Self {
            page_size: 100,
            max_pages: 5000,
            user_listing_denies: true,
            version_ttl: Duration::from_secs(3600),
            projects_per_10min: 2000.0,
            project_gets_per_minute: 400.0,
            members_per_minute: 200.0,
            api_per_hour: 36_000.0,
            git_concurrency: 4,
        }
    }
}

/// A token the adapter may act with: an administrator's personal access
/// token (GL§4.4 admin mode).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GitLabIdentity {
    pub secret: SecretRef,
    pub kind: CredKind,
    /// Declared scopes (`read_api`, `sudo`, `read_repository`, ...).
    pub scopes: Vec<String>,
}

impl GitLabIdentity {
    fn has(&self, s: &str) -> bool {
        self.scopes.iter().any(|x| x == s)
    }
}

/// A `RateLimit-Limit` value the host sent (F19). Its unit is not verified
/// against the hourly `api` bucket, so the adapter records the raw value
/// and applies nothing; the daemon decides (it can only lower a limit).
#[derive(Debug, Clone, PartialEq)]
pub struct LimitSignal {
    pub bucket: BucketId,
    pub raw_limit: f64,
}

/// Which bucket a call is charged to, and whether it reads an ACL.
#[derive(Debug, Clone, Copy)]
struct Flags {
    bucket: &'static str,
    perm_endpoint: bool,
}

const F_API: Flags = Flags {
    bucket: API,
    perm_endpoint: false,
};
const F_PROJECTS: Flags = Flags {
    bucket: PROJECTS,
    perm_endpoint: false,
};
const F_PROJECT: Flags = Flags {
    bucket: PROJECT,
    perm_endpoint: false,
};
const F_PROJECT_PERM: Flags = Flags {
    bucket: PROJECT,
    perm_endpoint: true,
};
const F_MEMBERS: Flags = Flags {
    bucket: MEMBERS,
    perm_endpoint: true,
};

/// A parsed version, `None` when the host's answer did not parse.
type Version = Option<(u32, u32, u32)>;

/// The read threshold `T` for a version (GL§4.3) and whether the version
/// is known and supported. Unknown or below 17.4: `T = 20`, not known.
pub fn threshold(v: Version) -> (i64, bool) {
    match v {
        Some((a, b, _)) if (a, b) >= PLANNER_READS_FROM => (15, true),
        Some((a, b, _)) if (a, b) >= MIN_VERSION => (20, true),
        _ => (20, false),
    }
}

/// This process's order of GitLab visibility reads: every read takes a
/// value before its request and another once its answer is in hand. Two
/// reads compare by these, never by the wall clock, whose millisecond
/// cannot tell a read that started after another was answered from one
/// that overlapped it (a re-enabled project read right after a disabled
/// answer was kept disabled). The retained reads live only in memory, so
/// the order never needs to survive a restart.
static READ_SEQ: AtomicU64 = AtomicU64::new(0);

/// The next value of the process-wide read order (strictly increasing).
fn read_seq() -> u64 {
    READ_SEQ.fetch_add(1, Ordering::SeqCst) + 1
}

/// When a read of a project's visibility started: the wall-clock time
/// (what a snapshot's `as_of` and a Guest grant's evidence are dated by)
/// and its place in the process's read order (what decides overlap).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ReadStart {
    pub at: UnixMillis,
    pub seq: u64,
}

impl ReadStart {
    /// Taken right before the request.
    pub fn now() -> Self {
        let at = UnixMillis::now();
        Self {
            at,
            seq: read_seq(),
        }
    }
}

/// One read of a project's visibility (F7): the raw values, when the
/// request started and when its answer was in hand, on the wall clock
/// (`start`, `end`) and in the process's read order (`start_seq`,
/// `end_seq`, which alone decide whether two reads overlap).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct VisRead {
    pub v: ProjVis,
    pub r: RepoAccess,
    pub start: UnixMillis,
    pub end: UnixMillis,
    pub start_seq: u64,
    pub end_seq: u64,
}

impl VisRead {
    /// Whether every reader supported by this observation is also supported
    /// by the other. Non-members have access only with the feature enabled.
    fn no_wider_than(self, other: Self) -> bool {
        if self.r == RepoAccess::Disabled || other.r == RepoAccess::Disabled {
            // Disabled code withholds even high-level member grants.
            return self.r == RepoAccess::Disabled;
        }
        let unknown = |read: Self| read.v == ProjVis::Unknown || read.r == RepoAccess::Unknown;
        if unknown(self) || unknown(other) {
            return unknown(self);
        }
        let audiences = |read: Self| {
            let guests = guest_audience(read.v, read.r);
            let nonmembers = if read.r == RepoAccess::Enabled {
                guests
            } else {
                GuestAudience::None
            };
            (guests, nonmembers)
        };
        let (guests, nonmembers) = audiences(self);
        let (other_guests, other_nonmembers) = audiences(other);
        guests <= other_guests && nonmembers <= other_nonmembers
    }

    /// A disjoint later read establishes the new state. Overlapping reads
    /// can only narrow the evidence until a fresh observation arrives.
    /// Order is the read order (`*_seq`), never the wall clock.
    fn reconcile(self, old: Self) -> Self {
        if self.start_seq > old.end_seq {
            return self;
        }
        if self.end_seq < old.start_seq {
            return old;
        }
        let kept = match (self.no_wider_than(old), old.no_wider_than(self)) {
            (true, true) if self.start_seq < old.start_seq => old,
            (true, _) => self,
            (_, true) => old,
            (false, false) => Self {
                v: ProjVis::Unknown,
                r: RepoAccess::Unknown,
                start: self.start.min(old.start),
                end: self.end,
                start_seq: self.start_seq.min(old.start_seq),
                end_seq: self.end_seq,
            },
        };
        Self {
            end: self.end.max(old.end),
            end_seq: self.end_seq.max(old.end_seq),
            ..kept
        }
    }
}

// A pin is sensitive even in debug output.
struct TokenFingerprint(blake3::Hash);

impl std::fmt::Debug for TokenFingerprint {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("<redacted>")
    }
}

/// A GitLab host.
#[derive(Debug)]
pub struct GitLabHost {
    id: HostId,
    caps: HostCaps,
    transport: Arc<dyn Transport>,
    identities: BTreeMap<IdentityId, GitLabIdentity>,
    cfg: GitLabConfig,
    git_token: Option<(IdentityId, TokenFingerprint)>,
    version: Mutex<Option<(Instant, Version)>>,
    /// Each project's raw `visibility` and `repository_access_level` as the
    /// newest read saw them, with the time of that read (taken before the
    /// request): what the user round judges a Guest's membership by (F7).
    /// Never from a Sudo listing's rows. Empty until the first listing.
    seen_vis: Mutex<BTreeMap<i64, VisRead>>,
    /// The administrator id the first self-check saw (GL§11).
    admin: Mutex<Option<i64>>,
    throttle: ThrottleSignals,
    limits: Mutex<Vec<LimitSignal>>,
    hooks: Mutex<HookStats>,
}

/// The clone URL no longer serves the repository it was stored for. Names
/// no repository or ref: the next listing stores the new location.
fn moved_location() -> HostError {
    HostError::Transient {
        detail: "the git URL no longer names this repository; waiting for the next listing".into(),
    }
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

fn cred_failure(iid: &IdentityId, detail: impl Into<String>) -> HostError {
    HostError::CredentialFailure {
        identity: iid.clone(),
        detail: detail.into(),
    }
}

/// Every id positive, strictly increasing, after `after`, at most `per`
/// rows (GL§5.1 paging guard).
fn check_keyset(ids: &[i64], after: Option<i64>, per: u32, what: &str) -> Result<(), HostError> {
    if ids.len() > per as usize {
        return Err(protocol(format!("{what}: page larger than per_page")));
    }
    let mut last = after.unwrap_or(0);
    for &i in ids {
        if i <= 0 || i <= last {
            return Err(protocol(format!(
                "{what}: ids not strictly increasing ({i} after {last}); refusing the listing"
            )));
        }
        last = i;
    }
    Ok(())
}

impl GitLabHost {
    pub fn new(
        id: HostId,
        transport: Arc<dyn Transport>,
        identities: BTreeMap<IdentityId, GitLabIdentity>,
        cfg: GitLabConfig,
    ) -> Result<Self, HostError> {
        if origin_of(transport.origin()).as_deref() != Some(transport.origin()) {
            return Err(protocol("transport origin must be a bare http(s) origin"));
        }
        let finite = |x: f64| x.is_finite() && x > 0.0;
        if cfg.page_size == 0
            || cfg.page_size > 100
            || cfg.max_pages == 0
            || cfg.git_concurrency == 0
            || !finite(cfg.projects_per_10min)
            || !finite(cfg.project_gets_per_minute)
            || !finite(cfg.members_per_minute)
            || !finite(cfg.api_per_hour)
        {
            return Err(protocol(
                "page_size must be 1..=100; max_pages, git_concurrency and every limit positive",
            ));
        }
        Ok(Self {
            git_token: None,
            id,
            caps: HostCaps::defaults(HostKind::GitLab),
            transport,
            identities,
            cfg,
            version: Mutex::new(None),
            seen_vis: Mutex::new(BTreeMap::new()),
            admin: Mutex::new(None),
            throttle: ThrottleSignals::default(),
            limits: Mutex::new(Vec::new()),
            hooks: Mutex::new(HookStats::default()),
        })
    }

    /// Whether user listings count as deny evidence (GL§7.7, O4).
    pub fn user_listing_denies(&self) -> bool {
        self.cfg.user_listing_denies
    }

    /// Header-learned limits seen since the last call (raw values).
    pub fn drain_limit_signals(&self) -> Vec<LimitSignal> {
        std::mem::take(&mut *self.limits.lock().expect("limits"))
    }

    /// Bucket definitions (GL§9). The documented limits may be off on the
    /// host (F18); the client meters at them anyway unless overridden.
    pub fn default_buckets(&self) -> Vec<Bucket> {
        let window = |id: &str, limit: f64, secs: u64, source| Bucket {
            id: BucketId(id.into()),
            kind: BucketKind::Window {
                limit,
                window: Duration::from_secs(secs),
            },
            source,
        };
        let d = GitLabConfig::default();
        let src = |v: f64, dv: f64| {
            if v == dv {
                LimitSource::Documented
            } else {
                LimitSource::Configured
            }
        };
        vec![
            window(
                PROJECTS,
                self.cfg.projects_per_10min,
                600,
                src(self.cfg.projects_per_10min, d.projects_per_10min),
            ),
            window(
                PROJECT,
                self.cfg.project_gets_per_minute,
                60,
                src(self.cfg.project_gets_per_minute, d.project_gets_per_minute),
            ),
            window(
                MEMBERS,
                self.cfg.members_per_minute,
                60,
                src(self.cfg.members_per_minute, d.members_per_minute),
            ),
            window(API, self.cfg.api_per_hour, 3600, LimitSource::Configured),
            Bucket {
                id: BucketId(GIT.into()),
                kind: BucketKind::Concurrency {
                    slots: self.cfg.git_concurrency,
                },
                source: LimitSource::Configured,
            },
        ]
    }

    fn ident(&self, iid: &IdentityId) -> Result<&GitLabIdentity, HostError> {
        self.identities
            .get(iid)
            .ok_or_else(|| cred_failure(iid, "identity not configured for this host"))
    }

    fn token(&self, iid: &IdentityId, secret: &SecretRef) -> Result<Secret, HostError> {
        let t = secret
            .resolve()
            .map_err(|e| cred_failure(iid, e.to_string()))?;
        if t.expose().is_empty()
            || t.expose()
                .bytes()
                .any(|b| b.is_ascii_control() || b == b' ')
        {
            return Err(cred_failure(iid, "token is empty or malformed"));
        }
        if let Some((id, expected)) = &self.git_token
            && iid == id
            && blake3::hash(t.expose().as_bytes()) != expected.0
        {
            return Err(cred_failure(
                iid,
                "GitLab token changed; restart the sync process after rotation",
            ));
        }
        Ok(t)
    }

    fn repo_ref(&self, repo: &HostRepoId) -> ResourceRef {
        ResourceRef::Repo {
            repo: RepoKey::new(self.id.clone(), repo.clone()),
        }
    }

    fn account(&self, a: i64) -> HostAccount {
        HostAccount {
            host: self.id.clone(),
            account: a.to_string(),
        }
    }

    fn probe_ctx(&self, iid: &IdentityId, a: i64) -> RequestContext {
        RequestContext::UserProbe {
            identity: iid.clone(),
            principal: self.account(a),
            resource: ResourceRef::Account {
                account: self.account(a),
            },
        }
    }

    /// Send one request with `secret` and classify the answer (GL§10).
    /// Statuses in `raw` are returned unclassified.
    #[allow(clippy::too_many_arguments)]
    async fn call_with(
        &self,
        iid: &IdentityId,
        secret: &SecretRef,
        mut req: Request,
        ctx: RequestContext,
        flags: Flags,
        sudo: Option<i64>,
        raw: &[u16],
    ) -> Result<Response, HostError> {
        let token = self.token(iid, secret)?;
        req.headers.push((
            "PRIVATE-TOKEN".into(),
            HeaderValue::sensitive(token.expose()),
        ));
        req.headers
            .push(("Accept".into(), HeaderValue::plain("application/json")));
        if let Some(a) = sudo {
            req.headers
                .push(("Sudo".into(), HeaderValue::sensitive(a.to_string())));
        }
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
        if let Some(l) = resp
            .header("ratelimit-limit")
            .and_then(|v| v.trim().parse::<f64>().ok())
            .filter(|l| l.is_finite() && *l > 0.0)
        {
            self.limits.lock().expect("limits").push(LimitSignal {
                bucket: BucketId(API.into()),
                raw_limit: l,
            });
        }
        if raw.contains(&resp.status) {
            return Ok(resp);
        }
        let mut o = Observation::new(resp.status, ctx, endpoint);
        o.bucket = BucketId(flags.bucket.into());
        o.perm_endpoint = flags.perm_endpoint;
        o.retry_after = resp
            .header("retry-after")
            .and_then(crate::cost::parse_retry_after);
        o.insufficient_scope = resp.status == 403 && is_insufficient_scope(&resp.body);
        o.sudo_user_not_found =
            sudo.is_some() && resp.status == 404 && is_sudo_user_not_found(&resp.body);
        match crate::error::classify(HostKind::GitLab, &o) {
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

    async fn call(
        &self,
        iid: &IdentityId,
        req: Request,
        ctx: RequestContext,
        flags: Flags,
        sudo: Option<i64>,
        raw: &[u16],
    ) -> Result<Response, HostError> {
        let ident = self.ident(iid)?;
        self.call_with(iid, &ident.secret, req, ctx, flags, sudo, raw)
            .await
    }

    /// An offset-paged listing to an empty page: `x-total` (when sent)
    /// must match, the page cap is an error, any failure fails it all.
    async fn collect_offset<T: DeserializeOwned>(
        &self,
        iid: &IdentityId,
        path: &str,
        ctx: &RequestContext,
        flags: Flags,
    ) -> Result<Vec<T>, HostError> {
        let sep = if path.contains('?') { '&' } else { '?' };
        let mut out = Vec::new();
        let mut total: Option<usize> = None;
        for page in 1..=self.cfg.max_pages {
            let url = format!("{path}{sep}per_page={}&page={page}", self.cfg.page_size);
            let resp = self
                .call(iid, Request::get(url), ctx.clone(), flags, None, &[])
                .await?;
            if page == 1 {
                total = resp.header("x-total").and_then(|v| v.trim().parse().ok());
            }
            let rows: Vec<T> = parse_json(&resp, path)?;
            if rows.len() > self.cfg.page_size as usize {
                return Err(protocol(format!("{path}: page larger than per_page")));
            }
            if rows.is_empty() {
                return match total {
                    Some(t) if t != out.len() => Err(HostError::Transient {
                        detail: format!(
                            "{path}: listed {} of x-total {t} (changed while paging)",
                            out.len()
                        ),
                    }),
                    _ => Ok(out),
                };
            }
            out.extend(rows);
        }
        Err(protocol(format!(
            "{path}: more than {} pages; refusing a partial listing",
            self.cfg.max_pages
        )))
    }

    fn keyset_path(&self, filter: &str, after: Option<i64>) -> String {
        let mut p = format!(
            "/api/v4/projects?{filter}pagination=keyset&order_by=id&sort=asc&per_page={}",
            self.cfg.page_size
        );
        if let Some(a) = after {
            p.push_str(&format!("&id_after={a}"));
        }
        p
    }

    /// The host's version, reused for `version_ttl` (GL§4.3). `Ok(None)`
    /// when the answer does not parse as a version.
    pub async fn version(&self, iid: &IdentityId) -> Result<Version, HostError> {
        if let Some((at, v)) = *self.version.lock().expect("version")
            && at.elapsed() < self.cfg.version_ttl
        {
            return Ok(v);
        }
        let v = self.read_version(iid, None).await?;
        *self.version.lock().expect("version") = Some((Instant::now(), v));
        Ok(v)
    }

    async fn read_version(
        &self,
        iid: &IdentityId,
        secret: Option<&SecretRef>,
    ) -> Result<Version, HostError> {
        let ctx = RequestContext::SyncIdentity {
            identity: iid.clone(),
        };
        let req = Request::get("/api/v4/version");
        let r = match secret {
            Some(s) => self.call_with(iid, s, req, ctx, F_API, None, &[]).await?,
            None => self.call(iid, req, ctx, F_API, None, &[]).await?,
        };
        let w: WVersion = parse_json(&r, "/api/v4/version")?;
        Ok(parse_version(&w.version))
    }

    /// `T` and whether the version is known and supported.
    pub async fn threshold(&self, iid: &IdentityId) -> Result<(i64, bool), HostError> {
        Ok(threshold(self.version(iid).await?))
    }

    async fn whoami(
        &self,
        iid: &IdentityId,
        secret: &SecretRef,
        sudo: Option<i64>,
    ) -> Result<WUser, HostError> {
        let ctx = RequestContext::SyncIdentity {
            identity: iid.clone(),
        };
        let r = self
            .call_with(
                iid,
                secret,
                Request::get("/api/v4/user"),
                ctx,
                F_API,
                sudo,
                &[],
            )
            .await?;
        parse_json(&r, "/api/v4/user")
    }

    /// Per-round self-check (GL§11): the token still answers as the same
    /// active administrator. Anything else is `CredentialFailure`, so a
    /// demoted or swapped token is never read as "everyone lost access".
    ///
    /// `GET /user` alone is not enough (seen live on CE 19.6.2): with Admin
    /// Mode on, a token without the `admin_mode` scope still reads
    /// `is_admin: true` there, yet gets the non-administrator view
    /// everywhere else (private projects missing from `GET /projects`,
    /// `members/all` 404, Sudo 403). So the token must also see its own
    /// account in the administrator's view: `GET /users/:id` with
    /// `is_admin: true` and `external` present.
    pub async fn self_check(&self, iid: &IdentityId) -> Result<i64, HostError> {
        let secret = self.ident(iid)?.secret.clone();
        let me = self.whoami(iid, &secret, None).await?;
        if me.id <= 0 || me.state.as_deref() != Some("active") || me.is_admin != Some(true) {
            return Err(cred_failure(
                iid,
                "sync token is no longer an active administrator",
            ));
        }
        {
            let admin = self.admin.lock().expect("admin");
            if let Some(a) = *admin
                && a != me.id
            {
                return Err(cred_failure(
                    iid,
                    format!("sync token now answers as user {}, not {a}", me.id),
                ));
            }
        }
        let ctx = RequestContext::SyncIdentity {
            identity: iid.clone(),
        };
        let r = self
            .call_with(
                iid,
                &secret,
                Request::get(format!("/api/v4/users/{}", me.id)),
                ctx,
                F_API,
                None,
                &[],
            )
            .await?;
        let view: WUser = parse_json(&r, "/api/v4/users/:id")?;
        if view.id != me.id || view.is_admin != Some(true) || view.external.is_none() {
            return Err(cred_failure(
                iid,
                "sync token does not act as an administrator (Admin Mode on and no admin_mode scope?)",
            ));
        }
        let mut admin = self.admin.lock().expect("admin");
        match *admin {
            Some(a) if a != me.id => Err(cred_failure(
                iid,
                format!("sync token now answers as user {}, not {a}", me.id),
            )),
            _ => {
                *admin = Some(me.id);
                Ok(me.id)
            }
        }
    }

    /// `GET /user` with `Sudo: <own id>` must answer as the token's owner
    /// (GL§7.4 errors, GL§11).
    async fn self_sudo(&self, iid: &IdentityId, secret: &SecretRef) -> Result<i64, HostError> {
        let me = self.whoami(iid, secret, None).await?;
        if me.id <= 0 {
            return Err(protocol("/api/v4/user: id"));
        }
        let echo = self.whoami(iid, secret, Some(me.id)).await?;
        if echo.id != me.id {
            return Err(cred_failure(iid, "self-sudo answered for another account"));
        }
        Ok(me.id)
    }

    /// Record a read of a project's visibility that started at `at` and
    /// whose answer is in hand now. Return the raw and retained observations.
    fn note_vis(&self, id: i64, v: ProjVis, r: RepoAccess, at: ReadStart) -> (VisRead, VisRead) {
        let new = VisRead {
            v,
            r,
            start: at.at,
            end: UnixMillis(UnixMillis::now().0.max(at.at.0)),
            start_seq: at.seq,
            end_seq: read_seq().max(at.seq),
        };
        let mut m = self.seen_vis.lock().unwrap_or_else(|e| e.into_inner());
        let kept = m.get(&id).map_or(new, |&old| new.reconcile(old));
        m.insert(id, kept);
        (new, kept)
    }

    /// The read of a project's visibility this adapter keeps (F7): the
    /// newest, or the narrower of overlapping ones.
    pub fn seen_read(&self, id: i64) -> Option<VisRead> {
        self.seen_vis
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(&id)
            .copied()
    }

    /// The newest recorded read of a project's visibility (F7).
    pub fn seen_visibility(&self, id: i64) -> Option<(ProjVis, RepoAccess, UnixMillis)> {
        self.seen_vis
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(&id)
            .map(|x| (x.v, x.r, x.start))
    }

    /// `w` as read at `at` (before the request).
    fn meta(&self, w: &WProject, at: ReadStart) -> Result<RepoMeta, HostError> {
        let path = w
            .path_with_namespace
            .as_deref()
            .filter(|p| valid_path(p))
            .ok_or_else(|| protocol(format!("project {}: invalid path_with_namespace", w.id)))?;
        if w.id <= 0 {
            return Err(protocol("project id"));
        }
        let (pv, ra) = (
            ProjVis::parse(w.visibility.as_deref()),
            RepoAccess::parse(w.repository_access_level.as_deref()),
        );
        // The retained read is this row, a narrower overlapping read, or a
        // read that started after this answer was in hand (read order, not
        // the wall clock). The last one is newer evidence the permission
        // sweep has already recorded in the store, widening or not
        // (`Store::narrow_on_read`); listing this older row over it would
        // only reset the repo spuriously.
        let (_, kept) = self.note_vis(w.id, pv, ra, at);
        let (visibility, repository_access_private, disabled) =
            effective_visibility(kept.v, kept.r);
        let key = |i: i64| -> Result<RepoKey, HostError> {
            HostRepoId::new(i.to_string())
                .map(|r| RepoKey::new(self.id.clone(), r))
                .map_err(|e| protocol(e.to_string()))
        };
        Ok(RepoMeta {
            key: key(w.id)?,
            repo_id: format!("{}/{path}", self.id),
            clone_url: format!("{}/{path}.git", self.transport.origin()),
            default_branch: w
                .default_branch
                .as_deref()
                .map(|b| format!("refs/heads/{b}"))
                .filter(|r| valid_ref_name(r)),
            visibility,
            archived: w.archived.unwrap_or(false),
            disabled,
            fork_of: match &w.forked_from_project {
                Some(p) if p.id > 0 => Some(key(p.id)?),
                _ => None,
            },
            repository_access_private,
            guest_audience: guest_audience(kept.v, kept.r),
            etag: None,
            updated_at: w
                .updated_at
                .as_deref()
                .or(w.last_activity_at.as_deref())
                .and_then(parse_rfc3339)
                .map(UnixMillis),
        })
    }

    fn project_id(repo: &HostRepoId) -> Result<i64, HostError> {
        parse_id(repo.as_str()).ok_or_else(|| {
            protocol(format!(
                "gitlab project id {:?} is not canonical decimal",
                repo.as_str()
            ))
        })
    }

    /// `GET /projects/:id`; the answer's id must be the asked one.
    async fn project_raw(
        &self,
        iid: &IdentityId,
        repo: &HostRepoId,
        flags: Flags,
    ) -> Result<WProject, HostError> {
        let n = Self::project_id(repo)?;
        let ctx = RequestContext::Resource {
            identity: iid.clone(),
            resource: self.repo_ref(repo),
        };
        let r = self
            .call(
                iid,
                Request::get(format!("/api/v4/projects/{n}")),
                ctx,
                flags,
                None,
                &[],
            )
            .await?;
        let w: WProject = parse_json(&r, "/api/v4/projects/:id")?;
        if w.id != n {
            return Err(protocol(format!("asked for project {n}, got {}", w.id)));
        }
        if w.pending_deletion() {
            return Err(HostError::ResourceGone {
                resource: self.repo_ref(repo),
                confirmed: false,
            });
        }
        Ok(w)
    }

    /// Before and after every git exchange (R61 B2): project `repo`, read
    /// by its id, still lives at the path `url` names. The clone URL is
    /// built from `path_with_namespace`, and only a listing rewrites the
    /// stored one, so after a rename and a new project at the old path the
    /// URL serves another project's repository. Then `Transient` (naming
    /// no repository or ref), never a fetch; the next listing stores the
    /// new path. The URL is rebuilt exactly as [`Self::meta`] builds it
    /// (never `http_url_to_repo`, S7), without `meta`'s visibility note
    /// (F7): this read changes no permission state. A project pending
    /// deletion or gone answers its error, which fails the attempt too.
    pub async fn confirm_git_location(
        &self,
        id: &Identity,
        repo: &RepoMeta,
        url: &str,
    ) -> Result<(), HostError> {
        if repo.key.host != self.id {
            return Err(protocol("repo belongs to another host"));
        }
        let w = self.project_raw(&id.id, &repo.key.repo, F_PROJECT).await?;
        let here = w
            .path_with_namespace
            .as_deref()
            .filter(|p| valid_path(p))
            .map(|p| format!("{}/{p}.git", self.transport.origin()));
        if here.as_deref() != Some(url) {
            return Err(moved_location());
        }
        Ok(())
    }

    async fn list_repos_inner(
        &self,
        id: &Identity,
        page: Option<PageToken>,
    ) -> Result<Page<RepoMeta>, HostError> {
        // Token `<last id>:<page number>` (the page number enforces the cap).
        let (after, n) = match &page {
            None => (None, 1u32),
            Some(p) => {
                let (a, n) =
                    p.0.split_once(':')
                        .ok_or_else(|| protocol("bad page token"))?;
                (
                    Some(parse_id(a).ok_or_else(|| protocol("bad page token"))?),
                    n.parse::<u32>()
                        .ok()
                        .filter(|n| *n >= 2)
                        .ok_or_else(|| protocol("bad page token"))?,
                )
            }
        };
        if n > self.cfg.max_pages {
            return Err(protocol(format!(
                "inventory: more than {} pages; refusing a partial listing",
                self.cfg.max_pages
            )));
        }
        // A listing in a non-administrator's view is shorter, not failed
        // (Admin Mode, see `self_check`): check the view before the first
        // page so such a listing never reads as "those projects are gone".
        if page.is_none() {
            self.self_check(&id.id).await?;
        }
        let ctx = RequestContext::SyncIdentity {
            identity: id.id.clone(),
        };
        let path = self.keyset_path("", after);
        let at = ReadStart::now();
        let r = self
            .call(&id.id, Request::get(path), ctx, F_PROJECTS, None, &[])
            .await?;
        let rows: Vec<WProject> = parse_json(&r, "/api/v4/projects")?;
        let ids: Vec<i64> = rows.iter().map(|w| w.id).collect();
        check_keyset(&ids, after, self.cfg.page_size, "/api/v4/projects")?;
        // Only the raw array being empty ends the listing: a page whose
        // rows are all pending deletion still has a next page.
        let Some(&last) = ids.last() else {
            return Ok(Page {
                items: vec![],
                next: None,
            });
        };
        let items = rows
            .iter()
            .filter(|w| !w.pending_deletion())
            .map(|w| self.meta(w, at))
            .collect::<Result<_, _>>()?;
        Ok(Page {
            items,
            next: Some(PageToken(format!("{last}:{}", n + 1))),
        })
    }

    /// Branches and tags over REST, `(full ref, commit)`, offset-paged.
    /// Diagnostics and contract tests only; the reconciler never uses it.
    pub async fn list_refs_rest(
        &self,
        id: &Identity,
        repo: &HostRepoId,
    ) -> Result<Vec<(String, String)>, HostError> {
        let n = Self::project_id(repo)?;
        let ctx = RequestContext::Resource {
            identity: id.id.clone(),
            resource: self.repo_ref(repo),
        };
        let base = format!("/api/v4/projects/{n}/repository");
        let mut out = Vec::new();
        for (kind, prefix) in [("branches", "refs/heads/"), ("tags", "refs/tags/")] {
            let rows: Vec<WRef> = self
                .collect_offset(&id.id, &format!("{base}/{kind}"), &ctx, F_API)
                .await?;
            out.extend(
                rows.into_iter()
                    .map(|r| (format!("{prefix}{}", r.name), r.commit.id)),
            );
        }
        out.retain(|(r, _)| valid_ref_name(r));
        out.sort();
        Ok(out)
    }

    async fn list_prs_inner(
        &self,
        id: &Identity,
        repo: &HostRepoId,
        since: Option<Watermark>,
    ) -> Result<Page<PrMeta>, HostError> {
        let n = Self::project_id(repo)?;
        let ctx = RequestContext::Resource {
            identity: id.id.clone(),
            resource: self.repo_ref(repo),
        };
        let mut path = format!(
            "/api/v4/projects/{n}/merge_requests?state=opened&order_by=updated_at&sort=desc"
        );
        if let Some(w) = since {
            let ok = parse_rfc3339(&w.0).is_some()
                && w.0
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b':' | b'.' | b'+'));
            if !ok {
                return Err(protocol("merge request watermark is not RFC 3339"));
            }
            let enc = w.0.replace(':', "%3A").replace('+', "%2B");
            path.push_str(&format!("&updated_after={enc}"));
        }
        let rows: Vec<WMergeRequest> = self.collect_offset(&id.id, &path, &ctx, F_API).await?;
        let mut seen = std::collections::BTreeSet::new();
        let mut items = Vec::new();
        for m in rows {
            if m.iid <= 0 || !seen.insert(m.iid) {
                return Err(protocol(format!("{path}: bad or repeated iid {}", m.iid)));
            }
            if m.state.as_deref().is_some_and(|s| s != "opened") {
                return Err(protocol(format!("{path}: MR {} is not open", m.iid)));
            }
            if m.target_project_id != Some(n) {
                return Err(protocol(format!(
                    "{path}: MR {} targets another project",
                    m.iid
                )));
            }
            // A source branch that is not a valid ref name is dropped
            // (GL§6.2): it could never be fetched anyway.
            let Some(source_ref) = m
                .source_branch
                .as_deref()
                .map(|b| format!("refs/heads/{b}"))
                .filter(|r| valid_ref_name(r))
            else {
                continue;
            };
            items.push(PrMeta {
                id: m.iid.to_string(),
                source_ref,
                // Forks are never sources (F24).
                same_repo: m.source_project_id == Some(n),
                updated_at: m
                    .updated_at
                    .as_deref()
                    .and_then(parse_rfc3339)
                    .map(UnixMillis),
            });
        }
        Ok(Page { items, next: None })
    }

    /// Git credentials for `iid`: `Authorization: Basic` with a fixed
    /// username and the token as the password (F13), never in a URL.
    pub fn git_cred(&self, iid: &IdentityId) -> Result<GitCred, HostError> {
        let token = self.token(iid, &self.ident(iid)?.secret)?;
        Ok(Self::git_authorization(&token))
    }

    /// Bind this daemon adapter's REST identity and its git authorization to
    /// the same read. Each later REST request still rechecks the secret source.
    pub fn pin_git_cred(&mut self, iid: &IdentityId) -> Result<GitCred, HostError> {
        let token = self.token(iid, &self.ident(iid)?.secret)?;
        self.git_token = Some((
            iid.clone(),
            TokenFingerprint(blake3::hash(token.expose().as_bytes())),
        ));
        Ok(Self::git_authorization(&token))
    }

    fn git_authorization(token: &Secret) -> GitCred {
        GitCred {
            authorization: Some(Secret::from_owned(format!(
                "Basic {}",
                base64(format!("{GIT_USER}:{}", token.expose()).as_bytes())
            ))),
        }
    }

    /// Recheck the secret reference, its file permissions and the value pinned for git.
    pub fn check_sync_token(&self, iid: &IdentityId) -> Result<(), HostError> {
        self.token(iid, &self.ident(iid)?.secret).map(drop)
    }

    /// Run one budget charge before each outgoing REST request.
    pub async fn validate_sync_credential(
        &self,
        iid: &IdentityId,
        charge: &mut impl FnMut() -> Result<(), HostError>,
    ) -> Result<CredentialReport, HostError> {
        let ident = self.ident(iid)?;
        self.validate_inner(
            &CredentialRecord {
                id: iid.clone(),
                host: self.id.clone(),
                role: IdentityRole::Sync,
                principal: None,
                kind: ident.kind,
                secret: ident.secret.clone(),
                scopes: ident.scopes.clone(),
                expires_at: None,
            },
            charge,
        )
        .await
    }

    async fn validate_inner(
        &self,
        cred: &CredentialRecord,
        charge: &mut impl FnMut() -> Result<(), HostError>,
    ) -> Result<CredentialReport, HostError> {
        let mut rej: Vec<String> = Vec::new();
        let mut warn: Vec<String> = Vec::new();
        let has = |s: &str| cred.scopes.iter().any(|x| x == s);
        if cred.host != self.id {
            rej.push("credential belongs to another host".into());
        }
        if cred.role != IdentityRole::Sync {
            rej.push("GitLab admin mode has no delegated user tokens; Sudo replaces them".into());
        }
        match cred.kind {
            CredKind::Pat => {}
            CredKind::DeployToken => {
                rej.push("deploy tokens cannot use the GitLab API (F12)".into());
            }
            CredKind::GroupOrProjectToken | CredKind::ServiceAccount => rej.push(format!(
                "{:?} cannot carry the sudo scope; admin mode needs an administrator's personal access token (group mode is not built)",
                cred.kind
            )),
            k => rej.push(format!(
                "{k:?} is not supported; use an administrator's personal access token"
            )),
        }
        if !has(SUDO_SCOPE) {
            rej.push("declared scopes lack sudo".into());
        }
        if !has("read_api") && !has("api") {
            rej.push("declared scopes lack read_api (or api)".into());
        }
        if !has("read_repository") && !has("api") {
            rej.push("declared scopes lack read_repository (or api)".into());
        }
        if !rej.is_empty() {
            return Ok(CredentialReport {
                accepted: false,
                warnings: warn,
                rejections: rej,
                expires_at: cred.expires_at,
                scope_full: None,
            });
        }
        let iid = &cred.id;
        let ctx = || RequestContext::SyncIdentity {
            identity: iid.clone(),
        };
        let refused = |e: &HostError| {
            matches!(
                e,
                HostError::CredentialFailure { .. } | HostError::PrincipalRevoked { .. }
            )
        };
        charge()?;
        match self.read_version(iid, Some(&cred.secret)).await? {
            Some((a, b, c)) if (a, b) >= MIN_VERSION => {
                let _ = c;
            }
            Some(_) => rej.push(format!(
                "GitLab {}.{} or newer is required",
                MIN_VERSION.0, MIN_VERSION.1
            )),
            None => rej.push("GitLab version is not parseable".into()),
        }
        charge()?;
        let me = self.whoami(iid, &cred.secret, None).await?;
        if me.id <= 0 {
            return Err(protocol("/api/v4/user: id"));
        }
        if me.state.as_deref() != Some("active") || me.is_admin != Some(true) {
            rej.push("admin mode needs an active administrator's token".into());
        }
        charge()?;
        let r = self
            .call_with(
                iid,
                &cred.secret,
                Request::get("/api/v4/personal_access_tokens/self"),
                ctx(),
                F_API,
                None,
                &[],
            )
            .await?;
        let tok: wire::WToken = parse_json(&r, "/api/v4/personal_access_tokens/self")?;
        if tok.active != Some(true) || tok.revoked == Some(true) {
            rej.push("token is not active".into());
        }
        if tok.user_id.is_some_and(|u| u != me.id) {
            rej.push("token belongs to another user than /user answered".into());
        }
        for s in &cred.scopes {
            if !tok.scopes.iter().any(|t| t == s) {
                rej.push(
                    match s.as_str() {
                        "sudo" => "token lacks declared sudo scope",
                        "read_api" => "token lacks declared read_api scope",
                        "read_repository" => "token lacks declared read_repository scope",
                        "admin_mode" => "token lacks declared admin_mode scope",
                        "api" => "token lacks declared api scope",
                        _ => "token lacks a declared scope",
                    }
                    .into(),
                );
            }
        }
        let expires_at = cred.expires_at.or_else(|| {
            tok.expires_at
                .as_deref()
                .and_then(parse_date)
                .map(|d| UnixMillis(d * 86_400_000))
        });
        charge()?;
        match self.whoami(iid, &cred.secret, Some(me.id)).await {
            Ok(echo) if echo.id == me.id => {}
            Ok(_) => rej.push("self-sudo answered for a different administrator".into()),
            Err(e) if refused(&e) => {
                rej.push("self-sudo refused: check the administrator and sudo scope".into())
            }
            Err(e) => return Err(e),
        }
        if rej.is_empty() {
            charge()?;
            let path = format!("/api/v4/users/{}/memberships?per_page=1&page=1", me.id);
            let r = self
                .call_with(
                    iid,
                    &cred.secret,
                    Request::get(path),
                    ctx(),
                    F_API,
                    None,
                    &[],
                )
                .await?;
            let m: Vec<serde_json::Value> = parse_json(&r, "/api/v4/users/:id/memberships")?;
            if !m.is_empty() {
                warn.push(
                    "the sync administrator has project or group memberships: use a dedicated account with none, so a dropped Sudo header can only under-grant (GL§7.4)".into(),
                );
            }
        }
        if has("api") {
            warn.push(
                "token has the api scope: broader than needed unless hooks are managed".into(),
            );
        }
        match crate::cred::expiry_warning(expires_at, UnixMillis::now()) {
            Some("expired") => rej.push("token expired".into()),
            Some(w) => warn.push(format!("token {w}")),
            None if expires_at.is_none() => warn.push("token expiry unknown".into()),
            None => {}
        }
        Ok(CredentialReport {
            accepted: rej.is_empty(),
            warnings: warn,
            rejections: rej,
            expires_at,
            scope_full: Some(has(SUDO_SCOPE)),
        })
    }
}

impl CodeHost for GitLabHost {
    fn id(&self) -> &HostId {
        &self.id
    }
    fn caps(&self) -> &HostCaps {
        &self.caps
    }
    fn cost(&self, op: &Op) -> Cost {
        let c = |v: &[&str]| Cost(v.iter().map(|b| (BucketId((*b).into()), 1.0)).collect());
        match op {
            Op::Advertise | Op::Fetch => c(&[GIT]),
            Op::ListRepos => c(&[PROJECTS, API]),
            Op::GetRepo => c(&[PROJECT, API]),
            Op::SyncPermsRepo => Cost(vec![
                (BucketId(PROJECT.into()), 1.0),
                (BucketId(MEMBERS.into()), 1.0),
                (BucketId(API.into()), 2.0),
            ]),
            // Status, Sudo check and one listing page (GL§9; Sudo listings
            // are charged to the sync identity, F20 being unknown).
            Op::SyncPermsUser => Cost(vec![
                (BucketId(PROJECTS.into()), 1.0),
                (BucketId(API.into()), 3.0),
            ]),
            Op::ListPrs
            | Op::Subscribe
            | Op::SubscriptionHealth
            | Op::ExpandGroup
            | Op::CheckRefAccess
            | Op::ValidateCredential => c(&[API]),
        }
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
        Box::pin(async move {
            let at = ReadStart::now();
            self.meta(&self.project_raw(&id.id, key, F_PROJECT).await?, at)
        })
    }
    fn list_prs<'a>(
        &'a self,
        id: &'a Identity,
        repo: &'a HostRepoId,
        since: Option<Watermark>,
    ) -> BoxFut<'a, Result<Page<PrMeta>, HostError>> {
        Box::pin(self.list_prs_inner(id, repo, since))
    }
    fn git_remote(&self, repo: &RepoMeta, _id: &Identity) -> Result<GitRemote, HostError> {
        let rest = repo
            .clone_url
            .strip_prefix(self.transport.origin())
            .and_then(|r| r.strip_prefix('/'))
            .and_then(|r| r.strip_suffix(".git"))
            .ok_or_else(|| protocol("clone URL is not on this host's origin"))?;
        if !valid_path(rest) {
            return Err(protocol("clone URL path is not a valid project path"));
        }
        Ok(GitRemote {
            url: repo.clone_url.clone(),
            transport: GitTransport::Https,
        })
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
        self.parse_hint_inner(d)
    }
    fn sync_perms_repo<'a>(
        &'a self,
        id: &'a Identity,
        repo: &'a HostRepoId,
    ) -> BoxFut<'a, Result<PermSnapshot, HostError>> {
        Box::pin(async move {
            self.sync_perms_repo_observed(id, repo)
                .await
                .map(|(s, _, _)| s)
        })
    }
    /// Every listed id is treated as inventoried and `as_of` is this
    /// call's start; the GitLab round uses [`GitLabHost::sync_user`]. This
    /// path knows no `max_staleness`, so its Guest floor is `as_of`
    /// itself: every Guest-only grant (resting on an earlier visibility
    /// read) is withheld and disclosed, never written unbounded.
    fn sync_perms_user<'a>(
        &'a self,
        user: &'a UserCredHandle,
    ) -> BoxFut<'a, Result<PermSnapshot, HostError>> {
        Box::pin(async move {
            let now = UnixMillis::now();
            match self
                .sync_user(user, now, now, &|_| KnownRepo::Indexed)
                .await?
            {
                UserOutcome::Synced { snapshot, .. } => Ok(snapshot),
                UserOutcome::Skipped { detail, .. } => Err(protocol(detail)),
            }
        })
    }
    /// `members/all` is already expanded by the host (GL§7.2).
    fn expand_group<'a>(
        &'a self,
        _id: &'a Identity,
        _g: &'a HostGroup,
    ) -> BoxFut<'a, Result<GroupSnapshot, HostError>> {
        Box::pin(std::future::ready(Err(protocol(
            "not applicable to GitLab: no group subjects are emitted",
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
            "not applicable to GitLab: protected branches gate writes only (D18)",
        ))))
    }
    fn validate_credential<'a>(
        &'a self,
        cred: &'a CredentialRecord,
    ) -> BoxFut<'a, Result<CredentialReport, HostError>> {
        Box::pin(async move { self.validate_inner(cred, &mut || Ok(())).await })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A read that started at `s` on both clocks, before any read the
    /// process answers after this call (small `s`): tests model overlaps
    /// by start values alone.
    fn started(s: i64) -> ReadStart {
        READ_SEQ.fetch_max(1_000_000, Ordering::SeqCst);
        ReadStart {
            at: UnixMillis(s),
            seq: s as u64,
        }
    }

    /// F7 review 8: a later read replaces an earlier one; an older one
    /// never does; when two reads overlap, the narrower answer is kept
    /// (unknown narrowest), the later-started on a tie.
    #[test]
    fn overlapping_visibility_reads_keep_the_narrower() {
        let read = |v, r, start, end| VisRead {
            v,
            r,
            start: UnixMillis(start),
            end: UnixMillis(end),
            start_seq: start as u64,
            end_seq: end as u64,
        };
        use ProjVis as P;
        use RepoAccess as R;
        let wide = read(P::Public, R::Private, 10, 20);
        let later = read(P::Public, R::Enabled, 21, 30);
        assert_eq!(later.reconcile(wide), later);
        let earlier = read(P::Private, R::Enabled, 1, 9);
        assert_eq!(earlier.reconcile(wide), wide);
        let narrow = read(P::Internal, R::Private, 15, 25);
        assert_eq!(narrow.reconcile(wide), narrow);
        assert_eq!(wide.reconcile(narrow), narrow);
        let unknown = read(P::Unknown, R::Private, 5, 15);
        assert_eq!(unknown.reconcile(narrow).v, P::Unknown);
        let disabled = read(P::Private, R::Disabled, 14, 22);
        assert_eq!(disabled.reconcile(narrow).r, R::Disabled);
        assert_eq!(narrow.reconcile(disabled).r, R::Disabled);
        let equal = read(P::Private, R::Private, 15, 25);
        assert_eq!(read(P::Private, R::Enabled, 14, 22).reconcile(equal), equal);
        assert_eq!(
            read(P::Public, R::Private, 25, 30).reconcile(equal).v,
            P::Private
        );
    }

    #[test]
    fn overlapping_reads_respect_both_audiences_in_either_order() {
        use crate::http::ReplayTransport;
        use ProjVis as P;
        use RepoAccess as R;
        let host = GitLabHost::new(
            HostId::new("gitlab").unwrap(),
            Arc::new(ReplayTransport::new("https://gitlab.invalid")),
            BTreeMap::new(),
            GitLabConfig::default(),
        )
        .unwrap();
        // Independent policy table: Guest reach and non-member reach.
        let cells = [
            ((P::Private, R::Enabled), (0, 0)),
            ((P::Internal, R::Private), (1, 0)),
            ((P::Public, R::Private), (2, 0)),
            ((P::Internal, R::Enabled), (1, 1)),
            ((P::Public, R::Enabled), (2, 2)),
        ];
        let mut id = 0;
        for (a, (ag, ap)) in cells {
            for (b, (bg, bp)) in cells {
                let expected = if ag <= bg && ap <= bp {
                    a
                } else if bg <= ag && bp <= ap {
                    b
                } else {
                    (P::Unknown, R::Unknown)
                };
                // Reverse both completion and start order independently.
                for (first_start, second_start) in [(10, 20), (20, 10)] {
                    id += 1;
                    host.note_vis(id, a.0, a.1, started(first_start));
                    host.note_vis(id, b.0, b.1, started(second_start));
                    let kept = host.seen_read(id).unwrap();
                    assert_eq!((kept.v, kept.r), expected, "{a:?}, {b:?}");
                }
            }
        }
        // An overlapping permissive third answer cannot resolve an ambiguity.
        id += 1;
        for (v, r) in [
            (P::Internal, R::Enabled),
            (P::Public, R::Private),
            (P::Public, R::Enabled),
        ] {
            host.note_vis(id, v, r, started(10));
        }
        let kept = host.seen_read(id).unwrap();
        assert_eq!((kept.v, kept.r), (P::Unknown, R::Unknown));
    }

    #[test]
    fn trait_snapshot_respects_the_retained_visibility() {
        use crate::http::{Method, ReplayKey, ReplayTransport};
        use std::os::unix::fs::PermissionsExt;
        use std::task::{Context, Poll, Waker};

        let dir = tempfile::tempdir().unwrap();
        let token = dir.path().join("fixture");
        std::fs::write(&token, "fixture").unwrap();
        std::fs::set_permissions(&token, std::fs::Permissions::from_mode(0o600)).unwrap();
        let id = Identity {
            id: IdentityId("sync".into()),
            host: HostId::new("gitlab").unwrap(),
        };
        let mut transport = ReplayTransport::new("https://gitlab.invalid");
        for (path, body) in [
            (
                "/api/v4/projects/1",
                serde_json::json!({"id": 1, "visibility": "public", "repository_access_level": "enabled"}),
            ),
            (
                "/api/v4/projects/1/members/all?per_page=100&page=1",
                serde_json::json!([]),
            ),
        ] {
            transport.add(
                ReplayKey {
                    method: Method::Get,
                    path_and_query: path.into(),
                    sudo: None,
                },
                Response {
                    status: 200,
                    headers: vec![],
                    body: serde_json::to_vec(&body).unwrap(),
                },
            );
        }
        let host = GitLabHost::new(
            id.host.clone(),
            Arc::new(transport),
            BTreeMap::from([(
                id.id.clone(),
                GitLabIdentity {
                    secret: SecretRef::File(token),
                    kind: CredKind::Pat,
                    scopes: vec!["read_api".into()],
                },
            )]),
            GitLabConfig::default(),
        )
        .unwrap();
        *host.version.lock().unwrap() = Some((Instant::now(), Some((19, 6, 0))));
        // Model a narrower inventory result whose observation overlaps the sweep.
        host.seen_vis.lock().unwrap().insert(
            1,
            VisRead {
                v: ProjVis::Public,
                r: RepoAccess::Private,
                start: UnixMillis(1),
                end: UnixMillis(i64::MAX),
                start_seq: 0,
                end_seq: u64::MAX,
            },
        );
        let repo = HostRepoId::new("1").unwrap();
        let mut result = host.sync_perms_repo(&id, &repo);
        let Poll::Ready(snap) = result
            .as_mut()
            .poll(&mut Context::from_waker(Waker::noop()))
        else {
            panic!("the replay is synchronous");
        };
        let snap = snap.unwrap();
        assert!(snap.grants.is_empty() && !snap.complete);
        assert_eq!(
            snap.lossy,
            [crate::model::LossReason::Other(
                loss::NARROWER_READ_OVERLAPPED.into()
            )]
        );
    }

    #[test]
    fn inventory_uses_the_same_retained_visibility_as_the_permission_round() {
        let host = GitLabHost::new(
            HostId::new("gitlab").unwrap(),
            Arc::new(crate::http::ReplayTransport::new("https://gitlab.invalid")),
            BTreeMap::new(),
            GitLabConfig::default(),
        )
        .unwrap();
        host.note_vis(1, ProjVis::Public, RepoAccess::Private, started(10));
        let project: WProject = serde_json::from_value(serde_json::json!({
            "id": 1, "path_with_namespace": "test/repo",
            "visibility": "internal", "repository_access_level": "enabled"
        }))
        .unwrap();
        let meta = host.meta(&project, started(11)).unwrap();
        assert_eq!(meta.visibility, crate::model::Visibility::Private);
        assert_eq!(meta.guest_audience, GuestAudience::None);
        assert_eq!(host.seen_read(1).unwrap().v, ProjVis::Unknown);
    }

    #[test]
    fn an_unresolved_overlap_lasts_until_a_disjoint_read() {
        use crate::http::ReplayTransport;
        use ProjVis as P;
        use RepoAccess as R;
        let host = GitLabHost::new(
            HostId::new("gitlab").unwrap(),
            Arc::new(ReplayTransport::new("https://gitlab.invalid")),
            BTreeMap::new(),
            GitLabConfig::default(),
        )
        .unwrap();
        // The later-starting read is already in hand. The longer read then
        // finishes with an incomparable answer, and a third started inside it.
        host.seen_vis.lock().unwrap().insert(
            1,
            VisRead {
                v: P::Internal,
                r: R::Enabled,
                start: UnixMillis(10),
                end: UnixMillis(20),
                start_seq: 10,
                end_seq: 20,
            },
        );
        let (long, _) = host.note_vis(1, P::Public, R::Private, started(5));
        assert!(long.end_seq > 21);
        let (third, _) = host.note_vis(1, P::Public, R::Enabled, started(21));
        let kept = host.seen_read(1).unwrap();
        assert_eq!((kept.v, kept.r), (P::Unknown, R::Unknown));
        let (fresh, _) = host.note_vis(1, P::Public, R::Enabled, ReadStart::now());
        assert!(fresh.start_seq > third.end_seq);
        assert_eq!(host.seen_read(1), Some(fresh));
    }

    /// A read that starts after another was answered replaces it even in
    /// the same wall-clock millisecond: a project disabled and re-enabled
    /// between two back-to-back reads comes back enabled.
    #[test]
    fn a_read_started_after_another_was_answered_replaces_it_in_the_same_millisecond() {
        use ProjVis as P;
        use RepoAccess as R;
        let host = GitLabHost::new(
            HostId::new("gitlab").unwrap(),
            Arc::new(crate::http::ReplayTransport::new("https://gitlab.invalid")),
            BTreeMap::new(),
            GitLabConfig::default(),
        )
        .unwrap();
        // Both reads start in the same wall-clock millisecond, one after
        // the other was answered.
        let at = UnixMillis::now();
        host.note_vis(
            1,
            P::Private,
            R::Disabled,
            ReadStart {
                at,
                seq: read_seq(),
            },
        );
        let (second, kept) = host.note_vis(
            1,
            P::Private,
            R::Enabled,
            ReadStart {
                at,
                seq: read_seq(),
            },
        );
        assert_eq!(kept, second);
        assert_eq!(host.seen_read(1).unwrap().r, R::Enabled);
    }

    /// R37 review MEDIUM-1: (a) a permission read taken before the listing
    /// but dated later on the wall clock (the clock stepped back since)
    /// loses to the listing by read order, so an older, wider read never
    /// widens inventory. (b) A wider read that really started after the
    /// listing's answer was in hand is newer evidence, already recorded in
    /// the store by the sweep (`Store::narrow_on_read`): inventory follows
    /// it rather than writing the older row back over it.
    #[test]
    fn inventory_follows_only_a_read_newer_in_read_order() {
        use crate::model::Visibility;
        use ProjVis as P;
        use RepoAccess as R;
        let host = GitLabHost::new(
            HostId::new("gitlab").unwrap(),
            Arc::new(crate::http::ReplayTransport::new("https://gitlab.invalid")),
            BTreeMap::new(),
            GitLabConfig::default(),
        )
        .unwrap();
        let private = |id: i64| -> WProject {
            serde_json::from_value(serde_json::json!({
                "id": id, "path_with_namespace": format!("test/repo{id}"),
                "visibility": "private", "repository_access_level": "enabled"
            }))
            .unwrap()
        };
        let future = UnixMillis(UnixMillis::now().0 + 60_000);
        let wide = |start_seq, end_seq| VisRead {
            v: P::Public,
            r: R::Enabled,
            start: future,
            end: UnixMillis(future.0 + 1),
            start_seq,
            end_seq,
        };
        // (a) Older by read order, later by the wall clock.
        host.seen_vis
            .lock()
            .unwrap()
            .insert(1, wide(read_seq(), read_seq()));
        let meta = host.meta(&private(1), ReadStart::now()).unwrap();
        assert_eq!(
            (meta.visibility, meta.guest_audience),
            (Visibility::Private, GuestAudience::None)
        );
        assert_eq!(host.seen_read(1).unwrap().v, P::Private);
        // (b) Later by read order than the listing's answer.
        host.seen_vis
            .lock()
            .unwrap()
            .insert(2, wide(u64::MAX / 2, u64::MAX / 2 + 1));
        let meta = host.meta(&private(2), ReadStart::now()).unwrap();
        assert_eq!(
            (meta.visibility, meta.guest_audience),
            (Visibility::Public, GuestAudience::Any)
        );
        assert_eq!(host.seen_read(2).unwrap().v, P::Public);
    }

    /// Records a read-order value while a project request is in flight.
    #[derive(Debug)]
    struct SeqProbe {
        inner: crate::http::ReplayTransport,
        seen: Mutex<Vec<(String, u64)>>,
    }

    impl Transport for SeqProbe {
        fn origin(&self) -> &str {
            self.inner.origin()
        }
        fn send<'a>(&'a self, req: Request) -> BoxFut<'a, Result<Response, TransportError>> {
            if req.path_and_query.starts_with("/api/v4/projects") {
                self.seen
                    .lock()
                    .unwrap()
                    .push((req.path_and_query.clone(), read_seq()));
            }
            self.inner.send(req)
        }
    }

    /// gitlab-vis-seq review LOW 1: the listing and the permission sweep
    /// take a read's start before its request and its end after the
    /// answer, so a read that overlapped another never looks disjoint.
    #[test]
    fn each_read_brackets_its_request_in_read_order() {
        use crate::http::{Method, ReplayKey, ReplayTransport};
        use std::os::unix::fs::PermissionsExt;
        use std::task::{Context, Poll, Waker};

        let dir = tempfile::tempdir().unwrap();
        let token = dir.path().join("fixture");
        std::fs::write(&token, "fixture").unwrap();
        std::fs::set_permissions(&token, std::fs::Permissions::from_mode(0o600)).unwrap();
        let id = Identity {
            id: IdentityId("sync".into()),
            host: HostId::new("gitlab").unwrap(),
        };
        let listing = format!(
            "/api/v4/projects?pagination=keyset&order_by=id&sort=asc&per_page={}&id_after=1",
            GitLabConfig::default().page_size
        );
        let mut inner = ReplayTransport::new("https://gitlab.invalid");
        for (path, body) in [
            (
                listing.as_str(),
                serde_json::json!([{"id": 2, "path_with_namespace": "test/listed",
                    "visibility": "private", "repository_access_level": "enabled"}]),
            ),
            (
                "/api/v4/projects/3",
                serde_json::json!({"id": 3, "visibility": "private", "repository_access_level": "enabled"}),
            ),
            (
                "/api/v4/projects/3/members/all?per_page=100&page=1",
                serde_json::json!([]),
            ),
        ] {
            inner.add(
                ReplayKey {
                    method: Method::Get,
                    path_and_query: path.into(),
                    sudo: None,
                },
                Response {
                    status: 200,
                    headers: vec![],
                    body: serde_json::to_vec(&body).unwrap(),
                },
            );
        }
        let probe = Arc::new(SeqProbe {
            inner,
            seen: Mutex::new(vec![]),
        });
        let host = GitLabHost::new(
            id.host.clone(),
            probe.clone(),
            BTreeMap::from([(
                id.id.clone(),
                GitLabIdentity {
                    secret: SecretRef::File(token),
                    kind: CredKind::Pat,
                    scopes: vec!["read_api".into()],
                },
            )]),
            GitLabConfig::default(),
        )
        .unwrap();
        *host.version.lock().unwrap() = Some((Instant::now(), Some((19, 6, 0))));
        let mut cx = Context::from_waker(Waker::noop());
        // A later page skips the admin self-check: only the listing is sent.
        let page = host.list_repos(&id, Some(PageToken("1:2".into())));
        let Poll::Ready(page) = std::pin::pin!(page).poll(&mut cx) else {
            panic!("the replay is synchronous");
        };
        assert_eq!(page.unwrap().items.len(), 1);
        let repo = HostRepoId::new("3").unwrap();
        let sweep = host.sync_perms_repo_observed(&id, &repo);
        let Poll::Ready(sweep) = std::pin::pin!(sweep).poll(&mut cx) else {
            panic!("the replay is synchronous");
        };
        sweep.unwrap();
        assert!(
            probe.inner.misses().is_empty(),
            "{:?}",
            probe.inner.misses()
        );
        let seen = probe.seen.lock().unwrap().clone();
        for (project, path) in [(2, listing.as_str()), (3, "/api/v4/projects/3")] {
            let &(_, mid) = seen.iter().find(|(p, _)| p == path).unwrap();
            let read = host.seen_read(project).unwrap();
            assert!(
                read.start_seq < mid && mid < read.end_seq,
                "{path}: {read:?}, request at {mid}"
            );
        }
    }

    #[test]
    fn thresholds_follow_the_version() {
        assert_eq!(threshold(Some((18, 6, 9))), (20, true));
        assert_eq!(threshold(Some((18, 7, 0))), (15, true));
        assert_eq!(threshold(Some((19, 6, 2))), (15, true));
        assert_eq!(threshold(Some((17, 4, 0))), (20, true));
        assert_eq!(threshold(Some((17, 3, 9))), (20, false));
        assert_eq!(threshold(None), (20, false));
    }

    #[test]
    fn keyset_guard() {
        assert!(check_keyset(&[1, 2, 3], None, 3, "x").is_ok());
        assert!(check_keyset(&[4, 9], Some(3), 3, "x").is_ok());
        assert!(check_keyset(&[], Some(3), 3, "x").is_ok());
        for (ids, after) in [
            (&[1, 2, 3, 4][..], None),
            (&[2, 2][..], None),
            (&[3, 2][..], None),
            (&[3][..], Some(3)),
            (&[0][..], None),
            (&[-1][..], None),
        ] {
            assert!(check_keyset(ids, after, 3, "x").is_err(), "{ids:?}");
        }
    }
}
