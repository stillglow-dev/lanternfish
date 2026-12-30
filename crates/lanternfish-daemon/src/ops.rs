//! The operator listener (design `e2e.md` §6.3, E8): `/healthz`,
//! `/readyz` and `/metrics`. It carries operator signals (generation
//! numbers, cache counters) and never shares a listener with queries. No
//! label or body field names a repo, ref, path, principal or query.
//!
//! # Who can read it
//!
//! With `ops.token`, whoever has that, so the operator and their monitoring.
//! **Without one, any local user of the machine** (threat model O4, R4), who may
//! as well be a client with a view of some repositories only. The counts of
//! `[scip]` are of the whole index, so they are left out then ([`metrics`]), and
//! `/readyz` says of it only whether it is configured.

use std::collections::BTreeMap;
use std::sync::Arc;

use axum::Router;
use axum::extract::State;
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use serde_json::json;

use crate::scip::ScipStatus;

/// Content rules served versus configured (D42; content-rules design §14).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ContentRulesStatus {
    pub served_max_content_bytes: u64,
    pub served_fingerprint: String,
    /// `(max_content_bytes, fingerprint)` the index role of this process
    /// is configured with; `None` on a node without the index role (a
    /// serve-only node cannot know what its index writer is configured
    /// with, so it claims nothing about a pending rebuild).
    pub configured: Option<(u64, String)>,
    /// Why the index role defers the rebuild (`disk_headroom`,
    /// `backoff_after_failure`, `lock_busy`), if it does (review M2).
    pub rebuild_deferred: Option<&'static str>,
}

impl ContentRulesStatus {
    /// From the served rules, and the configured ones on an index node.
    pub fn of(
        served: &lanternfish_core::SkipRules,
        configured: Option<&lanternfish_core::SkipRules>,
        rebuild_deferred: Option<&'static str>,
    ) -> Self {
        ContentRulesStatus {
            served_max_content_bytes: served.max_file_size,
            served_fingerprint: served.fingerprint(),
            configured: configured.map(|c| (c.max_file_size, c.fingerprint())),
            rebuild_deferred,
        }
    }

    /// A full rebuild under the configured rules is pending, running or
    /// deferred; `None` without an index role.
    pub fn rebuild_pending(&self) -> Option<bool> {
        self.configured
            .as_ref()
            .map(|(_, fp)| *fp != self.served_fingerprint)
    }

    /// The operator line for a deferred rebuild, if any.
    pub fn deferred_note(&self) -> Option<&'static str> {
        match self.rebuild_deferred? {
            "disk_headroom" => Some("rules rebuild deferred: not enough disk"),
            "lock_busy" => Some("rules rebuild deferred: index lock busy, retrying next run"),
            _ => Some("rules rebuild deferred: backing off after a failed rebuild"),
        }
    }
}

/// What the operator endpoints read.
/// One Bitbucket Cloud sync host, for the operator listener (R78).
#[derive(Debug, Clone, Default, PartialEq)]
pub struct BbcOps {
    pub host: String,
    /// [`crate::bbc::BbcStatus::discovery_hints`].
    pub discovery_hints: Option<u64>,
    /// [`crate::bbc::BbcStatus::sweep_over_budget`] is set.
    pub sweep_over_budget: bool,
    /// R115: [`crate::bbc::BbcStatus::pass_progress`].
    pub pass_progress: Option<f64>,
    /// R115: [`crate::bbc::BbcStatus::pass_seconds`].
    pub pass_seconds: Option<u64>,
    /// R119: [`crate::bbc::BbcStatus::sweep_sizing`]'s band.
    pub sweep_size_band: Option<crate::estimate::SweepBand>,
    /// Per sync identity, by role.
    pub tokens: Vec<BbcToken>,
}

/// One Bitbucket Cloud sync identity's last credential check (R78, S1).
#[derive(Debug, Clone, Default, PartialEq)]
pub struct BbcToken {
    /// `perms`, `inventory` or `hooks`: never an account.
    pub role: String,
    /// Whole days left on a declared expiry of a token that is ok.
    pub days_left: Option<i64>,
    /// Passed its last check (within a day) and not refused since;
    /// `None`: not checked yet.
    pub ok: Option<bool>,
}

pub trait OpsSource: Send + Sync {
    /// Completed and failed graph write commands on the local sync role.
    fn commit_graph_writes(&self) -> Option<(u64, u64)> {
        None
    }

    /// The internal generation served, if any.
    fn serving_generation(&self) -> Option<u64>;
    /// The permission store answers.
    fn store_ok(&self) -> bool;
    /// `(view cache hits, misses, unbound repos)`.
    fn perm_stats(&self) -> (u64, u64, u64);
    /// Seconds the generation watcher has been failing, if it is.
    fn refresh_failing_s(&self) -> Option<u64>;
    /// The index role's state, when this process runs it.
    fn index_status(&self) -> Option<IndexStatus> {
        None
    }
    /// Content verification on the serve role's reads (D40), when this
    /// process serves.
    fn verify_status(&self) -> Option<VerifyStatus> {
        None
    }
    /// The OIDC layer's state, in OIDC mode (design `deploy.md` §2.7).
    fn oidc_status(&self) -> Option<OidcStatus> {
        None
    }
    /// Bearer tokens refused in static-token mode, when this process
    /// serves in that mode (`lf_auth_failures_total{mode="static"}`).
    fn static_auth_refused(&self) -> Option<u64> {
        None
    }
    /// Enrolled-token refusals by reason (R124), with
    /// `auth.enrollment_key` only.
    fn enrolled_auth_refused(&self) -> Option<[(&'static str, u64); 4]> {
        None
    }
    /// The content rules served versus configured (D42), when this
    /// process serves.
    fn content_rules_status(&self) -> Option<ContentRulesStatus> {
        None
    }
    /// Why the query listener answers `not_ready` (`waiting`, `rebuilding`
    /// or `restored`; security-gaps §7), or `None` when it serves or this
    /// process has no serve role.
    fn serve_not_ready(&self) -> Option<&'static str> {
        None
    }
    /// The store was restored and some configured host has not resynced
    /// since (security-gaps §6).
    fn perm_restored(&self) -> bool {
        false
    }
    /// Fetch-time object-check state (TM-G8): `(refusals in this
    /// process, repos with an open sync error)`, when the store reads.
    fn sync_status(&self) -> Option<(u64, u64)> {
        None
    }
    /// The store's outbox (R68): undelivered sync events this build
    /// delivers, and those it holds because a newer release wrote them.
    /// Store-wide counts; `None` when the store does not read.
    fn outbox_status(&self) -> Option<lanternfish_scm::store::OutboxCounts> {
        None
    }
    /// Per host in the store, the freshness of its permission evidence
    /// (F2, perm-freshness). `None` when the store could not report it
    /// (R151): unknown, never an empty report that reads as healthy.
    fn perm_freshness(&self) -> Option<Vec<PermFreshness>> {
        Some(Vec::new())
    }
    /// Configured host ids: `lf_perm_freshness_read_ok` has one line for
    /// each (R151), from the config and never from store rows.
    fn configured_hosts(&self) -> Vec<String> {
        Vec::new()
    }
    /// Seconds the wall clock is behind the store's clock high-water mark
    /// (review M-A); `None`: no mark yet, or the store does not read.
    fn clock_behind_mark_s(&self) -> Option<u64> {
        None
    }
    /// Seconds the store's clock high-water mark trails the wall clock
    /// (review L-i): downtime and a restored backup's age; a clock stepped
    /// back by up to this much goes unseen. `None`: no mark, or unreadable.
    fn clock_mark_lag_s(&self) -> Option<u64> {
        None
    }
    /// Seconds this process has failed to raise the clock high-water mark;
    /// `None` while it can. The mark stays where it was, or is never set.
    fn clock_mark_failing_s(&self) -> Option<u64> {
        None
    }
    /// Reachability walks on each Gerrit sync host in this process.
    fn gerrit_reach_walks(&self) -> Vec<(String, u64)> {
        Vec::new()
    }
    /// Current Gerrit holds by host and operator cause, if the store reads.
    fn structure_hold_counts(&self) -> Option<BTreeMap<String, BTreeMap<String, u64>>> {
        None
    }
    /// Configured GitLab sync hosts in this process and their last validated token lifetime.
    fn gitlab_token_days_left(&self) -> Vec<(String, Option<i64>)> {
        Vec::new()
    }
    /// Configured Bitbucket Cloud sync hosts in this process (R78).
    fn bbc_status(&self) -> Vec<BbcOps> {
        Vec::new()
    }
    /// The serve role's per-tool call families (`lf_tool_*`, rendered by
    /// `lanternfish_server::tool_metrics`), when this process serves.
    fn tool_metrics_text(&self) -> Option<String> {
        None
    }
    /// `[serve.rank]` and the ranked answers served since start (ranking
    /// design §5.3, §5.5), when this process has the serve role.
    fn rank_status(&self) -> Option<RankStatus> {
        None
    }
    /// The counters of `[scip]` (`lf_scip_*`), when this process has the index
    /// role and a store. They are of the whole index: only for a listener with a
    /// token.
    fn scip_status(&self) -> Option<ScipStatus> {
        None
    }
    /// The builds of the dependency graph (`lf_deps_*`), when this process
    /// runs them.
    fn deps_status(&self) -> Option<crate::deps_build::DepsStatus> {
        None
    }
}

