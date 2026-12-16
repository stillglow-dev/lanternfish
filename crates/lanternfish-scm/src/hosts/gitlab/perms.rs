//! Permissions (scm-gitlab.md GL§7). "Read" is GitLab's "View project
//! code" (O2).
//!
//! - **The read rule** ([`reads`], GL§7.1): the repository feature is not
//!   disabled, the account is active, and either its effective member level
//!   is a known level at or above `T` (15 from 18.7, else 20), or the code is
//!   public, or the code is internal and the account is not external.
//! - **Repo-centric** (`sync_perms_repo`, GL§7.3): `GET /projects/:id`
//!   then `members/all` (host-evaluated: inherited, invited and shared-group
//!   members, highest level per user). A row grants `Account(<user id>)`
//!   only when every condition holds; the public and internal paths become
//!   `Anonymous` and `NonExternalAuthenticated`. Anything the adapter cannot
//!   decide grants nothing and marks the snapshot incomplete.
//! - **User-centric** ([`GitLabHost::sync_user`], GL§7.4): account status
//!   first (no Sudo for a blocked, deactivated, locked or deleted account),
//!   then a Sudo echo check, then `GET /projects?min_access_level=T` under
//!   Sudo, of which only the ids are used (and the deletion markers, to
//!   skip a project pending deletion).
//! - **Internal path and deny evidence** ([`expand_internal`],
//!   [`deny_evidence`], GL§7.5, GL§7.7): pure functions the daemon calls.

use std::collections::{BTreeMap, BTreeSet};

use crate::error::{HostError, RequestContext};
use crate::host::{Identity, UserCredHandle};
use crate::http::Request;
use crate::model::{
    AclUnit, Grant, Granularity, GuestAudience, HostRepoId, IdentityId, LossReason, PermSnapshot,
    RepoKey, SnapshotScope, Subject, UnixMillis, Visibility,
};

use super::wire::{KNOWN_LEVELS, WListed, WMember, WUser, parse_date, parse_id};
use super::{
    F_API, F_MEMBERS, F_PROJECT_PERM, F_PROJECTS, GUEST_READS_FROM, GitLabHost, ReadStart,
    RepoGrants, SUDO_SCOPE, VisRead, check_keyset, cred_failure, parse_json, protocol,
};

/// The Guest level (F7).
const GUEST: i64 = 10;

/// Whether the Guest rule applies on this version (F7, D45.1): known and
/// at least [`GUEST_READS_FROM`], the version it was measured on.
pub fn guests_verified(v: Option<(u32, u32, u32)>) -> bool {
    v.is_some_and(|(a, b, _)| (a, b) >= GUEST_READS_FROM)
}

/// The members-only cells where a Guest reads the code (F7, measured live
/// on 19.6.2): a public project with a members-only repository, any
/// Guest; an internal one, a Guest known not to be external. An unknown
/// `external` (`None`) never qualifies (fail closed).
pub fn guest_cell(v: ProjVis, r: RepoAccess, external: Option<bool>) -> bool {
    r == RepoAccess::Private
        && (v == ProjVis::Public || (v == ProjVis::Internal && external == Some(false)))
}

/// Which Guests read a project's code (F7), for the store's narrowing
/// check: [`GuestAudience::Any`] on a public project and
/// [`GuestAudience::NonExternal`] on an internal one, with the repository
/// enabled or members-only; `None` otherwise (private, disabled, unknown).
/// The two members-only cells are exactly [`guest_cell`]'s.
pub fn guest_audience(v: ProjVis, r: RepoAccess) -> GuestAudience {
    match (v, r) {
        (ProjVis::Public, RepoAccess::Enabled | RepoAccess::Private) => GuestAudience::Any,
        (ProjVis::Internal, RepoAccess::Enabled | RepoAccess::Private) => {
            GuestAudience::NonExternal
        }
        _ => GuestAudience::None,
    }
}

/// Loss reasons this adapter writes (`LossReason::Other`).
pub mod loss {
    /// The GitLab version is unknown or below 17.4: `T = 20` (GL§4.3).
    pub const VERSION_UNKNOWN: &str = "gitlab_version_unknown";
    /// `visibility` or `repository_access_level` missing or unknown.
    pub const VISIBILITY_UNKNOWN: &str = "gitlab_visibility_unknown";
    /// A members-only repository of a project has members at Guest (10)
    /// or above but below `T` whom nothing grants: on a version below
    /// [`super::GUEST_READS_FROM`] or an unknown one (F7). From 19.6 the
    /// repo scope grants a public project's and each account's user round
    /// an internal project's non-external ones, so the marker is not set
    /// there (R9; `docs/status/gitlab-guest.md`).
    pub const MEMBERS_ONLY_LOW_ROLE: &str = "gitlab_members_only_low_role";
    /// A user listing at level 10 named a project whose visibility the
    /// adapter has not read yet: its Guest grant is withheld (F7).
    pub const GUEST_VISIBILITY_UNKNOWN: &str = "gitlab_guest_visibility_unknown";
    /// The user listing at `T` named a project the newer listing at level
    /// 10 did not: membership changed between them; not granted.
    pub const LISTINGS_DISAGREE: &str = "gitlab_user_listings_disagree";
    /// The repo snapshot was built from a read wider than a read of the
    /// project that overlapped it; what only the wider read supports was
    /// dropped (F7 re-review L2).
    pub const NARROWER_READ_OVERLAPPED: &str = "gitlab_narrower_read_overlapped";
    /// A read of the project started after the repo snapshot's own read
    /// was answered says something else (narrower or wider); what only
    /// the earlier read supports was dropped (R9).
    pub const NEWER_READ_DIFFERS: &str = "gitlab_newer_read_differs";
    /// A row with an access level outside F8's set.
    pub const UNKNOWN_ACCESS_LEVEL: &str = "gitlab_unknown_access_level";
    /// Two rows for one user (contradicts F9).
    pub const DUPLICATE_MEMBER_ROWS: &str = "gitlab_duplicate_member_rows";
    /// A custom role on a base level below `T` (F27): not evaluated.
    pub const CUSTOM_ROLE: &str = "gitlab_custom_role_not_evaluated";
    /// A membership `expires_at` that is not a date.
    pub const BAD_EXPIRY: &str = "gitlab_bad_expiry";
    /// A user listing named a project the inventory does not hold.
    pub const UNKNOWN_PROJECT: &str = "gitlab_unknown_project";
    /// Administrators read without membership; not granted (GL§7.6).
    pub const ADMIN_NOT_EXPANDED: &str = "gitlab_admin_not_expanded";
    /// Auditors read without membership; not granted (GL§7.6).
    pub const AUDITOR_NOT_EXPANDED: &str = "gitlab_auditor_not_expanded";
}

/// A project's `visibility`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProjVis {
    Public,
    Internal,
    Private,
    Unknown,
}

impl ProjVis {
    pub fn parse(s: Option<&str>) -> Self {
        match s {
            Some("public") => Self::Public,
            Some("internal") => Self::Internal,
            Some("private") => Self::Private,
            _ => Self::Unknown,
        }
    }
}

/// A project's `repository_access_level`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RepoAccess {
    Enabled,
    Private,
    Disabled,
    Unknown,
}

impl RepoAccess {
    pub fn parse(s: Option<&str>) -> Self {
        match s {
            Some("enabled") => Self::Enabled,
            Some("private") => Self::Private,
            Some("disabled") => Self::Disabled,
            _ => Self::Unknown,
        }
    }
}

