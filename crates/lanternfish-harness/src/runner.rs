//! The benchmark runner: index engines, run queries, compare with truth.
//!
//! Correctness rules (contract §3.9):
//! - **exhaustive** mode passes only if the answer is complete and has
//!   exactly the truth's lines (no missing, no extra);
//! - **top-k** mode passes only if the answer is sound in the sense of
//!   `HitSet::check_topk` (no extra lines, every returned group complete,
//!   exactly `min(k, truth groups)` groups) *and* the completeness flag is
//!   honest (`complete: false, KLimit` exactly when the truth has more than
//!   k groups).
//!
//! Both are judged in bounded memory by [`crate::judge`]: truth is streamed
//! per query from its compact cache file ([`lanternfish_oracle::truth`]), never
//! held for the whole query set. An exhaustive answer whose canonical digest
//! equals the truth's passes without any merge.
//!
//! **Oversized queries.** Truth with more than [`RunConfig::max_truth_hits`]
//! hits is stored and judged by count and digest only: exhaustive answers by
//! the set digest, top-k answers group by group by each group's count and
//! digest. Such queries are flagged `oversized` and reported in a row of
//! their own; a difference is a failure whose counts are lower bounds.
//!
//! Any missing hit is a false negative and fails the engine. Latency is
//! recorded per (class, mode) with HdrHistogram and is labelled
//! [`crate::NON_GATING_LABEL`] everywhere it is shown.

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use anyhow::{Context, bail};
use hdrhistogram::Histogram;
use lanternfish_core::{
    CountingSink, DataLayout, Engine, GroupKey, HitKey, HitSet, HitSink, IndexStats, Lease,
    Manifest, Query, QueryClass, SearchOpts, SearchResult, SearchStats, TruncationReason,
    check_group_order,
};
use serde::{Deserialize, Serialize};

use lanternfish_oracle::guard::{DiskGuard, GuardConfig};
use lanternfish_oracle::truth::{self as tstore, GroupLines, Provenance, SetSummary, TruthCache};

use crate::judge::{self, Answer, Merge, StreamMerge};

/// Canonical tier names (contract §4).
pub const TIERS: &[&str] = &["fixtures", "T0", "T1", "T2-fair", "T2-full", "T3", "train"];

/// Map a user-typed tier (any case, e.g. `t0`) to its canonical name.
pub fn canonical_tier(t: &str) -> anyhow::Result<&'static str> {
    TIERS
        .iter()
        .copied()
        .find(|c| c.eq_ignore_ascii_case(t))
        .with_context(|| format!("unknown tier {t:?}; expected one of {TIERS:?}"))
}

/// Where the queries come from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum QuerySource {
    /// `fixtures/golden.json` (fixtures tier only); its truth is built in.
    Golden,
    /// `<data>/queries/<set>/<split>.jsonl`.
    Set {
        /// Query set name.
        set: String,
        /// `dev` or `heldout`.
        split: String,
    },
    /// An explicit JSONL file.
    File(PathBuf),
}

impl QuerySource {
    /// The name used for truth-cache paths and reports.
    pub fn set_name(&self) -> String {
        match self {
            QuerySource::Golden => "golden".into(),
            QuerySource::Set { set, split } => format!("{set}-{split}"),
            QuerySource::File(p) => p
                .file_stem()
                .map_or_else(|| "file".into(), |s| s.to_string_lossy().into_owned()),
        }
    }
}

/// Where the truth comes from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OracleChoice {
    /// Golden truth for golden queries; otherwise the primary oracle `rg`
    /// (`lanternfish_oracle::RgOracle`). There is no fallback: an oracle that
    /// cannot build its index is an error.
    Auto,
    /// `fixtures/golden.json`.
    Golden,
    /// Any engine `make_engine` knows, run exhaustively.
    Engine(String),
}

/// Everything one `run` needs.
#[derive(Debug, Clone)]
pub struct RunConfig {
    /// Data root.
    pub data: DataLayout,
    /// Canonical tier name.
    pub tier: String,
    /// Manifest override; default is the tier's manifest in `data`.
    pub manifest_path: Option<PathBuf>,
    /// Queries.
    pub queries: QuerySource,
    /// Only these classes (`None` = all).
    pub classes: Option<Vec<QueryClass>>,
    /// Truth source.
    pub oracle: OracleChoice,
    /// k for top-k mode when a query has no `k` of its own.
    pub k: usize,
    /// Run exhaustive mode.
    pub exhaustive: bool,
    /// Run top-k mode.
    pub topk: bool,
    /// Repetitions per (query, mode); correctness uses the first.
    pub reps: usize,
    /// Per-query budget passed to engines.
    pub budget: Option<Duration>,
    /// `open` existing indexes instead of rebuilding.
    pub reuse_index: bool,
    /// Recompute cached oracle truth.
    pub refresh_truth: bool,
    /// Oracle agreement checks run on the truth before engines are judged.
    pub agreement: crate::agreement::AgreementConfig,
    /// Truth with more hits than this is stored and judged by count and
    /// digest only, and reported as "oversized".
    pub max_truth_hits: u64,
    /// Disk guard thresholds.
    pub guard: GuardConfig,
    /// Deterministic stratified sampling of the queries.
    pub sample: crate::sample::Sampling,
}

impl RunConfig {
    /// Defaults for `tier` under `data`: golden queries on fixtures,
    /// both modes, k = 20, one repetition.
    pub fn new(data: DataLayout, tier: &str) -> anyhow::Result<Self> {
        let tier = canonical_tier(tier)?;
        Ok(RunConfig {
            data,
            tier: tier.into(),
            manifest_path: None,
            queries: QuerySource::Golden,
            classes: None,
            oracle: OracleChoice::Auto,
            k: 20,
            exhaustive: true,
            topk: true,
            reps: 1,
            budget: None,
            reuse_index: false,
            refresh_truth: false,
            agreement: crate::agreement::AgreementConfig::default(),
            max_truth_hits: tstore::DEFAULT_MAX_TRUTH_HITS,
            guard: GuardConfig::default(),
            sample: crate::sample::Sampling::default(),
        })
    }

