//! R1 (lane index-robust): an index is not tied to where its data
//! directory is mounted. After the data directory is moved (or restored at
//! another path), the next index run republishes the served generation
//! with the mirror paths of the new location, without a rebuild when the
//! content is unchanged, and the server's binding (exact mirror path plus
//! marker, E3) binds every repository again.
//!
//! Before the fix the run said `Unchanged` (the manifest fingerprint does
//! not cover mirror paths), so every repository stayed unbound, honestly
//! disclosed as incomplete, until some ref changed.

mod common;

use std::path::Path;
use std::sync::Arc;

use common::Remote;
use lanternfish_core::manifest::Manifest;
use lanternfish_daemon::config::Config;
use lanternfish_daemon::identity::{self, NoResolver};
use lanternfish_daemon::indexer::{
    CompactReason, HoldCause, Indexer, IndexerConfig, RunKind, RunOutcome, Wake,
};
use lanternfish_daemon::perms::StorePermSource;
use lanternfish_daemon::run::synced_config;
use lanternfish_daemon::sync::{HostSync, inventory, plain_budget, plain_perm_sweep, revive};
use lanternfish_daemon::visibility::SyncedVisibility;
use lanternfish_index::snapshot;
use lanternfish_scm::driver::SyncLoop;
use lanternfish_scm::fetch::{MARKER, mirror_dir};
use lanternfish_scm::gitx::{GitCred, GitOptions};
use lanternfish_scm::model::UnixMillis;
use lanternfish_scm::reconcile::Reconciler;
use lanternfish_scm::schedule::Scheduler;
use lanternfish_scm::store::{Sinks, Store};
use lanternfish_server::clock::SystemClock;
use lanternfish_server::principal::Principal;
use lanternfish_server::snapshot::{CurrentSource, GenerationSource, Refresh, SnapshotSource};
use lanternfish_server::visibility::Visibility;

fn config(data: &Path, repos: &[(&str, &str)]) -> Config {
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
        data = data.display()
    );
    for (path, url) in repos {
        // Public, so that alice's view shows what is bound.
        t.push_str(&format!(
            "[[host.repo]]\npath = \"{path}\"\nurl = \"{url}\"\nvisibility = \"public\"\n"
        ));
    }
    // Parsed, not validated: `file://` is refused by validation.
    Config::parse(&t).unwrap()
}

fn indexer(cfg: &Config) -> Indexer {
    let mut c = IndexerConfig::from_config(cfg);
    c.disk_floor_bytes = 0;
    Indexer::with_free_space(c, Box::new(|_| Some(u64::MAX)))
}

/// One sync round of every repo (the sync role), as `pipeline.rs` does.
fn sync(root: &Path, cfg: &Config, store: &mut Store) {
    let mut o = GitOptions::new(root.join("tmp"));
    o.extra_config.push("protocol.file.allow=always".into());
    let hs = HostSync::plain(cfg, &cfg.hosts[0], o).unwrap();
    let wake = Wake::default();
    let now = UnixMillis::now();
    let keys = inventory(store, &hs, now).unwrap();
    revive(store, &keys, now).unwrap();
    let mut lp = SyncLoop {
        reconciler: Reconciler {
            host: hs.host(),
            identity: &hs.identity,
            policy: &hs.policy,
            advertiser: &hs.advertiser,
            fetcher: &hs.fetcher,
            cred: GitCred::none(),
            cfg: hs.reconcile,
            hook: None,
            pr_sources: None,
            location: None,
        },
        scheduler: Scheduler::new(hs.schedule, 1),
        budget: plain_budget().unwrap(),
    };
    for k in &keys {
        lp.scheduler.add_repo(k, now);
    }
    let sinks = Sinks {
        refs: &wake,
        repos: &wake,
        acl: &wake,
    };
    let r = lp.tick(store, &sinks, now, 1000).unwrap();
    assert!(r.failed.is_empty(), "{r:?}");
    plain_perm_sweep(store, &hs, UnixMillis::now()).unwrap();
    identity::apply(store, cfg, &NoResolver, UnixMillis::now()).unwrap();
}

fn served(index_dir: &Path) -> (snapshot::SnapshotRecord, Manifest) {
    let rec = snapshot::read_record(index_dir).unwrap().unwrap();
    let m = snapshot::read_manifest_copy(index_dir, &rec)
        .unwrap()
        .unwrap();
    (rec, m)
}

