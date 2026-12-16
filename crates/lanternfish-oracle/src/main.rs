//! `lanternfish-oracle`: materialize blobs, compute oracle truth sets, and
//! compare oracles (and an engine) three ways.
//!
//! ```text
//! lanternfish-oracle materialize --tier T1
//! lanternfish-oracle run --tier T1 --engine rg   --set v1 --split dev
//! lanternfish-oracle run --tier T1 --engine grep --set v1 --split dev
//! lanternfish-oracle compare --tier T1 --set v1 --a rg --b grep [--engine lanternfish]
//! ```
//!
//! The CLI uses the shared store `<data>/blobs/` and keeps each tier's
//! reverse index at `<data>/blobs/occurrences/<tier>.jsonl`. Truth sets go
//! to `<data>/truth/<tier>/<set>/<engine>/` in the compact format of
//! [`lanternfish_oracle::truth`]: `<query-id>.truth.zst` plus
//! `<query-id>.meta.json` (hit count, digest, cache key). An entry whose key
//! still matches is reused. `run` and `materialize` stop cleanly when the
//! data volume has less than `--min-free-gb` free or the truth cache passes
//! `--max-truth-cache-gb`.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use anyhow::{Context, bail};
use clap::{Args, Parser, Subcommand, ValueEnum};
use lanternfish_core::query::read_queries_jsonl;
use lanternfish_core::{DataLayout, GroupKey, Hit, HitDiff, HitSet, Manifest, Query};
use lanternfish_oracle::guard::{self, DiskGuard, GuardConfig};
use lanternfish_oracle::materialize::materialize;
use lanternfish_oracle::truth::{self, GroupLines, Provenance, SetSummary, TruthKind, TruthReader};
use lanternfish_oracle::{
    BlobStore, ExternalOracle, Loaded, NON_GATING_LABEL, Status, Summary, ThreeWay, Tool,
    TruthCache, compare,
};

#[derive(Debug, Parser)]
#[command(name = "lanternfish-oracle", version, about)]
struct Cli {
    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(Debug, Subcommand)]
enum Cmd {
    /// Write every unique indexable blob of a manifest to the shared store,
    /// plus the tier's reverse index.
    Materialize(MaterializeArgs),
    /// Run an oracle exhaustively over a query set and write truth hit sets.
    Run(RunArgs),
    /// Three-way compare: oracle A vs oracle B (CRITICAL on any difference),
    /// and optionally an engine vs A. Exit code 0 = agree, 1 = engine
    /// failure, 2 = CRITICAL.
    Compare(CompareArgs),
}

/// Which manifest and store to use.
#[derive(Debug, Args)]
struct Corpus {
    /// Tier name (`fixtures`, `T0`, `T1`, ...). Selects
    /// `<data>/manifests/<tier>.json` (or the fixtures manifest).
    #[arg(long, required_unless_present = "manifest")]
    tier: Option<String>,
    /// Explicit manifest path (overrides --tier).
    #[arg(long)]
    manifest: Option<PathBuf>,
    /// Data root (default `$LANTERNFISH_DATA` or $HOME/lanternfish-data).
    #[arg(long)]
    data: Option<PathBuf>,
    /// Blob store (default `<data>/blobs`).
    #[arg(long)]
    store: Option<PathBuf>,
    /// Reverse-index file (default `<store>/occurrences/<tier>.jsonl`).
    #[arg(long)]
    reverse_index: Option<PathBuf>,
}

/// Disk guard thresholds.
#[derive(Debug, Args)]
struct GuardArgs {
    /// Abort cleanly when the data volume has less free space than this (GB).
    #[arg(long, default_value_t = guard::default_min_free_gb())]
    min_free_gb: f64,
    /// Abort cleanly when `<data>/truth/` holds more than this (GB).
    #[arg(long, default_value_t = guard::DEFAULT_MAX_TRUTH_CACHE_GB)]
    max_truth_cache_gb: f64,
}

impl GuardArgs {
    fn guard(&self, layout: &DataLayout) -> DiskGuard {
        DiskGuard::new(
            layout.root(),
            GuardConfig {
                min_free_gb: self.min_free_gb,
                max_truth_cache_gb: self.max_truth_cache_gb,
            },
        )
    }
}

#[derive(Debug, Args)]
struct MaterializeArgs {
    #[command(flatten)]
    corpus: Corpus,
    #[command(flatten)]
    guard: GuardArgs,
}

