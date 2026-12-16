//! Enrolled principals (R124, `docs/design/team-eval.md` §1.4).
//!
//! An enrolled principal is a store row: its token's keyed MAC, its expiry,
//! its state and its links. The enrollment key never enters the store:
//! every writer that needs a MAC is handed the key ([`EnrollKey`]), and the
//! store keeps only the key's id (`enroll_meta.key_id`).
//!
//! - **`token_mac`** is `BLAKE3-keyed(key, domain ‖ token)`; the raw token is
//!   never stored.
//! - **`row_mac`** is `BLAKE3-keyed(key, domain ‖ principal_id ‖ token_mac ‖
//!   created_at ‖ expires_at ‖ state)`. It is checked for **active** rows
//!   only: no other state grants anything, so a writer without the key (the
//!   restore reset) may move a row away from `active` by zeroing its MAC, and
//!   nobody without the key can move one back (T4). It does not cover
//!   `display`, `kind` or `unchecked`: a store writer can relabel them, but
//!   none of them grants anything.
//! - **Links** stay `'operator'` rows of `account_link`;
//!   [`Store::reconcile_operator_links_with`] makes an `eval:` principal's
//!   links exactly its active enrolled links.
//! - **Every write** is one `BEGIN IMMEDIATE` transaction that checks the
//!   key id first, writes an `enrolled_audit` row, and bumps
//!   `enroll_meta.epoch` (and the ACL epoch where links change).

use std::collections::BTreeMap;

use rusqlite::{OptionalExtension, Transaction, TransactionBehavior, params};

use super::{Result, Store, StoreError, bump_epoch};
use crate::model::{HostId, UnixMillis};

/// The prefix of every enrolled principal id, reserved in both directions
/// (team-eval §1.1).
pub const ENROLLED_PREFIX: &str = "eval:";

/// Principals that are active or suspended at most (**[T]**, §1.5).
/// Revoked rows and tombstones are not capped.
pub const MAX_LIVE_ENROLLED: i64 = 200;

/// A token lives at most this long from its issue (`created_at`), whatever
/// `extend` asks (§1.2).
pub const MAX_TOKEN_LIFE_MS: i64 = 90 * 86_400_000;

/// Whether `id` is an enrolled principal id: the prefix, then a name of
/// `[a-z0-9][a-z0-9._-]{0,62}`.
pub fn valid_enrolled_id(id: &str) -> bool {
    let Some(name) = id.strip_prefix(ENROLLED_PREFIX) else {
        return false;
    };
    let b = name.as_bytes();
    !b.is_empty()
        && b.len() <= 63
        && matches!(b[0], b'a'..=b'z' | b'0'..=b'9')
        && b[1..]
            .iter()
            .all(|c| matches!(c, b'a'..=b'z' | b'0'..=b'9' | b'.' | b'_' | b'-'))
}

/// Whether a principal id carries the reserved prefix (exact bytes).
pub fn has_enrolled_prefix(id: &str) -> bool {
    id.as_bytes().starts_with(ENROLLED_PREFIX.as_bytes())
}

/// The 32-byte enrollment key. Never printed.
#[derive(Clone)]
pub struct EnrollKey([u8; 32]);

impl std::fmt::Debug for EnrollKey {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("EnrollKey(..)")
    }
}

const KEY_ID_DOMAIN: &[u8] = b"lanternfish enrollment key id v1";
const TOKEN_DOMAIN: &[u8] = b"lanternfish enrolled token v1\0";
const ROW_DOMAIN: &[u8] = b"lanternfish enrolled row v1\0";

impl EnrollKey {
    /// A key from exactly 32 bytes.
    pub fn from_bytes(b: &[u8]) -> Option<Self> {
        Some(EnrollKey(b.try_into().ok()?))
    }

    /// `BLAKE3-keyed(key, "lanternfish enrollment key id v1")` (review M5).
    pub fn key_id(&self) -> [u8; 32] {
        *blake3::keyed_hash(&self.0, KEY_ID_DOMAIN).as_bytes()
    }

    /// The keyed MAC of a raw bearer string. Nothing branches on its shape.
    pub fn token_mac(&self, token: &str) -> [u8; 32] {
        let mut h = blake3::Hasher::new_keyed(&self.0);
        h.update(TOKEN_DOMAIN);
        h.update(token.as_bytes());
        *h.finalize().as_bytes()
    }

    /// The row MAC over the fields that decide whether a row grants.
    pub fn row_mac(
        &self,
        principal_id: &str,
        token_mac: &[u8; 32],
        created_at: i64,
        expires_at: i64,
        state: EnrolledState,
    ) -> [u8; 32] {
        let mut h = blake3::Hasher::new_keyed(&self.0);
        h.update(ROW_DOMAIN);
        h.update(&(principal_id.len() as u64).to_le_bytes());
        h.update(principal_id.as_bytes());
        h.update(token_mac);
        h.update(&created_at.to_le_bytes());
        h.update(&expires_at.to_le_bytes());
        h.update(state.as_str().as_bytes());
        *h.finalize().as_bytes()
    }
}

/// Constant-time equality of two 32-byte values (no early exit).
pub fn ct_eq32(a: &[u8; 32], b: &[u8; 32]) -> bool {
    let mut d = 0u8;
    for i in 0..32 {
        d |= a[i] ^ b[i];
    }
    std::hint::black_box(d) == 0
}

