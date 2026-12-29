//! Fixtures kept on disk, so that the tests of one binary build each once.
//!
//! nextest runs every test in a process of its own: a fixture in a
//! `static OnceLock` is built again for every test that reads it. Here it is
//! built by the first process that asks for it, under a lock, and opened by
//! the others. No test depends on another one having run: whichever comes
//! first builds.
//!
//! A cached fixture is for tests that only read it. Its files are made
//! read-only, so that a test which writes to one fails; such a test builds a
//! fixture of its own.
//!
//! What a fixture is keyed by: the test binary (its path, size, inode and
//! time, so new code of the fixture or of the engine makes a new one), the
//! gits that write the repositories, and the inputs the caller names. The
//! synthetic fixtures of `fixtures/make_fixtures.sh` depend on the script
//! and git alone, and all binaries share them.
//!
//! Every process holds a shared lock on its binary's directory until it
//! exits. The first process of a rebuilt binary removes the directories of
//! the builds before it that no process holds.
//!
//! Include it as `mod cached;`.

#![allow(dead_code)]

use std::fs::{File, OpenOptions};
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use lanternfish_core::fixtures::{self, history as hfx};
use lanternfish_core::{Engine, HashAlgo, Manifest};
use lanternfish_index::SpikeEngine;
use lanternfish_server::snapshot::{IndexSnapshot, SpikeSnapshot};
use serde_json::{Value, json};

/// The groups of fixtures this process uses, each with the lock on it.
static HELD: Mutex<Vec<(PathBuf, File)>> = Mutex::new(Vec::new());

/// Written last: a directory without it was not finished, and is built again.
const DONE: &str = ".complete";

/// The directory `build` fills, for this binary, `name` and `inputs`.
/// `inputs` holds whatever else the content depends on: two fixtures of one
/// name with different inputs are two directories.
pub fn dir(name: &str, inputs: &[u8], build: impl FnOnce(&Path)) -> PathBuf {
    let exe = std::env::current_exe().unwrap();
    let stem = exe.file_name().unwrap().to_str().unwrap();
    // Without the hash cargo adds, which another build may change.
    let program = stem.rsplit_once('-').map_or(stem, |(p, _)| p);
    keyed(program, &[&file_id(&exe)], name, inputs, build)
}

/// The manifest `build` returns, and the mirrors it wrote.
pub fn manifest(name: &str, build: impl FnOnce(&Path) -> Manifest) -> Manifest {
    let d = dir(name, b"", |d| build(d).save(d.join("manifest")).unwrap());
    Manifest::load(d.join("manifest")).unwrap()
}

/// What `build` writes to a directory, and the strings it returns, such as
/// commit ids.
pub fn with_ids(name: &str, build: impl FnOnce(&Path) -> Vec<String>) -> (PathBuf, Vec<String>) {
    let d = dir(name, b"", |d| {
        std::fs::write(d.join("ids"), json!(build(d)).to_string()).unwrap();
    });
    let ids = std::fs::read_to_string(d.join("ids")).unwrap();
    (d, serde_json::from_str(&ids).unwrap())
}

/// `fixtures::build`: the synthetic fixtures, one copy for all binaries.
pub fn fixtures() -> Manifest {
    Manifest::load(fixtures_file()).unwrap()
}

/// The manifest file of [`fixtures`].
pub fn fixtures_file() -> PathBuf {
    let script = std::fs::read(fixtures::script_path()).unwrap();
    let d = keyed("fixtures", &[&script], "all", b"", |d| {
        fixtures::build(d).unwrap();
    });
    d.join("fixtures.manifest.json")
}

/// An index directory over `m`, as `SpikeEngine::legacy_d2` writes it.
pub fn index(m: &Manifest) -> PathBuf {
    index_with(m, "idx", SpikeEngine::legacy_d2)
}

/// The snapshot of [`index`].
pub fn open(m: &Manifest) -> Arc<dyn IndexSnapshot> {
    Arc::new(SpikeSnapshot::open(m, &index(m), 1).unwrap())
}

