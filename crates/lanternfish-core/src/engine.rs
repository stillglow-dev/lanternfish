//! The engine adapter trait (strategy P0.4) and its result types.
//!
//! Oracles (rg, grep -P, git grep), our engine, and later Zoekt all implement
//! [`Engine`], so the harness can run any of them without changes.

use std::collections::BTreeMap;
use std::path::Path;
use std::time::Duration;

use serde::{Deserialize, Serialize};

use crate::hit::{GroupKey, Hit};
use crate::manifest::Manifest;
use crate::query::{Query, SearchOpts};
use crate::skip::SkipReason;

/// Statistics from building (or opening) an index.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct IndexStats {
    /// Wall-clock build time.
    pub elapsed: Duration,
    /// Repositories processed.
    pub repos: u64,
    /// (repo, ref) pairs processed.
    pub refs: u64,
    /// Tree entries seen, (repo, ref, path) occurrences, before skip rules.
    pub occurrences: u64,
    /// Occurrences whose verdict was `Index`.
    pub indexed_occurrences: u64,
    /// Unique blobs whose content was indexed.
    pub unique_blobs: u64,
    /// Total bytes of those unique blobs.
    pub content_bytes: u64,
    /// On-disk index size in bytes (content excluded where separable; say
    /// which in `extra`).
    pub index_bytes: u64,
    /// Occurrences not indexed, by skip reason.
    pub skipped: BTreeMap<SkipReason, u64>,
    /// Engine-specific numbers (e.g. `postings_bytes`, `grams`).
    #[serde(default)]
    pub extra: BTreeMap<String, serde_json::Value>,
}

/// Per-query mechanism metrics (strategy P1: candidates verified, bytes
/// scanned, false-candidate ratio). Engines fill what they can.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct SearchStats {
    /// Wall-clock time inside `search`.
    pub elapsed: Duration,
    /// Time spent planning, if measured.
    #[serde(default)]
    pub planning: Option<Duration>,
    /// Candidate documents (unique blobs) after the index phase.
    #[serde(default)]
    pub candidates: Option<u64>,
    /// Candidates that contained at least one match.
    #[serde(default)]
    pub matched_docs: Option<u64>,
    /// Content bytes run through the verifier.
    #[serde(default)]
    pub bytes_scanned: Option<u64>,
    /// Engine-specific numbers.
    #[serde(default)]
    pub extra: BTreeMap<String, serde_json::Value>,
}

/// Why a result is not complete.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", tag = "kind", content = "detail")]
pub enum TruncationReason {
    /// More groups matched than the effective k. Normal for top-k.
    KLimit,
    /// The time or work budget ran out. Counted as a failure at p99.
    Budget,
    /// Anything else, described.
    Other(String),
}

/// What `search` returns. Never silently partial (principle 8).
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct SearchResult {
    /// Matching lines. Order is unspecified; compare via `HitSet`.
    pub hits: Vec<Hit>,
    /// True iff `hits` is every visible matching line.
    pub complete: bool,
    /// Set iff `complete` is false.
    #[serde(default)]
    pub truncation_reason: Option<TruncationReason>,
    /// Mechanism metrics.
    #[serde(default)]
    pub stats: SearchStats,
}

impl SearchResult {
    /// A complete result.
    pub fn complete(hits: Vec<Hit>, stats: SearchStats) -> Self {
        SearchResult {
            hits,
            complete: true,
            truncation_reason: None,
            stats,
        }
    }

    /// A truncated result.
    pub fn truncated(hits: Vec<Hit>, reason: TruncationReason, stats: SearchStats) -> Self {
        SearchResult {
            hits,
            complete: false,
            truncation_reason: Some(reason),
            stats,
        }
    }
}

/// The adapter every oracle and engine implements.
///
/// Contract:
/// - `index` builds from exactly the refs in `manifest`, applying
///   the engine's [`crate::skip::SkipRules`] (each engine takes them at
///   construction; [`crate::skip::SkipRules::LEGACY_D2`] unless set, and
///   an engine and the oracle it is compared with must be given the same
///   rules), and writes only under
///   `index_dir` (the caller creates it; by convention
///   `<data>/indexes/<engine-name>/<tier>/`). Afterwards `search` works.
/// - `open` loads a previously built index from `index_dir` without
///   rebuilding; engines that cannot do this keep the default (an error).
/// - `update` brings an index in `index_dir` (built by `index`, possibly
///   updated since) to exactly the refs of a new `manifest`; afterwards
///   `search` answers exactly as after `index(manifest)`, and `open` accepts
///   `manifest`. Engines without incremental updates keep the default, a
///   full `index` (contracts section 13).
/// - `search` returns every matching line in the manifest's refs subject to
///   the query's filters, per the semantics in [`crate::query`]. With an
///   effective k (see [`SearchOpts::effective_k`]), it returns all lines of
///   exactly `min(k, matching groups)` (repo, ref, path) groups and sets
///   `complete: false, KLimit` if more groups matched.
pub trait Engine: Send + Sync {
    /// Short stable name, used in paths and reports: `rg`, `grep`, `lanternfish`.
    fn name(&self) -> &str;

