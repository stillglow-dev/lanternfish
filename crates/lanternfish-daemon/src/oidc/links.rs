//! IdP link claims (design `deploy.md` §2.6).
//!
//! A configured claim names the principal's **stable** account id on a
//! host. Two halves:
//!
//! - [`AssertedLinks`], written by the authenticator on every accepted
//!   token and read by `SyncedVisibility` on the same request: a committed
//!   IdP link counts only while the principal's newest token asserts
//!   exactly that account. A token whose claim was removed or changed
//!   therefore never sees through the old link, not even once; an older,
//!   still-valid token cannot re-assert what a newer one dropped; and a
//!   principal with no entry (never seen, or the table full) has no IdP
//!   links at all. Fail closed throughout. This table is in memory: after a
//!   restart it starts empty, and the order that matters for links is the
//!   store's (below).
//! - **Order across restarts** (F5, perm-freshness): the store keeps, per
//!   (principal, host), the `iat` of the newest token applied
//!   (`idp_link_order`), and refuses an older one, so an older, still-valid
//!   token seen first after a restart cannot write back a link a newer one
//!   removed or changed. Tokens without `iat` are refused at
//!   verification when link claims are configured (review M1), so every
//!   assertion is ordered. Two tokens with the same `iat` that disagree
//!   leave the host unlinked until a token with a later `iat` (the next
//!   refresh): never a permanent state.
//! - the link writer, a thread with its own store connection, which
//!   commits link changes in batches (at most one write per principal and
//!   host per flush), refuses conflicts (an operator link wins; an account
//!   live-linked to another principal is never moved), refreshes expiry
//!   and sweeps expired links. Nothing on the request path writes.

use std::collections::{BTreeMap, HashMap};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use lanternfish_scm::caps::HostKind;
use lanternfish_scm::model::{HostId, PrincipalId, UnixMillis};
use lanternfish_scm::store::{IdpLinkOutcome, Store};
use serde_json::Value;

use super::{LinkObserver, Verified};
use crate::config::{Config, LogLevel, OidcConfig, canonical_account_id};
use crate::log;

/// Most principals tracked; past it, new principals get no entry (and so
/// no IdP links) until old entries expire **[T]**.
pub const MAX_PRINCIPALS: usize = 100_000;
/// Writer flush period: at most one write per (principal, host) per flush.
pub const FLUSH: Duration = Duration::from_secs(1);
/// Writer-side memo of a committed link, before re-reading the store.
pub const MEMO_TTL: Duration = Duration::from_secs(60);
/// Expiry sweep period of the writer.
pub const SWEEP: Duration = Duration::from_secs(60);
/// How long after a token first asserts an account the host reads as
/// "linking" rather than "not linked" while no link counts: the writer
/// commits within a flush or two. Bounded by time, not by the writer's
/// outcome, so the words never tell whether the link was refused (an
/// account held by another principal reads the same as a free one).
pub const LINKING: Duration = Duration::from_secs(15);

#[derive(Debug, Clone, PartialEq)]
struct Assertion {
    account: Option<String>,
    /// `iat` of the token that set it.
    issued: f64,
    /// Until when that token is acceptable (`exp + leeway`).
    valid_until: f64,
    /// When tokens began asserting this account without a gap (the
    /// request clock): a newer token naming the same account, while the
    /// previous one is still valid, keeps it.
    since: f64,
}

/// The accounts principals' newest tokens assert, per link-claim host.
#[derive(Debug)]
pub struct AssertedLinks {
    /// host → (claim, kind).
    hosts: BTreeMap<HostId, (String, HostKind)>,
    m: Mutex<HashMap<String, BTreeMap<HostId, Assertion>>>,
    cap: usize,
}