/// The served refs alice sees through the daemon's own visibility, and
/// the number of served repos left unbound by this view.
fn alice_view(cfg: &Config, src: &CurrentSource) -> (usize, u64) {
    let v = SyncedVisibility::new(
        Arc::new(StorePermSource::open(&cfg.store_path()).unwrap()),
        Arc::new(SystemClock),
        synced_config(cfg).unwrap(),
    );
    let snap = src.current();
    let view = v.view(&Principal::user("alice"), snap.as_ref()).unwrap();
    (view.ref_ids().len() as usize, v.stats().2)
}

/// Every file under `dir` whose bytes contain `needle`.
fn files_naming(dir: &Path, needle: &[u8], out: &mut Vec<std::path::PathBuf>) {
    for e in std::fs::read_dir(dir).unwrap() {
        let e = e.unwrap();
        let t = e.file_type().unwrap();
        if t.is_dir() {
            files_naming(&e.path(), needle, out);
        } else if t.is_file() {
            let b = std::fs::read(e.path()).unwrap();
            if b.windows(needle.len()).any(|w| w == needle) {
                out.push(e.path());
            }
        }
    }
}

#[test]
fn a_moved_data_directory_heals_at_the_next_index_run() {
    let d = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).unwrap();
    let root = d.path();
    let names = ["alpha", "beta"];
    let remotes: Vec<Remote> = names
        .iter()
        .map(|n| Remote::init(&root.join(format!("remotes/{n}.git"))))
        .collect();
    let urls: Vec<String> = remotes
        .iter()
        .map(|r| format!("file://{}", r.dir.display()))
        .collect();
    let repos: Vec<(&str, &str)> = names
        .iter()
        .zip(&urls)
        .map(|(n, u)| (*n, u.as_str()))
        .collect();
    for (i, r) in remotes.iter().enumerate() {
        let c = r.commit(None, &[("a.txt", &format!("lft_relocate_{i}"))]);
        r.set_ref("refs/heads/main", &c);
    }

    // Build and serve at the first location.
    let old_data = root.join("old/data");
    let cfg = config(&old_data, &repos);
    std::fs::create_dir_all(&cfg.data_dir).unwrap();
    let mut store = Store::open(&cfg.store_path()).unwrap();
    identity::apply(&mut store, &cfg, &NoResolver, UnixMillis::now()).unwrap();
    sync(root, &cfg, &mut store);
    let mut ix = indexer(&cfg);
    assert!(matches!(
        ix.run_once(&store).unwrap(),
        RunOutcome::Published {
            kind: RunKind::Built,
            ..
        }
    ));
    let src = CurrentSource::open(&cfg.index_dir(), None).unwrap();
    let (refs_before, unbound) = alice_view(&cfg, &src);
    assert_eq!(unbound, 0, "bound at the first location");
    assert_eq!(refs_before, 2, "alice sees both repos' main");
    drop(src);
    drop(store);
    drop(ix);

    // Where the data directory names its own absolute path: the
    // generations' manifest copies (republished by the heal), and the
    // store (`repo.mirror_path`, rewritten by the next reconcile of each
    // repo, and delivered outbox payloads). Nothing else.
    let mut naming = Vec::new();
    files_naming(
        &old_data,
        old_data.to_str().unwrap().as_bytes(),
        &mut naming,
    );
    let naming: Vec<String> = naming
        .iter()
        .map(|p| p.strip_prefix(&old_data).unwrap().display().to_string())
        .filter(|p| !p.starts_with("index/manifests/m-") && !p.starts_with("scm/state.sqlite"))
        .collect();
    assert!(
        naming.is_empty(),
        "files naming the data directory: {naming:?}"
    );

    // Move the whole data directory, as a restore at another path does.
    let new_data = root.join("new/place/data");
    std::fs::create_dir_all(new_data.parent().unwrap()).unwrap();
    std::fs::rename(&old_data, &new_data).unwrap();
    let cfg = config(&new_data, &repos);
    let (rec_moved, m_moved) = served(&cfg.index_dir());
    assert!(
        m_moved
            .repos
            .iter()
            .all(|r| r.mirror_path.starts_with(&old_data)),
        "the moved generation still names the old mirror paths"
    );

    // Served as it is, the moved generation binds nothing (fail closed,
    // disclosed as incomplete): the starting point of the defect.
    let src = CurrentSource::open(&cfg.index_dir(), None).unwrap();
    let (refs, unbound) = alice_view(&cfg, &src);
    assert_eq!((refs, unbound), (0, 2), "unbound before the heal");

    // The next index run heals it: a new generation with the new mirror
    // paths, the same content, no full rebuild.
    let store = Store::open(&cfg.store_path()).unwrap();
    let mut ix = indexer(&cfg);
    let out = ix.run_once(&store).unwrap();
    let RunOutcome::Published { kind, .. } = out else {
        panic!("a moved data directory must republish, got {out:?}");
    };
    assert_eq!(kind, RunKind::Updated, "an update, not a rebuild");
    let (rec, m) = served(&cfg.index_dir());
    assert!(rec.generation > rec_moved.generation);
    assert_eq!(rec.manifest_fingerprint, rec_moved.manifest_fingerprint);
    assert_eq!(rec.base, rec_moved.base, "the base segment is reused");
    for r in &m.repos {
        assert!(
            r.mirror_path.starts_with(cfg.mirrors_root()),
            "{} still at {}",
            r.repo_id,
            r.mirror_path.display()
        );
    }

    // The running server picks it up on refresh and binds every repo.
    assert!(matches!(src.refresh().unwrap(), Refresh::Published { .. }));
    let (refs, unbound) = alice_view(&cfg, &src);
    assert_eq!((refs, unbound), (refs_before, 0), "bound after the heal");

    // Idempotent: the next run has nothing to do.
    assert!(
        matches!(ix.run_once(&store).unwrap(), RunOutcome::Unchanged { .. }),
        "the healed generation must not be republished again"
    );
}

