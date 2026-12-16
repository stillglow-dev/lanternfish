use std::collections::BTreeMap;

use rand::{Rng, SeedableRng};

use super::*;
use crate::advertise::{AdvertCaps, Advertiser, GitAdvertiser};
use crate::driver::SyncLoop;
use crate::fetch::{FetcherConfig, HardenedFetcher, RefFetcher};
use crate::gitx::GitCred;
use crate::hosts::plain_git::{BUCKET, PlainGitHost, PlainGitRepo, sync_inventory};
use crate::model::{HostId, HostRepoId, Oid, Visibility};
use crate::reconcile::{ReconcileConfig, Reconciler};
use crate::store::{RepoState, Sinks, Store};
use crate::testkit::{self, FakeAdvertiser, FakeFetcher, FakeRemotes};

const H: f64 = 3600.0;

fn host_id() -> HostId {
    HostId::new("plain").unwrap()
}

fn key(url: &str) -> RepoKey {
    RepoKey::new(host_id(), HostRepoId::new(url).unwrap())
}

fn t0() -> UnixMillis {
    UnixMillis(1_700_000_000_000)
}

fn at(s: f64) -> UnixMillis {
    UnixMillis(t0().0 + (s * 1000.0) as i64)
}

fn secs_between(a: UnixMillis, b: UnixMillis) -> f64 {
    (b.0 - a.0) as f64 / 1000.0
}

// ---- pure scheduler ---------------------------------------------------------

#[test]
fn base_interval_is_clamped_and_falls_with_activity() {
    let c = ScheduleConfig::default();
    assert_eq!(c.base_interval(0.0), 300.0 / 0.001f64.sqrt());
    assert_eq!(c.base_interval(1e9), 45.0);
    assert_eq!(c.base_interval(-5.0), c.base_interval(0.0));
    let mut last = f64::INFINITY;
    for l in [0.0, 0.01, 0.1, 1.0, 10.0, 100.0] {
        let b = c.base_interval(l);
        assert!(b <= last && (45.0..=8.0 * H).contains(&b), "{l}: {b}");
        last = b;
    }
    let slow = ScheduleConfig { k: 1e9, ..c };
    assert_eq!(slow.base_interval(0.0), 8.0 * H);
}

#[test]
fn activity_decays_with_a_seven_day_half_life() {
    let c = ScheduleConfig::default();
    let l = c.observe(0.0, Duration::ZERO, 10);
    let week = c.observe(l, Duration::from_secs(7 * 24 * 3600), 0);
    assert!((week / l - 0.5).abs() < 1e-9, "{week} vs {l}");
    // A steady rate of r changes per hour converges to about r.
    let mut lam = 0.0;
    // (Ten half-lives at two per hour.)
    for _ in 0..2 * 24 * 70 {
        lam = c.observe(lam, Duration::from_secs(1800), 1);
    }
    assert!((lam - 2.0).abs() < 0.05, "{lam}");
}

fn sched_with(n: usize) -> (Scheduler, Vec<RepoKey>) {
    let mut s = Scheduler::new(ScheduleConfig::default(), 7);
    let keys: Vec<RepoKey> = (0..n)
        .map(|i| key(&format!("https://git.example.test/r{i:04}.git")))
        .collect();
    for k in &keys {
        s.add_repo(k, t0());
    }
    (s, keys)
}

/// Run every due item at `now` as a successful reconcile with `changes`.
fn serve(s: &mut Scheduler, now: UnixMillis, changes: usize) -> Vec<Due> {
    let due = s.due(now);
    for d in &due {
        let row = s.plan_success(&d.repo, d.cause, changes, now).unwrap();
        s.commit(row, d.cause, now);
    }
    due
}

#[test]
fn new_repos_bootstrap_at_once_then_poll_within_the_ceiling() {
    let (mut s, keys) = sched_with(50);
    let due = serve(&mut s, t0(), 0);
    assert_eq!(due.len(), 50);
    assert!(
        due.iter()
            .all(|d| d.cause == ChangeCause::Bootstrap && d.tier == Tier::Bootstrap)
    );
    for k in &keys {
        let r = s.row(k).unwrap();
        let wait = secs_between(t0(), r.next_due);
        assert!((45.0..=8.0 * H).contains(&wait), "{wait}");
        assert_eq!(r.tier, Tier::WarmCold);
    }
    assert!(s.due(at(1.0)).is_empty());
}

/// The 8 h ceiling holds after jitter and the hook factor, for every λ.
#[test]
fn ceiling_holds_after_jitter_and_hook_factor() {
    let (mut s, keys) = sched_with(200);
    serve(&mut s, t0(), 0);
    for k in &keys {
        s.set_hooks_healthy(k, true);
    }
    let mut now = t0();
    for i in 0..20 {
        now = UnixMillis(now.0 + 8 * 3600 * 1000);
        for k in &keys {
            s.hint(k, UnixMillis(now.0 - 5_000));
        }
        for d in s.due(now) {
            let row = s.plan_success(&d.repo, d.cause, i % 3, now).unwrap();
            let wait = secs_between(now, row.next_due);
            assert!((45.0..=8.0 * H).contains(&wait), "{wait}");
            s.commit(row, d.cause, now);
        }
    }
}

/// Healthy hooks stretch the interval ×4 only while they have announced
/// every change; one change the poll found unannounced resets it.
#[test]
fn hook_factor_needs_trust_and_health() {
    let (mut s, keys) = sched_with(1);
    let k = &keys[0];
    serve(&mut s, t0(), 0);
    let base = s.unscaled_interval(s.row(k).unwrap());
    s.set_hooks_healthy(k, true);
    assert_eq!(s.unscaled_interval(s.row(k).unwrap()), base, "no trust yet");
    // A hinted change earns trust.
    let now = at(100.0);
    s.hint(k, now);
    let later = at(103.0);
    let d = s.due(later);
    assert_eq!(d[0].cause, ChangeCause::Hint);
    let row = s.plan_success(k, ChangeCause::Hint, 1, later).unwrap();
    assert!(row.hook_trusted);
    s.commit(row, ChangeCause::Hint, later);
    let r = s.row(k).unwrap().clone();
    let trusted = s.unscaled_interval(&r);
    let plain = s.cfg.clamp(s.cfg.base_interval(r.lambda));
    assert!((trusted - (plain * 4.0).min(8.0 * H)).abs() < 1e-6);
    // Unhealthy subscriptions drop the factor at once.
    s.set_hooks_healthy(k, false);
    assert_eq!(s.unscaled_interval(&r), plain);
    s.set_hooks_healthy(k, true);
    // A poll that finds an unannounced change resets trust.
    let row = s.plan_success(k, ChangeCause::Poll, 2, at(5000.0)).unwrap();
    assert!(!row.hook_trusted);
    s.commit(row, ChangeCause::Poll, at(5000.0));
    let r = s.row(k).unwrap().clone();
    assert_eq!(
        s.unscaled_interval(&r),
        s.cfg.clamp(s.cfg.base_interval(r.lambda))
    );
}

