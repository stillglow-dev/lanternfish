//! SCIP indexes encoded by hand, an index store that holds them, and a
//! commit's files: shared by `scip.rs` and `scip_prepared.rs`.
#![allow(dead_code)]

use std::collections::BTreeMap;
use std::fs;
use std::ops::Range;

use lanternfish_core::{BlobKey, HashAlgo};
use lanternfish_index::scip::{Listing, Outcome, Place, Preparer, Report, View};
use lanternfish_nav::scip_store::DirStore;
use sha2::{Digest, Sha256};

pub const REPO: &str = "h/acme/api";
pub const FORK: &str = "h/fork/api";
pub const C1: &str = "0123456789abcdef0123456789abcdef01234567";
pub const C2: &str = "fedcba9876543210fedcba9876543210fedcba98";

// ------------------------------------------------------------ wire encoder

pub fn varint(mut v: u64, out: &mut Vec<u8>) {
    while v >= 0x80 {
        out.push((v as u8) | 0x80);
        v >>= 7;
    }
    out.push(v as u8);
}

/// A length-delimited field.
pub fn len(field: u32, body: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    varint(u64::from(field << 3 | 2), &mut out);
    varint(body.len() as u64, &mut out);
    out.extend_from_slice(body);
    out
}

/// A varint field.
pub fn int(field: u32, v: u64) -> Vec<u8> {
    let mut out = Vec::new();
    varint(u64::from(field << 3), &mut out);
    varint(v, &mut out);
    out
}

/// An occurrence: `[line, start, end]` or `[line, start, line, end]`.
pub fn occ(range: &[u64], symbol: &str, roles: u64) -> Vec<u8> {
    let mut packed = Vec::new();
    for v in range {
        varint(*v, &mut packed);
    }
    let body = [len(1, &packed), len(2, symbol.as_bytes()), int(3, roles)].concat();
    len(2, &body)
}

pub const DEF: u64 = 1;
pub const UTF8: u64 = 1;

pub fn doc(path: &str, encoding: u64, parts: &[Vec<u8>]) -> Vec<u8> {
    let head = [len(1, path.as_bytes()), int(6, encoding)].concat();
    len(2, &[head, parts.concat()].concat())
}

/// An index of these documents.
pub fn index(docs: &[Vec<u8>]) -> Vec<u8> {
    index_by("scip-test", docs)
}

/// An index of these documents, made by `tool`.
pub fn index_by(tool: &str, docs: &[Vec<u8>]) -> Vec<u8> {
    let tool = len(2, &[len(1, tool.as_bytes()), len(2, b"1")].concat());
    [len(1, &tool), docs.concat()].concat()
}

// ---------------------------------------------------------- store and tree

pub fn hex(b: &[u8]) -> String {
    b.iter().map(|b| format!("{b:02x}")).collect()
}

/// A store directory with its marker.
pub fn store() -> (tempfile::TempDir, DirStore) {
    let dir = tempfile::tempdir().unwrap();
    fs::write(dir.path().join(".lanternfish-store"), b"").unwrap();
    let s = DirStore::new(dir.path());
    (dir, s)
}

/// File `indexes`, as (name, root, bytes), under `commit` of `repo`.
pub fn file_indexes(s: &DirStore, repo: &str, commit: &str, indexes: &[(&str, &str, &[u8])]) {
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
pub struct Tree {
    pub listing: Listing,
    pub blobs: BTreeMap<BlobKey, Vec<u8>>,
}

impl Tree {
    pub fn new(files: &[(&str, &[u8])]) -> Tree {
        let key = |b: &[u8]| BlobKey::new(HashAlgo::Sha256, &hex(&Sha256::digest(b))).unwrap();
        Tree {
            listing: Listing::new(files.iter().map(|(p, b)| (p.to_string(), key(b)))).unwrap(),
            blobs: files.iter().map(|(_, b)| (key(b), b.to_vec())).collect(),
        }
    }

    pub fn prepare(&self, s: &DirStore, repo: &str, commit: &str) -> Outcome {
        self.prepare_with(&mut Preparer::new(), s, repo, commit).0
    }

    /// With what `p` remembers, and how many blobs were read.
    pub fn prepare_with(
        &self,
        p: &mut Preparer,
        s: &DirStore,
        repo: &str,
        commit: &str,
    ) -> (Outcome, usize) {
        let (outcome, _, reads) = self.report_with(p, s, repo, commit);
        (outcome, reads)
    }

    pub fn report_with(
        &self,
        p: &mut Preparer,
        s: &DirStore,
        repo: &str,
        commit: &str,
    ) -> (Outcome, Report, usize) {
        let mut reads = 0;
        let view = View::new(repo, commit, &self.listing);
        let made = p.prepare(s, view, |b| {
            reads += 1;
            Ok(&self.blobs[b][..])
        });
        let (outcome, report) = made.unwrap();
        (outcome, report, reads)
    }
}

pub fn place(path: &str, range: Range<usize>) -> Place {
    Place {
        path: path.to_string(),
        range,
    }
}

pub const SYM: &str = "scip-go gomod example.com/lib v1 lib/Open().";
