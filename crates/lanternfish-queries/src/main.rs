//! `lanternfish-queries`: generate, validate and summarize benchmark query sets.

use std::collections::HashMap;
use std::path::PathBuf;
use std::process::ExitCode;

use anyhow::{Context, Result};
use clap::{Parser, Subcommand};
use lanternfish_core::query::id_collision_key;
use lanternfish_core::{DataLayout, Manifest, Query, QueryClass};
use lanternfish_queries::dialect::{self, Severity};
use lanternfish_queries::{DfRange, GenConfig, generate, stats, write_outputs};

/// Query-set generation and validation.
#[derive(Debug, Parser)]
#[command(name = "lanternfish-queries", version)]
struct Cli {
    /// Data root (default: $LANTERNFISH_DATA or $HOME/lanternfish-data).
    #[arg(long, global = true)]
    data: Option<PathBuf>,
    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(Debug, Subcommand)]
enum Cmd {
    /// Generate dev and held-out query sets for a tier.
    Generate(Box<GenArgs>),
    /// Validate query files (core contract + RE2 ∩ Rust dialect).
    Validate {
        /// JSONL query files.
        #[arg(required = true)]
        files: Vec<PathBuf>,
        /// Accept semantic (byte vs UTF-8) issues; only syntax errors fail.
        #[arg(long)]
        allow_semantic: bool,
    },
    /// Summarize query files per class.
    Stats {
        /// JSONL query files.
        #[arg(required = true)]
        files: Vec<PathBuf>,
        /// Measure exact df per query over this manifest.
        #[arg(long)]
        manifest: Option<PathBuf>,
        /// Print JSON instead of a table.
        #[arg(long)]
        json: bool,
    },
}

#[derive(Debug, clap::Args)]
struct GenArgs {
    /// Tier: picks the default manifest (`fixtures` uses the fixtures manifest).
    #[arg(long, default_value = "T0")]
    tier: String,
    /// Manifest path (default: from the tier).
    #[arg(long)]
    manifest: Option<PathBuf>,
    /// Query-set name (default: the tier).
    #[arg(long)]
    set: Option<String>,
    /// Master seed.
    #[arg(long, default_value_t = 1)]
    seed: u64,
    /// Dev queries per class.
    #[arg(long, default_value_t = 150)]
    dev: usize,
    /// Held-out queries per class.
    #[arg(long, default_value_t = 150)]
    heldout: usize,
    /// Classes, comma-separated (default: C1..C10).
    #[arg(long, value_delimiter = ',')]
    classes: Vec<QueryClass>,
    /// k for top-k queries.
    #[arg(long, default_value_t = 20)]
    k: usize,
    /// C1 df range, lo:hi.
    #[arg(long)]
    c1_df: Option<DfRange>,
    /// C2 df range, lo:hi.
    #[arg(long)]
    c2_df: Option<DfRange>,
    /// C3 minimum df for common literals.
    #[arg(long)]
    c3_min_df: Option<u64>,
    /// C3 minimum df for short (≤ 3 byte) literals.
    #[arg(long)]
    c3_short_min_df: Option<u64>,
    /// C3 maximum df; 0 removes the cap (open-ended, as in the strategy).
    #[arg(long, default_value_t = lanternfish_queries::generate::DEFAULT_C3_MAX_DF)]
    c3_max_df: u64,
    /// C7 maximum df; 0 removes the cap.
    #[arg(long, default_value_t = lanternfish_queries::generate::DEFAULT_C7_MAX_DF)]
    c7_max_df: u64,
    /// C10 base-literal df range, lo:hi.
    #[arg(long)]
    c10_df: Option<DfRange>,
    /// Proposals per missing query per round.
    #[arg(long, default_value_t = 4)]
    oversample: usize,
    /// Maximum measurement rounds.
    #[arg(long, default_value_t = 3)]
    max_rounds: usize,
    /// Line reservoir size.
    #[arg(long, default_value_t = 100_000)]
    reservoir: usize,
}

fn layout(data: Option<PathBuf>) -> DataLayout {
    data.map_or_else(DataLayout::from_env, DataLayout::new)
}

fn read_all(files: &[PathBuf]) -> Result<Vec<Query>> {
    let mut out = Vec::new();
    for f in files {
        out.extend(read_unvalidated(f)?);
    }
    Ok(out)
}

/// Read JSONL without core validation, so `validate` can report every issue.
fn read_unvalidated(path: &PathBuf) -> Result<Vec<Query>> {
    let text =
        std::fs::read_to_string(path).with_context(|| format!("reading {}", path.display()))?;
    text.lines()
        .enumerate()
        .filter(|(_, l)| !l.trim().is_empty())
        .map(|(i, l)| {
            serde_json::from_str(l).with_context(|| format!("{}:{}", path.display(), i + 1))
        })
        .collect()
}

