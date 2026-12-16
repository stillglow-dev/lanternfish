//! Trees and blobs outside today's catalog (design §5.4).
//!
//! The spike catalog holds only indexed (searchable) files, so "not in the
//! catalog" is not "does not exist": binary, oversized, LFS-pointer,
//! symlink and submodule entries are path-only. [`TreeSource`] lists a
//! visible ref's pinned root tree from the bare mirror instead, through the
//! hardened `lanternfish_core::git` helpers only, and reads blobs and
//! commit ancestry there too.
//!
//! **Only object ids reach git argv** (tree, blob and commit hex that the
//! caller canonicalized or the snapshot pinned), never a caller's path or
//! ref string, and never `rev:path` syntax.
//!
//! **Verdicts are cache-independent.** A listing is classified as a whole
//! on first use, keyed by `(hash algo, tree OID, rules fingerprint)`.
//! Every entry's verdict is a function of the tree's content (plus the catalog, itself a function
//! of the content for a fixed builder): the snapshot's `SkipRules` with an
//! 8 KiB probe where metadata does not settle it, skipped when the catalog
//! already holds the file, under a fixed per-tree probe cap
//! ([`PROBE_CAP`]) rather than the request's budget. Entries past the cap
//! are deterministically `unclassified`. So the answer for a tree OID is
//! the same whether or not another principal listed it first.
//!
//! **Merge-list item:** the catalog should record path-only entries with
//! their verdict; this module then becomes a catalog view and the mirror
//! reads go away.

use std::collections::HashMap;
use std::fmt;
use std::io::Write;
use std::path::PathBuf;
use std::process::Stdio;
use std::sync::{Arc, Mutex};

use anyhow::{Context, Result, bail, ensure};
use lanternfish_core::git::{GitRepo, TreeEntry};
use lanternfish_core::{EntryMode, HashAlgo, SkipReason, SkipRules, Verdict};

use crate::snapshot::RepoInfo;

/// Content probes per tree listing [T]. Entries that need one past this
/// cap are `unclassified` (counted in `skipped[]`, never dropped).
pub const PROBE_CAP: usize = 4096;

/// Most cached listings before the cache is cleared [T].
const LISTING_CACHE_ENTRIES: usize = 256;

/// What a tree entry is.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum ItemKind {
    /// A regular or executable file.
    File,
    /// A directory.
    Dir,
    /// A symlink (path only, D16).
    Symlink,
    /// A gitlink (not followed, D16).
    Submodule,
    /// Any other mode.
    Other,
}

impl ItemKind {
    /// Wire name.
    pub fn as_str(self) -> &'static str {
        match self {
            ItemKind::File => "file",
            ItemKind::Dir => "dir",
            ItemKind::Symlink => "symlink",
            ItemKind::Submodule => "submodule",
            ItemKind::Other => "other",
        }
    }
}

/// Whether an entry's content is searchable.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ItemVerdict {
    /// Content-searchable (or a directory: not applicable).
    Searchable,
    /// Path only; the wire reason (`file_too_large`, `binary`,
    /// `lfs_pointer`, `symlink`, `submodule`, `unsupported_mode`,
    /// `unclassified`).
    PathOnly(&'static str),
}

impl ItemVerdict {
    /// The reason, if path-only.
    pub fn reason(self) -> Option<&'static str> {
        match self {
            ItemVerdict::Searchable => None,
            ItemVerdict::PathOnly(r) => Some(r),
        }
    }
}

/// The wire name of a skip reason (`too_large` is `file_too_large` in the
/// frozen `skipped[]` set; `excluded`, a `never_index_content` glob, is
/// `excluded_by_config`: the wire never names the pattern).
pub fn reason_name(r: SkipReason) -> &'static str {
    match r {
        SkipReason::TooLarge => "file_too_large",
        SkipReason::Excluded => "excluded_by_config",
        other => other.as_str(),
    }
}

/// The verdict of a fully classified entry.
pub fn verdict_of(v: Verdict) -> ItemVerdict {
    match v.reason() {
        None => ItemVerdict::Searchable,
        Some(r) => ItemVerdict::PathOnly(reason_name(r)),
    }
}

/// One entry of a recursive listing.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TreeItem {
    /// Path from the root, UTF-8, `/`-separated.
    pub path: String,
    /// Kind.
    pub kind: ItemKind,
    /// Object id (blob, tree, or the gitlink's commit).
    pub oid: String,
    /// Blob size; `None` for trees and gitlinks.
    pub size: Option<u64>,
    /// Searchable or why not.
    pub verdict: ItemVerdict,
}

