//! The background build of the dependency graph: when a build is due, one
//! build at a time, and the files it leaves in `data_dir/deps/`.
//!
//! The index role's process runs [`run_loop`] on a thread of its own when
//! `[deps] enabled` is on. It wakes at start and after each published
//! generation ([`Signal::published`]) and builds when there is no usable
//! graph, or when the graph was built from other input ([`input_digest`]).
//! Nothing waits for it and nothing fails with it: an error or a panic in
//! a builder is a failed build, which leaves the last graph as it is.
//!
//! What reads the repositories and writes the graph is a [`GraphBuilder`].
//! This version of the program has none.
//!
//! # Files
//!
//! `data_dir/deps/` (mode 0700) holds:
//! - `graph-<n>.db`, the graph; every build takes a higher number;
//! - `CURRENT`, a JSON record of the graph in use ([`Current`]);
//! - `lock`, held exclusively during a build. It holds [`LOCK_MARK`], which
//!   marks the directory as the program's;
//! - `build/`, the builder's output directory, during a build only.
//!
//! The graph is synced and renamed into place first, then `CURRENT`, and
//! only then, after a sync of the directory that succeeded, the older graph
//! goes. If that sync fails, nobody knows which `CURRENT` a power loss leaves,
//! so both graphs stay; every wake-up, of a later process too, syncs again
//! before it removes a graph or says that nothing is to be done.
//! [`read_current`] takes what is damaged as "no graph", and an error as an
//! error: no graph goes for one.
//!
//! Every wake-up first removes all of these but the lock, `CURRENT` and the
//! graph it names: what a killed build left must not hold the disk under
//! `index.disk_floor_gb`, which would stop the index role too. It does so
//! under the lock only, so never beneath a builder that still writes: that
//! one is reported at every try, and its files stay where they can be seen.
//!
//! No depth and no number of files left behind keeps this from ending: it goes
//! down with few open directories and no recursion ([`Walk`]), and a stop ends
//! it between two files. What it removed until then is gone; the rest has the
//! lock beside it still, and the next start goes on with it, with the setting
//! on or off. (One call is not cut short: to unlink a very large file, or to
//! sync the directory, may take the system a while.)
//!
//! `restore`, and the index role with the setting off ([`remove_unused`]),
//! remove all of it: nothing reads it then, it is derived from source code,
//! and the graph can always be built again.
//!
//! # Whose directory it is
//!
//! With a wrong `data_dir`, `deps/` is somebody else's, and other programs
//! use names like `lock` and `build` too. So nothing is read, changed or
//! removed there unless `lock` holds the bytes of [`LOCK_MARK`]: a sentence
//! no other program writes, where an empty `lock` would prove nothing. The
//! mark comes first: it is written beside `lock`, synced and linked into place,
//! before anything else is made. A build makes `deps/` itself or takes one that
//! is empty and this user's ([`take_or_make`]), but for the empty `lost+found`
//! of a new file system; any other without the mark is refused before anything
//! in it changes. The mark goes last, after the
//! removal of all the rest is durable, so a removal that is killed is
//! finished by the next start. For the last step, the removal of the empty
//! directory, the mark moves out to `data_dir/deps.removed`. (A process killed before it has made the mark
//! leaves an empty directory, or one with nothing but the start of the mark,
//! or after a power loss zeros, in [`MARK_TMP`]. The next build takes both; a removal leaves them. Killed
//! before [`MARK_TMP`] goes, it leaves that beside `lock`, as a second name of
//! it or, when another maker was first, as a file of its own; the next build or
//! removal takes away either.)
//!
//! In a marked directory only the names above are removed. Anything else is
//! somebody's and stays, as does everything below a mount.
//!
//! # Where a builder writes
//!
//! All of the above goes by open directories, so that a folder that takes the
//! place of `deps/` or `build/` is not touched. A builder that uses a library
//! which wants a path cannot do so: SQLite makes a path absolute and resolves
//! links by their text, so neither `/proc/self/fd/<n>/` (Linux only) nor a
//! working directory helps. What helps on Linux and macOS alike is that the
//! file is there before the library looks for it: [`BuildInput::new_file`]
//! makes it through the open directory, under a name that is in no other folder,
//! and the library opens it without the right to make one. If the path leads
//! elsewhere by then, there is no such file, and the build fails with nothing
//! written. Once it is open, a swap changes nothing: it is written through its
//! descriptor, and published through the open directory.
//!
//! That holds only for a builder that keeps to it, and makes no second file by
//! path: no journal, WAL or temporary file on disk. What stays open is a program
//! of this user that reads the new name and puts a file of that name into the
//! folder it swaps in: that file would be written to. Such a program can write
//! to the file itself just as well.

use std::cell::Cell;
use std::ffi::{CStr, CString, OsStr};
use std::fs::{DirBuilder, File, OpenOptions};
use std::io::{ErrorKind, Read, Seek, Write};
use std::os::fd::{AsRawFd, FromRawFd, IntoRawFd};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt};
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Condvar, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result, bail, ensure};
use lanternfish_core::{Manifest, SkipRules};
use lanternfish_index::snapshot;
use lanternfish_scm::secfile::Ids;
use lanternfish_server::release_refs::{NameRule, RefClass, classify};
use libc::c_int;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::config::{Config, LogLevel};
use crate::indexer::{FreeSpace, IndexerConfig, backoff, free_bytes, is_format_mismatch};
use crate::log;

/// The record of the graph in use.
pub const CURRENT_FILE: &str = "CURRENT";
/// `CURRENT` while it is written.
const CURRENT_TMP: &str = "CURRENT.tmp";
const LOCK_FILE: &str = "lock";
const OUT_DIR: &str = "build";
/// The content of `lock`: what marks a directory as made by this program.
pub const LOCK_MARK: &[u8] = b"lanternfish dependency graph: lanternfish removes this directory\n";
/// `lock` while it is written.
const MARK_TMP: &str = "lanternfish-mark.tmp";
const MARK_TMP_AT: &CStr = c"lanternfish-mark.tmp";
/// Made by the system in the root of a new file system.
const LOST_FOUND: &str = "lost+found";
const LOST_FOUND_AT: &CStr = c"lost+found";
/// The mark, beside `deps/`, while the empty directory goes.
const REMOVED: &str = "deps.removed";
const REMOVED_AT: &CStr = c"deps.removed";
/// How long a held lock is waited for, a try every [`LOCK_PAUSE`].
const LOCK_WAIT: Duration = Duration::from_secs(1);
const LOCK_PAUSE: Duration = Duration::from_millis(10);
/// How many manifest copies that go under a newer generation are given up
/// before the reading is.
const MANIFEST_TRIES: u32 = 10;
/// A larger `CURRENT` is not one of ours.
const CURRENT_MAX_BYTES: u64 = 16 << 20;

// ------------------------------------------------------------ the builder

/// What bounds a build.
#[derive(Debug, Clone, PartialEq)]
pub struct BuildLimits {
    /// `deps.build_memory_mb`, in bytes: above it a build ends itself.
    pub memory_bytes: u64,
    /// `deps.release_files`: dependency files read in release branches,
    /// per repository.
    pub release_files: u64,
    /// The configured content rules: what is not indexed is not read.
    pub content: SkipRules,
}

/// The input of one build.
#[derive(Debug)]
pub struct BuildInput<'a> {
    /// The manifest copy of the generation the build is for.
    pub manifest: &'a Manifest,
    /// An empty directory for the builder alone, removed after the build. By
    /// the time it is used, the path may lead elsewhere: a file is made with
    /// [`BuildInput::new_file`], or in `out`.
    pub out_dir: &'a Path,
    /// The same directory, open.
    pub out: &'a File,
    pub rule: &'a NameRule,
    pub limits: &'a BuildLimits,
    /// Set when the daemon stops: the builder returns soon after, with an
    /// error. The daemon does not wait long for one that does not.
    pub stop: &'a AtomicBool,
    /// The lock of `deps/`, held while any copy of it is open. A builder
    /// that starts a process hands it a copy ([`File::try_clone`], as its
    /// stdin): if the process outlives the daemon, no other build starts
    /// and nothing is removed beneath it.
    pub lock: &'a File,
}

impl BuildInput<'_> {
    /// A new empty file in `out`, open, and its path, for a library that takes
    /// only a path, as SQLite does. The library must open it as a file that is
    /// there and never make one (`SQLITE_OPEN_READWRITE` without
    /// `SQLITE_OPEN_CREATE`), once, before it writes, and must make no file
    /// beside it (`journal_mode` and `temp_store` `MEMORY`). See "Where a
    /// builder writes" in the [module's documentation](self).
    pub fn new_file(&self) -> Result<(File, PathBuf)> {
        let of = look_in(self.out, self.out_dir)?.id.1;
        let now = SystemTime::now().duration_since(UNIX_EPOCH);
        // A name that no other folder has, by the inode and the time.
        let name = format!("out-{of:x}-{:x}", now.unwrap_or_default().as_nanos());
        let new = libc::O_RDWR | libc::O_CREAT | libc::O_EXCL;
        let p = self.out_dir.join(&name);
        let f = open_at(self.out, &CString::new(name)?, new)
            .with_context(|| format!("creating {}", p.display()))?;
        Ok((f, p))
    }
}

/// Reads the repositories of a manifest and writes a graph.
pub trait GraphBuilder: Send {
    /// Names the format of the finished file. A graph of another format is
    /// not usable and is built again.
    fn format(&self) -> &str;
    /// Build into `out_dir` and return the finished file, a regular file
    /// directly in it. Nothing it started writes any more when it returns.
    fn build(&self, input: &BuildInput<'_>) -> Result<PathBuf>;
}

// -------------------------------------------------------------- the files

/// `CURRENT`: the graph in use and what it was built from.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Current {
    /// `graph-<n>.db`, in the same directory.
    pub file: String,
    /// Byte length of the graph.
    pub len: u64,
    /// BLAKE3 (hex) of the graph.
    pub blake3: String,
    /// [`GraphBuilder::format`].
    pub format: String,
    /// [`input_digest`]: whether the graph is out of date.
    pub input: String,
}

fn graph_name(n: u64) -> String {
    format!("graph-{n}.db")
}

/// `<n>` of a name [`graph_name`] gives, and of no other name.
fn graph_number(name: &str) -> Option<u64> {
    let n = name
        .strip_prefix("graph-")?
        .strip_suffix(".db")?
        .parse()
        .ok()?;
    (graph_name(n) == name).then_some(n)
}

/// The regular file `name` in the open directory `dir`, open to read; `None` if
/// nothing has that name, or something that is no regular file (a link is not
/// followed). Any other error stays one, a refused permission too.
fn regular_at(dir: &File, name: &CStr) -> std::io::Result<Option<File>> {
    let there = |e: &std::io::Error| !matches!(e.raw_os_error(), Some(libc::ENOENT | libc::ELOOP));
    match look_at(dir, name) {
        Ok(l) if l.is_file => {}
        Err(e) if there(&e) => return Err(e),
        _ => return Ok(None),
    }
    match open_at(dir, name, libc::O_RDONLY) {
        Ok(f) => Ok(look_in(&f, name)?.is_file.then_some(f)),
        Err(e) if there(&e) => Err(e),
        Err(_) => Ok(None),
    }
}

/// Length and BLAKE3 (hex) of the rest of `f`; an error once `stop` is set.
fn digest(f: &mut File, name: &CStr, stop: &AtomicBool) -> Result<(u64, String)> {
    let mut hash = blake3::Hasher::new();
    let mut len = 0u64;
    let mut buf = vec![0u8; 1 << 20];
    loop {
        ensure!(!stop.load(Ordering::SeqCst), "stopped");
        let n = sys("read", name, || f.read(&mut buf))?;
        if n == 0 {
            return Ok((len, hash.finalize().to_hex().to_string()));
        }
        hash.update(&buf[..n]);
        len += n as u64;
    }
}

/// The graph in use in `dir` (`data_dir/deps`), or `None`: `dir` is a real
/// directory with the program's mark, and [`current_in`] finds a graph there.
/// The hash is not checked here: whoever opens the graph does that, and the
/// builds once at start.
pub fn read_current(dir: &Path) -> Result<Option<Current>> {
    let at = || format!("reading {}", dir.display());
    let Some(d) = if_there(open_dir(dir)).with_context(at)? else {
        return Ok(None);
    };
    match marked(&d, Ids::current().euid, libc::O_RDONLY).with_context(at)? {
        Some(_) => current_in(&d, dir),
        None => Ok(None),
    }
}

/// The graph in use in the open directory `d`, which is at `dir`.
///
/// There is none (`None`), and what is there may go, when
/// - `CURRENT` or the graph it names is absent: the system says that nothing
///   has the name;
/// - one of them is damaged: it is no regular file; or `CURRENT` was read and is
///   too long, does not parse, or names no `graph-<n>.db`; or the graph has
///   another length than `CURRENT` says.
///
/// Everything else is an error, for it says nothing about the graph: no
/// descriptor or memory left, a disk that fails, a permission refused.
fn current_in(d: &File, dir: &Path) -> Result<Option<Current>> {
    let p = dir.join(CURRENT_FILE);
    let at = || format!("reading {}", p.display());
    let Some(f) = regular_at(d, c"CURRENT").with_context(at)? else {
        return Ok(None);
    };
    let mut text = Vec::new();
    let mut f = f.take(CURRENT_MAX_BYTES + 1);
    sys("read", c"CURRENT", || f.read_to_end(&mut text)).with_context(at)?;
    if text.len() as u64 > CURRENT_MAX_BYTES {
        return Ok(None);
    }
    let Ok(c) = serde_json::from_slice::<Current>(&text) else {
        return Ok(None);
    };
    if graph_number(&c.file).is_none() {
        return Ok(None);
    }
    match look_at(d, &CString::new(c.file.as_str())?) {
        Ok(l) => Ok((l.is_file && l.len == c.len).then_some(c)),
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e).with_context(|| format!("reading {}", dir.join(&c.file).display())),
    }
}

/// Digest of everything a graph depends on: per repository its id, mirror
/// path and object format, the default and the release branches with their
/// commits; and the content rules, the name rule and `release_files`. Any
/// other branch or tag is not in it.
pub fn input_digest(m: &Manifest, rule: &NameRule, limits: &BuildLimits) -> String {
    let mut h = blake3::Hasher::new();
    // Every field with its length, so that no two inputs read the same.
    let mut feed = |b: &[u8]| {
        h.update(&(b.len() as u64).to_le_bytes());
        h.update(b);
    };
    feed(b"lanternfish-deps-input-1");
    feed(limits.content.fingerprint().as_bytes());
    feed(rule.key().as_bytes());
    feed(&limits.release_files.to_le_bytes());
    for r in &m.repos {
        feed(b"repo");
        feed(r.repo_id.as_bytes());
        feed(r.mirror_path.as_os_str().as_encoded_bytes());
        feed(r.hash_algo.as_str().as_bytes());
        for f in &r.refs {
            if let Some(class) = classify(&f.name, &r.default_branch, rule) {
                feed(class.as_str().as_bytes());
                feed(f.name.as_bytes());
                feed(f.commit.as_bytes());
            }
        }
    }
    h.finalize().to_hex().to_string()
}

/// Default and release branches in `m`, for the log.
fn count_refs(m: &Manifest, rule: &NameRule) -> (u64, u64) {
    let (mut default, mut release) = (0, 0);
    for r in &m.repos {
        for f in &r.refs {
            match classify(&f.name, &r.default_branch, rule) {
                Some(RefClass::Default) => default += 1,
                Some(RefClass::Release) => release += 1,
                None => {}
            }
        }
    }
    (default, release)
}

/// Create `dir` for this user alone, if there is nothing.
fn create_dir(dir: &Path) -> Result<()> {
    match sys("mkdir", dir, || DirBuilder::new().mode(0o700).create(dir)) {
        Err(e) if e.kind() != ErrorKind::AlreadyExists => {
            Err(e).with_context(|| format!("creating {}", dir.display()))
        }
        _ => Ok(()),
    }
}

/// `deps/`, marked as the program's, with its lock held until this is
/// dropped.
#[derive(Debug)]
struct Held {
    dir: File,
    lock: File,
}

/// What shows of a name without opening it.
#[derive(Debug, Clone, Copy)]
struct Look {
    /// Device and inode: no two files have the same while one of them is open.
    id: (u64, u64),
    is_file: bool,
    is_dir: bool,
    uid: u32,
    /// How many names it has.
    names: u64,
    len: u64,
    /// Its bytes on disk, in units of 512.
    blocks: u64,
}

impl From<std::fs::Metadata> for Look {
    fn from(m: std::fs::Metadata) -> Look {
        Look {
            id: (m.dev(), m.ino()),
            is_file: m.is_file(),
            is_dir: m.is_dir(),
            uid: m.uid(),
            names: m.nlink(),
            len: m.len(),
            blocks: m.blocks(),
        }
    }
}

/// `r`, or `None` where the error says what is there: nothing, or something
/// that this user does not get open as what it was taken for. Any other error
/// (no descriptor left, a failing disk) says nothing about it and stays one.
fn if_there<T>(r: std::io::Result<T>) -> std::io::Result<Option<T>> {
    use libc::{EACCES, EISDIR, ELOOP, ENOENT, ENOTDIR, ENXIO, EPERM};
    const THERE: [c_int; 7] = [ENOENT, ENOTDIR, ELOOP, EACCES, EPERM, ENXIO, EISDIR];
    match r {
        Ok(t) => Ok(Some(t)),
        Err(e) if e.raw_os_error().is_some_and(|n| THERE.contains(&n)) => Ok(None),
        Err(e) => Err(e),
    }
}

/// What `open` opens where `look` was, if both that and the open file are what
/// `fits`. By all that shows without it first: to open a FIFO or a device can
/// have an effect, and most files of others are not even opened. What takes the
/// name between the two is opened without waiting for anybody ([`open_at`]) and
/// judged again before it is read.
fn open_if(
    look: std::io::Result<Look>,
    name: &(impl NameOf + ?Sized),
    fits: impl Fn(&Look) -> bool,
    open: impl FnOnce() -> std::io::Result<File>,
) -> std::io::Result<Option<File>> {
    if !if_there(look)?.is_some_and(|l| fits(&l)) {
        return Ok(None);
    }
    let Some(f) = if_there(open())? else {
        return Ok(None);
    };
    Ok(fits(&look_in(&f, name)?).then_some(f))
}

/// The `lock` in the open directory `d` if it carries the mark of this user
/// (`euid`).
fn marked(d: &File, euid: u32, flags: c_int) -> std::io::Result<Option<File>> {
    let open = || open_at(d, c"lock", flags | NO_ATIME);
    open_mark(look_at(d, c"lock"), c"lock", euid, open)
}

/// What `open` opens where `look` was, if it is a regular file of `euid` that
/// holds just the mark. (One of this user with the length of the mark is read,
/// which changes its access time where there is no [`NO_ATIME`].)
fn open_mark(
    look: std::io::Result<Look>,
    name: &(impl NameOf + ?Sized),
    euid: u32,
    open: impl FnOnce() -> std::io::Result<File>,
) -> std::io::Result<Option<File>> {
    let len = LOCK_MARK.len() as u64;
    let fits = |l: &Look| l.is_file && l.uid == euid && l.len == len;
    let Some(f) = open_if(look, name, fits, open)? else {
        return Ok(None);
    };
    Ok((start_of(&f, name)? == LOCK_MARK).then_some(f))
}

/// The first bytes of `f`, one more than the mark has at most.
fn start_of(f: &File, name: &(impl NameOf + ?Sized)) -> std::io::Result<Vec<u8>> {
    let mut text = Vec::new();
    let mut f = f;
    sys("rewind", name, || f.rewind())?;
    let mut f = f.take(LOCK_MARK.len() as u64 + 1);
    sys("read", name, || f.read_to_end(&mut text))?;
    Ok(text)
}

/// Take `opened`, which is at `dir`, if it is this user's and carries the mark;
/// `None` if not: then it is not the program's.
fn take(
    opened: std::io::Result<File>,
    dir: &Path,
    euid: u32,
    stop: &AtomicBool,
) -> Result<Option<Held>> {
    let at = || format!("opening {}", dir.display());
    let Some(d) = if_there(opened).with_context(at)? else {
        return Ok(None);
    };
    if look_in(&d, dir).with_context(at)?.uid != euid {
        return Ok(None);
    }
    let lock = lock_marked(&d, dir, euid, stop)?;
    Ok(lock.map(|lock| Held { dir: d, lock }))
}

/// The lock of the open directory `d`, which is at `dir`, held; `None`
/// without the mark. However often the file changes meanwhile, it takes
/// [`LOCK_WAIT`] in all.
fn lock_marked(d: &File, dir: &Path, euid: u32, stop: &AtomicBool) -> Result<Option<File>> {
    let p = dir.join(LOCK_FILE);
    let at = || format!("reading {}", p.display());
    let wait = Wait::new(stop);
    while let Some(lock) = marked(d, euid, libc::O_RDWR).with_context(at)? {
        hold(&lock, &p, &wait)?;
        step("look again at", &p);
        // Whoever held it may have removed it: then it guards nothing.
        if is_at(d, c"lock", &lock).with_context(at)? {
            return Ok(Some(lock));
        }
        drop(lock);
        wait.pause(&p, "is replaced by another file again and again")?;
    }
    Ok(None)
}

/// A wait of [`LOCK_WAIT`] at most, which a stop ends.
struct Wait<'a> {
    started: Instant,
    stop: &'a AtomicBool,
}

impl Wait<'_> {
    fn new(stop: &AtomicBool) -> Wait<'_> {
        let started = Instant::now();
        Wait { started, stop }
    }

    /// Sleep until the next try, or the error that `p` `is` so, when there is
    /// to be none.
    fn pause(&self, p: &Path, is: &str) -> Result<()> {
        let p_is = || format!("{} {is}", p.display());
        ensure!(
            !self.stop.load(Ordering::SeqCst),
            "{} (not waited for: lanternfish stops)",
            p_is()
        );
        ensure!(self.started.elapsed() < LOCK_WAIT, p_is());
        step("wait for", p);
        std::thread::sleep(LOCK_PAUSE);
        Ok(())
    }
}

/// Lock `f`, which is at `p`. A lock that stays held is refused: a builder may
/// still write there.
///
/// It is waited for only briefly, until `stop` at most, for this: a child that
/// another thread of this process forks has a copy of every open file, and
/// with it the lock, until its exec closes them.
fn hold(f: &File, p: &Path, wait: &Wait<'_>) -> Result<()> {
    loop {
        match try_lock(f, p) {
            Ok(()) => return Ok(()),
            Err(std::fs::TryLockError::WouldBlock) => {
                wait.pause(p, "is held: another build is running")?;
            }
            Err(std::fs::TryLockError::Error(e)) => {
                return Err(e).with_context(|| format!("locking {}", p.display()));
            }
        }
    }
}

fn try_lock(f: &File, p: &Path) -> Result<(), std::fs::TryLockError> {
    let r = sys("lock", p, || match f.try_lock() {
        Err(std::fs::TryLockError::Error(e)) => Err(e),
        r => Ok(r),
    });
    r.unwrap_or_else(|e| Err(std::fs::TryLockError::Error(e)))
}

/// Whether `name` in the open directory `dir` is the open file `f`. Opens
/// nothing. Not if nothing has the name; any other error stays one.
fn is_at(dir: &File, name: &CStr, f: &File) -> std::io::Result<bool> {
    let id = look_in(f, name)?.id;
    match look_at(dir, name) {
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(false),
        l => Ok(l?.id == id),
    }
}

/// Take away [`MARK_TMP`] beside the lock if a kill in [`take_or_make`] left
/// it: the second name of the lock, or the [`begun`] mark of a maker that came
/// second. One whose maker still runs is locked, and stays; so does any other
/// file of that name.
fn end_mark(held: &Held, dir: &Path, euid: u32, stop: &AtomicBool) -> Result<()> {
    let tmp = dir.join(MARK_TMP);
    let at = || format!("reading {}", tmp.display());
    if is_at(&held.dir, MARK_TMP_AT, &held.lock).with_context(at)? {
        remove_tmp(&held.dir, &tmp, &held.lock)?;
    } else if let Some(f) = begun(&held.dir, euid).with_context(at)?
        && hold(&f, &tmp, &Wait::new(stop)).is_ok()
        && is_begun(&f, euid).with_context(at)?
    {
        remove_tmp(&held.dir, &tmp, &f)?;
    }
    Ok(())
}

/// Remove the name [`MARK_TMP`] in the open directory `d`, which is at `tmp`,
/// if it still is the open file `f`; whether it was.
///
/// No call removes the name of an open file, so between the look and the
/// removal another file could take the name, and would lose it. No lanternfish
/// does that: a maker takes this name only when it is free, and gives it up or
/// takes it from another only with the lock of the file, which the caller
/// holds. Nobody but this user and root can: the caller has made the directory
/// private. So it takes another program of this user that moves a file to
/// just this name in just this moment.
fn remove_tmp(d: &File, tmp: &Path, f: &File) -> Result<bool> {
    let what = || format!("removing {}", tmp.display());
    step("remove", tmp);
    let is_there = is_at(d, MARK_TMP_AT, f).with_context(what)?;
    if is_there {
        unlink_at(d, MARK_TMP_AT, 0).with_context(what)?;
    }
    Ok(is_there)
}

/// [`take`] for a build. Without the mark, `dir` is taken only if there is
/// nothing (it is made) or if it is a directory of this user (`euid`) that is
/// empty, or as a kill in here left it; a [`LOST_FOUND`] of the system does not
/// count. Any other is refused, unchanged.
///
/// The mark is locked before it gets the name `lock`, and never replaces a file
/// of that name: of two makers at once, one is refused. Whichever is killed,
/// and wherever: what stays is the lock, with or without a [`MARK_TMP`] that
/// [`end_mark`] takes away, or that alone, or nothing.
///
/// Everything is looked at and made through the one open directory, so what
/// was checked is what is written to.
fn take_or_make(dir: &Path, euid: u32, stop: &AtomicBool) -> Result<Held> {
    let not_ours = |why: String| {
        format!(
            "{} was not made by lanternfish: {why}; it is left as it is, and no graph is built: \
             move it away, or correct data_dir",
            dir.display()
        )
    };
    step("make", dir);
    create_dir(dir)?;
    let opened = if_there(open_dir(dir)).with_context(|| format!("opening {}", dir.display()))?;
    let d = opened.with_context(|| {
        not_ours("it is no directory that can be opened (a link is not followed)".into())
    })?;
    let uid = look_in(&d, dir)?.uid;
    ensure!(uid == euid, not_ours(format!("it belongs to user {uid}")));
    if let Some(lock) = lock_marked(&d, dir, euid, stop)? {
        let held = Held { dir: d, lock };
        private(&held.dir, dir)?;
        end_mark(&held, dir, euid, stop)?;
        return Ok(held);
    }
    let mut names =
        names_in(&d, 3, NO_ATIME).with_context(|| format!("listing {}", dir.display()))?;
    if is_lost_found(&d, 0) {
        names.retain(|n| n.to_bytes() != LOST_FOUND.as_bytes());
    }
    let begun = match &names[..] {
        [n] if n.as_c_str() == MARK_TMP_AT => {
            begun(&d, euid).with_context(|| format!("reading {}", dir.join(MARK_TMP).display()))?
        }
        _ => None,
    };
    if let Some(n) = names.first().filter(|_| begun.is_none()) {
        let n = n.to_string_lossy();
        bail!(not_ours(format!(
            "it holds {n} and no lock file of lanternfish"
        )));
    }
    let tmp = dir.join(MARK_TMP);
    let wait = Wait::new(stop);
    let replaced = || format!("{} was replaced meanwhile", tmp.display());
    let still = |f: &File| -> Result<()> {
        ensure!(
            is_at(&d, MARK_TMP_AT, f).with_context(replaced)?,
            replaced()
        );
        Ok(())
    };
    // Held by a maker from its start to its end: what is free, a kill left.
    if let Some(f) = &begun {
        hold(f, &tmp, &wait)?;
        // Its maker may have gone on until now.
        ensure!(is_begun(f, euid).with_context(replaced)?, replaced());
        still(f)?;
    }
    private(&d, dir).map_err(|e| no_modes(e, dir))?;
    if let Some(f) = &begun {
        ensure!(remove_tmp(&d, &tmp, f)?, replaced());
    }
    step("create", &tmp);
    // A new file or none: whatever is there by now is not written to.
    let new = libc::O_RDWR | libc::O_CREAT | libc::O_EXCL;
    let mut f =
        open_at(&d, MARK_TMP_AT, new).with_context(|| format!("creating {}", tmp.display()))?;
    step("lock", &tmp);
    // Another maker may have taken it for one that a kill left.
    // Then it has no name any more, which the look before the link finds.
    hold(&f, &tmp, &wait)?;
    step("write", &tmp);
    sys("write", &*tmp, || f.write_all(LOCK_MARK))
        .with_context(|| format!("writing {}", tmp.display()))?;
    sync_open(&f, &tmp)?;
    let to = dir.join(LOCK_FILE);
    step("link to", &to);
    still(&f)?;
    // As in [`remove_tmp`], a file could take the name just now. It would get
    // `lock` for a second name, which changes nothing in it, and is told from
    // the mark by the look below. That name then stays: whose it is by now,
    // nobody can prove.
    step("link now", &to);
    let linked = link_at(&d, MARK_TMP_AT, c"lock");
    let placed = is_at(&d, c"lock", &f).with_context(|| format!("reading {}", to.display()))?;
    // If it is another file by now, it stays.
    remove_tmp(&d, &tmp, &f)?;
    if !placed {
        linked.map_err(|e| not_linked(e, dir))?;
        bail!("{} is not the file that lanternfish made", to.display());
    }
    sync_open(&d, dir)?;
    Ok(Held { dir: d, lock: f })
}

