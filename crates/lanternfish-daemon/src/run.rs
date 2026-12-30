//! `lanternfish-daemon run` (design `e2e.md` §2.2, §2.3, §6): the roles
//! of one process.
//!
//! - `sync`: one thread per host (plain git, Gitea/Forgejo, Gerrit, Azure
//!   DevOps, Bitbucket Cloud, GitHub and GitLab in this build; other kinds
//!   are refused, never skipped), outbox drained into the [`Wake`] sinks;
//! - `index`: one thread running the [`Indexer`] on wake-ups, debounce,
//!   max delay and the resync backstop; after each publish it refreshes the
//!   in-process server at once. With `[deps] enabled`, a thread beside it
//!   builds the dependency graph ([`crate::deps_build`]); it is no role:
//!   its failures end nothing. With the setting off again, that thread only
//!   removes what is left in `data_dir/deps/`;
//! - `serve`: the server router with static tokens and
//!   [`SyncedVisibility`], plus the `CURRENT` watcher (the only refresh
//!   path when `index` runs in another process).
//!
//! On a first start the index role waits for every sync host's first
//! round, so a store with tips is never answered from an empty index. The
//! query listener binds at start (event `bound`) and answers every
//! authenticated request `503 not_ready` until a generation is servable
//! (event `listening`, with the generation): on a first start, during a
//! format-mismatch rebuild (`index.on_format_mismatch`, TM-G14) and while
//! the store carries a restore marker (TM-G5). It never answers from a
//! partial index or from an index it cannot open. A role thread that ends
//! or panics ends the process with an error: the supervisor restarts it,
//! and E7 makes that safe.
//!
//! Every process holds a shared lock on `data_dir/.lock` for its life, so
//! `restore` refuses while any of them runs ([`crate::restore`]). A process
//! with the `sync` or `index` role also holds that role's exclusive lock:
//! a second one on the same `data_dir` refuses to start.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc;
use std::sync::{Arc, Condvar, Mutex, OnceLock, RwLock};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use lanternfish_index::refusal::RebuildReason;
use lanternfish_index::scip::publish::Publisher;
use lanternfish_scm::caps::HostKind;
use lanternfish_scm::model::{HostId, UnixMillis};
use lanternfish_scm::store::Store;
use lanternfish_server::clock::{Clock, SystemClock};
use lanternfish_server::core::{Core, CoreConfig};
use lanternfish_server::http::{HttpConfig, not_ready_router, router};
use lanternfish_server::principal::Authenticator;
use lanternfish_server::snapshot::{CurrentSource, Refresh, has_current};
use lanternfish_server::toolset::{Arm, Toolset};
use serde_json::Value;

use crate::config::{AuthMode, Config, FormatMismatch, ListenerKind, LogLevel, Role, Transport};
use crate::deps_build;
use crate::identity::{self, NoResolver};
use crate::indexer::{
    Indexer, IndexerConfig, RunKind, RunOutcome, Wake, backoff, is_format_mismatch,
};
use crate::listen::{self, Listener};
use crate::log;
use crate::oidc::Oidc;
use crate::ops::{self, IndexStatus, OidcStatus, OpsSource};
use crate::perms::StorePermSource;
use crate::scip;
use crate::sync::{HostSync, RoundHooks, run_host_observed};
use crate::visibility::{SyncedConfig, SyncedVisibility};

/// The synced-view settings of a config.
pub fn synced_config(cfg: &Config) -> Result<SyncedConfig> {
    let mut host_max = BTreeMap::new();
    for h in &cfg.hosts {
        if let Some(s) = h.max_staleness_s {
            host_max.insert(
                HostId::new(h.id.clone()).map_err(|e| anyhow::anyhow!("{e}"))?,
                Duration::from_secs(s),
            );
        }
    }
    Ok(SyncedConfig {
        max_staleness: Duration::from_secs(cfg.perms.max_staleness_s),
        host_max_staleness: host_max,
        public_visible_to_all: cfg.perms.public_visible_to_all,
        cache_ttl: Duration::from_secs(cfg.perms.view_cache_ttl_s),
        mirrors_root: cfg.mirrors_root(),
    })
}

/// The serving half, once a generation exists.
struct Serving {
    current: Arc<CurrentSource>,
    /// The background scrub of the served segments (`None`: disabled).
    scrub: Option<lanternfish_index::scrub::Scrubber>,
    perms: Arc<StorePermSource>,
    vis: Arc<SyncedVisibility>,
    core: Arc<Core>,
}

/// What the operator listener reads.
struct Ops {
    graph_writes: Option<Arc<lanternfish_scm::fetch::CommitGraphWrites>>,
    gerrit_hosts: BTreeMap<String, Arc<lanternfish_scm::hosts::gerrit::GerritHost>>,
    gitlab_credentials: BTreeMap<String, Arc<Mutex<crate::gitlab::CredentialStatus>>>,
    bbc_status: BTreeMap<String, Arc<Mutex<crate::bbc::BbcStatus>>>,
    serving: Arc<OnceLock<Serving>>,
    index: Option<Arc<Mutex<IndexState>>>,
    store_path: PathBuf,
    oidc: Option<Arc<Oidc>>,
    /// Refused static bearer tokens (`lf_auth_failures_total{mode="static"}`);
    /// `Some` only in static mode with the serve role.
    static_refused: Option<Arc<AtomicU64>>,
    /// Refusals of enrolled tokens by reason (R124); `Some` only with
    /// `auth.enrollment_key` and the serve role.
    enroll_refused: Option<Arc<crate::enroll::EnrollCounters>>,
    /// Why the query listener answers `not_ready` (serve role only).
    not_ready: Option<Arc<Mutex<Option<&'static str>>>>,
    /// Configured host ids (a restore waits for these to resync).
    hosts: Vec<String>,
    /// Set once the restored store has resynced (or was never restored).
    resynced: AtomicBool,
    /// Since when the clock high-water mark could not be raised.
    mark_failing: Arc<Mutex<Option<Instant>>>,
    /// `max_staleness` per configured host, and the default (seconds).
    staleness: Staleness,
    /// `[index]`'s content rules (what the index role builds under), when
    /// this process runs the index role. A serve-only node has no index
    /// role whose configuration it could compare against: it reports the
    /// served rules alone (review LOW).
    configured_rules: Option<lanternfish_core::SkipRules>,
    /// `[serve.rank]`, when this process has the serve role: shown on
    /// `/readyz` from the start, before a generation is served.
    rank: Option<lanternfish_server::rank::RankConfig>,
    /// The weight version the configured arm ranks with (`r2` on the
    /// default arm, `r1` on every other).
    rank_version: &'static str,
    /// The graph builds of this process: with the index role and `[deps]
    /// enabled` only.
    deps: Option<Arc<Mutex<deps_build::DepsStatus>>>,
    /// The counters of `[scip]`: with the index role and a store only.
    scip: Option<scip::SharedStatus>,
}

/// `max_staleness` per configured host, and the default for the rest
/// (seconds).
#[derive(Debug, Clone)]
struct Staleness {
    hosts: BTreeMap<String, u64>,
    default: u64,
}

impl Staleness {
    fn of(cfg: &Config) -> Self {
        Staleness {
            hosts: cfg
                .hosts
                .iter()
                .map(|h| (h.id.clone(), cfg.max_staleness_s(&h.id)))
                .collect(),
            default: cfg.perms.max_staleness_s,
        }
    }
}

/// Per host in the store, its permission freshness at `now` (F2), judged
/// at the same instant as `evaluate`: `now` raised to the store's clock
/// high-water mark (review L-iii). An error when the store cannot report
/// it (R151): the callers say so rather than report nothing.
fn perm_freshness(
    store_path: &std::path::Path,
    st: &Staleness,
    now: UnixMillis,
) -> Result<Vec<ops::PermFreshness>> {
    let store = Store::open_read_only(store_path)?;
    let rows = store.perm_freshness()?;
    let now = now.max(store.clock_high_water()?.unwrap_or(now));
    let age = |t: Option<UnixMillis>| t.map(|t| (now.0.saturating_sub(t.0).max(0) / 1000) as u64);
    Ok(rows
        .into_iter()
        .map(|(h, f)| {
            let host = h.as_str().to_string();
            let configured = st.hosts.get(&host).copied();
            let max_staleness_s = configured.unwrap_or(st.default);
            // Honoured: not older than max_staleness (review L-b).
            let floor = now.0.saturating_sub(max_staleness_s as i64 * 1000);
            let aged: std::collections::BTreeSet<&str> = f
                .repo_evidence
                .iter()
                .filter(|(_, t)| t.0 < floor)
                .map(|(r, _)| r.as_str())
                .collect();
            let honoured = f
                .repo_evidence
                .iter()
                .map(|(_, t)| *t)
                .filter(|t| t.0 >= floor)
                .min();
            // R149: none honoured, but some read: the newest's age,
            // so the gauge keeps counting while every repo is refused.
            let stale = if honoured.is_none() {
                f.repo_evidence.iter().map(|(_, t)| *t).max()
            } else {
                None
            };
            ops::PermFreshness {
                configured: configured.is_some(),
                max_staleness_s,
                sweep_age_s: age(f.last_repo_sweep),
                evidence_age_s: age(honoured),
                stale_evidence_age_s: age(stale),
                evidence_aged_out: aged.len() as u64,
                sync_heartbeat_age_s: age(f.sync_heartbeat),
                host,
            }
        })
        .collect())
}

/// R151: one step of the `perm_freshness_unreadable` log. `warned` holds
/// when it was last warned about (seconds), while the read keeps failing.
/// The event to log: the warning on the first failure and every
/// [`ops::SWEEP_WARN_REPEAT_S`] while it lasts, `perm_freshness_readable`
/// once the read works again.
fn unreadable_step(warned: &mut Option<u64>, failed: bool, now_s: u64) -> Option<&'static str> {
    if failed {
        let due = warned.is_none_or(|t| now_s.saturating_sub(t) >= ops::SWEEP_WARN_REPEAT_S);
        if due {
            *warned = Some(now_s);
            return Some("perm_freshness_unreadable");
        }
        None
    } else {
        warned.take().map(|_| "perm_freshness_readable")
    }
}

/// What this process may raise the store's clock high-water mark to
/// (review L1, M-A), or `None` for no raise:
///
/// - a store with no mark yet: the wall clock `wall` (its first raise);
/// - a process's first read of an existing mark (`last` is `None`):
///   nothing, it only notes the mark;
/// - otherwise `min(wall, r + elapsed)`, where `r` is the mark this
///   process last read or wrote and `elapsed` the monotonic time since,
///   when that exceeds the current `mark`.
///
/// No multiplier and no slack: every raise is an earlier reading of the
/// mark plus the real time since it, so however many processes raise it,
/// on however fast a clock, the mark never gets further ahead of real
/// time than it was at its first raise. The price: the mark falls behind
/// real time by every period no process runs (downtime), weakening the
/// stepped-back-clock protection by that much, never granting anything;
/// `reset-clock-mark` puts it back at the wall clock.
fn high_water_candidate(
    mark: Option<UnixMillis>,
    wall: UnixMillis,
    last: Option<(UnixMillis, Duration)>,
) -> Option<UnixMillis> {
    let Some(m) = mark else {
        return Some(wall);
    };
    let (r, elapsed) = last?;
    let c = wall
        .0
        .min(r.0.saturating_add(elapsed.as_millis().min(i64::MAX as u128) as i64));
    (c > m.0).then_some(UnixMillis(c))
}

/// Raise the clock high-water mark from this process's clocks; returns the
/// mark after the raise.
fn raise_high_water(
    store_path: &std::path::Path,
    last: &mut Option<(UnixMillis, Instant)>,
) -> Result<Option<UnixMillis>> {
    let mut st = Store::open(store_path)?;
    let mark = st.clock_high_water()?;
    let c = high_water_candidate(mark, UnixMillis::now(), last.map(|(r, t)| (r, t.elapsed())));
    if let Some(c) = c {
        st.raise_clock_high_water(c)?;
    }
    let now = st.clock_high_water()?;
    // The read is taken before the instant: conservative.
    *last = now.map(|m| (m, Instant::now()));
    Ok(now)
}

/// [`raise_high_water`], and `failing` keeps when raises began to fail
/// (`None` again after one that works), for `/readyz` and `/metrics`.
fn raise_high_water_noted(
    store_path: &std::path::Path,
    last: &mut Option<(UnixMillis, Instant)>,
    failing: &Mutex<Option<Instant>>,
) -> Result<Option<UnixMillis>> {
    let r = raise_high_water(store_path, last);
    let mut since = failing.lock().unwrap_or_else(|e| e.into_inner());
    *since = match &r {
        Ok(_) => None,
        Err(_) => since.or_else(|| Some(Instant::now())),
    };
    r
}

/// Seconds the wall clock is behind the clock high-water mark (0 when not
/// behind; `None`: no mark yet) (review M-A).
fn clock_behind_mark_s(mark: Option<UnixMillis>, wall: UnixMillis) -> Option<u64> {
    mark.map(|m| (m.0.saturating_sub(wall.0).max(0) / 1000) as u64)
}

/// `lf_outbox_pending` and `lf_outbox_held` (R68): read per scrape, like
/// the other store gauges, through a read-only open (`Store::outbox_counts`
/// states the cost). `None` (the gauges absent) when the store does not
/// read.
fn outbox_status(path: &std::path::Path) -> Option<lanternfish_scm::store::OutboxCounts> {
    Store::open_read_only(path).ok()?.outbox_counts().ok()
}

/// Seconds the clock high-water mark trails the wall clock (0 when it
/// does not; `None`: no mark yet) (review L-i): downtime and a restored
/// backup's age, during which a clock stepped back goes unseen.
fn clock_mark_lag_s(mark: Option<UnixMillis>, wall: UnixMillis) -> Option<u64> {
    mark.map(|m| (wall.0.saturating_sub(m.0).max(0) / 1000) as u64)
}

/// Past this many seconds behind the mark, every freshness check warns
/// **[T]** (review M-A).
const CLOCK_BEHIND_WARN_S: u64 = 300;

/// The `clock_behind_mark` warning, past [`CLOCK_BEHIND_WARN_S`].
fn clock_behind_warning(behind_s: u64) -> Option<String> {
    (behind_s > CLOCK_BEHIND_WARN_S).then(|| {
        format!(
            "this host's clock is {behind_s} s behind the store's clock high-water mark; \
             permission evidence, grant expiry and link expiry are judged at the mark, \
             not at this clock, so that a clock stepped back cannot revive stale or \
             expired access; evidence newer than the clock but older than the mark by \
             more than max_staleness is refused. Fix this host's clock; if the mark \
             itself is wrong (set by a clock that ran fast), stop every lanternfish \
             process on the data_dir and run `lanternfish-daemon reset-clock-mark \
             --config <file>` only when the clock is known correct: it re-opens the \
             stepped-back-clock window once"
        )
    })
}

/// Seconds between freshness checks for the warning log **[T]**.
const FRESHNESS_CHECK_S: u64 = 60;

/// Raise the store's clock high-water mark (review L1), then log
/// `perm_sweep_stale` (warn) once a host's last successful permission
/// sweep passes [`ops::SWEEP_WARN_FRACTION`] of its `max_staleness`, and
/// hourly while it lasts (F2, perm-freshness). Every process runs it: the
/// sync role's own, and a serve-only one that would otherwise only see
/// refusals.
fn freshness_watch(
    store_path: PathBuf,
    st: Staleness,
    mark_failing: Arc<Mutex<Option<Instant>>>,
    stop: Arc<AtomicBool>,
) {
    let mut warned = BTreeMap::new();
    let mut unreadable = None;
    let mut raised = None;
    let mut first = true;
    while !stop.load(Ordering::SeqCst) {
        // The clock high-water mark (review L1); a failure only leaves the
        // mark where it is (the protection weakens, nothing is granted).
        let now = UnixMillis::now();
        match raise_high_water_noted(&store_path, &mut raised, &mark_failing) {
            Ok(mark) => {
                let behind = clock_behind_mark_s(mark, now);
                if first {
                    log::event(
                        LogLevel::Info,
                        "perms",
                        "clock_high_water",
                        &[
                            ("mark_ms", Value::from(mark.map(|m| m.0))),
                            ("wall_ms", Value::from(now.0)),
                            ("clock_behind_mark_s", Value::from(behind)),
                            ("clock_mark_lag_s", Value::from(clock_mark_lag_s(mark, now))),
                        ],
                    );
                }
                if let Some(msg) = behind.and_then(clock_behind_warning) {
                    log::event(
                        LogLevel::Warn,
                        "perms",
                        "clock_behind_mark",
                        &[
                            ("clock_behind_mark_s", Value::from(behind)),
                            ("message", Value::from(msg)),
                        ],
                    );
                }
            }
            Err(e) => log::event(
                LogLevel::Warn,
                "perms",
                "clock_high_water_failed",
                &[("error", Value::from(e.to_string()))],
            ),
        }
        first = false;
        let now_s = (now.0 / 1000).max(0) as u64;
        let report = perm_freshness(&store_path, &st, now);
        // R151: a read that fails says so, rather than warn about nothing.
        let error = report.as_ref().err().map(|e| format!("{e:#}"));
        if let Some(event) = unreadable_step(&mut unreadable, error.is_some(), now_s) {
            let (level, fields) = match &error {
                Some(e) => (
                    LogLevel::Warn,
                    vec![
                        ("error", Value::from(e.as_str())),
                        (
                            "action",
                            Value::from(
                                "check the store's health; the permission freshness figures are unknown until it reports again",
                            ),
                        ),
                    ],
                ),
                None => (LogLevel::Info, vec![]),
            };
            log::event(level, "perms", event, &fields);
        }
        if let Ok(report) = report {
            for (event, f) in ops::freshness_warnings(&mut warned, &report, now_s) {
                let level = if event == "perm_sweep_stale" || event == "perm_evidence_aged_out" {
                    LogLevel::Warn
                } else {
                    LogLevel::Info
                };
                log::event(
                    level,
                    "perms",
                    event,
                    &[
                        ("host", Value::from(f.host.as_str())),
                        ("sweep_age_s", Value::from(f.sweep_age_s)),
                        ("evidence_age_s", Value::from(f.evidence_age_s)),
                        ("evidence_aged_out", Value::from(f.evidence_aged_out)),
                        ("reason", Value::from(f.warning_reason())),
                        ("max_staleness_s", Value::from(f.max_staleness_s)),
                        ("sync_heartbeat_age_s", Value::from(f.sync_heartbeat_age_s)),
                    ],
                );
            }
        }
        crate::sync::sleep_unless(&stop, Duration::from_secs(FRESHNESS_CHECK_S));
    }
}

