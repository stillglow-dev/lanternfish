//! The fleet-correlation guard (design §3.3). Pure logic.
//!
//! A brownout, a narrow token or a retired endpoint makes a host look as if
//! it revoked everything. The guard decides whether a sweep's deny evidence
//! may be *destructive*. Deny is always applied as suspension in the
//! default mode (fail closed, S3); what waits is deletion, `Gone`, purge,
//! and also grant *additions*, because a sweep that is wrong about deny may
//! be wrong about allow.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

/// What a suspect sweep does with deny evidence.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum GuardMode {
    /// Default: suspend at once, defer destruction.
    #[default]
    FailClosed,
    /// Operator opt-in: serve last-known state until `max_staleness`
    /// (research R§3.4 behaviour). Trades D4's bound for availability and
    /// is reported in health.
    Hold,
}

impl GuardMode {
    /// The value stored in `host.guard_mode`, the same as its config name.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::FailClosed => "fail_closed",
            Self::Hold => "hold",
        }
    }
    pub fn parse(s: &str) -> Option<Self> {
        [Self::FailClosed, Self::Hold]
            .into_iter()
            .find(|m| m.as_str() == s)
    }
}

/// Guard thresholds (host config; defaults are [T] in the design).
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct GuardConfig {
    /// Fraction of the covered set; default 0.20.
    pub fraction: f64,
    /// Absolute minimum; default 5.
    pub min: u64,
    /// Consecutive agreeing non-suspect sweeps before a suspect sweep's deny
    /// becomes destructive; default 2.
    pub confirm: u32,
    pub mode: GuardMode,
}

impl Default for GuardConfig {
    fn default() -> Self {
        Self {
            fraction: 0.20,
            min: 5,
            confirm: 2,
            mode: GuardMode::FailClosed,
        }
    }
}

impl GuardConfig {
    pub fn validate(&self) -> Result<(), String> {
        if !(self.fraction.is_finite() && self.fraction > 0.0 && self.fraction <= 1.0) {
            return Err(format!(
                "guard fraction {} must be in (0, 1]",
                self.fraction
            ));
        }
        if self.confirm == 0 {
            return Err("guard confirm must be at least 1".into());
        }
        Ok(())
    }
}

/// Sweep kinds.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SweepKind {
    RepoPerm,
    UserPerm,
    Inventory,
}

impl SweepKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::RepoPerm => "repo_perm",
            Self::UserPerm => "user_perm",
            Self::Inventory => "inventory",
        }
    }
}

/// The facts one sweep collected.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct SweepObservation {
    /// Size of the covered set (grants, repos, or principals).
    pub covered: u64,
    /// Transitions toward deny: grants that would be removed, repos that
    /// would be gone, principals that would be revoked.
    pub deny_transitions: u64,
    /// The sweep's *own* sync identity was rejected.
    pub own_credential_failure: bool,
    /// Any `PlatformRetired` was seen.
    pub platform_retired: bool,
    /// Individual delegated user credentials that failed inside a
    /// user-centric sweep. Never makes the sweep suspect (design §3.3): it
    /// only ages those users' grants.
    pub user_credential_failures: u64,
}

/// Why a sweep is suspect.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SuspectReason {
    MassDeny,
    OwnCredentialFailure,
    PlatformRetired,
}

/// What the caller may commit for a sweep.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Assessment {
    pub suspect: Vec<SuspectReason>,
    /// Apply deny evidence as suspension now.
    pub apply_suspensions: bool,
    /// Commit destructive transitions (grant deletion, `Gone`, purge).
    pub commit_destructive: bool,
    /// Commit newly observed grants.
    pub commit_grant_additions: bool,
    /// Advance `perm_as_of` for the covered units.
    pub advance_perm_as_of: bool,
    pub alert: bool,
}

impl Assessment {
    pub fn is_suspect(&self) -> bool {
        !self.suspect.is_empty()
    }
}

