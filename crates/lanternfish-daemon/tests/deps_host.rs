//! The background build of the dependency graph (`deps_build`): when a
//! build is due, what it leaves in `data_dir/deps/`, and that nothing but a
//! sound graph is ever taken for one. The builder here writes a small fixed
//! file; the program has none.

mod common;
mod log_sink;

use std::os::unix::fs::{PermissionsExt, symlink};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::time::{Duration, Instant};

use anyhow::{Result, bail};
use lanternfish_core::{Engine, Manifest, RefEntry, fixtures};
use lanternfish_daemon::config::Config;
use lanternfish_daemon::deps_build::{
    BuildInput, CURRENT_FILE, Current, DepsStatus, GraphBuilder, Host, LOCK_MARK, Outcome, Signal,
    Timing, bytes_run_removes, read_current, remove_unused, run_loop,
};
use lanternfish_index::SpikeEngine;
use lanternfish_index::refusal::{Artifact, RebuildReason};
use lanternfish_index::tamper;

/// What the fixed builder writes.
const GRAPH: &[u8] = b"a small fixed graph\n";

/// How the fixed builder behaves.
#[derive(Debug, Clone, Copy, PartialEq)]
enum Mode {
    Ok,
    Fail,
    Panic,
    /// Returns a link to the finished file.
    Link,
    /// Returns a file outside its output directory.
    Outside,
    /// Return no regular file.
    Dir,
    Fifo,
}

/// Writes [`GRAPH`] and counts its builds.
struct Fixed {
    mode: Arc<Mutex<Mode>>,
    builds: Arc<AtomicU64>,
    format: &'static str,
}

impl GraphBuilder for Fixed {
    fn format(&self) -> &str {
        self.format
    }

    fn build(&self, input: &BuildInput<'_>) -> Result<PathBuf> {
        self.builds.fetch_add(1, Ordering::SeqCst);
        assert_eq!(std::fs::read_dir(input.out_dir).unwrap().count(), 0);
        assert_eq!(mode_of(input.out_dir), 0o700);
        let f = input.out_dir.join("out");
        std::fs::write(&f, GRAPH).unwrap();
        let mode = *self.mode.lock().unwrap();
        match mode {
            Mode::Ok => Ok(f),
            Mode::Fail => bail!("this build fails"),
            Mode::Panic => panic!("this build panics"),
            Mode::Link => {
                let l = input.out_dir.join("link");
                symlink(&f, &l).unwrap();
                Ok(l)
            }
            Mode::Dir => {
                std::fs::remove_file(&f).unwrap();
                std::fs::create_dir(&f).unwrap();
                Ok(f)
            }
            Mode::Fifo => {
                std::fs::remove_file(&f).unwrap();
                mkfifo(&f);
                Ok(f)
            }
            Mode::Outside => {
                let o = input.out_dir.parent().unwrap().join("graph-77.db");
                std::fs::rename(&f, &o).unwrap();
                Ok(o)
            }
        }
    }
}

struct Fx {
    _tmp: tempfile::TempDir,
    root: PathBuf,
    manifest: Manifest,
    mode: Arc<Mutex<Mode>>,
    builds: Arc<AtomicU64>,
    status: Mutex<DepsStatus>,
}

fn config(root: &Path, deps: &str) -> Config {
    // Parsed only: `enabled = true` is refused by the program, and the host
    // does not read it.
    Config::parse(&format!(
        r#"
data_dir = "{}"
[serve]
listen = "127.0.0.1:0"
[auth]
mode = "static"
static_tokens = "/nonexistent"
[index]
disk_floor_gb = 1
[deps]
{deps}
"#,
        root.join("data").display()
    ))
    .unwrap()
}

impl Fx {
    /// The fixture repositories, nothing published yet.
    fn new() -> Fx {
        let tmp = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).unwrap();
        let root = tmp.path().to_path_buf();
        let manifest = fixtures::build(&root.join("fixtures")).unwrap();
        std::fs::create_dir_all(root.join("data")).unwrap();
        Fx {
            _tmp: tmp,
            root,
            manifest,
            mode: Arc::new(Mutex::new(Mode::Ok)),
            builds: Arc::default(),
            status: Mutex::default(),
        }
    }

    /// Publish the manifest as the next generation.
    fn publish(&self) {
        SpikeEngine::legacy_d2()
            .index(&self.manifest, &self.root.join("data/index"))
            .unwrap();
    }

    /// "Push" to `branch` of the first repository: it points at another
    /// commit of that repository than before, and a generation is published.
    fn push(&mut self, branch: &str) {
        let name = format!("refs/heads/{branch}");
        let r = &mut self.manifest.repos[0];
        let old = r.refs.iter().find(|f| f.name == name).cloned();
        let to = r
            .refs
            .iter()
            .find(|f| old.as_ref().is_none_or(|o| o.commit != f.commit))
            .cloned()
            .expect("another commit");
        r.refs.retain(|f| f.name != name);
        r.refs.push(RefEntry { name, ..to });
        r.refs.sort_by(|a, b| a.name.cmp(&b.name));
        self.publish();
    }

    fn builder(&self, format: &'static str) -> Box<Fixed> {
        Box::new(Fixed {
            mode: self.mode.clone(),
            builds: self.builds.clone(),
            format,
        })
    }

    fn host(&self, deps: &str) -> Host {
        self.host_with(deps, "test-1", u64::MAX)
    }

    fn host_with(&self, deps: &str, format: &'static str, free: u64) -> Host {
        Host::with_free_space(
            &config(&self.root, deps),
            self.builder(format),
            Box::new(move |_| Some(free)),
        )
        .unwrap()
    }

    fn host_of(&self, builder: impl GraphBuilder + 'static) -> Host {
        Host::with_free_space(
            &config(&self.root, ""),
            Box::new(builder),
            Box::new(|_| Some(u64::MAX)),
        )
        .unwrap()
    }

    fn wake(&self, h: &Host) -> Outcome {
        h.run_once(&self.status, &AtomicBool::new(false))
    }

    fn dir(&self) -> PathBuf {
        self.root.join("data/deps")
    }

    fn current(&self) -> Option<Current> {
        read_current(&self.dir()).unwrap()
    }

    fn current_bytes(&self) -> Vec<u8> {
        std::fs::read(self.dir().join(CURRENT_FILE)).unwrap()
    }

    fn builds(&self) -> u64 {
        self.builds.load(Ordering::SeqCst)
    }

    /// The names in `deps/`.
    fn files(&self) -> Vec<String> {
        let mut v: Vec<String> = std::fs::read_dir(self.dir())
            .unwrap()
            .map(|e| e.unwrap().file_name().into_string().unwrap())
            .collect();
        v.sort();
        v
    }
}

fn mode_of(p: &Path) -> u32 {
    std::fs::symlink_metadata(p).unwrap().permissions().mode() & 0o7777
}

#[test]
fn a_published_generation_gives_a_current() {
    let _log = log_sink::shared();
    let fx = Fx::new();
    let h = fx.host("");
    assert_eq!(fx.wake(&h), Outcome::NoGeneration);
    assert_eq!(fx.files(), ["lock"]);
    fx.publish();
    let Outcome::Built(c) = fx.wake(&h) else {
        panic!("not built");
    };
    assert_eq!(fx.current().as_ref(), Some(&c));
    assert_eq!(c.file, "graph-1.db");
    assert_eq!(c.len, GRAPH.len() as u64);
    assert_eq!(c.blake3, blake3::hash(GRAPH).to_hex().to_string());
    assert_eq!(c.format, "test-1");
    assert_eq!(std::fs::read(fx.dir().join(&c.file)).unwrap(), GRAPH);
    // Private, and nothing of the build is left.
    assert_eq!(fx.files(), ["CURRENT", "graph-1.db", "lock"]);
    assert_eq!(mode_of(&fx.dir()), 0o700);
    for f in fx.files() {
        assert_eq!(mode_of(&fx.dir().join(&f)), 0o600, "{f}");
    }
    let st = fx.status.lock().unwrap().clone();
    assert_eq!(
        (st.builds_ok, st.builds_failed, st.graph_bytes),
        (1, 0, c.len)
    );
    assert!(st.last_build_s.is_some());
    let now = std::time::SystemTime::now();
    let now = now.duration_since(std::time::UNIX_EPOCH).unwrap().as_secs();
    let finished = st.last_success_unix_s.unwrap();
    assert!(finished <= now && now - finished < 600, "{finished}");

    // A restart finds the graph and builds nothing, and knows its age.
    let at = std::time::UNIX_EPOCH + Duration::from_secs(1_700_000_000);
    let current = std::fs::File::open(fx.dir().join(CURRENT_FILE)).unwrap();
    current.set_modified(at).unwrap();
    let again = Fx {
        status: Mutex::default(),
        ..fx
    };
    assert_eq!(again.wake(&again.host("")), Outcome::Unchanged);
    assert_eq!(again.builds(), 1);
    let st = again.status.lock().unwrap().clone();
    assert_eq!((st.builds_ok, st.graph_bytes), (0, c.len));
    assert_eq!(st.last_success_unix_s, Some(1_700_000_000));
    assert_eq!(st.last_build_s, None);
}

