//! Fixtures kept on disk, so that the tests of one program build each once.
//!
//! nextest runs every test in a process of its own: a fixture in a
//! `static OnceLock` is built again for every test that reads it. Here it is
//! built by the first process that asks for it, under a lock, and opened by
//! the others. No test depends on another one having run: whichever comes
//! first builds.
//!
//! **Read only.** After the build the write bits are taken off every file and
//! every directory of the fixture, so a test that writes to one fails: git
//! can add no object and move no ref, a database cannot be opened to write.
//! Such a test builds or copies a fixture of its own ([`own_fixtures`],
//! [`copy_dir`], [`copy`]). An index is copied for every process, since the
//! engine locks files in it to read it ([`index_with`]). Root is not held
//! back by permissions: the guard works for tests run as an ordinary user (`scripts/cloud-setup.sh` makes
//! one).
//!
//! **What a fixture is keyed by**, in every call:
//! - the test program (path, inode, size and time), so new code of the
//!   fixture or of the engine makes a new one. The synthetic fixtures of
//!   `fixtures/make_fixtures.sh` depend on no code: all programs share them;
//! - what every builder may read at run time ([`surroundings`]): the gits,
//!   bash and the programs the script writes bytes with, the
//!   environment variables git and lanternfish read. No git that makes a
//!   fixture reads a system, global or user config file, so none is in the
//!   key, nor is a file that an `include.path` names: the tests' own git runs
//!   in a fixed environment ([`fixed_git`]), the product's in one of its own
//!   (`lanternfish_core::git::scrub_env`), which leaves it only the attributes
//!   and ignore files, and these are in the key (the system's attributes file
//!   is where that git says it is);
//! - the inputs the caller names: the bytes of a script that is run
//!   ([`scripted`]), the manifest of another fixture that is read
//!   ([`manifest_from`], [`with_ids_from`], [`index`], [`graph`]). A builder
//!   that reads anything else at run time must name it here.
//!
//! **Where it is**: `cached/<program>/` in cargo's temporary directory for
//! tests, `target/tmp` (`cached/shared/` for the synthetic fixtures). A
//! fixture `<name>.<key>` is a link to the directory that holds it,
//! `<name>.<key>.<random>`: that one is filled under its final name, since
//! manifests and git configs hold absolute paths, and the link is made last,
//! by a rename. So a fixture is there whole or not at all, and a whole one is
//! never replaced.
//!
//! **To empty it**, when no test runs:
//! `chmod -R u+w target/tmp/cached && rm -rf target/tmp/cached`. Without the
//! `chmod`, `rm -rf` and `cargo clean` stop at the read-only directories
//! (`CONTRIBUTING.md` says so too). The gate does it for its own `target`.
//!
//! **What is removed**: after a build, every fixture that no process uses and
//! that none has used for seven days ([`UNUSED`]), of any program and name:
//! its test may be renamed or gone. One of the name just built, with another
//! key, goes after one day ([`OLD`]). A use touches the lock file, and its
//! time is what counts.
//!
//! # Locks
//!
//! `<name>.<key>.in-use` is locked exclusive by whoever builds or removes the
//! fixture, and shared by every process that uses it, until the process ends.
//! *Complete* means that the link is there and leads to a directory. A caller
//! goes round this loop ([`Cache::get`]):
//!
//! 1. Complete: try the shared lock. Got it, and still complete: done.
//! 2. Not complete: try the exclusive lock. Got it, and still not complete:
//!    build, make the link, touch the lock file. Release it.
//! 3. Wait [`PAUSE`] and go round, until the deadline ([`WAIT`]): then the
//!    test fails and names the fixture and the lock file.
//!
//! Why N processes of M threads each cannot go wrong:
//!
//! - **No deadlock.** Nobody waits *for* a lock: every attempt returns at
//!   once, and a caller that waits holds no lock of this fixture. The lock on
//!   [`HELD`] is held for a look or a push, never across a file lock or a
//!   build. A builder that needs another fixture holds its own lock
//!   meanwhile; were such needs ever a circle, the deadline ends it.
//! - **No starvation.** Once a fixture is complete nobody needs the exclusive
//!   lock, so those who use it, however long, are in nobody's way: shared
//!   locks do not exclude each other. The shared lock is refused only while
//!   someone holds the exclusive one on a complete fixture: a caller that saw
//!   it incomplete before the link was made, which happens once per caller,
//!   looks again and lets go; or one that removes it, which needs it unused
//!   for [`OLD`], and the builder touched it before it let go. While it is
//!   not complete, the exclusive lock is refused only while another caller
//!   builds, or for the moment between a shared lock and the second look.
//! - **Nothing half-built.** The link is made by one rename, after the last
//!   write, under the exclusive lock, and goes first in a removal, also under
//!   it. Whoever holds the shared lock and sees the link has a whole fixture,
//!   and keeps it: a removal needs the exclusive lock.
//! - **A builder that dies**, at any step, lets go of the lock: the kernel
//!   drops it with the last handle, and the programs a builder runs do not
//!   inherit it (`O_CLOEXEC`). Before the rename there is no link, and the
//!   next caller builds in a new directory, after it has removed what is
//!   left; a program of the dead builder that still runs writes to the old
//!   directory only. After the rename the fixture is whole. (A machine that
//!   loses power may keep the link and lose the bytes: empty the cache.)
//! - **Locks belong to an open file**, not to a process: two handles of one
//!   process exclude each other as two processes do. Nothing above counts on
//!   a process getting past its own lock. A thread finds what another one
//!   holds in [`HELD`]; two that miss it hold a shared lock each. An
//!   exclusive lock is released by an explicit unlock, which counts also when
//!   a child between `fork` and `exec` has a copy of the handle.
//! - **The lock file** goes last in a removal, under its lock. Who locks a
//!   file that is no longer at its path has locked nothing, sees that, and
//!   goes round. So there are never two owners of one fixture.
//!
//! Include it as `mod cached;`.

