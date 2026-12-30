//! The daemon half of precise navigation data: `[scip]`, the passes over the
//! index store, and the updates that publish what they came to
//! (`lanternfish_daemon::scip`), in process over `file://` fixture remotes.
//!
//! The clock is an argument of the worker's two steps, so but for the test of
//! the real loop nothing here waits for time to pass, and nothing measures it.

mod common;
mod log_sink;

use std::cell::Cell;
use std::collections::BTreeMap;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::time::{Duration, Instant};

use common::Remote;
use lanternfish_core::BlobKey;
use lanternfish_daemon::config::Config;
use lanternfish_daemon::identity::{self, NoResolver};
use lanternfish_daemon::indexer::{Indexer, IndexerConfig, RunKind, RunOutcome, Wake};
use lanternfish_daemon::ops::{self, OpsSource};
use lanternfish_daemon::run::index_loop_detached;
use lanternfish_daemon::scip::{
    Hand, PASS_EVERY, PUBLISH_EVERY, REPAIR_FIRST, ScipStatus, Settings, Worker,
};
use lanternfish_daemon::sync::{HostSync, inventory, plain_budget, plain_perm_sweep, revive};
use lanternfish_index::SpikeEngine;
use lanternfish_index::nav::NavBuild;
use lanternfish_index::scip::publish::{Publisher, STAGING_DIR};
use lanternfish_index::scip::table::{Opened, Table};
use lanternfish_index::scip::{Listing, View};
use lanternfish_index::snapshot::{read_manifest_copy, read_record};
use lanternfish_nav::{ParseBackend, WorkerCommand, WorkerConfig};
use lanternfish_scm::driver::SyncLoop;
use lanternfish_scm::gitx::{GitCred, GitOptions};
use lanternfish_scm::model::UnixMillis;
use lanternfish_scm::reconcile::Reconciler;
use lanternfish_scm::schedule::Scheduler;
use lanternfish_scm::store::{Sinks, Store};

// ------------------------------------------------------- an index store

fn varint(mut v: u64, out: &mut Vec<u8>) {
    while v >= 0x80 {
        out.push((v as u8) | 0x80);
        v >>= 7;
    }
    out.push(v as u8);
}

fn field(n: u64, body: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    varint(n << 3 | 2, &mut out);
    varint(body.len() as u64, &mut out);
    out.extend_from_slice(body);
    out
}

fn number(n: u64, v: u64) -> Vec<u8> {
    let mut out = Vec::new();
    varint(n << 3, &mut out);
    varint(v, &mut out);
    out
}

/// An index of `a.go` as [`FILES`] has it, made by `tool`.
fn index(tool: &str) -> Vec<u8> {
    let symbol = b"scip-go gomod example.com/lib v1 lib/Open().";
    let occurrence = [field(1, &[0, 5, 9]), field(2, symbol), number(3, 1)].concat();
    let document = [field(1, b"a.go"), number(6, 1), field(2, &occurrence)].concat();
    let tool = [field(1, tool.as_bytes()), field(2, b"1")].concat();
    [field(1, &field(2, &tool)), field(2, &document)].concat()
}

const FILES: (&str, &str) = ("a.go", "func Open() {}\n");

/// The directory of `commit` of `repo` in `store`.
fn filed(store: &Path, repo: &str, commit: &str) -> PathBuf {
    store.join(repo.replace('/', "%2F")).join(commit)
}

/// File an index made by `tool` for `commit` of `repo`.
fn file_index(store: &Path, repo: &str, commit: &str, tool: &str) {
    file_bytes(store, repo, commit, "x.scip", &index(tool));
}

/// The hash of an index, as a manifest has it.
fn sha256(bytes: &[u8]) -> String {
    let sum = ring::digest::digest(&ring::digest::SHA256, bytes);
    sum.as_ref().iter().map(|b| format!("{b:02x}")).collect()
}

/// File `bytes` as the one index of `commit` of `repo`, under `name`.
fn file_bytes(store: &Path, repo: &str, commit: &str, name: &str, bytes: &[u8]) {
    let dir = filed(store, repo, commit);
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(store.join(".lanternfish-store"), b"").unwrap();
    std::fs::write(dir.join(name), bytes).unwrap();
    let sum = sha256(bytes);
    let listed =
        serde_json::json!([{"name": name, "bytes": bytes.len(), "sha256": sum, "root": ""}]);
    let manifest =
        serde_json::json!({"format": 1, "repo": repo, "commit": commit, "indexes": listed});
    std::fs::write(dir.join("index.json"), manifest.to_string()).unwrap();
}

// ------------------------------------------------------------- a daemon

/// A config over plain-git `repos` (parsed, not validated: `file://` is
/// refused by validation), with nav on and `extra` appended.
fn config(root: &Path, repos: &[(&str, &Remote)], extra: &str) -> Config {
    let mut t = format!(
        r#"
data_dir = "{data}"
[serve]
listen = "127.0.0.1:0"
[auth]
mode = "static"
static_tokens = "/nonexistent"
[index.nav]
enabled = true
[[host]]
id = "local"
kind = "plain_git"
display = "plain"
base_url = "file:///"
[[principal]]
id = "alice"
"#,
        data = root.join("data").display()
    );
    for (path, remote) in repos {
        let url = format!("file://{}", remote.dir.display());
        t.push_str(&format!(
            "[[host.repo]]\npath = \"{path}\"\nurl = \"{url}\"\n"
        ));
    }
    t.push_str(extra);
    Config::parse(&t).unwrap()
}

fn indexer(cfg: &Config) -> Indexer {
    let mut icfg = IndexerConfig::from_config(cfg);
    icfg.disk_floor_bytes = 0;
    icfg.nav = Some(NavBuild::in_process());
    Indexer::with_free_space(icfg, Box::new(|_| Some(u64::MAX)))
}

/// The host's side of a daemon, and its index role.
struct Fx {
    cfg: Config,
    hs: HostSync,
    store: Store,
    ix: Indexer,
    wake: Wake,
}

impl Fx {
    fn new(root: &Path, repos: &[(&str, &Remote)], scip: &str) -> Fx {
        let cfg = config(root, repos, scip);
        std::fs::create_dir_all(&cfg.data_dir).unwrap();
        let mut git = GitOptions::new(root.join("tmp"));
        git.extra_config.push("protocol.file.allow=always".into());
        let hs = HostSync::plain(&cfg, &cfg.hosts[0], git).unwrap();
        let mut store = Store::open(&cfg.store_path()).unwrap();
        identity::apply(&mut store, &cfg, &NoResolver, UnixMillis::now()).unwrap();
        Fx {
            ix: indexer(&cfg),
            cfg,
            hs,
            store,
            wake: Default::default(),
        }
    }

    /// Reconcile every repository once and sweep permissions.
    fn sync(&mut self) {
        let now = UnixMillis::now();
        let keys = inventory(&mut self.store, &self.hs, now).unwrap();
        revive(&mut self.store, &keys, now).unwrap();
        let mut lp = SyncLoop {
            reconciler: Reconciler {
                host: self.hs.host(),
                identity: &self.hs.identity,
                policy: &self.hs.policy,
                advertiser: &self.hs.advertiser,
                fetcher: &self.hs.fetcher,
                cred: GitCred::none(),
                cfg: self.hs.reconcile,
                hook: None,
                pr_sources: None,
                location: None,
            },
            scheduler: Scheduler::new(self.hs.schedule, 1),
            budget: plain_budget().unwrap(),
        };
        for k in &keys {
            lp.scheduler.add_repo(k, now);
        }
        let sinks = Sinks {
            refs: &self.wake,
            repos: &self.wake,
            acl: &self.wake,
        };
        let r = lp.tick(&mut self.store, &sinks, now, 1000).unwrap();
        assert!(r.failed.is_empty(), "{r:?}");
        plain_perm_sweep(&mut self.store, &self.hs, UnixMillis::now()).unwrap();
    }

    fn update(&mut self, hand: &Hand<'_>) -> RunOutcome {
        self.ix.run_with(&self.store, Some(hand)).unwrap()
    }

    /// One pass, and the update that publishes its request, if it has one.
    /// Whether it had.
    fn pass(&mut self, worker: &mut Worker<'_, '_>, hand: &Hand<'_>, now: Instant) -> bool {
        let asks = worker.prepare(now);
        if asks {
            let _ = self.update(hand);
            worker.settle(Some(now));
        }
        asks
    }

    fn worker<'h, 'p>(&self, hand: &'h Hand<'p>) -> Worker<'h, 'p> {
        let settings = Settings::from_config(&self.cfg, &self.ix.cfg)
            .unwrap()
            .unwrap();
        Worker::new(settings, hand)
    }

    /// Whether the table that serves has a row for `commit` of `repo`, whose
    /// files are [`FILES`] and `more`.
    fn has_row(&self, repo: &str, commit: &str, more: &[(&str, &str)]) -> bool {
        let dir = self.cfg.index_dir();
        let rec = read_record(&dir).unwrap().unwrap();
        let table = match Table::serving(&dir, &rec) {
            Opened::On(table) => table,
            Opened::Off(_) => return false,
        };
        let files = [&[FILES], more].concat();
        let files = files.iter().map(|(p, b)| (p.to_string(), blob(b)));
        let listing = Listing::new(files).unwrap();
        let (row, event) = table.commit(View::new(repo, commit, &listing));
        assert!(event.is_none());
        row.is_some()
    }
}

/// The id that git gives a file of these bytes.
fn blob(body: &str) -> BlobKey {
    let object = format!("blob {}\0{body}", body.len());
    let sum = ring::digest::digest(&ring::digest::SHA1_FOR_LEGACY_USE_ONLY, object.as_bytes());
    let hex: String = sum.as_ref().iter().map(|b| format!("{b:02x}")).collect();
    BlobKey::sha1(&hex).unwrap()
}

fn start(dir: &Path) -> Publisher {
    let (publisher, event) = Publisher::start(dir);
    assert!(event.is_none());
    publisher
}

/// The `[scip]` section over the store in `root`.
fn scip(root: &Path) -> String {
    format!("[scip]\nstore = \"{}\"\n", root.join("store").display())
}

const A: &str = "plain/a";

// ----------------------------------------------------------------- tests

