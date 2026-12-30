//! The daemon half of precise navigation data: `[scip]`, the passes over the
//! index store, and the updates that publish what they came to
//! (`lanternfish_daemon::scip`), in process over `file://` fixture remotes.
//!
//! The clock is an argument of the worker's two steps, so nothing here sleeps
//! or measures time.

mod common;
mod log_sink;

use std::path::{Path, PathBuf};
use std::time::Instant;

use common::Remote;
use lanternfish_core::BlobKey;
use lanternfish_daemon::config::Config;
use lanternfish_daemon::identity::{self, NoResolver};
use lanternfish_daemon::indexer::{Indexer, IndexerConfig, RunOutcome};
use lanternfish_daemon::scip::{Hand, Settings, Worker};
use lanternfish_daemon::sync::{HostSync, inventory, plain_budget, plain_perm_sweep, revive};
use lanternfish_index::nav::NavBuild;
use lanternfish_index::scip::publish::Publisher;
use lanternfish_index::scip::table::{Opened, Table};
use lanternfish_index::scip::{Listing, View};
use lanternfish_index::snapshot::read_record;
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
    let (dir, bytes) = (filed(store, repo, commit), index(tool));
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(store.join(".lanternfish-store"), b"").unwrap();
    std::fs::write(dir.join("x.scip"), &bytes).unwrap();
    let sum = ring::digest::digest(&ring::digest::SHA256, &bytes);
    let sum: String = sum.as_ref().iter().map(|b| format!("{b:02x}")).collect();
    let listed =
        serde_json::json!([{"name": "x.scip", "bytes": bytes.len(), "sha256": sum, "root": ""}]);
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
    wake: lanternfish_daemon::indexer::Wake,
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
    fn pass(&mut self, worker: &mut Worker<'_>, hand: &Hand<'_>, now: Instant) -> bool {
        let asks = worker.prepare(now);
        if asks {
            let _ = self.update(hand);
            worker.settle(now);
        }
        asks
    }

    fn worker<'p>(&self, hand: &'p Hand<'p>) -> Worker<'p> {
        let settings = Settings::from_config(&self.cfg, 0).unwrap().unwrap();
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
    let sum = ring::digest::digest(
        &ring::digest::SHA1_FOR_LEGACY_USE_ONLY,
        object.as_bytes(),
    );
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
