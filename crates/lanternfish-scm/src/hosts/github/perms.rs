//! Repo-centric and user-centric permissions (`scm-github.md` §7).
//!
//! - **Repo-centric** (§7.2): GitHub's own answer, the collaborator listing
//!   (F26), bracketed by two repository reads because the listing does not
//!   carry the repository id (§4.4 rule 2). The listing is read with
//!   `affiliation=all` and **no `permission` parameter** (R2: its matching
//!   rule is undocumented, F66); a row grants `Account(id)` only when
//!   `permissions.pull` is true. No group subject is ever emitted.
//! - **Audience** (§7.3): public is `Anonymous` on cloud and
//!   `AllAuthenticated` on a server unless `anonymous_public` is set
//!   (OD6). Internal grants the owning organisation's members, read once
//!   per permission round and dated by that read (R4); members of the
//!   enterprise's other organisations are never granted, and the snapshot
//!   discloses it (`github_internal_audience`). Private grants rows only; a
//!   private repo with no granting row is `github_empty_effective`.
//! - **User-centric** (§7.5): the user's own token, which must answer
//!   `GET /user` as the bound account every round. App mode lists the
//!   sync App's installation per organisation; PAT mode lists
//!   `/user/repos` filtered to the pinned organisations. A listed repo the
//!   inventory does not know is a discovery hint, never a grant. Each call
//!   is charged to that user's own hourly cap.
//! - **Deny evidence** (§7.6): private repos only, complete listings only,
//!   and nothing at all while `user_listing_denies` is off (the default,
//!   R9).

use std::collections::BTreeSet;
use std::time::Duration;

use crate::error::{BucketId, HostError, RequestContext, ResourceRef};
use crate::host::{Identity, UserCredHandle};
use crate::http::Request;
use crate::model::{
    AclUnit, Grant, Granularity, HostRepoId, IdentityId, LossReason, PermSnapshot, RepoKey,
    SnapshotScope, Subject, UnixMillis, Visibility,
};

use super::wire::{WCollaborator, WMember, WPerms, WRepo, WUser, WUserInstallationRepos};
use super::{
    Auth, COLLAB, Deployment, Flags, GhCred, GhRole, GitHubHost, InternalAudience, PLAIN,
    USER_REST, canonical_id, parse_json, protocol,
};

/// Loss reasons this adapter writes (`LossReason::Other`).
pub mod loss {
    /// A private repo whose collaborator listing has no granting row.
    pub const EMPTY_EFFECTIVE: &str = "github_empty_effective";
    /// A collaborator or user-listing row without `permissions`.
    pub const PERMISSIONS_MISSING: &str = "github_permissions_missing";
    /// An internal repo: members of the enterprise's other organisations
    /// (and, in `listed` mode, the owning organisation's) are not granted.
    pub const INTERNAL_AUDIENCE: &str = "github_internal_audience";
    /// The owning organisation's member list could not be read (403/404):
    /// the internal repo fell back to the listed rows.
    pub const MEMBERS_UNREADABLE: &str = "github_members_unreadable";
    /// A user listing named a repo the inventory does not know.
    pub const UNKNOWN_LISTED: &str = "github_unknown_listed";
    /// A user listing answered `X-GitHub-SSO: partial-results` (F45).
    pub const SSO_PARTIAL: &str = "github_sso_partial";
    /// A user listing of one organisation was refused (403/404): nothing of
    /// that organisation is granted.
    pub const ORG_REFUSED: &str = "github_org_refused";
    /// A user listing's rows disagree with its `total_count`.
    pub const COUNT_MISMATCH: &str = "github_count_mismatch";
}

/// How long a member list may serve a round that was never closed with
/// [`GitHubHost::begin_perm_round`] (a backstop; R4 dates snapshots by the
/// read either way) [T].
pub const MEMBERS_MAX_AGE: Duration = Duration::from_secs(15 * 60);

/// One organisation's member list for the current round.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct MemberList {
    /// When the read started (the snapshot `as_of` bound, R4).
    pub read_at: i64,
    /// `None`: the list was refused (403/404) this round.
    pub ids: Option<BTreeSet<i64>>,
}

/// A user listing, all pages.
struct UserRows {
    rows: Vec<WRepo>,
    sso_partial: bool,
    count_mismatch: bool,
}

fn sso_partial(r: &crate::http::Response) -> bool {
    r.header("x-github-sso")
        .is_some_and(|v| v.to_ascii_lowercase().contains("partial-results"))
}

