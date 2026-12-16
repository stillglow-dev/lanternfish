//! The Bitbucket Cloud adapter (design §21; research R§1.6).
//!
//! Credentials, the paged client with the rate-limit model, inventory
//! (workspaces, repos, PRs; refs come from `ls-remote`, never REST, §21.7),
//! lifecycle tracking the store cannot see, and error classification live
//! here; repo-centric and user-centric permissions in `perms`, webhooks in
//! `hooks`. Group subjects are never emitted: the permission endpoints are
//! effective (group access included, §21.4).
//!
//! - **Transport**: REST under `{api_base}/2.0/…` through the [`Transport`]
//!   seam, `Authorization: Bearer` only. Basic is never sent to REST, so an
//!   app password (which needs a username) cannot be used by construction
//!   (§21.2).
//! - **Workspaces are configured, never discovered** (§21.1). Each slug is
//!   resolved once to its uuid and pinned; a later answer with another uuid
//!   is `Protocol` (a recreated workspace must be re-registered).
//! - **Paths use uuids** (`/2.0/repositories/%7Bws%7D/%7Brepo%7D`), so a
//!   rename never breaks a call and a slug from a body never reaches a path.
//! - **Paging guard** (§21.1): the body's `next` link is never followed. It
//!   only says that a next page exists, and it must name the configured
//!   origin, the same path and query, and `page + 1`; the adapter then
//!   builds page `n + 1` itself. The echoed `page` must match, `pagelen`
//!   may not exceed 100, a non-last page may not be empty, and a `size`
//!   that changes between pages or disagrees with the rows counted fails
//!   the listing as `Transient` (offset paging shifted under a concurrent
//!   create or delete). Those checks miss an equal add and remove (one row
//!   gone before the cursor, one new after it: `size` and the count still
//!   agree, and a row is skipped), so after each page `n + 1` the adapter
//!   reads page `n` again and requires the same rows in the same order
//!   (their identities, not their content: an edit in place shifts
//!   nothing) and the same `size` (R111, audit A6); any difference fails
//!   the listing as `Transient`. A gated listing asks the gate for that
//!   read too. Rows tied on the sort key (every reader row of one repo in
//!   the sweep; the per-repo sync sends no sort) may be ordered
//!   differently for two page requests with nothing changed, so a page
//!   can repeat a row of an earlier one and another is never returned.
//!   Once the rows counted equal `size`, a repeat means a missing row, so
//!   any repeated row identity fails the listing as `Transient` too (R111
//!   review M1). Not caught: a change made after page `n` was read and
//!   undone before it is read again. Every anomaly these checks see fails
//!   the listing; none of them yields a shorter list.
//! - **Identities** (§21.2): `perms`, `inventory` (defaults to `perms`),
//!   `hooks` and delegated `user` roles, each with its own budget; two roles
//!   on one credential share one bucket.
//! - **Lifecycle**: the store derives discovery, renames and visibility
//!   flips from [`RepoMeta`]; project and workspace moves are not fields of
//!   it, so the adapter tracks them and hands them out through
//!   [`BbcHost::take_moves`].

mod hooks;
mod lookup;
mod perms;
pub mod wire;

pub use hooks::{HOOK_SIGNATURE_HEADER, REPO_HOOK_EVENTS, WORKSPACE_HOOK_EVENTS, verifier};
pub use perms::{RepoGrants, WorkspaceSweep, deny_evidence, loss};

use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde::de::DeserializeOwned;

use crate::caps::{HostCaps, HostKind, Transport as GitTransport};
use crate::cost::{Bucket, BucketKind, Budget, Cost, LimitSource};
use crate::cred::{CredKind, CredentialRecord, CredentialReport, IdentityRole, Secret, SecretRef};
use crate::error::{
    BucketId, Classified, ErrorClass, HostError, Observation, RequestContext, ResourceRef,
};
use crate::gitx::GitCred;
use crate::host::{
    BoxFut, CodeHost, Delivery, GitRemote, GroupSnapshot, Hint, Identity, Op, Page, PageToken,
    PrMeta, ReceiverTarget, RefAccess, SubHealth, SubScope, Subscription, ThrottleSignals,
    UserCredHandle, Watermark,
};
use crate::hosts::bbdc::wire::base64;
use crate::hosts::gitea::wire::parse_rfc3339;
use crate::http::{HeaderValue, Request, Response, Transport, TransportError, origin_of};
use crate::model::{
    HostAccount, HostGroup, HostId, HostRepoId, IdentityId, PermSnapshot, RepoEvent, RepoKey,
    RepoMeta, UnixMillis, Visibility, valid_ref_name,
};
use wire::{
    MAX_PAGELEN, Paged, WPermRow, WPull, WRepo, WUser, WWorkspace, WWorkspaceAccess, decode,
    encode, error_text, mentions_app_password, norm_uuid, retirement_code, split_url, valid_slug,
};

/// REST bucket kind (`rest:<identity>`): listings, PRs, whoami, permissions.
pub const REST: &str = "rest";
/// Git-over-HTTPS bucket kind (`git:<identity>`), 60000/h [BC9].
pub const GIT: &str = "git";
/// Webhook-management bucket kind (`hooks-mgmt:<identity>`), 1000/h [BC9].
pub const HOOKS_MGMT: &str = "hooks-mgmt";
/// Host-wide git concurrency bucket.
pub const GIT_CONCURRENCY: &str = "git-concurrency";
/// Delegated-user REST bucket (slice 2 replaces it with per-user buckets).
pub const USER_REST: &str = "user-rest";

/// Client-side metering target: 80 % of the documented hourly limit, since
/// 429s carry no documented `Retry-After` (§21.7).
pub const TARGET: f64 = 0.8;
/// The documented unscaled `/2.0/repositories/*` limit per hour [BC9].
pub const REST_PER_HOUR: f64 = 1000.0;
/// The scaled limit some access-token identities get [BC9].
pub const SCALED_REST_PER_HOUR: f64 = 10_000.0;
/// Git operations per hour [BC9].
pub const GIT_PER_HOUR: f64 = 60_000.0;
/// Webhook list/add/remove calls per hour [BC9].
pub const HOOKS_PER_HOUR: f64 = 1000.0;
/// A delegated user's share of their own hourly allowance (5 % [T], §21.5).
pub const USER_REST_PER_HOUR: f64 = 50.0;
/// Concurrent git operations (ls-remote, fetch) per host **[T]**.
pub const GIT_CONCURRENCY_SLOTS: u32 = 4;

/// Git username for API tokens over HTTPS [BCX3].
pub const API_TOKEN_GIT_USER: &str = "x-bitbucket-api-token-auth";
/// Git username for access tokens and OAuth tokens [BCX3], [BC27].
pub const TOKEN_GIT_USER: &str = "x-token-auth";

/// The one message for every app-password path (§21.2).
pub const APP_PASSWORD_REMOVED: &str = "Bitbucket Cloud app passwords were removed (2026-06-09 / 2026-07-28); create an API token or an access token";

/// The OAuth scope a delegated user token needs (§21.2).
pub const USER_SCOPE: &str = "repository";

/// What an identity is used for (§21.2). Adapter-local: the store's
/// [`IdentityRole`] only knows sync vs user.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum BbcRole {
    /// Workspace-admin API token for repo-centric permissions.
    Perms,
    /// Listings, PRs and git (defaults to the `perms` identity).
    Inventory,
    /// Webhook management (owner for workspace hooks).
    Hooks,
    /// A user's own delegated OAuth token.
    User,
}

/// OAuth 2.0 grant a token came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OAuthGrant {
    AuthorizationCode,
    /// Refused: no refresh token, so sync would silently stop after 2 h.
    Implicit,
    /// Refused: whose identity it acts as is not documented.
    ClientCredentials,
}

/// The credential behind an identity. App passwords are not representable
/// (REST is Bearer only, §21.2).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BbcCred {
    /// An Atlassian API token (Bearer since 2026-08-18 [BCX2]).
    ApiToken,
    /// A repository, project or workspace access token [BC17].
    AccessToken,
    OAuth(OAuthGrant),
}

impl BbcCred {
    fn kind(self) -> CredKind {
        match self {
            Self::ApiToken => CredKind::ApiToken,
            // Repo, project and workspace tokens: the existing kind for
            // container-scoped tokens (no new `CredKind` variant needed).
            Self::AccessToken => CredKind::GroupOrProjectToken,
            Self::OAuth(_) => CredKind::OAuth,
        }
    }
}

/// A credential the adapter may act with.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BbcIdentity {
    pub secret: SecretRef,
    pub cred: BbcCred,
    pub roles: BTreeSet<BbcRole>,
    /// The Bitbucket account uuid the token must belong to, when known.
    pub account_uuid: Option<String>,
}

/// Adapter configuration.
#[derive(Debug, Clone)]
pub struct BbcConfig {
    /// Workspace slugs to index (never discovered, §21.1).
    pub workspaces: Vec<String>,
    /// Uuids the operator pinned (slug → uuid, `[host.bbc]
    /// workspace_uuids`). Stored pins are given later
    /// ([`BbcHost::pin_workspace`]); a configured pin wins over a stored one.
    pub pinned: BTreeMap<String, String>,
    /// The git origin (`https://bitbucket.org`); clone URLs are built on it.
    pub git_base: String,
    /// Repo page size (≤ 100 [BCX1]).
    pub page_len: u32,
    /// PR page size (≤ 50, the swagger's documented PR maximum is unknown;
    /// 50 is the conservative choice).
    pub pr_page_len: u32,
    /// Pages per listing before it fails (never truncates).
    pub max_pages: u32,
    /// The REST limit per hour of the inventory identity when it is an
    /// access token on a workspace that qualifies for scaled limits
    /// (≤ 10000 [BC9]); other identities always get 1000.
    pub scaled_rest_per_hour: Option<f64>,
    /// The REST limit per hour metered for the perms identity (its
    /// permission endpoints and sweeps). Default [`REST_PER_HOUR`]: an
    /// inference, since the vendor states 1000/h for `/2.0/repositories/*`
    /// and nothing for `/2.0/workspaces/*/permissions` [BC9]. 1..=10000.
    /// Header-learned limits still lower it (§21.7). When the perms
    /// identity is also the inventory identity, their one bucket takes at
    /// most [`REST_PER_HOUR`] (R87).
    pub perms_rest_per_hour: Option<f64>,
    /// REST calls per hour the adapter allows itself on one delegated
    /// user's token (§21.5: 5 % [T] of the user's own 1000/h, which their
    /// IDE and CI share). Enforced in the adapter: over the cap a user
    /// call fails as `Throttled` for that user only.
    pub user_calls_per_hour: u32,
    /// Whether a complete user listing that omits a repo the repo-scope
    /// snapshot grants that user is deny evidence (§21.5). Stand question
    /// B3 is open; turn off if the unfiltered listing proves narrower than
    /// the effective endpoint.
    pub user_listing_denies: bool,
    /// Subscribe to the PR events (a policy uses `open_pr_sources`).
    pub pr_events: bool,
}

impl Default for BbcConfig {
    fn default() -> Self {
        Self {
            workspaces: Vec::new(),
            pinned: BTreeMap::new(),
            git_base: "https://bitbucket.org".into(),
            page_len: MAX_PAGELEN,
            pr_page_len: 50,
            max_pages: 2000,
            scaled_rest_per_hour: None,
            perms_rest_per_hour: None,
            user_calls_per_hour: USER_REST_PER_HOUR as u32,
            user_listing_denies: true,
            pr_events: false,
        }
    }
}