/// S8: a storm of duplicate hints costs at most one reconcile per repo per
/// spacing window; forged hints for unknown repos do nothing.
#[test]
fn hint_storm_coalesces_and_is_spaced() {
    let (mut s, keys) = sched_with(3);
    serve(&mut s, t0(), 0);
    assert!(!s.hint(&key("https://evil.example.test/x.git"), at(1.0)));
    let mut runs = 0;
    let mut last: Option<UnixMillis> = None;
    // 100 hints per second for a minute on one repo.
    for ms in (0..60_000).step_by(10) {
        let now = at(10.0 + ms as f64 / 1000.0);
        s.hint(&keys[0], now);
        for d in s.due(now) {
            assert_eq!(d.repo, keys[0]);
            assert_eq!(d.cause, ChangeCause::Hint);
            if let Some(l) = last {
                assert!(secs_between(l, now) >= 10.0 - 1e-9, "spacing");
            }
            last = Some(now);
            runs += 1;
            let row = s.plan_success(&d.repo, d.cause, 0, now).unwrap();
            s.commit(row, d.cause, now);
        }
    }
    assert!((5..=7).contains(&runs), "{runs}");
    // The first run waits out the debounce.
    let (mut s, keys) = sched_with(1);
    serve(&mut s, t0(), 0);
    s.hint(&keys[0], at(100.0));
    assert!(s.due(at(101.9)).is_empty());
    assert_eq!(s.due(at(102.0)).len(), 1);
}

#[test]
fn failures_back_off_and_deferrals_wait() {
    let (mut s, keys) = sched_with(1);
    let k = &keys[0];
    serve(&mut s, t0(), 0);
    let mut waits = vec![];
    for i in 0..12 {
        let now = at(i as f64 * 9.0 * H);
        let row = s.plan_failure(k, "boom", now).unwrap();
        waits.push(secs_between(now, row.next_due));
        s.commit(row, ChangeCause::Poll, now);
    }
    assert_eq!(waits[0], 45.0);
    assert_eq!(waits[1], 90.0);
    assert!(waits.windows(2).all(|w| w[1] >= w[0]));
    assert_eq!(*waits.last().unwrap(), 8.0 * H);
    assert_eq!(s.row(k).unwrap().consecutive_failures, 12);
    let row = s
        .plan_success(k, ChangeCause::Poll, 0, at(200.0 * H))
        .unwrap();
    assert_eq!(row.consecutive_failures, 0);
    assert!(row.last_error.is_none());
    s.commit(row, ChangeCause::Poll, at(200.0 * H));
    // Deferred: retry at the budget's time, the hint kept.
    s.hint(k, at(201.0 * H));
    let row = s
        .plan_deferred(k, Some(secs(at(202.0 * H))), at(201.0 * H))
        .unwrap();
    assert_eq!(row.next_due, at(202.0 * H));
    assert!(row.hinted_at.is_some());
    // Parked (a host skip): due at the ceiling, hint dropped, but the
    // interval the overdue deadline reads is the one before the skip.
    let iv = s.row(k).unwrap().interval_s;
    assert!(iv < 8.0 * H, "{iv}");
    s.hint(k, at(299.0 * H));
    let row = s.plan_parked(k, at(300.0 * H)).unwrap();
    assert_eq!(row.next_due, at(308.0 * H));
    assert!(row.hinted_at.is_none());
    assert_eq!(row.interval_s, iv, "a skip never extends interval_s");
    // Idle (quarantined): parked at the ceiling, hint dropped.
    let row = s.plan_idle(k, at(300.0 * H)).unwrap();
    assert_eq!(row.next_due, at(308.0 * H));
    assert!(row.hinted_at.is_none());
}

fn secs(t: UnixMillis) -> f64 {
    t.0 as f64 / 1000.0
}

/// Water-filling: demand over a tier's capacity scales the tier's
/// intervals up uniformly to fit; a tier that cannot fit even at the
/// ceiling is reported over budget.
#[test]
fn rebalance_water_fills_and_reports_over_budget() {
    let (mut s, keys) = sched_with(100);
    // This case checks the exact scaled interval. The jittered case below
    // checks the spread of due times.
    s.cfg.jitter = 0.0;
    serve(&mut s, t0(), 0);
    // Make everything hot: λ well above the threshold.
    let now = at(60.0);
    for k in &keys {
        let row = s.plan_success(k, ChangeCause::Poll, 500, now).unwrap();
        s.commit(row, ChangeCause::Poll, now);
    }
    assert!(keys.iter().all(|k| s.row(k).unwrap().tier == Tier::Hot));
    let demand = |s: &Scheduler| -> f64 {
        keys.iter()
            .map(|k| 3600.0 / s.row(k).unwrap().interval_s)
            .sum()
    };
    let unscaled = demand(&s);
    let cap = unscaled / 3.0;
    s.rebalance(&BTreeMap::from([(Tier::Hot, cap)]), 1.0);
    assert!(s.over_budget().is_empty());
    let scaled = demand(&s);
    assert!(
        scaled <= cap * 1.0001 && scaled >= cap * 0.99,
        "{scaled} vs {cap}"
    );
    assert!(s.scale(Tier::Hot) > 1.0);
    for k in &keys {
        let r = s.row(k).unwrap();
        assert!((45.0..=8.0 * H).contains(&r.interval_s));
        assert_eq!(
            r.next_due.0,
            r.last_poll_at.unwrap().0 + (r.interval_s * 1000.0).round() as i64
        );
    }
    // Capacity below one poll per repo per 8 h: over budget, at the ceiling.
    s.rebalance(&BTreeMap::from([(Tier::Hot, 1.0)]), 1.0);
    assert_eq!(s.over_budget(), vec![Tier::Hot]);
    assert!(keys.iter().all(|k| s.row(k).unwrap().interval_s == 8.0 * H));
    // Plenty of capacity: back to unscaled.
    s.rebalance(&BTreeMap::from([(Tier::Hot, 1e9)]), 1.0);
    assert!(s.over_budget().is_empty());
    assert_eq!(s.scale(Tier::Hot), 1.0);
}

#[test]
fn rebalance_preserves_deferred_and_parked_rows_until_the_next_poll() {
    let (mut s, keys) = sched_with(4);
    serve(&mut s, t0(), 0);
    let now = t0();
    let rows = [
        s.plan_deferred(&keys[0], Some(at(60.0 * H).0 as f64 / 1000.0), now)
            .unwrap(),
        s.plan_parked(&keys[1], now).unwrap(),
        s.plan_idle(&keys[2], now).unwrap(),
        // A one-second retry can also fall in the tick of the last poll.
        s.plan_deferred(&keys[3], None, now).unwrap(),
    ];
    for r in &rows {
        s.commit(r.clone(), ChangeCause::Poll, now);
    }
    let capacity = BTreeMap::from([(Tier::WarmCold, 0.01)]);
    for restarted in [false, true] {
        if restarted {
            let mut resumed = Scheduler::new(s.cfg, 8);
            resumed.load(s.rows().cloned());
            s = resumed;
        }
        s.rebalance(&capacity, 1.0);
        for row in &rows {
            assert_eq!(s.row(&row.repo), Some(row), "restart={restarted}");
        }
    }
    let later = at(61.0 * H);
    let fresh = s
        .plan_success(&keys[0], ChangeCause::Poll, 0, later)
        .unwrap();
    s.commit(fresh.clone(), ChangeCause::Poll, later);
    s.rebalance(&BTreeMap::new(), 1.0);
    assert!(s.row(&keys[0]).unwrap().interval_s < fresh.interval_s);
}

