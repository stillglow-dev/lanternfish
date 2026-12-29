//! The `search_code` tool (design §6): `matches`, `files` and
//! `repo_counts`, over the request core.
//!
//! ```json
//! {"query": "healthHandler", "mode": "matches", "scope": {"repos": ["fixtures/alpha"], "path": "src/**"},
//!  "refs": ["refs/heads/*"], "k": 10}
//! {"query": "case:yes (file:\\.go$ or file:\\.rs$) Handler -test", "syntax": "zoekt"}
//! {"query": "TODO", "mode": "repo_counts", "refs": ["refs/heads/**"]}
//! ```
//!
//! - `syntax`: `pattern` (default: `query` is one literal, or a regex with
//!   `regex: true`) or `zoekt` (the D8 subset, [`crate::qs`]).
//! - `case_sensitive` defaults to true for `pattern`; for `zoekt` it is the
//!   default under `case:auto`.
//! - `k` counts `(repo, ref, path)` groups: absent is [`DEFAULT_K`], `null`
//!   is exhaustive (batch class). `repo_counts` is always exhaustive.
//! - With no `refs`, each repo's default branch.
//! - `lines_per_file` limits the lines *shown* per file; `match_count`
//!   always has the full count and `lines_omitted` says how many were not
//!   shown, so nothing is hidden silently. Lines longer than the line
//!   budget are cut at a character boundary and counted in `cut_lines`.
//! - `repo_counts` rows exist for every `(repo, ref)` with at least one
//!   match, plus every `(repo, ref)` whose count is a lower bound
//!   (`exact: false`, with a `budget` skip). Refs with no match have no row.
//! - `order` (ranking design §4.7): `canonical` or `rank`; absent is the
//!   server's `[serve.rank] default_order` on the default arm, ranked on
//!   `search_ranked1`, canonical elsewhere. Refused with `repo_counts`
//!   (order-free), and `rank` is refused when `[serve.rank] enabled =
//!   false` or on an alt backend. A ranked answer carries `rank` in the
//!   envelope and, on the default arm, a `category` per row; no score is
//!   ever returned.
//! - `cursor` (the default arm and the web UI only; [`Paging`]): the
//!   envelope's `cursor` of the previous page. A page that is cut by `k`
//!   or by the response caps, and by nothing else, carries `cursor`; a
//!   later page is the same search run again on the pinned snapshot with
//!   `k` raised by the rows of the earlier pages, from the row after the
//!   cursor's (see [`search_code_paged`]).

use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;

use serde::{Deserialize, Deserializer, Serialize};
use serde_json::Value;

use crate::admission::{CancelToken, Class, ClockRun};
use crate::canon;
use crate::core::{Core, Ctx, Group, RunOpts, SearchOutcome, Shown};
use crate::error::{ErrorCode, ToolError};
use crate::meta::{
    Envelope, ORDER_CANONICAL, ORDER_RANK, SkipScope, Skipped, Suggested, Truncation,
    TruncationReason, finish_skipped, rfc3339,
};
use crate::principal::Principal;
use crate::program::{Filter, FilterGroup, Program};
use crate::qs::{self, Defaults, Select};
use crate::rank::{EvalVariant, ForcedOpenRefused, Order, RankInfo, RankOpts};
use crate::trees::ItemKind;
use crate::visibility::RefHandle;

/// `k` when absent [T].
pub const DEFAULT_K: usize = 50;
/// Largest explicit `k` [T]; beyond it, use `k: null` (batch).
pub const MAX_K: usize = 10_000;

/// Query syntax.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Syntax {
    /// One pattern.
    #[default]
    Pattern,
    /// The D8 Zoekt-compatible subset.
    Zoekt,
}

/// Output mode.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Mode {
    /// Matching lines per file.
    Matches,
    /// Matching files with counts.
    Files,
    /// Exhaustive per-(repo, ref) counts.
    RepoCounts,
}

/// Response format. Transports render `concise` as `repo@ref:path:line`
/// text; the structured content is the same.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Format {
    /// Short text rendering.
    #[default]
    Concise,
    /// Full rendering.
    Detailed,
}

/// `scope`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ScopeArg {
    /// Repo ids (or unique `owner/name` shorthands); absent = every visible
    /// repo.
    #[serde(default)]
    pub repos: Option<Vec<String>>,
    /// A path glob (§4.4), anchored at the repo root.
    #[serde(default)]
    pub path: Option<String>,
}

fn some<'de, D: Deserializer<'de>>(d: D) -> Result<Option<Option<usize>>, D::Error> {
    Option::<usize>::deserialize(d).map(Some)
}

/// `search_code` arguments.
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SearchCodeArgs {
    /// The pattern or query string.
    pub query: String,
    /// `pattern` or `zoekt`.
    #[serde(default)]
    pub syntax: Syntax,
    /// The pattern is a regex (`pattern`), or terms are (`zoekt`, default
    /// true).
    #[serde(default)]
    pub regex: Option<bool>,
    /// Case sensitivity.
    #[serde(default)]
    pub case_sensitive: Option<bool>,
    /// Output mode (default `matches`; `select:` may set it).
    #[serde(default)]
    pub mode: Option<Mode>,
    /// Repos and path.
    #[serde(default)]
    pub scope: Option<ScopeArg>,
    /// Refs and ref globs per repo.
    #[serde(default)]
    pub refs: Option<Vec<String>>,
    /// Absent: [`DEFAULT_K`]; `null`: exhaustive.
    #[serde(default, deserialize_with = "some")]
    pub k: Option<Option<usize>>,
    /// At most this many `(repo, ref, path)` groups per repo, all its refs
    /// together, in canonical order (`matches` and `files`).
    #[serde(default)]
    pub per_repo_limit: Option<u64>,
    /// Lines shown per file.
    #[serde(default)]
    pub lines_per_file: Option<usize>,
    /// Context lines around each shown matching line, 0..=[`MAX_CONTEXT`]
    /// (`matches` only; design web-ui.md §16.2).
    #[serde(default)]
    pub context: Option<usize>,
    /// A snapshot token from an earlier response.
    #[serde(default)]
    pub snapshot: Option<String>,
    /// `concise` or `detailed`.
    #[serde(default)]
    pub response_format: Option<Format>,
    /// `canonical` or `rank` (ranking design §4.7); absent: the server's
    /// default.
    #[serde(default)]
    pub order: Option<Order>,
    /// An evaluation variant of ranked order ([`EvalVariant`]). Never
    /// deserialized: `tools.rs` takes the `rank_eval` argument out and sets
    /// this only where `[serve.rank] eval_variants` serves it, so
    /// everywhere else `rank_eval` is refused as any unknown argument is,
    /// with the same message.
    #[serde(skip)]
    pub rank_eval: Option<EvalVariant>,
    /// Each `matches` row also carries [`MatchRow::spans`] (lane
    /// `list-tree-cursor`, web-ui.md Q5). Never deserialized: `tools.rs`
    /// takes the `spans` argument out on the default arm's agent
    /// transports only, so everywhere else `spans` is refused as any
    /// unknown argument is, with the same message.
    #[serde(skip)]
    pub spans: bool,
}

/// A `matches` row.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct MatchRow {
    /// Repo id.
    pub repo: String,
    /// Full ref name.
    #[serde(rename = "ref")]
    pub ref_name: String,
    /// Path.
    pub path: String,
    /// `path` is longer than any path a call can name, and cut there.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub path_cut: bool,
    /// The whole path of a cut one, for the cursor. Never in an answer.
    #[serde(skip)]
    pub whole_path: Option<Box<str>>,
    /// The ref's pinned commit.
    pub indexed_commit: String,
    /// All matching lines of the file.
    pub match_count: u64,
    /// `[line, text]`.
    pub lines: Vec<(u64, String)>,
    /// Lines not shown (`lines_per_file`).
    #[serde(skip_serializing_if = "is_zero")]
    pub lines_omitted: u64,
    /// Lines whose text was cut.
    #[serde(skip_serializing_if = "is_zero")]
    pub cut_lines: u64,
    /// `[line, text]` of the lines within `context` of a shown matching
    /// line that are not matching lines of the file (shown or not), in
    /// line order (web-ui.md §16.2).
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub context: Vec<(u64, String)>,
    /// Context lines whose text was cut.
    #[serde(skip_serializing_if = "is_zero")]
    pub context_cut_lines: u64,
    /// Context was asked for and stops here: this row and every row after
    /// it have none. Why: `response_size` (context is cut before any
    /// match), `unreadable` (this file's content could not be read again),
    /// or `deadline` (the call's deadline or a cancel came first).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub context_cut: Option<ContextCut>,
    /// The path category of a ranked row on the default arm (`source`,
    /// `test`, `docs`, `vendored`, `generated`; ranking design §4.6).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub category: Option<&'static str>,
    /// Asked for with `spans: true` (default arm only): where the matches
    /// fall in each of `lines`, one list per line in the same order, each
    /// `[start, end)` a byte offset into that line's text as shown (UTF-8,
    /// on character boundaries, sorted, merged where they overlap or
    /// touch). Taken from the core's verified match, not searched again.
    /// A line cut at the line budget keeps the spans inside its text,
    /// clipped at the cut; a line whose matches all fall past the cut has
    /// an empty list. (A query that can match the empty string is refused,
    /// so no other line has one.)
    #[serde(skip_serializing_if = "Option::is_none")]
    pub spans: Option<crate::core::LineSpans>,
    /// A text in `lines` or `context`, as shown, is not the file's own
    /// bytes: a byte that is not valid UTF-8 is shown as U+FFFD. Absent
    /// otherwise, also when the file holds that character itself.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub text_lossy: bool,
}

/// Most context lines per side.
pub const MAX_CONTEXT: usize = 5;

/// Why context stops at a row (web-ui.md §16.2).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ContextCut {
    /// The response size: context is cut before any match.
    ResponseSize,
    /// The file's content could not be read again.
    Unreadable,
    /// The call's deadline or a cancel.
    Deadline,
}

/// Blob bytes kept for reuse while context is attached [T]: rows that
/// share a blob (the same file on several refs) read it once.
const CONTEXT_MEMO_BYTES: usize = 16 << 20;

/// A `files` row.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct FileRow {
    /// Repo id.
    pub repo: String,
    /// Full ref name.
    #[serde(rename = "ref")]
    pub ref_name: String,
    /// Path.
    pub path: String,
    /// `path` is longer than any path a call can name, and cut there.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub path_cut: bool,
    /// The whole path of a cut one, for the cursor. Never in an answer.
    #[serde(skip)]
    pub whole_path: Option<Box<str>>,
    /// The ref's pinned commit.
    pub indexed_commit: String,
    /// Matching lines in the file.
    pub match_count: u64,
    /// As [`MatchRow::category`].
    #[serde(skip_serializing_if = "Option::is_none")]
    pub category: Option<&'static str>,
}

/// A `repo_counts` row.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct CountRow {
    /// Repo id.
    pub repo: String,
    /// Full ref name.
    #[serde(rename = "ref")]
    pub ref_name: String,
    /// The ref's pinned commit.
    pub indexed_commit: String,
    /// Matching lines.
    pub match_count: u64,
    /// Matching files.
    pub file_count: u64,
    /// False: the counts are lower bounds (see `skipped[]`).
    pub exact: bool,
}

/// A page's only row is served whole up to this size even when the
/// response limit is smaller [T].
const WHOLE_ROW_BYTES: usize = 64 << 10;

impl MatchRow {
    fn whole_path(&self) -> &str {
        self.whole_path.as_deref().unwrap_or(&self.path)
    }

    /// Keep the most lines with which the row takes at most `max` bytes
    /// of JSON, and at least one; whether any was left out.
    fn fit_lines(&mut self, max: usize) -> bool {
        fn size<T: Serialize>(v: &T) -> usize {
            serde_json::to_vec(v).map_or(0, |v| v.len()) + 1
        }
        let all = self.lines.len();
        let list = |r: &MatchRow| size(&r.lines) + r.spans.as_ref().map_or(0, size);
        // The rest of the row, and room for a longer `lines_omitted`.
        let mut used = size(self) - list(self) + 32;
        let mut keep = 0;
        while keep < all {
            used += size(&self.lines[keep]);
            used += self.spans.as_ref().map_or(0, |s| size(&s[keep]));
            if used > max && keep > 0 {
                break;
            }
            keep += 1;
        }
        self.lines.truncate(keep);
        if let Some(s) = &mut self.spans {
            s.truncate(keep);
        }
        keep < all
    }
}

