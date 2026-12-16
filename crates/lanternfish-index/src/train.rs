//! Training a sparse-gram pair-weight table (design note section 8.2).
//!
//! Deterministic: the same manifests and options give a byte-identical
//! table. Steps:
//!
//! 1. Walk the training manifest with [`lanternfish_core::walk_manifest`] (same
//!    skip rules, binary check and size limit as indexing). Each unique blob
//!    counts once, attributed to the first repo it is read from.
//! 2. Drop every blob that occurs in an evaluation manifest
//!    ([`eval_blobs`]: tree listings only, no content read).
//! 3. Count every adjacent folded byte pair within lines (pairs containing
//!    `\n` are never counted, as no gram contains one).
//! 4. Cap each repo at `repo_cap` of the raw pair total: a repo over the cap
//!    has its counts scaled down by `cap / repo_total` (integer arithmetic).
//! 5. Rank pairs by (count descending, `fmix64(pair)` ascending): the most
//!    common pair gets weight 0, the rarest (or never seen) the highest.
//!    Rare pairs bracket grams, as in the published descriptions.

use std::collections::{BTreeMap, HashSet};

use anyhow::{Context, Result, ensure};
use lanternfish_core::walk::ref_occurrences;
use lanternfish_core::{BlobKey, GitRepo, Manifest, walk_manifest};
use serde::Serialize;

use crate::fold::fold_byte;
use crate::sparse::{N_PAIRS, WeightTable, fmix64};

/// Version of the trainer, recorded in the table provenance.
pub const TRAINER_VERSION: &str = "lanternfish-sparse-train-1";

/// Training options.
#[derive(Debug, Clone)]
pub struct TrainOpts {
    /// Largest share of the raw pair total a single repo may contribute.
    pub repo_cap: f64,
    /// Blobs to exclude (evaluation-tier blobs).
    pub exclude: HashSet<BlobKey>,
    /// Fingerprints of the manifests `exclude` was computed from.
    pub excluded_manifests: Vec<String>,
}

impl Default for TrainOpts {
    fn default() -> Self {
        TrainOpts {
            repo_cap: 0.10,
            exclude: HashSet::new(),
            excluded_manifests: Vec::new(),
        }
    }
}

/// Per-repo statistics of a training run.
#[derive(Debug, Clone, Default, Serialize, PartialEq, Eq)]
pub struct RepoReport {
    /// Unique blobs counted.
    pub blobs: u64,
    /// Bytes of those blobs.
    pub bytes: u64,
    /// Raw pairs counted.
    pub pairs: u64,
    /// Pairs after the per-repo cap.
    pub capped_pairs: u64,
}

/// What a training run saw (recorded as the table's provenance).
#[derive(Debug, Clone, Serialize, PartialEq)]
pub struct TrainReport {
    /// [`TRAINER_VERSION`].
    pub trainer: String,
    /// Tier of the training manifest.
    pub tier: String,
    /// [`crate::manifest_fingerprint`] of the training manifest.
    pub manifest_fingerprint: String,
    /// Fingerprints of the evaluation manifests whose blobs were excluded.
    pub excluded_manifests: Vec<String>,
    /// Size of the exclusion set.
    pub exclusion_set_blobs: u64,
    /// Training blobs dropped because they are in the exclusion set.
    pub excluded_blobs: u64,
    /// Bytes of the dropped blobs.
    pub excluded_bytes: u64,
    /// The per-repo cap.
    pub repo_cap: f64,
    /// Blobs counted.
    pub blobs: u64,
    /// Bytes counted.
    pub bytes: u64,
    /// Raw pairs counted.
    pub pairs: u64,
    /// Distinct pairs seen at least once.
    pub distinct_pairs: u64,
    /// Per repo, by repo id.
    pub repos: BTreeMap<String, RepoReport>,
}

/// Every blob that occurs in `manifest` (tree listings only, no content).
pub fn eval_blobs(manifest: &Manifest) -> Result<HashSet<BlobKey>> {
    let mut out = HashSet::new();
    for repo in &manifest.repos {
        let git = GitRepo::open(&repo.mirror_path)
            .with_context(|| format!("opening mirror of {}", repo.repo_id))?;
        for rf in &repo.refs {
            for occ in ref_occurrences(&git, repo, rf)? {
                out.insert(occ.blob);
            }
        }
    }
    Ok(out)
}

/// Count folded within-line byte pairs of `content` into `counts`.
pub fn count_pairs(content: &[u8], counts: &mut [u64]) -> u64 {
    let mut n = 0u64;
    let mut prev: Option<u8> = None;
    for &raw in content {
        let b = fold_byte(raw);
        if b == b'\n' {
            prev = None;
            continue;
        }
        if let Some(a) = prev {
            counts[(usize::from(a) << 8) | usize::from(b)] += 1;
            n += 1;
        }
        prev = Some(b);
    }
    n
}

