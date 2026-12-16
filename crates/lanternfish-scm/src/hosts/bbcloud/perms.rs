//! Repo-centric and user-centric permissions (design §21.4, §21.5).
//!
//! - **Repo-centric**: the host's **effective** permission endpoints, which
//!   already fold in group and project access [BC6], so no group subject is
//!   ever emitted. The bulk sweep ([`BbcHost::sweep_perms`]) is one paged
//!   listing per workspace, all-or-nothing: any failed page, anomaly or
//!   refused row fails every snapshot of that workspace (S4). The per-repo
//!   endpoint serves `sync_perms_repo` (new `pending` repos, project
//!   moves). `read`, `write` and `admin` grant `Account(user.uuid)`;
//!   `none` grants nothing; anything else is `Protocol`. A public repo also
//!   grants `Anonymous`, dated no later than the listing row it came from.
//!   A private repo with no granting row is suspicious (its admins should
//!   appear) and is committed incomplete (`empty_effective`), granting
//!   nothing.
//! - **User-centric**: the user's own delegated OAuth token lists the
//!   private repos of each configured workspace **without** `role` (which
//!   would mean explicit access only and drop group-derived repos). Each
//!   page is charged against that user's own hourly cap. The token must
//!   answer `/2.0/user` as the linked account first, so a token swapped
//!   between users can never carry one user's repos to another.

use std::collections::{BTreeMap, BTreeSet};

use crate::error::{BucketId, HostError, RequestContext, ResourceRef};
use crate::host::{Identity, UserCredHandle};
use crate::http::Request;
use crate::model::{
    AclUnit, Grant, Granularity, HostRepoId, IdentityId, LossReason, PermSnapshot, RepoKey,
    SnapshotScope, Subject, UnixMillis, Visibility,
};

use super::wire::{Paged, WPermRow, WRepo, WUser, encode, norm_uuid};
use super::{BbcHost, BbcRole, PERM, PLAIN, REPEATED, RETRY, USER_REST, parse_json, protocol};

/// Loss reasons this adapter writes (`LossReason::Other`).
pub mod loss {
    /// A private repo whose effective listing has no granting row.
    pub const EMPTY_EFFECTIVE: &str = "empty_effective";
    /// A user listing named a repo the inventory does not know.
    pub const UNKNOWN_LISTED: &str = "unknown_listed";
    /// A user listing of a configured workspace answered 403 or 404: the
    /// user lost access to it (or the token its scope). Nothing of that
    /// workspace is granted (fail closed), and the snapshot is incomplete.
    pub const WORKSPACE_REFUSED: &str = "workspace_refused";
}

/// The permission values that read (`none` is never a grant).
fn level_reads(p: &str) -> Option<bool> {
    match p {
        "read" | "write" | "admin" => Some(true),
        "none" => Some(false),
        _ => None,
    }
}

/// One workspace's bulk sweep (§21.4).
#[derive(Debug, Clone, PartialEq)]
pub struct WorkspaceSweep {
    /// One snapshot per known repo of the workspace that the last listing
    /// saw (and whose rows were all readable).
    pub snapshots: Vec<PermSnapshot>,
    /// Repos of the workspace with no snapshot: not seen by a listing in
    /// this process yet, or moved since. The sweep is not complete for them.
    pub skipped: Vec<HostRepoId>,
}

/// Rows of one repo: account uuid → reads.
type Rows = BTreeMap<String, bool>;

impl BbcHost {
    /// Charge one call to a delegated user's own cap (§21.5).
    pub(super) fn charge_user(&self, iid: &IdentityId) -> Result<(), HostError> {
        let now = UnixMillis::now().0;
        let hour = 3_600_000i64;
        let mut all = self.user_calls.lock().expect("user calls");
        let q = all.entry(iid.clone()).or_default();
        while q.front().is_some_and(|t| *t <= now - hour) {
            q.pop_front();
        }
        if q.len() >= self.cfg.user_calls_per_hour as usize {
            let wait = q.front().map_or(hour, |t| (t + hour - now).max(1000));
            return Err(HostError::Throttled {
                retry_after: Some(std::time::Duration::from_millis(wait as u64)),
                bucket: BucketId(format!("{USER_REST}:{}", iid.0)),
            });
        }
        q.push_back(now);
        Ok(())
    }

