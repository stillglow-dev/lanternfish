//! The oracle engine: an external tool over a materialized blob store,
//! expanded through the reverse index.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use anyhow::{Context, bail};
use lanternfish_core::{
    BlobKey, Hit, HitSet, IndexStats, Manifest, Query, SearchOpts, SearchResult, SearchStats,
    SkipRules, TruncationReason, split_lines,
};
use rayon::prelude::*;
use serde_json::json;

use crate::guard::dir_bytes;
use crate::materialize::{ReverseIndex, materialize};
use crate::store::BlobStore;
use crate::tool::{self, Tool};

/// Name of the reverse-index file inside an oracle's `index_dir`.
pub const REVERSE_INDEX_FILE: &str = "occurrences.jsonl";
/// Name of the private blob store inside an oracle's `index_dir`.
pub const STORE_DIR: &str = "blobs";

/// At most this many files per tool invocation.
const BATCH_FILES: usize = 1024;
/// At most this many argv bytes of file names per tool invocation (far
/// below macOS's and Linux's `ARG_MAX`).
const BATCH_ARG_BYTES: usize = 128 * 1024;

/// A loaded blob store and its reverse index.
#[derive(Debug, Clone)]
pub struct Loaded {
    /// Where the blobs are.
    pub store: BlobStore,
    /// Where they occur.
    pub index: ReverseIndex,
}

impl Loaded {
    /// Load a reverse index written earlier and check it against `manifest`
    /// and `store`.
    /// The index must have been built under `rules`.
    pub fn open(
        manifest: &Manifest,
        rules: &SkipRules,
        store: BlobStore,
        index_path: &Path,
    ) -> anyhow::Result<Self> {
        let index = ReverseIndex::load(index_path)?;
        index.check_matches(manifest, rules)?;
        index.check_store(&store)?;
        Ok(Loaded { store, index })
    }
}

/// An oracle engine driving one external [`Tool`].
#[derive(Debug, Clone)]
pub struct ExternalOracle {
    tool: Tool,
    loaded: Option<Loaded>,
    batch_timeout: Duration,
    /// Another oracle's index dir whose store [`ExternalOracle::index`]
    /// hard-links from ([`BlobStore::with_link_source`]).
    link_from: Option<PathBuf>,
    /// The skip rules materialization applies (and an opened index must
    /// have been built under).
    rules: SkipRules,
}

impl ExternalOracle {
    /// A new, unindexed oracle using `tool`, materializing under `rules`.
    pub fn new(tool: Tool, rules: SkipRules) -> Self {
        ExternalOracle {
            tool,
            loaded: None,
            batch_timeout: tool::batch_timeout(),
            link_from: None,
            rules,
        }
    }

    /// Let [`ExternalOracle::index`] hard-link blobs from the store of the
    /// oracle index at `other_index_dir` instead of copying them.
    pub fn link_store_from(&mut self, other_index_dir: &Path) {
        self.link_from = Some(other_index_dir.to_path_buf());
    }

    /// An oracle over an already materialized store (the CLI's shared
    /// `<data>/blobs/` store, for example), which was built under `rules`
    /// ([`Loaded::open`] checks that).
    pub fn with_loaded(tool: Tool, loaded: Loaded, rules: SkipRules) -> Self {
        ExternalOracle {
            tool,
            loaded: Some(loaded),
            batch_timeout: tool::batch_timeout(),
            link_from: None,
            rules,
        }
    }

    /// Materialize and open under `rules` instead. An engine compared with
    /// this oracle must be given the same rules.
    pub fn set_rules(&mut self, rules: SkipRules) {
        self.rules = rules;
    }

    /// The skip rules this oracle materializes under.
    pub fn rules(&self) -> &SkipRules {
        &self.rules
    }

    /// Set the hard cap on one tool run (default [`tool::batch_timeout`]).
    /// A run that passes it, or the query budget, is killed and the answer
    /// is marked incomplete ([`TruncationReason::Budget`]).
    pub fn set_batch_timeout(&mut self, timeout: Duration) {
        self.batch_timeout = timeout;
    }

    /// The hard cap on one tool run.
    pub fn batch_timeout(&self) -> Duration {
        self.batch_timeout
    }

    /// The tool this oracle drives.
    pub fn tool(&self) -> Tool {
        self.tool
    }

    /// The loaded store and index, if any.
    pub fn loaded(&self) -> Option<&Loaded> {
        self.loaded.as_ref()
    }

    fn paths(index_dir: &Path) -> (PathBuf, PathBuf) {
        (
            index_dir.join(STORE_DIR),
            index_dir.join(REVERSE_INDEX_FILE),
        )
    }

