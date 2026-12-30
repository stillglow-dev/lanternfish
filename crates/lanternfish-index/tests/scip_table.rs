//! The table: which prepared files serve which commits of one segment.

mod common;

use std::fs;
use std::ops::Range;
use std::os::unix::process::ExitStatusExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::OnceLock;

use common::{ref_at, repo_entry, tree_commit};
use lanternfish_core::{Engine, Manifest};
use lanternfish_index::scip::prepared::{TMP_PREFIX, Written, file_name};
use lanternfish_index::scip::table::{
    self, Commit, Event, Linked, Looked, MAX_FILES, MAX_ROW_FILES, MAX_ROWS, MAX_TABLE_BYTES,
    OffReason, Opened, Produced, Row, Segment, TABLE_FILE, TABLE_TMP_FILE, Table, TableFile,
    WriteError,
};
use lanternfish_index::scip::{Label, MAX_PLACES, Outcome, Prepared, View, lookup};
use lanternfish_index::snapshot::{CURRENT_FILE, SEGMENTS_DIR, read_record};
use lanternfish_index::update::{TEST_COUNT_FAULTS_ENV, TEST_CRASH_AT_ENV, TEST_ENOSPC_AT_ENV};
use lanternfish_index::{SpikeEngine, nav};

#[path = "common/heap.rs"]
mod heap;
use heap::peak;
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

/// The cases of `scip.rs` and `scip_prepared.rs`.
#[test]
fn a_table_answers_as_memory_does() {
    let tree = tree();
    let own = prepared(REPO, C1);
    let s = Segments::new();
    let here = own.write_file(&s.base).unwrap();
    let rows = [row(&tree, REPO, C1, &[(&here, Linked::Here)])];
    table::write(&s.base(), &rows).unwrap();
    let table = on(&s.base());
    let def = Label::Places(vec![place("a.go", 5..9)]);
    let other = Tree::new(&[("use.go", b"x.Open()\n")]);
    // The repository; its fork with the same commit id; a new commit with the
    // same tree; another listing of the same commit.
    for (repo, commit, tree, known) in [
        (REPO, C1, &tree, true),
        (FORK, C1, &tree, false),
        (REPO, C2, &tree, false),
        (REPO, C1, &other, false),
    ] {
        let view = View::new(repo, commit, &tree.listing);
        let found = table.commit(view);
        assert!(found.event.is_none());
        assert_eq!(found.found.is_some(), known, "{repo} {commit}");
        let Some(found) = found.found else {
            assert_eq!(lookup(&own, view, "use.go", 2..6), Label::None);
            continue;
        };
        for (path, range, labelled) in [
            ("use.go", 2..6, true),
            ("a.go", 5..9, true),
            ("use.go", 2..5, false),
            ("use.go", 1..6, false),
            ("gone.go", 2..6, false),
        ] {
            let looked = table::lookup(&found, view, path, range.clone());
            assert!(looked.event.is_none());
            let want = if labelled { &def } else { &Label::None };
            assert_eq!(&looked.found, want, "{path} {range:?}");
            assert_eq!(looked.found, lookup(&own, view, path, range));
        }
        // The files of one commit say nothing of another.
        for (repo, commit) in [(FORK, C1), (REPO, C2)] {
            let view = View::new(repo, commit, &tree.listing);
            let looked = table::lookup(&found, view, "use.go", 2..6);
            assert_eq!(looked.found, Label::None);
        }
    }
    // A table without a row serves, and has nothing.
    table::write(&s.base(), &[]).unwrap();
    assert_eq!(label(&on(&s.base()), &tree, REPO, C1), Label::None);
}