/// How long the index lock may stay busy, run after run, before `/readyz`
/// shows the index role failing with reason `index_lock_held`. Busy runs
/// stay out of the failure backoff either way.
pub const LOCK_HELD_FAILING: Duration = Duration::from_secs(600);

/// `/readyz` `serve.not_ready` from the listener's own state and the
/// in-process index role's (R125): `waiting` becomes `disk_floor` while
/// that role cannot build for lack of disk.
fn not_ready_reason(
    r: Option<&'static str>,
    rebuilding: bool,
    disk_floor: bool,
) -> Option<&'static str> {
    match r {
        Some(_) if rebuilding => Some("rebuilding"),
        Some("waiting") if disk_floor => Some("disk_floor"),
        r => r,
    }
}

impl IndexState {
    /// Ends an open disk-floor episode for a run that ended with
    /// `outcome` (`None`: skipped, the episode stays open): its start, its
    /// skips and the outcome, once per episode (R158).
    fn end_disk_floor_episode(
        &mut self,
        outcome: Option<&'static str>,
    ) -> Option<(Instant, u64, &'static str)> {
        let outcome = outcome?;
        let skips = std::mem::take(&mut self.disk_floor_skips);
        self.disk_floor_since
            .take()
            .map(|since| (since, skips, outcome))
    }

    /// The operator view at `now`: a run error's `failing_since`, or a lock
    /// busy for at least [`LOCK_HELD_FAILING`], whichever began first.
    fn snapshot(&self, now: Instant) -> IndexStatus {
        let mut s = self.status.clone();
        let held = self
            .lock_busy_since
            .filter(|t| now.saturating_duration_since(*t) >= LOCK_HELD_FAILING);
        let (since, reason) = match (self.failing_since, held) {
            // A run skipped for the disk floor names itself from the first
            // skip: nothing else clears it (R125).
            _ if self.disk_floor_since.is_some() => {
                let d = self.disk_floor_since;
                (
                    self.failing_since.into_iter().chain(d).min(),
                    Some("disk_floor"),
                )
            }
            (Some(f), Some(h)) if h < f => (Some(h), Some("index_lock_held")),
            (Some(f), _) => (Some(f), None),
            (None, Some(h)) => (Some(h), Some("index_lock_held")),
            (None, None) => (None, None),
        };
        s.failing_s = since.map(|t| now.saturating_duration_since(t).as_secs());
        s.failing_reason = reason;
        s
    }
}

/// How an index run ended, as `disk_floor_cleared` names it (R158);
/// `None` for a run skipped for the disk floor, which keeps the episode
/// open. `mismatch`: the run's error is a format mismatch of the served
/// generation, after which the loop moves the index aside and rebuilds.
fn run_outcome(r: &Result<RunOutcome>, mismatch: bool) -> Option<&'static str> {
    match r {
        Ok(RunOutcome::DiskFloor { .. }) => None,
        Ok(RunOutcome::Published { .. }) => Some("published"),
        Ok(RunOutcome::Unchanged { .. }) => Some("unchanged"),
        Ok(RunOutcome::NavInfra { .. }) => Some("nav_infrastructure"),
        Err(_) if mismatch => Some("format_mismatch"),
        Err(e) if crate::indexer::is_lock_busy(e) => Some("lock_busy"),
        Err(_) => Some("failed"),
    }
}

/// The index role's state, shared with the operator listener.
#[derive(Debug, Default)]
struct IndexState {
    status: IndexStatus,
    failing_since: Option<Instant>,
    /// When the index lock first stayed busy, through runs that were all
    /// `lock_busy`; cleared by any other outcome.
    lock_busy_since: Option<Instant>,
    /// When runs first began to be skipped for the disk floor (R125);
    /// cleared by any run that is not, which logs `disk_floor_cleared`
    /// (R158).
    disk_floor_since: Option<Instant>,
    /// Runs skipped for the disk floor in the current episode (R158).
    disk_floor_skips: u64,
    /// The index was moved aside (format mismatch) and no generation is
    /// published since.
    rebuilding: bool,
}

impl OpsSource for Ops {
    fn commit_graph_writes(&self) -> Option<(u64, u64)> {
        self.graph_writes.as_ref().map(|writes| writes.counts())
    }

    fn gerrit_reach_walks(&self) -> Vec<(String, u64)> {
        self.gerrit_hosts
            .iter()
            .map(|(id, host)| (id.clone(), host.reach_walks_total()))
            .collect()
    }

    fn structure_hold_counts(&self) -> Option<BTreeMap<String, BTreeMap<String, u64>>> {
        Store::open_read_only(&self.store_path)
            .ok()?
            .structure_hold_counts()
            .ok()
    }

    fn gitlab_token_days_left(&self) -> Vec<(String, Option<i64>)> {
        let now = UnixMillis::now();
        self.gitlab_credentials
            .iter()
            .map(|(host, status)| {
                (
                    host.clone(),
                    status.lock().expect("credential").days_left(now),
                )
            })
            .collect()
    }

    fn deps_status(&self) -> Option<deps_build::DepsStatus> {
        let st = self.deps.as_ref()?;
        Some(st.lock().unwrap_or_else(|e| e.into_inner()).clone())
    }

    fn scip_status(&self) -> Option<scip::ScipStatus> {
        let status = self.scip.as_ref()?;
        Some(status.lock().unwrap_or_else(|e| e.into_inner()).clone())
    }

    fn bbc_status(&self) -> Vec<ops::BbcOps> {
        self.bbc_status
            .iter()
            .map(|(host, st)| st.lock().expect("bbc status").ops(host))
            .collect()
    }

    fn rank_status(&self) -> Option<ops::RankStatus> {
        let cfg = self.rank.as_ref()?;
        // Counted by the serving core; nothing is served before it exists.
        let served = self
            .serving
            .get()
            .map(|s| s.core.rank_served())
            .unwrap_or_default();
        Some(ops::RankStatus {
            enabled: cfg.enabled,
            profile: cfg.profile.as_str(),
            version: self.rank_version,
            served_open: served.open,
            served_strict: served.strict,
        })
    }
    fn tool_metrics_text(&self) -> Option<String> {
        // Counted from the first served generation on; while not ready no
        // tool runs, so there is nothing to render.
        self.serving.get().map(|s| s.core.tool_metrics().render())
    }
    fn serving_generation(&self) -> Option<u64> {
        self.serving.get().map(|s| s.current.generation())
    }
    fn store_ok(&self) -> bool {
        // R152: not only the epoch: every view decodes the host rows
        // (`Store::perm_facts`), so a row this build cannot read fails
        // every uncached query; readiness says so. A bool: the error can
        // name a row.
        match self.serving.get() {
            Some(s) => s.perms.probe().is_ok(),
            None => Store::open(&self.store_path).is_ok_and(|st| st.perm_probe().is_ok()),
        }
    }
    fn perm_stats(&self) -> (u64, u64, u64) {
        self.serving.get().map_or((0, 0, 0), |s| s.vis.stats())
    }
    fn content_rules_status(&self) -> Option<crate::ops::ContentRulesStatus> {
        let s = self.serving.get()?;
        let snap = lanternfish_server::snapshot::SnapshotSource::current(s.current.as_ref());
        let deferred = self.index.as_ref().and_then(|i| {
            i.lock()
                .unwrap_or_else(|e| e.into_inner())
                .status
                .rules_rebuild_deferred
        });
        Some(crate::ops::ContentRulesStatus::of(
            snap.content_rules(),
            self.configured_rules.as_ref(),
            deferred,
        ))
    }
    fn refresh_failing_s(&self) -> Option<u64> {
        self.serving.get().and_then(|s| {
            s.core
                .refresh_failing_since()
                .and_then(|t| t.elapsed().ok())
                .map(|d| d.as_secs())
        })
    }
    fn verify_status(&self) -> Option<crate::ops::VerifyStatus> {
        let s = self.serving.get()?;
        let cache = s.current.scrub_source();
        let scrub = s.scrub.as_ref().map(|x| x.stats());
        Some(crate::ops::VerifyStatus {
            mode: cache.content_verify().as_str(),
            totals: cache.verify_totals(),
            scrub_enabled: scrub.is_some(),
            scrub_passes: scrub.as_ref().map_or(0, |x| x.passes),
            last_full_scrub_unix_s: scrub
                .and_then(|x| x.last_full_pass)
                .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                .map(|d| d.as_secs()),
        })
    }
    fn index_status(&self) -> Option<IndexStatus> {
        let st = self
            .index
            .as_ref()?
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        Some(st.snapshot(Instant::now()))
    }
    fn serve_not_ready(&self) -> Option<&'static str> {
        let n = self.not_ready.as_ref()?;
        let r = *n.lock().unwrap_or_else(|e| e.into_inner());
        // In-process index role: its rebuild, or the disk floor that
        // stops it building at all, is the reason.
        let (rebuilding, disk_floor) = self.index.as_ref().map_or((false, false), |i| {
            let i = i.lock().unwrap_or_else(|e| e.into_inner());
            (i.rebuilding, i.disk_floor_since.is_some())
        });
        not_ready_reason(r, rebuilding, disk_floor)
    }
    fn perm_restored(&self) -> bool {
        if self.resynced.load(Ordering::SeqCst) {
            return false;
        }
        let st = match Store::open_read_only(&self.store_path) {
            Ok(s) => s.restore_status(),
            // A marked store is restored and not reset yet.
            Err(lanternfish_scm::store::StoreError::RestorePending) => return true,
            // Not readable: store_ok says so.
            Err(_) => return false,
        };
        match st {
            Ok(None) => {
                self.resynced.store(true, Ordering::SeqCst);
                false
            }
            Ok(Some(st)) => {
                let done = crate::restore::resynced(&st, &self.hosts);
                if done {
                    self.resynced.store(true, Ordering::SeqCst);
                }
                !done
            }
            Err(_) => true,
        }
    }
    fn perm_freshness(&self) -> Option<Vec<ops::PermFreshness>> {
        perm_freshness(&self.store_path, &self.staleness, UnixMillis::now()).ok()
    }
    fn configured_hosts(&self) -> Vec<String> {
        self.hosts.clone()
    }
    fn clock_behind_mark_s(&self) -> Option<u64> {
        let mark = Store::open_read_only(&self.store_path)
            .ok()?
            .clock_high_water()
            .ok()?;
        clock_behind_mark_s(mark, UnixMillis::now())
    }
    fn clock_mark_lag_s(&self) -> Option<u64> {
        let mark = Store::open_read_only(&self.store_path)
            .ok()?
            .clock_high_water()
            .ok()?;
        clock_mark_lag_s(mark, UnixMillis::now())
    }
    fn clock_mark_failing_s(&self) -> Option<u64> {
        let since = *self.mark_failing.lock().unwrap_or_else(|e| e.into_inner());
        since.map(|t| t.elapsed().as_secs())
    }
    fn outbox_status(&self) -> Option<lanternfish_scm::store::OutboxCounts> {
        outbox_status(&self.store_path)
    }
    fn sync_status(&self) -> Option<(u64, u64)> {
        let repos = Store::open_read_only(&self.store_path)
            .ok()?
            .sync_errors()
            .ok()?
            .len() as u64;
        Some((
            crate::sync::OBJECT_CHECK_FAILURES.load(Ordering::Relaxed),
            repos,
        ))
    }
    fn static_auth_refused(&self) -> Option<u64> {
        self.static_refused
            .as_ref()
            .map(|c| c.load(Ordering::Relaxed))
    }
    fn enrolled_auth_refused(&self) -> Option<[(&'static str, u64); 4]> {
        self.enroll_refused.as_ref().map(|c| c.snapshot())
    }
    fn oidc_status(&self) -> Option<OidcStatus> {
        let o = self.oidc.as_ref()?;
        let (state, age, keys) = o.cache.status();
        let c = &o.cache.counters;
        let l = &o.link_counters;
        Some(OidcStatus {
            state: state.as_str(),
            jwks_age_s: age.map(|a| a.as_secs()),
            keys: keys as u64,
            failures: o
                .auth
                .counters
                .failures()
                .into_iter()
                .map(|(r, n)| (r.as_str(), n))
                .collect(),
            accepted: o.auth.counters.accepted.load(Ordering::Relaxed),
            refresh_ok: c.refresh_ok.load(Ordering::Relaxed),
            refresh_failed: c.refresh_failed.load(Ordering::Relaxed),
            link_writes: l.writes.load(Ordering::Relaxed),
            link_conflicts: l.conflicts.load(Ordering::Relaxed),
            links_expired: l.expired.load(Ordering::Relaxed),
            ui_login: o
                .code_flow
                .as_ref()
                .map(|c| c.counters.snapshot())
                .unwrap_or_default(),
            ui_login_bound_full: o
                .code_flow
                .as_ref()
                .map_or(0, |c| c.counters.bound_full.load(Ordering::Relaxed)),
            ui_reprompt: o
                .code_flow
                .as_ref()
                .map(|c| c.counters.reprompt())
                .unwrap_or_default(),
            ui_id_token_not_kept: o
                .code_flow
                .as_ref()
                .map_or(0, |c| c.counters.id_token_not_kept.load(Ordering::Relaxed)),
            reusable_login: o
                .auth
                .counters
                .reusable_logins()
                .into_iter()
                .map(|(c, n)| (c.as_str(), n))
                .collect(),
        })
    }
}

/// Counts the sync hosts that finished their first round.
struct FirstRound {
    left: Mutex<usize>,
    cv: Condvar,
}

impl FirstRound {
    fn new(n: usize) -> Self {
        FirstRound {
            left: Mutex::new(n),
            cv: Condvar::new(),
        }
    }
    fn done(&self) {
        let mut l = self.left.lock().unwrap_or_else(|e| e.into_inner());
        *l = l.saturating_sub(1);
        self.cv.notify_all();
    }
    fn is_done(&self) -> bool {
        *self.left.lock().unwrap_or_else(|e| e.into_inner()) == 0
    }
    fn release(&self) {
        *self.left.lock().unwrap_or_else(|e| e.into_inner()) = 0;
        self.cv.notify_all();
    }
    /// Block until every host is done (`true`) or the process stops.
    fn wait(&self, wake: &Wake) -> bool {
        let mut l = self.left.lock().unwrap_or_else(|e| e.into_inner());
        while *l > 0 {
            if wake.stopped() {
                return false;
            }
            l = self
                .cv
                .wait_timeout(l, Duration::from_millis(100))
                .unwrap_or_else(|e| e.into_inner())
                .0;
        }
        !wake.stopped()
    }
}

/// Role threads report their end here.
type Died = mpsc::Sender<String>;

/// How long a stopping daemon waits for its sync threads to finish their
/// current step and save their budgets (R112 review M1) **[T]**.
pub const SYNC_STOP_WAIT: Duration = Duration::from_secs(10);

/// What is left of [`SYNC_STOP_WAIT`] for the thread of the graph builds,
/// `elapsed` after the stop began: it shares the bound of the sync threads.
fn deps_stop_wait(elapsed: Duration) -> Duration {
    SYNC_STOP_WAIT.saturating_sub(elapsed)
}

/// The sync threads still running (R112 review M1): a stop waits for them,
/// so each one's final budget save lands before the process exits.
#[derive(Debug, Default)]
pub struct Running {
    n: Mutex<usize>,
    cv: Condvar,
}

/// Held by a running thread; its drop (a return, an error or a panic)
/// counts the thread out.
#[derive(Debug)]
pub struct RunningGuard(Arc<Running>);

impl Running {
    pub fn enter(self: &Arc<Self>) -> RunningGuard {
        *self
            .n
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) += 1;
        RunningGuard(self.clone())
    }

    /// Wait until no thread runs, up to `max`; whether none does.
    pub fn wait_idle(&self, max: Duration) -> bool {
        let n = self
            .n
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let (n, _) = self
            .cv
            .wait_timeout_while(n, max, |n| *n > 0)
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        *n == 0
    }
}

impl Drop for RunningGuard {
    fn drop(&mut self) {
        let mut n = self
            .0
            .n
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        *n = n.saturating_sub(1);
        self.0.cv.notify_all();
    }
}

#[cfg(test)]
mod running_tests {
    use super::*;

    /// R112 review M1: a stop waits for a running sync thread, up to its
    /// bound, and goes on once the thread is counted out, however it ends.
    #[test]
    fn a_stop_waits_for_the_sync_threads() {
        let r = Arc::new(Running::default());
        assert!(r.wait_idle(Duration::ZERO));
        let g = r.enter();
        assert!(!r.wait_idle(Duration::from_millis(20)), "a thread runs");
        let r2 = r.clone();
        let t = std::thread::spawn(move || {
            let _g = g;
            std::thread::sleep(Duration::from_millis(50));
            panic!("a sync thread that dies still counts out");
        });
        assert!(r2.wait_idle(Duration::from_secs(10)));
        assert!(t.join().is_err());
    }

