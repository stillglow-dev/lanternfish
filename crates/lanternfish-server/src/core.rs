//! The request core: one [`Ctx`] per request, holding the pinned snapshot,
//! the principal's freshly computed view, the view generation and the
//! snapshot token. Tool code works only through `Ctx`, whose methods expose
//! visible names only (design §3.3, "enforcement by type").
//!
//! The search pipeline (design §5.2) runs here on the seam's building
//! blocks, **ACL before k**: candidates are intersected with VB(P) ∩ scope
//! before anything is counted, ordered or verified, and top-k is chosen in
//! canonical group order over visible occurrences (§5.3), never doc-id
//! order.

use std::collections::{BTreeMap, BTreeSet, BinaryHeap, HashMap};
use std::fmt;
use std::ops::Range;
use std::sync::{Arc, Mutex};
use std::time::SystemTime;

use lanternfish_core::{Hit, Query};
use roaring::RoaringBitmap;

use crate::admission::{BudgetProfile, Budgets, CancelToken, Class, ClockRun, Stop};
use crate::alt::AltBackend;
use crate::canon::{self, RefArg};
use crate::clock::Clock;
use crate::diff::{MirrorDiff, RevisionDiff};
use crate::error::{ErrorCode, ToolError};
use crate::generation::view_generation;
use crate::lease::{LeaseConfig, LeaseTable};
pub use crate::meta::{SkipScope, Skipped, Truncation};
use crate::principal::Principal;
use crate::program::{CNode, Program};
use crate::rank::{Profile, RankConfig, RankOpts};
use crate::snapshot::{
    DocId, GenerationSource, Grammar, IndexSnapshot, NavLookup, Occ, Plan, Refresh, SnapshotSource,
};
use crate::toolset::Toolset;
use crate::trees::{MirrorTrees, TreeSource};
use crate::visibility::{
    HeldWhy, NotIndexed, PendingRef, RefHandle, RepoHeld, Unavailable, Visibility, VisibleView,
};

mod files;
mod hist;
mod ranked;
mod revs;

/// The `skipped[].suggested.hint` of a `budget` entry from `search_code`,
/// shared by the engine and the alt backends so the hint never tells them
/// apart (design `thesis-test.md` §17.2).
pub const BUDGET_HINT: &str =
    "narrow with scope.path, file: or refs, or use mode=repo_counts (batch)";

/// The `skipped[]` hint of a `budget` entry when the time budget, not a
/// byte budget, stopped verification. It names only the budget and the
/// class, which are functions of the request. A retry of the same request
/// stops in the same place, so it says what makes progress: a narrower
/// scope, or (interactive) the batch class and its longer budget.
pub fn time_budget_hint(budget: std::time::Duration, class: Class) -> String {
    let more = match class {
        Class::Interactive => ", or search without k (batch class, longer time budget)",
        Class::Batch => "",
    };
    format!(
        "the time budget ({:.3} s) ran out before these files were verified; narrow with \
         scope.path, file:, repo: or refs, or use a simpler pattern{more}",
        budget.as_secs_f64()
    )
}
pub use files::{AtomPlan, Explained};
pub use revs::{RevDiff, Revision, looks_like_commit};

/// Canonical group order key `(ref rank, path rank)`. Internal.
type Key = (u32, u32);

/// A doc's in-scope occurrences with their keys, sorted.
type KeyedOccs = Vec<(Key, Occ)>;

/// Most visible names listed in one hint.
const HINT_NAMES: usize = 20;

/// The server core: snapshot source, visibility, leases and clock.
#[derive(Debug)]
pub struct Core {
    source: Arc<dyn SnapshotSource>,
    visibility: Arc<dyn Visibility>,
    leases: LeaseTable<Arc<dyn IndexSnapshot>>,
    budgets: Budgets,
    /// The `--budget-profile` (D81); named on every answer unless default.
    budget_profile: BudgetProfile,
    trees: Arc<dyn TreeSource>,
    diff: Arc<dyn RevisionDiff>,
    toolset: Toolset,
    /// An alternative engine behind `search_code` / `explain_query`.
    backend: Option<AltBackend>,
    clock: Arc<dyn Clock>,
    /// Set by the first failed [`Core::refresh`] after a success.
    refresh_failing_since: Mutex<Option<SystemTime>>,
    /// Per-tool call counters (operator metrics), over `toolset`.
    tool_metrics: crate::tool_metrics::ToolMetrics,
    /// Per-principal in-flight caps (D46 item 1).
    in_flight: crate::admission::InFlight,
    /// `[serve.rank]` (ranking design §4.7).
    rank: RankConfig,
    /// `[serve.tools]` (R92): the agent tools' `on_incomplete` default.
    on_incomplete: crate::on_incomplete::OnIncompletePolicy,
    /// Ranked answers served since start, per profile (ranking design
    /// §5.3, §5.5: the operator's `/readyz` `rank` block).
    rank_served: RankServedCounts,
    /// `[history]` (design history §11), read by the history tools.
    history: crate::history::HistoryConfig,
    pub(crate) history_spills: Arc<crate::history::spill::Pool>,
}

/// Ranked answers served since start, by the profile that ordered them
/// (ranking design §5.3): counted once per successful ranked `search_code`
/// answer, never per principal, query or repository.
#[derive(Debug, Default)]
struct RankServedCounts {
    open: std::sync::atomic::AtomicU64,
    strict: std::sync::atomic::AtomicU64,
}

/// A read of the ranked-answer counts ([`Core::rank_served`]).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct RankServed {
    /// Answers ordered under `open`.
    pub open: u64,
    /// Answers ordered under `strict`.
    pub strict: u64,
}

/// The lease-table key of a view generation: the exposed view generation
/// plus the snapshot's provenance, so that a principal's lease is never
/// forwarded to a generation of another provenance (design
/// `serving-incremental.md` §5.2), even by a request that raced the
/// refresh that dropped the leases. Internal; never exposed.
fn lease_key(view_gen: &str, snap: &dyn IndexSnapshot) -> String {
    let p = snap.provenance();
    if p.is_empty() {
        return view_gen.to_string();
    }
    let h = blake3::Hasher::new_derive_key("lanternfish-server lease-key v1")
        .update(p.as_bytes())
        .finalize();
    format!("{view_gen}|{}", &h.to_hex()[..32])
}

/// Core configuration.
#[derive(Debug, Clone, Default)]
pub struct CoreConfig {
    /// Lease limits.
    pub leases: LeaseConfig,
    /// Byte budgets.
    pub budgets: Budgets,
    /// The profile `budgets` came from (`lanternfish-server serve
    /// --budget-profile`; D81). Not the default: every tool answer names
    /// it (`budget_profile`), and so does `/v1/identity`. It never sets
    /// `budgets`: the caller passes both.
    pub budget_profile: BudgetProfile,
    /// Trees, blobs and ancestry (default: [`MirrorTrees`]).
    pub trees: Option<Arc<dyn TreeSource>>,
    /// Tree diffs for `compare_revisions` (default: [`MirrorDiff`]).
    pub diff: Option<Arc<dyn RevisionDiff>>,
    /// The tools served (default: the default toolset, D44).
    pub toolset: Toolset,
    /// An alternative search engine (`--backend zoekt|rg`); the snapshot
    /// is then a [`crate::alt::CatalogOnly`] catalog.
    pub backend: Option<AltBackend>,
    /// Per-principal in-flight caps (`None`, the default here: off; the
    /// daemon's serve role turns them on).
    pub in_flight: Option<crate::admission::InFlightCaps>,
    /// `[serve.rank]` (ranking design §4.7).
    pub rank: RankConfig,
    /// `[serve.tools]` (R92, design `r92-on-incomplete.md` §4): the
    /// default arm's `on_incomplete` default and whether a call may relax
    /// it.
    pub on_incomplete: crate::on_incomplete::OnIncompletePolicy,
    /// `[history]` (design history §11): read only when the toolset
    /// serves the history tools.
    pub history: crate::history::HistoryConfig,
}

impl Core {
    /// A core with the default lease limits.
    pub fn new(
        source: Arc<dyn SnapshotSource>,
        visibility: Arc<dyn Visibility>,
        clock: Arc<dyn Clock>,
    ) -> Self {
        Self::with_leases(source, visibility, clock, LeaseConfig::default())
    }

    /// A core with explicit lease limits.
    pub fn with_leases(
        source: Arc<dyn SnapshotSource>,
        visibility: Arc<dyn Visibility>,
        clock: Arc<dyn Clock>,
        cfg: LeaseConfig,
    ) -> Self {
        Self::with_config(
            source,
            visibility,
            clock,
            CoreConfig {
                leases: cfg,
                ..Default::default()
            },
        )
    }

    /// A core with an explicit configuration.
    pub fn with_config(
        source: Arc<dyn SnapshotSource>,
        visibility: Arc<dyn Visibility>,
        clock: Arc<dyn Clock>,
        cfg: CoreConfig,
    ) -> Self {
        if cfg.toolset.has_history()
            && let Some(dir) = cfg.history.spill_dir.as_deref()
            && crate::history::spill::clean_at_start(dir).is_err()
        {
            crate::oplog::internal_cause(
                "history.spill",
                crate::oplog::Cause::kind("cleanup_failed"),
            );
        }
        Core {
            source,
            visibility,
            leases: LeaseTable::new(cfg.leases, clock.clone()),
            budgets: cfg.budgets,
            budget_profile: cfg.budget_profile,
            trees: cfg.trees.unwrap_or_else(|| Arc::new(MirrorTrees::new())),
            diff: cfg.diff.unwrap_or_else(|| Arc::new(MirrorDiff::new())),
            tool_metrics: crate::tool_metrics::ToolMetrics::for_toolset(&cfg.toolset),
            toolset: cfg.toolset,
            backend: cfg.backend,
            clock,
            refresh_failing_since: Mutex::new(None),
            in_flight: crate::admission::InFlight::new(cfg.in_flight),
            rank: cfg.rank,
            on_incomplete: cfg.on_incomplete,
            rank_served: RankServedCounts::default(),
            history: cfg.history,
            history_spills: Arc::default(),
        }
    }

    /// Refresh `src` (which must be this core's source) and apply the
    /// result to the lease table (design `serving-incremental.md` §5.2):
    /// a new generation of another provenance drops every D20 lease, which
    /// then answers `snapshot_expired`; otherwise leases keep their pinned
    /// generations. A failure keeps the old generation and is remembered
    /// for [`Core::refresh_failing_since`].
    pub fn refresh(&self, src: &dyn GenerationSource) -> anyhow::Result<Refresh> {
        // TODO(serving-incremental §5.2): the swap (inside `src.refresh()`)
        // and `leases.clear()` are not atomic against `begin`: a request
        // that read the old generation before the swap but issues its lease
        // after the clear keeps an old-provenance lease alive (renewed by
        // every resume); one issued for the new generation in between is
        // dropped. Fix: clear only leases whose payload provenance differs
        // from the new one, and have `begin` re-check the source's
        // provenance after `issue` (revoke and retry on a mismatch).
        let r = src.refresh();
        let mut failing = self
            .refresh_failing_since
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        match &r {
            Ok(Refresh::Published {
                provenance_changed: true,
                ..
            }) => {
                self.leases.clear();
                *failing = None;
            }
            Ok(_) => *failing = None,
            Err(_) => {
                failing.get_or_insert_with(|| self.clock.now());
            }
        }
        r
    }

    /// When refreshes started failing (`None`: the last one succeeded, or
    /// none ran).
    pub fn refresh_failing_since(&self) -> Option<SystemTime> {
        *self
            .refresh_failing_since
            .lock()
            .unwrap_or_else(|e| e.into_inner())
    }

    /// Drop expired D20 leases now, releasing their generations' pins
    /// (design §2.5). Returns the number dropped.
    pub fn sweep_leases(&self) -> usize {
        self.leases.sweep()
    }

    /// Open D20 leases (operator log and tests).
    pub fn open_leases(&self) -> usize {
        self.leases.len()
    }

    /// The tools this core serves.
    pub fn toolset(&self) -> &Toolset {
        &self.toolset
    }

    /// `[history]`.
    pub fn history_config(&self) -> &crate::history::HistoryConfig {
        &self.history
    }

    /// The per-tool call counters the transports record into.
    pub fn tool_metrics(&self) -> &crate::tool_metrics::ToolMetrics {
        &self.tool_metrics
    }

    /// The per-principal in-flight caps every tool call and `/api/search`
    /// request is admitted through.
    pub fn in_flight(&self) -> &crate::admission::InFlight {
        &self.in_flight
    }

    /// The `--budget-profile` (D81).
    pub fn budget_profile(&self) -> BudgetProfile {
        self.budget_profile
    }

    /// `[serve.rank]`.
    pub fn rank_config(&self) -> &RankConfig {
        &self.rank
    }

    /// `[serve.tools]` (R92): the agent tools' `on_incomplete` policy.
    pub fn on_incomplete_policy(&self) -> crate::on_incomplete::OnIncompletePolicy {
        self.on_incomplete
    }

    /// Ranked answers served since start, per profile (ranking design
    /// §5.3): the operator's `/readyz` `rank` block.
    pub fn rank_served(&self) -> RankServed {
        use std::sync::atomic::Ordering;
        RankServed {
            open: self.rank_served.open.load(Ordering::Relaxed),
            strict: self.rank_served.strict.load(Ordering::Relaxed),
        }
    }

    /// Count one ranked answer served under `profile`.
    pub(crate) fn count_rank_served(&self, profile: Profile) {
        use std::sync::atomic::Ordering;
        let c = match profile {
            Profile::Open => &self.rank_served.open,
            Profile::Strict => &self.rank_served.strict,
        };
        c.fetch_add(1, Ordering::Relaxed);
    }

