//! The prepared file: what is kept of one commit's indexes, on disk. The SCIP
//! bytes are encoded by hand, and so are the hostile files.

use std::collections::BTreeSet;
use std::fs;
use std::ops::Range;
use std::os::unix::process::ExitStatusExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use lanternfish_index::scip::prepared::{
    MAX_RECORD_BYTES, OpenError, PreparedFile, RecordError, StoredForTest, Written, file_name,
    lookup_in_for_test as lookup_in,
};
use lanternfish_index::scip::{
    Label, Limits, MAX_PLACES, Outcome, Place, Prepared, Preparer, View, lookup,
};
use lanternfish_index::update::{TEST_COUNT_FAULTS_ENV, TEST_CRASH_AT_ENV, TEST_ENOSPC_AT_ENV};

#[path = "common/heap.rs"]
mod heap;
use heap::peak;
#[path = "common/scip_index.rs"]
mod scip_index;
use scip_index::{
    C1, C2, DEF, FORK, REPO, SYM, Tree, UTF8, doc, file_indexes, index, index_by, occ, place, store,
};

// ----------------------------------------------------------------- helpers

fn prepared_of(o: Outcome) -> Prepared {
    match o {
        Outcome::Prepared(p) => p,
        other => panic!("{other:?}"),
    }
}

/// What a store with only these indexes gives for [`REPO`] at [`C1`].
fn prepared(tree: &Tree, indexes: &[(&str, &str, &[u8])]) -> Prepared {
    let (_d, s) = store();
    file_indexes(&s, REPO, C1, indexes);
    prepared_of(tree.prepare(&s, REPO, C1))
}

/// A prepared file in a directory of its own.
struct OnDisk {
    dir: tempfile::TempDir,
    written: Written,
}

impl OnDisk {
    fn new(p: &Prepared) -> OnDisk {
        let dir = tempfile::tempdir().unwrap();
        let written = p.write_file(dir.path()).unwrap();
        OnDisk { dir, written }
    }

    fn path(&self) -> PathBuf {
        self.dir.path().join(file_name(&self.written.name))
    }

    fn bytes(&self) -> Vec<u8> {
        fs::read(self.path()).unwrap()
    }

    fn open(&self) -> PreparedFile {
        PreparedFile::open_for_test(&self.path(), &self.written.name).unwrap()
    }
}

/// `Open` defined in `a.go` and used in `use.go`; `b.go` has its own.
fn small() -> (Tree, Prepared) {
    let tree = Tree::new(&[
        ("a.go", b"func Open() {}\n"),
        ("b.go", b"func Shut() {}\n"),
        ("use.go", b"x.Open()\n"),
    ]);
    let bytes = index(&[
        doc("a.go", UTF8, &[occ(&[0, 5, 9], SYM, DEF)]),
        doc("b.go", UTF8, &[occ(&[0, 5, 9], "s . . . Shut().", DEF)]),
        doc("use.go", UTF8, &[occ(&[0, 2, 6], SYM, 0)]),
    ]);
    let p = prepared(&tree, &[("x.scip", "", &bytes)]);
    (tree, p)
}

/// Each path of [`small`] and the range of its one label.
const SMALL: [(&str, Range<usize>); 3] = [("a.go", 5..9), ("b.go", 5..9), ("use.go", 2..6)];

// The layout, written down a second time: the header's fields, one directory
// entry, and the name as the module's comment gives them.
const HEADER: usize = 128;
const ENTRY: usize = 92;
const AT_FORMAT: usize = 8;
const AT_COUNT: usize = 12;
const AT_SCHEME: usize = 16;
const AT_ENTRIES: usize = 80;
const AT_PATHS: usize = 88;
const AT_LEN: usize = 96;
const AT_PLACES: usize = 104;
const AT_LISTS: usize = 112;
const AT_LIST_COUNT: usize = 120;
const AT_DROPPED: usize = 124;
const DROPPED: usize = 32;
const LIST: usize = 40;
const PLACE: usize = 12;
const IN_FIRST: usize = 0;
const IN_COUNT: usize = 4;
const IN_LIST_HASH: usize = 8;
const IN_PATH_AT: usize = 0;
const IN_PATH_LEN: usize = 8;
const IN_RECORD_AT: usize = 12;
const IN_RECORD_LEN: usize = 20;
const IN_HASH: usize = 60;

fn u32_at(b: &[u8], at: usize) -> usize {
    u32::from_le_bytes(b[at..at + 4].try_into().unwrap()) as usize
}

fn u64_at(b: &[u8], at: usize) -> usize {
    u64::from_le_bytes(b[at..at + 8].try_into().unwrap()) as usize
}

fn put(b: &mut [u8], at: usize, bytes: &[u8]) {
    b[at..at + bytes.len()].copy_from_slice(bytes);
}

/// Where entry `n` begins.
fn entry(b: &[u8], n: usize) -> usize {
    u64_at(b, AT_ENTRIES) + n * ENTRY
}

/// The name of `b`, by whatever its header says that can be followed.
fn name_of(b: &[u8]) -> [u8; 32] {
    let within = |at: usize| u64_at(b, at).clamp(HEADER, b.len());
    let (lists, entries, paths) = (within(AT_LISTS), within(AT_ENTRIES), within(AT_PATHS));
    let mut h = blake3::Hasher::new_derive_key("lanternfish scip prepared file v1");
    h.update(&b[..HEADER]);
    h.update(blake3::hash(&b[lists.min(entries)..entries]).as_bytes());
    h.update(blake3::hash(&b[entries.min(paths)..paths]).as_bytes());
    let dropped = u32_at(b, AT_DROPPED).saturating_mul(DROPPED);
    let dropped = b.len().saturating_sub(dropped).max(paths);
    h.update(blake3::hash(&b[paths..dropped]).as_bytes());
    h.update(blake3::hash(&b[dropped..]).as_bytes());
    *h.finalize().as_bytes()
}

