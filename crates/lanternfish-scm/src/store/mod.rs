//! The SQLite state store (design §11).
//!
//! WAL mode, `synchronous=FULL`, `foreign_keys=ON`, `BEGIN IMMEDIATE` for
//! every write. One writer ([`Store`] takes `&mut self` for writes).
//!
//! Invariants enforced by the API, not by convention:
//! - **S6.** `ref_tip` is written only by [`Store::commit_ref_changes`],
//!   which moves tips and inserts their outbox rows in one transaction.
//!   There is no bare tip upsert.
//! - **S1.** A repo enters with `perm_state = pending` and leaves it only
//!   when a repo-scope permission snapshot commits.
//! - **Guard.** [`Store::commit_perm_snapshot`] refuses an assessment from a
//!   suspect sweep, so a suspect sweep cannot add grants.
//! - **No regression.** A snapshot older than the committed one for the
//!   same scope is ignored ([`SnapshotCommit::Stale`]); a slow sweep cannot
//!   re-grant after a newer revocation.
//! - **No secrets.** Only [`SecretRef`] handles and token *hashes* are stored.

mod deny_pending;
mod enroll;
mod gerrit_layouts;
mod perm_read;
mod ref_state;
mod restore;
mod schema;
#[cfg(test)]
mod stored_values;
mod sync_error;

pub use deny_pending::DenyKey;
pub use ref_state::{
    HostOff, ObservedTip, PollFacts, RepoRefState, SYNC_HOLD_MAINTENANCE, SYNC_HOLD_REF_CAP,
    StoredHoldCause, SyncHoldCause,
};
pub use sync_error::{KIND_OBJECT_CHECK, SyncError, SyncErrorRecorded};

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use rusqlite::{Connection, OptionalExtension, Transaction, TransactionBehavior, params};
use serde::{Deserialize, Serialize};

use crate::caps::{HostCaps, WebhookKind};
use crate::cred::SecretRef;
use crate::guard::{Assessment, GuardMode};
use crate::host::{PageToken, SubHealth, SubScope};
use crate::model::{
    AclUnit, ChangeCause, DropReason, GuestAudience, HostId, HostRepoId, ModelError, Oid,
    PermSnapshot, RefChange, RefTip, RepoEvent, RepoKey, RepoMeta, SnapshotScope, UnixMillis,
    Visibility,
};
use crate::sink::{AclDelta, AclSink, RefChangeSink, RefClassChange, RepoEventSink};

pub use enroll::{
    AddDone, AuditRow, ENROLLED_PREFIX, EnrollAdd, EnrollKey, EnrollRefusal, EnrollSnapshot,
    EnrolledDesire, EnrolledRow, EnrolledState, LinkList, MAX_LIVE_ENROLLED, MAX_TOKEN_LIFE_MS,
    RotateDone, SuspendedBy, ct_eq32, has_enrolled_prefix, valid_enrolled_id,
};
pub use perm_read::{
    ExplicitFact, GrantFact, HostFreshness, HostPermFacts, IdpLinkOutcome, LinkFacts, LinkSource,
    OperatorLink, PermFacts, Reconciled, RepoPermFacts, explicit_principal_key,
};
pub use restore::{
    BackupInfo, HostResync, ResetDone, RestoreMarker, RestoreStatus, backup,
    carry_forward_enrolled, carry_forward_idp_retirements, integrity_check, mark_restore_pending,
};
pub use schema::{CURRENT_VERSION, ENROLLED_VERSION};

/// Store errors.
#[derive(Debug, thiserror::Error)]
pub enum StoreError {
    /// The store was written by a newer release (R55, `status/rollback.md`).
    /// The text names the remedy, because a rollback meets it first.
    #[error(
        "database schema version {found} is newer than supported {supported}: the store was \
         written by a newer lanternfish release; run that release again, or restore a backup \
         taken by this release (`lanternfish-daemon restore`), or start with an empty data_dir"
    )]
    NewerSchema { found: i64, supported: i64 },
    /// A read-only open (the serve role, `backup`) of a store this
    /// release's writable open has not migrated yet. Only a writable open
    /// migrates (`Store::open`).
    #[error(
        "database schema version {found} is older than supported {supported}: start this \
         release's daemon once, with any role (its start migrates the store), then retry"
    )]
    OlderSchema { found: i64, supported: i64 },
    /// `backup` of a store this release has not migrated: the copy is
    /// wanted as it is (before an upgrade), so the remedy is the release
    /// that wrote it, never a migration first.
    #[error(
        "database schema version {found} is older than supported {supported}: back this store \
         up with the lanternfish release that wrote it, before upgrading"
    )]
    OlderBackupSource { found: i64, supported: i64 },
    /// `backup` of a store a newer release migrated: only that release can
    /// copy it as it is.
    #[error(
        "database schema version {found} is newer than supported {supported}: back this store \
         up with the lanternfish release that wrote it"
    )]
    NewerBackupSource { found: i64, supported: i64 },
    #[error("journal_mode is {0:?}, expected wal")]
    NotWal(String),
    #[error("unknown host {0}")]
    UnknownHost(String),
    #[error("unknown repo {0}")]
    UnknownRepo(String),
    /// R77: names no ref. The text reaches the `reconcile_failed` log and
    /// `schedule.last_error` (R43 rule); the repo is the log line's own.
    #[error("a stored tip does not match the expected old tip; diff is stale")]
    TipConflict,
    #[error("invalid ref update: {0}")]
    InvalidUpdate(String),
    #[error("a suspect sweep may not commit a permission snapshot (design §3.3)")]
    SuspectSweep,
    #[error("snapshot grants a unit outside its scope: {0}")]
    GrantOutOfScope(String),
    #[error("corrupt row: {0}")]
    Corrupt(String),
    /// A read-only open of a store that carries the restore marker: only a
    /// writable open may reset it (TM-G5), and nothing may be served from
    /// it before.
    #[error("the store was restored and its permissions are not reset yet (restore_pending)")]
    RestorePending,
    /// The store file is in rollback-journal mode (every `backup` is) but
    /// a `-wal` file lies next to it: the WAL of another database (a store
    /// whose process died before a hand-copied backup replaced it).
    /// Replaying it would corrupt the file and could erase the restore
    /// marker (TM-G5), so neither open proceeds.
    #[error("{0}")]
    ForeignWal(String),
    /// A refused enrollment write (R124).
    #[error(transparent)]
    Enroll(#[from] EnrollRefusal),
    #[error(transparent)]
    Model(#[from] ModelError),
    #[error(transparent)]
    Sql(#[from] rusqlite::Error),
    #[error(transparent)]
    Json(#[from] serde_json::Error),
}

pub type Result<T, E = StoreError> = std::result::Result<T, E>;

/// Current reason for a Gerrit structure hold in the operator store.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StructureHoldCause {
    Classes,
    ReachBudget,
    ReachTimeout,
}

impl StructureHoldCause {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Classes => "classes",
            Self::ReachBudget => "reach_budget",
            Self::ReachTimeout => "reach_timeout",
        }
    }
}

/// Repo lifecycle state.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RepoState {
    Active,
    Quarantined,
    Unsynced,
    Suspended,
    Gone,
}

impl RepoState {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Active => "active",
            Self::Quarantined => "quarantined",
            Self::Unsynced => "unsynced",
            Self::Suspended => "suspended",
            Self::Gone => "gone",
        }
    }
    fn parse(s: &str) -> Result<Self> {
        Ok(match s {
            "active" => Self::Active,
            "quarantined" => Self::Quarantined,
            "unsynced" => Self::Unsynced,
            "suspended" => Self::Suspended,
            "gone" => Self::Gone,
            _ => return Err(StoreError::Corrupt(format!("repo state {s:?}"))),
        })
    }
}

/// Permission state of a repo (S1).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PermState {
    Pending,
    Ok,
    Suspect,
}

impl PermState {
    fn parse(s: &str) -> Result<Self> {
        Ok(match s {
            "pending" => Self::Pending,
            "ok" => Self::Ok,
            "suspect" => Self::Suspect,
            _ => return Err(StoreError::Corrupt(format!("perm state {s:?}"))),
        })
    }
}

/// A configured host.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HostRecord {
    pub id: HostId,
    pub base_url: String,
    pub caps: HostCaps,
    pub guard_mode: GuardMode,
}

/// A stored repo.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RepoRecord {
    pub key: RepoKey,
    pub repo_id: String,
    pub clone_url: String,
    pub default_branch: Option<String>,
    pub visibility: Visibility,
    pub archived: bool,
    pub disabled: bool,
    pub fork_of: Option<RepoKey>,
    pub state: RepoState,
    pub perm_state: PermState,
    pub perm_as_of: Option<UnixMillis>,
    pub mirror_path: Option<PathBuf>,
    pub discovered_at: UnixMillis,
}

/// Result of [`Store::upsert_repo`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RepoUpsert {
    pub discovered: bool,
    pub events: Vec<RepoEvent>,
}

/// One ref's desired movement inside a [`RefBatch`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TipUpdate {
    pub name: String,
    /// The tip the diff was computed against. Must equal the stored tip, or
    /// the whole batch fails with [`StoreError::TipConflict`].
    pub expected_old: Option<RefTip>,
    /// `None` deletes the ref.
    pub new: Option<RefTip>,
    /// Required when `new` is `None` because policy or budget dropped the
    /// ref (it is then recorded in `ref_dropped`, S5).
    pub reason: Option<DropReason>,
}

/// All movements of one repo from one reconcile.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RefBatch {
    pub cause: ChangeCause,
    pub observed_at: UnixMillis,
    pub mirror: PathBuf,
    pub updates: Vec<TipUpdate>,
}

/// A row of `ref_dropped`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DroppedRef {
    pub oid: Option<Oid>,
    pub reason: DropReason,
    pub tip_time: Option<UnixMillis>,
}

/// A default-branch change the reconciler learned from the remote `HEAD`,
/// applied only if the stored default is still `expected`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HeadUpdate {
    pub expected: Option<String>,
    pub new: String,
}

/// An undelivered outbox row.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OutboxEvent {
    Ref(RefChange),
    Repo {
        seq: u64,
        id: [u8; 32],
        event: RepoEvent,
    },
    Acl {
        seq: u64,
        id: [u8; 32],
        delta: AclDelta,
    },
}

impl OutboxEvent {
    pub fn seq(&self) -> u64 {
        match self {
            Self::Ref(c) => c.seq,
            Self::Repo { seq, .. } | Self::Acl { seq, .. } => *seq,
        }
    }
}

/// Why the dispatcher left an outbox row undelivered in place (R55).
///
/// A row is held only when it reads as written by a **newer release**: a
/// rollback then keeps syncing, and a later release can still deliver it.
/// A row no release writes (a known kind whose payload is not JSON, an
/// `event_id` that is not 32 bytes, a ref payload whose id differs from the
/// row's) is store damage and stays fatal ([`StoreError::Corrupt`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum HeldReason {
    /// The row's `kind` column names a kind this build does not know. The
    /// column's `CHECK` allows only `ref`, `repo` and `acl`, so a new kind
    /// also needs a schema migration, which an older build refuses at open
    /// ([`StoreError::NewerSchema`]); held here all the same.
    UnknownKind,
    /// A known kind whose payload is JSON that this build's types do not
    /// accept: a repo-event kind it does not know (`{"kind": "…"}`), a new
    /// variant of an inner enum (a change cause, a drop reason, an ACL
    /// unit), or a new required field.
    NewerPayload,
}

impl HeldReason {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::UnknownKind => "unknown_kind",
            Self::NewerPayload => "newer_payload",
        }
    }
}

/// The outbox rows of one label that a dispatch pass held.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HeldRows {
    /// The row's `kind` column, or for a `repo` row `repo/` followed by the
    /// payload's own `kind` string (the event kind a newer release wrote).
    /// Each part is cut at [`HELD_LABEL_MAX`] characters and keeps only
    /// `[A-Za-z0-9_.-]` (anything else reads `?`); no other payload value
    /// is ever used. Labels past [`HELD_LABELS_MAX`] in one pass are
    /// counted under `other`.
    pub label: String,
    pub reason: HeldReason,
    /// The lowest held `seq` of this label in the pass.
    pub first_seq: u64,
    pub count: u64,
}

/// What [`Store::dispatch_pass`] did.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct DispatchReport {
    /// Rows delivered and marked delivered.
    pub acked: usize,
    /// Rows left undelivered in place, by label, in label order.
    pub held: Vec<HeldRows>,
}

/// The most undelivered outbox rows [`Store::outbox_counts`] decodes per
/// call (R68 review L2); past it, `pending` is an upper bound and `held` a
/// lower bound (their sum stays exact).
pub const OUTBOX_COUNT_DECODE_CAP: u64 = 4096;

/// [`Store::outbox_counts`]: the whole outbox, undelivered rows only.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct OutboxCounts {
    /// Undelivered rows this build does not hold: known rows the dispatcher
    /// delivers at its next pass, and damaged rows it stops on (past
    /// [`OUTBOX_COUNT_DECODE_CAP`], also the rows not decoded).
    pub pending: u64,
    /// Rows held because a newer release wrote them ([`HeldReason`]) (past
    /// the cap, those among the decoded rows).
    pub held: u64,
}

/// The longest label of [`HeldRows`].
pub const HELD_LABEL_MAX: usize = 48;
/// The most distinct labels one pass reports; the rest go under `other`.
pub const HELD_LABELS_MAX: usize = 32;

/// A name for a log line: `[A-Za-z0-9_.-]` kept, anything else `?`, cut at
/// [`HELD_LABEL_MAX`] characters.
fn held_label_part(s: &str) -> String {
    s.chars()
        .take(HELD_LABEL_MAX)
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | '-') {
                c
            } else {
                '?'
            }
        })
        .collect()
}

/// One decoded outbox row. Short-lived: the event is moved out at once.
#[allow(clippy::large_enum_variant)]
enum Decoded {
    Event(OutboxEvent),
    Held { label: String, reason: HeldReason },
}

/// Decode one outbox row (R55): a known event, a row held as written by a
/// newer release, or [`StoreError::Corrupt`] for a row no release writes.
fn decode_outbox_row(seq: u64, kind: &str, id: Vec<u8>, payload: &str) -> Result<Decoded> {
    if !matches!(kind, "ref" | "repo" | "acl") {
        return Ok(Decoded::Held {
            label: held_label_part(kind),
            reason: HeldReason::UnknownKind,
        });
    }
    let id = id_array(id).map_err(|_| {
        StoreError::Corrupt(format!(
            "outbox {seq}: event id is not 32 bytes; the store is damaged: restore a backup"
        ))
    })?;
    // Not JSON: no release writes that. The serde error names a line and
    // a column, never the text.
    let value: serde_json::Value = serde_json::from_str(payload).map_err(|e| {
        StoreError::Corrupt(format!(
            "outbox {seq}: {kind} payload is not JSON ({e}); the store is damaged: restore a backup"
        ))
    })?;
    let label = if kind == "repo" {
        match value.get("kind").and_then(serde_json::Value::as_str) {
            Some(t) => format!("repo/{}", held_label_part(t)),
            None => "repo".to_string(),
        }
    } else {
        kind.to_string()
    };
    let newer = || Decoded::Held {
        label: label.clone(),
        reason: HeldReason::NewerPayload,
    };
    Ok(match kind {
        "ref" => match serde_json::from_value::<RefChange>(value) {
            Ok(mut c) => {
                c.seq = seq;
                if c.id != id {
                    return Err(StoreError::Corrupt(format!(
                        "outbox {seq}: payload id differs from row id"
                    )));
                }
                Decoded::Event(OutboxEvent::Ref(c))
            }
            Err(_) => newer(),
        },
        "repo" => match serde_json::from_value(value) {
            Ok(event) => Decoded::Event(OutboxEvent::Repo { seq, id, event }),
            Err(_) => newer(),
        },
        _ => match serde_json::from_value(value) {
            Ok(delta) => Decoded::Event(OutboxEvent::Acl { seq, id, delta }),
            Err(_) => newer(),
        },
    })
}

/// Known events gathered by [`Store::gather_outbox`].
struct Gathered {
    events: Vec<OutboxEvent>,
    held: Vec<(u64, String, HeldReason)>,
    /// The highest `seq` read (`after` when nothing was read).
    last_seq: u64,
    /// No undelivered row after `last_seq` was left unread.
    exhausted: bool,
}

/// Result of [`Store::commit_perm_snapshot`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SnapshotCommit {
    Committed {
        snapshot_id: i64,
        epoch: u64,
    },
    /// A newer snapshot for the same scope is already committed; nothing
    /// changed.
    Stale {
        committed_as_of: UnixMillis,
    },
    /// The sweep was suspect: nothing committed, its deny evidence
    /// suspended (see [`Store::record_suspect_sweep`]).
    Suspect {
        suspended: usize,
        epoch: Option<u64>,
    },
}

/// The committed snapshot for a scope.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StoredSnapshot {
    pub snapshot_id: i64,
    pub as_of: UnixMillis,
    /// The sync identity that committed it (R87: tells the Bitbucket Cloud
    /// token-less snapshot from a delegated token's listing).
    pub identity: crate::model::IdentityId,
    pub complete: bool,
    pub lossy: Vec<crate::model::LossReason>,
    pub grants: Vec<crate::model::Grant>,
}

/// A subscription to register.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NewSubscription<'a> {
    pub id: &'a str,
    pub host: &'a HostId,
    pub host_sub_id: Option<&'a str>,
    pub kind: WebhookKind,
    pub scope: &'a SubScope,
    /// The per-subscription URL token; only its hash is stored.
    pub token: &'a [u8],
    pub secret: Option<&'a SecretRef>,
    pub created_by: Option<&'a str>,
}

/// Stored subscription health.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SubscriptionStatus {
    pub health: SubHealth,
    pub last_delivery_at: Option<UnixMillis>,
    pub last_verified_at: Option<UnixMillis>,
}