/// R112 (audit A9): the first wait after a 429. Bitbucket Cloud sends no
/// `Retry-After` and (on Free) no rate-limit headers, so the reset time is
/// unknown; the adapter backs off on its own, per bucket.
pub const BACKOFF_START: Duration = Duration::from_secs(60);
/// The backoff doubles up to this [T] (§21.7).
pub const BACKOFF_MAX: Duration = Duration::from_secs(15 * 60);

/// A rate-limit fact from response headers (§21.7). The daemon applies
/// them with [`apply_limit_signals`].
#[derive(Debug, Clone, PartialEq)]
pub struct LimitSignal {
    pub bucket: BucketId,
    /// `X-RateLimit-Limit`, as sent (calls per hour).
    pub limit: Option<f64>,
    /// `X-RateLimit-NearLimit: true`.
    pub near_limit: bool,
}

/// The detail every listing-shift failure carries (module docs: a page
/// read again differs, or a row is listed twice). R115 (review M1): mode R
/// counts only these as a failed attempt at the repo (N1); every other
/// `Transient` (a 5xx, a network failure) is a host fault.
pub(crate) const SHIFTED: &str = "listing changed between pages";
/// See [`SHIFTED`]: a row listed twice in one listing.
pub(crate) const REPEATED: &str = "listed twice";
/// The suffix of every listing-shift detail.
pub(crate) const RETRY: &str = "; retry";

/// True for a listing-shift failure (R111's boundary re-read refused the
/// listing, or a row was listed twice), and for nothing else: a 5xx, a
/// network failure and an unresolved workspace are `Transient` too, and
/// are not shifts (R115 review M1).
pub fn is_listing_shift(e: &HostError) -> bool {
    matches!(e, HostError::Transient { detail }
        if detail.ends_with(RETRY) && (detail.contains(SHIFTED) || detail.contains(REPEATED)))
}

/// Apply header-learned limits to a budget: each can only *lower* the
/// effective limit (the 80 % target applies to the learned value too).
pub fn apply_limit_signals(budget: &mut Budget, signals: &[LimitSignal]) {
    for s in signals {
        if let Some(l) = s.limit {
            budget.learn_limit(&s.bucket, l * TARGET);
        }
        // TODO(bbc-daemon): `near_limit` should scale the tier shares down
        // as if 80 % were used (§21.7); `Budget` has no such knob yet.
    }
}

/// A move the store cannot derive from [`RepoMeta`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MoveKind {
    /// Another project in the same workspace: project grants differ, so a
    /// repo-scope permission resync is due (§21.3).
    Project,
    /// Another configured workspace: `reset_repo_perms` (pending until the
    /// new workspace's snapshot, §21.3).
    Workspace,
}

/// A lifecycle transition the adapter saw.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BbcMove {
    pub kind: MoveKind,
    /// Always [`RepoEvent::Transferred`].
    pub event: RepoEvent,
}

/// What the adapter remembers per repo uuid.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Rec {
    /// Index into [`BbcConfig::workspaces`].
    ws: usize,
    slug: String,
    /// `None` when unknown (seeded by [`BbcHost::remember`]); `Some(None)`
    /// for a repo without a project.
    project: Option<Option<String>>,
    /// `is_private` of the last listing row; `None` when seeded by
    /// [`BbcHost::remember`] (no `Anonymous` decision is made from it).
    private: Option<bool>,
    /// When that row was read: a snapshot that grants `Anonymous` from it
    /// is dated no later than this (§21.4), so a privacy flip observed
    /// afterwards makes it stale instead of restoring the old readers.
    seen_at: Option<UnixMillis>,
}

/// Which bucket a call is charged to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Kind {
    Rest,
    Hooks,
}

#[derive(Debug, Clone, Copy)]
struct Flags {
    kind: Kind,
    perm_endpoint: bool,
}

const PLAIN: Flags = Flags {
    kind: Kind::Rest,
    perm_endpoint: false,
};
const PERM: Flags = Flags {
    kind: Kind::Rest,
    perm_endpoint: true,
};
const HOOKS: Flags = Flags {
    kind: Kind::Hooks,
    perm_endpoint: false,
};

/// Position in a paged listing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Cursor {
    page: u64,
    first_size: Option<u64>,
    count: u64,
}

impl Cursor {
    const START: Cursor = Cursor {
        page: 1,
        first_size: None,
        count: 0,
    };
}

/// R110 (audit A3): a workspace whose listing failed on its own
/// ([`BbcHost::take_listing_skip`]): its slug, and the token of the next
/// workspace's first page (`None`: it was the last one).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SkippedWorkspace {
    pub workspace: String,
    pub next: Option<PageToken>,
}

/// A Bitbucket Cloud host.
#[derive(Debug)]
pub struct BbcHost {
    id: HostId,
    caps: HostCaps,
    transport: Arc<dyn Transport>,
    git_base: String,
    identities: BTreeMap<IdentityId, BbcIdentity>,
    cfg: BbcConfig,
    perms: Option<IdentityId>,
    inventory: IdentityId,
    hooks: Option<IdentityId>,
    /// Identity → the identity whose buckets it charges (same secret,
    /// §21.2). Fixed at construction: the `git` and `hooks-mgmt` buckets
    /// follow it, and the live budget defines only those.
    owner: BTreeMap<IdentityId, IdentityId>,
    /// The same for the `rest` bucket only: the same secret at
    /// construction, and the same Bitbucket account once a credential
    /// check has read it (R96, [`Self::note_account`]), since only the
    /// REST allowance is per account.
    rest_owner: Mutex<BTreeMap<IdentityId, IdentityId>>,
    /// The account uuid each API-token identity's last `/2.0/user` named.
    accounts: Mutex<BTreeMap<IdentityId, String>>,
    ws_uuids: Mutex<Vec<Option<String>>>,
    /// Workspaces whose pin was refused (R61 follow-up review g1): never
    /// resolved by name, every read of them fails closed.
    ws_refused: Mutex<Vec<bool>>,
    recs: Mutex<BTreeMap<String, Rec>>,
    /// Rows of the inventory listing in progress (repeat detection).
    listing: Mutex<BTreeMap<String, WRepo>>,
    moves: Mutex<Vec<BbcMove>>,
    /// Repos whose moves were applied but whose per-repo permission sync
    /// has not run yet (handed from the move step to the permission round).
    retarget: Mutex<BTreeSet<RepoKey>>,
    throttle: ThrottleSignals,
    /// R112 (A9): the next backoff after a 429, per bucket and endpoint
    /// class (permission endpoints apart from the rest, review L6: with
    /// one token they share a bucket, and the permission endpoint may have
    /// its own limit). Absent: the class's last answer on the bucket was
    /// not a 429, so [`BACKOFF_START`].
    backoff: Mutex<BTreeMap<(BucketId, bool), Duration>>,
    /// R112 (A7): REST calls sent per bucket.
    sent: Mutex<BTreeMap<BucketId, u64>>,
    limits: Mutex<Vec<LimitSignal>>,
    /// Per delegated user: the times of their calls in the last hour.
    user_calls: Mutex<BTreeMap<IdentityId, std::collections::VecDeque<i64>>>,
    /// Repo uuids a permission or user listing named that the inventory
    /// does not know (discovery hints, never grants).
    discovered: Mutex<BTreeSet<String>>,
    /// R119: the `size` the last sweep's first page carried, per
    /// workspace, kept whether or not the sweep went on to finish.
    sweep_sizes: Mutex<BTreeMap<usize, u64>>,
    /// R119: the calls of the listing in progress, and of the last one
    /// that completed.
    listing_calls: Mutex<(u64, Option<u64>)>,
    /// R110 (audit A3): the workspace whose listing page just failed with
    /// an error that concerns it alone (set by the failing call, cleared by
    /// the next one).
    listing_skip: Mutex<Option<usize>>,
    /// A workspace was skipped in the listing under way: it is partial and
    /// records no calls (R110 review LOW-2).
    listing_partial: Mutex<bool>,
    /// Webhook delivery bookkeeping (diagnostics only, §21.6).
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

/// Problems with one identity's role/credential combination (§21.2).
fn role_problems(i: &BbcIdentity) -> Vec<String> {
    let mut out = Vec::new();
    if let BbcCred::OAuth(g @ (OAuthGrant::Implicit | OAuthGrant::ClientCredentials)) = i.cred {
        out.push(format!(
            "OAuth {g:?} grant refused: only authorization-code tokens (with a refresh token) are accepted"
        ));
    }
    if i.roles.is_empty() {
        out.push("identity has no role".into());
    }
    if i.roles.contains(&BbcRole::User) && i.roles.len() > 1 {
        out.push("a delegated user token cannot hold a sync role".into());
    }
    for r in &i.roles {
        let ok = match r {
            BbcRole::Perms | BbcRole::Hooks => i.cred == BbcCred::ApiToken,
            BbcRole::Inventory => matches!(i.cred, BbcCred::ApiToken | BbcCred::AccessToken),
            BbcRole::User => i.cred == BbcCred::OAuth(OAuthGrant::AuthorizationCode),
        };
        if !ok {
            let why = match r {
                BbcRole::Perms => {
                    "the permission endpoints accept only API tokens and Forge OAuth [BC6]"
                }
                BbcRole::Hooks => "workspace hooks need an owner's API token [BC6]",
                BbcRole::Inventory => "inventory needs an API token or an access token",
                BbcRole::User => {
                    "user-centric sync needs the user's authorization-code OAuth token"
                }
            };
            out.push(format!("{:?} cannot hold the {r:?} role: {why}", i.cred));
        }
    }
    if let Some(u) = &i.account_uuid
        && norm_uuid(u).is_none()
    {
        out.push("account_uuid is not a Bitbucket uuid".into());
    }
    out
}

/// The single identity holding `role`, if any; two is a config error.
fn holder(
    ids: &BTreeMap<IdentityId, BbcIdentity>,
    role: BbcRole,
) -> Result<Option<IdentityId>, HostError> {
    let mut it = ids.iter().filter(|(_, i)| i.roles.contains(&role));
    let first = it.next().map(|(k, _)| k.clone());
    if it.next().is_some() {
        return Err(protocol(format!("more than one identity holds {role:?}")));
    }
    Ok(first)
}

impl BbcHost {
    pub fn new(
        id: HostId,
        transport: Arc<dyn Transport>,
        identities: BTreeMap<IdentityId, BbcIdentity>,
        cfg: BbcConfig,
    ) -> Result<Self, HostError> {
        if origin_of(transport.origin()).as_deref() != Some(transport.origin()) {
            return Err(protocol("api_base must be a bare http(s) origin"));
        }
        let git_base = cfg.git_base.trim_end_matches('/').to_string();
        if origin_of(&git_base).as_deref() != Some(git_base.as_str()) {
            return Err(protocol("git_base must be a bare http(s) origin"));
        }
        if cfg.page_len == 0
            || cfg.page_len > MAX_PAGELEN
            || cfg.pr_page_len == 0
            || cfg.pr_page_len > 50
            || cfg.max_pages == 0
            || cfg.user_calls_per_hour == 0
        {
            return Err(protocol(
                "page_len must be 1..=100, pr_page_len 1..=50, max_pages and user_calls_per_hour positive",
            ));
        }
        if let Some(l) = cfg.scaled_rest_per_hour
            && !(l.is_finite() && (REST_PER_HOUR..=SCALED_REST_PER_HOUR).contains(&l))
        {
            return Err(protocol("scaled_rest_per_hour must be 1000..=10000"));
        }
        if let Some(l) = cfg.perms_rest_per_hour
            && !(l.is_finite() && (1.0..=SCALED_REST_PER_HOUR).contains(&l))
        {
            return Err(protocol("perms_rest_per_hour must be 1..=10000"));
        }
        if cfg.workspaces.is_empty() {
            return Err(protocol("at least one workspace must be configured"));
        }
        let mut seen = BTreeSet::new();
        for w in &cfg.workspaces {
            if !valid_slug(w) || !seen.insert(w.to_ascii_lowercase()) {
                return Err(protocol(format!(
                    "workspace {w:?}: invalid or repeated slug"
                )));
            }
        }
        let mut ws_uuids = vec![None; cfg.workspaces.len()];
        for (slug, u) in &cfg.pinned {
            let i = cfg
                .workspaces
                .iter()
                .position(|w| w.eq_ignore_ascii_case(slug))
                .ok_or_else(|| protocol(format!("pinned workspace {slug:?} not configured")))?;
            let u = norm_uuid(u).ok_or_else(|| protocol(format!("pinned {slug:?}: bad uuid")))?;
            if ws_uuids.iter().flatten().any(|o| *o == u) {
                return Err(protocol("two workspaces are pinned to one uuid"));
            }
            ws_uuids[i] = Some(u);
        }
        for (iid, i) in &identities {
            if let Some(p) = role_problems(i).into_iter().next() {
                return Err(protocol(format!("identity {}: {p}", iid.0)));
            }
        }
        let perms = holder(&identities, BbcRole::Perms)?;
        let inventory = holder(&identities, BbcRole::Inventory)?
            .or_else(|| perms.clone())
            .ok_or_else(|| protocol("an inventory or perms identity is required"))?;
        let hooks = holder(&identities, BbcRole::Hooks)?;
        // Identities with the same secret share one budget (§21.2).
        let mut owner = BTreeMap::new();
        for (iid, i) in &identities {
            let first = identities
                .iter()
                .find(|(_, j)| j.secret == i.secret)
                .map(|(k, _)| k.clone())
                .unwrap_or_else(|| iid.clone());
            owner.insert(iid.clone(), first);
        }
        Ok(Self {
            id,
            caps: HostCaps::defaults(HostKind::Bbc),
            transport,
            git_base,
            identities,
            cfg,
            perms,
            inventory,
            hooks,
            rest_owner: Mutex::new(owner.clone()),
            owner,
            accounts: Mutex::new(BTreeMap::new()),
            ws_refused: Mutex::new(vec![false; ws_uuids.len()]),
            ws_uuids: Mutex::new(ws_uuids),
            recs: Mutex::new(BTreeMap::new()),
            retarget: Mutex::new(BTreeSet::new()),
            listing: Mutex::new(BTreeMap::new()),
            moves: Mutex::new(Vec::new()),
            throttle: ThrottleSignals::default(),
            backoff: Mutex::new(BTreeMap::new()),
            sent: Mutex::new(BTreeMap::new()),
            limits: Mutex::new(Vec::new()),
            user_calls: Mutex::new(BTreeMap::new()),
            discovered: Mutex::new(BTreeSet::new()),
            sweep_sizes: Mutex::new(BTreeMap::new()),
            listing_calls: Mutex::new((0, None)),
            listing_skip: Mutex::new(None),
            listing_partial: Mutex::new(false),
            deliveries: Mutex::new(hooks::DeliveryLog::default()),
        })
    }

