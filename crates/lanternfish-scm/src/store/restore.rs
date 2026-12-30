//! Backup, restore and the permission reset after a restore
//! (security-gaps §6, `deploy.md` §7.2, threat model G5).
//!
//! A restored store carries permission snapshots from the backup time; a
//! grant revoked since then would be served again within `max_staleness`.
//! So a restored store **forgets every permission it holds** and waits for
//! fresh sweeps:
//!
//! - [`backup`] copies a live store online (a read transaction, `VACUUM
//!   INTO`) into a new `0600` file and writes the `restore_pending` marker
//!   **into the copy**, so any later writable open of that file resets.
//! - [`mark_restore_pending`] writes the marker into a file about to be put
//!   in place (the `restore` subcommand), for a copy that has none.
//! - [`Store::open`] runs [`reset_if_marked`] right after the migrations:
//!   a backup copied into place by hand is therefore the same as running
//!   `restore`. The reset and the removal of the marker are one
//!   `IMMEDIATE` transaction, so it runs exactly once.
//! - [`Store::open_read_only`] refuses a marked store
//!   ([`StoreError::RestorePending`]): a read-only reader cannot reset it
//!   and must not serve it.
//!
//! The reset (fail closed):
//! - every repo `pending`, `perm_reset_at = now`, `perm_as_of = NULL`;
//! - **every** snapshot not current (repo and user scope; their grants
//!   deleted), so no pre-restore grant is reachable, and a user snapshot
//!   taken before `now` can never grant again (`perm_reset_at`);
//! - group memberships, IdP links, ref classes and ACL layouts deleted
//!   (operator links and config grants are re-applied from the config at
//!   start; layouts are derived again by the next repo round);
//! - the hosts' ETags (`repo.meta_etag`) and listing cursors deleted;
//! - suspensions kept (they only deny);
//! - `acl_epoch = max(epoch + 1, now)` (monotonic even though the live
//!   store's epoch is unknown), with its outbox row;
//! - an `alert` row of kind `restore`;
//! - `restored_sweep_floor` = the newest `sweep_id` the backup holds: only
//!   sweeps with a larger id began after the restore, and only they count
//!   (`after_restore!`, [`Store::perm_facts`]). Ids only grow, so this holds
//!   whatever the clocks of this machine and of the backup's say;
//! - `restored_at = now` (reported, never compared with a sweep's time) and
//!   a fresh `instance_id`.

use std::collections::BTreeMap;
use std::path::Path;

use rusqlite::{
    Connection, OpenFlags, OptionalExtension, Transaction, TransactionBehavior, params,
};
use serde::{Deserialize, Serialize};

use super::{Result, Store, StoreError, insert_acl_outbox, schema, unit_of};
use crate::caps::HostKind;
use crate::model::{AclUnit, HostId, RepoKey, UnixMillis};

/// The `restore_pending` marker of a backup copy.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RestoreMarker {
    /// `instance_id` of the store the copy was taken from (`None`: the copy
    /// had none, e.g. a file from an older version).
    pub source_instance: Option<String>,
    /// The ACL epoch of the copy.
    pub epoch: u64,
    /// When the marker was written (unix ms).
    pub taken_at: i64,
}

/// What [`backup`] wrote.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BackupInfo {
    pub marker: RestoreMarker,
    pub schema_version: i64,
    pub bytes: u64,
}

/// What a reset did ([`reset_if_marked`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResetDone {
    pub marker: RestoreMarker,
    pub repos: usize,
    pub snapshots: usize,
    pub idp_links: usize,
    pub epoch: u64,
    /// Enrolled principals suspended because the replaced store's
    /// enrolled state was not carried forward (R124 §3.2).
    pub enrolled_suspended: usize,
}

/// One host's progress after a restore.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HostResync {
    pub host: HostId,
    pub kind: HostKind,
    /// A finished, non-suspect repo sweep begun after the reset.
    pub repo_sweep: bool,
    /// A finished user round begun after the reset.
    pub user_round: bool,
}

/// The state of the last restore, if the store was ever restored.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RestoreStatus {
    /// The wall clock at the reset: for display, never for a decision.
    pub restored_at: UnixMillis,
    pub hosts: Vec<HostResync>,
}