    /// The alternative search backend's name, if one is configured.
    pub fn backend_name(&self) -> Option<&'static str> {
        self.backend.as_ref().map(|b| b.backend.name())
    }

    /// The alternative search backend, if one is configured.
    pub fn alt_backend(&self) -> Option<&AltBackend> {
        self.backend.as_ref()
    }

    /// `(repo id, full ref name, commit)` of every ref of the current
    /// snapshot (the catalog pins), for every principal. Operator use only
    /// (`GET /v1/identity`, served under AllVisible only).
    pub fn catalog_pins(&self) -> Vec<(String, String, String)> {
        let snap = self.source.current();
        let repos = snap.repos();
        snap.refs()
            .iter()
            .map(|r| {
                (
                    repos[r.repo as usize].id.clone(),
                    r.name.clone(),
                    r.commit.clone(),
                )
            })
            .collect()
    }

    /// Start the first page of a history tool or history-mode search. Every
    /// child cursor inherits this start, even when a page is retried.
    pub(crate) fn begin_history(
        &self,
        p: &Principal,
        snapshot: Option<&str>,
    ) -> Result<Ctx, ToolError> {
        let started = self.clock.now();
        let mut ctx = self.begin(p, snapshot)?;
        let cfg = self.history_config();
        ctx.history_chain = Some(crate::lease::HistoryChain::new(
            started,
            cfg.cursor_max_age_idle,
            cfg.cursor_max_age_abs,
        ));
        Ok(ctx)
    }

    /// Start a request for `p`. Without `snapshot`, pin the current state
    /// (reusing `p`'s lease for the same view generation); with it, use that
    /// lease's snapshot or fail with `snapshot_expired`. The view is always
    /// recomputed, so a revocation applies inside a lease.
    pub fn begin(&self, p: &Principal, snapshot: Option<&str>) -> Result<Ctx, ToolError> {
        match snapshot {
            None => {
                let snap = self.source.current();
                let view = self.view(p, snap.as_ref())?;
                let full_view = self.visibility.full_view(&view, snap.as_ref());
                let generation = view_generation(snap.as_ref(), &view);
                let key = lease_key(&generation, snap.as_ref());
                let token = self.leases.issue(&p.id, &key, snap.clone());
                Ok(Ctx {
                    nonce: next_nonce(),
                    history_chain: None,
                    snap,
                    view,
                    generation,
                    token,
                    budgets: self.budgets,
                    budget_profile: self.budget_profile.named(),
                    names_every_cut: !self.toolset.arm().is_frozen(),
                    trees: self.trees.clone(),
                    diff: self.diff.clone(),
                    backend: self.backend.clone(),
                    lag_scope: Mutex::new(None),
                    ref_scope: Mutex::new(BTreeSet::new()),
                    whole_view: std::sync::atomic::AtomicBool::new(false),
                    full_view,
                })
            }
            Some(tok) => {
                let r = self.leases.resume(&p.id, tok)?;
                let snap = r.payload;
                let view = self.view(p, snap.as_ref())?;
                let full_view = self.visibility.full_view(&view, snap.as_ref());
                let generation = view_generation(snap.as_ref(), &view);
                Ok(Ctx {
                    nonce: next_nonce(),
                    history_chain: None,
                    snap,
                    view,
                    generation,
                    token: tok.to_string(),
                    budgets: self.budgets,
                    budget_profile: self.budget_profile.named(),
                    names_every_cut: !self.toolset.arm().is_frozen(),
                    trees: self.trees.clone(),
                    diff: self.diff.clone(),
                    backend: self.backend.clone(),
                    lag_scope: Mutex::new(None),
                    ref_scope: Mutex::new(BTreeSet::new()),
                    whole_view: std::sync::atomic::AtomicBool::new(false),
                    full_view,
                })
            }
        }
    }

    /// Resume a paging call from its cursor (design §17.1). The cursor
    /// implies its lease: `snapshot`, when the call also passes one, must
    /// be that lease's token. The view is recomputed against the pinned
    /// snapshot, so a revocation applies mid-pagination. Returns the
    /// request context and the stored resume point.
    pub fn begin_cursor(
        &self,
        p: &Principal,
        cursor: &str,
        tool: &'static str,
        args_digest: &[u8; 32],
        snapshot: Option<&str>,
    ) -> Result<(Ctx, String), ToolError> {
        let (r, history_chain) =
            self.leases
                .resume_page(&p.id, cursor, tool, args_digest, snapshot)?;
        let snap = r.payload;
        let view = self.view(p, snap.as_ref())?;
        let full_view = self.visibility.full_view(&view, snap.as_ref());
        let generation = view_generation(snap.as_ref(), &view);
        Ok((
            Ctx {
                nonce: next_nonce(),
                history_chain,
                snap,
                view,
                generation,
                token: r.lease,
                budgets: self.budgets,
                budget_profile: self.budget_profile.named(),
                names_every_cut: !self.toolset.arm().is_frozen(),
                trees: self.trees.clone(),
                diff: self.diff.clone(),
                backend: self.backend.clone(),
                lag_scope: Mutex::new(None),
                ref_scope: Mutex::new(BTreeSet::new()),
                whole_view: std::sync::atomic::AtomicBool::new(false),
                full_view,
            },
            r.resume,
        ))
    }

    /// Store a cursor for `tool` under `ctx`'s lease and return its
    /// `lfc1.` token.
    pub fn put_cursor(
        &self,
        p: &Principal,
        ctx: &Ctx,
        tool: &'static str,
        args_digest: [u8; 32],
        resume: String,
    ) -> Result<String, ToolError> {
        self.leases.put_page(
            &p.id,
            ctx.snapshot_token(),
            tool,
            args_digest,
            resume,
            ctx.history_chain.clone(),
        )
    }

    /// Forget `p`'s cursor `cursor` (a page `on_incomplete: "error"`
    /// refused, R92: its cursor is never handed out).
    pub fn forget_cursor(&self, p: &Principal, cursor: &str) {
        self.leases.forget_cursor(&p.id, cursor);
    }

    fn view(&self, p: &Principal, snap: &dyn IndexSnapshot) -> Result<VisibleView, ToolError> {
        self.visibility.view(p, snap).map_err(|e| {
            // The cause goes to the operator log (bounded, names nothing a
            // caller could not see); the answer stays the uniform
            // `internal` (R67).
            crate::oplog::internal_cause("core.view", self.visibility.failure_cause(&e));
            ToolError::internal()
        })
    }
}

/// A visible repo of the pinned snapshot. Only [`Ctx`] mints one.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct RepoHandle {
    id: u32,
}

/// Which refs a search covers.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Scope {
    /// The [`Ctx`] that built it: handles are snapshot- and view-local.
    ctx: u64,
    refs: Vec<RefHandle>,
    /// Parts of the request that resolved to nothing.
    pub skipped: Vec<Skipped>,
}

impl Scope {
    /// The refs searched.
    pub fn refs(&self) -> &[RefHandle] {
        &self.refs
    }
}

/// One `(repo, ref, path)` group of a search answer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Group {
    /// The ref (visible by construction).
    pub rf: RefHandle,
    /// The path.
    pub path: String,
    /// Matching lines: number and text (lossy UTF-8; empty when the run
    /// asked for no text).
    pub lines: Vec<(u64, String)>,
    /// The raw bytes of the lines whose text in `lines` is not the file's
    /// own bytes ([`lanternfish_core::is_lossy`]), in line order; empty
    /// for a file of valid UTF-8.
    pub raw_lines: RawLines,
    /// Number of matching lines (equals `lines.len()`).
    pub match_count: u64,
    /// Where the matches fall in the texts of the first lines of `lines`
    /// (as many as the run asked for: the lines a row shows), one list per
    /// line (`[start, end)` byte offsets of the lossy text, on character
    /// boundaries, merged; matches starting at or past the line budget may
    /// be left out), when the run asked for them ([`Ctx::run_spans`]);
    /// `None` otherwise. A run that asks for them on an engine that cannot
    /// report them is refused, never answered without them.
    pub spans: Option<LineSpans>,
    /// The [`PostVerify`] score of the group's document (0 without one),
    /// or under ranked order the group's rank score (ranking design §3).
    /// Internal: never serialized (no score is ever returned, §4.6).
    pub score: u64,
}

/// Numbered raw lines ([`Group::raw_lines`]).
pub type RawLines = Vec<(u64, Vec<u8>)>;

impl Group {
    /// The raw bytes of line `n` when its text is not the file's own.
    pub(crate) fn raw_line(&self, n: u64) -> Option<&[u8]> {
        let i = self.raw_lines.binary_search_by_key(&n, |(m, _)| *m).ok()?;
        Some(&self.raw_lines[i].1)
    }

    /// Whether `shown`, the text of line `n` or its beginning, is not the
    /// file's own bytes.
    pub(crate) fn is_lossy(&self, n: u64, shown: &str) -> bool {
        self.raw_line(n)
            .is_some_and(|raw| lanternfish_core::is_lossy(raw, shown))
    }
}

/// The text of line `n` (lossy UTF-8); its bytes go to `raw_lines` when
/// the text is not them.
pub(crate) fn line_text(n: u64, raw: &[u8], raw_lines: &mut RawLines) -> String {
    match String::from_utf8_lossy(raw) {
        std::borrow::Cow::Borrowed(t) => t.to_owned(),
        std::borrow::Cow::Owned(t) => {
            raw_lines.push((n, raw.to_vec()));
            t
        }
    }
}

/// Per shown line, the `[start, end)` byte offsets of its matches in the
/// line's text ([`Group::spans`]).
pub type LineSpans = Vec<Vec<(usize, usize)>>;

/// Post-ACL work counters. Count only V = C ∩ VB(P) ∩ scope, so they are
/// safe to report (`explain_query`).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct SearchStats {
    /// Documents in V.
    pub candidate_docs: u64,
    /// Σ bytes over V.
    pub candidate_bytes: u64,
    /// Documents verified.
    pub verified_docs: u64,
    /// Bytes verified.
    pub verified_bytes: u64,
}

/// A search answer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SearchOutcome {
    /// Groups in canonical `(repo, ref, path)` order.
    pub groups: Vec<Group>,
    /// No shortfall: every matching group is in `groups`.
    pub complete: bool,
    /// Why not complete.
    pub truncation: Option<Truncation>,
    /// The scope's skipped parts, then `budget` entries (not yet
    /// aggregated: see [`crate::meta::finish_skipped`]).
    pub skipped: Vec<Skipped>,
    /// Refs with unverified candidates (budget or deadline): their counts
    /// are lower bounds.
    pub inexact: Vec<RefHandle>,
    /// Some repo had more than `per_repo_limit` verified groups (each has
    /// a `repo_cap` entry in `skipped`). Independent of the reported
    /// truncation kind, which `k_limit` and `budget` take first.
    pub repo_capped: bool,
    /// Work counters.
    pub stats: SearchStats,
    /// Verification stopped on the time budget (the deadline), not on a
    /// byte budget: a `budget` stop that a repeat of the same run on the
    /// same snapshot and view may not reproduce (P5§23.7).
    pub timed_out: bool,
    /// More than k groups were found (whatever the reported truncation:
    /// under a `budget` stop, too).
    pub past_k: bool,
    /// The blobs of the verified documents, in verification order, when
    /// [`RankOpts::trace`] asked for them (a test hook, ranking design
    /// §7.4). Internal: never rendered.
    #[doc(hidden)]
    pub verified: Vec<String>,
}

/// What a [`PostVerify`] check found in one document.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PostMatch {
    /// The lines to report (1-based, ascending), replacing the atoms'
    /// lines. Must be non-empty.
    pub lines: Vec<u64>,
    /// A score carried to [`Group::score`].
    pub score: u64,
}

/// A per-document check after the content formula holds (design §17.3,
/// §17.4): `where_else`'s snippet (`memmem` of the whole snippet) and
/// near (fingerprint lines held). It sees only the content of a document
/// in V, so it adds no new input; it runs inside [`Ctx::run`], so ACL
/// before k, canonical order and the budgets are unchanged.
pub trait PostVerify: Send + Sync + fmt::Debug {
    /// `None`: the document does not match after all.
    fn check(&self, content: &[u8]) -> Option<PostMatch>;
}

/// How to run a program.
#[derive(Debug, Clone)]
pub struct RunOpts {
    /// Top-k in groups; `None` is exhaustive.
    pub k: Option<usize>,
    /// Admission class (selects the verification budget).
    pub class: Class,
    /// Fill line text.
    pub line_text: bool,
    /// Cancellation and deadline.
    pub cancel: CancelToken,
    /// At most this many groups per repo, all its refs together, in
    /// canonical order (design §17.2). `k` counts the groups that survive.
    pub per_repo_limit: Option<usize>,
    /// A per-document check after the formula (see [`PostVerify`]).
    pub post: Option<Arc<dyn PostVerify>>,
    /// Ranked order (ranking design §4.2): `None` is canonical order.
    /// Never set together with `post`.
    pub rank: Option<RankOpts>,
}

impl RunOpts {
    /// Top-k (interactive) or exhaustive (batch), with text.
    pub fn new(k: Option<usize>) -> Self {
        RunOpts {
            k,
            class: if k.is_some() {
                Class::Interactive
            } else {
                Class::Batch
            },
            line_text: true,
            cancel: CancelToken::new(),
            per_repo_limit: None,
            post: None,
            rank: None,
        }
    }
}

enum Fail {
    Tool(ToolError),
    /// The cause is dropped here: responses never carry it. Logging lands
    /// with the transports.
    Internal,
}

impl From<anyhow::Error> for Fail {
    fn from(e: anyhow::Error) -> Self {
        note_internal_cause(&e);
        Fail::Internal
    }
}

