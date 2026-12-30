//! The table: which prepared files serve which commits of one segment.

mod common;

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

use common::{ref_at, repo_entry, tree_commit};
use lanternfish_core::{Engine, Manifest};
use lanternfish_index::SpikeEngine;
use lanternfish_index::scip::prepared::{Written, file_name};
use lanternfish_index::scip::table::{
    self, Linked, OffReason, Opened, Produced, Row, Segment, Table, TableFile,
};
use lanternfish_index::scip::{Label, Outcome, Prepared, View};

#[path = "common/scip_index.rs"]
mod scip_index;
use scip_index::{
    C1, C2, DEF, FORK, REPO, SYM, Tree, UTF8, doc, file_indexes, index, occ, place, store,
};

// ----------------------------------------------------------------- helpers

fn manifest(mirror: &Path, c: &(String, String)) -> Manifest {
    let mut m = Manifest {
        format_version: 1,
        tier: "scip".into(),
        repos: vec![repo_entry(
            "synth/scip",
            mirror,
            vec![ref_at("refs/heads/main", c)],
        )],
    };
    m.sort();
    m
}

/// The bytes of `lanternfish.idx` of two different small indexes.
fn index_files() -> &'static [Vec<u8>; 2] {
    static MADE: OnceLock<[Vec<u8>; 2]> = OnceLock::new();
    MADE.get_or_init(|| {
        let t = tempfile::tempdir().unwrap();
        ["one", "other"].map(|name| {
            let mirror = t.path().join(format!("{name}.git"));
            let c = tree_commit(&mirror, "refs/heads/main", &[(name, name.as_bytes())]);
            let dir = t.path().join(name);
            let mut e = SpikeEngine::legacy_d2();
            e.index(&manifest(&mirror, &c), &dir).unwrap();
            fs::read(dir.join("lanternfish.idx")).unwrap()
        })
    })
}

/// A base segment and an overlay without docs over it.
struct Segments {
    _dir: tempfile::TempDir,
    base: PathBuf,
    overlay: PathBuf,
}

impl Segments {
    fn new() -> Segments {
        let dir = tempfile::tempdir().unwrap();
        let (base, overlay) = (dir.path().join("base-1"), dir.path().join("ov-2"));
        fs::create_dir(&base).unwrap();
        fs::create_dir(&overlay).unwrap();
        fs::write(base.join("lanternfish.idx"), &index_files()[0]).unwrap();
        fs::write(overlay.join("overlay.json"), b"{}").unwrap();
        Segments {
            _dir: dir,
            base,
            overlay,
        }
    }

    fn base(&self) -> Segment {
        Segment::base(&self.base)
    }

    fn overlay(&self) -> Segment {
        Segment::overlay(&self.overlay, &self.base, false)
    }
}

/// `Open` defined in `a.go` and used in `use.go`.
fn tree() -> Tree {
    Tree::new(&[("a.go", b"func Open() {}\n"), ("use.go", b"x.Open()\n")])
}

/// What an index of [`tree`] gives for `commit` of `repo`.
fn prepared(repo: &str, commit: &str) -> Prepared {
    let bytes = index(&[
        doc("a.go", UTF8, &[occ(&[0, 5, 9], SYM, DEF)]),
        doc("use.go", UTF8, &[occ(&[0, 2, 6], SYM, 0)]),
    ]);
    prepared_from(&tree(), repo, commit, &[("x.scip", "", &bytes)])
}

fn prepared_from(
    tree: &Tree,
    repo: &str,
    commit: &str,
    indexes: &[(&str, &str, &[u8])],
) -> Prepared {
    let (_d, s) = store();
    file_indexes(&s, repo, commit, indexes);
    match tree.prepare(&s, repo, commit) {
        Outcome::Prepared(p) => p,
        other => panic!("{other:?}"),
    }
}

fn row(tree: &Tree, repo: &str, commit: &str, files: &[(&Written, Linked)]) -> Row {
    let files = files.iter().map(|(w, l)| TableFile::new(w, *l)).collect();
    let view = View::new(repo, commit, &tree.listing);
    Row::new(view, files, Produced::default())
}

fn on(segment: &Segment) -> Table {
    match Table::open(segment) {
        Opened::On(t) => t,
        Opened::Off(why) => panic!("{:?}", why.for_log()),
    }
}

/// Why nothing of `segment` is served. What it shows to one who does not ask
/// for the operator's log is nothing.
fn off(segment: &Segment) -> OffReason {
    let opened = Table::open(segment);
    assert!(matches!(opened, Opened::Off(_)), "a row is served");
    assert_eq!(format!("{opened:?}"), "Off(OperatorOnly(..))");
    match opened {
        Opened::Off(why) => why.for_log().clone(),
        Opened::On(_) => unreachable!(),
    }
}