    /// The identity to use for `role` (`Inventory` falls back to `Perms`).
    pub fn identity_for(&self, role: BbcRole) -> Option<Identity> {
        let iid = match role {
            BbcRole::Perms => self.perms.clone(),
            BbcRole::Inventory => Some(self.inventory.clone()),
            BbcRole::Hooks => self.hooks.clone(),
            BbcRole::User => None,
        }?;
        Some(Identity {
            id: iid,
            host: self.id.clone(),
        })
    }

    fn bucket(&self, kind: &str, iid: &IdentityId) -> BucketId {
        let o = if kind == REST {
            self.rest_owner
                .lock()
                .expect("owner")
                .get(iid)
                .unwrap_or(iid)
                .clone()
        } else {
            self.owner.get(iid).unwrap_or(iid).clone()
        };
        BucketId(format!("{kind}:{}", o.0))
    }

    /// Record that `iid`'s token belongs to Bitbucket account `uuid`, as
    /// `/2.0/user` answered (R96). Bitbucket counts its REST allowance per
    /// account, not per token, so two API tokens of one account with
    /// different secrets are one allowance, which the adapter metered as
    /// two. From now on every identity of that account charges one `rest`
    /// bucket: the inventory identity's when it is in the group, else a
    /// non-perms one (never the perms identity's, whose limit is
    /// configurable). Calls charged to an abandoned bucket before this are
    /// not carried over. The inventory's are the ones that can be many (the
    /// first round's listing and reconciles run before the first check,
    /// `sync.rs`), which is why its bucket is the target. Returns the roles
    /// of the *other* tokens now sharing one allowance with `iid`'s, or
    /// none when nothing changed.
    pub fn note_account(&self, iid: &IdentityId, uuid: &str) -> Vec<BbcRole> {
        let Some(uuid) = norm_uuid(uuid) else {
            return Vec::new();
        };
        let mut accounts = self.accounts.lock().expect("accounts");
        accounts.insert(iid.clone(), uuid.clone());
        let group: Vec<IdentityId> = accounts
            .iter()
            .filter(|(_, u)| **u == uuid)
            .map(|(k, _)| k.clone())
            .collect();
        drop(accounts);
        let mut owner = self.rest_owner.lock().expect("owner");
        let owners: BTreeSet<IdentityId> = group
            .iter()
            .map(|g| owner.get(g).unwrap_or(g).clone())
            .collect();
        if owners.len() < 2 {
            return Vec::new();
        }
        // The target: the inventory's owner when it is in the group (its
        // bucket already carries the first round's spend and any persisted
        // throttle, and is the documented 1000/h; R96 review M1), else an
        // owner that is not the perms identity's (the perms window may be
        // configured higher), else the first. Every target is a sync
        // identity with a `rest` bucket in `default_buckets`.
        let inventory_owner = owner.get(&self.inventory).unwrap_or(&self.inventory);
        let target = if owners.contains(inventory_owner) {
            inventory_owner.clone()
        } else {
            owners
                .iter()
                .find(|o| self.perms.as_ref() != Some(*o))
                .or(owners.first())
                .expect("two owners")
                .clone()
        };
        for o in owner.values_mut() {
            if owners.contains(o) {
                *o = target.clone();
            }
        }
        let mut roles = BTreeSet::new();
        for (k, i) in &self.identities {
            if k != iid && owner.get(k) == Some(&target) {
                roles.extend(i.roles.iter().copied());
            }
        }
        roles.into_iter().collect()
    }

    /// The REST bucket of `iid`'s token: where a credential check of that
    /// identity is charged (`validate_credential`'s calls are REST calls on
    /// the identity's own token; R87, R78 review L3 iii).
    pub fn rest_bucket(&self, iid: &IdentityId) -> BucketId {
        self.bucket(REST, iid)
    }

    /// Bucket definitions (§21.7): per owning identity a `rest` window
    /// (1000/h, or the configured scaled limit for an access-token
    /// inventory identity), `git` for the inventory identity, `hooks-mgmt`
    /// for the hooks identity, all metered at 80 %; host-wide git
    /// concurrency 4.
    pub fn default_buckets(&self) -> Vec<Bucket> {
        let hour = Duration::from_secs(3600);
        let window = |id: BucketId, per_hour: f64, source| Bucket {
            id,
            kind: BucketKind::Window {
                limit: per_hour * TARGET,
                window: hour,
            },
            source,
        };
        let mut out: BTreeMap<BucketId, Bucket> = BTreeMap::new();
        let mut add = |b: Bucket| {
            out.entry(b.id.clone()).or_insert(b);
        };
        let inv_scaled = self
            .identities
            .get(&self.inventory)
            .filter(|i| i.cred == BbcCred::AccessToken)
            .and(self.cfg.scaled_rest_per_hour);
        let inv_rest = self.bucket(REST, &self.inventory);
        let perms_rest = self.perms.as_ref().map(|p| self.bucket(REST, p));
        // The perms identity's limit, configured or the inferred default.
        let perms_window = |id: BucketId| match self.cfg.perms_rest_per_hour {
            Some(l) => window(id, l, LimitSource::Configured),
            None => window(id, REST_PER_HOUR, LimitSource::Documented),
        };
        match inv_scaled {
            Some(l) => add(window(inv_rest, l, LimitSource::Configured)),
            // One token for both roles: one bucket, the perms limit, but
            // never above the documented 1000/h for `/2.0/repositories/*`,
            // which its listings and per-poll repo reads also spend (R87,
            // R78 review L4).
            None if perms_rest.as_ref() == Some(&inv_rest) => {
                let l = self
                    .cfg
                    .perms_rest_per_hour
                    .map_or(REST_PER_HOUR, |l| l.min(REST_PER_HOUR));
                let src = if self
                    .cfg
                    .perms_rest_per_hour
                    .is_some_and(|l| l <= REST_PER_HOUR)
                {
                    LimitSource::Configured
                } else {
                    LimitSource::Documented
                };
                add(window(inv_rest, l, src))
            }
            None => add(window(inv_rest, REST_PER_HOUR, LimitSource::Documented)),
        }
        if let Some(p) = perms_rest {
            // A perms bucket another token's calls also spend (the hooks
            // token, by one secret or one account, R96) is the documented
            // 1000/h, as for the inventory token above: a raised perms
            // limit is never applied to calls it does not cover.
            let hooks_shares = self
                .hooks
                .as_ref()
                .is_some_and(|h| self.bucket(REST, h) == p);
            if hooks_shares {
                add(window(p, REST_PER_HOUR, LimitSource::Documented));
            } else {
                add(perms_window(p));
            }
        }
        add(window(
            self.bucket(GIT, &self.inventory),
            GIT_PER_HOUR,
            LimitSource::Documented,
        ));
        let hooks = self.hooks.as_ref().unwrap_or(&self.inventory);
        // A separate hooks token's own REST (its daily credential check);
        // a no-op when it shares an owner with a bucket above.
        add(window(
            self.bucket(REST, hooks),
            REST_PER_HOUR,
            LimitSource::Documented,
        ));
        add(window(
            self.bucket(HOOKS_MGMT, hooks),
            HOOKS_PER_HOUR,
            LimitSource::Documented,
        ));
        add(Bucket {
            id: BucketId(USER_REST.into()),
            kind: BucketKind::Window {
                limit: USER_REST_PER_HOUR,
                window: hour,
            },
            source: LimitSource::Configured,
        });
        add(Bucket {
            id: BucketId(GIT_CONCURRENCY.into()),
            kind: BucketKind::Concurrency {
                slots: GIT_CONCURRENCY_SLOTS,
            },
            source: LimitSource::Configured,
        });
        out.into_values().collect()
    }

