//! R115 (`docs/design/bbc-multi-round-sweep.md` §3.5, M3, design
//! decision 2): a genuine mass revocation is confirmed by agreeing re-reads.
//!
//! - A **mass-deny** suspect batch records its deny keys, `(repo scope,
//!   unit, subject)`, in `perm_deny_pending` (N2: never for a credential
//!   failure or a retirement, which say nothing about the repo's readers).
//!   The batch is one transaction: its own `repo` sweep row, begun, marked
//!   suspect and finished, and the suspensions (H1, N5).
//! - The guard leaves a scope's pending keys out of the deny count
//!   ([`Store::deny_pending`]), so a revocation that is real does not trip
//!   it again at every read.
//! - A non-suspect commit of the scope ([`Store::commit_perm_snapshot`])
//!   is the agreement: a pending key the read still denies gains one; at
//!   `confirm` it is confirmed and the grant is destroyed by the commit.
//!   A key still short of `confirm` keeps its grant in the committed
//!   snapshot, and keeps its suspension (N2). A key the read grants again
//!   is dropped, and its suspension lifts by the normal path. All of it is
//!   in the commit's transaction.

use std::collections::{BTreeMap, BTreeSet};

use rusqlite::{Transaction, TransactionBehavior, params};

use super::{Result, Store, StoreError, unit_of};
use crate::guard::{Assessment, SuspectReason};
use crate::model::{Grant, HostId, PermSnapshot, RepoKey, SnapshotScope, Subject, UnixMillis};

/// A pending key: `(unit id, subject kind, subject id)`.
pub type DenyKey = (String, String, String);

// Test-only fault injection: the named step returns an error, so the
// caller's transaction is dropped (rolled back).
#[cfg(test)]
thread_local! {
    pub(super) static FAIL_AT: std::cell::Cell<Option<&'static str>> =
        const { std::cell::Cell::new(None) };
}

pub(super) fn fail_point(_name: &'static str) -> Result<()> {
    #[cfg(test)]
    if FAIL_AT.with(|f| f.get()) == Some(_name) {
        return Err(StoreError::InvalidUpdate(format!(
            "injected fault at {_name}"
        )));
    }
    Ok(())
}

fn key_of(g: &Grant) -> DenyKey {
    (
        g.unit.unit_id(),
        g.subject.kind_str().to_string(),
        g.subject.id_str().to_string(),
    )
}

/// The grants of `scope`'s current snapshot, read in `tx`.
fn current_grants(tx: &Transaction<'_>, scope: &SnapshotScope) -> Result<Vec<Grant>> {
    let mut st = tx.prepare(
        "SELECT u.repo_key, u.kind, u.ref_patterns_json, g.subject_kind, g.subject_id, g.level, g.evidence_as_of
         FROM perm_snapshot p JOIN perm_grant g USING (snapshot_id) JOIN acl_unit u USING (unit_id)
         WHERE p.host_id = ?1 AND p.scope_kind = ?2 AND p.subject = ?3 AND p.current = 1",
    )?;
    let rows = st.query_map(
        params![scope.host().as_str(), scope.kind_str(), scope.subject()],
        |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, Option<String>>(2)?,
                r.get::<_, String>(3)?,
                r.get::<_, String>(4)?,
                r.get::<_, Option<i64>>(5)?,
                r.get::<_, Option<i64>>(6)?,
            ))
        },
    )?;
    let mut out = Vec::new();
    for row in rows {
        let (rk, uk, pat, sk, sid, level, ev) = row?;
        let subject = Subject::from_parts(&sk, &sid)
            .ok_or_else(|| StoreError::Corrupt(format!("subject {sk}:{sid}")))?;
        out.push(Grant {
            subject,
            unit: unit_of(&rk, &uk, pat)?,
            level,
            evidence_as_of: ev.map(UnixMillis),
        });
    }
    Ok(out)
}