/// The `/readyz` `rank` block (ranking design §5.3, §5.5): the
/// configuration, the weight table's version, and how many ranked answers
/// were served under each profile since start. Process-wide counts only:
/// no principal, query or repository. Never changes `ready`.
#[derive(Debug, Clone, PartialEq)]
pub struct RankStatus {
    /// `[serve.rank] enabled`.
    pub enabled: bool,
    /// `[serve.rank] profile`: `auto`, `strict` or `open`.
    pub profile: &'static str,
    /// The weight table's version (the envelope's `rank.version`).
    pub version: &'static str,
    /// Ranked answers ordered under `open`, since start.
    pub served_open: u64,
    /// Ranked answers ordered under `strict`, since start.
    pub served_strict: u64,
}

/// The fraction of `max_staleness` past which a host's last successful
/// permission sweep is reported and logged as getting stale **[T]**:
/// `(numerator, denominator)`.
pub const SWEEP_WARN_FRACTION: (u64, u64) = (1, 2);

/// One host's permission freshness (F2, perm-freshness). Host ids are
/// configuration names, like the `host` label elsewhere; no repo, ref,
/// path or principal.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct PermFreshness {
    pub host: String,
    /// The host is in this process's configuration. A host removed from
    /// the config stays in the store, and its grants age out under the
    /// default `max_staleness` (F1).
    pub configured: bool,
    /// Seconds since the start of the last successful repo sweep (`None`:
    /// never, or not since a restore). The bound `max_staleness` applies to
    /// it and to each unit's own evidence.
    pub sweep_age_s: Option<u64>,
    /// Seconds since the oldest repo-scope permission evidence still
    /// honoured for the host was read (review M4, L-b): what ages out
    /// next. Only evidence inside `max_staleness` counts, so one repo whose
    /// reads keep failing does not pin it. `None`: none honoured.
    pub evidence_age_s: Option<u64>,
    /// R149: when no evidence is honoured but some exists (every repo
    /// refused), seconds since the newest of it was read; `None` while
    /// any is honoured, or when there is none. It keeps
    /// `lf_perm_evidence_age_seconds` counting past `max_staleness`, so an
    /// alert on the age holds while every repo is refused; the warnings
    /// and `/readyz` keep `evidence_age_s` (one stuck repo never pins them).
    pub stale_evidence_age_s: Option<u64>,
    /// Servable repos whose evidence is older than `max_staleness`: their
    /// permissions are refused until a read succeeds (review L-b).
    pub evidence_aged_out: u64,
    pub max_staleness_s: u64,
    /// Seconds since the sync role's loop for this host last ran (`None`:
    /// never recorded). Written by the sync process, so a serve process in
    /// another process can tell a dead sync role from a failing host.
    pub sync_heartbeat_age_s: Option<u64>,
}

impl PermFreshness {
    /// The last successful sweep, or the oldest evidence honoured, is older
    /// than [`SWEEP_WARN_FRACTION`] of `max_staleness`: refusals
    /// (`perm_stale`) follow if nothing changes.
    pub fn warning(&self) -> bool {
        self.warning_reason().is_some()
    }

    /// Why [`PermFreshness::warning`] is set (review L-b, L-ii): `sweep_old`
    /// (the last successful sweep is past the fraction) or `evidence_old`
    /// (the oldest honoured evidence is). Host-level only: repos whose
    /// evidence aged out are reported apart (`evidence_aged_out`), so one
    /// stuck repo cannot hold this on and hide a later host-wide failure.
    pub fn warning_reason(&self) -> Option<&'static str> {
        let (n, d) = SWEEP_WARN_FRACTION;
        let past = |a: Option<u64>| {
            a.is_some_and(|a| a.saturating_mul(d) >= self.max_staleness_s.saturating_mul(n))
        };
        if past(self.sweep_age_s) {
            Some("sweep_old")
        } else if past(self.evidence_age_s) {
            Some("evidence_old")
        } else {
            None
        }
    }
}

/// Seconds between repeated warnings for a host that stays stale **[T]**.
pub const SWEEP_WARN_REPEAT_S: u64 = 3600;

/// One step of the freshness warnings (F2, review L-ii): `warned` holds,
/// per host and kind, when it was last warned about (seconds). Returns the
/// events to log, on crossing and every [`SWEEP_WARN_REPEAT_S`] while it
/// lasts, and once when it is over:
/// - `perm_sweep_stale` (warn) / `perm_sweep_fresh` (info): the host-level
///   condition of [`PermFreshness::warning`];
/// - `perm_evidence_aged_out` (warn) / `perm_evidence_aged_out_cleared`
///   (info): some repos' evidence is past `max_staleness` (a repo whose
///   reads keep failing), kept apart so it never holds the host warning.
pub fn freshness_warnings(
    warned: &mut BTreeMap<String, u64>,
    report: &[PermFreshness],
    now_s: u64,
) -> Vec<(&'static str, PermFreshness)> {
    let mut out = Vec::new();
    /// Key suffix, the condition, the raised event and the cleared event.
    type Kind = (
        &'static str,
        fn(&PermFreshness) -> bool,
        &'static str,
        &'static str,
    );
    let kinds: [Kind; 2] = [
        ("", |f| f.warning(), "perm_sweep_stale", "perm_sweep_fresh"),
        (
            "\0aged",
            |f| f.evidence_aged_out > 0,
            "perm_evidence_aged_out",
            "perm_evidence_aged_out_cleared",
        ),
    ];
    for f in report {
        for (suffix, on, raised, cleared) in kinds {
            let key = format!("{}{suffix}", f.host);
            if on(f) {
                let due = warned
                    .get(&key)
                    .is_none_or(|t| now_s.saturating_sub(*t) >= SWEEP_WARN_REPEAT_S);
                if due {
                    warned.insert(key, now_s);
                    out.push((raised, f.clone()));
                }
            } else if warned.remove(&key).is_some() {
                out.push((cleared, f.clone()));
            }
        }
    }
    // A host gone from the store is not reported again.
    warned.retain(|k, _| {
        let h = k.split('\0').next().unwrap_or(k);
        report.iter().any(|f| f.host == h)
    });
    out
}

/// Content verification (D40): the mode and process-lifetime counts, so
/// "no corruption detected across N bytes verified" can be read off.
/// Counts only.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct VerifyStatus {
    /// `first-read` or `off`.
    pub mode: &'static str,
    pub totals: lanternfish_index::reader::VerifyTotals,
    pub scrub_enabled: bool,
    pub scrub_passes: u64,
    pub last_full_scrub_unix_s: Option<u64>,
}

/// The OIDC layer's operator state. Counts and states only.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct OidcStatus {
    /// `never_fetched`, `ok` or `stale`: only `ok` is ready.
    pub state: &'static str,
    pub jwks_age_s: Option<u64>,
    pub keys: u64,
    /// `(reason, count)` of refused tokens.
    pub failures: Vec<(&'static str, u64)>,
    pub accepted: u64,
    pub refresh_ok: u64,
    pub refresh_failed: u64,
    pub link_writes: u64,
    pub link_conflicts: u64,
    pub links_expired: u64,
    /// `(outcome, count)` of UI sign-ins (`lf_ui_login_total`); empty
    /// without `[serve.ui.oidc]`.
    pub ui_login: Vec<(&'static str, u64)>,
    /// `lf_ui_login_exchange_bound_full_total` (with `ui_login`).
    pub ui_login_bound_full: u64,
    /// `(cause, count)` of tokens refused because the principal claim
    /// looked like a reusable login (`lf_oidc_reusable_login_total`, D39).
    pub reusable_login: Vec<(&'static str, u64)>,
    /// `(result, count)` of `lf_ui_reprompt_total` (D39; with `ui_login`).
    pub ui_reprompt: Vec<(&'static str, u64)>,
    /// `lf_ui_id_token_not_kept_total` (D39; with `ui_login`).
    pub ui_id_token_not_kept: u64,
}

/// The index role's operator state (design §6.3). Counts only: no repo,
/// ref or path names.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct IndexStatus {
    /// The generation `CURRENT` names, as last seen by the index role.
    pub generation: Option<u64>,
    /// Seconds the index role has been failing, if it is.
    pub failing_s: Option<u64>,
    /// Why it is failing when that is not a run error: `index_lock_held`
    /// (the index lock stayed busy past `LOCK_HELD_FAILING`).
    pub failing_reason: Option<&'static str>,
    pub held_repos: u64,
    pub withheld_repos: u64,
    /// Both together, by cause (`repo_isolated` in the log names them).
    pub isolated_by_cause: BTreeMap<&'static str, u64>,
    /// Compactions in a row that a repository over a limit stopped.
    pub compactions_over_limit: u32,
    pub runs_total: u64,
    pub failures_total: u64,
    /// Runs that published nothing because the index lock was busy (a
    /// reader or another writer): not failures, retried after a fixed
    /// short delay (review L1).
    pub lock_busy_total: u64,
    pub compactions_total: u64,
    pub disk_floor_skips_total: u64,
    /// Runs that published nothing because the nav worker pool could not
    /// run on a nav generation (nav design §5, O20(a)).
    pub nav_infra_skips_total: u64,
    /// Seconds the last update or build took.
    pub last_run_s: f64,
    /// Why the content-rules rebuild is deferred, if it is (review M2).
    pub rules_rebuild_deferred: Option<&'static str>,
}

#[derive(Clone)]
struct OpsState {
    src: Arc<dyn OpsSource>,
    /// BLAKE3 of the operator token; `None` only on loopback (validated).
    token: Option<[u8; 32]>,
}

fn authorized(st: &OpsState, h: &HeaderMap) -> bool {
    let Some(want) = st.token else {
        return true;
    };
    let got = h
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.strip_prefix("Bearer "))
        .map(|t| *blake3::hash(t.as_bytes()).as_bytes());
    // Compare hashes: a fixed-length compare of digests.
    got.is_some_and(|g| {
        let mut d = 0u8;
        for i in 0..32 {
            d |= g[i] ^ want[i];
        }
        std::hint::black_box(d) == 0
    })
}

async fn healthz() -> &'static str {
    "ok"
}