/// How a file system refuses what it does not have.
const HAS_NOT: [c_int; 4] = [libc::EPERM, libc::EOPNOTSUPP, libc::ENOTSUP, libc::ENOSYS];

/// Why the mode of `dir`, which is this user's, could not be set. A file system
/// without hard links often has no modes either, and is found out here, before
/// the mark is linked. The operator guide has these words.
fn no_modes(e: anyhow::Error, dir: &Path) -> anyhow::Error {
    let errno = e.downcast_ref().and_then(std::io::Error::raw_os_error);
    if !errno.is_some_and(|n| HAS_NOT.contains(&n)) {
        return e;
    }
    e.context(format!(
        "the file system of {} keeps no modes, or refuses to set one (FAT, which has no hard \
         links either, is such a one): no graph is built there, and searches go on without it",
        dir.display()
    ))
}

/// Why the mark got no name in `dir`. The operator guide has these words.
fn not_linked(e: std::io::Error, dir: &Path) -> anyhow::Error {
    let why = match e.raw_os_error() {
        // The last is of those with a limit of one name.
        Some(n) if HAS_NOT.contains(&n) || n == libc::EMLINK => format!(
            "the file system of {} has no hard links, or refuses them: no graph is built there, \
             and searches go on without it",
            dir.display()
        ),
        _ => format!("moving {} into place", dir.join(LOCK_FILE).display()),
    };
    anyhow::Error::from(e).context(why)
}

/// [`MARK_TMP`] in the open directory `dir`, if it [`is_begun`]. Nothing else
/// of that name is opened.
fn begun(dir: &File, euid: u32) -> std::io::Result<Option<File>> {
    let open = || open_at(dir, MARK_TMP_AT, libc::O_RDWR | NO_ATIME);
    let look = look_at(dir, MARK_TMP_AT);
    let f = open_if(look, MARK_TMP_AT, |l| may_be_begun(l, euid), open)?;
    Ok(match f {
        Some(f) if is_begun(&f, euid)? => Some(f),
        _ => None,
    })
}

/// Whether `f` is what a kill in [`take_or_make`] leaves: a file of this user,
/// with no other name, that holds the start of the mark or nothing. Or, no
/// longer than the mark, only zeros: after a power loss the length of a file can
/// be on disk without its text.
fn is_begun(f: &File, euid: u32) -> std::io::Result<bool> {
    if !may_be_begun(&look_in(f, MARK_TMP_AT)?, euid) {
        return Ok(false);
    }
    let text = start_of(f, MARK_TMP_AT)?;
    Ok(LOCK_MARK.starts_with(&text) || text.iter().all(|b| *b == 0))
}

fn may_be_begun(l: &Look, euid: u32) -> bool {
    l.is_file && l.uid == euid && l.names == 1 && l.len <= LOCK_MARK.len() as u64
}

/// Whether the open directory `dir` holds an empty [`LOST_FOUND`] directory of
/// the system's user `root`. That user alone may list it as a rule; one that
/// this user may not look into counts as empty, for nothing ever changes it.
fn is_lost_found(dir: &File, root: u32) -> bool {
    let list = || names_in(&open_at(dir, LOST_FOUND_AT, DIRECTORY)?, 1, 0);
    look_at(dir, LOST_FOUND_AT).is_ok_and(|l| l.is_dir && l.uid == root)
        && match list() {
            Ok(below) => below.is_empty(),
            Err(e) => e.kind() == ErrorKind::PermissionDenied,
        }
}

/// To open a directory and nothing else.
const DIRECTORY: c_int = libc::O_RDONLY | libc::O_DIRECTORY;

/// Looking at what may be somebody else's changes no time stamp. (Linux
/// allows it to the owner only; macOS has no such flag.)
#[cfg(target_os = "linux")]
const NO_ATIME: c_int = libc::O_NOATIME;
#[cfg(not(target_os = "linux"))]
const NO_ATIME: c_int = 0;

/// Names in the open directory `dir`: none if it is empty, and no more than
/// `most`. An error is never taken for the end of the list.
fn names_in(dir: &File, most: usize, flags: c_int) -> std::io::Result<Vec<CString>> {
    list_in(dir, most, flags, &AtomicBool::new(false))
}

/// All names in the open directory `dir`; an error once `stop` is set.
fn all_names_in(dir: &File, stop: &AtomicBool) -> std::io::Result<Vec<CString>> {
    list_in(dir, usize::MAX, 0, stop)
}

fn list_in(
    dir: &File,
    most: usize,
    flags: c_int,
    stop: &AtomicBool,
) -> std::io::Result<Vec<CString>> {
    // Opened again: the list has a position of its own.
    let list = open_at(dir, c".", DIRECTORY | flags)?;
    sys("list", c".", || read_names(list, most, stop))
}

fn read_names(list: File, most: usize, stop: &AtomicBool) -> std::io::Result<Vec<CString>> {
    let mut names = Vec::new();
    // SAFETY: the stream owns the descriptor that `into_raw_fd` gives up, or
    // it is closed here; it is used by this thread alone and closed once. An
    // entry is read before the next call that may overwrite it, and its name
    // ends in a NUL. errno is this thread's own.
    #[allow(unsafe_code)]
    unsafe {
        let fd = list.into_raw_fd();
        let stream = libc::fdopendir(fd);
        if stream.is_null() {
            let e = std::io::Error::last_os_error();
            libc::close(fd);
            return Err(e);
        }
        let mut end = Ok(());
        while names.len() < most {
            if stop.load(Ordering::SeqCst) {
                end = Err(std::io::Error::other("stopped"));
                break;
            }
            #[cfg(target_os = "linux")]
            let errno = libc::__errno_location();
            #[cfg(not(target_os = "linux"))]
            let errno = libc::__error();
            *errno = 0;
            let entry = libc::readdir(stream);
            if entry.is_null() {
                if *errno != 0 {
                    end = Err(std::io::Error::from_raw_os_error(*errno));
                }
                break;
            }
            let name = CStr::from_ptr((*entry).d_name.as_ptr());
            if name != c"." && name != c".." {
                names.push(name.to_owned());
            }
        }
        libc::closedir(stream);
        end.map(|()| names)
    }
}

/// What the open file `f`, which was opened as `name`, is.
fn look_in(f: &File, name: &(impl NameOf + ?Sized)) -> std::io::Result<Look> {
    sys("look in", name, || f.metadata()).map(Look::from)
}

/// What `p` is. A link is not followed.
fn look(p: &Path) -> std::io::Result<Look> {
    sys("look at", p, || std::fs::symlink_metadata(p)).map(Look::from)
}

/// What `name` in the open directory `dir` is. A link is not followed.
fn look_at(dir: &File, name: &CStr) -> std::io::Result<Look> {
    // SAFETY: `dir` is open, `name` ends in a NUL, and zeros are a `stat`,
    // which the call only writes to.
    #[allow(unsafe_code)]
    let st = unsafe {
        let mut st = std::mem::zeroed::<libc::stat>();
        let nofollow = libc::AT_SYMLINK_NOFOLLOW;
        sys("look at", name, || {
            let d = dir.as_raw_fd();
            io(libc::fstatat(d, name.as_ptr(), &mut st, nofollow))
        })?;
        st
    };
    // The types differ between Linux and macOS; the casts are those of the
    // standard library's `MetadataExt`.
    #[allow(clippy::unnecessary_cast)]
    Ok(Look {
        id: (st.st_dev as u64, st.st_ino as u64),
        is_file: st.st_mode & libc::S_IFMT == libc::S_IFREG,
        is_dir: st.st_mode & libc::S_IFMT == libc::S_IFDIR,
        uid: st.st_uid,
        names: st.st_nlink as u64,
        len: st.st_size as u64,
        blocks: st.st_blocks as u64,
    })
}

/// Open `name` in the open directory `dir`; a file it makes is for this user
/// alone. A link in its place is refused, a FIFO does not hold the caller, and
/// a terminal does not become the program's.
fn open_at(dir: &File, name: &CStr, flags: c_int) -> std::io::Result<File> {
    let flags = flags | libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_NOCTTY | libc::O_CLOEXEC;
    // SAFETY: `dir` is open and `name` ends in a NUL; the new descriptor is
    // owned by nobody else.
    #[allow(unsafe_code)]
    sys("open", name, || unsafe {
        let fd = libc::openat(dir.as_raw_fd(), name.as_ptr(), flags, 0o600);
        io(fd).map(|()| File::from_raw_fd(fd))
    })
}

/// Make the directory `name` in the open directory `dir`, for this user alone,
/// and open it.
fn make_dir_at(dir: &File, name: &CStr) -> std::io::Result<File> {
    // SAFETY: `dir` is open and `name` ends in a NUL.
    #[allow(unsafe_code)]
    sys("mkdir", name, || {
        io(unsafe { libc::mkdirat(dir.as_raw_fd(), name.as_ptr(), 0o700) })
    })?;
    open_at(dir, name, DIRECTORY)
}

/// Remove `name` from the open directory `dir`; with `AT_REMOVEDIR`, an
/// empty directory. A link is not followed.
fn unlink_at(dir: &File, name: &CStr, flags: c_int) -> std::io::Result<()> {
    // SAFETY: `dir` is open and `name` ends in a NUL.
    #[allow(unsafe_code)]
    sys("unlink", name, || {
        io(unsafe { libc::unlinkat(dir.as_raw_fd(), name.as_ptr(), flags) })
    })
}

/// Let this user, and no other, list and change the directory `name` in
/// `dir`. A link is not followed. A failure shows in what is done next.
fn private_at(dir: &File, name: &CStr) {
    let nofollow = libc::AT_SYMLINK_NOFOLLOW;
    // SAFETY: `dir` is open and `name` ends in a NUL.
    #[allow(unsafe_code)]
    let _ = sys("chmod", name, || {
        io(unsafe { libc::fchmodat(dir.as_raw_fd(), name.as_ptr(), 0o700, nofollow) })
    });
}

/// Give the file `from` in the open directory `dir` the second name `to`
/// there. What has that name already is not replaced.
fn link_at(dir: &File, from: &CStr, to: &CStr) -> std::io::Result<()> {
    let d = dir.as_raw_fd();
    // SAFETY: `dir` is open and both names end in a NUL.
    #[allow(unsafe_code)]
    sys("link", to, || {
        io(unsafe { libc::linkat(d, from.as_ptr(), d, to.as_ptr(), 0) })
    })
}

fn io(r: c_int) -> std::io::Result<()> {
    match r {
        -1 => Err(std::io::Error::last_os_error()),
        _ => Ok(()),
    }
}

/// The directory `p`, open. A link in its place is refused.
fn open_dir(p: &Path) -> std::io::Result<File> {
    let mut o = OpenOptions::new();
    o.read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_DIRECTORY);
    sys("open", p, || o.open(p))
}

/// How many of the deepest folders of a [`Walk`] are open.
const OPEN_LAST: usize = 8;
/// How many more are, at most: places to start from on the way back up.
const OPEN_HALVES: usize = 16;

/// A way down through the folders below an open directory and up again, with no
/// recursion and at most [`OPEN_LAST`] + [`OPEN_HALVES`] of them open, however
/// deep it goes.
///
/// It never goes by a path, nor by `..`: that leads to wherever a folder was
/// moved. A folder that was closed on the way down is opened again from one
/// above it that is still open (`top` always is), name by name, no link
/// followed; and each must be the same as before, or it is not gone into. So
/// what a folder is swapped for is never entered in its place.
struct Walk<'a> {
    top: &'a File,
    /// Where the deepest folder is, for errors only.
    at: PathBuf,
    levels: Vec<Level>,
    stop: &'a AtomicBool,
}

/// One folder on the way.
struct Level {
    /// In the folder above.
    name: CString,
    /// [`Look::id`]
    id: (u64, u64),
    dir: Option<File>,
    /// The names in it that are still to be seen.
    rest: std::vec::IntoIter<CString>,
    /// Something in it could not be done.
    failed: bool,
}

impl<'a> Walk<'a> {
    /// From the open directory `top`, which is at `at`.
    fn new(top: &'a File, at: &Path, stop: &'a AtomicBool) -> Walk<'a> {
        Walk {
            top,
            at: at.to_path_buf(),
            levels: Vec::new(),
            stop,
        }
    }

    fn path_of(&self, name: &CStr) -> PathBuf {
        self.at.join(OsStr::from_bytes(name.to_bytes()))
    }

    /// The deepest folder, open. If it cannot be opened again, the walk is back
    /// in the last folder above that can, and the rest below that is left out.
    fn dir(&mut self) -> Result<&File> {
        let Some(last) = self.levels.len().checked_sub(1) else {
            return Ok(self.top);
        };
        if self.levels[last].dir.is_none() {
            self.open_again(last)?;
        }
        self.levels[last].dir.as_ref().context("not open")
    }

    /// Open the folder `last` again. The one halfway stays open too: then the
    /// way back up from a depth of n opens about n log n folders, not n². With
    /// too many of those, of ways down that were left since, it starts anew.
    fn open_again(&mut self, last: usize) -> Result<()> {
        if self.levels.iter().filter(|l| l.dir.is_some()).count() >= OPEN_HALVES {
            self.levels.iter_mut().for_each(|l| l.dir = None);
        }
        let above = self.levels[..last].iter().rposition(|l| l.dir.is_some());
        let first = above.map_or(0, |i| i + 1);
        let half = first + (last - first) / 2;
        for i in first..=last {
            match self.open_level(i) {
                Ok(d) => self.levels[i].dir = Some(d),
                Err(e) => {
                    let name = self.levels[i].name.clone();
                    for _ in self.levels.drain(i..) {
                        self.at.pop();
                    }
                    let p = self.path_of(&name);
                    return Err(e).with_context(|| format!("opening {} again", p.display()));
                }
            }
            if let Some(out) = i.checked_sub(OPEN_LAST)
                && out >= first
                && out != half
            {
                self.levels[out].dir = None;
            }
        }
        Ok(())
    }

    fn open_level(&self, i: usize) -> Result<File> {
        go_on(self.stop)?;
        let above = match i.checked_sub(1) {
            Some(i) => self.levels[i].dir.as_ref().context("not open")?,
            None => self.top,
        };
        let l = &self.levels[i];
        let d = open_at(above, &l.name, DIRECTORY)?;
        ensure!(
            look_in(&d, l.name.as_c_str())?.id == l.id,
            "it was replaced meanwhile"
        );
        Ok(d)
    }

    /// Go into the folder `name` of the deepest one, open as `dir`.
    fn enter(&mut self, name: CString, dir: File) -> Result<()> {
        let at = || format!("listing {}", self.path_of(&name).display());
        let id = look_in(&dir, name.as_c_str()).with_context(at)?.id;
        let rest = all_names_in(&dir, self.stop).with_context(at)?.into_iter();
        self.at.push(OsStr::from_bytes(name.to_bytes()));
        self.levels.push(Level {
            name,
            id,
            dir: Some(dir),
            rest,
            failed: false,
        });
        if let Some(out) = self.levels.len().checked_sub(1 + OPEN_LAST) {
            self.levels[out].dir = None;
        }
        Ok(())
    }

    /// The next name in the deepest folder.
    fn next(&mut self) -> Option<CString> {
        self.levels.last_mut()?.rest.next()
    }

    /// Go back up from the deepest folder: its name, and whether all in it could
    /// be done. `None` at the top.
    fn leave(&mut self) -> Option<(CString, bool)> {
        let l = self.levels.pop()?;
        self.at.pop();
        Some((l.name, !l.failed))
    }

    /// Something in the deepest folder could not be done.
    fn fail(&mut self) {
        if let Some(l) = self.levels.last_mut() {
            l.failed = true;
        }
    }
}

/// An error once `stop` is set.
fn go_on(stop: &AtomicBool) -> Result<()> {
    ensure!(
        !stop.load(Ordering::SeqCst),
        "lanternfish stops: the next start goes on with it"
    );
    Ok(())
}

/// Remove `p`, an entry of the open directory `dir`, whatever it is; a link
/// itself, never what it names, and nothing below a mount point. Goes on
/// past what cannot be removed and gives the first error. Nothing there is
/// fine. A `stop` ends it before the next entry: what is gone by then is gone,
/// and the next removal takes the rest.
///
/// Every list and every removal is relative to an open directory, so a
/// directory swapped for another or for a link meanwhile leads nowhere else
/// ([`Walk`]).
fn remove_at(dir: &File, p: &Path, stop: &AtomicBool) -> Result<()> {
    let mut walk = Walk::new(dir, p.parent().unwrap_or(p), stop);
    let mut start = Some(last_name(p)?);
    let mut first = Ok(());
    loop {
        go_on(stop)?;
        let done = match start.take().or_else(|| walk.next()) {
            Some(name) => remove_or_enter(&mut walk, name),
            None => match walk.leave() {
                Some((name, true)) => remove_emptied(&mut walk, &name),
                // Told already; it keeps the folder above, too.
                Some((_, false)) => {
                    walk.fail();
                    Ok(())
                }
                None => return first,
            },
        };
        if done.is_err() {
            walk.fail();
            first = first.and(done);
        }
    }
}

/// Remove `name` from the deepest folder of `walk`, or go into it if it is a
/// directory with something in it.
fn remove_or_enter(walk: &mut Walk<'_>, name: CString) -> Result<()> {
    step("remove", Path::new(OsStr::from_bytes(name.to_bytes())));
    let dir = walk.dir()?;
    let r = match unlink_at(dir, &name, 0) {
        // How Linux and macOS refuse a directory.
        Err(e) if matches!(e.raw_os_error(), Some(libc::EISDIR | libc::EPERM)) => {
            match unlink_at(dir, &name, libc::AT_REMOVEDIR) {
                Err(d) if d.kind() == ErrorKind::NotADirectory => Err(e),
                r => r,
            }
        }
        r => r,
    };
    if !r
        .as_ref()
        .is_err_and(|e| e.kind() == ErrorKind::DirectoryNotEmpty)
    {
        return removed(r, || walk.path_of(&name));
    }
    private_at(dir, &name);
    let sub = open_at(dir, &name, DIRECTORY)
        .with_context(|| format!("opening {}", walk.path_of(&name).display()))?;
    walk.enter(name, sub)
}

/// Remove the directory `name`, which [`Walk::leave`] left empty.
fn remove_emptied(walk: &mut Walk<'_>, name: &CStr) -> Result<()> {
    let r = unlink_at(walk.dir()?, name, libc::AT_REMOVEDIR);
    removed(r, || walk.path_of(name))
}

/// What the removal `r` of `p` says.
fn removed(r: std::io::Result<()>, p: impl Fn() -> PathBuf) -> Result<()> {
    match r {
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(()),
        // The kernel says so of a mount point before it looks into it.
        Err(e) if e.kind() == ErrorKind::ResourceBusy => {
            Err(e).with_context(|| format!("{} is a mount point: unmount it", p().display()))
        }
        r => r.with_context(|| format!("removing {}", p().display())),
    }
}

/// The last part of `p`, for a call relative to the open directory it is in.
fn last_name(p: &Path) -> Result<CString> {
    Ok(CString::new(p.file_name().context("no name")?.as_bytes())?)
}

/// The entries of the open directory `d`, which is at `dir`, that the program
/// makes there, by name, less those that `stays` keeps; and the names of all
/// others, but for a [`LOST_FOUND`] of the system.
fn entries(
    d: &File,
    dir: &Path,
    stays: &dyn Fn(&str) -> bool,
) -> Result<(Vec<PathBuf>, Vec<String>)> {
    let (mut ours, mut others) = (Vec::new(), Vec::new());
    let names = names_in(d, usize::MAX, 0);
    for name in names.with_context(|| format!("listing {}", dir.display()))? {
        let name = name.to_string_lossy();
        if !([LOCK_FILE, CURRENT_FILE, CURRENT_TMP, OUT_DIR].contains(&&*name)
            || graph_number(&name).is_some())
        {
            if name != LOST_FOUND || !is_lost_found(d, 0) {
                others.push(name.into_owned());
            }
        } else if !stays(&name) {
            ours.push(dir.join(&*name));
        }
    }
    Ok((ours, others))
}

/// What stays in `deps/` while the graph `cur` is in use.
fn kept(cur: Option<&Current>) -> impl Fn(&str) -> bool {
    move |name| name == LOCK_FILE || cur.is_some_and(|c| name == CURRENT_FILE || name == c.file)
}

/// All but what a build needs only while it runs.
fn no_scratch(name: &str) -> bool {
    ![OUT_DIR, CURRENT_TMP].contains(&name)
}

/// Remove what the program makes in `dir`, which is `held`, less what `stays`;
/// one error names all that could not be removed. Gives the names of what is
/// not the program's. An error once `stop` is set ([`remove_at`]).
fn clear(
    held: &Held,
    dir: &Path,
    stays: &dyn Fn(&str) -> bool,
    stop: &AtomicBool,
) -> Result<Vec<String>> {
    let (ours, others) = entries(&held.dir, dir, stays)?;
    let mut failed = Vec::new();
    for p in &ours {
        let done = remove_at(&held.dir, p, stop);
        go_on(stop)?;
        failed.extend(done.err().map(|e| format!("{e:#}")));
    }
    ensure!(failed.is_empty(), "{}", failed.join("; "));
    Ok(others)
}

/// Where the mark is while the empty directory goes.
fn removed_mark(dir: &Path) -> PathBuf {
    dir.with_file_name(REMOVED)
}

/// The directory that `dir` is in, `data_dir`, open; `None` if there is none.
/// A removal goes by it to its end, so that a `data_dir` that takes the place
/// of this one meanwhile loses nothing. (It may be named by a link.)
fn data_dir(dir: &Path) -> std::io::Result<Option<File>> {
    let p = dir.parent().unwrap_or(dir);
    let mut o = OpenOptions::new();
    o.read(true).custom_flags(libc::O_DIRECTORY);
    if_there(sys("open", p, || o.open(p)))
}

/// The mark at [`REMOVED`] in `data`, if it is one.
fn open_removed(data: &File, euid: u32) -> std::io::Result<Option<File>> {
    let open = || open_at(data, REMOVED_AT, libc::O_RDONLY | NO_ATIME);
    open_mark(look_at(data, REMOVED_AT), REMOVED_AT, euid, open)
}

/// Whether [`remove_dir`] has anything to do in `dir`. Yes if that cannot be
/// told: then it says why.
pub(crate) fn is_left(dir: &Path) -> bool {
    let euid = Ids::current().euid;
    let is_marked = || -> std::io::Result<bool> {
        Ok(match if_there(open_dir(dir))? {
            Some(d) => marked(&d, euid, libc::O_RDONLY)?.is_some(),
            None => false,
        })
    };
    let is_moved = || -> std::io::Result<bool> {
        Ok(match data_dir(dir)? {
            Some(data) => open_removed(&data, euid)?.is_some(),
            None => false,
        })
    };
    is_marked().unwrap_or(true) || is_moved().unwrap_or(true)
}

/// Remove `dir` (`data_dir/deps`) durably, if it carries the program's
/// mark: what the program makes in it, the mark, and then the directory.
/// What else is in it stays and is named in the log; a mount point stays,
/// empty. Refused while a builder holds the lock. A `stop` ends it between two
/// entries; the mark is there then, by which the next start goes on.
pub(crate) fn remove_dir(dir: &Path, stop: &AtomicBool) -> Result<()> {
    let Some(data) =
        data_dir(dir).with_context(|| format!("opening the parent of {}", dir.display()))?
    else {
        return Ok(());
    };
    end_removal(&data, dir, None)?;
    let euid = Ids::current().euid;
    let Some(held) = take(open_at(&data, &last_name(dir)?, DIRECTORY), dir, euid, stop)? else {
        return Ok(());
    };
    private(&held.dir, dir)?;
    end_mark(&held, dir, euid, stop)?;
    let others = clear(&held, dir, &kept(None), stop)?;
    log_others(dir, &others);
    // Only then may the mark go.
    sync_open(&held.dir, dir)?;
    let (lock, gone) = (dir.join(LOCK_FILE), removed_mark(dir));
    // Only when it is sure that nothing has the name: a move would replace it.
    let look = look_at(&data, REMOVED_AT);
    let free = look.is_err_and(|e| e.kind() == ErrorKind::NotFound);
    let moved = others.is_empty() && free && {
        step("rename to", &gone);
        match rename_at((&held.dir, c"lock"), (&data, REMOVED_AT)) {
            // `deps/` is a mount point, and stays.
            Err(e) if e.kind() == ErrorKind::CrossesDevices => false,
            r => r
                .map(|()| true)
                .with_context(|| format!("moving {}", lock.display()))?,
        }
    };
    if !moved {
        // All else is gone: a stop does not leave this one file.
        remove_at(&held.dir, &lock, &AtomicBool::new(false))?;
    }
    sync_open(&held.dir, dir)?;
    match moved {
        true => end_removal(&data, dir, Some(&held)),
        false => remove_empty(&data, dir, Some(&held)),
    }
}

/// The last step of [`remove_dir`], also after a kill: with the mark beside
/// it in the open directory `data`, `dir` goes if it is empty ([`remove_empty`]),
/// and then the mark.
///
/// If another file has the place of the mark by then, it stays. As in
/// [`remove_tmp`], no call removes the name of an open file: one that comes
/// between that look and the removal is lost. That cannot be closed, only made
/// short; no lanternfish puts a file there but by moving a mark, and only when
/// nothing has the name.
fn end_removal(data: &File, dir: &Path, held: Option<&Held>) -> Result<()> {
    let gone = removed_mark(dir);
    let mark = open_removed(data, Ids::current().euid)
        .with_context(|| format!("reading {}", gone.display()))?;
    if let Some(mark) = mark {
        remove_empty(data, dir, held)?;
        step("remove", &gone);
        let what = || format!("removing {}", gone.display());
        if is_at(data, REMOVED_AT, &mark).with_context(what)? {
            unlink_at(data, REMOVED_AT, 0).with_context(what)?;
        }
        sync_parent(data, dir)?;
    }
    Ok(())
}

fn sync_parent(data: &File, dir: &Path) -> Result<()> {
    sync_open(data, dir.parent().context("deps/ has no parent")?)
}

