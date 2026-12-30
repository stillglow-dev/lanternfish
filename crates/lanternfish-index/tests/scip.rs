//! From an index store to precise data bound to one repository and one
//! commit. The SCIP bytes are encoded by hand.

use std::collections::BTreeMap;
use std::fs;
use std::ops::Range;

use lanternfish_index::scip::{
    Dropped, IndexData, Limits, Listing, Outcome, Place, Preparer, Refusal, Refused, lookup,
};
use lanternfish_nav::scip_store::{DirStore, Wait};
use sha2::{Digest, Sha256};

const REPO: &str = "h/acme/api";
const FORK: &str = "h/fork/api";
const C1: &str = "0123456789abcdef0123456789abcdef01234567";
const C2: &str = "fedcba9876543210fedcba9876543210fedcba98";

// ------------------------------------------------------------ wire encoder

fn varint(mut v: u64, out: &mut Vec<u8>) {
    while v >= 0x80 {
        out.push((v as u8) | 0x80);
        v >>= 7;
    }
    out.push(v as u8);
}

/// A length-delimited field.
fn len(field: u32, body: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    varint(u64::from(field << 3 | 2), &mut out);
    varint(body.len() as u64, &mut out);
    out.extend_from_slice(body);
    out
}

/// A varint field.
fn int(field: u32, v: u64) -> Vec<u8> {
    let mut out = Vec::new();
    varint(u64::from(field << 3), &mut out);
    varint(v, &mut out);
    out
}

/// An occurrence: `[line, start, end]` or `[line, start, line, end]`.
fn occ(range: &[u64], symbol: &str, roles: u64) -> Vec<u8> {
    let mut packed = Vec::new();
    for v in range {
        varint(*v, &mut packed);
    }
    let body = [len(1, &packed), len(2, symbol.as_bytes()), int(3, roles)].concat();
    len(2, &body)
}

const DEF: u64 = 1;
const UTF8: u64 = 1;

fn doc(path: &str, encoding: u64, parts: &[Vec<u8>]) -> Vec<u8> {
    let head = [len(1, path.as_bytes()), int(6, encoding)].concat();
    len(2, &[head, parts.concat()].concat())
}

/// An index of these documents.
fn index(docs: &[Vec<u8>]) -> Vec<u8> {
    let tool = len(2, &[len(1, b"scip-test"), len(2, b"1")].concat());
    [len(1, &tool), docs.concat()].concat()
}

// ---------------------------------------------------------- store and tree

fn hex(b: &[u8]) -> String {
    b.iter().map(|b| format!("{b:02x}")).collect()
}

/// A store directory with its marker.
fn store() -> (tempfile::TempDir, DirStore) {
    let dir = tempfile::tempdir().unwrap();
    fs::write(dir.path().join(".lanternfish-store"), b"").unwrap();
    let s = DirStore::new(dir.path());
    (dir, s)
}

/// File `indexes`, as (name, root, bytes), under `commit` of `repo`.
fn file_indexes(s: &DirStore, repo: &str, commit: &str, indexes: &[(&str, &str, &[u8])]) {
    let dir = s
        .root()
        .join(repo.replace('%', "%25").replace('/', "%2F"))
        .join(commit);
    fs::create_dir_all(&dir).unwrap();
    let mut listed = Vec::new();
    for (name, root, bytes) in indexes {
        fs::write(dir.join(name), bytes).unwrap();
        listed.push(serde_json::json!({
            "name": name, "bytes": bytes.len(), "sha256": hex(&Sha256::digest(bytes)), "root": root,
        }));
    }
    let manifest =
        serde_json::json!({"format": 1, "repo": repo, "commit": commit, "indexes": listed});
    fs::write(dir.join("index.json"), manifest.to_string()).unwrap();
}

/// A commit's files.
struct Tree {
    listing: Listing,
    blobs: BTreeMap<String, Vec<u8>>,
}