async fn readyz(State(st): State<OpsState>, h: HeaderMap) -> Response {
    if !authorized(&st, &h) {
        return StatusCode::UNAUTHORIZED.into_response();
    }
    let generation = st.src.serving_generation();
    let store_ok = st.src.store_ok();
    let failing = st.src.refresh_failing_s();
    let index = st.src.index_status();
    // The configuration alone: whoever probes without a token reads it too, so
    // nothing here says how it goes. It never changes `ready`.
    let scip = match st.src.scip_status() {
        Some(_) => "on",
        None => "off",
    };
    let generation = generation.or(index.as_ref().and_then(|i| i.generation));
    let oidc = st.src.oidc_status();
    // OIDC: every token is refused while the key set is missing or too
    // old, so the daemon is not ready (the query /healthz stays ok, E8).
    let auth_ok = oidc.as_ref().is_none_or(|o| o.state == "ok");
    let not_ready = st.src.serve_not_ready();
    let restored = st.src.perm_restored();
    let ready = generation.is_some() && store_ok && auth_ok && not_ready.is_none() && !restored;
    let (hits, misses, unbound) = st.src.perm_stats();
    let fresh = st.src.perm_freshness();
    let freshness_read_ok = fresh.is_some();
    let hosts: serde_json::Map<String, serde_json::Value> = fresh
        .unwrap_or_default()
        .into_iter()
        .map(|f| {
            let v = json!({
                "configured": f.configured,
                "sweep_age_s": f.sweep_age_s,
                "evidence_age_s": f.evidence_age_s,
                "evidence_aged_out": f.evidence_aged_out,
                "sweep_stale_reason": f.warning_reason(),
                "max_staleness_s": f.max_staleness_s,
                "sync_heartbeat_age_s": f.sync_heartbeat_age_s,
                "sweep_stale_warning": f.warning(),
            });
            (f.host, v)
        })
        .collect();
    let body = json!({
        "ready": ready,
        "commit_graph": st.src.commit_graph_writes().map(|(completed, failed)| json!({
            "writes_completed": completed, "writes_failed": failed
        })),
        "serve": {
            "serving_generation": generation,
            "refresh_failing_s": failing,
            "not_ready": not_ready,
        },
        "index": index.map(|i| json!({
            "generation": i.generation,
            "index_failing_s": i.failing_s,
            "index_failing_reason": i.failing_reason,
            "held_repos": i.held_repos,
            "withheld_repos": i.withheld_repos,
            "isolated_by_cause": i.isolated_by_cause,
            "compactions_over_limit": i.compactions_over_limit,
            "scip": scip,
        })),
        "content_rules": st.src.content_rules_status().map(|c| json!({
            "served": {
                "max_content_bytes": c.served_max_content_bytes,
                "fingerprint": c.served_fingerprint,
            },
            "configured": c.configured.as_ref().map(|(max, fp)| json!({
                "max_content_bytes": max,
                "fingerprint": fp,
            })),
            "rebuild_pending": c.rebuild_pending(),
            "rebuild_deferred": c.rebuild_deferred,
            "note": c.deferred_note(),
        })),
        "content_verify": st.src.verify_status().map(|v| json!({
            "mode": v.mode,
            "docs_verified": v.totals.docs_verified,
            "bytes_verified": v.totals.bytes_verified,
            "read_failures": v.totals.read_failures,
            "scrub": v.scrub_enabled,
            "scrub_passes": v.scrub_passes,
            "scrub_docs": v.totals.scrub_docs,
            "scrub_bytes": v.totals.scrub_bytes,
            "scrub_failures": v.totals.scrub_failures,
            "last_full_scrub_unix_s": v.last_full_scrub_unix_s,
        })),
        "rank": st.src.rank_status().map(|r| json!({
            "enabled": r.enabled,
            "profile": r.profile,
            "version": r.version,
            "served": { "open": r.served_open, "strict": r.served_strict },
        })),
        "auth": match &oidc {
            None => json!({ "mode": "static" }),
            Some(o) => json!({
                "mode": "oidc",
                "oidc": { "state": o.state, "jwks_age_s": o.jwks_age_s, "keys": o.keys },
            }),
        },
        "perms": {
            "store_ok": store_ok,
            "view_cache_hits": hits,
            "view_cache_misses": misses,
            "unbound_repos": unbound,
            "restore": if restored { Some("restored") } else { None },
            "clock_behind_mark_s": st.src.clock_behind_mark_s(),
            "clock_mark_lag_s": st.src.clock_mark_lag_s(),
            "clock_mark_failing_s": st.src.clock_mark_failing_s(),
            "freshness_read_ok": freshness_read_ok,
            "hosts": hosts,
            "structure_holds": st.src.structure_hold_counts(),
        },
    });
    let code = if ready {
        StatusCode::OK
    } else {
        StatusCode::SERVICE_UNAVAILABLE
    };
    (code, axum::Json(body)).into_response()
}