#[test]
fn rebalance_keeps_jitter_and_a_repeat_at_the_same_capacity_is_stable() {
    let (mut s, keys) = sched_with(16);
    serve(&mut s, t0(), 0);
    let capacity = BTreeMap::from([(Tier::WarmCold, 4.0)]);
    s.rebalance(&capacity, 1.0);
    let due: BTreeSet<_> = s.rows().map(|row| row.next_due).collect();
    assert!(due.len() > 1, "rebalancing synchronized all polls");
    let before: Vec<_> = s.rows().cloned().collect();
    s.rebalance(&capacity, 1.0);
    assert_eq!(s.rows().cloned().collect::<Vec<_>>(), before);
    for key in keys {
        let row = s.row(&key).unwrap();
        let wait = secs_between(t0(), row.next_due);
        assert!(
            (s.cfg.min_interval.as_secs_f64()..=s.cfg.max_interval.as_secs_f64()).contains(&wait)
        );
        assert!((wait - row.interval_s).abs() <= row.interval_s * s.cfg.jitter + 0.001);
    }
}

/// Design §7.3: the schedule survives a restart.
#[test]
fn schedule_rows_round_trip_through_the_store() {
    let d = tempfile::tempdir().unwrap();
    let (host, _) = fake_host(3);
    let mut store = testkit::open_store(d.path(), &host_id());
    sync_inventory(&mut store, &host, t0()).unwrap();
    let mut s = Scheduler::new(ScheduleConfig::default(), 3);
    for m in host.metas() {
        s.add_repo(&m.key, t0());
    }
    let k = host.metas()[1].key.clone();
    s.hint(&k, at(5.0));
    let mut row = s.plan_success(&k, ChangeCause::Hint, 2, at(10.0)).unwrap();
    // A shape this version writes (R77: any other reads as withheld).
    row.last_error = Some("transient: git fetch failed (exit 128): the transfer timed out".into());
    row.consecutive_failures = 3;
    store.put_schedule(&row).unwrap();
    for tier in Tier::ALL {
        let mut r = row.clone();
        r.tier = tier;
        store.put_schedule(&r).unwrap();
        assert_eq!(store.schedule_rows().unwrap()[0].tier, tier);
    }
    store.put_schedule(&row).unwrap();
    drop(store);
    let store = Store::open(&crate::store::default_path(d.path())).unwrap();
    assert_eq!(store.schedule_rows().unwrap(), vec![row.clone()]);
    let mut s2 = Scheduler::new(ScheduleConfig::default(), 3);
    s2.load(store.schedule_rows().unwrap());
    s2.add_repo(&k, at(99.0));
    assert_eq!(s2.row(&k), Some(&row), "add_repo keeps a loaded row");
}

/// R83 test 12: a G-skipped quiet success records `last_poll_at` = the
/// poll's start and `confirmed_at` = the confirming time it was given,
/// never moving it backwards past a later stored one.
#[test]
fn plan_success_writes_confirmed_at_and_keeps_last_poll_at() {
    let (host, _) = fake_host(1);
    let k = host.metas()[0].key.clone();
    let mut s = Scheduler::new(ScheduleConfig::default(), 3);
    s.add_repo(&k, t0());
    let row = s
        .plan_success_at(&k, ChangeCause::Poll, 0, at(100.0), at(40.0))
        .unwrap();
    assert_eq!(row.last_poll_at, Some(at(100.0)));
    assert_eq!(row.confirmed_at, Some(at(40.0)));
    s.commit(row, ChangeCause::Poll, at(100.0));
    // An older confirming time never moves it back.
    let row = s
        .plan_success_at(&k, ChangeCause::Poll, 0, at(200.0), at(30.0))
        .unwrap();
    assert_eq!(row.last_poll_at, Some(at(200.0)));
    assert_eq!(row.confirmed_at, Some(at(40.0)));
    // `plan_success` is a confirmed poll: both are the start.
    s.commit(row, ChangeCause::Poll, at(200.0));
    let row = s.plan_success(&k, ChangeCause::Poll, 0, at(300.0)).unwrap();
    assert_eq!(row.confirmed_at, Some(at(300.0)));
}

/// R83 test 12a: after a G-skipped success recorded `confirmed_at` = the
/// listing's `t` (older than the poll), a failure row keeps it, through
/// `put_schedule_tx`'s upsert, a reopened store's schedule rows, and the
/// `ref_state` read the serve role uses. A failure row that wrote no
/// `confirmed_at` would read back as the unconfirmed `last_poll_at`.
#[test]
fn plan_failure_keeps_confirmed_at() {
    let d = tempfile::tempdir().unwrap();
    let (host, _) = fake_host(1);
    let mut store = testkit::open_store(d.path(), &host_id());
    sync_inventory(&mut store, &host, t0()).unwrap();
    let k = host.metas()[0].key.clone();
    let mut s = Scheduler::new(ScheduleConfig::default(), 3);
    s.add_repo(&k, t0());

    // A G-skipped quiet success at 100 s, confirmed by the poll at 40 s.
    let ok = s
        .plan_success_at(&k, ChangeCause::Poll, 0, at(100.0), at(40.0))
        .unwrap();
    store.put_schedule(&ok).unwrap();
    s.commit(ok, ChangeCause::Poll, at(100.0));

    let failed = s.plan_failure(&k, "boom", at(200.0)).unwrap();
    assert_eq!(failed.confirmed_at, Some(at(40.0)), "in memory");
    store.put_schedule(&failed).unwrap();
    drop(store);

    let store = Store::open(&crate::store::default_path(d.path())).unwrap();
    let rows = store.schedule_rows().unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].last_poll_at, Some(at(100.0)));
    assert_eq!(
        rows[0].confirmed_at,
        Some(at(40.0)),
        "the failure row kept confirmed_at through the upsert"
    );
    let poll = store.ref_state().unwrap()[&k].poll.unwrap();
    assert_eq!(poll.last_poll_at, Some(at(100.0)));
    assert_eq!(
        poll.confirmed_at,
        Some(at(40.0)),
        "the ref_state read carries confirmed_at"
    );
}

// ---- end to end over the real reconciler ------------------------------------

fn fake_host(n: usize) -> (PlainGitHost, Vec<String>) {
    let urls: Vec<String> = (0..n)
        .map(|i| format!("https://git.example.test/r{i:04}.git"))
        .collect();
    let repos = urls
        .iter()
        .map(|u| PlainGitRepo {
            repo_id: format!("plain/{u}"),
            url: u.clone(),
            default_branch: None,
            visibility: Visibility::Private,
        })
        .collect();
    let host = PlainGitHost::new(
        host_id(),
        repos,
        crate::gitx::GitOptions::new("/nonexistent"),
    )
    .unwrap();
    (host, urls)
}

struct NullSinks;
impl crate::sink::RefChangeSink for NullSinks {
    fn deliver(&self, _b: &[crate::model::RefChange]) -> anyhow::Result<()> {
        Ok(())
    }
}
impl crate::sink::RepoEventSink for NullSinks {
    fn deliver(&self, _b: &[crate::model::RepoEvent]) -> anyhow::Result<()> {
        Ok(())
    }
}
impl crate::sink::AclSink for NullSinks {
    fn publish(&self, _d: &crate::sink::AclDelta) -> anyhow::Result<()> {
        Ok(())
    }
}

/// A push the test is waiting to see.
#[derive(Debug, Clone)]
struct Push {
    repo: RepoKey,
    r#ref: String,
    seq: u64,
    at: UnixMillis,
    hinted: bool,
}

/// Tracks pushes until a committed change shows them (a later push to the
/// same ref supersedes earlier ones) and checks each one's latency.
#[derive(Debug, Default)]
struct Watch {
    pending: BTreeMap<(RepoKey, String), Vec<Push>>,
    by_oid: BTreeMap<String, u64>,
    seen: usize,
    seen_hinted: usize,
    worst_poll: f64,
    worst_hint: f64,
}