#[test]
fn a_daemon_with_a_store_publishes_a_table_for_the_default_branch() {
    let _log = log_sink::shared();
    let t = tempfile::tempdir().unwrap();
    let root = t.path();
    let remote = Remote::init(&root.join("remotes/a.git"));
    let commit = remote.commit(None, &[FILES]);
    remote.set_ref("refs/heads/main", &commit);
    file_index(&root.join("store"), A, &commit, "tool");
    let mut fx = Fx::new(root, &[("a", &remote)], &scip(root));
    fx.sync();
    let publisher = start(&fx.cfg.index_dir());
    let hand = Hand::new(&publisher);
    let mut worker = fx.worker(&hand);
    fx.update(&hand);
    assert!(!fx.has_row(A, &commit, &[]));
    assert!(fx.pass(&mut worker, &hand, Instant::now()));
    assert!(fx.has_row(A, &commit, &[]));
}

/// A repository on a host, in `root`, with [`FILES`] and `more` on main.
fn remote(root: &Path, name: &str, more: &[(&str, &str)]) -> (Remote, String) {
    let remote = Remote::init(&root.join(format!("remotes/{name}.git")));
    let commit = remote.commit(None, &[&[FILES], more].concat());
    remote.set_ref("refs/heads/main", &commit);
    (remote, commit)
}

/// A second commit, which has a file that the first has not.
const MORE: &[(&str, &str)] = &[("b.go", "package b\n")];

/// The names of the files that are staged.
fn staged(fx: &Fx) -> Vec<String> {
    let entries = std::fs::read_dir(fx.cfg.index_dir().join(STAGING_DIR));
    let names = entries
        .into_iter()
        .flatten()
        .map(|e| e.unwrap().file_name());
    names.map(|n| n.into_string().unwrap()).collect()
}

fn generation(fx: &Fx) -> u64 {
    let rec = read_record(&fx.cfg.index_dir()).unwrap();
    rec.unwrap().generation
}

/// The events of `f` whose name begins with `scip_`.
fn events<T>(f: impl FnOnce() -> T) -> (T, Vec<serde_json::Value>) {
    lanternfish_daemon::log::hold();
    let made = f();
    let lines = lanternfish_daemon::log::take_held();
    let lines = lines.iter().map(|l| serde_json::from_str(l).unwrap());
    let is_ours = |l: &serde_json::Value| l["event"].as_str().unwrap().starts_with("scip_");
    (made, lines.filter(is_ours).collect())
}

#[test]
fn the_section_is_checked_at_the_start() {
    let _log = log_sink::shared();
    let nav = "[index.nav]\nenabled = true\n";
    let t = tempfile::tempdir().unwrap();
    let tokens = t.path().join("tokens.json");
    common::private_file(&tokens, "{\"tokens\":[]}");
    let check = |text: &str| {
        let head = format!(
            "data_dir = {:?}\n[serve]\nlisten = \"127.0.0.1:0\"\n[auth]\nmode = \"static\"\n\
             static_tokens = {tokens:?}\n{text}",
            t.path().join("data")
        );
        let checked = Config::parse(&head).and_then(|c| c.validate().map(|()| c));
        checked.map_err(|e| format!("{e:#}"))
    };
    let on = |body: &str| check(&format!("{nav}[scip]\n{body}"));
    let is_on = |c: &Config| {
        let icfg = IndexerConfig::from_config(c);
        Settings::from_config(c, &icfg).unwrap().is_some()
    };
    assert!(!is_on(&check(nav).unwrap()));
    assert!(!is_on(&on("").unwrap()));
    assert!(is_on(&on("store = \"/srv/scip\"").unwrap()));
    let refs = "store = \"/srv/scip\"\nrefs = [\"refs/heads/main\", \"refs/tags/v*\"]";
    assert!(is_on(&on(refs).unwrap()));

    for (text, why) in [
        ("[scip]\nstore = \"/srv/scip\"", "[index.nav]"),
        (
            "[index.nav]\nenabled = false\n[scip]\nstore = \"/srv/scip\"",
            "[index.nav]",
        ),
    ] {
        assert!(check(text).unwrap_err().contains(why));
    }
    for (body, why) in [
        ("store = \"scip\"", "absolute"),
        ("refs = []", "scip.refs"),
        ("refs = [\"main\"]", "refs/heads/"),
        ("refs = [\"refs/heads/a**\"]", "scip.refs"),
        ("path = \"/srv/scip\"", "unknown field"),
    ] {
        let e = on(body).unwrap_err();
        assert!(e.contains(why), "{body}: {e}");
    }
}

/// Everything below `dir`: a directory without bytes, and a file with its own,
/// but for the locks', which name a process.
fn content(dir: &Path) -> BTreeMap<PathBuf, Option<Vec<u8>>> {
    fn walk(root: &Path, dir: &Path, out: &mut BTreeMap<PathBuf, Option<Vec<u8>>>) {
        for e in std::fs::read_dir(dir).unwrap() {
            let path = e.unwrap().path();
            let name = path.strip_prefix(root).unwrap().to_path_buf();
            if path.is_dir() {
                walk(root, &path, out);
                out.insert(name, None);
                continue;
            }
            let is_lock = path.file_name().unwrap().to_str().unwrap().contains("lock");
            let bytes = std::fs::read(&path).unwrap();
            out.insert(name, Some(if is_lock { Vec::new() } else { bytes }));
        }
    }
    let mut out = BTreeMap::new();
    walk(dir, dir, &mut out);
    out
}

/// What [`scip_off_changes_no_file`] compares with.
#[test]
fn an_empty_directory_and_a_path_with_lock_are_seen() {
    let _log = log_sink::shared();
    let t = tempfile::tempdir().unwrap();
    let dir = t.path().join("blocks");
    std::fs::create_dir_all(dir.join(STAGING_DIR)).unwrap();
    std::fs::write(dir.join("a"), "1").unwrap();
    std::fs::write(dir.join("x.lock"), "1").unwrap();
    let all = [
        ("a", Some(b"1".to_vec())),
        (STAGING_DIR, None),
        ("x.lock", Some(Vec::new())),
    ];
    let all = all.map(|(name, bytes)| (PathBuf::from(name), bytes));
    assert_eq!(content(&dir), BTreeMap::from(all));
}

/// The loop of the index role in a thread of its own, over [`indexer`]'s
/// settings and without a wait for more changes.
fn index_loop(cfg: &Config, wake: &Arc<Wake>) -> std::thread::JoinHandle<anyhow::Result<()>> {
    index_loop_above(0, cfg, wake)
}

/// As [`index_loop`], with a disk floor.
fn index_loop_above(
    floor: u64,
    cfg: &Config,
    wake: &Arc<Wake>,
) -> std::thread::JoinHandle<anyhow::Result<()>> {
    let (cfg, wake, mut icfg) = (cfg.clone(), wake.clone(), indexer(cfg).cfg);
    icfg.debounce = Duration::ZERO;
    icfg.disk_floor_bytes = floor;
    std::thread::spawn(move || index_loop_detached(&cfg, icfg, &wake))
}

/// The daemon's loop without a `[scip]` section against the build and the update
/// of the index library, which are asked for no precise data: the calls that the
/// daemon made before it had the section.
#[test]
fn scip_off_changes_no_file() {
    let _log = log_sink::shared();
    let t = tempfile::tempdir().unwrap();
    let root = t.path();
    let (a, commit) = remote(root, "a", &[]);
    let mut fx = Fx::new(root, &[("a", &a)], "");
    fx.sync();
    let dir = fx.cfg.index_dir();
    let has = |generation: u64| {
        common::eventually(Duration::from_secs(60), "a generation", || {
            let rec = read_record(&dir).ok().flatten();
            rec.filter(|rec| rec.generation == generation)
        })
    };
    let wake = Arc::new(Wake::default());
    let role = index_loop(&fx.cfg, &wake);
    has(0);
    let first = fx.ix.desired(&fx.store).unwrap().0.manifest;
    a.set_ref(
        "refs/heads/main",
        &a.commit(Some(&commit), &[&[FILES], MORE].concat()),
    );
    fx.sync();
    wake.signal();
    has(1);
    wake.stop();
    role.join().unwrap().unwrap();

    let theirs = root.join("library");
    let icfg = fx.ix.cfg.clone();
    let engine = || SpikeEngine::legacy_d2().with_rules(icfg.rules.clone());
    let mut engine = engine()
        .with_limits(icfg.limits)
        .with_nav(NavBuild::in_process());
    {
        let _lease = lanternfish_core::Lease::exclusive(&theirs, "test").unwrap();
        lanternfish_core::Engine::index(&mut engine, &first, &theirs).unwrap();
    }
    let second = fx.ix.desired(&fx.store).unwrap().0.manifest;
    let opts = lanternfish_index::limits::BuildOpts {
        memory_budget: None,
        limits: icfg.limits,
    };
    lanternfish_index::update::update_within(
        &theirs,
        &second,
        &icfg.rules,
        &opts,
        Some(&NavBuild::in_process()),
    )
    .unwrap()
    .unwrap();
    let (ours, theirs) = (content(&dir), content(&theirs));
    assert_eq!(
        ours.keys().collect::<Vec<_>>(),
        theirs.keys().collect::<Vec<_>>()
    );
    for (path, bytes) in &ours {
        assert!(theirs[path] == *bytes, "{} differs", path.display());
    }
}

/// The store has an index for it all the same.
#[test]
fn a_commit_on_a_ref_that_is_not_eligible_gets_no_row() {
    let _log = log_sink::shared();
    let t = tempfile::tempdir().unwrap();
    let root = t.path();
    let (a, main) = remote(root, "a", &[]);
    let side = a.commit(Some(&main), &[&[FILES], MORE].concat());
    a.set_ref("refs/heads/side", &side);
    let store = root.join("store");
    file_index(&store, A, &main, "tool");
    file_index(&store, A, &side, "tool");
    let mut fx = Fx::new(root, &[("a", &a)], &scip(root));
    fx.sync();
    let publisher = start(&fx.cfg.index_dir());
    let hand = Hand::new(&publisher);
    let mut worker = fx.worker(&hand);
    let now = Instant::now();
    fx.update(&hand);
    fx.pass(&mut worker, &hand, now);
    assert!(fx.has_row(A, &main, &[]));
    assert!(!fx.has_row(A, &side, MORE));
    assert_eq!(staged(&fx), [""; 0]);

    // With a pattern it is the other way round: the default branch is none that
    // the pattern takes.
    let refs = format!("{}refs = [\"refs/heads/s*\"]\n", scip(root));
    fx.cfg = config(root, &[("a", &a)], &refs);
    let hand = Hand::new(&publisher);
    let mut worker = fx.worker(&hand);
    fx.pass(&mut worker, &hand, now);
    assert!(!fx.has_row(A, &main, &[]));
    assert!(fx.has_row(A, &side, MORE));
}