/// Several files of one commit say what several indexes in memory do: that
/// they agree, that one is silent, that they do not, and too many places.
#[test]
fn several_files_of_a_commit_answer_as_several_indexes_do() {
    let many = "x ".repeat(MAX_PLACES + 1);
    let tree = Tree::new(&[
        ("a.go", b"func Open() {}\n"),
        ("b.go", b"func Open() {}\n"),
        ("c.go", many.as_bytes()),
        ("use.go", b"x.Open() Open x\n"),
    ]);
    let define = |path| doc(path, UTF8, &[occ(&[0, 5, 9], SYM, DEF)]);
    let uses = |at: &[&[u64]]| {
        let parts: Vec<_> = at.iter().map(|r| occ(r, SYM, 0)).collect();
        doc("use.go", UTF8, &parts)
    };
    let everywhere: Vec<_> = (0..=MAX_PLACES as u64)
        .map(|i| occ(&[0, i * 2, i * 2 + 1], "s . . . x.", DEF))
        .collect();
    let in_a = index(&[define("a.go"), uses(&[&[0, 2, 6], &[0, 9, 13]])]);
    // The same places, but other numbers of files.
    let also_a = index(&[define("a.go"), define_nothing("b.go"), uses(&[&[0, 2, 6]])]);
    let in_b = index(&[define("b.go"), uses(&[&[0, 2, 6]])]);
    let too_many = index(&[
        doc("c.go", UTF8, &everywhere),
        doc("use.go", UTF8, &[occ(&[0, 14, 15], "s . . . x.", 0)]),
    ]);
    let view = View::new(REPO, C1, &tree.listing);
    let mut met = [0; 3];
    for of in [
        &[&in_a, &also_a][..],
        &[&in_a, &in_b],
        &[&in_a, &too_many],
        &[&in_b, &too_many, &also_a],
    ] {
        let names = ["1.scip", "2.scip", "3.scip"];
        let all: Vec<_> = names
            .iter()
            .zip(of)
            .map(|(n, b)| (*n, "", &b[..]))
            .collect();
        let memory = prepared_from(&tree, REPO, C1, &all);
        let s = Segments::new();
        let written: Vec<_> = all
            .iter()
            .map(|one| {
                let p = prepared_from(&tree, REPO, C1, &[*one]);
                p.write_file(&s.base).unwrap()
            })
            .collect();
        let files: Vec<_> = written.iter().map(|w| (w, Linked::Here)).collect();
        table::write(&s.base(), &[row(&tree, REPO, C1, &files)]).unwrap();
        let commit = on(&s.base()).commit(view).found.unwrap();
        for (path, len) in [("a.go", 15), ("b.go", 15), ("use.go", 16)] {
            for start in 0..len {
                for end in start..=len {
                    let looked = table::lookup(&commit, view, path, start..end);
                    assert!(looked.event.is_none());
                    let want = lookup(&memory, view, path, start..end);
                    met[match want {
                        Label::None => 0,
                        Label::Places(_) => 1,
                        Label::TooMany => 2,
                    }] += 1;
                    assert_eq!(looked.found, want, "{path} {start}..{end}");
                }
            }
        }
    }
    assert!(met.iter().all(|n| *n > 0), "{met:?}");
}

/// A document that is bound and has no occurrence.
fn define_nothing(path: &str) -> Vec<u8> {
    doc(path, UTF8, &[])
}

#[test]
fn a_withdrawn_index_does_not_return() {
    let tree = tree();
    let s = Segments::new();
    let (own, fork) = (prepared(REPO, C1), prepared(FORK, C1));
    let here = own.write_file(&s.base).unwrap();
    let kept = fork.write_file(&s.base).unwrap();
    let rows = [
        row(&tree, REPO, C1, &[(&here, Linked::Here)]),
        row(&tree, FORK, C1, &[(&kept, Linked::Here)]),
    ];
    table::write(&s.base(), &rows).unwrap();
    let newer = [row(&tree, FORK, C1, &[(&kept, Linked::Base)])];
    table::write(&s.overlay(), &newer).unwrap();

    let def = Label::Places(vec![place("a.go", 5..9)]);
    let newest = on(&s.overlay());
    assert_eq!(label(&newest, &tree, REPO, C1), Label::None);
    assert_eq!(label(&newest, &tree, FORK, C1), def);
    // The older segment still has the row and the file, and both are good.
    assert_eq!(label(&on(&s.base()), &tree, REPO, C1), def);

    // Nor when the newest table is off, or there is none.
    let path = s.overlay.join(TABLE_FILE);
    fs::write(&path, b"x").unwrap();
    assert!(matches!(off(&s.overlay()), OffReason::Table(_)));
    fs::remove_file(&path).unwrap();
    assert_eq!(off(&s.overlay()), OffReason::NoTable);

    // By construction: a lookup is given one table and no segment, and the
    // answer is made from what that one gave.
    let _: for<'a, 'b> fn(&'a Table, View<'b>) -> Looked<Option<Commit>> = Table::commit;
    let _: for<'a, 'b> fn(&'a Commit, View<'b>, &str, Range<usize>) -> Looked<Label> =
        table::lookup;
}

/// A file goes bad after its table was opened: off for every commit, said
/// once, and not on again when the file is back.
#[test]
fn a_file_that_goes_bad_later_turns_the_table_off_for_good() {
    let tree = tree();
    let s = Segments::new();
    let here = prepared(REPO, C1).write_file(&s.base).unwrap();
    let other = prepared(FORK, C1).write_file(&s.base).unwrap();
    let rows = [
        row(&tree, REPO, C1, &[(&here, Linked::Here)]),
        row(&tree, FORK, C1, &[(&other, Linked::Here)]),
    ];
    table::write(&s.base(), &rows).unwrap();
    let table = on(&s.base());
    let view = |repo| View::new(repo, C1, &tree.listing);
    let before = table.commit(view(REPO)).found.unwrap();

    let path = s.base.join(file_name(&here.name));
    let bytes = fs::read(&path).unwrap();
    fs::remove_file(&path).unwrap();
    let looked = table.commit(view(REPO));
    assert!(looked.found.is_none());
    assert_eq!(
        format!("{looked:?}"),
        "Looked { found: None, event: Some(OperatorOnly(..)) }"
    );
    let event = looked.event.unwrap();
    let Event::Off(OffReason::File { name, .. }) = event.for_log() else {
        panic!("{:?}", event.for_log());
    };
    assert_eq!(*name, file_name(&here.name));

    fs::write(&path, &bytes).unwrap();
    for repo in [REPO, FORK] {
        let looked = table.commit(view(repo));
        assert!(looked.found.is_none() && looked.event.is_none(), "{repo}");
    }
    // What was opened before is still whole.
    let looked = table::lookup(&before, view(REPO), "use.go", 2..6);
    assert!(matches!(looked.found, Label::Places(_)));
    on(&s.base());
}

