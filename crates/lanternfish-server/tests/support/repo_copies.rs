//! [`make_corpus`] for a corpus whose repositories repeat (R41).
//!
//! `make_corpus` runs about ten git processes per repository. Repositories
//! with the same default branch, branches and files get the same commits
//! (author, committer and dates are fixed), so [`make_corpus_copying`]
//! builds each distinct one once and copies its bare mirror, file by file,
//! for the others. Each repository keeps a mirror of its own, under the
//! name `make_corpus` gives it, with the same refs, objects and config
//! (the origin URL is rewritten to the work tree `make_corpus` would have
//! cloned from). One difference: only the built repositories have a work
//! tree under `work/`. [`assert_copies_match`] checks all of this against
//! `make_corpus` on a sample.
//!
//! Include it after `corpus.rs`, as `mod repo_copies;`.

#![allow(dead_code)]

use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};

use lanternfish_core::{Manifest, RepoEntry};

use crate::corpus::{RepoSpec, make_corpus};

/// [`make_corpus`] with each distinct repository built once (under
/// `root/u`) and copied for the repositories with the same content.
pub fn make_corpus_copying(root: &Path, tier: &str, specs: Vec<RepoSpec>) -> Manifest {
    let mut group_of: HashMap<String, usize> = HashMap::new();
    let mut built: Vec<RepoSpec> = Vec::new();
    let mut members: Vec<(&'static str, usize)> = Vec::new();
    for (id, default, branches) in specs {
        let key = format!("{default:?} {branches:?}");
        let g = *group_of.entry(key).or_insert_with(|| {
            let uid: &'static str = Box::leak(format!("u/{:04}", built.len()).into_boxed_str());
            built.push((uid, default, branches));
            built.len() - 1
        });
        members.push((id, g));
    }
    let base = make_corpus(&root.join("u"), tier, built);
    let repos = members
        .into_iter()
        .map(|(id, g)| {
            let src = &base.repos[g];
            let name = id.replace('/', "_");
            let mirror = root.join(format!("{name}.git"));
            copy_mirror(
                &src.mirror_path,
                &mirror,
                &base_work(root, &src.repo_id, true),
                &base_work(root, id, false),
            );
            RepoEntry {
                repo_id: id.to_string(),
                host: src.host.clone(),
                clone_url: format!("https://h.invalid/{name}.git"),
                mirror_path: mirror,
                hash_algo: src.hash_algo,
                default_branch: src.default_branch.clone(),
                refs: src.refs.clone(),
            }
        })
        .collect();
    let m = Manifest {
        format_version: 1,
        tier: tier.into(),
        repos,
    };
    m.validate().unwrap();
    m
}

/// The work tree `make_corpus` clones a repository's mirror from.
fn base_work(root: &Path, id: &str, built: bool) -> PathBuf {
    let root = if built {
        root.join("u")
    } else {
        root.to_path_buf()
    };
    root.join("work").join(id.replace('/', "_"))
}

/// A value as `git config` writes it.
fn config_value(v: &str) -> String {
    let quote = v.starts_with(' ') || v.ends_with(' ') || v.contains(['#', ';']);
    let mut out = String::new();
    for c in v.chars() {
        match c {
            '\\' => out.push_str("\\\\"),
            '"' => out.push_str("\\\""),
            '\n' => out.push_str("\\n"),
            '\t' => out.push_str("\\t"),
            c => out.push(c),
        }
    }
    if quote { format!("\"{out}\"") } else { out }
}

/// Copy the bare mirror `from` to `to`, its origin URL changed from
/// `from_work` to `to_work`.
fn copy_mirror(from: &Path, to: &Path, from_work: &Path, to_work: &Path) {
    copy_dir(from, to);
    let line = |w: &Path| format!("\turl = {}\n", config_value(w.to_str().unwrap()));
    let config = to.join("config");
    let text = std::fs::read_to_string(&config).unwrap();
    let (old, new) = (line(from_work), line(to_work));
    assert_eq!(text.matches(&old).count(), 1, "origin url in {text}");
    std::fs::write(&config, text.replace(&old, &new)).unwrap();
}

fn copy_dir(from: &Path, to: &Path) {
    std::fs::create_dir(to).unwrap();
    for e in std::fs::read_dir(from).unwrap() {
        let e = e.unwrap();
        let t = e.file_type().unwrap();
        let dest = to.join(e.file_name());
        if t.is_dir() {
            copy_dir(&e.path(), &dest);
        } else {
            assert!(t.is_file(), "{:?}: not a file or directory", e.path());
            std::fs::copy(e.path(), &dest).unwrap();
        }
    }
}

/// Every file under `dir`, by path relative to it, with its bytes.
fn tree(dir: &Path) -> BTreeMap<PathBuf, Vec<u8>> {
    fn walk(base: &Path, dir: &Path, out: &mut BTreeMap<PathBuf, Vec<u8>>) {
        for e in std::fs::read_dir(dir).unwrap() {
            let p = e.unwrap().path();
            if p.is_dir() {
                walk(base, &p, out);
            } else {
                let rel = p.strip_prefix(base).unwrap().to_path_buf();
                out.insert(rel, std::fs::read(&p).unwrap());
            }
        }
    }
    let mut out = BTreeMap::new();
    walk(dir, dir, &mut out);
    out
}

/// Build `specs` with `make_corpus` and with [`make_corpus_copying`] under
/// one root each, and check that every repository is the same: id, host,
/// clone URL, hash, default branch, refs (commit and tree ids), mirror
/// name, and every file of the mirror byte for byte, its objects and its
/// config included (the root in the origin URL read as the same).
pub fn assert_copies_match(specs: impl Fn() -> Vec<RepoSpec>) {
    let dir = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).unwrap();
    let (ra, rb) = (dir.path().join("a"), dir.path().join("b"));
    let a = make_corpus(&ra, "cp", specs());
    let b = make_corpus_copying(&rb, "cp", specs());
    assert_eq!(a.repos.len(), b.repos.len());
    // The sample repeats, so some repositories were copied, not built.
    let built = std::fs::read_dir(rb.join("u").join("work"))
        .unwrap()
        .count();
    assert!(built < b.repos.len(), "{built} built: nothing was copied");
    let (sa, sb) = (ra.to_str().unwrap(), rb.to_str().unwrap());
    for (x, y) in a.repos.iter().zip(&b.repos) {
        let id = &x.repo_id;
        assert_eq!(x.repo_id, y.repo_id);
        assert_eq!(x.host, y.host, "{id}");
        assert_eq!(x.clone_url, y.clone_url, "{id}");
        assert_eq!(x.hash_algo, y.hash_algo, "{id}");
        assert_eq!(x.default_branch, y.default_branch, "{id}");
        assert_eq!(x.refs, y.refs, "{id}");
        assert_eq!(
            x.mirror_path.strip_prefix(&ra).unwrap(),
            y.mirror_path.strip_prefix(&rb).unwrap(),
            "{id}"
        );
        let (mut ta, mut tb) = (tree(&x.mirror_path), tree(&y.mirror_path));
        let config = Path::new("config");
        let ca = String::from_utf8(ta.remove(config).unwrap()).unwrap();
        let cb = String::from_utf8(tb.remove(config).unwrap()).unwrap();
        assert_eq!(ca.replace(sa, sb), cb, "{id}: config");
        assert_eq!(ta, tb, "{id}: mirror files");
    }
}
