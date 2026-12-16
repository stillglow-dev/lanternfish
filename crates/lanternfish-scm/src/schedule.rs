//! The adaptive poll scheduler (design §7). Pure logic over a [`Clock`].
//!
//! Each repo has an activity estimate `λ` (ref changes per hour, an
//! exponentially decaying event rate with a 7-day half-life) and polls at
//!
//! ```text
//! base(λ)  = clamp(45 s, 8 h, k / sqrt(λ + ε))
//! interval = clamp(45 s, 8 h, base(λ) · hook_factor · budget_scale(tier) · jitter)
//! ```
//!
//! `hook_factor` is 4 only while every subscription covering the repo is
//! healthy **and** the repo's hooks announced every change the last polls
//! saw; one unannounced change resets it to 1. The 8 h ceiling holds after
//! jitter, so every change is seen within 8 h whatever happens to hooks
//! (the P7 convergence bound), unless the host is over budget, which
//! [`Scheduler::over_budget`] reports.
//!
//! Hints mark a repo with a debounce and a per-repo minimum spacing, so a
//! hook storm costs at most one reconcile per repo per spacing window.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::atomic::{AtomicI64, Ordering};
use std::time::Duration;

use crate::cost::Tier;
use crate::model::{ChangeCause, RepoKey, UnixMillis};
use crate::store::ScheduleRow;

/// A source of time.
pub trait Clock: Send + Sync {
    fn now(&self) -> UnixMillis;
}

/// Wall-clock time.
#[derive(Debug, Clone, Copy, Default)]
pub struct SystemClock;

impl Clock for SystemClock {
    fn now(&self) -> UnixMillis {
        UnixMillis::now()
    }
}

/// A clock tests move by hand.
#[derive(Debug, Default)]
pub struct FakeClock(AtomicI64);

impl FakeClock {
    pub fn at(t: UnixMillis) -> Self {
        Self(AtomicI64::new(t.0))
    }
    pub fn advance(&self, d: Duration) {
        self.0.fetch_add(
            i64::try_from(d.as_millis()).unwrap_or(i64::MAX),
            Ordering::SeqCst,
        );
    }
}

impl Clock for FakeClock {
    fn now(&self) -> UnixMillis {
        UnixMillis(self.0.load(Ordering::SeqCst))
    }
}

/// Scheduler constants (design §7; `[T]` values are tunable).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ScheduleConfig {
    pub min_interval: Duration,
    pub max_interval: Duration,
    /// `k` in seconds·hour^-½.
    pub k: f64,
    /// `ε` in changes per hour.
    pub eps: f64,
    pub half_life: Duration,
    pub hook_factor: f64,
    /// Relative jitter (0.1 → ×0.9..1.1).
    pub jitter: f64,
    pub hint_debounce: Duration,
    pub hint_spacing: Duration,
    /// Repos with `λ` at or above this poll in the hot tier.
    pub hot_lambda: f64,
}

impl Default for ScheduleConfig {
    fn default() -> Self {
        Self {
            min_interval: Duration::from_secs(45),
            max_interval: Duration::from_secs(8 * 3600),
            k: 300.0,
            eps: 0.001,
            half_life: Duration::from_secs(7 * 24 * 3600),
            hook_factor: 4.0,
            jitter: 0.1,
            hint_debounce: Duration::from_secs(2),
            hint_spacing: Duration::from_secs(10),
            hot_lambda: 1.0,
        }
    }
}

impl ScheduleConfig {
    fn clamp(&self, s: f64) -> f64 {
        s.clamp(
            self.min_interval.as_secs_f64(),
            self.max_interval.as_secs_f64(),
        )
    }

    /// `base(λ)` in seconds.
    pub fn base_interval(&self, lambda: f64) -> f64 {
        self.clamp(self.k / (lambda.max(0.0) + self.eps).sqrt())
    }

    /// `λ` after `dt` with `n` new changes at the end of it.
    pub fn observe(&self, lambda: f64, dt: Duration, n: usize) -> f64 {
        let h = self.half_life.as_secs_f64() / 3600.0;
        let decay = (-(dt.as_secs_f64() / 3600.0) / h * std::f64::consts::LN_2).exp();
        lambda.max(0.0) * decay + n as f64 * std::f64::consts::LN_2 / h
    }
}

