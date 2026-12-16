//! Alternative search backends for the thesis test (design
//! `docs/design/alt-backends.md`).
//!
//! A [`SearchBackend`] answers `search_code` and `explain_query` in place
//! of the lanternfish engine. Every other tool keeps running on the
//! lanternfish index, used as a **catalog only** ([`CatalogOnly`]), so the
//! agent sees byte-identical tools and navigation answers and only the
//! engine changes.
//!
//! The cut is [`crate::core::Ctx::run`]: scope resolution, `render` and the
//! path-only skips stay shared. A backend returns every group it found plus
//! what it could not cover ([`Found`]); [`select::select`] applies the
//! canonical order, `per_repo_limit`, `k` and the truncation precedence of
//! `Ctx::run`.
//!
//! Alt backends serve **AllVisible only** (design §8): the CLI refuses
//! `--visibility` with them.

use std::fmt;
use std::sync::Arc;
use std::time::Duration;

use serde::Serialize;

use crate::admission::Class;
use crate::core::{Ctx, Group, RunOpts, Scope, SearchOutcome};
use crate::error::{ErrorCode, ToolError};
use crate::program::Program;
use crate::visibility::RefHandle;

pub mod catalog;
pub mod checkouts;
pub mod re2;
pub mod rg;
pub mod select;
pub mod zoekt;

pub use catalog::CatalogOnly;

/// Refuse content rules that carry D42 content globs (owner ruling,
/// Stage 2): an alt backend indexes by its own rules, so it would answer
/// content of files a `never_index_content` glob excludes and miss files an
/// `always_index_content` glob lifts. Fail closed, with the reason, before
/// serving or writing anything.
pub fn refuse_content_globs(rules: &lanternfish_core::SkipRules) -> anyhow::Result<()> {
    anyhow::ensure!(
        !rules.has_globs(),
        "alt backends do not support content globs: the index was built with \
         always_index_content / never_index_content globs (rules {}), which an alt \
         backend cannot apply; rebuild the index without globs to run an alt backend",
        rules.fingerprint()
    );
    Ok(())
}

/// Default wall-clock deadline of an interactive call **[T]**.
pub const DEFAULT_DEADLINE: Duration = Duration::from_secs(60);
/// Batch calls get this many times the interactive deadline **[T]**.
pub const BATCH_FACTOR: u32 = 5;

/// What a backend could not cover (design §4.4).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ShortfallKind {
    /// Deadline, cancellation counters or the reply cap: `budget`.
    Budget,
    /// A scope ref the backend does not hold: `ref_not_indexed`.
    RefNotIndexed,
    /// Files the contract calls searchable that the backend did not index:
    /// `not_indexed` (alt backends only).
    NotIndexed,
    /// A backend error on part of the scope: `backend_error` (alt backends
    /// only).
    BackendError,
}

impl ShortfallKind {
    /// The `skipped[]` reason.
    pub fn reason(self) -> &'static str {
        match self {
            ShortfallKind::Budget => "budget",
            ShortfallKind::RefNotIndexed => "ref_not_indexed",
            ShortfallKind::NotIndexed => "not_indexed",
            ShortfallKind::BackendError => "backend_error",
        }
    }

    /// The `skipped[].suggested.hint`. None names the engine: `budget`
    /// is the engine's own [`crate::core::BUDGET_HINT`]; the others are in
    /// the engine's style (design `thesis-test.md` §17.2).
    pub fn hint(self) -> &'static str {
        match self {
            ShortfallKind::Budget => crate::core::BUDGET_HINT,
            ShortfallKind::RefNotIndexed => {
                "this ref is not indexed; its matches are not in the results"
            }
            ShortfallKind::NotIndexed => {
                "some searchable files of this ref are not indexed; their matches are not in \
                 the results"
            }
            ShortfallKind::BackendError => {
                "part of this ref could not be searched; its matches may be missing"
            }
        }
    }
}

/// The error an alt backend returns for a pattern its engine refuses
/// (identical on every alt backend; it names no engine). The engine's own
/// message goes to the operator log.
pub fn pattern_refused() -> ToolError {
    ToolError::new(ErrorCode::InvalidQuery)
        .detail("this pattern cannot be run")
        .hint("simplify the regex")
}

/// One shortfall: a scope ref, or (`rf: None`) the whole scope.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Shortfall {
    /// What kind.
    pub kind: ShortfallKind,
    /// The scope ref, or `None` for every scope ref.
    pub rf: Option<RefHandle>,
    /// How many files, when known.
    pub count: Option<u64>,
}