pub(super) const MARKER: &str = "restore_pending";
pub(super) const RESTORED_AT: &str = "restored_at";
/// The newest `sweep_id` at the last reset (0: there was none).
pub(super) const SWEEP_FLOOR: &str = "restored_sweep_floor";
pub(super) const INSTANCE: &str = "instance_id";

/// SQL: the row `m` is the floor, and its value a sweep id or 0 as the reset
/// writes it. A CAST alone reads text and an empty value as 0 and a number
/// that is too large as the largest one; written back, none is what it was.
macro_rules! sound_floor {
    () => {
        "m.key = 'restored_sweep_floor' AND CAST(m.value AS INTEGER) >= 0
              AND CAST(CAST(m.value AS INTEGER) AS TEXT) = m.value"
    };
}

/// SQL: the sweep row `w` began after the last restore, or the store was
/// never restored. Decided by the order of the sweep ids, never by a time:
/// the clock at the restore can be behind the backup's sweeps. A restored
/// store whose floor is missing or not sound counts no sweep (fail closed).
macro_rules! after_restore {
    () => {
        concat!(
            "w.sweep_id > COALESCE(
            (SELECT CAST(m.value AS INTEGER) FROM store_meta m WHERE ",
            $crate::store::restore::sound_floor!(),
            "),
            (SELECT 9223372036854775807 FROM store_meta m
              WHERE m.key IN ('restored_at', 'restored_sweep_floor') LIMIT 1),
            0)"
        )
    };
}
pub(super) use {after_restore, sound_floor};

fn meta(conn: &Connection, key: &str) -> Result<Option<String>> {
    Ok(conn
        .query_row(
            "SELECT value FROM store_meta WHERE key = ?1",
            params![key],
            |r| r.get(0),
        )
        .optional()?)
}

fn set_meta(tx: &Transaction<'_>, key: &str, value: &str) -> Result<()> {
    tx.execute(
        "INSERT INTO store_meta (key, value) VALUES (?1, ?2)
         ON CONFLICT(key) DO UPDATE SET value = excluded.value",
        params![key, value],
    )?;
    Ok(())
}

/// `PRAGMA integrity_check` on `conn`: `Ok` only for the single `ok` row.
fn integrity(conn: &Connection) -> Result<()> {
    let mut st = conn.prepare("PRAGMA integrity_check")?;
    let rows: Vec<String> = st
        .query_map([], |r| r.get::<_, String>(0))?
        .collect::<std::result::Result<_, _>>()?;
    if rows != ["ok"] {
        return Err(StoreError::Corrupt(format!(
            "integrity_check: {}",
            rows.join("; ")
        )));
    }
    Ok(())
}

/// `PRAGMA integrity_check` on the database file at `path` (opened
/// read-only; nothing is migrated or reset).
pub fn integrity_check(path: &Path) -> Result<()> {
    let c = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
    integrity(&c)
}

