//! Tree diffs for `compare_revisions` (design §17.5), behind
//! [`RevisionDiff`] so a catalog-backed diff (P2.6) can plug in later.
//!
//! [`MirrorDiff`] runs hardened `git diff-tree` on the bare mirror through
//! `lanternfish_core::git` only. **Only object ids reach git argv**: tree
//! and commit ids that the caller canonicalized and the request core
//! checked for usability first (a visible tip, or reachable from one of
//! the same repo, §4.3), never a caller's path or ref string.
//!
//! The diff of two trees is a function of the two tree ids, so it is cached
//! by `(algo, base tree, head tree)` and shared between principals: both
//! trees are visible to whoever asks.
//!
//! This crate keeps its own `diff-tree` parser on purpose: main's
//! `lanternfish_index::update::parse_diff_tree` drops the old side's mode
//! and id and merges `M` with `T` (merge list §17.8 item 3).

use std::collections::HashMap;
use std::fmt;
use std::io::{BufRead, BufReader, Read, Write};
use std::path::PathBuf;
use std::process::Stdio;
use std::sync::{Arc, Mutex};

use anyhow::{Context, Result, bail, ensure};
use lanternfish_core::HashAlgo;
use lanternfish_core::git::GitRepo;

use crate::snapshot::RepoInfo;

/// Most changed paths one diff holds [T]. Past it the diff is marked
/// `truncated` (the tool says `complete: false`), never cut silently.
pub const MAX_DIFF_ENTRIES: usize = 1_000_000;

/// Most cached diffs before the cache is cleared [T].
const DIFF_CACHE_ENTRIES: usize = 64;

/// One side of a change.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct Side {
    /// Octal mode as git prints it (`100644`, `100755`, `120000`,
    /// `160000`, ...).
    pub mode: String,
    /// Object id (a blob, or a gitlink's commit).
    pub oid: String,
}

/// One changed path.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct DiffEntry {
    /// Full path, raw bytes (may be non-UTF-8).
    pub path: Vec<u8>,
    /// `A`, `D`, `M` or `T` (type change).
    pub status: u8,
    /// The base side (`None` for `A`).
    pub old: Option<Side>,
    /// The head side (`None` for `D`).
    pub new: Option<Side>,
}

/// All changes between two trees, sorted bytewise by path (git's recursive
/// tree order is bytewise full-path order). Paths are unique.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TreeDiff {
    /// The changes.
    pub entries: Vec<DiffEntry>,
    /// More than [`MAX_DIFF_ENTRIES`] changes: `entries` is a prefix.
    pub truncated: bool,
}

/// Where tree diffs, commit trees and blob reads for diffs come from.
pub trait RevisionDiff: Send + Sync + fmt::Debug {
    /// All changes from `base_tree` to `head_tree` (root tree ids), renames
    /// off, gitlinks compared by id, sorted by path.
    fn diff(&self, repo: &RepoInfo, base_tree: &str, head_tree: &str) -> Result<Arc<TreeDiff>>;
    /// The root tree of `commit`, which the caller has already checked is a
    /// commit object usable by the principal.
    fn commit_tree(&self, repo: &RepoInfo, commit: &str) -> Result<String>;
    /// Each blob's size (`None` if missing or not a blob).
    fn blob_sizes(&self, repo: &RepoInfo, oids: &[&str]) -> Result<Vec<Option<u64>>>;
    /// Each blob's content (`None` if missing).
    fn read_blobs(&self, repo: &RepoInfo, oids: &[&str]) -> Result<Vec<Option<Vec<u8>>>>;
}

/// [`RevisionDiff`] over the bare mirrors, with hardened git.
#[derive(Debug, Default)]
pub struct MirrorDiff {
    repos: Mutex<HashMap<PathBuf, GitRepo>>,
    cache: Mutex<HashMap<(HashAlgo, String, String), Arc<TreeDiff>>>,
}