    /// A stop takes 10 s at most, and the thread of the graph builds gets
    /// only what the sync threads left of them.
    #[test]
    fn a_stop_waits_ten_seconds_in_all() {
        let s = Duration::from_secs;
        assert_eq!(SYNC_STOP_WAIT, s(10));
        for (elapsed, left) in [(0, 10), (4, 6), (10, 0), (11, 0)] {
            assert_eq!(deps_stop_wait(s(elapsed)), s(left), "{elapsed}");
        }
    }

    /// With the setting off there is a thread only when something of the
    /// program's is left.
    #[test]
    fn no_deps_thread_without_need() {
        let tmp = tempfile::tempdir().unwrap();
        let cfg = Config::parse(&format!(
            "data_dir = {:?}\nroles = [\"index\"]\n[serve]\nlisten = \"127.0.0.1:0\"\n\
             [auth]\nmode = \"static\"\nstatic_tokens = \"/nonexistent\"\n",
            tmp.path()
        ))
        .unwrap();
        let deps = cfg.deps_dir();
        assert!(DepsThread::start(&cfg).unwrap().is_none());
        std::fs::create_dir(&deps).unwrap();
        std::fs::write(deps.join("CURRENT"), "theirs").unwrap();
        assert!(DepsThread::start(&cfg).unwrap().is_none());
        std::fs::write(deps.join("lock"), deps_build::LOCK_MARK).unwrap();
        let t = DepsThread::start(&cfg).unwrap().expect("a thread");
        assert!(t.running.wait_idle(Duration::from_secs(60)));
        assert!(!deps.exists());
    }
}

fn spawn_role(name: String, died: Died, f: impl FnOnce() -> Result<()> + Send + 'static) {
    let n = name.clone();
    let died2 = died.clone();
    let spawned = std::thread::Builder::new().name(name).spawn(move || {
        let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(f));
        let why = match r {
            Ok(Ok(())) => "stopped".to_string(),
            Ok(Err(e)) => format!("{e:#}"),
            Err(_) => "panicked".to_string(),
        };
        let _ = died.send(format!("{n}: {why}"));
    });
    if let Err(e) = spawned {
        let _ = died2.send(format!("spawning a role thread: {e}"));
    }
}

/// R74 Track A F9: `check-config`'s warning for a Bitbucket Cloud
/// `max_staleness_s` at or below the revocation bound's fixed floor, at
/// every start of the sync role too (`bbc_max_staleness_below_floor`,
/// warn), so an operator who skips `check-config` still has a line.
pub fn log_bbc_floor_warnings(cfg: &Config) {
    for w in crate::config::bbc_floor_warnings(cfg) {
        log::event(
            LogLevel::Warn,
            "sync",
            "bbc_max_staleness_below_floor",
            &[("detail", Value::from(w))],
        );
    }
}

/// Run until SIGINT/SIGTERM, or until a role thread ends.
pub fn run(cfg: Config) -> Result<()> {
    // The log file first (R86), so every line of this run lands in it;
    // and a SIGHUP from its rotator must not end the process before the
    // runtime's handler is in place.
    log::hold_sighup()?;
    if let Some(f) = &cfg.log.file {
        log::redirect(f).context("log.file")?;
    }
    log::init(cfg.log.format, cfg.log.level);
    // The cause of an `internal` answer (R67): fixed fields only, bounded
    // (`lanternfish_server::oplog`).
    lanternfish_server::oplog::set_sink(Box::new(|l| {
        let mut f = vec![
            ("site", Value::from(l.site)),
            ("kind", Value::from(l.kind)),
            ("suppressed", Value::from(l.suppressed)),
        ];
        if let Some(t) = &l.text {
            f.push(("text", Value::from(t.as_str())));
        }
        log::event(LogLevel::Warn, "serve", "internal_error", &f);
    }));
    // A binary from a build with test targets (review LOW 4): loud, in the
    // configured log format.
    if let Some(w) = lanternfish_index::update::test_seams_warning("lanternfish-daemon") {
        log::event(
            LogLevel::Warn,
            "daemon",
            "test_seams_build",
            &[("warning", Value::from(w))],
        );
    }
    // data_dir (created 0700 when absent) and git, before anything is
    // opened (TM-G7, TM-G9).
    let git = crate::preflight::prepare_and_git_version(&cfg)?;
    // R160: which git was selected and why (env, path or homebrew).
    log::event(
        LogLevel::Info,
        "daemon",
        "git_selected",
        &[
            ("path", Value::from(git.path.display().to_string())),
            (
                "version",
                Value::from(format!("{}.{}", git.version.0, git.version.1)),
            ),
            ("source", Value::from(git.source.as_str())),
        ],
    );
    let git_version = git.version;
    // Held for the life of the process: `restore` refuses while it is.
    let _lock = crate::restore::lock_data_dir(&cfg.data_dir, crate::restore::LockMode::Shared)?;
    let roles = cfg.roles.clone();
    let has = |r: Role| roles.contains(&r);
    // One process per data_dir for each writing role (F3), taken before
    // the store is opened or the config applied.
    let mut role_locks = Vec::new();
    for (r, name) in [(Role::Sync, "sync"), (Role::Index, "index")] {
        if has(r) {
            role_locks.push(crate::restore::lock_role(&cfg.data_dir, name)?);
        }
    }
    // The pid file (R86) only once this process holds its locks: a second
    // daemon refused by them never overwrites the first one's pid.
    let _pid_file = cfg
        .log
        .pid_file
        .as_deref()
        .map(|p| log::PidFile::create_avoiding(p, log::log_file_id()))
        .transpose()
        .context("log.pid_file")?;
    if has(Role::Sync) {
        for h in &cfg.hosts {
            if !matches!(
                h.host_kind(),
                Some(
                    HostKind::PlainGit
                        | HostKind::Gitea
                        | HostKind::Forgejo
                        | HostKind::Gerrit
                        | HostKind::AdoServices
                        | HostKind::AdoServer
                        | HostKind::Bbc
                        | HostKind::GitHub
                        | HostKind::GitLab
                )
            ) {
                bail!(
                    "host {}: the sync role of this build runs plain_git, gitea, forgejo, \
                     gerrit, ado, bbc, github and gitlab hosts (kind {:?} is not available in \
                     this build yet)",
                    h.id,
                    h.kind
                );
            }
        }
        log_bbc_floor_warnings(&cfg);
    }

    // The enrollment key (R124), read once: static mode only (check-config
    // refuses it elsewhere).
    let stop_for_trial = Arc::new(AtomicBool::new(false));
    let enroll_key = match cfg.auth.mode {
        AuthMode::Static => cfg.enrollment_key()?,
        AuthMode::Oidc => None,
    };
    // Config → store (hosts; with the sync role also operator links and
    // config grants whose repos the store knows; the sync role applies the
    // rest after inventory).
    {
        let mut store = Store::open(&cfg.store_path())
            .with_context(|| format!("opening {}", cfg.store_path().display()))?;
        // A restored store (by `restore` or a hand copy) was reset by this
        // open, before the config's links and grants are applied (TM-G5).
        if let Some(r) = store.reset_on_open() {
            log::event(
                LogLevel::Warn,
                "run",
                "store_restored",
                &[
                    ("repos_reset", Value::from(r.repos)),
                    ("snapshots_retired", Value::from(r.snapshots)),
                    ("idp_links_deleted", Value::from(r.idp_links)),
                    ("acl_epoch", Value::from(r.epoch)),
                    ("backup_epoch", Value::from(r.marker.epoch)),
                ],
            );
        }
        // Said here, once: `/readyz` is asked again and again. The key
        // alone, since the value is nothing this program wrote.
        if let Some(key) = store.unreadable_restore_floor()? {
            log::event(
                LogLevel::Warn,
                "run",
                "restore_floor_unreadable",
                &[
                    ("key", Value::from(key)),
                    (
                        "effect",
                        Value::from(
                            "no sweep counts as run since the restore, so /readyz stays at 503; \
                             restore the store again",
                        ),
                    ),
                ],
            );
        }
        // Only the sync role writes the config's links and grants (review
        // M3): a serve- or index-only replica started with an older config
        // must not write back what the operator removed. Others register
        // hosts (no access) and expire IdP links (narrowing) only.
        if has(Role::Sync) {
            let a = identity::apply_with(
                &mut store,
                &cfg,
                &NoResolver,
                enroll_key.as_ref(),
                UnixMillis::now(),
            )?;
            log_applied("sync", &a);
            log_enrolled(&a);
        } else {
            identity::register(&mut store, &cfg, UnixMillis::now())?;
        }
        if has(Role::Serve) {
            store.validate_gerrit_layouts_for_serve()?;
        }
        // Enrolled principals are inert under OIDC (§3.4): say how many
        // rows the store keeps, once.
        if cfg.auth.mode == AuthMode::Oidc {
            let n = store.enrolled_count()?;
            if n > 0 {
                log::event(
                    LogLevel::Info,
                    "run",
                    "enrolled_principals_inert",
                    &[("count", Value::from(n))],
                );
            }
        }
    }
    if let Some(t) = cfg.trial_ends_ms().filter(|_| enroll_key.is_some()) {
        spawn_trial_watch(t, stop_for_trial.clone());
    }
    // OIDC: the key set refresher starts now, so keys are usually there
    // by the time the query listener binds (a failed first fetch refuses
    // every token and keeps /readyz at 503; it never ends the process).
    let oidc = match (cfg.auth.mode, has(Role::Serve)) {
        (AuthMode::Oidc, true) => Some(Arc::new(Oidc::start(&cfg, Arc::new(SystemClock))?)),
        _ => None,
    };

    let graph_writes =
        has(Role::Sync).then(|| Arc::new(lanternfish_scm::fetch::CommitGraphWrites::default()));
    let mut gerrit_hosts = BTreeMap::new();
    let mut gitlab_credentials = BTreeMap::new();
    let mut bbc_status = BTreeMap::new();
    let cfg = Arc::new(cfg);
    let stop = stop_for_trial;
    let wake = Arc::new(Wake::default());
    let syncing = Arc::new(Running::default());
    let (died_tx, died_rx) = mpsc::channel::<String>();
    let serving: Arc<OnceLock<Serving>> = Arc::new(OnceLock::new());
    // A first start (no CURRENT) with the sync role here: the index role
    // waits for every host's first round, so the first generation is
    // never an empty index of a store that is about to have tips.
    let gate = Arc::new(FirstRound::new(
        if has(Role::Sync) && !has_current(&cfg.index_dir()).unwrap_or(false) {
            cfg.hosts.len()
        } else {
            0
        },
    ));

    // Every start (a restart over an index included): the sync hosts of
    // this process that have not finished their first round since it
    // started. The first index run that begins after the last one logs
    // `startup_indexed` (see [`report_startup`]).
    let startup = Arc::new(FirstRound::new(if has(Role::Sync) {
        cfg.hosts.len()
    } else {
        0
    }));

    if let Some(graph_writes) = &graph_writes {
        // R53: whether ref names that differ only in case (or Unicode
        // normalization) are distinct files where the mirrors live. Where
        // they are not, new mirrors are created in the reftable ref format,
        // and an existing files-format mirror is switched at its next
        // reconcile (each mirror's own directory is probed then).
        let root = cfg.mirrors_root();
        let at = if root.is_dir() {
            root
        } else {
            cfg.data_dir.clone()
        };
        // Probe files a killed process left behind (LOW 2).
        let _ = lanternfish_scm::fetch::remove_stale_probes(&at);
        match lanternfish_scm::fetch::names_are_distinct(&at) {
            Ok(distinct) => {
                let mut fields = vec![
                    ("dir", Value::from(at.display().to_string())),
                    ("distinct", Value::from(distinct)),
                    (
                        "new_mirror_ref_format",
                        Value::from(if distinct { "files" } else { "reftable" }),
                    ),
                ];
                if !distinct {
                    fields.push((
                        "note",
                        Value::from(
                            "existing files-format mirrors switch to reftable at their next \
                             reconcile",
                        ),
                    ));
                }
                log::event(LogLevel::Info, "sync", "mirror_ref_names", &fields);
            }
            Err(e) => log::event(
                LogLevel::Warn,
                "sync",
                "mirror_ref_names",
                &[
                    ("dir", Value::from(at.display().to_string())),
                    ("error", Value::from(e.to_string())),
                ],
            ),
        }
        let tick = Duration::from_millis(cfg.sync.tick_ms);
        let sweep = Duration::from_secs(cfg.perms.repo_sweep_interval_s.max(1));
        for h in &cfg.hosts {
            let mut hs = HostSync::from_config(&cfg, h)?;
            hs.fetcher.cfg.commit_graph_v2 =
                git_version >= lanternfish_scm::fetch::MIN_GIT_BLOOM_V2;
            hs.fetcher.graph_writes = Arc::clone(graph_writes);
            if let crate::sync::Adapter::Gerrit { host, .. } = &hs.adapter {
                gerrit_hosts.insert(h.id.clone(), Arc::clone(host));
            }
            if let crate::sync::Adapter::GitLab(s) = &hs.adapter {
                gitlab_credentials.insert(h.id.clone(), s.credential.clone());
            }
            if let crate::sync::Adapter::Bbc(s) = &hs.adapter {
                bbc_status.insert(h.id.clone(), s.status.clone());
            }
            let (cfg, wake, stop, gate, startup, enroll_key) = (
                cfg.clone(),
                wake.clone(),
                stop.clone(),
                gate.clone(),
                startup.clone(),
                enroll_key.clone(),
            );
            let running = syncing.enter();
            spawn_role(format!("sync/{}", h.id), died_tx.clone(), move || {
                // Counted out when the loop returns (after its final
                // budget save), errs or panics.
                let _running = running;
                let path = cfg.store_path();
                let signalled = AtomicBool::new(false);
                let grants = |st: &mut Store| {
                    let a = identity::apply_with(
                        st,
                        &cfg,
                        &NoResolver,
                        enroll_key.as_ref(),
                        UnixMillis::now(),
                    )?;
                    if a.grants.added + a.grants.removed > 0 {
                        log_applied("sync", &a);
                    }
                    log_enrolled(&a);
                    // The host's first round (inventory, reconciles,
                    // permission sweep, grants) is done, failed
                    // reconciles included.
                    if !signalled.swap(true, Ordering::SeqCst) {
                        startup.done();
                        if startup.is_done() {
                            // An index run that starts now reflects
                            // every host's first round, even with no
                            // ref change to wake it.
                            wake.signal();
                        }
                    }
                    Ok(())
                };
                run_host_observed(
                    &hs,
                    &path,
                    &wake,
                    &stop,
                    tick,
                    sweep,
                    RoundHooks {
                        first_attempt: &|| gate.done(),
                        after_inventory: &grants,
                    },
                )
            });
        }
    }

    let deps = match has(Role::Index) {
        true => DepsThread::start(&cfg)?,
        false => None,
    };
    let has_scip = cfg.scip.as_ref().is_some_and(|scip| scip.store.is_some());
    let scip_status = (has(Role::Index) && has_scip).then(scip::SharedStatus::default);
    let index_state = has(Role::Index).then(|| Arc::new(Mutex::new(IndexState::default())));
    if let Some(state) = &index_state {
        let (cfg, wake, serving, state, gate, startup, deps) = (
            cfg.clone(),
            wake.clone(),
            serving.clone(),
            state.clone(),
            gate.clone(),
            startup.clone(),
            deps.as_ref().map(|d| d.signal.clone()),
        );
        let scip = scip_status.clone().unwrap_or_default();
        spawn_role("index".into(), died_tx.clone(), move || {
            if !gate.wait(&wake) {
                return Ok(());
            }
            log::event(LogLevel::Info, "index", "first_round_done", &[]);
            let deps = deps.as_deref();
            index_loop(&cfg, &wake, &serving, &state, &startup, deps, scip)
        });
    }

    let ops_token = match cfg.ops.as_ref().and_then(|o| o.token.as_ref()) {
        Some(t) => Some(t.resolve()?.expose().to_string()),
        None => None,
    };
    let not_ready = has(Role::Serve).then(|| Arc::new(Mutex::new(Some("waiting"))));
    let static_refused = Arc::new(AtomicU64::new(0));
    let enroll_refused = Arc::new(crate::enroll::EnrollCounters::default());
    let mark_failing = Arc::new(Mutex::new(None));
    let ops_src: Arc<dyn OpsSource> = Arc::new(Ops {
        graph_writes,
        gerrit_hosts,
        gitlab_credentials,
        bbc_status,
        serving: serving.clone(),
        index: index_state.clone(),
        store_path: cfg.store_path(),
        oidc: oidc.clone(),
        static_refused: (has(Role::Serve) && cfg.auth.mode == AuthMode::Static)
            .then(|| static_refused.clone()),
        enroll_refused: (has(Role::Serve) && enroll_key.is_some()).then(|| enroll_refused.clone()),
        not_ready: not_ready.clone(),
        hosts: cfg.hosts.iter().map(|h| h.id.clone()).collect(),
        resynced: AtomicBool::new(false),
        mark_failing: mark_failing.clone(),
        staleness: Staleness::of(&cfg),
        configured_rules: has(Role::Index).then(|| cfg.content_rules()).transpose()?,
        rank: has(Role::Serve).then(|| cfg.serve.rank.core()),
        rank_version: lanternfish_server::rank::Weights::for_arm(
            cfg.serve
                .arm
                .parse()
                .map_err(|e: String| anyhow::anyhow!(e))?,
        )
        .version,
        deps: deps
            .as_ref()
            .filter(|_| cfg.deps.enabled)
            .map(|d| d.status.clone()),
        scip: scip_status,
    });
    {
        let (path, st, stop) = (cfg.store_path(), Staleness::of(&cfg), stop.clone());
        std::thread::Builder::new()
            .name("freshness".into())
            .spawn(move || freshness_watch(path, st, mark_failing, stop))?;
    }
    let ops_app = ops::router(
        ops_src,
        ops_token.as_deref(),
        cfg.ops.as_ref().map(|o| o.listen.ip()),
    );

    // A role's end is fatal; it is watched from a plain thread and handed
    // to the runtime through a oneshot.
    let (fatal_tx, fatal_rx) = tokio::sync::oneshot::channel::<String>();
    drop(died_tx);
    let died_watch = std::thread::spawn(move || {
        if let Ok(why) = died_rx.recv() {
            let _ = fatal_tx.send(why);
        }
    });

    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?;
    let result = rt.block_on(serve_main(
        cfg.clone(),
        serving.clone(),
        ops_app,
        fatal_rx,
        stop.clone(),
        oidc,
        static_refused,
        enroll_refused,
        not_ready.unwrap_or_default(),
    ));

    // Shutdown: every loop finishes its current step; nothing relies on
    // it (E7).
    stop.store(true, Ordering::SeqCst);
    wake.stop();
    gate.release();
    let stopping = Instant::now();
    // R112 review M1: each sync loop saves its budget as it exits; give
    // them a bounded time to, so a stop forgets no call it metered.
    if !syncing.wait_idle(SYNC_STOP_WAIT) {
        log::event(
            LogLevel::Warn,
            "sync",
            "sync_stop_timeout",
            &[("waited_s", Value::from(SYNC_STOP_WAIT.as_secs()))],
        );
    }
    // The build shares the bound above. One that does not end is left
    // behind: nothing it has not finished is ever read.
    if let Some(d) = &deps {
        d.signal.stop();
        if !d.running.wait_idle(deps_stop_wait(stopping.elapsed())) {
            log::event(LogLevel::Warn, "index", "deps_stop_timeout", &[]);
        }
    }
    drop(rt);
    let _ = died_watch;
    result
}

