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
use lanternfish_index::scip::prepared::{
    MAX_RECORD_BYTES, PreparedFile, Written, file_name, lookup_in_for_test,
};
use lanternfish_index::scip::table::{
    self, Commit, Linked, LogKind, LogRecord, MAX_OPEN_HEAP, MAX_ROW_FILES, MAX_ROWS, Opened,
    OperatorOnly, Produced, Row, Segment, TABLE_FILE, Table, TableFile, WriteError, root_hash,
};
use lanternfish_index::scip::{
    Label, Limits, MAX_PLACES, Outcome, Prepared, Preparer, View, lookup,
};
use lanternfish_index::snapshot::{CURRENT_FILE, SEGMENTS_DIR, SnapshotRecord, read_record};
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
    match Table::open_for_test(segment) {
        Opened::On(t) => t,
        Opened::Off(why) => panic!("{}", why.for_log().text()),
    }
}

/// Why nothing of `segment` is served. What it shows to one who does not ask
/// for the operator's log is nothing.
fn off(segment: &Segment) -> LogRecord {
    let opened = Table::open_for_test(segment);
    assert!(matches!(opened, Opened::Off(_)), "a row is served");
    assert_eq!(format!("{opened:?}"), "Off(OperatorOnly(..))");
    match opened {
        Opened::Off(why) => why.for_log(),
        Opened::On(_) => unreachable!(),
    }
}

/// That the table itself is why nothing is served, and what of it.
#[track_caller]
fn is_table(why: &LogRecord, text: &str) {
    assert_eq!(why.kind, LogKind::Table, "{}", why.text());
    assert_eq!(why.file(), None);
    assert!(why.text().contains(text), "{} is not {text}", why.text());
}

/// The names in `dir` of temporary files.
fn temporary(dir: &Path) -> Vec<String> {
    let names = fs::read_dir(dir).unwrap();
    let names = names.map(|e| e.unwrap().file_name().into_string().unwrap());
    names
        .filter(|n| n.starts_with(".lanternfish-tmp-"))
        .collect()
}

/// What `table` says of `Open` in `use.go`.
fn label(table: &Table, tree: &Tree, repo: &str, commit: &str) -> Label {
    let view = View::new(repo, commit, &tree.listing);
    let (commit, event) = table.commit(view);
    assert!(event.is_none());
    let Some(commit) = commit else {
        return Label::None;
    };
    let (label, event) = table::lookup(&commit, view, "use.go", 2..6);
    assert!(event.is_none());
    label
}

// ------------------------------------------------------------------- tests

