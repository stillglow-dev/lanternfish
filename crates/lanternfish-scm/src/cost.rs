//! Per-(host, identity) cost and budget model (design §5). Pure logic.
//!
//! Budget units are incompatible across hosts, so a budget is a set of
//! named buckets and each operation has a cost vector over them. Every
//! request belongs to a [`Tier`] with a reserved share of each bucket.
//!
//! **Admission rule.** Each tier `s` reserves `R_s = floor(share_s · C)`
//! whole units of a bucket with effective capacity `C`. With current
//! availability `A` and per-tier usage `u_s` over the trailing accounting
//! period, `unused(s) = max(0, R_s − u_s)`. A charge of `c` by tier `t` is
//! admitted iff `c ≤ min(A, unused(t))` (the tier spends its own
//! reservation), or `c ≤ A − Σ unused(s)` over every *other* tier `s` that
//! is *active* (it asked for budget within `idle_after`).
//!
//! So a busy tier's reservation holds against everyone (a hint storm or a
//! bootstrap cannot starve an active hot path), and an idle tier's share is
//! lent to whoever asks (T-bootstrap gets "all unused"). A tier that wakes
//! up after its share was lent reclaims it as the bucket refills, within
//! one accounting period; that bounded wait is the price of lending and is
//! the only way a reservation can be short.
//!
//! Reservations are whole units, so on small buckets (Gerrit's 2 SSH
//! slots, BBDC's 4 `scm-refs` slots) fractional shares round to zero and
//! the bucket is first come, first served rather than deadlocked by
//! reservations no request can fit into. A lone tier is always admitted
//! when `A ≥ c` (tested on every bucket shape).
//!
//! Time is seconds on the caller's monotonic clock (`f64`), so tests run on
//! a fake clock.

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::time::Duration;

use serde::{Deserialize, Serialize};

pub use crate::error::BucketId;

/// Request tiers (design §5.2). Lower priority number = more important.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Tier {
    Hint,
    Hot,
    PermActive,
    Meta,
    WarmCold,
    PermSweep,
    Bootstrap,
}

impl Tier {
    pub const ALL: [Tier; 7] = [
        Self::Hint,
        Self::Hot,
        Self::PermActive,
        Self::Meta,
        Self::WarmCold,
        Self::PermSweep,
        Self::Bootstrap,
    ];

    pub fn priority(self) -> u8 {
        match self {
            Self::Hint => 1,
            Self::Hot | Self::PermActive => 2,
            Self::Meta => 3,
            Self::WarmCold => 4,
            Self::PermSweep => 5,
            Self::Bootstrap => 6,
        }
    }

    /// Default reserved share [T].
    pub fn default_share(self) -> f64 {
        match self {
            Self::Hint => 0.15,
            Self::Hot => 0.30,
            Self::PermActive => 0.20,
            Self::Meta => 0.10,
            Self::WarmCold => 0.10,
            Self::PermSweep => 0.10,
            Self::Bootstrap => 0.05,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Hint => "hint",
            Self::Hot => "hot",
            Self::PermActive => "perm_active",
            Self::Meta => "meta",
            Self::WarmCold => "warm_cold",
            Self::PermSweep => "perm_sweep",
            Self::Bootstrap => "bootstrap",
        }
    }
}

/// Reserved shares per tier; validated to sum to at most 1.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TierShares(BTreeMap<Tier, f64>);

impl Default for TierShares {
    fn default() -> Self {
        Self(
            Tier::ALL
                .into_iter()
                .map(|t| (t, t.default_share()))
                .collect(),
        )
    }
}

impl TierShares {
    pub fn new(shares: BTreeMap<Tier, f64>) -> Result<Self, CostError> {
        let mut sum = 0.0;
        for (t, s) in &shares {
            if !(s.is_finite() && *s >= 0.0) {
                return Err(CostError::BadShare(*t));
            }
            sum += s;
        }
        if sum > 1.0 + 1e-9 {
            return Err(CostError::SharesOverOne(sum));
        }
        Ok(Self(shares))
    }
    pub fn get(&self, t: Tier) -> f64 {
        self.0.get(&t).copied().unwrap_or(0.0)
    }
}

/// Bucket shapes (design §5.1).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum BucketKind {
    /// BBDC 60 / 5 s⁻¹ per node.
    TokenBucket { capacity: f64, refill_per_s: f64 },
    /// GitLab 2000 / 10 min; BBC per hour. Metered as a sliding window,
    /// which is never looser than the host's fixed window.
    Window { limit: f64, window: Duration },
    /// ADO 200 TSTU / 5 min.
    SlidingWindow { limit: f64, window: Duration },
    /// Gerrit `sshd.batchThreads`; BBDC scm-refs.
    Concurrency { slots: u32 },
}

/// Where a limit came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LimitSource {
    Documented,
    Configured,
    LearnedFromHeaders,
}

/// A bucket definition.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Bucket {
    pub id: BucketId,
    pub kind: BucketKind,
    pub source: LimitSource,
}

/// A cost vector over buckets.
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
pub struct Cost(pub Vec<(BucketId, f64)>);

impl Cost {
    pub fn one(bucket: &str, amount: f64) -> Self {
        Self(vec![(BucketId(bucket.to_string()), amount)])
    }
}

/// Budget errors.
#[derive(Debug, Clone, PartialEq, thiserror::Error)]
pub enum CostError {
    #[error("share for {0:?} is negative or not finite")]
    BadShare(Tier),
    #[error("tier shares sum to {0}, over 1")]
    SharesOverOne(f64),
    #[error("bucket {0} is not defined for this budget")]
    UnknownBucket(BucketId),
    #[error("bucket {0} has a non-positive or non-finite limit")]
    BadBucket(BucketId),
    #[error("cost {amount} on bucket {bucket} is negative, not finite, or over its capacity")]
    BadCost { bucket: BucketId, amount: f64 },
}

/// Why a charge was refused. Not an error: the scheduler waits.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Denied {
    pub bucket: BucketId,
    /// Earliest time a retry can succeed, when known.
    pub retry_at: Option<f64>,
    pub throttled: bool,
    /// R112 review M2: refused by the hold after a throttle (§21.7), not
    /// by a running throttle; `throttled` is false then. Absent in values
    /// from before the hold.
    #[serde(default)]
    pub held: bool,
}

#[derive(Debug, Clone)]
struct State {
    def: Bucket,
    /// Effective limit: never above the configured one (headers only lower).
    limit: f64,
    /// The configured limit (`limit` below it was learned).
    ceiling: f64,
    tokens: f64,
    last_refill: f64,
    /// (time, tier, amount) over the trailing accounting period.
    log: VecDeque<(f64, Tier, f64)>,
    in_flight: BTreeMap<Tier, u32>,
    blocked_until: f64,
    /// R112 (§21.7): a throttle was seen, and until this time `WarmCold`,
    /// `PermSweep` and `Bootstrap` wait until metered use is below half
    /// (budgets built [`Budget::with_throttle_hold`] only). One window
    /// after the last throttle at most (review M2): the hold never
    /// outlives the window the throttle was in. `NEG_INFINITY`: not held.
    held_until: f64,
}

impl State {
    fn new(def: Bucket, now: f64) -> Result<Self, CostError> {
        let limit = match &def.kind {
            BucketKind::TokenBucket {
                capacity,
                refill_per_s,
            } => {
                if !(refill_per_s.is_finite() && *refill_per_s > 0.0) {
                    return Err(CostError::BadBucket(def.id.clone()));
                }
                *capacity
            }
            BucketKind::Window { limit, window } | BucketKind::SlidingWindow { limit, window } => {
                if window.is_zero() {
                    return Err(CostError::BadBucket(def.id.clone()));
                }
                *limit
            }
            BucketKind::Concurrency { slots } => f64::from(*slots),
        };
        if !(limit.is_finite() && limit > 0.0) {
            return Err(CostError::BadBucket(def.id.clone()));
        }
        Ok(Self {
            def,
            limit,
            ceiling: limit,
            tokens: limit,
            last_refill: now,
            log: VecDeque::new(),
            in_flight: BTreeMap::new(),
            blocked_until: f64::NEG_INFINITY,
            held_until: f64::NEG_INFINITY,
        })
    }

