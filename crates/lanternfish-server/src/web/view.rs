//! `Deserialize` mirrors of what the tools return (design `web-ui.md` §3,
//! §4.4), and the honesty panel.
//!
//! The UI renders the JSON a tool call returns, never internal types. The
//! mirrors deny unknown fields, so a new field fails the page closed (and
//! the tests) instead of being dropped.
//!
//! **The honesty rule** (rank-ui step 2): every field `/search` and
//! `/explain` read is shown, except the fields [`NOT_SHOWN`] lists, each
//! with its reason. Reading a field is not showing it: a field this module
//! accepts and the page does not render must be listed there, or
//! `web_search::every_read_field_is_shown_or_listed` and
//! `web_explain::every_read_field_is_shown_or_listed` fail. Those tests
//! change each field of a full answer in turn and require the page to
//! change, unless the field is listed (then it must not change).
//! `web_search::the_not_shown_list_is_pinned` pins the list itself, so an
//! entry cannot arrive silently. A field a page does not read at all, and
//! refuses (the unreadable-answer page), is in [`REFUSED`] instead.
//! The history pages follow the same rule: `/history` and `/blame`
//! (`web_history::every_read_field_is_shown_or_listed`), and `/commits`,
//! `/commit` and commit search, whose page key is `/search type:commit`
//! (`web_history::commit_pages_read_fields_are_shown_or_listed`). So does
//! the compare page (R89): its list is `/compare` and its file view
//! `/compare path` (`web_compare::compare_read_fields_are_shown_or_listed`).

use serde::Deserialize;
use serde_json::Value;

use crate::web::html::Html;

/// `truncation_reason`.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Truncation {
    /// `k_limit`, `budget`, `cap` or `repo_cap`.
    pub kind: String,
    /// The tool's next step.
    #[serde(default)]
    pub hint: Option<String>,
    /// Every further cut that applied.
    #[serde(default)]
    pub also: Vec<String>,
}

/// A `skipped[]` scope.
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Scope {
    /// Repo id.
    #[serde(default)]
    pub repo: Option<String>,
    /// Ref name.
    #[serde(default, rename = "ref")]
    pub ref_name: Option<String>,
}

/// `suggested`.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Suggested {
    /// The parameter to change.
    pub param: String,
    /// What to do.
    pub hint: String,
}

/// One `skipped[]` entry.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Skip {
    /// Reason code.
    pub reason: String,
    /// What was skipped.
    #[serde(default)]
    pub scope: Scope,
    /// How many.
    #[serde(default)]
    pub count: Option<u64>,
    /// A history `budget` stop (design history §3.3): the committer time
    /// (seconds since the epoch) the walk of this repo reached. Only the
    /// history pages read it; every other page refuses an answer that
    /// carries it ([`history_free`]).
    #[serde(default)]
    pub walked_until: Option<i64>,
    /// The next call.
    pub suggested: Suggested,
}

/// The envelope (`P5§7.1`). Every key the server emits is a field here.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Envelope<T> {
    /// No shortfall.
    pub complete: bool,
    /// Why not complete.
    pub truncation_reason: Option<Truncation>,
    /// Exactly the first k.
    pub exact_topk: bool,
    /// `canonical`, `rank` or `nav_role`; anything else fails the page
    /// closed.
    pub order: OrderV,
    /// A ranked answer's profile and weight version (ranking design §4.6);
    /// absent on a canonical one.
    #[serde(default)]
    pub rank: Option<RankV>,
    /// A non-default `--budget-profile` (D81): the panel's "budget" line.
    #[serde(default)]
    pub budget_profile: Option<BudgetProfileV>,
    /// Not shown (§4.4).
    pub generation: String,
    /// Not shown, never in a URL (§4.3).
    pub snapshot: String,
    /// Index lag.
    pub index_lag_s: Option<u64>,
    /// Permissions as of.
    pub perm_as_of: String,
    /// Permission staleness.
    pub perm_staleness_s: u64,
    /// `static` or `synced`.
    pub perm_source: String,
    /// What was not searched.
    pub skipped: Vec<Skip>,
    /// A note on what `skipped[]` does not list.
    #[serde(default)]
    pub skipped_hint: Option<String>,
    /// A note on the query as written.
    #[serde(default)]
    pub query_note: Option<String>,
    /// `search_code`: rows on the earlier pages (a page reached with a
    /// cursor).
    #[serde(default)]
    pub before: Option<u64>,
    /// `search_code`: the next page's cursor.
    #[serde(default)]
    pub cursor: Option<String>,
    /// History coverage (design history §3.3): one entry per repo in
    /// scope, absent unless a history mode or tool ran. Only the history
    /// pages and commit search read it ([`history_free`]).
    #[serde(default)]
    pub history: Option<Vec<CoverageV>>,
    /// A history answer's facts (`merges: "no diff"`, I-M6). Only the
    /// history pages read it ([`history_free`]).
    #[serde(default)]
    pub meta: Option<MetaV>,
    /// The tool's results.
    pub results: T,
}

/// One `history` coverage entry (design history §3.3).
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CoverageV {
    /// Repo id.
    pub repo: String,
    /// Commits the walk read.
    pub commits_walked: u64,
    /// Commits reachable from the visible tips in scope.
    #[serde(deserialize_with = "Option::deserialize")]
    pub commits_in_scope: Option<u64>,
}

/// The envelope's `meta` (design history §3.1, I-M6).
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MetaV {
    /// `"no diff"`: merges have no diff and are not in file history.
    pub merges: String,
}

/// Whether an envelope carries nothing only a history page reads: no
/// `history`, no `meta`, `order` not `history`, no `walked_until` on a
/// skip. Every page that is not a history page refuses an answer that
/// fails this (the unreadable-answer page), as `deny_unknown_fields` did
/// before these fields were known (S3: the stricter reading; `/search`
/// takes history modes in S5).
pub fn history_free<T>(e: &Envelope<T>) -> bool {
    e.history.is_none()
        && e.meta.is_none()
        && e.order != OrderV::History
        && e.skipped.iter().all(|s| s.walked_until.is_none())
}

/// An answer a page cannot read: it does not parse, or it carries fields
/// the page refuses.
#[derive(Debug)]
pub struct Unreadable;

/// An envelope from a tool answer, for a page that is not a history page:
/// [`Unreadable`] when it does not parse or is not [`history_free`].
pub fn plain<T: serde::de::DeserializeOwned>(v: Value) -> Result<Envelope<T>, Unreadable> {
    let e: Envelope<T> = serde_json::from_value(v).map_err(|_| Unreadable)?;
    if history_free(&e) {
        Ok(e)
    } else {
        Err(Unreadable)
    }
}