/// `<data root>/scm/state.sqlite` (merge item M3, computed locally so
/// `lanternfish-core` stays untouched).
pub fn default_path(data_root: &Path) -> PathBuf {
    data_root.join("scm").join("state.sqlite")
}

fn token_hash(token: &[u8]) -> [u8; 32] {
    let mut h = blake3::Hasher::new();
    h.update(b"lanternfish-scm/sub-token/v1\0");
    h.update(token);
    *h.finalize().as_bytes()
}

fn id_array(v: Vec<u8>) -> Result<[u8; 32]> {
    v.try_into()
        .map_err(|_| StoreError::Corrupt("event id is not 32 bytes".into()))
}

fn tip_from_row(name: String, oid: String, peeled: Option<String>) -> Result<RefTip> {
    Ok(RefTip {
        name,
        oid: Oid::new(oid)?,
        peeled: peeled.map(Oid::new).transpose()?,
    })
}

fn next_outbox_nonce(tx: &Transaction<'_>) -> Result<i64> {
    let cur: Option<i64> = tx
        .query_row(
            "SELECT seq FROM sqlite_sequence WHERE name = 'outbox'",
            [],
            |r| r.get(0),
        )
        .optional()?;
    Ok(cur.unwrap_or(0) + 1)
}

fn insert_repo_event(
    tx: &Transaction<'_>,
    ev: &RepoEvent,
    repo: &RepoKey,
    now: UnixMillis,
) -> Result<()> {
    let payload = serde_json::to_string(ev)?;
    let nonce = next_outbox_nonce(tx)?;
    let mut h = blake3::Hasher::new();
    h.update(b"lanternfish-scm/repo-event/v1\0");
    h.update(&nonce.to_le_bytes());
    h.update(payload.as_bytes());
    // R55 writer invariant: every outbox row has a 32-byte `event_id` and a
    // JSON `payload_json`. A build since R55 treats a row without them as
    // store damage and stops (`decode_outbox_row`), so changing either (a
    // wider id, another payload encoding) needs a schema bump, which older
    // builds refuse cleanly at open. Pinned by
    // `store::tests::every_written_outbox_row_has_a_32_byte_id_and_json`.
    tx.execute(
        "INSERT INTO outbox (kind, event_id, repo_key, payload_json, created_at) VALUES ('repo', ?1, ?2, ?3, ?4)",
        params![h.finalize().as_bytes().as_slice(), repo.encode(), payload, now.0],
    )?;
    Ok(())
}

/// [`Store::record_suspect_sweep`] inside the caller's transaction (R115:
/// a suspect batch is one transaction, N5).
fn record_suspect_tx(
    tx: &Transaction<'_>,
    scope: &SnapshotScope,
    observed: Option<&PermSnapshot>,
    assessment: &Assessment,
    sweep_id: Option<i64>,
    now: UnixMillis,
) -> Result<SuspectRecord> {
    if !assessment.is_suspect() {
        return Err(StoreError::InvalidUpdate(
            "record_suspect_sweep needs a suspect assessment".into(),
        ));
    }
    if let Some(o) = observed
        && &o.scope != scope
    {
        return Err(StoreError::InvalidUpdate(
            "observed snapshot is for another scope".into(),
        ));
    }
    let host = scope.host().clone();
    let (kind, subject) = (scope.kind_str(), scope.subject());
    let mut suspended = 0usize;
    let mut units: BTreeMap<String, AclUnit> = BTreeMap::new();
    if assessment.apply_suspensions {
        let mut st = tx.prepare(
            "SELECT u.repo_key, u.kind, u.ref_patterns_json, g.subject_kind, g.subject_id
             FROM perm_snapshot p JOIN perm_grant g USING (snapshot_id) JOIN acl_unit u USING (unit_id)
             WHERE p.host_id = ?1 AND p.scope_kind = ?2 AND p.subject = ?3 AND p.current = 1",
        )?;
        let rows = st.query_map(params![host.as_str(), kind, subject], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, Option<String>>(2)?,
                r.get::<_, String>(3)?,
                r.get::<_, String>(4)?,
            ))
        })?;
        let mut deny = Vec::new();
        for row in rows {
            let (rk, uk, pat, sk, sid) = row?;
            let unit = unit_of(&rk, &uk, pat)?;
            let still = observed.is_some_and(|o| {
                o.grants.iter().any(|g| {
                    g.unit == unit && g.subject.kind_str() == sk && g.subject.id_str() == sid
                })
            });
            if !still {
                deny.push((unit, sk, sid));
            }
        }
        drop(st);
        let reason = format!(
            "suspect_sweep:{}",
            serde_json::to_string(&assessment.suspect)?
        );
        // The deny evidence is as new as the sweep's observation; only
        // a good snapshot at least that new may lift it.
        let since = observed.map_or(now, |o| o.as_of);
        for (unit, sk, sid) in deny {
            let exists: bool = tx
                .query_row(
                    "SELECT 1 FROM suspension WHERE unit_id = ?1 AND subject_kind = ?2 AND subject_id = ?3",
                    params![unit.unit_id(), sk, sid],
                    |_| Ok(true),
                )
                .optional()?
                .unwrap_or(false);
            if exists {
                tx.execute(
                    "UPDATE suspension SET since = MAX(since, ?4)
                     WHERE unit_id = ?1 AND subject_kind = ?2 AND subject_id = ?3",
                    params![unit.unit_id(), sk, sid, since.0],
                )?;
            } else {
                tx.execute(
                    "INSERT INTO suspension
                        (unit_id, subject_kind, subject_id, reason, since, sweep_id, scope_host, scope_kind, scope_subject)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
                    params![unit.unit_id(), sk, sid, reason, since.0, sweep_id, host.as_str(), kind, subject],
                )?;
                suspended += 1;
            }
            units.insert(unit.unit_id(), unit);
        }
    }
    if let SnapshotScope::Repo { repo } = scope {
        tx.execute(
            "UPDATE repo SET perm_state = 'suspect' WHERE repo_key = ?1 AND perm_state = 'ok'",
            params![repo.encode()],
        )?;
    }
    if let Some(id) = sweep_id {
        tx.execute(
            "UPDATE sweep SET suspect = 1 WHERE sweep_id = ?1",
            params![id],
        )?;
    }
    if assessment.alert {
        tx.execute(
            "INSERT INTO alert (host_id, kind, detail, raised_at) VALUES (?1, 'suspect_sweep', ?2, ?3)",
            params![
                host.as_str(),
                serde_json::to_string(&serde_json::json!({
                    "scope": kind,
                    "subject": subject,
                    "reasons": assessment.suspect,
                    "suspended": suspended,
                }))?,
                now.0
            ],
        )?;
    }
    let epoch = if units.is_empty() {
        None
    } else {
        Some(bump_epoch(tx, units.into_values().collect(), now)?)
    };
    Ok(SuspectRecord { suspended, epoch })
}

fn bump_epoch(tx: &Transaction<'_>, units: Vec<AclUnit>, now: UnixMillis) -> Result<u64> {
    bump_epoch_with(tx, units, Vec::new(), now)
}

fn bump_epoch_with(
    tx: &Transaction<'_>,
    units: Vec<AclUnit>,
    ref_classes: Vec<RefClassChange>,
    now: UnixMillis,
) -> Result<u64> {
    tx.execute("UPDATE acl_epoch SET epoch = epoch + 1 WHERE id = 1", [])?;
    let epoch: i64 = tx.query_row("SELECT epoch FROM acl_epoch WHERE id = 1", [], |r| r.get(0))?;
    let epoch = epoch as u64;
    insert_acl_outbox(tx, epoch, units, ref_classes, now)?;
    Ok(epoch)
}

/// The outbox row of a published ACL epoch.
fn insert_acl_outbox(
    tx: &Transaction<'_>,
    epoch: u64,
    units: Vec<AclUnit>,
    ref_classes: Vec<RefClassChange>,
    now: UnixMillis,
) -> Result<()> {
    let delta = AclDelta {
        epoch,
        units,
        ref_classes,
    };
    let mut h = blake3::Hasher::new();
    h.update(b"lanternfish-scm/acl-epoch/v1\0");
    h.update(&epoch.to_le_bytes());
    // R55 writer invariant: every outbox row has a 32-byte `event_id` and a
    // JSON `payload_json`. A build since R55 treats a row without them as
    // store damage and stops (`decode_outbox_row`), so changing either (a
    // wider id, another payload encoding) needs a schema bump, which older
    // builds refuse cleanly at open. Pinned by
    // `store::tests::every_written_outbox_row_has_a_32_byte_id_and_json`.
    tx.execute(
        "INSERT INTO outbox (kind, event_id, payload_json, created_at) VALUES ('acl', ?1, ?2, ?3)",
        params![
            h.finalize().as_bytes().as_slice(),
            serde_json::to_string(&delta)?,
            now.0
        ],
    )?;
    Ok(())
}

/// A subscription health as its row's `state` and `state_detail`.
fn sub_health_row(h: &SubHealth) -> (&'static str, Option<String>) {
    let detail = match h {
        SubHealth::Degraded(r) => Some(r.clone()),
        SubHealth::Disabled { by_host } => Some(by_host.to_string()),
        _ => None,
    };
    (h.as_str(), detail)
}

/// A `subscription` row's `state` and `state_detail` as written by
/// [`Store::set_subscription_health`]; `None` for a state this build does
/// not write.
fn sub_health_from_row(state: &str, detail: Option<String>) -> Option<SubHealth> {
    Some(match state {
        "healthy" => SubHealth::Healthy,
        "degraded" => SubHealth::Degraded(detail.unwrap_or_default()),
        "disabled" => SubHealth::Disabled {
            by_host: detail.as_deref() == Some("true"),
        },
        "missing" => SubHealth::Missing,
        "unmanaged" => SubHealth::Unmanaged,
        "unsupported" => SubHealth::Unsupported,
        _ => return None,
    })
}

fn unit_of(repo_key: &str, kind: &str, pat: Option<String>) -> Result<AclUnit> {
    let repo = RepoKey::decode(repo_key)?;
    Ok(match kind {
        "repo" => AclUnit::Repo { repo },
        _ => AclUnit::RepoRefClass {
            repo,
            class: pat.unwrap_or_default(),
        },
    })
}

/// Every stored ACL unit of a repo, plus its repo unit.
fn repo_units(tx: &Transaction<'_>, key: &RepoKey) -> Result<Vec<AclUnit>> {
    let mut st = tx.prepare(
        "SELECT repo_key, kind, ref_patterns_json FROM acl_unit WHERE repo_key = ?1 ORDER BY unit_id",
    )?;
    let rows = st.query_map(params![key.encode()], |r| {
        Ok((
            r.get::<_, String>(0)?,
            r.get::<_, String>(1)?,
            r.get::<_, Option<String>>(2)?,
        ))
    })?;
    let mut out: BTreeMap<String, AclUnit> = BTreeMap::new();
    for row in rows {
        let (rk, k, pat) = row?;
        let u = unit_of(&rk, &k, pat)?;
        out.insert(u.unit_id(), u);
    }
    let repo_unit = AclUnit::Repo { repo: key.clone() };
    out.entry(repo_unit.unit_id()).or_insert(repo_unit);
    Ok(out.into_values().collect())
}

/// Fail a repo's permissions closed at `now` (design §4.1, §4.4, S1, S3):
/// back to `pending` until a repo snapshot taken after `now` commits, and
/// every current **user-scope** grant on the repo's units is removed (a
/// user sweep saw the repo through the state that just ended, e.g. its old
/// public visibility). User snapshots taken before `now` can no longer
/// grant the repo either (see [`Store::commit_perm_snapshot`]). Returns
/// the units whose readers changed.
fn reset_repo_perms(tx: &Transaction<'_>, key: &RepoKey, now: UnixMillis) -> Result<Vec<AclUnit>> {
    let k = key.encode();
    tx.execute(
        "UPDATE repo SET perm_state = 'pending',
                         perm_reset_at = MAX(COALESCE(perm_reset_at, ?2), ?2)
         WHERE repo_key = ?1",
        params![k, now.0],
    )?;
    tx.execute(
        "DELETE FROM perm_grant
         WHERE unit_id IN (SELECT unit_id FROM acl_unit WHERE repo_key = ?1)
           AND snapshot_id IN (SELECT snapshot_id FROM perm_snapshot WHERE scope_kind = 'user' AND current = 1)",
        params![k],
    )?;
    repo_units(tx, key)
}

/// Retire every authorization derived from an obsolete Gerrit layout in the
/// same epoch. An empty classes layout denies all refs, including to a
/// reader holding an independent repo-wide explicit grant. Keep that grant
/// and permissions on other projects intact.
fn invalidate_gerrit_layout_tx(
    tx: &Transaction<'_>,
    repo: &RepoKey,
    now: UnixMillis,
) -> Result<()> {
    let k = repo.encode();
    let units = reset_repo_perms(tx, repo, now)?;
    let mut changes = vec![RefClassChange::Mode {
        repo: repo.clone(),
        mode: crate::model::AclMode::Classes,
    }];
    {
        let mut stmt =
            tx.prepare("SELECT ref_name FROM ref_class WHERE repo_key = ?1 ORDER BY ref_name")?;
        let names = stmt.query_map(params![k], |r| r.get(0))?;
        for name in names {
            changes.push(RefClassChange::Cleared {
                repo: repo.clone(),
                r#ref: name?,
            });
        }
    }
    tx.execute("DELETE FROM ref_class WHERE repo_key = ?1", params![k])?;
    tx.execute("DELETE FROM acl_structure WHERE repo_key = ?1", params![k])?;
    tx.execute(
        "INSERT INTO acl_mode (repo_key, mode, set_at) VALUES (?1, 'classes', ?2)
                ON CONFLICT(repo_key) DO UPDATE SET mode = excluded.mode, set_at = excluded.set_at",
        params![k, now.0],
    )?;
    bump_epoch_with(tx, units, changes, now)?;
    Ok(())
}

/// The v1 saved format did not contain a derivation digest. Its permissions
/// must already be closed when a separate serve process opens schema 17.
/// A Gerrit repo with layout rows but no saved structure is equally unverifiable.
fn retire_v16_gerrit_layouts(tx: &Transaction<'_>) -> Result<()> {
    let mut stmt = tx.prepare(
        "SELECT r.repo_key FROM repo r JOIN host h USING (host_id)
         WHERE h.kind = 'gerrit' AND
            (EXISTS (SELECT 1 FROM acl_mode m WHERE m.repo_key = r.repo_key)
             OR EXISTS (SELECT 1 FROM acl_structure s WHERE s.repo_key = r.repo_key)
             OR EXISTS (SELECT 1 FROM ref_class c WHERE c.repo_key = r.repo_key))
         ORDER BY r.repo_key",
    )?;
    let keys = stmt
        .query_map([], |r| r.get::<_, String>(0))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    let now = UnixMillis::now();
    for k in keys {
        invalidate_gerrit_layout_tx(tx, &RepoKey::decode(&k)?, now)?;
    }
    Ok(())
}

/// [`Store::set_repo_state`] inside `tx`: the state, its event, the
/// permission reset or the repo unit, and the epoch bump. Returns the new
/// ACL epoch.
fn set_repo_state_tx(
    tx: &Transaction<'_>,
    key: &RepoKey,
    state: RepoState,
    detail: &str,
    now: UnixMillis,
) -> Result<u64> {
    let gone_at = (state == RepoState::Gone).then_some(now.0);
    let n = tx.execute(
        "UPDATE repo SET state = ?2, gone_at = COALESCE(?3, gone_at) WHERE repo_key = ?1",
        params![key.encode(), state.as_str(), gone_at],
    )?;
    if n == 0 {
        return Err(StoreError::UnknownRepo(key.encode()));
    }
    let ev = match state {
        RepoState::Quarantined => Some(RepoEvent::Quarantined {
            repo: key.clone(),
            reason: detail.to_string(),
        }),
        RepoState::Unsynced => Some(RepoEvent::Unsynced { repo: key.clone() }),
        RepoState::Gone => Some(RepoEvent::Gone { repo: key.clone() }),
        RepoState::Active | RepoState::Suspended => None,
    };
    if let Some(ev) = ev {
        insert_repo_event(tx, &ev, key, now)?;
    }
    // Permissions can no longer be kept current for an unsynced,
    // suspended or gone repo: fail closed (the design's
    // `perm_state = unsynced` is `pending` + `state = unsynced`). A
    // quarantine is a mirror-cap condition; its permissions are still
    // swept, so they stay as they are.
    if state == RepoState::Gone {
        // R52 (review L7): a gone repo keeps no saved structure and no
        // structure hold (a re-created project starts from nothing).
        tx.execute(
            "DELETE FROM acl_structure WHERE repo_key = ?1",
            params![key.encode()],
        )?;
        tx.execute(
            "DELETE FROM repo_structure_hold WHERE repo_key = ?1",
            params![key.encode()],
        )?;
    }
    let units = match state {
        RepoState::Unsynced | RepoState::Suspended | RepoState::Gone => {
            reset_repo_perms(tx, key, now)?
        }
        RepoState::Active | RepoState::Quarantined => {
            vec![AclUnit::Repo { repo: key.clone() }]
        }
    };
    bump_epoch(tx, units, now)
}

/// Result of [`Store::unquarantine`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Unquarantined {
    /// The ACL epoch the state change was published at.
    pub epoch: u64,
    /// Whether the repo had a schedule row to make due (without one, the
    /// sync role's scheduler adds it due at once).
    pub schedule_reset: bool,
    /// `repo_cap` drops deleted (only for a repo that stores no ref).
    pub repo_cap_drops_cleared: usize,
}

/// Result of a suspect sweep's write (design §3.3).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SuspectRecord {
    /// Grants suspended now (0 in `hold` mode).
    pub suspended: usize,
    /// The ACL epoch the suspensions were published at, if any.
    pub epoch: Option<u64>,
}