impl FileRow {
    fn whole_path(&self) -> &str {
        self.whole_path.as_deref().unwrap_or(&self.path)
    }
}

fn is_zero(n: &u64) -> bool {
    *n == 0
}

/// The results of one mode.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(untagged)]
pub enum Results {
    /// `matches`.
    Matches(Vec<MatchRow>),
    /// `files`.
    Files(Vec<FileRow>),
    /// `repo_counts`.
    RepoCounts(Vec<CountRow>),
}

impl Results {
    /// Rows.
    pub fn len(&self) -> usize {
        match self {
            Results::Matches(r) => r.len(),
            Results::Files(r) => r.len(),
            Results::RepoCounts(r) => r.len(),
        }
    }

    /// No rows.
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Keep the first `n` rows.
    fn truncate(&mut self, n: usize) {
        match self {
            Results::Matches(r) => r.truncate(n),
            Results::Files(r) => r.truncate(n),
            Results::RepoCounts(r) => r.truncate(n),
        }
    }

    /// `(repo, ref, path)` of row `i` (`matches` and `files`).
    fn names(&self, i: usize) -> Option<(&str, &str, &str)> {
        match self {
            Results::Matches(r) => r
                .get(i)
                .map(|x| (x.repo.as_str(), x.ref_name.as_str(), x.whole_path())),
            Results::Files(r) => r
                .get(i)
                .map(|x| (x.repo.as_str(), x.ref_name.as_str(), x.whole_path())),
            Results::RepoCounts(_) => None,
        }
    }
}

/// The response.
pub type SearchCodeResponse = Envelope<Results>;

fn invalid(d: impl Into<String>) -> ToolError {
    ToolError::new(ErrorCode::InvalidQuery).detail(d)
}

/// What a request compiles to, before it runs.
#[derive(Debug, Clone)]
pub struct Compiled {
    /// The program (path filter included).
    pub program: Program,
    /// Effective mode.
    pub mode: Mode,
    /// Effective k.
    pub k: Option<usize>,
    /// Admission class.
    pub class: Class,
    /// `per_repo_limit`.
    pub per_repo_limit: Option<usize>,
    /// The query string's `rev:` values as a `refs` list (D63); `None`
    /// without one. Never set together with the `refs` parameter.
    pub rev: Option<Vec<String>>,
}

impl Compiled {
    /// The `refs` list the request runs over: the query's `rev:` values,
    /// else the `refs` parameter ([`compile`] refuses a request with both).
    pub fn refs<'a>(&'a self, a: &'a SearchCodeArgs) -> Option<&'a [String]> {
        self.rev.as_deref().or(a.refs.as_deref())
    }
}

/// Refuse an empty `scope.repos` or `refs` list (design §17.1, LOW 4). An
/// empty list is almost always an argument-building bug, and any answer
/// to it (nothing, every ref, the default branches) reads as a real one.
/// Depends on the request alone.
pub fn check_lists(repos: Option<&[String]>, refs: Option<&[String]>) -> Result<(), ToolError> {
    if repos.is_some_and(<[String]>::is_empty) {
        return Err(ToolError::new(ErrorCode::InvalidArgument)
            .detail("scope.repos is empty")
            .hint("omit scope.repos to search every visible repo"));
    }
    if refs.is_some_and(<[String]>::is_empty) {
        return Err(ToolError::new(ErrorCode::InvalidArgument)
            .detail("refs is empty")
            .hint("omit refs for each repo's default branch, or use [\"refs/**\"] for all refs"));
    }
    Ok(())
}

/// Compile the arguments (pure: no snapshot, no view).
pub fn compile(a: &SearchCodeArgs) -> Result<Compiled, ToolError> {
    check_lists(
        a.scope.as_ref().and_then(|s| s.repos.as_deref()),
        a.refs.as_deref(),
    )?;
    let (mut program, select, rev) = match a.syntax {
        Syntax::Pattern => {
            let q = lanternfish_core::Query {
                id: "q".into(),
                class: lanternfish_core::QueryClass::C1,
                pattern: a.query.clone(),
                is_regex: a.regex.unwrap_or(false),
                case_sensitive: a.case_sensitive.unwrap_or(true),
                filters: Default::default(),
                k: None,
            };
            (Program::single(q)?, None, None)
        }
        Syntax::Zoekt => {
            let p = qs::parse(
                &a.query,
                Defaults {
                    regex: a.regex.unwrap_or(true),
                    case_sensitive: a.case_sensitive,
                },
            )?;
            // D63 item 5: refused, never merged, even when the two are
            // equal. Depends on the request alone, like `check_lists`.
            if p.rev.is_some() && a.refs.is_some() {
                return Err(ToolError::new(ErrorCode::InvalidArgument)
                    .detail("rev: in the query and the refs parameter are both set")
                    .hint("use one: drop refs, or move the rev: values into refs"));
            }
            (p.program, p.select, p.rev)
        }
    };
    let from_select = select.map(|s| match s {
        Select::Repo => Mode::RepoCounts,
        Select::File => Mode::Files,
    });
    let mode = match (a.mode, from_select) {
        (Some(m), Some(s)) if m != s => {
            return Err(invalid("select: and mode disagree").hint("drop one of them"));
        }
        (Some(m), _) | (None, Some(m)) => m,
        (None, None) => Mode::Matches,
    };
    if let Some(p) = a.scope.as_ref().and_then(|s| s.path.as_deref()) {
        program = program.and_filter(FilterGroup::one(Filter::Path(canon::path_glob(p)?)));
    }
    let k = match mode {
        Mode::RepoCounts => {
            if a.order.is_some() {
                return Err(invalid("order does not apply to repo_counts").hint("drop order"));
            }
            if matches!(a.k, Some(Some(_))) {
                return Err(invalid("k does not apply to repo_counts").hint("drop k"));
            }
            if a.lines_per_file.is_some() {
                return Err(invalid("lines_per_file does not apply to repo_counts"));
            }
            None
        }
        _ => match a.k {
            None => Some(DEFAULT_K),
            Some(None) => None,
            Some(Some(0)) => return Err(invalid("k must be at least 1")),
            Some(Some(k)) if k > MAX_K => {
                return Err(invalid(format!("k over {MAX_K}"))
                    .hint("pass k: null for an exhaustive (batch) search, or mode=repo_counts"));
            }
            Some(Some(k)) => Some(k),
        },
    };
    if mode == Mode::Files && a.lines_per_file.is_some() {
        return Err(invalid("lines_per_file does not apply to files"));
    }
    match a.context {
        Some(_) if mode != Mode::Matches => {
            return Err(invalid("context applies to mode matches only"));
        }
        Some(n) if n > MAX_CONTEXT => {
            return Err(invalid(format!("context: 0 to {MAX_CONTEXT}")));
        }
        _ => {}
    }
    let per_repo_limit = match a.per_repo_limit {
        None => None,
        Some(_) if mode == Mode::RepoCounts => {
            return Err(ToolError::new(ErrorCode::InvalidArgument)
                .detail("per_repo_limit does not apply to repo_counts")
                .hint("repo_counts already has one row per (repo, ref)"));
        }
        Some(n) if n == 0 || n > MAX_K as u64 => {
            return Err(ToolError::new(ErrorCode::InvalidArgument)
                .detail(format!("per_repo_limit must be 1..={MAX_K}")));
        }
        Some(n) => Some(n as usize),
    };
    let class = if k.is_some() {
        Class::Interactive
    } else {
        Class::Batch
    };
    Ok(Compiled {
        program,
        mode,
        k,
        class,
        per_repo_limit,
        rev,
    })
}

/// Do the arguments `args` of a call, as sent, ask for `repo_counts`
/// (`mode`, or `select:repo` in the query)? For the text of an answer
/// without a row to tell by.
pub(crate) fn asks_for_counts(args: &Value) -> bool {
    match args.get("mode").and_then(Value::as_str) {
        Some(mode) => mode == "repo_counts",
        None => query_string(args)
            .is_some_and(|p| p.is_ok_and(|p| matches!(p.select, Some(Select::Repo)))),
    }
}

/// Does the query string of a call with the arguments `args`, as sent, name
/// refs (a `rev:` term)? A query that does not parse gets no answer; it is
/// not said to be without one.
pub(crate) fn names_refs(args: &Value) -> bool {
    query_string(args).is_some_and(|p| p.map_or(true, |p| p.rev.is_some()))
}

/// The parsed query of a call with `syntax: "zoekt"`, as [`compile`] parses
/// it; `None` for any other call.
fn query_string(args: &Value) -> Option<Result<qs::Parsed, ToolError>> {
    if args["syntax"] != "zoekt" {
        return None;
    }
    let given = Defaults {
        regex: args["regex"].as_bool().unwrap_or(true),
        case_sensitive: args["case_sensitive"].as_bool(),
    };
    Some(qs::parse(args["query"].as_str().unwrap_or(""), given))
}

/// [`compile`] for a caller that takes the program and resolves refs from
/// its own arguments (a `search_sets` term, a `verify_claims` subject): a
/// `rev:` term is refused, because dropping it would search other refs
/// than the query names.
pub fn compile_unscoped(a: &SearchCodeArgs) -> Result<Compiled, ToolError> {
    const DROP_REV: &str = "drop the rev: term; the refs come from this tool's own arguments";
    let c = compile(a).map_err(|e| qs::rev_refusal_with(e, DROP_REV))?;
    if c.rev.is_some() {
        return Err(ToolError::new(ErrorCode::UnsupportedQuery)
            .detail("rev: is not supported in this query")
            .hint(DROP_REV));
    }
    Ok(c)
}

/// The order a compiled request runs in (ranking design §4.7, §8.6): its
/// own `order`, else `search_ranked1`'s ranked order, else the server's
/// `default_order` on the default arm, else canonical. `repo_counts` is
/// order-free (an explicit `order` was refused by [`compile`]). `rank` is
/// refused when ranking is disabled or the server runs an alt backend.
/// Depends on the request and the configuration only.
pub fn effective_order(core: &Core, a: &SearchCodeArgs, c: &Compiled) -> Result<Order, ToolError> {
    if c.mode == Mode::RepoCounts {
        return Ok(Order::Canonical);
    }
    let cfg = core.rank_config();
    let arm = core.toolset().arm();
    let order = match a.order {
        Some(o) => o,
        None if arm.is_ranked() => Order::Rank,
        None if arm.offers_order() && core.backend_name().is_none() => cfg.default_order,
        None => Order::Canonical,
    };
    if order == Order::Rank {
        if !cfg.enabled {
            return Err(ToolError::new(ErrorCode::InvalidArgument)
                .detail("ranked order is not enabled on this server")
                .hint("drop order, or use order: \"canonical\""));
        }
        if core.backend_name().is_some() {
            return Err(ToolError::new(ErrorCode::InvalidArgument)
                .detail("ranked order is not available on this server's search backend")
                .hint("drop order, or use order: \"canonical\""));
        }
    }
    Ok(order)
}

/// Refuse a `rank_eval` that selects nothing or that comes with canonical
/// order (it needs `order: "rank"`, explicit or the server's default).
/// Depends on the request and the configuration only.
fn check_rank_eval(core: &Core, e: &EvalVariant, order: Order) -> Result<(), ToolError> {
    // `tools.rs` sets `rank_eval` only where it is served; an in-process
    // caller that sets it elsewhere is refused too.
    if !core.rank_config().eval_variants || !core.toolset().arm().offers_order() {
        return Err(ToolError::new(ErrorCode::InvalidArgument)
            .detail("rank_eval is not served on this server")
            .hint("see the tool's input schema"));
    }
    if order != Order::Rank {
        return Err(ToolError::new(ErrorCode::InvalidArgument)
            .detail("rank_eval applies to ranked order only")
            .hint("add order: \"rank\", or drop rank_eval"));
    }
    if e.is_empty() {
        return Err(ToolError::new(ErrorCode::InvalidArgument)
            .detail("rank_eval selects no variant")
            .hint("name weights, score or profile, or drop rank_eval"));
    }
    Ok(())
}

