//! The dedup report: how much of the per-ref corpus is shared, within a repo
//! across refs and across repos (forks and vendored copies), and how much
//! unique indexable text remains after the shared skip rules.
//!
//! Everything is computed from [`lanternfish_core::walk_manifest`], so the
//! numbers use exactly the bytes and verdicts that every oracle and engine
//! sees.
//!
//! Cross-repo savings for a blob present in `n > 1` repos are
//! `(n - 1) × size`, attributed to exactly one bucket, checked in order:
//! - **fork**: every repo holding it is in the same fork cluster;
//! - **vendored**: at least one occurrence is under a vendored path;
//! - **other**: anything else (shared generated files, licenses, ...).

use std::collections::{BTreeMap, HashMap, HashSet};
use std::fmt::Write as _;

use anyhow::{Context, Result};
use lanternfish_core::git::GitRepo;
use lanternfish_core::{BlobKey, EntryMode, HashAlgo, Manifest, walk_manifest};
use serde::Serialize;

use crate::mirror::read_marker;

/// Path components that mark vendored or third-party code.
pub const VENDORED_DIRS: &[&str] = &[
    "vendor",
    "third_party",
    "third-party",
    "thirdparty",
    "3rdparty",
    "node_modules",
    "external",
    "extern",
    "deps",
    "bundled",
];

/// Whether a path is under a vendored directory.
pub fn is_vendored(path: &str) -> bool {
    let mut comps: Vec<&str> = path.split('/').collect();
    comps.pop(); // the file name itself never counts
    comps
        .iter()
        .any(|c| VENDORED_DIRS.contains(&c.to_ascii_lowercase().as_str()))
}

/// Per-repo metadata from the tier file.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RepoMeta {
    /// Primary language.
    pub lang: String,
    /// Fork cluster, if any.
    pub cluster: Option<String>,
}

/// Savings split by bucket.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize)]
pub struct Savings {
    /// Same fork cluster.
    pub fork: u64,
    /// Vendored paths.
    pub vendored: u64,
    /// Everything else.
    pub other: u64,
}

impl Savings {
    /// Sum of all buckets.
    pub fn total(&self) -> u64 {
        self.fork + self.vendored + self.other
    }
}

/// Zoekt indexes at most this many branches per repo (`-branches`), so the
/// within-repo dedup it can achieve is computed over `REF_CAP` refs per
/// repo, chosen by the manifest's selection priority
/// ([`crate::refs::select_all_refs`]: default branch, release branches,
/// version tags, newest first, then other refs by name).
pub const REF_CAP: usize = 64;

/// Within-repo dedup restricted to each repo's first [`REF_CAP`] refs, and
/// what the refs beyond the cap add (strategy P0.1).
#[derive(Debug, Clone, Default, PartialEq, Serialize)]
pub struct RefCap {
    /// The cap ([`REF_CAP`]).
    pub cap: u64,
    /// Repos with more than `cap` refs in the manifest.
    pub repos_over_cap: u64,
    /// Refs beyond the cap, Σ over repos.
    pub refs_beyond_cap: u64,
    /// Per-ref bytes of the first `cap` refs of each repo.
    pub per_ref_bytes: u64,
    /// Σ over repos of the unique blob bytes in the first `cap` refs.
    pub repo_unique_bytes: u64,
    /// The same, indexable text only.
    pub repo_unique_indexable_bytes: u64,
    /// `per_ref_bytes / repo_unique_bytes`: the within-repo dedup a
    /// `cap`-ref index can achieve.
    pub within_repo_ratio: f64,
    /// Per-ref bytes of the refs beyond the cap (content a `cap`-ref index
    /// cannot serve at all).
    pub beyond_cap_per_ref_bytes: u64,
    /// Unique bytes held only by refs beyond the cap (Σ repos): what indexing every
    /// ref adds on top of the capped index.
    pub beyond_cap_unique_bytes: u64,
    /// The same, indexable text only.
    pub beyond_cap_unique_indexable_bytes: u64,
}

