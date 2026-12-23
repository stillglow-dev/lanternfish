//! Startup checks of the host environment, run by `check-config` and at
//! the top of `run` before anything is opened (TM-G7, TM-G9;
//! `docs/design/deploy.md` §4.3 and §5.2, `security-gaps.md` §2 item 1).
//!
//! - **`data_dir`** must be a directory owned by the daemon's effective uid
//!   with no group or other bits (`0700`): it holds the mirrors, the store
//!   and the index. `run` creates it `0700` when it is absent;
//!   `check-config` creates nothing.
//! - **git** is selected once ([`select_git`], R160): `$LANTERNFISH_GIT`
//!   when set (an absolute path; a bare `git` is refused, and a git that
//!   fails the checks is an error, never passed over); else the first
//!   `git` on `PATH` ([`lanternfish_core::git::git_on_path`]: absolute
//!   entries only), with `/opt/homebrew/bin/git` taken instead only when
//!   that `PATH` git passes the owner and mode checks but reports a
//!   version below 2.46 (its helpers are not examined: it is not used); else
//!   `/opt/homebrew/bin/git`. It must be a regular executable owned by
//!   the daemon's uid or root that nobody else can write, and report
//!   version 2.46 or newer.
//!   2.45 brought reftable, which mirrors need for case-colliding refs;
//!   2.46 brought `git refs migrate` (the R53 path for an existing mirror)
//!   and changed-path Bloom filters v2 (history). Below 2.46 the daemon
//!   would quietly take untested fallbacks, so it refuses (R88).
//! - **git's helpers**: the directory `git --exec-path` names, and `git`
//!   and `git-remote-https` in it (every fetch runs both: git starts its
//!   helpers through `<exec-path>/git`), must be owned by the daemon's uid
//!   or root and writable by nobody else, as the binary (R88). A link is
//!   judged by its target. The libraries they load and the directories
//!   above them are not checked here: the install procedure owns that
//!   (`docs/design/macos-install.md` §4).
//! - **The checked git is the git used**: preflight resolves git once and
//!   pins it (`lanternfish_core::git::pin_git_binary`), so no later call
//!   re-resolves it (R88).
//!
//! Every git call here runs through the same hardened environment as
//! every other git call.
//!
//! Every failure ends the process with a clear error (fail closed).

use std::io::Read;
use std::os::unix::fs::{DirBuilderExt, MetadataExt};
use std::path::Path;
use std::process::Stdio;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail, ensure};
use lanternfish_scm::secfile::Ids;

use crate::config::Config;

/// The oldest git the daemon runs (`deploy.md` §4.3; R88): 2.46, for
/// `git refs migrate` and Bloom filters v2 on top of 2.45's reftable.
/// One floor on every platform, so every install runs the tested paths.
pub const MIN_GIT: (u32, u32) = (2, 46);
/// How long `git --version` may take **[T]**.
const GIT_VERSION_TIMEOUT: Duration = Duration::from_secs(10);

/// What `check-config` found about `data_dir`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DataDir {
    /// Present, and it passes.
    Ok,
    /// Absent: `run` will create it `0700`.
    WillCreate,
}

/// Check `data_dir`; with `create`, make it `0700` first when absent.
pub fn check_data_dir(p: &Path, create: bool, ids: Ids) -> Result<DataDir> {
    ensure!(p.is_absolute(), "data_dir must be absolute");
    let md = match std::fs::metadata(p) {
        Ok(md) => md,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            if !create {
                return Ok(DataDir::WillCreate);
            }
            std::fs::DirBuilder::new()
                .recursive(true)
                .mode(0o700)
                .create(p)
                .with_context(|| format!("creating data_dir {}", p.display()))?;
            std::fs::metadata(p).with_context(|| format!("data_dir {}", p.display()))?
        }
        Err(e) => return Err(e).with_context(|| format!("data_dir {}", p.display())),
    };
    ensure!(md.is_dir(), "data_dir {} is not a directory", p.display());
    ensure!(
        md.uid() == ids.euid,
        "data_dir {} is owned by uid {}; it must be owned by uid {} (the daemon)",
        p.display(),
        md.uid(),
        ids.euid
    );
    let mode = md.mode() & 0o7777;
    ensure!(
        mode & 0o077 == 0,
        "data_dir {} has mode {mode:o}; it must be 0700 (no group or other access). On a \
         Kubernetes volume with fsGroup, point data_dir at a 0700 subdirectory of the volume",
        p.display()
    );
    Ok(DataDir::Ok)
}

/// How much room above the floor an index build wants (R125): under this,
/// `check-config` warns.
pub const BUILD_HEADROOM_BYTES: u64 = 10 << 30;

/// What `check-config` makes of the free disk against `[index]
/// disk_floor_gb` (R125).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DiskVerdict {
    /// Room enough, or no floor.
    Ok,
    /// Fine to start, but worth saying.
    Warn(String),
    /// The index role would skip every run: refused.
    Refuse(String),
}

/// Judge `free` bytes (`None`: could not be measured, refused as the runtime
/// skips every run then) on the volume of
/// `dir` against the floor. Below the floor the index role skips every run
/// (`disk_floor`) and a first start never serves, so it is refused; under
/// [`BUILD_HEADROOM_BYTES`] above the floor it is a warning.
pub fn judge_disk(free: Option<u64>, floor_bytes: u64, dir: &Path) -> DiskVerdict {
    const GIB: u64 = 1 << 30;
    if floor_bytes == 0 {
        return DiskVerdict::Ok;
    }
    let Some(free) = free else {
        // The runtime treats an unmeasurable volume as below the floor and
        // skips every run, so this refuses too.
        return DiskVerdict::Refuse(format!(
            "could not measure the free space on the volume of {}; the index role treats that \
             as below index.disk_floor_gb = {} GiB and would skip every run (/readyz reason \
             disk_floor)",
            dir.display(),
            floor_bytes / GIB
        ));
    };
    if free < floor_bytes {
        return DiskVerdict::Refuse(format!(
            "{} has {} GiB free, below index.disk_floor_gb = {}: the index role would skip \
             every run and /readyz would stay not ready with reason disk_floor. Free space on \
             that volume, or lower index.disk_floor_gb",
            dir.display(),
            free / GIB,
            floor_bytes / GIB
        ));
    }
    let room = free - floor_bytes;
    if room < BUILD_HEADROOM_BYTES {
        return DiskVerdict::Warn(format!(
            "{} has {} GiB free above index.disk_floor_gb = {}; an index build wants about {} \
             GiB of room above the floor, so a large corpus may stop with reason disk_floor",
            dir.display(),
            room / GIB,
            floor_bytes / GIB,
            BUILD_HEADROOM_BYTES / GIB
        ));
    }
    DiskVerdict::Ok
}

/// `check-config`'s disk judgement for `cfg`: only when this process
/// has the index role (the floor is that role's), measured on the volume
/// that holds the index. What the next `run` removes first counts
/// as free, and the verdict says so.
pub fn check_disk(cfg: &Config) -> DiskVerdict {
    if !cfg.roles.contains(&crate::config::Role::Index) {
        return DiskVerdict::Ok;
    }
    let gb = cfg
        .index
        .as_ref()
        .and_then(|i| i.disk_floor_gb)
        .unwrap_or(crate::indexer::DEFAULT_DISK_FLOOR_GB);
    let (dir, floor) = (cfg.index_dir(), gb.saturating_mul(1 << 30));
    let verdict = judge_index_dir(&dir, floor);
    if !matches!(verdict, DiskVerdict::Refuse(_)) {
        return verdict;
    }
    // `run` starts by removing what an ended graph build left. Refused here,
    // it would never get to it.
    let removed = crate::deps_build::bytes_run_removes(cfg).unwrap_or(0);
    match crate::indexer::free_bytes(&dir) {
        Some(free) if removed > 0 && free.saturating_add(removed) >= floor => {
            DiskVerdict::Warn(format!(
                "{} is below index.disk_floor_gb = {gb}, but `run` removes up to {} MiB in {} that \
                 no dependency graph uses, and that is enough if nothing holds those files open",
                dir.display(),
                removed >> 20,
                cfg.deps_dir().display()
            ))
        }
        _ => verdict,
    }
}