#![allow(dead_code)]

#[path = "fixture_dir.rs"]
pub mod dirs;
// A program may have `corpus.rs` and `cached.rs`, and either alone.
#[allow(clippy::duplicate_mod)]
#[path = "fixed_git.rs"]
pub mod fixed_git;

use std::collections::HashMap;
use std::ffi::OsStr;
use std::fs::{File, OpenOptions, TryLockError};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant, SystemTime};

use lanternfish_core::fixtures::{self, history as hfx};
use lanternfish_core::{Engine, HashAlgo, Manifest};
use lanternfish_index::SpikeEngine;
use lanternfish_server::snapshot::{IndexSnapshot, SpikeSnapshot};
use serde_json::{Value, json};

/// A fixture this process uses: its link, its directory and the shared lock.
type Held = (PathBuf, PathBuf, File);

/// Every fixture this process uses, until it ends.
static HELD: Mutex<Vec<Held>> = Mutex::new(Vec::new());

/// The end of a lock file's name. Not `.lock`: `<index>.lock` is the engine's
/// own publish lock.
const LOCK: &str = ".in-use";

const DAY: Duration = Duration::from_secs(24 * 60 * 60);

/// A fixture unused for this long is removed when the one of the same program
/// and name is built with another key: one day.
const OLD: Duration = DAY;

/// Any fixture unused for this long is removed: seven days.
const UNUSED: Duration = Duration::from_secs(7 * DAY.as_secs());

/// Between two attempts at a lock.
const PAUSE: Duration = Duration::from_millis(20);

/// How long a caller waits for others in all: over 30 times the slowest
/// build, and far less than nextest lets a test run (30 minutes). Measured on
/// 2026-12-29 in a run of all the server's tests on a machine with 4 cores, 4
/// tests at a time: an index of `page_fit` took 8.9 s, the next slowest build
/// 4.0 s.
const WAIT: Duration = Duration::from_secs(5 * 60);