/// Every group a backend found for a program over a scope, plus what it
/// could not cover.
#[derive(Debug, Clone, Default)]
pub struct Found {
    /// Groups in any order; every `rf` is a scope ref, every occurrence
    /// passes the program's filters, lines are filled per
    /// [`RunOpts::line_text`] (`match_count` is always the line count).
    pub groups: Vec<Group>,
    /// What was not covered.
    pub shortfall: Vec<Shortfall>,
}

/// An alt backend's plan for an `explain_query` call (design §7). It is
/// written to the operator log, never to tool output: a key only the alt
/// arms carry would tell the agent which engine it talks to (design
/// `thesis-test.md` §17.2).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct BackendPlan {
    /// `zoekt` or `rg`.
    pub name: &'static str,
    /// The backend query (Zoekt).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub query: Option<String>,
    /// The backend build this server expects.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pin: Option<String>,
    /// The flags every backend run gets (rg).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub argv: Option<Vec<String>>,
    /// Scope refs the backend holds (rg: checkout trees searched).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub roots: Option<u64>,
    /// Bytes of those refs' searchable files (rg).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub bytes: Option<u64>,
    /// The backend binary's version (rg).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub version: Option<String>,
    /// The wall-clock deadline of this request's class, in seconds.
    pub deadline_s: u64,
    /// Plain-language note.
    pub note: String,
}

/// An alternative engine behind `search_code` and `explain_query`.
pub trait SearchBackend: Send + Sync + fmt::Debug {
    /// `zoekt` or `rg`.
    fn name(&self) -> &'static str;
    /// Every group the backend finds for `prog` over `scope` (non-empty),
    /// plus what it could not cover. `deadline` is the wall-clock budget
    /// of this call.
    fn find(
        &self,
        ctx: &Ctx,
        prog: &Program,
        scope: &Scope,
        opts: &RunOpts,
        deadline: Duration,
    ) -> Result<Found, ToolError>;
    /// The plan [`crate::core::Ctx::backend_plan`] logs for
    /// `explain_query`.
    fn explain(
        &self,
        ctx: &Ctx,
        prog: &Program,
        scope: &Scope,
        deadline: Duration,
    ) -> Result<BackendPlan, ToolError>;
    /// `(repo id, full ref name, commit)` of every catalog ref the engine
    /// itself serves, read from the engine (Zoekt's `/api/list` at
    /// connect, the rg checkout sidecar), never copied from the catalog.
    /// `GET /v1/identity` digests it (design `thesis-test.md` §7.1).
    fn served_refs(&self) -> Vec<(String, String, String)>;
    /// Operator facts for `GET /v1/identity`'s `backend_config` (versions,
    /// limits; never a repo or ref name).
    fn identity_config(&self) -> serde_json::Map<String, serde_json::Value>;
}

/// How an alt backend is configured in the core.
#[derive(Debug, Clone)]
pub struct AltBackend {
    /// The backend.
    pub backend: Arc<dyn SearchBackend>,
    /// Interactive deadline; batch is [`BATCH_FACTOR`] times this.
    pub deadline: Duration,
}

impl AltBackend {
    /// With the default deadline.
    pub fn new(backend: Arc<dyn SearchBackend>) -> Self {
        AltBackend {
            backend,
            deadline: DEFAULT_DEADLINE,
        }
    }

    /// The deadline of `class`.
    pub fn deadline(&self, class: Class) -> Duration {
        match class {
            Class::Interactive => self.deadline,
            Class::Batch => self.deadline.saturating_mul(BATCH_FACTOR),
        }
    }

    /// `Ctx::run` on this backend: `scope` is already checked against the
    /// ctx and non-empty.
    pub fn run(
        &self,
        ctx: &Ctx,
        prog: &Program,
        scope: &Scope,
        opts: &RunOpts,
    ) -> Result<SearchOutcome, ToolError> {
        if opts.post.is_some() {
            // where_else and the claims tools are refused at startup; a
            // post-verify check needs the content the backend never hands
            // over.
            return Err(ToolError::internal());
        }
        if opts.cancel.check() == Some(crate::admission::Stop::Cancelled) {
            return Err(ToolError::new(ErrorCode::Cancelled));
        }
        let found = self
            .backend
            .find(ctx, prog, scope, opts, self.deadline(opts.class))?;
        if opts.cancel.check() == Some(crate::admission::Stop::Cancelled) {
            return Err(ToolError::new(ErrorCode::Cancelled));
        }
        select::select(ctx, found, scope, opts)
    }
}