/// The fields a page reads and does not show, as `(page, field, reason)`.
/// A field is a JSON path in the tool's answer: object keys joined by `.`,
/// `[]` for any array element (`results[].lines[][]`). The one place the
/// honesty rule (module doc) names; its tests read it. An entry needs a
/// reason a reader of the code can check.
pub const NOT_SHOWN: &[(&str, &str, &str)] = &[
    (
        "/search",
        "results[].category",
        "an input to the ranking; its effect is shown as the order, and a per-file label would \
         read as a verdict on the file (rank-ui design)",
    ),
    (
        "/search",
        "generation",
        "web-ui §4.4: not shown and not placed in any URL",
    ),
    (
        "/search",
        "snapshot",
        "web-ui §4.4: not shown and not placed in any URL",
    ),
    (
        "/explain",
        "generation",
        "web-ui §4.4: not shown and not placed in any URL",
    ),
    (
        "/explain",
        "snapshot",
        "web-ui §4.4: not shown and not placed in any URL",
    ),
    (
        "/explain",
        "order",
        "explain runs no search; this envelope describes the help call, not a result list, and \
         showing it would contradict the page's Order fact (rank-ui design)",
    ),
    (
        "/explain",
        "exact_topk",
        "explain runs no search; this envelope describes the help call, not a result list, and \
         showing it would contradict the page's Order fact (rank-ui design)",
    ),
    (
        "/history",
        "generation",
        "web-ui §4.4: not shown and not placed in any URL",
    ),
    (
        "/history",
        "snapshot",
        "web-ui §4.4: not shown and not placed in any URL",
    ),
    (
        "/history",
        "exact_topk",
        "a history answer is not a top-k list: its rows are the walk's order, and where it \
         stopped is shown by the panel's truncation and the page links (design history §3.3)",
    ),
    (
        "/blame",
        "generation",
        "web-ui §4.4: not shown and not placed in any URL",
    ),
    (
        "/blame",
        "snapshot",
        "web-ui §4.4: not shown and not placed in any URL",
    ),
    (
        "/blame",
        "exact_topk",
        "a history answer is not a top-k list: its rows are the walk's order, and where it \
         stopped is shown by the panel's truncation and the page links (design history §3.3)",
    ),
    (
        "/search type:commit",
        "generation",
        "web-ui §4.4: not shown and not placed in any URL",
    ),
    (
        "/search type:commit",
        "snapshot",
        "web-ui §4.4: not shown and not placed in any URL",
    ),
    (
        "/commits",
        "generation",
        "web-ui §4.4: not shown and not placed in any URL",
    ),
    (
        "/commits",
        "snapshot",
        "web-ui §4.4: not shown and not placed in any URL",
    ),
    (
        "/commits",
        "results.commits[].parents[]",
        "a list row links to its own commit page, which shows the parents; the list checks \
         they are full commit ids and does not repeat them",
    ),
    (
        "/commits",
        "results.commits[].committer.name",
        "a list row shows the author and the commit time (which orders the list); the \
         committer's identity is on the commit page",
    ),
    (
        "/commits",
        "results.commits[].committer.email",
        "a list row shows the author and the commit time (which orders the list); the \
         committer's identity is on the commit page",
    ),
    (
        "/commits",
        "results.commits[].committer.tz",
        "a list row shows the commit time in UTC, as the list is ordered; the recorded zone \
         is on the commit page",
    ),
    (
        "/commit",
        "generation",
        "web-ui §4.4: not shown and not placed in any URL",
    ),
    (
        "/commit",
        "snapshot",
        "web-ui §4.4: not shown and not placed in any URL",
    ),
    (
        "/compare",
        "generation",
        "web-ui §4.4: not shown and not placed in any URL",
    ),
    (
        "/compare",
        "snapshot",
        "web-ui §4.4: not shown and not placed in any URL",
    ),
    (
        "/compare",
        "exact_topk",
        "a comparison is not a top-k list: its rows are in path order, and where a page stopped is shown by the panel and the Next page link",
    ),
    (
        "/compare",
        "results.base.ref",
        "the reader named the revision; the page shows the commit the tool resolved it to, and checks that the ref fits the name asked for (web/compare.rs Side::fits)",
    ),
    (
        "/compare",
        "results.head.ref",
        "the reader named the revision; the page shows the commit the tool resolved it to, and checks that the ref fits the name asked for (web/compare.rs Side::fits)",
    ),
    (
        "/compare",
        "results.changes[].kind",
        "the list shows each change and links to its file view, which shows the kind, modes and blob ids",
    ),
    (
        "/compare",
        "results.changes[].old_mode",
        "the list shows each change and links to its file view, which shows the kind, modes and blob ids",
    ),
    (
        "/compare",
        "results.changes[].new_mode",
        "the list shows each change and links to its file view, which shows the kind, modes and blob ids",
    ),
    (
        "/compare",
        "results.changes[].old_blob",
        "the list shows each change and links to its file view, which shows the kind, modes and blob ids",
    ),
    (
        "/compare",
        "results.changes[].new_blob",
        "the list shows each change and links to its file view, which shows the kind, modes and blob ids",
    ),
    (
        "/compare path",
        "generation",
        "web-ui §4.4: not shown and not placed in any URL",
    ),
    (
        "/compare path",
        "snapshot",
        "web-ui §4.4: not shown and not placed in any URL",
    ),
    (
        "/compare path",
        "exact_topk",
        "a comparison is not a top-k list: its rows are in path order, and where a page stopped is shown by the panel and the Next page link",
    ),
    (
        "/compare path",
        "results.base.ref",
        "the reader named the revision; the page shows the commit the tool resolved it to, and checks that the ref fits the name asked for (web/compare.rs Side::fits)",
    ),
    (
        "/compare path",
        "results.head.ref",
        "the reader named the revision; the page shows the commit the tool resolved it to, and checks that the ref fits the name asked for (web/compare.rs Side::fits)",
    ),
];

/// The fields a page does not read at all, as `(page, field, reason)`: an
/// answer carrying one is the unreadable-answer page, never a page
/// without it. Paths as in [`NOT_SHOWN`]. `web_search::the_refused_list_is_pinned`
/// pins it, and each page's `every_refused_field_fails_the_page_closed`
/// checks every entry.
pub const REFUSED: &[(&str, &str, &str)] = &[
    (
        "/search",
        "results[].score",
        "not read: the row reader refuses it, so a score fails the page closed (D50, ranking \
         design §8.5)",
    ),
    (
        "/search",
        "history",
        "not read: a file search answer has no history coverage, so the page refuses one that \
         carries it (view::history_free); commit search is its own page, /search type:commit",
    ),
    (
        "/search",
        "meta",
        "not read: a file search answer has no history facts, so the page refuses one that \
         carries them (view::history_free); commit search is its own page, /search type:commit",
    ),
    (
        "/search",
        "skipped[].walked_until",
        "not read: a file search answer has no history stop times, so the page refuses one that \
         carries them (view::history_free); commit search is its own page, /search type:commit",
    ),
    (
        "/search type:commit",
        "rank",
        "not read: commit search never ranks (order history), so the page refuses it \
         (web/search.rs history_results)",
    ),
    (
        "/explain",
        "rank",
        "not read: explain_query never sends it (its ranking is results.rank), so the page \
         refuses it (web/explain.rs build)",
    ),
    (
        "/explain",
        "before",
        "not read: explain_query never sends it (no pages), so the page refuses it \
         (web/explain.rs build)",
    ),
    (
        "/explain",
        "cursor",
        "not read: explain_query never sends it (no pages), so the page refuses it \
         (web/explain.rs build)",
    ),
    (
        "/explain",
        "history",
        "not read: explain_query runs no history walk, so the page refuses it \
         (view::history_free)",
    ),
    (
        "/explain",
        "meta",
        "not read: explain_query runs no history walk, so the page refuses it \
         (view::history_free)",
    ),
    (
        "/explain",
        "skipped[].walked_until",
        "not read: explain_query runs no history walk, so the page refuses it \
         (view::history_free)",
    ),
    (
        "/history",
        "rank",
        "not read: the history tools never rank (order history), so the page refuses it \
         (web/history.rs envelope_fits)",
    ),
    (
        "/history",
        "before",
        "not read: a history answer's earlier-rows count is results.before, so the envelope's \
         is refused (web/history.rs envelope_fits)",
    ),
    (
        "/history",
        "cursor",
        "not read: a history answer's cursor is results.cursor, so the envelope's is refused \
         (web/history.rs envelope_fits)",
    ),
    (
        "/blame",
        "rank",
        "not read: the history tools never rank (order history), so the page refuses it \
         (web/history.rs envelope_fits)",
    ),
    (
        "/blame",
        "before",
        "not read: a history answer's earlier-rows count is results.before, so the envelope's \
         is refused (web/history.rs envelope_fits)",
    ),
    (
        "/blame",
        "cursor",
        "not read: a history answer's cursor is results.cursor, so the envelope's is refused \
         (web/history.rs envelope_fits)",
    ),
    (
        "/commits",
        "rank",
        "not read: list_commits never ranks (order history), so the page refuses it \
         (web/history.rs envelope_fits)",
    ),
    (
        "/commits",
        "before",
        "not read: list_commits' earlier-rows count is results.before, so the envelope's is \
         refused (web/history.rs envelope_fits)",
    ),
    (
        "/commits",
        "cursor",
        "not read: list_commits' cursor is results.cursor, so the envelope's is refused \
         (web/history.rs envelope_fits)",
    ),
    (
        "/commit",
        "rank",
        "not read: read_commit never ranks, so the page refuses it (web/commits.rs detail)",
    ),
    (
        "/commit",
        "before",
        "not read: read_commit's pages carry results.cursor only, so the envelope's earlier-rows \
         count is refused (web/commits.rs detail)",
    ),
    (
        "/commit",
        "cursor",
        "not read: read_commit's cursor is results.cursor, so the envelope's is refused \
         (web/commits.rs detail)",
    ),
    (
        "/commit",
        "history",
        "not read: read_commit walks no history, so the page refuses coverage \
         (view::history_free)",
    ),
    (
        "/commit",
        "meta",
        "not read: read_commit walks no history, so the page refuses history facts \
         (view::history_free)",
    ),
    (
        "/commit",
        "skipped[].walked_until",
        "not read: read_commit walks no history, so the page refuses a walk's stop time \
         (view::history_free)",
    ),
    (
        "/compare",
        "rank",
        "not read: compare_revisions never ranks, so the page refuses it (web/compare.rs answer)",
    ),
    (
        "/compare",
        "before",
        "not read: compare_revisions' pages carry results.cursor only, so the envelope's earlier-rows count is refused (web/compare.rs answer)",
    ),
    (
        "/compare",
        "cursor",
        "not read: compare_revisions' cursor is results.cursor, so the envelope's is refused (web/compare.rs answer)",
    ),
    (
        "/compare",
        "history",
        "not read: compare_revisions walks no history, so the page refuses coverage (view::history_free)",
    ),
    (
        "/compare",
        "meta",
        "not read: compare_revisions walks no history, so the page refuses history facts (view::history_free)",
    ),
    (
        "/compare",
        "skipped[].walked_until",
        "not read: compare_revisions walks no history, so the page refuses history stop times (view::history_free)",
    ),
    (
        "/compare path",
        "rank",
        "not read: compare_revisions never ranks, so the page refuses it (web/compare.rs answer)",
    ),
    (
        "/compare path",
        "before",
        "not read: compare_revisions' pages carry results.cursor only, so the envelope's earlier-rows count is refused (web/compare.rs answer)",
    ),
    (
        "/compare path",
        "cursor",
        "not read: compare_revisions' cursor is results.cursor, so the envelope's is refused (web/compare.rs answer)",
    ),
    (
        "/compare path",
        "history",
        "not read: compare_revisions walks no history, so the page refuses coverage (view::history_free)",
    ),
    (
        "/compare path",
        "meta",
        "not read: compare_revisions walks no history, so the page refuses history facts (view::history_free)",
    ),
    (
        "/compare path",
        "skipped[].walked_until",
        "not read: compare_revisions walks no history, so the page refuses history stop times (view::history_free)",
    ),
];

