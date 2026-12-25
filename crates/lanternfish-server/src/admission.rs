//! Admission control (design §8): request classes, byte budgets, the
//! cancellation token, the regex compile limits and the per-principal
//! in-flight caps.
//!
//! **Per-principal in-flight caps** (§8.1, D46 item 1): [`InFlight`] counts
//! each principal's running tool calls per [`Class`] and refuses one over
//! its class's cap with `overloaded` (HTTP 429, retryable), at once and
//! before any index work. Nothing is ever queued. The refusal is a function
//! of the caller's own running calls only: §8.1's pools of calls and
//! queueing are not built. (What the results of large searches take in
//! memory does come from a room that all share: `core/room.rs`.) The slot
//! is a guard ([`Slot`]) held by the thread that runs the call, so it is
//! released when the work ends on every path (answer, error, panic,
//! deadline), and a client that hangs up keeps its slot until the cancelled
//! work has actually stopped. The web UI's calls are counted apart from the
//! same principal's agent calls ([`Surface`]), with the same caps.
//!
//! **Budgets are post-ACL only** (§5.2, §8.2). Candidate and verification
//! bytes count only documents in V = C ∩ VB(P) ∩ scope, in canonical order,
//! so private content can never push a public query into `complete:false`,
//! and a budget cut lands at the same document on every index that holds
//! the same visible content.

use std::collections::HashMap;
use std::num::NonZeroU32;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use lanternfish_core::Query;
use regex_syntax::hir::{Hir, HirKind};
use serde_json::Value;

use crate::error::{ErrorCode, ToolError};
use crate::principal::PrincipalId;

/// Request class (§8.1).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Class {
    /// Top-k searches and listings.
    Interactive,
    /// Exhaustive searches, `repo_counts`.
    Batch,
}

impl Class {
    /// Both classes, in [`Class::index`] order.
    pub const ALL: [Class; 2] = [Class::Interactive, Class::Batch];

    /// The class's position in [`Class::ALL`].
    pub const fn index(self) -> usize {
        match self {
            Class::Interactive => 0,
            Class::Batch => 1,
        }
    }

    /// `interactive` or `batch` (metric labels, error details).
    pub fn as_str(self) -> &'static str {
        match self {
            Class::Interactive => "interactive",
            Class::Batch => "batch",
        }
    }
}

/// The admission class of one tool call, from its name and arguments only
/// (never from the index or the caller's view), so it is settled before
/// any work. It follows the §8.1 table and the class each tool's work runs
/// under:
///
/// - **batch:** `search_code` exhaustive (`k: null`) or `repo_counts`
///   (`mode`, or `select:repo` in a `syntax: "zoekt"` query string);
///   `list_refs` with `contains_commit`; `compare_revisions`;
///   `where_else` with a `snippet` target or `mode: "near"`; and the tools
///   that run several searches or graph walks in one call
///   (`verify_claims`, `search_sets`, `lf_deps_*`, and `lf_nav_*` other
///   than `lf_nav_outline`). A call that runs several searches holds
///   **one** slot, of the batch class, for the whole call: its searches
///   run one after another on the thread that holds it.
/// - **interactive:** everything else (top-k `search_code`, `glob`,
///   `list_tree`, `read_file`, `list_refs`, `list_repos`, `where_else`
///   exact, `explain_query`, `lf_nav_outline`).
///
/// An argument of the wrong type classifies as if absent; the call is
/// then refused by the tool itself.
pub fn call_class(tool: &str, args: &Value) -> Class {
    call_class_with_history(tool, args, false)
}

/// The same classification with the current toolset's history capability.
pub(crate) fn call_class_with_history(tool: &str, args: &Value, history: bool) -> Class {
    let s = |k: &str| args.get(k).and_then(Value::as_str);
    let batch = match tool {
        "search_code" => {
            matches!(args.get("k"), Some(Value::Null))
                || s("mode") == Some("repo_counts")
                || (history && matches!(s("history"), Some("commits" | "diffs")))
                || (s("syntax") == Some("zoekt")
                    && s("query").is_some_and(|q| {
                        (history && crate::qs::selects_history(q)) || selects_repos(q)
                    }))
        }
        "list_refs" => args.get("contains_commit").is_some_and(|c| !c.is_null()),
        "compare_revisions" | crate::claims::NAME | crate::sets::NAME => true,
        "where_else" => {
            s("mode") == Some("near")
                || args
                    .get("target")
                    .and_then(|t| t.get("snippet"))
                    .is_some_and(|x| !x.is_null())
        }
        crate::nav::OUTLINE => false,
        // Design history §7.3: file_history interactive, the two
        // line-level walks batch.
        crate::history::FILE_HISTORY | crate::history::LIST_COMMITS => false,
        crate::history::BLAME | crate::history::LINE_HISTORY => true,
        // With a patch, batch; without, interactive (§4).
        crate::history::READ_COMMIT => args.get("patch") == Some(&Value::Bool(true)),
        t => t.starts_with("lf_deps_") || t.starts_with("lf_nav_"),
    };
    if batch {
        Class::Batch
    } else {
        Class::Interactive
    }
}

/// Whether a `syntax: "zoekt"` query string asks for `select:repo` (the
/// D8 parser's answer, so a quoted `"select:repo"` literal does not; a
/// query that does not parse is refused by the tool and classifies as
/// interactive). Only a query that holds the text `select:` is parsed.
fn selects_repos(q: &str) -> bool {
    if !q.contains("select:") {
        return false;
    }
    let d = crate::qs::Defaults {
        regex: false,
        case_sensitive: None,
    };
    crate::qs::parse(q, d).is_ok_and(|p| matches!(p.select, Some(crate::qs::Select::Repo)))
}

/// What a refused call is told to wait before retrying **[T]**. A
/// constant: a value computed from load would tell one principal about
/// other principals' work.
pub const RETRY_AFTER_MS: u32 = 1000;

/// Which caller of a principal a call counts under. The web UI's calls
/// (transport `ui`) have their own counters, apart from the same
/// principal's `/v1`, MCP and `/api/search` calls, with the same caps: a
/// person browsing cannot starve their own agents, and a cross-site
/// navigation to a page that runs batch work cannot use up the agents'
/// slots. Part of the table's key next to the [`PrincipalId`], so it can
/// never collide with a principal id, and it is never rendered.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Surface {
    /// `/v1`, MCP and `/api/search`: the principal's agents and clients.
    Agent,
    /// The web UI's pages (transport `ui`).
    Ui,
}