    /// Repo uuids that permission or user listings named but the inventory
    /// does not know, since the last call (discovery hints; never grants).
    pub fn take_discovered(&self) -> BTreeSet<String> {
        std::mem::take(&mut *self.discovered.lock().expect("discovered"))
    }

    /// Whether user listings count as deny evidence (§21.5, B3).
    pub fn user_listing_denies(&self) -> bool {
        self.cfg.user_listing_denies
    }

    /// The delegated identity whose token belongs to `account` (a
    /// normalised Bitbucket uuid), if one is configured.
    pub fn user_identity(&self, account: &str) -> Option<IdentityId> {
        let want = norm_uuid(account)?;
        self.identities
            .iter()
            .find(|(_, i)| {
                i.roles.contains(&BbcRole::User)
                    && i.account_uuid.as_deref().and_then(norm_uuid).as_deref() == Some(&want)
            })
            .map(|(k, _)| k.clone())
    }

    /// The uuid of configured workspace `i` if already resolved (user
    /// tokens never resolve workspaces: that is the inventory's job). A
    /// refused workspace fails closed: it is never listed with a user
    /// token, and the round commits no snapshot (R61 follow-up re-read).
    /// Every configured workspace's uuid is pinned or its pin refused, so
    /// reading one asks no lookup (R119's sizing runs only then).
    pub fn workspaces_resolved(&self) -> bool {
        (0..self.cfg.workspaces.len()).all(|i| self.is_refused(i) || self.ws_uuid_known(i).is_ok())
    }

    fn ws_uuid_known(&self, i: usize) -> Result<String, HostError> {
        if self.is_refused(i) {
            return Err(protocol(format!(
                "workspace {:?}: its pin was refused (see the operator log); \
                 it is not read until the configuration is fixed",
                self.cfg.workspaces.get(i).map_or("?", String::as_str)
            )));
        }
        self.ws_uuids
            .lock()
            .expect("ws")
            .get(i)
            .cloned()
            .flatten()
            .ok_or_else(|| HostError::Transient {
                detail: format!(
                    "bbc workspace {:?} not resolved yet; waiting for the inventory",
                    self.cfg.workspaces.get(i).map_or("?", String::as_str)
                ),
            })
    }

    pub(super) fn ws_ref(&self, ws_uuid: &str) -> ResourceRef {
        ResourceRef::Group {
            host: self.id.clone(),
            group: format!("workspace:{ws_uuid}"),
        }
    }

    /// Validate one permission row; returns (repo uuid, user uuid, reads).
    fn perm_row(&self, ws: usize, r: &WPermRow) -> Result<(String, String, bool), HostError> {
        let repo = norm_uuid(&r.repository.uuid)
            .ok_or_else(|| protocol("permission row: repository uuid"))?;
        let bad = |why: &str| protocol(format!("permission row for {repo}: {why}"));
        // The row's own workspace (`full_name` owner) must be the one asked.
        // A row without `full_name` is not refused (R154, R142 audit LOW-3:
        // the field is not known to be on every live row, and refusing it
        // would fail the whole workspace). The guard is the uuid-keyed
        // fold: a bulk row grants only on a repo whose inventory record is
        // in the asked workspace, and any other uuid becomes a discovery
        // hint (`sweep_perms_metered`); the per-repo paths refuse a row naming
        // another repository.
        if let Some(f) = &r.repository.full_name {
            let owner = f.split_once('/').map(|(o, _)| o);
            if !owner.is_some_and(|o| o.eq_ignore_ascii_case(&self.cfg.workspaces[ws])) {
                return Err(bad("row from another workspace"));
            }
        }
        let user = r
            .user
            .as_ref()
            .and_then(|u| norm_uuid(&u.uuid))
            .ok_or_else(|| bad("row without a user uuid"))?;
        let reads = level_reads(&r.permission)
            .ok_or_else(|| bad(&format!("unknown permission {:?}", r.permission)))?;
        Ok((repo, user, reads))
    }

