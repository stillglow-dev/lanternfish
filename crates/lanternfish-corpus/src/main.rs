use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};

use anyhow::{Context, Result, bail};
use clap::{Parser, Subcommand};
use lanternfish_core::{DataLayout, Manifest};
use lanternfish_corpus::dedup::{self, RepoMeta, human_bytes};
use lanternfish_corpus::manifest::build_manifest;
use lanternfish_corpus::mirror::{MirrorOptions, MirrorRecord, MirrorState};
use lanternfish_corpus::tier::{StrataRequirements, TierFile};
use lanternfish_corpus::{mirror_tier, now_stamp, probe_remotes, report_dir};

use lanternfish_core::NON_GATING_LABEL;

/// Corpus tooling: select, mirror, manifest and dedup-report a tier.
#[derive(Debug, Parser)]
#[command(name = "lanternfish-corpus", version)]
struct Cli {
    /// Data root (default: $LANTERNFISH_DATA or $HOME/lanternfish-data).
    #[arg(long, global = true)]
    data: Option<PathBuf>,
    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(Debug, Subcommand)]
enum Cmd {
    /// Validate a tier file and report its strata coverage.
    Select {
        /// Tier file, e.g. corpus/tiers/t0.toml.
        tier_file: PathBuf,
        /// Probe every remote with `git ls-remote`.
        #[arg(long)]
        check_remote: bool,
        /// Concurrent probes.
        #[arg(long, default_value_t = 16)]
        jobs: usize,
        /// Enforce the T0 strata requirements (exit non-zero on a shortfall).
        #[arg(long)]
        require_t0_strata: bool,
    },
    /// Mirror a tier's repos into <data>/mirrors (resumable).
    Mirror {
        /// Tier file.
        tier_file: PathBuf,
        /// Concurrent fetches.
        #[arg(long, default_value_t = 8)]
        jobs: usize,
        /// Refetch repos that are already mirrored or quarantined.
        #[arg(long)]
        refresh: bool,
        /// Only these repo ids.
        #[arg(long)]
        only: Vec<String>,
    },
    /// Write <data>/manifests/<tier>.json from the finished mirrors.
    Manifest {
        /// Tier file.
        tier_file: PathBuf,
        /// Override the tier's max_refs.
        #[arg(long)]
        max_refs: Option<usize>,
    },
    /// Write the dedup report (Markdown + JSON) under <data>/reports.
    DedupReport {
        /// Tier file (for languages and fork clusters).
        tier_file: PathBuf,
        /// Manifest to report on (default: <data>/manifests/<tier>.json).
        #[arg(long)]
        manifest: Option<PathBuf>,
        /// Skip counting unique tree OIDs (saves one ls-tree pass).
        #[arg(long)]
        no_trees: bool,
    },
}

fn main() -> Result<()> {
    let cli = Cli::parse();
    let layout = cli.data.map_or_else(DataLayout::from_env, DataLayout::new);
    let opts = MirrorOptions::new(layout.mirrors(), layout.tmp().join("mirror-logs"));
    match cli.cmd {
        Cmd::Select {
            tier_file,
            check_remote,
            jobs,
            require_t0_strata,
        } => select(
            &layout,
            &opts,
            &tier_file,
            check_remote,
            jobs,
            require_t0_strata,
        ),
        Cmd::Mirror {
            tier_file,
            jobs,
            refresh,
            only,
        } => {
            let opts = MirrorOptions { refresh, ..opts };
            mirror(&layout, &opts, &tier_file, jobs, &only)
        }
        Cmd::Manifest {
            tier_file,
            max_refs,
        } => manifest(&layout, &opts, &tier_file, max_refs),
        Cmd::DedupReport {
            tier_file,
            manifest,
            no_trees,
        } => dedup_report(&layout, &tier_file, manifest, !no_trees),
    }
}