/// The envelope keys [`Envelope`] knows, for the key-set test.
pub const ENVELOPE_KEYS: [&str; 20] = [
    "complete",
    "truncation_reason",
    "exact_topk",
    "order",
    "rank",
    "budget_profile",
    "generation",
    "snapshot",
    "index_lag_s",
    "perm_as_of",
    "perm_staleness_s",
    "perm_source",
    "skipped",
    "skipped_hint",
    "query_note",
    "before",
    "cursor",
    "history",
    "meta",
    "results",
];

/// The envelope's `order`: the three values the server writes
/// (`meta::ORDERS`: `ORDER_CANONICAL`, `ORDER_RANK` and the nav tools'
/// `ORDER_NAV_ROLE`); any other fails the page closed. The search page refuses
/// `nav_role` and the explain page all but `canonical`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OrderV {
    /// `canonical`.
    Canonical,
    /// `rank`.
    Rank,
    /// `nav_role`: the nav tools' role-grouped order (`nav.rs`).
    NavRole,
    /// `history`: the history tools' order (`/history`, `/blame`); every
    /// other page refuses it ([`history_free`]).
    History,
}

impl OrderV {
    /// The wire name.
    pub fn as_str(self) -> &'static str {
        match self {
            OrderV::Canonical => crate::meta::ORDER_CANONICAL,
            OrderV::Rank => crate::meta::ORDER_RANK,
            // The nav tools' answer (`nav::call_with_stop`). The `/symbol`
            // pages (`web_nav.rs`) pin it.
            OrderV::NavRole => crate::meta::ORDER_NAV_ROLE,
            OrderV::History => crate::meta::ORDER_HISTORY,
        }
    }
}

/// The envelope's `rank` (ranking design §4.6): which profile ordered the
/// answer, and with which weight table. No score exists to show (D50).
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RankV {
    /// The profile.
    pub profile: crate::rank::Profile,
    /// The weight table's version.
    pub version: String,
    // No `eval`: an operator's evaluation variant is served to agents only
    // (`tools.rs`), so one reaching the page fails it closed
    // (rank-ui design).
}

/// A mirror of the non-default `admission::BudgetProfile` names the
/// server writes in `budget_profile` (that type is not `Deserialize`; the
/// default is never named): an unknown name fails the page closed.
/// `web_search`'s `the_budget_profile_mirror_is_the_server_list` ties the
/// two.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BudgetProfileV {
    /// `--budget-profile parity`.
    Parity,
    /// `--budget-profile eval`.
    Eval,
}

impl BudgetProfileV {
    /// The wire name.
    pub fn as_str(self) -> &'static str {
        match self {
            BudgetProfileV::Parity => "parity",
            BudgetProfileV::Eval => "eval",
        }
    }
}

/// A `matches` row.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MatchRow {
    /// Repo id.
    pub repo: String,
    /// Full ref name.
    #[serde(rename = "ref")]
    pub ref_name: String,
    /// Path.
    pub path: String,
    /// `path` was cut.
    #[serde(default)]
    pub path_cut: bool,
    /// Pinned commit.
    pub indexed_commit: String,
    /// Matching lines in the file.
    pub match_count: u64,
    /// `[line, text]`.
    pub lines: Vec<(u64, String)>,
    /// Lines not shown.
    #[serde(default)]
    pub lines_omitted: u64,
    /// Lines cut at the line budget.
    #[serde(default)]
    pub cut_lines: u64,
    /// Context lines (§16.2).
    #[serde(default)]
    pub context: Vec<(u64, String)>,
    /// Context lines cut at the line budget.
    #[serde(default)]
    pub context_cut_lines: u64,
    /// Context stops at this row, and why (`response_size`,
    /// `unreadable`, `deadline`).
    #[serde(default)]
    pub context_cut: Option<String>,
    /// A ranked row's path category on the default arm; not shown.
    #[serde(default)]
    pub category: Option<CategoryV>,
    /// A shown text is not the file's own bytes ([`lossy_note`]).
    #[serde(default)]
    pub text_lossy: bool,
}

/// A mirror of `rank::Category` (that type is `Serialize` only): an
/// unknown value fails the page closed. `web_search`'s
/// `the_category_mirror_is_the_server_list` ties the two lists.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CategoryV {
    /// Vendored code.
    Vendored,
    /// Generated or built output.
    Generated,
    /// Tests and test data.
    Test,
    /// Documentation.
    Docs,
    /// Everything else.
    Source,
}

/// A nav tool's `results` (`lf_nav_definitions`, `lf_nav_references`;
/// design nav.md §7.5).
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NavOut {
    /// The symbol asked.
    pub symbol: String,
    /// `definitions` or `references`.
    pub tool_order: String,
    /// The roles filter (the UI sends none).
    pub roles_filter: Option<Vec<String>>,
    /// Tiers that ran.
    pub tiers_ran: Vec<String>,
    /// `available` or `unavailable`.
    pub nav: String,
    /// The rows.
    pub results: Vec<NavRowV>,
    /// Exact counts over the uncut, post-ACL set.
    pub counts: NavCounts,
    /// Files by labelling.
    pub coverage: NavCoverage,
    /// Graph scopes only.
    #[serde(default)]
    pub scope_notes: Option<std::collections::BTreeMap<String, u64>>,
    /// The next page's cursor (D47 item 3).
    #[serde(default)]
    pub cursor: Option<String>,
}

/// Say after a shown path that it is cut. Such a path names no file, or
/// another one: a page never links it.
pub(crate) fn path_cut_note(h: &mut Html, cut: bool) {
    if cut {
        h.raw(" <span class=\"meta\">(path cut)</span>");
    }
}

/// One nav row.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NavRowV {
    /// Repo id.
    pub repo: String,
    /// Full ref name.
    #[serde(rename = "ref")]
    pub ref_name: String,
    /// Path.
    pub path: String,
    /// `path` was cut.
    #[serde(default)]
    pub path_cut: bool,
    /// 1-based line.
    pub line: u64,
    /// Byte offset of the occurrence in the raw line.
    pub col_start: u64,
    /// Just past it.
    pub col_end: u64,
    /// The line.
    pub line_text: String,
    /// The line was cut.
    #[serde(default)]
    pub line_cut: bool,
    /// A shown text is not the file's own bytes ([`lossy_note`]).
    #[serde(default)]
    pub text_lossy: bool,
    /// `syntactic` or `search`.
    pub tier: String,
    /// The role.
    pub role: String,
    /// Definition kind.
    #[serde(default)]
    pub kind: Option<String>,
    /// Why `unparsed`.
    #[serde(default)]
    pub reason: Option<String>,
    /// The path's grammar.
    #[serde(default)]
    pub grammar: Option<String>,
}