fn cmd_generate(data: DataLayout, a: GenArgs) -> Result<ExitCode> {
    let manifest_path = a.manifest.clone().unwrap_or_else(|| {
        if a.tier == "fixtures" {
            data.fixtures_manifest()
        } else {
            data.manifest(&a.tier)
        }
    });
    let manifest = Manifest::load(&manifest_path)
        .with_context(|| format!("loading manifest {}", manifest_path.display()))?;
    let mut cfg = GenConfig::new(a.set.unwrap_or_else(|| a.tier.clone()));
    cfg.seed = a.seed;
    cfg.dev = a.dev;
    cfg.heldout = a.heldout;
    if !a.classes.is_empty() {
        cfg.classes = a.classes;
    }
    cfg.k = a.k;
    cfg.oversample = a.oversample;
    cfg.max_rounds = a.max_rounds;
    cfg.reservoir = a.reservoir;
    let b = &mut cfg.bands;
    if let Some(r) = a.c1_df {
        b.c1 = r;
    }
    if let Some(r) = a.c2_df {
        b.c2 = r;
    }
    if let Some(n) = a.c3_min_df {
        b.c3_min_df = n;
    }
    if let Some(n) = a.c3_short_min_df {
        b.c3_short_min_df = n;
    }
    b.c3_max_df = (a.c3_max_df > 0).then_some(a.c3_max_df);
    b.c7_max_df = (a.c7_max_df > 0).then_some(a.c7_max_df);
    if let Some(r) = a.c10_df {
        b.c10 = r;
    }
    let started = std::time::Instant::now();
    let g = generate(&manifest, &cfg)?;
    // Cross-check C8 through both oracles before anything is written.
    let rg_index = data.index_dir("rg", &manifest.tier);
    let zero = lanternfish_queries::verify::verify_zero_hit(&manifest, &g, &rg_index)?;
    let written = write_outputs(&data, &g)?;
    let r = &g.report;
    println!(
        "set {} from {} ({} repos, {} refs, {} unique blobs, {} bytes)",
        cfg.set,
        manifest_path.display(),
        r.repos,
        r.refs,
        r.unique_blobs,
        r.content_bytes
    );
    println!("class   dev  held  short  proposed  rej-dialect  rej-band  df(min/med/max)");
    let mut short = 0;
    for c in &r.classes {
        short += c.shortfall;
        let df = |x: Option<u64>| x.map_or("-".to_string(), |v| v.to_string());
        println!(
            "{:<6} {:>4} {:>5} {:>6} {:>9} {:>12} {:>9}  {}/{}/{}",
            c.class.as_str(),
            c.dev,
            c.heldout,
            c.shortfall,
            c.proposed,
            c.rejected_dialect,
            c.rejected_band,
            df(c.df_min),
            df(c.df_median),
            df(c.df_max)
        );
    }
    if let Some(why) = &zero.rebuilt_because {
        println!("C8 zero-hit check: rebuilt the rg index because it did not reopen: {why}");
    }
    println!(
        "C8 zero-hit check: {} queries, 0 hits under rg and grep (rg index {} {})",
        zero.checked,
        if zero.indexed {
            "built at"
        } else {
            "reused from"
        },
        rg_index.display()
    );
    for f in &written.files {
        println!("wrote {}", f.display());
    }
    println!(
        "elapsed {:.2?} [{}]",
        started.elapsed(),
        lanternfish_core::NON_GATING_LABEL
    );
    if short > 0 {
        eprintln!("warning: {short} queries short of the requested sizes (see report.json)");
    }
    Ok(ExitCode::SUCCESS)
}

fn cmd_validate(files: &[PathBuf], allow_semantic: bool) -> Result<ExitCode> {
    let min = if allow_semantic {
        Severity::Error
    } else {
        Severity::Semantic
    };
    let mut failed = 0usize;
    let mut total = 0usize;
    for f in files {
        let qs = read_unvalidated(f)?;
        // collision key -> first id as written (see `id_collision_key`)
        let mut ids = HashMap::new();
        let mut bad = 0usize;
        for q in &qs {
            let key = id_collision_key(&q.id);
            if let Some(first) = ids.get(&key) {
                println!(
                    "{}: {}: error: duplicate id (same as {first:?}, ignoring case)",
                    f.display(),
                    q.id
                );
                bad += 1;
            } else {
                ids.insert(key, q.id.clone());
            }
            if let Err(issues) = dialect::validate(q, min) {
                bad += 1;
                for i in issues {
                    println!("{}: {} {:?}: {i}", f.display(), q.id, q.pattern);
                }
            }
        }
        println!("{}: {} queries, {} invalid", f.display(), qs.len(), bad);
        failed += bad;
        total += qs.len();
    }
    println!("total: {total} queries, {failed} invalid");
    Ok(if failed == 0 {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    })
}

fn cmd_stats(files: &[PathBuf], manifest: Option<PathBuf>, json: bool) -> Result<ExitCode> {
    let qs = read_all(files)?;
    let manifest = manifest.map(Manifest::load).transpose()?;
    let s = stats::summarize(&qs, manifest.as_ref())?;
    if json {
        println!("{}", serde_json::to_string_pretty(&s)?);
        return Ok(ExitCode::SUCCESS);
    }
    println!(
        "class  count  regex  nocase  topk  exh  filt  len(min/med/max)  df(min/med/max)  zero"
    );
    for (c, x) in &s {
        let df = x.df.map_or("-".into(), |[a, b, c]| format!("{a}/{b}/{c}"));
        let zero = x.zero_hit.map_or("-".into(), |z| z.to_string());
        println!(
            "{:<5} {:>6} {:>6} {:>7} {:>5} {:>4} {:>5}  {:>16}  {:>15}  {:>4}",
            c.as_str(),
            x.count,
            x.regex,
            x.case_insensitive,
            x.top_k,
            x.exhaustive,
            x.filtered,
            format!("{}/{}/{}", x.len_min, x.len_median, x.len_max),
            df,
            zero
        );
    }
    Ok(ExitCode::SUCCESS)
}

fn main() -> Result<ExitCode> {
    let cli = Cli::parse();
    let data = layout(cli.data);
    match cli.cmd {
        Cmd::Generate(a) => cmd_generate(data, *a),
        Cmd::Validate {
            files,
            allow_semantic,
        } => cmd_validate(&files, allow_semantic),
        Cmd::Stats {
            files,
            manifest,
            json,
        } => cmd_stats(&files, manifest, json),
    }
}