    /// Accounting period: refill time for a token bucket, the window
    /// otherwise.
    fn period(&self) -> f64 {
        match &self.def.kind {
            BucketKind::TokenBucket { refill_per_s, .. } => self.limit / refill_per_s,
            BucketKind::Window { window, .. } | BucketKind::SlidingWindow { window, .. } => {
                window.as_secs_f64()
            }
            BucketKind::Concurrency { .. } => 0.0,
        }
    }

    fn advance(&mut self, now: f64) {
        if let BucketKind::TokenBucket { refill_per_s, .. } = self.def.kind
            && now > self.last_refill
        {
            self.tokens = (self.tokens + (now - self.last_refill) * refill_per_s).min(self.limit);
            self.last_refill = now;
        }
        let horizon = now - self.period();
        while self.log.front().is_some_and(|(t, _, _)| *t <= horizon) {
            self.log.pop_front();
        }
    }

    fn available(&self) -> f64 {
        match &self.def.kind {
            BucketKind::TokenBucket { .. } => self.tokens,
            BucketKind::Window { .. } | BucketKind::SlidingWindow { .. } => {
                self.limit - self.log.iter().map(|e| e.2).sum::<f64>()
            }
            BucketKind::Concurrency { .. } => {
                self.limit - f64::from(self.in_flight.values().sum::<u32>())
            }
        }
    }

    fn is_window(&self) -> bool {
        matches!(
            self.def.kind,
            BucketKind::Window { .. } | BucketKind::SlidingWindow { .. }
        )
    }

    /// Whether the hold binds at `now` (`None`: no hold). Ends it, and
    /// answers `Some(false)` once, when the block is over and use is below
    /// half, or one window after the last throttle.
    fn hold_at(&mut self, now: f64) -> Option<bool> {
        if self.held_until == f64::NEG_INFINITY {
            return None;
        }
        if now >= self.held_until || (self.blocked_until <= now && self.used() < 0.5 * self.limit) {
            self.held_until = f64::NEG_INFINITY;
            return Some(false);
        }
        Some(true)
    }

    /// Metered use over the trailing period, every tier.
    fn used(&self) -> f64 {
        self.log.iter().map(|e| e.2).sum()
    }

    /// When metered use falls below `below`, as the log ages out.
    fn below_at(&self, below: f64) -> f64 {
        let mut rem = self.used();
        for (t, _, a) in &self.log {
            if rem < below {
                break;
            }
            rem -= a;
            if rem < below {
                return t + self.period();
            }
        }
        f64::NEG_INFINITY
    }

    fn usage(&self, t: Tier) -> f64 {
        match &self.def.kind {
            BucketKind::Concurrency { .. } => {
                f64::from(self.in_flight.get(&t).copied().unwrap_or(0))
            }
            _ => self.log.iter().filter(|e| e.1 == t).map(|e| e.2).sum(),
        }
    }

    /// Earliest time `need` units are available, ignoring reservations of
    /// tiers that may go idle.
    fn eta(&self, now: f64, need: f64) -> Option<f64> {
        match &self.def.kind {
            BucketKind::TokenBucket { refill_per_s, .. } => {
                Some(now + (need - self.tokens).max(0.0) / refill_per_s)
            }
            BucketKind::Window { .. } | BucketKind::SlidingWindow { .. } => {
                let mut freed = self.available();
                for (t, _, a) in &self.log {
                    freed += a;
                    if freed >= need {
                        return Some(t + self.period());
                    }
                }
                None
            }
            BucketKind::Concurrency { .. } => None,
        }
    }
}

/// The longest a host can make the daemon wait **[T]** (review M2): every
/// adapter clamps `Retry-After` to it ([`parse_retry_after`]), and
/// [`Budget::throttle`] and [`Budget::apply_memo`] clamp again (to the
/// budget's own cap, which the daemon lowers to `max_staleness / 4`). A
/// hostile or broken `Retry-After` therefore cannot stop permission sync
/// for long, across restarts either.
pub const MAX_THROTTLE: Duration = Duration::from_secs(3600);

/// A `Retry-After` header value in seconds (an integer or a decimal; HTTP
/// dates are not used by these hosts), clamped to [`MAX_THROTTLE`].
pub fn parse_retry_after(v: &str) -> Option<Duration> {
    let s: f64 = v.trim().parse().ok()?;
    (s.is_finite() && s >= 0.0).then(|| Duration::from_secs_f64(s.min(MAX_THROTTLE.as_secs_f64())))
}

/// What a budget keeps across restarts for one bucket (F6,
/// perm-freshness): a throttle still running and a learned limit.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct BucketMemo {
    pub bucket: BucketId,
    /// Seconds (the budget's clock): charges are refused until then.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub blocked_until: Option<f64>,
    /// A limit learned from the host, below the configured one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub learned_limit: Option<f64>,
    /// R112 (audit A10): what a window bucket metered in its trailing
    /// window, as `(time, tier, amount)`, binned by minute and tier with
    /// the bin's latest time (the bin leaves the window last). A restart
    /// meters against it, so it never spends a second allowance inside the
    /// host's rolling window. Absent in memos from before R112.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub spent: Vec<(f64, Tier, f64)>,
    /// R112 review L4: when a hold after a throttle (§21.7) that is still
    /// running ends at the latest. A restart keeps it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub held_until: Option<f64>,
}

/// The budget for one (host, identity).
#[derive(Debug, Clone)]
pub struct Budget {
    shares: TierShares,
    buckets: BTreeMap<BucketId, State>,
    /// When each tier last asked each bucket for budget (R119 review H1:
    /// per bucket, so polls on one bucket keep no reserve on another).
    last_demand: BTreeMap<(BucketId, Tier), f64>,
    /// A tier is active on a bucket while it asked that bucket for budget
    /// within this many seconds.
    pub idle_after: f64,
    /// The longest throttle applied ([`MAX_THROTTLE`] unless lowered).
    max_throttle: Duration,
    /// Throttles that asked for at least `max_throttle` since the last
    /// [`Budget::take_clamped`].
    clamped: u64,
    /// When this budget began recording (its clock): usage before then is
    /// not in its log (R119: a demand is measured over a whole window).
    since: f64,
    /// R112: a throttle holds `WarmCold`, `PermSweep` and `Bootstrap`
    /// (§21.7).
    throttle_hold: bool,
    /// R112 review M2: holds started (`true`) and ended (`false`) since
    /// the last [`Budget::take_hold_changes`], for the operator log.
    hold_changes: Vec<(BucketId, bool)>,
    /// R112 review M1: every amount charged or recorded on a window or
    /// token bucket since the budget was built. Only grows; the sync loop
    /// saves the spent figures once it has moved far enough.
    charged: f64,
    /// R115 (d), §3.7 N4: room held on a bucket for one oversized read:
    /// (the amount held, the allowance left to every other charge this
    /// round). Another charge passes while it leaves the amount free, or
    /// while it fits the allowance, which it spends; the reserved read's
    /// own ([`Budget::reserved_read`]) is not bound. Others spending at
    /// most (1 − f) of each round's room, the free room settles at the
    /// amount within about one window, and the read fires.
    reservations: BTreeMap<BucketId, Held>,
    /// The reserved read is charging: the cap does not bind it.
    reserved_read: bool,
}

/// R115 (d): one reservation on a bucket.
#[derive(Debug, Clone, Copy)]
struct Held {
    /// The amount held (cᵢ).
    amount: f64,
    /// What every other charge may still spend this round below it.
    allow: f64,
    /// What the reserved read has charged (review M-1: it bypasses the
    /// other tiers' shares and the cap only within `amount`).
    spent: f64,
}

impl Held {
    /// The reserved read's `amount` is within what is held.
    fn covers(&self, amount: f64) -> bool {
        self.spent + amount <= self.amount + 1e-9
    }
}