/// The Prometheus text exposition (hand-written; design §2.1).
pub fn metrics_text(src: &dyn OpsSource) -> String {
    let (hits, misses, unbound) = src.perm_stats();
    let mut s = String::new();
    let mut gauge = |name: &str, kind: &str, help: &str, v: u64| {
        s.push_str(&format!(
            "# HELP {name} {help}\n# TYPE {name} {kind}\n{name} {v}\n"
        ));
    };
    gauge(
        "lf_index_generation",
        "gauge",
        "Internal generation served (0: none).",
        src.serving_generation().unwrap_or(0),
    );
    gauge(
        "lf_perm_view_cache_hits_total",
        "counter",
        "Permission views answered from the epoch cache.",
        hits,
    );
    gauge(
        "lf_perm_view_cache_misses_total",
        "counter",
        "Permission views read from the store.",
        misses,
    );
    gauge(
        "lf_perm_unbound_repos_total",
        "counter",
        "Served repos left unbound (invisible) by the mirror-path binding.",
        unbound,
    );
    gauge(
        "lf_perm_store_up",
        "gauge",
        "The permission store answers (1) or not (0).",
        u64::from(src.store_ok()),
    );
    if let Some(c) = src.content_rules_status() {
        // Only where this process runs the index role: a serve-only node
        // does not know its writer's configuration.
        if let Some(pending) = c.rebuild_pending() {
            gauge(
                "lf_content_rules_rebuild_pending",
                "gauge",
                "The configured content rules differ from the served generation's (1): a full rebuild is pending, running or deferred, and the old generation answers under its own rules meanwhile.",
                u64::from(pending),
            );
            gauge(
                "lf_content_rules_rebuild_deferred",
                "gauge",
                "The content-rules rebuild is deferred (1): not enough disk headroom for a second base, backing off after a failure, or the index lock was busy (retried next run). See /readyz content_rules.",
                u64::from(c.rebuild_deferred.is_some()),
            );
        }
        gauge(
            "lf_content_max_bytes_served",
            "gauge",
            "Content cap of the served generation, in bytes (larger files are path-only).",
            c.served_max_content_bytes,
        );
        if let Some((max, _)) = &c.configured {
            gauge(
                "lf_content_max_bytes_configured",
                "gauge",
                "Content cap configured ([index] max_content_bytes), in bytes.",
                *max,
            );
        }
    }
    if let Some((failures, repos)) = src.sync_status() {
        gauge(
            "lf_sync_object_check_failures_total",
            "counter",
            "Fetches refused by git's object checks (previous content kept serving).",
            failures,
        );
        gauge(
            "lf_repos_sync_error",
            "gauge",
            "Repos with an open sync error (disclosed as sync_error).",
            repos,
        );
    }
    if let Some(o) = src.outbox_status() {
        // Store-wide counts, no label (R68): a label taken from a row
        // (repo, host, event kind) could name what a caller cannot see.
        gauge(
            "lf_outbox_pending",
            "gauge",
            "Undelivered sync events this version delivers or stops on, store-wide. Confirm 0 before rolling back (operator guide section 8).",
            o.pending,
        );
        gauge(
            "lf_outbox_held",
            "gauge",
            "Undelivered sync events held because a newer version wrote them (outbox_row_held in the log), store-wide.",
            o.held,
        );
    }
    if let Some(l) = src.clock_mark_lag_s() {
        gauge(
            "lf_clock_mark_lag_seconds",
            "gauge",
            "Seconds the store's clock high-water mark trails this host's clock (downtime, a restored backup's age): a clock stepped back by up to this much is not detected until reset-clock-mark.",
            l,
        );
    }
    gauge(
        "lf_clock_mark_failing_seconds",
        "gauge",
        "Seconds this process has failed to raise the store's clock high-water mark (0: it can): a clock stepped back meanwhile may not be detected.",
        src.clock_mark_failing_s().unwrap_or(0),
    );
    if let Some(b) = src.clock_behind_mark_s() {
        gauge(
            "lf_clock_behind_mark_seconds",
            "gauge",
            "Seconds this host's clock is behind the store's clock high-water mark; permission evidence is judged at the mark.",
            b,
        );
    }
    let walks = src.gerrit_reach_walks();
    if !walks.is_empty() {
        s.push_str("# HELP lf_perm_reach_walks_total Gerrit tag reachability walks started by this sync process.\n# TYPE lf_perm_reach_walks_total counter\n");
        for (host, count) in walks {
            s.push_str(&format!(
                "lf_perm_reach_walks_total{{host=\"{host}\"}} {count}\n"
            ));
        }
    }
    let tokens = src.gitlab_token_days_left();
    if !tokens.is_empty() {
        s.push_str("# HELP lf_gitlab_token_days_left Whole days until GitLab sync token expiry (-1: unknown or unvalidated).\n# TYPE lf_gitlab_token_days_left gauge\n");
        for (host, days) in tokens {
            s.push_str(&format!(
                "lf_gitlab_token_days_left{{host=\"{host}\"}} {}\n",
                days.unwrap_or(-1)
            ));
        }
    }
    let bbc = src.bbc_status();
    if !bbc.is_empty() {
        // Host label and counts only (R68): no repo, workspace or account.
        s.push_str("# HELP lf_bbc_discovery_hints Repos the last complete Bitbucket Cloud permission sweep named that the inventory account cannot list: never indexed (-1: no complete sweep yet).\n# TYPE lf_bbc_discovery_hints gauge\n");
        for b in &bbc {
            s.push_str(&format!(
                "lf_bbc_discovery_hints{{host=\"{}\"}} {}\n",
                b.host,
                b.discovery_hints.map_or(-1, |n| n as i64)
            ));
        }
        s.push_str("# HELP lf_bbc_sweep_size_band The Bitbucket Cloud sweep's size against its bucket: 0 fine (every round completes), 1 intermittent (passes span rounds; the revocation bound decides), 2 never (no single round completes it: passes span rounds; the revocation bound decides), 3 unknown. Absent until measured, or until a bucket too small for one call a workspace shows never.\n# TYPE lf_bbc_sweep_size_band gauge\n");
        for b in &bbc {
            if let Some(band) = b.sweep_size_band {
                s.push_str(&format!(
                    "lf_bbc_sweep_size_band{{host=\"{}\"}} {}\n",
                    b.host,
                    band.gauge()
                ));
            }
        }
        s.push_str("# HELP lf_bbc_sweep_over_budget 1 while the Bitbucket Cloud permission pass's revocation bound (the last pass's duration plus the round interval, wait and inventory interval) exceeds the host's max_staleness_s: the oldest repositories go stale before their next read and are refused. 0 otherwise.\n# TYPE lf_bbc_sweep_over_budget gauge\n");
        for b in &bbc {
            s.push_str(&format!(
                "lf_bbc_sweep_over_budget{{host=\"{}\"}} {}\n",
                b.host,
                u8::from(b.sweep_over_budget)
            ));
        }
        s.push_str("# HELP lf_bbc_sweep_pass_progress The share of live repositories settled in the Bitbucket Cloud permission pass now running, 0 to 1. Absent before the first round.\n# TYPE lf_bbc_sweep_pass_progress gauge\n");
        for b in &bbc {
            if let Some(v) = b.pass_progress {
                s.push_str(&format!(
                    "lf_bbc_sweep_pass_progress{{host=\"{}\"}} {}\n",
                    b.host, v
                ));
            }
        }
        s.push_str("# HELP lf_bbc_sweep_pass_seconds The last finished Bitbucket Cloud permission pass's duration in seconds (the D of the revocation bound). Absent until a pass finishes.\n# TYPE lf_bbc_sweep_pass_seconds gauge\n");
        for b in &bbc {
            if let Some(v) = b.pass_seconds {
                s.push_str(&format!(
                    "lf_bbc_sweep_pass_seconds{{host=\"{}\"}} {}\n",
                    b.host, v
                ));
            }
        }
        s.push_str("# HELP lf_bbc_token_days_left Whole days until a Bitbucket Cloud sync token's declared expires_at (-1: undeclared, unchecked, stale or failing).\n# TYPE lf_bbc_token_days_left gauge\n");
        for b in &bbc {
            for t in &b.tokens {
                s.push_str(&format!(
                    "lf_bbc_token_days_left{{host=\"{}\",role=\"{}\"}} {}\n",
                    b.host,
                    t.role,
                    t.days_left.unwrap_or(-1)
                ));
            }
        }
        s.push_str("# HELP lf_bbc_credential_ok A Bitbucket Cloud sync token passed its last check (daily) and the host has not refused it since: 1; 0: rejected or refused (bbc_credential_check, perm_sweep_failed in the log); -1: not checked yet.\n# TYPE lf_bbc_credential_ok gauge\n");
        for b in &bbc {
            for t in &b.tokens {
                s.push_str(&format!(
                    "lf_bbc_credential_ok{{host=\"{}\",role=\"{}\"}} {}\n",
                    b.host,
                    t.role,
                    t.ok.map_or(-1, i64::from)
                ));
            }
        }
    }
    let fresh = src.perm_freshness();
    let configured = src.configured_hosts();
    if !configured.is_empty() {
        // R151: a store that answers but cannot report freshness drops
        // every family below (unknown, not healthy); this says so.
        s.push_str("# HELP lf_perm_freshness_read_ok The store reported permission freshness at this scrape (1) or could not (0); while 0 the host's freshness series are absent (unknown).\n# TYPE lf_perm_freshness_read_ok gauge\n");
        for h in &configured {
            s.push_str(&format!(
                "lf_perm_freshness_read_ok{{host=\"{h}\"}} {}\n",
                u8::from(fresh.is_some())
            ));
        }
    }
    let fresh = fresh.unwrap_or_default();
    if !fresh.is_empty() {
        let age = |a: Option<u64>| a.map_or(-1, |a| a as i64);
        let mut family = |name: &str, help: &str, v: &dyn Fn(&PermFreshness) -> i64| {
            s.push_str(&format!("# HELP {name} {help}\n# TYPE {name} gauge\n"));
            for f in &fresh {
                s.push_str(&format!("{name}{{host=\"{}\"}} {}\n", f.host, v(f)));
            }
        };
        family(
            "lf_perm_sweep_age_seconds",
            "Age of the host's last successful permission sweep (-1: none since start or restore).",
            &|f| age(f.sweep_age_s),
        );
        family(
            "lf_perm_evidence_age_seconds",
            "Age of the oldest repo permission evidence still honoured for the host; when none is honoured (every repo refused), the age of the newest, so it keeps counting past max_staleness (-1: no evidence at all).",
            &|f| age(f.evidence_age_s.or(f.stale_evidence_age_s)),
        );
        family(
            "lf_perm_evidence_aged_out_repos",
            "Servable repos whose permission evidence is older than max_staleness (refused).",
            &|f| f.evidence_aged_out as i64,
        );
        family(
            "lf_perm_max_staleness_seconds",
            "The host's max_staleness: older permission evidence is refused.",
            &|f| f.max_staleness_s as i64,
        );
        family(
            "lf_sync_heartbeat_age_seconds",
            "Age of the sync role's last loop pass for the host (-1: never).",
            &|f| age(f.sync_heartbeat_age_s),
        );
        family(
            "lf_perm_sweep_stale_warning",
            "The last successful sweep or the oldest evidence honoured is older than half of max_staleness (1); aged-out repos are lf_perm_evidence_aged_out_repos.",
            &|f| i64::from(f.warning()),
        );
    }
    if let Some(n) = src.static_auth_refused() {
        // One reason: the token matched no configured entry. A missing or
        // malformed header never reaches the token check. Nothing derived
        // from the token is kept or labelled.
        s.push_str(&format!(
            "# HELP lf_auth_failures_total Refused bearer tokens by reason.\n\
             # TYPE lf_auth_failures_total counter\n\
             lf_auth_failures_total{{mode=\"static\",reason=\"unknown_token\"}} {n}\n"
        ));
        // R124: with enrolled principals, the other reasons beside it.
        for (r, n) in src.enrolled_auth_refused().into_iter().flatten() {
            s.push_str(&format!(
                "lf_auth_failures_total{{mode=\"static\",reason=\"{r}\"}} {n}\n"
            ));
        }
    }
    if let Some(o) = src.oidc_status() {
        s.push_str(
            "# HELP lf_auth_failures_total Refused bearer tokens by reason.\n\
             # TYPE lf_auth_failures_total counter\n",
        );
        for (r, n) in &o.failures {
            s.push_str(&format!(
                "lf_auth_failures_total{{mode=\"oidc\",reason=\"{r}\"}} {n}\n"
            ));
        }
        s.push_str(&format!(
            "# HELP lf_oidc_jwks_age_seconds Age of the last good key set fetch (-1: never).\n\
             # TYPE lf_oidc_jwks_age_seconds gauge\nlf_oidc_jwks_age_seconds {}\n",
            o.jwks_age_s.map_or(-1, |a| a as i64)
        ));
        s.push_str(&format!(
            "# HELP lf_oidc_jwks_refresh_total Key set fetches by outcome.\n\
             # TYPE lf_oidc_jwks_refresh_total counter\n\
             lf_oidc_jwks_refresh_total{{outcome=\"ok\"}} {}\n\
             lf_oidc_jwks_refresh_total{{outcome=\"failed\"}} {}\n",
            o.refresh_ok, o.refresh_failed
        ));
        s.push_str(
            "# HELP lf_oidc_reusable_login_total Tokens refused because the principal claim \
             looked like a reusable login (also counted as reason=\"reusable_login\").\n\
             # TYPE lf_oidc_reusable_login_total counter\n",
        );
        for (cause, n) in &o.reusable_login {
            s.push_str(&format!(
                "lf_oidc_reusable_login_total{{cause=\"{cause}\"}} {n}\n"
            ));
        }
        if !o.ui_login.is_empty() {
            s.push_str(
                "# HELP lf_ui_login_total Browser UI sign-in attempts by outcome.\n\
                 # TYPE lf_ui_login_total counter\n",
            );
            for (outcome, n) in &o.ui_login {
                s.push_str(&format!("lf_ui_login_total{{outcome=\"{outcome}\"}} {n}\n"));
            }
            s.push_str(&format!(
                "# HELP lf_ui_login_exchange_bound_full_total UI callbacks refused because \
                 max_concurrent_exchanges token requests were running (also counted as \
                 outcome=\"exchange\").\n\
                 # TYPE lf_ui_login_exchange_bound_full_total counter\n\
                 lf_ui_login_exchange_bound_full_total {}\n",
                o.ui_login_bound_full
            ));
            s.push_str(
                "# HELP lf_ui_reprompt_total UI sign-ins after a prompt=login by what the ID \
                 token's auth_time showed (verified, unverified: absent or no openid, refused).\n\
                 # TYPE lf_ui_reprompt_total counter\n",
            );
            for (result, n) in &o.ui_reprompt {
                s.push_str(&format!(
                    "lf_ui_reprompt_total{{result=\"{result}\"}} {n}\n"
                ));
            }
            s.push_str(&format!(
                "# HELP lf_ui_id_token_not_kept_total Valid ID tokens not kept for the provider \
                 sign-out because the bearer path would accept them.\n\
                 # TYPE lf_ui_id_token_not_kept_total counter\n\
                 lf_ui_id_token_not_kept_total {}\n",
                o.ui_id_token_not_kept
            ));
        }
    }
    let mut gauge = |name: &str, kind: &str, help: &str, v: u64| {
        s.push_str(&format!(
            "# HELP {name} {help}\n# TYPE {name} {kind}\n{name} {v}\n"
        ));
    };
    if let Some(o) = src.oidc_status() {
        gauge(
            "lf_auth_accepted_total",
            "counter",
            "Accepted OIDC bearer tokens.",
            o.accepted,
        );
        gauge(
            "lf_oidc_jwks_keys",
            "gauge",
            "Usable keys in the key set.",
            o.keys,
        );
        gauge(
            "lf_oidc_link_writes_total",
            "counter",
            "IdP link inserts, refreshes and removals committed.",
            o.link_writes,
        );
        gauge(
            "lf_oidc_link_conflicts_total",
            "counter",
            "IdP links refused by a conflicting operator or IdP link.",
            o.link_conflicts,
        );
        gauge(
            "lf_oidc_links_expired_total",
            "counter",
            "IdP links deleted on expiry.",
            o.links_expired,
        );
    }
    if let Some(v) = src.verify_status() {
        let t = v.totals;
        for (name, kind, help, val) in [
            (
                "lf_content_verify_on",
                "gauge",
                "1 when document checksums are checked on read (index.content_verify), 0 when off.",
                u64::from(v.mode != "off"),
            ),
            (
                "lf_content_verified_docs_total",
                "counter",
                "Documents whose first read matched their checksum (this process).",
                t.docs_verified,
            ),
            (
                "lf_content_verified_bytes_total",
                "counter",
                "Bytes of those documents.",
                t.bytes_verified,
            ),
            (
                "lf_content_verify_read_failures_total",
                "counter",
                "Documents that failed their checksum on read.",
                t.read_failures,
            ),
            (
                "lf_content_scrub_docs_total",
                "counter",
                "Documents re-hashed by the background scrub.",
                t.scrub_docs,
            ),
            (
                "lf_content_scrub_bytes_total",
                "counter",
                "Bytes re-hashed by the background scrub.",
                t.scrub_bytes,
            ),
            (
                "lf_content_scrub_failures_total",
                "counter",
                "Documents the background scrub found corrupt (not already found by a read).",
                t.scrub_failures,
            ),
            (
                "lf_content_scrub_passes_total",
                "counter",
                "Full scrub passes completed.",
                v.scrub_passes,
            ),
        ] {
            gauge(name, kind, help, val);
        }
        if let Some(ts) = v.last_full_scrub_unix_s {
            gauge(
                "lf_content_scrub_last_full_pass_timestamp_seconds",
                "gauge",
                "When the last full scrub pass ended (Unix seconds).",
                ts,
            );
        }
    }
    if let Some(i) = src.index_status() {
        gauge(
            "lf_index_held_repos",
            "gauge",
            "Repos held at their served state or withheld by the index role.",
            i.held_repos + i.withheld_repos,
        );
        gauge(
            "lf_index_runs_total",
            "counter",
            "Index runs that published a generation.",
            i.runs_total,
        );
        gauge(
            "lf_index_failures_total",
            "counter",
            "Index runs that failed (the old generation kept serving).",
            i.failures_total,
        );
        gauge(
            "lf_index_lock_busy_total",
            "counter",
            "Index runs that published nothing because the index lock was busy (a reader resolving CURRENT, or another writer); not failures, retried after a fixed short delay.",
            i.lock_busy_total,
        );
        gauge(
            "lf_index_compactions_total",
            "counter",
            "Compactions run by the index role.",
            i.compactions_total,
        );
        gauge(
            "lf_index_disk_floor_skips_total",
            "counter",
            "Index runs skipped by the disk floor.",
            i.disk_floor_skips_total,
        );
        gauge(
            "lf_index_nav_infra_skips_total",
            "counter",
            "Index runs that published nothing because the nav worker pool could not run.",
            i.nav_infra_skips_total,
        );
        s.push_str(&format!(
            "# HELP lf_index_last_run_seconds Duration of the last publishing run.\n\
             # TYPE lf_index_last_run_seconds gauge\nlf_index_last_run_seconds {}\n",
            i.last_run_s
        ));
    }
    if let Some(d) = src.deps_status() {
        s.push_str(&deps_metrics_text(&d));
    }
    if let Some(t) = src.tool_metrics_text() {
        s.push_str(&t);
    }
    s
}