    /// The manifest file this run uses.
    pub fn manifest_file(&self) -> PathBuf {
        if let Some(p) = &self.manifest_path {
            return p.clone();
        }
        if self.tier == "fixtures" {
            self.data.fixtures_manifest()
        } else {
            self.data.manifest(&self.tier)
        }
    }

    /// A disk guard over this run's data root.
    pub fn disk_guard(&self) -> DiskGuard {
        DiskGuard::new(self.data.root(), self.guard)
    }
}

/// Where one query's truth lives.
#[derive(Debug, Clone)]
enum TruthEntry {
    /// Small truth held in memory (golden).
    Memory(Answer, SetSummary),
    /// A compact cache entry, streamed on every use.
    Stored(PathBuf, SetSummary),
}

/// Exhaustive truth per query id, with its provenance. Only file paths and
/// summaries are held for oracle truth; [`Truth::groups`] streams one query
/// at a time.
#[derive(Debug, Clone, Default)]
pub struct Truth {
    /// `golden`, `rg`, `rg-direct`, ...
    pub source: String,
    /// Notes such as an oracle fallback.
    pub notes: Vec<String>,
    /// Queries over this many hits are oversized (`u64::MAX` = none).
    pub max_hits: u64,
    entries: BTreeMap<String, TruthEntry>,
}

/// A stream of one query's truth groups, in canonical order.
pub type TruthStream<'a> = Box<dyn Iterator<Item = anyhow::Result<(GroupKey, GroupLines)>> + 'a>;

impl Truth {
    /// Truth with every set in memory (tests, golden).
    pub fn in_memory(source: &str, sets: BTreeMap<String, HitSet>) -> Self {
        let mut entries = BTreeMap::new();
        for (id, s) in sets {
            let a = Answer::from_keys(s.keys().cloned());
            let summary = a.summary().expect("an Answer is canonical");
            entries.insert(id, TruthEntry::Memory(a, summary));
        }
        Truth {
            source: source.into(),
            notes: Vec::new(),
            max_hits: u64::MAX,
            entries,
        }
    }

    /// Whether there is truth for `id`.
    pub fn contains(&self, id: &str) -> bool {
        self.entries.contains_key(id)
    }

    /// Number of queries with truth.
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    /// No truth at all.
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    fn entry(&self, id: &str) -> anyhow::Result<&TruthEntry> {
        self.entries
            .get(id)
            .with_context(|| format!("no truth for query {id:?}"))
    }

    /// `id`'s hit count, group count and canonical digest.
    pub fn summary(&self, id: &str) -> anyhow::Result<SetSummary> {
        Ok(match self.entry(id)? {
            TruthEntry::Memory(_, s) | TruthEntry::Stored(_, s) => *s,
        })
    }

    /// Whether `id`'s truth is over the hit budget (judged by count and
    /// digest only).
    pub fn oversized(&self, id: &str) -> anyhow::Result<bool> {
        Ok(self.summary(id)?.hits > self.max_hits)
    }

    /// Stream `id`'s truth groups.
    pub fn groups(&self, id: &str) -> anyhow::Result<TruthStream<'_>> {
        match self.entry(id)? {
            TruthEntry::Memory(a, _) => Ok(Box::new(a.stream())),
            TruthEntry::Stored(p, _) => Ok(Box::new(tstore::TruthReader::open(p)?)),
        }
    }

    /// `id`'s truth as a [`HitSet`]. Loads it whole: small truth only; an
    /// error for oversized truth stored without lines.
    pub fn hit_set(&self, id: &str) -> anyhow::Result<HitSet> {
        let mut set = HitSet::new();
        for g in self.groups(id)? {
            let (g, lines) = g?;
            let GroupLines::Lines(lines) = lines else {
                bail!("truth for {id} is oversized: counts and digests only, no lines");
            };
            for line_number in lines {
                set.insert(lanternfish_core::Hit {
                    repo: g.repo.clone(),
                    ref_name: g.ref_name.clone(),
                    path: g.path.clone(),
                    line_number,
                    line_text: None,
                });
            }
        }
        Ok(set)
    }
}

/// Load the manifest for `cfg`.
pub fn load_manifest(cfg: &RunConfig) -> anyhow::Result<Manifest> {
    let p = cfg.manifest_file();
    if !p.is_file() {
        if cfg.tier == "fixtures" {
            bail!(
                "{} not found; run fixtures/make_fixtures.sh {}",
                p.display(),
                cfg.data.fixtures().display()
            );
        }
        bail!(
            "{} not found; the corpus lane writes tier manifests",
            p.display()
        );
    }
    Manifest::load(&p).with_context(|| format!("loading manifest {}", p.display()))
}

/// Load (and class-filter) the queries for `cfg`.
pub fn load_queries(cfg: &RunConfig) -> anyhow::Result<Vec<Query>> {
    let all = match &cfg.queries {
        QuerySource::Golden => {
            if cfg.tier != "fixtures" {
                bail!("golden queries only apply to the fixtures tier");
            }
            lanternfish_core::fixtures::golden()?
                .into_iter()
                .map(|c| c.query)
                .collect()
        }
        QuerySource::Set { set, split } => {
            lanternfish_core::query::read_queries_jsonl(cfg.data.queries(set, split))?
        }
        QuerySource::File(p) => {
            let qs = lanternfish_core::query::read_queries_jsonl(p)?;
            check_dialect(p, &qs)?;
            qs
        }
    };
    // Truth and answers are keyed by id: a repeated id would let one query's
    // truth stand in for another's. The JSONL reader already refuses one
    // (naming both lines); this also covers golden and any future source.
    lanternfish_core::query::check_unique_ids(&all)?;
    let selected: Vec<Query> = match &cfg.classes {
        None => all,
        Some(cs) => all.into_iter().filter(|q| cs.contains(&q.class)).collect(),
    };
    Ok(cfg.sample.select(selected))
}