impl AssertedLinks {
    pub fn from_config(cfg: &Config, o: &OidcConfig) -> Result<Self> {
        let mut hosts = BTreeMap::new();
        for (h, lc) in &o.link_claims {
            let kind = cfg
                .host(h)
                .and_then(|x| x.host_kind())
                .with_context(|| format!("link claim host {h}"))?;
            hosts.insert(
                HostId::new(h.clone()).map_err(|e| anyhow::anyhow!("{e}"))?,
                (lc.claim.clone(), kind),
            );
        }
        Ok(Self::new(hosts, MAX_PRINCIPALS))
    }

    pub fn new(hosts: BTreeMap<HostId, (String, HostKind)>, cap: usize) -> Self {
        AssertedLinks {
            hosts,
            m: Mutex::new(HashMap::new()),
            cap,
        }
    }

    /// The account the payload asserts on each link-claim host (`None`:
    /// absent, not a string, or not a canonical account id of that kind).
    pub fn extract(
        &self,
        payload: &serde_json::Map<String, Value>,
    ) -> BTreeMap<HostId, Option<String>> {
        self.hosts
            .iter()
            .map(|(h, (claim, kind))| {
                let a = payload
                    .get(claim)
                    .and_then(|v| v.as_str())
                    .filter(|s| canonical_account_id(*kind, s))
                    .map(str::to_string);
                (h.clone(), a)
            })
            .collect()
    }

    /// Record what a token asserts. An assertion from a token issued
    /// before the stored one is ignored; two tokens issued at the same
    /// instant that disagree leave the host unlinked until a token issued
    /// later (the next refresh).
    pub fn record(
        &self,
        principal: &str,
        asserted: &BTreeMap<HostId, Option<String>>,
        issued: f64,
        valid_until: f64,
        now: f64,
    ) {
        let mut m = self.m.lock().unwrap_or_else(|e| e.into_inner());
        if !m.contains_key(principal) && m.len() >= self.cap {
            m.retain(|_, hs| hs.values().any(|a| a.valid_until > now));
            if m.len() >= self.cap {
                // Fail closed: this principal has no entry, so no IdP link.
                return;
            }
        }
        let e = m.entry(principal.to_string()).or_default();
        for (h, a) in asserted {
            match e.get_mut(h) {
                Some(cur) if issued < cur.issued => {}
                Some(cur) if issued == cur.issued => {
                    if cur.account != *a {
                        cur.account = None;
                    }
                    cur.valid_until = cur.valid_until.max(valid_until);
                }
                cur => {
                    let since = cur
                        .filter(|c| c.account == *a && c.valid_until > now)
                        .map_or(now, |c| c.since);
                    e.insert(
                        h.clone(),
                        Assertion {
                            account: a.clone(),
                            issued,
                            valid_until,
                            since,
                        },
                    );
                }
            }
        }
    }

    /// The committed IdP link `(principal, host, account)` counts now.
    pub fn agrees(&self, principal: &str, host: &HostId, account: &str, now: f64) -> bool {
        let m = self.m.lock().unwrap_or_else(|e| e.into_inner());
        m.get(principal)
            .and_then(|hs| hs.get(host))
            .is_some_and(|a| a.account.as_deref() == Some(account) && a.valid_until > now)
    }

    /// The principal's current token asserts an account on `host`, first
    /// asserted less than [`LINKING`] ago: a link the writer is about to
    /// commit. Words only: it never makes a link count.
    pub fn linking(&self, principal: &str, host: &HostId, now: f64) -> bool {
        let m = self.m.lock().unwrap_or_else(|e| e.into_inner());
        m.get(principal)
            .and_then(|hs| hs.get(host))
            .is_some_and(|a| {
                a.account.is_some()
                    && a.valid_until > now
                    && now >= a.since
                    && now - a.since < LINKING.as_secs_f64()
            })
    }