/// Give entry `n` the hash of the record it names.
fn rehash_record(b: &mut [u8], n: usize) {
    let e = entry(b, n);
    let (at, len) = (u64_at(b, e + IN_RECORD_AT), u32_at(b, e + IN_RECORD_LEN));
    let mut h = blake3::Hasher::new_derive_key("lanternfish scip prepared record v1");
    h.update(&b[at..at + len]);
    let hash = *h.finalize().as_bytes();
    put(b, e + IN_HASH, &hash);
}

/// Give list `n` the hash of the places it names.
fn rehash_list(b: &mut [u8], n: usize) {
    let l = u64_at(b, AT_LISTS) + n * LIST;
    let at = u64_at(b, AT_PLACES) + u32_at(b, l + IN_FIRST) * PLACE;
    let len = u32_at(b, l + IN_COUNT) * PLACE;
    let mut h = blake3::Hasher::new_derive_key("lanternfish scip prepared list v1");
    h.update(&b[at..at + len]);
    let hash = *h.finalize().as_bytes();
    put(b, l + IN_LIST_HASH, &hash);
}

/// Open `b` as a file of the name `name`.
fn open_as(b: &[u8], name: &[u8; 32]) -> Result<PreparedFile, OpenError> {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join(file_name(name));
    fs::write(&path, b).unwrap();
    PreparedFile::open_for_test(&path, name)
}

/// Whether `b`, under the name of what it is, is refused as no prepared file.
fn refused(b: &[u8]) -> bool {
    match open_as(b, &name_of(b)) {
        Ok(_) => false,
        Err(OpenError::Invalid(_)) => true,
        Err(e) => panic!("{e:?}"),
    }
}

// ------------------------------------------------------------------- tests

#[test]
fn stored_bytes_do_not_depend_on_dropped_symbol_names() {
    let tree = Tree::new(&[
        ("a.go", b"func Open(name) { Close(name) }\n"),
        ("use.go", b"x.Open()\n"),
    ]);
    let with = |tool: &str, file: &str, names: [&str; 4], gone: &str, turn: bool| {
        let [undefined, cut, kept, second] = names;
        let mut docs = vec![
            doc(
                "a.go",
                UTF8,
                &[
                    // Used, never defined.
                    occ(&[0, 18, 23], undefined, 0),
                    // Defined at half a word, so not at a name.
                    occ(&[0, 6, 9], cut, DEF),
                    occ(&[0, 5, 9], kept, DEF),
                    occ(&[0, 10, 14], second, DEF),
                    occ(&[0, 24, 28], second, 0),
                ],
            ),
            doc("use.go", UTF8, &[occ(&[0, 2, 6], kept, 0)]),
            // The commit has no such file.
            doc(gone, UTF8, &[occ(&[0, 0, 4], undefined, DEF)]),
        ];
        if turn {
            docs.reverse();
        }
        let p = prepared(&tree, &[(file, "", &index_by(tool, &docs))]);
        let disk = OnDisk::new(&p);
        (disk.written.name, disk.bytes())
    };
    let names = ["s . . . Close().", "s . . . pen.", SYM, "s . . . f().(n)"];
    let one = with("scip-go", "go.scip", names, "withheld.go", false);
    let others = [
        "a . . . Zed#",
        "z . . . `long name`.",
        "z z z z Q#",
        "b . . . b.",
    ];
    for (tool, file, names, gone, turn) in [
        ("secret-tool", "go.scip", names, "withheld.go", false),
        ("scip-go", "secret.scip", names, "withheld.go", false),
        ("scip-go", "go.scip", others, "withheld.go", false),
        ("scip-go", "go.scip", names, "secret/project.go", false),
        ("scip-go", "go.scip", names, "withheld.go", true),
        ("secret-tool", "z.scip", others, "secret/project.go", true),
    ] {
        assert_eq!(
            with(tool, file, names, gone, turn),
            one,
            "{tool} {file} {gone}"
        );
    }
    // Not because nothing is there.
    let text = String::from_utf8_lossy(&one.1).into_owned();
    assert!(text.contains("use.go"));
    for hidden in ["scip", "Open", "Close", "withheld", "example.com", REPO, C1] {
        assert!(!text.contains(hidden), "{hidden}");
    }
}

/// A document outside the listing, there or not, and a kept symbol that is
/// defined in it too, however often.
#[test]
fn stored_bytes_do_not_depend_on_a_file_outside_the_listing() {
    let (tree, _) = small();
    let with = |outside: &[Vec<u8>]| {
        let mut docs = vec![
            doc("a.go", UTF8, &[occ(&[0, 5, 9], SYM, DEF)]),
            doc("b.go", UTF8, &[occ(&[0, 5, 9], "s . . . Shut().", DEF)]),
            doc("use.go", UTF8, &[occ(&[0, 2, 6], SYM, 0)]),
        ];
        docs.extend_from_slice(outside);
        let p = prepared(&tree, &[("x.scip", "", &index(&docs))]);
        assert!(outside.is_empty() || p.dropped().any(|(_, d)| !d.is_empty()));
        let disk = OnDisk::new(&p);
        let view = View::new(REPO, C1, &tree.listing);
        let found = lookup_in(&disk.open(), view, "use.go", 2..6).unwrap();
        assert_eq!(found, Label::Places(vec![place("a.go", 5..9)]));
        (disk.written.name, disk.bytes())
    };
    let one = with(&[]);
    let own = occ(&[0, 0, 4], "s . . . Own().", DEF);
    let second = occ(&[0, 5, 9], SYM, DEF);
    let many: Vec<_> = (0..=MAX_PLACES as u64)
        .map(|i| occ(&[i, 0, 4], SYM, DEF))
        .collect();
    assert_eq!(u32_at(&one.1, AT_DROPPED), 0);
    // Before, between and after the listed paths.
    for path in ["Z.go", "aa.go", "withheld.go"] {
        for (what, parts) in [
            ("nothing", &[][..]),
            ("a symbol of its own", std::slice::from_ref(&own)),
            ("a second definition", std::slice::from_ref(&second)),
            ("a thousand and one more", &many),
        ] {
            assert_eq!(with(&[doc(path, UTF8, parts)]), one, "{path}: {what}");
        }
    }
}