/// Run a hand-supplied query file through the queries lane's dialect
/// validator (RE2 ∩ Rust), as generated sets are. Core validation alone lets
/// through patterns that break a downstream tool (`q{499999}` aborts RE2,
/// `\<` and `&&` make grep inconclusive), so those fail here, before any
/// index or truth work. Semantic (byte vs UTF-8) issues are allowed: they
/// are judged, not fatal. Golden queries skip this on purpose; they are
/// hostile by design and their truth is fixed.
fn check_dialect(path: &Path, queries: &[Query]) -> anyhow::Result<()> {
    use lanternfish_queries::dialect::{self, Severity};
    let mut bad = Vec::new();
    for q in queries {
        if let Err(issues) = dialect::validate(q, Severity::Error) {
            for i in issues {
                bad.push(format!("{} {:?}: {i}", q.id, q.pattern));
            }
        }
    }
    if !bad.is_empty() {
        bail!(
            "{}: {} dialect error(s) (see `lanternfish-queries validate`):\n  {}",
            path.display(),
            bad.len(),
            bad.join("\n  ")
        );
    }
    Ok(())
}

/// Build (or reload) truth for `queries`.
pub fn load_truth(
    cfg: &RunConfig,
    manifest: &Manifest,
    queries: &[Query],
) -> anyhow::Result<Truth> {
    let oracle = match &cfg.oracle {
        OracleChoice::Golden => return golden_truth(cfg, queries),
        OracleChoice::Auto if cfg.queries == QuerySource::Golden => {
            return golden_truth(cfg, queries);
        }
        OracleChoice::Auto => None,
        OracleChoice::Engine(name) => Some(name.clone()),
    };
    engine_truth(cfg, manifest, queries, oracle.as_deref().unwrap_or("rg"))
}

fn golden_truth(cfg: &RunConfig, queries: &[Query]) -> anyhow::Result<Truth> {
    let golden: BTreeMap<String, HitSet> = lanternfish_core::fixtures::golden()?
        .into_iter()
        .map(|c| (c.query.id.clone(), c.expected_set()))
        .collect();
    let mut sets = BTreeMap::new();
    for q in queries {
        let set = golden
            .get(&q.id)
            .with_context(|| format!("no golden truth for query {:?}", q.id))?;
        sets.insert(q.id.clone(), set.clone());
    }
    let mut t = Truth::in_memory("golden", sets);
    t.max_hits = cfg.max_truth_hits;
    Ok(t)
}

/// Truth from an oracle run exhaustively, cached compactly under
/// `truth/<tier>/<set>/<oracle>/` ([`lanternfish_oracle::truth`]).
///
/// Each entry is keyed on the manifest, the query, the oracle's prepared
/// tool invocation, the oracle code version, the skip rules and the rg,
/// grep and git versions ([`Provenance`]); an entry is reused only when its
/// key matches. Truth over [`RunConfig::max_truth_hits`] is stored as
/// per-group counts and digests only. Format-1 files (`<id>.jsonl`) are
/// removed.
///
/// The primary oracles (`rg`, `grep`) answer through
/// [`lanternfish_oracle::ExternalOracle::search_grouped`], which never builds a
/// `Hit` per line; any other engine answers through `Engine::search`.
///
/// Index failures, search errors and incomplete answers all propagate: an
/// oracle that misbehaves is CRITICAL, never silently replaced. The disk
/// guard is checked before the oracle index is built and before every
/// truth write.
fn engine_truth(
    cfg: &RunConfig,
    manifest: &Manifest,
    queries: &[Query],
    oracle: &str,
) -> anyhow::Result<Truth> {
    let mut guard = cfg.disk_guard();
    guard.check_now("before computing truth")?;
    let dir = cfg
        .data
        .truth_dir(&cfg.tier, &cfg.queries.set_name(), oracle);
    // The truth cache is written (and its stale entries pruned) below:
    // exclusive for the whole computation.
    let _truth_lease = Lease::exclusive(
        &dir,
        &format!("lanternfish-bench: computing {oracle} truth"),
    )?;
    note_stale(&_truth_lease);
    let tool = match oracle {
        "rg" => Some(lanternfish_oracle::Tool::Rg),
        "grep" => Some(lanternfish_oracle::Tool::Grep),
        _ => None,
    };
    let code = match tool {
        Some(_) => tstore::ORACLE_CODE_VERSION.to_owned(),
        None => format!("harness-{}:{oracle}", env!("CARGO_PKG_VERSION")),
    };
    let provenance = Provenance::detect(oracle, &code, &crate::EVAL_RULES);
    let (cache, freed) = TruthCache::open(&dir, manifest, provenance, cfg.max_truth_hits)?;
    guard.sub_truth_bytes(freed);
    let mut entries = BTreeMap::new();
    let mut todo = Vec::new();
    for q in queries {
        let prepared = match tool {
            Some(t) => tstore::prepared_key(t, q)?,
            None => String::new(),
        };
        let key = cache.key(q, &prepared)?;
        match cache.lookup(&q.id, &key)? {
            Some(meta) if !cfg.refresh_truth => {
                entries.insert(
                    q.id.clone(),
                    TruthEntry::Stored(cache.paths(&q.id)?.data, meta.summary()),
                );
            }
            _ => todo.push((q, key)),
        }
    }
    if !todo.is_empty() {
        let index_dir = cfg.data.index_dir(oracle, &cfg.tier);
        guard.check_now(&format!("before indexing oracle {oracle}"))?;
        match tool {
            Some(tool) => {
                let mut oracle_engine =
                    lanternfish_oracle::ExternalOracle::new(tool, crate::EVAL_RULES);
                let _lease =
                    prepare_external(&mut oracle_engine, manifest, &index_dir, cfg.reuse_index)
                        .with_context(|| format!("indexing oracle {oracle}"))?;
                for (q, key) in todo {
                    let g = oracle_engine
                        .search_grouped(q, None)
                        .with_context(|| format!("oracle {oracle} failed on {}", q.id))?;
                    if !g.complete {
                        bail!(
                            "CRITICAL: oracle {oracle} returned an incomplete answer for {} \
                             (a tool run hit its cap)",
                            q.id
                        );
                    }
                    guard.check(&format!("before writing truth for {}", q.id))?;
                    let before = cache.entry_bytes(&q.id);
                    let meta = cache.store(&q.id, &key, g.hits(), g.groups())?;
                    record(&cache, &mut guard, &mut entries, &q.id, before, &meta)?;
                }
            }
            None => {
                // `make_engine` checks its rules against EVAL_RULES, the
                // rules `provenance` above stamps on this truth.
                let mut engine = crate::make_engine(oracle)?;
                let _lease = prepare_index(engine.as_mut(), manifest, &index_dir, cfg.reuse_index)
                    .with_context(|| format!("indexing oracle {oracle}"))?;
                let opts = SearchOpts {
                    include_line_text: false,
                    ..SearchOpts::exhaustive()
                };
                for (q, key) in todo {
                    let r = engine
                        .search(q, &opts)
                        .with_context(|| format!("oracle {oracle} failed on {}", q.id))?;
                    if !r.complete {
                        bail!(
                            "CRITICAL: oracle {oracle} returned an incomplete answer for {} ({:?})",
                            q.id,
                            r.truncation_reason
                        );
                    }
                    let a = Answer::from_hits(r.hits);
                    guard.check(&format!("before writing truth for {}", q.id))?;
                    let before = cache.entry_bytes(&q.id);
                    let groups = a.groups().iter().map(|(g, l)| {
                        (
                            g.repo.as_str(),
                            g.ref_name.as_str(),
                            g.path.as_str(),
                            l.as_slice(),
                        )
                    });
                    let meta = cache.store(&q.id, &key, a.len() as u64, groups)?;
                    record(&cache, &mut guard, &mut entries, &q.id, before, &meta)?;
                }
            }
        }
    }
    Ok(Truth {
        source: oracle.into(),
        notes: Vec::new(),
        max_hits: cfg.max_truth_hits,
        entries,
    })
}