/// Combine per-repo counts under the cap and rank them (steps 4 and 5).
pub fn rank(per_repo: &[Vec<u64>], repo_cap: f64) -> Vec<u16> {
    let totals: Vec<u64> = per_repo.iter().map(|c| c.iter().sum()).collect();
    let total: u64 = totals.iter().sum();
    // Truncating is deterministic; the cap only needs to be approximate.
    let cap = ((total as f64) * repo_cap.clamp(0.0, 1.0)) as u128;
    let mut combined = vec![0u128; N_PAIRS];
    for (counts, &t) in per_repo.iter().zip(&totals) {
        for (acc, &c) in combined.iter_mut().zip(counts) {
            *acc += if t as u128 > cap && t > 0 {
                u128::from(c) * cap / u128::from(t)
            } else {
                u128::from(c)
            };
        }
    }
    let mut order: Vec<usize> = (0..N_PAIRS).collect();
    order.sort_unstable_by(|&a, &b| {
        combined[b]
            .cmp(&combined[a])
            .then(fmix64(a as u64).cmp(&fmix64(b as u64)))
            .then(a.cmp(&b))
    });
    let mut ranks = vec![0u16; N_PAIRS];
    for (r, &p) in order.iter().enumerate() {
        ranks[p] = r as u16;
    }
    ranks
}

/// Train a table on `manifest`.
pub fn train(manifest: &Manifest, opts: &TrainOpts) -> Result<(WeightTable, TrainReport)> {
    ensure!(
        (0.0..=1.0).contains(&opts.repo_cap) && opts.repo_cap > 0.0,
        "repo cap must be in (0, 1], got {}",
        opts.repo_cap
    );
    let mut repo_idx: BTreeMap<String, usize> = BTreeMap::new();
    let mut per_repo: Vec<Vec<u64>> = Vec::new();
    let mut report = TrainReport {
        trainer: TRAINER_VERSION.into(),
        tier: manifest.tier.clone(),
        manifest_fingerprint: crate::manifest_fingerprint(manifest),
        excluded_manifests: opts.excluded_manifests.clone(),
        exclusion_set_blobs: opts.exclude.len() as u64,
        excluded_blobs: 0,
        excluded_bytes: 0,
        repo_cap: opts.repo_cap,
        blobs: 0,
        bytes: 0,
        pairs: 0,
        distinct_pairs: 0,
        repos: BTreeMap::new(),
    };
    for r in &manifest.repos {
        let i = per_repo.len();
        repo_idx.insert(r.repo_id.clone(), i);
        per_repo.push(vec![0u64; N_PAIRS]);
        report
            .repos
            .insert(r.repo_id.clone(), RepoReport::default());
    }
    // Training reads the evaluation corpus under the frozen D2 rules.
    walk_manifest(manifest, &lanternfish_core::SkipRules::LEGACY_D2, |item| {
        let Some(content) = item.content else {
            return Ok(());
        };
        if opts.exclude.contains(&item.occ.blob) {
            report.excluded_blobs += 1;
            report.excluded_bytes += content.len() as u64;
            return Ok(());
        }
        let i = *repo_idx
            .get(&item.occ.repo_id)
            .context("walk yielded an unknown repo")?;
        let n = count_pairs(content, &mut per_repo[i]);
        let rr = report
            .repos
            .get_mut(&item.occ.repo_id)
            .context("unknown repo")?;
        rr.blobs += 1;
        rr.bytes += content.len() as u64;
        rr.pairs += n;
        report.blobs += 1;
        report.bytes += content.len() as u64;
        report.pairs += n;
        Ok(())
    })
    .context("walking training manifest")?;
    let ranks = rank(&per_repo, opts.repo_cap);
    let total = report.pairs;
    let cap = ((total as f64) * opts.repo_cap) as u128;
    for (id, i) in &repo_idx {
        let t: u64 = per_repo[*i].iter().sum();
        let capped = if t as u128 > cap && t > 0 {
            cap as u64
        } else {
            t
        };
        if let Some(rr) = report.repos.get_mut(id) {
            rr.capped_pairs = capped;
        }
    }
    report.distinct_pairs = (0..N_PAIRS)
        .filter(|&p| per_repo.iter().any(|c| c[p] > 0))
        .count() as u64;
    let prov = serde_json::to_string(&report).context("encoding provenance")?;
    Ok((WeightTable::from_ranks(ranks, prov)?, report))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pairs_fold_and_skip_newlines() {
        let mut c = vec![0u64; N_PAIRS];
        let n = count_pairs(b"Ab\nab\r\nX", &mut c);
        // "ab", "ab", "b\r" (the "\r\n" and "\nx" pairs are not counted).
        assert_eq!(n, 3);
        assert_eq!(c[(usize::from(b'a') << 8) | usize::from(b'b')], 2);
        assert_eq!(c[(usize::from(b'b') << 8) | usize::from(b'\r')], 1);
    }

    #[test]
    fn rank_is_a_deterministic_permutation_with_cap() {
        let repo = |pair: usize, n: u64| {
            let mut c = vec![0u64; N_PAIRS];
            c[pair] = n;
            c
        };
        // Repo a has pair 1 x1000; repos b and c have pair 2 x300 each.
        let counts = [repo(1, 1000), repo(2, 300), repo(2, 300), repo(3, 5)];
        let open = rank(&counts, 1.0);
        assert_eq!((open[1], open[2], open[3]), (0, 1, 2));
        WeightTable::from_ranks(open.clone(), "").unwrap();
        assert_eq!(open, rank(&counts, 1.0), "deterministic");
        // Capping each repo at 25% (~401 pairs) scales a down below b + c.
        let capped = rank(&counts, 0.25);
        assert_eq!((capped[2], capped[1], capped[3]), (0, 1, 2));
        // Unseen pairs are ranked after seen ones, by the hash tiebreak.
        assert!(
            open.iter()
                .enumerate()
                .all(|(p, &r)| [1, 2, 3].contains(&p) || r >= 3)
        );
    }
}