/// Record `snap`'s deny keys (its scope's current grants it does not
/// repeat) as pending, each with no agreement yet and `snap.as_of` as its
/// last observation. A key already pending is left as it is ((c) review
/// LOW-3): a suspect batch is not a contradiction of its agreements (a
/// co-batched repo's new denies say nothing against it), its `joined_at`
/// is kept (N6 ages it from when it first joined), and so are its
/// `confirm` and last observation.
fn record_pending(
    tx: &Transaction<'_>,
    repo: &RepoKey,
    snap: &PermSnapshot,
    confirm: u32,
    now: UnixMillis,
) -> Result<usize> {
    let seen: BTreeSet<DenyKey> = snap.grants.iter().map(key_of).collect();
    let mut n = 0;
    for g in current_grants(tx, &snap.scope)? {
        let k = key_of(&g);
        if seen.contains(&k) {
            continue;
        }
        tx.execute(
            "INSERT INTO perm_deny_pending
                (host_id, repo_key, unit_id, subject_kind, subject_id, agreements, confirm, joined_at,
                 last_agreed_as_of)
             VALUES (?1, ?2, ?3, ?4, ?5, 0, ?6, ?7, ?8)
             ON CONFLICT (repo_key, unit_id, subject_kind, subject_id) DO NOTHING",
            params![
                repo.host.as_str(),
                repo.encode(),
                k.0,
                k.1,
                k.2,
                i64::from(confirm),
                now.0,
                snap.as_of.0
            ],
        )?;
        n += 1;
    }
    Ok(n)
}

/// The agreement step of a non-suspect commit of `repo`'s scope, in the
/// commit's transaction. Returns the grants still pending, which the
/// commit keeps in its snapshot (their suspensions stay: the commit's
/// suspension lift skips pending keys).
///
/// - (c) review LOW-2: a read agrees only when it is not older than the
///   key's last observation (`last_agreed_as_of`: the suspect read, then
///   each agreeing read). An older one (a read that began before the
///   suspect batch and committed after it) keeps the key and its count as
///   they are. A tie counts: a BBC per-repo read is stamped
///   `min(read start, seen_at)`, so reads in different rounds share an
///   `as_of` until the inventory lists again, and `as_of` cannot tell
///   rounds apart. One agreement per round is the daemon's: mode R reads a
///   repo at most once a round, and targeted syncs skip a repo the round
///   read (`swept`).
/// - (c) review LOW-1: a kept grant keeps the evidence age of the snapshot
///   that last granted it (`old_as_of`, the current snapshot's), so a read
///   that no longer grants it never makes it look freshly evidenced (D4).
pub(super) fn observe_pending(
    tx: &Transaction<'_>,
    repo: &RepoKey,
    snap: &PermSnapshot,
    old_as_of: Option<UnixMillis>,
) -> Result<Vec<Grant>> {
    let mut st = tx.prepare(
        "SELECT unit_id, subject_kind, subject_id, agreements, confirm, last_agreed_as_of
         FROM perm_deny_pending WHERE repo_key = ?1",
    )?;
    let rows: Vec<(String, String, String, i64, i64, i64)> = st
        .query_map(params![repo.encode()], |r| {
            Ok((
                r.get(0)?,
                r.get(1)?,
                r.get(2)?,
                r.get(3)?,
                r.get(4)?,
                r.get(5)?,
            ))
        })?
        .collect::<std::result::Result<_, _>>()?;
    drop(st);
    if rows.is_empty() {
        return Ok(Vec::new());
    }
    let seen: BTreeSet<DenyKey> = snap.grants.iter().map(key_of).collect();
    let current: BTreeMap<DenyKey, Grant> = current_grants(tx, &snap.scope)?
        .into_iter()
        .map(|g| (key_of(&g), g))
        .collect();
    let mut keep = Vec::new();
    for (u, sk, sid, agreements, confirm, last) in rows {
        let k = (u, sk, sid);
        let newer = snap.as_of.0 >= last;
        let agreed = if newer { agreements + 1 } else { agreements };
        // Granted again: dropped. Confirmed: dropped, and the commit
        // destroys the grant. A key with no current grant has nothing
        // left to keep.
        let drop_it = seen.contains(&k) || agreed >= confirm || !current.contains_key(&k);
        if drop_it {
            tx.execute(
                "DELETE FROM perm_deny_pending WHERE repo_key = ?1 AND unit_id = ?2 AND subject_kind = ?3 AND subject_id = ?4",
                params![repo.encode(), k.0, k.1, k.2],
            )?;
        } else {
            if newer {
                tx.execute(
                    "UPDATE perm_deny_pending SET agreements = ?5, last_agreed_as_of = ?6
                     WHERE repo_key = ?1 AND unit_id = ?2 AND subject_kind = ?3 AND subject_id = ?4",
                    params![repo.encode(), k.0, k.1, k.2, agreed, snap.as_of.0],
                )?;
            }
            let mut g = current[&k].clone();
            if let Some(old) = old_as_of {
                g.evidence_as_of = Some(g.evidence_as_of.map_or(old, |e| e.min(old)));
            }
            keep.push(g);
        }
    }
    fail_point("observe_pending")?;
    Ok(keep)
}

