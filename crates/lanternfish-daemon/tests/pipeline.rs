//! The sync → index pipeline in-process over `file://` fixture remotes
//! (design `e2e.md` §8, §11 slice 2): push, branch, tag, delete and
//! force-push become the served state; every step's generation equals a
//! fresh build of the store-derived manifest (incremental = rebuild);
//! held and withheld repos never stop the others; compaction, the disk
//! floor and the wake-up trigger.

mod common;

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;
use std::time::{Duration, Instant};

use common::Remote;
use lanternfish_core::Engine;
use lanternfish_core::manifest::Manifest;
use lanternfish_daemon::config::Config;
use lanternfish_daemon::identity::{self, NoResolver};
use lanternfish_daemon::indexer::{
    CompactInputs, CompactPolicy, CompactReason, HoldCause, Indexer, IndexerConfig, RunKind,
    RunOutcome, Trigger, Wake, WakeState, desired_manifest, is_format_mismatch, should_compact,
    trigger,
};
use lanternfish_daemon::sync::{
    HostSync, inventory, plain_budget, plain_perm_sweep, revive, run_host,
};
use lanternfish_index::refusal::{RebuildReason, needs_rebuild};
use lanternfish_index::snapshot;
use lanternfish_index::tamper::{self, Damage};
use lanternfish_scm::driver::SyncLoop;
use lanternfish_scm::fetch::{MARKER, mirror_dir};
use lanternfish_scm::gitx::{GitCred, GitOptions};
use lanternfish_scm::model::UnixMillis;
use lanternfish_scm::reconcile::Reconciler;
use lanternfish_scm::schedule::Scheduler;
use lanternfish_scm::store::{PermState, RepoState, Sinks, Store};
use rand::{Rng, SeedableRng};

fn test_git(root: &Path) -> GitOptions {
    let mut o = GitOptions::new(root.join("tmp"));
    o.extra_config.push("protocol.file.allow=always".into());
    o
}

struct Fx {
    cfg: Config,
    hs: HostSync,
    store: Store,
    ix: Indexer,
    wake: Wake,
}

fn config(root: &Path, repos: &[(&str, &str, Option<&str>)]) -> Config {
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
    for (path, url, default) in repos {
        t.push_str(&format!(
            "[[host.repo]]\npath = \"{path}\"\nurl = \"{url}\"\n{}",
            default.map_or(String::new(), |d| format!("default_branch = \"{d}\"\n"))
        ));
    }
    // Parsed, not validated: `file://` is refused by validation (tests
    // inject their own git options).
    Config::parse(&t).unwrap()
}

fn icfg(cfg: &Config) -> IndexerConfig {
    let mut c = IndexerConfig::from_config(cfg);
    c.disk_floor_bytes = 0;
    c
}

impl Fx {
    fn new(root: &Path, repos: &[(&str, &str, Option<&str>)]) -> Fx {
        let cfg = config(root, repos);
        std::fs::create_dir_all(&cfg.data_dir).unwrap();
        let hs = HostSync::plain(&cfg, &cfg.hosts[0], test_git(root)).unwrap();
        let mut store = Store::open(&cfg.store_path()).unwrap();
        identity::apply(&mut store, &cfg, &NoResolver, UnixMillis::now()).unwrap();
        let ix = Indexer::with_free_space(icfg(&cfg), Box::new(|_| Some(u64::MAX)));
        Fx {
            cfg,
            hs,
            store,
            ix,
            wake: Wake::default(),
        }
    }

    /// Reconcile every repo once, sweep permissions, apply grants.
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
        identity::apply(&mut self.store, &self.cfg, &NoResolver, UnixMillis::now()).unwrap();
    }

    fn index(&mut self) -> RunOutcome {
        self.ix.run_once(&self.store).unwrap()
    }

    fn index_dir(&self) -> PathBuf {
        self.cfg.index_dir()
    }

    fn served(&self) -> Manifest {
        let dir = self.index_dir();
        let rec = snapshot::read_record(&dir).unwrap().unwrap();
        snapshot::read_manifest_copy(&dir, &rec).unwrap().unwrap()
    }
}

fn walk(m: &Manifest) -> Vec<(String, String, String, String)> {
    let mut want = Vec::new();
    // The daemon's default content rules (D42: 2 MiB).
    let rules = lanternfish_core::SkipRules::with_max_content_bytes(
        lanternfish_core::DEFAULT_MAX_CONTENT_BYTES,
    )
    .unwrap();
    lanternfish_core::walk_manifest(m, &rules, |it| {
        if it.verdict.is_indexed() {
            want.push((
                it.occ.repo_id.clone(),
                it.occ.ref_name.clone(),
                it.occ.path.clone(),
                it.occ.blob.to_string(),
            ));
        }
        Ok(())
    })
    .unwrap();
    want.sort();
    want
}

/// The served generation equals the store's desired manifest, its
/// occurrences equal a walk of it, and they equal a fresh build's.
fn assert_converged(fx: &mut Fx, fresh_root: &Path, step: usize) {
    let (d, _) = fx.ix.desired(&fx.store).unwrap();
    let served = fx.served();
    assert_eq!(
        lanternfish_index::manifest_fingerprint(&served),
        lanternfish_index::manifest_fingerprint(&d.manifest),
        "step {step}: served manifest is the store's"
    );
    let snap = lanternfish_index::Snapshot::open(&fx.index_dir(), None).unwrap();
    snap.verify_content().unwrap();
    let got = snap.occurrences().unwrap();
    assert_eq!(
        got,
        walk(&served),
        "step {step}: occurrences equal the walk"
    );
    let fresh = fresh_root.join(format!("fresh-{step}"));
    std::fs::create_dir_all(&fresh).unwrap();
    let mut e = lanternfish_index::SpikeEngine::legacy_d2();
    e.index(&served, &fresh).unwrap();
    assert_eq!(
        e.snapshot().unwrap().occurrences().unwrap(),
        got,
        "step {step}: incremental equals rebuild"
    );
    std::fs::remove_dir_all(&fresh).unwrap();
}

fn contents(m: &Manifest) -> BTreeSet<(String, String, String)> {
    m.repos
        .iter()
        .flat_map(|r| {
            r.refs
                .iter()
                .map(|f| (r.repo_id.clone(), f.name.clone(), f.commit.clone()))
        })
        .collect()
}

/// Push, branch, tags, delete and force-push become the served state, and
/// every step equals a fresh build (E1; the incremental = rebuild
/// property at daemon level), over 30 seeded random steps.
#[test]
fn pipeline_follows_the_store_and_equals_a_rebuild() {
    let d = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).unwrap();
    let root = d.path();
    let names = ["alpha", "beta", "gamma"];
    let remotes: Vec<Remote> = names
        .iter()
        .map(|n| Remote::init(&root.join(format!("remotes/{n}.git"))))
        .collect();
    let urls: Vec<String> = remotes
        .iter()
        .map(|r| format!("file://{}", r.dir.display()))
        .collect();
    let repos: Vec<(&str, &str, Option<&str>)> = names
        .iter()
        .zip(&urls)
        .map(|(n, u)| (*n, u.as_str(), None))
        .collect();
    let mut fx = Fx::new(root, &repos);
    let mut n = 0u64;
    let token = |n: &mut u64| {
        *n += 1;
        format!("lft_token_{n:06}")
    };
    for r in &remotes {
        let c = r.commit(None, &[("a.txt", &token(&mut n))]);
        r.set_ref("refs/heads/main", &c);
    }
    fx.sync();
    assert!(matches!(
        fx.index(),
        RunOutcome::Published {
            kind: RunKind::Built,
            ..
        }
    ));
    assert_converged(&mut fx, root, 0);
    assert!(matches!(fx.index(), RunOutcome::Unchanged { .. }));

    let mut rng = rand_chacha::ChaCha8Rng::seed_from_u64(7);
    let mut saw = BTreeSet::new();
    for step in 1..=30 {
        let r = &remotes[rng.random_range(0..remotes.len())];
        let refs = r.refs();
        let main = refs["refs/heads/main"].clone();
        let what = rng.random_range(0..6);
        match what {
            0 => {
                // Advance main.
                let c = r.commit(
                    Some(&main),
                    &[("a.txt", &token(&mut n)), ("b.txt", &token(&mut n))],
                );
                r.set_ref("refs/heads/main", &c);
            }
            1 => {
                let c = r.commit(Some(&main), &[("f.txt", &token(&mut n))]);
                r.set_ref(&format!("refs/heads/feature/{step}"), &c);
            }
            2 => {
                let c = r.commit(Some(&main), &[("t.txt", &token(&mut n))]);
                let t = r.annotated_tag(&format!("v{step}"), &c);
                r.set_ref(&format!("refs/tags/v{step}"), &t);
                r.set_ref(&format!("refs/tags/light-{step}"), &main);
            }
            3 => {
                // Delete a non-default ref, if any.
                if let Some(x) = refs.keys().find(|k| *k != "refs/heads/main") {
                    r.delete_ref(x);
                }
            }
            4 => {
                // Force-push main to an unrelated commit.
                let c = r.commit(None, &[("forced.txt", &token(&mut n))]);
                r.set_ref("refs/heads/main", &c);
            }
            _ => {} // nothing changes: the run must be a no-op
        }
        saw.insert(what);
        fx.sync();
        let out = fx.index();
        if what == 5 {
            assert!(matches!(out, RunOutcome::Unchanged { .. }), "{out:?}");
        }
        assert_converged(&mut fx, root, step);
        // The served refs are exactly the remotes' (peeled for tags).
        let want: BTreeSet<(String, String)> = remotes
            .iter()
            .zip(names)
            .flat_map(|(r, nm)| {
                r.refs()
                    .into_keys()
                    .map(move |k| (format!("plain/{nm}"), k))
            })
            .collect();
        let got: BTreeSet<(String, String)> = contents(&fx.served())
            .into_iter()
            .map(|(a, b, _)| (a, b))
            .collect();
        assert_eq!(got, want, "step {step}");
    }
    assert!(saw.len() >= 5, "{saw:?}");
}