/// `enrolled_principal.state`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EnrolledState {
    Active,
    Suspended,
    Revoked,
}

impl EnrolledState {
    pub fn as_str(self) -> &'static str {
        match self {
            EnrolledState::Active => "active",
            EnrolledState::Suspended => "suspended",
            EnrolledState::Revoked => "revoked",
        }
    }

    fn parse(s: &str) -> Result<Self> {
        Ok(match s {
            "active" => EnrolledState::Active,
            "suspended" => EnrolledState::Suspended,
            "revoked" => EnrolledState::Revoked,
            _ => return Err(StoreError::Corrupt(format!("enrolled state {s:?}"))),
        })
    }
}

/// Why a principal is suspended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SuspendedBy {
    KeyRotation,
    Restore,
}

/// One `enrolled_principal` row.
#[derive(Clone, PartialEq, Eq)]
pub struct EnrolledRow {
    pub principal_id: String,
    pub display: String,
    /// `user` or `service`.
    pub kind: String,
    pub token_mac: [u8; 32],
    pub created_at: i64,
    pub expires_at: i64,
    pub state: EnrolledState,
    pub unchecked: bool,
    pub suspended_by: Option<SuspendedBy>,
    pub backup_at: Option<i64>,
    pub row_mac: [u8; 32],
    /// The row's `token_mac` is in `enrolled_tombstone` (a row brought back
    /// by a restore after its token was rotated or revoked): never live.
    pub tombstoned: bool,
}

impl std::fmt::Debug for EnrolledRow {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // No MAC is ever printed.
        f.debug_struct("EnrolledRow")
            .field("principal_id", &self.principal_id)
            .field("state", &self.state)
            .field("expires_at", &self.expires_at)
            .finish_non_exhaustive()
    }
}

impl EnrolledRow {
    /// Whether this active row is sound under `key`: the reserved prefix
    /// and name rule, and a row MAC that verifies. Non-active rows are not
    /// checked (they grant nothing).
    pub fn sound(&self, key: &EnrollKey) -> bool {
        let want = key.row_mac(
            &self.principal_id,
            &self.token_mac,
            self.created_at,
            self.expires_at,
            self.state,
        );
        // Both checks run whatever the first gives.
        let id_ok = valid_enrolled_id(&self.principal_id);
        let mac_ok = ct_eq32(&want, &self.row_mac);
        id_ok & mac_ok
    }

    /// Whether the row grants at `at` (the later of the wall clock and the
    /// store's clock high-water mark): active, unexpired, not tombstoned.
    /// [`EnrolledRow::sound`] is checked separately.
    pub fn live_at(&self, at: i64) -> bool {
        self.state == EnrolledState::Active && self.expires_at > at && !self.tombstoned
    }
}

/// What the authenticator loads in one read transaction. Its `Debug`
/// shows counts, never a MAC or the key id (§3.3, review L-6).
#[derive(Clone, Default)]
pub struct EnrollSnapshot {
    pub epoch: u64,
    pub key_id: Option<[u8; 32]>,
    /// The store's clock high-water mark.
    pub clock_hwm: Option<i64>,
    pub rows: Vec<EnrolledRow>,
    /// Every tombstoned token MAC (rotated or revoked).
    pub tombstones: Vec<[u8; 32]>,
}

/// A refused enrollment write. No variant carries a token or a MAC.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum EnrollRefusal {
    #[error(
        "the store's enrollment key id differs from this key's: the CLI and the daemon must use \
         the same auth.enrollment_key (a key rotated with rotate-enrollment-key, or another key \
         file?)"
    )]
    KeyMismatch,
    #[error("principal {0} was enrolled before: ids are never reused; choose another name")]
    NameReused(String),
    #[error("{0} is not an enrolled principal id (eval:<name>, name [a-z0-9][a-z0-9._-]{{0,62}})")]
    BadName(String),
    #[error("host {host}: account {account} is already linked in the store (to {by})")]
    AccountLinked {
        host: String,
        account: String,
        by: String,
    },
    #[error("host {host}: account {account} is held by active enrolled principal {by}")]
    AccountHeld {
        host: String,
        account: String,
        by: String,
    },
    #[error("two links to host {0} for one principal")]
    TwoLinksOneHost(String),
    #[error("host {0} is not in the store (start the daemon with it configured first)")]
    UnknownHost(String),
    #[error("at most {MAX_LIVE_ENROLLED} enrolled principals may be active or suspended")]
    Cap,
    #[error("no enrolled principal {0}")]
    NotFound(String),
    #[error("{0} is revoked: revocation is final; enroll a new name")]
    Revoked(String),
    #[error("{0} is suspended: rotate it to issue a new token")]
    Suspended(String),
    #[error(
        "{id} was suspended by a restore of a backup from {backup_at} (unix ms): a revocation \
         made after that backup cannot be known; confirm to reactivate"
    )]
    NeedsRestoreConfirm { id: String, backup_at: i64 },
    #[error("{0}: its row does not verify under this key (tampered, or another key)")]
    BadRow(String),
    #[error("no link given")]
    NoLink,
    /// `extend` to a date earlier than the current expiry, not asked for
    /// (`from` and `to` are unix ms).
    #[error("{id}: the new expiry would be earlier than its current one (a shortening)")]
    Shortens { id: String, from: i64, to: i64 },
}