#[test]
fn a_bad_record_is_no_label_and_an_event() {
    let tree = tree();
    let s = Segments::new();
    let here = prepared(REPO, C1).write_file(&s.base).unwrap();
    let path = s.base.join(file_name(&here.name));
    let mut bytes = fs::read(&path).unwrap();
    // The first byte of the first record, which is that of `a.go`. Opening
    // does not read it.
    bytes[128] ^= 1;
    fs::write(&path, &bytes).unwrap();
    let rows = [row(&tree, REPO, C1, &[(&here, Linked::Here)])];
    table::write(&s.base(), &rows).unwrap();
    let table = on(&s.base());
    let view = View::new(REPO, C1, &tree.listing);
    let commit = table.commit(view).found.unwrap();
    let bad = table::lookup(&commit, view, "a.go", 5..9);
    // As a range without a label.
    assert_eq!(bad.found, Label::None);
    let event = bad.event.unwrap();
    let Event::Record { name, .. } = event.for_log() else {
        panic!("{:?}", event.for_log());
    };
    assert_eq!(*name, file_name(&here.name));
    // The other file's record is good, and the table stays on.
    assert_ne!(label(&table, &tree, REPO, C1), Label::None);
}

// ------------------------------------------------------------------- bytes

// The layout, written down a second time.
const HEADER: usize = 96;
const ROW: usize = 40;
const FILE: usize = 48;
const AT_FORMAT: usize = 8;
const AT_ROWS: usize = 12;
const AT_SCHEME: usize = 16;
const AT_SEGMENT: usize = 48;
const AT_FILES: usize = 80;
const AT_PREPARED_FORMAT: usize = 84;
const AT_OPERATOR: usize = 88;

fn u32_at(b: &[u8], at: usize) -> usize {
    u32::from_le_bytes(b[at..at + 4].try_into().unwrap()) as usize
}

fn operator_at(b: &[u8]) -> usize {
    u64::from_le_bytes(b[AT_OPERATOR..AT_OPERATOR + 8].try_into().unwrap()) as usize
}

fn put(b: &mut [u8], at: usize, bytes: &[u8]) {
    b[at..at + bytes.len()].copy_from_slice(bytes);
}

/// `body` and its checksum.
fn summed(body: &[u8]) -> Vec<u8> {
    let sum = blake3::derive_key("lanternfish scip table file v1", body);
    [body, &sum[..]].concat()
}

/// A good table in the base of `s`: a row of [`REPO`] with two files and one of
/// [`FORK`] with one, each made from what `produced` gives for it.
fn sample(s: &Segments, turn: bool, produced: &dyn Fn(&str) -> Produced) -> Vec<u8> {
    let tree = tree();
    let less = index(&[doc("a.go", UTF8, &[occ(&[0, 5, 9], SYM, DEF)])]);
    let one = prepared(REPO, C1).write_file(&s.base).unwrap();
    let two = prepared_from(&tree, REPO, C1, &[("y.scip", "", &less)]);
    let two = two.write_file(&s.base).unwrap();
    let fork = prepared(FORK, C1).write_file(&s.base).unwrap();
    let row = |repo, of: &[&Written]| {
        let mut files: Vec<_> = of.iter().map(|w| TableFile::new(w, Linked::Here)).collect();
        if turn {
            files.reverse();
        }
        Row::new(View::new(repo, C1, &tree.listing), files, produced(repo))
    };
    let mut rows = vec![row(REPO, &[&one, &two]), row(FORK, &[&fork])];
    if turn {
        rows.reverse();
    }
    table::write(&s.base(), &rows).unwrap();
    fs::read(s.base.join(TABLE_FILE)).unwrap()
}

fn made_from(repo: &str) -> Produced {
    Produced {
        manifest: [repo.len() as u8; 32],
        indexes: vec![([2; 32], "web".into()), ([1; 32], String::new())],
    }
}