/// The audience of the **code** (GL§5.2): `(RepoMeta.visibility,
/// repository_access_private, disabled)`. Anything unknown is `Private`.
pub fn effective_visibility(v: ProjVis, r: RepoAccess) -> (Visibility, bool, bool) {
    match (v, r) {
        (_, RepoAccess::Disabled) => (Visibility::Private, false, true),
        (ProjVis::Unknown, _) | (_, RepoAccess::Unknown) => (Visibility::Private, false, false),
        (ProjVis::Public, RepoAccess::Enabled) => (Visibility::Public, false, false),
        (ProjVis::Internal, RepoAccess::Enabled) => (Visibility::Internal, false, false),
        (ProjVis::Private, _) => (Visibility::Private, false, false),
        (ProjVis::Public | ProjVis::Internal, RepoAccess::Private) => {
            (Visibility::Private, true, false)
        }
    }
}

/// Whether a member level passes the member path at threshold `t`.
fn member_path(level: i64, t: i64) -> bool {
    KNOWN_LEVELS.contains(&level) && level >= t
}

/// The read rule (GL§7.1). `level` is the effective member level (`None`:
/// not a member); `active` is `state == active` and not locked.
pub fn reads(
    v: ProjVis,
    r: RepoAccess,
    t: i64,
    level: Option<i64>,
    active: bool,
    external: bool,
) -> bool {
    r != RepoAccess::Disabled
        && active
        && (level.is_some_and(|l| member_path(l, t))
            || (v == ProjVis::Public && r == RepoAccess::Enabled)
            || (v == ProjVis::Internal && r == RepoAccess::Enabled && !external))
}

/// The read rule with Guests (GL§7.1, F7): [`reads`] (with an unknown
/// `external` taken as external), or, when `guests` ([`guests_verified`]),
/// an active member at a known level from 10 in a [`guest_cell`]. Every
/// cell outside the two Guest cells answers exactly as [`reads`].
pub fn reads_with_guests(
    v: ProjVis,
    r: RepoAccess,
    t: i64,
    level: Option<i64>,
    active: bool,
    external: Option<bool>,
    guests: bool,
) -> bool {
    reads(v, r, t, level, active, external.unwrap_or(true))
        || (guests
            && active
            && level.is_some_and(|l| member_path(l, GUEST))
            && guest_cell(v, r, external))
}

/// What one `members/all` row does.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Row {
    Grant(i64),
    /// No grant; an active, unexpired member below `T` with this level.
    Low(i64),
    Deny,
    /// No grant, and the snapshot is incomplete for this reason.
    Lossy(&'static str),
}

/// GL§7.3 step 3 and 5 for one row; `today` is days since the epoch (UTC).
fn row(m: &WMember, t: i64, today: i64) -> Row {
    if m.id <= 0 || m.state.as_deref() != Some("active") {
        return Row::Deny;
    }
    if m.membership_state.as_deref().is_some_and(|s| s != "active") {
        return Row::Deny;
    }
    if let Some(e) = m.expires_at.as_deref() {
        match parse_date(e) {
            None => return Row::Lossy(loss::BAD_EXPIRY),
            Some(d) if d <= today => return Row::Deny,
            Some(_) => {}
        }
    }
    let Some(l) = m.access_level.filter(|l| KNOWN_LEVELS.contains(l)) else {
        return Row::Lossy(loss::UNKNOWN_ACCESS_LEVEL);
    };
    let custom = m.member_role.as_ref().is_some_and(|v| !v.is_null());
    if member_path(l, t) {
        Row::Grant(l)
    } else if custom {
        Row::Lossy(loss::CUSTOM_ROLE)
    } else {
        Row::Low(l)
    }
}

/// The repo-scope grants and loss reasons of a project's member rows.
/// `guest`: the project is a [`guest_cell`] for every member (public,
/// members-only, on a verified version), so a plain row from 10 grants. A
/// custom role stays lossy either way.
fn fold_members(
    rows: &[WMember],
    t: i64,
    today: i64,
    guest: bool,
) -> (BTreeMap<i64, i64>, BTreeSet<&'static str>, bool) {
    let mut lossy = BTreeSet::new();
    // One row per user: on a repeat, the lower level (GL§7.3 step 4).
    let mut by_id: BTreeMap<i64, &WMember> = BTreeMap::new();
    for m in rows {
        if let Some(prev) = by_id.get(&m.id) {
            lossy.insert(loss::DUPLICATE_MEMBER_ROWS);
            let lower = |x: &WMember| x.access_level.unwrap_or(i64::MIN);
            if lower(m) < lower(prev) {
                by_id.insert(m.id, m);
            }
        } else {
            by_id.insert(m.id, m);
        }
    }
    let mut grants = BTreeMap::new();
    let mut low = false;
    for (id, m) in by_id {
        match row(m, t, today) {
            Row::Grant(l) => {
                grants.insert(id, l);
            }
            Row::Low(l) if guest && member_path(l, GUEST) => {
                grants.insert(id, l);
            }
            Row::Low(l) => low |= l >= GUEST,
            Row::Deny => {}
            Row::Lossy(r) => {
                lossy.insert(r);
            }
        }
    }
    (grants, lossy, low)
}

/// The member part of a project's repo snapshot (GL§7.3, F7), on the
/// project read `(v, r)` and the host `version`: the granted accounts with
/// their levels, and the loss reasons. A plain row from 10 grants only in
/// the public members-only cell on a verified version. Guests of an
/// internal members-only project are not granted here (`members/all` does
/// not say who is external) but by each account's user round, which
/// discloses its own gaps; so from 19.6 nothing is withheld for them. On
/// an earlier or unknown version, Guests of a members-only project are
/// withheld and disclosed ([`loss::MEMBERS_ONLY_LOW_ROLE`]). Pure: the
/// every-cell table runs it.
fn repo_members(
    rows: &[WMember],
    version: Option<(u32, u32, u32)>,
    v: ProjVis,
    r: RepoAccess,
    today: i64,
) -> (BTreeMap<i64, i64>, BTreeSet<&'static str>) {
    let (t, _) = super::threshold(version);
    // A public members-only project grants every Guest; the external
    // flag does not matter there (`guest_cell`).
    let guest = guests_verified(version) && guest_cell(v, r, Some(true));
    let (_, members_only, _) = effective_visibility(v, r);
    let (members, mut lossy, low) = fold_members(rows, t, today, guest);
    // Below 19.6 (or unknown) Guests of a members-only project are read by
    // nobody here and withheld; disclosed. From 19.6 the user round grants
    // an internal project's non-external Guests (R9: no host-wide marker).
    if members_only && low && !guests_verified(version) {
        lossy.insert(loss::MEMBERS_ONLY_LOW_ROLE);
    }
    (members, lossy)
}

/// What the user round does with a project only the listing at Guest
/// named (F7), given this adapter's newest read of its visibility
/// (`seen`), the account's `external` flag, the round's `as_of` and the
/// staleness floor (`as_of - max_staleness`). Pure: the every-cell table
/// runs it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GuestListed {
    /// Granted, dated by the visibility read (never later than `as_of`).
    Grant(UnixMillis),
    /// Not a Guest code reader here (private, an external Guest of an
    /// internal project), or one through the public or internal path.
    Skip,
    /// No usable read: none yet, an unknown value, or one older than the
    /// floor. Withheld and disclosed ([`loss::GUEST_VISIBILITY_UNKNOWN`]).
    Unknown,
}

