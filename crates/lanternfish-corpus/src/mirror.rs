//! Hardened, resumable bare mirroring with per-repo caps and quarantine.
//!
//! Each repo is fetched with [`lanternfish_core::git::hardened_git`] and the two
//! explicit refspecs `+refs/heads/*:refs/heads/*` and
//! `+refs/tags/*:refs/tags/*` into a **bare** repository. `--mirror`,
//! `refs/changes/*` and `refs/pull/*` are never used, and no remote is
//! configured (the URL is passed on the command line).
//!
//! Layout under the mirrors root:
//!
//! ```text
//! <host>/<path>.git               finished mirrors (with lanternfish-mirror.json)
//! .staging/<host>/<path>.git      in-progress first fetches (resumed on rerun)
//! .quarantine/<host>/<path>.git   repos that exceeded a cap (with the reason)
//! ```
//!
//! A repo is finished only once its marker file has been written (temp file
//! then rename) and the staging directory renamed into place, so an
//! interrupted run is resumed simply by running again.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow, bail};
use lanternfish_core::git::{self, GitRepo};
use serde::{Deserialize, Serialize};

use crate::tier::RepoSpec;

/// The marker written into every finished or quarantined mirror.
pub const MARKER_FILE: &str = "lanternfish-mirror.json";
/// The two refspecs every fetch uses, and the only ones.
pub const REFSPECS: [&str; 2] = ["+refs/heads/*:refs/heads/*", "+refs/tags/*:refs/tags/*"];

/// Options shared by every repo in one mirror run.
#[derive(Debug, Clone)]
pub struct MirrorOptions {
    /// The mirrors root (`<data>/mirrors`).
    pub root: PathBuf,
    /// Where fetch logs go (one file per repo).
    pub log_dir: PathBuf,
    /// Refetch repos that are already mirrored or quarantined.
    pub refresh: bool,
    /// Extra `-c key=value` options appended after the hardened config.
    /// The CLI never sets this; tests use it to allow `file://` fixtures.
    pub extra_config: Vec<String>,
    /// How often the fetch watchdog checks the on-disk size.
    pub poll_interval: Duration,
    /// [`fetch_refs`] only: kill the fetch when `objects/` has not grown
    /// for this long (`git://` has no stall timeout of its own, and the
    /// HTTP low-speed limit does not cover a server that stops answering
    /// before the pack). `None`: no stall limit.
    pub stall_timeout: Option<Duration>,
    /// [`fetch_refs`] only: kill the fetch after this long in any case.
    /// `None`: no deadline.
    pub deadline: Option<Duration>,
    /// How long a killed git's whole process group may take to end
    /// ([`KILL_WAIT`]). Past it nothing is cleaned up.
    pub kill_wait: Duration,
}

/// The default [`MirrorOptions::kill_wait`]. A SIGKILLed process ends in
/// milliseconds unless it is in an uninterruptible sleep (a dead disk or
/// network filesystem), which can last for ever.
pub const KILL_WAIT: Duration = Duration::from_secs(5);

impl MirrorOptions {
    /// Options for a mirrors root, with logs under `log_dir`.
    pub fn new(root: impl Into<PathBuf>, log_dir: impl Into<PathBuf>) -> Self {
        MirrorOptions {
            root: root.into(),
            log_dir: log_dir.into(),
            refresh: false,
            extra_config: Vec::new(),
            poll_interval: Duration::from_millis(500),
            stall_timeout: None,
            deadline: None,
            kill_wait: KILL_WAIT,
        }
    }

    /// Final mirror path for a repo.
    pub fn final_path(&self, spec: &RepoSpec) -> Result<PathBuf> {
        Ok(self.root.join(spec.mirror_rel_path()?))
    }

    /// Staging path for a repo.
    pub fn staging_path(&self, spec: &RepoSpec) -> Result<PathBuf> {
        Ok(self.root.join(".staging").join(spec.mirror_rel_path()?))
    }

    /// Quarantine path for a repo.
    pub fn quarantine_path(&self, spec: &RepoSpec) -> Result<PathBuf> {
        Ok(self.root.join(".quarantine").join(spec.mirror_rel_path()?))
    }

    fn git(&self, dir: Option<&Path>) -> Command {
        let mut cmd = match dir {
            Some(d) => git::git_cmd(d),
            None => git::hardened_git(),
        };
        // Insert extra config before the subcommand: `git -c a -c b --git-dir d sub`.
        // `-c` options are valid anywhere before the subcommand.
        for c in &self.extra_config {
            cmd.arg("-c").arg(c);
        }
        // Abort transfers that stall below 1 KB/s for 2 minutes.
        cmd.env("GIT_HTTP_LOW_SPEED_LIMIT", "1000")
            .env("GIT_HTTP_LOW_SPEED_TIME", "120");
        cmd
    }
}

/// Per-repo caps.
// TODO: add the tree-entry and tree-depth caps from strategy P0.1 next to
// pack size and blob count.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Caps {
    /// Maximum on-disk object bytes (packs + loose).
    pub max_pack_bytes: u64,
    /// Maximum number of blob objects.
    pub max_blobs: u64,
}

/// What happened to one repo.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", tag = "state")]
pub enum MirrorState {
    /// Fetched (or refreshed) and within caps.
    Mirrored,
    /// Already mirrored; nothing done.
    AlreadyMirrored,
    /// Over a cap; moved to quarantine.
    Quarantined {
        /// Which cap and by how much.
        reason: String,
    },
    /// Previously quarantined; nothing done.
    AlreadyQuarantined {
        /// The recorded reason.
        reason: String,
    },
    /// Failed (network, missing default branch, ...). Staging is kept so
    /// the next run resumes.
    Failed {
        /// The error.
        error: String,
    },
}

/// The marker stored in a finished or quarantined mirror, and the per-repo
/// row of a mirror run.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct MirrorRecord {
    /// Repo id.
    pub repo_id: String,
    /// Clone URL.
    pub url: String,
    /// Outcome.
    #[serde(flatten)]
    pub state: MirrorState,
    /// Default branch (full ref) that HEAD was set to.
    pub head: Option<String>,
    /// On-disk object bytes after the fetch.
    pub object_bytes: Option<u64>,
    /// Blob objects after the fetch.
    pub blobs: Option<u64>,
    /// Number of refs under refs/heads and refs/tags.
    pub refs: Option<u64>,
    /// Caps applied.
    pub caps: Caps,
    /// Unix seconds when the fetch finished.
    pub fetched_at: Option<u64>,
    /// Fetch wall time in seconds.
    pub fetch_secs: Option<f64>,
    /// Ref storage format (`files`, or `reftable` when the remote has refs
    /// that differ only in case).
    pub ref_format: Option<String>,
}

impl MirrorRecord {
    fn new(spec: &RepoSpec, caps: Caps, state: MirrorState) -> Self {
        MirrorRecord {
            repo_id: spec.repo_id.clone(),
            url: spec.url.clone(),
            state,
            head: None,
            object_bytes: None,
            blobs: None,
            refs: None,
            caps,
            fetched_at: None,
            fetch_secs: None,
            ref_format: None,
        }
    }

    /// Whether the repo is usable for manifests.
    pub fn is_mirrored(&self) -> bool {
        matches!(
            self.state,
            MirrorState::Mirrored | MirrorState::AlreadyMirrored
        )
    }
}

/// Read the marker of a mirror directory, if present.
pub fn read_marker(dir: &Path) -> Result<Option<MirrorRecord>> {
    let p = dir.join(MARKER_FILE);
    match std::fs::read_to_string(&p) {
        Ok(s) => Ok(Some(
            serde_json::from_str(&s).with_context(|| format!("parsing {}", p.display()))?,
        )),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e).with_context(|| format!("reading {}", p.display())),
    }
}

fn write_marker(dir: &Path, rec: &MirrorRecord) -> Result<()> {
    let tmp = dir.join(format!("{MARKER_FILE}.tmp"));
    let mut json = serde_json::to_string_pretty(rec)?;
    json.push('\n');
    std::fs::write(&tmp, json).with_context(|| format!("writing {}", tmp.display()))?;
    std::fs::rename(&tmp, dir.join(MARKER_FILE))
        .with_context(|| format!("renaming marker in {}", dir.display()))?;
    Ok(())
}

/// The `git fetch` arguments for a URL (after any `-c`/`--git-dir`).
pub fn fetch_args(url: &str) -> Vec<String> {
    let mut args: Vec<String> = [
        "fetch",
        "--prune",
        "--no-tags",
        "--no-write-fetch-head",
        "--no-recurse-submodules",
        "--no-auto-gc",
        "--quiet",
        "--",
        url,
    ]
    .iter()
    .map(|s| s.to_string())
    .collect();
    args.extend(REFSPECS.iter().map(|s| s.to_string()));
    args
}