/// What is compared is every byte before the operator section: the header, the
/// rows and the files. It is all that a lookup is made from. The operator
/// section may differ, as what it records did: the hashes and roots of the
/// store's files, which no lookup reads. The checksum after it is of the whole
/// file, so it differs too.
#[test]
fn table_bytes_do_not_depend_on_order_or_hidden_names() {
    let s = Segments::new();
    let one = sample(&s, false, &made_from);
    // The same rows and files in another order: the same file.
    assert_eq!(sample(&s, true, &made_from), one);
    // In another directory too.
    assert_eq!(sample(&Segments::new(), false, &made_from), one);
    // And the same indexes in another order.
    let turned = |repo: &str| {
        let mut p = made_from(repo);
        p.indexes.reverse();
        p
    };
    assert_eq!(sample(&s, false, &turned), one);

    let lookup_section = |b: &[u8]| b[..operator_at(b)].to_vec();
    assert_eq!(operator_at(&one), HEADER + 2 * ROW + 3 * FILE);
    let secret = |_: &str| Produced {
        manifest: [9; 32],
        indexes: vec![([8; 32], "secret/project".into()); 5],
    };
    for (what, other) in [
        ("other hashes and roots", sample(&s, false, &secret)),
        ("another order too", sample(&s, true, &secret)),
        ("none", sample(&s, false, &|_| Produced::default())),
    ] {
        assert_ne!(other, one, "{what}");
        assert_eq!(lookup_section(&other), lookup_section(&one), "{what}");
    }
    // The operator gets back what was recorded, in the order of the rows.
    sample(&s, false, &made_from);
    let back = table::produced(&s.base()).unwrap();
    assert_eq!(format!("{back:?}"), "OperatorOnly(..)");
    let mut want = [made_from(REPO), made_from(FORK)];
    want.iter_mut().for_each(|p| p.indexes.sort());
    let mut back = back.for_log().clone();
    back.sort_by_key(|p| p.manifest);
    want.sort_by_key(|p| p.manifest);
    assert_eq!(back, want);

    // No repository, commit, path or symbol is there as text.
    let text = String::from_utf8_lossy(&one).into_owned();
    for hidden in [REPO, FORK, C1, "a.go", "use.go", "Open", "scip"] {
        assert!(!text.contains(hidden), "{hidden}");
    }
}

/// Why the base's table is off when it is `b`, and the most heap that finding
/// it took.
fn off_as(s: &Segments, b: &[u8]) -> (OffReason, usize) {
    fs::write(s.base.join(TABLE_FILE), b).unwrap();
    let segment = s.base();
    let (opened, heap) = peak(|| Table::open(&segment));
    match opened {
        Opened::Off(why) => (why.for_log().clone(), heap),
        Opened::On(_) => panic!("a hostile table serves"),
    }
}

#[test]
fn a_table_cut_at_any_byte_or_with_any_byte_flipped_is_off() {
    let s = Segments::new();
    let good = sample(&s, false, &made_from);
    for len in 0..good.len() {
        let (why, _) = off_as(&s, &good[..len]);
        assert!(matches!(why, OffReason::Table(_)), "{len}: {why:?}");
    }
    for at in 0..good.len() {
        for bit in [1, 0x80] {
            let mut b = good.clone();
            b[at] ^= bit;
            let (why, _) = off_as(&s, &b);
            assert!(matches!(why, OffReason::Table(_)), "{at}: {why:?}");
        }
    }
    off_as(&s, &[&good[..], b"x"].concat());
    // Cut, with the right checksum of what is left.
    for len in 0..operator_at(&good) {
        off_as(&s, &summed(&good[..len]));
    }
    fs::write(s.base.join(TABLE_FILE), &good).unwrap();
    on(&s.base());
}