/// `lf_deps_*`: process-wide numbers, and the outcome as the only label. A
/// value that is not known yet has no line.
fn deps_metrics_text(d: &crate::deps_build::DepsStatus) -> String {
    let mut s = String::from(
        "# HELP lf_deps_builds_total Builds of the dependency graph by outcome (disk_floor: due, and not started for lack of free disk space). After a build that is not ok the last graph stays.\n\
         # TYPE lf_deps_builds_total counter\n",
    );
    for (outcome, n) in [
        ("ok", d.builds_ok),
        ("failed", d.builds_failed),
        ("disk_floor", d.builds_disk_floor),
    ] {
        s.push_str(&format!(
            "lf_deps_builds_total{{outcome=\"{outcome}\"}} {n}\n"
        ));
    }
    let mut gauge = |name: &str, help: &str, v: Option<String>| {
        if let Some(v) = v {
            s.push_str(&format!(
                "# HELP {name} {help}\n# TYPE {name} gauge\n{name} {v}\n"
            ));
        }
    };
    gauge(
        "lf_deps_last_build_seconds",
        "Duration of the last build of the dependency graph, failed or not.",
        d.last_build_s.map(|v| v.to_string()),
    );
    gauge(
        "lf_deps_last_success_timestamp_seconds",
        "When the dependency graph in use was finished (Unix time).",
        d.last_success_unix_s.map(|v| v.to_string()),
    );
    gauge(
        "lf_deps_graph_bytes",
        "Size of the dependency graph in use (0: none).",
        Some(d.graph_bytes.to_string()),
    );
    s
}