pub fn guest_listed(
    seen: Option<(ProjVis, RepoAccess, UnixMillis)>,
    external: bool,
    as_of: UnixMillis,
    floor: UnixMillis,
) -> GuestListed {
    let Some((v, r, read_at)) = seen else {
        return GuestListed::Unknown;
    };
    // Checked before the cell: a stale or unknown read that says "not a
    // Guest cell" is not a reason to skip silently either.
    if v == ProjVis::Unknown || r == RepoAccess::Unknown || read_at.0 < floor.0 {
        return GuestListed::Unknown;
    }
    if !guest_cell(v, r, Some(external)) {
        return GuestListed::Skip;
    }
    GuestListed::Grant(UnixMillis(read_at.0.min(as_of.0)))
}

/// What a repo sweep's snapshot was built from (R9): its own read of the
/// project and the version it used for `T` and the Guest rule.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RepoObservation {
    pub read: VisRead,
    pub version: Option<(u32, u32, u32)>,
}

/// Whether a snapshot built from the sweep's own read `own` must be cut to
/// the read the adapter keeps (`kept`), and the reason to disclose if
/// anything goes (R9): none when the kept read says the same; the kept
/// read overlapped the sweep's ([`loss::NARROWER_READ_OVERLAPPED`]:
/// narrower in Guest and non-member access or unresolved when the two
/// audiences are incomparable); or it started after the
/// sweep's was answered (in the read order), whether narrower or wider
/// ([`loss::NEWER_READ_DIFFERS`]). Pure.
pub fn cut_reason(own: &VisRead, kept: &VisRead) -> Option<&'static str> {
    if (kept.v, kept.r) == (own.v, own.r) {
        None
    } else if kept.start_seq > own.end_seq {
        Some(loss::NEWER_READ_DIFFERS)
    } else {
        Some(loss::NARROWER_READ_OVERLAPPED)
    }
}

/// F7 re-review L2: a repo snapshot is built from the sweep's own read of
/// the project, but the adapter keeps the narrower of overlapping reads,
/// or a newer one (`v`, `r`: the one kept), which is what the store
/// records. Drop from `snap` what the kept read does not support:
/// Anonymous unless public and enabled, non-external users unless internal
/// and enabled, a member row below `T` outside a Guest cell the kept read
/// allows, and every member row of a disabled repository. `version` is the
/// one the sweep built `snap` with (R9: never a later read of it, so an
/// unreadable version cannot cut rows the sweep granted on a known one).
/// Dropped grants and unknown visibility make the snapshot incomplete,
/// disclosed as `reason` (from [`cut_reason`]). Returns whether it changed.
pub fn restrict_to_read(
    snap: &mut PermSnapshot,
    v: ProjVis,
    r: RepoAccess,
    version: Option<(u32, u32, u32)>,
    reason: &'static str,
) -> bool {
    let (t, _) = super::threshold(version);
    let guest_ok = guests_verified(version) && guest_cell(v, r, Some(true));
    let before = snap.grants.len();
    snap.grants.retain(|g| match &g.subject {
        Subject::Anonymous => v == ProjVis::Public && r == RepoAccess::Enabled,
        Subject::NonExternalAuthenticated => v == ProjVis::Internal && r == RepoAccess::Enabled,
        Subject::Account(_) => {
            r != RepoAccess::Disabled && g.level.is_none_or(|l| l >= t || guest_ok)
        }
        _ => true,
    });
    let dropped = snap.grants.len() != before;
    let unresolved =
        r == RepoAccess::Unknown || (v == ProjVis::Unknown && r != RepoAccess::Disabled);
    if dropped || unresolved {
        let l = LossReason::Other(reason.into());
        let changed = dropped
            || snap.complete
            || !snap.lossy.contains(&l)
            || snap.visibility != Some(effective_visibility(v, r).0);
        snap.visibility = Some(effective_visibility(v, r).0);
        snap.complete = false;
        if !snap.lossy.contains(&l) {
            snap.lossy.push(l);
        }
        return changed;
    }
    false
}

/// Whether a project id the user listing named is inventoried (GL§7.4).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KnownRepo {
    /// In the store and not disabled: granted.
    Indexed,
    /// Stored with the repository feature disabled: skipped.
    Disabled,
    /// Not inventoried: skipped, the snapshot is incomplete.
    Unknown,
}

/// An account's state as `GET /users/:id` reported it (GL§7.4 step 1).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AccountState {
    Active,
    /// 404: the account is gone.
    Gone,
    /// `state` other than `active` (blocked, deactivated, banned, ...).
    Inactive(String),
    /// `locked == true` (undocumented; denied, O13).
    Locked,
}

/// The account facts a user round needs (`external` for GL§7.5).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AccountStatus {
    pub account: i64,
    pub state: AccountState,
    pub external: bool,
    pub is_admin: bool,
    pub is_auditor: bool,
    pub bot: bool,
}

impl AccountStatus {
    /// Whether the internal path applies (active and not external).
    pub fn reads_internal(&self) -> bool {
        self.state == AccountState::Active && !self.external
    }

    /// Whether the account reads nothing through membership (blocked,
    /// deactivated, banned, locked or deleted). Its user snapshot is empty
    /// and complete, and it is deny evidence even with
    /// `user_listing_denies` off (GL§7.7).
    pub fn denied(&self) -> bool {
        self.state != AccountState::Active
    }
}

/// The result of one account's user sync.
#[derive(Debug, Clone, PartialEq)]
pub enum UserOutcome {
    Synced {
        snapshot: PermSnapshot,
        status: AccountStatus,
    },
    /// The host refused Sudo for this account while a self-Sudo worked: a
    /// fact about this one account. Nothing is committed for it (its grants
    /// age, D4); the round goes on with the other accounts. A token at
    /// fault is `Err(CredentialFailure)` instead, which stops the round.
    Skipped {
        status: AccountStatus,
        detail: String,
    },
}

/// Days since the epoch, UTC.
fn today() -> i64 {
    UnixMillis::now().0.div_euclid(86_400_000)
}

fn user_snapshot(
    host: &GitLabHost,
    user: &UserCredHandle,
    as_of: UnixMillis,
    repos: &BTreeMap<i64, Option<UnixMillis>>,
    lossy: BTreeSet<&'static str>,
) -> Result<PermSnapshot, HostError> {
    let mut grants = Vec::new();
    for (id, evidence) in repos {
        grants.push(Grant {
            subject: Subject::Account(user.account.account.clone()),
            unit: AclUnit::Repo {
                repo: RepoKey::new(
                    host.id.clone(),
                    HostRepoId::new(id.to_string()).map_err(|e| protocol(e.to_string()))?,
                ),
            },
            level: None,
            evidence_as_of: *evidence,
        });
    }
    Ok(PermSnapshot {
        scope: SnapshotScope::User {
            account: user.account.clone(),
        },
        as_of,
        granularity: Granularity::Repo,
        grants,
        visibility: None,
        complete: lossy.is_empty(),
        lossy: lossy
            .into_iter()
            .map(|r| LossReason::Other(r.into()))
            .collect(),
        identity: user.identity.clone(),
    })
}