    /// Materialize `manifest` privately under `index_dir`.
    pub fn index(&mut self, manifest: &Manifest, index_dir: &Path) -> anyhow::Result<IndexStats> {
        let (store_dir, index_path) = Self::paths(index_dir);
        let mut store = BlobStore::new(store_dir);
        if let Some(other) = &self.link_from {
            store = store.with_link_source(Self::paths(other).0);
        }
        let m = materialize(manifest, &self.rules, &store)?;
        m.index.save(&index_path)?;
        let mut stats = m.index.stats.clone();
        stats.index_bytes = std::fs::metadata(&index_path).map_or(0, |md| md.len());
        stats
            .extra
            .insert("store_bytes".into(), json!(dir_bytes(store.root())));
        stats.extra.insert("blobs_written".into(), json!(m.written));
        stats.extra.insert(
            "index_bytes_note".into(),
            json!("index_bytes is the reverse index only; blob content is in store_bytes"),
        );
        self.loaded = Some(Loaded {
            store,
            index: m.index,
        });
        Ok(stats)
    }

    /// Reload what [`ExternalOracle::index`] wrote under `index_dir`.
    pub fn open(&mut self, manifest: &Manifest, index_dir: &Path) -> anyhow::Result<()> {
        let (store_dir, index_path) = Self::paths(index_dir);
        self.loaded = Some(Loaded::open(
            manifest,
            &self.rules,
            BlobStore::new(store_dir),
            &index_path,
        )?);
        Ok(())
    }

    /// Run one query. See [`lanternfish_core::Engine::search`].
    pub fn search(&self, q: &Query, opts: &SearchOpts) -> anyhow::Result<SearchResult> {
        let start = Instant::now();
        let loaded = self.loaded_or_err()?;
        let grouped = self.search_grouped(q, opts.budget)?;
        // The answer is one flat vector, already in canonical order: a C7
        // answer on T0 runs to tens of millions of lines, so no per-hit map.
        // TODO: the Engine API still returns the whole exhaustive answer in
        // memory (a query like `e` on T1 is huge); truth generation uses
        // `search_grouped` instead, which holds one entry per matched blob
        // line plus one per group.
        let mut hits: Vec<Hit> = Vec::with_capacity(grouped.hits() as usize);
        let mut texts_cache: Option<(usize, BTreeMap<u64, String>)> = None;
        for (repo, ref_name, path, blob, lines) in grouped.groups_with_blob() {
            let texts = if opts.include_line_text {
                if texts_cache.as_ref().is_none_or(|(b, _)| *b != blob) {
                    let key = grouped.blob_keys[blob];
                    texts_cache = Some((blob, line_texts(&loaded.store, key, lines)?));
                }
                texts_cache.as_ref().map(|(_, t)| t)
            } else {
                None
            };
            for &n in lines {
                hits.push(Hit {
                    repo: repo.to_owned(),
                    ref_name: ref_name.to_owned(),
                    path: path.to_owned(),
                    line_number: n,
                    line_text: texts.and_then(|t| t.get(&n).cloned()),
                });
            }
        }
        let complete = grouped.complete;
        let mut stats = grouped.stats;
        hits.sort_unstable();
        hits.dedup();
        let (hits, truncated) = match opts.effective_k(q) {
            Some(k) => first_k_groups(hits, k),
            None => (hits, false),
        };
        stats.elapsed = start.elapsed();
        Ok(if !complete {
            SearchResult::truncated(hits, TruncationReason::Budget, stats)
        } else if truncated {
            SearchResult::truncated(hits, TruncationReason::KLimit, stats)
        } else {
            SearchResult::complete(hits, stats)
        })
    }

    fn loaded_or_err(&self) -> anyhow::Result<&Loaded> {
        self.loaded
            .as_ref()
            .with_context(|| format!("{} oracle: search before index/open", self.tool.name()))
    }

    /// Run one query exhaustively and return its answer as canonical
    /// `(repo, ref, path)` groups, without building a [`Hit`] per line.
    /// Group names borrow from the reverse index; memory is one entry per
    /// matched blob line plus one per group. `budget` bounds the whole
    /// query; when it (or the per-run cap) runs out the answer is marked
    /// incomplete. Line text is never read.
    pub fn search_grouped(
        &self,
        q: &Query,
        budget: Option<Duration>,
    ) -> anyhow::Result<Grouped<'_>> {
        let start = Instant::now();
        // The budget is checked before each batch, and a running tool is
        // killed when the budget, or the per-run cap, runs out.
        let deadline = budget.map(|b| start + b);
        let loaded = self.loaded_or_err()?;
        q.validate()?;
        let prepared = self.tool.prepare(q)?;
        let planning = start.elapsed();