/// The refusal of `spans` set by an in-process caller on an arm that does
/// not offer match spans (a frozen arm's answers never gain a key).
/// `tools.rs` sets `spans` on the default arm's agent transports only, so
/// this is not reachable from a request today; where `spans` comes in a
/// request on such an arm it stays in the arguments and is refused when
/// they are parsed, as any unknown argument is. This error is that one:
/// the parse of `{"spans": true}` alone, with `tools.rs`'s code and hint,
/// so it cannot differ from it should it ever become reachable. Checked
/// before anything else, as the parse comes before everything.
fn spans_not_an_argument() -> ToolError {
    match serde_json::from_value::<SearchCodeArgs>(serde_json::json!({"spans": true})) {
        Err(e) => ToolError::new(ErrorCode::InvalidArgument)
            .detail(e.to_string())
            .hint("see the tool's input schema"),
        Ok(_) => ToolError::internal(),
    }
}

/// The refusal of a forced `open` profile. Its code and text depend on
/// the configuration and on which case refused it; under `auto` the case
/// is the one bit `rank.profile` already tells this caller (ranking design
/// §5.2), and under any other setting every caller gets the same one.
fn forced_open_refused(why: ForcedOpenRefused) -> ToolError {
    let e = ToolError::new(ErrorCode::InvalidArgument);
    match why {
        ForcedOpenRefused::Setting => e.detail(
            "rank_eval profile \"open\" is served only with [serve.rank] profile = \"auto\"",
        ),
        ForcedOpenRefused::View => e.detail(
            "rank_eval profile \"open\" is served only to a caller from whom nothing indexed is \
             hidden",
        ),
    }
    .hint("drop rank_eval.profile, or use \"strict\"")
}

/// The `budget` hint of a ranked answer (ranking design §4.5): it names
/// only the request's own parameters.
pub const RANK_BUDGET_HINT: &str = "ranked order scores every match; narrow with scope.path, \
     file: or refs, or use order: \"canonical\" to stop at the first k";

/// Run `search_code` for `p`, without cursors (the evaluation arms'
/// agent transports, and every caller outside [`crate::tools`]).
pub fn search_code(
    core: &Core,
    p: &Principal,
    a: &SearchCodeArgs,
    cancel: CancelToken,
) -> Result<SearchCodeResponse, ToolError> {
    search_code_paged(core, p, a, cancel, None)
}

/// The tool name (cursors are bound to it).
pub const NAME: &str = "search_code";

/// How a `search_code` call pages: the default arm's agent transports and
/// the web UI's calls (on every arm). Elsewhere no answer carries a
/// cursor, and `cursor` is not an argument at all.
#[derive(Debug, Clone, Default)]
pub struct Paging {
    /// The `cursor` argument: the previous page's envelope `cursor`.
    pub cursor: Option<String>,
    /// The call's arguments when its text rendering is read (an agent
    /// transport): a page then also fits one page of the client whole
    /// ([`crate::page`]), so the next page starts after the last row the
    /// text showed. `None` for the web UI, which renders the structured
    /// answer.
    pub text_args: Option<Value>,
    /// The form of the answer the call asked for: a page fits it
    /// ([`crate::page`]).
    pub form: crate::tools::AnswerForm,
    /// A `budget` answer whose rows the response caps cut, when the stop
    /// was the byte budget, pages through the rows found (P5§23.7). The
    /// default arm's agent transports only.
    pub budget_cap: bool,
    /// The `lines_per_file` of a call that gives none, in the mode that
    /// takes one ([`LEAN_LINES_PER_FILE`] for the lean arm's agents).
    /// `None`: every line, as everywhere else.
    pub lines_per_file: Option<usize>,
    /// The envelope says how many repositories the call is over
    /// ([`Envelope::scope_repos`]).
    pub count_scope: bool,
}

/// Lines shown per file on the lean arm when the call does not say.
pub const LEAN_LINES_PER_FILE: usize = 5;

/// Bytes kept free in a page that may carry a cursor: `,"cursor":"lfc1.`
/// with 22 characters and `"`, and `,"before":` with 20 digits, with room
/// to spare.
const CURSOR_RESERVE: usize = 80;

/// How many more runs a later page may make after a grant put more rows
/// before its cursor than the earlier pages returned (see
/// [`search_code_paged`]). A loop guard, not the cost bound: each run
/// at least doubles `k` or reaches the exact `k`, and a run whose `k`
/// covers every visible row is not cut by `k`, so a page makes at most
/// about log2(visible rows) + 2 runs. Each run has the class's byte
/// budget; the call's wall-time budget is shared by all its runs, so a
/// deep re-run ends with `budget` and no cursor at the call's deadline.
const GRANT_RERUNS: usize = 64;

/// A stand-in of a cursor token's exact length, so the text cap sees the
/// bytes the real token will take.
pub(crate) fn cursor_placeholder() -> String {
    format!("{}{}", crate::lease::CURSOR_PREFIX, "A".repeat(22))
}

/// The truncation hint of a page cut by `k` that has a cursor.
pub const MORE_FILES_CURSOR_HINT: &str =
    "more files matched: pass cursor for the next page, or raise k, or narrow the scope";

/// The truncation hint of a page cut by the response caps that has a
/// cursor.
pub const CAP_CURSOR_HINT: &str = "response size cap: pass cursor for the next page, or lower k \
     or lines_per_file, or use mode=files";

/// The truncation hint of a page of a budget-stopped answer that the
/// response caps (or, on a later page, `k`) cut and that has a cursor
/// (P5§23.7).
pub const BUDGET_CAP_CURSOR_HINT: &str = "verification stopped on the byte budget (see skipped[] \
     for what was not verified) and this page does not hold every row it found: pass cursor for \
     the rest of those rows, or lower lines_per_file, or use mode=files, or narrow the scope";

/// The truncation hint of a budget-stopped answer that the response caps
/// cut and that has no cursor (the time budget or the path-only listing
/// budget stopped it: a repeat might not stop at the same place).
pub const BUDGET_CAP_HINT: &str = "a budget stopped verification (see skipped[] for what was not \
     verified) and the response size cap cut the rows it found: lower k or lines_per_file, or use \
     mode=files, or narrow the scope";

/// The hint of a page that carries a cursor, by its truncation.
fn cursor_hint(kind: Truncation) -> &'static str {
    match kind {
        Truncation::KLimit => MORE_FILES_CURSOR_HINT,
        Truncation::Budget => BUDGET_CAP_CURSOR_HINT,
        _ => CAP_CURSOR_HINT,
    }
}

/// A later page of a budget-stopped answer in another admission class
/// than the page that made its cursor (`k: null` is batch, a number is
/// interactive): the answer belongs to the class whose byte budget stopped
/// it, and a page must repeat that stop under that class's budget. (The
/// two budgets usually differ, but an operator may set them equal, so the
/// detail never says they differ.) The owner's own live cursor with
/// another argument is `invalid_argument` (D47 decided rule 1); `k` may
/// otherwise change between pages, so this is said apart, naming the
/// class.
fn class_switch_refused(was: &str, now: Class) -> ToolError {
    let keep = if was == Class::Batch.as_str() {
        "k: null"
    } else {
        "a number for k"
    };
    ToolError::new(ErrorCode::InvalidArgument)
        .detail(format!(
            "this cursor pages a budget-stopped answer found under the {was} byte budget, and this \
             call is {}: the answer belongs to the {was} class, and a later page repeats its stop \
             in that class only",
            now.as_str()
        ))
        .hint(format!(
            "pass {keep} with this cursor, as on the page that made it, or repeat without cursor"
        ))
}

/// Where a byte budget stopped verification (P5§23.7): what a later page
/// of a budget-stopped answer must repeat exactly. Under one pinned
/// snapshot and one view the byte-budget stop is a function of the query,
/// the scope and the class, never of `k`, so equal counters on an equal
/// view mean the same verified documents and the same rows.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct BudgetStop {
    /// The view generation (the envelope's `generation`).
    view: String,
    /// The admission class whose byte budget stopped it (`interactive` or
    /// `batch`): a page of another class has another budget, so it is
    /// refused as an argument change ([`class_switch_refused`]).
    class: String,
    /// Documents verified before the stop.
    docs: u64,
    /// Bytes verified before the stop.
    bytes: u64,
}

/// Where a `search_code` page resumes, stored under the lease (never
/// sent): the last returned row by names (never internal ids: a lease's
/// pin may move to a renumbered generation), with its score under ranked
/// order, and the rows returned so far.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct Resume {
    /// Rows on this page and the earlier ones.
    rows: u64,
    /// The profile that ordered the page (`None`: canonical order).
    profile: Option<String>,
    /// The last row's rank score (ranked order only).
    score: Option<u64>,
    /// The internal generation that ordered the page, when the order read
    /// `open`-only inputs (ranking R2, §5.4): a resume on another one is
    /// refused. Absent otherwise.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    generation: Option<u64>,
    /// A page of a budget-stopped answer: the stop every later page must
    /// repeat (P5§23.7). Absent otherwise.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    budget: Option<BudgetStop>,
    repo: String,
    #[serde(rename = "ref")]
    ref_name: String,
    path: String,
}

/// One length-prefixed field of a cursor digest.
fn field(h: &mut blake3::Hasher, b: &[u8]) {
    h.update(&(b.len() as u64).to_le_bytes());
    h.update(b);
}

/// An optional field: absent and present differ in the digest.
fn opt_field(h: &mut blake3::Hasher, v: Option<&[u8]>) {
    match v {
        Some(x) => {
            field(h, b"+");
            field(h, x);
        }
        None => field(h, b"-"),
    }
}

fn list_field(h: &mut blake3::Hasher, v: Option<&[String]>) {
    match v {
        Some(xs) => {
            field(h, b"+");
            field(h, &(xs.len() as u64).to_le_bytes());
            for x in xs {
                field(h, x.as_bytes());
            }
        }
        None => field(h, b"-"),
    }
}

/// The cursor's argument digest: every argument as given except `k`,
/// `snapshot` and `response_format`, which may change between pages, with
/// the effective mode and order and, under ranked order, the weight
/// version. `begin_cursor` needs it before any view, so the profile, a
/// function of the view, is checked against the stored [`Resume`]
/// instead.
fn cursor_digest(
    a: &SearchCodeArgs,
    c: &Compiled,
    order: Order,
    weights: crate::rank::Weights,
) -> [u8; 32] {
    let num = |n: Option<u64>| n.map(u64::to_le_bytes);
    let flag = |b: Option<bool>| b.map(|x| [u8::from(x)]);
    let mut h = blake3::Hasher::new_derive_key("lanternfish-search-cursor-v1");
    field(&mut h, a.query.as_bytes());
    field(
        &mut h,
        match a.syntax {
            Syntax::Pattern => b"pattern",
            Syntax::Zoekt => b"zoekt",
        },
    );
    opt_field(&mut h, flag(a.regex).as_ref().map(|x| &x[..]));
    opt_field(&mut h, flag(a.case_sensitive).as_ref().map(|x| &x[..]));
    field(
        &mut h,
        match c.mode {
            Mode::Matches => b"matches",
            Mode::Files => b"files",
            Mode::RepoCounts => b"repo_counts",
        },
    );
    let scope = a.scope.as_ref();
    list_field(&mut h, scope.and_then(|s| s.repos.as_deref()));
    opt_field(
        &mut h,
        scope.and_then(|s| s.path.as_deref()).map(str::as_bytes),
    );
    list_field(&mut h, a.refs.as_deref());
    opt_field(&mut h, num(a.per_repo_limit).as_ref().map(|x| &x[..]));
    opt_field(
        &mut h,
        num(a.lines_per_file.map(|n| n as u64))
            .as_ref()
            .map(|x| &x[..]),
    );
    opt_field(
        &mut h,
        num(a.context.map(|n| n as u64)).as_ref().map(|x| &x[..]),
    );
    field(&mut h, order.as_str().as_bytes());
    if order == Order::Rank {
        field(&mut h, weights.version.as_bytes());
    }
    // Spans are bound only when asked for (they change the rows' bytes,
    // and so where the caps cut a page), so every other digest is
    // unchanged.
    if a.spans {
        field(&mut h, b"spans");
    }
    // An evaluation variant is bound only when present, likewise: a cursor
    // never resumes under another table or another forced profile.
    if let Some(e) = &a.rank_eval {
        field(&mut h, b"rank_eval");
        field(
            &mut h,
            serde_json::to_string(e).unwrap_or_default().as_bytes(),
        );
    }
    *h.finalize().as_bytes()
}

