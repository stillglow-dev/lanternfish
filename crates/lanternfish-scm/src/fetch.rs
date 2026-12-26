//! The per-ref fetcher (design §6.4).
//!
//! [`HardenedFetcher`] keeps one bare mirror per repo under its root and
//! fetches **only** the refs a reconcile asks for, through the corpus
//! lane's hardened fetch path ([`lanternfish_corpus::mirror::fetch_refs`]):
//! explicit `+refs/x:refs/x` refspecs on stdin, never `--mirror`, never
//! wildcard refspecs, never `--prune`, plus the corpus pack-size watchdog.
//! Deletes are `update-ref -d` per ref, after a confirmed diff.
//!
//! Mirror layout: `<root>/<host>/<blake3(repo key)[..16]>.git`. The
//! directory name is derived from the key's hash, never from the
//! (untrusted) repo id or URL. A first clone is `git init --bare` into
//! `<dir>.staging`, a marker naming the repo key, then a rename, so a
//! mirror either exists with its marker or not at all.

use std::collections::{BTreeMap, BTreeSet};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::{Arc, Mutex, Weak};
use std::time::Duration;

use lanternfish_core::git::child::{self, ChildLimits};
use lanternfish_core::lease::{Lease, LeaseError};
use lanternfish_corpus::mirror::{
    Caps, FetchArea, GitEnd, GraphArea, MirrorOptions, RefFetchOutcome,
};
use serde::{Deserialize, Serialize};

use crate::error::HostError;
use crate::gitx::{GitCred, GitOptions, check_url};
use crate::model::{Oid, RefTip, RepoKey, valid_ref_name};

/// The marker written into every mirror this crate owns.
pub const MARKER: &str = "lanternfish-scm-mirror.json";

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct Marker {
    repo_key: String,
}

/// A mirror directory.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MirrorHandle {
    pub dir: PathBuf,
}

/// The exclusive hold on a mirror for one reconcile (design §6.5 step 1).
#[derive(Debug)]
pub struct MirrorLock {
    _lease: Option<Arc<Lease>>,
}

impl MirrorLock {
    /// A hold with no on-disk lease, for fetchers whose mirrors are not
    /// directories (in-memory test doubles).
    pub fn unleased() -> Self {
        Self { _lease: None }
    }
}

/// A ref as it is in the local mirror.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LocalTip {
    pub tip: RefTip,
    /// The fully peeled object is a commit (non-commit tags are dropped).
    pub is_commit: bool,
}

/// How a fetch ended.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FetchOutcome {
    Done,
    /// The mirror went over its byte cap during the transfer.
    OverCap(String),
}

/// Fetching refs into a bare mirror (design §1.2). A trait so tests can
/// inject faults and the corpus lane's mirror code can back it later.
pub trait RefFetcher: Send + Sync {
    fn ensure_mirror(&self, key: &RepoKey) -> Result<MirrorHandle, HostError>;
    fn lock(&self, m: &MirrorHandle) -> Result<MirrorLock, HostError>;
    fn local_tips(&self, m: &MirrorHandle) -> Result<BTreeMap<String, LocalTip>, HostError>;
    fn fetch_refs(
        &self,
        m: &MirrorHandle,
        url: &str,
        refs: &[String],
        cred: &GitCred,
        max_bytes: u64,
    ) -> Result<FetchOutcome, HostError>;
    /// [`RefFetcher::fetch_refs`] for a known repo, so per-repo fetch
    /// settings (`[[host]] fsck_skip`, TM-G8) can apply. The default
    /// ignores the repo (test doubles).
    fn fetch_refs_for(
        &self,
        m: &MirrorHandle,
        _repo: &crate::model::RepoMeta,
        url: &str,
        refs: &[String],
        cred: &GitCred,
        max_bytes: u64,
    ) -> Result<FetchOutcome, HostError> {
        self.fetch_refs(m, url, refs, cred, max_bytes)
    }
    fn delete_local_refs(&self, m: &MirrorHandle, refs: &[String]) -> Result<(), HostError>;
    /// Tip commit times (committer date of the fully peeled commit) of the
    /// named local refs, for the policy's `active_within` and `max_refs`.
    /// Refs whose time cannot be read are left out. The default knows no
    /// times (test doubles).
    fn tip_times(
        &self,
        _m: &MirrorHandle,
        _refs: &[String],
    ) -> Result<BTreeMap<String, crate::model::UnixMillis>, HostError> {
        Ok(BTreeMap::new())
    }
    /// Make the mirror store every ref name losslessly, whatever other
    /// names exist (R53): `Ok(true)` when it does, `Ok(false)` when it
    /// cannot. Called on every reconcile, never only when names collide,
    /// so neither the call nor its outcome depends on which refs exist
    /// (refs a reader cannot see included).
    fn ensure_lossless_refs(&self, m: &MirrorHandle) -> Result<bool, HostError>;
}

/// Fetcher configuration.
#[derive(Debug, Clone)]
pub struct FetcherConfig {
    pub root: PathBuf,
    pub git: GitOptions,
    /// Write optional v2 changed-path Bloom filters after each fetch. Off by
    /// default: enable it only after checking Git is at least
    /// [`MIN_GIT_BLOOM_V2`] (the daemon does).
    pub commit_graph_v2: bool,
    /// Default mirror byte cap (the policy's `max_mirror_bytes` can lower it).
    pub max_mirror_bytes: u64,
    /// Lock files younger than this are treated as a live writer (an
    /// orphaned git from a killed run); older ones are removed.
    pub stale_lock_age: Duration,
    /// Watchdog poll interval.
    pub poll_interval: Duration,
    /// Fetch-time object checks (TM-G8): on by default.
    pub fsck: crate::fsck::FsckPolicy,
    /// R53: where a failed `git refs migrate` or re-create is reported
    /// (operator log only). `None`: not reported.
    pub on_ref_format_failure: Option<RefFormatLog>,
    /// Where a failed optional commit-graph write is reported (operator log
    /// only): called with the mirror directory (a hash path), the step
    /// (`"cleanup"`, `"write"` or `"cap"`) and the reason, scrubbed by
    /// [`scrub_git_stderr`]. `None`: not reported.
    pub on_commit_graph_failure: Option<RefFormatLog>,
    /// Where a long wait for the end of a killed fetch is reported (operator
    /// log only): called with the mirror directory (a hash path), the step
    /// (`"fetch"`) and a fixed text. `None`: not reported.
    pub on_slow_end: Option<RefFormatLog>,
}

/// R53: an operator-log sink for a mirror that could not be switched to
/// reftable: called with the mirror directory (a hash path, no repo or ref
/// name), the step (`"migrate"` or `"recreate"`) and the error, already
/// scrubbed by [`scrub_git_stderr`] (no ref names).
#[derive(Clone)]
pub struct RefFormatLog(pub Arc<RefFormatLogFn>);

/// The callback behind [`RefFormatLog`]: (mirror dir, step, scrubbed error).
pub type RefFormatLogFn = dyn Fn(&Path, &str, &str) + Send + Sync;

impl std::fmt::Debug for RefFormatLog {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("RefFormatLog")
    }
}

/// R53: git's stderr made fit for an operator log that must not name a
/// ref: every token that holds `refs/` or a quote is replaced by
/// `<redacted>` (git quotes ref and branch names it reports), at most 8
/// lines and 512 bytes.
pub fn scrub_git_stderr(s: &str) -> String {
    let mut out = String::new();
    for line in s.lines().filter(|l| !l.trim().is_empty()).take(8) {
        if !out.is_empty() {
            out.push_str(" | ");
        }
        let words: Vec<&str> = line
            .split_whitespace()
            .map(|w| {
                if w.contains("refs/") || w.contains('\'') || w.contains('"') || w.contains('`') {
                    "<redacted>"
                } else {
                    w
                }
            })
            .collect();
        out.push_str(&words.join(" "));
    }
    if out.len() > 512 {
        let mut end = 512;
        while !out.is_char_boundary(end) {
            end -= 1;
        }
        out.truncate(end);
    }
    out
}

/// Git 2.46 introduced version 2 changed-path Bloom filters.
pub const MIN_GIT_BLOOM_V2: (u32, u32) = (2, 46);

impl FetcherConfig {
    pub fn new(root: impl Into<PathBuf>, git: GitOptions) -> Self {
        Self {
            root: root.into(),
            git,
            commit_graph_v2: false,
            max_mirror_bytes: DEFAULT_MAX_MIRROR_BYTES,
            stale_lock_age: Duration::from_secs(120),
            poll_interval: Duration::from_millis(50),
            fsck: crate::fsck::FsckPolicy::default(),
            on_ref_format_failure: None,
            on_commit_graph_failure: None,
            on_slow_end: None,
        }
    }
}

/// R53: filesystem probe results, by probed directory, with the
/// directory's `(dev, ino)` when probed (a moved or re-created directory is
/// probed again) and whether names stay distinct there.
type Probes = Arc<Mutex<BTreeMap<PathBuf, ((u64, u64), bool)>>>;

/// R53: mirrors already found lossless (reftable, or files on a
/// filesystem that keeps names distinct), by directory, with the mirror
/// directory's `(dev, ino)` then: checked once, not on every reconcile, and
/// again when the directory is replaced or moved.
type Lossless = Arc<Mutex<BTreeMap<PathBuf, (u64, u64)>>>;

/// The leases [`RefFetcher::lock`] handed out and that are still held, by
/// mirror directory.
type Leases = Arc<Mutex<BTreeMap<PathBuf, Weak<Lease>>>>;

/// The mirror byte ceiling (50 GiB). No setting raises it: the policy's
/// `budget.max_mirror_bytes` can only lower it ([`mirror_cap`]).
pub const DEFAULT_MAX_MIRROR_BYTES: u64 = 50 << 30;

/// The bytes the over-cap check counts for the mirror at `dir`: every file
/// under its `objects/`, so the whole mirror, not one fetch (objects of
/// deleted refs included: nothing prunes a mirror).
pub fn mirror_object_bytes(dir: &Path) -> u64 {
    lanternfish_corpus::mirror::dir_size(&dir.join("objects"))
}

/// The part of [`mirror_object_bytes`] that is temporary object files left
/// by killed fetches (R75): not objects, and removed by the next fetch
/// before it counts (once stale; a fresh one holds the fetch back).
pub fn mirror_temp_bytes(dir: &Path) -> u64 {
    lanternfish_corpus::mirror::fetch_temp_bytes(dir)
}

/// The cap a fetch applies: the policy's `budget.max_mirror_bytes` (`None`:
/// the policy sets none), never above `ceiling` (the fetcher's
/// `max_mirror_bytes`). A mirror is over it when its
/// [`mirror_object_bytes`] are greater.
pub fn mirror_cap(policy_max: Option<u64>, ceiling: u64) -> u64 {
    policy_max.unwrap_or(u64::MAX).min(ceiling)
}

/// Commit-graph write commands completed and failed in this sync process.
#[derive(Debug, Default)]
pub struct CommitGraphWrites {
    completed: std::sync::atomic::AtomicU64,
    failed: std::sync::atomic::AtomicU64,
}

impl CommitGraphWrites {
    /// Totals since startup. A completed write may have had no new commits.
    pub fn counts(&self) -> (u64, u64) {
        use std::sync::atomic::Ordering::Relaxed;
        (self.completed.load(Relaxed), self.failed.load(Relaxed))
    }

    fn record(&self, success: bool) {
        let counter = if success {
            &self.completed
        } else {
            &self.failed
        };
        counter.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    }
}

/// [`HardenedFetcher::settle_cap`]'s answer.
enum CapCheck {
    Under,
    /// Over with the graph; under once it was deleted.
    GraphDropped,
    /// Over on objects alone.
    Over(FetchOutcome),
}

const GRAPH_OVER_CAP: &str = "the commit graph would put the mirror over its byte cap";

/// The default [`RefFetcher`].
#[derive(Debug, Clone)]
pub struct HardenedFetcher {
    pub cfg: FetcherConfig,
    /// Shared by this process's sync hosts for the operator health report.
    pub graph_writes: Arc<CommitGraphWrites>,
    /// R53: see [`Probes`].
    probes: Probes,
    /// R53: see [`Lossless`].
    lossless: Lossless,
    /// See [`Leases`].
    leases: Leases,
    /// Test seam: forced outcomes for the R53 paths.
    #[cfg(test)]
    pub(crate) faults: Faults,
}

/// Test seam for the R53 paths: what the probe says, and which conversion
/// steps fail (as git without `git refs migrate`, 2.45, or a failing one).
#[cfg(test)]
#[derive(Debug, Clone, Default)]
pub(crate) struct Faults {
    /// Overrides the probe, for a new mirror and an existing one
    /// (`Some(false)`: names fold, so the mirror is reftable, as on macOS;
    /// `Some(true)`: they do not, so it is and stays files).
    pub fold_names: Option<bool>,
    pub fail_migrate: bool,
    pub fail_recreate_init: bool,
    /// Removes each stale lock file just before `lock` removes it, as an
    /// orphaned git from a killed run does when it finishes and renames
    /// its lock into place.
    pub vanish_stale_locks: bool,
    /// Lock files (name in the mirror, text) that another process creates
    /// just after a fetch has looked which are there.
    pub locks_of_others: Vec<(String, String)>,
    /// Counts probes actually run (not served from the cache).
    pub probes_run: Arc<std::sync::atomic::AtomicUsize>,
}

/// The name prefix of the probe files [`names_are_distinct`] creates.
const PROBE_PREFIX: &str = ".lf-case-probe-";

/// R53: remove probe files a killed process left in `dir` (top level
/// only). Returns how many were removed.
pub fn remove_stale_probes(dir: &Path) -> std::io::Result<usize> {
    let mut n = 0;
    for e in std::fs::read_dir(dir)? {
        let e = e?;
        if e.file_name().to_string_lossy().starts_with(PROBE_PREFIX)
            && e.file_type().is_ok_and(|t| t.is_file())
        {
            match std::fs::remove_file(e.path()) {
                Ok(()) => n += 1,
                Err(x) if x.kind() == std::io::ErrorKind::NotFound => {}
                Err(x) => return Err(x),
            }
        }
    }
    Ok(n)
}

