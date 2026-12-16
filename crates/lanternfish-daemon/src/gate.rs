//! The budget gate (R112): every metered REST call of a host's sync loop
//! is charged to the loop's budget before it is sent.
//!
//! One contract for every caller, so a reservation or a hold applies to
//! all of them (R115 N4 needs every perms-bucket call behind one gate):
//! - **Before a call:** charge its cost on its tier. A throttled bucket
//!   stops at once (the host asked us to back off). A full bucket is
//!   waited for in short slices that honour the stop flag, up to the
//!   gate's allowance; past it, the caller stops.
//! - **After a call:** the adapter's throttle signals and learned limits
//!   are absorbed at once, so the next charge sees a 429. Calls the charge
//!   did not cover (an adapter that sends more than one request for one
//!   operation) are recorded as spent ([`Budget::record`]), so metered
//!   usage equals what was sent.
//!
//! Bitbucket Cloud's permission round (`bbc.rs` `Pacer`) and its
//! inventory listing charge through this gate, each call before it is
//! sent (R115 (a)); the listing's true-up is only a correction.

use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use lanternfish_scm::cost::{Budget, Cost, Tier};
use lanternfish_scm::hosts::bbcloud::BbcHost;
use lanternfish_scm::model::UnixMillis;

/// One wait slice: the stop flag is checked at least this often.
pub const SLICE: Duration = Duration::from_millis(100);
/// The longest single wait for room.
pub const WAIT_STEP_MAX: Duration = Duration::from_secs(60);

/// Why the gate refused a call.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GateStop {
    /// The bucket is paused after a 429.
    Throttled,
    /// The low tiers are held after a 429 (§21.7, review M2): no throttle
    /// is running, but the bucket's metered use is still at half or more,
    /// within one window of the last 429.
    Held,
    /// No room within the gate's waiting allowance.
    Budget,
    /// The daemon is stopping.
    Shutdown,
    /// The budget refused the cost as malformed (a bug; logged).
    Refused(String),
}

impl GateStop {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Throttled => "throttled",
            Self::Held => "held",
            Self::Budget => "budget",
            Self::Shutdown => "shutdown",
            Self::Refused(_) => "refused",
        }
    }
}

/// The budget's clock: unix seconds.
pub fn now_s() -> f64 {
    UnixMillis::now().0 as f64 / 1000.0
}

/// Bitbucket Cloud's throttle signals and learned limits, into `budget`.
/// The adapter always names its own backoff for a 429 (R112, A9); the
/// fallback is its first step.
pub fn absorb_bbc(host: &BbcHost, budget: &mut Budget) {
    lanternfish_scm::hosts::bbcloud::apply_limit_signals(budget, &host.drain_limit_signals());
    use lanternfish_scm::host::CodeHost;
    for (b, d) in host.drain_throttle() {
        budget.throttle(
            &b,
            d.unwrap_or(lanternfish_scm::hosts::bbcloud::BACKOFF_START),
            now_s(),
        );
    }
}

/// A gate with its own waiting allowance (one round's, or one listing's).
#[derive(Debug)]
pub struct BudgetGate<'a> {
    stop: &'a AtomicBool,
    waited: Duration,
    wait_max: Duration,
}

impl<'a> BudgetGate<'a> {
    pub fn new(stop: &'a AtomicBool, wait_max: Duration) -> Self {
        Self {
            stop,
            waited: Duration::ZERO,
            wait_max,
        }
    }