/// The client gets the generic `internal` error; the operator is told,
/// at most once a minute, when the cause is a document failing its
/// checksum (disk corruption under the index directory), with the remedy.
/// The line names the blob (a content hash, the same in every repo), never
/// a repo, ref, path or query.
pub(crate) fn note_internal_cause(e: &anyhow::Error) {
    use lanternfish_index::reader::{ContentCorrupt, log_corrupt};
    if let Some(c) = e.chain().find_map(|c| c.downcast_ref::<ContentCorrupt>()) {
        log_corrupt(c, "a query failed (answered `internal`)");
    }
}

/// Candidate docs of a formula: AND intersects, OR unions, NOT never
/// narrows (`None` = all docs).
fn formula_cands(n: &CNode, atoms: &[Option<RoaringBitmap>]) -> Option<RoaringBitmap> {
    match n {
        CNode::Atom(i) => atoms[*i].clone(),
        CNode::Not(_) => None,
        CNode::And(xs) => {
            let mut acc: Option<RoaringBitmap> = None;
            for x in xs {
                if let Some(c) = formula_cands(x, atoms) {
                    acc = Some(match acc {
                        None => c,
                        Some(a) => a & c,
                    });
                }
            }
            acc
        }
        CNode::Or(xs) => {
            let mut acc = RoaringBitmap::new();
            for x in xs {
                acc |= formula_cands(x, atoms)?;
            }
            Some(acc)
        }
    }
}

/// The visible candidates of a program (internal to the core).
struct Candidates {
    plans: Vec<Plan>,
    atom_cands: Vec<Option<RoaringBitmap>>,
    /// `(min key, doc, keyed in-scope occurrences)`, canonical order.
    order: Vec<(Key, u32, KeyedOccs)>,
    /// Doc → the distinct repos among **all** its occurrences on the
    /// generation's live refs, before the scope filter (ranking design
    /// §2.3, `open`'s duplicate term). Filled only when asked for.
    repos: HashMap<u32, u64>,
}

/// One request's view of the world.
#[derive(Debug)]
pub struct Ctx {
    pub(crate) history_chain: Option<Arc<crate::lease::HistoryChain>>,
    /// Unique per ctx; binds [`Scope`]s to the ctx that built them.
    nonce: u64,
    snap: Arc<dyn IndexSnapshot>,
    view: VisibleView,
    generation: String,
    token: String,
    budgets: Budgets,
    /// [`BudgetProfile::named`] of the core's profile.
    budget_profile: Option<&'static str>,
    /// Whether an answer names every cut ([`Ctx::reason_as_served`]):
    /// every arm but the frozen ones.
    names_every_cut: bool,
    trees: Arc<dyn TreeSource>,
    diff: Arc<dyn RevisionDiff>,
    backend: Option<AltBackend>,
    /// Repos this request scoped (resolved or built into a scope), for
    /// `index_lag_s`; `None` until a tool resolves or scopes anything.
    lag_scope: Mutex<Option<BTreeSet<String>>>,
    /// D37: the (repo, ref) pairs this request's answer is over: the refs
    /// a scope selected, a ref resolved, a `list_refs` row.
    ref_scope: Mutex<BTreeSet<(String, String)>>,
    /// D37 (second leak review, LOW b): the answer draws on the whole
    /// graph, so every shortfall of the view is in scope.
    whole_view: std::sync::atomic::AtomicBool,
    /// [`Visibility::full_view`] of this request's view (ranking design
    /// §5.3): `None` is unknown and resolves to `strict`.
    full_view: Option<bool>,
}

fn next_nonce() -> u64 {
    static N: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
    N.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
}

/// `per_repo_limit` state (design §17.2): verified group keys per repo
/// and the keys that survive the limit. Keys only; every decision is in
/// canonical order over visible, in-scope occurrences.
struct RepoCaps {
    n: usize,
    per_repo: HashMap<u32, BTreeSet<Key>>,
    survivors: BTreeSet<Key>,
}

impl RepoCaps {
    fn new(n: usize) -> Self {
        RepoCaps {
            n,
            per_repo: HashMap::new(),
            survivors: BTreeSet::new(),
        }
    }

    /// Record a verified group of `repo`.
    fn add(&mut self, repo: u32, key: Key) {
        let set = self.per_repo.entry(repo).or_default();
        if !set.insert(key) {
            return;
        }
        if set.range(..key).count() < self.n {
            self.survivors.insert(key);
        }
        // The group pushed from N-th to (N+1)-th place no longer survives.
        if let Some(out) = set.iter().nth(self.n) {
            self.survivors.remove(out);
        }
    }

    /// Can a group of `repo` at `key` never be among its first N, and is
    /// the repo already known to be capped? Docs are visited by their
    /// *minimum* key, so a later doc's group in `repo` may still sort
    /// before groups already held; only a key past the N-th held one is
    /// settled.
    fn dominated(&self, repo: u32, key: Key) -> bool {
        self.per_repo
            .get(&repo)
            .filter(|s| s.len() > self.n)
            .and_then(|s| s.iter().nth(self.n - 1))
            .is_some_and(|nth| key > *nth)
    }

    /// The `i`-th smallest surviving key.
    fn nth_survivor(&self, i: usize) -> Option<Key> {
        self.survivors.iter().nth(i).copied()
    }

    /// Repos with more than N verified groups.
    fn capped(&self) -> impl Iterator<Item = u32> + '_ {
        self.per_repo
            .iter()
            .filter(|(_, s)| s.len() > self.n)
            .map(|(r, _)| *r)
    }
}

/// What [`line_texts`] marks in a group's lines.
struct Marks<'a> {
    /// The matchers whose matches are marked: the positive atoms that held
    /// in the document.
    matchers: Vec<&'a dyn crate::snapshot::LineMatcher>,
    /// How many of the group's first lines get spans (the lines a row
    /// shows, `lines_per_file`); the rest are never shown with any.
    lines: usize,
    /// The line budget (`Budgets::line_bytes`): no match starting at or
    /// past it is sought (see [`line_texts`]).
    limit: usize,
}

/// The text of each of `lines` (lossy UTF-8; none without `text`) and,
/// with `marks`, where its matchers' matches fall in the first
/// `marks.lines` of them (see [`lossy_spans`]). A matcher that reports no
/// spans although it said it does sets `broken` (an internal error for
/// the run, never an answer without spans). Also the raw bytes of the
/// lines whose text is not them ([`Group::raw_lines`]).
///
/// Matches whose raw start `s` is at or past the line budget `L` are not
/// sought. The row shows the lossy text `t` cut at the largest character
/// boundary `c <= L` (`search_code::cut`; uncut when `t.len() <= L`) and
/// keeps only the spans that start before `t`'s shown length, clipped at
/// it (`search_code::clip_spans`). Such a match is never kept, and
/// leaving it out changes no kept span:
///
/// - Lossy offsets are never smaller than raw ones. `from_utf8_lossy`
///   copies each valid character (same length) and turns each invalid
///   sequence (1 to 3 bytes) into one U+FFFD (3 bytes), so each unit
///   (character or invalid sequence) is at least as long in `t` as in the
///   raw line, and by induction a unit's lossy start and end are at least
///   its raw start and end.
/// - If the line is not cut, `t.len() <= L <= s < raw.len() <= t.len()` is
///   impossible: no such match exists.
/// - If it is cut, `lossy_spans` starts the span at the lossy start `u` of
///   the unit holding raw byte `s`. That unit's raw end is past `s >= L`,
///   so its lossy end is past `L`. Since `u` and the unit's lossy end are
///   consecutive character boundaries of `t`, either `u <= L` and then
///   `c = u`, or `u > L >= c`. Either way the span starts at or past `c`
///   and is dropped.
/// - Merging: a dropped span merges only with a span that reaches its
///   start, so at or past `c`; that span is clipped to end at `c` with or
///   without the merge.
///
/// Unit test: `tests::the_line_budget_stop_changes_no_shown_span`.
fn line_texts(
    content: &[u8],
    lines: &BTreeMap<u64, Range<usize>>,
    text: bool,
    marks: Option<&Marks<'_>>,
    broken: &std::cell::Cell<bool>,
) -> (Vec<(u64, String)>, RawLines, Option<LineSpans>) {
    let mut raws = Vec::new();
    if !text {
        return (Vec::new(), raws, None);
    }
    let Some(marks) = marks else {
        let out = lines
            .iter()
            .map(|(n, r)| (*n, line_text(*n, &content[r.clone()], &mut raws)))
            .collect();
        return (out, raws, None);
    };
    let mut out = Vec::with_capacity(lines.len());
    let mut spans = Vec::with_capacity(lines.len().min(marks.lines));
    let mut buf = Vec::new();
    for (i, (n, r)) in lines.iter().enumerate() {
        if i >= marks.lines {
            out.push((*n, line_text(*n, &content[r.clone()], &mut raws)));
            continue;
        }
        let raw = &content[r.clone()];
        buf.clear();
        for m in &marks.matchers {
            if !m.match_spans(raw, marks.limit, &mut buf) {
                broken.set(true);
            }
        }
        let (t, s) = lossy_spans(raw, &buf);
        if lanternfish_core::is_lossy(raw, &t) {
            raws.push((*n, raw.to_vec()));
        }
        out.push((*n, t));
        spans.push(s);
    }
    (out, raws, Some(spans))
}

/// The refusal of `spans` where the engine cannot report them: the alt
/// backends' (`search_code`), so no answer is ever without them.
pub(crate) fn spans_unavailable() -> ToolError {
    ToolError::new(ErrorCode::InvalidArgument)
        .detail("spans are not available on this server's search backend")
        .hint("drop spans")
}

/// Whether every positive atom's matcher reports spans.
fn spans_reported(prog: &Program, plans: &[crate::snapshot::Plan]) -> bool {
    plans
        .iter()
        .enumerate()
        .all(|(i, p)| !prog.is_positive(i) || p.matcher.reports_spans())
}

/// `raw` as lossy UTF-8 text (exactly `String::from_utf8_lossy`), and the
/// byte ranges `spans` of `raw` as ranges of that text: each widened to
/// the characters it touches (a regex over bytes may start or end inside
/// a character, and an invalid sequence becomes one U+FFFD), then sorted
/// and merged where they overlap or touch, as `web/spans.rs` merges. Empty
/// and out-of-range spans are dropped. Work: one pass over `raw` up to the
/// last span.
pub fn lossy_spans(raw: &[u8], spans: &[Range<usize>]) -> (String, Vec<(usize, usize)>) {
    let text = String::from_utf8_lossy(raw).into_owned();
    let spans: Vec<&Range<usize>> = spans
        .iter()
        .filter(|r| r.start < r.end && r.end <= raw.len())
        .collect();
    // Each span's first and last byte, sorted: the unit (a character, or
    // an invalid sequence) holding the first byte gives the start, the
    // one holding the last byte gives the end.
    let mut q: Vec<(usize, usize)> = Vec::with_capacity(2 * spans.len());
    for (i, r) in spans.iter().enumerate() {
        q.push((r.start, 2 * i));
        q.push((r.end - 1, 2 * i + 1));
    }
    q.sort_unstable();
    let mut at = vec![0usize; q.len()];
    let mut qi = 0usize;
    let mut visit = |re: usize, ts: usize, te: usize| {
        while qi < q.len() && q[qi].0 < re {
            let slot = q[qi].1;
            at[slot] = if slot % 2 == 0 { ts } else { te };
            qi += 1;
        }
        qi == q.len()
    };
    let (mut rp, mut tp) = (0usize, 0usize);
    'chunks: for chunk in raw.utf8_chunks() {
        let v = chunk.valid();
        for (i, ch) in v.char_indices() {
            let l = ch.len_utf8();
            if visit(rp + i + l, tp + i, tp + i + l) {
                break 'chunks;
            }
        }
        rp += v.len();
        tp += v.len();
        let bad = chunk.invalid();
        if !bad.is_empty() {
            let r = '\u{FFFD}'.len_utf8();
            if visit(rp + bad.len(), tp, tp + r) {
                break;
            }
            rp += bad.len();
            tp += r;
        }
    }
    let mut out: Vec<(usize, usize)> = (0..spans.len())
        .map(|i| (at[2 * i], at[2 * i + 1]))
        .collect();
    out.sort_unstable();
    let mut merged: Vec<(usize, usize)> = Vec::with_capacity(out.len());
    for (s, e) in out {
        match merged.last_mut() {
            Some(last) if s <= last.1 => last.1 = last.1.max(e),
            _ => merged.push((s, e)),
        }
    }
    (text, merged)
}

/// Byte ranges of `lines` (1-based, `\n`-terminated as in contracts §3)
/// in `content`.
fn line_ranges(content: &[u8], lines: &[u64]) -> BTreeMap<u64, Range<usize>> {
    let want: BTreeSet<u64> = lines.iter().copied().collect();
    let mut out = BTreeMap::new();
    for (n, l) in lanternfish_core::split_lines(content) {
        if want.contains(&n) {
            let start = l.as_ptr() as usize - content.as_ptr() as usize;
            out.insert(n, start..start + l.len());
        }
    }
    out
}

fn unknown_repo(arg: &str) -> ToolError {
    ToolError::new(ErrorCode::UnknownRepo).detail(format!("no visible repo {arg:?}"))
}

/// Hint of a `ref_not_indexed` skip or error (security-gaps §5.1).
fn not_indexed_hint(why: NotIndexed) -> String {
    match why {
        NotIndexed::Indexing => "synced, not yet indexed; retry after index_lag_s".to_string(),
        NotIndexed::Dropped(r) => format!("not indexed by policy ({r})"),
    }
}