/// Each with a right checksum, so that the rule itself is what refuses it.
#[test]
fn a_hostile_table_with_a_right_checksum_is_off() {
    let s = Segments::new();
    let good = sample(&s, false, &made_from);
    let body = &good[..good.len() - 32];
    assert_eq!(summed(body), good);
    // The row with two files may be the first or the second.
    let row = |n: usize| HEADER + n * ROW;
    let file = |n: usize| HEADER + 2 * ROW + n * FILE;
    let two = usize::from(u32_at(body, row(0) + 36) == 1);
    let pair = u32_at(body, row(two) + 32);
    let swap = |b: &mut Vec<u8>, x: usize, y: usize, len: usize| {
        let (left, right) = b.split_at_mut(y);
        left[x..x + len].swap_with_slice(&mut right[..len]);
    };
    type Harm<'a> = Box<dyn Fn(&mut Vec<u8>) + 'a>;
    let set = |at: usize, v: u32| -> Harm<'_> { Box::new(move |b| put(b, at, &v.to_le_bytes())) };
    let set64 = |at: usize, v: u64| -> Harm<'_> { Box::new(move |b| put(b, at, &v.to_le_bytes())) };
    let end = operator_at(body) as u64;
    let harms: Vec<(&str, &str, Harm)> = vec![
        ("magic", "magic", set(0, 7)),
        ("format", "format", set(AT_FORMAT, 2)),
        ("prepared format", "format", set(AT_PREPARED_FORMAT, 1)),
        ("scheme", "scheme", set(AT_SCHEME, 7)),
        ("segment", "bound to another segment", set(AT_SEGMENT, 7)),
        ("rows", "too many", set(AT_ROWS, u32::MAX)),
        (
            "rows over the cap",
            "too many",
            set(AT_ROWS, MAX_ROWS as u32 + 1),
        ),
        (
            "rows at the cap",
            "cut short",
            set(AT_ROWS, MAX_ROWS as u32),
        ),
        ("files", "too many", set(AT_FILES, u32::MAX)),
        (
            "files over the cap",
            "too many",
            set(AT_FILES, MAX_FILES as u32 + 1),
        ),
        (
            "files at the cap",
            "cut short",
            set(AT_FILES, MAX_FILES as u32),
        ),
        ("one row less", "bounds", set(AT_ROWS, 1)),
        ("no rows", "bounds", set(AT_ROWS, 0)),
        (
            "section past the end",
            "bounds",
            set64(AT_OPERATOR, u64::MAX),
        ),
        ("section one off", "bounds", set64(AT_OPERATOR, end + 1)),
        ("section at 0", "bounds", set64(AT_OPERATOR, 0)),
        (
            "rows turned",
            "order of the rows",
            Box::new(|b| swap(b, row(0), row(1), 32)),
        ),
        (
            "a row twice",
            "order of the rows",
            Box::new(|b| b.copy_within(row(0)..row(0) + 32, row(1))),
        ),
        ("first past the end", "a row's files", set(row(0) + 32, 3)),
        (
            "first is the largest",
            "a row's files",
            set(row(1) + 32, u32::MAX),
        ),
        ("rows overlap", "a row's files", set(row(1) + 32, 0)),
        ("a row without files", "a row's files", set(row(0) + 36, 0)),
        ("count past the end", "a row's files", set(row(1) + 36, 3)),
        (
            "count overflows",
            "a row's files",
            set(row(0) + 36, u32::MAX),
        ),
        (
            "count over the cap",
            "a row's files",
            set(row(0) + 36, MAX_ROW_FILES as u32 + 1),
        ),
        (
            "a file twice",
            "order of a row's files",
            Box::new(|b| b.copy_within(file(pair)..file(pair) + FILE, file(pair + 1))),
        ),
        (
            "files turned",
            "order of a row's files",
            Box::new(|b| swap(b, file(pair), file(pair + 1), FILE)),
        ),
        ("a flag of none", "where a file is", set(file(0) + 40, 2)),
        ("not zero", "where a file is", set(file(0) + 44, 1)),
        (
            "the base of a base",
            "where a file is",
            set(file(0) + 40, 1),
        ),
    ];
    for (what, why, harm) in &harms {
        let mut b = body.to_vec();
        harm(&mut b);
        let (got, heap) = off_as(&s, &summed(&b));
        let OffReason::Table(got) = got else {
            panic!("{what}: {got:?}");
        };
        assert!(got.contains(why), "{what}: {got}");
        // No count that the file gives is what is allocated.
        assert!(heap < 64 << 10, "{what}: {heap}");
    }
    // A file of no row, after those of the last one.
    let mut b = body.to_vec();
    let at = operator_at(body);
    b.splice(at..at, [0; FILE]);
    put(&mut b, AT_FILES, &4u32.to_le_bytes());
    put(&mut b, AT_OPERATOR, &((at + FILE) as u64).to_le_bytes());
    let (why, _) = off_as(&s, &summed(&b));
    assert_eq!(why, OffReason::Table("files of no row".into()));
    // A name or a size that is not a file's.
    for at in [0, 32] {
        let mut b = body.to_vec();
        b[file(0) + at] ^= 1;
        let (why, _) = off_as(&s, &summed(&b));
        assert!(!matches!(why, OffReason::NoTable | OffReason::Segment(_)));
    }

    // The operator section is not decoded for a lookup, so nothing in it is a
    // reason; whoever asks for it is refused.
    let at = operator_at(body);
    let many = {
        let mut b = body.to_vec();
        put(&mut b, at + 32, &u32::MAX.to_le_bytes());
        b
    };
    let more = [body, &b"x"[..]].concat();
    for b in [
        &many,
        &more,
        &body[..at].to_vec(),
        &body[..at + 40].to_vec(),
    ] {
        fs::write(s.base.join(TABLE_FILE), summed(b)).unwrap();
        on(&s.base());
        let segment = s.base();
        let (read, heap) = peak(|| table::produced(&segment));
        assert!(read.is_err() && heap < 64 << 10, "{heap}");
    }

    // Over the size, by its length alone.
    let path = s.base.join(TABLE_FILE);
    let f = fs::File::create(&path).unwrap();
    f.set_len(MAX_TABLE_BYTES + 1).unwrap();
    assert_eq!(off(&s.base()), OffReason::Table("too large".into()));
    // No regular file.
    fs::remove_file(&path).unwrap();
    fs::create_dir(&path).unwrap();
    assert!(matches!(off(&s.base()), OffReason::Table(_)));
    fs::remove_dir(&path).unwrap();
    std::os::unix::fs::symlink(s.overlay.join("overlay.json"), &path).unwrap();
    assert!(matches!(off(&s.base()), OffReason::Table(_)));
}