    /// The content rules this engine builds, opens and walks under, when
    /// it takes them as a value (`None`: it has none of its own, or fixes
    /// them by other means). The harness checks these against the rules
    /// it stamps on reports and truth (review M4).
    fn content_rules(&self) -> Option<&crate::skip::SkipRules> {
        None
    }

    /// Build an index for `manifest` under `index_dir`.
    fn index(&mut self, manifest: &Manifest, index_dir: &Path) -> anyhow::Result<IndexStats>;

    /// Load an index previously built by `index` for the same manifest.
    fn open(&mut self, manifest: &Manifest, index_dir: &Path) -> anyhow::Result<()> {
        let _ = (manifest, index_dir);
        anyhow::bail!("engine {} cannot open a prebuilt index", self.name())
    }

    /// Bring the index in `index_dir` to exactly `manifest`'s refs
    /// (contracts section 13). The default rebuilds it with
    /// [`Engine::index`]; an incremental engine publishes the change
    /// atomically, so a crash leaves the old or the new state, never a mix.
    fn update(&mut self, manifest: &Manifest, index_dir: &Path) -> anyhow::Result<IndexStats> {
        self.index(manifest, index_dir)
    }

    /// Run one query.
    fn search(&self, query: &Query, opts: &SearchOpts) -> anyhow::Result<SearchResult>;

    /// Run one query and stream its answer into `sink` instead of returning
    /// it (contracts section 11). The answer is delivered as groups in
    /// canonical order (see [`HitSink`]); the returned [`SearchResult`] has
    /// empty `hits` and carries completeness, truncation and stats. Line
    /// text is never streamed.
    ///
    /// The default runs [`Engine::search`], so the answer is still held in
    /// memory once; it then groups, sorts and deduplicates it and streams
    /// it. Engines that can produce canonical order without holding every
    /// hit (lanternfish) override it.
    fn search_stream(
        &self,
        query: &Query,
        opts: &SearchOpts,
        sink: &mut dyn HitSink,
    ) -> anyhow::Result<SearchResult> {
        let mut r = self.search(query, opts)?;
        stream_hits(std::mem::take(&mut r.hits), sink)?;
        Ok(r)
    }
}

/// Receives a streamed answer ([`Engine::search_stream`]).
///
/// Producers must call [`HitSink::group`] once per `(repo, ref, path)`
/// group, in strictly increasing [`GroupKey`] order, with strictly
/// increasing line numbers, and never with an empty `lines`. Consumers must
/// check that order and fail on any violation (an out-of-order answer is an
/// error, never silently judged).
pub trait HitSink {
    /// One group of the answer.
    fn group(
        &mut self,
        repo: &str,
        ref_name: &str,
        path: &str,
        lines: &[u64],
    ) -> anyhow::Result<()>;
}

/// Group `hits` (any order, duplicates allowed), sort them canonically and
/// stream them into `sink`. Line text is dropped.
pub fn stream_hits(hits: Vec<Hit>, sink: &mut dyn HitSink) -> anyhow::Result<()> {
    let mut map: BTreeMap<GroupKey, Vec<u64>> = BTreeMap::new();
    for h in hits {
        map.entry(GroupKey {
            repo: h.repo,
            ref_name: h.ref_name,
            path: h.path,
        })
        .or_default()
        .push(h.line_number);
    }
    for (g, mut lines) in map {
        lines.sort_unstable();
        lines.dedup();
        sink.group(&g.repo, &g.ref_name, &g.path, &lines)?;
    }
    Ok(())
}

/// A [`HitSink`] that checks the [`HitSink`] order contract and counts
/// lines and groups, keeping nothing else.
#[derive(Debug, Default)]
pub struct CountingSink {
    last: Option<GroupKey>,
    /// Lines received.
    pub lines: u64,
    /// Groups received.
    pub groups: u64,
}

impl HitSink for CountingSink {
    fn group(
        &mut self,
        repo: &str,
        ref_name: &str,
        path: &str,
        lines: &[u64],
    ) -> anyhow::Result<()> {
        check_group_order(&mut self.last, repo, ref_name, path, lines)?;
        self.lines += lines.len() as u64;
        self.groups += 1;
        Ok(())
    }
}

/// Enforce the [`HitSink`] contract for one group: `(repo, ref, path)`
/// strictly after `last` (which is then updated), lines non-empty and
/// strictly increasing.
pub fn check_group_order(
    last: &mut Option<GroupKey>,
    repo: &str,
    ref_name: &str,
    path: &str,
    lines: &[u64],
) -> anyhow::Result<()> {
    if let Some(l) = last.as_ref() {
        let cur = (repo, ref_name, path);
        let prev = (l.repo.as_str(), l.ref_name.as_str(), l.path.as_str());
        anyhow::ensure!(
            cur > prev,
            "streamed answer out of canonical order: {cur:?} after {prev:?}"
        );
    }
    anyhow::ensure!(
        !lines.is_empty(),
        "streamed answer has an empty group {repo} {ref_name} {path}"
    );
    anyhow::ensure!(
        lines.windows(2).all(|w| w[0] < w[1]),
        "streamed answer has unsorted or repeated lines in {repo} {ref_name} {path}"
    );
    match last {
        Some(l) => {
            l.repo.clear();
            l.repo.push_str(repo);
            l.ref_name.clear();
            l.ref_name.push_str(ref_name);
            l.path.clear();
            l.path.push_str(path);
        }
        None => {
            *last = Some(GroupKey {
                repo: repo.to_owned(),
                ref_name: ref_name.to_owned(),
                path: path.to_owned(),
            })
        }
    }
    Ok(())
}

