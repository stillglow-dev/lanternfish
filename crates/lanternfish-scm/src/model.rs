//! Identifiers and records shared by every module (design §2.1, §2.4, §4.1).
//!
//! Everything here is plain data. Constructors validate the inputs that
//! come from code hosts (untrusted, S2) so that a bad identifier cannot
//! reach the store or a key format.

use std::fmt;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use thiserror::Error;

/// A validation failure for an identifier or a time value.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum ModelError {
    #[error("invalid host id {0:?}: 1-64 chars of [a-z0-9_-]")]
    HostId(String),
    #[error("invalid host repo id {0:?}: must be 1-1024 bytes, no control characters")]
    HostRepoId(String),
    #[error("invalid object id {0:?}: expected 40 or 64 lowercase hex chars")]
    Oid(String),
    #[error("invalid ref name {0:?}")]
    RefName(String),
    #[error("time before the unix epoch or beyond i64 milliseconds")]
    Time,
    #[error("invalid repo key {0:?}")]
    RepoKey(String),
}

/// Operator-chosen short name for one configured host (`bbdc-prod`).
///
/// Restricted to `[a-z0-9_-]` so that it can never contain the `:` used as
/// the [`RepoKey`] separator.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct HostId(String);

impl HostId {
    pub fn new(s: impl Into<String>) -> Result<Self, ModelError> {
        let s = s.into();
        let ok = !s.is_empty()
            && s.len() <= 64
            && s.bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-' || b == b'_');
        if ok {
            Ok(Self(s))
        } else {
            Err(ModelError::HostId(s))
        }
    }
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl TryFrom<String> for HostId {
    type Error = ModelError;
    fn try_from(s: String) -> Result<Self, ModelError> {
        Self::new(s)
    }
}
impl From<HostId> for String {
    fn from(h: HostId) -> String {
        h.0
    }
}
impl fmt::Display for HostId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// The host's immutable id for a repo where one exists (GitLab project id,
/// BBDC repo id, BBC uuid, ADO GUID, Gitea id); the project name on Gerrit;
/// the configured URL for plain git. ACL state is keyed by this, never by
/// the display path, so a rename never moves a grant.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct HostRepoId(String);

impl HostRepoId {
    pub fn new(s: impl Into<String>) -> Result<Self, ModelError> {
        let s = s.into();
        let ok = !s.is_empty() && s.len() <= 1024 && !s.chars().any(char::is_control);
        if ok {
            Ok(Self(s))
        } else {
            Err(ModelError::HostRepoId(s))
        }
    }
    pub fn as_str(&self) -> &str {
        &self.0
    }
}
impl TryFrom<String> for HostRepoId {
    type Error = ModelError;
    fn try_from(s: String) -> Result<Self, ModelError> {
        Self::new(s)
    }
}
impl From<HostRepoId> for String {
    fn from(h: HostRepoId) -> String {
        h.0
    }
}

/// `(HostId, HostRepoId)`: the stable key of a repo across renames.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct RepoKey {
    pub host: HostId,
    pub repo: HostRepoId,
}

impl RepoKey {
    pub fn new(host: HostId, repo: HostRepoId) -> Self {
        Self { host, repo }
    }
    /// The store key: `host_id ':' host_repo_id`. Unambiguous because a
    /// [`HostId`] never contains `:`.
    pub fn encode(&self) -> String {
        format!("{}:{}", self.host.as_str(), self.repo.as_str())
    }
    pub fn decode(s: &str) -> Result<Self, ModelError> {
        let (h, r) = s
            .split_once(':')
            .ok_or_else(|| ModelError::RepoKey(s.to_string()))?;
        Ok(Self {
            host: HostId::new(h)?,
            repo: HostRepoId::new(r)?,
        })
    }
}

impl fmt::Display for RepoKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}:{}", self.host, self.repo.as_str())
    }
}

/// A git object id, lowercase hex, SHA-1 (40) or SHA-256 (64).
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct Oid(String);

impl Oid {
    pub fn new(s: impl Into<String>) -> Result<Self, ModelError> {
        let s = s.into();
        let ok = (s.len() == 40 || s.len() == 64)
            && s.bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b));
        if ok {
            Ok(Self(s))
        } else {
            Err(ModelError::Oid(s))
        }
    }
    pub fn as_str(&self) -> &str {
        &self.0
    }
}
impl TryFrom<String> for Oid {
    type Error = ModelError;
    fn try_from(s: String) -> Result<Self, ModelError> {
        Self::new(s)
    }
}
impl From<Oid> for String {
    fn from(o: Oid) -> String {
        o.0
    }
}