/// Per-principal in-flight caps, one per [`Class`] (§8.1 [T]: 16
/// interactive, 2 batch). A cap of 0 cannot be expressed: it would refuse
/// every call of its class.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct InFlightCaps {
    /// Interactive calls one principal may have running at once.
    pub interactive: NonZeroU32,
    /// Batch calls one principal may have running at once.
    pub batch: NonZeroU32,
}

impl InFlightCaps {
    /// The §8.1 defaults [T]: 16 interactive (an agent fires about 8
    /// calls per turn), 2 batch.
    pub const DEFAULT: InFlightCaps = InFlightCaps {
        interactive: NonZeroU32::new(16).unwrap(),
        batch: NonZeroU32::new(2).unwrap(),
    };

    /// The cap of `class`.
    pub fn of(&self, class: Class) -> u32 {
        match class {
            Class::Interactive => self.interactive.get(),
            Class::Batch => self.batch.get(),
        }
    }
}

/// The table's key: a principal and the [`Surface`] its call came from.
type Key = (PrincipalId, Surface);

/// The running calls of every principal with at least one, per surface
/// and class. `None` caps: off (nothing is counted, nothing refused).
///
/// Keyed by [`PrincipalId`] and [`Surface`]: every token and agent
/// transport of one principal shares one set of caps, and every web UI
/// session of that principal shares another. An entry is removed when its
/// last call ends, so the table holds only keys with calls running.
#[derive(Debug, Default)]
pub struct InFlight {
    caps: Option<InFlightCaps>,
    table: Mutex<HashMap<Key, [u32; 2]>>,
}

impl InFlight {
    /// A counter enforcing `caps` (`None`: off).
    pub fn new(caps: Option<InFlightCaps>) -> Self {
        InFlight {
            caps,
            table: Mutex::default(),
        }
    }

    /// The caps (`None`: off).
    pub fn caps(&self) -> Option<InFlightCaps> {
        self.caps
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, HashMap<Key, [u32; 2]>> {
        // Plain counters; a panic elsewhere cannot leave them inconsistent.
        self.table.lock().unwrap_or_else(|p| p.into_inner())
    }

    /// Take a slot of `class` for `p` on `surface`, or refuse with
    /// [`overloaded`] when `p` already has its cap of `class` running on
    /// that surface. Never waits.
    pub fn admit(
        &self,
        p: &PrincipalId,
        surface: Surface,
        class: Class,
    ) -> Result<Slot<'_>, ToolError> {
        let Some(caps) = self.caps else {
            return Ok(Slot { held: None });
        };
        let key = (p.clone(), surface);
        let mut t = self.lock();
        let n = t.entry(key.clone()).or_default();
        let i = class.index();
        if n[i] >= caps.of(class) {
            if n == &[0, 0] {
                t.remove(&key);
            }
            return Err(overloaded(class, caps.of(class)));
        }
        n[i] += 1;
        Ok(Slot {
            held: Some((self, key, class)),
        })
    }

    /// Calls of `class` `p` has running now on `surface`.
    pub fn running(&self, p: &PrincipalId, surface: Surface, class: Class) -> u32 {
        self.lock()
            .get(&(p.clone(), surface))
            .map_or(0, |n| n[class.index()])
    }

    /// Principal and surface pairs with at least one call running.
    pub fn principals(&self) -> usize {
        self.lock().len()
    }

    fn release(&self, key: &Key, class: Class) {
        let mut t = self.lock();
        if let Some(n) = t.get_mut(key) {
            n[class.index()] = n[class.index()].saturating_sub(1);
            if n == &[0, 0] {
                t.remove(key);
            }
        }
    }
}

/// One admitted call's slot; released when dropped (including by a
/// panic's unwinding).
#[derive(Debug)]
#[must_use = "the slot is released when dropped"]
pub struct Slot<'a> {
    held: Option<(&'a InFlight, Key, Class)>,
}

impl Drop for Slot<'_> {
    fn drop(&mut self) {
        if let Some((f, k, c)) = self.held.take() {
            f.release(&k, c);
        }
    }
}

/// The one refusal of a call over its principal's cap: the same for every
/// tool and argument of that class, naming only the class and its
/// configured cap.
pub fn overloaded(class: Class, cap: u32) -> ToolError {
    ToolError {
        retry_after_ms: Some(RETRY_AFTER_MS),
        ..ToolError::new(ErrorCode::Overloaded)
            .detail(format!(
                "too many requests: you already have {cap} {} calls running (the cap per \
                 principal); nothing was run",
                class.as_str()
            ))
            .hint("retry after one of your running calls has finished")
    }
}

/// The refusal of a reply that finds no room beside those that wait to be
/// read. The call ran.
pub(crate) fn reply_without_room() -> ToolError {
    ToolError {
        retry_after_ms: Some(RETRY_AFTER_MS),
        ..ToolError::new(ErrorCode::Overloaded)
            .detail(
                "the call ran, but there was no room for its reply beside your replies that \
                 wait to be read and the other large results the server holds",
            )
            .hint("read or close the replies you have open, then retry")
    }
}

/// The refusal of a search whose first result alone finds no room among
/// what is held already: by other searches, or by replies that wait, the
/// caller's own too. It says nothing of who holds how much.
pub(crate) fn no_room() -> ToolError {
    ToolError {
        retry_after_ms: Some(RETRY_AFTER_MS),
        ..ToolError::new(ErrorCode::Overloaded)
            .detail(
                "the server is busy with other large searches or with replies that wait to be \
                 read, yours included; there was no room for the results",
            )
            .hint("read or close the replies you have open and retry, or narrow the search")
    }
}

