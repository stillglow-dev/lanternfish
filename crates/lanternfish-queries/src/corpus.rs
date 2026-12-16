//! Corpus sampling (pass 1) and exact document-frequency measurement
//! (pass 2), both built on [`lanternfish_core::walk_manifest`] so the generators
//! see exactly the bytes and skip verdicts every oracle and engine sees.
//!
//! **Document frequency (df)** is the number of unique `Index` blobs with at
//! least one matching line under the core matching semantics (lines split by
//! [`lanternfish_core::split_lines`], regex from `Query::effective_regex`).
//! Unique blobs are the spike engine's documents. A query's
//! **occurrence count** is the number of `(repo, ref, path)` groups whose
//! blob matches, which is what `k` counts under `collapse=none`.
//!
//! Pass 1 keeps only statistics, never all content: identifier df, qualified
//! name df, a seeded reservoir of printable-ASCII lines, and the occurrence
//! table (blob → repos × occurrence counts). Pass 2 streams content again and
//! scans it in parallel batches against every candidate query.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::thread;

use anyhow::{Context, Result};
use lanternfish_core::{BlobKey, Manifest, Query, WalkStats, split_lines, walk_manifest};
use rand::{Rng, SeedableRng};
use rand_chacha::ChaCha8Rng;
use regex::bytes::{Regex, RegexSet};
use regex_syntax::hir::Look;
use serde::Serialize;

use crate::ident::{self, is_printable_ascii};

/// Pass-1 sampling knobs.
#[derive(Debug, Clone)]
pub struct SampleConfig {
    /// RNG seed for the line reservoir.
    pub seed: u64,
    /// Lines kept in the reservoir.
    pub reservoir: usize,
    /// Eligible line length range (bytes, after trimming).
    pub min_line: usize,
    /// Upper bound of the eligible line length range.
    pub max_line: usize,
}

impl Default for SampleConfig {
    fn default() -> Self {
        SampleConfig {
            seed: 1,
            reservoir: 100_000,
            min_line: 4,
            max_line: 200,
        }
    }
}

/// Per-blob occurrence multiplicity: `(repo index, occurrences)`.
type BlobOccs = Vec<(u32, u32)>;

/// Pass-1 output.
#[derive(Debug)]
pub struct CorpusStats {
    /// Repo ids in manifest order; filters and per-repo counts index this.
    pub repos: Vec<String>,
    /// Identifier tokens with their df (unique blobs containing the token as
    /// a whole token), sorted by token.
    pub tokens: Vec<(String, u32)>,
    /// Qualified names (`a.b`, `a::b`, `a->b`) with df, sorted.
    pub qualified: Vec<(String, u32)>,
    /// Reservoir sample of printable-ASCII lines (tabs allowed), trimmed of
    /// trailing whitespace, in deterministic order.
    pub lines: Vec<String>,
    /// The walk's own counts.
    pub walk: WalkStats,
    blob_index: HashMap<BlobKey, u32>,
    blob_occs: Vec<BlobOccs>,
}

impl CorpusStats {
    /// Number of unique `Index` blobs (documents).
    pub fn unique_blobs(&self) -> usize {
        self.blob_occs.len()
    }

    /// Index of `repo_id` in [`CorpusStats::repos`].
    pub fn repo_index(&self, repo_id: &str) -> Option<u32> {
        self.repos
            .iter()
            .position(|r| r == repo_id)
            .and_then(|i| u32::try_from(i).ok())
    }
}

fn bump(map: &mut HashMap<Vec<u8>, u32>, key: &[u8]) {
    if let Some(v) = map.get_mut(key) {
        *v += 1;
    } else {
        map.insert(key.to_vec(), 1);
    }
}

fn sorted(map: HashMap<Vec<u8>, u32>) -> Vec<(String, u32)> {
    let mut v: Vec<(String, u32)> = map
        .into_iter()
        .filter_map(|(k, n)| String::from_utf8(k).ok().map(|s| (s, n)))
        .collect();
    v.sort_unstable();
    v
}