/// What `table` says of `Open` in `use.go`.
fn label(table: &Table, tree: &Tree, repo: &str, commit: &str) -> Label {
    let view = View::new(repo, commit, &tree.listing);
    let commit = table.commit(view);
    assert!(commit.event.is_none());
    let Some(commit) = commit.found else {
        return Label::None;
    };
    let looked = table::lookup(&commit, view, "use.go", 2..6);
    assert!(looked.event.is_none());
    looked.found
}

// ------------------------------------------------------------------- tests

/// Two good rows, one with its file here and one with its file in the base;
/// then one thing is wrong with one file, and neither is served.
#[test]
fn a_table_with_one_bad_file_serves_no_row() {
    let tree = tree();
    let (own, fork) = (prepared(REPO, C1), prepared(FORK, C1));
    let def = Label::Places(vec![place("a.go", 5..9)]);
    // Two served rows, and the path of the first one's file.
    let good = || {
        let s = Segments::new();
        let here = own.write_file(&s.overlay).unwrap();
        let below = fork.write_file(&s.base).unwrap();
        let rows = [
            row(&tree, REPO, C1, &[(&here, Linked::Here)]),
            row(&tree, FORK, C1, &[(&below, Linked::Base)]),
        ];
        table::write(&s.overlay(), &rows).unwrap();
        let table = on(&s.overlay());
        for repo in [REPO, FORK] {
            assert_eq!(label(&table, &tree, repo, C1), def, "{repo}");
        }
        let path = s.overlay.join(file_name(&here.name));
        (s, path, here, below)
    };
    // The reason names the file, for the operator only.
    let refused = |s: &Segments, what: &str| match off(&s.overlay()) {
        OffReason::File { name, why } => (name, why),
        other => panic!("{what}: {other:?}"),
    };

    // The file on disk is not what it was.
    let bytes = {
        let (_s, path, ..) = good();
        fs::read(path).unwrap()
    };
    let longer = [&bytes[..], b"x"].concat();
    let shorter = &bytes[..bytes.len() - 1];
    type Harm<'a> = Box<dyn Fn(&Path) + 'a>;
    let harms: [(&str, Harm); 5] = [
        ("missing", Box::new(|p| fs::remove_file(p).unwrap())),
        ("longer", Box::new(|p| fs::write(p, &longer).unwrap())),
        ("shorter", Box::new(|p| fs::write(p, shorter).unwrap())),
        ("empty", Box::new(|p| fs::write(p, b"").unwrap())),
        (
            "a link",
            Box::new(|p| {
                let to = p.with_extension("aside");
                fs::rename(p, &to).unwrap();
                std::os::unix::fs::symlink(to, p).unwrap();
            }),
        ),
    ];
    for (what, harm) in &harms {
        let (s, path, here, _) = good();
        harm(&path);
        assert_eq!(refused(&s, what).0, file_name(&here.name), "{what}");
    }
    // Any byte of its header.
    let (s, path, ..) = good();
    for at in 0..128 {
        let mut b = bytes.clone();
        b[at] ^= 1;
        fs::write(&path, &b).unwrap();
        refused(&s, &format!("header byte {at}"));
    }
    fs::write(&path, &bytes).unwrap();
    on(&s.overlay());

    // The table says something else of a file that is good.
    let (s, _, here, below) = good();
    let sized = |by: i64| Written {
        bytes: here.bytes.checked_add_signed(by).unwrap(),
        ..here.clone()
    };
    let (more, less) = (sized(1), sized(-1));
    let of = |repo, commit, w: &Written, linked| row(&tree, repo, commit, &[(w, linked)]);
    let second = of(FORK, C1, &below, Linked::Base);
    for (what, bad, why) in [
        ("larger", of(REPO, C1, &more, Linked::Here), "another size"),
        ("smaller", of(REPO, C1, &less, Linked::Here), "another size"),
        (
            "another commit's",
            of(REPO, C2, &here, Linked::Here),
            "bound to another commit",
        ),
        (
            "another repository's",
            of("h/acme/web", C1, &here, Linked::Here),
            "bound to another commit",
        ),
        (
            "in the base, not here",
            of(REPO, C1, &below, Linked::Here),
            "No such file",
        ),
        (
            "here, not in the base",
            of(REPO, C1, &here, Linked::Base),
            "No such file",
        ),
    ] {
        table::write(&s.overlay(), &[bad, second.clone()]).unwrap();
        let got = refused(&s, what).1;
        assert!(got.contains(why), "{what}: {got}");
    }
}