impl Budget {
    pub fn new(buckets: Vec<Bucket>, shares: TierShares, now: f64) -> Result<Self, CostError> {
        let mut map = BTreeMap::new();
        for b in buckets {
            map.insert(b.id.clone(), State::new(b, now)?);
        }
        Ok(Self {
            shares,
            buckets: map,
            last_demand: BTreeMap::new(),
            idle_after: 60.0,
            max_throttle: MAX_THROTTLE,
            clamped: 0,
            since: now,
            throttle_hold: false,
            hold_changes: Vec::new(),
            charged: 0.0,
            reservations: BTreeMap::new(),
            reserved_read: false,
        })
    }

    /// R115 (d), §3.7 N4: hold `amount` of `bucket` for one oversized read,
    /// with `allowance` for every other charge on it, whatever its tier or
    /// caller, until the next call (`None`: release it). Never more than
    /// the bucket holds.
    pub fn set_reservation(&mut self, bucket: &BucketId, amount: Option<(f64, f64)>) {
        match amount {
            Some((a, allow)) if a.is_finite() && a > 0.0 => {
                let cap = self.buckets.get(bucket).map_or(a, |s| s.limit);
                self.reservations.insert(
                    bucket.clone(),
                    Held {
                        amount: a.min(cap),
                        allow: allow.max(0.0),
                        spent: 0.0,
                    },
                );
            }
            _ => {
                self.reservations.remove(bucket);
            }
        }
    }

    /// The room held on `bucket` (R115 (d)).
    pub fn reservation(&self, bucket: &BucketId) -> Option<f64> {
        self.reservations.get(bucket).map(|r| r.amount)
    }

    /// Charges from now on are the reserved read's own (`true`), which the
    /// reservation's cap does not bind, or not (`false`).
    pub fn reserved_read(&mut self, on: bool) {
        self.reserved_read = on;
    }

    /// R115 (d): the room `tier` could charge on `bucket` at `now`, without
    /// charging and without counting as demand (a probe): 0 while the
    /// bucket is throttled or held for `tier`, else what
    /// [`Budget::try_charge`] would grant, less any reservation that binds
    /// the caller.
    pub fn room(&mut self, bucket: &BucketId, tier: Tier, now: f64) -> f64 {
        let reserved_read = self.reserved_read;
        let reservation = self.reservations.get(bucket).copied();
        let shares = &self.shares;
        let last_demand = &self.last_demand;
        let idle_after = self.idle_after;
        let active: Vec<Tier> = Tier::ALL
            .into_iter()
            .filter(|s| {
                *s != tier
                    && last_demand
                        .get(&(bucket.clone(), *s))
                        .is_some_and(|d| now - d < idle_after)
            })
            .collect();
        let throttle_hold = self.throttle_hold;
        let Some(st) = self.buckets.get_mut(bucket) else {
            return 0.0;
        };
        st.advance(now);
        if st.blocked_until > now {
            return 0.0;
        }
        let holdable = matches!(tier, Tier::WarmCold | Tier::PermSweep | Tier::Bootstrap);
        if throttle_hold
            && holdable
            && st.held_until != f64::NEG_INFINITY
            && now < st.held_until
            && !(st.blocked_until <= now && st.used() < 0.5 * st.limit)
        {
            return 0.0;
        }
        let reserved = |s: Tier| (shares.get(s) * st.limit + 1e-9).floor();
        let protected: f64 = active
            .iter()
            .map(|s| (reserved(*s) - st.usage(*s)).max(0.0))
            .sum();
        let available = st.available();
        let own_unused = (reserved(tier) - st.usage(tier)).max(0.0);
        let mut room = own_unused.min(available).max(available - protected);
        match reservation {
            // R115 (d), N4 and review M-1: the reserved read is not held
            // to the other tiers' shares (the cap already binds them, so
            // the free room settles at the reserved amount, not above it,
            // else it never fires), but only within that amount.
            Some(h) if reserved_read => {
                room = room.max((h.amount - h.spent).min(available));
            }
            Some(h) => room = room.min((available - h.amount).max(h.allow)),
            None => {}
        }
        room.max(0.0)
    }

    /// Lower the longest throttle this budget applies (never above
    /// [`MAX_THROTTLE`]).
    pub fn with_max_throttle(mut self, d: Duration) -> Self {
        self.max_throttle = d.min(MAX_THROTTLE).max(Duration::from_secs(1));
        self
    }

    /// How many throttles were clamped since the last call (the daemon
    /// logs them).
    pub fn take_clamped(&mut self) -> u64 {
        std::mem::take(&mut self.clamped)
    }

    /// Holds started (`true`) or ended (`false`) since the last call, by
    /// bucket (R112 review M2).
    pub fn take_hold_changes(&mut self) -> Vec<(BucketId, bool)> {
        std::mem::take(&mut self.hold_changes)
    }

    /// Everything charged or recorded on a metered bucket since the
    /// budget was built (R112 review M1). Only grows.
    pub fn charged_total(&self) -> f64 {
        self.charged
    }

    fn active(&self, bucket: &BucketId, t: Tier, now: f64) -> bool {
        self.last_demand
            .get(&(bucket.clone(), t))
            .is_some_and(|d| now - d < self.idle_after)
    }

    /// Try to charge `cost` for `tier` at `now`. All-or-nothing across the
    /// cost vector. Concurrency buckets take slots until [`Budget::release`].
    pub fn try_charge(
        &mut self,
        tier: Tier,
        cost: &Cost,
        now: f64,
    ) -> Result<Result<(), Denied>, CostError> {
        for (id, _) in &cost.0 {
            self.last_demand.insert((id.clone(), tier), now);
        }
        for (id, amount) in &cost.0 {
            let st = self
                .buckets
                .get_mut(id)
                .ok_or_else(|| CostError::UnknownBucket(id.clone()))?;
            if !(amount.is_finite() && *amount >= 0.0 && *amount <= st.limit) {
                return Err(CostError::BadCost {
                    bucket: id.clone(),
                    amount: *amount,
                });
            }
            st.advance(now);
        }
        // Review M2: Bootstrap is below PermSweep, so it is held too.
        let holdable = matches!(tier, Tier::WarmCold | Tier::PermSweep | Tier::Bootstrap);
        let mut held = BTreeSet::new();
        for (id, _) in &cost.0 {
            let st = self.buckets.get_mut(id).expect("checked above");
            match st.hold_at(now) {
                Some(true) => {
                    held.insert(id.clone());
                }
                Some(false) => self.hold_changes.push((id.clone(), false)),
                None => {}
            }
        }
        for (id, amount) in &cost.0 {
            let st = &self.buckets[id];
            if st.blocked_until > now {
                return Ok(Err(Denied {
                    bucket: id.clone(),
                    retry_at: Some(st.blocked_until),
                    throttled: true,
                    held: false,
                }));
            }
            if holdable && held.contains(id) {
                // §21.7: the host throttled this bucket, so the low tiers
                // wait until metered use is below half, or one window
                // after the last throttle (review M2). Its own reason: no
                // throttle is running.
                return Ok(Err(Denied {
                    bucket: id.clone(),
                    retry_at: Some(st.below_at(0.5 * st.limit).min(st.held_until)),
                    throttled: false,
                    held: true,
                }));
            }
            let reserved = |s: Tier| (self.shares.get(s) * st.limit + 1e-9).floor();
            // R115 (d), N4 and review M-1: as in `room`, the reserved read
            // is not held to the other tiers' shares within its amount.
            let protected: f64 = if self.reserved_read
                && self.reservations.get(id).is_some_and(|h| h.covers(*amount))
            {
                0.0
            } else {
                Tier::ALL
                    .into_iter()
                    .filter(|s| *s != tier && self.active(id, *s, now))
                    .map(|s| (reserved(s) - st.usage(s)).max(0.0))
                    .sum()
            };
            let available = st.available();
            let own_unused = (reserved(tier) - st.usage(tier)).max(0.0);
            let within_own = *amount <= own_unused + 1e-9 && *amount <= available + 1e-9;
            if !within_own && *amount > available - protected + 1e-9 {
                return Ok(Err(Denied {
                    bucket: id.clone(),
                    retry_at: st.eta(now, amount + protected),
                    throttled: false,
                    held: false,
                }));
            }
            // R115 (d), N4: an open reservation binds every charge on the
            // bucket but the reserved read's own.
            if !self.reserved_read
                && !matches!(st.def.kind, BucketKind::Concurrency { .. })
                && let Some(h) = self.reservations.get(id)
                && *amount > available - h.amount + 1e-9
                && *amount > h.allow + 1e-9
            {
                return Ok(Err(Denied {
                    bucket: id.clone(),
                    retry_at: st.eta(now, amount + h.amount),
                    throttled: false,
                    held: false,
                }));
            }
        }
        for (id, amount) in &cost.0 {
            if let Some(h) = self.reservations.get_mut(id) {
                if self.reserved_read {
                    h.spent += amount;
                } else {
                    h.allow = (h.allow - amount).max(0.0);
                }
            }
            let st = self.buckets.get_mut(id).expect("checked above");
            match st.def.kind {
                BucketKind::TokenBucket { .. } => {
                    st.tokens -= amount;
                    st.log.push_back((now, tier, *amount));
                    self.charged += amount;
                }
                BucketKind::Window { .. } | BucketKind::SlidingWindow { .. } => {
                    st.log.push_back((now, tier, *amount));
                    self.charged += amount;
                }
                BucketKind::Concurrency { .. } => {
                    *st.in_flight.entry(tier).or_default() += amount.ceil() as u32
                }
            }
        }
        Ok(Ok(()))
    }