/// The verdict for `dir`, the configured index directory. When it does not
/// exist yet nothing is measured: a config for another machine (an import,
/// a template) would otherwise be judged by this host's unrelated disk. An
/// existing directory that cannot be measured is refused (see
/// [`judge_disk`]).
pub fn judge_index_dir(dir: &Path, floor_bytes: u64) -> DiskVerdict {
    if floor_bytes > 0 && !dir.exists() {
        return DiskVerdict::Warn(format!(
            "disk floor not checked: {} does not exist yet",
            dir.display()
        ));
    }
    judge_disk(crate::indexer::free_bytes(dir), floor_bytes, dir)
}

/// Check the git binary at `git` and return its `(major, minor)` version.
pub fn check_git(git: &Path, ids: Ids) -> Result<(u32, u32)> {
    check_git_typed(git, ids).map_err(Refusal::into_error)
}

/// Why a git was refused: [`Refusal::TooOld`] when it passed the file
/// checks and reports a version below [`MIN_GIT`] (the one refusal
/// [`select_git`] answers by trying Homebrew's git), else
/// [`Refusal::Other`].
#[derive(Debug)]
pub enum Refusal {
    TooOld(anyhow::Error),
    Other(anyhow::Error),
}

impl Refusal {
    pub fn into_error(self) -> anyhow::Error {
        match self {
            Refusal::TooOld(e) | Refusal::Other(e) => e,
        }
    }
}

/// [`check_git`], telling a too-old git from any other refusal.
fn check_git_typed(git: &Path, ids: Ids) -> Result<(u32, u32), Refusal> {
    let v = check_git_file_and_version(git, ids).map_err(Refusal::Other)?;
    if v < MIN_GIT {
        return Err(Refusal::TooOld(anyhow::anyhow!(
            "git binary {} is version {}.{}; lanternfish needs git {}.{} or newer (reftable). \
             Set LANTERNFISH_GIT to a newer git",
            git.display(),
            v.0,
            v.1,
            MIN_GIT.0,
            MIN_GIT.1
        )));
    }
    let helpers = || -> Result<()> {
        let exec_path = git_exec_path(git)?;
        check_git_helpers(&exec_path, ids).with_context(|| format!("git binary {}", git.display()))
    };
    helpers().map_err(Refusal::Other)?;
    Ok(v)
}

/// The binary's own checks and its `git --version`, not yet compared with
/// [`MIN_GIT`].
fn check_git_file_and_version(git: &Path, ids: Ids) -> Result<(u32, u32)> {
    ensure!(
        git.is_absolute(),
        "git resolves to {:?}, a PATH lookup: set LANTERNFISH_GIT to the absolute path of git \
         {}.{} or newer",
        git.display().to_string(),
        MIN_GIT.0,
        MIN_GIT.1
    );
    let md = std::fs::metadata(git).with_context(|| format!("git binary {}", git.display()))?;
    ensure!(
        md.is_file(),
        "git binary {} is not a regular file",
        git.display()
    );
    ensure!(
        md.uid() == ids.euid || md.uid() == 0,
        "git binary {} is owned by uid {}; it must be owned by uid {} (the daemon) or root",
        git.display(),
        md.uid(),
        ids.euid
    );
    let mode = md.mode() & 0o7777;
    ensure!(
        mode & 0o022 == 0,
        "git binary {} has mode {mode:o}; it must not be group- or other-writable",
        git.display()
    );
    let text = git_output(git, "--version")?;
    parse_git_version(&text).with_context(|| {
        format!(
            "git binary {}: unrecognised `git --version` output",
            git.display()
        )
    })
}

/// macOS's `admin` group (gid 80): its members can already become root,
/// and Homebrew's prefix (`/opt/homebrew/bin`) is group-writable by it.
#[cfg(target_os = "macos")]
const ADMIN_GID: Option<u32> = Some(80);
#[cfg(not(target_os = "macos"))]
const ADMIN_GID: Option<u32> = None;

/// R160 review M1: why a directory owned by `uid` and group `gid`, with
/// `mode`, may not hold a name on the way to git, or `None`. It must be
/// owned by root or the daemon (`ids.euid`), not writable by others (the
/// sticky bit does not help: it keeps others from renaming only what they
/// do not own, and they can still add a name), and writable by its group
/// only when the group is root's (gid 0) or, on macOS, `admin`.
pub(crate) fn dir_problem(uid: u32, gid: u32, mode: u32, ids: Ids) -> Option<String> {
    let mode = mode & 0o7777;
    if uid != 0 && uid != ids.euid {
        return Some(format!("owned by uid {uid}"));
    }
    if mode & 0o002 != 0 {
        return Some(format!("other-writable (mode {mode:o})"));
    }
    if mode & 0o020 != 0 && gid != 0 && Some(gid) != ADMIN_GID {
        return Some(format!("group-writable by gid {gid} (mode {mode:o})"));
    }
    None
}

/// One step of a path walk.
enum Step {
    Root,
    Up,
    Name(std::ffi::OsString),
}

fn steps(p: &Path) -> impl DoubleEndedIterator<Item = Step> + '_ {
    use std::path::Component;
    p.components().filter_map(|c| match c {
        Component::RootDir => Some(Step::Root),
        Component::ParentDir => Some(Step::Up),
        Component::Normal(n) => Some(Step::Name(n.to_os_string())),
        Component::CurDir | Component::Prefix(_) => None,
    })
}

/// R160 review M1: resolve the absolute path `git` as the kernel does and
/// return the file it names, with no link left in it. Every directory
/// consulted on the way must pass
/// [`dir_problem`]: `/`, each directory of `git` as written (for a `PATH`
/// git, the `PATH` entry), the directory each link is read from and every
/// directory its target passes through, down to the directory of the file
/// itself. A link's own mode is never judged, only the directory it is in.
/// The last name is not judged as a directory: callers check the file (or
/// the exec-path directory) with the stricter [`owner_and_mode`] rule.
pub(crate) fn resolve_git_path(git: &Path, ids: Ids) -> Result<std::path::PathBuf> {
    const MAX_LINKS: u32 = 40;
    let rule = format!(
        "every directory on the way to git and its helpers must be owned by root or uid {} (the \
         daemon), not other-writable, and group-writable only by group root{}",
        ids.euid,
        if ADMIN_GID.is_some() { " or admin" } else { "" }
    );
    let judge = |d: &Path, md: &std::fs::Metadata| -> Result<()> {
        ensure!(md.is_dir(), "{} is not a directory", d.display());
        if let Some(p) = dir_problem(md.uid(), md.gid(), md.mode(), ids) {
            bail!("directory {} is {p}; {rule}", d.display());
        }
        Ok(())
    };
    ensure!(
        git.is_absolute(),
        "{} is not an absolute path",
        git.display()
    );
    let root = Path::new("/");
    judge(root, &std::fs::metadata(root).context("directory /")?)?;
    let mut cur = root.to_path_buf();
    let mut todo: std::collections::VecDeque<Step> = steps(git).collect();
    let mut links = 0;
    while let Some(step) = todo.pop_front() {
        let name = match step {
            Step::Root => {
                cur = root.to_path_buf();
                continue;
            }
            Step::Up => {
                cur.pop();
                continue;
            }
            Step::Name(n) => n,
        };
        let next = cur.join(&name);
        let md = std::fs::symlink_metadata(&next).with_context(|| next.display().to_string())?;
        if md.file_type().is_symlink() {
            links += 1;
            ensure!(links <= MAX_LINKS, "more than {MAX_LINKS} links");
            let target = std::fs::read_link(&next).with_context(|| next.display().to_string())?;
            for s in steps(&target).rev() {
                todo.push_front(s);
            }
            continue;
        }
        if !todo.is_empty() {
            judge(&next, &md)?;
        }
        cur = next;
    }
    Ok(cur)
}