/// Run `search_code` for `p`; `paging` where cursors are offered.
///
/// **How a later page is computed.** Nothing but [`Resume`] is stored per
/// cursor (a few names and numbers, under the lease's cap of
/// [`crate::lease::CURSORS_PER_LEASE`] cursors). A page after a cursor
/// runs the same search again on the cursor's pinned snapshot, with the
/// view recomputed (a revocation applies), and with `k` raised to the
/// rows of the earlier pages plus this call's `k`; it then drops the rows
/// at or before the cursor's row in the answer's total order (canonical
/// `(repo, ref, path)`, or ranked `(score desc, (repo, ref, path))`), and
/// keeps at most `k`. So a page is exactly the rows a single call with
/// that larger `k` returns after the earlier pages' rows, with that
/// call's `complete`, `exact_topk`, `skipped[]` and budgets: pages
/// concatenate to the one large-`k` answer, `per_repo_limit` and score
/// ties included. A grant between pages puts more rows before the cursor
/// than the earlier pages returned; such a page runs again with `k`
/// raised to cover them ([`GRANT_RERUNS`]), so it still holds `k` rows
/// when that many exist after the cursor. It costs what that larger call costs (canonical order
/// verifies up to the page's end; ranked order verifies every candidate
/// on every page, as any ranked call does), under the class the call's
/// own arguments give (`admission::call_class`): a deep page reaches the
/// class's budget sooner and then ends with `budget`, paged on only under
/// P5§23.7's rules (a byte-budget stop the caps or `k` cut, whose cursor
/// binds the stop; a later page of it must repeat that stop or is
/// refused).
pub fn search_code_paged(
    core: &Core,
    p: &Principal,
    a: &SearchCodeArgs,
    cancel: CancelToken,
    paging: Option<&Paging>,
) -> Result<SearchCodeResponse, ToolError> {
    counted(core, answer(core, p, a, cancel, paging, None))
}

/// [`search_code`] where no cursor is offered; with `page` (what an
/// agent's call asked) trailing rows are left out until the answer fits
/// one page ([`crate::page`]), as the response size cap leaves them out.
pub(crate) fn search_code_fitted(
    core: &Core,
    p: &Principal,
    a: &SearchCodeArgs,
    cancel: CancelToken,
    page: Option<crate::page::Asked<'_>>,
) -> Result<SearchCodeResponse, ToolError> {
    counted(core, answer(core, p, a, cancel, None, page))
}

fn counted(
    core: &Core,
    r: Result<SearchCodeResponse, ToolError>,
) -> Result<SearchCodeResponse, ToolError> {
    // One count per ranked answer served, by the profile it names
    // (ranking design §5.3, the operator's `/readyz`); refusals and the
    // runs inside one call are not counted.
    if let Ok(env) = &r
        && let Some(info) = env.rank
    {
        core.count_rank_served(info.profile);
    }
    r
}

/// [`search_code_paged`]'s answer, uncounted.
fn answer(
    core: &Core,
    p: &Principal,
    a: &SearchCodeArgs,
    cancel: CancelToken,
    paging: Option<&Paging>,
    page: Option<crate::page::Asked<'_>>,
) -> Result<SearchCodeResponse, ToolError> {
    // What the call asked, where its answer is fitted to one page: given,
    // or the paged call's own.
    let page = page.or(paging.and_then(|pg| Some((pg.text_args.as_ref()?, pg.form))));
    if a.spans && !core.toolset().arm().offers_match_spans() {
        return Err(spans_not_an_argument());
    }
    let c = compile(a)?;
    // Only the compiled mode says whether the call shows lines: a query's
    // `select:` can set it, and the other modes refuse the argument.
    let defaulted;
    let a = match paging.and_then(|pg| pg.lines_per_file) {
        Some(n) if c.mode == Mode::Matches && a.lines_per_file.is_none() => {
            defaulted = SearchCodeArgs {
                lines_per_file: Some(n),
                ..a.clone()
            };
            &defaulted
        }
        _ => a,
    };
    let order = effective_order(core, a, &c)?;
    if let Some(e) = &a.rank_eval {
        check_rank_eval(core, e, order)?;
    }
    let cursor = paging.and_then(|pg| pg.cursor.as_deref());
    // Every argument check before any lease, as `compare_revisions`.
    if cursor.is_some() {
        if c.mode == Mode::RepoCounts {
            return Err(invalid("cursor does not apply to repo_counts").hint("drop cursor"));
        }
        if core.backend_name().is_some() {
            return Err(ToolError::new(ErrorCode::InvalidArgument)
                .detail("cursor is not available on this server's search backend")
                .hint("drop cursor, or raise k"));
        }
    }
    // Spans are offered for `matches` rows on this engine only: anywhere
    // else they would be silently absent. An engine whose matchers report
    // none refuses them the same way (`Ctx::run_spans`).
    if a.spans {
        if c.mode != Mode::Matches {
            return Err(invalid("spans apply to mode matches only").hint("drop spans"));
        }
        if core.backend_name().is_some() {
            return Err(crate::core::spans_unavailable());
        }
    }
    // Spans for the lines a row shows only (`render`).
    let spans = a.spans.then(|| a.lines_per_file.unwrap_or(usize::MAX));
    let count_scope = paging.is_some_and(|pg| pg.count_scope);
    // Pages are offered for `matches` and `files` on this engine only.
    let count_cap_hint = c.mode == Mode::RepoCounts
        && (paging.is_some() || core.toolset().arm().answers_as_default());
    let paging = paging.filter(|_| c.mode != Mode::RepoCounts && core.backend_name().is_none());
    // The arm's weight table: `r2` on the default arm, `r1` everywhere
    // else (D44 item 2: a frozen arm's answers never change).
    let weights = crate::rank::Weights::for_arm(core.toolset().arm());
    let digest = cursor_digest(a, &c, order, weights);
    let (ctx, resume) = match cursor {
        // Unknown, garbage, foreign, evicted and expired cursors are one
        // `snapshot_expired` (lease.rs); another call's live cursor is
        // `invalid_argument`, reachable by its owner only.
        Some(cur) => {
            let (ctx, r) = core.begin_cursor(p, cur, NAME, &digest, a.snapshot.as_deref())?;
            let r: Resume = serde_json::from_str(&r).map_err(|_| ToolError::internal())?;
            (ctx, Some(r))
        }
        None => (core.begin(p, a.snapshot.as_deref())?, None),
    };
    let repos = a.scope.as_ref().and_then(|s| s.repos.as_deref());
    let scope = ctx.scope_where(repos, c.refs(a), &|r| c.program.repo_may_pass(r))?;
    // Now: the answer's own names join the set later.
    let scope_repos = count_scope.then(|| ctx.scope_repos());
    // The profile is resolved per request, against this request's whole
    // view (ranking design §5.1); R1's score is the same in both. An
    // evaluation variant may force it (`EvalVariant::profile`).
    let rank = match (order, a.rank_eval) {
        (Order::Rank, None) => Some(RankOpts::with_weights(
            weights,
            ctx.rank_profile(core.rank_config().profile),
        )),
        (Order::Rank, Some(e)) => {
            let full_view =
                ctx.rank_profile(crate::rank::ProfileSetting::Auto) == crate::rank::Profile::Open;
            let profile = e
                .profile(core.rank_config().profile, Some(full_view))
                .map_err(forced_open_refused)?;
            Some(RankOpts::with_eval(profile, e))
        }
        _ => None,
    };
    // A ranked cursor resumes only under the profile it was made under
    // (ranking design §5.4): the view, and so the profile, can change
    // inside a lease. Only the cursor's owner reaches this check.
    if let Some(r) = &resume
        && r.profile.as_deref() != rank.map(|x| x.profile.as_str())
    {
        return Err(ToolError::new(ErrorCode::SnapshotExpired)
            .detail("the rank profile changed since this cursor was made")
            .hint("repeat without cursor"));
    }
    // An order that reads `open`-only inputs (R2: duplicates, corpus
    // statistics) is a function of the whole generation, and a lease's pin
    // may move forward to another generation with the same view
    // (lease.rs); resuming by (score, names) there could skip or repeat
    // rows. Such a cursor records the generation that ordered it and
    // resumes on that one only. `strict` and canonical cursors, and `r1`
    // under `open`, read nothing a forward can change and carry on. Under
    // `auto` this refusal reaches only a caller who sees every live ref
    // (nothing is hidden from them). On a deployment opted in to `open` it
    // tells a caller from whom something is hidden, every time they ask
    // (a tokenless call forwards the pin), that the index was republished
    // while nothing they see changed: more than the order change D53
    // item 9 accepts, which shows only when the order moves. Accepted by
    // D66 as part of what the opt-in states (ranking §5.4, threat model
    // R23; pinned by `tests/rank_open.rs`).
    let ordered_on = rank
        .filter(RankOpts::reads_open)
        .map(|_| ctx.internal_generation());
    if let Some(r) = &resume
        && r.generation.is_some()
        && r.generation != ordered_on
    {
        return Err(ToolError::new(ErrorCode::SnapshotExpired)
            .detail("the index changed since this cursor's ranked order was computed")
            .hint("repeat without cursor"));
    }
    // A later page of a budget-stopped answer is refused before any run
    // when it cannot repeat the stop (P5§23.7): another admission class
    // has another byte budget (an argument change, `invalid_argument`),
    // and another view verifies another set of documents.
    if let Some(b) = resume.as_ref().and_then(|r| r.budget.as_ref()) {
        if b.class != c.class.as_str() {
            return Err(class_switch_refused(&b.class, c.class));
        }
        if b.view != ctx.generation() {
            return Err(ToolError::new(ErrorCode::SnapshotExpired)
                .detail(
                    "this budget-stopped answer cannot be repeated exactly: the view changed \
                     since this cursor was made",
                )
                .hint("repeat without cursor, or narrow the scope"));
        }
    }
    let mut opts = RunOpts {
        // A later page runs the search to its own end (see above).
        k: match (c.k, &resume) {
            (Some(k), Some(r)) => {
                Some(k.saturating_add(usize::try_from(r.rows).unwrap_or(usize::MAX)))
            }
            (k, _) => k,
        },
        class: c.class,
        line_text: c.mode == Mode::Matches,
        // A row that takes more than this is not shown whole ([`render`]).
        shown: Some(Shown {
            lines: a.lines_per_file.unwrap_or(usize::MAX),
            bytes: ctx.budgets().response_bytes.max(WHOLE_ROW_BYTES),
            line_bytes: ctx.budgets().line_bytes,
            after: a.context.unwrap_or(0),
        }),
        cancel,
        per_repo_limit: c.per_repo_limit,
        post: None,
        rank,
    };
    // The rows of an outcome at or before the cursor's row in the
    // answer's total order (the earlier pages' rows under this view).
    let at_or_before = |o: &SearchOutcome, r: &Resume| {
        let at = (
            r.score.map(std::cmp::Reverse),
            (r.repo.as_str(), r.ref_name.as_str(), r.path.as_str()),
        );
        o.groups.partition_point(|g| {
            let (repo, rf) = ctx.ref_name(&g.rf);
            (
                rank.map(|_| std::cmp::Reverse(g.score)),
                (repo, rf, g.path.as_str()),
            ) <= at
        })
    };
    let mut o = match c.mode {
        Mode::RepoCounts => ctx.tally(&c.program, &scope, c.class, opts.cancel.clone())?,
        _ => ctx.run_spans(&c.program, &scope, &opts, spans)?,
    };
    if let (Some(r), Some(k)) = (&resume, c.k) {
        // More rows before the cursor than the earlier pages returned (a
        // grant since the cursor was made): a run cut by `k` may hold
        // fewer than `k` rows after the cursor, or none. Run again with
        // `k` raised to the rows before the cursor plus `k` (exact once
        // a row after the cursor is in the run; doubled while every row
        // is before it), so a page is never short or empty while more
        // rows exist. A run cut by a budget ends the loop: the page then
        // pages on only under P5§23.7's rules (a byte-budget stop the caps
        // or `k` cut gets a cursor that binds the stop; a deadline or a
        // listing-budget stop gets none).
        for _ in 0..GRANT_RERUNS {
            let n = at_or_before(&o, r);
            if o.truncation != Some(Truncation::KLimit) || o.groups.len() - n >= k {
                break;
            }
            let ran = opts.k.unwrap_or(usize::MAX);
            opts.k = Some(if n < o.groups.len() {
                n.saturating_add(k)
            } else {
                ran.saturating_mul(2)
            });
            // Never the results of two runs at once.
            drop(o);
            o = ctx.run_spans(&c.program, &scope, &opts, spans)?;
        }
    }
    // A byte-budget stop (never the deadline, whose place is timing),
    // before anything below can turn the outcome into `budget`.
    let stopped = (o.truncation == Some(Truncation::Budget) && !o.timed_out).then(|| BudgetStop {
        view: ctx.generation().to_string(),
        class: c.class.as_str().to_string(),
        docs: o.stats.verified_docs,
        bytes: o.stats.verified_bytes,
    });
    // A later page of a budget-stopped answer must be the tail of the same
    // rows: the run must stop where the first page's did, on the same
    // view (checked above, before the run) and in the same class.
    // Otherwise (here: the time budget stopped this run first) the rows
    // after the cursor are another set, and a page of them could skip or
    // repeat rows: refused, never served.
    // Canonical order alone may stop sooner on `k` when this page asks
    // for fewer rows than the first run found: its verification order is
    // fixed, so a `k_limit` run that verified no more documents, on the
    // same view, holds a prefix of the same rows (the page is then the
    // exact `k_limit` answer of that smaller call). Ranked order (phase A)
    // has no `k` stop.
    let repeats = |b: &BudgetStop| match &stopped {
        Some(s) => s == b,
        None => {
            rank.is_none()
                && o.truncation == Some(Truncation::KLimit)
                && ctx.generation() == b.view
                && o.stats.verified_docs <= b.docs
        }
    };
    if let Some(b) = resume.as_ref().and_then(|r| r.budget.as_ref())
        && !repeats(b)
    {
        // It was not the search that ended sooner: the page can be had
        // later, with the same cursor.
        if o.no_room {
            return Err(crate::admission::no_room());
        }
        // Repeating without the cursor gives the same first page, so the
        // remedy that reaches the rest is a narrower scope.
        return Err(ToolError::new(ErrorCode::SnapshotExpired)
            .detail(
                "this budget-stopped answer cannot be repeated exactly: the time budget stopped \
                 the search sooner than the byte budget did on the page that made this cursor",
            )
            .hint("narrow the scope, or repeat without cursor"));
    }
    if rank.is_some() {
        // Ranked budget entries name the ranked remedy (§4.5, §8.8).
        for e in o.skipped.iter_mut().filter(|e| e.reason == "budget") {
            if e.suggested.hint == crate::core::BUDGET_HINT {
                e.suggested.hint = RANK_BUDGET_HINT.to_string();
            } else if e.suggested.hint.starts_with("the time budget") {
                e.suggested.hint.push_str(", or use order: \"canonical\"");
            }
        }
    }
    // A page after a cursor: the rows at or before the cursor's row are
    // the earlier pages' (counted in `before`, not returned), then at
    // most `k` rows.
    // The run held more rows than it returned: under a budget stop those
    // are rows of the set found, after this page (P5§23.7).
    let before = match &resume {
        Some(r) => {
            let n = at_or_before(&o, r);
            o.groups.drain(..n);
            if let Some(k) = c.k
                && o.groups.len() > k
            {
                // Under a budget stop too: more rows of the set found
                // remain after this page (P5§23.7).
                o.past_k = true;
                // Fewer earlier rows than when the cursor was made (a
                // revocation): the rest is the next page's.
                o.groups.truncate(k);
                o.complete = false;
                if matches!(o.truncation, None | Some(Truncation::RepoCap)) {
                    o.truncation = Some(Truncation::KLimit);
                }
            }
            Some(n as u64)
        }
        None => None,
    };
    let scores: Vec<u64> = o.groups.iter().map(|g| g.score).collect();
    let mut listing_cut = false;
    let hint = if c.program.has_path_predicate() {
        listing_cut = path_only_skips(&ctx, &c.program, &scope, &opts.cancel, true, None, &mut o)?;
        None
    } else if scope.refs().is_empty() {
        None
    } else {
        // R107: files at non-UTF-8 paths are never indexed and cannot be
        // named; a match among them is disclosed whatever the predicate.
        // Its listing cut does not stop a byte-budget answer from paging:
        // no row is left unverified by it, and every page reports it again
        // from the same pinned trees.
        path_only_skips(&ctx, &c.program, &scope, &opts.cancel, false, None, &mut o)?;
        stored_path_only_counts(&ctx, &scope, &mut o)
    };
    // A budget-stopped answer pages through the rows it found when the
    // stop was the byte budget and nothing else cut it to `budget`
    // (P5§23.7): a repeat on the pinned snapshot and view then finds the
    // same rows, whatever its `k`.
    let cut_by_k = o.past_k;
    let budget_cap = paging.is_some_and(|pg| pg.budget_cap);
    let resumable = budget_cap && stopped.is_some() && !listing_cut;
    let shown = rank.map(|r| RankShown {
        info: RankInfo {
            profile: r.profile,
            version: r.weights.version,
            eval: r.eval,
        },
        category: core.toolset().arm().offers_order(),
    });
    // Only an answer that can get a cursor is fitted as a page: off the
    // default arm's agent transports, one cut by any budget renders
    // exactly as an unpaged call.
    // On the default arm's agent transports every budget answer keeps its
    // first row (progress: never zero rows when the caps cut a row that
    // was found), and only one that can get a cursor keeps the reserve.
    let fitted = paging.is_some() && (o.truncation != Some(Truncation::Budget) || resumable);
    let fit = PageFit {
        reserve: if fitted { CURSOR_RESERVE } else { 0 },
        min_one: fitted || budget_cap,
        both_cuts_hint: budget_cap,
        charge_kept: budget_cap,
        count_cap_hint,
    };
    let mut env = render(&ctx, &c, a, o, &opts.cancel, shown, fit);
    env.skipped_hint = hint;
    env.scope_repos = scope_repos;
    // R121: no row on this page nor before it is an absence answer.
    env.absence(env.results.is_empty() && before.unwrap_or(0) == 0);
    let Some(pg) = paging else {
        // No cursor is offered (a live evaluation arm, `repo_counts`).
        if let Some(asked) = page {
            fit_without_cursor(&mut env, asked, c.mode);
        }
        return Ok(env);
    };
    env.before = before;
    // Only a cut by `k` or the caps is paged: rows a budget or deadline
    // left unverified are not in the set a cursor walks (D47's rule). A
    // byte-budget answer the caps cut pages through the rows it found,
    // and only those (P5§23.7); so does a later page of one that `k` cut
    // (rows of the set found remain). A first page cut only by `k` keeps
    // D47's rule: no cursor, raise k (the text cap may still cut it below).
    let pageable = |e: &SearchCodeResponse| {
        e.truncation_reason.as_ref().is_some_and(|t| match t.kind {
            Truncation::KLimit | Truncation::Cap => true,
            Truncation::Budget => {
                resumable && (t.also.contains(&Truncation::Cap) || (before.is_some() && cut_by_k))
            }
            Truncation::RepoCap => false,
        })
    };
    // A page that ends on the caps and has a cursor, whatever its `kind`:
    // the cursor reaches the rows after `k` too, so `k` kept none of them
    // from the caller and is not named.
    if pageable(&env)
        && let Some(t) = env.truncation_reason.as_mut()
        && (t.kind == Truncation::Cap || t.also.contains(&Truncation::Cap))
    {
        t.also.retain(|c| *c != Truncation::KLimit);
    }
    let budget = env
        .truncation_reason
        .as_ref()
        .is_some_and(|t| t.kind == Truncation::Budget);
    if let Some(args) = &pg.text_args {
        if !budget || resumable {
            let paged = pageable(&env);
            fit_text(&mut env, (args, pg.form), paged);
        } else {
            // A budget stop that a repeat might not reach again has no
            // cursor: its page is fitted and names what to narrow.
            fit_without_cursor(&mut env, (args, pg.form), c.mode);
        }
    }
    if pageable(&env)
        && let Some(i) = env.results.len().checked_sub(1)
        && let Some((repo, rf, path)) = env.results.names(i)
    {
        let r = Resume {
            rows: before.unwrap_or(0) + env.results.len() as u64,
            profile: rank.map(|x| x.profile.as_str().to_string()),
            score: rank.map(|_| scores[i]),
            generation: ordered_on,
            // Every page of a chain that began with a byte-budget stop
            // carries that stop, the canonical `k_limit` exception page
            // included, so every later page must still repeat it.
            budget: resume
                .as_ref()
                .and_then(|r| r.budget.clone())
                .or_else(|| if budget { stopped.clone() } else { None }),
            repo: repo.to_string(),
            ref_name: rf.to_string(),
            path: path.to_string(),
        };
        let r = serde_json::to_string(&r).map_err(|_| ToolError::internal())?;
        env.cursor = Some(core.put_cursor(p, &ctx, NAME, digest, r)?);
        if let Some(t) = env.truncation_reason.as_mut() {
            t.hint = Some(cursor_hint(t.kind).to_string());
        }
    }
    Ok(env)
}

