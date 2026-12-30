//! The daemon half of syntactic navigation (docs/design/nav.md §5, §6.5,
//! §7.6, §9.4, §18.5; fixture-verified only), in process over `file://`
//! fixture remotes:
//!
//! - `[index.nav]`: off by default, validated, and mapped onto the
//!   indexer's nav build (this executable's `__nav-worker`) and onto the
//!   served toolset;
//! - the `NavUnavailable` compaction policy, pure and wired: a first build
//!   whose pool cannot start publishes without nav, the re-enable waits
//!   for a pool that starts, and then turns nav on at an unchanged
//!   manifest;
//! - nav turns on only at a re-enable slot (§18.6): never in a run a ref
//!   change triggered, by the `NavUnavailable` or a ratio compaction; a
//!   slot run compacts the served manifest and publishes no update; the
//!   slot wakes the loop by itself;
//! - an update of a nav generation with a pool that cannot start publishes
//!   nothing (`RunOutcome::NavInfra`) and the next cycle publishes;
//! - `nav.lfnav` is never a compaction input;
//! - the daemon binary is a working nav worker.
//!
//! The end-to-end path through the binary (config → indexer → serve) is
//! `pipeline_bin.rs::nav_end_to_end`.

mod common;

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use common::Remote;
use lanternfish_daemon::config::Config;
use lanternfish_daemon::identity::{self, NoResolver};
use lanternfish_daemon::indexer::{
    CompactInputs, CompactPolicy, CompactReason, Indexer, IndexerConfig, RunKind, RunOutcome,
    Trigger, Wake, WakeState, nav_build, next_slot, should_compact, trigger,
};
use lanternfish_daemon::sync::{HostSync, inventory, plain_budget, plain_perm_sweep, revive};
use lanternfish_index::nav::{NAV_FILE, NavBuild, NavView};
use lanternfish_index::scip::prepared::file_name;
use lanternfish_index::scip::table::TABLE_FILE;
use lanternfish_index::snapshot::{self, CURRENT_FILE};
use lanternfish_nav::{ParseBackend, WorkerCommand, WorkerConfig};
use lanternfish_scm::driver::SyncLoop;
use lanternfish_scm::gitx::{GitCred, GitOptions};
use lanternfish_scm::model::UnixMillis;
use lanternfish_scm::reconcile::Reconciler;
use lanternfish_scm::schedule::Scheduler;
use lanternfish_scm::store::{Sinks, Store};

// ------------------------------------------------------------- fixtures

fn test_git(root: &Path) -> GitOptions {
    let mut o = GitOptions::new(root.join("tmp"));
    o.extra_config.push("protocol.file.allow=always".into());
    o
}

/// A config over plain-git `repos` (parsed, not validated: `file://` is
/// refused by validation), with `extra` appended.
fn config(root: &Path, repos: &[(&str, &str)], extra: &str) -> Config {
    let mut t = format!(
        r#"
data_dir = "{data}"
[serve]
listen = "127.0.0.1:0"
[auth]
mode = "static"
static_tokens = "/nonexistent"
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
    for (path, url) in repos {
        t.push_str(&format!(
            "[[host.repo]]\npath = \"{path}\"\nurl = \"{url}\"\n"
        ));
    }
    t.push_str(extra);
    Config::parse(&t).unwrap()
}

struct Fx {
    cfg: Config,
    hs: HostSync,
    store: Store,
    ix: Indexer,
    wake: lanternfish_daemon::indexer::Wake,
}

impl Fx {
    fn new(root: &Path, repos: &[(&str, &str)], nav: Option<NavBuild>) -> Fx {
        let cfg = config(root, repos, "");
        std::fs::create_dir_all(&cfg.data_dir).unwrap();
        let hs = HostSync::plain(&cfg, &cfg.hosts[0], test_git(root)).unwrap();
        let mut store = Store::open(&cfg.store_path()).unwrap();
        identity::apply(&mut store, &cfg, &NoResolver, UnixMillis::now()).unwrap();
        let mut icfg = IndexerConfig::from_config(&cfg);
        icfg.disk_floor_bytes = 0;
        icfg.nav = nav;
        let ix = Indexer::with_free_space(icfg, Box::new(|_| Some(u64::MAX)));
        Fx {
            cfg,
            hs,
            store,
            ix,
            wake: Default::default(),
        }
    }

    /// Reconcile every repo once and sweep permissions.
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

    fn index(&mut self) -> RunOutcome {
        self.ix.run_once(&self.store).unwrap()
    }

    fn dir(&self) -> PathBuf {
        self.cfg.index_dir()
    }

    /// Whether the served generation is nav-available under `scheme`.
    fn nav_available(&self, scheme: [u8; 32]) -> bool {
        let snap = lanternfish_index::Snapshot::open(&self.dir(), None).unwrap();
        NavView::open(snap.as_generation(), scheme)
            .unwrap()
            .available()
    }

    fn current(&self) -> Vec<u8> {
        std::fs::read(self.dir().join(CURRENT_FILE)).unwrap()
    }
}

/// One fixture remote `a` with `x.go` on main.
fn remote(root: &Path) -> (Remote, String, String) {
    let a = Remote::init(&root.join("remotes/a.git"));
    let ua = format!("file://{}", a.dir.display());
    let c = a.commit(None, &[("x.go", "package x\nfunc lftNavX() {}\n")]);
    a.set_ref("refs/heads/main", &c);
    (a, ua, c)
}

fn broken() -> NavBuild {
    let mut w = WorkerConfig::new(WorkerCommand {
        program: PathBuf::from("/nonexistent/lanternfish-daemon"),
        args: vec!["__nav-worker".into()],
    });
    w.test_hook = None;
    NavBuild::new(ParseBackend::Worker(w))
}

/// The daemon binary as the nav worker (what `nav_build` names in a real
/// daemon, where `current_exe()` is this binary).
fn daemon_worker() -> NavBuild {
    let mut w = WorkerConfig::new(WorkerCommand {
        program: PathBuf::from(env!("CARGO_BIN_EXE_lanternfish-daemon")),
        args: vec!["__nav-worker".into()],
    });
    w.workers = 2;
    w.test_hook = None;
    NavBuild::new(ParseBackend::Worker(w))
}

// --------------------------------------------------------------- config

fn secret(dir: &Path) -> String {
    use std::os::unix::fs::PermissionsExt;
    let p = dir.join("tokens.json");
    std::fs::write(&p, "{\"tokens\":[]}").unwrap();
    std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o600)).unwrap();
    p.display().to_string()
}

