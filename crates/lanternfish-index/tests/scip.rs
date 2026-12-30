//! From an index store to precise data bound to one repository and one
//! commit. The SCIP bytes are encoded by hand.

use std::collections::BTreeMap;
use std::fs;
use std::ops::Range;

use lanternfish_index::scip::{Listing, Outcome, Place, Preparer, lookup};
use lanternfish_nav::scip_store::DirStore;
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
