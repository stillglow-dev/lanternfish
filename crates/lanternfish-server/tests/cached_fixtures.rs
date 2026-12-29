//! The cache of fixtures the server tests share (`support/cached.rs`): its
//! key holds what a fixture is made from, a fixture cannot be written to,
//! one is removed only when it is old and nobody uses it, and no order of
//! callers, nor a builder that dies, makes one wait for ever or get half a
//! fixture.

#[path = "support/cached.rs"]
mod cached;
#[path = "support/corpus.rs"]
mod corpus;

use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::mpsc;
use std::time::{Duration, SystemTime};

use cached::{Cache, Step};
use lanternfish_core::HashAlgo;
use lanternfish_core::fixtures::{self, history as hfx};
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
    age_by(dir, 2);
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

const STEP: &str = "LF_CACHED_FIXTURES_TEST_STEP";

/// The test `name` of this program in a process of its own, for `dir` and
/// `step`. Its standard input stays open until the handle is dropped.
fn child(name: &str, dir: &Path, step: &str) -> Child {
    let mut c = Command::new(std::env::current_exe().unwrap());
    c.args(["--exact", name]).env(DIR, dir).env(STEP, step);
    c.stdin(Stdio::piped()).stdout(Stdio::null());
    c.spawn().unwrap()
}

/// What [`child`] was started with, in the child.
fn started() -> Option<(PathBuf, String)> {
    let dir = std::env::var_os(DIR)?;
    Some((dir.into(), std::env::var(STEP).unwrap()))
}

/// Say to the parent, by a file, that this process is where it should be,
/// and stay until it is killed or the parent lets go.
fn stay(dir: &Path) {
    std::fs::write(dir.join("there"), b"").unwrap();
    let _ = std::io::read_to_string(std::io::stdin());
}

/// Wait until `child` has made the file `p`, however long that takes: only a
/// child that ended without it fails the test.
fn wait_for(p: &Path, child: &mut Child) {
    loop {
        // Asked first: a child may make the file and end between the two.
        let ended = child.try_wait().unwrap();
        if p.exists() {
            return;
        }
        assert!(ended.is_none(), "no {}: {ended:?}", p.display());
        std::thread::sleep(Duration::from_millis(5));
    }
}

/// What is not done by then hangs. No time that a slow machine may take: it
/// is only a little less than the 30 minutes after which nextest stops a test
/// (`.config/nextest.toml`), so that a hang is reported by its name.
const LIMIT: Duration = Duration::from_secs(25 * 60);

/// The order that hung: a caller finds no fixture; before it tries the
/// exclusive lock another one builds the fixture, and has it in use from then
/// on. The first must get it at once, whether the other is a thread of the
/// same process or a process that goes on.
#[test]
fn a_caller_that_comes_late_does_not_wait_for_the_users() {
    const THIS: &str = "a_caller_that_comes_late_does_not_wait_for_the_users";
    if let Some((dir, _)) = started() {
        small(&dir.join("cache"), "one");
        return stay(&dir);
    }
    for threads in [true, false] {
        let dir = scratch();
        let at = dir.path().join("cache");
        let (tell, told) = mpsc::channel();
        let root = dir.path().to_owned();
        let late = move || {
            let other = std::cell::RefCell::new(None);
            let step = |step| {
                if step != Step::Missing || other.borrow().is_some() {
                    return;
                }
                if threads {
                    let at = root.join("cache");
                    std::thread::spawn(move || small(&at, "one"))
                        .join()
                        .unwrap();
                    *other.borrow_mut() = Some(None);
                } else {
                    let mut c = child(THIS, &root, "");
                    wait_for(&root.join("there"), &mut c);
                    *other.borrow_mut() = Some(Some(c));
                }
            };
            let cache = Cache {
                step: &step,
                ..Cache::new(&at)
            };
            let d = cache.get("x", &[b"one"], |_| panic!("built twice"));
            // The other process uses it all the time.
            let c = other.take().expect("the order was forced");
            if let Some(mut c) = c {
                assert!(c.try_wait().unwrap().is_none());
                drop(c.stdin.take());
                assert!(c.wait().unwrap().success());
            }
            tell.send(d).unwrap();
        };
        // Not joined: a thread that hangs ends with the process.
        std::thread::spawn(late);
        let d = told.recv_timeout(LIMIT);
        let d = d.unwrap_or_else(|_| panic!("the late caller hangs (threads: {threads})"));
        assert_eq!(std::fs::read(d.join("sub").join("f")).unwrap(), b"one");
        cached::remove_dir(dir.path());
    }
}

