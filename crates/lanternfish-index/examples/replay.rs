//! P2.6-lite replay: incremental updates on a real tier against
//! from-scratch rebuilds, step by step.
//!
//! ```text
//! cargo run --release -p lanternfish-index --example replay -- \
//!     --manifest $LANTERNFISH_DATA/manifests/T0.json \
//!     --queries $LANTERNFISH_DATA/queries/T0/dev.jsonl \
//!     --work $LANTERNFISH_DATA/tmp/p26-replay --out report.json
//! ```
//!
//! - **History.** `--repos` repos of the manifest are replayed: each one's
//!   default branch starts `--depth` first-parent commits behind its
//!   pinned commit (read-only `git log` on the mirror; shallow mirrors are
//!   refused), and the pushes are synthesized as manifests only (the
//!   mirrors are never written). The other repos keep their pinned refs.
//! - **Pushes.** A fixed schedule cycles through one-commit pushes,
//!   multi-commit pushes, a new branch near the tip, a new tag, a force push
//!   (rewind), and deletes of a replayed branch and of a real one; the
//!   default branch is never deleted. One step compacts instead.
//! - **Checks, per step.** The incrementally updated index must equal a
//!   fresh build of the same manifest: the occurrence multiset; the
//!   exhaustive answer of every query in the sample (a per-class sample of
//!   `--queries`, plus literals cut from the overlay's added blobs and from
//!   random base blobs), by a BLAKE3 digest of the canonical stream; and
//!   every top-k answer (k = 20), group by group against the fresh
//!   exhaustive stream, with completeness.
//! - **Cost.** Update and rebuild times and bytes written per step
//!   (non-gating on the dev box).
//! - **Disk.** Free space on the work volume is checked before every build;
//!   the run aborts below `--min-free-gb`.
//!
//! Exits non-zero on any difference.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::time::Instant;

use anyhow::{Context, Result, bail, ensure};
use clap::Parser;
use lanternfish_core::git::git_cmd;
use lanternfish_core::{Engine, HitSink, Manifest, Query, RefEntry, SearchOpts, check_group_order};
use lanternfish_index::snapshot::{DocRef, RefSource};
use lanternfish_index::{NON_GATING_LABEL, SpikeEngine};
use rand::{Rng, SeedableRng};
use rand_chacha::ChaCha8Rng;

#[derive(Debug, Parser)]
struct Args {
    /// Manifest of the tier to replay.
    #[arg(long)]
    manifest: PathBuf,
    /// Query set (JSONL) to sample from.
    #[arg(long)]
    queries: PathBuf,
    /// Scratch directory (two indexes are kept here).
    #[arg(long)]
    work: PathBuf,
    /// JSON report.
    #[arg(long)]
    out: PathBuf,
    /// Repos replayed.
    #[arg(long, default_value_t = 8)]
    repos: usize,
    /// Commits of history behind each replayed repo's pin.
    #[arg(long, default_value_t = 12)]
    depth: usize,
    /// Steps.
    #[arg(long, default_value_t = 14)]
    steps: usize,
    /// Sampled queries per class.
    #[arg(long, default_value_t = 5)]
    per_class: usize,
    /// Keep only this many of the repos that are not replayed (seeded
    /// choice; default all): a smaller tier when disk is short.
    #[arg(long)]
    other_repos: Option<usize>,
    /// Measure update cost only: no fresh builds, no checks, no
    /// compaction step (one index on disk; the rebuild cost is the base
    /// build's).
    #[arg(long)]
    cost_only: bool,
    /// Seed.
    #[arg(long, default_value_t = 1)]
    seed: u64,
    /// Abort when the work volume has less free space (GB).
    #[arg(long, default_value_t = 30)]
    min_free_gb: u64,
}

/// Free GB on the volume holding `p` (`df -k`).
fn free_gb(p: &Path) -> Result<f64> {
    let out = std::process::Command::new("/bin/df")
        .arg("-k")
        .arg(p)
        .env("LC_ALL", "C")
        .output()
        .context("running df")?;
    let text = String::from_utf8_lossy(&out.stdout);
    let line = text.lines().nth(1).context("df output")?;
    let avail: u64 = line
        .split_whitespace()
        .nth(3)
        .context("df columns")?
        .parse()
        .context("df avail")?;
    Ok(avail as f64 / (1024.0 * 1024.0))
}

/// Free GB, refusing to go on unless a build of `need_gb` stays above
/// the floor.
fn check_disk(a: &Args, need_gb: f64) -> Result<f64> {
    let gb = free_gb(&a.work)?;
    ensure!(
        gb > a.min_free_gb as f64 + need_gb,
        "only {gb:.1} GB free on the work volume (floor {} GB, next step needs {need_gb:.1} GB): \
         aborting",
        a.min_free_gb
    );
    Ok(gb)
}