/// One `ref_not_indexed` entry of `skipped[]`: a ref, or a whole repo with
/// no served ref (`name = None`). Only ever built from the pending view,
/// whose entries are all visible to the principal.
fn not_indexed_skip(repo: &str, name: Option<&str>, why: NotIndexed) -> Skipped {
    Skipped::new(
        "ref_not_indexed",
        SkipScope {
            repo: Some(repo.to_string()),
            ref_name: name.map(str::to_string),
        },
        if name.is_some() { "refs" } else { "scope" },
        not_indexed_hint(why),
    )
}

/// Hint of a repo-level `ref_not_indexed` for a repo never fetched from
/// its code host (index-lag port A1). Names no cause: a deferred and a
/// failing first fetch read the same.
const UNFETCHED_HINT: &str = "known on the code host, not fetched yet; retry later";

/// Detail of the `unknown_repo` answer for a visible repo with no branch
/// or tag (A1). Only a principal granted the repo gets it.
fn empty_repo(repo: &str) -> ToolError {
    ToolError::new(ErrorCode::UnknownRepo)
        .detail(format!(
            "repo {repo} has no branches or tags on its code host"
        ))
        .hint("nothing is indexed until a branch or tag is pushed")
}

/// State of an authorized repository after its canonical id is resolved.
enum RepoLookup<'a> {
    Served(RepoHandle),
    Held(&'a RepoHeld),
    Unavailable(Unavailable),
    Behind(Option<SystemTime>),
    Pending,
    Empty,
}

/// The cause of a hold (D37), as the reader sees it. Names only facts of
/// the repo the reader can read whole.
pub fn held_cause(why: &HeldWhy) -> String {
    match why {
        HeldWhy::Cap => {
            "it is over an operator limit (the size cap for one repository)".to_string()
        }
        HeldWhy::NoDefault => {
            "its code host reports no default branch, so lanternfish does not index it".to_string()
        }
        HeldWhy::DefaultNotIndexed {
            name,
            dropped: Some(r),
        } => format!("its default branch {name} is excluded from the index ({r})"),
        HeldWhy::DefaultNotIndexed {
            name,
            dropped: None,
        } => format!(
            "its default branch {name} has not been fetched (not fetched yet, or missing on \
             the code host)"
        ),
        HeldWhy::Excluded => {
            "every branch and tag of it is excluded from the index by policy or a cap".to_string()
        }
        HeldWhy::HostMaintenance => {
            "its code host reports it in maintenance, so lanternfish does not sync it".to_string()
        }
        HeldWhy::RefCap => "its list of branches and tags is over lanternfish's limit, so new \
             branches and tags are not indexed (those already indexed keep updating)"
            .to_string(),
        // A cause a newer version recorded: named to nobody.
        HeldWhy::Unknown => "its reason is not shown".to_string(),
    }
}

/// What a reader can do about a hold.
fn held_remedy(why: &HeldWhy) -> &'static str {
    match why {
        // Shrinking alone never ends a quarantine (R50): only an operator's
        // recovery does.
        HeldWhy::Cap => {
            "it does not clear by itself: an operator must recover it with lanternfish-daemon \
             unquarantine, once it fits under the limit"
        }
        HeldWhy::NoDefault => "nothing changes until the code host reports a default branch",
        HeldWhy::DefaultNotIndexed {
            dropped: Some(_), ..
        } => "nothing changes until the operator's ref policy or caps include the default branch",
        HeldWhy::DefaultNotIndexed { dropped: None, .. } => {
            "it clears once the default branch is fetched; if it lasts, the default on the code \
             host names a branch that does not exist"
        }
        HeldWhy::Excluded => {
            "the operator's index policy decides which branches and tags are indexed"
        }
        HeldWhy::HostMaintenance => {
            "it clears at the first successful sync after the code host ends the maintenance"
        }
        HeldWhy::RefCap => {
            "it clears at the first sync after the repository's list of branches and tags fits \
             the limit"
        }
        HeldWhy::Unknown => "if it lasts, ask the operator",
    }
}

/// The `refs_unnameable` entry of `skipped[]` (R117): `n` branches or tags
/// of `repo` whose names lanternfish cannot store, so they are not indexed.
/// A count scoped to the repo, never a name. Informational: a standing
/// state of the code host, not a shortfall of what the reader can see.
pub fn unnameable_skip(repo: &str, n: u32) -> Skipped {
    let mut s = Skipped::new(
        "refs_unnameable",
        SkipScope {
            repo: Some(repo.to_string()),
            ref_name: None,
        },
        "refs",
        format!(
            "at its last successful sync, the code host listed {n} branch{} or tag{} with a name lanternfish cannot store (not \
             UTF-8, too long, or a control character), so {} not indexed; content reachable \
             only from {} is not searched",
            if n == 1 { "" } else { "es" },
            if n == 1 { "" } else { "s" },
            if n == 1 { "it is" } else { "they are" },
            if n == 1 { "it" } else { "them" },
        ),
    );
    s.count = Some(u64::from(n));
    s
}

/// The `repo_held` entry of `skipped[]` (D37): a shortfall naming the
/// cause, and what is served.
pub fn held_skip(repo: &str, h: &RepoHeld) -> Skipped {
    let served = if h.served {
        match h.checked_at {
            Some(t) => format!(
                "lanternfish serves its last indexed content (its code host last checked at {})",
                crate::meta::rfc3339(t)
            ),
            None => "lanternfish serves its last indexed content".to_string(),
        }
    } else {
        "nothing of it is indexed".to_string()
    };
    Skipped::new(
        "repo_held",
        SkipScope {
            repo: Some(repo.to_string()),
            ref_name: None,
        },
        "scope",
        format!(
            "lanternfish holds this repository: {}; {served}; {}",
            held_cause(&h.why),
            held_remedy(&h.why)
        ),
    )
}

/// The cause of a host-made unavailability (D37).
fn unavailable_cause(why: Unavailable) -> &'static str {
    match why {
        Unavailable::Disabled => "its code host reports it disabled",
        Unavailable::NoCloneUrl => "its code host gives no clone URL for it",
    }
}

/// The `repo_unavailable` entry of `skipped[]` (D37): informational, never
/// a shortfall (the host serves nothing of it either).
pub fn unavailable_skip(repo: &str, why: Unavailable) -> Skipped {
    Skipped::new(
        "repo_unavailable",
        SkipScope {
            repo: Some(repo.to_string()),
            ref_name: None,
        },
        "scope",
        format!(
            "unavailable on its code host: {}; lanternfish serves nothing of it until the host \
             makes it available again",
            unavailable_cause(why)
        ),
    )
}

/// The single-target answer for such a repo.
fn unavailable_error(repo: &str, why: Unavailable) -> ToolError {
    ToolError::new(ErrorCode::UnknownRepo)
        .detail(format!(
            "repo {repo} is unavailable: {}; lanternfish serves nothing of it",
            unavailable_cause(why)
        ))
        .hint("nothing is served until the code host makes it available again")
}

/// The single-target answer for a held repo with nothing served (D37).
fn held_error(repo: &str, h: &RepoHeld) -> ToolError {
    ToolError::new(ErrorCode::RefNotIndexed)
        .detail(format!(
            "repo {repo} is not indexed: {}",
            held_cause(&h.why)
        ))
        .hint(held_remedy(&h.why))
}

impl Ctx {
    /// The profile of a ranked answer to this request under `setting`
    /// (ranking design §5.1): checked per request, against the pinned
    /// snapshot and this request's view; unknown fails closed to `strict`.
    pub fn rank_profile(&self, setting: crate::rank::ProfileSetting) -> Profile {
        setting.resolve(self.full_view)
    }

    /// The pinned snapshot's internal generation. **Internal**: only for
    /// state the server keeps and never sends (a ranked cursor's resume
    /// point, ranking design §5.4).
    pub(crate) fn internal_generation(&self) -> u64 {
        self.snap.internal_generation()
    }

    /// Whether an answer to this request names every cut.
    pub(crate) fn names_every_cut(&self) -> bool {
        self.names_every_cut
    }

    /// `why` as the arm serves it: on a frozen arm without `also`, for any
    /// tool, so that its answers stay as they were when it was frozen.
    /// Every envelope takes its reason through here.
    pub(crate) fn reason_as_served(
        &self,
        why: Option<crate::meta::TruncationReason>,
    ) -> Option<crate::meta::TruncationReason> {
        why.map(|mut t| {
            if !self.names_every_cut {
                t.also.clear();
            }
            t
        })
    }

    /// The view generation (§7.2).
    pub fn generation(&self) -> &str {
        &self.generation
    }

    /// The skip rules of this request's pinned snapshot.
    pub fn content_rules(&self) -> &lanternfish_core::SkipRules {
        self.snap.content_rules()
    }

    /// The snapshot token for this request (§7.3).
    pub fn snapshot_token(&self) -> &str {
        &self.token
    }

    /// When the permissions were last known good.
    pub fn perm_as_of(&self) -> SystemTime {
        self.view.perm_as_of()
    }

    /// The principal's view.
    pub fn view(&self) -> &VisibleView {
        &self.view
    }

    /// Record that this request scoped `repo` (for `index_lag_s`).
    pub(crate) fn note_scope(&self, repo: Option<&str>) {
        let mut g = self.lag_scope.lock().unwrap_or_else(|e| e.into_inner());
        let set = g.get_or_insert_with(BTreeSet::new);
        if let Some(r) = repo {
            set.insert(r.to_string());
        }
    }

    /// Widen a scoped request to every repo its answer names (second leak
    /// review): a graph or nav answer can cite repos it never resolved
    /// (an impact walk, a publisher in another repo, a claim's evidence).
    /// Walks `"repo"` fields and `repo@ref:path` cites. Never scopes an
    /// unscoped request, so it only ever adds disclosures. A name the
    /// principal cannot read changes nothing (no disclosure names it).
    pub fn widen_scope_to_answer(&self, v: &serde_json::Value) {
        use serde_json::Value;
        let mut g = self.lag_scope.lock().unwrap_or_else(|e| e.into_inner());
        let Some(set) = g.as_mut() else { return };
        fn walk(v: &Value, set: &mut BTreeSet<String>, under_repo: bool) {
            match v {
                Value::String(s) if under_repo => {
                    set.insert(s.clone());
                }
                Value::String(s) => {
                    if let Some((repo, rest)) = s.split_once('@')
                        && rest.contains(':')
                        && !repo.is_empty()
                        && !repo.contains(char::is_whitespace)
                    {
                        set.insert(repo.to_string());
                    }
                }
                Value::Array(a) => a.iter().for_each(|x| walk(x, set, false)),
                Value::Object(m) => {
                    for (k, x) in m {
                        walk(x, set, k == "repo");
                    }
                }
                _ => {}
            }
        }
        walk(v, set, false);
    }

    /// D37: this answer draws on repos it does not name (a dependency
    /// graph walk: dependents, publishers, parent POMs), so every
    /// shortfall of the view is in its scope (over-discloses only).
    pub fn see_whole_view(&self) {
        self.whole_view
            .store(true, std::sync::atomic::Ordering::Relaxed);
    }

    /// Is the visible repo `repo` within this request's scope (D37)? Every
    /// repo the request resolved or built into a scope; when it scoped
    /// nothing (a tool that reads no repo through [`Ctx`]), every repo of
    /// the view, which over-discloses rather than hiding a shortfall.
    pub fn in_scope(&self, repo: &str) -> bool {
        if self.whole_view.load(std::sync::atomic::Ordering::Relaxed) {
            return true;
        }
        let g = self.lag_scope.lock().unwrap_or_else(|e| e.into_inner());
        g.as_ref().is_none_or(|set| set.contains(repo))
    }

    /// Record that this request's answer is over the visible ref `h`
    /// (D37: a `ref_stale` ref outside it does not make it short).
    pub fn note_ref(&self, h: &RefHandle) {
        let (repo, name) = self.ref_name(h);
        let (repo, name) = (repo.to_string(), name.to_string());
        self.note_scope(Some(&repo));
        let mut g = self.ref_scope.lock().unwrap_or_else(|e| e.into_inner());
        g.insert((repo, name));
    }

    /// Record `repo` as in scope with only the refs noted by
    /// [`Ctx::note_ref`] (none if none): for an answer about the repository
    /// itself that lists none of its refs (`list_repos`), so the fail-safe
    /// "every ref of `repo`" of [`Ctx::ref_in_scope`] does not apply. An
    /// empty name never matches a ref (`canon::ref_name` refuses it).
    pub(crate) fn note_scope_refs_listed(&self, repo: &str) {
        self.note_scope(Some(repo));
        let mut g = self.ref_scope.lock().unwrap_or_else(|e| e.into_inner());
        g.insert((repo.to_string(), String::new()));
    }

    /// Take `repo` and its refs out of this request's scope again: for a
    /// row `list_repos` resolved and then cut for size, so the answer's
    /// scope is exactly the rows it lists.
    pub(crate) fn forget_scope(&self, repo: &str) {
        if let Some(set) = self
            .lag_scope
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .as_mut()
        {
            set.remove(repo);
        }
        self.ref_scope
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .retain(|(r, _)| r != repo);
    }

    /// Is the visible ref (`repo`, `name`) within this request's scope
    /// (D37)? A ref it noted. Fail-safe (second leak review): when it
    /// scoped nothing, every ref of the view; when it scoped `repo` but
    /// noted none of its refs, every ref of `repo`. Both over-disclose,
    /// never hide a shortfall.
    pub fn ref_in_scope(&self, repo: &str, name: &str) -> bool {
        if self.whole_view.load(std::sync::atomic::Ordering::Relaxed) {
            return true;
        }
        let in_repo = match self
            .lag_scope
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .as_ref()
        {
            None => return true,
            Some(set) => set.contains(repo),
        };
        let refs = self.ref_scope.lock().unwrap_or_else(|e| e.into_inner());
        refs.contains(&(repo.to_string(), name.to_string()))
            || (in_repo && !refs.iter().any(|(r, _)| r == repo))
    }