/// Assess one sweep. The mass-deny trip needs *both* thresholds to be
/// exceeded: `deny > fraction · covered` and `deny > min`.
pub fn assess(cfg: &GuardConfig, obs: &SweepObservation) -> Assessment {
    let mut suspect = Vec::new();
    // Integer-safe comparison; covered = 0 cannot divide by zero.
    let over_fraction = (obs.deny_transitions as f64) > cfg.fraction * (obs.covered as f64);
    if over_fraction && obs.deny_transitions > cfg.min {
        suspect.push(SuspectReason::MassDeny);
    }
    if obs.own_credential_failure {
        suspect.push(SuspectReason::OwnCredentialFailure);
    }
    if obs.platform_retired {
        suspect.push(SuspectReason::PlatformRetired);
    }
    if suspect.is_empty() {
        return Assessment {
            suspect,
            apply_suspensions: true,
            commit_destructive: true,
            commit_grant_additions: true,
            advance_perm_as_of: true,
            alert: false,
        };
    }
    Assessment {
        suspect,
        apply_suspensions: cfg.mode == GuardMode::FailClosed,
        commit_destructive: false,
        commit_grant_additions: false,
        advance_perm_as_of: false,
        alert: true,
    }
}

/// Tracks deny transitions from suspect sweeps until enough agreeing
/// non-suspect sweeps (or an operator) confirm them (design §3.3).
///
/// `K` identifies one transition (a grant, a repo, a principal).
#[derive(Debug, Clone, Default)]
pub struct ConfirmationTracker<K: Ord + Clone> {
    pending: BTreeMap<K, u32>,
}

impl<K: Ord + Clone> ConfirmationTracker<K> {
    pub fn new() -> Self {
        Self {
            pending: BTreeMap::new(),
        }
    }

    /// Record the deny transitions of a suspect sweep. A suspect sweep
    /// resets the agreement count of anything it re-reports.
    pub fn record_suspect(&mut self, keys: impl IntoIterator<Item = K>) {
        for k in keys {
            self.pending.insert(k, 0);
        }
    }

    /// Feed a non-suspect sweep's deny set for the same scope. Pending keys
    /// in `denies` gain one agreement; pending keys absent from it are
    /// dropped (the host no longer denies them: the suspension lifts and
    /// nothing is destroyed). Returns keys confirmed by this sweep.
    pub fn observe_normal(
        &mut self,
        confirm: u32,
        denies: &std::collections::BTreeSet<K>,
    ) -> Vec<K> {
        let mut confirmed = Vec::new();
        self.pending.retain(|k, n| {
            if !denies.contains(k) {
                return false;
            }
            *n += 1;
            if *n >= confirm {
                confirmed.push(k.clone());
                false
            } else {
                true
            }
        });
        confirmed
    }

    /// Operator acknowledgement makes a pending transition destructive.
    pub fn acknowledge(&mut self, k: &K) -> bool {
        self.pending.remove(k).is_some()
    }