/// Structural check of a full ref name. This is a conservative subset of
/// `git check-ref-format`: anything it accepts git accepts; the reverse is
/// not required (a ref git accepts but this rejects is dropped and counted,
/// never silently lost).
pub fn valid_ref_name(name: &str) -> bool {
    if name.is_empty() || name.len() > 1024 || !name.starts_with("refs/") {
        return false;
    }
    if name.ends_with('/') || name.ends_with('.') || name.ends_with(".lock") {
        return false;
    }
    if name.contains("..") || name.contains("//") || name.contains("@{") {
        return false;
    }
    if has_control_byte(name) || name.bytes().any(|b| b" ~^:?*[\\".contains(&b)) {
        return false;
    }
    name.split('/')
        .all(|c| !c.is_empty() && !c.starts_with('.') && !c.ends_with(".lock"))
}

/// Whether `name` holds a C0 control or DEL. Such a name is never a git
/// ref name, and is never stored, logged or echoed (R19).
pub fn has_control_byte(name: &str) -> bool {
    name.bytes().any(|b| b < 0x20 || b == 0x7f)
}

/// One advertised or stored ref. For an annotated tag `oid` is the tag
/// object and `peeled` the commit; the indexed commit is [`RefTip::commit`].
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct RefTip {
    pub name: String,
    pub oid: Oid,
    pub peeled: Option<Oid>,
}

impl RefTip {
    pub fn new(name: impl Into<String>, oid: Oid, peeled: Option<Oid>) -> Result<Self, ModelError> {
        let name = name.into();
        if !valid_ref_name(&name) {
            return Err(ModelError::RefName(name));
        }
        Ok(Self { name, oid, peeled })
    }
    pub fn commit(&self) -> &Oid {
        self.peeled.as_ref().unwrap_or(&self.oid)
    }
}

/// Milliseconds since the unix epoch. All persisted times use this, so the
/// store compares integers and never panics on a clock before 1970.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct UnixMillis(pub i64);

impl UnixMillis {
    pub fn from_system(t: SystemTime) -> Result<Self, ModelError> {
        let d = t.duration_since(UNIX_EPOCH).map_err(|_| ModelError::Time)?;
        i64::try_from(d.as_millis())
            .map(Self)
            .map_err(|_| ModelError::Time)
    }
    pub fn now() -> Self {
        // A host clock before the epoch is a broken host; fall back to 0,
        // which reads as "maximally stale" everywhere (S4), never as fresh.
        Self::from_system(SystemTime::now()).unwrap_or(Self(0))
    }
    pub fn saturating_add(self, d: Duration) -> Self {
        let ms = i64::try_from(d.as_millis()).unwrap_or(i64::MAX);
        Self(self.0.saturating_add(ms))
    }
    /// `self - earlier`, zero when `earlier` is later.
    pub fn since(self, earlier: UnixMillis) -> Duration {
        Duration::from_millis(u64::try_from(self.0.saturating_sub(earlier.0)).unwrap_or(0))
    }
}

/// Why a ref movement was observed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ChangeCause {
    Bootstrap,
    Poll,
    Hint,
    PolicyChange,
    Repair,
}

/// Why an advertised ref is not indexed (design §10.2). Every dropped ref
/// carries one, so S5 can always answer `ref_not_indexed`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DropReason {
    /// Outside `refs/heads/*` and `refs/tags/*`, or a host-internal namespace.
    HostInternal,
    /// Matched a policy `exclude`.
    PolicyExcluded,
    /// Matched no policy `include`.
    NotIncluded,
    /// Tip older than `active_within`.
    Inactive,
    /// Over `max_refs`.
    RefCap,
    /// Over `max_tags`.
    TagCap,
    /// Differs from another ref only by case, on a case-insensitive store.
    CaseCollision,
    /// The whole repo is over a cap or quarantined.
    RepoCap,
    /// The name failed validation (non-UTF-8, bad format, too long).
    InvalidName,
    /// The ref (fully peeled) is not a commit (a tag of a tree or blob).
    NotCommit,
    /// The host's objects for it failed the fetch-time object checks
    /// (TM-G8); it was never indexed.
    ObjectCheck,
}