    /// `index_lag_s` (security-gaps §5.3): `None` when the visibility
    /// source does not track the index (static permissions); else the
    /// largest lag over the repos this request scoped, or over every
    /// visible repo when it scoped none yet. Only visible repos carry a
    /// lag, so a hidden repo never moves it.
    pub fn index_lag_s(&self) -> Option<u64> {
        let p = self.view.pending()?;
        let g = self.lag_scope.lock().unwrap_or_else(|e| e.into_inner());
        Some(match &*g {
            Some(set) => set.iter().map(|r| p.lag_of(r)).max().unwrap_or(0),
            None => p.lag_s.values().copied().max().unwrap_or(0),
        })
    }

    /// The pending ref `arg` names in the visible repo `repo` (consulted
    /// only where the answer would otherwise be `unknown_ref`).
    fn pending_ref(&self, repo: &str, arg: &str) -> Option<(String, PendingRef)> {
        let refs = self.view.pending()?.refs_of(repo)?;
        let parsed = canon::ref_arg(arg).ok()?;
        match &parsed {
            RefArg::Head => refs
                .iter()
                .find(|(_, p)| p.default)
                .map(|(n, p)| (n.clone(), *p)),
            _ => parsed
                .candidates()
                .into_iter()
                .find_map(|c| refs.get(&c).map(|p| (c.clone(), *p))),
        }
    }

    fn not_indexed_error(&self, repo: &str, name: Option<&str>, why: NotIndexed) -> ToolError {
        let what = match name {
            Some(n) => format!("ref {n:?} in {repo}"),
            None => format!("repo {repo}"),
        };
        let unfetched = name.is_none()
            && self
                .view
                .pending()
                .is_some_and(|p| p.unfetched_repos.contains(repo));
        let detail = match why {
            NotIndexed::Indexing if unfetched => {
                format!("{what} is known on its code host but not fetched yet")
            }
            NotIndexed::Indexing => format!(
                "{what} is synced, not yet indexed; about {} s behind",
                self.view.pending().map_or(0, |p| p.lag_of(repo)).max(1)
            ),
            NotIndexed::Dropped(r) => format!("{what} is not indexed by policy ({r})"),
        };
        let e = ToolError::new(ErrorCode::RefNotIndexed).detail(detail);
        match why {
            NotIndexed::Indexing => e.hint("retry after the lag; list_refs shows what is served"),
            NotIndexed::Dropped(_) => e,
        }
    }

    /// The repo-level `ref_not_indexed` skip of the pending repo `id`.
    pub(crate) fn repo_not_indexed_skip(&self, id: &str) -> Skipped {
        let mut sk = not_indexed_skip(id, None, NotIndexed::Indexing);
        if let Some(p) = self.view.pending() {
            if p.unfetched_repos.contains(id) {
                sk.suggested.hint = UNFETCHED_HINT.to_string();
            }
        }
        sk
    }

