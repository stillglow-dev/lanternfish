//! Summaries of query sets, optionally with measured df over a corpus.

use std::collections::BTreeMap;

use anyhow::Result;
use lanternfish_core::{Manifest, Query, QueryClass};
use serde::Serialize;

use crate::corpus::{self, SampleConfig};

/// Per-class summary of a query set.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct ClassStats {
    /// Queries.
    pub count: usize,
    /// Regex queries.
    pub regex: usize,
    /// Case-insensitive queries.
    pub case_insensitive: usize,
    /// Queries with `k: Some(_)`.
    pub top_k: usize,
    /// Queries with `k: None`.
    pub exhaustive: usize,
    /// Queries with a repo filter.
    pub filtered: usize,
    /// Shortest pattern (bytes).
    pub len_min: usize,
    /// Median pattern length.
    pub len_median: usize,
    /// Longest pattern.
    pub len_max: usize,
    /// Measured df (only with a manifest): min, median, max.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub df: Option<[u64; 3]>,
    /// Measured zero-hit queries (only with a manifest).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub zero_hit: Option<usize>,
}

fn min_med_max<T: Copy + Ord + Default>(mut v: Vec<T>) -> [T; 3] {
    v.sort_unstable();
    match (v.first(), v.last()) {
        (Some(&a), Some(&b)) => [a, v[v.len() / 2], b],
        _ => [T::default(); 3],
    }
}

/// Summarize `queries` by class. With a manifest, also measure each query's
/// exact df (one corpus pass, plus one sampling pass).
pub fn summarize(
    queries: &[Query],
    manifest: Option<&Manifest>,
) -> Result<BTreeMap<QueryClass, ClassStats>> {
    let dfs: Option<Vec<u64>> = match manifest {
        Some(m) => {
            let stats = corpus::sample(
                m,
                &SampleConfig {
                    reservoir: 0,
                    ..SampleConfig::default()
                },
            )?;
            Some(
                corpus::measure(m, &stats, queries)?
                    .into_iter()
                    .map(|x| x.blobs)
                    .collect(),
            )
        }
        None => None,
    };
    let mut by: BTreeMap<QueryClass, Vec<usize>> = BTreeMap::new();
    for (i, q) in queries.iter().enumerate() {
        by.entry(q.class).or_default().push(i);
    }
    let mut out = BTreeMap::new();
    for (class, idx) in by {
        let qs: Vec<&Query> = idx.iter().map(|&i| &queries[i]).collect();
        let [len_min, len_median, len_max] =
            min_med_max(qs.iter().map(|q| q.pattern.len()).collect());
        let mut s = ClassStats {
            count: qs.len(),
            regex: qs.iter().filter(|q| q.is_regex).count(),
            case_insensitive: qs.iter().filter(|q| !q.case_sensitive).count(),
            top_k: qs.iter().filter(|q| q.k.is_some()).count(),
            exhaustive: qs.iter().filter(|q| q.k.is_none()).count(),
            filtered: qs.iter().filter(|q| q.filters.repo.is_some()).count(),
            len_min,
            len_median,
            len_max,
            df: None,
            zero_hit: None,
        };
        if let Some(d) = &dfs {
            let v: Vec<u64> = idx.iter().map(|&i| d[i]).collect();
            s.zero_hit = Some(v.iter().filter(|&&x| x == 0).count());
            s.df = Some(min_med_max(v));
        }
        out.insert(class, s);
    }
    Ok(out)
}