impl GitLabHost {
    /// `sync_perms_repo`, plus whether this read found the repository
    /// feature disabled, and the read and version the snapshot was built
    /// from. The daemon closes such a repo from this answer alone, so the
    /// closing does not wait for a successful inventory listing (GL§12.3
    /// step 3).
    pub async fn sync_perms_repo_observed(
        &self,
        id: &Identity,
        repo: &HostRepoId,
    ) -> Result<(PermSnapshot, bool, RepoObservation), HostError> {
        let start = ReadStart::now();
        let as_of = start.at;
        let version = self.version(&id.id).await?;
        let (_, version_known) = super::threshold(version);
        let w = self.project_raw(&id.id, repo, F_PROJECT_PERM).await?;
        let v = ProjVis::parse(w.visibility.as_deref());
        let r = RepoAccess::parse(w.repository_access_level.as_deref());
        let (read, _) = self.note_vis(w.id, v, r, start);
        let (visibility, _, _) = effective_visibility(v, r);
        let key = RepoKey::new(self.id.clone(), repo.clone());
        let unit = AclUnit::Repo { repo: key.clone() };
        let mut lossy: BTreeSet<&'static str> = BTreeSet::new();
        let mut grants = Vec::new();
        if r != RepoAccess::Disabled {
            let ctx = RequestContext::Resource {
                identity: id.id.clone(),
                resource: self.repo_ref(repo),
            };
            let path = format!("/api/v4/projects/{}/members/all", w.id);
            let rows: Vec<WMember> = self.collect_offset(&id.id, &path, &ctx, F_MEMBERS).await?;
            let (members, row_loss) = repo_members(&rows, version, v, r, today());
            lossy.extend(row_loss);
            for (a, l) in members {
                grants.push(Grant {
                    subject: Subject::Account(a.to_string()),
                    unit: unit.clone(),
                    level: Some(l),
                    evidence_as_of: None,
                });
            }
            match (v, r) {
                (ProjVis::Public, RepoAccess::Enabled) => grants.push(Grant {
                    subject: Subject::Anonymous,
                    unit: unit.clone(),
                    level: None,
                    evidence_as_of: None,
                }),
                (ProjVis::Internal, RepoAccess::Enabled) => grants.push(Grant {
                    subject: Subject::NonExternalAuthenticated,
                    unit: unit.clone(),
                    level: None,
                    evidence_as_of: None,
                }),
                (ProjVis::Unknown, _) | (_, RepoAccess::Unknown) => {
                    lossy.insert(loss::VISIBILITY_UNKNOWN);
                }
                _ => {}
            }
            if !version_known {
                lossy.insert(loss::VERSION_UNKNOWN);
            }
        }
        // A disabled repository: no grants, complete (GL§5.4).
        let mut snap = PermSnapshot {
            scope: SnapshotScope::Repo { repo: key },
            as_of,
            granularity: Granularity::Repo,
            grants,
            visibility: Some(visibility),
            complete: lossy.is_empty(),
            lossy: lossy
                .into_iter()
                .map(|r| LossReason::Other(r.into()))
                .collect(),
            identity: id.id.clone(),
        };
        // Member pagination may span a concurrent inventory read. All
        // callers receive the cut; the daemon checks again before committing.
        let kept = self.seen_read(w.id).unwrap_or(read);
        if let Some(reason) = cut_reason(&read, &kept) {
            restrict_to_read(&mut snap, kept.v, kept.r, version, reason);
        }
        Ok((
            snap,
            r == RepoAccess::Disabled,
            RepoObservation { read, version },
        ))
    }

    /// GL§7.4 step 1, with the sync identity and no Sudo. A 404 is "gone"
    /// (handled here, before classification); absent `state` or
    /// `external` (a non-administrator's view) is `Protocol`.
    pub async fn account_status(
        &self,
        iid: &IdentityId,
        account: i64,
    ) -> Result<AccountStatus, HostError> {
        let ctx = RequestContext::SyncIdentity {
            identity: iid.clone(),
        };
        let r = self
            .call(
                iid,
                Request::get(format!("/api/v4/users/{account}")),
                ctx,
                F_API,
                None,
                &[404],
            )
            .await?;
        if r.status == 404 {
            return Ok(AccountStatus {
                account,
                state: AccountState::Gone,
                external: true,
                is_admin: false,
                is_auditor: false,
                bot: false,
            });
        }
        let u: WUser = parse_json(&r, "/api/v4/users/:id")?;
        if u.id != account {
            return Err(protocol(format!("asked for user {account}, got {}", u.id)));
        }
        let (Some(state), Some(external)) = (u.state.as_deref(), u.external) else {
            return Err(protocol(
                "/api/v4/users/:id: state or external missing (not an administrator's view)",
            ));
        };
        let state = if state != "active" {
            AccountState::Inactive(state.chars().take(64).collect())
        } else if u.locked == Some(true) {
            AccountState::Locked
        } else {
            AccountState::Active
        };
        Ok(AccountStatus {
            account,
            state,
            external,
            is_admin: u.is_admin == Some(true),
            is_auditor: u.is_auditor == Some(true),
            bot: u.bot == Some(true),
        })
    }

    /// A refused Sudo (`CredentialFailure`): the token is at fault when a
    /// self-Sudo also fails (the error stands), otherwise only this account
    /// is skipped (GL§7.4 errors).
    async fn sudo_refused(
        &self,
        iid: &IdentityId,
        status: &AccountStatus,
        err: HostError,
    ) -> Result<UserOutcome, HostError> {
        let secret = self.ident(iid)?.secret.clone();
        match self.self_sudo(iid, &secret).await {
            Ok(_) => Ok(UserOutcome::Skipped {
                status: status.clone(),
                detail: format!(
                    "sudo refused for account {} while self-sudo works; skipped",
                    status.account
                ),
            }),
            Err(HostError::CredentialFailure { .. }) => Err(err),
            Err(e) => Err(e),
        }
    }

    /// One Sudo listing of account `a`'s projects at `min_access_level`,
    /// ids only (keyset, every page or an error; a project pending deletion
    /// is skipped).
    async fn sudo_listing(
        &self,
        iid: &IdentityId,
        a: i64,
        level: i64,
    ) -> Result<BTreeSet<i64>, HostError> {
        let ctx = self.probe_ctx(iid, a);
        let filter = format!("min_access_level={level}&");
        let mut ids = BTreeSet::new();
        let mut after = None;
        let mut pages = 0u32;
        loop {
            pages += 1;
            if pages > self.cfg.max_pages {
                return Err(protocol(format!(
                    "user listing: more than {} pages; refusing a partial listing",
                    self.cfg.max_pages
                )));
            }
            let path = self.keyset_path(&filter, after);
            let r = self
                .call(
                    iid,
                    Request::get(path),
                    ctx.clone(),
                    F_PROJECTS,
                    Some(a),
                    &[],
                )
                .await?;
            let rows: Vec<WListed> = parse_json(&r, "/api/v4/projects (sudo)")?;
            let page: Vec<i64> = rows.iter().map(|w| w.id).collect();
            check_keyset(&page, after, self.cfg.page_size, "/api/v4/projects (sudo)")?;
            match page.last() {
                None => break,
                Some(&l) => after = Some(l),
            }
            // A project pending deletion stays in its members' listings
            // (seen on 19.6.2) but never in the inventory: skipped, so it
            // is not an unknown project for the adjourned period.
            ids.extend(rows.iter().filter(|w| !w.pending_deletion()).map(|w| w.id));
        }
        Ok(ids)
    }