/// A config that validates, with `nav` as the `[index.nav]` body (`None`:
/// no table).
fn valid(dir: &Path, nav: Option<&str>) -> String {
    let mut t = format!(
        r#"
data_dir = "{data}"
[serve]
listen = "127.0.0.1:0"
[auth]
mode = "static"
static_tokens = "{tokens}"
[[host]]
id = "local"
kind = "plain_git"
base_url = "file:///srv/git"
[[principal]]
id = "alice"
"#,
        data = dir.join("data").display(),
        tokens = secret(dir),
    );
    if let Some(n) = nav {
        t.push_str(&format!("[index.nav]\n{n}\n"));
    }
    t
}

fn check(text: &str) -> anyhow::Result<Config> {
    let c = Config::parse(text)?;
    c.validate()?;
    Ok(c)
}

/// `[index.nav]` (nav design §7.6, §10): off by default, the keys map onto
/// the nav build (the worker is this executable's `__nav-worker`, the
/// limits make the scheme), the served toolset follows `enabled`, and
/// out-of-range values are refused.
#[test]
fn index_nav_config_maps_onto_builder_and_toolset() {
    let d = tempfile::tempdir().unwrap();
    let names = |c: &Config| {
        lanternfish_daemon::run::build_toolset(c)
            .unwrap()
            .names()
            .into_iter()
            .map(String::from)
            .collect::<Vec<_>>()
    };
    let has_nav = |n: &[String]| n.iter().any(|t| t.starts_with("lf_nav_"));

    // Off: no table, or enabled = false whatever else is set.
    for nav in [None, Some("enabled = false\nworkers = 2\nmax_nesting = 9")] {
        let c = check(&valid(d.path(), nav)).unwrap();
        assert!(IndexerConfig::from_config(&c).nav.is_none(), "{nav:?}");
        assert!(!has_nav(&names(&c)), "{nav:?}");
    }

    // On, with every key.
    let c = check(&valid(
        d.path(),
        Some(
            "enabled = true\nworkers = 3\ntimeout_ms = 5000\nworker_memory_mb = 256\n\
             max_file_bytes = 524288\nmax_line_bytes = 4096\nmax_nesting = 512",
        ),
    ))
    .unwrap();
    let nb = IndexerConfig::from_config(&c).nav.expect("nav on");
    assert_eq!(nb.limits.max_file_bytes, 524_288);
    assert_eq!(nb.limits.max_line_bytes, 4096);
    assert_eq!(nb.limits.max_nesting, 512);
    assert_ne!(
        nb.scheme(),
        NavBuild::in_process().scheme(),
        "limits are in the scheme"
    );
    let ParseBackend::Worker(w) = &nb.backend else {
        panic!("{:?}", nb.backend)
    };
    assert_eq!(w.workers, 3);
    assert_eq!(w.backstop, Duration::from_millis(5000));
    assert_eq!(w.memory_bytes, 256 << 20);
    assert_eq!(
        w.cpu_secs,
        lanternfish_nav::supervisor::cpu_ceiling(w.backstop, w.recycle_after)
    );
    assert_eq!(w.command.program, std::env::current_exe().unwrap());
    assert_eq!(
        w.command.args,
        vec![std::ffi::OsString::from("__nav-worker")]
    );
    let n = names(&c);
    // The default arm lists the outline too (D47 item 1).
    assert!(
        n.ends_with(&[
            "lf_nav_definitions".to_string(),
            "lf_nav_references".to_string(),
            "lf_nav_outline".to_string()
        ]),
        "{n:?}"
    );
    // Defaults: the default limits' scheme (what `lanternfish-server --nav`
    // and `lanternfish index --nav` build and read).
    let c = check(&valid(d.path(), Some("enabled = true"))).unwrap();
    let nb = nav_build(c.index.as_ref().and_then(|i| i.nav.as_ref())).unwrap();
    assert_eq!(nb.scheme(), NavBuild::in_process().scheme());

    for (bad, needle) in [
        ("enabled = true\nworkers = 0", "index.nav.workers"),
        ("enabled = true\nworkers = 65", "index.nav.workers"),
        ("enabled = true\ntimeout_ms = 0", "must be > 0"),
        (
            "enabled = true\ntimeout_ms = 600001",
            "index.nav.timeout_ms",
        ),
        ("enabled = true\nworker_memory_mb = 0", "must be > 0"),
        ("enabled = true\nmax_file_bytes = 0", "must be > 0"),
        (
            "enabled = true\nmax_file_bytes = 67108865",
            "index.nav.max_file_bytes",
        ),
        ("enabled = true\nmax_line_bytes = 0", "must be > 0"),
        ("enabled = true\nmax_nesting = 0", "must be > 0"),
        ("enabled = true\nbogus = 1", "unknown field"),
    ] {
        let e = check(&valid(d.path(), Some(bad))).expect_err(bad);
        assert!(format!("{e:#}").contains(needle), "{bad}: {e:#}");
    }
}