/// One due reconcile.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Due {
    pub repo: RepoKey,
    pub cause: ChangeCause,
    pub tier: Tier,
}

#[derive(Debug, Clone)]
struct Scheduled {
    row: ScheduleRow,
    /// Only a fresh successful poll establishes a deadline the scheduler
    /// can rescale. Retry and parking deadlines belong to their planners.
    can_rebalance: bool,
}

/// The scheduler.
#[derive(Debug, Clone)]
pub struct Scheduler {
    pub cfg: ScheduleConfig,
    rows: BTreeMap<RepoKey, Scheduled>,
    /// Repos whose covering subscriptions are all healthy (design §9).
    healthy_hooks: BTreeSet<RepoKey>,
    last_hint_run: BTreeMap<RepoKey, UnixMillis>,
    scale: BTreeMap<Tier, f64>,
    over: BTreeSet<Tier>,
    rng: u64,
}

fn ms(d: f64) -> i64 {
    (d * 1000.0).round() as i64
}

impl Scheduler {
    pub fn new(cfg: ScheduleConfig, seed: u64) -> Self {
        Self {
            cfg,
            rows: BTreeMap::new(),
            healthy_hooks: BTreeSet::new(),
            last_hint_run: BTreeMap::new(),
            scale: BTreeMap::new(),
            over: BTreeSet::new(),
            rng: seed | 1,
        }
    }

    /// Resume from persisted rows (design §7.3).
    pub fn load(&mut self, rows: impl IntoIterator<Item = ScheduleRow>) {
        for r in rows {
            // The stored row has no field identifying who set its deadline.
            // Honour it until the next successfully recorded poll.
            self.rows.insert(
                r.repo.clone(),
                Scheduled {
                    row: r,
                    can_rebalance: false,
                },
            );
        }
    }

    pub fn row(&self, key: &RepoKey) -> Option<&ScheduleRow> {
        self.rows.get(key).map(|s| &s.row)
    }

    pub fn rows(&self) -> impl Iterator<Item = &ScheduleRow> {
        self.rows.values().map(|s| &s.row)
    }

    /// Track a repo; a new one is due at once (bootstrap).
    pub fn add_repo(&mut self, key: &RepoKey, now: UnixMillis) {
        self.rows.entry(key.clone()).or_insert_with(|| Scheduled {
            can_rebalance: false,
            row: ScheduleRow {
                repo: key.clone(),
                tier: Tier::Bootstrap,
                next_due: now,
                interval_s: 0.0,
                lambda: 0.0,
                last_poll_at: None,
                last_change_at: None,
                hinted_at: None,
                consecutive_failures: 0,
                last_error: None,
                hook_trusted: false,
                confirmed_at: None,
            },
        });
    }

    /// Stop tracking a repo (its row stays in the store).
    pub fn forget(&mut self, key: &RepoKey) {
        self.rows.remove(key);
        self.healthy_hooks.remove(key);
        self.last_hint_run.remove(key);
    }

    pub fn set_hooks_healthy(&mut self, key: &RepoKey, healthy: bool) {
        if healthy {
            self.healthy_hooks.insert(key.clone());
        } else {
            self.healthy_hooks.remove(key);
        }
    }

    /// A hint for a repo. Duplicates coalesce into the pending one.
    /// Returns false for an unknown repo (forged hints do nothing).
    pub fn hint(&mut self, key: &RepoKey, now: UnixMillis) -> bool {
        match self.rows.get_mut(key).map(|s| &mut s.row) {
            Some(r) => {
                if r.hinted_at.is_none() {
                    r.hinted_at = Some(now);
                }
                true
            }
            None => false,
        }
    }

    fn hint_ready_at(&self, r: &ScheduleRow) -> Option<UnixMillis> {
        let h = r.hinted_at?;
        let deb = h.saturating_add(self.cfg.hint_debounce);
        let spaced = self
            .last_hint_run
            .get(&r.repo)
            .map_or(UnixMillis(i64::MIN), |t| {
                t.saturating_add(self.cfg.hint_spacing)
            });
        Some(if deb.0 > spaced.0 { deb } else { spaced })
    }