#[test]
fn a_table_of_another_scheme_is_off_and_no_error() {
    let s = Segments::new();
    let good = sample(&s, false, &made_from);
    let mut b = good[..good.len() - 32].to_vec();
    put(&mut b, AT_SCHEME, &[3; 32]);
    assert_eq!(off_as(&s, &summed(&b)).0, OffReason::Table("scheme".into()));
    // `Opened` has no error for a caller to pass on.
    let _: fn(&Segment) -> Opened = Table::open;
}

#[test]
fn a_table_is_bound_to_its_segment_and_not_to_nav() {
    let tree = tree();
    let s = Segments::new();
    let here = prepared(REPO, C1).write_file(&s.overlay).unwrap();
    prepared(REPO, C1).write_file(&s.base).unwrap();
    let rows = [row(&tree, REPO, C1, &[(&here, Linked::Here)])];
    table::write(&s.overlay(), &rows).unwrap();
    table::write(&s.base(), &rows).unwrap();
    let bound = |dir: &Path| fs::read(dir.join(TABLE_FILE)).unwrap()[AT_SEGMENT..][..32].to_vec();
    // Under a key of its own.
    let nav_base = nav::base_binding(&s.base).unwrap();
    let nav_overlay = nav::overlay_binding(&nav_base, &s.overlay, false).unwrap();
    assert_ne!(bound(&s.base), nav_base);
    assert_ne!(bound(&s.overlay), nav_overlay);
    // Whatever becomes of nav.
    for dir in [&s.base, &s.overlay] {
        fs::write(dir.join(nav::NAV_FILE), b"another format").unwrap();
    }
    on(&s.base());
    on(&s.overlay());

    let elsewhere = OffReason::Table("bound to another segment".into());
    // The base's in the overlay, and the other way round.
    let of_overlay = fs::read(s.overlay.join(TABLE_FILE)).unwrap();
    let of_base = fs::read(s.base.join(TABLE_FILE)).unwrap();
    fs::write(s.overlay.join(TABLE_FILE), &of_base).unwrap();
    fs::write(s.base.join(TABLE_FILE), &of_overlay).unwrap();
    assert_eq!(off(&s.base()), elsewhere);
    assert_eq!(off(&s.overlay()), elsewhere);
    fs::write(s.overlay.join(TABLE_FILE), &of_overlay).unwrap();
    fs::write(s.base.join(TABLE_FILE), &of_base).unwrap();
    on(&s.overlay());
    // Another overlay; another base under the same one.
    fs::write(s.overlay.join("overlay.json"), b"{ }").unwrap();
    assert_eq!(off(&s.overlay()), elsewhere);
    fs::write(s.overlay.join("overlay.json"), b"{}").unwrap();
    on(&s.overlay());
    fs::write(s.base.join("lanternfish.idx"), &index_files()[1]).unwrap();
    assert_eq!(off(&s.overlay()), elsewhere);
    assert_eq!(off(&s.base()), elsewhere);
    // An overlay with documents binds its own index.
    let with_docs = Segment::overlay(&s.overlay, &s.base, true);
    assert!(matches!(off(&with_docs), OffReason::Segment(_)));
    fs::write(s.overlay.join("lanternfish.idx"), &index_files()[0]).unwrap();
    table::write(&with_docs, &rows).unwrap();
    on(&with_docs);
    assert_eq!(off(&s.overlay()), elsewhere);
    fs::write(s.overlay.join("lanternfish.idx"), &index_files()[1]).unwrap();
    assert_eq!(off(&with_docs), elsewhere);
}