impl DropReason {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::HostInternal => "host_internal",
            Self::PolicyExcluded => "policy_excluded",
            Self::NotIncluded => "not_included",
            Self::Inactive => "inactive",
            Self::RefCap => "ref_cap",
            Self::TagCap => "tag_cap",
            Self::CaseCollision => "case_collision",
            Self::RepoCap => "repo_cap",
            Self::InvalidName => "invalid_name",
            Self::NotCommit => "not_commit",
            Self::ObjectCheck => "object_check",
        }
    }
    pub fn parse(s: &str) -> Option<Self> {
        Some(match s {
            "host_internal" => Self::HostInternal,
            "policy_excluded" => Self::PolicyExcluded,
            "not_included" => Self::NotIncluded,
            "inactive" => Self::Inactive,
            "ref_cap" => Self::RefCap,
            "tag_cap" => Self::TagCap,
            "case_collision" => Self::CaseCollision,
            "repo_cap" => Self::RepoCap,
            "invalid_name" => Self::InvalidName,
            "not_commit" => Self::NotCommit,
            "object_check" => Self::ObjectCheck,
            _ => return None,
        })
    }
}

/// One ref movement, as delivered to the indexer (design §2.4).
///
/// Deviation from the design: the idempotency key includes a per-(repo,
/// ref) `generation` that the store bumps on every committed move. The
/// design's `blake3(repo, ref, old, new)` collides when a transition
/// legitimately repeats (A→B, force back to A, A→B again; or delete and
/// recreate at the same oid), and a collision would either fail the commit
/// or drop a real event: a false negative. Redelivery of the same row keeps
/// its id; a real repeat gets a new one.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RefChange {
    pub id: [u8; 32],
    /// Outbox sequence; 0 until the store assigns it.
    pub seq: u64,
    pub repo: RepoKey,
    /// Display name at emission time.
    pub repo_id: String,
    pub r#ref: String,
    pub generation: u64,
    pub old: Option<RefTip>,
    pub new: Option<RefTip>,
    pub cause: ChangeCause,
    /// Set when `new` is `None` because policy or budget dropped the ref.
    pub reason: Option<DropReason>,
    pub observed_at: UnixMillis,
    pub mirror: std::path::PathBuf,
}

impl RefChange {
    /// The idempotency key: blake3 over a domain tag and the
    /// length-prefixed fields, so no two field tuples share an encoding.
    pub fn compute_id(
        repo: &RepoKey,
        r#ref: &str,
        generation: u64,
        old: Option<&RefTip>,
        new: Option<&RefTip>,
    ) -> [u8; 32] {
        let mut h = blake3::Hasher::new();
        h.update(b"lanternfish-scm/ref-change/v1\0");
        let mut field = |b: &[u8]| {
            h.update(&(b.len() as u64).to_le_bytes());
            h.update(b);
        };
        field(repo.encode().as_bytes());
        field(r#ref.as_bytes());
        field(&generation.to_le_bytes());
        for tip in [old, new] {
            match tip {
                None => field(b"-"),
                Some(t) => {
                    field(t.oid.as_str().as_bytes());
                    field(t.peeled.as_ref().map_or("-", |p| p.as_str()).as_bytes());
                }
            }
        }
        *h.finalize().as_bytes()
    }
}

/// Repo visibility as the host reports it (design §2.3, §4.2).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Visibility {
    Private,
    /// GitLab `internal`: any non-external authenticated user.
    Internal,
    /// Gitea `limited`: any non-restricted authenticated user.
    Limited,
    Public,
}

impl Visibility {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Private => "private",
            Self::Internal => "internal",
            Self::Limited => "limited",
            Self::Public => "public",
        }
    }
    /// True when moving from `self` to `to` cannot remove any reader:
    /// only a strict widening toward `Public`. `Internal` and `Limited`
    /// have different audiences, so a move between them narrows.
    pub fn widens_to(self, to: Visibility) -> bool {
        let rank = |v: Visibility| match v {
            Self::Private => 0,
            Self::Internal | Self::Limited => 1,
            Self::Public => 2,
        };
        rank(to) > rank(self)
    }
    pub fn parse(s: &str) -> Option<Self> {
        Some(match s {
            "private" => Self::Private,
            "internal" => Self::Internal,
            "limited" => Self::Limited,
            "public" => Self::Public,
            _ => return None,
        })
    }
}