fn other(reason: &str) -> LossReason {
    LossReason::Other(reason.into())
}

impl GitHubHost {
    /// Start a permission round: member lists of the last round are dropped
    /// and read again on first use (R4). The daemon calls this once per
    /// round, before the first `sync_perms_repo`.
    pub fn begin_perm_round(&self) {
        self.members.lock().expect("members").clear();
    }

    /// Repo ids that user listings named but the inventory does not know,
    /// since the last call (discovery hints; never grants).
    pub fn take_discovered(&self) -> BTreeSet<HostRepoId> {
        std::mem::take(&mut *self.discovered.lock().expect("discovered"))
            .into_iter()
            .filter_map(|i| HostRepoId::new(i.to_string()).ok())
            .collect()
    }

    /// Whether user listings count as deny evidence (§7.6, off by default).
    pub fn user_listing_denies(&self) -> bool {
        self.cfg.user_listing_denies
    }

    /// The delegated identity bound to GitHub account `account` (a
    /// canonical numeric id), if one is configured.
    pub fn user_identity(&self, account: &str) -> Option<IdentityId> {
        let want = canonical_id(account)?;
        self.identities
            .iter()
            .find(|(_, i)| i.role == GhRole::User && i.account_id == Some(want as u64))
            .map(|(k, _)| k.clone())
    }

    /// Charge one call to a delegated user's own cap (§7.5).
    fn charge_user(&self, iid: &IdentityId) -> Result<(), HostError> {
        let now = self.clock.now();
        let hour = 3_600_000i64;
        let mut all = self.user_calls.lock().expect("user calls");
        let q = all.entry(iid.clone()).or_default();
        while q.front().is_some_and(|t| *t <= now - hour) {
            q.pop_front();
        }
        if q.len() >= self.cfg.user_calls_per_hour as usize {
            let wait = q.front().map_or(hour, |t| (t + hour - now).max(1000));
            return Err(HostError::Throttled {
                retry_after: Some(Duration::from_millis(wait as u64)),
                bucket: BucketId(format!("{USER_REST}:{}", iid.0)),
            });
        }
        q.push_back(now);
        Ok(())
    }

    pub(super) fn org_ref(&self, org: usize) -> ResourceRef {
        ResourceRef::Group {
            host: self.id.clone(),
            group: format!("org:{}", self.cfg.orgs[org].id),
        }
    }

    /// The members of organisation `org` for this round (§7.3, R4): the
    /// time the read started and the ids, or `None` when the list was
    /// refused (403/404). Read once per round; a rate limit or any other
    /// failure fails the caller (never a fallback).
    pub async fn org_members(
        &self,
        id: &Identity,
        org: usize,
    ) -> Result<(UnixMillis, Option<BTreeSet<i64>>), HostError> {
        self.require_sync(&id.id)?;
        if org >= self.cfg.orgs.len() {
            return Err(protocol("organisation index"));
        }
        let now = self.clock.now();
        if let Some(m) = self.members.lock().expect("members").get(&org)
            && now - m.read_at <= super::ms(MEMBERS_MAX_AGE)
        {
            return Ok((UnixMillis(m.read_at), m.ids.clone()));
        }
        let read_at = now;
        let path = self.path(&format!("/orgs/{}/members", self.cfg.orgs[org].login));
        let ctx = RequestContext::Resource {
            identity: id.id.clone(),
            resource: self.org_ref(org),
        };
        let flags = Flags {
            perm_endpoint: true,
            ..PLAIN
        };
        let ids = match self
            .collect::<WMember>(
                Auth::Org(id.id.clone(), org),
                &path,
                &[("role", "all".to_string())],
                &ctx,
                flags,
            )
            .await
        {
            Ok(rows) => {
                let mut ids = BTreeSet::new();
                for m in rows {
                    if m.id <= 0 {
                        return Err(protocol(format!("{path}: member id {}", m.id)));
                    }
                    if !ids.insert(m.id) {
                        return Err(HostError::Transient {
                            detail: format!("{path}: member listed twice; retry"),
                        });
                    }
                }
                Some(ids)
            }
            Err(HostError::PermsUnreadable { .. }) => None,
            Err(e) => return Err(e),
        };
        self.members.lock().expect("members").insert(
            org,
            MemberList {
                read_at,
                ids: ids.clone(),
            },
        );
        Ok((UnixMillis(read_at), ids))
    }

