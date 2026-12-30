//! Publishing: prepared files are staged, linked into the segment of the
//! generation that serves their commits, and named in its table.

mod common;

use std::collections::BTreeMap;
use std::fs;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};

use common::{ref_at, repo_entry, tree_commit};
use lanternfish_core::{Manifest, SkipRules};
use lanternfish_index::SpikeEngine;
use lanternfish_index::limits::BuildOpts;
use lanternfish_index::scip::prepared::{bytes_written_for_test, file_name};
use lanternfish_index::scip::publish::{Published, Publisher, Staged};
use lanternfish_index::scip::table::{self, Opened, Produced, Segment, TABLE_FILE, Table};
use lanternfish_index::scip::{Label, Outcome, Prepared, View};
use lanternfish_index::snapshot::read_record;
use lanternfish_index::update::update_with_scip;

#[path = "common/scip_index.rs"]
mod scip_index;
use scip_index::{DEF, SYM, Tree, UTF8, doc, file_indexes, index, occ, place, store};

const REPO: &str = "synth/scip";

// ----------------------------------------------------------------- helpers

/// A repository with three commits, each on a branch of its own, and an index
/// directory.
struct Fx {
    t: tempfile::TempDir,
    dir: PathBuf,
    /// (commit, root tree)
    commits: Vec<(String, String)>,
}

impl Fx {
    fn new() -> Fx {
        let t = tempfile::tempdir().unwrap();
        let mirror = t.path().join("g.git");
        let commits = ["one", "two", "three"].map(|name| {
            let files: [(&str, &[u8]); 3] = [
                ("a.go", b"func Open() {}\n"),
                ("use.go", b"x.Open()\n"),
                (name, name.as_bytes()),
            ];
            tree_commit(&mirror, &format!("refs/heads/{name}"), &files)
        });
        Fx {
            dir: t.path().join("ix"),
            t,
            commits: commits.to_vec(),
        }
    }

    /// The first `n` commits, the first on the default branch.
    fn manifest(&self, n: usize) -> Manifest {
        let names = ["refs/heads/main", "refs/heads/two", "refs/heads/three"];
        let refs = names.iter().zip(&self.commits).take(n);
        let refs = refs.map(|(name, c)| ref_at(name, c)).collect();
        let mut m = Manifest {
            format_version: 1,
            tier: "scip".into(),
            repos: vec![repo_entry(REPO, &self.t.path().join("g.git"), refs)],
        };
        m.sort();
        m
    }

    fn prepared(&self, n: usize) -> Prepared {
        prepared(&self.commits[n].0)
    }

    fn stage(&self, publisher: &Publisher, n: usize) -> Staged {
        let produced = Produced::new([n as u8; 32], []);
        publisher.stage(&self.prepared(n), produced).unwrap()
    }

    fn index(&self, n: usize, publisher: &Publisher, staged: &[Staged]) -> Published {
        let mut e = SpikeEngine::legacy_d2();
        let scip = Some(publisher.request(staged));
        let made = e.index_with_scip(&self.manifest(n), &self.dir, scip);
        made.unwrap().1
    }

    fn update(&self, n: usize, publisher: &Publisher, staged: &[Staged]) -> Published {
        let made = update_with_scip(
            &self.dir,
            &self.manifest(n),
            &SkipRules::LEGACY_D2,
            &BuildOpts::default(),
            None,
            Some(publisher.request(staged)),
        );
        made.unwrap().unwrap().1
    }

    /// The segment whose table serves, and its directory.
    fn serving(&self) -> (Segment, PathBuf) {
        let rec = read_record(&self.dir).unwrap().unwrap();
        let top = rec.overlay.as_ref().map_or(&rec.base.dir, |o| &o.dir);
        (Segment::serving(&self.dir, &rec), self.dir.join(top))
    }

    fn base(&self) -> PathBuf {
        self.dir.join(read_record(&self.dir).unwrap().unwrap().base.dir)
    }

    /// What is said of `Open` in `use.go` of commit `n`.
    fn label(&self, n: usize) -> Label {
        let table = match Table::open(&self.serving().0) {
            Opened::On(table) => table,
            Opened::Off(_) => return Label::None,
        };
        let tree = tree();
        let view = View::new(REPO, &self.commits[n].0, &tree.listing);
        let (commit, event) = table.commit(view);
        assert!(event.is_none());
        let Some(commit) = commit else {
            return Label::None;
        };
        let (label, event) = table::lookup(&commit, view, "use.go", 2..6);
        assert!(event.is_none());
        label
    }
}