#[test]
fn rows_that_no_table_can_have_are_not_written() {
    let tree = tree();
    let s = Segments::new();
    let here = prepared(REPO, C1).write_file(&s.base).unwrap();
    let numbered = |n: usize| {
        let mut w = here.clone();
        w.name[..8].copy_from_slice(&(n as u64).to_le_bytes());
        w
    };
    let some = |n: usize| -> Vec<TableFile> {
        (0..n)
            .map(|n| TableFile::new(&numbered(n), Linked::Here))
            .collect()
    };
    let view = View::new(REPO, C1, &tree.listing);
    let of = |files| Row::new(view, files, Produced::default());
    let commits = |n: usize, files: usize| -> Vec<Row> {
        (0..n)
            .map(|n| {
                let commit = format!("{n:040x}");
                let view = View::new(REPO, &commit, &tree.listing);
                Row::new(view, some(files), Produced::default())
            })
            .collect()
    };
    let long = Produced {
        indexes: vec![([0; 32], "r".repeat(1 << 20))],
        ..Produced::default()
    };
    for (what, rows) in [
        ("a commit twice", vec![of(some(1)), of(some(1))]),
        ("no files", vec![of(Vec::new())]),
        ("too many files of a row", vec![of(some(MAX_ROW_FILES + 1))]),
        ("a file twice", vec![of([some(1), some(1)].concat())]),
        (
            "the base of a base",
            vec![of(vec![TableFile::new(&here, Linked::Base)])],
        ),
        ("too many rows", commits(MAX_ROWS + 1, 1)),
        (
            "too many files",
            commits(MAX_FILES / MAX_ROW_FILES + 1, MAX_ROW_FILES),
        ),
        ("a long root", vec![Row::new(view, some(1), long)]),
    ] {
        let got = table::write(&s.base(), &rows);
        assert!(matches!(got, Err(WriteError::Rows(_))), "{what}: {got:?}");
        assert!(!s.base.join(TABLE_FILE).exists(), "{what}");
    }
    table::write(&s.base(), &[of(some(MAX_ROW_FILES))]).unwrap();
    assert!(matches!(off(&s.base()), OffReason::File { .. }));
}

// -------------------------------------------------------------------- kill

/// Set in the child of the test below: the base segment it writes to.
const CHILD_DIR: &str = "LANTERNFISH_TEST_SCIP_TABLE_DIR";

/// This test again in a process of its own, that only writes to `dir`.
fn child(dir: &Path, seams: &[(&str, &str)]) -> Output {
    Command::new(std::env::current_exe().unwrap())
        .args(["--exact", "--nocapture"])
        .arg("a_kill_before_the_rename_leaves_no_table_under_the_final_name")
        .env(CHILD_DIR, dir)
        .envs(seams.iter().copied())
        .output()
        .unwrap()
}

#[test]
fn a_kill_before_the_rename_leaves_no_table_under_the_final_name() {
    if let Some(dir) = std::env::var_os(CHILD_DIR) {
        table::write(&Segment::base(Path::new(&dir)), &[]).unwrap();
        return;
    }
    let there = |s: &Segments| [TABLE_FILE, TABLE_TMP_FILE].map(|f| s.base.join(f).exists());
    let s = Segments::new();
    let out = child(&s.base, &[(TEST_COUNT_FAULTS_ENV, "1")]);
    assert!(out.status.success(), "{out:?}");
    let err = String::from_utf8_lossy(&out.stderr);
    let points: Vec<&str> = err.lines().filter(|l| l.contains("FAULT ")).collect();
    assert_eq!(
        points,
        [
            "IOFAULT 0 write_synced",
            "FAULT 0 scip_table_tmp_written",
            "IOFAULT 1 scip_table_rename",
            "IOFAULT 2 fsync",
        ]
    );
    assert_eq!(there(&s), [true, false]);
    on(&s.base());

    let s = Segments::new();
    let out = child(&s.base, &[(TEST_CRASH_AT_ENV, "0")]);
    assert_eq!(out.status.signal(), Some(9), "{out:?}");
    assert_eq!(there(&s), [false, true]);
    assert_eq!(off(&s.base()), OffReason::NoTable);
    // What it left is in nobody's way.
    table::write(&s.base(), &[]).unwrap();
    assert_eq!(there(&s), [true, false]);
    on(&s.base());

    // A full disk, while the temporary file is written and after: nothing
    // under either name.
    for at in ["0", "1"] {
        let s = Segments::new();
        let out = child(&s.base, &[(TEST_ENOSPC_AT_ENV, at)]);
        assert!(!out.status.success(), "{out:?}");
        assert_eq!(there(&s), [false, false], "{at}");
    }
}

// ----------------------------------------------------- garbage and stripping

/// An index directory whose generations are made from `commits` trees.
struct Generations {
    _t: tempfile::TempDir,
    dir: PathBuf,
    steps: Vec<Manifest>,
    engine: SpikeEngine,
}

impl Generations {
    fn new() -> Generations {
        let t = tempfile::tempdir().unwrap();
        let mirror = t.path().join("g.git");
        let steps = ["one", "two", "three"].map(|name| {
            let files: [(&str, &[u8]); 2] = [("same", b"same\n"), (name, name.as_bytes())];
            manifest(&mirror, &tree_commit(&mirror, "refs/heads/main", &files))
        });
        Generations {
            dir: t.path().join("ix"),
            _t: t,
            steps: steps.to_vec(),
            engine: SpikeEngine::legacy_d2(),
        }
    }