// --------------------------------------------------------------- policy

/// `NavUnavailable` (nav design §6.5) fires even without an overlay, after
/// the ratio reasons, under the same `min_interval` and headroom gates;
/// with nav available nothing changes.
#[test]
fn nav_unavailable_compaction_policy() {
    let p = CompactPolicy {
        min_interval: Duration::from_secs(60),
        ..CompactPolicy::default()
    };
    let none = CompactInputs {
        base_docs: 100,
        overlay_docs: 0,
        base_bytes: 1000,
        overlay_bytes: 0,
        last_update: Some(Duration::from_secs(100)),
        last_full_build: Some(Duration::from_secs(10)),
        since_compact: Duration::from_secs(61),
        free_bytes: Some(10_000),
        floor_bytes: 100,
        nav_unavailable: false,
        unchecked_base: false,
        corrupt_seen: false,
    };
    assert_eq!(should_compact(&p, &none), None, "no overlay, nav fine");
    let nav = CompactInputs {
        nav_unavailable: true,
        unchecked_base: false,
        corrupt_seen: false,
        ..none
    };
    assert_eq!(
        should_compact(&p, &nav),
        Some(CompactReason::NavUnavailable),
        "no overlay: only the nav reason, never update_cost"
    );
    let y = CompactInputs {
        since_compact: Duration::from_secs(59),
        ..nav
    };
    assert_eq!(should_compact(&p, &y), None, "min_interval");
    let y = CompactInputs {
        free_bytes: Some(1100),
        ..nav
    };
    assert_eq!(should_compact(&p, &y), None, "headroom");
    let y = CompactInputs {
        free_bytes: None,
        ..nav
    };
    assert_eq!(should_compact(&p, &y), None, "unknown free space");
    // With an overlay the ratio reasons come first and are unchanged.
    let ov = CompactInputs {
        overlay_docs: 6,
        overlay_bytes: 50,
        last_update: Some(Duration::from_secs(1)),
        ..nav
    };
    assert_eq!(should_compact(&p, &ov), Some(CompactReason::OverlayDocs));
    let small = CompactInputs {
        overlay_docs: 1,
        ..ov
    };
    assert_eq!(
        should_compact(&p, &small),
        Some(CompactReason::NavUnavailable)
    );
    assert_eq!(
        should_compact(
            &p,
            &CompactInputs {
                nav_unavailable: false,
                ..small
            }
        ),
        None
    );
}

// ---------------------------------------------------------------- wired

