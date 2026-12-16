//! `lanternfish-bench`: run engines over a tier and a query set, check them
//! against oracle truth, and write reports.
//!
//! ```text
//! lanternfish-bench run --engines zoekt,rg-direct,lanternfish --tier fixtures
//! lanternfish-bench run --engines zoekt,rg,lanternfish --tier t0 --queries v1 --classes C1,C4
//! ```

use std::path::PathBuf;
use std::process::ExitCode;
use std::time::Duration;

use clap::{Parser, Subcommand};
use lanternfish_core::{DataLayout, QueryClass};
use lanternfish_harness::runner::{self, OracleChoice, QuerySource, RunConfig, Status};

/// Benchmark and correctness harness.
#[derive(Debug, Parser)]
#[command(name = "lanternfish-bench", version)]
struct Cli {
    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(Debug, Subcommand)]
enum Cmd {
    /// Run engines and compare each against the oracle truth.
    Run(Box<RunArgs>),
    /// List the engines the harness can construct.
    Engines,
}

#[derive(Debug, clap::Args)]
struct RunArgs {
    /// Comma-separated engine names (see `lanternfish-bench engines`).
    #[arg(long, value_delimiter = ',', default_value = "rg-direct")]
    engines: Vec<String>,
    /// Tier: fixtures, T0, T1, T2-fair, T2-full, T3 or train (any case).
    #[arg(long, default_value = "fixtures")]
    tier: String,
    /// Query set: `golden` (fixtures only) or a set under <data>/queries/.
    #[arg(long, default_value = "golden")]
    queries: String,
    /// Split of the query set.
    #[arg(long, default_value = "dev")]
    split: String,
    /// Explicit query JSONL file (overrides --queries). Ids must be unique
    /// ignoring case, and patterns must pass the RE2 ∩ Rust dialect check.
    #[arg(long)]
    queries_file: Option<PathBuf>,
    /// Only these classes, e.g. C1,C4.
    #[arg(long, value_delimiter = ',')]
    classes: Option<Vec<QueryClass>>,
    /// Truth: auto, golden, or an engine name such as rg or rg-direct.
    #[arg(long, default_value = "auto")]
    oracle: String,
    /// Manifest file (default: the tier's manifest under the data root).
    #[arg(long)]
    manifest: Option<PathBuf>,
    /// Data root (default $LANTERNFISH_DATA or $HOME/lanternfish-data).
    #[arg(long)]
    data: Option<PathBuf>,
    /// k for top-k mode when a query sets none.
    #[arg(long, default_value_t = 20)]
    k: usize,
    /// Which modes to run.
    #[arg(long, value_enum, default_value = "both")]
    mode: Mode,
    /// Repetitions per (query, mode); latency only, non-gating.
    #[arg(long, default_value_t = 1)]
    reps: usize,
    /// Per-query budget in milliseconds.
    #[arg(long)]
    budget_ms: Option<u64>,
    /// Reopen existing indexes instead of rebuilding.
    #[arg(long)]
    reuse_index: bool,
    /// Recompute cached oracle truth.
    #[arg(long)]
    refresh_truth: bool,
    /// Oracle agreement: queries per class answered by the second oracle
    /// (grep, or rg when grep is the truth) and compared with the truth.
    /// 0 turns it off. Any difference is CRITICAL and stops the run.
    #[arg(long, default_value_t = 2)]
    agree_per_class: usize,
    /// Oracle agreement: random (query, repo, ref) pairs answered by
    /// `git grep` on the pinned commit (independent of the manifest walk).
    /// 0 turns it off; P0.2 asks for 1000.
    #[arg(long, default_value_t = 20)]
    agree_git_grep_pairs: usize,
    /// Oracle agreement: at least this percentage of all checks must reach
    /// a verdict (agree or critical); otherwise the run stops. Inconclusive
    /// checks (timeouts, PCRE2 limits) never count as agreement.
    #[arg(long, default_value_t = 90)]
    agree_min_conclusive_pct: u32,
    /// Oracle agreement: every class with checks needs at least this many
    /// conclusive ones (or all, if it has fewer); otherwise the run stops.
    #[arg(long, default_value_t = 1)]
    agree_min_conclusive_per_class: usize,
    /// Oracle agreement: at least this percentage of the git grep checks
    /// must be conclusive with non-empty truth in scope (capped by the
    /// non-empty scopes the corpus has); otherwise the run stops. The
    /// sample draws most pairs from non-empty scopes.
    #[arg(long, default_value_t = 50)]
    agree_min_nonempty_pct: u32,
    /// Oracle agreement: per-check deadline in seconds; the second oracle
    /// and git grep are killed at it and the check is inconclusive.
    #[arg(long, default_value_t = 120)]
    agree_timeout_secs: u64,
    /// Engines whose failures are reported but do not fail the exit code
    /// (e.g. `zoekt`, whose known deviations are documented).
    #[arg(long, value_delimiter = ',')]
    allow_fail: Vec<String>,
    /// Truth with more hits than this is stored and judged by count and
    /// digest only, and reported as its own "oversized" row.
    #[arg(long, default_value_t = lanternfish_oracle::truth::DEFAULT_MAX_TRUTH_HITS)]
    max_truth_hits: u64,
    /// Abort cleanly when the data volume has less free space than this (GB).
    #[arg(long, default_value_t = lanternfish_oracle::guard::default_min_free_gb())]
    min_free_gb: f64,
    /// Abort cleanly when `<data>/truth/` holds more than this (GB).
    #[arg(long, default_value_t = lanternfish_oracle::guard::DEFAULT_MAX_TRUTH_CACHE_GB)]
    max_truth_cache_gb: f64,
    /// Deterministic stratified sample: keep N queries per class, ranked by
    /// BLAKE3(seed, id). Truth is computed only for the sample.
    #[arg(long, value_name = "N")]
    sample_per_class: Option<usize>,
    /// Run top-k mode on only M queries per class: the first M of the
    /// per-class sample in the same ranking (a nested subset, so each also
    /// runs exhaustively).
    #[arg(long, value_name = "M")]
    sample_topk: Option<usize>,
    /// Seed of the sampling ranking.
    #[arg(long, default_value_t = 0)]
    seed: u64,
}