#[derive(Debug, Clone, Copy, ValueEnum)]
enum OracleName {
    Rg,
    Grep,
}

#[derive(Debug, Args)]
struct RunArgs {
    #[command(flatten)]
    corpus: Corpus,
    /// The oracle to run.
    #[arg(long, value_enum)]
    engine: OracleName,
    /// Query file (JSONL). Defaults to `<data>/queries/<set>/<split>.jsonl`.
    #[arg(long)]
    queries: Option<PathBuf>,
    /// Query set name.
    #[arg(long, required_unless_present = "queries")]
    set: Option<String>,
    /// Query split.
    #[arg(long, default_value = "dev")]
    split: String,
    /// Output directory (default `<data>/truth/<tier>/<set>/<engine>`).
    #[arg(long, required_unless_present = "set")]
    out: Option<PathBuf>,
    /// Truth with more hits than this is stored as per-group counts and
    /// digests only ("oversized"), never as lines.
    #[arg(long, default_value_t = truth::DEFAULT_MAX_TRUTH_HITS)]
    max_truth_hits: u64,
    /// Recompute entries even when the cache key matches.
    #[arg(long)]
    refresh: bool,
    #[command(flatten)]
    guard: GuardArgs,
}

#[derive(Debug, Args)]
struct CompareArgs {
    /// Oracle A: a truth directory (`<id>.meta.json` + `<id>.truth.zst`,
    /// or `<id>.jsonl` hit files), or an engine name when --tier and --set
    /// are given.
    #[arg(long)]
    a: String,
    /// Oracle B, likewise.
    #[arg(long)]
    b: String,
    /// Optional engine answers, likewise.
    #[arg(long)]
    engine: Option<String>,
    /// Tier, to resolve names under `<data>/truth/<tier>/<set>/`.
    #[arg(long, requires = "set")]
    tier: Option<String>,
    /// Query set, to resolve names.
    #[arg(long, requires = "tier")]
    set: Option<String>,
    /// Data root.
    #[arg(long)]
    data: Option<PathBuf>,
    /// Query file: selects the ids to compare and supplies each query's k.
    /// Without it, every entry in A or B is compared.
    #[arg(long)]
    queries: Option<PathBuf>,
    /// Check the engine as top-k (using each query's k) instead of exhaustive.
    #[arg(long, requires = "queries")]
    topk: bool,
    /// Write the full comparison as JSON here.
    #[arg(long)]
    report: Option<PathBuf>,
}

impl Corpus {
    fn layout(&self) -> DataLayout {
        self.data
            .as_ref()
            .map_or_else(DataLayout::from_env, DataLayout::new)
    }

    fn manifest(&self) -> anyhow::Result<Manifest> {
        let layout = self.layout();
        let path = match (&self.manifest, &self.tier) {
            (Some(p), _) => p.clone(),
            (None, Some(t)) if t == "fixtures" => layout.fixtures_manifest(),
            (None, Some(t)) => layout.manifest(t),
            (None, None) => bail!("give --tier or --manifest"),
        };
        Manifest::load(&path).with_context(|| format!("loading manifest {}", path.display()))
    }

    fn store(&self) -> BlobStore {
        BlobStore::new(self.store.clone().unwrap_or_else(|| self.layout().blobs()))
    }

    fn reverse_index(&self, store: &BlobStore, tier: &str) -> PathBuf {
        self.reverse_index.clone().unwrap_or_else(|| {
            store
                .root()
                .join("occurrences")
                .join(format!("{tier}.jsonl"))
        })
    }
}

/// The skip rules of the shared evaluation store and truth caches: the
/// frozen D2 rules every T1 artefact was produced under
/// (`docs/design/content-rules.md` §10). Not the product default.
const EVAL_RULES: lanternfish_core::SkipRules = lanternfish_core::SkipRules::LEGACY_D2;

fn cmd_materialize(a: &MaterializeArgs) -> anyhow::Result<ExitCode> {
    let c = &a.corpus;
    let m = c.manifest()?;
    let mut guard = a.guard.guard(&c.layout());
    guard.check_now("before materializing")?;
    let store = c.store();
    // Exclusive data-root lease on the store while it is written.
    let _lease = lanternfish_core::Lease::exclusive(
        store.root(),
        &format!("lanternfish-oracle materialize {}", m.tier),
    )?;
    let out = c.reverse_index(&store, &m.tier);
    let done = materialize(&m, &EVAL_RULES, &store)?;
    done.index.save(&out)?;
    guard.check_now("after materializing")?;
    let s = &done.index.stats;
    println!(
        "materialized tier {}: {} repos, {} refs, {} occurrences ({} indexed), {} unique blobs \
         ({} bytes; {} written, {} already stored)",
        m.tier,
        s.repos,
        s.refs,
        s.occurrences,
        s.indexed_occurrences,
        s.unique_blobs,
        s.content_bytes,
        done.written,
        done.reused
    );
    println!("skipped: {}", serde_json::to_string(&s.skipped)?);
    println!("store: {}", store.root().display());
    println!("reverse index: {}", out.display());
    println!("elapsed: {:?} ({NON_GATING_LABEL})", s.elapsed);
    Ok(ExitCode::SUCCESS)
}