// TODO: share objects across a fork cluster with alternates (strategy P0.1).
// TODO: pin git >= 2.46 on the Linux host; `git refs migrate` (reftable
// fallback for case-colliding refs) needs it.
/// Mirror one repo. Never panics on git failures; they become
/// [`MirrorState::Failed`].
pub fn mirror_repo(spec: &RepoSpec, caps: Caps, opts: &MirrorOptions) -> MirrorRecord {
    match try_mirror(spec, caps, opts) {
        Ok(r) => r,
        Err(e) => MirrorRecord::new(
            spec,
            caps,
            MirrorState::Failed {
                error: format!("{e:#}"),
            },
        ),
    }
}

fn try_mirror(spec: &RepoSpec, caps: Caps, opts: &MirrorOptions) -> Result<MirrorRecord> {
    let final_dir = opts.final_path(spec)?;
    let quarantine_dir = opts.quarantine_path(spec)?;
    if !opts.refresh {
        if let Some(rec) = read_marker(&final_dir)? {
            return Ok(MirrorRecord {
                state: MirrorState::AlreadyMirrored,
                ..rec
            });
        }
        if let Some(rec) = read_marker(&quarantine_dir)? {
            let reason = match rec.state {
                MirrorState::Quarantined { reason } => reason,
                other => format!("{other:?}"),
            };
            return Ok(MirrorRecord {
                state: MirrorState::AlreadyQuarantined { reason },
                ..rec
            });
        }
    }
    // Refresh (or resume a failed refresh) in place when the final mirror
    // exists; otherwise use staging. The marker is removed first so that a
    // failed refresh never leaves a mirror that looks finished.
    let work = if final_dir.join("HEAD").exists() {
        match std::fs::remove_file(final_dir.join(MARKER_FILE)) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(e).context("removing the mirror marker"),
        }
        final_dir.clone()
    } else {
        let staging = opts.staging_path(spec)?;
        if !staging.join("HEAD").exists() {
            init_bare(&staging, opts)?;
        }
        staging
    };
    std::fs::create_dir_all(&opts.log_dir)?;
    let log_path = opts
        .log_dir
        .join(format!("{}.log", spec.repo_id.replace('/', "__")));

    let adv = advertise(&spec.url, opts)?;
    let head = match (&spec.default_branch, &adv.head) {
        (Some(b), _) => b.clone(),
        (None, Some(h)) => h.clone(),
        (None, None) => bail!(
            "{}: remote HEAD is not a symbolic ref to refs/heads/; set default_branch",
            spec.url
        ),
    };
    // Refs that differ only in case cannot coexist as loose files on a
    // case-insensitive filesystem: the fetch either fails or, on a resumed
    // fetch, silently overwrites one with the other. reftable stores them
    // losslessly, so use it whenever the remote has such refs.
    let collisions = case_collisions(&adv.refs);
    if !collisions.is_empty() && ref_format(&work, opts)? == "files" {
        let mut migrate = opts.git(Some(&work));
        migrate.args(["refs", "migrate", "--ref-format=reftable"]);
        run_ok(migrate).context("migrating to the reftable ref backend")?;
    }

    let started = Instant::now();
    match fetch_with_watchdog(&work, &spec.url, caps, opts, &log_path)? {
        Fetch::Done => {}
        Fetch::OverCap(reason) => {
            return quarantine(spec, caps, &work, &quarantine_dir, &final_dir, reason, None);
        }
        Fetch::Failed(log) => {
            let tail: Vec<_> = log
                .lines()
                .filter(|l| !l.trim().is_empty())
                .take(3)
                .collect();
            bail!("git fetch {} failed: {}", spec.url, tail.join(" | "));
        }
    }
    // The local heads and tags must be exactly the advertised ones, under
    // their exact names (a case-folding filesystem can drop or rename refs).
    let local: BTreeSet<String> = GitRepo::open(&work)?
        .command()
        .args([
            "for-each-ref",
            "--format=%(refname)",
            "refs/heads/",
            "refs/tags/",
        ])
        .stderr(Stdio::null())
        .output()
        .map(|o| {
            String::from_utf8_lossy(&o.stdout)
                .lines()
                .map(str::to_string)
                .collect()
        })
        .context("listing local refs")?;
    let advertised: BTreeSet<String> = adv.refs.iter().cloned().collect();
    let missing: Vec<_> = advertised.difference(&local).take(5).collect();
    let extra: Vec<_> = local.difference(&advertised).take(5).collect();
    if !missing.is_empty() || !extra.is_empty() {
        bail!(
            "local refs differ from the advertisement (rerun if the remote changed): missing {missing:?}, unexpected {extra:?}"
        );
    }
    let fetch_secs = started.elapsed().as_secs_f64();

    let repo = GitRepo::open(&work)?;
    let mut verify = repo.command();
    verify
        .args(["rev-parse", "--verify", "-q"])
        .arg(format!("{head}^{{commit}}"));
    if !verify.stdout(Stdio::null()).status()?.success() {
        bail!("default branch {head} not present after fetch");
    }
    let mut set_head = repo.command();
    set_head.args(["symbolic-ref", "HEAD", &head]);
    run_ok(set_head)?;

    let object_bytes = object_bytes(&work)?;
    let blobs = count_blobs(&repo)?;
    let refs = repo.list_refs()?.len() as u64;
    let fetched_at = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs());
    let measured = MirrorRecord {
        head: Some(head),
        object_bytes: Some(object_bytes),
        blobs: Some(blobs),
        refs: Some(refs),
        fetched_at: Some(fetched_at),
        fetch_secs: Some(fetch_secs),
        ref_format: Some(ref_format(&work, opts)?),
        ..MirrorRecord::new(spec, caps, MirrorState::Mirrored)
    };

    let over = if object_bytes > caps.max_pack_bytes {
        Some(format!(
            "object bytes {object_bytes} > cap {}",
            caps.max_pack_bytes
        ))
    } else if blobs > caps.max_blobs {
        Some(format!("blob count {blobs} > cap {}", caps.max_blobs))
    } else {
        None
    };
    if let Some(reason) = over {
        return quarantine(
            spec,
            caps,
            &work,
            &quarantine_dir,
            &final_dir,
            reason,
            Some(measured),
        );
    }

    write_marker(&work, &measured)?;
    if work != final_dir {
        move_dir(&work, &final_dir)?;
        prune_empty_parents(&work, &opts.root.join(".staging"));
    }
    Ok(measured)
}

fn quarantine(
    spec: &RepoSpec,
    caps: Caps,
    work: &Path,
    quarantine_dir: &Path,
    final_dir: &Path,
    reason: String,
    measured: Option<MirrorRecord>,
) -> Result<MirrorRecord> {
    let rec = MirrorRecord {
        state: MirrorState::Quarantined { reason },
        ..measured.unwrap_or_else(|| {
            MirrorRecord::new(
                spec,
                caps,
                MirrorState::Quarantined {
                    reason: String::new(),
                },
            )
        })
    };
    // A quarantined repo is never partially indexed: drop any finished copy.
    let _ = std::fs::remove_file(final_dir.join(MARKER_FILE));
    if quarantine_dir.exists() {
        std::fs::remove_dir_all(quarantine_dir)
            .with_context(|| format!("removing old {}", quarantine_dir.display()))?;
    }
    // The objects are kept for inspection; the run summary lists them.
    move_dir(work, quarantine_dir)?;
    write_marker(quarantine_dir, &rec)?;
    if final_dir.exists() && final_dir != work {
        std::fs::remove_dir_all(final_dir)?;
    }
    Ok(rec)
}

/// Remove now-empty parent directories of `path`, up to (excluding) `stop`.
fn prune_empty_parents(path: &Path, stop: &Path) {
    let mut cur = path.parent();
    while let Some(dir) = cur {
        if dir == stop || !dir.starts_with(stop) || std::fs::remove_dir(dir).is_err() {
            break;
        }
        cur = dir.parent();
    }
}

fn move_dir(from: &Path, to: &Path) -> Result<()> {
    if let Some(parent) = to.parent() {
        std::fs::create_dir_all(parent)?;
    }
    std::fs::rename(from, to)
        .with_context(|| format!("moving {} to {}", from.display(), to.display()))
}

fn init_bare(dir: &Path, opts: &MirrorOptions) -> Result<()> {
    std::fs::create_dir_all(dir)?;
    let mut cmd = opts.git(None);
    cmd.args(["init", "--bare", "--quiet"]).arg(dir);
    run_ok(cmd)
}

fn run_ok(mut cmd: Command) -> Result<()> {
    let out = cmd
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .output()
        .context("spawning git")?;
    if !out.status.success() {
        bail!(
            "git failed ({}): {}",
            out.status,
            String::from_utf8_lossy(&out.stderr).trim()
        );
    }
    Ok(())
}

/// What a remote advertises: its default branch and its heads and tags.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Advertisement {
    /// The target of the symbolic `HEAD`, if it points into `refs/heads/`.
    pub head: Option<String>,
    /// Ref names under `refs/heads/` and `refs/tags/` (peeled entries dropped).
    pub refs: Vec<String>,
}