/// Account a freshly written truth entry in the guard and the entry map.
fn record(
    cache: &TruthCache,
    guard: &mut DiskGuard,
    entries: &mut BTreeMap<String, TruthEntry>,
    id: &str,
    bytes_before: u64,
    meta: &tstore::TruthMeta,
) -> anyhow::Result<()> {
    guard.sub_truth_bytes(bytes_before);
    guard.add_truth_bytes(cache.entry_bytes(id));
    entries.insert(
        id.to_owned(),
        TruthEntry::Stored(cache.paths(id)?.data, meta.summary()),
    );
    Ok(())
}

/// [`prepare_index`] for an external oracle used directly (not boxed).
///
/// Returns the lease on `index_dir` ([`index_lease`]); keep it while the
/// index is in use.
pub(crate) fn prepare_external(
    engine: &mut lanternfish_oracle::ExternalOracle,
    manifest: &Manifest,
    index_dir: &Path,
    reuse: bool,
) -> anyhow::Result<Lease> {
    let lease = index_lease(index_dir, reuse, "oracle")?;
    if reuse && index_dir.is_dir() {
        engine.open(manifest, index_dir)?;
        return Ok(lease);
    }
    if index_dir.exists() {
        fs::remove_dir_all(index_dir)
            .with_context(|| format!("clearing {}", index_dir.display()))?;
    }
    fs::create_dir_all(index_dir).with_context(|| format!("creating {}", index_dir.display()))?;
    engine.index(manifest, index_dir)?;
    Ok(lease)
}

/// The data-root lease on an index directory (p0-mac open issue #11): a
/// shared lease when an existing index is reused, otherwise the exclusive
/// one, so no run rebuilds an index another run is building or searching.
/// A stale lease (its holder died) is taken over with a note on stderr.
pub(crate) fn index_lease(index_dir: &Path, reuse: bool, what: &str) -> anyhow::Result<Lease> {
    let lease = if reuse && index_dir.is_dir() {
        Lease::shared(
            index_dir,
            &format!("lanternfish-bench: reading {what} index"),
        )?
    } else {
        Lease::exclusive(
            index_dir,
            &format!("lanternfish-bench: building {what} index"),
        )?
    };
    note_stale(&lease);
    Ok(lease)
}

/// Report a taken-over stale lease on stderr.
pub(crate) fn note_stale(lease: &Lease) {
    if let Some(prev) = lease.replaced_stale() {
        eprintln!(
            "note: took over a stale lease on {} (previous holder exited: {prev})",
            lease.dir().display()
        );
    }
}

/// Build a fresh index in `index_dir` (or `open` it when `reuse`), under
/// the lease returned with it ([`index_lease`]).
pub(crate) fn prepare_index(
    engine: &mut dyn Engine,
    manifest: &Manifest,
    index_dir: &Path,
    reuse: bool,
) -> anyhow::Result<(IndexStats, Lease)> {
    let lease = index_lease(index_dir, reuse, engine.name())?;
    if reuse && index_dir.is_dir() {
        let started = Instant::now();
        engine.open(manifest, index_dir)?;
        let mut stats = IndexStats {
            elapsed: started.elapsed(),
            ..Default::default()
        };
        stats.extra.insert("reused".into(), true.into());
        return Ok((stats, lease));
    }
    if index_dir.exists() {
        fs::remove_dir_all(index_dir)
            .with_context(|| format!("clearing {}", index_dir.display()))?;
    }
    fs::create_dir_all(index_dir).with_context(|| format!("creating {}", index_dir.display()))?;
    Ok((engine.index(manifest, index_dir)?, lease))
}

/// Pass, fail or error for one (query, mode).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Status {
    /// Correct.
    Pass,
    /// Wrong answer (missing/extra hits, dishonest completeness, budget).
    Fail,
    /// The engine returned an error.
    Error,
}