/// An `add` (§1.1 step 7). Its `Debug` leaves the token MAC out (review
/// L-6).
#[derive(Clone)]
pub struct EnrollAdd {
    pub principal_id: String,
    pub display: String,
    /// `user` or `service`.
    pub kind: String,
    pub token_mac: [u8; 32],
    pub expires_at: i64,
    /// `--no-host-check`.
    pub unchecked: bool,
    pub links: Vec<(HostId, String)>,
}

impl std::fmt::Debug for EnrollSnapshot {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("EnrollSnapshot")
            .field("epoch", &self.epoch)
            .field("key_id", &self.key_id.map(|_| "<redacted>"))
            .field("clock_hwm", &self.clock_hwm)
            .field("rows", &self.rows)
            .field("tombstones", &self.tombstones.len())
            .finish()
    }
}

impl std::fmt::Debug for EnrollAdd {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("EnrollAdd")
            .field("principal_id", &self.principal_id)
            .field("display", &self.display)
            .field("kind", &self.kind)
            .field("token_mac", &"<redacted>")
            .field("expires_at", &self.expires_at)
            .field("unchecked", &self.unchecked)
            .field("links", &self.links)
            .finish()
    }
}

/// What an `add` did.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct AddDone {
    /// Stale links of expired, suspended or revoked principals deleted
    /// (principal, host).
    pub taken_over: Vec<(String, String)>,
}

/// What a `rotate` did.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RotateDone {
    /// Links kept (host, account).
    pub kept: Vec<(String, String)>,
    /// Links dropped because their account was taken meanwhile.
    pub dropped: Vec<(String, String)>,
}

/// One `enrolled_audit` row.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AuditRow {
    pub at: i64,
    pub action: String,
    pub principal_id: String,
    pub host_id: Option<String>,
    pub account_id: Option<String>,
    pub actor_uid: u32,
    pub note: Option<String>,
}

/// What reconcile is told about enrolled links (§1.4).
#[derive(Debug, Clone, Copy)]
pub struct EnrolledDesire<'a> {
    /// The enrollment key, in static mode with `enrollment_key` set. `None`
    /// (OIDC, or no key): no enrolled link is desired, and every `eval:`
    /// row is deleted.
    pub key: Option<&'a EnrollKey>,
    /// The hosts of the running config: an enrolled link on any other host
    /// is dropped and alerted.
    pub hosts: &'a [String],
}

impl EnrolledDesire<'_> {
    /// No enrolled link desired.
    pub const NONE: EnrolledDesire<'static> = EnrolledDesire {
        key: None,
        hosts: &[],
    };
}

pub(super) fn euid() -> u32 {
    crate::secfile::Ids::current().euid
}

fn row_from(r: &rusqlite::Row<'_>) -> rusqlite::Result<RawRow> {
    Ok(RawRow {
        principal_id: r.get(0)?,
        display: r.get(1)?,
        kind: r.get(2)?,
        token_mac: r.get(3)?,
        created_at: r.get(4)?,
        expires_at: r.get(5)?,
        state: r.get(6)?,
        unchecked: r.get(7)?,
        suspended_by: r.get(8)?,
        backup_at: r.get(9)?,
        row_mac: r.get(10)?,
        tombstoned: r.get(11)?,
    })
}

struct RawRow {
    principal_id: String,
    display: String,
    kind: String,
    token_mac: Vec<u8>,
    created_at: i64,
    expires_at: i64,
    state: String,
    unchecked: bool,
    suspended_by: Option<String>,
    backup_at: Option<i64>,
    row_mac: Vec<u8>,
    tombstoned: bool,
}

fn mac32(v: &[u8]) -> [u8; 32] {
    // A wrong length never verifies: an all-zero MAC matches no key's MAC
    // except by a 2^-256 chance.
    v.try_into().unwrap_or([0u8; 32])
}

impl RawRow {
    fn cook(self) -> Result<EnrolledRow> {
        Ok(EnrolledRow {
            token_mac: mac32(&self.token_mac),
            row_mac: mac32(&self.row_mac),
            state: EnrolledState::parse(&self.state)?,
            suspended_by: match self.suspended_by.as_deref() {
                None => None,
                Some("key_rotation") => Some(SuspendedBy::KeyRotation),
                Some("restore") => Some(SuspendedBy::Restore),
                Some(o) => return Err(StoreError::Corrupt(format!("suspended_by {o:?}"))),
            },
            principal_id: self.principal_id,
            display: self.display,
            kind: self.kind,
            created_at: self.created_at,
            expires_at: self.expires_at,
            unchecked: self.unchecked,
            backup_at: self.backup_at,
            tombstoned: self.tombstoned,
        })
    }
}

const ROW_SELECT: &str = "SELECT p.principal_id, p.display, p.kind, p.token_mac, p.created_at,
        p.expires_at, p.state, p.unchecked, p.suspended_by, p.backup_at, p.row_mac,
        EXISTS (SELECT 1 FROM enrolled_tombstone t WHERE t.token_mac = p.token_mac)
     FROM enrolled_principal p";

pub(super) fn read_rows(tx: &rusqlite::Connection) -> Result<Vec<EnrolledRow>> {
    let mut st = tx.prepare(&format!("{ROW_SELECT} ORDER BY p.principal_id"))?;
    let rows = st.query_map([], row_from)?;
    let mut out = Vec::new();
    for r in rows {
        out.push(r?.cook()?);
    }
    Ok(out)
}