/// `ls-remote --symref <url> HEAD refs/heads/* refs/tags/*`.
pub fn advertise(url: &str, opts: &MirrorOptions) -> Result<Advertisement> {
    let mut cmd = opts.git(None);
    cmd.args([
        "ls-remote",
        "--symref",
        "--",
        url,
        "HEAD",
        "refs/heads/*",
        "refs/tags/*",
    ]);
    let out = cmd
        .stdin(Stdio::null())
        .stderr(Stdio::piped())
        .output()
        .context("spawning git ls-remote")?;
    if !out.status.success() {
        bail!(
            "ls-remote {url} failed: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        );
    }
    Ok(parse_advertisement(&String::from_utf8_lossy(&out.stdout)))
}

/// Parse `ls-remote --symref` output.
pub fn parse_advertisement(out: &str) -> Advertisement {
    let refs = out
        .lines()
        .filter(|l| !l.starts_with("ref: "))
        .filter_map(|l| l.split_once('\t').map(|(_, name)| name))
        .filter(|n| {
            (n.starts_with("refs/heads/") || n.starts_with("refs/tags/")) && !n.ends_with("^{}")
        })
        .map(str::to_string)
        .collect();
    Advertisement {
        head: parse_symref_head(out),
        refs,
    }
}

/// Groups of spellings that are equal ignoring ASCII case, for full ref
/// names **and** every directory prefix of them: on a case-insensitive
/// filesystem `refs/tags/a/X/1` and `refs/tags/a/x/2` share one directory,
/// so the files backend would list one of them under the wrong name.
pub fn case_collisions(refs: &[String]) -> Vec<Vec<String>> {
    let mut by_lower: BTreeMap<String, BTreeSet<&str>> = BTreeMap::new();
    for r in refs {
        let ends = r
            .match_indices('/')
            .map(|(i, _)| i)
            .chain(std::iter::once(r.len()));
        for end in ends {
            let prefix = &r[..end];
            by_lower
                .entry(prefix.to_ascii_lowercase())
                .or_default()
                .insert(prefix);
        }
    }
    by_lower
        .into_values()
        .filter(|v| v.len() > 1)
        .map(|v| v.into_iter().map(str::to_string).collect())
        .collect()
}

/// The remote's default branch from `ls-remote --symref <url> HEAD`.
pub fn remote_head(url: &str, opts: &MirrorOptions) -> Result<String> {
    advertise(url, opts)?.head.ok_or_else(|| {
        anyhow!("{url}: remote HEAD is not a symbolic ref to refs/heads/; set default_branch")
    })
}

/// Parse `ref: refs/heads/main\tHEAD` from `ls-remote --symref` output.
pub fn parse_symref_head(out: &str) -> Option<String> {
    out.lines().find_map(|l| {
        let (target, name) = l.strip_prefix("ref: ")?.split_once('\t')?;
        (name == "HEAD" && target.starts_with("refs/heads/")).then(|| target.to_string())
    })
}

/// How a fetch ended.
#[derive(Debug)]
enum Fetch {
    /// The fetch succeeded.
    Done,
    /// The pack cap was exceeded during the transfer (the reason).
    OverCap(String),
    /// git exited non-zero (the whole log).
    Failed(String),
}

/// Run the fetch, killing it if the on-disk size exceeds the pack cap.
/// It stays in the caller's process group (Ctrl-C reaches it) and no lease
/// is held here, so what a killed one leaves is not removed; its directory
/// goes to quarantine and is never fetched into again.
// TODO(R75): the offline corpus builder leaves killed fetches' tmp_pack_* the
// same way; it is not on the sync path, so clean_fetch_temp_files is not run here.
fn fetch_with_watchdog(
    dir: &Path,
    url: &str,
    caps: Caps,
    opts: &MirrorOptions,
    log: &Path,
) -> Result<Fetch> {
    let log_file =
        std::fs::File::create(log).with_context(|| format!("creating {}", log.display()))?;
    let mut cmd = opts.git(Some(dir));
    cmd.args(fetch_args(url))
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(log_file);
    let child = cmd.spawn().context("spawning git fetch")?;
    Ok(watch_fetch(child, dir, caps, opts, Some(log), Limits::default())?.0)
}

/// Wall-clock limits for [`watch_fetch`].
#[derive(Debug, Clone, Copy, Default)]
struct Limits {
    stall: Option<Duration>,
    deadline: Option<Duration>,
    /// The child leads its own process group; kill the whole group (git's
    /// transport helpers too) on a limit.
    group: bool,
}

/// How a git process we started came to its end.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GitEnd {
    /// It exited by itself.
    Exited,
    /// We killed it, and every member of its process group has ended:
    /// nothing it started can write any more.
    Killed,
    /// We killed it, and a member of its group may still be there.
    KilledNotEnded,
}

/// SIGKILL a child, and its process group when it leads one. Then wait up
/// to `bound` until every member of the group has ended, not only the
/// child: a helper that is still dying can finish creating a file. A zero
/// `bound` does not wait and never answers [`GitEnd::Killed`].
fn kill_child(child: std::process::Child, group: bool, bound: Duration) -> GitEnd {
    kill_child_until(child, group, bound, &group_ended)
}

/// [`kill_child`] with the look at the group given.
fn kill_child_until(
    mut child: std::process::Child,
    group: bool,
    bound: Duration,
    ended: &dyn Fn(libc::pid_t) -> bool,
) -> GitEnd {
    // A pid of 0 or 1, or one outside pid_t, is never signalled.
    let pgid = libc::pid_t::try_from(child.id())
        .ok()
        .filter(|pgid| group && *pgid > 1);
    let Some(pgid) = pgid else {
        let _ = child.kill();
        let _ = child.wait();
        // Its helpers are not in a group of their own: not known.
        return GitEnd::KilledNotEnded;
    };
    // kill(2) on the group: no `kill` binary looked up on PATH (TM-G9).
    // SAFETY: kill(2) takes plain integers and touches no memory.
    #[allow(unsafe_code)]
    let _ = unsafe { libc::kill(-pgid, libc::SIGKILL) };
    let _ = child.kill();
    let start = Instant::now();
    let mut pause = Duration::from_millis(1);
    let mut reaped = false;
    while start.elapsed() < bound {
        reaped = reaped || matches!(child.try_wait(), Ok(Some(_)));
        if reaped && ended(pgid) {
            return GitEnd::Killed;
        }
        std::thread::sleep(pause);
        pause = (pause * 2).min(Duration::from_millis(20));
    }
    if !reaped {
        // Reaped whenever it ends; the caller does not wait for that.
        let _ = std::thread::Builder::new().spawn(move || child.wait());
    }
    GitEnd::KilledNotEnded
}

/// Whether every process in group `pgid` (> 1) has ended. The group's
/// leader was our child and has been reaped.
///
/// A member that has ended stays in the group until its parent reaps it.
/// With git gone that parent is init, which may be slow, or this process
/// (pid 1 of a container): then it is reaped here. On Linux such a member
/// is seen to have ended; elsewhere (macOS has no `/proc`) the group counts
/// as ended once init has reaped it.
fn group_ended(pgid: libc::pid_t) -> bool {
    // SAFETY: signal 0 sends nothing; kill(2) takes plain integers and
    // touches no memory.
    #[allow(unsafe_code)]
    let gone = || {
        let r = unsafe { libc::kill(-pgid, 0) };
        r != 0 && std::io::Error::last_os_error().raw_os_error() == Some(libc::ESRCH)
    };
    // SAFETY: waitpid(2) permits a null status pointer. Only members of
    // this group are reaped, and its one member that a `Child` stands for,
    // the leader, has been reaped already.
    #[allow(unsafe_code)]
    let reap = || while unsafe { libc::waitpid(-pgid, std::ptr::null_mut(), libc::WNOHANG) } > 0 {};
    if gone() {
        return true;
    }
    reap();
    if gone() {
        return true;
    }
    let dead = only_dead_members(pgid);
    if dead {
        reap();
    }
    dead
}

/// Whether `/proc` shows members of group `pgid`, and each has ended and
/// only waits to be reaped. `false` when it shows none or cannot be read.
#[cfg(target_os = "linux")]
fn only_dead_members(pgid: libc::pid_t) -> bool {
    let Ok(procs) = std::fs::read_dir("/proc") else {
        return false;
    };
    let mut seen = false;
    for entry in procs.flatten() {
        let pid = entry.file_name();
        if !pid
            .to_str()
            .is_some_and(|n| n.bytes().all(|b| b.is_ascii_digit()))
        {
            continue;
        }
        // Gone since the listing: reaped, so it had ended.
        let Ok(stat) = std::fs::read(entry.path().join("stat")) else {
            continue;
        };
        match stat_group(&stat) {
            Some((group, _)) if group != pgid => {}
            Some((_, true)) => seen = true,
            _ => return false,
        }
    }
    seen
}

#[cfg(not(target_os = "linux"))]
fn only_dead_members(_pgid: libc::pid_t) -> bool {
    false
}