/// The outcome of one (query, mode).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ModeOutcome {
    /// Verdict.
    pub status: Status,
    /// Why it failed, if it did.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
    /// The k in force (top-k mode only).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub k: Option<usize>,
    /// Truth lines.
    pub truth_hits: usize,
    /// Distinct lines returned.
    pub returned_hits: usize,
    /// False negatives: truth lines missing (exhaustive), or missing from
    /// returned groups plus groups short of `min(k, truth groups)` (top-k).
    /// Always 0 for [`Status::Error`]: an adapter error is not a semantic
    /// deviation and is counted separately ([`ModeSummary::error`]).
    pub false_negatives: usize,
    /// Returned lines not in the truth.
    pub extra: usize,
    /// Top-k: groups returned / expected.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub groups: Option<(usize, usize)>,
    /// The engine's completeness claim.
    pub complete: bool,
    /// The engine's truncation reason.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub truncation_reason: Option<TruncationReason>,
    /// Up to 5 missing hit keys.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub sample_missing: Vec<HitKey>,
    /// Up to 5 extra hit keys.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub sample_extra: Vec<HitKey>,
    /// The truth is over the hit budget: judged by count and digest only.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub oversized: bool,
    /// `false_negatives` and `extra` are lower bounds (oversized truth
    /// groups known only by digest differed).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub lower_bound: bool,
    /// Up to 5 groups whose digest differed from oversized truth.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub sample_groups_differ: Vec<GroupKey>,
    /// Wall-clock latency per repetition, µs (non-gating).
    pub latency_us: Vec<u64>,
    /// Mechanism metrics from the first repetition.
    pub stats: SearchStats,
}

/// The outcome of one query.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct QueryOutcome {
    /// Query id.
    pub id: String,
    /// Query class.
    pub class: QueryClass,
    /// Exhaustive mode, if run.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub exhaustive: Option<ModeOutcome>,
    /// Top-k mode, if run.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub topk: Option<ModeOutcome>,
}

/// Latency percentiles in microseconds.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Latency {
    /// Always [`crate::NON_GATING_LABEL`] in the dev-machine phase.
    pub label: String,
    /// Samples.
    pub count: u64,
    /// Median.
    pub p50_us: u64,
    /// 95th percentile.
    pub p95_us: u64,
    /// 99th percentile.
    pub p99_us: u64,
    /// Maximum.
    pub max_us: u64,
}

impl Latency {
    fn from_histogram(h: &Histogram<u64>) -> Self {
        Latency {
            label: crate::NON_GATING_LABEL.into(),
            count: h.len(),
            p50_us: h.value_at_quantile(0.50),
            p95_us: h.value_at_quantile(0.95),
            p99_us: h.value_at_quantile(0.99),
            max_us: h.max(),
        }
    }
}

/// Per-mode aggregate for one class.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct ModeSummary {
    /// Queries run in this mode.
    pub queries: usize,
    /// Passed.
    pub pass: usize,
    /// Failed.
    pub fail: usize,
    /// Errored (adapter or engine errors; their truth is not counted in
    /// `false_negatives`).
    pub error: usize,
    /// Total false negatives over the queries that returned an answer.
    pub false_negatives: usize,
    /// Total extra hits.
    pub extra: usize,
    /// Of `queries`, those whose truth is oversized (judged by count and
    /// digest only).
    #[serde(default)]
    pub oversized: usize,
    /// Latency (non-gating).
    pub latency: Latency,
}

/// Per-class aggregate.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct ClassSummary {
    /// Exhaustive mode.
    pub exhaustive: ModeSummary,
    /// Top-k mode.
    pub topk: ModeSummary,
}

/// Everything about one engine in one run.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EngineReport {
    /// Always [`crate::NON_GATING_LABEL`]: every latency here is non-gating.
    pub label: String,
    /// Engine name.
    pub engine: String,
    /// Tier.
    pub tier: String,
    /// Query set name.
    pub query_set: String,
    /// Truth source (`golden`, `rg`, `rg-direct`, ...).
    pub truth_source: String,
    /// Notes on the truth (e.g. oracle fallback).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub truth_notes: Vec<String>,
    /// UTC timestamp, `YYYYMMDD-HHMMSS`.
    pub generated_at: String,
    /// Repetitions per (query, mode).
    pub reps: usize,
    /// Default k.
    pub k: usize,
    /// True iff the index built and every (query, mode) passed.
    pub pass: bool,
    /// Index build statistics, or the error.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub index: Option<IndexStats>,
    /// Why indexing failed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub index_error: Option<String>,
    /// Known semantic deviations of this engine from the contract.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub known_deviations: Vec<String>,
    /// Totals over all classes.
    pub totals: ClassSummary,
    /// Per-class aggregates.
    pub classes: BTreeMap<QueryClass, ClassSummary>,
    /// The hit budget in force: truth over it is "oversized".
    #[serde(default)]
    pub max_truth_hits: u64,
    /// Aggregate over the oversized queries only (their own row).
    #[serde(default)]
    pub oversized: ClassSummary,
    /// Per-query outcomes.
    pub queries: Vec<QueryOutcome>,
}

impl EngineReport {
    /// Total false negatives across both modes (errors excluded).
    pub fn false_negatives(&self) -> usize {
        self.totals.exhaustive.false_negatives + self.totals.topk.false_negatives
    }

    /// Total (query, mode) errors across both modes.
    pub fn errors(&self) -> usize {
        self.totals.exhaustive.error + self.totals.topk.error
    }
}

/// Known semantic deviations by engine name.
pub fn known_deviations(engine: &str) -> Vec<String> {
    match engine {
        "zoekt" => crate::zoekt::KNOWN_DEVIATIONS
            .iter()
            .map(|s| (*s).to_string())
            .collect(),
        _ => Vec::new(),
    }
}

fn micros(d: Duration) -> u64 {
    u64::try_from(d.as_micros()).unwrap_or(u64::MAX).max(1)
}