/// The copy of the manifest that is served cannot be read.
#[test]
fn an_error_listing_refs_skips_the_pass_and_keeps_the_rows() {
    let _log = log_sink::alone();
    let t = tempfile::tempdir().unwrap();
    let root = t.path();
    let (a, main) = remote(root, "a", &[]);
    file_index(&root.join("store"), A, &main, "tool");
    let mut fx = Fx::new(root, &[("a", &a)], &scip(root));
    fx.sync();
    let publisher = start(&fx.cfg.index_dir());
    let hand = Hand::new(&publisher);
    let mut worker = fx.worker(&hand);
    let now = Instant::now();
    fx.update(&hand);
    fx.pass(&mut worker, &hand, now);
    assert!(fx.has_row(A, &main, &[]));

    let mut worker = fx.worker(&hand);
    let rec = read_record(&fx.cfg.index_dir()).unwrap().unwrap();
    let copy = fx.cfg.index_dir().join(rec.manifest.unwrap().path);
    let whole = std::fs::read(&copy).unwrap();
    std::fs::write(&copy, b"{").unwrap();
    let (asks, told) = events(|| worker.prepare(now + PASS_EVERY));
    assert!(!asks);
    assert_eq!(told.len(), 1, "{told:?}");
    assert_eq!(told[0]["event"], "scip_pass_skipped");
    let reason = told[0]["reason"].as_str().unwrap();
    assert!(
        reason.starts_with("the eligible refs are not known"),
        "{reason}"
    );
    assert!(fx.has_row(A, &main, &[]));
    assert_eq!(worker.next_pass(), Some(now + PASS_EVERY * 2));

    std::fs::write(&copy, whole).unwrap();
    assert!(!fx.pass(&mut worker, &hand, now + PASS_EVERY * 2));
    assert!(fx.has_row(A, &main, &[]));
}

/// A commit whose tree has one path twice, of two contents or of one that the
/// other repository has too. git refuses it unless it is told not to look.
#[test]
fn a_commit_that_cannot_be_listed_stops_no_other() {
    let _log = log_sink::alone();
    let t = tempfile::tempdir().unwrap();
    let root = t.path();
    let (a, main) = remote(root, "a", &[]);
    for (name, second) in [("b", "other"), ("c", FILES.1)] {
        let (b, _) = remote(root, name, &[]);
        let twice = b.commit(None, &[FILES, ("a.go", second)]);
        b.set_ref("refs/heads/main", &twice);
        let store = root.join("store");
        file_index(&store, A, &main, "tool");
        file_index(&store, &format!("plain/{name}"), &twice, "tool");
        let extra = format!("{}[sync]\nfsck_objects = false\n", scip(root));
        let dir = root.join(name);
        std::fs::create_dir(&dir).unwrap();
        let mut fx = Fx::new(&dir, &[("a", &a), (name, &b)], &extra);
        fx.sync();
        let publisher = start(&fx.cfg.index_dir());
        let hand = Hand::new(&publisher);
        let mut worker = fx.worker(&hand);
        fx.update(&hand);
        let (asks, told) = events(|| fx.pass(&mut worker, &hand, Instant::now()));
        assert!(asks, "{told:?}");
        assert!(fx.has_row(A, &main, &[]));
        assert_eq!(told.len(), 2, "{told:?}");
        let refused = told.iter().find(|e| e["event"] == "scip_refused").unwrap();
        assert_eq!(refused["repository"], format!("plain/{name}"));
        assert_eq!(refused["commit"], *twice);
        assert_eq!(refused["reason"], "a path is there twice in its tree");
    }
}

/// By the very update that takes the ref away, if a pass has seen it before. A
/// daemon that has just started does not know whose the row is: then by the
/// first pass, whose publish does not wait for the others' interval.
#[test]
fn a_deleted_ref_loses_its_row_at_the_next_publish() {
    let _log = log_sink::shared();
    let t = tempfile::tempdir().unwrap();
    let root = t.path();
    let (a, main) = remote(root, "a", &[]);
    let side = a.commit(Some(&main), &[&[FILES], MORE].concat());
    let store = root.join("store");
    file_index(&store, A, &main, "tool");
    file_index(&store, A, &side, "tool");
    let refs = format!("{}refs = [\"refs/heads/**\"]\n", scip(root));
    let mut fx = Fx::new(root, &[("a", &a)], &refs);
    let publisher = start(&fx.cfg.index_dir());
    let now = Instant::now();
    for is_new in [false, true] {
        a.set_ref("refs/heads/side", &side);
        fx.sync();
        let hand = Hand::new(&publisher);
        let mut worker = fx.worker(&hand);
        fx.update(&hand);
        assert!(fx.pass(&mut worker, &hand, now));
        assert!(fx.has_row(A, &main, &[]) && fx.has_row(A, &side, MORE));

        a.delete_ref("refs/heads/side");
        fx.sync();
        let hand = if is_new { Hand::new(&publisher) } else { hand };
        fx.update(&hand);
        assert!(fx.has_row(A, &main, &[]));
        assert_eq!(fx.has_row(A, &side, MORE), is_new);
        if is_new {
            let mut worker = fx.worker(&hand);
            assert!(fx.pass(&mut worker, &hand, now));
        }
        assert!(fx.has_row(A, &main, &[]));
        assert!(!fx.has_row(A, &side, MORE));
    }
}

/// A push, the compaction after it, and a pass that finds nothing new, which
/// publishes nothing.
#[test]
fn an_update_and_a_compaction_keep_the_rows() {
    let _log = log_sink::shared();
    let t = tempfile::tempdir().unwrap();
    let root = t.path();
    let (a, main) = remote(root, "a", &[]);
    let (b, theirs) = remote(root, "b", &[]);
    file_index(&root.join("store"), A, &main, "tool");
    let mut fx = Fx::new(root, &[("a", &a), ("b", &b)], &scip(root));
    fx.sync();
    let publisher = start(&fx.cfg.index_dir());
    let hand = Hand::new(&publisher);
    let mut worker = fx.worker(&hand);
    let now = Instant::now();
    fx.update(&hand);
    assert!(fx.pass(&mut worker, &hand, now));

    fx.ix.cfg.compact.min_interval = Duration::ZERO;
    b.set_ref(
        "refs/heads/main",
        &b.commit(Some(&theirs), &[&[FILES], MORE].concat()),
    );
    fx.sync();
    let RunOutcome::Published { kind, .. } = fx.update(&hand) else {
        panic!("nothing was published");
    };
    assert!(matches!(kind, RunKind::Compacted(_)), "{kind:?}");
    assert!(fx.has_row(A, &main, &[]));
    let before = generation(&fx);
    assert!(!fx.pass(&mut worker, &hand, now + PASS_EVERY));
    assert!(matches!(fx.update(&hand), RunOutcome::Unchanged { .. }));
    assert_eq!(generation(&fx), before);
}

/// The store does not answer, and no time passes. A push is indexed meanwhile,
/// and keeps the row that there is.
#[test]
fn an_update_is_not_delayed_by_a_hung_store() {
    let _log = log_sink::shared();
    let t = tempfile::tempdir().unwrap();
    let root = t.path();
    let (a, main) = remote(root, "a", &[]);
    let (b, theirs) = remote(root, "b", &[]);
    file_index(&root.join("store"), A, &main, "tool");
    let mut fx = Fx::new(root, &[("a", &a), ("b", &b)], &scip(root));
    fx.sync();
    let publisher = start(&fx.cfg.index_dir());
    let hand = Hand::new(&publisher);
    let mut worker = fx.worker(&hand);
    let now = Instant::now();
    fx.update(&hand);
    fx.pass(&mut worker, &hand, now);

    let hung = Arc::new(Mutex::new(()));
    let (hangs, reading) = mpsc::channel();
    let (hold, hangs) = (hung.clone(), Mutex::new(hangs));
    worker.preparer_for_test().set_reading_for_test(
        move || now,
        move || {
            let _ = hangs.lock().unwrap().send(());
            drop(hold.lock().unwrap());
        },
    );
    let held = hung.lock().unwrap();
    std::thread::scope(|scope| {
        let pass = scope.spawn(|| worker.prepare(now + PASS_EVERY));
        reading.recv().unwrap();
        let next = b.commit(Some(&theirs), &[&[FILES], MORE].concat());
        b.set_ref("refs/heads/main", &next);
        fx.sync();
        let made = fx.update(&hand);
        // It is the update that is done, and not the pass.
        let is_hung = !pass.is_finished();
        drop(held);
        assert!(!pass.join().unwrap());
        assert!(matches!(made, RunOutcome::Published { .. }), "{made:?}");
        assert!(is_hung);
    });
    assert!(fx.has_row(A, &main, &[]));
}

/// The store hangs at the first read of a pass, and at the first one after a
/// commit was prepared. The base is replaced meanwhile, and nothing keeps it.
#[test]
fn a_replaced_base_goes_while_the_store_hangs() {
    let _log = log_sink::shared();
    let t = tempfile::tempdir().unwrap();
    let root = t.path();
    let (a, main) = remote(root, "a", &[]);
    let (b, mut theirs) = remote(root, "b", &[]);
    let mut fx = Fx::new(root, &[("a", &a), ("b", &b)], &scip(root));
    let publisher = start(&fx.cfg.index_dir());
    let mut compact = |fx: &mut Fx, hand: &Hand<'_>, n: &str| {
        theirs = b.commit(Some(&theirs), &[FILES, ("n.txt", n)]);
        b.set_ref("refs/heads/main", &theirs);
        fx.sync();
        let made = fx.update(hand);
        let is_it = |kind| matches!(kind, RunKind::Compacted(_));
        assert!(matches!(made, RunOutcome::Published { kind, .. } if is_it(kind)));
    };
    fx.sync();
    fx.update(&Hand::new(&publisher));
    fx.ix.cfg.compact.min_interval = Duration::ZERO;
    compact(&mut fx, &Hand::new(&publisher), "first");
    // The store, the manifest and the index of the one, the manifest of the other.
    for hangs_at in [0, 3] {
        file_index(&root.join("store"), A, &main, &format!("tool {hangs_at}"));
        let hand = Hand::new(&publisher);
        let mut worker = fx.worker(&hand);
        let hung = Arc::new(Mutex::new(()));
        let (hangs, reading) = mpsc::channel();
        let (hold, hangs, now) = (hung.clone(), Mutex::new(hangs), Instant::now());
        let reads = AtomicUsize::new(0);
        worker.preparer_for_test().set_reading_for_test(
            move || now,
            move || {
                if reads.fetch_add(1, Ordering::SeqCst) == hangs_at {
                    let _ = hangs.lock().unwrap().send(());
                    drop(hold.lock().unwrap());
                }
            },
        );
        let base = read_record(&fx.cfg.index_dir()).unwrap().unwrap().base.dir;
        let base = fx.cfg.index_dir().join(base);
        assert!(base.is_dir());
        let held = hung.lock().unwrap();
        std::thread::scope(|scope| {
            let pass = scope.spawn(|| worker.prepare(now));
            reading.recv().unwrap();
            compact(&mut fx, &hand, &format!("{hangs_at}"));
            let is_there = base.exists();
            drop(held);
            pass.join().unwrap();
            assert!(!is_there, "{hangs_at}");
        });
        // It was prepared: both have the same content, and so one name.
        assert_eq!(staged(&fx).len(), 1);
    }
}