/// A document of `path` with one more row than a record can have, all of the
/// symbol that it defines first.
fn over_the_cap(path: &str) -> (String, Vec<u8>) {
    const ROWS: usize = MAX_RECORD_BYTES / 13;
    let occs: Vec<_> = (0..ROWS as u64)
        .map(|i| occ(&[0, i * 2, i * 2 + 1], "s . . . big.", u64::from(i == 0)))
        .collect();
    ("x ".repeat(ROWS), doc(path, UTF8, &occs))
}

/// The list of dropped paths is of listed files alone: one outside the listing
/// whose record would be over the cap moves nothing, whether or not a listed
/// one is there.
#[test]
fn dropped_paths_do_not_depend_on_a_file_outside_the_listing() {
    let (content, big) = over_the_cap("big.go");
    let (_, outside) = over_the_cap("withheld.go");
    let own = doc("a.go", UTF8, &[occ(&[0, 5, 9], SYM, DEF)]);
    let mut limits = Limits::default();
    limits.reader.doc_occurrences = MAX_RECORD_BYTES;
    let bytes = |tree: &Tree, docs: &[&[u8]]| {
        let docs: Vec<_> = docs.iter().map(|d| d.to_vec()).collect();
        let (_d, s) = store();
        file_indexes(&s, REPO, C1, &[("x.scip", "", &index(&docs))]);
        let mut preparer = Preparer::with_limits(limits);
        let p = prepared_of(tree.prepare_with(&mut preparer, &s, REPO, C1).0);
        let disk = OnDisk::new(&p);
        (disk.written.not_stored, disk.bytes())
    };
    let small = ("a.go", &b"func Open() {}\n"[..]);
    let without = Tree::new(&[small]);
    let one = bytes(&without, &[&own]);
    assert_eq!((one.0, u32_at(&one.1, AT_DROPPED)), (0, 0));
    assert_eq!(bytes(&without, &[&own, &outside]), one);

    let with = Tree::new(&[small, ("big.go", content.as_bytes())]);
    let one = bytes(&with, &[&own, &big]);
    assert_eq!((one.0, u32_at(&one.1, AT_DROPPED)), (1, 1));
    assert_eq!(bytes(&with, &[&own, &big, &outside]), one);

    // The list is exactly the entries without a record: no other hash, none
    // left out and none more.
    let good = one.1;
    assert!(!refused(&good));
    let at = good.len() - DROPPED;
    let mut other = good.clone();
    other[at] ^= 1;
    assert!(refused(&other));
    let mut fewer = good[..at].to_vec();
    put(&mut fewer, AT_LEN, &(at as u64).to_le_bytes());
    put(&mut fewer, AT_DROPPED, &0u32.to_le_bytes());
    assert!(refused(&fewer));
    let mut more = [&good[..], &[0xff; DROPPED]].concat();
    let len = more.len() as u64;
    put(&mut more, AT_LEN, &len.to_le_bytes());
    put(&mut more, AT_DROPPED, &2u32.to_le_bytes());
    assert!(refused(&more));
}

#[test]
fn the_order_and_names_of_a_commits_indexes_do_not_move_the_file() {
    let (tree, _) = small();
    let of = |path: &str, at: &[u64], sym: &str, role: u64| doc(path, UTF8, &[occ(at, sym, role)]);
    let a = index(&[
        of("a.go", &[0, 5, 9], SYM, DEF),
        of("use.go", &[0, 2, 6], SYM, 0),
    ]);
    let b = index(&[of("b.go", &[0, 5, 9], "s . . . Shut().", DEF)]);
    let bytes = |indexes: &[(&str, &str, &[u8])]| OnDisk::new(&prepared(&tree, indexes)).bytes();
    let one = bytes(&[("a.scip", "", &a), ("b.scip", "", &b)]);
    assert_eq!(bytes(&[("z.scip", "", &a), ("b.scip", "", &b)]), one);
    // Nor does one that says again what is said, or that is refused.
    let more: &[(&str, &str, &[u8])] = &[
        ("a.scip", "", &a),
        ("b.scip", "", &b),
        ("c.scip", "", &a),
        ("d.scip", "", b"none"),
    ];
    assert_eq!(bytes(more), one);
    assert_ne!(bytes(&[("a.scip", "", &a)]), one);
}

#[test]
fn a_prepared_file_answers_as_memory_does() {
    let (_d, s) = store();
    let tree = Tree::new(&[
        ("lib/a.go", b"package lib\nfunc Open() {}\n"),
        ("main.go", b"package main\nfunc main() { lib.Open() }\n"),
    ]);
    let bytes = index(&[
        doc("lib/a.go", UTF8, &[occ(&[1, 5, 9], SYM, DEF)]),
        doc("main.go", UTF8, &[occ(&[1, 18, 22], SYM, 0)]),
    ]);
    file_indexes(&s, REPO, C1, &[("go.scip", "", &bytes)]);
    let own = prepared_of(tree.prepare(&s, REPO, C1));
    let file = OnDisk::new(&own).open();
    let def = Label::Places(vec![place("lib/a.go", 17..21)]);
    // The repository; its fork with the same commit id; a new commit with the
    // same tree.
    for (repo, commit, known) in [(REPO, C1, true), (FORK, C1, false), (REPO, C2, false)] {
        let view = View::new(repo, commit, &tree.listing);
        for (path, range, labelled) in [
            ("main.go", 31..35, true),
            ("lib/a.go", 17..21, true),
            ("main.go", 31..34, false),
            ("main.go", 30..35, false),
            ("gone.go", 31..35, false),
        ] {
            let on_disk = lookup_in(&file, view, path, range.clone()).unwrap();
            let want = if known && labelled {
                def.clone()
            } else {
                Label::None
            };
            assert_eq!(on_disk, want, "{repo} {commit} {path} {range:?}");
            assert_eq!(on_disk, lookup(&own, view, path, range));
        }
    }
    // Another listing of the same commit.
    let other = Tree::new(&[("main.go", b"package main\nfunc main() { lib.Open() }\n")]);
    let view = View::new(REPO, C1, &other.listing);
    assert_eq!(
        lookup_in(&file, view, "main.go", 31..35).unwrap(),
        Label::None
    );
}