/// Corpus-wide totals.
#[derive(Debug, Clone, Default, PartialEq, Serialize)]
pub struct Totals {
    /// Repos walked.
    pub repos: u64,
    /// Refs walked.
    pub refs: u64,
    /// Tree entries (occurrences), every mode.
    pub occurrences: u64,
    /// Occurrences with an `Index` verdict.
    pub indexed_occurrences: u64,
    /// Sum of blob sizes over all occurrences (per-ref basis; gitlinks 0).
    pub per_ref_bytes: u64,
    /// Sum of sizes over `Index` occurrences (per-ref indexable text).
    pub per_ref_indexable_bytes: u64,
    /// Σ over repos of that repo's unique blob bytes (within-repo dedup only).
    pub repo_unique_bytes: u64,
    /// Σ over repos of that repo's unique indexable bytes.
    pub repo_unique_indexable_bytes: u64,
    /// Unique blobs corpus-wide (excluding gitlinks).
    pub unique_blobs: u64,
    /// Unique blob bytes corpus-wide.
    pub unique_blob_bytes: u64,
    /// Unique `Index` blobs (== walk `unique_blobs`).
    pub indexable_unique_blobs: u64,
    /// Unique indexable text bytes (== walk `content_bytes`).
    pub indexable_unique_bytes: u64,
    /// Within-repo dedup ratio: `per_ref_bytes / repo_unique_bytes`.
    pub within_repo_ratio: f64,
    /// Overall dedup ratio: `per_ref_bytes / unique_blob_bytes`.
    pub overall_ratio: f64,
    /// Overall ratio on indexable text only.
    pub indexable_overall_ratio: f64,
    /// Cross-repo savings, all blobs.
    pub cross_repo_savings: Savings,
    /// Cross-repo savings, indexable blobs only.
    pub cross_repo_indexable_savings: Savings,
}

/// One row per repo.
#[derive(Debug, Clone, Default, PartialEq, Serialize)]
pub struct RepoRow {
    /// Repo id.
    pub repo_id: String,
    /// Language (from the tier file).
    pub lang: String,
    /// Fork cluster.
    pub cluster: Option<String>,
    /// Refs in the manifest.
    pub refs_selected: u64,
    /// Heads + tags in the mirror.
    pub refs_available: Option<u64>,
    /// Occurrences.
    pub occurrences: u64,
    /// Per-ref bytes.
    pub per_ref_bytes: u64,
    /// Unique blob bytes within this repo.
    pub unique_bytes: u64,
    /// Unique indexable bytes within this repo.
    pub unique_indexable_bytes: u64,
    /// `per_ref_bytes / unique_bytes`.
    pub within_repo_ratio: f64,
    /// Mirror object bytes on disk (from the mirror marker).
    pub mirror_bytes: Option<u64>,
    /// Refs beyond [`REF_CAP`] in the manifest.
    pub refs_beyond_cap: u64,
    /// Per-ref bytes of the first [`REF_CAP`] refs.
    pub per_ref_bytes_capped: u64,
    /// Unique blob bytes within the first [`REF_CAP`] refs.
    pub unique_bytes_capped: u64,
    /// Unique indexable bytes within the first [`REF_CAP`] refs.
    pub unique_indexable_bytes_capped: u64,
}

/// Catalog sizing inputs (strategy P0.1).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct CatalogSizing {
    /// Unique tree object ids (root trees included).
    pub unique_tree_oids: u64,
    /// Unique path strings.
    pub unique_paths: u64,
    /// Unique (path, blob) pairs.
    pub unique_path_blob_pairs: u64,
    /// (ref, path) entries before subtree sharing (== occurrences).
    pub ref_path_entries: u64,
}

/// The whole report.
#[derive(Debug, Clone, Default, PartialEq, Serialize)]
pub struct DedupReport {
    /// Tier name.
    pub tier: String,
    /// Totals.
    pub totals: Totals,
    /// Skipped occurrences by reason.
    pub skipped: BTreeMap<String, u64>,
    /// Catalog sizing inputs.
    pub catalog: CatalogSizing,
    /// Within-repo dedup at the [`REF_CAP`]-ref cap.
    pub ref_cap: RefCap,
    /// Per-repo rows, in manifest order.
    pub repos: Vec<RepoRow>,
    /// Σ mirror bytes over repos that have a marker.
    pub mirror_bytes_total: u64,
}

const NO_CLUSTER: u32 = u32::MAX;
const MIXED: u32 = u32::MAX - 1;

#[derive(Debug, Clone, Copy)]
struct BlobAgg {
    size: u64,
    repos: u32,
    last_repo: u32,
    cluster: u32,
    vendored: bool,
    indexable: bool,
}

type Key = [u8; 33];