/// R53: whether names that differ only in ASCII case, or only in Unicode
/// normalization (NFC `\u{e9}` against NFD `e\u{301}`), are distinct files
/// in `dir`. Case-insensitive filesystems (macOS APFS and HFS+, Windows
/// NTFS, Linux `casefold` directories) fold the first; APFS also folds the
/// second when case-sensitive. Where they are not distinct, the files ref
/// backend stores two such ref names as one loose file: a fetch of both
/// fails, or stores one name's commit under the other. Creates and removes
/// two empty probe files in `dir`.
///
/// Fails closed: only "not found" counts as the other spelling being
/// absent. Any other error looking it up (permission, I/O, a stale handle)
/// is returned, never read as "distinct".
pub fn names_are_distinct(dir: &Path) -> std::io::Result<bool> {
    names_are_distinct_with(dir, &|p| std::fs::symlink_metadata(p).map(|_| ()))
}

/// [`names_are_distinct`] with the lookup of the other spelling given.
fn names_are_distinct_with(
    dir: &Path,
    lookup: &dyn Fn(&Path) -> std::io::Result<()>,
) -> std::io::Result<bool> {
    use std::time::{SystemTime, UNIX_EPOCH};
    let n = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    let stem = format!("{PROBE_PREFIX}{}-{n}", std::process::id());
    let pairs = [
        (
            format!("{stem}-a"),
            format!("{stem}-a").to_ascii_uppercase(),
        ),
        (format!("{stem}-\u{e9}"), format!("{stem}-e\u{301}")),
    ];
    let mut distinct = true;
    for (made, variant) in &pairs {
        let p = dir.join(made);
        std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&p)?;
        let seen = match lookup(&dir.join(variant)) {
            Ok(()) => Ok(true),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(false),
            Err(e) => Err(e),
        };
        // Remove the probe file before returning, whatever the lookup said.
        let removed = std::fs::remove_file(&p);
        if seen? {
            distinct = false;
        }
        removed?;
    }
    Ok(distinct)
}

/// A removal whose target is already gone succeeded: another process
/// removed it first. Any other error is kept.
fn remove_if_present(r: std::io::Result<()>) -> std::io::Result<()> {
    match r {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        r => r,
    }
}

fn dir_id(dir: &Path) -> std::io::Result<(u64, u64)> {
    use std::os::unix::fs::MetadataExt;
    let md = std::fs::metadata(dir)?;
    Ok((md.dev(), md.ino()))
}

/// Makes a git from 2.54 on write its process id to `<name>~pid.lock` right
/// after it has taken `<name>.lock`. It removes that file before it lets the
/// lock go. (No ref name has a `~`.) An older git ignores the setting.
const LOCKS_NAME_GIT: &str = "core.lockfilePid=true";

/// The names whose lock files a fetch of `refs` (valid names) may take in the
/// mirror at `dir`, less those that are locked already: each ref, `HEAD` when
/// it names one of them, and a reftable stack. Never `packed-refs` (only a
/// deletion locks it). A reftable's tables are not here: see [`table_locks`].
fn absent_locks(dir: &Path, refs: &[String]) -> Vec<String> {
    let head = std::fs::read_to_string(dir.join("HEAD")).unwrap_or_default();
    let head = head.trim_end().strip_prefix("ref: ").unwrap_or_default();
    let absent = |p: PathBuf| {
        p.symlink_metadata()
            .is_err_and(|e| e.kind() == std::io::ErrorKind::NotFound)
    };
    refs.iter()
        .map(String::as_str)
        .chain(refs.iter().any(|r| r == head).then_some("HEAD"))
        .chain(["reftable/tables.list"])
        .filter(|name| lock_and_pid(dir, name).into_iter().all(absent))
        .map(str::to_owned)
        .collect()
}

/// The tables of the reftable at `dir` that are locked, or have a pid file,
/// each as the name [`lock_and_pid`] takes. Git compacts the tables at the end
/// of a fetch and locks those it replaces, the one it has just added among
/// them: their names are not known before, only which were locked already.
/// Empty where the mirror has no reftable; `None` when it cannot be listed.
fn table_locks(dir: &Path) -> Option<BTreeSet<String>> {
    let entries = match std::fs::read_dir(dir.join("reftable")) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Some(BTreeSet::new()),
        entries => entries.ok()?,
    };
    let mut names = BTreeSet::new();
    for e in entries {
        let file = e.ok()?.file_name();
        // Git's own names are ASCII: another one is nothing to remove.
        let Some(file) = file.to_str() else { continue };
        let name = file
            .strip_suffix("~pid.lock")
            .or_else(|| file.strip_suffix(".lock"));
        if let Some(name) = name.filter(|n| n.ends_with(".ref")) {
            names.insert(format!("reftable/{name}"));
        }
    }
    Some(names)
}

/// The lock file of `name` and the one that says who took it.
fn lock_and_pid(dir: &Path, name: &str) -> [PathBuf; 2] {
    [".lock", "~pid.lock"].map(|end| dir.join(format!("{name}{end}")))
}

/// Remove the locks of `names` that the killed git `pid` left, with their pid
/// files: regular files only, reached from `dir` through no link. One that
/// cannot be removed stays, for the age rule.
///
/// Only a pid file with exactly `pid` in it shows that a lock is that git's.
/// How far git had come does not: it leaves out a ref that another process
/// has locked and goes on, 2.46 to 2.50 with a transaction for each ref, 2.52
/// and later within one transaction (only 2.51 gives up). Without the file (a
/// git before 2.54, a full disk) the lock stays and the next run waits until
/// it is stale.
///
/// So it does after a kill in one of three short moments, also with a new
/// git: the lock is made and its pid file is not yet; the pid file is made and
/// still empty; the pid file is removed and the lock not yet renamed. The
/// files then look the same as another process's lock, so nothing can be
/// decided here. On a busy machine this happens.
///
/// What stays open: a process in another pid namespace can have the same
/// number, if it too writes pid files and locked the same ref during this
/// fetch.
fn remove_locks(dir: &Path, names: &[String], pid: u32) {
    let real = |p: &Path| p.symlink_metadata().is_ok_and(|md| md.is_dir());
    let file = |p: &Path| p.symlink_metadata().is_ok_and(|md| md.is_file());
    for name in names {
        let [lock, by] = lock_and_pid(dir, name);
        let mut parents = lock.ancestors().skip(1).take_while(|p| p.starts_with(dir));
        if parents.all(real)
            && file(&lock)
            && file(&by)
            && std::fs::read_to_string(&by).is_ok_and(|s| s == format!("pid {pid}\n"))
        {
            let _ = std::fs::remove_file(&lock);
            let _ = std::fs::remove_file(&by);
        }
    }
}

/// Copy (hard link where possible) every file under `from` to `to`.
fn copy_tree(from: &Path, to: &Path) -> std::io::Result<()> {
    std::fs::create_dir_all(to)?;
    for e in std::fs::read_dir(from)? {
        let e = e?;
        let t = e.file_type()?;
        let dest = to.join(e.file_name());
        if t.is_dir() {
            copy_tree(&e.path(), &dest)?;
        } else if t.is_file() && std::fs::hard_link(e.path(), &dest).is_err() {
            std::fs::copy(e.path(), &dest)?;
        }
    }
    Ok(())
}

/// Exchange the directory entries `a` and `b` in one step where the OS
/// offers it (`renamex_np(RENAME_SWAP)` on macOS, `renameat2` with
/// `RENAME_EXCHANGE` on Linux). `Ok(false)`: not available here (a
/// filesystem that refuses it); the caller falls back to two renames.
#[cfg(any(target_os = "macos", target_os = "linux"))]
fn swap_dirs(a: &Path, b: &Path) -> std::io::Result<bool> {
    use std::os::unix::ffi::OsStrExt;
    let ca = std::ffi::CString::new(a.as_os_str().as_bytes())?;
    let cb = std::ffi::CString::new(b.as_os_str().as_bytes())?;
    #[cfg(target_os = "macos")]
    let ok = {
        #[allow(unsafe_code)]
        unsafe extern "C" {
            fn renamex_np(
                from: *const libc::c_char,
                to: *const libc::c_char,
                flags: libc::c_uint,
            ) -> libc::c_int;
        }
        const RENAME_SWAP: libc::c_uint = 0x0000_0002;
        // SAFETY: both arguments are valid NUL-terminated paths that
        // outlive the call; renamex_np reads them and nothing else.
        #[allow(unsafe_code)]
        let r = unsafe { renamex_np(ca.as_ptr(), cb.as_ptr(), RENAME_SWAP) };
        r == 0
    };
    #[cfg(target_os = "linux")]
    let ok = {
        const RENAME_EXCHANGE: libc::c_uint = 1 << 1;
        // SAFETY: renameat2(2) with AT_FDCWD and two valid NUL-terminated
        // paths that outlive the call; it reads them and nothing else.
        #[allow(unsafe_code)]
        let r = unsafe {
            libc::syscall(
                libc::SYS_renameat2,
                libc::AT_FDCWD,
                ca.as_ptr(),
                libc::AT_FDCWD,
                cb.as_ptr(),
                RENAME_EXCHANGE,
            )
        };
        r == 0
    };
    if ok {
        return Ok(true);
    }
    let e = std::io::Error::last_os_error();
    match e.raw_os_error() {
        Some(libc::EINVAL | libc::ENOSYS | libc::ENOTSUP) => Ok(false),
        _ => Err(e),
    }
}

/// [`swap_dirs`] where the OS has no exchange call: always the fallback.
#[cfg(not(any(target_os = "macos", target_os = "linux")))]
fn swap_dirs(_a: &Path, _b: &Path) -> std::io::Result<bool> {
    Ok(false)
}

/// The side directories of a mirror's re-create: `<dir>.recreate` (the
/// new mirror being built) and `<dir>.old` (the old one, during a swap by
/// two renames).
fn side_dirs(dir: &Path) -> (PathBuf, PathBuf) {
    let side = |tag: &str| {
        let mut n = dir.file_name().unwrap_or_default().to_os_string();
        n.push(format!(".{tag}"));
        dir.with_file_name(n)
    };
    (side("recreate"), side("old"))
}

/// R53: undo an interrupted re-create of the mirror at `dir` (a crash
/// between the two renames of the fallback swap). If `dir` is gone and
/// `<dir>.old` holds a marked mirror, it is moved back, so a crash never
/// turns into a fresh, empty mirror; a leftover `<dir>.old` beside a live
/// mirror is removed. A leftover `<dir>.recreate` is left to
/// `ensure_lossless_refs` and the re-create, which remove it under the
/// mirror lease (this runs without it, and a re-create in progress may own
/// that directory).
fn recover_recreate(dir: &Path) -> Result<(), HostError> {
    let (_, old) = side_dirs(dir);
    if !dir.exists() && old.join(MARKER).is_file() {
        match std::fs::rename(&old, dir) {
            // Another process restored it first.
            Err(e) if e.kind() == std::io::ErrorKind::NotFound && dir.exists() => {}
            r => r.map_err(|e| io("restoring the mirror", e))?,
        }
    }
    if dir.exists() && old.exists() {
        // Runs without the lease: another process may remove it first.
        remove_if_present(std::fs::remove_dir_all(&old))
            .map_err(|e| io("removing a stale side mirror", e))?;
    }
    Ok(())
}

/// Most bytes read from a listing of the mirror's own refs **[T]**: ten
/// million refs of a hundred bytes.
const MAX_REFS_BYTES: u64 = 1 << 30;

/// R77: a failed local git command (`update-ref`, `for-each-ref`, `init`,
/// `refs migrate`) as a fixed, classified detail: its stderr names refs
/// (`cannot lock ref '<name>'`) and never reaches the error.
fn git_local_failure(op: &str, status: std::process::ExitStatus, stderr: &[u8]) -> HostError {
    HostError::Transient {
        detail: crate::gitx::failure_detail(
            op,
            &crate::gitx::exit_text(status),
            crate::gitx::GitFailure::classify(&String::from_utf8_lossy(stderr)),
        ),
    }
}

/// R77: a failed `git fetch` ([`RefFetchOutcome::Failed`]) as a fixed
/// detail. The corpus reports either its own kill (`fetch killed: ...`,
/// our text, kept) or `(<exit status>) <git's whole stderr>`, which is
/// classified and dropped: it names refs (`couldn't find remote ref
/// refs/heads/<name>` when a ref goes between the advertisement and the
/// fetch) and carries the server's text.
fn fetch_failure(log: &str) -> HostError {
    if let Some(killed) = log.strip_prefix("fetch killed: ") {
        return HostError::Transient {
            detail: format!("git fetch killed: {killed}"),
        };
    }
    let (exit, stderr) = split_status(log);
    crate::gitx::git_failure("git fetch", &exit, stderr)
}

/// The corpus's `(<exit status>) <stderr>` split in two: the exit as fixed
/// text, and git's stderr alone. R77 review M1: git's first stderr line
/// shares the first line with the prefix, so classifying the whole log
/// kept a server's `remote:` first line (a sideband `... returned error:
/// 429` read as Throttled). The prefix goes before classifying, as in
/// `fsck::classify`.
fn split_status(log: &str) -> (String, &str) {
    let Some((status, rest)) = log
        .strip_prefix('(')
        .and_then(|l| l.split_once(") "))
        .filter(|(st, _)| st.starts_with("exit status: ") || st.starts_with("signal: "))
    else {
        // Not the corpus shape: no exit known, and nothing is classified
        // (the text may start with a server line).
        return ("exit ?".to_owned(), "");
    };
    let exit = match status.strip_prefix("exit status: ") {
        Some(c) if !c.is_empty() && c.bytes().all(|b| b.is_ascii_digit()) => format!("exit {c}"),
        Some(_) => "exit ?".to_owned(),
        None => "signal".to_owned(),
    };
    (exit, rest)
}

/// The I/O error kind under an `anyhow` chain, as fixed text (never the
/// chain's own messages, which may name paths or refspecs).
fn io_kind(e: &anyhow::Error) -> String {
    e.chain()
        .find_map(|c| c.downcast_ref::<std::io::Error>())
        .map_or_else(|| "internal error".to_owned(), |io| io.kind().to_string())
}

fn io(what: &str, e: impl std::fmt::Display) -> HostError {
    HostError::Transient {
        detail: format!("{what}: {e}"),
    }
}

/// The mirror directory for a key.
pub fn mirror_dir(root: &Path, key: &RepoKey) -> PathBuf {
    let h = blake3::hash(key.encode().as_bytes()).to_hex();
    root.join(key.host.as_str())
        .join(format!("{}.git", &h.as_str()[..16]))
}