impl Tree {
    fn new(files: &[(&str, &[u8])]) -> Tree {
        let key = |b: &[u8]| format!("sha256:{}", hex(&Sha256::digest(b)));
        Tree {
            listing: Listing::new(files.iter().map(|(p, b)| (p.to_string(), key(b)))).unwrap(),
            blobs: files.iter().map(|(_, b)| (key(b), b.to_vec())).collect(),
        }
    }

    fn prepare(&self, s: &DirStore, repo: &str, commit: &str) -> Outcome {
        Preparer::new()
            .prepare(
                s,
                repo,
                commit,
                &self.listing,
                |b| Ok(self.blobs[b].clone()),
            )
            .unwrap()
    }
}

/// What `outcome` says about a range; nothing when it is no data.
fn places(
    outcome: &Outcome,
    repo: &str,
    commit: &str,
    listing: &Listing,
    path: &str,
    range: Range<usize>,
) -> Vec<Place> {
    match outcome {
        Outcome::Prepared(p) => lookup(p, repo, commit, listing, path, range),
        _ => Vec::new(),
    }
}

fn place(path: &str, range: Range<usize>) -> Place {
    Place {
        path: path.to_string(),
        range,
    }
}

const SYM: &str = "scip-go gomod example.com/lib v1 lib/Open().";

// ------------------------------------------------------------------- tests

/// A repository and its fork share a commit; the store has an index for the
/// first only.
#[test]
fn an_index_binds_only_to_its_own_repository_and_commit() {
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
    let def = [place("lib/a.go", 17..21)];

    let own = tree.prepare(&s, REPO, C1);
    let at = |o: &Outcome, repo: &str, commit: &str, path: &str, range: Range<usize>| {
        places(o, repo, commit, &tree.listing, path, range)
    };
    assert_eq!(at(&own, REPO, C1, "main.go", 31..35), def, "the reference");
    assert_eq!(
        at(&own, REPO, C1, "lib/a.go", 17..21),
        def,
        "the definition"
    );
    // Exact ranges only.
    assert_eq!(at(&own, REPO, C1, "main.go", 31..34), []);

    // The fork has none, neither of its own nor through the first's data.
    let fork = tree.prepare(&s, FORK, C1);
    assert_eq!(fork, Outcome::None);
    assert_eq!(at(&fork, FORK, C1, "main.go", 31..35), []);
    assert_eq!(at(&own, FORK, C1, "main.go", 31..35), []);

    // Nor has a new commit with the same tree.
    let next = tree.prepare(&s, REPO, C2);
    assert_eq!(next, Outcome::None);
    assert_eq!(at(&next, REPO, C2, "main.go", 31..35), []);
    assert_eq!(at(&own, REPO, C2, "main.go", 31..35), []);
}

/// What a store with only these indexes gives for [`REPO`] at [`C1`].
fn prepared(tree: &Tree, indexes: &[(&str, &str, &[u8])]) -> Outcome {
    let (_d, s) = store();
    file_indexes(&s, REPO, C1, indexes);
    tree.prepare(&s, REPO, C1)
}

/// The label of a range of [`REPO`] at [`C1`].
fn label(o: &Outcome, tree: &Tree, path: &str, range: Range<usize>) -> Vec<Place> {
    places(o, REPO, C1, &tree.listing, path, range)
}

/// The data of the first index used.
fn data(o: &Outcome) -> &IndexData {
    match o {
        Outcome::Prepared(p) => p.indexes().next().unwrap().1,
        other => panic!("{other:?}"),
    }
}

/// Why the one index was refused.
fn refusal(o: &Outcome) -> Refusal {
    match o {
        Outcome::Refused(Refused::Indexes(l)) => l[0].1,
        other => panic!("{other:?}"),
    }
}

/// `Open` defined in two files and used in a third.
fn two_libs() -> Tree {
    Tree::new(&[
        ("a.go", b"func Open() {}\n"),
        ("b.go", b"func Open() {}\n"),
        ("use.go", b"x.Open()\n"),
    ])
}

fn def_in(path: &str, symbol: &str) -> Vec<u8> {
    doc(path, UTF8, &[occ(&[0, 5, 9], symbol, DEF)])
}