fn select(
    layout: &DataLayout,
    opts: &MirrorOptions,
    tier_file: &PathBuf,
    check_remote: bool,
    jobs: usize,
    require_t0: bool,
) -> Result<()> {
    let tier = TierFile::load(tier_file)?;
    let summary = tier.summary();
    println!(
        "tier {}: {} repos, max_refs {}",
        tier.name, summary.repos, tier.max_refs
    );
    println!("  langs:    {:?}", summary.langs);
    println!("  strata:   {:?}", summary.strata);
    println!("  hosts:    {:?}", summary.hosts);
    println!("  schemes:  {:?}", summary.schemes);
    println!("  clusters: {:?}", summary.clusters);
    let problems = StrataRequirements::T0.check(&tier);
    for p in &problems {
        println!("  strata shortfall (T0 requirements): {p}");
    }
    let mut probes = Vec::new();
    if check_remote {
        probes = probe_remotes(&tier, opts, jobs)?;
        let failed: Vec<_> = probes.iter().filter(|p| p.error.is_some()).collect();
        for p in &failed {
            println!(
                "  UNREACHABLE {}: {}",
                p.repo_id,
                p.error.as_deref().unwrap_or("")
            );
        }
        println!(
            "  remotes: {} reachable, {} failed",
            probes.len() - failed.len(),
            failed.len()
        );
    }
    let dir = report_dir(&layout.reports(), &format!("select-{}", tier.name))?;
    let json = serde_json::json!({
        "tier": tier.name,
        "tier_file": tier_file,
        "summary": summary,
        "strata_shortfalls": problems,
        "probes": probes,
    });
    std::fs::write(
        dir.join("selection.json"),
        serde_json::to_string_pretty(&json)? + "\n",
    )?;
    println!("wrote {}", dir.join("selection.json").display());
    if require_t0 && !problems.is_empty() {
        bail!("tier {} misses the T0 strata requirements", tier.name);
    }
    if probes.iter().any(|p| p.error.is_some()) {
        bail!("some remotes are unreachable");
    }
    Ok(())
}

fn mirror(
    layout: &DataLayout,
    opts: &MirrorOptions,
    tier_file: &PathBuf,
    jobs: usize,
    only: &[String],
) -> Result<()> {
    let tier = TierFile::load(tier_file)?;
    for o in only {
        if tier.repo(o).is_none() {
            bail!("--only {o}: not in tier {}", tier.name);
        }
    }
    let total = if only.is_empty() {
        tier.repos.len()
    } else {
        only.len()
    };
    let done = AtomicUsize::new(0);
    let records = mirror_tier(&tier, only, opts, jobs, |r: &MirrorRecord| {
        let n = done.fetch_add(1, Ordering::SeqCst) + 1;
        let size = r.object_bytes.map_or("-".to_string(), human_bytes);
        let secs = r
            .fetch_secs
            .map_or(String::new(), |s| format!(" in {s:.0}s"));
        eprintln!(
            "[{n}/{total}] {} {:?} {size}{secs}{}",
            r.repo_id,
            r.state,
            if r.fetch_secs.is_some() {
                format!(" [{NON_GATING_LABEL}]")
            } else {
                String::new()
            }
        );
    })?;
    let mut ok = 0;
    let mut bytes = 0;
    let mut failed = Vec::new();
    let mut quarantined = Vec::new();
    for r in &records {
        match &r.state {
            MirrorState::Mirrored | MirrorState::AlreadyMirrored => {
                ok += 1;
                bytes += r.object_bytes.unwrap_or(0);
            }
            MirrorState::Quarantined { reason } | MirrorState::AlreadyQuarantined { reason } => {
                quarantined.push(format!("{}: {reason}", r.repo_id));
            }
            MirrorState::Failed { error } => failed.push(format!("{}: {error}", r.repo_id)),
        }
    }
    let status_path = layout
        .mirrors()
        .join(format!("{}.mirror-status.json", tier.name));
    std::fs::create_dir_all(layout.mirrors())?;
    // Merge into the existing status so an `--only` run keeps the other rows.
    let mut status: BTreeMap<String, MirrorRecord> = std::fs::read_to_string(&status_path)
        .ok()
        .and_then(|s| serde_json::from_str::<Vec<MirrorRecord>>(&s).ok())
        .unwrap_or_default()
        .into_iter()
        .filter(|r| tier.repo(&r.repo_id).is_some())
        .map(|r| (r.repo_id.clone(), r))
        .collect();
    for r in &records {
        status.insert(r.repo_id.clone(), r.clone());
    }
    let status: Vec<&MirrorRecord> = status.values().collect();
    std::fs::write(&status_path, serde_json::to_string_pretty(&status)? + "\n")?;
    println!(
        "mirrored {ok}/{} repos ({}), {} quarantined, {} failed; status in {}",
        records.len(),
        human_bytes(bytes),
        quarantined.len(),
        failed.len(),
        status_path.display()
    );
    if let Some(target) = tier.target_bytes {
        if bytes > target {
            println!(
                "WARNING: {} exceeds the tier target {}",
                human_bytes(bytes),
                human_bytes(target)
            );
        }
    }
    for q in &quarantined {
        println!("  quarantined {q}");
    }
    for f in &failed {
        println!("  FAILED {f}");
    }
    if !failed.is_empty() {
        bail!("{} repos failed; rerun to resume", failed.len());
    }
    Ok(())
}