#[test]
fn only_what_a_graph_depends_on_starts_a_build() {
    let _log = log_sink::shared();
    let mut fx = Fx::new();
    let h = fx.host("");
    fx.publish();
    assert!(matches!(fx.wake(&h), Outcome::Built(_)));
    let first = fx.current().unwrap();
    for _ in 0..2 {
        fx.push("feature/x");
        assert_eq!(fx.wake(&h), Outcome::Unchanged);
    }
    assert_eq!(fx.builds(), 1);
    for n in 2..=3 {
        fx.push("2.8");
        assert!(matches!(fx.wake(&h), Outcome::Built(_)));
        assert_eq!(fx.wake(&h), Outcome::Unchanged);
        assert_eq!(fx.builds(), n);
    }
    let cur = fx.current().unwrap();
    assert_ne!(cur.input, first.input);
    // The older graphs are gone.
    assert_eq!(fx.files(), ["CURRENT", "graph-3.db", "lock"]);

    // Settings: each change is one build.
    let mut n = 3;
    for deps in [
        "release_files = 7",
        "release_files = 7\nrelease_names = []",
        "release_files = 7\nrelease_names = [\"2.*\"]",
    ] {
        let h = fx.host(deps);
        assert!(matches!(fx.wake(&h), Outcome::Built(_)), "{deps}");
        assert_eq!(fx.wake(&h), Outcome::Unchanged, "{deps}");
        n += 1;
        assert_eq!(fx.builds(), n, "{deps}");
    }
    // The memory of a build changes no graph.
    let last = "release_files = 7\nrelease_names = [\"2.*\"]";
    let h = fx.host(&format!("{last}\nbuild_memory_mb = 600"));
    assert_eq!(fx.wake(&h), Outcome::Unchanged);
    // Another format is no usable graph.
    let h = fx.host_with(last, "test-2", u64::MAX);
    assert!(matches!(fx.wake(&h), Outcome::Built(_)));

    // The default branch, a moved mirror, a repository that goes.
    let def = fx.manifest.repos[0].default_branch.clone();
    fx.push(def.strip_prefix("refs/heads/").unwrap());
    assert!(matches!(fx.wake(&h), Outcome::Built(_)));
    let moved = fx.root.join("fixtures-moved");
    std::fs::rename(fx.root.join("fixtures"), &moved).unwrap();
    for r in &mut fx.manifest.repos {
        let rel = r
            .mirror_path
            .strip_prefix(fx.root.join("fixtures"))
            .unwrap();
        r.mirror_path = moved.join(rel);
    }
    fx.publish();
    assert!(matches!(fx.wake(&h), Outcome::Built(_)));
    fx.manifest.repos.pop();
    fx.publish();
    assert!(matches!(fx.wake(&h), Outcome::Built(_)));
    assert_eq!(fx.wake(&h), Outcome::Unchanged);
}

#[test]
fn a_failed_build_leaves_the_graph_as_it_is() {
    let _log = log_sink::shared();
    let mut fx = Fx::new();
    let h = fx.host("");
    fx.publish();
    assert!(matches!(fx.wake(&h), Outcome::Built(_)));
    let before = fx.current_bytes();
    fx.push("2.8");
    let mut failed = 0;
    for m in [
        Mode::Fail,
        Mode::Panic,
        Mode::Link,
        Mode::Dir,
        Mode::Fifo,
        Mode::Outside,
    ] {
        *fx.mode.lock().unwrap() = m;
        let out = fx.wake(&h);
        assert!(matches!(out, Outcome::Failed(_)), "{m:?}: {out:?}");
        failed += 1;
        assert_eq!(fx.current_bytes(), before, "{m:?}");
        assert_eq!(std::fs::read(fx.dir().join("graph-1.db")).unwrap(), GRAPH);
        assert!(!fx.dir().join("build").exists(), "{m:?}");
        assert_eq!(fx.status.lock().unwrap().builds_failed, failed);
    }
    assert_eq!(fx.status.lock().unwrap().builds_ok, 1);
    // The next build works, and what the last one put there is gone.
    *fx.mode.lock().unwrap() = Mode::Ok;
    assert!(matches!(fx.wake(&h), Outcome::Built(_)));
    assert_eq!(fx.files(), ["CURRENT", "graph-2.db", "lock"]);
}

/// A stop during a build is no failure and publishes nothing.
#[test]
fn a_build_that_is_stopped_publishes_nothing() {
    let _log = log_sink::shared();
    struct Stops(Arc<AtomicBool>);
    impl GraphBuilder for Stops {
        fn format(&self) -> &str {
            "test-1"
        }
        fn build(&self, input: &BuildInput<'_>) -> Result<PathBuf> {
            self.0.store(true, Ordering::SeqCst);
            assert!(input.stop.load(Ordering::SeqCst), "the same flag");
            let f = input.out_dir.join("out");
            std::fs::write(&f, GRAPH)?;
            Ok(f)
        }
    }
    let fx = Fx::new();
    fx.publish();
    let stop = Arc::new(AtomicBool::new(false));
    let h = fx.host_of(Stops(stop.clone()));
    assert_eq!(h.run_once(&fx.status, &stop), Outcome::Stopped);
    assert_eq!(fx.current(), None);
    let st = fx.status.lock().unwrap().clone();
    assert_eq!((st.builds_ok, st.builds_failed), (0, 0));
    assert_eq!(st.last_build_s, None);
    // With the stop already set, no builder starts.
    assert_eq!(fx.host("").run_once(&fx.status, &stop), Outcome::Stopped);
    assert_eq!(fx.builds(), 0);
    // Nor is a panic a failure then.
    stop.store(false, Ordering::SeqCst);
    let flag = stop.clone();
    let h = fx.host_of(With(move |_: &BuildInput<'_>| {
        flag.store(true, Ordering::SeqCst);
        panic!("this build panics");
    }));
    assert_eq!(h.run_once(&fx.status, &stop), Outcome::Stopped);
    assert_eq!(fx.status.lock().unwrap().builds_failed, 0);
}

/// A stop that comes just before the builder would start: it does not, and
/// nothing is made for it.
#[test]
fn a_stop_before_the_builder_starts_none() {
    let _log = log_sink::shared();
    let fx = Fx::new();
    fx.publish();
    let stop = Arc::new(AtomicBool::new(false));
    let (flag, dir) = (stop.clone(), fx.dir());
    let h = Host::with_free_space(
        &config(&fx.root, ""),
        fx.builder("test-1"),
        // The last thing that is looked at.
        Box::new(move |_| {
            assert!(!dir.join("build").exists());
            flag.store(true, Ordering::SeqCst);
            Some(u64::MAX)
        }),
    )
    .unwrap();
    assert_eq!(h.run_once(&fx.status, &stop), Outcome::Stopped);
    assert_eq!(fx.builds(), 0, "a builder was started");
    assert_eq!(fx.files(), ["lock"]);
    stop.store(false, Ordering::SeqCst);
    assert!(matches!(fx.wake(&fx.host("")), Outcome::Built(_)));
}

/// What a build leaves because of a stop is no failure of the clean-up, and
/// goes at the next start.
#[test]
fn a_stop_leaves_the_rest_to_the_next_start() {
    let _log = log_sink::alone();
    use lanternfish_daemon::log;
    let fx = Fx::new();
    fx.publish();
    let stop = Arc::new(AtomicBool::new(false));
    let flag = stop.clone();
    let h = fx.host_of(With(move |input: &BuildInput<'_>| {
        std::fs::write(input.out_dir.join("part"), "part").unwrap();
        flag.store(true, Ordering::SeqCst);
    }));
    log::hold();
    assert_eq!(h.run_once(&fx.status, &stop), Outcome::Stopped);
    let said = log::take_held().join("\n");
    assert!(!said.contains("deps_cleanup_failed"), "{said}");
    assert!(fx.dir().join("build/part").exists(), "not after a stop");
    assert_eq!(fx.wake(&fx.host_with("", "test-1", 0)), Outcome::DiskFloor);
    assert_eq!(fx.files(), ["lock"]);
}