/// A repo removed from the config goes `gone` and leaves the index; put
/// back, it is revived (not stuck `gone` for good): fetched, indexed again
/// and out of `pending` after the next permission sweep.
#[test]
fn a_gone_repo_comes_back_when_configured_again() {
    let d = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).unwrap();
    let root = d.path();
    let a = Remote::init(&root.join("remotes/a.git"));
    let b = Remote::init(&root.join("remotes/b.git"));
    for r in [&a, &b] {
        let c = r.commit(None, &[("a.txt", "lft_gone_token")]);
        r.set_ref("refs/heads/main", &c);
    }
    let (ua, ub) = (
        format!("file://{}", a.dir.display()),
        format!("file://{}", b.dir.display()),
    );
    let both = [("a", ua.as_str(), None), ("b", ub.as_str(), None)];
    let repo_ids = |fx: &Fx| -> BTreeSet<String> {
        fx.served()
            .repos
            .iter()
            .map(|r| r.repo_id.clone())
            .collect()
    };
    let state_of_b = |fx: &Fx| {
        fx.store
            .repos_for_host(fx.hs.id())
            .unwrap()
            .into_iter()
            .find(|r| r.repo_id == "plain/b")
            .map(|r| (r.state, r.perm_state))
            .unwrap()
    };

    let mut fx = Fx::new(root, &both);
    fx.sync();
    fx.index();
    assert_eq!(
        repo_ids(&fx),
        BTreeSet::from(["plain/a".into(), "plain/b".into()])
    );
    drop(fx);

    let mut fx = Fx::new(root, &both[..1]);
    fx.sync();
    fx.index();
    assert_eq!(repo_ids(&fx), BTreeSet::from(["plain/a".to_string()]));
    assert_eq!(state_of_b(&fx).0, RepoState::Gone);
    drop(fx);

    let mut fx = Fx::new(root, &both);
    fx.sync();
    fx.index();
    assert_eq!(
        state_of_b(&fx),
        (RepoState::Active, PermState::Ok),
        "revived, and swept again"
    );
    assert_eq!(
        repo_ids(&fx),
        BTreeSet::from(["plain/a".into(), "plain/b".into()])
    );
    assert_converged(&mut fx, root, 0);
}

/// The first round reconciles every due repo before it signals the
/// first-start gate, not one capped tick: the permission sweep that
/// follows makes every repo visible, so the first generation must hold
/// them all. Five repos at two reconciles per tick.
#[test]
fn first_round_reconciles_every_repo_before_the_gate() {
    let d = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).unwrap();
    let root = d.path();
    let names = ["r1", "r2", "r3", "r4", "r5"];
    let remotes: Vec<Remote> = names
        .iter()
        .map(|n| Remote::init(&root.join(format!("remotes/{n}.git"))))
        .collect();
    for r in &remotes {
        let c = r.commit(None, &[("a.txt", "lft_first_round")]);
        r.set_ref("refs/heads/main", &c);
    }
    let urls: Vec<String> = remotes
        .iter()
        .map(|r| format!("file://{}", r.dir.display()))
        .collect();
    let repos: Vec<(&str, &str, Option<&str>)> = names
        .iter()
        .zip(&urls)
        .map(|(n, u)| (*n, u.as_str(), None))
        .collect();
    let mut fx = Fx::new(root, &repos);
    fx.hs.tick_max = 2;
    let stop = AtomicBool::new(false);
    let seen = std::cell::Cell::new(None);
    let after = |st: &mut Store| -> anyhow::Result<()> {
        if seen.get().is_none() {
            let mut with_tips = 0;
            for r in st.repos_for_host(fx.hs.id())? {
                if !st.ref_tips(&r.key)?.is_empty() {
                    with_tips += 1;
                }
            }
            seen.set(Some(with_tips));
        }
        stop.store(true, std::sync::atomic::Ordering::SeqCst);
        Ok(())
    };
    run_host(
        &fx.hs,
        &fx.cfg.store_path(),
        &fx.wake,
        &stop,
        Duration::from_millis(10),
        Duration::from_secs(3600),
        &after,
    )
    .unwrap();
    assert_eq!(
        seen.get(),
        Some(names.len()),
        "every repo has tips at the gate"
    );
}

/// Held and withheld repos (design §3.3 step 4): a repo whose default
/// branch is not among its refs is withheld; a repo whose mirror stops
/// binding is held at its served entry; a duplicate display name holds
/// both; the others keep updating.
#[test]
fn isolated_repos_never_stop_the_others() {
    let d = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).unwrap();
    let root = d.path();
    let a = Remote::init(&root.join("remotes/a.git"));
    let b = Remote::init(&root.join("remotes/b.git"));
    let c = Remote::init(&root.join("remotes/c.git"));
    let (ua, ub, uc) = (
        format!("file://{}", a.dir.display()),
        format!("file://{}", b.dir.display()),
        format!("file://{}", c.dir.display()),
    );
    let mut fx = Fx::new(
        root,
        &[
            ("a", &ua, None),
            ("b", &ub, None),
            // c's default branch never exists on the remote.
            ("c", &uc, Some("refs/heads/main")),
        ],
    );
    let a1 = a.commit(None, &[("x.txt", "lft_a_1")]);
    a.set_ref("refs/heads/main", &a1);
    let b1 = b.commit(None, &[("x.txt", "lft_b_1")]);
    b.set_ref("refs/heads/main", &b1);
    let c1 = c.commit(None, &[("x.txt", "lft_c_1")]);
    c.set_ref("refs/heads/dev", &c1);
    fx.sync();
    fx.index();
    let iso = fx.ix.last_isolated.clone();
    assert_eq!(iso.len(), 1, "{iso:?}");
    assert_eq!(iso[0].repo_id, "plain/c");
    assert_eq!(iso[0].cause, HoldCause::DefaultBranchNotAmongRefs);
    assert!(!iso[0].held, "never served: withheld");
    let served = fx.served();
    assert!(served.repo("plain/c").is_none());
    assert!(served.repo("plain/a").is_some() && served.repo("plain/b").is_some());

    // b's mirror stops binding (its marker names another key): b is held
    // at its served entry while a moves on.
    let a2 = a.commit(Some(&a1), &[("x.txt", "lft_a_2")]);
    a.set_ref("refs/heads/main", &a2);
    let b2 = b.commit(Some(&b1), &[("x.txt", "lft_b_2")]);
    b.set_ref("refs/heads/main", &b2);
    fx.sync();
    let bkey = fx.hs.plain_host().unwrap().metas()[1].key.clone();
    let akey = fx.hs.plain_host().unwrap().metas()[0].key.clone();
    let bm = mirror_dir(&fx.cfg.mirrors_root(), &bkey);
    let marker = std::fs::read(bm.join(MARKER)).unwrap();
    std::fs::write(
        bm.join(MARKER),
        serde_json::json!({"repo_key": akey.encode()}).to_string(),
    )
    .unwrap();
    fx.index();
    let served = fx.served();
    assert_eq!(served.repo("plain/a").unwrap().refs[0].commit, a2);
    assert_eq!(served.repo("plain/b").unwrap().refs[0].commit, b1, "held");
    assert!(
        fx.ix
            .last_isolated
            .iter()
            .any(|i| i.repo_id == "plain/b" && i.held && i.cause == HoldCause::MirrorUnbound)
    );
    std::fs::write(bm.join(MARKER), marker).unwrap();
    fx.index();
    assert_eq!(fx.served().repo("plain/b").unwrap().refs[0].commit, b2);

    // A duplicate display name (a rename race) holds both keys; each held
    // entry stays bound to its own mirror.
    let mut view = fx.store.index_view().unwrap();
    for (r, _) in &mut view {
        if r.repo_id == "plain/a" {
            r.repo_id = "plain/b".into();
        }
    }
    let served = fx.served();
    let dd = desired_manifest(
        &view,
        &fx.cfg.mirrors_root(),
        Some(&served),
        &mut Default::default(),
    );
    let dup: Vec<_> = dd
        .isolated
        .iter()
        .filter(|i| i.cause == HoldCause::DuplicateRepoId)
        .collect();
    assert_eq!(dup.len(), 2, "{:?}", dd.isolated);
    let held_b = dd.manifest.repo("plain/b").unwrap();
    assert_eq!(
        held_b.mirror_path,
        mirror_dir(&fx.cfg.mirrors_root(), &bkey)
    );
    assert!(dd.manifest.repo("plain/a").is_none());
    dd.manifest.validate().unwrap();
}