/// `env` as a page of its first `n` rows that carries a cursor: the
/// response cap's truncation, as [`render`] marks it.
fn as_page(env: &SearchCodeResponse, n: usize) -> SearchCodeResponse {
    let mut e = env.clone();
    if n < e.results.len() {
        e.results.truncate(n);
        e.complete = false;
        e.exact_topk = false;
        // The cap ends the page, and its cursor reaches the rows after `k`:
        // `k` is not named. A budget stays the first cut (only a resumable
        // one reaches here).
        let cuts: Vec<Truncation> = e
            .truncation_reason
            .iter()
            .flat_map(|t| std::iter::once(t.kind).chain(t.also.iter().copied()))
            .collect();
        let has = |c| cuts.contains(&c);
        let kind = if has(Truncation::Budget) {
            Truncation::Budget
        } else {
            Truncation::Cap
        };
        e.truncation_reason = Some(
            TruncationReason::new(kind, cursor_hint(kind))
                .and(Truncation::Cap, true)
                .and(Truncation::RepoCap, has(Truncation::RepoCap)),
        );
    } else if let Some(t) = e.truncation_reason.as_mut() {
        t.hint = Some(cursor_hint(t.kind).to_string());
    }
    e.cursor = Some(cursor_placeholder());
    e
}

/// The truncation hint of an answer without a cursor that one page does
/// not hold ([`crate::page`]).
pub const PAGE_HINT: &str = "response size cap: lower k or lines_per_file, or use mode=files, \
     or narrow the scope";

/// [`PAGE_HINT`] of a `repo_counts` answer.
pub const PAGE_COUNTS_HINT: &str = "response size cap: narrow the repository or ref scope";

/// Drop trailing rows of an answer that gets no cursor until it fits one
/// page for what the call `asked` ([`crate::page`]), keeping at least one
/// row. The cut is `cap` and its hint names what to narrow; a budget stop
/// stays the first cut, as [`render`] has it. An answer that fits is left
/// alone.
fn fit_without_cursor(env: &mut SearchCodeResponse, asked: crate::page::Asked<'_>, mode: Mode) {
    let len = env.results.len();
    let cut = |n: usize| {
        let mut e = env.clone();
        if n < len {
            e.results.truncate(n);
            e.complete = false;
            e.exact_topk = false;
            let was = e.truncation_reason.take();
            let has = |c| {
                was.as_ref()
                    .is_some_and(|t| t.kind == c || t.also.contains(&c))
            };
            let (kind, hint) = if has(Truncation::Budget) {
                (Truncation::Budget, BUDGET_CAP_HINT)
            } else if mode == Mode::RepoCounts {
                (Truncation::Cap, PAGE_COUNTS_HINT)
            } else {
                (Truncation::Cap, PAGE_HINT)
            };
            e.truncation_reason = Some(
                TruncationReason::new(kind, hint)
                    .and(Truncation::KLimit, has(Truncation::KLimit))
                    .and(Truncation::Cap, true)
                    .and(Truncation::RepoCap, has(Truncation::RepoCap)),
            );
        }
        e
    };
    let (n, _) = crate::tools::rows_that_fit(len, |n| crate::page::fits(NAME, asked, &cut(n)));
    if n < len {
        *env = cut(n);
    }
}