/// Refuse a store file in rollback-journal mode (header bytes 18 and 19
/// both 1, as every `backup` is written) that has a `-wal` file next to
/// it. A store that was ever opened in WAL mode keeps 2 there, so such a
/// WAL belongs to another database: the store a hand-copied backup
/// replaced, left behind when its process died. SQLite would replay it
/// onto the copy at the first WAL-mode open, corrupting the file and
/// possibly erasing the restore marker, so the reset would not run
/// (TM-G5). Checked before any connection is opened.
pub(crate) fn refuse_foreign_wal(path: &Path) -> Result<()> {
    use std::io::Read;
    let mut head = [0u8; 20];
    let read = std::fs::File::open(path).and_then(|mut f| f.read_exact(&mut head));
    match read {
        Ok(()) => {}
        // Absent, or too short to be a database yet: nothing to replay
        // onto (SQLite reports a damaged file itself).
        Err(e)
            if matches!(
                e.kind(),
                std::io::ErrorKind::NotFound | std::io::ErrorKind::UnexpectedEof
            ) =>
        {
            return Ok(());
        }
        Err(e) => {
            return Err(StoreError::Corrupt(format!(
                "reading {}: {e}",
                path.display()
            )));
        }
    }
    if !head.starts_with(b"SQLite format 3\0") || (head[18], head[19]) == (2, 2) {
        return Ok(());
    }
    let wal = PathBuf::from(format!("{}-wal", path.display()));
    match std::fs::symlink_metadata(&wal) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        _ => Err(StoreError::ForeignWal(format!(
            "{} is a rollback-journal database (a backup copy) but {} exists: it is the \
             write-ahead log of the store this file replaced and would be replayed onto it. \
             Stop all daemon roles, preserve the displaced files and move the mismatched \
             {} and {}-shm aside. Run `lanternfish-daemon restore` from a sound separate backup, \
             then reapply any missing IdP link retirements before serving (operator guide §7)",
            path.display(),
            wal.display(),
            wal.display(),
            path.display()
        ))),
    }
}

/// The store.
#[derive(Debug)]
pub struct Store {
    conn: Connection,
    path: PathBuf,
    /// The restore reset this open ran, if any.
    reset: Option<ResetDone>,
}