/// Remove `dir` from the open directory `data`, durably, if it is an empty
/// directory and no mount point; and, if it is known which one was emptied
/// (`held`), that one. (After a kill it is not: the mark beside it says that
/// one was.)
fn remove_empty(data: &File, dir: &Path, held: Option<&Held>) -> Result<()> {
    use ErrorKind::{DirectoryNotEmpty, NotADirectory, NotFound, ResourceBusy};
    // What was moved out of `dir` is on disk before `dir` goes.
    sync_parent(data, dir)?;
    step("remove", dir);
    let what = || format!("removing {}", dir.display());
    let name = last_name(dir)?;
    if let Some(held) = held
        && !is_at(data, &name, &held.dir).with_context(what)?
    {
        return Ok(());
    }
    match unlink_at(data, &name, libc::AT_REMOVEDIR) {
        Err(e)
            if matches!(
                e.kind(),
                DirectoryNotEmpty | NotADirectory | NotFound | ResourceBusy
            ) => {}
        r => r.with_context(what)?,
    }
    sync_parent(data, dir)
}

/// [`clear`] all but the lock and, of the graph in use, `CURRENT` and the
/// graph.
///
/// No graph goes before a sync has succeeded: `CURRENT` may have its name from
/// a build, of another process too, whose sync failed, and after a power loss
/// the one before it would be back and name the older graph. What is no graph
/// goes first, for the sync may fail for want of the room it takes.
fn sweep(held: &Held, dir: &Path, cur: Option<&Current>, stop: &AtomicBool) -> Result<Vec<String>> {
    // What fails here is tried again below, and told there.
    let _ = clear(held, dir, &no_scratch, stop);
    go_on(stop)?;
    sync_open(&held.dir, dir)?;
    clear(held, dir, &kept(cur), stop)
}

/// The bytes that the next `run` of the index role frees on the file system
/// of `index_dir` at its start, by removing what is left in `deps/`. Only
/// what is sure to go is counted; nothing is changed. The space of a file
/// that somebody still has open comes back later, so this is an upper bound.
pub fn bytes_run_removes(cfg: &Config) -> Result<u64> {
    let (dir, euid) = (cfg.deps_dir(), Ids::current().euid);
    let index = std::fs::metadata(cfg.index_dir())?;
    let never = AtomicBool::new(false);
    // Refused while a builder writes: nothing goes beneath it.
    let Some(held) = take(open_dir(&dir), &dir, euid, &never)? else {
        return Ok(0);
    };
    if look_in(&held.dir, dir.as_path())?.id.0 != index.dev() {
        return Ok(0);
    }
    let cur = match cfg.deps.enabled {
        true => current_in(&held.dir, &dir)?,
        false => None,
    };
    let keep = kept(cur.as_ref());
    let mount = mount_of(&held.dir)?;
    let mut sum = 0;
    for p in entries(&held.dir, &dir, &keep)?.0 {
        sum += tree_bytes(&held.dir, &p, euid, &mount).unwrap_or(0);
    }
    Ok(sum)
}

/// The bytes on disk that go with `p`, an entry of the open directory `dir`: of
/// files with one name, in directories this user owns, all of it on the mount
/// `mount`. What cannot be opened counts nothing. An error if a folder is
/// replaced meanwhile: then nobody knows what goes.
fn tree_bytes(dir: &File, p: &Path, euid: u32, mount: &str) -> Result<u64> {
    let never = AtomicBool::new(false);
    let mut walk = Walk::new(dir, p.parent().unwrap_or(p), &never);
    let mut start = Some(last_name(p)?);
    let mut sum = 0;
    loop {
        let Some(name) = start.take().or_else(|| walk.next()) else {
            if walk.leave().is_none() {
                return Ok(sum);
            }
            continue;
        };
        let goes = |l: &Look| l.is_file && l.names == 1 || l.is_dir && l.uid == euid;
        let dir = walk.dir()?;
        let open = || open_at(dir, &name, libc::O_RDONLY);
        let Ok(Some(f)) = open_if(look_at(dir, &name), name.as_c_str(), goes, open) else {
            continue;
        };
        if mount_of(&f).ok().as_deref() != Some(mount) {
            continue;
        }
        match look_in(&f, name.as_c_str()) {
            Ok(l) if l.is_file => sum += l.blocks * 512,
            Ok(_) => {
                let _ = walk.enter(name, f);
            }
            Err(_) => {}
        }
    }
}

/// What tells the mount of the open file or directory `f` from others: its file
/// system and, on Linux, the mount itself (one file system may be mounted
/// twice).
fn mount_of(f: &File) -> Result<String> {
    let info = std::fs::read_to_string(format!("/proc/self/fdinfo/{}", f.as_raw_fd()));
    let info = info.unwrap_or_default();
    let id = info.lines().find(|l| l.starts_with("mnt_id:"));
    Ok(format!("{} {id:?}", f.metadata()?.dev()))
}

/// Sync the file or directory `f`, which is open and at `p`.
fn sync_open(f: &File, p: &Path) -> Result<()> {
    step("sync", p);
    sys("sync", p, || f.sync_all()).with_context(|| format!("syncing {}", p.display()))
}

/// Give what has the name `from`, in an open directory, the name `to`.
fn rename_at(from: (&File, &CStr), to: (&File, &CStr)) -> std::io::Result<()> {
    let (old, new) = (from.0.as_raw_fd(), to.0.as_raw_fd());
    sys("rename to", to.1, || {
        // SAFETY: both directories are open and both names end in a NUL.
        #[allow(unsafe_code)]
        io(unsafe { libc::renameat(old, from.1.as_ptr(), new, to.1.as_ptr()) })
    })
}

/// Set the mode of the open directory `d`, which is at `p`.
fn private(d: &File, p: &Path) -> Result<()> {
    let mode = std::fs::Permissions::from_mode(0o700);
    sys("chmod", p, || d.set_permissions(mode))
        .with_context(|| format!("setting the mode of {}", p.display()))
}

/// Move `from`, a name in an open directory, to the open directory `dir`, where
/// it is then at `to`.
fn rename_in(from: (&File, &CStr), dir: &File, to: &Path) -> Result<()> {
    step("rename to", to);
    let name = last_name(to)?;
    rename_at(from, (dir, &name)).with_context(|| format!("moving {} into place", to.display()))
}

// A test sees every sync, rename and removal of its thread before it is
// done: it may record it, change the files, or end there as a kill would.
#[cfg(test)]
type OnStep = Box<dyn FnMut(&str)>;
#[cfg(test)]
thread_local!(static ON_STEP: std::cell::RefCell<Option<OnStep>> = const { std::cell::RefCell::new(None) });

// Every call that asks the system something or changes something goes through
// `sys`, by its name and that of the file: a test can make any one of them
// fail, before it is done or after, and sees what is done when.
#[cfg(test)]
type OnCall = Box<dyn FnMut(&str, Moment) -> Option<c_int>>;
#[cfg(test)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Moment {
    Before,
    /// The call did what it was asked to.
    Done,
}
#[cfg(test)]
thread_local!(static ON_CALL: std::cell::RefCell<Option<OnCall>> = const { std::cell::RefCell::new(None) });

/// `call`, which does `what` to the file `name`.
#[cfg(not(test))]
#[inline(always)]
fn sys<T>(
    _what: &'static str,
    _name: &(impl NameOf + ?Sized),
    call: impl FnOnce() -> std::io::Result<T>,
) -> std::io::Result<T> {
    call()
}

/// `call`, which does `what` to the file `name`, or the error of the test.
#[cfg(test)]
fn sys<T>(
    what: &'static str,
    name: &(impl NameOf + ?Sized),
    call: impl FnOnce() -> std::io::Result<T>,
) -> std::io::Result<T> {
    let ask = |moment| -> std::io::Result<()> {
        let Some(mut f) = ON_CALL.take() else {
            return Ok(());
        };
        let errno = f(&format!("{what} {}", name.name_of()), moment);
        ON_CALL.set(Some(f));
        errno.map_or(Ok(()), |n| Err(std::io::Error::from_raw_os_error(n)))
    };
    ask(Moment::Before)?;
    let done = call()?;
    ask(Moment::Done)?;
    Ok(done)
}

/// What [`sys`] tells a test about the file: the last part of its path.
trait NameOf {
    #[cfg(test)]
    fn name_of(&self) -> String;
}

impl NameOf for Path {
    #[cfg(test)]
    fn name_of(&self) -> String {
        let name = self.file_name().unwrap_or(self.as_os_str());
        name.to_string_lossy().into_owned()
    }
}

impl NameOf for CStr {
    #[cfg(test)]
    fn name_of(&self) -> String {
        self.to_string_lossy().into_owned()
    }
}

fn step(_what: &str, _p: &Path) {
    #[cfg(test)]
    if let Some(mut f) = ON_STEP.take() {
        let name = _p.file_name().unwrap().to_str().unwrap();
        f(&format!("{_what} {name}"));
        ON_STEP.set(Some(f));
    }
}

/// An error if `dir` is no longer the open directory of `held`.
fn in_place(held: &Held, dir: &Path) -> Result<()> {
    let at = || format!("reading {}", dir.display());
    let now = if_there(look(dir)).with_context(at)?;
    let id = look_in(&held.dir, dir).with_context(at)?.id;
    ensure!(
        now.is_some_and(|l| l.id == id),
        "{} was replaced meanwhile",
        dir.display()
    );
    Ok(())
}

/// Put the finished file `built` (directly in `out`, the open output directory
/// of `dir`, which is `held`) in place as the graph `of.file`: the graph, then
/// `CURRENT`. The older graph goes with the next [`sweep`]. While `unsure` is
/// set, `CURRENT` has its new name and may not keep it after a power loss.
///
/// All of it goes by the open directories: a folder that takes the place of
/// `dir` meanwhile is not changed, and the build has failed.
fn publish(
    held: &Held,
    dir: &Path,
    out: &File,
    built: &Path,
    stop: &AtomicBool,
    of: Current,
    unsure: &Cell<bool>,
) -> Result<Current> {
    let name = built
        .file_name()
        .filter(|_| built.parent() == Some(&dir.join(OUT_DIR)));
    let name = name.context("the builder's file is not in its output directory")?;
    let name = CString::new(name.as_bytes())?;
    let mut f = regular_at(out, &name)
        .with_context(|| format!("opening {}", built.display()))?
        .context("the builder's file is no regular file in its output directory")?;
    let mode = std::fs::Permissions::from_mode(0o600);
    sys("chmod", built, || f.set_permissions(mode))
        .with_context(|| format!("setting the mode of {}", built.display()))?;
    let (len, blake3) =
        digest(&mut f, &name, stop).with_context(|| format!("reading {}", built.display()))?;
    let cur = Current { len, blake3, ..of };
    sync_open(&f, built)?;
    rename_in((out, &name), &held.dir, &dir.join(&cur.file))?;
    sync_open(&held.dir, dir)?;

    let tmp = dir.join(CURRENT_TMP);
    let new = libc::O_WRONLY | libc::O_CREAT | libc::O_EXCL;
    let mut t = open_at(&held.dir, c"CURRENT.tmp", new)
        .with_context(|| format!("creating {}", tmp.display()))?;
    let text = serde_json::to_vec_pretty(&cur)?;
    sys("write", &*tmp, || t.write_all(&text))
        .with_context(|| format!("writing {}", tmp.display()))?;
    sync_open(&t, &tmp)?;
    let current = dir.join(CURRENT_FILE);
    rename_in((&held.dir, c"CURRENT.tmp"), &held.dir, &current)?;
    unsure.set(true);
    sync_open(&held.dir, dir)?;
    unsure.set(false);
    in_place(held, dir)?;
    Ok(cur)
}

// -------------------------------------------------------------- one build

/// The counters of the operator's `/metrics`: numbers only, no repository,
/// branch or path.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct DepsStatus {
    pub builds_ok: u64,
    pub builds_failed: u64,
    /// Builds that were due and not started: too little free disk space.
    pub builds_disk_floor: u64,
    /// How long the last build took, failed or not.
    pub last_build_s: Option<f64>,
    /// When the graph in use was finished (Unix seconds).
    pub last_success_unix_s: Option<u64>,
    /// Length of the graph in use (0: no graph).
    pub graph_bytes: u64,
}

/// What one wake-up did.
#[derive(Debug, Clone, PartialEq)]
pub enum Outcome {
    /// No generation is published yet.
    NoGeneration,
    /// The graph in use was built from this input.
    Unchanged,
    Built(Current),
    /// The last graph stays.
    Failed(String),
    /// A build is due, and `index.disk_floor_gb` forbids it.
    DiskFloor,
    /// The daemon stops.
    Stopped,
}

/// The builds of one `data_dir`.
pub struct Host {
    deps_dir: PathBuf,
    index_dir: PathBuf,
    rule: NameRule,
    limits: BuildLimits,
    disk_floor_bytes: u64,
    free: Box<FreeSpace>,
    builder: Box<dyn GraphBuilder>,
    /// The graph found at start has been read and compared with its hash.
    checked: AtomicBool,
}

impl std::fmt::Debug for Host {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Host")
            .field("deps_dir", &self.deps_dir)
            .finish_non_exhaustive()
    }
}

impl Host {
    pub fn new(cfg: &Config, builder: Box<dyn GraphBuilder>) -> Result<Host> {
        Self::with_free_space(cfg, builder, Box::new(free_bytes))
    }

    /// [`Host::new`] with another measure of the free disk space.
    pub fn with_free_space(
        cfg: &Config,
        builder: Box<dyn GraphBuilder>,
        free: Box<FreeSpace>,
    ) -> Result<Host> {
        Ok(Host {
            deps_dir: cfg.deps_dir(),
            index_dir: cfg.index_dir(),
            rule: cfg.deps.name_rule()?,
            limits: BuildLimits {
                memory_bytes: cfg.deps.build_memory_mb.saturating_mul(1 << 20),
                release_files: cfg.deps.release_files,
                content: cfg.content_rules()?,
            },
            disk_floor_bytes: IndexerConfig::from_config(cfg).disk_floor_bytes,
            free,
            builder,
            checked: AtomicBool::new(false),
        })
    }

    /// The manifest copy of the published generation; `None` while there
    /// is none, or none this version reads (the index role then publishes
    /// a new one). Takes no lock, so that no index run finds one busy: a
    /// copy that goes away under a newer generation is read again, up to
    /// [`MANIFEST_TRIES`] times. Then no graph is built at this wake-up, which
    /// is a failure and says so. A stop ends it before the next copy.
    fn manifest(&self, stop: &AtomicBool) -> Result<Option<Manifest>> {
        let read = || -> Result<Option<Manifest>> {
            let (mut last, mut gone) = (None, 0);
            loop {
                ensure!(!stop.load(Ordering::SeqCst), "stopped");
                let p = self.index_dir.join(CURRENT_FILE);
                let rec = sys("read record", &*p, || {
                    Ok(snapshot::read_record(&self.index_dir))
                })?;
                let Some(rec) = rec? else {
                    return Ok(None);
                };
                let p = self.index_dir.join(snapshot::MANIFESTS_DIR);
                step("read", &p);
                let copy = || Ok(snapshot::read_manifest_copy(&self.index_dir, &rec));
                match sys("read", &*p, copy)? {
                    Ok(m) => return Ok(m),
                    Err(e) if last == Some(rec.generation) => return Err(e),
                    // (Its text only: as the error it could count as an index
                    // of another format, which is not reported.)
                    Err(e) if gone == MANIFEST_TRIES => bail!(
                        "a newer generation took the place of the one that was read, \
                         {MANIFEST_TRIES} times in a row; the last error: {e:#}"
                    ),
                    Err(_) => (last, gone) = (Some(rec.generation), gone + 1),
                }
            }
        };
        match read() {
            Err(e) if is_format_mismatch(&e) => Ok(None),
            r => r.context("reading the published generation"),
        }
    }

    /// One wake-up: build if a build is due. Never panics with the
    /// builder.
    pub fn run_once(&self, status: &Mutex<DepsStatus>, stop: &AtomicBool) -> Outcome {
        let started = Instant::now();
        let mut building = false;
        let r = catch_unwind(AssertUnwindSafe(|| self.step(status, stop, &mut building)));
        let out = match r {
            Ok(Ok(o)) => o,
            Ok(Err(_)) | Err(_) if stop.load(Ordering::SeqCst) => Outcome::Stopped,
            Ok(Err(e)) => Outcome::Failed(format!("{e:#}")),
            Err(_) => Outcome::Failed("the builder panicked".into()),
        };
        let took = started.elapsed();
        let mut st = lock(status);
        if building && out != Outcome::Stopped {
            st.last_build_s = Some(took.as_secs_f64());
        }
        match &out {
            Outcome::Built(c) => {
                st.builds_ok += 1;
                st.graph_bytes = c.len;
                st.last_success_unix_s = unix_s(SystemTime::now());
            }
            Outcome::Failed(_) => st.builds_failed += 1,
            Outcome::DiskFloor => st.builds_disk_floor += 1,
            Outcome::NoGeneration | Outcome::Unchanged | Outcome::Stopped => {}
        }
        drop(st);
        log_outcome(&out, took);
        out
    }

    /// Whether the graph in use, in `held`, has the recorded content. An
    /// error, as a stop, says nothing about it.
    fn intact(&self, held: &Held, c: &Current, stop: &AtomicBool) -> Result<bool> {
        let at = || format!("reading {}", self.deps_dir.join(&c.file).display());
        let name = CString::new(c.file.as_str())?;
        let Some(mut f) = regular_at(&held.dir, &name).with_context(at)? else {
            return Ok(false);
        };
        Ok(digest(&mut f, &name, stop).with_context(at)?.1 == c.blake3)
    }

    fn step(
        &self,
        status: &Mutex<DepsStatus>,
        stop: &AtomicBool,
        building: &mut bool,
    ) -> Result<Outcome> {
        let dir = &self.deps_dir;
        // (Without a `data_dir` the making says so.)
        let data =
            data_dir(dir).with_context(|| format!("opening the parent of {}", dir.display()))?;
        if let Some(data) = data {
            end_removal(&data, dir, None)?;
        }
        let held = take_or_make(dir, Ids::current().euid, stop)?;
        let mut cur = current_in(&held.dir, dir)?;
        let others = sweep(&held, dir, cur.as_ref(), stop)?;
        if !self.checked.load(Ordering::SeqCst) {
            log_others(dir, &others);
            if let Some(c) = &cur
                && !self.intact(&held, c, stop)?
            {
                log::event(LogLevel::Error, "index", "deps_graph_damaged", &[]);
                sweep(&held, dir, None, stop)?;
                cur = None;
            }
            self.checked.store(true, Ordering::SeqCst);
        }
        {
            let mut st = lock(status);
            st.graph_bytes = cur.as_ref().map_or(0, |c| c.len);
            // When the graph in use was finished, after a restart too.
            if cur.is_some() {
                let p = dir.join(CURRENT_FILE);
                st.last_success_unix_s = sys("look at", &*p, || std::fs::symlink_metadata(&p))
                    .and_then(|m| m.modified())
                    .ok()
                    .and_then(unix_s);
            }
        }
        let Some(manifest) = self.manifest(stop)? else {
            return Ok(Outcome::NoGeneration);
        };
        let input = input_digest(&manifest, &self.rule, &self.limits);
        if cur
            .as_ref()
            .is_some_and(|c| c.input == input && c.format == self.builder.format())
        {
            return Ok(Outcome::Unchanged);
        }
        // As the index role: free space nobody can measure is too little.
        let data_dir = dir.parent().context("deps/ has no parent")?;
        if (self.free)(data_dir).is_none_or(|f| f < self.disk_floor_bytes) {
            return Ok(Outcome::DiskFloor);
        }
        if stop.load(Ordering::SeqCst) {
            return Ok(Outcome::Stopped);
        }
        // Dropped before the lock, after a panic too.
        let clear = Clear {
            held: &held,
            dir,
            stop,
            unsure: Cell::new(false),
        };
        let out = dir.join(OUT_DIR);
        *building = true;
        let out_dir = make_dir_at(&held.dir, c"build")
            .with_context(|| format!("creating {}", out.display()))?;
        // The builder gets a path: this is the last look before it uses it.
        in_place(&held, dir)?;
        let (default, release) = count_refs(&manifest, &self.rule);
        log::event(
            LogLevel::Info,
            "index",
            "deps_build_started",
            &[
                ("repos", Value::from(manifest.repos.len() as u64)),
                ("default_branches", Value::from(default)),
                ("release_branches", Value::from(release)),
            ],
        );
        let built = self.builder.build(&BuildInput {
            manifest: &manifest,
            out_dir: &out,
            out: &out_dir,
            rule: &self.rule,
            limits: &self.limits,
            stop,
            lock: &held.lock,
        })?;
        // The only other graph is the one in use, so another number will do.
        let last = cur.and_then(|c| graph_number(&c.file)).unwrap_or(0);
        let of = Current {
            file: graph_name(last.wrapping_add(1)),
            len: 0,
            blake3: String::new(),
            format: self.builder.format().to_string(),
            input,
        };
        publish(&held, dir, &out_dir, &built, stop, of, &clear.unsure).map(Outcome::Built)
    }
}

/// Removes a builder's output directory and the older graph when the build
/// ends. What cannot be removed now, the next wake-up removes.
struct Clear<'a> {
    held: &'a Held,
    dir: &'a Path,
    /// Then the next start removes them.
    stop: &'a AtomicBool,
    /// See [`publish`]: then no graph goes until a later wake-up has synced.
    unsure: Cell<bool>,
}

impl Drop for Clear<'_> {
    fn drop(&mut self) {
        let (held, dir, stop) = (self.held, self.dir, self.stop);
        let done = match self.unsure.get() {
            true => clear(held, dir, &no_scratch, stop),
            // Without knowing which graph is in use, none goes.
            false => current_in(&held.dir, dir).and_then(|c| sweep(held, dir, c.as_ref(), stop)),
        };
        if let Err(e) = done
            && !stop.load(Ordering::SeqCst)
        {
            log_not_removed(&e);
        }
    }
}

fn log_not_removed(e: &anyhow::Error) {
    log::event(
        LogLevel::Warn,
        "index",
        "deps_cleanup_failed",
        &[("error", Value::from(format!("{e:#}")))],
    );
}

/// Names what in `dir` is not the program's.
fn log_others(dir: &Path, names: &[String]) {
    if !names.is_empty() {
        let some = names[..names.len().min(5)].join(", ");
        log_not_removed(&anyhow::anyhow!(
            "{}: {} entries that lanternfish does not make stay: {some}",
            dir.display(),
            names.len()
        ));
    }
}

