//! Synthetic git histories for the incremental-update tests: a bare repo
//! written with `git fast-import` (hardened git, no network), whose commits
//! exercise every tree change an update must handle: edits, adds, deletes,
//! copies (shared blobs), reverts (blobs the base already has), mode
//! changes, symlinks, gitlinks, binary, LFS-pointer, empty and over-1-MiB
//! files, non-UTF-8 paths, and file <-> directory swaps.

#![allow(dead_code)]

use std::collections::BTreeMap;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::{Duration, Instant};

use lanternfish_core::git::{git_cmd, hardened_git};
use lanternfish_core::{
    Filters, HashAlgo, HitKey, HitSink, LeaseError, Manifest, Query, QueryClass, RefEntry,
    RepoEntry, SearchOpts, check_group_order,
};
use lanternfish_index::SpikeEngine;
use lanternfish_index::locks::writer_lock;
use rand::Rng;
use rand_chacha::ChaCha8Rng;

/// Words lines are made of.
pub const WORDS: [&str; 8] = [
    "alpha", "beta", "gamma", "delta", "Err", "nil", "foo_bar", "Kelvin",
];

/// A tree entry of the model: git mode and content (a target for
/// symlinks, a commit id for gitlinks).
#[derive(Debug, Clone, PartialEq, Eq)]
struct Entry {
    mode: &'static str,
    data: Vec<u8>,
}

type Tree = BTreeMap<Vec<u8>, Entry>;

/// A synthetic repo and its commits.
#[derive(Debug)]
pub struct SynthRepo {
    /// The bare repo.
    pub dir: PathBuf,
    /// (commit, root tree) per commit, in creation order.
    pub commits: Vec<(String, String)>,
    /// Indices into `commits` of the linear main history, oldest first.
    pub main: Vec<usize>,
}

fn text(rng: &mut ChaCha8Rng, tokens: u32) -> Vec<u8> {
    let mut out = Vec::new();
    for _ in 0..rng.random_range(1..12) {
        let a = WORDS[rng.random_range(0..WORDS.len())];
        let b = WORDS[rng.random_range(0..WORDS.len())];
        out.extend_from_slice(
            format!("line {a} {b} TOKEN_{}", rng.random_range(0..tokens)).as_bytes(),
        );
        out.extend_from_slice(if rng.random_bool(0.1) { b"\r\n" } else { b"\n" });
    }
    if rng.random_bool(0.1) {
        out.pop();
    }
    out
}

fn quote(path: &[u8]) -> String {
    let mut s = String::from("\"");
    for &b in path {
        match b {
            b'"' => s.push_str("\\\""),
            b'\\' => s.push_str("\\\\"),
            0x20..=0x7e => s.push(b as char),
            _ => s.push_str(&format!("\\{b:03o}")),
        }
    }
    s.push('"');
    s
}

/// Set `path` in `tree`, deleting entries that conflict with it (a file
/// where a parent directory goes, or anything under the path); returns
/// the deleted paths.
fn set(tree: &mut Tree, path: Vec<u8>, e: Entry) -> Vec<Vec<u8>> {
    let mut gone = Vec::new();
    for k in tree.keys() {
        let parent = path.starts_with(k) && path.get(k.len()) == Some(&b'/');
        let child = k.starts_with(&path) && k.get(path.len()) == Some(&b'/');
        if parent || child {
            gone.push(k.clone());
        }
    }
    for k in &gone {
        tree.remove(k);
    }
    tree.insert(path, e);
    gone
}

fn random_path(rng: &mut ChaCha8Rng, n: u32) -> Vec<u8> {
    const DIRS: [&str; 7] = [
        "",
        "src/",
        "src/a/",
        "src/a/b/",
        "docs/",
        "dir with space/",
        "x/",
    ];
    let d = DIRS[rng.random_range(0..DIRS.len())];
    match rng.random_range(0..40) {
        // A non-UTF-8 path (skipped everywhere).
        0 => {
            let mut p = format!("{d}bad-{n}").into_bytes();
            p.push(0xff);
            p.extend_from_slice(b".txt");
            p
        }
        // Swaps: a file named like a directory, or a directory like a file.
        1 => b"src/a".to_vec(),
        2 => format!("{d}f{}.txt/inner.txt", n % 7).into_bytes(),
        _ => format!("{d}f{n}.txt").into_bytes(),
    }
}

