//! Random repositories whose refs share directories and files, for tests
//! that compare answers. Include it as `mod world;` next to `mod corpus;`.
#![allow(dead_code)]

use std::collections::BTreeMap;
use std::io::Write;
use std::path::Path;
use std::process::Stdio;

use lanternfish_core::{HashAlgo, Manifest, RefEntry, RepoEntry};
use rand::Rng;
use rand_chacha::ChaCha8Rng;

use crate::corpus::git;

pub const WORDS: [&str; 6] = ["alpha", "beta", "Alpha", "delta", "foo_bar", "omega"];
const REFS: [&str; 5] = [
    "refs/heads/main",
    "refs/heads/dev",
    "refs/heads/a-x",
    "refs/tags/v1",
    "refs/heads/zz",
];
/// Directories whose order differs from that of their names alone.
const DIRS: [&str; 7] = [
    "",
    "src/",
    "src/sub/",
    "src-x/",
    "tests/",
    "a/b/c/",
    "vendor/q/",
];

type Tree = BTreeMap<String, Vec<u8>>;

fn refs_of(dir: &Path, trees: &[(&str, Tree)]) -> Vec<RefEntry> {
    std::fs::create_dir_all(dir).unwrap();
    git(dir, &["init", "-q", "--bare"]);
    let mut s: Vec<u8> = Vec::new();
    for (name, files) in trees {
        let who = "t <t@example.test> 1700000000 +0000";
        s.extend(format!("commit {name}\ncommitter {who}\ndata 2\nx\n").bytes());
        for (p, c) in files {
            s.extend(format!("M 100644 inline {p}\ndata {}\n", c.len()).bytes());
            s.extend(c);
            s.push(b'\n');
        }
        s.push(b'\n');
    }
    let mut import = crate::corpus::fixed_git::git()
        .current_dir(dir)
        .args(["fast-import", "--quiet"])
        .stdin(Stdio::piped())
        .spawn()
        .unwrap();
    import.stdin.take().unwrap().write_all(&s).unwrap();
    assert!(import.wait().unwrap().success());
    let mut refs: Vec<RefEntry> = trees
        .iter()
        .map(|(n, _)| RefEntry {
            name: (*n).to_owned(),
            commit: git(dir, &["rev-parse", n]),
            root_tree: git(dir, &["rev-parse", &format!("{n}^{{tree}}")]),
        })
        .collect();
    refs.sort_by(|a, b| a.name.cmp(&b.name));
    refs
}

fn pom(rng: &mut ChaCha8Rng, i: usize) -> String {
    let of = |n: usize| format!("<groupId>org.a</groupId><artifactId>lib{n}</artifactId>");
    let deps: String = (0..rng.random_range(0..3))
        .map(|_| {
            let d = of(rng.random_range(0..3));
            format!("\n    <dependency>{d}<version>1.2.0</version></dependency>")
        })
        .collect();
    format!(
        "<project>\n  {}<version>1.0</version>\n  <dependencies>{deps}\n  </dependencies>\n</project>\n",
        of(i % 3)
    )
}

/// The name and content of the `i`-th file: a build file, a binary one,
/// source or text.
fn file(rng: &mut ChaCha8Rng, i: usize) -> (&'static str, Vec<u8>) {
    match i % 7 {
        6 => return ("pom.xml", pom(rng, i).into_bytes()),
        5 => return ("b.bin", format!("\0\x01 alpha {i}\n").into_bytes()),
        _ => {}
    }
    let mut word = || WORDS[rng.random_range(0..WORDS.len())];
    let go = i % 7 < 2;
    let mut o = match go {
        true => format!("package p\n\nfunc {}() {{ {}() }}\n", word(), word()),
        false => String::new(),
    };
    for _ in 0..i % 5 {
        o += &format!("{} {} {}\n", word(), word(), word());
    }
    o += &format!("id {i}\n");
    (if go { "f.go" } else { "f.txt" }, o.into_bytes())
}

/// Two to six repositories `h<0|1>/r<n>` under `root`, with one to five
/// refs each.
pub fn world(rng: &mut ChaCha8Rng, root: &Path) -> Manifest {
    let files: Vec<_> = (0..rng.random_range(7..25)).map(|i| file(rng, i)).collect();
    // What a directory can hold.
    let dirs: Vec<Vec<(String, Vec<u8>)>> = (0..6)
        .map(|_| {
            (0..rng.random_range(1..5))
                .map(|n| {
                    let (name, content) = &files[rng.random_range(0..files.len())];
                    let name = match *name {
                        "pom.xml" => (*name).to_owned(),
                        _ => format!("{n}{name}"),
                    };
                    (name, content.clone())
                })
                .collect()
        })
        .collect();
    let mut repos = Vec::new();
    for i in 0..rng.random_range(2..7) {
        let id = format!("h{}/r{i}", i % 2);
        let mirror = root.join(format!("r{i}.git"));
        let trees: Vec<(&str, Tree)> = REFS[..rng.random_range(1..=REFS.len())]
            .iter()
            .map(|name| {
                let mut t = Tree::new();
                t.insert("id.txt".into(), b"alpha\n".to_vec());
                for d in DIRS {
                    if rng.random_bool(0.6) {
                        for (f, c) in &dirs[rng.random_range(0..dirs.len())] {
                            t.insert(format!("{d}{f}"), c.clone());
                        }
                    }
                }
                (*name, t)
            })
            .collect();
        repos.push(RepoEntry {
            repo_id: id.clone(),
            host: "h".into(),
            clone_url: format!("https://h.invalid/{id}.git"),
            refs: refs_of(&mirror, &trees),
            mirror_path: mirror,
            hash_algo: HashAlgo::default(),
            default_branch: REFS[0].into(),
        });
    }
    let mut m = Manifest {
        format_version: 1,
        tier: "world".into(),
        repos,
    };
    m.sort();
    m.validate().unwrap();
    m
}

/// `m` without the refs `hidden` names.
pub fn without(m: &Manifest, hidden: &[(String, String)]) -> Manifest {
    let mut r = m.clone();
    for repo in &mut r.repos {
        let id = &repo.repo_id;
        repo.refs
            .retain(|rf| !hidden.iter().any(|(a, b)| a == id && *b == rf.name));
    }
    r.repos.retain(|repo| !repo.refs.is_empty());
    r.validate().unwrap();
    r
}