/// The process group in a `/proc/<pid>/stat` line, and whether the process
/// has ended with all its threads: a zombie whose other threads still die
/// (index-pack has several) can finish a system call.
#[cfg(target_os = "linux")]
fn stat_group(stat: &[u8]) -> Option<(libc::pid_t, bool)> {
    // The command name is in parentheses and may hold any byte.
    let after = stat.iter().rposition(|b| *b == b')')? + 1;
    let fields: Vec<&str> = std::str::from_utf8(&stat[after..])
        .ok()?
        .split_ascii_whitespace()
        .collect();
    let state = *fields.first()?;
    let group = fields.get(2)?.parse().ok()?;
    let threads: u32 = fields.get(17)?.parse().ok()?;
    Some((group, matches!(state, "Z" | "X") && threads <= 1))
}

/// Wait for a running fetch, killing it if the on-disk size exceeds the
/// pack cap.
fn watch_fetch(
    mut child: std::process::Child,
    dir: &Path,
    caps: Caps,
    opts: &MirrorOptions,
    log: Option<&Path>,
    limits: Limits,
) -> Result<(Fetch, GitEnd)> {
    let objects = dir.join("objects");
    let start = std::time::Instant::now();
    let mut last_size = dir_size(&objects);
    let mut last_growth = start;
    loop {
        if let Some(status) = child.try_wait()? {
            if status.success() {
                return Ok((Fetch::Done, GitEnd::Exited));
            }
            let text = log
                .and_then(|p| std::fs::read_to_string(p).ok())
                .unwrap_or_default();
            return Ok((Fetch::Failed(format!("({status}) {text}")), GitEnd::Exited));
        }
        let size = dir_size(&objects);
        if size != last_size {
            last_size = size;
            last_growth = std::time::Instant::now();
        }
        if let Some(d) = limits.deadline
            && start.elapsed() >= d
        {
            let end = kill_child(child, limits.group, opts.kill_wait);
            let why = format!("fetch killed: still running after the {d:?} deadline");
            return Ok((Fetch::Failed(why), end));
        }
        if let Some(st) = limits.stall
            && last_growth.elapsed() >= st
        {
            let end = kill_child(child, limits.group, opts.kill_wait);
            let why = format!("fetch killed: no object data for {st:?}");
            return Ok((Fetch::Failed(why), end));
        }
        if size > caps.max_pack_bytes {
            let end = kill_child(child, limits.group, opts.kill_wait);
            let why = format!(
                "object bytes exceeded cap {} during fetch (>= {size})",
                caps.max_pack_bytes
            );
            return Ok((Fetch::OverCap(why), end));
        }
        std::thread::sleep(opts.poll_interval);
    }
}

/// How a [`fetch_refs`] call ended.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RefFetchOutcome {
    /// git exited zero.
    Done,
    /// The pack cap was exceeded during the transfer (the reason).
    OverCap(String),
    /// git exited non-zero (the whole log).
    Failed(String),
}

/// Fetch exactly `refspecs` into the bare repo at `dir`, with the same
/// hardening and pack-cap watchdog as [`mirror_repo`], but without
/// `--prune` and without the wildcard [`REFSPECS`]. Refspecs are passed on
/// stdin (no argv length limit); each must be an explicit
/// `+refs/heads/<name>:refs/heads/<name>` or `+refs/tags/<name>:refs/tags/<name>`
/// pair. `env` is added after the environment is scrubbed (the sync layer
/// passes `GIT_CONFIG_COUNT` credentials there, never in argv or a URL).
/// Used by `lanternfish-scm` so both lanes share one fetch path.
///
/// Nothing a killed git leaves is removed here: the [`GitEnd`] says whether
/// the caller, who holds the mirror's lease, may ([`FetchLocks`],
/// [`clean_fetch_temp_files`]).
pub fn fetch_refs(
    dir: &Path,
    url: &str,
    refspecs: &[String],
    caps: Caps,
    opts: &MirrorOptions,
    env: &[(String, String)],
    log: &Path,
) -> Result<(RefFetchOutcome, GitEnd)> {
    for r in refspecs {
        let explicit = r
            .strip_prefix('+')
            .and_then(|r| r.split_once(':'))
            .is_some_and(|(src, dst)| {
                src == dst
                    && (src.starts_with("refs/heads/") || src.starts_with("refs/tags/"))
                    && !src.contains('*')
                    && !src.contains('\n')
            });
        if !explicit {
            bail!("refspec {r:?} is not an explicit heads/tags refspec");
        }
    }
    let log_file =
        std::fs::File::create(log).with_context(|| format!("creating {}", log.display()))?;
    let mut cmd = opts.git(Some(dir));
    cmd.args([
        "fetch",
        "--no-tags",
        "--no-write-fetch-head",
        "--no-recurse-submodules",
        "--no-auto-gc",
        "--quiet",
        "--stdin",
        "--",
        url,
    ])
    .envs(env.iter().map(|(k, v)| (k, v)))
    .stdin(Stdio::piped())
    .stdout(Stdio::null())
    .stderr(log_file);
    let group = opts.stall_timeout.is_some() || opts.deadline.is_some();
    if group {
        // Its own process group, so a limit kill takes git's transport
        // helpers too.
        use std::os::unix::process::CommandExt;
        cmd.process_group(0);
    }
    let mut child = cmd.spawn().context("spawning git fetch")?;
    {
        use std::io::Write;
        let mut stdin = child.stdin.take().context("fetch stdin")?;
        let mut body = refspecs.join("\n");
        body.push('\n');
        // git reads every refspec before it negotiates, so this cannot
        // deadlock against its (discarded) output.
        if let Err(e) = stdin.write_all(body.as_bytes()) {
            // It still waits for its refspecs: it has written nothing.
            kill_child(child, group, opts.kill_wait);
            return Err(e).context("writing refspecs to git fetch");
        }
    }
    let limits = Limits {
        stall: opts.stall_timeout,
        deadline: opts.deadline,
        group,
    };
    let (fetch, end) = watch_fetch(child, dir, caps, opts, Some(log), limits)?;
    let outcome = match fetch {
        Fetch::Done => RefFetchOutcome::Done,
        Fetch::OverCap(r) => RefFetchOutcome::OverCap(r),
        Fetch::Failed(l) => RefFetchOutcome::Failed(l),
    };
    Ok((outcome, end))
}

/// The ref lock files a [`fetch_refs`] can leave in a mirror when it is
/// killed, as they were before it started: `<ref>.lock` of each requested
/// ref, `HEAD.lock` (git locks HEAD with the branch it names) and
/// `packed-refs.lock`, or the locks of the reftable stack.
///
/// Only what was seen to be absent before the fetch is ever removed. That
/// alone does not make a lock git's own: the caller also needs the mirror's
/// lease, [`GitEnd::Killed`], and to know that git had come to its refs.
#[derive(Debug)]
pub struct FetchLocks {
    dir: PathBuf,
    /// Absent before the fetch.
    absent: Vec<PathBuf>,
    /// The locks in `reftable/` before the fetch. `None`: not known.
    tables: Option<BTreeSet<std::ffi::OsString>>,
}

impl FetchLocks {
    /// Look, before a fetch of `refs` into the mirror at `dir`.
    pub fn before(dir: &Path, refs: &[String]) -> Self {
        use std::io::ErrorKind::{NotADirectory, NotFound};
        // Ref names are untrusted: one that could leave `refs/` has no
        // lock here.
        let plain = |r: &&String| {
            r.starts_with("refs/")
                && !r.contains('\0')
                && r.split('/').all(|c| !matches!(c, "" | "." | ".."))
        };
        let absent = refs
            .iter()
            .filter(plain)
            .map(String::as_str)
            .chain(["HEAD", "packed-refs"])
            .map(|name| dir.join(format!("{name}.lock")))
            .filter(|p| {
                p.symlink_metadata()
                    .is_err_and(|e| matches!(e.kind(), NotFound | NotADirectory))
            })
            .collect();
        FetchLocks {
            dir: dir.to_owned(),
            absent,
            tables: table_locks(dir).ok(),
        }
    }

    /// Remove the locks that are here now and were not before. Regular
    /// files only, and nothing is followed through a link. A lock that
    /// cannot be removed stays, for the age rule.
    pub fn remove_new(&self) {
        let mut new = self.absent.clone();
        if let Some(before) = &self.tables
            && let Ok(now) = table_locks(&self.dir)
        {
            let stack = self.dir.join("reftable");
            new.extend(now.difference(before).map(|name| stack.join(name)));
        }
        for lock in new {
            if real_parents(&self.dir, &lock)
                && lock.symlink_metadata().is_ok_and(|md| md.is_file())
            {
                let _ = std::fs::remove_file(&lock);
            }
        }
    }
}