    /// Header-learned limits seen since the last call.
    /// R112 (audit A7): the REST calls sent so far on `bucket`, whatever
    /// their answer. A caller that charges before a call compares this
    /// before and after it to record calls its charge did not cover.
    pub fn calls_sent(&self, bucket: &BucketId) -> u64 {
        self.sent
            .lock()
            .expect("sent")
            .get(bucket)
            .copied()
            .unwrap_or(0)
    }

    /// The wait after a 429 on `bucket` from an endpoint of class `perm`:
    /// 60 s, doubling to 15 min while that class answers nothing but 429
    /// on the bucket (§21.7, as GitHub's adapter).
    fn backoff_next(&self, bucket: &BucketId, perm: bool) -> Duration {
        let mut b = self.backoff.lock().expect("backoff");
        let k = (bucket.clone(), perm);
        let d = b.get(&k).copied().unwrap_or(BACKOFF_START);
        b.insert(k, (d * 2).min(BACKOFF_MAX));
        d
    }

    pub fn drain_limit_signals(&self) -> Vec<LimitSignal> {
        std::mem::take(&mut *self.limits.lock().expect("limits"))
    }

    /// Project and workspace moves seen since the last call (§21.3).
    pub fn take_moves(&self) -> Vec<BbcMove> {
        std::mem::take(&mut *self.moves.lock().expect("moves"))
    }

    /// Queue repos for a per-repo permission sync in the next permission
    /// round (moves applied before it).
    pub fn retarget(&self, keys: impl IntoIterator<Item = RepoKey>) {
        self.retarget.lock().expect("retarget").extend(keys);
    }

    /// The repos queued by [`BbcHost::retarget`] since the last call.
    pub fn take_retargeted(&self) -> BTreeSet<RepoKey> {
        std::mem::take(&mut *self.retarget.lock().expect("retarget"))
    }

    /// How many workspaces are configured.
    pub fn workspace_count(&self) -> usize {
        self.cfg.workspaces.len()
    }

    /// The configured slug of workspace `i` (operator config, never a
    /// host answer).
    pub fn workspace_slug(&self, i: usize) -> Option<&str> {
        self.cfg.workspaces.get(i).map(String::as_str)
    }

    /// R119: the row count the last sweep of workspace `ws` read on its
    /// first page (the listing's `size`), taken once.
    /// R119: the calls the last completed repository listing made (pages
    /// and R111 re-reads: 2P − 1 a workspace), `None` before one completes.
    /// The workspace's pin was refused: it is not read (R119 sizing
    /// skips it, review L3).
    pub fn workspace_refused(&self, i: usize) -> bool {
        self.is_refused(i)
    }

    /// The hooks token spends the perms token's REST bucket (one secret or
    /// one account, R96): its calls share the sweep's room (R119 M4).
    pub fn hooks_share_perms_bucket(&self) -> bool {
        match (&self.hooks, &self.perms) {
            (Some(h), Some(p)) => self.bucket(REST, h) == self.bucket(REST, p),
            _ => false,
        }
    }

    pub fn last_listing_calls(&self) -> Option<u64> {
        self.listing_calls.lock().expect("listing calls").1
    }

    /// R110 (audit A3): after a listing call failed, whether the failure
    /// concerns its workspace alone, so the inventory may go on with the
    /// next workspace instead of failing the whole listing. Only a
    /// transient or malformed answer for the workspace's own pages (a row
    /// naming another workspace or owner included) or a transient uuid
    /// lookup qualifies; a doubt about the workspace's identity in the
    /// uuid lookup or the pins (a refused pin, another uuid, a slug
    /// answered as another) and a throttled, refused or retired call stay
    /// host-wide. Taken once.
    pub fn take_listing_skip(&self) -> Option<SkippedWorkspace> {
        let ws = self.listing_skip.lock().expect("listing skip").take()?;
        *self.listing_partial.lock().expect("listing partial") = true;
        Some(SkippedWorkspace {
            workspace: self.cfg.workspaces[ws].clone(),
            next: (ws + 1 < self.cfg.workspaces.len())
                .then(|| PageToken(format!("{}:1:-:0:-", ws + 1))),
        })
    }

    fn count_listing_call(&self) {
        self.listing_calls.lock().expect("listing calls").0 += 1;
    }

    pub fn take_sweep_size(&self, ws: usize) -> Option<u64> {
        self.sweep_sizes.lock().expect("sizes").remove(&ws)
    }

    pub(super) fn keep_sweep_size(&self, ws: usize, rows: u64) {
        self.sweep_sizes.lock().expect("sizes").insert(ws, rows);
    }

    /// The rows a sweep page asks for (`pagelen`).
    pub fn page_len(&self) -> u32 {
        self.cfg.page_len
    }

    /// The configured workspace (index) a known repo is in, as of the last
    /// listing or [`BbcHost::remember`].
    pub fn workspace_of(&self, repo: &HostRepoId) -> Option<usize> {
        self.recs
            .lock()
            .expect("recs")
            .get(repo.as_str())
            .map(|r| r.ws)
    }

    /// Resolved workspace uuids (slug, uuid), to pin in the store.
    pub fn workspace_uuids(&self) -> Vec<(String, Option<String>)> {
        let u = self.ws_uuids.lock().expect("ws").clone();
        self.cfg.workspaces.iter().cloned().zip(u).collect()
    }

    /// The operator's pins (`workspace_uuids`): slug, as configured, →
    /// uuid, as given.
    pub fn config_pins(&self) -> &BTreeMap<String, String> {
        &self.cfg.pinned
    }

    /// Pin configured workspace `slug` to a stored `uuid` (R61 follow-up)
    /// before anything resolves the slug, so a restart never resolves it
    /// again: whoever holds the slug now is never read. A slug already
    /// known with another uuid, a uuid another configured workspace has,
    /// or an unknown slug is refused (the caller fails closed).
    pub fn pin_workspace(&self, slug: &str, uuid: &str) -> Result<(), HostError> {
        let i = self
            .cfg
            .workspaces
            .iter()
            .position(|w| w.eq_ignore_ascii_case(slug))
            .ok_or_else(|| protocol(format!("pinned workspace {slug:?} not configured")))?;
        let r = self.pin_at(i, slug, uuid);
        if r.is_err() {
            // Refused: the slug is never resolved by name instead (g1).
            self.refuse_at(i);
        }
        r
    }

    /// Refuse configured workspace `slug` (R61 follow-up review g1): from
    /// now on every read of it fails closed and its slug is never resolved
    /// by name. For a pin the caller found unsafe. Unknown slugs: no-op.
    pub fn refuse_workspace(&self, slug: &str) {
        if let Some(i) = self
            .cfg
            .workspaces
            .iter()
            .position(|w| w.eq_ignore_ascii_case(slug))
        {
            self.refuse_at(i);
        }
    }

    /// Refuse workspace `i`: flag it, forget the uuid it resolved to and
    /// drop its cached repos, so no reader (the listing, a user token's
    /// listing, a transfer check, hook hints) reads it again (R61
    /// follow-up re-read).
    fn refuse_at(&self, i: usize) {
        self.ws_refused.lock().expect("ws")[i] = true;
        self.ws_uuids.lock().expect("ws")[i] = None;
        self.recs.lock().expect("recs").retain(|_, r| r.ws != i);
    }

    /// Forget every known repo whose uuid `live` refuses (R142 final pass
    /// A, MEDIUM-1): the daemon keeps the adapter's knowledge within the
    /// store's live repos before each permission round, so a repo the
    /// store set `Gone` (not in two complete listings), or one a listing
    /// that failed part way learned, is no longer swept (no snapshot), and
    /// a permission row naming it becomes a discovery hint again, as for
    /// any repo the inventory cannot list, so the host's answers disclose
    /// it (R154). The next listing that names it learns it again. Returns
    /// how many were forgotten.
    pub fn forget_unless(&self, live: &dyn Fn(&str) -> bool) -> usize {
        let mut recs = self.recs.lock().expect("recs");
        let before = recs.len();
        recs.retain(|uuid, _| live(uuid));
        before - recs.len()
    }

    /// Whether workspace `i` is refused ([`Self::refuse_at`]).
    pub(super) fn is_refused(&self, i: usize) -> bool {
        self.ws_refused.lock().expect("ws").get(i).copied() == Some(true)
    }

    fn pin_at(&self, i: usize, slug: &str, uuid: &str) -> Result<(), HostError> {
        let u = norm_uuid(uuid).ok_or_else(|| protocol(format!("pinned {slug:?}: bad uuid")))?;
        let mut all = self.ws_uuids.lock().expect("ws");
        if all
            .iter()
            .enumerate()
            .any(|(j, o)| j != i && o.as_ref() == Some(&u))
        {
            return Err(protocol(format!(
                "workspace {slug:?}: its pin is the uuid of another configured workspace"
            )));
        }
        match &all[i] {
            Some(p) if *p != u => Err(protocol(format!(
                "workspace {slug:?} resolved to another uuid than its pin; \
                 set workspace_uuids to confirm a change"
            ))),
            _ => {
                all[i] = Some(u);
                Ok(())
            }
        }
    }

    /// Seed a repo's location from a stored record (`repo_id` is
    /// `<host>/<workspace_slug>/<repo_slug>`), e.g. after a restart. Its
    /// project is unknown until the next listing, so no project move is
    /// reported for that first listing. Ignored when malformed, or in a
    /// refused workspace (never read again in this process).
    pub fn remember(&self, m: &RepoMeta) -> bool {
        let Some(uuid) = norm_uuid(m.key.repo.as_str()) else {
            return false;
        };
        if m.key.host != self.id || m.key.repo.as_str() != uuid {
            return false;
        }
        let Some(rest) = m
            .repo_id
            .strip_prefix(self.id.as_str())
            .and_then(|r| r.strip_prefix('/'))
        else {
            return false;
        };
        let Some((w, s)) = rest.split_once('/') else {
            return false;
        };
        let Some(ws) = self.cfg.workspaces.iter().position(|c| c == w) else {
            return false;
        };
        if !valid_slug(s) || self.is_refused(ws) {
            return false;
        }
        self.recs.lock().expect("recs").entry(uuid).or_insert(Rec {
            ws,
            slug: s.to_string(),
            project: None,
            private: None,
            seen_at: None,
        });
        true
    }

    fn ident(&self, id: &IdentityId) -> Result<&BbcIdentity, HostError> {
        self.identities
            .get(id)
            .ok_or_else(|| HostError::CredentialFailure {
                identity: id.clone(),
                detail: "identity not configured for this host".into(),
            })
    }

    fn require(&self, id: &IdentityId, role: BbcRole) -> Result<&BbcIdentity, HostError> {
        let i = self.ident(id)?;
        let ok = i.roles.contains(&role) || (role == BbcRole::Inventory && *id == self.inventory);
        if ok {
            Ok(i)
        } else {
            Err(HostError::CredentialFailure {
                identity: id.clone(),
                detail: format!("identity does not hold the {role:?} role"),
            })
        }
    }

    fn token(&self, iid: &IdentityId, ident: &BbcIdentity) -> Result<Secret, HostError> {
        let t = ident
            .secret
            .resolve()
            .map_err(|e| HostError::CredentialFailure {
                identity: iid.clone(),
                detail: e.to_string(),
            })?;
        if t.expose().is_empty()
            || t.expose()
                .bytes()
                .any(|b| b.is_ascii_control() || b == b' ')
        {
            return Err(HostError::CredentialFailure {
                identity: iid.clone(),
                detail: "token is empty or malformed".into(),
            });
        }
        Ok(t)
    }