fn use_of(symbol: &str) -> Vec<u8> {
    doc("use.go", UTF8, &[occ(&[0, 2, 6], symbol, 0)])
}

#[test]
fn an_index_rewritten_in_place_after_its_hash_is_refused() {
    let (_d, s) = store();
    let tree = two_libs();
    let bytes = index(&[def_in("a.go", SYM), use_of(SYM)]);
    file_indexes(
        &s,
        REPO,
        C1,
        &[("a.scip", "", &bytes), ("b.scip", "", &bytes)],
    );
    assert_eq!(data(&tree.prepare(&s, REPO, C1)).files.len(), 2);
    let file = s.root().join("h%2Facme%2Fapi").join(C1).join("b.scip");
    // Another well-formed index of the same size; one that is longer; none.
    let other = index(&[def_in("b.go", SYM), use_of(SYM)]);
    assert_eq!(other.len(), bytes.len());
    let longer = [other.clone(), len(99, b"")].concat();
    for now in [&other[..], &longer, b""] {
        fs::write(&file, now).unwrap();
        // The other index is whole, and waits with it.
        let o = tree.prepare(&s, REPO, C1);
        assert_eq!(o, Outcome::Waiting(Wait::NotWhole));
    }
    fs::write(&file, &bytes).unwrap();
    data(&tree.prepare(&s, REPO, C1));
}

#[test]
fn a_manifest_that_lists_nothing_is_no_index_and_a_bad_one_waits() {
    let (_d, s) = store();
    let tree = two_libs();
    file_indexes(&s, REPO, C1, &[]);
    assert_eq!(tree.prepare(&s, REPO, C1), Outcome::None);
    let manifest = s.root().join("h%2Facme%2Fapi").join(C1).join("index.json");
    fs::remove_file(manifest).unwrap();
    let o = tree.prepare(&s, REPO, C1);
    assert_eq!(o, Outcome::Waiting(Wait::NoManifest));
    fs::remove_file(s.root().join(".lanternfish-store")).unwrap();
    let o = Preparer::new().prepare(&s, REPO, C1, &tree.listing, |_| panic!("nothing is bound"));
    assert!(o.is_err());
}

#[test]
fn an_indexs_root_is_where_its_paths_begin() {
    let tree = Tree::new(&[
        ("a.go", b"func Open() {}\n"),
        ("services/api/a.go", b"func Open() {}\n"),
    ]);
    let bytes = index(&[def_in("a.go", SYM)]);
    let o = prepared(&tree, &[("x.scip", "services/api", &bytes)]);
    assert_eq!(label(&o, &tree, "a.go", 5..9), []);
    let at = place("services/api/a.go", 5..9);
    assert_eq!(label(&o, &tree, "services/api/a.go", 5..9), [at]);
}

#[test]
fn a_definition_in_a_file_whose_blob_changed_is_not_served() {
    let tree = two_libs();
    let o = prepared(
        &tree,
        &[("x.scip", "", &index(&[def_in("a.go", SYM), use_of(SYM)]))],
    );
    assert_eq!(label(&o, &tree, "use.go", 2..6), [place("a.go", 5..9)]);
    let used: (&str, &[u8]) = ("use.go", b"x.Open()\n");
    for files in [
        // The definition's file has other bytes, is gone, or has moved.
        vec![("a.go", &b"func Open() { }\n"[..]), used],
        vec![used],
        vec![("c.go", b"func Open() {}\n"), used],
        // Another file is new: this is not the listing that was bound.
        vec![
            ("a.go", b"func Open() {}\n"),
            ("b.go", b"func Open() {}\n"),
            ("n.go", b""),
            used,
        ],
    ] {
        assert_eq!(label(&o, &Tree::new(&files), "use.go", 2..6), []);
    }
}