impl Watch {
    fn push(&mut self, p: Push, oid: &str) {
        self.by_oid.insert(oid.to_string(), p.seq);
        self.pending
            .entry((p.repo.clone(), p.r#ref.clone()))
            .or_default()
            .push(p);
    }

    fn observe(
        &mut self,
        changes: &[crate::model::RefChange],
        now: UnixMillis,
        poll_bound: f64,
        hint_bound: f64,
    ) {
        for c in changes {
            let Some(new) = &c.new else { continue };
            let Some(&seq) = self.by_oid.get(new.oid.as_str()) else {
                continue;
            };
            let Some(list) = self.pending.get_mut(&(c.repo.clone(), c.r#ref.clone())) else {
                continue;
            };
            let (done, rest): (Vec<Push>, Vec<Push>) = list.drain(..).partition(|p| p.seq <= seq);
            *list = rest;
            for p in done {
                let lat = secs_between(p.at, now);
                assert!(
                    lat <= poll_bound,
                    "push {p:?} seen after {lat} s (> {poll_bound})"
                );
                if p.hinted {
                    assert!(lat <= hint_bound, "hinted push {p:?} seen after {lat} s");
                    self.worst_hint = self.worst_hint.max(lat);
                    self.seen_hinted += 1;
                } else {
                    self.worst_poll = self.worst_poll.max(lat);
                }
                self.seen += 1;
            }
        }
    }

    /// No push is older than the bound without having been seen.
    fn none_overdue(&self, now: UnixMillis, poll_bound: f64) {
        for list in self.pending.values() {
            for p in list {
                assert!(
                    secs_between(p.at, now) <= poll_bound,
                    "push {p:?} never seen"
                );
            }
        }
    }
}

/// P7 exit: with half of all hints dropped and every subscription reported
/// healthy (the ×4 stretch, the worst case), every push is seen within the
/// poll ceiling, and every delivered hint is served within debounce +
/// spacing + one tick. Hundreds of repos with mixed activity over two
/// simulated days, through the real reconciler, store and scheduler on a
/// fake clock (in-memory remotes; the real-git version is below).
#[test]
fn converges_with_half_the_hints_dropped_at_scale() {
    let d = tempfile::tempdir().unwrap();
    let n = 120;
    let (host, urls) = fake_host(n);
    let remotes = FakeRemotes::default();
    let mut oid_n = 0u64;
    let mut next_oid = || {
        oid_n += 1;
        testkit::oid(oid_n)
    };
    for u in &urls {
        remotes.set(u, "refs/heads/main", next_oid());
    }
    let mut store = testkit::open_store(d.path(), &host_id());
    sync_inventory(&mut store, &host, t0()).unwrap();
    let adv = FakeAdvertiser(&remotes);
    let fetcher = FakeFetcher {
        remotes: &remotes,
        root: d.path().join("mirrors"),
    };
    let stats = run_convergence(
        &host,
        &mut store,
        &adv,
        &fetcher,
        &urls,
        48.0 * H,
        30.0,
        11,
        &mut |url, r| {
            let o = next_oid();
            remotes.set(url, r, o.clone());
            o
        },
    );
    eprintln!("{stats:?}");
    assert!(stats.pushes > 500, "{stats:?}");
    // Adaptive: far fewer reconciles than polling everything at the floor.
    let floor_polls = n as f64 * 48.0 * H / 45.0;
    assert!((stats.reconciles as f64) < floor_polls / 10.0, "{stats:?}");
}

/// The same convergence bound over real `file://` bare remotes and the
/// hardened fetcher, a few repos over twelve simulated hours.
#[test]
fn converges_with_half_the_hints_dropped_real_git() {
    use crate::testgit::{Remote, opts};
    let d = tempfile::tempdir().unwrap();
    let git = opts(&d.path().join("tmp"));
    let remotes: Vec<Remote> = (0..3)
        .map(|i| Remote::init(&d.path().join(format!("r{i}.git"))))
        .collect();
    for r in &remotes {
        r.advance("refs/heads/main");
    }
    let urls: Vec<String> = remotes.iter().map(Remote::url).collect();
    let host = PlainGitHost::new(
        host_id(),
        urls.iter()
            .map(|u| PlainGitRepo {
                repo_id: format!("plain/{}", u.rsplit('/').next().unwrap()),
                url: u.clone(),
                default_branch: None,
                visibility: Visibility::Private,
            })
            .collect(),
        git.clone(),
    )
    .unwrap();
    let mut store = testkit::open_store(&d.path().join("state"), &host_id());
    sync_inventory(&mut store, &host, t0()).unwrap();
    let adv = GitAdvertiser {
        opts: git.clone(),
        caps: AdvertCaps::default(),
    };
    let mut fcfg = FetcherConfig::new(d.path().join("mirrors"), git);
    fcfg.poll_interval = Duration::from_millis(5);
    let fetcher = HardenedFetcher::new(fcfg);
    let by_url: BTreeMap<String, &Remote> = urls.iter().cloned().zip(remotes.iter()).collect();
    let stats = run_convergence(
        &host,
        &mut store,
        &adv,
        &fetcher,
        &urls,
        12.0 * H,
        60.0,
        5,
        &mut |url, r| Oid::new(by_url[url].advance(r)).unwrap(),
    );
    eprintln!("{stats:?}");
    assert!(stats.pushes >= 10, "{stats:?}");
    for (u, r) in &by_url {
        let tips: BTreeMap<String, String> = store
            .ref_tips(&key(u))
            .unwrap()
            .into_iter()
            .map(|(n, t)| (n, t.oid.as_str().to_string()))
            .collect();
        assert_eq!(tips, r.refs(), "{u} converged");
    }
}

#[derive(Debug, Default)]
struct Stats {
    pushes: usize,
    hints_sent: usize,
    hints_dropped: usize,
    reconciles: usize,
    worst_poll_s: f64,
    worst_hint_s: f64,
}

/// Drive a [`SyncLoop`] on a fake clock: random pushes per repo (hot, warm
/// and cold rates), each announced by a hint with probability ½, then
/// check every push's latency. Ends with pushes stopped and one full
/// ceiling of ticks, after which the store must equal the remotes.
#[allow(clippy::too_many_arguments)]
fn run_convergence(
    host: &PlainGitHost,
    store: &mut Store,
    adv: &dyn Advertiser,
    fetcher: &dyn RefFetcher,
    urls: &[String],
    duration_s: f64,
    tick_s: f64,
    seed: u64,
    push: &mut dyn FnMut(&str, &str) -> Oid,
) -> Stats {
    let cfg = ScheduleConfig::default();
    let poll_bound = cfg.max_interval.as_secs_f64() + tick_s;
    let hint_bound = cfg.hint_debounce.as_secs_f64() + cfg.hint_spacing.as_secs_f64() + tick_s;
    let policy = testkit::default_policy();
    let ident = testkit::identity(&host_id());
    let mut lp = SyncLoop {
        reconciler: Reconciler {
            host,
            identity: &ident,
            policy: &policy,
            advertiser: adv,
            fetcher,
            cred: GitCred::none(),
            cfg: ReconcileConfig::default(),
            hook: None,
            pr_sources: None,
            location: None,
        },
        scheduler: Scheduler::new(cfg, seed),
        budget: testkit::budget(BUCKET),
    };
    let clock = FakeClock::at(t0());
    lp.load(store, clock.now()).unwrap();
    let keys: Vec<RepoKey> = urls.iter().map(|u| key(u)).collect();
    for k in &keys {
        lp.scheduler.set_hooks_healthy(k, true);
    }
    let sinks = NullSinks;
    let sinks = Sinks {
        refs: &sinks,
        repos: &sinks,
        acl: &sinks,
    };
    let mut rng = rand_chacha::ChaCha8Rng::seed_from_u64(seed);
    // Pushes per hour: 10 % hot, 30 % warm, the rest cold.
    let rates: Vec<f64> = (0..urls.len())
        .map(|i| match i % 10 {
            0 => 4.0,
            1..=3 => 0.25,
            _ => 1.0 / 48.0,
        })
        .collect();
    let mut watch = Watch::default();
    let mut stats = Stats::default();
    let mut seq = 0;
    let end = at(duration_s);
    let drain_end = UnixMillis(end.0 + (poll_bound * 1000.0) as i64);
    let mut next_rebalance = clock.now();
    loop {
        let now = clock.now();
        if now.0 > drain_end.0 {
            break;
        }
        if now.0 <= end.0 {
            for (i, u) in urls.iter().enumerate() {
                if rng.random::<f64>() >= rates[i] * tick_s / H {
                    continue;
                }
                let r = format!(
                    "refs/heads/{}",
                    ["main", "b0", "b1"][rng.random_range(0..3)]
                );
                let o = push(u, &r);
                seq += 1;
                let hinted = rng.random::<bool>();
                stats.pushes += 1;
                if hinted {
                    stats.hints_sent += 1;
                    assert!(lp.scheduler.hint(&keys[i], now));
                } else {
                    stats.hints_dropped += 1;
                }
                watch.push(
                    Push {
                        repo: keys[i].clone(),
                        r#ref: r,
                        seq,
                        at: now,
                        hinted,
                    },
                    o.as_str(),
                );
            }
        }
        // Rebalancing re-plans rows from their last poll, which would mask
        // a broken ceiling in `plan_success`; so it runs only once a day.
        if now.0 >= next_rebalance.0 {
            lp.scheduler.rebalance(
                &BTreeMap::from([(Tier::Hot, 1e6), (Tier::WarmCold, 1e6)]),
                1.0,
            );
            assert!(lp.scheduler.over_budget().is_empty());
            next_rebalance = UnixMillis(now.0 + 24 * 3_600_000);
        }
        let report = lp.tick(store, &sinks, now, usize::MAX).unwrap();
        assert!(report.failed.is_empty(), "{:?}", report.failed);
        assert!(report.deferred.is_empty());
        stats.reconciles += report.reconciled.len();
        watch.observe(&report.changes, now, poll_bound, hint_bound);
        watch.none_overdue(now, poll_bound);
        clock.advance(Duration::from_secs_f64(tick_s));
    }
    assert!(
        watch.pending.values().all(Vec::is_empty),
        "unseen pushes at the end"
    );
    assert_eq!(watch.seen, stats.pushes);
    assert_eq!(watch.seen_hinted, stats.hints_sent);
    let frac = stats.hints_dropped as f64 / stats.pushes.max(1) as f64;
    assert!((0.35..=0.65).contains(&frac), "dropped {frac}");
    assert_eq!(store.outbox_backlog().unwrap(), 0, "the dispatcher drained");
    stats.worst_poll_s = watch.worst_poll;
    stats.worst_hint_s = watch.worst_hint;
    stats
}

/// A repo the reconciler cannot serve (quarantined) must not sit at the
/// head of the due queue and starve live repos.
#[test]
fn quarantined_repo_does_not_starve_others() {
    let d = tempfile::tempdir().unwrap();
    let (host, urls) = fake_host(2);
    let remotes = FakeRemotes::default();
    remotes.set(&urls[0], "refs/heads/main", testkit::oid(1));
    remotes.set(&urls[1], "refs/heads/main", testkit::oid(2));
    remotes.over_cap.lock().unwrap().insert(urls[0].clone());
    let mut store = testkit::open_store(d.path(), &host_id());
    sync_inventory(&mut store, &host, t0()).unwrap();
    let adv = FakeAdvertiser(&remotes);
    let fetcher = FakeFetcher {
        remotes: &remotes,
        root: d.path().join("mirrors"),
    };
    let policy = testkit::default_policy();
    let ident = testkit::identity(&host_id());
    let mut lp = SyncLoop {
        reconciler: Reconciler {
            host: &host,
            identity: &ident,
            policy: &policy,
            advertiser: &adv,
            fetcher: &fetcher,
            cred: GitCred::none(),
            cfg: ReconcileConfig::default(),
            hook: None,
            pr_sources: None,
            location: None,
        },
        scheduler: Scheduler::new(ScheduleConfig::default(), 1),
        budget: testkit::budget(BUCKET),
    };
    lp.load(&store, t0()).unwrap();
    let sinks = NullSinks;
    let sinks = Sinks {
        refs: &sinks,
        repos: &sinks,
        acl: &sinks,
    };
    let r1 = lp.tick(&mut store, &sinks, t0(), 1).unwrap();
    assert_eq!(r1.quarantined, vec![key(&urls[0])]);
    let r2 = lp.tick(&mut store, &sinks, at(30.0), 1).unwrap();
    assert_eq!(r2.reconciled.len(), 1);
    assert_eq!(r2.changes.len(), 1);
    // A push to the live repo is served at its next poll.
    remotes.set(&urls[1], "refs/heads/main", testkit::oid(3));
    let mut seen = false;
    let mut now = at(60.0);
    while now.0 <= at(9.0 * H).0 {
        let r = lp.tick(&mut store, &sinks, now, 1).unwrap();
        assert!(r.skipped.is_empty() && r.quarantined.is_empty(), "{r:?}");
        if r.changes
            .iter()
            .any(|c| c.new.as_ref().unwrap().oid == testkit::oid(3))
        {
            seen = true;
            break;
        }
        now = UnixMillis(now.0 + 30_000);
    }
    assert!(seen);
    // The parked row is persisted.
    let parked = store
        .schedule_rows()
        .unwrap()
        .into_iter()
        .find(|r| r.repo == key(&urls[0]))
        .unwrap();
    assert_eq!(secs_between(t0(), parked.next_due), 8.0 * H);
}

/// D37 (third leak review): a skipped repo is parked at the ceiling, but
/// its persisted `interval_s` (what the serve role's overdue deadline
/// reads) stays the interval it was polled at, so a skip never makes the
/// frozen content read as current for longer.
#[test]
fn a_skip_parks_without_extending_the_persisted_interval() {
    let d = tempfile::tempdir().unwrap();
    let (host, urls) = fake_host(1);
    let remotes = FakeRemotes::default();
    remotes.set(&urls[0], "refs/heads/main", testkit::oid(1));
    let mut store = testkit::open_store(d.path(), &host_id());
    sync_inventory(&mut store, &host, t0()).unwrap();
    let adv = FakeAdvertiser(&remotes);
    let fetcher = FakeFetcher {
        remotes: &remotes,
        root: d.path().join("mirrors"),
    };
    let policy = testkit::default_policy();
    let ident = testkit::identity(&host_id());
    let mut lp = SyncLoop {
        reconciler: Reconciler {
            host: &host,
            identity: &ident,
            policy: &policy,
            advertiser: &adv,
            fetcher: &fetcher,
            cred: GitCred::none(),
            cfg: ReconcileConfig::default(),
            hook: None,
            pr_sources: None,
            location: None,
        },
        scheduler: Scheduler::new(ScheduleConfig::default(), 1),
        budget: testkit::budget(BUCKET),
    };
    lp.load(&store, t0()).unwrap();
    let sinks = NullSinks;
    let sinks = Sinks {
        refs: &sinks,
        repos: &sinks,
        acl: &sinks,
    };
    let row = |store: &Store| {
        store
            .schedule_rows()
            .unwrap()
            .into_iter()
            .find(|r| r.repo == key(&urls[0]))
            .unwrap()
    };
    let r1 = lp.tick(&mut store, &sinks, t0(), 1).unwrap();
    assert_eq!(r1.reconciled.len(), 1);
    let polled = row(&store);
    assert!(polled.interval_s < 8.0 * H, "{}", polled.interval_s);

    store
        .set_repo_state(&key(&urls[0]), RepoState::Suspended, "test", at(10.0))
        .unwrap();
    let mut now = at(30.0);
    let r = loop {
        let r = lp.tick(&mut store, &sinks, now, 1).unwrap();
        if !r.skipped.is_empty() {
            break r;
        }
        assert!(now.0 < at(9.0 * H).0, "never skipped");
        now = UnixMillis(now.0 + 30_000);
    };
    assert_eq!(r.skipped, vec![key(&urls[0])]);
    let parked = row(&store);
    assert_eq!(secs_between(now, parked.next_due), 8.0 * H, "parked");
    assert_eq!(
        parked.interval_s, polled.interval_s,
        "the deadline is not extended"
    );
    assert_eq!(parked.last_poll_at, polled.last_poll_at);
}

/// Two hosts in one store: a host's loop loads, schedules and reconciles
/// only its own repos, and never rewrites another host's schedule rows or
/// sends its git traffic (and credential) to another host's URLs.
#[test]
fn a_host_loop_never_touches_another_hosts_repos() {
    let d = tempfile::tempdir().unwrap();
    let (host_a, urls_a) = fake_host(2);
    let hb = HostId::new("other").unwrap();
    let urls_b: Vec<String> = (0..2)
        .map(|i| format!("https://other.example.test/b{i}.git"))
        .collect();
    let host_b = PlainGitHost::new(
        hb.clone(),
        urls_b
            .iter()
            .map(|u| PlainGitRepo {
                repo_id: format!("plain/{u}"),
                url: u.clone(),
                default_branch: None,
                visibility: Visibility::Private,
            })
            .collect(),
        crate::gitx::GitOptions::new("/nonexistent"),
    )
    .unwrap();
    let remotes = FakeRemotes::default();
    for (i, u) in urls_a.iter().chain(&urls_b).enumerate() {
        remotes.set(u, "refs/heads/main", testkit::oid(i as u64 + 1));
    }
    let mut store = testkit::open_store(d.path(), &host_id());
    store
        .upsert_host(
            &crate::store::HostRecord {
                id: hb.clone(),
                base_url: String::new(),
                caps: crate::caps::HostCaps::defaults(crate::caps::HostKind::PlainGit),
                guard_mode: crate::guard::GuardMode::FailClosed,
            },
            t0(),
        )
        .unwrap();
    sync_inventory(&mut store, &host_a, t0()).unwrap();
    sync_inventory(&mut store, &host_b, t0()).unwrap();
    let adv = FakeAdvertiser(&remotes);
    let fetcher = FakeFetcher {
        remotes: &remotes,
        root: d.path().join("mirrors"),
    };
    let policy = testkit::default_policy();
    let sinks = NullSinks;
    let sinks = Sinks {
        refs: &sinks,
        repos: &sinks,
        acl: &sinks,
    };
    let ident_a = testkit::identity(&host_id());
    let ident_b = testkit::identity(&hb);
    fn rec<'a>(
        host: &'a PlainGitHost,
        identity: &'a crate::host::Identity,
        policy: &'a crate::policy::PolicySet,
        advertiser: &'a dyn Advertiser,
        fetcher: &'a dyn RefFetcher,
    ) -> Reconciler<'a> {
        Reconciler {
            host,
            identity,
            policy,
            advertiser,
            fetcher,
            cred: GitCred::none(),
            cfg: ReconcileConfig::default(),
            hook: None,
            pr_sources: None,
            location: None,
        }
    }
    let reconciler = |host, ident| rec(host, ident, &policy, &adv, &fetcher);
    // A polls once, so it has persisted rows.
    let mut la = SyncLoop {
        reconciler: reconciler(&host_a, &ident_a),
        scheduler: Scheduler::new(ScheduleConfig::default(), 1),
        budget: testkit::budget(BUCKET),
    };
    la.load(&store, t0()).unwrap();
    let ra = la.tick(&mut store, &sinks, t0(), usize::MAX).unwrap();
    assert_eq!(ra.reconciled.len(), 2);
    let rows_a = store.schedule_rows_for_host(&host_id()).unwrap();
    assert_eq!(rows_a.len(), 2);
    let adv_a: BTreeMap<String, u64> = remotes.advertised.lock().unwrap().clone();

    // B's loop, long after A's rows fell due.
    let mut lb = SyncLoop {
        reconciler: reconciler(&host_b, &ident_b),
        scheduler: Scheduler::new(ScheduleConfig::default(), 2),
        budget: testkit::budget(BUCKET),
    };
    lb.load(&store, t0()).unwrap();
    assert!(lb.scheduler.rows().all(|r| r.repo.host == hb));
    let later = at(10.0 * H);
    let rb = lb.tick(&mut store, &sinks, later, usize::MAX).unwrap();
    assert_eq!(rb.reconciled.len(), 2, "{rb:?}");
    assert!(rb.reconciled.iter().all(|(k, _)| k.host == hb));
    assert!(rb.failed.is_empty(), "{rb:?}");
    assert_eq!(
        store.schedule_rows_for_host(&host_id()).unwrap(),
        rows_a,
        "A's rows untouched"
    );
    let adv_now = remotes.advertised.lock().unwrap().clone();
    for u in &urls_a {
        assert_eq!(
            adv_now.get(u),
            adv_a.get(u),
            "A's URL {u} not contacted by B"
        );
    }

    // Asked directly, B's reconciler refuses an A repo before touching
    // anything (no mirror, no store write).
    let ka = key(&urls_a[0]);
    let before = store.repo(&ka).unwrap();
    let mut budget = testkit::budget(BUCKET);
    let err = reconciler(&host_b, &ident_b)
        .reconcile(
            &mut store,
            &mut budget,
            &ka,
            ChangeCause::Poll,
            Tier::WarmCold,
            later,
            &mut |_| None,
        )
        .unwrap_err();
    assert!(
        matches!(err, crate::reconcile::ReconcileError::WrongHost { .. }),
        "{err}"
    );
    assert_eq!(store.repo(&ka).unwrap(), before);
    // And a stray A key in B's scheduler is dropped, not planned.
    lb.scheduler.add_repo(&ka, later);
    let rb2 = lb.tick(&mut store, &sinks, later, usize::MAX).unwrap();
    assert_eq!(rb2.failed.len(), 1);
    assert!(lb.scheduler.row(&ka).is_none());
    assert_eq!(store.schedule_rows_for_host(&host_id()).unwrap(), rows_a);
}

/// An advertiser that answers HTTP 429 while `throttled` is set.
struct ThrottlingAdvertiser<'a> {
    inner: FakeAdvertiser<'a>,
    throttled: std::sync::atomic::AtomicBool,
    calls: std::sync::atomic::AtomicUsize,
}

