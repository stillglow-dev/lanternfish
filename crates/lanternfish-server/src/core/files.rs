//! Trees, files, ancestry and query plans on [`Ctx`] (design §5.4, §4.3,
//! §6). Like the rest of `Ctx`, these take only [`RefHandle`]s, so they
//! can only ever touch visible refs; a handle from another view is
//! refused with `internal`.

use std::sync::Arc;

use lanternfish_core::EntryMode;
use roaring::RoaringBitmap;

use super::{Ctx, Fail, RepoHandle, Scope, SearchStats};
use crate::admission::{CancelToken, Class};
use crate::alt::BackendPlan;
use crate::error::{ErrorCode, ToolError};
use crate::meta::{SkipScope, Skipped};
use crate::program::Program;
use crate::trees::{ItemKind, ItemVerdict, TreeItem, TreeListing, verdict_of};
use crate::visibility::RefHandle;

/// The plan of one content atom. Computed from the query alone (the gram
/// scheme is fixed), so it is safe to report.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AtomPlan {
    /// Gram leaves in the plan.
    pub grams: usize,
    /// The plan is a full scan.
    pub full_scan: bool,
}

/// What `explain_query` reports: per-atom plans and **post-ACL** counters
/// (V = C ∩ VB(P) ∩ scope only; never C).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Explained {
    /// One per atom of the program.
    pub atoms: Vec<AtomPlan>,
    /// `candidate_docs` and `candidate_bytes` over V; nothing verified.
    pub stats: SearchStats,
    /// The time budget ran out before every candidate was counted: a
    /// `budget` entry for each ref that has places left.
    pub skipped: Vec<Skipped>,
}

pub(crate) fn not_text(reason: &'static str, path: &str) -> ToolError {
    ToolError {
        reason: Some(reason),
        ..ToolError::new(ErrorCode::NotText)
            .detail(format!("{path:?} is not searchable text ({reason})"))
            .hint("glob and list_tree list path-only files with their reason")
    }
}

impl Ctx {
    fn own(&self, rf: &RefHandle) -> Result<(), ToolError> {
        if self.view.contains(rf.id()) {
            Ok(())
        } else {
            Err(crate::oplog::internal_at("files.own", "invariant"))
        }
    }

    /// The repo of a visible ref.
    pub fn repo_of(&self, rf: &RefHandle) -> RepoHandle {
        RepoHandle {
            id: self.snap.refs()[rf.id() as usize].repo,
        }
    }

    /// Hex length of a visible repo's object ids (40 or 64).
    pub fn oid_len(&self, repo: &RepoHandle) -> usize {
        self.snap.repos()[repo.id as usize].algo.hex_len()
    }

    /// Whether `rf` is its repo's default branch (only ever true for a
    /// visible default, since `rf` is visible).
    pub fn is_default(&self, rf: &RefHandle) -> bool {
        let r = &self.snap.refs()[rf.id() as usize];
        let repo = &self.snap.repos()[r.repo as usize];
        // Index-lag port A4: the store's default where it moved (visible
        // new defaults only reach the pending view).
        if let Some(new) = self
            .view()
            .pending()
            .and_then(|p| p.default_moved.get(&repo.id))
        {
            return &r.name == new;
        }
        repo.default_ref == Some(rf.id())
    }

    /// The classified listing of `rf`'s pinned root tree (§5.4); `None`
    /// when it is over a bound of listings ([`crate::trees::not_listed`]),
    /// which a tool discloses for this ref ([`Ctx::not_listed_skip`]) and
    /// goes on.
    pub fn listing(&self, rf: &RefHandle) -> Result<Option<Arc<TreeListing>>, ToolError> {
        self.own(rf)?;
        let r = &self.snap.refs()[rf.id() as usize];
        let repo = &self.snap.repos()[r.repo as usize];
        let snap = self.snap.as_ref();
        let id = rf.id();
        let indexed = |p: &str| snap.lookup(id, p).ok().flatten().is_some();
        self.trees
            .list(repo, &r.root_tree, snap.content_rules(), &indexed)
            .map(Some)
            .or_else(|e| {
                if crate::trees::not_listed(&e) {
                    let cause = crate::oplog::Cause::kind("git_limit");
                    crate::oplog::internal_cause("files.list", cause);
                    return Ok(None);
                }
                Err(crate::oplog::internal_at("files.list", "mirror_read"))
            })
    }