#[test]
fn an_occurrence_is_kept_only_for_a_definition_in_its_own_index() {
    let tree = two_libs();
    let def = index(&[def_in("a.go", SYM)]);
    let using = index(&[use_of(SYM)]);
    let o = prepared(&tree, &[("a.scip", "", &def), ("b.scip", "", &using)]);
    assert_eq!(label(&o, &tree, "use.go", 2..6), []);
    assert_eq!(label(&o, &tree, "a.go", 5..9), [place("a.go", 5..9)]);
    let Outcome::Prepared(p) = &o else {
        panic!("{o:?}")
    };
    let unkept: Vec<_> = p.indexes().map(|(n, d)| (n, d.unkept)).collect();
    assert_eq!(unkept, [("a.scip", 0), ("b.scip", 1)]);
    // A definition in a document that is dropped is none.
    let gone = index(&[def_in("gone.go", SYM), use_of(SYM)]);
    let o = prepared(&tree, &[("x.scip", "", &gone)]);
    assert_eq!(label(&o, &tree, "use.go", 2..6), []);
    // `local` means nothing outside its document, and holds within it.
    let local = index(&[
        doc(
            "a.go",
            UTF8,
            &[
                occ(&[0, 5, 9], "local 1", DEF),
                occ(&[1, 0, 4], "local 1", 0),
            ],
        ),
        use_of("local 1"),
    ]);
    let tree = Tree::new(&[
        ("a.go", b"func Open() {}\nOpen()\n"),
        ("use.go", b"x.Open()\n"),
    ]);
    let o = prepared(&tree, &[("x.scip", "", &local)]);
    assert_eq!(label(&o, &tree, "use.go", 2..6), []);
    assert_eq!(label(&o, &tree, "a.go", 15..19), [place("a.go", 5..9)]);
}

#[test]
fn stored_data_does_not_depend_on_dropped_symbol_names() {
    let tree = Tree::new(&[("a.go", b"func Open(name) { Close(name) }\n")]);
    let with = |undefined: &str, cut: &str, first: &str, second: &str| {
        let bytes = index(&[doc(
            "a.go",
            UTF8,
            &[
                // Used, never defined.
                occ(&[0, 18, 23], undefined, 0),
                // Defined at half a word, so not at a name.
                occ(&[0, 6, 9], cut, DEF),
                occ(&[0, 5, 9], SYM, DEF),
                // Two symbols defined at one place.
                occ(&[0, 10, 14], first, DEF),
                occ(&[0, 10, 14], second, DEF),
                occ(&[0, 24, 28], first, 0),
            ],
        )]);
        prepared(&tree, &[("x.scip", "", &bytes)])
    };
    let (p, q) = ("s . . . f().(name)", "s . . . z().(name)");
    let a = with("s . . . Close().", "s . . . pen.", p, q);
    let b = with("a . . . Other#", "z . . . `long name`.", p, q);
    assert_eq!(data(&a).definitions.len(), 3);
    assert_eq!(data(&a).unkept, 2);
    assert_eq!(a, b);
    // Nor on how the names of kept ones sort.
    assert_eq!(a, with("s . . . Close().", "s . . . pen.", q, p));
    // Nor on the order in which one place's symbols are written.
    let two = |defs: [&str; 2]| {
        let mut occs: Vec<_> = defs.iter().map(|s| occ(&[0, 10, 14], s, DEF)).collect();
        occs.push(occ(&[0, 24, 28], p, 0));
        let bytes = index(&[doc("a.go", UTF8, &occs)]);
        prepared(&tree, &[("x.scip", "", &bytes)])
    };
    assert_eq!(two([p, q]), two([q, p]));
    // No symbol string is kept.
    for name in ["scip-go", "Close", "example.com"] {
        assert!(!format!("{a:?}").contains(name), "{name}");
    }
}

#[test]
fn a_definition_that_is_not_its_symbols_name_is_counted() {
    let tree = two_libs();
    let o = |symbol: &str| {
        let bytes = index(&[def_in("a.go", symbol)]);
        data(&prepared(&tree, &[("x.scip", "", &bytes)])).renamed
    };
    assert_eq!(o(SYM), 0);
    assert_eq!(o("s . . . default."), 1);
    assert_eq!(o("local 1"), 0);
}