/// A first build whose pool cannot start publishes without nav (nav §5).
/// The re-enable compaction then waits for a pool that starts: at an
/// unchanged manifest the run is `NavInfra` and nothing is written (no
/// rebuild of a nav-less base every `min_interval`). Once the pool starts
/// it compacts (`NavUnavailable`, no overlay needed) and nav is on; then
/// runs are `Unchanged` again. `min_interval` holds the re-enable.
#[test]
fn first_build_without_a_pool_then_the_nav_unavailable_compaction() {
    let d = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).unwrap();
    let root = d.path();
    let (_a, ua, _) = remote(root);
    let mut fx = Fx::new(root, &[("a", &ua)], Some(broken()));
    fx.sync();
    let out = fx.index();
    assert!(
        matches!(
            out,
            RunOutcome::Published {
                kind: RunKind::Built,
                ..
            }
        ),
        "{out:?}"
    );
    assert!(!fx.dir().join(NAV_FILE).exists());
    let scheme = NavBuild::in_process().scheme();
    assert!(!fx.nav_available(scheme));
    // The first build counts as a compaction for min_interval.
    assert!(
        matches!(fx.index(), RunOutcome::Unchanged { .. }),
        "min_interval holds the re-enable"
    );
    fx.ix.cfg.compact.min_interval = Duration::ZERO;
    // A failed slot sets the next one a resync period on.
    fx.ix.cfg.resync = Duration::from_millis(1);
    let before = fx.current();
    let out = fx.index();
    assert!(matches!(out, RunOutcome::NavInfra { .. }), "{out:?}");
    assert_eq!(fx.current(), before, "a nav-less rebuild was published");
    assert!(fx.ix.nav_reenable_at().is_some(), "the next slot is set");

    fx.ix.cfg.nav = Some(NavBuild::in_process());
    std::thread::sleep(Duration::from_millis(5));
    let out = fx.index();
    assert!(
        matches!(
            out,
            RunOutcome::Published {
                kind: RunKind::Compacted(CompactReason::NavUnavailable),
                ..
            }
        ),
        "{out:?}"
    );
    assert!(fx.nav_available(scheme));
    assert_eq!(fx.ix.nav_reenable_at(), None, "nav is on: no slot");
    assert!(
        matches!(fx.index(), RunOutcome::Unchanged { .. }),
        "nav on and available: nothing to do"
    );
}

/// Review finding (MEDIUM): nav must not turn on in a run a ref change
/// triggered, which may be a hidden-only one: the flip changes every
/// principal's provenance and tier, so its time would tell a non-reader
/// that a hidden ref changed (O20's reason for rejecting (b)). Here the
/// generation is nav-unavailable, the pool works, and `min_interval` has
/// passed, but the re-enable slot is an hour away:
///
/// - a slot whose pool cannot start, at a changed manifest, publishes
///   nothing and is reported (`NavInfra`), never swallowed (LOW finding);
/// - the update of the next run publishes without nav;
/// - a ratio compaction (`OverlayDocs`) of that run builds no nav either;
/// - the slot is still the one set from the failed slot, not moved by
///   these runs.
#[test]
fn a_ref_change_never_turns_nav_on_outside_a_slot() {
    let d = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).unwrap();
    let root = d.path();
    let (a, ua, c0) = remote(root);
    let mut fx = Fx::new(root, &[("a", &ua)], Some(broken()));
    fx.sync();
    assert!(matches!(
        fx.index(),
        RunOutcome::Published {
            kind: RunKind::Built,
            ..
        }
    ));
    let scheme = NavBuild::in_process().scheme();
    assert!(!fx.nav_available(scheme));
    assert!(fx.ix.nav_reenable_at().is_some(), "no slot after the build");
    fx.ix.cfg.compact.min_interval = Duration::ZERO;
    fx.ix.cfg.resync = Duration::from_secs(3600);
    fx.ix.cfg.compact.overlay_doc_ratio = 1e9;
    fx.ix.cfg.compact.overlay_byte_ratio = 1e9;
    fx.ix.cfg.compact.update_cost_ratio = 1e9;

    // The slot (anchor + 0) is due; its pool cannot start. A change is
    // pending: nothing is published and the failure is reported.
    let c1 = a.commit(
        Some(&c0),
        &[(
            "x.go",
            "package x
func lftNavX1() {}
",
        )],
    );
    a.set_ref("refs/heads/main", &c1);
    fx.sync();
    let before = fx.current();
    let t = Instant::now();
    let out = fx.index();
    assert!(matches!(out, RunOutcome::NavInfra { .. }), "{out:?}");
    assert_eq!(fx.current(), before, "published over a failed slot probe");
    let slot = fx.ix.nav_reenable_at().expect("next slot");
    assert!(slot > t + Duration::from_secs(3000), "{slot:?}");

    // The pool works now; the next run is not a slot run.
    fx.ix.cfg.nav = Some(NavBuild::in_process());
    let out = fx.index();
    assert!(
        matches!(
            out,
            RunOutcome::Published {
                kind: RunKind::Updated,
                ..
            }
        ),
        "{out:?}"
    );
    assert!(!fx.nav_available(scheme), "nav turned on by a ref change");

    // A ratio compaction triggered by a change builds no nav either.
    fx.ix.cfg.compact.overlay_doc_ratio = 0.0;
    let c2 = a.commit(
        Some(&c1),
        &[(
            "x.go",
            "package x
func lftNavX2() {}
",
        )],
    );
    a.set_ref("refs/heads/main", &c2);
    fx.sync();
    let out = fx.index();
    assert!(
        matches!(
            out,
            RunOutcome::Published {
                kind: RunKind::Compacted(CompactReason::OverlayDocs),
                ..
            }
        ),
        "{out:?}"
    );
    assert!(
        !fx.nav_available(scheme),
        "nav turned on by a ratio compaction"
    );
    assert_eq!(fx.ix.nav_reenable_at(), Some(slot), "the slot moved");
}