fn read_row(tx: &rusqlite::Connection, id: &str) -> Result<Option<EnrolledRow>> {
    let r = tx
        .query_row(
            &format!("{ROW_SELECT} WHERE p.principal_id = ?1"),
            params![id],
            row_from,
        )
        .optional()?;
    r.map(RawRow::cook).transpose()
}

pub(super) fn clock_hwm(tx: &rusqlite::Connection) -> Result<Option<i64>> {
    Ok(tx
        .query_row(
            "SELECT CAST(value AS INTEGER) FROM store_meta WHERE key = 'clock_high_water'",
            [],
            |r| r.get::<_, i64>(0),
        )
        .optional()?)
}

pub(super) fn stored_key_id(tx: &rusqlite::Connection) -> Result<Option<[u8; 32]>> {
    let v: Option<Vec<u8>> =
        tx.query_row("SELECT key_id FROM enroll_meta WHERE id = 1", [], |r| {
            r.get(0)
        })?;
    Ok(v.map(|v| mac32(&v)))
}

/// The key-id check of every CLI write (M5): an unset key id is set (the
/// first write), a different one refuses.
fn check_key(tx: &Transaction<'_>, key: &EnrollKey, now: UnixMillis) -> Result<()> {
    let mine = key.key_id();
    match stored_key_id(tx)? {
        Some(k) if ct_eq32(&k, &mine) => Ok(()),
        Some(_) => Err(StoreError::Enroll(EnrollRefusal::KeyMismatch)),
        None => {
            tx.execute(
                "UPDATE enroll_meta SET key_id = ?1 WHERE id = 1",
                params![mine.as_slice()],
            )?;
            audit(tx, now, "key_set", "*", None, None, None)?;
            Ok(())
        }
    }
}

pub(super) fn audit(
    tx: &rusqlite::Connection,
    now: UnixMillis,
    action: &str,
    principal: &str,
    host: Option<&str>,
    account: Option<&str>,
    note: Option<&str>,
) -> Result<()> {
    tx.execute(
        "INSERT INTO enrolled_audit (at, action, principal_id, host_id, account_id, actor_uid, note)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
        params![now.0, action, principal, host, account, euid(), note],
    )?;
    Ok(())
}

pub(super) fn bump_enroll_epoch(tx: &rusqlite::Connection) -> Result<()> {
    tx.execute("UPDATE enroll_meta SET epoch = epoch + 1 WHERE id = 1", [])?;
    Ok(())
}

fn judge_at(tx: &rusqlite::Connection, now: UnixMillis) -> Result<i64> {
    Ok(now.0.max(clock_hwm(tx)?.unwrap_or(i64::MIN)))
}

fn host_known(tx: &rusqlite::Connection, h: &str) -> Result<bool> {
    Ok(tx
        .query_row("SELECT 1 FROM host WHERE host_id = ?1", params![h], |_| {
            Ok(())
        })
        .optional()?
        .is_some())
}

fn refuse<T>(r: EnrollRefusal) -> Result<T> {
    Err(StoreError::Enroll(r))
}

/// Raise the clock mark to `now` inside a write (the CLI advances it too,
/// review L5).
fn raise_hwm(tx: &rusqlite::Connection, now: UnixMillis) -> Result<()> {
    tx.execute(
        "INSERT INTO store_meta (key, value) VALUES ('clock_high_water', ?1)
         ON CONFLICT(key) DO UPDATE SET value = CAST(MAX(CAST(value AS INTEGER), CAST(excluded.value AS INTEGER)) AS TEXT)",
        params![now.0.to_string()],
    )?;
    Ok(())
}

/// An enrolled principal's links: (host id, account id), by host.
pub type LinkList = Vec<(String, String)>;

impl Store {
    /// Set this handle's busy timeout (the authenticator's short one).
    pub fn set_busy_timeout(&self, d: std::time::Duration) -> Result<()> {
        self.conn.busy_timeout(d)?;
        Ok(())
    }

    /// The enrollment epoch, key id and clock mark, then (when `reload`)
    /// every row and tombstone, in **one** read transaction (review M4).
    /// `reload(epoch)` decides from the epoch read whether rows are read.
    pub fn load_enrolled(
        &mut self,
        reload: impl FnOnce(u64) -> bool,
    ) -> Result<(EnrollSnapshot, bool)> {
        let tx = self.conn.transaction()?;
        let (epoch, key): (i64, Option<Vec<u8>>) = tx.query_row(
            "SELECT epoch, key_id FROM enroll_meta WHERE id = 1",
            [],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )?;
        let mut snap = EnrollSnapshot {
            epoch: epoch as u64,
            key_id: key.map(|k| mac32(&k)),
            clock_hwm: clock_hwm(&tx)?,
            ..Default::default()
        };
        let loaded = reload(snap.epoch);
        if loaded {
            snap.rows = read_rows(&tx)?;
            let mut st = tx.prepare("SELECT token_mac FROM enrolled_tombstone")?;
            let rows = st.query_map([], |r| r.get::<_, Vec<u8>>(0))?;
            for r in rows {
                snap.tombstones.push(mac32(&r?));
            }
        }
        drop(tx);
        Ok((snap, loaded))
    }