/// This version has no builder of dependency graphs: every build fails.
/// `[deps] enabled = true` is refused before it could run.
struct NoBuilder;

impl deps_build::GraphBuilder for NoBuilder {
    fn format(&self) -> &str {
        "none"
    }
    fn build(&self, _: &deps_build::BuildInput<'_>) -> Result<PathBuf> {
        bail!("no builder in this version")
    }
}

/// The thread that builds the dependency graph or, with the setting off,
/// removes what is left of one. Not a role thread ([`spawn_role`]): the
/// daemon goes on without it.
struct DepsThread {
    signal: Arc<deps_build::Signal>,
    status: Arc<Mutex<deps_build::DepsStatus>>,
    running: Arc<Running>,
}

impl DepsThread {
    /// None when there is nothing to do: the setting is off and nothing of
    /// the program's is left. An error only for settings `check-config` refuses.
    fn start(cfg: &Config) -> Result<Option<DepsThread>> {
        let dir = cfg.deps_dir();
        if !cfg.deps.enabled && !deps_build::is_left(&dir) {
            return Ok(None);
        }
        let host = match cfg.deps.enabled {
            true => Some(deps_build::Host::new(cfg, Box::new(NoBuilder))?),
            false => None,
        };
        let t = DepsThread {
            signal: Arc::default(),
            status: Arc::default(),
            running: Arc::default(),
        };
        let (signal, status, guard) = (t.signal.clone(), t.status.clone(), t.running.enter());
        let spawned = std::thread::Builder::new()
            .name("deps".into())
            .spawn(move || {
                let _running = guard;
                let timing = deps_build::Timing::default();
                match host {
                    Some(h) => deps_build::run_loop(&h, &timing, &signal, &status),
                    None => deps_build::remove_unused(&dir, &timing, &signal),
                }
            });
        if let Err(e) = spawned {
            log::event(
                LogLevel::Error,
                "index",
                "deps_thread_failed",
                &[("error", Value::from(e.to_string()))],
            );
        }
        Ok(Some(t))
    }
}

/// The enrolled side of a reconcile (R124): supersessions and bad rows,
/// naming principal and host ids only (account ids stay in the store).
fn log_enrolled(a: &identity::Applied) {
    for (p, h) in &a.links.superseded {
        log::event(
            LogLevel::Warn,
            "sync",
            "enrolled_link_superseded",
            &[
                ("principal", Value::from(p.as_str())),
                ("host", Value::from(h.as_str())),
            ],
        );
    }
    for (p, h) in &a.links.enrolled_bad {
        log::event(
            LogLevel::Warn,
            "sync",
            "enrolled_row_dropped",
            &[
                ("principal", Value::from(p.as_str())),
                ("host", Value::from(h.clone())),
            ],
        );
    }
    if a.links.enrolled_key_mismatch {
        log::event(LogLevel::Error, "sync", "enrollment_key_mismatch", &[]);
    }
}

/// `trial_ending` once a day while the trial has three days or less left
/// (R124 §3.1): the event's fields when one is due at `now`, given when the
/// last one was logged. Pure, so a test can drive it with a fake clock.
pub fn trial_tick(
    trial_end: i64,
    now: i64,
    last: Option<i64>,
) -> Option<Vec<(&'static str, Value)>> {
    let left = trial_end - now;
    (left <= crate::enroll_cli::EXPIRING_DAYS * 86_400_000
        && last.is_none_or(|l| now - l >= 86_400_000))
    .then(|| {
        vec![
            (
                "trial_ends",
                Value::from(crate::config::ms_date(trial_end - 1)),
            ),
            ("expired", Value::from(left <= 0)),
        ]
    })
}

fn spawn_trial_watch(trial_end: i64, stop: Arc<AtomicBool>) {
    let _ = std::thread::Builder::new()
        .name("trial".into())
        .spawn(move || {
            let mut last: Option<i64> = None;
            while !stop.load(Ordering::SeqCst) {
                let now = UnixMillis::now().0;
                if let Some(fields) = trial_tick(trial_end, now, last) {
                    log::event(LogLevel::Warn, "run", "trial_ending", &fields);
                    last = Some(now);
                }
                for _ in 0..60 {
                    if stop.load(Ordering::SeqCst) {
                        return;
                    }
                    std::thread::sleep(Duration::from_secs(1));
                }
            }
        });
}

fn log_applied(role: &str, a: &identity::Applied) {
    log::event(
        LogLevel::Info,
        role,
        "identity_applied",
        &[
            ("links_added", Value::from(a.links.added)),
            ("links_removed", Value::from(a.links.removed)),
            ("grants_added", Value::from(a.grants.added)),
            ("grants_removed", Value::from(a.grants.removed)),
            ("grants_deferred", Value::from(a.deferred_grants)),
        ],
    );
}

fn by_cause(isolated: &[crate::indexer::Isolated]) -> BTreeMap<&'static str, u64> {
    let mut n = BTreeMap::new();
    for i in isolated {
        *n.entry(i.cause.as_str()).or_default() += 1;
    }
    n
}

/// The index role's loop (design §3.4).
fn index_loop(
    cfg: &Config,
    wake: &Wake,
    serving: &OnceLock<Serving>,
    state: &Mutex<IndexState>,
    startup: &FirstRound,
    deps: Option<&deps_build::Signal>,
    scip: scip::SharedStatus,
) -> Result<()> {
    index_loop_with(
        cfg,
        IndexerConfig::from_config(cfg),
        wake,
        serving,
        state,
        startup,
        deps,
        scip,
    )
}

/// The index role's loop over a given indexer configuration, with nothing
/// served in process and the role's state discarded: for tests that drive
/// the real loop (nav design §18.6: the re-enable slot wakes it) with an
/// in-process nav build and their own timings.
#[doc(hidden)]
pub fn index_loop_detached(cfg: &Config, icfg: IndexerConfig, wake: &Wake) -> Result<()> {
    index_loop_with(
        cfg,
        icfg,
        wake,
        &OnceLock::new(),
        &Mutex::new(IndexState::default()),
        &FirstRound::new(0),
        None,
        scip::SharedStatus::default(),
    )
}

#[allow(clippy::too_many_arguments)]
fn index_loop_with(
    cfg: &Config,
    icfg: IndexerConfig,
    wake: &Wake,
    serving: &OnceLock<Serving>,
    state: &Mutex<IndexState>,
    startup: &FirstRound,
    deps: Option<&deps_build::Signal>,
    status: scip::SharedStatus,
) -> Result<()> {
    let run = |scip: Option<&scip::Hand<'_>>| {
        index_runs(cfg, icfg.clone(), wake, serving, state, startup, deps, scip)
    };
    let Some(settings) = scip::Settings::from_config(cfg, &icfg)? else {
        return run(None);
    };
    let (publisher, event) = Publisher::start(&settings.index_dir);
    scip::tell_start(event);
    let hand = scip::Hand::stopped_by(&publisher, wake.stop_flag()).counting_in(status);
    /// The worker ends with the loop, however that ends.
    struct End<'a>(&'a scip::Hand<'a>);
    impl Drop for End<'_> {
        fn drop(&mut self) {
            self.0.stop();
        }
    }
    std::thread::scope(|scope| {
        let _end = End(&hand);
        let worker = std::thread::Builder::new().name("scip".into());
        let spawned = worker.spawn_scoped(scope, || scip::run_loop(&settings, &hand, wake));
        if let Err(e) = spawned {
            // Updates still carry the rows over.
            log::event(
                LogLevel::Error,
                "index",
                "scip_pass_skipped",
                &[("reason", Value::from(format!("no thread: {e}")))],
            );
        }
        run(Some(&hand))
    })
}

/// [`index_loop_with`], with the worker of `[scip]` beside it if there is one.
#[allow(clippy::too_many_arguments)]
fn index_runs(
    cfg: &Config,
    icfg: IndexerConfig,
    wake: &Wake,
    serving: &OnceLock<Serving>,
    state: &Mutex<IndexState>,
    startup: &FirstRound,
    deps: Option<&deps_build::Signal>,
    scip: Option<&scip::Hand<'_>>,
) -> Result<()> {
    let mut reported = false;
    let store = Store::open(&cfg.store_path())
        .with_context(|| format!("opening {}", cfg.store_path().display()))?;
    let mut ix = Indexer::new(icfg.clone());
    ix.on_phase = Some(Box::new(|phase| {
        log::event(
            LogLevel::Info,
            "index",
            "index_phase",
            &[("phase", Value::from(phase))],
        );
    }));
    let mut failures = 0u32;
    let mut logged = Vec::new();
    // TM-G14: an index of another format (an upgrade) is found by opening
    // the served generation as the server does, before any run: a run
    // whose manifest is unchanged would never open it.
    // Any other probe error is left to the runs (index_failed).
    let mut mismatch = match ix.probe_current() {
        Ok(()) => None,
        Err(e) => format_mismatch(&icfg, e)?,
    };
    while wake.wait_due(&icfg) {
        if let Some(reason) = mismatch {
            state.lock().unwrap_or_else(|e| e.into_inner()).rebuilding = true;
            // Bytes no checksum vouches for (`RebuildReason::keeps_old`):
            // rebuilt the same way, but the old directory is the
            // operator's to check and remove, never the daemon's.
            let keep = reason.keeps_old();
            match ix.move_aside(keep) {
                Ok(moved) => {
                    let to = moved.to;
                    mismatch = None;
                    log::event(
                        LogLevel::Warn,
                        "index",
                        "index_moved_aside",
                        &[("to", Value::from(to.display().to_string()))],
                    );
                    let file_name = |p: &std::path::Path| {
                        p.file_name()
                            .map_or(String::new(), |n| n.to_string_lossy().into_owned())
                    };
                    if let Some(old) = &moved.replaced {
                        // At most one kept directory: the older suspect
                        // copy is gone. Both are the daemon's own names.
                        let f = [
                            ("removed", Value::from(file_name(old))),
                            ("kept", Value::from(file_name(&to))),
                        ];
                        log::event(LogLevel::Error, "index", "index_kept_old_replaced", &f);
                    }
                    if keep {
                        log::event(
                            LogLevel::Error,
                            "index",
                            "index_rebuild_kept_old",
                            &[
                                ("reason", Value::from(reason.as_str())),
                                ("path", Value::from(to.display().to_string())),
                            ],
                        );
                    }
                }
                Err(e) => {
                    // Not enough room for a second copy: nothing is moved,
                    // nothing is served (not_ready), and it is retried.
                    let mut st = state.lock().unwrap_or_else(|e| e.into_inner());
                    st.status.failures_total += 1;
                    st.failing_since.get_or_insert_with(Instant::now);
                    drop(st);
                    failures = failures.saturating_add(1);
                    log::event(
                        LogLevel::Error,
                        "index",
                        "index_rebuild_refused",
                        &[("error", Value::from(format!("{e:#}")))],
                    );
                    wake.failed(backoff(failures));
                    continue;
                }
            }
        }
        let after_startup = startup.is_done();
        // The schedule rows as this run begins: a fetch committed after
        // this is not in what the run builds (`report_startup`). Only read
        // for the run that may report.
        let rows_before = if after_startup && !reported {
            startup_rows(cfg, &store)
        } else {
            Vec::new()
        };
        // The serve role (same process) found a corrupt doc since the last
        // run, by a read or by its scrub: compact (the M1 heal path).
        if let Some(n) = serving
            .get()
            .map(|s| s.current.scrub_source().verify_totals().failures())
        {
            ix.note_serve_failures(n);
        }
        let r = ix.run_with(&store, scip);
        // A format error during a run is a mismatch only if the served
        // generation itself fails to open with it.
        let mismatch_probe = match &r {
            Err(e) if is_format_mismatch(e) => ix.probe_current().err().filter(is_format_mismatch),
            _ => None,
        };
        // The first run after a disk-floor episode that is not itself
        // skipped ends the episode, whatever its outcome (R158): `/readyz`
        // drops `disk_floor` and one info line says so. A run that fails
        // before measuring ends it too; if the disk is still short, the
        // next run's skip opens a new episode. So does a format mismatch,
        // before the `continue` below (R158 review M1): otherwise a
        // `move_aside` refused for room would keep `disk_floor` showing.
        let floor_cleared = state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .end_disk_floor_episode(run_outcome(&r, mismatch_probe.is_some()));
        if let Some((since, skips, outcome)) = floor_cleared {
            log::event(
                LogLevel::Info,
                "index",
                "disk_floor_cleared",
                &[
                    ("free_bytes", Value::from(ix.free_now())),
                    ("floor_bytes", Value::from(icfg.disk_floor_bytes)),
                    ("blocked_s", Value::from(since.elapsed().as_secs())),
                    ("skips", Value::from(skips)),
                    ("outcome", Value::from(outcome)),
                ],
            );
        }
        if let Some(p) = mismatch_probe {
            let e = r.expect_err("checked above");
            let probe = lanternfish_index::refusal::needs_rebuild(&p);
            mismatch = format_mismatch(&icfg, e)?.map(|run| acted_reason(run, probe));
            wake.signal();
            continue;
        }
        let served_generation = match &r {
            Ok(
                RunOutcome::Unchanged { generation, .. } | RunOutcome::Published { generation, .. },
            ) => Some(*generation),
            _ => None,
        };
        let published = matches!(r, Ok(RunOutcome::Published { .. }));
        let mut st = state.lock().unwrap_or_else(|e| e.into_inner());
        st.status.held_repos = ix.last_isolated.iter().filter(|i| i.held).count() as u64;
        st.status.withheld_repos = ix.last_isolated.iter().filter(|i| !i.held).count() as u64;
        st.status.isolated_by_cause = by_cause(&ix.last_isolated);
        st.status.compactions_over_limit = ix.compactions_over_limit();
        st.status.rules_rebuild_deferred = ix.rules_rebuild_deferred();
        if !matches!(&r, Err(e) if crate::indexer::is_lock_busy(e)) {
            st.lock_busy_since = None;
        }
        match r {
            Ok(RunOutcome::Unchanged { generation, .. }) => {
                failures = 0;
                st.failing_since = None;
                st.status.generation = Some(generation);
            }
            Ok(RunOutcome::Published {
                generation,
                kind,
                refs,
                held,
                withheld,
                elapsed,
            }) => {
                failures = 0;
                st.failing_since = None;
                st.status.generation = Some(generation);
                st.status.runs_total += 1;
                st.status.last_run_s = elapsed.as_secs_f64();
                let mut fields = vec![
                    ("generation", Value::from(generation)),
                    ("kind", Value::from(kind.as_str())),
                    ("refs", Value::from(refs)),
                    ("held", Value::from(held)),
                    ("withheld", Value::from(withheld)),
                    ("elapsed_ms", Value::from(elapsed.as_millis() as u64)),
                ];
                if let RunKind::Compacted(reason) = kind {
                    st.status.compactions_total += 1;
                    fields.push(("reason", Value::from(reason.as_str())));
                }
                let rebuilt = std::mem::take(&mut st.rebuilding);
                drop(st);
                log::event(LogLevel::Info, "index", "generation_published", &fields);
                // The old directories of a rebuild (and any a crash left
                // between the move and the first publish) go now.
                for (p, err) in ix.remove_moved_aside() {
                    let mut f = vec![("path", Value::from(p.display().to_string()))];
                    if let Some(e) = &err {
                        f.push(("error", Value::from(e.as_str())));
                    }
                    log::event(
                        if err.is_some() {
                            LogLevel::Warn
                        } else {
                            LogLevel::Info
                        },
                        "index",
                        "index_old_removed",
                        &f,
                    );
                }
                if rebuilt {
                    log::event(LogLevel::Info, "index", "index_rebuilt", &[]);
                }
                // Serve the new generation at once (in-process).
                if let Some(s) = serving.get() {
                    log_refresh(s.core.refresh(s.current.as_ref()), &s.current);
                }
                // Only sets a mark: the index role never waits for a build.
                if let Some(d) = deps {
                    d.published();
                }
            }
            Ok(RunOutcome::NavInfra { error }) => {
                // Like the disk floor: nothing published, the old
                // generation keeps serving, retried next cycle (nav design
                // §5, O20(a)). The operator escape is `[index.nav]
                // enabled = false`.
                st.status.nav_infra_skips_total += 1;
                drop(st);
                failures = failures.saturating_add(1);
                log::event(
                    LogLevel::Error,
                    "index",
                    "nav_infrastructure",
                    &[("error", Value::from(error))],
                );
                wake.failed(backoff(failures));
            }
            Ok(RunOutcome::DiskFloor { free_bytes }) => {
                st.status.disk_floor_skips_total += 1;
                st.disk_floor_since.get_or_insert_with(Instant::now);
                st.disk_floor_skips += 1;
                drop(st);
                failures = failures.saturating_add(1);
                log::event(
                    LogLevel::Error,
                    "index",
                    "disk_floor",
                    &[
                        ("free_bytes", Value::from(free_bytes)),
                        ("floor_bytes", Value::from(icfg.disk_floor_bytes)),
                    ],
                );
                wake.failed(backoff(failures));
            }
            Err(e) if crate::indexer::is_lock_busy(&e) => {
                // A reader resolving `CURRENT` or another writer held the
                // index lock: transient, not a failure (review L1). No
                // counters, no `failing_since`, no growing backoff; the
                // old generation keeps serving and the next run retries
                // after a fixed short delay.
                st.status.lock_busy_total += 1;
                let since = *st.lock_busy_since.get_or_insert_with(Instant::now);
                drop(st);
                if since.elapsed() >= LOCK_HELD_FAILING {
                    // Still out of the backoff, but no longer quiet:
                    // `/readyz` shows it failing (`index_lock_held`).
                    log::event(
                        LogLevel::Warn,
                        "index",
                        "index_lock_held",
                        &[("busy_s", Value::from(since.elapsed().as_secs()))],
                    );
                }
                log::event(
                    LogLevel::Info,
                    "index",
                    "index_lock_busy",
                    &[
                        ("error", Value::from(format!("{e:#}"))),
                        (
                            "retry_in_s",
                            Value::from(crate::indexer::LOCK_BUSY_RETRY.as_secs()),
                        ),
                    ],
                );
                wake.retry_soon();
            }
            Err(e) => {
                st.status.failures_total += 1;
                st.failing_since.get_or_insert_with(Instant::now);
                drop(st);
                failures = failures.saturating_add(1);
                log::event(
                    LogLevel::Error,
                    "index",
                    "index_failed",
                    &[("error", Value::from(format!("{e:#}")))],
                );
                wake.failed(backoff(failures));
            }
        }
        // At each publish, and when it changed without one: a repository
        // can be left out of a run that has nothing else to do.
        if published || ix.last_isolated != logged {
            for i in &ix.last_isolated {
                log::event(
                    LogLevel::Warn,
                    "index",
                    "repo_isolated",
                    &[
                        ("repo", Value::from(i.repo_id.as_str())),
                        ("cause", Value::from(i.cause.as_str())),
                        ("held", Value::from(i.held)),
                    ],
                );
            }
            logged.clone_from(&ix.last_isolated);
        }
        // A slot run that compacted the served manifest asks for the
        // pending update at once: what it served is not yet this
        // configuration, so the startup report waits for that rerun.
        let rerun = ix.take_rerun();
        if let Some(g) = served_generation
            && after_startup
            && !reported
            && !rerun
        {
            reported = true;
            report_startup(cfg, &store, &ix.last_served, g, &rows_before);
        }
        // The nav re-enable slot wakes the loop by itself (nav design
        // §18.6).
        wake.schedule(ix.nav_reenable_at());
        if rerun {
            wake.signal();
        }
    }
    Ok(())
}