    /// [`Ctx::listing`] where a missing one is a failure (the alternative
    /// backends, which answer for all refs or not at all).
    pub fn tree(&self, rf: &RefHandle) -> Result<Arc<TreeListing>, ToolError> {
        self.listing(rf)?
            .ok_or_else(|| crate::oplog::internal_at("files.list", "git_limit"))
    }

    /// The item at `path` of `rf`'s tree. The tree is not listed for it:
    /// that can take long, or be too much. Its verdict can be
    /// `unclassified` if there is a listing already;
    /// [`Ctx::file_content`] looks into such a file itself.
    pub fn item(&self, rf: &RefHandle, path: &str) -> Result<Option<TreeItem>, ToolError> {
        self.own(rf)?;
        let r = &self.snap.refs()[rf.id() as usize];
        let repo = &self.snap.repos()[r.repo as usize];
        let snap = self.snap.as_ref();
        if let Some(t) = self.trees.listed(repo, &r.root_tree, snap.content_rules()) {
            return Ok(t.get(path).cloned());
        }
        let indexed = |p: &str| snap.lookup(rf.id(), p).ok().flatten().is_some();
        match self
            .trees
            .find(repo, &r.root_tree, path, snap.content_rules(), &indexed)
        {
            Ok(i) => Ok(i),
            Err(e) if crate::trees::not_listed(&e) => Ok(self.tree(rf)?.get(path).cloned()),
            Err(_) => Err(crate::oplog::internal_at("files.find", "mirror_read")),
        }
    }

    /// The `budget` entry of a ref whose tree was not listed.
    pub fn not_listed_skip(&self, rf: &RefHandle, param: &'static str) -> Skipped {
        let (repo, name) = self.ref_name(rf);
        let at = SkipScope {
            repo: Some(repo.to_string()),
            ref_name: Some(name.to_string()),
        };
        let hint = "this ref has too many files to list, or the server was too busy; \
                    read_file takes a path you know"
            .to_string();
        Skipped::new("budget", at, param, hint)
    }

    /// The `(repo, root tree)` of `rf` (a ref this `Ctx` resolved): refs
    /// with the same key share one cached listing (R107's listing budget
    /// charges each key once).
    pub(crate) fn tree_key(&self, rf: &RefHandle) -> Result<(u32, String), ToolError> {
        self.own(rf)?;
        let r = &self.snap.refs()[rf.id() as usize];
        Ok((r.repo, r.root_tree.clone()))
    }

    /// The indexed doc of `path` at `rf` (a ref this `Ctx` resolved), for
    /// the nav outline (web-ui.md §16.3); `None` when the path has no
    /// indexed content (path-only files).
    pub(crate) fn file_doc(
        &self,
        rf: &RefHandle,
        path: &str,
    ) -> Result<Option<crate::snapshot::DocId>, ToolError> {
        self.own(rf)?;
        self.snap
            .lookup(rf.id(), path)
            .map_err(|_| crate::oplog::internal_at("files.lookup", "index_read"))
    }

    /// The content of a file `item` of `rf`'s tree: from the index when the
    /// catalog holds it, else from the mirror. Path-only entries are
    /// `not_text` with their reason; an `unclassified` entry (past the
    /// probe cap) is classified here, on its own.
    pub fn file_content(&self, rf: &RefHandle, item: &TreeItem) -> Result<Vec<u8>, ToolError> {
        self.own(rf)?;
        match item.kind {
            ItemKind::Dir => {
                return Err(ToolError::new(ErrorCode::NotAFile)
                    .detail(format!("{:?} is a directory", item.path))
                    .hint("use list_tree"));
            }
            ItemKind::Symlink => return Err(not_text("symlink", &item.path)),
            ItemKind::Submodule => return Err(not_text("submodule", &item.path)),
            ItemKind::Other => return Err(not_text("unsupported_mode", &item.path)),
            ItemKind::File => {}
        }
        let r = &self.snap.refs()[rf.id() as usize];
        let repo = &self.snap.repos()[r.repo as usize];
        let internal = |e: anyhow::Error| {
            crate::core::note_internal_cause(&e);
            ToolError::internal()
        };
        match item.verdict {
            ItemVerdict::PathOnly(reason) if reason != "unclassified" => {
                Err(not_text(reason, &item.path))
            }
            ItemVerdict::PathOnly(_) => {
                let content = self
                    .trees
                    .read_blob(repo, &item.oid)
                    .map_err(internal)?
                    .ok_or_else(|| crate::oplog::internal_at("files.read", "mirror_read"))?;
                let v = self.snap.content_rules().classify(
                    EntryMode::Regular,
                    content.len() as u64,
                    item.path.as_bytes(),
                    &content,
                );
                match verdict_of(v) {
                    ItemVerdict::Searchable => Ok(content),
                    ItemVerdict::PathOnly(reason) => Err(not_text(reason, &item.path)),
                }
            }
            ItemVerdict::Searchable => {
                match self.snap.lookup(rf.id(), &item.path).map_err(internal)? {
                    Some(doc) => Ok(self.snap.content(doc).map_err(internal)?.to_vec()),
                    None => self
                        .trees
                        .read_blob(repo, &item.oid)
                        .map_err(internal)?
                        .ok_or_else(|| crate::oplog::internal_at("files.read", "mirror_read")),
                }
            }
        }
    }