/// Copy the live store at `src` into the new file `out` (refused if it
/// exists), mode `0600`, through one read transaction (`VACUUM INTO`, safe
/// while writers run), then write the restore marker into the copy and
/// check it. The copy is a single file (rollback journal), never WAL.
pub fn backup(src: &Path, out: &Path, now: UnixMillis) -> Result<BackupInfo> {
    use std::os::unix::fs::OpenOptionsExt;
    let io = |what: &str, e: std::io::Error| StoreError::Corrupt(format!("{what}: {e}"));
    // Created empty, exclusively, 0600: VACUUM INTO writes into an empty
    // file and keeps its mode.
    std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(out)
        .map_err(|e| io(&format!("creating {}", out.display()), e))?;
    let r = (|| {
        let c = Connection::open_with_flags(src, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
        c.busy_timeout(std::time::Duration::from_secs(10))?;
        let found: i64 =
            c.query_row("SELECT version FROM schema_version WHERE id = 1", [], |r| {
                r.get(0)
            })?;
        if found > schema::CURRENT_VERSION {
            return Err(StoreError::NewerBackupSource {
                found,
                supported: schema::CURRENT_VERSION,
            });
        }
        if found < schema::CURRENT_VERSION {
            // Never tell `backup` to migrate first: that would lose the
            // pre-upgrade copy it was asked for.
            return Err(StoreError::OlderBackupSource {
                found,
                supported: schema::CURRENT_VERSION,
            });
        }
        let target = out
            .to_str()
            .ok_or_else(|| StoreError::InvalidUpdate("backup path is not UTF-8".into()))?;
        c.execute("VACUUM INTO ?1", params![target])?;
        drop(c);
        let mut copy = Connection::open(out)?;
        copy.pragma_update(None, "journal_mode", "DELETE")?;
        let marker = write_marker(&mut copy, now)?;
        integrity(&copy)?;
        let schema_version: i64 =
            copy.query_row("SELECT version FROM schema_version WHERE id = 1", [], |r| {
                r.get(0)
            })?;
        drop(copy);
        let bytes = std::fs::metadata(out)
            .map_err(|e| io("stat backup", e))?
            .len();
        Ok(BackupInfo {
            marker,
            schema_version,
            bytes,
        })
    })();
    if r.is_err() {
        let _ = std::fs::remove_file(out);
    }
    r
}

/// Write the marker into `conn` unless one is there (then it is kept).
fn write_marker(conn: &mut Connection, now: UnixMillis) -> Result<RestoreMarker> {
    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    if let Some(m) = meta(&tx, MARKER)? {
        let m: RestoreMarker = serde_json::from_str(&m)?;
        tx.commit()?;
        return Ok(m);
    }
    let epoch: i64 = tx.query_row("SELECT epoch FROM acl_epoch WHERE id = 1", [], |r| r.get(0))?;
    let marker = RestoreMarker {
        source_instance: meta(&tx, INSTANCE)?,
        epoch: epoch as u64,
        taken_at: now.0,
    };
    set_meta(&tx, MARKER, &serde_json::to_string(&marker)?)?;
    tx.commit()?;
    Ok(marker)
}

/// Migrate the database file at `path` (a store about to be put in place
/// by `restore`) and write the restore marker into it, unless it has one.
/// Does **not** reset: the reset runs at the first writable open in place.
pub fn mark_restore_pending(path: &Path, now: UnixMillis) -> Result<RestoreMarker> {
    let mut c = Connection::open(path)?;
    c.busy_timeout(std::time::Duration::from_secs(10))?;
    Store::migrate(&mut c)?;
    // The staged copy is never "carried" until `carry_forward_enrolled`
    // says so, whatever the file holds (review L-3).
    c.execute(
        "UPDATE enroll_meta SET restore_carried = 0 WHERE id = 1",
        [],
    )?;
    write_marker(&mut c, now)
}

/// Preserve live operator retirements in a staged, migrated restore copy.
///
/// The caller holds the exclusive data-dir lock until the copy is in
/// place. Checkpoint the displaced store before its WAL is removed, so
/// a crash before the rename also leaves the original retirements intact.
pub fn carry_forward_idp_retirements(live: &Path, staged: &Path) -> Result<()> {
    super::refuse_foreign_wal(live)?;
    let conn = Connection::open_with_flags(live, OpenFlags::SQLITE_OPEN_READ_WRITE)?;
    let found: i64 =
        conn.query_row("SELECT version FROM schema_version WHERE id = 1", [], |r| {
            r.get(0)
        })?;
    if found > schema::CURRENT_VERSION {
        return Err(StoreError::NewerSchema {
            found,
            supported: schema::CURRENT_VERSION,
        });
    }
    let busy: i64 = conn.query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |r| r.get(0))?;
    if busy != 0 {
        return Err(StoreError::InvalidUpdate(
            "live store is busy during restore".into(),
        ));
    }
    if found >= 18 {
        let path = staged
            .to_str()
            .ok_or_else(|| StoreError::InvalidUpdate("restore path is not UTF-8".into()))?;
        conn.execute("ATTACH DATABASE ?1 AS restored", [path])?;
        conn.execute(
            "INSERT INTO restored.idp_link_retirement (principal_id, host_id, account_id)
             SELECT principal_id, host_id, account_id FROM main.idp_link_retirement WHERE true
             ON CONFLICT (principal_id, host_id, account_id) DO NOTHING",
            [],
        )?;
        conn.execute_batch("DETACH DATABASE restored")?;
    }
    Ok(())
}

