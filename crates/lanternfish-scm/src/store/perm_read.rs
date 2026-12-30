//! The query-path read side of the permission store (design `e2e.md`
//! §4.1, SCM slice 8), plus the writers the daemon owns: operator links,
//! config explicit grants and sweep bookkeeping.
//!
//! Everything a principal's view needs is read by [`Store::perm_facts`] in
//! **one** read transaction, together with the ACL epoch it was read at, so
//! a caller that caches by that epoch can never pair old grants with a new
//! epoch. The facts are raw (grants with their `as_of`, suspension flags,
//! repo states); the five filtering rules and D4 are applied by the caller
//! at request time, because they depend on the clock.
//!
//! The facts hold only the principal's own links, groups, user snapshots
//! and grant paths, plus host-wide facts. Nothing in them names a repo the
//! principal has no grant path to, except pseudo-subject grants (public,
//! all-authenticated, ...), which are by definition about every principal.

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

use rusqlite::{Connection, OpenFlags, OptionalExtension, TransactionBehavior, params};

use super::enroll::{self, EnrolledDesire};
use super::restore::after_restore;
use super::{PermState, RepoState, Result, Store, StoreError, bump_epoch, schema, unit_of};
use crate::caps::{HostCaps, HostKind};
use crate::model::{
    AclMode, AclUnit, HostId, PrincipalId, RepoKey, Subject, UnixMillis, Visibility,
};

/// Host-wide permission facts: the same for every principal.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HostPermFacts {
    pub kind: HostKind,
    /// The host has ref-level ACLs (Gerrit): repos are laid out in
    /// [`AclMode`]s, and grants come only from per-user probes.
    pub ref_read_acl: bool,
    /// `started_at` of the newest finished, non-suspect repo sweep (its
    /// permissions are at least that fresh). `None`: never swept.
    pub last_repo_sweep: Option<UnixMillis>,
    /// R115 (§3.6, review HIGH-1): `finished_at` of the newest finished,
    /// non-suspect repo sweep since any restore. On a host that sweeps in
    /// passes (Bitbucket Cloud) the next pass begins as one finishes, so
    /// this ages like the running pass's start; a pass row opened or
    /// resumed (after an outage, at a restart, in a crash loop) cannot
    /// refresh it. A host-wide fact like [`Self::last_repo_sweep`], so it
    /// names no repo.
    pub pass_finished: Option<UnixMillis>,
    /// R115 (re-read N1, review LOW-4): `started_at` of the same row as
    /// [`Self::pass_finished`] (the newest finished, non-suspect repo
    /// sweep since any restore, by `finished_at`), so the two give that
    /// one pass's length. `last_repo_sweep` is the newest start, which
    /// may be another row's.
    pub pass_started: Option<UnixMillis>,
    /// A current repo-scope snapshot of an indexed repo of this host is
    /// incomplete: some readers may be missing. Only a `gone` repo's
    /// leftover snapshot does not count (R85 §4.1): a gone repo is purged
    /// from the index, as the evaluator's gone short-circuit assumes.
    /// Unsynced, suspended and quarantined repos stay indexed, so they
    /// count (R85 fix review H1).
    pub lossy: bool,
    /// R154 (R142 audit MEDIUM-1): the host's permission account lists
    /// repositories its inventory cannot, so they are never indexed
    /// ([`Store::set_undiscovered`]). A host-wide bit like [`Self::lossy`]:
    /// it names no repo and is the same for every principal (E5).
    pub undiscovered: bool,
}

/// Who asserted a link.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum LinkSource {
    /// The config (`[[principal]].links`).
    Operator,
    /// An IdP link claim (design `deploy.md` §2.6). Counts only while the
    /// principal's current token asserts it and before `expires_at`.
    Idp,
}

impl LinkSource {
    pub fn as_str(self) -> &'static str {
        match self {
            LinkSource::Operator => "operator",
            LinkSource::Idp => "idp",
        }
    }

    fn parse(s: &str) -> Result<Self> {
        match s {
            "operator" => Ok(LinkSource::Operator),
            "idp" => Ok(LinkSource::Idp),
            other => Err(StoreError::Corrupt(format!("link_source {other:?}"))),
        }
    }
}

/// One of the principal's links to a host account, with the principal's
/// own user snapshot on that account, if any.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LinkFacts {
    pub host: HostId,
    /// The host's stable account id.
    pub account: String,
    /// `(as_of, complete)` of the current user-scope snapshot.
    pub user_snapshot: Option<(UnixMillis, bool)>,
    pub source: LinkSource,
    /// IdP links: when the link lapses (the reader treats it as absent
    /// from then on, before the sweep deletes it).
    pub expires_at: Option<UnixMillis>,
}

/// What [`Store::assert_idp_link`] did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IdpLinkOutcome {
    /// A new IdP link.
    Inserted,
    /// The principal's existing IdP link got a later expiry.
    Refreshed,
    /// Already linked; expiry not yet due for a refresh.
    Unchanged,
    /// The principal already holds an operator link to this account.
    OperatorLinked,
    /// The account is operator-linked to another principal (operator wins).
    ConflictOperator,
    /// The principal holds an operator link to another account on this
    /// host: the operator link is authoritative, so the claim is refused
    /// and the principal's IdP links on the host are dropped (R134: one
    /// account per principal per host, never a union).
    OperatorOnHost,
    /// The local operator durably retired this exact IdP mapping.
    Retired,
    /// The account holds a live IdP link to another principal (never moved
    /// implicitly).
    ConflictIdp,
    /// A token issued before the newest one applied for (principal, host):
    /// nothing changed (F5, perm-freshness: an older token never restores
    /// what a newer one removed or changed, across restarts too).
    Older,
    /// A token issued at the same instant as the newest one applied, naming
    /// another account: the principal's IdP links on the host are removed
    /// (fail closed, as the request gate does) until a newer token.
    TieConflict,
}

impl IdpLinkOutcome {
    pub fn as_str(self) -> &'static str {
        match self {
            IdpLinkOutcome::Inserted => "inserted",
            IdpLinkOutcome::Refreshed => "refreshed",
            IdpLinkOutcome::Unchanged => "unchanged",
            IdpLinkOutcome::OperatorLinked => "operator_linked",
            IdpLinkOutcome::ConflictOperator => "operator",
            IdpLinkOutcome::OperatorOnHost => "operator_host",
            IdpLinkOutcome::ConflictIdp => "idp",
            IdpLinkOutcome::Older => "older",
            IdpLinkOutcome::Retired => "retired",
            IdpLinkOutcome::TieConflict => "tie",
        }
    }
}

/// A current snapshot grant whose subject may be the principal: one of
/// its linked accounts, a group one of them is in, or a pseudo-subject.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct GrantFact {
    pub unit: AclUnit,
    pub subject: Subject,
    /// The granting snapshot's `as_of`.
    pub as_of: UnixMillis,
    /// A suspension is in force on (unit, this grant's subject).
    pub suspended: bool,
}

/// An explicit (lanternfish-side) grant to the principal.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct ExplicitFact {
    pub unit: AclUnit,
    pub expires_at: Option<UnixMillis>,
}

/// Permission state of one repo the principal holds a grant path to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RepoPermFacts {
    pub state: RepoState,
    pub perm_state: PermState,
    pub visibility: Visibility,
    /// `ref_read_acl` repos only: the layout (`None`: not derived yet).
    pub acl_mode: Option<AclMode>,
    /// `ref_read_acl` repos only: ref → class.
    pub ref_classes: BTreeMap<String, String>,
    /// Classes present in that same snapshot, indexed once per ACL facts load.
    pub assigned_classes: BTreeSet<String>,
}

/// Everything one principal's view is computed from, read at one epoch.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct PermFacts {
    /// The ACL epoch these facts were read at (same transaction).
    pub epoch: u64,
    pub hosts: BTreeMap<HostId, HostPermFacts>,
    pub links: Vec<LinkFacts>,
    /// `(host, group id)` groups the principal's accounts are in, from
    /// current snapshots only.
    pub groups: BTreeSet<(HostId, String)>,
    pub grants: Vec<GrantFact>,
    pub explicit: Vec<ExplicitFact>,
    /// Every repo a grant or explicit grant above names.
    pub repos: BTreeMap<RepoKey, RepoPermFacts>,
    /// The highest wall-clock time any daemon process on this store has
    /// observed ([`Store::raise_clock_high_water`]; review L1): staleness
    /// is judged at no earlier time, so a clock stepped back cannot make
    /// evidence look younger.
    pub clock_high_water: Option<UnixMillis>,
}

/// An operator-configured link (`link_source = 'operator'`).
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct OperatorLink {
    pub principal: PrincipalId,
    pub host: HostId,
    /// The host's **stable** account id, never a username or email.
    pub account: String,
}

/// What a reconcile changed.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Reconciled {
    pub added: usize,
    pub removed: usize,
    /// The epoch the change was published at (`None`: nothing changed).
    pub epoch: Option<u64>,
    /// Enrolled links a config link superseded this round (principal,
    /// host): their `enrolled_link` rows were deleted (R124 review H1).
    pub superseded: Vec<(String, String)>,
    /// Enrolled rows or links dropped as bad (principal, host if one):
    /// unsound row, unknown or unconfigured host. Alerted, never fatal.
    pub enrolled_bad: Vec<(String, Option<String>)>,
    /// The store's enrollment key id differs from the key given: no
    /// enrolled link was desired.
    pub enrolled_key_mismatch: bool,
}

/// The `explicit_grant.principal_or_group` value of a principal. Prefixed
/// so that a principal id can never collide with a group id.
pub fn explicit_principal_key(p: &PrincipalId) -> String {
    format!("principal:{}", p.0)
}

fn host_kind(caps_json: &str, kind: &str) -> Result<(HostKind, bool)> {
    let caps: HostCaps = serde_json::from_str(caps_json)?;
    let k = HostKind::parse(kind).ok_or_else(|| StoreError::Corrupt(format!("kind {kind:?}")))?;
    if k != caps.kind {
        return Err(StoreError::Corrupt(format!(
            "host kind {kind:?} disagrees with its caps"
        )));
    }
    Ok((k, caps.ref_read_acl))
}

/// R152: the part of [`Store::perm_facts`] that does not depend on the
/// principal: the ACL epoch, the clock high-water mark and every `host`
/// row with its sweep, pass, lossy and undiscovered (R154) columns. [`Store::perm_facts`] and
/// [`Store::perm_probe`] both call it, so readiness runs exactly these
/// reads (review LOW-3): a fault here fails every principal's view.
fn principal_independent(tx: &Connection) -> Result<PermFacts> {
    let epoch: i64 = tx.query_row("SELECT epoch FROM acl_epoch WHERE id = 1", [], |r| r.get(0))?;
    let mut f = PermFacts {
        epoch: epoch as u64,
        clock_high_water: tx
            .query_row(
                "SELECT CAST(value AS INTEGER) FROM store_meta WHERE key = 'clock_high_water'",
                [],
                |r| r.get::<_, i64>(0),
            )
            .optional()?
            .map(UnixMillis),
        ..PermFacts::default()
    };

    // Hosts (host-wide facts).
    {
        let mut st = tx.prepare(&format!(
            "SELECT h.host_id, h.kind, h.caps_json, {LAST_REPO_SWEEP}, {PASS_FINISHED},
                    {PASS_STARTED},
                    EXISTS (SELECT 1 FROM perm_snapshot s
                      JOIN repo r ON r.repo_key = s.subject AND r.host_id = s.host_id
                      WHERE s.host_id = h.host_id AND s.scope_kind = 'repo'
                        AND s.current = 1 AND s.complete = 0
                        AND r.state <> 'gone'),
                    EXISTS (SELECT 1 FROM store_meta m
                      WHERE m.key IN ('undiscovered:' || h.host_id,
                                      'undiscovered_inv:' || h.host_id))
             FROM host h ORDER BY h.host_id"
        ))?;
        let rows = st.query_map([], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, String>(2)?,
                r.get::<_, Option<i64>>(3)?,
                r.get::<_, Option<i64>>(4)?,
                r.get::<_, Option<i64>>(5)?,
                r.get::<_, bool>(6)?,
                r.get::<_, bool>(7)?,
            ))
        })?;
        for row in rows {
            let (id, kind, caps, sweep, pass, pass_start, lossy, undiscovered) = row?;
            let (kind, ref_read_acl) = host_kind(&caps, &kind)?;
            f.hosts.insert(
                HostId::new(id)?,
                HostPermFacts {
                    kind,
                    ref_read_acl,
                    last_repo_sweep: sweep.map(UnixMillis),
                    pass_finished: pass.map(UnixMillis),
                    pass_started: pass_start.map(UnixMillis),
                    lossy,
                    undiscovered,
                },
            );
        }
    }
    Ok(f)
}

impl Store {
    /// R152: the reads every principal's [`Store::perm_facts`] makes
    /// whatever the principal (`principal_independent`, the function
    /// `perm_facts` itself calls). An error here means no uncached view
    /// can be loaded, so the serve role is not ready. The error can name a row: callers
    /// report a bool, never the text.
    pub fn perm_probe(&self) -> Result<()> {
        let tx = self.conn.unchecked_transaction()?;
        principal_independent(&tx)?;
        Ok(())
    }

    /// Open an existing store read-only (the `serve` role, design §2.3):
    /// never migrates, never takes a write lock, and refuses any schema
    /// version other than [`super::CURRENT_VERSION`].
    pub fn open_read_only(path: &Path) -> Result<Self> {
        Self::open_read_only_with_timeout(path, std::time::Duration::from_secs(10))
    }

    /// [`Store::open_read_only`] with another busy timeout (the enrolled
    /// principals' authenticator uses a short one, R124 §1.5).
    pub fn open_read_only_with_timeout(path: &Path, busy: std::time::Duration) -> Result<Self> {
        super::refuse_foreign_wal(path)?;
        let conn = Connection::open_with_flags(
            path,
            OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
        )?;
        conn.busy_timeout(busy)?;
        let found: i64 = conn
            .query_row("SELECT version FROM schema_version WHERE id = 1", [], |r| {
                r.get(0)
            })
            .optional()?
            .unwrap_or(0);
        if found > schema::CURRENT_VERSION {
            return Err(StoreError::NewerSchema {
                found,
                supported: schema::CURRENT_VERSION,
            });
        }
        if found < schema::CURRENT_VERSION {
            return Err(StoreError::OlderSchema {
                found,
                supported: schema::CURRENT_VERSION,
            });
        }
        if super::restore::has_marker(&conn)? {
            return Err(StoreError::RestorePending);
        }
        Ok(Self {
            conn,
            path: path.to_path_buf(),
            reset: None,
        })
    }

    /// Every stored repo key (for the per-generation binding, design
    /// `e2e.md` §4.2, E3), `gone` repos included: their state, not their
    /// absence, makes them invisible.
    pub fn repo_keys(&self) -> Result<Vec<RepoKey>> {
        let mut st = self
            .conn
            .prepare("SELECT repo_key FROM repo ORDER BY repo_key")?;
        let rows = st.query_map([], |r| r.get::<_, String>(0))?;
        let mut out = Vec::new();
        for r in rows {
            out.push(RepoKey::decode(&r?)?);
        }
        Ok(out)
    }

