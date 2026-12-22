//! # lanternfish-core
//!
//! Shared contracts for every lanternfish lane. **Frozen**: lanes depend on these
//! types and must not change them; a change here is a coordinated decision.
//!
//! - [`blob`]: `BlobKey` (content address) and `BlobId` (engine-local id).
//! - [`manifest`]: the corpus manifest and its JSON format.
//! - [`skip`]: the one set of skip rules every oracle and engine applies.
//! - [`glob`]: the canonical path glob (server arguments and content rules).
//! - [`query`]: the query spec and the matching semantics.
//! - [`hit`]: hit identity, hit sets, diffs, top-k checks, line splitting.
//! - [`engine`]: the `Engine` adapter trait and result types.
//! - [`git`]: hardened git subprocess access (refs, trees, blobs), and
//!   [`git::history`], the history walker (design/history.md S1).
//! - [`patch`]: the in-process line diff and unified patch.
//! - [`walk`]: occurrence enumeration with skip verdicts and unique content.
//! - [`layout`]: the data directory layout.
//! - [`lease`]: exclusive / shared leases on shared data-root directories.

pub mod blob;
pub mod engine;
pub mod error;
pub mod fixtures;
pub mod git;
pub mod glob;
pub mod hit;
pub mod layout;
pub mod lease;
pub mod manifest;
pub mod patch;
pub mod query;
pub mod skip;
pub mod time;
pub mod walk;

/// Label every latency number carries in the dev-machine phase: timings from the
/// macOS dev box are printed for orientation only and never gate anything.
pub const NON_GATING_LABEL: &str = "non-gating (macOS dev box)";

pub use blob::{BlobId, BlobKey, HashAlgo};
pub use engine::{
    CountingSink, Engine, HitSink, IndexStats, NullEngine, SearchResult, SearchStats,
    TruncationReason, check_group_order, stream_hits,
};
pub use error::{Error, Result};
pub use git::{BlobReader, Bounded, GitRepo, TreeEntry};
pub use hit::{GroupKey, Hit, HitDiff, HitKey, HitSet, TopKCheck, is_lossy, split_lines};
pub use layout::DataLayout;
pub use lease::{Lease, LeaseError, LeaseMode};
pub use manifest::{Manifest, RefEntry, RepoEntry};
pub use query::{Collapse, Filters, Query, QueryClass, SearchOpts};
pub use skip::{
    DEFAULT_MAX_CONTENT_BYTES, EntryMode, GlobListError, HARD_MAX_CONTENT_BYTES, MAX_CONTENT_GLOBS,
    RulesSpec, SkipReason, SkipRules, Verdict,
};
pub use walk::{
    Occurrence, WalkEvent, WalkItem, WalkStats, walk_manifest, walk_manifest_with_trees,
};
