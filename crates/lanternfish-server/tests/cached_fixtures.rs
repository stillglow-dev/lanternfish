//! The cache of fixtures the server tests share (`support/cached.rs`): its
//! key holds what a fixture is made from, a fixture cannot be written to,
//! and one is removed only when it is old and nobody uses it.

#[path = "support/cached.rs"]
mod cached;

use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, SystemTime};

use lanternfish_core::fixtures;
use lanternfish_core::git::git_cmd;

fn scratch() -> tempfile::TempDir {
    tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).unwrap()
}

/// `leak.rs` builds its corpus with `make_fixtures.sh`, which is read when
/// the test runs and not when it is compiled. An edit of the script is a new
/// fixture for the same test program; the same bytes are the same one.
#[test]
fn an_edit_of_the_script_is_a_new_fixture() {
    let dir = scratch();
    let script = dir.path().join("make_fixtures.sh");
    let text = std::fs::read_to_string(fixtures::script_path()).unwrap();
    std::fs::write(&script, &text).unwrap();
    let build = || cached::scripted("mirrors", &script, |m| m.tier = "changed".into());
    let main = |m: &lanternfish_core::Manifest| {
        let r = m.repo("fixtures/alpha").unwrap();
        let main = r.refs.iter().find(|r| r.name == "refs/heads/main").unwrap();
        let show = ["show", &format!("{}:README.md", main.commit)];
        let out = git_cmd(&r.mirror_path).args(show).output().unwrap();
        assert!(out.status.success());
        (main.commit.clone(), String::from_utf8(out.stdout).unwrap())
    };
    let before = build();
    assert_eq!(before.tier, "changed");
    assert_eq!(build(), before, "the same script: the same fixture");

    let line = "Alpha is a tiny service used as a lanternfish fixture.\n";
    assert_eq!(text.matches(line).count(), 1);
    std::fs::write(&script, text.replace(line, "EDITED_MARKER\n")).unwrap();
    let after = build();
    let ((old, old_text), (new, new_text)) = (main(&before), main(&after));
    assert_ne!(new, old);
    assert!(old_text.contains(line) && !old_text.contains("EDITED_MARKER"));
    assert!(new_text.contains("EDITED_MARKER") && !new_text.contains(line));
    // An index is keyed by the manifest, and so by the new mirrors.
    assert_ne!(cached::index(&after), cached::index(&before));

    std::fs::write(&script, &text).unwrap();
    assert_eq!(build(), before, "the first script again");
}

/// Every other input a caller names is in the key too.
#[test]
fn another_input_is_another_fixture() {
    let dir = scratch();
    let make = |input: &[u8]| {
        let write = |d: &Path| std::fs::write(d.join("f"), input).unwrap();
        cached::keyed_in(dir.path(), "x", &[input], write)
    };
    let (a, b) = (make(b"a"), make(b"b"));
    assert_ne!(a, b);
    assert_eq!(std::fs::read(a.join("f")).unwrap(), b"a");
    assert_eq!(std::fs::read(b.join("f")).unwrap(), b"b");
    assert_eq!(make(b"a"), a);
    cached::remove_dir(dir.path());
}

/// A test that writes to a cached fixture fails: git adds no object and
/// moves no ref, a file is not replaced, a database is not written.
#[test]
fn a_cached_fixture_cannot_be_written_to() {
    fn all(p: &Path, out: &mut Vec<PathBuf>) {
        out.push(p.to_owned());
        if p.symlink_metadata().unwrap().is_dir() {
            for e in std::fs::read_dir(p).unwrap() {
                all(&e.unwrap().path(), out);
            }
        }
    }
    let m = cached::fixtures();
    let root = cached::fixtures_file();
    let mut paths = Vec::new();
    all(root.parent().unwrap(), &mut paths);
    assert!(paths.len() > 50);
    for p in paths {
        let meta = p.symlink_metadata().unwrap();
        assert!(!meta.is_symlink());
        assert_eq!(meta.permissions().mode() & 0o222, 0, "{}", p.display());
    }

    let alpha = m.repo("fixtures/alpha").unwrap();
    let git = |args: &[&str]| {
        let mut c = git_cmd(&alpha.mirror_path);
        let c = c.args(args).stdin(Stdio::null()).stderr(Stdio::null());
        c.output().unwrap().status.success()
    };
    let commit = &alpha.refs[0].commit;
    assert!(git(&["cat-file", "-e", commit]));
    let this = file!().rsplit('/').next().unwrap();
    let new = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests")
        .join(this);
    assert!(!git(&["hash-object", "-w", "--", new.to_str().unwrap()]));
    assert!(!git(&["update-ref", "refs/heads/new", commit]));
    assert!(!git(&["update-ref", "-d", &alpha.refs[0].name]));
    assert!(!git(&["config", "a.b", "c"]));
    assert!(!git(&["repack", "-adq"]));

    assert!(std::fs::write(&root, b"").is_err());
    assert!(std::fs::rename(&root, root.with_extension("aside")).is_err());
    let graph = cached::graph(&m, |p| {
        let db = rusqlite::Connection::open(p).unwrap();
        db.execute_batch("CREATE TABLE t (a)").unwrap();
    });
    let db = rusqlite::Connection::open(&graph).unwrap();
    assert!(db.execute_batch("INSERT INTO t VALUES (1)").is_err());

    // A copy can be written to.
    let own = scratch();
    let copy = own.path().join("alpha.git");
    cached::copy_dir(&alpha.mirror_path, &copy);
    let mut git = git_cmd(&copy);
    git.args(["update-ref", "refs/heads/new", commit]);
    assert!(git.status().unwrap().success());
}