    fn is_concurrency(&self, id: &BucketId) -> bool {
        self.buckets
            .get(id)
            .is_some_and(|s| matches!(s.def.kind, BucketKind::Concurrency { .. }))
    }

    /// The parts of `cost` on concurrency buckets: slots are taken at each
    /// call and released after it, never reserved ahead (R83 §3.4).
    pub fn concurrency_part(&self, cost: &Cost) -> Cost {
        Cost(
            cost.0
                .iter()
                .filter(|(id, _)| self.is_concurrency(id))
                .cloned()
                .collect(),
        )
    }

    /// The metered parts of `costs`, summed per bucket: one all-or-nothing
    /// reservation for several requests ([`Budget::try_charge`] checks each
    /// entry on its own, so a bucket must appear once).
    pub fn metered_sum(&self, costs: &[Cost]) -> Cost {
        let mut m: BTreeMap<BucketId, f64> = BTreeMap::new();
        for c in costs {
            for (id, a) in &c.0 {
                if !self.is_concurrency(id) {
                    *m.entry(id.clone()).or_default() += a;
                }
            }
        }
        Cost(m.into_iter().collect())
    }

    /// Release concurrency slots taken by a finished request.
    pub fn release(&mut self, tier: Tier, cost: &Cost) {
        for (id, amount) in &cost.0 {
            if let Some(st) = self.buckets.get_mut(id)
                && matches!(st.def.kind, BucketKind::Concurrency { .. })
                && let Some(n) = st.in_flight.get_mut(&tier)
            {
                *n = n.saturating_sub(amount.ceil() as u32);
            }
        }
    }

    /// A throttle signal (429, or ADO's delayed 200): block the bucket.
    /// Clamped to the budget's longest throttle (review M2).
    pub fn throttle(&mut self, bucket: &BucketId, retry_after: Duration, now: f64) {
        if retry_after >= self.max_throttle {
            self.clamped += 1;
        }
        let d = retry_after.min(self.max_throttle);
        let hold = self.throttle_hold;
        if let Some(st) = self.buckets.get_mut(bucket) {
            st.blocked_until = st.blocked_until.max(now + d.as_secs_f64());
            if hold {
                // Review M2: held until one window after this throttle at
                // most (and never ending before the block does).
                if st.held_until == f64::NEG_INFINITY {
                    self.hold_changes.push((bucket.clone(), true));
                }
                st.held_until = st.held_until.max((now + st.period()).max(st.blocked_until));
            }
        }
    }

    /// A limit learned from response headers. Only ever lowers the
    /// effective limit below the configured ceiling (design §5.1).
    pub fn learn_limit(&mut self, bucket: &BucketId, limit: f64) {
        if let Some(st) = self.buckets.get_mut(bucket)
            && limit.is_finite()
            && limit > 0.0
            && limit < st.limit
        {
            st.limit = limit;
            st.tokens = st.tokens.min(limit);
        }
    }

    /// The throttles still running at `now` and the learned limits, for
    /// the store (F6). Empty when there is nothing to remember.
    pub fn memo(&self, now: f64) -> Vec<BucketMemo> {
        self.buckets
            .iter()
            .filter_map(|(id, st)| {
                let horizon = now - st.period();
                let mut bins: BTreeMap<(i64, Tier), (f64, f64)> = BTreeMap::new();
                if st.is_window() {
                    for (t, tier, a) in st.log.iter().filter(|e| e.0 > horizon) {
                        let e = bins.entry(((t / 60.0).floor() as i64, *tier)).or_default();
                        e.0 = e.0.max(*t);
                        e.1 += a;
                    }
                }
                let m = BucketMemo {
                    bucket: id.clone(),
                    blocked_until: (st.blocked_until > now).then_some(st.blocked_until),
                    learned_limit: (st.limit < st.ceiling).then_some(st.limit),
                    held_until: (st.held_until > now).then_some(st.held_until),
                    spent: bins
                        .into_iter()
                        .map(|((_, tier), (t, a))| (t, tier, a))
                        .collect(),
                };
                (m.blocked_until.is_some()
                    || m.learned_limit.is_some()
                    || m.held_until.is_some()
                    || !m.spent.is_empty())
                .then_some(m)
            })
            .collect()
    }

    /// Apply a stored memo at start (F6): a throttle still running blocks
    /// its bucket; a learned limit lowers it (never raises). Unknown
    /// buckets are ignored (the host's buckets changed).
    pub fn apply_memo(&mut self, memo: &[BucketMemo], learned: bool, now: f64) {
        for m in memo {
            if let Some(t) = m.blocked_until
                && t.is_finite()
                && t > now
                && let Some(st) = self.buckets.get_mut(&m.bucket)
            {
                // Clamped again: a memo can predate the cap (review M2).
                let t = t.min(now + self.max_throttle.as_secs_f64());
                st.blocked_until = st.blocked_until.max(t);
                if self.throttle_hold && m.held_until.is_none() {
                    // A memo from before `held_until`: held a window from
                    // now at most.
                    st.held_until = st.held_until.max(now + st.period());
                }
            }
            // Review L4: a hold still running is kept, though its block
            // is over; never longer than a window from now.
            if self.throttle_hold
                && let Some(t) = m.held_until
                && t.is_finite()
                && t > now
                && let Some(st) = self.buckets.get_mut(&m.bucket)
            {
                st.held_until = st.held_until.max(t.min(now + st.period()));
            }
            if learned && let Some(l) = m.learned_limit {
                self.learn_limit(&m.bucket, l);
            }
            // R112 (A10): what the window already spent, at its own time
            // (none later than now); older than the window ages out at
            // once. A restart never starts with a fresh allowance.
            if let Some(st) = self.buckets.get_mut(&m.bucket)
                && st.is_window()
            {
                let mut spent: Vec<(f64, Tier, f64)> = m
                    .spent
                    .iter()
                    .filter(|e| e.0.is_finite() && e.2.is_finite() && e.2 > 0.0)
                    .map(|&(t, tier, a)| (t.min(now), tier, a))
                    .collect();
                spent.sort_by(|a, b| a.0.total_cmp(&b.0));
                let mut log: Vec<_> = st.log.drain(..).chain(spent).collect();
                log.sort_by(|a, b| a.0.total_cmp(&b.0));
                st.log = log.into();
                st.advance(now);
            }
        }
    }

    /// R112: after a throttle, `WarmCold` and `PermSweep` charges on that
    /// bucket wait until its metered use falls below half (§21.7). For a
    /// host whose 429 names no reset (Bitbucket Cloud): the low tiers leave
    /// the recovering allowance to the rest.
    pub fn with_throttle_hold(mut self) -> Self {
        self.throttle_hold = true;
        self
    }