impl Store {
    /// Open (creating if needed) and migrate. Refuses a newer schema and a
    /// database that will not enter WAL mode.
    pub fn open(path: &Path) -> Result<Self> {
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir)
                .map_err(|e| StoreError::Corrupt(format!("create {}: {e}", dir.display())))?;
        }
        refuse_foreign_wal(path)?;
        let mut conn = Connection::open(path)?;
        let mode: String =
            conn.pragma_update_and_check(None, "journal_mode", "WAL", |r| r.get(0))?;
        if !mode.eq_ignore_ascii_case("wal") {
            return Err(StoreError::NotWal(mode));
        }
        conn.pragma_update(None, "synchronous", "FULL")?;
        conn.pragma_update(None, "foreign_keys", "ON")?;
        conn.busy_timeout(std::time::Duration::from_secs(10))?;
        Self::migrate(&mut conn)?;
        // A restored store forgets its permissions before anything reads
        // or writes it (TM-G5; [`restore`]).
        let reset = restore::reset_if_marked(&mut conn, UnixMillis::now())?;
        Ok(Self {
            conn,
            path: path.to_path_buf(),
            reset,
        })
    }

    /// The restore reset this open ran (`None`: the store was not marked).
    pub fn reset_on_open(&self) -> Option<&ResetDone> {
        self.reset.as_ref()
    }

    fn migrate(conn: &mut Connection) -> Result<()> {
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        tx.execute_batch("CREATE TABLE IF NOT EXISTS schema_version (id INTEGER PRIMARY KEY CHECK (id = 1), version INTEGER NOT NULL)")?;
        let found: i64 = tx
            .query_row("SELECT version FROM schema_version WHERE id = 1", [], |r| {
                r.get(0)
            })
            .optional()?
            .unwrap_or(0);
        if found > CURRENT_VERSION {
            return Err(StoreError::NewerSchema {
                found,
                supported: CURRENT_VERSION,
            });
        }
        for (i, sql) in schema::MIGRATIONS.iter().enumerate().skip(found as usize) {
            tx.execute_batch(sql)?;
            if i + 1 == 17 {
                retire_v16_gerrit_layouts(&tx)?;
            }
            tx.execute("INSERT INTO schema_version (id, version) VALUES (1, ?1) ON CONFLICT(id) DO UPDATE SET version = excluded.version", params![i as i64 + 1])?;
        }
        tx.commit()?;
        Ok(())
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn schema_version(&self) -> Result<i64> {
        Ok(self
            .conn
            .query_row("SELECT version FROM schema_version WHERE id = 1", [], |r| {
                r.get(0)
            })?)
    }

    pub fn acl_epoch(&self) -> Result<u64> {
        let e: i64 = self
            .conn
            .query_row("SELECT epoch FROM acl_epoch WHERE id = 1", [], |r| r.get(0))?;
        Ok(e as u64)
    }

    // ---- hosts ---------------------------------------------------------

    pub fn upsert_host(&mut self, h: &HostRecord, now: UnixMillis) -> Result<()> {
        self.write_host(h, now, true)
    }

    /// Register defaults without replacing the host another role just bound.
    pub fn insert_host_if_absent(&mut self, h: &HostRecord, now: UnixMillis) -> Result<()> {
        self.write_host(h, now, false)
    }

    fn write_host(&mut self, h: &HostRecord, now: UnixMillis, replace: bool) -> Result<()> {
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let mode = h.guard_mode.as_str();
        tx.execute(
            "INSERT INTO host (host_id, kind, base_url, caps_json, version, guard_mode, probed_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)
             ON CONFLICT(host_id) DO UPDATE SET kind = excluded.kind, base_url = excluded.base_url,
               caps_json = excluded.caps_json, version = excluded.version,
               guard_mode = excluded.guard_mode, probed_at = excluded.probed_at WHERE ?8",
            params![
                h.id.as_str(),
                h.caps.kind.as_str(),
                h.base_url,
                serde_json::to_string(&h.caps)?,
                h.caps.version,
                mode,
                now.0,
                replace
            ],
        )?;
        tx.commit()?;
        Ok(())
    }

    pub fn host(&self, id: &HostId) -> Result<Option<HostRecord>> {
        let row = self
            .conn
            .query_row(
                "SELECT base_url, caps_json, guard_mode FROM host WHERE host_id = ?1",
                params![id.as_str()],
                |r| {
                    Ok((
                        r.get::<_, String>(0)?,
                        r.get::<_, String>(1)?,
                        r.get::<_, String>(2)?,
                    ))
                },
            )
            .optional()?;
        let Some((base_url, caps, mode)) = row else {
            return Ok(None);
        };
        let guard_mode = GuardMode::parse(&mode)
            .ok_or_else(|| StoreError::Corrupt(format!("guard mode {mode:?}")))?;
        Ok(Some(HostRecord {
            id: id.clone(),
            base_url,
            caps: serde_json::from_str(&caps)?,
            guard_mode,
        }))
    }

    // ---- repos ---------------------------------------------------------

    /// Insert or refresh a repo from inventory. A new repo is `pending`
    /// (S1) and emits `Discovered`; changes to name, visibility, archive
    /// state and default branch emit their events in the same transaction.
    /// A visibility change also bumps the ACL epoch; a narrowing of the
    /// visibility or of the Guest audience (F7) also resets permissions.
    pub fn upsert_repo(&mut self, m: &RepoMeta, now: UnixMillis) -> Result<RepoUpsert> {
        self.upsert_repo_resetting(m, now, &|_, _| false)
    }

    /// [`Store::upsert_repo`], and when the stored `repo_id` changes and
    /// `moved(old, new)` says the change moves the repo to another
    /// permission scope (a Bitbucket Cloud workspace), the repo's
    /// permissions are reset to `pending` in the same transaction as the
    /// new location (R110, audit A1): the reset can never be lost between
    /// the two, as an in-memory move queue could be.
    pub fn upsert_repo_resetting(
        &mut self,
        m: &RepoMeta,
        now: UnixMillis,
        moved: &dyn Fn(&str, &str) -> bool,
    ) -> Result<RepoUpsert> {
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let key = m.key.encode();
        let host_known: bool = tx
            .query_row(
                "SELECT 1 FROM host WHERE host_id = ?1",
                params![m.key.host.as_str()],
                |_| Ok(true),
            )
            .optional()?
            .unwrap_or(false);
        if !host_known {
            return Err(StoreError::UnknownHost(m.key.host.to_string()));
        }
        let prev = tx
            .query_row("SELECT repo_id, visibility, archived, default_branch, guest_audience FROM repo WHERE repo_key = ?1", params![key], |r| {
                Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?, r.get::<_, bool>(2)?, r.get::<_, Option<String>>(3)?, r.get::<_, Option<String>>(4)?))
            })
            .optional()?;
        let fork_of = m.fork_of.as_ref().map(RepoKey::encode);
        let mut events = Vec::new();
        let discovered = prev.is_none();
        match prev {
            None => {
                tx.execute(
                    "INSERT INTO repo (repo_key, host_id, host_repo_id, repo_id, clone_url, default_branch, visibility,
                                       archived, disabled, fork_of, discovered_at, meta_etag, guest_audience)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13)",
                    params![key, m.key.host.as_str(), m.key.repo.as_str(), m.repo_id, m.clone_url, m.default_branch, m.visibility.as_str(), m.archived, m.disabled, fork_of, now.0, m.etag, m.guest_audience.as_str()],
                )?;
                events.push(RepoEvent::Discovered {
                    repo: m.key.clone(),
                    repo_id: m.repo_id.clone(),
                });
            }
            Some((repo_id, vis, archived, default_branch, audience)) => {
                let vis = Visibility::parse(&vis)
                    .ok_or_else(|| StoreError::Corrupt(format!("visibility {vis:?}")))?;
                // `NULL`: written before V14, when no Guest was granted.
                let audience = match audience {
                    None => GuestAudience::None,
                    Some(a) => GuestAudience::parse(&a)
                        .ok_or_else(|| StoreError::Corrupt(format!("guest_audience {a:?}")))?,
                };
                // R110: decided before `repo_id` moves into the event.
                let scope_moved = repo_id != m.repo_id && moved(&repo_id, &m.repo_id);
                if repo_id != m.repo_id {
                    events.push(RepoEvent::Renamed {
                        repo: m.key.clone(),
                        from: repo_id,
                        to: m.repo_id.clone(),
                    });
                }
                if vis != m.visibility {
                    events.push(RepoEvent::VisibilityChanged {
                        repo: m.key.clone(),
                        from: vis,
                        to: m.visibility,
                    });
                }
                if archived != m.archived {
                    events.push(if m.archived {
                        RepoEvent::Archived {
                            repo: m.key.clone(),
                        }
                    } else {
                        RepoEvent::Unarchived {
                            repo: m.key.clone(),
                        }
                    });
                }
                if default_branch != m.default_branch {
                    events.push(RepoEvent::DefaultBranchChanged {
                        repo: m.key.clone(),
                        from: default_branch,
                        to: m.default_branch.clone(),
                    });
                }
                tx.execute(
                    "UPDATE repo SET repo_id = ?2, clone_url = ?3, default_branch = ?4, visibility = ?5, archived = ?6,
                                     disabled = ?7, fork_of = ?8, meta_etag = ?9, guest_audience = ?10 WHERE repo_key = ?1",
                    params![key, m.repo_id, m.clone_url, m.default_branch, m.visibility.as_str(), m.archived, m.disabled, fork_of, m.etag, m.guest_audience.as_str()],
                )?;
                // A narrowing (public -> private, internal <-> limited,
                // ...) may remove readers that the committed snapshots
                // still grant (`Anonymous` in the repo snapshot, or a user
                // sweep's grant that came only from the old visibility).
                // So may a lower Guest audience (F7), whatever the
                // visibility does: public members-only -> internal (enabled
                // or members-only) ends an external Guest's read while the
                // code's visibility stays `private` or widens. Fail closed
                // at once: back to `pending` until a snapshot taken after
                // this moment commits, and drop the user-scope grants
                // (design §4.4, S1, S3). So does a move to another
                // permission scope (`moved`; R110).
                let vis_narrowed = vis != m.visibility && !vis.widens_to(m.visibility);
                if vis_narrowed || audience.narrows_to(m.guest_audience) || scope_moved {
                    let units = reset_repo_perms(&tx, &m.key, now)?;
                    bump_epoch(&tx, units, now)?;
                } else if vis != m.visibility {
                    bump_epoch(
                        &tx,
                        vec![AclUnit::Repo {
                            repo: m.key.clone(),
                        }],
                        now,
                    )?;
                }
            }
        }
        for ev in &events {
            insert_repo_event(&tx, ev, &m.key, now)?;
        }
        tx.commit()?;
        Ok(RepoUpsert { discovered, events })
    }

    /// Record that a repo's repository feature was found disabled (or not)
    /// outside an inventory listing: a permission read answered for it.
    /// Only the flag changes; the next listing's `upsert_repo` overwrites it.
    /// D37: the sync role skipped `key` for `cause` (a host state the store
    /// does not otherwise record, such as Azure DevOps maintenance) at
    /// `at`. `since` keeps the first skip while the cause is unchanged; the
    /// next successful reconcile commit clears it.
    pub fn set_sync_hold(
        &mut self,
        key: &RepoKey,
        cause: SyncHoldCause,
        at: UnixMillis,
    ) -> Result<()> {
        self.conn.execute(
            "INSERT INTO repo_sync_hold (repo_key, cause, since) VALUES (?1, ?2, ?3)
             ON CONFLICT(repo_key) DO UPDATE SET
               since = CASE WHEN cause = excluded.cause THEN since ELSE excluded.since END,
               cause = excluded.cause",
            params![key.encode(), cause.as_str(), at.0],
        )?;
        Ok(())
    }

    /// A permission read (a repo sweep) that started at `read_at` found
    /// the code's `visibility` and the project's Guest audience
    /// `audience` (F7 review). Whatever differs from the store is recorded
    /// (with `VisibilityChanged` when the visibility moved), widening or
    /// not, so the store is never narrower than a read a grant may rest on
    /// (re-review M1: widen, grant, narrow must reset). If either is
    /// narrower than the store's (a visibility narrowing as in
    /// [`Store::upsert_repo`], or a lower Guest audience), the project
    /// narrowed before any listing saw it: reset now, as `upsert_repo`
    /// does (pending, user-scope grants dropped, epoch bumped), so no
    /// user-scope grant from the old state (a Guest's, or an internal-path
    /// one) outlives the read. The reset is dated one millisecond before
    /// the read, so the read's own snapshot (`as_of = read_at`) still
    /// commits and clears `pending`; a user grant dated earlier is withheld
    /// if it is committed later. Returns whether it reset.
    pub fn narrow_on_read(
        &mut self,
        key: &RepoKey,
        visibility: Visibility,
        audience: GuestAudience,
        read_at: UnixMillis,
        now: UnixMillis,
    ) -> Result<bool> {
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let k = key.encode();
        let stored: Option<(String, Option<String>)> = tx
            .query_row(
                "SELECT visibility, guest_audience FROM repo WHERE repo_key = ?1",
                params![k],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()?;
        let Some((vis, stored)) = stored else {
            return Err(StoreError::UnknownRepo(k));
        };
        let vis = Visibility::parse(&vis)
            .ok_or_else(|| StoreError::Corrupt(format!("visibility {vis:?}")))?;
        // `NULL`: written before V14, when no Guest was granted.
        let stored = match stored {
            None => GuestAudience::None,
            Some(a) => GuestAudience::parse(&a)
                .ok_or_else(|| StoreError::Corrupt(format!("guest_audience {a:?}")))?,
        };
        if vis == visibility && stored == audience {
            return Ok(false);
        }
        // Always record what the read saw (F7 re-review M1): a store left
        // narrower than the read a grant rests on would compare equal at
        // the next narrowing and never reset. A stale listing that writes
        // an older, wider value back only causes an extra reset later,
        // which fails closed.
        tx.execute(
            "UPDATE repo SET visibility = ?2, guest_audience = ?3 WHERE repo_key = ?1",
            params![k, visibility.as_str(), audience.as_str()],
        )?;
        if vis != visibility {
            insert_repo_event(
                &tx,
                &RepoEvent::VisibilityChanged {
                    repo: key.clone(),
                    from: vis,
                    to: visibility,
                },
                key,
                now,
            )?;
        }
        let vis_narrowed = vis != visibility && !vis.widens_to(visibility);
        let reset = vis_narrowed || stored.narrows_to(audience);
        if reset {
            let units = reset_repo_perms(&tx, key, UnixMillis(read_at.0.saturating_sub(1)))?;
            bump_epoch(&tx, units, now)?;
        } else if vis != visibility {
            bump_epoch(&tx, vec![AclUnit::Repo { repo: key.clone() }], now)?;
        }
        tx.commit()?;
        Ok(reset)
    }

    pub fn set_repo_disabled(&mut self, key: &RepoKey, disabled: bool) -> Result<()> {
        let n = self.conn.execute(
            "UPDATE repo SET disabled = ?2 WHERE repo_key = ?1",
            params![key.encode(), disabled],
        )?;
        if n == 0 {
            return Err(StoreError::UnknownRepo(key.encode()));
        }
        Ok(())
    }

    /// Change a repo's lifecycle state, emitting the matching event.
    pub fn set_repo_state(
        &mut self,
        key: &RepoKey,
        state: RepoState,
        detail: &str,
        now: UnixMillis,
    ) -> Result<()> {
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        set_repo_state_tx(&tx, key, state, detail, now)?;
        tx.commit()?;
        Ok(())
    }

    /// Take a `quarantined` repo back to `active` and make it due now, in
    /// one transaction (R50, `lanternfish-daemon unquarantine`):
    /// - the state change is [`Store::set_repo_state`]'s, epoch bump
    ///   included (a quarantine keeps its permissions, so they stay);
    /// - its schedule row, if it has one, gets `next_due = 0` (due at once)
    ///   and `interval_s = 0`: the quarantine parked it at the ceiling
    ///   (`plan_idle`), and the serve role's overdue deadline reads
    ///   `interval_s`, so a kept 8 h would let the repo read as current for
    ///   ~9 h if its next fetch fails; 0 discloses it as overdue until a
    ///   successful reconcile replans it;
    /// - its `repo_cap` drops (written by the quarantine for refs never
    ///   stored) are deleted **only when the repo stores no ref**: then
    ///   they would disclose a repo quarantined on its first fetch as
    ///   excluded ("nothing to fetch later"), which is false. With stored
    ///   refs they stay: each still truthfully says that ref is not
    ///   indexed (to ref-class readers too), until a successful reconcile
    ///   replaces it.
    ///
    /// No repo event is written: a daemon before R55 decodes the outbox
    /// strictly and its sync role exits on an unknown kind, so a rollback
    /// to such a release would crash-loop. Since R55 an unknown kind is
    /// held in place ([`Store::dispatch_pass`]), so a new variant is safe
    /// to roll back to R55 or later, not before it (`status/rollback.md`).
    /// The command's own trace is its JSON summary, its log event and the
    /// backup.
    ///
    /// Refused, with nothing written, unless the repo is `quarantined`.
    pub fn unquarantine(&mut self, key: &RepoKey, now: UnixMillis) -> Result<Unquarantined> {
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let k = key.encode();
        let state: Option<String> = tx
            .query_row(
                "SELECT state FROM repo WHERE repo_key = ?1",
                params![k],
                |r| r.get(0),
            )
            .optional()?;
        let Some(state) = state else {
            return Err(StoreError::UnknownRepo(k));
        };
        let state = RepoState::parse(&state)?;
        if state != RepoState::Quarantined {
            return Err(StoreError::InvalidUpdate(format!(
                "repo {k} is {}, not quarantined",
                state.as_str()
            )));
        }
        let epoch = set_repo_state_tx(&tx, key, RepoState::Active, "unquarantined", now)?;
        let schedule_reset = tx.execute(
            "UPDATE schedule SET next_due = 0, interval_s = 0 WHERE repo_key = ?1",
            params![k],
        )? > 0;
        let repo_cap_drops_cleared = tx.execute(
            "DELETE FROM ref_dropped WHERE repo_key = ?1 AND reason = ?2
               AND NOT EXISTS (SELECT 1 FROM ref_tip WHERE repo_key = ?1)",
            params![k, DropReason::RepoCap.as_str()],
        )?;
        tx.commit()?;
        Ok(Unquarantined {
            epoch,
            schedule_reset,
            repo_cap_drops_cleared,
        })
    }
    pub fn set_mirror_path(&mut self, key: &RepoKey, path: &Path) -> Result<()> {
        let n = self.conn.execute(
            "UPDATE repo SET mirror_path = ?2 WHERE repo_key = ?1",
            params![key.encode(), path.to_string_lossy()],
        )?;
        if n == 0 {
            return Err(StoreError::UnknownRepo(key.encode()));
        }
        Ok(())
    }

    pub fn repo(&self, key: &RepoKey) -> Result<Option<RepoRecord>> {
        self.conn
            .query_row(
                &format!("{REPO_SELECT} WHERE repo_key = ?1"),
                params![key.encode()],
                |r| Ok(repo_row(r)),
            )
            .optional()?
            .transpose()
    }

    pub fn repos_for_host(&self, host: &HostId) -> Result<Vec<RepoRecord>> {
        let mut st = self.conn.prepare(&format!(
            "{REPO_SELECT} WHERE host_id = ?1 ORDER BY repo_key"
        ))?;
        let rows = st.query_map(params![host.as_str()], |r| Ok(repo_row(r)))?;
        rows.map(|r| r?).collect()
    }

    // ---- refs ----------------------------------------------------------

    /// Stored tips of a repo, by full ref name.
    pub fn ref_tips(&self, key: &RepoKey) -> Result<BTreeMap<String, RefTip>> {
        let mut st = self.conn.prepare(
            "SELECT ref_name, oid, peeled FROM ref_tip WHERE repo_key = ?1 ORDER BY ref_name",
        )?;
        let rows = st.query_map(params![key.encode()], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, Option<String>>(2)?,
            ))
        })?;
        let mut out = BTreeMap::new();
        for row in rows {
            let (n, o, p) = row?;
            out.insert(n.clone(), tip_from_row(n, o, p)?);
        }
        Ok(out)
    }

    /// Every repo with its stored tips, read in **one** transaction, so a
    /// reconcile commit can never be seen half applied (design `e2e.md`
    /// §3.3, E1: the indexer's desired manifest is a pure function of one
    /// read of the store). Repos are ordered by key, tips by name.
    pub fn index_view(&self) -> Result<Vec<(RepoRecord, BTreeMap<String, RefTip>)>> {
        let tx = self.conn.unchecked_transaction()?;
        let repos: Vec<RepoRecord> = {
            let mut st = tx.prepare(&format!("{REPO_SELECT} ORDER BY repo_key"))?;
            let rows = st.query_map([], |r| Ok(repo_row(r)))?;
            rows.map(|r| r?).collect::<Result<_>>()?
        };
        let mut tips: BTreeMap<String, BTreeMap<String, RefTip>> = BTreeMap::new();
        {
            let mut st = tx.prepare(
                "SELECT repo_key, ref_name, oid, peeled FROM ref_tip ORDER BY repo_key, ref_name",
            )?;
            let rows = st.query_map([], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, String>(2)?,
                    r.get::<_, Option<String>>(3)?,
                ))
            })?;
            for row in rows {
                let (k, n, o, p) = row?;
                tips.entry(k)
                    .or_default()
                    .insert(n.clone(), tip_from_row(n, o, p)?);
            }
        }
        tx.finish()?;
        Ok(repos
            .into_iter()
            .map(|r| {
                let t = tips.remove(&r.key.encode()).unwrap_or_default();
                (r, t)
            })
            .collect())
    }

    /// Refs dropped by policy or caps, with their reasons (S5).
    pub fn dropped_refs(&self, key: &RepoKey) -> Result<Vec<(String, DropReason)>> {
        let mut st = self.conn.prepare(
            "SELECT ref_name, reason FROM ref_dropped WHERE repo_key = ?1 ORDER BY ref_name",
        )?;
        let rows = st.query_map(params![key.encode()], |r| {
            Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
        })?;
        rows.map(|r| {
            let (n, reason) = r?;
            let reason = DropReason::parse(&reason)
                .ok_or_else(|| StoreError::Corrupt(format!("drop reason {reason:?}")))?;
            Ok((n, reason))
        })
        .collect()
    }

    /// Delete `ref_dropped` rows whose names hold a control byte, which an
    /// older version recorded from hostile advertisements (R19). Returns
    /// how many went.
    pub fn forget_unnameable_drops(&mut self, key: &RepoKey) -> Result<usize> {
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let k = key.encode();
        let names: Vec<String> = {
            let mut st = tx.prepare("SELECT ref_name FROM ref_dropped WHERE repo_key = ?1")?;
            st.query_map(params![k], |r| r.get::<_, String>(0))?
                .collect::<std::result::Result<Vec<_>, _>>()?
        };
        let mut n = 0;
        for name in names.iter().filter(|n| crate::model::has_control_byte(n)) {
            n += tx.execute(
                "DELETE FROM ref_dropped WHERE repo_key = ?1 AND ref_name = ?2",
                params![k, name],
            )?;
        }
        tx.commit()?;
        Ok(n)
    }

    /// Every dropped ref of a repo with the oid it had when dropped and its
    /// recorded policy time (valid only while the oid is unchanged).
    pub fn dropped_ref_info(&self, key: &RepoKey) -> Result<BTreeMap<String, DroppedRef>> {
        let mut st = self.conn.prepare(
            "SELECT ref_name, oid, reason, tip_time FROM ref_dropped WHERE repo_key = ?1",
        )?;
        let rows = st.query_map(params![key.encode()], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, Option<String>>(1)?,
                r.get::<_, String>(2)?,
                r.get::<_, Option<i64>>(3)?,
            ))
        })?;
        let mut out = BTreeMap::new();
        for row in rows {
            let (n, oid, reason, t) = row?;
            let reason = DropReason::parse(&reason)
                .ok_or_else(|| StoreError::Corrupt(format!("drop reason {reason:?}")))?;
            out.insert(
                n,
                DroppedRef {
                    oid: oid.map(Oid::new).transpose()?,
                    reason,
                    tip_time: t.map(UnixMillis),
                },
            );
        }
        Ok(out)
    }

    /// Record the policy time of dropped refs, for rows whose oid is still
    /// the given one (design §10.2 step 5: a ref dropped as inactive or
    /// over the cap keeps no local ref, so its time is kept here).
    pub fn record_drop_times(
        &mut self,
        key: &RepoKey,
        times: &[(String, Oid, UnixMillis)],
    ) -> Result<()> {
        if times.is_empty() {
            return Ok(());
        }
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        for (n, oid, t) in times {
            tx.execute(
                "UPDATE ref_dropped SET tip_time = ?4 WHERE repo_key = ?1 AND ref_name = ?2 AND oid = ?3",
                params![key.encode(), n, oid.as_str(), t.0],
            )?;
        }
        tx.commit()?;
        Ok(())
    }

    /// Record dropped refs that have no stored tip (never selected), so a
    /// query naming them answers `ref_not_indexed` (S5). Refs with a stored
    /// tip must be dropped through [`Store::commit_ref_changes`] instead.
    pub fn record_dropped(
        &mut self,
        key: &RepoKey,
        dropped: &[(String, Option<Oid>, DropReason)],
        now: UnixMillis,
    ) -> Result<()> {
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let k = key.encode();
        for (name, oid, reason) in dropped {
            // R19: never stored (and never echoed in the error).
            if crate::model::has_control_byte(name) {
                return Err(StoreError::InvalidUpdate(
                    "dropped ref name holds a control byte".into(),
                ));
            }
            let has_tip: bool = tx
                .query_row(
                    "SELECT 1 FROM ref_tip WHERE repo_key = ?1 AND ref_name = ?2",
                    params![k, name],
                    |_| Ok(true),
                )
                .optional()?
                .unwrap_or(false);
            if has_tip {
                return Err(StoreError::InvalidUpdate(
                    "a dropped ref has a stored tip; drop it with commit_ref_changes".into(),
                ));
            }
            tx.execute(
                "INSERT INTO ref_dropped (repo_key, ref_name, oid, reason, since) VALUES (?1, ?2, ?3, ?4, ?5)
                 ON CONFLICT(repo_key, ref_name) DO UPDATE SET oid = excluded.oid, reason = excluded.reason,
                     tip_time = CASE WHEN oid IS excluded.oid THEN tip_time ELSE NULL END",
                params![k, name, oid.as_ref().map(Oid::as_str), reason.as_str(), now.0],
            )?;
        }
        tx.commit()?;
        Ok(())
    }

    /// Move tips and record their [`RefChange`]s in one `BEGIN IMMEDIATE`
    /// transaction (design §6.5 step 8, S6). Updates whose new tip equals
    /// the stored one are no-ops. Returns the emitted changes with their
    /// outbox `seq`.
    pub fn commit_ref_changes(
        &mut self,
        key: &RepoKey,
        batch: &RefBatch,
    ) -> Result<Vec<RefChange>> {
        validate_batch(batch)?;
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let out = apply_ref_batch(&tx, key, batch)?;
        tx.commit()?;
        Ok(out)
    }

    /// [`Store::commit_ref_changes`] plus the reconcile's bookkeeping in
    /// the same transaction (design §6.5 step 8): the delete guard's held
    /// deletes for the repo are replaced by `holds`, and the schedule row
    /// is written when given. `unnameable` (R117) is the advertisement's
    /// count of branches and tags whose names cannot be stored.
    #[allow(clippy::too_many_arguments)] // one transaction's inputs
    pub fn commit_reconcile(
        &mut self,
        key: &RepoKey,
        batch: &RefBatch,
        holds: &BTreeMap<String, UnixMillis>,
        schedule: Option<&ScheduleRow>,
        head: Option<&HeadUpdate>,
        sync_hold: Option<SyncHoldCause>,
        unnameable: u32,
    ) -> Result<Vec<RefChange>> {
        validate_batch(batch)?;
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let out = apply_ref_batch(&tx, key, batch)?;
        let k = key.encode();
        if let Some(h) = head {
            // Compare-and-set on the one column: an inventory sweep that
            // ran during the reconcile (rename, visibility, a new default)
            // wins, and nothing else in the row is rewritten.
            let n = tx.execute(
                "UPDATE repo SET default_branch = ?2 WHERE repo_key = ?1 AND default_branch IS ?3",
                params![k, h.new, h.expected],
            )?;
            if n == 1 {
                insert_repo_event(
                    &tx,
                    &RepoEvent::DefaultBranchChanged {
                        repo: key.clone(),
                        from: h.expected.clone(),
                        to: Some(h.new.clone()),
                    },
                    key,
                    batch.observed_at,
                )?;
            }
        }
        // A successful commit settles any open sync error (TM-G8): the
        // advertised refs fetched cleanly, or no longer name the refused
        // objects.
        tx.execute(
            "DELETE FROM repo_sync_error WHERE repo_key = ?1",
            params![k],
        )?;
        // D37: a successful reconcile ends a sync skip. R49: one that
        // dropped new refs over an advertisement cap sets its own hold
        // (`since` kept while the cause is unchanged), in this transaction
        // so the tips and the marker never disagree.
        match sync_hold {
            Some(cause) => {
                tx.execute(
                    "INSERT INTO repo_sync_hold (repo_key, cause, since) VALUES (?1, ?2, ?3)
                     ON CONFLICT(repo_key) DO UPDATE SET
                       since = CASE WHEN cause = excluded.cause THEN since ELSE excluded.since END,
                       cause = excluded.cause",
                    params![k, cause.as_str(), batch.observed_at.0],
                )?;
            }
            None => {
                tx.execute("DELETE FROM repo_sync_hold WHERE repo_key = ?1", params![k])?;
            }
        }
        // R117: the advertisement's unnameable branches and tags, counted
        // (never named), with the tips they were advertised beside.
        // `since` is kept while some remain.
        if unnameable > 0 {
            tx.execute(
                "INSERT INTO repo_unnameable (repo_key, refs, since) VALUES (?1, ?2, ?3)
                 ON CONFLICT(repo_key) DO UPDATE SET refs = excluded.refs",
                params![k, unnameable, batch.observed_at.0],
            )?;
        } else {
            tx.execute(
                "DELETE FROM repo_unnameable WHERE repo_key = ?1",
                params![k],
            )?;
        }
        tx.execute("DELETE FROM delete_hold WHERE repo_key = ?1", params![k])?;
        for (name, first) in holds {
            tx.execute(
                "INSERT INTO delete_hold (repo_key, ref_name, first_seen) VALUES (?1, ?2, ?3)",
                params![k, name, first.0],
            )?;
        }
        if let Some(row) = schedule {
            put_schedule_tx(&tx, row)?;
        }
        tx.commit()?;
        Ok(out)
    }

    /// Deletes the delete guard is holding for a repo, with first-seen times.
    pub fn delete_holds(&self, key: &RepoKey) -> Result<BTreeMap<String, UnixMillis>> {
        let mut st = self
            .conn
            .prepare("SELECT ref_name, first_seen FROM delete_hold WHERE repo_key = ?1")?;
        let rows = st.query_map(params![key.encode()], |r| {
            Ok((r.get::<_, String>(0)?, UnixMillis(r.get(1)?)))
        })?;
        Ok(rows.collect::<std::result::Result<_, _>>()?)
    }

    /// R83 §3.3: whether a sync hold (any cause) is stored for `key`. A
    /// commit not over a cap clears it.
    pub fn has_sync_hold(&self, key: &RepoKey) -> Result<bool> {
        Ok(self
            .conn
            .query_row(
                "SELECT 1 FROM repo_sync_hold WHERE repo_key = ?1",
                params![key.encode()],
                |_| Ok(()),
            )
            .optional()?
            .is_some())
    }

    // ---- schedule ------------------------------------------------------

    /// R83 §3.1: failed reconciles of `key` since its last success, as
    /// persisted (0 without a row). A repo with any is suspect, and its
    /// next reconcile checks its location before the advertisement.
    pub fn schedule_failures(&self, key: &RepoKey) -> Result<u32> {
        let n: Option<i64> = self
            .conn
            .query_row(
                "SELECT consecutive_failures FROM schedule WHERE repo_key = ?1",
                params![key.encode()],
                |r| r.get(0),
            )
            .optional()?;
        Ok(u32::try_from(n.unwrap_or(0).max(0)).unwrap_or(u32::MAX))
    }

    pub fn put_schedule(&mut self, row: &ScheduleRow) -> Result<()> {
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        put_schedule_tx(&tx, row)?;
        tx.commit()?;
        Ok(())
    }

    /// Every persisted schedule row, across all hosts.
    pub fn schedule_rows(&self) -> Result<Vec<ScheduleRow>> {
        self.schedule_rows_where(None)
    }

    /// The persisted schedule rows of one host's repos. A host's sync loop
    /// must load only these: another host's rows would be reconciled with
    /// the wrong adapter, identity and git credential.
    pub fn schedule_rows_for_host(&self, host: &HostId) -> Result<Vec<ScheduleRow>> {
        self.schedule_rows_where(Some(host))
    }

    fn schedule_rows_where(&self, host: Option<&HostId>) -> Result<Vec<ScheduleRow>> {
        let mut st = self.conn.prepare(
            "SELECT s.repo_key, s.tier, s.next_due, s.interval_s, s.lambda, s.last_poll_at, s.last_change_at,
                    s.hinted_at, s.consecutive_failures, s.last_error, s.hook_trusted, s.confirmed_at
             FROM schedule s JOIN repo r USING (repo_key)
             WHERE ?1 IS NULL OR r.host_id = ?1 ORDER BY s.repo_key",
        )?;
        let rows = st.query_map(params![host.map(HostId::as_str)], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, i64>(2)?,
                r.get::<_, f64>(3)?,
                r.get::<_, f64>(4)?,
                r.get::<_, Option<i64>>(5)?,
                r.get::<_, Option<i64>>(6)?,
                r.get::<_, Option<i64>>(7)?,
                r.get::<_, i64>(8)?,
                r.get::<_, Option<String>>(9)?,
                r.get::<_, bool>(10)?,
                r.get::<_, Option<i64>>(11)?,
            ))
        })?;
        let mut out = Vec::new();
        for row in rows {
            let (k, tier, due, iv, lambda, lp, lc, hinted, fails, err, trusted, confirmed) = row?;
            out.push(ScheduleRow {
                repo: RepoKey::decode(&k)?,
                tier: serde_json::from_value(serde_json::Value::String(tier))?,
                next_due: UnixMillis(due),
                interval_s: iv,
                lambda,
                last_poll_at: lp.map(UnixMillis),
                last_change_at: lc.map(UnixMillis),
                hinted_at: hinted.map(UnixMillis),
                consecutive_failures: fails as u32,
                last_error: err.map(withhold_legacy_error),
                hook_trusted: trusted,
                confirmed_at: confirmed.map(UnixMillis),
            });
        }
        Ok(out)
    }
}

