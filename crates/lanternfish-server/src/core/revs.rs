//! Revisions and tree diffs on [`Ctx`] (design §4.3, §17.5).
//!
//! A [`Revision`] is minted only by [`Ctx::resolve_revision`], after the
//! §4.3 usability check against **this request's** view, and is bound to
//! the ctx that minted it. A [`RevDiff`] is minted only from two such
//! revisions, and blobs are read only as sides of its entries. So nothing
//! here can read a tree or blob the principal cannot reach from a visible
//! ref of the repo.

use std::sync::Arc;

use super::{Ctx, RepoHandle};
use crate::admission::CancelToken;
use crate::canon;
use crate::diff::TreeDiff;
use crate::error::{ErrorCode, ToolError};

/// A usable commit of a visible repo (§4.3): a visible ref's pinned tip,
/// or a commit reachable from one of the same repo.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Revision {
    ctx: u64,
    repo: u32,
    commit: String,
    tree: String,
    ref_name: Option<String>,
}

impl Revision {
    /// The commit id.
    pub fn commit(&self) -> &str {
        &self.commit
    }

    /// The full ref name when the argument named a visible ref.
    pub fn ref_name(&self) -> Option<&str> {
        self.ref_name.as_deref()
    }
}

/// The diff of two [`Revision`]s of one repo.
#[derive(Debug, Clone)]
pub struct RevDiff {
    ctx: u64,
    repo: u32,
    diff: Arc<TreeDiff>,
}

impl RevDiff {
    /// The diff.
    pub fn diff(&self) -> &TreeDiff {
        &self.diff
    }
}

/// The uniform answer for an unusable commit id: absent, a tag, tree or
/// blob id, a commit only hidden refs hold, and one that exists only
/// through a fork's shared objects are indistinguishable (§4.3, §4.5).
fn unknown_commit(repo: &str, commit: &str) -> ToolError {
    ToolError::new(ErrorCode::UnknownCommit)
        .detail(format!("no usable commit {commit} in {repo}"))
        .hint(
            "a commit must be a visible ref's tip or reachable from one; list_refs shows the refs",
        )
}

/// The error for a commit the caller can see whose object was not read.
fn unread_commit(e: &anyhow::Error, commit: &str) -> ToolError {
    if crate::diff::stopped_by_limit(e) {
        return ToolError::new(ErrorCode::UnknownCommit)
            .detail(format!("commit {commit} is too large to read here"))
            .hint("read it in a clone");
    }
    crate::oplog::internal_at("revs.commit_tree", "mirror_read")
}

/// Is `s` spelled as a full commit id (any algorithm)? Such a spelling is
/// always a commit, never a ref name.
pub fn looks_like_commit(s: &str) -> bool {
    matches!(s.len(), 40 | 64) && s.bytes().all(|b| b.is_ascii_hexdigit())
}

impl Ctx {
    /// Resolve a revision argument of `repo`: a full commit id (§4.3) or a
    /// ref (§4.2). A commit is usable only if it is a visible tip or an
    /// ancestor of one **of this repo**; it is never peeled, and its
    /// existence elsewhere (hidden refs, a fork's shared objects) is never
    /// a criterion. The reachability check is one [`TreeSource::contains`]
    /// call over the visible tips, whatever the id.
    ///
    /// [`TreeSource::contains`]: crate::trees::TreeSource::contains
    pub fn resolve_revision(&self, repo: &RepoHandle, arg: &str) -> Result<Revision, ToolError> {
        let info = &self.snap.repos()[repo.id as usize];
        if !looks_like_commit(arg) {
            let h = self.resolve_ref(repo, arg)?;
            let r = &self.snap.refs()[h.id() as usize];
            return Ok(Revision {
                ctx: self.nonce,
                repo: repo.id,
                commit: r.commit.clone(),
                tree: r.root_tree.clone(),
                ref_name: Some(r.name.clone()),
            });
        }
        let commit = canon::commit_id(arg)?;
        if commit.len() != info.algo.hex_len() {
            return Err(ToolError::new(ErrorCode::InvalidCommit).detail(format!(
                "this repo's commit ids are {} hex characters",
                info.algo.hex_len()
            )));
        }
        let refs = self.visible_refs(repo);
        let tip = refs
            .iter()
            .map(|h| &self.snap.refs()[h.id() as usize])
            .find(|r| r.commit == commit);
        if let Some(r) = tip {
            return Ok(Revision {
                ctx: self.nonce,
                repo: repo.id,
                commit,
                tree: r.root_tree.clone(),
                ref_name: None,
            });
        }
        let reach = self.refs_containing(&refs, &commit, &CancelToken::new())?;
        if !reach.contains(&Some(true)) {
            // The same for every id the walk did not come to.
            return Err(if reach.contains(&None) {
                ToolError::new(ErrorCode::UnknownCommit)
                    .detail(format!(
                        "{commit} was not found in {} before the walk of its history was \
                         stopped; it may be there",
                        info.id
                    ))
                    .hint("name a ref, or a commit that is a visible ref's tip")
            } else {
                unknown_commit(&info.id, &commit)
            });
        }
        let tree = self
            .diff
            .commit_tree(info, &commit)
            .map_err(|e| unread_commit(&e, &commit))?;
        Ok(Revision {
            ctx: self.nonce,
            repo: repo.id,
            commit,
            tree,
            ref_name: None,
        })
    }