/// The repo key named by the marker of the mirror at `dir`, if it has a
/// readable one (design `e2e.md` §4.2, E3: a served repo is bound to a key
/// only when its mirror's marker confirms it).
pub fn marker_repo_key(dir: &Path) -> Option<RepoKey> {
    match read_marker(dir) {
        Ok(Some(m)) => RepoKey::decode(&m.repo_key).ok(),
        _ => None,
    }
}

fn staging_of(dir: &Path) -> PathBuf {
    let mut s = dir.as_os_str().to_os_string();
    s.push(".staging");
    PathBuf::from(s)
}

fn read_marker(dir: &Path) -> Result<Option<Marker>, HostError> {
    match std::fs::read(dir.join(MARKER)) {
        Ok(b) => serde_json::from_slice(&b)
            .map(Some)
            .map_err(|e| io("mirror marker", e)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(io("mirror marker", e)),
    }
}

/// Lock files git may leave behind when killed.
fn lock_files(dir: &Path) -> Vec<PathBuf> {
    fn walk(d: &Path, out: &mut Vec<PathBuf>) {
        let Ok(rd) = std::fs::read_dir(d) else { return };
        for e in rd.flatten() {
            let p = e.path();
            match e.file_type() {
                Ok(t) if t.is_dir() => walk(&p, out),
                Ok(t) if t.is_file() && p.extension().is_some_and(|x| x == "lock") => out.push(p),
                _ => {}
            }
        }
    }
    let mut out = Vec::new();
    walk(&dir.join("refs"), &mut out);
    walk(&dir.join("reftable"), &mut out);
    if let Ok(rd) = std::fs::read_dir(dir) {
        for e in rd.flatten() {
            let p = e.path();
            if p.is_file() && p.extension().is_some_and(|x| x == "lock") {
                out.push(p);
            }
        }
    }
    out
}

impl HardenedFetcher {
    pub fn new(cfg: FetcherConfig) -> Self {
        Self {
            cfg,
            graph_writes: Arc::default(),
            probes: Arc::default(),
            lossless: Arc::default(),
            leases: Arc::default(),
            #[cfg(test)]
            faults: Faults::default(),
        }
    }

    /// [`names_are_distinct`] for `dir`, cached until the directory's
    /// `(dev, ino)` changes.
    fn distinct_names(&self, dir: &Path) -> Result<bool, HostError> {
        let id = dir_id(dir).map_err(|e| io("probing the mirror filesystem", e))?;
        let mut probes = self.probes.lock().unwrap_or_else(|e| e.into_inner());
        if let Some((at, v)) = probes.get(dir)
            && *at == id
        {
            return Ok(*v);
        }
        remove_stale_probes(dir).map_err(|e| io("probing the mirror filesystem", e))?;
        // An error is returned and not cached: the next reconcile probes
        // again.
        let v = names_are_distinct(dir).map_err(|e| io("probing the mirror filesystem", e))?;
        #[cfg(test)]
        let v = {
            self.faults
                .probes_run
                .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            self.faults.fold_names.unwrap_or(v)
        };
        probes.insert(dir.to_path_buf(), (id, v));
        Ok(v)
    }

    fn ref_format(&self, dir: &Path) -> Result<String, HostError> {
        let fmt = self.run(
            &MirrorHandle {
                dir: dir.to_path_buf(),
            },
            &["rev-parse", "--show-ref-format"],
            None,
        )?;
        Ok(String::from_utf8_lossy(&fmt).trim().to_string())
    }

    /// R53: re-create `m` as a reftable mirror holding `want` (its refs as
    /// read before any conversion attempt) and its objects, for git without
    /// `git refs migrate` (2.45) or a migration that failed. Built beside it
    /// (objects hard-linked, refs written with `update-ref`, no transport),
    /// checked against `want` (so a copy that lost refs, or came out empty,
    /// never passes), then swapped in: in one step where the OS can
    /// ([`swap_dirs`]), else by two renames (a crash between them leaves
    /// `<dir>.old`, which [`recover_recreate`] moves back). Called with the
    /// mirror lease held (the lease file is a sibling, so the swap keeps
    /// it). The new mirror uses git's default object format (SHA-1); a
    /// SHA-256 mirror fails the check and stays as it was.
    fn recreate_reftable(
        &self,
        m: &MirrorHandle,
        want: &BTreeMap<String, LocalTip>,
    ) -> Result<(), HostError> {
        let (fresh, old) = side_dirs(&m.dir);
        for d in [&fresh, &old] {
            if d.exists() {
                std::fs::remove_dir_all(d).map_err(|e| io("removing a stale side mirror", e))?;
            }
        }
        std::fs::create_dir_all(&fresh).map_err(|e| io("creating the side mirror", e))?;
        let built = self.build_reftable_copy(m, &fresh, want);
        if built.is_err() {
            let _ = std::fs::remove_dir_all(&fresh);
            return built;
        }
        let swapped = match swap_dirs(&fresh, &m.dir) {
            Ok(s) => s,
            Err(e) => {
                // Review 2 L1: an exchange the OS refused (EPERM, EXDEV, ..)
                // left both directories as they were; drop the copy.
                let _ = std::fs::remove_dir_all(&fresh);
                return Err(io("swapping the new mirror in", e));
            }
        };
        if swapped {
            // `fresh` now holds the old mirror.
            let _ = std::fs::remove_dir_all(&fresh);
            return Ok(());
        }
        std::fs::rename(&m.dir, &old).map_err(|e| io("moving the old mirror aside", e))?;
        std::fs::rename(&fresh, &m.dir).map_err(|e| io("renaming the new mirror", e))?;
        let _ = std::fs::remove_dir_all(&old);
        Ok(())
    }

    /// The new reftable mirror of [`HardenedFetcher::recreate_reftable`],
    /// built in `fresh` and checked.
    fn build_reftable_copy(
        &self,
        m: &MirrorHandle,
        fresh: &Path,
        want: &BTreeMap<String, LocalTip>,
    ) -> Result<(), HostError> {
        let mut init = self.cfg.git.git();
        init.args(["init", "-q", "--bare", "--ref-format=reftable"])
            .arg(fresh)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped());
        #[cfg(test)]
        if self.faults.fail_recreate_init {
            return Err(io("git init", "fatal: injected failure"));
        }
        let out = init.output().map_err(|e| io("spawn git init", e))?;
        if !out.status.success() {
            return Err(git_local_failure("git init", out.status, &out.stderr));
        }
        copy_tree(&m.dir.join("objects"), &fresh.join("objects"))
            .map_err(|e| io("copying mirror objects", e))?;
        // The mirror itself must still hold exactly `want` (the lease is
        // held, so nothing else wrote to it).
        if self.local_tips(m)? != *want {
            return Err(io("re-creating the mirror", "the refs changed"));
        }
        let fm = MirrorHandle {
            dir: fresh.to_path_buf(),
        };
        if !want.is_empty() {
            let mut body = String::new();
            for (name, t) in want {
                if !valid_ref_name(name) {
                    return Err(HostError::Protocol {
                        detail: "refusing to copy an invalid ref name".into(),
                    });
                }
                body.push_str(&format!("create {name} {}\n", t.tip.oid.as_str()));
            }
            self.run(&fm, &["update-ref", "--stdin"], Some(body.as_bytes()))?;
        }
        if self.ref_format(fresh)? != "reftable" || self.local_tips(&fm)? != *want {
            return Err(io("re-creating the mirror", "the copy does not match"));
        }
        std::fs::copy(m.dir.join(MARKER), fresh.join(MARKER))
            .map_err(|e| io("copying the marker", e))?;
        Ok(())
    }

    /// Report a failed conversion step to the operator log, scrubbed.
    fn report_format_failure(&self, m: &MirrorHandle, step: &str, e: &HostError) {
        if let Some(log) = &self.cfg.on_ref_format_failure {
            (log.0)(&m.dir, step, &scrub_git_stderr(&e.to_string()));
        }
    }

    /// A failed optional commit-graph write: counted, and one line to the
    /// operator log, scrubbed (MEDIUM 2).
    fn graph_failed(&self, m: &MirrorHandle, step: &str, reason: &str) {
        self.graph_writes.record(false);
        if let Some(log) = &self.cfg.on_commit_graph_failure {
            (log.0)(&m.dir, step, &scrub_git_stderr(reason));
        }
    }

    /// The mirror against its cap after a fetch. Graph files count toward
    /// it (R48), but only objects make a mirror over cap: when the graph
    /// alone puts it over, the graph is deleted (MEDIUM 1).
    fn settle_cap(&self, m: &MirrorHandle, caps: Caps) -> CapCheck {
        let over = |size: u64| {
            CapCheck::Over(FetchOutcome::OverCap(format!(
                "object bytes {size} over cap {} after fetch",
                caps.max_pack_bytes
            )))
        };
        let size = mirror_object_bytes(&m.dir);
        if size <= caps.max_pack_bytes {
            return CapCheck::Under;
        }
        if lanternfish_corpus::mirror::commit_graph_bytes(&m.dir) == 0
            || lanternfish_corpus::mirror::remove_commit_graph(&m.dir).is_err()
        {
            return over(size);
        }
        let size = mirror_object_bytes(&m.dir);
        if size > caps.max_pack_bytes {
            over(size)
        } else {
            CapCheck::GraphDropped
        }
    }

    /// Whether we hold the lease on the mirror at `dir`. The lease cannot
    /// be released while the returned value lives.
    fn held_lease(&self, dir: &Path) -> Option<Arc<Lease>> {
        let leases = self.leases.lock().unwrap_or_else(|e| e.into_inner());
        leases
            .get(dir)
            .and_then(Weak::upgrade)
            .filter(|l| l.in_place())
    }

    fn mirror_options(&self, repo_path: Option<&str>) -> MirrorOptions {
        let mut o = MirrorOptions::new(&self.cfg.git.scratch, &self.cfg.git.scratch);
        o.extra_config = self.cfg.git.extra_config.clone();
        // TM-G8: git checks every received object before a ref moves.
        o.extra_config.extend(self.cfg.fsck.config(repo_path));
        if !self.cfg.git.allow_git_protocol {
            // TM-G11: the same per-host protocol setting as every other
            // git call of this host (`GitOptions::common`).
            o.extra_config.push("protocol.git.allow=never".into());
        }
        if let Some(ca) = &self.cfg.git.ca_file {
            // The same CA bundle as every other git call of this host
            // (`GitOptions::ca_file`); the daemon refuses non-UTF-8 paths.
            o.extra_config
                .push(format!("http.sslCAInfo={}", ca.to_string_lossy()));
        }
        o.poll_interval = self.cfg.poll_interval;
        o.stall_timeout = Some(self.cfg.git.fetch_stall);
        o.deadline = Some(self.cfg.git.fetch_deadline);
        o
    }

    fn fetch_inner(
        &self,
        m: &MirrorHandle,
        repo_path: Option<&str>,
        url: &str,
        refs: &[String],
        cred: &GitCred,
        max_bytes: u64,
    ) -> Result<FetchOutcome, HostError> {
        check_url(url, &self.cfg.git)?;
        if refs.is_empty() {
            return Ok(FetchOutcome::Done);
        }
        let mut specs = Vec::with_capacity(refs.len());
        for r in refs {
            // Process rule: heads and tags only, whatever the caller says.
            if !(valid_ref_name(r) && (r.starts_with("refs/heads/") || r.starts_with("refs/tags/")))
            {
                // R77: the name is never echoed.
                return Err(HostError::Protocol {
                    detail:
                        "refusing to fetch a ref outside heads and tags or with an invalid name"
                            .into(),
                });
            }
            specs.push(format!("+{r}:{r}"));
        }
        // R75: before any byte is counted (the watchdog's included), what a
        // killed fetch left under objects/. A fresh one is a live writer, as
        // a fresh lock is in `lock`: never removed, never counted.
        let temp_clean = match lanternfish_corpus::mirror::clean_fetch_temp_files(
            &m.dir,
            self.cfg.stale_lock_age,
        ) {
            Ok(FetchArea::Ready) => true,
            Ok(FetchArea::Busy) => {
                return Err(HostError::Transient {
                    detail: "mirror has a fresh temporary object file".into(),
                });
            }
            // They cannot be listed or removed (I/O): left as they are,
            // and counted as before R75.
            Err(_) => false,
        };
        let log = self
            .cfg
            .git
            .scratch_file("fetch-log")
            .map_err(|e| io("scratch", e))?;
        let caps = Caps {
            max_pack_bytes: mirror_cap(Some(max_bytes), self.cfg.max_mirror_bytes),
            max_blobs: u64::MAX,
        };
        let started = std::time::Instant::now();
        let options = self.mirror_options(repo_path);
        // Before any byte is counted: what a killed graph write left (HIGH 1).
        let graph_ready =
            match lanternfish_corpus::mirror::clean_commit_graph(&m.dir, self.cfg.stale_lock_age) {
                Ok(GraphArea::Ready) => Ok(()),
                Ok(GraphArea::Busy) => Err("a recent commit-graph lock is held".to_owned()),
                Err(e) => Err(format!("{e:#}")),
            };
        // The ref fetch's watchdog counts objects only: an existing graph
        // never kills a transfer (it is dropped after, if need be).
        let fetch_caps = Caps {
            max_pack_bytes: caps
                .max_pack_bytes
                .saturating_add(lanternfish_corpus::mirror::commit_graph_bytes(&m.dir)),
            ..caps
        };
        let mut fetch_options = options.clone();
        fetch_options.extra_config.insert(0, LOCKS_NAME_GIT.into());
        let locks = absent_locks(&m.dir, refs);
        let tables_before = table_locks(&m.dir);
        #[cfg(test)]
        for (name, text) in &self.faults.locks_of_others {
            std::fs::create_dir_all(m.dir.join(name).parent().unwrap()).unwrap();
            std::fs::write(m.dir.join(name), text).unwrap();
        }
        let res = lanternfish_corpus::mirror::fetch_refs(
            &m.dir,
            url,
            &specs,
            fetch_caps,
            &fetch_options,
            &cred.env(url),
            &log,
        );
        let _ = std::fs::remove_file(&log);
        // `Exited` and `Killed`: nothing of this fetch writes any more. An
        // `Err` may leave it running (a failed `try_wait`).
        let (res, end) = match res {
            Ok((outcome, ended)) => {
                if let (Some(text), Some(log)) = (ended.slow(), &self.cfg.on_slow_end) {
                    (log.0)(&m.dir, "fetch", &text);
                }
                // A fetch we killed at its refs left its ref locks, and one
                // killed after them those of the tables it compacted: removed
                // at once, while the lease is held, or the next run would
                // take them for a live writer's. A git that exits by itself
                // removes its own.
                if ended.how == GitEnd::Killed
                    && let Some(_lease) = self.held_lease(&m.dir)
                {
                    remove_locks(&m.dir, &locks, ended.pid);
                    if let (Some(before), Some(now)) = (tables_before, table_locks(&m.dir)) {
                        let new: Vec<_> = now.difference(&before).cloned().collect();
                        remove_locks(&m.dir, &new, ended.pid);
                    }
                }
                (Ok(outcome), ended.how)
            }
            Err(e) => (Err(e), GitEnd::NotEnded),
        };
        let unfinished = match res {
            // The watchdog polls, so a transfer that finishes between two
            // polls can end over the cap unseen: check once more.
            Ok(RefFetchOutcome::Done) => {
                let v2 = self.cfg.commit_graph_v2;
                match self.settle_cap(m, caps) {
                    CapCheck::Over(outcome) => return Ok(outcome),
                    CapCheck::GraphDropped => {
                        if v2 {
                            self.graph_failed(m, "cap", GRAPH_OVER_CAP);
                        }
                        return Ok(FetchOutcome::Done);
                    }
                    CapCheck::Under => {}
                }
                if !v2 {
                    return Ok(FetchOutcome::Done);
                }
                if let Err(reason) = graph_ready {
                    self.graph_failed(m, "cleanup", &reason);
                    return Ok(FetchOutcome::Done);
                }
                // The graph is an accelerator: no outcome of its write fails
                // the fetch. A failure is counted and logged for the operator.
                let left = self
                    .cfg
                    .git
                    .fetch_deadline
                    .saturating_sub(started.elapsed());
                let failure = match self.cfg.git.scratch_file("graph-log") {
                    Err(e) => Some(("write", format!("scratch: {e}"))),
                    Ok(glog) => {
                        let graph = lanternfish_corpus::mirror::write_commit_graph(
                            &m.dir,
                            caps,
                            &options,
                            left,
                            &glog,
                            &|| self.held_lease(&m.dir).is_some(),
                        );
                        let _ = std::fs::remove_file(&glog);
                        match graph {
                            Ok(RefFetchOutcome::Done) => None,
                            Ok(RefFetchOutcome::OverCap(reason)) => Some(("cap", reason)),
                            Ok(RefFetchOutcome::Failed(reason)) => Some(("write", reason)),
                            Err(e) => Some(("write", format!("{e:#}"))),
                        }
                    }
                };
                let cap = self.settle_cap(m, caps);
                let failure = match cap {
                    CapCheck::Under => failure,
                    _ => failure.or_else(|| Some(("cap", GRAPH_OVER_CAP.to_owned()))),
                };
                match failure {
                    None => self.graph_writes.record(true),
                    Some((step, reason)) => self.graph_failed(m, step, &reason),
                }
                return Ok(match cap {
                    CapCheck::Over(outcome) => outcome,
                    _ => FetchOutcome::Done,
                });
            }
            // An orphaned graph write (a crashed sync process, its lock
            // younger than stale_lock_age) can grow a temporary layer during
            // the transfer. When graph bytes are what put the mirror over,
            // the round is retried, never held as over cap.
            Ok(RefFetchOutcome::OverCap(_))
                if mirror_object_bytes(&m.dir)
                    .saturating_sub(lanternfish_corpus::mirror::commit_graph_bytes(&m.dir))
                    <= caps.max_pack_bytes =>
            {
                Err(HostError::Transient {
                    detail: "a commit-graph write in progress put the mirror over its cap".into(),
                })
            }
            Ok(RefFetchOutcome::OverCap(r)) => Ok(FetchOutcome::OverCap(r)),
            Ok(RefFetchOutcome::Failed(l)) => {
                if let Some(f) = crate::fsck::classify(&l) {
                    Err(HostError::ObjectCheck {
                        msg_id: f.msg_id,
                        object: f.object,
                    })
                } else {
                    Err(fetch_failure(&l))
                }
            }
            // R77: fixed text. The corpus error may quote a refspec, and
            // its I/O context names local paths.
            Err(e) => Err(HostError::Transient {
                detail: format!("git fetch could not run: {}", io_kind(&e)),
            }),
        };
        // R75: git was killed (deadline, stall, cap) or failed (a rejected
        // pack: git deletes nothing it wrote), and has been waited for. The
        // cleanup above found no temporary file, so every one now here is
        // this fetch's: removed at once, while the lease is held, so a retry
        // neither counts nor waits for them. Only after the outcome is
        // decided: the over-cap guard above counts this fetch's own pack.
        // Where something git started may still write (or after an `Err`),
        // or the lease is lost, the next fetch removes them once stale.
        if temp_clean
            && end != GitEnd::NotEnded
            && let Some(_lease) = self.held_lease(&m.dir)
        {
            let _ = lanternfish_corpus::mirror::clean_fetch_temp_files(&m.dir, Duration::ZERO);
        }
        unfinished
    }

    fn run(
        &self,
        m: &MirrorHandle,
        args: &[&str],
        stdin: Option<&[u8]>,
    ) -> Result<Vec<u8>, HostError> {
        let mut cmd = self.cfg.git.git_in(&m.dir);
        cmd.args(args);
        if matches!(args.first(), Some(&("for-each-ref" | "rev-parse"))) {
            // A read of the repository's own objects (a tag can be any
            // size) is bounded. The writes below are not: stopping a ref
            // update half way is worse than waiting for it.
            let out = child::output(&mut cmd, None, ChildLimits::INDEX, MAX_REFS_BYTES)
                .map_err(|e| io("git", e))?;
            if !out.status.success() {
                return Err(git_local_failure(
                    &format!("git {}", args[0]),
                    out.status,
                    &out.stderr,
                ));
            }
            return Ok(out.stdout);
        }
        cmd.stdin(if stdin.is_some() {
            Stdio::piped()
        } else {
            Stdio::null()
        })
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
        let mut child = cmd.spawn().map_err(|e| io("spawn git", e))?;
        if let Some(b) = stdin {
            let mut si = child.stdin.take().expect("piped");
            si.write_all(b).map_err(|e| io("git stdin", e))?;
        }
        let out = child.wait_with_output().map_err(|e| io("wait git", e))?;
        if !out.status.success() {
            return Err(git_local_failure(
                &format!("git {}", args.first().unwrap_or(&"")),
                out.status,
                &out.stderr,
            ));
        }
        Ok(out.stdout)
    }
}

