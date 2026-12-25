//! What the history tools (`crate::history`, design history §7.3) read
//! from a [`Ctx`]: a visible ref's mirror, the repo's visible tip set, and
//! the content-rule verdict of a file's two sides in one commit (H4).
//!
//! Nothing here names a ref to git or reads the live mirror's refs: the
//! tips are the pinned snapshot's, filtered by this request's view (H1).

use std::path::PathBuf;

use lanternfish_core::EntryMode;
use lanternfish_core::git::TreeEntry;
use lanternfish_core::git::history::empty_tree;

use super::files::not_text;
use super::{Ctx, RepoHandle};
use crate::error::{ErrorCode, ToolError};
use crate::visibility::RefHandle;

/// The reason a commit's sides were not judged: a path the tree diff does
/// not hold (a diff over its entry cap, or a range git reported at a path
/// the commit did not change). Fixed text; nothing is served for it.
pub const NOT_CHECKED: &str = "not_checked";

impl Ctx {
    /// The bare mirror of a visible ref's repo. The history walker opens
    /// it; nothing else about it reaches an answer.
    pub fn history_mirror(&self, rf: &RefHandle) -> Result<PathBuf, ToolError> {
        if !self.view.contains(rf.id()) {
            return Err(crate::oplog::internal_at("hist.mirror", "invariant"));
        }
        let r = &self.snap.refs()[rf.id() as usize];
        Ok(self.snap.repos()[r.repo as usize].mirror.clone())
    }

    /// The bare mirror of a visible repo (one the caller sees a ref of),
    /// for a history call that starts from a commit id (S4) rather than a
    /// ref.
    pub fn history_repo_mirror(&self, repo: &RepoHandle) -> Result<PathBuf, ToolError> {
        let Some(rf) = self.visible_refs(repo).into_iter().next() else {
            return Err(crate::oplog::internal_at("hist.mirror", "invariant"));
        };
        self.history_mirror(&rf)
    }

    /// The content of `path` at a commit the history walker proved usable
    /// (S4: a commit id in `ref`), judged exactly as `read_file` judges a
    /// ref's file, with the same errors (H4): `entry` is the walker's
    /// `ls-tree` entry at that path, `None` when there is none. Nothing
    /// here reads the index: the snapshot's catalog holds the ref tips'
    /// content only, so the verdict always comes from the rules over the
    /// mirror's bytes (`pre_classify` on mode, size and path, then
    /// `classify` on the content), never from a tip's catalog.
    pub fn history_commit_file(
        &self,
        repo: &RepoHandle,
        entry: Option<TreeEntry>,
        path: &str,
        at: &str,
    ) -> Result<Vec<u8>, ToolError> {
        let info = &self.snap.repos()[repo.id as usize];
        let Some(e) = entry.filter(|e| e.path == path.as_bytes()) else {
            return Err(ToolError::new(ErrorCode::UnknownPath)
                .detail(format!("no file {path:?} at {}@{at}", info.id))
                .hint("glob or list_tree show the paths of this ref"));
        };
        match e.mode {
            EntryMode::Tree => {
                return Err(ToolError::new(ErrorCode::NotAFile)
                    .detail(format!("{path:?} is a directory"))
                    .hint("use list_tree"));
            }
            EntryMode::Symlink => return Err(not_text("symlink", path)),
            EntryMode::Gitlink => return Err(not_text("submodule", path)),
            EntryMode::Other(_) => return Err(not_text("unsupported_mode", path)),
            EntryMode::Regular | EntryMode::Executable => {}
        }
        let rules = self.content_rules();
        let size = e
            .size
            .ok_or_else(|| crate::oplog::internal_at("hist.file", "mirror_read"))?;
        if let Some(r) = rules
            .pre_classify(e.mode, size, path.as_bytes())
            .and_then(|v| v.reason())
        {
            return Err(not_text(crate::trees::reason_name(r), path));
        }
        let content = self
            .trees
            .read_blob(info, &e.oid)
            .map_err(|err| {
                crate::core::note_internal_cause(&err);
                crate::oplog::internal_at("hist.file", "mirror_read")
            })?
            .ok_or_else(|| crate::oplog::internal_at("hist.file", "mirror_read"))?;
        if let Some(r) = rules
            .classify(e.mode, content.len() as u64, path.as_bytes(), &content)
            .reason()
        {
            return Err(not_text(crate::trees::reason_name(r), path));
        }
        Ok(content)
    }

