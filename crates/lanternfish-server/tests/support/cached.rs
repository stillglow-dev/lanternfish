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
//! engine locks files in it to read it ([`index_with`]). Root is not held back by permissions: the guard
//! works for tests run as an ordinary user (`scripts/cloud-setup.sh` makes
//! one).
//!
//! **What a fixture is keyed by**, in every call:
//! - the test program (path, inode, size and time), so new code of the
//!   fixture or of the engine makes a new one. The synthetic fixtures of
//!   `fixtures/make_fixtures.sh` depend on no code: all programs share them;
//! - what every builder may read at run time ([`surroundings`]): the gits,
//!   bash and the programs the script writes bytes with, the
//!   environment variables git and lanternfish read, git's own config files;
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
//! `chmod`, `rm -rf` and `cargo clean` stop at the read-only directories. The
//! gate empties its own `target/tmp`.
//!
//! **Locks.** `<name>.<key>.in-use` is locked exclusive while a fixture is
//! built or removed, and shared by every process that uses it, until the
//! process ends. After a build, the fixtures of the same name with another
//! key that nobody has used for a day are removed, each only under its
//! exclusive lock: one that a live process may have open is left alone.
//!
//! Include it as `mod cached;`.

#![allow(dead_code)]

#[path = "fixture_dir.rs"]
pub mod dirs;

use std::collections::HashMap;
use std::ffi::OsStr;
use std::fs::{File, OpenOptions};
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime};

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

/// A fixture unused for this long may be removed.
const OLD: Duration = Duration::from_secs(24 * 60 * 60);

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
fn run_script(script: &Path, out: &Path) -> Manifest {
    let mut bash = std::process::Command::new("bash");
    let status = bash
        .arg(script)
        .arg(out)
        .stdout(std::process::Stdio::null());
    assert!(status.status().unwrap().success(), "{}", script.display());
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
        fixtures::build(d).unwrap();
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
/// but they need a directory that can be written to.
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
/// names: the programs it runs, the environment and git's config files.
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
    // The user's git config, for a git that is not kept from reading it.
    let home = var("HOME").map(PathBuf::from).unwrap_or_default();
    let xdg = var("XDG_CONFIG_HOME").map_or_else(|| home.join(".config"), PathBuf::from);
    let mut files = vec![home.join(".gitconfig")];
    files.extend(["config", "attributes", "ignore"].map(|f| xdg.join("git").join(f)));
    files.extend(["/etc/gitconfig", "/etc/gitattributes"].map(PathBuf::from));
    files.extend(var("GIT_CONFIG_GLOBAL").map(PathBuf::from));
    files.extend(var("GIT_CONFIG_SYSTEM").map(PathBuf::from));
    for f in files.into_iter().filter(|f| f.is_file()) {
        let bytes = std::fs::read(&f).unwrap_or_default();
        out.extend(format!("{f:?} {}", hash(&[&bytes])).into_bytes());
    }
    out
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
    keyed_in(&root.join(group), name, inputs, build)
}

/// [`keyed`] in the directory `at`.
pub fn keyed_in(at: &Path, name: &str, inputs: &[&[u8]], build: impl FnOnce(&Path)) -> PathBuf {
    assert!(!name.contains('.'), "{name}: a dot ends the name");
    std::fs::create_dir_all(at).unwrap();
    let group = at.canonicalize().unwrap();
    let key = hash(&[&[&surroundings()[..]], inputs].concat());
    let link = group.join(format!("{name}.{key}"));
    if let Some(d) = hold(&link) {
        return d;
    }
    let lock = lock_file(&link, File::lock);
    // Another process, or another thread, may have built it by now.
    let built = !link.exists();
    if built {
        make(&link, build);
    }
    // A lock is not turned from exclusive to shared in one step. Nobody
    // removes what was used a moment ago in between; the lock file may be an
    // old one, of a build that was stopped.
    lock.set_modified(SystemTime::now()).unwrap();
    drop(lock);
    let d = hold(&link).unwrap_or_else(|| panic!("{} is gone", link.display()));
    if built {
        remove_old(&group, name, &link);
    }
    d
}

