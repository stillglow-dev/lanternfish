//! The store's ref state for index-lag disclosure (TM-G10,
//! security-gaps §5.4): every repo with its display id and default branch,
//! every stored tip with the time the sync role observed it, and every
//! dropped ref, and the schedule facts of each repo (index-lag port:
//! unfetched, overdue), read in **one** transaction so a reconcile commit
//! is never seen half applied, and when a ref's tip left a commit
//! (`ref_tip_left`, D37). Read-only.

use std::collections::BTreeMap;

use rusqlite::{OptionalExtension, params};

use super::{RepoState, Result, Store, StoreError, tip_from_row};
use crate::model::{DropReason, RepoKey, UnixMillis};

/// One stored tip as the lag computation needs it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ObservedTip {
    /// The commit the index will serve (peeled for an annotated tag).
    pub commit: String,
    /// When the sync role wrote this tip (its observation of the change).
    pub fetched_at: UnixMillis,
}

/// A repo's persisted reconcile schedule as the lag computation needs it
/// (the `schedule` row; index-lag port A1–A3). Never carries the error
/// text, which can name host details.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct PollFacts {
    /// Start of the last **successful** reconcile (`None`: none yet).
    pub last_poll_at: Option<UnixMillis>,
    /// The scheduler's planned interval (`None`: no row yet).
    pub interval_s: Option<f64>,
    /// Failed reconciles since the last success.
    pub consecutive_failures: u32,
    /// R83 §3.5: the last advertisement taken while the repo's location
    /// was confirmed (`ScheduleRow::confirmed_at`). `None` for a row from
    /// before the column; readers then use `last_poll_at`.
    pub confirmed_at: Option<UnixMillis>,
}

/// Why the code host itself makes a repo unavailable (D37), as the store
/// records it: the facts the adapters' `skip_reconcile` and the policy's
/// hard exclusion read.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HostOff {
    /// `repo.disabled`: Bitbucket DC state not `AVAILABLE`, Azure DevOps
    /// `isDisabled`, GitHub `disabled`, Gerrit `HIDDEN`, Bitbucket Cloud
    /// not git, GitLab repository access disabled.
    Disabled,
    /// No clone URL (Azure DevOps lists such a repo with none).
    NoCloneUrl,
}

/// Why the sync role holds a repo (`repo_sync_hold.cause`, D37, R49).
///
/// R68: the column has no `CHECK`, and a reader that meets a cause it does
/// not know discloses it as host maintenance, so the set is closed here and
/// pinned to the schema version (`store::stored_values`): a new cause needs
/// a store migration.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum SyncHoldCause {
    /// The code host reports the repo in maintenance (Azure DevOps
    /// `isInMaintenance`); the sync role keeps its last tips.
    HostMaintenance,
    /// R49: the repo's advertisement is over a cap (`AdvertCaps`). Its
    /// stored refs keep updating; every new ref is dropped until a run
    /// under the caps. Written and cleared only with a reconcile commit
    /// ([`crate::store::Store::commit_reconcile`]).
    RefCap,
}

impl SyncHoldCause {
    /// The stored value.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::HostMaintenance => "host_maintenance",
            Self::RefCap => "ref_cap",
        }
    }
    pub fn parse(s: &str) -> Option<Self> {
        [Self::HostMaintenance, Self::RefCap]
            .into_iter()
            .find(|c| c.as_str() == s)
    }
}

/// A `repo_sync_hold.cause` as this build reads it (R68 review L1).
///
/// `Unknown` is a cause a newer release wrote. It is not guessed at: a
/// newer cause may derive from refs a reader cannot see, so the serve role
/// discloses it as held with no cause, to readers of the whole repo only.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StoredHoldCause {
    Known(SyncHoldCause),
    Unknown,
}

impl StoredHoldCause {
    pub fn parse(s: &str) -> Self {
        SyncHoldCause::parse(s).map_or(Self::Unknown, Self::Known)
    }
}

/// `repo_sync_hold.cause` of [`SyncHoldCause::HostMaintenance`].
pub const SYNC_HOLD_MAINTENANCE: &str = SyncHoldCause::HostMaintenance.as_str();