#[derive(Debug, Clone, Copy, clap::ValueEnum)]
enum Mode {
    Both,
    Exhaustive,
    Topk,
}

fn main() -> anyhow::Result<ExitCode> {
    match Cli::parse().cmd {
        Cmd::Engines => {
            for n in lanternfish_harness::engine_names() {
                println!("{n}");
            }
            Ok(ExitCode::SUCCESS)
        }
        Cmd::Run(a) => run(*a),
    }
}

fn run(a: RunArgs) -> anyhow::Result<ExitCode> {
    let data = a.data.map_or_else(DataLayout::from_env, DataLayout::new);
    let mut cfg = RunConfig::new(data, &a.tier)?;
    cfg.manifest_path = a.manifest;
    cfg.queries = match (a.queries_file, a.queries.as_str()) {
        (Some(p), _) => QuerySource::File(p),
        (None, "golden") => QuerySource::Golden,
        (None, set) => QuerySource::Set {
            set: set.into(),
            split: a.split,
        },
    };
    cfg.classes = a.classes;
    cfg.oracle = match a.oracle.as_str() {
        "auto" => OracleChoice::Auto,
        "golden" => OracleChoice::Golden,
        other => OracleChoice::Engine(other.into()),
    };
    cfg.k = a.k;
    (cfg.exhaustive, cfg.topk) = match a.mode {
        Mode::Both => (true, true),
        Mode::Exhaustive => (true, false),
        Mode::Topk => (false, true),
    };
    cfg.reps = a.reps.max(1);
    cfg.budget = a.budget_ms.map(Duration::from_millis);
    cfg.reuse_index = a.reuse_index;
    cfg.refresh_truth = a.refresh_truth;
    cfg.agreement = lanternfish_harness::agreement::AgreementConfig {
        per_class: a.agree_per_class,
        git_grep_pairs: a.agree_git_grep_pairs,
        min_conclusive_pct: a.agree_min_conclusive_pct,
        min_conclusive_per_class: a.agree_min_conclusive_per_class,
        timeout_secs: a.agree_timeout_secs,
        min_nonempty_pct: a.agree_min_nonempty_pct,
    };
    cfg.max_truth_hits = a.max_truth_hits;
    cfg.guard = lanternfish_oracle::guard::GuardConfig {
        min_free_gb: a.min_free_gb,
        max_truth_cache_gb: a.max_truth_cache_gb,
    };
    if let (Some(n), Some(m)) = (a.sample_per_class, a.sample_topk) {
        anyhow::ensure!(
            m <= n,
            "--sample-topk {m} must not exceed --sample-per-class {n}"
        );
    }
    cfg.sample = lanternfish_harness::sample::Sampling {
        per_class: a.sample_per_class,
        topk: a.sample_topk,
        seed: a.seed,
    };

    let out = runner::run(&cfg, &a.engines)?;
    if let Some(ag) = &out.agreement {
        println!(
            "oracle agreement vs {} truth: {} agree, {} critical, {} inconclusive",
            ag.truth_source, ag.agree, ag.critical, ag.inconclusive
        );
        for (c, e) in &ag.per_class {
            if e.inconclusive > 0 {
                println!(
                    "  {c}: {} of {} checks inconclusive ({:.1}%)",
                    e.inconclusive,
                    e.checks,
                    100.0 * e.inconclusive_rate
                );
            }
        }
    }
    let mut ok = true;
    println!(
        "tier {} / queries {} — latency: {}",
        cfg.tier,
        cfg.queries.set_name(),
        lanternfish_harness::NON_GATING_LABEL
    );
    for r in &out.reports {
        let t = &r.totals;
        let verdict = if r.pass { "PASS" } else { "FAIL" };
        let allowed = !r.pass && a.allow_fail.contains(&r.engine);
        if !r.pass && !allowed {
            ok = false;
        }
        println!(
            "{:<10} {verdict}{}  truth={}  exhaustive {}/{}  top-k {}/{}  FN={}  errors={}  extra={}  p50/p99 exh {:.2}/{:.2} ms ({})",
            r.engine,
            if allowed { " (allowed)" } else { "" },
            r.truth_source,
            t.exhaustive.pass,
            t.exhaustive.queries,
            t.topk.pass,
            t.topk.queries,
            r.false_negatives(),
            r.errors(),
            t.exhaustive.extra + t.topk.extra,
            t.exhaustive.latency.p50_us as f64 / 1000.0,
            t.exhaustive.latency.p99_us as f64 / 1000.0,
            lanternfish_harness::NON_GATING_LABEL,
        );
        if let Some(e) = &r.index_error {
            println!("           index error: {e}");
        }
        let errors = r
            .queries
            .iter()
            .flat_map(|q| [&q.exhaustive, &q.topk])
            .flatten()
            .filter(|o| o.status == Status::Error)
            .count();
        if errors > 0 {
            println!("           {errors} search errors");
        }
        let o = &r.oversized;
        if o.exhaustive.queries + o.topk.queries > 0 {
            println!(
                "           oversized (> {} truth hits, count + digest only): exhaustive {}/{}  top-k {}/{}",
                r.max_truth_hits,
                o.exhaustive.pass,
                o.exhaustive.queries,
                o.topk.pass,
                o.topk.queries
            );
        }
    }
    for p in out
        .written
        .iter()
        .filter(|p| p.extension().is_some_and(|e| e == "md"))
    {
        println!("report: {}", p.display());
    }
    Ok(if ok {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    })
}