/// Byte budgets (§8.2). Every number is **[T]** (to be tuned on Linux).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Budgets {
    /// Σ doc bytes over V above which an exhaustive *interactive* request
    /// is refused with `use_batch` (a top-k request proceeds).
    pub candidate_bytes: u64,
    /// Verification bytes, interactive class.
    pub verify_bytes_interactive: u64,
    /// Verification bytes, batch class.
    pub verify_bytes_batch: u64,
    /// Serialized result bytes per response.
    pub response_bytes: usize,
    /// Bytes of one line's text in a response; longer lines are cut at a
    /// character boundary and counted in `cut_lines`.
    pub line_bytes: usize,
    /// Tree entries `search_code` may list for path-only `skipped[]`
    /// entries (design §17.2, LOW 1), summed over the scope's refs in scope
    /// order. Listings are cached, so this is charged by entries, never by
    /// spawns or time: the cut point is a function of the visible view.
    pub listing_entries: u64,
    /// Graph work units `verify_claims` and `search_sets` dep checks may
    /// spend per call (agent-tools §2.6, §3.4.1): each graph claim is
    /// charged the caller's visible `(repo, ref)` pairs, the modules and
    /// edges it reads, and a fixed weight per transitive walk. Every charge
    /// is a function of the request and the visible view.
    pub graph_units: u64,
    /// Occurrences `lf_nav_*` classify per call (nav design §18.5): every
    /// classified occurrence is held until the rows are ordered, so this
    /// bounds a call's memory. Checked between files, the first file
    /// always classified; past it the call ends `complete: false` with
    /// `budget` entries in `skipped[]` for the files not classified. The
    /// cut point is a function of the visible groups only.
    pub nav_occurrences: u64,
    /// Bytes of results one search holds in memory (each file with its
    /// path, the text of each matching document once). A search for the
    /// first k is far below it; an exhaustive one that passes it is cut in
    /// its own order, with a `budget` entry per `(repo, ref)`. The cut is a
    /// function of the visible matches only.
    pub held_bytes: usize,
    /// How much of `held_bytes` a search holds without asking: enough for
    /// the default `k` and one more, each file with all the lines that fit
    /// in an answer (`response_bytes`). A larger `k`, a later page, an
    /// exhaustive search and `/api/search` can need more. Also how much of
    /// one caller's replies, all together, may wait to be sent for free.
    pub held_free_bytes: usize,
    /// Bytes past `held_free_bytes`, of the results of all searches of the
    /// server and of all replies that wait; one caller has at most half. A search that finds no room
    /// within 5 s is cut at its own part, with `budget` entries.
    /// `usize::MAX`: not counted.
    pub held_shared_bytes: usize,
    /// Places (files on refs) looked at after a stop, to count what was
    /// not searched. A ref whose count is not known by then has a `budget`
    /// entry without one.
    pub counted_places: u64,
    /// Wall-time budget of one interactive tool call's post-ACL work
    /// (§8.1: 10 s). `None`: no server default (a caller's `MaxWallTime`
    /// still applies).
    pub wall_interactive: Option<Duration>,
    /// Wall-time budget of one batch tool call's post-ACL work. §8.1 says
    /// 120 s, but the query listener's request timeout is 120 s from the
    /// request head (`LimitsConfig::resolve`), and it answers a bare 503;
    /// 100 s leaves the honest `complete:false` the time to be written
    /// first.
    pub wall_batch: Option<Duration>,
}

impl Default for Budgets {
    fn default() -> Self {
        Budgets {
            candidate_bytes: 2 << 30,
            verify_bytes_interactive: 1 << 30,
            verify_bytes_batch: 16 << 30,
            response_bytes: 256 << 10,
            line_bytes: 512,
            listing_entries: 4_000_000,
            graph_units: 40_000_000,
            nav_occurrences: 500_000,
            held_bytes: 256 << 20,
            held_free_bytes: 16 << 20,
            held_shared_bytes: 1 << 30,
            counted_places: 4_000_000,
            wall_interactive: Some(Duration::from_secs(10)),
            wall_batch: Some(Duration::from_secs(100)),
        }
    }
}

impl Budgets {
    /// The `--budget-profile parity` budgets: verification is unbounded
    /// (both classes, bytes and wall time; a caller's `MaxWallTime` still
    /// applies), so harness parity answers are never cut by the budget. `serve` accepts it on a loopback listener only; memory is
    /// then bounded by the corpus, not by the server.
    pub fn parity() -> Self {
        Budgets {
            verify_bytes_interactive: u64::MAX,
            verify_bytes_batch: u64::MAX,
            graph_units: u64::MAX,
            held_bytes: usize::MAX,
            held_shared_bytes: usize::MAX,
            counted_places: u64::MAX,
            wall_interactive: None,
            wall_batch: None,
            ..Budgets::default()
        }
    }

    /// The `--budget-profile eval` budgets (D81): the default byte budgets,
    /// interactive and batch, without the wall-time defaults. A request is
    /// then bounded by the byte budgets, a caller's `MaxWallTime` (on
    /// `/api/search` only) and the client hanging up (cancellation): `lanternfish-server serve` has no
    /// server-side request timeout (the 120 s one is the daemon's
    /// listener). `pool.py`'s client gives up after 120 s and disconnects.
    /// `parity` has no bound either; both are loopback-only.
    pub fn eval() -> Self {
        Budgets::default().without_wall_time()
    }

    /// These budgets without the wall-time defaults (the leak suites run
    /// on byte budgets only: a wall clock is nondeterministic, §8.2).
    pub fn without_wall_time(self) -> Self {
        Budgets {
            wall_interactive: None,
            wall_batch: None,
            ..self
        }
    }

    /// The default wall-time budget of `class`.
    pub fn wall(&self, class: Class) -> Option<Duration> {
        match class {
            Class::Interactive => self.wall_interactive,
            Class::Batch => self.wall_batch,
        }
    }

    /// The verification budget of `class`.
    pub fn verify_bytes(&self, class: Class) -> u64 {
        match class {
            Class::Interactive => self.verify_bytes_interactive,
            Class::Batch => self.verify_bytes_batch,
        }
    }
}

/// A `lanternfish-server serve --budget-profile` (design p5-server §21.1,
/// D81). The daemon has no profile setting: it always serves
/// [`BudgetProfile::Default`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum BudgetProfile {
    /// [`Budgets::default`]: byte budgets and the wall clock.
    #[default]
    Default,
    /// [`Budgets::parity`]: verification unbounded, for harness runs
    /// against `/api/search`. Loopback `--listen` only.
    Parity,
    /// [`Budgets::eval`]: the default byte budgets without the wall clock,
    /// so a ranked answer, its stop and its cursors do not depend on the
    /// machine's load (D81: evaluation pools). Loopback `--listen` only.
    Eval,
}

impl BudgetProfile {
    /// The names `--budget-profile` accepts, for its error message.
    pub const NAMES: &'static str = "default, parity, eval";