/// Every range of every file, over indexes that agree, disagree, are silent
/// and have too many places.
#[test]
fn a_prepared_file_and_memory_agree_on_every_range() {
    let many = "x ".repeat(MAX_PLACES + 1);
    let tree = Tree::new(&[
        ("a.go", b"func Open() {}\n"),
        ("b.go", b"func Open() {}\n"),
        ("many.go", many.as_bytes()),
        ("use.go", b"x.Open() x\n"),
    ]);
    let def = |path: &str, s: &str| doc(path, UTF8, &[occ(&[0, 5, 9], s, DEF)]);
    let using = |s: &str| doc("use.go", UTF8, &[occ(&[0, 2, 6], s, 0)]);
    let other = "s . . . Open().";
    let in_a = index(&[def("a.go", SYM), using(SYM)]);
    let in_a_again = index(&[using(other), def("a.go", other)]);
    let in_b = index(&[def("b.go", SYM), using(SYM)]);
    let silent = index(&[def("b.go", SYM), doc("use.go", UTF8, &[])]);
    let both = index(&[def("a.go", SYM), def("b.go", SYM), using(SYM)]);
    let two = index(&[
        def("a.go", SYM),
        def("b.go", other),
        doc(
            "use.go",
            UTF8,
            &[occ(&[0, 2, 6], SYM, 0), occ(&[0, 2, 6], other, 0)],
        ),
    ]);
    let places = |n: usize| {
        let mut at: Vec<_> = (0..n as u64)
            .map(|i| occ(&[0, i * 2, i * 2 + 1], SYM, DEF))
            .collect();
        at.push(occ(&[0, 0, 1], other, DEF));
        index(&[
            doc("many.go", UTF8, &at),
            doc("use.go", UTF8, &[occ(&[0, 9, 10], SYM, 0)]),
        ])
    };
    let (most, over) = (places(MAX_PLACES), places(MAX_PLACES + 1));
    let sets: [&[&[u8]]; 9] = [
        &[&in_a],
        &[&in_a, &in_a_again],
        &[&in_a, &in_b],
        &[&in_a, &silent],
        &[&both],
        &[&both, &in_a],
        &[&two],
        &[&most, &in_a],
        &[&over, &most],
    ];
    let mut seen = [0usize; 3];
    for set in sets {
        let names: Vec<String> = (0..set.len()).map(|i| format!("{i}.scip")).collect();
        let indexes: Vec<(&str, &str, &[u8])> = names
            .iter()
            .zip(set)
            .map(|(n, b)| (n.as_str(), "", *b))
            .collect();
        let p = prepared(&tree, &indexes);
        let file = OnDisk::new(&p).open();
        let view = View::new(REPO, C1, &tree.listing);
        for (path, end) in [("a.go", 15), ("b.go", 15), ("many.go", 8), ("use.go", 11)] {
            for start in 0..end {
                for stop in start..=end {
                    let label = lookup(&p, view, path, start..stop);
                    seen[match &label {
                        Label::None => 0,
                        Label::Places(_) => 1,
                        Label::TooMany => 2,
                    }] += 1;
                    let on_disk = lookup_in(&file, view, path, start..stop).unwrap();
                    assert_eq!(on_disk, label, "{path} {start}..{stop}");
                }
            }
        }
    }
    assert!(seen.iter().all(|n| *n > 0), "{seen:?}");
}

#[test]
fn an_occurrence_is_kept_only_for_a_definition_in_its_own_index() {
    let (tree, _) = small();
    let def = index(&[doc("a.go", UTF8, &[occ(&[0, 5, 9], SYM, DEF)])]);
    let using = index(&[doc("use.go", UTF8, &[occ(&[0, 2, 6], SYM, 0)])]);
    let p = prepared(&tree, &[("a.scip", "", &def), ("b.scip", "", &using)]);
    let file = OnDisk::new(&p).open();
    let view = View::new(REPO, C1, &tree.listing);
    let at = |path: &str, range| lookup_in(&file, view, path, range).unwrap();
    assert_eq!(at("use.go", 2..6), Label::None);
    assert_eq!(at("a.go", 5..9), Label::Places(vec![place("a.go", 5..9)]));
    // The file was bound all the same, and nothing is kept of it.
    let ranges = |path: &str| match file.stored_for_test(path).unwrap() {
        StoredForTest::Record { ranges, .. } => ranges,
        other => panic!("{path}: {other:?}"),
    };
    assert_eq!(ranges("use.go"), []);
    assert_eq!(ranges("a.go"), [(5..9, true)]);
}

#[test]
fn a_record_has_the_blob_key_and_checksum_that_were_bound() {
    let (tree, p) = small();
    let file = OnDisk::new(&p).open();
    let view = View::new(REPO, C1, &tree.listing);
    for (path, _) in SMALL {
        let StoredForTest::Record {
            content_id, digest, ..
        } = file.stored_for_test(path).unwrap()
        else {
            panic!("{path}")
        };
        assert_eq!(Some(&content_id), tree.listing.content_id(path));
        assert_eq!(Some(&digest), p.content_digest(view, path));
    }
    for none in ["", "a", "a.go2", "c.go", "zzz"] {
        let stored = file.stored_for_test(none).unwrap();
        assert_eq!(stored, StoredForTest::None, "{none}");
    }
    assert_eq!(format!("{file:?}"), "PreparedFile { records: 3, .. }");
}