    /// Fold validated rows into per-repo maps. The same (repo, user) pair
    /// twice is `Transient`, identical or not: once the rows counted equal
    /// `size`, a repeat means another row was never returned (R111 review
    /// M1; the listing refuses it first, this is the second guard).
    fn fold_rows(&self, ws: usize, rows: &[WPermRow]) -> Result<BTreeMap<String, Rows>, HostError> {
        let mut out: BTreeMap<String, Rows> = BTreeMap::new();
        for r in rows {
            let (repo, user, reads) = self.perm_row(ws, r)?;
            let m = out.entry(repo.clone()).or_default();
            if m.insert(user.clone(), reads).is_some() {
                return Err(HostError::Transient {
                    detail: format!(
                        "permission rows for {repo}: {user} {REPEATED} (a row may be missing){RETRY}"
                    ),
                });
            }
        }
        Ok(out)
    }

    /// One repo-scope snapshot from its rows and visibility.
    fn repo_snapshot(
        &self,
        uuid: &str,
        private: bool,
        rows: Option<&Rows>,
        as_of: UnixMillis,
        identity: &IdentityId,
    ) -> Result<PermSnapshot, HostError> {
        let key = RepoKey::new(
            self.id.clone(),
            HostRepoId::new(uuid).map_err(|e| protocol(e.to_string()))?,
        );
        let unit = AclUnit::Repo { repo: key.clone() };
        let mut subjects: BTreeSet<Subject> = rows
            .into_iter()
            .flatten()
            .filter(|(_, reads)| **reads)
            .map(|(u, _)| Subject::Account(u.clone()))
            .collect();
        let mut lossy = Vec::new();
        if private && subjects.is_empty() {
            // At least the repo's admins should appear: never "confirmed:
            // nobody" (§21.4).
            lossy.push(LossReason::Other(loss::EMPTY_EFFECTIVE.into()));
        }
        if !private {
            subjects.insert(Subject::Anonymous);
        }
        Ok(PermSnapshot {
            scope: SnapshotScope::Repo { repo: key },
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
            visibility: Some(if private {
                Visibility::Private
            } else {
                Visibility::Public
            }),
            complete: lossy.is_empty(),
            lossy,
            identity: identity.clone(),
        })
    }

    /// The bulk effective-permission sweep of configured workspace `ws`
    /// (§21.4): one snapshot per known repo of that workspace, or an error
    /// for all of them. Visibility comes from the last inventory listing,
    /// and each snapshot is dated no later than that listing's row.
    pub async fn sweep_perms(&self, id: &Identity, ws: usize) -> Result<WorkspaceSweep, HostError> {
        self.sweep_perms_metered(id, ws, &mut || Ok(())).await
    }

    /// R119: the row count of workspace `ws`'s effective-permission
    /// listing, from the `size` of one `pagelen=1` page: the sweep's size
    /// before it runs. `None` when the page carries no `size`, never the
    /// one row returned. `gate` is asked before each call, as in
    /// [`Self::sweep_perms_metered`] (and for the workspace's uuid when it
    /// is not resolved yet).
    pub async fn sweep_rows(
        &self,
        id: &Identity,
        ws: usize,
        gate: &mut (dyn FnMut() -> Result<(), HostError> + Send),
    ) -> Result<Option<u64>, HostError> {
        self.require(&id.id, BbcRole::Perms)?;
        if ws >= self.cfg.workspaces.len() {
            return Err(protocol("workspace index"));
        }
        if self.ws_uuid_known(ws).is_err() && !self.is_refused(ws) {
            gate()?;
        }
        let ws_uuid = self.ws_uuid(&id.id, ws).await?;
        let ctx = RequestContext::Resource {
            identity: id.id.clone(),
            resource: self.ws_ref(&ws_uuid),
        };
        let path = format!(
            "/2.0/workspaces/{}/permissions/repositories",
            encode(&ws_uuid)
        );
        gate()?;
        let url = Self::page_url(&path, &[("pagelen", "1".to_string())], 1);
        let resp = self.call(&id.id, Request::get(url), ctx, PERM, &[]).await?;
        let p: Paged<WPermRow> = parse_json(&resp, &path)?;
        if p.page.is_some_and(|n| n != 1) {
            return Err(protocol(format!("{path}: asked page 1")));
        }
        // Review L2: as strict as a sweep page. `values` must be there, and
        // `size` must agree with it and with `next` (more rows than this
        // page holds exactly when there is a next page).
        let Some(values) = p.values.as_ref() else {
            return Err(protocol(format!("{path}: page without values")));
        };
        let listed = values.len() as u64;
        if let Some(n) = p.size {
            if n < listed {
                return Err(protocol(format!("{path}: size below the rows returned")));
            }
            if (n > listed) != p.next.is_some() {
                return Err(protocol(format!("{path}: size and the next page disagree")));
            }
        }
        Ok(p.size)
    }