fn manifest(
    layout: &DataLayout,
    opts: &MirrorOptions,
    tier_file: &PathBuf,
    max_refs: Option<usize>,
) -> Result<()> {
    let tier = TierFile::load(tier_file)?;
    let path = layout.manifest(&tier.name);
    let dir = path
        .parent()
        .context("manifest path has no parent")?
        .to_path_buf();
    std::fs::create_dir_all(&dir)?;
    let built = build_manifest(&tier, opts, &dir, max_refs.unwrap_or(tier.max_refs))?;
    built.manifest.save(&path)?;
    // Round-trip check: the saved manifest loads and its mirrors open.
    let reloaded = Manifest::load(&path)?;
    for r in &reloaded.repos {
        lanternfish_core::git::GitRepo::open(&r.mirror_path)
            .with_context(|| format!("{}: mirror path does not resolve", r.repo_id))?;
    }
    println!(
        "wrote {}: {} repos, {} refs ({} excluded)",
        path.display(),
        built.manifest.repos.len(),
        built.manifest.ref_count(),
        built.excluded.len()
    );
    for e in &built.excluded {
        println!("  excluded {}: {}", e.repo_id, e.reason);
    }
    Ok(())
}

fn dedup_report(
    layout: &DataLayout,
    tier_file: &PathBuf,
    manifest: Option<PathBuf>,
    count_trees: bool,
) -> Result<()> {
    let tier = TierFile::load(tier_file)?;
    let path = manifest.unwrap_or_else(|| layout.manifest(&tier.name));
    let m = Manifest::load(&path).with_context(|| format!("loading {}", path.display()))?;
    let meta: BTreeMap<String, RepoMeta> = tier
        .repos
        .iter()
        .map(|r| {
            (
                r.repo_id.clone(),
                RepoMeta {
                    lang: r.lang.clone(),
                    cluster: r.cluster.clone(),
                },
            )
        })
        .collect();
    let started = std::time::Instant::now();
    let report = dedup::compute(&m, &meta, count_trees)?;
    let stamp = now_stamp();
    let dir = report_dir(&layout.reports(), &format!("dedup-{}", tier.name))?;
    std::fs::write(
        dir.join("dedup.json"),
        serde_json::to_string_pretty(&report)? + "\n",
    )?;
    std::fs::write(dir.join("dedup.md"), report.to_markdown(&stamp))?;
    let t = &report.totals;
    println!(
        "dedup {}: per-ref {} -> unique {} ({:.2}x); indexable unique {} in {} blobs; mirrors {}",
        report.tier,
        human_bytes(t.per_ref_bytes),
        human_bytes(t.unique_blob_bytes),
        t.overall_ratio,
        human_bytes(t.indexable_unique_bytes),
        t.indexable_unique_blobs,
        human_bytes(report.mirror_bytes_total)
    );
    println!(
        "report computed in {:.1}s ({}); wrote {}",
        started.elapsed().as_secs_f64(),
        NON_GATING_LABEL,
        dir.display()
    );
    Ok(())
}