/// R160 review M1: a git candidate's full check. [`resolve_git_path`]
/// (every directory on the way to it) comes first, so nothing is run from
/// a path others could have swapped; then [`check_git_typed`] on the
/// resolved file. Returns `git` as found (it is pinned: R160 re-read
/// ruling 1, so a relink by a trusted principal such as `brew upgrade`
/// keeps working, as on `main`) and the version.
pub fn check_git_candidate(
    git: &Path,
    ids: Ids,
) -> std::result::Result<(std::path::PathBuf, (u32, u32)), Refusal> {
    if !git.is_absolute() {
        // check_git_typed refuses it with the `LANTERNFISH_GIT` hint.
        return check_git_typed(git, ids).map(|v| (git.to_path_buf(), v));
    }
    let real = resolve_git_path(git, ids)
        .with_context(|| format!("git binary {}", git.display()))
        .map_err(Refusal::Other)?;
    let v = check_git_typed(&real, ids)?;
    Ok((git.to_path_buf(), v))
}

/// Homebrew's git: the fallback when `PATH` has no git, or only one that
/// is too old (R160).
pub const HOMEBREW_GIT: &str = "/opt/homebrew/bin/git";

/// Where the selected git came from (R160).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GitSource {
    /// `$LANTERNFISH_GIT`.
    Env,
    /// The first `git` on `PATH`.
    Path,
    /// [`HOMEBREW_GIT`].
    Homebrew,
    /// Pinned earlier in this process (a second preflight, or a test).
    Pinned,
}

impl GitSource {
    pub fn as_str(self) -> &'static str {
        match self {
            GitSource::Env => "env",
            GitSource::Path => "path",
            GitSource::Homebrew => "homebrew",
            GitSource::Pinned => "pinned",
        }
    }
}

/// The git preflight checked and pinned.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SelectedGit {
    /// The candidate as found (`$LANTERNFISH_GIT`, `<PATH entry>/git` or
    /// [`HOMEBREW_GIT`]), which may be a link: this path is pinned. Every
    /// directory on the way to the file it names was walked
    /// ([`resolve_git_path`]).
    pub path: std::path::PathBuf,
    pub version: (u32, u32),
    pub source: GitSource,
}

impl SelectedGit {
    /// `path=<p> version=<major>.<minor> source=<s>`, as `check-config`
    /// prints it.
    pub fn describe(&self) -> String {
        format!(
            "path={} version={}.{} source={}",
            self.path.display(),
            self.version.0,
            self.version.1,
            self.source.as_str()
        )
    }
}

/// R160: choose git. `env` is `$LANTERNFISH_GIT`, `path` is `$PATH`,
/// `homebrew` is [`HOMEBREW_GIT`] (a parameter for tests), `check` judges
/// a candidate and returns the path to pin and its version
/// ([`check_git_candidate`] in production).
///
/// - `env` set: that git, or its refusal (no fallback).
/// - else the first git on `PATH` ([`lanternfish_core::git::git_on_path`]):
///   taken if it passes; if it passes the owner and mode checks but is
///   too old (its helpers are not examined: it is not used) and is
///   not `homebrew` itself, `homebrew` is taken if it exists and passes;
///   any other refusal is an error (a `PATH` git others can write, or one
///   under a directory others can write, is not passed over).
/// - else `homebrew`, if it exists, or its refusal.
///
/// An error names each git tried and suggests `LANTERNFISH_GIT`.
pub fn select_git(
    env: Option<&std::ffi::OsStr>,
    path: Option<&std::ffi::OsStr>,
    homebrew: &Path,
    mut check: impl FnMut(&Path) -> std::result::Result<(std::path::PathBuf, (u32, u32)), Refusal>,
) -> Result<SelectedGit> {
    let pick = |(path, version), source| SelectedGit {
        path,
        version,
        source,
    };
    let want = format!(
        "set LANTERNFISH_GIT to the absolute path of git {}.{} or newer",
        MIN_GIT.0, MIN_GIT.1
    );
    if let Some(env) = env {
        let git = Path::new(env);
        if !git.is_absolute() {
            bail!(
                "LANTERNFISH_GIT is {:?}, not an absolute path (a PATH lookup): {want}",
                git.display().to_string()
            );
        }
        return match check(git) {
            Ok(r) => Ok(pick(r, GitSource::Env)),
            Err(r) => Err(r.into_error().context(format!(
                "the git LANTERNFISH_GIT names ({}) is refused",
                git.display()
            ))),
        };
    }
    let on_path = path.and_then(lanternfish_core::git::git_on_path);
    let Some(git) = on_path else {
        if !homebrew.exists() {
            bail!(
                "no git found: LANTERNFISH_GIT is not set, PATH has no executable git in an \
                 absolute directory, and {} does not exist; {want}",
                homebrew.display()
            );
        }
        return match check(homebrew) {
            Ok(r) => Ok(pick(r, GitSource::Homebrew)),
            Err(r) => Err(r.into_error().context(format!(
                "LANTERNFISH_GIT is not set and PATH has no git; {} is refused: {want}",
                homebrew.display()
            ))),
        };
    };
    match check(&git) {
        Ok(r) => Ok(pick(r, GitSource::Path)),
        Err(Refusal::TooOld(e)) if git != homebrew => {
            if !homebrew.exists() {
                return Err(e.context(format!(
                    "the first git on PATH ({}) is too old and {} does not exist; {want}",
                    git.display(),
                    homebrew.display()
                )));
            }
            match check(homebrew) {
                Ok(r) => Ok(pick(r, GitSource::Homebrew)),
                Err(h) => Err(h.into_error().context(format!(
                    "the first git on PATH ({}) is too old ({e:#}), and {} is refused; {want}",
                    git.display(),
                    homebrew.display()
                ))),
            }
        }
        Err(r) => Err(r.into_error().context(format!(
            "the first git on PATH ({}) is refused; {want}",
            git.display()
        ))),
    }
}

/// `git <arg>` under the hardened environment, with a deadline.
fn git_output(git: &Path, arg: &str) -> Result<String> {
    let mut cmd = std::process::Command::new(git);
    lanternfish_core::git::scrub_env(&mut cmd);
    for c in lanternfish_core::git::HARDENED_CONFIG {
        cmd.arg("-c").arg(c);
    }
    cmd.arg(arg)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    let mut child = cmd
        .spawn()
        .with_context(|| format!("running {} --version", git.display()))?;
    let mut out = child.stdout.take().context("git stdout")?;
    let reader = std::thread::spawn(move || {
        let mut buf = Vec::new();
        let _ = (&mut out).take(4096).read_to_end(&mut buf);
        buf
    });
    let start = Instant::now();
    let status = loop {
        if let Some(s) = child.try_wait()? {
            break s;
        }
        if start.elapsed() > GIT_VERSION_TIMEOUT {
            let _ = child.kill();
            let _ = child.wait();
            bail!(
                "{} {arg} did not finish within {:?}",
                git.display(),
                GIT_VERSION_TIMEOUT
            );
        }
        std::thread::sleep(Duration::from_millis(10));
    };
    let buf = reader.join().unwrap_or_default();
    ensure!(status.success(), "{} {arg} failed: {status}", git.display());
    Ok(String::from_utf8_lossy(&buf).into_owned())
}