    pub(super) async fn sync_perms_repo_inner(
        &self,
        id: &Identity,
        repo: &HostRepoId,
    ) -> Result<PermSnapshot, HostError> {
        self.require_sync(&id.id)?;
        let start = self.clock.now();
        // 1. The repository: id and owner echo, visibility V1.
        let m1 = self.get_repo_inner(id, repo).await?;
        let (rid, rec) = self.rec(repo)?;
        let o = &self.cfg.orgs[rec.org];
        // 2. Every collaborator (no `permission` parameter, R2).
        let path = self.path(&format!("/repos/{}/{}/collaborators", o.login, rec.name));
        let ctx = RequestContext::Resource {
            identity: id.id.clone(),
            resource: self.repo_ref(rid),
        };
        let rows: Vec<WCollaborator> = self
            .collect(
                Auth::Org(id.id.clone(), rec.org),
                &path,
                &[("affiliation", "all".to_string())],
                &ctx,
                COLLAB,
            )
            .await?;
        let mut seen = BTreeSet::new();
        let mut accounts = BTreeSet::new();
        let mut lossy = Vec::new();
        for r in &rows {
            if r.id <= 0 {
                return Err(protocol(format!("{path}: collaborator id {}", r.id)));
            }
            if !seen.insert(r.id) {
                return Err(HostError::Transient {
                    detail: format!("{path}: collaborator listed twice; retry"),
                });
            }
            match WPerms::reads(r.permissions.as_ref()) {
                Some(true) => {
                    accounts.insert(r.id);
                }
                Some(false) => {}
                None => {
                    let l = other(loss::PERMISSIONS_MISSING);
                    if !lossy.contains(&l) {
                        lossy.push(l);
                    }
                }
            }
        }
        // 3. The repository again: the same id (the read's echo check
        // already refuses another id; the compare below is a second
        // guard) and the same visibility, or the read is discarded. A
        // move answers with a redirect, which the read refuses.
        let m2 = self.get_repo_inner(id, repo).await?;
        if m2.repo_id != m1.repo_id || m2.visibility != m1.visibility {
            return Err(HostError::Transient {
                detail: format!(
                    "github repo {rid}: id or visibility changed during the collaborator read; read again"
                ),
            });
        }
        // 4. The audience of §7.3.
        let mut as_of = start;
        let mut audience = None;
        match m1.visibility {
            Visibility::Public => {
                audience = Some(
                    if self.cfg.deployment == Deployment::Cloud || self.cfg.anonymous_public {
                        Subject::Anonymous
                    } else {
                        Subject::AllAuthenticated
                    },
                );
            }
            Visibility::Internal => {
                lossy.push(other(loss::INTERNAL_AUDIENCE));
                if self.cfg.internal_audience == InternalAudience::OwningOrg {
                    let (read_at, ids) = self.org_members(id, rec.org).await?;
                    match ids {
                        Some(ids) => {
                            accounts.extend(ids);
                            as_of = as_of.min(read_at.0);
                        }
                        None => lossy.push(other(loss::MEMBERS_UNREADABLE)),
                    }
                }
            }
            // The parser never yields `Limited` for GitHub; treat any
            // non-public, non-internal value as private (rows only).
            Visibility::Private | Visibility::Limited => {
                if accounts.is_empty() {
                    lossy.push(other(loss::EMPTY_EFFECTIVE));
                }
            }
        }
        let unit = AclUnit::Repo {
            repo: m1.key.clone(),
        };
        let mut subjects: BTreeSet<Subject> = accounts
            .into_iter()
            .map(|a| Subject::Account(a.to_string()))
            .collect();
        subjects.extend(audience);
        Ok(PermSnapshot {
            scope: SnapshotScope::Repo {
                repo: m1.key.clone(),
            },
            as_of: UnixMillis(as_of),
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
            visibility: Some(m1.visibility),
            complete: lossy.is_empty(),
            lossy,
            identity: id.id.clone(),
        })
    }