    /// The base's directory and, if there is one, the overlay's.
    fn segments(&self) -> (PathBuf, Option<PathBuf>) {
        let rec = read_record(&self.dir).unwrap().unwrap();
        let overlay = rec.overlay.map(|o| self.dir.join(o.dir));
        (self.dir.join(rec.base.dir), overlay)
    }
}

/// Put a table with one row, its file and what killed writers leave into the
/// segment. The names of the first two, and of the others.
fn plant(segment: &Segment, dir: &Path) -> ([String; 2], [String; 2]) {
    let written = prepared(REPO, C1).write_file(dir).unwrap();
    let rows = [row(&tree(), REPO, C1, &[(&written, Linked::Here)])];
    table::write(segment, &rows).unwrap();
    let left = [TABLE_TMP_FILE.to_string(), format!("{TMP_PREFIX}1-0.tmp")];
    for f in &left {
        fs::write(dir.join(f), b"left").unwrap();
    }
    ([TABLE_FILE.to_string(), file_name(&written.name)], left)
}

/// Which of `names` are in `dir`.
fn there(dir: &Path, names: &[String]) -> Vec<bool> {
    names.iter().map(|n| dir.join(n).exists()).collect()
}

#[test]
fn garbage_collection_takes_a_table_and_its_files_with_their_segment() {
    let mut g = Generations::new();
    let dir = g.dir.clone();
    g.engine.index(&g.steps[0], &dir).unwrap();
    let (base, _) = g.segments();
    assert_eq!(base.canonicalize().unwrap(), dir.canonicalize().unwrap());
    let (live, left) = plant(&Segment::base(&dir), &dir);

    // An update cleans up what writers left, and nothing that is live.
    g.engine.update(&g.steps[1], &dir).unwrap();
    assert_eq!(there(&dir, &live), [true; 2]);
    assert_eq!(there(&dir, &left), [false; 2]);
    on(&Segment::base(&dir));

    // An overlay goes with everything in it.
    let first = g.segments().1.unwrap();
    let record = read_record(&dir).unwrap().unwrap();
    let docs = record.overlay.unwrap().docs > 0;
    plant(&Segment::overlay(&first, &dir, docs), &first);
    on(&Segment::overlay(&first, &dir, docs));
    g.engine.update(&g.steps[2], &dir).unwrap();
    assert!(!first.exists());

    // So do the files of a base that was in place, and of one that was not.
    plant(&Segment::base(&dir), &dir);
    g.engine.compact(&g.steps[2], &dir).unwrap();
    for names in [&live, &left] {
        assert_eq!(there(&dir, names), [false; 2]);
    }
    let (second, _) = g.segments();
    plant(&Segment::base(&second), &second);
    g.engine.compact(&g.steps[2], &dir).unwrap();
    assert!(!second.exists());
    let segments = fs::read_dir(dir.join(SEGMENTS_DIR)).unwrap();
    assert_eq!(segments.count(), 1, "only the live base");
}

/// `index` over what a killed first build left.
#[test]
fn a_first_build_keeps_no_old_table_or_file() {
    let mut g = Generations::new();
    let dir = g.dir.clone();
    g.engine.index(&g.steps[0], &dir).unwrap();
    let (live, left) = plant(&Segment::base(&dir), &dir);
    fs::remove_file(dir.join(CURRENT_FILE)).unwrap();
    g.engine.index(&g.steps[0], &dir).unwrap();
    assert_eq!(there(&dir, &live), [false; 2]);
    assert_eq!(there(&dir, &left), [false; 2]);
}

#[test]
fn strip_takes_a_table_and_its_files_from_dead_segments_only() {
    let mut g = Generations::new();
    let dir = g.dir.clone();
    g.engine.index(&g.steps[0], &dir).unwrap();
    g.engine.update(&g.steps[1], &dir).unwrap();
    let (live, left) = plant(&Segment::base(&dir), &dir);
    // As a killed update leaves it.
    let dead = dir.join(SEGMENTS_DIR).join("ov-99999999");
    fs::create_dir_all(&dead).unwrap();
    fs::copy(dir.join("lanternfish.idx"), dead.join("lanternfish.idx")).unwrap();
    plant(&Segment::base(&dead), &dead);
    fs::write(dead.join("notes"), b"not ours").unwrap();

    let report = nav::strip(&dir).unwrap();
    assert_eq!(report.removed.len(), 2 + 4, "{report:?}");
    assert_eq!(there(&dir, &live), [true; 2]);
    assert_eq!(there(&dir, &left), [false; 2]);
    on(&Segment::base(&dir));
    assert_eq!(there(&dead, &live), [false; 2]);
    assert_eq!(there(&dead, &left), [false; 2]);
    // Only files of the names it knows.
    assert!(dead.join("notes").exists() && dead.join("lanternfish.idx").exists());
}