/// The names of the lock files in the mirror's `reftable/`.
fn table_locks(dir: &Path) -> std::io::Result<BTreeSet<std::ffi::OsString>> {
    use std::io::ErrorKind;
    let stack = dir.join("reftable");
    match stack.symlink_metadata() {
        Ok(md) if md.is_dir() => {}
        Ok(_) => return Err(ErrorKind::NotADirectory.into()),
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(BTreeSet::new()),
        Err(e) => return Err(e),
    }
    let mut out = BTreeSet::new();
    for entry in std::fs::read_dir(stack)? {
        let name = entry?.file_name();
        if Path::new(&name).extension().is_some_and(|x| x == "lock") {
            out.insert(name);
        }
    }
    Ok(out)
}

/// Whether `dir` and every directory from it down to `path` is a real
/// directory, not a link.
fn real_parents(dir: &Path, path: &Path) -> bool {
    path.ancestors()
        .skip(1)
        .take_while(|p| p.starts_with(dir))
        .all(|p| p.symlink_metadata().is_ok_and(|md| md.is_dir()))
}

// The graph paths are created by Git inside a mirror this process owns.
// None is followed through a symlink: a parent that is not a real directory
// leaves the graph alone.
fn check_graph_parents(dir: &Path) -> Result<()> {
    use std::io::ErrorKind;
    for path in [
        dir.to_owned(),
        dir.join("objects"),
        dir.join("objects/info"),
        dir.join("objects/info/commit-graphs"),
    ] {
        match path.symlink_metadata() {
            Ok(m) if m.is_dir() => {}
            Ok(_) => bail!("commit-graph parent is not a regular directory"),
            Err(e) if e.kind() == ErrorKind::NotFound => {}
            Err(e) => return Err(e.into()),
        }
    }
    Ok(())
}

// Git's two graph locks: the single-file graph's and the split chain's.
fn graph_locks(dir: &Path) -> [PathBuf; 2] {
    let info = dir.join("objects/info");
    [
        info.join("commit-graph.lock"),
        info.join("commit-graphs/commit-graph-chain.lock"),
    ]
}

// Run after [`clean_commit_graph`] under the sync lease: a lock still here
// means Git is writing.
fn check_graph_paths(dir: &Path) -> Result<()> {
    use std::io::ErrorKind;
    check_graph_parents(dir)?;
    let info = dir.join("objects/info");
    for lock in graph_locks(dir) {
        match lock.symlink_metadata() {
            Ok(_) => bail!("another commit-graph write holds a lock"),
            Err(e) if e.kind() == ErrorKind::NotFound => {}
            Err(e) => return Err(e.into()),
        }
    }
    match info.join("commit-graph").symlink_metadata() {
        Ok(m) if !m.is_file() => bail!("commit-graph is not a regular file"),
        Ok(_) => {}
        Err(e) if e.kind() == ErrorKind::NotFound => {}
        Err(e) => return Err(e.into()),
    }
    match std::fs::read_dir(info.join("commit-graphs")) {
        Ok(entries) => {
            for entry in entries {
                anyhow::ensure!(
                    entry?.file_type()?.is_file(),
                    "unexpected non-file in the split graph directory"
                );
            }
        }
        Err(e) if e.kind() == ErrorKind::NotFound => {}
        Err(e) => return Err(e.into()),
    }
    Ok(())
}

// The layer names in the split graph's chain file: `None` without one.
fn read_chain(dir: &Path) -> Result<Option<Vec<String>>> {
    use std::io::Read;
    let layers = dir.join("objects/info/commit-graphs");
    let chain = match std::fs::File::open(layers.join("commit-graph-chain")) {
        Ok(file) => file,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e.into()),
    };
    // The graph format encodes its number of base layers in one byte.
    const MAX_CHAIN_BYTES: u64 = 256 * 65;
    let mut names = String::new();
    chain.take(MAX_CHAIN_BYTES + 1).read_to_string(&mut names)?;
    anyhow::ensure!(
        names.len() as u64 <= MAX_CHAIN_BYTES,
        "oversized commit-graph chain"
    );
    let names: Vec<String> = names.lines().map(str::to_owned).collect();
    for name in &names {
        anyhow::ensure!(
            matches!(name.len(), 40 | 64) && name.bytes().all(|c| c.is_ascii_hexdigit()),
            "invalid commit-graph layer name"
        );
    }
    Ok(Some(names))
}

// Git versions predating v2 can ignore changedPathsVersion and exit 0.
// Read only the small chunk table and the four version bytes of each layer.
fn v2_graph_layers(dir: &Path) -> Result<bool> {
    use std::io::{Read, Seek, SeekFrom};
    let layers = dir.join("objects/info/commit-graphs");
    let names = match read_chain(dir)? {
        Some(names) if !names.is_empty() => names,
        _ => return Ok(false),
    };
    for name in names {
        let mut file = std::fs::File::open(layers.join(format!("graph-{name}.graph")))?;
        let mut header = [0; 8];
        file.read_exact(&mut header)?;
        anyhow::ensure!(
            &header[..4] == b"CGPH" && header[4] == 1,
            "invalid commit-graph header"
        );
        let mut version = None;
        for _ in 0..header[6] {
            let mut entry = [0; 12];
            file.read_exact(&mut entry)?;
            if &entry[..4] == b"BDAT" {
                let offset = u64::from_be_bytes(entry[4..].try_into()?);
                file.seek(SeekFrom::Start(offset))?;
                let mut bytes = [0; 4];
                file.read_exact(&mut bytes)?;
                version = Some(u32::from_be_bytes(bytes));
                break;
            }
        }
        if version != Some(2) {
            return Ok(false);
        }
    }
    Ok(true)
}

/// Whether [`clean_commit_graph`] left the graph ready for a write.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GraphArea {
    /// No graph lock remains; leftovers of killed writes are gone.
    Ready,
    /// A graph lock younger than the stale age: Git may still be writing
    /// (an orphan of a crashed sync process). Nothing was removed.
    Busy,
}

/// Remove what a killed `git commit-graph write` leaves in a mirror whose
/// sync lease the caller holds: graph locks at least `stale_lock_age` old,
/// temporary `tmp_graph_*` layers, and `graph-*.graph` layers the chain
/// does not name (all of them when the chain cannot be read). Graph files
/// count toward the mirror cap, so this runs before any byte is counted.
/// Nothing is followed through a symlink; an entry that is not a regular
/// file is an error and nothing in that directory is removed.
pub fn clean_commit_graph(dir: &Path, stale_lock_age: Duration) -> Result<GraphArea> {
    use std::io::ErrorKind;
    check_graph_parents(dir)?;
    let mut stale = Vec::new();
    for lock in graph_locks(dir) {
        match lock.symlink_metadata() {
            Ok(md) => {
                let age = md
                    .modified()
                    .ok()
                    .and_then(|t| t.elapsed().ok())
                    .unwrap_or(Duration::MAX);
                if age < stale_lock_age {
                    return Ok(GraphArea::Busy);
                }
                stale.push(lock);
            }
            Err(e) if e.kind() == ErrorKind::NotFound => {}
            Err(e) => return Err(e.into()),
        }
    }
    let layers = dir.join("objects/info/commit-graphs");
    let entries = match std::fs::read_dir(&layers) {
        Ok(entries) => entries.collect::<std::io::Result<Vec<_>>>()?,
        Err(e) if e.kind() == ErrorKind::NotFound => Vec::new(),
        Err(e) => return Err(e.into()),
    };
    // A damaged chain makes every layer useless; the next write replaces it.
    let named: BTreeSet<String> = read_chain(dir)
        .ok()
        .flatten()
        .unwrap_or_default()
        .into_iter()
        .collect();
    let mut orphans = Vec::new();
    for entry in entries {
        anyhow::ensure!(
            entry.file_type()?.is_file(),
            "unexpected non-file in the split graph directory"
        );
        let name = entry.file_name();
        let Some(name) = name.to_str() else { continue };
        let unnamed = name
            .strip_prefix("graph-")
            .and_then(|n| n.strip_suffix(".graph"))
            .is_some_and(|hash| !named.contains(hash));
        if unnamed || name.starts_with("tmp_graph_") {
            orphans.push(entry.path());
        }
    }
    for path in stale.iter().chain(&orphans) {
        match std::fs::remove_file(path) {
            Ok(()) => {}
            Err(e) if e.kind() == ErrorKind::NotFound => {}
            Err(e) => return Err(e.into()),
        }
    }
    Ok(GraphArea::Ready)
}

/// Whether [`clean_fetch_temp_files`] left the object area ready for a
/// fetch.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FetchArea {
    /// No temporary object file remains.
    Ready,
    /// A temporary object file younger than the stale age: Git may still be
    /// writing it (an orphan of a crashed sync process). Nothing was
    /// removed.
    Busy,
}