/// Which of a project's Guests (GitLab level 10) read its code (F7,
/// D45.1), as the host's visibility settings say: `Any` (public, with the
/// repository enabled or members-only), `NonExternal` (internal, enabled or
/// members-only), `None` (private, disabled, unknown, and every other
/// host). A move to a lower audience narrows even when the code's
/// [`Visibility`] widens (public members-only to internal: an external
/// Guest stops reading), so the store resets on it (`Store::upsert_repo`).
#[derive(
    Debug, Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize,
)]
#[serde(rename_all = "snake_case")]
pub enum GuestAudience {
    #[default]
    None,
    NonExternal,
    Any,
}

impl GuestAudience {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::None => "none",
            Self::NonExternal => "non_external",
            Self::Any => "any",
        }
    }
    pub fn parse(s: &str) -> Option<Self> {
        Some(match s {
            "none" => Self::None,
            "non_external" => Self::NonExternal,
            "any" => Self::Any,
            _ => return None,
        })
    }
    /// True when moving from `self` to `to` may remove a Guest reader.
    pub fn narrows_to(self, to: GuestAudience) -> bool {
        to < self
    }
}

/// Repo metadata from inventory (design §2.3 notes). Never a permission
/// source on its own (S1, §4.7).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RepoMeta {
    pub key: RepoKey,
    pub repo_id: String,
    pub clone_url: String,
    pub default_branch: Option<String>,
    pub visibility: Visibility,
    pub archived: bool,
    /// ADO disabled or in maintenance.
    pub disabled: bool,
    pub fork_of: Option<RepoKey>,
    /// GitLab `repository_access_level=private` on a public project.
    pub repository_access_private: bool,
    /// GitLab: which Guests read the code (F7); `None` on other hosts.
    #[serde(default)]
    pub guest_audience: GuestAudience,
    pub etag: Option<String>,
    pub updated_at: Option<UnixMillis>,
}

/// An IdP subject (the OIDC `sub` of the caller).
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct PrincipalId(pub String);

/// An account on one host.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct HostAccount {
    pub host: HostId,
    pub account: String,
}

/// A group on one host.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct HostGroup {
    pub host: HostId,
    pub group: String,
}

/// A configured identity (sync account or a user's delegated credential).
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct IdentityId(pub String);

/// What a grant is attached to (design §4.1).
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(tag = "kind", content = "id", rename_all = "snake_case")]
pub enum Subject {
    Account(String),
    Group(String),
    /// Any authenticated user of the host.
    AllAuthenticated,
    /// GitLab internal.
    NonExternalAuthenticated,
    /// Gitea limited.
    NonRestricted,
    /// Public.
    Anonymous,
}

impl Subject {
    pub fn kind_str(&self) -> &'static str {
        match self {
            Self::Account(_) => "account",
            Self::Group(_) => "group",
            _ => "pseudo",
        }
    }
    pub fn id_str(&self) -> &str {
        match self {
            Self::Account(s) | Self::Group(s) => s,
            Self::AllAuthenticated => "all_authenticated",
            Self::NonExternalAuthenticated => "non_external_authenticated",
            Self::NonRestricted => "non_restricted",
            Self::Anonymous => "anonymous",
        }
    }
    pub fn from_parts(kind: &str, id: &str) -> Option<Self> {
        Some(match (kind, id) {
            ("account", a) => Self::Account(a.to_string()),
            ("group", g) => Self::Group(g.to_string()),
            ("pseudo", "all_authenticated") => Self::AllAuthenticated,
            ("pseudo", "non_external_authenticated") => Self::NonExternalAuthenticated,
            ("pseudo", "non_restricted") => Self::NonRestricted,
            ("pseudo", "anonymous") => Self::Anonymous,
            _ => return None,
        })
    }
}

/// The unit an ACL is expressed on. Only hosts with `ref_read_acl` (Gerrit)
/// produce `RepoRefClass`; every other host collapses to `Repo` (D18).
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum AclUnit {
    Repo { repo: RepoKey },
    RepoRefClass { repo: RepoKey, class: String },
}