impl Advertiser for ThrottlingAdvertiser<'_> {
    fn advertise(
        &self,
        remote: &crate::host::GitRemote,
        cred: &GitCred,
        known: &std::sync::Arc<std::collections::BTreeSet<String>>,
    ) -> Result<crate::advertise::Advertisement, crate::error::HostError> {
        use std::sync::atomic::Ordering::SeqCst;
        self.calls.fetch_add(1, SeqCst);
        if self.throttled.load(SeqCst) {
            return Err(crate::error::HostError::Throttled {
                retry_after: None,
                bucket: crate::error::BucketId("git".into()),
            });
        }
        self.inner.advertise(remote, cred, known)
    }
}

/// A 429 blocks the operation's buckets: the rest of the tier defers in
/// the budget without contacting the host, nothing retries at once, and
/// the tier resumes after the delay (design §7.1).
#[test]
fn a_throttled_host_defers_the_whole_tier() {
    use std::sync::atomic::Ordering::SeqCst;
    let d = tempfile::tempdir().unwrap();
    let (host, urls) = fake_host(3);
    let remotes = FakeRemotes::default();
    for (i, u) in urls.iter().enumerate() {
        remotes.set(u, "refs/heads/main", testkit::oid(i as u64 + 1));
    }
    let mut store = testkit::open_store(d.path(), &host_id());
    sync_inventory(&mut store, &host, t0()).unwrap();
    let adv = ThrottlingAdvertiser {
        inner: FakeAdvertiser(&remotes),
        throttled: true.into(),
        calls: 0.into(),
    };
    let fetcher = FakeFetcher {
        remotes: &remotes,
        root: d.path().join("mirrors"),
    };
    let policy = testkit::default_policy();
    let ident = testkit::identity(&host_id());
    let mut lp = SyncLoop {
        reconciler: Reconciler {
            host: &host,
            identity: &ident,
            policy: &policy,
            advertiser: &adv,
            fetcher: &fetcher,
            cred: GitCred::none(),
            cfg: ReconcileConfig::default(),
            hook: None,
            pr_sources: None,
            location: None,
        },
        scheduler: Scheduler::new(ScheduleConfig::default(), 1),
        budget: testkit::budget(BUCKET),
    };
    lp.load(&store, t0()).unwrap();
    let sinks = NullSinks;
    let sinks = Sinks {
        refs: &sinks,
        repos: &sinks,
        acl: &sinks,
    };
    let r = lp.tick(&mut store, &sinks, t0(), usize::MAX).unwrap();
    assert_eq!(r.deferred.len(), 3, "{r:?}");
    assert_eq!(
        adv.calls.load(SeqCst),
        1,
        "one request, no retry, no others"
    );
    for row in lp.scheduler.rows() {
        assert!(secs_between(t0(), row.next_due) >= 60.0, "{row:?}");
    }
    // Inside the delay nothing is due and the host is not contacted.
    adv.throttled.store(false, SeqCst);
    let r = lp.tick(&mut store, &sinks, at(30.0), usize::MAX).unwrap();
    assert!(r.reconciled.is_empty() && r.deferred.is_empty(), "{r:?}");
    assert_eq!(adv.calls.load(SeqCst), 1);
    let r = lp.tick(&mut store, &sinks, at(61.0), usize::MAX).unwrap();
    assert_eq!(r.reconciled.len(), 3, "{r:?}");
}