/// A stub engine that indexes nothing and finds nothing (harness self-test).
#[derive(Debug, Default)]
pub struct NullEngine;

impl Engine for NullEngine {
    fn name(&self) -> &str {
        "null"
    }

    fn index(&mut self, manifest: &Manifest, _index_dir: &Path) -> anyhow::Result<IndexStats> {
        Ok(IndexStats {
            repos: manifest.repos.len() as u64,
            refs: manifest.ref_count() as u64,
            ..Default::default()
        })
    }

    fn open(&mut self, _manifest: &Manifest, _index_dir: &Path) -> anyhow::Result<()> {
        Ok(())
    }

    fn search(&self, _query: &Query, _opts: &SearchOpts) -> anyhow::Result<SearchResult> {
        Ok(SearchResult::complete(Vec::new(), SearchStats::default()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hit(repo: &str, path: &str, line: u64) -> Hit {
        Hit {
            repo: repo.into(),
            ref_name: "refs/heads/main".into(),
            path: path.into(),
            line_number: line,
            line_text: None,
        }
    }

    #[derive(Default)]
    struct Collect(Vec<(String, String, Vec<u64>)>, Option<GroupKey>);

    impl HitSink for Collect {
        fn group(&mut self, r: &str, f: &str, p: &str, l: &[u64]) -> anyhow::Result<()> {
            check_group_order(&mut self.1, r, f, p, l)?;
            self.0.push((r.into(), p.into(), l.to_vec()));
            Ok(())
        }
    }

    #[test]
    fn stream_hits_groups_sorts_and_dedups() {
        let hits = vec![
            hit("b", "x", 3),
            hit("a", "q", 2),
            hit("a", "p", 9),
            hit("a", "p", 1),
            hit("a", "p", 9),
        ];
        let mut c = Collect::default();
        stream_hits(hits, &mut c).unwrap();
        assert_eq!(
            c.0,
            vec![
                ("a".into(), "p".into(), vec![1, 9]),
                ("a".into(), "q".into(), vec![2]),
                ("b".into(), "x".into(), vec![3]),
            ]
        );
    }

    #[test]
    fn counting_sink_enforces_the_order_contract() {
        let m = "refs/heads/main";
        let mut s = CountingSink::default();
        s.group("a", m, "p", &[1, 2]).unwrap();
        s.group("a", m, "q", &[5]).unwrap();
        assert_eq!((s.lines, s.groups), (3, 2));
        // Same group again, an earlier group, unsorted, repeated or no lines.
        assert!(s.group("a", m, "q", &[6]).is_err());
        let mut s2 = CountingSink::default();
        s2.group("b", m, "p", &[1]).unwrap();
        assert!(s2.group("a", m, "z", &[1]).is_err());
        assert!(CountingSink::default().group("a", m, "p", &[2, 1]).is_err());
        assert!(CountingSink::default().group("a", m, "p", &[2, 2]).is_err());
        assert!(CountingSink::default().group("a", m, "p", &[]).is_err());
    }

    #[test]
    fn default_search_stream_streams_search() {
        let e = NullEngine;
        let q: Query = serde_json::from_str(
            r#"{"id":"x","class":"C1","pattern":"a","is_regex":false,"case_sensitive":true,"filters":{}}"#,
        )
        .unwrap();
        let mut s = CountingSink::default();
        let r = e
            .search_stream(&q, &SearchOpts::exhaustive(), &mut s)
            .unwrap();
        assert!(r.complete && r.hits.is_empty());
        assert_eq!(s.groups, 0);
    }

    #[test]
    fn engine_is_object_safe() {
        let mut e: Box<dyn Engine> = Box::new(NullEngine);
        let m = Manifest {
            format_version: 1,
            tier: "t".into(),
            repos: vec![],
        };
        e.index(&m, Path::new("/nonexistent")).unwrap();
        // The default update is a full index.
        assert_eq!(e.update(&m, Path::new("/nonexistent")).unwrap().refs, 0);
        let q: Query = serde_json::from_str(
            r#"{"id":"a","class":"C1","pattern":"x","is_regex":false,"case_sensitive":true}"#,
        )
        .unwrap();
        let r = e.search(&q, &SearchOpts::exhaustive()).unwrap();
        assert!(r.complete && r.hits.is_empty());
        let j = serde_json::to_string(&SearchResult::truncated(
            vec![],
            TruncationReason::KLimit,
            SearchStats::default(),
        ))
        .unwrap();
        assert!(
            j.contains(r#""truncation_reason":{"kind":"k_limit"}"#),
            "{j}"
        );
    }
}