    /// The profile named `s`, if any.
    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "default" => Some(Self::Default),
            "parity" => Some(Self::Parity),
            "eval" => Some(Self::Eval),
            _ => None,
        }
    }

    /// Its name.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Default => "default",
            Self::Parity => "parity",
            Self::Eval => "eval",
        }
    }

    /// Its budgets.
    pub fn budgets(self) -> Budgets {
        match self {
            Self::Default => Budgets::default(),
            Self::Parity => Budgets::parity(),
            Self::Eval => Budgets::eval(),
        }
    }

    /// The name every tool answer and `/v1/identity` carry as
    /// `budget_profile`: `None` for the default, so a default answer is
    /// byte-identical to one from before profiles were named.
    pub fn named(self) -> Option<&'static str> {
        match self {
            Self::Default => None,
            other => Some(other.as_str()),
        }
    }

    /// Refuse a non-default profile on a listener that is not loopback
    /// (127.0.0.0/8 or `::1`; an IPv4-mapped address such as
    /// `::ffff:127.0.0.1` is refused). `--listen` is a socket address, so a
    /// host name never reaches here. Checked before anything is opened or
    /// bound, so nothing is served.
    pub fn check_listen(self, listen: std::net::SocketAddr) -> Result<(), String> {
        if self == Self::Default || listen.ip().is_loopback() {
            return Ok(());
        }
        Err(format!(
            "--budget-profile {} needs a loopback --listen (127.0.0.0/8 or ::1); nothing was \
             served",
            self.as_str()
        ))
    }
}

/// Cancellation: a flag (client disconnect, MCP `notifications/cancelled`)
/// plus a wall-time budget. Checked per document in the verify loop and,
/// inside one document, before each verifier window
/// ([`lanternfish_index::search::WINDOW_BYTES`]).
///
/// **The budget clock runs post-ACL only.** A budget is a [`Duration`], not
/// an instant: it runs only between [`CancelToken::start_clock_within`]
/// and [`CancelToken::pause_clock`], which the core calls around the work
/// on V = C ∩ VB(P) ∩ scope, once V is known and the tree nodes that lead
/// to it are marked. Planning and marking read postings and tree entries of
/// content the principal cannot see, so a clock running through them would
/// turn their timing into a server-measured status bit (200 vs `budget`).
/// Reading the places of V in scope comes after, on the clock: it touches
/// visible content only. The exception: ranked order and `per_repo_limit`
/// ask for every place of one document at once, which reads the links above
/// that document again, each at most once in a run while they are kept,
/// hidden ones too.
/// A tool that runs several searches under one token (one call of
/// `verify_claims`, `search_sets`, `where_else`, ...) spends one budget
/// across them, but the clock is paused while each later search plans.
/// Tools whose own loops do post-ACL work on visible results run the
/// clock for them too ([`ClockRun`]): `search_code`'s context re-read, nav's
/// classification of visible groups, and `compare_revisions`' page of
/// diffs between readable commits.
/// While the clock is not running, [`CancelToken::check`] never reports
/// [`Stop::Deadline`].
///
/// The budget of a run is the smaller of the token's own (a caller's
/// `MaxWallTime`) and the server's class default ([`Budgets::wall`]).
#[derive(Debug, Clone, Default)]
pub struct CancelToken {
    flag: Arc<AtomicBool>,
    budget: Option<Duration>,
    clock: Arc<Mutex<WallClock>>,
    /// A test hook ([`CancelToken::deadline_after_checks`]): the checks
    /// left while the clock runs before the deadline passes. `None` on
    /// every token the server makes.
    trip: Option<Arc<AtomicU64>>,
}

/// The post-ACL time spent so far, and the running interval if any.
#[derive(Debug, Default)]
struct WallClock {
    spent: Duration,
    /// Since when, and the budget of the current run.
    running: Option<(Instant, Duration)>,
}

/// Why work stopped early.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Stop {
    /// The client went away: nothing is returned.
    Cancelled,
    /// The deadline passed: `complete:false`, `truncation_reason: budget`.
    Deadline,
}

impl CancelToken {
    /// A token with no budget of its own (the class default still applies
    /// in the core).
    pub fn new() -> Self {
        Self::default()
    }

    /// A token that also stops once `budget` of post-ACL time is spent.
    pub fn with_budget(budget: Duration) -> Self {
        CancelToken {
            budget: Some(budget),
            ..Self::default()
        }
    }

    /// **A test hook, never used by the server** (`tests/search_cursor.rs`):
    /// a token whose deadline passes, deterministically, at its `n + 1`-th
    /// [`Self::check`] while the clock runs (and stays passed), instead of
    /// at an instant. It has an hour's budget of its own, so the clock runs
    /// and a stop names the time budget as a real one does. The verify
    /// loop checks once per document and once per verifier window, in a
    /// fixed order, so the stop falls after a fixed prefix of documents:
    /// a test can stop the time budget after some rows were found.
    #[doc(hidden)]
    pub fn deadline_after_checks(n: u64) -> Self {
        CancelToken {
            budget: Some(Duration::from_secs(3600)),
            trip: Some(Arc::new(AtomicU64::new(n))),
            ..Self::default()
        }
    }

    /// Start the clock with the token's own budget only (a no-op without
    /// one). See [`Self::start_clock_within`].
    pub fn start_clock(&self) {
        self.start_clock_within(None);
    }

    /// Start (or keep running) the budget clock, with the budget the
    /// smaller of the token's own and `default`; a no-op when neither is
    /// set. The core calls it after the ACL intersection, never before.
    pub fn start_clock_within(&self, default: Option<Duration>) {
        let limit = match (self.budget, default) {
            (Some(a), Some(b)) => a.min(b),
            (a, b) => match a.or(b) {
                Some(l) => l,
                None => return,
            },
        };
        let mut c = self.lock();
        if c.running.is_none() {
            c.running = Some((Instant::now(), limit));
        }
    }

    /// Stop the clock, keeping the time spent (idempotent).
    pub fn pause_clock(&self) {
        let mut c = self.lock();
        if let Some((since, _)) = c.running.take() {
            c.spent = c.spent.saturating_add(since.elapsed());
        }
    }