/// The enrolled part of the reset (R124 §3.2, review M3). Unless the
/// `restore` subcommand carried the replaced store's enrolled state into
/// this copy (`enroll_meta.restore_carried`), every principal that is not
/// revoked is suspended with the backup's date: a token revoked after the
/// backup can never work again, and members come back with `rotate` (a new
/// token). The reset holds no key, so a suspended row's MAC is zeroed:
/// only active rows are verified, and nobody without the key can make one
/// active again. Every `eval:` link row goes either way; the next reconcile
/// writes back the active ones.
fn reset_enrolled(tx: &Transaction<'_>, marker: &RestoreMarker, now: UnixMillis) -> Result<usize> {
    let carried: bool = tx.query_row(
        "SELECT restore_carried FROM enroll_meta WHERE id = 1",
        [],
        |r| r.get(0),
    )?;
    let mut suspended = 0;
    if !carried {
        let ids: Vec<String> = {
            let mut st = tx.prepare(
                "SELECT principal_id FROM enrolled_principal WHERE state <> 'revoked'
                 ORDER BY principal_id",
            )?;
            st.query_map([], |r| r.get(0))?
                .collect::<rusqlite::Result<_>>()?
        };
        for id in &ids {
            tx.execute(
                "UPDATE enrolled_principal SET state = 'suspended', suspended_by = 'restore',
                     backup_at = ?2, row_mac = zeroblob(32)
                 WHERE principal_id = ?1",
                params![id, marker.taken_at],
            )?;
            super::enroll::audit(tx, now, "suspended_restore", id, None, None, None)?;
        }
        suspended = ids.len();
    }
    super::enroll::delete_eval_links(tx)?;
    tx.execute(
        "UPDATE enroll_meta SET restore_carried = 0, epoch = epoch + 1 WHERE id = 1",
        [],
    )?;
    Ok(suspended)
}