/// A repo that is held (its mirror stops binding) when the data directory
/// moves stays held at its served entry, re-rooted at the new location,
/// rather than being withheld; the marker check still decides whether it
/// binds (E3).
#[test]
fn a_held_repo_stays_held_across_a_move() {
    let d = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).unwrap();
    let root = d.path();
    let a = Remote::init(&root.join("remotes/a.git"));
    let b = Remote::init(&root.join("remotes/b.git"));
    let (ua, ub) = (
        format!("file://{}", a.dir.display()),
        format!("file://{}", b.dir.display()),
    );
    let repos = [("a", ua.as_str()), ("b", ub.as_str())];
    let a1 = a.commit(None, &[("x.txt", "lft_a_1")]);
    a.set_ref("refs/heads/main", &a1);
    let b1 = b.commit(None, &[("x.txt", "lft_b_1")]);
    b.set_ref("refs/heads/main", &b1);
    let old_data = root.join("old/data");
    let cfg = config(&old_data, &repos);
    std::fs::create_dir_all(&cfg.data_dir).unwrap();
    let mut store = Store::open(&cfg.store_path()).unwrap();
    identity::apply(&mut store, &cfg, &NoResolver, UnixMillis::now()).unwrap();
    sync(root, &cfg, &mut store);
    indexer(&cfg).run_once(&store).unwrap();
    drop(store);

    let new_data = root.join("new/data");
    std::fs::create_dir_all(new_data.parent().unwrap()).unwrap();
    std::fs::rename(&old_data, &new_data).unwrap();
    let cfg = config(&new_data, &repos);
    let store = Store::open(&cfg.store_path()).unwrap();
    // b's mirror stops binding: its marker names another key.
    let view = store.index_view().unwrap();
    let key_of = |id: &str| {
        view.iter()
            .find(|(r, _)| r.repo_id == id)
            .map(|(r, _)| r.key.clone())
            .unwrap()
    };
    let (akey, bkey) = (key_of("plain/a"), key_of("plain/b"));
    let bm = mirror_dir(&cfg.mirrors_root(), &bkey);
    std::fs::write(
        bm.join(MARKER),
        serde_json::json!({"repo_key": akey.encode()}).to_string(),
    )
    .unwrap();
    let mut ix = indexer(&cfg);
    ix.run_once(&store).unwrap();
    let iso = ix.last_isolated.clone();
    assert!(
        iso.iter()
            .any(|i| i.repo_id == "plain/b" && i.held && i.cause == HoldCause::MirrorUnbound),
        "b is held, not withheld: {iso:?}"
    );
    let (_, m) = served(&cfg.index_dir());
    let held = m.repo("plain/b").expect("b still served");
    assert_eq!(held.refs[0].commit, b1);
    assert_eq!(held.mirror_path, bm, "the held entry is re-rooted");
    assert_eq!(
        m.repo("plain/a").unwrap().mirror_path,
        mirror_dir(&cfg.mirrors_root(), &akey)
    );
    // The next run is settled: the held entry, re-rooted, equals what it
    // desires, so nothing is republished round after round.
    let gen_held = served(&cfg.index_dir()).0.generation;
    let out = ix.run_once(&store).unwrap();
    assert!(
        matches!(out, RunOutcome::Unchanged { held: 1, .. }),
        "a held repo after a move must settle, got {out:?}"
    );
    assert_eq!(served(&cfg.index_dir()).0.generation, gen_held);
    // Once b's mirror binds again (its marker restored), b is released
    // from hold and served from its own mirror.
    std::fs::write(
        bm.join(MARKER),
        serde_json::json!({"repo_key": bkey.encode()}).to_string(),
    )
    .unwrap();
    let out = ix.run_once(&store).unwrap();
    assert!(
        ix.last_isolated.iter().all(|i| i.repo_id != "plain/b"),
        "b released: {out:?} {:?}",
        ix.last_isolated
    );
    let (_, m) = served(&cfg.index_dir());
    assert_eq!(m.repo("plain/b").unwrap().mirror_path, bm);
}