/// Definitions of `path`, each of its own symbol, and further uses of them:
/// as many as fill a record of a path of 15 bytes to the last byte.
fn at_the_cap(path: &str) -> (Tree, Prepared) {
    const SYMBOLS: usize = 100_000;
    const ROWS: usize = 322_632;
    const { assert!(73 + 15 + ROWS * 13 == MAX_RECORD_BYTES) };
    let content = "x ".repeat(ROWS);
    let occs: Vec<_> = (0..ROWS)
        .map(|i| {
            let at = i as u64 * 2;
            let symbol = format!("s . . . x{}.", i % SYMBOLS);
            occ(&[0, at, at + 1], &symbol, u64::from(i < SYMBOLS))
        })
        .collect();
    let small: Vec<String> = (0..2000).map(|i| format!("d/{i:04}.go")).collect();
    let mut files: Vec<(&str, &[u8])> = small.iter().map(|n| (n.as_str(), &b"x\n"[..])).collect();
    files.push((path, content.as_bytes()));
    files.push(("wide.go", b"x\n"));
    let mut docs: Vec<_> = small
        .iter()
        .map(|n| doc(n, UTF8, &[occ(&[0, 0, 1], "s . . . x7.", 0)]))
        .collect();
    docs.push(doc(path, UTF8, &occs));
    // One range that every symbol is at.
    let wide: Vec<_> = (0..SYMBOLS)
        .map(|i| occ(&[0, 0, 1], &format!("s . . . x{i}."), 0))
        .collect();
    docs.push(doc("wide.go", UTF8, &wide));
    let tree = Tree::new(&files);
    // One index labels no more than 200,000 ranges of a file, which several
    // together pass: here one does, by a higher limit.
    let mut limits = Limits::default();
    limits.reader.doc_occurrences = ROWS;
    let (_d, s) = store();
    file_indexes(&s, REPO, C1, &[("x.scip", "", &index(&docs))]);
    let mut preparer = Preparer::with_limits(limits);
    let p = prepared_of(tree.prepare_with(&mut preparer, &s, REPO, C1).0);
    (tree, p)
}

#[test]
fn a_record_at_every_cap_is_looked_up_in_bounded_memory() {
    /// Over the one record: a few paths and keys, and the answer's one place.
    const BESIDES: usize = 32 << 10;
    /// Opening reads the directory through buffers.
    const OPEN: usize = 256 << 10;
    let (tree, p) = at_the_cap("caps/fifteen.go");
    let disk = OnDisk::new(&p);
    assert_eq!(disk.written.not_stored, 0);
    assert!(disk.written.bytes as usize > MAX_RECORD_BYTES + 2000 * 100);
    let (file, opening) = peak(|| disk.open());
    let StoredForTest::Record { bytes, .. } = file.stored_for_test("caps/fifteen.go").unwrap()
    else {
        panic!("not stored")
    };
    assert_eq!(bytes, MAX_RECORD_BYTES);
    let view = View::new(REPO, C1, &tree.listing);
    // The last use, of the symbol 22,631; and a file that uses the symbol 7.
    let (last, big) = peak(|| lookup_in(&file, view, "caps/fifteen.go", 645_262..645_263).unwrap());
    let (used, little) = peak(|| lookup_in(&file, view, "d/1999.go", 0..1).unwrap());
    let (wide, most) = peak(|| lookup_in(&file, view, "wide.go", 0..1).unwrap());
    assert_eq!(wide, Label::None);
    assert!(most <= MAX_RECORD_BYTES + BESIDES, "{most}");
    assert_eq!(
        last,
        Label::Places(vec![place("caps/fifteen.go", 45_262..45_263)])
    );
    assert_eq!(used, Label::Places(vec![place("caps/fifteen.go", 14..15)]));
    println!("peaks: open {opening}, a record at the cap {big}, a small one {little}");
    assert!(opening <= OPEN, "{opening}");
    assert!(
        (MAX_RECORD_BYTES..=MAX_RECORD_BYTES + BESIDES).contains(&big),
        "{big}"
    );
    assert!(little <= BESIDES, "{little}");
}

/// The most places that are given, each in a file of its own.
#[test]
fn a_lookup_of_a_thousand_places_is_made_in_bounded_memory() {
    /// The record, a few paths and keys.
    const BESIDES: usize = 32 << 10;
    let names: Vec<String> = (0..MAX_PLACES).map(|i| format!("d/{i:04}.go")).collect();
    let mut files: Vec<(&str, &[u8])> = names.iter().map(|n| (n.as_str(), &b"x\n"[..])).collect();
    files.push(("use.go", b"x\n"));
    let docs: Vec<_> = files
        .iter()
        .map(|(n, _)| {
            let role = if *n == "use.go" { 0 } else { DEF };
            doc(n, UTF8, &[occ(&[0, 0, 1], SYM, role)])
        })
        .collect();
    let tree = Tree::new(&files);
    let p = prepared(&tree, &[("x.scip", "", &index(&docs))]);
    let file = OnDisk::new(&p).open();
    let view = View::new(REPO, C1, &tree.listing);
    let (found, most) = peak(|| lookup_in(&file, view, "use.go", 0..1).unwrap());
    let Label::Places(places) = found else {
        panic!("{found:?}")
    };
    assert!(places.iter().map(|p| &p.path).eq(&names));
    // The list as it is stored and as it is read; the answer, whose vector is
    // there twice when it grows from 512 to 1,024; and its paths.
    let paths: usize = names.iter().map(String::len).sum();
    let bound = 2 * MAX_PLACES * PLACE + (512 + 1024) * size_of::<Place>() + paths + BESIDES;
    println!("peak: {most} of {bound}");
    assert!(most <= bound, "{most} > {bound}");
}