/// Remove what a killed `git fetch` leaves under a mirror's `objects/`
/// (R75), in a mirror whose sync lease the caller holds, when every such
/// file is at least `stale_age` old. Git 2.56 SIGKILLed mid-fetch leaves
/// `objects/pack/tmp_pack_*` (index-pack; `tmp_idx_*` and `tmp_rev_*` in
/// the moment before they are renamed), or `objects/<xx>/tmp_obj_*`
/// (unpack-objects, the path a fetch without fsck takes for few objects).
/// A fetch has no `incoming-*` quarantine directory (that is receive-pack).
/// Finished packs (`pack-*`, `.keep` included) and finished loose objects
/// are never touched, nor anything that is not a regular file; a parent
/// that is not a real directory is skipped, never followed.
///
/// A file younger than `stale_age` makes this return [`FetchArea::Busy`]
/// before anything is removed. An orphan index-pack resolving deltas for
/// longer than `stale_age` does not touch its `tmp_pack_*`; removing it
/// makes that orphan fail at its rename, with no ref moved.
// TODO(R75): a kill after index-pack renamed its files leaves a complete
// `pack-*.{pack,idx,rev}` plus a stale fetch-pack `.keep` that no ref
// reaches (real objects, counted; nothing repacks a mirror), and a kill in
// the instant between its `.pack` and `.idx` renames leaves a `.pack` with
// no `.idx` (unusable, counted). Neither is removed here.
pub fn clean_fetch_temp_files(dir: &Path, stale_age: Duration) -> Result<FetchArea> {
    use std::io::ErrorKind;
    let files = fetch_temp_files(dir)?;
    for (_, md) in &files {
        let age = md
            .modified()
            .ok()
            .and_then(|t| t.elapsed().ok())
            .unwrap_or(Duration::MAX);
        if age < stale_age {
            return Ok(FetchArea::Busy);
        }
    }
    for (path, _) in &files {
        match std::fs::remove_file(path) {
            Ok(()) => {}
            Err(e) if e.kind() == ErrorKind::NotFound => {}
            Err(e) => return Err(e.into()),
        }
    }
    Ok(FetchArea::Ready)
}

/// The bytes of the files [`clean_fetch_temp_files`] would remove at a zero
/// stale age (a part of [`dir_size`] of `objects/`). Zero when they cannot
/// be listed.
pub fn fetch_temp_bytes(dir: &Path) -> u64 {
    fetch_temp_files(dir).map_or(0, |files| files.iter().map(|(_, md)| md.len()).sum())
}

// The temporary object files of a killed fetch ([`clean_fetch_temp_files`]),
// each with its own (not followed) metadata.
fn fetch_temp_files(dir: &Path) -> Result<Vec<(PathBuf, std::fs::Metadata)>> {
    use std::io::ErrorKind;
    let real_dir = |p: &Path| match p.symlink_metadata() {
        Ok(m) => Ok(m.is_dir()),
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(false),
        Err(e) => Err(e),
    };
    let mut out = Vec::new();
    let objects = dir.join("objects");
    if !real_dir(dir)? || !real_dir(&objects)? {
        return Ok(out);
    }
    let mut scan = |d: &Path, prefix: &str| -> std::io::Result<()> {
        for entry in std::fs::read_dir(d)? {
            let entry = entry?;
            if !entry
                .file_name()
                .to_str()
                .is_some_and(|n| n.starts_with(prefix))
            {
                continue;
            }
            // `DirEntry::metadata` does not follow a symlink.
            match entry.metadata() {
                Ok(md) if md.is_file() => out.push((entry.path(), md)),
                Ok(_) => {}
                Err(e) if e.kind() == ErrorKind::NotFound => {}
                Err(e) => return Err(e),
            }
        }
        Ok(())
    };
    let pack = objects.join("pack");
    if real_dir(&pack)? {
        scan(&pack, "tmp_")?;
    }
    for entry in std::fs::read_dir(&objects)? {
        let entry = entry?;
        let fan_out = entry
            .file_name()
            .to_str()
            .is_some_and(|n| n.len() == 2 && n.bytes().all(|b| b.is_ascii_hexdigit()));
        // `DirEntry::file_type` does not follow a symlink either.
        if fan_out && entry.file_type()?.is_dir() {
            scan(&entry.path(), "tmp_obj_")?;
        }
    }
    Ok(out)
}

/// The bytes of the mirror's commit-graph files (single file, chain,
/// layers, leftovers), a part of [`dir_size`] of `objects/`.
pub fn commit_graph_bytes(dir: &Path) -> u64 {
    let info = dir.join("objects/info");
    let file = |p: PathBuf| {
        p.symlink_metadata()
            .ok()
            .filter(std::fs::Metadata::is_file)
            .map_or(0, |m| m.len())
    };
    let layers = info.join("commit-graphs");
    let split = match layers.symlink_metadata() {
        Ok(m) if m.is_dir() => dir_size(&layers),
        Ok(m) => m.len(),
        Err(_) => 0,
    };
    file(info.join("commit-graph")) + file(info.join("commit-graph.lock")) + split
}

/// Delete the mirror's commit graph (a cache: readers that still hold a
/// layer keep it; later readers walk without one). The chain goes first.
/// Only regular files are removed, never through a symlink.
pub fn remove_commit_graph(dir: &Path) -> Result<()> {
    use std::io::ErrorKind;
    check_graph_parents(dir)?;
    let info = dir.join("objects/info");
    let layers = info.join("commit-graphs");
    let mut files = vec![
        layers.join("commit-graph-chain"),
        info.join("commit-graph"),
        info.join("commit-graph.lock"),
    ];
    match std::fs::read_dir(&layers) {
        Ok(entries) => {
            for entry in entries {
                files.push(entry?.path());
            }
        }
        Err(e) if e.kind() == ErrorKind::NotFound => {}
        Err(e) => return Err(e.into()),
    }
    for path in files {
        match path.symlink_metadata() {
            Ok(m) if m.is_file() => std::fs::remove_file(&path)?,
            Ok(_) => {}
            Err(e) if e.kind() == ErrorKind::NotFound => {}
            Err(e) => return Err(e.into()),
        }
    }
    Ok(())
}

/// Git's stderr kept from a failed graph write (bounded).
const GRAPH_LOG_BYTES: u64 = 16 << 10;

/// [`write_commit_graph_leased`] for a mirror only the caller can reach.
pub fn write_commit_graph(
    dir: &Path,
    caps: Caps,
    opts: &MirrorOptions,
    deadline: Duration,
    log: &Path,
) -> Result<RefFetchOutcome> {
    write_commit_graph_leased(dir, caps, opts, deadline, log, &|| true)
}

/// Write an incremental commit graph with v2 path Bloom filters in a locked
/// sync mirror, after [`clean_commit_graph`]. Git's stderr goes to `log`.
/// The object-byte watchdog also counts temporary graph layers. A local
/// graph build can spend its whole deadline hashing paths without producing
/// new bytes, so only the total deadline applies to this step. A write that
/// is killed or fails has its leftovers removed before this returns (git
/// and its group have ended: nothing else writes under the lease), unless a
/// killed one has not ended or `leased` says the lease is lost.
pub fn write_commit_graph_leased(
    dir: &Path,
    caps: Caps,
    opts: &MirrorOptions,
    deadline: Duration,
    log: &Path,
    leased: &dyn Fn() -> bool,
) -> Result<RefFetchOutcome> {
    use std::io::Read;
    use std::os::unix::process::CommandExt;
    if deadline.is_zero() {
        return Ok(RefFetchOutcome::Failed("fetch deadline elapsed".into()));
    }
    let started = Instant::now();
    check_graph_paths(dir)?;
    // A chain that cannot be read (damaged, or naming a missing layer) is
    // replaced: Git warns and writes a fresh single layer.
    let split = if v2_graph_layers(dir).unwrap_or(false) {
        "--split"
    } else {
        "--split=replace"
    };
    let remaining = deadline.saturating_sub(started.elapsed());
    if remaining.is_zero() {
        return Ok(RefFetchOutcome::Failed("fetch deadline elapsed".into()));
    }
    let log_file =
        std::fs::File::create(log).with_context(|| format!("creating {}", log.display()))?;
    let child = opts
        .git(Some(dir))
        .args([
            "-c",
            "commitGraph.changedPathsVersion=2",
            "commit-graph",
            "write",
            "--reachable",
            "--changed-paths",
            split,
            "--no-progress",
        ])
        .env("GIT_NO_LAZY_FETCH", "1")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(log_file)
        .process_group(0)
        .spawn()
        .context("spawning git commit-graph")?;
    let limits = Limits {
        deadline: Some(remaining),
        stall: None,
        group: true,
    };
    let (fetch, end) = watch_fetch(child, dir, caps, opts, None, limits)?;
    let outcome = match fetch {
        Fetch::Done => {
            return Ok(if v2_graph_layers(dir)? {
                RefFetchOutcome::Done
            } else {
                RefFetchOutcome::Failed("Git did not produce v2 changed-path filters".into())
            });
        }
        Fetch::OverCap(reason) => RefFetchOutcome::OverCap(reason),
        Fetch::Failed(reason) => {
            let mut text = String::new();
            if let Ok(f) = std::fs::File::open(log) {
                let _ = f.take(GRAPH_LOG_BYTES).read_to_string(&mut text);
            }
            RefFetchOutcome::Failed(format!("{reason} {text}"))
        }
    };
    if end != GitEnd::KilledNotEnded && leased() {
        clean_commit_graph(dir, Duration::ZERO)?;
    }
    Ok(outcome)
}