    /// The pinned commits of the repo's visible refs, sorted and deduped:
    /// the tip set a history page is bound to (H8). Hidden refs are not
    /// in it, so moving one changes nothing here (H6).
    pub fn history_tips(&self, repo: &RepoHandle) -> Vec<String> {
        let mut v: Vec<String> = self
            .visible_refs(repo)
            .iter()
            .map(|h| self.indexed_commit(h).to_owned())
            .collect();
        v.sort();
        v.dedup();
        v
    }

    /// H4 for one commit of a line history: the content-rule reason
    /// (`binary`, `file_too_large`, ...) if any present side of `path`'s
    /// change from `parent` (the empty tree for a root) to `commit` is not
    /// `Index`, or [`NOT_CHECKED`] when the change is not in the commit's
    /// tree diff or git's limits stopped the read; `None` when every present side is `Index`. Both ids are
    /// on the ancestry of a visible tip (the walker proved them).
    pub fn history_side_reason(
        &self,
        repo: &RepoHandle,
        parent: Option<&str>,
        commit: &str,
        path: &[u8],
    ) -> Result<Option<&'static str>, ToolError> {
        let info = &self.snap.repos()[repo.id as usize];
        let read = |e: anyhow::Error| {
            crate::core::note_internal_cause(&e);
            crate::oplog::internal_at("hist.sides", "mirror_read")
        };
        let tree_of = |c: &str| match self.diff.commit_tree(info, c) {
            Err(e) if crate::diff::stopped_by_limit(&e) => Ok(None),
            r => r.map(Some).map_err(read),
        };
        let base = match parent {
            Some(p) => tree_of(p)?,
            None => Some(empty_tree(info.algo).to_owned()),
        };
        let (Some(tree), Some(base)) = (tree_of(commit)?, base) else {
            return Ok(Some(NOT_CHECKED));
        };
        let d = self.diff.diff(info, &base, &tree).map_err(read)?;
        let Some(e) = d.entries.iter().find(|e| e.path == path) else {
            return Ok(Some(NOT_CHECKED));
        };
        let sides: Vec<&crate::diff::Side> = e.old.iter().chain(e.new.iter()).collect();
        let rules = self.content_rules();
        let mut modes = Vec::with_capacity(sides.len());
        for s in &sides {
            let Some(mode) = EntryMode::from_octal(&s.mode) else {
                return Ok(Some("unsupported_mode"));
            };
            if !matches!(mode, EntryMode::Regular | EntryMode::Executable) {
                return Ok(Some(match mode {
                    EntryMode::Symlink => "symlink",
                    EntryMode::Gitlink => "submodule",
                    _ => "unsupported_mode",
                }));
            }
            modes.push(mode);
        }
        let ids: Vec<&str> = sides.iter().map(|s| s.oid.as_str()).collect();
        let sizes = self.diff.blob_sizes(info, &ids).map_err(read)?;
        if sizes.len() != ids.len() {
            return Err(crate::oplog::internal_at("hist.sides", "mirror_read"));
        }
        for (mode, size) in modes.iter().zip(&sizes) {
            let size =
                size.ok_or_else(|| crate::oplog::internal_at("hist.sides", "mirror_read"))?;
            if let Some(r) = rules
                .pre_classify(*mode, size, path)
                .and_then(|v| v.reason())
            {
                return Ok(Some(crate::trees::reason_name(r)));
            }
        }
        let blobs = match self.diff.read_blobs(info, &ids) {
            Err(e) if crate::diff::stopped_by_limit(&e) => return Ok(Some(NOT_CHECKED)),
            r => r.map_err(read)?,
        };
        if blobs.len() != ids.len() {
            return Err(crate::oplog::internal_at("hist.sides", "mirror_read"));
        }
        for (mode, b) in modes.iter().zip(blobs) {
            let b = b.ok_or_else(|| crate::oplog::internal_at("hist.sides", "mirror_read"))?;
            if let Some(r) = rules.classify(*mode, b.len() as u64, path, &b).reason() {
                return Ok(Some(crate::trees::reason_name(r)));
            }
        }
        Ok(None)
    }
}