    fn poll_tier(&self, r: &ScheduleRow) -> Tier {
        if r.last_poll_at.is_none() {
            Tier::Bootstrap
        } else if r.lambda >= self.cfg.hot_lambda {
            Tier::Hot
        } else {
            Tier::WarmCold
        }
    }

    /// Reconciles due at `now`: ready hints first, then polls, oldest due
    /// first (so the oldest-polled repos are served first under pressure).
    pub fn due(&self, now: UnixMillis) -> Vec<Due> {
        let mut hints = Vec::new();
        let mut polls = Vec::new();
        for r in self.rows() {
            if self.hint_ready_at(r).is_some_and(|t| t.0 <= now.0) {
                hints.push((r.hinted_at, r.repo.clone()));
            } else if r.next_due.0 <= now.0 {
                polls.push((r.next_due, r.repo.clone(), self.poll_tier(r)));
            }
        }
        hints.sort();
        polls.sort();
        hints
            .into_iter()
            .map(|(_, repo)| Due {
                repo,
                cause: ChangeCause::Hint,
                tier: Tier::Hint,
            })
            .chain(polls.into_iter().map(|(_, repo, tier)| Due {
                repo,
                cause: if tier == Tier::Bootstrap {
                    ChangeCause::Bootstrap
                } else {
                    ChangeCause::Poll
                },
                tier,
            }))
            .collect()
    }

    /// At most `max` of the reconciles due at `now`. While everything due
    /// fits, this is [`Scheduler::due`] (ready hints first). When it does
    /// not, hints and polls are served in the order they became ready
    /// (a hint's debounced, spaced ready time against a poll's `next_due`),
    /// so an overdue poll ages past fresh hints: a steady stream of hints
    /// for busy repos cannot starve the polls that are the only way
    /// unhooked repos (and dropped hooks) are ever seen.
    pub fn due_bounded(&self, now: UnixMillis, max: usize) -> Vec<Due> {
        let all = self.due(now);
        if all.len() <= max {
            return all;
        }
        let ready = |d: &Due| -> UnixMillis {
            let r = &self.rows[&d.repo].row;
            if d.cause == ChangeCause::Hint {
                self.hint_ready_at(r).unwrap_or(r.next_due)
            } else {
                r.next_due
            }
        };
        let mut keyed: Vec<(UnixMillis, usize, Due)> = all
            .into_iter()
            .enumerate()
            .map(|(i, d)| (ready(&d), i, d))
            .collect();
        // Ties keep `due()` order (hints first).
        keyed.sort_by_key(|k| (k.0, k.1));
        keyed.into_iter().take(max).map(|(_, _, d)| d).collect()
    }

    fn jitter(&mut self) -> f64 {
        // xorshift64*: deterministic per seed, no dependency.
        self.rng ^= self.rng >> 12;
        self.rng ^= self.rng << 25;
        self.rng ^= self.rng >> 27;
        let u = (self.rng.wrapping_mul(0x2545_F491_4F6C_DD1D) >> 11) as f64 / (1u64 << 53) as f64;
        1.0 + self.cfg.jitter * (2.0 * u - 1.0)
    }

    /// The interval before budget scaling and jitter.
    pub fn unscaled_interval(&self, r: &ScheduleRow) -> f64 {
        let factor = if r.hook_trusted && self.healthy_hooks.contains(&r.repo) {
            self.cfg.hook_factor
        } else {
            1.0
        };
        self.cfg.clamp(self.cfg.base_interval(r.lambda) * factor)
    }

    /// The row to commit after a successful reconcile of `key` that started
    /// at `now`, moved `changes` refs, and confirmed its location in the
    /// same attempt. Pass it to the store with the tips;
    /// [`Scheduler::commit`] adopts it afterwards.
    pub fn plan_success(
        &mut self,
        key: &RepoKey,
        cause: ChangeCause,
        changes: usize,
        now: UnixMillis,
    ) -> Option<ScheduleRow> {
        self.plan_success_at(key, cause, changes, now, now)
    }