    /// The budget of the running clock, if it runs.
    pub fn time_budget(&self) -> Option<Duration> {
        self.lock().running.map(|(_, l)| l)
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, WallClock> {
        // The clock holds plain numbers; a panic elsewhere cannot leave it
        // inconsistent.
        self.clock.lock().unwrap_or_else(|p| p.into_inner())
    }

    /// Cancel (idempotent).
    pub fn cancel(&self) {
        self.flag.store(true, Ordering::Relaxed);
    }

    /// Should work stop now?
    pub fn check(&self) -> Option<Stop> {
        if self.flag.load(Ordering::Relaxed) {
            return Some(Stop::Cancelled);
        }
        let c = self.lock();
        if let (Some(t), Some(_)) = (&self.trip, c.running) {
            // The test hook: a countdown of checks while the clock runs
            // (under the clock's lock, so one check at a time).
            let left = t.load(Ordering::Relaxed);
            if left == 0 {
                return Some(Stop::Deadline);
            }
            t.store(left - 1, Ordering::Relaxed);
        }
        match c.running {
            Some((since, limit)) if c.spent.saturating_add(since.elapsed()) >= limit => {
                Some(Stop::Deadline)
            }
            _ => None,
        }
    }
}

/// Runs the budget clock of a token until dropped (see
/// [`CancelToken::start_clock_within`]).
#[derive(Debug)]
pub struct ClockRun<'a>(&'a CancelToken);

impl<'a> ClockRun<'a> {
    /// Start `token`'s clock with the class default `default`.
    pub fn start(token: &'a CancelToken, default: Option<Duration>) -> Self {
        token.start_clock_within(default);
        ClockRun(token)
    }
}

impl Drop for ClockRun<'_> {
    fn drop(&mut self) {
        self.0.pause_clock();
    }
}

/// Longest pattern accepted (§8.4).
pub const MAX_PATTERN_BYTES: usize = 4096;
/// Deepest regex nesting accepted.
pub const NEST_LIMIT: u32 = 64;
/// Most literal and class leaves under alternations.
pub const MAX_ALTERNATION_LEAVES: usize = 1000;
/// Compiled program size limit for the probe compile: the index
/// verifier's own, so the probe and the verifier's per-line regex are the
/// same compile.
pub const REGEX_SIZE_LIMIT: usize = lanternfish_index::search::VERIFIER_SIZE_LIMIT;
/// Lazy-DFA cache limit for the probe compile (the verifier's own).
pub const REGEX_DFA_SIZE_LIMIT: usize = lanternfish_index::search::VERIFIER_DFA_SIZE_LIMIT;

fn too_complex(detail: impl Into<String>) -> ToolError {
    ToolError::new(ErrorCode::RegexTooComplex)
        .detail(detail)
        .hint("split the pattern into several searches, or use a literal")
}

/// The §8.4 pre-check, run on every content atom before it is planned. All
/// messages echo only the caller's pattern.
pub fn check_query(q: &Query) -> Result<(), ToolError> {
    if q.pattern.len() > MAX_PATTERN_BYTES {
        return Err(too_complex(format!(
            "pattern is {} bytes; the limit is {MAX_PATTERN_BYTES}",
            q.pattern.len()
        )));
    }
    if q.pattern.is_empty() {
        return Err(ToolError::new(ErrorCode::InvalidQuery).detail("empty pattern"));
    }
    if q.pattern.contains('\n') {
        return Err(ToolError::new(ErrorCode::InvalidQuery)
            .detail("pattern contains a newline")
            .hint("search one line at a time; lines never contain \\n"));
    }
    if q.is_regex {
        let ast = regex_syntax::ast::parse::ParserBuilder::new()
            .nest_limit(NEST_LIMIT)
            .build()
            .parse(&q.pattern);
        if let Err(e) = ast {
            use regex_syntax::ast::ErrorKind as K;
            return Err(match e.kind() {
                K::UnsupportedLookAround => ToolError::new(ErrorCode::UnsupportedRegex)
                    .detail("look-around is not supported")
                    .hint("drop the look-around and filter the lines, or use two searches"),
                K::UnsupportedBackreference => ToolError::new(ErrorCode::UnsupportedRegex)
                    .detail("backreferences are not supported")
                    .hint("spell the repeated text out, or search for one side"),
                K::NestLimitExceeded(_) => {
                    too_complex(format!("nesting deeper than {NEST_LIMIT}"))
                }
                _ => ToolError::new(ErrorCode::InvalidQuery)
                    .detail(format!("regex: {}", e.kind()))
                    .hint("the dialect is RE2 ∩ Rust regex; escape metacharacters, or pass regex:false"),
            });
        }
    }
    if let Err(e) = q.validate() {
        let msg = e.to_string();
        let err = ToolError::new(ErrorCode::InvalidQuery);
        return Err(if msg.contains("inline flags") {
            err.detail("inline flags are not allowed")
                .hint("drop the (?…) flags and pass case_sensitive")
        } else if msg.contains("empty string") {
            err.detail("pattern can match the empty string")
                .hint("require at least one character, e.g. `x+` instead of `x*`")
        } else if msg.contains("newline") {
            err.detail("pattern requires a newline")
                .hint("search one line at a time; lines never contain \\n")
        } else {
            err.detail("invalid pattern")
        });
    }
    let hir = q
        .hir()
        .map_err(|_| ToolError::new(ErrorCode::InvalidQuery))?;
    let leaves = alternation_leaves(&hir, false);
    if leaves > MAX_ALTERNATION_LEAVES {
        return Err(too_complex(format!(
            "{leaves} alternation leaves; the limit is {MAX_ALTERNATION_LEAVES}"
        )));
    }
    regex::bytes::RegexBuilder::new(&q.effective_regex())
        .size_limit(REGEX_SIZE_LIMIT)
        .dfa_size_limit(REGEX_DFA_SIZE_LIMIT)
        .build()
        .map_err(|_| too_complex("compiled program over the size limit"))?;
    // The index verifier compiles the per-line form (the probe's compile,
    // same limits) and the buffer form: the multi-line HIR with `\n` taken
    // out of every class, under the same limits. That form can be a little
    // larger (a class split around `\n`), so an atom at the very edge of
    // the limit can pass the probe and fail here; it is refused as
    // `regex_too_complex` (fails closed) rather than failing at search time
    // as `internal` (SF-2).
    lanternfish_index::search::Verifier::new(q)
        .map_err(|_| too_complex("compiled program over the size limit"))?;
    Ok(())
}