/// `lf_scip_*`: numbers of the whole index. Every label value is of an
/// enumeration in the code. A value that is not known yet has no line.
fn scip_metrics_text(scip: &ScipStatus) -> String {
    let mut s = String::new();
    let mut family = |name: &str, kind: &str, help: &str, values: Vec<(String, u64)>| {
        if values.is_empty() {
            return;
        }
        s.push_str(&format!("# HELP {name} {help}\n# TYPE {name} {kind}\n"));
        for (labels, n) in values {
            s.push_str(&format!("{name}{labels} {n}\n"));
        }
    };
    let by = |label: &str, counts: Vec<(&'static str, u64)>| -> Vec<(String, u64)> {
        let each = counts.into_iter();
        each.map(|(value, n)| (format!("{{{label}=\"{value}\"}}"), n))
            .collect()
    };
    let one = |n: u64| vec![(String::new(), n)];
    family(
        "lf_scip_available",
        "gauge",
        "Precise navigation data can be put in place (1): files can be hard-linked in the index directory, and the last index update wrote its table or had nothing to write.",
        one(u64::from(scip.is_available())),
    );
    family(
        "lf_scip_store_up",
        "gauge",
        "The index store was there and had something in it in the last pass that looked at it (1).",
        scip.store_up().map_or(Vec::new(), |up| one(u64::from(up))),
    );
    family(
        "lf_scip_commits",
        "gauge",
        "Commits of the whole index by how their precise navigation data stands, by the last pass. One without an index in the store is in no state.",
        by("state", scip.commits().unwrap_or_default()),
    );
    family(
        "lf_scip_refused_total",
        "counter",
        "Times that a commit's indexes, or some of them, were not prepared, by reason. The same reason of a commit counts again only after a pass without it.",
        by("reason", scip.refused()),
    );
    family(
        "lf_scip_passes_total",
        "counter",
        "Passes through the index store by how they ended.",
        by("result", scip.passes()),
    );
    family(
        "lf_scip_publishes_total",
        "counter",
        "Index updates by what became of the precise navigation data in them.",
        by("result", scip.publishes()),
    );
    s
}

async fn metrics(State(st): State<OpsState>, h: HeaderMap) -> Response {
    if !authorized(&st, &h) {
        return StatusCode::UNAUTHORIZED.into_response();
    }
    let mut text = metrics_text(st.src.as_ref());
    // Without a token whoever is on the machine reads this, and a count of the
    // whole index tells them of repositories that are hidden from them.
    if st.token.is_some()
        && let Some(scip) = st.src.scip_status()
    {
        text.push_str(&scip_metrics_text(&scip));
    }
    ([(header::CONTENT_TYPE, "text/plain; version=0.0.4")], text).into_response()
}

/// The operator router. `token` is the raw operator token (hashed here);
/// `listen_ip` is the address the router is served on (`None`: not served).
pub fn router(
    src: Arc<dyn OpsSource>,
    token: Option<&str>,
    listen_ip: Option<std::net::IpAddr>,
) -> Router {
    let st = OpsState {
        src,
        token: token.map(|t| *blake3::hash(t.as_bytes()).as_bytes()),
    };
    let guarded = Router::new()
        .route("/readyz", get(readyz))
        .route("/metrics", get(metrics));
    let guarded = match (token, listen_ip) {
        // With a token, the token is the gate: a rebound page cannot send
        // it, and a scraper may reach a non-loopback `ops.listen` by any
        // name (threat model N15, R129).
        (Some(_), _) => guarded,
        // Without one the listener is on loopback (config rule), so only
        // the `Host` stands between `/readyz` and `/metrics` and a page
        // that rebinds its name to `127.0.0.1` (O4, N15): R128's layer
        // with the loopback names and the bound address.
        (None, ip) => {
            let mut hosts: Vec<String> = lanternfish_server::http::LOOPBACK_HOSTS
                .iter()
                .map(|h| h.to_string())
                .collect();
            if let Some(ip) = ip {
                let ip = ip.to_string();
                if !hosts.contains(&ip) {
                    hosts.push(ip);
                }
            }
            lanternfish_server::http::with_host_check(guarded, &hosts)
        }
    };
    // `/healthz` stays outside the check, as on the query listener:
    // `lanternfish-daemon healthcheck` and the image's `HEALTHCHECK`
    // probe it by address, and it names nothing.
    guarded.route("/healthz", get(healthz)).with_state(st)
}

/// The address `healthcheck` probes for a configured listener: an
/// unspecified bind address (`0.0.0.0`, `::`) is probed on loopback of the
/// same family. Port 0 (ephemeral) cannot be probed from outside.
pub fn probe_addr(listen: std::net::SocketAddr) -> anyhow::Result<std::net::SocketAddr> {
    use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
    anyhow::ensure!(
        listen.port() != 0,
        "the operator listener uses an ephemeral port (0); healthcheck needs a fixed port"
    );
    let ip = match listen.ip() {
        IpAddr::V4(v) if v.is_unspecified() => IpAddr::V4(Ipv4Addr::LOCALHOST),
        IpAddr::V6(v) if v.is_unspecified() => IpAddr::V6(Ipv6Addr::LOCALHOST),
        ip => ip,
    };
    Ok(SocketAddr::new(ip, listen.port()))
}

/// `lanternfish-daemon healthcheck` (`deploy.md` §4.3): one `GET /healthz`
/// on `addr` with `timeout` for connect, write and read. Ok only on a
/// `200` status line. Blocking std I/O, so the container image needs no
/// curl. With `tls`, the probe speaks TLS (an operator listener with
/// `transport = "tls"`); it sends no credential either way.
pub fn probe_healthz(
    addr: std::net::SocketAddr,
    timeout: std::time::Duration,
) -> anyhow::Result<()> {
    probe_healthz_with(addr, timeout, None)
}

/// [`probe_healthz`], over TLS when `tls` is set.
pub fn probe_healthz_with(
    addr: std::net::SocketAddr,
    timeout: std::time::Duration,
    tls: Option<Arc<rustls::ClientConfig>>,
) -> anyhow::Result<()> {
    let s = std::net::TcpStream::connect_timeout(&addr, timeout)?;
    s.set_read_timeout(Some(timeout))?;
    s.set_write_timeout(Some(timeout))?;
    match tls {
        None => probe_on(s, addr),
        Some(cfg) => {
            let name = rustls::pki_types::ServerName::IpAddress(addr.ip().into());
            let conn = rustls::ClientConnection::new(cfg, name)?;
            probe_on(rustls::StreamOwned::new(conn, s), addr)
        }
    }
}

fn probe_on(
    mut s: impl std::io::Read + std::io::Write,
    addr: std::net::SocketAddr,
) -> anyhow::Result<()> {
    s.write_all(
        format!("GET /healthz HTTP/1.1\r\nHost: {addr}\r\nConnection: close\r\n\r\n").as_bytes(),
    )?;
    s.flush()?;
    // The status line is all that matters; read at most a small prefix.
    let mut buf = [0u8; 64];
    let mut n = 0;
    while n < buf.len() {
        let k = s.read(&mut buf[n..])?;
        if k == 0 {
            break;
        }
        n += k;
        if buf[..n].contains(&b'\n') {
            break;
        }
    }
    let line = String::from_utf8_lossy(&buf[..n]);
    let line = line.lines().next().unwrap_or("");
    let mut parts = line.split(' ');
    match (parts.next(), parts.next()) {
        (Some(v), Some("200")) if v.starts_with("HTTP/1.") => Ok(()),
        _ => anyhow::bail!("unhealthy: {line:?}"),
    }
}

#[cfg(test)]
mod healthcheck_tests {
    use super::*;
    use std::io::{Read, Write};
    use std::net::{SocketAddr, TcpListener};
    use std::time::Duration;

    fn serve_once(reply: &'static [u8]) -> SocketAddr {
        let l = TcpListener::bind("127.0.0.1:0").unwrap();
        let a = l.local_addr().unwrap();
        std::thread::spawn(move || {
            let (mut c, _) = l.accept().unwrap();
            let mut b = [0u8; 256];
            let _ = c.read(&mut b);
            let _ = c.write_all(reply);
        });
        a
    }