/// What [`withhold_legacy_error`] reads in place of a stored error.
pub const WITHHELD_ERROR: &str =
    "an earlier failure; its text was written by an older version and is withheld";

/// R77: a `schedule.last_error` an older version wrote may hold git's
/// stderr (`couldn't find remote ref refs/heads/<name>`, the server's own
/// text) or a ref name; the startup events print it. A stored text is read
/// as written only when it has a shape this version writes; anything else
/// reads as [`WITHHELD_ERROR`] (fail closed, R77 review LOW 5). Read time
/// only: the row is left as it is, and the next outcome overwrites it.
///
/// Current shapes:
/// - never a `refs/`;
/// - git's domain (detail `git ...`, `ls-remote...`, `reading ls-remote`,
///   the mirror lock) and the ref-domain store and policy texts: only the
///   fixed forms this version writes, with no quote or control byte;
/// - a REST or other non-git `transient:`/`protocol:` detail, or the
///   prefix of another current error class (`HostError`, `ReconcileError`,
///   `StoreError`, `CostError`): as written (their quotes are Debug output
///   of ids, R77 review MEDIUM A);
/// - anything else (the store's SQLite, JSON and model errors): only with
///   no quote, backtick or control byte.
pub fn withhold_legacy_error(e: String) -> String {
    if current_error_shape(&e) {
        e
    } else {
        WITHHELD_ERROR.to_owned()
    }
}

fn current_error_shape(e: &str) -> bool {
    // No current text names anything under `refs/`.
    if e.contains("refs/") {
        return false;
    }
    // No quote, backtick or control byte: git quotes the names it reports,
    // and its stderr spans lines.
    let clean = !e
        .chars()
        .any(|c| matches!(c, '\'' | '"' | '`') || c.is_control());
    // git's domain: the fixed forms of `gitx::failure_detail`, our own
    // kill and timeout texts and io errors, nothing else.
    const GIT_FORMS: &[&str] = &[
        "git fetch failed (",
        "git ls-remote failed (",
        "git update-ref failed (",
        "git for-each-ref failed (",
        "git rev-parse failed (",
        "git refs failed (",
        "git init failed (",
        "git fetch killed: ",
        "git fetch could not run: ",
        "git stdin: ",
        "ls-remote timed out after ",
        "reading ls-remote: ",
    ];
    const GIT_FIXED: &[&str] = &[
        "mirror has a fresh lock file",
        "mirror has a fresh temporary object file",
        "refusing to fetch a ref outside heads and tags or with an invalid name",
        "refusing to delete a ref with an invalid name",
        "refusing to copy an invalid ref name",
    ];
    // The ref-domain store and policy texts: only these fixed forms (main
    // wrote names into the others: `tip name <x> under update <y>`).
    const REF_FIXED: &[&str] = &[
        "a stored tip does not match the expected old tip; diff is stale",
        "policy: an advertisement lists a ref more than once",
        "invalid ref update: duplicate ref in batch",
        "invalid ref update: invalid ref name in batch",
        "invalid ref update: a tip name differs from the name of its update",
        "invalid ref update: drop reason on a non-delete",
        "invalid ref update: dropped ref name holds a control byte",
        "invalid ref update: a dropped ref has a stored tip; drop it with commit_ref_changes",
        "invalid ref update: repo mode has no ref classes",
        "invalid ref update: ref class for an invalid ref name",
        "invalid ref update: invalid class id",
        // `record_sync_error` (R116, R77 review LOW 2).
        "invalid ref update: sync error with an invalid msg-id or object id",
        "invalid ref update: advertised refs could not be encoded",
    ];
    const REF_DOMAIN: &[&str] = &[
        "invalid ref update: ",
        "policy: ",
        "stored tip for ",
        "advertisement lists ",
    ];
    if REF_FIXED.contains(&e) {
        return true;
    }
    if REF_DOMAIN.iter().any(|p| e.starts_with(p)) {
        return false;
    }
    for class in ["transient: ", "protocol: "] {
        if let Some(d) = e.strip_prefix(class) {
            let git_domain = d.starts_with("git ")
                || d.starts_with("ls-remote")
                || d.starts_with("reading ls-remote")
                || d.starts_with("mirror has a fresh")
                || d.starts_with("refusing to ");
            return if git_domain {
                clean && (GIT_FORMS.iter().any(|f| d.starts_with(f)) || GIT_FIXED.contains(&d))
            } else {
                // A host's REST or connection error: never git's stderr.
                true
            };
        }
    }
    // The other current classes. Their quoted parts are Debug output of
    // identity, account, resource and code ids (R77 review MEDIUM A:
    // `credential failure for IdentityId("sync")`), never git's text and
    // never a ref name (`refs/` is refused above).
    const CLASSES: &[&str] = &[
        "credential failure for ",
        "principal ",
        "resource gone ",
        "platform retired ",
        "throttled on ",
        "permissions unreadable: ",
        "object check failed: ",
        "cost model: ",
        "unknown repo ",
        "unknown host ",
        "repo ",
        "database schema version ",
        "journal_mode is ",
        "a suspect sweep may not commit",
        "snapshot grants a unit outside its scope: ",
        "corrupt row: ",
        "the store was restored",
    ];
    if CLASSES.iter().any(|p| e.starts_with(p)) {
        return true;
    }
    // Anything else (the store's SQLite, JSON and model errors, which
    // have no prefix of their own): only clean text.
    clean
}

/// One repo's persisted schedule (design §7.3).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ScheduleRow {
    pub repo: RepoKey,
    pub tier: crate::cost::Tier,
    pub next_due: UnixMillis,
    pub interval_s: f64,
    /// Activity estimate, ref changes per hour.
    pub lambda: f64,
    pub last_poll_at: Option<UnixMillis>,
    pub last_change_at: Option<UnixMillis>,
    /// A pending hint not yet served.
    pub hinted_at: Option<UnixMillis>,
    pub consecutive_failures: u32,
    pub last_error: Option<String>,
    pub hook_trusted: bool,
    /// R83 §3.5: the time of the last advertisement taken while the
    /// location was confirmed. `None` only for a row written before the
    /// column existed (under the old check-every-poll rule, so its
    /// `last_poll_at` was a confirmation and is read in its place).
    #[serde(default)]
    pub confirmed_at: Option<UnixMillis>,
}

fn put_schedule_tx(tx: &Transaction<'_>, r: &ScheduleRow) -> Result<()> {
    tx.execute(
        "INSERT INTO schedule (repo_key, tier, next_due, interval_s, lambda, last_poll_at, last_change_at,
                               hinted_at, consecutive_failures, last_error, hook_trusted, confirmed_at)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12)
         ON CONFLICT(repo_key) DO UPDATE SET tier = excluded.tier, next_due = excluded.next_due,
           interval_s = excluded.interval_s, lambda = excluded.lambda, last_poll_at = excluded.last_poll_at,
           last_change_at = excluded.last_change_at, hinted_at = excluded.hinted_at,
           consecutive_failures = excluded.consecutive_failures, last_error = excluded.last_error,
           hook_trusted = excluded.hook_trusted, confirmed_at = excluded.confirmed_at",
        params![
            r.repo.encode(),
            r.tier.as_str(),
            r.next_due.0,
            r.interval_s,
            r.lambda,
            r.last_poll_at.map(|t| t.0),
            r.last_change_at.map(|t| t.0),
            r.hinted_at.map(|t| t.0),
            i64::from(r.consecutive_failures),
            r.last_error,
            r.hook_trusted,
            r.confirmed_at.map(|t| t.0),
        ],
    )?;
    Ok(())
}

/// R77: no message names a ref (the R43 rule for the error text).
fn validate_batch(batch: &RefBatch) -> Result<()> {
    let mut seen = std::collections::BTreeSet::new();
    for u in &batch.updates {
        if !seen.insert(u.name.as_str()) {
            return Err(StoreError::InvalidUpdate("duplicate ref in batch".into()));
        }
        if !crate::model::valid_ref_name(&u.name) {
            return Err(StoreError::InvalidUpdate(
                "invalid ref name in batch".into(),
            ));
        }
        for t in [&u.new, &u.expected_old].into_iter().flatten() {
            if t.name != u.name {
                return Err(StoreError::InvalidUpdate(
                    "a tip name differs from the name of its update".into(),
                ));
            }
        }
        if u.new.is_some() && u.reason.is_some() {
            return Err(StoreError::InvalidUpdate(
                "drop reason on a non-delete".into(),
            ));
        }
    }
    Ok(())
}

/// Before the first real movement of a batch (M9, design §19.5): clear the
/// class of every ref the batch deletes, and of every tag. A tag's class is
/// derived from which indexed branches contain it, and any branch move can
/// shrink that set, so tags stay visible to nobody until the structure is
/// derived again (an under-grant, never a leak). The clear is published
/// before the ref changes, so a consumer never indexes a moved ref under a
/// class that no longer holds.
fn clear_classes_on_move(tx: &Transaction<'_>, key: &RepoKey, batch: &RefBatch) -> Result<()> {
    let k = key.encode();
    let deleted: std::collections::BTreeSet<&str> = batch
        .updates
        .iter()
        .filter(|u| u.new.is_none())
        .map(|u| u.name.as_str())
        .collect();
    let rows: Vec<(String, String)> = {
        let mut st = tx.prepare(
            "SELECT ref_name, class_id FROM ref_class WHERE repo_key = ?1 ORDER BY ref_name",
        )?;
        let rows = st.query_map(params![k], |r| Ok((r.get(0)?, r.get(1)?)))?;
        rows.collect::<std::result::Result<_, _>>()?
    };
    let mut units = BTreeMap::new();
    let mut changes = Vec::new();
    for (name, class) in rows {
        if !(class.starts_with(REF_CLASS_TAG_PREFIX) || deleted.contains(name.as_str())) {
            continue;
        }
        tx.execute(
            "DELETE FROM ref_class WHERE repo_key = ?1 AND ref_name = ?2",
            params![k, name],
        )?;
        let u = AclUnit::RepoRefClass {
            repo: key.clone(),
            class,
        };
        units.insert(u.unit_id(), u);
        changes.push(RefClassChange::Cleared {
            repo: key.clone(),
            r#ref: name,
        });
    }
    if !changes.is_empty() {
        bump_epoch_with(
            tx,
            units.into_values().collect(),
            changes,
            batch.observed_at,
        )?;
    }
    Ok(())
}

/// Class ids with this prefix are reachability-derived tag classes (Gerrit,
/// design §19.5).
pub const REF_CLASS_TAG_PREFIX: &str = "t:";

/// A structure to save with its class rows
/// ([`Store::apply_ref_classes_persisted`]): the adapter's format version
/// and its serialized form.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StructureRecord {
    pub version: i64,
    pub json: String,
}

/// A saved structure ([`Store::acl_structures`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StoredStructure {
    pub repo: RepoKey,
    pub version: i64,
    pub json: String,
    pub saved_at: UnixMillis,
}

pub(crate) enum ClassWrite {
    Published(RefClassApply),
    Stale(UnixMillis),
}

fn stale_snapshot_at(
    as_of: UnixMillis,
    previous: Option<i64>,
    reset: Option<i64>,
) -> Option<UnixMillis> {
    previous
        .filter(|t| *t > as_of.0)
        .or_else(|| reset.filter(|t| *t >= as_of.0))
        .map(UnixMillis)
}

/// Result of [`Store::apply_ref_classes`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RefClassApply {
    pub changes: Vec<RefClassChange>,
    /// The repo's layout changed (Repo ↔ classes): its permissions were
    /// reset and it is `pending` until a snapshot taken at or after the
    /// reset commits.
    pub mode_reset: bool,
    pub epoch: Option<u64>,
    /// Refs whose assignment was not written because a tip it depends on
    /// is no longer the stored one ([`Store::apply_ref_classes_checked`]).
    /// They are visible to nobody until the structure is derived again.
    pub withheld: Vec<String>,
}

/// Move tips and insert their outbox rows inside `tx` (S6).
fn apply_ref_batch(
    tx: &Transaction<'_>,
    key: &RepoKey,
    batch: &RefBatch,
) -> Result<Vec<RefChange>> {
    {
        let k = key.encode();
        let repo_id: String = tx
            .query_row(
                "SELECT repo_id FROM repo WHERE repo_key = ?1",
                params![k],
                |r| r.get(0),
            )
            .optional()?
            .ok_or_else(|| StoreError::UnknownRepo(k.clone()))?;
        let mut out = Vec::new();
        let mut classes_cleared = false;
        for u in &batch.updates {
            let stored = tx
                .query_row(
                    "SELECT oid, peeled FROM ref_tip WHERE repo_key = ?1 AND ref_name = ?2",
                    params![k, u.name],
                    |r| Ok((r.get::<_, String>(0)?, r.get::<_, Option<String>>(1)?)),
                )
                .optional()?
                .map(|(o, p)| tip_from_row(u.name.clone(), o, p))
                .transpose()?;
            if stored != u.expected_old {
                return Err(StoreError::TipConflict);
            }
            if stored == u.new {
                continue;
            }
            if !classes_cleared {
                clear_classes_on_move(tx, key, batch)?;
                classes_cleared = true;
            }
            // D37: when the tip stopped being its old commit, durable, so
            // the serve role can age the commit it still serves.
            if let Some(old) = &stored {
                tx.execute(
                    "INSERT INTO ref_tip_left (repo_key, ref_name, commit_oid, left_at) VALUES (?1, ?2, ?3, ?4)
                     ON CONFLICT(repo_key, ref_name, commit_oid) DO UPDATE SET left_at = excluded.left_at",
                    params![k, u.name, old.commit().as_str(), batch.observed_at.0],
                )?;
                tx.execute(
                    "DELETE FROM ref_tip_left WHERE repo_key = ?1 AND ref_name = ?2 AND commit_oid NOT IN
                       (SELECT commit_oid FROM ref_tip_left WHERE repo_key = ?1 AND ref_name = ?2
                        ORDER BY left_at DESC LIMIT ?3)",
                    params![k, u.name, schema::TIP_LEFT_KEPT],
                )?;
            }
            let generation: i64 = tx.query_row(
                "INSERT INTO ref_generation (repo_key, ref_name, generation) VALUES (?1, ?2, 1)
                 ON CONFLICT(repo_key, ref_name) DO UPDATE SET generation = generation + 1
                 RETURNING generation",
                params![k, u.name],
                |r| r.get(0),
            )?;
            match &u.new {
                Some(t) => {
                    tx.execute(
                        "INSERT INTO ref_tip (repo_key, ref_name, oid, peeled, fetched_at) VALUES (?1, ?2, ?3, ?4, ?5)
                         ON CONFLICT(repo_key, ref_name) DO UPDATE SET oid = excluded.oid, peeled = excluded.peeled, fetched_at = excluded.fetched_at",
                        params![k, u.name, t.oid.as_str(), t.peeled.as_ref().map(Oid::as_str), batch.observed_at.0],
                    )?;
                    tx.execute(
                        "DELETE FROM ref_dropped WHERE repo_key = ?1 AND ref_name = ?2",
                        params![k, u.name],
                    )?;
                }
                None => {
                    tx.execute(
                        "DELETE FROM ref_tip WHERE repo_key = ?1 AND ref_name = ?2",
                        params![k, u.name],
                    )?;
                    if let Some(reason) = u.reason {
                        let oid = stored.as_ref().map(|t| t.oid.as_str().to_string());
                        tx.execute(
                            "INSERT INTO ref_dropped (repo_key, ref_name, oid, reason, since) VALUES (?1, ?2, ?3, ?4, ?5)
                             ON CONFLICT(repo_key, ref_name) DO UPDATE SET oid = excluded.oid, reason = excluded.reason, since = excluded.since,
                                 tip_time = CASE WHEN oid IS excluded.oid THEN tip_time ELSE NULL END",
                            params![k, u.name, oid, reason.as_str(), batch.observed_at.0],
                        )?;
                    } else {
                        tx.execute(
                            "DELETE FROM ref_dropped WHERE repo_key = ?1 AND ref_name = ?2",
                            params![k, u.name],
                        )?;
                    }
                }
            }
            let generation = generation as u64;
            let mut change = RefChange {
                id: RefChange::compute_id(
                    key,
                    &u.name,
                    generation,
                    stored.as_ref(),
                    u.new.as_ref(),
                ),
                seq: 0,
                repo: key.clone(),
                repo_id: repo_id.clone(),
                r#ref: u.name.clone(),
                generation,
                old: stored,
                new: u.new.clone(),
                cause: batch.cause,
                reason: u.reason,
                observed_at: batch.observed_at,
                mirror: batch.mirror.clone(),
            };
            // R55 writer invariant: every outbox row has a 32-byte `event_id` and a
            // JSON `payload_json`. A build since R55 treats a row without them as
            // store damage and stops (`decode_outbox_row`), so changing either (a
            // wider id, another payload encoding) needs a schema bump, which older
            // builds refuse cleanly at open. Pinned by
            // `store::tests::every_written_outbox_row_has_a_32_byte_id_and_json`.
            let seq: i64 = tx.query_row(
                "INSERT INTO outbox (kind, event_id, repo_key, ref_name, generation, payload_json, created_at)
                 VALUES ('ref', ?1, ?2, ?3, ?4, ?5, ?6) RETURNING seq",
                params![change.id.as_slice(), k, u.name, generation as i64, serde_json::to_string(&change)?, batch.observed_at.0],
                |r| r.get(0),
            )?;
            change.seq = seq as u64;
            out.push(change);
        }
        Ok(out)
    }
}