/// The finding's shape: one slot per tick, a busy hooked repo hinted every
/// spacing window, and an unhooked repo pushed without a hint. The poll
/// still runs within the poll bound.
#[test]
fn hints_cannot_starve_polls() {
    let d = tempfile::tempdir().unwrap();
    let (host, urls) = fake_host(2);
    let remotes = FakeRemotes::default();
    remotes.set(&urls[0], "refs/heads/main", testkit::oid(1));
    remotes.set(&urls[1], "refs/heads/main", testkit::oid(2));
    let mut store = testkit::open_store(d.path(), &host_id());
    sync_inventory(&mut store, &host, t0()).unwrap();
    let adv = FakeAdvertiser(&remotes);
    let fetcher = FakeFetcher {
        remotes: &remotes,
        root: d.path().join("mirrors"),
    };
    let policy = testkit::default_policy();
    let ident = testkit::identity(&host_id());
    let mut lp = SyncLoop {
        reconciler: Reconciler {
            host: &host,
            identity: &ident,
            policy: &policy,
            advertiser: &adv,
            fetcher: &fetcher,
            cred: GitCred::none(),
            cfg: ReconcileConfig::default(),
            hook: None,
            pr_sources: None,
            location: None,
        },
        scheduler: Scheduler::new(ScheduleConfig::default(), 1),
        budget: testkit::budget(BUCKET),
    };
    lp.load(&store, t0()).unwrap();
    let sinks = NullSinks;
    let sinks = Sinks {
        refs: &sinks,
        repos: &sinks,
        acl: &sinks,
    };
    // Bootstrap both.
    let mut now = t0();
    for _ in 0..4 {
        lp.tick(&mut store, &sinks, now, 1).unwrap();
        now = UnixMillis(now.0 + 1_000);
    }
    let (busy, quiet) = (key(&urls[0]), key(&urls[1]));
    let push_at = now;
    remotes.set(&urls[1], "refs/heads/main", testkit::oid(99));
    let mut n = 3u64;
    let bound = ScheduleConfig::default().max_interval.as_secs_f64() + 60.0;
    let mut seen = None;
    while secs_between(push_at, now) <= bound {
        // The busy repo is pushed and hinted between ticks, so a ready
        // hint is waiting at every tick.
        n += 1;
        remotes.set(&urls[0], "refs/heads/main", testkit::oid(n));
        lp.scheduler.hint(&busy, UnixMillis(now.0 - 5_000));
        let r = lp.tick(&mut store, &sinks, now, 1).unwrap();
        if r.reconciled.iter().any(|(k, _)| k == &quiet) {
            seen = Some(now);
            break;
        }
        now = UnixMillis(now.0 + 10_000);
    }
    let seen = seen.expect("the unhooked repo's poll was starved");
    assert!(secs_between(push_at, seen) <= bound);
    assert_eq!(
        store.ref_tips(&quiet).unwrap()["refs/heads/main"].oid,
        testkit::oid(99)
    );
}