#[test]
fn two_indexes_that_disagree_give_no_label() {
    let tree = two_libs();
    let a = index(&[def_in("a.go", SYM), use_of(SYM)]);
    let b = index(&[def_in("b.go", SYM), use_of(SYM)]);
    // The same places by another symbol.
    let other = "s . . . Open().";
    let a_again = index(&[use_of(other), def_in("a.go", other)]);
    let at =
        |indexes: &[(&str, &str, &[u8])]| label(&prepared(&tree, indexes), &tree, "use.go", 2..6);
    let in_a = [place("a.go", 5..9)];
    assert_eq!(at(&[("a.scip", "", &a)]), in_a);
    assert_eq!(at(&[("a.scip", "", &a), ("c.scip", "", &a_again)]), in_a);
    assert_eq!(at(&[("a.scip", "", &a), ("b.scip", "", &b)]), []);
    // Nor do two symbols of one index.
    let both = index(&[
        def_in("a.go", SYM),
        def_in("b.go", other),
        doc(
            "use.go",
            UTF8,
            &[occ(&[0, 2, 6], SYM, 0), occ(&[0, 2, 6], other, 0)],
        ),
    ]);
    assert_eq!(at(&[("x.scip", "", &both)]), []);
}

/// Ranges of another commit's file that happen to fit this one.
#[test]
fn a_stale_document_without_definitions_cannot_label_another_name() {
    let tree = Tree::new(&[
        ("a.go", b"func Open() {}\n"),
        ("use.go", b"x.Shut(); x.Opened(); x.Open()\n"),
    ]);
    let stale = doc(
        "use.go",
        UTF8,
        &[
            // Another name, a part of one, and more than one.
            occ(&[0, 2, 6], SYM, 0),
            occ(&[0, 12, 16], SYM, 0),
            occ(&[0, 24, 29], SYM, 0),
            occ(&[0, 24, 28], SYM, 0),
        ],
    );
    let o = prepared(
        &tree,
        &[("x.scip", "", &index(&[def_in("a.go", SYM), stale]))],
    );
    for range in [2..6, 12..16, 24..29] {
        assert_eq!(label(&o, &tree, "use.go", range.clone()), [], "{range:?}");
    }
    // The known limit: an equal name takes the label.
    assert_eq!(label(&o, &tree, "use.go", 24..28), [place("a.go", 5..9)]);
    assert_eq!(data(&o).unkept, 3);
}

/// Nine good documents and one of `content`: what is dropped, and why.
fn drops(content: &[u8], encoding: u64, parts: &[Vec<u8>]) -> Vec<(Dropped, u64)> {
    let names: Vec<String> = (0..9).map(|i| format!("good{i}.go")).collect();
    let mut files: Vec<(&str, &[u8])> = names.iter().map(|n| (n.as_str(), &b"x\n"[..])).collect();
    files.push(("odd.go", content));
    let mut docs: Vec<_> = names.iter().map(|n| doc(n, UTF8, &[])).collect();
    docs.push(doc("odd.go", encoding, parts));
    let o = prepared(&Tree::new(&files), &[("x.scip", "", &index(&docs))]);
    let d = data(&o);
    let kept = d.files.iter().any(|f| f.path == "odd.go");
    assert_eq!(kept, d.dropped.is_empty());
    d.dropped.iter().map(|(why, n)| (*why, *n)).collect()
}

const UTF16: u64 = 2;
const UTF32: u64 = 3;

#[test]
fn a_document_without_a_file_is_dropped_as_no_file() {
    let tree = two_libs();
    let docs = [def_in("a.go", SYM), def_in("withheld.go", "s . . . x.")];
    let o = prepared(&tree, &[("x.scip", "", &index(&docs))]);
    let want = BTreeMap::from([(Dropped::NoFile, 1)]);
    assert_eq!(data(&o).dropped, want);
}

