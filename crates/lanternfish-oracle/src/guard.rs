//! Disk guard for long oracle and harness runs.
//!
//! A full-T0 run once filled 90 GB of the data volume with cached truth. A
//! [`DiskGuard`] stops a run cleanly, with an error that names the volume,
//! the measured value, the threshold and the flag that sets it, when:
//!
//! - free space on the data volume drops below `--min-free-gb`
//!   ([`DEFAULT_MIN_FREE_GB`], or the `LANTERNFISH_MIN_FREE_GB` environment
//!   variable when the flag is not given; see [`default_min_free_gb`]); or
//! - the truth cache (`<data>/truth/`) grows past `--max-truth-cache-gb`
//!   ([`DEFAULT_MAX_TRUTH_CACHE_GB`]).
//!
//! Callers check before a run and before each unit of work (each truth
//! write, each index build). The truth-cache size is one directory walk at
//! start plus a running counter of the bytes the run writes; free space is
//! probed (`df -Pk`) at most every [`PROBE_INTERVAL`], and always on
//! [`DiskGuard::check_now`]. Every truth entry is written to a temporary
//! file and renamed, with its sidecar last, so an abort leaves only
//! complete entries behind.

use std::fmt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{Context, bail};

/// Default `--min-free-gb` when [`MIN_FREE_GB_ENV`] is not set.
pub const DEFAULT_MIN_FREE_GB: f64 = 40.0;
/// Environment variable that replaces [`DEFAULT_MIN_FREE_GB`] as the default.
///
/// The 40 GB default is sized for a full-corpus run, which can write tens
/// of GB of truth. A run over the fixtures writes kilobytes, so the test
/// gate sets this to a small floor (`scripts/gate.sh`, D57). An explicit
/// `--min-free-gb` still wins.
pub const MIN_FREE_GB_ENV: &str = "LANTERNFISH_MIN_FREE_GB";
/// Default `--max-truth-cache-gb`.
pub const DEFAULT_MAX_TRUTH_CACHE_GB: f64 = 20.0;
/// Free space is re-probed at most this often by [`DiskGuard::check`].
pub const PROBE_INTERVAL: Duration = Duration::from_secs(2);

const GB: f64 = 1e9;

/// The thresholds.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct GuardConfig {
    /// Abort when the data volume has less free space than this (GB, 10⁹).
    pub min_free_gb: f64,
    /// Abort when `<data>/truth/` holds more than this (GB, 10⁹).
    pub max_truth_cache_gb: f64,
}

/// The default `--min-free-gb`: [`MIN_FREE_GB_ENV`] when it holds a finite,
/// non-negative number, otherwise [`DEFAULT_MIN_FREE_GB`].
pub fn default_min_free_gb() -> f64 {
    min_free_gb_from(std::env::var(MIN_FREE_GB_ENV).ok().as_deref())
}

/// A value that does not parse, is negative or is not finite is ignored,
/// which leaves the stricter built-in default in force.
fn min_free_gb_from(value: Option<&str>) -> f64 {
    value
        .and_then(|v| v.trim().parse::<f64>().ok())
        .filter(|v| v.is_finite() && *v >= 0.0)
        .unwrap_or(DEFAULT_MIN_FREE_GB)
}

impl Default for GuardConfig {
    fn default() -> Self {
        GuardConfig {
            min_free_gb: default_min_free_gb(),
            max_truth_cache_gb: DEFAULT_MAX_TRUTH_CACHE_GB,
        }
    }
}

/// Returns the free bytes on the volume holding a path.
pub type FreeSpaceProbe = Arc<dyn Fn(&Path) -> anyhow::Result<u64> + Send + Sync>;

/// Watches free space and the truth cache size; see the module docs.
pub struct DiskGuard {
    data_root: PathBuf,
    truth_root: PathBuf,
    cfg: GuardConfig,
    probe: FreeSpaceProbe,
    truth_bytes: u64,
    last_probe: Option<Instant>,
}

impl fmt::Debug for DiskGuard {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("DiskGuard")
            .field("data_root", &self.data_root)
            .field("truth_root", &self.truth_root)
            .field("cfg", &self.cfg)
            .field("truth_bytes", &self.truth_bytes)
            .finish_non_exhaustive()
    }
}

/// The nearest existing ancestor of `p` (the data root may not exist yet).
fn existing_ancestor(p: &Path) -> &Path {
    let mut cur = p;
    while !cur.exists() {
        match cur.parent() {
            Some(parent) if !parent.as_os_str().is_empty() => cur = parent,
            _ => return Path::new("/"),
        }
    }
    cur
}