/// What a judge needs from an engine's answer, with the hits reduced to an
/// [`Answer`].
#[derive(Debug, Clone)]
struct Reduced {
    answer: Answer,
    complete: bool,
    truncation_reason: Option<TruncationReason>,
    stats: SearchStats,
}

impl Reduced {
    fn new(r: SearchResult) -> Self {
        Reduced {
            answer: Answer::from_hits(r.hits),
            complete: r.complete,
            truncation_reason: r.truncation_reason,
            stats: r.stats,
        }
    }
}

/// Judge one exhaustive answer against in-memory truth (small sets).
pub fn judge_exhaustive(truth: &HitSet, r: &SearchResult) -> ModeOutcome {
    let truth = Answer::from_keys(truth.keys().cloned());
    let r = Reduced::new(r.clone());
    let m = judge::merge(truth.stream(), &r.answer).expect("in-memory truth cannot fail");
    exhaustive_outcome(&m, &r)
}

/// Judge one top-k answer against in-memory truth (small sets).
pub fn judge_topk(truth: &HitSet, r: &SearchResult, k: usize) -> ModeOutcome {
    let truth = Answer::from_keys(truth.keys().cloned());
    let r = Reduced::new(r.clone());
    let m = judge::merge(truth.stream(), &r.answer).expect("in-memory truth cannot fail");
    topk_outcome(&m, &r, k)
}

fn exhaustive_outcome(m: &Merge, r: &Reduced) -> ModeOutcome {
    let mut detail = Vec::new();
    if !r.complete {
        detail.push(format!(
            "incomplete exhaustive answer ({:?})",
            r.truncation_reason
        ));
    }
    let at_least = if m.lower_bound { "at least " } else { "" };
    if m.missing > 0 {
        detail.push(format!("{at_least}{} false negatives", m.missing));
    }
    if m.extra > 0 {
        detail.push(format!("{at_least}{} extra hits", m.extra));
    }
    if m.lower_bound {
        detail.push(format!(
            "digest mismatch on oversized truth ({} truth hits, {} returned; counts and digests only)",
            m.truth_hits, m.returned_hits
        ));
    }
    ModeOutcome {
        status: if detail.is_empty() {
            Status::Pass
        } else {
            Status::Fail
        },
        detail: (!detail.is_empty()).then(|| detail.join("; ")),
        k: None,
        truth_hits: m.truth_hits,
        returned_hits: m.returned_hits,
        false_negatives: m.missing,
        extra: m.extra,
        groups: None,
        complete: r.complete,
        truncation_reason: r.truncation_reason.clone(),
        sample_missing: m.sample_missing.clone(),
        sample_extra: m.sample_extra.clone(),
        oversized: false,
        lower_bound: m.lower_bound,
        sample_groups_differ: m.sample_groups_differ.clone(),
        latency_us: Vec::new(),
        stats: r.stats.clone(),
    }
}

fn topk_outcome(m: &Merge, r: &Reduced, k: usize) -> ModeOutcome {
    let groups_expected = k.min(m.truth_groups);
    let groups_short = groups_expected.saturating_sub(m.returned_groups);
    let should_truncate = m.truth_groups > k;
    let sound = m.extra == 0 && m.incomplete_groups == 0 && m.returned_groups == groups_expected;
    let mut detail = Vec::new();
    if !sound {
        detail.push(format!(
            "unsound top-k: {}{} extra, {} incomplete groups, {} of {} groups",
            if m.lower_bound { "at least " } else { "" },
            m.extra,
            m.incomplete_groups,
            m.returned_groups,
            groups_expected
        ));
    }
    match (&r.truncation_reason, r.complete, should_truncate) {
        (_, true, false) | (Some(TruncationReason::KLimit), false, true) => {}
        (Some(TruncationReason::Budget), false, _) => detail.push("budget exhausted".into()),
        _ => detail.push(format!(
            "dishonest completeness: complete={} reason={:?} but truth has {} groups for k={k}",
            r.complete, r.truncation_reason, m.truth_groups
        )),
    }
    ModeOutcome {
        status: if detail.is_empty() {
            Status::Pass
        } else {
            Status::Fail
        },
        detail: (!detail.is_empty()).then(|| detail.join("; ")),
        k: Some(k),
        truth_hits: m.truth_hits,
        returned_hits: m.returned_hits,
        false_negatives: m.missing_in_returned_groups + groups_short,
        extra: m.extra,
        groups: Some((m.returned_groups, groups_expected)),
        complete: r.complete,
        truncation_reason: r.truncation_reason.clone(),
        sample_missing: m.sample_missing_in_returned_groups.clone(),
        sample_extra: m.sample_extra.clone(),
        oversized: false,
        lower_bound: m.lower_bound,
        sample_groups_differ: m.sample_groups_differ.clone(),
        latency_us: Vec::new(),
        stats: r.stats.clone(),
    }
}

fn error_outcome(e: &anyhow::Error, truth_hits: usize, k: Option<usize>) -> ModeOutcome {
    ModeOutcome {
        status: Status::Error,
        detail: Some(format!("{e:#}")),
        k,
        truth_hits,
        returned_hits: 0,
        false_negatives: 0,
        extra: 0,
        groups: None,
        complete: false,
        truncation_reason: None,
        sample_missing: Vec::new(),
        sample_extra: Vec::new(),
        oversized: false,
        lower_bound: false,
        sample_groups_differ: Vec::new(),
        latency_us: Vec::new(),
        stats: SearchStats::default(),
    }
}