/// The daemon's signal ends a pass whose read of the store never comes back.
#[test]
fn a_stop_ends_a_pass_in_its_middle() {
    let _log = log_sink::shared();
    let t = tempfile::tempdir().unwrap();
    let root = t.path();
    let (a, main) = remote(root, "a", &[]);
    file_index(&root.join("store"), A, &main, "tool");
    let mut fx = Fx::new(root, &[("a", &a)], &scip(root));
    fx.sync();
    let publisher = start(&fx.cfg.index_dir());
    let wake = Wake::default();
    let hand = Hand::stopped_by(&publisher, wake.stop_flag());
    let mut worker = fx.worker(&hand);
    fx.update(&hand);
    let hung = Arc::new(Mutex::new(()));
    let (hangs, reading) = mpsc::channel();
    let (hold, hangs, now) = (hung.clone(), Mutex::new(hangs), Instant::now());
    worker.preparer_for_test().set_reading_for_test(
        move || now,
        move || {
            let _ = hangs.lock().unwrap().send(());
            drop(hold.lock().unwrap());
        },
    );
    let held = hung.lock().unwrap();
    std::thread::scope(|scope| {
        let pass = scope.spawn(|| worker.prepare(now));
        reading.recv().unwrap();
        wake.stop();
        assert!(!pass.join().unwrap());
    });
    drop(held);
}

thread_local! {
    static NO_LINKS: Cell<bool> = const { Cell::new(false) };
}

/// Links can be made unless the thread says otherwise.
fn link(from: &Path, to: &Path) -> std::io::Result<()> {
    match NO_LINKS.get() {
        true => Err(std::io::Error::from_raw_os_error(libc::EIO)),
        false => std::fs::hard_link(from, to),
    }
}

/// The segment is served without precise data, by an update for a push as by one
/// for the request alone. The repair is due after a minute, then after two.
#[test]
fn a_failed_table_publishes_the_segment_and_asks_for_a_repair() {
    let _log = log_sink::alone();
    let t = tempfile::tempdir().unwrap();
    let root = t.path();
    let (a, main) = remote(root, "a", &[]);
    let (b, theirs) = remote(root, "b", &[]);
    file_index(&root.join("store"), A, &main, "tool");
    let mut fx = Fx::new(root, &[("a", &a), ("b", &b)], &scip(root));
    fx.sync();
    let (publisher, event) = Publisher::start_linking_with_for_test(&fx.cfg.index_dir(), link);
    assert!(event.is_none());
    let hand = Hand::new(&publisher);
    let mut worker = fx.worker(&hand);
    let mut now = Instant::now();
    fx.update(&hand);

    NO_LINKS.set(true);
    let (before, delays) = (generation(&fx), [REPAIR_FIRST, REPAIR_FIRST * 2]);
    for delay in delays {
        let (asks, told) = events(|| fx.pass(&mut worker, &hand, now));
        assert!(asks);
        let names: Vec<_> = told.iter().map(|e| e["event"].as_str().unwrap()).collect();
        assert!(names.contains(&"scip_not_written"), "{told:?}");
        assert!(!fx.has_row(A, &main, &[]));
        assert_eq!(worker.next_pass(), Some(now + delay));
        now += delay;
    }
    assert_eq!(generation(&fx), before + 2);
    NO_LINKS.set(false);
    assert!(fx.pass(&mut worker, &hand, now));
    assert!(fx.has_row(A, &main, &[]));

    // An update for a push: links of the one file are needed for a new base.
    fx.ix.cfg.compact.min_interval = Duration::ZERO;
    let next = b.commit(Some(&theirs), &[&[FILES], MORE].concat());
    b.set_ref("refs/heads/main", &next);
    fx.sync();
    NO_LINKS.set(true);
    let made = fx.update(&hand);
    NO_LINKS.set(false);
    assert!(matches!(made, RunOutcome::Published { .. }), "{made:?}");
    assert!(!fx.has_row(A, &main, &[]));
    // The worker is told, and what it asks for now is not put off.
    now += PASS_EVERY;
    assert!(!fx.pass(&mut worker, &hand, now));
    // The file went with the overlay that was replaced: the first repair finds
    // that out, and the second prepares the commit again.
    for (delay, is_there) in [(REPAIR_FIRST, false), (REPAIR_FIRST * 2, true)] {
        assert_eq!(worker.next_pass(), Some(now + delay));
        now += delay;
        assert!(fx.pass(&mut worker, &hand, now));
        assert_eq!(fx.has_row(A, &main, &[]), is_there);
    }
}

/// What only adds waits for five minutes since the last; what takes away does
/// not.
#[test]
fn updates_for_precise_data_alone_are_apart() {
    let _log = log_sink::shared();
    let t = tempfile::tempdir().unwrap();
    let root = t.path();
    let (a, first) = remote(root, "a", &[]);
    let (b, second) = remote(root, "b", &[]);
    let store = root.join("store");
    file_index(&store, A, &first, "tool");
    let mut fx = Fx::new(root, &[("a", &a), ("b", &b)], &scip(root));
    fx.sync();
    let publisher = start(&fx.cfg.index_dir());
    let hand = Hand::new(&publisher);
    let mut worker = fx.worker(&hand);
    let now = Instant::now();
    fx.update(&hand);
    assert!(fx.pass(&mut worker, &hand, now));
    file_index(&store, "plain/b", &second, "tool");
    let soon = now + PUBLISH_EVERY - Duration::from_secs(1);
    assert!(!fx.pass(&mut worker, &hand, soon));
    assert_eq!(worker.next_pass(), Some(now + PUBLISH_EVERY));
    assert!(fx.pass(&mut worker, &hand, now + PUBLISH_EVERY));
    assert!(fx.has_row("plain/b", &second, &[]));

    // Nothing of the commit, in two passes running.
    std::fs::remove_dir_all(filed(&store, A, &first)).unwrap();
    assert!(!fx.pass(&mut worker, &hand, now + PUBLISH_EVERY));
    assert!(fx.pass(&mut worker, &hand, now + PUBLISH_EVERY));
    assert!(!fx.has_row(A, &first, &[]));
    assert!(fx.has_row("plain/b", &second, &[]));
}

/// The bytes below `dir`. A file of several names counts once.
fn used(dir: &Path) -> u64 {
    fn walk(dir: &Path, sizes: &mut BTreeMap<u64, u64>) {
        // What a pass or an update removes meanwhile takes no room.
        for e in std::fs::read_dir(dir).into_iter().flatten().flatten() {
            match e.metadata() {
                Ok(m) if m.is_dir() => walk(&e.path(), sizes),
                Ok(m) => drop(sizes.insert(m.ino(), m.len())),
                Err(_) => {}
            }
        }
    }
    let mut sizes = BTreeMap::new();
    walk(dir, &mut sizes);
    sizes.values().sum()
}

/// A disk on which only the index takes room. It has room for one build above
/// the floor, and the indexes to prepare are more than that.
#[test]
fn staging_leaves_room_for_an_ordinary_update() {
    let _log = log_sink::alone();
    const FLOOR: u64 = 1 << 30;
    const COMMITS: usize = 120;
    let t = tempfile::tempdir().unwrap();
    let root = t.path();
    let (a, _) = remote(root, "a", &[]);
    let (b, mut theirs) = remote(root, "b", &[]);
    for n in 0..COMMITS {
        let commit = a.commit(None, &[FILES, (&format!("{n}.txt"), "")]);
        a.set_ref(&format!("refs/heads/{n}"), &commit);
        file_index(&root.join("store"), A, &commit, "tool");
    }
    let refs = format!("{}refs = [\"refs/heads/**\"]\n", scip(root));
    let mut fx = Fx::new(root, &[("a", &a), ("b", &b)], &refs);
    fx.sync();
    let dir = fx.cfg.index_dir();
    let publisher = start(&dir);
    let hand = Hand::new(&publisher);
    fx.update(&hand);

    let base = used(&dir);
    let size = FLOOR + base + base * 12 / 10;
    let free = move |dir: &Path| Some(size.saturating_sub(used(dir)));
    fx.ix.cfg.disk_floor_bytes = FLOOR;
    fx.ix = Indexer::with_free_space(fx.ix.cfg.clone(), Box::new(free));
    let mut worker = fx.worker(&hand);
    worker.preparer_for_test().set_free_for_test(free);
    let (_, told) = events(|| fx.pass(&mut worker, &hand, Instant::now()));
    let is_left = |e: &serde_json::Value| e["reason"] == "disk_floor";
    let is_stopped = told.iter().any(is_left);
    for n in 0..3 {
        theirs = b.commit(Some(&theirs), &[FILES, ("n.txt", &format!("{n}"))]);
        b.set_ref("refs/heads/main", &theirs);
        fx.sync();
        let made = fx.update(&hand);
        assert!(matches!(made, RunOutcome::Published { .. }), "{made:?}");
    }
    assert!(is_stopped);
}

/// A push after each pass, and nothing in the store for any.
#[test]
fn passes_that_publish_nothing_remember_the_last_commits_only() {
    let _log = log_sink::shared();
    let t = tempfile::tempdir().unwrap();
    let root = t.path();
    let (a, main) = remote(root, "a", &[]);
    let (b, mut theirs) = remote(root, "b", &[]);
    file_index(&root.join("store"), A, &main, "tool");
    let mut fx = Fx::new(root, &[("a", &a), ("b", &b)], &scip(root));
    fx.sync();
    let publisher = start(&fx.cfg.index_dir());
    let hand = Hand::new(&publisher);
    let mut worker = fx.worker(&hand);
    let mut now = Instant::now();
    fx.update(&hand);
    assert!(fx.pass(&mut worker, &hand, now));
    for n in 0..3 {
        theirs = b.commit(Some(&theirs), &[FILES, ("n.txt", &format!("{n}"))]);
        b.set_ref("refs/heads/main", &theirs);
        fx.sync();
        fx.update(&hand);
        now += PASS_EVERY;
        assert!(!fx.pass(&mut worker, &hand, now));
        assert_eq!(hand.known_for_test(), 2);
    }
    assert!(fx.has_row(A, &main, &[]));
}