pub use lanternfish_core::git::parse_git_version;

/// The directory git runs its helpers from (`git --exec-path`). The
/// hardened environment clears `GIT_EXEC_PATH`, so this is the build's.
fn git_exec_path(git: &Path) -> Result<std::path::PathBuf> {
    let text = git_output(git, "--exec-path")?;
    let line = text.strip_suffix('\n').unwrap_or(&text);
    ensure!(
        !line.is_empty() && !line.contains('\n'),
        "git binary {}: unrecognised `git --exec-path` output {:?}",
        git.display(),
        text
    );
    Ok(std::path::PathBuf::from(line))
}

/// The owner and mode rule every git file shares: the daemon's uid or
/// root, and no group or other write bit.
fn owner_and_mode(md: &std::fs::Metadata, what: &str, ids: Ids) -> Result<()> {
    ensure!(
        md.uid() == ids.euid || md.uid() == 0,
        "{what} is owned by uid {}; it must be owned by uid {} (the daemon) or root",
        md.uid(),
        ids.euid
    );
    let mode = md.mode() & 0o7777;
    ensure!(
        mode & 0o022 == 0,
        "{what} has mode {mode:o}; it must not be group- or other-writable"
    );
    Ok(())
}

/// One helper: present, a regular file (a link is followed), every
/// directory on the way to it passing [`resolve_git_path`]'s rule, and the
/// file passing [`owner_and_mode`].
fn check_helper_file(p: &Path, name: &str, ids: Ids) -> Result<()> {
    let what = format!("git helper {name} ({})", p.display());
    resolve_git_path(p, ids).with_context(|| what.clone())?;
    let md = std::fs::metadata(p).with_context(|| what.clone())?;
    ensure!(md.is_file(), "{what} is not a regular file");
    owner_and_mode(&md, &what, ids)
}

/// R88: git's helpers under `exec_path` (`git --exec-path`): the directory,
/// `git` in it and `git-remote-https` follow the binary's owner and mode
/// rule. git puts the exec-path first on `PATH` and starts every helper
/// as `git remote-https …` through it, so `<exec-path>/git` is the first
/// file a fetch runs; if it were missing, git would find `git` on the
/// inherited `PATH`. Anyone who can replace any of them runs code as the
/// daemon on the next fetch. R160 re-read ruling 2: every directory above
/// the exec-path (and on the way through a link) gets the directory rule
/// of [`resolve_git_path`], as do those on the way to each helper.
pub(crate) fn check_git_helpers(exec_path: &Path, ids: Ids) -> Result<()> {
    let what = format!("git exec-path {}", exec_path.display());
    ensure!(
        exec_path.is_absolute(),
        "{what} is not absolute; git must report an absolute exec-path"
    );
    resolve_git_path(exec_path, ids).with_context(|| what.clone())?;
    let md = std::fs::metadata(exec_path).with_context(|| what.clone())?;
    ensure!(md.is_dir(), "{what} is not a directory");
    owner_and_mode(&md, &what, ids)?;
    check_helper_file(&exec_path.join("git"), "git", ids)?;
    check_helper_file(&exec_path.join("git-remote-https"), "git-remote-https", ids)
}

/// The checks `check-config` runs beyond [`Config::validate`]. Creates
/// nothing.
pub fn check_environment(cfg: &Config) -> Result<(DataDir, SelectedGit)> {
    let ids = Ids::current();
    let d = check_data_dir(&cfg.data_dir, false, ids)?;
    let git = check_and_pin_git(ids)?;
    Ok((d, git))
}

/// The checks `run` makes before it opens anything: `data_dir` (created
/// `0700` when absent) and git.
pub fn prepare(cfg: &Config) -> Result<()> {
    prepare_and_git_version(cfg).map(|_| ())
}

pub(crate) fn prepare_and_git_version(cfg: &Config) -> Result<SelectedGit> {
    let ids = Ids::current();
    check_data_dir(&cfg.data_dir, true, ids)?;
    check_and_pin_git(ids)
}

/// Select git once ([`select_git`]), check it, and pin it: every later
/// git call in this process runs the path that was checked (R88). Once a
/// git is pinned, a later preflight checks that one again.
fn check_and_pin_git(ids: Ids) -> Result<SelectedGit> {
    if let Some(p) = lanternfish_core::git::pinned_git_binary() {
        // The same walk and checks again, on whatever the pinned path
        // resolves to now.
        let (_, v) = check_git_candidate(&p, ids).map_err(Refusal::into_error)?;
        let source = SELECTED
            .get()
            .filter(|s| s.path == p)
            .map_or(GitSource::Pinned, |s| s.source);
        return Ok(SelectedGit {
            path: p,
            version: v,
            source,
        });
    }
    let sel = select_git(
        std::env::var_os("LANTERNFISH_GIT").as_deref(),
        std::env::var_os("PATH").as_deref(),
        Path::new(HOMEBREW_GIT),
        |p| check_git_candidate(p, ids),
    )?;
    if let Err(other) = lanternfish_core::git::pin_git_binary(&sel.path) {
        bail!(
            "git {} was selected after {} was pinned",
            sel.path.display(),
            other.display()
        );
    }
    let _ = SELECTED.set(sel.clone());
    Ok(sel)
}