    /// [`Self::sweep_perms`], asking `gate` before every REST call it makes
    /// (each page, and the workspace's uuid when it is not resolved yet).
    /// An error from `gate` ends the sweep with that error before the call:
    /// the daemon charges the loop's budget there and stops a throttled or
    /// refused round (R78). Pages are numbered by the calls `gate` allowed.
    pub async fn sweep_perms_metered(
        &self,
        id: &Identity,
        ws: usize,
        gate: &mut (dyn FnMut() -> Result<(), HostError> + Send),
    ) -> Result<WorkspaceSweep, HostError> {
        self.require(&id.id, BbcRole::Perms)?;
        if ws >= self.cfg.workspaces.len() {
            return Err(protocol("workspace index"));
        }
        let start = UnixMillis::now();
        if self.ws_uuid_known(ws).is_err() && !self.is_refused(ws) {
            gate()?;
        }
        let ws_uuid = self.ws_uuid(&id.id, ws).await?;
        let ctx = RequestContext::Resource {
            identity: id.id.clone(),
            resource: self.ws_ref(&ws_uuid),
        };
        let path = format!(
            "/2.0/workspaces/{}/permissions/repositories",
            encode(&ws_uuid)
        );
        let params = [
            ("pagelen", self.cfg.page_len.to_string()),
            ("sort", "repository.created_on".to_string()),
        ];
        let mut first_size = None;
        let r = self
            .collect_gated_sized(
                &id.id,
                &path,
                &params,
                self.cfg.page_len,
                &ctx,
                PERM,
                gate,
                &mut first_size,
            )
            .await;
        if let Some(n) = first_size {
            self.keep_sweep_size(ws, n);
        }
        let rows: Vec<WPermRow> = r?;
        let by_repo = self.fold_rows(ws, &rows)?;
        let recs = self.recs.lock().expect("recs").clone();
        let mut snapshots = Vec::new();
        let mut skipped = Vec::new();
        for (uuid, rec) in recs.iter().filter(|(_, r)| r.ws == ws) {
            let (Some(private), Some(seen)) = (rec.private, rec.seen_at) else {
                skipped.push(HostRepoId::new(uuid.clone()).map_err(|e| protocol(e.to_string()))?);
                continue;
            };
            let as_of = UnixMillis(start.0.min(seen.0));
            snapshots.push(self.repo_snapshot(uuid, private, by_repo.get(uuid), as_of, &id.id)?);
        }
        // Rows for repos the inventory has not seen (created mid-sweep, or
        // in this workspace since a move): discovery hints, never grants.
        let mut d = self.discovered.lock().expect("discovered");
        for uuid in by_repo.keys() {
            match recs.get(uuid) {
                Some(r) if r.ws == ws => {}
                _ => {
                    d.insert(uuid.clone());
                }
            }
        }
        Ok(WorkspaceSweep { snapshots, skipped })
    }

    pub(super) async fn sync_perms_repo_inner(
        &self,
        id: &Identity,
        repo: &HostRepoId,
    ) -> Result<PermSnapshot, HostError> {
        self.sync_perms_repo_metered(id, repo, &mut || Ok(())).await
    }