impl Fx {
    /// From here on the index role finds less free than its floor.
    fn below_the_floor(&mut self) {
        self.with_free((1 << 30) - 1);
    }
}

/// One that would add a row is refused.
#[test]
fn a_removal_is_published_below_the_disk_floor() {
    let _log = log_sink::alone();
    let t = tempfile::tempdir().unwrap();
    let root = t.path();
    let (a, first) = remote(root, "a", &[]);
    let (b, second) = remote(root, "b", &[]);
    let store = root.join("store");
    file_index(&store, A, &first, "tool");
    let mut fx = Fx::new(root, &[("a", &a), ("b", &b)], &scip(root));
    fx.sync();
    let publisher = start(&fx.cfg.index_dir());
    let hand = Hand::new(&publisher);
    let mut worker = fx.worker(&hand);
    let mut now = Instant::now();
    fx.update(&hand);
    assert!(fx.pass(&mut worker, &hand, now));
    assert!(fx.has_row(A, &first, &[]));

    fx.below_the_floor();
    now += PASS_EVERY;
    file_index(&store, "plain/b", &second, "tool");
    let before = generation(&fx);
    let (asks, told) = events(|| fx.pass(&mut worker, &hand, now));
    assert!(asks);
    let is_refused = |e: &serde_json::Value| e["reason"] == "no update: the disk floor";
    assert!(told.iter().any(is_refused), "{told:?}");
    assert_eq!(generation(&fx), before);

    // Nothing of either commit, in two passes running.
    for (repo, commit) in [(A, &first), ("plain/b", &second)] {
        std::fs::remove_file(filed(&store, repo, commit).join("index.json")).unwrap();
    }
    for _ in 0..2 {
        now += PASS_EVERY;
        fx.pass(&mut worker, &hand, now);
    }
    assert_eq!(generation(&fx), before + 1);
    assert!(!fx.has_row(A, &first, &[]));
    assert_eq!(staged(&fx), [""; 0]);
}

/// Room again for the index role.
const ROOMY: u64 = u64::MAX;

impl Fx {
    /// Another index role in the place of this one, with a floor and so many bytes
    /// free.
    fn with_free(&mut self, free: u64) {
        let mut icfg = self.ix.cfg.clone();
        icfg.disk_floor_bytes = 1 << 30;
        self.ix = Indexer::with_free_space(icfg, Box::new(move |_| Some(free)));
    }

    /// The commit of the default branch of `repo` in the manifest that is served.
    fn served(&self, repo: &str) -> String {
        let dir = self.cfg.index_dir();
        let rec = read_record(&dir).unwrap().unwrap();
        let m = read_manifest_copy(&dir, &rec).unwrap().unwrap();
        let repo = m.repos.iter().find(|r| r.repo_id == repo).unwrap();
        let main = repo.refs.iter().find(|r| r.name == repo.default_branch);
        main.unwrap().commit.clone()
    }
}

/// A push to one repository cannot be indexed for want of room, while the row of
/// another is withdrawn.
#[test]
fn a_removal_is_published_below_the_floor_while_a_push_waits() {
    let _log = log_sink::shared();
    let t = tempfile::tempdir().unwrap();
    let root = t.path();
    let (a, first) = remote(root, "a", &[]);
    let (b, second) = remote(root, "b", &[]);
    let (c, third) = remote(root, "c", &[]);
    let store = root.join("store");
    for (repo, commit) in [(A, &first), ("plain/b", &second), ("plain/c", &third)] {
        file_index(&store, repo, commit, repo);
    }
    let mut fx = Fx::new(root, &[("a", &a), ("b", &b), ("c", &c)], &scip(root));
    fx.sync();
    let publisher = start(&fx.cfg.index_dir());
    let hand = Hand::new(&publisher);
    let mut worker = fx.worker(&hand);
    let mut now = Instant::now();
    fx.update(&hand);
    assert!(fx.pass(&mut worker, &hand, now));

    fx.below_the_floor();
    let next = b.commit(Some(&second), &[&[FILES], MORE].concat());
    b.set_ref("refs/heads/main", &next);
    fx.sync();
    let before = generation(&fx);
    // A push alone writes nothing.
    let made = fx.update(&hand);
    assert!(matches!(made, RunOutcome::DiskFloor { .. }), "{made:?}");
    assert_eq!(generation(&fx), before);

    // Nothing of the commit, in two passes running.
    std::fs::remove_file(filed(&store, A, &first).join("index.json")).unwrap();
    now += PASS_EVERY;
    assert!(!worker.prepare(now));
    now += PASS_EVERY;
    assert!(worker.prepare(now));
    let made = fx.update(&hand);
    worker.settle(Some(now));
    assert!(matches!(made, RunOutcome::DiskFloor { .. }), "{made:?}");
    assert_eq!(generation(&fx), before + 1);
    assert!(!fx.has_row(A, &first, &[]));
    // What is served is as it was.
    assert_eq!(fx.served("plain/b"), second);
    assert!(fx.has_row("plain/b", &second, &[]) && fx.has_row("plain/c", &third, &[]));

    fx.with_free(ROOMY);
    let made = fx.update(&hand);
    assert!(matches!(made, RunOutcome::Published { .. }), "{made:?}");
    assert_eq!(fx.served("plain/b"), next);
    assert!(!fx.has_row(A, &first, &[]) && fx.has_row("plain/c", &third, &[]));
    assert!(!fx.pass(&mut worker, &hand, now + PASS_EVERY));
    assert!(!fx.has_row(A, &first, &[]) && fx.has_row("plain/c", &third, &[]));
}

/// What an ended daemon has staged goes, though a push waits for room.
#[test]
fn a_sweep_is_published_below_the_floor_while_a_push_waits() {
    let _log = log_sink::shared();
    let t = tempfile::tempdir().unwrap();
    let root = t.path();
    let (a, first) = remote(root, "a", &[]);
    let (b, second) = remote(root, "b", &[]);
    let store = root.join("store");
    file_index(&store, A, &first, "tool");
    let mut fx = Fx::new(root, &[("a", &a), ("b", &b)], &scip(root));
    fx.sync();
    let now = Instant::now();
    {
        let publisher = start(&fx.cfg.index_dir());
        let hand = Hand::new(&publisher);
        let mut worker = fx.worker(&hand);
        fx.update(&hand);
        assert!(fx.pass(&mut worker, &hand, now));
        file_index(&store, "plain/b", &second, "other");
        assert!(worker.prepare(now + PASS_EVERY));
    }
    assert_eq!(staged(&fx).len(), 1);
    std::fs::remove_dir_all(filed(&store, "plain/b", &second)).unwrap();
    let next = b.commit(Some(&second), &[&[FILES], MORE].concat());
    b.set_ref("refs/heads/main", &next);
    fx.sync();

    fx.below_the_floor();
    let publisher = start(&fx.cfg.index_dir());
    let hand = Hand::new(&publisher);
    let mut worker = fx.worker(&hand);
    let before = generation(&fx);
    assert!(worker.prepare(now));
    let made = fx.update(&hand);
    worker.settle(Some(now));
    assert!(matches!(made, RunOutcome::DiskFloor { .. }), "{made:?}");
    assert_eq!(staged(&fx), [""; 0]);
    assert_eq!(generation(&fx), before + 1);
    assert_eq!(fx.served("plain/b"), second);
    assert!(fx.has_row(A, &first, &[]));

    fx.with_free(ROOMY);
    let made = fx.update(&hand);
    assert!(matches!(made, RunOutcome::Published { .. }), "{made:?}");
    assert_eq!(fx.served("plain/b"), next);
    assert!(fx.has_row(A, &first, &[]));
    assert!(!fx.pass(&mut worker, &hand, now + PASS_EVERY));
}

/// One repository is withdrawn and another has a file that waits, with a push
/// that waits too and without. The file is asked for again by the next pass, and
/// is not made anew.
#[test]
fn a_withdrawal_is_not_delayed_by_another_repositorys_addition_below_the_floor() {
    let _log = log_sink::alone();
    for with_push in [false, true] {
        let t = tempfile::tempdir().unwrap();
        let root = t.path();
        let (a, first) = remote(root, "a", &[]);
        let (b, second) = remote(root, "b", &[]);
        let (c, third) = remote(root, "c", &[]);
        let store = root.join("store");
        file_index(&store, A, &first, "tool");
        let mut fx = Fx::new(root, &[("a", &a), ("b", &b), ("c", &c)], &scip(root));
        fx.sync();
        let publisher = start(&fx.cfg.index_dir());
        let hand = Hand::new(&publisher);
        let mut worker = fx.worker(&hand);
        let mut now = Instant::now();
        fx.update(&hand);
        assert!(fx.pass(&mut worker, &hand, now));

        fx.below_the_floor();
        if with_push {
            let next = c.commit(Some(&third), &[&[FILES], MORE].concat());
            c.set_ref("refs/heads/main", &next);
            fx.sync();
        }
        file_index(&store, "plain/b", &second, "other");
        std::fs::remove_file(filed(&store, A, &first).join("index.json")).unwrap();
        let before = generation(&fx);
        // It only adds: nothing is written for it, and it is handed back.
        now += PASS_EVERY;
        let (asks, told) = events(|| fx.pass(&mut worker, &hand, now));
        assert!(asks);
        let is_refused = |e: &serde_json::Value| e["reason"] == "no update: the disk floor";
        assert!(told.iter().any(is_refused), "{told:?}");
        assert_eq!(generation(&fx), before);
        assert_eq!(staged(&fx).len(), 1);

        now += PASS_EVERY;
        let (asks, told) = events(|| fx.pass(&mut worker, &hand, now));
        assert!(asks);
        assert_eq!(generation(&fx), before + 1);
        assert!(!fx.has_row(A, &first, &[]));
        assert!(!fx.has_row("plain/b", &second, &[]));
        assert_eq!(staged(&fx).len(), 1);
        let is_left = |e: &serde_json::Value| {
            e["repository"] == "plain/b" && e["reason"] == "left out: the disk floor"
        };
        assert!(told.iter().any(is_left), "{told:?}");
        // One was refused, and one was published without what it would add.
        let below = "lf_scip_publishes_total{result=\"below_floor\"} 2";
        let text = metrics(&hand);
        assert!(has_line(&text, below), "{text}");

        fx.with_free(ROOMY);
        let made = fx.update(&hand);
        assert_eq!(matches!(made, RunOutcome::Published { .. }), with_push);
        assert!(!fx.has_row("plain/b", &second, &[]));
        now += PASS_EVERY;
        let (asks, told) = events(|| fx.pass(&mut worker, &hand, now));
        assert!(asks);
        assert!(
            told.iter().all(|e| e["event"] != "scip_prepared"),
            "{told:?}"
        );
        assert!(fx.has_row("plain/b", &second, &[]));
        assert!(!fx.has_row(A, &first, &[]));
        assert_eq!(staged(&fx), [""; 0]);
    }
}

