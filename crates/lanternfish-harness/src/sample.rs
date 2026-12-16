//! Deterministic stratified sampling of a query set
//! (`--sample-per-class N --sample-topk M --seed S`).
//!
//! Within each class, queries are ranked by `BLAKE3(seed || id)` and the
//! first N are kept, so a sample depends only on the seed and the ids, not
//! on file order, and adding queries to a class never reshuffles the others.
//! Top-k mode runs on a **nested** subset: the first M of each class's
//! sample in the same ranking (M ≤ N), so every top-k query also runs
//! exhaustively. Selected queries keep their order in the query file. Truth
//! is computed only for the sample.

use std::collections::{BTreeMap, BTreeSet};

use lanternfish_core::{Query, QueryClass};

/// The sampling in force. The default keeps every query.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Sampling {
    /// Keep at most this many queries per class (`None` = all).
    pub per_class: Option<usize>,
    /// Run top-k mode on at most this many of each class's queries
    /// (`None` = all of them).
    pub topk: Option<usize>,
    /// Seed of the ranking.
    pub seed: u64,
}

fn rank(seed: u64, id: &str) -> [u8; 32] {
    let mut h = blake3::Hasher::new();
    h.update(b"lanternfish-sample-v1\0");
    h.update(&seed.to_le_bytes());
    h.update(id.as_bytes());
    *h.finalize().as_bytes()
}

/// Each class's ids in ranking order.
fn ranked(seed: u64, queries: &[Query]) -> BTreeMap<QueryClass, Vec<&str>> {
    let mut by_class: BTreeMap<QueryClass, Vec<([u8; 32], &str)>> = BTreeMap::new();
    for q in queries {
        by_class
            .entry(q.class)
            .or_default()
            .push((rank(seed, &q.id), q.id.as_str()));
    }
    by_class
        .into_iter()
        .map(|(c, mut v)| {
            v.sort_unstable();
            (c, v.into_iter().map(|(_, id)| id).collect())
        })
        .collect()
}

impl Sampling {
    /// Whether any sampling applies.
    pub fn is_active(&self) -> bool {
        self.per_class.is_some() || self.topk.is_some()
    }

    /// The per-class sample of `queries`, in file order.
    pub fn select(&self, queries: Vec<Query>) -> Vec<Query> {
        let Some(n) = self.per_class else {
            return queries;
        };
        let keep: BTreeSet<String> = ranked(self.seed, &queries)
            .into_values()
            .flat_map(|ids| ids.into_iter().take(n).map(str::to_owned))
            .collect();
        queries
            .into_iter()
            .filter(|q| keep.contains(&q.id))
            .collect()
    }

    /// The ids that also run top-k mode (`None` = all of `queries`): the
    /// first `topk` of each class in the ranking that [`Sampling::select`]
    /// used, so the subset is nested in the sample.
    pub fn topk_subset(&self, queries: &[Query]) -> Option<BTreeSet<String>> {
        let m = self.topk?;
        Some(
            ranked(self.seed, queries)
                .into_values()
                .flat_map(|ids| ids.into_iter().take(m).map(str::to_owned))
                .collect(),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn q(id: &str, class: QueryClass) -> Query {
        Query {
            id: id.into(),
            class,
            pattern: "x".into(),
            is_regex: false,
            case_sensitive: true,
            filters: Default::default(),
            k: None,
        }
    }

    fn set() -> Vec<Query> {
        (0..60)
            .map(|i| {
                let c = [QueryClass::C1, QueryClass::C3, QueryClass::C7][i % 3];
                q(&format!("{c}-dev-{i:06}"), c)
            })
            .collect()
    }

    #[test]
    fn stratified_deterministic_and_nested() {
        let s = Sampling {
            per_class: Some(4),
            topk: Some(2),
            seed: 7,
        };
        let a = s.select(set());
        assert_eq!(a.len(), 12);
        for c in [QueryClass::C1, QueryClass::C3, QueryClass::C7] {
            assert_eq!(a.iter().filter(|q| q.class == c).count(), 4);
        }
        // File order is kept.
        let pos: Vec<usize> = a
            .iter()
            .map(|x| set().iter().position(|y| y.id == x.id).unwrap())
            .collect();
        assert!(pos.windows(2).all(|w| w[0] < w[1]));
        // Same seed, same sample, whatever the input order.
        let mut rev = set();
        rev.reverse();
        let mut b: Vec<String> = s.select(rev).into_iter().map(|q| q.id).collect();
        let mut ids: Vec<String> = a.iter().map(|q| q.id.clone()).collect();
        b.sort();
        ids.sort();
        assert_eq!(ids, b);
        // Another seed, another sample.
        let other: Vec<String> = Sampling { seed: 8, ..s }
            .select(set())
            .into_iter()
            .map(|q| q.id)
            .collect();
        assert_ne!(ids, {
            let mut o = other;
            o.sort();
            o
        });
        // Top-k: 2 per class, all inside the sample.
        let t = s.topk_subset(&a).unwrap();
        assert_eq!(t.len(), 6);
        assert!(t.iter().all(|id| ids.contains(id)));
        // Adding queries to one class does not reshuffle another.
        let mut more = set();
        more.push(q("C1-dev-999999", QueryClass::C1));
        let c3 = |v: &[Query]| -> Vec<String> {
            v.iter()
                .filter(|q| q.class == QueryClass::C3)
                .map(|q| q.id.clone())
                .collect()
        };
        assert_eq!(c3(&s.select(more)), c3(&a));
    }

    #[test]
    fn defaults_keep_everything() {
        let s = Sampling::default();
        assert!(!s.is_active());
        assert_eq!(s.select(set()).len(), 60);
        assert!(s.topk_subset(&set()).is_none());
        let big = Sampling {
            per_class: Some(1000),
            ..s
        };
        assert_eq!(big.select(set()).len(), 60);
    }
}