/// `repo_sync_hold.cause` of [`SyncHoldCause::RefCap`].
pub const SYNC_HOLD_REF_CAP: &str = SyncHoldCause::RefCap.as_str();

/// One repo of [`Store::ref_state`].
#[derive(Debug, Clone, PartialEq)]
pub struct RepoRefState {
    /// The display id the index serves it under.
    pub repo_id: String,
    pub default_branch: Option<String>,
    pub state: RepoState,
    /// When inventory first saw the repo.
    pub discovered_at: UnixMillis,
    /// Its schedule facts. The store always has them (a repo with no
    /// schedule row was never reconciled); `None` means the source does
    /// not track the schedule, and then no repo-level claim (unfetched,
    /// overdue) is made from it.
    pub poll: Option<PollFacts>,
    /// Stored tips by full ref name.
    pub tips: BTreeMap<String, ObservedTip>,
    /// Dropped refs by full ref name (never also in `tips`).
    pub dropped: BTreeMap<String, DropReason>,
    /// The code host has made it unavailable (D37), if so.
    pub host_off: Option<HostOff>,
    /// The sync role skips it for this cause since this time (D37,
    /// `repo_sync_hold`): its stored content is frozen.
    pub sync_hold: Option<(StoredHoldCause, UnixMillis)>,
    /// A held Gerrit structure can keep new branches unclassed after a
    /// successful poll: when it was first held (`repo_structure_hold.since`,
    /// kept while the hold lasts), if it is.
    pub structure_held_since: Option<UnixMillis>,
    /// R117: branches and tags the last advertisement named in a form
    /// lanternfish cannot store (`repo_unnameable`; 0: none). A count from
    /// the whole advertisement, so it spans refs some readers cannot see.
    pub unnameable: u32,
}

impl Store {
    /// `PRAGMA data_version`: changes whenever **another** connection
    /// commits (the sync role's writer, in this process or another), so a
    /// reader can cache what it derived from [`Store::ref_state`] and
    /// rebuild exactly when the store moved. Read it **before** the state
    /// it guards, so a commit in between only costs a rebuild.
    pub fn data_version(&self) -> Result<i64> {
        Ok(self
            .conn
            .query_row("PRAGMA data_version", [], |r| r.get(0))?)
    }