/// R55: the sync role's tick over an outbox holding more rows of a newer
/// release than one dispatch batch (512): every tick succeeds, reports the
/// held rows, delivers the known rows behind them, and leaves the held
/// rows pending; the role keeps reconciling.
#[test]
fn the_tick_keeps_running_past_rows_of_a_newer_release() {
    let d = tempfile::tempdir().unwrap();
    let (host, urls) = fake_host(1);
    let remotes = FakeRemotes::default();
    remotes.set(&urls[0], "refs/heads/main", testkit::oid(1));
    let mut store = testkit::open_store(d.path(), &host_id());
    sync_inventory(&mut store, &host, t0()).unwrap();
    let adv = FakeAdvertiser(&remotes);
    let fetcher = FakeFetcher {
        remotes: &remotes,
        root: d.path().join("mirrors"),
    };
    let policy = testkit::default_policy();
    let ident = testkit::identity(&host_id());
    let mut lp = SyncLoop {
        reconciler: Reconciler {
            host: &host,
            identity: &ident,
            policy: &policy,
            advertiser: &adv,
            fetcher: &fetcher,
            cred: GitCred::none(),
            cfg: ReconcileConfig::default(),
            hook: None,
            pr_sources: None,
            location: None,
        },
        scheduler: Scheduler::new(ScheduleConfig::default(), 1),
        budget: testkit::budget(BUCKET),
    };
    lp.load(&store, t0()).unwrap();
    let sinks = NullSinks;
    let sinks = Sinks {
        refs: &sinks,
        repos: &sinks,
        acl: &sinks,
    };
    let r0 = lp.tick(&mut store, &sinks, t0(), 1).unwrap();
    assert_eq!(r0.changes.len(), 1);
    assert!(r0.held_outbox.is_empty());
    assert_eq!(store.outbox_backlog().unwrap(), 0);

    // 600 repo events of a kind this build does not know, as a newer
    // release writes them (raw SQL on a second connection).
    const HELD: u64 = 600;
    let raw = rusqlite::Connection::open(crate::store::default_path(d.path())).unwrap();
    let k = serde_json::to_string(&key(&urls[0])).unwrap();
    let mut first = None;
    for i in 0..HELD {
        let id = *blake3::hash(format!("r55/tick/{i}").as_bytes()).as_bytes();
        raw.execute(
            "INSERT INTO outbox (kind, event_id, payload_json, created_at) VALUES ('repo', ?1, ?2, 1)",
            rusqlite::params![id.to_vec(), format!(r#"{{"kind":"unquarantined","repo":{k}}}"#)],
        )
        .unwrap();
        first.get_or_insert(raw.last_insert_rowid() as u64);
    }
    let snapshot = |raw: &rusqlite::Connection| -> Vec<(i64, String, String, Option<i64>)> {
        let mut st = raw
            .prepare("SELECT seq, kind, payload_json, delivered_at FROM outbox WHERE payload_json LIKE '%unquarantined%' ORDER BY seq")
            .unwrap();
        st.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))
            .unwrap()
            .map(Result::unwrap)
            .collect()
    };
    let before = snapshot(&raw);
    assert_eq!(before.len() as u64, HELD);

    // A push behind them; tick until it is reconciled.
    remotes.set(&urls[0], "refs/heads/main", testkit::oid(2));
    let mut now = at(30.0);
    let mut seen = false;
    while now.0 <= at(9.0 * H).0 {
        let r = lp.tick(&mut store, &sinks, now, 1).unwrap();
        assert_eq!(
            r.held_outbox,
            vec![crate::store::HeldRows {
                label: "repo/unquarantined".into(),
                reason: crate::store::HeldReason::NewerPayload,
                first_seq: first.unwrap(),
                count: HELD,
            }],
            "every tick reports the held rows"
        );
        if !r.changes.is_empty() {
            assert!(r.delivered >= 1, "the new ref row is delivered past them");
            seen = true;
            break;
        }
        now = UnixMillis(now.0 + 30_000);
    }
    assert!(seen, "the role kept reconciling");
    assert_eq!(
        store.outbox_backlog().unwrap(),
        HELD,
        "only the held rows wait"
    );
    let r = lp
        .tick(&mut store, &sinks, UnixMillis(now.0 + 1), 1)
        .unwrap();
    assert_eq!(r.delivered, 0);
    assert_eq!(r.held_outbox.len(), 1);
    assert_eq!(snapshot(&raw), before, "the held rows are untouched");
}