    fn repo_by_visible_id(&self, id: &str) -> Option<RepoLookup<'_>> {
        if let Some(i) = self.snap.repo_by_id(id)
            && self.repo_visible(i)
        {
            return Some(RepoLookup::Served(RepoHandle { id: i }));
        }
        let p = self.view.pending()?;
        if let Some(h) = p.held_repos.get(id).filter(|h| !h.served) {
            Some(RepoLookup::Held(h))
        } else if let Some(w) = p.unavailable_repos.get(id) {
            Some(RepoLookup::Unavailable(*w))
        } else if let Some(day) = p.behind_repos.get(id) {
            Some(RepoLookup::Behind(*day))
        } else if p.unindexed_repos.contains(id) || p.refs.contains_key(id) {
            Some(RepoLookup::Pending)
        } else if p.empty_repos.contains(id) {
            Some(RepoLookup::Empty)
        } else {
            None
        }
    }

    /// Resolve across all readable ids before classifying the result. A repo can
    /// appear in several pending sets, but counts only once in a shorthand.
    fn lookup_repo(&self, arg: &str) -> Result<(String, RepoLookup<'_>), ToolError> {
        let id = canon::repo_id(arg)?;
        if let Some(found) = self.repo_by_visible_id(id) {
            return Ok((id.to_string(), found));
        }
        let suffix = canon::repo_shorthand_suffix(id).ok_or_else(|| unknown_repo(arg))?;
        let mut hits: BTreeSet<String> = self
            .visible_repos()
            .into_iter()
            .map(|r| self.repo_name(&r).to_string())
            .filter(|r| r.ends_with(&suffix))
            .collect();
        if let Some(p) = self.view.pending() {
            hits.extend(
                p.unindexed_repos
                    .iter()
                    .chain(p.refs.keys())
                    .chain(p.held_repos.keys())
                    .chain(p.unavailable_repos.keys())
                    .chain(p.behind_repos.keys())
                    .chain(&p.empty_repos)
                    .filter(|r| r.ends_with(&suffix))
                    .cloned(),
            );
        }
        if hits.len() > 1 {
            return Err(unknown_repo(arg).hint(format!(
                "ambiguous shorthand; use one of: {}",
                hits.into_iter()
                    .take(HINT_NAMES)
                    .collect::<Vec<_>>()
                    .join(", ")
            )));
        }
        let id = hits.into_iter().next().ok_or_else(|| unknown_repo(arg))?;
        let found = self
            .repo_by_visible_id(&id)
            .ok_or_else(|| unknown_repo(arg))?;
        Ok((id, found))
    }

    pub(crate) fn is_behind(&self, arg: &str) -> bool {
        self.lookup_repo(arg).is_ok_and(|(id, _)| {
            self.view
                .pending()
                .is_some_and(|p| p.behind_repos.contains_key(&id))
        })
    }

    pub fn is_held(&self, arg: &str) -> bool {
        self.lookup_repo(arg).is_ok_and(|(id, _)| {
            self.view
                .pending()
                .is_some_and(|p| p.held_repos.contains_key(&id))
        })
    }

    fn repo_visible(&self, repo: u32) -> bool {
        self.snap.repos()[repo as usize]
            .refs
            .iter()
            .any(|&r| self.view.contains(r))
    }

    /// Visible repos, by id.
    pub fn visible_repos(&self) -> Vec<RepoHandle> {
        let repos = self.snap.repos();
        let mut v: Vec<RepoHandle> = (0..repos.len() as u32)
            .filter(|&r| self.repo_visible(r))
            .map(|id| RepoHandle { id })
            .collect();
        v.sort_by(|a, b| repos[a.id as usize].id.cmp(&repos[b.id as usize].id));
        v
    }

    /// The id of a visible repo.
    pub fn repo_name(&self, r: &RepoHandle) -> &str {
        &self.snap.repos()[r.id as usize].id
    }

    /// Resolve a repo argument (§4.1): an exact visible `repo_id`, else an
    /// `owner/name` shorthand matching exactly one visible repo. Invisible
    /// and nonexistent repos give the identical `unknown_repo`.
    pub fn resolve_repo(&self, arg: &str) -> Result<RepoHandle, ToolError> {
        let (id, found) = self.lookup_repo(arg)?;
        self.note_scope(Some(&id));
        match found {
            RepoLookup::Served(repo) => Ok(repo),
            RepoLookup::Held(h) => Err(held_error(&id, h)),
            RepoLookup::Unavailable(w) => Err(unavailable_error(&id, w)),
            RepoLookup::Behind(day) => Err(ToolError::new(ErrorCode::RefNotIndexed)
                .detail(format!("repo {id}: {}", crate::meta::behind_hint(day)))),
            RepoLookup::Pending => Err(self.not_indexed_error(&id, None, NotIndexed::Indexing)),
            RepoLookup::Empty => Err(empty_repo(&id)),
        }
    }

    /// Visible refs of a visible repo, by name.
    pub fn visible_refs(&self, repo: &RepoHandle) -> Vec<RefHandle> {
        self.snap.repos()[repo.id as usize]
            .refs
            .iter()
            .filter_map(|&r| self.view.handle(r))
            .collect()
    }

    /// The repo's default branch, only if it is visible.
    pub fn default_ref(&self, repo: &RepoHandle) -> Option<RefHandle> {
        self.snap.repos()[repo.id as usize]
            .default_ref
            .and_then(|d| self.view.handle(d))
    }

    /// `(repo id, full ref name)` of a visible ref.
    pub fn ref_name(&self, rf: &RefHandle) -> (&str, &str) {
        let r = &self.snap.refs()[rf.id() as usize];
        (&self.snap.repos()[r.repo as usize].id, &r.name)
    }

    /// The stored per-reason skip counts of a visible ref (R114 stage
    /// B); `None`: unknown for this generation.
    pub fn ref_skip_counts(&self, rf: &RefHandle) -> Option<&lanternfish_index::SkipCounts> {
        self.snap.ref_skip_counts(rf.id())
    }

    /// The pinned commit of a visible ref (`indexed_commit`).
    pub fn indexed_commit(&self, rf: &RefHandle) -> &str {
        &self.snap.refs()[rf.id() as usize].commit
    }

    fn unknown_ref(&self, repo: &RepoHandle, arg: &str) -> ToolError {
        let names: Vec<&str> = self
            .visible_refs(repo)
            .iter()
            .take(HINT_NAMES)
            .map(|h| self.ref_name(h).1)
            .collect();
        let e = ToolError::new(ErrorCode::UnknownRef).detail(format!(
            "no visible ref {arg:?} in {}",
            self.repo_name(repo)
        ));
        if names.is_empty() {
            e
        } else {
            e.hint(format!("visible refs: {}", names.join(", ")))
        }
    }

    /// Resolve a ref argument (§4.2) against the visible refs of `repo`.
    /// A bare name prefers the branch; both visible is `ambiguous_ref`; an
    /// invisible sibling is never revealed.
    pub fn resolve_ref(&self, repo: &RepoHandle, arg: &str) -> Result<RefHandle, ToolError> {
        // A4: `HEAD` names the store's default branch where it moved.
        // Every ref handed out is recorded (D37 `ref_stale` scope; second
        // leak review: the moved-head path returned before recording).
        let r = match self.moved_head(repo, arg) {
            Some(r) => r.map_err(|(full, p)| {
                self.not_indexed_error(self.repo_name(repo), Some(&full), p.why)
            }),
            None => self.resolve_served_ref(repo, arg),
        };
        if let Ok(h) = &r {
            self.note_ref(h);
        }
        r.map_err(|e| {
            if e.code != ErrorCode::UnknownRef {
                return e;
            }
            // TM-G10: visible, synced, not served yet (or dropped).
            let name = self.repo_name(repo);
            match self.pending_ref(name, arg) {
                Some((full, p)) => self.not_indexed_error(name, Some(&full), p.why),
                None => e,
            }
        })
    }

    /// `HEAD` of `repo` where the store's default branch is not the served
    /// generation's default (index-lag port A4): the new default when it
    /// is served and visible, else that ref as pending. `None` when `arg`
    /// is not `HEAD` or the default did not move. Only a visible new
    /// default is ever in the pending view, so a hidden one changes nothing.
    fn moved_head(
        &self,
        repo: &RepoHandle,
        arg: &str,
    ) -> Option<Result<RefHandle, (String, PendingRef)>> {
        let new = self
            .view
            .pending()?
            .default_moved
            .get(self.repo_name(repo))?;
        if !matches!(canon::ref_arg(arg).ok()?, RefArg::Head) {
            return None;
        }
        if let Some(h) = self
            .snap
            .ref_by_name(repo.id, new)
            .and_then(|r| self.view.handle(r))
        {
            return Some(Ok(h));
        }
        let p = self
            .pending_ref(self.repo_name(repo), new)
            .map(|(_, p)| p)
            .unwrap_or(PendingRef {
                why: NotIndexed::Indexing,
                default: true,
            });
        Some(Err((new.clone(), p)))
    }

    /// The default branch the default scope uses: the store's where it
    /// moved (A4), else the served default. A moved default that the
    /// policy or a cap drops is never a whole-repo shortfall (security-gaps
    /// §9 O4: it would be a standing one); the scope keeps the served
    /// default, and `HEAD` alone names the drop.
    fn scope_default(&self, r: &RepoHandle) -> Result<RefHandle, Option<(String, PendingRef)>> {
        match self.moved_head(r, "HEAD") {
            Some(Err((_, p))) if matches!(p.why, NotIndexed::Dropped(_)) => {}
            Some(x) => return x.map_err(Some),
            None => {}
        }
        match self.default_ref(r) {
            Some(h) => Ok(h),
            None => Err(self.pending_ref(self.repo_name(r), "HEAD")),
        }
    }

    fn resolve_served_ref(&self, repo: &RepoHandle, arg: &str) -> Result<RefHandle, ToolError> {
        let parsed = canon::ref_arg(arg)?;
        let find = |full: &str| {
            self.snap
                .ref_by_name(repo.id, full)
                .and_then(|r| self.view.handle(r))
        };
        match &parsed {
            RefArg::Head => self
                .default_ref(repo)
                .ok_or_else(|| self.unknown_ref(repo, arg)),
            RefArg::Full(f) => find(f).ok_or_else(|| self.unknown_ref(repo, arg)),
            RefArg::Bare(_) => {
                let found: Vec<RefHandle> =
                    parsed.candidates().iter().filter_map(|c| find(c)).collect();
                match found.as_slice() {
                    [one] => Ok(*one),
                    [] => Err(self.unknown_ref(repo, arg)),
                    many => Err(ToolError::new(ErrorCode::AmbiguousRef)
                        .detail(format!("{arg:?} names both a branch and a tag"))
                        .hint(format!(
                            "use one of: {}",
                            many.iter()
                                .map(|h| self.ref_name(h).1)
                                .collect::<Vec<_>>()
                                .join(", ")
                        ))),
                }
            }
        }
    }

    /// The budgets in force.
    pub fn budgets(&self) -> &Budgets {
        &self.budgets
    }

    /// The budget profile every answer names (`None`: the default, never
    /// named).
    pub fn budget_profile(&self) -> Option<&'static str> {
        self.budget_profile
    }

    fn repos_of(
        &self,
        repos: Option<&[String]>,
        keep: &dyn Fn(&str) -> bool,
        skipped: &mut Vec<Skipped>,
    ) -> Result<Vec<RepoHandle>, ToolError> {
        let mut out = Vec::new();
        self.note_scope(None);
        match repos {
            None => {
                out = self.visible_repos();
                // TM-G10: visible repos with no served ref yet.
                if let Some(p) = self.view.pending() {
                    for id in &p.unindexed_repos {
                        if keep(id)
                            && !p.held_repos.contains_key(id)
                            && !p.behind_repos.contains_key(id)
                        {
                            self.note_scope(Some(id));
                            skipped.push(self.repo_not_indexed_skip(id));
                        }
                    }
                    // D37: held repos with nothing served are in the
                    // scope; their `repo_held` entry comes with the
                    // view's disclosures.
                    for (id, _) in p.held_repos.iter().filter(|(_, h)| !h.served) {
                        if keep(id) {
                            self.note_scope(Some(id));
                        }
                    }
                    for id in p.behind_repos.keys().filter(|id| keep(id)) {
                        self.note_scope(Some(id));
                    }
                    // D37: so are host-unavailable repos (informational).
                    for id in p.unavailable_repos.keys() {
                        if keep(id) {
                            self.note_scope(Some(id));
                        }
                    }
                }
            }
            Some(list) => {
                for arg in list {
                    let error = match self.lookup_repo(arg) {
                        Ok((id, found)) => {
                            if !keep(&id) {
                                continue;
                            }
                            self.note_scope(Some(&id));
                            match found {
                                RepoLookup::Served(repo) => {
                                    if !out.contains(&repo) {
                                        out.push(repo);
                                    }
                                    continue;
                                }
                                RepoLookup::Pending => {
                                    skipped.push(self.repo_not_indexed_skip(&id));
                                    continue;
                                }
                                RepoLookup::Empty => empty_repo(&id),
                                // Each carries its own scoped view disclosure.
                                RepoLookup::Behind(_)
                                | RepoLookup::Held(_)
                                | RepoLookup::Unavailable(_) => continue,
                            }
                        }
                        Err(e) if e.code == ErrorCode::InvalidRepo => return Err(e),
                        Err(e) => e,
                    };
                    skipped.push(Skipped::new("unknown_ref", SkipScope {
                        repo: Some(arg.clone()), ref_name: None,
                    }, "scope", error.hint.unwrap_or_else(||
                        "no visible repo with that id; repo ids are full, e.g. host/owner/name".to_string()
                    )));
                }
            }
        }
        out.retain(|r| keep(self.repo_name(r)));
        for r in &out {
            self.note_scope(Some(self.repo_name(r)));
        }
        Ok(out)
    }

    /// R117: the `refs_unnameable` entry of the visible repo `repo`, when
    /// its code host advertised refs lanternfish cannot name (the pending
    /// view holds it only for a reader of the whole repo).
    pub fn unnameable_skip(&self, repo: &RepoHandle) -> Option<Skipped> {
        let name = self.repo_name(repo);
        let n = *self.view.pending()?.unnameable_refs.get(name)?;
        Some(unnameable_skip(name, n))
    }

    /// `ref_not_indexed` entries for the refs of the visible repo `repo`
    /// that are being indexed and pass `keep` (`list_refs`; TM-G10).
    /// Policy drops are disclosed for exact names only (§9 O4).
    pub fn pending_skips(&self, repo: &RepoHandle, keep: &dyn Fn(&str) -> bool) -> Vec<Skipped> {
        let name = self.repo_name(repo);
        self.view
            .pending()
            .and_then(|p| p.refs_of(name))
            .into_iter()
            .flatten()
            .filter(|(n, p)| p.why == NotIndexed::Indexing && keep(n))
            .map(|(n, p)| not_indexed_skip(name, Some(n), p.why))
            .collect()
    }

    fn ref_names_hint(&self, repo: &RepoHandle) -> String {
        self.visible_refs(repo)
            .iter()
            .take(HINT_NAMES)
            .map(|h| self.ref_name(h).1)
            .collect::<Vec<_>>()
            .join(", ")
    }

    /// The default scope: each repo's default branch. A visible repo whose
    /// default branch is not visible is a `no_visible_default` skip with a
    /// hint listing its visible refs, never a silent drop. `repos = None`
    /// means every visible repo; unknown repos are `unknown_ref` skips.
    ///
    /// Panics on a syntactically invalid repo argument (tests and embedders
    /// pass valid ids; the tools use [`Ctx::scope_where`], which returns
    /// the error).
    pub fn default_scope(&self, repos: Option<&[String]>) -> Scope {
        self.scope_where(repos, None, &|_| true)
            .expect("default_scope: invalid repo argument")
    }

    /// Every visible ref of the given repos (`None`: all visible repos).
    /// Panics like [`Ctx::default_scope`].
    pub fn all_refs_scope(&self, repos: Option<&[String]>) -> Scope {
        let all = ["refs/**".to_string()];
        self.scope_where(repos, Some(&all), &|_| true)
            .expect("all_refs_scope: invalid repo argument")
    }

    /// Build a scope (design §4.2): `repos` as in [`Ctx::default_scope`],
    /// dropping repos for which `keep` is false (a `repo:` filter) before
    /// any skip is computed; `refs = None` is each repo's default branch,
    /// else the list is applied per repo, over **visible refs only**:
    ///
    /// - an exact ref (`main`, `heads/x`, `refs/tags/v1`, `HEAD`) adds that
    ///   ref where it resolves;
    /// - a glob (`refs/heads/release/*`) adds the matching refs, and `!glob`
    ///   removes them; a list of only `!` globs starts from every visible
    ///   ref;
    /// - an entry that matches in no repo of the scope is one `unknown_ref`
    ///   skip echoing the caller's string (never a list of what exists,
    ///   except the visible refs of a single scoped repo).
    ///
    /// Syntax errors and `ambiguous_ref` are errors.
    pub fn scope_where(
        &self,
        repos: Option<&[String]>,
        refs: Option<&[String]>,
        keep: &dyn Fn(&str) -> bool,
    ) -> Result<Scope, ToolError> {
        enum Sel {
            Exact(String),
            Glob(canon::RefGlob),
        }
        let sels: Option<Vec<Sel>> = match refs {
            None => None,
            Some(list) => Some(
                list.iter()
                    .map(|a| {
                        if a.starts_with('!') || a.contains('*') {
                            canon::ref_glob(a).map(Sel::Glob)
                        } else {
                            canon::ref_arg(a).map(|_| Sel::Exact(a.clone()))
                        }
                    })
                    .collect::<Result<_, _>>()?,
            ),
        };
        let mut skipped = Vec::new();
        let repo_list = self.repos_of(repos, keep, &mut skipped)?;
        let mut out = Vec::new();
        match &sels {
            None => {
                // A1: a visible repo with no branch or tag has no default
                // to search. Listed so it is not silently absent; not a
                // shortfall (nothing in it is missing).
                if repos.is_none()
                    && let Some(p) = self.view.pending()
                {
                    let empty = p
                        .empty_repos
                        .iter()
                        .filter(|id| !p.behind_repos.contains_key(*id))
                        .map(|id| {
                            (
                                id,
                                "the repository has no branches or tags on its code host",
                            )
                        });
                    for (id, hint) in empty.filter(|(id, _)| keep(id)) {
                        skipped.push(Skipped::new(
                            "no_visible_default",
                            SkipScope {
                                repo: Some(id.clone()),
                                ref_name: None,
                            },
                            "refs",
                            hint.to_string(),
                        ));
                    }
                }
                for r in &repo_list {
                    match self.scope_default(r) {
                        Ok(h) => out.push(h),
                        Err(pending) => match pending {
                            Some((full, p)) => skipped.push(not_indexed_skip(
                                self.repo_name(r),
                                Some(&full),
                                p.why,
                            )),
                            None => skipped.push(Skipped::new(
                                "no_visible_default",
                                SkipScope {
                                    repo: Some(self.repo_name(r).to_string()),
                                    ref_name: None,
                                },
                                "refs",
                                format!("pass refs: one of {}", self.ref_names_hint(r)),
                            )),
                        },
                    }
                }
            }
            Some(sels) => {
                let mut matched = vec![false; sels.len()];
                let only_neg = sels.iter().all(|s| matches!(s, Sel::Glob(g) if g.negated));
                for r in &repo_list {
                    let visible = self.visible_refs(r);
                    let mut set: Vec<RefHandle> = if only_neg {
                        visible.clone()
                    } else {
                        Vec::new()
                    };
                    for (i, sel) in sels.iter().enumerate() {
                        match sel {
                            Sel::Exact(arg) => match self.resolve_ref(r, arg) {
                                Ok(h) => {
                                    matched[i] = true;
                                    if !set.contains(&h) {
                                        set.push(h);
                                    }
                                }
                                Err(e) if e.code == ErrorCode::AmbiguousRef => return Err(e),
                                Err(_) => {
                                    if let Some((full, p)) =
                                        self.pending_ref(self.repo_name(r), arg)
                                    {
                                        matched[i] = true;
                                        skipped.push(not_indexed_skip(
                                            self.repo_name(r),
                                            Some(&full),
                                            p.why,
                                        ));
                                    }
                                }
                            },
                            Sel::Glob(g) if g.negated => {
                                matched[i] = true;
                                set.retain(|h| !g.matches(self.ref_name(h).1));
                            }
                            Sel::Glob(g) => {
                                for h in &visible {
                                    if g.matches(self.ref_name(h).1) {
                                        matched[i] = true;
                                        if !set.contains(h) {
                                            set.push(*h);
                                        }
                                    }
                                }
                            }
                        }
                    }
                    out.extend(set);
                    // R117: a glob could select refs whose names cannot be
                    // stored; their count is told, scoped to the repo.
                    if sels.iter().any(|s| matches!(s, Sel::Glob(_)))
                        && let Some(s) = self.unnameable_skip(r)
                    {
                        skipped.push(s);
                    }
                    // TM-G10: refs being indexed that the globs select, in
                    // the same order of adds and removes. Policy drops are
                    // disclosed for exact names only (§9 O4).
                    let pending = self
                        .view
                        .pending()
                        .and_then(|p| p.refs_of(self.repo_name(r)));
                    for (name, p) in pending.into_iter().flatten() {
                        if p.why != NotIndexed::Indexing {
                            continue;
                        }
                        let mut inc = only_neg;
                        let mut hit = Vec::new();
                        for (i, sel) in sels.iter().enumerate() {
                            if let Sel::Glob(g) = sel
                                && g.matches(name)
                            {
                                inc = !g.negated;
                                if !g.negated {
                                    hit.push(i);
                                }
                            }
                        }
                        if inc {
                            for i in hit {
                                matched[i] = true;
                            }
                            skipped.push(not_indexed_skip(self.repo_name(r), Some(name), p.why));
                        }
                    }
                }
                let single = (repo_list.len() == 1).then(|| repo_list[0]);
                for (i, arg) in refs.unwrap_or_default().iter().enumerate() {
                    if !matched[i] && !repo_list.is_empty() {
                        skipped.push(Skipped::new(
                            "unknown_ref",
                            SkipScope {
                                repo: single.map(|r| self.repo_name(&r).to_string()),
                                ref_name: Some(arg.clone()),
                            },
                            "refs",
                            match single {
                                Some(r) => format!("visible refs: {}", self.ref_names_hint(&r)),
                                None => "no visible ref matches; list_refs shows the visible refs"
                                    .to_string(),
                            },
                        ));
                    }
                }
            }
        }
        for h in &out {
            self.note_ref(h);
        }
        Ok(Scope {
            ctx: self.nonce,
            refs: out,
            skipped,
        })
    }

    /// Run one pattern over `scope` (design §5.2): `k = None` is
    /// exhaustive (batch class). The query's own `filters.repo` and `k` are
    /// ignored; build the scope with [`Ctx::default_scope`] /
    /// [`Ctx::all_refs_scope`] instead.
    pub fn search(
        &self,
        q: &Query,
        scope: &Scope,
        k: Option<usize>,
    ) -> Result<SearchOutcome, ToolError> {
        let prog = Program::single(q.clone())?;
        self.run(&prog, scope, &RunOpts::new(k))
    }

    /// Run a program over `scope` (design §5.2, ACL before k, budgets and
    /// counts).
    pub fn run(
        &self,
        prog: &Program,
        scope: &Scope,
        opts: &RunOpts,
    ) -> Result<SearchOutcome, ToolError> {
        self.run_spans(prog, scope, opts, None)
    }

    /// [`Ctx::run`]; with `spans: Some(n)`, each group's [`Group::spans`]
    /// too, for its first `n` lines (lane `list-tree-cursor`, web-ui.md
    /// Q5): the matches of the positive atoms that held in the group's
    /// document, found in each matching line by the regex that verified
    /// it. Only with line text and without a [`PostVerify`] (whose lines
    /// are not the atoms'): otherwise an internal error. An alt backend,
    /// or an engine whose matchers report no spans, refuses them
    /// ([`spans_unavailable`]) whatever the scope, before any document is
    /// read. The work is the shown matching lines' only, of the documents
    /// whose text is built.
    pub fn run_spans(
        &self,
        prog: &Program,
        scope: &Scope,
        opts: &RunOpts,
        spans: Option<usize>,
    ) -> Result<SearchOutcome, ToolError> {
        if opts.k == Some(0) {
            return Err(ToolError::new(ErrorCode::InvalidQuery).detail("k must be at least 1"));
        }
        // A scope from another ctx would name refs of another snapshot or
        // view; refusing it is the only answer that is neither silently
        // short nor a search of the wrong refs.
        if scope.ctx != self.nonce || scope.refs.iter().any(|h| !self.view.contains(h.id())) {
            return Err(ToolError::internal());
        }
        let mut out = SearchOutcome {
            groups: Vec::new(),
            complete: true,
            truncation: None,
            skipped: scope.skipped.clone(),
            inexact: Vec::new(),
            repo_capped: false,
            stats: SearchStats::default(),
            timed_out: false,
            past_k: false,
            verified: Vec::new(),
        };
        if opts.per_repo_limit == Some(0) {
            return Err(
                ToolError::new(ErrorCode::InvalidQuery).detail("per_repo_limit must be at least 1")
            );
        }
        if spans.is_some() {
            if self.backend.is_some() {
                return Err(spans_unavailable());
            }
            if !opts.line_text || opts.post.is_some() {
                return Err(ToolError::internal());
            }
        }
        let refs: RoaringBitmap = scope.refs.iter().map(RefHandle::id).collect();
        if refs.is_empty() {
            // The refusal does not depend on the scope (`run_inner` makes
            // it for a non-empty one).
            if spans.is_some() {
                let plans: Vec<crate::snapshot::Plan> = prog
                    .atoms()
                    .iter()
                    .map(|q| self.snap.plan(q))
                    .collect::<anyhow::Result<_>>()
                    .map_err(|_| crate::oplog::internal_at("core.plan", "index_read"))?;
                if !spans_reported(prog, &plans) {
                    return Err(spans_unavailable());
                }
            }
            return Ok(out);
        }
        if opts.rank.is_some() {
            // Ranked order runs on this engine only (ranking design §8.7),
            // and a post-verify check carries its own score.
            if self.backend.is_some() {
                return Err(ToolError::new(ErrorCode::InvalidArgument)
                    .detail("ranked order is not available on this server's search backend")
                    .hint("drop order, or use order: \"canonical\""));
            }
            if opts.post.is_some() {
                return Err(ToolError::internal());
            }
        }
        if let Some(b) = &self.backend {
            return b.run(self, prog, scope, opts);
        }
        match self.run_inner(prog, &refs, opts, spans, &mut out) {
            Ok(()) => Ok(out),
            Err(Fail::Tool(e)) => Err(e),
            Err(Fail::Internal) => Err(ToolError::internal()),
        }
    }

    /// Steps 2 to 5 of §5.2: plans, V = C ∩ VB(P) ∩ scope with in-scope
    /// occurrences passing the filters, in canonical order, and the
    /// post-ACL candidate counters.
    ///
    /// `dup_repos`: also count each doc's distinct repos over every live
    /// occurrence (`open` ranking only; never under `strict`).
    fn candidates(
        &self,
        prog: &Program,
        refs: &RoaringBitmap,
        stats: &mut SearchStats,
        dup_repos: bool,
    ) -> Result<Candidates, Fail> {
        let snap = self.snap.as_ref();
        let plans: Vec<Plan> = prog
            .atoms()
            .iter()
            .map(|q| snap.plan(q))
            .collect::<anyhow::Result<_>>()?;
        let atom_cands: Vec<Option<RoaringBitmap>> = plans
            .iter()
            .map(|p| p.cands.as_ref().map(|c| c.iter().copied().collect()))
            .collect();
        let vb = snap.docs_of_refs(refs)?;
        // V = C ∩ VB(P) ∩ scope. Everything after this line sees only V.
        let visible: RoaringBitmap = match formula_cands(prog.content(), &atom_cands) {
            None => (*vb).clone(),
            Some(c) => c & &*vb,
        };

        // In-scope occurrences passing the filters, keyed canonically.
        let mut ex = snap.expander()?;
        let mut occ_buf = Vec::new();
        let mut order: Vec<(Key, u32, KeyedOccs)> = Vec::new();
        let mut repos: HashMap<u32, u64> = HashMap::new();
        let mut seen: Vec<u32> = Vec::new();
        for doc in &visible {
            occ_buf.clear();
            ex.occurrences(doc, &mut occ_buf)?;
            if dup_repos {
                // Every occurrence the expander returns is on a live ref
                // (deleted refs and tombstoned paths have none).
                seen.clear();
                seen.extend(occ_buf.iter().map(|o| snap.refs()[o.ref_id as usize].repo));
                seen.sort_unstable();
                seen.dedup();
                repos.insert(doc, seen.len() as u64);
            }
            let mut v: KeyedOccs = Vec::new();
            for &o in &occ_buf {
                if !refs.contains(o.ref_id) {
                    continue;
                }
                let rinfo = &snap.refs()[o.ref_id as usize];
                let repo = &snap.repos()[rinfo.repo as usize].id;
                if prog.occ_passes(repo, snap.path(o.path_id)?) {
                    v.push((snap.group_order_key(o)?, o));
                }
            }
            v.sort_unstable();
            if let Some(&(key, _)) = v.first() {
                order.push((key, doc, v));
            }
        }
        // Always canonical: doc ids depend on invisible repos, so any cut
        // (k, budget, deadline) in doc-id order would leak. Min keys are
        // unique per doc (one (ref, path) holds one blob).
        order.sort_unstable_by_key(|(key, _, _)| *key);
        for (_, doc, _) in &order {
            stats.candidate_bytes += snap.content_len(*doc)?;
        }
        stats.candidate_docs = order.len() as u64;
        Ok(Candidates {
            plans,
            atom_cands,
            order,
            repos,
        })
    }

    fn run_inner(
        &self,
        prog: &Program,
        refs: &RoaringBitmap,
        opts: &RunOpts,
        match_spans: Option<usize>,
        out: &mut SearchOutcome,
    ) -> Result<(), Fail> {
        let snap = self.snap.as_ref();
        // `open`-only inputs (ranking R2) are read only when the profile is
        // `open` and the table has `open` terms; under `strict` none of
        // them is computed.
        let open = opts.rank.filter(RankOpts::reads_open);
        let Candidates {
            plans,
            atom_cands,
            order,
            repos: dup_repos,
        } = self.candidates(
            prog,
            refs,
            &mut out.stats,
            open.is_some_and(|r| r.weights.w_dup > 0),
        )?;
        // Spans from every matcher or none: refused before any document is
        // read, never answered without them.
        if match_spans.is_some() && !spans_reported(prog, &plans) {
            return Err(Fail::Tool(spans_unavailable()));
        }
        let broken = std::cell::Cell::new(false);
        // `open`'s corpus idf and `avgdl` (§3.2) over the generation's live
        // docs, before the clock like the candidates.
        let corpus = match open.filter(|r| r.weights.open_corpus) {
            Some(_) => {
                let live = snap.live_stats()?;
                let idfs = (0..plans.len())
                    .filter(|&i| prog.is_positive(i))
                    .map(|i| crate::rank::idf(live.n(), live.df(atom_cands[i].as_ref())))
                    .collect();
                Some(crate::rank::OpenCorpus {
                    idfs,
                    avgdl: live.avgdl(),
                })
            }
            None => None,
        };
        // The wall-time budget runs from here: everything above read
        // postings and occurrences of content the principal cannot see,
        // and its timing must not decide 200 vs `budget` (admission.rs).
        // It pauses when this run returns, so a later search of the same
        // call plans off the clock.
        let _clock = ClockRun::start(&opts.cancel, self.budgets.wall(opts.class));
        if opts.k.is_none()
            && opts.class == Class::Interactive
            && out.stats.candidate_bytes > self.budgets.candidate_bytes
        {
            return Err(Fail::Tool(
                ToolError::new(ErrorCode::UseBatch)
                    .detail("an exhaustive search this broad runs in the batch class")
                    .hint("pass k, narrow the scope, or use mode=repo_counts"),
            ));
        }
        let verify_cap = self.budgets.verify_bytes(opts.class);
        let repo_of = |ref_id: u32| snap.refs()[ref_id as usize].repo;
        // Ranked order, phase A (ranking design §4.2): every doc of V is
        // verified in the same canonical order, with no k stop and no
        // `dominated` skip, and every verified group is scored and offered
        // to the selector. Canonical order is untouched below.
        let rank = opts.rank;
        let spans = match &rank {
            Some(_) => Some(crate::rank::Spans::new(prog)?),
            None => None,
        };
        let mut ranked = rank.map(|_| ranked::Ranked::new(opts.k, opts.per_repo_limit));
        // Nav availability is generation-wide and fixed at open (nav.md
        // §6.5): the definition term reads it, never a per-doc state.
        let nav = rank.is_some() && snap.nav_available();
        let mut caps = match rank {
            None => opts.per_repo_limit.map(RepoCaps::new),
            Some(_) => None,
        };
        // Matching lines of each positive atom (BM25 tf), per doc.
        let mut tfs: Vec<u64> = Vec::new();

        // Top-k holds k + 1 groups so `k_limit` is reported exactly when
        // more than k groups match. Under `per_repo_limit` it holds the
        // surviving groups instead (`RepoCaps`).
        let target = opts.k.map(|k| k + 1);
        let mut heap: BinaryHeap<Key> = BinaryHeap::new();
        let mut groups: Vec<(Key, Group)> = Vec::new();
        let mut buf = Vec::new();
        let mut truth = vec![false; plans.len()];
        let mut stopped_at = None;
        // Why verification stopped early: the byte budget, or the time
        // budget (checked per document and inside one, per verifier
        // window).
        let mut timed_out = false;
        let stop = || opts.cancel.check().is_some();
        for (idx, (min_key, doc, occs)) in order.iter().enumerate() {
            if let Some(t) = target.filter(|_| rank.is_none()) {
                let top = match &caps {
                    None => (heap.len() >= t).then(|| heap.peek().copied()).flatten(),
                    Some(c) => c.nth_survivor(t - 1),
                };
                // Every later group has a key of at least `min_key`: with
                // k + 1 surviving groups below it, none can enter the
                // first k (a later group only ever displaces a group of
                // its own repo with a larger key, design §17.2).
                if top.is_some_and(|top| *min_key > top) {
                    break;
                }
            }
            if let Some(c) = &caps
                && occs
                    .iter()
                    .all(|(key, o)| c.dominated(repo_of(o.ref_id), *key))
            {
                // Every occurrence lies past the first N groups of a repo
                // that already has N + 1: nothing to verify or charge.
                continue;
            }
            match opts.cancel.check() {
                Some(Stop::Cancelled) => {
                    return Err(Fail::Tool(ToolError::new(ErrorCode::Cancelled)));
                }
                Some(Stop::Deadline) => {
                    stopped_at = Some(idx);
                    timed_out = true;
                    break;
                }
                None => {}
            }
            let content = snap.content(*doc)?;
            let len = content.len() as u64;
            if out.stats.verified_bytes + len > verify_cap {
                stopped_at = Some(idx);
                break;
            }
            out.stats.verified_bytes += len;
            out.stats.verified_docs += 1;
            let mut lines: BTreeMap<u64, Range<usize>> = BTreeMap::new();
            let mut halted = false;
            tfs.clear();
            for (i, plan) in plans.iter().enumerate() {
                truth[i] = false;
                if prog.is_positive(i) {
                    tfs.push(0);
                }
                if atom_cands[i].as_ref().is_some_and(|c| !c.contains(*doc)) {
                    continue;
                }
                buf.clear();
                if !plan.matcher.matching_lines_until(content, &mut buf, &stop) {
                    // Stopped inside this document: it is not verified,
                    // whatever its atoms found so far.
                    halted = true;
                    break;
                }
                truth[i] = !buf.is_empty();
                if prog.is_positive(i) {
                    if let Some(t) = tfs.last_mut() {
                        *t = buf.len() as u64;
                    }
                    for (n, r) in buf.drain(..) {
                        lines.entry(n).or_insert(r);
                    }
                }
            }
            if halted {
                out.stats.verified_bytes -= len;
                out.stats.verified_docs -= 1;
                if opts.cancel.check() == Some(Stop::Cancelled) {
                    return Err(Fail::Tool(ToolError::new(ErrorCode::Cancelled)));
                }
                stopped_at = Some(idx);
                timed_out = true;
                break;
            }
            if let Some(r) = &rank
                && r.trace
            {
                out.verified.push(snap.blob_key(*doc)?.to_string());
            }
            if !prog.eval(&truth) || lines.is_empty() {
                continue;
            }
            // The matchers whose matches are marked: the positive atoms
            // that held in this document (the atoms whose lines `lines`
            // holds).
            let marks = match_spans.map(|shown| Marks {
                matchers: plans
                    .iter()
                    .enumerate()
                    .filter(|(i, _)| prog.is_positive(*i) && truth[*i])
                    .map(|(_, p)| p.matcher.as_ref())
                    .collect(),
                lines: shown,
                limit: self.budgets.line_bytes,
            });
            if let (Some(r), Some(sel), Some(sp)) = (&rank, &mut ranked, &spans) {
                // Ranked: score the doc's groups (§3); the text is built
                // only for a group that enters the selector's set.
                let w = &r.weights;
                let mut doc_score =
                    crate::rank::static_score(w, crate::rank::intrinsic_noise(w, content))
                        + crate::rank::content_term(
                            w,
                            &tfs,
                            crate::rank::doc_lines(w, content),
                            corpus.as_ref(),
                            sp.flags(w, content, &lines),
                        );
                if let Some(n) = dup_repos.get(doc) {
                    doc_score += crate::rank::dup_term(w, *n);
                }
                // The definition term (R2, both profiles) per grammar of
                // the group's path: nav-available generations only.
                let mut defs: Vec<(Option<Grammar>, u64)> = Vec::new();
                let mut def_term = |path: &str| -> u64 {
                    if w.w_def == 0 || !nav {
                        return 0;
                    }
                    let g = lanternfish_nav::grammar_of(path);
                    if let Some(&(_, t)) = defs.iter().find(|(x, _)| *x == g) {
                        return t;
                    }
                    let t = match g.map(|g| snap.nav(*doc, g)) {
                        Some(NavLookup::Record(rec)) => {
                            let spans: Vec<Range<usize>> = rec
                                .defs
                                .iter()
                                .map(|d| d.start as usize..(d.start as usize + d.len as usize))
                                .collect();
                            if sp.in_defs(w, content, &lines, &spans) {
                                w.w_def
                            } else {
                                0
                            }
                        }
                        // No grammar, nav unavailable, a missing or an
                        // invalid record: 0, never a guess.
                        _ => 0,
                    };
                    defs.push((g, t));
                    t
                };
                // The text and spans are the document's, the same for
                // every occurrence: built at most once, when the first of
                // its groups enters the selector's set, and cloned for the
                // rest (as canonical order does below).
                let built = std::cell::OnceCell::new();
                for &(key, o) in occs {
                    let rf = self
                        .view
                        .handle(o.ref_id)
                        .ok_or_else(|| anyhow::anyhow!("occurrence outside the view"))?;
                    let path = snap.path(o.path_id)?;
                    let rinfo = &snap.refs()[o.ref_id as usize];
                    let default = snap.repos()[rinfo.repo as usize].default_ref == Some(o.ref_id);
                    let score = doc_score
                        + sp.path_term(w, path)
                        + crate::rank::prior(w, path, default)
                        + def_term(path);
                    sel.offer(rinfo.repo, (std::cmp::Reverse(score), key), || {
                        let (text, raw_lines, spans) = built
                            .get_or_init(|| {
                                line_texts(content, &lines, opts.line_text, marks.as_ref(), &broken)
                            })
                            .clone();
                        Group {
                            rf,
                            path: path.to_string(),
                            lines: text,
                            raw_lines,
                            match_count: lines.len() as u64,
                            score,
                            spans,
                        }
                    });
                }
                continue;
            }
            let mut score = 0;
            if let Some(post) = &opts.post {
                let Some(m) = post.check(content) else {
                    continue;
                };
                if m.lines.is_empty() {
                    return Err(Fail::Internal);
                }
                score = m.score;
                lines = line_ranges(content, &m.lines);
            }
            // A post-verify check's lines are not the atoms' (`run_spans`
            // never asks for spans with one).
            let (text, raw_lines, spans) =
                line_texts(content, &lines, opts.line_text, marks.as_ref(), &broken);
            for &(key, o) in occs {
                let rf = self
                    .view
                    .handle(o.ref_id)
                    .ok_or_else(|| anyhow::anyhow!("occurrence outside the view"))?;
                groups.push((
                    key,
                    Group {
                        rf,
                        path: snap.path(o.path_id)?.to_string(),
                        lines: text.clone(),
                        raw_lines: raw_lines.clone(),
                        match_count: lines.len() as u64,
                        score,
                        spans: spans.clone(),
                    },
                ));
                match &mut caps {
                    Some(c) => c.add(repo_of(o.ref_id), key),
                    None => {
                        if let Some(t) = target {
                            heap.push(key);
                            if heap.len() > t {
                                heap.pop();
                            }
                        }
                    }
                }
            }
        }
        if let Some(c) = &caps {
            groups.retain(|(key, _)| c.survivors.contains(key));
        }
        groups.sort_unstable_by_key(|(key, _)| *key);
        if let Some(idx) = stopped_at {
            // Count the unverified files per (repo, ref): visible,
            // in-scope occurrences only, less those already past their
            // repo's cap.
            let hint = match opts.cancel.time_budget() {
                Some(b) if timed_out => time_budget_hint(b, opts.class),
                _ => BUDGET_HINT.to_string(),
            };
            // Ranked order (§4.2): every unverified, visible, in-scope
            // occurrence in the rest of the order; `caps` is `None` there.
            let mut per_ref: BTreeMap<u32, u64> = BTreeMap::new();
            for (_, _, occs) in &order[idx..] {
                for (key, o) in occs {
                    if caps
                        .as_ref()
                        .is_some_and(|c| c.dominated(repo_of(o.ref_id), *key))
                    {
                        continue;
                    }
                    *per_ref.entry(o.ref_id).or_default() += 1;
                }
            }
            for (ref_id, n) in per_ref {
                let rf = self
                    .view
                    .handle(ref_id)
                    .ok_or_else(|| anyhow::anyhow!("occurrence outside the view"))?;
                let (repo, name) = self.ref_name(&rf);
                out.skipped.push(Skipped {
                    count: Some(n),
                    ..Skipped::new(
                        "budget",
                        SkipScope {
                            repo: Some(repo.to_string()),
                            ref_name: Some(name.to_string()),
                        },
                        "scope",
                        hint.clone(),
                    )
                });
                out.inexact.push(rf);
            }
            out.complete = false;
            out.truncation = Some(Truncation::Budget);
            out.timed_out |= timed_out;
        }
        let capped_repos: Option<Vec<u32>> = match (&caps, &ranked) {
            (Some(c), _) => Some(c.capped().collect()),
            (None, Some(r)) if opts.per_repo_limit.is_some() => Some(r.capped().collect()),
            _ => None,
        };
        if let Some(capped_repos) = capped_repos {
            // A repo is capped once an (N+1)-th group of it was verified,
            // as k_limit needs a verified (k+1)-th group.
            let mut capped: Vec<&str> = capped_repos
                .into_iter()
                .map(|r| self.snap.repos()[r as usize].id.as_str())
                .collect();
            capped.sort_unstable();
            for repo in capped {
                out.skipped.push(Skipped::new(
                    "repo_cap",
                    SkipScope {
                        repo: Some(repo.to_string()),
                        ref_name: None,
                    },
                    "scope.repos",
                    "per_repo_limit reached; search this repo alone for the rest".to_string(),
                ));
                out.repo_capped = true;
            }
        }
        if let Some(r) = ranked {
            // Rank order (score desc, key asc); `groups` is empty here.
            groups = r.into_groups().into_iter().map(|g| ((0, 0), g)).collect();
        }
        if let Some(k) = opts.k
            && groups.len() > k
        {
            groups.truncate(k);
            out.complete = false;
            out.past_k = true;
            if out.truncation.is_none() {
                out.truncation = Some(Truncation::KLimit);
            }
        }
        if out.repo_capped {
            out.complete = false;
            if out.truncation.is_none() {
                out.truncation = Some(Truncation::RepoCap);
            }
        }
        if broken.get() {
            return Err(Fail::Internal);
        }
        out.groups = groups.into_iter().map(|(_, g)| g).collect();
        Ok(())
    }

    /// The doc of a group this ctx produced (docs/design/nav.md §7.3):
    /// its ref must be in this ctx's view, and its path must hold an
    /// indexed doc on that ref (a [`Ctx::run`] group always does).
    /// Anything else is `internal`, never a guess.
    pub(crate) fn group_doc(&self, g: &Group) -> Result<DocId, ToolError> {
        if !self.view.contains(g.rf.id()) {
            return Err(ToolError::internal());
        }
        match self.snap.lookup(g.rf.id(), &g.path) {
            Ok(Some(d)) => Ok(d),
            _ => Err(ToolError::internal()),
        }
    }

    /// The raw content of a doc from [`Ctx::group_doc`].
    pub(crate) fn doc_content(&self, doc: DocId) -> Result<&[u8], ToolError> {
        self.snap.content(doc).map_err(|e| {
            note_internal_cause(&e);
            ToolError::internal()
        })
    }

    /// The nav record of a doc from [`Ctx::group_doc`] under the grammar
    /// of that group's path (§6.5).
    pub(crate) fn nav(&self, doc: DocId, grammar: Grammar) -> NavLookup {
        self.snap.nav(doc, grammar)
    }

    /// Whether the pinned generation is nav-available (§6.5).
    pub(crate) fn nav_available(&self) -> bool {
        self.snap.nav_available()
    }

    /// The groups of `o` as core [`Hit`]s (for oracle comparisons).
    pub fn hits(&self, o: &SearchOutcome) -> Vec<Hit> {
        let mut v = Vec::new();
        for g in &o.groups {
            let (repo, rf) = self.ref_name(&g.rf);
            for (n, text) in &g.lines {
                v.push(Hit {
                    repo: repo.to_string(),
                    ref_name: rf.to_string(),
                    path: g.path.clone(),
                    line_number: *n,
                    line_text: Some(text.clone()),
                });
            }
        }
        v
    }
}

