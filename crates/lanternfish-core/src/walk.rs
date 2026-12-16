//! Enumerating occurrences from a manifest (strategy principle 5).
//!
//! An occurrence is `(repo, ref, path, blob)`. [`walk_manifest`] visits every
//! occurrence of every pinned ref, applies the [`SkipRules`] it is handed exactly
//! once per decision, and hands content to the visitor **once per unique
//! indexable blob** (at its first `Index` occurrence in walk order). The
//! verdict is per occurrence: a blob may be `Index` at one path and
//! path-only at another (D42 globs, design `content-rules.md` §6.1); only
//! its content verdict is cached per blob.
//! Oracles and engines both build on it, so they agree on the occurrence set
//! and the skip verdicts by construction.

use std::collections::{BTreeMap, HashMap};

use crate::blob::BlobKey;
use crate::error::{Error, Result};
use crate::git::{GitRepo, TreeEntry};
use crate::manifest::{Manifest, RefEntry, RepoEntry};
use crate::skip::{EntryMode, SkipReason, SkipRules, Verdict};

/// One (repo, ref, path, blob) occurrence.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Occurrence {
    /// `RepoEntry::repo_id`.
    pub repo_id: String,
    /// Full ref name.
    pub ref_name: String,
    /// Path as UTF-8 (lossy only when the verdict is `Skip(NonUtf8Path)`).
    pub path: String,
    /// Tree-entry mode.
    pub mode: EntryMode,
    /// Blob key; for gitlinks, the submodule commit id under the same algo.
    pub blob: BlobKey,
    /// Blob size (0 for gitlinks).
    pub size: u64,
}

/// What the visitor receives for each occurrence.
#[derive(Debug)]
pub struct WalkItem<'a> {
    /// The occurrence.
    pub occ: &'a Occurrence,
    /// The raw path bytes (`occ.path` is lossy for non-UTF-8 paths).
    pub raw_path: &'a [u8],
    /// Skip-rule verdict for this occurrence.
    pub verdict: Verdict,
    /// Blob content: `Some` exactly once per unique blob with an `Index`
    /// verdict (on its first such occurrence in walk order), else `None`.
    pub content: Option<&'a [u8]>,
}

/// Counts from a walk.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct WalkStats {
    /// Repos walked.
    pub repos: u64,
    /// Refs walked.
    pub refs: u64,
    /// Occurrences visited.
    pub occurrences: u64,
    /// Occurrences with an `Index` verdict.
    pub indexed_occurrences: u64,
    /// Unique indexable blobs (content handed out).
    pub unique_blobs: u64,
    /// Bytes of those blobs.
    pub content_bytes: u64,
    /// Non-indexed occurrences by reason.
    pub skipped: BTreeMap<SkipReason, u64>,
}

/// Build the occurrence for a tree entry of `repo`/`rf`.
pub fn occurrence(repo: &RepoEntry, rf: &RefEntry, e: &TreeEntry) -> Result<Occurrence> {
    Ok(Occurrence {
        repo_id: repo.repo_id.clone(),
        ref_name: rf.name.clone(),
        path: String::from_utf8_lossy(&e.path).into_owned(),
        mode: e.mode,
        blob: BlobKey::new(repo.hash_algo, &e.oid)?,
        size: e.size.unwrap_or(0),
    })
}

/// List the occurrences of one pinned ref (no content read, no verdicts).
pub fn ref_occurrences(git: &GitRepo, repo: &RepoEntry, rf: &RefEntry) -> Result<Vec<Occurrence>> {
    git.ls_tree(&rf.root_tree)?
        .iter()
        .map(|e| occurrence(repo, rf, e))
        .collect()
}

/// What [`walk_manifest_with_trees`] reports, in walk order.
#[derive(Debug)]
pub enum WalkEvent<'a> {
    /// A ref starts; its entries follow.
    Ref {
        /// The repo.
        repo: &'a RepoEntry,
        /// The ref (its `root_tree` is the root of everything that follows).
        rf: &'a RefEntry,
    },
    /// A subtree of the current ref, listed just before its contents.
    Tree {
        /// Raw path bytes of the subtree, relative to the root tree.
        path: &'a [u8],
        /// The subtree's object id (hex, under the repo's hash algorithm).
        oid: &'a str,
    },
    /// An occurrence, exactly as [`walk_manifest`] reports it.
    Entry(WalkItem<'a>),
}