    /// [`CodeHost::sync_perms_repo`], asking `gate` before each page of
    /// the repo's permission rows (R87, R78 review L3 i): the daemon
    /// charges its budget there, so a repo with many readers is metered
    /// page by page. An error from `gate` ends the sync before the call.
    ///
    /// [`CodeHost::sync_perms_repo`]: crate::hosts::CodeHost::sync_perms_repo
    pub async fn sync_perms_repo_metered(
        &self,
        id: &Identity,
        repo: &HostRepoId,
        gate: &mut (dyn FnMut() -> Result<(), HostError> + Send),
    ) -> Result<PermSnapshot, HostError> {
        self.require(&id.id, BbcRole::Perms)?;
        let as_of = UnixMillis::now();
        // Fresh visibility (and existence) from the inventory identity,
        // read after `as_of`: `Anonymous` is never older than the snapshot.
        let inv = Identity {
            id: self.inventory.clone(),
            host: self.id.clone(),
        };
        let meta = self.get_repo_inner(&inv, repo).await?;
        let (uuid, rec) = self.rec(repo)?;
        let ws_uuid = self.ws_uuid(&id.id, rec.ws).await?;
        let ctx = RequestContext::Resource {
            identity: id.id.clone(),
            resource: self.repo_ref(&uuid),
        };
        let path = format!(
            "/2.0/workspaces/{}/permissions/repositories/{}",
            encode(&ws_uuid),
            encode(&uuid)
        );
        let params = [("pagelen", self.cfg.page_len.to_string())];
        let rows: Vec<WPermRow> = self
            .collect_gated(&id.id, &path, &params, self.cfg.page_len, &ctx, PERM, gate)
            .await?;
        let mut by_repo = self.fold_rows(rec.ws, &rows)?;
        if by_repo.keys().any(|k| *k != uuid) {
            return Err(protocol(format!("{path}: a row names another repository")));
        }
        let private = meta.visibility != Visibility::Public;
        self.repo_snapshot(
            &uuid,
            private,
            by_repo.remove(&uuid).as_ref(),
            as_of,
            &id.id,
        )
    }

    /// R115 (mode R, L2): the inventory facts a rolling per-repo read needs
    /// for `repo`: its workspace index, `is_private` and when that listing
    /// row was read. `None` when the last listing gave no such row (a repo
    /// seeded at restart, or not listed): it is not read in mode R.
    pub fn listed_facts(&self, repo: &HostRepoId) -> Option<(usize, bool, UnixMillis)> {
        let (_, rec) = self.rec(repo).ok()?;
        Some((rec.ws, rec.private?, rec.seen_at?))
    }

    /// R115 mode R (design `bbc-multi-round-sweep.md` §3.2): one
    /// repository's effective permissions, read on their own across
    /// rounds. Unlike [`Self::sync_perms_repo_metered`] there is no
    /// `GetRepo`: visibility comes from the inventory's last listing row,
    /// as in the bulk sweep, and the snapshot is dated no later than that
    /// row (`as_of = min(read start, seen_at)`), so a privacy flip seen
    /// afterwards makes it stale instead of restoring old readers. `gate`
    /// is asked before every page and every boundary re-read (R111); an
    /// error from it ends the read before the call. A repo without listing
    /// facts ([`Self::listed_facts`]) is refused before any call. A 404 is
    /// the host's error (a per-repo failure for the caller), and a 200 with
    /// no rows on a private repo commits only the incomplete
    /// `empty_effective` snapshot (L3).
    pub async fn read_perms_repo(
        &self,
        id: &Identity,
        repo: &HostRepoId,
        gate: &mut (dyn FnMut() -> Result<(), HostError> + Send),
    ) -> Result<PermSnapshot, HostError> {
        self.require(&id.id, BbcRole::Perms)?;
        let start = UnixMillis::now();
        let (uuid, rec) = self.rec(repo)?;
        let (Some(private), Some(seen)) = (rec.private, rec.seen_at) else {
            return Err(HostError::Transient {
                detail: format!("bbc repo {uuid}: no listing row yet"),
            });
        };
        let ws_uuid = self.ws_uuid_known(rec.ws)?;
        let ctx = RequestContext::Resource {
            identity: id.id.clone(),
            resource: self.repo_ref(&uuid),
        };
        let path = format!(
            "/2.0/workspaces/{}/permissions/repositories/{}",
            encode(&ws_uuid),
            encode(&uuid)
        );
        let params = [("pagelen", self.cfg.page_len.to_string())];
        let rows: Vec<WPermRow> = self
            .collect_gated(&id.id, &path, &params, self.cfg.page_len, &ctx, PERM, gate)
            .await?;
        let mut by_repo = self.fold_rows(rec.ws, &rows)?;
        if by_repo.keys().any(|k| *k != uuid) {
            return Err(protocol(format!("{path}: a row names another repository")));
        }
        let as_of = UnixMillis(start.0.min(seen.0));
        self.repo_snapshot(
            &uuid,
            private,
            by_repo.remove(&uuid).as_ref(),
            as_of,
            &id.id,
        )
    }