/// The repository's ref storage format (`files` or `reftable`).
fn ref_format(dir: &Path, opts: &MirrorOptions) -> Result<String> {
    let out = opts
        .git(Some(dir))
        .args(["rev-parse", "--show-ref-format"])
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
        .context("spawning git rev-parse")?;
    Ok(if out.status.success() {
        String::from_utf8_lossy(&out.stdout).trim().to_string()
    } else {
        "files".to_string()
    })
}

/// Total size of regular files under `dir` (best effort; vanishing files
/// during a fetch are ignored).
pub fn dir_size(dir: &Path) -> u64 {
    let mut total = 0;
    let mut stack = vec![dir.to_path_buf()];
    while let Some(d) = stack.pop() {
        let Ok(rd) = std::fs::read_dir(&d) else {
            continue;
        };
        for e in rd.flatten() {
            let Ok(md) = e.metadata() else { continue };
            if md.is_dir() {
                stack.push(e.path());
            } else {
                total += md.len();
            }
        }
    }
    total
}

/// On-disk object bytes: every file under `objects/` (packs, indexes and
/// loose objects). Exact, unlike `count-objects -v`, which reports KiB.
fn object_bytes(dir: &Path) -> Result<u64> {
    Ok(dir_size(&dir.join("objects")))
}