/// A slot run at a changed manifest compacts the **served** manifest with
/// nav and publishes no update, so neither the flip nor its time depends
/// on whether a change was pending (§18.6). It asks for a rerun, and that
/// run publishes the update with nav.
#[test]
fn a_slot_compacts_the_served_manifest_then_the_update_follows() {
    let d = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).unwrap();
    let root = d.path();
    let (a, ua, c0) = remote(root);
    let mut fx = Fx::new(root, &[("a", &ua)], Some(broken()));
    fx.sync();
    fx.index();
    let scheme = NavBuild::in_process().scheme();
    assert!(!fx.nav_available(scheme));
    let served = snapshot::read_record(&fx.dir())
        .unwrap()
        .unwrap()
        .manifest_fingerprint;
    fx.ix.cfg.nav = Some(NavBuild::in_process());
    fx.ix.cfg.compact.min_interval = Duration::ZERO;
    fx.ix.cfg.compact.overlay_doc_ratio = 1e9;
    fx.ix.cfg.compact.overlay_byte_ratio = 1e9;
    fx.ix.cfg.compact.update_cost_ratio = 1e9;
    let c1 = a.commit(
        Some(&c0),
        &[(
            "x.go",
            "package x
func lftNavX1() {}
",
        )],
    );
    a.set_ref("refs/heads/main", &c1);
    fx.sync();
    let out = fx.index();
    assert!(
        matches!(
            out,
            RunOutcome::Published {
                kind: RunKind::Compacted(CompactReason::NavUnavailable),
                ..
            }
        ),
        "{out:?}"
    );
    assert!(fx.nav_available(scheme));
    let rec = snapshot::read_record(&fx.dir()).unwrap().unwrap();
    assert_eq!(
        rec.manifest_fingerprint, served,
        "the slot published the update"
    );
    assert!(fx.ix.take_rerun(), "the pending update must run next");
    assert!(!fx.ix.take_rerun());
    let out = fx.index();
    assert!(
        matches!(
            out,
            RunOutcome::Published {
                kind: RunKind::Updated,
                ..
            }
        ),
        "{out:?}"
    );
    assert!(fx.nav_available(scheme));
    assert_ne!(
        snapshot::read_record(&fx.dir())
            .unwrap()
            .unwrap()
            .manifest_fingerprint,
        served
    );
}

/// The slot wakes the loop by itself (`Wake::schedule`), so the first run
/// at or after it is the slot run; the next slot is counted from the slot,
/// never from the run that saw it.
#[test]
fn the_reenable_slot_wakes_the_loop() {
    let d = tempfile::tempdir().unwrap();
    let cfg = config(d.path(), &[], "");
    let mut c = IndexerConfig::from_config(&cfg);
    c.resync = Duration::from_secs(60);
    let t0 = Instant::now();
    let ms = |n: u64| t0 + Duration::from_millis(n);
    let mut st = WakeState {
        first: None,
        last: None,
        last_run: Some(t0),
        backoff_until: None,
        scheduled: Some(ms(500)),
        stop: false,
    };
    assert_eq!(trigger(&st, ms(10), &c), Trigger::WaitUntil(ms(500)));
    assert_eq!(trigger(&st, ms(500), &c), Trigger::Run);
    st.scheduled = None;
    assert_eq!(trigger(&st, ms(500), &c), Trigger::WaitUntil(t0 + c.resync));

    let wake = Wake::default();
    assert!(wake.wait_due(&c), "the first start runs at once");
    let t = Instant::now();
    wake.schedule(Some(t + Duration::from_millis(100)));
    assert!(wake.wait_due(&c));
    assert!(
        t.elapsed() >= Duration::from_millis(100),
        "ran before the slot"
    );

    let p = Duration::from_secs(10);
    assert_eq!(next_slot(t0, p, t0), t0 + p);
    assert_eq!(next_slot(t0, p, t0 + Duration::from_secs(25)), t0 + 3 * p);
    assert_eq!(next_slot(t0, Duration::ZERO, ms(7)), ms(7));
}