fn is_hex_oid(s: &str, algo: HashAlgo) -> bool {
    s.len() == algo.hex_len() && s.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

impl MirrorDiff {
    /// An empty source.
    pub fn new() -> Self {
        Self::default()
    }

    fn repo(&self, info: &RepoInfo) -> Result<GitRepo> {
        let mut m = self.repos.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(r) = m.get(&info.mirror) {
            return Ok(r.clone());
        }
        let r = GitRepo::open(&info.mirror)?;
        ensure!(r.hash_algo() == info.algo, "mirror hash algo mismatch");
        m.insert(info.mirror.clone(), r.clone());
        Ok(r)
    }
}

/// Parse one `--raw -z` record's metadata, `:<old mode> <new mode> <old
/// id> <new id> <status>`, with its path. Strict: anything else is an
/// error, never a dropped row.
fn parse_record(meta: &[u8], path: Vec<u8>, algo: HashAlgo) -> Result<DiffEntry> {
    let meta = std::str::from_utf8(meta).context("diff-tree: non-UTF-8 record")?;
    let meta = meta
        .strip_prefix(':')
        .with_context(|| format!("diff-tree: bad record {meta:?}"))?;
    let f: Vec<&str> = meta.split(' ').collect();
    let [om, nm, oo, no, st] = f.as_slice() else {
        bail!("diff-tree: bad record {meta:?}");
    };
    let mode_ok = |m: &str| m.len() == 6 && m.bytes().all(|b| (b'0'..=b'7').contains(&b));
    ensure!(mode_ok(om) && mode_ok(nm), "diff-tree: bad modes {meta:?}");
    ensure!(
        is_hex_oid(oo, algo) && is_hex_oid(no, algo),
        "diff-tree: bad ids {meta:?}"
    );
    ensure!(!path.is_empty(), "diff-tree: empty path");
    let side = |m: &str, o: &str| {
        (m != "000000").then(|| Side {
            mode: m.to_string(),
            oid: o.to_string(),
        })
    };
    let (old, new) = (side(om, oo), side(nm, no));
    let status = match *st {
        "A" if old.is_none() && new.is_some() => b'A',
        "D" if old.is_some() && new.is_none() => b'D',
        "M" if old.is_some() && new.is_some() => b'M',
        "T" if old.is_some() && new.is_some() => b'T',
        _ => bail!("diff-tree: unexpected status {meta:?}"),
    };
    Ok(DiffEntry {
        path,
        status,
        old,
        new,
    })
}

/// Read `-z --raw` records from `r`, at most `cap` of them; `true` if more
/// followed.
pub fn parse_raw_z(r: impl Read, algo: HashAlgo, cap: usize) -> Result<(Vec<DiffEntry>, bool)> {
    let mut r = BufReader::new(r);
    let mut out = Vec::new();
    let mut meta = Vec::new();
    let mut path = Vec::new();
    loop {
        meta.clear();
        if r.read_until(0, &mut meta)? == 0 {
            return Ok((out, false));
        }
        ensure!(meta.pop() == Some(0), "diff-tree: truncated record");
        path.clear();
        r.read_until(0, &mut path)?;
        ensure!(path.pop() == Some(0), "diff-tree: truncated path");
        if out.len() == cap {
            return Ok((out, true));
        }
        out.push(parse_record(&meta, path.clone(), algo)?);
    }
}

impl RevisionDiff for MirrorDiff {
    fn diff(&self, info: &RepoInfo, base_tree: &str, head_tree: &str) -> Result<Arc<TreeDiff>> {
        ensure!(
            is_hex_oid(base_tree, info.algo) && is_hex_oid(head_tree, info.algo),
            "bad tree id"
        );
        let key = (info.algo, base_tree.to_string(), head_tree.to_string());
        if let Some(d) = self
            .cache
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(&key)
        {
            return Ok(d.clone());
        }
        let repo = self.repo(info)?;
        let mut cmd = repo.command();
        // Tree ids only, so there is never a combined merge diff; raw
        // output runs no diff driver, and none is allowed anyway.
        cmd.args([
            "diff-tree",
            "-r",
            "-z",
            "--raw",
            "--no-renames",
            "--no-abbrev",
            "--no-ext-diff",
            "--no-textconv",
            "--ignore-submodules=none",
            base_tree,
            head_tree,
        ])
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
        let mut child = cmd.spawn().context("spawn git diff-tree")?;
        let stdout = child.stdout.take().context("stdout")?;
        let parsed = parse_raw_z(stdout, info.algo, MAX_DIFF_ENTRIES);
        let (mut entries, truncated) = match parsed {
            Ok(x) => x,
            Err(e) => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(e);
            }
        };
        if truncated {
            let _ = child.kill();
            let _ = child.wait();
        } else {
            let st = child.wait()?;
            ensure!(st.success(), "git diff-tree failed ({st})");
        }
        entries.sort_by(|a, b| a.path.cmp(&b.path));
        ensure!(
            entries.windows(2).all(|w| w[0].path != w[1].path),
            "diff-tree: duplicate path"
        );
        let d = Arc::new(TreeDiff { entries, truncated });
        let mut c = self.cache.lock().unwrap_or_else(|e| e.into_inner());
        if c.len() >= DIFF_CACHE_ENTRIES {
            c.clear();
        }
        c.insert(key, d.clone());
        Ok(d)
    }

    fn commit_tree(&self, info: &RepoInfo, commit: &str) -> Result<String> {
        ensure!(is_hex_oid(commit, info.algo), "bad commit id");
        let repo = self.repo(info)?;
        let mut cmd = repo.command();
        cmd.args(["cat-file", "commit", commit])
            .stdout(Stdio::piped())
            .stderr(Stdio::null());
        let out = cmd.output().context("spawn git cat-file")?;
        ensure!(out.status.success(), "git cat-file commit failed");
        let first = out.stdout.split(|&b| b == b'\n').next().unwrap_or(&[]);
        let tree = std::str::from_utf8(first)
            .ok()
            .and_then(|l| l.strip_prefix("tree "))
            .context("commit has no tree line")?;
        ensure!(is_hex_oid(tree, info.algo), "bad tree line");
        Ok(tree.to_string())
    }

    fn blob_sizes(&self, info: &RepoInfo, oids: &[&str]) -> Result<Vec<Option<u64>>> {
        ensure!(oids.iter().all(|o| is_hex_oid(o, info.algo)), "bad blob id");
        if oids.is_empty() {
            return Ok(Vec::new());
        }
        let repo = self.repo(info)?;
        let mut cmd = repo.command();
        cmd.args([
            "cat-file",
            "--batch-check=%(objectname) %(objecttype) %(objectsize)",
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
        let mut child = cmd.spawn().context("spawn git cat-file")?;
        let mut stdin = child.stdin.take().context("stdin")?;
        let input: Vec<u8> = oids
            .iter()
            .flat_map(|o| format!("{o}\n").into_bytes())
            .collect();
        let writer = std::thread::spawn(move || stdin.write_all(&input));
        let out = child.wait_with_output()?;
        writer
            .join()
            .map_err(|_| anyhow::anyhow!("stdin writer panicked"))??;
        ensure!(out.status.success(), "git cat-file failed");
        let text = String::from_utf8(out.stdout).context("cat-file output")?;
        let lines: Vec<&str> = text.lines().collect();
        ensure!(lines.len() == oids.len(), "cat-file: short output");
        lines
            .iter()
            .zip(oids)
            .map(|(l, o)| {
                if l.ends_with(" missing") {
                    return Ok(None);
                }
                match l.split(' ').collect::<Vec<_>>().as_slice() {
                    [name, ty, size] if name == o => {
                        Ok((*ty == "blob").then(|| size.parse()).transpose()?)
                    }
                    _ => bail!("bad cat-file output {l:?}"),
                }
            })
            .collect()
    }

    fn read_blobs(&self, info: &RepoInfo, oids: &[&str]) -> Result<Vec<Option<Vec<u8>>>> {
        ensure!(oids.iter().all(|o| is_hex_oid(o, info.algo)), "bad blob id");
        if oids.is_empty() {
            return Ok(Vec::new());
        }
        let mut r = self.repo(info)?.blob_reader()?;
        oids.iter().map(|o| Ok(r.read(o)?)).collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const Z: &str = "0000000000000000000000000000000000000000";
    const X: &str = "1111111111111111111111111111111111111111";
    const Y: &str = "2222222222222222222222222222222222222222";

    fn raw(recs: &[(&str, &[u8])]) -> Vec<u8> {
        let mut v = Vec::new();
        for (m, p) in recs {
            v.extend_from_slice(m.as_bytes());
            v.push(0);
            v.extend_from_slice(p);
            v.push(0);
        }
        v
    }

    #[test]
    fn parses_every_status_strictly() {
        let a = format!(":000000 100644 {Z} {X} A");
        let d = format!(":100644 000000 {X} {Z} D");
        let m = format!(":100644 100755 {X} {Y} M");
        let t = format!(":100644 120000 {X} {Y} T");
        let input = raw(&[(&a, b"a"), (&d, b"b\xff"), (&m, b"c d"), (&t, b"e\tf")]);
        let (e, more) = parse_raw_z(&input[..], HashAlgo::Sha1, 10).unwrap();
        assert!(!more);
        assert_eq!(e.len(), 4);
        assert_eq!(e[0].status, b'A');
        assert!(e[0].old.is_none());
        assert_eq!(e[1].path, b"b\xff");
        assert!(e[1].new.is_none());
        assert_eq!(e[2].old.as_ref().unwrap().mode, "100644");
        assert_eq!(e[2].new.as_ref().unwrap().oid, Y);
        assert_eq!(e[3].status, b'T');
        assert_eq!(e[3].path, b"e\tf");
        let (e, more) = parse_raw_z(&input[..], HashAlgo::Sha1, 2).unwrap();
        assert!(more);
        assert_eq!(e.len(), 2);
        for bad in [
            format!(":100644 100644 {X} {Y} R100"),
            format!(":100644 100644 {X} {Y} X"),
            format!(":000000 100644 {Z} {X} M"),
            format!("100644 100644 {X} {Y} M"),
            format!(":100644 100644 {} {Y} M", &X[..7]),
        ] {
            assert!(parse_raw_z(&raw(&[(&bad, b"p")])[..], HashAlgo::Sha1, 10).is_err());
        }
        // A record without its path is an error, never a short answer.
        let mut cut = raw(&[(&a, b"a")]);
        cut.truncate(a.len() + 2);
        assert!(parse_raw_z(&cut[..], HashAlgo::Sha1, 10).is_err());
    }
}