    /// [`Scheduler::plan_success`] for a reconcile whose last
    /// advertisement taken while the location was confirmed is
    /// `confirmed_at` (R83 §3.5): `now` after a check, or an older listing
    /// confirmation's poll on a quiet poll that skipped the check. The
    /// recorded time never moves back. `last_poll_at` stays the poll's
    /// start: the rate estimate and rebalancing read it.
    pub fn plan_success_at(
        &mut self,
        key: &RepoKey,
        _cause: ChangeCause,
        changes: usize,
        now: UnixMillis,
        confirmed_at: UnixMillis,
    ) -> Option<ScheduleRow> {
        let mut r = self.row(key)?.clone();
        r.confirmed_at = Some(match r.confirmed_at {
            Some(c) if c > confirmed_at => c,
            _ => confirmed_at,
        });
        let dt = r.last_poll_at.map_or(Duration::ZERO, |lp| now.since(lp));
        r.lambda = self.cfg.observe(r.lambda, dt, changes);
        let hinted = r.hinted_at.is_some_and(|h| h.0 <= now.0);
        if changes > 0 {
            r.last_change_at = Some(now);
            // A change a hook announced keeps (or earns) trust; one the
            // poll found unannounced resets it (design §7.1, §9).
            r.hook_trusted = hinted;
        }
        if hinted {
            r.hinted_at = None;
        }
        r.last_poll_at = Some(now);
        r.consecutive_failures = 0;
        r.last_error = None;
        r.tier = self.poll_tier(&r);
        let scale = self.scale.get(&r.tier).copied().unwrap_or(1.0);
        let iv = self.cfg.clamp(self.unscaled_interval(&r) * scale);
        let j = self.jitter();
        r.interval_s = iv;
        r.next_due = UnixMillis(now.0.saturating_add(ms(self.cfg.clamp(iv * j))));
        Some(r)
    }

    /// Adopt a committed row. `cause` is the reconcile's cause.
    pub fn commit(&mut self, row: ScheduleRow, cause: ChangeCause, now: UnixMillis) {
        if cause == ChangeCause::Hint {
            self.last_hint_run.insert(row.repo.clone(), now);
        }
        // Only plan_success records a new poll time. A deferral or skip
        // retains the previous last_poll_at, even when committed at the
        // same clock tick as the poll. Keep an ambiguous deadline intact.
        let can_rebalance = row.last_poll_at == Some(now)
            && self
                .row(&row.repo)
                .is_none_or(|prior| prior.last_poll_at != row.last_poll_at);
        self.rows
            .insert(row.repo.clone(), Scheduled { row, can_rebalance });
    }

    /// A failed reconcile: exponential backoff from the floor, capped at
    /// the ceiling. The pending hint is dropped (polls still converge).
    pub fn plan_failure(
        &mut self,
        key: &RepoKey,
        err: &str,
        now: UnixMillis,
    ) -> Option<ScheduleRow> {
        let mut r = self.row(key)?.clone();
        r.consecutive_failures = r.consecutive_failures.saturating_add(1);
        r.last_error = Some(err.chars().take(500).collect());
        r.hinted_at = None;
        let back = self.cfg.min_interval.as_secs_f64()
            * 2f64.powi(r.consecutive_failures.saturating_sub(1).min(30) as i32);
        r.next_due = UnixMillis(now.0.saturating_add(ms(self.cfg.clamp(back))));
        Some(r)
    }

    /// The repo is not reconcilable now (quarantined, suspended, gone):
    /// check again at the ceiling. A pending hint is dropped.
    pub fn plan_idle(&mut self, key: &RepoKey, now: UnixMillis) -> Option<ScheduleRow> {
        let mut r = self.row(key)?.clone();
        r.hinted_at = None;
        r.interval_s = self.cfg.max_interval.as_secs_f64();
        r.next_due = UnixMillis(now.0.saturating_add(ms(r.interval_s)));
        Some(r)
    }

    /// The host made the repo unsyncable for now (a skip): check again at
    /// the ceiling, but keep `interval_s`, the interval the repo was polled
    /// at before. The serve role's overdue deadline reads `interval_s`; a
    /// skip must never extend it (D37, third leak review: parking it at
    /// the ceiling let a skipped repo read as current for ~9 h).
    pub fn plan_parked(&mut self, key: &RepoKey, now: UnixMillis) -> Option<ScheduleRow> {
        let mut r = self.row(key)?.clone();
        r.hinted_at = None;
        r.next_due = UnixMillis(
            now.0
                .saturating_add(ms(self.cfg.max_interval.as_secs_f64())),
        );
        Some(r)
    }