    /// Every enrolled principal with its links (host, account), for `list`.
    pub fn enrolled(&self) -> Result<Vec<(EnrolledRow, LinkList)>> {
        let rows = read_rows(&self.conn)?;
        let mut links: BTreeMap<String, Vec<(String, String)>> = BTreeMap::new();
        let mut st = self.conn.prepare(
            "SELECT principal_id, host_id, account_id FROM enrolled_link
             ORDER BY principal_id, host_id",
        )?;
        let it = st.query_map([], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, String>(2)?,
            ))
        })?;
        for r in it {
            let (p, h, a) = r?;
            links.entry(p).or_default().push((h, a));
        }
        Ok(rows
            .into_iter()
            .map(|r| {
                let l = links.remove(&r.principal_id).unwrap_or_default();
                (r, l)
            })
            .collect())
    }

    /// Every `enrolled_audit` row, oldest first.
    pub fn enrolled_audit(&self) -> Result<Vec<AuditRow>> {
        let mut st = self.conn.prepare(
            "SELECT at, action, principal_id, host_id, account_id, actor_uid, note
             FROM enrolled_audit ORDER BY rowid",
        )?;
        let it = st.query_map([], |r| {
            Ok(AuditRow {
                at: r.get(0)?,
                action: r.get(1)?,
                principal_id: r.get(2)?,
                host_id: r.get(3)?,
                account_id: r.get(4)?,
                actor_uid: r.get::<_, i64>(5)? as u32,
                note: r.get(6)?,
            })
        })?;
        Ok(it.collect::<rusqlite::Result<_>>()?)
    }

    /// Whether `id` was ever enrolled (`enrolled_id`).
    pub fn enrolled_id_reserved(&self, id: &str) -> Result<bool> {
        Ok(self
            .conn
            .query_row(
                "SELECT 1 FROM enrolled_id WHERE principal_id = ?1",
                params![id],
                |_| Ok(()),
            )
            .optional()?
            .is_some())
    }

    /// The enrollment key id stored (`None`: never set).
    pub fn enrollment_key_id(&self) -> Result<Option<[u8; 32]>> {
        stored_key_id(&self.conn)
    }

    /// How many enrolled principal rows exist (any state).
    pub fn enrolled_count(&self) -> Result<u64> {
        let n: i64 = self
            .conn
            .query_row("SELECT COUNT(*) FROM enrolled_principal", [], |r| r.get(0))?;
        Ok(n as u64)
    }

    /// `principal add` (§1.1 step 7): one `BEGIN IMMEDIATE` transaction with
    /// the key-id check, the collision reads, the row, the links by plain
    /// `INSERT`, the audit rows and both epochs.
    pub fn enroll_add(
        &mut self,
        req: &EnrollAdd,
        key: &EnrollKey,
        now: UnixMillis,
    ) -> Result<AddDone> {
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        check_key(&tx, key, now)?;
        raise_hwm(&tx, now)?;
        let id = req.principal_id.as_str();
        if !valid_enrolled_id(id) {
            return refuse(EnrollRefusal::BadName(id.to_string()));
        }
        if req.links.is_empty() {
            return refuse(EnrollRefusal::NoLink);
        }
        let reserved: bool = tx
            .query_row(
                "SELECT 1 FROM enrolled_id WHERE principal_id = ?1",
                params![id],
                |_| Ok(()),
            )
            .optional()?
            .is_some();
        if reserved {
            return refuse(EnrollRefusal::NameReused(id.to_string()));
        }
        let live: i64 = tx.query_row(
            "SELECT COUNT(*) FROM enrolled_principal WHERE state IN ('active', 'suspended')",
            [],
            |r| r.get(0),
        )?;
        if live >= MAX_LIVE_ENROLLED {
            return refuse(EnrollRefusal::Cap);
        }
        let at = judge_at(&tx, now)?;
        let mut hosts = std::collections::BTreeSet::new();
        let mut done = AddDone::default();
        for (h, a) in &req.links {
            let h = h.as_str();
            if !hosts.insert(h) {
                return refuse(EnrollRefusal::TwoLinksOneHost(h.to_string()));
            }
            if !host_known(&tx, h)? {
                return refuse(EnrollRefusal::UnknownHost(h.to_string()));
            }
            // An enrolled link of another principal: refused while that
            // principal is active and unexpired; a stale one is taken over
            // (review M2).
            let holder: Option<String> = tx
                .query_row(
                    "SELECT principal_id FROM enrolled_link WHERE host_id = ?1 AND account_id = ?2",
                    params![h, a],
                    |r| r.get(0),
                )
                .optional()?;
            let mut stale_holder = None;
            if let Some(p) = holder {
                let row = read_row(&tx, &p)?;
                let held = row.as_ref().is_some_and(|r| r.live_at(at) && r.sound(key));
                if held {
                    return refuse(EnrollRefusal::AccountHeld {
                        host: h.to_string(),
                        account: a.clone(),
                        by: p,
                    });
                }
                tx.execute(
                    "DELETE FROM enrolled_link WHERE host_id = ?1 AND account_id = ?2",
                    params![h, a],
                )?;
                audit(
                    &tx,
                    now,
                    "stale_link_takeover",
                    &p,
                    Some(h),
                    Some(a),
                    Some(id),
                )?;
                done.taken_over.push((p.clone(), h.to_string()));
                stale_holder = Some(p);
            }
            // Any account_link row, whatever its source (review H2), except
            // the stale holder's own leftover.
            let linked: Option<String> = tx
                .query_row(
                    "SELECT principal_id FROM account_link WHERE host_id = ?1 AND account_id = ?2",
                    params![h, a],
                    |r| r.get(0),
                )
                .optional()?;
            match linked {
                Some(p) if stale_holder.as_deref() == Some(p.as_str()) => {
                    tx.execute(
                        "DELETE FROM account_link WHERE host_id = ?1 AND account_id = ?2",
                        params![h, a],
                    )?;
                }
                Some(p) => {
                    return refuse(EnrollRefusal::AccountLinked {
                        host: h.to_string(),
                        account: a.clone(),
                        by: p,
                    });
                }
                None => {}
            }
        }
        // Never past 90 days from issue, whatever the caller asks (review
        // L-5; `extend` caps the same way).
        let expires_at = req.expires_at.min(now.0.saturating_add(MAX_TOKEN_LIFE_MS));
        let mac = key.row_mac(id, &req.token_mac, now.0, expires_at, EnrolledState::Active);
        tx.execute(
            "INSERT INTO enrolled_principal (principal_id, display, kind, token_mac, created_at,
                 expires_at, state, unchecked, row_mac)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, 'active', ?7, ?8)",
            params![
                id,
                req.display,
                req.kind,
                req.token_mac.as_slice(),
                now.0,
                expires_at,
                req.unchecked,
                mac.as_slice()
            ],
        )?;
        tx.execute(
            "INSERT INTO enrolled_id (principal_id) VALUES (?1)",
            params![id],
        )?;
        audit(&tx, now, "add", id, None, None, None)?;
        for (h, a) in &req.links {
            tx.execute(
                "INSERT INTO enrolled_link (principal_id, host_id, account_id) VALUES (?1, ?2, ?3)",
                params![id, h.as_str(), a],
            )?;
            tx.execute(
                "INSERT INTO account_link (principal_id, host_id, account_id, link_source, linked_at)
                 VALUES (?1, ?2, ?3, 'operator', ?4)",
                params![id, h.as_str(), a, now.0],
            )?;
            if req.unchecked {
                audit(
                    &tx,
                    now,
                    "link_unchecked",
                    id,
                    Some(h.as_str()),
                    Some(a),
                    None,
                )?;
            }
        }
        bump_enroll_epoch(&tx)?;
        bump_epoch(&tx, Vec::new(), now)?;
        tx.commit()?;
        Ok(done)
    }

    /// `principal rotate` (§1.2): a new token for an active, expired or
    /// suspended principal; same id and links (a link whose account was
    /// taken meanwhile is dropped). The old MAC is tombstoned. A principal
    /// suspended by a restore needs `confirm_restore`.
    pub fn enroll_rotate(
        &mut self,
        id: &str,
        key: &EnrollKey,
        new_token_mac: [u8; 32],
        expires_at: i64,
        confirm_restore: bool,
        now: UnixMillis,
    ) -> Result<RotateDone> {
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        check_key(&tx, key, now)?;
        raise_hwm(&tx, now)?;
        let Some(row) = read_row(&tx, id)? else {
            return refuse(EnrollRefusal::NotFound(id.to_string()));
        };
        match (row.state, row.suspended_by) {
            (EnrolledState::Revoked, _) => return refuse(EnrollRefusal::Revoked(id.to_string())),
            (EnrolledState::Suspended, Some(SuspendedBy::Restore)) if !confirm_restore => {
                return refuse(EnrollRefusal::NeedsRestoreConfirm {
                    id: id.to_string(),
                    backup_at: row.backup_at.unwrap_or(0),
                });
            }
            (EnrolledState::Active, _) if !row.sound(key) => {
                return refuse(EnrollRefusal::BadRow(id.to_string()));
            }
            _ => {}
        }
        // Revocation is final. A non-active row's state is not covered by a
        // verified MAC, so a store writer could relabel a revoked row
        // `suspended`; the tombstone, which restore carries and nothing
        // deletes, still says revoked (review L-4).
        let revoked: bool = tx
            .query_row(
                "SELECT 1 FROM enrolled_tombstone WHERE principal_id = ?1 AND kind = 'revoked'",
                params![id],
                |_| Ok(()),
            )
            .optional()?
            .is_some();
        if revoked {
            return refuse(EnrollRefusal::Revoked(id.to_string()));
        }
        let expires_at = expires_at.min(now.0.saturating_add(MAX_TOKEN_LIFE_MS));
        tx.execute(
            "INSERT INTO enrolled_tombstone (token_mac, principal_id, kind, at)
             VALUES (?1, ?2, 'rotated', ?3) ON CONFLICT (token_mac) DO NOTHING",
            params![row.token_mac.as_slice(), id, now.0],
        )?;
        let mac = key.row_mac(id, &new_token_mac, now.0, expires_at, EnrolledState::Active);
        tx.execute(
            "UPDATE enrolled_principal SET token_mac = ?2, created_at = ?3, expires_at = ?4,
                 state = 'active', suspended_by = NULL, backup_at = NULL, row_mac = ?5
             WHERE principal_id = ?1",
            params![
                id,
                new_token_mac.as_slice(),
                now.0,
                expires_at,
                mac.as_slice()
            ],
        )?;
        let mut done = RotateDone::default();
        let links: Vec<(String, String)> = {
            let mut st = tx.prepare(
                "SELECT host_id, account_id FROM enrolled_link WHERE principal_id = ?1
                 ORDER BY host_id",
            )?;
            st.query_map(params![id], |r| Ok((r.get(0)?, r.get(1)?)))?
                .collect::<rusqlite::Result<_>>()?
        };
        for (h, a) in links {
            let linked: Option<String> = tx
                .query_row(
                    "SELECT principal_id FROM account_link WHERE host_id = ?1 AND account_id = ?2",
                    params![h, a],
                    |r| r.get(0),
                )
                .optional()?;
            let ok = host_known(&tx, &h)? && linked.as_deref().is_none_or(|p| p == id);
            if ok {
                if linked.is_none() {
                    tx.execute(
                        "INSERT INTO account_link (principal_id, host_id, account_id, link_source, linked_at)
                         VALUES (?1, ?2, ?3, 'operator', ?4)",
                        params![id, h, a, now.0],
                    )?;
                }
                done.kept.push((h, a));
            } else {
                tx.execute(
                    "DELETE FROM enrolled_link WHERE host_id = ?1 AND account_id = ?2",
                    params![h, a],
                )?;
                audit(&tx, now, "link_dropped", id, Some(&h), Some(&a), None)?;
                done.dropped.push((h, a));
            }
        }
        audit(&tx, now, "rotate", id, None, None, None)?;
        bump_enroll_epoch(&tx)?;
        bump_epoch(&tx, Vec::new(), now)?;
        tx.commit()?;
        Ok(done)
    }

    /// `principal extend` (§1.2): move `expires_at` of one principal
    /// (`Some`) or of every active one (`None`), to the earliest of `until`,
    /// 90 days from the token's issue and `trial_ends`. Never changes
    /// `state`; refuses revoked and suspended principals. A new expiry
    /// earlier than the current one is refused, the whole call with it,
    /// unless `allow_shorten` (`--shorten`, operator UX A5). Returns each
    /// principal's new expiry.
    pub fn enroll_extend(
        &mut self,
        which: Option<&str>,
        until: i64,
        trial_ends: i64,
        allow_shorten: bool,
        key: &EnrollKey,
        now: UnixMillis,
    ) -> Result<Vec<(String, i64)>> {
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        check_key(&tx, key, now)?;
        raise_hwm(&tx, now)?;
        let rows = match which {
            Some(id) => {
                let Some(r) = read_row(&tx, id)? else {
                    return refuse(EnrollRefusal::NotFound(id.to_string()));
                };
                match r.state {
                    EnrolledState::Revoked => {
                        return refuse(EnrollRefusal::Revoked(id.to_string()));
                    }
                    EnrolledState::Suspended => {
                        return refuse(EnrollRefusal::Suspended(id.to_string()));
                    }
                    EnrolledState::Active => vec![r],
                }
            }
            None => read_rows(&tx)?
                .into_iter()
                .filter(|r| r.state == EnrolledState::Active)
                .collect(),
        };
        let mut out = Vec::new();
        for r in rows {
            if !r.sound(key) {
                return refuse(EnrollRefusal::BadRow(r.principal_id));
            }
            let new = until
                .min(r.created_at.saturating_add(MAX_TOKEN_LIFE_MS))
                .min(trial_ends);
            if new < r.expires_at && !allow_shorten {
                return refuse(EnrollRefusal::Shortens {
                    id: r.principal_id,
                    from: r.expires_at,
                    to: new,
                });
            }
            let mac = key.row_mac(
                &r.principal_id,
                &r.token_mac,
                r.created_at,
                new,
                EnrolledState::Active,
            );
            tx.execute(
                "UPDATE enrolled_principal SET expires_at = ?2, row_mac = ?3 WHERE principal_id = ?1",
                params![r.principal_id, new, mac.as_slice()],
            )?;
            audit(
                &tx,
                now,
                "extend",
                &r.principal_id,
                None,
                None,
                Some(&new.to_string()),
            )?;
            out.push((r.principal_id, new));
        }
        bump_enroll_epoch(&tx)?;
        tx.commit()?;
        Ok(out)
    }

    /// `principal revoke` (§1.2): terminal and idempotent. Marks the row
    /// revoked, tombstones its token, deletes its `enrolled_link` and
    /// `account_link` rows, and bumps both epochs. Returns `false` when it
    /// was revoked already.
    pub fn enroll_revoke(&mut self, id: &str, key: &EnrollKey, now: UnixMillis) -> Result<bool> {
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        check_key(&tx, key, now)?;
        raise_hwm(&tx, now)?;
        let Some(row) = read_row(&tx, id)? else {
            return refuse(EnrollRefusal::NotFound(id.to_string()));
        };
        if row.state == EnrolledState::Revoked {
            tx.commit()?;
            return Ok(false);
        }
        tx.execute(
            "INSERT INTO enrolled_tombstone (token_mac, principal_id, kind, at)
             VALUES (?1, ?2, 'revoked', ?3)
             ON CONFLICT (token_mac) DO UPDATE SET kind = 'revoked', at = excluded.at",
            params![row.token_mac.as_slice(), id, now.0],
        )?;
        let mac = key.row_mac(
            id,
            &row.token_mac,
            row.created_at,
            row.expires_at,
            EnrolledState::Revoked,
        );
        tx.execute(
            "UPDATE enrolled_principal SET state = 'revoked', suspended_by = NULL, row_mac = ?2
             WHERE principal_id = ?1",
            params![id, mac.as_slice()],
        )?;
        tx.execute(
            "DELETE FROM enrolled_link WHERE principal_id = ?1",
            params![id],
        )?;
        tx.execute(
            "DELETE FROM account_link WHERE principal_id = ?1",
            params![id],
        )?;
        audit(&tx, now, "revoke", id, None, None, None)?;
        bump_enroll_epoch(&tx)?;
        bump_epoch(&tx, Vec::new(), now)?;
        tx.commit()?;
        Ok(true)
    }

    /// `rotate-enrollment-key` (§1.4): store `new`'s key id, suspend every
    /// active principal (re-MACed under `new`), drop every `eval:` link
    /// row, bump both epochs. Returns how many were suspended.
    pub fn enroll_rotate_key(&mut self, new: &EnrollKey, now: UnixMillis) -> Result<usize> {
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        tx.execute(
            "UPDATE enroll_meta SET key_id = ?1 WHERE id = 1",
            params![new.key_id().as_slice()],
        )?;
        let rows: Vec<EnrolledRow> = read_rows(&tx)?
            .into_iter()
            .filter(|r| r.state == EnrolledState::Active)
            .collect();
        for r in &rows {
            let mac = new.row_mac(
                &r.principal_id,
                &r.token_mac,
                r.created_at,
                r.expires_at,
                EnrolledState::Suspended,
            );
            tx.execute(
                "UPDATE enrolled_principal SET state = 'suspended', suspended_by = 'key_rotation',
                     row_mac = ?2 WHERE principal_id = ?1",
                params![r.principal_id, mac.as_slice()],
            )?;
            audit(
                &tx,
                now,
                "suspended_key_rotation",
                &r.principal_id,
                None,
                None,
                None,
            )?;
        }
        audit(&tx, now, "key_rotation", "*", None, None, None)?;
        delete_eval_links(&tx)?;
        bump_enroll_epoch(&tx)?;
        bump_epoch(&tx, Vec::new(), now)?;
        tx.commit()?;
        Ok(rows.len())
    }
}