/// A tip git cannot list within its limits isolates its own repository:
/// held at the served entry, or withheld when it never had one. The others
/// keep being indexed, and the repository comes back with its next tip.
#[test]
fn a_tip_too_large_to_list_stops_no_other_repo() {
    let d = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).unwrap();
    let root = d.path();
    let [a, b, c] = ["a", "b", "c"].map(|n| Remote::init(&root.join(format!("remotes/{n}.git"))));
    let [ua, ub, uc] = [&a, &b, &c].map(|r| format!("file://{}", r.dir.display()));
    let mut fx = Fx::new(
        root,
        &[("a", &ua, None), ("b", &ub, None), ("c", &uc, None)],
    );
    let a1 = a.commit(None, &[("x.txt", "lft_a_1")]);
    a.set_ref("refs/heads/main", &a1);
    let b1 = b.commit(None, &[("x.txt", "lft_b_1")]);
    b.set_ref("refs/heads/main", &b1);
    // c's first tip already is too large.
    c.set_ref("refs/heads/main", &c.commit_too_large_to_list(None));
    fx.sync();
    fx.index();
    let iso = |fx: &Fx| -> Vec<(String, &'static str, bool)> {
        fx.ix
            .last_isolated
            .iter()
            .map(|i| (i.repo_id.clone(), i.cause.as_str(), i.held))
            .collect()
    };
    let withheld_c = ("plain/c".to_string(), "git_limit", false);
    assert_eq!(iso(&fx), std::slice::from_ref(&withheld_c));
    let served = fx.served();
    assert!(served.repo("plain/c").is_none());
    assert!(served.repo("plain/a").is_some() && served.repo("plain/b").is_some());

    // b's next tip is: b stays at b1 while a moves on.
    let a2 = a.commit(Some(&a1), &[("x.txt", "lft_a_2")]);
    a.set_ref("refs/heads/main", &a2);
    let big = b.commit_too_large_to_list(Some(&b1));
    b.set_ref("refs/heads/main", &big);
    fx.sync();
    fx.index();
    let held_b = ("plain/b".to_string(), "git_limit", true);
    assert_eq!(iso(&fx), [held_b, withheld_c.clone()]);
    let served = fx.served();
    assert_eq!(served.repo("plain/a").unwrap().refs[0].commit, a2);
    assert_eq!(served.repo("plain/b").unwrap().refs[0].commit, b1);

    let b3 = b.commit(Some(&big), &[("x.txt", "lft_b_3")]);
    b.set_ref("refs/heads/main", &b3);
    fx.sync();
    fx.index();
    assert_eq!(iso(&fx), [withheld_c]);
    assert_eq!(fx.served().repo("plain/b").unwrap().refs[0].commit, b3);
}

fn isolated(fx: &Fx) -> Vec<(&str, &'static str, bool)> {
    let i = fx.ix.last_isolated.iter();
    i.map(|i| (i.repo_id.as_str(), i.cause.as_str(), i.held))
        .collect()
}

fn commit_of<'a>(m: &'a Manifest, repo: &str) -> &'a str {
    &m.repo(repo).unwrap().refs[0].commit
}

/// `n` files, each of its own content.
fn files(n: usize, word: &str) -> Vec<(String, String)> {
    (0..n)
        .map(|i| (format!("{word}{i:03}"), format!("{word} {i}\n")))
        .collect()
}

fn commit_files(r: &Remote, parent: Option<&str>, files: &[(String, String)]) -> String {
    let f: Vec<(&str, &str)> = files.iter().map(|(n, b)| (&**n, &**b)).collect();
    r.commit(parent, &f)
}

/// Two repositories, `a` and `b`, with a first commit each.
fn two(root: &Path) -> (Fx, [Remote; 2], [String; 2]) {
    let r = ["a", "b"].map(|n| Remote::init(&root.join(format!("remotes/{n}.git"))));
    let [ua, ub] = [&r[0], &r[1]].map(|r| format!("file://{}", r.dir.display()));
    let fx = Fx::new(root, &[("a", &ua, None), ("b", &ub, None)]);
    let first = [0, 1].map(|i| {
        let c = commit_files(&r[i], None, &files(5, "first"));
        r[i].set_ref("refs/heads/main", &c);
        c
    });
    (fx, r, first)
}

/// Refs that are each small enough and together too much isolate their
/// repository, at every start of the daemon again, and stop no other.
#[test]
fn refs_too_large_together_stop_no_other_repo() {
    let d = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).unwrap();
    let (mut fx, [a, b], [a1, b1]) = two(d.path());
    fx.ix.cfg.limits.repo.paths = 40;
    fx.sync();
    fx.index();
    assert_eq!(isolated(&fx), []);

    for i in 0..3 {
        let c = commit_files(&b, None, &files(20, &format!("b{i}_")));
        b.set_ref(&format!("refs/heads/more{i}"), &c);
    }
    let a2 = commit_files(&a, Some(&a1), &files(6, "second"));
    a.set_ref("refs/heads/main", &a2);
    fx.sync();
    fx.index();
    assert_eq!(isolated(&fx), [("plain/b", "git_limit", true)]);
    let served = fx.served();
    assert_eq!(commit_of(&served, "plain/a"), a2);
    assert_eq!(served.repo("plain/b").unwrap().refs.len(), 1);
    assert_eq!(commit_of(&served, "plain/b"), b1);

    let limits = fx.ix.cfg.limits;
    fx.ix = Indexer::with_free_space(icfg(&fx.cfg), Box::new(|_| Some(u64::MAX)));
    fx.ix.cfg.limits = limits;
    let a3 = commit_files(&a, Some(&a2), &files(7, "third"));
    a.set_ref("refs/heads/main", &a3);
    fx.sync();
    fx.index();
    assert_eq!(isolated(&fx), [("plain/b", "git_limit", true)]);
    assert_eq!(commit_of(&fx.served(), "plain/a"), a3);
}

/// Changes an overlay has no room for wait for a full build, held at what
/// is served, while others move on; when one is due they are in it.
#[test]
fn changes_too_large_for_an_overlay_get_a_new_base() {
    let d = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).unwrap();
    let (mut fx, [a, b], [a1, b1]) = two(d.path());
    fx.ix.cfg.limits.overlay_repo.entries = 30;
    fx.sync();
    fx.index();
    let b2 = commit_files(&b, Some(&b1), &files(40, "second"));
    b.set_ref("refs/heads/main", &b2);
    let a2 = commit_files(&a, Some(&a1), &files(6, "second"));
    a.set_ref("refs/heads/main", &a2);
    fx.sync();
    fx.index();
    assert_eq!(isolated(&fx), [("plain/b", "waits_for_rebuild", true)]);
    let served = fx.served();
    assert_eq!(commit_of(&served, "plain/a"), a2);
    assert_eq!(commit_of(&served, "plain/b"), b1);

    // Due, and asked for again by another push.
    fx.ix.cfg.compact.min_interval = Duration::ZERO;
    let b3 = commit_files(&b, Some(&b2), &files(41, "third"));
    b.set_ref("refs/heads/main", &b3);
    fx.sync();
    let r = fx.index();
    assert!(
        matches!(
            r,
            RunOutcome::Published {
                kind: RunKind::Compacted(CompactReason::OverlayFull),
                held: 0,
                withheld: 0,
                ..
            }
        ),
        "{r:?}"
    );
    assert_eq!(commit_of(&fx.served(), "plain/b"), b3);
    assert_converged(&mut fx, &d.path().join("fresh"), 0);
}

/// End the test when one run makes more than `most` attempts to write.
fn bound_attempts(fx: &mut Fx, most: usize) {
    let n = std::sync::atomic::AtomicUsize::new(0);
    fx.ix.on_phase = Some(Box::new(move |_| {
        let n = n.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        assert!(n < most, "attempt {n} of one run");
    }));
}

