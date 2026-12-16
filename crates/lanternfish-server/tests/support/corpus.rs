//! A small synthetic corpus of real git mirrors, an index and a dependency
//! graph over it (shared by the agent-tool tests). Identities are
//! `@example.test`; nothing touches the network.

#![allow(dead_code)]

use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;

use lanternfish_core::{Engine, HashAlgo, Manifest, RefEntry, RepoEntry};
use lanternfish_deps::{EcosystemParser, ExtractCache, Limits};
use lanternfish_index::SpikeEngine;
use lanternfish_server::snapshot::{IndexSnapshot, SpikeSnapshot};

/// `(path, content)`.
pub type Files = Vec<(&'static str, String)>;
/// `(branch, files)`.
pub type Branch = (&'static str, Files);
/// `(repo id, default branch, branches)`.
pub type RepoSpec = (&'static str, &'static str, Vec<Branch>);

pub fn git(dir: &Path, args: &[&str]) -> String {
    let out = Command::new("git")
        .current_dir(dir)
        .args([
            "-c",
            "maintenance.auto=false",
            "-c",
            "gc.auto=0",
            "-c",
            "gc.autoDetach=false",
            "-c",
            "init.defaultBranch=main",
            "-c",
            "commit.gpgsign=false",
        ])
        .args(args)
        .env("GIT_AUTHOR_NAME", "t")
        .env("GIT_AUTHOR_EMAIL", "t@example.test")
        .env("GIT_COMMITTER_NAME", "t")
        .env("GIT_COMMITTER_EMAIL", "t@example.test")
        .env("GIT_AUTHOR_DATE", "2026-01-01T00:00:00Z")
        .env("GIT_COMMITTER_DATE", "2026-01-01T00:00:00Z")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("HOME", dir)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8(out.stdout).unwrap().trim().to_string()
}

/// Build one bare mirror per repo (one orphan commit per branch) under
/// `root` and return the manifest.
pub fn make_corpus(root: &Path, tier: &str, specs: Vec<RepoSpec>) -> Manifest {
    make_corpus_bytes(
        root,
        tier,
        specs
            .into_iter()
            .map(|(id, default, branches)| {
                let branches = branches
                    .into_iter()
                    .map(|(b, files)| {
                        let files = files.into_iter().map(|(p, c)| (p, c.into_bytes()));
                        (b, files.collect())
                    })
                    .collect();
                (id, default, branches)
            })
            .collect(),
    )
}

/// `(repo id, default branch, branches)` with file contents as bytes (not
/// necessarily UTF-8).
pub type RawRepoSpec = (
    &'static str,
    &'static str,
    Vec<(&'static str, Vec<(&'static str, Vec<u8>)>)>,
);

/// [`make_corpus`] with file contents as bytes.
pub fn make_corpus_bytes(root: &Path, tier: &str, specs: Vec<RawRepoSpec>) -> Manifest {
    let mut repos = Vec::new();
    for (id, default, branches) in specs {
        let name = id.replace('/', "_");
        let work = root.join("work").join(&name);
        std::fs::create_dir_all(&work).unwrap();
        git(&work, &["init", "-q"]);
        for (branch, files) in &branches {
            git(&work, &["checkout", "-q", "--orphan", branch]);
            let _ = Command::new("git")
                .current_dir(&work)
                .args(["rm", "-rq", "--cached", "."])
                .output();
            for entry in std::fs::read_dir(&work).unwrap() {
                let p = entry.unwrap().path();
                if p.file_name().is_some_and(|n| n != ".git") {
                    if p.is_dir() {
                        std::fs::remove_dir_all(&p).unwrap();
                    } else {
                        std::fs::remove_file(&p).unwrap();
                    }
                }
            }
            for (path, body) in files {
                let f = work.join(path);
                std::fs::create_dir_all(f.parent().unwrap()).unwrap();
                std::fs::write(&f, body).unwrap();
            }
            git(&work, &["add", "-A"]);
            git(&work, &["commit", "-qm", branch]);
        }
        let mirror = root.join(format!("{name}.git"));
        git(
            root,
            &[
                "clone",
                "-q",
                "--mirror",
                work.to_str().unwrap(),
                mirror.to_str().unwrap(),
            ],
        );
        git(
            &mirror,
            &["symbolic-ref", "HEAD", &format!("refs/heads/{default}")],
        );
        let mut refs: Vec<RefEntry> = branches
            .iter()
            .map(|(b, _)| {
                let full = format!("refs/heads/{b}");
                RefEntry {
                    commit: git(&mirror, &["rev-parse", &full]),
                    root_tree: git(&mirror, &["rev-parse", &format!("{full}^{{tree}}")]),
                    name: full,
                }
            })
            .collect();
        refs.sort_by(|a, b| a.name.cmp(&b.name));
        repos.push(RepoEntry {
            repo_id: id.to_string(),
            host: "h".into(),
            clone_url: format!("https://h.invalid/{name}.git"),
            mirror_path: mirror,
            hash_algo: HashAlgo::default(),
            default_branch: format!("refs/heads/{default}"),
            refs,
        });
    }
    let m = Manifest {
        format_version: 1,
        tier: tier.into(),
        repos,
    };
    m.validate().unwrap();
    m
}

/// `m` with only the refs `keep` accepts (repos left without refs dropped).
pub fn restrict(m: &Manifest, keep: fn(&str, &str) -> bool) -> Manifest {
    let mut r = m.clone();
    for repo in &mut r.repos {
        let id = repo.repo_id.clone();
        repo.refs.retain(|rf| keep(&id, &rf.name));
    }
    r.repos.retain(|repo| !repo.refs.is_empty());
    r.validate().unwrap();
    r
}

pub fn build_index(m: &Manifest, dir: &Path) -> Arc<dyn IndexSnapshot> {
    std::fs::create_dir_all(dir).unwrap();
    SpikeEngine::legacy_d2().index(m, dir).unwrap();
    Arc::new(SpikeSnapshot::open(m, dir, 1).unwrap())
}

pub fn build_graph(m: &Manifest, path: &Path) -> PathBuf {
    let owned = lanternfish_deps::default_parsers();
    let parsers: Vec<&dyn EcosystemParser> = owned.iter().map(|p| p.as_ref()).collect();
    let mut cache = ExtractCache::default();
    let mut corpus = lanternfish_deps::extract_corpus_with(
        m,
        &[],
        &parsers,
        &Limits::DEFAULT,
        Some(&mut cache),
        |_| {},
    )
    .unwrap();
    let resolved = lanternfish_deps::resolve::resolve(&mut corpus);
    let pins = lanternfish_deps::facts::pins::compute(m, &corpus);
    lanternfish_deps::store::write_with(path, &corpus, &resolved, &[], Some(&pins)).unwrap();
    path.to_path_buf()
}