/// Pass 1: walk the manifest once and collect sampling statistics.
// TODO: the token and qualified-name maps are unbounded; at T1+ scale cap
// them (e.g. a count-min sketch or spill to disk) and bound the per-blob
// occurrence table, before running this on more than ~T0.
pub fn sample(manifest: &Manifest, cfg: &SampleConfig) -> Result<CorpusStats> {
    let repos: Vec<String> = manifest.repos.iter().map(|r| r.repo_id.clone()).collect();
    let repo_pos: HashMap<&str, u32> = repos
        .iter()
        .enumerate()
        .map(|(i, r)| (r.as_str(), i as u32))
        .collect();
    let mut tokens: HashMap<Vec<u8>, u32> = HashMap::new();
    let mut qualified: HashMap<Vec<u8>, u32> = HashMap::new();
    let mut blob_index: HashMap<BlobKey, u32> = HashMap::new();
    let mut blob_occs: Vec<BlobOccs> = Vec::new();
    let mut reservoir: Vec<String> = Vec::new();
    let mut seen_lines: u64 = 0;
    let mut rng = ChaCha8Rng::seed_from_u64(cfg.seed ^ 0x5eed_11e5);

    let walk = walk_manifest(manifest, &lanternfish_core::SkipRules::LEGACY_D2, |item| {
        if !item.verdict.is_indexed() {
            return Ok(());
        }
        let repo = *repo_pos
            .get(item.occ.repo_id.as_str())
            .context("walk returned a repo missing from the manifest")?;
        if let Some(content) = item.content {
            let idx = u32::try_from(blob_occs.len()).context("too many blobs")?;
            blob_index.insert(item.occ.blob.clone(), idx);
            blob_occs.push(Vec::new());

            let spans = ident::tokenize(content);
            let mut uniq: HashSet<&[u8]> = HashSet::new();
            for sp in &spans {
                uniq.insert(&content[sp.start..sp.end]);
            }
            for t in uniq {
                bump(&mut tokens, t);
            }
            let mut uniq_q: HashSet<&[u8]> = HashSet::new();
            for sp in ident::qualified_pairs(content, &spans) {
                uniq_q.insert(&content[sp.start..sp.end]);
            }
            for t in uniq_q {
                bump(&mut qualified, t);
            }

            for (_, line) in split_lines(content) {
                let line = line.trim_ascii_end();
                if line.len() < cfg.min_line
                    || line.len() > cfg.max_line
                    || !line
                        .iter()
                        .all(|&b| b == b'\t' || (0x20..=0x7e).contains(&b))
                {
                    continue;
                }
                seen_lines += 1;
                // Algorithm R. The line is ASCII, so the conversion is lossless.
                let text = || String::from_utf8_lossy(line).into_owned();
                if reservoir.len() < cfg.reservoir {
                    reservoir.push(text());
                } else {
                    let j = rng.random_range(0..seen_lines);
                    if let Ok(j) = usize::try_from(j)
                        && j < cfg.reservoir
                    {
                        reservoir[j] = text();
                    }
                }
            }
        }
        let idx = *blob_index
            .get(&item.occ.blob)
            .context("Index occurrence before its content")?;
        let occs = &mut blob_occs[idx as usize];
        match occs.iter_mut().find(|(r, _)| *r == repo) {
            Some((_, n)) => *n += 1,
            None => occs.push((repo, 1)),
        }
        Ok(())
    })?;

    Ok(CorpusStats {
        repos,
        tokens: sorted(tokens),
        qualified: sorted(qualified),
        lines: reservoir,
        walk,
        blob_index,
        blob_occs,
    })
}

/// Per-repo slice of a [`Measure`].
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize)]
pub struct RepoCount {
    /// Matching unique blobs with an occurrence in this repo.
    pub blobs: u64,
    /// Matching occurrences (groups) in this repo.
    pub occurrences: u64,
}