#[cfg(test)]
mod tests {
    use super::lossy_spans;

    fn sp(raw: &[u8], spans: &[(usize, usize)]) -> (String, Vec<(usize, usize)>) {
        let r: Vec<std::ops::Range<usize>> = spans.iter().map(|&(s, e)| s..e).collect();
        lossy_spans(raw, &r)
    }

    #[test]
    fn valid_text_keeps_its_offsets() {
        let (t, s) = sp(b"foo bar foo", &[(8, 11), (0, 3)]);
        assert_eq!(t, "foo bar foo");
        assert_eq!(s, vec![(0, 3), (8, 11)]);
        // Overlapping and touching spans merge; empty and out-of-range
        // ones are dropped.
        let (_, s) = sp(b"foobar", &[(0, 3), (1, 4), (4, 6), (2, 2), (5, 9)]);
        assert_eq!(s, vec![(0, 6)]);
    }

    #[test]
    fn spans_widen_to_whole_characters() {
        // "héllo": `é` is bytes 1..3. A span on its second byte only, or
        // ending on its first, covers the whole character.
        let raw = "héllo".as_bytes();
        assert_eq!(sp(raw, &[(2, 3)]).1, vec![(1, 3)]);
        assert_eq!(sp(raw, &[(0, 2)]).1, vec![(0, 3)]);
        assert_eq!(sp(raw, &[(3, 5)]).1, vec![(3, 5)]);
    }