/// Run `query` `reps` times in one mode and judge one answer against a
/// fresh stream of its truth.
///
/// - **Exhaustive** answers are streamed ([`Engine::search_stream`]) and
///   never held: the timed repetitions feed a [`CountingSink`], and one
///   further, untimed run feeds the streaming judge ([`JudgeSink`]), which
///   advances the truth stream in step with the answer. Any break of the
///   canonical-order contract is an error, never a pass.
/// - **Top-k** answers (at most k groups) are returned whole by
///   [`Engine::search`]; the first is reduced and judged.
fn run_mode(
    engine: &dyn Engine,
    query: &Query,
    opts: &SearchOpts,
    truth: &Truth,
    reps: usize,
    k: Option<usize>,
) -> anyhow::Result<ModeOutcome> {
    let summary = truth.summary(&query.id)?;
    let mut latencies = Vec::with_capacity(reps);
    let mut o = if k.is_none() {
        let mut failed = None;
        for _ in 0..reps.max(1) {
            let mut sink = CountingSink::default();
            let started = Instant::now();
            let r = engine.search_stream(query, opts, &mut sink);
            latencies.push(micros(started.elapsed()));
            if let Err(e) = r {
                failed = Some(e);
                break;
            }
        }
        match failed {
            Some(e) => error_outcome(&e, summary.hits as usize, k),
            None => {
                let mut sink = JudgeSink {
                    last: None,
                    merge: StreamMerge::new(truth.groups(&query.id)?),
                };
                match engine.search_stream(query, opts, &mut sink) {
                    Err(e) => error_outcome(&e, summary.hits as usize, k),
                    Ok(r) => {
                        let m = sink
                            .merge
                            .finish()
                            .with_context(|| format!("judging {}", query.id))?;
                        let r = Reduced {
                            answer: Answer::default(),
                            complete: r.complete,
                            truncation_reason: r.truncation_reason,
                            stats: r.stats,
                        };
                        exhaustive_outcome(&m, &r)
                    }
                }
            }
        }
    } else {
        let mut first: Option<anyhow::Result<Reduced>> = None;
        for _ in 0..reps.max(1) {
            let started = Instant::now();
            let r = engine.search(query, opts);
            latencies.push(micros(started.elapsed()));
            let failed = r.is_err();
            if first.is_none() {
                first = Some(r.map(Reduced::new));
            }
            if failed {
                break;
            }
        }
        let first = first.unwrap_or_else(|| Err(anyhow::anyhow!("no run")));
        match (first, k) {
            (Err(e), _) => error_outcome(&e, summary.hits as usize, k),
            (Ok(r), Some(k)) => {
                let m = judge::merge(truth.groups(&query.id)?, &r.answer)
                    .with_context(|| format!("judging {}", query.id))?;
                topk_outcome(&m, &r, k)
            }
            (Ok(_), None) => unreachable!("exhaustive handled above"),
        }
    };
    o.oversized = summary.hits > truth.max_hits;
    o.latency_us = latencies;
    Ok(o)
}

/// The streaming judge: checks the [`lanternfish_core::HitSink`] contract
/// and merges each group against the truth stream as it arrives.
struct JudgeSink<I: Iterator<Item = anyhow::Result<(GroupKey, GroupLines)>>> {
    last: Option<GroupKey>,
    merge: StreamMerge<I>,
}

impl<I: Iterator<Item = anyhow::Result<(GroupKey, GroupLines)>>> HitSink for JudgeSink<I> {
    fn group(
        &mut self,
        repo: &str,
        ref_name: &str,
        path: &str,
        lines: &[u64],
    ) -> anyhow::Result<()> {
        check_group_order(&mut self.last, repo, ref_name, path, lines)?;
        self.merge.push(repo, ref_name, path, lines)
    }
}

#[derive(Debug)]
struct ModeAcc {
    summary: ModeSummary,
    hist: Histogram<u64>,
}

impl ModeAcc {
    fn new() -> anyhow::Result<Self> {
        Ok(ModeAcc {
            summary: ModeSummary::default(),
            hist: Histogram::new_with_bounds(1, 3_600_000_000, 3)?,
        })
    }

    fn add(&mut self, o: &ModeOutcome) {
        self.summary.queries += 1;
        match o.status {
            Status::Pass => self.summary.pass += 1,
            Status::Fail => self.summary.fail += 1,
            Status::Error => self.summary.error += 1,
        }
        self.summary.false_negatives += o.false_negatives;
        self.summary.extra += o.extra;
        self.summary.oversized += usize::from(o.oversized);
        for &us in &o.latency_us {
            self.hist.saturating_record(us);
        }
    }

    fn finish(mut self) -> ModeSummary {
        self.summary.latency = Latency::from_histogram(&self.hist);
        self.summary
    }
}

#[derive(Debug)]
struct ClassAcc {
    exhaustive: ModeAcc,
    topk: ModeAcc,
}

impl ClassAcc {
    fn new() -> anyhow::Result<Self> {
        Ok(ClassAcc {
            exhaustive: ModeAcc::new()?,
            topk: ModeAcc::new()?,
        })
    }

    fn add(&mut self, q: &QueryOutcome) {
        if let Some(o) = &q.exhaustive {
            self.exhaustive.add(o);
        }
        if let Some(o) = &q.topk {
            self.topk.add(o);
        }
    }

    fn finish(self) -> ClassSummary {
        ClassSummary {
            exhaustive: self.exhaustive.finish(),
            topk: self.topk.finish(),
        }
    }
}