fn unix_s(t: SystemTime) -> Option<u64> {
    t.duration_since(UNIX_EPOCH).ok().map(|d| d.as_secs())
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

fn log_outcome(o: &Outcome, took: Duration) {
    let ms = ("elapsed_ms", Value::from(took.as_millis() as u64));
    match o {
        Outcome::Built(c) => log::event(
            LogLevel::Info,
            "index",
            "deps_built",
            &[ms, ("bytes", Value::from(c.len))],
        ),
        Outcome::Failed(e) => log::event(
            LogLevel::Error,
            "index",
            "deps_build_failed",
            &[ms, ("error", Value::from(e.as_str()))],
        ),
        Outcome::DiskFloor => log::event(LogLevel::Error, "index", "deps_disk_floor", &[]),
        Outcome::NoGeneration | Outcome::Unchanged | Outcome::Stopped => {}
    }
}

// --------------------------------------------------------------- the loop

/// How long the loop waits between builds.
#[derive(Debug, Clone, Copy)]
pub struct Timing {
    /// The shortest pause after a finished build.
    pub min_pause: Duration,
    /// The pause after a build is at least this many times its length.
    pub length_factor: u32,
    /// The shortest pause after the n-th failure in a row (a build the
    /// disk floor forbids counts as one).
    pub backoff: fn(u32) -> Duration,
}

impl Default for Timing {
    fn default() -> Self {
        Timing {
            min_pause: Duration::from_secs(60),
            length_factor: 2,
            backoff,
        }
    }
}

impl Timing {
    /// The pause after a build that took `length` and ended, with it, a
    /// row of `failures` failures (0: it succeeded).
    pub fn pause(&self, length: Duration, failures: u32) -> Duration {
        let least = match failures {
            0 => self.min_pause,
            n => (self.backoff)(n),
        };
        length.saturating_mul(self.length_factor).max(least)
    }
}

/// Wakes the loop and stops it.
#[derive(Debug)]
pub struct Signal {
    /// Something may have changed since the loop last looked.
    due: Mutex<bool>,
    cv: Condvar,
    stop: AtomicBool,
}

impl Default for Signal {
    /// Due at once: the loop looks at start.
    fn default() -> Self {
        Signal {
            due: Mutex::new(true),
            cv: Condvar::new(),
            stop: AtomicBool::new(false),
        }
    }
}

impl Signal {
    /// A generation is published. Returns at once.
    pub fn published(&self) {
        *lock(&self.due) = true;
        self.cv.notify_all();
    }

    /// End the loop, and the build it runs.
    pub fn stop(&self) {
        // Under the lock, so that a loop about to wait does not miss it.
        let _due = lock(&self.due);
        self.stop.store(true, Ordering::SeqCst);
        self.cv.notify_all();
    }

    /// Block until something is due and `not_before` has passed (`true`),
    /// or the loop must end (`false`). Takes the mark.
    fn wait(&self, not_before: Option<Instant>) -> bool {
        let mut due = lock(&self.due);
        loop {
            if self.stop.load(Ordering::SeqCst) {
                return false;
            }
            let left = not_before.map_or(Duration::ZERO, |t| {
                t.saturating_duration_since(Instant::now())
            });
            if !*due {
                due = self.cv.wait(due).unwrap_or_else(PoisonError::into_inner);
            } else if left.is_zero() {
                *due = false;
                return true;
            } else {
                due = self
                    .cv
                    .wait_timeout(due, left)
                    .unwrap_or_else(PoisonError::into_inner)
                    .0;
            }
        }
    }
}

/// Build whenever a build is due, one at a time, until [`Signal::stop`].
pub fn run_loop(host: &Host, timing: &Timing, signal: &Signal, status: &Mutex<DepsStatus>) {
    let mut failures = 0u32;
    let mut not_before = None;
    while signal.wait(not_before) {
        let started = Instant::now();
        let out = host.run_once(status, &signal.stop);
        failures = match out {
            Outcome::Stopped => return,
            Outcome::Failed(_) | Outcome::DiskFloor => {
                // Tried again without a new generation.
                signal.published();
                failures.saturating_add(1)
            }
            _ => 0,
        };
        if matches!(out, Outcome::NoGeneration | Outcome::Unchanged) {
            continue;
        }
        let now = Instant::now();
        // A pause too long to add ends with the process.
        not_before = Some(
            now.checked_add(timing.pause(now - started, failures))
                .unwrap_or(now + Duration::from_secs(365 * 86_400)),
        );
    }
}

/// With the setting off: [`remove_dir`], tried again until nothing of the
/// program is left or [`Signal::stop`].
pub fn remove_unused(dir: &Path, timing: &Timing, signal: &Signal) {
    let mut failures = 0u32;
    let mut not_before = None;
    while signal.wait(not_before) {
        let Err(e) = remove_dir(dir, &signal.stop) else {
            return;
        };
        // Not a failure: the next start goes on with it.
        if signal.stop.load(Ordering::SeqCst) {
            return;
        }
        log_not_removed(&e);
        failures = failures.saturating_add(1);
        signal.published();
        not_before = Some(Instant::now() + (timing.backoff)(failures));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::run::SYNC_STOP_WAIT;

    #[test]
    fn the_pause_after_a_build() {
        let t = Timing::default();
        let s = Duration::from_secs;
        assert_eq!(t.pause(s(1), 0), s(60));
        assert_eq!(t.pause(s(30), 0), s(60));
        assert_eq!(t.pause(s(300), 0), s(600));
        // After a failure: the index role's backoff, and never less than
        // twice the length of the build that failed.
        assert_eq!(t.pause(s(1), 1), s(5));
        assert_eq!(t.pause(s(1), 3), s(20));
        assert_eq!(t.pause(s(1), 99), backoff(99));
        assert_eq!(t.pause(s(300), 1), s(600));
        assert_eq!(t.pause(Duration::MAX, 0), Duration::MAX);
    }

    fn current() -> Current {
        Current {
            file: "graph-1.db".into(),
            len: 0,
            blake3: "0".repeat(64),
            format: "test-1".into(),
            input: "0".repeat(64),
        }
    }

    /// What `f` does, step by step.
    fn steps(f: impl FnOnce()) -> Vec<String> {
        let (tx, rx) = std::sync::mpsc::channel();
        ON_STEP.set(Some(Box::new(move |s| tx.send(s.to_string()).unwrap())));
        f();
        ON_STEP.set(None);
        rx.try_iter().collect()
    }

    fn mark(dir: &Path) {
        std::fs::write(dir.join(LOCK_FILE), LOCK_MARK).unwrap();
    }

    fn names(dir: &Path) -> Vec<String> {
        let name = |e: std::io::Result<std::fs::DirEntry>| e.unwrap().file_name();
        std::fs::read_dir(dir)
            .map(|d| d.map(|e| name(e).into_string().unwrap()).collect())
            .unwrap_or_default()
    }

    /// Ends `f` before its step `n`, as a kill would; whether it got there.
    /// A wait for a lock changes nothing and is no step. How often there is one
    /// is chance: a child that any other thread starts has a copy of the lock
    /// until its exec.
    fn killed_at(n: usize, f: impl FnOnce()) -> bool {
        let mut left = n;
        ON_STEP.set(Some(Box::new(move |s| {
            if s.starts_with("wait for") {
                return;
            }
            assert!(left > 0, "killed at: {s}");
            left -= 1;
        })));
        let ended = catch_unwind(AssertUnwindSafe(f)).is_ok();
        ON_STEP.set(None);
        !ended
    }

    /// A removal killed at any step leaves the mark while anything of the
    /// program is there, and the next one ends it. What is not the
    /// program's keeps the directory.
    #[test]
    fn a_killed_removal_is_finished() {
        for theirs in [false, true] {
            let mut n = 0;
            loop {
                let tmp = tempfile::tempdir().unwrap();
                let dir = tmp.path().join("deps");
                std::fs::create_dir_all(dir.join("build/more")).unwrap();
                for f in ["CURRENT", "graph-1.db", "graph-2.db", "build/more/x"] {
                    std::fs::write(dir.join(f), "x").unwrap();
                }
                mark(&dir);
                // As a kill at the end of the making leaves it.
                std::fs::hard_link(dir.join(LOCK_FILE), dir.join(MARK_TMP)).unwrap();
                if theirs {
                    std::fs::write(dir.join("notes.txt"), "theirs").unwrap();
                }
                let killed = killed_at(n, || remove_dir(&dir).unwrap());
                let left = names(&dir);
                let ours = |f: &&String| *f != LOCK_FILE && *f != "notes.txt";
                assert!(
                    left.iter().filter(ours).count() == 0 || left.iter().any(|f| f == LOCK_FILE),
                    "step {n}: no mark beside {left:?}"
                );
                if is_left(&dir) {
                    remove_dir(&dir).unwrap();
                }
                let end: &[&str] = if theirs { &["notes.txt"] } else { &[] };
                assert_eq!(names(&dir), end, "step {n}");
                assert_eq!(dir.exists(), theirs, "step {n}");
                assert_eq!(names(tmp.path()).len(), end.len(), "step {n}");
                if !killed {
                    break;
                }
                n += 1;
            }
            assert!(n > 8, "{n}");
        }
    }

    static GO_ON: AtomicBool = AtomicBool::new(false);

    fn make(dir: &Path) -> Result<Held> {
        take_or_make(dir, Ids::current().euid, &GO_ON)
    }

    fn remove_dir(dir: &Path) -> Result<()> {
        super::remove_dir(dir, &GO_ON)
    }

    fn take(dir: &Path, euid: u32) -> Result<Option<Held>> {
        super::take(open_dir(dir), dir, euid, &GO_ON)
    }

    /// [`make`] that does not wait for a held lock.
    fn make_now(dir: &Path) -> Result<Held> {
        take_or_make(dir, Ids::current().euid, &AtomicBool::new(true))
    }

    /// Why a free lock can look held: a child that another thread forks has
    /// a copy of it until its exec. That is waited for.
    #[test]
    fn a_child_before_its_exec_does_not_count_as_a_build() {
        use std::os::unix::process::CommandExt;
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("deps");
        let held = make(&dir).unwrap();
        let (mut forked, at_fork) = std::io::pipe().unwrap();
        let (go, mut exec) = std::io::pipe().unwrap();
        let child = std::thread::spawn(move || {
            let mut c = std::process::Command::new("true");
            // SAFETY: between fork and exec the child only writes to and
            // reads from open pipes.
            #[allow(unsafe_code)]
            unsafe {
                c.pre_exec(move || {
                    (&at_fork).write_all(b"x")?;
                    (&go).read_exact(&mut [0])
                });
            }
            c.status().unwrap()
        });
        forked.read_exact(&mut [0]).unwrap();
        drop(held);
        // The child goes on once somebody waits for the lock. (It reads one
        // byte: whatever is written later may find nobody.)
        let (tx, waits) = std::sync::mpsc::channel();
        let mut at_wait = exec.try_clone().unwrap();
        ON_STEP.set(Some(Box::new(move |s| {
            if s == "wait for lock" && tx.send(()).is_ok() {
                let _ = at_wait.write_all(b"x");
            }
        })));
        let again = make(&dir).map(drop);
        ON_STEP.set(None);
        let _ = exec.write_all(b"x");
        assert!(child.join().unwrap().success());
        again.unwrap();
        assert!(waits.try_iter().count() > 0, "the child held no lock");
    }

    /// A lock that is really held is reported after a bounded wait, which a
    /// stop ends at once.
    #[test]
    fn a_held_lock_is_waited_for_a_short_time() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("deps");
        let _held = make(&dir).unwrap();
        for stops in [false, true] {
            let stop = std::sync::Arc::new(AtomicBool::new(false));
            let (tx, waits) = std::sync::mpsc::channel();
            let s = stop.clone();
            ON_STEP.set(Some(Box::new(move |what| {
                if what == "wait for lock" {
                    tx.send(()).unwrap();
                    s.store(stops, Ordering::SeqCst);
                }
            })));
            let started = Instant::now();
            let e = super::remove_dir(&dir, &stop).expect_err("held");
            let took = started.elapsed();
            ON_STEP.set(None);
            assert!(format!("{e:#}").contains("another build is running"));
            let waits = waits.try_iter().count();
            if stops {
                assert_eq!(waits, 1);
            } else {
                assert!(waits > 1 && took >= LOCK_WAIT, "{waits} {took:?}");
                assert!(took < SYNC_STOP_WAIT, "{took:?}");
            }
        }
    }

    /// Whoever held the lock may have removed it: a lock without its name is
    /// not taken for one.
    #[test]
    fn a_lock_that_goes_while_it_is_waited_for_is_none() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("deps");
        let mut held = Some(make(&dir).unwrap());
        let lock = dir.join(LOCK_FILE);
        ON_STEP.set(Some(Box::new(move |s| {
            if s == "wait for lock" && held.is_some() {
                std::fs::remove_file(&lock).unwrap();
                held = None;
            }
        })));
        let again = make(&dir);
        ON_STEP.set(None);
        let _again = again.unwrap();
        assert!(make_now(&dir).is_err(), "the lock is not held");
    }

    /// Only a file of this user is a mark or the start of one.
    #[test]
    fn a_mark_of_another_user_is_none() {
        let tmp = tempfile::tempdir().unwrap();
        let (dir, euid) = (&tmp.path().join("deps"), Ids::current().euid);
        std::fs::create_dir(dir).unwrap();
        mark(dir);
        std::fs::write(dir.join(MARK_TMP), "").unwrap();
        std::fs::write(removed_mark(dir), LOCK_MARK).unwrap();
        let d = open_dir(dir).unwrap();
        for (uid, is) in [(euid, true), (euid + 1, false)] {
            let is_marked = marked(&d, uid, libc::O_RDONLY).unwrap();
            assert_eq!(is_marked.is_some(), is);
            assert_eq!(begun(&d, uid).unwrap().is_some(), is);
            let moved = open_removed(&open_dir(tmp.path()).unwrap(), uid).unwrap();
            assert_eq!(moved.is_some(), is);
        }
    }

    /// `lost+found` is the system's when it is an empty directory of root, as
    /// far as this user can see.
    #[test]
    fn what_is_a_lost_found() {
        let tmp = tempfile::tempdir().unwrap();
        let (dir, me) = (tmp.path(), Ids::current().euid);
        let is_lost_found = |dir, root| super::is_lost_found(&open_dir(dir).unwrap(), root);
        let p = dir.join(LOST_FOUND);
        assert!(!is_lost_found(dir, me));
        std::fs::create_dir(&p).unwrap();
        assert!(is_lost_found(dir, me));
        assert!(!is_lost_found(dir, me + 1), "another user's");
        if me != 0 {
            // This user's is somebody's, for a build and in the log.
            let e = make(dir).map(drop).expect_err("not the system's");
            assert!(format!("{e:#}").contains(LOST_FOUND), "{e:#}");
            let d = open_dir(dir).unwrap();
            assert_eq!(entries(&d, dir, &|_| false).unwrap().1, [LOST_FOUND]);
        }
        std::fs::write(p.join("#12"), "").unwrap();
        assert!(!is_lost_found(dir, me), "not empty");
        // As it is made: only its owner may look into it.
        std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o000)).unwrap();
        if std::fs::read_dir(&p).is_err() {
            assert!(is_lost_found(dir, me));
        }
        std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o700)).unwrap();
        std::fs::remove_dir_all(&p).unwrap();
        std::fs::write(&p, "").unwrap();
        assert!(!is_lost_found(dir, me), "a file");
        std::fs::remove_file(&p).unwrap();
        std::os::unix::fs::symlink(dir, &p).unwrap();
        assert!(!is_lost_found(dir, me), "a link");
    }

    /// The list goes on after its first name, and its end is told from an
    /// error.
    #[test]
    fn the_names_in_a_directory() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = open_dir(tmp.path()).unwrap();
        for n in 0..5 {
            assert_eq!(names_in(&dir, 3, 0).unwrap().len(), n.min(3));
            std::fs::write(tmp.path().join(n.to_string()), "").unwrap();
        }
        #[cfg(target_os = "linux")]
        {
            let failed = std::thread::spawn(move || {
                refuse(libc::SYS_getdents64, libc::EIO)
                    .then(|| names_in(&dir, 3, 0).map_err(|e| e.raw_os_error()))
            });
            match failed.join().unwrap() {
                Some(r) => assert_eq!(r, Err(Some(libc::EIO))),
                None => eprintln!("NOT CHECKED: this system has no seccomp filters"),
            }
        }
    }

    /// From here on every system call `call` of this thread fails with
    /// `errno`; `false` where the system does not allow that.
    #[cfg(target_os = "linux")]
    fn refuse(call: libc::c_long, errno: c_int) -> bool {
        let op = |code: u32, jf, k| libc::sock_filter {
            code: code as u16,
            jt: 0,
            jf,
            k,
        };
        let ret = libc::BPF_RET | libc::BPF_K;
        let mut filter = [
            // The number of the call is the first field.
            op(libc::BPF_LD | libc::BPF_W | libc::BPF_ABS, 0, 0),
            op(libc::BPF_JMP | libc::BPF_JEQ | libc::BPF_K, 1, call as u32),
            op(ret, 0, libc::SECCOMP_RET_ERRNO | errno as u32),
            op(ret, 0, libc::SECCOMP_RET_ALLOW),
        ];
        let prog = libc::sock_fprog {
            len: filter.len() as u16,
            filter: filter.as_mut_ptr(),
        };
        // SAFETY: `prog` and the filter it names outlive the calls, which
        // change this thread alone.
        #[allow(unsafe_code)]
        unsafe {
            libc::prctl(libc::PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0) == 0
                && libc::prctl(libc::PR_SET_SECCOMP, libc::SECCOMP_MODE_FILTER, &prog) == 0
        }
    }

    /// No child keeps a file of `deps/` open past its exec, the lock least of
    /// all.
    #[test]
    fn what_is_opened_closes_on_exec() {
        let tmp = tempfile::tempdir().unwrap();
        let held = make(&tmp.path().join("deps")).unwrap();
        let again = open_at(&held.dir, c"lock", libc::O_RDONLY).unwrap();
        for f in [&held.dir, &held.lock, &again] {
            // SAFETY: `f` is open.
            #[allow(unsafe_code)]
            let flags = unsafe { libc::fcntl(f.as_raw_fd(), libc::F_GETFD) };
            assert_eq!(flags, libc::FD_CLOEXEC);
        }
    }

    /// Whether this is a process that runs just the test `name`. If not, one is
    /// started and must succeed. For a test that other tests in the process
    /// would disturb: they start children, and each of those holds a copy of
    /// every lock until its exec.
    fn alone(name: &str) -> bool {
        const ALONE: &str = "LANTERNFISH_TEST_ALONE";
        if std::env::var_os(ALONE).is_some_and(|n| n == name) {
            return true;
        }
        let out = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", &format!("deps_build::tests::{name}")])
            .arg("--nocapture")
            .env(ALONE, name)
            .output()
            .unwrap();
        let text = String::from_utf8_lossy(&out.stdout);
        assert!(
            out.status.success() && text.contains("1 passed"),
            "{text}{}",
            String::from_utf8_lossy(&out.stderr)
        );
        false
    }

    /// Two makers at once, the second at every step of the first: never do
    /// both hold the lock, and `lock` is whole.
    #[test]
    fn two_makers_never_both_hold_the_lock() {
        // None of them waits, so a lock that only looks held would count.
        if !alone("two_makers_never_both_hold_the_lock") {
            return;
        }
        let (mut n, mut firsts) = (0usize, Vec::new());
        loop {
            let tmp = tempfile::tempdir().unwrap();
            let dir = tmp.path().join("deps");
            let (tx, others) = std::sync::mpsc::channel();
            let (d, mut left) = (dir.clone(), n);
            ON_STEP.set(Some(Box::new(move |s| {
                if left == 0 {
                    let d = d.clone();
                    let other = std::thread::spawn(move || make_now(&d));
                    tx.send((s.to_string(), other.join().unwrap())).unwrap();
                }
                left = left.wrapping_sub(1);
            })));
            let first = make_now(&dir);
            ON_STEP.set(None);
            let Ok((at, second)) = others.try_recv() else {
                break;
            };
            assert!(
                first.is_ok() != second.is_ok(),
                "{at}: {first:?} {second:?}"
            );
            let lock = std::fs::read(dir.join(LOCK_FILE)).unwrap();
            assert_eq!(lock, LOCK_MARK, "{at}");
            assert!(make_now(&dir).is_err(), "{at}: the lock is not held");
            firsts.push((at, first.is_ok()));
            n += 1;
        }
        // From the lock on, the first is not disturbed.
        let locked = firsts.iter().position(|(at, _)| at.starts_with("write"));
        let (before, after) = firsts.split_at(locked.unwrap());
        assert!(before.iter().all(|(_, first)| !first), "{firsts:?}");
        assert!(after.iter().all(|(_, first)| *first), "{firsts:?}");
        assert_eq!((before.len(), after.len()), (3, 6));
    }

    /// A `lock` that somebody else makes in the meantime is not replaced.
    #[test]
    fn a_lock_made_meanwhile_stays() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("deps");
        let lock = dir.join(LOCK_FILE);
        let l = lock.clone();
        ON_STEP.set(Some(Box::new(move |s| {
            if s.ends_with("to lock") {
                std::fs::write(&l, "theirs").unwrap();
            }
        })));
        let made = make(&dir).map(drop);
        ON_STEP.set(None);
        assert_eq!(std::fs::read(&lock).unwrap(), b"theirs");
        assert!(made.is_err());
        assert_eq!(names(&dir), [LOCK_FILE]);
    }

    /// Linux can look at a file of somebody else without a trace.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_look_at_the_files_of_others_leaves_no_trace() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("deps");
        let old = UNIX_EPOCH + Duration::from_secs(1_000_000_000);
        type Look = fn(&Path);
        let looks: [(&str, Look); 4] = [
            ("the start", |d| assert!(!is_left(d))),
            ("a reader", |d| assert!(read_current(d).unwrap().is_none())),
            ("a removal", |d| remove_dir(d).unwrap()),
            ("a build", |d| assert!(make(d).is_err())),
        ];
        // Each as long as what it is taken for: it must be read.
        for at in ["deps/lock", "deps/lanternfish-mark.tmp", "deps.removed"] {
            std::fs::create_dir(&dir).unwrap();
            let theirs = tmp.path().join(at);
            std::fs::write(&theirs, vec![b'x'; LOCK_MARK.len()]).unwrap();
            let f = File::options().write(true).open(&theirs).unwrap();
            for (what, look) in looks {
                if at == "deps.removed" && what == "a build" {
                    continue;
                }
                f.set_times(std::fs::FileTimes::new().set_accessed(old))
                    .unwrap();
                look(&dir);
                let read = std::fs::metadata(&theirs).unwrap().accessed().unwrap();
                assert_eq!(read, old, "{what}: {at}");
            }
            std::fs::remove_file(&theirs).unwrap();
            std::fs::remove_dir_all(&dir).unwrap();
        }
    }

    /// `f` ends, and nothing in it waits for a writer or a reader. (The
    /// minute passes only when the test fails.)
    fn ends<T: Send + 'static>(what: &str, f: impl FnOnce() -> T + Send + 'static) -> T {
        let (tx, done) = std::sync::mpsc::channel();
        std::thread::spawn(move || tx.send(f()));
        done.recv_timeout(Duration::from_secs(60))
            .unwrap_or_else(|_| panic!("{what} hangs"))
    }

    fn mkfifo(p: &Path) {
        let p = CString::new(p.as_os_str().as_bytes()).unwrap();
        // SAFETY: `p` ends in a NUL.
        #[allow(unsafe_code)]
        io(unsafe { libc::mkfifo(p.as_ptr(), 0o600) }).unwrap();
    }

    /// What a change would show in: of `p` and all below it the inode, the
    /// owner, the mode, the length and the times of the last changes.
    fn stamps(p: &Path) -> Vec<String> {
        let m = std::fs::symlink_metadata(p).unwrap();
        let times = [m.mtime(), m.mtime_nsec(), m.ctime(), m.ctime_nsec()];
        let about = (m.ino(), m.uid(), m.mode(), m.nlink(), m.len());
        let mut v = vec![format!("{p:?} {about:?} {times:?}")];
        if m.is_dir() {
            let mut below = names(p);
            below.sort();
            v.extend(below.iter().flat_map(|n| stamps(&p.join(n))));
        }
        v
    }

    /// The mark is there, whole, before anything else, and a kill while it
    /// is made does not stop the next build.
    #[test]
    fn the_mark_comes_first() {
        let (mut n, mut both) = (0, 0);
        while {
            let tmp = tempfile::tempdir().unwrap();
            let dir = tmp.path().join("deps");
            let killed = killed_at(n, || drop(make(&dir).unwrap()));
            let left = names(&dir);
            assert!(left.iter().all(|f| f == LOCK_FILE || f == MARK_TMP));
            if left.len() == 2 {
                // Two names of one file.
                let ino = |f| std::fs::metadata(dir.join(f)).unwrap().ino();
                assert_eq!(ino(LOCK_FILE), ino(MARK_TMP), "step {n}");
                both += 1;
            }
            // And a kill while that is put right.
            let ends = |again| !killed_at(again, || drop(make(&dir).unwrap()));
            assert!((0..10).any(ends), "step {n}: no build after a kill");
            assert_eq!(names(&dir), [LOCK_FILE]);
            assert_eq!(std::fs::read(dir.join(LOCK_FILE)).unwrap(), LOCK_MARK);
            killed
        } {
            n += 1;
        }
        assert_eq!((n, both), (9, 1));
    }

    /// `lock` is never there in part: it gets its name when the whole mark
    /// is on disk beside it.
    #[test]
    fn the_mark_is_never_there_in_part() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("deps");
        let (tx, seen) = std::sync::mpsc::channel();
        let d = dir.clone();
        ON_STEP.set(Some(Box::new(move |s| {
            let read = |f| std::fs::read(d.join(f)).ok();
            tx.send((s.to_string(), read(LOCK_FILE), read(MARK_TMP)))
                .unwrap();
        })));
        let made = make(&dir);
        ON_STEP.set(None);
        made.unwrap();
        let whole = || Some(LOCK_MARK.to_vec());
        let seen: Vec<_> = seen.try_iter().collect();
        let n = seen.len();
        let sync_tmp = format!("sync {MARK_TMP}");
        let remove_tmp = format!("remove {MARK_TMP}");
        assert_eq!(seen[n - 5], (sync_tmp, None, whole()));
        assert_eq!(seen[n - 4], ("link to lock".into(), None, whole()));
        assert_eq!(seen[n - 3], ("link now lock".into(), None, whole()));
        assert_eq!(seen[n - 2], (remove_tmp, whole(), whole()));
        assert_eq!(seen[n - 1], ("sync deps".into(), whole(), None));
        assert!(seen[..n - 5].iter().all(|(_, lock, _)| lock.is_none()));
    }

    /// The start of the mark, however long, is what a kill leaves while the
    /// mark is written; nothing else in its place is.
    #[test]
    fn a_begun_mark_is_taken_and_nothing_else() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("deps");
        let begun = dir.join(MARK_TMP);
        for len in 0..=LOCK_MARK.len() {
            std::fs::create_dir(&dir).unwrap();
            std::fs::write(&begun, &LOCK_MARK[..len]).unwrap();
            drop(make(&dir).unwrap());
            assert_eq!(names(&dir), [LOCK_FILE], "{len}");
            std::fs::remove_dir_all(&dir).unwrap();
        }
        // After a power loss the length can be on disk without the text.
        for len in [1, LOCK_MARK.len()] {
            std::fs::create_dir(&dir).unwrap();
            std::fs::write(&begun, vec![0; len]).unwrap();
            assert!(
                super::begun(&open_dir(&dir).unwrap(), Ids::current().euid + 1)
                    .unwrap()
                    .is_none()
            );
            let made = make(&dir).map(drop);
            assert!(made.is_ok(), "{len} zeros: {made:?}");
            assert_eq!(names(&dir), [LOCK_FILE], "{len} zeros");
            std::fs::remove_dir_all(&dir).unwrap();
        }
        let theirs = tmp.path().join("theirs");
        type Put<'a> = &'a dyn Fn();
        let long = [LOCK_MARK, b"x"].concat();
        let puts: [(&str, Put<'_>); 11] = [
            ("more zeros than the mark", &|| {
                std::fs::write(&begun, vec![0; long.len()]).unwrap()
            }),
            ("zeros and a text", &|| {
                std::fs::write(&begun, b"\0\0x").unwrap()
            }),
            ("a text and zeros", &|| {
                std::fs::write(&begun, b"x\0\0").unwrap()
            }),
            ("zeros with a second name", &|| {
                std::fs::write(&theirs, b"\0\0").unwrap();
                std::fs::hard_link(&theirs, &begun).unwrap()
            }),
            ("another text", &|| {
                std::fs::write(&begun, "theirs").unwrap()
            }),
            ("more than the mark", &|| {
                std::fs::write(&begun, &long).unwrap()
            }),
            ("a hard link", &|| {
                std::fs::hard_link(&theirs, &begun).unwrap()
            }),
            ("a link", &|| {
                std::os::unix::fs::symlink(&theirs, &begun).unwrap()
            }),
            ("a fifo", &|| mkfifo(&begun)),
            ("a directory", &|| std::fs::create_dir(&begun).unwrap()),
            ("a file beside it", &|| {
                std::fs::write(&begun, "").unwrap();
                std::fs::write(dir.join("a.ex"), "").unwrap();
            }),
        ];
        for (what, put) in puts {
            std::fs::write(&theirs, "").unwrap();
            std::fs::create_dir(&dir).unwrap();
            put();
            let before = stamps(tmp.path());
            let d = dir.clone();
            let e = ends(what, move || make(&d).map(drop)).expect_err(what);
            assert_eq!(stamps(tmp.path()), before, "{what}");
            assert!(format!("{e:#}").contains("correct data_dir"), "{e:#}");
            std::fs::remove_dir_all(&dir).unwrap();
        }
    }

    /// Whatever comes to the place of the mark's temporary name after the
    /// look at the directory: it is not waited for, followed or written to.
    #[test]
    fn the_temporary_mark_is_a_new_file() {
        type Put = fn(&Path, &Path);
        let puts: [(&str, Put); 3] = [
            ("a link", |t, p| std::os::unix::fs::symlink(t, p).unwrap()),
            ("a hard link", |t, p| std::fs::hard_link(t, p).unwrap()),
            ("a fifo", |_, p| mkfifo(p)),
        ];
        for (what, put) in puts {
            for text in ["theirs", ""] {
                let tmp = tempfile::tempdir().unwrap();
                let (dir, theirs) = (tmp.path().join("deps"), tmp.path().join("theirs"));
                std::fs::write(&theirs, text).unwrap();
                let (d, t) = (dir.clone(), theirs.clone());
                let made = ends(what, move || {
                    let at = d.join(MARK_TMP);
                    ON_STEP.set(Some(Box::new(move |s| {
                        if s == format!("create {MARK_TMP}") {
                            put(&t, &at);
                        }
                    })));
                    make(&d).is_ok()
                });
                assert!(!made, "{what}");
                assert_eq!(std::fs::read_to_string(&theirs).unwrap(), text, "{what}");
                assert_eq!(names(&dir), [MARK_TMP], "{what}");
            }
        }
        // Nor through a link to nothing.
        let tmp = tempfile::tempdir().unwrap();
        let (dir, theirs) = (tmp.path().join("deps"), tmp.path().join("theirs"));
        let (at, t) = (dir.join(MARK_TMP), theirs.clone());
        ON_STEP.set(Some(Box::new(move |s| {
            if s == format!("create {MARK_TMP}") {
                std::os::unix::fs::symlink(&t, &at).unwrap();
            }
        })));
        let made = make(&dir).is_ok();
        ON_STEP.set(None);
        assert!(!made && !theirs.exists());
    }

    /// A directory of somebody else is refused before anything in it
    /// changes, and the message says where it is and what to do.
    #[test]
    fn a_directory_of_others_is_not_taken() {
        let tmp = tempfile::tempdir().unwrap();
        let (dir, euid) = (tmp.path().join("deps"), Ids::current().euid);
        let refused = |euid: u32, why: &str| {
            let before = stamps(tmp.path());
            let e = take_or_make(&dir, euid, &GO_ON).map(drop).expect_err(why);
            assert_eq!(stamps(tmp.path()), before, "{why}");
            let e = format!("{e:#}");
            let path = dir.display().to_string();
            for part in [&path, why, "move it away", "correct data_dir"] {
                assert!(e.contains(part), "{part}: {e}");
            }
        };
        // One without any of the program's names.
        std::fs::create_dir_all(dir.join("phoenix")).unwrap();
        std::fs::write(dir.join("phoenix/a.ex"), "theirs").unwrap();
        for mode in [0o755, 0o500] {
            std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(mode)).unwrap();
            refused(euid, "phoenix");
        }
        // Linux can look without a trace, too.
        #[cfg(target_os = "linux")]
        {
            let old = UNIX_EPOCH + Duration::from_secs(1_000_000_000);
            let times = std::fs::FileTimes::new().set_accessed(old);
            open_dir(&dir).unwrap().set_times(times).unwrap();
            assert!(take_or_make(&dir, euid, &GO_ON).is_err());
            let read = std::fs::symlink_metadata(&dir).unwrap().accessed();
            assert_eq!(read.unwrap(), old);
        }
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o755)).unwrap();
        std::fs::remove_dir_all(dir.join("phoenix")).unwrap();
        // Another user's, empty or marked.
        refused(euid + 1, "belongs to user");
        mark(&dir);
        refused(euid + 1, "belongs to user");
        std::fs::remove_file(dir.join(LOCK_FILE)).unwrap();
        // This user's and empty: it is taken, whatever its mode.
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o500)).unwrap();
        drop(make(&dir).unwrap());
        assert_eq!(names(&dir), [LOCK_FILE]);
        std::fs::remove_dir_all(&dir).unwrap();
        // No directory.
        std::fs::write(&dir, "theirs").unwrap();
        refused(euid, "directory");
        std::fs::remove_file(&dir).unwrap();
        std::os::unix::fs::symlink(tmp.path().join("nothing"), &dir).unwrap();
        refused(euid, "directory");
    }

    /// The directory that was looked at gets the mark, not one that takes
    /// its place meanwhile.
    #[test]
    fn the_mark_goes_where_the_look_was() {
        let tmp = tempfile::tempdir().unwrap();
        let (dir, aside) = (tmp.path().join("deps"), tmp.path().join("aside"));
        let (d, a) = (dir.clone(), aside.clone());
        ON_STEP.set(Some(Box::new(move |s| {
            if s == format!("create {MARK_TMP}") {
                std::fs::rename(&d, &a).unwrap();
                std::fs::create_dir(&d).unwrap();
                std::fs::write(d.join("a.ex"), "theirs").unwrap();
            }
        })));
        let made = make(&dir);
        ON_STEP.set(None);
        drop(made);
        assert_eq!(names(&dir), ["a.ex"]);
        assert_eq!(names(&aside), [LOCK_FILE]);
    }

    /// A FIFO in the place of `lock` holds neither the start of the daemon
    /// nor a build nor a removal.
    #[test]
    fn a_fifo_in_the_place_of_the_lock_holds_nobody() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("deps");
        std::fs::create_dir(&dir).unwrap();
        mkfifo(&dir.join(LOCK_FILE));
        let d = dir.clone();
        assert!(!ends("the start", move || is_left(&d)));
        let d = dir.clone();
        assert!(ends("a removal", move || remove_dir(&d)).is_ok());
        let d = dir.clone();
        assert!(ends("a build", move || make(&d).map(drop)).is_err());
        let d = dir.clone();
        assert!(
            ends("a reader", move || read_current(&d))
                .unwrap()
                .is_none()
        );
        assert_eq!(names(&dir), [LOCK_FILE]);
    }

    /// Until nothing of the program is left, a removal holds the lock: no
    /// build of another process starts beneath it.
    #[test]
    fn a_removal_holds_the_lock_to_its_end() {
        for theirs in [false, true] {
            let tmp = tempfile::tempdir().unwrap();
            let dir = tmp.path().join("deps");
            std::fs::create_dir_all(dir.join("build")).unwrap();
            for f in ["CURRENT", "graph-1.db", "build/x"] {
                std::fs::write(dir.join(f), "x").unwrap();
            }
            mark(&dir);
            if theirs {
                std::fs::write(dir.join("notes.txt"), "theirs").unwrap();
            }
            let places = [dir.join(LOCK_FILE), removed_mark(&dir)];
            let (tx, seen) = std::sync::mpsc::channel();
            ON_STEP.set(Some(Box::new(move |s| {
                let lock = places.iter().find_map(|p| File::open(p).ok());
                let free = lock.map(|l| l.try_lock().is_ok());
                tx.send((s.to_string(), free)).unwrap();
            })));
            let done = remove_dir(&dir);
            ON_STEP.set(None);
            done.unwrap();
            let seen: Vec<_> = seen.try_iter().collect();
            let free: Vec<_> = seen.iter().filter(|(_, f)| *f == Some(true)).collect();
            assert!(free.is_empty(), "{free:?}");
            assert!(seen.iter().filter(|(_, f)| f.is_some()).count() > 4);
        }
    }

    /// What is below `deps/` is opened from the open directory, not by its
    /// path, which may lead elsewhere by then.
    #[test]
    fn a_removal_stays_when_the_directory_is_swapped() {
        let tmp = tempfile::tempdir().unwrap();
        let (dir, theirs) = (tmp.path().join("deps"), tmp.path().join("theirs"));
        for d in [&dir, &theirs] {
            std::fs::create_dir_all(d.join("build")).unwrap();
            std::fs::write(d.join("build/x"), "x").unwrap();
        }
        mark(&dir);
        let (d, aside, to) = (dir.clone(), tmp.path().join("aside"), theirs.clone());
        ON_STEP.set(Some(Box::new(move |s| {
            if s == "remove build" {
                std::fs::rename(&d, &aside).unwrap();
                std::os::unix::fs::symlink(&to, &d).unwrap();
            }
        })));
        let _ = remove_dir(&dir);
        ON_STEP.set(None);
        assert!(theirs.join("build/x").exists());
    }

    /// Neither what opens a directory nor what sets its mode follows a link.
    #[test]
    fn no_link_is_followed_below_an_open_directory() {
        let tmp = tempfile::tempdir().unwrap();
        let theirs = tmp.path().join("theirs");
        std::fs::create_dir(&theirs).unwrap();
        let mode = || std::fs::metadata(&theirs).unwrap().permissions().mode() & 0o777;
        std::fs::set_permissions(&theirs, std::fs::Permissions::from_mode(0o750)).unwrap();
        std::os::unix::fs::symlink(&theirs, tmp.path().join("link")).unwrap();
        let dir = open_dir(tmp.path()).unwrap();
        assert!(open_at(&dir, c"theirs", libc::O_DIRECTORY).is_ok());
        assert!(open_at(&dir, c"link", libc::O_DIRECTORY).is_err());
        private_at(&dir, c"link");
        assert_eq!(mode(), 0o750);
        private_at(&dir, c"theirs");
        assert_eq!(mode(), 0o700);
    }

    /// What `check-config` counts: space on disk, not length, and nothing in
    /// a directory of another user, from which this one may not remove it.
    #[test]
    fn the_bytes_that_go() {
        let tmp = tempfile::tempdir().unwrap();
        let (dir, euid) = (tmp.path(), Ids::current().euid);
        std::fs::create_dir(dir.join("build")).unwrap();
        std::fs::write(dir.join("build/out"), vec![1; 1 << 20]).unwrap();
        let sparse = File::create(dir.join("build/sparse")).unwrap();
        sparse.set_len(1 << 30).unwrap();
        let open = open_dir(dir).unwrap();
        let mount = mount_of(&open).unwrap();
        let bytes = |euid| tree_bytes(&open, &dir.join("build"), euid, &mount).unwrap() >> 20;
        assert_eq!(bytes(euid), 1);
        assert_eq!(bytes(euid + 1), 0);
    }

    /// Only the whole mark in a directory of this user is one.
    #[test]
    fn what_is_no_mark() {
        let tmp = tempfile::tempdir().unwrap();
        let (dir, euid) = (&tmp.path().join("deps"), Ids::current().euid);
        std::fs::create_dir(dir).unwrap();
        let long = [LOCK_MARK, b"x"].concat();
        for text in [&b""[..], b"4711\n", &LOCK_MARK[1..], &long] {
            std::fs::write(dir.join(LOCK_FILE), text).unwrap();
            assert!(take(dir, euid).unwrap().is_none(), "{text:?}");
            assert!(!is_left(dir));
            // Nor does a build take it over.
            assert!(make(dir).is_err());
            assert_eq!(std::fs::read(dir.join(LOCK_FILE)).unwrap(), text);
        }
        mark(dir);
        assert!(take(dir, euid + 1).unwrap().is_none(), "another user's");
        assert!(take(dir, euid).unwrap().is_some());
    }

    /// The name that the mark moves to may be somebody's as well.
    #[test]
    fn a_file_in_the_place_of_the_moved_mark_stays() {
        let tmp = tempfile::tempdir().unwrap();
        let (dir, gone) = (tmp.path().join("deps"), tmp.path().join("deps.removed"));
        std::fs::write(&gone, "theirs").unwrap();
        std::fs::create_dir(&dir).unwrap();
        assert!(!is_left(&dir));
        remove_dir(&dir).unwrap();
        assert!(dir.exists());
        mark(&dir);
        remove_dir(&dir).unwrap();
        assert!(!dir.exists());
        assert_eq!(std::fs::read(&gone).unwrap(), b"theirs");
        // Also when the look at the name fails.
        drop(make(&dir).unwrap());
        let mut synced = false;
        let hook = on_call(move |call, _| {
            synced |= call == "sync deps";
            (synced && call == "look at deps.removed").then_some(libc::EIO)
        });
        let done = remove_dir(&dir);
        drop(hook);
        done.unwrap();
        assert!(!dir.exists());
        assert_eq!(std::fs::read(&gone).unwrap(), b"theirs");
    }

    /// A directory that is swapped for a link while it is removed: what the
    /// link names stays.
    #[test]
    fn a_removal_never_leaves_the_directory() {
        let tmp = tempfile::tempdir().unwrap();
        let (dir, theirs) = (tmp.path().join("deps"), tmp.path().join("theirs"));
        let more = dir.join("build/more");
        std::fs::create_dir_all(&more).unwrap();
        std::fs::create_dir(&theirs).unwrap();
        for d in [&more, &theirs] {
            std::fs::write(d.join("x"), "x").unwrap();
        }
        mark(&dir);
        let (aside, to) = (tmp.path().join("aside"), theirs.clone());
        ON_STEP.set(Some(Box::new(move |s| {
            if s == "remove x" {
                std::fs::rename(&more, &aside).unwrap();
                std::os::unix::fs::symlink(&to, &more).unwrap();
            }
        })));
        let _ = remove_dir(&dir);
        ON_STEP.set(None);
        assert!(theirs.join("x").exists());
    }

    /// The graph is durable under its name before `CURRENT` names it, and
    /// `CURRENT` before anything older goes.
    #[test]
    fn a_graph_is_durable_before_current_names_it() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("deps");
        let held = make(&dir).unwrap();
        let out = make_dir_at(&held.dir, c"build").unwrap();
        let built = dir.join("build/out");
        std::fs::write(&built, "x").unwrap();
        let done = steps(|| {
            publish(
                &held,
                &dir,
                &out,
                &built,
                &GO_ON,
                current(),
                &Cell::new(false),
            )
            .unwrap();
        });
        drop(held);
        assert_eq!(
            done,
            [
                "sync out",
                "rename to graph-1.db",
                "sync deps",
                "sync CURRENT.tmp",
                "rename to CURRENT",
                "sync deps",
            ]
        );
        let read_current = |dir: &Path| super::read_current(dir).unwrap();
        assert_eq!(read_current(&dir).unwrap().len, 1);
        // Without the mark it is somebody else's graph.
        std::fs::rename(dir.join(LOCK_FILE), tmp.path().join("aside")).unwrap();
        assert_eq!(read_current(&dir), None);
        std::fs::rename(tmp.path().join("aside"), dir.join(LOCK_FILE)).unwrap();
        // `restore` changes the store only after this. The mark goes last.
        let done = steps(|| remove_dir(&dir).unwrap());
        let parent = &sync_of(tmp.path());
        assert_eq!(
            done[done.len() - 8..],
            [
                "sync deps",
                "rename to deps.removed",
                "sync deps",
                parent,
                "remove deps",
                parent,
                "remove deps.removed",
                parent,
            ]
        );
        assert!(!dir.exists());
    }

    fn sync_of(p: &Path) -> String {
        format!("sync {}", p.file_name().unwrap().to_str().unwrap())
    }

    /// `CURRENT` up to the size limit is read, and nothing beyond it. The
    /// graph it names must be a regular file, whatever its length.
    #[test]
    fn current_has_a_size_limit_and_names_a_file() {
        let read_current = |dir: &Path| super::read_current(dir).unwrap();
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        mark(dir);
        let write = |c: &Current, len: usize| {
            let mut text = serde_json::to_vec(c).unwrap();
            text.resize(len.max(text.len()), b' ');
            std::fs::write(dir.join(CURRENT_FILE), text).unwrap();
        };
        let mut c = current();
        std::fs::write(dir.join(&c.file), "").unwrap();
        write(&c, CURRENT_MAX_BYTES as usize);
        assert_eq!(read_current(dir).as_ref(), Some(&c));
        write(&c, CURRENT_MAX_BYTES as usize + 1);
        assert_eq!(read_current(dir), None);

        std::fs::remove_file(dir.join(&c.file)).unwrap();
        std::fs::create_dir(dir.join(&c.file)).unwrap();
        c.len = std::fs::symlink_metadata(dir.join(&c.file)).unwrap().len();
        write(&c, 0);
        assert_eq!(read_current(dir), None);
    }

    /// Every part of the input moves the digest, each by itself.
    #[test]
    fn the_input_digest_covers_every_part() {
        use lanternfish_core::{HashAlgo, RefEntry, RepoEntry};
        let refs = |names: &[(&str, &str)]| -> Vec<RefEntry> {
            let entry = |(name, commit): &(&str, &str)| RefEntry {
                name: format!("refs/heads/{name}"),
                commit: commit.to_string(),
                root_tree: "t".into(),
            };
            names.iter().map(entry).collect()
        };
        let m = Manifest {
            format_version: 1,
            tier: "test".into(),
            repos: vec![RepoEntry {
                repo_id: "h/ab".into(),
                host: "h".into(),
                clone_url: "u".into(),
                mirror_path: "c/m".into(),
                hash_algo: HashAlgo::Sha1,
                default_branch: "refs/heads/release/1".into(),
                refs: refs(&[("release/1", "1"), ("x", "2")]),
            }],
        };
        let limits = BuildLimits {
            memory_bytes: 1,
            release_files: 1,
            content: SkipRules::LEGACY_D2,
        };
        let same = input_digest(&m, &NameRule::BuiltIn, &limits);
        let mut seen = vec![same.clone()];
        let changes: [fn(&mut RepoEntry); 7] = [
            |r| r.repo_id = "h/abc".into(),
            // The same letters, cut in another place.
            |r| (r.repo_id, r.mirror_path) = ("h/abc".into(), "/m".into()),
            |r| r.mirror_path = "c/n".into(),
            |r| r.hash_algo = HashAlgo::Sha256,
            // The same branch at the same commit, now a release branch.
            |r| r.default_branch = "refs/heads/gone".into(),
            |r| r.refs[0].commit = "3".into(),
            |r| r.refs[0].name = "refs/heads/release/2".into(),
        ];
        for change in changes {
            let mut m = m.clone();
            change(&mut m.repos[0]);
            seen.push(input_digest(&m, &NameRule::BuiltIn, &limits));
        }
        let mut other = limits.clone();
        other.content.max_file_size += 1;
        seen.push(input_digest(&m, &NameRule::BuiltIn, &other));
        let mut other = limits.clone();
        other.release_files = 2;
        seen.push(input_digest(&m, &NameRule::BuiltIn, &other));
        seen.push(input_digest(&m, &NameRule::Globs(vec![]), &limits));
        let distinct: std::collections::BTreeSet<_> = seen.iter().collect();
        assert_eq!(distinct.len(), seen.len(), "{seen:?}");

        // Not the memory, and no other branch.
        let mut m = m;
        m.repos[0].refs[1].commit = "4".into();
        let mut limits = limits;
        limits.memory_bytes = 2;
        assert_eq!(input_digest(&m, &NameRule::BuiltIn, &limits), same);
    }

    /// A sync reaches the system, which refuses it for a device.
    #[test]
    fn a_sync_is_a_sync() {
        let tmp = tempfile::tempdir().unwrap();
        sync_open(&open_dir(tmp.path()).unwrap(), tmp.path()).unwrap();
        let null = File::open("/dev/null").unwrap();
        assert!(sync_open(&null, Path::new("/dev/null")).is_err());
    }

    #[test]
    fn only_plain_graph_names_are_numbers() {
        assert_eq!(graph_number("graph-1.db"), Some(1));
        assert_eq!(graph_number(&graph_name(u64::MAX)), Some(u64::MAX));
        for n in [
            "graph-.db",
            "graph-01.db",
            "graph-+1.db",
            "graph-1.db/",
            "../graph-1.db",
            "/graph-1.db",
            "graph-1.db.tmp",
            "graph-18446744073709551616.db",
            "Graph-1.db",
            "",
        ] {
            assert_eq!(graph_number(n), None, "{n}");
        }
    }

    // ---- waits that end, and what a shortage of descriptors does

    /// A lock file that is another one at every look, as when builds and
    /// removals follow each other: the wait has one bound in all, sees a stop,
    /// and says why it ended.
    #[test]
    fn a_lock_that_is_replaced_again_and_again_ends_the_wait() {
        for stops in [false, true] {
            let tmp = tempfile::tempdir().unwrap();
            let dir = tmp.path().join("deps");
            let mut held = make(&dir).unwrap().lock;
            let (tx, waits) = std::sync::mpsc::channel();
            let (e, took) = ends("the wait", move || {
                let stop = std::sync::Arc::new(AtomicBool::new(false));
                let (d, s, mut n) = (dir.clone(), stop.clone(), 0);
                ON_STEP.set(Some(Box::new(move |what| {
                    if what == "wait for lock" {
                        tx.send(()).unwrap();
                        // The next one is held before the last is free.
                        let next = d.join("next");
                        std::fs::write(&next, LOCK_MARK).unwrap();
                        let f = File::open(&next).unwrap();
                        f.try_lock().unwrap();
                        std::fs::rename(&next, d.join(LOCK_FILE)).unwrap();
                        drop(std::mem::replace(&mut held, f));
                        n += 1;
                        s.store(stops && n == 3, Ordering::SeqCst);
                    }
                })));
                let started = Instant::now();
                let e = super::take(open_dir(&dir), &dir, Ids::current().euid, &stop).map(drop);
                let took = started.elapsed();
                ON_STEP.set(None);
                (format!("{:#}", e.expect_err("never free")), took)
            });
            assert!(e.contains("deps/lock"), "{e}");
            assert_eq!(e.contains("stop"), stops, "{e}");
            let waits = waits.try_iter().count();
            if stops {
                assert_eq!(waits, 3);
            } else {
                assert!(waits > 3 && took >= LOCK_WAIT, "{waits} {took:?}");
            }
            assert!(took < SYNC_STOP_WAIT, "{took:?}");
        }
    }

    /// The same when each new lock is free: there is a pause before each try,
    /// the bound is the same, and a stop is seen.
    #[test]
    fn a_free_lock_that_is_replaced_again_and_again_ends_the_wait() {
        for stops in [false, true] {
            let tmp = tempfile::tempdir().unwrap();
            let dir = tmp.path().join("deps");
            drop(make(&dir).unwrap());
            let (e, took, looks) = ends("the wait", move || {
                let stop = std::sync::Arc::new(AtomicBool::new(false));
                let looks = std::rc::Rc::new(std::cell::Cell::new(0u32));
                let (d, s, n) = (dir.clone(), stop.clone(), looks.clone());
                ON_STEP.set(Some(Box::new(move |what| {
                    if what == "look again at lock" {
                        let next = d.join("next");
                        std::fs::write(&next, LOCK_MARK).unwrap();
                        std::fs::rename(&next, d.join(LOCK_FILE)).unwrap();
                        n.set(n.get() + 1);
                        s.store(stops && n.get() == 3, Ordering::SeqCst);
                    }
                })));
                let started = Instant::now();
                let e = super::take(open_dir(&dir), &dir, Ids::current().euid, &stop).map(drop);
                let took = started.elapsed();
                ON_STEP.set(None);
                (format!("{:#}", e.expect_err("replaced")), took, looks.get())
            });
            assert!(e.contains("is replaced by another file"), "{e}");
            assert_eq!(e.contains("stop"), stops, "{e}");
            if stops {
                assert_eq!(looks, 3);
            } else {
                assert!(took >= LOCK_WAIT, "{took:?}");
                let most = LOCK_WAIT.as_millis() / LOCK_PAUSE.as_millis() + 2;
                assert!(u128::from(looks) <= most, "{looks}: no pause");
            }
            assert!(took < SYNC_STOP_WAIT, "{took:?}");
        }
    }

    /// A build that is told to stop does not wait for a held lock, and the
    /// error says why.
    #[test]
    fn a_stop_ends_a_wait_and_the_error_says_so() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("deps");
        let _held = make(&dir).unwrap();
        let e = format!("{:#}", make_now(&dir).expect_err("held"));
        assert!(e.contains("another build is running"), "{e}");
        assert!(e.contains("stop"), "{e}");
    }

    /// With few or no file descriptors left, a build and a removal end soon
    /// with the system's reason: they neither spin nor take `deps/` for
    /// somebody else's or for removed. The limit is one of the whole process,
    /// so this runs in a process of its own.
    #[test]
    fn a_shortage_of_descriptors_is_an_error_and_ends() {
        if !alone("a_shortage_of_descriptors_is_an_error_and_ends") {
            return;
        }
        type Act = fn(&Path) -> Result<()>;
        let acts: [(&str, Act); 2] = [
            ("a build", |d| make(d).map(drop)),
            ("a removal", |d| remove_dir(d)),
        ];
        let tmp = tempfile::tempdir().unwrap();
        let mut cases = Vec::new();
        for free in 0..8 {
            for (what, act) in acts {
                let dir = tmp.path().join(format!("{free} {what}/deps"));
                std::fs::create_dir_all(dir.join("build")).unwrap();
                std::fs::write(dir.join("build/x"), "x").unwrap();
                mark(&dir);
                cases.push((free, what, act, dir));
            }
        }
        let (ended, done) = std::sync::mpsc::channel();
        let (next, turns) = std::sync::mpsc::channel::<(usize, Act, PathBuf)>();
        std::thread::spawn(move || {
            for (free, act, dir) in turns {
                // SAFETY: both calls only read or write `limit`.
                #[allow(unsafe_code)]
                unsafe {
                    let mut limit = std::mem::zeroed::<libc::rlimit>();
                    assert_eq!(libc::getrlimit(libc::RLIMIT_NOFILE, &mut limit), 0);
                    limit.rlim_cur = 64;
                    assert_eq!(libc::setrlimit(libc::RLIMIT_NOFILE, &limit), 0);
                }
                let mut all = Vec::new();
                while let Ok(f) = File::open("/dev/null") {
                    all.push(f);
                }
                all.truncate(all.len() - free);
                let left = is_left(&dir);
                let r = act(&dir);
                drop(all);
                let _ = ended.send((r.map_err(|e| format!("{e:#}")), left));
            }
        });
        let mut short = 0;
        for (free, what, act, dir) in cases {
            next.send((free, act, dir.clone())).unwrap();
            let (r, left) = done
                .recv_timeout(Duration::from_secs(20))
                .unwrap_or_else(|_| panic!("{what} with {free} descriptors does not end"));
            assert!(left, "{what}, {free}: there is something to remove");
            match r {
                Ok(()) if what == "a removal" => assert!(!dir.exists(), "{free}: not removed"),
                Ok(()) => {}
                Err(e) => {
                    assert!(e.contains("Too many open files"), "{what}, {free}: {e}");
                    assert!(!e.contains("not made by"), "{what}, {free}: {e}");
                    // Nothing is lost by it.
                    act(&dir).unwrap();
                    short += 1;
                }
            }
        }
        assert!(short >= 4, "{short}");
    }

    // ---- the temporary name of the mark

    /// A file of somebody else that takes the temporary name of the mark
    /// after it was judged is neither removed nor linked, at none of the
    /// places where the name is used.
    #[test]
    fn a_file_that_takes_the_temporary_name_stays() {
        type Put = fn(&Path, &Path);
        let puts: [(&str, Put); 5] = [
            ("a file", |_, p| std::fs::write(p, "theirs").unwrap()),
            ("the same text", |_, p| {
                std::fs::write(p, LOCK_MARK).unwrap()
            }),
            ("a link", |t, p| std::os::unix::fs::symlink(t, p).unwrap()),
            ("a hard link", |t, p| std::fs::hard_link(t, p).unwrap()),
            ("a fifo", |_, p| mkfifo(p)),
        ];
        // The removal of what a kill left; the link; the removal after it.
        for (at, begun, nth) in [
            ("remove lanternfish-mark.tmp", true, 1),
            ("link to lock", false, 1),
            ("remove lanternfish-mark.tmp", false, 1),
        ] {
            for (what, put) in puts {
                let what = format!("{what} at {at}, {begun}");
                let tmp = tempfile::tempdir().unwrap();
                let (dir, theirs) = (tmp.path().join("deps"), tmp.path().join("theirs"));
                std::fs::write(&theirs, "theirs").unwrap();
                std::fs::create_dir(&dir).unwrap();
                let p = dir.join(MARK_TMP);
                if begun {
                    std::fs::write(&p, &LOCK_MARK[..5]).unwrap();
                }
                let (d, tx_at, t) = (dir.clone(), p.clone(), theirs.clone());
                let (tx, seen) = std::sync::mpsc::channel();
                let made = ends(&what, move || {
                    let mut left = nth;
                    ON_STEP.set(Some(Box::new(move |s| {
                        if s == at && left > 0 {
                            left -= 1;
                            std::fs::rename(&tx_at, t.with_file_name("aside")).unwrap();
                            put(&t, &tx_at);
                            tx.send((stamps(&tx_at), stamps(&t))).unwrap();
                        }
                    })));
                    let made = make(&d);
                    ON_STEP.set(None);
                    made
                });
                let (put, target) = seen.try_recv().expect("exchanged");
                assert_eq!(stamps(&p), put, "{what}");
                assert_eq!(stamps(&theirs), target, "{what}");
                // Only a lock that has its name already is a success.
                let linked = at.starts_with("remove") && !begun;
                assert_eq!(made.is_ok(), linked, "{what}: {made:?}");
                assert_eq!(dir.join(LOCK_FILE).exists(), linked, "{what}");
            }
        }
    }

    /// The moment between the last look and the link cannot be closed: a file
    /// that takes the name just then gets a second name and nothing else, and
    /// it is not taken for the mark, not even with its text.
    #[test]
    fn a_file_linked_by_mistake_is_not_the_lock() {
        for text in [&b"theirs"[..], LOCK_MARK] {
            let tmp = tempfile::tempdir().unwrap();
            let dir = tmp.path().join("deps");
            let p = dir.join(MARK_TMP);
            let (at, aside) = (p.clone(), tmp.path().join("aside"));
            ON_STEP.set(Some(Box::new(move |s| {
                if s == "link now lock" {
                    std::fs::rename(&at, &aside).unwrap();
                    std::fs::write(&at, text).unwrap();
                }
            })));
            let made = make(&dir).map(drop);
            ON_STEP.set(None);
            let e = format!("{:#}", made.expect_err("not the program's"));
            assert!(e.contains("deps/lock"), "{e}");
            assert_eq!(std::fs::read(&p).unwrap(), text);
            assert_eq!(std::fs::read(dir.join(LOCK_FILE)).unwrap(), text);
        }
    }

    /// Looking at what has the temporary name opens nothing but a file: a
    /// writer that waits for a reader of a FIFO goes on waiting.
    #[test]
    fn a_fifo_in_the_place_of_the_temporary_mark_is_not_opened() {
        for locked in [false, true] {
            let tmp = tempfile::tempdir().unwrap();
            let dir = tmp.path().join("deps");
            std::fs::create_dir(&dir).unwrap();
            if locked {
                mark(&dir);
            }
            let p = dir.join(MARK_TMP);
            mkfifo(&p);
            let (tx, opened) = std::sync::mpsc::channel();
            let to = p.clone();
            std::thread::spawn(move || {
                let _w = File::options().write(true).open(to).unwrap();
                tx.send(()).unwrap();
            });
            // Long enough for the writer to wait; if it is not, less is seen.
            std::thread::sleep(Duration::from_millis(100));
            let d = dir.clone();
            assert_eq!(ends("a build", move || make(&d).is_ok()), locked);
            let woken = opened.recv_timeout(Duration::from_millis(100));
            assert!(woken.is_err(), "the FIFO was opened");
            // The writer goes.
            let _r = File::open(&p).unwrap();
            opened.recv_timeout(Duration::from_secs(60)).unwrap();
        }
    }

    /// What was judged before a wait is judged again after it: a file that
    /// changed meanwhile, or another one under the name, stays, and a directory
    /// without the mark is not touched.
    #[test]
    fn a_temporary_mark_that_changes_while_it_is_waited_for_stays() {
        for locked in [false, true] {
            for other_file in [false, true] {
                let what = format!("beside the lock: {locked}, another file: {other_file}");
                let tmp = tempfile::tempdir().unwrap();
                let dir = tmp.path().join("deps");
                std::fs::create_dir(&dir).unwrap();
                std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o755)).unwrap();
                if locked {
                    mark(&dir);
                }
                let p = dir.join(MARK_TMP);
                std::fs::write(&p, "").unwrap();
                let mut maker = Some(File::open(&p).unwrap());
                maker.as_ref().unwrap().try_lock().unwrap();
                let (at, aside) = (p.clone(), tmp.path().join("aside"));
                ON_STEP.set(Some(Box::new(move |s| {
                    if s == format!("wait for {MARK_TMP}") && maker.is_some() {
                        if other_file {
                            std::fs::rename(&at, &aside).unwrap();
                        }
                        std::fs::write(&at, "theirs").unwrap();
                        maker = None;
                    }
                })));
                let made = make(&dir).map(drop);
                ON_STEP.set(None);
                assert_eq!(made.is_ok(), locked, "{what}: {made:?}");
                assert_eq!(std::fs::read(&p).unwrap(), b"theirs", "{what}");
                let mode = std::fs::metadata(&dir).unwrap().mode() & 0o777;
                assert_eq!(mode, if locked { 0o700 } else { 0o755 }, "{what}");
            }
        }
    }

    /// What takes a name after the look is opened without waiting for anybody.
    #[test]
    fn to_open_a_fifo_does_not_wait() {
        let tmp = tempfile::tempdir().unwrap();
        mkfifo(&tmp.path().join("fifo"));
        let dir = open_dir(tmp.path()).unwrap();
        let opened = ends("a FIFO", move || open_at(&dir, c"fifo", libc::O_RDONLY));
        assert!(opened.is_ok());
    }

    /// What is opened is judged too, not only what was there before.
    #[test]
    fn a_file_that_comes_between_the_look_and_the_opening_is_judged() {
        let tmp = tempfile::tempdir().unwrap();
        let [ours, theirs] = ["ours", "theirs"].map(|n| tmp.path().join(n));
        std::fs::write(&ours, "").unwrap();
        std::fs::write(&theirs, "theirs").unwrap();
        let opened = |then: &Path| {
            let look = std::fs::symlink_metadata(&ours).map(Look::from);
            open_if(look, c"ours", |l| l.len == 0, || File::open(then)).unwrap()
        };
        assert!(opened(&ours).is_some());
        assert!(opened(&theirs).is_none());
    }

    // ---- two makers

    /// What a maker that lost to another and was killed leaves beside the lock
    /// goes with the next build, and with a removal; a file of others, or of a
    /// maker that still runs, stays.
    #[test]
    fn a_begun_mark_beside_the_lock_goes() {
        type Act = fn(&Path) -> Result<()>;
        let acts: [Act; 2] = [|d| make(d).map(drop), |d| remove_dir(d)];
        for (n, act) in acts.into_iter().enumerate() {
            let zeros = [0; LOCK_MARK.len()];
            for text in [b"", &LOCK_MARK[..5], LOCK_MARK, &zeros] {
                let tmp = tempfile::tempdir().unwrap();
                let dir = tmp.path().join("deps");
                std::fs::create_dir(&dir).unwrap();
                mark(&dir);
                std::fs::write(dir.join(MARK_TMP), text).unwrap();
                act(&dir).unwrap();
                let left: &[&str] = if n == 0 { &[LOCK_FILE] } else { &[] };
                assert_eq!(names(&dir), left, "{text:?}");
                assert_eq!(dir.exists(), n == 0, "{text:?}");
            }
            for what in ["text", "a second name", "a link to the lock", "running"] {
                let tmp = tempfile::tempdir().unwrap();
                let dir = tmp.path().join("deps");
                std::fs::create_dir(&dir).unwrap();
                mark(&dir);
                let p = dir.join(MARK_TMP);
                std::fs::write(&p, if what == "text" { "theirs" } else { "" }).unwrap();
                if what == "a second name" {
                    std::fs::hard_link(&p, tmp.path().join("theirs")).unwrap();
                }
                if what == "a link to the lock" {
                    std::fs::remove_file(&p).unwrap();
                    std::os::unix::fs::symlink(LOCK_FILE, &p).unwrap();
                }
                let f = File::open(&p).unwrap();
                if what == "running" {
                    f.try_lock().unwrap();
                }
                let before = stamps(&p);
                act(&dir).unwrap();
                assert_eq!(stamps(&p), before, "{what}");
            }
        }
    }

    /// The wait for a maker that still runs ends with a stop, and nothing of
    /// that maker goes.
    #[test]
    fn a_stop_ends_the_wait_for_another_maker() {
        // Beside the lock, for a build and for a removal; and without a lock.
        for (locked, act) in [(true, MAKER), (true, REMOVER), (false, MAKER)] {
            let tmp = tempfile::tempdir().unwrap();
            let dir = tmp.path().join("deps");
            std::fs::create_dir(&dir).unwrap();
            if locked {
                mark(&dir);
            }
            let running = File::create(dir.join(MARK_TMP)).unwrap();
            running.try_lock().unwrap();
            let stop = std::sync::Arc::new(AtomicBool::new(false));
            let (s, (tx, waits)) = (stop.clone(), std::sync::mpsc::channel());
            ON_STEP.set(Some(Box::new(move |what| {
                if what == format!("wait for {MARK_TMP}") {
                    tx.send(()).unwrap();
                    s.store(true, Ordering::SeqCst);
                }
            })));
            let done = act(&dir, &stop).map(drop);
            ON_STEP.set(None);
            assert_eq!(waits.try_iter().count(), 1, "{locked}: {done:?}");
            assert!(dir.join(MARK_TMP).exists());
            match done {
                Ok(()) => assert!(locked),
                Err(e) => assert!(!locked && format!("{e:#}").contains("stops"), "{e:#}"),
            }
        }
    }

    type Act = fn(&Path, &AtomicBool) -> Result<Option<Held>>;

    /// As a wake-up of the host begins.
    const MAKER: Act = |d, stop| {
        end_removal(&data_dir(d)?.unwrap(), d, None)?;
        take_or_make(d, Ids::current().euid, stop).map(Some)
    };
    const REMOVER: Act = |d, stop| super::remove_dir(d, stop).map(|()| None);

    enum At {
        Step(String),
        /// `None`: killed.
        End(Option<Result<Option<Held>, String>>),
    }

    /// A maker or a remover on a thread of its own that stands before each of
    /// its steps until it is told to go on or to die.
    struct Player {
        go: std::sync::mpsc::Sender<bool>,
        news: std::sync::mpsc::Receiver<At>,
        stop: std::sync::Arc<AtomicBool>,
        at: At,
    }

    #[derive(PartialEq, Clone, Copy)]
    enum Came {
        /// It took all the steps.
        There,
        /// It waits for a lock.
        Waits,
        Ended,
    }

    impl Player {
        fn start(dir: &Path, act: Act) -> Player {
            let (go, orders) = std::sync::mpsc::channel();
            let (tx, news) = std::sync::mpsc::channel();
            let stop = std::sync::Arc::new(AtomicBool::new(false));
            let (d, s) = (dir.to_path_buf(), stop.clone());
            std::thread::spawn(move || {
                let steps = tx.clone();
                ON_STEP.set(Some(Box::new(move |s| {
                    steps.send(At::Step(s.into())).unwrap();
                    if !orders.recv().unwrap_or(false) {
                        // A kill: it closes the files and does nothing else.
                        std::panic::resume_unwind(Box::new("killed"));
                    }
                })));
                let r = catch_unwind(AssertUnwindSafe(|| act(&d, &s)));
                let r = r.ok().map(|r| r.map_err(|e| format!("{e:#}")));
                let _ = tx.send(At::End(r));
            });
            let mut p = Player {
                go,
                news,
                stop,
                at: At::End(None),
            };
            p.look();
            p
        }

        fn look(&mut self) {
            let news = self.news.recv_timeout(Duration::from_secs(60));
            self.at = news.expect("a maker hangs");
        }

        fn go(&mut self, n: usize) -> Came {
            for _ in 0..n {
                if matches!(self.at, At::End(_)) {
                    return Came::Ended;
                }
                self.go.send(true).unwrap();
                self.look();
                if matches!(&self.at, At::Step(s) if s.starts_with("wait for")) {
                    return Came::Waits;
                }
            }
            match self.at {
                At::End(_) => Came::Ended,
                At::Step(_) => Came::There,
            }
        }

        /// Kill it where it stands; gives the step.
        fn kill(&mut self) -> Option<String> {
            let At::Step(s) = &self.at else {
                return None;
            };
            let s = s.clone();
            self.go.send(false).unwrap();
            self.look();
            assert!(matches!(self.at, At::End(None)));
            Some(s)
        }

        /// To its end, without waiting for a lock much longer.
        fn finish(&mut self) {
            while self.go(1) != Came::Ended {
                if matches!(&self.at, At::Step(s) if s.starts_with("wait for")) {
                    self.stop.store(true, Ordering::SeqCst);
                }
            }
        }

        fn held(&self) -> Option<&Held> {
            match &self.at {
                At::End(Some(Ok(h))) => h.as_ref(),
                _ => None,
            }
        }

        fn release(&mut self) {
            if self.held().is_some() {
                self.at = At::End(None);
            }
        }
    }

    /// Where a killed maker or remover stood, for both.
    type Kills = std::collections::BTreeSet<(Option<String>, Option<String>)>;

    /// A copy in `to` of the state that kills leave in `data`; which names are
    /// one file is part of it.
    fn copy_state(data: &Path, to: &Path) {
        let ino = |p: &Path| std::fs::metadata(p).map(|m| m.ino()).ok();
        for n in names(data) {
            let (from, to) = (data.join(&n), to.join(&n));
            if from.is_dir() {
                std::fs::create_dir(&to).unwrap();
                copy_state(&from, &to);
            } else if n == MARK_TMP && ino(&from) == ino(&data.join(LOCK_FILE)) {
                // `lock` may not be there yet: it is copied by either.
                let lock = to.with_file_name(LOCK_FILE);
                std::fs::write(&lock, std::fs::read(&from).unwrap()).unwrap();
                std::fs::hard_link(&lock, &to).unwrap();
            } else if !to.exists() {
                std::fs::write(&to, std::fs::read(&from).unwrap()).unwrap();
            }
        }
    }

    /// All plays of `acts` from the state that `start` leaves: the first goes
    /// `i` steps, the second `j`, the first `k` more and is killed there, then
    /// the second `l` more and is killed there; each number up to the one with
    /// which it ends by itself instead. One that waits for a lock lets the
    /// other go on. After each play, the next build works at once, and so does
    /// a removal. Gives the number of plays, the kills and the states left.
    fn all_plays(
        start: Start,
        acts: [Act; 2],
    ) -> (usize, Kills, std::collections::BTreeSet<Vec<String>>) {
        let (mut plays, mut kills) = (0, Kills::new());
        let mut states = std::collections::BTreeSet::new();
        let mut t = [0usize; 4];
        loop {
            let tmp = tempfile::tempdir().unwrap();
            let [data, copy] = ["data", "copy"].map(|n| tmp.path().join(n));
            std::fs::create_dir(&data).unwrap();
            std::fs::create_dir(&copy).unwrap();
            let dir = data.join("deps");
            start(&dir);
            let mut a = Player::start(&dir, acts[0]);
            // Which numbers can no longer grow.
            let mut full = [a.go(t[0]) != Came::There, false, false, false];
            let mut b = Player::start(&dir, acts[1]);
            full[1] = b.go(t[1]) != Came::There;
            let mut killed = (None, None);
            match a.go(t[2]) {
                Came::There => killed.0 = a.kill(),
                // It keeps the lock in every other play.
                Came::Ended if (t[0] + t[1] + t[3]) % 2 == 0 => a.release(),
                Came::Ended | Came::Waits => {}
            }
            full[2] = killed.0.is_none();
            if a.held().is_some() {
                b.stop.store(true, Ordering::SeqCst);
            }
            match b.go(t[3]) {
                Came::There => killed.1 = b.kill(),
                Came::Ended => {}
                // Its turn comes when the other is through.
                Came::Waits => {
                    a.finish();
                    a.release();
                    b.finish();
                }
            }
            full[3] = killed.1.is_none();
            if b.held().is_some() {
                a.stop.store(true, Ordering::SeqCst);
            }
            a.finish();
            let what = format!("{t:?} {killed:?}");
            assert!(
                a.held().is_none() || b.held().is_none(),
                "{what}: both hold"
            );
            for h in [&a, &b].into_iter().filter_map(Player::held) {
                assert!(is_at(&h.dir, c"lock", &h.lock).unwrap(), "{what}");
                let text = std::fs::read(dir.join(LOCK_FILE)).unwrap();
                assert_eq!(text, LOCK_MARK, "{what}");
            }
            a.release();
            b.release();
            let mut left = names(&dir);
            left.extend(names(&data));
            left.sort();
            let what = format!("{what} left {left:?}");
            copy_state(&data, &copy);
            // By itself, at the first try.
            let works = |data: &Path, next: Act| {
                let dir = data.join("deps");
                if let Err(e) = next(&dir, &GO_ON) {
                    panic!("{what}: {e:#}");
                }
                (names(data), names(&dir))
            };
            let made = (vec!["deps".to_string()], vec![LOCK_FILE.to_string()]);
            assert_eq!(works(&data, MAKER), made, "{what}");
            let text = std::fs::read(dir.join(LOCK_FILE)).unwrap();
            assert_eq!(text, LOCK_MARK, "{what}");
            let was = is_left(&copy.join("deps"));
            let (beside, inside) = works(&copy, REMOVER);
            // Without the mark nothing in `deps/` is removed: there may be the
            // start of one, which the next build takes.
            assert!(!was || beside.is_empty() || inside == [MARK_TMP], "{what}");
            assert_eq!(works(&copy, MAKER), made, "{what}");
            states.insert(left);
            kills.insert(killed);
            plays += 1;
            // The next four numbers.
            let Some(n) = (0..4).rev().find(|n| !full[*n]) else {
                return (plays, kills, states);
            };
            t[n] += 1;
            t[n + 1..].fill(0);
        }
    }

    type Start = fn(&Path);

    /// The states a play starts from: what one that was killed before leaves.
    const STARTS: [(&str, Start); 5] = [
        ("nothing", |_| {}),
        ("a begun mark", |d| {
            std::fs::create_dir(d).unwrap();
            std::fs::write(d.join(MARK_TMP), &LOCK_MARK[..7]).unwrap();
        }),
        ("two names", |d| {
            std::fs::create_dir(d).unwrap();
            mark(d);
            std::fs::hard_link(d.join(LOCK_FILE), d.join(MARK_TMP)).unwrap();
        }),
        ("a mark of a loser", |d| {
            std::fs::create_dir(d).unwrap();
            mark(d);
            std::fs::write(d.join(MARK_TMP), "").unwrap();
        }),
        ("a removal", |d| {
            std::fs::create_dir(d).unwrap();
            std::fs::write(removed_mark(d), LOCK_MARK).unwrap();
        }),
    ];

    fn play(start: usize, acts: [Act; 2]) {
        let (what, start) = STARTS[start];
        let (plays, kills, states) = all_plays(start, acts);
        let both = kills.iter().filter(|(a, b)| a.is_some() && b.is_some());
        let both = both.count();
        eprintln!(
            "{what}: {plays} plays, {} pairs of kills, {both} of both, left {states:?}",
            kills.len()
        );
        // A removal has nothing to do where there is nothing of the program.
        let ends = acts[0] as usize == REMOVER as usize && start as usize != STARTS[2].1 as usize;
        assert!(both > 4 || ends, "{what}: {kills:?}");
    }

    /// Two makers, or a maker and a removal of another process, each killed at
    /// every step of every play: the next build goes on by itself. (A test for
    /// each start, so that they run side by side.)
    macro_rules! plays {
        ($($name:ident: $start:literal, $acts:expr;)*) => {$(
            #[test]
            fn $name() {
                play($start, $acts);
            }
        )*};
    }

    plays! {
        two_killed_makers_from_nothing: 0, [MAKER, MAKER];
        two_killed_makers_from_a_begun_mark: 1, [MAKER, MAKER];
        two_killed_makers_from_two_names: 2, [MAKER, MAKER];
        two_killed_makers_from_a_mark_of_a_loser: 3, [MAKER, MAKER];
        two_killed_makers_from_a_removal: 4, [MAKER, MAKER];
        a_killed_maker_and_a_killed_removal_from_nothing: 0, [MAKER, REMOVER];
        a_killed_maker_and_a_killed_removal_from_a_begun_mark: 1, [MAKER, REMOVER];
        a_killed_maker_and_a_killed_removal_from_two_names: 2, [MAKER, REMOVER];
        a_killed_maker_and_a_killed_removal_from_a_mark_of_a_loser: 3, [MAKER, REMOVER];
        a_killed_maker_and_a_killed_removal_from_a_removal: 4, [MAKER, REMOVER];
        a_killed_removal_and_a_killed_maker_from_nothing: 0, [REMOVER, MAKER];
        a_killed_removal_and_a_killed_maker_from_a_begun_mark: 1, [REMOVER, MAKER];
        a_killed_removal_and_a_killed_maker_from_two_names: 2, [REMOVER, MAKER];
        a_killed_removal_and_a_killed_maker_from_a_mark_of_a_loser: 3, [REMOVER, MAKER];
        a_killed_removal_and_a_killed_maker_from_a_removal: 4, [REMOVER, MAKER];
    }

    // ---- what the review planted

    /// A stop reaches the wait for the lock from a wake-up of the builds and
    /// from the removal with the setting off.
    #[test]
    fn a_stop_reaches_every_wait_for_the_lock() {
        let tmp = tempfile::tempdir().unwrap();
        let cfg = host_config(tmp.path());
        let dir = cfg.deps_dir();
        let _held = make(&dir).unwrap();
        let signal = std::sync::Arc::new(Signal::default());
        let waits_of = |f: &dyn Fn()| {
            signal.stop.store(false, Ordering::SeqCst);
            let (tx, waits) = std::sync::mpsc::channel();
            let s = signal.clone();
            ON_STEP.set(Some(Box::new(move |what| {
                if what == "wait for lock" {
                    tx.send(()).unwrap();
                    s.stop();
                }
            })));
            f();
            ON_STEP.set(None);
            waits.try_iter().count()
        };
        let host = Host::new(&cfg, Box::new(NoGraph)).unwrap();
        let build = || {
            let out = host.run_once(&Mutex::default(), &signal.stop);
            assert_eq!(out, Outcome::Stopped);
        };
        assert_eq!(waits_of(&build), 1);
        let removal = || remove_unused(&dir, &Timing::default(), &signal);
        assert_eq!(waits_of(&removal), 1);
    }

    struct NoGraph;

    impl GraphBuilder for NoGraph {
        fn format(&self) -> &str {
            "none"
        }
        fn build(&self, _: &BuildInput<'_>) -> Result<PathBuf> {
            bail!("no builder")
        }
    }

    fn host_config(data: &Path) -> Config {
        Config::parse(&format!(
            "data_dir = {data:?}\nroles = [\"index\"]\n[serve]\nlisten = \"127.0.0.1:0\"\n\
             [auth]\nmode = \"static\"\nstatic_tokens = \"/nonexistent\"\n"
        ))
        .unwrap()
    }

    /// A directory that cannot be listed is not an empty one: neither
    /// `lost+found` nor `deps/` itself.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_directory_that_cannot_be_listed_is_not_empty() {
        let tmp = tempfile::tempdir().unwrap();
        let (dir, me) = (tmp.path().join("deps"), Ids::current().euid);
        std::fs::create_dir_all(dir.join(LOST_FOUND)).unwrap();
        let of = open_dir(&dir).unwrap();
        assert!(is_lost_found(&of, me));
        let before = stamps(&dir);
        let d = dir.clone();
        let r = std::thread::spawn(move || {
            refuse(libc::SYS_getdents64, libc::EIO)
                .then(|| (is_lost_found(&of, me), make(&d).map(drop)))
        });
        let Some((lost, made)) = r.join().unwrap() else {
            eprintln!("NOT CHECKED: this system has no seccomp filters");
            return;
        };
        assert!(!lost, "an error is no empty directory");
        let e = format!("{:#}", made.expect_err("not listed"));
        assert!(e.contains("listing") && e.contains("os error 5"), "{e}");
        assert_eq!(stamps(&dir), before);
        // Nor when it cannot be opened, but for want of the right to.
        let of = open_dir(&dir).unwrap();
        let lost = std::thread::spawn(move || {
            refuse(libc::SYS_openat, libc::EMFILE).then(|| is_lost_found(&of, me))
        });
        assert_eq!(lost.join().unwrap(), Some(false));
    }

    /// A file system without hard links gets no graph. The log says so in the
    /// words of the operator guide, nothing is left but the empty directory,
    /// and the builds go on by themselves once there are hard links.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_file_system_without_hard_links_gets_no_graph() {
        const SAYS: &str = "has no hard links";
        for errno in [libc::EPERM, libc::EOPNOTSUPP, libc::ENOSYS, libc::EMLINK] {
            let tmp = tempfile::tempdir().unwrap();
            let cfg = host_config(tmp.path());
            let c = cfg.clone();
            let r = std::thread::spawn(move || {
                refuse(libc::SYS_linkat, errno).then(|| {
                    let host = Host::new(&c, Box::new(NoGraph)).unwrap();
                    let wake = || host.run_once(&Mutex::default(), &GO_ON);
                    [wake(), wake()]
                })
            });
            let Some(outs) = r.join().unwrap() else {
                eprintln!("NOT CHECKED: this system has no seccomp filters");
                return;
            };
            for out in outs {
                let Outcome::Failed(e) = out else {
                    panic!("{out:?}");
                };
                assert!(e.contains(SAYS) && e.contains("search"), "{e}");
                assert!(e.contains(&format!("os error {errno}")), "{e}");
            }
            assert!(names(&cfg.deps_dir()).is_empty());
            let host = Host::new(&cfg, Box::new(NoGraph)).unwrap();
            let out = host.run_once(&Mutex::default(), &GO_ON);
            assert_eq!(out, Outcome::NoGeneration);
        }
        let guide = include_str!("../../../docs/operator-guide.md");
        assert!(guide.contains(SAYS), "the guide lacks the words of the log");
    }

    // ---- what a second review planted

    /// `f` on a thread of its own, whose calls [`refuse`] may break for good;
    /// `None`, and it says so, where the system has no such filters.
    #[cfg(target_os = "linux")]
    fn broken<T: Send + 'static>(
        call: libc::c_long,
        errno: c_int,
        f: impl FnOnce() -> T + Send + 'static,
    ) -> Option<T> {
        let r = std::thread::spawn(move || refuse(call, errno).then(f));
        let r = r.join().unwrap();
        if r.is_none() {
            eprintln!("NOT CHECKED: this system has no seccomp filters");
        }
        r
    }

    /// `deps/` of `cfg` with the graph `graph-1.db`, whole and in use.
    fn with_graph(cfg: &Config) -> PathBuf {
        let dir = cfg.deps_dir();
        drop(make(&dir).unwrap());
        std::fs::write(dir.join("graph-1.db"), "graph").unwrap();
        let c = Current {
            len: 5,
            blake3: blake3::hash(b"graph").to_hex().to_string(),
            ..current()
        };
        std::fs::write(dir.join(CURRENT_FILE), serde_json::to_vec(&c).unwrap()).unwrap();
        dir
    }

    /// The fixture repositories, published as a generation in the index of `cfg`.
    fn publish_index(root: &Path, cfg: &Config) {
        let m = lanternfish_core::fixtures::build(&root.join("fixtures")).unwrap();
        std::fs::create_dir_all(cfg.index_dir()).unwrap();
        let mut engine = lanternfish_index::SpikeEngine::legacy_d2();
        lanternfish_core::Engine::index(&mut engine, &m, &cfg.index_dir()).unwrap();
    }

    /// Runs a step of the test in the place of a build.
    struct Does<F>(F);

    impl<F: Fn(&Path) -> Result<PathBuf> + Send> GraphBuilder for Does<F> {
        fn format(&self) -> &str {
            "does"
        }
        fn build(&self, input: &BuildInput<'_>) -> Result<PathBuf> {
            (self.0)(input.out_dir)
        }
    }

    fn does(cfg: &Config, f: impl Fn(&Path) -> Result<PathBuf> + Send + 'static) -> Host {
        Host::with_free_space(cfg, Box::new(Does(f)), Box::new(|_| Some(u64::MAX))).unwrap()
    }

    /// A read that fails says nothing about the graph: it stays, the error is
    /// reported, and the next try finds it. At each place where it is read: the
    /// record at the start of a wake-up, the graph at the first one, and the
    /// record again after a build.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_graph_that_cannot_be_read_now_stays() {
        for at in ["look again at lock", "remove CURRENT.tmp", "the build"] {
            let tmp = tempfile::tempdir().unwrap();
            let cfg = host_config(&tmp.path().join("data"));
            std::fs::create_dir(tmp.path().join("data")).unwrap();
            let dir = with_graph(&cfg);
            std::fs::write(dir.join(CURRENT_TMP), "").unwrap();
            publish_index(tmp.path(), &cfg);
            let c = cfg.clone();
            let out = std::thread::spawn(move || {
                let fail = || assert!(refuse(libc::SYS_read, libc::EIO));
                ON_STEP.set(Some(Box::new(move |s| {
                    if s == at {
                        fail();
                    }
                })));
                let host = does(&c, move |_| {
                    fail();
                    bail!("os error 5 in a builder")
                });
                host.run_once(&Mutex::default(), &GO_ON)
            });
            let Ok(out) = out.join() else {
                eprintln!("NOT CHECKED: this system has no seccomp filters");
                return;
            };
            let Outcome::Failed(e) = out else {
                panic!("{at}: {out:?}");
            };
            assert!(e.contains("os error 5"), "{at}: {e}");
            let mut left = names(&dir);
            left.retain(|n| n != CURRENT_TMP && n != OUT_DIR);
            left.sort();
            assert_eq!(left, [CURRENT_FILE, "graph-1.db", LOCK_FILE], "{at}");
            let host = does(&cfg, |_| bail!("next"));
            let out = host.run_once(&Mutex::default(), &GO_ON);
            assert_eq!(out, Outcome::Failed("next".into()), "{at}");
            assert!(dir.join("graph-1.db").exists(), "{at}");
        }
    }

    /// `deps/` that is swapped for another folder during a build: nothing in
    /// that one is written, replaced or taken for the graph.
    #[test]
    fn a_build_writes_nothing_to_a_folder_that_takes_the_place() {
        for at in [
            "the build",
            "sync out",
            "rename to graph-2.db",
            "sync CURRENT.tmp",
            "rename to CURRENT",
        ] {
            let tmp = tempfile::tempdir().unwrap();
            let cfg = host_config(&tmp.path().join("data"));
            std::fs::create_dir(tmp.path().join("data")).unwrap();
            let dir = with_graph(&cfg);
            publish_index(tmp.path(), &cfg);
            let (tx, theirs) = std::sync::mpsc::channel();
            let (d, aside) = (dir.clone(), tmp.path().join("aside"));
            let swap = move || {
                std::fs::rename(&d, &aside).unwrap();
                std::fs::create_dir_all(d.join("build")).unwrap();
                for f in [
                    "build/out",
                    "graph-1.db",
                    "graph-2.db",
                    "CURRENT.tmp",
                    "CURRENT",
                ] {
                    std::fs::write(d.join(f), "theirs").unwrap();
                }
                tx.send(stamps(&d)).unwrap();
            };
            let s = swap.clone();
            ON_STEP.set(Some(Box::new(move |what| {
                if what == at {
                    s();
                }
            })));
            let host = does(&cfg, move |out| {
                std::fs::write(out.join("out"), "new").unwrap();
                if at == "the build" {
                    swap();
                }
                Ok(out.join("out"))
            });
            let out = host.run_once(&Mutex::default(), &GO_ON);
            ON_STEP.set(None);
            assert_eq!(stamps(&dir), theirs.try_recv().expect("swapped"), "{at}");
            // What is not in `data_dir/deps` is no graph.
            assert!(matches!(out, Outcome::Failed(_)), "{at}: {out:?}");
        }
    }

    /// Generations that follow each other faster than their manifests are read
    /// end the reading: after so many, with an error that says so; and with a
    /// stop, at once.
    #[test]
    fn generations_without_end_end_the_reading() {
        for stops in [false, true] {
            let tmp = tempfile::tempdir().unwrap();
            let cfg = host_config(tmp.path());
            publish_index(tmp.path(), &cfg);
            let index = cfg.index_dir();
            let stop = std::sync::Arc::new(AtomicBool::new(false));
            let reads = std::rc::Rc::new(std::cell::Cell::new(0));
            let (s, n) = (stop.clone(), reads.clone());
            ON_STEP.set(Some(Box::new(move |what| {
                // (An end, for the test to fail and not to hang.)
                if what == "read manifests" && n.get() < 1000 {
                    n.set(n.get() + 1);
                    // The copy of the last one goes, and the next is there.
                    let current = index.join("CURRENT");
                    let mut v: Value =
                        serde_json::from_slice(&std::fs::read(&current).unwrap()).unwrap();
                    let next = v["generation"].as_u64().unwrap() + 1;
                    let _ = std::fs::remove_dir_all(index.join("manifests"));
                    v["generation"] = next.into();
                    v["manifest"]["path"] = format!("manifests/m-{next}.json").into();
                    std::fs::write(&current, v.to_string()).unwrap();
                    s.store(stops && n.get() == 3, Ordering::SeqCst);
                }
            })));
            let host = does(&cfg, |_| bail!("no manifest to build from"));
            let out = host.run_once(&Mutex::default(), &stop);
            ON_STEP.set(None);
            if stops {
                assert_eq!((out, reads.get()), (Outcome::Stopped, 3));
                continue;
            }
            assert!((3..100).contains(&reads.get()), "{} reads", reads.get());
            let Outcome::Failed(e) = out else {
                panic!("{out:?}");
            };
            assert!(e.contains("newer generation"), "{e}");
        }
    }

    /// Where the owner cannot set a mode, the file system is the reason, and
    /// the log says so in the words of the operator guide.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_file_system_without_modes_is_named_as_the_reason() {
        const SAYS: &str = "keeps no modes";
        for errno in [libc::EPERM, libc::EOPNOTSUPP, libc::ENOSYS] {
            let tmp = tempfile::tempdir().unwrap();
            let cfg = host_config(tmp.path());
            let c = cfg.clone();
            let wake = move || {
                let host = Host::new(&c, Box::new(NoGraph)).unwrap();
                host.run_once(&Mutex::default(), &GO_ON)
            };
            let Some(out) = broken(libc::SYS_fchmod, errno, wake) else {
                return;
            };
            let Outcome::Failed(e) = out else {
                panic!("{out:?}");
            };
            for part in [SAYS, "file system", "hard links", "search"] {
                assert!(e.contains(part), "{part}: {e}");
            }
            assert!(e.contains(&format!("os error {errno}")), "{e}");
            assert!(names(&cfg.deps_dir()).is_empty());
        }
        let guide = include_str!("../../../docs/operator-guide.md");
        assert!(guide.contains(SAYS), "the guide lacks the words of the log");
        // Any other error is told as it is.
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("deps");
        let made = broken(libc::SYS_fchmod, libc::EIO, move || {
            make(&dir).map(drop).map_err(|e| format!("{e:#}"))
        });
        if let Some(made) = made {
            let e = made.expect_err("the mode is not set");
            assert!(e.contains("setting the mode") && !e.contains(SAYS), "{e}");
        }
    }

    /// A file that takes the place of the moved mark before that is removed
    /// stays, whatever is in it.
    #[test]
    fn a_file_that_takes_the_place_of_the_moved_mark_stays() {
        for text in [&b"theirs"[..], LOCK_MARK] {
            let tmp = tempfile::tempdir().unwrap();
            let dir = tmp.path().join("deps");
            drop(make(&dir).unwrap());
            let (gone, aside) = (removed_mark(&dir), tmp.path().join("aside"));
            let g = gone.clone();
            ON_STEP.set(Some(Box::new(move |s| {
                if s == "remove deps.removed" {
                    std::fs::rename(&g, &aside).unwrap();
                    std::fs::write(&g, text).unwrap();
                }
            })));
            let done = remove_dir(&dir);
            ON_STEP.set(None);
            done.unwrap();
            assert_eq!(std::fs::read(&gone).ok().as_deref(), Some(text));
            assert!(!dir.exists());
        }
    }

    /// A disk that fails says nothing about what is there: no look takes that
    /// for "nothing", and a start then has something to remove.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_look_that_fails_is_not_nothing() {
        let tmp = tempfile::tempdir().unwrap();
        let (dir, euid) = (tmp.path().join("deps"), Ids::current().euid);
        let held = make(&dir).unwrap();
        let failed = |r: std::io::Result<bool>| r.map_err(|e| e.raw_os_error());
        const EIO: Result<bool, Option<c_int>> = Err(Some(libc::EIO));
        assert!(is_at(&held.dir, c"lock", &held.lock).unwrap());
        assert!(!is_at(&held.dir, MARK_TMP_AT, &held.lock).unwrap());
        let d = dir.clone();
        // The looks below an open directory.
        let below = broken(libc::SYS_newfstatat, libc::EIO, move || {
            assert_eq!(failed(is_at(&held.dir, c"lock", &held.lock)), EIO);
            assert_eq!(failed(begun(&held.dir, euid).map(|b| b.is_some())), EIO);
            drop(held);
            assert!(is_left(&d));
            let e = |r: Result<()>| format!("{:#}", r.expect_err("no look"));
            for e in [e(make(&d).map(drop)), e(remove_dir(&d))] {
                assert!(e.contains("os error 5"), "{e}");
            }
            // Another user's `deps/` is not even looked into.
            assert!(take(&d, euid + 1).unwrap().is_none());
        });
        if below.is_none() {
            return;
        }
        assert_eq!(names(&dir), [LOCK_FILE]);
        // The looks by path: at the moved mark.
        std::fs::remove_file(dir.join(LOCK_FILE)).unwrap();
        assert!(!is_left(&dir));
        std::fs::write(removed_mark(&dir), LOCK_MARK).unwrap();
        let d = dir.clone();
        broken(libc::SYS_statx, libc::EIO, move || {
            assert!(is_left(&d));
            let e = format!("{:#}", remove_dir(&d).expect_err("no look"));
            assert!(
                e.contains("deps.removed") && e.contains("os error 5"),
                "{e}"
            );
        });
        assert!(removed_mark(&dir).exists());
        // And an opening that fails, of `deps/` itself.
        std::fs::remove_file(removed_mark(&dir)).unwrap();
        assert_eq!(
            broken(libc::SYS_openat, libc::EIO, move || is_left(&dir)),
            Some(true)
        );
    }

    /// A lock that the system cannot set is not one that another build holds:
    /// it is not waited for, and the error says what failed.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_lock_that_fails_is_not_a_held_one() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("deps");
        drop(make(&dir).unwrap());
        let done = broken(libc::SYS_flock, libc::ENOLCK, move || {
            let (tx, waits) = std::sync::mpsc::channel();
            ON_STEP.set(Some(Box::new(move |s| {
                if s == "wait for lock" {
                    tx.send(()).unwrap();
                }
            })));
            let e = remove_dir(&dir).expect_err("no lock");
            ON_STEP.set(None);
            (format!("{e:#}"), waits.try_iter().count())
        });
        let Some((e, waits)) = done else {
            return;
        };
        assert!(e.contains("locking") && e.contains("os error 37"), "{e}");
        assert!(!e.contains("another build"), "{e}");
        assert_eq!(waits, 0);
    }

    /// A file is read from its start however often it was read before: the
    /// start of the mark that became another text while it was waited for is
    /// not taken for an empty one.
    #[test]
    fn a_file_is_read_from_its_start_each_time() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("deps");
        std::fs::create_dir(&dir).unwrap();
        let p = dir.join(MARK_TMP);
        std::fs::write(&p, &LOCK_MARK[..6]).unwrap();
        let mut maker = Some(File::open(&p).unwrap());
        maker.as_ref().unwrap().try_lock().unwrap();
        let at = p.clone();
        ON_STEP.set(Some(Box::new(move |s| {
            if s == format!("wait for {MARK_TMP}") && maker.is_some() {
                std::fs::write(&at, "theirs").unwrap();
                maker = None;
            }
        })));
        let made = make(&dir).map(drop);
        ON_STEP.set(None);
        assert_eq!(std::fs::read(&p).ok().as_deref(), Some(&b"theirs"[..]));
        assert!(made.is_err());
    }

    // ---- what a third review planted

    /// Ends the hooks of this thread, also when the test fails.
    struct Unhook;

    impl Drop for Unhook {
        fn drop(&mut self) {
            ON_CALL.set(None);
            ON_STEP.set(None);
        }
    }

    fn on_call(f: impl FnMut(&str, Moment) -> Option<c_int> + 'static) -> Unhook {
        ON_CALL.set(Some(Box::new(f)));
        Unhook
    }

    /// A builder that writes `new`.
    fn builds(cfg: &Config) -> Host {
        does(cfg, |out| {
            std::fs::write(out.join("out"), "new").unwrap();
            Ok(out.join("out"))
        })
    }

    fn wake(host: &Host) -> Outcome {
        host.run_once(&Mutex::default(), &GO_ON)
    }

    /// Until a sync after the new `CURRENT` has succeeded, the older graph
    /// stays: at the end of that build, in the next try, and in another
    /// process. And nobody says that all is as it should be without a sync.
    #[test]
    fn the_older_graph_stays_until_a_sync_succeeds() {
        for restarts in [false, true] {
            let tmp = tempfile::tempdir().unwrap();
            let cfg = host_config(&tmp.path().join("data"));
            std::fs::create_dir(tmp.path().join("data")).unwrap();
            let dir = with_graph(&cfg);
            publish_index(tmp.path(), &cfg);
            let mut host = builds(&cfg);
            // The syncs of `deps/` fail from the rename of `CURRENT` on.
            let mut renamed = false;
            let hook = on_call(move |call, moment| {
                renamed |= (call, moment) == ("rename to CURRENT", Moment::Done);
                (renamed && call == "sync deps").then_some(libc::EIO)
            });
            for n in 0..3 {
                let out = wake(&host);
                assert!(
                    matches!(&out, Outcome::Failed(e) if e.contains("syncing")),
                    "{n}: {out:?}"
                );
                assert_eq!(read_current(&dir).unwrap().unwrap().file, "graph-2.db");
                for f in ["graph-1.db", "graph-2.db"] {
                    assert!(dir.join(f).exists(), "{n}: {f}");
                }
                if restarts {
                    host = builds(&cfg);
                }
            }
            drop(hook);
            // Once it succeeds, only the graph in use is left.
            assert_eq!(wake(&host), Outcome::Unchanged);
            let mut left = names(&dir);
            left.sort();
            assert_eq!(left, [CURRENT_FILE, "graph-2.db", LOCK_FILE]);
        }
    }

    /// Not even a sync right after the one that failed is enough: the system may
    /// tell of an error once. The older graph waits for the next wake-up. What
    /// is no graph goes at once.
    #[test]
    fn one_failed_sync_keeps_the_older_graph_to_the_next_wake_up() {
        let tmp = tempfile::tempdir().unwrap();
        let cfg = host_config(&tmp.path().join("data"));
        std::fs::create_dir(tmp.path().join("data")).unwrap();
        let dir = with_graph(&cfg);
        publish_index(tmp.path(), &cfg);
        let mut renamed = false;
        let hook = on_call(move |call, moment| {
            renamed |= (call, moment) == ("rename to CURRENT", Moment::Done);
            let fails = renamed && call == "sync deps";
            renamed &= !fails;
            fails.then_some(libc::EIO)
        });
        let host = builds(&cfg);
        assert!(matches!(wake(&host), Outcome::Failed(_)));
        drop(hook);
        let mut left = names(&dir);
        left.sort();
        assert_eq!(left, [CURRENT_FILE, "graph-1.db", "graph-2.db", LOCK_FILE]);
        assert_eq!(wake(&host), Outcome::Unchanged);
        assert!(!dir.join("graph-1.db").exists());
    }

    /// A builder gets no path that leads to a folder of others by then.
    #[test]
    fn no_builder_starts_in_a_folder_that_takes_the_place() {
        let tmp = tempfile::tempdir().unwrap();
        let cfg = host_config(&tmp.path().join("data"));
        std::fs::create_dir(tmp.path().join("data")).unwrap();
        let dir = with_graph(&cfg);
        publish_index(tmp.path(), &cfg);
        let (d, aside) = (dir.clone(), tmp.path().join("aside"));
        let _hook = on_call(move |call, moment| {
            if (call, moment) == ("mkdir build", Moment::Done) {
                std::fs::rename(&d, &aside).unwrap();
                std::fs::create_dir_all(d.join("build")).unwrap();
            }
            None
        });
        let host = does(&cfg, |_| panic!("the builder runs"));
        let out = wake(&host);
        let Outcome::Failed(e) = out else {
            panic!("{out:?}");
        };
        assert!(e.contains("replaced"), "{e}");
        assert_eq!(names(&dir), ["build"]);
    }

    /// `CURRENT.tmp` is a new file or none: what takes the name is not written to.
    #[test]
    fn a_file_in_the_place_of_the_new_current_is_not_written_to() {
        let tmp = tempfile::tempdir().unwrap();
        let cfg = host_config(&tmp.path().join("data"));
        std::fs::create_dir(tmp.path().join("data")).unwrap();
        let dir = with_graph(&cfg);
        publish_index(tmp.path(), &cfg);
        let theirs = tmp.path().join("theirs");
        std::fs::write(&theirs, "theirs").unwrap();
        let (d, t) = (dir.clone(), theirs.clone());
        let _hook = on_call(move |call, moment| {
            if (call, moment) == ("open CURRENT.tmp", Moment::Before) {
                std::fs::hard_link(&t, d.join(CURRENT_TMP)).unwrap();
            }
            None
        });
        assert!(matches!(wake(&builds(&cfg)), Outcome::Failed(_)));
        assert_eq!(std::fs::read(&theirs).unwrap(), b"theirs");
        assert!(serves(&dir));
    }

    /// A graph that could not be compared with its hash is compared at the next
    /// wake-up.
    #[test]
    fn a_check_that_fails_is_made_again() {
        let tmp = tempfile::tempdir().unwrap();
        let cfg = host_config(&tmp.path().join("data"));
        std::fs::create_dir(tmp.path().join("data")).unwrap();
        let dir = with_graph(&cfg);
        publish_index(tmp.path(), &cfg);
        assert!(matches!(wake(&builds(&cfg)), Outcome::Built(_)));
        std::fs::write(dir.join("graph-2.db"), "bad").unwrap();
        let host = builds(&cfg);
        let hook = on_call(|call, _| (call == "read graph-2.db").then_some(libc::EIO));
        assert!(matches!(wake(&host), Outcome::Failed(_)));
        drop(hook);
        assert!(matches!(wake(&host), Outcome::Built(_)));
        assert!(serves(&dir));
    }

    /// `data_dir` that is exchanged for another during a removal, at each of
    /// its steps: nothing in the other one goes, an empty `deps/` neither.
    #[test]
    fn a_removal_stays_in_its_data_dir() {
        for n in 0.. {
            let tmp = tempfile::tempdir().unwrap();
            let [data, aside, other] = ["data", "aside", "other"].map(|n| tmp.path().join(n));
            let dir = data.join("deps");
            std::fs::create_dir_all(&dir).unwrap();
            std::fs::create_dir_all(other.join("deps")).unwrap();
            mark(&dir);
            for f in ["CURRENT", "graph-1.db"] {
                std::fs::write(dir.join(f), "x").unwrap();
            }
            let (tx, at) = std::sync::mpsc::channel();
            let (d, a, o, mut left) = (data.clone(), aside.clone(), other, n);
            ON_STEP.set(Some(Box::new(move |s| {
                if left == 0 {
                    std::fs::rename(&d, &a).unwrap();
                    std::fs::rename(&o, &d).unwrap();
                    tx.send((s.to_string(), stamps(&d.join("deps")))).unwrap();
                }
                left -= 1;
            })));
            let hook = Unhook;
            let done = remove_dir(&dir);
            drop(hook);
            let Ok((at, theirs)) = at.try_recv() else {
                assert!(n > 8, "{n}");
                break;
            };
            assert!(dir.exists(), "{at}: the empty directory of others");
            assert_eq!(stamps(&dir), theirs, "{at}");
            assert_eq!(names(&data), ["deps"], "{at}");
            // And the program's own goes as a whole.
            done.unwrap();
            assert!(names(&aside).is_empty(), "{at}: {:?}", names(&aside));
        }
    }

    /// What takes the name of a graph between the look and the opening is judged
    /// again.
    #[test]
    fn a_directory_that_comes_after_the_look_is_no_graph() {
        let tmp = tempfile::tempdir().unwrap();
        let p = tmp.path().join("graph-1.db");
        std::fs::write(&p, "graph").unwrap();
        let dir = open_dir(tmp.path()).unwrap();
        assert!(regular_at(&dir, c"graph-1.db").unwrap().is_some());
        let _hook = on_call(move |call, moment| {
            if (call, moment) == ("open graph-1.db", Moment::Before) {
                std::fs::remove_file(&p).unwrap();
                std::fs::create_dir(&p).unwrap();
            }
            None
        });
        assert!(regular_at(&dir, c"graph-1.db").unwrap().is_none());
    }

    /// Nobody holds a mark that may not be on disk.
    #[test]
    fn a_mark_that_is_not_synced_is_an_error() {
        for at in [format!("sync {MARK_TMP}"), "sync deps".into()] {
            let tmp = tempfile::tempdir().unwrap();
            let dir = tmp.path().join("deps");
            let hook = on_call(move |call, _| (call == at).then_some(libc::EIO));
            let e = format!("{:#}", make(&dir).expect_err("not synced"));
            assert!(e.contains("syncing"), "{e}");
            drop(hook);
            drop(make(&dir).unwrap());
            assert_eq!(names(&dir), [LOCK_FILE]);
        }
    }

    /// Only the directory that was emptied goes, not an empty one that takes its
    /// name.
    #[test]
    fn an_empty_directory_that_takes_the_place_stays() {
        for theirs in [false, true] {
            let tmp = tempfile::tempdir().unwrap();
            let dir = tmp.path().join("deps");
            drop(make(&dir).unwrap());
            if theirs {
                // Then the mark is removed where it is.
                std::fs::write(removed_mark(&dir), "theirs").unwrap();
            }
            let (d, aside) = (dir.clone(), tmp.path().join("aside"));
            let _hook = Unhook;
            ON_STEP.set(Some(Box::new(move |s| {
                if s == "remove deps" {
                    std::fs::rename(&d, &aside).unwrap();
                    std::fs::create_dir(&d).unwrap();
                }
            })));
            remove_dir(&dir).unwrap();
            assert!(dir.exists(), "{theirs}");
        }
    }

    /// A sync may fail for want of room: what is no graph goes before it.
    #[test]
    fn the_rest_goes_although_no_sync_succeeds() {
        let tmp = tempfile::tempdir().unwrap();
        let cfg = host_config(tmp.path());
        let dir = with_graph(&cfg);
        leave(&dir);
        let _hook = on_call(|call, _| (call == "sync deps").then_some(libc::ENOSPC));
        assert!(matches!(wake(&builds(&cfg)), Outcome::Failed(_)));
        let mut left = names(&dir);
        left.sort();
        assert_eq!(left, [CURRENT_FILE, "graph-1.db", "graph-7.db", LOCK_FILE]);
    }

    /// A `data_dir` that is named by a link is one like any other.
    #[test]
    fn a_data_dir_may_be_a_link() {
        let tmp = tempfile::tempdir().unwrap();
        let [data, link] = ["data", "link"].map(|n| tmp.path().join(n));
        std::fs::create_dir(&data).unwrap();
        std::os::unix::fs::symlink(&data, &link).unwrap();
        let dir = link.join("deps");
        drop(make(&dir).unwrap());
        assert!(is_left(&dir));
        remove_dir(&dir).unwrap();
        assert!(names(&data).is_empty());
        std::fs::write(removed_mark(&dir), LOCK_MARK).unwrap();
        assert!(is_left(&dir));
        remove_dir(&dir).unwrap();
        assert!(names(&data).is_empty());
    }

    /// The files that an error `reading ...` can be about, and what the guide
    /// calls them.
    const READ: [(&str, &str); 8] = [
        ("CURRENT", "`CURRENT`"),
        ("graph-1.db", "the graph"),
        ("graph-2.db", "the graph"),
        ("out", "the one just built"),
        ("lock", "`lock`"),
        (MARK_TMP, "`lanternfish-mark.tmp`"),
        ("deps", "`deps/` itself"),
        (REMOVED, "`deps.removed`"),
    ];

    /// An error `reading ...` is about one of [`READ`], or about the index.
    fn is_in_the_guide(e: &str) {
        let Some(what) = e.strip_prefix("reading ") else {
            return;
        };
        let what = what.split(": ").next().unwrap();
        let name = what.rsplit('/').next().unwrap();
        let known = READ.iter().any(|(file, _)| *file == name);
        assert!(known || what == "the published generation", "{e}");
    }

    #[test]
    fn the_guide_names_what_is_read() {
        let guide = include_str!("../../../docs/operator-guide.md");
        let row = guide
            .lines()
            .find(|l| l.starts_with("| `deps_build_failed`"));
        let (_, says) = row.unwrap().split_once("\"reading ...\"").unwrap();
        let index = "\"reading the published generation\"";
        for part in READ.iter().map(|(_, part)| *part).chain([index]) {
            assert!(says.contains(part), "{part}: {says}");
        }
        assert!(says.contains("\"syncing ...\""));
    }

    /// Another thread's child has a copy of the lock until its exec: that adds
    /// waits to the work of a maker, however many, and no step.
    #[test]
    fn a_wait_is_no_step_of_a_kill() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("deps");
        drop(make(&dir).unwrap());
        let steps = |waits: usize| {
            let work = || {
                let wait = Wait::new(&GO_ON);
                for _ in 0..waits {
                    wait.pause(&dir.join(LOCK_FILE), "is held").unwrap();
                }
                drop(make(&dir).unwrap());
            };
            (0..).find(|n| !killed_at(*n, work)).unwrap()
        };
        assert_eq!(steps(0), steps(3));
    }

    // ---- every call that fails, and a power loss at every moment

    /// The files of `data_dir` that a power loss leaves, with their content:
    /// `deps/<name>` and `<name>`. `deps` stands for the directory.
    type Disk = std::collections::BTreeMap<String, Vec<u8>>;

    /// A change of names that is not on disk for sure: it needs the sync of
    /// one of the directories `of` it.
    #[derive(Clone)]
    struct Change {
        of: Vec<&'static str>,
        names: Vec<(String, Option<Vec<u8>>)>,
    }

    impl Change {
        fn make(&self, to: &Disk) -> Disk {
            let mut to = to.clone();
            for (name, content) in &self.names {
                match content {
                    Some(c) => to.insert(name.clone(), c.clone()),
                    None => to.remove(name),
                };
            }
            to
        }
    }

    /// What is on disk for sure, and what else may be: a name is there after a
    /// sync of its directory, a content after a sync of the file, and of the
    /// changes since, any may be on disk without the others.
    struct Power {
        data: PathBuf,
        sure: Disk,
        since: Vec<Change>,
        /// The names as the program sees them, by inode.
        seen: std::collections::BTreeMap<String, u64>,
        /// The synced content of each inode.
        content: std::collections::BTreeMap<u64, Vec<u8>>,
        /// Every state that a power loss at any moment so far could leave.
        left: std::collections::BTreeSet<Disk>,
    }

    impl Power {
        /// All that is in `data` now is on disk.
        fn new(data: &Path) -> Power {
            let mut p = Power {
                data: data.to_path_buf(),
                sure: Disk::new(),
                since: Vec::new(),
                seen: Default::default(),
                content: Default::default(),
                left: Default::default(),
            };
            p.seen = p.look();
            for (name, ino) in &p.seen {
                let content = std::fs::read(data.join(name)).unwrap_or_default();
                p.content.insert(*ino, content.clone());
                p.sure.insert(name.clone(), content);
            }
            p.left.insert(p.sure.clone());
            p
        }

        fn look(&self) -> std::collections::BTreeMap<String, u64> {
            let mut seen = std::collections::BTreeMap::new();
            for (at, only) in [("", Some(["deps", REMOVED])), ("deps/", None)] {
                for n in names(&self.data.join(at)) {
                    let m = std::fs::symlink_metadata(self.data.join(at).join(&n)).unwrap();
                    if only.map_or(m.is_file(), |o| o.contains(&&*n)) {
                        seen.insert(format!("{at}{n}"), m.ino());
                    }
                }
            }
            seen
        }

        /// `call` was done.
        fn done(&mut self, call: &str) {
            let (what, name) = call.rsplit_once(' ').unwrap();
            let data = self.data.file_name().unwrap().to_str().unwrap();
            if what == "sync" {
                let of = match name {
                    "deps" => "deps/",
                    n if n == data => "",
                    n => {
                        // A file, in `deps/` or in `build/`.
                        let mut at = ["deps/build", "deps"].iter();
                        let p = at.find_map(|d| {
                            let p = self.data.join(d).join(n);
                            p.exists().then_some(p)
                        });
                        let p = p.expect(call);
                        let ino = std::fs::metadata(&p).unwrap().ino();
                        self.content.insert(ino, std::fs::read(&p).unwrap());
                        return;
                    }
                };
                for c in std::mem::take(&mut self.since) {
                    match c.of.contains(&of) {
                        true => self.sure = c.make(&self.sure),
                        false => self.since.push(c),
                    }
                }
                return;
            }
            let now = self.look();
            let all: std::collections::BTreeSet<_> = self.seen.keys().chain(now.keys()).collect();
            let mut change = Change {
                of: Vec::new(),
                names: Vec::new(),
            };
            for name in all {
                let (was, is) = (self.seen.get(name), now.get(name));
                if was == is {
                    continue;
                }
                if what == "open"
                    && let Some(ino) = is
                {
                    // Just made: the number may be that of a file that went.
                    self.content.remove(ino);
                }
                let content = |ino| self.content.get(ino).cloned().unwrap_or_default();
                change.names.push((name.clone(), is.map(content)));
                change
                    .of
                    .push(if name.contains('/') { "deps/" } else { "" });
            }
            self.seen = now;
            if change.names.is_empty() {
                return;
            }
            self.since.push(change);
            let mut may = std::collections::BTreeSet::from([self.sure.clone()]);
            for c in &self.since {
                let with: Vec<_> = may.iter().map(|d| c.make(d)).collect();
                may.extend(with);
            }
            self.left.extend(may);
        }
    }

    /// How a call fails.
    #[derive(Debug, Clone, Copy, PartialEq)]
    enum Fails {
        /// This time, before it does anything.
        Once(c_int),
        /// This time, and yet it is done.
        ButDone(c_int),
        /// From now on, each call of this kind to this file.
        Always(c_int),
        /// From now on, each call to anything.
        All(c_int),
    }

    const FAILS: [Fails; 9] = [
        Fails::Once(libc::EIO),
        Fails::Once(libc::EMFILE),
        Fails::Once(libc::EACCES),
        Fails::Once(libc::ENOSPC),
        Fails::ButDone(libc::EIO),
        Fails::Always(libc::EIO),
        Fails::Always(libc::EACCES),
        Fails::All(libc::EIO),
        Fails::All(libc::EACCES),
    ];

    /// The calls of `work` on `data`, in their order, with the one that `fault`
    /// names (the n-th of that name) failing; and what a power loss can leave.
    struct Watch {
        calls: std::rc::Rc<std::cell::RefCell<Vec<String>>>,
        power: std::rc::Rc<std::cell::RefCell<Power>>,
        fault: std::rc::Rc<Cell<bool>>,
        hit: std::rc::Rc<Cell<bool>>,
        _hook: Unhook,
    }

    impl Watch {
        fn new(data: &Path, fault: Option<(&str, usize, Fails)>) -> Watch {
            let fault = fault.map(|(call, n, how)| (call.to_string(), n, how));
            let calls = std::rc::Rc::new(std::cell::RefCell::new(Vec::<String>::new()));
            let power = std::rc::Rc::new(std::cell::RefCell::new(Power::new(data)));
            let on = std::rc::Rc::new(Cell::new(true));
            let hit = std::rc::Rc::new(Cell::new(false));
            let (c, p, o, h) = (calls.clone(), power.clone(), on.clone(), hit.clone());
            let hook = on_call(move |call, moment| {
                if moment == Moment::Before {
                    c.borrow_mut().push(call.to_string());
                } else {
                    p.borrow_mut().done(call);
                }
                let (name, n, how) = fault.as_ref().filter(|_| o.get())?;
                let count = c.borrow().iter().filter(|c| *c == name).count();
                let now = call == name && count == n + 1;
                let before = moment == Moment::Before;
                let errno = match *how {
                    Fails::Once(e) if now && before => e,
                    Fails::ButDone(e) if now && !before => e,
                    Fails::Always(e) if call == name && count > *n && before => e,
                    Fails::All(e) if before && (now || h.get()) => e,
                    _ => return None,
                };
                h.set(true);
                Some(errno)
            });
            Watch {
                calls,
                power,
                fault: on,
                hit,
                _hook: hook,
            }
        }

        /// Whether the fault came. One after the call needs a call that finds
        /// what it asks for, and how often a lock is tried is chance.
        fn was_hit(&self, call: &str, how: Fails) -> bool {
            self.hit.get() || matches!(how, Fails::ButDone(_)) || call.starts_with("lock")
        }

        /// The states that a power loss could have left until now.
        fn left(&self) -> std::collections::BTreeSet<Disk> {
            std::mem::take(&mut self.power.borrow_mut().left)
        }

        /// Each call as its name and how many of that name came before it.
        fn places(&self) -> Vec<(String, usize)> {
            let calls = self.calls.borrow();
            let nth = |i: usize| calls[..i].iter().filter(|c| **c == calls[i]).count();
            (0..calls.len())
                .map(|i| (calls[i].clone(), nth(i)))
                .collect()
        }
    }

    /// Whether `deps/` serves a graph that is as `CURRENT` says.
    fn serves(dir: &Path) -> bool {
        let Ok(Some(c)) = read_current(dir) else {
            return false;
        };
        let graph = std::fs::read(dir.join(&c.file)).unwrap();
        blake3::hash(&graph).to_hex().as_str() == c.blake3
    }

    /// What a kill, or an older program, leaves beside a graph.
    fn leave(dir: &Path) {
        std::fs::create_dir_all(dir.join("build/more")).unwrap();
        for f in ["CURRENT.tmp", "graph-7.db", "build/more/x"] {
            std::fs::write(dir.join(f), "left").unwrap();
        }
        // Deeper than there are folders open at a time.
        std::fs::create_dir_all(folder(&dir.join("build"), OPEN_LAST + 2)).unwrap();
        let _ = std::fs::hard_link(dir.join(LOCK_FILE), dir.join(MARK_TMP));
    }

    fn put(data: &Path, disk: &Disk) {
        for name in disk.keys() {
            if name == "deps" || name.starts_with("deps/") {
                std::fs::create_dir_all(data.join("deps")).unwrap();
            }
        }
        for (name, content) in disk.iter().filter(|(n, _)| *n != "deps") {
            std::fs::write(data.join(name), content).unwrap();
        }
    }

    fn show(disk: &Disk) -> String {
        let text = |(n, c): (&String, &Vec<u8>)| format!("{n}: {:?}", String::from_utf8_lossy(c));
        disk.iter().map(text).collect::<Vec<_>>().join("\n")
    }

    /// What the calls that fail were, for the log of the test.
    fn say(what: &str, places: &[(String, usize)], cases: usize, left: usize) {
        let mut calls: Vec<_> = places.iter().map(|(c, _)| c.as_str()).collect();
        calls.sort_unstable();
        calls.dedup();
        eprintln!(
            "{what}: {} places, {cases} cases, {left} states after a power loss: {}",
            places.len(),
            calls.join(", ")
        );
    }

    /// Whatever call fails in a wake-up that builds, and in one with nothing to
    /// build, however, and whenever the power goes: a whole graph is served
    /// after it, and the next wake-ups go on by themselves.
    fn no_graph_is_lost(builds_one: bool) {
        let tmp = tempfile::tempdir().unwrap();
        let data = tmp.path().join("data");
        let cfg = host_config(&data);
        std::fs::create_dir(&data).unwrap();
        publish_index(tmp.path(), &cfg);
        let dir = cfg.deps_dir();
        let start = || {
            let _ = std::fs::remove_dir_all(&dir);
            with_graph(&cfg);
            if !builds_one {
                assert!(matches!(wake(&builds(&cfg)), Outcome::Built(_)));
            }
            leave(&dir);
        };
        let ends = match builds_one {
            true => |o: &Outcome| matches!(o, Outcome::Built(_)),
            false => |o: &Outcome| *o == Outcome::Unchanged,
        };
        start();
        let watch = Watch::new(&data, None);
        assert!(ends(&wake(&builds(&cfg))));
        let places = watch.places();
        let mut left = watch.left();
        drop(watch);
        let mut cases = 0;
        for (call, n) in &places {
            for how in FAILS {
                let what = format!("{call} ({n}) {how:?}");
                start();
                let watch = Watch::new(&data, Some((call, *n, how)));
                let mut host = builds(&cfg);
                for try_ in 0..3 {
                    // What fails for good does so for the next two processes.
                    if try_ == 1 && matches!(how, Fails::Once(_) | Fails::ButDone(_)) {
                        watch.fault.set(false);
                    }
                    let out = wake(&host);
                    if let Outcome::Failed(e) = &out {
                        is_in_the_guide(e);
                    }
                    let on = watch.fault.replace(false);
                    let hook = ON_CALL.take();
                    assert!(
                        serves(&dir),
                        "{what}, try {try_}: {out:?} {:?}",
                        names(&dir)
                    );
                    // Only what is on disk is well.
                    if matches!(out, Outcome::Built(_) | Outcome::Unchanged) {
                        let current = std::fs::read(dir.join(CURRENT_FILE)).unwrap();
                        let sure = &watch.power.borrow().sure;
                        assert_eq!(sure.get("deps/CURRENT"), Some(&current), "{what}: {out:?}");
                    }
                    ON_CALL.set(hook);
                    watch.fault.set(on);
                    host = builds(&cfg);
                }
                assert!(watch.was_hit(call, how), "{what}: not hit");
                watch.fault.set(false);
                let out = wake(&host);
                assert!(
                    matches!(out, Outcome::Built(_) | Outcome::Unchanged),
                    "{what}: {out:?}"
                );
                left.append(&mut watch.left());
                drop(watch);
                assert!(serves(&dir), "{what}");
                assert_eq!(names(&dir).len(), 3, "{what}: {:?}", names(&dir));
                cases += 1;
            }
        }
        say("a wake-up", &places, cases, left.len());
        for disk in &left {
            let tmp = tempfile::tempdir().unwrap();
            put(tmp.path(), disk);
            let dir = tmp.path().join("deps");
            assert!(serves(&dir), "after a power loss:\n{}", show(disk));
            // And the next start keeps it.
            let out = wake(&builds(&host_config(tmp.path())));
            assert_eq!(out, Outcome::NoGeneration, "{}", show(disk));
            assert!(serves(&dir), "after a start:\n{}", show(disk));
        }
    }

    #[test]
    fn a_build_whose_calls_fail_loses_no_graph() {
        no_graph_is_lost(true);
    }

    #[test]
    fn a_start_whose_calls_fail_loses_no_graph() {
        no_graph_is_lost(false);
    }

    /// Whatever call fails in the first build of all: the next ones go on by
    /// themselves, and a graph that is said to be built is on disk.
    #[test]
    fn a_first_build_whose_calls_fail_is_made_again() {
        let tmp = tempfile::tempdir().unwrap();
        let data = tmp.path().join("data");
        let cfg = host_config(&data);
        std::fs::create_dir(&data).unwrap();
        publish_index(tmp.path(), &cfg);
        let dir = cfg.deps_dir();
        let watch = Watch::new(&data, None);
        assert!(matches!(wake(&builds(&cfg)), Outcome::Built(_)));
        let places = watch.places();
        drop(watch);
        for (call, n) in &places {
            for how in FAILS {
                let what = format!("{call} ({n}) {how:?}");
                std::fs::remove_dir_all(&dir).unwrap();
                let watch = Watch::new(&data, Some((call, *n, how)));
                let out = wake(&builds(&cfg));
                if let Outcome::Failed(e) = &out {
                    is_in_the_guide(e);
                }
                watch.fault.set(false);
                let sure = watch.power.borrow().sure.clone();
                if matches!(out, Outcome::Built(_)) {
                    assert!(serves(&dir), "{what}");
                    assert!(sure.contains_key("deps/CURRENT"), "{what}");
                    assert_eq!(sure.get("deps/graph-1.db").unwrap(), b"new", "{what}");
                    assert_eq!(sure.get("deps/lock").unwrap(), LOCK_MARK, "{what}");
                }
                let again = wake(&builds(&cfg));
                assert!(
                    matches!(again, Outcome::Built(_) | Outcome::Unchanged),
                    "{what}: {out:?}, then {again:?}"
                );
                drop(watch);
                assert!(serves(&dir), "{what}");
                assert_eq!(names(&dir).len(), 3, "{what}: {:?}", names(&dir));
            }
        }
        say("a first build", &places, places.len() * FAILS.len(), 0);
    }

    /// Whatever call fails in a removal, and whenever the power goes: what is
    /// left of the program's has the mark beside it, a graph that is left whole
    /// is served by the next start, and the next removal takes all.
    #[test]
    fn a_removal_whose_calls_fail_is_finished_by_the_next() {
        for theirs in [false, true] {
            let tmp = tempfile::tempdir().unwrap();
            let data = tmp.path().join("data");
            std::fs::create_dir(&data).unwrap();
            let cfg = host_config(&data);
            let dir = cfg.deps_dir();
            let start = || {
                let _ = std::fs::remove_dir_all(&dir);
                let _ = std::fs::remove_file(removed_mark(&dir));
                with_graph(&cfg);
                leave(&dir);
                if theirs {
                    std::fs::write(dir.join("notes.txt"), "theirs").unwrap();
                }
            };
            let end = |what: &str, data: &Path| {
                let dir = data.join("deps");
                remove_dir(&dir).unwrap_or_else(|e| panic!("{what}: {e:#}"));
                let left: &[&str] = if theirs { &["notes.txt"] } else { &[] };
                assert_eq!(names(&dir), left, "{what}");
                assert_eq!(dir.exists(), theirs, "{what}");
                assert!(!removed_mark(&dir).exists(), "{what}");
            };
            let marked = |what: &str, dir: &Path| {
                let mut ours = names(dir);
                ours.retain(|n| n != "notes.txt");
                let text = std::fs::read(dir.join(LOCK_FILE)).ok();
                assert!(
                    ours.is_empty() || text.as_deref() == Some(LOCK_MARK),
                    "{what}: no mark beside {ours:?}"
                );
            };
            start();
            let watch = Watch::new(&data, None);
            remove_dir(&dir).unwrap();
            let places = watch.places();
            let mut left = watch.left();
            drop(watch);
            for (call, n) in &places {
                for how in FAILS {
                    let what = format!("{call} ({n}) {how:?}");
                    start();
                    let watch = Watch::new(&data, Some((call, *n, how)));
                    let done = remove_dir(&dir);
                    assert!(watch.was_hit(call, how), "{what}: not hit");
                    left.append(&mut watch.left());
                    let mut sure = watch.power.borrow().sure.clone();
                    sure.retain(|n, _| !theirs || (n != "deps" && n != "deps/notes.txt"));
                    drop(watch);
                    marked(&what, &dir);
                    // What this user may not open is taken for somebody else's.
                    let refused = matches!(
                        how,
                        Fails::Once(libc::EACCES)
                            | Fails::Always(libc::EACCES)
                            | Fails::All(libc::EACCES)
                    );
                    if done.is_ok() && !refused {
                        assert!(!is_left(&dir), "{what}: {:?}", names(&dir));
                        // For good.
                        assert!(sure.is_empty(), "{what}: {}", show(&sure));
                    }
                    if dir.join(CURRENT_FILE).exists() && dir.join("graph-1.db").exists() {
                        assert_eq!(wake(&builds(&cfg)), Outcome::NoGeneration, "{what}");
                        assert!(serves(&dir), "{what}");
                    }
                    end(&what, &data);
                }
            }
            say("a removal", &places, places.len() * FAILS.len(), left.len());
            for disk in &left {
                let tmp = tempfile::tempdir().unwrap();
                put(tmp.path(), disk);
                let what = show(disk);
                marked(&what, &tmp.path().join("deps"));
                // Without a mark there is no more than an empty directory.
                if is_left(&tmp.path().join("deps")) {
                    end(&what, tmp.path());
                }
            }
        }
    }

    // ---- the way down through what a build left

    /// The folder `depth` levels below `top`.
    fn folder(top: &Path, depth: usize) -> PathBuf {
        (0..depth).fold(top.to_path_buf(), |p, _| p.join("d"))
    }

    /// `build/` of `dir`, which gets the mark: `depth` folders one in the other,
    /// each with files on both sides of the next one's name.
    fn deep(dir: &Path, depth: usize) {
        std::fs::create_dir_all(folder(&dir.join("build"), depth)).unwrap();
        for n in 0..=depth {
            for f in ["a", "x"] {
                std::fs::write(folder(&dir.join("build"), n).join(f), "left").unwrap();
            }
        }
        mark(dir);
    }

    /// `f` with only `free` more descriptors to open, on a thread with a stack of
    /// 256 KiB. The limit is one of the whole process ([`alone`]).
    fn confined<T: Send + 'static>(free: usize, f: impl FnOnce() -> T + Send + 'static) -> T {
        let run = move || {
            // SAFETY: both calls only read or write `limit`.
            #[allow(unsafe_code)]
            unsafe {
                let mut limit = std::mem::zeroed::<libc::rlimit>();
                assert_eq!(libc::getrlimit(libc::RLIMIT_NOFILE, &mut limit), 0);
                limit.rlim_cur = 128;
                assert_eq!(libc::setrlimit(libc::RLIMIT_NOFILE, &limit), 0);
            }
            let mut all = Vec::new();
            while let Ok(f) = File::open("/dev/null") {
                all.push(f);
            }
            all.truncate(all.len() - free);
            f()
        };
        let small = std::thread::Builder::new().stack_size(256 << 10);
        small.spawn(run).unwrap().join().unwrap()
    }

    /// However deep the folders are that a build left, they are counted and
    /// removed with a small stack and a fixed number of descriptors.
    #[test]
    fn no_depth_keeps_the_rest_of_a_build() {
        if !alone("no_depth_keeps_the_rest_of_a_build") {
            return;
        }
        // On macOS the time of one `mkdirat` or `unlinkat` grows with the depth:
        // 3,000 folders take a minute to make and remove, and 12,000 more than half an hour.
        const DEPTH: usize = if cfg!(target_os = "macos") {
            1_200
        } else {
            12_000
        };
        let tmp = tempfile::tempdir().unwrap();
        let cfg = host_config(tmp.path());
        let dir = cfg.deps_dir();
        std::fs::create_dir_all(cfg.index_dir()).unwrap();
        let chain = |comb: bool| {
            drop(make(&dir).unwrap());
            let mut at = make_dir_at(&open_dir(&dir).unwrap(), c"build").unwrap();
            for n in 0..DEPTH {
                if n % (DEPTH / 12) == 0 {
                    let new = libc::O_WRONLY | libc::O_CREAT | libc::O_EXCL;
                    let mut f = open_at(&at, c"file", new).unwrap();
                    f.write_all(&[1; 64 << 10]).unwrap();
                }
                if comb && n % (DEPTH / 6) == 0 {
                    // A side way, longer than what stays open.
                    let mut side = make_dir_at(&at, c"side").unwrap();
                    for _ in 0..3 * OPEN_LAST {
                        side = make_dir_at(&side, c"d").unwrap();
                    }
                }
                at = make_dir_at(&at, c"d").unwrap();
            }
        };
        // The walk's own, and: `deps/`, its lock, `data_dir`, the folder that is
        // opened, its list, the mount.
        let free = OPEN_LAST + OPEN_HALVES + 6;
        chain(true);
        let c = cfg.clone();
        let (bytes, out, took) = confined(free, move || {
            let started = Instant::now();
            let bytes = bytes_run_removes(&c).unwrap();
            let out = wake(&builds(&c));
            (bytes, out, started.elapsed())
        });
        eprintln!("{DEPTH} folders: {took:?}");
        assert!(bytes >= 12 * (64 << 10), "{bytes}");
        assert_eq!(out, Outcome::NoGeneration);
        assert_eq!(names(&dir), [LOCK_FILE]);
        chain(false);
        let d = dir.clone();
        confined(free, move || remove_dir(&d).unwrap());
        assert!(!dir.exists());
    }

    /// A stop at any call of a clean-up ends it after a few more, however much
    /// there is left; the mark stays beside what is left, and the next start
    /// removes it, with the setting on or off.
    #[test]
    fn a_stop_ends_a_clean_up_and_the_next_start_finishes_it() {
        const FILES: usize = 120;
        /// A removal has this many calls after the last entry, a wake-up less.
        const FEW: usize = 24;
        type Act = fn(&Config, &AtomicBool) -> bool;
        let acts: [(&str, Act); 2] = [
            ("a removal", |cfg, stop| {
                super::remove_dir(&cfg.deps_dir(), stop).is_err()
            }),
            ("a wake-up", |cfg, stop| {
                let out = builds(cfg).run_once(&Mutex::default(), stop);
                assert!(matches!(out, Outcome::Stopped | Outcome::NoGeneration));
                out == Outcome::Stopped
            }),
        ];
        for (what, act) in acts {
            let mut stopped = 0;
            for n in 0.. {
                let tmp = tempfile::tempdir().unwrap();
                let cfg = host_config(tmp.path());
                let dir = cfg.deps_dir();
                deep(&dir, OPEN_LAST + 2);
                for f in 0..FILES {
                    std::fs::write(dir.join(format!("build/f{f}")), "").unwrap();
                }
                let stop = std::sync::Arc::new(AtomicBool::new(false));
                let calls = std::rc::Rc::new(Cell::new(0));
                let (s, c) = (stop.clone(), calls.clone());
                let hook = on_call(move |_, moment| {
                    if moment == Moment::Before {
                        s.fetch_or(c.get() == n, Ordering::SeqCst);
                        c.set(c.get() + 1);
                    }
                    None
                });
                let ended = act(&cfg, &stop);
                drop(hook);
                if calls.get() <= n {
                    assert!(!ended && n > FILES + FEW, "{what}: {n}");
                    break;
                }
                stopped += usize::from(ended);
                let more = calls.get() - n;
                assert!(more <= FEW, "{what}, call {n}: {more} more");
                let left = names(&dir);
                assert!(
                    left.is_empty() || left.iter().any(|f| f == LOCK_FILE),
                    "{what}, call {n}: no mark beside {left:?}"
                );
                // The next start.
                if n % 2 == 0 {
                    assert_eq!(wake(&builds(&cfg)), Outcome::NoGeneration);
                    assert_eq!(names(&dir), [LOCK_FILE], "{what}, call {n}");
                } else {
                    remove_dir(&dir).unwrap();
                    assert!(names(tmp.path()).is_empty(), "{what}, call {n}");
                }
            }
            assert!(stopped > FILES, "{what}: {stopped}");
        }
    }

    /// A long list is not read to its end after a stop.
    #[test]
    fn a_stop_ends_a_list() {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::write(tmp.path().join("x"), "").unwrap();
        let dir = open_dir(tmp.path()).unwrap();
        assert_eq!(all_names_in(&dir, &GO_ON).unwrap().len(), 1);
        assert!(all_names_in(&dir, &AtomicBool::new(true)).is_err());
    }

    /// A removal that is killed at any call, not only at a step, leaves the mark
    /// beside what is left, and the next start ends it.
    #[test]
    fn a_removal_killed_at_any_call_is_finished() {
        for n in 0.. {
            let tmp = tempfile::tempdir().unwrap();
            let cfg = host_config(tmp.path());
            let dir = with_graph(&cfg);
            deep(&dir, OPEN_LAST + 2);
            let mut left = n;
            let hook = on_call(move |call, moment| {
                // How often a lock is tried is chance.
                if moment == Moment::Before && !call.starts_with("lock") {
                    assert!(left > 0, "killed at: {call}");
                    left -= 1;
                }
                None
            });
            let killed = catch_unwind(AssertUnwindSafe(|| remove_dir(&dir).unwrap())).is_err();
            drop(hook);
            let left = names(&dir);
            assert!(
                left.is_empty() || left.iter().any(|f| f == LOCK_FILE),
                "call {n}: no mark beside {left:?}"
            );
            if n % 2 == 0 {
                assert_eq!(wake(&builds(&cfg)), Outcome::NoGeneration);
                let ours = names(&dir);
                let known = [LOCK_FILE, CURRENT_FILE, "graph-1.db"];
                assert!(ours.iter().all(|f| known.contains(&&**f)), "{n}: {ours:?}");
            }
            remove_dir(&dir).unwrap();
            assert!(names(tmp.path()).is_empty(), "call {n}");
            if !killed {
                assert!(n > 100, "{n}");
                break;
            }
        }
    }

    /// All that is at and below `p`, with the time stamps.
    fn all_below(p: &Path) -> Vec<String> {
        let mut all = vec![format!("{}: {:?}", p.display(), stamps(p))];
        for n in names(p) {
            let q = p.join(n);
            if std::fs::symlink_metadata(&q).unwrap().is_dir() {
                all.extend(all_below(&q));
            }
        }
        all
    }

    /// A folder that was closed on the way down and has another in its place on
    /// the way up: that one is not entered, whatever it is, and the walk goes on
    /// above it.
    #[test]
    fn a_folder_in_the_place_of_one_on_the_way_is_not_entered() {
        let tmp = tempfile::tempdir().unwrap();
        let deps = tmp.path().join("deps");
        deep(&deps, 2 * OPEN_LAST);
        let top = open_dir(&deps).unwrap();
        for with in ["itself", "a folder", "a link", "nothing"] {
            let mut walk = Walk::new(&top, &deps, &GO_ON);
            for n in 0..=2 * OPEN_LAST {
                let name = if n == 0 { c"build" } else { c"d" };
                let d = open_at(walk.dir().unwrap(), name, DIRECTORY).unwrap();
                walk.enter(name.to_owned(), d).unwrap();
                let open = walk.levels.iter().filter(|l| l.dir.is_some()).count();
                assert_eq!(open, (n + 1).min(OPEN_LAST));
            }
            // Back up to the first that is closed; `build/d/d` is above it.
            for _ in 0..OPEN_LAST {
                assert!(walk.dir().is_ok());
                walk.leave().unwrap();
            }
            let (ours, aside) = (folder(&deps.join("build"), 2), tmp.path().join("aside"));
            std::fs::rename(&ours, &aside).unwrap();
            match with {
                "itself" => std::fs::rename(&aside, &ours).unwrap(),
                "a folder" => std::fs::create_dir_all(folder(&ours, 2 * OPEN_LAST)).unwrap(),
                "a link" => std::os::unix::fs::symlink(&aside, &ours).unwrap(),
                _ => {}
            }
            let again = walk.dir().map(drop);
            assert_eq!(again.is_ok(), with == "itself", "{with}: {again:?}");
            if with != "itself" {
                assert_eq!(walk.at, deps.join("build/d"), "{with}");
                assert!(walk.dir().is_ok(), "{with}");
                let _ = std::fs::remove_file(&ours);
                let _ = std::fs::remove_dir_all(&ours);
                std::fs::rename(&aside, &ours).unwrap();
            }
        }
    }

    /// `f` once for every call that it makes and for folders at the top, in the
    /// middle and at the bottom of what a build left (0 is `deps/` itself): at
    /// that call the folder moves away, and a link, a folder of others or nothing
    /// takes its place. `f` gets the config and the call; `theirs`, which has all
    /// the names of ours, never changes.
    fn swapped(f: impl Fn(&Config, &str)) {
        const DEPTH: usize = OPEN_LAST + 4;
        for level in [0, 1, 5, DEPTH] {
            for with in ["a link", "a folder", "nothing"] {
                for n in 0.. {
                    let tmp = tempfile::tempdir().unwrap();
                    let cfg = host_config(&tmp.path().join("data"));
                    let dir = cfg.deps_dir();
                    std::fs::create_dir_all(cfg.index_dir()).unwrap();
                    deep(&dir, DEPTH);
                    let theirs = tmp.path().join("theirs");
                    deep(&theirs, DEPTH);
                    let at = |top: &Path| match level {
                        0 => top.to_path_buf(),
                        l => folder(&top.join("build"), l - 1),
                    };
                    let big = folder(&theirs.join("build"), DEPTH).join("big");
                    std::fs::write(big, vec![1; 1 << 20]).unwrap();
                    let before = all_below(&theirs);
                    let (ours, aside) = (at(&dir), tmp.path().join("aside"));
                    let (to, o) = (at(&theirs), ours.clone());
                    let calls = std::rc::Rc::new(Cell::new(0));
                    let c = calls.clone();
                    let hook = on_call(move |_, moment| {
                        if moment == Moment::Before {
                            // It may be gone by then.
                            if c.get() == n && std::fs::rename(&o, &aside).is_ok() {
                                match with {
                                    "a link" => std::os::unix::fs::symlink(&to, &o).unwrap(),
                                    "a folder" => std::fs::rename(&to, &o).unwrap(),
                                    _ => {}
                                }
                            }
                            c.set(c.get() + 1);
                        }
                        None
                    });
                    let what = format!("level {level}, {with}, call {n}");
                    f(&cfg, &what);
                    drop(hook);
                    if with != "a folder" {
                        assert_eq!(all_below(&theirs), before, "{what}");
                    }
                    if calls.get() <= n {
                        assert!(n > 30, "{what}");
                        break;
                    }
                }
            }
        }
    }

    /// A folder that is swapped at any call of a removal: what the link names
    /// stays, and the next removal takes what is left in `deps/`.
    #[test]
    fn a_swap_at_any_call_leads_a_removal_nowhere_else() {
        swapped(|cfg, what| {
            let dir = cfg.deps_dir();
            let _ = remove_dir(&dir);
            // A `deps/` that is swapped is no longer ours; all else is.
            let hook = ON_CALL.take();
            if !what.starts_with("level 0") {
                remove_dir(&dir).unwrap_or_else(|e| panic!("{what}: {e:#}"));
                assert!(!dir.exists(), "{what}: {:?}", names(&dir));
            }
            ON_CALL.set(hook);
        });
    }

    /// Nor does it lead the count of what goes: whatever is swapped, the large
    /// file of others is not counted. (A folder that is moved into `deps/` goes
    /// with it.)
    #[test]
    fn a_swap_at_any_call_leads_the_count_nowhere_else() {
        swapped(|cfg, what| {
            let bytes = bytes_run_removes(cfg).unwrap_or(0);
            // (Before the first call `deps/` is not open yet: then it is that one.)
            let known = what.starts_with("level 0") && !what.ends_with("call 0");
            if !what.contains("a folder") || known {
                assert!(bytes < 1 << 20, "{what}: {bytes}");
            }
        });
    }
}