/// Nav counts.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NavCounts {
    /// Every occurrence.
    pub rows: u64,
    /// Passing the roles filter.
    pub selected: u64,
    /// In `results`.
    pub returned: u64,
    /// Selected rows on earlier pages (a page reached with a cursor).
    #[serde(default)]
    pub before: Option<u64>,
    /// Per role.
    pub by_role: std::collections::BTreeMap<String, u64>,
    /// Per tier.
    pub by_tier: std::collections::BTreeMap<String, u64>,
}

/// Nav file coverage.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NavCoverage {
    /// Files with a row.
    pub files: u64,
    /// Labelled from a parse.
    pub files_syntactic: u64,
    /// Not parsed, by reason.
    pub files_search: std::collections::BTreeMap<String, u64>,
}

/// `lf_nav_outline`'s `results` (design §16.3).
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct OutlineOut {
    /// Repo id.
    pub repo: String,
    /// Full ref name.
    #[serde(rename = "ref")]
    pub ref_name: String,
    /// Path.
    pub path: String,
    /// Pinned commit.
    pub indexed_commit: String,
    /// `available` or `unavailable`.
    pub nav: String,
    /// The path's grammar.
    pub grammar: Option<String>,
    /// `parsed` or why not.
    pub status: String,
    /// Definitions in parse-error regions (not listed).
    pub in_error_regions: u64,
    /// The parse found errors.
    pub parse_errors: bool,
    /// Definitions in line order.
    pub symbols: Vec<OutlineEntryV>,
    /// Every listable definition.
    pub total: u64,
    /// Listable definitions on earlier pages (a page reached with a
    /// cursor; the file view sends none).
    #[serde(default)]
    pub before: Option<u64>,
    /// The next page's cursor (D47 item 3; the file view does not page).
    #[serde(default)]
    pub cursor: Option<String>,
}

/// One outline entry.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct OutlineEntryV {
    /// The name.
    pub name: String,
    /// Kind.
    pub kind: String,
    /// 1-based line.
    pub line: u64,
    /// Byte offset of the name.
    pub col_start: u64,
    /// Just past it.
    pub col_end: u64,
    /// The name is not the file's bytes (cut, or not UTF-8).
    #[serde(default)]
    pub name_cut: bool,
}

/// Why a file or an occurrence was not labelled from a parse, in words
/// (nav.md §3.1 reasons).
pub fn unparsed_words(reason: &str) -> &'static str {
    match reason {
        "unsupported_language" => "language not supported for navigation",
        "nav_unavailable" => "navigation data not available",
        "too_large" => "file too large to parse",
        "long_lines" => "lines too long to parse",
        "too_deep" => "nesting too deep to parse",
        "parse_budget" | "node_budget" => "parse limit reached",
        "timeout" => "parse timed out",
        "crash" => "the parser failed on this file",
        "parse_error_region" => "in a region the parser could not read",
        "not_indexed" => "not indexed as text (binary, too large, or not a file)",
        _ => "not parsed",
    }
}

/// A `files` row.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FileRow {
    /// Repo id.
    pub repo: String,
    /// Full ref name.
    #[serde(rename = "ref")]
    pub ref_name: String,
    /// Path.
    pub path: String,
    /// `path` was cut.
    #[serde(default)]
    pub path_cut: bool,
    /// Pinned commit.
    pub indexed_commit: String,
    /// Matching lines.
    pub match_count: u64,
    /// As [`MatchRow::category`].
    #[serde(default)]
    pub category: Option<CategoryV>,
}

/// A `repo_counts` row.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CountRow {
    /// Repo id.
    pub repo: String,
    /// Full ref name.
    #[serde(rename = "ref")]
    pub ref_name: String,
    /// Pinned commit.
    pub indexed_commit: String,
    /// Matching lines.
    pub match_count: u64,
    /// Matching files.
    pub file_count: u64,
    /// False: lower bounds.
    pub exact: bool,
}

/// `search_code` results of any mode.
#[derive(Debug, Clone, Deserialize)]
#[serde(untagged)]
pub enum SearchRows {
    /// `matches`.
    Matches(Vec<MatchRow>),
    /// `repo_counts`.
    Counts(Vec<CountRow>),
    /// `files`.
    Files(Vec<FileRow>),
}

/// One `read_file` window.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FileWindow {
    /// Repo id.
    pub repo: String,
    /// Full ref name.
    #[serde(rename = "ref")]
    pub ref_name: String,
    /// Path.
    pub path: String,
    /// The ref's pinned commit.
    pub indexed_commit: String,
    /// Bytes in the file.
    pub size: u64,
    /// Lines in the file.
    pub total_lines: u64,
    /// First line shown.
    pub offset: u64,
    /// `[number, text]`.
    pub lines: Vec<(u64, String)>,
    /// The next window's offset; `null` at the end.
    pub next_offset: Option<u64>,
    /// Lines cut at the line budget.
    pub cut_lines: u64,
    /// A shown text is not the file's own bytes ([`lossy_note`]).
    #[serde(default)]
    pub text_lossy: bool,
}

/// One `list_refs` row.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RefRow {
    /// Full name.
    pub name: String,
    /// `branch` or `tag`.
    pub kind: String,
    /// The pinned commit.
    pub commit: String,
    /// The default branch.
    pub is_default: bool,
    /// Indexed in this snapshot.
    pub indexed: bool,
}

/// A `list_refs` answer.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RefsOut {
    /// Repo id.
    pub repo: String,
    /// The commit filter (never sent by the UI).
    #[serde(default)]
    pub contains_commit: Option<String>,
    /// Refs by name.
    pub refs: Vec<RefRow>,
}

/// One `list_tree` entry.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TreeRow {
    /// Path from the repo root.
    pub path: String,
    /// `path` was cut.
    #[serde(default)]
    pub path_cut: bool,
    /// `file`, `dir`, `symlink`, `submodule` or `other`.
    pub kind: String,
    /// Blob size (files and symlinks).
    #[serde(default)]
    pub size: Option<u64>,
    /// Content-searchable (absent for directories).
    #[serde(default)]
    pub searchable: Option<bool>,
    /// Why not searchable.
    #[serde(default)]
    pub reason: Option<String>,
}

/// A `list_tree` answer.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TreeListing {
    /// Repo id.
    pub repo: String,
    /// Full ref name.
    #[serde(rename = "ref")]
    pub ref_name: String,
    /// The ref's pinned commit.
    pub indexed_commit: String,
    /// The directory listed (`""`: the root).
    pub path: String,
    /// Entries, by path bytewise.
    pub entries: Vec<TreeRow>,
}

/// One D37 entry of a `list_repos` row.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RepoNote {
    /// The `skipped[]` reason.
    pub reason: String,
    /// The ref it is about.
    #[serde(default, rename = "ref")]
    pub ref_name: Option<String>,
    /// The tool's words.
    pub hint: String,
}

/// One `list_repos` row.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RepoListRow {
    /// Repo id.
    pub repo: String,
    /// The id's first segment.
    pub host: Option<String>,
    /// The readable, indexed default branch.
    pub default_ref: Option<String>,
    /// `indexed`, `no_visible_default`, `not_indexed`, `held`,
    /// `unavailable` or `empty`.
    pub state: String,
    /// D37 entries.
    pub notes: Vec<RepoNote>,
}

/// A `list_repos` answer.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ReposOut {
    /// Rows by id, byte order.
    pub repos: Vec<RepoListRow>,
    /// The next page's `after`.
    #[serde(default)]
    pub next_after: Option<String>,
}

/// One `glob` row (design §17.3).
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GlobRowV {
    /// Repo id.
    pub repo: String,
    /// Full ref name.
    #[serde(rename = "ref")]
    pub ref_name: String,
    /// Path.
    pub path: String,
    /// `path` was cut.
    #[serde(default)]
    pub path_cut: bool,
    /// The ref's pinned commit.
    pub indexed_commit: String,
    /// `file`, `symlink`, `submodule` or `other`.
    pub kind: String,
    /// Content-searchable.
    pub searchable: bool,
    /// Why not searchable.
    #[serde(default)]
    pub reason: Option<String>,
}

/// One `explain_query` content atom (design §17.4).
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AtomV {
    /// The pattern as parsed.
    pub pattern: String,
    /// Regex or literal.
    pub regex: bool,
    /// Case-sensitive.
    pub case_sensitive: bool,
    /// The regex the verifier runs.
    pub effective_regex: String,
    /// Included (true) or excluded.
    pub positive: bool,
    /// Gram leaves (index backend only).
    #[serde(default)]
    pub grams: Option<u64>,
    /// A full scan of the scope (index backend only).
    #[serde(default)]
    pub full_scan: Option<bool>,
}