#[test]
fn a_record_over_the_cap_is_not_stored_and_is_counted() {
    // One byte longer.
    let (tree, p) = at_the_cap("caps/fifteen1.go");
    let disk = OnDisk::new(&p);
    assert_eq!(disk.written.not_stored, 1);
    // All of its lists are used by `wide.go` too: only the record is gone.
    let stored = OnDisk::new(&at_the_cap("caps/fifteen.go").1).written.bytes;
    let hash = DROPPED as u64;
    assert_eq!(
        disk.written.bytes,
        stored + 1 + hash - MAX_RECORD_BYTES as u64
    );
    let file = disk.open();
    let stored = file.stored_for_test("caps/fifteen1.go").unwrap();
    assert_eq!(stored, StoredForTest::TooLarge);
    let view = View::new(REPO, C1, &tree.listing);
    let at = |path: &str, range| lookup_in(&file, view, path, range).unwrap();
    assert_eq!(at("caps/fifteen1.go", 0..1), Label::None);
    // Its definitions are still the places of other files' labels.
    assert_eq!(
        at("d/0000.go", 0..1),
        Label::Places(vec![place("caps/fifteen1.go", 14..15)])
    );
}

// ----------------------------------------------------------- hostile files

#[test]
fn a_file_cut_at_any_byte_is_refused() {
    let disk = OnDisk::new(&small().1);
    let good = disk.bytes();
    open_as(&good, &disk.written.name).unwrap();
    assert_eq!(name_of(&good), disk.written.name);
    for cut in 0..good.len() {
        let b = &good[..cut];
        let as_was = open_as(b, &disk.written.name);
        assert!(
            matches!(as_was, Err(OpenError::Invalid(_))),
            "{cut}: {as_was:?}"
        );
        if cut >= HEADER {
            assert!(refused(b), "{cut}");
            // One that says how long it now is.
            let mut b = b.to_vec();
            put(&mut b, AT_LEN, &(cut as u64).to_le_bytes());
            assert!(refused(&b), "{cut}");
        }
    }
    assert!(refused(&[&good[..], b"\0"].concat()));
}

#[test]
fn a_header_that_is_not_this_formats_is_refused() {
    let good = OnDisk::new(&small().1).bytes();
    for (what, at) in [("magic", 0), ("version", AT_FORMAT), ("scheme", AT_SCHEME)] {
        let mut b = good.clone();
        b[at] ^= 1;
        assert!(refused(&b), "{what}");
    }
    // Sizes and places that are past the end, or that overflow.
    for at in [AT_ENTRIES, AT_PATHS, AT_LEN, AT_PLACES, AT_LISTS] {
        for v in [0, 1, good.len() as u64 + 1, u64::MAX - 8, u64::MAX] {
            let mut b = good.clone();
            put(&mut b, at, &v.to_le_bytes());
            assert!(refused(&b), "{at}: {v}");
        }
    }
    // There are three entries, two lists and no dropped path.
    for (at, others) in [
        (AT_COUNT, [0, 2, 4, u32::MAX]),
        (AT_LIST_COUNT, [0, 1, 3, u32::MAX]),
        (AT_DROPPED, [1, 2, 1025, u32::MAX]),
    ] {
        for n in others {
            let mut b = good.clone();
            put(&mut b, at, &n.to_le_bytes());
            assert!(refused(&b), "{at}: {n}");
        }
    }
}

#[test]
fn a_directory_that_breaks_a_rule_is_refused() {
    let good = OnDisk::new(&small().1).bytes();
    assert!(!refused(&good));
    let with = |change: &dyn Fn(&mut Vec<u8>)| {
        let mut b = good.clone();
        change(&mut b);
        refused(&b)
    };
    // An offset or length past the end, over the cap, or that overflows; one
    // that leaves a gap, and one that lies over its neighbour.
    for n in 0..3 {
        let e = entry(&good, n);
        for field in [IN_PATH_AT, IN_RECORD_AT] {
            let was = u64_at(&good, e + field) as u64;
            for v in [
                was + 1,
                was.wrapping_sub(1),
                good.len() as u64,
                1 << 40,
                u64::MAX,
            ] {
                let put_it = |b: &mut Vec<u8>| put(b, e + field, &v.to_le_bytes());
                assert!(with(&put_it), "{n} {field} {v}");
            }
        }
        for field in [IN_PATH_LEN, IN_RECORD_LEN] {
            let was = u32_at(&good, e + field) as u32;
            for v in [0, was - 1, was + 1, MAX_RECORD_BYTES as u32 + 1, u32::MAX] {
                let put_it = |b: &mut Vec<u8>| put(b, e + field, &v.to_le_bytes());
                assert!(with(&put_it), "{n} {field} {v}");
            }
        }
    }
    // Paths out of order, twice, and not UTF-8: `a.go`, `b.go`, `use.go`.
    let paths = u64_at(&good, AT_PATHS);
    for (first, second) in [("b.go", "a.go"), ("a.go", "a.go"), ("a.go", "zz.g")] {
        let put_it = |b: &mut Vec<u8>| put(b, paths, [first, second].concat().as_bytes());
        assert!(with(&put_it), "{first} {second}");
    }
    assert!(with(&|b| b[paths] = 0xff));
}

/// Any one byte of the directory changed, under the name of what it then is.
#[test]
fn a_changed_directory_never_panics() {
    let (tree, p) = small();
    let good = OnDisk::new(&p).bytes();
    let view = View::new(REPO, C1, &tree.listing);
    let from = u64_at(&good, AT_LISTS);
    for at in (0..HEADER).chain(from..good.len()) {
        for flip in [1, 0x80, 0xff] {
            let mut b = good.clone();
            b[at] ^= flip;
            if let Ok(file) = open_as(&b, &name_of(&b)) {
                for (path, range) in SMALL {
                    let _ = lookup_in(&file, view, path, range);
                }
            }
        }
    }
}

#[test]
fn a_renamed_file_is_refused() {
    let (_, p) = small();
    let disk = OnDisk::new(&p);
    let mut other = disk.written.name;
    other[31] ^= 1;
    let renamed = open_as(&disk.bytes(), &other);
    assert!(matches!(renamed, Err(OpenError::Invalid(_))), "{renamed:?}");
    // What is not there is another failure, and a link is not followed.
    let gone = PreparedFile::open_for_test(&disk.dir.path().join("gone"), &disk.written.name);
    assert!(matches!(gone, Err(OpenError::Io(_))), "{gone:?}");
    let link = disk.dir.path().join("link");
    std::os::unix::fs::symlink(disk.path(), &link).unwrap();
    assert!(PreparedFile::open_for_test(&link, &disk.written.name).is_err());
    assert!(matches!(
        PreparedFile::open_for_test(disk.dir.path(), &disk.written.name),
        Err(OpenError::Invalid(_))
    ));
}