    fn fresh(host: &str, age: Option<u64>) -> PermFreshness {
        PermFreshness {
            host: host.into(),
            configured: true,
            sweep_age_s: age,
            evidence_age_s: None,
            stale_evidence_age_s: None,
            evidence_aged_out: 0,
            max_staleness_s: 1000,
            sync_heartbeat_age_s: Some(1),
        }
    }

    /// F2: warned past half of max_staleness, once per crossing and then
    /// hourly; told when it is over; never for a host never swept (its
    /// grants are not served: "never synced").
    #[test]
    fn freshness_warnings_cross_repeat_and_clear() {
        let mut w = BTreeMap::new();
        let ev = |w: &mut BTreeMap<String, u64>, r: &[PermFreshness], t| {
            freshness_warnings(w, r, t)
                .into_iter()
                .map(|(e, f)| (e, f.host))
                .collect::<Vec<_>>()
        };
        assert!(ev(&mut w, &[fresh("a", Some(499)), fresh("b", None)], 0).is_empty());
        assert_eq!(
            ev(&mut w, &[fresh("a", Some(500))], 10),
            [("perm_sweep_stale", "a".to_string())]
        );
        assert!(ev(&mut w, &[fresh("a", Some(900))], 20).is_empty());
        assert_eq!(
            ev(&mut w, &[fresh("a", Some(2000))], 10 + SWEEP_WARN_REPEAT_S).len(),
            1
        );
        assert_eq!(
            ev(&mut w, &[fresh("a", Some(3))], 5000),
            [("perm_sweep_fresh", "a".to_string())]
        );
        assert!(w.is_empty());
    }

    struct Src(Vec<PermFreshness>);
    impl OpsSource for Src {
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
        fn perm_freshness(&self) -> Option<Vec<PermFreshness>> {
            Some(self.0.clone())
        }
        fn clock_behind_mark_s(&self) -> Option<u64> {
            self.0
                .first()
                .and_then(|f| f.host.strip_prefix("behind:")?.parse().ok())
        }
        fn clock_mark_lag_s(&self) -> Option<u64> {
            self.0
                .first()
                .and_then(|f| f.host.strip_prefix("lag:")?.parse().ok())
        }
        fn clock_mark_failing_s(&self) -> Option<u64> {
            self.0
                .first()
                .and_then(|f| f.host.strip_prefix("failing:")?.parse().ok())
        }
    }