    /// User-centric sync of one linked account (GL§7.4 steps 1–4). `as_of`
    /// is the round's `t_r` (GL§7.5); `guest_floor` is `t_r -
    /// max_staleness`: a Guest grant rests on a visibility read, and one
    /// older than the floor is withheld and disclosed rather than written
    /// (as `internal_readable` does for the internal path); `known` answers
    /// from the store whether a listed project id is inventoried and not
    /// disabled.
    pub async fn sync_user(
        &self,
        user: &UserCredHandle,
        as_of: UnixMillis,
        guest_floor: UnixMillis,
        known: &(dyn Fn(&HostRepoId) -> KnownRepo + Sync),
    ) -> Result<UserOutcome, HostError> {
        let iid = &user.identity;
        if user.account.host != self.id {
            return Err(protocol("account belongs to another host"));
        }
        let a = parse_id(&user.account.account)
            .ok_or_else(|| protocol("gitlab accounts are numeric user ids"))?;
        if !self.ident(iid)?.has(SUDO_SCOPE) {
            return Err(cred_failure(iid, "user-centric sync needs the sudo scope"));
        }
        // One version read decides both `T` and whether Guests read.
        let version = self.version(iid).await?;
        let (t, version_known) = super::threshold(version);
        // Step 1: status. No Sudo for an account that cannot read.
        let status = self.account_status(iid, a).await?;
        if status.state != AccountState::Active {
            return Ok(UserOutcome::Synced {
                snapshot: user_snapshot(self, user, as_of, &BTreeMap::new(), BTreeSet::new())?,
                status,
            });
        }
        // Step 2: the Sudo echo must be this account, active.
        let ctx = self.probe_ctx(iid, a);
        let echo = match self
            .call(
                iid,
                Request::get("/api/v4/user"),
                ctx.clone(),
                F_API,
                Some(a),
                &[],
            )
            .await
        {
            Ok(r) => parse_json::<WUser>(&r, "/api/v4/user")?,
            Err(e @ HostError::CredentialFailure { .. }) => {
                return self.sudo_refused(iid, &status, e).await;
            }
            Err(e) => return Err(e),
        };
        if echo.id != a || echo.state.as_deref() != Some("active") {
            return Err(protocol(
                "sudo answered for another account; refusing its listing",
            ));
        }
        // Step 3: ids only, keyset, at exactly T (never retried lower).
        let ids = match self.sudo_listing(iid, a, t).await {
            Ok(ids) => ids,
            Err(e @ HostError::CredentialFailure { .. }) => {
                return self.sudo_refused(iid, &status, e).await;
            }
            Err(e) => return Err(e),
        };
        // F7: a second listing at Guest, newer than the first. Its ids
        // grant only in a `guest_cell`, judged by this adapter's own read
        // of the project's visibility (never the listing rows).
        // R37(c): a version downgrade between the sweep and this user round
        // can withhold Guests for one round. The next consistent round recovers.
        let guests = guests_verified(version) && t > GUEST;
        let guest_ids = if guests {
            match self.sudo_listing(iid, a, GUEST).await {
                Ok(ids) => Some(ids),
                Err(e @ HostError::CredentialFailure { .. }) => {
                    return self.sudo_refused(iid, &status, e).await;
                }
                Err(e) => return Err(e),
            }
        } else {
            None
        };
        // Step 4.
        let mut lossy = BTreeSet::new();
        let mut granted: BTreeMap<i64, Option<UnixMillis>> = BTreeMap::new();
        for &id in &ids {
            if guest_ids.as_ref().is_some_and(|g| !g.contains(&id)) {
                // Left between the two listings: the newer one wins.
                lossy.insert(loss::LISTINGS_DISAGREE);
                continue;
            }
            let hid = HostRepoId::new(id.to_string()).map_err(|e| protocol(e.to_string()))?;
            match known(&hid) {
                KnownRepo::Indexed => {
                    granted.insert(id, None);
                }
                KnownRepo::Disabled => {}
                KnownRepo::Unknown => {
                    lossy.insert(loss::UNKNOWN_PROJECT);
                }
            }
        }
        for &id in guest_ids.iter().flatten().filter(|id| !ids.contains(id)) {
            let at = match guest_listed(
                self.seen_visibility(id),
                status.external,
                as_of,
                guest_floor,
            ) {
                GuestListed::Grant(at) => at,
                GuestListed::Skip => continue,
                GuestListed::Unknown => {
                    lossy.insert(loss::GUEST_VISIBILITY_UNKNOWN);
                    continue;
                }
            };
            let hid = HostRepoId::new(id.to_string()).map_err(|e| protocol(e.to_string()))?;
            match known(&hid) {
                KnownRepo::Indexed => {
                    // Dated by the visibility read (D4 bounds a narrowing
                    // not read since), never later than this round.
                    granted.insert(id, Some(at));
                }
                KnownRepo::Disabled => {}
                KnownRepo::Unknown => {
                    lossy.insert(loss::UNKNOWN_PROJECT);
                }
            }
        }
        if status.is_admin {
            lossy.insert(loss::ADMIN_NOT_EXPANDED);
        }
        if status.is_auditor {
            lossy.insert(loss::AUDITOR_NOT_EXPANDED);
        }
        if !version_known {
            lossy.insert(loss::VERSION_UNKNOWN);
        }
        Ok(UserOutcome::Synced {
            snapshot: user_snapshot(self, user, as_of, &granted, lossy)?,
            status,
        })
    }
}

/// The internal path (GL§7.5): an active, non-external account reads every
/// repo of `internal_readable` (built by the daemon from the store, each
/// with the time of the stored evidence that it is internal). Pure. A
/// snapshot of another account or host, or a repo of another host, is left
/// as it is. Each derived grant carries that evidence time (at most the
/// snapshot's `as_of`), so it counts as of the evidence, not of this
/// listing (review M-C, perm-freshness).
pub fn expand_internal(
    snapshot: &PermSnapshot,
    status: &AccountStatus,
    internal_readable: &BTreeMap<RepoKey, UnixMillis>,
) -> PermSnapshot {
    let mut out = snapshot.clone();
    let SnapshotScope::User { account } = &snapshot.scope else {
        return out;
    };
    if account.account != status.account.to_string() || !status.reads_internal() {
        return out;
    }
    let subject = Subject::Account(account.account.clone());
    let mut have: BTreeSet<AclUnit> = out.grants.iter().map(|g| g.unit.clone()).collect();
    for (r, at) in internal_readable
        .iter()
        .filter(|(r, _)| r.host == account.host)
    {
        let unit = AclUnit::Repo { repo: r.clone() };
        if have.insert(unit.clone()) {
            out.grants.push(Grant {
                subject: subject.clone(),
                unit,
                level: None,
                evidence_as_of: Some((*at).min(snapshot.as_of)),
            });
        }
    }
    out
}