#[test]
fn a_flipped_byte_in_a_record_is_bad_for_that_path_alone() {
    let (tree, p) = small();
    let disk = OnDisk::new(&p);
    let good = disk.bytes();
    let view = View::new(REPO, C1, &tree.listing);
    let of = |n: usize| {
        let e = entry(&good, n);
        let at = u64_at(&good, e + IN_RECORD_AT);
        at..at + u32_at(&good, e + IN_RECORD_LEN)
    };
    // The records are all there is between the header and the places.
    assert_eq!((of(0).start, of(2).end), (HEADER, u64_at(&good, AT_PLACES)));
    for hit in 0..3 {
        for at in of(hit) {
            let mut b = good.clone();
            b[at] ^= 1;
            // The name is still its name: the directory has not changed.
            let file = open_as(&b, &disk.written.name).unwrap();
            for (n, (path, range)) in SMALL.into_iter().enumerate() {
                let found = lookup_in(&file, view, path, range.clone());
                if n == hit {
                    assert!(matches!(found, Err(RecordError::Bad)), "{at}: {found:?}");
                    assert!(matches!(file.stored_for_test(path), Err(RecordError::Bad)));
                } else {
                    assert_eq!(found.unwrap(), lookup(&p, view, path, range), "{at}");
                }
            }
        }
    }
}

/// Records whose checksums are right and whose insides are not.
#[test]
fn a_hostile_record_with_a_right_checksum_never_panics_and_harms_no_other() {
    let (tree, p) = small();
    let good = OnDisk::new(&p).bytes();
    let view = View::new(REPO, C1, &tree.listing);
    let e = entry(&good, 2);
    let from = u64_at(&good, e + IN_RECORD_AT);
    let to = from + u32_at(&good, e + IN_RECORD_LEN);
    let try_it = |b: &mut Vec<u8>| {
        rehash_record(b, 2);
        let file = open_as(b, &name_of(b)).unwrap();
        for (path, range) in &SMALL[..2] {
            let found = lookup_in(&file, view, path, range.clone()).unwrap();
            assert_eq!(found, lookup(&p, view, path, range.clone()));
        }
        (
            file.stored_for_test("use.go").is_err(),
            lookup_in(&file, view, "use.go", 2..6),
        )
    };
    for at in from..to {
        for flip in [1, 0x80, 0xff] {
            let mut b = good.clone();
            b[at] ^= flip;
            let _ = try_it(&mut b);
        }
    }
    // The path, 4 + 6; the key and the checksum of the content, 1 + 64; the
    // count of rows; a row of 13.
    let count = from + 4 + 6 + 1 + 64;
    let row = count + 4;
    assert_eq!(row + 13, to);
    for (what, at) in [
        ("the path's length", from),
        ("the path", from + 4),
        ("the kind of key", from + 10),
        ("the key", from + 11),
        ("rows", count),
        ("a row's end", row + 4),
        ("a row's list", row + 8),
        ("a row's role", row + 12),
    ] {
        let len = if what == "a row's role" { 1 } else { 4 };
        let mut b = good.clone();
        b[at..at + len].fill(0xff);
        let (bad, found) = try_it(&mut b);
        assert!(bad, "{what}");
        assert!(matches!(found, Err(RecordError::Bad)), "{what}: {found:?}");
    }
    // The first list that is none.
    let mut b = good.clone();
    put(&mut b, row + 8, &2u32.to_le_bytes());
    assert!(try_it(&mut b).0);
}

#[test]
fn a_flipped_byte_in_a_place_list_is_bad_for_what_refers_to_it_alone() {
    let (tree, p) = small();
    let disk = OnDisk::new(&p);
    let good = disk.bytes();
    let view = View::new(REPO, C1, &tree.listing);
    let from = u64_at(&good, AT_PLACES);
    // One place each: `Open`'s in entry 0 and `Shut`'s in entry 1.
    assert_eq!(u64_at(&good, AT_LISTS), from + 2 * PLACE);
    for at in from..from + 2 * PLACE {
        let shut = u32_at(&good, from + (at - from) / PLACE * PLACE) == 1;
        let mut b = good.clone();
        b[at] ^= 1;
        let file = open_as(&b, &disk.written.name).unwrap();
        for (path, range) in SMALL {
            let found = lookup_in(&file, view, path, range.clone());
            if (path == "b.go") == shut {
                assert!(matches!(found, Err(RecordError::Bad)), "{at}: {found:?}");
            } else {
                assert_eq!(found.unwrap(), lookup(&p, view, path, range), "{at}");
            }
        }
    }
}

/// `Open` with two places, and nothing else: one list.
fn one_list() -> (Tree, Vec<u8>) {
    let tree = Tree::new(&[("a.go", b"Open Open\n")]);
    let twice = [occ(&[0, 0, 4], SYM, DEF), occ(&[0, 5, 9], SYM, DEF)];
    let bytes = index(&[doc("a.go", UTF8, &twice)]);
    let good = OnDisk::new(&prepared(&tree, &[("x.scip", "", &bytes)])).bytes();
    assert_eq!(u32_at(&good, AT_LIST_COUNT), 1);
    (tree, good)
}