/// What an ended daemon has staged, and that nothing asks for.
#[test]
fn a_sweep_is_published_below_the_disk_floor() {
    let _log = log_sink::shared();
    let t = tempfile::tempdir().unwrap();
    let root = t.path();
    let (a, first) = remote(root, "a", &[]);
    let (b, second) = remote(root, "b", &[]);
    let store = root.join("store");
    file_index(&store, A, &first, "tool");
    let mut fx = Fx::new(root, &[("a", &a), ("b", &b)], &scip(root));
    fx.sync();
    let now = Instant::now();
    {
        let publisher = start(&fx.cfg.index_dir());
        let hand = Hand::new(&publisher);
        let mut worker = fx.worker(&hand);
        fx.update(&hand);
        assert!(fx.pass(&mut worker, &hand, now));
        file_index(&store, "plain/b", &second, "tool");
        assert!(worker.prepare(now + PASS_EVERY));
    }
    assert_eq!(staged(&fx).len(), 1);
    std::fs::remove_dir_all(filed(&store, "plain/b", &second)).unwrap();

    fx.below_the_floor();
    let publisher = start(&fx.cfg.index_dir());
    let hand = Hand::new(&publisher);
    let mut worker = fx.worker(&hand);
    assert!(fx.pass(&mut worker, &hand, now));
    assert_eq!(staged(&fx), [""; 0]);
    assert!(fx.has_row(A, &first, &[]));
}

/// The first daemon ends after it has staged a file and before it is published.
/// The commit has another index by the next start, so nothing asks for the file.
#[test]
fn a_restart_keeps_rows_and_sweeps_leftovers() {
    let _log = log_sink::shared();
    let t = tempfile::tempdir().unwrap();
    let root = t.path();
    let (a, first) = remote(root, "a", &[]);
    let (b, second) = remote(root, "b", &[]);
    let store = root.join("store");
    file_index(&store, A, &first, "tool");
    let mut fx = Fx::new(root, &[("a", &a), ("b", &b)], &scip(root));
    fx.sync();
    let now = Instant::now();
    {
        let publisher = start(&fx.cfg.index_dir());
        let hand = Hand::new(&publisher);
        let mut worker = fx.worker(&hand);
        fx.update(&hand);
        assert!(fx.pass(&mut worker, &hand, now));
        file_index(&store, "plain/b", &second, "tool");
        assert!(worker.prepare(now + PASS_EVERY));
    }
    assert_eq!(staged(&fx).len(), 1);
    std::fs::remove_dir_all(filed(&store, "plain/b", &second)).unwrap();

    let publisher = start(&fx.cfg.index_dir());
    let hand = Hand::new(&publisher);
    // A push before the first pass.
    let next = b.commit(Some(&second), &[&[FILES], MORE].concat());
    b.set_ref("refs/heads/main", &next);
    fx.sync();
    assert!(matches!(fx.update(&hand), RunOutcome::Published { .. }));
    assert!(fx.has_row(A, &first, &[]));
    assert_eq!(staged(&fx).len(), 1);
    let mut worker = fx.worker(&hand);
    assert!(fx.pass(&mut worker, &hand, now));
    assert!(fx.has_row(A, &first, &[]));
    assert_eq!(staged(&fx), [""; 0]);
    // And then all is in order.
    assert!(!fx.pass(&mut worker, &hand, now + PASS_EVERY));
}

/// Names, fields and nothing twice in a row.
#[test]
fn the_operator_is_told_of_each_commit() {
    let _log = log_sink::alone();
    let t = tempfile::tempdir().unwrap();
    let root = t.path();
    let (a, first) = remote(root, "a", &[]);
    let (b, second) = remote(root, "b", &[]);
    let store = root.join("store");
    file_index(&store, A, &first, "tool");
    file_index(&store, "plain/b", &second, "tool");
    std::fs::write(filed(&store, "plain/b", &second).join("x.scip"), b"short").unwrap();
    let mut fx = Fx::new(root, &[("a", &a), ("b", &b)], &scip(root));
    fx.sync();
    let publisher = start(&fx.cfg.index_dir());
    let hand = Hand::new(&publisher);
    let mut worker = fx.worker(&hand);
    let now = Instant::now();
    fx.update(&hand);
    let (_, told) = events(|| fx.pass(&mut worker, &hand, now));
    assert_eq!(told.len(), 2, "{told:?}");
    let by_name = |name: &str| told.iter().find(|e| e["event"] == name).unwrap();
    let prepared = by_name("scip_prepared");
    assert_eq!(prepared["level"], "info");
    assert_eq!(
        (&prepared["repository"], &prepared["commit"]),
        (&A.into(), &first.into())
    );
    assert!(prepared["file"].as_str().unwrap().ends_with(".lfprep"));
    let refused = by_name("scip_refused");
    assert_eq!(refused["repository"], "plain/b");
    assert_eq!(refused["commit"], *second);
    assert!(refused["reason"].as_str().unwrap().contains("NotWhole"));

    let (_, told) = events(|| fx.pass(&mut worker, &hand, now + PASS_EVERY));
    assert_eq!(told, [serde_json::Value::Null; 0]);
    std::fs::remove_file(store.join(".lanternfish-store")).unwrap();
    let (_, told) = events(|| fx.pass(&mut worker, &hand, now + PASS_EVERY * 2));
    assert_eq!(told.len(), 1, "{told:?}");
    assert_eq!(told[0]["event"], "scip_store_unavailable");
}

/// The loop of the index role, with the worker's thread beside it.
#[test]
fn the_index_role_runs_the_worker() {
    let _log = log_sink::shared();
    let t = tempfile::tempdir().unwrap();
    let root = t.path();
    let (a, main) = remote(root, "a", &[]);
    file_index(&root.join("store"), A, &main, "tool");
    let mut fx = Fx::new(root, &[("a", &a)], &scip(root));
    fx.sync();
    let wake = Arc::new(Wake::default());
    let role = index_loop(&fx.cfg, &wake);
    let is_done = AtomicBool::new(false);
    common::eventually(Duration::from_secs(60), "a row", || {
        let has_record = read_record(&fx.cfg.index_dir()).ok().flatten().is_some();
        (has_record && fx.has_row(A, &main, &[])).then(|| is_done.store(true, Ordering::SeqCst))
    });
    wake.stop();
    role.join().unwrap().unwrap();
    assert!(is_done.into_inner());
    assert!(fx.has_row(A, &main, &[]));
}

/// A daemon that starts below the floor with a push that waits: no run of it
/// finds the index in order, and its worker begins all the same.
#[test]
fn the_worker_begins_below_the_floor_while_a_push_waits() {
    let _log = log_sink::shared();
    let t = tempfile::tempdir().unwrap();
    let root = t.path();
    let (a, first) = remote(root, "a", &[]);
    let store = root.join("store");
    file_index(&store, A, &first, "tool");
    let mut fx = Fx::new(root, &[("a", &a)], &scip(root));
    fx.sync();
    {
        let publisher = start(&fx.cfg.index_dir());
        let hand = Hand::new(&publisher);
        fx.update(&hand);
        assert!(fx.worker(&hand).prepare(Instant::now()));
    }
    assert_eq!(staged(&fx).len(), 1);
    std::fs::remove_file(filed(&store, A, &first).join("index.json")).unwrap();
    let next = a.commit(Some(&first), &[&[FILES], MORE].concat());
    a.set_ref("refs/heads/main", &next);
    fx.sync();

    let wake = Arc::new(Wake::default());
    let role = index_loop_above(u64::MAX, &fx.cfg, &wake);
    common::eventually(Duration::from_secs(60), "a sweep", || {
        staged(&fx).is_empty().then_some(())
    });
    wake.stop();
    role.join().unwrap().unwrap();
    assert_eq!(fx.served(A), first);
}

// ------------------------------------------------------ the operator's view

/// A daemon that serves, as its operator listener sees it.
struct Seen(Option<ScipStatus>);

impl OpsSource for Seen {
    fn serving_generation(&self) -> Option<u64> {
        Some(1)
    }
    fn store_ok(&self) -> bool {
        true
    }
    fn perm_stats(&self) -> (u64, u64, u64) {
        (0, 0, 0)
    }
    fn refresh_failing_s(&self) -> Option<u64> {
        None
    }
    fn index_status(&self) -> Option<ops::IndexStatus> {
        Some(ops::IndexStatus::default())
    }
    fn scip_status(&self) -> Option<ScipStatus> {
        self.0.clone()
    }
}

const OPS_TOKEN: &str = "ops-token-scip-0123456789abcdef0123";

/// What the operator listener answers on `path`, with or without a token set and
/// sent.
fn operator(scip: Option<ScipStatus>, path: &str, token: Option<&str>) -> (u16, String) {
    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(1)
        .enable_all()
        .build()
        .unwrap();
    let loopback = std::net::Ipv4Addr::LOCALHOST.into();
    let app = ops::router(Arc::new(Seen(scip)), token, Some(loopback));
    let listener = rt.block_on(tokio::net::TcpListener::bind("127.0.0.1:0"));
    let listener = listener.unwrap();
    let addr = listener.local_addr().unwrap().to_string();
    rt.spawn(async move { axum::serve(listener, app).await });
    let (status, body) = common::request(&addr, "GET", path, token, b"");
    (status, String::from_utf8(body).unwrap())
}

/// The metrics of `hand`'s worker and publishes, as an operator with the token
/// reads them.
fn metrics(hand: &Hand<'_>) -> String {
    let (status, text) = operator(Some(hand.status()), "/metrics", Some(OPS_TOKEN));
    assert_eq!(status, 200);
    text
}

/// Whether `text` has this line.
fn has_line(text: &str, line: &str) -> bool {
    text.lines().any(|l| l == line)
}