/// The directory `build` fills, for this program, `name` and `inputs`.
/// `inputs` holds whatever else the content depends on that is read at run
/// time: two fixtures of one name with different inputs are two directories.
pub fn dir(name: &str, inputs: &[u8], build: impl FnOnce(&Path)) -> PathBuf {
    let exe = std::env::current_exe().unwrap();
    let stem = exe.file_name().unwrap().to_str().unwrap();
    // Without the hash cargo adds, which another build may change.
    let program = stem.rsplit_once('-').map_or(stem, |(p, _)| p);
    keyed(program, name, &[&file_id(&exe), inputs], build)
}

/// The manifest `build` returns, and the mirrors it wrote, from what is
/// compiled into the program alone.
pub fn manifest(name: &str, build: impl FnOnce(&Path) -> Manifest) -> Manifest {
    manifest_of(name, b"", build)
}

/// [`manifest`], when `build` reads the mirrors of `from`.
pub fn manifest_from(
    name: &str,
    from: &Manifest,
    build: impl FnOnce(&Path) -> Manifest,
) -> Manifest {
    manifest_of(name, from.to_json_string().unwrap().as_bytes(), build)
}

fn manifest_of(name: &str, inputs: &[u8], build: impl FnOnce(&Path) -> Manifest) -> Manifest {
    let d = dir(name, inputs, |d| build(d).save(d.join("manifest")).unwrap());
    Manifest::load(d.join("manifest")).unwrap()
}

/// The fixtures that `script` (`make_fixtures.sh`, or a copy of it) writes,
/// with what `change` does to them, for this program. The script is read at
/// run time, so its bytes are in the key.
pub fn scripted(name: &str, script: &Path, change: impl FnOnce(&mut Manifest)) -> Manifest {
    let bytes = std::fs::read(script).unwrap();
    manifest_of(name, &bytes, |d| {
        let mut m = run_script(script, d);
        change(&mut m);
        m
    })
}

/// `fixtures::build`, with the script given.
pub fn run_script(script: &Path, out: &Path) -> Manifest {
    let mut bash = std::process::Command::new("bash");
    fixed_git::fix(&mut bash).arg(script).arg(out);
    // The git the script takes, if one is named.
    if let Some(git) = std::env::var_os("LANTERNFISH_GIT") {
        bash.env("LANTERNFISH_GIT", git);
    }
    let status = bash.stdout(std::process::Stdio::null()).status();
    assert!(status.unwrap().success(), "{}", script.display());
    Manifest::load(out.join("fixtures.manifest.json")).unwrap()
}

/// What `build` writes to a directory, and the strings it returns, such as
/// commit ids, from what is compiled into the program alone.
pub fn with_ids(name: &str, build: impl FnOnce(&Path) -> Vec<String>) -> (PathBuf, Vec<String>) {
    with_ids_of(name, b"", build)
}

/// [`with_ids`], when `build` reads the mirrors of `from`.
pub fn with_ids_from(
    name: &str,
    from: &Manifest,
    build: impl FnOnce(&Path) -> Vec<String>,
) -> (PathBuf, Vec<String>) {
    with_ids_of(name, from.to_json_string().unwrap().as_bytes(), build)
}

fn with_ids_of(
    name: &str,
    inputs: &[u8],
    build: impl FnOnce(&Path) -> Vec<String>,
) -> (PathBuf, Vec<String>) {
    let d = dir(name, inputs, |d| {
        std::fs::write(d.join("ids"), json!(build(d)).to_string()).unwrap();
    });
    let ids = std::fs::read_to_string(d.join("ids")).unwrap();
    (d, serde_json::from_str(&ids).unwrap())
}

/// `fixtures::build`: the synthetic fixtures, one copy for all programs.
pub fn fixtures() -> Manifest {
    Manifest::load(fixtures_file()).unwrap()
}