    /// Per configured host, what the operator listener reports about
    /// permission freshness (F2, perm-freshness): the start of the last
    /// successful repo sweep (the same rule as
    /// [`HostPermFacts::last_repo_sweep`]) and the sync role's last
    /// heartbeat for the host ([`Store::sync_heartbeat`]), and the
    /// repo-scope evidence that would be served if fresh enough.
    pub fn perm_freshness(&self) -> Result<BTreeMap<HostId, HostFreshness>> {
        let mut st = self.conn.prepare(&format!(
            "SELECT h.host_id, {LAST_REPO_SWEEP},
                    (SELECT CAST(m.value AS INTEGER) FROM store_meta m
                      WHERE m.key = 'sync_heartbeat:' || h.host_id),
                    {PASS_FINISHED}, {PASS_STARTED}
             FROM host h ORDER BY h.host_id"
        ))?;
        let rows = st.query_map([], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, Option<i64>>(1)?,
                r.get::<_, Option<i64>>(2)?,
                r.get::<_, Option<i64>>(3)?,
                r.get::<_, Option<i64>>(4)?,
            ))
        })?;
        let mut out = BTreeMap::new();
        for row in rows {
            let (id, sweep, beat, pass, pass_start) = row?;
            out.insert(
                HostId::new(id)?,
                HostFreshness {
                    last_repo_sweep: sweep.map(UnixMillis),
                    pass_finished: pass.map(UnixMillis),
                    pass_started: pass_start.map(UnixMillis),
                    sync_heartbeat: beat.map(UnixMillis),
                    repo_evidence: Vec::new(),
                },
            );
        }
        // The servable repos' evidence (review L-b): active or quarantined
        // (both served), permissions ok or suspect, after any reset. Each
        // repo's own snapshot, and (review L-iii) the oldest evidence of a
        // grant derived from stored facts on it (`evidence_as_of`, e.g.
        // GitLab's internal path, Gerrit's cached probes).
        let mut st = self.conn.prepare(
            "SELECT s.host_id, s.subject, s.as_of FROM perm_snapshot s
               JOIN repo r ON r.repo_key = s.subject AND r.host_id = s.host_id
              WHERE s.scope_kind = 'repo' AND s.current = 1
                AND r.state IN ('active', 'quarantined')
                AND r.perm_state IN ('ok', 'suspect')
                AND (r.perm_reset_at IS NULL OR s.as_of > r.perm_reset_at)
             UNION ALL
             SELECT s.host_id, u.repo_key, MIN(MIN(s.as_of, g.evidence_as_of))
               FROM perm_grant g
               JOIN perm_snapshot s ON s.snapshot_id = g.snapshot_id AND s.current = 1
               JOIN acl_unit u ON u.unit_id = g.unit_id
               JOIN repo r ON r.repo_key = u.repo_key AND r.host_id = s.host_id
              WHERE g.evidence_as_of IS NOT NULL
                AND r.state IN ('active', 'quarantined')
                AND r.perm_state IN ('ok', 'suspect')
                AND (r.perm_reset_at IS NULL OR s.as_of > r.perm_reset_at)
              GROUP BY s.host_id, u.repo_key",
        )?;
        let rows = st.query_map([], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, i64>(2)?,
            ))
        })?;
        for row in rows {
            let (id, repo, as_of) = row?;
            if let Some(f) = out.get_mut(&HostId::new(id)?) {
                f.repo_evidence.push((repo, UnixMillis(as_of)));
            }
        }
        for f in out.values_mut() {
            f.repo_evidence.sort_by_key(|(_, t)| *t);
        }
        Ok(out)
    }

    /// Raise the store's clock high-water mark to `t` (never lowers it;
    /// review L1). Callers pass only their own process's observed wall
    /// clock, never a time a host supplied.
    pub fn raise_clock_high_water(&mut self, t: UnixMillis) -> Result<()> {
        self.conn.execute(
            "INSERT INTO store_meta (key, value) VALUES ('clock_high_water', ?1)
             ON CONFLICT(key) DO UPDATE SET value = CAST(MAX(CAST(value AS INTEGER), CAST(excluded.value AS INTEGER)) AS TEXT)",
            params![t.0.to_string()],
        )?;
        Ok(())
    }

    /// Set the clock high-water mark to `t`, lower or higher, returning
    /// the previous mark: the operator's `reset-clock-mark` only (review
    /// M-A), run with the data_dir to itself.
    pub fn reset_clock_high_water(&mut self, t: UnixMillis) -> Result<Option<UnixMillis>> {
        let tx = self.conn.transaction()?;
        let previous = tx
            .query_row(
                "SELECT CAST(value AS INTEGER) FROM store_meta WHERE key = 'clock_high_water'",
                [],
                |r| r.get::<_, i64>(0),
            )
            .optional()?
            .map(UnixMillis);
        tx.execute(
            "INSERT INTO store_meta (key, value) VALUES ('clock_high_water', ?1)
             ON CONFLICT(key) DO UPDATE SET value = excluded.value",
            params![t.0.to_string()],
        )?;
        tx.commit()?;
        Ok(previous)
    }

    /// The store's clock high-water mark ([`Store::raise_clock_high_water`]).
    pub fn clock_high_water(&self) -> Result<Option<UnixMillis>> {
        Ok(self
            .conn
            .query_row(
                "SELECT CAST(value AS INTEGER) FROM store_meta WHERE key = 'clock_high_water'",
                [],
                |r| r.get::<_, i64>(0),
            )
            .optional()?
            .map(UnixMillis))
    }

    /// Record that the sync role's loop for `host` is alive at `now`
    /// (`store_meta`, key `sync_heartbeat:<host>`): a serve process in
    /// another process can tell a dead sync role from a host whose sweeps
    /// fail (F2, perm-freshness). Never read by the permission view.
    pub fn sync_heartbeat(&mut self, host: &HostId, now: UnixMillis) -> Result<()> {
        self.conn.execute(
            "INSERT INTO store_meta (key, value) VALUES (?1, ?2)
             ON CONFLICT(key) DO UPDATE SET value = excluded.value",
            params![
                format!("sync_heartbeat:{}", host.as_str()),
                now.0.to_string()
            ],
        )?;
        Ok(())
    }

    /// R154 (R142 audit MEDIUM-1): record whether `host`'s permission
    /// account lists repositories its inventory cannot (`store_meta`, key
    /// `undiscovered:<host>`, valued with when it was set). Read by
    /// [`Store::perm_facts`] as [`HostPermFacts::undiscovered`]. A change
    /// bumps the ACL epoch (no units), so no cached view keeps the old
    /// answer; writing the same value again is a no-op. Returns whether it
    /// changed.
    pub fn set_undiscovered(&mut self, host: &HostId, on: bool, now: UnixMillis) -> Result<bool> {
        self.set_host_flag(format!("undiscovered:{}", host.as_str()), on, now)
    }

    /// R132: the inventory's own source of [`HostPermFacts::undiscovered`]
    /// (`store_meta`, key `undiscovered_inv:<host>`): set while the latest
    /// inventory attempt left a configured workspace unlisted, cleared by
    /// an attempt that lists every one. [`Store::perm_facts`] ORs it with
    /// [`Store::set_undiscovered`]'s key, so neither source clears the
    /// other. Same epoch rule. Returns whether it changed.
    pub fn set_undiscovered_inventory(
        &mut self,
        host: &HostId,
        on: bool,
        now: UnixMillis,
    ) -> Result<bool> {
        self.set_host_flag(format!("undiscovered_inv:{}", host.as_str()), on, now)
    }

    fn set_host_flag(&mut self, key: String, on: bool, now: UnixMillis) -> Result<bool> {
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let was: bool = tx.query_row(
            "SELECT EXISTS (SELECT 1 FROM store_meta WHERE key = ?1)",
            params![key],
            |r| r.get(0),
        )?;
        if was == on {
            return Ok(false);
        }
        if on {
            tx.execute(
                "INSERT INTO store_meta (key, value) VALUES (?1, ?2)",
                params![key, now.0.to_string()],
            )?;
        } else {
            tx.execute("DELETE FROM store_meta WHERE key = ?1", params![key])?;
        }
        bump_epoch(&tx, Vec::new(), now)?;
        tx.commit()?;
        Ok(true)
    }

    /// R154 review LOW-1: the sync role's memory of `host`'s last finished
    /// permission pass (`store_meta`, key `undiscovered_prev:<host>`): the
    /// discovery hints it saw and the workspaces whose listing has not
    /// answered, so a restart does not reset the two-pass window of
    /// [`Store::set_undiscovered`]. Written by the sync role only; never
    /// read by the permission view and never served.
    pub fn undiscovered_memo(&self, host: &HostId) -> Result<Option<String>> {
        Ok(self
            .conn
            .query_row(
                "SELECT value FROM store_meta WHERE key = ?1",
                params![format!("undiscovered_prev:{}", host.as_str())],
                |r| r.get(0),
            )
            .optional()?)
    }

    /// Replace `host`'s [`Store::undiscovered_memo`]. No epoch bump: the
    /// permission view never reads it.
    pub fn set_undiscovered_memo(&mut self, host: &HostId, memo: &str) -> Result<()> {
        self.conn.execute(
            "INSERT INTO store_meta (key, value) VALUES (?1, ?2)
             ON CONFLICT(key) DO UPDATE SET value = excluded.value",
            params![format!("undiscovered_prev:{}", host.as_str()), memo],
        )?;
        Ok(())
    }

    /// The request budget memo of `host` (F6): `(memo JSON, saved at)`.
    pub fn host_budget(&self, host: &HostId) -> Result<Option<(String, UnixMillis)>> {
        Ok(self
            .conn
            .query_row(
                "SELECT memo_json, updated_at FROM host_budget WHERE host_id = ?1",
                params![host.as_str()],
                |r| Ok((r.get::<_, String>(0)?, UnixMillis(r.get(1)?))),
            )
            .optional()?)
    }

    /// Replace the request budget memo of `host` (F6).
    pub fn set_host_budget(
        &mut self,
        host: &HostId,
        memo_json: &str,
        now: UnixMillis,
    ) -> Result<()> {
        self.conn.execute(
            "INSERT INTO host_budget (host_id, memo_json, updated_at) VALUES (?1, ?2, ?3)
             ON CONFLICT(host_id) DO UPDATE SET memo_json = excluded.memo_json,
                                                updated_at = excluded.updated_at",
            params![host.as_str(), memo_json, now.0],
        )?;
        Ok(())
    }

    /// The stored workspace pins of `host` (R61 follow-up): lower-cased
    /// slug → uuid.
    pub fn workspace_pins(&self, host: &HostId) -> Result<BTreeMap<String, String>> {
        let mut st = self
            .conn
            .prepare("SELECT slug, uuid FROM workspace_pin WHERE host_id = ?1")?;
        let rows = st.query_map(params![host.as_str()], |r| {
            Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
        })?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    /// Whether the stored pin of workspace `slug` of `host` came from the
    /// operator's config (`Some(true)`) or a first use (`Some(false)`).
    pub fn workspace_pin_from_config(&self, host: &HostId, slug: &str) -> Result<Option<bool>> {
        Ok(self
            .conn
            .query_row(
                "SELECT source FROM workspace_pin WHERE host_id = ?1 AND slug = ?2",
                params![host.as_str(), slug.to_ascii_lowercase()],
                |r| r.get::<_, String>(0),
            )
            .optional()?
            .map(|s| s == "config"))
    }

    /// Pin workspace `slug` (lower-cased here) of `host` to `uuid`,
    /// replacing any earlier pin (R61 follow-up). `from_config`: the
    /// operator's `workspace_uuids`, else a first resolution.
    pub fn set_workspace_pin(
        &mut self,
        host: &HostId,
        slug: &str,
        uuid: &str,
        from_config: bool,
        now: UnixMillis,
    ) -> Result<()> {
        self.conn.execute(
            "INSERT INTO workspace_pin (host_id, slug, uuid, source, pinned_at)
             VALUES (?1, ?2, ?3, ?4, ?5)
             ON CONFLICT(host_id, slug) DO UPDATE SET uuid = excluded.uuid,
                                                     source = excluded.source,
                                                     pinned_at = excluded.pinned_at",
            params![
                host.as_str(),
                slug.to_ascii_lowercase(),
                uuid,
                if from_config { "config" } else { "first_use" },
                now.0
            ],
        )?;
        Ok(())
    }

    /// The facts of `p`'s view, read in one transaction with the epoch.
    pub fn perm_facts(&self, p: &PrincipalId) -> Result<PermFacts> {
        let tx = self.conn.unchecked_transaction()?;
        // Everything that does not depend on the principal: one function,
        // shared with `perm_probe` (R152).
        let mut f = principal_independent(&tx)?;

        // The principal's links and own user snapshots.
        {
            let mut st = tx.prepare(
                "SELECT l.host_id, l.account_id, s.as_of, s.complete, l.link_source, l.expires_at
                 FROM account_link l
                 LEFT JOIN perm_snapshot s ON s.host_id = l.host_id AND s.scope_kind = 'user'
                      AND s.subject = l.host_id || ':' || l.account_id AND s.current = 1
                 WHERE l.principal_id = ?1
                   -- One account per principal per host (R134): an IdP link
                   -- never counts beside an operator link on its host, nor
                   -- beside another IdP link there (neither counts then).
                   AND (l.link_source <> 'idp' OR (
                     NOT EXISTS (SELECT 1 FROM account_link o
                                 WHERE o.principal_id = l.principal_id
                                   AND o.host_id = l.host_id
                                   AND o.link_source <> 'idp')
                     AND NOT EXISTS (SELECT 1 FROM account_link o
                                     WHERE o.principal_id = l.principal_id
                                       AND o.host_id = l.host_id
                                       AND o.link_source = 'idp'
                                       AND o.account_id <> l.account_id)))
                 ORDER BY l.host_id, l.account_id",
            )?;
            let rows = st.query_map(params![p.0], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, Option<i64>>(2)?,
                    r.get::<_, Option<bool>>(3)?,
                    r.get::<_, String>(4)?,
                    r.get::<_, Option<i64>>(5)?,
                ))
            })?;
            for row in rows {
                let (h, a, as_of, complete, src, exp) = row?;
                f.links.push(LinkFacts {
                    host: HostId::new(h)?,
                    account: a,
                    user_snapshot: as_of.map(|t| (UnixMillis(t), complete.unwrap_or(false))),
                    source: LinkSource::parse(&src)?,
                    expires_at: exp.map(UnixMillis),
                });
            }
        }

        // Groups of the linked accounts, from current snapshots only.
        {
            let mut st = tx.prepare(
                "SELECT DISTINCT g.group_id FROM group_member g
                 JOIN perm_snapshot s ON s.snapshot_id = g.snapshot_id AND s.current = 1
                 WHERE g.host_id = ?1 AND g.account_id = ?2 ORDER BY g.group_id",
            )?;
            for l in &f.links {
                let rows = st.query_map(params![l.host.as_str(), l.account], |r| {
                    r.get::<_, String>(0)
                })?;
                for g in rows {
                    f.groups.insert((l.host.clone(), g?));
                }
            }
        }

        // Candidate grants: pseudo-subjects, the linked accounts, their groups.
        // A grant counts as of the earlier of its snapshot and the stored
        // evidence it was derived from (review M-C).
        // A grant counts only on a repo of the snapshot's own host (TM-G18,
        // security-gaps §2 item 14): the writer refuses a cross-host unit,
        // and this join keeps a row that bypassed it from granting.
        const GRANTS: &str =
            "SELECT u.repo_key, u.kind, u.ref_patterns_json, g.subject_kind, g.subject_id,
                    MIN(s.as_of, COALESCE(g.evidence_as_of, s.as_of)),
                    EXISTS (SELECT 1 FROM suspension x WHERE x.unit_id = g.unit_id
                              AND x.subject_kind = g.subject_kind AND x.subject_id = g.subject_id)
             FROM perm_grant g
             JOIN perm_snapshot s ON s.snapshot_id = g.snapshot_id AND s.current = 1
             JOIN acl_unit u ON u.unit_id = g.unit_id
             JOIN repo r ON r.repo_key = u.repo_key AND r.host_id = s.host_id";
        let mut seen: BTreeSet<GrantFact> = BTreeSet::new();
        {
            let mut push_rows = |sql: &str, args: &[&dyn rusqlite::ToSql]| -> Result<()> {
                let mut st = tx.prepare_cached(sql)?;
                let rows = st.query_map(args, |r| {
                    Ok((
                        r.get::<_, String>(0)?,
                        r.get::<_, String>(1)?,
                        r.get::<_, Option<String>>(2)?,
                        r.get::<_, String>(3)?,
                        r.get::<_, String>(4)?,
                        r.get::<_, i64>(5)?,
                        r.get::<_, bool>(6)?,
                    ))
                })?;
                for row in rows {
                    let (rk, uk, pat, sk, sid, as_of, suspended) = row?;
                    let subject = Subject::from_parts(&sk, &sid)
                        .ok_or_else(|| StoreError::Corrupt(format!("subject {sk}:{sid}")))?;
                    seen.insert(GrantFact {
                        unit: unit_of(&rk, &uk, pat)?,
                        subject,
                        as_of: UnixMillis(as_of),
                        suspended,
                    });
                }
                Ok(())
            };
            push_rows(&format!("{GRANTS} WHERE g.subject_kind = 'pseudo'"), &[])?;
            let by_subject = format!(
                "{GRANTS} WHERE g.subject_kind = ?1 AND g.subject_id = ?2 AND s.host_id = ?3"
            );
            for l in &f.links {
                push_rows(&by_subject, &[&"account", &l.account, &l.host.as_str()])?;
            }
            for (h, g) in &f.groups {
                push_rows(&by_subject, &[&"group", g, &h.as_str()])?;
            }
        }
        f.grants = seen.into_iter().collect();

        // Explicit grants to the principal.
        {
            let mut st = tx.prepare(
                "SELECT u.repo_key, u.kind, u.ref_patterns_json, e.expires_at
                 FROM explicit_grant e JOIN acl_unit u USING (unit_id)
                 WHERE e.principal_or_group = ?1 ORDER BY e.grant_id",
            )?;
            let rows = st.query_map(params![explicit_principal_key(p)], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, Option<String>>(2)?,
                    r.get::<_, Option<i64>>(3)?,
                ))
            })?;
            for row in rows {
                let (rk, uk, pat, exp) = row?;
                f.explicit.push(ExplicitFact {
                    unit: unit_of(&rk, &uk, pat)?,
                    expires_at: exp.map(UnixMillis),
                });
            }
        }

        // The repos those grants name.
        let keys: BTreeSet<RepoKey> = f
            .grants
            .iter()
            .map(|g| g.unit.repo().clone())
            .chain(f.explicit.iter().map(|e| e.unit.repo().clone()))
            .collect();
        {
            let mut st = tx.prepare(
                "SELECT r.state, r.perm_state, r.visibility, m.mode
                 FROM repo r LEFT JOIN acl_mode m ON m.repo_key = r.repo_key
                 WHERE r.repo_key = ?1",
            )?;
            let mut cls =
                tx.prepare("SELECT ref_name, class_id FROM ref_class WHERE repo_key = ?1")?;
            for k in keys {
                let row = st
                    .query_row(params![k.encode()], |r| {
                        Ok((
                            r.get::<_, String>(0)?,
                            r.get::<_, String>(1)?,
                            r.get::<_, String>(2)?,
                            r.get::<_, Option<String>>(3)?,
                        ))
                    })
                    .optional()?;
                // A grant on a repo the store does not know grants nothing.
                let Some((state, perm, vis, mode)) = row else {
                    continue;
                };
                let ref_read_acl = f.hosts.get(&k.host).is_some_and(|h| h.ref_read_acl);
                let mut ref_classes = BTreeMap::new();
                let mut assigned_classes = BTreeSet::new();
                if ref_read_acl {
                    let rows = cls.query_map(params![k.encode()], |r| {
                        Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
                    })?;
                    for row in rows {
                        let (n, c) = row?;
                        assigned_classes.insert(c.clone());
                        ref_classes.insert(n, c);
                    }
                }
                f.repos.insert(
                    k,
                    RepoPermFacts {
                        state: RepoState::parse(&state)?,
                        perm_state: PermState::parse(&perm)?,
                        visibility: Visibility::parse(&vis)
                            .ok_or_else(|| StoreError::Corrupt(format!("visibility {vis:?}")))?,
                        acl_mode: match mode {
                            None => None,
                            Some(m) => {
                                Some(AclMode::parse(&m).ok_or_else(|| {
                                    StoreError::Corrupt(format!("acl mode {m:?}"))
                                })?)
                            }
                        },
                        ref_classes,
                        assigned_classes,
                    },
                );
            }
        }
        drop(tx);
        Ok(f)
    }

    // ---- writers owned by the daemon -------------------------------------

    /// Make the operator links exactly `desired` (design `e2e.md` §5.2),
    /// with no enrolled link desired: [`Store::reconcile_operator_links_with`]
    /// with [`EnrolledDesire::NONE`].
    pub fn reconcile_operator_links(
        &mut self,
        desired: &[OperatorLink],
        now: UnixMillis,
    ) -> Result<Reconciled> {
        self.reconcile_operator_links_with(desired, &EnrolledDesire::NONE, now)
    }

    /// Make the operator links exactly the config's `desired` plus the
    /// active enrolled links (R124, team-eval §1.4), in one `BEGIN
    /// IMMEDIATE` transaction that bumps the ACL epoch when anything
    /// changed:
    /// 1. the config's links, as given (two claiming one account, or an
    ///    unknown host, fail as before: that is the config's own error);
    /// 2. every enrolled link whose account the config links is
    ///    **superseded**, whatever its principal's state: its
    ///    `enrolled_link` row is deleted with an audit row and an alert,
    ///    never to come back by itself (review H1; slice-1 review M-2);
    ///    then the active enrolled links, read **inside** this transaction
    ///    (so a concurrent `revoke` is never written back);
    /// 3. a bad enrolled row (unsound, key mismatch, unknown or
    ///    unconfigured host) is dropped and alerted, never fatal (M1);
    /// 4. every `account_link` row of an `eval:` principal not in the
    ///    result is deleted, whatever its source (L3).
    ///
    /// Links missing from the result are deleted (a revocation), new ones
    /// inserted, and an account linked to another principal re-pointed.
    /// IdP links are untouched unless the result claims their account, or
    /// links their principal to an account on the same host (R134).
    pub fn reconcile_operator_links_with(
        &mut self,
        desired: &[OperatorLink],
        enrolled: &EnrolledDesire<'_>,
        now: UnixMillis,
    ) -> Result<Reconciled> {
        let want: BTreeMap<(String, String), String> = desired
            .iter()
            .map(|l| {
                (
                    (l.host.as_str().to_string(), l.account.clone()),
                    l.principal.0.clone(),
                )
            })
            .collect();
        if want.len() != desired.len() {
            return Err(StoreError::InvalidUpdate(
                "two operator links claim the same host account".into(),
            ));
        }
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        for (h, _) in want.keys() {
            let known: bool = tx
                .query_row("SELECT 1 FROM host WHERE host_id = ?1", params![h], |_| {
                    Ok(true)
                })
                .optional()?
                .unwrap_or(false);
            if !known {
                return Err(StoreError::UnknownHost(h.clone()));
            }
        }
        let mut out = Reconciled::default();
        let mut merged = want.clone();
        let mut enroll_changed = false;
        // H1 for every enrolled link, whatever its principal's state
        // (review M-2): an account the config links supersedes the
        // enrolled link now, so neither `extend` nor `rotate` brings it
        // back later. Deleting needs no key.
        {
            let claimed: Vec<(String, String, String)> = {
                let mut st = tx.prepare(
                    "SELECT principal_id, host_id, account_id FROM enrolled_link
                     ORDER BY principal_id, host_id",
                )?;
                st.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?
                    .collect::<rusqlite::Result<Vec<_>>>()?
                    .into_iter()
                    .filter(|(_, h, a): &(String, String, String)| {
                        want.contains_key(&(h.clone(), a.clone()))
                    })
                    .collect()
            };
            for (p, h, a) in claimed {
                tx.execute(
                    "DELETE FROM enrolled_link WHERE host_id = ?1 AND account_id = ?2",
                    params![h, a],
                )?;
                enroll::audit(&tx, now, "link_superseded", &p, Some(&h), Some(&a), None)?;
                let detail = serde_json::json!({ "principal": p, "host": h }).to_string();
                enroll::alert_once(&tx, "enrolled_link_superseded", &detail, now.0)?;
                out.superseded.push((p, h));
                enroll_changed = true;
            }
        }
        {
            let e = enroll::desired_enrolled(&tx, enrolled, now)?;
            if e.key_mismatch {
                out.enrolled_key_mismatch = true;
                enroll::alert_once(&tx, "enrollment_key_mismatch", "{}", now.0)?;
            }
            for (p, h) in e.bad {
                let detail = serde_json::json!({ "principal": p, "host": h }).to_string();
                enroll::alert_once(&tx, "enrolled_row_bad", &detail, now.0)?;
                out.enrolled_bad.push((p, h));
            }
            for (p, h, a) in e.links {
                // The pass above removed every link the config claims.
                merged.entry((h, a)).or_insert(p);
            }
        }
        let mut have: BTreeMap<(String, String), (String, String)> = BTreeMap::new();
        {
            let mut st = tx.prepare(
                "SELECT host_id, account_id, principal_id, link_source FROM account_link",
            )?;
            let rows = st.query_map([], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, String>(2)?,
                    r.get::<_, String>(3)?,
                ))
            })?;
            for row in rows {
                let (h, a, p, src) = row?;
                have.insert((h, a), (p, src));
            }
        }
        for ((h, a), (p, src)) in &have {
            let k = (h.clone(), a.clone());
            let stray_eval =
                enroll::has_enrolled_prefix(p) && merged.get(&k).is_none_or(|w| w != p);
            if (src == "operator" && !merged.contains_key(&k)) || stray_eval {
                tx.execute(
                    "DELETE FROM account_link WHERE host_id = ?1 AND account_id = ?2",
                    params![h, a],
                )?;
                out.removed += 1;
            }
        }
        for ((h, a), p) in &merged {
            match have.get(&(h.clone(), a.clone())) {
                Some((hp, src)) if hp == p && src == "operator" => {}
                Some((hp, _)) if enroll::has_enrolled_prefix(hp) => {
                    // Deleted above as a stray `eval:` row.
                    tx.execute(
                        "INSERT INTO account_link (principal_id, host_id, account_id, link_source, linked_at)
                         VALUES (?1, ?2, ?3, 'operator', ?4)",
                        params![p, h, a, now.0],
                    )?;
                    out.added += 1;
                }
                Some(_) => {
                    tx.execute(
                        "UPDATE account_link SET principal_id = ?3, link_source = 'operator', linked_at = ?4,
                                expires_at = NULL
                         WHERE host_id = ?1 AND account_id = ?2",
                        params![h, a, p, now.0],
                    )?;
                    out.removed += 1;
                    out.added += 1;
                }
                None => {
                    tx.execute(
                        "INSERT INTO account_link (principal_id, host_id, account_id, link_source, linked_at)
                         VALUES (?1, ?2, ?3, 'operator', ?4)",
                        params![p, h, a, now.0],
                    )?;
                    out.added += 1;
                }
            }
        }
        // One account per principal per host (R134): an operator link
        // drops the same principal's IdP links on its host.
        out.removed += tx.execute(
            "DELETE FROM account_link WHERE link_source = 'idp' AND EXISTS (
               SELECT 1 FROM account_link o
               WHERE o.principal_id = account_link.principal_id
                 AND o.host_id = account_link.host_id AND o.link_source <> 'idp')",
            [],
        )?;
        if enroll_changed {
            enroll::bump_enroll_epoch(&tx)?;
        }
        if out.added + out.removed > 0 {
            out.epoch = Some(bump_epoch(&tx, Vec::new(), now)?);
        }
        tx.commit()?;
        Ok(out)
    }

    /// Record that `p`'s IdP asserts `account` on `host` (design
    /// `deploy.md` §2.6), in one `BEGIN IMMEDIATE` transaction that bumps
    /// the ACL epoch when anything changed:
    /// - an operator link of the account to another principal wins
    ///   ([`IdpLinkOutcome::ConflictOperator`]);
    /// - an operator link of `p` to another account on the host wins too
    ///   ([`IdpLinkOutcome::OperatorOnHost`]): `p`'s IdP links there go;
    /// - a retired exact mapping is never created or refreshed;
    /// - a live IdP link of the account to another principal is never
    ///   moved ([`IdpLinkOutcome::ConflictIdp`]); an expired one is;
    /// - `p` holds at most one IdP link per host: any other is removed;
    /// - an existing link of `p` is refreshed to `expires_at` only once
    ///   less than half of the new lifetime remains (so token renewals do
    ///   not move the epoch on every request);
    /// - **order** (F5, perm-freshness): `issued` is the token's `iat`. A
    ///   token issued before the newest one applied for `(p, host)`
    ///   changes nothing ([`IdpLinkOutcome::Older`]); one issued at the
    ///   same instant naming another account unlinks `p` on the host
    ///   ([`IdpLinkOutcome::TieConflict`]) until a token issued later
    ///   (never a permanent state: the next refresh clears it). The order
    ///   is kept in the store (`idp_link_order`), so it survives restarts.
    ///   Tokens without `iat` never reach here: the daemon refuses them
    ///   when link claims are configured (review M1).
    pub fn assert_idp_link(
        &mut self,
        p: &PrincipalId,
        host: &HostId,
        account: &str,
        expires_at: UnixMillis,
        issued: UnixMillis,
        now: UnixMillis,
    ) -> Result<IdpLinkOutcome> {
        if account.is_empty() {
            return Err(StoreError::InvalidUpdate("empty account id".into()));
        }
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let h = host.as_str();
        let known = tx
            .query_row("SELECT 1 FROM host WHERE host_id = ?1", params![h], |_| {
                Ok(())
            })
            .optional()?
            .is_some();
        if !known {
            return Err(StoreError::UnknownHost(h.to_string()));
        }
        match link_order(&tx, p, h)? {
            Some((t, _)) if issued.0 < t => {
                tx.commit()?;
                return Ok(IdpLinkOutcome::Older);
            }
            Some((t, acc)) if issued.0 == t && acc.as_deref() != Some(account) => {
                set_link_order(&tx, p, h, t, None)?;
                let n = tx.execute(
                    "DELETE FROM account_link WHERE principal_id = ?1 AND host_id = ?2
                       AND link_source = 'idp'",
                    params![p.0, h],
                )?;
                if n > 0 {
                    bump_epoch(&tx, Vec::new(), now)?;
                }
                tx.commit()?;
                return Ok(IdpLinkOutcome::TieConflict);
            }
            _ => set_link_order(&tx, p, h, issued.0, Some(account))?,
        }
        // p's other IdP links on this host go in every case: the current
        // token asserts this account, not those.
        let mut changed = tx.execute(
            "DELETE FROM account_link WHERE principal_id = ?1 AND host_id = ?2
               AND link_source = 'idp' AND account_id <> ?3",
            params![p.0, h, account],
        )? > 0;
        let row: Option<(String, String, Option<i64>)> = tx
            .query_row(
                "SELECT principal_id, link_source, expires_at FROM account_link
                 WHERE host_id = ?1 AND account_id = ?2",
                params![h, account],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .optional()?;
        let retired: bool = tx.query_row(
            "SELECT EXISTS (SELECT 1 FROM idp_link_retirement
             WHERE principal_id = ?1 AND host_id = ?2 AND account_id = ?3)",
            params![p.0, h, account],
            |r| r.get(0),
        )?;
        // An operator link of p on this host is authoritative (R134): one
        // account per principal per host, never a union.
        let operator_here: bool = tx.query_row(
            "SELECT EXISTS (SELECT 1 FROM account_link
             WHERE principal_id = ?1 AND host_id = ?2 AND link_source <> 'idp')",
            params![p.0, h],
            |r| r.get(0),
        )?;
        let out = match row {
            Some((q, src, _)) if src == "operator" => {
                if q == p.0 {
                    IdpLinkOutcome::OperatorLinked
                } else {
                    IdpLinkOutcome::ConflictOperator
                }
            }
            _ if operator_here => {
                changed |= tx.execute(
                    "DELETE FROM account_link WHERE principal_id = ?1 AND host_id = ?2
                       AND link_source = 'idp'",
                    params![p.0, h],
                )? > 0;
                IdpLinkOutcome::OperatorOnHost
            }
            _ if retired => IdpLinkOutcome::Retired,
            Some((q, _, exp)) if q != p.0 && exp.is_none_or(|e| e > now.0) => {
                IdpLinkOutcome::ConflictIdp
            }
            Some((q, _, old)) if q == p.0 => {
                let old = old.unwrap_or(i64::MIN);
                if expires_at.0 > old && (old - now.0).saturating_mul(2) < expires_at.0 - now.0 {
                    tx.execute(
                        "UPDATE account_link SET expires_at = ?3
                         WHERE host_id = ?1 AND account_id = ?2",
                        params![h, account, expires_at.0],
                    )?;
                    changed = true;
                    IdpLinkOutcome::Refreshed
                } else {
                    IdpLinkOutcome::Unchanged
                }
            }
            other => {
                if other.is_some() {
                    // An expired IdP link of another principal: it lapsed,
                    // so the account is free.
                    tx.execute(
                        "DELETE FROM account_link WHERE host_id = ?1 AND account_id = ?2",
                        params![h, account],
                    )?;
                }
                tx.execute(
                    "INSERT INTO account_link
                       (principal_id, host_id, account_id, link_source, linked_at, expires_at)
                     VALUES (?1, ?2, ?3, 'idp', ?4, ?5)",
                    params![p.0, h, account, now.0, expires_at.0],
                )?;
                changed = true;
                IdpLinkOutcome::Inserted
            }
        };
        if changed {
            bump_epoch(&tx, Vec::new(), now)?;
        }
        tx.commit()?;
        Ok(out)
    }

    /// Remove `p`'s IdP links on `host` (its token no longer asserts an
    /// account there). Operator links are untouched. Returns how many.
    ///
    /// Order (F5, perm-freshness), with `issued` the token's `iat`: a token
    /// issued before the newest one applied removes nothing.
    pub fn remove_idp_links(
        &mut self,
        p: &PrincipalId,
        host: &HostId,
        issued: UnixMillis,
        now: UnixMillis,
    ) -> Result<usize> {
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let h = host.as_str();
        match link_order(&tx, p, h)? {
            Some((t, _)) if issued.0 < t => {
                tx.commit()?;
                return Ok(0);
            }
            _ => set_link_order(&tx, p, h, issued.0, None)?,
        }
        let n = tx.execute(
            "DELETE FROM account_link WHERE principal_id = ?1 AND host_id = ?2
               AND link_source = 'idp'",
            params![p.0, host.as_str()],
        )?;
        if n > 0 {
            bump_epoch(&tx, Vec::new(), now)?;
        }
        tx.commit()?;
        Ok(n)
    }

    /// Permanently retire this exact tuple, including if no current row
    /// exists (e.g. reapplying a retirement after disaster recovery).
    /// Returns whether a live IdP row was removed; explicitly configured
    /// operator links and other principals' links remain independent.
    pub fn retire_idp_link(
        &mut self,
        principal: &PrincipalId,
        host: &HostId,
        account: &str,
    ) -> Result<bool> {
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        tx.execute(
            "INSERT INTO idp_link_retirement (principal_id, host_id, account_id)
             VALUES (?1, ?2, ?3) ON CONFLICT (principal_id, host_id, account_id) DO NOTHING",
            params![principal.0, host.as_str(), account],
        )?;
        let removed = tx.execute(
            "DELETE FROM account_link WHERE principal_id = ?1 AND host_id = ?2
               AND account_id = ?3 AND link_source = 'idp'",
            params![principal.0, host.as_str(), account],
        )? != 0;
        if removed {
            bump_epoch(&tx, Vec::new(), UnixMillis::now())?;
        }
        tx.commit()?;
        Ok(removed)
    }

    /// Delete every IdP link whose `expires_at` has passed (a revocation:
    /// the principal stopped authenticating). Returns how many.
    pub fn expire_idp_links(&mut self, now: UnixMillis) -> Result<usize> {
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let n = tx.execute(
            "DELETE FROM account_link WHERE link_source = 'idp'
               AND (expires_at IS NULL OR expires_at <= ?1)",
            params![now.0],
        )?;
        if n > 0 {
            bump_epoch(&tx, Vec::new(), now)?;
        }
        tx.commit()?;
        Ok(n)
    }

    /// Make the explicit grants written by `granted_by` exactly `desired`
    /// (design `e2e.md` §4.6: plain-git `[[grant]]`s from the config). A
    /// grant missing from it is deleted (a revocation). One transaction;
    /// bumps the ACL epoch with the changed units when anything changed.
    /// Every unit's repo must be known.
    pub fn reconcile_explicit_grants(
        &mut self,
        granted_by: &str,
        desired: &[(PrincipalId, AclUnit)],
        now: UnixMillis,
    ) -> Result<Reconciled> {
        let want: BTreeSet<(String, String)> = desired
            .iter()
            .map(|(p, u)| (explicit_principal_key(p), u.unit_id()))
            .collect();
        let units: BTreeMap<String, AclUnit> = desired
            .iter()
            .map(|(_, u)| (u.unit_id(), u.clone()))
            .collect();
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let mut have: BTreeMap<(String, String), i64> = BTreeMap::new();
        let mut changed: BTreeMap<String, AclUnit> = BTreeMap::new();
        {
            let mut st = tx.prepare(
                "SELECT e.grant_id, e.principal_or_group, u.repo_key, u.kind, u.ref_patterns_json
                 FROM explicit_grant e JOIN acl_unit u USING (unit_id) WHERE e.granted_by = ?1",
            )?;
            let rows = st.query_map(params![granted_by], |r| {
                Ok((
                    r.get::<_, i64>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, String>(2)?,
                    r.get::<_, String>(3)?,
                    r.get::<_, Option<String>>(4)?,
                ))
            })?;
            for row in rows {
                let (id, who, rk, uk, pat) = row?;
                let u = unit_of(&rk, &uk, pat)?;
                let k = (who, u.unit_id());
                if want.contains(&k) && !have.contains_key(&k) {
                    have.insert(k, id);
                } else {
                    tx.execute(
                        "DELETE FROM explicit_grant WHERE grant_id = ?1",
                        params![id],
                    )?;
                    changed.insert(u.unit_id(), u);
                }
            }
        }
        let mut out = Reconciled {
            removed: changed.len(),
            ..Reconciled::default()
        };
        for (who, uid) in &want {
            if have.contains_key(&(who.clone(), uid.clone())) {
                continue;
            }
            let u = &units[uid];
            let rk = u.repo().encode();
            let known: bool = tx
                .query_row(
                    "SELECT 1 FROM repo WHERE repo_key = ?1",
                    params![rk],
                    |_| Ok(true),
                )
                .optional()?
                .unwrap_or(false);
            if !known {
                return Err(StoreError::UnknownRepo(rk));
            }
            let (ukind, pat) = match u {
                AclUnit::Repo { .. } => ("repo", None),
                AclUnit::RepoRefClass { class, .. } => ("ref_class", Some(class.clone())),
            };
            tx.execute(
                "INSERT OR IGNORE INTO acl_unit (unit_id, repo_key, kind, ref_patterns_json) VALUES (?1, ?2, ?3, ?4)",
                params![uid, rk, ukind, pat],
            )?;
            tx.execute(
                "INSERT INTO explicit_grant (principal_or_group, unit_id, granted_by, granted_at)
                 VALUES (?1, ?2, ?3, ?4)",
                params![who, uid, granted_by, now.0],
            )?;
            changed.insert(uid.clone(), u.clone());
            out.added += 1;
        }
        if !changed.is_empty() {
            out.epoch = Some(bump_epoch(&tx, changed.into_values().collect(), now)?);
        }
        tx.commit()?;
        Ok(out)
    }

    /// The accounts linked on `host` that a user round should cover: every
    /// operator link, and every IdP link that has not expired at `now`
    /// (GitLab design GL§7.8). Sorted, without duplicates. An IdP link with
    /// no expiry is not counted (IdP links always carry one; a missing one
    /// is treated as lapsed, as `expire_idp_links` does).
    ///
    /// An enrolled principal's links are operator rows that reconcile keeps
    /// equal to its active enrolled links (R124, `enroll.rs`); they count
    /// only while its row is `active` and unexpired at `now`, so a link
    /// whose principal expired or was revoked is not probed in the window
    /// before the next reconcile deletes its row (R124 B1). The row MAC is
    /// not checked here: a probe grants nothing, and reconcile drops a row
    /// that fails it.
    pub fn linked_accounts(&self, host: &HostId, now: UnixMillis) -> Result<Vec<String>> {
        let mut st = self.conn.prepare(
            "SELECT DISTINCT account_id FROM account_link l
             WHERE host_id = ?1
               AND (link_source = 'operator' OR (expires_at IS NOT NULL AND expires_at > ?2))
               AND (substr(l.principal_id, 1, 5) <> 'eval:'
                    OR EXISTS (SELECT 1 FROM enrolled_principal p
                               WHERE p.principal_id = l.principal_id
                                 AND p.state = 'active' AND p.expires_at > ?2))
             ORDER BY account_id",
        )?;
        let rows = st.query_map(params![host.as_str(), now.0], |r| r.get::<_, String>(0))?;
        let mut out = Vec::new();
        for r in rows {
            out.push(r?);
        }
        Ok(out)
    }

    /// Start a sweep (`kind` is `repo` or `user`); returns its id.
    pub fn begin_sweep(
        &mut self,
        host: &HostId,
        identity: &str,
        kind: &str,
        now: UnixMillis,
    ) -> Result<i64> {
        if !matches!(kind, "repo" | "user") {
            return Err(StoreError::InvalidUpdate(format!("sweep kind {kind:?}")));
        }
        Ok(self.conn.query_row(
            "INSERT INTO sweep (host_id, identity_id, kind, started_at) VALUES (?1, ?2, ?3, ?4) RETURNING sweep_id",
            params![host.as_str(), identity, kind, now.0],
            |r| r.get(0),
        )?)
    }

    /// Finish a sweep that covered `covered` scopes. A finished,
    /// non-suspect repo sweep is the host's permission freshness
    /// ([`HostPermFacts::last_repo_sweep`]). This does not bump the ACL
    /// epoch: a view cached across it reports an older (larger) staleness,
    /// which can only under-grant, until the cache's age bound.
    pub fn finish_sweep(&mut self, sweep_id: i64, covered: u64, now: UnixMillis) -> Result<()> {
        let n = self.conn.execute(
            "UPDATE sweep SET finished_at = ?2, covered = ?3 WHERE sweep_id = ?1 AND finished_at IS NULL",
            params![sweep_id, now.0, covered as i64],
        )?;
        if n == 0 {
            return Err(StoreError::InvalidUpdate(format!(
                "sweep {sweep_id} is unknown or already finished"
            )));
        }
        Ok(())
    }
}