const DIR: &str = "LF_CACHED_FIXTURES_TEST_DIR";

/// Build the fixture `x` for `input` under `dir`.
fn small(dir: &Path, input: &str) -> PathBuf {
    cached::keyed_in(dir, "x", &[input.as_bytes()], |d| {
        std::fs::create_dir(d.join("sub")).unwrap();
        std::fs::write(d.join("sub").join("f"), input).unwrap();
        // As the engine's publish lock of an index directory.
        let mut beside = d.as_os_str().to_owned();
        beside.push(".lock");
        std::fs::write(beside, b"").unwrap();
    })
}

/// Make every lock file under `dir`, and so every fixture, two days old.
fn age(dir: &Path) {
    for e in std::fs::read_dir(dir).unwrap() {
        let p = e.unwrap().path();
        if p.extension().is_some_and(|x| x == "in-use") {
            let f = std::fs::OpenOptions::new().write(true).open(&p).unwrap();
            let day = Duration::from_secs(24 * 60 * 60);
            f.set_modified(SystemTime::now() - 2 * day).unwrap();
        }
    }
}

/// [`small`] in a process of its own, which has ended when this returns.
fn small_elsewhere(dir: &Path) {
    let mut c = Command::new(std::env::current_exe().unwrap());
    c.args(["--exact", "an_old_fixture_goes_when_nobody_uses_it"]);
    assert!(c.env(DIR, dir).status().unwrap().success());
}

/// A build removes the fixtures of the same name with another key, their lock
/// files and what the engine left beside them: only those that no process
/// uses, and only a day after their last use.
#[test]
fn an_old_fixture_goes_when_nobody_uses_it() {
    if let Some(dir) = std::env::var_os(DIR) {
        small(Path::new(&dir), "old");
        return;
    }
    let count = |dir: &Path| std::fs::read_dir(dir).unwrap().count();
    // The link, the directory, the lock file and the engine's lock file.
    let one = 4;

    let dir = scratch();
    small_elsewhere(dir.path());
    assert_eq!(count(dir.path()), one);
    small(dir.path(), "new");
    assert_eq!(count(dir.path()), 2 * one, "used today: kept");
    age(dir.path());
    small(dir.path(), "newer");
    // `new` is as old, but this process holds it.
    assert_eq!(count(dir.path()), 2 * one, "old and not used: removed");
    let new = small(dir.path(), "new");
    assert_eq!(std::fs::read(new.join("sub").join("f")).unwrap(), b"new");
    cached::remove_dir(dir.path());

    // A use makes it young again.
    let dir = scratch();
    small_elsewhere(dir.path());
    age(dir.path());
    small_elsewhere(dir.path());
    small(dir.path(), "new");
    assert_eq!(count(dir.path()), 2 * one);
    cached::remove_dir(dir.path());
}

/// A build that is stopped leaves no fixture, and the next one builds it.
/// Several at once build it once.
#[test]
fn a_fixture_is_there_whole_or_not_at_all() {
    let dir = scratch();
    let stopped = std::panic::catch_unwind(|| {
        cached::keyed_in(dir.path(), "x", &[], |d| {
            std::fs::write(d.join("half"), b"").unwrap();
            panic!("stopped");
        })
    });
    assert!(stopped.is_err());
    let builds = std::sync::atomic::AtomicUsize::new(0);
    let build = || {
        cached::keyed_in(dir.path(), "x", &[], |d| {
            builds.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            std::thread::sleep(Duration::from_millis(100));
            std::fs::write(d.join("whole"), b"").unwrap();
        })
    };
    let made: Vec<PathBuf> = std::thread::scope(|s| {
        let all: Vec<_> = (0..4).map(|_| s.spawn(build)).collect();
        all.into_iter().map(|t| t.join().unwrap()).collect()
    });
    assert_eq!(builds.into_inner(), 1);
    assert!(made.iter().all(|d| *d == made[0]));
    assert!(made[0].join("whole").is_file() && !made[0].join("half").exists());
    // The link, the directory and the lock file: nothing of the first build.
    assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 3);
    cached::remove_dir(dir.path());
}