/// `explain_query`'s scope.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ScopeV {
    /// Refs searched.
    pub ref_count: u64,
    /// `repo@ref` names, at most 200, in name order.
    pub refs: Vec<String>,
}

/// `explain_query`'s budgets (index backend only).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BudgetsV {
    /// Candidate-byte cap for exhaustive interactive requests.
    pub candidate_bytes: u64,
    /// Verification bytes for the class.
    pub verify_bytes: u64,
    /// Response bytes.
    pub response_bytes: u64,
}

/// `explain_query`'s post-ACL candidates (index backend only).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CandidatesV {
    /// Documents.
    pub docs: u64,
    /// Bytes.
    pub bytes: u64,
}

/// An `explain_query` answer.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ExplainOut {
    /// `pattern` or `zoekt`.
    pub syntax: String,
    /// `matches`, `files` or `repo_counts`.
    pub mode: String,
    /// Effective k (`null`: exhaustive).
    pub k: Option<u64>,
    /// `interactive` or `batch`.
    pub class: String,
    /// Content atoms.
    pub atoms: Vec<AtomV>,
    /// The scope.
    pub scope: ScopeV,
    /// Budgets.
    #[serde(default)]
    pub budgets: Option<BudgetsV>,
    /// Candidates.
    #[serde(default)]
    pub candidates: Option<CandidatesV>,
    /// Ranked order, when the call would rank (an explicit `order`, or the
    /// server's `default_order = "rank"`). The page's "Order" fact.
    #[serde(default)]
    pub rank: Option<ExplainRankV>,
    /// Warnings, in plain language.
    pub warnings: Vec<String>,
}

/// `explain_query`'s `rank` (ranking design §4.6): the profile the call
/// resolves to and the binary's weight table. An unknown key or value
/// here, or in `weights`, fails the page closed.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ExplainRankV {
    /// The profile.
    pub profile: crate::rank::Profile,
    /// The weight table's version.
    pub version: String,
    /// The bound on the query-dependent part of every score; the page's
    /// "Weights" fact.
    pub d_max: u64,
    /// The weight table (constants of the binary); the page's "Weights"
    /// fact.
    pub weights: WeightsV,
}

/// A mirror of `rank::Weights` as the server writes it (that type is
/// `Serialize` only). Every key is required except the two the server
/// leaves out at their zero value; `web_explain`'s
/// `the_weights_mirror_is_the_server_table` fails to compile when either
/// type gains or loses a field.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
#[allow(missing_docs)]
pub struct WeightsV {
    pub version: String,
    pub w_intr: u64,
    pub w_bm25: u64,
    pub w_word: u64,
    pub w_case: u64,
    pub w_def: u64,
    pub w_file: u64,
    pub w_path: u64,
    pub w_src: u64,
    pub w_test: u64,
    pub w_docs: u64,
    pub w_defref: u64,
    pub w_depth: u64,
    pub w_rec: u64,
    pub k1: u64,
    pub b: u64,
    pub avgdl: u64,
    pub dl_cap: u64,
    pub depth_cap: u64,
    pub span_lines: u64,
    pub long_line: u64,
    pub marker_window: u64,
    /// Absent when 0.
    #[serde(default)]
    pub w_dup: u64,
    /// Absent when false.
    #[serde(default)]
    pub open_corpus: bool,
}

/// An identity as a history tool serves it (H5 applied by the server: an
/// email may be empty, a name `(redacted)`; the page shows what it is
/// given and derives nothing).
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PersonV {
    /// Name as served.
    pub name: String,
    /// Email as served (empty under `show_emails = false`).
    pub email: String,
    /// Seconds since the epoch.
    pub time: i64,
    /// Time zone as recorded (`+0100`).
    pub tz: String,
    /// The name or the email was cut at the line-byte budget.
    #[serde(default)]
    pub cut: bool,
}

/// One `file_history` row.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CommitRowV {
    /// Full commit id.
    pub commit: String,
    /// Author.
    pub author: PersonV,
    /// Committer (its time orders the rows).
    pub committer: PersonV,
    /// First line of the message.
    pub subject: String,
    /// The subject was cut at the line budget.
    #[serde(default)]
    pub subject_cut: bool,
}

/// A `file_history` answer (design history §7.3).
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FileHistoryOut {
    /// Repo id.
    pub repo: String,
    /// Full ref name.
    #[serde(rename = "ref")]
    pub ref_name: String,
    /// The path.
    pub path: String,
    /// The walk's tip.
    pub indexed_commit: String,
    /// Always `no diff` (I-M6); any other value fails the page closed.
    pub merges: String,
    /// Newest first.
    pub commits: Vec<CommitRowV>,
    /// Rows on earlier pages (a page reached with a cursor).
    #[serde(default)]
    pub before: Option<u64>,
    /// The next page's cursor.
    #[serde(default)]
    pub cursor: Option<String>,
}

/// One changed line range of a `line_history` row.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RangeV {
    /// First old line.
    pub old_start: u64,
    /// Old line count.
    pub old_len: u64,
    /// First new line.
    pub new_start: u64,
    /// New line count.
    pub new_len: u64,
}

/// One `line_history` row.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LineRowV {
    /// Full commit id.
    pub commit: String,
    /// Author.
    pub author: PersonV,
    /// Committer.
    pub committer: PersonV,
    /// First line of the message.
    pub subject: String,
    /// The subject was cut.
    #[serde(default)]
    pub subject_cut: bool,
    /// The ranges, or `null` with `reason` (H4, or a merge).
    pub ranges: Option<Vec<RangeV>>,
    /// Why `ranges` is withheld.
    #[serde(default)]
    pub reason: Option<String>,
}

/// A `line_history` answer (design history §7.3).
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LineHistoryOut {
    /// Repo id.
    pub repo: String,
    /// Full ref name.
    #[serde(rename = "ref")]
    pub ref_name: String,
    /// The path.
    pub path: String,
    /// The walk's tip.
    pub indexed_commit: String,
    /// First line of the range.
    pub start_line: u64,
    /// Last line (clamped to the file).
    pub end_line: u64,
    /// Always `no diff`.
    pub merges: String,
    /// In git's `log -L` order.
    pub commits: Vec<LineRowV>,
    /// Rows on earlier pages.
    #[serde(default)]
    pub before: Option<u64>,
    /// The next page's cursor.
    #[serde(default)]
    pub cursor: Option<String>,
}

/// One blamed line.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BlameRowV {
    /// Line number at the ref.
    pub line: u64,
    /// The commit that last changed it.
    pub commit: String,
    /// Its line number in that commit.
    pub orig_line: u64,
    /// The path in that commit, when it differs.
    #[serde(default)]
    pub orig_path: Option<String>,
    /// `orig_path` was cut.
    #[serde(default)]
    pub orig_path_cut: bool,
    /// `orig_path` is not the path's own bytes.
    #[serde(default)]
    pub orig_path_lossy: bool,
    /// The line's text at the ref.
    pub text: String,
    /// The text was cut.
    #[serde(default)]
    pub cut: bool,
    /// A shown text is not the file's own bytes ([`lossy_note`]).
    #[serde(default)]
    pub text_lossy: bool,
}

/// `previous` of a blamed commit.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PreviousV {
    /// The parent commit.
    pub commit: String,
    /// The path there.
    pub path: String,
    /// `path` was cut.
    #[serde(default)]
    pub path_cut: bool,
    /// `path` is not the path's own bytes.
    #[serde(default)]
    pub path_lossy: bool,
}

/// A blamed commit.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BlameCommitV {
    /// Author.
    pub author: PersonV,
    /// Committer.
    pub committer: PersonV,
    /// First line of the message.
    pub subject: String,
    /// A root commit.
    #[serde(default)]
    pub boundary: bool,
    /// One step further back.
    #[serde(default)]
    pub previous: Option<PreviousV>,
}

/// A `blame` answer (design history §7.3).
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BlameOut {
    /// Repo id.
    pub repo: String,
    /// Full ref name.
    #[serde(rename = "ref")]
    pub ref_name: String,
    /// The path.
    pub path: String,
    /// The ref's pinned commit.
    pub indexed_commit: String,
    /// Lines in the file.
    pub total_lines: u64,
    /// First line blamed.
    pub start_line: u64,
    /// Last line blamed.
    pub end_line: u64,
    /// The lines.
    pub lines: Vec<BlameRowV>,
    /// Each commit a line names.
    pub commits: std::collections::BTreeMap<String, BlameCommitV>,
}