/// What is served can be over the bounds of an overlay: they are lower
/// than when it was written, or it was written without any. That stops no
/// other repository, and drops nothing.
#[test]
fn a_served_overlay_over_the_bounds_stops_no_other_repo() {
    for whole in [false, true] {
        let d = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).unwrap();
        let (mut fx, [a, b], [a1, b1]) = two(d.path());
        fx.sync();
        fx.index();
        let a2 = commit_files(&a, Some(&a1), &files(40, "second"));
        a.set_ref("refs/heads/main", &a2);
        fx.sync();
        fx.index();
        fx.ix.cfg.limits.overlay_repo.entries = 30;
        if whole {
            fx.ix.cfg.limits.overlay.entries = 30;
        }
        bound_attempts(&mut fx, 20);
        let b2 = commit_files(&b, Some(&b1), &files(6, "second"));
        b.set_ref("refs/heads/main", &b2);
        fx.sync();
        fx.index();
        assert_eq!(isolated(&fx), []);
        let served = fx.served();
        assert_eq!(commit_of(&served, "plain/a"), a2);
        assert_eq!(commit_of(&served, "plain/b"), b2);
        assert_converged(&mut fx, &d.path().join("fresh"), 0);

        // A change of its own waits for a full build; b's do not.
        bound_attempts(&mut fx, 20);
        let a3 = commit_files(&a, Some(&a2), &files(41, "third"));
        a.set_ref("refs/heads/main", &a3);
        let b3 = commit_files(&b, Some(&b2), &files(7, "third"));
        b.set_ref("refs/heads/main", &b3);
        fx.sync();
        fx.index();
        assert_eq!(isolated(&fx), [("plain/a", "waits_for_rebuild", true)]);
        let served = fx.served();
        assert_eq!(commit_of(&served, "plain/a"), a2);
        assert_eq!(commit_of(&served, "plain/b"), b3);
    }
}

/// Any pushes to many repositories, of sizes around every bound, with
/// restarts, little disk space and full builds that are due or not: a run
/// ends after few attempts, and each repository is either served as it is
/// on its host or named with a cause that is true, at what was served.
#[test]
fn runs_end_and_say_what_they_left_out_whatever_is_pushed() {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicU64, Ordering};
    const REPOS: usize = 6;
    const PATHS: usize = 40;
    const LISTING: usize = 35;
    let sizes = [1, 2, 9, 10, 11, 19, 20, 21, 29, 30, 31, 34, 35, 36, 40, 41];
    let mut saw = BTreeSet::new();
    for seed in 0..3 {
        let mut rng = rand_chacha::ChaCha8Rng::seed_from_u64(seed);
        let d = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).unwrap();
        let root = d.path();
        let names: Vec<String> = (0..REPOS).map(|i| format!("r{i}")).collect();
        let remotes: Vec<Remote> = names
            .iter()
            .map(|n| Remote::init(&root.join(format!("remotes/{n}.git"))))
            .collect();
        let urls: Vec<String> = remotes
            .iter()
            .map(|r| format!("file://{}", r.dir.display()))
            .collect();
        let repos: Vec<_> = names
            .iter()
            .zip(&urls)
            .map(|(n, u)| (n.as_str(), u.as_str(), None))
            .collect();
        let mut fx = Fx::new(root, &repos);
        let free = Arc::new(AtomicU64::new(u64::MAX));
        let start = |cfg: &Config| {
            let f = Arc::clone(&free);
            let get = move |_: &Path| Some(f.load(Ordering::Relaxed));
            Indexer::with_free_space(icfg(cfg), Box::new(get))
        };
        fx.ix = start(&fx.cfg);
        // Ref names to their files, as `(word, number)`.
        let mut tips: Vec<std::collections::BTreeMap<&str, (&str, usize)>> =
            vec![Default::default(); REPOS];
        // Whether a wait for a full build can have begun in this process.
        let mut waited = false;
        for step in 0..14 {
            for i in 0..REPOS {
                if step > 0 && rng.random_bool(0.6) {
                    continue;
                }
                let name = match step {
                    0 => "refs/heads/main",
                    _ => ["refs/heads/main", "refs/heads/x"][rng.random_range(0..2)],
                };
                let word = ["one", "two"][rng.random_range(0..2)];
                let n = sizes[rng.random_range(0..sizes.len())];
                let c = commit_files(&remotes[i], None, &files(n, word));
                remotes[i].set_ref(name, &c);
                tips[i].insert(name, (word, n));
            }
            if rng.random_bool(0.3) {
                fx.ix = start(&fx.cfg);
                waited = false;
                saw.insert("restart".to_owned());
            }
            // The first generations are from before there were bounds.
            if step >= 2 {
                let l = &mut fx.ix.cfg.limits;
                l.repo.paths = PATHS as u64;
                l.repo.listing_entries = LISTING as u64;
                l.overlay_repo.entries = 30;
                l.overlay.entries = 60;
                l.overlay_repo.path_bytes = 6 * 29;
                l.overlay.path_bytes = 6 * 58;
            }
            let due = rng.random_bool(0.5);
            fx.ix.cfg.compact.min_interval = Duration::from_secs(if due { 0 } else { 3600 });
            let room = rng.random_bool(0.7);
            free.store(if room { u64::MAX } else { 1 }, Ordering::Relaxed);
            waited |= !(due && room);
            fx.sync();
            let dir = fx.index_dir();
            let before = (step > 0).then(|| fx.served());
            bound_attempts(&mut fx, 8 * REPOS + 2);
            fx.index();
            let at = format!("seed {seed} step {step}");
            assert!(dir.join("CURRENT").exists(), "{at}");
            let served = fx.served();
            for i in 0..REPOS {
                let id = format!("plain/{}", names[i]);
                let now = served.repo(&id);
                let out = isolated(&fx).into_iter().find(|x| x.0 == id);
                let Some((_, cause, held)) = out else {
                    let now = now.unwrap_or_else(|| panic!("{at}: {id} is gone unsaid"));
                    let now: std::collections::BTreeMap<_, _> =
                        now.refs.iter().map(|r| (&r.name, &r.commit)).collect();
                    let host = remotes[i].refs();
                    assert_eq!(now, host.iter().collect(), "{at}: {id} is old unsaid");
                    continue;
                };
                saw.insert(format!("{cause} {held}"));
                let was = before.as_ref().and_then(|m| m.repo(&id));
                assert_eq!(now.is_some(), held, "{at}: {id}");
                if held {
                    assert_eq!(now, was, "{at}: {id}");
                }
                match cause {
                    "git_limit" => {
                        let mut words = std::collections::BTreeMap::new();
                        for (word, n) in tips[i].values() {
                            let most: &mut usize = words.entry(word).or_default();
                            *most = (*most).max(*n);
                        }
                        let paths: usize = words.values().sum();
                        let list = tips[i].values().map(|t| t.1).max().unwrap();
                        assert!(paths > PATHS || list > LISTING, "{at}: {id} fits");
                    }
                    "waits_for_rebuild" => {
                        assert!(waited, "{at}: {id} waits for nothing");
                        assert!(held || was.is_none(), "{at}: {id} dropped to wait");
                    }
                    other => panic!("{at}: {id}: {other}"),
                }
            }
            let snap = lanternfish_index::Snapshot::open(&dir, None).unwrap();
            assert_eq!(snap.occurrences().unwrap(), walk(&served), "{at}");
        }
        // Nothing of this lasts once there is room.
        fx.ix = Indexer::with_free_space(icfg(&fx.cfg), Box::new(|_| Some(u64::MAX)));
        fx.index();
        assert_eq!(isolated(&fx), []);
        assert_converged(&mut fx, &root.join("fresh"), 0);
    }
    let want = [
        "git_limit false",
        "git_limit true",
        "restart",
        "waits_for_rebuild true",
    ];
    assert!(want.iter().all(|w| saw.contains(*w)), "{saw:?}");
}

/// A full build is taken to need this long for the repository `id`.
fn build_takes(id: &str, t: Duration) {
    let mut all = lanternfish_index::limits::TEST_BUILD_TIME.lock().unwrap();
    all.insert(id.to_owned(), t);
}

/// The attempts of the runs since: `"build"`, `"update"`, ...
fn attempts(fx: &mut Fx) -> std::sync::Arc<std::sync::Mutex<Vec<&'static str>>> {
    let seen = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    let to = std::sync::Arc::clone(&seen);
    fx.ix.on_phase = Some(Box::new(move |p| to.lock().unwrap().push(p)));
    seen
}

/// A repository a full build takes too long for is left out of it and said;
/// the others are built, and no later run tries it again soon, whatever is
/// pushed to it.
#[test]
fn a_repo_that_takes_too_long_is_built_without() {
    let d = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).unwrap();
    let (mut fx, [a, b], [a1, b1]) = two(d.path());
    build_takes("plain/b", Duration::from_secs(15 * 60));
    let seen = attempts(&mut fx);
    fx.sync();
    fx.index();
    let without = [("plain/b", "build_time", false)];
    assert_eq!(isolated(&fx), without);
    assert_eq!(commit_of(&fx.served(), "plain/a"), a1);
    assert!(fx.served().repo("plain/b").is_none());
    assert_eq!(std::mem::take(&mut *seen.lock().unwrap()), ["build"; 2]);

    let a2 = commit_files(&a, Some(&a1), &files(6, "second"));
    a.set_ref("refs/heads/main", &a2);
    let b2 = commit_files(&b, Some(&b1), &files(6, "second"));
    b.set_ref("refs/heads/main", &b2);
    fx.sync();
    fx.index();
    assert_eq!(isolated(&fx), without);
    assert_eq!(commit_of(&fx.served(), "plain/a"), a2);
    assert_eq!(std::mem::take(&mut *seen.lock().unwrap()), ["update"]);

    // After a restart it is tried again, and is there if it is fast now.
    build_takes("plain/b", Duration::ZERO);
    fx.ix = Indexer::with_free_space(icfg(&fx.cfg), Box::new(|_| Some(u64::MAX)));
    fx.index();
    assert_eq!(isolated(&fx), []);
    assert_eq!(commit_of(&fx.served(), "plain/b"), b2);
}