fn compact(key: &BlobKey) -> Key {
    let mut k = [0u8; 33];
    k[0] = match key.algo() {
        HashAlgo::Sha1 => 1,
        HashAlgo::Sha256 => 2,
    };
    for (i, pair) in key.oid().as_bytes().chunks(2).enumerate() {
        let hex = |b: u8| match b {
            b'0'..=b'9' => b - b'0',
            _ => b - b'a' + 10,
        };
        k[1 + i] = (hex(pair[0]) << 4) | hex(pair[1]);
    }
    k
}

/// Compute the dedup report for a manifest.
///
/// `meta` maps repo ids to tier metadata (missing repos get defaults).
/// When `count_trees` is set, every ref's tree is listed once more to count
/// unique tree object ids.
pub fn compute(
    manifest: &Manifest,
    meta: &BTreeMap<String, RepoMeta>,
    count_trees: bool,
) -> Result<DedupReport> {
    compute_with_cap(manifest, meta, count_trees, REF_CAP)
}

/// [`compute`] with the per-repo ref cap of [`RefCap`] set to `cap`
/// instead of [`REF_CAP`] (tests use small caps).
pub fn compute_with_cap(
    manifest: &Manifest,
    meta: &BTreeMap<String, RepoMeta>,
    count_trees: bool,
    cap: usize,
) -> Result<DedupReport> {
    let mut cluster_ids: HashMap<String, u32> = HashMap::new();
    let repo_cluster: Vec<u32> = manifest
        .repos
        .iter()
        .map(|r| {
            meta.get(&r.repo_id)
                .and_then(|m| m.cluster.clone())
                .map_or(NO_CLUSTER, |c| {
                    let n = cluster_ids.len() as u32;
                    *cluster_ids.entry(c).or_insert(n)
                })
        })
        .collect();
    let repo_index: HashMap<&str, u32> = manifest
        .repos
        .iter()
        .enumerate()
        .map(|(i, r)| (r.repo_id.as_str(), i as u32))
        .collect();

    let mut blobs: HashMap<Key, BlobAgg> = HashMap::new();
    let mut paths: HashMap<String, u32> = HashMap::new();
    let mut pairs: HashSet<(u32, Key)> = HashSet::new();
    let mut rows: Vec<RepoRow> = manifest
        .repos
        .iter()
        .map(|r| {
            let m = meta.get(&r.repo_id).cloned().unwrap_or_default();
            RepoRow {
                repo_id: r.repo_id.clone(),
                lang: m.lang,
                cluster: m.cluster,
                refs_selected: r.refs.len() as u64,
                ..RepoRow::default()
            }
        })
        .collect();
    let mut totals = Totals::default();
    let mut cur_repo = u32::MAX;
    let mut repo_seen: HashSet<Key> = HashSet::new();
    // The refs inside the cap, per repo: the manifest's own selection
    // priority (default branch, release branches, version tags, newest
    // first; then other refs by name). The walk visits refs by name, so
    // capped uniqueness is tracked in a set of its own.
    let in_cap: Vec<HashSet<String>> = manifest
        .repos
        .iter()
        .map(|r| {
            crate::refs::select_all_refs(&r.refs, &r.default_branch, cap)
                .into_iter()
                .map(|e| e.name)
                .collect()
        })
        .collect();
    let mut repo_seen_capped: HashSet<Key> = HashSet::new();

    let stats = walk_manifest(manifest, &lanternfish_core::SkipRules::LEGACY_D2, |item| {
        let occ = item.occ;
        let ri = *repo_index
            .get(occ.repo_id.as_str())
            .context("occurrence for an unknown repo")?;
        if ri != cur_repo {
            cur_repo = ri;
            repo_seen.clear();
            repo_seen_capped.clear();
        }
        let capped = in_cap[ri as usize].contains(&occ.ref_name);
        let row = &mut rows[ri as usize];
        row.occurrences += 1;
        if occ.mode == EntryMode::Gitlink {
            return Ok(());
        }
        let key = compact(&occ.blob);
        let indexed = item.verdict.is_indexed();
        totals.per_ref_bytes += occ.size;
        row.per_ref_bytes += occ.size;
        if capped {
            row.per_ref_bytes_capped += occ.size;
        }
        if indexed {
            totals.per_ref_indexable_bytes += occ.size;
        }
        let vendored = is_vendored(&occ.path);
        let agg = blobs.entry(key).or_insert(BlobAgg {
            size: occ.size,
            repos: 0,
            last_repo: u32::MAX,
            cluster: NO_CLUSTER,
            vendored: false,
            indexable: false,
        });
        agg.vendored |= vendored;
        agg.indexable |= indexed;
        if agg.last_repo != ri {
            agg.last_repo = ri;
            agg.repos += 1;
            let c = repo_cluster[ri as usize];
            agg.cluster = if agg.repos == 1 {
                c
            } else if c == NO_CLUSTER || c != agg.cluster {
                MIXED
            } else {
                agg.cluster
            };
        }
        if repo_seen.insert(key) {
            row.unique_bytes += occ.size;
            if indexed {
                row.unique_indexable_bytes += occ.size;
            }
        }
        if capped && repo_seen_capped.insert(key) {
            row.unique_bytes_capped += occ.size;
            if indexed {
                row.unique_indexable_bytes_capped += occ.size;
            }
        }
        let next = paths.len() as u32;
        let pid = match paths.get(occ.path.as_str()) {
            Some(&id) => id,
            None => {
                paths.insert(occ.path.clone(), next);
                next
            }
        };
        pairs.insert((pid, key));
        Ok(())
    })?;

    for agg in blobs.values() {
        totals.unique_blobs += 1;
        totals.unique_blob_bytes += agg.size;
        if agg.repos > 1 {
            let saved = u64::from(agg.repos - 1) * agg.size;
            let bucket = |s: &mut Savings| {
                if agg.cluster != MIXED && agg.cluster != NO_CLUSTER {
                    s.fork += saved;
                } else if agg.vendored {
                    s.vendored += saved;
                } else {
                    s.other += saved;
                }
            };
            bucket(&mut totals.cross_repo_savings);
            if agg.indexable {
                bucket(&mut totals.cross_repo_indexable_savings);
            }
        }
    }
    totals.repos = stats.repos;
    totals.refs = stats.refs;
    totals.occurrences = stats.occurrences;
    totals.indexed_occurrences = stats.indexed_occurrences;
    totals.indexable_unique_blobs = stats.unique_blobs;
    totals.indexable_unique_bytes = stats.content_bytes;
    let ratio = |a: u64, b: u64| if b == 0 { 0.0 } else { a as f64 / b as f64 };
    let mut mirror_total = 0;
    for (row, repo) in rows.iter_mut().zip(&manifest.repos) {
        totals.repo_unique_bytes += row.unique_bytes;
        totals.repo_unique_indexable_bytes += row.unique_indexable_bytes;
        row.within_repo_ratio = ratio(row.per_ref_bytes, row.unique_bytes);
        if let Some(rec) = read_marker(&repo.mirror_path)? {
            row.mirror_bytes = rec.object_bytes;
            row.refs_available = rec.refs;
            mirror_total += rec.object_bytes.unwrap_or(0);
        }
    }
    let mut ref_cap = RefCap {
        cap: cap as u64,
        ..RefCap::default()
    };
    for row in &mut rows {
        row.refs_beyond_cap = row.refs_selected.saturating_sub(cap as u64);
        ref_cap.repos_over_cap += u64::from(row.refs_beyond_cap > 0);
        ref_cap.refs_beyond_cap += row.refs_beyond_cap;
        ref_cap.per_ref_bytes += row.per_ref_bytes_capped;
        ref_cap.repo_unique_bytes += row.unique_bytes_capped;
        ref_cap.repo_unique_indexable_bytes += row.unique_indexable_bytes_capped;
        ref_cap.beyond_cap_per_ref_bytes += row.per_ref_bytes - row.per_ref_bytes_capped;
        ref_cap.beyond_cap_unique_bytes += row.unique_bytes - row.unique_bytes_capped;
        ref_cap.beyond_cap_unique_indexable_bytes +=
            row.unique_indexable_bytes - row.unique_indexable_bytes_capped;
    }
    ref_cap.within_repo_ratio = ratio(ref_cap.per_ref_bytes, ref_cap.repo_unique_bytes);
    totals.within_repo_ratio = ratio(totals.per_ref_bytes, totals.repo_unique_bytes);
    totals.overall_ratio = ratio(totals.per_ref_bytes, totals.unique_blob_bytes);
    totals.indexable_overall_ratio = ratio(
        totals.per_ref_indexable_bytes,
        totals.indexable_unique_bytes,
    );

    let unique_tree_oids = if count_trees {
        count_unique_trees(manifest)?
    } else {
        0
    };
    Ok(DedupReport {
        tier: manifest.tier.clone(),
        totals,
        skipped: stats
            .skipped
            .iter()
            .map(|(k, v)| (k.as_str().to_string(), *v))
            .collect(),
        catalog: CatalogSizing {
            unique_tree_oids,
            unique_paths: paths.len() as u64,
            unique_path_blob_pairs: pairs.len() as u64,
            ref_path_entries: stats.occurrences,
        },
        ref_cap,
        repos: rows,
        mirror_bytes_total: mirror_total,
    })
}