/// Carry the replaced store's enrolled state into a staged restore copy
/// (R124 §3.2): every reserved id, every tombstone and the key id. Where
/// the key ids agree, a principal whose live row is no longer active, or
/// holds another token, takes its live row (valid under the same key) and,
/// unless active, loses its staged links; the copy is then marked
/// `restore_carried`, so the reset keeps the other principals. Where they
/// differ, nothing marks it, and the reset suspends everyone.
///
/// The caller holds the exclusive data-dir lock; `live` was checkpointed
/// by [`carry_forward_idp_retirements`].
pub fn carry_forward_enrolled(live: &Path, staged: &Path, now: UnixMillis) -> Result<()> {
    super::refuse_foreign_wal(live)?;
    let conn = Connection::open_with_flags(live, OpenFlags::SQLITE_OPEN_READ_WRITE)?;
    let found: i64 =
        conn.query_row("SELECT version FROM schema_version WHERE id = 1", [], |r| {
            r.get(0)
        })?;
    if found > schema::CURRENT_VERSION {
        return Err(StoreError::NewerSchema {
            found,
            supported: schema::CURRENT_VERSION,
        });
    }
    if found < schema::ENROLLED_VERSION {
        // The replaced store never had enrolled principals; the reset
        // suspends whatever the copy holds.
        return Ok(());
    }
    let path = staged
        .to_str()
        .ok_or_else(|| StoreError::InvalidUpdate("restore path is not UTF-8".into()))?;
    conn.execute("ATTACH DATABASE ?1 AS restored", [path])?;
    let r = (|| -> Result<()> {
        conn.execute_batch(
            "BEGIN IMMEDIATE;
             INSERT INTO restored.enrolled_id (principal_id)
               SELECT principal_id FROM main.enrolled_id WHERE true
               ON CONFLICT (principal_id) DO NOTHING;
             INSERT INTO restored.enrolled_tombstone (token_mac, principal_id, kind, at)
               SELECT token_mac, principal_id, kind, at FROM main.enrolled_tombstone WHERE true
               ON CONFLICT (token_mac) DO NOTHING;",
        )?;
        let live_key: Option<Vec<u8>> = conn.query_row(
            "SELECT key_id FROM main.enroll_meta WHERE id = 1",
            [],
            |r| r.get(0),
        )?;
        let staged_key: Option<Vec<u8>> = conn.query_row(
            "SELECT key_id FROM restored.enroll_meta WHERE id = 1",
            [],
            |r| r.get(0),
        )?;
        let staged_rows: i64 = conn.query_row(
            "SELECT COUNT(*) FROM restored.enrolled_principal",
            [],
            |r| r.get(0),
        )?;
        let same_key = live_key == staged_key || (staged_key.is_none() && staged_rows == 0);
        conn.execute(
            "UPDATE restored.enroll_meta SET key_id = ?1 WHERE id = 1",
            params![live_key],
        )?;
        // Whatever the keys: a principal in both stores keeps only the
        // links the live store still holds, so a link superseded, dropped
        // or claimed since the backup never comes back by itself, not even
        // with `rotate` after a suspension (review M-1 and R2-L1, H1).
        conn.execute(
            "DELETE FROM restored.enrolled_link
             WHERE principal_id IN (SELECT principal_id FROM main.enrolled_principal)
               AND (principal_id, host_id, account_id) NOT IN
                   (SELECT principal_id, host_id, account_id FROM main.enrolled_link)",
            [],
        )?;
        if same_key {
            // Principals whose live row moved on since the backup (review
            // L-1: a changed expiry or MAC counts).
            let ids: Vec<(String, bool)> = {
                let mut st = conn.prepare(
                    "SELECT l.principal_id, l.state = 'active'
                     FROM main.enrolled_principal l
                     JOIN restored.enrolled_principal s ON s.principal_id = l.principal_id
                     WHERE l.state <> 'active' OR l.token_mac <> s.token_mac
                        OR l.state <> s.state OR l.expires_at <> s.expires_at
                        OR l.created_at <> s.created_at OR l.row_mac <> s.row_mac",
                )?;
                st.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?
                    .collect::<rusqlite::Result<_>>()?
            };
            for (id, active) in ids {
                if !active {
                    conn.execute(
                        "DELETE FROM restored.enrolled_link WHERE principal_id = ?1",
                        params![id],
                    )?;
                }
                // In place: the staged links still name this row.
                conn.execute(
                    "UPDATE restored.enrolled_principal SET
                       (display, kind, token_mac, created_at, expires_at, state, unchecked,
                        suspended_by, backup_at, row_mac) =
                       (SELECT display, kind, token_mac, created_at, expires_at, state,
                               unchecked, suspended_by, backup_at, row_mac
                        FROM main.enrolled_principal WHERE principal_id = ?1)
                     WHERE principal_id = ?1",
                    params![id],
                )?;
            }
            // A principal the live store does not hold (it was itself
            // restored from an older backup) was vouched for by nobody: it
            // is suspended as the reset would, links kept for `rotate`
            // (review L-2).
            let taken_at: Option<i64> = conn
                .query_row(
                    "SELECT value FROM restored.store_meta WHERE key = ?1",
                    params![MARKER],
                    |r| r.get::<_, String>(0),
                )
                .optional()?
                .and_then(|v| serde_json::from_str::<RestoreMarker>(&v).ok())
                .map(|m| m.taken_at);
            let orphans: Vec<String> = {
                let mut st = conn.prepare(
                    "SELECT principal_id FROM restored.enrolled_principal
                     WHERE state <> 'revoked'
                       AND principal_id NOT IN (SELECT principal_id FROM main.enrolled_principal)
                     ORDER BY principal_id",
                )?;
                st.query_map([], |r| r.get(0))?
                    .collect::<rusqlite::Result<_>>()?
            };
            for id in &orphans {
                conn.execute(
                    "UPDATE restored.enrolled_principal SET state = 'suspended',
                         suspended_by = 'restore', backup_at = ?2, row_mac = zeroblob(32)
                     WHERE principal_id = ?1",
                    params![id, taken_at],
                )?;
                conn.execute(
                    "INSERT INTO restored.enrolled_audit (at, action, principal_id, actor_uid)
                     VALUES (?1, 'suspended_restore', ?2, ?3)",
                    // At the restore's time (R2-L2).
                    params![now.0, id, super::enroll::euid()],
                )?;
            }
            conn.execute(
                "UPDATE restored.enroll_meta SET restore_carried = 1 WHERE id = 1",
                [],
            )?;
        }
        conn.execute_batch("COMMIT")?;
        Ok(())
    })();
    if r.is_err() {
        let _ = conn.execute_batch("ROLLBACK");
    }
    conn.execute_batch("DETACH DATABASE restored")?;
    r
}