/// Drop trailing rows until the page for what the call `asked` (with its
/// cursor) fits one page whole ([`crate::page`]), keeping
/// at least one row (progress), as the navigation tools do. A page that
/// fits is left alone; `paged`: it carries a cursor already. Naming a
/// further cut never costs a row: `also` gives way first, except `cap`,
/// which a budget page's cursor rests on.
fn fit_text(env: &mut SearchCodeResponse, asked: crate::page::Asked<'_>, paged: bool) {
    let fitted = |mut e: SearchCodeResponse| -> Option<SearchCodeResponse> {
        while !crate::page::fits(NAME, asked, &e) {
            let also = &mut e.truncation_reason.as_mut()?.also;
            also.remove(also.iter().rposition(|c| *c != Truncation::Cap)?);
        }
        Some(e)
    };
    let len = env.results.len();
    let whole = if paged {
        as_page(env, len)
    } else {
        env.clone()
    };
    if len <= 1 {
        return;
    }
    if let Some(e) = fitted(whole) {
        if let (Some(t), Some(f)) = (env.truncation_reason.as_mut(), e.truncation_reason) {
            t.also = f.also;
        }
        return;
    }
    // The text grows with the rows: the most rows that fit, at least one.
    let (mut lo, mut hi) = (1usize, len - 1);
    while lo < hi {
        let mid = lo + (hi - lo).div_ceil(2);
        if fitted(as_page(env, mid)).is_some() {
            lo = mid;
        } else {
            hi = mid - 1;
        }
    }
    let page = as_page(env, lo);
    let mut e = fitted(page.clone()).unwrap_or(page);
    e.cursor = None;
    *env = e;
}

/// What a ranked answer shows besides its order (ranking design §4.6).
#[derive(Debug, Clone, Copy)]
pub struct RankShown {
    /// The envelope's `rank`.
    pub info: RankInfo,
    /// Label rows with their `category` (the default arm only, D53 item
    /// 9: never on a frozen arm).
    pub category: bool,
}

/// `skipped_hint` of a `search_code` call without a path predicate on a
/// generation that does not record per-ref skip counts.
pub const SKIPPED_HINT: &str = "path-only files (binary, too large, symlinks, …) are not listed \
     here; glob(...) lists them with their reason";

/// At most this many blobs at non-UTF-8 paths are read per answer to
/// tell whether they match (R107); past it each counts as a match.
const NON_UTF8_READS: usize = 256;

/// R107: the `non_utf8_path` entry of `n` files at non-UTF-8 paths of one
/// `(repo, ref)` whose content the query matches (or may match). A
/// shortfall: their content is never indexed and they cannot be named.
pub(crate) fn non_utf8_skip(at: SkipScope, n: u64) -> Skipped {
    Skipped {
        count: Some(n),
        ..Skipped::new(
            "non_utf8_path",
            at,
            "scope",
            "files whose paths are not valid UTF-8 match this query; their content is not \
             indexed and they cannot be named here; find them in a clone"
                .to_string(),
        )
    }
}

/// Path-only `skipped[]` entries of a `search_code` call **without** a path
/// predicate (R114 stage B, `docs/design/skip-durable.md` §4.1): per
/// visible ref of the scope, in canonical `(repo, ref)` order, one entry
/// per reason the generation recorded, with the stored count. The same
/// shape as [`path_only_skips`] gives with a path predicate, read from the
/// generation instead of a listing: no git call, so the request sequence
/// does not change. Path-only reasons leave `complete` alone (D2, D16).
///
/// `non_utf8_path` is not emitted here: whether such a file matches is
/// R107's match-time read ([`path_only_skips`]), which this count gates.
///
/// Returns the hint: [`SKIPPED_HINT`] when the generation has no counts
/// (all or nothing per generation) or a scope ref has a non-zero count
/// under a reason neither path-only nor `non_utf8_path`, else `None`.
pub(crate) fn stored_path_only_counts(
    ctx: &Ctx,
    scope: &crate::core::Scope,
    o: &mut SearchOutcome,
) -> Option<String> {
    let mut refs: Vec<(&str, &str, &RefHandle)> = scope
        .refs()
        .iter()
        .map(|h| {
            let (repo, rf) = ctx.ref_name(h);
            (repo, rf, h)
        })
        .collect();
    refs.sort_by(|a, b| (a.0.as_bytes(), a.1.as_bytes()).cmp(&(b.0.as_bytes(), b.1.as_bytes())));
    let mut known = true;
    for (repo, rf, h) in refs {
        let Some(counts) = ctx.ref_skip_counts(h) else {
            known = false;
            continue;
        };
        let at = SkipScope {
            repo: Some(repo.to_string()),
            ref_name: Some(rf.to_string()),
        };
        for (reason, &n) in counts {
            if n == 0 {
                continue;
            }
            let Some(reason) = crate::meta::PATH_ONLY_REASONS
                .iter()
                .copied()
                .find(|r| *r == reason.as_str())
            else {
                // `non_utf8_path` is R107's: the gated listing in
                // [`path_only_skips`] discloses a match (a shortfall). Any
                // other reason this binary does not know is disclosed by
                // no entry, so the counts are not known to be complete:
                // the hint stays (fail closed; R114 review HIGH 1 (a)).
                if reason != "non_utf8_path" {
                    known = false;
                }
                continue;
            };
            o.skipped.push(Skipped {
                walked_until: None,
                reason,
                scope: at.clone(),
                count: Some(n),
                suggested: Suggested {
                    param: "scope",
                    hint: format!("not content-searchable ({reason}); glob(...) lists these paths"),
                },
            });
        }
    }
    (!known).then(|| SKIPPED_HINT.to_string())
}

/// The `skipped[]` entries a search reports from its refs' tree
/// listings, on the scope's visible refs in canonical `(repo, ref)` order:
///
/// - **R107, always:** `non_utf8_path` shortfalls. Files at non-UTF-8
///   paths are never indexed and cannot be named; those whose content the
///   query matches are counted per `(repo, ref)` and make the answer
///   incomplete. Refs of repos the repo filter rules out are not listed.
///   With `post` (where_else's snippet and near checks, nav's word
///   boundary) a file counts only when the check also holds.
/// - **With `path_only`** (a path predicate; design §17.2, LOW 1): every
///   non-searchable file that passes the path and repo filters, counted
///   per `(reason, repo, ref)`. These were never searchable content (D2,
///   D16), so they leave `complete` alone.
///
/// Listings are charged in tree entries, once per distinct `(repo, tree)`
/// (they are cached by tree); past [`Budgets::listing_entries`] or the
/// deadline each remaining ref gets a `budget` entry and the answer is a
/// `budget` incomplete. A listing or blob read that fails is a
/// `tree_unavailable` shortfall for that ref, the rows kept. Returns
/// whether the budget or deadline cut it.
///
/// [`Budgets::listing_entries`]: crate::admission::Budgets::listing_entries
pub(crate) fn path_only_skips(
    ctx: &Ctx,
    program: &Program,
    scope: &crate::core::Scope,
    cancel: &CancelToken,
    path_only: bool,
    post: Option<&dyn crate::core::PostVerify>,
    o: &mut SearchOutcome,
) -> Result<bool, ToolError> {
    // R107: the verifiers for files at non-UTF-8 paths, made once.
    let mut verifiers = None;
    let mut reads = NON_UTF8_READS;
    let mut refs: Vec<(&str, &str, &RefHandle)> = scope
        .refs()
        .iter()
        .map(|h| {
            let (repo, rf) = ctx.ref_name(h);
            (repo, rf, h)
        })
        .collect();
    refs.sort_by(|a, b| (a.0.as_bytes(), a.1.as_bytes()).cmp(&(b.0.as_bytes(), b.1.as_bytes())));
    let budget = ctx.budgets().listing_entries;
    let mut charged = 0u64;
    // Per distinct `(repo, tree)`: charged once, and its non-UTF-8 count
    // (the same blobs and query) found once.
    let mut trees: HashMap<(u32, String), Option<u64>> = HashMap::new();
    // Why the remaining refs were not checked: the listing budget, or
    // the deadline (a budget stop like any other: only a cancel is an
    // error).
    let mut cut: Option<&'static str> = None;
    for (repo, rf, h) in refs {
        // Without a path predicate only the R107 check runs, and a repo
        // the query's repo filter rules out has nothing to check: no
        // listing.
        if !path_only && !program.repo_may_pass(repo) {
            continue;
        }
        // R114 stage B gate: without a path predicate only the non-UTF-8
        // check runs, and a ref whose generation recorded no file at a
        // non-UTF-8 path has nothing for it to find: no listing, no charge.
        // Unknown counts (`None`, an older generation) list as before.
        if !path_only
            && ctx
                .ref_skip_counts(h)
                .is_some_and(|c| c.get("non_utf8_path").copied().unwrap_or(0) == 0)
        {
            continue;
        }
        let at = SkipScope {
            repo: Some(repo.to_string()),
            ref_name: Some(rf.to_string()),
        };
        if cut.is_none() {
            match cancel.check() {
                Some(crate::admission::Stop::Cancelled) => {
                    return Err(ToolError::new(ErrorCode::Cancelled));
                }
                Some(crate::admission::Stop::Deadline) => cut = Some("time budget"),
                None => {}
            }
        }
        if let Some(why) = cut {
            o.skipped.push(unchecked_skip(at, path_only, why));
            continue;
        }
        let key = ctx.tree_key(h)?;
        let tree = match ctx.listing(h) {
            Ok(Some(t)) => t,
            Ok(None) => {
                o.complete = false;
                o.skipped
                    .push(unchecked_skip(at, path_only, "too many files to list"));
                continue;
            }
            Err(e) if e.code == ErrorCode::Internal => {
                o.complete = false;
                o.skipped.push(tree_unavailable_skip(at, path_only));
                continue;
            }
            Err(e) => return Err(e),
        };
        if !trees.contains_key(&key) {
            charged = charged.saturating_add(tree.items.len() as u64);
            if charged > budget {
                cut = Some("listing budget");
                o.skipped
                    .push(unchecked_skip(at, path_only, "listing budget"));
                continue;
            }
            trees.insert(key.clone(), None);
        }
        let mut per: BTreeMap<&'static str, u64> = BTreeMap::new();
        for i in tree.items.iter().filter(|_| path_only) {
            if i.kind == ItemKind::Dir {
                continue;
            }
            if let Some(r) = i.verdict.reason()
                && program.occ_passes(repo, &i.path)
            {
                *per.entry(r).or_default() += 1;
            }
        }
        if program.repo_may_pass(repo) && !tree.non_utf8_blobs.is_empty() {
            let n = match trees.get(&key).copied().flatten() {
                Some(n) => Some(n),
                None => {
                    let verifiers = match &verifiers {
                        Some(v) => v,
                        None => verifiers.insert(ctx.verifiers(program)?),
                    };
                    match ctx
                        .non_utf8_matches(h, &tree, program, verifiers, post, &mut reads, cancel)
                    {
                        Ok(n) => n,
                        Err(e) if e.code == ErrorCode::Internal => {
                            o.complete = false;
                            o.skipped.push(tree_unavailable_skip(at, path_only));
                            continue;
                        }
                        Err(e) => return Err(e),
                    }
                }
            };
            match n {
                Some(0) => {}
                Some(n) => {
                    o.complete = false;
                    o.skipped.push(non_utf8_skip(at.clone(), n));
                }
                None => {
                    cut = Some("time budget");
                    o.skipped.push(unchecked_skip(at, path_only, "time budget"));
                    continue;
                }
            }
            trees.insert(key, n);
        }
        for (reason, n) in per {
            o.skipped.push(Skipped {
                walked_until: None,
                reason,
                scope: at.clone(),
                count: Some(n),
                suggested: Suggested {
                    param: "scope",
                    hint: format!("not content-searchable ({reason}); glob(...) lists these paths"),
                },
            });
        }
    }
    if cut.is_some() {
        o.complete = false;
        if matches!(
            o.truncation,
            None | Some(Truncation::KLimit | Truncation::RepoCap)
        ) {
            o.truncation = Some(Truncation::Budget);
        }
    }
    Ok(cut.is_some())
}

/// What [`path_only_skips`] checks on a ref, for its entries' hints.
fn checked_files(path_only: bool) -> &'static str {
    if path_only {
        "path-only files and files at non-UTF-8 paths of this ref"
    } else {
        "files at non-UTF-8 paths of this ref"
    }
}

/// The `budget` entry of a ref [`path_only_skips`] did not check.
fn unchecked_skip(at: SkipScope, path_only: bool, why: &str) -> Skipped {
    Skipped::new(
        "budget",
        at,
        "scope",
        format!(
            "{} were not checked ({why}); narrow the scope",
            checked_files(path_only)
        ),
    )
}

/// The `tree_unavailable` shortfall of a ref whose tree listing or blob
/// read failed (a pruned commit, an unreadable mirror; the cause is in
/// the operator log).
fn tree_unavailable_skip(at: SkipScope, path_only: bool) -> Skipped {
    Skipped::new(
        "tree_unavailable",
        at,
        "scope",
        format!(
            "{} could not be read from the mirror; retry later",
            checked_files(path_only)
        ),
    )
}