/// The real index loop takes the re-enable slot by itself (nav design
/// §18.6): `index_loop` schedules `Indexer::nav_reenable_at` after every
/// run. A nav-unavailable generation, a pool that now starts, no ref
/// change and nothing that signals the loop, and `resync` far away: the
/// loop's first run is `Unchanged` (before the slot), and nav turns on at
/// the slot, `min_interval` after the loop's start, with no trigger from
/// outside. Without the `schedule` call the next run would wait for
/// `resync` (or a ref change, possibly a hidden one).
#[test]
fn the_index_loop_takes_the_reenable_slot_by_itself() {
    let d = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).unwrap();
    let root = d.path();
    let (_a, ua, _) = remote(root);
    let mut fx = Fx::new(root, &[("a", &ua)], Some(broken()));
    fx.sync();
    assert!(matches!(
        fx.index(),
        RunOutcome::Published {
            kind: RunKind::Built,
            ..
        }
    ));
    let scheme = NavBuild::in_process().scheme();
    assert!(!fx.nav_available(scheme));
    let built = fx.current();
    let Fx { cfg, store, .. } = fx;
    drop(store);

    let min_interval = Duration::from_millis(1200);
    let mut icfg = IndexerConfig::from_config(&cfg);
    icfg.disk_floor_bytes = 0;
    icfg.nav = Some(NavBuild::in_process());
    icfg.compact.min_interval = min_interval;
    icfg.resync = Duration::from_secs(600);
    let wake = std::sync::Arc::new(Wake::default());
    let start = Instant::now();
    let lp = {
        let (cfg, wake) = (cfg.clone(), wake.clone());
        std::thread::spawn(move || lanternfish_daemon::run::index_loop_detached(&cfg, icfg, &wake))
    };
    let dir = cfg.index_dir();
    let available = || {
        let snap = lanternfish_index::Snapshot::open(&dir, None).unwrap();
        NavView::open(snap.as_generation(), scheme)
            .unwrap()
            .available()
    };
    let current = || std::fs::read(dir.join(CURRENT_FILE)).unwrap();

    // Before the slot: the loop's first run found nothing to do.
    std::thread::sleep(min_interval / 3);
    let early = (current() == built, available());
    // At the slot, with nothing waking the loop but itself.
    let mut flipped = None;
    while start.elapsed() < min_interval + Duration::from_secs(4) {
        if current() != built && available() {
            flipped = Some(start.elapsed());
            break;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    // Stop the loop before any assertion, so a failure never waits for
    // `resync`.
    wake.stop();
    let ended = lp.join().unwrap();

    assert_eq!(early, (true, false), "the first run was not Unchanged");
    let flipped = flipped.expect("nav never turned on: the loop did not wake at the slot");
    assert!(
        flipped >= min_interval,
        "nav turned on before the slot ({flipped:?})"
    );
    ended.unwrap();
}

/// Install review: the startup wake (`run.rs`, the last sync host's first
/// round signals the index loop) must neither move the re-enable slot nor
/// turn nav on outside it. Here the loop is signalled repeatedly before
/// the slot, as that wake would: every such run is `Unchanged` (`CURRENT`
/// byte-identical, nav off), and nav still turns on only at or after the
/// slot.
#[test]
fn an_extra_wake_before_the_slot_does_not_enable_nav() {
    let d = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).unwrap();
    let root = d.path();
    let (_a, ua, _) = remote(root);
    let mut fx = Fx::new(root, &[("a", &ua)], Some(broken()));
    fx.sync();
    fx.index();
    let scheme = NavBuild::in_process().scheme();
    assert!(!fx.nav_available(scheme));
    let built = fx.current();
    let Fx { cfg, store, .. } = fx;
    drop(store);

    let min_interval = Duration::from_millis(1500);
    let mut icfg = IndexerConfig::from_config(&cfg);
    icfg.disk_floor_bytes = 0;
    icfg.nav = Some(NavBuild::in_process());
    icfg.compact.min_interval = min_interval;
    icfg.resync = Duration::from_secs(600);
    let wake = std::sync::Arc::new(Wake::default());
    let start = Instant::now();
    let lp = {
        let (cfg, wake) = (cfg.clone(), wake.clone());
        std::thread::spawn(move || lanternfish_daemon::run::index_loop_detached(&cfg, icfg, &wake))
    };
    let dir = cfg.index_dir();
    let available = || {
        let snap = lanternfish_index::Snapshot::open(&dir, None).unwrap();
        NavView::open(snap.as_generation(), scheme)
            .unwrap()
            .available()
    };
    let current = || std::fs::read(dir.join(CURRENT_FILE)).unwrap();

    // Extra wakes before the slot; after each, nothing changed.
    let mut before_slot = Vec::new();
    while start.elapsed() < min_interval * 3 / 4 {
        wake.signal();
        std::thread::sleep(Duration::from_millis(150));
        if start.elapsed() < min_interval {
            before_slot.push((current() == built, available()));
        }
    }
    let mut flipped = None;
    while start.elapsed() < min_interval + Duration::from_secs(4) {
        if current() != built && available() {
            flipped = Some(start.elapsed());
            break;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    wake.stop();
    let ended = lp.join().unwrap();

    assert!(before_slot.len() >= 3, "{before_slot:?}");
    assert!(
        before_slot.iter().all(|x| *x == (true, false)),
        "an extra wake changed the index or turned nav on before the slot: {before_slot:?}"
    );
    let flipped = flipped.expect("nav never turned on at the slot");
    assert!(
        flipped >= min_interval,
        "nav turned on before the slot ({flipped:?})"
    );
    ended.unwrap();
}

/// An update of a nav-available generation whose pool cannot start
/// publishes nothing: `RunOutcome::NavInfra`, `CURRENT` byte-identical
/// (nav §5, O20(a)). The next cycle with a pool that starts publishes the
/// update, with nav.
#[test]
fn a_broken_pool_stalls_the_update_and_the_next_cycle_publishes() {
    let d = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).unwrap();
    let root = d.path();
    let (a, ua, c0) = remote(root);
    let mut fx = Fx::new(root, &[("a", &ua)], Some(NavBuild::in_process()));
    fx.sync();
    fx.index();
    let scheme = NavBuild::in_process().scheme();
    assert!(fx.nav_available(scheme));
    // A change that adds no parseable blob: the stall must not depend on
    // what the change asks to parse (LOW finding 5).
    let c1 = a.commit(
        Some(&c0),
        &[
            ("x.go", "package x\nfunc lftNavX() {}\n"),
            ("notes.txt", "no grammar"),
        ],
    );
    a.set_ref("refs/heads/main", &c1);
    fx.sync();
    fx.ix.cfg.nav = Some(broken());
    let before = fx.current();
    let out = fx.index();
    let RunOutcome::NavInfra { error } = &out else {
        panic!("{out:?}")
    };
    assert!(error.contains("nothing was published"), "{error}");
    assert_eq!(fx.current(), before, "the update published");
    fx.ix.cfg.nav = Some(NavBuild::in_process());
    let out = fx.index();
    assert!(
        matches!(
            out,
            RunOutcome::Published {
                kind: RunKind::Updated,
                ..
            }
        ),
        "{out:?}"
    );
    assert!(fx.nav_available(scheme));
}

/// `nav.lfnav` is never a compaction input (nav §7.6): the byte inputs
/// of a generation with nav files equal those of the same generation with
/// the files removed, so compaction triggers are the same with nav on or
/// off.
#[test]
fn nav_files_are_not_compaction_input() {
    let d = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).unwrap();
    let root = d.path();
    let (a, ua, c0) = remote(root);
    let mut fx = Fx::new(root, &[("a", &ua)], Some(NavBuild::in_process()));
    fx.sync();
    fx.index();
    // An update under the ratios: base plus overlay, both with nav.
    fx.ix.cfg.compact.overlay_doc_ratio = 1e9;
    fx.ix.cfg.compact.overlay_byte_ratio = 1e9;
    fx.ix.cfg.compact.update_cost_ratio = 1e9;
    let body: String = (0..200)
        .map(|i| format!("func lftNav{i}() {{}}\n"))
        .collect();
    let c1 = a.commit(Some(&c0), &[("y.go", &format!("package y\n{body}"))]);
    a.set_ref("refs/heads/main", &c1);
    fx.sync();
    assert!(matches!(
        fx.index(),
        RunOutcome::Published {
            kind: RunKind::Updated,
            ..
        }
    ));
    let dir = fx.dir();
    let rec = snapshot::read_record(&dir).unwrap().unwrap();
    let segs = [
        dir.join(&rec.base.dir),
        dir.join(&rec.overlay.as_ref().unwrap().dir),
    ];
    for s in &segs {
        let n = std::fs::metadata(s.join(NAV_FILE)).unwrap().len();
        assert!(n > 0, "{}", s.display());
    }
    // Nor are a SCIP table and its prepared files, whole or being written.
    let prepared = file_name(&[7; 32]);
    let scip = [
        TABLE_FILE,
        &prepared,
        ".lanternfish-tmp-scip.lfscip-0123456789abcdef",
        ".lanternfish-tmp-lfprep-0123456789abcdef",
    ];
    for f in segs.iter().flat_map(|s| scip.map(|f| s.join(f))) {
        std::fs::write(f, [0; 5000]).unwrap();
    }
    let with = fx.ix.compact_inputs(&dir).unwrap().unwrap();
    assert!(!with.nav_unavailable);
    for s in &segs {
        for f in scip.into_iter().chain([NAV_FILE]) {
            std::fs::remove_file(s.join(f)).unwrap();
        }
    }
    fx.ix.cfg.nav = None;
    let without = fx.ix.compact_inputs(&dir).unwrap().unwrap();
    assert_eq!(
        (with.base_bytes, with.overlay_bytes),
        (without.base_bytes, without.overlay_bytes),
        "nav files counted as compaction input"
    );
}