    /// Principals tracked.
    pub fn len(&self) -> usize {
        self.m.lock().unwrap_or_else(|e| e.into_inner()).len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

impl crate::visibility::IdpLinkGate for AssertedLinks {
    fn agrees(&self, p: &PrincipalId, host: &HostId, account: &str, now: UnixMillis) -> bool {
        AssertedLinks::agrees(self, &p.0, host, account, now.0 as f64 / 1000.0)
    }

    fn linking(&self, p: &PrincipalId, host: &HostId, now: UnixMillis) -> bool {
        AssertedLinks::linking(self, &p.0, host, now.0 as f64 / 1000.0)
    }
}

/// One assertion for the writer.
#[derive(Debug, Clone)]
pub struct LinkMsg {
    pub principal: PrincipalId,
    pub host: HostId,
    pub account: Option<String>,
    /// Token `iat` (seconds).
    pub issued: f64,
    /// Token `exp` (seconds); the link expires `ttl` after it.
    pub exp: f64,
}

/// The authenticator's hook: record, then queue for the writer.
#[derive(Debug)]
pub struct Observer {
    pub asserted: Arc<AssertedLinks>,
    pub writer: Option<mpsc::Sender<LinkMsg>>,
}

impl LinkObserver for Observer {
    fn observe(&self, v: &Verified<'_>) {
        if self.asserted.hosts.is_empty() {
            return;
        }
        let a = self.asserted.extract(v.payload);
        self.asserted
            .record(v.principal.as_str(), &a, v.issued, v.exp, v.now);
        if let Some(tx) = &self.writer {
            for (h, acc) in a {
                let _ = tx.send(LinkMsg {
                    principal: lanternfish_scm::model::PrincipalId(
                        v.principal.as_str().to_string(),
                    ),
                    host: h,
                    account: acc,
                    issued: v.issued,
                    exp: v.exp,
                });
            }
        }
    }
}

/// Link writer counters (`/metrics`).
#[derive(Debug, Default)]
pub struct LinkCounters {
    pub writes: AtomicU64,
    pub conflicts: AtomicU64,
    pub expired: AtomicU64,
    pub errors: AtomicU64,
}

/// Token seconds to store milliseconds.
fn secs_to_ms(s: f64) -> UnixMillis {
    UnixMillis((s * 1000.0) as i64)
}

/// Apply one assertion to the store (the writer's step; tests call it).
pub fn apply(
    store: &mut Store,
    m: &LinkMsg,
    ttl: Duration,
    now: UnixMillis,
    counters: &LinkCounters,
) -> Result<Option<IdpLinkOutcome>> {
    let out = match &m.account {
        Some(a) => {
            let exp_ms = (m.exp * 1000.0) as i64 + ttl.as_millis() as i64;
            let o = store.assert_idp_link(
                &m.principal,
                &m.host,
                a,
                UnixMillis(exp_ms),
                secs_to_ms(m.issued),
                now,
            )?;
            match o {
                IdpLinkOutcome::Older => {
                    log::event(
                        LogLevel::Info,
                        "serve",
                        "idp_link_older_token",
                        &[
                            ("host", Value::from(m.host.as_str())),
                            ("principal", Value::from(m.principal.0.as_str())),
                        ],
                    );
                }
                IdpLinkOutcome::ConflictOperator
                | IdpLinkOutcome::OperatorOnHost
                | IdpLinkOutcome::ConflictIdp
                | IdpLinkOutcome::Retired
                | IdpLinkOutcome::TieConflict => {
                    counters.conflicts.fetch_add(1, Ordering::Relaxed);
                    log::event(
                        LogLevel::Warn,
                        "serve",
                        "idp_link_conflict",
                        &[
                            ("host", Value::from(m.host.as_str())),
                            ("principal", Value::from(m.principal.0.as_str())),
                            ("with", Value::from(o.as_str())),
                        ],
                    );
                }
                IdpLinkOutcome::Inserted | IdpLinkOutcome::Refreshed => {
                    counters.writes.fetch_add(1, Ordering::Relaxed);
                    log::event(
                        LogLevel::Info,
                        "serve",
                        "idp_link_written",
                        &[
                            ("host", Value::from(m.host.as_str())),
                            ("principal", Value::from(m.principal.0.as_str())),
                            ("outcome", Value::from(o.as_str())),
                        ],
                    );
                }
                _ => {}
            }
            Some(o)
        }
        None => {
            let n = store.remove_idp_links(&m.principal, &m.host, secs_to_ms(m.issued), now)?;
            if n > 0 {
                counters.writes.fetch_add(1, Ordering::Relaxed);
                log::event(
                    LogLevel::Info,
                    "serve",
                    "idp_link_removed",
                    &[
                        ("host", Value::from(m.host.as_str())),
                        ("principal", Value::from(m.principal.0.as_str())),
                    ],
                );
            }
            None
        }
    };
    Ok(out)
}

/// The running writer.
#[derive(Debug)]
pub struct WriterHandle {
    tx: mpsc::Sender<LinkMsg>,
    stop: Arc<AtomicBool>,
    thread: Option<std::thread::JoinHandle<()>>,
}

type Key = (String, String);

impl WriterHandle {
    /// Start the `oidc-links` thread on its own connection to the store.
    pub fn start(store_path: PathBuf, ttl: Duration, counters: Arc<LinkCounters>) -> Result<Self> {
        let mut store = Store::open(&store_path)
            .with_context(|| format!("opening {} for IdP links", store_path.display()))?;
        let (tx, rx) = mpsc::channel::<LinkMsg>();
        let stop = Arc::new(AtomicBool::new(false));
        let st = stop.clone();
        let thread = std::thread::Builder::new()
            .name("oidc-links".into())
            .spawn(move || writer_loop(&mut store, &rx, ttl, &st, &counters))
            .context("spawning the oidc-links thread")?;
        Ok(WriterHandle {
            tx,
            stop,
            thread: Some(thread),
        })
    }

    pub fn sender(&self) -> mpsc::Sender<LinkMsg> {
        self.tx.clone()
    }

    pub fn stop(mut self) {
        self.stop.store(true, Ordering::SeqCst);
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

struct LastWrite {
    account: Option<String>,
    expiry_ms: i64,
    at: Instant,
    // Only repeated use of the same assertion is covered. A newer token
    // must meet persisted order, including changes made by another writer.
    issued: f64,
    // A conflict with the current account owner is valid only in this ACL epoch.
    conflict_epoch: Option<u64>,
}

impl LastWrite {
    fn covers(&self, m: &LinkMsg, now: UnixMillis, want_exp: i64, epoch: Option<u64>) -> bool {
        self.account == m.account
            && self.at.elapsed() < MEMO_TTL
            && self.issued == m.issued
            && (self.conflict_epoch.is_none() || self.conflict_epoch == epoch)
            && (self.account.is_none() || (self.expiry_ms - now.0) * 2 > want_exp - now.0)
    }
}

fn writer_loop(
    store: &mut Store,
    rx: &mpsc::Receiver<LinkMsg>,
    ttl: Duration,
    stop: &AtomicBool,
    counters: &LinkCounters,
) {
    // Newest assertion per (principal, host) since the last flush.
    let mut pending: HashMap<Key, LinkMsg> = HashMap::new();
    let mut memo: HashMap<Key, LastWrite> = HashMap::new();
    // The newest `issued` applied per key: an older token never undoes
    // what a newer one asserted (or dropped).
    let mut newest: HashMap<Key, f64> = HashMap::new();
    let mut last_flush = Instant::now();
    let mut last_sweep: Option<Instant> = None;
    while !stop.load(Ordering::SeqCst) {
        match rx.recv_timeout(Duration::from_millis(200)) {
            Ok(m) => {
                let k = (m.principal.0.clone(), m.host.as_str().to_string());
                match pending.get(&k) {
                    Some(p) if p.issued > m.issued => {}
                    _ => {
                        pending.insert(k, m);
                    }
                }
            }
            Err(mpsc::RecvTimeoutError::Timeout) => {}
            Err(mpsc::RecvTimeoutError::Disconnected) => break,
        }
        if last_flush.elapsed() >= FLUSH {
            last_flush = Instant::now();
            let now = UnixMillis::now();
            // Sample before applying any assertion. A concurrent operator release
            // can make this epoch too old for a cache hit, never too new.
            let epoch = if pending.is_empty() {
                None
            } else {
                store.acl_epoch().ok()
            };
            for (k, m) in pending.drain() {
                if newest.get(&k).is_some_and(|n| m.issued < *n) {
                    continue;
                }
                newest.insert(k.clone(), m.issued);
                let want_exp = (m.exp * 1000.0) as i64 + ttl.as_millis() as i64;
                if memo
                    .get(&k)
                    .is_some_and(|last| last.covers(&m, now, want_exp, epoch))
                {
                    continue;
                }
                match apply(store, &m, ttl, now, counters) {
                    Ok(outcome) => {
                        let conflict_epoch = if matches!(
                            outcome,
                            Some(
                                IdpLinkOutcome::ConflictIdp
                                    | IdpLinkOutcome::ConflictOperator
                                    | IdpLinkOutcome::OperatorOnHost
                            )
                        ) {
                            let Some(epoch) = epoch else {
                                memo.remove(&k);
                                continue;
                            };
                            Some(epoch)
                        } else {
                            None
                        };
                        memo.insert(
                            k,
                            LastWrite {
                                account: m.account,
                                expiry_ms: want_exp,
                                at: Instant::now(),
                                issued: m.issued,
                                conflict_epoch,
                            },
                        );
                    }
                    Err(e) => {
                        counters.errors.fetch_add(1, Ordering::Relaxed);
                        memo.remove(&k);
                        log::event(
                            LogLevel::Error,
                            "serve",
                            "idp_link_write_failed",
                            &[("error", Value::from(format!("{e:#}")))],
                        );
                    }
                }
            }
            if memo.len() > 4 * MAX_PRINCIPALS {
                memo.clear();
            }
            if newest.len() > 4 * MAX_PRINCIPALS {
                // A pre-filter only: the store keeps the order (F5).
                newest.clear();
            }
        }
        if last_sweep.is_none_or(|t| t.elapsed() >= SWEEP) {
            last_sweep = Some(Instant::now());
            match store.expire_idp_links(UnixMillis::now()) {
                Ok(n) if n > 0 => {
                    counters.expired.fetch_add(n as u64, Ordering::Relaxed);
                    memo.clear();
                    log::event(
                        LogLevel::Info,
                        "serve",
                        "idp_links_expired",
                        &[("links", Value::from(n))],
                    );
                }
                Ok(_) => {}
                Err(e) => {
                    counters.errors.fetch_add(1, Ordering::Relaxed);
                    log::event(
                        LogLevel::Error,
                        "serve",
                        "idp_link_write_failed",
                        &[("error", Value::from(format!("{e:#}")))],
                    );
                }
            }
        }
    }
}

#[cfg(test)]
mod memo_tests {
    use super::*;

    #[test]
    fn a_fresh_replacement_claim_retries_after_another_writer_advanced_the_order() {
        use lanternfish_scm::caps::HostCaps;
        use lanternfish_scm::guard::GuardMode;
        use lanternfish_scm::store::{HostRecord, default_path};

        let root = tempfile::tempdir().unwrap();
        let path = default_path(root.path());
        let mut other = Store::open(&path).unwrap();
        let now = UnixMillis::now();
        let ttl = Duration::from_secs(600);
        let host = HostId::new("gitlab").unwrap();
        other
            .upsert_host(
                &HostRecord {
                    id: host.clone(),
                    base_url: "https://gitlab.example.test".into(),
                    caps: HostCaps::defaults(HostKind::GitLab),
                    guard_mode: GuardMode::FailClosed,
                },
                now,
            )
            .unwrap();
        let counters = Arc::new(LinkCounters::default());
        let writer = WriterHandle::start(path, ttl, counters.clone()).unwrap();
        let tx = writer.sender();
        let msg = |principal: &str, account: &str, issued: f64| LinkMsg {
            principal: PrincipalId(principal.into()),
            host: host.clone(),
            account: Some(account.into()),
            issued,
            exp: now.0 as f64 / 1000.0 + 600.0,
        };
        // Cover an older assertion, a tied assertion and an unchanged replacement token.
        for (name, account, earlier) in [
            ("older", "17", 10.0),
            ("tie", "18", 20.0),
            ("same", "21", 20.0),
        ] {
            other
                .assert_idp_link(
                    &PrincipalId(format!("retired-{name}")),
                    &host,
                    account,
                    now.saturating_add(ttl),
                    UnixMillis(0),
                    now,
                )
                .unwrap();
            // Apply on an independent connection; this writer has no memo for it.
            let asserted = if name == "tie" { "19" } else { account };
            assert_eq!(
                apply(
                    &mut other,
                    &msg(name, asserted, 20.0),
                    ttl,
                    now,
                    &LinkCounters::default()
                )
                .unwrap(),
                Some(if name == "tie" {
                    IdpLinkOutcome::Inserted
                } else {
                    IdpLinkOutcome::ConflictIdp
                })
            );
            tx.send(msg(name, account, earlier)).unwrap();
        }
        let wait_for = |store: &Store, name: &str, account: &str| {
            let start = Instant::now();
            while !store
                .perm_facts(&PrincipalId(name.into()))
                .unwrap()
                .links
                .iter()
                .any(|l| l.account == account)
            {
                assert!(start.elapsed() < FLUSH * 6, "writer did not commit {name}");
                std::thread::sleep(Duration::from_millis(25));
            }
        };
        // Seeing this sentinel means every previously enqueued assertion has
        // entered a flush. A later send cannot coalesce with that batch.
        tx.send(msg("sentinel", "99", 1.0)).unwrap();
        wait_for(&other, "sentinel", "99");
        let start = Instant::now();
        while counters.conflicts.load(Ordering::Relaxed) < 2 {
            assert!(
                start.elapsed() < FLUSH * 6,
                "writer did not observe both conflicts"
            );
            std::thread::sleep(Duration::from_millis(25));
        }
        for (name, account) in [("older", "17"), ("tie", "18"), ("same", "21")] {
            other
                .retire_idp_link(&PrincipalId(format!("retired-{name}")), &host, account)
                .unwrap();
            let issued = if name == "same" { 20.0 } else { 30.0 };
            tx.send(msg(name, account, issued)).unwrap();
        }
        wait_for(&other, "older", "17");
        wait_for(&other, "tie", "18");
        wait_for(&other, "same", "21");
        writer.stop();
    }

    #[test]
    fn a_fresh_token_retries_an_idp_conflict() {
        let mut claim = LinkMsg {
            principal: PrincipalId("oidc:new".into()),
            host: HostId::new("gitlab").unwrap(),
            account: Some("17".into()),
            issued: 10.0,
            exp: 90.0,
        };
        let last = LastWrite {
            account: claim.account.clone(),
            expiry_ms: 90_000,
            at: Instant::now(),
            issued: claim.issued,
            conflict_epoch: Some(7),
        };
        assert!(last.covers(&claim, UnixMillis(20_000), 90_000, Some(7)));
        assert!(!last.covers(&claim, UnixMillis(20_000), 90_000, Some(8)));
        assert!(!last.covers(&claim, UnixMillis(20_000), 90_000, None));
        claim.issued += 1.0;
        assert!(!last.covers(&claim, UnixMillis(20_000), 90_000, Some(7)));
    }
}