    /// The line verifiers of `prog`'s atoms: the engine's own
    /// ([`lanternfish_index::search::Verifier`], what every plan's matcher
    /// is), built without the snapshot so that an alternative backend,
    /// which plans nothing, gets the same check (R107).
    pub(crate) fn verifiers(
        &self,
        prog: &Program,
    ) -> Result<Vec<lanternfish_index::search::Verifier>, ToolError> {
        prog.atoms()
            .iter()
            .map(lanternfish_index::search::Verifier::new)
            .collect::<anyhow::Result<_>>()
            .map_err(|_| crate::oplog::internal_at("files.non_utf8", "plan"))
    }

    /// R107: how many files of `rf`'s tree (`tree`, from [`Ctx::tree`])
    /// at non-UTF-8 paths `prog` would match if they were indexed. Their
    /// content is never indexed and their path cannot be named, so a match
    /// can only be disclosed as a count (`non_utf8_path`), never shown.
    /// The content rules still apply (binary, too large and LFS files are
    /// path-only, not a miss). Path filters cannot be applied to such a
    /// path, so they are taken to pass: the count may be high, never low.
    /// At most `*reads` blobs are read (the counter is shared across refs);
    /// past it, and for a blob of unknown size, every remaining file
    /// counts. `Ok(None)`: the deadline passed before every file was
    /// checked (the caller reports the ref as a `budget` shortfall).
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn non_utf8_matches(
        &self,
        rf: &RefHandle,
        tree: &TreeListing,
        prog: &Program,
        verifiers: &[lanternfish_index::search::Verifier],
        post: Option<&dyn crate::core::PostVerify>,
        reads: &mut usize,
        cancel: &crate::admission::CancelToken,
    ) -> Result<Option<u64>, ToolError> {
        self.own(rf)?;
        if tree.non_utf8_blobs.is_empty() {
            return Ok(Some(0));
        }
        let r = &self.snap.refs()[rf.id() as usize];
        let repo = &self.snap.repos()[r.repo as usize];
        let rules = self.snap.content_rules();
        // The widest cap any path can get: a never_index_content or
        // always_index glob cannot be matched against an unnameable path.
        let cap = rules.max_effective_cap();
        let mut n = 0u64;
        let mut buf = Vec::new();
        for (oid, size) in &tree.non_utf8_blobs {
            match cancel.check() {
                Some(crate::admission::Stop::Cancelled) => {
                    return Err(ToolError::new(ErrorCode::Cancelled));
                }
                Some(crate::admission::Stop::Deadline) => return Ok(None),
                None => {}
            }
            let Some(size) = *size else {
                n += 1;
                continue;
            };
            if size > cap {
                continue;
            }
            if *reads == 0 {
                n += 1;
                continue;
            }
            *reads -= 1;
            let content = self
                .trees
                .read_blob(repo, oid)
                .map_err(|_| crate::oplog::internal_at("files.non_utf8", "mirror_read"))?
                .ok_or_else(|| crate::oplog::internal_at("files.non_utf8", "mirror_read"))?;
            if content.len() as u64 > cap
                || rules.content_verdict(content.len() as u64, &content)
                    != lanternfish_core::Verdict::Index
            {
                continue;
            }
            let mut truth = vec![false; verifiers.len()];
            let mut lines = false;
            for (i, v) in verifiers.iter().enumerate() {
                buf.clear();
                v.matching_lines(&content, &mut buf);
                truth[i] = !buf.is_empty();
                lines |= truth[i] && prog.is_positive(i);
            }
            if lines && prog.eval(&truth) && post.is_none_or(|p| p.check(&content).is_some()) {
                n += 1;
            }
        }
        Ok(Some(n))
    }