/// A generation written before generations carried a manifest copy (no
/// `manifest` in `CURRENT`) is republished with one by the next run.
#[test]
fn a_generation_without_a_manifest_copy_is_republished_with_one() {
    let d = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).unwrap();
    let root = d.path();
    let a = Remote::init(&root.join("remotes/a.git"));
    let ua = format!("file://{}", a.dir.display());
    let a1 = a.commit(None, &[("x.txt", "lft_a_1")]);
    a.set_ref("refs/heads/main", &a1);
    let cfg = config(&root.join("data"), &[("a", ua.as_str())]);
    std::fs::create_dir_all(&cfg.data_dir).unwrap();
    let mut store = Store::open(&cfg.store_path()).unwrap();
    identity::apply(&mut store, &cfg, &NoResolver, UnixMillis::now()).unwrap();
    sync(root, &cfg, &mut store);
    let mut ix = indexer(&cfg);
    ix.run_once(&store).unwrap();
    let dir = cfg.index_dir();
    let mut rec = snapshot::read_record(&dir).unwrap().unwrap();
    rec.manifest = None;
    std::fs::write(
        dir.join(snapshot::CURRENT_FILE),
        serde_json::to_vec_pretty(&rec).unwrap(),
    )
    .unwrap();
    let out = ix.run_once(&store).unwrap();
    assert!(matches!(out, RunOutcome::Published { .. }), "{out:?}");
    let (_, m) = served(&dir);
    assert!(m.repo("plain/a").is_some());
    assert!(matches!(
        ix.run_once(&store).unwrap(),
        RunOutcome::Unchanged { .. }
    ));
}

