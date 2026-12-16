//! Bounded blob reads (content-rules lane): `read_bounded` drains a blob
//! over its bound, and `read_prefix` (review LOW: a tree probe read whole
//! blobs to classify by 8 KiB) keeps only the prefix. After either, the
//! `cat-file --batch` stream stays in step: the next blob reads exactly.

use std::io::Write;
use std::process::Stdio;

use lanternfish_core::git::{GitRepo, hardened_git};
use lanternfish_core::{Bounded, SkipRules};

/// Write `data` as a blob into the bare repo at `dir`; its oid.
fn blob(dir: &std::path::Path, data: &[u8]) -> String {
    let mut c = hardened_git()
        .arg("--git-dir")
        .arg(dir)
        .args(["hash-object", "-w", "--stdin"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    c.stdin.take().unwrap().write_all(data).unwrap();
    let out = c.wait_with_output().unwrap();
    assert!(out.status.success());
    String::from_utf8(out.stdout).unwrap().trim().to_owned()
}

#[test]
fn prefix_and_bounded_reads_keep_the_stream_in_step() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path().join("r.git");
    let ok = hardened_git()
        .args(["init", "--bare", "-q"])
        .arg(&dir)
        .status()
        .unwrap();
    assert!(ok.success());
    let big: Vec<u8> = (0..200_000u32).map(|i| b'a' + (i % 26) as u8).collect();
    let small = b"small blob\n".to_vec();
    let empty: Vec<u8> = Vec::new();
    let (b, s, e) = (blob(&dir, &big), blob(&dir, &small), blob(&dir, &empty));
    let repo = GitRepo::open(&dir).unwrap();
    let mut r = repo.blob_reader().unwrap();
    let n = SkipRules::LEGACY_D2.content_probe_len();

    assert_eq!(
        r.read_prefix(&b, n).unwrap(),
        Some((big.len() as u64, big[..n].to_vec()))
    );
    assert_eq!(r.read(&s).unwrap(), Some(small.clone()));
    assert_eq!(
        r.read_prefix(&s, n).unwrap(),
        Some((small.len() as u64, small.clone()))
    );
    assert_eq!(r.read_prefix(&e, n).unwrap(), Some((0, Vec::new())));
    assert_eq!(
        r.read_bounded(&b, 1000).unwrap(),
        Some(Bounded::TooLarge(big.len() as u64))
    );
    assert_eq!(r.read(&b).unwrap(), Some(big.clone()));
    let missing = "0".repeat(b.len());
    assert_eq!(r.read_prefix(&missing, n).unwrap(), None);
    assert_eq!(r.read_prefix(&s, 3).unwrap(), Some((11, b"sma".to_vec())));
    assert_eq!(r.read(&s).unwrap(), Some(small));
}