/// The manifest file of [`fixtures`].
pub fn fixtures_file() -> PathBuf {
    let script = std::fs::read(fixtures::script_path()).unwrap();
    let d = keyed("shared", "fixtures", &[&script], |d| {
        run_script(&fixtures::script_path(), d);
    });
    d.join("fixtures.manifest.json")
}

/// The synthetic fixtures for one test alone, which may write to them: built
/// under `dir`, not cached.
pub fn own_fixtures(dir: &Path) -> Manifest {
    fixtures::build(dir).unwrap()
}

/// An index directory over `m`, as `SpikeEngine::legacy_d2` writes it: a copy
/// of this process's own ([`index_with`]).
pub fn index(m: &Manifest) -> PathBuf {
    index_with(m, "idx", SpikeEngine::legacy_d2)
}

/// The snapshot of [`index`].
pub fn open(m: &Manifest) -> Arc<dyn IndexSnapshot> {
    Arc::new(SpikeSnapshot::open(m, &index(m), 1).unwrap())
}

/// [`index`] by another engine; `name` tells the engines of a program apart.
/// The manifest names the mirrors by path, and the path of a cached mirror is
/// new with every build of it.
///
/// The index is built once, and every process gets a copy of its own: to open
/// one is to write beside its files. The engine makes `pins/`, with a lock
/// file for each segment it reads, and `<index>.lock`. They change no answer,
/// but they need a directory that can be written to. The copy is cheap: the
/// largest index here is 2.4 MB in a handful of files, copied in 4 ms.
pub fn index_with(m: &Manifest, name: &str, engine: impl FnOnce() -> SpikeEngine) -> PathBuf {
    static OWN: Mutex<Option<HashMap<PathBuf, PathBuf>>> = Mutex::new(None);
    let kept = dir(name, m.to_json_string().unwrap().as_bytes(), |d| {
        engine().index(m, d).unwrap();
    });
    let mut own = OWN.lock().unwrap();
    let copy = || {
        let to = dirs::fixture_dir().join("idx");
        copy_dir(&kept, &to);
        to
    };
    let own = own.get_or_insert_default();
    own.entry(kept.clone()).or_insert_with(copy).clone()
}

/// The dependency graph over `m` that `build` writes to the path it is given.
pub fn graph(m: &Manifest, build: impl FnOnce(&Path)) -> PathBuf {
    let key = m.to_json_string().unwrap();
    dir("graph", key.as_bytes(), |d| build(&d.join("deps.db"))).join("deps.db")
}

/// Copy the file `from` to `to`, to be written to: the write bits that
/// `from` lacks are not copied.
pub fn copy(from: &Path, to: &Path) {
    std::fs::write(to, std::fs::read(from).unwrap()).unwrap();
}

/// Copy the directory `from` to `to`, to be written to, as [`copy`] does.
pub fn copy_dir(from: &Path, to: &Path) {
    std::fs::create_dir(to).unwrap();
    for e in std::fs::read_dir(from).unwrap() {
        let e = e.unwrap();
        let kind = e.file_type().unwrap();
        let dest = to.join(e.file_name());
        if kind.is_dir() {
            copy_dir(&e.path(), &dest);
        } else {
            assert!(kind.is_file(), "{}", e.path().display());
            copy(&e.path(), &dest);
        }
    }
}

/// `hfx::build` with SHA-1.
pub fn history(v: hfx::Hidden) -> hfx::HistoryFixture {
    let d = dir("history", format!("{v:?}").as_bytes(), |d| {
        let fx = hfx::build(d, HashAlgo::Sha1, v).unwrap();
        let facts = json!({
            "git_dir": fx.git_dir.to_str().unwrap(),
            "commits": fx.commits,
            "main": fx.main,
            "v1": fx.v1,
        });
        std::fs::write(d.join("facts.json"), facts.to_string()).unwrap();
    });
    let text = std::fs::read_to_string(d.join("facts.json")).unwrap();
    let f: Value = serde_json::from_str(&text).unwrap();
    let s = |k: &str| f[k].as_str().unwrap().to_owned();
    hfx::HistoryFixture {
        git_dir: s("git_dir").into(),
        algo: HashAlgo::Sha1,
        commits: serde_json::from_value(f["commits"].clone()).unwrap(),
        main: s("main"),
        v1: s("v1"),
    }
}