/// What the startup report says of the quarantine cause: `quarantine` in
/// lanternfish-scm `reconcile.rs` is reached only from a fetch over the
/// repository size cap, and the reason string itself is not stored.
pub const QUARANTINE_CAUSE: &str = "the repository is over the size cap for one repository \
     (the policy's budget.max_mirror_bytes, 50 GiB when no policy sets it); it is not \
     indexed partially, and is not fetched again while quarantined";

/// Why a configured repository with no served ref has none, from its
/// stored state and schedule row: `quarantined`, `fetch_failed` (its last
/// fetch failed), `fetched_not_indexed_yet` (its last fetch worked but
/// was committed after the index run whose report this is began: its row
/// `before` that run differs, so the run could not hold it; the next run
/// does), `no_ref` (a fetch before that run worked and gave no commits,
/// or no ref the policy takes) or `not_fetched`.
fn unserved_reason(
    row: Option<&lanternfish_scm::store::ScheduleRow>,
    before: Option<&lanternfish_scm::store::ScheduleRow>,
    state: Option<lanternfish_scm::store::RepoState>,
) -> &'static str {
    if state == Some(lanternfish_scm::store::RepoState::Quarantined) {
        return "quarantined";
    }
    match row {
        Some(x) if x.consecutive_failures > 0 => "fetch_failed",
        Some(x) if x.last_poll_at.is_some() => {
            // A success committed after the index run began (the row then
            // was different) is not in what that run built.
            let same = before
                .is_some_and(|b| b.last_poll_at == x.last_poll_at && b.consecutive_failures == 0);
            if same {
                "no_ref"
            } else {
                "fetched_not_indexed_yet"
            }
        }
        _ => "not_fetched",
    }
}

/// Every configured host's schedule rows (a store error gives none).
fn startup_rows(cfg: &Config, store: &Store) -> Vec<lanternfish_scm::store::ScheduleRow> {
    cfg.hosts
        .iter()
        .filter_map(|h| HostId::new(h.id.clone()).ok())
        .filter_map(|id| store.schedule_rows_for_host(&id).ok())
        .flatten()
        .collect()
}

/// The first index run that began after every sync host of this process
/// finished its first round since the start (a restart over an existing
/// index included) logs what that generation serves of the configured
/// repositories, from the served manifest, each repository's stored state
/// and schedule row, and whether this start's first round attempted it
/// (`sync::tried_this_start`; a failing repository inside its backoff is
/// not attempted, except as `sync::STARTUP_RETRY_CAP` allows):
/// - `startup_unserved` per `[[host.repo]]` with no served ref:
///   `reason` (see [`unserved_reason`]), `this_start`, and for a failure
///   `last_error`, and `next_try_s` when it was not attempted this start;
///   for `quarantined`, `cause`;
/// - `startup_stale` per configured repository that is served but whose
///   last fetch failed (or that is quarantined): it answers from the
///   previous index; `last_error`, `this_start`, `next_try_s`;
/// - `startup_unconfigured_served` per served repository of a `plain_git`
///   host that is no longer configured;
/// - then `startup_indexed` with the counts. `quickstart.sh up` waits for
///   it; it is the only signal that the index reflects this start's
///   configuration (an unchanged run logs nothing else).
fn report_startup(
    cfg: &Config,
    store: &Store,
    served: &[(String, usize)],
    generation: u64,
    rows_before: &[lanternfish_scm::store::ScheduleRow],
) {
    let has_refs: std::collections::BTreeSet<&str> = served
        .iter()
        .filter(|(_, n)| *n > 0)
        .map(|(id, _)| id.as_str())
        .collect();
    let now = UnixMillis::now();
    let mut configured = std::collections::BTreeSet::new();
    let (mut unserved, mut stale) = (0u64, 0u64);
    for h in &cfg.hosts {
        // A store error leaves the reasons unknown (`not_fetched`), never
        // the counts wrong.
        let hid = HostId::new(h.id.clone()).ok();
        let rows: Vec<_> = hid
            .as_ref()
            .and_then(|id| store.schedule_rows_for_host(id).ok())
            .unwrap_or_default();
        let recs: Vec<_> = hid
            .as_ref()
            .and_then(|id| store.repos_for_host(id).ok())
            .unwrap_or_default();
        for r in &h.repos {
            let id = format!("{}/{}", h.display_prefix(), r.path);
            let row = rows.iter().find(|x| x.repo.repo.as_str() == r.url);
            let state = recs
                .iter()
                .find(|x| x.key.repo.as_str() == r.url)
                .map(|x| x.state);
            let this_start = row.is_some_and(|x| crate::sync::tried_this_start(&x.repo));
            let failing = row.filter(|x| x.consecutive_failures > 0);
            let quarantined = state == Some(lanternfish_scm::store::RepoState::Quarantined);
            let last_error = if quarantined {
                QUARANTINE_CAUSE.to_string()
            } else {
                failing
                    .and_then(|x| x.last_error.clone())
                    .unwrap_or_default()
            };
            let mut f = vec![
                ("host", Value::from(h.id.as_str())),
                ("repo", Value::from(id.as_str())),
                ("url", Value::from(r.url.as_str())),
                ("this_start", Value::from(this_start)),
            ];
            if let Some(x) = failing.filter(|_| !this_start && !quarantined) {
                f.push((
                    "next_try_s",
                    Value::from(x.next_due.0.saturating_sub(now.0).max(0) / 1000),
                ));
            }
            if !has_refs.contains(id.as_str()) {
                unserved += 1;
                let before = rows_before
                    .iter()
                    .find(|x| row.is_some_and(|r| r.repo == x.repo));
                let reason = unserved_reason(row, before, state);
                f.push(("reason", Value::from(reason)));
                if quarantined {
                    f.push(("cause", Value::from(QUARANTINE_CAUSE)));
                } else if failing.is_some() {
                    f.push(("last_error", Value::from(last_error.as_str())));
                }
                log::event(LogLevel::Warn, "index", "startup_unserved", &f);
            } else if failing.is_some() || quarantined {
                stale += 1;
                f.push(("last_error", Value::from(last_error.as_str())));
                log::event(LogLevel::Warn, "index", "startup_stale", &f);
            }
            configured.insert(id);
        }
    }
    let plain: Vec<String> = cfg
        .hosts
        .iter()
        .filter(|h| h.kind == "plain_git")
        .map(|h| format!("{}/", h.display_prefix()))
        .collect();
    let mut extra = 0u64;
    for id in &has_refs {
        if !configured.contains(*id) && plain.iter().any(|p| id.starts_with(p.as_str())) {
            extra += 1;
            log::event(
                LogLevel::Warn,
                "index",
                "startup_unconfigured_served",
                &[("repo", Value::from(*id))],
            );
        }
    }
    log::event(
        LogLevel::Info,
        "index",
        "startup_indexed",
        &[
            ("generation", Value::from(generation)),
            (
                "refs",
                Value::from(served.iter().map(|(_, n)| *n as u64).sum::<u64>()),
            ),
            ("configured", Value::from(configured.len() as u64)),
            ("unserved", Value::from(unserved)),
            ("stale", Value::from(stale)),
            ("unconfigured_served", Value::from(extra)),
        ],
    );
}

/// Decide on an index error at the index role (TM-G14): `Ok(Some(reason))`
/// for a format mismatch under `rebuild` (logged), `Ok(None)` for any
/// other error, and the error itself under `fail` (the process ends with
/// the index's "rebuild the index" message).
fn format_mismatch(icfg: &IndexerConfig, e: anyhow::Error) -> Result<Option<RebuildReason>> {
    let Some(reason) = lanternfish_index::refusal::needs_rebuild(&e) else {
        return Ok(None);
    };
    if icfg.on_format_mismatch == FormatMismatch::Fail {
        return Err(e.context(format!(
            "the index at {} has another format and index.on_format_mismatch = \"fail\"",
            icfg.index_dir.display()
        )));
    }
    log::event(
        LogLevel::Warn,
        "index",
        "index_format_mismatch",
        &[
            ("reason", Value::from(mismatch_reason(&e))),
            ("error", Value::from(format!("{e:#}"))),
            ("action", Value::from("rebuild")),
        ],
    );
    Ok(Some(reason))
}

/// The refusal a rebuild acts on, from the run's and the served
/// generation's (the probe's): the probe's when it keeps the old directory
/// and the run's does not. Two faults at once must never turn a directory
/// that should be kept into one removed after the publish.
fn acted_reason(run: RebuildReason, probe: Option<RebuildReason>) -> RebuildReason {
    match probe {
        Some(p) if p.keeps_old() && !run.keeps_old() => p,
        _ => run,
    }
}

/// The fixed name of `e`'s [`lanternfish_index::refusal::RebuildReason`].
fn mismatch_reason(e: &anyhow::Error) -> &'static str {
    lanternfish_index::refusal::needs_rebuild(e).map_or("unknown", |r| r.as_str())
}

fn log_refresh(r: Result<Refresh>, current: &CurrentSource) {
    match r {
        Ok(Refresh::Unchanged) => {}
        Ok(Refresh::Published {
            generation,
            provenance_changed,
        }) => log::event(
            LogLevel::Info,
            "serve",
            "generation_served",
            &[
                ("generation", Value::from(generation)),
                ("provenance_changed", Value::from(provenance_changed)),
            ],
        ),
        Err(e) => log::event(
            LogLevel::Warn,
            "serve",
            "refresh_failed",
            &[
                ("generation", Value::from(current.generation())),
                ("error", Value::from(format!("{e:#}"))),
            ],
        ),
    }
}

/// The query listener's authenticator, built once at start: the
/// not-ready router and the serving router refuse the same callers.
fn build_auth(
    cfg: &Config,
    oidc: Option<&Oidc>,
    static_refused: Arc<AtomicU64>,
    enroll_refused: Arc<crate::enroll::EnrollCounters>,
) -> Result<Arc<dyn Authenticator>> {
    Ok(match (cfg.auth.mode, oidc) {
        (AuthMode::Oidc, Some(o)) => o.auth.clone(),
        (AuthMode::Oidc, None) => bail!("auth.mode = \"oidc\" without a running OIDC layer"),
        (AuthMode::Static, _) => {
            let tokens_path = cfg
                .auth
                .static_tokens
                .as_ref()
                .context("auth.static_tokens")?;
            // The function `check-config` runs (R46): the checked secret
            // reader, then the one parser; errors never quote the file.
            let file = crate::config::load_static_tokens(tokens_path)
                .context("auth.static_tokens")?
                .with_refusal_counter(static_refused);
            match cfg.enrollment_key()? {
                None => Arc::new(file),
                // R124: the token file and the store's enrolled rows.
                Some(key) => {
                    let a = crate::enroll::EnrolledTokens::new(file, key, cfg.store_path())
                        .with_counters(enroll_refused)
                        .with_event_log();
                    if a.key_matches_store() == Some(false) {
                        log::event(
                            LogLevel::Error,
                            "serve",
                            "enrollment_key_mismatch",
                            &[(
                                "note",
                                Value::from(
                                    "the store's enrollment key id differs from auth.enrollment_key's: no enrolled token authenticates",
                                ),
                            )],
                        );
                    }
                    Arc::new(a)
                }
            }
        }
    })
}

/// The served tools: the configured arm, plus the `lf_nav_*` tools when
/// `[index.nav] enabled` (nav design §7.6) and the history tools when
/// `[history] enabled` (history design §7.3). Both the not-ready router and
/// the serving one take this toolset, so `tools/list` is the same in both
/// states.
pub fn build_toolset(cfg: &Config) -> Result<Toolset> {
    let arm: Arm = cfg
        .serve
        .arm
        .parse()
        .map_err(|e: String| anyhow::anyhow!(e))?;
    // `[index.nav] enabled` is what `nav_config` keys on; read directly
    // so the toolset (and the OpenAPI printer) touch nothing but `cfg`.
    let nav = cfg
        .index
        .as_ref()
        .and_then(|i| i.nav.as_ref())
        .is_some_and(|n| n.enabled);
    let t = Toolset::new(arm, None)?
        .with_nav(nav)?
        .with_history(cfg.history.enabled)?;
    t.check_rank(&cfg.serve.rank.core())?;
    Ok(t)
}

/// What the query listener serves beside the API, for the OpenAPI
/// description (`lanternfish-daemon openapi`): the same conditions
/// [`http_config`] mounts the UI and the RFC 9728 document under, read
/// from the config alone (nothing is opened or contacted).
pub fn openapi_listener(cfg: &Config) -> lanternfish_server::openapi::Listener {
    lanternfish_server::openapi::Listener {
        ui: cfg.serve.ui.as_ref().is_some_and(|u| u.enabled),
        resource_metadata: cfg.auth.mode == AuthMode::Oidc
            && cfg.auth.oidc.as_ref().is_some_and(|o| o.resource.is_some()),
    }
}

/// The OpenAPI description `lanternfish-daemon openapi` prints (R43): a
/// pure function of the parsed config's surface fields (`roles`,
/// `serve.arm`, `[serve.rank]`, `serve.ui.enabled`, `[index.nav] enabled`,
/// `[history] enabled`,
/// `auth.mode`, `auth.oidc.resource`), through the same [`build_toolset`]
/// and [`openapi_listener`] the server uses. It does not run
/// [`Config::validate`]: no secret, CA, token or policy file is read and
/// no environment variable is resolved.
pub fn openapi_document(cfg: &Config) -> Result<String> {
    anyhow::ensure!(
        cfg.roles.contains(&Role::Serve),
        "roles does not include \"serve\": this config binds no query listener, so there is \
         no API to describe"
    );
    cfg.validate_surface()?;
    let t = build_toolset(cfg)?;
    // The same check `http_config` makes when it builds the RFC 9728
    // document: a resource the server would refuse is refused here.
    if cfg.auth.mode == AuthMode::Oidc
        && let Some(o) = &cfg.auth.oidc
    {
        crate::oidc::resource_metadata(o)?;
    }
    let l = openapi_listener(cfg);
    Ok(lanternfish_server::openapi::describe_listener_text(
        &t,
        Some(&l),
    ))
}