impl Store {
    // ---- ref classes (M9, design §19.5) ------------------------------------

    /// Replace a `ref_read_acl` repo's ref → class assignment.
    ///
    /// - `mode = Repo` requires an empty `assign` (the repo has one unit).
    /// - A layout change against the stored one (Repo ↔ classes) resets the
    ///   repo's permissions at `reset_at` first (fail closed: user grants
    ///   on its units are deleted and it is `pending` until a snapshot with
    ///   `as_of >= reset_at` commits: the reset is recorded at
    ///   `reset_at - 1`). Pass the structure snapshot's `as_of`, so
    ///   committing that snapshot next clears `pending`.
    /// - Refs that leave the assignment are `Cleared`; new or moved ones are
    ///   `Assigned`. A moved ref loses its old class at once.
    ///
    /// Publishes one ACL epoch when anything changed.
    pub fn apply_ref_classes(
        &mut self,
        repo: &RepoKey,
        mode: crate::model::AclMode,
        assign: &BTreeMap<String, String>,
        reset_at: UnixMillis,
        now: UnixMillis,
    ) -> Result<RefClassApply> {
        self.apply_ref_classes_checked(repo, mode, assign, &BTreeMap::new(), reset_at, now)
    }

    /// [`Store::apply_ref_classes`], where an assignment is written only if
    /// the tips it was derived from are still the stored ones.
    ///
    /// `requires` maps an assigned ref to the tips its class depends on
    /// (for a Gerrit tag: its own tip and the tips of the branches whose
    /// classes may contain it). They are compared by oid against `ref_tip`
    /// inside the same `BEGIN IMMEDIATE` transaction, so a reconcile that
    /// moved one of them after the derivation (and cleared the class in
    /// [`clear_classes_on_move`]) cannot have it written back. Such a ref
    /// is **withheld**: it gets no class (visible to nobody) and any stored
    /// class is cleared, until the structure is derived again. Withheld
    /// refs are listed in [`RefClassApply::withheld`].
    pub fn apply_ref_classes_checked(
        &mut self,
        repo: &RepoKey,
        mode: crate::model::AclMode,
        assign: &BTreeMap<String, String>,
        requires: &BTreeMap<String, Vec<RefTip>>,
        reset_at: UnixMillis,
        now: UnixMillis,
    ) -> Result<RefClassApply> {
        self.apply_ref_classes_persisted(repo, mode, assign, requires, reset_at, now, None)
    }

    /// [`Store::apply_ref_classes_checked`], also saving the structure the
    /// assignment was derived from (`acl_structure`, R52) **in the same
    /// transaction**, with the host's `base_url` and the repo's `repo_id`
    /// as they are now, so a stored structure never pairs with another
    /// derivation's class rows. The repo's `repo_structure_hold` row goes
    /// with it (the structure could be derived).
    #[allow(clippy::too_many_arguments)]
    pub fn apply_ref_classes_persisted(
        &mut self,
        repo: &RepoKey,
        mode: crate::model::AclMode,
        assign: &BTreeMap<String, String>,
        requires: &BTreeMap<String, Vec<RefTip>>,
        reset_at: UnixMillis,
        now: UnixMillis,
        persist: Option<&StructureRecord>,
    ) -> Result<RefClassApply> {
        let result = self.apply_guarded_ref_classes(
            repo,
            mode,
            assign,
            reset_at,
            now,
            persist,
            false,
            !requires.is_empty(),
            |stored| {
                requires
                    .iter()
                    .filter(|(r, need)| {
                        assign.contains_key(*r)
                            && !need.iter().all(|t| {
                                stored.get(&t.name).map(String::as_str) == Some(t.oid.as_str())
                            })
                    })
                    .map(|(r, _)| r.clone())
                    .collect()
            },
        )?;
        match result {
            ClassWrite::Published(applied) => Ok(applied),
            ClassWrite::Stale(_) => unreachable!("no snapshot age fence requested"),
        }
    }