/// A builder that is killed, at each step of a build, leaves nothing that is
/// taken for a fixture: the next caller gets a whole one, and builds it
/// unless the link was in place.
#[test]
fn a_builder_that_is_killed_leaves_no_half_fixture() {
    const THIS: &str = "a_builder_that_is_killed_leaves_no_half_fixture";
    let files = |d: &Path| {
        std::fs::write(d.join("a"), b"a").unwrap();
        std::fs::write(d.join("b"), b"b").unwrap();
    };
    if let Some((dir, last)) = started() {
        let at = dir.join("cache");
        let step = |step| {
            if format!("{step:?}") == last {
                stay(&dir);
            }
        };
        let cache = Cache {
            step: &step,
            ..Cache::new(&at)
        };
        cache.get("x", &[], |d| {
            std::fs::write(d.join("a"), b"a").unwrap();
            if last == "half" {
                stay(&dir);
            }
            files(d);
        });
        return;
    }
    let steps = [
        ("Missing", true),
        ("Locked", true),
        ("Begun", true),
        ("half", true),
        ("Filled", true),
        ("ReadOnly", true),
        ("Linked", true),
        ("Published", false),
        ("Released", false),
    ];
    for (step, again) in steps {
        let dir = scratch();
        let at = dir.path().join("cache");
        let mut c = child(THIS, dir.path(), step);
        wait_for(&dir.path().join("there"), &mut c);
        // A caller that comes while the builder hangs is not let in, and
        // does not wait for ever.
        if again && step != "Missing" {
            let cache = Cache {
                wait: Duration::from_millis(100),
                ..Cache::new(&at)
            };
            let get = || cache.get("x", &[], |_| panic!("two builders"));
            let e = std::panic::catch_unwind(std::panic::AssertUnwindSafe(get)).unwrap_err();
            let e = e.downcast::<String>().unwrap();
            assert!(e.contains("is not to be had"), "{step}: {e}");
        }
        // SIGKILL.
        c.kill().unwrap();
        assert!(!c.wait().unwrap().success());

        let built = std::cell::Cell::new(false);
        let d = cached::keyed_in(&at, "x", &[], |d| {
            built.set(true);
            files(d);
        });
        assert_eq!(built.get(), again, "{step}");
        for f in ["a", "b"] {
            assert_eq!(std::fs::read(d.join(f)).unwrap(), f.as_bytes(), "{step}");
        }
        // The link, the directory and the lock file: the rest is gone.
        assert_eq!(std::fs::read_dir(&at).unwrap().count(), 3, "{step}");
        cached::remove_dir(dir.path());
    }
}

/// The file `p`, locked exclusive. A lock that was just let go may be refused
/// for a moment: a child that another test of this program starts holds a copy
/// of the handle between `fork` and `exec`.
fn lock_within(p: &Path, limit: Duration) -> std::fs::File {
    let f = std::fs::File::open(p).unwrap();
    let since = std::time::Instant::now();
    loop {
        match f.try_lock() {
            Ok(()) => return f,
            Err(std::fs::TryLockError::WouldBlock) => assert!(
                since.elapsed() < limit,
                "{} is still locked after {limit:?}: another process, or another handle of \
                 this one, holds it",
                p.display()
            ),
            Err(std::fs::TryLockError::Error(e)) => panic!("{}: {e}", p.display()),
        }
        std::thread::sleep(Duration::from_millis(5));
    }
}

/// A lock that is let go in time is got, and one that is not is named.
#[test]
fn a_lock_that_stays_held_is_named() {
    let dir = scratch();
    let p = dir.path().join("x.in-use");
    let holder = std::fs::File::create(&p).unwrap();
    holder.try_lock().unwrap();
    let get = || lock_within(&p, Duration::from_millis(100));
    let e = std::panic::catch_unwind(get).unwrap_err();
    let e = e.downcast::<String>().unwrap();
    assert!(e.contains(p.to_str().unwrap()), "{e}");
    assert!(e.contains("still locked after 100ms"), "{e}");
    std::thread::scope(|s| {
        s.spawn(|| {
            std::thread::sleep(Duration::from_millis(100));
            holder.unlock().unwrap();
        });
        lock_within(&p, LIMIT);
    });
}

