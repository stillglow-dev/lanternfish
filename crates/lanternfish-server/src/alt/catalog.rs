//! [`CatalogOnly`]: the lanternfish index as a catalog only (design
//! §3.2). Repos, refs, pins, tree verdicts (`lookup`) and file bytes
//! (`content`) pass through; the four search methods (`plan`,
//! `docs_of_refs`, `expander`, `group_order_key`) fail, so an alt arm can
//! never be answered by the lanternfish engine. Each blocked call is
//! counted; `tests/alt_seam.rs` requires the counter to stay at zero.

use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use anyhow::Result;
use lanternfish_core::{BlobKey, Query, SkipRules};
use roaring::RoaringBitmap;

use crate::snapshot::{DocId, IndexSnapshot, Occ, OccExpander, Plan, RefInfo, RepoInfo};

/// A snapshot whose search methods are blocked (see the module docs).
#[derive(Debug)]
pub struct CatalogOnly {
    inner: Arc<dyn IndexSnapshot>,
    blocked: Arc<AtomicU64>,
}

impl CatalogOnly {
    /// Wrap `inner`.
    pub fn new(inner: Arc<dyn IndexSnapshot>) -> Self {
        CatalogOnly {
            inner,
            blocked: Arc::new(AtomicU64::new(0)),
        }
    }

    /// Calls to the blocked methods so far (shared by clones of the
    /// counter, see [`CatalogOnly::counter`]).
    pub fn blocked_calls(&self) -> u64 {
        self.blocked.load(Ordering::Relaxed)
    }

    /// The blocked-call counter (tests keep it after the snapshot moves
    /// into a source).
    pub fn counter(&self) -> Arc<AtomicU64> {
        self.blocked.clone()
    }

    fn block(&self, what: &str) -> anyhow::Error {
        self.blocked.fetch_add(1, Ordering::Relaxed);
        anyhow::anyhow!("catalog only: {what} is not served with --backend")
    }
}

impl IndexSnapshot for CatalogOnly {
    fn internal_generation(&self) -> u64 {
        self.inner.internal_generation()
    }
    fn content_rules(&self) -> &SkipRules {
        self.inner.content_rules()
    }
    fn repos(&self) -> &[RepoInfo] {
        self.inner.repos()
    }
    fn refs(&self) -> &[RefInfo] {
        self.inner.refs()
    }
    fn repo_by_id(&self, id: &str) -> Option<u32> {
        self.inner.repo_by_id(id)
    }
    fn ref_by_name(&self, repo: u32, full: &str) -> Option<u32> {
        self.inner.ref_by_name(repo, full)
    }
    fn plan(&self, _q: &Query) -> Result<Plan> {
        Err(self.block("plan"))
    }
    fn docs_of_refs(&self, _refs: &RoaringBitmap) -> Result<Arc<RoaringBitmap>> {
        Err(self.block("docs_of_refs"))
    }
    fn content(&self, doc: DocId) -> Result<&[u8]> {
        self.inner.content(doc)
    }
    fn content_len(&self, doc: DocId) -> Result<u64> {
        self.inner.content_len(doc)
    }
    fn expander(&self) -> Result<Box<dyn OccExpander + '_>> {
        Err(self.block("expander"))
    }
    fn path(&self, path_id: u32) -> Result<&str> {
        self.inner.path(path_id)
    }
    fn group_order_key(&self, _occ: Occ) -> Result<(u32, u32)> {
        Err(self.block("group_order_key"))
    }
    fn blob_key(&self, doc: DocId) -> Result<BlobKey> {
        self.inner.blob_key(doc)
    }
    fn doc_of_blob(&self, key: &BlobKey) -> Option<DocId> {
        self.inner.doc_of_blob(key)
    }
    fn lookup(&self, ref_id: u32, path: &str) -> Result<Option<DocId>> {
        self.inner.lookup(ref_id, path)
    }
    fn ref_skip_counts(&self, ref_id: u32) -> Option<&lanternfish_index::SkipCounts> {
        // Catalog data (R114 stage B): an alt arm discloses the same
        // path-only counts as the lanternfish arm.
        self.inner.ref_skip_counts(ref_id)
    }
    fn provenance(&self) -> &str {
        self.inner.provenance()
    }
}