/// Bytes under `dir`.
fn dir_bytes(dir: &Path) -> Result<u64> {
    let mut n = 0;
    for e in std::fs::read_dir(dir)? {
        let e = e?;
        let md = e.metadata()?;
        n += if md.is_dir() {
            dir_bytes(&e.path())?
        } else {
            md.len()
        };
    }
    Ok(n)
}

/// First-parent history (commit, tree) ending at `tip`, oldest first.
fn history(mirror: &Path, tip: &str, depth: usize) -> Result<Vec<(String, String)>> {
    let out = git_cmd(mirror)
        .args(["rev-parse", "--is-shallow-repository"])
        .output()?;
    ensure!(
        String::from_utf8_lossy(&out.stdout).trim() == "false",
        "{} is shallow",
        mirror.display()
    );
    let out = git_cmd(mirror)
        .args(["log", "--first-parent", "--format=%H %T"])
        .arg(format!("-n{}", depth + 1))
        .arg(tip)
        .output()?;
    ensure!(out.status.success(), "git log in {}", mirror.display());
    let mut v: Vec<(String, String)> = String::from_utf8(out.stdout)?
        .lines()
        .map(|l| {
            let (c, t) = l.split_once(' ').context("git log line")?;
            Ok((c.to_owned(), t.to_owned()))
        })
        .collect::<Result<_>>()?;
    v.reverse();
    Ok(v)
}

/// BLAKE3 of a canonical streamed answer, checking the order contract.
#[derive(Default)]
struct Digest {
    last: Option<lanternfish_core::GroupKey>,
    h: blake3::Hasher,
    groups: u64,
    lines: u64,
    /// Groups to capture whole (top-k checks).
    want: BTreeSet<(String, String, String)>,
    captured: BTreeMap<(String, String, String), Vec<u64>>,
}

impl HitSink for Digest {
    fn group(&mut self, repo: &str, r: &str, p: &str, lines: &[u64]) -> Result<()> {
        check_group_order(&mut self.last, repo, r, p, lines)?;
        for s in [repo, r, p] {
            self.h.update(&(s.len() as u64).to_le_bytes());
            self.h.update(s.as_bytes());
        }
        self.h.update(&(lines.len() as u64).to_le_bytes());
        for l in lines {
            self.h.update(&l.to_le_bytes());
        }
        self.groups += 1;
        self.lines += lines.len() as u64;
        let key = (repo.to_owned(), r.to_owned(), p.to_owned());
        if self.want.contains(&key) {
            self.captured.insert(key, lines.to_vec());
        }
        Ok(())
    }
}

fn stream(e: &SpikeEngine, q: &Query, want: BTreeSet<(String, String, String)>) -> Result<Digest> {
    let mut d = Digest {
        want,
        ..Default::default()
    };
    let r = e.search_stream(q, &SearchOpts::exhaustive(), &mut d)?;
    ensure!(r.complete, "{}: exhaustive answer incomplete", q.id);
    Ok(d)
}

/// Compare one query; returns (hits, groups) of the answer.
fn check_query(inc: &SpikeEngine, fresh: &SpikeEngine, q: &Query) -> Result<(u64, u64)> {
    let a = stream(inc, q, BTreeSet::new())?;
    let b = stream(fresh, q, BTreeSet::new())?;
    ensure!(
        a.h.finalize() == b.h.finalize(),
        "{}: exhaustive answers differ (incremental {} groups / {} lines, fresh {} / {})",
        q.id,
        a.groups,
        a.lines,
        b.groups,
        b.lines
    );
    // Top-k: every returned group whole, min(k, groups) of them.
    let k = 20;
    let r = inc.search(
        q,
        &SearchOpts {
            k: Some(k),
            ..Default::default()
        },
    )?;
    let mut got: BTreeMap<(String, String, String), Vec<u64>> = BTreeMap::new();
    for h in &r.hits {
        got.entry((h.repo.clone(), h.ref_name.clone(), h.path.clone()))
            .or_default()
            .push(h.line_number);
    }
    for v in got.values_mut() {
        v.sort_unstable();
    }
    let truth = stream(fresh, q, got.keys().cloned().collect())?;
    ensure!(
        got.len() as u64 == (k as u64).min(truth.groups),
        "{}: top-{k} returned {} groups of {}",
        q.id,
        got.len(),
        truth.groups
    );
    ensure!(
        r.complete == (truth.groups <= k as u64),
        "{}: top-{k} complete flag",
        q.id
    );
    ensure!(
        got == truth.captured,
        "{}: top-{k} groups differ from the truth",
        q.id
    );
    Ok((b.lines, b.groups))
}