impl Store {
    /// R115 (§3.6, M6, N5): the host's newest **unfinished, non-suspect**
    /// `repo` sweep begun after any restore, as `(sweep id, started_at)`:
    /// the pass a restart may resume. A row of the backup is never returned,
    /// whatever its time (finishing it would count for nothing, and its
    /// committed set would come from the backup).
    pub fn unfinished_repo_sweep(&self, host: &HostId) -> Result<Option<(i64, UnixMillis)>> {
        Ok(self
            .conn
            .query_row(
                concat!(
                    "SELECT w.sweep_id, w.started_at FROM sweep w
                  WHERE w.host_id = ?1 AND w.kind = 'repo'
                    AND w.finished_at IS NULL AND w.suspect = 0
                    AND ",
                    after_restore!(),
                    " ORDER BY w.started_at DESC, w.sweep_id DESC LIMIT 1"
                ),
                params![host.as_str()],
                |r| Ok((r.get::<_, i64>(0)?, UnixMillis(r.get::<_, i64>(1)?))),
            )
            .optional()?)
    }

    /// R115: the repos with a repo-scope snapshot committed under sweep
    /// `sweep_id` (current or since replaced): what a resumed pass has
    /// already read. Only committed snapshots carry a sweep id.
    pub fn repos_in_sweep(&self, sweep_id: i64) -> Result<BTreeSet<RepoKey>> {
        let mut st = self.conn.prepare(
            "SELECT DISTINCT subject FROM perm_snapshot
              WHERE sweep_id = ?1 AND scope_kind = 'repo'",
        )?;
        let rows = st.query_map(params![sweep_id], |r| r.get::<_, String>(0))?;
        let mut out = BTreeSet::new();
        for r in rows {
            out.insert(RepoKey::decode(&r?)?);
        }
        Ok(out)
    }
}