/// Which file is at `path`, without reading it.
fn file_id(path: &Path) -> Vec<u8> {
    let path = path.canonicalize().unwrap();
    let m = std::fs::metadata(&path).unwrap();
    let id = (m.dev(), m.ino(), m.size(), m.mtime(), m.mtime_nsec());
    format!("{path:?} {id:?}").into_bytes()
}

/// What any builder may depend on besides the program and the inputs it
/// names: the programs it runs, the environment and git's attributes files.
fn surroundings() -> Vec<u8> {
    let var = |k: &str| std::env::var_os(k).filter(|v| !v.is_empty());
    let mut out = Vec::new();
    // The git that the product and the script take, and the first on `PATH`,
    // which some helpers run.
    let own = Some(lanternfish_core::git::git_binary()).filter(|g| g.is_absolute());
    let gits: Vec<PathBuf> = own.into_iter().chain(on_path("git")).collect();
    assert!(!gits.is_empty(), "no git");
    // What `make_fixtures.sh` runs besides git.
    let tools = ["bash", "head", "tr"].into_iter().filter_map(on_path);
    for p in gits.into_iter().chain(tools) {
        out.extend(file_id(&p));
        out.push(0);
    }
    let read = |k: &OsStr| {
        let k = k.to_string_lossy();
        let prefixes = ["GIT_", "LANTERNFISH_", "LC_"];
        prefixes.iter().any(|p| k.starts_with(p)) || ["LANG", "TZ"].contains(&&*k)
    };
    let mut vars: Vec<_> = std::env::vars_os().filter(|(k, _)| read(k)).collect();
    vars.sort();
    out.extend(format!("{vars:?}").into_bytes());
    // What the product's git reads all the same (`HOME` is left to it): these
    // name no other file. The tests' own git reads none ([`fixed_git`]).
    let home = var("HOME").map(PathBuf::from).unwrap_or_default();
    let mut files = vec![system_attributes()];
    files.extend(["attributes", "ignore"].map(|f| home.join(".config/git").join(f)));
    for f in files.into_iter().filter(|f| f.is_file()) {
        let bytes = std::fs::read(&f).unwrap_or_default();
        out.extend(format!("{f:?} {}", hash(&[&bytes])).into_bytes());
    }
    out
}

/// The attributes file of the system for the product's git, which that git
/// alone knows: it is `etc/gitattributes` under the prefix it was built for,
/// and `/etc/gitattributes` only for some. Only its path is kept, for this
/// process, which has one such git; what is in it is read for each key.
fn system_attributes() -> PathBuf {
    static ASKED: OnceLock<PathBuf> = OnceLock::new();
    let ask = || {
        let mut git = lanternfish_core::git::hardened_git();
        let out = git.args(["var", "GIT_ATTR_SYSTEM"]).output().unwrap();
        if !out.status.success() {
            no_system_attributes(&String::from_utf8_lossy(&out.stderr));
        }
        let path = out.stdout.strip_suffix(b"\n").unwrap_or(&out.stdout);
        OsStr::from_bytes(path).into()
    };
    ASKED.get_or_init(ask).clone()
}

/// Fail because the product's git does not say where the system's attributes
/// file is, for which it gave the reason `said`: a git older than the oldest
/// one supported may not know the variable.
fn no_system_attributes(said: &str) -> ! {
    use lanternfish_core::git::{MIN_GIT, git_binary, hardened_git, parse_git_version};
    let bin = git_binary();
    let out = hardened_git().arg("--version").output().unwrap();
    let found = String::from_utf8_lossy(&out.stdout);
    let found = found.trim();
    let (major, minor) = MIN_GIT;
    let old = match parse_git_version(found) {
        Some(v) if v >= MIN_GIT => String::new(),
        _ => format!(
            "the tests need git {major}.{minor} or later (CONTRIBUTING.md); \
             set `LANTERNFISH_GIT` to the path of one. "
        ),
    };
    panic!(
        "{old}{} is {found}. `git var GIT_ATTR_SYSTEM` failed: {said}",
        bin.display()
    );
}