impl Store {
    /// R115 (§3.5, H1, N5): commit a round's suspect batch in **one
    /// transaction**: a `repo` sweep row of its own, begun at `started`,
    /// each snapshot recorded as suspect under it ([`Store::record_suspect_sweep`]),
    /// the row marked suspect and finished with the batch's size. When the
    /// batch was assessed `MassDeny` alone, its deny keys are recorded as
    /// pending (M3), `confirm` agreements to go; never for a credential
    /// failure or a retirement (N2). Returns the sweep id and the number
    /// of keys recorded.
    #[allow(clippy::too_many_arguments)]
    pub fn commit_suspect_batch(
        &mut self,
        host: &HostId,
        identity: &str,
        snaps: &[PermSnapshot],
        assessment: &Assessment,
        started: UnixMillis,
        confirm: u32,
        now: UnixMillis,
    ) -> Result<(i64, usize)> {
        if !assessment.is_suspect() {
            return Err(StoreError::InvalidUpdate(
                "commit_suspect_batch needs a suspect assessment".into(),
            ));
        }
        if snaps.iter().any(|s| s.scope.host() != host) {
            return Err(StoreError::InvalidUpdate(
                "a suspect batch snapshot is for another host".into(),
            ));
        }
        let record = assessment.suspect == [SuspectReason::MassDeny];
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let id: i64 = tx.query_row(
            "INSERT INTO sweep (host_id, identity_id, kind, started_at) VALUES (?1, ?2, 'repo', ?3) RETURNING sweep_id",
            params![host.as_str(), identity, started.0],
            |r| r.get(0),
        )?;
        let mut pending = 0;
        for snap in snaps {
            if record && let SnapshotScope::Repo { repo } = &snap.scope {
                pending += record_pending(&tx, repo, snap, confirm, now)?;
            }
            super::record_suspect_tx(&tx, &snap.scope, Some(snap), assessment, Some(id), now)?;
        }
        fail_point("suspect_batch")?;
        tx.execute(
            "UPDATE sweep SET finished_at = ?2, covered = ?3, suspect = 1 WHERE sweep_id = ?1",
            params![id, now.0, snaps.len() as i64],
        )?;
        tx.commit()?;
        Ok((id, pending))
    }

    /// The pending deny keys of `repo`'s scope (M3).
    pub fn deny_pending(&self, repo: &RepoKey) -> Result<BTreeSet<DenyKey>> {
        let mut st = self.conn.prepare(
            "SELECT unit_id, subject_kind, subject_id FROM perm_deny_pending WHERE repo_key = ?1",
        )?;
        let rows = st.query_map(params![repo.encode()], |r| {
            Ok((r.get(0)?, r.get(1)?, r.get(2)?))
        })?;
        Ok(rows.collect::<std::result::Result<_, _>>()?)
    }

    /// The host's repos with pending deny keys, each with when its oldest
    /// key joined (N6 ages it from then; L7).
    pub fn deny_pending_repos(&self, host: &HostId) -> Result<BTreeMap<RepoKey, UnixMillis>> {
        let mut st = self.conn.prepare(
            "SELECT repo_key, MIN(joined_at) FROM perm_deny_pending WHERE host_id = ?1 GROUP BY repo_key",
        )?;
        let rows = st.query_map(params![host.as_str()], |r| {
            Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?))
        })?;
        let mut out = BTreeMap::new();
        for row in rows {
            let (rk, at) = row?;
            out.insert(RepoKey::decode(&rk)?, UnixMillis(at));
        }
        Ok(out)
    }

    /// Drop `repo`'s pending keys (N6: it left the pass as a per-repo
    /// failure; its grants are refused on their own clock). Its
    /// suspensions stay until a good read lifts them.
    pub fn drop_deny_pending(&mut self, repo: &RepoKey) -> Result<usize> {
        Ok(self.conn.execute(
            "DELETE FROM perm_deny_pending WHERE repo_key = ?1",
            params![repo.encode()],
        )?)
    }
}