/// The label of a commit that has precise data.
fn known() -> Label {
    Label::Places(vec![place("a.go", 5..9)])
}

fn tree() -> Tree {
    Tree::new(&[("a.go", b"func Open() {}\n"), ("use.go", b"x.Open()\n")])
}

fn prepared(commit: &str) -> Prepared {
    let bytes = index(&[
        doc("a.go", UTF8, &[occ(&[0, 5, 9], SYM, DEF)]),
        doc("use.go", UTF8, &[occ(&[0, 2, 6], SYM, 0)]),
    ]);
    let (_d, s) = store();
    file_indexes(&s, REPO, commit, &[("x.scip", "", &bytes)]);
    match tree().prepare(&s, REPO, commit) {
        Outcome::Prepared(p) => p,
        other => panic!("{other:?}"),
    }
}

fn start(dir: &Path) -> Publisher {
    let (publisher, event) = Publisher::start(dir);
    assert!(event.is_none());
    publisher
}

fn name(staged: &Staged) -> String {
    file_name(&staged.written().name)
}

/// The prepared files in `dir`: the inode and size of each.
fn files(dir: &Path) -> BTreeMap<String, (u64, u64)> {
    let Ok(entries) = fs::read_dir(dir) else {
        return BTreeMap::new();
    };
    let entries = entries.map(|e| e.unwrap());
    let named = entries.map(|e| (e.file_name().into_string().unwrap(), e.metadata().unwrap()));
    named
        .filter(|(name, _)| name.ends_with(".lfprep"))
        .map(|(name, m)| (name, (m.ino(), m.len())))
        .collect()
}

/// The files of each row of the table in `dir` and whether each is in the
/// base, by the format that `scip_table.rs` gives.
fn rows(dir: &Path) -> Vec<Vec<(String, bool)>> {
    let b = fs::read(dir.join(TABLE_FILE)).unwrap();
    let u32_at = |at: usize| u32::from_le_bytes(b[at..at + 4].try_into().unwrap()) as usize;
    let rows = u32_at(12);
    let file = |n: usize| {
        let at = 96 + 40 * rows + 48 * n;
        let name = b[at..at + 32].try_into().unwrap();
        (file_name(&name), b[at + 40] == 1)
    };
    let row = |r: usize| {
        let (first, count) = (u32_at(96 + 40 * r + 32), u32_at(96 + 40 * r + 36));
        (first..first + count).map(file).collect()
    };
    let mut rows: Vec<_> = (0..rows).map(row).collect();
    rows.sort();
    rows
}

fn sorted<T: Ord>(mut v: Vec<T>) -> Vec<T> {
    v.sort();
    v
}

// ------------------------------------------------------------------- tests

/// A commit that the base has files for costs an update a row and no bytes.
#[test]
fn an_update_does_not_copy_stored_scip_bytes() {
    let fx = Fx::new();
    let publisher = start(&fx.dir);
    let first = fx.stage(&publisher, 0);
    fx.index(1, &publisher, std::slice::from_ref(&first));
    let base = fx.base();
    let before = files(&base);
    assert_eq!(before.keys().collect::<Vec<_>>(), [&name(&first)]);
    assert_eq!(rows(&base), [[(name(&first), false)]]);
    assert_eq!(fx.label(0), known());

    let written = bytes_written_for_test();
    let second = fx.stage(&publisher, 1);
    fx.update(2, &publisher, &[first.clone(), second.clone()]);
    let (_, overlay) = fx.serving();
    assert_ne!(overlay, base);
    let want = sorted(vec![
        vec![(name(&first), true)],
        vec![(name(&second), false)],
    ]);
    assert_eq!(rows(&overlay), want);
    // The same inode, and one file more in the whole index directory.
    assert_eq!(files(&base), before);
    let new = files(&overlay);
    assert_eq!(new.keys().collect::<Vec<_>>(), [&name(&second)]);
    let size = new[&name(&second)].1;
    assert_eq!(size, second.written().bytes);
    assert_eq!(bytes_written_for_test() - written, size);
    for n in [0, 1] {
        assert_eq!(fx.label(n), known(), "{n}");
    }
}