/// Builds with a function.
struct Makes<F>(F);

impl<F: Fn(&BuildInput<'_>) -> Result<PathBuf> + Send> GraphBuilder for Makes<F> {
    fn format(&self) -> &str {
        "test-1"
    }
    fn build(&self, input: &BuildInput<'_>) -> Result<PathBuf> {
        (self.0)(input)
    }
}

/// A builder that uses SQLite, which wants a path: whenever `build/` or `deps/`
/// is swapped, nothing is written to what takes the place.
#[test]
fn sqlite_writes_only_to_the_directory_it_was_given() {
    use rusqlite::{Connection, OpenFlags};
    let _log = log_sink::shared();
    for (swapped, before) in [
        (None, true),
        (Some("build"), true),
        (Some("build"), false),
        (Some(""), true),
        (Some(""), false),
    ] {
        for link in [true, false] {
            let what = format!("{swapped:?}, before the opening: {before}, link: {link}");
            let fx = Fx::new();
            fx.publish();
            let theirs = fx.root.join("theirs");
            std::fs::create_dir_all(theirs.join("build")).unwrap();
            let (dir, aside, to) = (fx.dir(), fx.root.join("aside"), theirs.clone());
            let swap = move || {
                let Some(at) = swapped else { return };
                let (p, to) = (dir.join(at), to.join(at));
                std::fs::rename(&p, &aside).unwrap();
                match link {
                    true => symlink(&to, &p).unwrap(),
                    false => std::fs::create_dir_all(p.join("build")).unwrap(),
                }
            };
            let h = fx.host_of(Makes(move |input: &BuildInput<'_>| {
                let (_, p) = input.new_file()?;
                if before {
                    swap();
                }
                let db = Connection::open_with_flags(&p, OpenFlags::SQLITE_OPEN_READ_WRITE)?;
                db.pragma_update(None, "journal_mode", "MEMORY")?;
                db.pragma_update(None, "temp_store", "MEMORY")?;
                if !before {
                    swap();
                }
                db.execute_batch("CREATE TABLE t (x); INSERT INTO t VALUES (7);")?;
                db.close().map_err(|(_, e)| e)?;
                Ok(p)
            }));
            let out = fx.wake(&h);
            let count = |p: &Path| std::fs::read_dir(p).unwrap().count();
            assert_eq!(count(&theirs), 1, "{what}");
            assert_eq!(count(&theirs.join("build")), 0, "{what}");
            if swapped == Some("") && !link {
                assert_eq!(count(&fx.dir().join("build")), 0, "{what}");
            }
            // `build/` may be swapped once the file is open: it is still ours.
            if swapped.is_none() || (swapped == Some("build") && !before) {
                assert!(matches!(out, Outcome::Built(_)), "{what}: {out:?}");
                let graph = fx.dir().join(fx.current().unwrap().file);
                let db = Connection::open(graph).unwrap();
                let x: i64 = db.query_row("SELECT x FROM t", [], |r| r.get(0)).unwrap();
                assert_eq!(x, 7, "{what}");
            } else {
                assert!(matches!(out, Outcome::Failed(_)), "{what}: {out:?}");
            }
        }
    }
}

#[test]
fn no_build_under_the_disk_floor() {
    let _log = log_sink::shared();
    let fx = Fx::new();
    fx.publish();
    let h = fx.host_with("", "test-1", (1 << 30) - 1);
    assert_eq!(fx.wake(&h), Outcome::DiskFloor);
    assert_eq!(fx.builds(), 0);
    let st = fx.status.lock().unwrap().clone();
    assert_eq!((st.builds_disk_floor, st.builds_failed), (1, 0));
    assert_eq!(st.last_build_s, None);
    assert!(matches!(
        fx.wake(&fx.host_with("", "test-1", 1 << 30)),
        Outcome::Built(_)
    ));
    // Nothing is due: the disk is not even asked for.
    assert_eq!(fx.wake(&h), Outcome::Unchanged);
}

/// Anything but a sound `CURRENT` and graph is "no graph": it is built
/// again, and nothing outside the directory is touched.
#[test]
fn what_is_not_a_sound_graph_is_no_graph() {
    let _log = log_sink::shared();
    let fx = Fx::new();
    let h = fx.host("");
    fx.publish();
    assert!(matches!(fx.wake(&h), Outcome::Built(_)));
    let current = fx.dir().join(CURRENT_FILE);
    let elsewhere = fx.root.join("elsewhere");
    std::fs::create_dir(&elsewhere).unwrap();
    let edit = |f: &dyn Fn(&mut serde_json::Value)| {
        let mut v = serde_json::from_slice(&std::fs::read(&current).unwrap()).unwrap();
        f(&mut v);
        std::fs::write(&current, v.to_string()).unwrap();
    };
    let graph = || fx.dir().join(fx.current().unwrap().file);
    type Damage<'a> = Box<dyn Fn() + 'a>;
    let cases: Vec<(&str, Damage<'_>)> = vec![
        (
            "a cut graph",
            Box::new(|| {
                std::fs::write(graph(), &GRAPH[..5]).unwrap();
            }),
        ),
        (
            "no graph file",
            Box::new(|| std::fs::remove_file(graph()).unwrap()),
        ),
        (
            "a link in place of the graph",
            Box::new(|| {
                let g = graph();
                std::fs::rename(&g, elsewhere.join("graph")).unwrap();
                symlink(elsewhere.join("graph"), g).unwrap();
            }),
        ),
        (
            "a directory in place of the graph",
            Box::new(|| {
                let g = graph();
                std::fs::remove_file(&g).unwrap();
                std::fs::create_dir(g).unwrap();
            }),
        ),
        (
            "a cut CURRENT",
            Box::new(|| {
                let b = std::fs::read(&current).unwrap();
                std::fs::write(&current, &b[..b.len() / 2]).unwrap();
            }),
        ),
        (
            "an empty CURRENT",
            Box::new(|| std::fs::write(&current, "").unwrap()),
        ),
        (
            "no CURRENT",
            Box::new(|| std::fs::remove_file(&current).unwrap()),
        ),
        (
            "a link in place of CURRENT",
            Box::new(|| {
                std::fs::rename(&current, elsewhere.join("CURRENT")).unwrap();
                symlink(elsewhere.join("CURRENT"), &current).unwrap();
            }),
        ),
        (
            "a path in CURRENT",
            Box::new(|| {
                std::fs::write(elsewhere.join("graph-1.db"), GRAPH).unwrap();
                edit(&|v| v["file"] = "../../elsewhere/graph-1.db".into());
            }),
        ),
        (
            "another name in CURRENT",
            Box::new(|| {
                std::fs::write(fx.dir().join("other.db"), GRAPH).unwrap();
                edit(&|v| v["file"] = "other.db".into());
            }),
        ),
        (
            "another length",
            Box::new(|| edit(&|v| v["len"] = 3.into())),
        ),
        (
            "an unknown field",
            Box::new(|| edit(&|v| v["more"] = 1.into())),
        ),
        (
            "a link in place of deps/",
            Box::new(|| {
                std::fs::rename(fx.dir(), elsewhere.join("deps")).unwrap();
                symlink(elsewhere.join("deps"), fx.dir()).unwrap();
            }),
        ),
    ];
    let n = cases.len();
    for (i, (what, damage)) in cases.into_iter().enumerate() {
        assert!(fx.current().is_some(), "{what}: sound before");
        damage();
        assert_eq!(fx.current(), None, "{what}");
        let out = fx.wake(&h);
        if i + 1 == n {
            // A link to another directory is not written through.
            assert!(matches!(out, Outcome::Failed(_)), "{what}: {out:?}");
        } else {
            assert!(matches!(out, Outcome::Built(_)), "{what}: {out:?}");
        }
    }
    // What the links named is untouched.
    assert_eq!(std::fs::read(elsewhere.join("graph")).unwrap(), GRAPH);
    assert!(elsewhere.join("CURRENT").is_file());
}