/// Number of blob objects in the repository.
fn count_blobs(repo: &GitRepo) -> Result<u64> {
    let mut cmd = repo.command();
    cmd.args([
        "cat-file",
        "--batch-all-objects",
        "--batch-check=%(objecttype)",
        "--unordered",
    ]);
    let out = cmd
        .stdin(Stdio::null())
        .stderr(Stdio::piped())
        .output()
        .context("spawning git cat-file")?;
    if !out.status.success() {
        bail!(
            "cat-file --batch-all-objects failed: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        );
    }
    Ok(out
        .stdout
        .split(|&b| b == b'\n')
        .filter(|l| *l == b"blob")
        .count() as u64)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// R75: only a killed fetch's temporary files go, and only when none is
    /// fresh; finished packs, `.keep` files and loose objects stay; a
    /// symlinked `objects/pack` is never entered.
    #[test]
    fn fetch_temp_files_are_the_only_files_removed() {
        use std::os::unix::fs::symlink;
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().join("m");
        let pack = dir.join("objects/pack");
        let fan = dir.join("objects/ab");
        std::fs::create_dir_all(&pack).unwrap();
        std::fs::create_dir_all(&fan).unwrap();
        let hash = "e".repeat(40);
        let keep: Vec<PathBuf> = ["pack", "idx", "rev", "keep"]
            .iter()
            .map(|ext| pack.join(format!("pack-{hash}.{ext}")))
            .chain([fan.join("cdef".repeat(9) + "01"), pack.join("not_tmp_x")])
            .collect();
        let temp = [
            pack.join("tmp_pack_A1"),
            pack.join("tmp_idx_B2"),
            pack.join("tmp_rev_C3"),
            fan.join("tmp_obj_D4"),
        ];
        for p in keep.iter().chain(&temp) {
            std::fs::write(p, b"12345").unwrap();
        }
        assert_eq!(fetch_temp_bytes(&dir), 20);
        // One fresh file: nothing removed.
        assert_eq!(
            clean_fetch_temp_files(&dir, Duration::from_secs(3600)).unwrap(),
            FetchArea::Busy
        );
        assert!(temp.iter().all(|p| p.exists()));
        assert_eq!(
            clean_fetch_temp_files(&dir, Duration::ZERO).unwrap(),
            FetchArea::Ready
        );
        assert!(temp.iter().all(|p| !p.exists()));
        assert!(keep.iter().all(|p| p.exists()));
        assert_eq!(fetch_temp_bytes(&dir), 0);

        // A symlinked objects/pack: its target is never entered.
        let other = root.path().join("other");
        std::fs::create_dir_all(&other).unwrap();
        let victim = other.join("tmp_pack_E5");
        std::fs::write(&victim, b"x").unwrap();
        std::fs::remove_dir_all(&pack).unwrap();
        symlink(&other, &pack).unwrap();
        assert_eq!(fetch_temp_bytes(&dir), 0);
        assert_eq!(
            clean_fetch_temp_files(&dir, Duration::ZERO).unwrap(),
            FetchArea::Ready
        );
        assert!(victim.exists());
        // No mirror at all: nothing to do.
        assert_eq!(
            clean_fetch_temp_files(&root.path().join("none"), Duration::ZERO).unwrap(),
            FetchArea::Ready
        );
    }

    /// `sleep` as the leader of a new group, and as one more member of it.
    fn sleeping_group() -> (std::process::Child, std::process::Child) {
        use std::os::unix::process::CommandExt;
        let sleep = |group: i32| {
            Command::new("sleep")
                .arg("60")
                .process_group(group)
                .spawn()
                .unwrap()
        };
        let leader = sleep(0);
        let member = sleep(i32::try_from(leader.id()).unwrap());
        (leader, member)
    }

    fn alive(pid: u32) -> bool {
        let pid = libc::pid_t::try_from(pid).unwrap();
        // SAFETY: signal 0 sends nothing; no memory is touched.
        #[allow(unsafe_code)]
        let r = unsafe { libc::kill(pid, 0) };
        r == 0
    }

    /// A group has ended with its last member, not with its leader.
    #[test]
    fn a_group_ends_with_its_last_member() {
        let (mut leader, mut member) = sleeping_group();
        let pgid = libc::pid_t::try_from(leader.id()).unwrap();
        leader.kill().unwrap();
        leader.wait().unwrap();
        for _ in 0..20 {
            assert!(!group_ended(pgid));
        }
        member.kill().unwrap();
        while !group_ended(pgid) {
            std::thread::sleep(Duration::from_millis(1));
        }
    }

    /// The whole group is killed and waited for. The members are our children
    /// here, as orphans are where this process is pid 1: they are reaped.
    #[test]
    fn a_kill_waits_for_every_member_of_the_group() {
        use std::os::unix::process::CommandExt;
        let (leader, member) = sleeping_group();
        let mut members = vec![member];
        members.resize_with(5, || {
            Command::new("sleep")
                .arg("60")
                .process_group(i32::try_from(leader.id()).unwrap())
                .spawn()
                .unwrap()
        });
        let pids: Vec<u32> = std::iter::once(&leader)
            .chain(&members)
            .map(std::process::Child::id)
            .collect();
        assert_eq!(
            kill_child(leader, true, Duration::from_secs(30)),
            GitEnd::Killed
        );
        assert!(!pids.into_iter().any(alive));
    }

    /// The look at the group is repeated until it has ended, and given up
    /// at the bound.
    #[test]
    fn a_kill_waits_within_its_bound() {
        let (leader, member) = sleeping_group();
        let looks = std::cell::Cell::new(0);
        let third = |_| {
            looks.set(looks.get() + 1);
            looks.get() == 3
        };
        let long = Duration::from_secs(30);
        assert_eq!(kill_child_until(leader, true, long, &third), GitEnd::Killed);
        assert_eq!(looks.get(), 3);
        drop(member);

        let (leader, member) = sleeping_group();
        let start = Instant::now();
        let bound = Duration::from_millis(200);
        assert_eq!(
            kill_child_until(leader, true, bound, &|_| false),
            GitEnd::KilledNotEnded
        );
        assert!(start.elapsed() >= bound && start.elapsed() < Duration::from_secs(20));
        drop(member);

        // No group of its own, or no wait: never said to have ended.
        let (leader, member) = sleeping_group();
        assert_eq!(
            kill_child_until(leader, true, Duration::ZERO, &|_| true),
            GitEnd::KilledNotEnded
        );
        assert_eq!(
            kill_child_until(member, false, long, &|_| true),
            GitEnd::KilledNotEnded
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_member_has_ended_only_with_all_its_threads() {
        let stat = |name: &str, state: &str, threads: u32| {
            format!("7 ({name}) {state} 1 42 42 0 -1 4 0 0 0 0 0 0 0 0 20 0 {threads} 0 9\n")
        };
        for (name, state, threads, want) in [
            ("git", "Z", 1, true),
            ("git", "X", 0, true),
            ("git", "Z", 2, false),
            ("git", "D", 1, false),
            ("git", "R", 1, false),
            (") Z 1 9 (", "S", 1, false),
        ] {
            let line = stat(name, state, threads);
            assert_eq!(stat_group(line.as_bytes()), Some((42, want)), "{line}");
        }
        assert_eq!(stat_group(b"7 (git) Z 1"), None);
        // Our own group is not dead, and none is not "all dead".
        // SAFETY: getpgrp(2) has no arguments and cannot fail.
        #[allow(unsafe_code)]
        let own = unsafe { libc::getpgrp() };
        assert!(!only_dead_members(own));
        assert!(!only_dead_members(libc::pid_t::MAX));
    }

    /// Only locks that were absent before the fetch go, only regular files,
    /// and never through a link or out of `refs/`.
    #[test]
    fn only_new_ref_locks_are_removed() {
        use std::os::unix::fs::symlink;
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().join("m");
        let outside = root.path().join("outside");
        for d in [&dir.join("refs/heads/a"), &dir.join("reftable"), &outside] {
            std::fs::create_dir_all(d).unwrap();
        }
        symlink(&outside, dir.join("refs/heads/link")).unwrap();
        let odd = "refs/heads/a/\u{202e}$(x);'\"&-\u{e9}";
        let refs = [
            "refs/heads/new",
            "refs/heads/old",
            "refs/heads/dir",
            "refs/heads/to",
            "refs/heads/link/x",
            "refs/heads/../../escape",
            "refs/../config",
            "/refs/heads/abs",
            odd,
        ]
        .map(str::to_owned);
        let lock = |name: &str| dir.join(format!("{name}.lock"));
        let write = |p: &Path| std::fs::write(p, b"x").unwrap();
        write(&lock("refs/heads/old"));
        write(&lock("packed-refs"));
        write(&dir.join("reftable/old.ref.lock"));
        let locks = FetchLocks::before(&dir, &refs);

        let gone = [
            lock("refs/heads/new"),
            lock(odd),
            lock("HEAD"),
            dir.join("reftable/tables.list.lock"),
        ];
        let stay = [
            lock("refs/heads/old"),
            lock("packed-refs"),
            dir.join("reftable/old.ref.lock"),
            // Not a lock of this fetch.
            lock("refs/heads/other"),
            lock("config"),
            dir.join("reftable/0x1.ref"),
            outside.join("x.lock"),
            root.path().join("escape.lock"),
        ];
        for p in gone.iter().chain(&stay) {
            write(p);
        }
        std::fs::create_dir(lock("refs/heads/dir")).unwrap();
        symlink(outside.join("x.lock"), lock("refs/heads/to")).unwrap();
        locks.remove_new();
        for p in &gone {
            assert!(!p.exists(), "{}", p.display());
        }
        for p in &stay {
            assert!(p.is_file(), "{}", p.display());
        }
        assert!(lock("refs/heads/dir").is_dir());
        assert!(lock("refs/heads/to").is_symlink());

        // `reftable/` itself a link: not entered.
        std::fs::remove_dir_all(dir.join("reftable")).unwrap();
        let locks = FetchLocks::before(&dir, &[]);
        symlink(&outside, dir.join("reftable")).unwrap();
        locks.remove_new();
        assert!(outside.join("x.lock").is_file());
    }

    #[test]
    fn v2_status_comes_from_each_active_layer() {
        let root = tempfile::tempdir().unwrap();
        let layers = root.path().join("objects/info/commit-graphs");
        std::fs::create_dir_all(&layers).unwrap();
        let names = ["1".repeat(40), "2".repeat(40)];
        let chain = layers.join("commit-graph-chain");
        std::fs::write(&chain, names.join("\n") + "\n").unwrap();
        let mut bytes = b"CGPH\x01\x01\x01\x00BDAT".to_vec();
        bytes.extend(32u64.to_be_bytes());
        bytes.extend([0; 12]);
        bytes.extend(2u32.to_be_bytes());
        for name in &names {
            std::fs::write(layers.join(format!("graph-{name}.graph")), &bytes).unwrap();
        }
        assert!(v2_graph_layers(root.path()).unwrap());
        bytes[32..36].copy_from_slice(&1u32.to_be_bytes());
        std::fs::write(layers.join(format!("graph-{}.graph", names[0])), &bytes).unwrap();
        assert!(!v2_graph_layers(root.path()).unwrap());
        std::fs::write(chain, "invalid-layer-name\n").unwrap();
        assert!(v2_graph_layers(root.path()).is_err());
    }

    #[test]
    fn graph_cleanup_removes_only_leftovers_and_waits_for_fresh_locks() {
        let root = tempfile::tempdir().unwrap();
        let info = root.path().join("objects/info");
        let layers = info.join("commit-graphs");
        std::fs::create_dir_all(&layers).unwrap();
        let named = "1".repeat(40);
        let chain = layers.join("commit-graph-chain");
        std::fs::write(&chain, format!("{named}\n")).unwrap();
        let keep = layers.join(format!("graph-{named}.graph"));
        let orphan = layers.join(format!("graph-{}.graph", "2".repeat(40)));
        let tmp = layers.join("tmp_graph_x1Y2z3");
        let lock = layers.join("commit-graph-chain.lock");
        for p in [&keep, &orphan, &tmp, &lock] {
            std::fs::write(p, b"bytes").unwrap();
        }
        let size = commit_graph_bytes(root.path());
        assert_eq!(size, dir_size(&root.path().join("objects")));
        // A fresh lock: nothing removed.
        assert_eq!(
            clean_commit_graph(root.path(), Duration::from_secs(3600)).unwrap(),
            GraphArea::Busy
        );
        assert_eq!(commit_graph_bytes(root.path()), size);
        assert_eq!(
            clean_commit_graph(root.path(), Duration::ZERO).unwrap(),
            GraphArea::Ready
        );
        assert!(keep.exists() && chain.exists());
        assert!(!orphan.exists() && !tmp.exists() && !lock.exists());
        // A damaged chain names nothing: every layer goes.
        std::fs::write(&chain, "damaged\n").unwrap();
        assert_eq!(
            clean_commit_graph(root.path(), Duration::ZERO).unwrap(),
            GraphArea::Ready
        );
        assert!(!keep.exists());
        // An entry that is not a regular file: an error, nothing removed.
        std::fs::write(&tmp, b"bytes").unwrap();
        std::fs::create_dir(layers.join("subdir")).unwrap();
        assert!(clean_commit_graph(root.path(), Duration::ZERO).is_err());
        assert!(tmp.exists());
        std::fs::remove_dir(layers.join("subdir")).unwrap();
        std::fs::write(info.join("commit-graph"), b"bytes").unwrap();
        remove_commit_graph(root.path()).unwrap();
        assert_eq!(commit_graph_bytes(root.path()), 0);
    }

    #[test]
    fn fetch_args_are_hardened() {
        let args = fetch_args("https://example.com/a.git");
        for spec in REFSPECS {
            assert!(args.iter().any(|a| a == spec), "missing {spec}");
        }
        assert!(!args.iter().any(|a| a.contains("--mirror")));
        assert!(!args.iter().any(|a| a.contains("refs/changes")));
        assert!(!args.iter().any(|a| a.contains("refs/pull")));
        assert!(args.iter().any(|a| a == "--no-recurse-submodules"));
        // The URL follows `--` so it can never be parsed as an option.
        let dd = args.iter().position(|a| a == "--").unwrap();
        assert_eq!(args[dd + 1], "https://example.com/a.git");
    }

    #[test]
    fn fetch_refs_rejects_wildcard_and_foreign_refspecs() {
        let dir = tempfile::tempdir().unwrap();
        let opts = MirrorOptions::new(dir.path(), dir.path());
        let caps = Caps {
            max_pack_bytes: 1 << 20,
            max_blobs: 10,
        };
        for bad in [
            "+refs/heads/*:refs/heads/*",
            "refs/heads/a:refs/heads/a",
            "+refs/heads/a:refs/heads/b",
            "+refs/changes/1:refs/changes/1",
            "+refs/pull/1/head:refs/pull/1/head",
        ] {
            let err = fetch_refs(
                dir.path(),
                "https://example.test/a.git",
                &[bad.to_string()],
                caps,
                &opts,
                &[],
                &dir.path().join("log"),
            )
            .unwrap_err();
            assert!(err.to_string().contains("explicit"), "{bad}: {err}");
        }
    }

    #[test]
    fn parses_advertisement_and_collisions() {
        let out = "ref: refs/heads/main\tHEAD\n\
a\tHEAD\n\
a\trefs/heads/main\n\
b\trefs/tags/V1.0\n\
c\trefs/tags/v1.0\n\
d\trefs/tags/v1.0^{}\n\
e\trefs/pull/1/head\n";
        let adv = parse_advertisement(out);
        assert_eq!(adv.head.as_deref(), Some("refs/heads/main"));
        assert_eq!(
            adv.refs,
            ["refs/heads/main", "refs/tags/V1.0", "refs/tags/v1.0"]
        );
        assert_eq!(
            case_collisions(&adv.refs),
            [vec![
                "refs/tags/V1.0".to_string(),
                "refs/tags/v1.0".to_string()
            ]]
        );
    }

    #[test]
    fn parses_symref() {
        let out = "ref: refs/heads/unstable\tHEAD\nabc\tHEAD\n";
        assert_eq!(
            parse_symref_head(out).as_deref(),
            Some("refs/heads/unstable")
        );
        assert_eq!(parse_symref_head("abc\tHEAD\n"), None);
        assert_eq!(parse_symref_head("ref: refs/tags/x\tHEAD\n"), None);
    }
}