/// The start of a host's last successful repo sweep since any restore
/// (`h` is the host row): finished, not suspect.
const LAST_REPO_SWEEP: &str = concat!(
    "(SELECT MAX(w.started_at) FROM sweep w
      WHERE w.host_id = h.host_id AND w.kind = 'repo'
        AND w.finished_at IS NOT NULL AND w.suspect = 0
        AND ",
    after_restore!(),
    ")"
);

/// The newest finished, non-suspect repo sweep of a host since any
/// restore, by `finished_at` (`h` is the host row): one row, so
/// [`PASS_FINISHED`] and [`PASS_STARTED`] are the same pass's (re-read N1,
/// review LOW-4). Ties go to the newer row.
macro_rules! last_pass {
    ($col:literal) => {
        concat!(
            "(SELECT w.",
            $col,
            " FROM sweep w
      WHERE w.host_id = h.host_id AND w.kind = 'repo'
        AND w.finished_at IS NOT NULL AND w.suspect = 0
        AND ",
            after_restore!(),
            " ORDER BY w.finished_at DESC, w.sweep_id DESC LIMIT 1)"
        )
    };
}

/// R115 (§3.6, review HIGH-1): when a host's newest finished, non-suspect
/// repo sweep since any restore finished (`h` is the host row).
const PASS_FINISHED: &str = last_pass!("finished_at");

/// The start of the pass [`PASS_FINISHED`] reports: the same row.
const PASS_STARTED: &str = last_pass!("started_at");

/// One host's permission freshness ([`Store::perm_freshness`]).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct HostFreshness {
    pub last_repo_sweep: Option<UnixMillis>,
    /// R115 step (f): [`HostPermFacts::pass_finished`]. With
    /// `pass_started` (the same row's start) it gives the last pass's
    /// duration, the D of the design's §4 bound, at a restart.
    pub pass_finished: Option<UnixMillis>,
    /// [`HostPermFacts::pass_started`].
    pub pass_started: Option<UnixMillis>,
    pub sync_heartbeat: Option<UnixMillis>,
    /// Per servable repo of the host (active or quarantined, permissions
    /// ok or suspect, after any reset), oldest first, as `(repo key,
    /// time)`: its current repo snapshot's `as_of`, and the oldest
    /// evidence of a derived grant on it (review M4, L-b, L-iii). A sweep
    /// can finish while its evidence stays frozen (ADO dates snapshots by
    /// a cached listing), so loop completion alone does not show it; the
    /// caller splits it at its own `max_staleness` into evidence still
    /// honoured and evidence aged out. A repo can appear twice.
    pub repo_evidence: Vec<(String, UnixMillis)>,
}

