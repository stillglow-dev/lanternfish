//! Response metadata (design §7.1): `skipped[]` entries, truncation reasons
//! and the envelope every tool response carries.
//!
//! Everything here is built **after ACL**: a [`Skipped`] entry names only
//! objects in the principal's view or strings the caller supplied, and the
//! envelope's `generation` is the view generation (§7.2), never the
//! internal one.

pub use lanternfish_core::time::rfc3339;
use std::borrow::Cow;
use std::collections::BTreeMap;
use std::fmt::Write as _;

use serde::Serialize;

use crate::visibility::PermSource;
use crate::web::html::is_placeholder;

/// Most `skipped[]` entries in one response; the rest are summarized in one
/// final `overflow` entry (design §7.1).
pub const MAX_SKIPPED: usize = 50;

/// What a `skipped[]` entry is about. Names only visible objects or the
/// caller's own strings.
#[derive(Debug, Clone, Default, PartialEq, Eq, PartialOrd, Ord, Serialize)]
pub struct SkipScope {
    /// A visible repo id, or the caller's repo argument.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub repo: Option<String>,
    /// A visible full ref name, or the caller's ref argument or pattern.
    #[serde(rename = "ref", skip_serializing_if = "Option::is_none")]
    pub ref_name: Option<String>,
}

/// The concrete next call a `skipped[]` entry suggests.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize)]
pub struct Suggested {
    /// The parameter to change (`scope`, `refs`, `k`, `query`, ...).
    pub param: &'static str,
    /// What to do with it.
    pub hint: String,
}

/// One `skipped[]` entry (design §7.1).
///
/// Reasons used so far: `unknown_ref` (also an unknown repo, with no ref),
/// `budget`, and the proposed additive `no_visible_default` (§3.3) and
/// `overflow` (the summary entry past [`MAX_SKIPPED`]). Synced views add
/// `perm_stale`, `sync_error` (TM-G8), `ref_not_indexed` (TM-G10: a
/// visible ref or repo that is synced but not served, with a `ref` scope
/// or a repo-only one) and `index_stale` (index-lag port A3: a visible
/// repo whose host check is overdue or that is quarantined); each makes
/// the result incomplete.
///
/// Alt backends only (`--backend zoekt`, design `alt-backends.md` §4.4):
/// `not_indexed` (searchable files the backend did not index) and
/// `backend_error` (the backend reported an error for the ref); both make
/// the result incomplete with `truncation_reason: budget`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Skipped {
    /// Stable reason code.
    pub reason: &'static str,
    /// What was skipped. Empty for scope-less entries.
    #[serde(skip_serializing_if = "SkipScope::is_empty")]
    pub scope: SkipScope,
    /// How many files (for `budget`) or entries (for `overflow`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub count: Option<u64>,
    /// Committer time of the last fully walked commit in an unfinished history run.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub walked_until: Option<i64>,
    /// The next call to make.
    pub suggested: Suggested,
}

impl SkipScope {
    fn is_empty(&self) -> bool {
        self.repo.is_none() && self.ref_name.is_none()
    }
}

impl Skipped {
    /// An entry without a count.
    pub fn new(reason: &'static str, scope: SkipScope, param: &'static str, hint: String) -> Self {
        Skipped {
            walked_until: None,
            reason,
            scope,
            count: None,
            suggested: Suggested { param, hint },
        }
    }
}

/// Reasons of path-only entries: files whose content is never searched
/// (D2, D16, D42). They do not make a result incomplete.
pub const PATH_ONLY_REASONS: [&str; 8] = [
    "file_too_large",
    "excluded_by_config",
    "binary",
    "lfs_pointer",
    "symlink",
    "submodule",
    "unsupported_mode",
    "unclassified",
];

/// Is `reason` a path-only reason?
pub fn is_path_only(reason: &str) -> bool {
    PATH_ONLY_REASONS.contains(&reason)
}

pub(crate) fn behind_hint(day: Option<std::time::SystemTime>) -> String {
    let mut hint = "this repository is behind its code host".to_string();
    if let Some(time) = day {
        let formatted = rfc3339(time);
        if let Some((date, _)) = formatted.split_once('T') {
            hint.push_str(&format!(" (last confirmed on {date} UTC)"));
        }
    }
    hint
}

/// The one `perm_stale` entry of a view (design `e2e.md` §4.4): an empty
/// scope, the host count and the hint, `param: "scope"` (`suggested`
/// always names a real parameter). When only time clears it (the
/// principal's permissions are not yet probed, R124 operator UX P12) the
/// hint ends with "retry later", as `index_stale` and the repo-level
/// `ref_not_indexed` say it (review round 1 L1); `wait_only` itself is
/// never serialized.
pub fn perm_stale_entry(d: &crate::visibility::PermStale) -> Skipped {
    Skipped {
        walked_until: None,
        reason: "perm_stale",
        scope: SkipScope::default(),
        count: Some(d.hosts),
        suggested: Suggested {
            param: "scope",
            hint: if d.wait_only {
                format!("{}; retry later", d.hint)
            } else {
                d.hint.clone()
            },
        },
    }
}

/// The one `setup_skipped` entry of a view (R175): like `perm_stale`, an
/// empty scope and a count, `param: "scope"`. It names no directory: the
/// setup that skipped them lists each with its reason.
pub fn setup_skipped_entry(n: u64) -> Skipped {
    Skipped {
        walked_until: None,
        reason: "setup_skipped",
        scope: SkipScope::default(),
        count: Some(n),
        suggested: Suggested {
            param: "scope",
            hint: format!(
                "the setup that configured this server skipped {n} repositories or directories \
                 that may hold repositories, so nothing in them is searched; the quick start \
                 lists each with its reason and remedy (quickstart.sh status)"
            ),
        },
    }
}