/// Index `engine` (into `<data>/indexes/<engine>/<tier>/`) and evaluate it
/// on every query against `truth`.
pub fn evaluate_engine(
    cfg: &RunConfig,
    engine: &mut dyn Engine,
    manifest: &Manifest,
    queries: &[Query],
    truth: &Truth,
) -> anyhow::Result<EngineReport> {
    let name = engine.name().to_string();
    let index_dir = cfg.data.index_dir(&name, &cfg.tier);
    let mut report = EngineReport {
        label: crate::NON_GATING_LABEL.into(),
        engine: name.clone(),
        tier: cfg.tier.clone(),
        query_set: cfg.queries.set_name(),
        truth_source: truth.source.clone(),
        truth_notes: truth.notes.clone(),
        generated_at: crate::report::utc_stamp(std::time::SystemTime::now()),
        reps: cfg.reps.max(1),
        k: cfg.k,
        pass: false,
        index: None,
        index_error: None,
        known_deviations: known_deviations(&name),
        totals: ClassSummary::default(),
        classes: BTreeMap::new(),
        max_truth_hits: truth.max_hits,
        oversized: ClassSummary::default(),
        queries: Vec::new(),
    };
    let mut guard = cfg.disk_guard();
    guard.check_now(&format!("before indexing {name}"))?;
    // Held until the engine has been judged.
    let _lease = match prepare_index(engine, manifest, &index_dir, cfg.reuse_index) {
        Ok((stats, lease)) => {
            report.index = Some(stats);
            lease
        }
        Err(e) if e.downcast_ref::<lanternfish_core::LeaseError>().is_some() => return Err(e),
        Err(e) => {
            report.index_error = Some(format!("{e:#}"));
            return Ok(report);
        }
    };
    // Oracle agreement (strategy P0.2) runs once per run in `run_with`,
    // before any engine is judged; see crate::agreement.
    // TODO: doc-set intersection (strategy P0.2): exclude from content truth
    // the files an engine indexes by name only (e.g. Zoekt's binary and
    // trigram-cap skips) and report the doclist difference separately.
    let mut totals = ClassAcc::new()?;
    let mut oversized = ClassAcc::new()?;
    let mut classes: BTreeMap<QueryClass, ClassAcc> = BTreeMap::new();
    let topk_ids = cfg.sample.topk_subset(queries);
    for q in queries {
        if !truth.contains(&q.id) {
            bail!("no truth for query {:?}", q.id);
        }
        guard.check(&format!("{name}: before query {}", q.id))?;
        // Line text is informational and never judged; leaving it out keeps
        // a multi-million-line answer small.
        let exhaustive = if cfg.exhaustive {
            let opts = SearchOpts {
                budget: cfg.budget,
                include_line_text: false,
                ..SearchOpts::exhaustive()
            };
            Some(run_mode(&*engine, q, &opts, truth, cfg.reps, None)?)
        } else {
            None
        };
        let topk = if cfg.topk && topk_ids.as_ref().is_none_or(|ids| ids.contains(&q.id)) {
            let k = q.k.unwrap_or(cfg.k);
            let opts = SearchOpts {
                k: Some(k),
                budget: cfg.budget,
                ..SearchOpts::default()
            };
            Some(run_mode(&*engine, q, &opts, truth, cfg.reps, Some(k))?)
        } else {
            None
        };
        let outcome = QueryOutcome {
            id: q.id.clone(),
            class: q.class,
            exhaustive,
            topk,
        };
        totals.add(&outcome);
        if truth.oversized(&q.id)? {
            oversized.add(&outcome);
        }
        match classes.entry(q.class) {
            std::collections::btree_map::Entry::Occupied(mut e) => e.get_mut().add(&outcome),
            std::collections::btree_map::Entry::Vacant(v) => {
                v.insert(ClassAcc::new()?).add(&outcome)
            }
        }
        report.queries.push(outcome);
    }
    report.totals = totals.finish();
    report.oversized = oversized.finish();
    report.classes = classes.into_iter().map(|(c, a)| (c, a.finish())).collect();
    let t = &report.totals;
    report.pass = t.exhaustive.fail + t.exhaustive.error + t.topk.fail + t.topk.error == 0;
    Ok(report)
}

/// The result of a whole run.
#[derive(Debug, Clone)]
pub struct RunOutput {
    /// The oracle agreement checks, when enabled.
    pub agreement: Option<crate::agreement::AgreementReport>,
    /// One report per engine, in the order requested.
    pub reports: Vec<EngineReport>,
    /// Files written.
    pub written: Vec<PathBuf>,
}

/// Run every engine named in `engines` and write reports under
/// `<data>/reports/`.
pub fn run(cfg: &RunConfig, engines: &[String]) -> anyhow::Result<RunOutput> {
    let mut boxed = Vec::new();
    for name in engines {
        boxed.push(crate::make_engine(name)?);
    }
    run_with(cfg, boxed)
}

/// Like [`run`], with engines constructed by the caller (tests inject
/// faulty stubs this way).
pub fn run_with(cfg: &RunConfig, engines: Vec<Box<dyn Engine>>) -> anyhow::Result<RunOutput> {
    // Reports and truth are stamped with EVAL_RULES: an engine under any
    // other rules is refused before anything runs (review M4).
    for e in &engines {
        crate::check_eval_rules(e.as_ref())?;
    }
    cfg.disk_guard().check_now("before the run")?;
    let manifest = load_manifest(cfg)?;
    let queries = load_queries(cfg)?;
    if queries.is_empty() {
        bail!("no queries selected");
    }
    let truth = load_truth(cfg, &manifest, &queries)?;
    let mut written = Vec::new();
    let agreement = if cfg.agreement.enabled() {
        let a = crate::agreement::run_agreement(cfg, &manifest, &queries, &truth)?;
        written.extend(crate::report::write_agreement(&cfg.data, &cfg.tier, &a)?);
        let md = written
            .iter()
            .find(|p| p.extension().is_some_and(|e| e == "md"))
            .map_or_else(String::new, |p| p.display().to_string());
        if a.critical > 0 {
            bail!(
                "CRITICAL: {} oracle agreement check(s) disagree with {} truth; engines were not \
                 judged. See {md}",
                a.critical,
                truth.source,
            );
        }
        if !a.not_enough_conclusive.is_empty() {
            bail!(
                "oracle agreement inconclusive: {}; engines were not judged. See {md}",
                a.not_enough_conclusive.join("; "),
            );
        }
        Some(a)
    } else {
        None
    };
    let mut reports = Vec::new();
    for mut engine in engines {
        let report = evaluate_engine(cfg, engine.as_mut(), &manifest, &queries, &truth)?;
        // Drop the engine (and any server it runs) before the next one.
        drop(engine);
        reports.push(report);
    }
    written.extend(crate::report::write_reports(
        &cfg.data, &cfg.tier, &reports,
    )?);
    Ok(RunOutput {
        agreement,
        reports,
        written,
    })
}