    /// All pages of a user listing, charged to the user's cap. `envelope`:
    /// the installation form (`total_count`, `repositories`).
    async fn user_rows(
        &self,
        iid: &IdentityId,
        path: &str,
        params: &[(&str, String)],
        ctx: &RequestContext,
        envelope: bool,
    ) -> Result<UserRows, HostError> {
        let mut out = UserRows {
            rows: Vec::new(),
            sso_partial: false,
            count_mismatch: false,
        };
        let mut total: Option<u64> = None;
        let mut page = 1u64;
        loop {
            self.charge_user(iid)?;
            let (resp, has_next) = self
                .page(Auth::Own(iid.clone()), path, params, page, ctx, PLAIN)
                .await?;
            out.sso_partial |= sso_partial(&resp);
            let rows = if envelope {
                let b: WUserInstallationRepos = parse_json(&resp, path)?;
                let t = b
                    .total_count
                    .ok_or_else(|| protocol(format!("{path}: total_count missing")))?;
                if total.is_some_and(|x| x != t) {
                    out.count_mismatch = true;
                }
                total = Some(t);
                b.repositories
                    .ok_or_else(|| protocol(format!("{path}: repositories missing")))?
            } else {
                parse_json::<Vec<WRepo>>(&resp, path)?
            };
            if rows.len() > self.cfg.per_page as usize {
                return Err(protocol(format!("{path}: page larger than asked")));
            }
            if has_next && rows.is_empty() {
                return Err(protocol(format!("{path}: empty page that is not the last")));
            }
            out.rows.extend(rows);
            if !has_next {
                if total.is_some_and(|t| t != out.rows.len() as u64) {
                    out.count_mismatch = true;
                }
                return Ok(out);
            }
            page += 1;
        }
    }

    pub(super) async fn sync_perms_user_inner(
        &self,
        user: &UserCredHandle,
    ) -> Result<PermSnapshot, HostError> {
        let start = self.clock.now();
        let iid = &user.identity;
        let cred_failure = |detail: &str| HostError::CredentialFailure {
            identity: iid.clone(),
            detail: detail.to_string(),
        };
        if user.account.host != self.id {
            return Err(protocol("account belongs to another host"));
        }
        let account = canonical_id(&user.account.account)
            .ok_or_else(|| protocol("github accounts are canonical numeric user ids"))?;
        let ident = self.ident(iid)?;
        if ident.role != GhRole::User || ident.cred != GhCred::UserToken {
            return Err(cred_failure(
                "user-centric sync needs the user's own delegated token; GitHub.com has no impersonation",
            ));
        }
        if ident.account_id != Some(account as u64) {
            return Err(cred_failure(
                "delegated token is not bound to this account (account id)",
            ));
        }
        let app = matches!(self.ident(&self.sync)?.cred, GhCred::App { .. });
        // Installations are resolved by the sync App, never with a user
        // token.
        let installs: Vec<i64> = if app {
            let m = self.installations.lock().expect("installations").clone();
            (0..self.cfg.orgs.len())
                .map(|i| {
                    m.get(&i).copied().ok_or_else(|| HostError::Transient {
                        detail: format!(
                            "github installation of {:?} not resolved yet; waiting for the inventory",
                            self.cfg.orgs[i].login
                        ),
                    })
                })
                .collect::<Result<_, _>>()?
        } else {
            Vec::new()
        };
        // Each round the token must still answer as the bound account.
        let ctx = RequestContext::SyncIdentity {
            identity: iid.clone(),
        };
        self.charge_user(iid)?;
        let r = self
            .call(
                Auth::Own(iid.clone()),
                Request::get(self.path("/user")),
                ctx.clone(),
                PLAIN,
                &[],
            )
            .await?;
        let me: WUser = parse_json(&r, "GET /user")?;
        if me.id != account {
            return Err(cred_failure(
                "delegated token answers for another account; refusing its listing",
            ));
        }
        let recs = self.recs.lock().expect("recs").clone();
        let mut grants = BTreeSet::new();
        let mut seen = BTreeSet::new();
        let (mut unknown, mut refused, mut missing, mut sso, mut mismatch) =
            (false, false, false, false, false);
        // (organisation the rows must belong to, or None: filter by owner)
        let mut listings: Vec<(Option<usize>, UserRows)> = Vec::new();
        if app {
            for (org, inst) in installs.into_iter().enumerate() {
                let path = self.path(&format!("/user/installations/{inst}/repositories"));
                let lctx = RequestContext::Resource {
                    identity: iid.clone(),
                    resource: self.org_ref(org),
                };
                match self.user_rows(iid, &path, &[], &lctx, true).await {
                    Ok(rows) => listings.push((Some(org), rows)),
                    // The user's own token is refused the organisation's
                    // installation (403) or cannot see it (404): nothing of
                    // that organisation is granted (its earlier user-scope
                    // grants are retracted at once), and the snapshot is
                    // incomplete, so never deny evidence.
                    Err(HostError::ResourceGone { .. } | HostError::PermsUnreadable { .. }) => {
                        refused = true;
                    }
                    Err(e) => return Err(e),
                }
            }
        } else {
            let path = self.path("/user/repos");
            let params = [
                (
                    "affiliation",
                    "owner,collaborator,organization_member".to_string(),
                ),
                ("sort", "created".to_string()),
                ("direction", "asc".to_string()),
            ];
            listings.push((
                None,
                self.user_rows(iid, &path, &params, &ctx, false).await?,
            ));
        }
        for (want_org, l) in listings {
            sso |= l.sso_partial;
            mismatch |= l.count_mismatch;
            for w in &l.rows {
                if w.id <= 0 {
                    return Err(protocol(format!("user listing: repository id {}", w.id)));
                }
                if !seen.insert(w.id) {
                    return Err(HostError::Transient {
                        detail: "user listing: repository listed twice; retry".into(),
                    });
                }
                let owner = w.owner.as_ref().map(|a| a.id).unwrap_or(0);
                let org = match (want_org, self.org_index_of_owner(owner)) {
                    (Some(want), Some(got)) if want == got => got,
                    (Some(_), _) => {
                        return Err(protocol(
                            "user installation listing: a row outside its organisation",
                        ));
                    }
                    // `/user/repos` spans every owner: keep the pinned ones.
                    (None, Some(got)) => got,
                    (None, None) => continue,
                };
                match recs.get(&w.id) {
                    Some(rec) if rec.org == org => {
                        let Some(reads) = WPerms::reads(w.permissions.as_ref()) else {
                            missing = true;
                            continue;
                        };
                        if reads {
                            grants.insert(Grant {
                                subject: Subject::Account(account.to_string()),
                                unit: AclUnit::Repo {
                                    repo: RepoKey::new(
                                        self.id.clone(),
                                        HostRepoId::new(w.id.to_string())
                                            .map_err(|e| protocol(e.to_string()))?,
                                    ),
                                },
                                level: None,
                                evidence_as_of: None,
                            });
                        }
                    }
                    _ => {
                        unknown = true;
                        self.discovered.lock().expect("discovered").insert(w.id);
                    }
                }
            }
        }
        let lossy: Vec<LossReason> = [
            (unknown, loss::UNKNOWN_LISTED),
            (refused, loss::ORG_REFUSED),
            (missing, loss::PERMISSIONS_MISSING),
            (sso, loss::SSO_PARTIAL),
            (mismatch, loss::COUNT_MISMATCH),
        ]
        .into_iter()
        .filter(|(on, _)| *on)
        .map(|(_, r)| other(r))
        .collect();
        Ok(PermSnapshot {
            scope: SnapshotScope::User {
                account: user.account.clone(),
            },
            as_of: UnixMillis(start),
            granularity: Granularity::Repo,
            grants: grants.into_iter().collect(),
            visibility: None,
            complete: lossy.is_empty(),
            lossy,
            identity: iid.clone(),
        })
    }
}