impl AclUnit {
    pub fn repo(&self) -> &RepoKey {
        match self {
            Self::Repo { repo } | Self::RepoRefClass { repo, .. } => repo,
        }
    }
    /// Stable textual id used as the store key. The repo key is
    /// length-prefixed, so a `|` inside a host repo id or a class id can
    /// never make two units share an id.
    pub fn unit_id(&self) -> String {
        match self {
            Self::Repo { repo } => format!("repo|{}", repo.encode()),
            Self::RepoRefClass { repo, class } => {
                let k = repo.encode();
                format!("class|{}|{k}|{class}", k.len())
            }
        }
    }
}

/// How a `ref_read_acl` repo's units are laid out (design §19.5).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AclMode {
    /// One `Repo` unit: every Read rule in the chain is on `refs/*`.
    Repo,
    /// `RepoRefClass` units with a stored ref → class assignment.
    Classes,
}

impl AclMode {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Repo => "repo",
            Self::Classes => "classes",
        }
    }
    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "repo" => Some(Self::Repo),
            "classes" => Some(Self::Classes),
            _ => None,
        }
    }
}

/// One grant in a snapshot.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct Grant {
    pub subject: Subject,
    pub unit: AclUnit,
    /// Host-specific level (e.g. GitLab access level); informational.
    pub level: Option<i64>,
    /// When the grant rests on evidence older than its snapshot (a grant
    /// derived from stored facts, review M-C, perm-freshness), the time of
    /// that evidence: the grant counts as of the earlier of this and the
    /// snapshot's `as_of`. `None`: the snapshot's own read.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub evidence_as_of: Option<UnixMillis>,
}

/// What a snapshot covers.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum SnapshotScope {
    Repo { repo: RepoKey },
    User { account: HostAccount },
}

impl SnapshotScope {
    pub fn kind_str(&self) -> &'static str {
        match self {
            Self::Repo { .. } => "repo",
            Self::User { .. } => "user",
        }
    }
    pub fn subject(&self) -> String {
        match self {
            Self::Repo { repo } => repo.encode(),
            Self::User { account } => format!("{}:{}", account.host, account.account),
        }
    }
    pub fn host(&self) -> &HostId {
        match self {
            Self::Repo { repo } => &repo.host,
            Self::User { account } => &account.host,
        }
    }
}

/// Granularity of a snapshot.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Granularity {
    Repo,
    RepoRef { patterns: Vec<String> },
}

/// Why an expansion is known to under-report members (design §4.2).
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LossReason {
    ExternalSubgroupDropped,
    NestingUndocumented,
    GraphDepth1,
    Other(String),
}

/// A permission snapshot (design §4.2).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PermSnapshot {
    pub scope: SnapshotScope,
    /// Host time if known, else the request start.
    pub as_of: UnixMillis,
    pub granularity: Granularity,
    pub grants: Vec<Grant>,
    /// Repo scope only.
    pub visibility: Option<Visibility>,
    /// False when the adapter knows the expansion drops members. A lossy
    /// snapshot can only under-grant (leak-safe) and must be disclosed (S5).
    pub complete: bool,
    pub lossy: Vec<LossReason>,
    pub identity: IdentityId,
}

/// Repo lifecycle events (design §6.6).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum RepoEvent {
    Discovered {
        repo: RepoKey,
        repo_id: String,
    },
    Renamed {
        repo: RepoKey,
        from: String,
        to: String,
    },
    Transferred {
        repo: RepoKey,
        from: String,
        to: String,
    },
    VisibilityChanged {
        repo: RepoKey,
        from: Visibility,
        to: Visibility,
    },
    Archived {
        repo: RepoKey,
    },
    Unarchived {
        repo: RepoKey,
    },
    DefaultBranchChanged {
        repo: RepoKey,
        from: Option<String>,
        to: Option<String>,
    },
    Quarantined {
        repo: RepoKey,
        reason: String,
    },
    Unsynced {
        repo: RepoKey,
    },
    /// Only after guard confirmation (§3.3).
    Gone {
        repo: RepoKey,
    },
}

#[cfg(test)]
mod tests {
    use super::*;

    fn oid(c: char) -> Oid {
        Oid::new(std::iter::repeat_n(c, 40).collect::<String>()).unwrap()
    }

    #[test]
    fn host_id_rejects_separator_and_case() {
        assert!(HostId::new("bbdc-prod").is_ok());
        assert!(HostId::new("bbdc:prod").is_err());
        assert!(HostId::new("BBDC").is_err());
        assert!(HostId::new("").is_err());
        assert!(HostId::new("a".repeat(65)).is_err());
    }