/// Lists whose checksums are right and whose places are not.
#[test]
fn a_hostile_place_list_with_a_right_checksum_never_panics() {
    let (tree, good) = one_list();
    let view = View::new(REPO, C1, &tree.listing);
    let at = u64_at(&good, AT_PLACES);
    let try_it = |b: &mut Vec<u8>| {
        rehash_list(b, 0);
        let file = open_as(b, &name_of(b)).unwrap();
        lookup_in(&file, view, "a.go", 0..4)
    };
    let both = vec![place("a.go", 0..4), place("a.go", 5..9)];
    assert_eq!(try_it(&mut good.clone()).unwrap(), Label::Places(both));
    for i in at..at + 2 * PLACE {
        for flip in [1, 0x80, 0xff] {
            let mut b = good.clone();
            b[i] ^= flip;
            let _ = try_it(&mut b);
        }
    }
    let first = good[at..at + PLACE].to_vec();
    let second = good[at + PLACE..at + 2 * PLACE].to_vec();
    for (what, field, bytes) in [
        ("an entry that is none", 0, &1u32.to_le_bytes()[..]),
        ("an end that overflows", PLACE + 4, &u32::MAX.to_le_bytes()),
        ("out of order", 0, &[&second[..], &first].concat()),
        ("twice", PLACE, &first),
    ] {
        let mut b = good.clone();
        put(&mut b, at + field, bytes);
        let found = try_it(&mut b);
        assert!(matches!(found, Err(RecordError::Bad)), "{what}: {found:?}");
    }
}

#[test]
fn a_table_of_lists_that_breaks_a_rule_is_refused() {
    let good = OnDisk::new(&small().1).bytes();
    let table = u64_at(&good, AT_LISTS);
    for n in 0..2 {
        for field in [IN_FIRST, IN_COUNT] {
            let was = u32_at(&good, table + n * LIST + field) as u32;
            for v in [0, 1, 2, was + 1, MAX_PLACES as u32 + 2, u32::MAX] {
                let mut b = good.clone();
                put(&mut b, table + n * LIST + field, &v.to_le_bytes());
                assert_eq!(refused(&b), v != was, "{n} {field} {v}");
            }
        }
    }
    // The same hash twice, and the two the other way about.
    let hash = |n: usize| good[table + n * LIST + IN_LIST_HASH..][..32].to_vec();
    for (first, second) in [(hash(0), hash(0)), (hash(1), hash(0))] {
        let mut b = good.clone();
        put(&mut b, table + IN_LIST_HASH, &first);
        put(&mut b, table + LIST + IN_LIST_HASH, &second);
        assert!(refused(&b));
    }
}

// ----------------------------------------------------------------- writing

/// Set in the child of the test below: the directory it writes to.
const CHILD_DIR: &str = "LANTERNFISH_TEST_SCIP_PREPARED_DIR";

/// This test again in a process of its own, that only writes to `dir`.
fn child(dir: &Path, seams: &[(&str, &str)]) -> Output {
    Command::new(std::env::current_exe().unwrap())
        .args(["--exact", "--nocapture"])
        .arg("a_kill_before_the_rename_leaves_no_file_under_the_final_name")
        .env(CHILD_DIR, dir)
        .envs(seams.iter().copied())
        .output()
        .unwrap()
}

#[test]
fn a_kill_before_the_rename_leaves_no_file_under_the_final_name() {
    let (_, p) = small();
    if let Some(dir) = std::env::var_os(CHILD_DIR) {
        p.write_file(Path::new(&dir)).unwrap();
        return;
    }
    let want = OnDisk::new(&p);
    let names = |dir: &Path| -> BTreeSet<String> {
        fs::read_dir(dir)
            .unwrap()
            .map(|e| e.unwrap().file_name().into_string().unwrap())
            .collect()
    };
    let name = file_name(&want.written.name);
    let only = BTreeSet::from([name.clone()]);

    // The points of a run, and the file a whole one leaves.
    let dir = tempfile::tempdir().unwrap();
    let out = child(dir.path(), &[(TEST_COUNT_FAULTS_ENV, "1")]);
    assert!(out.status.success(), "{out:?}");
    let err = String::from_utf8_lossy(&out.stderr);
    let points: Vec<&str> = err.lines().filter(|l| l.contains("FAULT ")).collect();
    assert_eq!(
        points,
        [
            "IOFAULT 0 scip_prepared_create",
            // The kill below shows that there is a temporary file here.
            "FAULT 0 scip_prepared_tmp_written",
            "IOFAULT 1 scip_prepared_rename",
            "IOFAULT 2 fsync",
        ]
    );
    assert_eq!(names(dir.path()), only);

    let dir = tempfile::tempdir().unwrap();
    let out = child(dir.path(), &[(TEST_CRASH_AT_ENV, "0")]);
    assert_eq!(out.status.signal(), Some(9), "{out:?}");
    let left = names(dir.path());
    assert!(!left.contains(&name) && left.len() == 1, "{left:?}");
    // What it left is in nobody's way.
    let again = p.write_file(dir.path()).unwrap();
    assert_eq!(again, want.written);
    let path = dir.path().join(&name);
    assert_eq!(fs::read(&path).unwrap(), want.bytes());
    // Written again over itself, and over a file gone bad.
    fs::write(&path, b"bad").unwrap();
    p.write_file(dir.path()).unwrap();
    PreparedFile::open_for_test(&path, &again.name).unwrap();

    // A full disk, before there is a temporary file and after: nothing under
    // any name.
    for (at, reached) in [("0", false), ("1", true)] {
        let dir = tempfile::tempdir().unwrap();
        let seams = [(TEST_ENOSPC_AT_ENV, at), (TEST_COUNT_FAULTS_ENV, "1")];
        let out = child(dir.path(), &seams);
        assert!(!out.status.success(), "{out:?}");
        let err = String::from_utf8_lossy(&out.stderr);
        assert_eq!(err.contains("scip_prepared_tmp_written"), reached, "{err}");
        assert_eq!(names(dir.path()), BTreeSet::new(), "{at}");
    }

    // Only the sync of the directory fails: that is an error, and the whole
    // file is under its name, as `WriteError::Io` says.
    let dir = tempfile::tempdir().unwrap();
    let out = child(dir.path(), &[(TEST_ENOSPC_AT_ENV, "2")]);
    assert!(!out.status.success(), "{out:?}");
    assert_eq!(names(dir.path()), only);
    PreparedFile::open_for_test(&dir.path().join(&name), &want.written.name).unwrap();
    assert_eq!(p.write_file(dir.path()).unwrap(), want.written);
}