/// The nav build of `[index.nav]` (`None`: nav off). The server reads nav
/// files under its scheme, the same limits the index role builds with.
fn nav_config(cfg: &Config) -> Option<lanternfish_index::nav::NavBuild> {
    crate::indexer::nav_build(cfg.index.as_ref().and_then(|i| i.nav.as_ref()))
}

fn http_config(cfg: &Config, oidc: Option<&Oidc>) -> Result<HttpConfig> {
    let mut http = HttpConfig {
        allowed_origins: cfg.serve.allowed_origins.clone(),
        max_body_bytes: cfg
            .serve
            .limits
            .resolve(ListenerKind::Query)
            .max_request_bytes,
        api_search: cfg.serve.api_search.policy(),
        ..HttpConfig::default()
    };
    http.allowed_hosts
        .extend(cfg.serve.allowed_hosts.iter().cloned());
    // Static tokens have no authorization server to advertise: no
    // document, and the challenge stays plain `Bearer`.
    if cfg.auth.mode == AuthMode::Oidc
        && let Some(o) = &cfg.auth.oidc
    {
        http.resource_metadata = crate::oidc::resource_metadata(o)?.map(Arc::new);
    }
    if let Some(ui) = ui_config(cfg, oidc)? {
        // The proxy passes `Host` through for the UI (design web-ui
        // §5.8), so every route accepts the public authority too: the
        // server adds it to the `Host` allowlist (R128) itself.
        http.ui = Some(ui);
    }
    Ok(http)
}

/// Open the serving half over the index's current generation.
/// `[index.scrub]` (defaults: a full pass a day, 32 MiB/s; 0 disables).
fn scrub_config(cfg: &Config) -> lanternfish_index::scrub::ScrubConfig {
    let mut c = lanternfish_index::scrub::ScrubConfig::default();
    if let Some(s) = cfg.index.as_ref().and_then(|i| i.scrub.as_ref()) {
        // Validated by the config (a finite, representable duration).
        if let Some(d) = s
            .interval_hours
            .and_then(|h| std::time::Duration::try_from_secs_f64(h * 3600.0).ok())
        {
            c.interval = d;
        }
        if let Some(m) = s.max_mib_per_s {
            c.max_bytes_per_sec = m.saturating_mul(1 << 20);
        }
    }
    c
}

/// The visibility the serve role answers with, built from `cfg`: the
/// synced settings, the index lag bound, the IdP gate when OIDC is on, and
/// `[quickstart]`'s disclosure for the principal it names (R175).
pub fn serving_visibility(
    cfg: &Config,
    perms: Arc<dyn crate::perms::PermFactsSource>,
    clock: Arc<dyn Clock>,
    idp_gate: Option<Arc<dyn crate::visibility::IdpLinkGate>>,
) -> Result<SyncedVisibility> {
    let mut vis = SyncedVisibility::new(perms, clock, synced_config(cfg)?).with_index_lag_bound(
        Duration::from_secs(
            cfg.serve
                .index_lag_bound_s
                .unwrap_or(crate::config::DEFAULT_INDEX_LAG_BOUND_S),
        ),
    );
    vis = vis.with_index_dir(cfg.index_dir());
    if let Some(g) = idp_gate {
        vis = vis.with_idp_gate(g);
    }
    if let Some(q) = &cfg.quickstart {
        vis = vis.with_setup_skipped(q.principal.clone(), q.skipped);
    }
    Ok(vis)
}

fn open_serving(
    cfg: &Config,
    oidc: Option<&Oidc>,
    auth: Arc<dyn Authenticator>,
    toolset: Toolset,
    http: &HttpConfig,
) -> Result<(Serving, axum::Router)> {
    let perms = Arc::new(StorePermSource::open(&cfg.store_path())?);
    let clock: Arc<dyn Clock> = Arc::new(SystemClock);
    let vis = Arc::new(serving_visibility(
        cfg,
        perms.clone(),
        clock.clone(),
        oidc.map(|o| o.asserted.clone() as Arc<dyn crate::visibility::IdpLinkGate>),
    )?);
    let index = cfg.index_dir();
    let nav_scheme = nav_config(cfg).map(|n| n.scheme());
    let verify = cfg.content_verify();
    let current = Arc::new(
        CurrentSource::open_with_verify(&index, None, nav_scheme, verify.engine())
            .with_context(|| format!("no servable index at {}", index.display()))?,
    );
    let scrub_cfg = scrub_config(cfg);
    log::event(
        if verify == crate::config::ContentVerifyMode::Off {
            LogLevel::Warn
        } else {
            LogLevel::Info
        },
        "serve",
        "content_verify",
        &[
            ("mode", Value::from(verify.engine().as_str())),
            (
                "scrub_interval_s",
                Value::from(if verify == crate::config::ContentVerifyMode::Off {
                    0
                } else {
                    scrub_cfg.interval.as_secs()
                }),
            ),
            (
                "scrub_max_bytes_per_s",
                Value::from(scrub_cfg.max_bytes_per_sec),
            ),
        ],
    );
    if nav_scheme.is_some() && !current.nav_available() {
        // Served at the search tier until the index role's NavUnavailable
        // compaction turns nav on (nav design §6.5, §7.6).
        log::event(LogLevel::Warn, "serve", "nav_unavailable", &[]);
    }
    let core = Arc::new(Core::with_config(
        current.clone(),
        vis.clone(),
        clock,
        CoreConfig {
            toolset,
            in_flight: cfg.serve.in_flight.caps(),
            rank: cfg.serve.rank.core(),
            on_incomplete: cfg.serve.tools.policy(),
            history: lanternfish_server::history::HistoryConfig {
                spill_dir: Some(cfg.history_spill_dir()),
                ..cfg.history.core()
            },
            ..Default::default()
        },
    ));
    if let (lanternfish_server::rank::ProfileSetting::Open, Some(note)) =
        (cfg.serve.rank.profile, cfg.serve.rank.open_note.as_deref())
    {
        // Ranking design §5.5: the opt-in is logged at every start.
        log::event(
            LogLevel::Warn,
            "serve",
            "rank_profile_open",
            &[("note", Value::from(note))],
        );
    }
    let app = router(core.clone(), auth, http);
    Ok((
        Serving {
            scrub: lanternfish_index::scrub::Scrubber::spawn(scrub_cfg, current.scrub_source()),
            current,
            perms,
            vis,
            core,
        },
        app,
    ))
}

/// The UI's configuration from `[serve.ui]` (design `web-ui.md` §5.8), or
/// `None` when it is off. In OIDC mode the code flow is the OIDC layer's.
pub fn ui_config(
    cfg: &Config,
    oidc: Option<&Oidc>,
) -> Result<Option<lanternfish_server::web::UiConfig>> {
    let Some(u) = cfg.serve.ui.as_ref().filter(|u| u.enabled) else {
        return Ok(None);
    };
    let url = u.public_url.as_deref().context("serve.ui.public_url")?;
    let mut ui = lanternfish_server::web::UiConfig::new(url).map_err(anyhow::Error::msg)?;
    ui.limits.idle = Duration::from_secs(u.session_idle_s);
    ui.limits.max = Duration::from_secs(u.session_max_s);
    if cfg.auth.mode == AuthMode::Oidc {
        let flow = oidc
            .and_then(|o| o.code_flow.clone())
            .context("serve.ui in oidc mode without a code flow")?;
        let flow: Arc<dyn lanternfish_server::web::login::CodeFlow> = flow;
        ui.code_flow = Some(flow);
        if let Some(o) = &u.oidc {
            ui.max_concurrent_exchanges = o.max_concurrent_exchanges;
        }
    }
    Ok(Some(ui))
}

/// The query listener's router, switched once from the not-ready router to
/// the serving one (requests already dispatched keep the router they got).
fn switch_router(slot: Arc<RwLock<axum::Router>>) -> axum::Router {
    use hyper::service::Service as _;
    axum::Router::new().fallback(move |req: axum::extract::Request| {
        let app = slot.read().unwrap_or_else(|e| e.into_inner()).clone();
        async move {
            match hyper_util::service::TowerToHyperService::new(app)
                .call(req)
                .await
            {
                Ok(r) => r,
                Err(never) => match never {},
            }
        }
    })
}

/// The raw `CURRENT` bytes (`None`: absent or unreadable). A change between
/// two reads means a publish or a move-aside happened in between.
fn current_bytes(index_dir: &std::path::Path) -> Option<Vec<u8>> {
    std::fs::read(index_dir.join(lanternfish_index::snapshot::CURRENT_FILE)).ok()
}

/// Why opening the serving half failed, as the serve loop sees it.
enum OpenFailure {
    /// Retry later: the store carries a restore marker.
    Restored,
    /// Retry later: the index has another format (`rebuild`).
    Mismatch(anyhow::Error),
    /// Retry at once: `CURRENT` moved during the open (publish, move-aside).
    Moved,
    /// Fatal.
    Fatal(anyhow::Error),
}

fn classify_open_error(
    e: anyhow::Error,
    policy: FormatMismatch,
    before: &Option<Vec<u8>>,
    index_dir: &std::path::Path,
) -> OpenFailure {
    let restore_pending = e.chain().any(|c| {
        matches!(
            c.downcast_ref::<lanternfish_scm::store::StoreError>(),
            Some(lanternfish_scm::store::StoreError::RestorePending)
        )
    });
    if restore_pending {
        return OpenFailure::Restored;
    }
    if is_format_mismatch(&e) {
        return match policy {
            FormatMismatch::Rebuild => OpenFailure::Mismatch(e),
            FormatMismatch::Fail => OpenFailure::Fatal(
                e.context("the index has another format and index.on_format_mismatch = \"fail\""),
            ),
        };
    }
    if current_bytes(index_dir) != *before {
        return OpenFailure::Moved;
    }
    OpenFailure::Fatal(e)
}

#[allow(clippy::too_many_arguments)]
async fn serve_main(
    cfg: Arc<Config>,
    serving: Arc<OnceLock<Serving>>,
    ops_app: axum::Router,
    mut fatal: tokio::sync::oneshot::Receiver<String>,
    stop: Arc<AtomicBool>,
    oidc: Option<Arc<Oidc>>,
    static_refused: Arc<AtomicU64>,
    enroll_refused: Arc<crate::enroll::EnrollCounters>,
    not_ready: Arc<Mutex<Option<&'static str>>>,
) -> Result<()> {
    // TLS material is read once, here (rotation needs a restart).
    let tls = match &cfg.serve.tls {
        Some(t) => Some(crate::tls::server_config(t).context("serve.tls")?),
        None => None,
    };
    if let Some(o) = &cfg.ops {
        let ol = listen::bind(o.listen)?;
        log::event(
            LogLevel::Info,
            "serve",
            "listening",
            &[
                ("listener", Value::from("ops")),
                ("addr", Value::from(ol.local_addr()?.to_string())),
                ("transport", Value::from(o.transport.as_str())),
            ],
        );
        let l = Listener {
            name: "ops",
            tcp: ol,
            app: ops_app,
            limits: o.limits.resolve(ListenerKind::Ops),
            tls: if o.transport == Transport::Tls {
                Some(
                    tls.clone()
                        .context("ops.transport = \"tls\" without [serve.tls]")?,
                )
            } else {
                None
            },
        };
        tokio::spawn(listen::serve(l, std::future::pending()));
    }
    // SIGHUP would end the process by default. With `[log] file` it
    // reopens the log (R86: a rotator renamed it); otherwise, and for
    // everything else (config reload is not built), it is logged and
    // ignored.
    let mut hup = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::hangup())?;
    tokio::spawn(async move {
        // A SIGHUP that came during startup (log::hold_sighup) is acted
        // on. One that lands between the registration above and this line
        // can be acted on twice (two `log_reopened`): harmless, the reopen
        // is idempotent (R86 review L2).
        let mut early = log::take_early_sighup();
        while early || hup.recv().await.is_some() {
            early = false;
            match log::reopen() {
                None => log::event(LogLevel::Warn, "serve", "sighup_ignored", &[]),
                Some(Ok(p)) => log::event(
                    LogLevel::Info,
                    "run",
                    "log_reopened",
                    &[("path", Value::from(p.display().to_string()))],
                ),
                Some(Err(e)) => log::event_everywhere(
                    LogLevel::Error,
                    "run",
                    "log_reopen_failed",
                    &[("error", Value::from(format!("{e:#}")))],
                ),
            }
        }
    });
    let mut term = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())?;
    let shutdown = async move {
        tokio::select! {
            _ = tokio::signal::ctrl_c() => Ok(()),
            _ = term.recv() => Ok(()),
            // A closed channel (no role threads in this process) is not
            // an end: the branch is then disabled.
            Ok(why) = &mut fatal => Err(anyhow::anyhow!("a role thread ended: {why}")),
        }
    };
    tokio::pin!(shutdown);

    if !cfg.roles.contains(&Role::Serve) {
        let r = shutdown.await;
        log::event(LogLevel::Info, "run", "shutdown", &[]);
        return r;
    }

    // The query listener binds now and answers not_ready (after
    // authentication) until a generation is servable (security-gaps §7).
    let auth = build_auth(&cfg, oidc.as_deref(), static_refused, enroll_refused)?;
    let toolset = build_toolset(&cfg)?;
    let http = http_config(&cfg, oidc.as_deref())?;
    let slot = Arc::new(RwLock::new(not_ready_router(
        toolset.clone(),
        auth.clone(),
        &http,
    )));
    if let Some(w) = crate::config::allowed_hosts_warning(&cfg) {
        // R128: the `check-config` warning, at every start too, so an
        // upgrade that skips `check-config` still leaves a line.
        log::event(
            LogLevel::Warn,
            "serve",
            "allowed_hosts_empty",
            &[("detail", Value::from(w))],
        );
    }
    if cfg.serve.transport == Transport::PublishedLoopback {
        // Every start says so (install.md §3.2): the daemon cannot see how
        // its port is published.
        log::event(
            LogLevel::Warn,
            "serve",
            "published_loopback",
            &[
                ("listen", Value::from(cfg.serve.listen.to_string())),
                (
                    "note",
                    Value::from(
                        cfg.serve
                            .published_loopback_note
                            .clone()
                            .unwrap_or_default(),
                    ),
                ),
                (
                    "detail",
                    Value::from(
                        "plaintext bearer tokens: safe only when this container's port is \
                         published to the host's loopback; single-user evaluation mode",
                    ),
                ),
            ],
        );
    }
    let l = listen::bind(cfg.serve.listen)?;
    let query_addr = l.local_addr()?.to_string();
    log::event(
        LogLevel::Info,
        "serve",
        "bound",
        &[
            ("listener", Value::from("query")),
            ("addr", Value::from(query_addr.clone())),
            ("transport", Value::from(cfg.serve.transport.as_str())),
        ],
    );
    let l = Listener {
        name: "query",
        tcp: l,
        app: switch_router(slot.clone()),
        limits: cfg.serve.limits.resolve(ListenerKind::Query),
        tls: if cfg.serve.transport == Transport::Tls {
            Some(tls.context("serve.transport = \"tls\" without [serve.tls]")?)
        } else {
            None
        },
    };
    let (tx, rx) = tokio::sync::oneshot::channel::<()>();
    let server = tokio::spawn(listen::serve(l, async {
        let _ = rx.await;
    }));
    let finish = |r: Result<()>, tx: tokio::sync::oneshot::Sender<()>, server| async move {
        log::event(LogLevel::Info, "serve", "shutdown", &[]);
        let _ = tx.send(());
        let _ = tokio::time::timeout(Duration::from_secs(30), server).await;
        r
    };

    // Until a generation opens: nothing is served (first start, rebuild,
    // restore marker). Only an error on an unchanged CURRENT that is not a
    // format mismatch ends the process (as before).
    let index_dir = cfg.index_dir();
    let policy = cfg
        .index
        .as_ref()
        .and_then(|i| i.on_format_mismatch)
        .unwrap_or_default();
    let set_state = |why: Option<&'static str>| {
        let mut n = not_ready.lock().unwrap_or_else(|e| e.into_inner());
        if *n != why {
            if let Some(w) = why {
                log::event(
                    LogLevel::Info,
                    "serve",
                    "not_ready",
                    &[("reason", Value::from(w))],
                );
            }
            *n = why;
        }
    };
    let (s, app) = loop {
        let before = current_bytes(&index_dir);
        let wait = if before.is_none() {
            // The guard must be gone before set_state locks again.
            let was = *not_ready.lock().unwrap_or_else(|e| e.into_inner());
            set_state(Some(match was {
                Some("rebuilding") => "rebuilding",
                _ => "waiting",
            }));
            Duration::from_millis(100)
        } else {
            let opened = {
                let (cfg, oidc, auth, toolset, http) = (
                    cfg.clone(),
                    oidc.clone(),
                    auth.clone(),
                    toolset.clone(),
                    http.clone(),
                );
                tokio::task::spawn_blocking(move || {
                    open_serving(&cfg, oidc.as_deref(), auth, toolset, &http)
                })
                .await?
            };
            match opened {
                Ok(x) => break x,
                Err(e) => match classify_open_error(e, policy, &before, &index_dir) {
                    OpenFailure::Restored => {
                        set_state(Some("restored"));
                        Duration::from_millis(500)
                    }
                    OpenFailure::Mismatch(e) => {
                        if *not_ready.lock().unwrap_or_else(|e| e.into_inner())
                            != Some("rebuilding")
                        {
                            log::event(
                                LogLevel::Warn,
                                "serve",
                                "index_format_mismatch",
                                &[
                                    ("reason", Value::from(mismatch_reason(&e))),
                                    ("error", Value::from(format!("{e:#}"))),
                                ],
                            );
                        }
                        set_state(Some("rebuilding"));
                        Duration::from_millis(500)
                    }
                    OpenFailure::Moved => Duration::ZERO,
                    OpenFailure::Fatal(e) => return finish(Err(e), tx, server).await,
                },
            }
        };
        tokio::select! {
            r = &mut shutdown => return finish(r, tx, server).await,
            _ = tokio::time::sleep(wait) => {}
        }
    };
    let (core, current) = (s.core.clone(), s.current.clone());
    if serving.set(s).is_err() {
        bail!("serving opened twice");
    }
    // A publish between the open and the slot being set is caught here.
    {
        let (core, current) = (core.clone(), current.clone());
        tokio::task::spawn_blocking(move || log_refresh(core.refresh(current.as_ref()), &current))
            .await?;
    }
    *slot.write().unwrap_or_else(|e| e.into_inner()) = app;
    set_state(None);
    log::event(
        LogLevel::Info,
        "serve",
        "listening",
        &[
            ("listener", Value::from("query")),
            ("addr", Value::from(query_addr)),
            ("generation", Value::from(current.generation())),
            ("transport", Value::from(cfg.serve.transport.as_str())),
        ],
    );
    let poll = Duration::from_secs(cfg.serve.watch_current_s.unwrap_or(5));
    tokio::spawn(watch(core, current, poll, stop));
    let r = shutdown.await;
    finish(r, tx, server).await
}