    /// Charge `cost` on `tier` before a call; `absorb` drains the
    /// adapter's signals into the budget first, so a 429 an earlier call
    /// got is seen here.
    pub fn charge(
        &mut self,
        budget: &mut Budget,
        tier: Tier,
        cost: &Cost,
        absorb: &mut dyn FnMut(&mut Budget),
    ) -> Result<(), GateStop> {
        loop {
            if self.stop.load(Ordering::SeqCst) {
                return Err(GateStop::Shutdown);
            }
            absorb(budget);
            // Never more than a bucket holds (a small learned limit must
            // not refuse the charge as malformed).
            let cost = Cost(
                cost.0
                    .iter()
                    .map(|(b, a)| (b.clone(), a.min(budget.limit(b).unwrap_or(*a))))
                    .collect(),
            );
            match budget.try_charge(tier, &cost, now_s()) {
                Ok(Ok(())) => return Ok(()),
                Ok(Err(d)) if d.throttled => return Err(GateStop::Throttled),
                Ok(Err(d)) if d.held => return Err(GateStop::Held),
                Ok(Err(d)) => {
                    // Review L3: room further off than the allowance left
                    // defers at once, without sleeping first.
                    let until = d
                        .retry_at
                        .map(|t| Duration::from_secs_f64((t - now_s()).max(0.0)))
                        .unwrap_or(WAIT_STEP_MAX);
                    if self.waited + until > self.wait_max {
                        return Err(GateStop::Budget);
                    }
                    let wait = until.clamp(Duration::from_millis(10), WAIT_STEP_MAX);
                    if self.waited + wait > self.wait_max {
                        return Err(GateStop::Budget);
                    }
                    let mut left = wait;
                    while !left.is_zero() {
                        if self.stop.load(Ordering::SeqCst) {
                            return Err(GateStop::Shutdown);
                        }
                        let step = left.min(SLICE);
                        std::thread::sleep(step);
                        self.waited += step;
                        left -= step;
                    }
                }
                Err(e) => return Err(GateStop::Refused(e.to_string())),
            }
        }
    }

    /// After a call charged `charged` times on `bucket`'s cost: record the
    /// calls the adapter sent beyond that (`sent`), so metered use equals
    /// what was sent.
    pub fn true_up(budget: &mut Budget, tier: Tier, cost: &Cost, charged: u64, sent: u64) {
        let extra = sent.saturating_sub(charged);
        if extra > 0 {
            let c = Cost(
                cost.0
                    .iter()
                    .map(|(b, a)| (b.clone(), a * extra as f64))
                    .collect(),
            );
            budget.record(tier, &c, now_s());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use lanternfish_scm::cost::{Bucket, BucketKind, LimitSource, TierShares};
    use lanternfish_scm::error::BucketId;

    fn window(limit: f64) -> Budget {
        Budget::new(
            vec![Bucket {
                id: BucketId("w".into()),
                kind: BucketKind::Window {
                    limit,
                    window: Duration::from_secs(3600),
                },
                source: LimitSource::Configured,
            }],
            TierShares::default(),
            0.0,
        )
        .unwrap()
    }

    /// R112 review L3: room an hour away is past the gate's allowance, so
    /// the gate defers at once instead of sleeping a step first.
    #[test]
    fn room_an_hour_away_defers_at_once() {
        let mut b = window(10.0);
        assert!(
            b.try_charge(Tier::Hot, &Cost::one("w", 10.0), now_s())
                .unwrap()
                .is_ok()
        );
        let stop = AtomicBool::new(false);
        let mut gate = BudgetGate::new(&stop, Duration::from_secs(60));
        let t = std::time::Instant::now();
        let r = gate.charge(&mut b, Tier::Meta, &Cost::one("w", 1.0), &mut |_| {});
        assert_eq!(r, Err(GateStop::Budget));
        assert!(
            t.elapsed() < Duration::from_secs(5),
            "slept {:?} first",
            t.elapsed()
        );
    }

    /// R112 review M2: a held bucket stops the gate with its own reason.
    #[test]
    fn a_held_bucket_stops_the_gate_as_held() {
        let mut b = window(100.0).with_throttle_hold();
        let now = now_s();
        assert!(
            b.try_charge(Tier::Hot, &Cost::one("w", 60.0), now - 10.0)
                .unwrap()
                .is_ok()
        );
        b.throttle(&BucketId("w".into()), Duration::from_secs(1), now - 10.0);
        let stop = AtomicBool::new(false);
        let mut gate = BudgetGate::new(&stop, Duration::from_secs(60));
        let r = gate.charge(&mut b, Tier::WarmCold, &Cost::one("w", 1.0), &mut |_| {});
        assert_eq!(r, Err(GateStop::Held));
    }
}