/// A whole tree, classified. Items are sorted by path, bytewise.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TreeListing {
    /// Every entry with a UTF-8 path, directories included.
    pub items: Vec<TreeItem>,
    /// Entries (any kind) whose path is not UTF-8, as raw bytes. They
    /// cannot be named in JSON, so tools count them in `skipped[]`.
    pub non_utf8: Vec<Vec<u8>>,
    /// The same entries with their kind and object id, sorted: enough to
    /// tell whether one holds a given object (`where_else`) without naming
    /// it.
    pub non_utf8_ids: Vec<(Vec<u8>, ItemKind, String)>,
    /// R107: the regular and executable files among them, `(oid, size)`
    /// sorted: their content is never indexed, so `search_code` reads
    /// them to tell whether one would match (never naming it).
    pub non_utf8_blobs: Vec<(String, Option<u64>)>,
}

impl TreeListing {
    /// The item at exactly `path`.
    pub fn get(&self, path: &str) -> Option<&TreeItem> {
        self.items
            .binary_search_by(|i| i.path.as_bytes().cmp(path.as_bytes()))
            .ok()
            .map(|i| &self.items[i])
    }
}

/// Where trees, blobs and ancestry come from (design §5.1).
pub trait TreeSource: Send + Sync + fmt::Debug {
    /// The classified listing of the tree `tree` in `repo`, under `rules`
    /// (the snapshot's own, [`crate::snapshot::IndexSnapshot::content_rules`]).
    /// `indexed(path)` says whether the snapshot's catalog holds that
    /// path's content (then no probe is needed). Implementations cache by
    /// `(algo, tree, rules fingerprint)`.
    fn list(
        &self,
        repo: &RepoInfo,
        tree: &str,
        rules: &SkipRules,
        indexed: &dyn Fn(&str) -> bool,
    ) -> Result<Arc<TreeListing>>;
    /// A blob by id (`None` if missing).
    fn read_blob(&self, repo: &RepoInfo, oid: &str) -> Result<Option<Vec<u8>>>;
    /// For each of `tips` (commits of visible refs of `repo`), whether
    /// `commit` is an ancestor of (or equal to) it. An id that is not a
    /// commit object in the mirror (absent, or a tag, tree or blob: never
    /// peeled) answers `false` for every tip. Object existence is never a
    /// visibility criterion (§4.3), so implementations do the same work per
    /// tip whether or not `commit` exists: the cost must not tell "exists
    /// only through hidden refs" from "absent". A git failure is an error,
    /// never `false`.
    fn contains(&self, repo: &RepoInfo, commit: &str, tips: &[&str]) -> Result<Vec<bool>>;
}

/// [`TreeSource`] over the bare mirrors, with hardened git.
#[derive(Debug, Default)]
pub struct MirrorTrees {
    repos: Mutex<HashMap<PathBuf, GitRepo>>,
    listings: Mutex<HashMap<(HashAlgo, String, String), Arc<TreeListing>>>,
}

