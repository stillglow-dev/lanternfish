//! The tree catalog against the manifest walk, over real git repositories
//! crafted with `git mktree`, so tree sharing is exact and controlled:
//!
//! - refs that share a root tree, and refs that change one file;
//! - one subtree at two paths of the same ref, and in two repos (a fork
//!   written with the same objects);
//! - a subtree under a non-UTF-8 name (skipped there) that is also placed
//!   under a valid name, in either order;
//! - binary-only, symlink-only and gitlink-only subtrees (dropped), large,
//!   binary and LFS-pointer files, executable bits, a SHA-256 repo;
//! - random subsets and orders of the refs in the manifest.
//!
//! For each case the index's expansion of every doc must equal the walk's
//! indexed occurrences exactly, per-repo doc bitmaps included
//! ([`lanternfish_index::check::catalog`]), and exhaustive answers (with and
//! without repo filters, returned and streamed) must equal a brute-force scan
//! of the walk ([`lanternfish_index::check::brute_force`]).
//! `LANTERNFISH_CATALOG_CASES` scales the number of cases.

use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use lanternfish_core::git::git_cmd;
use lanternfish_core::{
    Engine, Filters, HashAlgo, HitSet, Manifest, Query, QueryClass, RefEntry, RepoEntry, SearchOpts,
};
use lanternfish_index::SpikeEngine;
use lanternfish_index::check;
use rand::{Rng, SeedableRng};
use rand_chacha::ChaCha8Rng;

fn cases() -> usize {
    std::env::var("LANTERNFISH_CATALOG_CASES")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(10)
}