/// Blobs read for context, by object id, up to [`CONTEXT_MEMO_BYTES`].
#[derive(Default)]
struct ContextMemo {
    blobs: HashMap<String, Arc<Vec<u8>>>,
    bytes: usize,
}

/// The context of one row ([`context_of`]).
#[derive(Default)]
struct ContextLines {
    /// `[line, text]`.
    lines: Vec<(u64, String)>,
    /// How many texts were cut.
    cut: u64,
    /// A text is not the file's own bytes.
    lossy: bool,
}

/// The context lines of a group (§16.2): every line within `n` of a
/// `shown` matching line that is not a matching line of the group, from
/// the group's own blob, cut at `line_bytes`.
/// `None` when the content cannot be read.
fn context_of(
    ctx: &Ctx,
    g: &Group,
    shown: &[u64],
    n: usize,
    line_bytes: usize,
    memo: &mut ContextMemo,
) -> Option<ContextLines> {
    if shown.is_empty() {
        return Some(ContextLines::default());
    }
    // The document whose lines matched; an alt backend's may not be in the
    // index, and is read from the mirror.
    let held;
    let indexed = ctx.file_doc(&g.rf, &g.path).ok().flatten();
    let content: &[u8] = match indexed.map(|d| ctx.doc_content(d)) {
        Some(c) => c.ok()?,
        None => {
            let item = &ctx.item(&g.rf, &g.path).ok()??;
            held = match memo.blobs.get(&item.oid) {
                Some(c) => c.clone(),
                None => {
                    let c = Arc::new(ctx.file_content(&g.rf, item).ok()?);
                    if memo.bytes + c.len() <= CONTEXT_MEMO_BYTES {
                        memo.bytes += c.len();
                        memo.blobs.insert(item.oid.clone(), c.clone());
                    }
                    c
                }
            };
            &held
        }
    };
    let all: Vec<&[u8]> = lanternfish_core::split_lines(content)
        .map(|(_, l)| l)
        .collect();
    let total = all.len() as u64;
    let matched: std::collections::BTreeSet<u64> = g.lines.iter().map(|(l, _)| l).collect();
    let mut want: std::collections::BTreeSet<u64> = std::collections::BTreeSet::new();
    let n = n as u64;
    for l in shown {
        for x in l.saturating_sub(n).max(1)..=(l + n).min(total) {
            if !matched.contains(&x) {
                want.insert(x);
            }
        }
    }
    let mut cut_n = 0;
    let mut lossy = false;
    let lines = want
        .into_iter()
        .map(|x| {
            let raw = all[(x - 1) as usize];
            let (t, was) = cut(&String::from_utf8_lossy(raw), line_bytes);
            cut_n += u64::from(was);
            lossy |= lanternfish_core::is_lossy(raw, &t);
            (x, t)
        })
        .collect();
    Some(ContextLines {
        lines,
        cut: cut_n,
        lossy,
    })
}

pub(crate) fn cut(s: &str, max: usize) -> (String, bool) {
    if s.len() <= max {
        return (s.to_string(), false);
    }
    let mut end = max;
    while !s.is_char_boundary(end) {
        end -= 1;
    }
    (s[..end].to_string(), true)
}

/// A path as an answer shows it: cut at the longest path a call can name.
/// Git bounds neither a name nor a path, and no tool could be given a
/// longer one, so the rest is of no use to a caller; the row says that it
/// is cut, and [`LONG_PATHS_HINT`] what to do.
pub(crate) fn cut_path(path: &str) -> (String, bool) {
    cut(path, lanternfish_core::glob::MAX_PATH_LEN)
}

/// A citation (`repo@ref:path#Lline`) as an answer shows it. One with a
/// path no call can name cannot be used: it ends in `…` where it is cut.
pub(crate) fn cut_cite(cite: String) -> String {
    let max = lanternfish_core::glob::MAX_PATH_LEN + 1024;
    if cite.len() <= max {
        return cite;
    }
    cut(&cite, max).0 + "…"
}

/// The hint of listed paths that [`cut_path`] cut.
const LONG_PATHS_HINT: &str = "listed paths longer than any path a call can name are cut: \
     path_cut marks them; git ls-tree -r --name-only in a clone shows them whole";

/// The `budget` entry of `n` listed paths that [`cut_path`] cut.
pub(crate) fn long_paths_skip(at: SkipScope, n: u64) -> Skipped {
    let mut e = Skipped::new("budget", at, "", LONG_PATHS_HINT.into());
    e.count = Some(n);
    e
}

/// A line's spans ([`Group::spans`]) on its shown text of `len` bytes (the
/// text after [`cut`]): those that start inside it, ending at its end at
/// the latest.
pub(crate) fn clip_spans(spans: &[(usize, usize)], len: usize) -> Vec<(usize, usize)> {
    spans
        .iter()
        .filter(|(s, _)| *s < len)
        .map(|&(s, e)| (s, e.min(len)))
        .collect()
}

/// How [`render`] fits a page that may carry a cursor.
#[derive(Debug, Clone, Copy, Default)]
pub struct PageFit {
    /// Bytes of the response budget kept free for the cursor.
    pub reserve: usize,
    /// Keep the first row even over the budget, so paging always makes
    /// progress (the cut is still `cap`).
    pub min_one: bool,
    /// The hint of a `budget` answer the caps cut names both (the default
    /// arm's agent transports, P5§23.7).
    pub both_cuts_hint: bool,
    /// Charge only the rows kept against the response budget, so a row the
    /// cap drops leaves its bytes to the kept rows' context (the default
    /// arm's agent transports, P5§23.7). Off, the dropped row's bytes stay
    /// charged, as every frozen arm and the web UI have always rendered.
    pub charge_kept: bool,
    /// Count-specific advice on the default arm and the web UI. Frozen
    /// agent calls retain their original truncation hints.
    pub count_cap_hint: bool,
}

/// Render an outcome as the response envelope; `rank` for a ranked one,
/// `fit` for a page that may carry a cursor (the default: none).
pub fn render(
    ctx: &Ctx,
    c: &Compiled,
    a: &SearchCodeArgs,
    o: SearchOutcome,
    cancel: &CancelToken,
    rank: Option<RankShown>,
    fit: PageFit,
) -> SearchCodeResponse {
    let category = |path: &str| {
        rank.filter(|r| r.category)
            .map(|_| crate::rank::category(path).as_str())
    };
    let b = ctx.budgets();
    let mut truncation = o.truncation;
    let mut complete = o.complete;
    let mut cap_hit = false;
    let query_note = crate::meta::query_note(&a.query);
    let note = crate::meta::note_bytes(query_note);
    let mut used = note;
    // What rows that are listed leave out, by the row's ref.
    let mut paths_cut: BTreeMap<SkipScope, u64> = BTreeMap::new();
    let mut lines_left: Option<(SkipScope, u64)> = None;
    let at = |g: &Group| {
        let (repo, rf) = ctx.ref_name(&g.rf);
        SkipScope {
            repo: Some(repo.to_string()),
            ref_name: Some(rf.to_string()),
        }
    };
    let mut fits = |bytes: usize, first: bool| {
        let next = used + bytes + 1;
        let kept = next + fit.reserve <= b.response_bytes || (first && fit.min_one);
        if kept || !fit.charge_kept {
            used = next;
        }
        kept
    };
    let results = match c.mode {
        Mode::Matches => {
            let mut rows = Vec::new();
            for g in &o.groups {
                let (repo, rf) = ctx.ref_name(&g.rf);
                // A file with more lines than fit in the answer has the first
                // ones only: its row is cut or left out below.
                let asked = a.lines_per_file.map_or(u64::MAX, |n| n as u64);
                let asked = asked.min(g.match_count);
                let shown = g.lines.len().min(asked as usize);
                let mut cut_lines = 0;
                let mut text_lossy = false;
                let lines: Vec<(u64, String)> = g
                    .lines
                    .iter()
                    .take(shown)
                    .map(|(n, t)| {
                        let (t, was) = cut(t, b.line_bytes);
                        cut_lines += u64::from(was);
                        text_lossy |= g.is_lossy(n, &t);
                        (n, t)
                    })
                    .collect();
                // The shown lines' spans, clipped at each line's cut.
                let spans = g.spans.as_ref().map(|all| {
                    lines
                        .iter()
                        .zip(all.iter())
                        .map(|((_, t), sp)| clip_spans(&sp, t.len()))
                        .collect()
                });
                let (path, path_cut) = cut_path(&g.path);
                let mut row = MatchRow {
                    repo: repo.to_string(),
                    ref_name: rf.to_string(),
                    path,
                    path_cut,
                    whole_path: path_cut.then(|| g.path.as_str().into()),
                    indexed_commit: ctx.indexed_commit(&g.rf).to_string(),
                    match_count: g.match_count,
                    lines_omitted: g.match_count - asked,
                    lines,
                    cut_lines,
                    context: Vec::new(),
                    context_cut_lines: 0,
                    context_cut: None,
                    category: category(&g.path),
                    spans,
                    text_lossy,
                };
                let mut bytes = serde_json::to_vec(&row).map_or(0, |v| v.len());
                // A row kept for progress alone is whole when it is of an
                // ordinary size, whatever the limit; a larger one stops
                // its lines where the answer is full.
                let room = b
                    .response_bytes
                    .saturating_sub(fit.reserve + note + 1)
                    .max(WHOLE_ROW_BYTES);
                if rows.is_empty() && fit.min_one && bytes > room {
                    if row.fit_lines(room) {
                        // Those that were not held count too.
                        let left = asked - row.lines.len() as u64;
                        row.lines_omitted = g.match_count - row.lines.len() as u64;
                        row.cut_lines = row
                            .lines
                            .iter()
                            .zip(g.lines.iter())
                            .filter(|((_, shown), (_, all))| shown.len() < all.len())
                            .count() as u64;
                        // About the lines that are left.
                        row.text_lossy = row.lines.iter().any(|(n, t)| g.is_lossy(*n, t));
                        lines_left = Some((at(g), left));
                    }
                    bytes = serde_json::to_vec(&row).map_or(0, |v| v.len());
                }
                if !fits(bytes, rows.is_empty()) {
                    cap_hit = true;
                    break;
                }
                if path_cut {
                    *paths_cut.entry(at(g)).or_default() += 1;
                }
                rows.push(row);
            }
            // Context last, so it never displaces a row or a matched line
            // (§16.2): whole rows' context in row order while it fits; the
            // first row that gets none carries `context_cut` with the
            // reason, and no row after it has context. Every byte is
            // charged, the flag's included: context is attached only while
            // the longest flag would still fit after it. The re-read is not
            // charged to the verification budget: it reads files whose
            // matches were just verified, at most once per blob (memo), it
            // stops at the response budget, and it checks the call's
            // deadline and cancel between rows.
            if let Some(n) = a.context.filter(|n| *n > 0) {
                // Re-reading verified (visible) files is post-ACL work: the
                // call's time budget runs again for it (admission.rs).
                let _clock = ClockRun::start(cancel, b.wall(c.class));
                let flag = r#","context_cut":"response_size""#.len();
                let last = rows.len().saturating_sub(1);
                let mut memo = ContextMemo::default();
                for (i, (row, g)) in rows.iter_mut().zip(&o.groups).enumerate() {
                    if cancel.check().is_some() {
                        row.context_cut = Some(ContextCut::Deadline);
                        break;
                    }
                    let shown: Vec<u64> = row.lines.iter().map(|(l, _)| *l).collect();
                    let Some(found) = context_of(ctx, g, &shown, n, b.line_bytes, &mut memo) else {
                        row.context_cut = Some(ContextCut::Unreadable);
                        break;
                    };
                    let before = serde_json::to_vec(&*row).map_or(0, |v| v.len());
                    let mut with = row.clone();
                    with.context = found.lines;
                    with.context_cut_lines = found.cut;
                    with.text_lossy |= found.lossy;
                    let after = serde_json::to_vec(&with).map_or(0, |v| v.len());
                    let reserve = if i == last { 0 } else { flag };
                    if used + (after - before) + reserve + fit.reserve > b.response_bytes {
                        // Its flag bytes were reserved above.
                        row.context_cut = Some(ContextCut::ResponseSize);
                        break;
                    }
                    used += after - before;
                    *row = with;
                }
            }
            Results::Matches(rows)
        }
        Mode::Files => {
            let mut rows = Vec::new();
            for g in &o.groups {
                let (repo, rf) = ctx.ref_name(&g.rf);
                let (path, path_cut) = cut_path(&g.path);
                let row = FileRow {
                    repo: repo.to_string(),
                    ref_name: rf.to_string(),
                    path,
                    path_cut,
                    whole_path: path_cut.then(|| g.path.as_str().into()),
                    indexed_commit: ctx.indexed_commit(&g.rf).to_string(),
                    match_count: g.match_count,
                    category: category(&g.path),
                };
                if !fits(
                    serde_json::to_vec(&row).map_or(0, |v| v.len()),
                    rows.is_empty(),
                ) {
                    cap_hit = true;
                    break;
                }
                if path_cut {
                    *paths_cut.entry(at(g)).or_default() += 1;
                }
                rows.push(row);
            }
            Results::Files(rows)
        }
        Mode::RepoCounts => {
            let mut per: BTreeMap<(String, String), CountRow> = BTreeMap::new();
            let new_row = |h: &RefHandle| {
                let (repo, rf) = ctx.ref_name(h);
                CountRow {
                    repo: repo.to_string(),
                    ref_name: rf.to_string(),
                    indexed_commit: ctx.indexed_commit(h).to_string(),
                    match_count: 0,
                    file_count: 0,
                    exact: true,
                }
            };
            let key = |h: &RefHandle| {
                let (repo, rf) = ctx.ref_name(h);
                (repo.to_string(), rf.to_string())
            };
            for t in &o.tally {
                let r = per.entry(key(&t.rf)).or_insert_with(|| new_row(&t.rf));
                r.match_count += t.lines;
                r.file_count += t.files;
            }
            for h in &o.inexact {
                per.entry(key(h)).or_insert_with(|| new_row(h)).exact = false;
            }
            let mut rows = Vec::new();
            for row in per.into_values() {
                if !fits(serde_json::to_vec(&row).map_or(0, |v| v.len()), false) {
                    cap_hit = true;
                    break;
                }
                rows.push(row);
            }
            Results::RepoCounts(rows)
        }
    };
    if cap_hit {
        complete = false;
        if matches!(
            truncation,
            None | Some(Truncation::KLimit | Truncation::RepoCap)
        ) {
            truncation = Some(Truncation::Cap);
        }
    }
    // Both cuts, said: the budget (the rows are not every match) and the
    // cap (not every row found is here).
    let budget_cap = cap_hit && fit.both_cuts_hint && truncation == Some(Truncation::Budget);
    let hint = match truncation {
        Some(Truncation::Budget) if cap_hit && fit.count_cap_hint => Some(
            "verification budget reached (see skipped[]); response size cap: narrow the repository or ref scope".into(),
        ),
        Some(Truncation::Cap) if fit.count_cap_hint => Some(
            "response size cap: narrow the repository or ref scope".into(),
        ),
        _ if budget_cap => Some(BUDGET_CAP_HINT.into()),
        Some(Truncation::KLimit) => Some("more files matched: raise k, or narrow the scope".into()),
        Some(Truncation::Budget) if rank.is_some() => Some(format!(
            "see skipped[] for what was not verified; {RANK_BUDGET_HINT}"
        )),
        Some(Truncation::Budget) => Some("see skipped[] for what was not verified".into()),
        Some(Truncation::Cap) => {
            Some("response size cap: lower k or lines_per_file, or use mode=files".into())
        }
        Some(Truncation::RepoCap) => Some(
            "per_repo_limit reached in the repos skipped[] lists; search one alone for the rest"
                .into(),
        ),
        None => None,
    };
    let mut skipped = o.skipped;
    // Said apart from the page's own stop, which only says that there are
    // more rows: a cut row is not whole on any page.
    complete &= paths_cut.is_empty() && lines_left.is_none();
    if let Some((at, n)) = lines_left {
        let mut e = Skipped::new(
            "budget",
            at,
            "lines_per_file",
            "matching lines of the first file were left out: they are more than one answer \
             holds (lines_omitted counts them); read_file shows the file in windows"
                .into(),
        );
        e.count = Some(n);
        skipped.push(e);
    }
    skipped.extend(paths_cut.into_iter().map(|(at, n)| long_paths_skip(at, n)));
    let skipped = crate::meta::with_view_disclosures(skipped, ctx);
    Envelope {
        // A `perm_stale` disclosure is a shortfall (see `Envelope::of`).
        complete: complete && !crate::meta::has_view_shortfall(&skipped),
        exact_topk: !cap_hit
            && !o.repo_capped
            && matches!(truncation, None | Some(Truncation::KLimit)),
        truncation_reason: ctx.reason_as_served(truncation.map(|kind| {
            TruncationReason {
                also: Vec::new(),
                kind,
                hint,
            }
            .and(Truncation::KLimit, o.past_k)
            .and(Truncation::Cap, cap_hit)
            .and(Truncation::RepoCap, o.repo_capped)
        })),
        order: if rank.is_some() {
            ORDER_RANK
        } else {
            ORDER_CANONICAL
        },
        rank: rank.map(|r| r.info),
        budget_profile: ctx.budget_profile(),
        generation: ctx.generation().to_string(),
        snapshot: ctx.snapshot_token().to_string(),
        index_lag_s: ctx.index_lag_s(),
        perm_as_of: rfc3339(ctx.perm_as_of()),
        perm_staleness_s: ctx.view().perm_staleness_s(),
        perm_source: ctx.view().perm_source(),
        skipped: finish_skipped(skipped),
        skipped_hint: None,
        query_note,
        scope_repos: None,
        before: None,
        cursor: None,
        results,
    }
}

