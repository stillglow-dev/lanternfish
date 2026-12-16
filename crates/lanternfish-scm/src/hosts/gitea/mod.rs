//! The Gitea adapter (design §2.2 table, §3.1, §4.2, §8, §12.1; research
//! §1.7). Forgejo shares the API and differs in the signature header.
//!
//! - **Inventory**: `/repos/search` paged in id order. The host's immutable
//!   repo id is the [`HostRepoId`]; the display name is `<host>/<full_name>`.
//!   Clone URLs are built from the configured origin and the validated
//!   `full_name`. The body's `clone_url` is never used, so a response cannot
//!   aim our credential at another origin (S7).
//! - **Refs**: tips come only from `ls-remote` through [`CodeHost::git_remote`]
//!   (S2). [`GiteaHost::list_refs_rest`] lists branches and tags over REST
//!   for diagnostics and contract tests, never as a tip source.
//! - **Permissions (repo-centric)**: the union of the site admins, the owner
//!   account (user-owned repos), the collaborators, the teams with the code
//!   unit at read or above (the repo's teams plus the org's owner/admin and
//!   all-repositories teams), and a pseudo-subject from the repo's private
//!   flag and the owner's visibility. Anything the adapter cannot decide
//!   grants nothing and sets `complete = false` (S5).
//! - **Permissions (user-centric)**: `/repos/search` impersonated with the
//!   `Sudo` header (never `?sudo=`), which needs a full-scope admin token
//!   [GT20]; only repos whose `permissions.pull` is true are granted.
//! - **Paging**: a short page does not end a listing (the server caps
//!   `limit` at `MAX_RESPONSE_ITEMS`); an empty page, or a page that brings
//!   no new ids (an endpoint that ignores paging), does. A failure mid-way,
//!   the page cap, or an `X-Total-Count` mismatch is an error, never a
//!   shorter list (a shorter list would be a false revocation).
//! - **Webhooks**: HMAC-SHA256 in `X-Gitea-Signature` (verified by
//!   [`crate::receiver`]); `push`, `create`, `delete` and `pull_request`
//!   hint refs and `repository` hints lifecycle, keyed by `repository.id`.

mod lookup;
pub mod wire;

use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde::de::DeserializeOwned;

use crate::caps::{HostCaps, HostKind, Transport as GitTransport};
use crate::cost::Cost;
use crate::cred::{CredKind, CredentialRecord, CredentialReport, IdentityRole, SecretRef};
use crate::error::{
    BucketId, Classified, HostError, Observation, RequestContext, ResourceRef, TokenScope, classify,
};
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
    HookPayload, SearchResp, WBranch, WHook, WOrg, WPull, WRepo, WTag, WTeam, WUser, parse_rfc3339,
    valid_name,
};

/// The REST budget bucket.
pub const BUCKET: &str = "rest";
/// The git transport bucket.
pub const GIT_BUCKET: &str = "git";

/// Webhook events we register (research §1.7: no member/visibility events).
pub const HOOK_EVENTS: [&str; 5] = ["push", "create", "delete", "repository", "pull_request"];

/// The token scope that allows `Sudo` and org-role answers [GT20].
pub const FULL_SCOPE: &str = "all";

/// A team subject id.
pub fn team_group(id: i64) -> String {
    format!("team:{id}")
}

/// An org-members subject id (public repos in private orgs).
pub fn org_group(org: &str) -> String {
    format!("org:{org}")
}

/// Adapter configuration.
#[derive(Debug, Clone)]
pub struct GiteaConfig {
    /// Public repos may be read without signing in. Set it only when the
    /// instance has `REQUIRE_SIGNIN_VIEW = false`; otherwise public repos
    /// map to [`Subject::NonRestricted`] (fail closed for anonymous).
    pub anonymous_public: bool,
    /// Requested page size (the server may return fewer).
    pub page_limit: u32,
    /// Pages per listing before the listing fails (never truncates).
    pub max_pages: u32,
    /// How long the site-admin list is reused across repo snapshots.
    pub admin_ttl: Duration,
}

impl Default for GiteaConfig {
    fn default() -> Self {
        Self {
            anonymous_public: false,
            page_limit: 50,
            max_pages: 2000,
            admin_ttl: Duration::from_secs(300),
        }
    }
}

/// A token the adapter may act with.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GiteaIdentity {
    pub secret: SecretRef,
    /// Declared token scopes (Gitea 1.19+ names; `all` = full scope).
    pub scopes: Vec<String>,
}

impl GiteaIdentity {
    pub fn token_scope(&self) -> TokenScope {
        scope_of(&self.scopes)
    }
}

fn scope_of(scopes: &[String]) -> TokenScope {
    if scopes.iter().any(|s| s == FULL_SCOPE) {
        TokenScope::Full
    } else if scopes.is_empty() {
        TokenScope::Unknown
    } else {
        TokenScope::Narrow
    }
}

/// Accounts with site-wide meaning (from `/admin/users`).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SiteAccounts {
    pub all: BTreeSet<String>,
    pub admins: BTreeSet<String>,
    pub restricted: BTreeSet<String>,
    /// login → the account's immutable numeric id. The adapter's grants
    /// and `Sudo` name logins, which can be renamed and reused; the
    /// daemon links principals to the id and translates through this.
    pub ids: BTreeMap<String, i64>,
    /// When the listing started (`None`: not read from the host). A
    /// snapshot naming its admins is dated no later than this, since the
    /// listing is reused for [`GiteaConfig::admin_ttl`] (review L-a,
    /// perm-freshness).
    pub read_at: Option<UnixMillis>,
}

