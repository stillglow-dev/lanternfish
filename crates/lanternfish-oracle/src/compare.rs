//! Three-way comparison: primary oracle A, independent oracle B, and an
//! optional engine answer.
//!
//! - A and B must agree **exactly**. Any difference between them is
//!   [`Status::Critical`] in its own right, whatever the engine did.
//! - The engine is checked against A: with exact set equality when the run
//!   was exhaustive, or [`HitSet::check_topk`] when it was top-k. Any missing
//!   hit is a false negative.

use std::fmt;

use lanternfish_core::{HitDiff, HitSet, TopKCheck};
use serde::{Deserialize, Serialize};

/// How the engine's answer was checked.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", tag = "mode")]
pub enum EngineCheck {
    /// Exhaustive: exact diff against oracle A.
    Exhaustive {
        /// `missing` are false negatives.
        diff: HitDiff,
    },
    /// Top-k soundness against oracle A's exhaustive truth.
    TopK {
        /// The k.
        k: usize,
        /// The check.
        check: TopKCheck,
    },
}

impl EngineCheck {
    /// The engine's answer is correct.
    pub fn passed(&self) -> bool {
        match self {
            EngineCheck::Exhaustive { diff } => diff.is_exact(),
            EngineCheck::TopK { check, .. } => check.is_sound(),
        }
    }

    /// Number of false negatives (exhaustive mode only; a top-k answer
    /// cannot have them by construction, only incomplete groups).
    pub fn false_negatives(&self) -> usize {
        match self {
            EngineCheck::Exhaustive { diff } => diff.missing.len(),
            EngineCheck::TopK { check, .. } => check.incomplete_groups.len(),
        }
    }
}

/// Outcome of one three-way comparison.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Status {
    /// A and B agree, and the engine (if any) is correct.
    Agree,
    /// A and B agree, but the engine is wrong.
    EngineFailure,
    /// A and B disagree. Blocks the gate until root-caused.
    Critical,
}

impl fmt::Display for Status {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Status::Agree => "AGREE",
            Status::EngineFailure => "ENGINE-FAILURE",
            Status::Critical => "CRITICAL",
        })
    }
}

/// The comparison of one query.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ThreeWay {
    /// Query id.
    pub query_id: String,
    /// Overall status.
    pub status: Status,
    /// Hits from oracle A.
    pub a_hits: usize,
    /// Hits from oracle B.
    pub b_hits: usize,
    /// `missing`: in A, not in B; `extra`: in B, not in A.
    pub oracle_diff: HitDiff,
    /// The engine check, when an engine answer was given.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub engine: Option<EngineCheck>,
    /// How the verdict was reached when no diff was materialized (equal
    /// digests, or oversized truth judged by count and digest only).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
}

/// Compare oracle A, oracle B and (optionally) an engine answer. `k` is the
/// effective k the engine ran with (`None` = exhaustive). A and B must be
/// exhaustive.
pub fn compare(
    query_id: &str,
    a: &HitSet,
    b: &HitSet,
    engine: Option<&HitSet>,
    k: Option<usize>,
) -> ThreeWay {
    let oracle_diff = HitSet::diff(a, b);
    let engine = engine.map(|e| match k {
        None => EngineCheck::Exhaustive {
            diff: HitSet::diff(a, e),
        },
        Some(k) => EngineCheck::TopK {
            k,
            check: HitSet::check_topk(a, e, k),
        },
    });
    let status = if !oracle_diff.is_exact() {
        Status::Critical
    } else if engine.as_ref().is_some_and(|e| !e.passed()) {
        Status::EngineFailure
    } else {
        Status::Agree
    };
    ThreeWay {
        query_id: query_id.to_owned(),
        status,
        a_hits: a.len(),
        b_hits: b.len(),
        oracle_diff,
        engine,
        note: None,
    }
}

/// Totals over many comparisons.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Summary {
    /// Queries compared.
    pub queries: usize,
    /// Queries where everything agreed.
    pub agree: usize,
    /// Queries where the engine was wrong.
    pub engine_failures: usize,
    /// Queries where the oracles disagreed.
    pub critical: usize,
    /// Total engine false negatives (missing hits, or incomplete top-k groups).
    pub engine_false_negatives: usize,
}

impl Summary {
    /// Summarize `results`.
    pub fn of(results: &[ThreeWay]) -> Self {
        let mut s = Summary {
            queries: results.len(),
            ..Summary::default()
        };
        for r in results {
            match r.status {
                Status::Agree => s.agree += 1,
                Status::EngineFailure => s.engine_failures += 1,
                Status::Critical => s.critical += 1,
            }
            s.engine_false_negatives += r.engine.as_ref().map_or(0, EngineCheck::false_negatives);
        }
        s
    }

    /// The worst status seen.
    pub fn worst(&self) -> Status {
        if self.critical > 0 {
            Status::Critical
        } else if self.engine_failures > 0 {
            Status::EngineFailure
        } else {
            Status::Agree
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use lanternfish_core::Hit;

    fn hit(path: &str, line: u64) -> Hit {
        Hit {
            repo: "r".into(),
            ref_name: "refs/heads/main".into(),
            path: path.into(),
            line_number: line,
            line_text: None,
        }
    }

    fn set(h: &[(&str, u64)]) -> HitSet {
        h.iter().map(|&(p, l)| hit(p, l)).collect()
    }

    #[test]
    fn statuses() {
        let a = set(&[("a", 1), ("b", 2)]);
        let r = compare("q", &a, &a.clone(), Some(&a.clone()), None);
        assert_eq!(r.status, Status::Agree);

        let r = compare("q", &a, &a, Some(&set(&[("a", 1)])), None);
        assert_eq!(r.status, Status::EngineFailure);
        assert_eq!(r.engine.as_ref().unwrap().false_negatives(), 1);

        // Oracle disagreement is critical even when the engine matches A.
        let r = compare("q", &a, &set(&[("a", 1)]), Some(&a), None);
        assert_eq!(r.status, Status::Critical);
        assert_eq!(r.oracle_diff.missing.len(), 1);

        // Top-k: one complete group out of two is sound for k=1.
        let r = compare("q", &a, &a, Some(&set(&[("b", 2)])), Some(1));
        assert_eq!(r.status, Status::Agree);
        let r = compare("q", &a, &a, Some(&set(&[("b", 2)])), Some(2));
        assert_eq!(r.status, Status::EngineFailure);

        let s = Summary::of(&[
            compare("1", &a, &a, None, None),
            compare("2", &a, &HitSet::new(), None, None),
        ]);
        assert_eq!((s.agree, s.critical, s.worst()), (1, 1, Status::Critical));
    }
}