#[cfg(test)]
mod fit_tests {
    use super::*;

    fn page(kind: Truncation, also: &[Truncation], pad: usize) -> SearchCodeResponse {
        let row = |path: String| FileRow {
            repo: "h/r".into(),
            ref_name: "refs/heads/main".into(),
            path,
            path_cut: false,
            whole_path: None,
            indexed_commit: "c".into(),
            match_count: 1,
            category: None,
        };
        let mut rows: Vec<FileRow> = (0..700)
            .map(|i| row(format!("{i:03}{}", "p".repeat(60))))
            .collect();
        rows[0].path.push_str(&"p".repeat(pad));
        Envelope {
            complete: false,
            truncation_reason: Some(TruncationReason {
                kind,
                hint: Some("h".into()),
                also: also.to_vec(),
            }),
            exact_topk: false,
            order: ORDER_CANONICAL,
            rank: None,
            budget_profile: None,
            generation: "g".into(),
            snapshot: "s".into(),
            index_lag_s: None,
            perm_as_of: "t".into(),
            perm_staleness_s: 0,
            perm_source: crate::visibility::PermSource::Static,
            skipped: Vec::new(),
            skipped_hint: None,
            query_note: None,
            scope_repos: None,
            before: None,
            cursor: None,
            results: Results::Files(rows),
        }
    }

    /// A page that the text cap cuts names the caps, `per_repo_limit` and a
    /// budget, and never `k`: its cursor reaches the rows after `k`. A page
    /// that keeps every row keeps its names.
    #[test]
    fn a_page_the_text_cuts_names_every_cut_but_k() {
        use Truncation::{Budget, Cap, KLimit, RepoCap};
        type Names<'a> = (Truncation, &'a [Truncation]);
        let base: &[(Names, Names)] = &[
            ((KLimit, &[]), (Cap, &[])),
            ((KLimit, &[RepoCap]), (Cap, &[RepoCap])),
            ((RepoCap, &[]), (Cap, &[RepoCap])),
            ((Cap, &[RepoCap]), (Cap, &[RepoCap])),
            ((Budget, &[]), (Budget, &[Cap])),
            ((Budget, &[KLimit]), (Budget, &[Cap])),
            ((Budget, &[KLimit, RepoCap]), (Budget, &[Cap, RepoCap])),
            ((Budget, &[Cap, RepoCap]), (Budget, &[Cap, RepoCap])),
        ];
        for &((kind, also), want) in base {
            let env = page(kind, also, 0);
            let cut = as_page(&env, 3);
            assert_eq!(cut.results.len(), 3);
            assert!(!cut.complete && cut.cursor.is_some());
            let t = cut.truncation_reason.unwrap();
            assert_eq!((t.kind, &t.also[..]), want, "{kind:?} {also:?}");
            let t = as_page(&env, 700).truncation_reason.unwrap();
            assert_eq!((t.kind, &t.also[..]), (kind, also), "every row is kept");
        }
    }

    /// A page that fits the text with every row, but not with every name:
    /// it keeps its rows and names what fits. `cap` is never left out: when
    /// it does not fit, a row goes.
    #[test]
    fn a_page_that_fits_but_for_the_names_keeps_its_rows() {
        use Truncation::{Budget, Cap, KLimit, RepoCap};
        let args = serde_json::json!({"mode": "files"});
        // The text alone, so that the size is the text's.
        let asked = (&args, crate::tools::AnswerForm::Text);
        let base: &[(Truncation, &[Truncation])] = &[
            (KLimit, &[RepoCap]),
            (Cap, &[RepoCap]),
            (Budget, &[Cap]),
            (Budget, &[Cap, RepoCap]),
        ];
        let text = |e: &SearchCodeResponse| crate::page::fits(NAME, asked, e);
        for &(kind, also) in base {
            // The most rows that fit, then a longer first path.
            let of = |rows, pad| {
                let mut e = page(kind, also, pad);
                e.results.truncate(rows);
                e
            };
            let rows = (1..700)
                .rev()
                .find(|n| text(&as_page(&of(*n, 0), *n)))
                .unwrap();
            let (mut whole, mut short, mut cut) = (0, 0, 0);
            for pad in 0..120 {
                let mut e = of(rows, pad);
                let all = text(&as_page(&e, rows));
                fit_text(&mut e, asked, true);
                let t = e.truncation_reason.clone().unwrap();
                assert_eq!(
                    t.kind,
                    if e.results.len() < rows && kind != Budget {
                        Cap
                    } else {
                        kind
                    }
                );
                assert_eq!(t.also.contains(&Cap), also.contains(&Cap), "{kind:?} {pad}");
                if e.results.len() < rows {
                    assert!(!all, "{kind:?} {pad}: a row went that fits");
                    cut += 1;
                } else if all {
                    assert_eq!(t.also, also, "{kind:?} {pad}");
                    whole += 1;
                } else {
                    assert!(!t.also.contains(&RepoCap), "{kind:?} {pad}");
                    let n = e.results.len();
                    assert!(text(&as_page(&e, n)), "{kind:?} {pad}: it does not fit");
                    short += 1;
                }
            }
            assert!(whole > 0 && cut > 0, "{kind:?} {whole} {cut}");
            assert_eq!(short > 0, also.contains(&RepoCap), "{kind:?} {also:?}");
        }
    }

    /// Naming a further cut never costs a page a row, at any size around
    /// the text cap: the name goes first, and `cap`, which a budget page's
    /// cursor rests on, never.
    #[test]
    fn a_further_cut_never_costs_a_fitted_page_a_row() {
        use Truncation::{Budget, Cap, KLimit, RepoCap};
        let args = serde_json::json!({"mode": "files"});
        // The text alone, so that the size is the text's.
        let asked = (&args, crate::tools::AnswerForm::Text);
        let base: &[(Truncation, &[Truncation], &[Truncation])] = &[
            (KLimit, &[], &[RepoCap]),
            (Cap, &[], &[RepoCap]),
            (Budget, &[Cap], &[Cap, RepoCap]),
            (Budget, &[KLimit], &[KLimit, RepoCap]),
        ];
        for &(kind, was, now) in base {
            let (mut dropped, mut named) = (0, 0);
            for pad in (0..100).step_by(4) {
                let (mut a, mut b) = (page(kind, was, pad), page(kind, now, pad));
                fit_text(&mut a, asked, true);
                fit_text(&mut b, asked, true);
                assert!(a.results.len() < 700, "the page is not cut");
                assert!(b.results.len() >= a.results.len(), "{kind:?} {pad}");
                let t = b.truncation_reason.unwrap();
                assert_eq!(t.kind, if kind == Budget { Budget } else { Cap });
                assert_eq!(t.also.contains(&Cap), kind == Budget);
                if t.also.contains(&RepoCap) {
                    named += 1;
                } else {
                    dropped += 1;
                }
            }
            assert!(named > 0 && dropped > 0, "{kind:?} {named} {dropped}");
        }
    }
}