    /// R115 mode R discovery (§3.2, S3): workspace `ws`'s repositories as
    /// the perms account lists them, once a pass. Returns the uuids the
    /// inventory does not hold for that workspace: discovery hints, never
    /// grants. `gate` is asked before every page and boundary re-read.
    pub async fn discover_repos(
        &self,
        id: &Identity,
        ws: usize,
        gate: &mut (dyn FnMut() -> Result<(), HostError> + Send),
    ) -> Result<BTreeSet<String>, HostError> {
        self.require(&id.id, BbcRole::Perms)?;
        if ws >= self.cfg.workspaces.len() {
            return Err(protocol("workspace index"));
        }
        let ws_uuid = self.ws_uuid_known(ws)?;
        let ctx = RequestContext::Resource {
            identity: id.id.clone(),
            resource: self.ws_ref(&ws_uuid),
        };
        let path = format!("/2.0/repositories/{}", encode(&ws_uuid));
        let params = [
            ("pagelen", self.cfg.page_len.to_string()),
            ("sort", "created_on".to_string()),
        ];
        let rows: Vec<WRepo> = self
            .collect_gated(&id.id, &path, &params, self.cfg.page_len, &ctx, PLAIN, gate)
            .await?;
        let recs = self.recs.lock().expect("recs").clone();
        let mut out = BTreeSet::new();
        for w in &rows {
            let uuid = norm_uuid(&w.uuid).ok_or_else(|| protocol("repo uuid"))?;
            if let Some(r) = &w.workspace
                && norm_uuid(&r.uuid).as_deref() != Some(ws_uuid.as_str())
            {
                return Err(protocol(format!("{path}: row from another workspace")));
            }
            match recs.get(&uuid) {
                Some(r) if r.ws == ws => {}
                _ => {
                    out.insert(uuid);
                }
            }
        }
        Ok(out)
    }