/// A time as a person reads it: `2023-11-14 22:13:20 UTC` (absolute, so
/// a page is the same whenever it is rendered). A time before the epoch
/// is given as its number.
pub fn utc(secs: i64) -> String {
    match u64::try_from(secs) {
        Ok(s) => {
            let t = std::time::UNIX_EPOCH + std::time::Duration::from_secs(s);
            let r = crate::meta::rfc3339(t);
            format!("{} UTC", r.trim_end_matches('Z').replacen('T', " ", 1))
        }
        Err(_) => format!("{secs} s from 1970"),
    }
}

/// A tool error (`{code, detail?, hint?, …}`).
#[derive(Debug, Clone, Deserialize)]
pub struct ToolErr {
    /// Stable code.
    pub code: String,
    /// Detail.
    #[serde(default)]
    pub detail: Option<String>,
    /// Hint.
    #[serde(default)]
    pub hint: Option<String>,
    /// `not_text` reason.
    #[serde(default)]
    pub reason: Option<String>,
}

impl ToolErr {
    /// From the JSON of `ToolError::to_json` (`{"error": {…}}`).
    pub fn of(v: &Value) -> Option<ToolErr> {
        serde_json::from_value(v.get("error")?.clone()).ok()
    }
}

/// The page status of a tool error code (§3): not-found codes are 404,
/// everything else the API's own status.
pub fn status_of(code: crate::error::ErrorCode) -> u16 {
    use crate::error::ErrorCode as C;
    match code {
        C::UnknownRepo | C::UnknownRef | C::UnknownPath | C::UnknownCommit => 404,
        c => crate::tools::http_status(c),
    }
}

/// `refs/heads/x` → (`x`, `branch`); `refs/tags/x` → (`x`, `tag`); other
/// names as they are.
pub fn short_ref(full: &str) -> (&str, &'static str) {
    if let Some(s) = full.strip_prefix("refs/heads/") {
        (s, "branch")
    } else if let Some(s) = full.strip_prefix("refs/tags/") {
        (s, "tag")
    } else {
        (full, "ref")
    }
}

/// A reader's label for a `skipped[]` reason (D37's states named in
/// words; the code stays next to it). `None`: the code alone.
pub fn reason_label(reason: &str) -> Option<&'static str> {
    Some(match reason {
        "perm_stale" => "permissions stale",
        "setup_skipped" => "directories skipped at setup",
        "sync_error" => "fetch from the code host failing",
        "ref_not_indexed" => "not indexed yet",
        "index_stale" => "may be behind the code host",
        "ref_stale" => "behind the commit lanternfish fetched",
        "repo_held" => "held by lanternfish",
        "repo_unavailable" => "unavailable on the code host",
        // R107: content never indexed, path never nameable.
        "non_utf8_path" => "files at paths that are not valid UTF-8",
        "tree_unavailable" => "file listing could not be read",
        "refs_unnameable" => "branches or tags that cannot be named",
        // History answers only (design history §3.3).
        "history_unavailable" => "history could not be read",
        "history_not_indexed" => "history not indexed",
        _ => return None,
    })
}

/// The honesty panel (§4.4): always rendered, never collapsed.
pub fn honesty(h: &mut Html, e: &Envelope<SearchRows>, shown: &str) {
    if matches!(e.results, SearchRows::Counts(_)) {
        // The envelope describes the row set. Each row has its own exact flag.
        let partial = if e.exact_topk {
            ""
        } else {
            " (some rows may be missing or counts may be lower bounds)"
        };
        let summary = format!("{shown} in {} order{partial}", e.order.as_str());
        honesty_panel(h, e, &summary, false);
    } else {
        honesty_panel(h, e, shown, true);
    }
}

/// The honesty panel; `order: false` leaves out the "first k" line, which
/// means nothing for one file.
pub fn honesty_panel<T>(h: &mut Html, e: &Envelope<T>, shown: &str, order: bool) {
    honesty_panel_with_cuts(h, e, shown, order, &[]);
}

/// A patch the tool shortened (R89): `cut_lines` (lines left out past the
/// patch line limit) and `cut_line_bytes` (lines cut at the line length
/// budget) of one changed file. The tool's `complete` describes the change
/// list, so a shortened patch is the page's to report.
#[derive(Debug, Clone, Copy)]
pub struct PatchCut<'a> {
    /// The changed file's path.
    pub path: &'a str,
    /// `cut_lines`.
    pub omitted: u64,
    /// `cut_line_bytes`.
    pub shortened: u64,
}

impl PatchCut<'_> {
    /// Whether the patch was shortened at all.
    pub fn any(&self) -> bool {
        self.omitted > 0 || self.shortened > 0
    }

    /// What was cut, in words: "7 lines omitted, 1 line cut at the line
    /// length budget" (the parts that are not zero). The panel and the
    /// note under the patch both use it.
    pub fn words(&self) -> String {
        let n = |k: u64, one: &str, many: &str| format!("{k} {}", if k == 1 { one } else { many });
        let mut parts = Vec::new();
        if self.omitted > 0 {
            parts.push(n(self.omitted, "line omitted", "lines omitted"));
        }
        if self.shortened > 0 {
            parts.push(n(
                self.shortened,
                "line cut at the line length budget",
                "lines cut at the line length budget",
            ));
        }
        parts.join(", ")
    }
}

/// The note under a shortened patch: "Patch shortened: … ." Nothing for a
/// patch shown whole.
pub fn patch_cut_note(h: &mut Html, c: &PatchCut<'_>) {
    if c.any() {
        h.raw("<p class=\"cut\" role=\"status\">Patch shortened: ")
            .text(&c.words())
            .raw(".</p>");
    }
}

/// The note by a file's text that is not its own bytes (`text_lossy`).
pub fn lossy_note(h: &mut Html) {
    h.raw("<p class=\"cut\">In this text, ")
        .raw(crate::meta::LOSSY_NOTE)
        .raw(".</p>");
}

/// [`honesty_panel`] over an answer whose shown patches may have been
/// shortened: a complete answer with any shortened patch is "Incomplete:
/// patch shortened", never "Complete", and every shortened file is named
/// with what was cut. With no cut the panel is exactly [`honesty_panel`]'s.
pub fn honesty_panel_with_cuts<T>(
    h: &mut Html,
    e: &Envelope<T>,
    shown: &str,
    order: bool,
    cuts: &[PatchCut<'_>],
) {
    let cuts: Vec<&PatchCut<'_>> = cuts.iter().filter(|c| c.any()).collect();
    h.raw("<section class=\"honesty\" aria-label=\"Completeness\">");
    if e.complete && cuts.is_empty() {
        h.raw("<p class=\"ok\"><strong>Complete</strong> · ")
            .text(shown);
    } else {
        let label = if e.complete {
            "patch shortened".to_string()
        } else {
            incomplete_label(&part("", e))
        };
        h.raw("<p class=\"warn\" role=\"status\"><strong>Incomplete: ")
            .text(&label)
            .raw("</strong> · ")
            .text(shown);
        if let Some(hint) = e.truncation_reason.as_ref().and_then(|t| t.hint.as_ref()) {
            h.raw(" · <span class=\"hint\">").text(hint).raw("</span>");
        }
    }
    h.raw("</p>");
    if !cuts.is_empty() {
        h.raw("<ul class=\"parts\">");
        for c in cuts {
            h.raw("<li>")
                .text(c.path)
                .raw(": patch shortened (")
                .text(&c.words())
                .raw(")</li>");
        }
        h.raw("</ul>");
    }
    panel_meta(h, e, order);
    skipped_table(h, "Skipped", &e.skipped);
    for n in [&e.skipped_hint, &e.query_note].into_iter().flatten() {
        h.raw("<p class=\"meta note\">").text(n).raw("</p>");
    }
    h.raw("</section>");
}

/// The completeness facts of one tool answer on a page that makes several
/// calls (design §15.4): the directory page's listing, README and ref
/// list.
#[derive(Debug, Clone, Copy)]
pub struct Part<'a> {
    /// What the part is, for a person ("the README").
    pub label: &'static str,
    /// The answer's `complete`.
    pub complete: bool,
    /// Its truncation reason.
    pub truncation: Option<&'a Truncation>,
    /// Its `skipped[]`.
    pub skipped: &'a [Skip],
}