        let candidates = loaded.index.candidates(&q.filters);
        let bytes_scanned: u64 = candidates.iter().map(|(_, e)| e.size).sum();
        let files: Vec<String> = candidates.iter().map(|(k, _)| tool::rel_path(k)).collect();
        let batches = batches(&files);

        let results: Vec<anyhow::Result<Option<tool::BatchHits>>> = batches
            .par_iter()
            .map(|&(lo, hi)| {
                let now = Instant::now();
                if deadline.is_some_and(|d| now >= d) {
                    return Ok(None);
                }
                let cap = now + self.batch_timeout;
                let run_deadline = deadline.map_or(cap, |d| d.min(cap));
                match tool::run_batch(
                    self.tool,
                    &prepared,
                    loaded.store.root(),
                    &files[lo..hi],
                    run_deadline,
                )? {
                    tool::BatchOutcome::Done(hits) => {
                        Ok(Some(hits.into_iter().map(|(i, n)| (lo + i, n)).collect()))
                    }
                    tool::BatchOutcome::TimedOut { .. } => Ok(None),
                }
            })
            .collect();

        let mut per_blob: BTreeMap<usize, BTreeSet<u64>> = BTreeMap::new();
        let mut out_of_budget = false;
        let mut unfinished_batches = 0usize;
        for r in results {
            match r? {
                None => {
                    out_of_budget = true;
                    unfinished_batches += 1;
                }
                Some(hits) => {
                    for (i, n) in hits {
                        per_blob.entry(i).or_default().insert(n);
                    }
                }
            }
        }
        if deadline.is_some_and(|d| Instant::now() > d) {
            out_of_budget = true;
        }

        let mut blob_keys = Vec::with_capacity(per_blob.len());
        let mut lines = Vec::with_capacity(per_blob.len());
        let mut groups = Vec::new();
        let mut hits = 0u64;
        for (i, set) in per_blob {
            let (key, entry) = candidates[i];
            let blob = lines.len();
            let mut n_occ = 0u64;
            for (rid, path) in &entry.occurrences {
                let rf = &loaded.index.refs[*rid as usize];
                if !q.filters.matches_repo(&rf.repo) {
                    continue;
                }
                groups.push((rf.repo.as_str(), rf.name.as_str(), path.as_str(), blob));
                n_occ += 1;
            }
            hits += n_occ * set.len() as u64;
            blob_keys.push(key);
            lines.push(set.into_iter().collect::<Vec<u64>>());
        }
        groups.sort_unstable_by(|a, b| (a.0, a.1, a.2).cmp(&(b.0, b.1, b.2)));
        if let Some(w) = groups
            .windows(2)
            .find(|w| (w[0].0, w[0].1, w[0].2) == (w[1].0, w[1].1, w[1].2))
        {
            bail!("reverse index lists {} {} {} twice", w[0].0, w[0].1, w[0].2);
        }

        let mut stats = SearchStats {
            elapsed: Duration::ZERO,
            planning: Some(planning),
            candidates: Some(candidates.len() as u64),
            matched_docs: Some(lines.len() as u64),
            bytes_scanned: Some(bytes_scanned),
            extra: BTreeMap::new(),
        };
        stats
            .extra
            .insert("tool_invocations".into(), json!(batches.len()));
        if unfinished_batches > 0 {
            stats
                .extra
                .insert("unfinished_batches".into(), json!(unfinished_batches));
        }
        stats.extra.insert(
            "tool".into(),
            json!(self.tool.binary().display().to_string()),
        );
        stats
            .extra
            .insert("tool_pattern".into(), json!(prepared.pattern));
        stats.elapsed = start.elapsed();
        Ok(Grouped {
            complete: !out_of_budget,
            stats,
            groups,
            lines,
            blob_keys,
            hits,
        })
    }
}

/// An exhaustive oracle answer as canonical groups ([`ExternalOracle::search_grouped`]).
#[derive(Debug)]
pub struct Grouped<'a> {
    /// False when the budget or the per-run cap ran out; the groups are
    /// then partial and must not be used as an answer.
    pub complete: bool,
    /// Mechanism metrics.
    pub stats: SearchStats,
    groups: Vec<(&'a str, &'a str, &'a str, usize)>,
    lines: Vec<Vec<u64>>,
    blob_keys: Vec<&'a BlobKey>,
    hits: u64,
}

