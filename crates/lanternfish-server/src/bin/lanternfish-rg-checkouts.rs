//! `lanternfish-rg-checkouts`: write the searchable files of a manifest's
//! refs for `lanternfish-server serve --backend rg --checkouts DIR`
//! (design alt-backends §6.1; the work is in
//! `lanternfish_server::alt::checkouts`).
//!
//! ```text
//! lanternfish-rg-checkouts --manifest M --out DIR [--refs all|default]
//!                          [--repos GLOB] [--min-free-gb 70]
//!                          [--start-check-percent 100] [--dry-run]
//!                          [--index-dir D]
//! ```
//!
//! The checkouts are written under the content rules of the index they are
//! served beside: `--index-dir`'s recorded rules, or the frozen evaluation
//! rules (`LEGACY_D2`) without it. `serve --backend rg` refuses checkouts
//! written under other rules than its snapshot's (fail closed).

use std::path::PathBuf;

use anyhow::{Context, bail};
use clap::Parser;
use lanternfish_core::Manifest;
use lanternfish_server::alt::checkouts::{BuildOpts, RefSelection, build, free_bytes};

/// Write rg checkouts of a manifest's refs (raw searchable blobs, hard-linked).
#[derive(Debug, Parser)]
#[command(version)]
struct Args {
    /// The manifest the lanternfish index was built from.
    #[arg(long)]
    manifest: PathBuf,
    /// Output directory (created; must be empty if it exists).
    #[arg(long)]
    out: PathBuf,
    /// `all` refs, or each repo's `default` branch only.
    #[arg(long, default_value = "all")]
    refs: String,
    /// Only repos whose id matches this glob.
    #[arg(long)]
    repos: Option<String>,
    /// Keep at least this many GB (10^9 bytes) free.
    #[arg(long, default_value_t = 70)]
    min_free_gb: u64,
    /// The start check expects this share (1 to 100 %) of the upper-bound
    /// estimate to be written; 100 is the bound. The recheck every 1,000
    /// files holds `--min-free-gb` against real free space either way.
    #[arg(long, default_value_t = 100, value_parser = clap::value_parser!(u8).range(1..=100))]
    start_check_percent: u8,
    /// Print the estimate and stop.
    #[arg(long)]
    dry_run: bool,
    /// The index the checkouts are served beside: write under its
    /// recorded content rules [default: the evaluation rules, 1 MiB].
    #[arg(long)]
    index_dir: Option<PathBuf>,
}

fn main() -> anyhow::Result<()> {
    let a = Args::parse();
    let refs = match a.refs.as_str() {
        "all" => RefSelection::All,
        "default" => RefSelection::Default,
        other => bail!("unknown --refs {other:?} (all, default)"),
    };
    let m = Manifest::load(&a.manifest).context("manifest")?;
    let rg = std::env::var_os("LANTERNFISH_RG")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("/opt/homebrew/bin/rg"));
    let opts = BuildOpts {
        out: a.out.clone(),
        refs,
        repos: a.repos,
        min_free_bytes: a.min_free_gb.saturating_mul(1_000_000_000),
        start_check_percent: a.start_check_percent,
        dry_run: a.dry_run,
        rg,
        // The rules of the snapshot they are served beside (review LOW);
        // without one, the evaluation arms' frozen D2 rules
        // (content-rules design §10).
        rules: match &a.index_dir {
            Some(d) => lanternfish_index::recorded_rules(d)?,
            None => lanternfish_core::SkipRules::LEGACY_D2,
        },
    };
    let r = build(&m, &opts)?;
    let probe = a
        .out
        .ancestors()
        .find(|p| p.exists())
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("."));
    let free = free_bytes(&probe).map_or("unknown".to_string(), |b| format!("{} MiB", b >> 20));
    println!(
        "refs {} (left out {}), estimate {} MiB (upper bound), free {free}, {} unsafe path(s) \
         that will not be written (not_indexed)",
        r.refs,
        r.refs_not_materialized,
        r.estimate_bytes >> 20,
        r.refused
    );
    if !a.dry_run {
        println!(
            "wrote {} files, {} MiB of unique objects, {} collision(s), {} refused path(s) into {}",
            r.files,
            r.object_bytes >> 20,
            r.collisions,
            r.refused,
            a.out.display()
        );
    }
    Ok(())
}