/// The time that the message `e` says was waited, in milliseconds.
fn waited_ms(e: &str) -> f64 {
    let (_, rest) = e.split_once(": waited ").unwrap_or_else(|| panic!("{e}"));
    let (time, _) = rest.split_once(", the limit is ").unwrap();
    let unit = time.trim_start_matches(|c: char| c.is_ascii_digit() || c == '.');
    let number: f64 = time[..time.len() - unit.len()].parse().unwrap();
    // The units of a `Duration` as `{:?}` writes it.
    let ms = match unit {
        "ns" => 1e-6,
        "µs" => 1e-3,
        "ms" => 1.0,
        "s" => 1e3,
        _ => panic!("{time}"),
    };
    number * ms
}

/// Whoever cannot get a fixture fails in the end, and says which fixture and
/// which lock file.
#[test]
fn a_caller_that_waits_too_long_says_for_what() {
    says_for_what_it_waited(Duration::ZERO);
}

/// It says so however long it took: a machine may stand still for longer than
/// the limit.
#[test]
fn a_caller_that_stood_still_says_for_what_it_waited() {
    says_for_what_it_waited(Duration::from_millis(1_100));
}

/// A caller that stands still for `stall` before its first attempt at the
/// lock, which another one holds.
fn says_for_what_it_waited(stall: Duration) {
    let limit = Duration::from_millis(200);
    let dir = scratch();
    let at = dir.path().canonicalize().unwrap();
    let error = |cache: &Cache| {
        let get = || cache.get("x", &[], |_| panic!("locked"));
        let e = std::panic::catch_unwind(std::panic::AssertUnwindSafe(get)).unwrap_err();
        *e.downcast::<String>().unwrap()
    };
    // Another handle of this very process holds the lock.
    let held = std::cell::RefCell::new(None);
    let step = |_| {
        let mut held = held.borrow_mut();
        if held.is_none() {
            // Which key it is shows in the name of a lock file made here.
            let e = std::panic::catch_unwind(|| {
                cached::keyed_in(&at, "x", &[], |_| panic!("stopped"));
            });
            assert!(e.is_err());
            let mut all = std::fs::read_dir(&at).unwrap().map(|e| e.unwrap().path());
            let lock = all.find(|p| p.extension().is_some_and(|x| x == "in-use"));
            let lock = lock.unwrap();
            let f = lock_within(&lock, LIMIT);
            *held = Some((lock, f));
            std::thread::sleep(stall);
        }
    };
    let cache = Cache {
        wait: limit,
        step: &step,
        ..Cache::new(&at)
    };
    let e = error(&cache);
    let held = held.borrow();
    let lock = held.as_ref().unwrap().0.to_str().unwrap();
    let fixture = lock.strip_suffix(".in-use").unwrap();
    assert!(e.contains(&format!("the fixture {fixture} ")), "{e}");
    assert!(e.contains(&format!("{lock} is locked")), "{e}");
    // How long it waited and what the limit was, and what to do about it.
    // It is the time measured, so nothing bounds it from above.
    let least = limit.max(stall).as_millis() as f64;
    assert!(waited_ms(&e) >= least, "{e}");
    assert!(e.contains(&format!("the limit is {limit:?}")), "{e}");
    assert!(e.contains(&format!("`lsof {lock}`")), "{e}");
    assert!(e.contains("raise `WAIT`"), "{e}");
    cached::remove_dir(dir.path());
}

/// Four processes of four threads each ask for the same three fixtures: each
/// is built once, and all get it whole.
#[test]
fn many_at_once_build_each_fixture_once() {
    const THIS: &str = "many_at_once_build_each_fixture_once";
    if let Some((dir, me)) = started() {
        let one = |thread: usize| {
            for i in 0..3 {
                let n = (i + thread) % 3;
                let name = format!("x{n}");
                let d = cached::keyed_in(&dir.join("cache"), &name, &[], |d| {
                    let log = dir.join(format!("built-{n}-{me}-{thread}"));
                    std::fs::write(log, b"").unwrap();
                    std::fs::write(d.join("a"), b"a").unwrap();
                    std::thread::sleep(Duration::from_millis(5));
                    std::fs::write(d.join("b"), b"b").unwrap();
                });
                assert!(d.join("a").is_file() && d.join("b").is_file());
            }
        };
        std::thread::scope(|s| {
            for thread in 0..4 {
                s.spawn(move || one(thread));
            }
        });
        return;
    }
    let dir = scratch();
    let all: Vec<_> = (0..4)
        .map(|me| child(THIS, dir.path(), &me.to_string()))
        .collect();
    for mut c in all {
        assert!(c.wait().unwrap().success());
    }
    let built = std::fs::read_dir(dir.path()).unwrap();
    assert_eq!(built.count(), 3 + 1, "three builds, and the cache");
    cached::remove_dir(dir.path());
}