    #[test]
    fn repo_key_round_trips_with_colons_in_repo_id() {
        let k = RepoKey::new(
            HostId::new("plain").unwrap(),
            HostRepoId::new("https://h.example.test/a:b.git").unwrap(),
        );
        assert_eq!(RepoKey::decode(&k.encode()).unwrap(), k);
    }

    #[test]
    fn oid_validation() {
        assert!(Oid::new("a".repeat(40)).is_ok());
        assert!(Oid::new("a".repeat(64)).is_ok());
        assert!(Oid::new("A".repeat(40)).is_err());
        assert!(Oid::new("a".repeat(39)).is_err());
        assert!(Oid::new("g".repeat(40)).is_err());
    }

    #[test]
    fn ref_name_validation() {
        for ok in [
            "refs/heads/main",
            "refs/tags/v1.0",
            "refs/heads/release/1.x",
        ] {
            assert!(valid_ref_name(ok), "{ok}");
        }
        for bad in [
            "",
            "main",
            "refs/heads/",
            "refs/heads/a..b",
            "refs/heads/a b",
            "refs/heads/.hidden",
            "refs/heads/x.lock",
            "refs/heads/a//b",
            "refs/heads/a@{1}",
            "refs/heads/a\u{7f}",
            "refs/heads/a*",
        ] {
            assert!(!valid_ref_name(bad), "{bad:?}");
        }
    }

    #[test]
    fn peeled_commit() {
        let t = RefTip::new("refs/tags/v1", oid('a'), Some(oid('b'))).unwrap();
        assert_eq!(t.commit(), &oid('b'));
        let h = RefTip::new("refs/heads/main", oid('a'), None).unwrap();
        assert_eq!(h.commit(), &oid('a'));
    }

    #[test]
    fn change_id_depends_on_generation_and_fields() {
        let k = RepoKey::new(HostId::new("h").unwrap(), HostRepoId::new("r").unwrap());
        let a = RefTip::new("refs/heads/m", oid('a'), None).unwrap();
        let b = RefTip::new("refs/heads/m", oid('b'), None).unwrap();
        let id1 = RefChange::compute_id(&k, "refs/heads/m", 1, Some(&a), Some(&b));
        let id1b = RefChange::compute_id(&k, "refs/heads/m", 1, Some(&a), Some(&b));
        let id3 = RefChange::compute_id(&k, "refs/heads/m", 3, Some(&a), Some(&b));
        let created = RefChange::compute_id(&k, "refs/heads/m", 1, None, Some(&b));
        assert_eq!(id1, id1b);
        assert_ne!(id1, id3);
        assert_ne!(id1, created);
    }

    #[test]
    fn time_never_panics() {
        assert!(UnixMillis::from_system(UNIX_EPOCH - Duration::from_secs(1)).is_err());
        let t = UnixMillis(1_000);
        assert_eq!(t.since(UnixMillis(5_000)), Duration::ZERO);
        assert_eq!(
            UnixMillis(i64::MAX).saturating_add(Duration::from_secs(1)),
            UnixMillis(i64::MAX)
        );
    }

    #[test]
    fn unit_ids_never_collide() {
        let h = HostId::new("g").unwrap();
        let a = AclUnit::RepoRefClass {
            repo: RepoKey::new(h.clone(), HostRepoId::new("a|b").unwrap()),
            class: "c".into(),
        };
        let b = AclUnit::RepoRefClass {
            repo: RepoKey::new(h.clone(), HostRepoId::new("a").unwrap()),
            class: "b|c".into(),
        };
        assert_ne!(a.unit_id(), b.unit_id());
        let r = AclUnit::Repo {
            repo: RepoKey::new(h, HostRepoId::new("a").unwrap()),
        };
        assert_ne!(r.unit_id(), b.unit_id());
    }

    #[test]
    fn subject_round_trip() {
        for s in [
            Subject::Account("u".into()),
            Subject::Group("g".into()),
            Subject::AllAuthenticated,
            Subject::NonExternalAuthenticated,
            Subject::NonRestricted,
            Subject::Anonymous,
        ] {
            assert_eq!(Subject::from_parts(s.kind_str(), s.id_str()), Some(s));
        }
        assert_eq!(Subject::from_parts("pseudo", "bogus"), None);
    }
}