fn cmd_run(r: &RunArgs) -> anyhow::Result<ExitCode> {
    let layout = r.corpus.layout();
    let mut guard = r.guard.guard(&layout);
    guard.check_now("before the run")?;
    let m = r.corpus.manifest()?;
    let store = r.corpus.store();
    let rev = r.corpus.reverse_index(&store, &m.tier);
    if !rev.exists() {
        bail!(
            "no reverse index at {}; run `lanternfish-oracle materialize` for tier {} first",
            rev.display(),
            m.tier
        );
    }
    let loaded = Loaded::open(&m, &EVAL_RULES, store, &rev)?;
    let tool = match r.engine {
        OracleName::Rg => Tool::Rg,
        OracleName::Grep => Tool::Grep,
    };
    let oracle = ExternalOracle::with_loaded(tool, loaded, EVAL_RULES);
    let qpath = match (&r.queries, &r.set) {
        (Some(p), _) => p.clone(),
        (None, Some(s)) => layout.queries(s, &r.split),
        (None, None) => bail!("give --queries or --set"),
    };
    let queries = read_queries_jsonl(&qpath)?;
    let out = match (&r.out, &r.set) {
        (Some(o), _) => o.clone(),
        (None, Some(s)) => layout.truth_dir(&m.tier, s, tool.name()),
        (None, None) => bail!("give --out or --set"),
    };
    // Exclusive data-root lease on the truth cache while it is written.
    let _lease = lanternfish_core::Lease::exclusive(
        &out,
        &format!("lanternfish-oracle run {}", tool.name()),
    )?;
    let provenance = Provenance::detect(tool.name(), truth::ORACLE_CODE_VERSION, &EVAL_RULES);
    let (cache, freed) = TruthCache::open(&out, &m, provenance, r.max_truth_hits)?;
    guard.sub_truth_bytes(freed);
    let mut total = std::time::Duration::ZERO;
    let (mut cached, mut oversized) = (0usize, 0usize);
    for q in &queries {
        guard.check(&format!("before query {}", q.id))?;
        let key = cache.key(q, &truth::prepared_key(tool, q)?)?;
        if !r.refresh
            && let Some(meta) = cache.lookup(&q.id, &key)?
        {
            cached += 1;
            oversized += usize::from(meta.hits > r.max_truth_hits);
            println!("{}\t{}\t{} hits\tcached", q.id, q.class, meta.hits);
            continue;
        }
        let before = cache.entry_bytes(&q.id);
        let res = oracle
            .search_grouped(q, None)
            .with_context(|| format!("query {}", q.id))?;
        if !res.complete {
            bail!(
                "query {}: oracle result incomplete (a tool run hit its cap)",
                q.id
            );
        }
        let meta = cache.store(&q.id, &key, res.hits(), res.groups())?;
        guard.sub_truth_bytes(before);
        guard.add_truth_bytes(cache.entry_bytes(&q.id));
        let big = meta.kind == TruthKind::GroupDigests;
        oversized += usize::from(meta.hits > r.max_truth_hits);
        total += res.stats.elapsed;
        println!(
            "{}\t{}\t{} hits{}\t{} candidates\t{} matched blobs\t{} bytes\t{:?} ({NON_GATING_LABEL})",
            q.id,
            q.class,
            meta.hits,
            if big {
                " (oversized: counts and digests only)"
            } else {
                ""
            },
            res.stats.candidates.unwrap_or(0),
            res.stats.matched_docs.unwrap_or(0),
            meta.bytes,
            res.stats.elapsed
        );
    }
    println!(
        "{}: {} queries ({cached} cached, {oversized} oversized over {} hits) -> {} \
         ({total:?} total, {NON_GATING_LABEL})",
        tool.name(),
        queries.len(),
        r.max_truth_hits,
        out.display()
    );
    Ok(ExitCode::SUCCESS)
}