/// Two good rows, one with its file here and one with its file in the base;
/// then one thing is wrong with one file, and once that is found neither is
/// served: a file that is not there or has another size is found at once, any
/// other when it is first used.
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
    let refused = |s: &Segments, repo: &str, commit: &str, what: &str| {
        let why = match Table::open_for_test(&s.overlay()) {
            Opened::Off(why) => why.for_log(),
            Opened::On(table) => {
                let (found, event) = table.commit(View::new(repo, commit, &tree.listing));
                assert!(found.is_none(), "{what}");
                assert!(!table.is_on(), "{what}");
                assert_eq!(label(&table, &tree, FORK, C1), Label::None, "{what}");
                event.expect(what).for_log()
            }
        };
        assert_eq!(why.kind, LogKind::File, "{what}: {}", why.text());
        (why.file().unwrap().to_string(), why.text().to_string())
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
        // Seen without a look into the file.
        assert_eq!(off(&s.overlay()).kind, LogKind::File, "{what}");
        assert_eq!(
            refused(&s, REPO, C1, what).0,
            file_name(&here.name),
            "{what}"
        );
    }
    // Any byte of its header.
    let (s, path, ..) = good();
    for at in 0..128 {
        let mut b = bytes.clone();
        b[at] ^= 1;
        fs::write(&path, &b).unwrap();
        refused(&s, REPO, C1, &format!("header byte {at}"));
    }
    fs::write(&path, &bytes).unwrap();
    assert_eq!(label(&on(&s.overlay()), &tree, REPO, C1), def);

    // The table says something else of a file that is good.
    let (s, _, here, below) = good();
    let sized = |by: i64| Written {
        bytes: here.bytes.checked_add_signed(by).unwrap(),
        ..here.clone()
    };
    let (more, less) = (sized(1), sized(-1));
    let second = row(&tree, FORK, C1, &[(&below, Linked::Base)]);
    for (what, (repo, commit, file, linked), why) in [
        ("larger", (REPO, C1, &more, Linked::Here), "another size"),
        ("smaller", (REPO, C1, &less, Linked::Here), "another size"),
        (
            "another commit's",
            (REPO, C2, &here, Linked::Here),
            "bound to another commit",
        ),
        (
            "another repository's",
            ("h/acme/web", C1, &here, Linked::Here),
            "bound to another commit",
        ),
        (
            "in the base, not here",
            (REPO, C1, &below, Linked::Here),
            "No such file",
        ),
        (
            "here, not in the base",
            (REPO, C1, &here, Linked::Base),
            "No such file",
        ),
    ] {
        let bad = row(&tree, repo, commit, &[(file, linked)]);
        table::write(&s.overlay(), &[bad, second.clone()]).unwrap();
        let got = refused(&s, repo, commit, what).1;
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
        let (found, event) = table.commit(view);
        assert!(event.is_none());
        assert_eq!(found.is_some(), known, "{repo} {commit}");
        let Some(found) = found else {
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
            let (got, event) = table::lookup(&found, view, path, range.clone());
            assert!(event.is_none());
            let want = if labelled { &def } else { &Label::None };
            assert_eq!(&got, want, "{path} {range:?}");
            assert_eq!(got, lookup(&own, view, path, range));
        }
        // The files of one commit say nothing of another.
        for (repo, commit) in [(FORK, C1), (REPO, C2)] {
            let view = View::new(repo, commit, &tree.listing);
            let (got, _) = table::lookup(&found, view, "use.go", 2..6);
            assert_eq!(got, Label::None);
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
        let table = on(&s.base());
        let commit = table.commit(view).0.unwrap();
        for (path, len) in [("a.go", 15), ("b.go", 15), ("use.go", 16)] {
            for start in 0..len {
                for end in start..=len {
                    let (got, event) = table::lookup(&commit, view, path, start..end);
                    assert!(event.is_none());
                    let want = lookup(&memory, view, path, start..end);
                    met[match want {
                        Label::None => 0,
                        Label::Places(_) => 1,
                        Label::TooMany => 2,
                    }] += 1;
                    assert_eq!(got, want, "{path} {start}..{end}");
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
    is_table(&off(&s.overlay()), "cut short");
    fs::remove_file(&path).unwrap();
    assert_eq!(off(&s.overlay()).kind, LogKind::NoTable);

    // By construction: a lookup is given one table and no segment, and the
    // answer is made from what that one gave.
    type Told<T> = (T, Option<OperatorOnly>);
    let _: for<'a, 'b> fn(&'a Table, View<'b>) -> Told<Option<Commit<'a>>> = Table::commit;
    let _: fn(&Commit<'_>, View<'_>, &str, Range<usize>) -> Told<Label> = table::lookup;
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
    let before = table.commit(view(FORK)).0.unwrap();
    let found = |c: &Commit| table::lookup(c, view(FORK), "use.go", 2..6);
    assert!(matches!(found(&before), (Label::Places(_), None)));
    assert!(table.is_on());

    let path = s.base.join(file_name(&here.name));
    let bytes = fs::read(&path).unwrap();
    fs::remove_file(&path).unwrap();
    // Not found before the file is used.
    assert!(matches!(found(&before), (Label::Places(_), None)));
    let (gone, event) = table.commit(view(REPO));
    assert!(gone.is_none() && !table.is_on());
    assert_eq!(format!("{event:?}"), "Some(OperatorOnly(..))");
    let event = event.unwrap().for_log();
    assert_eq!(event.kind, LogKind::File);
    assert_eq!(event.file(), Some(&*file_name(&here.name)));

    fs::write(&path, &bytes).unwrap();
    for repo in [REPO, FORK] {
        assert!(matches!(table.commit(view(repo)), (None, None)), "{repo}");
    }
    // Nor for whoever had the files of another commit open.
    assert_eq!(found(&before), (Label::None, None));
    assert!(!table.is_on());
    assert!(on(&s.base()).is_on());
}

/// A file is verified on its first use and not again, unless it is another by
/// then: one that says the same is good, and one that does not turns the table
/// off.
#[test]
fn a_file_is_verified_once_for_an_opened_table() {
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
    assert_eq!(table.verified_for_test(), 0);
    let def = Label::Places(vec![place("a.go", 5..9)]);
    for (repo, verified) in [(REPO, 1), (REPO, 1), (FORK, 2), (REPO, 2), (FORK, 2)] {
        assert_eq!(label(&table, &tree, repo, C1), def);
        assert_eq!(table.verified_for_test(), verified, "{repo}");
    }
    // Written again: the same bytes in another file.
    prepared(REPO, C1).write_file(&s.base).unwrap();
    for _ in 0..2 {
        assert_eq!(label(&table, &tree, REPO, C1), def);
        assert_eq!(table.verified_for_test(), 3);
    }
    // Another file of the same size, with the same `mtime`.
    let path = s.base.join(file_name(&here.name));
    let modified = fs::metadata(&path).unwrap().modified().unwrap();
    let mut bytes = fs::read(&path).unwrap();
    *bytes.last_mut().unwrap() ^= 1;
    let aside = s.base.join("aside");
    fs::write(&aside, &bytes).unwrap();
    let file = fs::File::options().write(true).open(&aside).unwrap();
    file.set_modified(modified).unwrap();
    fs::rename(&aside, &path).unwrap();
    let (found, event) = table.commit(View::new(REPO, C1, &tree.listing));
    assert!(found.is_none() && event.is_some() && !table.is_on());
}

/// A file that was verified is written to in place, and all that a writer can
/// put back is as it was: the inode, the size and `mtime`. It is verified
/// again.
#[test]
fn a_file_rewritten_in_place_is_verified_again() {
    use std::os::unix::fs::MetadataExt;
    let tree = tree();
    let s = Segments::new();
    let here = prepared(REPO, C1).write_file(&s.base).unwrap();
    let rows = [row(&tree, REPO, C1, &[(&here, Linked::Here)])];
    table::write(&s.base(), &rows).unwrap();
    let table = on(&s.base());
    let path = s.base.join(file_name(&here.name));
    let good = fs::read(&path).unwrap();
    let rewrite = |bytes: &[u8]| {
        let before = fs::metadata(&path).unwrap();
        // Until the system's clock, which has coarse ticks, is another.
        let after = loop {
            let mut f = fs::File::options().write(true).open(&path).unwrap();
            std::io::Write::write_all(&mut f, bytes).unwrap();
            f.set_modified(before.modified().unwrap()).unwrap();
            let after = f.metadata().unwrap();
            if (after.ctime(), after.ctime_nsec()) != (before.ctime(), before.ctime_nsec()) {
                break after;
            }
            std::thread::sleep(std::time::Duration::from_millis(1));
        };
        let same = |m: &fs::Metadata| (m.dev(), m.ino(), m.len(), m.mtime(), m.mtime_nsec());
        assert_eq!(same(&after), same(&before));
    };
    let def = Label::Places(vec![place("a.go", 5..9)]);
    assert_eq!(label(&table, &tree, REPO, C1), def);
    assert_eq!(table.verified_for_test(), 1);
    rewrite(&good);
    for _ in 0..2 {
        assert_eq!(label(&table, &tree, REPO, C1), def);
        assert_eq!(table.verified_for_test(), 2);
    }
    let mut bad = good.clone();
    *bad.last_mut().unwrap() ^= 1;
    rewrite(&bad);
    let (found, event) = table.commit(View::new(REPO, C1, &tree.listing));
    assert_eq!(table.verified_for_test(), 3);
    assert!(found.is_none() && !table.is_on());
    let event = event.unwrap().for_log();
    assert_eq!(event.kind, LogKind::File);
    assert_eq!(event.file(), Some(&*file_name(&here.name)));
}

/// Set in the child of the test below.
const CHILD_FILES: &str = "LANTERNFISH_TEST_SCIP_TABLE_FILES";

/// With no file descriptor left there is no label and an event, and with one
/// there is a label again.
#[test]
fn too_many_open_files_is_no_label_now_and_leaves_the_table_on() {
    if std::env::var_os(CHILD_FILES).is_none() {
        let name = "too_many_open_files_is_no_label_now_and_leaves_the_table_on";
        let out = Command::new("sh")
            .args(["-c", "ulimit -n 64 && exec \"$@\"", "sh"])
            .arg(std::env::current_exe().unwrap())
            .args(["--exact", "--nocapture", name])
            .env(CHILD_FILES, "1")
            .output()
            .unwrap();
        assert!(out.status.success(), "{out:?}");
        assert!(String::from_utf8_lossy(&out.stdout).contains("1 passed"));
        return;
    }
    let tree = tree();
    let s = Segments::new();
    let here = prepared(REPO, C1).write_file(&s.base).unwrap();
    let rows = [row(&tree, REPO, C1, &[(&here, Linked::Here)])];
    table::write(&s.base(), &rows).unwrap();
    let table = on(&s.base());
    let view = View::new(REPO, C1, &tree.listing);
    let def = Label::Places(vec![place("a.go", 5..9)]);
    // Before the file was verified, and after.
    for _ in 0..2 {
        let mut held = Vec::new();
        while let Ok(f) = fs::File::open("/dev/null") {
            held.push(f);
        }
        for _ in 0..2 {
            let (found, event) = table.commit(view);
            let event = event.unwrap().for_log();
            assert!(found.is_none() && table.is_on());
            assert_eq!(event.kind, LogKind::Passing, "{}", event.text());
            assert_eq!(event.file(), Some(&*file_name(&here.name)));
        }
        drop(held);
        assert_eq!(label(&table, &tree, REPO, C1), def);
    }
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
    let commit = table.commit(view).0.unwrap();
    let (bad, event) = table::lookup(&commit, view, "a.go", 5..9);
    // As a range without a label, to the last letter.
    let (none, no_event) = table::lookup(&commit, view, "gone.go", 5..9);
    assert_eq!(bad, Label::None);
    assert_eq!(format!("{bad:?}"), format!("{none:?}"));
    assert!(no_event.is_none());
    // Nor does what is for the operator show anything by itself.
    let event = event.unwrap();
    assert_eq!(format!("{event:?}"), "OperatorOnly(..)");
    let event = event.for_log();
    assert_eq!(format!("{event:?}"), "LogRecord { kind: Record, .. }");
    assert_eq!(event.kind, LogKind::Record);
    assert_eq!(event.file(), Some(&*file_name(&here.name)));
    assert!(table.is_on());
    // The other file's record is good, and the table stays on.
    assert_ne!(label(&table, &tree, REPO, C1), Label::None);
}

/// Two files of a commit label a range the same, and the one that goes bad
/// while the two labels are compared is the one that is named.
#[test]
fn an_event_names_the_file_that_failed() {
    let tree = Tree::new(&[
        ("a.go", b"func Open() {}\n"),
        ("use.go", b"x.Open()\n"),
        ("z.go", b"z\n"),
    ]);
    let less = index(&[
        doc("a.go", UTF8, &[occ(&[0, 5, 9], SYM, DEF)]),
        doc("use.go", UTF8, &[occ(&[0, 2, 6], SYM, 0)]),
        // Bound, so that the file is another.
        define_nothing("z.go"),
    ]);
    let more = index(&[
        doc("a.go", UTF8, &[occ(&[0, 5, 9], SYM, DEF)]),
        doc("use.go", UTF8, &[occ(&[0, 2, 6], SYM, 0)]),
    ]);
    let s = Segments::new();
    let written = [&less, &more].map(|bytes| {
        let p = prepared_from(&tree, REPO, C1, &[("x.scip", "", bytes)]);
        p.write_file(&s.base).unwrap()
    });
    let files = [(&written[0], Linked::Here), (&written[1], Linked::Here)];
    table::write(&s.base(), &[row(&tree, REPO, C1, &files)]).unwrap();
    let view = View::new(REPO, C1, &tree.listing);
    for w in &written {
        let name = file_name(&w.name);
        let path = s.base.join(&name);
        let good = fs::read(&path).unwrap();
        let table = on(&s.base());
        let commit = table.commit(view).0.unwrap();
        let (found, _) = table::lookup(&commit, view, "use.go", 2..6);
        assert_eq!(found, Label::Places(vec![place("a.go", 5..9)]));
        // The first byte of the first path, `a.go`, in place: the record of
        // `use.go` and the place lists are still good, and it is found by the
        // binary search after that path.
        let mut bad = good.clone();
        let paths = u64::from_le_bytes(good[88..96].try_into().unwrap()) as usize;
        bad[paths] = 0xff;
        fs::write(&path, &bad).unwrap();
        let (found, event) = table::lookup(&commit, view, "use.go", 2..6);
        assert_eq!(found, Label::None);
        assert_eq!(event.unwrap().for_log().file(), Some(&*name));
        fs::write(&path, &good).unwrap();
    }
}

/// Two indexes of one commit label a range of `big.go` differently, so there
/// is no label. The record of the first is over the cap: neither the file of
/// both nor a table of a file for each may give the second's.
#[test]
fn a_record_over_the_cap_in_one_file_silences_the_path_in_all() {
    const ROWS: usize = MAX_RECORD_BYTES / 13;
    let content = "x ".repeat(ROWS);
    let tree = Tree::new(&[
        ("big.go", content.as_bytes()),
        ("def.go", b"x\n"),
        ("use.go", b"x\n"),
    ]);
    let (own, other) = ("s . . . own.", "s . . . other.");
    let all: Vec<_> = (0..ROWS as u64)
        .map(|i| occ(&[0, i * 2, i * 2 + 1], own, u64::from(i == 0)))
        .collect();
    let big = index(&[
        doc("big.go", UTF8, &all),
        doc("use.go", UTF8, &[occ(&[0, 0, 1], own, 0)]),
    ]);
    let small = index(&[
        doc("big.go", UTF8, &[occ(&[0, 0, 1], other, 0)]),
        doc("def.go", UTF8, &[occ(&[0, 0, 1], other, DEF)]),
    ]);
    let mut limits = Limits::default();
    limits.reader.doc_occurrences = ROWS;
    let prepare = |indexes: &[(&str, &str, &[u8])]| {
        let (_d, s) = store();
        file_indexes(&s, REPO, C1, indexes);
        let mut preparer = Preparer::with_limits(limits);
        match tree.prepare_with(&mut preparer, &s, REPO, C1).0 {
            Outcome::Prepared(p) => p,
            other => panic!("{other:?}"),
        }
    };
    let (first, second) = (("1.scip", "", &big[..]), ("2.scip", "", &small[..]));
    let memory = prepare(&[first, second]);
    let s = Segments::new();
    let both = memory.write_file(&s.overlay).unwrap();
    let path = s.overlay.join(file_name(&both.name));
    let file = PreparedFile::open_for_test(&path, &both.name).unwrap();
    let written = [first, second].map(|i| prepare(&[i]).write_file(&s.base).unwrap());
    let dropped = [&both, &written[0], &written[1]].map(|w| w.not_stored);
    assert_eq!(dropped, [1, 1, 0]);
    let files = [(&written[0], Linked::Here), (&written[1], Linked::Here)];
    table::write(&s.base(), &[row(&tree, REPO, C1, &files)]).unwrap();
    let table = on(&s.base());
    let view = View::new(REPO, C1, &tree.listing);
    let commit = table.commit(view).0.unwrap();
    let in_big = Label::Places(vec![place("big.go", 0..1)]);
    let in_def = Label::Places(vec![place("def.go", 0..1)]);
    // The last is what the cap costs: the two on disk say less, and the same.
    for (path, range, in_memory, on_disk) in [
        ("big.go", 0..1, &Label::None, &Label::None),
        ("use.go", 0..1, &in_big, &in_big),
        ("def.go", 0..1, &in_def, &in_def),
        ("big.go", 2..3, &in_big, &Label::None),
    ] {
        let from_file = lookup_in_for_test(&file, view, path, range.clone()).unwrap();
        let (from_table, event) = table::lookup(&commit, view, path, range.clone());
        assert!(event.is_none());
        assert_eq!(&lookup(&memory, view, path, range.clone()), in_memory);
        assert_eq!(&from_file, on_disk, "{path} {range:?}");
        assert_eq!(&from_table, on_disk, "{path} {range:?}");
    }
}

/// No limit is shared: three hundred commits with as much for the operator as
/// the store allows, which were over the size of one table together, and three
/// hundred others. Two that are over a limit of one row are left out alone.
#[test]
fn no_commit_takes_the_room_of_another() {
    let tree = tree();
    let s = Segments::new();
    let root = |n: usize| format!("{n:04}{}", "r".repeat(4092));
    let roots: Vec<String> = (0..65).map(root).collect();
    let made_of = |n: usize| {
        let indexes = roots[..n].iter().map(|r| ([n as u8; 32], &r[..]));
        Produced::new([7; 32], indexes)
    };
    let commits: Vec<String> = (0..602).map(|n| format!("{n:040x}")).collect();
    let mut rows = Vec::new();
    for (n, commit) in commits.iter().enumerate() {
        let written = prepared(REPO, commit).write_file(&s.base).unwrap();
        let (files, indexes) = match n {
            0..300 => (1, 64),
            300..600 => (1, 1),
            600 => (1, 65),
            _ => (MAX_ROW_FILES + 1, 1),
        };
        let files = (0..files).map(|f| {
            let mut w = written.clone();
            w.name[0] ^= f as u8;
            TableFile::new(&w, Linked::Here)
        });
        let view = View::new(REPO, commit, &tree.listing);
        rows.push(Row::new(view, files.collect(), made_of(indexes)));
    }
    let left_out = table::write(&s.base(), &rows).unwrap().unwrap();
    assert_eq!(format!("{left_out:?}"), "OperatorOnly(..)");
    let left_out = left_out.for_log();
    assert_eq!(left_out.kind, LogKind::LeftOut);
    let lines: Vec<&str> = left_out.text().lines().collect();
    assert_eq!(lines.len(), 2, "{lines:?}");
    for (line, commit) in lines.iter().zip(&commits[600..]) {
        assert!(line.contains(REPO) && line.contains(commit), "{line}");
    }
    // As the module's comment counts it.
    let len = fs::metadata(s.base.join(TABLE_FILE)).unwrap().len();
    assert_eq!(len, 128 + 300 * (40 + 48 + 36 + 64 * 64) + 300 * 188);
    assert!(len <= 128 + 600 * 7244);

    let table = on(&s.base());
    let def = Label::Places(vec![place("a.go", 5..9)]);
    for (n, commit) in commits.iter().enumerate() {
        let want = if n < 600 { &def } else { &Label::None };
        assert_eq!(&label(&table, &tree, REPO, commit), want, "{n}");
    }
    assert!(table.is_on());
    // With none left out there is nothing to tell.
    assert!(table::write(&s.base(), &rows[..600]).unwrap().is_none());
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
    Produced::new([repo.len() as u8; 32], [([2; 32], "web"), ([1; 32], "")])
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
    let turned =
        |repo: &str| Produced::new([repo.len() as u8; 32], [([1; 32], ""), ([2; 32], "web")]);
    assert_eq!(sample(&s, false, &turned), one);

    let lookup_section = |b: &[u8]| b[..operator_at(b)].to_vec();
    assert_eq!(operator_at(&one), HEADER + 2 * ROW + 3 * FILE);
    let secret = |_: &str| Produced::new([9; 32], [([8; 32], "secret/project"); 5]);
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
    let hex = |b: [u8; 32]| blake3::Hash::from_bytes(b).to_hex().to_string();
    let line = |repo: &str| {
        let index = |sha: u8, root| {
            let (sha, root) = (hex([sha; 32]), hex(root_hash(root)));
            format!(" index {sha} root {root}")
        };
        let manifest = hex([repo.len() as u8; 32]);
        format!("manifest {manifest}{}{}", index(1, ""), index(2, "web"))
    };
    let back = back.for_log();
    assert_eq!(back.kind, LogKind::Produced);
    let mut lines: Vec<&str> = back.text().lines().collect();
    lines.sort_unstable();
    let mut want = [line(REPO), line(FORK)];
    want.sort_unstable();
    assert_eq!(lines, want);
    // A root is as long as any other, and not there as text.
    let long = "secret/".repeat(500);
    let with = |root: &str| sample(&s, false, &|_| Produced::new([9; 32], [([8; 32], root)]));
    let (long, short) = (with(&long), with(""));
    assert_eq!(long.len(), short.len());
    assert!(!String::from_utf8_lossy(&long).contains("secret"));

    // No repository, commit, path or symbol is there as text.
    let text = String::from_utf8_lossy(&one).into_owned();
    for hidden in [REPO, FORK, C1, "a.go", "use.go", "Open", "scip"] {
        assert!(!text.contains(hidden), "{hidden}");
    }
}

/// Why the base's table is off when it is `b`, and the most heap that finding
/// it took.
fn off_as(s: &Segments, b: &[u8]) -> (LogRecord, usize) {
    fs::write(s.base.join(TABLE_FILE), b).unwrap();
    let segment = s.base();
    let (opened, heap) = peak(|| Table::open_for_test(&segment));
    match opened {
        Opened::Off(why) => (why.for_log(), heap),
        Opened::On(_) => panic!("a hostile table serves"),
    }
}

#[test]
fn a_table_cut_at_any_byte_or_with_any_byte_flipped_is_off() {
    let s = Segments::new();
    let good = sample(&s, false, &made_from);
    for len in 0..good.len() {
        let (why, _) = off_as(&s, &good[..len]);
        assert_eq!(why.kind, LogKind::Table, "{len}: {}", why.text());
    }
    for at in 0..good.len() {
        for bit in [1, 0x80] {
            let mut b = good.clone();
            b[at] ^= bit;
            let (why, _) = off_as(&s, &b);
            assert_eq!(why.kind, LogKind::Table, "{at}: {}", why.text());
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
        ("format", "format", set(AT_FORMAT, 1)),
        ("prepared format", "format", set(AT_PREPARED_FORMAT, 2)),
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
            set(AT_FILES, (MAX_ROWS * MAX_ROW_FILES) as u32 + 1),
        ),
        (
            "files at the cap",
            "cut short",
            set(AT_FILES, (MAX_ROWS * MAX_ROW_FILES) as u32),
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
        assert_eq!(got.kind, LogKind::Table, "{what}: {}", got.text());
        assert!(got.text().contains(why), "{what}: {}", got.text());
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
    is_table(&why, "files of no row");
    // A name or a size that is not a file's.
    for at in [0, 32] {
        let mut b = body.to_vec();
        b[file(0) + at] ^= 1;
        assert_eq!(off_as(&s, &summed(&b)).0.kind, LogKind::File);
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

    // More for the operator than two rows can have, by its length alone.
    let path = s.base.join(TABLE_FILE);
    fs::write(&path, body).unwrap();
    let f = fs::File::options().write(true).open(&path).unwrap();
    f.set_len((at + 2 * (36 + 64 * 64) + 32) as u64).unwrap();
    is_table(&off(&s.base()), "checksum");
    f.set_len((at + 2 * (36 + 64 * 64) + 33) as u64).unwrap();
    is_table(&off(&s.base()), "bounds");
    // No regular file.
    fs::remove_file(&path).unwrap();
    fs::create_dir(&path).unwrap();
    is_table(&off(&s.base()), "no regular file");
    fs::remove_dir(&path).unwrap();
    std::os::unix::fs::symlink(s.overlay.join("overlay.json"), &path).unwrap();
    is_table(&off(&s.base()), "");
}

/// The head of `good` with other counts, and the rest a hole as long as a
/// table of those counts is.
fn sparse(s: &Segments, good: &[u8], rows: u64, files: u64) {
    let at = HEADER as u64 + rows * ROW as u64 + files * FILE as u64;
    let mut head = good[..HEADER].to_vec();
    put(&mut head, AT_ROWS, &(rows as u32).to_le_bytes());
    put(&mut head, AT_FILES, &(files as u32).to_le_bytes());
    put(&mut head, AT_OPERATOR, &at.to_le_bytes());
    let path = s.base.join(TABLE_FILE);
    fs::write(&path, head).unwrap();
    let f = fs::File::options().write(true).open(&path).unwrap();
    f.set_len(at + rows * (36 + 64 * 64) + 32).unwrap();
}

/// What is allocated does not follow from a header or a file's length: a file
/// of one block that says it is the largest table there can be.
#[test]
fn a_sparse_table_of_any_size_is_off_in_little_memory() {
    let s = Segments::new();
    let good = sample(&s, false, &made_from);
    let (most_rows, full) = (MAX_ROWS as u64, MAX_ROW_FILES as u64);
    for (rows, files, why) in [
        (100_000, 100_000 * full, "a row's files"),
        (most_rows, most_rows * full, "a row's files"),
        (most_rows, most_rows, "a row's files"),
        // More files than the rows can have, and fewer than they must.
        (1, full + 1, "bounds: not the files"),
        (1, most_rows * full, "bounds: not the files"),
        (100_000, 99_999, "bounds: not the files"),
    ] {
        sparse(&s, &good, rows, files);
        let segment = s.base();
        let (opened, heap) = peak(|| Table::open_for_test(&segment));
        let Opened::Off(got) = opened else {
            panic!("a hole serves")
        };
        is_table(&got.for_log(), why);
        assert!(heap <= MAX_OPEN_HEAP, "{rows} {files}: {heap}");
        let (read, heap) = peak(|| table::produced(&segment));
        assert!(read.is_err() && heap <= MAX_OPEN_HEAP, "{heap}");
    }
}

/// Fifty thousand rows, which are 4.4 MB of rows and files, are opened and
/// looked up in the same memory, and every row is found.
#[test]
fn a_large_table_is_opened_and_read_in_little_memory() {
    const ROWS: usize = 50_000;
    let tree = tree();
    let s = Segments::new();
    let commits: Vec<String> = (0..ROWS).map(|n| format!("{n:040x}")).collect();
    let view = |n: usize| View::new(REPO, &commits[n], &tree.listing);
    let used = [0, 1, 777, ROWS / 2, ROWS - 1];
    // A file of its own for those that are used. The others share one: it is
    // seen to be there, and is of none of them.
    let shared = prepared(REPO, C1).write_file(&s.base).unwrap();
    let own = used.map(|n| prepared(REPO, &commits[n]).write_file(&s.base).unwrap());
    let rows: Vec<Row> = (0..ROWS)
        .map(|n| {
            let file = used
                .iter()
                .position(|u| *u == n)
                .map_or(&shared, |i| &own[i]);
            let file = TableFile::new(file, Linked::Here);
            Row::new(view(n), vec![file], Produced::default())
        })
        .collect();
    assert!(table::write(&s.base(), &rows).unwrap().is_none());
    let segment = s.base();
    let (opened, heap) = peak(|| Table::open_for_test(&segment));
    let Opened::On(table) = opened else {
        panic!("off")
    };
    println!("peak: {heap} of {MAX_OPEN_HEAP}");
    assert!(heap <= MAX_OPEN_HEAP, "{heap}");
    let def = Label::Places(vec![place("a.go", 5..9)]);
    for n in used {
        assert_eq!(label(&table, &tree, REPO, &commits[n]), def, "{n}");
    }
    for repo in [FORK, "h/acme/none"] {
        for commit in &commits[..500] {
            assert_eq!(label(&table, &tree, repo, commit), Label::None);
        }
    }
    // Every other row is found too, by the file that is not its own.
    let table = on(&s.base());
    let (found, event) = table.commit(view(2));
    assert!(found.is_none() && !table.is_on());
    assert_eq!(
        event.unwrap().for_log().file(),
        Some(&*file_name(&shared.name))
    );
}

/// Rows are read from the file that was opened. Another one that is renamed
/// over it changes nothing; one that is written in place turns the table off,
/// told once and as the table's.
#[test]
fn a_table_that_changes_after_it_was_opened_is_off() {
    let tree = tree();
    let s = Segments::new();
    let good = sample(&s, false, &made_from);
    let path = s.base.join(TABLE_FILE);
    let def = Label::Places(vec![place("a.go", 5..9)]);
    let table = on(&s.base());
    table::write(&s.base(), &[]).unwrap();
    assert_eq!(label(&table, &tree, FORK, C1), def);
    assert_eq!(label(&on(&s.base()), &tree, FORK, C1), Label::None);

    let view = |repo| View::new(repo, C1, &tree.listing);
    let is_off = |table: &Table, what: &str| {
        // Whether or not the one who asks has a row.
        let (found, event) = table.commit(view("h/acme/none"));
        assert!(found.is_none() && !table.is_on(), "{what}");
        is_table(&event.expect(what).for_log(), "changed since");
        for repo in [REPO, FORK] {
            assert!(matches!(table.commit(view(repo)), (None, None)), "{what}");
        }
    };
    let rows_turned = {
        let mut b = good.clone();
        b.copy_within(HEADER..HEADER + 32, HEADER + ROW);
        b[HEADER..HEADER + 32].fill(0xff);
        b
    };
    let old = std::time::SystemTime::UNIX_EPOCH;
    let open_old = || {
        fs::write(&path, &good).unwrap();
        let f = fs::File::options().write(true).open(&path).unwrap();
        f.set_modified(old).unwrap();
        (on(&s.base()), f)
    };
    let (table, _f) = open_old();
    fs::write(&path, &good).unwrap();
    is_off(&table, "written in place");
    let (table, f) = open_old();
    f.set_len(HEADER as u64).unwrap();
    f.set_modified(old).unwrap();
    is_off(&table, "cut");
    // With the length and the time put back: seen by the rows themselves.
    let (table, f) = open_old();
    fs::write(&path, &rows_turned).unwrap();
    f.set_modified(old).unwrap();
    is_off(&table, "rows out of order");
}

#[test]
fn a_table_of_another_scheme_is_off_and_no_error() {
    let s = Segments::new();
    let good = sample(&s, false, &made_from);
    let mut b = good[..good.len() - 32].to_vec();
    put(&mut b, AT_SCHEME, &[3; 32]);
    is_table(&off_as(&s, &summed(&b)).0, "scheme");
    // `Opened` has no error for a caller to pass on.
    let _: fn(&Path, &SnapshotRecord) -> Opened = Table::serving;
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

    let elsewhere = |s: &Segment| is_table(&off(s), "bound to another segment");
    // The base's in the overlay, and the other way round.
    let of_overlay = fs::read(s.overlay.join(TABLE_FILE)).unwrap();
    let of_base = fs::read(s.base.join(TABLE_FILE)).unwrap();
    fs::write(s.overlay.join(TABLE_FILE), &of_base).unwrap();
    fs::write(s.base.join(TABLE_FILE), &of_overlay).unwrap();
    elsewhere(&s.base());
    elsewhere(&s.overlay());
    fs::write(s.overlay.join(TABLE_FILE), &of_overlay).unwrap();
    fs::write(s.base.join(TABLE_FILE), &of_base).unwrap();
    on(&s.overlay());
    // Another overlay; another base under the same one.
    fs::write(s.overlay.join("overlay.json"), b"{ }").unwrap();
    elsewhere(&s.overlay());
    fs::write(s.overlay.join("overlay.json"), b"{}").unwrap();
    on(&s.overlay());
    fs::write(s.base.join("lanternfish.idx"), &index_files()[1]).unwrap();
    elsewhere(&s.overlay());
    elsewhere(&s.base());
    // An overlay with documents binds its own index.
    let with_docs = Segment::overlay(&s.overlay, &s.base, true);
    assert_eq!(off(&with_docs).kind, LogKind::Segment);
    fs::write(s.overlay.join("lanternfish.idx"), &index_files()[0]).unwrap();
    table::write(&with_docs, &rows).unwrap();
    on(&with_docs);
    elsewhere(&s.overlay());
    fs::write(s.overlay.join("lanternfish.idx"), &index_files()[1]).unwrap();
    elsewhere(&with_docs);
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
    let rows = [of(vec![TableFile::new(&here, Linked::Base)])];
    let got = table::write(&s.base(), &rows);
    assert!(matches!(got, Err(WriteError::Rows(_))), "{got:?}");
    assert!(!s.base.join(TABLE_FILE).exists());
    table::write(&s.base(), &[of(some(MAX_ROW_FILES))]).unwrap();
    assert_eq!(off(&s.base()).kind, LogKind::File);
}

/// Write `rows` and [`FORK`]'s good one into a new base. What the operator is
/// told, by line, and whether [`REPO`]'s and [`FORK`]'s commit are served.
fn written_beside_a_good_row(rows: impl Fn(&Written) -> Vec<Row>) -> (Vec<String>, [bool; 2]) {
    let tree = tree();
    let s = Segments::new();
    let own = prepared(REPO, C1).write_file(&s.base).unwrap();
    let fork = prepared(FORK, C1).write_file(&s.base).unwrap();
    let mut rows = rows(&own);
    rows.push(row(&tree, FORK, C1, &[(&fork, Linked::Here)]));
    let event = table::write(&s.base(), &rows).unwrap();
    let table = on(&s.base());
    let served = [REPO, FORK].map(|r| label(&table, &tree, r, C1) != Label::None);
    let lines = event.map(|e| {
        assert_eq!(format!("{e:?}"), "OperatorOnly(..)");
        let e = e.for_log();
        assert_eq!(e.kind, LogKind::LeftOut);
        e.text().lines().map(str::to_owned).collect()
    });
    (lines.unwrap_or_default(), served)
}

/// That there is one line, of [`REPO`]'s commit, and that it says `what`.
#[track_caller]
fn one_line(lines: &[String], what: &str) {
    let [line] = lines else { panic!("{lines:?}") };
    for part in [REPO, C1, what] {
        assert!(line.contains(part), "{line}");
    }
}

#[test]
fn a_file_named_twice_in_a_row_is_written_once() {
    let tree = tree();
    let twice = |n: usize| {
        written_beside_a_good_row(|own| vec![row(&tree, REPO, C1, &vec![(own, Linked::Here); n])])
    };
    assert_eq!(twice(1), (Vec::new(), [true; 2]));
    // Files are counted when each is there once.
    for n in [2, MAX_ROW_FILES + 1] {
        let (lines, served) = twice(n);
        one_line(&lines, &format!("written once: {}", n - 1));
        assert_eq!(served, [true; 2]);
    }
    // Nothing says which of two sizes or places is right.
    let (lines, served) = written_beside_a_good_row(|own| {
        let mut other = own.clone();
        other.bytes += 1;
        let files = [(own, Linked::Here), (&other, Linked::Here)];
        vec![row(&tree, REPO, C1, &files)]
    });
    one_line(&lines, "left out: a prepared file with two");
    assert_eq!(served, [false, true]);
}

#[test]
fn a_row_without_files_is_left_out_alone() {
    let (lines, served) = written_beside_a_good_row(|_| vec![row(&tree(), REPO, C1, &[])]);
    one_line(&lines, "left out: no prepared files");
    assert_eq!(served, [false, true]);
}

/// Neither of the two is chosen, also when they are the same or only one of
/// them could be in a table.
#[test]
fn a_commit_that_is_there_twice_is_left_out_alone() {
    let tree = tree();
    for second in [true, false] {
        let (lines, served) = written_beside_a_good_row(|own| {
            let file = [(own, Linked::Here)];
            let files = if second { &file[..] } else { &[] };
            vec![row(&tree, REPO, C1, &file), row(&tree, REPO, C1, files)]
        });
        one_line(&lines, "left out: there 2 times");
        assert_eq!(served, [false, true]);
    }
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
    let there = |s: &Segments| (s.base.join(TABLE_FILE).exists(), temporary(&s.base).len());
    let s = Segments::new();
    let out = child(&s.base, &[(TEST_COUNT_FAULTS_ENV, "1")]);
    assert!(out.status.success(), "{out:?}");
    let err = String::from_utf8_lossy(&out.stderr);
    let points: Vec<&str> = err.lines().filter(|l| l.contains("FAULT ")).collect();
    assert_eq!(
        points,
        [
            "IOFAULT 0 scip_table_write",
            "FAULT 0 scip_table_tmp_written",
            "IOFAULT 1 scip_table_rename",
            "IOFAULT 2 fsync",
        ]
    );
    assert_eq!(there(&s), (true, 0));
    on(&s.base());

    let s = Segments::new();
    let out = child(&s.base, &[(TEST_CRASH_AT_ENV, "0")]);
    assert_eq!(out.status.signal(), Some(9), "{out:?}");
    assert_eq!(there(&s), (false, 1));
    assert_eq!(off(&s.base()).kind, LogKind::NoTable);
    // What it left is in nobody's way, and is garbage.
    table::write(&s.base(), &[]).unwrap();
    assert_eq!(there(&s), (true, 1));
    on(&s.base());

    // A full disk, while the temporary file is written and after: nothing
    // under either name.
    for at in ["0", "1"] {
        let s = Segments::new();
        let out = child(&s.base, &[(TEST_ENOSPC_AT_ENV, at)]);
        assert!(!out.status.success(), "{out:?}");
        assert_eq!(there(&s), (false, 0), "{at}");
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
    let left =
        ["scip.lfscip", "lfprep"].map(|to| format!(".lanternfish-tmp-{to}-0123456789abcdef"));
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

/// Entries of the index directory that are not ours: directories and links
/// that have our names, and files whose names are nearly ours. What each file
/// or directory holds is looked at after.
struct NotOurs {
    dir: PathBuf,
    names: Vec<String>,
    /// What the links are to.
    target: PathBuf,
}

impl NotOurs {
    fn plant(dir: &Path, aside: &Path) -> NotOurs {
        let hex = "ab".repeat(32);
        let digits = "fedcba9876543210";
        let target = aside.join("target");
        fs::write(&target, b"theirs").unwrap();
        let mut names = Vec::new();
        let mut take = |name: String| {
            names.push(name.clone());
            dir.join(name)
        };
        for name in [
            ".prepared-x".to_string(),
            format!("{}.lfprep", "cd".repeat(32)),
            format!(".lanternfish-tmp-lfprep-{digits}"),
        ] {
            let path = take(name);
            fs::create_dir(&path).unwrap();
            fs::write(path.join("inside"), b"theirs").unwrap();
        }
        for name in [
            format!("{}.lfprep", "ef".repeat(32)),
            format!(".lanternfish-tmp-scip.lfscip-{digits}"),
        ] {
            std::os::unix::fs::symlink(&target, take(name)).unwrap();
        }
        for name in [
            "notes.lfprep".to_string(),
            format!("{}.lfprep", &hex[1..]),
            format!("{}.lfprep", hex.to_uppercase()),
            format!("{hex}.lfprep.bak"),
            "scip.lfscip.tmp".to_string(),
            ".prepared-1-0.tmp".to_string(),
            format!(".lanternfish-tmp-lfprep-{}", &digits[1..]),
            format!(".lanternfish-tmp-other-{digits}"),
        ] {
            fs::write(take(name), b"theirs").unwrap();
        }
        let dir = dir.to_path_buf();
        NotOurs { dir, names, target }
    }

    #[track_caller]
    fn all_there(&self) {
        for name in &self.names {
            let path = self.dir.join(name);
            let about = fs::symlink_metadata(&path);
            let about = about.unwrap_or_else(|e| panic!("{name}: {e}"));
            let file = if about.is_dir() {
                path.join("inside")
            } else {
                path
            };
            assert_eq!(fs::read(file).unwrap(), b"theirs", "{name}");
        }
        assert_eq!(fs::read(&self.target).unwrap(), b"theirs");
    }
}

/// By `index`, `update`, `compact` and `strip`, all of which go on.
#[test]
fn cleanup_takes_only_regular_files_of_the_exact_names() {
    let mut g = Generations::new();
    let dir = g.dir.clone();
    let aside = tempfile::tempdir().unwrap();
    g.engine.index(&g.steps[0], &dir).unwrap();
    let (live, left) = plant(&Segment::base(&dir), &dir);
    let theirs = NotOurs::plant(&dir, aside.path());
    // A first build over what a killed one left.
    fs::remove_file(dir.join(CURRENT_FILE)).unwrap();
    g.engine.index(&g.steps[0], &dir).unwrap();
    theirs.all_there();
    assert_eq!([there(&dir, &live), there(&dir, &left)], [[false; 2]; 2]);

    plant(&Segment::base(&dir), &dir);
    nav::strip(&dir).unwrap();
    theirs.all_there();
    assert_eq!(there(&dir, &live), [true; 2]);
    assert_eq!(there(&dir, &left), [false; 2]);

    plant(&Segment::base(&dir), &dir);
    g.engine.update(&g.steps[1], &dir).unwrap();
    theirs.all_there();
    assert_eq!(there(&dir, &live), [true; 2]);
    assert_eq!(there(&dir, &left), [false; 2]);

    // The base leaves the index directory.
    plant(&Segment::base(&dir), &dir);
    g.engine.compact(&g.steps[1], &dir).unwrap();
    theirs.all_there();
    assert_eq!([there(&dir, &live), there(&dir, &left)], [[false; 2]; 2]);
    for name in live.iter().chain(&left) {
        fs::write(dir.join(name), b"old").unwrap();
    }
    nav::strip(&dir).unwrap();
    theirs.all_there();
    assert_eq!([there(&dir, &live), there(&dir, &left)], [[false; 2]; 2]);

    // Nor is a directory with the table's own name taken.
    fs::create_dir(dir.join(TABLE_FILE)).unwrap();
    g.engine.update(&g.steps[2], &dir).unwrap();
    nav::strip(&dir).unwrap();
    assert!(dir.join(TABLE_FILE).is_dir());
}

/// Once the base has left the index directory, a prepared file there goes
/// unless a table of a live segment names it.
#[test]
fn a_prepared_file_that_a_live_table_names_is_not_collected() {
    let mut g = Generations::new();
    let dir = g.dir.clone();
    g.engine.index(&g.steps[0], &dir).unwrap();
    g.engine.compact(&g.steps[0], &dir).unwrap();
    let (base, _) = g.segments();
    let segment = Segment::base(&base);
    let named = prepared(REPO, C1).write_file(&base).unwrap();
    let rows = [row(&tree(), REPO, C1, &[(&named, Linked::Here)])];
    table::write(&segment, &rows).unwrap();
    let names = [&named, &prepared(FORK, C1).write_file(&dir).unwrap()].map(|w| file_name(&w.name));
    let put = || {
        prepared(REPO, C1).write_file(&dir).unwrap();
        prepared(FORK, C1).write_file(&dir).unwrap();
        fs::write(dir.join(TABLE_FILE), b"old").unwrap();
        assert_eq!(there(&dir, &names), [true; 2]);
    };
    let table = fs::read(base.join(TABLE_FILE)).unwrap();

    put();
    g.engine.update(&g.steps[1], &dir).unwrap();
    assert_eq!(there(&dir, &names), [true, false], "update");
    assert!(!dir.join(TABLE_FILE).exists());
    put();
    nav::strip(&dir).unwrap();
    assert_eq!(there(&dir, &names), [true, false], "strip");
    assert!(!dir.join(TABLE_FILE).exists());

    // A live table that cannot be read may name any of them.
    put();
    fs::write(base.join(TABLE_FILE), b"bad").unwrap();
    nav::strip(&dir).unwrap();
    assert_eq!(there(&dir, &names), [true; 2]);
    assert!(!dir.join(TABLE_FILE).exists());
    fs::write(base.join(TABLE_FILE), &table).unwrap();

    // With the live table gone nothing names either.
    fs::remove_file(base.join(TABLE_FILE)).unwrap();
    g.engine.update(&g.steps[2], &dir).unwrap();
    assert_eq!(there(&dir, &names), [false; 2]);
}

#[test]
fn the_help_of_strip_names_all_that_it_removes() {
    let out = Command::new(env!("CARGO_BIN_EXE_lanternfish"))
        .args(["nav", "strip", "--help"])
        .output()
        .unwrap();
    assert!(out.status.success(), "{out:?}");
    let help = String::from_utf8_lossy(&out.stdout);
    let removed = [
        "nav.lfnav",
        "nav.lfnav.tmp",
        TABLE_FILE,
        ".lfprep",
        ".lanternfish-tmp-",
    ];
    for name in removed {
        assert!(help.contains(name), "{name}: {help}");
    }
}