    /// The [`Revision`] of a commit the history walker proved usable
    /// (`HistoryWalker::usable_commit`, or a parent of one from
    /// `commit_meta`; S4's `read_commit`): the same §4.3(b) rule as
    /// [`Self::resolve_revision`], checked by the walker (never peeled,
    /// ancestry from this request's visible tips). `w` must be the walker
    /// that made the proof, over this repo's mirror.
    pub fn history_revision(
        &self,
        repo: &RepoHandle,
        w: &lanternfish_core::git::history::HistoryWalker,
        u: &lanternfish_core::git::history::Usable,
    ) -> Result<Revision, ToolError> {
        if !u.same_walker(w) {
            return Err(crate::oplog::internal_at("revs.history", "invariant"));
        }
        let info = &self.snap.repos()[repo.id as usize];
        let tree = self
            .diff
            .commit_tree(info, u.id().as_str())
            .map_err(|e| unread_commit(&e, u.id().as_str()))?;
        Ok(Revision {
            ctx: self.nonce,
            repo: repo.id,
            commit: u.id().as_str().to_owned(),
            tree,
            ref_name: None,
        })
    }

    /// The empty tree of `repo`'s hash, as a base [`Revision`]: what a root
    /// commit is compared against (design history §3.1). Its `commit` is
    /// the empty tree's id. Never reachable from a tool argument:
    /// `compare_revisions` answers `unknown_commit` for that id, as for any
    /// id that is not a usable commit.
    pub fn empty_tree_revision(&self, repo: &RepoHandle) -> Revision {
        let info = &self.snap.repos()[repo.id as usize];
        let tree = lanternfish_core::git::history::empty_tree(info.algo).to_owned();
        Revision {
            ctx: self.nonce,
            repo: repo.id,
            commit: tree.clone(),
            tree,
            ref_name: None,
        }
    }

    fn own_rev(&self, r: &Revision) -> Result<(), ToolError> {
        if r.ctx == self.nonce {
            Ok(())
        } else {
            Err(crate::oplog::internal_at("revs.own", "invariant"))
        }
    }

    /// The changes from `base` to `head` (one repo, both minted by this
    /// ctx).
    pub fn tree_diff(&self, base: &Revision, head: &Revision) -> Result<RevDiff, ToolError> {
        self.own_rev(base)?;
        self.own_rev(head)?;
        if base.repo != head.repo {
            return Err(crate::oplog::internal_at("revs.diff", "invariant"));
        }
        let info = &self.snap.repos()[base.repo as usize];
        let diff = self
            .diff
            .diff(info, &base.tree, &head.tree)
            .map_err(|_| crate::oplog::internal_at("revs.diff", "mirror_read"))?;
        Ok(RevDiff {
            ctx: self.nonce,
            repo: base.repo,
            diff,
        })
    }

    fn side_ids<'d>(d: &'d RevDiff, sides: &[(usize, bool)]) -> Result<Vec<&'d str>, ToolError> {
        sides
            .iter()
            .map(|&(i, new)| {
                let e = d
                    .diff
                    .entries
                    .get(i)
                    .ok_or_else(|| crate::oplog::internal_at("revs.sides", "invariant"))?;
                let s = if new { &e.new } else { &e.old };
                s.as_ref()
                    .map(|s| s.oid.as_str())
                    .ok_or_else(|| crate::oplog::internal_at("revs.sides", "invariant"))
            })
            .collect()
    }

    /// Sizes of entry sides of `d`: `(entry index, new side?)`. `None`
    /// when the side's object is not a blob.
    pub fn side_sizes(
        &self,
        d: &RevDiff,
        sides: &[(usize, bool)],
    ) -> Result<Vec<Option<u64>>, ToolError> {
        if d.ctx != self.nonce {
            return Err(crate::oplog::internal_at("revs.sides", "invariant"));
        }
        let ids = Self::side_ids(d, sides)?;
        let got = self
            .diff
            .blob_sizes(&self.snap.repos()[d.repo as usize], &ids)
            .map_err(|_| crate::oplog::internal_at("revs.blob_sizes", "mirror_read"))?;
        if got.len() != ids.len() {
            return Err(crate::oplog::internal_at("revs.sides", "mirror_read"));
        }
        Ok(got)
    }

    /// Contents of entry sides of `d`, as [`Ctx::side_sizes`]. A missing
    /// blob is `internal` (the trees are in the mirror, so are their
    /// blobs). `None`: git's memory or time limit stopped the read.
    pub fn side_contents(
        &self,
        d: &RevDiff,
        sides: &[(usize, bool)],
    ) -> Result<Option<Vec<Vec<u8>>>, ToolError> {
        if d.ctx != self.nonce {
            return Err(crate::oplog::internal_at("revs.sides", "invariant"));
        }
        let ids = Self::side_ids(d, sides)?;
        let read = self
            .diff
            .read_blobs(&self.snap.repos()[d.repo as usize], &ids);
        let got = match read {
            Ok(got) => got,
            Err(e) if crate::diff::stopped_by_limit(&e) => return Ok(None),
            Err(_) => return Err(crate::oplog::internal_at("revs.read_blobs", "mirror_read")),
        };
        if got.len() != ids.len() {
            return Err(crate::oplog::internal_at("revs.sides", "mirror_read"));
        }
        got.into_iter()
            .map(|b| b.ok_or_else(|| crate::oplog::internal_at("revs.read_blobs", "mirror_read")))
            .collect::<Result<_, _>>()
            .map(Some)
    }
}