fn resolve(arg: &str, c: &CompareArgs) -> PathBuf {
    match (&c.tier, &c.set) {
        (Some(t), Some(s)) if !arg.contains('/') => c
            .data
            .as_ref()
            .map_or_else(DataLayout::from_env, DataLayout::new)
            .truth_dir(t, s, arg),
        _ => PathBuf::from(arg),
    }
}

fn ids_in(dir: &Path) -> anyhow::Result<BTreeSet<String>> {
    let mut ids = BTreeSet::new();
    for e in std::fs::read_dir(dir).with_context(|| format!("reading {}", dir.display()))? {
        let name = e?.file_name().to_string_lossy().into_owned();
        if let Some(id) = name
            .strip_suffix(".meta.json")
            .or_else(|| name.strip_suffix(".jsonl"))
            && !id.starts_with('.')
        {
            ids.insert(id.to_owned());
        }
    }
    Ok(ids)
}

/// One side of a comparison.
enum Side {
    /// A compact truth entry.
    Compact {
        meta: Box<truth::TruthMeta>,
        data: PathBuf,
    },
    /// A hit file (`<id>.jsonl`, e.g. from `lanternfish search --out-dir`).
    Hits(HitSet),
}

impl Side {
    fn load(dir: &Path, id: &str) -> anyhow::Result<Option<Side>> {
        let p = truth::entry_paths(dir, id)?;
        if p.meta.exists() {
            let meta = truth::read_meta(&p.meta)?;
            return Ok(Some(Side::Compact {
                meta: Box::new(meta),
                data: p.data,
            }));
        }
        let jl = dir.join(format!("{id}.jsonl"));
        if jl.exists() {
            return Ok(Some(Side::Hits(HitSet::read_jsonl(&jl)?)));
        }
        Ok(None)
    }

    fn summary(&self) -> anyhow::Result<SetSummary> {
        match self {
            Side::Compact { meta, .. } => Ok(meta.summary()),
            Side::Hits(set) => {
                let groups = set.groups();
                let v: Vec<(&GroupKey, Vec<u64>)> = groups
                    .iter()
                    .map(|(g, l)| (g, l.iter().copied().collect()))
                    .collect();
                truth::digest_unsorted(v.iter().map(|(g, l)| (*g, l.as_slice())))
            }
        }
    }

    /// The hits, or `None` for oversized truth stored without lines.
    fn hit_set(&self) -> anyhow::Result<Option<HitSet>> {
        match self {
            Side::Hits(set) => Ok(Some(set.clone())),
            Side::Compact { meta, data } => {
                if meta.kind != TruthKind::Lines {
                    return Ok(None);
                }
                let mut set = HitSet::new();
                for g in TruthReader::open(data)? {
                    let (g, lines) = g?;
                    let GroupLines::Lines(lines) = lines else {
                        bail!("{}: group digests in a lines file", data.display());
                    };
                    for line_number in lines {
                        set.insert(Hit {
                            repo: g.repo.clone(),
                            ref_name: g.ref_name.clone(),
                            path: g.path.clone(),
                            line_number,
                            line_text: None,
                        });
                    }
                }
                Ok(Some(set))
            }
        }
    }
}

/// A comparison decided from digests and counts alone.
fn digest_only(id: &str, status: Status, a: &SetSummary, b: &SetSummary, note: String) -> ThreeWay {
    ThreeWay {
        query_id: id.to_owned(),
        status,
        a_hits: a.hits as usize,
        b_hits: b.hits as usize,
        oracle_diff: HitDiff::default(),
        engine: None,
        note: Some(note),
    }
}