/// Free bytes on the volume holding `path`, from POSIX `df -Pk`.
pub fn free_bytes(path: &Path) -> anyhow::Result<u64> {
    let df = ["/bin/df", "/usr/bin/df"]
        .into_iter()
        .map(Path::new)
        .find(|p| p.is_file())
        .context("df not found in /bin or /usr/bin")?;
    let target = existing_ancestor(path);
    let out = Command::new(df)
        .arg("-Pk")
        .arg(target)
        .env_clear()
        .env("LC_ALL", "C")
        .stdin(Stdio::null())
        .output()
        .context("running df")?;
    if !out.status.success() {
        bail!(
            "df -Pk {} failed: {}",
            target.display(),
            String::from_utf8_lossy(&out.stderr).trim()
        );
    }
    parse_df(&String::from_utf8_lossy(&out.stdout))
}

/// The available bytes from `df -Pk` output (fourth column of the second
/// line, in KiB).
fn parse_df(out: &str) -> anyhow::Result<u64> {
    let line = out.lines().nth(1).context("df printed no data line")?;
    let kib: u64 = line
        .split_whitespace()
        .nth(3)
        .with_context(|| format!("unexpected df line {line:?}"))?
        .parse()
        .with_context(|| format!("unexpected df line {line:?}"))?;
    Ok(kib * 1024)
}

/// Total bytes of the regular files under `dir` (0 when it does not exist).
pub fn dir_bytes(dir: &Path) -> u64 {
    let mut total = 0;
    let mut stack = vec![dir.to_path_buf()];
    while let Some(d) = stack.pop() {
        let Ok(rd) = std::fs::read_dir(&d) else {
            continue;
        };
        for e in rd.flatten() {
            match e.file_type() {
                Ok(t) if t.is_dir() => stack.push(e.path()),
                Ok(t) if t.is_file() => total += e.metadata().map_or(0, |m| m.len()),
                _ => {}
            }
        }
    }
    total
}

fn gb(bytes: u64) -> f64 {
    bytes as f64 / GB
}

impl DiskGuard {
    /// A guard over `data_root` (truth cache `<data_root>/truth/`) using
    /// `df` for free space.
    pub fn new(data_root: &Path, cfg: GuardConfig) -> Self {
        Self::with_probe(data_root, cfg, Arc::new(free_bytes))
    }

    /// A guard with a custom free-space probe (tests).
    pub fn with_probe(data_root: &Path, cfg: GuardConfig, probe: FreeSpaceProbe) -> Self {
        let truth_root = data_root.join("truth");
        DiskGuard {
            data_root: data_root.to_path_buf(),
            truth_bytes: dir_bytes(&truth_root),
            truth_root,
            cfg,
            probe,
            last_probe: None,
        }
    }

    /// The thresholds.
    pub fn config(&self) -> GuardConfig {
        self.cfg
    }

    /// Current truth-cache size as tracked.
    pub fn truth_bytes(&self) -> u64 {
        self.truth_bytes
    }

    /// Account for `n` bytes written to the truth cache.
    pub fn add_truth_bytes(&mut self, n: u64) {
        self.truth_bytes = self.truth_bytes.saturating_add(n);
    }

    /// Account for `n` bytes removed from the truth cache.
    pub fn sub_truth_bytes(&mut self, n: u64) {
        self.truth_bytes = self.truth_bytes.saturating_sub(n);
    }

    /// Check both limits; free space is re-probed only if the last probe is
    /// older than [`PROBE_INTERVAL`]. `stage` says what was about to happen.
    pub fn check(&mut self, stage: &str) -> anyhow::Result<()> {
        self.check_truth(stage)?;
        if self
            .last_probe
            .is_none_or(|t| t.elapsed() >= PROBE_INTERVAL)
        {
            self.check_free(stage)?;
        }
        Ok(())
    }

    /// Check both limits, probing free space now.
    pub fn check_now(&mut self, stage: &str) -> anyhow::Result<()> {
        self.check_truth(stage)?;
        self.check_free(stage)
    }

    fn check_truth(&self, stage: &str) -> anyhow::Result<()> {
        let max = self.cfg.max_truth_cache_gb;
        if gb(self.truth_bytes) > max {
            bail!(
                "disk guard: the truth cache {} holds {:.2} GB, more than --max-truth-cache-gb \
                 {max} ({stage}); aborting cleanly. Delete stale truth or raise the limit.",
                self.truth_root.display(),
                gb(self.truth_bytes)
            );
        }
        Ok(())
    }