/// [`index`] by another engine; `name` tells the engines of a binary apart.
pub fn index_with(m: &Manifest, name: &str, engine: impl FnOnce() -> SpikeEngine) -> PathBuf {
    dir(name, m.to_json_string().unwrap().as_bytes(), |d| {
        engine().index(m, d).unwrap();
    })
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

/// The gits that write the fixtures: the one the product and the script take,
/// and the first on `PATH`, which some helpers run.
fn git_id() -> Vec<u8> {
    let path = std::env::var_os("PATH").unwrap_or_default();
    let on_path = lanternfish_core::git::git_on_path(&path);
    let own = Some(lanternfish_core::git::git_binary()).filter(|g| g.is_absolute());
    let ids = [own, on_path].into_iter().flatten();
    let ids: Vec<Vec<u8>> = ids.map(|g| file_id(&g)).collect();
    assert!(!ids.is_empty(), "no git");
    ids.concat()
}

fn hash(parts: &[&[u8]]) -> String {
    let mut h = blake3::Hasher::new();
    for part in parts {
        h.update(&(part.len() as u64).to_le_bytes());
        h.update(part);
    }
    h.finalize().to_hex()[..16].to_owned()
}

/// `name` for `inputs` in the group `group.<hash of of>`: every fixture of one
/// build of a test binary is in one group.
fn keyed(
    group: &str,
    of: &[&[u8]],
    name: &str,
    inputs: &[u8],
    build: impl FnOnce(&Path),
) -> PathBuf {
    let root = Path::new(env!("CARGO_TARGET_TMPDIR")).join("cached");
    std::fs::create_dir_all(&root).unwrap();
    let root = root.canonicalize().unwrap();
    let in_group = root.join(format!(
        "{group}.{}",
        hash(&[&[&git_id()[..]], of].concat())
    ));
    hold(&root, group, &in_group);
    let at = in_group.join(format!("{name}.{}", hash(&[inputs])));
    let lock = lock_file(&at);
    lock.lock().unwrap();
    // Another process, or another thread, may have built it by now.
    if !at.join(DONE).exists() {
        if at.exists() {
            std::fs::remove_dir_all(&at).unwrap();
        }
        std::fs::create_dir(&at).unwrap();
        build(&at);
        read_only(&at);
        std::fs::write(at.join(DONE), b"").unwrap();
    }
    at
}

/// Hold the group `at` until this process exits: no other process removes it.
/// The first use of a group removes the groups of the same name that no
/// process holds: those of an earlier build.
fn hold(root: &Path, group: &str, at: &Path) {
    let mut held = HELD.lock().unwrap();
    if held.iter().any(|(p, _)| p == at) {
        return;
    }
    let lock = lock_file(at);
    lock.lock_shared().unwrap();
    if std::fs::create_dir(at).is_ok() {
        for e in std::fs::read_dir(root).unwrap() {
            let p = e.unwrap().path();
            let of = p.file_name().unwrap().to_str().unwrap().rsplit_once('.');
            let same = of.is_some_and(|(g, key)| g == group && key != "lock");
            // The lock files stay: a process may be about to lock one.
            if same && p != at && lock_file(&p).try_lock().is_ok() {
                let _ = std::fs::remove_dir_all(&p);
            }
        }
    }
    assert!(at.is_dir(), "{}", at.display());
    held.push((at.to_owned(), lock));
}

fn lock_file(at: &Path) -> File {
    let mut p = at.as_os_str().to_owned();
    p.push(".lock");
    let mut o = OpenOptions::new();
    o.create(true).truncate(false).write(true).open(p).unwrap()
}

/// Take the write bits off every file below `dir`. The directories keep
/// theirs, so that `rm -rf target` still works.
fn read_only(dir: &Path) {
    for e in std::fs::read_dir(dir).unwrap() {
        let e = e.unwrap();
        let kind = e.file_type().unwrap();
        if kind.is_dir() {
            read_only(&e.path());
        } else if kind.is_file() {
            let mode = e.metadata().unwrap().permissions().mode() & !0o222;
            std::fs::set_permissions(e.path(), PermissionsExt::from_mode(mode)).unwrap();
        }
    }
}