/// The [`Part`] of an envelope.
pub fn part<'a, T>(label: &'static str, e: &'a Envelope<T>) -> Part<'a> {
    Part {
        label,
        complete: e.complete,
        truncation: e.truncation_reason.as_ref(),
        skipped: &e.skipped,
    }
}

/// Why an answer is incomplete, in a few words: `permissions stale`, else
/// its truncation's every cut, else its first shortfall named in words (D37; an
/// informational entry never heads an incomplete answer), else "see
/// skipped entries".
pub fn incomplete_label(p: &Part<'_>) -> String {
    if p.skipped.iter().any(|s| s.reason == "perm_stale") && p.truncation.is_none() {
        return "permissions stale".into();
    }
    if let Some(t) = p.truncation {
        return std::iter::once(&t.kind)
            .chain(&t.also)
            .map(String::as_str)
            .collect::<Vec<_>>()
            .join(" + ");
    }
    // An absence answer short only of refs that cannot be named (R121)
    // names that reason when no other shortfall heads it.
    p.skipped
        .iter()
        .filter(|s| !crate::meta::is_informational(&s.reason))
        .find_map(|s| reason_label(&s.reason))
        .or_else(|| {
            p.skipped
                .iter()
                .filter(|s| crate::meta::ABSENCE_SHORTFALL_REASONS.contains(&s.reason.as_str()))
                .find_map(|s| reason_label(&s.reason))
        })
        .unwrap_or("see skipped entries")
        .to_string()
}

/// The order, index-lag, permission and budget lines of the panel. A
/// ranked answer (ranking design §8.5) names the profile and the weight
/// table that ordered it ("ranked (strict, weights r2)"), and
/// when it is not the exact best k says that a larger k can change it
/// (doubling k is prefix-stable only when exact); the stop and the tool's
/// hint are in the line above. No score exists to show.
fn panel_meta<T>(h: &mut Html, e: &Envelope<T>, order: bool) {
    let stale = e.skipped.iter().any(|s| s.reason == "perm_stale");
    h.raw("<p class=\"meta\">");
    match (&e.rank, order) {
        (_, false) => {}
        (Some(r), true) => {
            h.raw(if e.exact_topk {
                "best k files, ranked ("
            } else {
                "not the exact best k, ranked ("
            })
            .raw(r.profile.as_str())
            .raw(", weights ")
            .text(&r.version)
            .raw(if e.exact_topk {
                ") · "
            } else {
                "): a larger k can change these · "
            });
        }
        (None, true) if e.exact_topk => {
            h.raw("first k files in ")
                .raw(e.order.as_str())
                .raw(" order · ");
        }
        (None, true) => {
            h.raw("not the exact first k (")
                .raw(e.order.as_str())
                .raw(" order) · ");
        }
    }
    h.raw("index lag: ");
    match e.index_lag_s {
        Some(n) => {
            h.num(n).raw(" s");
        }
        None => {
            h.raw("unknown");
        }
    }
    h.raw("</p>");
    if stale {
        h.raw("<p class=\"warn banner\" role=\"alert\">");
    } else {
        h.raw("<p class=\"meta\">");
    }
    h.raw("permissions: ")
        .text(&e.perm_source)
        .raw(", as of ")
        .text(&e.perm_as_of)
        .raw(" (")
        .num(e.perm_staleness_s)
        .raw(" s)");
    if stale {
        h.raw(" · <strong>stale</strong>");
    }
    h.raw("</p>");
    // A non-default `--budget-profile` (D81): the budgets that answered
    // are not the deployment's usual ones.
    if let Some(b) = e.budget_profile {
        h.raw("<p class=\"meta\">budget: ")
            .raw(b.as_str())
            .raw("</p>");
    }
    // History answers only (S3; `history_free` keeps them off every other
    // page): coverage per repo and the answer's facts.
    for c in e.history.iter().flatten() {
        h.raw("<p class=\"meta\">history: walked ")
            .num(c.commits_walked);
        if let Some(total) = c.commits_in_scope {
            h.raw(" of ").num(total);
        }
        h.raw(" commits in ").text(&c.repo);
        if c.commits_in_scope.is_none() {
            h.raw(" (total unavailable)");
        }
        h.raw("</p>");
    }
    if let Some(m) = &e.meta {
        h.raw("<p class=\"meta\">merges: ")
            .text(&m.merges)
            .raw("</p>");
    }
}

/// The skipped table, captioned `caption (n)`; nothing when empty.
fn skipped_table(h: &mut Html, caption: &str, skipped: &[Skip]) {
    if skipped.is_empty() {
        return;
    }
    h.raw("<table class=\"skipped\"><caption>")
        .text(caption)
        .raw(" (")
        .num(skipped.len() as u64)
        .raw(")</caption><thead><tr><th scope=\"col\">reason</th><th scope=\"col\">repo</th><th scope=\"col\">ref</th><th scope=\"col\">count</th><th scope=\"col\">next step</th></tr></thead><tbody>");
    for s in skipped {
        h.raw("<tr><td>");
        if let Some(l) = reason_label(&s.reason) {
            h.raw(l).raw(" (");
        }
        h.text(&s.reason);
        if reason_label(&s.reason).is_some() {
            h.raw(")");
        }
        h.raw("</td><td>")
            .text(s.scope.repo.as_deref().unwrap_or(""))
            .raw("</td><td>")
            .text(s.scope.ref_name.as_deref().unwrap_or(""))
            .raw("</td><td>");
        if let Some(n) = s.count {
            h.num(n);
        }
        h.raw("</td><td>");
        // A history walk's stop (S3): only history answers carry it.
        if let Some(t) = s.walked_until {
            h.raw("walked back to ").text(&utc(t)).raw(" · ");
        }
        // A history walk's skip names no parameter (an empty `param`):
        // only there is the "param: " prefix dropped; every other skip
        // renders as before S3, an empty param included.
        if s.walked_until.is_none() || !s.suggested.param.is_empty() {
            h.text(&s.suggested.param).raw(": ");
        }
        h.text(&s.suggested.hint).raw("</td></tr>");
    }
    h.raw("</tbody></table>");
}

/// The browse pages' panel (design §15.7): one line when every part is
/// complete, with the details behind a native `<details>`; open, naming
/// each incomplete part, whenever one is not. `main` is the page's own
/// answer; `extra` the other calls it made (README, ref list).
pub fn browse_panel<T>(h: &mut Html, main: &Envelope<T>, shown: &str, extra: &[Part<'_>]) {
    browse_panel_as(h, main, part("", main), shown, extra);
}

/// The [`Part`] of a page the person can page through (design §15.3):
/// the answer as if its `cap` cut were not there, because the page's Next
/// link continues exactly where the tool stopped. Every other shortfall
/// (a D37 entry, a stale permission) keeps it incomplete.
pub fn paged_part<'a, T>(e: &'a Envelope<T>) -> Part<'a> {
    let cap_only = e
        .truncation_reason
        .as_ref()
        .is_some_and(|t| t.kind == "cap");
    if !cap_only {
        return part("", e);
    }
    Part {
        label: "",
        complete: !e
            .skipped
            .iter()
            .any(|s| !crate::meta::is_informational(&s.reason)),
        truncation: None,
        skipped: &e.skipped,
    }
}