fn random_entry(rng: &mut ChaCha8Rng, tokens: u32, history: &[Vec<u8>]) -> Entry {
    match rng.random_range(0..100) {
        0..=3 => Entry {
            mode: "120000",
            data: b"src/f1.txt".to_vec(),
        },
        4..=5 => Entry {
            mode: "160000",
            data: format!("{:040x}", rng.random_range(1..u64::MAX)).into_bytes(),
        },
        6..=8 => {
            let mut d = text(rng, tokens);
            d.insert(d.len() / 2, 0);
            Entry {
                mode: "100644",
                data: d,
            }
        }
        9..=10 => Entry {
            mode: "100644",
            data: format!(
                "version https://git-lfs.github.com/spec/v1\noid sha256:{:064x}\nsize 12\n",
                rng.random_range(0..u64::MAX)
            )
            .into_bytes(),
        },
        11 => Entry {
            mode: "100644",
            data: Vec::new(),
        },
        12 => {
            // Over 1 MiB: path-only.
            let mut d = b"LARGE_FILE_MARKER\n".repeat(1 << 16);
            d.extend_from_slice(b"TOKEN_0\n");
            Entry {
                mode: "100644",
                data: d,
            }
        }
        13..=17 => Entry {
            mode: "100755",
            data: text(rng, tokens),
        },
        // A revert: content seen earlier in history.
        18..=27 if !history.is_empty() => Entry {
            mode: "100644",
            data: history[rng.random_range(0..history.len())].clone(),
        },
        _ => Entry {
            mode: "100644",
            data: text(rng, tokens),
        },
    }
}

/// Write the commit of `tree` (relative to `parent_tree`) to a fast-import stream.
fn emit_commit(
    out: &mut Vec<u8>,
    refname: &str,
    mark: usize,
    parent: Option<usize>,
    parent_tree: &Tree,
    tree: &Tree,
) {
    let msg = format!("commit {mark}\n");
    out.extend_from_slice(
        format!(
            "commit {refname}\nmark :{mark}\ncommitter Synth <synth@example.invalid> {} +0000\ndata {}\n{msg}",
            1_700_000_000 + mark,
            msg.len()
        )
        .as_bytes(),
    );
    if let Some(p) = parent {
        out.extend_from_slice(format!("from :{p}\n").as_bytes());
    } else {
        out.extend_from_slice(b"deleteall\n");
    }
    for k in parent_tree.keys() {
        if !tree.contains_key(k) {
            out.extend_from_slice(format!("D {}\n", quote(k)).as_bytes());
        }
    }
    for (k, e) in tree {
        if parent.is_some() && parent_tree.get(k) == Some(e) {
            continue;
        }
        if e.mode == "160000" {
            out.extend_from_slice(
                format!(
                    "M 160000 {} {}\n",
                    String::from_utf8_lossy(&e.data),
                    quote(k)
                )
                .as_bytes(),
            );
        } else {
            out.extend_from_slice(
                format!("M {} inline {}\ndata {}\n", e.mode, quote(k), e.data.len()).as_bytes(),
            );
            out.extend_from_slice(&e.data);
            out.push(b'\n');
        }
    }
    out.push(b'\n');
}