    /// Evaluate the snapshot's tip dependencies inside the write transaction.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn apply_guarded_ref_classes(
        &mut self,
        repo: &RepoKey,
        mode: crate::model::AclMode,
        assign: &BTreeMap<String, String>,
        reset_at: UnixMillis,
        now: UnixMillis,
        persist: Option<&StructureRecord>,
        check_snapshot_age: bool,
        check_tips: bool,
        withheld_from: impl FnOnce(&BTreeMap<String, String>) -> Vec<String>,
    ) -> Result<ClassWrite> {
        use crate::model::AclMode;
        if mode == AclMode::Repo && !assign.is_empty() {
            return Err(StoreError::InvalidUpdate(
                "repo mode has no ref classes".into(),
            ));
        }
        for (r, c) in assign {
            if !crate::model::valid_ref_name(r) {
                return Err(StoreError::InvalidUpdate(
                    "ref class for an invalid ref name".into(),
                ));
            }
            if c.is_empty() || c.len() > 128 || c.chars().any(char::is_control) {
                return Err(StoreError::InvalidUpdate("invalid class id".into()));
            }
        }
        let k = repo.encode();
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let known: bool = tx
            .query_row("SELECT 1 FROM repo WHERE repo_key = ?1", params![k], |_| {
                Ok(true)
            })
            .optional()?
            .unwrap_or(false);
        if !known {
            return Err(StoreError::UnknownRepo(k));
        }
        if check_snapshot_age {
            let (reset, previous): (Option<i64>, Option<i64>) = tx.query_row(
                "SELECT perm_reset_at, (SELECT as_of FROM perm_snapshot WHERE host_id = ?2
                   AND scope_kind = 'repo' AND subject = ?1 AND current = 1)
                 FROM repo WHERE repo_key = ?1",
                params![k, repo.host.as_str()],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )?;
            if let Some(at) = stale_snapshot_at(reset_at, previous, reset) {
                return Ok(ClassWrite::Stale(at));
            }
        }
        let mut withheld = Vec::new();
        let mut effective = assign.clone();
        if check_tips {
            let stored: BTreeMap<String, String> = {
                let mut st = tx.prepare("SELECT ref_name, oid FROM ref_tip WHERE repo_key = ?1")?;
                let rows = st.query_map(params![k], |r| Ok((r.get(0)?, r.get(1)?)))?;
                rows.collect::<std::result::Result<_, _>>()?
            };
            withheld = withheld_from(&stored);
            for name in &withheld {
                effective.remove(name);
            }
        }
        let assign = &effective;
        let stored_mode: Option<String> = tx
            .query_row(
                "SELECT mode FROM acl_mode WHERE repo_key = ?1",
                params![k],
                |r| r.get(0),
            )
            .optional()?;
        let stored_mode = stored_mode
            .map(|m| {
                AclMode::parse(&m).ok_or_else(|| StoreError::Corrupt(format!("acl mode {m:?}")))
            })
            .transpose()?;
        let mut units: BTreeMap<String, AclUnit> = BTreeMap::new();
        let mode_reset = stored_mode.is_some_and(|m| m != mode);
        if mode_reset {
            // The structure snapshot taken at `reset_at` is the first
            // evidence of the new layout (it derived it), so the old layout
            // ended just before it: the reset is recorded at `reset_at - 1`
            // and that snapshot commits next, even though ties with a reset
            // are withheld (F4, perm-freshness). A unit granted under the
            // old layout means nothing under the new one.
            for u in reset_repo_perms(&tx, repo, UnixMillis(reset_at.0.saturating_sub(1)))? {
                units.insert(u.unit_id(), u);
            }
        }
        tx.execute(
            "INSERT INTO acl_mode (repo_key, mode, set_at) VALUES (?1, ?2, ?3)
             ON CONFLICT(repo_key) DO UPDATE SET mode = excluded.mode, set_at = excluded.set_at
             WHERE acl_mode.mode <> excluded.mode",
            params![k, mode.as_str(), now.0],
        )?;
        let old: BTreeMap<String, String> = {
            let mut st = tx.prepare(
                "SELECT ref_name, class_id FROM ref_class WHERE repo_key = ?1 ORDER BY ref_name",
            )?;
            let rows = st.query_map(params![k], |r| Ok((r.get(0)?, r.get(1)?)))?;
            rows.collect::<std::result::Result<_, _>>()?
        };
        let class_unit = |c: &str| AclUnit::RepoRefClass {
            repo: repo.clone(),
            class: c.to_string(),
        };
        let mut changes = Vec::new();
        if stored_mode != Some(mode) {
            changes.push(RefClassChange::Mode {
                repo: repo.clone(),
                mode,
            });
        }
        for (r, c) in &old {
            if !assign.contains_key(r) {
                tx.execute(
                    "DELETE FROM ref_class WHERE repo_key = ?1 AND ref_name = ?2",
                    params![k, r],
                )?;
                let u = class_unit(c);
                units.insert(u.unit_id(), u);
                changes.push(RefClassChange::Cleared {
                    repo: repo.clone(),
                    r#ref: r.clone(),
                });
            }
        }
        for (r, c) in assign {
            if old.get(r) == Some(c) {
                continue;
            }
            tx.execute(
                "INSERT INTO ref_class (repo_key, ref_name, class_id, assigned_at) VALUES (?1, ?2, ?3, ?4)
                 ON CONFLICT(repo_key, ref_name) DO UPDATE SET class_id = excluded.class_id, assigned_at = excluded.assigned_at",
                params![k, r, c, now.0],
            )?;
            if let Some(prev) = old.get(r) {
                let u = class_unit(prev);
                units.insert(u.unit_id(), u);
            }
            let u = class_unit(c);
            units.insert(u.unit_id(), u);
            changes.push(RefClassChange::Assigned {
                repo: repo.clone(),
                r#ref: r.clone(),
                class: c.clone(),
            });
        }
        let epoch = if changes.is_empty() && !mode_reset {
            None
        } else {
            Some(bump_epoch_with(
                &tx,
                units.into_values().collect(),
                changes.clone(),
                now,
            )?)
        };
        if let Some(p) = persist {
            tx.execute(
                "INSERT INTO acl_structure (repo_key, base_url, repo_id, version, structure_json, saved_at)
                 SELECT r.repo_key, h.base_url, r.repo_id, ?2, ?3, ?4
                   FROM repo r JOIN host h ON h.host_id = r.host_id
                  WHERE r.repo_key = ?1
                 ON CONFLICT(repo_key) DO UPDATE SET base_url = excluded.base_url,
                   repo_id = excluded.repo_id, version = excluded.version,
                   structure_json = excluded.structure_json, saved_at = excluded.saved_at
                 -- Review L2: an unchanged structure is not rewritten.
                 WHERE acl_structure.structure_json IS NOT excluded.structure_json
                    OR acl_structure.version IS NOT excluded.version
                    OR acl_structure.base_url IS NOT excluded.base_url
                    OR acl_structure.repo_id IS NOT excluded.repo_id",
                params![k, p.version, p.json, now.0],
            )?;
            tx.execute(
                "DELETE FROM repo_structure_hold WHERE repo_key = ?1",
                params![k],
            )?;
        }
        tx.commit()?;
        Ok(ClassWrite::Published(RefClassApply {
            changes,
            mode_reset,
            epoch,
            withheld,
        }))
    }

    /// The saved structures of `host`'s repos (R52) whose host `base_url`
    /// and `repo_id` are still the ones they were saved with, on repos not
    /// gone. Rows that fail either check are deleted (rule 4: a structure
    /// of another server or another repository is never loaded).
    pub fn acl_structures(&mut self, host: &HostId) -> Result<Vec<StoredStructure>> {
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let mismatches = {
            let mut stmt = tx.prepare(
                "SELECT s.repo_key FROM acl_structure s
                 JOIN repo r ON r.repo_key = s.repo_key
                 JOIN host h ON h.host_id = r.host_id
                WHERE r.host_id = ?1
                  AND (s.base_url <> h.base_url OR s.repo_id <> r.repo_id OR r.state = 'gone')",
            )?;
            stmt.query_map(params![host.as_str()], |r| r.get::<_, String>(0))?
                .collect::<rusqlite::Result<Vec<_>>>()?
        };
        for k in mismatches {
            invalidate_gerrit_layout_tx(&tx, &RepoKey::decode(&k)?, UnixMillis::now())?;
        }
        let out = {
            let mut st = tx.prepare(
                "SELECT s.repo_key, s.version, s.structure_json, s.saved_at
                   FROM acl_structure s JOIN repo r ON r.repo_key = s.repo_key
                  WHERE r.host_id = ?1 ORDER BY s.repo_key",
            )?;
            let rows = st.query_map(params![host.as_str()], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, i64>(1)?,
                    r.get::<_, String>(2)?,
                    r.get::<_, i64>(3)?,
                ))
            })?;
            let mut out = Vec::new();
            for row in rows {
                let (k, version, json, saved_at) = row?;
                out.push(StoredStructure {
                    repo: RepoKey::decode(&k).map_err(|e| {
                        StoreError::Corrupt(format!("acl_structure key {k:?}: {e}"))
                    })?,
                    version,
                    json,
                    saved_at: UnixMillis(saved_at),
                });
            }
            out
        };
        tx.commit()?;
        Ok(out)
    }

    /// Invalidate a changed or discarded layout before the next role may
    /// reuse its class rows or grants. Older snapshots cannot undo this reset.
    pub fn invalidate_gerrit_layout(&mut self, repo: &RepoKey, now: UnixMillis) -> Result<()> {
        self.invalidate_gerrit_layouts(std::slice::from_ref(repo), now)
    }

    /// An observed ancestor change affects all dependent projects at once.
    pub fn invalidate_gerrit_layouts(&mut self, repos: &[RepoKey], now: UnixMillis) -> Result<()> {
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        for repo in repos {
            invalidate_gerrit_layout_tx(&tx, repo, now)?;
        }
        tx.commit()?;
        Ok(())
    }

    /// Record a class-count hold (the original R52 caller).
    pub fn hold_structure(&mut self, repo: &RepoKey, now: UnixMillis) -> Result<()> {
        self.hold_structure_for(repo, now, StructureHoldCause::Classes)
    }

    /// Preserve the first observation while updating the current cause.
    pub fn hold_structure_for(
        &mut self,
        repo: &RepoKey,
        now: UnixMillis,
        cause: StructureHoldCause,
    ) -> Result<()> {
        self.conn.execute(
            "INSERT INTO repo_structure_hold (repo_key, since, last_at, cause) VALUES (?1, ?2, ?2, ?3)
             ON CONFLICT(repo_key) DO UPDATE SET last_at = excluded.last_at, cause = excluded.cause",
            params![repo.encode(), now.0, cause.as_str()],
        )?;
        Ok(())
    }

    /// Operator-only counts by host and current structure hold cause.
    pub fn structure_hold_counts(&self) -> Result<BTreeMap<String, BTreeMap<String, u64>>> {
        let mut stmt = self.conn.prepare(
            "SELECT r.host_id, h.cause, COUNT(*) FROM repo_structure_hold h
             JOIN repo r USING (repo_key) GROUP BY r.host_id, h.cause",
        )?;
        let mut hosts = BTreeMap::<String, BTreeMap<String, u64>>::new();
        let rows = stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get::<_, i64>(2)?)))?;
        for row in rows {
            let (host, cause, count) = row?;
            hosts.entry(host).or_default().insert(cause, count as u64);
        }
        Ok(hosts)
    }

    /// When `repo`'s structure was first held, if it is.
    pub fn structure_held_since(&self, repo: &RepoKey) -> Result<Option<UnixMillis>> {
        Ok(self
            .conn
            .query_row(
                "SELECT since FROM repo_structure_hold WHERE repo_key = ?1",
                params![repo.encode()],
                |r| r.get::<_, i64>(0),
            )
            .optional()?
            .map(UnixMillis))
    }

    /// The stored ref → class assignment of a repo.
    pub fn ref_classes(&self, repo: &RepoKey) -> Result<BTreeMap<String, String>> {
        let mut st = self.conn.prepare(
            "SELECT ref_name, class_id FROM ref_class WHERE repo_key = ?1 ORDER BY ref_name",
        )?;
        let rows = st.query_map(params![repo.encode()], |r| Ok((r.get(0)?, r.get(1)?)))?;
        Ok(rows.collect::<std::result::Result<_, _>>()?)
    }

    /// The class of one ref, if assigned (`None`: visible to nobody).
    pub fn ref_class(&self, repo: &RepoKey, ref_name: &str) -> Result<Option<String>> {
        Ok(self
            .conn
            .query_row(
                "SELECT class_id FROM ref_class WHERE repo_key = ?1 AND ref_name = ?2",
                params![repo.encode(), ref_name],
                |r| r.get(0),
            )
            .optional()?)
    }

    /// The layout the repo's classes were last derived in.
    pub fn acl_mode(&self, repo: &RepoKey) -> Result<Option<crate::model::AclMode>> {
        let m: Option<String> = self
            .conn
            .query_row(
                "SELECT mode FROM acl_mode WHERE repo_key = ?1",
                params![repo.encode()],
                |r| r.get(0),
            )
            .optional()?;
        m.map(|m| {
            crate::model::AclMode::parse(&m)
                .ok_or_else(|| StoreError::Corrupt(format!("acl mode {m:?}")))
        })
        .transpose()
    }

    // ---- outbox --------------------------------------------------------

    /// Undelivered outbox rows in `seq` order that this build can deliver,
    /// at most `limit`. Rows held as written by a newer release
    /// ([`HeldReason`]) are skipped, never returned and never an error; a
    /// row no release writes is [`StoreError::Corrupt`].
    pub fn pending_outbox(&self, limit: usize) -> Result<Vec<OutboxEvent>> {
        Ok(self.gather_outbox(0, limit)?.events)
    }

    /// Read undelivered rows with `seq > after` in `seq` order until
    /// `limit` known events are gathered or none is left; held rows are
    /// walked past (R55), so any number of them never starves a known row
    /// behind them.
    fn gather_outbox(&self, after: u64, limit: usize) -> Result<Gathered> {
        let mut st = self.conn.prepare(
            "SELECT seq, kind, event_id, payload_json FROM outbox
             WHERE delivered_at IS NULL AND seq > ?1 ORDER BY seq",
        )?;
        let mut rows = st.query(params![after as i64])?;
        let mut g = Gathered {
            events: Vec::new(),
            held: Vec::new(),
            last_seq: after,
            exhausted: true,
        };
        while g.events.len() < limit {
            let Some(r) = rows.next()? else {
                return Ok(g);
            };
            let seq = r.get::<_, i64>(0)? as u64;
            let kind: String = r.get(1)?;
            let id: Vec<u8> = r.get(2)?;
            let payload: String = r.get(3)?;
            g.last_seq = seq;
            match decode_outbox_row(seq, &kind, id, &payload)? {
                Decoded::Event(e) => g.events.push(e),
                Decoded::Held { label, reason } => g.held.push((seq, label, reason)),
            }
        }
        g.exhausted = rows.next()?.is_none();
        Ok(g)
    }

    pub fn mark_delivered(&mut self, seqs: &[u64], now: UnixMillis) -> Result<()> {
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        for s in seqs {
            tx.execute(
                "UPDATE outbox SET delivered_at = ?2 WHERE seq = ?1 AND delivered_at IS NULL",
                params![*s as i64, now.0],
            )?;
        }
        tx.commit()?;
        Ok(())
    }

    /// Remove rows delivered before `cutoff` (retention window, §6.5).
    pub fn prune_delivered(&mut self, cutoff: UnixMillis) -> Result<usize> {
        Ok(self.conn.execute(
            "DELETE FROM outbox WHERE delivered_at IS NOT NULL AND delivered_at < ?1",
            params![cutoff.0],
        )?)
    }

    /// Store-wide outbox counts for the operator (R68, `lf_outbox_pending`
    /// and `lf_outbox_held`), as this build's dispatcher sees the rows: an
    /// undelivered row is classified by [`decode_outbox_row`], the
    /// dispatcher's own decoder, so the counts never disagree with it.
    ///
    /// Cost (R68 review L2): one statement reads the exact number of
    /// undelivered rows (a `COUNT` over the `outbox_pending` partial index)
    /// and at most [`OUTBOX_COUNT_DECODE_CAP`] of them, oldest first. The
    /// rows are copied out before any is decoded, so the read snapshot ends
    /// before the decode and a scrape cannot hold back a checkpoint for
    /// long. No state is kept between calls.
    ///
    /// Past the cap, the rows not decoded count as pending: `pending +
    /// held` is always the exact undelivered total, `pending` is then an
    /// upper bound (never 0 while a row may be pending, so a drained
    /// reading is never false) and `held` a lower bound.
    pub fn outbox_counts(&self) -> Result<OutboxCounts> {
        self.outbox_counts_capped(OUTBOX_COUNT_DECODE_CAP)
    }

    /// [`Store::outbox_counts`] with the decode capped at `cap` rows.
    fn outbox_counts_capped(&self, cap: u64) -> Result<OutboxCounts> {
        // One statement, so one snapshot for the total and the rows; the
        // total's row is there even when no row is read.
        let mut total = 0;
        let mut rows: Vec<(u64, String, Vec<u8>, String)> = Vec::new();
        {
            let mut st = self.conn.prepare(
                "SELECT c.n, o.seq, o.kind, o.event_id, o.payload_json \
                 FROM (SELECT COUNT(*) AS n FROM outbox WHERE delivered_at IS NULL) AS c \
                 LEFT JOIN (SELECT seq, kind, event_id, payload_json FROM outbox \
                            WHERE delivered_at IS NULL ORDER BY seq LIMIT ?1) AS o ON 1 \
                 ORDER BY o.seq",
            )?;
            let mut q = st.query(params![cap as i64])?;
            while let Some(r) = q.next()? {
                total = r.get::<_, i64>(0)? as u64;
                if let Some(seq) = r.get::<_, Option<i64>>(1)? {
                    rows.push((seq as u64, r.get(2)?, r.get(3)?, r.get(4)?));
                }
            }
        }
        let mut held = 0;
        for (seq, kind, id, payload) in rows {
            match decode_outbox_row(seq, &kind, id, &payload) {
                Ok(Decoded::Held { .. }) => held += 1,
                // A known row, or a damaged one (which stops the sync role):
                // either way undelivered and not held, so it counts as
                // pending, never as drained.
                Ok(Decoded::Event(_)) | Err(_) => {}
            }
        }
        Ok(OutboxCounts {
            pending: total - held,
            held,
        })
    }

    pub fn outbox_backlog(&self) -> Result<u64> {
        let n: i64 = self.conn.query_row(
            "SELECT COUNT(*) FROM outbox WHERE delivered_at IS NULL",
            [],
            |r| r.get(0),
        )?;
        Ok(n as u64)
    }

    /// Deliver every pending event this build can decode, in `seq` order,
    /// in batches of at most `limit` (R55). Rows written by a newer release
    /// ([`HeldReason`]) are left undelivered in place: never deleted, never
    /// marked delivered, never an error, and reported in
    /// [`DispatchReport::held`] on every pass (the caller logs them once).
    ///
    /// **Ordering rule.** Known events after a held row are still
    /// delivered, in `seq` order among themselves; a held row never blocks
    /// later rows, of its repo or any other. This is correct because no
    /// sink derives state from the event stream: the daemon's sinks
    /// (`lanternfish-daemon` `indexer::Wake`) only mark the index dirty on
    /// a non-empty batch, and the ACL sink is a no-op (visibility reads
    /// `acl_epoch` per request); the index reads tips from the store, and
    /// what a newer release changed is in the store's tables, which this
    /// build reads directly. Holding a repo's later rows instead would
    /// withhold the wake-up its new commits need. After a roll forward the
    /// held row is delivered after rows that came later.
    ///
    /// The first sink error ends the pass as [`Store::dispatch_once`] does.
    pub fn dispatch_pass(
        &mut self,
        sinks: &Sinks<'_>,
        limit: usize,
        now: UnixMillis,
    ) -> Result<DispatchReport, anyhow::Error> {
        let mut report = DispatchReport::default();
        let mut held: BTreeMap<(String, HeldReason), HeldRows> = BTreeMap::new();
        let mut after = 0;
        loop {
            let g = self.gather_outbox(after, limit.max(1))?;
            for (seq, label, reason) in g.held {
                let label = if held.len() >= HELD_LABELS_MAX
                    && !held.contains_key(&(label.clone(), reason))
                {
                    "other".to_string()
                } else {
                    label
                };
                held.entry((label.clone(), reason))
                    .and_modify(|h| {
                        h.count += 1;
                        h.first_seq = h.first_seq.min(seq);
                    })
                    .or_insert(HeldRows {
                        label,
                        reason,
                        first_seq: seq,
                        count: 1,
                    });
            }
            report.acked += self.deliver(sinks, &g.events, now)?;
            if g.exhausted {
                break;
            }
            after = g.last_seq;
        }
        report.held = held.into_values().collect();
        Ok(report)
    }

    /// Deliver one batch of at most `limit` pending events in `seq` order,
    /// walking past held rows ([`Store::dispatch_pass`]). Returns the
    /// number of rows acknowledged.
    pub fn dispatch_once(
        &mut self,
        sinks: &Sinks<'_>,
        limit: usize,
        now: UnixMillis,
    ) -> Result<usize, anyhow::Error> {
        let pending = self.pending_outbox(limit)?;
        self.deliver(sinks, &pending, now)
    }

    /// Deliver `pending` in order: consecutive rows of the same kind go to
    /// their sink together, and the first sink error stops, leaving that
    /// row and everything after it pending (no gaps, at-least-once).
    fn deliver(
        &mut self,
        sinks: &Sinks<'_>,
        pending: &[OutboxEvent],
        now: UnixMillis,
    ) -> Result<usize, anyhow::Error> {
        let mut acked = 0;
        let mut i = 0;
        while i < pending.len() {
            let kind = std::mem::discriminant(&pending[i]);
            let mut j = i;
            while j < pending.len() && std::mem::discriminant(&pending[j]) == kind {
                j += 1;
            }
            let run = &pending[i..j];
            let res = match &run[0] {
                OutboxEvent::Ref(_) => {
                    let batch: Vec<RefChange> = run
                        .iter()
                        .filter_map(|e| {
                            if let OutboxEvent::Ref(c) = e {
                                Some(c.clone())
                            } else {
                                None
                            }
                        })
                        .collect();
                    sinks.refs.deliver(&batch)
                }
                OutboxEvent::Repo { .. } => {
                    let batch: Vec<RepoEvent> = run
                        .iter()
                        .filter_map(|e| {
                            if let OutboxEvent::Repo { event, .. } = e {
                                Some(event.clone())
                            } else {
                                None
                            }
                        })
                        .collect();
                    sinks.repos.deliver(&batch)
                }
                OutboxEvent::Acl { .. } => run.iter().try_for_each(|e| {
                    if let OutboxEvent::Acl { delta, .. } = e {
                        sinks.acl.publish(delta)
                    } else {
                        Ok(())
                    }
                }),
            };
            res?;
            let seqs: Vec<u64> = run.iter().map(OutboxEvent::seq).collect();
            self.mark_delivered(&seqs, now)?;
            acked += seqs.len();
            i = j;
        }
        Ok(acked)
    }

    // ---- inventory cursors ----------------------------------------------

    /// Persist the listing continuation so a restart resumes (§6.5).
    pub fn set_inventory_cursor(
        &mut self,
        host: &HostId,
        identity: &str,
        cursor: Option<&PageToken>,
        started_at: UnixMillis,
    ) -> Result<()> {
        self.conn.execute(
            "INSERT INTO inventory_cursor (host_id, identity_id, cursor, started_at) VALUES (?1, ?2, ?3, ?4)
             ON CONFLICT(host_id, identity_id) DO UPDATE SET cursor = excluded.cursor, started_at = excluded.started_at",
            params![host.as_str(), identity, cursor.map(|c| c.0.as_str()), started_at.0],
        )?;
        Ok(())
    }

    /// `Some((cursor, started_at))` while a listing pass is in progress.
    pub fn inventory_cursor(
        &self,
        host: &HostId,
        identity: &str,
    ) -> Result<Option<(Option<PageToken>, UnixMillis)>> {
        Ok(self
            .conn
            .query_row("SELECT cursor, started_at FROM inventory_cursor WHERE host_id = ?1 AND identity_id = ?2", params![host.as_str(), identity], |r| {
                Ok((r.get::<_, Option<String>>(0)?.map(PageToken), UnixMillis(r.get(1)?)))
            })
            .optional()?)
    }

    pub fn clear_inventory_cursor(&mut self, host: &HostId, identity: &str) -> Result<()> {
        self.conn.execute(
            "DELETE FROM inventory_cursor WHERE host_id = ?1 AND identity_id = ?2",
            params![host.as_str(), identity],
        )?;
        Ok(())
    }

    // ---- subscriptions -------------------------------------------------

    /// Register a subscription. It starts `Degraded` until a delivery
    /// arrives (design §9). Only the token's hash is stored.
    pub fn register_subscription(
        &mut self,
        s: &NewSubscription<'_>,
        now: UnixMillis,
    ) -> Result<()> {
        self.conn.execute(
            "INSERT INTO subscription (subscription_id, host_id, host_sub_id, kind, scope_json, sub_token_hash, secret_ref,
                                       created_by, created_at, state, state_detail)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, 'awaiting first delivery')",
            params![
                s.id,
                s.host.as_str(),
                s.host_sub_id,
                serde_json::to_string(&s.kind)?,
                serde_json::to_string(s.scope)?,
                token_hash(s.token).as_slice(),
                s.secret.map(ToString::to_string),
                s.created_by,
                now.0,
                SubHealth::Degraded(String::new()).as_str()
            ],
        )?;
        Ok(())
    }

    /// Resolve a URL token to its subscription id.
    pub fn subscription_by_token(&self, token: &[u8]) -> Result<Option<String>> {
        Ok(self
            .conn
            .query_row(
                "SELECT subscription_id FROM subscription WHERE sub_token_hash = ?1",
                params![token_hash(token).as_slice()],
                |r| r.get(0),
            )
            .optional()?)
    }

    pub fn record_delivery(&mut self, id: &str, at: UnixMillis) -> Result<()> {
        self.conn.execute("UPDATE subscription SET last_delivery_at = MAX(COALESCE(last_delivery_at, ?2), ?2) WHERE subscription_id = ?1", params![id, at.0])?;
        Ok(())
    }

    pub fn set_subscription_health(
        &mut self,
        id: &str,
        health: &SubHealth,
        verified_at: UnixMillis,
    ) -> Result<()> {
        let (state, detail) = sub_health_row(health);
        let n = self.conn.execute(
            "UPDATE subscription SET state = ?2, state_detail = ?3, last_verified_at = ?4 WHERE subscription_id = ?1",
            params![id, state, detail, verified_at.0],
        )?;
        if n == 0 {
            return Err(StoreError::Corrupt(format!("unknown subscription {id}")));
        }
        Ok(())
    }

    pub fn subscription_status(&self, id: &str) -> Result<Option<SubscriptionStatus>> {
        let row = self
            .conn
            .query_row("SELECT state, state_detail, last_delivery_at, last_verified_at FROM subscription WHERE subscription_id = ?1", params![id], |r| {
                Ok((r.get::<_, String>(0)?, r.get::<_, Option<String>>(1)?, r.get::<_, Option<i64>>(2)?, r.get::<_, Option<i64>>(3)?))
            })
            .optional()?;
        let Some((state, detail, delivered, verified)) = row else {
            return Ok(None);
        };
        let health = sub_health_from_row(&state, detail)
            .ok_or_else(|| StoreError::Corrupt(format!("subscription state {state:?}")))?;
        Ok(Some(SubscriptionStatus {
            health,
            last_delivery_at: delivered.map(UnixMillis),
            last_verified_at: verified.map(UnixMillis),
        }))
    }

    // ---- permissions ---------------------------------------------------

    /// Record a suspect sweep for one scope (design §3.3). Deny evidence
    /// is applied as suspension at once (fail closed, S3) unless the guard
    /// is in `hold` mode: every grant of the scope's current snapshot that
    /// `observed` does not repeat is suspended, or every current grant when
    /// nothing was observed (the sweep's own credential failed). Nothing
    /// destructive is committed and no grant is added; a repo scope moves
    /// from `ok` to `suspect` (never out of `pending`). The sweep is marked
    /// suspect and an alert is raised.
    pub fn record_suspect_sweep(
        &mut self,
        scope: &SnapshotScope,
        observed: Option<&PermSnapshot>,
        assessment: &Assessment,
        sweep_id: Option<i64>,
        now: UnixMillis,
    ) -> Result<SuspectRecord> {
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let r = record_suspect_tx(&tx, scope, observed, assessment, sweep_id, now)?;
        tx.commit()?;
        Ok(r)
    }

    /// Suspensions currently in force for a unit, as `(subject kind,
    /// subject id)`.
    pub fn suspensions(&self, unit: &AclUnit) -> Result<Vec<(String, String)>> {
        let mut st = self.conn.prepare(
            "SELECT subject_kind, subject_id FROM suspension WHERE unit_id = ?1 ORDER BY subject_kind, subject_id",
        )?;
        let rows = st.query_map(params![unit.unit_id()], |r| Ok((r.get(0)?, r.get(1)?)))?;
        Ok(rows.collect::<std::result::Result<_, _>>()?)
    }

    /// Suspensions owned by `owner` (the scope whose observation was the
    /// deny evidence, [`Store::suspend_grant`]), as `(unit, subject)`.
    pub fn suspensions_owned_by(
        &self,
        owner: &SnapshotScope,
    ) -> Result<Vec<(AclUnit, crate::model::Subject)>> {
        let mut st = self.conn.prepare(
            "SELECT u.repo_key, u.kind, u.ref_patterns_json, s.subject_kind, s.subject_id
             FROM suspension s JOIN acl_unit u USING (unit_id)
             WHERE s.scope_host = ?1 AND s.scope_kind = ?2 AND s.scope_subject = ?3
             ORDER BY s.unit_id, s.subject_kind, s.subject_id",
        )?;
        let rows = st.query_map(
            params![owner.host().as_str(), owner.kind_str(), owner.subject()],
            |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, Option<String>>(2)?,
                    r.get::<_, String>(3)?,
                    r.get::<_, String>(4)?,
                ))
            },
        )?;
        let mut out = Vec::new();
        for row in rows {
            let (rk, uk, pat, sk, sid) = row?;
            let subject = crate::model::Subject::from_parts(&sk, &sid)
                .ok_or_else(|| StoreError::Corrupt(format!("subject {sk}:{sid}")))?;
            out.push((unit_of(&rk, &uk, pat)?, subject));
        }
        Ok(out)
    }

    /// Suspend one (repo unit, subject) pair on deny evidence from a second
    /// source (a complete user listing that omits a repo the repo-scope
    /// snapshot grants that account, design §18.5, §21.5). Fail closed
    /// (S3): nothing is deleted, no grant is added, and the repo's
    /// `perm_state` is left alone. The suspension is owned by `owner`, the
    /// scope whose observation is the evidence (the user scope): only a
    /// good snapshot of **that** scope taken at or after `since` lifts it,
    /// so the source the evidence contradicts (the repo sweep) cannot.
    /// Returns whether a new suspension was written (an existing one only
    /// has its `since` advanced and its owner set to `owner`).
    pub fn suspend_grant(
        &mut self,
        owner: &SnapshotScope,
        repo: &RepoKey,
        subject: &crate::model::Subject,
        reason: &str,
        since: UnixMillis,
        now: UnixMillis,
    ) -> Result<bool> {
        if owner.host() != &repo.host {
            return Err(StoreError::InvalidUpdate(
                "suspension owner is on another host".into(),
            ));
        }
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let known: bool = tx
            .query_row(
                "SELECT 1 FROM repo WHERE repo_key = ?1",
                params![repo.encode()],
                |_| Ok(true),
            )
            .optional()?
            .unwrap_or(false);
        if !known {
            return Err(StoreError::UnknownRepo(repo.encode()));
        }
        let unit = AclUnit::Repo { repo: repo.clone() };
        let (sk, sid) = (subject.kind_str(), subject.id_str());
        let (oh, ok, os) = (owner.host().as_str(), owner.kind_str(), owner.subject());
        let n = tx.execute(
            "UPDATE suspension SET since = MAX(since, ?4), scope_host = ?5, scope_kind = ?6, scope_subject = ?7
             WHERE unit_id = ?1 AND subject_kind = ?2 AND subject_id = ?3",
            params![unit.unit_id(), sk, sid, since.0, oh, ok, os],
        )?;
        let new = n == 0;
        if new {
            tx.execute(
                "INSERT INTO suspension
                    (unit_id, subject_kind, subject_id, reason, since, sweep_id, scope_host, scope_kind, scope_subject)
                 VALUES (?1, ?2, ?3, ?4, ?5, NULL, ?6, ?7, ?8)",
                params![unit.unit_id(), sk, sid, reason, since.0, oh, ok, os],
            )?;
        }
        bump_epoch(&tx, vec![unit], now)?;
        tx.commit()?;
        Ok(new)
    }

    /// Commit a permission snapshot as the current one for its scope.
    ///
    /// A suspect sweep's assessment commits nothing and is routed to
    /// [`Store::record_suspect_sweep`] (its deny evidence suspends; the
    /// result is [`SnapshotCommit::Suspect`]). Ignores a snapshot older than
    /// the committed one ([`SnapshotCommit::Stale`]). Rejects grants on
    /// units outside the scope's host, outside the repo for a repo-scope
    /// snapshot, on unknown repos, and ref-class units on hosts without
    /// `ref_read_acl`. A repo-scope commit moves the repo out of `pending`
    /// (S1) and sets its `perm_as_of`, and lifts the suspensions an earlier
    /// suspect sweep of the same scope wrote. A user-scope snapshot taken
    /// before a repo's permission reset (visibility narrowing, unsynced,
    /// ...) cannot grant that repo: those grants are withheld and the
    /// snapshot is stored as incomplete. Bumps the ACL epoch.
    pub fn commit_perm_snapshot(
        &mut self,
        snap: &PermSnapshot,
        assessment: &Assessment,
        sweep_id: Option<i64>,
        now: UnixMillis,
    ) -> Result<SnapshotCommit> {
        if assessment.is_suspect() {
            let r =
                self.record_suspect_sweep(&snap.scope, Some(snap), assessment, sweep_id, now)?;
            return Ok(SnapshotCommit::Suspect {
                suspended: r.suspended,
                epoch: r.epoch,
            });
        }
        if !assessment.commit_grant_additions {
            return Err(StoreError::SuspectSweep);
        }
        let host = snap.scope.host().clone();
        let caps = self
            .host(&host)?
            .ok_or_else(|| StoreError::UnknownHost(host.to_string()))?
            .caps;
        for g in &snap.grants {
            let repo = g.unit.repo();
            if repo.host != host {
                return Err(StoreError::GrantOutOfScope(g.unit.unit_id()));
            }
            if let SnapshotScope::Repo { repo: scope_repo } = &snap.scope
                && repo != scope_repo
            {
                return Err(StoreError::GrantOutOfScope(g.unit.unit_id()));
            }
            if matches!(g.unit, AclUnit::RepoRefClass { .. }) && !caps.ref_level_units() {
                return Err(StoreError::GrantOutOfScope(format!(
                    "{} (host has no ref-level ACL)",
                    g.unit.unit_id()
                )));
            }
        }
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let (kind, subject) = (snap.scope.kind_str(), snap.scope.subject());
        let cur = tx
            .query_row(
                "SELECT snapshot_id, as_of FROM perm_snapshot WHERE host_id = ?1 AND scope_kind = ?2 AND subject = ?3 AND current = 1",
                params![host.as_str(), kind, subject],
                |r| Ok((r.get::<_, i64>(0)?, r.get::<_, i64>(1)?)),
            )
            .optional()?;
        if let Some(at) = stale_snapshot_at(snap.as_of, cur.map(|(_, at)| at), None) {
            return Ok(SnapshotCommit::Stale {
                committed_as_of: at,
            });
        }
        // A repo whose visibility narrowed is pending until a snapshot
        // taken after the narrowing commits; an older one (a sweep that
        // started before the flip) would restore the removed readers.
        if let SnapshotScope::Repo { repo } = &snap.scope {
            let reset: Option<i64> = tx
                .query_row(
                    "SELECT perm_reset_at FROM repo WHERE repo_key = ?1",
                    params![repo.encode()],
                    |r| r.get(0),
                )
                .optional()?
                .flatten();
            // A tie is withheld (F4, perm-freshness): a read in the same
            // millisecond as the reset may have seen the state that ended.
            if let Some(at) = stale_snapshot_at(snap.as_of, None, reset) {
                return Ok(SnapshotCommit::Stale {
                    committed_as_of: at,
                });
            }
        }
        // R115 (M3): a repo scope's pending deny keys see this read as an
        // agreement. Those still short of `confirm` stay in the snapshot,
        // and suspended (N2).
        let keep = match &snap.scope {
            SnapshotScope::Repo { repo } => {
                deny_pending::observe_pending(&tx, repo, snap, cur.map(|(_, at)| UnixMillis(at)))?
            }
            _ => Vec::new(),
        };
        // A user sweep that observed a repo before its permission reset
        // saw the state that just ended (e.g. the old public visibility):
        // withhold those grants, and say so (complete = false).
        let mut grants: Vec<&crate::model::Grant> = snap.grants.iter().chain(&keep).collect();
        let mut complete = snap.complete;
        let mut lossy = snap.lossy.clone();
        if let SnapshotScope::User { .. } = &snap.scope {
            let mut resets: BTreeMap<String, Option<i64>> = BTreeMap::new();
            for g in &snap.grants {
                let rk = g.unit.repo().encode();
                if !resets.contains_key(&rk) {
                    let r: Option<i64> = tx
                        .query_row(
                            "SELECT perm_reset_at FROM repo WHERE repo_key = ?1",
                            params![rk],
                            |r| r.get(0),
                        )
                        .optional()?
                        .flatten();
                    resets.insert(rk.clone(), r);
                }
            }
            let before = grants.len();
            // A derived grant counts as of the earlier of its evidence and
            // the snapshot (M-C): a GitLab Guest grant dated by a
            // visibility read before the reset saw the state that ended,
            // however late the listing that carries it (F7 review 7).
            grants.retain(|g| {
                let at = g
                    .evidence_as_of
                    .map_or(snap.as_of.0, |e| e.0.min(snap.as_of.0));
                resets
                    .get(&g.unit.repo().encode())
                    .copied()
                    .flatten()
                    .is_none_or(|reset| at > reset)
            });
            if grants.len() != before {
                complete = false;
                lossy.push(crate::model::LossReason::Other(
                    "grants withheld: repo permissions reset after this snapshot was taken".into(),
                ));
            }
        }
        let mut units: BTreeMap<String, AclUnit> = BTreeMap::new();
        for g in &snap.grants {
            units.insert(g.unit.unit_id(), g.unit.clone());
        }
        // This scope's good snapshot lifts its own suspensions whose deny
        // evidence it strictly postdates; evidence older than the deny (a
        // slow sweep that started before the suspect one), or from the same
        // millisecond (F4), lifts nothing.
        {
            let mut st = tx.prepare(
                "SELECT u.repo_key, u.kind, u.ref_patterns_json FROM suspension s JOIN acl_unit u USING (unit_id)
                 WHERE s.scope_host = ?1 AND s.scope_kind = ?2 AND s.scope_subject = ?3 AND s.since < ?4
                   AND NOT EXISTS (SELECT 1 FROM perm_deny_pending d WHERE d.unit_id = s.unit_id
                                   AND d.subject_kind = s.subject_kind AND d.subject_id = s.subject_id)",
            )?;
            let rows = st.query_map(params![host.as_str(), kind, subject, snap.as_of.0], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, Option<String>>(2)?,
                ))
            })?;
            for row in rows {
                let (rk, uk, pat) = row?;
                let u = unit_of(&rk, &uk, pat)?;
                units.entry(u.unit_id()).or_insert(u);
            }
            drop(st);
            tx.execute(
                "DELETE FROM suspension WHERE scope_host = ?1 AND scope_kind = ?2 AND scope_subject = ?3 AND since < ?4
                   AND NOT EXISTS (SELECT 1 FROM perm_deny_pending d WHERE d.unit_id = suspension.unit_id
                                   AND d.subject_kind = suspension.subject_kind AND d.subject_id = suspension.subject_id)",
                params![host.as_str(), kind, subject, snap.as_of.0],
            )?;
        }
        if let Some((old_id, _)) = cur {
            // The old snapshot's units also changed readers.
            let mut st = tx.prepare("SELECT DISTINCT u.unit_id, u.repo_key, u.kind, u.ref_patterns_json FROM perm_grant g JOIN acl_unit u USING (unit_id) WHERE g.snapshot_id = ?1")?;
            let rows = st.query_map(params![old_id], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, String>(2)?,
                    r.get::<_, Option<String>>(3)?,
                ))
            })?;
            for row in rows {
                let (uid, rk, k, pat) = row?;
                units.entry(uid).or_insert(unit_of(&rk, &k, pat)?);
            }
            drop(st);
            tx.execute(
                "DELETE FROM perm_grant WHERE snapshot_id = ?1",
                params![old_id],
            )?;
            tx.execute(
                "UPDATE perm_snapshot SET current = 0 WHERE snapshot_id = ?1",
                params![old_id],
            )?;
        }
        let snapshot_id: i64 = tx.query_row(
            "INSERT INTO perm_snapshot (host_id, scope_kind, subject, identity_id, as_of, granularity_json, visibility,
                                        complete, lossy_json, committed_at, sweep_id, current)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, 1) RETURNING snapshot_id",
            params![
                host.as_str(),
                kind,
                subject,
                snap.identity.0,
                snap.as_of.0,
                serde_json::to_string(&snap.granularity)?,
                snap.visibility.map(Visibility::as_str),
                complete,
                serde_json::to_string(&lossy)?,
                now.0,
                sweep_id
            ],
            |r| r.get(0),
        )?;
        for g in grants {
            let repo_key = g.unit.repo().encode();
            let known: bool = tx
                .query_row(
                    "SELECT 1 FROM repo WHERE repo_key = ?1",
                    params![repo_key],
                    |_| Ok(true),
                )
                .optional()?
                .unwrap_or(false);
            if !known {
                return Err(StoreError::UnknownRepo(repo_key));
            }
            let (ukind, pat) = match &g.unit {
                AclUnit::Repo { .. } => ("repo", None),
                AclUnit::RepoRefClass { class, .. } => ("ref_class", Some(class.clone())),
            };
            tx.execute("INSERT OR IGNORE INTO acl_unit (unit_id, repo_key, kind, ref_patterns_json) VALUES (?1, ?2, ?3, ?4)", params![g.unit.unit_id(), repo_key, ukind, pat])?;
            // The id must name exactly this unit; anything else would attach
            // the grant to another repo's unit.
            let stored: (String, String, Option<String>) = tx.query_row(
                "SELECT repo_key, kind, ref_patterns_json FROM acl_unit WHERE unit_id = ?1",
                params![g.unit.unit_id()],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )?;
            if stored != (repo_key.clone(), ukind.to_string(), pat.clone()) {
                return Err(StoreError::Corrupt(format!(
                    "acl unit id {} names a different unit",
                    g.unit.unit_id()
                )));
            }
            tx.execute(
                "INSERT INTO perm_grant (snapshot_id, unit_id, subject_kind, subject_id, level, evidence_as_of) VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
                params![snapshot_id, g.unit.unit_id(), g.subject.kind_str(), g.subject.id_str(), g.level, g.evidence_as_of.map(|t| t.0)],
            )?;
        }
        if let SnapshotScope::Repo { repo } = &snap.scope {
            let n = tx.execute(
                "UPDATE repo SET perm_state = 'ok', perm_as_of = ?2 WHERE repo_key = ?1",
                params![repo.encode(), snap.as_of.0],
            )?;
            if n == 0 {
                return Err(StoreError::UnknownRepo(repo.encode()));
            }
            units
                .entry(AclUnit::Repo { repo: repo.clone() }.unit_id())
                .or_insert(AclUnit::Repo { repo: repo.clone() });
        }
        let epoch = bump_epoch(&tx, units.into_values().collect(), now)?;
        tx.commit()?;
        Ok(SnapshotCommit::Committed { snapshot_id, epoch })
    }

    /// The committed snapshot for a scope, with its grants.
    pub fn current_snapshot(&self, scope: &SnapshotScope) -> Result<Option<StoredSnapshot>> {
        let row = self
            .conn
            .query_row(
                "SELECT snapshot_id, as_of, complete, lossy_json, identity_id FROM perm_snapshot WHERE host_id = ?1 AND scope_kind = ?2 AND subject = ?3 AND current = 1",
                params![scope.host().as_str(), scope.kind_str(), scope.subject()],
                |r| Ok((r.get::<_, i64>(0)?, r.get::<_, i64>(1)?, r.get::<_, bool>(2)?, r.get::<_, String>(3)?, r.get::<_, String>(4)?)),
            )
            .optional()?;
        let Some((snapshot_id, as_of, complete, lossy, identity)) = row else {
            return Ok(None);
        };
        let mut st = self.conn.prepare(
            "SELECT u.repo_key, u.kind, u.ref_patterns_json, g.subject_kind, g.subject_id, g.level, g.evidence_as_of
             FROM perm_grant g JOIN acl_unit u USING (unit_id) WHERE g.snapshot_id = ?1 ORDER BY g.rowid",
        )?;
        let rows = st.query_map(params![snapshot_id], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, Option<String>>(2)?,
                r.get::<_, String>(3)?,
                r.get::<_, String>(4)?,
                r.get::<_, Option<i64>>(5)?,
                r.get::<_, Option<i64>>(6)?,
            ))
        })?;
        let mut grants = Vec::new();
        for row in rows {
            let (rk, uk, pat, sk, sid, level, evidence) = row?;
            let repo = RepoKey::decode(&rk)?;
            let unit = if uk == "repo" {
                AclUnit::Repo { repo }
            } else {
                AclUnit::RepoRefClass {
                    repo,
                    class: pat.unwrap_or_default(),
                }
            };
            let subject = crate::model::Subject::from_parts(&sk, &sid)
                .ok_or_else(|| StoreError::Corrupt(format!("subject {sk}:{sid}")))?;
            grants.push(crate::model::Grant {
                subject,
                unit,
                level,
                evidence_as_of: evidence.map(UnixMillis),
            });
        }
        Ok(Some(StoredSnapshot {
            snapshot_id,
            as_of: UnixMillis(as_of),
            identity: crate::model::IdentityId(identity),
            complete,
            lossy: serde_json::from_str(&lossy)?,
            grants,
        }))
    }
}

