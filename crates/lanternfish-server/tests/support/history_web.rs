//! The S2 history fixture (`lanternfish_core::fixtures::history`) served
//! as an index, for the web UI's history pages (`web_history.rs`, slice
//! S3). The manifest is the one `history_tools.rs` builds: `main` and
//! `v1` visible to bob, the hidden branches (when a [`Hidden`] variant has
//! them) served and hidden from bob by his rules, and optionally the
//! annotated tags served peeled.

#![allow(dead_code)]

use std::path::Path;
use std::process::Stdio;
use std::sync::{Arc, Mutex, OnceLock};

use lanternfish_core::fixtures::history::{self as hfx, Hidden, HistoryFixture};
use lanternfish_core::git::hardened_git;
use lanternfish_core::{Engine, HashAlgo, Manifest, RefEntry, RepoEntry};
use lanternfish_index::SpikeEngine;
use lanternfish_server::admission::Budgets;
use lanternfish_server::clock::{Clock, ManualClock};
use lanternfish_server::core::{Core, CoreConfig};
use lanternfish_server::history::HistoryConfig;
use lanternfish_server::snapshot::{IndexSnapshot, SpikeSnapshot, StaticSource};
use lanternfish_server::toolset::Toolset;
use lanternfish_server::visibility::{RefSetVisibility, Visibility};

pub const REPO: &str = "fixtures/history";
pub const REPO_Q: &str = "fixtures%2Fhistory";

pub struct Built {
    _dir: tempfile::TempDir,
    pub fx: HistoryFixture,
    pub snap: Arc<dyn IndexSnapshot>,
}

pub fn git_out(dir: &Path, args: &[&str]) -> String {
    let out = hardened_git()
        .arg("--git-dir")
        .arg(dir)
        .args(args)
        .stderr(Stdio::null())
        .output()
        .unwrap();
    assert!(out.status.success(), "git {args:?}");
    String::from_utf8(out.stdout).unwrap().trim().to_owned()
}

fn manifest(fx: &HistoryFixture, serve_tags: bool) -> Manifest {
    let mut refs = vec![
        ("refs/heads/main".to_owned(), fx.main.clone()),
        ("refs/tags/v1".to_owned(), fx.v1.clone()),
    ];
    for h in ["hidden", "hidden2"] {
        if let Some(c) = fx.commits.get(h) {
            refs.push((format!("refs/heads/{h}"), c.clone()));
        }
    }
    if serve_tags {
        for t in ["hidden-annotated", "hidden-on-visible"] {
            let name = format!("refs/tags/{t}");
            let peeled = git_out(&fx.git_dir, &["rev-parse", &format!("{name}^{{commit}}")]);
            refs.push((name, peeled));
        }
    }
    refs.sort();
    let refs = refs
        .into_iter()
        .map(|(name, commit)| RefEntry {
            root_tree: git_out(&fx.git_dir, &["rev-parse", &format!("{commit}^{{tree}}")]),
            name,
            commit,
        })
        .collect();
    let m = Manifest {
        format_version: lanternfish_core::manifest::MANIFEST_FORMAT_VERSION,
        tier: "fixtures".into(),
        repos: vec![RepoEntry {
            repo_id: REPO.into(),
            host: "fixtures.local".into(),
            clone_url: String::new(),
            mirror_path: fx.git_dir.clone(),
            hash_algo: HashAlgo::Sha1,
            default_branch: "refs/heads/main".into(),
            refs,
        }],
    };
    m.validate().unwrap();
    m
}

fn build_with(v: Hidden, serve_tags: bool) -> Built {
    let dir = crate::web::dirs::static_tempdir();
    let fx = hfx::build(&dir.path().join("repo"), HashAlgo::Sha1, v).unwrap();
    let m = manifest(&fx, serve_tags);
    let idx = dir.path().join("index");
    std::fs::create_dir_all(&idx).unwrap();
    SpikeEngine::legacy_d2().index(&m, &idx).unwrap();
    let snap: Arc<dyn IndexSnapshot> = Arc::new(SpikeSnapshot::open(&m, &idx, 1).unwrap());
    Built {
        _dir: dir,
        fx,
        snap,
    }
}

/// One build per (variant, tags served), shared by the tests that read.
pub fn built(v: Hidden, serve_tags: bool) -> &'static Built {
    type Cache = Mutex<Vec<((Hidden, bool), &'static Built)>>;
    static B: OnceLock<Cache> = OnceLock::new();
    let key = (v, serve_tags);
    let m = B.get_or_init(|| Mutex::new(Vec::new()));
    let mut g = m.lock().unwrap();
    if let Some((_, b)) = g.iter().find(|(h, _)| *h == key) {
        return b;
    }
    let b: &'static Built = Box::leak(Box::new(build_with(v, serve_tags)));
    g.push((key, b));
    b
}

/// alice sees everything; bob `main` and `v1` only (as `history_tools.rs`).
pub fn rules() -> Arc<dyn Visibility> {
    let alice: &[&str] = &["fixtures/*"];
    let bob: &[&str] = &[
        "fixtures/history@refs/heads/main",
        "fixtures/history@refs/tags/v1",
    ];
    Arc::new(
        RefSetVisibility::from_rules([("alice", alice), ("bob", bob)], ManualClock::fixed().now())
            .unwrap(),
    )
}

/// A core over `snap` with history on or off.
pub fn history_core(snap: &Arc<dyn IndexSnapshot>, history: bool, show_emails: bool) -> Core {
    history_core_with(snap, history, show_emails, Budgets::default())
}

/// [`history_core`] with `budgets` (a small `response_bytes` makes the
/// history tools page).
pub fn history_core_with(
    snap: &Arc<dyn IndexSnapshot>,
    history: bool,
    show_emails: bool,
    budgets: Budgets,
) -> Core {
    Core::with_config(
        Arc::new(StaticSource::new(snap.clone())),
        rules(),
        Arc::new(ManualClock::fixed()),
        CoreConfig {
            toolset: Toolset::default().with_history(history).unwrap(),
            budgets,
            history: HistoryConfig {
                show_emails,
                ..Default::default()
            },
            ..Default::default()
        },
    )
}