fn count_unique_trees(manifest: &Manifest) -> Result<u64> {
    let mut trees: HashSet<Key> = HashSet::new();
    for repo in &manifest.repos {
        let git = GitRepo::open(&repo.mirror_path)?;
        for rf in &repo.refs {
            trees.insert(compact(&BlobKey::new(repo.hash_algo, &rf.root_tree)?));
            let mut cmd = git.command();
            cmd.args([
                "ls-tree",
                "-r",
                "-t",
                "-l",
                "-z",
                "--full-tree",
                &rf.root_tree,
            ]);
            let out = cmd
                .stderr(std::process::Stdio::piped())
                .output()
                .context("spawning git ls-tree")?;
            if !out.status.success() {
                anyhow::bail!(
                    "{}: ls-tree {} failed: {}",
                    repo.repo_id,
                    rf.root_tree,
                    String::from_utf8_lossy(&out.stderr).trim()
                );
            }
            for e in lanternfish_core::git::parse_ls_tree(&out.stdout)? {
                if e.mode == EntryMode::Tree {
                    trees.insert(compact(&BlobKey::new(repo.hash_algo, &e.oid)?));
                }
            }
        }
    }
    Ok(trees.len() as u64)
}

/// Human-readable bytes (binary units).
pub fn human_bytes(n: u64) -> String {
    const UNITS: [&str; 5] = ["B", "KiB", "MiB", "GiB", "TiB"];
    let mut v = n as f64;
    let mut u = 0;
    while v >= 1024.0 && u + 1 < UNITS.len() {
        v /= 1024.0;
        u += 1;
    }
    if u == 0 {
        format!("{n} B")
    } else {
        format!("{v:.2} {}", UNITS[u])
    }
}