/// Set the lock files under `dir` to `days` ago.
fn age_by(dir: &Path, days: u32) {
    for e in std::fs::read_dir(dir).unwrap() {
        let p = e.unwrap().path();
        if p.extension().is_some_and(|x| x == "in-use") {
            let f = std::fs::OpenOptions::new().write(true).open(&p).unwrap();
            let ago = days * Duration::from_secs(24 * 60 * 60);
            f.set_modified(SystemTime::now() - ago).unwrap();
        }
    }
}

/// The fixtures of a test program or a name that is gone are removed by the
/// next build of any program, seven days after their last use, but not while
/// a process holds them.
#[test]
fn a_fixture_of_a_name_that_is_gone_goes_too() {
    const THIS: &str = "a_fixture_of_a_name_that_is_gone_goes_too";
    if let Some((dir, step)) = started() {
        small(&dir.join("gone"), "old");
        if step == "stays" {
            stay(&dir);
        }
        return;
    }
    let dir = scratch();
    let (gone, new) = (dir.path().join("gone"), dir.path().join("new"));
    let count = || std::fs::read_dir(&gone).unwrap().count();
    let build = |name: &str| {
        let cache = Cache {
            siblings: true,
            ..Cache::new(&new)
        };
        cache.get(name, &[], |_| ());
    };
    assert!(child(THIS, dir.path(), "").wait().unwrap().success());
    age_by(&gone, 6);
    build("a");
    assert_eq!(count(), 4, "six days: kept");

    let mut user = child(THIS, dir.path(), "stays");
    wait_for(&dir.path().join("there"), &mut user);
    age_by(&gone, 8);
    build("b");
    assert_eq!(count(), 4, "in use: kept");
    drop(user.stdin.take());
    assert!(user.wait().unwrap().success());
    build("c");
    assert_eq!(count(), 0, "eight days, and not used: removed");
    assert_eq!(std::fs::read_dir(&new).unwrap().count(), 3 * 3);
    cached::remove_dir(dir.path());
}

/// A hash of every file under `root`, by its path, with `root` itself taken
/// out of the bytes: as it is given, and without the links in it, as git
/// writes it to `FETCH_HEAD`. Not the worktrees that `make_corpus` commits
/// from (`work`): their index holds times.
fn content(root: &Path) -> String {
    fn walk(root: &Path, dir: &Path, names: &regex::bytes::Regex, h: &mut blake3::Hasher) {
        let mut all: Vec<_> = std::fs::read_dir(dir)
            .unwrap()
            .map(|e| e.unwrap().path())
            .collect();
        all.sort();
        for p in all {
            if p.is_dir() {
                if p.file_name().unwrap() != "work" {
                    walk(root, &p, names, h);
                }
                continue;
            }
            let bytes = std::fs::read(&p).unwrap();
            let bytes = names.replace_all(&bytes, &b"ROOT"[..]);
            let name = p.strip_prefix(root).unwrap().to_str().unwrap();
            for part in [name.as_bytes(), &bytes] {
                h.update(&(part.len() as u64).to_le_bytes());
                h.update(part);
            }
        }
    }
    let resolved = root.canonicalize().unwrap();
    let names = [root, &resolved].map(|p| regex::escape(p.to_str().unwrap()));
    let names = regex::bytes::Regex::new(&names.join("|")).unwrap();
    let mut h = blake3::Hasher::new();
    walk(root, root, &names, &mut h);
    h.finalize().to_string()
}

