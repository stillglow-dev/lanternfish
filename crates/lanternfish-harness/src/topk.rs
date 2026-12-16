//! Turning an exhaustive answer into a top-k answer.
//!
//! Adapters whose backend has no notion of k (the rg adapter, the stub)
//! compute every hit and then keep the first `k` `(repo, ref, path)` groups,
//! in canonical order, with all of their lines (contract §2 engine
//! semantics, D1 `collapse=none`).

use std::collections::BTreeSet;

use lanternfish_core::{
    GroupKey, Hit, HitSet, SearchOpts, SearchResult, SearchStats, TruncationReason,
};

/// Keep every line of the first `k` groups of `hits` (canonical order).
///
/// Returns the kept hits and whether that is everything (`true` when there
/// were at most `k` groups).
pub fn first_k_groups(hits: &HitSet, k: usize) -> (Vec<Hit>, bool) {
    let mut kept: BTreeSet<GroupKey> = BTreeSet::new();
    let mut out = Vec::new();
    let mut complete = true;
    for hit in hits.iter() {
        let g = hit.key().group();
        if !kept.contains(&g) {
            if kept.len() == k {
                complete = false;
                // Hits are in canonical order, so every later hit belongs to
                // a later group; nothing more to keep.
                break;
            }
            kept.insert(g);
        }
        out.push(hit);
    }
    (out, complete)
}

/// Build the [`SearchResult`] for an exhaustively computed `hits`, applying
/// the effective k of `opts` for `query`.
pub fn result_from_exhaustive(
    hits: HitSet,
    query: &lanternfish_core::Query,
    opts: &SearchOpts,
    stats: SearchStats,
) -> SearchResult {
    match opts.effective_k(query) {
        None => SearchResult::complete(hits.to_vec(), stats),
        Some(k) => {
            let (kept, complete) = first_k_groups(&hits, k);
            if complete {
                SearchResult::complete(kept, stats)
            } else {
                SearchResult::truncated(kept, TruncationReason::KLimit, stats)
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hit(path: &str, line: u64) -> Hit {
        Hit {
            repo: "r".into(),
            ref_name: "refs/heads/main".into(),
            path: path.into(),
            line_number: line,
            line_text: None,
        }
    }

    #[test]
    fn keeps_whole_groups() {
        let set: HitSet = [hit("a", 1), hit("a", 5), hit("b", 2), hit("c", 3)]
            .into_iter()
            .collect();
        let (kept, complete) = first_k_groups(&set, 2);
        assert!(!complete);
        assert_eq!(kept.len(), 3);
        let check = HitSet::check_topk(&set, &kept.into_iter().collect(), 2);
        assert!(check.is_sound(), "{check:?}");

        let (all, complete) = first_k_groups(&set, 3);
        assert!(complete);
        assert_eq!(all.len(), 4);
    }

    #[test]
    fn zero_k_and_empty() {
        let set: HitSet = [hit("a", 1)].into_iter().collect();
        let (kept, complete) = first_k_groups(&set, 0);
        assert!(kept.is_empty());
        assert!(!complete);
        let (kept, complete) = first_k_groups(&HitSet::new(), 0);
        assert!(kept.is_empty());
        assert!(complete);
    }
}