impl DedupReport {
    /// Render as Markdown.
    pub fn to_markdown(&self, generated_at: &str) -> String {
        let t = &self.totals;
        let h = human_bytes;
        let mut s = String::new();
        let _ = writeln!(s, "# Dedup report: {}\n", self.tier);
        let _ = writeln!(
            s,
            "Generated {generated_at} UTC. {} repos, {} refs, {} occurrences.\n",
            t.repos, t.refs, t.occurrences
        );
        let _ = writeln!(s, "## Totals\n");
        let _ = writeln!(
            s,
            "| Metric | All blobs | Indexable text |\n|---|---:|---:|"
        );
        let rows = [
            (
                "Per-ref bytes",
                h(t.per_ref_bytes),
                h(t.per_ref_indexable_bytes),
            ),
            (
                "Within-repo unique bytes (Σ repos)",
                h(t.repo_unique_bytes),
                h(t.repo_unique_indexable_bytes),
            ),
            (
                "Corpus-wide unique bytes",
                h(t.unique_blob_bytes),
                h(t.indexable_unique_bytes),
            ),
            (
                "Unique blobs",
                t.unique_blobs.to_string(),
                t.indexable_unique_blobs.to_string(),
            ),
            (
                "Within-repo dedup ratio",
                format!("{:.2}x", t.within_repo_ratio),
                format!(
                    "{:.2}x",
                    if t.repo_unique_indexable_bytes == 0 {
                        0.0
                    } else {
                        t.per_ref_indexable_bytes as f64 / t.repo_unique_indexable_bytes as f64
                    }
                ),
            ),
            (
                "Overall dedup ratio",
                format!("{:.2}x", t.overall_ratio),
                format!("{:.2}x", t.indexable_overall_ratio),
            ),
            (
                "Cross-repo savings: fork clusters",
                h(t.cross_repo_savings.fork),
                h(t.cross_repo_indexable_savings.fork),
            ),
            (
                "Cross-repo savings: vendored",
                h(t.cross_repo_savings.vendored),
                h(t.cross_repo_indexable_savings.vendored),
            ),
            (
                "Cross-repo savings: other",
                h(t.cross_repo_savings.other),
                h(t.cross_repo_indexable_savings.other),
            ),
        ];
        for (name, a, b) in rows {
            let _ = writeln!(s, "| {name} | {a} | {b} |");
        }
        let _ = writeln!(
            s,
            "\nIndexed occurrences: {} of {}. Mirror objects on disk: {}.\n",
            t.indexed_occurrences,
            t.occurrences,
            h(self.mirror_bytes_total)
        );
        let _ = writeln!(
            s,
            "## Skipped occurrences\n\n| Reason | Count |\n|---|---:|"
        );
        for (k, v) in &self.skipped {
            let _ = writeln!(s, "| {k} | {v} |");
        }
        let c = &self.catalog;
        let _ = writeln!(
            s,
            "\n## Catalog sizing inputs\n\n| Input | Count |\n|---|---:|\n| Unique tree OIDs | {} |\n| Unique path strings | {} |\n| Unique (path, blob) pairs | {} |\n| (ref, path) entries | {} |\n",
            c.unique_tree_oids, c.unique_paths, c.unique_path_blob_pairs, c.ref_path_entries
        );
        let rc = &self.ref_cap;
        let _ = writeln!(
            s,
            "## Within-repo dedup at the {cap}-ref cap\n\nZoekt indexes at most {cap} branches per repo; these columns keep {cap} refs per repo by the manifest's selection priority (default branch, release branches, version tags newest first, then other refs by name).\n\n| Metric | Value |\n|---|---:|\n| Repos over the cap | {} |\n| Refs beyond the cap | {} |\n| Per-ref bytes, {cap} kept refs | {} |\n| Within-repo unique bytes, {cap} kept refs (Σ repos) | {} |\n| Within-repo unique indexable bytes, {cap} kept refs | {} |\n| Within-repo dedup ratio at the cap | {:.2}x |\n| Per-ref bytes beyond the cap | {} |\n| Unique bytes only in refs beyond the cap | {} |\n| Unique indexable bytes only in refs beyond the cap | {} |\n",
            rc.repos_over_cap,
            rc.refs_beyond_cap,
            h(rc.per_ref_bytes),
            h(rc.repo_unique_bytes),
            h(rc.repo_unique_indexable_bytes),
            rc.within_repo_ratio,
            h(rc.beyond_cap_per_ref_bytes),
            h(rc.beyond_cap_unique_bytes),
            h(rc.beyond_cap_unique_indexable_bytes),
            cap = rc.cap,
        );
        let _ = writeln!(
            s,
            "## Per repo\n\n| Repo | Lang | Cluster | Refs (sel/avail) | Refs > {cap} | Per-ref bytes | Unique bytes | Unique, {cap} kept refs | Within-repo | Indexable unique | Mirror |\n|---|---|---|---:|---:|---:|---:|---:|---:|---:|---:|",
            cap = rc.cap,
        );
        for r in &self.repos {
            let _ = writeln!(
                s,
                "| {} | {} | {} | {}/{} | {} | {} | {} | {} | {:.2}x | {} | {} |",
                r.repo_id,
                r.lang,
                r.cluster.as_deref().unwrap_or(""),
                r.refs_selected,
                r.refs_available.map_or("?".into(), |n| n.to_string()),
                r.refs_beyond_cap,
                h(r.per_ref_bytes),
                h(r.unique_bytes),
                h(r.unique_bytes_capped),
                r.within_repo_ratio,
                h(r.unique_indexable_bytes),
                r.mirror_bytes.map_or("?".into(), h),
            );
        }
        s
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn vendored_paths() {
        assert!(is_vendored("vendor/github.com/a/b.go"));
        assert!(is_vendored("src/third_party/zlib/z.c"));
        assert!(is_vendored("deps/jemalloc/x.c"));
        assert!(!is_vendored("vendor"));
        assert!(!is_vendored("src/vendored.go"));
        assert!(!is_vendored("README.md"));
    }

    #[test]
    fn human() {
        assert_eq!(human_bytes(5), "5 B");
        assert_eq!(human_bytes(1536), "1.50 KiB");
        assert_eq!(human_bytes(3 << 30), "3.00 GiB");
    }

    #[test]
    fn compact_keys_differ_by_algo() {
        let a = BlobKey::sha1(&"ab".repeat(20)).unwrap();
        let k = compact(&a);
        assert_eq!(k[0], 1);
        assert_eq!(k[1], 0xab);
        assert_eq!(k[20], 0xab);
        assert_eq!(k[21], 0);
    }
}