/// The program `name` that a `PATH` search finds.
fn on_path(name: &str) -> Option<PathBuf> {
    let path = std::env::var_os("PATH").unwrap_or_default();
    let runs = |p: &PathBuf| {
        std::fs::metadata(p).is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
    };
    let dirs = std::env::split_paths(&path).filter(|d| d.is_absolute());
    dirs.map(|d| d.join(name)).find(runs)
}

fn hash(parts: &[&[u8]]) -> String {
    let mut h = blake3::Hasher::new();
    for part in parts {
        h.update(&(part.len() as u64).to_le_bytes());
        h.update(part);
    }
    h.finalize().to_hex()[..16].to_owned()
}

/// The directory of the fixture `name` of `group` for `inputs`, built if it
/// is not there, and held until this process ends.
fn keyed(group: &str, name: &str, inputs: &[&[u8]], build: impl FnOnce(&Path)) -> PathBuf {
    let root = Path::new(env!("CARGO_TARGET_TMPDIR")).join("cached");
    let at = root.join(group);
    let cache = Cache {
        siblings: true,
        ..Cache::new(&at)
    };
    cache.get(name, inputs, build)
}

/// [`keyed`] in the directory `at`.
pub fn keyed_in(at: &Path, name: &str, inputs: &[&[u8]], build: impl FnOnce(&Path)) -> PathBuf {
    Cache::new(at).get(name, inputs, build)
}

/// Where a caller of [`Cache::get`] is, for the tests of the cache.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Step {
    /// It found no fixture, and has not tried the exclusive lock yet.
    Missing,
    /// It has the exclusive lock, and will build.
    Locked,
    /// The directory is made, and empty.
    Begun,
    /// All is written.
    Filled,
    /// The write bits are off.
    ReadOnly,
    /// The link is made under another name.
    Linked,
    /// The link is in place, and the lock still held.
    Published,
    /// The lock is released, and the shared one not taken yet.
    Released,
}

/// A directory of fixtures.
pub struct Cache<'a> {
    pub at: &'a Path,
    /// `at` is one of several, side by side: a build cleans up in all.
    pub siblings: bool,
    /// How long to wait for others.
    pub wait: Duration,
    /// Called at every [`Step`]. Does nothing but in the cache's own tests.
    pub step: &'a dyn Fn(Step),
}

impl<'a> Cache<'a> {
    pub fn new(at: &'a Path) -> Self {
        Cache {
            at,
            siblings: false,
            wait: WAIT,
            step: &|_| (),
        }
    }

    /// The directory of the fixture `name` for `inputs`: the loop that the
    /// head of this file describes.
    pub fn get(&self, name: &str, inputs: &[&[u8]], build: impl FnOnce(&Path)) -> PathBuf {
        assert!(!name.contains('.'), "{name}: a dot ends the name");
        std::fs::create_dir_all(self.at).unwrap();
        let group = self.at.canonicalize().unwrap();
        let key = hash(&[&[&surroundings()[..]], inputs].concat());
        let link = group.join(format!("{name}.{key}"));
        let mut build = Some(build);
        let mut since = Instant::now();
        loop {
            if link.exists() {
                if let Some(d) = hold(&link) {
                    if build.is_none() {
                        self.remove_unused(&group, name, &link);
                    }
                    return d;
                }
            } else {
                (self.step)(Step::Missing);
                if let Some(lock) = try_lock(&link, File::try_lock) {
                    // Another process, or another thread, may have built it.
                    if !link.exists() {
                        let build = build.take();
                        let build = build.unwrap_or_else(|| {
                            panic!("{} was removed while in use", link.display())
                        });
                        (self.step)(Step::Locked);
                        make(&link, build, self.step);
                        since = Instant::now();
                    }
                    // Its age counts from now, also when the lock file is an
                    // old one, of a build that was stopped.
                    lock.set_modified(SystemTime::now()).unwrap();
                    lock.unlock().unwrap();
                    (self.step)(Step::Released);
                    // Not in anyone's way: no need to wait.
                    continue;
                }
            }
            let waited = since.elapsed();
            assert!(
                waited < self.wait,
                "the fixture {} is not to be had: waited {waited:.1?}, the limit is {:?}. {lock} \
                 is locked by another process or thread that builds the fixture, or hangs. \
                 To do: see who has it open (`lsof {lock}`). A test program that hangs: stop it \
                 and run the test again, the lock goes with it. One that still builds: the \
                 machine is slow or busy, so run fewer tests at once, or raise `WAIT` in \
                 tests/support/cached.rs, which says what it was measured from",
                link.display(),
                self.wait,
                lock = beside(&link, LOCK).display()
            );
            std::thread::sleep(PAUSE);
        }
    }