/// No git configuration of the user or the machine changes a fixture, by
/// whichever way it is named, also through `include.path`: so the key does
/// not hold it. Nor does it matter whether the way to the fixture leads
/// through a link.
#[test]
fn the_users_git_config_changes_no_fixture() {
    const THIS: &str = "the_users_git_config_changes_no_fixture";
    if let Some((dir, step)) = started() {
        let out = dir.join(step);
        let sub = |name: &str| {
            let d = out.join(name);
            std::fs::create_dir_all(&d).unwrap();
            d
        };
        // What attributes and `core.autocrlf` would rewrite.
        let files = vec![
            ("a.txt", "one\n".to_owned()),
            ("b.txt", "two\r\nthree\r\n$Id$\n".to_owned()),
        ];
        let specs = vec![("t/a", "main", vec![("main", files)])];
        let own = corpus::make_corpus(&sub("corpus"), "t", specs);
        let script = cached::run_script(&fixtures::script_path(), &sub("script"));
        let history = hfx::build(&sub("history"), HashAlgo::Sha1, hfx::Hidden::Base).unwrap();
        let mut ids = Vec::new();
        for r in own.repos.iter().chain(&script.repos) {
            ids.extend(r.refs.iter().map(|r| format!("{} {}", r.name, r.commit)));
        }
        ids.extend([format!("{:?}", history.commits), history.main]);
        ids.push(format!("content {}", content(&out)));
        std::fs::write(out.join("ids"), ids.join("\n")).unwrap();
        return;
    }
    let dir = scratch();
    let home = dir.path().join("home");
    std::fs::create_dir_all(home.join(".config/git")).unwrap();
    // It adds a line to every commit, and so changes every commit id.
    let mut extra = "[i18n]\n\tcommitEncoding = ISO-8859-1\n".to_owned();
    // These change the bytes of a blob, leave files out of a commit, or make
    // another kind of repository. The attributes and the ignore file are
    // named here and lie where git looks without being told.
    let at = home.join(".config/git");
    std::fs::write(
        at.join("attributes"),
        "* text eol=crlf ident filter=upper\n",
    )
    .unwrap();
    std::fs::write(at.join("ignore"), "*.txt\n").unwrap();
    extra.push_str(&format!(
        "[core]\n\tattributesFile = {0}/attributes\n\texcludesFile = {0}/ignore\n\
         \tautocrlf = true\n\teol = crlf\n\
         [init]\n\tdefaultBranch = theirs\n\tdefaultObjectFormat = sha256\n\
         \tdefaultRefFormat = reftable\n\
         [filter \"upper\"]\n\tclean = tr a-z A-Z\n",
        at.display()
    ));
    std::fs::write(home.join("extra"), extra).unwrap();
    let config = "[include]\n\tpath = extra\n";
    for f in [".gitconfig", ".config/git/config"] {
        let f = home.join(f);
        std::fs::write(
            &f,
            config.replace("extra", home.join("extra").to_str().unwrap()),
        )
        .unwrap();
    }
    let real = dir.path().join("real");
    let link = dir.path().join("link");
    std::fs::create_dir(&real).unwrap();
    std::os::unix::fs::symlink(&real, &link).unwrap();
    let run = |at: &Path, step: &str, theirs: bool| {
        let mut c = Command::new(std::env::current_exe().unwrap());
        c.args(["--exact", THIS]);
        c.env(DIR, at).env(STEP, step);
        if theirs {
            c.env("HOME", &home)
                .env("XDG_CONFIG_HOME", home.join(".config"))
                .env("GIT_CONFIG_GLOBAL", home.join(".gitconfig"))
                .env("GIT_CONFIG_SYSTEM", home.join(".gitconfig"))
                .env("GIT_CONFIG_COUNT", "1")
                .env("GIT_CONFIG_KEY_0", "include.path")
                .env("GIT_CONFIG_VALUE_0", home.join("extra"));
        }
        assert!(c.status().unwrap().success());
        std::fs::read_to_string(at.join(step).join("ids")).unwrap()
    };
    let plain = run(&real, "plain", false);
    assert!(plain.lines().count() > 5);
    assert_eq!(run(&real, "theirs", true), plain);
    assert_eq!(run(&link, "plain-by-link", false), plain);
    assert_eq!(run(&link, "theirs-by-link", true), plain);
}