fn is_hex_oid(s: &str, algo: HashAlgo) -> bool {
    s.len() == algo.hex_len() && s.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

fn kind_of(mode: EntryMode) -> ItemKind {
    match mode {
        EntryMode::Regular | EntryMode::Executable => ItemKind::File,
        EntryMode::Tree => ItemKind::Dir,
        EntryMode::Symlink => ItemKind::Symlink,
        EntryMode::Gitlink => ItemKind::Submodule,
        EntryMode::Other(_) => ItemKind::Other,
    }
}

impl MirrorTrees {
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

    fn classify(
        repo: &GitRepo,
        entries: Vec<TreeEntry>,
        rules: &SkipRules,
        indexed: &dyn Fn(&str) -> bool,
    ) -> Result<TreeListing> {
        let mut out = TreeListing::default();
        let mut probes = 0usize;
        let mut reader = None;
        for e in entries {
            let Ok(path) = String::from_utf8(e.path.clone()) else {
                if matches!(e.mode, EntryMode::Regular | EntryMode::Executable) {
                    out.non_utf8_blobs.push((e.oid.clone(), e.size));
                }
                out.non_utf8_ids
                    .push((e.path.clone(), kind_of(e.mode), e.oid.clone()));
                out.non_utf8.push(e.path);
                continue;
            };
            let kind = kind_of(e.mode);
            let verdict = if kind == ItemKind::Dir {
                ItemVerdict::Searchable
            } else {
                match rules.pre_classify(e.mode, e.size.unwrap_or(0), &e.path) {
                    Some(v) => verdict_of(v),
                    None if indexed(&path) => ItemVerdict::Searchable,
                    None if probes >= PROBE_CAP => ItemVerdict::PathOnly("unclassified"),
                    None => {
                        probes += 1;
                        if reader.is_none() {
                            reader = Some(repo.blob_reader()?);
                        }
                        let r = reader.as_mut().expect("reader");
                        // The prefix classification needs, never the
                        // whole blob (review LOW: up to the cap, 16 MiB,
                        // per probe before).
                        let (size, prefix) = r
                            .read_prefix(&e.oid, rules.content_probe_len())?
                            .with_context(|| format!("blob {} missing", e.oid))?;
                        verdict_of(rules.classify(e.mode, e.size.unwrap_or(size), &e.path, &prefix))
                    }
                }
            };
            out.items.push(TreeItem {
                path,
                kind,
                oid: e.oid,
                size: if kind == ItemKind::Dir { None } else { e.size },
                verdict,
            });
        }
        out.items
            .sort_by(|a, b| a.path.as_bytes().cmp(b.path.as_bytes()));
        out.non_utf8.sort();
        out.non_utf8_ids.sort();
        out.non_utf8_blobs.sort();
        Ok(out)
    }
}

impl TreeSource for MirrorTrees {
    fn list(
        &self,
        info: &RepoInfo,
        tree: &str,
        rules: &SkipRules,
        indexed: &dyn Fn(&str) -> bool,
    ) -> Result<Arc<TreeListing>> {
        ensure!(is_hex_oid(tree, info.algo), "bad tree id");
        let key = (info.algo, tree.to_string(), rules.fingerprint());
        if let Some(l) = self
            .listings
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(&key)
        {
            return Ok(l.clone());
        }
        let repo = self.repo(info)?;
        let listing = Arc::new(Self::classify(
            &repo,
            repo.ls_tree_with_trees(tree)?,
            rules,
            indexed,
        )?);
        let mut c = self.listings.lock().unwrap_or_else(|e| e.into_inner());
        if c.len() >= LISTING_CACHE_ENTRIES {
            c.clear();
        }
        c.insert(key, listing.clone());
        Ok(listing)
    }

    fn read_blob(&self, info: &RepoInfo, oid: &str) -> Result<Option<Vec<u8>>> {
        ensure!(is_hex_oid(oid, info.algo), "bad blob id");
        Ok(self.repo(info)?.blob_reader()?.read(oid)?)
    }

    fn contains(&self, info: &RepoInfo, commit: &str, tips: &[&str]) -> Result<Vec<bool>> {
        ensure!(
            is_hex_oid(commit, info.algo) && tips.iter().all(|t| is_hex_oid(t, info.algo)),
            "bad commit id"
        );
        let repo = self.repo(info)?;
        let is_commit = object_is_commit(&repo, commit)?;
        let mut out = Vec::with_capacity(tips.len());
        for tip in tips {
            // One `merge-base` per tip either way (§4.3): for a non-commit
            // id the probe is `tip` against itself, whose answer is
            // discarded, so the spawn count does not depend on existence.
            let probe = if is_commit { commit } else { tip };
            let r = is_ancestor(&repo, probe, tip)?;
            out.push(is_commit && r);
        }
        Ok(out)
    }
}

/// Whether `oid` itself (not peeled) is a commit object in `repo`.
fn object_is_commit(repo: &GitRepo, oid: &str) -> Result<bool> {
    let mut cmd = repo.command();
    cmd.args(["cat-file", "--batch-check=%(objectname) %(objecttype)"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    let mut child = cmd.spawn().context("spawn git cat-file")?;
    {
        let mut stdin = child.stdin.take().context("stdin")?;
        // The bare id: `^{commit}` would peel an annotated tag object and
        // let a hidden tag's existence answer like its commit's.
        writeln!(stdin, "{oid}")?;
    }
    let out = child.wait_with_output()?;
    ensure!(out.status.success(), "git cat-file failed");
    let line = String::from_utf8_lossy(&out.stdout);
    let line = line.trim_end();
    if line.ends_with(" missing") {
        return Ok(false);
    }
    match line.split_once(' ') {
        Some((name, ty)) => Ok(name == oid && ty == "commit"),
        None => bail!("bad cat-file output"),
    }
}

/// Whether `commit` is an ancestor of (or equal to) `tip`; both are commits.
fn is_ancestor(repo: &GitRepo, commit: &str, tip: &str) -> Result<bool> {
    let mut cmd = repo.command();
    cmd.args(["merge-base", "--is-ancestor", commit, tip])
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    let st = cmd.status().context("spawn git merge-base")?;
    match st.code() {
        Some(0) => Ok(true),
        Some(1) => Ok(false),
        // 128 and signals are failures, never "not contained": that would
        // be a silent false negative.
        _ => bail!("git merge-base failed ({st})"),
    }
}