/// A Gitea (or Forgejo) host.
#[derive(Debug)]
pub struct GiteaHost {
    id: HostId,
    caps: HostCaps,
    transport: Arc<dyn Transport>,
    identities: BTreeMap<IdentityId, GiteaIdentity>,
    cfg: GiteaConfig,
    accounts: Mutex<Option<(Instant, SiteAccounts)>>,
    throttle: crate::host::ThrottleSignals,
}

/// How far a repo is visible beyond its explicit grants.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Audience {
    None,
    NonRestricted,
    Public,
    Unknown,
}

/// Map the repo flag and the owner's visibility to (visibility, audience),
/// narrowest reading first.
fn audience(
    private: bool,
    internal: Option<bool>,
    owner_vis: Option<&str>,
) -> (Visibility, Audience) {
    if private {
        return (Visibility::Private, Audience::None);
    }
    match owner_vis {
        Some("public") if internal != Some(true) => (Visibility::Public, Audience::Public),
        Some("public") | Some("limited") => (Visibility::Limited, Audience::NonRestricted),
        Some("private") => (Visibility::Private, Audience::Unknown),
        _ if internal == Some(true) => (Visibility::Limited, Audience::NonRestricted),
        _ => (Visibility::Private, Audience::Unknown),
    }
}

/// Whether a team reads code: `Some(true|false)`, or `None` when the shape
/// does not say (grants nothing, marks the snapshot incomplete).
fn team_reads_code(t: &WTeam) -> Option<bool> {
    let perm = t.permission.as_deref();
    if matches!(perm, Some("owner") | Some("admin")) {
        return Some(true);
    }
    if let Some(m) = &t.units_map {
        return Some(match m.get("repo.code").map(String::as_str) {
            Some("read") | Some("write") | Some("admin") | Some("owner") => true,
            Some("none") | None => false,
            Some(_) => return None,
        });
    }
    match (&t.units, perm) {
        (Some(u), Some("read") | Some("write")) => Some(u.iter().any(|x| x == "repo.code")),
        (Some(_), Some("none")) => Some(false),
        _ => None,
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

fn split_full_name(w: &WRepo) -> Result<(String, String), HostError> {
    let (o, n) = w
        .full_name
        .split_once('/')
        .ok_or_else(|| protocol(format!("repo {}: bad full_name", w.id)))?;
    if !valid_name(o) || !valid_name(n) || o != w.owner.login || n != w.name || w.id <= 0 {
        return Err(protocol(format!(
            "repo {}: inconsistent or invalid name",
            w.id
        )));
    }
    Ok((o.to_string(), n.to_string()))
}

fn check_login(u: &WUser) -> Result<(), HostError> {
    if valid_name(&u.login) && u.id > 0 {
        Ok(())
    } else {
        Err(protocol(format!("user {}: invalid login", u.id)))
    }
}

impl GiteaHost {
    pub fn new(
        id: HostId,
        kind: HostKind,
        transport: Arc<dyn Transport>,
        identities: BTreeMap<IdentityId, GiteaIdentity>,
        cfg: GiteaConfig,
    ) -> Result<Self, HostError> {
        if !matches!(kind, HostKind::Gitea | HostKind::Forgejo) {
            return Err(protocol("GiteaHost serves gitea or forgejo only"));
        }
        if origin_of(transport.origin()).as_deref() != Some(transport.origin()) {
            return Err(protocol("transport origin must be a bare http(s) origin"));
        }
        if cfg.page_limit == 0 || cfg.max_pages == 0 {
            return Err(protocol("page_limit and max_pages must be positive"));
        }
        Ok(Self {
            id,
            caps: HostCaps::defaults(kind),
            transport,
            identities,
            cfg,
            accounts: Mutex::new(None),
            throttle: crate::host::ThrottleSignals::default(),
        })
    }

    fn ident(&self, id: &IdentityId) -> Result<&GiteaIdentity, HostError> {
        self.identities
            .get(id)
            .ok_or_else(|| HostError::CredentialFailure {
                identity: id.clone(),
                detail: "identity not configured for this host".into(),
            })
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

    /// Send one request with `secret`, classify the answer (design §3.1).
    /// `org_probe` marks org-role calls, where a narrow token gets
    /// "non-member" answers [GT20].
    async fn call_with(
        &self,
        secret: &SecretRef,
        scope: TokenScope,
        mut req: Request,
        ctx: RequestContext,
        sudo: Option<&str>,
        org_probe: bool,
    ) -> Result<Response, HostError> {
        let identity = match &ctx {
            RequestContext::SyncIdentity { identity }
            | RequestContext::Resource { identity, .. }
            | RequestContext::UserProbe { identity, .. }
            | RequestContext::Git { identity, .. }
            | RequestContext::SelfCheck { identity, .. } => identity.clone(),
        };
        let token = secret.resolve().map_err(|e| HostError::CredentialFailure {
            identity: identity.clone(),
            detail: e.to_string(),
        })?;
        req.headers.push((
            "Authorization".into(),
            HeaderValue::sensitive(format!("token {}", token.expose())),
        ));
        req.headers
            .push(("Accept".into(), HeaderValue::plain("application/json")));
        if let Some(u) = sudo {
            req.headers.push(("Sudo".into(), HeaderValue::sensitive(u)));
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
        let mut o = Observation::new(resp.status, ctx, endpoint);
        o.bucket = BucketId(BUCKET.into());
        o.token_scope = scope;
        o.non_member_answer = org_probe && matches!(resp.status, 403 | 404);
        o.retry_after = resp
            .header("retry-after")
            .and_then(crate::cost::parse_retry_after);
        match classify(self.caps.kind, &o) {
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
        id: &IdentityId,
        req: Request,
        ctx: RequestContext,
        sudo: Option<&str>,
        org_probe: bool,
    ) -> Result<Response, HostError> {
        let ident = self.ident(id)?;
        self.call_with(
            &ident.secret,
            ident.token_scope(),
            req,
            ctx,
            sudo,
            org_probe,
        )
        .await
    }

    fn paged_path(&self, path: &str, page: u32) -> String {
        let sep = if path.contains('?') { '&' } else { '?' };
        format!("{path}{sep}page={page}&limit={}", self.cfg.page_limit)
    }

    /// Collect a whole paged listing (module docs: paging rules).
    #[allow(clippy::too_many_arguments)]
    async fn collect<T>(
        &self,
        id: &IdentityId,
        path: &str,
        ctx: &RequestContext,
        sudo: Option<&str>,
        org_probe: bool,
        extract: fn(&Response, &str) -> Result<Vec<T>, HostError>,
        key: fn(&T) -> String,
    ) -> Result<Vec<T>, HostError> {
        let mut out = Vec::new();
        let mut seen = BTreeSet::new();
        let mut total: Option<usize> = None;
        for page in 1..=self.cfg.max_pages {
            let req = Request::get(self.paged_path(path, page));
            let resp = self.call(id, req, ctx.clone(), sudo, org_probe).await?;
            if page == 1 {
                total = resp
                    .header("x-total-count")
                    .and_then(|v| v.trim().parse().ok());
            }
            let items = extract(&resp, path)?;
            if items.is_empty() {
                return finish(out, total, path);
            }
            let mut fresh = false;
            for it in items {
                if seen.insert(key(&it)) {
                    fresh = true;
                    out.push(it);
                }
            }
            if !fresh {
                // The endpoint ignores paging and repeated page 1.
                return finish(out, total, path);
            }
        }
        Err(protocol(format!(
            "{path}: more than {} pages; refusing a partial listing",
            self.cfg.max_pages
        )))
    }

    fn meta(&self, w: &WRepo) -> Result<RepoMeta, HostError> {
        let (o, n) = split_full_name(w)?;
        check_login(&w.owner)?;
        let (visibility, _) = audience(w.private, w.internal, w.owner.visibility.as_deref());
        let default_branch = w
            .default_branch
            .as_deref()
            .map(|b| format!("refs/heads/{b}"))
            .filter(|r| valid_ref_name(r));
        let key = |i: i64| -> Result<RepoKey, HostError> {
            HostRepoId::new(i.to_string())
                .map(|r| RepoKey::new(self.id.clone(), r))
                .map_err(|e| protocol(e.to_string()))
        };
        Ok(RepoMeta {
            key: key(w.id)?,
            repo_id: format!("{}/{o}/{n}", self.id),
            clone_url: format!("{}/{o}/{n}.git", self.transport.origin()),
            default_branch,
            visibility,
            archived: w.archived,
            disabled: false,
            fork_of: match &w.parent {
                Some(p) if p.id > 0 => Some(key(p.id)?),
                _ => None,
            },
            repository_access_private: false,
            guest_audience: Default::default(),
            etag: None,
            updated_at: w
                .updated_at
                .as_deref()
                .and_then(parse_rfc3339)
                .map(UnixMillis),
        })
    }

    fn repo_id_num(repo: &HostRepoId) -> Result<i64, HostError> {
        repo.as_str()
            .parse::<i64>()
            .ok()
            .filter(|i| *i > 0)
            .ok_or_else(|| protocol(format!("gitea repo id {:?} is not numeric", repo.as_str())))
    }

    async fn repo_raw(&self, id: &IdentityId, repo: &HostRepoId) -> Result<WRepo, HostError> {
        let n = Self::repo_id_num(repo)?;
        let ctx = RequestContext::Resource {
            identity: id.clone(),
            resource: self.repo_ref(repo),
        };
        let resp = self
            .call(
                id,
                Request::get(format!("/api/v1/repositories/{n}")),
                ctx,
                None,
                false,
            )
            .await?;
        let w: WRepo = parse_json(&resp, "/api/v1/repositories/{id}")?;
        if w.id != n {
            return Err(protocol(format!("asked for repo {n}, got {}", w.id)));
        }
        split_full_name(&w)?;
        Ok(w)
    }

    /// Before and after every git exchange (R61 B2): repo `repo`, read by
    /// its id, still has the `owner/name` the clone URL is built from. Only
    /// a listing rewrites the stored URL, so after a rename or a transfer
    /// and a new repository under the old name, the URL serves another
    /// repository. Then `Transient` (naming no repository or ref), never a
    /// fetch; the next listing stores the new location. The URL is rebuilt
    /// as [`Self::meta`] builds it.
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
        let (o, n) = split_full_name(&w)?;
        if format!("{}/{o}/{n}.git", self.transport.origin()) != url {
            return Err(HostError::Transient {
                detail: "the git URL no longer names this repository; waiting for the next listing"
                    .into(),
            });
        }
        Ok(())
    }

    /// Whether `owner` is an org (`Some(org)`) or a user (`None`). A 404 is
    /// "a user" only with a full-scope token; a narrow token can get a 404
    /// for an org it may not see, which would silently drop every team.
    async fn org(&self, id: &IdentityId, owner: &str) -> Result<Option<WOrg>, HostError> {
        let ident = self.ident(id)?;
        let ctx = RequestContext::Resource {
            identity: id.clone(),
            resource: self.group_ref(&org_group(owner)),
        };
        match self
            .call(
                id,
                Request::get(format!("/api/v1/orgs/{owner}")),
                ctx,
                None,
                true,
            )
            .await
        {
            Ok(r) => {
                let o: WOrg = parse_json(&r, "/api/v1/orgs/{org}")?;
                if o.login() != Some(owner) {
                    return Err(protocol("org name mismatch"));
                }
                Ok(Some(o))
            }
            Err(HostError::ResourceGone { .. }) if ident.token_scope() == TokenScope::Full => {
                Ok(None)
            }
            Err(e) => Err(e),
        }
    }

    /// Site admins and restricted accounts from `/admin/users`, reused for
    /// [`GiteaConfig::admin_ttl`]. Restricted accounts are not covered by
    /// [`Subject::NonRestricted`]; the permission engine must exclude them
    /// when it expands that pseudo-subject.
    pub async fn site_accounts(&self, id: &IdentityId) -> Result<SiteAccounts, HostError> {
        if let Some((at, acc)) = self.accounts.lock().expect("account cache").as_ref()
            && at.elapsed() < self.cfg.admin_ttl
        {
            return Ok(acc.clone());
        }
        let ctx = RequestContext::SyncIdentity {
            identity: id.clone(),
        };
        let (started, read_at) = (Instant::now(), UnixMillis::now());
        let users = self
            .collect(
                id,
                "/api/v1/admin/users",
                &ctx,
                None,
                false,
                extract_users,
                user_key,
            )
            .await?;
        let mut acc = SiteAccounts {
            read_at: Some(read_at),
            ..SiteAccounts::default()
        };
        for u in users {
            if u.is_admin {
                acc.admins.insert(u.login.clone());
            }
            if u.restricted {
                acc.restricted.insert(u.login.clone());
            }
            if u.id > 0 {
                acc.ids.insert(u.login.clone(), u.id);
            }
            acc.all.insert(u.login);
        }
        *self.accounts.lock().expect("account cache") = Some((started, acc.clone()));
        Ok(acc)
    }

    /// Git credentials for `iid`: its token in the `Authorization`
    /// header (`token <t>`, accepted by Gitea's git HTTP), never in a URL
    /// (S7).
    pub fn git_cred(&self, iid: &IdentityId) -> Result<crate::gitx::GitCred, HostError> {
        let token =
            self.ident(iid)?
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
        Ok(crate::gitx::GitCred {
            authorization: Some(crate::cred::Secret::from_owned(format!(
                "token {}",
                token.expose()
            ))),
        })
    }

    /// The immutable id of the account that `login` names right now,
    /// read as that account (`GET /api/v1/user` with `Sudo`; needs the
    /// full-scope admin token, like user-centric sync). A caller that
    /// links principals by id reads it after a user listing to tell a
    /// renamed or reused login from the account it linked.
    pub async fn account_id_as(&self, iid: &IdentityId, login: &str) -> Result<i64, HostError> {
        if self.ident(iid)?.token_scope() != TokenScope::Full {
            return Err(HostError::CredentialFailure {
                identity: iid.clone(),
                detail: "sudo needs a full-scope admin token [GT20]".into(),
            });
        }
        if !valid_name(login) {
            return Err(protocol("invalid account name"));
        }
        let account = HostAccount {
            host: self.id.clone(),
            account: login.to_string(),
        };
        let ctx = RequestContext::UserProbe {
            identity: iid.clone(),
            principal: account.clone(),
            resource: ResourceRef::Account { account },
        };
        let r = self
            .call(iid, Request::get("/api/v1/user"), ctx, Some(login), false)
            .await?;
        let u: WUser = parse_json(&r, "/api/v1/user")?;
        check_login(&u)?;
        if u.login != login {
            return Err(protocol("sudo answered for another account"));
        }
        Ok(u.id)
    }

    /// Forget the cached site-account listing: the next
    /// [`GiteaHost::site_accounts`] reads it again. A caller that maps
    /// logins to ids reads it before and after a sweep and keeps only the
    /// logins whose id did not change in between.
    pub fn expire_site_accounts(&self) {
        *self.accounts.lock().expect("account cache") = None;
    }

    async fn list_repos_inner(
        &self,
        id: &Identity,
        page: Option<PageToken>,
    ) -> Result<Page<RepoMeta>, HostError> {
        let n: u32 = match page {
            None => 1,
            Some(p) => {
                p.0.parse()
                    .ok()
                    .filter(|n| *n >= 1)
                    .ok_or_else(|| protocol("bad page token"))?
            }
        };
        if n > self.cfg.max_pages {
            return Err(protocol("inventory page cap reached"));
        }
        let ctx = RequestContext::SyncIdentity {
            identity: id.id.clone(),
        };
        let path = self.paged_path("/api/v1/repos/search?sort=id&order=asc", n);
        let resp = self
            .call(&id.id, Request::get(path), ctx, None, false)
            .await?;
        let items = extract_search(&resp, "/api/v1/repos/search")?;
        if items.is_empty() {
            return Ok(Page {
                items: vec![],
                next: None,
            });
        }
        let items = items
            .iter()
            .map(|w| self.meta(w))
            .collect::<Result<_, _>>()?;
        Ok(Page {
            items,
            next: Some(PageToken((n + 1).to_string())),
        })
    }

    /// Branches and tags over REST: `(full ref name, commit id)`. For
    /// diagnostics and contract tests only; the reconciler never uses it.
    pub async fn list_refs_rest(
        &self,
        id: &Identity,
        repo: &HostRepoId,
    ) -> Result<Vec<(String, String)>, HostError> {
        let w = self.repo_raw(&id.id, repo).await?;
        let ctx = RequestContext::Resource {
            identity: id.id.clone(),
            resource: self.repo_ref(repo),
        };
        let base = format!("/api/v1/repos/{}", w.full_name);
        let branches: Vec<WBranch> = self
            .collect(
                &id.id,
                &format!("{base}/branches"),
                &ctx,
                None,
                false,
                extract_vec,
                |b: &WBranch| b.name.clone(),
            )
            .await?;
        let tags: Vec<WTag> = self
            .collect(
                &id.id,
                &format!("{base}/tags"),
                &ctx,
                None,
                false,
                extract_vec,
                |t: &WTag| t.name.clone(),
            )
            .await?;
        let mut out = Vec::new();
        for b in branches {
            out.push((format!("refs/heads/{}", b.name), b.commit.id));
        }
        for t in tags {
            let _ = &t.id;
            out.push((format!("refs/tags/{}", t.name), t.commit.sha));
        }
        out.retain(|(r, _)| valid_ref_name(r));
        out.sort();
        Ok(out)
    }

    async fn list_prs_inner(
        &self,
        id: &Identity,
        repo: &HostRepoId,
    ) -> Result<Page<PrMeta>, HostError> {
        let w = self.repo_raw(&id.id, repo).await?;
        let ctx = RequestContext::Resource {
            identity: id.id.clone(),
            resource: self.repo_ref(repo),
        };
        let path = format!("/api/v1/repos/{}/pulls?state=open", w.full_name);
        let pulls: Vec<WPull> = self
            .collect(
                &id.id,
                &path,
                &ctx,
                None,
                false,
                extract_vec,
                |p: &WPull| p.number.to_string(),
            )
            .await?;
        let items = pulls
            .into_iter()
            .filter_map(|p| {
                let source_ref = format!("refs/heads/{}", p.head.r#ref);
                valid_ref_name(&source_ref).then(|| PrMeta {
                    id: p.number.to_string(),
                    same_repo: matches!((&p.head.repo, &p.base.repo), (Some(h), Some(b)) if h.id == b.id && h.id == w.id),
                    source_ref,
                    updated_at: p.updated_at.as_deref().and_then(parse_rfc3339).map(UnixMillis),
                })
            })
            .collect();
        Ok(Page { items, next: None })
    }

    fn hook_path(&self, scope: &SubScope, full_name: Option<&str>) -> Result<String, HostError> {
        match (scope, full_name) {
            (SubScope::Repo(_), Some(f)) => Ok(format!("/api/v1/repos/{f}/hooks")),
            (SubScope::Group(org), _) if valid_name(org) => Ok(format!("/api/v1/orgs/{org}/hooks")),
            _ => Err(protocol("gitea hooks are per repo or per org")),
        }
    }

    async fn scope_full_name(
        &self,
        id: &IdentityId,
        scope: &SubScope,
    ) -> Result<Option<String>, HostError> {
        match scope {
            SubScope::Repo(r) => Ok(Some(self.repo_raw(id, r).await?.full_name)),
            _ => Ok(None),
        }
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
            .ok_or_else(|| protocol("gitea hooks require an HMAC secret"))?
            .resolve()
            .map_err(|e| protocol(format!("hook secret: {e}")))?;
        if secret.expose().is_empty() {
            return Err(protocol("hook secret is empty; refusing to register"));
        }
        let full = self.scope_full_name(&id.id, scope).await?;
        let path = self.hook_path(scope, full.as_deref())?;
        let body = serde_json::json!({
            "type": "gitea",
            "active": true,
            "branch_filter": "*",
            "events": HOOK_EVENTS,
            "config": {
                "url": target.url,
                "content_type": "json",
                "secret": secret.expose(),
            },
        });
        let mut req = Request::get(path);
        req.method = Method::Post;
        req.headers.push((
            "Content-Type".into(),
            HeaderValue::plain("application/json"),
        ));
        req.body = Some(serde_json::to_vec(&body).map_err(|e| protocol(e.to_string()))?);
        let resource = match scope {
            SubScope::Repo(r) => self.repo_ref(r),
            SubScope::Group(g) => self.group_ref(&org_group(g)),
            _ => unreachable!("hook_path refused other scopes"),
        };
        let ctx = RequestContext::Resource {
            identity: id.id.clone(),
            resource,
        };
        let org = matches!(scope, SubScope::Group(_));
        let resp = self.call(&id.id, req, ctx, None, org).await?;
        let h: WHook = parse_json(&resp, "hooks")?;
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
            .ok_or_else(|| protocol("subscription has no gitea hook id"))?;
        let full = match self.scope_full_name(&id.id, &sub.scope).await {
            Ok(f) => f,
            Err(HostError::ResourceGone { .. }) => return Ok(SubHealth::Missing),
            Err(e) => return Err(e),
        };
        let path = format!("{}/{hid}", self.hook_path(&sub.scope, full.as_deref())?);
        let resource = ResourceRef::Subscription {
            host: self.id.clone(),
            id: sub.id.clone(),
        };
        let ctx = RequestContext::Resource {
            identity: id.id.clone(),
            resource,
        };
        let org = matches!(sub.scope, SubScope::Group(_));
        let h: WHook = match self.call(&id.id, Request::get(path), ctx, None, org).await {
            Ok(r) => parse_json(&r, "hook")?,
            Err(HostError::ResourceGone { .. }) => return Ok(SubHealth::Missing),
            Err(e) => return Err(e),
        };
        if !h.active {
            return Ok(SubHealth::Disabled { by_host: false });
        }
        if let Some(want) = &sub.target_url
            && h.config.get("url") != Some(want)
        {
            return Ok(SubHealth::Degraded("hook points at another URL".into()));
        }
        if !h.events.iter().any(|e| e == "push") {
            return Ok(SubHealth::Degraded("hook does not send push events".into()));
        }
        Ok(SubHealth::Healthy)
    }

    async fn sync_perms_repo_inner(
        &self,
        id: &Identity,
        repo: &HostRepoId,
    ) -> Result<PermSnapshot, HostError> {
        let as_of = UnixMillis::now();
        let w = self.repo_raw(&id.id, repo).await?;
        let (owner, name) = split_full_name(&w)?;
        let ctx = RequestContext::Resource {
            identity: id.id.clone(),
            resource: self.repo_ref(repo),
        };
        let unit = AclUnit::Repo {
            repo: RepoKey::new(self.id.clone(), repo.clone()),
        };
        let mut subjects: BTreeSet<Subject> = BTreeSet::new();
        let mut lossy: BTreeSet<LossReason> = BTreeSet::new();

        let site = self.site_accounts(&id.id).await?;
        // Dated by the (possibly cached) admin listing, never after it.
        let as_of = site.read_at.map_or(as_of, |t| as_of.min(t));
        for a in site.admins {
            subjects.insert(Subject::Account(a));
        }
        let base = format!("/api/v1/repos/{owner}/{name}");
        let collaborators: Vec<WUser> = self
            .collect(
                &id.id,
                &format!("{base}/collaborators"),
                &ctx,
                None,
                false,
                extract_users,
                user_key,
            )
            .await?;
        for u in collaborators {
            subjects.insert(Subject::Account(u.login));
        }

        let org = self.org(&id.id, &owner).await?;
        let owner_vis = match &org {
            Some(o) => o.visibility.clone(),
            None => w.owner.visibility.clone(),
        };
        let (visibility, aud) = audience(w.private, w.internal, owner_vis.as_deref());
        match &org {
            None => {
                subjects.insert(Subject::Account(owner.clone()));
            }
            Some(_) => {
                let repo_teams: Vec<WTeam> = self
                    .collect(
                        &id.id,
                        &format!("{base}/teams"),
                        &ctx,
                        None,
                        true,
                        extract_vec,
                        team_key,
                    )
                    .await?;
                let org_ctx = RequestContext::Resource {
                    identity: id.id.clone(),
                    resource: self.group_ref(&org_group(&owner)),
                };
                let org_teams: Vec<WTeam> = self
                    .collect(
                        &id.id,
                        &format!("/api/v1/orgs/{owner}/teams"),
                        &org_ctx,
                        None,
                        true,
                        extract_vec,
                        team_key,
                    )
                    .await?;
                let mut teams: BTreeMap<i64, WTeam> = BTreeMap::new();
                for t in repo_teams {
                    teams.insert(t.id, t);
                }
                for t in org_teams {
                    let all = t.includes_all_repositories
                        || matches!(t.permission.as_deref(), Some("owner") | Some("admin"));
                    if all {
                        teams.entry(t.id).or_insert(t);
                    }
                }
                for t in teams.values() {
                    if t.id <= 0 {
                        return Err(protocol("team id"));
                    }
                    match team_reads_code(t) {
                        Some(true) => {
                            subjects.insert(Subject::Group(team_group(t.id)));
                        }
                        Some(false) => {}
                        None => {
                            lossy.insert(LossReason::Other("gitea_team_units_unknown".into()));
                        }
                    }
                }
            }
        }
        match aud {
            Audience::None => {}
            Audience::Public if self.cfg.anonymous_public => {
                subjects.insert(Subject::Anonymous);
            }
            Audience::Public | Audience::NonRestricted => {
                subjects.insert(Subject::NonRestricted);
            }
            Audience::Unknown => match &org {
                // A public repo in a private org: every org member reads it.
                Some(_) if !w.private && owner_vis.as_deref() == Some("private") => {
                    subjects.insert(Subject::Group(org_group(&owner)));
                }
                _ => {
                    lossy.insert(LossReason::Other("gitea_owner_visibility_unknown".into()));
                }
            },
        }
        let grants = subjects
            .into_iter()
            .map(|subject| Grant {
                subject,
                unit: unit.clone(),
                level: None,
                evidence_as_of: None,
            })
            .collect();
        Ok(PermSnapshot {
            scope: SnapshotScope::Repo {
                repo: RepoKey::new(self.id.clone(), repo.clone()),
            },
            as_of,
            granularity: Granularity::Repo,
            grants,
            visibility: Some(visibility),
            complete: lossy.is_empty(),
            lossy: lossy.into_iter().collect(),
            identity: id.id.clone(),
        })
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
        let login = &user.account.account;
        if !valid_name(login) {
            return Err(protocol("invalid account name"));
        }
        if ident.token_scope() != TokenScope::Full {
            return Err(HostError::CredentialFailure {
                identity: user.identity.clone(),
                detail: "sudo needs a full-scope admin token [GT20]".into(),
            });
        }
        let ctx = RequestContext::UserProbe {
            identity: user.identity.clone(),
            principal: user.account.clone(),
            resource: ResourceRef::Account {
                account: user.account.clone(),
            },
        };
        let repos: Vec<WRepo> = self
            .collect(
                &user.identity,
                "/api/v1/repos/search?sort=id&order=asc",
                &ctx,
                Some(login),
                false,
                extract_search,
                |r: &WRepo| r.id.to_string(),
            )
            .await?;
        let mut grants = BTreeSet::new();
        let mut lossy = BTreeSet::new();
        for w in &repos {
            let m = self.meta(w)?;
            match w.permissions {
                Some(p) if p.pull || p.admin => {
                    grants.insert(Grant {
                        subject: Subject::Account(login.clone()),
                        unit: AclUnit::Repo { repo: m.key },
                        level: None,
                        evidence_as_of: None,
                    });
                }
                Some(_) => {}
                None => {
                    lossy.insert(LossReason::Other("gitea_permissions_missing".into()));
                }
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
            complete: lossy.is_empty(),
            lossy: lossy.into_iter().collect(),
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
        let path = if let Some(t) = g.group.strip_prefix("team:") {
            let n: i64 = t
                .parse()
                .ok()
                .filter(|n| *n > 0)
                .ok_or_else(|| protocol("bad team id"))?;
            format!("/api/v1/teams/{n}/members")
        } else if let Some(o) = g.group.strip_prefix("org:").filter(|o| valid_name(o)) {
            format!("/api/v1/orgs/{o}/members")
        } else {
            return Err(protocol(format!("unknown gitea group {:?}", g.group)));
        };
        let ctx = RequestContext::Resource {
            identity: id.id.clone(),
            resource: self.group_ref(&g.group),
        };
        let users = self
            .collect(&id.id, &path, &ctx, None, true, extract_users, user_key)
            .await?;
        Ok(GroupSnapshot {
            group: g.clone(),
            members: users.into_iter().map(|u| u.login).collect(),
            as_of,
            complete: true,
        })
    }

    async fn validate_inner(&self, cred: &CredentialRecord) -> Result<CredentialReport, HostError> {
        let mut rejections = Vec::new();
        let mut warnings = Vec::new();
        if cred.host != self.id {
            rejections.push("credential belongs to another host".to_string());
        }
        if !matches!(
            cred.kind,
            CredKind::Pat | CredKind::HttpAccessToken | CredKind::ApiToken | CredKind::OAuth
        ) {
            rejections.push(format!("{:?} is not a Gitea API token", cred.kind));
        }
        let scope = scope_of(&cred.scopes);
        if !rejections.is_empty() {
            return Ok(CredentialReport {
                accepted: false,
                warnings,
                rejections,
                expires_at: cred.expires_at,
                scope_full: Some(scope == TokenScope::Full),
            });
        }
        let ctx = RequestContext::SyncIdentity {
            identity: cred.id.clone(),
        };
        let r = self
            .call_with(
                &cred.secret,
                scope,
                Request::get("/api/v1/user"),
                ctx,
                None,
                false,
            )
            .await?;
        let me: WUser = parse_json(&r, "/api/v1/user")?;
        check_login(&me)?;
        // Design §12.1: a probe that contradicts the declaration fails
        // registration. The adapter reads a 404 on `/orgs/{owner}` as
        // "user-owned" only under a full-scope token, so a declared `all`
        // must survive an admin listing and a self-sudo.
        if scope == TokenScope::Full {
            let probes = [
                (Request::get("/api/v1/admin/users?page=1&limit=1"), None),
                (Request::get("/api/v1/user"), Some(me.login.as_str())),
            ];
            for (req, sudo) in probes {
                let path = req.path_and_query.clone();
                let ctx = RequestContext::SyncIdentity {
                    identity: cred.id.clone(),
                };
                let res = self
                    .call_with(&cred.secret, scope, req, ctx, sudo, false)
                    .await;
                let ok = match res {
                    Ok(r) if sudo.is_some() => parse_json::<WUser>(&r, &path)
                        .map(|u| u.login == me.login)
                        .unwrap_or(false),
                    Ok(_) => true,
                    Err(HostError::CredentialFailure { .. })
                    | Err(HostError::ResourceGone { .. })
                    | Err(HostError::PrincipalRevoked { .. }) => false,
                    Err(e) => return Err(e),
                };
                if !ok {
                    rejections.push(format!(
                        "declared full scope, but the {} probe failed: the token is narrower than declared",
                        if sudo.is_some() { "sudo" } else { "admin" }
                    ));
                }
            }
            if !rejections.is_empty() {
                return Ok(CredentialReport {
                    accepted: false,
                    warnings,
                    rejections,
                    expires_at: cred.expires_at,
                    scope_full: Some(false),
                });
            }
        }
        if cred.role == IdentityRole::Sync {
            if !me.is_admin {
                warnings.push(
                    "sync identity is not a site admin: repo sweeps see only what it can read and sudo is unavailable".into(),
                );
            }
            if scope != TokenScope::Full {
                warnings.push(
                    "token is not full-scope: sudo and org-role answers are unreliable; treated as credential failures [GT20]".into(),
                );
            }
        }
        Ok(CredentialReport {
            accepted: true,
            warnings,
            rejections,
            expires_at: cred.expires_at,
            scope_full: Some(scope == TokenScope::Full),
        })
    }
}

fn finish<T>(out: Vec<T>, total: Option<usize>, path: &str) -> Result<Vec<T>, HostError> {
    match total {
        Some(t) if t != out.len() => Err(HostError::Transient {
            detail: format!(
                "{path}: listed {} of X-Total-Count {t} (changed while paging)",
                out.len()
            ),
        }),
        _ => Ok(out),
    }
}

fn extract_vec<T: DeserializeOwned>(r: &Response, path: &str) -> Result<Vec<T>, HostError> {
    parse_json(r, path)
}

fn extract_users(r: &Response, path: &str) -> Result<Vec<WUser>, HostError> {
    let v: Vec<WUser> = parse_json(r, path)?;
    for u in &v {
        check_login(u)?;
    }
    Ok(v)
}

fn extract_search(r: &Response, path: &str) -> Result<Vec<WRepo>, HostError> {
    let s: SearchResp = parse_json(r, path)?;
    if !s.ok {
        return Err(protocol(format!("{path}: ok=false")));
    }
    Ok(s.data)
}

fn user_key(u: &WUser) -> String {
    u.id.to_string()
}

fn team_key(t: &WTeam) -> String {
    t.id.to_string()
}

impl CodeHost for GiteaHost {
    fn id(&self) -> &HostId {
        &self.id
    }
    fn caps(&self) -> &HostCaps {
        &self.caps
    }
    fn cost(&self, op: &Op) -> Cost {
        match op {
            Op::Advertise | Op::Fetch => Cost::one(GIT_BUCKET, 1.0),
            _ => Cost::one(BUCKET, 1.0),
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
        Box::pin(async move { self.meta(&self.repo_raw(&id.id, key).await?) })
    }
    /// All open PRs (Gitea's pulls listing has no `since`; the watermark is
    /// ignored and the whole open set is returned).
    fn list_prs<'a>(
        &'a self,
        id: &'a Identity,
        repo: &'a HostRepoId,
        _since: Option<Watermark>,
    ) -> BoxFut<'a, Result<Page<PrMeta>, HostError>> {
        Box::pin(self.list_prs_inner(id, repo))
    }
    fn git_remote(&self, repo: &RepoMeta, _id: &Identity) -> Result<GitRemote, HostError> {
        let origin = self.transport.origin();
        let rest = repo
            .clone_url
            .strip_prefix(origin)
            .and_then(|r| r.strip_prefix('/'))
            .and_then(|r| r.strip_suffix(".git"))
            .ok_or_else(|| protocol("clone URL is not on this host's origin"))?;
        match rest.split_once('/') {
            Some((o, n)) if valid_name(o) && valid_name(n) => Ok(GitRemote {
                url: repo.clone_url.clone(),
                transport: GitTransport::Https,
            }),
            _ => Err(protocol("clone URL path is not owner/name")),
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
        let event_header = if self.caps.kind == HostKind::Forgejo {
            "x-forgejo-event"
        } else {
            "x-gitea-event"
        };
        let event = d
            .headers
            .iter()
            .find(|(n, _)| n.eq_ignore_ascii_case(event_header))
            .map(|(_, v)| v.trim().to_ascii_lowercase());
        let Some(event) = event else {
            return unparsed();
        };
        let refs = matches!(
            event.as_str(),
            "push" | "create" | "delete" | "pull_request"
        );
        let lifecycle = event == "repository";
        if !refs && !lifecycle {
            return vec![];
        }
        let Ok(p) = serde_json::from_slice::<HookPayload>(&d.body_prefix) else {
            return unparsed();
        };
        let Some(repo) = (p.repository.id > 0)
            .then(|| HostRepoId::new(p.repository.id.to_string()).ok())
            .flatten()
        else {
            return unparsed();
        };
        if lifecycle {
            vec![Hint::RepoLifecycle { repo }]
        } else {
            vec![Hint::Refs { repo }]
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
            "gitea has no ref-level read ACL (D18)",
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

    fn team(perm: &str, units: Option<&[&str]>, map: Option<&[(&str, &str)]>) -> WTeam {
        WTeam {
            id: 1,
            name: "t".into(),
            permission: Some(perm.into()),
            units: units.map(|u| u.iter().map(|s| s.to_string()).collect()),
            units_map: map.map(|m| {
                m.iter()
                    .map(|(k, v)| (k.to_string(), v.to_string()))
                    .collect()
            }),
            includes_all_repositories: false,
        }
    }

    #[test]
    fn team_code_unit_gates_read() {
        assert_eq!(team_reads_code(&team("owner", None, None)), Some(true));
        assert_eq!(
            team_reads_code(&team("read", None, Some(&[("repo.code", "read")]))),
            Some(true)
        );
        assert_eq!(
            team_reads_code(&team("read", None, Some(&[("repo.code", "none")]))),
            Some(false)
        );
        assert_eq!(
            team_reads_code(&team("read", None, Some(&[("repo.issues", "read")]))),
            Some(false)
        );
        assert_eq!(
            team_reads_code(&team("read", None, Some(&[("repo.code", "weird")]))),
            None
        );
        assert_eq!(
            team_reads_code(&team("read", Some(&["repo.code"]), None)),
            Some(true)
        );
        assert_eq!(
            team_reads_code(&team("read", Some(&["repo.issues"]), None)),
            Some(false)
        );
        assert_eq!(team_reads_code(&team("read", None, None)), None);
    }

    #[test]
    fn audience_is_narrowest_reading() {
        use Visibility as V;
        assert_eq!(
            audience(true, None, Some("public")),
            (V::Private, Audience::None)
        );
        assert_eq!(
            audience(false, None, Some("public")),
            (V::Public, Audience::Public)
        );
        assert_eq!(
            audience(false, Some(true), Some("public")),
            (V::Limited, Audience::NonRestricted)
        );
        assert_eq!(
            audience(false, None, Some("limited")),
            (V::Limited, Audience::NonRestricted)
        );
        assert_eq!(
            audience(false, None, Some("private")),
            (V::Private, Audience::Unknown)
        );
        assert_eq!(audience(false, None, None), (V::Private, Audience::Unknown));
        assert_eq!(
            audience(false, None, Some("bogus")),
            (V::Private, Audience::Unknown)
        );
    }
}