    fn repo_ref(&self, uuid: &str) -> ResourceRef {
        ResourceRef::Repo {
            repo: RepoKey::new(
                self.id.clone(),
                HostRepoId::new(uuid).unwrap_or_else(|_| HostRepoId::new("?").expect("id")),
            ),
        }
    }

    fn note_limits(&self, bucket: &BucketId, r: &Response) {
        let limit = r
            .header("x-ratelimit-limit")
            .and_then(|v| v.trim().parse::<f64>().ok())
            .filter(|l| l.is_finite() && *l > 0.0);
        let near = r
            .header("x-ratelimit-nearlimit")
            .is_some_and(|v| v.trim().eq_ignore_ascii_case("true"));
        if limit.is_some() || near {
            self.limits.lock().expect("limits").push(LimitSignal {
                bucket: bucket.clone(),
                limit,
                near_limit: near,
            });
        }
    }

    /// Send one request and classify the answer (§3.1, §21.8). Statuses in
    /// `raw` are returned unclassified, for probes.
    async fn call(
        &self,
        iid: &IdentityId,
        mut req: Request,
        ctx: RequestContext,
        flags: Flags,
        raw: &[u16],
    ) -> Result<Response, HostError> {
        let ident = self.ident(iid)?;
        let token = self.token(iid, ident)?;
        if ident.roles.contains(&BbcRole::User) {
            // The user's own hourly allowance: capped before sending (§21.5).
            self.charge_user(iid)?;
        }
        req.headers.push((
            "Authorization".into(),
            HeaderValue::sensitive(format!("Bearer {}", token.expose())),
        ));
        req.headers
            .push(("Accept".into(), HeaderValue::plain("application/json")));
        let endpoint = format!(
            "{} {}",
            req.method.as_str(),
            req.path_and_query.split('?').next().unwrap_or("")
        );
        let bucket = self.bucket(
            match flags.kind {
                Kind::Rest => REST,
                Kind::Hooks => HOOKS_MGMT,
            },
            iid,
        );
        *self
            .sent
            .lock()
            .expect("sent")
            .entry(bucket.clone())
            .or_default() += 1;
        let resp = match self.transport.send(req).await {
            Ok(r) => r,
            Err(TransportError::Connection(d)) => {
                return Err(HostError::Transient {
                    detail: format!("{endpoint}: {d}"),
                });
            }
            Err(e) => return Err(protocol(format!("{endpoint}: {e}"))),
        };
        self.note_limits(&bucket, &resp);
        if raw.contains(&resp.status) {
            return Ok(resp);
        }
        let mut o = Observation::new(resp.status, ctx, endpoint);
        o.bucket = bucket;
        o.perm_endpoint = flags.perm_endpoint;
        // 429 carries no documented Retry-After, and Free sends no
        // rate-limit headers, so when the allowance resets is unknown. The
        // adapter's own backoff applies (§21.7, R112): 60 s, doubling to
        // 15 min per bucket and endpoint class, whatever the header says;
        // the first success of the same class on the bucket resets it.
        o.retry_after = if resp.status == 429 {
            Some(self.backoff_next(&o.bucket, o.perm_endpoint))
        } else {
            if (200..300).contains(&resp.status) {
                self.backoff
                    .lock()
                    .expect("backoff")
                    .remove(&(o.bucket.clone(), o.perm_endpoint));
            }
            None
        };
        let mut app_password = false;
        if !(200..300).contains(&resp.status) {
            let mut text = error_text(&resp.body);
            if let Some(w) = resp.header("www-authenticate") {
                text.push(' ');
                text.push_str(&w.chars().take(512).collect::<String>());
            }
            o.retirement_code = retirement_code(&text);
            app_password = mentions_app_password(&text);
        }
        match crate::error::classify(HostKind::Bbc, &o) {
            Classified::Ok => Ok(resp),
            Classified::OkThrottled {
                retry_after,
                bucket,
            } => {
                self.throttle.record(bucket, Some(retry_after));
                Ok(resp)
            }
            Classified::Err(HostError::CredentialFailure { identity, .. }) if app_password => {
                Err(HostError::CredentialFailure {
                    identity,
                    detail: APP_PASSWORD_REMOVED.into(),
                })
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

    /// `path?k=v&…&page=n`, values percent-encoded.
    fn page_url(path: &str, params: &[(&str, String)], page: u64) -> String {
        let mut q: Vec<String> = params
            .iter()
            .map(|(k, v)| format!("{k}={}", encode(v)))
            .collect();
        q.push(format!("page={page}"));
        format!("{path}?{}", q.join("&"))
    }

    /// The `next` link must name this origin, this path, this query and
    /// `page + 1`; it is never followed (module docs).
    fn check_next(
        &self,
        next: &str,
        path: &str,
        params: &[(&str, String)],
        page: u64,
    ) -> Result<(), HostError> {
        let bad = |why: &str| protocol(format!("{path}: next link {why}"));
        let (origin, npath, mut q) = split_url(next).ok_or_else(|| bad("unparseable"))?;
        if origin != self.transport.origin() {
            return Err(bad("is off-origin"));
        }
        if Some(npath) != decode(path) {
            return Err(bad("names another path"));
        }
        let at = q
            .iter()
            .position(|(k, _)| k == "page")
            .ok_or_else(|| bad("has no page"))?;
        let (_, n) = q.remove(at);
        if n.parse::<u64>().ok() != Some(page + 1) {
            return Err(bad("does not name the next page"));
        }
        let mut want: Vec<(String, String)> = params
            .iter()
            .map(|(k, v)| ((*k).to_string(), v.clone()))
            .collect();
        want.sort();
        if q != want {
            return Err(bad("changes the query"));
        }
        Ok(())
    }

    /// Check one page (module docs); returns its rows and the cursor of the
    /// next page (`None` on the last).
    fn check_page<T>(
        &self,
        p: Paged<T>,
        path: &str,
        params: &[(&str, String)],
        asked_len: u32,
        cur: Cursor,
    ) -> Result<(Vec<T>, Option<Cursor>), HostError> {
        let values = p
            .values
            .ok_or_else(|| protocol(format!("{path}: values missing")))?;
        if p.page.is_some_and(|n| n != cur.page) {
            return Err(protocol(format!("{path}: asked page {}", cur.page)));
        }
        if p.pagelen.is_some_and(|n| n > u64::from(MAX_PAGELEN))
            || values.len() > asked_len as usize
        {
            return Err(protocol(format!("{path}: page larger than asked")));
        }
        let shifted = || HostError::Transient {
            detail: format!("{path}: {SHIFTED}{RETRY}"),
        };
        let first_size = cur.first_size.or(p.size);
        if let (Some(a), Some(b)) = (first_size, p.size)
            && a != b
        {
            return Err(shifted());
        }
        let count = cur.count + values.len() as u64;
        match p.next {
            Some(n) => {
                self.check_next(&n, path, params, cur.page)?;
                if values.is_empty() {
                    return Err(protocol(format!("{path}: empty page that is not the last")));
                }
                if u64::from(self.cfg.max_pages) <= cur.page {
                    return Err(protocol(format!(
                        "{path}: more than {} pages; refusing a partial listing",
                        self.cfg.max_pages
                    )));
                }
                if first_size.is_some_and(|s| count >= s) {
                    return Err(shifted());
                }
                Ok((
                    values,
                    Some(Cursor {
                        page: cur.page + 1,
                        first_size,
                        count,
                    }),
                ))
            }
            None => {
                if first_size.is_some_and(|s| s != count) {
                    return Err(shifted());
                }
                Ok((values, None))
            }
        }
    }

    /// Collect a whole paged listing; any anomaly fails it (never shorter).
    async fn collect<T: DeserializeOwned + RowKey>(
        &self,
        iid: &IdentityId,
        path: &str,
        params: &[(&str, String)],
        page_len: u32,
        ctx: &RequestContext,
        flags: Flags,
    ) -> Result<Vec<T>, HostError> {
        self.collect_gated(iid, path, params, page_len, ctx, flags, &mut || Ok(()))
            .await
    }

    /// [`Self::collect`], asking `gate` before each page is requested: an
    /// error from it ends the listing with that error, before the call.
    /// The daemon charges its budget there (R78), so a long listing is
    /// metered page by page and stops as soon as the budget says so.
    #[allow(clippy::too_many_arguments)]
    async fn collect_gated<T: DeserializeOwned + RowKey>(
        &self,
        iid: &IdentityId,
        path: &str,
        params: &[(&str, String)],
        page_len: u32,
        ctx: &RequestContext,
        flags: Flags,
        gate: &mut (dyn FnMut() -> Result<(), HostError> + Send),
    ) -> Result<Vec<T>, HostError> {
        self.collect_gated_sized(iid, path, params, page_len, ctx, flags, gate, &mut None)
            .await
    }

    /// [`Self::collect_gated`], also giving the first page's `size` as soon
    /// as that page is read, whether or not the listing goes on to finish
    /// (R119: a sweep the budget stops still sizes itself).
    #[allow(clippy::too_many_arguments)]
    async fn collect_gated_sized<T: DeserializeOwned + RowKey>(
        &self,
        iid: &IdentityId,
        path: &str,
        params: &[(&str, String)],
        page_len: u32,
        ctx: &RequestContext,
        flags: Flags,
        gate: &mut (dyn FnMut() -> Result<(), HostError> + Send),
        first_size: &mut Option<u64>,
    ) -> Result<Vec<T>, HostError> {
        let mut out = Vec::new();
        let mut cur = Cursor::START;
        // Every row identity so far (a repeat means a missing row), and the
        // page before this one as it was read (R111, module docs).
        let mut listed = BTreeSet::new();
        let mut prev: Option<(u64, Vec<String>)> = None;
        loop {
            gate()?;
            let url = Self::page_url(path, params, cur.page);
            let resp = self
                .call(iid, Request::get(url), ctx.clone(), flags, &[])
                .await?;
            let p: Paged<T> = parse_json(&resp, path)?;
            let size = p.size;
            let (rows, next) = self.check_page(p, path, params, page_len, cur)?;
            if cur.page == 1 {
                *first_size = size;
            }
            let keys = row_keys(path, &rows)?;
            no_repeats(path, &mut listed, &keys)?;
            if let Some((n, seen)) = prev.take() {
                gate()?;
                let again: Paged<T> = self.read_page(iid, path, params, n, ctx, flags).await?;
                Self::same_page(path, n, size, &seen, again)?;
            }
            prev = Some((cur.page, keys));
            out.extend(rows);
            match next {
                Some(n) => cur = n,
                None => return Ok(out),
            }
        }
    }

    /// One page of a listing, unchecked (for [`Self::same_page`]).
    async fn read_page<T: DeserializeOwned>(
        &self,
        iid: &IdentityId,
        path: &str,
        params: &[(&str, String)],
        page: u64,
        ctx: &RequestContext,
        flags: Flags,
    ) -> Result<Paged<T>, HostError> {
        let url = Self::page_url(path, params, page);
        let resp = self
            .call(iid, Request::get(url), ctx.clone(), flags, &[])
            .await?;
        parse_json(&resp, path)
    }

    /// R111 (audit A6): page `n`, read again after page `n + 1`, must hold
    /// the same rows in the same order (`seen`, their identities), with the
    /// listing's `size`. Offset paging shifts under a concurrent change;
    /// one row removed before the cursor and one added after it keeps
    /// `size` and the row count, so only a second read of the page before
    /// the boundary shows that a row moved onto it and was never returned.
    /// A shift either way fails the listing as `Transient`: never a shorter
    /// list. An edit in place (a push moves `updated_on`) shifts nothing
    /// and passes (R111 review M2).
    fn same_page<T: RowKey>(
        path: &str,
        n: u64,
        size: Option<u64>,
        seen: &[String],
        again: Paged<T>,
    ) -> Result<(), HostError> {
        if again.page.is_some_and(|p| p != n) {
            return Err(protocol(format!("{path}: asked page {n}")));
        }
        let keys = again
            .values
            .as_deref()
            .map(|v| row_keys(path, v))
            .transpose()?;
        if keys.as_deref() != Some(seen) || again.size != size {
            return Err(HostError::Transient {
                detail: format!("{path}: {SHIFTED} (page {n} read again differs){RETRY}"),
            });
        }
        Ok(())
    }

    /// A page's row identities as a token-safe digest (inventory tokens,
    /// R111).
    fn page_digest(keys: &[String]) -> String {
        blake3::hash(keys.join("\n").as_bytes())
            .to_hex()
            .to_string()
    }

    /// The uuid of configured workspace `i`, resolved once and pinned. A
    /// refused workspace ([`Self::pin_workspace`],
    /// [`Self::refuse_workspace`]) fails closed and is never resolved by
    /// name; the error names only the configured slug.
    async fn ws_uuid(&self, iid: &IdentityId, i: usize) -> Result<String, HostError> {
        let slug = self
            .cfg
            .workspaces
            .get(i)
            .ok_or_else(|| protocol("workspace index"))?;
        if self.is_refused(i) {
            return Err(protocol(format!(
                "workspace {slug:?}: its pin was refused (see the operator log); \
                 it is not read until the configuration is fixed"
            )));
        }
        if let Some(u) = self.ws_uuids.lock().expect("ws").get(i).cloned().flatten() {
            return Ok(u);
        }
        let ctx = RequestContext::SyncIdentity {
            identity: iid.clone(),
        };
        let path = format!("/2.0/workspaces/{}", encode(slug));
        let r = self.call(iid, Request::get(path), ctx, PLAIN, &[]).await?;
        let w: WWorkspace = parse_json(&r, "/2.0/workspaces/{w}")?;
        let u = norm_uuid(&w.uuid).ok_or_else(|| protocol("workspace uuid"))?;
        if !w.slug.eq_ignore_ascii_case(slug) {
            return Err(protocol(format!(
                "workspace {slug:?} answered as {:?}",
                w.slug
            )));
        }
        let mut all = self.ws_uuids.lock().expect("ws");
        // Refused while it was being resolved: never recorded.
        if self.is_refused(i) {
            return Err(protocol(format!(
                "workspace {slug:?}: its pin was refused (see the operator log); \
                 it is not read until the configuration is fixed"
            )));
        }
        if all
            .iter()
            .enumerate()
            .any(|(j, o)| j != i && o.as_ref() == Some(&u))
        {
            return Err(protocol(format!(
                "workspace {slug:?} has the uuid of another configured workspace"
            )));
        }
        match &all[i] {
            Some(p) if *p != u => Err(protocol(format!(
                "workspace {slug:?} now has another uuid; re-register it"
            ))),
            _ => {
                all[i] = Some(u.clone());
                Ok(u)
            }
        }
    }

    /// The configured workspace with this uuid; never a refused one.
    fn ws_index_of_uuid(&self, uuid: &str) -> Option<usize> {
        self.ws_uuids
            .lock()
            .expect("ws")
            .iter()
            .position(|o| o.as_deref() == Some(uuid))
            .filter(|&i| !self.is_refused(i))
    }

    /// Validate one repo row of workspace `ws` (uuid `ws_uuid`).
    fn meta(&self, ws: usize, ws_uuid: &str, w: &WRepo) -> Result<(RepoMeta, Rec), HostError> {
        let uuid = norm_uuid(&w.uuid).ok_or_else(|| protocol("repo uuid"))?;
        let bad = |why: &str| protocol(format!("repo {uuid}: {why}"));
        let slug = w
            .slug
            .as_deref()
            .filter(|s| valid_slug(s))
            .ok_or_else(|| bad("invalid slug"))?;
        let private = w.is_private.ok_or_else(|| bad("is_private missing"))?;
        let ws_slug = &self.cfg.workspaces[ws];
        match &w.workspace {
            Some(r) if norm_uuid(&r.uuid).as_deref() == Some(ws_uuid) => {}
            Some(_) => return Err(bad("row from another workspace")),
            None => {}
        }
        // R61 B2 (review M1): the clone URL is built from the configured
        // slug, but the workspace is addressed by its uuid, which a rename
        // keeps. After a rename another account may hold the old slug and
        // a repository at this slug there, so the row must still name the
        // configured slug: the workspace reference's `slug` and the owner
        // part of `full_name`, each where present, and at least one.
        let ref_slug = w.workspace.as_ref().and_then(|r| r.slug.as_deref());
        // A full name with no owner part names no workspace: a mismatch,
        // not an absent name.
        let owner = w
            .full_name
            .as_deref()
            .map(|f| f.split_once('/').map_or("", |(o, _)| o));
        let names = [ref_slug, owner];
        if names.iter().all(Option::is_none)
            || names
                .iter()
                .flatten()
                .any(|s| !s.eq_ignore_ascii_case(ws_slug))
        {
            // The operator log names the configured slug (operator config,
            // not a repository or ref name): a renamed workspace is found
            // from this line.
            return Err(bad(&format!(
                "row does not name the configured workspace slug {ws_slug:?}"
            )));
        }
        let project = match &w.project {
            Some(p) => Some(norm_uuid(&p.uuid).ok_or_else(|| bad("project uuid"))?),
            None => None,
        };
        let fork_of = match &w.parent {
            Some(p) => {
                let u = norm_uuid(&p.uuid).ok_or_else(|| bad("parent uuid"))?;
                Some(RepoKey::new(
                    self.id.clone(),
                    HostRepoId::new(u).map_err(|e| protocol(e.to_string()))?,
                ))
            }
            None => None,
        };
        let meta = RepoMeta {
            key: RepoKey::new(
                self.id.clone(),
                HostRepoId::new(uuid.clone()).map_err(|e| protocol(e.to_string()))?,
            ),
            repo_id: format!("{}/{ws_slug}/{slug}", self.id),
            clone_url: format!("{}/{ws_slug}/{slug}.git", self.git_base),
            // HEAD from ls-remote is authoritative, as for BBDC (§18.3):
            // supplying `mainbranch` here as well would make the two undo
            // each other on every pass.
            default_branch: None,
            visibility: if private {
                Visibility::Private
            } else {
                Visibility::Public
            },
            // BBC has no archive concept (R§1.6).
            archived: false,
            // Only git exists today; anything else is left alone.
            disabled: w.scm.as_deref().is_some_and(|s| s != "git"),
            fork_of,
            repository_access_private: false,
            guest_audience: Default::default(),
            etag: None,
            updated_at: w
                .updated_on
                .as_deref()
                .and_then(parse_rfc3339)
                .map(UnixMillis),
        };
        Ok((
            meta,
            Rec {
                ws,
                slug: slug.to_string(),
                project: Some(project),
                private: Some(private),
                seen_at: Some(UnixMillis::now()),
            },
        ))
    }

    /// Record a repo's location; report project and workspace moves.
    fn learn(&self, key: &RepoKey, rec: Rec) {
        let uuid = key.repo.as_str().to_string();
        let prev = self.recs.lock().expect("recs").insert(uuid, rec.clone());
        let Some(prev) = prev else {
            return;
        };
        let mut moves = self.moves.lock().expect("moves");
        if prev.ws != rec.ws {
            moves.push(BbcMove {
                kind: MoveKind::Workspace,
                event: RepoEvent::Transferred {
                    repo: key.clone(),
                    from: self.cfg.workspaces[prev.ws].clone(),
                    to: self.cfg.workspaces[rec.ws].clone(),
                },
            });
        } else if let (Some(a), Some(b)) = (&prev.project, &rec.project)
            && a != b
        {
            let name = |p: &Option<String>| p.clone().unwrap_or_else(|| "none".into());
            moves.push(BbcMove {
                kind: MoveKind::Project,
                event: RepoEvent::Transferred {
                    repo: key.clone(),
                    from: format!("project:{}", name(a)),
                    to: format!("project:{}", name(b)),
                },
            });
        }
    }

    /// [`CodeHost::list_repos`] with `gate` called before every call it
    /// sends: the workspace lookup, the page and R111's re-read of the page
    /// before it (R115 (a), R112 review L5). An error from `gate` ends the
    /// page with that error, before the call. The daemon charges its budget
    /// there, so the listing never spends past the bucket's limit.
    pub async fn list_repos_gated(
        &self,
        id: &Identity,
        page: Option<PageToken>,
        gate: &mut (dyn FnMut() -> Result<(), HostError> + Send),
    ) -> Result<Page<RepoMeta>, HostError> {
        self.list_repos_inner(id, page, gate).await
    }

    async fn list_repos_inner(
        &self,
        id: &Identity,
        page: Option<PageToken>,
        gate: &mut (dyn FnMut() -> Result<(), HostError> + Send),
    ) -> Result<Page<RepoMeta>, HostError> {
        self.require(&id.id, BbcRole::Inventory)?;
        // Token `ws:page:first_size|-:count:digest|-`; the digest is the
        // previous page's rows as read (R111), `-` on a workspace's first.
        let (ws, cur, before) = match &page {
            None => (0usize, Cursor::START, None),
            Some(p) => {
                let parts: Vec<&str> = p.0.split(':').collect();
                let parsed = match parts.as_slice() {
                    [w, pg, s, c, d] => (|| {
                        let size = match *s {
                            "-" => None,
                            s => Some(s.parse::<u64>().ok()?),
                        };
                        let page = pg.parse::<u64>().ok().filter(|n| *n >= 1)?;
                        let digest = match *d {
                            "-" if page == 1 => None,
                            d if page > 1
                                && d.len() == 64
                                && d.bytes().all(|b| b.is_ascii_hexdigit()) =>
                            {
                                Some(d.to_string())
                            }
                            _ => return None,
                        };
                        Some((
                            w.parse::<usize>().ok()?,
                            Cursor {
                                page,
                                first_size: size,
                                count: c.parse::<u64>().ok()?,
                            },
                            digest,
                        ))
                    })(),
                    _ => None,
                };
                parsed
                    .filter(|(w, _, _)| *w < self.cfg.workspaces.len())
                    .ok_or_else(|| protocol("bad page token"))?
            }
        };
        *self.listing_skip.lock().expect("listing skip") = None;
        if page.is_none() {
            self.listing.lock().expect("listing").clear();
            self.listing_calls.lock().expect("listing calls").0 = 0;
            *self.listing_partial.lock().expect("listing partial") = false;
        }
        if !self.is_refused(ws)
            && self
                .ws_uuids
                .lock()
                .expect("ws")
                .get(ws)
                .cloned()
                .flatten()
                .is_none()
        {
            // The lookup `ws_uuid` is about to send.
            gate()?;
        }
        let ws_uuid = match self.ws_uuid(&id.id, ws).await {
            Ok(u) => u,
            Err(e) => {
                // A transient lookup failure concerns this workspace; a
                // protocol answer here is a doubt about its identity
                // (refused pin, another uuid): host-wide (R110).
                if e.class() == ErrorClass::Transient {
                    *self.listing_skip.lock().expect("listing skip") = Some(ws);
                }
                return Err(e);
            }
        };
        let r = self
            .list_workspace_page(id, ws, &ws_uuid, cur, before, gate)
            .await;
        if let Err(e) = &r
            && matches!(e.class(), ErrorClass::Transient | ErrorClass::Protocol)
        {
            *self.listing_skip.lock().expect("listing skip") = Some(ws);
        }
        r
    }

    /// One page of workspace `ws`'s listing ([`Self::list_repos_inner`]).
    async fn list_workspace_page(
        &self,
        id: &Identity,
        ws: usize,
        ws_uuid: &str,
        cur: Cursor,
        before: Option<String>,
        gate: &mut (dyn FnMut() -> Result<(), HostError> + Send),
    ) -> Result<Page<RepoMeta>, HostError> {
        let ctx = RequestContext::SyncIdentity {
            identity: id.id.clone(),
        };
        let path = format!("/2.0/repositories/{}", encode(ws_uuid));
        let params = [
            ("pagelen", self.cfg.page_len.to_string()),
            ("sort", "created_on".to_string()),
        ];
        gate()?;
        let resp = self
            .call(
                &id.id,
                Request::get(Self::page_url(&path, &params, cur.page)),
                ctx.clone(),
                PLAIN,
                &[],
            )
            .await;
        self.count_listing_call();
        let resp = resp?;
        let p: Paged<WRepo> = parse_json(&resp, &path)?;
        let size = p.size;
        let (rows, next) = self.check_page(p, &path, &params, self.cfg.page_len, cur)?;
        let keys = row_keys(&path, &rows)?;
        if let Some(d) = before {
            // R111: the page before this one must hold the same rows in
            // the same order (its digest is in the token), else a row may
            // have moved past us.
            let n = cur.page - 1;
            gate()?;
            let again = self
                .read_page::<WRepo>(&id.id, &path, &params, n, &ctx, PLAIN)
                .await;
            self.count_listing_call();
            let again = again?;
            if again.page.is_some_and(|p| p != n) {
                return Err(protocol(format!("{path}: asked page {n}")));
            }
            let same = match again.values.as_deref() {
                Some(v) => Self::page_digest(&row_keys(&path, v)?) == d,
                None => false,
            };
            if !same || again.size != size {
                return Err(HostError::Transient {
                    detail: format!("{path}: {SHIFTED} (page {n} read again differs){RETRY}"),
                });
            }
        }
        let mut metas = Vec::with_capacity(rows.len());
        let mut recs = Vec::with_capacity(rows.len());
        {
            let mut seen = self.listing.lock().expect("listing");
            for w in &rows {
                let (m, rec) = self.meta(ws, ws_uuid, w)?;
                let k = m.key.repo.as_str().to_string();
                // R111 review M1: once the count equals `size`, a repeat
                // means another repo was never returned (tied sort keys
                // reordered between pages, or a shift). Never fold it away.
                if seen.contains_key(&k) {
                    return Err(repeated(&path, &k));
                }
                seen.insert(k, w.clone());
                recs.push((m.key.clone(), rec));
                metas.push(m);
            }
        }
        for (k, rec) in recs {
            self.learn(&k, rec);
        }
        let next = match next {
            Some(c) => Some(PageToken(format!(
                "{ws}:{}:{}:{}:{}",
                c.page,
                c.first_size.map_or("-".to_string(), |s| s.to_string()),
                c.count,
                Self::page_digest(&keys)
            ))),
            None if ws + 1 < self.cfg.workspaces.len() => {
                Some(PageToken(format!("{}:1:-:0:-", ws + 1)))
            }
            None => None,
        };
        if next.is_none() && !*self.listing_partial.lock().expect("listing partial") {
            let mut c = self.listing_calls.lock().expect("listing calls");
            c.1 = Some(c.0);
        }
        Ok(Page { items: metas, next })
    }

    fn rec(&self, repo: &HostRepoId) -> Result<(String, Rec), HostError> {
        let uuid = norm_uuid(repo.as_str())
            .filter(|u| u == repo.as_str())
            .ok_or_else(|| protocol(format!("bbc repo id {:?} is not a uuid", repo.as_str())))?;
        let rec = self
            .recs
            .lock()
            .expect("recs")
            .get(&uuid)
            .cloned()
            .ok_or_else(|| HostError::Transient {
                detail: format!("bbc repo {uuid}: workspace unknown until the next listing"),
            })?;
        Ok((uuid, rec))
    }

    async fn get_repo_inner(&self, id: &Identity, key: &HostRepoId) -> Result<RepoMeta, HostError> {
        let (m, rec) = self.read_repo(id, key).await?;
        self.learn(&m.key, rec);
        Ok(m)
    }

    /// Before and after every git exchange (R61 B2): the repo read by its
    /// uuid, in its workspace addressed by uuid too, still builds the
    /// clone URL git uses: the same repo slug, and a row that names the
    /// configured workspace slug ([`Self::meta`] refuses one that does
    /// not, since a workspace rename keeps the uuid and frees the old slug
    /// for another account). Only a listing rewrites the stored URL, so
    /// after a rename or a transfer and a new repository under the old
    /// slug, the URL serves another repository. Then `Transient` (naming
    /// no repository or ref), or `meta`'s refusal, never a fetch; the next
    /// listing stores the new location (a renamed workspace needs the new
    /// slug configured). The read learns nothing: a move it sees is left
    /// to the listing ([`Self::learn`] and its move reports).
    pub async fn confirm_git_location(
        &self,
        id: &Identity,
        repo: &RepoMeta,
        url: &str,
    ) -> Result<(), HostError> {
        if repo.key.host != self.id {
            return Err(protocol("repo belongs to another host"));
        }
        let (m, _) = self.read_repo(id, &repo.key.repo).await?;
        if m.clone_url != url {
            return Err(HostError::Transient {
                detail: "the git URL no longer names this repository; waiting for the next listing"
                    .into(),
            });
        }
        Ok(())
    }

    /// `GET /2.0/repositories/{workspace uuid}/{repo uuid}`: the repo's
    /// meta and location as that read gives them, not yet learned.
    async fn read_repo(
        &self,
        id: &Identity,
        key: &HostRepoId,
    ) -> Result<(RepoMeta, Rec), HostError> {
        self.require(&id.id, BbcRole::Inventory)?;
        let (uuid, rec) = self.rec(key)?;
        let ws_uuid = self.ws_uuid(&id.id, rec.ws).await?;
        let ctx = RequestContext::Resource {
            identity: id.id.clone(),
            resource: self.repo_ref(&uuid),
        };
        let path = format!("/2.0/repositories/{}/{}", encode(&ws_uuid), encode(&uuid));
        let r = self
            .call(&id.id, Request::get(path), ctx, PLAIN, &[])
            .await?;
        let w: WRepo = parse_json(&r, "/2.0/repositories/{w}/{r}")?;
        let gone = || HostError::ResourceGone {
            resource: self.repo_ref(&uuid),
            confirmed: false,
        };
        if norm_uuid(&w.uuid).as_deref() != Some(uuid.as_str()) {
            // Another repo answered: ours is unconfirmed-gone until a
            // complete listing says which (§21.3).
            return Err(gone());
        }
        // A transfer to another configured workspace keeps the uuid; to an
        // unconfigured one, the repo has left scope (suspend, §21.3).
        let (ws, ws_uuid) = match w.workspace.as_ref().and_then(|r| norm_uuid(&r.uuid)) {
            Some(u) if u == ws_uuid => (rec.ws, ws_uuid),
            Some(u) => match self.ws_index_of_uuid(&u) {
                Some(i) => (i, u),
                None => return Err(gone()),
            },
            None => (rec.ws, ws_uuid),
        };
        self.meta(ws, &ws_uuid, &w)
    }

    async fn list_prs_inner(
        &self,
        id: &Identity,
        repo: &HostRepoId,
    ) -> Result<Page<PrMeta>, HostError> {
        self.require(&id.id, BbcRole::Inventory)?;
        let (uuid, rec) = self.rec(repo)?;
        let ws_uuid = self.ws_uuid(&id.id, rec.ws).await?;
        let ctx = RequestContext::Resource {
            identity: id.id.clone(),
            resource: self.repo_ref(&uuid),
        };
        let path = format!(
            "/2.0/repositories/{}/{}/pullrequests",
            encode(&ws_uuid),
            encode(&uuid)
        );
        let params = [
            ("state", "OPEN".to_string()),
            ("pagelen", self.cfg.pr_page_len.to_string()),
        ];
        let pulls: Vec<WPull> = self
            .collect(&id.id, &path, &params, self.cfg.pr_page_len, &ctx, PLAIN)
            .await?;
        let mut seen = BTreeSet::new();
        let mut items = Vec::new();
        for p in pulls {
            if p.id <= 0 || !seen.insert(p.id) {
                return Err(protocol(format!("{path}: bad or repeated PR id {}", p.id)));
            }
            if p.state.as_deref().is_some_and(|s| s != "OPEN") {
                return Err(protocol(format!("{path}: PR {} is not open", p.id)));
            }
            let dest = p
                .destination
                .repository
                .as_ref()
                .and_then(|r| norm_uuid(&r.uuid));
            if dest.as_deref() != Some(uuid.as_str()) {
                return Err(protocol(format!(
                    "{path}: PR {} targets another repo",
                    p.id
                )));
            }
            let Some(src) = p
                .source
                .branch
                .as_ref()
                .map(|b| format!("refs/heads/{}", b.name))
                .filter(|r| valid_ref_name(r))
            else {
                // An unreadable source branch can only be skipped by
                // declaring the listing unusable: `PrSources` must then be
                // unknown (§10.2), never silently smaller.
                return Err(protocol(format!("{path}: PR {} source branch", p.id)));
            };
            let same_repo = p
                .source
                .repository
                .as_ref()
                .and_then(|r| norm_uuid(&r.uuid))
                .is_some_and(|s| s == uuid);
            items.push(PrMeta {
                id: p.id.to_string(),
                source_ref: src,
                // Forks are never sources (§21.6).
                same_repo,
                updated_at: p
                    .updated_on
                    .as_deref()
                    .and_then(parse_rfc3339)
                    .map(UnixMillis),
            });
        }
        Ok(Page { items, next: None })
    }

    /// Git credentials for `iid` (§21.2): Basic with the fixed username of
    /// its credential type. Bearer for git is not documented.
    pub fn git_cred(&self, iid: &IdentityId) -> Result<GitCred, HostError> {
        let ident = self.ident(iid)?;
        let token = self.token(iid, ident)?;
        let user = match ident.cred {
            BbcCred::ApiToken => API_TOKEN_GIT_USER,
            BbcCred::AccessToken | BbcCred::OAuth(_) => TOKEN_GIT_USER,
        };
        Ok(GitCred {
            authorization: Some(Secret::from_owned(format!(
                "Basic {}",
                base64(format!("{user}:{}", token.expose()).as_bytes())
            ))),
        })
    }

    async fn validate_inner(&self, cred: &CredentialRecord) -> Result<CredentialReport, HostError> {
        let mut rej: Vec<String> = Vec::new();
        let mut warn: Vec<String> = Vec::new();
        if cred.host != self.id {
            rej.push("credential belongs to another host".into());
        }
        if cred.kind == CredKind::AppPassword {
            rej.push(APP_PASSWORD_REMOVED.into());
        } else if !matches!(
            cred.kind,
            CredKind::ApiToken | CredKind::GroupOrProjectToken | CredKind::OAuth
        ) {
            rej.push(format!(
                "{:?} is not a Bitbucket Cloud credential; use an API token, an access token or OAuth",
                cred.kind
            ));
        }
        let ident = self.identities.get(&cred.id);
        match ident {
            None => rej.push("identity not configured for this host".into()),
            Some(i) => {
                if i.secret != cred.secret {
                    rej.push("record does not match the configured identity".into());
                }
                if cred.kind != CredKind::AppPassword && i.cred.kind() != cred.kind {
                    rej.push(format!(
                        "declared {:?}, configured as {:?}",
                        cred.kind, i.cred
                    ));
                }
                if (cred.role == IdentityRole::User) != i.roles.contains(&BbcRole::User) {
                    rej.push("record role does not match the configured roles".into());
                }
                rej.extend(role_problems(i));
                if i.roles.contains(&BbcRole::User) && !cred.scopes.iter().any(|s| s == USER_SCOPE)
                {
                    rej.push(format!("delegated token lacks the {USER_SCOPE} scope"));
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
        let ctx = RequestContext::SyncIdentity {
            identity: iid.clone(),
        };
        let sync_roles = !ident.roles.contains(&BbcRole::User);
        if ident.cred == BbcCred::AccessToken {
            // An access token is tied to a container, not a user: `/user`
            // answering means the declaration is wrong (§12.1).
            let r = self
                .call(
                    iid,
                    Request::get("/2.0/user"),
                    ctx.clone(),
                    PLAIN,
                    &[401, 403, 404],
                )
                .await?;
            if (200..300).contains(&r.status) {
                rej.push(
                    "declared an access token, but /2.0/user answered for an account (declaration contradicted, §12.1)".into(),
                );
            }
        } else {
            let r = self
                .call(iid, Request::get("/2.0/user"), ctx.clone(), PLAIN, &[])
                .await?;
            let u: WUser = parse_json(&r, "/2.0/user")?;
            let uuid = norm_uuid(&u.uuid).ok_or_else(|| protocol("account uuid"))?;
            // A delegated user's token has no `rest` bucket of its own
            // kind (its calls are `USER_REST`, §21.5): not grouped. It must
            // stay that way: every merge target has to be a sync identity
            // with a `rest` bucket in `default_buckets`, and a user
            // identity has none (a charge to it is an unknown-bucket
            // error that stops the perm round).
            // TODO(13-bbc-d): a user who is also the account of the sync
            // tokens spends the same 1000/h through `USER_REST`, uncounted
            // with the account's `rest` bucket, until per-user buckets
            // land.
            let shared = if sync_roles {
                self.note_account(iid, &uuid)
            } else {
                Vec::new()
            };
            if !shared.is_empty() {
                warn.push(format!(
                    "this token's account also holds the {shared:?} token(s): Bitbucket counts \
                     one REST allowance per account, so their calls are now metered together \
                     (use one token for both roles to say so in the config)"
                ));
            }
            if let Some(want) = ident.account_uuid.as_deref().and_then(norm_uuid)
                && want != uuid
            {
                rej.push(format!(
                    "token belongs to {uuid}, not the configured {want}"
                ));
            }
        }
        if sync_roles && ident.cred == BbcCred::ApiToken {
            let access: Vec<WWorkspaceAccess> = self
                .collect(
                    iid,
                    "/2.0/user/workspaces",
                    &[("pagelen", MAX_PAGELEN.to_string())],
                    MAX_PAGELEN,
                    &ctx,
                    PLAIN,
                )
                .await?;
            for (i, slug) in self.cfg.workspaces.iter().enumerate() {
                let u = self.ws_uuid(iid, i).await?;
                let hit = access
                    .iter()
                    .find(|a| norm_uuid(&a.workspace.uuid).as_deref() == Some(u.as_str()));
                match hit {
                    None => rej.push(format!("the account cannot see workspace {slug:?}")),
                    Some(a)
                        if ident.roles.contains(&BbcRole::Perms)
                            && a.administrator != Some(true) =>
                    {
                        rej.push(format!(
                            "repo-centric sync needs workspace admin on {slug:?}"
                        ))
                    }
                    Some(_) => {}
                }
            }
        }
        for (i, slug) in self.cfg.workspaces.iter().enumerate() {
            if !sync_roles || !rej.is_empty() {
                break;
            }
            let ws = encode(&self.ws_uuid(iid, i).await?);
            if ident.roles.contains(&BbcRole::Perms) {
                let path =
                    format!("/2.0/workspaces/{ws}/permissions/repositories?pagelen=1&page=1");
                let r = self
                    .call(iid, Request::get(path), ctx.clone(), PERM, &[403])
                    .await?;
                if r.status == 403 {
                    rej.push(format!(
                        "cannot read the repository permissions of {slug:?} (needs workspace admin and read:repository, read:workspace, read:user)"
                    ));
                }
            }
            if ident.roles.contains(&BbcRole::Inventory) || ident.cred == BbcCred::AccessToken {
                let path = format!("/2.0/repositories/{ws}?pagelen=1&page=1");
                let r = self
                    .call(iid, Request::get(path), ctx.clone(), PLAIN, &[403, 404])
                    .await?;
                if !(200..300).contains(&r.status) {
                    rej.push(format!(
                        "cannot list the repositories of {slug:?} (needs read:repository)"
                    ));
                }
            }
            if ident.roles.contains(&BbcRole::Hooks) {
                let path = format!("/2.0/workspaces/{ws}/hooks?pagelen=1&page=1");
                let r = self
                    .call(iid, Request::get(path), ctx.clone(), HOOKS, &[403])
                    .await?;
                if r.status == 403 {
                    warn.push(format!(
                        "not an owner of {slug:?}: no workspace hook; repo hooks where admin, else poll-only"
                    ));
                }
            }
        }
        let expires_at = cred.expires_at;
        match (expires_at, ident.cred) {
            (None, BbcCred::OAuth(_)) => {
                warn.push("OAuth access tokens expire after 2 h; refresh is required".into())
            }
            (None, _) => warn.push(
                "expiry unknown: API and access token expiry cannot be read over REST; declare expires_at (§12.1)".into(),
            ),
            (Some(_), _) => {}
        }
        if let Some(w) = crate::cred::expiry_warning(expires_at, UnixMillis::now()) {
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

impl CodeHost for BbcHost {
    fn id(&self) -> &HostId {
        &self.id
    }
    fn caps(&self) -> &HostCaps {
        &self.caps
    }
    fn cost(&self, op: &Op) -> Cost {
        let perms = self.perms.as_ref().unwrap_or(&self.inventory);
        let hooks = self.hooks.as_ref().unwrap_or(&self.inventory);
        match op {
            Op::Advertise | Op::Fetch => Cost(vec![
                (self.bucket(GIT, &self.inventory), 1.0),
                (BucketId(GIT_CONCURRENCY.into()), 1.0),
            ]),
            Op::Subscribe | Op::SubscriptionHealth => {
                Cost(vec![(self.bucket(HOOKS_MGMT, hooks), 1.0)])
            }
            Op::SyncPermsRepo | Op::ExpandGroup | Op::CheckRefAccess => {
                Cost(vec![(self.bucket(REST, perms), 1.0)])
            }
            Op::SyncPermsUser => Cost::one(USER_REST, 1.0),
            Op::ListRepos | Op::GetRepo | Op::ListPrs | Op::ValidateCredential => {
                Cost(vec![(self.bucket(REST, &self.inventory), 1.0)])
            }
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
        Box::pin(async move { self.list_repos_inner(id, page, &mut || Ok(())).await })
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
    fn git_remote(&self, repo: &RepoMeta, _id: &Identity) -> Result<GitRemote, HostError> {
        let rest = repo
            .clone_url
            .strip_prefix(self.git_base.as_str())
            .and_then(|r| r.strip_prefix('/'))
            .and_then(|r| r.strip_suffix(".git"))
            .ok_or_else(|| protocol("clone URL is not on this host's git_base"))?;
        match rest.split_once('/') {
            Some((w, s)) if self.cfg.workspaces.iter().any(|c| c == w) && valid_slug(s) => {
                Ok(GitRemote {
                    url: repo.clone_url.clone(),
                    transport: GitTransport::Https,
                })
            }
            _ => Err(protocol("clone URL path is not workspace/slug")),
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
        self.parse_hint_inner(d)
    }
    /// The per-repo effective endpoint (new repos, project moves); sweeps
    /// use the bulk [`BbcHost::sweep_perms`].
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
    /// Effective permissions already include group access (§21.4).
    fn expand_group<'a>(
        &'a self,
        _id: &'a Identity,
        _g: &'a HostGroup,
    ) -> BoxFut<'a, Result<GroupSnapshot, HostError>> {
        Box::pin(std::future::ready(Err(protocol(
            "bbc emits no group subjects (effective permissions)",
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
            "bbc has no ref-level read ACL (D18, §21.9)",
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

/// A listing row's identity: what a shift moves and a repeat repeats, not
/// its content (R111 review M1, M2).
pub(crate) trait RowKey {
    fn row_key(&self) -> Option<String>;
}

impl RowKey for WRepo {
    fn row_key(&self) -> Option<String> {
        norm_uuid(&self.uuid)
    }
}

impl RowKey for WPermRow {
    fn row_key(&self) -> Option<String> {
        let repo = norm_uuid(&self.repository.uuid)?;
        let user = norm_uuid(&self.user.as_ref()?.uuid)?;
        Some(format!("{repo} {user}"))
    }
}

impl RowKey for WPull {
    fn row_key(&self) -> Option<String> {
        Some(self.id.to_string())
    }
}

impl RowKey for WWorkspaceAccess {
    fn row_key(&self) -> Option<String> {
        norm_uuid(&self.workspace.uuid)
    }
}

/// The identities of a page's rows; a row without one is `Protocol`.
fn row_keys<T: RowKey>(path: &str, rows: &[T]) -> Result<Vec<String>, HostError> {
    rows.iter()
        .map(|r| {
            r.row_key()
                .ok_or_else(|| protocol(format!("{path}: a row without an identity")))
        })
        .collect()
}

/// R111 review M1: a row listed twice in one listing. Once the rows
/// counted equal `size`, a repeat means another row was never returned.
fn repeated(path: &str, key: &str) -> HostError {
    HostError::Transient {
        detail: format!(
            "{path}: row {key} {REPEATED} (offset paging shifted, or rows tied on the sort \
             key were ordered differently between pages; another row was not returned){RETRY}"
        ),
    }
}

/// Add a page's row identities to `listed`; any already there fails the
/// listing (see [`repeated`]).
fn no_repeats(path: &str, listed: &mut BTreeSet<String>, keys: &[String]) -> Result<(), HostError> {
    for k in keys {
        if !listed.insert(k.clone()) {
            return Err(repeated(path, k));
        }
    }
    Ok(())
}