/// Exact counts for one query, honouring its filters.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct Measure {
    /// df: matching unique blobs with at least one occurrence passing the
    /// filters.
    pub blobs: u64,
    /// Matching `(repo, ref, path)` groups passing the filters.
    pub occurrences: u64,
    /// Per-repo counts, keyed by index into [`CorpusStats::repos`].
    pub per_repo: BTreeMap<u32, RepoCount>,
}

/// Bytes of content scanned per parallel batch.
const BATCH_BYTES: usize = 32 << 20;
/// Patterns per `RegexSet` prefilter.
const SET_CHUNK: usize = 64;

struct Matcher {
    /// `(?m)` + effective regex, chunked, with the query index of each
    /// pattern: a sound over-approximation of "some line matches", because
    /// a per-line match is always a multi-line match. Text anchors (`\A`,
    /// `\z`) break that, so such queries skip the prefilter.
    sets: Vec<(Vec<usize>, RegexSet)>,
    /// Queries scanned line by line without a prefilter.
    always: Vec<usize>,
    /// The exact per-line regexes, `effective_regex()` verbatim.
    exact: Vec<Regex>,
}

impl Matcher {
    fn new(queries: &[Query]) -> Result<Self> {
        let exact = queries
            .iter()
            .map(|q| Regex::new(&q.effective_regex()).with_context(|| format!("query {}", q.id)))
            .collect::<Result<Vec<_>>>()?;
        let mut prefilterable = Vec::new();
        let mut always = Vec::new();
        for (i, q) in queries.iter().enumerate() {
            let looks = q.hir()?.properties().look_set();
            if looks.contains(Look::Start) || looks.contains(Look::End) {
                always.push(i);
            } else {
                prefilterable.push(i);
            }
        }
        let mut sets = Vec::new();
        for chunk in prefilterable.chunks(SET_CHUNK) {
            let pats: Vec<String> = chunk
                .iter()
                .map(|&i| format!("(?m){}", queries[i].effective_regex()))
                .collect();
            sets.push((chunk.to_vec(), RegexSet::new(&pats)?));
        }
        Ok(Matcher {
            sets,
            always,
            exact,
        })
    }

    fn line_match(&self, qi: usize, content: &[u8]) -> bool {
        let re = &self.exact[qi];
        split_lines(content).any(|(_, line)| re.is_match(line))
    }

    /// Indices of queries with at least one matching line in `content`.
    fn matching(&self, content: &[u8], out: &mut Vec<u32>) {
        for (ids, set) in &self.sets {
            for i in set.matches(content).iter() {
                let qi = ids[i];
                if self.line_match(qi, content) {
                    out.push(qi as u32);
                }
            }
        }
        for &qi in &self.always {
            if self.line_match(qi, content) {
                out.push(qi as u32);
            }
        }
    }
}

/// Number of worker threads for pass 2.
fn workers() -> usize {
    thread::available_parallelism().map_or(4, |n| n.get())
}