#[test]
fn a_document_with_another_text_is_dropped_as_other_text() {
    let content = b"func Open() {}\n";
    let with = |text: &[u8]| {
        let parts = [occ(&[0, 5, 9], SYM, DEF), len(5, text)];
        drops(content, UTF8, &parts)
    };
    assert_eq!(with(content), []);
    assert_eq!(with(b"func Open() { }\n"), [(Dropped::OtherText, 1)]);
    assert_eq!(with(b"func Shut() {}\n"), [(Dropped::OtherText, 1)]);
}

#[test]
fn a_document_whose_range_does_not_land_is_dropped_as_bad_range() {
    let at = |range: &[u64]| drops(b"func Open() {}\n", UTF8, &[occ(range, SYM, 0)]);
    assert_eq!(at(&[0, 5, 9]), []);
    for range in [&[0, 5, 99][..], &[7, 0, 1], &[0, 9, 5], &[0, 5]] {
        assert_eq!(at(range), [(Dropped::BadRange, 1)], "{range:?}");
    }
}

#[test]
fn a_document_with_a_range_on_a_line_that_is_not_utf8_is_dropped_as_not_utf8() {
    let content = b"caf\xe9 = 1\nOpen\n";
    let not = [(Dropped::NotUtf8, 1)];
    for encoding in [UTF16, UTF32] {
        assert_eq!(drops(content, encoding, &[occ(&[0, 0, 4], SYM, DEF)]), not);
        assert_eq!(drops(content, encoding, &[occ(&[1, 0, 4], SYM, DEF)]), []);
    }
    // Bytes are counted the same whatever they are.
    assert_eq!(drops(content, UTF8, &[occ(&[0, 0, 4], SYM, DEF)]), []);
}

#[test]
fn a_document_whose_lines_are_counted_differently_is_dropped_as_line_convention() {
    let odd = [(Dropped::LineConvention, 1)];
    let at = |content: &[u8], line: u64| drops(content, UTF16, &[occ(&[line, 0, 1], SYM, 0)]);
    let marked = b"\xef\xbb\xbfab\ncd\n";
    assert_eq!(at(marked, 0), odd);
    assert_eq!(at(marked, 1), []);
    for brk in ["\r", "\u{85}", "\u{2028}", "\u{2029}", "\r\r\n"] {
        let content = format!("one\r\ntwo{brk}more\nlast\n");
        assert_eq!(at(content.as_bytes(), 0), [], "{brk:?}");
        assert_eq!(at(content.as_bytes(), 1), odd, "{brk:?}");
        assert_eq!(at(content.as_bytes(), 2), odd, "{brk:?}");
    }
    // At the end of the file too; and `\r\n` is one break.
    assert_eq!(at(b"one\r\ntwo\r", 1), odd);
    assert_eq!(at(b"one\r\ntwo\r\n", 1), []);
}

/// Every file of a Latin-1 repository fails, and not because it changed.
#[test]
fn a_non_utf8_repository_is_not_refused_as_stale() {
    let names: Vec<String> = (0..10).map(|i| format!("{i}.c")).collect();
    let files: Vec<(&str, &[u8])> = names
        .iter()
        .map(|n| (n.as_str(), &b"int caf\xe9;\n"[..]))
        .collect();
    let docs: Vec<_> = names
        .iter()
        .map(|n| doc(n, UTF16, &[occ(&[0, 4, 8], SYM, DEF)]))
        .collect();
    let o = prepared(&Tree::new(&files), &[("x.scip", "", &index(&docs))]);
    let want = BTreeMap::from([(Dropped::NotUtf8, 10)]);
    assert_eq!(data(&o).dropped, want);
}