impl Grouped<'_> {
    /// Distinct hits.
    pub fn hits(&self) -> u64 {
        self.hits
    }

    /// Groups.
    pub fn group_count(&self) -> usize {
        self.groups.len()
    }

    /// `(repo, ref, path, lines)` in canonical order; lines strictly
    /// increasing.
    pub fn groups(&self) -> impl Iterator<Item = (&str, &str, &str, &[u64])> + '_ {
        self.groups
            .iter()
            .map(|&(r, f, p, b)| (r, f, p, self.lines[b].as_slice()))
    }

    fn groups_with_blob(&self) -> impl Iterator<Item = (&str, &str, &str, usize, &[u64])> + '_ {
        self.groups
            .iter()
            .map(|&(r, f, p, b)| (r, f, p, b, self.lines[b].as_slice()))
    }

    /// The canonical hit-set digest of the answer.
    pub fn summary(&self) -> anyhow::Result<crate::truth::SetSummary> {
        let mut d = crate::truth::DigestBuilder::new();
        for (r, f, p, l) in self.groups() {
            d.push(r, f, p, l)?;
        }
        Ok(d.finish())
    }
}

/// Split `files` into `(lo, hi)` batches bounded by count and argv bytes.
fn batches(files: &[String]) -> Vec<(usize, usize)> {
    let mut out = Vec::new();
    let mut lo = 0;
    let mut bytes = 0;
    for (i, f) in files.iter().enumerate() {
        if i > lo && (i - lo >= BATCH_FILES || bytes + f.len() + 1 > BATCH_ARG_BYTES) {
            out.push((lo, i));
            lo = i;
            bytes = 0;
        }
        bytes += f.len() + 1;
    }
    if lo < files.len() {
        out.push((lo, files.len()));
    }
    out
}

/// The text of the given lines of a blob (lossy UTF-8, `\n` excluded).
fn line_texts(
    store: &BlobStore,
    key: &BlobKey,
    lines: &[u64],
) -> anyhow::Result<BTreeMap<u64, String>> {
    let content = store.read(key)?;
    let mut out = BTreeMap::new();
    for (n, l) in split_lines(&content) {
        if lines.binary_search(&n).is_ok() {
            out.insert(n, String::from_utf8_lossy(l).into_owned());
        }
    }
    if out.len() != lines.len() {
        bail!(
            "blob {key}: tool reported lines past the end of the content ({:?})",
            lines.iter().find(|n| !out.contains_key(n))
        );
    }
    Ok(out)
}

/// Keep every line of the first `k` (repo, ref, path) groups of `sorted`
/// (canonical order, deduplicated). Returns the hits and whether more
/// groups matched.
pub fn first_k_groups(mut sorted: Vec<Hit>, k: usize) -> (Vec<Hit>, bool) {
    let mut groups = 0usize;
    let mut cut = sorted.len();
    for i in 0..sorted.len() {
        let new_group = i == 0 || {
            let (a, b) = (&sorted[i - 1], &sorted[i]);
            (&a.repo, &a.ref_name, &a.path) != (&b.repo, &b.ref_name, &b.path)
        };
        if new_group {
            if groups == k {
                cut = i;
                break;
            }
            groups += 1;
        }
    }
    let more = cut < sorted.len();
    sorted.truncate(cut);
    (sorted, more)
}

/// Keep every line of the first `k` (repo, ref, path) groups in canonical
/// order. Returns the hits and whether more groups matched.
pub fn top_k(set: &HitSet, k: usize) -> (Vec<Hit>, bool) {
    let groups = set.groups();
    let keep: BTreeSet<_> = groups.keys().take(k).cloned().collect();
    let hits = set
        .iter()
        .filter(|h| keep.contains(&h.key().group()))
        .collect();
    (hits, groups.len() > k)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn first_k_groups_matches_top_k() {
        let h = |p: &str, n: u64| Hit {
            repo: "r".into(),
            ref_name: "refs/heads/main".into(),
            path: p.into(),
            line_number: n,
            line_text: None,
        };
        let set: HitSet = [h("a", 1), h("a", 2), h("b", 1), h("c", 5)]
            .into_iter()
            .collect();
        for k in 0..5 {
            assert_eq!(first_k_groups(set.to_vec(), k), top_k(&set, k), "k={k}");
        }
        assert_eq!(first_k_groups(Vec::new(), 0), (Vec::new(), false));
    }

    #[test]
    fn batching_bounds() {
        assert!(batches(&[]).is_empty());
        let files: Vec<String> = (0..2500).map(|i| format!("f{i:05}")).collect();
        let b = batches(&files);
        assert_eq!(b, vec![(0, 1024), (1024, 2048), (2048, 2500)]);
        let big: Vec<String> = (0..10).map(|_| "x".repeat(50_000)).collect();
        let b = batches(&big);
        assert!(b.iter().all(|&(lo, hi)| hi - lo <= 2));
        assert_eq!(b.last().unwrap().1, 10);
    }
}