/// Pass 2: exact df and occurrence counts of every query over the corpus.
/// Queries must pass `Query::validate`. Results are in input order.
pub fn measure(
    manifest: &Manifest,
    stats: &CorpusStats,
    queries: &[Query],
) -> Result<Vec<Measure>> {
    let mut out = vec![Measure::default(); queries.len()];
    if queries.is_empty() {
        return Ok(out);
    }
    let matcher = Matcher::new(queries)?;
    // Repo filter per query, as a membership test over repo indices.
    let allowed: Vec<Vec<bool>> = queries
        .iter()
        .map(|q| {
            stats
                .repos
                .iter()
                .map(|r| q.filters.matches_repo(r))
                .collect()
        })
        .collect();

    let mut batch: Vec<(u32, Vec<u8>)> = Vec::new();
    let mut batch_bytes = 0usize;
    let flush = |batch: &mut Vec<(u32, Vec<u8>)>, out: &mut Vec<Measure>| {
        let hits = scan_batch(&matcher, batch);
        for (blob, qs) in hits {
            for qi in qs {
                let qi = qi as usize;
                let m = &mut out[qi];
                let mut counted = false;
                for &(repo, n) in &stats.blob_occs[blob as usize] {
                    if !allowed[qi][repo as usize] {
                        continue;
                    }
                    let rc = m.per_repo.entry(repo).or_default();
                    rc.blobs += 1;
                    rc.occurrences += u64::from(n);
                    m.occurrences += u64::from(n);
                    counted = true;
                }
                if counted {
                    m.blobs += 1;
                }
            }
        }
        batch.clear();
    };

    walk_manifest(manifest, &lanternfish_core::SkipRules::LEGACY_D2, |item| {
        if let Some(content) = item.content {
            let idx = *stats
                .blob_index
                .get(&item.occ.blob)
                .context("blob missing from pass 1: the corpus changed between passes")?;
            batch_bytes += content.len();
            batch.push((idx, content.to_vec()));
            if batch_bytes >= BATCH_BYTES {
                flush(&mut batch, &mut out);
                batch_bytes = 0;
            }
        }
        Ok(())
    })?;
    flush(&mut batch, &mut out);
    Ok(out)
}

/// Scan a batch in parallel; returns `(blob index, matching query indices)`
/// in batch order.
fn scan_batch(matcher: &Matcher, batch: &[(u32, Vec<u8>)]) -> Vec<(u32, Vec<u32>)> {
    if batch.is_empty() {
        return Vec::new();
    }
    let per = batch.len().div_ceil(workers());
    thread::scope(|s| {
        let handles: Vec<_> = batch
            .chunks(per)
            .map(|chunk| {
                s.spawn(move || {
                    chunk
                        .iter()
                        .map(|(idx, content)| {
                            let mut qs = Vec::new();
                            matcher.matching(content, &mut qs);
                            (*idx, qs)
                        })
                        .collect::<Vec<_>>()
                })
            })
            .collect();
        handles
            .into_iter()
            .flat_map(|h| h.join().unwrap_or_default())
            .collect()
    })
}

/// Whether `s` is a candidate token for literal queries: printable ASCII and
/// identifier-like.
pub fn literal_token_ok(s: &str) -> bool {
    is_printable_ascii(s.as_bytes()) && ident::is_identifier_like(s)
}

#[cfg(test)]
mod tests {
    use super::*;
    use lanternfish_core::fixtures;

    #[test]
    fn measure_matches_golden_groups() {
        let tmp = tempfile::tempdir().unwrap();
        let manifest = fixtures::build(tmp.path()).unwrap();
        let stats = sample(&manifest, &SampleConfig::default()).unwrap();
        assert_eq!(stats.unique_blobs(), 22);
        assert_eq!(stats.repos.len(), 4);
        assert!(stats.tokens.iter().any(|(t, _)| t == "HttpClient"));
        assert!(
            stats
                .qualified
                .iter()
                .any(|(t, _)| t == "context.WithValue")
        );
        assert!(!stats.lines.is_empty());

        let golden = fixtures::golden().unwrap();
        let queries: Vec<Query> = golden.iter().map(|g| g.query.clone()).collect();
        let ms = measure(&manifest, &stats, &queries).unwrap();
        for (g, m) in golden.iter().zip(&ms) {
            let groups = g.expected_set().groups().len() as u64;
            assert_eq!(m.occurrences, groups, "{}: {}", g.query.id, g.note);
            assert_eq!(m.blobs == 0, groups == 0, "{}", g.query.id);
            let per: u64 = m.per_repo.values().map(|r| r.occurrences).sum();
            assert_eq!(per, m.occurrences);
        }
    }
}