/// The daemon binary's `__nav-worker` (nav §5) parses for a real build: a
/// first build, an update and a ratio-driven compaction through worker
/// processes of `lanternfish-daemon` are nav-available, and their records
/// equal the in-process ones.
#[test]
fn the_daemon_binary_is_a_nav_worker() {
    let d = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).unwrap();
    let root = d.path();
    let (a, ua, c0) = remote(root);
    let mut fx = Fx::new(root, &[("a", &ua)], Some(daemon_worker()));
    fx.sync();
    fx.index();
    let scheme = NavBuild::in_process().scheme();
    assert_eq!(daemon_worker().scheme(), scheme);
    assert!(fx.nav_available(scheme));
    let c1 = a.commit(
        Some(&c0),
        &[
            ("x.go", "package x\nfunc lftNavX() {}\n"),
            ("z.rs", "pub fn lft_nav_z() {}\n"),
        ],
    );
    a.set_ref("refs/heads/main", &c1);
    fx.sync();
    let out = fx.index();
    assert!(
        matches!(
            out,
            RunOutcome::Published {
                kind: RunKind::Updated,
                ..
            }
        ),
        "{out:?}"
    );
    assert!(fx.nav_available(scheme));
    // A ratio-driven compaction of a nav generation keeps nav on.
    fx.ix.cfg.compact.overlay_doc_ratio = 0.0;
    fx.ix.cfg.compact.min_interval = Duration::ZERO;
    let c2 = a.commit(
        Some(&c1),
        &[
            ("x.go", "package x\nfunc lftNavX2() {}\n"),
            ("z.rs", "pub fn lft_nav_z() {}\n"),
        ],
    );
    a.set_ref("refs/heads/main", &c2);
    fx.sync();
    let out = fx.index();
    assert!(
        matches!(
            out,
            RunOutcome::Published {
                kind: RunKind::Compacted(CompactReason::OverlayDocs),
                ..
            }
        ),
        "{out:?}"
    );
    assert!(fx.nav_available(scheme));
    let rec = snapshot::read_record(&fx.dir()).unwrap().unwrap();
    assert!(rec.overlay.is_none(), "compacted: base only");
    assert!(fx.dir().join(&rec.base.dir).join(NAV_FILE).exists());
    // Worker records equal in-process records (a pure function of the
    // content and the scheme).
    let snap = lanternfish_index::Snapshot::open(&fx.dir(), None).unwrap();
    let g = snap.as_generation();
    let pairs = lanternfish_index::nav::generation_pairs(g).unwrap();
    assert!(pairs.len() >= 2, "{pairs:?}");
    let view = NavView::open(g, scheme).unwrap();
    for (doc, grammar) in pairs {
        let lanternfish_index::nav::NavLookup::Record(r) = view.lookup(doc, grammar) else {
            panic!("no record for doc {doc}");
        };
        let content = g.content(doc).unwrap();
        let want =
            lanternfish_nav::extract(grammar, content, &lanternfish_nav::NavLimits::default());
        assert_eq!(r, want.record, "doc {doc} ({})", grammar.name());
    }
}