    fn check_free(&mut self, stage: &str) -> anyhow::Result<()> {
        let free = (self.probe)(&self.data_root).with_context(|| {
            format!(
                "disk guard: probing free space on {}",
                self.data_root.display()
            )
        })?;
        self.last_probe = Some(Instant::now());
        let min = self.cfg.min_free_gb;
        if gb(free) < min {
            bail!(
                "disk guard: only {:.2} GB free on the volume of {}, below --min-free-gb {min} \
                 ({stage}); aborting cleanly.",
                gb(free),
                self.data_root.display()
            );
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};

    #[test]
    fn parses_posix_df() {
        let out = "Filesystem 1024-blocks Used Available Capacity Mounted on\n\
                   /dev/disk3s5 482797652 214919176 229418932 49% /System/Volumes/Data\n";
        assert_eq!(parse_df(out).unwrap(), 229_418_932 * 1024);
        assert!(parse_df("header only\n").is_err());
    }

    #[test]
    fn real_probe_reports_space() {
        let dir = tempfile::tempdir().unwrap();
        assert!(free_bytes(dir.path()).unwrap() > 0);
        // A data root that does not exist yet probes its nearest ancestor.
        assert!(free_bytes(&dir.path().join("a/b/c")).unwrap() > 0);
    }

    #[test]
    fn the_environment_default_is_used_only_when_it_is_a_sane_number() {
        assert_eq!(min_free_gb_from(None), DEFAULT_MIN_FREE_GB);
        assert_eq!(min_free_gb_from(Some("2")), 2.0);
        assert_eq!(min_free_gb_from(Some(" 0.5 ")), 0.5);
        assert_eq!(min_free_gb_from(Some("0")), 0.0);
        for bad in ["", "lots", "-1", "NaN", "inf"] {
            assert_eq!(min_free_gb_from(Some(bad)), DEFAULT_MIN_FREE_GB, "{bad}");
        }
    }

    #[test]
    fn aborts_on_low_free_space_during_a_run() {
        let dir = tempfile::tempdir().unwrap();
        let free = Arc::new(AtomicU64::new(100 * GB as u64));
        let f = Arc::clone(&free);
        // The built-in default, whatever the environment says.
        let cfg = GuardConfig {
            min_free_gb: DEFAULT_MIN_FREE_GB,
            max_truth_cache_gb: DEFAULT_MAX_TRUTH_CACHE_GB,
        };
        let mut g = DiskGuard::with_probe(
            dir.path(),
            cfg,
            Arc::new(move |_| Ok(f.load(Ordering::Relaxed))),
        );
        g.check_now("start").unwrap();
        free.store(39 * GB as u64, Ordering::Relaxed);
        // Rate-limited: the next `check` within the interval does not probe.
        g.check("query 1").unwrap();
        let e = g.check_now("query 2").unwrap_err().to_string();
        assert!(e.contains("--min-free-gb 40"), "{e}");
        assert!(e.contains("39.00 GB free"), "{e}");
        assert!(e.contains("query 2"), "{e}");
    }

    #[test]
    fn aborts_when_the_truth_cache_is_too_big() {
        let dir = tempfile::tempdir().unwrap();
        let truth = dir.path().join("truth/T0/set/rg");
        std::fs::create_dir_all(&truth).unwrap();
        std::fs::write(truth.join("x.truth.zst"), vec![0u8; 3000]).unwrap();
        let cfg = GuardConfig {
            min_free_gb: 0.0,
            max_truth_cache_gb: 4e-6,
        };
        let mut g = DiskGuard::with_probe(dir.path(), cfg, Arc::new(|_| Ok(u64::MAX)));
        assert_eq!(g.truth_bytes(), 3000);
        g.check_now("start").unwrap();
        g.add_truth_bytes(1001);
        let e = g.check("writing Q").unwrap_err().to_string();
        assert!(e.contains("--max-truth-cache-gb"), "{e}");
        g.sub_truth_bytes(2000);
        g.check("writing Q").unwrap();
    }

    #[test]
    fn probe_errors_abort() {
        let dir = tempfile::tempdir().unwrap();
        let mut g = DiskGuard::with_probe(
            dir.path(),
            GuardConfig::default(),
            Arc::new(|_| anyhow::bail!("no df")),
        );
        assert!(g.check_now("start").is_err());
    }
}
