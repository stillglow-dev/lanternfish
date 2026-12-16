//! Open sync errors of repos (security-gaps §3.3, TM-G8).
//!
//! A fetch refused by git's object checks leaves the mirror and every
//! stored tip as they were: the previous good content keeps serving. The
//! reconciler records the refusal here, in one transaction with the
//! `ref_dropped` rows of refs that were never indexed and one operator
//! alert. The row is disclosed to principals who can see the repo
//! (`skipped[]` `sync_error`, `complete: false`) and goes in the
//! transaction of the next successful reconcile commit
//! ([`Store::commit_reconcile`]).

use std::collections::BTreeMap;

use rusqlite::{OptionalExtension, TransactionBehavior, params};

use super::{Result, Store, StoreError};
use crate::model::{DropReason, Oid, RepoKey, UnixMillis};

/// Kinds of sync error (the `kind` column).
pub const KIND_OBJECT_CHECK: &str = "object_check";

/// A row of `repo_sync_error`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SyncError {
    pub kind: String,
    /// git's fsck msg-id (validated grammar).
    pub msg_id: String,
    /// The first object git reported (hex).
    pub object: String,
    /// The first failure; kept across retries.
    pub since: UnixMillis,
    /// The latest failure.
    pub last_at: UnixMillis,
    pub attempts: u32,
    /// Advertised `ref -> oid` of the refs whose fetch failed.
    pub advertised: BTreeMap<String, String>,
}

/// What [`Store::record_sync_error`] did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SyncErrorRecorded {
    /// This failure opened the row (or named another object): an alert
    /// row was written.
    pub alerted: bool,
    pub attempts: u32,
}

impl Store {
    /// Record an object-check refusal for `key` at `now`: upsert the row
    /// (`since` kept, `attempts` + 1), record `never_indexed` refs (no
    /// stored tip) in `ref_dropped` as `object_check`, and write one alert
    /// row when the row opens or the object changes. One transaction.
    pub fn record_sync_error(
        &mut self,
        key: &RepoKey,
        msg_id: &str,
        object: &str,
        advertised: &BTreeMap<String, String>,
        never_indexed: &[(String, Option<Oid>)],
        now: UnixMillis,
    ) -> Result<SyncErrorRecorded> {
        if !crate::fsck::valid_id(msg_id)
            || !matches!(object.len(), 40 | 64)
            || !object.bytes().all(|b| b.is_ascii_hexdigit())
        {
            return Err(StoreError::InvalidUpdate(
                "sync error with an invalid msg-id or object id".into(),
            ));
        }
        // A fixed text (R116, R77 review LOW 2): it is in the store's
        // `REF_FIXED` list, so a stored copy reads back as written.
        let adv = serde_json::to_string(advertised).map_err(|_| {
            StoreError::InvalidUpdate("advertised refs could not be encoded".into())
        })?;
        let k = key.encode();
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let prev: Option<(String, u32)> = tx
            .query_row(
                "SELECT object, attempts FROM repo_sync_error WHERE repo_key = ?1",
                params![k],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()?;
        let attempts = prev.as_ref().map_or(1, |(_, a)| a.saturating_add(1));
        tx.execute(
            "INSERT INTO repo_sync_error
                 (repo_key, kind, msg_id, object, since, last_at, attempts, advertised_json)
             VALUES (?1, ?2, ?3, ?4, ?5, ?5, 1, ?6)
             ON CONFLICT(repo_key) DO UPDATE SET kind = excluded.kind, msg_id = excluded.msg_id,
                 object = excluded.object, last_at = excluded.last_at,
                 attempts = repo_sync_error.attempts + 1,
                 advertised_json = excluded.advertised_json",
            params![k, KIND_OBJECT_CHECK, msg_id, object, now.0, adv],
        )?;
        for (name, oid) in never_indexed {
            let has_tip = tx
                .query_row(
                    "SELECT 1 FROM ref_tip WHERE repo_key = ?1 AND ref_name = ?2",
                    params![k, name],
                    |_| Ok(()),
                )
                .optional()?
                .is_some();
            if has_tip {
                continue;
            }
            tx.execute(
                "INSERT INTO ref_dropped (repo_key, ref_name, oid, reason, since) VALUES (?1, ?2, ?3, ?4, ?5)
                 ON CONFLICT(repo_key, ref_name) DO UPDATE SET oid = excluded.oid, reason = excluded.reason,
                     tip_time = CASE WHEN oid IS excluded.oid THEN tip_time ELSE NULL END",
                params![
                    k,
                    name,
                    oid.as_ref().map(Oid::as_str),
                    DropReason::ObjectCheck.as_str(),
                    now.0
                ],
            )?;
        }
        let alerted = prev.as_ref().is_none_or(|(o, _)| o != object);
        if alerted {
            // Operators only: the repo key, the msg-id and the object id.
            tx.execute(
                "INSERT INTO alert (host_id, kind, detail, raised_at) VALUES (?1, ?2, ?3, ?4)",
                params![
                    key.host.as_str(),
                    KIND_OBJECT_CHECK,
                    format!("{k}: {msg_id} in object {object}"),
                    now.0
                ],
            )?;
        }
        tx.commit()?;
        Ok(SyncErrorRecorded { alerted, attempts })
    }

    /// Alert rows of `kind` (operators' view; tests and `/metrics`).
    pub fn alert_count(&self, kind: &str) -> Result<u64> {
        Ok(self.conn.query_row(
            "SELECT COUNT(*) FROM alert WHERE kind = ?1",
            params![kind],
            |r| r.get::<_, i64>(0),
        )? as u64)
    }

    /// The open sync error of one repo.
    pub fn sync_error(&self, key: &RepoKey) -> Result<Option<SyncError>> {
        Ok(self.sync_errors_where(Some(key))?.into_values().next())
    }

    /// Every open sync error.
    pub fn sync_errors(&self) -> Result<BTreeMap<RepoKey, SyncError>> {
        self.sync_errors_where(None)
    }

    fn sync_errors_where(&self, key: Option<&RepoKey>) -> Result<BTreeMap<RepoKey, SyncError>> {
        let mut st = self.conn.prepare(
            "SELECT repo_key, kind, msg_id, object, since, last_at, attempts, advertised_json
             FROM repo_sync_error WHERE ?1 IS NULL OR repo_key = ?1",
        )?;
        let rows = st.query_map(params![key.map(RepoKey::encode)], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, String>(2)?,
                r.get::<_, String>(3)?,
                r.get::<_, i64>(4)?,
                r.get::<_, i64>(5)?,
                r.get::<_, u32>(6)?,
                r.get::<_, String>(7)?,
            ))
        })?;
        let mut out = BTreeMap::new();
        for row in rows {
            let (k, kind, msg_id, object, since, last_at, attempts, adv) = row?;
            // A row that does not decode fails the read (never a silent
            // drop of a disclosure).
            let key = RepoKey::decode(&k)
                .map_err(|e| StoreError::Corrupt(format!("repo_sync_error key {k:?}: {e}")))?;
            let advertised = serde_json::from_str(&adv)
                .map_err(|e| StoreError::Corrupt(format!("repo_sync_error refs: {e}")))?;
            out.insert(
                key,
                SyncError {
                    kind,
                    msg_id,
                    object,
                    since: UnixMillis(since),
                    last_at: UnixMillis(last_at),
                    attempts,
                    advertised,
                },
            );
        }
        Ok(out)
    }
}