    /// R112 (audit A7): record `cost` as spent at `now` without asking:
    /// calls already sent that the charge before them did not cover.
    /// Concurrency buckets are not recorded (nothing is in flight).
    pub fn record(&mut self, tier: Tier, cost: &Cost, now: f64) {
        for (id, amount) in &cost.0 {
            if !(amount.is_finite() && *amount > 0.0) {
                continue;
            }
            if let Some(st) = self.buckets.get_mut(id) {
                st.advance(now);
                match st.def.kind {
                    BucketKind::TokenBucket { .. } => {
                        st.tokens -= amount;
                        st.log.push_back((now, tier, *amount));
                        self.charged += amount;
                    }
                    BucketKind::Window { .. } | BucketKind::SlidingWindow { .. } => {
                        st.log.push_back((now, tier, *amount));
                        self.charged += amount;
                    }
                    BucketKind::Concurrency { .. } => {}
                }
            }
        }
    }

    pub fn limit(&self, bucket: &BucketId) -> Option<f64> {
        self.buckets.get(bucket).map(|s| s.limit)
    }

    /// When this budget began recording (its clock).
    pub fn since(&self) -> f64 {
        self.since
    }

    /// The share of `bucket` reserved for `tier` (calls), as
    /// [`Budget::try_charge`] protects it while the tier is active.
    pub fn reserve(&self, bucket: &BucketId, tier: Tier) -> Option<f64> {
        self.buckets
            .get(bucket)
            .map(|st| (self.shares.get(tier) * st.limit + 1e-9).floor())
    }