/// Delete every `account_link` row of an `eval:` principal (exact prefix
/// bytes; `LIKE` would fold case). Returns how many.
pub(super) fn delete_eval_links(tx: &rusqlite::Connection) -> Result<usize> {
    Ok(tx.execute(
        "DELETE FROM account_link WHERE substr(principal_id, 1, 5) = 'eval:'",
        [],
    )?)
}

/// The enrolled links reconcile desires (§1.4 step 2), read inside its
/// transaction: active, unexpired at `at`, sound under the key, on a
/// configured and known host. Every other enrolled link of an active
/// principal is reported as bad (principal, host).
pub(super) struct EnrolledLinks {
    pub links: Vec<(String, String, String)>,
    pub bad: Vec<(String, Option<String>)>,
    pub key_mismatch: bool,
}

pub(super) fn desired_enrolled(
    tx: &rusqlite::Connection,
    d: &EnrolledDesire<'_>,
    now: UnixMillis,
) -> Result<EnrolledLinks> {
    let mut out = EnrolledLinks {
        links: Vec::new(),
        bad: Vec::new(),
        key_mismatch: false,
    };
    let Some(key) = d.key else {
        return Ok(out);
    };
    if let Some(k) = stored_key_id(tx)?
        && !ct_eq32(&k, &key.key_id())
    {
        out.key_mismatch = true;
        return Ok(out);
    }
    let at = judge_at(tx, now)?;
    let rows: BTreeMap<String, EnrolledRow> = read_rows(tx)?
        .into_iter()
        .map(|r| (r.principal_id.clone(), r))
        .collect();
    let mut st = tx.prepare(
        "SELECT principal_id, host_id, account_id FROM enrolled_link ORDER BY principal_id, host_id",
    )?;
    let it = st.query_map([], |r| {
        Ok((
            r.get::<_, String>(0)?,
            r.get::<_, String>(1)?,
            r.get::<_, String>(2)?,
        ))
    })?;
    let mut bad_rows = std::collections::BTreeSet::new();
    for r in it {
        let (p, h, a) = r?;
        let Some(row) = rows.get(&p) else {
            out.bad.push((p, Some(h)));
            continue;
        };
        if !row.live_at(at) {
            continue;
        }
        if !row.sound(key) {
            if bad_rows.insert(p.clone()) {
                out.bad.push((p, None));
            }
            continue;
        }
        if !d.hosts.iter().any(|c| c == &h) || !host_known(tx, &h)? {
            out.bad.push((p, Some(h)));
            continue;
        }
        out.links.push((p, h, a));
    }
    Ok(out)
}

/// Raise an alert unless an unacknowledged one with the same kind and
/// detail is open (a bad row is seen every round).
pub(super) fn alert_once(
    tx: &rusqlite::Connection,
    kind: &str,
    detail: &str,
    now: i64,
) -> Result<()> {
    let open = tx
        .query_row(
            "SELECT 1 FROM alert WHERE kind = ?1 AND detail = ?2 AND acked_at IS NULL",
            params![kind, detail],
            |_| Ok(()),
        )
        .optional()?
        .is_some();
    if !open {
        tx.execute(
            "INSERT INTO alert (host_id, kind, detail, raised_at) VALUES (NULL, ?1, ?2, ?3)",
            params![kind, detail, now],
        )?;
    }
    Ok(())
}