/// `entries` plus the view's disclosures that bear on this request (D37:
/// scoped to the query).
///
/// - The host-level `perm_stale` (design `e2e.md` §4.4): one entry with
///   an empty scope covering every host, so the aggregation below can
///   never merge two hosts' hints into one. It stays view-wide: it is a
///   fact of a host, the server does not know which host a repo is on,
///   and a repo that resolves can still miss a `Classes` unit D4 dropped.
/// - Repo-level entries (`sync_error`, `index_stale`, `repo_held`) only
///   for repos within the request's scope ([`crate::core::Ctx::in_scope`]):
///   a shortfall outside the query's scope cannot affect it. The scope
///   holds only repos this principal can read, so whether a hidden repo
///   would fall in it never matters.
pub fn with_view_disclosures(mut entries: Vec<Skipped>, ctx: &crate::core::Ctx) -> Vec<Skipped> {
    let view = ctx.view();
    if let Some(d) = view.perm_stale() {
        entries.push(perm_stale_entry(d));
    }
    // R175: view-wide, like `perm_stale`: a skipped directory may hold
    // anything the query asks for.
    if let Some(n) = view.setup_skipped() {
        entries.push(setup_skipped_entry(n));
    }
    // TM-G8: a visible repo whose latest fetch failed the object checks
    // serves older content (security-gaps §3.4). Names the repo only.
    for e in view.sync_errors().iter().filter(|e| ctx.in_scope(&e.repo)) {
        entries.push(Skipped {
            walked_until: None,
            reason: "sync_error",
            scope: SkipScope {
                repo: Some(e.repo.clone()),
                ref_name: None,
            },
            count: None,
            suggested: Suggested {
                param: "scope",
                hint: format!(
                    "the host's latest objects failed integrity checks; serving content synced \
                     before {}",
                    rfc3339(e.since)
                ),
            },
        });
    }
    // Index-lag port A3: a visible repo whose last check of the host is
    // overdue, or that is quarantined, may trail the host by an unknown
    // amount. Names the repo only; never the cause text.
    for e in view.stale_repos().iter().filter(|e| ctx.in_scope(&e.repo)) {
        let hint = match e.why {
            crate::visibility::StaleWhy::NeverChecked => {
                "lanternfish has not checked this repository on its code host since its store \
                 was created; serving an older index; retry later"
                    .to_string()
            }
            crate::visibility::StaleWhy::Overdue => behind_hint(e.checked_at),
        };
        entries.push(Skipped {
            walked_until: None,
            reason: "index_stale",
            scope: SkipScope {
                repo: Some(e.repo.clone()),
                ref_name: None,
            },
            count: None,
            suggested: Suggested {
                param: "scope",
                hint,
            },
        });
    }
    // D37: repos lanternfish holds, served or not, in this scope.
    if let Some(p) = view.pending() {
        for (repo, day) in p.behind_repos.iter().filter(|(r, _)| ctx.in_scope(r)) {
            entries.push(Skipped::new(
                "index_stale",
                SkipScope {
                    repo: Some(repo.clone()),
                    ref_name: None,
                },
                "scope",
                behind_hint(*day),
            ));
        }
        for (repo, h) in p.held_repos.iter().filter(|(r, _)| ctx.in_scope(r)) {
            entries.push(crate::core::held_skip(repo, h));
        }
        for (repo, w) in p.unavailable_repos.iter().filter(|(r, _)| ctx.in_scope(r)) {
            entries.push(crate::core::unavailable_skip(repo, *w));
        }
        // D37: refs of this answer served past the bound behind the store.
        for (repo, refs) in &p.ref_stale {
            // Held for good or for long: the hold says what helps.
            let over = p
                .held_repos
                .get(repo)
                .is_some_and(|h| h.why == crate::visibility::HeldWhy::IndexLimit);
            let then = if over {
                "the repository is held"
            } else {
                "retry later"
            };
            for (name, age) in refs.iter().filter(|(n, _)| ctx.ref_in_scope(repo, n)) {
                entries.push(Skipped::new(
                    "ref_stale",
                    SkipScope {
                        repo: Some(repo.clone()),
                        ref_name: Some(name.clone()),
                    },
                    "refs",
                    if *age == u64::MAX {
                        format!(
                            "served behind what lanternfish fetched (a newer commit, or the ref's \
                             deletion): when that was fetched is not known (not recorded, or stamped \
                             ahead of this server's clock), so it counts as past the {} s bound; \
                             {then}",
                            p.lag_bound_s
                        )
                    } else {
                        format!(
                            "served behind what lanternfish fetched (a newer commit, or the ref's \
                             deletion): that was fetched {age} s ago, past the {} s bound; {then}",
                            p.lag_bound_s
                        )
                    },
                ));
            }
        }
    }
    entries
}

/// Reasons that name a state without making the answer short (D37): the
/// code host itself serves nothing of the repo either (`repo_unavailable`),
/// or names refs in a form no git client can use either
/// (`refs_unnameable`, R117: a standing state of the code host).
pub fn is_informational(reason: &str) -> bool {
    matches!(reason, "repo_unavailable" | "refs_unnameable")
}

/// Informational reasons that are a shortfall of an absence answer (R121,
/// design decision on R117 review M1): refs in scope that were never
/// searched, so "nothing found" under a ref glob is not definite. Only
/// [`Ctx::scope_where`](crate::core::Ctx::scope_where) under a glob (and
/// `list_refs`) adds one, for a visible repo only.
pub const ABSENCE_SHORTFALL_REASONS: [&str; 1] = ["refs_unnameable"];

/// Does `entries` make an answer that found nothing short (R121)? An
/// answer that found something keeps those entries informational.
pub fn absence_shortfall(entries: &[Skipped], absent: bool) -> bool {
    absent
        && entries
            .iter()
            .any(|e| ABSENCE_SHORTFALL_REASONS.contains(&e.reason))
}

/// The reasons [`finish_skipped`] keeps last when it cuts the list: the
/// path-only and informational ones, except those that can make an
/// absence answer short ([`ABSENCE_SHORTFALL_REASONS`]), which are kept
/// with the shortfalls so an overflow never hides the reason.
pub fn is_kept_last(reason: &str) -> bool {
    is_path_only(reason)
        || (is_informational(reason) && !ABSENCE_SHORTFALL_REASONS.contains(&reason))
}