impl RefFetcher for HardenedFetcher {
    fn ensure_mirror(&self, key: &RepoKey) -> Result<MirrorHandle, HostError> {
        let dir = mirror_dir(&self.cfg.root, key);
        recover_recreate(&dir)?;
        if let Some(m) = read_marker(&dir)? {
            if m.repo_key != key.encode() {
                return Err(HostError::Protocol {
                    detail: format!("mirror {} belongs to another repo", dir.display()),
                });
            }
            return Ok(MirrorHandle { dir });
        }
        if dir.exists() {
            // Never ours: we only rename a directory into place after its
            // marker is written.
            return Err(HostError::Protocol {
                detail: format!("{} exists without a mirror marker", dir.display()),
            });
        }
        let staging = staging_of(&dir);
        if staging.exists() {
            // Runs without the lease: another process may remove it first.
            remove_if_present(std::fs::remove_dir_all(&staging))
                .map_err(|e| io("removing stale staging", e))?;
        }
        std::fs::create_dir_all(&staging).map_err(|e| io("creating staging", e))?;
        // R53: where ref names that differ only in case (or normalization)
        // would share a file, the mirror uses reftable from the start (git
        // 2.45+). Probed in the new, empty directory, which has the
        // filesystem (and any `casefold` attribute) the mirror will have.
        let distinct = names_are_distinct(&staging).map_err(|e| io("probing staging", e))?;
        #[cfg(test)]
        let distinct = self.faults.fold_names.unwrap_or(distinct);
        let mut init = self.cfg.git.git();
        init.args(["init", "-q", "--bare"]);
        if !distinct {
            init.arg("--ref-format=reftable");
        }
        init.arg(&staging)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped());
        let out = init.output().map_err(|e| io("spawn git init", e))?;
        if !out.status.success() {
            return Err(git_local_failure("git init", out.status, &out.stderr));
        }
        let marker = serde_json::to_vec(&Marker {
            repo_key: key.encode(),
        })
        .map_err(|e| io("marker", e))?;
        let tmp = staging.join(format!("{MARKER}.tmp"));
        std::fs::write(&tmp, marker).map_err(|e| io("writing marker", e))?;
        std::fs::rename(&tmp, staging.join(MARKER)).map_err(|e| io("renaming marker", e))?;
        std::fs::rename(&staging, &dir).map_err(|e| io("renaming staging", e))?;
        Ok(MirrorHandle { dir })
    }

    fn lock(&self, m: &MirrorHandle) -> Result<MirrorLock, HostError> {
        let lease = Lease::exclusive(&m.dir, "lanternfish-scm reconcile").map_err(|e| match e {
            LeaseError::Held { .. } => HostError::Transient {
                detail: format!("mirror busy: {e}"),
            },
            other => io("mirror lease", other),
        })?;
        // We hold the only lease, so lock files left by git are stale,
        // unless an orphaned git from a killed run is still finishing.
        // Gate flake 2026-12-14: such an orphan finishing renames its lock
        // into place, so a lock file can go between the listing and the
        // remove. Gone is what removing it wants: not an error.
        for f in lock_files(&m.dir) {
            let age = match std::fs::metadata(&f) {
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
                md => md
                    .and_then(|md| md.modified())
                    .ok()
                    .and_then(|t| t.elapsed().ok())
                    .unwrap_or(Duration::MAX),
            };
            if age < self.cfg.stale_lock_age {
                // R77: no path: a loose ref's lock file is named after
                // the ref (`refs/heads/<name>.lock`).
                return Err(HostError::Transient {
                    detail: "mirror has a fresh lock file".into(),
                });
            }
            #[cfg(test)]
            if self.faults.vanish_stale_locks {
                std::fs::remove_file(&f).unwrap();
            }
            remove_if_present(std::fs::remove_file(&f))
                .map_err(|e| io("removing stale lock", e))?;
        }
        let lease = Arc::new(lease);
        let mut leases = self.leases.lock().unwrap_or_else(|e| e.into_inner());
        leases.retain(|_, l| l.strong_count() > 0);
        leases.insert(m.dir.clone(), Arc::downgrade(&lease));
        drop(leases);
        Ok(MirrorLock {
            _lease: Some(lease),
        })
    }

    fn local_tips(&self, m: &MirrorHandle) -> Result<BTreeMap<String, LocalTip>, HostError> {
        let out = self.run(
            m,
            &[
                "for-each-ref",
                "--format=%(refname)%00%(objectname)%00%(objecttype)%00%(*objectname)%00%(*objecttype)",
                "refs/heads/",
                "refs/tags/",
            ],
            None,
        )?;
        let text = String::from_utf8(out).map_err(|e| io("for-each-ref output", e))?;
        let mut tips = BTreeMap::new();
        for line in text.lines().filter(|l| !l.is_empty()) {
            let f: Vec<&str> = line.split('\0').collect();
            let [name, oid, ty, peeled, pty] = f[..] else {
                return Err(io("for-each-ref", "malformed line"));
            };
            if !valid_ref_name(name) {
                continue;
            }
            let oid = Oid::new(oid).map_err(|e| io("local oid", e))?;
            let (peeled, is_commit) = if ty == "tag" {
                let p = Oid::new(peeled).map_err(|e| io("local peeled oid", e))?;
                (Some(p), pty == "commit")
            } else {
                (None, ty == "commit")
            };
            tips.insert(
                name.to_string(),
                LocalTip {
                    tip: RefTip {
                        name: name.to_string(),
                        oid,
                        peeled,
                    },
                    is_commit,
                },
            );
        }
        Ok(tips)
    }

    fn fetch_refs(
        &self,
        m: &MirrorHandle,
        url: &str,
        refs: &[String],
        cred: &GitCred,
        max_bytes: u64,
    ) -> Result<FetchOutcome, HostError> {
        self.fetch_inner(m, None, url, refs, cred, max_bytes)
    }

    fn fetch_refs_for(
        &self,
        m: &MirrorHandle,
        repo: &crate::model::RepoMeta,
        url: &str,
        refs: &[String],
        cred: &GitCred,
        max_bytes: u64,
    ) -> Result<FetchOutcome, HostError> {
        let path = crate::policy::repo_path(repo);
        self.fetch_inner(m, Some(path), url, refs, cred, max_bytes)
    }

    fn tip_times(
        &self,
        m: &MirrorHandle,
        refs: &[String],
    ) -> Result<BTreeMap<String, crate::model::UnixMillis>, HostError> {
        if refs.is_empty() {
            return Ok(BTreeMap::new());
        }
        let want: std::collections::BTreeSet<&str> = refs.iter().map(String::as_str).collect();
        let out = self.run(
            m,
            &[
                "for-each-ref",
                "--format=%(refname)%00%(objecttype)%00%(committerdate:unix)%00%(*objecttype)%00%(*committerdate:unix)",
                "refs/heads/",
                "refs/tags/",
            ],
            None,
        )?;
        let text = String::from_utf8(out).map_err(|e| io("for-each-ref output", e))?;
        let mut times = BTreeMap::new();
        for line in text.lines().filter(|l| !l.is_empty()) {
            let f: Vec<&str> = line.split('\0').collect();
            let [name, ty, date, pty, pdate] = f[..] else {
                return Err(io("for-each-ref", "malformed line"));
            };
            if !want.contains(name) {
                continue;
            }
            let secs = match (ty, pty) {
                ("commit", _) => date,
                ("tag", "commit") => pdate,
                _ => continue,
            };
            if let Ok(s) = secs.parse::<i64>() {
                times.insert(
                    name.to_string(),
                    crate::model::UnixMillis(s.saturating_mul(1000)),
                );
            }
        }
        Ok(times)
    }

    fn delete_local_refs(&self, m: &MirrorHandle, refs: &[String]) -> Result<(), HostError> {
        if refs.is_empty() {
            return Ok(());
        }
        let mut body = String::new();
        for r in refs {
            if !valid_ref_name(r) {
                // R77: the name is never echoed.
                return Err(HostError::Protocol {
                    detail: "refusing to delete a ref with an invalid name".into(),
                });
            }
            body.push_str("delete ");
            body.push_str(r);
            body.push('\n');
        }
        self.run(m, &["update-ref", "--stdin"], Some(body.as_bytes()))?;
        Ok(())
    }

    fn ensure_lossless_refs(&self, m: &MirrorHandle) -> Result<bool, HostError> {
        // Checked once per mirror directory (LOW 3): a reftable mirror, or
        // a files mirror where names stay distinct, stays so until the
        // directory is replaced or moved.
        let id = dir_id(&m.dir).map_err(|e| io("reading the mirror", e))?;
        let cached = {
            let ok = self.lossless.lock().unwrap_or_else(|e| e.into_inner());
            ok.get(&m.dir) == Some(&id)
        };
        let lossless = cached || self.make_lossless(m)?;
        if lossless {
            if !cached {
                let id = dir_id(&m.dir).map_err(|e| io("reading the mirror", e))?;
                self.lossless
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .insert(m.dir.clone(), id);
            }
            // Review 2 L1: a `<dir>.recreate` a killed re-create left is
            // removed here, under the mirror lease (the reconcile holds it),
            // not only by the next re-create, which a lossless mirror never
            // runs.
            let (fresh, _) = side_dirs(&m.dir);
            if fresh.exists() {
                std::fs::remove_dir_all(&fresh)
                    .map_err(|e| io("removing a stale side mirror", e))?;
            }
        }
        Ok(lossless)
    }
}