/// Visit every occurrence in `manifest`, in manifest order (repos, then refs
/// as listed, then git tree order). See the module docs for the content
/// contract. Stops at the first visitor error.
pub fn walk_manifest<F>(manifest: &Manifest, rules: &SkipRules, mut visit: F) -> Result<WalkStats>
where
    F: FnMut(WalkItem<'_>) -> anyhow::Result<()>,
{
    walk(manifest, rules, false, |ev| match ev {
        WalkEvent::Entry(item) => visit(item),
        WalkEvent::Ref { .. } | WalkEvent::Tree { .. } => Ok(()),
    })
}

/// [`walk_manifest`] that also reports where each ref starts and every
/// subtree it lists (`git ls-tree -t`). The [`WalkEvent::Entry`] items, their
/// order, verdicts and content, and the returned stats are exactly those of
/// [`walk_manifest`]: subtrees are not occurrences.
pub fn walk_manifest_with_trees<F>(
    manifest: &Manifest,
    rules: &SkipRules,
    visit: F,
) -> Result<WalkStats>
where
    F: FnMut(WalkEvent<'_>) -> anyhow::Result<()>,
{
    walk(manifest, rules, true, visit)
}

fn walk<F>(manifest: &Manifest, rules: &SkipRules, trees: bool, mut visit: F) -> Result<WalkStats>
where
    F: FnMut(WalkEvent<'_>) -> anyhow::Result<()>,
{
    let visitor = |e: anyhow::Error| Error::Invalid(format!("visitor: {e:#}"));
    let mut stats = WalkStats::default();
    // Content-dependent part of the verdict, per unique blob.
    let mut content_verdict: HashMap<BlobKey, Verdict> = HashMap::new();
    for repo in &manifest.repos {
        let git = GitRepo::open(&repo.mirror_path)?;
        if git.hash_algo() != repo.hash_algo {
            return Err(Error::Invalid(format!(
                "{}: manifest says {}, mirror is {}",
                repo.repo_id,
                repo.hash_algo,
                git.hash_algo()
            )));
        }
        let mut reader = git.blob_reader()?;
        stats.repos += 1;
        for rf in &repo.refs {
            stats.refs += 1;
            let entries = if trees {
                visit(WalkEvent::Ref { repo, rf }).map_err(visitor)?;
                git.ls_tree_with_trees(&rf.root_tree)?
            } else {
                git.ls_tree(&rf.root_tree)?
            };
            for e in entries {
                if e.mode == EntryMode::Tree {
                    if trees {
                        visit(WalkEvent::Tree {
                            path: &e.path,
                            oid: &e.oid,
                        })
                        .map_err(visitor)?;
                    }
                    continue;
                }
                let occ = occurrence(repo, rf, &e)?;
                stats.occurrences += 1;
                let mut fresh: Option<Vec<u8>> = None;
                let verdict = match rules.pre_classify(occ.mode, occ.size, &e.path) {
                    Some(v) => v,
                    None => match content_verdict.get(&occ.blob) {
                        Some(v) => *v,
                        None => {
                            let data = reader.read_key(&occ.blob)?.ok_or_else(|| {
                                Error::Git(format!("{}: missing blob {}", repo.repo_id, occ.blob))
                            })?;
                            // Mode, path and size passed: the rest is the content's.
                            let v = rules.content_verdict(occ.size, &data);
                            content_verdict.insert(occ.blob.clone(), v);
                            if v.is_indexed() {
                                stats.unique_blobs += 1;
                                stats.content_bytes += data.len() as u64;
                                fresh = Some(data);
                            }
                            v
                        }
                    },
                };
                match verdict.reason() {
                    None => stats.indexed_occurrences += 1,
                    Some(r) => *stats.skipped.entry(r).or_default() += 1,
                }
                visit(WalkEvent::Entry(WalkItem {
                    occ: &occ,
                    raw_path: &e.path,
                    verdict,
                    content: fresh.as_deref(),
                }))
                .map_err(visitor)?;
            }
        }
    }
    Ok(stats)
}