/// What is served of such a repository stays while no full build has to
/// run: its own change waits, and a compaction is put off, longer each
/// time. Updates go on for all, it included.
#[test]
fn a_served_repo_that_takes_too_long_stays() {
    let d = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).unwrap();
    let (mut fx, [a, b], [mut a1, mut b1]) = two(d.path());
    fx.sync();
    fx.index();
    build_takes("plain/b", Duration::from_secs(15 * 60));
    let seen = attempts(&mut fx);
    fx.ix.cfg.compact.min_interval = Duration::ZERO;
    let mut push = |fx: &mut Fx, n: usize, word: &str| {
        for (r, tip) in [(&a, &mut a1), (&b, &mut b1)] {
            *tip = commit_files(r, Some(tip), &files(n, word));
            r.set_ref("refs/heads/main", tip);
        }
        fx.sync();
        fx.index();
        let phases = std::mem::take(&mut *seen.lock().unwrap());
        (a1.clone(), b1.clone(), phases)
    };
    for (i, word) in ["second", "third"].into_iter().enumerate() {
        let (a, b, phases) = push(&mut fx, 6, word);
        let want: &[_] = if i == 0 {
            &["update", "compact"]
        } else {
            &["update"]
        };
        assert_eq!(phases, want);
        assert_eq!(isolated(&fx), []);
        assert_eq!(fx.ix.compactions_over_limit(), 1);
        let served = fx.served();
        assert_eq!(commit_of(&served, "plain/a"), a);
        assert_eq!(commit_of(&served, "plain/b"), b);
    }
    // Known to be slow: its change is not worth a full build without it.
    let was = fx.served();
    fx.ix.cfg.limits.overlay_repo.entries = 30;
    b_only(&mut fx, &b, 40);
    assert_eq!(*seen.lock().unwrap(), ["update"]);
    assert_eq!(isolated(&fx), [("plain/b", "waits_for_rebuild", true)]);
    assert_eq!(fx.served().repo("plain/b"), was.repo("plain/b"));

    // Not known yet: tried once, and then as before.
    fx.ix = Indexer::with_free_space(icfg(&fx.cfg), Box::new(|_| Some(u64::MAX)));
    fx.ix.cfg.compact.min_interval = Duration::ZERO;
    fx.ix.cfg.limits.overlay_repo.entries = 30;
    let seen = attempts(&mut fx);
    b_only(&mut fx, &b, 41);
    assert_eq!(*seen.lock().unwrap(), ["update", "rebuild"]);
    assert_eq!(isolated(&fx), [("plain/b", "build_time", true)]);
    assert_eq!(fx.served().repo("plain/b"), was.repo("plain/b"));
    assert_eq!(fx.served().repo("plain/a"), was.repo("plain/a"));

    // No compaction was tried, so none is waiting; it would read b again.
    assert_eq!(fx.ix.compactions_over_limit(), 0);
    seen.lock().unwrap().clear();
    let a4 = commit_files(&a, Some(&a1), &files(6, "fourth"));
    a.set_ref("refs/heads/main", &a4);
    fx.sync();
    fx.index();
    assert!(seen.lock().unwrap().iter().all(|p| *p == "update"));
    assert_eq!(commit_of(&fx.served(), "plain/a"), a4);
}

/// Push `n` new files to `r` and index.
fn b_only(fx: &mut Fx, r: &Remote, n: usize) {
    let c = commit_files(r, None, &files(n, "large"));
    r.set_ref("refs/heads/main", &c);
    fx.sync();
    fx.index();
}

/// A repository that was indexed and that a later full build refuses stays
/// served as it is while updates do; only a full build that has to run
/// leaves it out, and says so.
#[test]
fn a_repo_refused_later_is_served_until_a_full_build_must_run() {
    let d = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).unwrap();
    let (mut fx, [a, b], [a1, _]) = two(d.path());
    let b2 = commit_files(&b, None, &files(50, "large"));
    b.set_ref("refs/heads/main", &b2);
    fx.sync();
    fx.index();
    fx.ix.cfg.limits.repo.paths = 40;
    fx.ix.cfg.compact.min_interval = Duration::ZERO;
    // An update large enough for a compaction, which cannot read b.
    let a2 = commit_files(&a, Some(&a1), &files(30, "second"));
    a.set_ref("refs/heads/main", &a2);
    fx.sync();
    let r = fx.index();
    let updated = |r: &RunOutcome| {
        matches!(
            r,
            RunOutcome::Published {
                kind: RunKind::Updated,
                withheld: 0,
                ..
            }
        )
    };
    assert!(updated(&r), "{r:?}");
    let both = |fx: &Fx, a: &str| {
        let served = fx.served();
        assert_eq!(commit_of(&served, "plain/a"), a);
        assert_eq!(commit_of(&served, "plain/b"), b2);
        let snap = lanternfish_index::Snapshot::open(&fx.index_dir(), None).unwrap();
        assert_eq!(snap.occurrences().unwrap(), walk(&served));
    };
    both(&fx, &a2);

    // The compaction is not tried again at the next push.
    assert_eq!(fx.ix.compactions_over_limit(), 1);
    let seen = attempts(&mut fx);
    let a2 = commit_files(&a, Some(&a2), &files(30, "next"));
    a.set_ref("refs/heads/main", &a2);
    fx.sync();
    let r = fx.index();
    assert!(updated(&r), "{r:?}");
    assert_eq!(*seen.lock().unwrap(), ["update"]);
    both(&fx, &a2);

    // A new tip of its own that is too large too: held at b2.
    let b3 = commit_files(&b, Some(&b2), &files(51, "larger"));
    b.set_ref("refs/heads/main", &b3);
    let a3 = commit_files(&a, Some(&a2), &files(31, "third"));
    a.set_ref("refs/heads/main", &a3);
    fx.sync();
    fx.index();
    assert_eq!(isolated(&fx), [("plain/b", "git_limit", true)]);
    both(&fx, &a3);

    // An overlay with no room for a's next change: a full build, without b.
    fx.ix.cfg.limits.overlay_repo.entries = 20;
    let a4 = commit_files(&a, Some(&a3), &files(32, "fourth"));
    a.set_ref("refs/heads/main", &a4);
    fx.sync();
    let r = fx.index();
    assert!(
        matches!(
            r,
            RunOutcome::Published {
                kind: RunKind::Compacted(CompactReason::OverlayFull),
                held: 0,
                withheld: 1,
                ..
            }
        ),
        "{r:?}"
    );
    assert_eq!(isolated(&fx), [("plain/b", "git_limit", false)]);
    let served = fx.served();
    assert_eq!(commit_of(&served, "plain/a"), a4);
    assert!(served.repo("plain/b").is_none());

    // And it is back with a tip that can be read.
    let b4 = commit_files(&b, Some(&b3), &files(5, "small"));
    b.set_ref("refs/heads/main", &b4);
    fx.sync();
    fx.index();
    assert_eq!(isolated(&fx), []);
    assert_eq!(commit_of(&fx.served(), "plain/b"), b4);
}