/// Seconds between lease sweeps **[T]**.
const SWEEP_SECS: u64 = 60;

/// Poll `CURRENT` and sweep leases (the server's `--watch-current`).
async fn watch(core: Arc<Core>, src: Arc<CurrentSource>, poll: Duration, stop: Arc<AtomicBool>) {
    let mut poll = tokio::time::interval(poll);
    let mut sweep = tokio::time::interval(Duration::from_secs(SWEEP_SECS));
    while !stop.load(Ordering::SeqCst) {
        let refresh = tokio::select! {
            _ = poll.tick() => true,
            _ = sweep.tick() => false,
        };
        let (core, src) = (core.clone(), src.clone());
        let done = tokio::task::spawn_blocking(move || {
            if refresh {
                log_refresh(core.refresh(src.as_ref()), &src);
            }
            core.sweep_leases();
        })
        .await;
        if let Err(e) = done {
            log::event(
                LogLevel::Error,
                "serve",
                "watcher_task_failed",
                &[("error", Value::from(e.to_string()))],
            );
        }
    }
}

#[cfg(test)]
mod http_config_tests {
    use super::*;

    fn cfg(mode: &str, extra: &str) -> Config {
        Config::parse(&format!(
            r#"
data_dir = "/nonexistent"
roles = ["serve"]

[serve]
listen = "127.0.0.1:0"

[auth]
mode = "{mode}"
{extra}
"#
        ))
        .unwrap()
    }

    const OIDC: &str = r#"
[auth.oidc]
issuer = "https://idp.example.test/realms/r"
audience = "lanternfish"
principal_prefix = "oidc:"
"#;

    /// The RFC 9728 document and its challenge exist only in OIDC mode
    /// with `auth.oidc.resource`; static tokens and an OIDC config
    /// without the key keep the plain `Bearer` challenge and no document.
    #[test]
    fn resource_metadata_only_in_oidc_mode_with_the_key() {
        let with = cfg(
            "oidc",
            &format!("{OIDC}resource = \"https://search.example.test/mcp\"\n"),
        );
        let m = http_config(&with, None).unwrap().resource_metadata.unwrap();
        assert_eq!(m.resource(), "https://search.example.test/mcp");
        let doc: Value = serde_json::from_slice(m.body()).unwrap();
        assert_eq!(
            doc["authorization_servers"],
            serde_json::json!(["https://idp.example.test/realms/r"])
        );
        assert!(
            http_config(&cfg("oidc", OIDC), None)
                .unwrap()
                .resource_metadata
                .is_none()
        );
        assert!(
            http_config(&cfg("static", ""), None)
                .unwrap()
                .resource_metadata
                .is_none()
        );
    }
}

#[cfg(test)]
mod lock_held_tests {
    use super::*;

    /// A lock busy run after run is quiet until `LOCK_HELD_FAILING`, then
    /// shows as failing with reason `index_lock_held`; a run error that
    /// began first keeps its own (unnamed) reason.
    #[test]
    fn a_lock_held_past_the_bound_shows_as_failing() {
        let now = Instant::now() + Duration::from_secs(3600);
        let mut st = IndexState {
            lock_busy_since: Some(now - Duration::from_secs(599)),
            ..IndexState::default()
        };
        let s = st.snapshot(now);
        assert_eq!((s.failing_s, s.failing_reason), (None, None));
        st.lock_busy_since = Some(now - LOCK_HELD_FAILING);
        let s = st.snapshot(now);
        assert_eq!(
            (s.failing_s, s.failing_reason),
            (Some(600), Some("index_lock_held"))
        );
        st.failing_since = Some(now - Duration::from_secs(900));
        let s = st.snapshot(now);
        assert_eq!((s.failing_s, s.failing_reason), (Some(900), None));
        st.failing_since = Some(now - Duration::from_secs(60));
        let s = st.snapshot(now);
        assert_eq!(
            (s.failing_s, s.failing_reason),
            (Some(600), Some("index_lock_held"))
        );
        st.lock_busy_since = None;
        let s = st.snapshot(now);
        assert_eq!((s.failing_s, s.failing_reason), (Some(60), None));
    }
}

#[cfg(test)]
mod disk_floor_tests {
    use super::*;

    /// R125: a run skipped for the disk floor shows on `/readyz` as the
    /// index role failing with reason `disk_floor`, from the first skip
    /// (it cannot clear by itself), and clears with the next run that is not
    /// skipped.
    #[test]
    fn a_disk_floor_skip_shows_as_failing_with_its_reason() {
        let now = Instant::now() + Duration::from_secs(3600);
        let mut st = IndexState::default();
        let s = st.snapshot(now);
        assert_eq!((s.failing_s, s.failing_reason), (None, None));
        st.disk_floor_since = Some(now - Duration::from_secs(30));
        let s = st.snapshot(now);
        assert_eq!(
            (s.failing_s, s.failing_reason),
            (Some(30), Some("disk_floor"))
        );
        // It outranks a lock held longer, and an older run error keeps its
        // age but the reason is still the disk.
        st.lock_busy_since = Some(now - Duration::from_secs(900));
        st.failing_since = Some(now - Duration::from_secs(120));
        let s = st.snapshot(now);
        assert_eq!(
            (s.failing_s, s.failing_reason),
            (Some(120), Some("disk_floor"))
        );
        st.disk_floor_since = None;
        st.lock_busy_since = None;
        let s = st.snapshot(now);
        assert_eq!((s.failing_s, s.failing_reason), (Some(120), None));
    }

    /// R158 review M1: a run whose error is a format mismatch of the
    /// served generation is not a skip, so it ends an open disk-floor
    /// episode (outcome `format_mismatch`) before the loop moves the index
    /// aside. Otherwise a `move_aside` refused for room would leave
    /// `index_failing_reason` at `disk_floor` with the floor satisfied.
    #[test]
    fn a_format_mismatch_run_ends_the_disk_floor_episode() {
        use lanternfish_index::refusal::NeedsRebuild;
        let now = Instant::now() + Duration::from_secs(3600);
        let mut st = IndexState {
            disk_floor_since: Some(now - Duration::from_secs(30)),
            disk_floor_skips: 3,
            ..IndexState::default()
        };
        // A skip keeps the episode open.
        let skip = Ok(RunOutcome::DiskFloor {
            free_bytes: Some(1),
        });
        assert_eq!(st.end_disk_floor_episode(run_outcome(&skip, false)), None);
        assert_eq!(st.snapshot(now).failing_reason, Some("disk_floor"));
        let r: Result<RunOutcome> = Err(anyhow::Error::new(NeedsRebuild(
            RebuildReason::FormatVersion,
        ))
        .context("reading the base rules"));
        assert!(is_format_mismatch(r.as_ref().unwrap_err()));
        let ended = st.end_disk_floor_episode(run_outcome(&r, true));
        assert_eq!(
            ended,
            Some((now - Duration::from_secs(30), 3, "format_mismatch"))
        );
        let s = st.snapshot(now);
        assert_eq!((s.failing_s, s.failing_reason), (None, None));
        // Once per episode.
        assert_eq!(st.end_disk_floor_episode(run_outcome(&r, true)), None);
        // The same error not found a mismatch of the served generation is
        // a plain failure.
        assert_eq!(run_outcome(&r, false), Some("failed"));
    }

    /// `/readyz` `serve.not_ready`: `waiting` becomes `disk_floor` while
    /// the index role cannot build for lack of disk; `rebuilding` and
    /// `restored` keep their own names; nothing is invented when serving.
    #[test]
    fn not_ready_names_the_disk_floor_while_waiting() {
        assert_eq!(
            not_ready_reason(Some("waiting"), false, false),
            Some("waiting")
        );
        assert_eq!(
            not_ready_reason(Some("waiting"), false, true),
            Some("disk_floor")
        );
        assert_eq!(
            not_ready_reason(Some("waiting"), true, true),
            Some("rebuilding")
        );
        assert_eq!(
            not_ready_reason(Some("restored"), false, true),
            Some("restored")
        );
        assert_eq!(not_ready_reason(None, false, true), None);
    }
}

#[cfg(test)]
mod startup_reason_tests {
    use super::*;
    use lanternfish_scm::cost::Tier;
    use lanternfish_scm::model::{HostRepoId, RepoKey};
    use lanternfish_scm::store::{RepoState, ScheduleRow};

    fn row() -> ScheduleRow {
        ScheduleRow {
            repo: RepoKey::new(
                HostId::new("local").unwrap(),
                HostRepoId::new("git://h/big.git".to_string()).unwrap(),
            ),
            tier: Tier::Bootstrap,
            next_due: UnixMillis(9),
            interval_s: 300.0,
            lambda: 0.0,
            last_poll_at: None,
            last_change_at: None,
            hinted_at: None,
            consecutive_failures: 0,
            last_error: None,
            hook_trusted: false,
            confirmed_at: None,
        }
    }

    /// Install review (LOW): a repository quarantined on its first fetch
    /// (over the size cap; `plan_idle` records no poll and no failure) is
    /// reported `quarantined`, not `not_fetched`.
    #[test]
    fn a_quarantined_repository_is_reported_as_such() {
        let row = row();
        assert_eq!(
            unserved_reason(Some(&row), Some(&row), Some(RepoState::Quarantined)),
            "quarantined"
        );
        assert_eq!(
            unserved_reason(Some(&row), Some(&row), Some(RepoState::Active)),
            "not_fetched"
        );
    }

    /// Install review (LOW, round 4): a fetch that finishes while the
    /// startup index run is going is not in what that run built; the
    /// repository is reported as fetched and waiting for the next run, not
    /// as having nothing to index. A fetch before the run that left it
    /// unserved is `no_ref`.
    #[test]
    fn a_fetch_during_the_index_run_is_not_no_ref() {
        let active = Some(RepoState::Active);
        // Never fetched, or failed, when the run began; fetched since.
        let mut now = row();
        now.last_poll_at = Some(UnixMillis(2_000));
        let mut failed = row();
        failed.consecutive_failures = 1;
        for before in [None, Some(row()), Some(failed)] {
            assert_eq!(
                unserved_reason(Some(&now), before.as_ref(), active),
                "fetched_not_indexed_yet",
                "{before:?}"
            );
        }
        // Fetched again since an earlier success.
        let mut earlier = row();
        earlier.last_poll_at = Some(UnixMillis(1_000));
        assert_eq!(
            unserved_reason(Some(&now), Some(&earlier), active),
            "fetched_not_indexed_yet"
        );
        // The same success the run saw, and still nothing served.
        assert_eq!(unserved_reason(Some(&now), Some(&now), active), "no_ref");
    }
}

#[cfg(test)]
mod freshness_tests {
    use super::*;
    use lanternfish_scm::caps::HostCaps;
    use lanternfish_scm::guard::{GuardConfig, GuardMode, SweepObservation, assess};
    use lanternfish_scm::model::{
        Granularity, HostRepoId, IdentityId, PermSnapshot, RepoKey, RepoMeta, SnapshotScope,
        Visibility,
    };
    use lanternfish_scm::store::{HostRecord, RepoState};

    /// Review M-A: the mark advances from what this process last read by
    /// the monotonic time since, never past the wall clock and with no
    /// slack; a fresh store starts at the wall clock; a process's first
    /// read of an existing mark raises nothing.
    #[test]
    fn high_water_advances_by_real_elapsed_only() {
        let m = UnixMillis(1_000_000);
        let year = UnixMillis(m.0 + 365 * 86_400_000);
        let min = Duration::from_secs(60);
        assert_eq!(
            high_water_candidate(None, UnixMillis(5), None),
            Some(UnixMillis(5))
        );
        assert_eq!(high_water_candidate(Some(m), year, None), None);
        // A normal tick: the wall clock.
        assert_eq!(
            high_water_candidate(Some(m), UnixMillis(1_060_000), Some((m, min))),
            Some(UnixMillis(1_060_000))
        );
        // A year ahead: exactly the real time elapsed, no more.
        assert_eq!(
            high_water_candidate(Some(m), year, Some((m, min))),
            Some(UnixMillis(m.0 + 60_000))
        );
        // Another process raised it meanwhile: never lowered, and this
        // process adds its elapsed to what it read, not to the new mark.
        let other = UnixMillis(m.0 + 50_000);
        assert_eq!(
            high_water_candidate(Some(other), year, Some((m, min))),
            Some(UnixMillis(m.0 + 60_000))
        );
        assert_eq!(
            high_water_candidate(Some(UnixMillis(m.0 + 70_000)), year, Some((m, min))),
            None
        );
        // A clock behind the mark: nothing to raise.
        assert_eq!(
            high_water_candidate(Some(m), UnixMillis(10), Some((m, min))),
            None
        );
    }

    /// R151: a failing freshness read is logged on the first check, then
    /// hourly while it lasts, and its end once; a working read logs nothing.
    #[test]
    fn an_unreadable_freshness_is_warned_hourly_and_its_end_once() {
        let mut w = None;
        assert_eq!(unreadable_step(&mut w, false, 0), None);
        assert_eq!(
            unreadable_step(&mut w, true, 10),
            Some("perm_freshness_unreadable")
        );
        assert_eq!(unreadable_step(&mut w, true, 70), None);
        let hour = 10 + ops::SWEEP_WARN_REPEAT_S;
        assert_eq!(unreadable_step(&mut w, true, hour - 1), None);
        assert_eq!(
            unreadable_step(&mut w, true, hour),
            Some("perm_freshness_unreadable")
        );
        assert_eq!(
            unreadable_step(&mut w, false, hour + 60),
            Some("perm_freshness_readable")
        );
        assert_eq!(unreadable_step(&mut w, false, hour + 120), None);
        assert_eq!(
            unreadable_step(&mut w, true, hour + 180),
            Some("perm_freshness_unreadable")
        );
    }

    /// Review M-A: with N processes on wall clocks a year fast, each
    /// raising at its own interleaved times, the mark never gets ahead of
    /// real time by more than it started (zero here): every raise is an
    /// earlier read plus the real time since that read.
    #[test]
    fn n_processes_on_fast_clocks_cannot_push_the_mark_ahead_of_real_time() {
        let fast = 365 * 86_400_000;
        let mut mark = Some(UnixMillis(0));
        // (period ms, phase ms, last read (mark, at real ms)).
        type Proc = (i64, i64, Option<(UnixMillis, i64)>);
        let mut procs: Vec<Proc> = vec![
            (60_000, 0, None),
            (60_000, 7_000, None),
            (13_000, 3_000, None),
            (1, 0, None),
        ];
        for t in 0..600_000i64 {
            for (period, phase, last) in &mut procs {
                if (t - *phase) % *period != 0 || t < *phase {
                    continue;
                }
                let l = last.map(|(r, at)| (r, Duration::from_millis((t - at) as u64)));
                if let Some(c) = high_water_candidate(mark, UnixMillis(t + fast), l) {
                    mark = Some(c);
                }
                *last = Some((mark.unwrap(), t));
            }
            assert!(mark.unwrap().0 <= t, "mark {mark:?} ahead of real time {t}");
        }
        assert!(mark.unwrap().0 >= 599_000, "the mark kept up: {mark:?}");
    }

    /// Review M-A (a, b): the clock reported behind the mark, and the warning
    /// past the threshold says what is judged at the mark, why, and the
    /// remedy.
    #[test]
    fn a_clock_behind_the_mark_is_reported_and_warned() {
        let wall = UnixMillis(1_000_000);
        assert_eq!(clock_behind_mark_s(None, wall), None);
        assert_eq!(clock_behind_mark_s(Some(UnixMillis(10)), wall), Some(0));
        assert_eq!(
            clock_behind_mark_s(Some(UnixMillis(1_300_999)), wall),
            Some(300)
        );
        assert!(clock_behind_warning(CLOCK_BEHIND_WARN_S).is_none());
        let w = clock_behind_warning(CLOCK_BEHIND_WARN_S + 1).unwrap();
        for needle in [
            "301 s",
            "judged",
            "stepped back",
            "reset-clock-mark",
            "only when",
        ] {
            assert!(w.contains(needle), "{needle}: {w}");
        }
    }