/// Deny evidence (GL§7.7): repos whose current repo-scope snapshot grants
/// this account but which a complete user listing omits, on every
/// visibility. Never evidence: an incomplete listing, a grant newer than
/// the listing, another host, and a repo the account reads this round
/// through the internal path (excluded here even when `user` was not
/// expanded). `user_listing_denies` off turns off the listing evidence of
/// an active account only: an account `GET /users/:id` reports blocked,
/// deactivated, locked or deleted ([`AccountStatus::denied`]) has an empty,
/// complete snapshot that is evidence against every repo-scope grant
/// whatever the flag says, because its state is an authoritative fact, not
/// listing evidence. The caller suspends, never deletes.
pub fn deny_evidence(
    host: &GitLabHost,
    user: &PermSnapshot,
    current: &[RepoGrants],
    internal_readable: &BTreeSet<RepoKey>,
    status: &AccountStatus,
) -> Vec<RepoKey> {
    let SnapshotScope::User { account } = &user.scope else {
        return vec![];
    };
    if !(host.cfg.user_listing_denies || status.denied())
        || !user.complete
        || account.host != host.id
        || account.account != status.account.to_string()
    {
        return vec![];
    }
    let subject = Subject::Account(account.account.clone());
    let listed: BTreeSet<&AclUnit> = user.grants.iter().map(|g| &g.unit).collect();
    let internal = status.reads_internal();
    current
        .iter()
        .filter(|g| {
            g.repo.host == account.host
                && g.as_of.0 <= user.as_of.0
                && g.subjects.contains(&subject)
                && !listed.contains(&AclUnit::Repo {
                    repo: g.repo.clone(),
                })
                && !(internal && internal_readable.contains(&g.repo))
        })
        .map(|g| g.repo.clone())
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn effective_visibility_matrix() {
        use ProjVis as P;
        use RepoAccess as R;
        use Visibility as V;
        let cases = [
            (P::Public, R::Enabled, (V::Public, false, false)),
            (P::Internal, R::Enabled, (V::Internal, false, false)),
            (P::Private, R::Enabled, (V::Private, false, false)),
            (P::Private, R::Private, (V::Private, false, false)),
            (P::Public, R::Private, (V::Private, true, false)),
            (P::Internal, R::Private, (V::Private, true, false)),
            (P::Public, R::Disabled, (V::Private, false, true)),
            (P::Private, R::Disabled, (V::Private, false, true)),
            (P::Unknown, R::Disabled, (V::Private, false, true)),
            (P::Unknown, R::Enabled, (V::Private, false, false)),
            (P::Public, R::Unknown, (V::Private, false, false)),
        ];
        for (v, r, want) in cases {
            assert_eq!(effective_visibility(v, r), want, "{v:?} {r:?}");
        }
        assert_eq!(ProjVis::parse(Some("PUBLIC")), ProjVis::Unknown);
        assert_eq!(RepoAccess::parse(None), RepoAccess::Unknown);
    }

    /// The read rule over every visibility, access level, threshold,
    /// member level and account state (GL§7.1).
    #[test]
    fn read_rule_truth_table() {
        use ProjVis as P;
        use RepoAccess as R;
        for v in [P::Public, P::Internal, P::Private, P::Unknown] {
            for r in [R::Enabled, R::Private, R::Disabled, R::Unknown] {
                for t in [15, 20] {
                    for level in [
                        None,
                        Some(0),
                        Some(5),
                        Some(10),
                        Some(15),
                        Some(20),
                        Some(25),
                        Some(30),
                        Some(12),
                        Some(60),
                    ] {
                        for active in [false, true] {
                            for external in [false, true] {
                                let got = reads(v, r, t, level, active, external);
                                let member =
                                    level.is_some_and(|l| KNOWN_LEVELS.contains(&l) && l >= t);
                                let want = r != R::Disabled
                                    && active
                                    && (member
                                        || (v == P::Public && r == R::Enabled)
                                        || (v == P::Internal && r == R::Enabled && !external));
                                assert_eq!(
                                    got, want,
                                    "{v:?} {r:?} {t} {level:?} {active} {external}"
                                );
                                // Spot properties.
                                if !active || r == R::Disabled {
                                    assert!(!got);
                                }
                                if v == P::Internal && external && !member {
                                    assert!(
                                        !got,
                                        "external never reads internal without membership"
                                    );
                                }
                                if r == R::Private && !member {
                                    assert!(!got, "members-only closes the pseudo paths");
                                }
                                if level == Some(10) && v == P::Private {
                                    assert!(!got, "guests never read private code");
                                }
                            }
                        }
                    }
                }
            }
        }
        // Planners read private code only from 18.7 (T = 15).
        assert!(reads(P::Private, R::Enabled, 15, Some(15), true, false));
        assert!(!reads(P::Private, R::Enabled, 20, Some(15), true, false));
        // Level 25 (Security Manager) is known and passes either threshold.
        assert!(reads(P::Private, R::Enabled, 20, Some(25), true, true));
    }

    /// F7 (D45.1): every cell of the Guest rule. The five measured cells
    /// answer as GitLab did on 19.6.2; every other cell is exactly
    /// [`reads`]; an unknown `external` never grants; below 19.6 or on an
    /// unknown version nothing changes.
    #[test]
    fn guest_rule_every_cell() {
        use ProjVis as P;
        use RepoAccess as R;
        for version in [None, Some((19, 5, 9)), Some((19, 6, 0)), Some((20, 0, 0))] {
            let guests = guests_verified(version);
            assert_eq!(
                guests,
                matches!(version, Some((19, 6, _)) | Some((20, _, _)))
            );
            for v in [P::Public, P::Internal, P::Private, P::Unknown] {
                for r in [R::Enabled, R::Private, R::Disabled, R::Unknown] {
                    for t in [15, 20] {
                        for level in [
                            None,
                            Some(5),
                            Some(10),
                            Some(12),
                            Some(15),
                            Some(20),
                            Some(30),
                        ] {
                            for active in [false, true] {
                                for external in [None, Some(false), Some(true)] {
                                    let got =
                                        reads_with_guests(v, r, t, level, active, external, guests);
                                    let old =
                                        reads(v, r, t, level, active, external.unwrap_or(true));
                                    let guest =
                                        level.is_some_and(|l| KNOWN_LEVELS.contains(&l) && l >= 10);
                                    let at = format!(
                                        "{version:?} {v:?} {r:?} {t} {level:?} {active} {external:?}"
                                    );
                                    // The measured cells.
                                    let want = if !guests || !active || !guest || r != R::Private {
                                        old
                                    } else {
                                        match v {
                                            // Public, members-only: any Guest.
                                            P::Public => true,
                                            // Internal, members-only: a Guest
                                            // known not to be external.
                                            P::Internal => old || external == Some(false),
                                            // Private: never through the Guest rule.
                                            _ => old,
                                        }
                                    };
                                    assert_eq!(got, want, "{at}");
                                    // Every other cell is exactly the old rule.
                                    if !guest_cell(v, r, external) {
                                        assert_eq!(got, old, "{at}");
                                    }
                                    if r == R::Disabled || !active {
                                        assert!(!got, "{at}");
                                    }
                                    if v == P::Private && level.is_some_and(|l| l < t) {
                                        assert!(!got, "a Guest never reads private: {at}");
                                    }
                                    if v == P::Internal
                                        && external != Some(false)
                                        && level.is_some_and(|l| l < t)
                                    {
                                        assert!(!got, "internal, external or unknown: {at}");
                                    }
                                    if external.is_none() && got {
                                        assert!(old || v == P::Public, "unknown external: {at}");
                                    }
                                    if !guests {
                                        assert_eq!(got, old, "{at}");
                                    }
                                }
                            }
                        }
                    }
                }
            }
        }
        assert!(guest_cell(P::Public, R::Private, None));
        assert!(!guest_cell(P::Internal, R::Private, None));
        assert!(!guest_cell(P::Internal, R::Private, Some(true)));
        assert!(guest_cell(P::Internal, R::Private, Some(false)));
        assert!(!guest_cell(P::Private, R::Private, Some(false)));
        assert!(!guest_cell(P::Public, R::Enabled, Some(false)));
        assert!(!guest_cell(P::Public, R::Disabled, Some(false)));
    }

    /// F7 review: the every-cell table over the production path, not the
    /// spec function. For each version, visibility, repository access,
    /// member level and external flag: the repo side (`repo_members`, the
    /// helper `sync_perms_repo_observed` calls), the listing at `T`, and
    /// the listing at Guest (`guest_listed`, the helper `sync_user` calls)
    /// together grant the member exactly when [`reads_with_guests`] says
    /// (where no pseudo path already reads); the withheld marker is set
    /// exactly where a Guest of a members-only project is not granted
    /// repo-side; an unknown or stale read never grants a Guest.
    #[test]
    fn guest_cells_through_the_production_path() {
        use ProjVis as P;
        use RepoAccess as R;
        let read = UnixMillis(10);
        let as_of = UnixMillis(20);
        for version in [
            None,
            Some((18, 6, 0)),
            Some((18, 7, 0)),
            Some((19, 5, 9)),
            Some((19, 6, 2)),
            Some((20, 0, 0)),
        ] {
            let (t, _) = super::super::threshold(version);
            let guests = guests_verified(version) && t > GUEST;
            for v in [P::Public, P::Internal, P::Private, P::Unknown] {
                for r in [R::Enabled, R::Private, R::Disabled, R::Unknown] {
                    let members_only = effective_visibility(v, r).1;
                    for level in KNOWN_LEVELS {
                        for external in [false, true] {
                            let at = format!("{version:?} {v:?} {r:?} {level} {external}");
                            let (members, lossy) =
                                repo_members(&[m(2, "active", Some(level))], version, v, r, 0);
                            // A disabled repository's members are not read.
                            let repo_side = r != R::Disabled && members.contains_key(&2);
                            // GitLab's listings; a disabled repo is skipped.
                            let listed_t = r != R::Disabled && level >= t;
                            let seen =
                                guest_listed(Some((v, r, read)), external, as_of, UnixMillis(0));
                            let listed_guest = guests
                                && r != R::Disabled
                                && !listed_t
                                && level >= GUEST
                                && matches!(seen, GuestListed::Grant(_));
                            let granted = repo_side || listed_t || listed_guest;
                            let want = reads_with_guests(
                                v,
                                r,
                                t,
                                Some(level),
                                true,
                                Some(external),
                                guests_verified(version),
                            );
                            if !reads(v, r, t, None, true, external) {
                                assert_eq!(granted, want, "{at}");
                            }
                            // R9: from 19.6 both members-only cells are
                            // covered (repo side, user round).
                            let withheld = r != R::Disabled
                                && members_only
                                && (GUEST..t).contains(&level)
                                && !guests_verified(version);
                            assert_eq!(
                                lossy.contains(loss::MEMBERS_ONLY_LOW_ROLE),
                                withheld,
                                "{at}"
                            );
                            if let GuestListed::Grant(d) = seen {
                                assert_eq!(d, read, "{at}: dated by the read");
                                assert!(guest_cell(v, r, Some(external)), "{at}");
                            }
                            if v == P::Unknown || r == R::Unknown {
                                assert_eq!(seen, GuestListed::Unknown, "{at}");
                            }
                            // Past the floor: withheld and disclosed, never
                            // granted and never silently skipped.
                            assert_eq!(
                                guest_listed(Some((v, r, read)), external, as_of, UnixMillis(11)),
                                GuestListed::Unknown,
                                "{at}"
                            );
                        }
                    }
                }
            }
        }
        // No read yet: withheld. A round older than the read: dated by it.
        assert_eq!(
            guest_listed(None, false, as_of, UnixMillis(0)),
            GuestListed::Unknown
        );
        assert_eq!(
            guest_listed(
                Some((P::Public, R::Private, read)),
                false,
                UnixMillis(5),
                UnixMillis(0)
            ),
            GuestListed::Grant(UnixMillis(5))
        );
    }

    /// F7 re-review L2: a snapshot built from a wider read loses what the
    /// kept, narrower read does not support, and says so; built from the
    /// same read, it is unchanged.
    #[test]
    fn a_snapshot_is_restricted_to_the_kept_read() {
        use ProjVis as P;
        use RepoAccess as R;
        let repo = RepoKey::new(
            crate::model::HostId::new("gitlab").unwrap(),
            HostRepoId::new("1").unwrap(),
        );
        let unit = AclUnit::Repo { repo: repo.clone() };
        let g = |subject: Subject, level: Option<i64>| Grant {
            subject,
            unit: unit.clone(),
            level,
            evidence_as_of: None,
        };
        let snap = |grants: Vec<Grant>| PermSnapshot {
            scope: SnapshotScope::Repo { repo: repo.clone() },
            as_of: UnixMillis(1),
            granularity: Granularity::Repo,
            grants,
            visibility: Some(Visibility::Private),
            complete: true,
            lossy: vec![],
            identity: IdentityId("sync".into()),
        };
        let v196 = Some((19, 6, 2));
        const OVER: &str = loss::NARROWER_READ_OVERLAPPED;
        // Built from a public members-only read: Guest 10 and Reporter 20.
        let built = snap(vec![
            g(Subject::Account("6".into()), Some(10)),
            g(Subject::Account("3".into()), Some(20)),
        ]);
        // Same read kept: unchanged.
        let mut s = built.clone();
        assert!(!restrict_to_read(&mut s, P::Public, R::Private, v196, OVER));
        assert_eq!(s, built);
        // An overlapping internal members-only read kept: the Guest goes.
        let mut s = built.clone();
        assert!(restrict_to_read(
            &mut s,
            P::Internal,
            R::Private,
            v196,
            OVER
        ));
        assert_eq!(s.grants, vec![g(Subject::Account("3".into()), Some(20))]);
        assert!(!s.complete);
        assert_eq!(
            s.lossy,
            vec![LossReason::Other(loss::NARROWER_READ_OVERLAPPED.into())]
        );
        // Disabled code has a conclusive empty audience regardless of project visibility.
        let mut empty = snap(vec![]);
        assert!(!restrict_to_read(
            &mut empty,
            P::Unknown,
            R::Disabled,
            v196,
            OVER
        ));
        assert!(empty.complete);
        // Unknown visibility is disclosed when all the observed Reporter rows survive.
        let reporter = g(Subject::Account("3".into()), Some(20));
        let mut s = snap(vec![reporter.clone()]);
        assert!(restrict_to_read(&mut s, P::Unknown, R::Unknown, v196, OVER));
        assert_eq!(s.grants, vec![reporter]);
        assert!(!s.complete);
        assert_eq!(s.lossy, vec![LossReason::Other(OVER.into())]);
        assert!(!restrict_to_read(
            &mut s,
            P::Unknown,
            R::Unknown,
            v196,
            OVER
        ));
        // Built from a public enabled read, a private read kept: Anonymous goes.
        let mut s = snap(vec![
            g(Subject::Anonymous, None),
            g(Subject::Account("3".into()), Some(20)),
        ]);
        assert!(restrict_to_read(&mut s, P::Private, R::Enabled, v196, OVER));
        assert_eq!(s.grants, vec![g(Subject::Account("3".into()), Some(20))]);
        // Internal enabled -> a disabled read kept: nothing at all.
        let mut s = snap(vec![
            g(Subject::NonExternalAuthenticated, None),
            g(Subject::Account("3".into()), Some(20)),
        ]);
        assert!(restrict_to_read(
            &mut s,
            P::Internal,
            R::Disabled,
            v196,
            OVER
        ));
        assert!(s.grants.is_empty());
        // R9: below 19.6 a Guest row is dropped even when the kept read is
        // public members-only (no Guest rule there); Planner at T = 15
        // stays (18.7 and later), and the reason is the one given.
        let mut s = snap(vec![
            g(Subject::Account("6".into()), Some(10)),
            g(Subject::Account("7".into()), Some(15)),
        ]);
        assert!(restrict_to_read(
            &mut s,
            P::Public,
            R::Private,
            Some((19, 5, 9)),
            loss::NEWER_READ_DIFFERS
        ));
        assert_eq!(s.grants, vec![g(Subject::Account("7".into()), Some(15))]);
        assert_eq!(
            s.lossy,
            vec![LossReason::Other(loss::NEWER_READ_DIFFERS.into())]
        );
        // R9: an unknown version (T = 20, no Guest rule) drops Planner and
        // Guest rows, keeps Reporter. The daemon passes the sweep's own
        // version, so this is only what the sweep itself built on it.
        let mut s = snap(vec![
            g(Subject::Account("6".into()), Some(10)),
            g(Subject::Account("7".into()), Some(15)),
            g(Subject::Account("3".into()), Some(20)),
        ]);
        assert!(restrict_to_read(&mut s, P::Public, R::Private, None, OVER));
        assert_eq!(s.grants, vec![g(Subject::Account("3".into()), Some(20))]);
        // R9: a newer, wider read (internal enabled -> public enabled)
        // still cuts the internal path (fail closed), named for what it is.
        let mut s = snap(vec![g(Subject::NonExternalAuthenticated, None)]);
        assert!(restrict_to_read(
            &mut s,
            P::Public,
            R::Enabled,
            Some((19, 6, 2)),
            loss::NEWER_READ_DIFFERS
        ));
        assert!(s.grants.is_empty() && !s.complete);
        assert_eq!(
            s.lossy,
            vec![LossReason::Other(loss::NEWER_READ_DIFFERS.into())]
        );
    }

    /// R9: the cut and its reason. The same answer: no cut, whatever the
    /// times. A different answer from an overlapping read: overlapped; from
    /// one started after the sweep's was answered: newer.
    #[test]
    fn cut_reason_names_the_read() {
        use ProjVis as P;
        use RepoAccess as R;
        let read = |v, r, start, end| VisRead {
            v,
            r,
            start: UnixMillis(start),
            end: UnixMillis(end),
            start_seq: start as u64,
            end_seq: end as u64,
        };
        let own = read(P::Public, R::Private, 10, 20);
        assert_eq!(cut_reason(&own, &own), None);
        assert_eq!(cut_reason(&own, &read(P::Public, R::Private, 30, 40)), None);
        assert_eq!(
            cut_reason(&own, &read(P::Internal, R::Private, 15, 25)),
            Some(loss::NARROWER_READ_OVERLAPPED)
        );
        assert_eq!(
            cut_reason(&own, &read(P::Internal, R::Private, 5, 20)),
            Some(loss::NARROWER_READ_OVERLAPPED)
        );
        assert_eq!(
            cut_reason(&own, &read(P::Private, R::Private, 21, 30)),
            Some(loss::NEWER_READ_DIFFERS)
        );
        // A newer, wider read: still cut (fail closed), named for what it is.
        let own = read(P::Internal, R::Enabled, 10, 20);
        let wider = read(P::Public, R::Enabled, 21, 30);
        assert_eq!(cut_reason(&own, &wider), Some(loss::NEWER_READ_DIFFERS));
        // Newer in read order within the same wall-clock millisecond.
        let same_ms = |v, start_seq, end_seq| VisRead {
            v,
            r: R::Private,
            start: UnixMillis(10),
            end: UnixMillis(10),
            start_seq,
            end_seq,
        };
        assert_eq!(
            cut_reason(&same_ms(P::Public, 1, 2), &same_ms(P::Private, 3, 4)),
            Some(loss::NEWER_READ_DIFFERS)
        );
    }

    /// The repo side in the public members-only cell: a plain row from
    /// 10 grants and no longer counts as withheld; Minimal access (5) does
    /// not; a custom role stays lossy (F27).
    #[test]
    fn guest_rows_grant_in_the_public_members_only_cell() {
        let rows = [
            m(2, "active", Some(10)),
            m(3, "active", Some(5)),
            m(4, "active", Some(30)),
            m(5, "blocked", Some(10)),
        ];
        let (g, l, low) = fold_members(&rows, 15, 0, true);
        assert_eq!(g, BTreeMap::from([(2, 10), (4, 30)]));
        assert!(l.is_empty() && !low);
        let (g, _, low) = fold_members(&rows, 15, 0, false);
        assert_eq!(g, BTreeMap::from([(4, 30)]));
        assert!(low, "outside the cell a Guest is still withheld");
        let mut c = m(6, "active", Some(10));
        c.member_role = Some(serde_json::json!({"id": 1, "base_access_level": 10}));
        let (g, l, _) = fold_members(&[c], 15, 0, true);
        assert!(g.is_empty() && l.contains(loss::CUSTOM_ROLE));
    }

    fn m(id: i64, state: &str, level: Option<i64>) -> WMember {
        WMember {
            id,
            state: Some(state.into()),
            access_level: level,
            expires_at: None,
            membership_state: None,
            member_role: None,
        }
    }

    #[test]
    fn member_rows() {
        let today = parse_date("2026-12-02").unwrap();
        assert_eq!(row(&m(2, "active", Some(20)), 20, today), Row::Grant(20));
        assert_eq!(row(&m(2, "active", Some(15)), 20, today), Row::Low(15));
        assert_eq!(row(&m(2, "active", Some(15)), 15, today), Row::Grant(15));
        for s in [
            "blocked",
            "deactivated",
            "banned",
            "ldap_blocked",
            "blocked_pending_approval",
            "weird",
        ] {
            assert_eq!(row(&m(2, s, Some(50)), 20, today), Row::Deny, "{s}");
        }
        let mut x = m(2, "active", Some(50));
        x.state = None;
        assert_eq!(row(&x, 20, today), Row::Deny);
        assert_eq!(row(&m(0, "active", Some(50)), 20, today), Row::Deny);
        assert_eq!(
            row(&m(2, "active", Some(12)), 20, today),
            Row::Lossy(loss::UNKNOWN_ACCESS_LEVEL)
        );
        assert_eq!(
            row(&m(2, "active", None), 20, today),
            Row::Lossy(loss::UNKNOWN_ACCESS_LEVEL)
        );
        let mut x = m(2, "active", Some(30));
        x.membership_state = Some("awaiting".into());
        assert_eq!(row(&x, 20, today), Row::Deny);
        x.membership_state = Some("active".into());
        assert_eq!(row(&x, 20, today), Row::Grant(30));
        for (e, want) in [
            ("2026-12-01", Row::Deny),
            ("2026-12-02", Row::Deny),
            ("2026-12-03", Row::Grant(30)),
            ("soon", Row::Lossy(loss::BAD_EXPIRY)),
        ] {
            x.expires_at = Some(e.into());
            assert_eq!(row(&x, 20, today), want, "{e}");
        }
        let mut c = m(2, "active", Some(10));
        c.member_role = Some(serde_json::json!({"id": 1, "base_access_level": 10}));
        assert_eq!(row(&c, 20, today), Row::Lossy(loss::CUSTOM_ROLE));
        c.access_level = Some(30);
        assert_eq!(row(&c, 20, today), Row::Grant(30));
        c.member_role = Some(serde_json::Value::Null);
        c.access_level = Some(10);
        assert_eq!(row(&c, 20, today), Row::Low(10));
    }

    #[test]
    fn duplicate_rows_use_the_lower_level() {
        let (g, l, _) = fold_members(
            &[m(2, "active", Some(30)), m(2, "active", Some(10))],
            20,
            0,
            false,
        );
        assert!(g.is_empty());
        assert!(l.contains(loss::DUPLICATE_MEMBER_ROWS));
        let (g, l, _) = fold_members(
            &[m(2, "active", Some(10)), m(2, "active", Some(30))],
            20,
            0,
            false,
        );
        assert!(g.is_empty() && l.contains(loss::DUPLICATE_MEMBER_ROWS));
        let (g, l, low) = fold_members(
            &[m(2, "active", Some(30)), m(3, "active", Some(10))],
            20,
            0,
            false,
        );
        assert_eq!(g, BTreeMap::from([(2, 30)]));
        assert!(l.is_empty() && low);
        let (_, _, low) = fold_members(&[m(3, "active", Some(5))], 20, 0, false);
        assert!(!low, "minimal access is not a code reader anywhere");
    }
}