#[test]
fn an_index_of_other_files_is_refused_as_stale() {
    let names: Vec<String> = (0..20).map(|i| format!("{i:02}.go")).collect();
    let files: Vec<(&str, &[u8])> = names
        .iter()
        .map(|n| (n.as_str(), &b"func Open() {}\n"[..]))
        .collect();
    let tree = Tree::new(&files);
    // `bad` of the twenty do not fit; documents without a file do not count.
    let with = |bad: usize| {
        let mut docs: Vec<_> = names
            .iter()
            .enumerate()
            .map(|(i, n)| match i {
                _ if i >= bad => doc(n, UTF8, &[]),
                0 => doc(n, UTF8, &[len(5, b"other")]),
                _ => doc(n, UTF8, &[occ(&[9, 0, 1], SYM, 0)]),
            })
            .collect();
        docs.extend((0..50).map(|i| doc(&format!("gone{i}"), UTF8, &[])));
        prepared(&tree, &[("x.scip", "", &index(&docs))])
    };
    assert_eq!(data(&with(2)).files.len(), 18);
    assert_eq!(refusal(&with(3)), Refusal::Stale);
}

#[test]
fn an_index_that_declares_utf16_files_is_refused_as_text_encoding() {
    let tree = two_libs();
    let with = |encoding: u64| {
        let bytes = [len(1, &int(4, encoding)), def_in("a.go", SYM)].concat();
        prepared(&tree, &[("x.scip", "", &bytes)])
    };
    data(&with(1));
    assert_eq!(refusal(&with(2)), Refusal::TextEncoding);
    assert_eq!(refusal(&with(3)), Refusal::TextEncoding);
}

#[test]
fn an_index_or_a_commit_over_a_limit_is_refused_as_too_large() {
    let tree = two_libs();
    let (_d, s) = store();
    let one = index(&[def_in("a.go", SYM), use_of(SYM)]);
    let two = index(&[def_in("a.go", SYM), def_in("b.go", SYM), use_of(SYM)]);
    let files: &[(&str, &str, &[u8])] = &[("one.scip", "", &one), ("two.scip", "", &two)];
    file_indexes(&s, REPO, C1, files);
    let with = |change: &dyn Fn(&mut Limits)| {
        let mut limits = Limits::default();
        change(&mut limits);
        Preparer::with_limits(limits)
            .prepare(&s, REPO, C1, &tree.listing, |b| Ok(tree.blobs[b].clone()))
            .unwrap()
    };
    let too_large = [("two.scip".to_string(), Refusal::TooLarge)];
    // One index is refused alone, by any of its limits.
    let changes: [&dyn Fn(&mut Limits); 4] = [
        &|l| l.definitions = 1,
        &|l| l.reader.documents = 2,
        &|l| l.reader.occurrences = 2,
        &|l| l.reader.index_bytes = one.len(),
    ];
    for change in changes {
        match with(change) {
            Outcome::Prepared(p) => {
                assert_eq!(p.refused(), too_large);
                assert_eq!(p.indexes().count(), 1);
            }
            other => panic!("{other:?}"),
        }
    }
    // The commit's limit is over all of them.
    let refused = Outcome::Refused(Refused::TooLarge);
    assert_eq!(with(&|l| l.commit_bytes = 300), refused);
    assert_eq!(with(&|l| l.commit_bytes = 1), refused);
    match with(&|_| ()) {
        Outcome::Prepared(p) => assert_eq!(p.indexes().count(), 2),
        other => panic!("{other:?}"),
    }
    // A document or its file over a limit is dropped.
    let dropped = |change: &dyn Fn(&mut Limits)| match with(change) {
        Outcome::Prepared(p) => p.indexes().next().unwrap().1.dropped.clone(),
        other => panic!("{other:?}"),
    };
    let both = BTreeMap::from([(Dropped::TooMany, 2)]);
    assert_eq!(dropped(&|l| l.blob_bytes = 8), both);
    assert_eq!(dropped(&|l| l.reader.doc_symbols = 0), both);
    assert_eq!(dropped(&|l| l.reader.doc_bytes = 8), both);
}

#[test]
fn bytes_that_are_no_index_are_refused() {
    let o = prepared(&two_libs(), &[("x.scip", "", b"not an index")]);
    assert_eq!(refusal(&o), Refusal::NotAnIndex);
}