    #[test]
    fn invalid_bytes_map_to_their_replacement_character() {
        // `a \xff\xfe b ok`: each invalid byte is one U+FFFD (3 bytes) in
        // the text, exactly as `String::from_utf8_lossy`.
        let raw = b"a\xff\xfeb ok";
        let (t, s) = sp(raw, &[(5, 7), (3, 4), (1, 2)]);
        assert_eq!(t, String::from_utf8_lossy(raw));
        assert_eq!(t, "a\u{FFFD}\u{FFFD}b ok");
        // `ok` moved by 4 bytes (two 1-byte sequences became 3 bytes each);
        // `b` likewise; the first invalid byte is its replacement.
        assert_eq!(&t[s[0].0..s[0].1], "\u{FFFD}");
        assert_eq!(s, vec![(1, 4), (7, 8), (9, 11)]);
        assert_eq!(&t[9..11], "ok");
        // A span over a truncated multi-byte sequence (`\xe2\x82` is one
        // invalid sequence) covers its one replacement character.
        let raw = b"x\xe2\x82y";
        let (t, s) = sp(raw, &[(2, 3)]);
        assert_eq!(t, "x\u{FFFD}y");
        assert_eq!(s, vec![(1, 4)]);
        // Every span lies on character boundaries of the text.
        for (a, b) in s {
            assert!(t.is_char_boundary(a) && t.is_char_boundary(b));
        }
    }

    /// `line_texts` seeks no match starting at or past the line budget
    /// `L`: for every `L`, the shown spans (lossy, cut at `L`, clipped)
    /// are the same with every match as with only those starting before
    /// `L`. Lines with multi-byte characters across every `L`, invalid
    /// sequences of each length before and after it, and spans that touch
    /// or straddle it.
    #[test]
    fn the_line_budget_stop_changes_no_shown_span() {
        use crate::search_code::{clip_spans, cut};
        let lines: &[&[u8]] = &[
            b"needle needle needle",
            "a\u{e9}\u{20ac}\u{1d11e}b needle \u{e9}\u{20ac}x".as_bytes(),
            b"\xff\xfe needle \xe2\x82 needle\xff",
            b"\xe2\x82\xac\xe2needle\xf0\x9f\x98 \xc3",
            b"\xf0\x9f\x98\x80\xf0\x9f\x98x\xed\xa0\x80y\xc0\xafz",
            b"\x80\x80\x80\x80\x80",
        ];
        for raw in lines {
            // Lossy offsets are never smaller than raw ones (the lemma).
            let (mut rp, mut tp) = (0usize, 0usize);
            for chunk in raw.utf8_chunks() {
                rp += chunk.valid().len() + chunk.invalid().len();
                tp += chunk.valid().len() + 3 * usize::from(!chunk.invalid().is_empty());
                assert!(tp >= rp, "{raw:?}");
            }
            let n = raw.len();
            for stride in 1..=5 {
                for w in 1..=stride {
                    for o in 0..stride {
                        // Non-overlapping ascending spans, as a regex's
                        // leftmost matches are; touching when w == stride.
                        let all: Vec<std::ops::Range<usize>> =
                            (o..n).step_by(stride).map(|s| s..(s + w).min(n)).collect();
                        let (text, full) = lossy_spans(raw, &all);
                        for l in 0..=n + 1 {
                            let shown = cut(&text, l).0.len();
                            let some: Vec<_> =
                                all.iter().filter(|r| r.start < l).cloned().collect();
                            let (t2, stopped) = lossy_spans(raw, &some);
                            assert_eq!(t2, text);
                            assert_eq!(
                                clip_spans(&full, shown),
                                clip_spans(&stopped, shown),
                                "{raw:?} spans={all:?} L={l}"
                            );
                        }
                    }
                }
            }
        }
    }
}