/// One repository with a prepared index and one whose index is refused.
#[test]
fn scip_metrics_name_no_repository() {
    let _log = log_sink::shared();
    let t = tempfile::tempdir().unwrap();
    let root = t.path();
    let (a, first) = remote(root, "quokka", &[]);
    let (b, second) = remote(root, "wombat", &[]);
    let store = root.join("store");
    let (good, bad) = (index("tool"), b"numbat".to_vec());
    file_bytes(&store, "plain/quokka", &first, "bilby.scip", &good);
    file_bytes(&store, "plain/wombat", &second, "potoroo.scip", &bad);
    let mut fx = Fx::new(root, &[("quokka", &a), ("wombat", &b)], &scip(root));
    fx.sync();
    let publisher = start(&fx.cfg.index_dir());
    let hand = Hand::new(&publisher);
    let mut worker = fx.worker(&hand);
    fx.update(&hand);
    assert!(fx.pass(&mut worker, &hand, Instant::now()));
    assert!(fx.has_row("plain/quokka", &first, &[]));

    let text = metrics(&hand);
    for line in [
        "lf_scip_available 1",
        "lf_scip_store_up 1",
        "lf_scip_commits{state=\"served\"} 1",
        "lf_scip_commits{state=\"waiting\"} 0",
        "lf_scip_commits{state=\"refused\"} 1",
        "lf_scip_commits{state=\"set_aside\"} 0",
        "lf_scip_commits{state=\"kept_unlisted\"} 0",
        "lf_scip_refused_total{reason=\"not_an_index\"} 1",
        "lf_scip_refused_total{reason=\"other\"} 0",
        "lf_scip_passes_total{result=\"complete\"} 1",
        "lf_scip_passes_total{result=\"ended_early\"} 0",
        "lf_scip_passes_total{result=\"skipped\"} 0",
        // The first build, which had nothing to write, and the table.
        "lf_scip_publishes_total{result=\"written\"} 2",
        "lf_scip_publishes_total{result=\"not_written\"} 0",
        "lf_scip_publishes_total{result=\"refused_older\"} 0",
        "lf_scip_publishes_total{result=\"below_floor\"} 0",
    ] {
        assert!(has_line(&text, line), "{line}: {text}");
    }
    let row = std::fs::read_dir(fx.cfg.index_dir().join("segments")).unwrap();
    let files = row.flat_map(|dir| std::fs::read_dir(dir.unwrap().path()).unwrap());
    let files = files.map(|e| e.unwrap().file_name().into_string().unwrap());
    let prepared: Vec<_> = files.filter(|n| n.ends_with(".lfprep")).collect();
    assert_eq!(prepared.len(), 1);
    let (good, bad) = (sha256(&good), sha256(&bad));
    let stem = prepared[0].strip_suffix(".lfprep").unwrap();
    let id = ["quokka", "wombat", "plain", &first, &second];
    let files = ["a.go", "bilby", "potoroo", "lfprep", stem, &good, &bad];
    for name in id.into_iter().chain(files) {
        assert!(!text.contains(name), "{name}: {text}");
    }
}

fn commits(text: &str, state: &str, n: u64) {
    let line = format!("lf_scip_commits{{state=\"{state}\"}} {n}");
    assert!(has_line(text, &line), "{line}: {text}");
}

/// Without a store there is no series, and without a token there is none either:
/// whoever is on the machine reads that listener.
#[test]
fn scip_series_need_a_store_and_a_token() {
    let _log = log_sink::shared();
    let on = || Some(ScipStatus::default());
    for (scip, token, is_shown) in [
        (None, Some(OPS_TOKEN), false),
        (None, None, false),
        (on(), None, false),
        (on(), Some(OPS_TOKEN), true),
    ] {
        let (status, text) = operator(scip.clone(), "/metrics", token);
        assert_eq!(status, 200);
        assert_eq!(text.contains("scip"), is_shown, "{text}");
        let (status, text) = operator(scip.clone(), "/readyz", token);
        let ready: serde_json::Value = serde_json::from_str(&text).unwrap();
        assert_eq!((status, &ready["ready"]), (200, &true.into()));
        let state = if scip.is_some() { "on" } else { "off" };
        assert_eq!(ready["index"]["scip"], state);
    }
}

/// No link can be made, so the update for the request writes no table. The
/// document says what is configured, and the counters say the rest.
#[test]
fn readyz_is_ready_with_scip_not_written() {
    let _log = log_sink::shared();
    let t = tempfile::tempdir().unwrap();
    let root = t.path();
    let (a, main) = remote(root, "a", &[]);
    file_index(&root.join("store"), A, &main, "tool");
    let mut fx = Fx::new(root, &[("a", &a)], &scip(root));
    fx.sync();
    let (publisher, event) = Publisher::start_linking_with_for_test(&fx.cfg.index_dir(), link);
    assert!(event.is_none());
    let hand = Hand::new(&publisher);
    let mut worker = fx.worker(&hand);
    let now = Instant::now();
    fx.update(&hand);
    let before = operator(Some(hand.status()), "/readyz", None);
    NO_LINKS.set(true);
    assert!(fx.pass(&mut worker, &hand, now));
    let text = metrics(&hand);
    assert!(has_line(&text, "lf_scip_available 0"), "{text}");
    let not_written = "lf_scip_publishes_total{result=\"not_written\"} 1";
    assert!(has_line(&text, not_written), "{text}");
    commits(&text, "waiting", 1);

    let (status, body) = operator(Some(hand.status()), "/readyz", None);
    let ready: serde_json::Value = serde_json::from_str(&body).unwrap();
    assert_eq!((status, &ready["ready"]), (200, &true.into()));
    assert_eq!(ready["index"]["scip"], "on");
    // Nothing in it moves with precise data.
    assert_eq!((status, body), before);

    NO_LINKS.set(false);
    assert!(fx.pass(&mut worker, &hand, now + REPAIR_FIRST));
    let text = metrics(&hand);
    assert!(has_line(&text, "lf_scip_available 1"), "{text}");
    commits(&text, "served", 1);
}

/// The value of each label of the series, with the series' name.
fn labels(text: &str) -> Vec<String> {
    let series = text.lines().filter(|l| l.starts_with("lf_scip_"));
    let named = series.map(|l| l.rsplit_once(' ').unwrap().0.to_string());
    named.collect()
}

/// The names in a store are whatever someone has filed there, and errors have
/// them.
#[test]
fn a_refusal_reason_from_the_store_cannot_become_a_label() {
    let _log = log_sink::alone();
    let t = tempfile::tempdir().unwrap();
    let root = t.path();
    let (a, first) = remote(root, "a", &[]);
    let (b, second) = remote(root, "b", &[]);
    let store = root.join("store");
    let hostile = "x\"} 7\nlf_scip_available{y=\"z.scip";
    file_index(&store, A, &first, "tool");
    file_index(&store, "plain/b", &second, "tool");
    let mut fx = Fx::new(root, &[("a", &a), ("b", &b)], &scip(root));
    fx.sync();
    let publisher = start(&fx.cfg.index_dir());
    let hand = Hand::new(&publisher);
    let mut worker = fx.worker(&hand);
    let mut now = Instant::now();
    fx.update(&hand);
    assert!(fx.pass(&mut worker, &hand, now));
    let usual = labels(&metrics(&hand));

    // As an index that is refused by its name and one that is refused by what a
    // manifest says of it.
    file_bytes(&store, A, &first, hostile, b"no index");
    file_bytes(&store, "plain/b", &second, "y.scip", b"no index");
    let manifest = filed(&store, "plain/b", &second).join("index.json");
    let text = std::fs::read_to_string(&manifest).unwrap();
    let text = text.replace("\"root\":\"\"", &format!("{hostile:?}:{hostile:?}"));
    std::fs::write(&manifest, text).unwrap();
    now += PASS_EVERY;
    let (_, told) = events(|| fx.pass(&mut worker, &hand, now));
    assert!(
        told.iter().any(|e| e["event"] == "scip_refused"),
        "{told:?}"
    );
    let text = metrics(&hand);
    assert_eq!(labels(&text), usual);
    let is_word = |s: &str| s.bytes().all(|b| b == b'_' || b.is_ascii_lowercase());
    for name in labels(&text) {
        let Some((family, label)) = name.split_once('{') else {
            assert!(is_word(&name), "{name}");
            continue;
        };
        let (label, value) = label
            .strip_suffix("\"}")
            .unwrap()
            .split_once("=\"")
            .unwrap();
        assert!([family, label, value].iter().all(|s| is_word(s)), "{name}");
    }
    let refused = text
        .lines()
        .filter(|l| l.starts_with("lf_scip_refused_total{"));
    let refused = refused.map(|l| l.rsplit_once(' ').unwrap().1.parse::<u64>().unwrap());
    assert!(refused.sum::<u64>() >= 2, "{text}");
}

/// A pass counts a reason of a commit once for as long as it lasts, and a store
/// that is gone changes nothing of what is known.
#[test]
fn the_counters_follow_the_store() {
    let _log = log_sink::shared();
    let t = tempfile::tempdir().unwrap();
    let root = t.path();
    let (a, first) = remote(root, "a", &[]);
    let (b, second) = remote(root, "b", &[]);
    let (c, _) = remote(root, "c", &[]);
    let twice = c.commit(None, &[FILES, ("a.go", "other")]);
    c.set_ref("refs/heads/main", &twice);
    let store = root.join("store");
    file_index(&store, A, &first, "tool");
    file_index(&store, "plain/b", &second, "tool");
    std::fs::write(filed(&store, "plain/b", &second).join("x.scip"), b"short").unwrap();
    let extra = format!("{}[sync]\nfsck_objects = false\n", scip(root));
    let mut fx = Fx::new(root, &[("a", &a), ("b", &b), ("c", &c)], &extra);
    fx.sync();
    let publisher = start(&fx.cfg.index_dir());
    let hand = Hand::new(&publisher);
    // Nothing is known before the first pass.
    let text = metrics(&hand);
    assert!(has_line(&text, "lf_scip_available 1"), "{text}");
    for name in ["lf_scip_store_up", "lf_scip_commits"] {
        assert!(!text.contains(name), "{text}");
    }
    let mut worker = fx.worker(&hand);
    let mut now = Instant::now();
    // There is no generation yet.
    assert!(!worker.prepare(now));
    fx.update(&hand);
    for _ in 0..3 {
        now += PASS_EVERY;
        fx.pass(&mut worker, &hand, now);
        let text = metrics(&hand);
        for (state, n) in [("served", 1), ("waiting", 1), ("kept_unlisted", 1)] {
            commits(&text, state, n);
        }
        for line in ["{reason=\"not_ready\"} 1", "{reason=\"unlisted\"} 1"] {
            let line = format!("lf_scip_refused_total{line}");
            assert!(has_line(&text, &line), "{line}: {text}");
        }
    }
    std::fs::remove_file(store.join(".lanternfish-store")).unwrap();
    now += PASS_EVERY;
    assert!(!fx.pass(&mut worker, &hand, now));
    let text = metrics(&hand);
    for line in [
        "lf_scip_store_up 0",
        "lf_scip_available 1",
        "lf_scip_passes_total{result=\"complete\"} 3",
        "lf_scip_passes_total{result=\"ended_early\"} 1",
        "lf_scip_passes_total{result=\"skipped\"} 1",
    ] {
        assert!(has_line(&text, line), "{line}: {text}");
    }
    commits(&text, "served", 1);

    // It is back.
    std::fs::write(store.join(".lanternfish-store"), b"").unwrap();
    now += PASS_EVERY;
    fx.pass(&mut worker, &hand, now);
    assert!(has_line(&metrics(&hand), "lf_scip_store_up 1"));
}