    /// Remove the fixtures that nobody uses and nobody has used for [`OLD`],
    /// if they are called `name` as `link` is, or else for [`UNUSED`].
    fn remove_unused(&self, group: &Path, name: &str, link: &Path) {
        let mut groups = vec![group.to_owned()];
        if self.siblings {
            let all = std::fs::read_dir(group.parent().unwrap()).unwrap();
            let all = all.map(|e| e.unwrap()).filter(|e| {
                // Not a link, which leads elsewhere.
                e.file_type().is_ok_and(|t| t.is_dir()) && e.path() != group
            });
            groups.extend(all.map(|e| e.path()));
        }
        for g in groups {
            // Others make and remove entries meanwhile.
            for p in std::fs::read_dir(&g).unwrap().flatten().map(|e| e.path()) {
                let Some(id) = p.file_name().unwrap().to_str().unwrap().strip_suffix(LOCK) else {
                    continue;
                };
                let same = g == group && id.rsplit_once('.').is_some_and(|(n, _)| n == name);
                let other = g.join(id);
                if other != link {
                    remove_after(&other, if same { OLD } else { UNUSED });
                }
            }
        }
    }
}

/// The directory `link` leads to, from now on in use; `None` if it is not
/// built, or is locked exclusive at the moment.
fn hold(link: &Path) -> Option<PathBuf> {
    let find = |held: &[Held]| held.iter().find(|h| h.0 == link).map(|h| h.1.clone());
    if let Some(d) = find(&HELD.lock().unwrap()) {
        return Some(d);
    }
    let lock = try_lock(link, File::try_lock_shared)?;
    let d = link.canonicalize().ok()?;
    // Its age counts from the last use.
    lock.set_modified(SystemTime::now()).unwrap();
    HELD.lock()
        .unwrap()
        .push((link.to_owned(), d.clone(), lock));
    Some(d)
}

/// The lock file of the fixture `link`, locked by `lock`, which does not
/// wait. `None` if another holds it, or if it was removed, with its fixture,
/// before it was locked.
fn try_lock(link: &Path, lock: fn(&File) -> Result<(), TryLockError>) -> Option<File> {
    let p = beside(link, LOCK);
    let mut o = OpenOptions::new();
    let f = o.create(true).truncate(false).write(true).open(&p).unwrap();
    match lock(&f) {
        Ok(()) => in_place(&f, &p).then_some(f),
        Err(TryLockError::WouldBlock) => None,
        Err(TryLockError::Error(e)) => panic!("{}: {e}", p.display()),
    }
}

fn in_place(f: &File, p: &Path) -> bool {
    let id = |m: std::fs::Metadata| (m.dev(), m.ino());
    let there = std::fs::metadata(p).map(id);
    there.is_ok_and(|there| there == id(f.metadata().unwrap()))
}

fn beside(link: &Path, end: &str) -> PathBuf {
    let mut p = link.as_os_str().to_owned();
    p.push(end);
    p.into()
}