/// Create a synthetic repo at `dir`: an initial commit of `initial` files,
/// then `main_commits` commits of `changes` random changes each on
/// `refs/heads/main`, plus `side_commits` commits branching from random
/// main commits.
pub fn synth_repo(
    dir: &Path,
    seed: u64,
    initial: usize,
    main_commits: usize,
    changes: usize,
    side_commits: usize,
) -> SynthRepo {
    use rand::SeedableRng;
    let mut rng = ChaCha8Rng::seed_from_u64(seed);
    let status = hardened_git()
        .args(["init", "--bare", "-q"])
        .arg(dir)
        .status()
        .unwrap();
    assert!(status.success(), "git init");
    let tokens = 500u32;
    let mut history: Vec<Vec<u8>> = Vec::new();
    let mut trees: Vec<Tree> = Vec::new();
    let mut stream = Vec::new();
    let mut n = 0u32;
    let mut tree = Tree::new();
    for _ in 0..initial {
        n += 1;
        let p = random_path(&mut rng, n);
        let e = random_entry(&mut rng, tokens, &history);
        history.push(e.data.clone());
        set(&mut tree, p, e);
    }
    emit_commit(&mut stream, "refs/heads/main", 1, None, &Tree::new(), &tree);
    trees.push(tree.clone());
    let mut main = vec![0usize];
    let mutate = |rng: &mut ChaCha8Rng, t: &mut Tree, n: &mut u32, history: &mut Vec<Vec<u8>>| {
        for _ in 0..changes {
            let keys: Vec<Vec<u8>> = t.keys().cloned().collect();
            match rng.random_range(0..10) {
                // Delete.
                0..=1 if !keys.is_empty() => {
                    t.remove(&keys[rng.random_range(0..keys.len())]);
                }
                // Copy a blob to a new path.
                2 if !keys.is_empty() => {
                    let e = t[&keys[rng.random_range(0..keys.len())]].clone();
                    *n += 1;
                    set(t, random_path(rng, *n), e);
                }
                // Mode flip, same content.
                3 if !keys.is_empty() => {
                    let k = keys[rng.random_range(0..keys.len())].clone();
                    let e = t[&k].clone();
                    let mode = match e.mode {
                        "100644" => "100755",
                        "100755" => "100644",
                        m => m,
                    };
                    t.insert(k, Entry { mode, data: e.data });
                }
                // Edit in place.
                4..=6 if !keys.is_empty() => {
                    let k = keys[rng.random_range(0..keys.len())].clone();
                    let e = random_entry(rng, tokens, history);
                    history.push(e.data.clone());
                    set(t, k, e);
                }
                // Add.
                _ => {
                    *n += 1;
                    let p = random_path(rng, *n);
                    let e = random_entry(rng, tokens, history);
                    history.push(e.data.clone());
                    set(t, p, e);
                }
            }
        }
    };
    for _ in 0..main_commits {
        let parent = *main.last().unwrap();
        let mut t = trees[parent].clone();
        mutate(&mut rng, &mut t, &mut n, &mut history);
        let mark = trees.len() + 1;
        emit_commit(
            &mut stream,
            "refs/heads/main",
            mark,
            Some(parent + 1),
            &trees[parent],
            &t,
        );
        trees.push(t);
        main.push(mark - 1);
    }
    for j in 0..side_commits {
        let parent = main[rng.random_range(0..main.len())];
        let mut t = trees[parent].clone();
        mutate(&mut rng, &mut t, &mut n, &mut history);
        let mark = trees.len() + 1;
        emit_commit(
            &mut stream,
            &format!("refs/heads/side-{j}"),
            mark,
            Some(parent + 1),
            &trees[parent],
            &t,
        );
        trees.push(t);
    }
    let marks = dir.join("synth-marks");
    let mut child = git_cmd(dir)
        .args(["fast-import", "--quiet"])
        .arg(format!("--export-marks={}", marks.display()))
        .stdin(Stdio::piped())
        .spawn()
        .unwrap();
    child.stdin.take().unwrap().write_all(&stream).unwrap();
    assert!(child.wait().unwrap().success(), "git fast-import");
    let text = std::fs::read_to_string(&marks).unwrap();
    let mut by_mark: BTreeMap<usize, String> = BTreeMap::new();
    for l in text.lines() {
        let (m, oid) = l.split_once(' ').unwrap();
        by_mark.insert(m.trim_start_matches(':').parse().unwrap(), oid.to_owned());
    }
    let commits = (1..=trees.len())
        .map(|m| {
            let c = by_mark[&m].clone();
            let out = git_cmd(dir)
                .args(["rev-parse", &format!("{c}^{{tree}}")])
                .output()
                .unwrap();
            assert!(out.status.success());
            (c, String::from_utf8(out.stdout).unwrap().trim().to_owned())
        })
        .collect();
    SynthRepo {
        dir: dir.to_path_buf(),
        commits,
        main,
    }
}

/// A repo entry for a synthetic repo.
pub fn repo_entry(repo_id: &str, mirror: &Path, refs: Vec<RefEntry>) -> RepoEntry {
    RepoEntry {
        repo_id: repo_id.to_owned(),
        host: "synth.invalid".into(),
        clone_url: format!("https://synth.invalid/{repo_id}.git"),
        mirror_path: mirror.to_path_buf(),
        hash_algo: HashAlgo::Sha1,
        default_branch: "refs/heads/main".into(),
        refs,
    }
}

/// A ref at commit `(commit, tree)`.
pub fn ref_at(name: &str, c: &(String, String)) -> RefEntry {
    RefEntry {
        name: name.to_owned(),
        commit: c.0.clone(),
        root_tree: c.1.clone(),
    }
}

/// A query.
pub fn query(
    id: &str,
    pattern: &str,
    is_regex: bool,
    case_sensitive: bool,
    repo: Option<Vec<String>>,
) -> Query {
    let q = Query {
        id: id.to_owned(),
        class: QueryClass::C1,
        pattern: pattern.to_owned(),
        is_regex,
        case_sensitive,
        filters: Filters { repo },
        k: None,
    };
    q.validate().unwrap();
    q
}

/// The exhaustive answer with line text, sorted.
pub fn exhaustive(e: &SpikeEngine, q: &Query) -> Vec<(HitKey, Option<String>)> {
    use lanternfish_core::Engine;
    let r = e.search(q, &SearchOpts::exhaustive()).unwrap();
    assert!(r.complete, "{}: exhaustive answer incomplete", q.id);
    let mut v: Vec<(HitKey, Option<String>)> =
        r.hits.into_iter().map(|h| (h.key(), h.line_text)).collect();
    v.sort();
    let n = v.len();
    v.dedup_by(|a, b| a.0 == b.0);
    assert_eq!(n, v.len(), "{}: repeated hit", q.id);
    v
}