/// The newest applied token for `(p, host)`: `(iat ms, account named)`.
fn link_order(
    tx: &rusqlite::Transaction<'_>,
    p: &PrincipalId,
    host: &str,
) -> Result<Option<(i64, Option<String>)>> {
    Ok(tx
        .query_row(
            "SELECT issued_at, account_id FROM idp_link_order WHERE principal_id = ?1 AND host_id = ?2",
            params![p.0, host],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()?)
}

fn set_link_order(
    tx: &rusqlite::Transaction<'_>,
    p: &PrincipalId,
    host: &str,
    issued: i64,
    account: Option<&str>,
) -> Result<()> {
    tx.execute(
        "INSERT INTO idp_link_order (principal_id, host_id, issued_at, account_id) VALUES (?1, ?2, ?3, ?4)
         ON CONFLICT(principal_id, host_id) DO UPDATE SET issued_at = excluded.issued_at, account_id = excluded.account_id",
        params![p.0, host, issued, account],
    )?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::caps::HostCaps;
    use crate::guard::{Assessment, GuardConfig, GuardMode, SweepObservation, assess};
    use crate::model::{
        Grant, Granularity, HostAccount, HostRepoId, IdentityId, PermSnapshot, RepoMeta,
        SnapshotScope,
    };
    use crate::store::{HostRecord, default_path};

    fn ok() -> Assessment {
        assess(
            &GuardConfig::default(),
            &SweepObservation {
                covered: 10,
                ..Default::default()
            },
        )
    }
    fn hid(h: &str) -> HostId {
        HostId::new(h).unwrap()
    }
    fn key(h: &str, n: &str) -> RepoKey {
        RepoKey::new(hid(h), HostRepoId::new(n).unwrap())
    }
    fn p(s: &str) -> PrincipalId {
        PrincipalId(s.into())
    }
    fn unit(h: &str, n: &str) -> AclUnit {
        AclUnit::Repo { repo: key(h, n) }
    }
    fn open(dir: &Path) -> Store {
        let mut s = Store::open(&default_path(dir)).unwrap();
        for (h, k) in [
            ("ga", HostKind::Gitea),
            ("ge", HostKind::Gerrit),
            ("pg", HostKind::PlainGit),
        ] {
            s.upsert_host(
                &HostRecord {
                    id: hid(h),
                    base_url: "https://git.example.test".into(),
                    caps: HostCaps::defaults(k),
                    guard_mode: GuardMode::FailClosed,
                },
                UnixMillis(1),
            )
            .unwrap();
        }
        s
    }
    fn add_repo(s: &mut Store, h: &str, n: &str, vis: Visibility) {
        s.upsert_repo(
            &RepoMeta {
                key: key(h, n),
                repo_id: format!("{h}/{n}"),
                clone_url: format!("https://git.example.test/{n}.git"),
                default_branch: Some("refs/heads/main".into()),
                visibility: vis,
                archived: false,
                disabled: false,
                fork_of: None,
                repository_access_private: false,
                guest_audience: Default::default(),
                etag: None,
                updated_at: None,
            },
            UnixMillis(2),
        )
        .unwrap();
    }
    fn repo_snap(h: &str, n: &str, as_of: i64, grants: Vec<(Subject, AclUnit)>) -> PermSnapshot {
        PermSnapshot {
            scope: SnapshotScope::Repo { repo: key(h, n) },
            as_of: UnixMillis(as_of),
            granularity: Granularity::Repo,
            grants: grants
                .into_iter()
                .map(|(subject, unit)| Grant {
                    subject,
                    unit,
                    level: None,
                    evidence_as_of: None,
                })
                .collect(),
            visibility: None,
            complete: true,
            lossy: vec![],
            identity: IdentityId("sync".into()),
        }
    }
    fn link(pr: &str, h: &str, a: &str) -> OperatorLink {
        OperatorLink {
            principal: p(pr),
            host: hid(h),
            account: a.into(),
        }
    }

    #[test]
    fn operator_links_reconcile_exactly_and_bump_the_epoch() {
        let dir = tempfile::tempdir().unwrap();
        let mut s = open(dir.path());
        let e0 = s.acl_epoch().unwrap();
        let r = s
            .reconcile_operator_links(
                &[link("alice", "ga", "7"), link("bob", "ga", "8")],
                UnixMillis(5),
            )
            .unwrap();
        assert_eq!((r.added, r.removed), (2, 0));
        assert_eq!(r.epoch, Some(e0 + 1));
        // Idempotent: no change, no epoch.
        let r = s
            .reconcile_operator_links(
                &[link("bob", "ga", "8"), link("alice", "ga", "7")],
                UnixMillis(6),
            )
            .unwrap();
        assert_eq!(r, Reconciled::default());
        assert_eq!(s.acl_epoch().unwrap(), e0 + 1);
        // Removal is a revocation, published at once.
        let r = s
            .reconcile_operator_links(&[link("alice", "ga", "7")], UnixMillis(7))
            .unwrap();
        assert_eq!((r.added, r.removed), (0, 1));
        assert_eq!(r.epoch, Some(e0 + 2));
        assert!(s.perm_facts(&p("bob")).unwrap().links.is_empty());
        // Re-pointing an account moves it.
        let r = s
            .reconcile_operator_links(&[link("carol", "ga", "7")], UnixMillis(8))
            .unwrap();
        assert!(r.epoch.is_some());
        assert!(s.perm_facts(&p("alice")).unwrap().links.is_empty());
        assert_eq!(s.perm_facts(&p("carol")).unwrap().links.len(), 1);
        // Two principals on one account, and unknown hosts, are refused.
        assert!(matches!(
            s.reconcile_operator_links(
                &[link("a", "ga", "1"), link("b", "ga", "1")],
                UnixMillis(9)
            ),
            Err(StoreError::InvalidUpdate(_))
        ));
        assert!(matches!(
            s.reconcile_operator_links(&[link("a", "nope", "1")], UnixMillis(9)),
            Err(StoreError::UnknownHost(_))
        ));
        assert_eq!(s.perm_facts(&p("carol")).unwrap().links.len(), 1);
    }

    /// Design `deploy.md` §2.6: IdP links, their conflicts, refresh and
    /// expiry, each change behind an epoch bump.
    #[test]
    fn idp_links_conflicts_refresh_and_expiry() {
        let dir = tempfile::tempdir().unwrap();
        let mut s = open(dir.path());
        let ga = hid("ga");
        let day = 86_400_000;
        let e = |s: &Store| s.acl_epoch().unwrap();
        let links = |s: &Store, who: &str| s.perm_facts(&p(who)).unwrap().links;

        // A new link, read back with its source and expiry.
        let e0 = e(&s);
        let o = s
            .assert_idp_link(
                &p("oidc:a"),
                &ga,
                "7",
                UnixMillis(day),
                UnixMillis(1001),
                UnixMillis(10),
            )
            .unwrap();
        assert_eq!(o, IdpLinkOutcome::Inserted);
        assert_eq!(e(&s), e0 + 1);
        let l = links(&s, "oidc:a");
        assert_eq!(
            (l[0].account.as_str(), l[0].source, l[0].expires_at),
            ("7", LinkSource::Idp, Some(UnixMillis(day)))
        );
        // A token renewal early in the link's life changes nothing.
        let o = s
            .assert_idp_link(
                &p("oidc:a"),
                &ga,
                "7",
                UnixMillis(day + 1000),
                UnixMillis(1002),
                UnixMillis(20),
            )
            .unwrap();
        assert_eq!((o, e(&s)), (IdpLinkOutcome::Unchanged, e0 + 1));
        // In the second half of its life it is refreshed.
        let o = s
            .assert_idp_link(
                &p("oidc:a"),
                &ga,
                "7",
                UnixMillis(2 * day),
                UnixMillis(1003),
                UnixMillis(day * 3 / 4),
            )
            .unwrap();
        assert_eq!((o, e(&s)), (IdpLinkOutcome::Refreshed, e0 + 2));
        // Another principal asserting the same live account is refused.
        let o = s
            .assert_idp_link(
                &p("oidc:b"),
                &ga,
                "7",
                UnixMillis(2 * day),
                UnixMillis(1004),
                UnixMillis(day),
            )
            .unwrap();
        assert_eq!(o, IdpLinkOutcome::ConflictIdp);
        assert!(links(&s, "oidc:b").is_empty());
        assert_eq!(links(&s, "oidc:a").len(), 1);
        // An operator link elsewhere wins over an IdP assertion.
        s.reconcile_operator_links(&[link("oidc:op", "ga", "8")], UnixMillis(day))
            .unwrap();
        let o = s
            .assert_idp_link(
                &p("oidc:a"),
                &ga,
                "8",
                UnixMillis(2 * day),
                UnixMillis(1005),
                UnixMillis(day),
            )
            .unwrap();
        assert_eq!(o, IdpLinkOutcome::ConflictOperator);
        // ... and a's old link on the host went: the token asserts 8 now.
        assert!(links(&s, "oidc:a").is_empty());
        // The operator link re-points an IdP-linked account (operator wins).
        s.assert_idp_link(
            &p("oidc:a"),
            &ga,
            "7",
            UnixMillis(2 * day),
            UnixMillis(1006),
            UnixMillis(day),
        )
        .unwrap();
        s.reconcile_operator_links(
            &[link("oidc:op", "ga", "8"), link("oidc:op", "ga", "7")],
            UnixMillis(day),
        )
        .unwrap();
        assert!(links(&s, "oidc:a").is_empty());
        let op = links(&s, "oidc:op");
        assert!(
            op.iter()
                .all(|l| l.source == LinkSource::Operator && l.expires_at.is_none())
        );
        // The same principal asserting its operator-linked account.
        let o = s
            .assert_idp_link(
                &p("oidc:op"),
                &ga,
                "7",
                UnixMillis(2 * day),
                UnixMillis(1007),
                UnixMillis(day),
            )
            .unwrap();
        assert_eq!(o, IdpLinkOutcome::OperatorLinked);
        // Removal, then expiry; each bumps the epoch, operator links stay.
        s.assert_idp_link(
            &p("oidc:c"),
            &ga,
            "9",
            UnixMillis(2 * day),
            UnixMillis(1008),
            UnixMillis(day),
        )
        .unwrap();
        s.assert_idp_link(
            &p("oidc:d"),
            &ga,
            "10",
            UnixMillis(3 * day),
            UnixMillis(1009),
            UnixMillis(day),
        )
        .unwrap();
        let e1 = e(&s);
        assert_eq!(
            s.remove_idp_links(&p("oidc:c"), &ga, UnixMillis(1010), UnixMillis(day))
                .unwrap(),
            1
        );
        assert_eq!(e(&s), e1 + 1);
        assert_eq!(
            s.remove_idp_links(&p("oidc:op"), &ga, UnixMillis(1011), UnixMillis(day))
                .unwrap(),
            0
        );
        assert_eq!(e(&s), e1 + 1);
        assert_eq!(s.expire_idp_links(UnixMillis(2 * day)).unwrap(), 0);
        assert_eq!(s.expire_idp_links(UnixMillis(3 * day)).unwrap(), 1);
        assert_eq!(e(&s), e1 + 2);
        assert!(links(&s, "oidc:d").is_empty());
        assert_eq!(links(&s, "oidc:op").len(), 2);
        // An expired IdP link of another principal frees the account.
        s.assert_idp_link(
            &p("oidc:e"),
            &ga,
            "11",
            UnixMillis(4 * day),
            UnixMillis(1012),
            UnixMillis(3 * day),
        )
        .unwrap();
        let o = s
            .assert_idp_link(
                &p("oidc:f"),
                &ga,
                "11",
                UnixMillis(6 * day),
                UnixMillis(1013),
                UnixMillis(5 * day),
            )
            .unwrap();
        assert_eq!(o, IdpLinkOutcome::Inserted);
        assert!(links(&s, "oidc:e").is_empty());
        // Unknown hosts and empty accounts are refused.
        assert!(matches!(
            s.assert_idp_link(
                &p("x"),
                &hid("nope"),
                "1",
                UnixMillis(1),
                UnixMillis(1014),
                UnixMillis(0)
            ),
            Err(StoreError::UnknownHost(_))
        ));
        assert!(
            s.assert_idp_link(
                &p("x"),
                &ga,
                "",
                UnixMillis(1),
                UnixMillis(1015),
                UnixMillis(0)
            )
            .is_err()
        );
    }

    /// An N−1 (V5) store with an operator link migrates to V6 with the link
    /// intact (`expires_at` NULL) and readable read-only.
    #[test]
    fn v5_store_migrates_to_v6() {
        let dir = tempfile::tempdir().unwrap();
        let path = default_path(dir.path());
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        {
            let c = Connection::open(&path).unwrap();
            c.execute_batch(
                "CREATE TABLE schema_version (id INTEGER PRIMARY KEY CHECK (id = 1), version INTEGER NOT NULL)",
            )
            .unwrap();
            for m in &schema::MIGRATIONS[..5] {
                c.execute_batch(m).unwrap();
            }
            c.execute("INSERT INTO schema_version (id, version) VALUES (1, 5)", [])
                .unwrap();
            c.execute(
                "INSERT INTO host (host_id, kind, base_url, caps_json) VALUES ('ga', 'gitea', 'x', ?1)",
                params![serde_json::to_string(&HostCaps::defaults(HostKind::Gitea)).unwrap()],
            )
            .unwrap();
            c.execute(
                "INSERT INTO account_link (principal_id, host_id, account_id, link_source, linked_at)
                 VALUES ('alice', 'ga', '7', 'operator', 1)",
                [],
            )
            .unwrap();
        }
        let s = Store::open(&path).unwrap();
        assert_eq!(s.schema_version().unwrap(), schema::CURRENT_VERSION);
        drop(s);
        let ro = Store::open_read_only(&path).unwrap();
        let l = ro.perm_facts(&p("alice")).unwrap().links;
        assert_eq!(
            (l.len(), l[0].source, l[0].expires_at),
            (1, LinkSource::Operator, None)
        );
    }

    #[test]
    fn retired_idp_tuple_refuses_a_queued_token_from_a_faster_verifier() {
        let dir = tempfile::tempdir().unwrap();
        let mut operator = open(dir.path());
        let mut writer = Store::open(&default_path(dir.path())).unwrap();
        let old = p("oidc:old");
        let host = hid("ga");
        let now = UnixMillis::now();
        let expires = now.saturating_add(std::time::Duration::from_secs(3600));
        let queued = now.saturating_add(std::time::Duration::from_secs(180));
        operator
            .assert_idp_link(&old, &host, "7", expires, now, now)
            .unwrap();
        operator.retire_idp_link(&old, &host, "7").unwrap();
        // A separate serve process verified this token with a 3-minute
        // clock difference before the operator acted. Its writer runs later.
        writer
            .assert_idp_link(&old, &host, "7", expires, queued, queued)
            .unwrap();
        assert!(
            writer.perm_facts(&old).unwrap().links.is_empty(),
            "a queued token reclaimed the retired account"
        );
    }

    #[test]
    fn operator_idp_removal_serializes_with_an_already_accepted_token() {
        let dir = tempfile::tempdir().unwrap();
        let mut operator = open(dir.path());
        let mut writer = Store::open(&default_path(dir.path())).unwrap();
        let old = p("oidc:old");
        let host = hid("ga");
        let now = UnixMillis::now();
        let expiry = UnixMillis(now.0 + 86_400_000);
        operator
            .assert_idp_link(&old, &host, "7", expiry, now, now)
            .unwrap();
        let epoch = operator.acl_epoch().unwrap();
        let start = std::sync::Barrier::new(2);
        std::thread::scope(|scope| {
            let worker = scope.spawn(|| {
                start.wait();
                writer
                    .assert_idp_link(&old, &host, "7", expiry, UnixMillis(now.0 + 25_000), now)
                    .unwrap()
            });
            start.wait();
            assert!(operator.retire_idp_link(&old, &host, "7").unwrap());
            assert!(matches!(
                worker.join().unwrap(),
                IdpLinkOutcome::Unchanged | IdpLinkOutcome::Retired
            ));
        });
        assert_eq!(operator.acl_epoch().unwrap(), epoch + 1);
        assert!(operator.perm_facts(&old).unwrap().links.is_empty());
    }

    #[test]
    fn operator_idp_removal_cuts_grants_preserves_denials_and_fences_queued_tokens() {
        let dir = tempfile::tempdir().unwrap();
        let mut s = open(dir.path());
        let old = p("oidc:old");
        let host = hid("ga");
        let now = UnixMillis::now();
        // A token ahead of the local clock was already applied. Retiring
        // this mapping preserves per-host token ordering for other claims.
        let issued = UnixMillis(now.0 + 120_000);
        let expiry = UnixMillis(issued.0 + 86_400_000);
        let subject = Subject::Account("7".into());
        for n in ["allowed", "denied"] {
            add_repo(&mut s, "ga", n, Visibility::Private);
            s.commit_perm_snapshot(
                &repo_snap("ga", n, now.0, vec![(subject.clone(), unit("ga", n))]),
                &ok(),
                None,
                now,
            )
            .unwrap();
        }
        let owner = SnapshotScope::User {
            account: HostAccount {
                host: host.clone(),
                account: "7".into(),
            },
        };
        s.suspend_grant(
            &owner,
            &key("ga", "denied"),
            &subject,
            "user_listing",
            now,
            now,
        )
        .unwrap();
        // old's operator link is on another host: an operator link on `ga`
        // would refuse old's claims there (one account per principal per
        // host, R134).
        s.reconcile_operator_links(&[link("oidc:old", "ge", "9")], now)
            .unwrap();
        for (pr, h, acc) in [(&old, "ga", "7"), (&p("other"), "ga", "8")] {
            s.assert_idp_link(pr, &hid(h), acc, expiry, issued, now)
                .unwrap();
        }
        let before = s.perm_facts(&old).unwrap();
        assert_eq!(before.grants.len(), 2);
        // Retirement never touches an operator link: old's operator link
        // to 9 on `ge` survives a retirement of that exact mapping.
        assert!(!s.retire_idp_link(&old, &hid("ge"), "9").unwrap());
        assert!(
            s.perm_facts(&old)
                .unwrap()
                .links
                .iter()
                .any(|l| l.host == hid("ge")
                    && l.source == LinkSource::Operator
                    && l.account == "9")
        );
        assert!(s.retire_idp_link(&old, &host, "7").unwrap());
        drop(s);
        let mut s = Store::open(&default_path(dir.path())).unwrap();
        assert_eq!(
            s.assert_idp_link(&old, &host, "7", expiry, issued, now)
                .unwrap(),
            IdpLinkOutcome::Retired
        );
        let after = s.perm_facts(&old).unwrap();
        assert_eq!(after.epoch, before.epoch + 1);
        assert!(after.grants.is_empty());
        assert_eq!(after.links.len(), 1);
        assert_eq!(s.perm_facts(&p("other")).unwrap().links.len(), 1);
        // The decision is not a host-wide time fence. Another account
        // remains governed by real token order, including across restart.
        let later = UnixMillis(issued.0 + 1);
        assert_eq!(
            s.assert_idp_link(&old, &host, "11", expiry, later, now)
                .unwrap(),
            IdpLinkOutcome::Inserted
        );
        assert_eq!(
            s.assert_idp_link(&old, &host, "7", expiry, issued, now)
                .unwrap(),
            IdpLinkOutcome::Older
        );
        assert!(
            s.perm_facts(&old)
                .unwrap()
                .links
                .iter()
                .any(|l| l.account == "11")
        );
        let replacement = p("oidc:new");
        assert_eq!(
            s.assert_idp_link(&replacement, &host, "7", expiry, now, now)
                .unwrap(),
            IdpLinkOutcome::Inserted
        );
        let grants = s.perm_facts(&replacement).unwrap().grants;
        assert!(
            grants
                .iter()
                .any(|g| g.unit == unit("ga", "allowed") && !g.suspended)
        );
        assert!(
            grants
                .iter()
                .any(|g| g.unit == unit("ga", "denied") && g.suspended)
        );
    }

    #[test]
    fn explicit_grants_reconcile_exactly_and_bump_the_epoch() {
        let dir = tempfile::tempdir().unwrap();
        let mut s = open(dir.path());
        add_repo(&mut s, "pg", "r1", Visibility::Private);
        add_repo(&mut s, "pg", "r2", Visibility::Private);
        let e0 = s.acl_epoch().unwrap();
        let want = vec![(p("alice"), unit("pg", "r1")), (p("bob"), unit("pg", "r2"))];
        let r = s
            .reconcile_explicit_grants("config", &want, UnixMillis(5))
            .unwrap();
        assert_eq!((r.added, r.removed, r.epoch), (2, 0, Some(e0 + 1)));
        assert_eq!(
            s.reconcile_explicit_grants("config", &want, UnixMillis(6))
                .unwrap(),
            Reconciled::default()
        );
        let f = s.perm_facts(&p("alice")).unwrap();
        assert_eq!(f.explicit.len(), 1);
        assert_eq!(f.explicit[0].unit, unit("pg", "r1"));
        assert!(f.repos.contains_key(&key("pg", "r1")));
        assert!(
            !f.repos.contains_key(&key("pg", "r2")),
            "bob's repo is not in alice's facts"
        );
        let r = s
            .reconcile_explicit_grants("config", &want[1..], UnixMillis(7))
            .unwrap();
        assert_eq!((r.added, r.removed, r.epoch), (0, 1, Some(e0 + 2)));
        assert!(s.perm_facts(&p("alice")).unwrap().explicit.is_empty());
        assert!(matches!(
            s.reconcile_explicit_grants("config", &[(p("a"), unit("pg", "nope"))], UnixMillis(8)),
            Err(StoreError::UnknownRepo(_))
        ));
    }

    #[test]
    fn facts_hold_only_the_principals_own_grant_paths() {
        let dir = tempfile::tempdir().unwrap();
        let mut s = open(dir.path());
        for n in ["mine", "group", "other", "public"] {
            add_repo(&mut s, "ga", n, Visibility::Private);
        }
        s.reconcile_operator_links(
            &[link("alice", "ga", "7"), link("bob", "ga", "8")],
            UnixMillis(3),
        )
        .unwrap();
        let acct = |a: &str| Subject::Account(a.into());
        for (n, subj) in [
            ("mine", acct("7")),
            ("group", Subject::Group("devs".into())),
            ("other", acct("8")),
            ("public", Subject::Anonymous),
        ] {
            s.commit_perm_snapshot(
                &repo_snap("ga", n, 10, vec![(subj, unit("ga", n))]),
                &ok(),
                None,
                UnixMillis(10),
            )
            .unwrap();
        }
        // alice is in `devs` through the current snapshot of `group`.
        let sid = s
            .current_snapshot(&SnapshotScope::Repo {
                repo: key("ga", "group"),
            })
            .unwrap()
            .unwrap()
            .snapshot_id;
        s.conn
            .execute(
                "INSERT INTO group_member (host_id, group_id, account_id, snapshot_id) VALUES ('ga', 'devs', '7', ?1)",
                params![sid],
            )
            .unwrap();
        // A non-current membership counts for nothing.
        s.conn
            .execute("INSERT INTO group_member (host_id, group_id, account_id, snapshot_id) VALUES ('ga', 'old', '7', NULL)", [])
            .unwrap();
        let f = s.perm_facts(&p("alice")).unwrap();
        assert_eq!(f.epoch, s.acl_epoch().unwrap());
        let units: BTreeSet<_> = f.grants.iter().map(|g| g.unit.clone()).collect();
        assert_eq!(
            units,
            [
                unit("ga", "mine"),
                unit("ga", "group"),
                unit("ga", "public")
            ]
            .into_iter()
            .collect()
        );
        assert_eq!(
            f.groups,
            [(hid("ga"), "devs".to_string())].into_iter().collect()
        );
        assert!(!f.repos.contains_key(&key("ga", "other")));
        assert_eq!(f.repos[&key("ga", "mine")].perm_state, PermState::Ok);
        // An unlinked principal gets only pseudo-subject grants.
        let f = s.perm_facts(&p("nobody")).unwrap();
        assert!(f.links.is_empty());
        assert_eq!(f.grants.len(), 1);
        assert_eq!(f.grants[0].subject, Subject::Anonymous);
        // Hosts are host-wide facts.
        assert_eq!(f.hosts.len(), 3);
        assert!(f.hosts[&hid("ge")].ref_read_acl);
        assert!(f.hosts.values().all(|h| h.last_repo_sweep.is_none()));
    }

    #[test]
    fn suspension_is_per_grant_subject() {
        let dir = tempfile::tempdir().unwrap();
        let mut s = open(dir.path());
        add_repo(&mut s, "ga", "r", Visibility::Private);
        s.reconcile_operator_links(&[link("alice", "ga", "7")], UnixMillis(3))
            .unwrap();
        s.commit_perm_snapshot(
            &repo_snap(
                "ga",
                "r",
                10,
                vec![(Subject::Account("7".into()), unit("ga", "r"))],
            ),
            &ok(),
            None,
            UnixMillis(10),
        )
        .unwrap();
        s.conn
            .execute(
                "INSERT INTO suspension (unit_id, subject_kind, subject_id, reason, since) VALUES (?1, 'account', '7', 't', 11)",
                params![unit("ga", "r").unit_id()],
            )
            .unwrap();
        let f = s.perm_facts(&p("alice")).unwrap();
        assert_eq!(f.grants.len(), 1);
        assert!(f.grants[0].suspended);
    }

    /// R115 re-read N1 (review LOW-4): a pass's length is read from one
    /// row, the newest finished, never paired from two rows' maxima. Row A
    /// starts at 10 and finishes at 100; row B starts later (20) but
    /// finishes first (30). The newest finished pass is A, 10 to 100; the
    /// two maxima would give 20 to 100, a shorter pass (fail open toward
    /// quiet). The host's newest start (`last_repo_sweep`) is unchanged.
    #[test]
    fn a_pass_length_comes_from_one_row() {
        let dir = tempfile::tempdir().unwrap();
        let mut s = open(dir.path());
        add_repo(&mut s, "ge", "r", Visibility::Private);
        let a = s
            .begin_sweep(&hid("ge"), "sync", "repo", UnixMillis(10))
            .unwrap();
        let b = s
            .begin_sweep(&hid("ge"), "sync", "repo", UnixMillis(20))
            .unwrap();
        s.finish_sweep(b, 1, UnixMillis(30)).unwrap();
        s.finish_sweep(a, 1, UnixMillis(100)).unwrap();
        let h = s.perm_facts(&p("alice")).unwrap().hosts[&hid("ge")].clone();
        assert_eq!(
            (h.last_repo_sweep, h.pass_started, h.pass_finished),
            (
                Some(UnixMillis(20)),
                Some(UnixMillis(10)),
                Some(UnixMillis(100))
            ),
            "perm_facts"
        );
        let f = s.perm_freshness().unwrap()[&hid("ge")].clone();
        assert_eq!(
            (f.last_repo_sweep, f.pass_started, f.pass_finished),
            (
                Some(UnixMillis(20)),
                Some(UnixMillis(10)),
                Some(UnixMillis(100))
            ),
            "perm_freshness"
        );
    }

    /// R154: the undiscovered flag is host-wide (every principal's facts,
    /// linked or not), per host, bumps the epoch only when it changes, and
    /// clears.
    #[test]
    fn the_undiscovered_flag_is_host_wide_and_bumps_the_epoch_on_change() {
        let dir = tempfile::tempdir().unwrap();
        let mut s = open(dir.path());
        add_repo(&mut s, "ge", "r", Visibility::Private);
        s.reconcile_operator_links(&[link("alice", "ge", "1000")], UnixMillis(3))
            .unwrap();
        let flag = |s: &Store, who: &str, h: &str| {
            s.perm_facts(&p(who)).unwrap().hosts[&hid(h)].undiscovered
        };
        assert!(!flag(&s, "alice", "ge"));
        let e0 = s.perm_facts(&p("alice")).unwrap().epoch;
        assert!(s.set_undiscovered(&hid("ge"), true, UnixMillis(5)).unwrap());
        let e1 = s.perm_facts(&p("alice")).unwrap().epoch;
        assert!(e1 > e0, "a change bumps the epoch");
        assert!(flag(&s, "alice", "ge") && flag(&s, "nobody", "ge"));
        assert!(!flag(&s, "alice", "ga"));
        assert!(!s.set_undiscovered(&hid("ge"), true, UnixMillis(6)).unwrap());
        assert_eq!(
            s.perm_facts(&p("alice")).unwrap().epoch,
            e1,
            "no change, no bump"
        );
        assert!(
            s.set_undiscovered(&hid("ge"), false, UnixMillis(7))
                .unwrap()
        );
        assert!(!flag(&s, "alice", "ge") && !flag(&s, "nobody", "ge"));
        assert!(s.perm_facts(&p("alice")).unwrap().epoch > e1);
    }

    /// R132: the inventory's source of the flag is its own key, ORed with
    /// R154's: either one sets the host-wide bit, neither clears the
    /// other, and each bumps the epoch only when it changes.
    #[test]
    fn the_inventory_source_is_ored_into_the_undiscovered_flag() {
        let dir = tempfile::tempdir().unwrap();
        let mut s = open(dir.path());
        add_repo(&mut s, "ge", "r", Visibility::Private);
        let flag =
            |s: &Store, who: &str| s.perm_facts(&p(who)).unwrap().hosts[&hid("ge")].undiscovered;
        let e0 = s.perm_facts(&p("alice")).unwrap().epoch;
        assert!(
            s.set_undiscovered_inventory(&hid("ge"), true, UnixMillis(5))
                .unwrap()
        );
        assert!(flag(&s, "alice") && flag(&s, "nobody"));
        let e1 = s.perm_facts(&p("alice")).unwrap().epoch;
        assert!(e1 > e0);
        assert!(
            !s.set_undiscovered_inventory(&hid("ge"), true, UnixMillis(6))
                .unwrap()
        );
        assert_eq!(s.perm_facts(&p("alice")).unwrap().epoch, e1);
        // R154's source on, the inventory's off: still set.
        assert!(s.set_undiscovered(&hid("ge"), true, UnixMillis(7)).unwrap());
        assert!(
            s.set_undiscovered_inventory(&hid("ge"), false, UnixMillis(8))
                .unwrap()
        );
        assert!(flag(&s, "alice"));
        // And the other way round.
        assert!(
            s.set_undiscovered_inventory(&hid("ge"), true, UnixMillis(9))
                .unwrap()
        );
        assert!(
            s.set_undiscovered(&hid("ge"), false, UnixMillis(10))
                .unwrap()
        );
        assert!(flag(&s, "alice"));
        assert!(
            s.set_undiscovered_inventory(&hid("ge"), false, UnixMillis(11))
                .unwrap()
        );
        assert!(!flag(&s, "alice") && !flag(&s, "nobody"));
    }

    /// R154 review LOW-1: the sync role's pass memory is per host, kept
    /// across a reopen, replaced on write, and never touches the
    /// permission view (no epoch bump, the flag unchanged).
    #[test]
    fn the_undiscovered_memo_is_per_host_and_outside_the_view() {
        let dir = tempfile::tempdir().unwrap();
        let mut s = open(dir.path());
        add_repo(&mut s, "ge", "r", Visibility::Private);
        assert_eq!(s.undiscovered_memo(&hid("ge")).unwrap(), None);
        let e0 = s.perm_facts(&p("alice")).unwrap().epoch;
        s.set_undiscovered_memo(&hid("ge"), "a").unwrap();
        s.set_undiscovered_memo(&hid("ge"), "b").unwrap();
        assert_eq!(
            s.undiscovered_memo(&hid("ge")).unwrap().as_deref(),
            Some("b")
        );
        assert_eq!(s.undiscovered_memo(&hid("ga")).unwrap(), None);
        let f = s.perm_facts(&p("alice")).unwrap();
        assert_eq!(f.epoch, e0, "no bump");
        assert!(!f.hosts[&hid("ge")].undiscovered);
        drop(s);
        let s = Store::open(&default_path(dir.path())).unwrap();
        assert_eq!(
            s.undiscovered_memo(&hid("ge")).unwrap().as_deref(),
            Some("b")
        );
    }

    #[test]
    fn user_snapshots_and_sweeps_are_reported() {
        let dir = tempfile::tempdir().unwrap();
        let mut s = open(dir.path());
        add_repo(&mut s, "ge", "r", Visibility::Private);
        s.reconcile_operator_links(&[link("alice", "ge", "1000")], UnixMillis(3))
            .unwrap();
        let snap = PermSnapshot {
            scope: SnapshotScope::User {
                account: HostAccount {
                    host: hid("ge"),
                    account: "1000".into(),
                },
            },
            complete: false,
            ..repo_snap(
                "ge",
                "r",
                20,
                vec![(Subject::Account("1000".into()), unit("ge", "r"))],
            )
        };
        s.commit_perm_snapshot(&snap, &ok(), None, UnixMillis(20))
            .unwrap();
        let f = s.perm_facts(&p("alice")).unwrap();
        assert_eq!(f.links[0].user_snapshot, Some((UnixMillis(20), false)));
        // Only a finished, non-suspect repo sweep counts.
        let a = s
            .begin_sweep(&hid("ge"), "sync", "repo", UnixMillis(30))
            .unwrap();
        assert_eq!(
            s.perm_facts(&p("alice")).unwrap().hosts[&hid("ge")].last_repo_sweep,
            None
        );
        // R115 (review HIGH-1): an open pass is not a finished one.
        assert_eq!(
            s.perm_facts(&p("alice")).unwrap().hosts[&hid("ge")].pass_finished,
            None
        );
        s.finish_sweep(a, 3, UnixMillis(31)).unwrap();
        assert!(s.finish_sweep(a, 3, UnixMillis(31)).is_err());
        let b = s
            .begin_sweep(&hid("ge"), "sync", "repo", UnixMillis(40))
            .unwrap();
        s.finish_sweep(b, 3, UnixMillis(41)).unwrap();
        s.conn
            .execute(
                "UPDATE sweep SET suspect = 1 WHERE sweep_id = ?1",
                params![b],
            )
            .unwrap();
        assert_eq!(
            s.perm_facts(&p("alice")).unwrap().hosts[&hid("ge")].last_repo_sweep,
            Some(UnixMillis(30))
        );
        // A suspect row never counts: the pass that finished at 31 does.
        assert_eq!(
            s.perm_facts(&p("alice")).unwrap().hosts[&hid("ge")].pass_finished,
            Some(UnixMillis(31))
        );
        s.begin_sweep(&hid("ge"), "sync", "repo", UnixMillis(45))
            .unwrap();
        let h = s.perm_facts(&p("alice")).unwrap().hosts[&hid("ge")].clone();
        assert_eq!(
            (h.last_repo_sweep, h.pass_finished),
            (Some(UnixMillis(30)), Some(UnixMillis(31))),
            "a newer open pass moves neither"
        );
        // Hidden equals absent (R115 (e)): a repo alice holds nothing on,
        // its evidence old or new, leaves the host facts as they were.
        for (n, as_of) in [("hid1", 5), ("hid2", 44)] {
            add_repo(&mut s, "ge", n, Visibility::Private);
            s.commit_perm_snapshot(
                &repo_snap(
                    "ge",
                    n,
                    as_of,
                    vec![(Subject::Account("9".into()), unit("ge", n))],
                ),
                &ok(),
                None,
                UnixMillis(as_of),
            )
            .unwrap();
            assert_eq!(
                s.perm_facts(&p("alice")).unwrap().hosts[&hid("ge")],
                h,
                "{n}"
            );
        }
        // The operator listener's read agrees (F2), with the heartbeat.
        let f = s.perm_freshness().unwrap();
        assert_eq!(f[&hid("ge")].last_repo_sweep, Some(UnixMillis(30)));
        assert_eq!(f[&hid("ge")].sync_heartbeat, None);
        s.sync_heartbeat(&hid("ge"), UnixMillis(50)).unwrap();
        s.sync_heartbeat(&hid("ge"), UnixMillis(60)).unwrap();
        let f = s.perm_freshness().unwrap();
        assert_eq!(f[&hid("ge")].sync_heartbeat, Some(UnixMillis(60)));
        // Review L1: the clock high-water mark only rises, and the view's
        // facts carry it.
        assert_eq!(s.clock_high_water().unwrap(), None);
        s.raise_clock_high_water(UnixMillis(900)).unwrap();
        s.raise_clock_high_water(UnixMillis(800)).unwrap();
        assert_eq!(s.clock_high_water().unwrap(), Some(UnixMillis(900)));
        assert_eq!(
            s.reset_clock_high_water(UnixMillis(700)).unwrap(),
            Some(UnixMillis(900))
        );
        assert_eq!(s.clock_high_water().unwrap(), Some(UnixMillis(700)));
        s.raise_clock_high_water(UnixMillis(900)).unwrap();
        assert_eq!(
            s.perm_facts(&p("alice")).unwrap().clock_high_water,
            Some(UnixMillis(900))
        );
        assert!(
            s.begin_sweep(&hid("ge"), "sync", "bogus", UnixMillis(1))
                .is_err()
        );
    }

    #[test]
    fn read_only_open_never_writes_and_checks_the_schema() {
        let dir = tempfile::tempdir().unwrap();
        let path = default_path(dir.path());
        {
            let mut s = open(dir.path());
            add_repo(&mut s, "ga", "r", Visibility::Private);
        }
        let mut ro = Store::open_read_only(&path).unwrap();
        assert_eq!(ro.repo_keys().unwrap(), vec![key("ga", "r")]);
        assert!(
            ro.reconcile_operator_links(&[link("a", "ga", "1")], UnixMillis(1))
                .is_err()
        );
        drop(ro);
        let w = Store::open(&path).unwrap();
        w.conn
            .execute("UPDATE schema_version SET version = version + 1", [])
            .unwrap();
        assert!(matches!(
            Store::open_read_only(&path),
            Err(StoreError::NewerSchema { .. })
        ));
        assert!(Store::open_read_only(&dir.path().join("missing.sqlite")).is_err());
    }

    /// Design `e2e.md` §4.3: the view cache is keyed by `acl_epoch`, so every
    /// write that can change a view must bump it.
    #[test]
    fn every_view_affecting_write_bumps_the_epoch() {
        let dir = tempfile::tempdir().unwrap();
        let mut s = open(dir.path());
        let bumped = |s: &Store, last: &mut u64, what: &str| {
            let e = s.acl_epoch().unwrap();
            assert!(e > *last, "{what} did not bump acl_epoch");
            *last = e;
        };
        add_repo(&mut s, "ga", "r", Visibility::Public);
        add_repo(&mut s, "ge", "g", Visibility::Private);
        add_repo(&mut s, "pg", "p", Visibility::Private);
        let e = s.acl_epoch().unwrap();
        // Visibility narrowing.
        add_repo(&mut s, "ga", "r", Visibility::Private);
        assert!(s.acl_epoch().unwrap() > e, "upsert_repo narrowing");
        let mut last = s.acl_epoch().unwrap();
        s.commit_perm_snapshot(
            &repo_snap(
                "ga",
                "r",
                10,
                vec![(Subject::Account("7".into()), unit("ga", "r"))],
            ),
            &ok(),
            None,
            UnixMillis(10),
        )
        .unwrap();
        bumped(&s, &mut last, "commit_perm_snapshot");
        let suspect = assess(
            &GuardConfig::default(),
            &SweepObservation {
                covered: 10,
                deny_transitions: 10,
                ..Default::default()
            },
        );
        assert!(suspect.is_suspect());
        s.record_suspect_sweep(
            &SnapshotScope::Repo {
                repo: key("ga", "r"),
            },
            None,
            &suspect,
            None,
            UnixMillis(11),
        )
        .unwrap();
        bumped(&s, &mut last, "record_suspect_sweep");
        s.set_repo_state(&key("ga", "r"), RepoState::Unsynced, "t", UnixMillis(12))
            .unwrap();
        bumped(&s, &mut last, "set_repo_state");
        let assign: BTreeMap<String, String> = [("refs/heads/main".to_string(), "c1".to_string())]
            .into_iter()
            .collect();
        s.apply_ref_classes(
            &key("ge", "g"),
            AclMode::Classes,
            &assign,
            UnixMillis(13),
            UnixMillis(13),
        )
        .unwrap();
        bumped(&s, &mut last, "apply_ref_classes");
        s.reconcile_operator_links(&[link("alice", "ga", "7")], UnixMillis(14))
            .unwrap();
        bumped(&s, &mut last, "reconcile_operator_links (add)");
        s.reconcile_operator_links(&[], UnixMillis(15)).unwrap();
        bumped(&s, &mut last, "reconcile_operator_links (remove)");
        s.reconcile_explicit_grants("config", &[(p("alice"), unit("pg", "p"))], UnixMillis(16))
            .unwrap();
        bumped(&s, &mut last, "reconcile_explicit_grants (add)");
        s.reconcile_explicit_grants("config", &[], UnixMillis(17))
            .unwrap();
        bumped(&s, &mut last, "reconcile_explicit_grants (remove)");
    }

    // ---- restore (security-gaps §6, TM-G5) ------------------------------

    fn user_snap(h: &str, acct: &str, as_of: i64, repos: &[&str]) -> PermSnapshot {
        PermSnapshot {
            scope: SnapshotScope::User {
                account: HostAccount {
                    host: hid(h),
                    account: acct.into(),
                },
            },
            as_of: UnixMillis(as_of),
            granularity: Granularity::Repo,
            grants: repos
                .iter()
                .map(|n| Grant {
                    subject: Subject::Account(acct.into()),
                    unit: unit(h, n),
                    level: None,
                    evidence_as_of: None,
                })
                .collect(),
            visibility: None,
            complete: true,
            lossy: vec![],
            identity: IdentityId("sync".into()),
        }
    }

    /// One account per principal per host (R134, design decision): bob has
    /// an operator link to 8 on `ga`; repo `own` is 8's, `other` is 9's.
    fn operator_and_claim_store(dir: &Path) -> Store {
        let mut s = open(dir);
        for (n, a) in [("own", "8"), ("other", "9")] {
            add_repo(&mut s, "ga", n, Visibility::Private);
            s.commit_perm_snapshot(
                &repo_snap(
                    "ga",
                    n,
                    10,
                    vec![(Subject::Account(a.into()), unit("ga", n))],
                ),
                &ok(),
                None,
                UnixMillis(10),
            )
            .unwrap();
        }
        s
    }
    fn bbc_links(s: &Store, who: &str) -> Vec<(LinkSource, String)> {
        s.perm_facts(&p(who))
            .unwrap()
            .links
            .into_iter()
            .map(|l| (l.source, l.account))
            .collect()
    }
    /// Raw IdP rows of `who` on `host`, unfiltered by the reader.
    fn idp_rows(s: &Store, who: &str, host: &str) -> i64 {
        s.conn
            .query_row(
                "SELECT COUNT(*) FROM account_link
                 WHERE principal_id = ?1 AND host_id = ?2 AND link_source = 'idp'",
                params![who, host],
                |r| r.get(0),
            )
            .unwrap()
    }
    fn claim(s: &mut Store, who: &str, account: &str, issued: i64) -> IdpLinkOutcome {
        s.assert_idp_link(
            &p(who),
            &hid("ga"),
            account,
            UnixMillis(10_000_000),
            UnixMillis(issued),
            UnixMillis(20),
        )
        .unwrap()
    }

    /// Operator link first, then a claim naming another (unlinked)
    /// account: the claim is refused, never unioned with the operator link.
    #[test]
    fn an_operator_link_on_the_host_refuses_the_principals_claim_to_another_account() {
        let dir = tempfile::tempdir().unwrap();
        let mut s = operator_and_claim_store(dir.path());
        s.reconcile_operator_links(&[link("oidc:bob", "ga", "8")], UnixMillis(20))
            .unwrap();
        let o = claim(&mut s, "oidc:bob", "9", 100);
        assert_eq!(o, IdpLinkOutcome::OperatorOnHost);
        assert_eq!(
            bbc_links(&s, "oidc:bob"),
            vec![(LinkSource::Operator, "8".to_string())]
        );
        assert_eq!(
            units_of(&s, "oidc:bob"),
            BTreeSet::from([unit("ga", "own")])
        );
        // The account stays free for its own claimant.
        assert_eq!(
            claim(&mut s, "oidc:nine", "9", 100),
            IdpLinkOutcome::Inserted
        );
    }

    /// Claim first, operator link later (a config apply): the IdP link is
    /// dropped by the reconcile, with an epoch bump.
    #[test]
    fn an_operator_link_added_later_drops_the_principals_idp_link_on_the_host() {
        let dir = tempfile::tempdir().unwrap();
        let mut s = operator_and_claim_store(dir.path());
        assert_eq!(
            claim(&mut s, "oidc:bob", "9", 100),
            IdpLinkOutcome::Inserted
        );
        assert_eq!(
            units_of(&s, "oidc:bob"),
            BTreeSet::from([unit("ga", "other")])
        );
        let e0 = s.acl_epoch().unwrap();
        s.reconcile_operator_links(&[link("oidc:bob", "ga", "8")], UnixMillis(30))
            .unwrap();
        // Dropped from the store, not only hidden by the reader.
        assert_eq!(idp_rows(&s, "oidc:bob", "ga"), 0);
        assert!(s.acl_epoch().unwrap() > e0);
        assert_eq!(
            bbc_links(&s, "oidc:bob"),
            vec![(LinkSource::Operator, "8".to_string())]
        );
        assert_eq!(
            units_of(&s, "oidc:bob"),
            BTreeSet::from([unit("ga", "own")])
        );
        // A newer token naming 9 again is refused, and so is one naming 8
        // (the operator's own account: nothing to add).
        assert_eq!(
            claim(&mut s, "oidc:bob", "9", 200),
            IdpLinkOutcome::OperatorOnHost
        );
        assert_eq!(
            claim(&mut s, "oidc:bob", "8", 300),
            IdpLinkOutcome::OperatorLinked
        );
        assert_eq!(
            bbc_links(&s, "oidc:bob"),
            vec![(LinkSource::Operator, "8".to_string())]
        );
    }

    /// A leftover IdP row to the very account the principal claims again,
    /// beside its operator link on the host (a store written before the
    /// rule): the claim is refused and drops the row.
    #[test]
    fn a_claim_beside_an_operator_link_drops_a_leftover_idp_row_to_the_same_account() {
        let dir = tempfile::tempdir().unwrap();
        let mut s = operator_and_claim_store(dir.path());
        s.reconcile_operator_links(&[link("oidc:bob", "ga", "8")], UnixMillis(20))
            .unwrap();
        s.conn
            .execute(
                "INSERT INTO account_link (principal_id, host_id, account_id, link_source, linked_at, expires_at)
                 VALUES ('oidc:bob', 'ga', '9', 'idp', 5, 10000000)",
                [],
            )
            .unwrap();
        assert_eq!(idp_rows(&s, "oidc:bob", "ga"), 1);
        assert_eq!(
            claim(&mut s, "oidc:bob", "9", 200),
            IdpLinkOutcome::OperatorOnHost
        );
        assert_eq!(idp_rows(&s, "oidc:bob", "ga"), 0);
        assert_eq!(
            bbc_links(&s, "oidc:bob"),
            vec![(LinkSource::Operator, "8".to_string())]
        );
    }

    /// A store written before the rule (both rows present, or two IdP
    /// rows for one principal and host): the reader never unions them.
    #[test]
    fn the_reader_never_unions_an_idp_link_with_an_operator_link_or_another_idp_link() {
        let dir = tempfile::tempdir().unwrap();
        let mut s = operator_and_claim_store(dir.path());
        add_repo(&mut s, "ga", "ten", Visibility::Private);
        s.commit_perm_snapshot(
            &repo_snap(
                "ga",
                "ten",
                10,
                vec![(Subject::Account("10".into()), unit("ga", "ten"))],
            ),
            &ok(),
            None,
            UnixMillis(10),
        )
        .unwrap();
        s.conn
            .execute_batch(
                "INSERT INTO account_link (principal_id, host_id, account_id, link_source, linked_at)
                   VALUES ('oidc:bob', 'ga', '8', 'operator', 5);
                 INSERT INTO account_link (principal_id, host_id, account_id, link_source, linked_at, expires_at)
                   VALUES ('oidc:bob', 'ga', '9', 'idp', 5, 10000000);
                 INSERT INTO account_link (principal_id, host_id, account_id, link_source, linked_at, expires_at)
                   VALUES ('oidc:two', 'ga', '10', 'idp', 5, 10000000),
                          ('oidc:two', 'ga', '11', 'idp', 5, 10000000);",
            )
            .unwrap();
        assert_eq!(
            bbc_links(&s, "oidc:bob"),
            vec![(LinkSource::Operator, "8".to_string())]
        );
        assert_eq!(
            units_of(&s, "oidc:bob"),
            BTreeSet::from([unit("ga", "own")])
        );
        // Two IdP links on one host: neither counts (fail closed).
        assert_eq!(bbc_links(&s, "oidc:two"), vec![]);
        assert!(units_of(&s, "oidc:two").is_empty());
    }

    /// A changed claim replaces the old link; it is never unioned.
    #[test]
    fn a_changed_claim_replaces_the_principals_idp_link() {
        let dir = tempfile::tempdir().unwrap();
        let mut s = operator_and_claim_store(dir.path());
        assert_eq!(claim(&mut s, "oidc:c", "8", 100), IdpLinkOutcome::Inserted);
        assert_eq!(claim(&mut s, "oidc:c", "9", 200), IdpLinkOutcome::Inserted);
        assert_eq!(
            bbc_links(&s, "oidc:c"),
            vec![(LinkSource::Idp, "9".to_string())]
        );
        assert_eq!(
            units_of(&s, "oidc:c"),
            BTreeSet::from([unit("ga", "other")])
        );
        // An older token cannot bring 8 back beside it.
        assert_eq!(claim(&mut s, "oidc:c", "8", 150), IdpLinkOutcome::Older);
        assert_eq!(
            bbc_links(&s, "oidc:c"),
            vec![(LinkSource::Idp, "9".to_string())]
        );
    }

    fn units_of(s: &Store, who: &str) -> BTreeSet<AclUnit> {
        s.perm_facts(&p(who))
            .unwrap()
            .grants
            .into_iter()
            .map(|g| g.unit)
            .collect()
    }

    /// A store with every kind of grant path for alice on `ga`: a direct
    /// repo grant, a group grant, a user-snapshot (team) grant, a public
    /// repo; bob holds an IdP link; one finished repo sweep.
    fn granted_store(dir: &Path) -> Store {
        let mut s = open(dir);
        for n in ["mine", "group", "team", "public"] {
            add_repo(&mut s, "ga", n, Visibility::Private);
        }
        s.reconcile_operator_links(&[link("alice", "ga", "7")], UnixMillis(3))
            .unwrap();
        let acct = |a: &str| Subject::Account(a.into());
        let w = s
            .begin_sweep(&hid("ga"), "sync", "repo", UnixMillis(9))
            .unwrap();
        for (n, subj) in [
            ("mine", acct("7")),
            ("group", Subject::Group("devs".into())),
            ("team", acct("99")),
            ("public", Subject::Anonymous),
        ] {
            s.commit_perm_snapshot(
                &repo_snap("ga", n, 10, vec![(subj, unit("ga", n))]),
                &ok(),
                Some(w),
                UnixMillis(10),
            )
            .unwrap();
        }
        s.finish_sweep(w, 4, UnixMillis(11)).unwrap();
        let sid = s
            .current_snapshot(&SnapshotScope::Repo {
                repo: key("ga", "group"),
            })
            .unwrap()
            .unwrap()
            .snapshot_id;
        s.conn
            .execute(
                "INSERT INTO group_member (host_id, group_id, account_id, snapshot_id) VALUES ('ga', 'devs', '7', ?1)",
                params![sid],
            )
            .unwrap();
        s.commit_perm_snapshot(
            &user_snap("ga", "7", 12, &["team"]),
            &ok(),
            None,
            UnixMillis(12),
        )
        .unwrap();
        s.conn
            .execute(
                "INSERT INTO account_link (principal_id, host_id, account_id, link_source, linked_at, expires_at)
                 VALUES ('bob', 'ga', '8', 'idp', 5, NULL)",
                [],
            )
            .unwrap();
        assert_eq!(
            units_of(&s, "alice"),
            ["mine", "group", "team", "public"]
                .iter()
                .map(|n| unit("ga", n))
                .collect()
        );
        s
    }

    #[test]
    fn v6_store_migrates_to_v7() {
        let dir = tempfile::tempdir().unwrap();
        let path = default_path(dir.path());
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        {
            let c = Connection::open(&path).unwrap();
            c.execute_batch(
                "CREATE TABLE schema_version (id INTEGER PRIMARY KEY CHECK (id = 1), version INTEGER NOT NULL)",
            )
            .unwrap();
            for m in &schema::MIGRATIONS[..6] {
                c.execute_batch(m).unwrap();
            }
            c.execute("INSERT INTO schema_version (id, version) VALUES (1, 6)", [])
                .unwrap();
        }
        let s = Store::open(&path).unwrap();
        // Every later migration runs too (V8 and on).
        assert_eq!(s.schema_version().unwrap(), schema::CURRENT_VERSION);
        let id = s.instance_id().unwrap();
        assert_eq!(id.len(), 32);
        assert!(id.bytes().all(|b| b.is_ascii_hexdigit()));
        assert!(!s.restore_pending().unwrap());
        assert_eq!(s.restore_status().unwrap(), None);
        assert!(s.reset_on_open().is_none());
        // A second store gets another id.
        let d2 = tempfile::tempdir().unwrap();
        assert_ne!(open(d2.path()).instance_id().unwrap(), id);
    }

    /// TM-G5: a backup copied by hand over a store whose last process
    /// died (its WAL still holds committed frames) is refused by both
    /// opens. SQLite would otherwise replay the dead store's WAL onto the
    /// backup: the marker page can be overwritten (no reset, old grants
    /// served) and the file is a mix of both databases.
    #[test]
    fn a_hand_copied_backup_next_to_a_stale_wal_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let path = default_path(dir.path());
        let s = granted_store(dir.path());
        let out = dir.path().join("backup.sqlite");
        super::super::backup(&path, &out, UnixMillis(20)).unwrap();
        // The live store writes without checkpointing, then "crashes":
        // its WAL and shm files are kept as the dead process left them.
        s.conn.pragma_update(None, "wal_autocheckpoint", 0).unwrap();
        for _ in 0..3 {
            s.conn
                .execute(
                    "UPDATE store_meta SET value = value WHERE key = 'instance_id'",
                    [],
                )
                .unwrap();
            s.conn
                .execute("UPDATE repo SET perm_state = perm_state", [])
                .unwrap();
        }
        let stale = dir.path().join("stale");
        std::fs::create_dir(&stale).unwrap();
        for ext in ["-wal", "-shm"] {
            std::fs::copy(
                format!("{}{ext}", path.display()),
                stale.join(ext.trim_start_matches('-')),
            )
            .unwrap();
        }
        assert!(std::fs::metadata(stale.join("wal")).unwrap().len() > 0);
        drop(s);
        // The operator copies the backup over the store; the dead
        // process's WAL is still next to it.
        std::fs::copy(&out, &path).unwrap();
        for ext in ["-wal", "-shm"] {
            std::fs::copy(
                stale.join(ext.trim_start_matches('-')),
                format!("{}{ext}", path.display()),
            )
            .unwrap();
        }
        let ro = Store::open_read_only(&path);
        assert!(matches!(ro, Err(StoreError::ForeignWal(_))), "{ro:?}");
        // Without the check this open replayed the WAL: no reset ran and
        // alice kept all four repos (verified before the fix).
        let rw = Store::open(&path);
        assert!(matches!(rw, Err(StoreError::ForeignWal(_))), "{rw:?}");
        // Nothing was replayed: once the stale files are removed, the
        // copy opens, is reset and is sound.
        for ext in ["-wal", "-shm"] {
            std::fs::remove_file(format!("{}{ext}", path.display())).unwrap();
        }
        let s = Store::open(&path).unwrap();
        assert!(s.reset_on_open().is_some());
        super::super::integrity_check(&path).unwrap();
        assert!(units_of(&s, "alice").is_empty());
    }

    /// TM-G5: a backup copied into place by hand (no `restore`) resets
    /// every grant path at the first writable open; a read-only open
    /// refuses it before that.
    #[test]
    fn a_restored_store_forgets_every_grant_until_resynced() {
        let dir = tempfile::tempdir().unwrap();
        let path = default_path(dir.path());
        let s = granted_store(dir.path());
        let source = s.instance_id().unwrap();
        let epoch0 = s.acl_epoch().unwrap();
        let out = dir.path().join("backup.sqlite");
        let info = super::super::backup(&path, &out, UnixMillis(20)).unwrap();
        assert_eq!(
            info.marker.source_instance.as_deref(),
            Some(source.as_str())
        );
        assert_eq!(info.marker.epoch, epoch0);
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(
            std::fs::metadata(&out).unwrap().permissions().mode() & 0o777,
            0o600
        );
        // Refused: an existing output.
        assert!(super::super::backup(&path, &out, UnixMillis(20)).is_err());
        // The copy is marked: nothing may read it as a store.
        assert!(matches!(
            Store::open_read_only(&out),
            Err(StoreError::RestorePending)
        ));
        drop(s);

        // Hand copy over the live store (its WAL files removed).
        for ext in ["-wal", "-shm"] {
            let _ = std::fs::remove_file(format!("{}{ext}", path.display()));
        }
        std::fs::copy(&out, &path).unwrap();
        assert!(matches!(
            Store::open_read_only(&path),
            Err(StoreError::RestorePending)
        ));
        let before = UnixMillis::now();
        let s = Store::open(&path).unwrap();
        let r = s.reset_on_open().cloned().expect("reset ran");
        assert_eq!(r.repos, 4);
        assert_eq!(r.idp_links, 1);
        assert!(s.acl_epoch().unwrap() >= before.0 as u64);
        assert_ne!(s.instance_id().unwrap(), source);
        assert!(!s.restore_pending().unwrap());
        // Everything is gone: grants, groups, user snapshots, freshness.
        for who in ["alice", "bob", "nobody"] {
            assert!(units_of(&s, who).is_empty(), "{who}");
        }
        let f = s.perm_facts(&p("alice")).unwrap();
        assert!(f.groups.is_empty());
        assert_eq!(f.links.len(), 1, "the operator link stays");
        assert_eq!(f.links[0].user_snapshot, None);
        assert!(f.hosts.values().all(|h| h.last_repo_sweep.is_none()));
        assert!(s.perm_facts(&p("bob")).unwrap().links.is_empty());
        for n in ["mine", "group", "team", "public"] {
            let r = s.repo(&key("ga", n)).unwrap().unwrap();
            assert_eq!(r.perm_state, PermState::Pending, "{n}");
            assert_eq!(r.perm_as_of, None, "{n}");
        }
        let alerts: i64 = s
            .conn
            .query_row(
                "SELECT COUNT(*) FROM alert WHERE kind = 'restore'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(alerts, 1);
        let st = s.restore_status().unwrap().unwrap();
        assert!(st.hosts.iter().all(|h| !h.repo_sweep && !h.user_round));
        // A second open does not reset again.
        drop(s);
        let s = Store::open(&path).unwrap();
        assert!(s.reset_on_open().is_none());
        let mut s = s;

        // The repo sweep after the restore: the team grant (user scope
        // only) is still absent; the pre-restore user snapshot can never
        // commit it again.
        let now = UnixMillis::now();
        let w = s.begin_sweep(&hid("ga"), "sync", "repo", now).unwrap();
        for (n, subj) in [
            ("mine", Subject::Account("7".into())),
            ("team", Subject::Account("99".into())),
            ("public", Subject::Anonymous),
        ] {
            s.commit_perm_snapshot(
                &repo_snap("ga", n, now.0, vec![(subj, unit("ga", n))]),
                &ok(),
                Some(w),
                now,
            )
            .unwrap();
        }
        s.finish_sweep(w, 3, now).unwrap();
        assert_eq!(
            units_of(&s, "alice"),
            [unit("ga", "mine"), unit("ga", "public")]
                .into_iter()
                .collect()
        );
        // The backup-era user snapshot is withheld (taken before the reset).
        s.commit_perm_snapshot(&user_snap("ga", "7", 12, &["team"]), &ok(), None, now)
            .unwrap();
        assert!(!units_of(&s, "alice").contains(&unit("ga", "team")));
        let st = s.restore_status().unwrap().unwrap();
        let ga = st.hosts.iter().find(|h| h.host.as_str() == "ga").unwrap();
        assert!(ga.repo_sweep && !ga.user_round);
        assert!(
            s.perm_facts(&p("alice")).unwrap().hosts[&hid("ga")]
                .last_repo_sweep
                .is_some()
        );
    }

    /// `mark_restore_pending` marks a copy that has no marker (a file
    /// from an older version is migrated first) and keeps an existing one.
    #[test]
    fn restore_marks_an_unmarked_copy() {
        let dir = tempfile::tempdir().unwrap();
        let path = default_path(dir.path());
        let s = granted_store(dir.path());
        drop(s);
        let copy = dir.path().join("copy.sqlite");
        std::fs::copy(&path, &copy).unwrap();
        let m = super::super::mark_restore_pending(&copy, UnixMillis(30)).unwrap();
        assert_eq!(m.taken_at, 30);
        let again = super::super::mark_restore_pending(&copy, UnixMillis(40)).unwrap();
        assert_eq!(again, m);
        let s = Store::open(&copy).unwrap();
        assert!(s.reset_on_open().is_some());
        assert!(units_of(&s, "alice").is_empty());
    }

    // ---- "after the restore" is an order of sweeps, not of clocks ------

    const DAY: i64 = 86_400_000;
    const HOSTS: [&str; 3] = ["ga", "ge", "pg"];

    /// One finished sweep of `kind` on host `h`, begun at `at`.
    fn swept(s: &mut Store, h: &str, kind: &str, at: i64) -> i64 {
        let w = s
            .begin_sweep(&hid(h), "sync", kind, UnixMillis(at))
            .unwrap();
        s.finish_sweep(w, 1, UnixMillis(at + 1)).unwrap();
        w
    }

    /// Marks the store at `path` as a backup taken at `taken` and resets it
    /// with the wall clock at `now` (the seam [`Store::open`] calls).
    fn restore_at(path: &Path, taken: i64, now: i64) {
        super::super::mark_restore_pending(path, UnixMillis(taken)).unwrap();
        let mut c = Connection::open(path).unwrap();
        let r = super::super::restore::reset_if_marked(&mut c, UnixMillis(now)).unwrap();
        assert!(r.is_some(), "the reset ran");
    }

    /// A store whose backup, taken at `t + 10`, holds on every host a
    /// finished repo sweep and user round begun at `t` and an unfinished
    /// repo sweep begun at `t + 5`; restored with the wall clock at `now`.
    fn restored(dir: &Path, t: i64, now: i64) -> Store {
        let path = default_path(dir);
        let mut s = open(dir);
        for h in HOSTS {
            swept(&mut s, h, "repo", t);
            swept(&mut s, h, "user", t);
            s.begin_sweep(&hid(h), "sync", "repo", UnixMillis(t + 5))
                .unwrap();
        }
        drop(s);
        restore_at(&path, t + 10, now);
        Store::open(&path).unwrap()
    }

    /// `(host, repo sweep, user round)` since the restore.
    fn progress(s: &Store) -> Vec<(String, bool, bool)> {
        s.restore_status()
            .unwrap()
            .expect("restored")
            .hosts
            .into_iter()
            .map(|h| (h.host.to_string(), h.repo_sweep, h.user_round))
            .collect()
    }

    fn all_hosts(done: bool) -> Vec<(String, bool, bool)> {
        HOSTS.iter().map(|h| (h.to_string(), done, done)).collect()
    }

    /// The machine's clock at the restore is a day behind the backup's
    /// sweeps: none of them counts, and each host is ready only after a new
    /// sweep and a new round, even ones begun at an earlier time than the
    /// backup's.
    #[test]
    fn a_restore_with_the_clock_behind_waits_for_new_sweeps() {
        let dir = tempfile::tempdir().unwrap();
        let mut s = restored(dir.path(), 10 * DAY, 9 * DAY);
        assert_eq!(progress(&s), all_hosts(false));
        let mut want = all_hosts(false);
        for (i, h) in HOSTS.iter().enumerate() {
            swept(&mut s, h, "repo", 9 * DAY + 20);
            want[i].1 = true;
            assert_eq!(progress(&s), want);
            swept(&mut s, h, "user", 9 * DAY + 30);
            want[i].2 = true;
            assert_eq!(progress(&s), want);
        }
        assert_eq!(want, all_hosts(true));
        // A clock set back again after the restore: what ran since counts.
        swept(&mut s, "ga", "repo", 1);
        assert_eq!(progress(&s), want);
    }

    /// The pass a restart may resume never comes from the backup, whatever
    /// the clock at the restore says; one begun since the restore does.
    #[test]
    fn no_pass_of_the_backup_is_resumed_whatever_the_clocks() {
        for now in [1, 9 * DAY, 10 * DAY + 5, 11 * DAY] {
            let dir = tempfile::tempdir().unwrap();
            let mut s = restored(dir.path(), 10 * DAY, now);
            for h in HOSTS {
                assert_eq!(s.unfinished_repo_sweep(&hid(h)).unwrap(), None, "{h} {now}");
            }
            let w = s
                .begin_sweep(&hid("ga"), "sync", "repo", UnixMillis(now))
                .unwrap();
            assert_eq!(
                s.unfinished_repo_sweep(&hid("ga")).unwrap(),
                Some((w, UnixMillis(now)))
            );
        }
    }

    /// The last sweep and pass times reported after a restore are never the
    /// backup's: none until a new sweep finishes, then that sweep's.
    #[test]
    fn the_sweep_times_after_a_restore_are_not_the_backups() {
        let dir = tempfile::tempdir().unwrap();
        let now = 9 * DAY;
        let mut s = restored(dir.path(), 10 * DAY, now);
        let times = |s: &Store| {
            let h = s.perm_facts(&p("alice")).unwrap().hosts[&hid("ga")].clone();
            let f = s.perm_freshness().unwrap()[&hid("ga")].clone();
            let t = (h.last_repo_sweep, h.pass_started, h.pass_finished);
            assert_eq!(t, (f.last_repo_sweep, f.pass_started, f.pass_finished));
            t
        };
        assert_eq!(times(&s), (None, None, None));
        swept(&mut s, "ga", "repo", now + 7);
        let at = Some(UnixMillis(now + 7));
        assert_eq!(times(&s), (at, at, Some(UnixMillis(now + 8))));
    }

    /// Puts the store at `path` back to schema 22, as the version before
    /// the floor left it after a restore.
    fn before_the_floor(path: &Path) {
        let c = Connection::open(path).unwrap();
        c.execute_batch(
            "DELETE FROM store_meta WHERE key = 'restored_sweep_floor';
             UPDATE schema_version SET version = 22",
        )
        .unwrap();
    }

    /// A store restored by a version without the floor: what the backup can
    /// hold (sweeps begun up to the later of the restore and the time the
    /// backup was taken) stops counting, so a store that was wrongly ready
    /// is not ready until one new sweep and round per host.
    #[test]
    fn an_older_store_restored_with_the_clock_behind_is_not_ready() {
        let dir = tempfile::tempdir().unwrap();
        let path = default_path(dir.path());
        drop(restored(dir.path(), 10 * DAY, 9 * DAY));
        before_the_floor(&path);
        let mut s = Store::open(&path).unwrap();
        assert_eq!(progress(&s), all_hosts(false));
        assert_eq!(s.unfinished_repo_sweep(&hid("ga")).unwrap(), None);
        for h in HOSTS {
            swept(&mut s, h, "repo", 9 * DAY + 20);
            swept(&mut s, h, "user", 9 * DAY + 20);
        }
        assert_eq!(progress(&s), all_hosts(true));
        // Opened again: the floor is not computed a second time.
        drop(s);
        assert_eq!(progress(&Store::open(&path).unwrap()), all_hosts(true));
    }

    /// The known limit of the upgrade (operator guide, §7): a copy without a
    /// marker got its `taken_at` from the clock of the restoring machine.
    /// Where that was behind, the copy's own sweeps count after the upgrade.
    /// Nothing is granted by it, and a restore by this version is right.
    #[test]
    fn an_older_store_restored_from_an_unmarked_copy_with_the_clock_behind_is_ready_early() {
        let dir = tempfile::tempdir().unwrap();
        let path = default_path(dir.path());
        let mut s = open(dir.path());
        add_repo(&mut s, "ga", "r", Visibility::Private);
        for h in HOSTS {
            swept(&mut s, h, "repo", 10 * DAY);
            swept(&mut s, h, "user", 10 * DAY);
        }
        drop(s);
        // (The marker is written as the store is restored: one time for both.)
        restore_at(&path, 9 * DAY, 9 * DAY);
        assert_eq!(progress(&Store::open(&path).unwrap()), all_hosts(false));
        before_the_floor(&path);
        let s = Store::open(&path).unwrap();
        assert_eq!(progress(&s), all_hosts(true));
        let r = s.repo(&key("ga", "r")).unwrap().unwrap();
        assert_eq!(r.perm_state, PermState::Pending);
        assert!(units_of(&s, "alice").is_empty());
    }

    /// An older store that resynced after its restore stays ready through
    /// the upgrade, whether the clock was right at the restore or behind.
    #[test]
    fn an_older_store_that_resynced_long_ago_stays_ready() {
        for now in [11 * DAY, 9 * DAY] {
            let dir = tempfile::tempdir().unwrap();
            let path = default_path(dir.path());
            let mut s = restored(dir.path(), 10 * DAY, now);
            for h in HOSTS {
                swept(&mut s, h, "repo", 12 * DAY);
                swept(&mut s, h, "user", 12 * DAY);
            }
            let open_pass = s
                .begin_sweep(&hid("ga"), "sync", "repo", UnixMillis(13 * DAY))
                .unwrap();
            drop(s);
            before_the_floor(&path);
            let s = Store::open(&path).unwrap();
            assert_eq!(progress(&s), all_hosts(true), "{now}");
            assert_eq!(
                s.unfinished_repo_sweep(&hid("ga")).unwrap(),
                Some((open_pass, UnixMillis(13 * DAY)))
            );
        }
    }

    /// An older store that no longer says when its backup was taken is not
    /// ready until new sweeps; one that was never restored gets no floor
    /// and keeps its sweeps.
    #[test]
    fn an_older_store_without_the_backups_time_or_a_restore() {
        for detail in [None, Some("not json"), Some("{}")] {
            let dir = tempfile::tempdir().unwrap();
            let path = default_path(dir.path());
            let mut s = restored(dir.path(), 10 * DAY, 11 * DAY);
            swept(&mut s, "ga", "repo", 12 * DAY);
            match detail {
                None => s.conn.execute("DELETE FROM alert", []),
                Some(d) => s.conn.execute("UPDATE alert SET detail = ?1", [d]),
            }
            .unwrap();
            drop(s);
            before_the_floor(&path);
            let mut s = Store::open(&path).unwrap();
            assert_eq!(progress(&s), all_hosts(false), "{detail:?}");
            swept(&mut s, "ga", "repo", 13 * DAY);
            assert!(progress(&s)[0].1, "{detail:?}");
        }
        let dir = tempfile::tempdir().unwrap();
        let path = default_path(dir.path());
        let mut s = open(dir.path());
        swept(&mut s, "ga", "repo", 5);
        drop(s);
        before_the_floor(&path);
        let s = Store::open(&path).unwrap();
        assert_eq!(s.restore_status().unwrap(), None);
        assert_eq!(
            s.perm_facts(&p("alice")).unwrap().hosts[&hid("ga")].last_repo_sweep,
            Some(UnixMillis(5))
        );
    }

    /// The host's answers the backup remembers (a repository's `ETag`, a
    /// listing's page token) do not outlive the restore.
    #[test]
    fn a_restore_forgets_the_hosts_etags_and_listing_cursors() {
        let dir = tempfile::tempdir().unwrap();
        let path = default_path(dir.path());
        let mut s = open(dir.path());
        add_repo(&mut s, "ga", "r", Visibility::Private);
        s.conn
            .execute("UPDATE repo SET meta_etag = 'W/\"1\"'", [])
            .unwrap();
        let token = crate::host::PageToken("p2".into());
        s.set_inventory_cursor(&hid("ga"), "sync", Some(&token), UnixMillis(3))
            .unwrap();
        drop(s);
        restore_at(&path, 10, 20);
        let s = Store::open(&path).unwrap();
        let etag: Option<String> = s
            .conn
            .query_row("SELECT meta_etag FROM repo", [], |r| r.get(0))
            .unwrap();
        assert_eq!(etag, None);
        assert_eq!(s.inventory_cursor(&hid("ga"), "sync").unwrap(), None);
    }

    /// A restored store whose floor is gone counts no sweep at all.
    #[test]
    fn a_restored_store_without_its_floor_fails_closed() {
        let dir = tempfile::tempdir().unwrap();
        let mut s = restored(dir.path(), 10 * DAY, 11 * DAY);
        swept(&mut s, "ga", "repo", 12 * DAY);
        s.begin_sweep(&hid("ga"), "sync", "repo", UnixMillis(12 * DAY))
            .unwrap();
        s.conn
            .execute(
                "DELETE FROM store_meta WHERE key = 'restored_sweep_floor'",
                [],
            )
            .unwrap();
        assert!(s.restore_status().is_err());
        assert_eq!(s.unfinished_repo_sweep(&hid("ga")).unwrap(), None);
        assert_eq!(
            s.perm_facts(&p("alice")).unwrap().hosts[&hid("ga")].last_repo_sweep,
            None
        );
    }

    /// A floor that is no sweep id counts as no floor: nothing has run since
    /// the restore. (A CAST would read most of these as 0, before every
    /// sweep of the backup.) The error names the key, not the value.
    #[test]
    fn a_floor_that_is_no_sweep_id_fails_closed() {
        let dir = tempfile::tempdir().unwrap();
        let mut s = restored(dir.path(), 10 * DAY, 11 * DAY);
        for h in HOSTS {
            swept(&mut s, h, "repo", 12 * DAY);
            swept(&mut s, h, "user", 12 * DAY);
        }
        let open_pass = s
            .begin_sweep(&hid("ga"), "sync", "repo", UnixMillis(13 * DAY))
            .unwrap();
        let set = |s: &Store, v: &dyn rusqlite::ToSql| {
            let n = s.conn.execute(
                "UPDATE store_meta SET value = ?1 WHERE key = 'restored_sweep_floor'",
                [v],
            );
            assert_eq!(n.unwrap(), 1);
        };
        let seen = |s: &Store| {
            (
                s.unfinished_repo_sweep(&hid("ga")).unwrap().map(|p| p.0),
                s.perm_facts(&p("alice")).unwrap().hosts[&hid("ga")].last_repo_sweep,
                s.perm_freshness().unwrap()[&hid("ga")].last_repo_sweep,
            )
        };
        let at = Some(UnixMillis(12 * DAY));
        assert_eq!(seen(&s), (Some(open_pass), at, at));
        assert_eq!(s.unreadable_restore_floor().unwrap(), None);
        let sound: String = s
            .conn
            .query_row(
                "SELECT value FROM store_meta WHERE key = 'restored_sweep_floor'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        let bad: [&dyn rusqlite::ToSql; 9] = [
            &"evil\u{1b}[31m",
            &"-1",
            &"",
            &"9223372036854775808",
            &"99999999999999999999999",
            &"3 sweeps",
            &" 3",
            &"3\0",
            &b"3".as_slice(),
        ];
        for (i, v) in bad.into_iter().enumerate() {
            set(&s, v);
            assert_eq!(seen(&s), (None, None, None), "{i}");
            assert_eq!(
                s.unreadable_restore_floor().unwrap(),
                Some("restored_sweep_floor"),
                "{i}"
            );
            let e = s.restore_status().unwrap_err().to_string();
            assert!(e.contains("restored_sweep_floor"), "{i}: {e}");
            assert!(!e.contains("evil") && !e.contains('\u{1b}'), "{i}: {e}");
        }
        // Nor does it count where the time of the restore is gone too.
        s.conn
            .execute("DELETE FROM store_meta WHERE key = 'restored_at'", [])
            .unwrap();
        assert_eq!(seen(&s), (None, None, None));
        assert!(s.restore_status().is_err());
        // The value the reset wrote counts them again.
        set(&s, &sound);
        assert_eq!(seen(&s), (Some(open_pass), at, at));
    }

    /// An online backup taken while a writer commits opens and passes
    /// `PRAGMA integrity_check`.
    #[test]
    fn online_backup_during_writes_is_consistent() {
        let dir = tempfile::tempdir().unwrap();
        let path = default_path(dir.path());
        let mut s = granted_store(dir.path());
        let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let st = stop.clone();
        let writer = std::thread::spawn(move || {
            let mut i = 100;
            while !st.load(std::sync::atomic::Ordering::SeqCst) {
                s.commit_perm_snapshot(
                    &repo_snap(
                        "ga",
                        "mine",
                        i,
                        vec![(Subject::Account("7".into()), unit("ga", "mine"))],
                    ),
                    &ok(),
                    None,
                    UnixMillis(i),
                )
                .unwrap();
                i += 1;
            }
            i
        });
        for n in 0..5 {
            let out = dir.path().join(format!("b{n}.sqlite"));
            let info = super::super::backup(&path, &out, UnixMillis::now()).unwrap();
            assert_eq!(info.schema_version, schema::CURRENT_VERSION);
            super::super::integrity_check(&out).unwrap();
            assert!(!Path::new(&format!("{}-journal", out.display())).exists());
            assert!(!Path::new(&format!("{}-wal", out.display())).exists());
        }
        stop.store(true, std::sync::atomic::Ordering::SeqCst);
        assert!(writer.join().unwrap() > 100);
    }

    // ---- R85 §4.1: the host-wide lossy flag counts live repos only ------

    /// A private repo with no reader, committed incomplete like Bitbucket
    /// Cloud's `empty_effective`, next to a complete repo on the same host.
    fn empty_effective_store(dir: &Path) -> Store {
        let mut s = open(dir);
        add_repo(&mut s, "ga", "empty", Visibility::Private);
        add_repo(&mut s, "ga", "other", Visibility::Private);
        let mut empty = repo_snap("ga", "empty", 10, vec![]);
        empty.complete = false;
        empty.lossy = vec![crate::model::LossReason::Other("empty_effective".into())];
        s.commit_perm_snapshot(&empty, &ok(), None, UnixMillis(10))
            .unwrap();
        s.commit_perm_snapshot(
            &repo_snap(
                "ga",
                "other",
                10,
                vec![(Subject::Account("7".into()), unit("ga", "other"))],
            ),
            &ok(),
            None,
            UnixMillis(10),
        )
        .unwrap();
        s
    }

    fn host_lossy(s: &Store) -> bool {
        s.perm_facts(&p("alice")).unwrap().hosts[&hid("ga")].lossy
    }

    #[test]
    fn a_gone_incomplete_repo_stops_flagging_its_host() {
        let dir = tempfile::tempdir().unwrap();
        let mut s = empty_effective_store(dir.path());
        assert!(host_lossy(&s), "an incomplete live repo flags its host");
        s.set_repo_state(&key("ga", "empty"), RepoState::Gone, "t", UnixMillis(20))
            .unwrap();
        assert!(
            !host_lossy(&s),
            "a gone repo's leftover incomplete snapshot must not flag the host for good"
        );
    }

    /// R85 fix review H1: an unsynced, suspended or quarantined repo stays
    /// in the index (only `gone` is dropped), so a reader its incomplete
    /// snapshot missed may still be short: the flag must stay on.
    fn keeps_flag_while(state: RepoState) {
        let dir = tempfile::tempdir().unwrap();
        let mut s = empty_effective_store(dir.path());
        s.set_repo_state(&key("ga", "empty"), state, "t", UnixMillis(20))
            .unwrap();
        assert!(
            host_lossy(&s),
            "a {state:?} repo is still indexed: its incomplete snapshot must keep the host flagged"
        );
    }

    #[test]
    fn an_unsynced_incomplete_repo_keeps_flagging_its_host() {
        keeps_flag_while(RepoState::Unsynced);
    }

    #[test]
    fn a_suspended_incomplete_repo_keeps_flagging_its_host() {
        keeps_flag_while(RepoState::Suspended);
    }

    #[test]
    fn a_quarantined_incomplete_repo_keeps_flagging_its_host() {
        keeps_flag_while(RepoState::Quarantined);
    }

    #[test]
    fn a_returning_incomplete_repo_flags_its_host_until_resnapshotted() {
        let dir = tempfile::tempdir().unwrap();
        let mut s = empty_effective_store(dir.path());
        s.set_repo_state(
            &key("ga", "empty"),
            RepoState::Unsynced,
            "t",
            UnixMillis(20),
        )
        .unwrap();
        assert!(host_lossy(&s), "an unsynced repo is still indexed: flagged");
        s.set_repo_state(&key("ga", "empty"), RepoState::Active, "t", UnixMillis(30))
            .unwrap();
        assert!(
            host_lossy(&s),
            "back to active with its old incomplete snapshot still current: flagged"
        );
        s.commit_perm_snapshot(
            &repo_snap(
                "ga",
                "empty",
                40,
                vec![(Subject::Account("7".into()), unit("ga", "empty"))],
            ),
            &ok(),
            None,
            UnixMillis(40),
        )
        .unwrap();
        assert!(!host_lossy(&s), "a complete snapshot replaces it");
    }
}