fn run(mut cmd: Command, input: &[u8]) -> String {
    cmd.env("GIT_AUTHOR_NAME", "t")
        .env("GIT_AUTHOR_EMAIL", "t@example.com")
        .env("GIT_AUTHOR_DATE", "@0 +0000")
        .env("GIT_COMMITTER_NAME", "t")
        .env("GIT_COMMITTER_EMAIL", "t@example.com")
        .env("GIT_COMMITTER_DATE", "@0 +0000")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut child = cmd.spawn().expect("spawn git");
    child.stdin.take().unwrap().write_all(input).unwrap();
    let out = child.wait_with_output().unwrap();
    assert!(
        out.status.success(),
        "git failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8(out.stdout).unwrap().trim().to_string()
}

/// A crafted bare repo.
struct Repo {
    dir: PathBuf,
    algo: HashAlgo,
}

impl Repo {
    fn init(dir: &Path, algo: HashAlgo) -> Repo {
        let mut init = lanternfish_core::git::hardened_git();
        init.args(["init", "-q", "--bare"]);
        if algo == HashAlgo::Sha256 {
            init.arg("--object-format=sha256");
        }
        init.arg(dir);
        run(init, b"");
        Repo {
            dir: dir.to_path_buf(),
            algo,
        }
    }

    fn git(&self, args: &[&str], input: &[u8]) -> String {
        let mut cmd = git_cmd(&self.dir);
        cmd.args(args);
        run(cmd, input)
    }

    fn blob(&self, content: &[u8]) -> String {
        self.git(&["hash-object", "-w", "--stdin"], content)
    }

    /// Write a spec as git objects; returns the tree id.
    fn write(&self, dir: &Dir) -> String {
        let mut input = Vec::new();
        for (name, node) in &dir.0 {
            let (mode, ty, oid) = match node {
                Node::File { exec, content } => (
                    if *exec { "100755" } else { "100644" },
                    "blob",
                    self.blob(&CONTENTS[*content]),
                ),
                Node::Symlink(target) => ("120000", "blob", self.blob(target.as_bytes())),
                Node::Gitlink(n) => (
                    "160000",
                    "commit",
                    format!("{n:0>width$x}", width = self.algo.hex_len()),
                ),
                Node::Dir(sub) => ("040000", "tree", self.write(sub)),
            };
            input.extend_from_slice(format!("{mode} {ty} {oid}\t").as_bytes());
            input.extend_from_slice(name);
            input.push(0);
        }
        self.git(&["mktree", "-z", "--missing"], &input)
    }

    fn commit(&self, tree: &str, name: &str) -> RefEntry {
        let commit = self.git(&["commit-tree", tree, "-m", name], b"");
        self.git(&["update-ref", name, &commit], b"");
        RefEntry {
            name: name.to_string(),
            commit,
            root_tree: tree.to_string(),
        }
    }
}

/// File contents: text, empty, binary, an LFS pointer, and one over 1 MiB.
static CONTENTS: std::sync::LazyLock<Vec<Vec<u8>>> = std::sync::LazyLock::new(|| {
    let mut v: Vec<Vec<u8>> = (0..12)
        .map(|i| format!("alpha {i}\nbeta needle{} gamma\r\ndelta {}\n", i % 4, i * 7).into_bytes())
        .collect();
    v.push(Vec::new());
    v.push(b"bin\0ary needle0\n".to_vec());
    v.push(b"version https://git-lfs.github.com/spec/v1\noid sha256:00\nsize 1\n".to_vec());
    let mut big = b"needle0 big\n".repeat(1 << 17);
    big.truncate((1 << 20) + 1);
    v.push(big);
    v
});
const TEXT: usize = 12;

#[derive(Debug, Clone, PartialEq)]
enum Node {
    File { exec: bool, content: usize },
    Symlink(String),
    Gitlink(u64),
    Dir(Dir),
}

#[derive(Debug, Clone, PartialEq, Default)]
struct Dir(Vec<(Vec<u8>, Node)>);

const NAMES: [&[u8]; 9] = [
    b"a.txt", b"b.rs", b"src", b"lib", b"vendor", b"x-y", b"a", b"a.b", b"bad\xff",
];

fn random_name(rng: &mut ChaCha8Rng, taken: &[Vec<u8>]) -> Option<Vec<u8>> {
    for _ in 0..20 {
        let mut n = NAMES[rng.random_range(0..NAMES.len())].to_vec();
        if rng.random_bool(0.3) {
            n.extend_from_slice(format!("{}", rng.random_range(0..4)).as_bytes());
        }
        if !taken.contains(&n) {
            return Some(n);
        }
    }
    None
}

fn random_leaf(rng: &mut ChaCha8Rng) -> Node {
    match rng.random_range(0..20) {
        0 => Node::Symlink("a.txt".into()),
        1 => Node::Gitlink(rng.random_range(1..1000)),
        2..=4 => Node::File {
            exec: false,
            content: rng.random_range(TEXT..CONTENTS.len()),
        },
        _ => Node::File {
            exec: rng.random_bool(0.2),
            content: rng.random_range(0..TEXT),
        },
    }
}

/// A random dir; `pool` holds earlier subtrees, reused to create sharing.
fn random_dir(rng: &mut ChaCha8Rng, depth: usize, pool: &mut Vec<Dir>) -> Dir {
    let mut d = Dir::default();
    let n = rng.random_range(1..5);
    for _ in 0..n {
        let taken: Vec<Vec<u8>> = d.0.iter().map(|(n, _)| n.clone()).collect();
        let Some(name) = random_name(rng, &taken) else {
            break;
        };
        let node = if depth > 0 && rng.random_bool(0.45) {
            if !pool.is_empty() && rng.random_bool(0.35) {
                Node::Dir(pool[rng.random_range(0..pool.len())].clone())
            } else {
                let sub = random_dir(rng, depth - 1, pool);
                pool.push(sub.clone());
                Node::Dir(sub)
            }
        } else {
            random_leaf(rng)
        };
        d.0.push((name, node));
    }
    d
}

/// Change one thing somewhere in `d` (a file's content, a new entry, a
/// removed entry, or a subtree from the pool).
fn mutate(rng: &mut ChaCha8Rng, d: &mut Dir, pool: &mut Vec<Dir>) {
    let dirs: Vec<usize> =
        d.0.iter()
            .enumerate()
            .filter(|(_, (_, n))| matches!(n, Node::Dir(_)))
            .map(|(i, _)| i)
            .collect();
    if !dirs.is_empty() && rng.random_bool(0.6) {
        let i = dirs[rng.random_range(0..dirs.len())];
        if let Node::Dir(sub) = &mut d.0[i].1 {
            mutate(rng, sub, pool);
        }
        return;
    }
    match rng.random_range(0..4) {
        0 if !d.0.is_empty() => {
            let i = rng.random_range(0..d.0.len());
            d.0.remove(i);
        }
        1 if !pool.is_empty() => {
            let taken: Vec<Vec<u8>> = d.0.iter().map(|(n, _)| n.clone()).collect();
            if let Some(name) = random_name(rng, &taken) {
                let sub = pool[rng.random_range(0..pool.len())].clone();
                d.0.push((name, Node::Dir(sub)));
            }
        }
        _ => {
            let taken: Vec<Vec<u8>> = d.0.iter().map(|(n, _)| n.clone()).collect();
            if let Some(name) = random_name(rng, &taken) {
                d.0.push((name, random_leaf(rng)));
            } else if !d.0.is_empty() {
                let i = rng.random_range(0..d.0.len());
                d.0[i].1 = random_leaf(rng);
            }
        }
    }
}

/// One case: 2 or 3 repos (the second possibly a fork of the first, the
/// last SHA-256 now and then), several refs each, a random manifest.
fn random_manifest(rng: &mut ChaCha8Rng, root: &Path, case: usize) -> Manifest {
    let n_repos = rng.random_range(2..4);
    let mut repos = Vec::new();
    let mut first_roots: Vec<Dir> = Vec::new();
    for ri in 0..n_repos {
        let algo = if ri == n_repos - 1 && rng.random_bool(0.3) {
            HashAlgo::Sha256
        } else {
            HashAlgo::Sha1
        };
        let dir = root.join(format!("c{case}-r{ri}.git"));
        let repo = Repo::init(&dir, algo);
        let mut pool = Vec::new();
        let fork = ri == 1 && rng.random_bool(0.5);
        let mut base = if fork {
            first_roots[0].clone()
        } else {
            random_dir(rng, 3, &mut pool)
        };
        // A subtree placed under a non-UTF-8 name and a valid one.
        if rng.random_bool(0.5) {
            let shared = random_dir(rng, 1, &mut pool);
            let bad = (b"bad\xfe".to_vec(), Node::Dir(shared.clone()));
            let good = (b"zz-good".to_vec(), Node::Dir(shared));
            if rng.random_bool(0.5) {
                base.0.push(bad);
                base.0.push(good);
            } else {
                base.0.insert(0, good);
                base.0.push(bad);
            }
        }
        let n_refs = rng.random_range(2..7);
        let mut refs = Vec::new();
        let mut roots: Vec<Dir> = Vec::new();
        let mut cur = base;
        for k in 0..n_refs {
            match rng.random_range(0..4) {
                // Same root as an earlier ref.
                0 if !roots.is_empty() => cur = roots[rng.random_range(0..roots.len())].clone(),
                _ if k > 0 => mutate(rng, &mut cur, &mut pool),
                _ => {}
            }
            // Same subtree twice in one ref.
            if rng.random_bool(0.2) && !pool.is_empty() {
                let sub = pool[rng.random_range(0..pool.len())].clone();
                for name in [b"dup1".to_vec(), b"dup2".to_vec()] {
                    cur.0.retain(|(n, _)| n != &name);
                    cur.0.push((name, Node::Dir(sub.clone())));
                }
            }
            let name = if k == 0 {
                "refs/heads/main".to_string()
            } else if rng.random_bool(0.5) {
                format!("refs/tags/v{k}")
            } else {
                format!("refs/heads/b{k}")
            };
            let tree = repo.write(&cur);
            refs.push(repo.commit(&tree, &name));
            roots.push(cur.clone());
        }
        if ri == 0 {
            first_roots = roots.clone();
        }
        // A random subset in random order, the default branch first.
        let mut kept: Vec<RefEntry> = refs[1..]
            .iter()
            .filter(|_| rng.random_bool(0.75))
            .cloned()
            .collect();
        for i in (1..kept.len()).rev() {
            kept.swap(i, rng.random_range(0..=i));
        }
        kept.insert(0, refs[0].clone());
        repos.push(RepoEntry {
            repo_id: format!("h/c{case}/r{ri}"),
            host: "h".into(),
            clone_url: format!("https://h/c{case}/r{ri}"),
            mirror_path: dir,
            hash_algo: algo,
            default_branch: "refs/heads/main".into(),
            refs: kept,
        });
    }
    Manifest {
        format_version: 1,
        tier: format!("catalog-{case}"),
        repos,
    }
}

fn query(id: &str, pattern: &str, regex: bool, repo: Option<Vec<String>>) -> Query {
    Query {
        id: id.into(),
        class: QueryClass::C1,
        pattern: pattern.into(),
        is_regex: regex,
        case_sensitive: true,
        filters: Filters { repo },
        k: None,
    }
}

struct Collect(HitSet);

impl lanternfish_core::HitSink for Collect {
    fn group(&mut self, repo: &str, rf: &str, path: &str, lines: &[u64]) -> anyhow::Result<()> {
        for &n in lines {
            self.0.insert(lanternfish_core::Hit {
                repo: repo.into(),
                ref_name: rf.into(),
                path: path.into(),
                line_number: n,
                line_text: None,
            });
        }
        Ok(())
    }
}

#[test]
fn catalog_expansion_equals_the_walk_over_crafted_repos() {
    let tmp = tempfile::tempdir().unwrap();
    let mut rng = ChaCha8Rng::seed_from_u64(0x00ca_7a10);
    let mut nontrivial = 0usize;
    for case in 0..cases() {
        let m = random_manifest(&mut rng, tmp.path(), case);
        let index_dir = tmp.path().join(format!("index-{case}"));
        let mut e = SpikeEngine::legacy_d2();
        let stats = e.index(&m, &index_dir).unwrap();
        let idx = e.index_handle().unwrap();
        let c = check::catalog(&m, &lanternfish_core::SkipRules::LEGACY_D2, idx).unwrap();
        assert!(c.is_exact(), "case {case}: {c:#?}");
        assert_eq!(c.walk_occurrences, stats.indexed_occurrences, "case {case}");
        if c.walk_occurrences > 0 {
            nontrivial += 1;
        }
        let repo0 = m.repos[0].repo_id.clone();
        let queries = vec![
            query("needle", "needle", false, None),
            query("needle2", "needle2", false, Some(vec![repo0.clone()])),
            query("re", "a.ph[a-z] [0-9]+$", true, None),
            query("all", "a", false, Some(vec![m.repos[1].repo_id.clone()])),
            query("none", "zzzz-nope", false, None),
        ];
        let truth =
            check::brute_force(&m, &lanternfish_core::SkipRules::LEGACY_D2, &queries).unwrap();
        for (q, t) in queries.iter().zip(&truth) {
            let r = e.search(q, &SearchOpts::exhaustive()).unwrap();
            let got: HitSet = r.hits.iter().cloned().collect();
            let d = HitSet::diff(t, &got);
            assert!(d.is_exact() && r.complete, "case {case} {}: {d:?}", q.id);
            let mut sink = Collect(HitSet::new());
            e.search_stream(q, &SearchOpts::exhaustive(), &mut sink)
                .unwrap();
            assert!(
                HitSet::diff(t, &sink.0).is_exact(),
                "case {case} {} streamed",
                q.id
            );
        }
    }
    assert!(nontrivial * 2 >= cases(), "too few cases with occurrences");
}

/// A subtree whose first placement is under a non-UTF-8 name, and whose
/// second is under a valid one in a later ref, must still expand there.
#[test]
fn subtree_first_seen_under_a_non_utf8_name_is_built_from_its_valid_placement() {
    let tmp = tempfile::tempdir().unwrap();
    let repo = Repo::init(&tmp.path().join("r.git"), HashAlgo::Sha1);
    let shared = Dir(vec![(
        b"f.txt".to_vec(),
        Node::File {
            exec: false,
            content: 0,
        },
    )]);
    let r1 = Dir(vec![(b"bad\xff".to_vec(), Node::Dir(shared.clone()))]);
    let r2 = Dir(vec![
        (b"bad\xff".to_vec(), Node::Dir(shared.clone())),
        (b"good".to_vec(), Node::Dir(shared)),
    ]);
    let t1 = repo.write(&r1);
    let t2 = repo.write(&r2);
    let m = Manifest {
        format_version: 1,
        tier: "nonutf8".into(),
        repos: vec![RepoEntry {
            repo_id: "h/r".into(),
            host: "h".into(),
            clone_url: "https://h/r".into(),
            mirror_path: repo.dir.clone(),
            hash_algo: HashAlgo::Sha1,
            default_branch: "refs/heads/main".into(),
            refs: vec![
                repo.commit(&t1, "refs/heads/main"),
                repo.commit(&t2, "refs/heads/next"),
            ],
        }],
    };
    let dir = tmp.path().join("index");
    let mut e = SpikeEngine::legacy_d2();
    e.index(&m, &dir).unwrap();
    let idx = e.index_handle().unwrap();
    let c = check::catalog(&m, &lanternfish_core::SkipRules::LEGACY_D2, idx).unwrap();
    assert!(c.is_exact(), "{c:#?}");
    assert_eq!(c.walk_occurrences, 1);
    assert_eq!(idx.meta().paths, vec!["good/f.txt".to_string()]);
    let occs = idx.occurrences(0).unwrap();
    assert_eq!(occs.len(), 1);
    assert_eq!(idx.meta().refs[occs[0].0 as usize].name, "refs/heads/next");
}

/// Refs with the same root share every node: the catalog of 1 ref and of
/// the same ref listed under many names differ only by the ref entries.
#[test]
fn refs_sharing_a_root_add_no_nodes() {
    let tmp = tempfile::tempdir().unwrap();
    let repo = Repo::init(&tmp.path().join("r.git"), HashAlgo::Sha1);
    let mut rng = ChaCha8Rng::seed_from_u64(7);
    let mut pool = Vec::new();
    let mut root = random_dir(&mut rng, 3, &mut pool);
    root.0.push((
        b"keep.txt".to_vec(),
        Node::File {
            exec: false,
            content: 1,
        },
    ));
    let tree = repo.write(&root);
    let refs: Vec<RefEntry> = (0..20)
        .map(|i| repo.commit(&tree, &format!("refs/tags/t{i:02}")))
        .collect();
    let manifest = |n: usize| Manifest {
        format_version: 1,
        tier: format!("same-root-{n}"),
        repos: vec![RepoEntry {
            repo_id: "h/r".into(),
            host: "h".into(),
            clone_url: "https://h/r".into(),
            mirror_path: repo.dir.clone(),
            hash_algo: HashAlgo::Sha1,
            default_branch: refs[0].name.clone(),
            refs: refs[..n].to_vec(),
        }],
    };
    let stats = |n: usize| {
        let m = manifest(n);
        let dir = tmp.path().join(format!("i{n}"));
        let mut e = SpikeEngine::legacy_d2();
        let s = e.index(&m, &dir).unwrap();
        let idx = e.index_handle().unwrap();
        assert!(
            check::catalog(&m, &lanternfish_core::SkipRules::LEGACY_D2, idx)
                .unwrap()
                .is_exact()
        );
        let nodes = s.extra["catalog_nodes"].as_u64().unwrap();
        let entries = s.extra["catalog_entries"].as_u64().unwrap();
        let occs = s.extra["catalog_occurrences"].as_u64().unwrap();
        (nodes, entries, occs)
    };
    let (n1, e1, o1) = stats(1);
    let (n20, e20, o20) = stats(20);
    assert_eq!((n1, e1), (n20, e20));
    assert_eq!(o20, 20 * o1);
    assert!(o1 > 0);
}