    /// The budget refused: retry at `retry_at` (seconds), hint kept.
    pub fn plan_deferred(
        &mut self,
        key: &RepoKey,
        retry_at: Option<f64>,
        now: UnixMillis,
    ) -> Option<ScheduleRow> {
        let mut r = self.row(key)?.clone();
        let at = retry_at.map_or(now.0 + 1000, |s| ms(s).max(now.0 + 1000));
        r.next_due = UnixMillis(at);
        if let Some(h) = r.hinted_at {
            // Keep the hint, but not ahead of the retry time.
            r.hinted_at = Some(UnixMillis(
                h.0.max(at - ms(self.cfg.hint_debounce.as_secs_f64())),
            ));
        }
        Some(r)
    }

    /// Water-filling (design §7.1): for each tier, the smallest uniform
    /// scale ≥ 1 of the unscaled intervals whose summed poll demand
    /// (`cost_per_poll` units each) fits `capacity_per_hour`. A tier that
    /// does not fit even with every repo at the ceiling is over budget.
    pub fn rebalance(&mut self, capacity_per_hour: &BTreeMap<Tier, f64>, cost_per_poll: f64) {
        let mut by_tier: BTreeMap<Tier, Vec<f64>> = BTreeMap::new();
        for r in self.rows() {
            by_tier
                .entry(self.poll_tier(r))
                .or_default()
                .push(self.unscaled_interval(r));
        }
        self.scale.clear();
        self.over.clear();
        let max_s = self.cfg.max_interval.as_secs_f64();
        for (tier, ivs) in by_tier {
            let Some(cap) = capacity_per_hour.get(&tier).copied() else {
                continue;
            };
            let demand = |s: f64| -> f64 {
                ivs.iter()
                    .map(|iv| cost_per_poll * 3600.0 / self.cfg.clamp(iv * s))
                    .sum()
            };
            if demand(1.0) <= cap {
                continue;
            }
            let min_iv = ivs.iter().copied().fold(f64::INFINITY, f64::min).max(1.0);
            let top = max_s / min_iv;
            if demand(top) > cap {
                self.scale.insert(tier, top);
                self.over.insert(tier);
                continue;
            }
            let (mut lo, mut hi) = (1.0, top);
            for _ in 0..60 {
                let mid = (lo + hi) / 2.0;
                if demand(mid) <= cap {
                    hi = mid;
                } else {
                    lo = mid;
                }
            }
            self.scale.insert(tier, hi);
        }
        // A changed scale changes the ordinary polling cadence. Leave
        // explicitly scheduled retries, holds and persisted due times alone.
        let keys: Vec<_> = self
            .rows
            .iter()
            .filter(|(_, s)| s.can_rebalance)
            .map(|(key, _)| key.clone())
            .collect();
        for k in keys {
            let r = &self.rows[&k].row;
            let (Some(lp), tier) = (r.last_poll_at, self.poll_tier(r)) else {
                continue;
            };
            if r.hinted_at.is_some() || r.consecutive_failures > 0 {
                continue;
            }
            let scale = self.scale.get(&tier).copied().unwrap_or(1.0);
            let iv = self.cfg.clamp(self.unscaled_interval(r) * scale);
            if r.interval_s == iv {
                continue;
            }
            let jitter = self.jitter();
            let wait = ms(self.cfg.clamp(iv * jitter));
            let r = &mut self.rows.get_mut(&k).expect("present").row;
            r.interval_s = iv;
            r.next_due = UnixMillis(lp.0.saturating_add(wait));
        }
    }

    pub fn scale(&self, tier: Tier) -> f64 {
        self.scale.get(&tier).copied().unwrap_or(1.0)
    }

    /// Tiers whose repos cannot all be polled within the ceiling.
    pub fn over_budget(&self) -> Vec<Tier> {
        self.over.iter().copied().collect()
    }
}

#[cfg(test)]
mod tests;