/// The compaction decision (design §3.4) and its wiring: an update whose
/// overlay crosses the ratio compacts when the interval allows; never
/// before `min_interval`; never without disk headroom.
#[test]
fn compaction_policy() {
    let p = CompactPolicy {
        min_interval: Duration::from_secs(60),
        ..CompactPolicy::default()
    };
    let x = CompactInputs {
        base_docs: 100,
        overlay_docs: 6,
        base_bytes: 1000,
        overlay_bytes: 50,
        last_update: Some(Duration::from_secs(1)),
        last_full_build: Some(Duration::from_secs(10)),
        since_compact: Duration::from_secs(61),
        free_bytes: Some(10_000),
        floor_bytes: 100,
        nav_unavailable: false,
        unchecked_base: false,
        corrupt_seen: false,
    };
    assert_eq!(should_compact(&p, &x), Some(CompactReason::OverlayDocs));
    let y = CompactInputs {
        overlay_docs: 1,
        ..x
    };
    assert_eq!(should_compact(&p, &y), None);
    let y = CompactInputs {
        overlay_docs: 1,
        overlay_bytes: 200,
        ..x
    };
    assert_eq!(should_compact(&p, &y), Some(CompactReason::OverlayBytes));
    let y = CompactInputs {
        overlay_docs: 1,
        last_update: Some(Duration::from_secs(3)),
        ..x
    };
    assert_eq!(should_compact(&p, &y), Some(CompactReason::UpdateCost));
    let y = CompactInputs {
        since_compact: Duration::from_secs(59),
        ..x
    };
    assert_eq!(should_compact(&p, &y), None, "min_interval");
    let y = CompactInputs {
        free_bytes: Some(1100),
        ..x
    };
    assert_eq!(should_compact(&p, &y), None, "headroom");
    let y = CompactInputs {
        free_bytes: None,
        ..x
    };
    assert_eq!(should_compact(&p, &y), None, "unknown free space");
    let y = CompactInputs {
        overlay_docs: 0,
        overlay_bytes: 0,
        ..x
    };
    assert_eq!(should_compact(&p, &y), None, "no overlay");

    // Wired: ratio 0 and no interval compact after every update.
    let d = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).unwrap();
    let root = d.path();
    let a = Remote::init(&root.join("remotes/a.git"));
    let ua = format!("file://{}", a.dir.display());
    let mut fx = Fx::new(root, &[("a", &ua, None)]);
    let a1 = a.commit(None, &[("x.txt", "lft_1")]);
    a.set_ref("refs/heads/main", &a1);
    fx.sync();
    fx.index();
    fx.ix.cfg.compact.overlay_doc_ratio = 0.0;
    fx.ix.cfg.compact.min_interval = Duration::from_secs(3600);
    let a2 = a.commit(Some(&a1), &[("x.txt", "lft_2")]);
    a.set_ref("refs/heads/main", &a2);
    fx.sync();
    assert!(
        matches!(
            fx.index(),
            RunOutcome::Published {
                kind: RunKind::Updated,
                ..
            }
        ),
        "min_interval holds the compaction"
    );
    fx.ix.cfg.compact.min_interval = Duration::ZERO;
    let a3 = a.commit(Some(&a2), &[("x.txt", "lft_3")]);
    a.set_ref("refs/heads/main", &a3);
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
    let rec = snapshot::read_record(&fx.index_dir()).unwrap().unwrap();
    assert!(rec.overlay.is_none(), "compacted: base only");
    assert_converged(&mut fx, root, 1);
}

/// The disk floor skips the run and keeps the old generation serving.
#[test]
fn disk_floor_holds_the_old_generation() {
    let d = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).unwrap();
    let root = d.path();
    let a = Remote::init(&root.join("remotes/a.git"));
    let ua = format!("file://{}", a.dir.display());
    let mut fx = Fx::new(root, &[("a", &ua, None)]);
    let a1 = a.commit(None, &[("x.txt", "lft_1")]);
    a.set_ref("refs/heads/main", &a1);
    fx.sync();
    fx.index();
    let before = snapshot::read_record(&fx.index_dir()).unwrap().unwrap();
    let a2 = a.commit(Some(&a1), &[("x.txt", "lft_2")]);
    a.set_ref("refs/heads/main", &a2);
    fx.sync();
    let mut low = Indexer::with_free_space(fx.ix.cfg.clone(), Box::new(|_| Some(1 << 20)));
    low.cfg.disk_floor_bytes = 1 << 30;
    assert!(matches!(
        low.run_once(&fx.store).unwrap(),
        RunOutcome::DiskFloor { .. }
    ));
    let mut unknown = Indexer::with_free_space(fx.ix.cfg.clone(), Box::new(|_| None));
    unknown.cfg.disk_floor_bytes = 1;
    assert!(matches!(
        unknown.run_once(&fx.store).unwrap(),
        RunOutcome::DiskFloor { .. }
    ));
    assert_eq!(
        snapshot::read_record(&fx.index_dir()).unwrap().unwrap(),
        before
    );
    assert!(matches!(fx.index(), RunOutcome::Published { .. }));
}

/// The trigger (design §3.4): debounce after the last wake-up, bounded by
/// `max_delay` after the first; the resync backstop; failure backoff.
#[test]
fn trigger_debounces_and_bounds_the_delay() {
    let d = tempfile::tempdir().unwrap();
    let cfg = config(d.path(), &[]);
    let mut c = IndexerConfig::from_config(&cfg);
    c.debounce = Duration::from_millis(100);
    c.max_delay = Duration::from_millis(1000);
    c.resync = Duration::from_secs(60);
    let t0 = Instant::now();
    let ms = |n: u64| t0 + Duration::from_millis(n);
    let mut st = WakeState {
        first: None,
        last: None,
        last_run: Some(t0),
        backoff_until: None,
        scheduled: None,
        stop: false,
    };
    assert_eq!(trigger(&st, ms(10), &c), Trigger::WaitUntil(t0 + c.resync));
    st.first = Some(ms(0));
    st.last = Some(ms(0));
    assert_eq!(trigger(&st, ms(50), &c), Trigger::WaitUntil(ms(100)));
    assert_eq!(trigger(&st, ms(100), &c), Trigger::Run);
    // A steady stream of wake-ups defers to max_delay, never longer.
    st.last = Some(ms(990));
    assert_eq!(trigger(&st, ms(995), &c), Trigger::WaitUntil(ms(1000)));
    assert_eq!(trigger(&st, ms(1000), &c), Trigger::Run);
    // Resync with nothing dirty.
    st.first = None;
    st.last = None;
    assert_eq!(trigger(&st, t0 + c.resync, &c), Trigger::Run);
    // A first start runs at once.
    st.last_run = None;
    assert_eq!(trigger(&st, ms(0), &c), Trigger::Run);
    // Backoff wins over everything.
    st.backoff_until = Some(ms(5000));
    st.first = Some(ms(0));
    st.last = Some(ms(0));
    assert_eq!(trigger(&st, ms(200), &c), Trigger::WaitUntil(ms(5000)));
}

/// A burst of wake-ups becomes one run (batching), and the sinks always
/// acknowledge (E2).
#[test]
fn a_burst_of_wakeups_is_one_run() {
    use lanternfish_scm::sink::RefChangeSink;
    let d = tempfile::tempdir().unwrap();
    let cfg = config(d.path(), &[]);
    let mut c = IndexerConfig::from_config(&cfg);
    c.debounce = Duration::from_millis(150);
    c.max_delay = Duration::from_secs(10);
    c.resync = Duration::from_secs(3600);
    let wake = std::sync::Arc::new(Wake::default());
    // The first start runs at once.
    assert!(wake.wait_due(&c));
    let stop = std::sync::Arc::new(AtomicBool::new(false));
    // The whole burst lands before the wait, so scheduling noise cannot
    // split it.
    for _ in 0..10 {
        RefChangeSink::deliver(wake.as_ref(), &[]).unwrap();
        wake.signal();
    }
    let t = Instant::now();
    assert!(wake.wait_due(&c));
    assert!(
        t.elapsed() >= Duration::from_millis(100),
        "ran before the debounce"
    );
    // Nothing dirty now: the next wait only ends on stop.
    let w = wake.clone();
    let s2 = stop.clone();
    let h = std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(300));
        s2.store(true, std::sync::atomic::Ordering::SeqCst);
        w.stop();
    });
    assert!(!wake.wait_due(&c), "no second run for one burst");
    h.join().unwrap();
}