    /// Every repo's ref state, in one read transaction.
    pub fn ref_state(&self) -> Result<BTreeMap<RepoKey, RepoRefState>> {
        let tx = self.conn.unchecked_transaction()?;
        let mut out: BTreeMap<String, (RepoKey, RepoRefState)> = BTreeMap::new();
        {
            let mut st = tx.prepare(
                "SELECT r.repo_key, r.repo_id, r.default_branch, r.state, r.discovered_at,
                        s.last_poll_at, s.interval_s, COALESCE(s.consecutive_failures, 0),
                        r.disabled, r.clone_url, h.since, s.confirmed_at
                 FROM repo r LEFT JOIN schedule s USING (repo_key)
                 LEFT JOIN repo_structure_hold h USING (repo_key) ORDER BY r.repo_key",
            )?;
            let rows = st.query_map([], |r| {
                Ok((
                    (
                        r.get::<_, String>(0)?,
                        r.get::<_, String>(1)?,
                        r.get::<_, Option<String>>(2)?,
                        r.get::<_, String>(3)?,
                    ),
                    (
                        r.get::<_, i64>(4)?,
                        r.get::<_, Option<i64>>(5)?,
                        r.get::<_, Option<f64>>(6)?,
                        r.get::<_, i64>(7)?,
                    ),
                    (
                        r.get::<_, bool>(8)?,
                        r.get::<_, String>(9)?,
                        r.get::<_, Option<i64>>(10)?,
                        r.get::<_, Option<i64>>(11)?,
                    ),
                ))
            })?;
            for row in rows {
                let (
                    (k, repo_id, default_branch, state),
                    (disc, lp, iv, fails),
                    (dis, url, structure_since, confirmed),
                ) = row?;
                let host_off = if dis {
                    Some(HostOff::Disabled)
                } else if url.is_empty() {
                    Some(HostOff::NoCloneUrl)
                } else {
                    None
                };
                let key = RepoKey::decode(&k)
                    .map_err(|e| StoreError::Corrupt(format!("repo key {k:?}: {e}")))?;
                let state = RepoState::parse(&state)?;
                out.insert(
                    k,
                    (
                        key,
                        RepoRefState {
                            repo_id,
                            default_branch,
                            state,
                            discovered_at: UnixMillis(disc),
                            poll: Some(PollFacts {
                                last_poll_at: lp.map(UnixMillis),
                                interval_s: iv,
                                consecutive_failures: u32::try_from(fails.max(0))
                                    .unwrap_or(u32::MAX),
                                confirmed_at: confirmed.map(UnixMillis),
                            }),
                            tips: BTreeMap::new(),
                            dropped: BTreeMap::new(),
                            host_off,
                            sync_hold: None,
                            structure_held_since: structure_since.map(UnixMillis),
                            unnameable: 0,
                        },
                    ),
                );
            }
        }
        {
            let mut st = tx.prepare(
                "SELECT repo_key, ref_name, oid, peeled, fetched_at FROM ref_tip
                 ORDER BY repo_key, ref_name",
            )?;
            let rows = st.query_map([], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, String>(2)?,
                    r.get::<_, Option<String>>(3)?,
                    r.get::<_, i64>(4)?,
                ))
            })?;
            for row in rows {
                let (k, n, o, p, at) = row?;
                let tip = tip_from_row(n.clone(), o, p)?;
                if let Some((_, r)) = out.get_mut(&k) {
                    r.tips.insert(
                        n,
                        ObservedTip {
                            commit: tip.commit().as_str().to_string(),
                            fetched_at: UnixMillis(at),
                        },
                    );
                }
            }
        }
        {
            let mut st = tx.prepare("SELECT repo_key, cause, since FROM repo_sync_hold")?;
            let rows = st.query_map([], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, i64>(2)?,
                ))
            })?;
            for row in rows {
                let (k, cause, since) = row?;
                if let Some((_, r)) = out.get_mut(&k) {
                    r.sync_hold = Some((StoredHoldCause::parse(&cause), UnixMillis(since)));
                }
            }
        }
        {
            let mut st = tx.prepare("SELECT repo_key, refs FROM repo_unnameable")?;
            let rows = st.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?)))?;
            for row in rows {
                let (k, n) = row?;
                if let Some((_, r)) = out.get_mut(&k) {
                    r.unnameable = u32::try_from(n.max(0)).unwrap_or(u32::MAX);
                }
            }
        }
        {
            let mut st = tx.prepare(
                "SELECT repo_key, ref_name, reason FROM ref_dropped ORDER BY repo_key, ref_name",
            )?;
            let rows = st.query_map(params![], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, String>(2)?,
                ))
            })?;
            for row in rows {
                let (k, n, reason) = row?;
                let reason = DropReason::parse(&reason)
                    .ok_or_else(|| StoreError::Corrupt(format!("drop reason {reason:?}")))?;
                if let Some((_, r)) = out.get_mut(&k)
                    && !r.tips.contains_key(&n)
                {
                    r.dropped.insert(n, reason);
                }
            }
        }
        tx.finish()?;
        Ok(out.into_values().collect())
    }

    /// D37: for each `(repo, ref, commit)`, when the stored tip of that ref
    /// last stopped being `commit` (`ref_tip_left`); `None` when no row is
    /// kept (never recorded, or older than the rows kept). One read
    /// transaction.
    pub fn tip_left_at(&self, q: &[(RepoKey, String, String)]) -> Result<Vec<Option<UnixMillis>>> {
        let tx = self.conn.unchecked_transaction()?;
        let mut out = Vec::with_capacity(q.len());
        {
            let mut st = tx.prepare_cached(
                "SELECT left_at FROM ref_tip_left WHERE repo_key = ?1 AND ref_name = ?2 AND commit_oid = ?3",
            )?;
            for (k, name, commit) in q {
                let at: Option<i64> = st
                    .query_row(params![k.encode(), name, commit], |r| r.get(0))
                    .optional()?;
                out.push(at.map(UnixMillis));
            }
        }
        tx.finish()?;
        Ok(out)
    }
}