/// A repo's current repo-scope grants, as the store holds them.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RepoGrants {
    pub repo: RepoKey,
    /// The repo's visibility in the store.
    pub visibility: Visibility,
    /// `as_of` of the current repo-scope snapshot.
    pub as_of: UnixMillis,
    pub subjects: Vec<Subject>,
}

/// Deny evidence from a complete user listing (§7.6): repo-scope grants
/// naming this account on **private** repos the listing omits. The caller
/// turns each into a suspension (never a deletion). Nothing at all while
/// `user_listing_denies` is off (the default, R9), and nothing from an
/// incomplete listing. Never evidence: an internal or public repo (their
/// readers include people with no explicit grant, F32), a repo of another
/// host, a grant whose snapshot is newer than the listing.
pub fn deny_evidence(
    host: &GitHubHost,
    user: &PermSnapshot,
    current: &[RepoGrants],
) -> Vec<RepoKey> {
    let SnapshotScope::User { account } = &user.scope else {
        return vec![];
    };
    if !host.cfg.user_listing_denies || !user.complete || account.host != host.id {
        return vec![];
    }
    let subject = Subject::Account(account.account.clone());
    let listed: BTreeSet<&AclUnit> = user.grants.iter().map(|g| &g.unit).collect();
    current
        .iter()
        .filter(|g| {
            g.repo.host == account.host
                && g.visibility == Visibility::Private
                && g.as_of.0 <= user.as_of.0
                && g.subjects.contains(&subject)
                && !listed.contains(&AclUnit::Repo {
                    repo: g.repo.clone(),
                })
        })
        .map(|g| g.repo.clone())
        .collect()
}