/// The first selection pinned in this process, for its source.
static SELECTED: std::sync::OnceLock<SelectedGit> = std::sync::OnceLock::new();

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    fn chmod(p: &Path, m: u32) {
        std::fs::set_permissions(p, std::fs::Permissions::from_mode(m)).unwrap();
    }

    const GIB: u64 = 1 << 30;

    /// R125: `check-config` compares free space with `disk_floor_gb`.
    #[test]
    fn the_disk_floor_is_judged_against_free_space() {
        let d = Path::new("/var/lib/lanternfish");
        // Room: fine.
        assert_eq!(judge_disk(Some(100 * GIB), 70 * GIB, d), DiskVerdict::Ok);
        assert_eq!(judge_disk(Some(80 * GIB), 70 * GIB, d), DiskVerdict::Ok);
        // Below the floor: refused, with the numbers and the way out.
        let DiskVerdict::Refuse(m) = judge_disk(Some(57 * GIB), 70 * GIB, d) else {
            panic!("57 GiB free against a 70 GiB floor must be refused");
        };
        assert!(
            m.contains("57 GiB free") && m.contains("disk_floor_gb = 70"),
            "{m}"
        );
        assert!(m.contains("disk_floor"), "{m}");
        assert!(m.contains("/var/lib/lanternfish"), "{m}");
        // Exactly the floor is not below it.
        assert!(!matches!(
            judge_disk(Some(70 * GIB), 70 * GIB, d),
            DiskVerdict::Refuse(_)
        ));
        // Above the floor but with under 10 GiB to build in: a warning.
        let DiskVerdict::Warn(m) = judge_disk(Some(75 * GIB), 70 * GIB, d) else {
            panic!("5 GiB above the floor must warn");
        };
        assert!(m.contains("5 GiB") && m.contains("10 GiB"), "{m}");
        // A floor of zero never refuses; a measurement that fails is refused, as at runtime.
        assert_eq!(judge_disk(Some(20 * GIB), 0, d), DiskVerdict::Ok);
        assert!(matches!(
            judge_disk(None, 5 * GIB, d),
            DiskVerdict::Refuse(_)
        ));
        assert_eq!(judge_disk(None, 0, d), DiskVerdict::Ok);
    }

    /// A missing index directory is not measured (the config may be for
    /// another machine): a warning that says so, whatever the floor; an
    /// existing one is judged.
    #[test]
    fn a_missing_index_dir_is_a_warning_not_a_measurement() {
        let d = tempfile::tempdir().unwrap();
        let missing = d.path().join("no/such/index");
        for floor in [1, 70 * GIB, u64::MAX / 2] {
            let DiskVerdict::Warn(m) = judge_index_dir(&missing, floor) else {
                panic!("a missing directory must warn");
            };
            assert!(
                m.starts_with("disk floor not checked:") && m.contains("does not exist yet"),
                "{m}"
            );
            assert!(m.contains(&missing.display().to_string()), "{m}");
        }
        assert_eq!(judge_index_dir(&missing, 0), DiskVerdict::Ok);
        // An existing directory is measured: an impossible floor refuses.
        assert!(matches!(
            judge_index_dir(d.path(), u64::MAX / 2),
            DiskVerdict::Refuse(_)
        ));
    }

    #[test]
    fn git_versions_parse() {
        assert_eq!(parse_git_version("git version 2.47.3\n"), Some((2, 47)));
        assert_eq!(
            parse_git_version("git version 2.39.5 (Apple Git-154)"),
            Some((2, 39))
        );
        assert_eq!(parse_git_version("git version 2.45.0.rc1"), Some((2, 45)));
        assert_eq!(parse_git_version("git version 3.0"), Some((3, 0)));
        assert_eq!(parse_git_version("hello"), None);
        assert_eq!(parse_git_version("git version x.y"), None);
        assert!((2, 45) < MIN_GIT && (2, 46) >= MIN_GIT && (3, 0) >= MIN_GIT);
    }

    #[test]
    fn data_dir_rules() {
        let ids = Ids::current();
        let d = tempfile::tempdir().unwrap();
        chmod(d.path(), 0o700);
        assert_eq!(check_data_dir(d.path(), false, ids).unwrap(), DataDir::Ok);
        for m in [0o755, 0o750, 0o770, 0o705, 0o701] {
            chmod(d.path(), m);
            let e = format!("{:#}", check_data_dir(d.path(), false, ids).unwrap_err());
            assert!(e.contains("must be 0700"), "{m:o}: {e}");
        }
        chmod(d.path(), 0o700);
        let stranger = Ids {
            euid: ids.euid.wrapping_add(1),
            ..ids
        };
        let e = format!(
            "{:#}",
            check_data_dir(d.path(), false, stranger).unwrap_err()
        );
        assert!(e.contains("owned by uid"), "{e}");
        // Absent: check-config reports it, run creates it 0700.
        let fresh = d.path().join("a/b");
        assert_eq!(
            check_data_dir(&fresh, false, ids).unwrap(),
            DataDir::WillCreate
        );
        assert!(!fresh.exists());
        assert_eq!(check_data_dir(&fresh, true, ids).unwrap(), DataDir::Ok);
        assert_eq!(std::fs::metadata(&fresh).unwrap().mode() & 0o777, 0o700);
        // A file is not a data_dir.
        let f = d.path().join("file");
        std::fs::write(&f, "").unwrap();
        assert!(check_data_dir(&f, true, ids).is_err());
    }

    /// A fake exec-path under `dir`: `core/` (0755) holding
    /// `git-remote-https` (0755).
    fn fake_core(dir: &Path) -> std::path::PathBuf {
        let core = dir.join("core");
        std::fs::create_dir_all(&core).unwrap();
        chmod(&core, 0o755);
        for name in ["git-remote-https", "git"] {
            let h = core.join(name);
            std::fs::write(&h, "#!/bin/sh\nexit 1\n").unwrap();
            chmod(&h, 0o755);
        }
        core
    }

    /// A fake git (a shell script, mode 0755) that prints `version` for
    /// `--version` and `exec_path` for `--exec-path` (the last argument
    /// decides: the hardened `-c` options come first).
    fn fake_git_at(dir: &Path, version: &str, exec_path: &str) -> std::path::PathBuf {
        let p = dir.join("git");
        std::fs::write(
            &p,
            format!(
                "#!/bin/sh\nfor a; do last=$a; done\ncase \"$last\" in\n  --exec-path) echo '{exec_path}' ;;\n  *) echo 'git version {version}' ;;\nesac\n"
            ),
        )
        .unwrap();
        chmod(&p, 0o755);
        p
    }

    fn fake_git(dir: &Path, version: &str) -> std::path::PathBuf {
        let core = fake_core(dir);
        fake_git_at(dir, version, &core.display().to_string())
    }

    #[test]
    fn git_binary_rules() {
        let ids = Ids::current();
        // Not the system temp directory: Linux `/tmp` (1777) is refused
        // above the exec-path (R160 re-read ruling 2).
        let d = trusted_tempdir();
        assert_eq!(
            check_git(&fake_git(d.path(), "2.47.3"), ids).unwrap(),
            (2, 47)
        );
        assert_eq!(
            check_git(&fake_git(d.path(), "2.46.0"), ids).unwrap(),
            (2, 46)
        );
        // R88: 2.45 is refused everywhere (no Bloom v2, no `git refs migrate`).
        let e = format!(
            "{:#}",
            check_git(&fake_git(d.path(), "2.45.2 (Apple Git-160)"), ids).unwrap_err()
        );
        assert!(e.contains("2.45") && e.contains("2.46 or newer"), "{e}");
        let old = fake_git(d.path(), "2.39.5 (Apple Git-154)");
        let e = format!("{:#}", check_git(&old, ids).unwrap_err());
        assert!(e.contains("2.39") && e.contains("2.46 or newer"), "{e}");
        // Relative: a PATH lookup.
        let e = format!("{:#}", check_git(Path::new("git"), ids).unwrap_err());
        assert!(e.contains("LANTERNFISH_GIT"), "{e}");
        // Group- or other-writable.
        let g = fake_git(d.path(), "2.47.3");
        for m in [0o775, 0o757] {
            chmod(&g, m);
            assert!(check_git(&g, ids).is_err(), "{m:o}");
        }
        chmod(&g, 0o755);
        // Owned by someone else.
        let stranger = Ids {
            euid: ids.euid.wrapping_add(1),
            ..ids
        };
        let e = format!("{:#}", check_git(&g, stranger).unwrap_err());
        assert!(e.contains("owned by uid"), "{e}");
        // Garbage output and a failing binary.
        let bad = d.path().join("bad");
        std::fs::write(&bad, "#!/bin/sh\necho hello\n").unwrap();
        chmod(&bad, 0o755);
        assert!(check_git(&bad, ids).is_err());
        std::fs::write(&bad, "#!/bin/sh\nexit 3\n").unwrap();
        assert!(check_git(&bad, ids).is_err());
        // R88: what `--exec-path` says is checked too.
        let core = d.path().join("core");
        chmod(&core, 0o775);
        let e = format!("{:#}", check_git(&g, ids).unwrap_err());
        assert!(e.contains("exec-path") && e.contains("writable"), "{e}");
        chmod(&core, 0o755);
        let rel = fake_git_at(d.path(), "2.47.3", "libexec/git-core");
        let e = format!("{:#}", check_git(&rel, ids).unwrap_err());
        assert!(e.contains("exec-path") && e.contains("absolute"), "{e}");
        let empty = fake_git_at(d.path(), "2.47.3", "");
        assert!(check_git(&empty, ids).is_err());
        // R88 L3: two lines are not an exec-path.
        let two = fake_git_at(
            d.path(),
            "2.47.3",
            &format!("{}\n{}", core.display(), core.display()),
        );
        let e = format!("{:#}", check_git(&two, ids).unwrap_err());
        assert!(e.contains("--exec-path"), "{e}");
        let gone = fake_git_at(
            d.path(),
            "2.47.3",
            &d.path().join("nope").display().to_string(),
        );
        let e = format!("{:#}", check_git(&gone, ids).unwrap_err());
        assert!(e.contains("exec-path"), "{e}");
        // The real git of this box passes (it is the one the tests use).
        let real = lanternfish_core::git::git_binary();
        if real.is_absolute() {
            assert!(check_git(&real, ids).unwrap() >= MIN_GIT);
        }
    }

    /// A temporary directory whose ancestors pass [`dir_problem`]: beside
    /// this test binary (the target directory), not the system temp
    /// directory (Linux `/tmp` is 1777).
    fn trusted_tempdir() -> tempfile::TempDir {
        let exe = std::env::current_exe().unwrap();
        tempfile::tempdir_in(exe.parent().unwrap()).unwrap()
    }

    /// R160 review M1: the directory rule on synthesized owners and modes.
    #[test]
    fn dir_rule() {
        let ids = Ids::current();
        let me = ids.euid;
        let other = me.wrapping_add(1).max(1);
        for (uid, gid, mode, ok) in [
            (0, 0, 0o755, true),
            (me, 20, 0o755, true),
            (me, 20, 0o700, true),
            (0, 0, 0o775, true),       // group root
            (0, 0, 0o1777, false),     // /tmp: the sticky bit does not help
            (0, 0, 0o757, false),      // other-writable
            (me, 20, 0o775, false),    // group staff
            (me, 1000, 0o2775, false), // root:staff 2775 style, setgid
            (other, 0, 0o755, false),  // a stranger's
        ] {
            assert_eq!(
                dir_problem(uid, gid, mode, ids).is_none(),
                ok,
                "uid {uid} gid {gid} mode {mode:o}"
            );
        }
        // /opt/homebrew/bin: the daemon's (or the admin user's), 775 admin.
        assert_eq!(
            dir_problem(me, 80, 0o40775, ids).is_none(),
            cfg!(target_os = "macos")
        );
    }

    /// R160 review M1: [`resolve_git_path`] returns the canonical file and
    /// refuses a directory it passes through that others can write,
    /// including one a link points into.
    #[test]
    fn git_path_resolution_checks_each_directory() {
        use std::os::unix::fs::symlink;
        let ids = Ids::current();
        let d = trusted_tempdir();
        let real = d.path().join("real");
        std::fs::create_dir(&real).unwrap();
        let g = fake_git(&real, "2.47.3");
        // Links: a relative one through `..`, a link to a directory, a
        // chain.
        let links = d.path().join("links");
        std::fs::create_dir(&links).unwrap();
        symlink("../real/git", links.join("rel")).unwrap();
        symlink(&real, links.join("dir")).unwrap();
        symlink(links.join("rel"), links.join("chain")).unwrap();
        let canon = std::fs::canonicalize(&g).unwrap();
        for p in [
            g.clone(),
            links.join("rel"),
            links.join("dir/git"),
            links.join("chain"),
            links.join("dir/../real/git"),
        ] {
            assert_eq!(resolve_git_path(&p, ids).unwrap(), canon, "{p:?}");
        }
        let err = |p: &Path| format!("{:#}", resolve_git_path(p, ids).unwrap_err());
        // The target's directory is 0777: refused through every name.
        chmod(&real, 0o777);
        for p in [g.clone(), links.join("rel"), links.join("chain")] {
            let e = err(&p);
            assert!(
                e.contains("other-writable")
                    && e.contains(&std::fs::canonicalize(&real).unwrap().display().to_string()),
                "{p:?}: {e}"
            );
        }
        chmod(&real, 0o755);
        // The links' directory is 0777: the link could be swapped.
        chmod(&links, 0o777);
        assert!(err(&links.join("rel")).contains("other-writable"));
        chmod(&links, 0o755);
        // A loop and a missing name.
        symlink("loop", links.join("loop")).unwrap();
        assert!(err(&links.join("loop")).contains("links"));
        assert!(resolve_git_path(&links.join("nope"), ids).is_err());
        assert!(resolve_git_path(Path::new("git"), ids).is_err());
        // Judged as a stranger, the daemon's own directories are refused.
        if ids.euid != 0 {
            let stranger = Ids {
                euid: ids.euid + 1,
                ..ids
            };
            assert!(
                format!("{:#}", resolve_git_path(&g, stranger).unwrap_err())
                    .contains("owned by uid")
            );
        }
    }

    /// R160 re-read ruling 1: the pin is the path as found (a `PATH`
    /// entry's `git`, which may be a link), not the file it resolves to, so
    /// a relink by a trusted principal (`brew upgrade`, then cleanup) keeps
    /// working. Every directory on the way is still walked, and a second
    /// check of the pinned link after a relink walks and checks again.
    #[test]
    fn pin_is_the_path_as_found() {
        use std::os::unix::fs::symlink;
        let ids = Ids::current();
        let d = trusted_tempdir();
        let mk = |name: &str, v: &str| {
            let dir = d.path().join(name);
            std::fs::create_dir_all(&dir).unwrap();
            fake_git(&dir, v)
        };
        let v1 = mk("cellar/2.47.3", "2.47.3");
        let v2 = mk("cellar/2.50.1", "2.50.1");
        let bin = d.path().join("bin");
        std::fs::create_dir(&bin).unwrap();
        symlink(&v1, bin.join("git")).unwrap();
        let absent = d.path().join("no-brew/git");
        let s = select_git(None, Some(bin.as_os_str()), &absent, |p| {
            check_git_candidate(p, ids)
        })
        .unwrap();
        assert_eq!(
            (s.path.clone(), s.version, s.source),
            (bin.join("git"), (2, 47), GitSource::Path)
        );
        assert_eq!(
            check_git_candidate(&bin.join("git"), ids).unwrap().0,
            bin.join("git")
        );
        // `brew upgrade` relinks; the old tree goes away (cleanup).
        std::fs::remove_file(bin.join("git")).unwrap();
        symlink(&v2, bin.join("git")).unwrap();
        std::fs::remove_dir_all(v1.parent().unwrap()).unwrap();
        assert_eq!(
            check_git_candidate(&bin.join("git"), ids).unwrap(),
            (bin.join("git"), (2, 50))
        );
        // The walk still runs on the new target's directories.
        chmod(v2.parent().unwrap(), 0o777);
        let e = format!(
            "{:#}",
            check_git_candidate(&bin.join("git"), ids)
                .unwrap_err()
                .into_error()
        );
        assert!(e.contains("other-writable"), "{e}");
        chmod(v2.parent().unwrap(), 0o755);
    }

    /// R160 re-read ruling 2: the directories above `git --exec-path`, and
    /// those a helper link passes through, get the same rule as git's own
    /// (a helper there runs as the daemon on every fetch).
    #[test]
    fn git_exec_path_ancestors_are_checked() {
        use std::os::unix::fs::symlink;
        let ids = Ids::current();
        let d = trusted_tempdir();
        // The exec-path's parent is 0777; the exec-path and helpers 0755.
        let open = d.path().join("open");
        std::fs::create_dir(&open).unwrap();
        let core = fake_core(&open);
        chmod(&open, 0o777);
        let gdir = d.path().join("g1");
        std::fs::create_dir(&gdir).unwrap();
        let g = fake_git_at(&gdir, "2.47.3", &core.display().to_string());
        let e = format!(
            "{:#}",
            check_git_candidate(&g, ids).unwrap_err().into_error()
        );
        assert!(
            e.contains("exec-path") && e.contains("other-writable"),
            "{e}"
        );
        chmod(&open, 0o755);
        check_git_candidate(&g, ids).unwrap();
        // A sound exec-path whose git-remote-https links into a 0777
        // directory.
        let open2 = d.path().join("open2");
        std::fs::create_dir(&open2).unwrap();
        let h = open2.join("git-remote-http");
        std::fs::write(&h, "#!/bin/sh\nexit 1\n").unwrap();
        chmod(&h, 0o755);
        chmod(&open2, 0o777);
        std::fs::remove_file(core.join("git-remote-https")).unwrap();
        symlink(&h, core.join("git-remote-https")).unwrap();
        let e = format!(
            "{:#}",
            check_git_candidate(&g, ids).unwrap_err().into_error()
        );
        assert!(
            e.contains("git-remote-https") && e.contains("other-writable"),
            "{e}"
        );
        chmod(&open2, 0o755);
        check_git_candidate(&g, ids).unwrap();
    }

    /// R160: [`select_git`]'s order, with the real checks on fake gits
    /// and an injected Homebrew path: `LANTERNFISH_GIT` decides alone; else
    /// the first git on `PATH` (relative and empty entries skipped); an old
    /// `PATH` git gives way to a qualifying Homebrew git, a writable or
    /// foreign-owned one does not; no `PATH` git falls back to Homebrew.
    #[test]
    fn git_selection_order() {
        use std::ffi::OsStr;
        let ids = Ids::current();
        let d = trusted_tempdir();
        let mk = |name: &str, v: &str| {
            let dir = d.path().join(name);
            std::fs::create_dir_all(&dir).unwrap();
            fake_git(&dir, v);
            dir
        };
        let good = mk("good", "2.47.3");
        let old = mk("old", "2.39.5 (Apple Git-154)");
        let brew = mk("brew", "2.50.1");
        let brew_git = brew.join("git");
        let absent = d.path().join("no-brew/git");
        let check = |p: &Path| check_git_candidate(p, ids);
        // Selection pins the path as found (R160 re-read ruling 1).
        let path = |dirs: &[&Path]| std::env::join_paths(dirs).unwrap();
        let sel =
            |env: Option<&OsStr>, p: &OsStr, brew: &Path| select_git(env, Some(p), brew, check);
        let err = |r: Result<SelectedGit>| format!("{:#}", r.unwrap_err());

        // PATH git accepted, relative and empty entries skipped (the
        // working directory of this test is the crate, with no git; the
        // entries would name the good git if they were resolved).
        let rel = good.strip_prefix(d.path()).unwrap();
        let p = std::env::join_paths([Path::new(""), rel, &good, &old]).unwrap();
        let s = sel(None, &p, &brew_git).unwrap();
        assert_eq!(
            (s.path, s.version, s.source),
            (good.join("git"), (2, 47), GitSource::Path)
        );
        let p = std::env::join_paths([Path::new(""), Path::new("."), rel]).unwrap();
        let s = sel(None, &p, &brew_git).unwrap();
        assert_eq!(s.source, GitSource::Homebrew, "relative entries were used");

        // LANTERNFISH_GIT alone decides: accepted, or an error even with a
        // good PATH git and Homebrew git.
        let s = sel(
            Some(good.join("git").as_os_str()),
            &path(&[&brew]),
            &brew_git,
        )
        .unwrap();
        assert_eq!((s.path, s.source), (good.join("git"), GitSource::Env));
        let e = err(sel(
            Some(old.join("git").as_os_str()),
            &path(&[&good]),
            &brew_git,
        ));
        assert!(
            e.contains("LANTERNFISH_GIT") && e.contains("2.46 or newer"),
            "{e}"
        );
        let e = err(sel(Some(OsStr::new("git")), &path(&[&good]), &brew_git));
        assert!(
            e.contains("LANTERNFISH_GIT") && e.contains("absolute"),
            "{e}"
        );
        let e = err(sel(Some(OsStr::new("")), &path(&[&good]), &brew_git));
        assert!(e.contains("LANTERNFISH_GIT"), "{e}");

        // An old PATH git with a qualifying Homebrew git: Homebrew.
        let s = sel(None, &path(&[&old, &good]), &brew_git).unwrap();
        assert_eq!(
            (s.path, s.version, s.source),
            (brew_git.clone(), (2, 50), GitSource::Homebrew)
        );
        // ... with no Homebrew git: refused, naming both and the fix.
        let e = err(sel(None, &path(&[&old, &good]), &absent));
        for want in [
            old.join("git").display().to_string(),
            absent.display().to_string(),
            "2.39".into(),
            "2.46 or newer".into(),
            "LANTERNFISH_GIT".into(),
        ] {
            assert!(e.contains(&want), "{want:?} not in {e}");
        }
        // ... with an old Homebrew git: refused, naming both.
        let e = err(sel(None, &path(&[&old]), &old.join("git")));
        assert!(
            e.contains("2.46 or newer") && e.contains("LANTERNFISH_GIT"),
            "{e}"
        );
        let brew_old = mk("brew-old", "2.45.2");
        let e = err(sel(None, &path(&[&old]), &brew_old.join("git")));
        assert!(
            e.contains(&old.join("git").display().to_string())
                && e.contains(&brew_old.join("git").display().to_string())
                && e.contains("2.45"),
            "{e}"
        );

        // A writable PATH git is refused, not passed over for Homebrew or
        // a later PATH git.
        let bad = mk("bad", "2.47.3");
        for m in [0o775, 0o757] {
            chmod(&bad.join("git"), m);
            let e = err(sel(None, &path(&[&bad, &good]), &brew_git));
            assert!(
                e.contains("writable") && e.contains(&bad.join("git").display().to_string()),
                "{e}"
            );
            assert!(e.contains("LANTERNFISH_GIT"), "{e}");
        }
        // A foreign-owned PATH git (judged as another uid) likewise.
        let stranger = Ids {
            euid: ids.euid + 1,
            egid: ids.egid,
        };
        if ids.euid != 0 {
            let r = select_git(None, Some(&path(&[&good])), &brew_git, |p| {
                check_git_candidate(p, stranger)
            });
            let e = err(r);
            assert!(e.contains("owned by uid"), "{e}");
        }

        // No git on PATH: Homebrew, or a "no git found" error.
        let empty = mk("empty", "2.47.3");
        std::fs::remove_file(empty.join("git")).unwrap();
        let s = sel(None, &path(&[&empty]), &brew_git).unwrap();
        assert_eq!((s.path, s.source), (brew_git.clone(), GitSource::Homebrew));
        let s = select_git(None, None, &brew_git, check).unwrap();
        assert_eq!(s.source, GitSource::Homebrew);
        let e = err(sel(None, &path(&[&empty]), &absent));
        assert!(
            e.contains("no git found") && e.contains("LANTERNFISH_GIT"),
            "{e}"
        );
        let e = err(sel(None, &path(&[&empty]), &old.join("git")));
        assert!(e.contains("2.46 or newer"), "{e}");

        // The describe line check-config prints.
        let s = sel(None, &path(&[&good]), &brew_git).unwrap();
        assert_eq!(
            s.describe(),
            format!(
                "path={} version=2.47 source=path",
                good.join("git").display()
            )
        );
    }

    /// R88: git's helpers (`git --exec-path`, `git-remote-https`) must be
    /// the daemon's or root's and writable by nobody else.
    #[test]
    fn git_helper_rules() {
        let ids = Ids::current();
        // Not the system temp directory: Linux `/tmp` (1777) is refused
        // above the exec-path (R160 re-read ruling 2).
        let d = trusted_tempdir();
        let core = fake_core(d.path());
        let https = core.join("git-remote-https");
        check_git_helpers(&core, ids).unwrap();
        let err = |p: &Path, ids: Ids| format!("{:#}", check_git_helpers(p, ids).unwrap_err());

        // The exec-path directory: owner and mode.
        for m in [0o775, 0o757, 0o777] {
            chmod(&core, m);
            let e = err(&core, ids);
            assert!(
                e.contains("exec-path") && e.contains("writable"),
                "{m:o}: {e}"
            );
        }
        chmod(&core, 0o755);
        let stranger = Ids {
            euid: ids.euid.wrapping_add(1),
            ..ids
        };
        let e = err(&core, stranger);
        assert!(e.contains("exec-path") && e.contains("owned by uid"), "{e}");
        // Not absolute, absent, not a directory.
        let e = err(Path::new("libexec/git-core"), ids);
        assert!(e.contains("absolute"), "{e}");
        assert!(check_git_helpers(&d.path().join("nope"), ids).is_err());
        let e = err(&https, ids);
        assert!(e.contains("not a directory"), "{e}");

        // git-remote-https: present, a regular file, owner and mode.
        for m in [0o775, 0o757] {
            chmod(&https, m);
            let e = err(&core, ids);
            assert!(
                e.contains("git-remote-https") && e.contains("writable"),
                "{m:o}: {e}"
            );
        }
        chmod(&https, 0o755);
        // Owned by someone else. For a stranger the directory check fires
        // first, so the helper's own owner rule is tested on its own.
        let e = format!(
            "{:#}",
            check_helper_file(&https, "git-remote-https", stranger).unwrap_err()
        );
        assert!(
            e.contains("git-remote-https") && e.contains("owned by uid"),
            "{e}"
        );
        std::fs::remove_file(&https).unwrap();
        let e = err(&core, ids);
        assert!(e.contains("git-remote-https"), "{e}");
        std::fs::create_dir(&https).unwrap();
        let e = err(&core, ids);
        assert!(
            e.contains("git-remote-https") && e.contains("regular file"),
            "{e}"
        );
        std::fs::remove_dir(&https).unwrap();

        // A link (Homebrew and Debian: git-remote-https -> git-remote-http)
        // is judged by its target.
        let http = core.join("git-remote-http");
        std::fs::write(&http, "#!/bin/sh\nexit 1\n").unwrap();
        chmod(&http, 0o755);
        std::os::unix::fs::symlink("git-remote-http", &https).unwrap();
        check_git_helpers(&core, ids).unwrap();
        chmod(&http, 0o777);
        let e = err(&core, ids);
        assert!(
            e.contains("git-remote-https") && e.contains("writable"),
            "{e}"
        );
        chmod(&http, 0o755);
        // A link out of the exec-path to a file others can write.
        let outside = d.path().join("evil");
        std::fs::write(&outside, "").unwrap();
        chmod(&outside, 0o777);
        std::fs::remove_file(&https).unwrap();
        std::os::unix::fs::symlink(&outside, &https).unwrap();
        assert!(check_git_helpers(&core, ids).is_err());
        // A dangling link.
        std::fs::remove_file(&https).unwrap();
        std::os::unix::fs::symlink("missing", &https).unwrap();
        let e = err(&core, ids);
        assert!(e.contains("git-remote-https"), "{e}");
        std::fs::remove_file(&https).unwrap();
        std::os::unix::fs::symlink("git-remote-http", &https).unwrap();
        check_git_helpers(&core, ids).unwrap();

        // R88 M1: `<exec-path>/git`, which git starts every helper through
        // (exec-path first on PATH): present, and the same rule.
        let inner = core.join("git");
        for m in [0o775, 0o757] {
            chmod(&inner, m);
            let e = err(&core, ids);
            assert!(
                e.contains("git helper git ") && e.contains("writable"),
                "{m:o}: {e}"
            );
        }
        chmod(&inner, 0o755);
        let e = format!(
            "{:#}",
            check_helper_file(&inner, "git", stranger).unwrap_err()
        );
        assert!(e.contains("owned by uid"), "{e}");
        std::fs::remove_file(&inner).unwrap();
        let e = err(&core, ids);
        assert!(
            e.contains("git helper git "),
            "missing <exec-path>/git: {e}"
        );
        // Homebrew: a link to the checked binary.
        let bin = d.path().join("bin-git");
        std::fs::write(&bin, "#!/bin/sh\n").unwrap();
        chmod(&bin, 0o755);
        std::os::unix::fs::symlink(&bin, &inner).unwrap();
        check_git_helpers(&core, ids).unwrap();

        // R88 L3: an exec-path that is a link is judged by its target.
        let good_link = d.path().join("core-link");
        std::os::unix::fs::symlink(&core, &good_link).unwrap();
        check_git_helpers(&good_link, ids).unwrap();
        chmod(&core, 0o777);
        let e = err(&good_link, ids);
        assert!(e.contains("exec-path") && e.contains("writable"), "{e}");
        chmod(&core, 0o755);

        // R88 L2: preflight pins the git it checked; a later different
        // pin is refused, the same one is accepted.
        let g = lanternfish_core::git::git_binary();
        lanternfish_core::git::pin_git_binary(&g).unwrap();
        assert_eq!(lanternfish_core::git::git_binary(), g);
        assert_eq!(
            lanternfish_core::git::pin_git_binary(Path::new("/nonexistent/other-git")),
            Err(g.clone())
        );
        assert_eq!(lanternfish_core::git::git_binary(), g);

        // The real git's helpers pass.
        let real = lanternfish_core::git::git_binary();
        if real.is_absolute() {
            let p = git_exec_path(&real).unwrap();
            check_git_helpers(&p, ids).unwrap();
        }
    }

    /// R88 N1: check-config's preflight (`check_environment`) and run's
    /// (`prepare_and_git_version`) pin the git they checked, so no later
    /// call re-resolves it. The pin is process-wide and other tests pin
    /// too, so each entry point runs in a fresh copy of this test binary:
    /// nothing is pinned before it, the checked git is pinned after.
    #[test]
    fn preflight_pins_the_checked_git() {
        const VAR: &str = "LANTERNFISH_PIN_TEST_ENTRY";
        let real = lanternfish_core::git::git_binary();
        if let Some(entry) = std::env::var_os(VAR) {
            assert_eq!(
                lanternfish_core::git::pinned_git_binary(),
                None,
                "pinned before preflight ran"
            );
            let d = tempfile::tempdir().unwrap();
            chmod(d.path(), 0o700);
            let data = d.path().join("data");
            std::fs::create_dir(&data).unwrap();
            chmod(&data, 0o700);
            let cfg = Config::parse(&format!(
                "data_dir = {:?}\n[serve]\nlisten = \"127.0.0.1:0\"\n[auth]\nmode = \"static\"\n",
                data.display().to_string()
            ))
            .unwrap();
            let sel = match entry.to_str() {
                Some("check-config") => check_environment(&cfg).unwrap().1,
                Some("run") => prepare_and_git_version(&cfg).unwrap(),
                other => panic!("unknown entry {other:?}"),
            };
            // R160: the selection may differ from the unpinned
            // `git_binary()` (a PATH git before Homebrew's); the pin is
            // the git preflight selected and checked.
            assert_ne!(sel.source, GitSource::Pinned);
            assert_eq!(
                lanternfish_core::git::pinned_git_binary(),
                Some(sel.path.clone()),
                "{entry:?} did not pin the git it checked"
            );
            assert_eq!(lanternfish_core::git::git_binary(), sel.path);
            return;
        }
        if !real.is_absolute() {
            eprintln!("no absolute git on this host ({}): skipped", real.display());
            return;
        }
        for entry in ["check-config", "run"] {
            let out = std::process::Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "preflight::tests::preflight_pins_the_checked_git",
                    "--nocapture",
                    "--test-threads=1",
                ])
                .env(VAR, entry)
                .output()
                .unwrap();
            assert!(
                out.status.success(),
                "{entry}: {}{}",
                String::from_utf8_lossy(&out.stdout),
                String::from_utf8_lossy(&out.stderr)
            );
            assert!(
                String::from_utf8_lossy(&out.stdout).contains("1 passed"),
                "{entry}: the child ran no test: {}",
                String::from_utf8_lossy(&out.stdout)
            );
        }
    }
}