/// Collects a streamed answer, enforcing the order contract.
#[derive(Debug, Default)]
pub struct Collect {
    last: Option<lanternfish_core::GroupKey>,
    /// The groups received.
    pub groups: Vec<(String, String, String, Vec<u64>)>,
}

impl HitSink for Collect {
    fn group(&mut self, repo: &str, r: &str, p: &str, lines: &[u64]) -> anyhow::Result<()> {
        check_group_order(&mut self.last, repo, r, p, lines)?;
        self.groups
            .push((repo.to_owned(), r.to_owned(), p.to_owned(), lines.to_vec()));
        Ok(())
    }
}

/// The streamed exhaustive answer.
pub fn streamed(e: &SpikeEngine, q: &Query) -> Vec<(String, String, String, Vec<u64>)> {
    use lanternfish_core::Engine;
    let mut c = Collect::default();
    let r = e
        .search_stream(q, &SearchOpts::exhaustive(), &mut c)
        .unwrap();
    assert!(r.complete);
    c.groups
}

/// Every indexed occurrence of a manifest walk, as the snapshot reports them.
pub fn walk_occurrences(m: &Manifest) -> Vec<(String, String, String, String)> {
    let mut out = Vec::new();
    lanternfish_core::walk_manifest(m, &lanternfish_core::SkipRules::LEGACY_D2, |it| {
        if it.verdict.is_indexed() {
            out.push((
                it.occ.repo_id.clone(),
                it.occ.ref_name.clone(),
                it.occ.path.clone(),
                it.occ.blob.to_string(),
            ));
        }
        Ok(())
    })
    .unwrap();
    out.sort();
    out
}

/// Commit exactly `files` (path, content) as the whole tree of `refname`
/// in the bare repo at `dir` (created if missing), with `git fast-import`.
/// Returns `(commit, root tree)`.
pub fn tree_commit(dir: &Path, refname: &str, files: &[(&str, &[u8])]) -> (String, String) {
    let raw: Vec<(&[u8], &[u8])> = files.iter().map(|(p, d)| (p.as_bytes(), *d)).collect();
    tree_commit_raw(dir, refname, &raw)
}

/// [`tree_commit`] with raw path bytes (a path need not be UTF-8).
#[allow(dead_code)]
pub fn tree_commit_raw(dir: &Path, refname: &str, files: &[(&[u8], &[u8])]) -> (String, String) {
    if !dir.join("HEAD").exists() {
        let status = hardened_git()
            .args(["init", "--bare", "-q"])
            .arg(dir)
            .status()
            .unwrap();
        assert!(status.success(), "git init");
    }
    let mut stream = Vec::new();
    let msg = format!("{refname} with {} files\n", files.len());
    stream.extend_from_slice(
        format!(
            "commit {refname}\ncommitter Synth <synth@example.invalid> 1700000000 +0000\ndata {}\n{msg}deleteall\n",
            msg.len()
        )
        .as_bytes(),
    );
    for (p, data) in files {
        stream.extend_from_slice(
            format!("M 100644 inline {}\ndata {}\n", quote(p), data.len()).as_bytes(),
        );
        stream.extend_from_slice(data);
        stream.push(b'\n');
    }
    stream.push(b'\n');
    let mut child = git_cmd(dir)
        .args(["fast-import", "--quiet", "--force"])
        .stdin(Stdio::piped())
        .spawn()
        .unwrap();
    child.stdin.take().unwrap().write_all(&stream).unwrap();
    assert!(child.wait().unwrap().success(), "git fast-import");
    let rev = |spec: &str| {
        let out = git_cmd(dir).args(["rev-parse", spec]).output().unwrap();
        assert!(out.status.success(), "rev-parse {spec}");
        String::from_utf8(out.stdout).unwrap().trim().to_owned()
    };
    (rev(refname), rev(&format!("{refname}^{{tree}}")))
}

/// Call after SIGKILLing a writer, before starting the next one. The killed
/// writer may have forked a child that has not yet replaced itself with git;
/// the `writer.lock` descriptor is close-on-exec, so until then the child
/// holds the lock and the next writer is refused. Waits, at most 30 s, while
/// the lock is held. Any other error fails at once, and the writer's own run
/// is never retried.
pub fn wait_for_writer_lock(dir: &Path) {
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        let e = match writer_lock(dir, "crash test") {
            Ok(_) => return,
            Err(e) => e,
        };
        let held = matches!(e.downcast_ref(), Some(LeaseError::Held { .. }));
        assert!(held && Instant::now() < deadline, "{e:#}");
        std::thread::sleep(Duration::from_millis(5));
    }
}