/// Review L3 (content-rules): a run where both a nav re-enable slot and a
/// content-rules rebuild are due is the rules rebuild, with nav built in:
/// it publishes as `ContentRules` (its event and failure handling), never
/// as a `NavUnavailable` slot compaction under the new rules.
#[test]
fn a_due_rules_rebuild_comes_before_the_nav_slot() {
    let d = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).unwrap();
    let root = d.path();
    let (_a, ua, _) = remote(root);
    let mut fx = Fx::new(root, &[("a", &ua)], Some(broken()));
    let configured = fx.ix.cfg.rules.clone();
    assert_ne!(configured, lanternfish_core::SkipRules::LEGACY_D2);
    fx.ix.cfg.rules = lanternfish_core::SkipRules::LEGACY_D2;
    fx.sync();
    assert!(matches!(
        fx.index(),
        RunOutcome::Published {
            kind: RunKind::Built,
            ..
        }
    ));
    let scheme = NavBuild::in_process().scheme();
    assert!(!fx.nav_available(scheme));
    // The slot is due (min_interval passed, a working pool) and so is the
    // rules rebuild (other configured rules, headroom).
    fx.ix.cfg.compact.min_interval = Duration::ZERO;
    fx.ix.cfg.nav = Some(NavBuild::in_process());
    fx.ix.cfg.rules = configured.clone();
    std::thread::sleep(Duration::from_millis(5));
    let out = fx.index();
    assert!(
        matches!(
            out,
            RunOutcome::Published {
                kind: RunKind::Compacted(CompactReason::ContentRules),
                ..
            }
        ),
        "{out:?}"
    );
    assert!(fx.nav_available(scheme), "the rules rebuild built nav");
    let snap = lanternfish_index::Snapshot::open(&fx.dir(), None).unwrap();
    assert_eq!(snap.as_generation().content_rules(), &configured);
    drop(snap);
    assert!(matches!(fx.index(), RunOutcome::Unchanged { .. }));
}