/// Literal and class leaves that sit under an alternation.
fn alternation_leaves(h: &Hir, under: bool) -> usize {
    match h.kind() {
        HirKind::Literal(_) | HirKind::Class(_) => usize::from(under),
        HirKind::Empty | HirKind::Look(_) => 0,
        HirKind::Repetition(r) => alternation_leaves(&r.sub, under),
        HirKind::Capture(c) => alternation_leaves(&c.sub, under),
        HirKind::Concat(hs) => hs.iter().map(|x| alternation_leaves(x, under)).sum(),
        HirKind::Alternation(hs) => hs.iter().map(|x| alternation_leaves(x, true)).sum(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use lanternfish_core::QueryClass;

    fn q(p: &str, re: bool) -> Query {
        Query {
            id: "t".into(),
            class: QueryClass::C1,
            pattern: p.into(),
            is_regex: re,
            case_sensitive: true,
            filters: Default::default(),
            k: None,
        }
    }

    fn code(p: &str, re: bool) -> &'static str {
        check_query(&q(p, re)).map_or_else(|e| e.code.as_str(), |()| "ok")
    }

    #[test]
    fn limits() {
        assert_eq!(code("foo", false), "ok");
        assert_eq!(code("fo+|ba[rz]", true), "ok");
        assert_eq!(code("(?=x)y", true), "unsupported_regex");
        assert_eq!(code("(a)\\1", true), "unsupported_regex");
        let deep = format!("{}a{}", "(?:".repeat(70), ")".repeat(70));
        assert_eq!(code(&deep, true), "regex_too_complex");
        assert_eq!(code(&"a".repeat(5000), false), "regex_too_complex");
        let alts: Vec<String> = (0..1200).map(|i| format!("w{i}")).collect();
        assert_eq!(code(&alts.join("|"), true), "regex_too_complex");
        assert_eq!(code("x{1000}{1000}", true), "regex_too_complex");
        assert_eq!(code("(?i)x", true), "invalid_query");
        assert_eq!(code("a*", true), "invalid_query");
        assert_eq!(code("", false), "invalid_query");
        assert_eq!(code("a\nb", false), "invalid_query");
        assert_eq!(code("[", true), "invalid_query");
        let e = check_query(&q("(?i)x", true)).unwrap_err();
        assert!(e.hint.unwrap().contains("case_sensitive"));
    }

    /// soak-fuzz SF-2: atoms the probe compile accepted but the verifier
    /// could not compile (the regex crate's default size limit is lower
    /// than [`REGEX_SIZE_LIMIT`]) failed at search time as `internal`.
    /// Admission must refuse them as `regex_too_complex`.
    #[test]
    fn admitted_atoms_always_build_a_verifier() {
        for p in [
            r"(\..*([a-c]).*((([a-z])){56}){920,945}.*ab)",
            r"([a-c][a-c]|[a-z]|((a){43})*|([[:alpha:]]){45}){960,1148}((x){663,729})[a-z]",
        ] {
            for cs in [true, false] {
                let mut query = q(p, true);
                query.case_sensitive = cs;
                match check_query(&query) {
                    Ok(()) => {
                        lanternfish_index::search::Verifier::new(&query)
                            .unwrap_or_else(|e| panic!("{p}: admitted, verifier fails: {e}"));
                    }
                    Err(e) => assert_eq!(e.code.as_str(), "regex_too_complex", "{p}"),
                }
            }
        }
    }

    #[test]
    fn cancel_token() {
        let t = CancelToken::new();
        assert_eq!(t.check(), None);
        t.clone().cancel();
        assert_eq!(t.check(), Some(Stop::Cancelled));
        // A budget does not run before the clock starts.
        let d = CancelToken::with_budget(Duration::ZERO);
        assert_eq!(d.check(), None);
        d.clone().start_clock();
        assert_eq!(d.check(), Some(Stop::Deadline));
        let far = CancelToken::with_budget(Duration::MAX);
        far.start_clock();
        assert_eq!(far.check(), None);
        // Without a budget, starting the clock changes nothing.
        let none = CancelToken::new();
        none.start_clock();
        assert_eq!(none.check(), None);
        assert_eq!(none.time_budget(), None);
    }

    #[test]
    fn class_default_and_pause() {
        // The class default applies to a token without a budget, and the
        // smaller of the two wins.
        let t = CancelToken::new();
        {
            let _run = ClockRun::start(&t, Some(Duration::ZERO));
            assert_eq!(t.check(), Some(Stop::Deadline));
            assert_eq!(t.time_budget(), Some(Duration::ZERO));
        }
        // Paused: no deadline outside a run, even past the budget.
        assert_eq!(t.check(), None);
        let mine = CancelToken::with_budget(Duration::from_secs(3600));
        {
            let _run = ClockRun::start(&mine, Some(Duration::from_secs(10)));
            assert_eq!(mine.time_budget(), Some(Duration::from_secs(10)));
            assert_eq!(mine.check(), None);
        }
        let tight = CancelToken::with_budget(Duration::ZERO);
        let _run = ClockRun::start(&tight, Some(Duration::from_secs(10)));
        assert_eq!(tight.check(), Some(Stop::Deadline));
        // Time spent across runs adds up; time between runs does not.
        let acc = CancelToken::with_budget(Duration::from_millis(60));
        for _ in 0..2 {
            let _run = ClockRun::start(&acc, None);
            std::thread::sleep(Duration::from_millis(35));
        }
        std::thread::sleep(Duration::from_millis(100));
        assert_eq!(acc.check(), None, "paused");
        let _run = ClockRun::start(&acc, None);
        assert_eq!(acc.check(), Some(Stop::Deadline), "70 ms spent of 60");
        // Budgets: parity and the leak profile carry no wall default.
        assert_eq!(Budgets::parity().wall(Class::Batch), None);
        assert_eq!(
            Budgets::default()
                .without_wall_time()
                .wall(Class::Interactive),
            None
        );
        assert_eq!(
            Budgets::default().wall(Class::Interactive),
            Some(Duration::from_secs(10))
        );
    }

    /// D81: `eval` is the default byte budgets without the wall clock;
    /// the default keeps its 10 s and 100 s; only `default` is unnamed.
    #[test]
    fn budget_profiles() {
        let (d, e) = (
            BudgetProfile::Default.budgets(),
            BudgetProfile::Eval.budgets(),
        );
        assert_eq!(d.wall(Class::Interactive), Some(Duration::from_secs(10)));
        assert_eq!(d.wall(Class::Batch), Some(Duration::from_secs(100)));
        assert_eq!(e.wall(Class::Interactive), None);
        assert_eq!(e.wall(Class::Batch), None);
        assert_eq!(e.verify_bytes(Class::Interactive), 1 << 30);
        assert_eq!(e.verify_bytes(Class::Batch), d.verify_bytes(Class::Batch));
        assert_eq!(
            e,
            d.without_wall_time(),
            "eval differs from the default in the wall clock only"
        );
        for p in [
            BudgetProfile::Default,
            BudgetProfile::Parity,
            BudgetProfile::Eval,
        ] {
            assert_eq!(BudgetProfile::parse(p.as_str()), Some(p));
        }
        assert_eq!(BudgetProfile::parse("huge"), None);
        assert_eq!(BudgetProfile::Default.named(), None);
        assert_eq!(BudgetProfile::Eval.named(), Some("eval"));
        assert_eq!(BudgetProfile::Parity.named(), Some("parity"));
    }

    /// D81: a non-default profile serves on loopback only (127.0.0.0/8 or
    /// `::1`); an IPv4-mapped loopback is refused (fail closed).
    #[test]
    fn non_default_profiles_need_a_loopback_listener() {
        let a = |s: &str| s.parse::<std::net::SocketAddr>().unwrap();
        for ok in ["127.0.0.1:0", "127.5.6.7:8765", "[::1]:0"] {
            assert_eq!(BudgetProfile::Eval.check_listen(a(ok)), Ok(()), "{ok}");
        }
        for bad in [
            "0.0.0.0:0",
            "192.0.2.1:8765",
            "[::]:0",
            "[::ffff:127.0.0.1]:0",
            "[2001:db8::1]:0",
        ] {
            for p in [BudgetProfile::Eval, BudgetProfile::Parity] {
                let e = p.check_listen(a(bad)).unwrap_err();
                assert_eq!(
                    e,
                    format!(
                        "--budget-profile {} needs a loopback --listen (127.0.0.0/8 or ::1); \
                         nothing was served",
                        p.as_str()
                    )
                );
            }
            assert_eq!(BudgetProfile::Default.check_listen(a(bad)), Ok(()));
        }
    }

    fn caps(i: u32, b: u32) -> Option<InFlightCaps> {
        Some(InFlightCaps {
            interactive: NonZeroU32::new(i).unwrap(),
            batch: NonZeroU32::new(b).unwrap(),
        })
    }

    #[test]
    fn what_one_search_may_hold_and_count() {
        let b = Budgets::default();
        assert_eq!((b.held_bytes, b.counted_places), (256 << 20, 4_000_000));
        let b = Budgets::parity();
        assert_eq!((b.held_bytes, b.counted_places), (usize::MAX, u64::MAX));
    }

    #[test]
    fn classes_follow_the_design_table() {
        use serde_json::json;
        let c = |t: &str, a: Value| call_class_with_history(t, &a, true).as_str();
        assert_eq!(
            call_class(
                "search_code",
                &json!({"query":"type:commit","syntax":"zoekt"})
            ),
            Class::Interactive
        );
        assert_eq!(c("search_code", json!({"query": "x"})), "interactive");
        assert_eq!(
            c("search_code", json!({"query": "x", "k": 5})),
            "interactive"
        );
        assert_eq!(c("search_code", json!({"query": "x", "k": null})), "batch");
        assert_eq!(
            c("search_code", json!({"query": "x", "mode": "repo_counts"})),
            "batch"
        );
        assert_eq!(
            c(
                "search_code",
                json!({"query": "x select:repo", "syntax": "zoekt"})
            ),
            "batch"
        );
        // A quoted literal is not a select, and a pattern is not parsed.
        assert_eq!(
            c(
                "search_code",
                json!({"query": "\"select:repo\"", "syntax": "zoekt"})
            ),
            "interactive"
        );
        assert_eq!(
            c("search_code", json!({"query": "x select:repo"})),
            "interactive"
        );
        for query in [
            "type:commit author:alice",
            "type:diff token",
            "(type:commit)",
        ] {
            assert_eq!(
                c("search_code", json!({"query":query,"syntax":"zoekt"})),
                "batch"
            );
        }
        for query in [
            r#""type:commit""#,
            "content:type:diff",
            "-type:commit",
            "x or type:diff",
        ] {
            assert_eq!(
                c("search_code", json!({"query":query,"syntax":"zoekt"})),
                "interactive"
            );
        }
        assert_eq!(
            c("search_code", json!({"history":"commits","query":""})),
            "batch"
        );
        assert_eq!(
            c("search_code", json!({"query":"type:commit"})),
            "interactive"
        );
        assert_eq!(c("explain_query", json!({"k": null})), "interactive");
        assert_eq!(c("list_refs", json!({"repo": "r"})), "interactive");
        assert_eq!(
            c("list_refs", json!({"repo": "r", "contains_commit": "ab"})),
            "batch"
        );
        assert_eq!(c("compare_revisions", json!({})), "batch");
        assert_eq!(
            c("where_else", json!({"target": {"blob": "ab"}})),
            "interactive"
        );
        assert_eq!(
            c("where_else", json!({"target": {"snippet": "a"}})),
            "batch"
        );
        assert_eq!(
            c(
                "where_else",
                json!({"target": {"blob": "ab"}, "mode": "near"})
            ),
            "batch"
        );
        for t in [
            "verify_claims",
            "search_sets",
            "lf_deps_who_uses",
            "lf_nav_references",
        ] {
            assert_eq!(c(t, json!({})), "batch", "{t}");
        }
        for t in [
            "glob",
            "list_tree",
            "read_file",
            "list_repos",
            "lf_nav_outline",
            "nope",
        ] {
            assert_eq!(c(t, json!({})), "interactive", "{t}");
        }
        // A nav page reached by a cursor (D47 item 3) is classified as its
        // first page: the tool decides, never the cursor.
        let cur = json!({"symbol": "f", "cursor": "lfc1.AAAAAAAAAAAAAAAAAAAAAA"});
        assert_eq!(c("lf_nav_definitions", cur.clone()), "batch");
        assert_eq!(c("lf_nav_references", cur.clone()), "batch");
        assert_eq!(c("lf_nav_outline", cur), "interactive");
        // So is a `search_code` page reached by a cursor: its own `k`,
        // `mode` and query decide, as on the first page. A later page
        // re-runs the search to its own end under that class's budgets
        // (search_code::search_code_paged).
        let g = "lfc1.AAAAAAAAAAAAAAAAAAAAAA";
        for (args, want) in [
            (json!({"query": "x", "cursor": g}), "interactive"),
            (json!({"query": "x", "k": 5, "cursor": g}), "interactive"),
            (json!({"query": "x", "k": null, "cursor": g}), "batch"),
            (
                json!({"query": "x", "k": 5, "order": "rank", "cursor": g}),
                "interactive",
            ),
        ] {
            let mut first = args.clone();
            first.as_object_mut().unwrap().remove("cursor");
            assert_eq!(c("search_code", args.clone()), want, "{args}");
            assert_eq!(c("search_code", first), want, "{args}");
        }
        // A `list_tree` page reached by a cursor (lane `list-tree-cursor`)
        // is interactive, as its first page; a later page lists one
        // directory of the pinned tree again, as the first did.
        for args in [
            json!({"repo": "r", "cursor": g}),
            json!({"repo": "r", "path": "src", "depth": 3, "cursor": g}),
        ] {
            let mut first = args.clone();
            first.as_object_mut().unwrap().remove("cursor");
            assert_eq!(c("list_tree", args.clone()), "interactive", "{args}");
            assert_eq!(c("list_tree", first), "interactive", "{args}");
        }
        // `search_code`'s `spans` (lane `list-tree-cursor`) never changes
        // the class: it decorates the rows the class already allows.
        for (args, want) in [
            (json!({"query": "x", "spans": true}), "interactive"),
            (json!({"query": "x", "k": null, "spans": true}), "batch"),
        ] {
            assert_eq!(c("search_code", args.clone()), want, "{args}");
        }
    }

    #[test]
    fn caps_count_per_principal_and_class() {
        let f = InFlight::new(caps(2, 1));
        let a = PrincipalId::new("a");
        let b = PrincipalId::new("b");
        let a1 = f.admit(&a, Surface::Agent, Class::Interactive).unwrap();
        let a2 = f.admit(&a, Surface::Agent, Class::Interactive).unwrap();
        let e = f.admit(&a, Surface::Agent, Class::Interactive).unwrap_err();
        assert_eq!(e.code, ErrorCode::Overloaded);
        assert_eq!(e.retry_after_ms, Some(RETRY_AFTER_MS));
        // The other class and the other principal are not affected.
        let ab = f.admit(&a, Surface::Agent, Class::Batch).unwrap();
        assert!(f.admit(&a, Surface::Agent, Class::Batch).is_err());
        let _b1 = f.admit(&b, Surface::Agent, Class::Interactive).unwrap();
        let _b2 = f.admit(&b, Surface::Agent, Class::Interactive).unwrap();
        let _bb = f.admit(&b, Surface::Agent, Class::Batch).unwrap();
        assert_eq!(f.running(&a, Surface::Agent, Class::Interactive), 2);
        drop(a1);
        assert_eq!(f.running(&a, Surface::Agent, Class::Interactive), 1);
        let a3 = f.admit(&a, Surface::Agent, Class::Interactive).unwrap();
        drop((a2, a3, ab));
        assert_eq!(f.running(&a, Surface::Agent, Class::Interactive), 0);
        assert_eq!(f.principals(), 1, "a's entry is gone, b's stays");
        // A refusal of a principal with nothing running leaves no entry.
        let one = InFlight::new(caps(1, 1));
        let held = one.admit(&a, Surface::Agent, Class::Batch).unwrap();
        assert!(one.admit(&a, Surface::Agent, Class::Batch).is_err());
        drop(held);
        assert_eq!(one.principals(), 0);
    }

    /// The web UI's calls have their own counters, with the same caps,
    /// apart from the same principal's agent calls.
    #[test]
    fn the_ui_counts_apart_from_the_agents() {
        let f = InFlight::new(caps(1, 1));
        let a = PrincipalId::new("a");
        let agent = f.admit(&a, Surface::Agent, Class::Batch).unwrap();
        assert!(f.admit(&a, Surface::Agent, Class::Batch).is_err());
        let ui = f.admit(&a, Surface::Ui, Class::Batch).unwrap();
        let e = f.admit(&a, Surface::Ui, Class::Batch).unwrap_err();
        assert_eq!(e.code, ErrorCode::Overloaded);
        assert_eq!(f.running(&a, Surface::Agent, Class::Batch), 1);
        assert_eq!(f.running(&a, Surface::Ui, Class::Batch), 1);
        assert_eq!(f.principals(), 2);
        drop(agent);
        assert_eq!(f.running(&a, Surface::Ui, Class::Batch), 1);
        assert!(f.admit(&a, Surface::Ui, Class::Batch).is_err());
        drop(f.admit(&a, Surface::Agent, Class::Batch).unwrap());
        drop(ui);
        assert_eq!(f.principals(), 0);
    }

    #[test]
    fn off_counts_nothing() {
        let f = InFlight::new(None);
        let a = PrincipalId::new("a");
        let held: Vec<_> = (0..1000)
            .map(|_| f.admit(&a, Surface::Agent, Class::Batch).unwrap())
            .collect();
        assert_eq!(f.running(&a, Surface::Agent, Class::Batch), 0);
        assert_eq!(f.principals(), 0);
        drop(held);
    }

    /// Many threads race for one principal's slots: exactly the cap are
    /// admitted, every slot comes back, and a panicking holder releases
    /// its slot while unwinding.
    #[test]
    fn the_cap_holds_under_contention_and_panics_release() {
        use std::sync::Barrier;
        let f = Arc::new(InFlight::new(caps(5, 2)));
        let a = PrincipalId::new("a");
        for round in 0..20 {
            let start = Arc::new(Barrier::new(64));
            let hold = Arc::new(Barrier::new(64));
            let admitted: usize = std::thread::scope(|s| {
                let hs: Vec<_> = (0..64)
                    .map(|_| {
                        let (f, a, start, hold) = (&f, &a, start.clone(), hold.clone());
                        s.spawn(move || {
                            start.wait();
                            let slot = f.admit(a, Surface::Agent, Class::Interactive);
                            // Every thread decides while the admitted ones
                            // still hold their slots.
                            hold.wait();
                            usize::from(slot.is_ok())
                        })
                    })
                    .collect();
                hs.into_iter().map(|h| h.join().unwrap()).sum()
            });
            assert_eq!(admitted, 5, "round {round}");
            assert_eq!(f.principals(), 0, "round {round}");
        }
        let r = std::thread::spawn({
            let f = f.clone();
            let a = a.clone();
            move || {
                let _slot = f.admit(&a, Surface::Agent, Class::Batch).unwrap();
                panic!("tool panicked");
            }
        })
        .join();
        assert!(r.is_err());
        assert_eq!(f.running(&a, Surface::Agent, Class::Batch), 0);
        assert_eq!(f.principals(), 0);
    }
}