/// The directory `link` leads to, if it is built: from now on in use.
fn hold(link: &Path) -> Option<PathBuf> {
    let find = |held: &[Held]| held.iter().find(|h| h.0 == link).map(|h| h.1.clone());
    if let Some(d) = find(&HELD.lock().unwrap()) {
        return Some(d);
    }
    // Waits while it is built, and not under the lock on `HELD`: the builder
    // may be a thread of this process that uses another fixture.
    let lock = lock_file(link, File::lock_shared);
    let d = link.canonicalize().ok()?;
    // Its age counts from the last use.
    lock.set_modified(SystemTime::now()).unwrap();
    HELD.lock()
        .unwrap()
        .push((link.to_owned(), d.clone(), lock));
    Some(d)
}

/// The lock file of the fixture `link`, locked by `lock`. A lock file is
/// removed with its fixture, under the lock: one that is no longer at its
/// path when it is locked is not the fixture's any more.
fn lock_file(link: &Path, lock: impl Fn(&File) -> std::io::Result<()>) -> File {
    let p = beside(link, LOCK);
    loop {
        let mut o = OpenOptions::new();
        let f = o.create(true).truncate(false).write(true).open(&p).unwrap();
        lock(&f).unwrap();
        if in_place(&f, &p) {
            return f;
        }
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
fn make(link: &Path, build: impl FnOnce(&Path)) {
    // What a build that was stopped left.
    remove(link);
    let (group, name) = (link.parent().unwrap(), link.file_name().unwrap());
    let mut prefix = name.to_owned();
    prefix.push(".");
    let d = tempfile::Builder::new().prefix(&prefix).tempdir_in(group);
    let d = d.unwrap().keep();
    build(&d);
    set_writable(&d, false);
    let new = beside(link, ".new");
    std::os::unix::fs::symlink(d.file_name().unwrap(), &new).unwrap();
    std::fs::rename(&new, link).unwrap();
}

/// Remove the fixture `link` and all that is beside it under its name, but
/// for the lock file. Its exclusive lock must be held.
fn remove(link: &Path) {
    // The link first: what is left if this is stopped is not a fixture.
    let _ = std::fs::remove_file(link);
    let name = format!("{}.", link.file_name().unwrap().to_str().unwrap());
    for e in std::fs::read_dir(link.parent().unwrap()).unwrap() {
        let e = e.unwrap();
        let of = e.file_name();
        let of = of.to_str().unwrap();
        if !of.starts_with(&name) || of.ends_with(LOCK) {
            continue;
        }
        if e.file_type().unwrap().is_dir() {
            remove_dir(&e.path());
        } else {
            std::fs::remove_file(e.path()).unwrap();
        }
    }
}

/// Remove the fixtures called `name`, other than `link`, that nobody uses and
/// nobody has used for a day, with their lock files.
fn remove_old(group: &Path, name: &str, link: &Path) {
    let is_old = |m: std::fs::Metadata| m.modified().unwrap().elapsed().is_ok_and(|t| t > OLD);
    for e in std::fs::read_dir(group).unwrap() {
        let p = e.unwrap().path();
        let file = p.file_name().unwrap().to_str().unwrap();
        let Some(id) = file.strip_suffix(LOCK) else {
            continue;
        };
        let other = group.join(id);
        if id.rsplit_once('.').is_none_or(|(n, _)| n != name) || other == link {
            continue;
        }
        // Another process may be removing it too.
        let Ok(f) = OpenOptions::new().write(true).open(&p) else {
            continue;
        };
        // Held until the end of the turn, and looked at only under the lock.
        if f.try_lock().is_ok() && in_place(&f, &p) && is_old(f.metadata().unwrap()) {
            remove(&other);
            std::fs::remove_file(&p).unwrap();
        }
    }
}

/// Remove a directory that may be read-only.
pub fn remove_dir(dir: &Path) {
    set_writable(dir, true);
    std::fs::remove_dir_all(dir).unwrap();
}

/// Take the write bits off `dir` and all below it, or give the owner
/// all on the directories, which is what a removal needs. Links are not
/// followed.
fn set_writable(dir: &Path, writable: bool) {
    let set = |p: &Path| {
        let mode = std::fs::metadata(p).unwrap().permissions().mode();
        let mode = if writable {
            mode | 0o700
        } else {
            mode & !0o222
        };
        std::fs::set_permissions(p, PermissionsExt::from_mode(mode)).unwrap();
    };
    if writable {
        set(dir);
    }
    for e in std::fs::read_dir(dir).unwrap() {
        let e = e.unwrap();
        let kind = e.file_type().unwrap();
        if kind.is_dir() {
            set_writable(&e.path(), writable);
        } else if kind.is_file() && !writable {
            set(&e.path());
        }
    }
    if !writable {
        set(dir);
    }
}