/// The nav re-enable slot after a move: the slot compacts the served
/// content, and must do so at the new mirror paths (the served copy's
/// paths are gone), publishing the re-enable and the heal at once.
#[test]
fn a_nav_reenable_slot_after_a_move_compacts_at_the_new_paths() {
    use lanternfish_daemon::indexer::CompactReason;
    use lanternfish_index::nav::NavBuild;
    use lanternfish_nav::{ParseBackend, WorkerCommand, WorkerConfig};
    let d = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).unwrap();
    let root = d.path();
    let a = Remote::init(&root.join("remotes/a.git"));
    let ua = format!("file://{}", a.dir.display());
    let a1 = a.commit(None, &[("x.go", "package x\nfunc lftNavX() {}\n")]);
    a.set_ref("refs/heads/main", &a1);
    let old_data = root.join("old/data");
    let cfg = config(&old_data, &[("a", ua.as_str())]);
    std::fs::create_dir_all(&cfg.data_dir).unwrap();
    let mut store = Store::open(&cfg.store_path()).unwrap();
    identity::apply(&mut store, &cfg, &NoResolver, UnixMillis::now()).unwrap();
    sync(root, &cfg, &mut store);
    // A first build whose pool cannot start: nav-unavailable.
    let mut w = WorkerConfig::new(WorkerCommand {
        program: std::path::PathBuf::from("/nonexistent/lanternfish-daemon"),
        args: vec!["__nav-worker".into()],
    });
    w.test_hook = None;
    let mut ix = indexer(&cfg);
    ix.cfg.nav = Some(NavBuild::new(ParseBackend::Worker(w)));
    ix.run_once(&store).unwrap();
    drop(store);

    let new_data = root.join("new/data");
    std::fs::create_dir_all(new_data.parent().unwrap()).unwrap();
    std::fs::rename(&old_data, &new_data).unwrap();
    let cfg = config(&new_data, &[("a", ua.as_str())]);
    let store = Store::open(&cfg.store_path()).unwrap();
    let mut ix = indexer(&cfg);
    ix.cfg.nav = Some(NavBuild::in_process());
    ix.cfg.compact.min_interval = std::time::Duration::ZERO;
    let out = ix.run_once(&store).unwrap();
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
    let (_, m) = served(&cfg.index_dir());
    assert!(m.repos[0].mirror_path.starts_with(cfg.mirrors_root()));
    assert!(!ix.take_rerun(), "nothing left to update");
    assert!(matches!(
        ix.run_once(&store).unwrap(),
        RunOutcome::Unchanged { .. }
    ));
}

/// Found next to R1: a default-branch change alone (the fingerprint does
/// not cover it) used to read as `Unchanged`, so the served default ref
/// stayed the old branch. It is republished now.
#[test]
fn a_default_branch_change_alone_is_republished() {
    let d = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).unwrap();
    let root = d.path();
    let a = Remote::init(&root.join("remotes/a.git"));
    let ua = format!("file://{}", a.dir.display());
    let a1 = a.commit(None, &[("x.txt", "lft_a_1")]);
    a.set_ref("refs/heads/main", &a1);
    let a2 = a.commit(Some(&a1), &[("x.txt", "lft_a_2")]);
    a.set_ref("refs/heads/dev", &a2);
    a.set_head("refs/heads/main");
    let cfg = config(&root.join("data"), &[("a", ua.as_str())]);
    std::fs::create_dir_all(&cfg.data_dir).unwrap();
    let mut store = Store::open(&cfg.store_path()).unwrap();
    identity::apply(&mut store, &cfg, &NoResolver, UnixMillis::now()).unwrap();
    sync(root, &cfg, &mut store);
    let mut ix = indexer(&cfg);
    ix.run_once(&store).unwrap();
    let (_, m) = served(&cfg.index_dir());
    assert_eq!(m.repo("plain/a").unwrap().default_branch, "refs/heads/main");
    a.set_head("refs/heads/dev");
    sync(root, &cfg, &mut store);
    let view = store.index_view().unwrap();
    assert_eq!(
        view[0].0.default_branch.as_deref(),
        Some("refs/heads/dev"),
        "the store follows the remote HEAD"
    );
    let out = ix.run_once(&store).unwrap();
    assert!(matches!(out, RunOutcome::Published { .. }), "{out:?}");
    let (_, m) = served(&cfg.index_dir());
    assert_eq!(m.repo("plain/a").unwrap().default_branch, "refs/heads/dev");
}