impl HardenedFetcher {
    fn make_lossless(&self, m: &MirrorHandle) -> Result<bool, HostError> {
        if self.ref_format(&m.dir)? == "reftable" {
            return Ok(true);
        }
        // Loose refs live under `refs/`: probe there (the mirror itself if
        // it has none).
        let refs = m.dir.join("refs");
        let probe = if refs.is_dir() { refs } else { m.dir.clone() };
        if self.distinct_names(&probe)? {
            return Ok(true);
        }
        // Names fold here: reftable, unconditionally (not only once names
        // collide). `git refs migrate` needs 2.46; else, or if it fails,
        // re-create the mirror as reftable. Both are checked against the
        // refs read now, before either attempt.
        let want = self.local_tips(m)?;
        let migrated = self.migrate_to_reftable(m);
        match migrated {
            Ok(()) if self.ref_format(&m.dir)? == "reftable" && self.local_tips(m)? == want => {
                return Ok(true);
            }
            Ok(()) => self.report_format_failure(
                m,
                "migrate",
                &io("git refs migrate", "the migrated mirror does not match"),
            ),
            Err(e) => self.report_format_failure(m, "migrate", &e),
        }
        match self.recreate_reftable(m, &want) {
            Ok(()) if self.ref_format(&m.dir)? == "reftable" => Ok(true),
            Ok(()) => {
                self.report_format_failure(
                    m,
                    "recreate",
                    &io("re-creating the mirror", "the new mirror is not reftable"),
                );
                Ok(false)
            }
            Err(e) => {
                self.report_format_failure(m, "recreate", &e);
                Ok(false)
            }
        }
    }

    fn migrate_to_reftable(&self, m: &MirrorHandle) -> Result<(), HostError> {
        #[cfg(test)]
        if self.faults.fail_migrate {
            return Err(io(
                "git refs",
                "git: 'refs' is not a git command. See 'git --help'.",
            ));
        }
        self.run(m, &["refs", "migrate", "--ref-format=reftable"], None)
            .map(|_| ())
    }
}