    pub fn pending(&self) -> impl Iterator<Item = &K> {
        self.pending.keys()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rand::{Rng, SeedableRng};
    use rand_chacha::ChaCha8Rng;
    use std::collections::BTreeSet;

    #[test]
    fn needs_both_thresholds() {
        let cfg = GuardConfig::default();
        // 6 of 10 = 60% > 20% and 6 > 5: suspect.
        assert!(
            assess(
                &cfg,
                &SweepObservation {
                    covered: 10,
                    deny_transitions: 6,
                    ..Default::default()
                }
            )
            .is_suspect()
        );
        // 5 of 10: fraction exceeded but not min.
        assert!(
            !assess(
                &cfg,
                &SweepObservation {
                    covered: 10,
                    deny_transitions: 5,
                    ..Default::default()
                }
            )
            .is_suspect()
        );
        // 100 of 1000 = 10%: min exceeded but not fraction.
        assert!(
            !assess(
                &cfg,
                &SweepObservation {
                    covered: 1000,
                    deny_transitions: 100,
                    ..Default::default()
                }
            )
            .is_suspect()
        );
        // Empty covered set: no division by zero, no trip on zero denies.
        assert!(!assess(&cfg, &SweepObservation::default()).is_suspect());
    }

    #[test]
    fn own_identity_failure_is_suspect_user_failure_is_not() {
        let cfg = GuardConfig::default();
        let a = assess(
            &cfg,
            &SweepObservation {
                covered: 100,
                own_credential_failure: true,
                ..Default::default()
            },
        );
        assert_eq!(a.suspect, vec![SuspectReason::OwnCredentialFailure]);
        let b = assess(
            &cfg,
            &SweepObservation {
                covered: 100,
                user_credential_failures: 40,
                ..Default::default()
            },
        );
        assert!(!b.is_suspect());
        assert!(b.commit_grant_additions && b.advance_perm_as_of);
        assert!(
            assess(
                &cfg,
                &SweepObservation {
                    covered: 100,
                    platform_retired: true,
                    ..Default::default()
                }
            )
            .is_suspect()
        );
    }

    #[test]
    fn hold_mode_does_not_suspend() {
        let cfg = GuardConfig {
            mode: GuardMode::Hold,
            ..Default::default()
        };
        let a = assess(
            &cfg,
            &SweepObservation {
                covered: 10,
                deny_transitions: 10,
                ..Default::default()
            },
        );
        assert!(a.is_suspect() && !a.apply_suspensions && !a.commit_destructive);
    }

    /// Property: a suspect sweep never commits a destructive transition and
    /// never adds a grant; in fail-closed mode it always suspends.
    #[test]
    fn property_suspect_sweeps_are_inert() {
        let mut rng = ChaCha8Rng::seed_from_u64(0x5ca1ab1e);
        for _ in 0..20_000 {
            let cfg = GuardConfig {
                fraction: rng.random_range(0.01..=1.0),
                min: rng.random_range(0..20),
                confirm: rng.random_range(1..4),
                mode: if rng.random_bool(0.2) {
                    GuardMode::Hold
                } else {
                    GuardMode::FailClosed
                },
            };
            let covered = rng.random_range(0..200u64);
            let obs = SweepObservation {
                covered,
                deny_transitions: rng.random_range(0..=covered + 3),
                own_credential_failure: rng.random_bool(0.1),
                platform_retired: rng.random_bool(0.05),
                user_credential_failures: rng.random_range(0..10),
            };
            let a = assess(&cfg, &obs);
            if a.is_suspect() {
                assert!(
                    !a.commit_destructive
                        && !a.commit_grant_additions
                        && !a.advance_perm_as_of
                        && a.alert
                );
                assert_eq!(a.apply_suspensions, cfg.mode == GuardMode::FailClosed);
            } else {
                assert!(
                    a.apply_suspensions
                        && a.commit_destructive
                        && a.commit_grant_additions
                        && a.advance_perm_as_of
                );
            }
        }
    }

    #[test]
    fn confirmation_requires_consecutive_agreement() {
        let mut t = ConfirmationTracker::new();
        t.record_suspect(["a", "b", "c"]);
        let denies: BTreeSet<_> = ["a", "b"].into_iter().collect();
        assert!(t.observe_normal(2, &denies).is_empty());
        // "c" was dropped: the host no longer denies it.
        assert_eq!(t.pending().copied().collect::<Vec<_>>(), vec!["a", "b"]);
        // A new suspect sweep resets "a".
        t.record_suspect(["a"]);
        let confirmed = t.observe_normal(2, &denies);
        assert_eq!(confirmed, vec!["b"]);
        assert_eq!(t.observe_normal(2, &denies), vec!["a"]);
        t.record_suspect(["z"]);
        assert!(t.acknowledge(&"z"));
        assert!(!t.acknowledge(&"z"));
    }

    #[test]
    fn config_validation() {
        assert!(GuardConfig::default().validate().is_ok());
        assert!(
            GuardConfig {
                fraction: 0.0,
                ..Default::default()
            }
            .validate()
            .is_err()
        );
        assert!(
            GuardConfig {
                fraction: f64::NAN,
                ..Default::default()
            }
            .validate()
            .is_err()
        );
        assert!(
            GuardConfig {
                confirm: 0,
                ..Default::default()
            }
            .validate()
            .is_err()
        );
    }
}