/// Review M1 (lane index-robust D1): a doc of the served overlay that
/// fails its checksum (disk corruption) does not stop publishing: the next
/// update reads that blob from the mirror, and the daemon compacts
/// (`corrupt_content`), which rebuilds the base from the mirrors too, so a
/// corrupt base doc is healed in the same run. Every doc then reads clean.
#[test]
fn a_corrupt_doc_does_not_stop_publishing_and_the_daemon_compacts() {
    let d = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).unwrap();
    let root = d.path();
    let a = Remote::init(&root.join("remotes/a.git"));
    let ua = format!("file://{}", a.dir.display());
    let repos = [("a", ua.as_str())];
    let c1 = a.commit(None, &[("x.txt", "lft_corrupt_base_doc\n")]);
    a.set_ref("refs/heads/main", &c1);
    let data = root.join("data");
    let cfg = config(&data, &repos);
    std::fs::create_dir_all(&cfg.data_dir).unwrap();
    let mut store = Store::open(&cfg.store_path()).unwrap();
    identity::apply(&mut store, &cfg, &NoResolver, UnixMillis::now()).unwrap();
    sync(root, &cfg, &mut store);
    let mut ix = indexer(&cfg);
    ix.cfg.compact.min_interval = std::time::Duration::ZERO;
    // No ratio fires on its own: only the repair does.
    ix.cfg.compact.overlay_doc_ratio = f64::MAX;
    ix.cfg.compact.overlay_byte_ratio = f64::MAX;
    ix.cfg.compact.update_cost_ratio = f64::MAX;
    ix.run_once(&store).unwrap();
    // An overlay doc.
    let c2 = a.commit(
        Some(&c1),
        &[
            ("x.txt", "lft_corrupt_base_doc\n"),
            ("y.txt", "lft_corrupt_overlay_doc\n"),
        ],
    );
    a.set_ref("refs/heads/main", &c2);
    sync(root, &cfg, &mut store);
    assert!(matches!(
        ix.run_once(&store).unwrap(),
        RunOutcome::Published {
            kind: RunKind::Updated,
            ..
        }
    ));
    // Corrupt one doc of the overlay and one of the base.
    let rec = snapshot::read_record(&cfg.index_dir()).unwrap().unwrap();
    let flip = |seg: &str, needle: &[u8]| {
        let p = cfg.index_dir().join(seg).join("content.bin");
        let mut b = std::fs::read(&p).unwrap();
        let at = b.windows(needle.len()).position(|w| w == needle).unwrap();
        b[at + 4] ^= 0x01;
        std::fs::write(&p, b).unwrap();
    };
    flip(
        &rec.overlay.as_ref().unwrap().dir,
        b"lft_corrupt_overlay_doc",
    );
    flip(&rec.base.dir, b"lft_corrupt_base_doc");
    // A change that keeps the overlay doc: the update would copy it.
    let c3 = a.commit(
        Some(&c2),
        &[
            ("x.txt", "lft_corrupt_base_doc\n"),
            ("y.txt", "lft_corrupt_overlay_doc\n"),
            ("z.txt", "lft_new\n"),
        ],
    );
    a.set_ref("refs/heads/main", &c3);
    sync(root, &cfg, &mut store);
    let out = ix.run_once(&store).unwrap();
    let RunOutcome::Published { kind, .. } = out else {
        panic!("a corrupt overlay doc must not stop publishing, got {out:?}");
    };
    assert_eq!(kind, RunKind::Compacted(CompactReason::CorruptContent));
    let s = lanternfish_index::Snapshot::open_pinned(&cfg.index_dir()).unwrap();
    let g = s.as_generation();
    for doc in 0..g.n_docs() {
        g.content(doc)
            .unwrap_or_else(|e| panic!("doc {doc}: {e:#}"));
    }
    drop(s);
    // Settled: the repair is not repeated.
    assert!(matches!(
        ix.run_once(&store).unwrap(),
        RunOutcome::Unchanged { .. }
    ));
}