/// Reasons that are a shortfall of what the principal can see: any one of
/// them makes a response `complete: false` (`perm_stale`, `sync_error`,
/// `ref_not_indexed`, `index_stale`; security-gaps §5.1, index-lag port
/// A3). `unknown_ref` too (R122, absence audit A3): a repo or ref the
/// caller named that no visible repo has, hidden or absent alike, so the
/// answer is not "searched everything, found nothing" (as `/api/search`'s
/// 422). Checked before [`finish_skipped`] caps the list, so an overflow
/// cannot hide one.
pub fn has_view_shortfall(entries: &[Skipped]) -> bool {
    entries.iter().any(|e| {
        matches!(
            e.reason,
            "perm_stale"
                | "setup_skipped"
                | "sync_error"
                | "ref_not_indexed"
                | "index_stale"
                | "repo_held"
                | "ref_stale"
                | "unknown_ref"
        )
    })
}

/// Aggregate entries per `(reason, repo, ref)` (summing counts; the first
/// suggestion wins), sort canonically by `(repo, ref, reason)`, and cap the
/// list at [`MAX_SKIPPED`] with one final `overflow` entry carrying the
/// number of entries left out.
pub fn finish_skipped(entries: Vec<Skipped>) -> Vec<Skipped> {
    let mut agg: BTreeMap<(SkipScope, &'static str), Skipped> = BTreeMap::new();
    for e in entries {
        match agg.get_mut(&(e.scope.clone(), e.reason)) {
            Some(have) => {
                have.walked_until = have.walked_until.or(e.walked_until);
                have.count = match (have.count, e.count) {
                    (None, None) => None,
                    (a, b) => Some(a.unwrap_or(0) + b.unwrap_or(0)),
                };
            }
            None => {
                agg.insert((e.scope.clone(), e.reason), e);
            }
        }
    }
    let mut v: Vec<Skipped> = agg.into_values().collect();
    if v.len() > MAX_SKIPPED {
        let rest = (v.len() - (MAX_SKIPPED - 1)) as u64;
        // Three classes, kept in this order: shortfalls (budget,
        // unknown_ref, `refs_unnameable`, which can make an absence answer
        // short, R121, …), then the caller's own `repo_cap` bound, then the
        // kept-last ones ([`is_kept_last`]: path-only entries, which only
        // describe files that were never searchable, and informational
        // ones, D37). The overflow must
        // never hide what was not searched: it hides a shortfall only
        // behind 49 others (R92 review HIGH 1, where `repo_cap` entries
        // could push a shortfall out).
        let class = |e: &Skipped| {
            if e.reason == "repo_cap" {
                1
            } else if is_kept_last(e.reason) {
                2
            } else {
                0
            }
        };
        // Stable: canonical order within a class.
        v.sort_by_key(class);
        v.truncate(MAX_SKIPPED - 1);
        v.sort_by(|a, b| (&a.scope, a.reason).cmp(&(&b.scope, b.reason)));
        v.push(Skipped {
            walked_until: None,
            reason: "overflow",
            scope: SkipScope::default(),
            count: Some(rest),
            suggested: Suggested {
                param: "scope",
                hint: format!("{rest} more skipped entries; narrow the scope to see them"),
            },
        });
    }
    v
}

/// Why a result is incomplete. The declared order is the order of
/// [`TruncationReason::also`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Truncation {
    /// More than k groups matched; the first k in canonical order are
    /// returned.
    KLimit,
    /// A byte budget or the deadline stopped verification; `skipped[]` has
    /// one `budget` entry per `(repo, ref)` with unverified files.
    Budget,
    /// The response-size cap dropped trailing results.
    Cap,
    /// `per_repo_limit` dropped groups of some repos; `skipped[]` has a
    /// `repo_cap` entry per such repo. The `kind` only when nothing else
    /// applies: under a `k_limit`, `budget` or `cap` cut it is in `also`
    /// (the `repo_cap` entries stay).
    RepoCap,
}

/// `truncation_reason`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct TruncationReason {
    /// The reason.
    pub kind: Truncation,
    /// A concrete next step.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub hint: Option<String>,
    /// Every further cut that shortened the answer ([`Self::and`]), each
    /// once, never `kind`, in [`Truncation`]'s order: a `budget` answer
    /// whose rows `k` and the response caps then cut carries
    /// `["k_limit", "cap"]`. Absent when `kind` is the only cut.
    ///
    /// Three exceptions. A `search_code` page that ends on the caps and has a
    /// cursor, a `budget` page too, does not add that `k` would have ended it
    /// later: the cursor reaches the rows after both. A frozen evaluation
    /// arm names `kind` alone, on every tool, as when it was frozen
    /// ([`crate::core::Ctx::reason_as_served`]). And where the names would
    /// cost a fitted `search_code` page a row, they are left out, but never
    /// `cap`; where they would cost a text its end, the text alone leaves
    /// them out.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub also: Vec<Truncation>,
}

impl TruncationReason {
    /// A result cut for one reason.
    pub fn new(kind: Truncation, hint: impl Into<String>) -> Self {
        TruncationReason {
            kind,
            hint: Some(hint.into()),
            also: Vec::new(),
        }
    }

    /// Name `cut` too when it `applied`. Every tool that can be cut for
    /// more than one reason says so through here, so that no cut hides
    /// behind another. `applied` must come from what the caller can see,
    /// as `kind` does.
    pub fn and(mut self, cut: Truncation, applied: bool) -> Self {
        if applied && cut != self.kind && !self.also.contains(&cut) {
            self.also.push(cut);
            self.also.sort_unstable();
        }
        self
    }
}

/// Result order (design §5.3): `(repo, ref, path)` byte order.
pub const ORDER_CANONICAL: &str = "canonical";

/// Ranked result order (ranking design §4.6); the envelope then carries
/// `rank`.
pub const ORDER_RANK: &str = "rank";

/// The navigation tools' order: results grouped by role (`nav.rs`).
pub const ORDER_NAV_ROLE: &str = "nav_role";

/// The history tools' order (design history §3.1): committer time
/// descending, then commit id.
pub const ORDER_HISTORY: &str = "history";

/// Every `order` an answer can carry. The OpenAPI `ToolAnswer` schema's
/// enum is this list, and every emitter uses one of these constants
/// (pinned by `openapi::tests::the_order_enum_is_every_order_the_server_emits`).
pub const ORDERS: [&str; 4] = [ORDER_CANONICAL, ORDER_RANK, ORDER_NAV_ROLE, ORDER_HISTORY];