/// A build holds the lock file; a second one is refused.
#[test]
fn one_build_at_a_time_per_directory() {
    let _log = log_sink::shared();
    let mut fx = Fx::new();
    let h = fx.host("");
    fx.publish();
    assert!(matches!(fx.wake(&h), Outcome::Built(_)));
    let other = std::fs::File::open(fx.dir().join("lock")).unwrap();
    other.try_lock().unwrap();
    fx.push("2.8");
    let Outcome::Failed(e) = fx.wake(&h) else {
        panic!("built under another's lock");
    };
    assert!(e.contains("another build is running"), "{e}");
    assert_eq!(fx.builds(), 1);
    drop(other);
    assert!(matches!(fx.wake(&h), Outcome::Built(_)));
}

/// Longer than any step of the loop takes; a test only waits this long
/// when it fails.
const LONG: Duration = Duration::from_secs(60);

const NO_PAUSE: Timing = Timing {
    min_pause: Duration::ZERO,
    length_factor: 0,
    backoff: |_| Duration::ZERO,
};

/// The loop on a thread, as the program runs it.
struct Loop {
    signal: Arc<Signal>,
    status: Arc<Mutex<DepsStatus>>,
    ended: mpsc::Receiver<()>,
}

impl Loop {
    fn start(host: Host, timing: Timing) -> Loop {
        let (signal, status) = (Arc::new(Signal::default()), Arc::default());
        let (tx, ended) = mpsc::channel();
        let (s, st) = (Arc::clone(&signal), Arc::clone(&status));
        std::thread::spawn(move || {
            run_loop(&host, &timing, &s, &st);
            let _ = tx.send(());
        });
        Loop {
            signal,
            status,
            ended,
        }
    }

    fn wait(&self, what: &str, f: impl Fn(&DepsStatus) -> bool) {
        common::eventually(LONG, what, || f(&self.status.lock().unwrap()).then_some(()));
    }

    fn stop(&self) {
        self.signal.stop();
        self.ended.recv_timeout(LONG).expect("the loop ends");
    }
}

#[test]
fn the_loop_wakes_at_start_and_after_a_generation() {
    let _log = log_sink::shared();
    let mut fx = Fx::new();
    // At start, over a generation that is there.
    fx.publish();
    let l = Loop::start(fx.host(""), NO_PAUSE);
    l.wait("a build at start", |s| s.builds_ok == 1);
    fx.push("feature/x");
    l.signal.published();
    fx.push("2.8");
    l.signal.published();
    l.wait("a build after a push to 2.8", |s| s.builds_ok == 2);
    l.stop();
    assert_eq!(fx.builds(), 2);
    assert_eq!(fx.current().unwrap().file, "graph-2.db");
}