    /// Review M4: a sweep that "finishes" while its evidence stays frozen
    /// (ADO with a failing project listing dates every snapshot by the
    /// cached listing) must still warn: the report follows the oldest
    /// evidence served, not loop completion.
    #[test]
    fn frozen_evidence_warns_even_when_sweeps_finish() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("s.sqlite");
        let mut st = Store::open(&path).unwrap();
        let h = HostId::new("ado").unwrap();
        let now = UnixMillis(1_800_000_000_000);
        let max = 86_400u64;
        st.upsert_host(
            &HostRecord {
                id: h.clone(),
                base_url: "https://dev.azure.example.test/o".into(),
                caps: HostCaps::defaults(HostKind::AdoServices),
                guard_mode: GuardMode::FailClosed,
            },
            UnixMillis(1),
        )
        .unwrap();
        let k = RepoKey::new(h.clone(), HostRepoId::new("r1").unwrap());
        st.upsert_repo(
            &RepoMeta {
                key: k.clone(),
                repo_id: "r1".into(),
                clone_url: "https://dev.azure.example.test/o/p/_git/r1".into(),
                default_branch: Some("refs/heads/main".into()),
                visibility: Visibility::Private,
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
        let frozen = UnixMillis(now.0 - (max as i64 * 600));
        let ok = assess(
            &GuardConfig::default(),
            &SweepObservation {
                covered: 1,
                ..Default::default()
            },
        );
        let sw = st
            .begin_sweep(&h, "sync", "repo", UnixMillis(now.0 - 5_000))
            .unwrap();
        st.commit_perm_snapshot(
            &PermSnapshot {
                scope: SnapshotScope::Repo { repo: k },
                as_of: frozen,
                granularity: Granularity::Repo,
                grants: vec![],
                visibility: None,
                complete: true,
                lossy: vec![],
                identity: IdentityId("sync".into()),
            },
            &ok,
            Some(sw),
            UnixMillis(now.0 - 4_000),
        )
        .unwrap();
        st.finish_sweep(sw, 1, UnixMillis(now.0 - 1_000)).unwrap();
        let staleness = Staleness {
            hosts: [("ado".to_string(), max)].into(),
            default: max,
        };
        let r = perm_freshness(&path, &staleness, now).unwrap();
        assert_eq!(r.len(), 1);
        assert!(r[0].sweep_age_s.unwrap() < 10, "{r:?}");
        assert!(
            r[0].warning(),
            "frozen evidence at 60% of max_staleness is not reported: {r:?}"
        );
    }

    /// Review L-b: one repo whose reads keep failing no longer pins the
    /// evidence age for good. The age covers evidence still honoured
    /// (a served quarantined repo included); the aged-out repo is counted
    /// apart, and the warning says which of the two it is.
    #[test]
    fn one_failing_repo_does_not_pin_the_evidence_age() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("s.sqlite");
        let mut st = Store::open(&path).unwrap();
        let h = HostId::new("ga").unwrap();
        let now = UnixMillis(1_800_000_000_000);
        let max = 86_400u64;
        st.upsert_host(
            &HostRecord {
                id: h.clone(),
                base_url: "https://gitea.example.test".into(),
                caps: HostCaps::defaults(HostKind::Gitea),
                guard_mode: GuardMode::FailClosed,
            },
            UnixMillis(1),
        )
        .unwrap();
        let ok = assess(
            &GuardConfig::default(),
            &SweepObservation {
                covered: 1,
                ..Default::default()
            },
        );
        let mut repo = |name: &str, as_of: UnixMillis| {
            let k = RepoKey::new(h.clone(), HostRepoId::new(name).unwrap());
            st.upsert_repo(
                &RepoMeta {
                    key: k.clone(),
                    repo_id: name.into(),
                    clone_url: format!("https://gitea.example.test/o/{name}.git"),
                    default_branch: Some("refs/heads/main".into()),
                    visibility: Visibility::Private,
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
            st.commit_perm_snapshot(
                &PermSnapshot {
                    scope: SnapshotScope::Repo { repo: k.clone() },
                    as_of,
                    granularity: Granularity::Repo,
                    grants: vec![],
                    visibility: None,
                    complete: true,
                    lossy: vec![],
                    identity: IdentityId("sync".into()),
                },
                &ok,
                None,
                UnixMillis(3),
            )
            .unwrap();
            k
        };
        repo("failing", UnixMillis(now.0 - 2 * max as i64 * 1000));
        let q = repo("quarantined", UnixMillis(now.0 - 100_000));
        repo("fresh", UnixMillis(now.0 - 10_000));
        st.set_repo_state(&q, RepoState::Quarantined, "test", UnixMillis(4))
            .unwrap();
        let sw = st
            .begin_sweep(&h, "sync", "repo", UnixMillis(now.0 - 5_000))
            .unwrap();
        st.finish_sweep(sw, 3, UnixMillis(now.0 - 1_000)).unwrap();
        let staleness = Staleness {
            hosts: [("ga".to_string(), max)].into(),
            default: max,
        };
        let r = perm_freshness(&path, &staleness, now).unwrap();
        assert_eq!(r[0].evidence_age_s, Some(100), "{r:?}");
        assert_eq!(r[0].evidence_aged_out, 1, "{r:?}");
        // Review L-ii: the stuck repo does not hold the host warning.
        assert_eq!(r[0].warning_reason(), None, "{r:?}");
        let mut f = r[0].clone();
        f.evidence_age_s = Some(max * 6 / 10);
        assert_eq!(f.warning_reason(), Some("evidence_old"));
        f.sweep_age_s = Some(max * 6 / 10);
        assert_eq!(f.warning_reason(), Some("sweep_old"));
    }

    /// A store with one host and the given repos, each with a current repo
    /// snapshot dated as given.
    fn store_with(path: &std::path::Path, repos: &[(&str, UnixMillis)]) -> (Store, HostId) {
        let mut st = Store::open(path).unwrap();
        let h = HostId::new("gl").unwrap();
        st.upsert_host(
            &HostRecord {
                id: h.clone(),
                base_url: "https://gitlab.example.test".into(),
                caps: HostCaps::defaults(HostKind::GitLab),
                guard_mode: GuardMode::FailClosed,
            },
            UnixMillis(1),
        )
        .unwrap();
        let ok = assess(
            &GuardConfig::default(),
            &SweepObservation {
                covered: 1,
                ..Default::default()
            },
        );
        for (name, as_of) in repos {
            let k = RepoKey::new(h.clone(), HostRepoId::new(*name).unwrap());
            st.upsert_repo(
                &RepoMeta {
                    key: k.clone(),
                    repo_id: (*name).into(),
                    clone_url: format!("https://gitlab.example.test/o/{name}.git"),
                    default_branch: Some("refs/heads/main".into()),
                    visibility: Visibility::Internal,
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
            st.commit_perm_snapshot(
                &PermSnapshot {
                    scope: SnapshotScope::Repo { repo: k },
                    as_of: *as_of,
                    granularity: Granularity::Repo,
                    grants: vec![],
                    visibility: None,
                    complete: true,
                    lossy: vec![],
                    identity: IdentityId("sync".into()),
                },
                &ok,
                None,
                UnixMillis(3),
            )
            .unwrap();
        }
        (st, h)
    }

    /// Review L-iii: the report is judged at the instant `evaluate` judges
    /// at, the wall clock raised to the clock high-water mark: evidence
    /// honoured by the wall clock but refused at the mark counts as aged
    /// out.
    #[test]
    fn the_report_is_judged_at_the_mark() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("s.sqlite");
        let now = UnixMillis(1_800_000_000_000);
        let max = 86_400u64;
        let day = max as i64 * 1000;
        let (mut st, _) = store_with(&path, &[("r1", UnixMillis(now.0 - day * 9 / 10))]);
        let staleness = Staleness {
            hosts: [("gl".to_string(), max)].into(),
            default: max,
        };
        let r = perm_freshness(&path, &staleness, now).unwrap();
        assert_eq!(r[0].evidence_aged_out, 0, "{r:?}");
        st.raise_clock_high_water(UnixMillis(now.0 + day / 5))
            .unwrap();
        let r = perm_freshness(&path, &staleness, now).unwrap();
        assert_eq!(
            (r[0].evidence_age_s, r[0].evidence_aged_out),
            (None, 1),
            "evidence refused at the mark was reported as honoured: {r:?}"
        );
    }

    /// Review L-iii: the evidence behind a derived grant (`evidence_as_of`,
    /// e.g. GitLab's internal path) shows in the evidence age, though the
    /// repo's own snapshot is fresh.
    #[test]
    fn derived_grant_evidence_shows_in_the_report() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("s.sqlite");
        let now = UnixMillis(1_800_000_000_000);
        let max = 86_400u64;
        let day = max as i64 * 1000;
        let (mut st, h) = store_with(&path, &[("r1", UnixMillis(now.0 - 10_000))]);
        let ok = assess(
            &GuardConfig::default(),
            &SweepObservation {
                covered: 1,
                ..Default::default()
            },
        );
        st.commit_perm_snapshot(
            &PermSnapshot {
                scope: SnapshotScope::User {
                    account: lanternfish_scm::model::HostAccount {
                        host: h.clone(),
                        account: "7".into(),
                    },
                },
                as_of: UnixMillis(now.0 - 5_000),
                granularity: Granularity::Repo,
                grants: vec![lanternfish_scm::model::Grant {
                    subject: lanternfish_scm::model::Subject::Account("7".into()),
                    unit: lanternfish_scm::model::AclUnit::Repo {
                        repo: RepoKey::new(h.clone(), HostRepoId::new("r1").unwrap()),
                    },
                    level: None,
                    evidence_as_of: Some(UnixMillis(now.0 - day * 7 / 10)),
                }],
                visibility: None,
                complete: true,
                lossy: vec![],
                identity: IdentityId("sync".into()),
            },
            &ok,
            None,
            UnixMillis(4),
        )
        .unwrap();
        let staleness = Staleness {
            hosts: [("gl".to_string(), max)].into(),
            default: max,
        };
        let r = perm_freshness(&path, &staleness, now).unwrap();
        assert_eq!(r[0].evidence_age_s, Some(max * 7 / 10), "{r:?}");
        assert_eq!(r[0].warning_reason(), Some("evidence_old"), "{r:?}");
    }

    /// The `lf_perm_evidence_age_seconds` line of `report`'s metrics.
    fn evidence_gauge(report: &[ops::PermFreshness]) -> String {
        struct Src(Vec<ops::PermFreshness>);
        impl ops::OpsSource for Src {
            fn serving_generation(&self) -> Option<u64> {
                Some(1)
            }
            fn store_ok(&self) -> bool {
                true
            }
            fn perm_stats(&self) -> (u64, u64, u64) {
                (0, 0, 0)
            }
            fn refresh_failing_s(&self) -> Option<u64> {
                None
            }
            fn perm_freshness(&self) -> Option<Vec<ops::PermFreshness>> {
                Some(self.0.clone())
            }
        }
        ops::metrics_text(&Src(report.to_vec()))
            .lines()
            .find(|l| l.starts_with("lf_perm_evidence_age_seconds{"))
            .unwrap_or_default()
            .to_string()
    }

    /// R149 (R74 Track A F2): once every repo's evidence is past
    /// `max_staleness` (every answer refused), the evidence gauge keeps
    /// the true age, the newest evidence's, so "age above the bound"
    /// fires and holds while the cause lasts; it does not fall to -1. At
    /// the crossing it runs on with no jump: the last repo to age out is
    /// the newest. -1 is kept for a host with no evidence at all. The
    /// report's own `evidence_age_s` (`/readyz`, the warnings) still
    /// counts honoured evidence only (review L-b).
    #[test]
    fn the_evidence_gauge_keeps_the_age_past_max_staleness() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("s.sqlite");
        let now = UnixMillis(1_800_000_000_000);
        let max = 600u64;
        let ms = max as i64 * 1000;
        let (_st, _) = store_with(
            &path,
            &[
                ("old", UnixMillis(now.0 - 3 * ms)),
                ("newest", UnixMillis(now.0 - ms - 2_000)),
            ],
        );
        let staleness = Staleness {
            hosts: [("gl".to_string(), max)].into(),
            default: max,
        };
        let r = perm_freshness(&path, &staleness, now).unwrap();
        assert_eq!((r[0].evidence_age_s, r[0].evidence_aged_out), (None, 2));
        assert_eq!(
            evidence_gauge(&r),
            format!("lf_perm_evidence_age_seconds{{host=\"gl\"}} {}", max + 2),
            "{r:?}"
        );
        // Just before the crossing the newest is honoured: the same series.
        let r = perm_freshness(&path, &staleness, UnixMillis(now.0 - 3_000)).unwrap();
        assert_eq!(r[0].evidence_age_s, Some(max - 1), "{r:?}");
        assert_eq!(
            evidence_gauge(&r),
            format!("lf_perm_evidence_age_seconds{{host=\"gl\"}} {}", max - 1)
        );
        // No evidence at all: -1.
        let empty = dir.path().join("e.sqlite");
        let (_e, _) = store_with(&empty, &[]);
        let r = perm_freshness(&empty, &staleness, now).unwrap();
        assert_eq!(
            evidence_gauge(&r),
            "lf_perm_evidence_age_seconds{host=\"gl\"} -1",
            "{r:?}"
        );
    }

    /// A raise of the clock mark that fails is kept from its first failure
    /// until one works.
    #[test]
    fn a_failing_clock_mark_is_noted_until_a_raise_works() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("s.sqlite");
        let failing = Mutex::new(None);
        let mut last = None;
        // A directory in the store's place: it cannot be opened.
        std::fs::create_dir(&path).unwrap();
        assert!(raise_high_water_noted(&path, &mut last, &failing).is_err());
        let since = *failing.lock().unwrap();
        assert!(since.is_some());
        assert!(raise_high_water_noted(&path, &mut last, &failing).is_err());
        assert_eq!(*failing.lock().unwrap(), since, "the first failure");
        std::fs::remove_dir(&path).unwrap();
        assert!(
            raise_high_water_noted(&path, &mut last, &failing)
                .unwrap()
                .is_some()
        );
        assert_eq!(*failing.lock().unwrap(), None);
    }

    /// Review L-i: how far the mark trails the wall clock.
    #[test]
    fn clock_mark_lag_is_reported() {
        let wall = UnixMillis(1_000_000);
        assert_eq!(clock_mark_lag_s(None, wall), None);
        assert_eq!(clock_mark_lag_s(Some(UnixMillis(2_000_000)), wall), Some(0));
        assert_eq!(clock_mark_lag_s(Some(UnixMillis(399_000)), wall), Some(601));
    }
}

#[cfg(test)]
mod acted_reason_tests {
    use super::*;

    /// R67 (design re-read): on the in-run path the keep decision
    /// takes either refusal that keeps the old directory, the run's or the
    /// probe's, so two faults at once never delete a kept directory.
    #[test]
    fn either_refusal_that_keeps_old_keeps_it() {
        let keeps: Vec<RebuildReason> = RebuildReason::ALL
            .into_iter()
            .filter(|r| r.keeps_old())
            .collect();
        let not: Vec<RebuildReason> = RebuildReason::ALL
            .into_iter()
            .filter(|r| !r.keeps_old())
            .collect();
        assert!(!keeps.is_empty() && !not.is_empty());
        for run in RebuildReason::ALL {
            for probe in RebuildReason::ALL.map(Some).into_iter().chain([None]) {
                let acted = acted_reason(run, probe);
                let want = run.keeps_old() || probe.is_some_and(RebuildReason::keeps_old);
                assert_eq!(acted.keeps_old(), want, "{run:?} {probe:?}");
                if !probe.is_some_and(|p| p.keeps_old() && !run.keeps_old()) {
                    assert_eq!(acted, run, "{run:?} {probe:?}");
                }
            }
        }
    }
}

#[cfg(test)]
mod outbox_status_tests {
    use super::*;
    use lanternfish_scm::store::OutboxCounts;

    /// R68: the operator's outbox counts from a real store holding rows a
    /// newer release wrote (raw SQL, as R55's tests write them) next to
    /// one this build delivers.
    #[test]
    fn outbox_status_counts_pending_and_held_rows() {
        let dir = tempfile::tempdir().unwrap();
        let path = lanternfish_scm::store::default_path(dir.path());
        drop(Store::open(&path).unwrap());
        assert_eq!(outbox_status(&path), Some(OutboxCounts::default()));
        let c = rusqlite::Connection::open(&path).unwrap();
        let row = |kind: &str, tag: &str, payload: &str| {
            let id = *blake3::hash(tag.as_bytes()).as_bytes();
            c.execute(
                "INSERT INTO outbox (kind, event_id, payload_json, created_at) VALUES (?1, ?2, ?3, 1)",
                rusqlite::params![kind, id.to_vec(), payload],
            )
            .unwrap();
        };
        let repo = r#"{"host":"h","repo":"r"}"#;
        row(
            "repo",
            "known",
            &format!(r#"{{"kind":"gone","repo":{repo}}}"#),
        );
        row(
            "repo",
            "newer",
            &format!(r#"{{"kind":"unquarantined","repo":{repo}}}"#),
        );
        c.pragma_update(None, "ignore_check_constraints", true)
            .unwrap();
        row("sbom", "sbom", "{}");
        drop(c);
        assert_eq!(
            outbox_status(&path),
            Some(OutboxCounts {
                pending: 1,
                held: 2
            })
        );
        // No store: no reading, so the gauges are absent rather than 0.
        assert_eq!(outbox_status(&dir.path().join("missing.sqlite")), None);
    }
}