/// Run the reset when the marker is present (module docs). Called by
/// every writable open after the migrations.
pub(super) fn reset_if_marked(conn: &mut Connection, now: UnixMillis) -> Result<Option<ResetDone>> {
    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let Some(raw) = meta(&tx, MARKER)? else {
        return Ok(None);
    };
    let marker: RestoreMarker = serde_json::from_str(&raw)
        .map_err(|e| StoreError::Corrupt(format!("restore marker: {e}")))?;
    let repos = tx.execute(
        "UPDATE repo SET perm_state = 'pending',
                         perm_reset_at = MAX(COALESCE(perm_reset_at, ?1), ?1),
                         perm_as_of = NULL, meta_etag = NULL",
        params![now.0],
    )?;
    tx.execute(
        "DELETE FROM perm_grant WHERE snapshot_id IN (SELECT snapshot_id FROM perm_snapshot WHERE current = 1)",
        [],
    )?;
    let snapshots = tx.execute("UPDATE perm_snapshot SET current = 0 WHERE current = 1", [])?;
    tx.execute("DELETE FROM group_member", [])?;
    // R115: pending deny keys name grants that are gone now.
    tx.execute("DELETE FROM perm_deny_pending", [])?;
    let idp_links = tx.execute("DELETE FROM account_link WHERE link_source = 'idp'", [])?;
    let enrolled_suspended = reset_enrolled(&tx, &marker, now)?;
    // Nothing reads the hosts' ETags and page tokens yet; a later reader
    // must not meet the backup's.
    tx.execute("DELETE FROM inventory_cursor", [])?;
    tx.execute("DELETE FROM ref_class", [])?;
    tx.execute("DELETE FROM acl_mode", [])?;
    // A persisted structure goes with the class rows it was written with
    // (R52): it must never meet another layout's classes.
    tx.execute("DELETE FROM acl_structure", [])?;
    // So does a structure hold (review L7): it described the old layout.
    tx.execute("DELETE FROM repo_structure_hold", [])?;
    // Every unit's readers changed.
    let mut units: BTreeMap<String, AclUnit> = BTreeMap::new();
    {
        let mut st = tx.prepare("SELECT repo_key, kind, ref_patterns_json FROM acl_unit")?;
        let rows = st.query_map([], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, Option<String>>(2)?,
            ))
        })?;
        for row in rows {
            let (rk, k, pat) = row?;
            let u = unit_of(&rk, &k, pat)?;
            units.insert(u.unit_id(), u);
        }
        let mut st = tx.prepare("SELECT repo_key FROM repo")?;
        let rows = st.query_map([], |r| r.get::<_, String>(0))?;
        for row in rows {
            let u = AclUnit::Repo {
                repo: RepoKey::decode(&row?)?,
            };
            units.insert(u.unit_id(), u);
        }
    }
    tx.execute(
        "UPDATE acl_epoch SET epoch = MAX(epoch + 1, ?1) WHERE id = 1",
        params![now.0],
    )?;
    let epoch: i64 = tx.query_row("SELECT epoch FROM acl_epoch WHERE id = 1", [], |r| r.get(0))?;
    insert_acl_outbox(
        &tx,
        epoch as u64,
        units.into_values().collect(),
        Vec::new(),
        now,
    )?;
    let detail = serde_json::json!({
        "source_instance": marker.source_instance,
        "backup_epoch": marker.epoch,
        "taken_at": marker.taken_at,
        "repos_reset": repos,
        "snapshots_retired": snapshots,
        "idp_links_deleted": idp_links,
        "enrolled_suspended": enrolled_suspended,
    });
    tx.execute(
        "INSERT INTO alert (host_id, kind, detail, raised_at) VALUES (NULL, 'restore', ?1, ?2)",
        params![detail.to_string(), now.0],
    )?;
    tx.execute("DELETE FROM store_meta WHERE key = ?1", params![MARKER])?;
    set_meta(&tx, RESTORED_AT, &now.0.to_string())?;
    let floor: i64 = tx.query_row("SELECT COALESCE(MAX(sweep_id), 0) FROM sweep", [], |r| {
        r.get(0)
    })?;
    set_meta(&tx, SWEEP_FLOOR, &floor.to_string())?;
    // SQLite's randomblob is a CSPRNG (no extra dependency).
    tx.execute(
        "UPDATE store_meta SET value = lower(hex(randomblob(16))) WHERE key = ?1",
        params![INSTANCE],
    )?;
    tx.commit()?;
    Ok(Some(ResetDone {
        marker,
        repos,
        snapshots,
        idp_links,
        epoch: epoch as u64,
        enrolled_suspended,
    }))
}