/// A refusal is remembered for its own key, and never in place of a look at
/// the file.
#[test]
fn a_refusal_is_remembered_for_the_same_index_commit_and_listing_only() {
    let (_d, s) = store();
    let tree = two_libs();
    let stale = index(&[doc("a.go", UTF8, &[len(5, b"other")])]);
    file_indexes(&s, REPO, C1, &[("x.scip", "", &stale)]);
    file_indexes(&s, REPO, C2, &[("x.scip", "", &stale)]);
    let mut p = Preparer::new();
    let mut run = |commit: &str, tree: &Tree, forget: bool| {
        let mut reads = 0;
        if forget {
            p.forget(REPO, commit);
        }
        let o = p.prepare(&s, REPO, commit, &tree.listing, |b| {
            reads += 1;
            Ok(tree.blobs[b].clone())
        });
        (o.unwrap(), reads)
    };
    let (first, reads) = run(C1, &tree, false);
    assert_eq!((refusal(&first), reads), (Refusal::Stale, 1));
    assert_eq!(run(C1, &tree, false), (first.clone(), 0));
    assert_eq!(run(C2, &tree, false).1, 1);
    assert_eq!(run(C1, &tree, true).1, 1);
    // The files are now what the index says.
    let fits = Tree::new(&[("a.go", b"other")]);
    assert_eq!(data(&run(C1, &fits, false).0).files.len(), 1);
    let file = s.root().join("h%2Facme%2Fapi").join(C1).join("x.scip");
    fs::write(file, vec![0; stale.len()]).unwrap();
    let (o, _) = run(C1, &tree, false);
    assert_eq!(o, Outcome::Waiting(Wait::NotWhole));
}

#[test]
fn data_that_is_still_held_is_shared() {
    let (_d, s) = store();
    let tree = two_libs();
    let bytes = index(&[def_in("a.go", SYM)]);
    file_indexes(&s, REPO, C1, &[("x.scip", "", &bytes)]);
    let mut p = Preparer::new();
    let mut reads = 0;
    let mut run = || {
        let read = |b: &str| {
            reads += 1;
            Ok(tree.blobs[b].clone())
        };
        let o = p.prepare(&s, REPO, C1, &tree.listing, read).unwrap();
        (o, reads)
    };
    let (held, _) = run();
    let (again, reads) = run();
    assert_eq!((&again, reads), (&held, 1));
    std::mem::drop((held, again));
    assert_eq!(run().1, 2);
}

#[test]
fn the_listing_identity_does_not_depend_on_order_and_cannot_collide_by_framing() {
    let of = |files: &[(&str, &str)]| {
        let files = files.iter().map(|(p, b)| (p.to_string(), b.to_string()));
        *Listing::new(files).unwrap().identity()
    };
    assert_eq!(
        of(&[("a", "1"), ("b", "2"), ("a/b", "3")]),
        of(&[("b", "2"), ("a/b", "3"), ("a", "1")])
    );
    let all = [
        of(&[]),
        of(&[("", "")]),
        of(&[("a", "b1")]),
        of(&[("ab", "1")]),
        of(&[("ab1", "")]),
        of(&[("a", "b"), ("c", "d")]),
        of(&[("ab", "cd")]),
        of(&[("a", "bcd")]),
        of(&[("a", "d"), ("c", "b")]),
    ];
    for (i, a) in all.iter().enumerate() {
        assert!(!all[..i].contains(a), "{i}");
    }
    let twice = [("a", "1"), ("a", "2")].map(|(p, b)| (p.to_string(), b.to_string()));
    assert_eq!(Listing::new(twice), None);
}

/// Many ranges that begin at one long token cost one look at it.
#[test]
fn ranges_that_share_a_start_are_not_quadratic() {
    let mut content = vec![b'a'; 4 << 20];
    content.extend(b" .".repeat(50_000));
    let long = 4u64 << 20;
    let occs: Vec<_> = (0..100_000)
        .map(|i| occ(&[0, 0, long + i], SYM, DEF))
        .collect();
    let tree = Tree::new(&[("a.go", &content)]);
    let bytes = index(&[doc("a.go", UTF8, &occs)]);
    let o = prepared(&tree, &[("x.scip", "", &bytes)]);
    assert_eq!(data(&o).unkept, 99_999);
}
