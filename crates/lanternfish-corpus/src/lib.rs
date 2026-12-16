//! Lane **corpus**: corpus selection, hardened mirroring into
//! `<data>/mirrors/`, manifest generation into `<data>/manifests/`, and the
//! dedup report. Mirroring uses `lanternfish_core::git::hardened_git` with
//! explicit `+refs/heads/*` / `+refs/tags/*` refspecs; never `--mirror`.
//!
//! The pipeline, one CLI subcommand per step:
//! 1. `select`: load and validate a curated tier file (`corpus/tiers/*.toml`),
//!    check strata coverage, optionally probe every remote;
//! 2. `mirror`: fetch bare mirrors, 8 at a time, resumable, with caps;
//! 3. `manifest`: pin refs (default branch + release branches + version
//!    tags, capped) into `<data>/manifests/<tier>.json`;
//! 4. `dedup-report`: write Markdown + JSON under `<data>/reports/`.

pub mod dedup;
pub mod manifest;
pub mod mirror;
pub mod refs;
pub mod tier;
pub mod toml_lite;

use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result};
use rayon::prelude::*;

use crate::mirror::{Caps, MirrorOptions, MirrorRecord};
use crate::tier::{RepoSpec, TierFile};

/// Lane name, used in logs and reports.
pub const LANE: &str = "corpus";

/// `YYYYMMDD-HHMMSS` in UTC for `secs` since the Unix epoch.
pub fn utc_stamp(secs: u64) -> String {
    let days = (secs / 86_400) as i64;
    let rem = secs % 86_400;
    let (y, m, d) = civil_from_days(days);
    format!(
        "{y:04}{m:02}{d:02}-{:02}{:02}{:02}",
        rem / 3600,
        (rem / 60) % 60,
        rem % 60
    )
}

/// The current time as [`utc_stamp`].
pub fn now_stamp() -> String {
    utc_stamp(
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| d.as_secs()),
    )
}

/// Howard Hinnant's days-to-civil conversion (proleptic Gregorian).
fn civil_from_days(z: i64) -> (i64, u32, u32) {
    let z = z + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    (if m <= 2 { y + 1 } else { y }, m, d)
}

/// A fresh report directory `<reports>/<stamp>-<name>/`.
pub fn report_dir(reports: &Path, name: &str) -> Result<PathBuf> {
    let dir = reports.join(format!("{}-{name}", now_stamp()));
    std::fs::create_dir_all(&dir).with_context(|| format!("creating {}", dir.display()))?;
    Ok(dir)
}

/// Mirror every repo of `tier` (or the subset `only`) with `jobs` concurrent
/// fetches. Results come back in tier order. `progress` is called as each
/// repo finishes.
pub fn mirror_tier<F>(
    tier: &TierFile,
    only: &[String],
    opts: &MirrorOptions,
    jobs: usize,
    progress: F,
) -> Result<Vec<MirrorRecord>>
where
    F: Fn(&MirrorRecord) + Sync,
{
    let specs: Vec<&RepoSpec> = tier
        .repos
        .iter()
        .filter(|r| only.is_empty() || only.iter().any(|o| o == &r.repo_id))
        .collect();
    let pool = rayon::ThreadPoolBuilder::new()
        .num_threads(jobs.max(1))
        .build()
        .context("building mirror thread pool")?;
    Ok(pool.install(|| {
        specs
            .par_iter()
            .map(|spec| {
                let caps = Caps {
                    max_pack_bytes: tier.pack_cap(spec),
                    max_blobs: tier.blob_cap(spec),
                };
                let rec = mirror::mirror_repo(spec, caps, opts);
                progress(&rec);
                rec
            })
            .collect()
    }))
}

/// The result of probing one remote during `select --check-remote`.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct RemoteProbe {
    /// Repo id.
    pub repo_id: String,
    /// The remote default branch, if found.
    pub head: Option<String>,
    /// Heads + tags advertised.
    pub refs: Option<u64>,
    /// Error text, if the probe failed.
    pub error: Option<String>,
}

/// Probe every remote with `ls-remote` (heads and tags only), `jobs` at a
/// time.
pub fn probe_remotes(
    tier: &TierFile,
    opts: &MirrorOptions,
    jobs: usize,
) -> Result<Vec<RemoteProbe>> {
    let pool = rayon::ThreadPoolBuilder::new()
        .num_threads(jobs.max(1))
        .build()?;
    Ok(pool.install(|| {
        tier.repos
            .par_iter()
            .map(|spec| {
                let head = match &spec.default_branch {
                    Some(b) => Ok(b.clone()),
                    None => mirror::remote_head(&spec.url, opts),
                };
                let refs = count_remote_refs(&spec.url);
                let error = match (&head, &refs) {
                    (Err(e), _) | (_, Err(e)) => Some(format!("{e:#}")),
                    _ => None,
                };
                RemoteProbe {
                    repo_id: spec.repo_id.clone(),
                    head: head.ok(),
                    refs: refs.ok(),
                    error,
                }
            })
            .collect()
    }))
}

fn count_remote_refs(url: &str) -> Result<u64> {
    let out = lanternfish_core::git::hardened_git()
        .args(["ls-remote", "--heads", "--tags", "--refs", "--", url])
        .env("GIT_HTTP_LOW_SPEED_LIMIT", "1000")
        .env("GIT_HTTP_LOW_SPEED_TIME", "60")
        .stderr(std::process::Stdio::piped())
        .output()?;
    if !out.status.success() {
        anyhow::bail!(
            "ls-remote {url}: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        );
    }
    Ok(out
        .stdout
        .split(|&b| b == b'\n')
        .filter(|l| !l.is_empty())
        .count() as u64)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stamps() {
        assert_eq!(utc_stamp(0), "19700101-000000");
        // 2026-11-27T13:45:07Z
        assert_eq!(utc_stamp(1_795_787_107), "20261127-134507");
        // Leap day 2024-02-29T23:59:59Z
        assert_eq!(utc_stamp(1_709_251_199), "20240229-235959");
    }
}