/// Whether the file at `path` carries the restore marker (read-only).
pub(super) fn has_marker(conn: &Connection) -> Result<bool> {
    Ok(meta(conn, MARKER)?.is_some())
}

impl Store {
    /// This store's random instance id (a restore assigns a new one).
    pub fn instance_id(&self) -> Result<String> {
        meta(&self.conn, INSTANCE)?
            .ok_or_else(|| StoreError::Corrupt("store_meta has no instance_id".into()))
    }

    /// Whether the restore marker is present (only a read-only handle can
    /// observe it: a writable open resets and clears it).
    pub fn restore_pending(&self) -> Result<bool> {
        has_marker(&self.conn)
    }

    /// The `store_meta` key of the sweep floor, if this store was restored
    /// and its floor is missing or no sweep id: then no sweep counts as
    /// begun since the restore, and the store is not ready until it is
    /// restored again. The value is not given: it is not one of ours.
    pub fn unreadable_restore_floor(&self) -> Result<Option<&'static str>> {
        let bad: bool = self.conn.query_row(
            concat!(
                "SELECT EXISTS (SELECT 1 FROM store_meta m
                          WHERE m.key IN ('restored_at', 'restored_sweep_floor'))
                    AND NOT EXISTS (SELECT 1 FROM store_meta m WHERE ",
                sound_floor!(),
                ")"
            ),
            [],
            |r| r.get(0),
        )?;
        Ok(bad.then_some(SWEEP_FLOOR))
    }

    /// The last restore and every host's resync progress since, or `None`
    /// if the store was never restored. A user round is a `user` sweep
    /// row (the daemon records one per round). An error where the floor
    /// cannot be read ([`Store::unreadable_restore_floor`]).
    pub fn restore_status(&self) -> Result<Option<RestoreStatus>> {
        if let Some(key) = self.unreadable_restore_floor()? {
            return Err(StoreError::Corrupt(format!(
                "{key} is missing or not a sweep id"
            )));
        }
        let Some(at) = meta(&self.conn, RESTORED_AT)? else {
            return Ok(None);
        };
        let at: i64 = at
            .parse()
            .map_err(|_| StoreError::Corrupt(format!("restored_at {at:?}")))?;
        let mut st = self.conn.prepare(concat!(
            "SELECT h.host_id, h.kind,
                    EXISTS (SELECT 1 FROM sweep w WHERE w.host_id = h.host_id AND w.kind = 'repo'
                              AND w.finished_at IS NOT NULL AND w.suspect = 0 AND ",
            after_restore!(),
            "),
                    EXISTS (SELECT 1 FROM sweep w WHERE w.host_id = h.host_id AND w.kind = 'user'
                              AND w.finished_at IS NOT NULL AND ",
            after_restore!(),
            ")
             FROM host h ORDER BY h.host_id"
        ))?;
        let rows = st.query_map([], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, bool>(2)?,
                r.get::<_, bool>(3)?,
            ))
        })?;
        let mut hosts = Vec::new();
        for row in rows {
            let (h, k, repo_sweep, user_round) = row?;
            hosts.push(HostResync {
                host: HostId::new(h)?,
                kind: HostKind::parse(&k)
                    .ok_or_else(|| StoreError::Corrupt(format!("kind {k:?}")))?,
                repo_sweep,
                user_round,
            });
        }
        Ok(Some(RestoreStatus {
            restored_at: UnixMillis(at),
            hosts,
        }))
    }
}