/// LOW (a): an index from before per-document checksums (format 5) is
/// compacted once by the first run after the upgrade (`unchecked_base`),
/// even when nothing changed, and then served checked.
#[test]
fn a_format_5_base_is_compacted_once_after_the_upgrade() {
    use lanternfish_index::format::{
        FORMAT_VERSION, FORMAT_VERSION_NO_DOC_SUMS, Header, INDEX_FILE, SectionKind,
    };
    let d = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).unwrap();
    let root = d.path();
    let a = Remote::init(&root.join("remotes/a.git"));
    let ua = format!("file://{}", a.dir.display());
    let repos = [("a", ua.as_str())];
    let c1 = a.commit(None, &[("x.txt", "lft_upgrade\n")]);
    a.set_ref("refs/heads/main", &c1);
    let data = root.join("data");
    let cfg = config(&data, &repos);
    std::fs::create_dir_all(&cfg.data_dir).unwrap();
    let mut store = Store::open(&cfg.store_path()).unwrap();
    identity::apply(&mut store, &cfg, &NoResolver, UnixMillis::now()).unwrap();
    sync(root, &cfg, &mut store);
    let mut ix = indexer(&cfg);
    ix.cfg.compact.min_interval = std::time::Duration::ZERO;
    ix.run_once(&store).unwrap();
    assert!(matches!(
        ix.run_once(&store).unwrap(),
        RunOutcome::Unchanged { .. }
    ));
    // Rewrite the base as format 5, as the previous version wrote it.
    let rec = snapshot::read_record(&cfg.index_dir()).unwrap().unwrap();
    let path = cfg.index_dir().join(&rec.base.dir).join(INDEX_FILE);
    let mut bytes = std::fs::read(&path).unwrap();
    let mut h = Header::decode(&bytes).unwrap();
    assert_eq!(h.format_version, FORMAT_VERSION);
    let old_len = Header::encoded_len_for(h.format_version, h.sections.len());
    h.format_version = FORMAT_VERSION_NO_DOC_SUMS;
    h.sections.retain(|s| s.kind != SectionKind::DocSums);
    let enc = h.encode();
    bytes[..enc.len()].copy_from_slice(&enc);
    bytes[enc.len()..old_len].fill(0);
    std::fs::write(&path, bytes).unwrap();

    let mut ix = indexer(&cfg);
    ix.cfg.compact.min_interval = std::time::Duration::ZERO;
    let out = ix.run_once(&store).unwrap();
    assert!(
        matches!(
            out,
            RunOutcome::Published {
                kind: RunKind::Compacted(CompactReason::UncheckedBase),
                ..
            }
        ),
        "{out:?}"
    );
    let s = lanternfish_index::Snapshot::open_pinned(&cfg.index_dir()).unwrap();
    assert!(s.base().has_doc_sums());
    drop(s);
    assert!(matches!(
        ix.run_once(&store).unwrap(),
        RunOutcome::Unchanged { .. }
    ));
}

/// D1 scrub (owner decision): a corrupt doc in the *base* alone is not seen
/// by an update (it references base docs without reading them); the serve
/// role's scrub finds it and counts it in the cache's `VerifyTotals`; the
/// index loop's hook (`run.rs`: `Indexer::note_serve_failures` with the
/// count, before each run) sees it rise once, and the next run compacts,
/// with nothing else to do.
#[test]
fn a_base_doc_found_corrupt_by_the_scrub_is_healed_by_a_compaction() {
    let d = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).unwrap();
    let root = d.path();
    let a = Remote::init(&root.join("remotes/a.git"));
    let ua = format!("file://{}", a.dir.display());
    let repos = [("a", ua.as_str())];
    let c1 = a.commit(None, &[("x.txt", "lft_scrub_base_doc\n")]);
    a.set_ref("refs/heads/main", &c1);
    let data = root.join("data");
    let cfg = config(&data, &repos);
    std::fs::create_dir_all(&cfg.data_dir).unwrap();
    let mut store = Store::open(&cfg.store_path()).unwrap();
    identity::apply(&mut store, &cfg, &NoResolver, UnixMillis::now()).unwrap();
    sync(root, &cfg, &mut store);
    let mut ix = indexer(&cfg);
    ix.cfg.compact.min_interval = std::time::Duration::ZERO;
    ix.cfg.compact.overlay_doc_ratio = f64::MAX;
    ix.cfg.compact.overlay_byte_ratio = f64::MAX;
    ix.cfg.compact.update_cost_ratio = f64::MAX;
    ix.run_once(&store).unwrap();
    // Served (a cached generation, as the serve role holds it), then a
    // base byte goes bad on disk.
    // As run.rs serves: a cache with first-read verification and counters.
    let cache = std::sync::Arc::new(lanternfish_index::generation::SegmentCache::with_verify(
        lanternfish_index::reader::ContentVerify::FirstRead,
    ));
    let g =
        lanternfish_index::generation::Generation::open_current(&cfg.index_dir(), &cache).unwrap();
    let rec = snapshot::read_record(&cfg.index_dir()).unwrap().unwrap();
    let p = cfg.index_dir().join(&rec.base.dir).join("content.bin");
    // In place (no truncation under the live mapping).
    let b = std::fs::read(&p).unwrap();
    let at = b
        .windows(18)
        .position(|w| w == b"lft_scrub_base_doc")
        .unwrap()
        + 4;
    {
        use std::io::{Seek, SeekFrom, Write};
        let mut f = std::fs::OpenOptions::new().write(true).open(&p).unwrap();
        f.seek(SeekFrom::Start(at as u64)).unwrap();
        f.write_all(&[b[at] ^ 0x01]).unwrap();
    }
    // Nothing changed: the index role alone does not see it.
    assert!(matches!(
        ix.run_once(&store).unwrap(),
        RunOutcome::Unchanged { .. }
    ));
    // Nothing found yet: the index loop's hook (run.rs) does nothing.
    assert!(!ix.note_serve_failures(cache.verify_totals().failures()));
    let pass = lanternfish_index::scrub::scrub_once(&*cache);
    assert_eq!(pass.corrupt.len(), 1, "{pass:?}");
    drop(g);
    // run.rs, before each run: the serve role's failure count rose.
    assert_eq!(cache.verify_totals().scrub_failures, 1);
    assert!(ix.note_serve_failures(cache.verify_totals().failures()));
    // The same count again is not new.
    assert!(!ix.note_serve_failures(cache.verify_totals().failures()));
    let out = ix.run_once(&store).unwrap();
    let RunOutcome::Published { kind, .. } = out else {
        panic!("expected a compaction, got {out:?}");
    };
    assert_eq!(kind, RunKind::Compacted(CompactReason::CorruptContent));
    let s = lanternfish_index::Snapshot::open_pinned(&cfg.index_dir()).unwrap();
    let g = s.as_generation();
    for doc in 0..g.n_docs() {
        g.content(doc)
            .unwrap_or_else(|e| panic!("doc {doc}: {e:#}"));
    }
    drop(s);
    assert!(matches!(
        ix.run_once(&store).unwrap(),
        RunOutcome::Unchanged { .. }
    ));
}