/// Local D79 calibration. Each sample spans two actual SQLite commits
/// driven by the production scheduler on a virtual clock.
#[test]
#[ignore = "manual local reconcile cadence measurement"]
fn measure_committed_reconcile_intervals() {
    let virtual_ticks = (0..=42 * 24 * 3600)
        .step_by(30)
        .map(|seconds| seconds * 1000);
    measure_intervals("virtual default", ScheduleConfig::default(), virtual_ticks);
}

/// Real elapsed time with an explicitly compressed poll schedule.
#[test]
#[ignore = "manual local reconcile cadence measurement"]
fn measure_wall_clock_committed_intervals() {
    let cfg = ScheduleConfig {
        min_interval: Duration::from_secs(1),
        max_interval: Duration::from_secs(2),
        ..ScheduleConfig::default()
    };
    let start = std::time::Instant::now();
    let wall_ticks = std::iter::from_fn(move || {
        std::thread::sleep(Duration::from_millis(100));
        let elapsed = start.elapsed().as_millis() as u64;
        (elapsed <= 12_000).then_some(elapsed)
    });
    measure_intervals("wall clock compressed", cfg, wall_ticks);
}

fn measure_intervals(label: &str, cfg: ScheduleConfig, ticks_ms: impl Iterator<Item = u64>) {
    let d = tempfile::tempdir().unwrap();
    let (host, urls) = fake_host(2);
    let remotes = FakeRemotes::default();
    remotes.set(&urls[0], "refs/heads/main", testkit::oid(1));
    remotes.set(&urls[1], "refs/heads/main", testkit::oid(2));
    let mut store = testkit::open_store(d.path(), &host_id());
    sync_inventory(&mut store, &host, t0()).unwrap();
    let adv = FakeAdvertiser(&remotes);
    let fetcher = FakeFetcher {
        remotes: &remotes,
        root: d.path().join("mirrors"),
    };
    let policy = testkit::default_policy();
    let ident = testkit::identity(&host_id());
    let mut lp = SyncLoop {
        reconciler: Reconciler {
            host: &host,
            identity: &ident,
            policy: &policy,
            advertiser: &adv,
            fetcher: &fetcher,
            cred: GitCred::none(),
            cfg: ReconcileConfig::default(),
            hook: None,
            pr_sources: None,
            location: None,
        },
        scheduler: Scheduler::new(cfg, 1),
        budget: testkit::budget(BUCKET),
    };
    lp.load(&store, t0()).unwrap();
    let sinks = NullSinks;
    let sinks = Sinks {
        refs: &sinks,
        repos: &sinks,
        acl: &sinks,
    };
    let active = key(&urls[0]);
    let quiet = key(&urls[1]);
    lp.scheduler.set_hooks_healthy(&quiet, true);
    lp.scheduler.hint(&quiet, t0());
    let mut max_tick_slack_ms = 0;
    let mut previous = BTreeMap::new();
    let mut gaps = BTreeMap::new();
    for elapsed in ticks_ms {
        let now = UnixMillis(t0().0 + elapsed as i64);
        let due: BTreeMap<_, _> = lp
            .scheduler
            .rows()
            .filter(|row| row.next_due.0 <= now.0)
            .map(|row| (row.repo.clone(), row.next_due))
            .collect();
        if due.is_empty() {
            continue;
        }
        if due.contains_key(&active) {
            remotes.set(&urls[0], "refs/heads/main", testkit::oid(elapsed + 3));
        }
        let report = lp.tick(&mut store, &sinks, now, 64).unwrap();
        assert!(
            report.failed.is_empty() && report.deferred.is_empty(),
            "{report:?}"
        );
        if report.reconciled.is_empty() {
            continue;
        }
        let rows = store.schedule_rows_for_host(&host_id()).unwrap();
        for (repo, _) in report.reconciled {
            if let Some(planned) = due.get(&repo) {
                max_tick_slack_ms = max_tick_slack_ms.max(now.0 - planned.0);
            }
            let row = rows.iter().find(|row| row.repo == repo).unwrap();
            let committed = row.last_poll_at.unwrap();
            assert_eq!(committed, now);
            if let Some(last) = previous.insert(repo.clone(), committed) {
                gaps.entry(repo)
                    .or_insert_with(Vec::new)
                    .push(committed.since(last).as_millis());
            }
        }
    }
    eprintln!("{label} max poll tick slack: {max_tick_slack_ms} ms");
    for (activity, repo) in [("active", active), ("quiet", quiet)] {
        let samples = gaps.get_mut(&repo).unwrap();
        samples.sort_unstable();
        eprintln!(
            "{label} {activity} committed intervals (ms): n={} min={} median={} max={}",
            samples.len(),
            samples[0],
            samples[samples.len() / 2],
            samples.last().unwrap()
        );
    }
}