/// D42 upgrade (content-rules design §14): a binary whose configured
/// content rules differ from the served generation's keeps serving the old
/// generation under the old rules, then rebuilds fully under the
/// configured rules (`content_rules` run). Nothing mixes: a snapshot held
/// open across the rebuild still answers under its own rules.
///
/// Review M2: without the disk headroom for a second base the rebuild is
/// deferred (`disk_headroom`), and the run goes on as an ordinary update
/// under the served rules, so new content still arrives.
///
/// Review M1: the rebuild takes the publish lock itself. While a reader
/// holds it (resolving `CURRENT`), the rebuild publishes nothing and
/// collects nothing. A busy lock is transient (`lock_busy`): no backoff,
/// no failure count, so the very next run retries, however many runs in a
/// row found it busy; it rebuilds as soon as the lock is free. (The
/// /readyz side is `pipeline_bin.rs`, through the daemon's own operator
/// source.)
#[test]
fn changed_content_rules_rebuild_while_the_old_generation_serves() {
    use lanternfish_core::SkipRules;
    const MIB: usize = 1 << 20;
    let d = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).unwrap();
    let root = d.path();
    let r = Remote::init(&root.join("remotes/alpha.git"));
    // 1.5 MiB of text: path-only under LEGACY_D2, content under 2 MiB.
    let mut mid = String::from("MID_MARKER\n");
    while mid.len() < MIB + MIB / 2 {
        mid.push_str("filler filler filler filler filler filler filler\n");
    }
    let c = r.commit(None, &[("mid.txt", &mid), ("small.txt", "SMALL_MARKER\n")]);
    r.set_ref("refs/heads/main", &c);
    let url = format!("file://{}", r.dir.display());
    let mut fx = Fx::new(root, &[("alpha", url.as_str(), None)]);
    let configured = fx.cfg.content_rules().unwrap();
    assert_eq!(
        configured.max_file_size,
        lanternfish_core::DEFAULT_MAX_CONTENT_BYTES
    );

    // The old binary: LEGACY_D2.
    let mut old = icfg(&fx.cfg);
    old.rules = SkipRules::LEGACY_D2;
    fx.ix = Indexer::with_free_space(old, Box::new(|_| Some(u64::MAX)));
    fx.sync();
    assert!(matches!(
        fx.index(),
        RunOutcome::Published {
            kind: RunKind::Built,
            ..
        }
    ));
    let paths = |s: &lanternfish_index::Snapshot| -> Vec<String> {
        s.occurrences()
            .unwrap()
            .into_iter()
            .map(|(_, _, p, _)| p)
            .collect()
    };
    let blob_of = |s: &lanternfish_index::Snapshot, path: &str| -> String {
        s.occurrences()
            .unwrap()
            .into_iter()
            .find(|(_, _, p, _)| p == path)
            .map(|(_, _, _, b)| b)
            .unwrap_or_default()
    };
    let old_snap = lanternfish_index::Snapshot::open(&fx.index_dir(), None).unwrap();
    assert_eq!(
        old_snap.as_generation().content_rules(),
        &SkipRules::LEGACY_D2
    );
    assert_eq!(paths(&old_snap), ["small.txt"]);

    // M2: the new binary (default 2 MiB) on a disk without headroom for a
    // second base. A push arrives; the run is an ordinary update under the
    // served rules, and the rebuild is deferred, with the reason.
    let c2 = r.commit(
        Some(&c),
        &[("mid.txt", &mid), ("small.txt", "SMALL2_MARKER\n")],
    );
    r.set_ref("refs/heads/main", &c2);
    fx.sync();
    fx.ix = Indexer::with_free_space(icfg(&fx.cfg), Box::new(|_| Some(1)));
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
    assert_eq!(fx.ix.rules_rebuild_deferred(), Some("disk_headroom"));
    let upd = lanternfish_index::Snapshot::open(&fx.index_dir(), None).unwrap();
    assert_eq!(upd.as_generation().content_rules(), &SkipRules::LEGACY_D2);
    assert_eq!(paths(&upd), ["small.txt"]);
    assert_ne!(
        blob_of(&upd, "small.txt"),
        blob_of(&old_snap, "small.txt"),
        "the push arrived while the rebuild was deferred"
    );
    drop(upd);
    assert!(matches!(fx.index(), RunOutcome::Unchanged { .. }));
    assert_eq!(fx.ix.rules_rebuild_deferred(), Some("disk_headroom"));

    // A rebuild that fails for a real cause (here: an index directory it
    // cannot write) publishes nothing and backs off: the next run is an
    // ordinary one under the served rules, not a rebuild every round.
    {
        use std::os::unix::fs::PermissionsExt;
        let dir = fx.index_dir();
        let before = snapshot::read_record(&dir).unwrap().unwrap();
        fx.ix = Indexer::with_free_space(icfg(&fx.cfg), Box::new(|_| Some(u64::MAX)));
        let mode = std::fs::metadata(&dir).unwrap().permissions();
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o555)).unwrap();
        let r = fx.ix.run_once(&fx.store);
        std::fs::set_permissions(&dir, mode).unwrap();
        let err = r.expect_err("the rebuild cannot write");
        assert!(!lanternfish_daemon::indexer::is_lock_busy(&err), "{err:#}");
        assert!(matches!(fx.index(), RunOutcome::Unchanged { .. }));
        assert_eq!(
            fx.ix.rules_rebuild_deferred(),
            Some("backoff_after_failure")
        );
        assert_eq!(snapshot::read_record(&dir).unwrap().unwrap(), before);
    }

    // M1: headroom now, but a reader holds the publish lock (as one
    // resolving `CURRENT` does). The rebuild must not clean, publish or
    // collect under it: the run fails, `CURRENT` and every segment it
    // names stay.
    fx.ix = Indexer::with_free_space(icfg(&fx.cfg), Box::new(|_| Some(u64::MAX)));
    let dir = fx.index_dir();
    let before = snapshot::read_record(&dir).unwrap().unwrap();
    let reader = lanternfish_index::locks::publish_lock(
        &dir,
        lanternfish_core::LeaseMode::Shared,
        "test reader resolving CURRENT",
    )
    .unwrap();
    // Busy on three runs in a row: each fails, publishes and collects
    // nothing, and backs off nothing.
    for _ in 0..3 {
        let err = fx
            .ix
            .run_once(&fx.store)
            .expect_err("a rules rebuild must wait for the publish lock");
        assert!(format!("{err:#}").contains("publish lock"), "{err:#}");
        assert!(lanternfish_daemon::indexer::is_lock_busy(&err), "{err:#}");
        assert_eq!(fx.ix.rules_rebuild_deferred(), Some("lock_busy"));
        assert_eq!(snapshot::read_record(&dir).unwrap().unwrap(), before);
        assert!(dir.join(&before.base.dir).is_dir());
        if let Some(o) = &before.overlay {
            assert!(dir.join(&o.dir).is_dir());
        }
    }
    drop(reader);
    // The lock is free: the very next run (same indexer, no restart)
    // rebuilds.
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
    assert_eq!(fx.ix.rules_rebuild_deferred(), None);
    // The snapshot held open across every run still answers under its own
    // rules.
    assert_eq!(
        old_snap.as_generation().content_rules(),
        &SkipRules::LEGACY_D2
    );
    assert_eq!(paths(&old_snap), ["small.txt"]);
    old_snap.verify_content().unwrap();
    // The new generation: configured rules, the 1.5 MiB file has content.
    let new_snap = lanternfish_index::Snapshot::open(&fx.index_dir(), None).unwrap();
    assert_eq!(new_snap.as_generation().content_rules(), &configured);
    assert_eq!(paths(&new_snap), ["mid.txt", "small.txt"]);
    // Converged: the next run is a no-op.
    assert!(matches!(fx.index(), RunOutcome::Unchanged { .. }));
}

/// R67 L4: after a rebuild's publish the daemon removes exactly the
/// directory it moved aside, never another `index.old-*` beside it (an
/// operator's own, `security-gaps.md` tells them to make one), and still
/// removes one a crash left between the move and the publish.
#[test]
fn only_the_directory_moved_aside_is_removed() {
    let d = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).unwrap();
    let root = d.path();
    let a = Remote::init(&root.join("remotes/a.git"));
    let ua = format!("file://{}", a.dir.display());
    let mut fx = Fx::new(root, &[("a", &ua, None)]);
    let tip = a.commit(None, &[("x.txt", "lft_0")]);
    a.set_ref("refs/heads/main", &tip);
    fx.sync();
    assert!(matches!(fx.index(), RunOutcome::Published { .. }));
    let dir = fx.index_dir();
    let name = dir.file_name().unwrap().to_string_lossy().into_owned();
    let operators = dir.with_file_name(format!("{name}.old-1"));
    std::fs::create_dir_all(operators.join("segments")).unwrap();
    std::fs::write(operators.join("CURRENT"), "kept by hand").unwrap();
    // Nothing recorded: nothing removed.
    assert!(fx.ix.remove_moved_aside().is_empty());
    // A crash between the move and the publish: the next daemon's publish
    // still removes it.
    let crashed = fx.ix.move_aside(false).unwrap().to;
    assert!(matches!(fx.index(), RunOutcome::Published { .. }));
    let ours = fx.ix.move_aside(false).unwrap().to;
    assert!(matches!(fx.index(), RunOutcome::Published { .. }));
    let removed = fx.ix.remove_moved_aside();
    let mut paths: Vec<_> = removed
        .iter()
        .map(|(p, e)| (p.clone(), e.clone()))
        .collect();
    paths.sort();
    let mut want = vec![(crashed.clone(), None), (ours.clone(), None)];
    want.sort();
    assert_eq!(paths, want);
    assert!(!crashed.exists() && !ours.exists());
    assert!(
        operators.join("CURRENT").is_file(),
        "the operator's copy must stay"
    );
    assert!(fx.ix.remove_moved_aside().is_empty());
    assert!(operators.is_dir());
}

/// R67, design decision on kept directories (option b): at most one kept
/// directory. A second kept rebuild replaces the first (removing it, and
/// saying which), a publish never removes the kept one, and an operator's
/// own `index.old-*` survives both.
#[test]
fn a_kept_rebuild_replaces_the_previous_kept_directory_only() {
    let d = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).unwrap();
    let root = d.path();
    let a = Remote::init(&root.join("remotes/a.git"));
    let ua = format!("file://{}", a.dir.display());
    let mut fx = Fx::new(root, &[("a", &ua, None)]);
    let tip = a.commit(None, &[("x.txt", "lft_0")]);
    a.set_ref("refs/heads/main", &tip);
    fx.sync();
    assert!(matches!(fx.index(), RunOutcome::Published { .. }));
    let dir = fx.index_dir();
    let name = dir.file_name().unwrap().to_string_lossy().into_owned();
    let operators = dir.with_file_name(format!("{name}.old-x"));
    std::fs::create_dir_all(&operators).unwrap();
    std::fs::write(operators.join("CURRENT"), "kept by hand").unwrap();
    let olds = || {
        let mut v: Vec<String> = std::fs::read_dir(dir.parent().unwrap())
            .unwrap()
            .flatten()
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .filter(|n| n.starts_with(&format!("{name}.old-")))
            .collect();
        v.sort();
        v
    };

    let first = fx.ix.move_aside(true).unwrap();
    assert!(first.replaced.is_none());
    assert!(matches!(fx.index(), RunOutcome::Published { .. }));
    assert!(fx.ix.remove_moved_aside().is_empty(), "a kept one stays");
    assert!(first.to.is_dir());

    std::thread::sleep(std::time::Duration::from_millis(5));
    let second = fx.ix.move_aside(true).unwrap();
    assert_eq!(second.replaced, Some(first.to.clone()));
    assert!(matches!(fx.index(), RunOutcome::Published { .. }));
    assert!(fx.ix.remove_moved_aside().is_empty());
    assert!(!first.to.exists() && second.to.is_dir());
    let mut want = vec![
        format!("{name}.old-x"),
        second
            .to
            .file_name()
            .unwrap()
            .to_string_lossy()
            .into_owned(),
    ];
    want.sort();
    assert_eq!(olds(), want, "exactly one kept directory, the newer one");
    assert!(
        operators.join("CURRENT").is_file(),
        "the operator's copy stays"
    );

    // An ordinary rebuild leaves the kept one and removes its own.
    let third = fx.ix.move_aside(false).unwrap();
    assert!(third.replaced.is_none());
    assert!(matches!(fx.index(), RunOutcome::Published { .. }));
    assert_eq!(fx.ix.remove_moved_aside(), vec![(third.to.clone(), None)]);
    assert_eq!(olds(), want);
}