/// [`browse_panel`] with the main answer's [`Part`] given.
pub fn browse_panel_as<T>(
    h: &mut Html,
    main: &Envelope<T>,
    main_part: Part<'_>,
    shown: &str,
    extra: &[Part<'_>],
) {
    let parts: Vec<Part<'_>> = std::iter::once(main_part)
        .chain(extra.iter().copied())
        .collect();
    let short: Vec<&Part<'_>> = parts.iter().filter(|p| !p.complete).collect();
    let stale = parts
        .iter()
        .any(|p| p.skipped.iter().any(|s| s.reason == "perm_stale"));
    if short.is_empty() && !stale {
        h.raw("<details class=\"honesty\"><summary><span class=\"ok\"><strong>Complete</strong></span> · ")
            .text(shown)
            .raw("</summary>");
    } else {
        h.raw("<details class=\"honesty\" open><summary><span class=\"warn\" role=\"status\"><strong>Incomplete: ");
        match short.first() {
            Some(p) if p.label.is_empty() => {
                h.text(&incomplete_label(p));
            }
            Some(p) => {
                h.text(p.label).raw(" ").text(&incomplete_label(p));
            }
            None => {
                h.raw("permissions stale");
            }
        }
        h.raw("</strong></span> · ").text(shown).raw("</summary>");
        if !short.is_empty() {
            h.raw("<ul class=\"parts\">");
            for p in &short {
                h.raw("<li>")
                    .text(if p.label.is_empty() {
                        "this list"
                    } else {
                        p.label
                    })
                    .raw(": incomplete (")
                    .text(&incomplete_label(p))
                    .raw(")");
                if let Some(x) = p.truncation.and_then(|t| t.hint.as_ref()) {
                    h.raw(" · <span class=\"hint\">").text(x).raw("</span>");
                }
                h.raw("</li>");
            }
            h.raw("</ul>");
        }
    }
    panel_meta(h, main, false);
    for p in &parts {
        let cap = if p.label.is_empty() {
            "Skipped".to_string()
        } else {
            format!("Skipped: {}", p.label)
        };
        skipped_table(h, &cap, p.skipped);
    }
    if let Some(n) = &main.skipped_hint {
        h.raw("<p class=\"meta note\">").text(n).raw("</p>");
    }
    h.raw("</details>");
    // In the open: the panel is folded when the answer is complete, and the
    // note is why a complete answer may be empty.
    if let Some(n) = &main.query_note {
        h.raw("<p class=\"meta note\">").text(n).raw("</p>");
    }
}

/// The error block of an answer that could not be read at all.
pub const INTERNAL: &str = "<section class=\"error\" role=\"alert\"><h2>Internal error</h2>\
                            <p class=\"meta\">error code <code>internal</code></p></section>";

/// A heading for a tool error code: a function of the code alone, so an
/// invisible repo and a nonexistent one still read the same. Unknown
/// codes get a neutral heading; the code itself is shown under it.
pub fn error_heading(code: &str) -> &'static str {
    match code {
        "invalid_repo" => "Invalid repository name",
        "invalid_ref" => "Invalid ref name",
        "invalid_commit" => "Invalid commit",
        "invalid_path" => "Invalid path",
        "invalid_glob" => "Invalid glob",
        "invalid_query" => "Invalid query",
        "invalid_argument" => "Invalid request",
        "unknown_repo" => "Repository not found",
        "unknown_ref" => "Ref not found",
        "ambiguous_ref" => "Ambiguous ref",
        "unknown_commit" => "Commit not found",
        "unknown_path" => "Path not found",
        "snapshot_expired" => "Snapshot expired",
        "not_implemented" => "Not available",
        "regex_too_complex" => "Regular expression too complex",
        "unsupported_regex" => "Unsupported regular expression",
        "unsupported_query" => "Unsupported query",
        "use_batch" => "Too large for an interactive search",
        "cancelled" => "Cancelled",
        "not_text" => "Not a text file",
        "not_a_file" => "Not a file",
        "not_a_directory" => "Not a directory",
        "unknown_tool" => "Unknown tool",
        "internal" => "Internal error",
        "not_ready" => "Not ready yet",
        "ref_not_indexed" => "Ref not indexed",
        "overloaded" => "Too many requests at once",
        _ => "Request refused",
    }
}

/// Render a tool error: a heading from the code, the code, detail and
/// hint, escaped.
pub fn error_block(h: &mut Html, e: &ToolErr) {
    h.raw("<section class=\"error\" role=\"alert\"><h2>")
        .raw(error_heading(&e.code))
        .raw("</h2><p class=\"meta\">error code <code>")
        .text(&e.code)
        .raw("</code></p>");
    if let Some(r) = &e.reason {
        h.raw("<p>reason: ").text(r).raw("</p>");
    }
    if let Some(d) = &e.detail {
        h.raw("<p>").text(d).raw("</p>");
    }
    if let Some(x) = &e.hint {
        h.raw("<p class=\"hint\">").text(x).raw("</p>");
    }
    h.raw("</section>");
}

/// What a person is told for a tool error code on the browse and file
/// pages (design §15.7): a function of the code alone, so an unreadable
/// thing and a nonexistent one still read the same.
pub fn person_message(code: &str) -> &'static str {
    match code {
        "invalid_argument" => {
            "This address is missing something, or has a value that cannot be used."
        }
        "invalid_repo" => "That repository name is not valid.",
        "invalid_ref" => "That branch or tag name is not valid.",
        "invalid_path" => {
            "That path is not valid. Paths start at the repository root and use single \
             slashes, without “.” or “..” segments."
        }
        "invalid_commit" => "That commit id is not valid.",
        "unknown_repo" => "There is no repository by that name that you can read.",
        "unknown_ref" => "This repository has no branch or tag by that name that you can read.",
        "ambiguous_ref" => "That name is both a branch and a tag. Pick one from the list.",
        "unknown_path" => "Nothing exists at that path in this version of the repository.",
        "not_a_directory" => "This path is a file, not a directory.",
        "not_a_file" => "This path is a directory, not a file.",
        "not_text" => "This file is not text, so it cannot be shown here.",
        "ref_not_indexed" => "This is not indexed yet, so it cannot be shown.",
        "snapshot_expired" => {
            "The page was built from an index that has since been replaced. Reload it."
        }
        "cancelled" => "The request was cancelled.",
        "not_ready" => "The server is not ready yet. Try again shortly.",
        "overloaded" => {
            "You already have as many requests running as you may at once, or the server has no \
             room for another large answer now. Try again when one has finished."
        }
        _ => "The request could not be answered.",
    }
}

/// A tool error on the browse and file pages (design §15.7): a heading and
/// a sentence for a person, the tool's own words where they carry a
/// repository's state (`ref_not_indexed`, `unknown_repo`), and the code,
/// detail and hint as technical details in small print.
pub fn person_error(h: &mut Html, e: &ToolErr) {
    person_error_as(h, e, person_message(&e.code));
}

/// [`person_error`] with the page's own sentence for the code (the
/// history pages' `snapshot_expired`, whose next step is not a reload).
pub fn person_error_as(h: &mut Html, e: &ToolErr, message: &'static str) {
    h.raw("<section class=\"error\" role=\"alert\"><h2>")
        .raw(error_heading(&e.code))
        .raw("</h2><p>")
        .raw(message)
        .raw("</p>");
    let state = matches!(e.code.as_str(), "ref_not_indexed" | "unknown_repo");
    if state && let Some(d) = &e.detail {
        h.raw("<p>").text(d).raw("</p>");
    }
    h.raw("<details class=\"tech\"><summary>Technical details</summary><p class=\"meta\">error code <code>")
        .text(&e.code)
        .raw("</code></p>");
    if let Some(r) = &e.reason {
        h.raw("<p class=\"meta\">reason: ").text(r).raw("</p>");
    }
    if let Some(d) = &e.detail {
        h.raw("<p class=\"meta\">").text(d).raw("</p>");
    }
    if let Some(x) = &e.hint {
        h.raw("<p class=\"meta\">").text(x).raw("</p>");
    }
    h.raw("</details></section>");
}

#[cfg(test)]
mod tests {
    use super::*;

    fn skip(reason: &str) -> Skip {
        Skip {
            reason: reason.into(),
            scope: Scope {
                repo: Some("h/a".into()),
                ref_name: None,
            },
            count: Some(3),
            walked_until: None,
            suggested: Suggested {
                param: "refs".into(),
                hint: "h".into(),
            },
        }
    }

    /// The label names every cut the envelope names.
    #[test]
    fn a_label_names_every_cut() {
        let label = |v: serde_json::Value| {
            let t: Truncation = serde_json::from_value(v).unwrap();
            incomplete_label(&Part {
                label: "",
                complete: false,
                truncation: Some(&t),
                skipped: &[],
            })
        };
        let one = serde_json::json!({"kind": "cap", "hint": "h"});
        assert_eq!(label(one), "cap");
        let two = serde_json::json!({"kind": "budget", "hint": "h", "also": ["k_limit", "cap"]});
        assert_eq!(label(two), "budget + k_limit + cap");
    }

    /// R121 review LOW 1: an absence answer that is incomplete only because
    /// of `refs_unnameable` names that reason, not "see skipped entries".
    /// A real shortfall still heads the label.
    #[test]
    fn an_absence_short_of_unnameable_refs_names_the_reason() {
        let only = [skip("refs_unnameable")];
        let p = Part {
            label: "",
            complete: false,
            truncation: None,
            skipped: &only,
        };
        assert_eq!(
            incomplete_label(&p),
            "branches or tags that cannot be named"
        );
        let both = [skip("refs_unnameable"), skip("sync_error")];
        let p = Part {
            label: "",
            complete: false,
            truncation: None,
            skipped: &both,
        };
        assert_eq!(incomplete_label(&p), "fetch from the code host failing");
    }
}