fn compare_one(
    id: &str,
    a: &Side,
    b: &Side,
    engine: Option<&Side>,
    k: Option<usize>,
) -> anyhow::Result<ThreeWay> {
    let (sa, sb) = (a.summary()?, b.summary()?);
    let se = engine.map(Side::summary).transpose()?;
    let oracles_agree = sa == sb;
    // Equal digests are agreement; no diff is materialized.
    let engine_settled = match (&se, k) {
        (None, _) => true,
        (Some(e), None) => *e == sa,
        (Some(_), Some(_)) => false,
    };
    if oracles_agree && engine_settled {
        return Ok(digest_only(
            id,
            Status::Agree,
            &sa,
            &sb,
            "digests equal".into(),
        ));
    }
    // Something differs (or a top-k check needs lines): decode.
    let ha = a.hit_set()?;
    let hb = if oracles_agree {
        ha.clone()
    } else {
        b.hit_set()?
    };
    let he = engine.map(Side::hit_set).transpose()?;
    match (ha, hb, he) {
        (Some(ha), Some(hb), None) => Ok(compare(id, &ha, &hb, None, k)),
        (Some(ha), Some(hb), Some(Some(he))) => Ok(compare(id, &ha, &hb, Some(&he), k)),
        _ => {
            // Oversized truth: judged by count and digest only.
            let (status, what) = if !oracles_agree {
                (Status::Critical, "oracle digests differ")
            } else if k.is_some() {
                (
                    Status::EngineFailure,
                    "unjudged: top-k needs lines, truth is oversized",
                )
            } else {
                (Status::EngineFailure, "engine digest differs")
            };
            let e = se.map_or_else(String::new, |e| format!(", engine {} hits", e.hits));
            Ok(digest_only(
                id,
                status,
                &sa,
                &sb,
                format!(
                    "{what} (oversized: counts and digests only; A {} hits, B {} hits{e})",
                    sa.hits, sb.hits
                ),
            ))
        }
    }
}

fn cmd_compare(c: &CompareArgs) -> anyhow::Result<ExitCode> {
    let (a_dir, b_dir) = (resolve(&c.a, c), resolve(&c.b, c));
    let e_dir = c.engine.as_ref().map(|e| resolve(e, c));
    let queries: Vec<(String, Option<usize>)> = match &c.queries {
        Some(p) => read_queries_jsonl(p)?
            .into_iter()
            .map(|q: Query| (q.id, q.k))
            .collect(),
        None => {
            let mut ids = ids_in(&a_dir)?;
            ids.extend(ids_in(&b_dir)?);
            ids.into_iter().map(|id| (id, None)).collect()
        }
    };
    let mut results: Vec<ThreeWay> = Vec::new();
    let mut problems = Vec::new();
    for (id, k) in &queries {
        let (a, b) = (Side::load(&a_dir, id)?, Side::load(&b_dir, id)?);
        let (Some(a), Some(b)) = (a, b) else {
            problems.push(format!("{id}: CRITICAL: missing truth in A or B"));
            let mut r = compare(id, &HitSet::new(), &HitSet::new(), None, None);
            r.status = Status::Critical;
            results.push(r);
            continue;
        };
        let engine = match &e_dir {
            Some(d) => match Side::load(d, id)? {
                Some(e) => Some(e),
                None => {
                    problems.push(format!("{id}: engine answer missing"));
                    Some(Side::Hits(HitSet::new()))
                }
            },
            None => None,
        };
        let k = if c.topk { *k } else { None };
        let r = compare_one(id, &a, &b, engine.as_ref(), k)?;
        if r.status != Status::Agree {
            println!(
                "{}\t{}\tA={} B={}\tA-not-B={} B-not-A={}{}{}",
                r.status,
                id,
                r.a_hits,
                r.b_hits,
                r.oracle_diff.missing.len(),
                r.oracle_diff.extra.len(),
                r.engine
                    .as_ref()
                    .map(|e| format!("\tengine: {}", serde_json::to_string(e).unwrap_or_default()))
                    .unwrap_or_default(),
                r.note
                    .as_ref()
                    .map(|n| format!("\t{n}"))
                    .unwrap_or_default()
            );
        }
        results.push(r);
    }
    for p in &problems {
        println!("{p}");
    }
    let summary = Summary::of(&results);
    println!(
        "compared {} queries: {} agree, {} engine failures ({} false negatives), {} CRITICAL",
        summary.queries,
        summary.agree,
        summary.engine_failures,
        summary.engine_false_negatives,
        summary.critical
    );
    if let Some(p) = &c.report {
        let report = serde_json::json!({ "summary": summary, "results": results });
        std::fs::write(p, serde_json::to_string_pretty(&report)? + "\n")
            .with_context(|| format!("writing {}", p.display()))?;
    }
    Ok(match summary.worst() {
        Status::Agree => ExitCode::SUCCESS,
        Status::EngineFailure => ExitCode::from(1),
        Status::Critical => ExitCode::from(2),
    })
}

fn main() -> anyhow::Result<ExitCode> {
    let cli = Cli::parse();
    match &cli.cmd {
        Cmd::Materialize(a) => cmd_materialize(a),
        Cmd::Run(r) => cmd_run(r),
        Cmd::Compare(c) => cmd_compare(c),
    }
}