/// R67 (third design review): replacing the kept directory never leaves
/// a moment where the previous kept copy is gone and the new one is not
/// recorded, and a previous kept copy that cannot be removed refuses the
/// move (its space was counted as free) instead of landing below the
/// floor. Every step of `move_aside` is failed in turn, as a crash there.
#[test]
fn replacing_the_kept_directory_is_crash_safe_and_never_below_the_floor() {
    use lanternfish_daemon::indexer::MOVED_ASIDE_SUFFIX;
    let d = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).unwrap();
    let root = d.path();
    let a = Remote::init(&root.join("remotes/a.git"));
    let ua = format!("file://{}", a.dir.display());
    let mut fx = Fx::new(root, &[("a", &ua, None)]);
    let tip = a.commit(None, &[("x.txt", "lft_0")]);
    a.set_ref("refs/heads/main", &tip);
    fx.sync();
    assert!(matches!(fx.index(), RunOutcome::Published { .. }));
    let dir = fx.index_dir();
    let name = dir.file_name().unwrap().to_string_lossy().into_owned();
    let marker = dir.with_file_name(format!("{name}{MOVED_ASIDE_SUFFIX}"));
    let kept_line = || {
        std::fs::read_to_string(&marker)
            .unwrap_or_default()
            .lines()
            .find_map(|l| l.strip_prefix("kept\t").map(str::to_owned))
    };
    let olds = || {
        std::fs::read_dir(dir.parent().unwrap())
            .unwrap()
            .flatten()
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .filter(|n| n.starts_with(&format!("{name}.old-")))
            .count()
    };
    for step in ["recorded", "remove", "removed", "cleared"] {
        let prev = fx.ix.move_aside(true).unwrap().to;
        assert!(matches!(fx.index(), RunOutcome::Published { .. }));
        fx.ix.remove_moved_aside();
        assert_eq!(olds(), 1, "{step}");
        std::thread::sleep(std::time::Duration::from_millis(5));
        fx.ix.set_move_aside_fault(Some(Box::new(move |s| {
            if s == step {
                anyhow::bail!("fault at {s}")
            }
            Ok(())
        })));
        let e = fx.ix.move_aside(true).unwrap_err();
        // Never moved after a failure: no landing below the floor.
        assert!(dir.is_dir(), "{step}: the index must not move: {e:#}");
        // No window: the previous kept copy is on disk, or the record
        // already names the new kept one (and the suspect bytes are still
        // in the index directory).
        let recorded = kept_line();
        assert!(
            prev.exists() || recorded.as_deref().is_some_and(|k| !prev.ends_with(k)),
            "{step}: previous kept copy gone and the new one unrecorded"
        );
        if step == "remove" {
            assert!(prev.exists(), "a failed removal keeps it");
            assert!(format!("{e:#}").contains("could not be removed"), "{e:#}");
        }
        // The next attempt completes the replacement.
        fx.ix.set_move_aside_fault(None);
        let next = fx.ix.move_aside(true).unwrap();
        assert!(matches!(fx.index(), RunOutcome::Published { .. }));
        fx.ix.remove_moved_aside();
        assert!(!prev.exists() && next.to.is_dir(), "{step}");
        assert_eq!(olds(), 1, "{step}: exactly one kept directory");
        assert!(next.to.ends_with(kept_line().unwrap()), "{step}");
        std::fs::remove_dir_all(&next.to).unwrap();
    }
}

/// R67 (`status/rollback.md`): whatever a newer release or builder writes
/// into the index (each [`RebuildReason`], written by hand with its
/// checksums fixed up) is a format mismatch to the daemon, at the index
/// role's probe and at the serve role's open alike, so the daemon rebuilds
/// (`index.on_format_mismatch = "rebuild"`) instead of exiting and
/// restarting forever. The remedy then works: the old directory is moved
/// aside, a fresh generation is built and served, and the moved-aside
/// directory is deleted after that publish. Damage no release writes is not
/// a mismatch: it stays fatal and names itself.
#[test]
fn a_newer_release_index_is_rebuilt_and_damage_stays_loud() {
    let d = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).unwrap();
    let root = d.path();
    let a = Remote::init(&root.join("remotes/a.git"));
    let ua = format!("file://{}", a.dir.display());
    let mut fx = Fx::new(root, &[("a", &ua, None)]);
    let mut tip = a.commit(None, &[("x.txt", "lft_0")]);
    a.set_ref("refs/heads/main", &tip);
    fx.sync();
    assert!(matches!(fx.index(), RunOutcome::Published { .. }));
    let dir = fx.index_dir();
    let mut step = 0;
    // A new commit and an update: the generation has a base and an overlay
    // with docs, as an update leaves it.
    let mut with_overlay = |fx: &mut Fx| {
        step += 1;
        let body = format!("lft_{step}");
        tip = a.commit(Some(&tip), &[(&format!("f{step}.txt"), body.as_str())]);
        a.set_ref("refs/heads/main", &tip);
        fx.sync();
        assert!(matches!(fx.index(), RunOutcome::Published { .. }));
        let rec = snapshot::read_record(&dir).unwrap().unwrap();
        assert!(rec.overlay.as_ref().is_some_and(|o| o.docs > 0), "{rec:?}");
        rec.manifest_fingerprint
    };
    let serve_open = |dir: &Path| {
        lanternfish_server::snapshot::CurrentSource::open(dir, None)
            .map(drop)
            .expect_err("the serve open must refuse")
    };
    for reason in RebuildReason::ALL {
        with_overlay(&mut fx);
        tamper::future_release(&dir, reason).unwrap();
        let probe = fx.ix.probe_current().unwrap_err();
        assert!(is_format_mismatch(&probe), "{reason:?}: {probe:#}");
        assert_eq!(needs_rebuild(&probe), Some(reason));
        let serve = serve_open(&dir);
        assert!(is_format_mismatch(&serve), "{reason:?}: {serve:#}");
        // The index role's remedy (`run.rs` `index_loop_with`).
        let aside = fx.ix.move_aside(reason.keeps_old()).unwrap().to;
        assert!(aside.is_dir() && !dir.exists());
        assert!(matches!(fx.index(), RunOutcome::Published { .. }));
        fx.ix.probe_current().unwrap();
        lanternfish_server::snapshot::CurrentSource::open(&dir, None).unwrap();
        let removed = fx.ix.remove_moved_aside();
        if reason.keeps_old() {
            // Kept for the operator: never removed by the daemon.
            assert!(removed.is_empty(), "{reason:?}: {removed:?}");
            assert!(aside.is_dir(), "{reason:?}");
            std::fs::remove_dir_all(&aside).unwrap();
        } else {
            assert_eq!(removed.len(), 1, "{removed:?}");
            assert!(removed[0].1.is_none() && !aside.exists());
        }
    }
    for damage in Damage::ALL {
        with_overlay(&mut fx);
        tamper::damage(&dir, damage).unwrap();
        // Loud: fatal, or rebuilt with the old directory kept.
        let probe = fx.ix.probe_current().unwrap_err();
        let kept = needs_rebuild(&probe);
        assert!(
            kept.is_none_or(RebuildReason::keeps_old),
            "{damage:?}: {probe:#}"
        );
        let serve = serve_open(&dir);
        assert_eq!(needs_rebuild(&serve), kept, "{damage:?}: {serve:#}");
        // Back to a servable index for the next case.
        let aside = fx.ix.move_aside(kept.is_some()).unwrap().to;
        assert!(matches!(fx.index(), RunOutcome::Published { .. }));
        fx.ix.remove_moved_aside();
        assert_eq!(aside.exists(), kept.is_some(), "{damage:?}");
        let _ = std::fs::remove_dir_all(&aside);
    }
}
