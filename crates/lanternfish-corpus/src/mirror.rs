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
}

/// How long a killed git and all it started may take to end. Past it nothing
/// is cleaned up. A SIGKILLed process ends in milliseconds unless it is in
/// an uninterruptible sleep (a dead disk or network filesystem), which can
/// last for ever.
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
    let git = Git {
        child: cmd.spawn().context("spawning git fetch")?,
        alive: None,
    };
    Ok(watch_fetch(git, dir, caps, opts, Some(log), Limits::default())?.0)
}

/// Wall-clock limits for [`watch_fetch`].
#[derive(Debug, Clone, Copy, Default)]
struct Limits {
    stall: Option<Duration>,
    deadline: Option<Duration>,
}

/// How a git process we started came to its end.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GitEnd {
    /// It exited by itself, and so removed its own locks. All it started
    /// has ended too, unless it was successful: that is not looked at.
    Exited,
    /// A signal ended it, ours or another's, and all it started has ended
    /// too: nothing of it can write any more.
    Killed,
    /// Something it started may still write.
    NotEnded,
}

/// The end of one git process: how, which, and how long we waited for it.
#[derive(Debug, Clone, Copy)]
pub struct Ended {
    pub how: GitEnd,
    /// Its process id.
    pub pid: u32,
    /// From our signal until it and all it started had ended, or until we
    /// gave up ([`KILL_WAIT`]). Zero where we did not have to wait.
    pub waited: Duration,
}

impl Ended {
    /// A text for the operator's log when the wait was a long one. It names
    /// no repository.
    pub fn slow(&self) -> Option<String> {
        let what = match self.how {
            GitEnd::NotEnded => "something it started may still run, nothing was removed",
            _ => "it and all it started have ended",
        };
        (self.waited >= SLOW_END).then(|| {
            let s = self.waited.as_secs_f32();
            format!("waited {s:.1} s for the end of git: {what}")
        })
    }
}

/// A wait for the end of git from here on is reported: it normally takes
/// milliseconds.
const SLOW_END: Duration = Duration::from_secs(1);

/// A running git.
struct Git {
    child: std::process::Child,
    /// It leads a process group, and it and all it started hold the write
    /// end of this pipe: end of file means that every one of them has ended,
    /// also one that left the group. The kernel closes a process's files only
    /// when its last thread is past its last system call.
    ///
    /// No git helper closes what it inherits, except the fsmonitor daemon,
    /// which is switched off. A daemonised `git maintenance` keeps the end
    /// open: then the wait runs to its bound and nothing is removed.
    alive: Option<std::io::PipeReader>,
}