/// Local mirror refs that would block fetching `names` (a directory/file
/// conflict: local `refs/heads/a` against incoming `refs/heads/a/b`, or the
/// reverse). They must go before the fetch or it fails as a whole.
pub fn df_conflicts<'a>(
    local: impl IntoIterator<Item = &'a String>,
    names: &[String],
) -> Vec<String> {
    let incoming: std::collections::BTreeSet<&str> = names.iter().map(String::as_str).collect();
    let mut out = Vec::new();
    for l in local {
        if incoming.contains(l.as_str()) {
            continue;
        }
        let conflict = names.iter().any(|n| {
            n.strip_prefix(l.as_str())
                .is_some_and(|r| r.starts_with('/'))
                || l.strip_prefix(n.as_str())
                    .is_some_and(|r| r.starts_with('/'))
        });
        if conflict {
            out.push(l.clone());
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{HostId, HostRepoId};
    use crate::testgit::{Remote, connected, opts};

    fn key(s: &str) -> RepoKey {
        RepoKey::new(HostId::new("plain").unwrap(), HostRepoId::new(s).unwrap())
    }

    /// TM-G11: the fetch path (the corpus mirror helper, which does not go
    /// through `GitOptions::common`) carries the host's protocol setting
    /// too, and a `git://` URL is refused before git runs.
    #[test]
    fn fetch_carries_the_git_protocol_setting() {
        let d = tempfile::tempdir().unwrap();
        let f = fetcher(d.path());
        assert!(
            f.mirror_options(None)
                .extra_config
                .iter()
                .any(|c| c == "protocol.git.allow=never")
        );
        let m = f.ensure_mirror(&key("g")).unwrap();
        let e = f
            .fetch_refs(
                &m,
                "git://127.0.0.1:9/x.git",
                &["refs/heads/main".to_string()],
                &GitCred::none(),
                u64::MAX,
            )
            .unwrap_err();
        assert!(
            matches!(&e, HostError::Protocol { detail } if detail.contains("git://")),
            "{e}"
        );
        let mut cfg = FetcherConfig::new(d.path().join("m2"), opts(&d.path().join("tmp")));
        cfg.git.allow_git_protocol = true;
        assert!(
            !HardenedFetcher::new(cfg)
                .mirror_options(None)
                .extra_config
                .iter()
                .any(|c| c.starts_with("protocol.git.allow"))
        );
    }

    /// Gate flake 2026-12-14: a stale lock file that goes between the
    /// listing and the remove (an orphaned git from a killed run finishing
    /// and renaming it into place) is already gone, not an error. Before
    /// the fix, `lock` failed with `Transient "removing stale lock: No such
    /// file or directory"`.
    #[test]
    fn lock_tolerates_a_stale_lock_that_vanishes() {
        let d = tempfile::tempdir().unwrap();
        let mut f = fetcher(d.path());
        let m = f.ensure_mirror(&key("v")).unwrap();
        let lock = if f.ref_format(&m.dir).unwrap() == "reftable" {
            m.dir.join("reftable/tables.list.lock")
        } else {
            m.dir.join("refs/heads/main.lock")
        };
        std::fs::write(&lock, "").unwrap();
        f.faults.vanish_stale_locks = true;
        let got = f.lock(&m);
        assert!(got.is_ok(), "{:?}", got.err());
        assert!(!lock.exists());
        drop(got);
        // Without the fault, a stale lock is still removed.
        f.faults.vanish_stale_locks = false;
        std::fs::write(&lock, "").unwrap();
        f.lock(&m).unwrap();
        assert!(!lock.exists());
    }

    fn fetcher(root: &Path) -> HardenedFetcher {
        let mut cfg = FetcherConfig::new(root.join("mirrors"), opts(&root.join("tmp")));
        cfg.stale_lock_age = Duration::ZERO;
        HardenedFetcher::new(cfg)
    }

    /// A `git://` server that accepts and never sends a pack cannot hold
    /// the fetch (and the reconcile's lease) forever: the stall watchdog
    /// kills it.
    #[test]
    fn stalled_fetch_is_killed() {
        let d = tempfile::tempdir().unwrap();
        let srv = crate::testgit::StalledServer::start();
        let mut cfg = FetcherConfig::new(d.path().join("mirrors"), opts(&d.path().join("tmp")));
        cfg.git.fetch_stall = Duration::from_secs(1);
        cfg.git.allow_git_protocol = true; // the stalled fixture speaks git://
        cfg.poll_interval = Duration::from_millis(20);
        let f = HardenedFetcher::new(cfg);
        let m = f.ensure_mirror(&key("stalled")).unwrap();
        let t = std::time::Instant::now();
        let e = f
            .fetch_refs(
                &m,
                &srv.url(),
                &["refs/heads/main".to_string()],
                &GitCred::none(),
                u64::MAX,
            )
            .unwrap_err();
        assert!(
            matches!(&e, HostError::Transient { detail } if detail.contains("no object data")),
            "{e}"
        );
        assert!(t.elapsed() < Duration::from_secs(15), "{:?}", t.elapsed());
    }

    #[test]
    fn mirror_path_is_hashed_and_marker_checked() {
        let d = tempfile::tempdir().unwrap();
        let f = fetcher(d.path());
        let k = key("../../etc/passwd");
        let m = f.ensure_mirror(&k).unwrap();
        assert!(m.dir.starts_with(d.path().join("mirrors").join("plain")));
        assert!(!m.dir.to_string_lossy().contains("passwd"));
        assert_eq!(f.ensure_mirror(&k).unwrap(), m);
        // A leftover staging dir is replaced; a foreign dir is refused.
        let k2 = key("two");
        let dir2 = mirror_dir(&f.cfg.root, &k2);
        std::fs::create_dir_all(staging_of(&dir2).join("junk")).unwrap();
        f.ensure_mirror(&k2).unwrap();
        assert!(!staging_of(&dir2).exists());
        let k3 = key("three");
        std::fs::create_dir_all(mirror_dir(&f.cfg.root, &k3)).unwrap();
        assert!(f.ensure_mirror(&k3).is_err());
    }

    #[test]
    fn fetches_only_named_refs_and_reads_back_peeled() {
        let d = tempfile::tempdir().unwrap();
        let r = Remote::init(&d.path().join("remote.git"));
        let main = r.advance("refs/heads/main");
        let other = r.advance("refs/heads/other");
        let tag = r.annotated_tag("refs/tags/v1", &main);
        let f = fetcher(d.path());
        let m = f.ensure_mirror(&key("a")).unwrap();
        let _l = f.lock(&m).unwrap();
        let refs = vec!["refs/heads/main".to_string(), "refs/tags/v1".to_string()];
        assert_eq!(
            f.fetch_refs(&m, &r.url(), &refs, &GitCred::none(), u64::MAX)
                .unwrap(),
            FetchOutcome::Done
        );
        let local = f.local_tips(&m).unwrap();
        assert_eq!(local.len(), 2, "{local:?}");
        assert_eq!(local["refs/heads/main"].tip.oid.as_str(), main);
        assert_eq!(local["refs/tags/v1"].tip.oid.as_str(), tag);
        assert_eq!(
            local["refs/tags/v1"].tip.peeled.as_ref().unwrap().as_str(),
            main
        );
        assert!(local["refs/tags/v1"].is_commit);
        assert!(connected(&m.dir, &main));
        assert!(!connected(&m.dir, &other));
        // Delete is per ref; deleting a missing ref is fine.
        f.delete_local_refs(&m, &["refs/heads/main".into(), "refs/heads/none".into()])
            .unwrap();
        assert_eq!(f.local_tips(&m).unwrap().len(), 1);
    }

    fn git_supports_bloom_v2() -> bool {
        let output = lanternfish_core::git::hardened_git()
            .arg("--version")
            .output()
            .unwrap();
        assert!(output.status.success());
        lanternfish_core::git::parse_git_version(std::str::from_utf8(&output.stdout).unwrap())
            .unwrap()
            >= MIN_GIT_BLOOM_V2
    }

    /// The commit-graph failure lines a fetcher sent to its operator log:
    /// (step, scrubbed reason).
    type GraphLog = Arc<Mutex<Vec<(String, String)>>>;

    /// A fetcher that writes graphs where this Git can (as the daemon
    /// enables them), with its graph failure log.
    fn graph_fetcher(root: &Path) -> (HardenedFetcher, GraphLog) {
        let mut f = fetcher(root);
        f.cfg.commit_graph_v2 = git_supports_bloom_v2();
        let logged = GraphLog::default();
        let sink = logged.clone();
        f.cfg.on_commit_graph_failure = Some(RefFormatLog(Arc::new(
            move |_: &Path, step: &str, e: &str| {
                sink.lock().unwrap().push((step.to_owned(), e.to_owned()));
            },
        )));
        (f, logged)
    }

    /// The steps of the logged failures, each checked to carry no quoted
    /// text (git quotes ref names and paths).
    fn logged_steps(logged: &GraphLog) -> Vec<String> {
        let l = logged.lock().unwrap();
        for (_, e) in l.iter() {
            assert!(!e.contains(['\'', '"', '`']), "{l:?}");
            assert!(!e.contains("refs/"), "{l:?}");
        }
        l.iter().map(|(s, _)| s.clone()).collect()
    }

    // Inspect the active split layers, including the Bloom filter version in
    // each Git BDAT chunk. A successful write command alone cannot prove it.
    fn assert_v2_layers(m: &MirrorHandle) {
        let dir = m.dir.join("objects/info/commit-graphs");
        let chain = std::fs::read_to_string(dir.join("commit-graph-chain")).unwrap();
        assert!(!chain.trim().is_empty());
        for hash in chain.lines() {
            let b = std::fs::read(dir.join(format!("graph-{hash}.graph"))).unwrap();
            assert_eq!(&b[..4], b"CGPH");
            let chunk = b[8..]
                .chunks_exact(12)
                .take(usize::from(b[6]))
                .find(|row| &row[..4] == b"BDAT")
                .expect("missing changed-path filters");
            let offset = u64::from_be_bytes(chunk[4..12].try_into().unwrap()) as usize;
            assert_eq!(&b[offset..offset + 4], &2u32.to_be_bytes());
        }
    }

    /// The file names under the split graph directory, sorted.
    fn split_graph_files(m: &MirrorHandle) -> Vec<String> {
        let mut names: Vec<String> = std::fs::read_dir(m.dir.join("objects/info/commit-graphs"))
            .map(|rd| {
                rd.map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
                    .collect()
            })
            .unwrap_or_default();
        names.sort();
        names
    }

    fn write_graph_by_hand(f: &HardenedFetcher, m: &MirrorHandle, version: &str, split: bool) {
        let version = format!("commitGraph.changedPathsVersion={version}");
        let mut args = vec![
            "-c",
            version.as_str(),
            "commit-graph",
            "write",
            "--reachable",
            "--changed-paths",
        ];
        if split {
            args.push("--split");
        }
        f.run(m, &args, None).unwrap();
    }

    #[test]
    fn fetch_builds_and_upgrades_v2_commit_graphs_within_the_mirror_cap() {
        let d = tempfile::tempdir().unwrap();
        let r = Remote::init(&d.path().join("remote.git"));
        r.advance("refs/heads/main");
        let (f, logged) = graph_fetcher(d.path());
        let m = f.ensure_mirror(&key("graphs")).unwrap();
        let _lock = f.lock(&m).unwrap();
        let fetch = |cap| {
            f.fetch_refs(
                &m,
                &r.url(),
                &["refs/heads/main".into()],
                &GitCred::none(),
                cap,
            )
            .unwrap()
        };
        assert_eq!(fetch(u64::MAX), FetchOutcome::Done);
        if !git_supports_bloom_v2() {
            assert_eq!(f.graph_writes.counts(), (0, 0));
            return;
        }
        assert_v2_layers(&m);

        let info = m.dir.join("objects/info");
        std::fs::remove_dir_all(info.join("commit-graphs")).unwrap();
        // A stale marker from an older sync process is not format evidence.
        std::fs::write(info.join("lanternfish-bloom-v2"), b"").unwrap();
        // This older mirror already contains every fetched tip. A plain
        // --split would keep its v1 filters even after the sync upgrade.
        write_graph_by_hand(&f, &m, "1", false);
        assert_eq!(fetch(u64::MAX), FetchOutcome::Done);
        assert_v2_layers(&m);

        r.advance("refs/heads/main");
        assert_eq!(fetch(u64::MAX), FetchOutcome::Done);
        assert_v2_layers(&m);
        f.run(&m, &["commit-graph", "verify"], None).unwrap();
        assert_eq!(f.graph_writes.counts(), (3, 0));
        assert!(logged_steps(&logged).is_empty());

        // Graph bytes count toward the cap (R48) but never make it fail: a
        // cap that fits the objects and not a graph drops the graph, counts
        // a failed write and keeps the fetch.
        std::fs::remove_dir_all(info.join("commit-graphs")).unwrap();
        let _ = std::fs::remove_file(info.join("commit-graph"));
        let cap = mirror_object_bytes(&m.dir);
        assert_eq!(fetch(cap), FetchOutcome::Done);
        assert_eq!(f.graph_writes.counts(), (3, 1));
        assert!(mirror_object_bytes(&m.dir) <= cap);
        // An existing graph that alone puts the mirror over is dropped
        // before any write.
        write_graph_by_hand(&f, &m, "2", true);
        assert!(mirror_object_bytes(&m.dir) > cap);
        assert_eq!(fetch(cap), FetchOutcome::Done);
        assert_eq!(f.graph_writes.counts(), (3, 2));
        assert!(mirror_object_bytes(&m.dir) <= cap);
        assert_eq!(logged_steps(&logged), ["cap", "cap"]);
        // Objects over the cap on their own still are.
        assert!(matches!(fetch(cap - 1), FetchOutcome::OverCap(_)));
    }

    #[test]
    fn disabled_graph_writer_keeps_fetched_refs_without_attempting_a_graph() {
        let d = tempfile::tempdir().unwrap();
        let remote = Remote::init(&d.path().join("remote.git"));
        let tip = remote.advance("refs/heads/main");
        // Off unless the daemon has checked the Git version (LOW 2).
        let f = fetcher(d.path());
        assert!(!f.cfg.commit_graph_v2);
        let m = f.ensure_mirror(&key("no-graphs")).unwrap();
        let _lock = f.lock(&m).unwrap();
        assert_eq!(
            f.fetch_refs(
                &m,
                &remote.url(),
                &["refs/heads/main".into()],
                &GitCred::none(),
                u64::MAX
            )
            .unwrap(),
            FetchOutcome::Done
        );
        assert_eq!(
            f.local_tips(&m).unwrap()["refs/heads/main"]
                .tip
                .oid
                .as_str(),
            tip
        );
        assert_eq!(f.graph_writes.counts(), (0, 0));
        assert!(!m.dir.join("objects/info/commit-graphs").exists());
    }

    /// HIGH 1: under the sync lease no other writer touches the mirror, so
    /// a graph lock older than `stale_lock_age` was left by a killed write
    /// and is removed; a fresh one skips only the graph write. A symlinked
    /// graph directory is never followed.
    #[test]
    fn graph_symlinks_are_never_followed_and_stale_graph_locks_are_cleared() {
        use std::os::unix::fs::symlink;
        let d = tempfile::tempdir().unwrap();
        let r = Remote::init(&d.path().join("remote.git"));
        let tip = r.advance("refs/heads/main");
        let (f, logged) = graph_fetcher(d.path());
        if !git_supports_bloom_v2() {
            return;
        }
        let m = f.ensure_mirror(&key("optional-graphs")).unwrap();
        let info = m.dir.join("objects/info");
        let layers = info.join("commit-graphs");
        let elsewhere = d.path().join("other");
        std::fs::create_dir_all(&elsewhere).unwrap();
        std::fs::create_dir_all(&info).unwrap();
        let sentinel = elsewhere.join("commit-graph-chain.lock");
        std::fs::write(&sentinel, b"other owner").unwrap();
        symlink(&elsewhere, &layers).unwrap();
        let sync = |f: &HardenedFetcher| {
            let _lock = f.lock(&m).unwrap();
            let result = f
                .fetch_refs(
                    &m,
                    &r.url(),
                    &["refs/heads/main".into()],
                    &GitCred::none(),
                    u64::MAX,
                )
                .unwrap();
            assert_eq!(result, FetchOutcome::Done);
            assert_eq!(
                f.local_tips(&m).unwrap()["refs/heads/main"]
                    .tip
                    .oid
                    .as_str(),
                tip
            );
        };
        sync(&f);
        assert_eq!(std::fs::read_dir(&elsewhere).unwrap().count(), 1);
        assert_eq!(std::fs::read(&sentinel).unwrap(), b"other owner");
        assert_eq!(f.graph_writes.counts(), (0, 1));
        assert_eq!(logged_steps(&logged), ["cleanup"]);
        std::fs::remove_file(&layers).unwrap();
        std::fs::create_dir(&layers).unwrap();

        // A fresh lock (younger than stale_lock_age): left alone, the
        // graph write skipped, the fetch done.
        let graph_lock = layers.join("commit-graph-chain.lock");
        let plain_lock = info.join("commit-graph.lock");
        std::fs::write(&graph_lock, b"killed").unwrap();
        std::fs::write(&plain_lock, b"killed").unwrap();
        let (mut strict, strict_log) = graph_fetcher(d.path());
        strict.cfg.stale_lock_age = Duration::from_secs(3600);
        sync(&strict);
        assert_eq!(std::fs::read(&graph_lock).unwrap(), b"killed");
        assert_eq!(strict.graph_writes.counts(), (0, 1));
        assert_eq!(logged_steps(&strict_log), ["cleanup"]);

        // The same locks once stale (stale_lock_age zero): removed, and the
        // write succeeds.
        sync(&f);
        assert!(!graph_lock.exists());
        assert!(!plain_lock.exists());
        assert_v2_layers(&m);
        assert_eq!(f.graph_writes.counts(), (1, 1));
        assert_eq!(logged_steps(&logged), ["cleanup"]);
    }

    /// HIGH 1: a graph write killed at its deadline or cap (or a daemon
    /// crash) leaves a chain lock, a temporary layer and layers the chain
    /// does not name. The next fetch removes them before it counts bytes,
    /// so they neither block the graph nor push the mirror over its cap.
    #[test]
    fn killed_graph_write_leftovers_are_removed_before_the_next_fetch() {
        let d = tempfile::tempdir().unwrap();
        let r = Remote::init(&d.path().join("remote.git"));
        r.advance("refs/heads/main");
        let (f, logged) = graph_fetcher(d.path());
        if !git_supports_bloom_v2() {
            return;
        }
        let m = f.ensure_mirror(&key("graph-leftovers")).unwrap();
        let _lock = f.lock(&m).unwrap();
        let fetch = |cap| {
            f.fetch_refs(
                &m,
                &r.url(),
                &["refs/heads/main".into()],
                &GitCred::none(),
                cap,
            )
            .unwrap()
        };
        assert_eq!(fetch(u64::MAX), FetchOutcome::Done);
        let layers = m.dir.join("objects/info/commit-graphs");
        let chain_lock = layers.join("commit-graph-chain.lock");

        // 1. A killed write's chain lock alone.
        std::fs::write(&chain_lock, b"").unwrap();
        r.advance("refs/heads/main");
        assert_eq!(fetch(u64::MAX), FetchOutcome::Done);
        assert!(!chain_lock.exists());
        assert_eq!(f.graph_writes.counts(), (2, 0));

        // 2. With a temporary layer and an unnamed layer large enough to
        // put the mirror over a cap its objects and real graph fit.
        let cap = mirror_object_bytes(&m.dir) + (256 << 10);
        let junk = vec![0u8; 1 << 20];
        std::fs::write(&chain_lock, b"").unwrap();
        std::fs::write(layers.join("tmp_graph_Ab12Cd"), &junk).unwrap();
        let orphan = format!("graph-{}.graph", "f".repeat(40));
        std::fs::write(layers.join(&orphan), &junk).unwrap();
        std::fs::write(m.dir.join("objects/info/commit-graph.lock"), &junk).unwrap();
        r.advance("refs/heads/main");
        assert_eq!(fetch(cap), FetchOutcome::Done);
        assert!(mirror_object_bytes(&m.dir) <= cap);
        let after = split_graph_files(&m);
        assert!(
            !after.iter().any(|n| n.starts_with("tmp_graph_")),
            "{after:?}"
        );
        assert!(!after.contains(&orphan), "{after:?}");
        assert!(!after.iter().any(|n| n.ends_with(".lock")), "{after:?}");
        assert!(!m.dir.join("objects/info/commit-graph.lock").exists());
        assert_v2_layers(&m);
        f.run(&m, &["commit-graph", "verify"], None).unwrap();
        assert_eq!(f.graph_writes.counts(), (3, 0));
        assert!(logged_steps(&logged).is_empty());
        // Every layer the chain names is still there (Git may merge them).
        let chain = std::fs::read_to_string(layers.join("commit-graph-chain")).unwrap();
        for name in chain.lines() {
            assert!(after.contains(&format!("graph-{name}.graph")), "{after:?}");
        }
    }

    /// R75: a temporary object file younger than `stale_lock_age` may still
    /// be written by an orphaned git: it is left alone and the fetch is a
    /// retry (never counted toward the cap); once stale it is removed and
    /// the fetch goes ahead. A symlink named like one is never followed or
    /// removed, nor is a symlinked fan-out directory scanned.
    #[test]
    fn fresh_temp_object_files_hold_the_fetch_and_symlinks_are_never_followed() {
        use std::os::unix::fs::symlink;
        let d = tempfile::tempdir().unwrap();
        let r = Remote::init(&d.path().join("remote.git"));
        r.advance("refs/heads/main");
        let mut f = fetcher(d.path());
        let m = f.ensure_mirror(&key("temp-files")).unwrap();
        let fetch = |f: &HardenedFetcher, cap| {
            let _lock = f.lock(&m).unwrap();
            f.fetch_refs(
                &m,
                &r.url(),
                &["refs/heads/main".into()],
                &GitCred::none(),
                cap,
            )
        };
        assert_eq!(fetch(&f, u64::MAX).unwrap(), FetchOutcome::Done);
        let objects = m.dir.join("objects");
        let elsewhere = d.path().join("elsewhere");
        std::fs::create_dir_all(elsewhere.join("fan")).unwrap();
        let target = elsewhere.join("victim");
        std::fs::write(&target, b"not ours").unwrap();
        let fan_target = elsewhere.join("fan/tmp_obj_Zz99Yy");
        std::fs::write(&fan_target, b"not ours either").unwrap();
        let link = objects.join("pack/tmp_pack_Link01");
        symlink(&target, &link).unwrap();
        symlink(elsewhere.join("fan"), objects.join("cd")).unwrap();
        let tmp_pack = objects.join("pack/tmp_pack_Fresh1");
        std::fs::write(&tmp_pack, vec![1u8; 4096]).unwrap();
        let before = f.local_tips(&m).unwrap();

        // Fresh: untouched, a retry, no ref moved.
        f.cfg.stale_lock_age = Duration::from_secs(3600);
        let tip = r.advance("refs/heads/main");
        let e = fetch(&f, u64::MAX).unwrap_err();
        assert!(
            matches!(&e, HostError::Transient { detail } if detail.contains("fresh temporary")),
            "{e}"
        );
        assert!(tmp_pack.exists());
        assert_eq!(f.local_tips(&m).unwrap(), before);

        // Stale: removed; the symlinks and what they point at stay.
        f.cfg.stale_lock_age = Duration::ZERO;
        assert_eq!(fetch(&f, u64::MAX).unwrap(), FetchOutcome::Done);
        assert!(!tmp_pack.exists());
        assert_eq!(
            f.local_tips(&m).unwrap()["refs/heads/main"]
                .tip
                .oid
                .as_str(),
            tip
        );
        assert!(link.symlink_metadata().unwrap().file_type().is_symlink());
        assert_eq!(std::fs::read(&target).unwrap(), b"not ours");
        assert_eq!(std::fs::read(&fan_target).unwrap(), b"not ours either");
        assert_eq!(mirror_temp_bytes(&m.dir), 0);
    }

    /// LOW 1: a damaged chain (unparseable, or naming a missing layer) is
    /// replaced by the next write, not a reason to stop writing.
    #[test]
    fn a_damaged_graph_chain_is_replaced() {
        let d = tempfile::tempdir().unwrap();
        let r = Remote::init(&d.path().join("remote.git"));
        r.advance("refs/heads/main");
        let (f, logged) = graph_fetcher(d.path());
        if !git_supports_bloom_v2() {
            return;
        }
        let m = f.ensure_mirror(&key("graph-damage")).unwrap();
        let _lock = f.lock(&m).unwrap();
        let fetch = || {
            f.fetch_refs(
                &m,
                &r.url(),
                &["refs/heads/main".into()],
                &GitCred::none(),
                u64::MAX,
            )
            .unwrap()
        };
        assert_eq!(fetch(), FetchOutcome::Done);
        let chain = m.dir.join("objects/info/commit-graphs/commit-graph-chain");
        for (i, damage) in ["not a layer\n".to_owned(), format!("{}\n", "a".repeat(40))]
            .iter()
            .enumerate()
        {
            std::fs::remove_file(&chain).unwrap();
            std::fs::write(&chain, damage).unwrap();
            assert_eq!(fetch(), FetchOutcome::Done);
            assert_v2_layers(&m);
            assert_eq!(f.graph_writes.counts(), (i as u64 + 2, 0));
        }
        assert!(logged_steps(&logged).is_empty());
    }

    /// MEDIUM 2: each failed write reaches the operator log once, scrubbed,
    /// with its step; the fetched refs stay and the next fetch retries.
    #[test]
    fn failed_graph_write_keeps_fetched_refs_and_retries_after_repair() {
        use std::os::unix::fs::PermissionsExt;
        let d = tempfile::tempdir().unwrap();
        let r = Remote::init(&d.path().join("remote.git"));
        let tip = r.advance("refs/heads/main");
        let (f, logged) = graph_fetcher(d.path());
        if !git_supports_bloom_v2() {
            return;
        }
        let m = f.ensure_mirror(&key("graph-retry")).unwrap();
        let _lock = f.lock(&m).unwrap();
        let graph_dir = m.dir.join("objects/info/commit-graphs");
        std::fs::create_dir_all(graph_dir.parent().unwrap()).unwrap();
        std::fs::write(&graph_dir, b"fixture obstruction").unwrap();
        let fetch = || {
            f.fetch_refs(
                &m,
                &r.url(),
                &["refs/heads/main".into()],
                &GitCred::none(),
                u64::MAX,
            )
            .unwrap()
        };
        assert_eq!(fetch(), FetchOutcome::Done);
        assert_eq!(
            f.local_tips(&m).unwrap()["refs/heads/main"]
                .tip
                .oid
                .as_str(),
            tip
        );
        assert_eq!(f.graph_writes.counts(), (0, 1));
        assert_eq!(logged_steps(&logged), ["cleanup"]);
        std::fs::remove_file(&graph_dir).unwrap();
        assert_eq!(fetch(), FetchOutcome::Done);
        assert_v2_layers(&m);
        assert_eq!(f.graph_writes.counts(), (1, 1));

        // Git itself fails (it cannot take its chain lock): its error,
        // scrubbed of the quoted path, is the logged reason.
        std::fs::set_permissions(&graph_dir, std::fs::Permissions::from_mode(0o555)).unwrap();
        r.advance("refs/heads/main");
        let res = fetch();
        std::fs::set_permissions(&graph_dir, std::fs::Permissions::from_mode(0o755)).unwrap();
        assert_eq!(res, FetchOutcome::Done);
        assert_eq!(f.graph_writes.counts(), (1, 2));
        assert_eq!(logged_steps(&logged), ["cleanup", "write"]);
        let reason = logged.lock().unwrap()[1].1.clone();
        assert!(reason.contains("fatal"), "{reason}");
        assert!(reason.contains("<redacted>"), "{reason}");
        assert_eq!(fetch(), FetchOutcome::Done);
        assert_eq!(f.graph_writes.counts(), (2, 2));
    }

    #[test]
    fn refuses_foreign_namespaces_and_urls() {
        let d = tempfile::tempdir().unwrap();
        let f = fetcher(d.path());
        let m = f.ensure_mirror(&key("a")).unwrap();
        for bad in [
            "refs/pull/1/head",
            "refs/changes/01/1/1",
            "refs/heads/*",
            "HEAD",
        ] {
            assert!(
                f.fetch_refs(
                    &m,
                    "https://h.example.test/a.git",
                    &[bad.into()],
                    &GitCred::none(),
                    1
                )
                .is_err(),
                "{bad}"
            );
        }
        let strict = HardenedFetcher::new(FetcherConfig::new(
            d.path().join("m2"),
            GitOptions::new(d.path().join("t2")),
        ));
        let m2 = strict.ensure_mirror(&key("b")).unwrap();
        assert!(
            strict
                .fetch_refs(
                    &m2,
                    "file:///tmp/x.git",
                    &["refs/heads/a".into()],
                    &GitCred::none(),
                    1
                )
                .is_err()
        );
    }

    #[test]
    fn over_cap_is_reported() {
        let d = tempfile::tempdir().unwrap();
        let r = Remote::init(&d.path().join("remote.git"));
        r.advance("refs/heads/main");
        let f = fetcher(d.path());
        let m = f.ensure_mirror(&key("a")).unwrap();
        let out = f
            .fetch_refs(
                &m,
                &r.url(),
                &["refs/heads/main".into()],
                &GitCred::none(),
                1,
            )
            .unwrap();
        assert!(matches!(out, FetchOutcome::OverCap(_)), "{out:?}");
    }

    #[test]
    fn stale_locks_are_cleared_fresh_ones_block() {
        let d = tempfile::tempdir().unwrap();
        let f = fetcher(d.path());
        let m = f.ensure_mirror(&key("a")).unwrap();
        // The files layout (loose-ref locks); where names fold the mirror
        // starts as reftable (R53), whose `refs/heads` is a stub file.
        if f.ref_format(&m.dir).unwrap() != "files" {
            let mut mig = lanternfish_core::git::git_cmd(&m.dir);
            mig.args(["refs", "migrate", "--ref-format=files"]);
            assert!(mig.status().unwrap().success());
        }
        std::fs::create_dir_all(m.dir.join("refs/heads/x")).unwrap();
        std::fs::write(m.dir.join("refs/heads/x/y.lock"), "").unwrap();
        std::fs::write(m.dir.join("packed-refs.lock"), "").unwrap();
        drop(f.lock(&m).unwrap());
        assert!(lock_files(&m.dir).is_empty());
        let mut strict = f.clone();
        strict.cfg.stale_lock_age = Duration::from_secs(3600);
        std::fs::write(m.dir.join("refs/heads/hidden-z.lock"), "").unwrap();
        // R77: the error names neither the lock file nor its ref.
        let e = strict.lock(&m).map(|_| ()).unwrap_err();
        assert_eq!(
            e,
            HostError::Transient {
                detail: "mirror has a fresh lock file".into()
            }
        );
        // A second holder is refused while the first holds the lease.
        let held = f.lock(&m).unwrap();
        assert!(f.lock(&m).is_err());
        drop(held);
    }

    /// R77 review M1: the corpus log is `(<exit status>) <stderr>`, so
    /// git's first stderr line shares line one with the prefix. A server
    /// line there (`remote: ...`) must not pick the kind, Throttled
    /// included.
    #[test]
    fn the_fetch_log_prefix_never_lets_the_server_pick_the_kind() {
        let t = |d: &str| HostError::Transient { detail: d.into() };
        for (log, want) in [
            (
                "(exit status: 128) remote: The requested URL returned error: 429\nfatal: the remote end hung up unexpectedly\n",
                t(
                    "git fetch failed (exit 128): the remote could not be reached or the connection broke",
                ),
            ),
            (
                "(exit status: 128) remote: error: couldn't find remote ref x\nfatal: protocol error: bad line length\n",
                t("git fetch failed (exit 128): the remote sent a malformed or unexpected answer"),
            ),
            (
                "(exit status: 128) fatal: couldn't find remote ref refs/heads/hidden\n",
                t("git fetch failed (exit 128): a requested ref is not on the remote"),
            ),
            (
                "(signal: 9 (SIGKILL)) remote: returned error: 429\n",
                t("git fetch failed (signal): git failed for another reason"),
            ),
            (
                "(exit status: 128) ",
                t("git fetch failed (exit 128): git failed for another reason"),
            ),
            // Not the corpus shape: nothing is classified.
            (
                "remote: returned error: 429",
                t("git fetch failed (exit ?): git failed for another reason"),
            ),
            (
                "fetch killed: no object data for 1s",
                t("git fetch killed: no object data for 1s"),
            ),
        ] {
            assert_eq!(fetch_failure(log), want, "{log:?}");
        }
        // Git's own 429 still throttles.
        assert!(matches!(
            fetch_failure(
                "(exit status: 128) fatal: unable to access 'https://h/': The requested URL returned error: 429\n"
            ),
            HostError::Throttled { .. }
        ));
    }

    /// R77 review M1, end to end: a fake upload-pack whose first stderr
    /// line is a server line holding `returned error: 429` (the bytes git
    /// prints for a band-2/3 sideband message), through the real
    /// `HardenedFetcher::fetch_refs`: Transient with the fixed detail, not
    /// Throttled, and no name.
    #[test]
    fn a_server_429_line_on_fetch_never_throttles() {
        let d = tempfile::tempdir().unwrap();
        let r = Remote::init(&d.path().join("remote.git"));
        r.advance("refs/heads/main");
        let script = d.path().join("up.sh");
        std::fs::write(
            &script,
            "#!/bin/sh\n\
             echo 'remote: refs/heads/hidden-secret: The requested URL returned error: 429' >&2\n\
             exit 1\n",
        )
        .unwrap();
        std::fs::set_permissions(&script, std::os::unix::fs::PermissionsExt::from_mode(0o755))
            .unwrap();
        let mut cfg = FetcherConfig::new(d.path().join("mirrors"), opts(&d.path().join("tmp")));
        cfg.git.extra_config.push(format!(
            "remote.{}.uploadpack={}",
            r.url(),
            script.display()
        ));
        let f = HardenedFetcher::new(cfg);
        let m = f.ensure_mirror(&key("a")).unwrap();
        let e = f
            .fetch_refs(
                &m,
                &r.url(),
                &["refs/heads/main".into()],
                &GitCred::none(),
                u64::MAX,
            )
            .unwrap_err();
        assert_eq!(
            e,
            HostError::Transient {
                detail: "git fetch failed (exit 128): the remote could not be reached or the \
                         connection broke"
                    .into()
            }
        );
    }

    /// R77: a local git command that fails over a ref (here `update-ref`
    /// against a held ref lock, which git reports as `cannot lock ref
    /// '<name>'`) yields a fixed, classified detail with no ref name.
    #[test]
    fn local_git_failures_name_no_ref() {
        let d = tempfile::tempdir().unwrap();
        let r = Remote::init(&d.path().join("remote.git"));
        r.advance("refs/heads/hidden-a");
        let f = fetcher(d.path());
        let m = f.ensure_mirror(&key("a")).unwrap();
        let out = f
            .fetch_refs(
                &m,
                &r.url(),
                &["refs/heads/hidden-a".into()],
                &GitCred::none(),
                u64::MAX,
            )
            .unwrap();
        assert_eq!(out, FetchOutcome::Done);
        let lock = if f.ref_format(&m.dir).unwrap() == "reftable" {
            m.dir.join("reftable/tables.list.lock")
        } else {
            m.dir.join("refs/heads/hidden-a.lock")
        };
        std::fs::write(&lock, "").unwrap();
        let e = f
            .delete_local_refs(&m, &["refs/heads/hidden-a".into()])
            .unwrap_err();
        std::fs::remove_file(&lock).unwrap();
        assert_eq!(
            e,
            HostError::Transient {
                detail: "git update-ref failed (exit 128): the local mirror refused the change \
                         (lock, disk or permissions)"
                    .into()
            }
        );
    }

    #[test]
    fn df_conflict_detection() {
        let local = [
            "refs/heads/a".to_string(),
            "refs/heads/b/c".to_string(),
            "refs/heads/ab".to_string(),
        ];
        let got = df_conflicts(
            local.iter(),
            &[
                "refs/heads/a/x".into(),
                "refs/heads/b".into(),
                "refs/heads/ab".into(),
            ],
        );
        assert_eq!(got, ["refs/heads/a", "refs/heads/b/c"]);
    }

    #[test]
    fn case_collisions_survive_with_reftable() {
        let d = tempfile::tempdir().unwrap();
        let r = Remote::init(&d.path().join("remote.git"));
        let c = r.advance("refs/heads/main");
        let f = fetcher(d.path());
        let m = f.ensure_mirror(&key("a")).unwrap();
        // The remote may be case-sensitive; emulate by migrating it too.
        let mut mig = lanternfish_core::git::git_cmd(&r.dir);
        mig.args(["refs", "migrate", "--ref-format=reftable"]);
        assert!(mig.status().unwrap().success());
        r.set("refs/tags/Rel", &c);
        r.set("refs/tags/rel", &c);
        assert!(f.ensure_lossless_refs(&m).unwrap());
        let refs = vec!["refs/tags/Rel".to_string(), "refs/tags/rel".to_string()];
        f.fetch_refs(&m, &r.url(), &refs, &GitCred::none(), u64::MAX)
            .unwrap();
        let local = f.local_tips(&m).unwrap();
        assert!(local.contains_key("refs/tags/Rel") && local.contains_key("refs/tags/rel"));
    }

    /// R53: the probe leaves nothing behind and agrees with a direct check
    /// of the same directory.
    #[test]
    fn the_name_probe_matches_the_filesystem_and_cleans_up() {
        let d = tempfile::tempdir().unwrap();
        let got = names_are_distinct(d.path()).unwrap();
        assert_eq!(std::fs::read_dir(d.path()).unwrap().count(), 0);
        std::fs::write(d.path().join("probe-x"), b"").unwrap();
        let folds = d.path().join("PROBE-X").exists();
        assert_eq!(got, !folds, "the probe must agree with a direct check");
    }

    /// R53: a new mirror uses reftable exactly where names fold, and any
    /// mirror then stores every name losslessly (no collision decides).
    #[test]
    fn new_mirrors_pick_the_ref_format_by_the_probe() {
        let d = tempfile::tempdir().unwrap();
        let f = fetcher(d.path());
        let m = f.ensure_mirror(&key("p")).unwrap();
        let distinct = names_are_distinct(&m.dir).unwrap();
        let fmt = f.ref_format(&m.dir).unwrap();
        assert_eq!(fmt, if distinct { "files" } else { "reftable" });
        assert!(f.ensure_lossless_refs(&m).unwrap());
    }

    /// R53: the re-create fallback (git 2.45, or a failed migration) turns
    /// a files mirror into a reftable one with the same refs and objects,
    /// marker included, and leaves no side directory.
    #[test]
    fn recreate_keeps_refs_objects_and_marker() {
        let d = tempfile::tempdir().unwrap();
        let r = Remote::init(&d.path().join("remote.git"));
        let c = r.advance("refs/heads/main");
        let t = r.annotated_tag("refs/tags/v1", &c);
        let f = fetcher(d.path());
        let m = f.ensure_mirror(&key("r")).unwrap();
        if f.ref_format(&m.dir).unwrap() != "files" {
            // Names fold here: the mirror started as reftable. Build a
            // files mirror by hand to exercise the fallback.
            let mut mig = lanternfish_core::git::git_cmd(&m.dir);
            mig.args(["refs", "migrate", "--ref-format=files"]);
            assert!(mig.status().unwrap().success());
        }
        let refs = vec!["refs/heads/main".to_string(), "refs/tags/v1".to_string()];
        f.fetch_refs(&m, &r.url(), &refs, &GitCred::none(), u64::MAX)
            .unwrap();
        let before = f.local_tips(&m).unwrap();
        assert_eq!(before.len(), 2);
        f.recreate_reftable(&m, &before).unwrap();
        assert_eq!(f.ref_format(&m.dir).unwrap(), "reftable");
        assert_eq!(f.local_tips(&m).unwrap(), before);
        assert!(connected(&m.dir, &c) && connected(&m.dir, &t));
        assert_eq!(
            read_marker(&m.dir).unwrap().unwrap().repo_key,
            key("r").encode()
        );
        let parent = m.dir.parent().unwrap();
        let names: Vec<String> = std::fs::read_dir(parent)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        assert!(
            names
                .iter()
                .all(|n| !n.ends_with(".recreate") && !n.ends_with(".old")),
            "{names:?}"
        );
    }

    /// The Linux run in the pinned builder sets `LF_EXPECT_CASE_SENSITIVE=1`:
    /// there the temp directory must keep names distinct and a new mirror
    /// must be files-format, so the files-path tests cannot pass because
    /// the host folded names after all. Without the variable it checks
    /// nothing.
    #[test]
    fn expected_case_sensitive_host_is_case_sensitive() {
        if std::env::var("LF_EXPECT_CASE_SENSITIVE").as_deref() != Ok("1") {
            return;
        }
        let d = tempfile::tempdir().unwrap();
        assert!(
            names_are_distinct(d.path()).unwrap(),
            "LF_EXPECT_CASE_SENSITIVE=1 but the temp directory folds names"
        );
        let f = fetcher(d.path());
        let m = f.ensure_mirror(&key("cs")).unwrap();
        assert_eq!(f.ref_format(&m.dir).unwrap(), "files");
    }

    /// R53 review M1: the probe fails closed. A lookup error other than
    /// "not found" is returned (never read as "distinct"), the probe file
    /// is still removed, and the fetcher does not cache the error.
    #[test]
    fn the_probe_fails_closed_on_a_lookup_error() {
        let d = tempfile::tempdir().unwrap();
        for kind in [
            std::io::ErrorKind::PermissionDenied,
            std::io::ErrorKind::Other,
        ] {
            let e = names_are_distinct_with(d.path(), &|_| Err(kind.into())).unwrap_err();
            assert_eq!(e.kind(), kind);
            assert_eq!(std::fs::read_dir(d.path()).unwrap().count(), 0);
        }
        assert!(
            names_are_distinct_with(d.path(), &|_| Err(std::io::ErrorKind::NotFound.into()))
                .unwrap()
        );
        assert!(
            !names_are_distinct_with(d.path(), &|_| Ok(())).unwrap(),
            "a found variant means names fold"
        );
        let f = fetcher(d.path());
        let gone = d.path().join("gone");
        assert!(matches!(
            f.distinct_names(&gone),
            Err(HostError::Transient { .. })
        ));
        assert!(
            f.probes.lock().unwrap().is_empty(),
            "an error is not cached"
        );
    }

    /// R53 review: the probe is cached per directory and run again when the
    /// directory is replaced (new `(dev, ino)`); stale probe files of a
    /// killed process are removed first.
    #[test]
    fn the_probe_cache_follows_the_directory() {
        let d = tempfile::tempdir().unwrap();
        let f = fetcher(d.path());
        let dir = d.path().join("refs");
        std::fs::create_dir(&dir).unwrap();
        std::fs::write(dir.join(format!("{PROBE_PREFIX}1-2-a")), b"").unwrap();
        std::fs::write(dir.join("keep"), b"").unwrap();
        let runs = || {
            f.faults
                .probes_run
                .load(std::sync::atomic::Ordering::Relaxed)
        };
        let v = f.distinct_names(&dir).unwrap();
        assert_eq!(runs(), 1);
        let left: Vec<String> = std::fs::read_dir(&dir)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(left, ["keep"], "the stale probe file is removed");
        assert_eq!(f.distinct_names(&dir).unwrap(), v);
        assert_eq!(runs(), 1, "served from the cache");
        // Replace the directory (the old one is kept, so the new one
        // cannot reuse its inode).
        std::fs::rename(&dir, d.path().join("refs-old")).unwrap();
        std::fs::create_dir(&dir).unwrap();
        assert_eq!(f.distinct_names(&dir).unwrap(), v);
        assert_eq!(runs(), 2, "a new directory is probed again");
    }

    #[test]
    fn git_stderr_is_scrubbed_of_ref_names() {
        let s = scrub_git_stderr(
            "error: cannot lock ref 'refs/heads/Feat': is at abc\n\nfatal: refs/tags/Secret: bad\nhint: \"x y\" `z`",
        );
        for bad in ["Feat", "Secret", "refs/", "'", "\"", "`"] {
            assert!(!s.contains(bad), "{bad} in {s}");
        }
        assert!(
            s.starts_with("error: cannot lock ref <redacted> is at abc | fatal:"),
            "{s}"
        );
        assert!(scrub_git_stderr(&"x ".repeat(1000)).len() <= 512);
    }

    /// A files mirror holding `main` and an annotated `v1`, and its refs.
    fn files_mirror(d: &Path, name: &str) -> (MirrorHandle, BTreeMap<String, LocalTip>) {
        let r = Remote::init(&d.join(format!("{name}-remote.git")));
        let c = r.advance("refs/heads/main");
        r.annotated_tag("refs/tags/v1", &c);
        let f = fetcher(d);
        let m = f.ensure_mirror(&key(name)).unwrap();
        if f.ref_format(&m.dir).unwrap() != "files" {
            let mut mig = lanternfish_core::git::git_cmd(&m.dir);
            mig.args(["refs", "migrate", "--ref-format=files"]);
            assert!(mig.status().unwrap().success());
        }
        let refs = vec!["refs/heads/main".to_string(), "refs/tags/v1".to_string()];
        f.fetch_refs(&m, &r.url(), &refs, &GitCred::none(), u64::MAX)
            .unwrap();
        let tips = f.local_tips(&m).unwrap();
        assert_eq!(tips.len(), 2);
        (m, tips)
    }

    fn side_dirs_left(m: &MirrorHandle) -> Vec<String> {
        std::fs::read_dir(m.dir.parent().unwrap())
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .filter(|n| n.ends_with(".recreate") || n.ends_with(".old"))
            .collect()
    }

    /// R53 review M2/M3: the whole fallback on an existing files mirror
    /// where names fold (forced, so it runs on a case-sensitive host too):
    /// `git refs migrate`; when it fails (as on git 2.45, which has no
    /// `git refs`: simulated, not run), the re-create; when that fails too,
    /// not lossless (the reconcile then holds), the mirror unchanged. Each
    /// failure reaches the operator log once, scrubbed.
    #[test]
    fn an_existing_files_mirror_is_migrated_else_recreated_else_held() {
        type Logged = Arc<Mutex<Vec<(String, String)>>>;
        let d = tempfile::tempdir().unwrap();
        let faulty = |faults: Faults, logged: &Logged| {
            let mut cfg = FetcherConfig::new(d.path().join("mirrors"), opts(&d.path().join("tmp")));
            cfg.stale_lock_age = Duration::ZERO;
            let sink = logged.clone();
            cfg.on_ref_format_failure = Some(RefFormatLog(Arc::new(
                move |_: &Path, step: &str, e: &str| {
                    sink.lock().unwrap().push((step.to_string(), e.to_string()));
                },
            )));
            let mut f = HardenedFetcher::new(cfg);
            f.faults = faults;
            f
        };
        let folds = Faults {
            fold_names: Some(false),
            ..Faults::default()
        };
        // 1. The migration works.
        let logged = Logged::default();
        let (m, tips) = files_mirror(d.path(), "mig");
        let f = faulty(folds.clone(), &logged);
        assert!(f.ensure_lossless_refs(&m).unwrap());
        assert_eq!(f.ref_format(&m.dir).unwrap(), "reftable");
        assert_eq!(f.local_tips(&m).unwrap(), tips);
        assert!(logged.lock().unwrap().is_empty());
        // 2. The migration fails; the re-create works.
        let logged = Logged::default();
        let (m, tips) = files_mirror(d.path(), "rec");
        let f = faulty(
            Faults {
                fail_migrate: true,
                ..folds.clone()
            },
            &logged,
        );
        assert!(f.ensure_lossless_refs(&m).unwrap());
        assert_eq!(f.ref_format(&m.dir).unwrap(), "reftable");
        assert_eq!(f.local_tips(&m).unwrap(), tips);
        assert_eq!(
            read_marker(&m.dir).unwrap().unwrap().repo_key,
            key("rec").encode()
        );
        assert!(side_dirs_left(&m).is_empty(), "{:?}", side_dirs_left(&m));
        {
            let l = logged.lock().unwrap();
            assert_eq!(l.len(), 1, "{l:?}");
            assert_eq!(l[0].0, "migrate");
            assert!(!l[0].1.contains('\''), "{l:?}");
        }
        // Checked once: a second call runs nothing.
        assert!(f.ensure_lossless_refs(&m).unwrap());
        assert_eq!(logged.lock().unwrap().len(), 1);
        // 3. Both fail: not lossless, the mirror as it was, no side
        // directory, both steps logged.
        let logged = Logged::default();
        let (m, tips) = files_mirror(d.path(), "hold");
        let f = faulty(
            Faults {
                fail_migrate: true,
                fail_recreate_init: true,
                ..folds.clone()
            },
            &logged,
        );
        assert!(!f.ensure_lossless_refs(&m).unwrap());
        assert_eq!(f.ref_format(&m.dir).unwrap(), "files");
        assert_eq!(f.local_tips(&m).unwrap(), tips);
        assert!(side_dirs_left(&m).is_empty(), "{:?}", side_dirs_left(&m));
        let steps: Vec<String> = logged.lock().unwrap().iter().map(|x| x.0.clone()).collect();
        assert_eq!(steps, ["migrate", "recreate"]);
        // Not cached: asked again, it tries again.
        assert!(!f.ensure_lossless_refs(&m).unwrap());
        assert_eq!(logged.lock().unwrap().len(), 4);
    }

    /// R53 review M2: the re-create is checked against the refs read before
    /// any attempt, so a copy that lost refs (or an empty one) never passes.
    #[test]
    fn a_recreate_that_does_not_match_never_passes() {
        let d = tempfile::tempdir().unwrap();
        let (m, tips) = files_mirror(d.path(), "cmp");
        let f = fetcher(d.path());
        for want in [BTreeMap::new(), {
            let mut w = tips.clone();
            w.remove("refs/tags/v1");
            w
        }] {
            assert!(f.recreate_reftable(&m, &want).is_err());
            assert_eq!(f.ref_format(&m.dir).unwrap(), "files");
            assert_eq!(f.local_tips(&m).unwrap(), tips);
            assert!(side_dirs_left(&m).is_empty());
        }
    }

    /// R53 review M2: a crash between the two renames of the fallback swap
    /// leaves `<dir>.old` and no mirror; the next `ensure_mirror` moves it
    /// back (never a fresh, empty mirror). A leftover `<dir>.old` beside a
    /// live mirror is removed there; a leftover `<dir>.recreate` by the next
    /// re-create (under the lease).
    #[test]
    fn an_interrupted_recreate_is_recovered() {
        let d = tempfile::tempdir().unwrap();
        let (m, tips) = files_mirror(d.path(), "crash");
        let f = fetcher(d.path());
        let (fresh, old) = side_dirs(&m.dir);
        std::fs::rename(&m.dir, &old).unwrap();
        let again = f.ensure_mirror(&key("crash")).unwrap();
        assert_eq!(again.dir, m.dir);
        assert_eq!(f.local_tips(&again).unwrap(), tips);
        assert!(side_dirs_left(&m).is_empty(), "{:?}", side_dirs_left(&m));
        std::fs::create_dir_all(old.join("objects")).unwrap();
        f.ensure_mirror(&key("crash")).unwrap();
        assert!(side_dirs_left(&m).is_empty());
        std::fs::create_dir_all(fresh.join("objects")).unwrap();
        f.recreate_reftable(&m, &tips).unwrap();
        assert!(side_dirs_left(&m).is_empty());
        assert_eq!(f.local_tips(&m).unwrap(), tips);
    }

    /// R53 review 2 L1: a `<dir>.recreate` left by a killed re-create is
    /// removed once the mirror is lossless, both when that is first checked
    /// and when it is cached (a lossless mirror never re-creates, so the
    /// re-create's own cleanup would never run).
    #[test]
    fn a_lossless_mirror_drops_a_leftover_recreate() {
        let d = tempfile::tempdir().unwrap();
        let f = fetcher(d.path());
        let m = f.ensure_mirror(&key("left")).unwrap();
        let (fresh, _) = side_dirs(&m.dir);
        for _ in 0..2 {
            std::fs::create_dir_all(fresh.join("objects")).unwrap();
            assert!(f.ensure_lossless_refs(&m).unwrap());
            assert!(side_dirs_left(&m).is_empty(), "{:?}", side_dirs_left(&m));
        }
    }

    /// The one-step swap, where the OS has it.
    #[test]
    fn swap_dirs_exchanges_two_directories() {
        let d = tempfile::tempdir().unwrap();
        let (a, b) = (d.path().join("a"), d.path().join("b"));
        std::fs::create_dir(&a).unwrap();
        std::fs::create_dir(&b).unwrap();
        std::fs::write(a.join("in-a"), b"").unwrap();
        std::fs::write(b.join("in-b"), b"").unwrap();
        if swap_dirs(&a, &b).unwrap() {
            assert!(a.join("in-b").exists() && b.join("in-a").exists());
        } else {
            assert!(a.join("in-a").exists() && b.join("in-b").exists());
        }
    }
}

#[cfg(test)]
#[path = "fetch_kill_tests.rs"]
pub(crate) mod kill_tests;