/// A daemon that starts with a generation and whose runs all fail, for want of a
/// parser and by an error: its worker begins all the same. Without a generation
/// there is nothing for it to look at.
#[test]
fn the_worker_begins_though_every_run_fails() {
    let _log = log_sink::shared();
    let t = tempfile::tempdir().unwrap();
    let root = t.path();
    let (a, first) = remote(root, "a", &[]);
    file_index(&root.join("store"), A, &first, "tool");
    let mut fx = Fx::new(root, &[("a", &a)], &scip(root));
    fx.sync();
    let publisher = start(&fx.cfg.index_dir());
    let hand = Hand::new(&publisher);
    fx.with_free(0);
    let made = fx.update(&hand);
    assert!(matches!(made, RunOutcome::DiskFloor { .. }), "{made:?}");
    assert!(!hand.serves_for_test());

    fx.ix = indexer(&fx.cfg);
    fx.update(&hand);
    let next = a.commit(Some(&first), &[&[FILES], MORE].concat());
    a.set_ref("refs/heads/main", &next);
    fx.sync();
    let hand = Hand::new(&publisher);
    let command = WorkerCommand {
        program: root.join("no-parser"),
        args: Vec::new(),
    };
    fx.ix.cfg.nav.as_mut().unwrap().backend = ParseBackend::Worker(WorkerConfig::new(command));
    let made = fx.update(&hand);
    assert!(matches!(made, RunOutcome::NavInfra { .. }), "{made:?}");
    assert!(hand.serves_for_test());
    assert!(fx.worker(&hand).prepare(Instant::now()));

    let hand = Hand::new(&publisher);
    let copies = fx.cfg.index_dir().join("manifests");
    std::fs::rename(&copies, root.join("manifests")).unwrap();
    assert!(fx.ix.run_with(&fx.store, Some(&hand)).is_err());
    assert!(hand.serves_for_test());
}

/// The bytes that the served overlay has of its own: a prepared file is a link.
fn overlay_bytes(fx: &Fx) -> u64 {
    let dir = fx.cfg.index_dir();
    let rec = read_record(&dir).unwrap().unwrap();
    let files = std::fs::read_dir(dir.join(rec.overlay.unwrap().dir)).unwrap();
    let files = files.map(|e| e.unwrap());
    let own = files.filter(|e| !e.file_name().to_str().unwrap().ends_with(".lfprep"));
    own.map(|e| e.metadata().unwrap().len()).sum()
}

/// Below the floor a withdrawal is published only while another overlay like the
/// one that serves fits, with 64 MiB to spare. Else it waits for that.
#[test]
fn a_removal_waits_until_its_overlay_fits() {
    let _log = log_sink::alone();
    let t = tempfile::tempdir().unwrap();
    let root = t.path();
    let (a, first) = remote(root, "a", &[]);
    let store = root.join("store");
    file_index(&store, A, &first, "tool");
    let mut fx = Fx::new(root, &[("a", &a)], &scip(root));
    fx.sync();
    let publisher = start(&fx.cfg.index_dir());
    let hand = Hand::new(&publisher);
    let mut worker = fx.worker(&hand);
    let mut now = Instant::now();
    fx.update(&hand);
    assert!(fx.pass(&mut worker, &hand, now));
    let needed = overlay_bytes(&fx) + (64 << 20);
    let before = generation(&fx);

    fx.with_free(needed - 1);
    std::fs::remove_file(filed(&store, A, &first).join("index.json")).unwrap();
    now += PASS_EVERY;
    assert!(!fx.pass(&mut worker, &hand, now));
    now += PASS_EVERY;
    let (asks, told) = events(|| fx.pass(&mut worker, &hand, now));
    assert!(asks);
    assert_eq!(generation(&fx), before);
    let is_refused = |e: &serde_json::Value| {
        let why = e["reason"].as_str().unwrap();
        e["event"] == "scip_not_written" && why.contains("no room for another overlay")
    };
    assert!(told.iter().any(is_refused), "{told:?}");
    let text = metrics(&hand);
    let below = "lf_scip_publishes_total{result=\"below_floor\"} 1";
    assert!(has_line(&text, below), "{text}");

    fx.with_free(needed);
    now += PASS_EVERY;
    assert!(fx.pass(&mut worker, &hand, now));
    assert_eq!(generation(&fx), before + 1);
    assert!(!fx.has_row(A, &first, &[]));
}

/// The request comes while a run is on its way that finds itself below the
/// floor, so that run does not hand it back. The next one has room: nothing is
/// left out of it, and the operator is told of no floor.
#[test]
fn a_run_with_room_leaves_out_nothing() {
    let _log = log_sink::alone();
    let t = tempfile::tempdir().unwrap();
    let root = t.path();
    let (a, first) = remote(root, "a", &[]);
    file_index(&root.join("store"), A, &first, "tool");
    let mut fx = Fx::new(root, &[("a", &a)], &scip(root));
    fx.sync();
    let publisher = start(&fx.cfg.index_dir());
    let hand = Hand::new(&publisher);
    fx.update(&hand);
    let settings = Settings::from_config(&fx.cfg, &fx.ix.cfg).unwrap();
    let settings = settings.unwrap();
    let (runs, is_running) = mpsc::channel();
    let (asked, is_asked) = mpsc::channel();
    let (published, is_published) = mpsc::channel();
    let at_run = Mutex::new(Some((runs, is_asked)));
    let mut icfg = fx.ix.cfg.clone();
    icfg.disk_floor_bytes = 1 << 30;
    let free = move |_: &Path| {
        if let Some((runs, is_asked)) = at_run.lock().unwrap().take() {
            runs.send(()).unwrap();
            is_asked.recv().unwrap();
        }
        Some((1 << 30) - 1)
    };
    fx.ix = Indexer::with_free_space(icfg, Box::new(free));
    let ((), told) = events(|| {
        std::thread::scope(|scope| {
            let hand = &hand;
            scope.spawn(move || {
                let (mut worker, now) = (Worker::new(settings, hand), Instant::now());
                is_running.recv().unwrap();
                assert!(worker.prepare(now));
                asked.send(()).unwrap();
                is_published.recv().unwrap();
                worker.settle(Some(now));
            });
            let made = fx.update(hand);
            assert!(matches!(made, RunOutcome::Unchanged { .. }), "{made:?}");
            fx.with_free(ROOMY);
            let made = fx.update(hand);
            assert!(matches!(made, RunOutcome::Published { .. }), "{made:?}");
            published.send(()).unwrap();
        });
    });
    assert!(fx.has_row(A, &first, &[]));
    let is_left = |e: &serde_json::Value| e["reason"] == "left out: the disk floor";
    assert!(!told.iter().any(is_left), "{told:?}");
}

/// Its file stays out of the index, and the operator is told why.
#[test]
fn a_commit_whose_name_is_taken_in_another_letter_case_has_no_row() {
    let _log = log_sink::alone();
    let t = tempfile::tempdir().unwrap();
    let root = t.path();
    let (a, first) = remote(root, "a", &[]);
    file_index(&root.join("store"), A, &first, "tool");
    let mut fx = Fx::new(root, &[("a", &a)], &scip(root));
    fx.sync();
    {
        let publisher = start(&fx.cfg.index_dir());
        let hand = Hand::new(&publisher);
        fx.update(&hand);
        assert!(fx.worker(&hand).prepare(Instant::now()));
    }
    let name = staged(&fx).pop().unwrap();
    let theirs = format!(
        "{}.lfprep",
        name.strip_suffix(".lfprep").unwrap().to_uppercase()
    );
    let staging = fx.cfg.index_dir().join(STAGING_DIR);
    std::fs::remove_file(staging.join(&name)).unwrap();
    std::fs::write(staging.join(&theirs), b"theirs").unwrap();
    let publisher = start(&fx.cfg.index_dir());
    let hand = Hand::new(&publisher);
    let mut worker = fx.worker(&hand);
    let (_, told) = events(|| fx.pass(&mut worker, &hand, Instant::now()));
    assert!(!fx.has_row(A, &first, &[]));
    assert_eq!(staged(&fx), [&*theirs]);
    assert_eq!(std::fs::read(staging.join(&theirs)).unwrap(), b"theirs");
    let is_told = |e: &serde_json::Value| {
        let why = e["reason"].as_str().unwrap();
        e["event"] == "scip_refused" && e["commit"] == *first && why.contains("letter case")
    };
    assert!(told.iter().any(is_told), "{told:?}");
    let text = metrics(&hand);
    commits(&text, "waiting", 1);
    let taken = "lf_scip_refused_total{reason=\"name_taken\"} 1";
    assert!(has_line(&text, taken), "{text}");
}

/// Every series, and every value of its label, has its line in the guide.
#[test]
fn the_guide_explains_every_label_value() {
    let _log = log_sink::shared();
    let guide = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../docs/operator-guide.md");
    let guide = std::fs::read_to_string(guide).unwrap();
    let t = tempfile::tempdir().unwrap();
    let root = t.path();
    let (a, _) = remote(root, "a", &[]);
    file_index(&root.join("store"), A, &"0".repeat(40), "tool");
    let mut fx = Fx::new(root, &[("a", &a)], &scip(root));
    fx.sync();
    let publisher = start(&fx.cfg.index_dir());
    let hand = Hand::new(&publisher);
    fx.update(&hand);
    fx.worker(&hand).prepare(Instant::now());
    let names = labels(&metrics(&hand));
    assert_eq!(names.len(), 2 + 5 + 13 + 3 + 4, "{names:?}");
    for name in names {
        let Some((family, label)) = name.split_once('{') else {
            assert!(guide.contains(&format!("\n| `{name}` | ")), "{name}");
            continue;
        };
        let (label, value) = label.split_once('=').unwrap();
        assert!(
            guide.contains(&format!("\n| `{family}{{{label}}}` | ")),
            "{name}"
        );
        let value = value.trim_matches(['"', '}']);
        assert!(guide.contains(&format!("\n| `{value}` | ")), "{name}");
    }
}