/// Build the fixture `link`, under its exclusive lock.
fn make(link: &Path, build: impl FnOnce(&Path), step: &dyn Fn(Step)) {
    // What a build that was stopped left.
    remove(link);
    let (group, name) = (link.parent().unwrap(), link.file_name().unwrap());
    let mut prefix = name.to_owned();
    prefix.push(".");
    let d = tempfile::Builder::new().prefix(&prefix).tempdir_in(group);
    let d = d.unwrap().keep();
    step(Step::Begun);
    build(&d);
    step(Step::Filled);
    set_writable(&d, false).unwrap();
    step(Step::ReadOnly);
    let new = beside(link, ".new");
    std::os::unix::fs::symlink(d.file_name().unwrap(), &new).unwrap();
    step(Step::Linked);
    std::fs::rename(&new, link).unwrap();
    step(Step::Published);
}

/// Remove the fixture `link` and all that is beside it under its name, but
/// for the lock file. Its exclusive lock must be held. Whether nothing is
/// left: a program that a stopped builder ran may still write to its
/// directory, which is then removed another time.
fn remove(link: &Path) -> bool {
    // The link first: what is left if this is stopped is not a fixture.
    match std::fs::remove_file(link) {
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => panic!("{}: {e}", link.display()),
        _ => (),
    }
    let name = format!("{}.", link.file_name().unwrap().to_str().unwrap());
    let mut all = true;
    for e in std::fs::read_dir(link.parent().unwrap()).unwrap().flatten() {
        let of = e.file_name();
        let of = of.to_str().unwrap();
        if !of.starts_with(&name) || of.ends_with(LOCK) {
            continue;
        }
        all &= if e.file_type().unwrap().is_dir() {
            try_remove_dir(&e.path()).is_ok()
        } else {
            std::fs::remove_file(e.path()).is_ok()
        };
    }
    all
}

/// Remove the fixture `link` and its lock file if nobody uses it and nobody
/// has used it for `age`.
fn remove_after(link: &Path, age: Duration) {
    let p = beside(link, LOCK);
    let is_old = |m: std::io::Result<std::fs::Metadata>| {
        m.is_ok_and(|m| m.modified().unwrap().elapsed().is_ok_and(|t| t > age))
    };
    // A first look, without the lock: one that is in use is not disturbed.
    if !is_old(std::fs::metadata(&p)) {
        return;
    }
    // Another process may be removing it too.
    let Ok(f) = OpenOptions::new().write(true).open(&p) else {
        return;
    };
    // What counts is seen under the lock, held until the end. The lock file
    // goes last: without it nobody would find the rest again.
    if f.try_lock().is_ok() && in_place(&f, &p) && is_old(f.metadata()) && remove(link) {
        std::fs::remove_file(&p).unwrap();
    }
}

/// Remove a directory that may be read-only.
pub fn remove_dir(dir: &Path) {
    try_remove_dir(dir).unwrap();
}

fn try_remove_dir(dir: &Path) -> std::io::Result<()> {
    set_writable(dir, true)?;
    std::fs::remove_dir_all(dir)
}

/// Take the write bits off `dir` and all below it, or give the owner
/// all on the directories, which is what a removal needs. Links are not
/// followed.
fn set_writable(dir: &Path, writable: bool) -> std::io::Result<()> {
    let set = |p: &Path| {
        let mode = std::fs::metadata(p)?.permissions().mode();
        let mode = if writable {
            mode | 0o700
        } else {
            mode & !0o222
        };
        std::fs::set_permissions(p, PermissionsExt::from_mode(mode))
    };
    if writable {
        set(dir)?;
    }
    for e in std::fs::read_dir(dir)? {
        let e = e?;
        let kind = e.file_type()?;
        if kind.is_dir() {
            set_writable(&e.path(), writable)?;
        } else if kind.is_file() && !writable {
            set(&e.path())?;
        }
    }
    if !writable {
        set(dir)?;
    }
    Ok(())
}
