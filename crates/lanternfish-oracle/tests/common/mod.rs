//! Shared test helpers: a tiny synthetic bare repo builder, a brute-force
//! `regex::bytes` reference matcher, and a three-way runner.

#![allow(dead_code)]

use std::collections::HashMap;
use std::io::Write;
use std::path::Path;
use std::process::Stdio;

use lanternfish_core::git::{GitRepo, git_cmd, hardened_git};
use lanternfish_core::{
    BlobKey, Engine, Filters, Hit, HitSet, Manifest, Occurrence, Query, QueryClass, RepoEntry,
    SearchOpts, split_lines, walk_manifest,
};

/// Build a bare repo at `dir` with one commit on `refs/heads/main` holding
/// `files` (path, content), and return a one-repo manifest for it.
pub fn synthetic_repo(dir: &Path, files: &[(&str, &[u8])]) -> Manifest {
    let git_dir = dir.join("synthetic.git");
    let ok = hardened_git()
        .args(["init", "--bare", "-q", "-b", "main"])
        .arg(&git_dir)
        .status()
        .unwrap();
    assert!(ok.success());
    let scratch = dir.join("scratch");
    std::fs::create_dir_all(&scratch).unwrap();
    let mut tree = Vec::new();
    for (i, (path, content)) in files.iter().enumerate() {
        assert!(!path.contains('/'), "flat trees only: {path}");
        let f = scratch.join(format!("f{i}"));
        std::fs::write(&f, content).unwrap();
        let out = git_cmd(&git_dir)
            .args(["hash-object", "-w", "--no-filters"])
            .arg(&f)
            .output()
            .unwrap();
        assert!(out.status.success());
        let oid = String::from_utf8(out.stdout).unwrap().trim().to_owned();
        tree.extend_from_slice(format!("100644 blob {oid}\t{path}\0").as_bytes());
    }
    let mut child = git_cmd(&git_dir)
        .args(["mktree", "-z"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    child.stdin.take().unwrap().write_all(&tree).unwrap();
    let out = child.wait_with_output().unwrap();
    assert!(out.status.success());
    let tree_oid = String::from_utf8(out.stdout).unwrap().trim().to_owned();
    let out = git_cmd(&git_dir)
        .args(["commit-tree", &tree_oid, "-m", "synthetic"])
        .env("GIT_AUTHOR_NAME", "t")
        .env("GIT_AUTHOR_EMAIL", "t@example.invalid")
        .env("GIT_AUTHOR_DATE", "1700000000 +0000")
        .env("GIT_COMMITTER_NAME", "t")
        .env("GIT_COMMITTER_EMAIL", "t@example.invalid")
        .env("GIT_COMMITTER_DATE", "1700000000 +0000")
        .output()
        .unwrap();
    assert!(out.status.success());
    let commit = String::from_utf8(out.stdout).unwrap().trim().to_owned();
    let ok = git_cmd(&git_dir)
        .args(["update-ref", "refs/heads/main", &commit])
        .status()
        .unwrap();
    assert!(ok.success());
    let refs = GitRepo::open(&git_dir).unwrap().list_refs().unwrap();
    let m = Manifest {
        format_version: lanternfish_core::manifest::MANIFEST_FORMAT_VERSION,
        tier: "synthetic".into(),
        repos: vec![RepoEntry {
            repo_id: "synthetic/one".into(),
            host: "synthetic.invalid".into(),
            clone_url: "https://synthetic.invalid/one.git".into(),
            mirror_path: git_dir,
            hash_algo: Default::default(),
            default_branch: "refs/heads/main".into(),
            refs,
        }],
    };
    m.validate().unwrap();
    m
}

/// Brute-force reference: every indexed occurrence, `regex::bytes` with the
/// effective regex, line by line through `split_lines`.
pub struct Reference {
    indexed: Vec<Occurrence>,
    content: HashMap<BlobKey, Vec<u8>>,
}

impl Reference {
    pub fn new(m: &Manifest) -> Self {
        let mut indexed = Vec::new();
        let mut content = HashMap::new();
        walk_manifest(m, &lanternfish_core::SkipRules::LEGACY_D2, |item| {
            if item.verdict.is_indexed() {
                indexed.push(item.occ.clone());
            }
            if let Some(c) = item.content {
                content.insert(item.occ.blob.clone(), c.to_vec());
            }
            Ok(())
        })
        .unwrap();
        Reference { indexed, content }
    }

    pub fn search(&self, q: &Query) -> HitSet {
        let re = regex::bytes::Regex::new(&q.effective_regex()).unwrap();
        let mut out = HitSet::new();
        for o in &self.indexed {
            if !q.filters.matches_repo(&o.repo_id) {
                continue;
            }
            for (n, l) in split_lines(&self.content[&o.blob]) {
                if re.is_match(l) {
                    out.insert(Hit {
                        repo: o.repo_id.clone(),
                        ref_name: o.ref_name.clone(),
                        path: o.path.clone(),
                        line_number: n,
                        line_text: None,
                    });
                }
            }
        }
        out
    }
}

/// A query from compact parts.
pub fn query(
    id: &str,
    class: QueryClass,
    pattern: &str,
    is_regex: bool,
    case_sensitive: bool,
    repos: Option<&[&str]>,
) -> Query {
    let q = Query {
        id: id.into(),
        class,
        pattern: pattern.into(),
        is_regex,
        case_sensitive,
        filters: Filters {
            repo: repos.map(|r| r.iter().map(|s| (*s).to_owned()).collect()),
        },
        k: None,
    };
    q.validate().unwrap_or_else(|e| panic!("{id}: {e}"));
    q
}

/// Run `q` exhaustively on `e`.
pub fn run(e: &dyn Engine, q: &Query) -> HitSet {
    let r = e
        .search(q, &SearchOpts::exhaustive())
        .unwrap_or_else(|err| panic!("{} {}: {err:#}", e.name(), q.id));
    assert!(r.complete, "{} {}", e.name(), q.id);
    r.hits.into_iter().collect()
}