/// Is `c` escaped in a line of concise text: a character the web pages mark
/// ([`is_placeholder`]), or one of the two Unicode line breaks that are not
/// control characters (U+2028, U+2029)? As on the pages, a tab is not.
fn is_escaped(c: char) -> bool {
    is_placeholder(c) || matches!(c, '\u{2028}' | '\u{2029}')
}

fn escape_with(s: &str, esc: impl Fn(&mut String, u32)) -> Cow<'_, str> {
    if !s.chars().any(is_escaped) {
        return Cow::Borrowed(s);
    }
    let mut out = String::with_capacity(s.len() + 16);
    for c in s.chars() {
        if is_escaped(c) {
            esc(&mut out, c as u32);
        } else {
            out.push(c);
        }
    }
    Cow::Owned(out)
}

/// `s` as one printable line of concise text: each character [`is_escaped`]
/// names is written `U+XXXX`, as the web pages write it in plain text.
/// Everything else, and so every ordinary line, is unchanged; nothing is cut.
pub(crate) fn one_line(s: &str) -> Cow<'_, str> {
    escape_with(s, |out, c| {
        let _ = write!(out, "U+{c:04X}");
    })
}

/// [`one_line`] for a line of JSON, which a reader may send back: the same
/// characters as `\uXXXX`, so the text decodes to exactly the same value.
/// The serializer writes such a character only inside a string, and all of
/// them are in the BMP.
pub(crate) fn one_line_json(s: &str) -> Cow<'_, str> {
    escape_with(s, |out, c| {
        let _ = write!(out, "\\u{c:04x}");
    })
}

/// A concise text in the making. A line that holds names (paths, refs,
/// authors, titles) goes in through [`Lines::push`] and stays one printable
/// line; file content goes in as it is, behind a head of ours or as a block.
#[derive(Debug, Default)]
pub(crate) struct Lines(Vec<String>);

impl Lines {
    /// One line of ours, through [`one_line`].
    pub(crate) fn push(&mut self, line: String) {
        self.0.push(one_line(&line).into_owned());
    }

    /// [`Lines::push`] before the line at `at`.
    pub(crate) fn insert(&mut self, at: usize, line: String) {
        self.0.insert(at, one_line(&line).into_owned());
    }

    /// One line of file content after `head`, a line start of ours.
    pub(crate) fn quote(&mut self, head: &str, content: &str) {
        self.0.push(format!("{}{content}", one_line(head)));
    }

    /// A commit message, each line behind four spaces as `git log` shows it
    /// and through [`one_line`]. A line may end with CR LF; a CR anywhere
    /// else, like every other line break, is written out.
    pub(crate) fn message(&mut self, text: &str) {
        for line in text.strip_suffix('\n').unwrap_or(text).split('\n') {
            let line = line.strip_suffix('\r').unwrap_or(line);
            self.0.push(format!("    {}", one_line(line)));
        }
    }

    /// Text that has its own lines: a patch, or a text made elsewhere.
    pub(crate) fn block(&mut self, text: String) {
        self.0.push(text);
    }

    /// Whether nothing went in.
    pub(crate) fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    /// The text.
    pub(crate) fn join(&self) -> String {
        self.0.join("\n")
    }
}

/// How the lines of ours in a concise text start, where they do not start
/// with a name or a number. The text code writes each start with the
/// constant defined here, and [`leading_name`] reads the same list; a test
/// (`tools::tests::every_line_start_is_in_the_list`) holds that no line is
/// written with a start of its own.
pub(crate) mod starts {
    macro_rules! starts {
        ($($name:ident = $text:literal,)*) => {
            $(pub(crate) const $name: &str = $text;)*
            /// Every start.
            pub(crate) const ALL: &[&str] = &[$($name),*];
        };
    }
    starts! {
        AT_CURSOR = "cursor: ",
        AT_PAGE = "page: ",
        AT_HISTORY = "history: ",
        AT_COMPLETE = "complete: ",
        AT_SKIPPED = "skipped: ",
        AT_NOTE = "note: ",
        AT_INDEX_LAG = "index lag: ",
        AT_SNAPSHOT = "snapshot: ",
        AT_CUT = "… ",
        AT_NO_RESULTS = "(no results)",
        AT_GAP = "--",
        AT_NEXT_OFFSET = "next_offset: ",
        AT_NEXT_AFTER = "next_after: ",
        AT_BLOB = "blob ",
        AT_ROW = "  ",
        AT_DIAGNOSTICS = "diagnostics: ",
        AT_NO_PUBLICATION = "no publication: ",
        AT_FORK_CLUSTER = "fork cluster: ",
        AT_COPY = "copy: ",
        AT_DEPTH = "depth ",
        AT_OTHER_SCOPES = "only through other scopes ",
        AT_MODULE = "module ",
        AT_VERSIONS = "versions: ",
        AT_UNRESOLVED = "unresolved ",
        AT_SECTION = "-- ",
        AT_SWEPT = "swept: ",
        AT_ALSO = "ALSO ",
        AT_NEW = "NEW ",
        AT_OMITTED = "(",
        AT_HISTORY_OF = "history of ",
        AT_BLAME_OF = "blame of ",
        AT_COMMITS_OF = "commits of ",
        AT_COMMIT = "commit ",
        AT_AUTHOR = "author ",
        AT_NO_PATCH = "(no patch: ",
        AT_FIRST_PAGE = "(message on the first page)",
        AT_MORE = "more: ",
        AT_FILES = "files: ",
        AT_EDGES = "dependency edges not searched: ",
        AT_IMPORTS = "imports of ",
        AT_CLAIM = "[",
        AT_WITHIN = "within ",
        AT_UNKNOWN = "? unknown ",
    }
}