fn cut_literal(rng: &mut ChaCha8Rng, content: &[u8], id: String) -> Option<Query> {
    let lines: Vec<&[u8]> = lanternfish_core::split_lines(content)
        .map(|(_, l)| l)
        .filter(|l| l.len() >= 8)
        .collect();
    if lines.is_empty() {
        return None;
    }
    let l = lines[rng.random_range(0..lines.len())];
    let a = rng.random_range(0..l.len() - 4);
    let b = (a + rng.random_range(6..=40)).min(l.len());
    let s = std::str::from_utf8(&l[a..b]).ok()?;
    let q = Query {
        id,
        class: lanternfish_core::QueryClass::C1,
        pattern: s.to_owned(),
        is_regex: false,
        case_sensitive: true,
        filters: Default::default(),
        k: None,
    };
    q.validate().ok().map(|()| q)
}

/// The push schedule (cycled).
const SCHEDULE: [&str; 7] = [
    "advance-1",
    "new-branch",
    "advance-1",
    "advance-3",
    "new-tag",
    "force-push",
    "delete",
];

fn main() -> Result<()> {
    let a = Args::parse();
    std::fs::create_dir_all(&a.work)?;
    let free_start = check_disk(&a, 2.0)?;
    let pinned = Manifest::load(&a.manifest)?;
    let mut rng = ChaCha8Rng::seed_from_u64(a.seed);

    // Replayed repos: a seeded choice, smallest ref counts excluded (they
    // have nothing to delete).
    let mut ids: Vec<String> = pinned
        .repos
        .iter()
        .filter(|r| r.refs.len() >= 3)
        .map(|r| r.repo_id.clone())
        .collect();
    let mut chosen = Vec::new();
    while chosen.len() < a.repos && !ids.is_empty() {
        chosen.push(ids.remove(rng.random_range(0..ids.len())));
    }
    chosen.sort();
    let mut hist: BTreeMap<String, Vec<(String, String)>> = BTreeMap::new();
    let mut m = pinned.clone();
    if let Some(keep) = a.other_repos {
        let mut others: Vec<String> = m
            .repos
            .iter()
            .filter(|r| !chosen.contains(&r.repo_id))
            .map(|r| r.repo_id.clone())
            .collect();
        let mut kept = Vec::new();
        while kept.len() < keep && !others.is_empty() {
            kept.push(others.remove(rng.random_range(0..others.len())));
        }
        m.repos
            .retain(|r| chosen.contains(&r.repo_id) || kept.contains(&r.repo_id));
    }
    for id in &chosen {
        let r = m
            .repos
            .iter_mut()
            .find(|r| &r.repo_id == id)
            .context("repo")?;
        let tip = r
            .refs
            .iter()
            .find(|f| f.name == r.default_branch)
            .context("default branch")?
            .commit
            .clone();
        let h = history(&r.mirror_path, &tip, a.depth)?;
        ensure!(h.len() > 4, "{id}: history too short");
        let start = &h[0];
        let d = r.default_branch.clone();
        let f = r.refs.iter_mut().find(|f| f.name == d).context("default")?;
        f.commit.clone_from(&start.0);
        f.root_tree.clone_from(&start.1);
        hist.insert(id.clone(), h);
    }
    m.validate()?;

    // Sampled queries: per class, the first `per_class` by BLAKE3(seed, id).
    let all = lanternfish_core::query::read_queries_jsonl(&a.queries)?;
    let mut by_class: BTreeMap<String, Vec<(blake3::Hash, Query)>> = BTreeMap::new();
    for q in all {
        let h = blake3::hash(format!("p26-replay|{}|{}", a.seed, q.id).as_bytes());
        by_class
            .entry(q.class.as_str().to_owned())
            .or_default()
            .push((h, q));
    }
    let mut sample = Vec::new();
    for v in by_class.values_mut() {
        v.sort_by(|x, y| x.0.as_bytes().cmp(y.0.as_bytes()));
        sample.extend(v.iter().take(a.per_class).map(|(_, q)| q.clone()));
    }

    let inc_dir = a.work.join("inc");
    let fresh_dir = a.work.join("fresh");
    std::fs::create_dir_all(&inc_dir)?;
    std::fs::create_dir_all(&fresh_dir)?;
    let mut inc = SpikeEngine::legacy_d2();
    let t = Instant::now();
    inc.index(&m, &inc_dir)?;
    let base_secs = t.elapsed().as_secs_f64();
    // A build writes about the base's size; keep 20% slack.
    let base_bytes = dir_bytes(&inc_dir)?;
    let build_gb = 1.2 * base_bytes as f64 / (1u64 << 30) as f64;
    eprintln!(
        "base: {} repos ({} replayed), {} refs, built in {base_secs:.1} s [{NON_GATING_LABEL}]",
        m.repos.len(),
        chosen.len(),
        m.ref_count()
    );

    let mut steps = Vec::new();
    let mut failures = 0usize;
    let mut aborted: Option<String> = None;
    let mut n = 0u32;
    for step in 1..=a.steps {
        let op = if step == a.steps / 2 + 1 && !a.cost_only {
            "compact"
        } else {
            SCHEDULE[(step - 1) % SCHEDULE.len()]
        };
        // A force push rewinds a repo whose default branch has history
        // behind it (at least 2 commits past its start); with none, the
        // step advances instead, so no step is a silent no-op.
        let pos = |m: &Manifest, id: &str| -> Option<usize> {
            let r = m.repo(id)?;
            let c = &r.refs.iter().find(|f| f.name == r.default_branch)?.commit;
            hist[id].iter().position(|x| &x.0 == c)
        };
        let candidates: Vec<String> = if op == "force-push" {
            chosen
                .iter()
                .filter(|id| pos(&m, id).is_some_and(|p| p >= 2))
                .cloned()
                .collect()
        } else {
            chosen.clone()
        };
        let (op, candidates) = if candidates.is_empty() {
            ("advance-1", chosen.clone())
        } else {
            (op, candidates)
        };
        let id = candidates[rng.random_range(0..candidates.len())].clone();
        let h = &hist[&id];
        let repo = m
            .repos
            .iter_mut()
            .find(|r| r.repo_id == id)
            .context("repo")?;
        let d = repo.default_branch.clone();
        let at = |c: &str| h.iter().position(|x| x.0 == c);
        let cur = at(&repo
            .refs
            .iter()
            .find(|f| f.name == d)
            .context("default")?
            .commit);
        let set_default = |repo: &mut lanternfish_core::RepoEntry, i: usize| -> Result<()> {
            let f = repo
                .refs
                .iter_mut()
                .find(|f| f.name == d)
                .context("default")?;
            f.commit.clone_from(&h[i].0);
            f.root_tree.clone_from(&h[i].1);
            Ok(())
        };
        let mut detail = String::new();
        match op {
            "advance-1" | "advance-3" => {
                let by = if op == "advance-1" { 1 } else { 3 };
                let from = cur.unwrap_or(0);
                let to = (from + by).min(h.len() - 1);
                set_default(repo, to)?;
                detail = format!("{d} {from} -> {to}");
            }
            "force-push" => {
                let from = cur.unwrap_or(0);
                let to = from.saturating_sub(2);
                set_default(repo, to)?;
                detail = format!("{d} {from} -> {to} (rewind)");
            }
            "new-branch" | "new-tag" => {
                n += 1;
                let name = if op == "new-branch" {
                    format!("refs/heads/lf-replay-{n}")
                } else {
                    format!("refs/tags/lf-replay-{n}")
                };
                let i = rng.random_range(h.len() / 2..h.len());
                repo.refs.push(RefEntry {
                    name: name.clone(),
                    commit: h[i].0.clone(),
                    root_tree: h[i].1.clone(),
                });
                detail = format!("{name} at history {i}");
            }
            "delete" => {
                let others: Vec<usize> = (0..repo.refs.len())
                    .filter(|&j| repo.refs[j].name != d)
                    .collect();
                if !others.is_empty() {
                    let j = others[rng.random_range(0..others.len())];
                    detail = format!("deleted {}", repo.refs[j].name);
                    repo.refs.remove(j);
                }
            }
            _ => {}
        }
        m.sort();
        m.validate()?;
        // The previous fresh build is not needed any more: free its space
        // before a compaction writes a second base.
        if fresh_dir.exists() {
            std::fs::remove_dir_all(&fresh_dir)?;
        }
        std::fs::create_dir_all(&fresh_dir)?;
        // Cost-only steps write an overlay only.
        let need = if a.cost_only { 0.2 } else { build_gb };
        let free = match check_disk(&a, need) {
            Ok(f) => f,
            Err(e) => {
                aborted = Some(format!("{e:#}"));
                eprintln!("{e:#}");
                break;
            }
        };
        let t = Instant::now();
        let stats = if op == "compact" {
            inc.compact(&m, &inc_dir)?
        } else {
            inc.update(&m, &inc_dir)?
        };
        let update_secs = t.elapsed().as_secs_f64();
        if a.cost_only {
            eprintln!(
                "step {step} {op} {id} {detail}: update {update_secs:.3} s, {} bytes written \
                 (base build {base_secs:.1} s) [{NON_GATING_LABEL}]",
                stats.index_bytes
            );
            steps.push(serde_json::json!({
                "step": step,
                "op": op,
                "repo": id,
                "detail": detail,
                "update_secs": update_secs,
                "free_gb_before": free,
                "update_stats": stats.extra,
                "update_index_bytes": stats.index_bytes,
            }));
            continue;
        }
        if let Err(e) = check_disk(&a, build_gb) {
            aborted = Some(format!("{e:#}"));
            eprintln!("{e:#}");
            break;
        }
        let mut fresh = SpikeEngine::legacy_d2();
        let t = Instant::now();
        fresh.index(&m, &fresh_dir)?;
        let rebuild_secs = t.elapsed().as_secs_f64();

        // Checks.
        let t = Instant::now();
        let snap = inc.snapshot().context("no snapshot")?;
        let occ_ok = snap.occurrences()? == fresh.snapshot().context("fresh")?.occurrences()?;
        let mut qs = sample.clone();
        if let Some(data) = snap.overlay_data() {
            let adds: Vec<DocRef> = data
                .refs
                .iter()
                .filter_map(|r| match &r.source {
                    RefSource::Derived { adds, .. } => Some(adds.iter().map(|a| a.doc)),
                    RefSource::Base { .. } => None,
                })
                .flatten()
                .collect();
            for j in 0..adds.len().min(6) {
                let content = match adds[rng.random_range(0..adds.len())] {
                    DocRef::Base(d) => snap.base().content(d)?,
                    DocRef::Overlay(d) => snap.overlay_index().context("overlay")?.content(d)?,
                };
                qs.extend(cut_literal(&mut rng, content, format!("add-{step}-{j}")));
            }
        }
        for j in 0..4 {
            let dd = rng.random_range(0..snap.base().n_docs());
            qs.extend(cut_literal(
                &mut rng,
                snap.base().content(dd)?,
                format!("base-{step}-{j}"),
            ));
        }
        let mut errors = Vec::new();
        let (mut hits, mut groups) = (0u64, 0u64);
        if !occ_ok {
            errors.push("occurrences differ".to_owned());
        }
        for q in &qs {
            match check_query(&inc, &fresh, q) {
                Ok((h, g)) => {
                    hits += h;
                    groups += g;
                }
                Err(e) => errors.push(format!("{e:#}")),
            }
        }
        let check_secs = t.elapsed().as_secs_f64();
        failures += errors.len();
        eprintln!(
            "step {step} {op} {id} {detail}: update {update_secs:.3} s, rebuild {rebuild_secs:.1} s, \
             {} queries ({hits} hits) {} [{NON_GATING_LABEL}]",
            qs.len(),
            if errors.is_empty() { "ok" } else { "FAIL" }
        );
        for e in &errors {
            eprintln!("  {e}");
        }
        steps.push(serde_json::json!({
            "step": step,
            "op": op,
            "repo": id,
            "detail": detail,
            "update_secs": update_secs,
            "rebuild_secs": rebuild_secs,
            "check_secs": check_secs,
            "free_gb_before": free,
            "update_stats": stats.extra,
            "update_index_bytes": stats.index_bytes,
            "queries": qs.len(),
            "truth_hits": hits,
            "truth_groups": groups,
            "occurrences_equal": occ_ok,
            "errors": errors,
        }));
    }
    let report = serde_json::json!({
        "label": NON_GATING_LABEL,
        "manifest": a.manifest,
        "replayed_repos": chosen,
        "depth": a.depth,
        "seed": a.seed,
        "sample_per_class": a.per_class,
        "sampled_queries": sample.len(),
        "base_build_secs": base_secs,
        "base_bytes": base_bytes,
        "repos": m.repos.len(),
        "refs": m.ref_count(),
        "aborted": aborted,
        "free_gb_start": free_start,
        "steps": steps,
        "failures": failures,
    });
    std::fs::write(&a.out, serde_json::to_string_pretty(&report)?)?;
    // Both indexes are scratch: free the space.
    for d in [&inc_dir, &fresh_dir] {
        std::fs::remove_dir_all(d)?;
    }
    if failures > 0 {
        bail!("{failures} differences between the incremental index and the rebuilds");
    }
    if let Some(e) = aborted {
        bail!("aborted: {e}");
    }
    eprintln!("replay passed: {} steps, 0 differences", a.steps);
    Ok(())
}