    #[test]
    fn gitlab_credential_metric_includes_unknown_lifetimes() {
        struct Tokens;
        impl OpsSource for Tokens {
            fn serving_generation(&self) -> Option<u64> {
                None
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
            fn gitlab_token_days_left(&self) -> Vec<(String, Option<i64>)> {
                vec![("gitlab-a".into(), Some(2)), ("gitlab-b".into(), None)]
            }
        }
        let metrics = metrics_text(&Tokens);
        assert!(metrics.contains("lf_gitlab_token_days_left{host=\"gitlab-a\"} 2\n"));
        assert!(metrics.contains("lf_gitlab_token_days_left{host=\"gitlab-b\"} -1\n"));
        assert!(!metrics_text(&Src(vec![])).contains("lf_gitlab_token_days_left"));
    }

    #[test]
    fn bbc_gauges_report_only_host_and_role_labels() {
        struct B;
        impl OpsSource for B {
            fn serving_generation(&self) -> Option<u64> {
                None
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
            fn bbc_status(&self) -> Vec<BbcOps> {
                vec![
                    BbcOps {
                        host: "bbc-a".into(),
                        discovery_hints: Some(3),
                        sweep_over_budget: true,
                        pass_progress: Some(0.5),
                        pass_seconds: Some(5400),
                        sweep_size_band: Some(crate::estimate::SweepBand::Never),
                        tokens: vec![
                            BbcToken {
                                role: "perms".into(),
                                days_left: Some(12),
                                ok: Some(true),
                            },
                            BbcToken {
                                role: "inventory".into(),
                                days_left: None,
                                ok: Some(false),
                            },
                        ],
                    },
                    BbcOps {
                        host: "bbc-b".into(),
                        discovery_hints: None,
                        sweep_over_budget: false,
                        pass_progress: None,
                        pass_seconds: None,
                        sweep_size_band: None,
                        tokens: vec![BbcToken {
                            role: "perms".into(),
                            days_left: None,
                            ok: None,
                        }],
                    },
                ]
            }
        }
        let m = metrics_text(&B);
        assert!(m.contains("lf_bbc_discovery_hints{host=\"bbc-a\"} 3\n"));
        assert!(m.contains("lf_bbc_discovery_hints{host=\"bbc-b\"} -1\n"));
        assert!(m.contains("lf_bbc_sweep_over_budget{host=\"bbc-a\"} 1\n"));
        assert!(m.contains("lf_bbc_sweep_over_budget{host=\"bbc-b\"} 0\n"));
        // R115 (§7): the pass gauges; no line before the first measurement.
        assert!(m.contains("lf_bbc_sweep_pass_progress{host=\"bbc-a\"} 0.5\n"));
        assert!(m.contains("lf_bbc_sweep_pass_seconds{host=\"bbc-a\"} 5400\n"));
        assert!(!m.contains("lf_bbc_sweep_pass_progress{host=\"bbc-b\"}"));
        assert!(!m.contains("lf_bbc_sweep_pass_seconds{host=\"bbc-b\"}"));
        // R119: 0 fine, 1 intermittent, 2 never, 3 unknown; no line before
        // the first measurement.
        assert!(m.contains("lf_bbc_sweep_size_band{host=\"bbc-a\"} 2\n"));
        assert!(!m.contains("lf_bbc_sweep_size_band{host=\"bbc-b\"}"));
        assert!(m.contains("lf_bbc_token_days_left{host=\"bbc-a\",role=\"perms\"} 12\n"));
        assert!(m.contains("lf_bbc_token_days_left{host=\"bbc-a\",role=\"inventory\"} -1\n"));
        assert!(m.contains("lf_bbc_credential_ok{host=\"bbc-a\",role=\"perms\"} 1\n"));
        assert!(m.contains("lf_bbc_credential_ok{host=\"bbc-a\",role=\"inventory\"} 0\n"));
        assert!(m.contains("lf_bbc_credential_ok{host=\"bbc-b\",role=\"perms\"} -1\n"));
        assert!(!metrics_text(&Src(vec![])).contains("lf_bbc_"));
    }

    #[test]
    fn gerrit_walk_counter_reports_only_a_host_label() {
        struct Gerrit;
        impl OpsSource for Gerrit {
            fn serving_generation(&self) -> Option<u64> {
                None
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
            fn gerrit_reach_walks(&self) -> Vec<(String, u64)> {
                vec![("gerrit-a".into(), 0), ("gerrit-b".into(), 3)]
            }
        }
        let result = metrics_text(&Gerrit);
        assert!(result.contains("# TYPE lf_perm_reach_walks_total counter\n"));
        assert!(result.contains("lf_perm_reach_walks_total{host=\"gerrit-a\"} 0\n"));
        assert!(result.contains("lf_perm_reach_walks_total{host=\"gerrit-b\"} 3\n"));
        assert!(!metrics_text(&Src(vec![])).contains("lf_perm_reach_walks_total"));
    }

    /// Review L-i: the mark's lag behind the clock is a metric.
    #[test]
    fn clock_mark_lag_metric() {
        let m = metrics_text(&Src(vec![fresh("lag:7200", None)]));
        assert!(
            m.lines().any(|l| l == "lf_clock_mark_lag_seconds 7200"),
            "{m}"
        );
        assert!(!metrics_text(&Src(vec![])).contains("lf_clock_mark_lag"));
    }

    /// A clock mark that cannot be raised is a metric and a `/readyz`
    /// detail, and leaves `ready` as it is.
    #[tokio::test]
    async fn a_failing_clock_mark_is_reported_and_stays_ready() {
        for (src, secs, detail) in [
            (vec![fresh("failing:90", None)], 90, json!(90)),
            (vec![], 0, serde_json::Value::Null),
        ] {
            let m = metrics_text(&Src(src.clone()));
            let line = format!("lf_clock_mark_failing_seconds {secs}");
            assert!(m.lines().any(|l| l == line), "{m}");
            let st = OpsState {
                src: Arc::new(Src(src)),
                token: None,
            };
            let r = readyz(State(st), HeaderMap::new()).await;
            assert_eq!(r.status(), StatusCode::OK);
            let b = axum::body::to_bytes(r.into_body(), 1 << 20).await.unwrap();
            let v: serde_json::Value = serde_json::from_slice(&b).unwrap();
            assert_eq!(v["perms"]["clock_mark_failing_s"], detail);
            assert_eq!(v["ready"], true);
        }
    }

    /// Review L-ii: one repo whose evidence aged out is warned about on its
    /// own and does not hold the host warning; a later host-wide failure
    /// then raises it.
    #[test]
    fn a_stuck_repo_does_not_hold_the_host_warning() {
        let names = |v: &[(&'static str, PermFreshness)]| v.iter().map(|e| e.0).collect::<Vec<_>>();
        let mut w = BTreeMap::new();
        let mut f = fresh("ga", Some(10));
        f.evidence_age_s = Some(10);
        f.evidence_aged_out = 1;
        assert!(!f.warning());
        let flag = |f: &PermFreshness| {
            metrics_text(&Src(vec![f.clone()]))
                .lines()
                .any(|l| l == "lf_perm_sweep_stale_warning{host=\"ga\"} 1")
        };
        assert!(!flag(&f));
        let ev = freshness_warnings(&mut w, std::slice::from_ref(&f), 0);
        assert_eq!(names(&ev), ["perm_evidence_aged_out"]);
        f.sweep_age_s = Some(600);
        assert!(f.warning() && flag(&f));
        let ev = freshness_warnings(&mut w, std::slice::from_ref(&f), 60);
        assert_eq!(names(&ev), ["perm_sweep_stale"]);
        f.evidence_aged_out = 0;
        let ev = freshness_warnings(&mut w, std::slice::from_ref(&f), 120);
        assert_eq!(names(&ev), ["perm_evidence_aged_out_cleared"]);
    }

    /// Review M-A: the clock behind the high-water mark is a metric.
    #[test]
    fn clock_behind_mark_metric() {
        let m = metrics_text(&Src(vec![fresh("behind:42", None)]));
        assert!(
            m.lines().any(|l| l == "lf_clock_behind_mark_seconds 42"),
            "{m}"
        );
        assert!(!metrics_text(&Src(vec![])).contains("lf_clock_behind_mark"));
    }

    #[test]
    fn freshness_metrics_per_host() {
        let m = metrics_text(&Src(vec![fresh("ga", Some(600)), fresh("gb", None)]));
        for line in [
            "lf_perm_sweep_age_seconds{host=\"ga\"} 600",
            "lf_perm_sweep_age_seconds{host=\"gb\"} -1",
            "lf_perm_max_staleness_seconds{host=\"ga\"} 1000",
            "lf_sync_heartbeat_age_seconds{host=\"gb\"} 1",
            "lf_perm_sweep_stale_warning{host=\"ga\"} 1",
            "lf_perm_sweep_stale_warning{host=\"gb\"} 0",
        ] {
            assert!(m.lines().any(|l| l == line), "{line}: {m}");
        }
        assert!(
            metrics_text(&Src(vec![]))
                .find("lf_perm_sweep_age")
                .is_none()
        );
        // Review M4: old evidence warns even with a fresh sweep.
        let mut e = fresh("ge", Some(1));
        e.evidence_age_s = Some(600);
        assert!(e.warning());
        assert!(
            metrics_text(&Src(vec![e]))
                .lines()
                .any(|l| l == "lf_perm_evidence_age_seconds{host=\"ge\"} 600")
        );
    }

    #[test]
    fn ok_only_on_200() {
        let a = serve_once(b"HTTP/1.1 200 OK\r\ncontent-length: 2\r\n\r\nok");
        probe_healthz(a, Duration::from_secs(2)).unwrap();
        let a = serve_once(b"HTTP/1.1 503 Service Unavailable\r\n\r\n");
        assert!(probe_healthz(a, Duration::from_secs(2)).is_err());
        let a = serve_once(b"garbage 200\r\n");
        assert!(probe_healthz(a, Duration::from_secs(2)).is_err());
    }

    #[test]
    fn nothing_listening_is_unhealthy() {
        let a = TcpListener::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap();
        // The listener is dropped: connection refused.
        assert!(probe_healthz(a, Duration::from_secs(2)).is_err());
    }

    #[test]
    fn silent_server_times_out() {
        let l = TcpListener::bind("127.0.0.1:0").unwrap();
        let a = l.local_addr().unwrap();
        let t = std::time::Instant::now();
        assert!(probe_healthz(a, Duration::from_millis(300)).is_err());
        assert!(t.elapsed() < Duration::from_secs(5));
        drop(l);
    }

    #[test]
    fn probe_addr_maps_unspecified_to_loopback() {
        assert_eq!(
            probe_addr("0.0.0.0:9100".parse().unwrap()).unwrap(),
            "127.0.0.1:9100".parse().unwrap()
        );
        assert_eq!(
            probe_addr("[::]:9100".parse().unwrap()).unwrap(),
            "[::1]:9100".parse().unwrap()
        );
        assert_eq!(
            probe_addr("10.1.2.3:9100".parse().unwrap()).unwrap(),
            "10.1.2.3:9100".parse().unwrap()
        );
        assert!(probe_addr("127.0.0.1:0".parse().unwrap()).is_err());
    }
}

#[cfg(test)]
mod verify_metrics_tests {
    use super::*;
    use lanternfish_index::reader::VerifyTotals;

    struct Src(Option<VerifyStatus>);

    impl OpsSource for Src {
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
        fn verify_status(&self) -> Option<VerifyStatus> {
            self.0.clone()
        }
    }

    /// D40: the mode and the lifetime counts are in `/metrics`, so "no
    /// corruption across N bytes verified" can be read off.
    #[test]
    fn verification_counts_are_in_the_metrics() {
        let v = VerifyStatus {
            mode: "first-read",
            totals: VerifyTotals {
                docs_verified: 7,
                bytes_verified: 4096,
                read_failures: 1,
                scrub_docs: 9,
                scrub_bytes: 5000,
                scrub_failures: 2,
            },
            scrub_enabled: true,
            scrub_passes: 3,
            last_full_scrub_unix_s: Some(1_700_000_000),
        };
        let m = metrics_text(&Src(Some(v)));
        for line in [
            "lf_content_verify_on 1",
            "lf_content_verified_docs_total 7",
            "lf_content_verified_bytes_total 4096",
            "lf_content_verify_read_failures_total 1",
            "lf_content_scrub_docs_total 9",
            "lf_content_scrub_bytes_total 5000",
            "lf_content_scrub_failures_total 2",
            "lf_content_scrub_passes_total 3",
            "lf_content_scrub_last_full_pass_timestamp_seconds 1700000000",
        ] {
            assert!(m.lines().any(|l| l == line), "{line} missing:\n{m}");
        }
        let off = VerifyStatus {
            mode: "off",
            ..Default::default()
        };
        let m = metrics_text(&Src(Some(off)));
        assert!(m.lines().any(|l| l == "lf_content_verify_on 0"));
        assert!(!metrics_text(&Src(None)).contains("lf_content_"));
    }
}

#[cfg(test)]
mod outbox_metrics_tests {
    use super::*;
    use lanternfish_scm::store::OutboxCounts;

    struct Src(Option<OutboxCounts>);

    impl OpsSource for Src {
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
        fn outbox_status(&self) -> Option<OutboxCounts> {
            self.0
        }
    }

    /// R68: two store-wide gauges with no label; absent (never 0) when the
    /// store does not read.
    #[test]
    fn outbox_gauges_are_store_wide_and_unlabelled() {
        let m = metrics_text(&Src(Some(OutboxCounts {
            pending: 4,
            held: 600,
        })));
        let series: Vec<&str> = m.lines().filter(|l| l.starts_with("lf_outbox_")).collect();
        assert_eq!(series, ["lf_outbox_pending 4", "lf_outbox_held 600"], "{m}");
        assert!(m.contains("# TYPE lf_outbox_pending gauge\n"));
        assert!(m.contains("# TYPE lf_outbox_held gauge\n"));
        let m = metrics_text(&Src(None));
        assert!(!m.contains("lf_outbox_"), "{m}");
    }
}

#[cfg(test)]
mod deps_metrics_tests {
    use super::*;
    use crate::deps_build::DepsStatus;

    #[test]
    fn values_that_are_not_known_have_no_line() {
        let series = |d: &DepsStatus| -> Vec<String> {
            deps_metrics_text(d)
                .lines()
                .filter(|l| !l.starts_with('#'))
                .map(String::from)
                .collect()
        };
        let mut d = DepsStatus {
            builds_ok: 2,
            builds_failed: 3,
            builds_disk_floor: 4,
            ..DepsStatus::default()
        };
        let counts = [
            "lf_deps_builds_total{outcome=\"ok\"} 2",
            "lf_deps_builds_total{outcome=\"failed\"} 3",
            "lf_deps_builds_total{outcome=\"disk_floor\"} 4",
        ];
        assert_eq!(series(&d)[..3], counts);
        assert_eq!(series(&d)[3..], ["lf_deps_graph_bytes 0"]);
        d.last_build_s = Some(1.5);
        d.last_success_unix_s = Some(1_700_000_000);
        d.graph_bytes = 9;
        assert_eq!(
            series(&d)[3..],
            [
                "lf_deps_last_build_seconds 1.5",
                "lf_deps_last_success_timestamp_seconds 1700000000",
                "lf_deps_graph_bytes 9",
            ]
        );
    }
}