/// Is `c` a character that shows nothing and that [`one_line`] leaves as it
/// is: a default-ignorable character of Unicode (U+200C, U+200D, U+00AD,
/// U+FEFF, the variation selectors and others) or an interlinear annotation
/// mark, but none that [`is_escaped`] names? `s\u{200D}napshot` looks like
/// `snapshot`.
fn is_unseen(c: char) -> bool {
    let ignorable = matches!(c,
        '\u{AD}' | '\u{34F}' | '\u{61C}' | '\u{115F}'..='\u{1160}' | '\u{17B4}'..='\u{17B5}'
        | '\u{180B}'..='\u{180F}' | '\u{200B}'..='\u{200F}' | '\u{202A}'..='\u{202E}'
        | '\u{2060}'..='\u{206F}' | '\u{3164}' | '\u{FE00}'..='\u{FE0F}' | '\u{FEFF}'
        | '\u{FFA0}' | '\u{FFF0}'..='\u{FFF8}' | '\u{1BCA0}'..='\u{1BCA3}'
        | '\u{1D173}'..='\u{1D17A}' | '\u{E0000}'..='\u{E0FFF}');
    (ignorable || matches!(c, '\u{FFF9}'..='\u{FFFB}')) && !is_escaped(c)
}

/// Is `c` a character that no name an answer echoes may hold: one that
/// shows nothing or changes how the text around it is laid out? What
/// [`is_unseen`] and [`is_escaped`] name, and the rest of Unicode's format
/// characters (category Cf), which mark numbers and groups of signs.
pub(crate) fn is_format(c: char) -> bool {
    is_unseen(c)
        || is_escaped(c)
        || matches!(c,
            '\u{600}'..='\u{605}' | '\u{6DD}' | '\u{70F}' | '\u{890}'..='\u{891}' | '\u{8E2}'
            | '\u{110BD}' | '\u{110CD}' | '\u{13430}'..='\u{1343F}')
}

/// Would a line that starts with `name` read as a line of ours: as one of
/// [`starts`], as a numbered search to run, as a row (`repo@ref:`), or as
/// part of the row above (an indent)? A start that is a plain word counts
/// only before a `: ` further on, so that a file `NEW features.md` does not.
/// The start has to be the same byte for byte: `Snapshot: x` is no start.
/// `name` is compared as a reader sees it, without what [`is_unseen`] names.
fn reads_as_ours(name: &str) -> bool {
    let seen: Cow<'_, str> = if name.chars().any(is_unseen) {
        name.chars().filter(|c| !is_unseen(*c)).collect()
    } else {
        Cow::Borrowed(name)
    };
    let name = seen.as_ref();
    let start = |s: &str| {
        let Some(head) = s.strip_suffix(' ') else {
            return name == s;
        };
        let word = head.starts_with(char::is_alphanumeric) && !head.ends_with(':');
        name.starts_with(s) && (!word || name.contains(": "))
    };
    let after_number = name.trim_start_matches(|c: char| c.is_ascii_digit());
    let search = after_number.len() < name.len()
        && [". search_code ", ". lf_deps_"]
            .iter()
            .any(|s| after_number.starts_with(s));
    // A `:` after the first `@` that has something before it.
    let row = name
        .strip_prefix('@')
        .unwrap_or(name)
        .split_once('@')
        .is_some_and(|(_, after)| after.contains(':'));
    name.starts_with(char::is_whitespace) || search || row || starts::ALL.iter().any(|s| start(s))
}

/// A name from a repository that starts a line; `then` is what the line has
/// directly after it. A name that would read as a line of ours, alone or
/// with `then`, has its first character, seen or not, written as
/// [`one_line`] writes a character; every other name is unchanged.
pub(crate) fn leading_name<'a>(name: &'a str, then: &str) -> Cow<'a, str> {
    match name.chars().next() {
        Some(c) if reads_as_ours(name) || reads_as_ours(&format!("{name}{then}")) => {
            Cow::Owned(format!("U+{:04X}{}", c as u32, &name[c.len_utf8()..]))
        }
        _ => Cow::Borrowed(name),
    }
}

/// The lines of a concise text, each through [`one_line`].
pub(crate) fn join_lines(lines: &[String]) -> String {
    let lines: Vec<Cow<'_, str>> = lines.iter().map(|l| one_line(l)).collect();
    lines.join("\n")
}

/// What a concise text says of a row or file with `text_lossy`: search
/// compares bytes, so the text as shown is not what the file holds.
pub const LOSSY_NOTE: &str = "bytes that are not valid UTF-8 are shown as U+FFFD; a search for the \
     copied text does not find them";

/// [`LOSSY_NOTE`] where every row has a line of its own.
pub const LOSSY_MARK: &str = " (bytes not valid UTF-8 are shown as U+FFFD)";

/// `query_note` of a query that holds U+FFFD.
pub(crate) const QUERY_NOTE: &str = "the query holds U+FFFD, the character that stands in shown text for a \
     byte that is not valid UTF-8; this search was for the character itself. For copied text, \
     search for the part before or after it";

/// The `query_note` of an answer to a query that is, or holds, `text`. The
/// answer is still complete: every file that holds the character itself
/// was searched for, which is what the query asks.
pub fn query_note(text: &str) -> Option<&'static str> {
    text.contains(char::REPLACEMENT_CHARACTER)
        .then_some(QUERY_NOTE)
}

/// What a `query_note` adds to an answer: its key and text as JSON. The
/// tools count it against their size limits like a row.
pub(crate) fn note_bytes(note: Option<&str>) -> usize {
    note.map_or(0, |n| n.len() + r#","query_note":"""#.len())
}

/// [`query_note`] of every string value in `v`.
pub fn query_note_in(v: &serde_json::Value) -> Option<&'static str> {
    use serde_json::Value;
    match v {
        Value::String(s) => query_note(s),
        Value::Array(a) => a.iter().find_map(query_note_in),
        Value::Object(o) => o.values().find_map(query_note_in),
        _ => None,
    }
}