impl Git {
    /// Start `cmd`, a hardened git command, as the leader of a process
    /// group, with the pipe. Its program, arguments and the environment set
    /// on it count; its standard streams are the ones given here.
    ///
    /// `Command` can hand a child the three standard streams only, and git's
    /// helpers get others. Setting up one more descriptor between fork and
    /// exec (`pre_exec`) makes the standard library fork, which copies the
    /// page tables of the whole daemon: 15 to 37 ms for each GB of its
    /// memory, at every fetch. So a shell gets the pipe as its standard
    /// output, makes it descriptor 3 and becomes git: the same process, in
    /// the same group, for 0.7 ms whatever the daemon's size. It interprets
    /// no argument. Both ends are close-on-exec in this process at all times,
    /// so no other child gets one. (macOS sets that in a second step: a child
    /// started just between them delays end of file, which errs towards not
    /// removing.)
    fn lead(cmd: &Command, stdin: Stdio, stderr: Stdio) -> std::io::Result<Self> {
        use std::os::unix::process::CommandExt;
        let (alive, held) = std::io::pipe()?;
        let mut sh = Command::new("/bin/sh");
        git::scrub_env(&mut sh);
        for (k, v) in cmd.get_envs() {
            match v {
                Some(v) => sh.env(k, v),
                None => sh.env_remove(k),
            };
        }
        sh.args(["-c", r#"exec "$@" 3>&1 >/dev/null"#, "sh"])
            .arg(cmd.get_program())
            .args(cmd.get_args())
            .stdin(stdin)
            .stdout(held)
            .stderr(stderr)
            .process_group(0);
        // Dropping `sh` closes our own write end.
        Ok(Git {
            child: sh.spawn()?,
            alive: Some(alive),
        })
    }

    /// SIGKILL what is left of it: the whole group (git's transport helpers
    /// too) when it leads one. Then wait up to [`KILL_WAIT`] until git and
    /// all it started have ended: a helper that is still dying can finish
    /// creating a file.
    ///
    /// Git may have ended already, by itself or by another's signal, and been
    /// reaped. While a helper is left in its group no new process gets its
    /// number; with none left the signal finds no group. (The number would
    /// have to be given out again in the moment since the reaping.)
    fn end(mut self) -> Ended {
        use std::os::unix::process::ExitStatusExt;
        let (pid, start) = (self.child.id(), Instant::now());
        let Some(mut alive) = self.alive else {
            let _ = self.child.kill();
            let _ = self.child.wait();
            return Ended {
                how: GitEnd::NotEnded,
                pid,
                waited: Duration::ZERO,
            };
        };
        // A pid of 0 or 1, or one outside pid_t, is never signalled.
        if let Ok(pgid) = libc::pid_t::try_from(pid)
            && pgid > 1
        {
            // kill(2) on the group: no `kill` binary looked up on PATH (TM-G9).
            // SAFETY: kill(2) takes plain integers and touches no memory.
            #[allow(unsafe_code)]
            let _ = unsafe { libc::kill(-pgid, libc::SIGKILL) };
        }
        let (tx, rx) = std::sync::mpsc::channel();
        // A thread: past the bound it still reaps git whenever that ends.
        let wait = move || {
            let reaped = self.child.wait();
            let closed = std::io::copy(&mut alive, &mut std::io::sink());
            let _ = tx.send(match (reaped, closed) {
                (Ok(status), Ok(_)) if status.signal().is_some() => GitEnd::Killed,
                (Ok(_), Ok(_)) => GitEnd::Exited,
                _ => GitEnd::NotEnded,
            });
        };
        let _ = std::thread::Builder::new().spawn(wait);
        Ended {
            how: rx.recv_timeout(KILL_WAIT).unwrap_or(GitEnd::NotEnded),
            pid,
            waited: start.elapsed(),
        }
    }
}

/// Wait for a running fetch, killing it if the on-disk size exceeds the
/// pack cap.
fn watch_fetch(
    mut git: Git,
    dir: &Path,
    caps: Caps,
    opts: &MirrorOptions,
    log: Option<&Path>,
    limits: Limits,
) -> Result<(Fetch, Ended)> {
    let objects = dir.join("objects");
    let start = std::time::Instant::now();
    let mut last_size = dir_size(&objects);
    let mut last_growth = start;
    loop {
        if let Some(status) = git.child.try_wait()? {
            if status.success() {
                let ended = Ended {
                    how: GitEnd::Exited,
                    pid: git.child.id(),
                    waited: Duration::ZERO,
                };
                return Ok((Fetch::Done, ended));
            }
            // Git never exits so: it is the shell of [`Git::lead`], which
            // could not start it. Its text ("not found") is not git's.
            if git.alive.is_some() && matches!(status.code(), Some(126 | 127)) {
                let e = std::io::Error::from(std::io::ErrorKind::NotFound);
                return Err(e).context("starting git");
            }
            let text = log
                .and_then(|p| std::fs::read_to_string(p).ok())
                .unwrap_or_default();
            return Ok((Fetch::Failed(format!("({status}) {text}")), git.end()));
        }
        let size = dir_size(&objects);
        if size != last_size {
            last_size = size;
            last_growth = std::time::Instant::now();
        }
        if let Some(d) = limits.deadline
            && start.elapsed() >= d
        {
            let why = format!("fetch killed: still running after the {d:?} deadline");
            return Ok((Fetch::Failed(why), git.end()));
        }
        if let Some(st) = limits.stall
            && last_growth.elapsed() >= st
        {
            let why = format!("fetch killed: no object data for {st:?}");
            return Ok((Fetch::Failed(why), git.end()));
        }
        if size > caps.max_pack_bytes {
            let why = format!(
                "object bytes exceeded cap {} during fetch (>= {size})",
                caps.max_pack_bytes
            );
            return Ok((Fetch::OverCap(why), git.end()));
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
/// Nothing a killed git leaves is removed here: [`Ended`] says whether
/// the caller, who holds the mirror's lease, may.
pub fn fetch_refs(
    dir: &Path,
    url: &str,
    refspecs: &[String],
    caps: Caps,
    opts: &MirrorOptions,
    env: &[(String, String)],
    log: &Path,
) -> Result<(RefFetchOutcome, Ended)> {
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
    .envs(env.iter().map(|(k, v)| (k, v)));
    let mut git = Git::lead(&cmd, Stdio::piped(), log_file.into()).context("spawning git fetch")?;
    {
        use std::io::Write;
        let mut stdin = git.child.stdin.take().context("fetch stdin")?;
        let mut body = refspecs.join("\n");
        body.push('\n');
        // git reads every refspec before it negotiates, so this cannot
        // deadlock against its (discarded) output.
        if let Err(e) = stdin.write_all(body.as_bytes()) {
            // It still waits for its refspecs: it has written nothing.
            git.end();
            return Err(e).context("writing refspecs to git fetch");
        }
    }
    let limits = Limits {
        stall: opts.stall_timeout,
        deadline: opts.deadline,
    };
    let (fetch, end) = watch_fetch(git, dir, caps, opts, Some(log), limits)?;
    let outcome = match fetch {
        Fetch::Done => RefFetchOutcome::Done,
        Fetch::OverCap(r) => RefFetchOutcome::OverCap(r),
        Fetch::Failed(l) => RefFetchOutcome::Failed(l),
    };
    Ok((outcome, end))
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

/// Write an incremental commit graph with v2 path Bloom filters in a locked
/// sync mirror, after [`clean_commit_graph`]. Git's stderr goes to `log`.
/// The object-byte watchdog also counts temporary graph layers. A local
/// graph build can spend its whole deadline hashing paths without producing
/// new bytes, so only the total deadline applies to this step. A write that
/// is killed or fails has its leftovers removed before this returns, unless
/// something it started may still write or `leased` says the lease is lost.
pub fn write_commit_graph(
    dir: &Path,
    caps: Caps,
    opts: &MirrorOptions,
    deadline: Duration,
    log: &Path,
    leased: &dyn Fn() -> bool,
) -> Result<RefFetchOutcome> {
    use std::io::Read;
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
    let mut cmd = opts.git(Some(dir));
    cmd.args([
        "-c",
        "commitGraph.changedPathsVersion=2",
        "commit-graph",
        "write",
        "--reachable",
        "--changed-paths",
        split,
        "--no-progress",
    ])
    .env("GIT_NO_LAZY_FETCH", "1");
    let git =
        Git::lead(&cmd, Stdio::null(), log_file.into()).context("spawning git commit-graph")?;
    let limits = Limits {
        deadline: Some(remaining),
        stall: None,
    };
    let (fetch, end) = watch_fetch(git, dir, caps, opts, None, limits)?;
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
    // The caller logs the reason of a failed write.
    let slow = end.slow().map_or_else(String::new, |s| s + "; ");
    let outcome = match outcome {
        RefFetchOutcome::OverCap(r) => RefFetchOutcome::OverCap(slow + &r),
        RefFetchOutcome::Failed(r) => RefFetchOutcome::Failed(slow + &r),
        done => done,
    };
    if end.how != GitEnd::NotEnded && leased() {
        // A git that failed by itself removed its own lock: one that is here
        // is another's, whatever its age, and then nothing is removed.
        let left_over = if end.how == GitEnd::Killed {
            Duration::ZERO
        } else {
            Duration::MAX
        };
        clean_commit_graph(dir, left_over)?;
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

    /// As [`Git::lead`] does a git, runs a shell that starts a helper outside
    /// the process group. The helper writes `late` when it ends: after
    /// `seconds`, or when `out` has gone with the test's directory.
    fn led(dir: &Path, seconds: &str) -> Git {
        const SCRIPT: &str = r#"perl -MPOSIX -e 'my $s = shift; POSIX::setsid();
            open F, ">out"; close F; my $end = time + $s;
            while (time < $end && -e "out") { select undef, undef, undef, 0.02 }
            open F, ">late"' "$1" &
            until [ -e out ]; do sleep 0.01; done; : >go; exec sleep 60"#;
        let mut cmd = Command::new("/bin/sh");
        cmd.args(["-c", &format!("cd '{}'; {SCRIPT}", dir.display())])
            .args(["sh", seconds]);
        let git = Git::lead(&cmd, Stdio::null(), Stdio::null()).unwrap();
        while !dir.join("go").exists() {
            std::thread::sleep(Duration::from_millis(1));
        }
        git
    }

    fn there(pid: u32) -> bool {
        // SAFETY: signal 0 sends nothing; no memory is touched.
        #[allow(unsafe_code)]
        let r = unsafe { libc::kill(libc::pid_t::try_from(pid).unwrap(), 0) };
        r == 0
    }

    /// Git has ended with the last process it started, also one that a kill
    /// of the group did not reach. Our other children do not count: they do
    /// not inherit the pipe.
    #[test]
    fn the_end_of_git_is_the_end_of_all_it_started() {
        let d = tempfile::tempdir().unwrap();
        let git = led(d.path(), "2");
        let mut other = Command::new("sleep").arg("60").spawn().unwrap();
        let pid = git.child.id();
        assert_eq!(git.end().how, GitEnd::Killed);
        assert!(d.path().join("late").exists());
        assert!(!there(pid), "git was not reaped");
        other.kill().unwrap();
        other.wait().unwrap();
    }

    /// One that lives on ends the wait at its bound, and git is reaped.
    #[test]
    fn a_live_helper_ends_the_wait_at_its_bound() {
        let d = tempfile::tempdir().unwrap();
        let git = led(d.path(), "60");
        let pid = git.child.id();
        let ended = git.end();
        assert_eq!(ended.how, GitEnd::NotEnded);
        assert!(!there(pid), "git was not reaped");
        let slow = ended.slow().unwrap();
        assert!(slow.contains("may still run"), "{slow}");
    }

    /// Children that another thread starts while git is started do not get
    /// the pipe: git's end is not the end of theirs.
    #[test]
    fn a_child_started_at_the_same_moment_does_not_hold_the_pipe() {
        let done = std::sync::atomic::AtomicBool::new(false);
        let mut others = std::thread::scope(|s| {
            let start = || {
                let mut all = Vec::new();
                while !done.load(std::sync::atomic::Ordering::Relaxed) && all.len() < 2000 {
                    all.push(Command::new("sleep").arg("60").spawn().unwrap());
                }
                all
            };
            let others = s.spawn(start);
            let mut cmd = Command::new("sleep");
            cmd.arg("60");
            let slow = (0..50).find_map(|_| {
                let git = Git::lead(&cmd, Stdio::null(), Stdio::null()).unwrap();
                git.end().slow()
            });
            done.store(true, std::sync::atomic::Ordering::Relaxed);
            (others.join().unwrap(), slow)
        });
        for other in &mut others.0 {
            other.kill().unwrap();
            other.wait().unwrap();
        }
        assert_eq!(others.1, None);
    }

    /// A git whose end cannot be read is not taken for one that exited.
    #[test]
    fn an_unknown_end_is_not_an_exit() {
        let cmd = Command::new("true");
        let git = Git::lead(&cmd, Stdio::null(), Stdio::null()).unwrap();
        let pid = libc::pid_t::try_from(git.child.id()).unwrap();
        // Reaped behind its back, so that waiting for it fails.
        // SAFETY: waitpid(2) accepts a null status and touches no memory.
        #[allow(unsafe_code)]
        let r = unsafe { libc::waitpid(pid, std::ptr::null_mut(), 0) };
        assert_eq!(r, pid);
        assert_eq!(git.end().how, GitEnd::NotEnded);
    }

    /// A git that cannot be started is an error of its own, not a failed
    /// fetch with the shell's text.
    #[test]
    fn a_git_that_is_not_there_is_an_error() {
        let d = tempfile::tempdir().unwrap();
        let cmd = Command::new(d.path().join("no-git"));
        let git = Git::lead(&cmd, Stdio::null(), Stdio::null()).unwrap();
        let opts = MirrorOptions::new(d.path(), d.path());
        let caps = Caps {
            max_pack_bytes: 1,
            max_blobs: 1,
        };
        let e = watch_fetch(git, d.path(), caps, &opts, None, Limits::default()).unwrap_err();
        assert_eq!(e.to_string(), "starting git");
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