    /// For each of `refs` (visible refs of one repo), whether its pinned
    /// tip contains `commit` (full hex of the repo's algorithm, already
    /// canonicalized). "Absent", "exists only through a private fork's
    /// objects" and "not an ancestor" all answer the same; a git failure is
    /// `internal`, never `false` (§4.3). `None`: not settled, because the
    /// history was too much to walk; the caller says so.
    pub fn refs_containing(
        &self,
        refs: &[RefHandle],
        commit: &str,
        cancel: &CancelToken,
    ) -> Result<Vec<Option<bool>>, ToolError> {
        let mut out = vec![Some(false); refs.len()];
        let mut repo = None;
        let mut probe = Vec::new();
        for (i, rf) in refs.iter().enumerate() {
            self.own(rf)?;
            let r = &self.snap.refs()[rf.id() as usize];
            match repo {
                None => repo = Some(r.repo),
                Some(x) if x != r.repo => {
                    return Err(crate::oplog::internal_at("files.contains", "invariant"));
                }
                Some(_) => {}
            }
            if r.commit == commit {
                out[i] = Some(true);
            } else {
                probe.push((i, r.commit.as_str()));
            }
        }
        let Some(repo) = repo else {
            return Ok(out);
        };
        if probe.is_empty() {
            return Ok(out);
        }
        // One call for all tips: its cost depends on how many visible tips
        // there are, never on whether `commit` exists (§4.3).
        let tips: Vec<&str> = probe.iter().map(|(_, t)| *t).collect();
        let got = self
            .trees
            .contains(&self.snap.repos()[repo as usize], commit, &tips, cancel)
            .map_err(|_| crate::oplog::internal_at("files.contains", "mirror_read"))?;
        if got.len() != tips.len() {
            return Err(crate::oplog::internal_at("files.contains", "mirror_read"));
        }
        for ((i, _), g) in probe.iter().zip(got) {
            out[*i] = g;
        }
        Ok(out)
    }

    /// The alt backend's `explain_query` facts for a program over `scope`
    /// in `class` (design alt-backends §7), or `None` on the lanternfish
    /// engine.
    pub fn backend_plan(
        &self,
        prog: &Program,
        scope: &Scope,
        class: Class,
    ) -> Option<Result<BackendPlan, ToolError>> {
        let b = self.backend.as_ref()?;
        if scope.ctx != self.nonce || scope.refs.iter().any(|h| !self.view.contains(h.id())) {
            return Some(Err(crate::oplog::internal_at("files.plan", "invariant")));
        }
        Some(b.backend.explain(self, prog, scope, b.deadline(class)))
    }

    /// Plan a program over `scope` without verifying anything: per-atom
    /// plans and post-ACL candidate counters (`explain_query`).
    pub fn explain(
        &self,
        prog: &Program,
        scope: &Scope,
        class: Class,
        cancel: &CancelToken,
    ) -> Result<Explained, ToolError> {
        if scope.ctx != self.nonce || scope.refs.iter().any(|h| !self.view.contains(h.id())) {
            return Err(crate::oplog::internal_at("files.plan", "invariant"));
        }
        // An alt backend's catalog has no plans or candidates: callers ask
        // [`Ctx::backend_plan`] first.
        if self.backend.is_some() {
            return Err(crate::oplog::internal_at("files.plan", "invariant"));
        }
        let refs: RoaringBitmap = scope.refs.iter().map(RefHandle::id).collect();
        let mut stats = SearchStats::default();
        let mut skipped = Vec::new();
        let atoms = if refs.is_empty() {
            prog.atoms()
                .iter()
                .map(|q| self.snap.plan(q))
                .collect::<anyhow::Result<Vec<_>>>()
                .map_err(|_| crate::oplog::internal_at("files.plan", "index_read"))?
        } else {
            match self.explain_candidates(prog, &refs, class, cancel, &mut stats) {
                Ok((plans, left)) => {
                    skipped = left;
                    plans
                }
                Err(Fail::Tool(e)) => return Err(e),
                Err(Fail::Internal) => return Err(ToolError::internal()),
            }
        };
        Ok(Explained {
            atoms: atoms
                .iter()
                .map(|p| AtomPlan {
                    grams: p.grams,
                    full_scan: p.full_scan,
                })
                .collect(),
            stats,
            skipped,
        })
    }
}