/// The sinks the dispatcher delivers to.
#[derive(Clone, Copy)]
pub struct Sinks<'a> {
    pub refs: &'a dyn RefChangeSink,
    pub repos: &'a dyn RepoEventSink,
    pub acl: &'a dyn AclSink,
}

impl std::fmt::Debug for Sinks<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Sinks { .. }")
    }
}

const REPO_SELECT: &str = "SELECT host_id, host_repo_id, repo_id, clone_url, default_branch, visibility, archived, disabled,
        fork_of, state, perm_state, perm_as_of, mirror_path, discovered_at FROM repo";

fn repo_row(r: &rusqlite::Row<'_>) -> Result<RepoRecord> {
    let host: String = r.get(0)?;
    let hrid: String = r.get(1)?;
    let vis: String = r.get(5)?;
    let fork: Option<String> = r.get(8)?;
    let state: String = r.get(9)?;
    let perm: String = r.get(10)?;
    Ok(RepoRecord {
        key: RepoKey::new(HostId::new(host)?, HostRepoId::new(hrid)?),
        repo_id: r.get(2)?,
        clone_url: r.get(3)?,
        default_branch: r.get(4)?,
        visibility: Visibility::parse(&vis)
            .ok_or_else(|| StoreError::Corrupt(format!("visibility {vis:?}")))?,
        archived: r.get(6)?,
        disabled: r.get(7)?,
        fork_of: fork.map(|f| RepoKey::decode(&f)).transpose()?,
        state: RepoState::parse(&state)?,
        perm_state: PermState::parse(&perm)?,
        perm_as_of: r.get::<_, Option<i64>>(11)?.map(UnixMillis),
        mirror_path: r.get::<_, Option<String>>(12)?.map(PathBuf::from),
        discovered_at: UnixMillis(r.get(13)?),
    })
}

#[cfg(test)]
mod enroll_tests;
#[cfg(test)]
mod tests;