/// The envelope every tool response carries (design §7.1).
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Envelope<T: Serialize> {
    /// No shortfall of any kind.
    pub complete: bool,
    /// Why not complete (`null` when complete).
    pub truncation_reason: Option<TruncationReason>,
    /// The results are exactly the first k groups in `order`.
    pub exact_topk: bool,
    /// `canonical` or `rank`.
    pub order: &'static str,
    /// The profile and weight version of a ranked answer (ranking design
    /// §4.6). Present only when `order` is `rank`, so every canonical
    /// answer is byte-identical to one from before ranking existed.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub rank: Option<crate::rank::RankInfo>,
    /// The server's `--budget-profile` when it is not the default (`eval`
    /// or `parity`; D81), so an evaluation pool can tell which budgets
    /// answered. Absent under the default, so every default answer is
    /// byte-identical to one from before profiles were named.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub budget_profile: Option<&'static str>,
    /// The view generation (§7.2).
    pub generation: String,
    /// The snapshot lease token (§7.3).
    pub snapshot: String,
    /// Seconds the served generation trails the latest synced ref state of
    /// the repos in scope (TM-G10; measured from when the sync role
    /// observed the change); `0` = caught up, `null` = not tracked
    /// (static permissions).
    pub index_lag_s: Option<u64>,
    /// When permissions were last known good (RFC 3339, UTC).
    pub perm_as_of: String,
    /// Seconds since `perm_as_of` that matter (0 for static permissions).
    pub perm_staleness_s: u64,
    /// Where permissions came from.
    pub perm_source: PermSource,
    /// What was not searched, and why.
    pub skipped: Vec<Skipped>,
    /// A note on what `skipped[]` does not list (`search_code` without a
    /// path predicate: path-only files are not enumerated). A rule on the
    /// request, never on what exists.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub skipped_hint: Option<String>,
    /// A note on the query as written ([`query_note`]). A rule on the
    /// request, never on what exists.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub query_note: Option<&'static str>,
    /// How many repositories the call was over: visible ones that pass its
    /// `scope.repos` and `repo:` ([`crate::core::Ctx::scope_repos`]). Only
    /// where the grouped text says it (`search_code` and `glob` on the lean
    /// arm, [`crate::lean_text`]); absent everywhere else, so every other
    /// answer is byte-identical.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub scope_repos: Option<u64>,
    /// `search_code`, and the lean arm's `glob` (their `results` is an
    /// array): rows of the same answer on the earlier pages, present on a
    /// page reached with a cursor. Absent everywhere else, so every other
    /// answer is byte-identical.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub before: Option<u64>,
    /// `search_code`, and the lean arm's `glob`: pass as `cursor` for the
    /// next page; absent on the last page and where cursors are not offered.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cursor: Option<String>,
    /// The tool's results.
    pub results: T,
}

impl<T: Serialize> Envelope<T> {
    /// R121: an answer that found nothing (`absent`: no rows, on no page
    /// so far, or an absence verdict) under a ref glob whose scope holds
    /// refs that cannot be named is not complete; the `refs_unnameable`
    /// entry, with its count, is the reason. One that found something
    /// keeps the entry informational (R117). The entry is only ever of a
    /// visible repo, so this tells nothing of a hidden one.
    pub fn absence(&mut self, absent: bool) {
        if absence_shortfall(&self.skipped, absent) {
            self.complete = false;
        }
    }

    /// The envelope of a request's `ctx` (generation, token, permissions),
    /// with `skipped` aggregated by [`finish_skipped`]. `exact_topk` is
    /// true iff there is no truncation other than `k_limit`.
    pub fn of(
        ctx: &crate::core::Ctx,
        complete: bool,
        truncation_reason: Option<TruncationReason>,
        skipped: Vec<Skipped>,
        results: T,
    ) -> Self {
        Self::of_uncapped(ctx, complete, truncation_reason, skipped, results).0
    }