/// Without a new generation the loop sleeps.
#[test]
fn the_loop_looks_once_per_generation() {
    let _log = log_sink::shared();
    /// Counts the looks: each compares or records the format.
    struct Looks(Arc<AtomicU64>);
    impl GraphBuilder for Looks {
        fn format(&self) -> &str {
            self.0.fetch_add(1, Ordering::SeqCst);
            "test-1"
        }
        fn build(&self, input: &BuildInput<'_>) -> Result<PathBuf> {
            With(|_: &BuildInput<'_>| ()).build(input)
        }
    }
    let fx = Fx::new();
    fx.publish();
    let looks = Arc::new(AtomicU64::new(0));
    let l = Loop::start(fx.host_of(Looks(looks.clone())), NO_PAUSE);
    l.wait("a build", |s| s.builds_ok == 1);
    std::thread::sleep(Duration::from_millis(200));
    l.stop();
    assert_eq!(looks.load(Ordering::SeqCst), 1);
}

/// A failed build is tried again without a new generation, and a builder
/// that panics does not end the loop.
#[test]
fn the_loop_goes_on_after_failures() {
    let _log = log_sink::shared();
    let fx = Fx::new();
    *fx.mode.lock().unwrap() = Mode::Panic;
    let l = Loop::start(fx.host(""), NO_PAUSE);
    fx.publish();
    l.signal.published();
    l.wait("failed builds", |s| s.builds_failed >= 3);
    *fx.mode.lock().unwrap() = Mode::Ok;
    l.wait("a build", |s| s.builds_ok == 1);
    l.stop();
    assert!(fx.current().is_some());
}

/// The next build starts no earlier than the pause after the last one
/// ended. (Only a lower bound is checked, so a slow machine is fine.)
#[test]
fn the_loop_pauses_between_builds() {
    let _log = log_sink::shared();
    struct Starts(mpsc::Sender<Instant>);
    impl GraphBuilder for Starts {
        fn format(&self) -> &str {
            "test-1"
        }
        fn build(&self, _: &BuildInput<'_>) -> Result<PathBuf> {
            self.0.send(Instant::now()).unwrap();
            bail!("this build fails")
        }
    }
    let fx = Fx::new();
    fx.publish();
    let (tx, starts) = mpsc::channel();
    let h = fx.host_of(Starts(tx));
    let pause = Duration::from_millis(300);
    let timing = Timing {
        backoff: |_| Duration::from_millis(300),
        ..NO_PAUSE
    };
    let l = Loop::start(h, timing);
    let first = starts.recv_timeout(LONG).unwrap();
    // New generations do not shorten it.
    l.signal.published();
    let second = starts.recv_timeout(LONG).unwrap();
    assert!(second - first >= pause, "{:?}", second - first);
    l.stop();
}

#[test]
fn a_stop_ends_the_loop_wherever_it_is() {
    let _log = log_sink::shared();
    // Waiting for a generation.
    let fx = Fx::new();
    Loop::start(fx.host(""), NO_PAUSE).stop();

    // In the pause after a build, with another one due.
    let mut fx = Fx::new();
    fx.publish();
    let hour = Timing {
        min_pause: Duration::from_secs(3600),
        ..NO_PAUSE
    };
    let l = Loop::start(fx.host(""), hour);
    l.wait("a build", |s| s.builds_ok == 1);
    fx.push("2.8");
    l.signal.published();
    l.stop();
    assert_eq!(fx.builds(), 1);

    // During a build: the builder sees the flag.
    struct Waits(mpsc::Sender<()>);
    impl GraphBuilder for Waits {
        fn format(&self) -> &str {
            "test-1"
        }
        fn build(&self, input: &BuildInput<'_>) -> Result<PathBuf> {
            self.0.send(()).unwrap();
            while !input.stop.load(Ordering::SeqCst) {
                std::thread::yield_now();
            }
            bail!("stopped")
        }
    }
    let fx = Fx::new();
    fx.publish();
    let (tx, started) = mpsc::channel();
    let h = fx.host_of(Waits(tx));
    let l = Loop::start(h, NO_PAUSE);
    started.recv_timeout(LONG).unwrap();
    l.stop();
    assert_eq!(l.status.lock().unwrap().builds_failed, 0);
}

fn mkfifo(p: &Path) {
    use std::os::unix::ffi::OsStrExt;
    let c = std::ffi::CString::new(p.as_os_str().as_bytes()).unwrap();
    // SAFETY: `c` is a valid path that outlives the call.
    #[allow(unsafe_code)]
    let r = unsafe { libc::mkfifo(c.as_ptr(), 0o600) };
    assert_eq!(r, 0);
}

impl Fx {
    /// Mark `deps/` as the program's, as a build does first.
    fn mark(&self) {
        std::fs::write(self.dir().join("lock"), LOCK_MARK).unwrap();
    }

    /// What killed builds and a failed publish can leave behind.
    fn leave(&self) {
        let build = self.dir().join("build/more");
        std::fs::create_dir_all(&build).unwrap();
        for f in [
            "build/out",
            "build/more/x",
            "graph-9.db",
            "graph-18446744073709551615.db",
            "CURRENT.tmp",
        ] {
            std::fs::write(self.dir().join(f), "left").unwrap();
        }
        self.mark();
    }

    /// A host with room on the disk only while nothing is left behind.
    fn host_short_of_room(&self) -> Host {
        let dir = self.dir();
        Host::with_free_space(
            &config(&self.root, ""),
            self.builder("test-1"),
            Box::new(move |_| {
                let left = ["build", "graph-9.db", "CURRENT.tmp"];
                Some(if left.iter().any(|f| dir.join(f).exists()) {
                    0
                } else {
                    u64::MAX
                })
            }),
        )
        .unwrap()
    }
}

/// What a killed build left goes at every wake-up, before the disk floor is
/// checked, so that it cannot hold the disk under the floor for ever.
#[test]
fn what_a_killed_build_left_goes_first() {
    let _log = log_sink::shared();
    let mut fx = Fx::new();
    let h = fx.host_short_of_room();
    // No generation yet.
    fx.leave();
    assert_eq!(fx.wake(&h), Outcome::NoGeneration);
    assert_eq!(fx.files(), ["lock"]);
    // A build is due.
    fx.publish();
    fx.leave();
    assert!(matches!(fx.wake(&h), Outcome::Built(_)));
    assert_eq!(fx.files(), ["CURRENT", "graph-1.db", "lock"]);
    // None is due.
    fx.leave();
    assert_eq!(fx.wake(&h), Outcome::Unchanged);
    assert_eq!(fx.files(), ["CURRENT", "graph-1.db", "lock"]);
    // One is due, and there is no room even so.
    fx.push("2.8");
    fx.leave();
    assert_eq!(fx.wake(&fx.host_with("", "test-1", 0)), Outcome::DiskFloor);
    assert_eq!(fx.files(), ["CURRENT", "graph-1.db", "lock"]);
    assert!(fx.current().is_some());
}

/// What stands in the place of `CURRENT` and is no regular file is removed,
/// not followed, and no retry leaves one more graph.
#[test]
fn what_is_in_the_place_of_current_goes() {
    let _log = log_sink::shared();
    let fx = Fx::new();
    let h = fx.host("");
    fx.publish();
    let current = fx.dir().join(CURRENT_FILE);
    let elsewhere = fx.root.join("elsewhere");
    std::fs::create_dir(&elsewhere).unwrap();
    std::fs::write(elsewhere.join("x"), "x").unwrap();
    let put: [(&str, &dyn Fn()); 3] = [
        ("a directory", &|| {
            std::fs::create_dir(&current).unwrap();
            std::fs::write(current.join("x"), "x").unwrap();
        }),
        ("a link to a directory", &|| {
            symlink(&elsewhere, &current).unwrap()
        }),
        ("a fifo", &|| mkfifo(&current)),
    ];
    for (what, put) in put {
        std::fs::create_dir_all(fx.dir()).unwrap();
        fx.mark();
        let _ = std::fs::remove_file(&current);
        put();
        assert_eq!(fx.current(), None, "{what}");
        let out = fx.wake(&h);
        assert!(matches!(out, Outcome::Built(_)), "{what}: {out:?}");
        assert_eq!(fx.files().len(), 3, "{what}: {:?}", fx.files());
        assert!(fx.current().is_some(), "{what}");
    }
    assert!(elsewhere.join("x").exists());

    // It comes back during every build: `CURRENT` cannot be replaced.
    struct Blocks(PathBuf);
    impl GraphBuilder for Blocks {
        fn format(&self) -> &str {
            "test-2"
        }
        fn build(&self, input: &BuildInput<'_>) -> Result<PathBuf> {
            let _ = std::fs::remove_file(&self.0);
            std::fs::create_dir(&self.0)?;
            let f = input.out_dir.join("out");
            std::fs::write(&f, GRAPH)?;
            Ok(f)
        }
    }
    let blocked = fx.host_of(Blocks(current.clone()));
    for _ in 0..3 {
        assert!(matches!(fx.wake(&blocked), Outcome::Failed(_)));
        let graphs = fx
            .files()
            .iter()
            .filter(|f| f.starts_with("graph-"))
            .count();
        assert!(graphs <= 1, "{:?}", fx.files());
    }
    assert!(matches!(fx.wake(&h), Outcome::Built(_)));
}

/// The highest number there is does not stop the builds, as a file left
/// over and as the graph in use.
#[test]
fn no_graph_number_blocks_the_builds() {
    let _log = log_sink::shared();
    let mut fx = Fx::new();
    let h = fx.host("");
    fx.publish();
    let last = "graph-18446744073709551615.db";
    std::fs::create_dir(fx.dir()).unwrap();
    fx.mark();
    std::fs::write(fx.dir().join(last), GRAPH).unwrap();
    assert!(matches!(fx.wake(&h), Outcome::Built(_)));
    let old = fx.current().unwrap().file;
    std::fs::rename(fx.dir().join(&old), fx.dir().join(last)).unwrap();
    let text = String::from_utf8(fx.current_bytes()).unwrap();
    std::fs::write(fx.dir().join(CURRENT_FILE), text.replace(&old, last)).unwrap();
    assert_eq!(fx.wake(&h), Outcome::Unchanged);
    fx.push("2.8");
    assert!(matches!(fx.wake(&h), Outcome::Built(_)));
    assert_eq!(fx.files().len(), 3, "{:?}", fx.files());
    assert!(fx.current().is_some());
}

/// A graph of the right length with other content is found once, at the
/// first wake-up of a process, and built again when there is room.
#[test]
fn a_damaged_graph_is_found_at_start() {
    let _log = log_sink::shared();
    let fx = Fx::new();
    let h = fx.host("");
    fx.publish();
    assert!(matches!(fx.wake(&h), Outcome::Built(_)));
    let graph = || fx.dir().join(fx.current().unwrap().file);
    std::fs::write(graph(), vec![b'x'; GRAPH.len()]).unwrap();
    // Not read again in the same process.
    assert_eq!(fx.wake(&h), Outcome::Unchanged);
    // The next one finds it, as it finds another hash in `CURRENT`.
    std::fs::write(graph(), GRAPH).unwrap();
    let text = String::from_utf8(fx.current_bytes()).unwrap();
    let text = text.replace(&fx.current().unwrap().blake3, "xyz");
    std::fs::write(fx.dir().join(CURRENT_FILE), text).unwrap();
    assert!(matches!(fx.wake(&fx.host("")), Outcome::Built(_)));
    std::fs::write(graph(), vec![b'x'; GRAPH.len()]).unwrap();
    // It is gone for good without room too.
    let full = fx.host_with("", "test-1", 0);
    assert_eq!(fx.wake(&full), Outcome::DiskFloor);
    assert_eq!(fx.wake(&full), Outcome::DiskFloor);
    assert_eq!(fx.current(), None);
    assert_eq!(fx.status.lock().unwrap().graph_bytes, 0);
    assert!(matches!(fx.wake(&fx.host("")), Outcome::Built(_)));
    assert_eq!(std::fs::read(graph()).unwrap(), GRAPH);
    // A stop while it is read says nothing about the graph.
    let before = fx.current_bytes();
    let out = fx.host("").run_once(&fx.status, &AtomicBool::new(true));
    assert_eq!(out, Outcome::Stopped);
    assert_eq!(fx.current_bytes(), before);
}

/// Runs a step of the test, then writes [`GRAPH`].
struct With<F>(F);

impl<F: Fn(&BuildInput<'_>) + Send> GraphBuilder for With<F> {
    fn format(&self) -> &str {
        "test-1"
    }
    fn build(&self, input: &BuildInput<'_>) -> Result<PathBuf> {
        (self.0)(input);
        let f = input.out_dir.join("out");
        std::fs::write(&f, GRAPH)?;
        Ok(f)
    }
}

/// What a builder started may outlive the daemon. While it holds a copy of
/// the lock, its files stay in sight and every wake-up reports it; then
/// they go.
#[test]
fn nothing_is_removed_beneath_a_builder_that_still_writes() {
    let _log = log_sink::shared();
    let fx = Fx::new();
    fx.publish();
    let (tx, copies) = mpsc::channel();
    let builder = With(move |i: &BuildInput<'_>| tx.send(i.lock.try_clone().unwrap()).unwrap());
    let h = fx.host_of(builder);
    assert!(matches!(fx.wake(&h), Outcome::Built(_)));
    drop(h);
    // The daemon is gone, what the builder started is not.
    let copy = copies.recv().unwrap();
    let left = fx.dir().join("build/out");
    std::fs::create_dir(fx.dir().join("build")).unwrap();
    std::fs::write(&left, "left").unwrap();
    let h = fx.host("");
    for _ in 0..2 {
        let Outcome::Failed(e) = fx.wake(&h) else {
            panic!("not reported");
        };
        assert!(e.contains("another build is running"), "{e}");
        assert!(left.exists());
    }
    drop(copy);
    assert_eq!(fx.wake(&h), Outcome::Unchanged);
    assert!(!fx.dir().join("build").exists());
}

/// A generation published during a build is not what the graph was built
/// from: the next wake-up builds again.
#[test]
fn the_input_is_the_one_the_builder_was_given() {
    let _log = log_sink::shared();
    let mut fx = Fx::new();
    fx.publish();
    let index = fx.root.join("data/index");
    fx.push("2.8");
    let newer = Mutex::new(Some(fx.manifest.clone()));
    fx.push("2.8");
    let h = fx.host_of(With(move |_: &BuildInput<'_>| {
        if let Some(m) = newer.lock().unwrap().take() {
            SpikeEngine::legacy_d2().index(&m, &index).unwrap();
        }
    }));
    assert!(matches!(fx.wake(&h), Outcome::Built(_)));
    assert!(matches!(fx.wake(&h), Outcome::Built(_)));
    assert_eq!(fx.wake(&h), Outcome::Unchanged);
}

#[test]
fn free_space_nobody_can_measure_is_too_little() {
    let _log = log_sink::shared();
    let fx = Fx::new();
    fx.publish();
    let h = Host::with_free_space(
        &config(&fx.root, ""),
        fx.builder("test-1"),
        Box::new(|_| None),
    )
    .unwrap();
    assert_eq!(fx.wake(&h), Outcome::DiskFloor);
    assert_eq!(fx.builds(), 0);
}

/// An index another version wrote is no failure of a build: the index role
/// publishes a new one, and the graph stays until then.
#[test]
fn an_index_of_another_format_is_no_generation() {
    let _log = log_sink::shared();
    let fx = Fx::new();
    let h = fx.host("");
    fx.publish();
    assert!(matches!(fx.wake(&h), Outcome::Built(_)));
    let before = fx.current_bytes();
    for reason in [
        RebuildReason::SnapshotFormat,
        RebuildReason::Decoding(Artifact::Current),
        RebuildReason::Decoding(Artifact::ManifestCopy),
    ] {
        fx.publish();
        tamper::future_release(&fx.root.join("data/index"), reason).unwrap();
        assert_eq!(fx.wake(&h), Outcome::NoGeneration, "{reason:?}");
        assert_eq!(fx.current_bytes(), before);
        std::fs::remove_dir_all(fx.root.join("data/index")).unwrap();
    }
    // One that is damaged is a failure, the manifest copy as well.
    fx.publish();
    let manifests = fx.root.join("data/index/manifests");
    for f in std::fs::read_dir(&manifests).unwrap() {
        std::fs::write(f.unwrap().path(), "x").unwrap();
    }
    let out = fx.wake(&h);
    assert!(matches!(out, Outcome::Failed(_)), "{out:?}");
    std::fs::write(fx.root.join("data/index/CURRENT"), "x").unwrap();
    let out = fx.wake(&h);
    assert!(matches!(out, Outcome::Failed(_)), "{out:?}");
}

/// `deps/` is made private when it is not, and a link in the place of its
/// lock is neither followed nor written through.
#[test]
fn the_directory_is_private_and_the_lock_no_link() {
    let _log = log_sink::shared();
    let fx = Fx::new();
    let h = fx.host("");
    fx.publish();
    std::fs::create_dir(fx.dir()).unwrap();
    std::fs::set_permissions(fx.dir(), std::fs::Permissions::from_mode(0o755)).unwrap();
    let lock = fx.dir().join("lock");
    let elsewhere = fx.root.join("elsewhere");
    symlink(&elsewhere, &lock).unwrap();
    let out = fx.wake(&h);
    assert!(matches!(out, Outcome::Failed(_)), "{out:?}");
    assert!(!elsewhere.exists());
    // Without the program's mark it is not the program's to change.
    assert_eq!(mode_of(&fx.dir()), 0o755);
    std::fs::remove_file(&lock).unwrap();
    // A link in the place of the output directory goes, not what it names.
    std::fs::create_dir(&elsewhere).unwrap();
    std::fs::write(elsewhere.join("x"), "x").unwrap();
    symlink(&elsewhere, fx.dir().join("build")).unwrap();
    fx.mark();
    assert!(matches!(fx.wake(&h), Outcome::Built(_)));
    assert_eq!(mode_of(&fx.dir()), 0o700);
    assert!(elsewhere.join("x").exists());
}

/// The pause grows with failures in a row only: a success starts the count
/// again.
#[test]
fn a_success_ends_a_row_of_failures() {
    let _log = log_sink::shared();
    static ROW: Mutex<Vec<u32>> = Mutex::new(Vec::new());
    let mut fx = Fx::new();
    *fx.mode.lock().unwrap() = Mode::Fail;
    fx.publish();
    let timing = Timing {
        backoff: |n| {
            ROW.lock().unwrap().push(n);
            Duration::ZERO
        },
        ..NO_PAUSE
    };
    let l = Loop::start(fx.host(""), timing);
    l.wait("failures", |s| s.builds_failed >= 2);
    *fx.mode.lock().unwrap() = Mode::Ok;
    l.wait("a build", |s| s.builds_ok == 1);
    *fx.mode.lock().unwrap() = Mode::Fail;
    let before = l.status.lock().unwrap().builds_failed;
    fx.push("2.8");
    l.signal.published();
    l.wait("more failures", |s| s.builds_failed >= before + 2);
    l.stop();
    let row = ROW.lock().unwrap();
    let second = before as usize;
    assert_eq!(row[..2], [1, 2], "{row:?}");
    assert_eq!(row[second], 1, "{row:?}");
}

/// With the setting off `deps/` goes as a whole, but not beneath a builder
/// that still writes; a link in its place stays.
#[test]
fn with_the_setting_off_the_directory_goes() {
    let _log = log_sink::shared();
    static TRIES: AtomicU64 = AtomicU64::new(0);
    let timing = Timing {
        backoff: |n| {
            TRIES.fetch_max(n.into(), Ordering::SeqCst);
            Duration::from_millis(1)
        },
        ..NO_PAUSE
    };
    let fx = Fx::new();
    fx.publish();
    assert!(matches!(fx.wake(&fx.host("")), Outcome::Built(_)));
    fx.leave();
    let held = std::fs::File::open(fx.dir().join("lock")).unwrap();
    held.try_lock().unwrap();
    let start = || {
        let (signal, dir) = (Arc::new(Signal::default()), fx.dir());
        let s = signal.clone();
        let t = std::thread::spawn(move || remove_unused(&dir, &timing, &s));
        (signal, t)
    };
    let tried = |n| {
        common::eventually(LONG, "tries", || {
            (TRIES.load(Ordering::SeqCst) >= n).then_some(())
        });
    };
    let (signal, t) = start();
    tried(2);
    signal.stop();
    t.join().unwrap();
    assert!(fx.dir().join("build/out").exists() && fx.current().is_some());
    TRIES.store(0, Ordering::SeqCst);
    let (_signal, t) = start();
    tried(1);
    drop(held);
    t.join().unwrap();
    assert!(!fx.dir().exists());

    // A link in its place is nothing the program made: neither it nor what
    // it names is locked or changed.
    let elsewhere = fx.root.join("elsewhere");
    std::fs::create_dir(&elsewhere).unwrap();
    symlink(&elsewhere, fx.dir()).unwrap();
    fx.leave();
    let n = fx.files().len();
    let held = std::fs::File::open(elsewhere.join("lock")).unwrap();
    held.try_lock().unwrap();
    remove_unused_once(&fx.dir());
    assert_eq!(fx.files().len(), n);
}

/// Ends when `deps/` is empty of what the program makes, whatever stays.
fn remove_unused_once(dir: &Path) {
    let (tx, done) = mpsc::channel();
    let dir = dir.to_path_buf();
    let timing = Timing {
        backoff: |_| Duration::from_millis(100),
        ..NO_PAUSE
    };
    std::thread::spawn(move || {
        remove_unused(&dir, &timing, &Signal::default());
        let _ = tx.send(());
    });
    done.recv_timeout(Duration::from_secs(10))
        .expect("the removal ends");
}

/// One entry that cannot be removed keeps no other: the rest goes, then it
/// is reported.
#[test]
fn what_cannot_be_removed_keeps_nothing_else() {
    let _log = log_sink::shared();
    if !common::may_mount("what_cannot_be_removed_keeps_nothing_else") {
        return;
    }
    let fx = Fx::new();
    fx.publish();
    let elsewhere = fx.root.join("elsewhere");
    std::fs::create_dir(&elsewhere).unwrap();
    std::fs::write(elsewhere.join("x"), "x").unwrap();
    // On any order of the directory's entries: each of them in turn.
    for stuck in ["CURRENT", "build", "graph-9.db", "CURRENT.tmp"] {
        std::fs::create_dir_all(fx.dir()).unwrap();
        fx.leave();
        let p = fx.dir().join(stuck);
        let _ = std::fs::remove_dir_all(&p);
        let _ = std::fs::remove_file(&p);
        std::fs::create_dir(&p).unwrap();
        common::bind(&elsewhere, &p);
        let Outcome::Failed(e) = fx.wake(&fx.host("")) else {
            panic!("{stuck}: not reported");
        };
        assert!(e.contains(stuck) && e.contains("unmount"), "{e}");
        assert_eq!(fx.files(), [stuck, "lock"], "{e}");
        assert!(elsewhere.join("x").exists(), "{stuck}");
        let st = std::process::Command::new("umount").arg(&p).status();
        assert!(st.unwrap().success());
        std::fs::remove_dir(&p).unwrap();
    }
    // Deeper down too. `check-config` does not count what is below a mount.
    fx.leave();
    std::fs::write(elsewhere.join("x"), vec![1; 1 << 20]).unwrap();
    std::fs::write(fx.dir().join("build/out"), vec![1; 2 << 20]).unwrap();
    common::bind(&elsewhere, &fx.dir().join("build/more"));
    let bytes = bytes_run_removes(&config(&fx.root, "")).unwrap();
    assert!((2 << 20..3 << 20).contains(&bytes), "{bytes}");
    assert!(matches!(fx.wake(&fx.host("")), Outcome::Failed(_)));
    assert!(!fx.dir().join("build/out").exists());
    assert!(elsewhere.join("x").exists());
    // And deeper than there are folders open at a time: only the way there
    // stays.
    let more = fx.dir().join("build/more");
    let st = std::process::Command::new("umount").arg(&more).status();
    assert!(st.unwrap().success());
    std::fs::remove_dir_all(&more).unwrap();
    let deep = (0..20).fold(fx.dir().join("build"), |p, _| p.join("d"));
    std::fs::create_dir_all(&deep).unwrap();
    for p in deep.ancestors().take(20) {
        std::fs::write(p.join("a"), "left").unwrap();
        std::fs::create_dir_all(p.join("x/y")).unwrap();
    }
    common::bind(&elsewhere, &deep);
    let Outcome::Failed(e) = fx.wake(&fx.host("")) else {
        panic!("not reported");
    };
    assert!(e.contains("d/d/d is a mount point"), "{e}");
    for p in deep.ancestors().skip(1).take(19) {
        assert_eq!(std::fs::read_dir(p).unwrap().count(), 1, "{p:?}");
    }
    assert!(elsewhere.join("x").exists());
}

/// With `deps/` a mount of its own, what the program made there goes and
/// the mount stays.
#[test]
fn a_mount_in_the_place_of_the_directory_is_emptied() {
    let _log = log_sink::alone();
    if !common::may_mount("a_mount_in_the_place_of_the_directory_is_emptied") {
        return;
    }
    let fx = Fx::new();
    let volume = fx.root.join("volume");
    std::fs::create_dir_all(volume.join("lost+found")).unwrap();
    std::fs::create_dir(fx.dir()).unwrap();
    common::bind(&volume, &fx.dir());
    fx.publish();
    // It is taken when it is empty, as any other directory: `lost+found` is
    // made with the file system. (Here this user is root.)
    let lost = fx.dir().join("lost+found");
    std::fs::write(lost.join("#12"), "theirs").unwrap();
    let Outcome::Failed(e) = fx.wake(&fx.host("")) else {
        panic!("taken over");
    };
    assert!(e.contains("lost+found"), "{e}");
    assert_eq!(fx.files(), ["lost+found"]);
    std::fs::remove_file(lost.join("#12")).unwrap();
    lanternfish_daemon::log::hold();
    for out in ["built", "unchanged"] {
        let o = fx.wake(&fx.host(""));
        assert_eq!(matches!(o, Outcome::Built(_)), out == "built", "{o:?}");
        assert_eq!(fx.files(), ["CURRENT", "graph-1.db", "lock", "lost+found"]);
    }
    let said = lanternfish_daemon::log::take_held().join("\n");
    assert!(!said.contains("lost+found"), "{said}");
    remove_unused_once(&fx.dir());
    assert_eq!(fx.files(), ["lost+found"]);
    // As a kill left it, and beside something else.
    std::fs::write(fx.dir().join("lanternfish-mark.tmp"), "").unwrap();
    assert!(matches!(fx.wake(&fx.host("")), Outcome::Built(_)));
    remove_unused_once(&fx.dir());
    std::fs::write(fx.dir().join("notes.txt"), "theirs").unwrap();
    assert!(matches!(fx.wake(&fx.host("")), Outcome::Failed(_)));
    std::fs::remove_file(fx.dir().join("notes.txt")).unwrap();
    std::fs::remove_dir(&lost).unwrap();
    std::fs::create_dir(fx.dir().join("lost+found")).unwrap();
    fx.leave();
    remove_unused_once(&fx.dir());
    assert_eq!(fx.files(), ["lost+found"]);
    std::fs::remove_dir(fx.dir().join("lost+found")).unwrap();
    fx.leave();
    remove_unused_once(&fx.dir());
    assert!(fx.files().is_empty());
}

/// Only what the program makes goes, by name: with a wrong `data_dir`,
/// `deps/` may be somebody's.
#[test]
fn what_the_program_does_not_make_stays() {
    let _log = log_sink::shared();
    let fx = Fx::new();
    let theirs = || {
        std::fs::create_dir_all(fx.dir().join("vendor/x")).unwrap();
        for f in ["notes.txt", "graph-01.db", "vendor/x/y"] {
            std::fs::write(fx.dir().join(f), "theirs").unwrap();
        }
    };
    let names = ["graph-01.db", "notes.txt", "vendor"];
    // Nothing of ours: nothing is made or changed there.
    theirs();
    std::fs::set_permissions(fx.dir(), std::fs::Permissions::from_mode(0o555)).unwrap();
    remove_unused_once(&fx.dir());
    assert_eq!(fx.files(), names);
    assert_eq!(mode_of(&fx.dir()), 0o555);
    std::fs::set_permissions(fx.dir(), std::fs::Permissions::from_mode(0o755)).unwrap();
    // Nor with the setting on, at no try: no build, and it is said.
    fx.publish();
    let h = fx.host("");
    for _ in 0..2 {
        let Outcome::Failed(e) = fx.wake(&h) else {
            panic!("taken over");
        };
        let dir = fx.dir().display().to_string();
        assert!(e.contains(&dir) && e.contains("correct data_dir"), "{e}");
        assert_eq!(fx.files(), names);
        assert_eq!(mode_of(&fx.dir()), 0o755);
    }
    assert_eq!(fx.builds(), 0);
    // Beside ours, with the setting on and off.
    fx.leave();
    assert!(matches!(fx.wake(&fx.host("")), Outcome::Built(_)));
    assert_eq!(fx.files().len(), 3 + names.len(), "{:?}", fx.files());
    fx.leave();
    remove_unused_once(&fx.dir());
    assert_eq!(fx.files(), names);
    assert!(fx.dir().join("vendor/x/y").exists());
}

/// Modes that forbid this user to read or write do not keep what is left.
#[test]
fn a_directory_without_write_permission_goes() {
    let _log = log_sink::shared();
    let fx = Fx::new();
    std::fs::create_dir(fx.dir()).unwrap();
    fx.leave();
    for (d, mode) in [("build/more", 0), ("build", 0o500), ("", 0o500)] {
        let mode = std::fs::Permissions::from_mode(mode);
        std::fs::set_permissions(fx.dir().join(d), mode).unwrap();
    }
    remove_unused_once(&fx.dir());
    assert!(!fx.dir().exists());
}

/// A build ends the last step of a removal too: no mark stays behind beside
/// the directory.
#[test]
fn a_build_ends_an_interrupted_removal() {
    let _log = log_sink::shared();
    let fx = Fx::new();
    fx.publish();
    let gone = fx.root.join("data/deps.removed");
    for left in [true, false] {
        if left {
            std::fs::create_dir(fx.dir()).unwrap();
        } else {
            std::fs::remove_dir_all(fx.dir()).unwrap();
        }
        std::fs::write(&gone, LOCK_MARK).unwrap();
        assert!(matches!(fx.wake(&fx.host("")), Outcome::Built(_)));
        assert!(!gone.exists());
    }
}

/// A manifest copy that goes while it is read, under a newer generation, is
/// no failure: the newer one is read.
#[test]
fn a_generation_that_ends_while_it_is_read_is_read_again() {
    let _log = log_sink::shared();
    let fx = Fx::new();
    fx.publish();
    let manifests = fx.root.join("data/index/manifests");
    let copy = std::fs::read_dir(&manifests).unwrap().next().unwrap();
    let copy = copy.unwrap().path();
    // A FIFO holds the reader until the newer generation is there.
    std::fs::remove_file(&copy).unwrap();
    mkfifo(&copy);
    std::thread::scope(|s| {
        let woken = s.spawn(|| fx.wake(&fx.host("")));
        let mut held = std::fs::OpenOptions::new().write(true).open(&copy).unwrap();
        fx.publish();
        std::io::Write::write_all(&mut held, b"gone").unwrap();
        drop(held);
        let out = woken.join().unwrap();
        assert!(matches!(out, Outcome::Built(_)), "{out:?}");
    });
}

/// The disk floor forbids a build only while there is no room: the loop
/// looks again without a new generation.
#[test]
fn the_loop_goes_on_after_the_disk_floor() {
    let _log = log_sink::shared();
    let fx = Fx::new();
    fx.publish();
    let free = Arc::new(AtomicU64::new(0));
    let room = free.clone();
    let h = Host::with_free_space(
        &config(&fx.root, ""),
        fx.builder("test-1"),
        Box::new(move |_| Some(room.load(Ordering::SeqCst))),
    );
    let l = Loop::start(h.unwrap(), NO_PAUSE);
    l.wait("no room", |s| s.builds_disk_floor >= 1);
    free.store(u64::MAX, Ordering::SeqCst);
    l.wait("a build", |s| s.builds_ok == 1);
    l.stop();
}

/// The limits a builder gets, and the defaults of the settings.
#[test]
fn the_builder_gets_the_limits_of_the_config() {
    let _log = log_sink::shared();
    let fx = Fx::new();
    fx.publish();
    let (tx, limits) = mpsc::channel();
    let tx = Mutex::new(tx);
    let h = |deps: &str| {
        let tx = tx.lock().unwrap().clone();
        let see = With(move |i: &BuildInput<'_>| tx.send(i.limits.clone()).unwrap());
        let free = Box::new(|_: &Path| Some(u64::MAX));
        Host::with_free_space(&config(&fx.root, deps), Box::new(see), free).unwrap()
    };
    for (deps, memory, files) in [
        ("", 1 << 30, 1000),
        ("build_memory_mb = 600\nrelease_files = 7", 600 << 20, 7),
    ] {
        assert!(matches!(fx.wake(&h(deps)), Outcome::Built(_)), "{deps}");
        let l = limits.try_recv().unwrap();
        assert_eq!((l.memory_bytes, l.release_files), (memory, files), "{deps}");
    }
}

/// The events an operator sees, with their numbers.
#[test]
fn the_log_says_what_happened() {
    let _log = log_sink::alone();
    use lanternfish_daemon::log;
    let mut fx = Fx::new();
    fx.push("2.8");
    fx.push("2.9");
    fx.push("2.10");
    let count = |f: &dyn Fn(&str, &str) -> bool| -> u64 {
        let refs = |r: &lanternfish_core::RepoEntry| {
            let n = r.refs.iter().filter(|x| f(&x.name, &r.default_branch));
            n.count() as u64
        };
        fx.manifest.repos.iter().map(refs).sum()
    };
    let default = count(&|name, default| name == default);
    let release = count(&|name, default| {
        use lanternfish_server::release_refs::{NameRule, RefClass, classify};
        classify(name, default, &NameRule::BuiltIn) == Some(RefClass::Release)
    });
    assert!(release >= 2 && release != default, "{release} {default}");
    let logged = |h: &Host| -> Vec<serde_json::Value> {
        log::hold();
        fx.wake(h);
        let lines = log::take_held();
        lines
            .iter()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect()
    };
    let names = |l: &[serde_json::Value]| -> Vec<String> {
        l.iter()
            .map(|e| e["event"].as_str().unwrap().into())
            .collect()
    };
    let full = fx.host_with("", "test-1", 0);
    assert_eq!(names(&logged(&full)), ["deps_disk_floor"]);
    let l = logged(&fx.host(""));
    assert_eq!(names(&l), ["deps_build_started", "deps_built"]);
    assert_eq!(l[0]["repos"], fx.manifest.repos.len() as u64);
    assert_eq!(l[0]["default_branches"], default);
    assert_eq!(l[0]["release_branches"], release);
    assert_eq!(l[1]["bytes"], GRAPH.len() as u64);

    let graph = fx.dir().join(fx.current().unwrap().file);
    std::fs::write(graph, vec![b'x'; GRAPH.len()]).unwrap();
    std::fs::write(fx.dir().join("notes.txt"), "theirs").unwrap();
    *fx.mode.lock().unwrap() = Mode::Fail;
    let h = fx.host("");
    let l = logged(&h);
    let failed = ["deps_build_started", "deps_build_failed"];
    assert_eq!(
        names(&l)[..2],
        ["deps_cleanup_failed", "deps_graph_damaged"]
    );
    assert!(l[0]["error"].as_str().unwrap().contains("notes.txt"));
    assert_eq!(names(&l)[2..], failed);
    // Named once in a process.
    assert_eq!(names(&logged(&h)), failed);

    // Several names, and how many when there are more than five.
    for n in 1..=6 {
        std::fs::write(fx.dir().join(format!("other-{n}")), "theirs").unwrap();
    }
    let l = logged(&fx.host(""));
    let said = l[0]["error"].as_str().unwrap();
    assert!(said.contains(" 7 entries "), "{said}");
    let named = said.matches("other-").count() + said.matches("notes.txt").count();
    assert_eq!(named, 5, "{said}");

    // At the end of a build nothing goes when `CURRENT` cannot be read.
    let current = fx.dir().join(CURRENT_FILE);
    let h = fx.host_of(With(move |_: &BuildInput<'_>| {
        std::fs::write(&current, "").unwrap();
        std::fs::set_permissions(&current, std::fs::Permissions::from_mode(0o000)).unwrap();
        panic!("this build panics");
    }));
    let l = logged(&h);
    let at_end = [failed[0], "deps_cleanup_failed", failed[1]];
    assert_eq!(names(&l)[1..], at_end);
    assert!(l[2]["error"].as_str().unwrap().contains("CURRENT"), "{l:?}");
}

/// The free space is that of `data_dir`, where the graph goes.
#[test]
fn the_free_space_is_measured_on_the_data_dir() {
    let _log = log_sink::shared();
    let fx = Fx::new();
    fx.publish();
    let data = fx.root.join("data");
    let h = Host::with_free_space(
        &config(&fx.root, ""),
        fx.builder("test-1"),
        Box::new(move |p| (p == data).then_some(u64::MAX)),
    );
    assert!(matches!(fx.wake(&h.unwrap()), Outcome::Built(_)));
}

/// `check-config` counts nothing that stays, or that is on another file
/// system than the index, where it frees nothing the index role can use.
#[test]
fn what_stays_is_not_counted_as_free() {
    let _log = log_sink::shared();
    if !common::may_mount("what_stays_is_not_counted_as_free") {
        return;
    }
    let fx = Fx::new();
    std::fs::create_dir_all(fx.root.join("data/index")).unwrap();
    std::fs::create_dir_all(fx.dir()).unwrap();
    fx.mark();
    let elsewhere = fx.root.join("elsewhere");
    let graph = fx.dir().join("graph-9.db");
    for f in [&elsewhere, &graph, &fx.dir().join("CURRENT.tmp")] {
        std::fs::write(f, vec![1; 1 << 20]).unwrap();
    }
    let bytes = || bytes_run_removes(&config(&fx.root, "")).unwrap() >> 20;
    assert_eq!(bytes(), 2);
    // A file mounted over a graph.
    common::bind(&elsewhere, &graph);
    assert_eq!(bytes(), 1);
    // All of `deps/` on a volume of its own.
    let mut mount = std::process::Command::new("mount");
    mount.args(["-t", "tmpfs", "none"]).arg(fx.dir());
    assert!(mount.status().unwrap().success());
    fx.leave();
    std::fs::write(&graph, vec![1; 1 << 20]).unwrap();
    assert_eq!(bytes(), 0);
}