/// The product's git reads the system's attributes file, which no variable
/// turns off for it, wherever that git was built to look: the key holds the
/// file that this git names, not one at a fixed place.
#[test]
fn the_system_attributes_of_the_products_git_are_in_the_key() {
    const THIS: &str = "the_system_attributes_of_the_products_git_are_in_the_key";
    if let Some((dir, step)) = started() {
        let d = small(&dir.join("cache"), "one");
        let name = d.file_name().unwrap().to_str().unwrap();
        std::fs::write(dir.join(step), name).unwrap();
        return;
    }
    let dir = scratch();
    let attributes = dir.path().join("etc-gitattributes");
    let git = dir.path().join("git");
    let script = format!(
        "#!/bin/sh\ncase \"$*\" in *GIT_ATTR_SYSTEM*) echo '{}';; *) exec '{}' \"$@\";; esac\n",
        attributes.display(),
        lanternfish_core::git::git_binary().display()
    );
    std::fs::write(&git, script).unwrap();
    std::fs::set_permissions(&git, PermissionsExt::from_mode(0o755)).unwrap();
    let key = |step: &str| {
        let mut c = Command::new(std::env::current_exe().unwrap());
        c.args(["--exact", THIS]).env("LANTERNFISH_GIT", &git);
        c.env(DIR, dir.path()).env(STEP, step);
        assert!(c.status().unwrap().success());
        let name = std::fs::read_to_string(dir.path().join(step)).unwrap();
        // `<name>.<key>.<random>`.
        name.split('.').nth(1).unwrap().to_owned()
    };
    let none = key("none");
    assert_eq!(key("none-again"), none);
    std::fs::write(&attributes, "* -text\n").unwrap();
    let one = key("one");
    std::fs::write(&attributes, "* text eol=crlf\n").unwrap();
    let other = key("other");
    assert!(none != one && one != other && none != other);
    cached::remove_dir(dir.path());
}

/// A git that is too old to name the system's attributes file fails a test
/// with the version that is needed and the one that was found.
#[test]
fn a_git_that_is_too_old_is_named_with_the_version_needed() {
    const THIS: &str = "a_git_that_is_too_old_is_named_with_the_version_needed";
    if let Some((dir, _)) = started() {
        small(&dir.join("cache"), "one");
        return;
    }
    let dir = scratch();
    let git = dir.path().join("git");
    let run = |version: &str| {
        // As git 2.39 answers a variable it does not know.
        let script = format!(
            "#!/bin/sh\ncase \"$*\" in *--version*) echo 'git version {version}';; \
             *) echo 'usage: git var (-l | <variable>)' >&2; exit 129;; esac\n"
        );
        std::fs::write(&git, script).unwrap();
        std::fs::set_permissions(&git, PermissionsExt::from_mode(0o755)).unwrap();
        let mut c = Command::new(std::env::current_exe().unwrap());
        c.args(["--exact", THIS, "--nocapture"]);
        c.env("LANTERNFISH_GIT", &git);
        let out = c.env(DIR, dir.path()).env(STEP, "").output().unwrap();
        assert!(!out.status.success());
        String::from_utf8_lossy(&out.stderr).into_owned()
    };
    let (major, minor) = lanternfish_core::git::MIN_GIT;
    let needed = format!("need git {major}.{minor} or later");
    let old = run("2.39.5 (Apple Git-154)");
    assert!(old.contains(&needed), "{old}");
    assert!(
        old.contains("is git version 2.39.5 (Apple Git-154)"),
        "{old}"
    );
    assert!(old.contains(git.to_str().unwrap()), "{old}");
    // One that is new enough fails for another reason, which is git's own.
    let new = run(&format!("{major}.{minor}.0"));
    assert!(!new.contains(&needed), "{new}");
    assert!(new.contains("usage: git var"), "{new}");
}

/// Every git that a program with cached fixtures runs itself is the one of
/// `support/fixed_git.rs`.
#[test]
fn no_fixture_is_made_by_another_git() {
    let tests = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests");
    let plain = ["Command::new(", "\"git\")"].concat();
    let mut seen = 0;
    for dir in [tests.clone(), tests.join("support")] {
        for e in std::fs::read_dir(&dir).unwrap() {
            let p = e.unwrap().path();
            if p.extension().is_none_or(|x| x != "rs") || p.ends_with("fixed_git.rs") {
                continue;
            }
            let text = std::fs::read_to_string(&p).unwrap();
            if dir != tests || text.contains("cached") || text.contains("support/web.rs") {
                seen += 1;
                assert!(!text.contains(&plain), "{}", p.display());
            }
        }
    }
    assert!(seen > 40);
}