    /// [`Self::of`], and the exact list [`finish_skipped`] capped into
    /// `skipped` (the entries plus the view's disclosures): what an
    /// `overflow` entry hides is that list minus what is shown (R130
    /// review HIGH 1).
    pub fn of_uncapped(
        ctx: &crate::core::Ctx,
        complete: bool,
        truncation_reason: Option<TruncationReason>,
        skipped: Vec<Skipped>,
        results: T,
    ) -> (Self, Vec<Skipped>) {
        if let Ok(v) = serde_json::to_value(&results) {
            ctx.widen_scope_to_answer(&v);
        }
        let skipped = with_view_disclosures(skipped, ctx);
        let uncapped = skipped.clone();
        let env = Envelope {
            // A host-level under-grant (`perm_stale`) is a shortfall: the
            // response may hold less than the principal is entitled to. So
            // is an in-scope repo's `sync_error` (TM-G8), `index_stale` or
            // `repo_held`, and an in-scope ref that is not indexed yet
            // (TM-G10) or stale past the bound (D37).
            complete: complete && !has_view_shortfall(&skipped),
            exact_topk: truncation_reason
                .as_ref()
                .is_none_or(|t| t.kind == Truncation::KLimit),
            truncation_reason: ctx.reason_as_served(truncation_reason),
            order: ORDER_CANONICAL,
            rank: None,
            budget_profile: ctx.budget_profile(),
            generation: ctx.generation().to_string(),
            snapshot: ctx.snapshot_token().to_string(),
            index_lag_s: ctx.index_lag_s(),
            perm_as_of: rfc3339(ctx.perm_as_of()),
            perm_staleness_s: ctx.view().perm_staleness_s(),
            perm_source: ctx.view().perm_source(),
            skipped: finish_skipped(skipped),
            skipped_hint: None,
            query_note: None,
            scope_repos: None,
            before: None,
            cursor: None,
            results,
        };
        (env, uncapped)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{Duration, UNIX_EPOCH};

    /// R124 operator UX P12: a principal whose permissions are not yet
    /// probed (just enrolled) is told to retry later, in the hint. Any
    /// other `perm_stale` keeps its hint.
    #[test]
    fn perm_stale_not_yet_probed_says_retry_later_in_the_hint() {
        // Review round 1 L1: `suggested.param` always names a real
        // parameter (`e2e.md` §7.1); only time clears "not yet probed", so
        // the hint says to retry later, as `index_stale` and the
        // repo-level `ref_not_indexed` do.
        let hint = "host gl: permissions not yet probed for this principal".to_string();
        let e = perm_stale_entry(&crate::visibility::PermStale {
            hosts: 1,
            hint: hint.clone(),
            wait_only: true,
        });
        assert_eq!(e.reason, "perm_stale");
        assert_eq!(e.suggested.param, "scope");
        assert_eq!(e.suggested.hint, format!("{hint}; retry later"));
        assert_eq!(e.count, Some(1));
        let e = perm_stale_entry(&crate::visibility::PermStale {
            hosts: 1,
            hint: "host gl: never synced".into(),
            wait_only: false,
        });
        assert_eq!(e.suggested.param, "scope");
        assert_eq!(e.suggested.hint, "host gl: never synced");
    }

    /// R121: an overflow cut never drops `refs_unnameable` (it can be the
    /// reason an absence answer is not complete): it is kept with the
    /// shortfalls, before path-only entries.
    #[test]
    fn overflow_keeps_refs_unnameable() {
        let mut v: Vec<Skipped> = (0..MAX_SKIPPED + 5)
            .map(|i| {
                Skipped::new(
                    "binary",
                    SkipScope {
                        repo: Some("h/a".into()),
                        ref_name: Some(format!("refs/heads/b{i:03}")),
                    },
                    "path",
                    "h".into(),
                )
            })
            .collect();
        v.push(crate::core::unnameable_skip("h/z", 4));
        let out = finish_skipped(v);
        assert_eq!(out.len(), MAX_SKIPPED);
        assert!(
            out.iter()
                .any(|s| s.reason == "refs_unnameable" && s.count == Some(4)),
            "{out:?}"
        );
        assert_eq!(out.last().map(|s| s.reason), Some("overflow"));
        assert!(!is_kept_last("refs_unnameable"));
        assert!(is_kept_last("binary") && is_kept_last("repo_unavailable"));
    }

    #[test]
    fn rfc3339_known_dates() {
        assert_eq!(rfc3339(UNIX_EPOCH), "1970-01-01T00:00:00Z");
        let t = UNIX_EPOCH + Duration::from_secs(951_782_400); // 2000-02-29
        assert_eq!(rfc3339(t), "2000-02-29T00:00:00Z");
        let t = UNIX_EPOCH + Duration::from_secs(1_795_948_245);
        assert_eq!(rfc3339(t), "2026-11-29T10:30:45Z");
        let t = UNIX_EPOCH + Duration::from_secs(4_107_542_399); // 2100-02-28 23:59:59
        assert_eq!(rfc3339(t), "2100-02-28T23:59:59Z");
    }

    fn sk(reason: &'static str, repo: &str, rf: Option<&str>, n: Option<u64>) -> Skipped {
        Skipped {
            walked_until: None,
            reason,
            scope: SkipScope {
                repo: Some(repo.into()),
                ref_name: rf.map(Into::into),
            },
            count: n,
            suggested: Suggested {
                param: "scope",
                hint: "h".into(),
            },
        }
    }

    #[test]
    fn skipped_aggregates_sorts_and_caps() {
        let v = finish_skipped(vec![
            sk("budget", "b", Some("refs/heads/main"), Some(2)),
            sk("unknown_ref", "a", None, None),
            sk("budget", "b", Some("refs/heads/main"), Some(3)),
        ]);
        assert_eq!(
            serde_json::to_string(&v).unwrap(),
            r#"[{"reason":"unknown_ref","scope":{"repo":"a"},"suggested":{"param":"scope","hint":"h"}},{"reason":"budget","scope":{"repo":"b","ref":"refs/heads/main"},"count":5,"suggested":{"param":"scope","hint":"h"}}]"#
        );
        let many: Vec<Skipped> = (0..60)
            .map(|i| sk("budget", &format!("r{i:02}"), None, Some(1)))
            .collect();
        let v = finish_skipped(many);
        assert_eq!(v.len(), MAX_SKIPPED);
        assert_eq!(v[48].scope.repo.as_deref(), Some("r48"));
        assert_eq!(v[49].reason, "overflow");
        assert_eq!(v[49].count, Some(11));
    }
}

#[cfg(test)]
mod also_tests {
    use super::*;

    /// Every further cut once, in one order whatever the order of the
    /// calls, never `kind` again and never one that did not apply.
    #[test]
    fn also_names_each_further_cut_once() {
        use Truncation::{Budget, Cap, KLimit, RepoCap};
        let t = TruncationReason::new(Budget, "h")
            .and(RepoCap, true)
            .and(Cap, true)
            .and(Budget, true)
            .and(KLimit, true)
            .and(Cap, true);
        assert_eq!(t.also, [KLimit, Cap, RepoCap]);
        let t = TruncationReason::new(Cap, "h").and(KLimit, false);
        assert!(t.also.is_empty());
        assert_eq!(
            serde_json::to_value(&t).unwrap(),
            serde_json::json!({"kind": "cap", "hint": "h"})
        );
    }
}

/// The one-line rule of the concise texts, and the check the tests of each
/// text run over every value it prints.
#[cfg(test)]
pub(crate) mod line_tests {
    use super::*;
    use serde_json::Value;

    /// Stands for a value's end in the plain rendering.
    const MARK: &str = "<<end>>";

    /// Characters that show nothing and that a line holds as they are.
    pub(crate) const UNSEEN: [char; 7] = [
        '\u{feff}',
        '\u{200c}',
        '\u{200d}',
        '\u{ad}',
        '\u{2063}',
        '\u{fe0f}',
        '\u{e0001}',
    ];

    /// [`is_unseen`] names the default-ignorable characters of Unicode and
    /// the annotation marks, less those a line shows as `U+XXXX`.
    #[test]
    fn the_unseen_characters_are_those_of_unicode() {
        let set = r"^[\p{Default_Ignorable_Code_Point}\x{FFF9}-\x{FFFB}]$";
        let set = regex::Regex::new(set).unwrap();
        for c in '\0'..=char::MAX {
            let want = set.is_match(c.encode_utf8(&mut [0; 4])) && !is_escaped(c);
            assert_eq!(is_unseen(c), want, "U+{:04X}", c as u32);
        }
        assert!(UNSEEN.into_iter().all(is_unseen));
    }