    /// Usage of one tier on one bucket over the trailing period.
    pub fn usage(&mut self, bucket: &BucketId, tier: Tier, now: f64) -> f64 {
        self.buckets.get_mut(bucket).map_or(0.0, |s| {
            s.advance(now);
            s.usage(tier)
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rand::{Rng, SeedableRng};
    use rand_chacha::ChaCha8Rng;

    fn window(limit: f64, secs: u64) -> Bucket {
        Bucket {
            id: BucketId("w".into()),
            kind: BucketKind::Window {
                limit,
                window: Duration::from_secs(secs),
            },
            source: LimitSource::Documented,
        }
    }
    fn ok(r: Result<Result<(), Denied>, CostError>) -> bool {
        r.unwrap().is_ok()
    }

    /// R115 (d), N4: a reservation binds every charge on its bucket but
    /// the reserved read's own, so the free room settles at it; the probe
    /// charges nothing and counts as no demand. Mutations: "no cap"; "the
    /// cap binds the reserved read too"; "the probe charges".
    #[test]
    fn a_reservation_caps_every_other_charge_and_the_probe_is_free() {
        let id = BucketId("w".into());
        let one = Cost::one("w", 1.0);
        let mut b = Budget::new(vec![window(10.0, 3600)], TierShares::default(), 0.0).unwrap();
        assert_eq!(b.room(&id, Tier::PermSweep, 0.0), 10.0);
        assert_eq!(b.room(&id, Tier::PermSweep, 0.0), 10.0, "the probe is free");
        // f = 0.7: others keep their allowance even when the free room
        // is below the reservation.
        b.set_reservation(&id, Some((7.0, 1.0)));
        assert_eq!(b.room(&id, Tier::PermSweep, 0.0), 3.0);
        for _ in 0..3 {
            assert!(ok(b.try_charge(Tier::PermSweep, &one, 1.0)));
        }
        assert_eq!(
            b.room(&id, Tier::PermSweep, 1.0),
            0.0,
            "the allowance went too"
        );
        assert!(
            !ok(b.try_charge(Tier::PermSweep, &one, 1.0)),
            "the cap binds the charge"
        );
        // Review LOW-e: a refused Hot charge records Hot's demand, yet its
        // share is not protected from the reserved read (mutation: "the
        // reserved read is held to the others' shares": room 4).
        assert!(
            !ok(b.try_charge(Tier::Hot, &one, 1.0)),
            "the cap binds every tier"
        );
        assert_eq!(b.room(&id, Tier::PermSweep, 1.0), 0.0);
        b.reserved_read(true);
        assert_eq!(b.room(&id, Tier::PermSweep, 1.0), 7.0);
        for _ in 0..7 {
            assert!(
                ok(b.try_charge(Tier::PermSweep, &one, 2.0)),
                "the reserved read fires"
            );
        }
        b.reserved_read(false);
        b.set_reservation(&id, None);
        assert_eq!(b.reservation(&id), None);
        assert_eq!(b.room(&id, Tier::PermSweep, 3.0), 0.0);
    }

    /// R115 (d) review M-1: the reserved read bypasses the other tiers'
    /// shares and the cap only for the amount reserved; past it the shares
    /// rule holds again, so a read longer than its reservation stops at
    /// the reservation plus what is free beyond Hot's unused share.
    /// Mutation: "the bypass is unbounded" (it takes all 19).
    #[test]
    fn the_reserved_read_bypasses_the_shares_only_for_its_reservation() {
        let id = BucketId("w".into());
        let one = Cost::one("w", 1.0);
        let mut b = Budget::new(vec![window(20.0, 3600)], TierShares::default(), 0.0).unwrap();
        // Hot asked: its share is ⌊0.3 × 20⌋ = 6, 5 of it unused.
        assert!(ok(b.try_charge(Tier::Hot, &one, 0.0)));
        b.set_reservation(&id, Some((7.0, 0.0)));
        b.reserved_read(true);
        assert_eq!(b.room(&id, Tier::PermSweep, 1.0), 14.0);
        let mut n = 0;
        while n < 30 && ok(b.try_charge(Tier::PermSweep, &one, 1.0)) {
            n += 1;
        }
        assert_eq!(n, 14, "7 reserved, then 12 free less Hot's 5");
        b.reserved_read(false);
    }

    fn hour(id: &str, limit: f64) -> Bucket {
        Bucket {
            id: BucketId(id.into()),
            kind: BucketKind::Window {
                limit,
                window: Duration::from_secs(3600),
            },
            source: LimitSource::Documented,
        }
    }

    /// R119 review H1: a tier is active per bucket. Polls charged on the
    /// inventory's bucket must not make Hot and WarmCold active on the
    /// perms bucket (where they spend nothing) and so keep their reserves
    /// (240 + 80 of 800) from the sweep. A sweep at R111's fine edge (199
    /// calls every 900 s against 800 an hour) completes every round, the
    /// steady fourth round included, while polls run on the other bucket.
    #[test]
    fn polls_on_another_bucket_keep_nothing_from_the_sweep() {
        let mut b = Budget::new(
            vec![hour("inv", 800.0), hour("perms", 800.0)],
            TierShares::default(),
            0.0,
        )
        .unwrap();
        let sweep = Cost::one("perms", 1.0);
        let poll = Cost::one("inv", 1.0);
        for round in 0..6 {
            let t = 900.0 * f64::from(round) + 1.0;
            assert!(ok(b.try_charge(Tier::Hot, &poll, t)));
            assert!(ok(b.try_charge(Tier::WarmCold, &poll, t)));
            for i in 0..199 {
                assert!(
                    ok(b.try_charge(Tier::PermSweep, &sweep, t + 0.5)),
                    "round {round}: call {i} refused"
                );
            }
        }
        // An idle budget grants the sweep the whole bucket: so does one
        // whose polls run on the other bucket.
        let mut b = Budget::new(
            vec![hour("inv", 800.0), hour("perms", 800.0)],
            TierShares::default(),
            0.0,
        )
        .unwrap();
        assert!(ok(b.try_charge(Tier::Hot, &poll, 1.0)));
        assert!(ok(b.try_charge(Tier::WarmCold, &poll, 1.0)));
        let granted = (0..900)
            .take_while(|_| ok(b.try_charge(Tier::PermSweep, &sweep, 2.0)))
            .count();
        assert_eq!(granted, 800);
        // On one bucket the reserves still hold: the active tiers' unused
        // shares are kept from the sweep (what the band's room counts).
        let mut b = Budget::new(vec![hour("perms", 800.0)], TierShares::default(), 0.0).unwrap();
        let on = Cost::one("perms", 1.0);
        assert!(ok(b.try_charge(Tier::Hot, &on, 1.0)));
        assert!(ok(b.try_charge(Tier::WarmCold, &on, 1.0)));
        let granted = (0..900)
            .take_while(|_| ok(b.try_charge(Tier::PermSweep, &on, 2.0)))
            .count();
        assert_eq!(granted, 800 - 2 - (240 - 1) - (80 - 1));
        assert_eq!(b.reserve(&BucketId("perms".into()), Tier::Hot), Some(240.0));
        assert_eq!(b.since(), 0.0);
    }

    #[test]
    fn shares_validate() {
        let sum: f64 = Tier::ALL.iter().map(|t| t.default_share()).sum();
        assert!(sum <= 1.0 + 1e-9);
        let mut m = BTreeMap::new();
        m.insert(Tier::Hint, 0.7);
        m.insert(Tier::Hot, 0.4);
        assert!(matches!(
            TierShares::new(m),
            Err(CostError::SharesOverOne(_))
        ));
        let mut m = BTreeMap::new();
        m.insert(Tier::Hint, -0.1);
        assert!(TierShares::new(m).is_err());
    }

    #[test]
    fn token_bucket_refills() {
        let b = Bucket {
            id: BucketId("t".into()),
            kind: BucketKind::TokenBucket {
                capacity: 10.0,
                refill_per_s: 2.0,
            },
            source: LimitSource::Documented,
        };
        let mut m = BTreeMap::new();
        m.insert(Tier::Bootstrap, 1.0);
        let mut bud = Budget::new(vec![b], TierShares::new(m).unwrap(), 0.0).unwrap();
        let c = Cost::one("t", 1.0);
        for _ in 0..10 {
            assert!(ok(bud.try_charge(Tier::Bootstrap, &c, 0.0)));
        }
        let d = bud
            .try_charge(Tier::Bootstrap, &c, 0.0)
            .unwrap()
            .unwrap_err();
        assert!((d.retry_at.unwrap() - 0.5).abs() < 1e-9);
        assert!(ok(bud.try_charge(Tier::Bootstrap, &c, 0.5)));
    }

    #[test]
    fn hint_storm_cannot_starve_hot_path() {
        let mut bud = Budget::new(vec![window(100.0, 600)], TierShares::default(), 0.0).unwrap();
        let c = Cost::one("w", 1.0);
        // The hot path is active (it asked at t=0); everything else idle.
        assert!(ok(bud.try_charge(Tier::Hot, &Cost::one("w", 0.0), 0.0)));
        let mut hints = 0;
        while ok(bud.try_charge(Tier::Hint, &c, 1.0)) {
            hints += 1;
        }
        // Hint borrows every idle share but never the active hot share.
        assert_eq!(hints, 70);
        let mut hot = 0;
        while ok(bud.try_charge(Tier::Hot, &c, 2.0)) {
            hot += 1;
        }
        assert_eq!(hot, 30);
    }

    /// A tier that is the only one asking is admitted whenever the bucket
    /// has room, on every bucket shape, including tiny ones where
    /// fractional reservations would otherwise lock everyone out.
    #[test]
    fn lone_tier_is_admitted_on_small_buckets() {
        let shapes = |n: u32| {
            vec![
                BucketKind::Concurrency { slots: n },
                BucketKind::TokenBucket {
                    capacity: f64::from(n),
                    refill_per_s: 1.0,
                },
                BucketKind::Window {
                    limit: f64::from(n),
                    window: Duration::from_secs(60),
                },
                BucketKind::SlidingWindow {
                    limit: f64::from(n),
                    window: Duration::from_secs(60),
                },
            ]
        };
        for n in 1..=5u32 {
            for kind in shapes(n) {
                for tier in Tier::ALL {
                    let b = Bucket {
                        id: BucketId("b".into()),
                        kind: kind.clone(),
                        source: LimitSource::Documented,
                    };
                    let mut bud = Budget::new(vec![b], TierShares::default(), 0.0).unwrap();
                    for i in 0..n {
                        assert!(
                            ok(bud.try_charge(tier, &Cost::one("b", 1.0), 0.0)),
                            "{tier:?} refused unit {i} of {n} on {kind:?}"
                        );
                    }
                    assert!(
                        !ok(bud.try_charge(tier, &Cost::one("b", 1.0), 0.0)),
                        "{tier:?} overspent {kind:?}"
                    );
                }
            }
        }
        // With every tier active on 2 slots, no reservation fits a unit, so
        // the bucket is first come, first served, never deadlocked.
        let b = Bucket {
            id: BucketId("b".into()),
            kind: BucketKind::Concurrency { slots: 2 },
            source: LimitSource::Documented,
        };
        let mut bud = Budget::new(vec![b], TierShares::default(), 0.0).unwrap();
        for t in Tier::ALL {
            let _ = bud.try_charge(t, &Cost::one("b", 0.0), 0.0).unwrap();
        }
        assert!(ok(bud.try_charge(Tier::Hint, &Cost::one("b", 1.0), 0.0)));
        assert!(ok(bud.try_charge(
            Tier::Bootstrap,
            &Cost::one("b", 1.0),
            0.0
        )));
    }

    #[test]
    fn bootstrap_borrows_idle_shares_but_not_active_ones() {
        let mut bud = Budget::new(vec![window(100.0, 600)], TierShares::default(), 0.0).unwrap();
        let c = Cost::one("w", 1.0);
        // Hot asked recently (and was admitted once): its share is protected.
        assert!(ok(bud.try_charge(Tier::Hot, &c, 0.0)));
        let mut boot = 0;
        while ok(bud.try_charge(Tier::Bootstrap, &c, 1.0)) {
            boot += 1;
        }
        // 100 − 1 used by hot − 29 hot unused = 70.
        assert_eq!(boot, 70);
        // Hot still gets its remaining 29.
        let mut hot = 0;
        while ok(bud.try_charge(Tier::Hot, &c, 2.0)) {
            hot += 1;
        }
        assert_eq!(hot, 29);
    }

    #[test]
    fn multi_bucket_charge_is_atomic() {
        let a = Bucket {
            id: BucketId("a".into()),
            kind: BucketKind::Window {
                limit: 10.0,
                window: Duration::from_secs(60),
            },
            source: LimitSource::Configured,
        };
        let b = Bucket {
            id: BucketId("b".into()),
            kind: BucketKind::Window {
                limit: 1.0,
                window: Duration::from_secs(60),
            },
            source: LimitSource::Configured,
        };
        let mut m = BTreeMap::new();
        m.insert(Tier::Hot, 1.0);
        let mut bud = Budget::new(vec![a, b], TierShares::new(m).unwrap(), 0.0).unwrap();
        let c = Cost(vec![
            (BucketId("a".into()), 1.0),
            (BucketId("b".into()), 1.0),
        ]);
        assert!(ok(bud.try_charge(Tier::Hot, &c, 0.0)));
        assert!(!ok(bud.try_charge(Tier::Hot, &c, 0.0)));
        assert_eq!(bud.usage(&BucketId("a".into()), Tier::Hot, 0.0), 1.0);
        assert!(ok(bud.try_charge(Tier::Hot, &c, 60.1)));
    }

    #[test]
    fn throttle_and_learned_limits() {
        let mut bud = Budget::new(vec![window(100.0, 60)], TierShares::default(), 0.0).unwrap();
        let id = BucketId("w".into());
        bud.throttle(&id, Duration::from_secs(30), 0.0);
        let d = bud
            .try_charge(Tier::Hot, &Cost::one("w", 1.0), 1.0)
            .unwrap()
            .unwrap_err();
        assert!(d.throttled && d.retry_at == Some(30.0));
        assert!(ok(bud.try_charge(Tier::Hot, &Cost::one("w", 1.0), 30.0)));
        bud.learn_limit(&id, 500.0);
        assert_eq!(bud.limit(&id), Some(100.0));
        bud.learn_limit(&id, 40.0);
        assert_eq!(bud.limit(&id), Some(40.0));
    }

    /// F6: the memo keeps running throttles and learned limits only; a
    /// memo never raises a limit, ignores unknown buckets and expired
    /// throttles, and applies a learned limit only when asked.
    #[test]
    fn memo_round_trip() {
        let id = BucketId("w".into());
        let mut bud = Budget::new(vec![window(100.0, 60)], TierShares::default(), 0.0).unwrap();
        assert!(bud.memo(0.0).is_empty());
        bud.throttle(&id, Duration::from_secs(30), 10.0);
        bud.learn_limit(&id, 40.0);
        let m = bud.memo(20.0);
        assert_eq!(
            m,
            [BucketMemo {
                bucket: id.clone(),
                blocked_until: Some(40.0),
                learned_limit: Some(40.0),
                spent: vec![],
                held_until: None,
            }]
        );
        assert_eq!(bud.memo(41.0)[0].blocked_until, None);
        let fresh = || Budget::new(vec![window(100.0, 60)], TierShares::default(), 0.0).unwrap();
        let mut r = fresh();
        r.apply_memo(&m, true, 25.0);
        assert!(
            r.try_charge(Tier::Hot, &Cost::one("w", 1.0), 25.0)
                .unwrap()
                .is_err()
        );
        assert_eq!(r.limit(&id), Some(40.0));
        let mut r = fresh();
        r.apply_memo(&m, false, 45.0);
        assert!(ok(r.try_charge(Tier::Hot, &Cost::one("w", 1.0), 45.0)));
        assert_eq!(r.limit(&id), Some(100.0));
        let mut r = fresh();
        r.apply_memo(
            &[
                BucketMemo {
                    bucket: id.clone(),
                    blocked_until: None,
                    learned_limit: Some(500.0),
                    spent: vec![],
                    held_until: None,
                },
                BucketMemo {
                    bucket: BucketId("gone".into()),
                    blocked_until: Some(1e12),
                    learned_limit: Some(1.0),
                    spent: vec![],
                    held_until: None,
                },
            ],
            true,
            0.0,
        );
        assert_eq!(r.limit(&id), Some(100.0));
    }

    /// Review M2: `Retry-After` is clamped at parse time and again by the
    /// budget (to its own, lower cap), and clamps are counted.
    #[test]
    fn retry_after_is_clamped() {
        assert_eq!(parse_retry_after(" 30 "), Some(Duration::from_secs(30)));
        assert_eq!(parse_retry_after("1.5"), Some(Duration::from_millis(1500)));
        assert_eq!(parse_retry_after("9999999999"), Some(MAX_THROTTLE));
        assert_eq!(parse_retry_after("-1"), None);
        assert_eq!(parse_retry_after("inf"), None);
        assert_eq!(parse_retry_after("Wed, 21 Oct 2015 07:28:00 GMT"), None);
        let id = BucketId("w".into());
        let mut bud = Budget::new(vec![window(100.0, 60)], TierShares::default(), 0.0)
            .unwrap()
            .with_max_throttle(Duration::from_secs(600));
        bud.throttle(&id, Duration::from_secs(30), 0.0);
        assert_eq!(bud.take_clamped(), 0);
        bud.throttle(&id, MAX_THROTTLE, 0.0);
        assert_eq!(bud.take_clamped(), 1);
        let d = bud
            .try_charge(Tier::Hot, &Cost::one("w", 1.0), 1.0)
            .unwrap()
            .unwrap_err();
        assert_eq!(d.retry_at, Some(600.0));
    }

    #[test]
    fn concurrency_slots_release() {
        let b = Bucket {
            id: BucketId("c".into()),
            kind: BucketKind::Concurrency { slots: 2 },
            source: LimitSource::Documented,
        };
        let mut m = BTreeMap::new();
        m.insert(Tier::Hot, 1.0);
        let mut bud = Budget::new(vec![b], TierShares::new(m).unwrap(), 0.0).unwrap();
        let c = Cost::one("c", 1.0);
        assert!(ok(bud.try_charge(Tier::Hot, &c, 0.0)));
        assert!(ok(bud.try_charge(Tier::Hot, &c, 0.0)));
        assert!(!ok(bud.try_charge(Tier::Hot, &c, 0.0)));
        bud.release(Tier::Hot, &c);
        assert!(ok(bud.try_charge(Tier::Hot, &c, 0.0)));
    }

    #[test]
    fn bad_inputs_are_errors() {
        let mut bud = Budget::new(vec![window(10.0, 60)], TierShares::default(), 0.0).unwrap();
        assert!(
            bud.try_charge(Tier::Hot, &Cost::one("nope", 1.0), 0.0)
                .is_err()
        );
        assert!(
            bud.try_charge(Tier::Hot, &Cost::one("w", f64::NAN), 0.0)
                .is_err()
        );
        assert!(
            bud.try_charge(Tier::Hot, &Cost::one("w", 11.0), 0.0)
                .is_err()
        );
        assert!(Budget::new(vec![window(0.0, 60)], TierShares::default(), 0.0).is_err());
    }

    /// Property: a sliding/fixed window is never over-spent, and a tier
    /// that demands continuously is never refused while its own reserved
    /// share is unused and nothing borrowed it while it was active.
    #[test]
    fn property_never_overspends_and_reservations_hold() {
        let mut rng = ChaCha8Rng::seed_from_u64(7);
        for _ in 0..200 {
            let limit = rng.random_range(20..200) as f64;
            let mut bud = Budget::new(vec![window(limit, 60)], TierShares::default(), 0.0).unwrap();
            bud.idle_after = 1e9; // every tier that ever asked stays active
            let mut log: Vec<(f64, f64)> = Vec::new();
            let mut now = 0.0;
            // Warm-up: every tier asks once at t=0 so all are active.
            for t in Tier::ALL {
                let _ = bud.try_charge(t, &Cost::one("w", 0.0), 0.0).unwrap();
            }
            for _ in 0..2_000 {
                now += rng.random_range(0.0..0.5);
                let tier = Tier::ALL[rng.random_range(0..Tier::ALL.len())];
                let amt = rng.random_range(0..3) as f64;
                let own_unused = (TierShares::default().get(tier) * limit + 1e-9).floor()
                    - bud.usage(&BucketId("w".into()), tier, now);
                let r = bud.try_charge(tier, &Cost::one("w", amt), now).unwrap();
                if r.is_ok() {
                    log.push((now, amt));
                } else {
                    assert!(
                        amt > own_unused - 1e-9,
                        "tier {tier:?} refused {amt} with {own_unused} of its own share unused"
                    );
                }
                let spent: f64 = log
                    .iter()
                    .filter(|(t, _)| *t > now - 60.0)
                    .map(|e| e.1)
                    .sum();
                assert!(spent <= limit + 1e-6, "overspent {spent} > {limit}");
            }
        }
    }

    /// R112 (audit A10): a restart meters against what the window already
    /// spent. Usage older than the window is ignored, a time ahead of the
    /// clock is read as now, and a memo from before the field still parses.
    #[test]
    fn a_restart_keeps_the_spent_window() {
        let id = BucketId("w".into());
        let fresh = || Budget::new(vec![window(800.0, 3600)], TierShares::default(), 0.0).unwrap();
        let mut bud = fresh();
        for i in 0..8 {
            assert!(ok(bud.try_charge(
                Tier::Hot,
                &Cost::one("w", 100.0),
                1000.0 + f64::from(i) * 60.0
            )));
        }
        let m = bud.memo(1500.0);
        assert_eq!(m.len(), 1);
        assert_eq!(m[0].spent.iter().map(|e| e.2).sum::<f64>(), 800.0);
        // Restarted ten minutes later: the hour is still spent.
        let mut r = fresh();
        r.apply_memo(&m, true, 2100.0);
        assert!(!ok(r.try_charge(Tier::Hot, &Cost::one("w", 1.0), 2100.0)));
        // An hour after the last charge, nothing is left of it.
        let mut r = fresh();
        r.apply_memo(&m, true, 1420.0 + 3601.0);
        assert!(ok(r.try_charge(
            Tier::Hot,
            &Cost::one("w", 800.0),
            1420.0 + 3601.0
        )));
        // A memo dated ahead of the clock counts from now, never later.
        let ahead = [BucketMemo {
            bucket: id.clone(),
            blocked_until: None,
            learned_limit: None,
            spent: vec![(1e9, Tier::Hot, 800.0)],
            held_until: None,
        }];
        let mut r = fresh();
        r.apply_memo(&ahead, true, 100.0);
        assert!(!ok(r.try_charge(Tier::Hot, &Cost::one("w", 1.0), 100.0)));
        assert!(ok(r.try_charge(Tier::Hot, &Cost::one("w", 1.0), 3701.0)));
        // An older memo has no `spent`.
        let old: Vec<BucketMemo> =
            serde_json::from_str(r#"[{"bucket":"w","blocked_until":5.0}]"#).unwrap();
        assert!(old[0].spent.is_empty());
    }

    /// R112: the memo bins usage by minute and tier, so it changes at most
    /// once a minute per tier, and keeps the latest time of each bin (the
    /// conservative one: it leaves the window last).
    #[test]
    fn the_spent_memo_is_binned_by_minute() {
        let mut bud = Budget::new(vec![window(800.0, 3600)], TierShares::default(), 0.0).unwrap();
        for t in [600.0, 610.0, 650.0] {
            assert!(ok(bud.try_charge(Tier::Hot, &Cost::one("w", 1.0), t)));
        }
        assert!(ok(bud.try_charge(Tier::Meta, &Cost::one("w", 2.0), 655.0)));
        assert!(ok(bud.try_charge(Tier::Hot, &Cost::one("w", 1.0), 700.0)));
        let m = bud.memo(701.0);
        assert_eq!(
            m[0].spent,
            vec![
                (650.0, Tier::Hot, 3.0),
                (655.0, Tier::Meta, 2.0),
                (700.0, Tier::Hot, 1.0)
            ]
        );
    }

    /// R112 (audit A7): calls sent that no charge covered are recorded,
    /// even past the limit, and later charges wait for them.
    #[test]
    fn recorded_usage_counts_without_asking() {
        let mut bud = Budget::new(vec![window(10.0, 60)], TierShares::default(), 0.0).unwrap();
        assert!(ok(bud.try_charge(Tier::Meta, &Cost::one("w", 9.0), 0.0)));
        bud.record(Tier::Meta, &Cost::one("w", 3.0), 1.0);
        assert_eq!(bud.usage(&BucketId("w".into()), Tier::Meta, 2.0), 12.0);
        assert!(!ok(bud.try_charge(Tier::Hot, &Cost::one("w", 1.0), 2.0)));
        assert!(ok(bud.try_charge(Tier::Hot, &Cost::one("w", 1.0), 62.0)));
    }

    /// R112 (§21.7): after a throttle, `WarmCold` and `PermSweep` wait
    /// until the bucket's metered use is below half; other tiers do not,
    /// and the hold ends there.
    #[test]
    fn a_throttle_holds_warm_cold_and_sweep_until_half_the_window() {
        let id = BucketId("w".into());
        let mut bud = Budget::new(vec![window(100.0, 600)], TierShares::default(), 0.0)
            .unwrap()
            .with_throttle_hold();
        assert!(ok(bud.try_charge(Tier::Hot, &Cost::one("w", 30.0), 0.0)));
        assert!(ok(bud.try_charge(Tier::Hot, &Cost::one("w", 30.0), 100.0)));
        bud.throttle(&id, Duration::from_secs(60), 100.0);
        // Block over, 60 of 100 used: held.
        let d = bud
            .try_charge(Tier::WarmCold, &Cost::one("w", 1.0), 200.0)
            .unwrap()
            .unwrap_err();
        assert!(d.held && !d.throttled, "its own reason: {d:?}");
        assert_eq!(d.retry_at, Some(600.0));
        assert!(!ok(bud.try_charge(
            Tier::PermSweep,
            &Cost::one("w", 1.0),
            200.0
        )));
        assert!(ok(bud.try_charge(Tier::Hot, &Cost::one("w", 1.0), 200.0)));
        // The first 30 left the window: 31 used, below half: released.
        assert!(ok(bud.try_charge(
            Tier::PermSweep,
            &Cost::one("w", 1.0),
            601.0
        )));
        // Without the hold, the same sequence is never held.
        let mut plain = Budget::new(vec![window(100.0, 600)], TierShares::default(), 0.0).unwrap();
        assert!(ok(plain.try_charge(Tier::Hot, &Cost::one("w", 60.0), 0.0)));
        plain.throttle(&id, Duration::from_secs(60), 100.0);
        assert!(ok(plain.try_charge(
            Tier::WarmCold,
            &Cost::one("w", 1.0),
            200.0
        )));
    }

    /// R112 review M2: the hold ends one window after the last throttle,
    /// though the tiers it does not hold keep use at half or more and no
    /// 429 follows. It holds `Bootstrap` (below `PermSweep`) too, and its
    /// start and end are reported once each.
    #[test]
    fn a_hold_ends_one_window_after_the_last_throttle() {
        let id = BucketId("w".into());
        let mut bud = Budget::new(vec![window(100.0, 600)], TierShares::default(), 0.0)
            .unwrap()
            .with_throttle_hold();
        assert!(ok(bud.try_charge(Tier::Hot, &Cost::one("w", 50.0), 0.0)));
        bud.throttle(&id, Duration::from_secs(60), 100.0);
        bud.throttle(&id, Duration::from_secs(60), 110.0);
        assert_eq!(bud.take_hold_changes(), [(id.clone(), true)]);
        let d = bud
            .try_charge(Tier::Bootstrap, &Cost::one("w", 1.0), 200.0)
            .unwrap()
            .expect_err("Bootstrap is held");
        assert!(d.held, "{d:?}");
        // An unheld tier keeps metered use at half after the first 50
        // leave the window at 600.
        assert!(ok(bud.try_charge(Tier::Hot, &Cost::one("w", 50.0), 590.0)));
        let d = bud
            .try_charge(Tier::PermSweep, &Cost::one("w", 1.0), 709.0)
            .unwrap()
            .expect_err("still inside the window after the last throttle");
        assert!(d.held, "{d:?}");
        assert_eq!(d.retry_at, Some(710.0), "{d:?}");
        assert!(bud.take_hold_changes().is_empty());
        // 50 of 100 used, no 429 since 110: the hold is over at 710.
        assert!(ok(bud.try_charge(
            Tier::PermSweep,
            &Cost::one("w", 1.0),
            711.0
        )));
        assert!(ok(bud.try_charge(
            Tier::Bootstrap,
            &Cost::one("w", 1.0),
            711.0
        )));
        assert_eq!(bud.take_hold_changes(), [(id.clone(), false)]);
    }

    /// R112 review L4: a restart keeps a hold whose block is over.
    #[test]
    fn a_restart_keeps_the_hold() {
        let id = BucketId("w".into());
        let held = || {
            Budget::new(vec![window(100.0, 600)], TierShares::default(), 0.0)
                .unwrap()
                .with_throttle_hold()
        };
        let mut bud = held();
        assert!(ok(bud.try_charge(Tier::Hot, &Cost::one("w", 60.0), 0.0)));
        bud.throttle(&id, Duration::from_secs(60), 100.0);
        // Saved at 300: the block ended at 160.
        let m = bud.memo(300.0);
        let mut r = held();
        r.apply_memo(&m, true, 300.0);
        let d = r
            .try_charge(Tier::WarmCold, &Cost::one("w", 1.0), 300.0)
            .unwrap()
            .expect_err("a restart lifted the hold");
        assert!(d.held, "{d:?}");
        // Still bounded by the window after the throttle.
        assert!(ok(r.try_charge(
            Tier::WarmCold,
            &Cost::one("w", 1.0),
            700.0
        )));
    }

    /// R112 review M1: the total charged only grows, recorded use too.
    #[test]
    fn the_charged_total_counts_charges_and_records() {
        let mut bud = Budget::new(vec![window(100.0, 60)], TierShares::default(), 0.0).unwrap();
        assert!(ok(bud.try_charge(Tier::Hot, &Cost::one("w", 2.0), 0.0)));
        bud.record(Tier::Meta, &Cost::one("w", 3.0), 1.0);
        assert_eq!(bud.charged_total(), 5.0);
        assert!(ok(bud.try_charge(Tier::Hot, &Cost::one("w", 1.0), 100.0)));
        assert_eq!(bud.charged_total(), 6.0, "aging out lowers nothing");
    }
}