    pub(super) async fn sync_perms_user_inner(
        &self,
        user: &UserCredHandle,
    ) -> Result<PermSnapshot, HostError> {
        let as_of = UnixMillis::now();
        let iid = &user.identity;
        let cred_failure = |detail: &str| HostError::CredentialFailure {
            identity: iid.clone(),
            detail: detail.to_string(),
        };
        if user.account.host != self.id {
            return Err(protocol("account belongs to another host"));
        }
        let account = norm_uuid(&user.account.account)
            .filter(|u| *u == user.account.account)
            .ok_or_else(|| protocol("bbc accounts are normalised Bitbucket uuids"))?;
        let ident = self.ident(iid)?;
        if !ident.roles.contains(&BbcRole::User) {
            return Err(cred_failure(
                "user-centric sync needs the user's own delegated token; BBC has no impersonation",
            ));
        }
        if ident.account_uuid.as_deref().and_then(norm_uuid).as_deref() != Some(&account) {
            return Err(cred_failure(
                "delegated token is not bound to this account (account_uuid)",
            ));
        }
        // Workspaces are resolved by the inventory, never with a user token.
        let ws_uuids = (0..self.cfg.workspaces.len())
            .map(|i| self.ws_uuid_known(i))
            .collect::<Result<Vec<_>, _>>()?;
        // Each round the token must still answer as the linked account.
        let ctx = RequestContext::SyncIdentity {
            identity: iid.clone(),
        };
        let r = self
            .call(iid, Request::get("/2.0/user"), ctx.clone(), PLAIN, &[404])
            .await?;
        if r.status == 404 {
            return Err(cred_failure("/2.0/user answered 404 for a user token"));
        }
        let me: WUser = parse_json(&r, "/2.0/user")?;
        if norm_uuid(&me.uuid).as_deref() != Some(&account) {
            return Err(cred_failure(
                "delegated token answers for another account; refusing its listing",
            ));
        }
        let recs = self.recs.lock().expect("recs").clone();
        let mut grants = BTreeSet::new();
        let mut unknown = false;
        let mut refused = false;
        for (ws, ws_uuid) in ws_uuids.into_iter().enumerate() {
            let path = format!("/2.0/repositories/{}", encode(&ws_uuid));
            // No `role`: `role=member` means explicit access only and would
            // drop group-derived repos (§21.5). Public repos come from the
            // `Anonymous` grant, so only private ones are listed.
            let params = [
                ("q", "is_private=true".to_string()),
                ("pagelen", self.cfg.page_len.to_string()),
                ("sort", "created_on".to_string()),
            ];
            let lctx = RequestContext::Resource {
                identity: iid.clone(),
                resource: self.ws_ref(&ws_uuid),
            };
            let rows: Vec<WRepo> = match self
                .collect(iid, &path, &params, self.cfg.page_len, &lctx, PLAIN)
                .await
            {
                Ok(r) => r,
                // The user's own token is refused the workspace (403) or
                // cannot see it (404): positive evidence the user lost
                // access, not silence. That workspace grants nothing, so
                // the committed snapshot retracts its earlier user-scope
                // grants at once instead of letting them age (§21.5);
                // incomplete, so it is never deny evidence.
                Err(HostError::ResourceGone { .. } | HostError::PermsUnreadable { .. }) => {
                    refused = true;
                    continue;
                }
                Err(e) => return Err(e),
            };
            for w in &rows {
                let uuid = norm_uuid(&w.uuid).ok_or_else(|| protocol("repo uuid"))?;
                match &w.workspace {
                    Some(r) if norm_uuid(&r.uuid).as_deref() == Some(ws_uuid.as_str()) => {}
                    Some(_) => {
                        return Err(protocol(format!("{path}: row from another workspace")));
                    }
                    None => {
                        let owner = w.full_name.as_deref().and_then(|f| f.split_once('/'));
                        if !owner
                            .is_some_and(|(o, _)| o.eq_ignore_ascii_case(&self.cfg.workspaces[ws]))
                        {
                            return Err(protocol(format!("{path}: row from another workspace")));
                        }
                    }
                }
                if w.is_private == Some(false) {
                    // The filter was not applied to this row; public repos
                    // are covered by `Anonymous`, never by this listing.
                    continue;
                }
                match recs.get(&uuid) {
                    Some(r) if r.ws == ws => {
                        grants.insert(Grant {
                            subject: Subject::Account(account.clone()),
                            unit: AclUnit::Repo {
                                repo: RepoKey::new(
                                    self.id.clone(),
                                    HostRepoId::new(uuid.clone())
                                        .map_err(|e| protocol(e.to_string()))?,
                                ),
                            },
                            level: None,
                            evidence_as_of: None,
                        });
                    }
                    _ => {
                        unknown = true;
                        self.discovered.lock().expect("discovered").insert(uuid);
                    }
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
            complete: !unknown && !refused,
            lossy: [
                (unknown, loss::UNKNOWN_LISTED),
                (refused, loss::WORKSPACE_REFUSED),
            ]
            .into_iter()
            .filter(|(on, _)| *on)
            .map(|(_, r)| LossReason::Other(r.into()))
            .collect(),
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

/// Deny evidence from a complete user listing (§21.5): repo-scope grants
/// naming this account on **private** repos the listing omits. The caller
/// turns each into a suspension (never a deletion). Nothing when the
/// listing is incomplete or `user_listing_denies` is off. Not evidence: a
/// public repo (the listing asks for private ones only), a repo of another
/// host, and a grant whose snapshot is newer than the listing (the grant
/// may postdate it; the next round decides).
pub fn deny_evidence(host: &BbcHost, user: &PermSnapshot, current: &[RepoGrants]) -> Vec<RepoKey> {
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