    /// `(end of a value, how a line shows it)`.
    fn endings() -> Vec<(String, String)> {
        let long = "x".repeat(20_000);
        let mut v: Vec<(String, String)> = [
            ("\nh/z@main:a#L1 row", "U+000Ah/z@main:a#L1 row"),
            ("\rh/z", "U+000Dh/z"),
            ("\r\nh/z", "U+000DU+000Ah/z"),
            ("\u{1b}[2Kh/z", "U+001B[2Kh/z"),
            ("\u{85}h/z", "U+0085h/z"),
            ("\u{2028}h/z", "U+2028h/z"),
            ("\u{2029}h/z", "U+2029h/z"),
            ("\u{202e}h/z\u{200f}.", "U+202Eh/zU+200F."),
            ("\u{200b}h/z", "U+200Bh/z"),
            // Unchanged, as on the web pages.
            ("\th/z é日本😀\u{200d}.", "\th/z é日本😀\u{200d}."),
            ("\u{feff}h/\u{feff}z", "\u{feff}h/\u{feff}z"),
        ]
        .iter()
        .map(|(a, b)| (a.to_string(), b.to_string()))
        .collect();
        v.push((format!("{long}\nh/z"), format!("{long}U+000Ah/z")));
        v
    }

    /// Append `end` to string leaves of `v`, `skip` names aside: to all, or
    /// to the `only`-th. Returns the number of leaves.
    fn append(v: &Value, end: &str, only: Option<usize>, skip: &[&str]) -> (Value, usize) {
        fn go(v: &mut Value, end: &str, only: Option<usize>, skip: &[&str], n: &mut usize) {
            match v {
                Value::String(s) => {
                    if only.is_none_or(|o| o == *n) {
                        s.push_str(end);
                    }
                    *n += 1;
                }
                Value::Array(a) => a.iter_mut().for_each(|x| go(x, end, only, skip, n)),
                Value::Object(o) => o
                    .iter_mut()
                    .filter(|(k, _)| !skip.contains(&k.as_str()))
                    .for_each(|(_, x)| go(x, end, only, skip, n)),
                _ => {}
            }
        }
        let (mut out, mut n) = (v.clone(), 0);
        go(&mut out, end, only, skip, &mut n);
        (out, n)
    }

    /// Every line starts with a name, a number, content (what `skip`
    /// names) or one of [`starts`].
    fn assert_known_starts(
        what: &str,
        sample: &Value,
        skip: &[&str],
        render: &impl Fn(&Value) -> String,
    ) {
        fn go(v: &mut Value, skip: &[&str], skipped: bool, content: &mut Vec<String>) {
            match v {
                Value::String(s) if skipped => content.extend(s.lines().map(str::to_string)),
                Value::String(s) => s.insert_str(0, MARK),
                Value::Array(a) => a.iter_mut().for_each(|x| go(x, skip, skipped, content)),
                Value::Object(o) => o.iter_mut().for_each(|(k, x)| {
                    go(x, skip, skipped || skip.contains(&k.as_str()), content);
                }),
                _ => {}
            }
        }
        let (mut v, mut content) = (sample.clone(), Vec::new());
        go(&mut v, skip, false, &mut content);
        for l in render(&v).lines().filter(|l| !l.is_empty()) {
            let known = l.starts_with(MARK)
                || l.starts_with(|c: char| c.is_ascii_digit())
                || content
                    .iter()
                    .any(|c| !c.is_empty() && l.starts_with(c.as_str()))
                || starts::ALL.iter().any(|s| l.starts_with(s));
            assert!(known, "{what}: a line start that is not in the list: {l:?}");
        }
    }

    /// Every string of `sample` (but those named in `skip`) is printed by
    /// `render`, and whatever it ends with, `render` prints the same lines
    /// with that end written as the rule says.
    pub(crate) fn assert_one_line_each(
        what: &str,
        sample: &Value,
        skip: &[&str],
        render: impl Fn(&Value) -> String,
    ) {
        assert_one_line_each_led(what, sample, skip, &[], render);
    }

    /// [`assert_one_line_each`] of a text where the values `leading`, names
    /// from a repository, start a line of their own ([`leading_name`]). An
    /// end that makes such a name read as a row (`repo@ref:`) has the name's
    /// first character written out too, and no other line changes for it.
    pub(crate) fn assert_one_line_each_led(
        what: &str,
        sample: &Value,
        skip: &[&str],
        leading: &[&str],
        render: impl Fn(&Value) -> String,
    ) {
        let (plain, n) = append(sample, MARK, None, skip);
        assert!(n > 0, "{what}");
        for i in 0..n {
            let t = render(&append(sample, MARK, Some(i), skip).0);
            assert!(t.contains(MARK), "{what}: string {i} is not printed:\n{t}");
        }
        assert_known_starts(what, sample, skip, &render);
        let plain = render(&plain);
        let leads = |l: &str| {
            leading
                .iter()
                .any(|n| l.strip_prefix(n).is_some_and(|l| l.starts_with(MARK)))
        };
        let led = plain.lines().filter(|l| leads(l)).count();
        assert_eq!(led, leading.len(), "{what}: lines that start with a name");
        for (end, shown) in endings() {
            let got = render(&append(sample, &end, None, skip).0);
            let at: String = end.chars().take(4).collect();
            assert_eq!(
                got.lines().count(),
                plain.lines().count(),
                "{what}: lines with {at:?}"
            );
            let as_row = end.contains("@main:");
            let want: Vec<String> = plain
                .split('\n')
                .map(|l| {
                    let mut want = l.replace(MARK, &shown);
                    if as_row && leads(l) {
                        let first = want.remove(0);
                        want.insert_str(0, &format!("U+{:04X}", first as u32));
                    }
                    want
                })
                .collect();
            assert!(got == want.join("\n"), "{what}: text with {at:?}");
        }
    }

    #[test]
    fn a_line_shows_marked_characters_and_nothing_else_changes() {
        for (end, shown) in endings() {
            assert_eq!(one_line(&end), shown);
        }
        assert_eq!(one_line_json("\u{202e}a\u{1b}"), r"\u202ea\u001b");
        for s in ["", "h/a@main:go.mod#L3 go:x/y \t→ v1.2.0", "U+000A \\n"] {
            assert!(matches!(one_line(s), Cow::Borrowed(t) if t == s));
            assert!(matches!(one_line_json(s), Cow::Borrowed(t) if t == s));
        }
        // Every character the pages mark, and the two line separators.
        for c in ('\0'..=char::MAX).filter(|c| is_placeholder(*c)) {
            assert_eq!(one_line(&c.to_string()), format!("U+{:04X}", c as u32));
            assert!(c as u32 <= 0xFFFF, "one_line_json needs the BMP");
        }
    }
}