/// Review LOW 3: a repair compaction that cannot succeed (here: the
/// mirrors are gone) does not fail the run or retry a full build every
/// round. The served generation stays, the repair backs off (with a
/// `repair_compaction_failed` warning) and the need is kept.
#[test]
fn a_failing_repair_backs_off_and_keeps_serving() {
    let d = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).unwrap();
    let root = d.path();
    let a = Remote::init(&root.join("remotes/a.git"));
    let ua = format!("file://{}", a.dir.display());
    let repos = [("a", ua.as_str())];
    let c1 = a.commit(None, &[("x.txt", "lft_backoff_doc\n")]);
    a.set_ref("refs/heads/main", &c1);
    let data = root.join("data");
    let cfg = config(&data, &repos);
    std::fs::create_dir_all(&cfg.data_dir).unwrap();
    let mut store = Store::open(&cfg.store_path()).unwrap();
    identity::apply(&mut store, &cfg, &NoResolver, UnixMillis::now()).unwrap();
    sync(root, &cfg, &mut store);
    let mut ix = indexer(&cfg);
    ix.cfg.compact.min_interval = std::time::Duration::ZERO;
    ix.run_once(&store).unwrap();
    let generation = snapshot::read_record(&cfg.index_dir())
        .unwrap()
        .unwrap()
        .generation;
    // The rebuild cannot read the mirrors.
    let mirrors = cfg.mirrors_root();
    let aside = root.join("mirrors-aside");
    std::fs::rename(&mirrors, &aside).unwrap();
    ix.note_corrupt_content();
    let out = ix.run_once(&store).unwrap();
    assert!(
        matches!(out, RunOutcome::Unchanged { .. }),
        "a failed repair keeps serving: {out:?}"
    );
    assert_eq!(ix.repair_backoff(), (1, true));
    // The next round does not try again inside the backoff.
    let out = ix.run_once(&store).unwrap();
    assert!(matches!(out, RunOutcome::Unchanged { .. }), "{out:?}");
    assert_eq!(ix.repair_backoff(), (1, true), "retried inside the backoff");
    assert_eq!(
        snapshot::read_record(&cfg.index_dir())
            .unwrap()
            .unwrap()
            .generation,
        generation
    );
    std::fs::rename(&aside, &mirrors).unwrap();
}
