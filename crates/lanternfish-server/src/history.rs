//! The history tools (design `history.md` §7.3, slice S2): `file_history`,
//! `blame` and `line_history`, served on the default arm when
//! [`crate::toolset::Toolset::with_history`] is on (`[history] enabled`),
//! over [`lanternfish_core::git::history::HistoryWalker`].
//!
//! Every walk starts from one visible ref's pinned commit (H1): the tool
//! resolves `ref` against the caller's view of the pinned snapshot, and the
//! walker reads nothing but that id's ancestry. `ref` may also be a full
//! commit id (S4): it is usable only when the walker proves it a commit
//! (never peeled) reachable from one of the repo's visible tips, with the
//! same spawns whatever the id; anything else is the one [`unusable`]
//! refusal, so an unusable id and an absent one cannot differ (H3).
//!
//! **One walker per call.** A [`HistoryWalker`] caches its mirror probe
//! (bare, not shallow, no `include` config) and binds the reachable sets
//! it hands out to itself; both are sound only for the call that made it.
//! [`walker`] builds a fresh one every time, and no walker is kept in
//! [`Core`] or anywhere else.
//!
//! **Errors name nothing** (H9). A [`HistoryError`] maps to fixed text:
//! `Transient` (a mirror replaced or gone mid-call, a killed git) is
//! `snapshot_expired`, never "repo not found"; `Unavailable` (a shallow or
//! damaged mirror, unparseable output) is a `history_unavailable` skip with
//! no rows and `complete: false`; `Deadline` and `OutputCap` are a
//! `budget` skip with no rows; `Invalid` is `invalid_argument`; `Refused`
//! (a guard tripped: a bug) is `internal`. Git's stderr is never read into
//! an answer or the operator log.
//!
//! **Cursors** (H8): a page's resume record holds the digest of the repo's
//! visible tip set ((repo, commit) pairs of the caller's visible refs in
//! the pinned snapshot), the number of rows already served and the last
//! row's commit. Any difference on resume, a moved, added or revoked
//! visible ref, or a walk that no longer has the same row there, is
//! `snapshot_expired` with one fixed text. A hidden ref is not in the set,
//! so moving one changes nothing. Paged file history stores the ordered keys
//! in a private spill and checks their mirror identity before reading a page.
//!
//! **Identities** (H5): with `show_emails = false` every email is the
//! empty string, a name holding an at sign is `(redacted)`, and subjects
//! are taken from the trailer-redacted message.

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use lanternfish_core::git::history::{
    CommitMeta, HistoryError, HistoryWalker, Ident, Limits, MergeSides, Oid, SpawnHook,
    redact_ident, redact_message, subject_of,
};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::canon;
use crate::core::{Core, Ctx, RepoHandle, looks_like_commit};
use crate::error::{ErrorCode, ToolError};
use crate::meta::starts::*;
use crate::meta::{
    Envelope, Lines, ORDER_HISTORY, SkipScope, Skipped, Truncation, TruncationReason,
};
use crate::principal::Principal;
use crate::search_code::{Format, cut_path};
use crate::visibility::RefHandle;

/// `file_history`.
pub const FILE_HISTORY: &str = "file_history";
/// `blame`.
pub const BLAME: &str = "blame";
/// `line_history`.
pub const LINE_HISTORY: &str = "line_history";

mod commits;
pub(crate) mod spill;
/// Default byte capacity of history spill storage.
pub const DEFAULT_SPILL_MAX_BYTES: u64 = spill::MAX_BYTES;
/// Default number of open spill chains.
pub const DEFAULT_SPILL_MAX_CHAINS: u32 = spill::MAX_CHAINS;
pub(crate) mod search;

/// The check the server applies to its spill directory before every spill
/// (private: a directory, no group or other permission bits, not a link),
/// for `check-config` and `run` (review C-L2). An absent directory passes:
/// the server creates it with mode 0700.
pub fn check_spill_dir(dir: &std::path::Path) -> std::io::Result<()> {
    match spill::check_directory(dir) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        other => other,
    }
}
pub(crate) use commits::list_commits_with_cancel;
pub use commits::{
    CONTENT_SEARCH_OFF, LIST_COMMITS, LIST_WALK_COMMITS, ListCommitsArgs, ListCommitsResults,
    ListRow, MESSAGE_CUT_HINT, MESSAGE_FIT_HINT, MESSAGE_MAX_BYTES, PARENTS_MAX, READ_COMMIT,
    ReadCommitArgs, list_commits, parse_date, read_commit,
};

/// The history tools, in `tools/list` order (appended after every other
/// tool, never in [`crate::tools::TOOL_NAMES`]).
pub const TOOL_NAMES: [&str; 5] = [FILE_HISTORY, BLAME, LINE_HISTORY, LIST_COMMITS, READ_COMMIT];

/// Rows per page by default.
pub const DEFAULT_K: u64 = 50;
/// Most rows per page.
pub const MAX_K: u64 = 200;
/// History chain inactivity and absolute age defaults (design history §3.4).
pub const DEFAULT_CURSOR_IDLE_S: u32 = 3600;
/// Absolute age from the first page (design history §3.4).
pub const DEFAULT_CURSOR_ABS_S: u32 = 21600;
/// Default `blame_max_lines` [T] (design history §11).
pub const DEFAULT_BLAME_MAX_LINES: u32 = 500;
/// Default bound on one git command's output [T].
pub const DEFAULT_MAX_OUTPUT_BYTES: u64 = 64 << 20;
/// Deadline of an interactive history call when the server sets none.
const INTERACTIVE_WALL: Duration = Duration::from_secs(10);
/// Deadline of a batch history call when the server sets none.
const BATCH_WALL: Duration = Duration::from_secs(100);
/// Bytes kept free for a cursor on a page that may carry one.
const CURSOR_RESERVE: usize = 160;
/// How much of the commits' own data (parents, identities, message) a
/// `read_commit` or `blame` answer carries besides `response_bytes`. Only
/// what is over it counts against the changed files or the lines, so
/// ordinary commits leave those as they are.
const COMMIT_ALLOWANCE: usize = 16 << 10;
/// The least one [`RangeView`] takes in an answer: its JSON with
/// one-digit numbers, and the comma after it.
const RANGE_MIN_BYTES: usize = r#"{"old_start":0,"old_len":0,"new_start":0,"new_len":0},"#.len();
/// How a hint of a page that has a cursor ends.
const MORE_COMMITS: &str = "more commits: pass results.cursor as cursor for the next page";

/// The server instructions' history paragraph (appended when on).
pub const INSTRUCTIONS: &str = "History (on this server):
- file_history lists the commits that changed a path on a ref's history, newest first \
(committer time); merges have no diff and are not listed. Follow results.cursor for more.
- blame shows, per line of a file at a ref, the commit that last changed it (a bounded \
number of lines per call, 500 by default: pass start_line and end_line).
- line_history lists the commits that changed a range of lines, with the line ranges \
before and after each change (no patch text; a merge is listed without ranges).
- list_commits lists the commits on a ref's history, newest first (merges included), \
filtered by author, before/after (ISO dates) and path.
- read_commit shows one commit's metadata and its changes against its first parent \
(a root commit against the empty tree), with patches when patch is true.
- ref also takes a full commit id reachable from a visible ref.
- search_code with syntax zoekt and type:commit searches visible commit metadata. Filter by \
author, before or after. Follow cursor in the envelope for more.";

/// `[history]` (design history §11) as the server reads it.
#[derive(Clone)]
pub struct HistoryConfig {
    /// `show_emails` (LD-H1, H5). Default true.
    pub show_emails: bool,
    /// `blame_max_lines` [T]: most lines one `blame` call serves.
    pub blame_max_lines: u32,
    /// Maximum interval between pages in one history chain.
    pub cursor_max_age_idle: Duration,
    /// Maximum total age of a history chain from its first page.
    pub cursor_max_age_abs: Duration,
    /// Maximum total bytes in retained history runs on this server.
    pub spill_max_bytes: u64,
    /// Maximum simultaneous retained chains across principals.
    pub spill_max_chains: u32,
    /// Daemon's private spool directory. Standalone cores use OS temporary storage.
    pub spill_dir: Option<PathBuf>,
    /// Most stdout bytes of one git command (P21).
    pub max_output_bytes: u64,
    /// A test seam: the git binary (default: `git` on the hardened path).
    pub git: Option<PathBuf>,
    /// A test seam: sees every spawn's arguments and stdin (H1 tests).
    pub hook: Option<Arc<dyn SpawnHook>>,
}

impl Default for HistoryConfig {
    fn default() -> Self {
        HistoryConfig {
            show_emails: true,
            spill_max_bytes: DEFAULT_SPILL_MAX_BYTES,
            spill_max_chains: DEFAULT_SPILL_MAX_CHAINS,
            spill_dir: None,
            blame_max_lines: DEFAULT_BLAME_MAX_LINES,
            cursor_max_age_idle: Duration::from_secs(DEFAULT_CURSOR_IDLE_S.into()),
            cursor_max_age_abs: Duration::from_secs(DEFAULT_CURSOR_ABS_S.into()),
            max_output_bytes: DEFAULT_MAX_OUTPUT_BYTES,
            git: None,
            hook: None,
        }
    }
}

impl std::fmt::Debug for HistoryConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("HistoryConfig")
            .field("show_emails", &self.show_emails)
            .field("blame_max_lines", &self.blame_max_lines)
            .field("cursor_max_age_idle", &self.cursor_max_age_idle)
            .field("cursor_max_age_abs", &self.cursor_max_age_abs)
            .field("max_output_bytes", &self.max_output_bytes)
            .field("git", &self.git)
            .field("hook", &self.hook.is_some())
            .finish()
    }
}

// ------------------------------------------------------------------ args

/// `file_history` arguments.
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FileHistoryArgs {
    /// Repo id.
    pub repo: String,
    /// A ref of repo (absent: its default branch).
    #[serde(default, rename = "ref")]
    pub ref_name: Option<String>,
    /// A file or directory path.
    pub path: String,
    /// Rows per page (`null` is refused: a history answer is paged).
    #[serde(default, deserialize_with = "k_not_null")]
    pub k: Option<u64>,
    /// `results.cursor` of the previous page.
    #[serde(default)]
    pub cursor: Option<String>,
    /// Snapshot token.
    #[serde(default)]
    pub snapshot: Option<String>,
    /// `concise` or `detailed`.
    #[serde(default)]
    pub response_format: Option<Format>,
}

/// `blame` arguments.
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BlameArgs {
    /// Repo id.
    pub repo: String,
    /// A ref of repo (absent: its default branch).
    #[serde(default, rename = "ref")]
    pub ref_name: Option<String>,
    /// The file.
    pub path: String,
    /// First line, 1-based (default 1).
    #[serde(default)]
    pub start_line: Option<u64>,
    /// Last line, inclusive (default: as many as `blame_max_lines` allows).
    #[serde(default)]
    pub end_line: Option<u64>,
    /// Snapshot token.
    #[serde(default)]
    pub snapshot: Option<String>,
    /// `concise` or `detailed`.
    #[serde(default)]
    pub response_format: Option<Format>,
}

/// `line_history` arguments.
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LineHistoryArgs {
    /// Repo id.
    pub repo: String,
    /// A ref of repo (absent: its default branch).
    #[serde(default, rename = "ref")]
    pub ref_name: Option<String>,
    /// The file.
    pub path: String,
    /// First line, 1-based.
    pub start_line: u64,
    /// Last line, inclusive.
    pub end_line: u64,
    /// Rows per page (`null` is refused: a history answer is paged).
    #[serde(default, deserialize_with = "k_not_null")]
    pub k: Option<u64>,
    /// `results.cursor` of the previous page.
    #[serde(default)]
    pub cursor: Option<String>,
    /// Snapshot token.
    #[serde(default)]
    pub snapshot: Option<String>,
    /// `concise` or `detailed`.
    #[serde(default)]
    pub response_format: Option<Format>,
}

// --------------------------------------------------------------- results

/// An identity as served (H5 applied).
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Person {
    /// Name as recorded, or `(redacted)`.
    pub name: String,
    /// Email as recorded, or empty under `show_emails = false`.
    pub email: String,
    /// Seconds since the epoch.
    pub time: i64,
    /// Time zone as recorded.
    pub tz: String,
    /// The name or the email was cut at the line-byte budget. Absent
    /// when false.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub cut: bool,
}

/// One commit row.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct CommitRow {
    /// Full commit id.
    pub commit: String,
    /// Author.
    pub author: Person,
    /// Committer (its `time` orders the rows).
    pub committer: Person,
    /// The subject (first paragraph of the message, one line).
    pub subject: String,
    /// The subject was cut at the line-byte budget.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub subject_cut: bool,
}

/// A `file_history` page.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct FileHistoryResults {
    /// Repo id.
    pub repo: String,
    /// Full ref name.
    #[serde(rename = "ref")]
    pub ref_name: String,
    /// The path.
    pub path: String,
    /// The ref's pinned commit: the walk's tip.
    pub indexed_commit: String,
    /// Always `"no diff"`: merges are not in file history (I-M6).
    pub merges: &'static str,
    /// The commits, newest first.
    pub commits: Vec<CommitRow>,
    /// Rows served by earlier pages of this chain.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub before: Option<u64>,
    /// Pass as `cursor` for the next page.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cursor: Option<String>,
}

/// One blamed line.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct BlameRow {
    /// Line number at the ref.
    pub line: u64,
    /// The commit that last changed it.
    pub commit: String,
    /// Its line number in that commit's version.
    pub orig_line: u64,
    /// The file's path in that commit, when it differs (a rename).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub orig_path: Option<String>,
    /// `orig_path` was cut: it is longer than any path a call can name.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub orig_path_cut: bool,
    /// `orig_path` is not valid UTF-8, so it is not the path's own bytes;
    /// absent otherwise.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub orig_path_lossy: bool,
    /// The line's text at the ref (the bytes `read_file` serves).
    pub text: String,
    /// The text was cut at the line-byte budget.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub cut: bool,
    /// `text`, as shown, is not the file's own bytes
    /// ([`lanternfish_core::is_lossy`]); absent otherwise.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub text_lossy: bool,
}

/// A blamed commit.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct BlameCommitView {
    /// Author.
    pub author: Person,
    /// Committer.
    pub committer: Person,
    /// The subject.
    pub subject: String,
    /// A root commit (no parent).
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub boundary: bool,
    /// The parent and the path there, for a step further back.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub previous: Option<Previous>,
}

/// `previous` of a blamed commit.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Previous {
    /// The parent commit.
    pub commit: String,
    /// The path there.
    pub path: String,
    /// `path` was cut, as `orig_path` is.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub path_cut: bool,
    /// `path` is not valid UTF-8, so it is not the path's own bytes;
    /// absent otherwise.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub path_lossy: bool,
}

/// A `blame` answer.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct BlameResults {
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
    /// The lines, in order.
    pub lines: Vec<BlameRow>,
    /// Each commit a line names.
    pub commits: std::collections::BTreeMap<String, BlameCommitView>,
}

/// One changed line range (`@@ -a,b +c,d @@`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct RangeView {
    /// First old line.
    pub old_start: u32,
    /// Old line count.
    pub old_len: u32,
    /// First new line.
    pub new_start: u32,
    /// New line count.
    pub new_len: u32,
}

/// One `line_history` row.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct LineRow {
    /// The commit and its metadata.
    #[serde(flatten)]
    pub commit: CommitRow,
    /// The line ranges it changed; `null` when a side of the file in this
    /// commit is not searchable content (H4), or when they are more than
    /// one answer holds (`budget`), with `reason`.
    pub ranges: Option<Vec<RangeView>>,
    /// Why `ranges` is withheld (`binary`, `file_too_large`, `budget`, ...).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<&'static str>,
}

/// A `line_history` page.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct LineHistoryResults {
    /// Repo id.
    pub repo: String,
    /// Full ref name.
    #[serde(rename = "ref")]
    pub ref_name: String,
    /// The path.
    pub path: String,
    /// The ref's pinned commit.
    pub indexed_commit: String,
    /// First line of the range.
    pub start_line: u64,
    /// Last line of the range (clamped to the file).
    pub end_line: u64,
    /// Always `"no diff"` (I-M6).
    pub merges: &'static str,
    /// The commits, in git's `log -L` order.
    pub commits: Vec<LineRow>,
    /// Rows served by earlier pages of this chain.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub before: Option<u64>,
    /// Pass as `cursor` for the next page.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cursor: Option<String>,
}

/// A page's resume record (server-side, in the lease; never in the
/// cursor token).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct Resume {
    /// Digest of the repo's visible tip set when the chain began (H8).
    tips: String,
    /// Rows served so far.
    n: u64,
    /// The last served row's commit.
    last: String,
}

// ------------------------------------------------------------ helpers

/// The refusal of `k: null` (design history §3.3: a history answer is
/// always paged; the API LOW owned by S4).
pub const K_NULL: &str =
    "k: null is refused here: a history answer is always paged; give k or leave it out";

/// `k` that tells `null` from absent: absent is `None` (the default),
/// `null` is refused.
pub(crate) fn k_not_null<'de, D: serde::Deserializer<'de>>(d: D) -> Result<Option<u64>, D::Error> {
    match Option::<u64>::deserialize(d)? {
        Some(k) => Ok(Some(k)),
        None => Err(serde::de::Error::custom(K_NULL)),
    }
}

fn parse<T: DeserializeOwned>(args: &Value) -> Result<T, ToolError> {
    let v = match args {
        Value::Null => json!({}),
        v => v.clone(),
    };
    serde_json::from_value(v).map_err(|e| {
        ToolError::new(ErrorCode::InvalidArgument)
            .detail(e.to_string())
            .hint("see the tool's input schema")
    })
}

fn invalid(d: impl Into<String>) -> ToolError {
    ToolError::new(ErrorCode::InvalidArgument).detail(d)
}

/// The one refusal of a commit id that is not usable (H3): absent, hidden
/// (only hidden refs or a fork's shared objects reach it), an annotated
/// tag, a tree or a blob, an id of the wrong length for the repo, or one
/// whose ancestry check ran out of time. Fixed text: it does not echo the
/// id, so every such answer is the same bytes.
pub const UNUSABLE: &str = "no usable commit with this id in this repo";

/// The hint of [`UNUSABLE`].
pub const UNUSABLE_HINT: &str =
    "a commit must be a visible ref's tip or reachable from one; list_refs shows the refs";

/// The [`UNUSABLE`] refusal.
pub fn unusable() -> ToolError {
    ToolError::new(ErrorCode::UnknownCommit)
        .detail(UNUSABLE)
        .hint(UNUSABLE_HINT)
}

/// The one text of a chain that cannot continue (H8, §3.4): the visible
/// tips changed, the walk no longer has the same row where the page
/// starts, or the history cannot be read any more. Names no ref.
pub const CHAIN_ENDED: &str = "this history chain cannot be continued; start again without cursor";

/// The one text of a history read that failed for a passing reason.
pub const TRANSIENT: &str = "the history could not be read just now; retry without cursor";

/// The hint of a `history_unavailable` skip. Not "an operator matter":
/// content can cause it too (a row whose ancestry check fails or runs out
/// of time answers as an unusable id does, L-d), so it names no cause.
pub const UNAVAILABLE_HINT: &str =
    "the history for this path or range could not be verified or read";

/// The hint of a history `budget` skip.
pub const BUDGET_HINT: &str =
    "the history walk ran out of time or output; narrow path or the line range, or retry";

fn expired(detail: &'static str) -> ToolError {
    ToolError::new(ErrorCode::SnapshotExpired).detail(detail)
}

/// What a [`HistoryError`] becomes: an error, or a skip that empties the
/// answer.
enum Stop {
    Error(ToolError),
    Skip(&'static str, &'static str),
}

fn stop_of(e: HistoryError) -> Stop {
    match e {
        HistoryError::Transient => {
            crate::oplog::internal_cause(
                "history.walk",
                crate::oplog::Cause::kind("mirror_transient"),
            );
            Stop::Error(expired(TRANSIENT))
        }
        HistoryError::Unavailable | HistoryError::NotFound => {
            crate::oplog::internal_cause(
                "history.walk",
                crate::oplog::Cause::kind("history_unavailable"),
            );
            Stop::Skip("history_unavailable", UNAVAILABLE_HINT)
        }
        HistoryError::Deadline | HistoryError::OutputCap => Stop::Skip("budget", BUDGET_HINT),
        HistoryError::Invalid => Stop::Error(invalid("invalid history argument")),
        HistoryError::Refused => {
            Stop::Error(crate::oplog::internal_at("history.walk", "invariant"))
        }
    }
}

/// The class deadline: the server's wall budget, or 10 s / 100 s.
fn timeout(ctx: &Ctx, batch: bool) -> Duration {
    let b = ctx.budgets();
    if batch {
        b.wall_batch.unwrap_or(BATCH_WALL)
    } else {
        b.wall_interactive.unwrap_or(INTERACTIVE_WALL)
    }
}

/// A fresh walker for one call (see the module comment: never kept).
fn walker(core: &Core, ctx: &Ctx, rf: &RefHandle, batch: bool) -> Result<HistoryWalker, ToolError> {
    walker_at(core, ctx, ctx.history_mirror(rf)?, batch)
}

/// [`walker`] over a mirror path the ctx gave.
pub(crate) fn walker_at(
    core: &Core,
    ctx: &Ctx,
    mirror: PathBuf,
    batch: bool,
) -> Result<HistoryWalker, ToolError> {
    let cfg = core.history_config();
    let limits = Limits::new(timeout(ctx, batch), cfg.max_output_bytes);
    Ok(configured_walker(cfg, mirror, limits))
}

fn configured_walker(cfg: &HistoryConfig, mirror: PathBuf, limits: Limits) -> HistoryWalker {
    let mut w = HistoryWalker::new(mirror, limits);
    if let Some(g) = &cfg.git {
        w = w.with_git_binary(g);
    }
    if let Some(h) = &cfg.hook {
        w = w.with_hook(h.clone());
    }
    w
}

/// Where a history tool starts: a visible ref's pinned tip, or a commit
/// id the walker proved usable (S4).
pub(crate) enum At {
    /// A visible ref.
    Ref(RefHandle),
    /// A commit id in `ref`, proved by [`HistoryWalker::usable_commit`].
    Commit(lanternfish_core::git::history::Usable),
}

/// A resolved start: the repo, where the walk starts, the `ref` the
/// answer names (the full ref name, or the commit id as given, in
/// lowercase), the walk's first commit, and the call's one walker.
pub(crate) struct Start {
    pub repo: RepoHandle,
    pub at: At,
    pub repo_name: String,
    pub ref_out: String,
    pub tip: Oid,
    pub walker: HistoryWalker,
}

/// The pinned commits of the repo's visible refs, as ids (H1).
pub(crate) fn tip_ids(ctx: &Ctx, repo: &RepoHandle) -> Result<Vec<Oid>, ToolError> {
    ctx.history_tips(repo)
        .iter()
        .map(|t| Oid::parse(t))
        .collect::<Result<_, _>>()
        .map_err(|_| crate::oplog::internal_at("history.tip", "invariant"))
}

/// p5-server §4.3(b) for a commit id a caller gave (S4: `ref` of the S2
/// tools, `commit` of `read_commit`): one `cat-file --batch-check` (the
/// object must itself be a commit, never peeled) and one `merge-base
/// --is-ancestor` per visible tip of this repo in the pinned snapshot,
/// whatever the id (`HistoryWalker::usable`). An id that is absent,
/// hidden, a tag, tree or blob, of the wrong length for the repo, or
/// whose check passes the deadline, is the one [`unusable`] refusal (H3);
/// a vanished mirror is the fixed transient error. `id` is lowercased
/// first when it is spelled as a full hex id. A check that did not end is
/// therefore not told from an absent id: the operator guide says so.
pub(crate) fn prove(
    ctx: &Ctx,
    repo: &RepoHandle,
    w: &HistoryWalker,
    id: &str,
) -> Result<lanternfish_core::git::history::Usable, ToolError> {
    let tips = tip_ids(ctx, repo)?;
    let id = if looks_like_commit(id) {
        id.to_ascii_lowercase()
    } else {
        id.to_owned()
    };
    match w.usable_commit(&id, &tips) {
        Ok(Some(u)) => Ok(u),
        Err(HistoryError::Transient) => {
            crate::oplog::internal_cause(
                "history.usable",
                crate::oplog::Cause::kind("mirror_transient"),
            );
            Err(expired(TRANSIENT))
        }
        Err(HistoryError::Refused) => Err(crate::oplog::internal_at("history.usable", "invariant")),
        Ok(None)
        | Err(
            HistoryError::Deadline
            | HistoryError::OutputCap
            | HistoryError::Unavailable
            | HistoryError::Invalid
            | HistoryError::NotFound,
        ) => Err(unusable()),
    }
}

/// On a later page, an unusable commit ends the chain (H8, §3.4).
pub(crate) fn chain_end_on_resume(e: ToolError, resuming: bool) -> ToolError {
    if resuming && e.code == ErrorCode::UnknownCommit {
        expired(CHAIN_ENDED)
    } else {
        e
    }
}

/// Resolve `repo` and `ref`: a ref name against the caller's view of the
/// pinned snapshot, or a full commit id proved usable (H3). The repo
/// first, as every tool resolves it: a caller who sees none of its refs
/// gets the answer of a repo that does not exist, and no git runs.
/// `resuming`: a later page of a chain, where a commit id that no longer
/// proves usable (its objects pruned; a revocation is caught earlier by
/// the tip set) ends the chain with the one `snapshot_expired` text.
fn resolve(
    core: &Core,
    ctx: &Ctx,
    repo: &str,
    rf: Option<&str>,
    batch: bool,
    resuming: bool,
) -> Result<Start, ToolError> {
    let r = ctx.resolve_repo(repo)?;
    let repo_name = ctx.repo_name(&r).to_owned();
    if let Some(id) = rf.filter(|s| looks_like_commit(s)) {
        let w = walker_at(core, ctx, ctx.history_repo_mirror(&r)?, batch)?;
        let u = prove(ctx, &r, &w, id).map_err(|e| chain_end_on_resume(e, resuming))?;
        return Ok(Start {
            repo: r,
            repo_name,
            ref_out: u.id().as_str().to_owned(),
            tip: u.id().clone(),
            at: At::Commit(u),
            walker: w,
        });
    }
    let h = ctx.resolve_ref(&r, rf.unwrap_or("HEAD"))?;
    let w = walker(core, ctx, &h, batch)?;
    let tip = Oid::parse(ctx.indexed_commit(&h))
        .map_err(|_| crate::oplog::internal_at("history.tip", "invariant"))?;
    Ok(Start {
        repo: r,
        repo_name,
        ref_out: ctx.ref_name(&h).1.to_owned(),
        tip,
        at: At::Ref(h),
        walker: w,
    })
}

/// The content of `path` where `st` starts, judged as `read_file` judges
/// it (H4): through the ref's tree for a ref, through the mirror's bytes
/// and the rules for a commit id.
fn start_file(ctx: &Ctx, st: &Start, path: &str) -> Result<Vec<u8>, Stop> {
    match &st.at {
        At::Ref(rf) => {
            let item = ctx.item(rf, path).map_err(Stop::Error)?;
            let item = item.ok_or_else(|| {
                Stop::Error(
                    ToolError::new(ErrorCode::UnknownPath)
                        .detail(format!(
                            "no file {path:?} at {}@{}",
                            st.repo_name, st.ref_out
                        ))
                        .hint("glob or list_tree show the paths of this ref"),
                )
            })?;
            ctx.file_content(rf, &item).map_err(Stop::Error)
        }
        At::Commit(u) => {
            let entry = st
                .walker
                .entry_at(u.id(), path.as_bytes())
                .map_err(stop_of)?;
            ctx.history_commit_file(&st.repo, entry, path, &st.ref_out)
                .map_err(Stop::Error)
        }
    }
}

/// H8 on resume, before the ref is resolved and before any spawn: the
/// repo's visible tip set must be the chain's. A revoked or granted ref
/// is the one fixed `snapshot_expired`, never `unknown_ref`.
fn chain_ok(ctx: &Ctx, repo: &str, resume: Option<&Resume>) -> Result<(), ToolError> {
    let Some(r) = resume else { return Ok(()) };
    let h = ctx.resolve_repo(repo)?;
    if r.tips != tips_digest(ctx, &h) {
        return Err(expired(CHAIN_ENDED));
    }
    Ok(())
}

/// Digest of the visible tip set (H8), hex.
fn tips_digest(ctx: &Ctx, repo: &RepoHandle) -> String {
    let mut h = blake3::Hasher::new_derive_key("lanternfish-history-tips-v1");
    field(&mut h, ctx.repo_name(repo).as_bytes());
    for t in ctx.history_tips(repo) {
        field(&mut h, t.as_bytes());
    }
    h.finalize().to_hex().to_string()
}

fn field(h: &mut blake3::Hasher, b: &[u8]) {
    h.update(&(b.len() as u64).to_le_bytes());
    h.update(b);
}

fn opt_field(h: &mut blake3::Hasher, v: Option<&str>) {
    match v {
        Some(x) => {
            field(h, b"+");
            field(h, x.as_bytes());
        }
        None => field(h, b"-"),
    }
}

fn cut(s: &str, max: usize) -> (String, bool) {
    if s.len() <= max {
        return (s.to_string(), false);
    }
    let mut end = max;
    while !s.is_char_boundary(end) {
        end -= 1;
    }
    (s[..end].to_string(), true)
}

fn person(i: &Ident, show_emails: bool, max: usize) -> Person {
    let i = if show_emails {
        i.clone()
    } else {
        redact_ident(i)
    };
    let (name, name_cut) = cut(&i.name, max);
    let (email, email_cut) = cut(&i.email, max);
    let (tz, tz_cut) = cut(&i.tz, 16);
    Person {
        name,
        email,
        time: i.time,
        tz,
        cut: name_cut || email_cut || tz_cut,
    }
}

fn subject(message: &str, show_emails: bool, max: usize) -> (String, bool) {
    let s = if show_emails {
        subject_of(message)
    } else {
        subject_of(&redact_message(message))
    };
    cut(&s, max)
}

fn commit_row(id: &Oid, m: &CommitMeta, show_emails: bool, max: usize) -> CommitRow {
    let (subject, subject_cut) = subject(&m.message, show_emails, max);
    CommitRow {
        commit: id.as_str().to_owned(),
        author: person(&m.author, show_emails, max),
        committer: person(&m.committer, show_emails, max),
        subject,
        subject_cut,
    }
}

/// An earlier path of a file, cut at the longest path a call can name:
/// history can hold longer ones, and nothing else bounds them.
fn earlier_path(b: &[u8]) -> (String, bool) {
    let max = lanternfish_core::glob::MAX_PATH_LEN;
    if b.len() <= max {
        return (lossy(b), false);
    }
    // A character is at most four bytes, so this holds the whole prefix.
    (cut_path(&lossy(&b[..b.len().min(max + 4)])).0, true)
}

/// What `v` adds to a list in the answer: its JSON and a comma.
fn json_bytes<T: Serialize>(v: &T) -> usize {
    serde_json::to_vec(v).map_or(usize::MAX / 2, |v| v.len()) + 1
}

fn lossy(b: &[u8]) -> String {
    String::from_utf8_lossy(b).into_owned()
}

/// Begin a call, or resume a chain: the ctx, and the resume record.
fn begin(
    core: &Core,
    p: &Principal,
    tool: &'static str,
    cursor: Option<&str>,
    digest: &[u8; 32],
    snapshot: Option<&str>,
) -> Result<(Ctx, Option<Resume>), ToolError> {
    match cursor {
        Some(c) => {
            let (ctx, r) = core.begin_cursor(p, c, tool, digest, snapshot)?;
            let r: Resume = serde_json::from_str(&r).map_err(|_| ToolError::internal())?;
            Ok((ctx, Some(r)))
        }
        None => Ok((core.begin_history(p, snapshot)?, None)),
    }
}

fn check_k(k: Option<u64>) -> Result<u64, ToolError> {
    let k = k.unwrap_or(DEFAULT_K);
    if k == 0 || k > MAX_K {
        return Err(invalid(format!("k must be 1..={MAX_K}")));
    }
    Ok(k)
}

/// An answer with no rows: the walk stopped (`reason`), nothing served.
fn empty_answer<T: Serialize>(
    ctx: &Ctx,
    scope: (&str, &str),
    reason: &'static str,
    hint: &'static str,
    results: T,
) -> Envelope<T> {
    let skip = Skipped::new(
        reason,
        SkipScope {
            repo: Some(scope.0.to_owned()),
            ref_name: Some(scope.1.to_owned()),
        },
        "",
        hint.to_owned(),
    );
    let why = (reason == "budget").then(|| TruncationReason {
        kind: Truncation::Budget,
        hint: Some(hint.to_owned()),
        also: Vec::new(),
    });
    let mut env = Envelope::of(ctx, false, why, vec![skip], results);
    env.order = ORDER_HISTORY;
    env
}

/// Capacity refusals have no repository scope and serve no rows or cursor.
fn spill_refusal<T: Serialize>(ctx: &Ctx, reason: spill::Refusal, results: T) -> Envelope<T> {
    let hint = reason.hint();
    let skipped = Skipped::new("budget", SkipScope::default(), "", hint.to_owned());
    let why = TruncationReason {
        kind: Truncation::Budget,
        hint: Some(hint.to_owned()),
        also: Vec::new(),
    };
    let mut env = Envelope::of(ctx, false, Some(why), vec![skipped], results);
    env.order = ORDER_HISTORY;
    env
}

// --------------------------------------------------------- file_history

fn file_history_digest(a: &FileHistoryArgs, show_emails: bool) -> [u8; 32] {
    let mut h = blake3::Hasher::new_derive_key("lanternfish-file-history-cursor-v1");
    field(&mut h, a.repo.as_bytes());
    opt_field(&mut h, a.ref_name.as_deref());
    field(&mut h, a.path.as_bytes());
    field(&mut h, &[u8::from(show_emails)]);
    *h.finalize().as_bytes()
}

/// `file_history`: the non-merge commits on the ref's ancestry whose diff
/// against their parent changes `path` (a file, or anything under a
/// directory), in §3.1's order. No rename following (`follow`, LD-H4, is
/// not built).
pub fn file_history(
    core: &Core,
    p: &Principal,
    args: &Value,
    fit_text: bool,
) -> Result<Envelope<FileHistoryResults>, ToolError> {
    let a: FileHistoryArgs = parse(args)?;
    let path = canon::path(&a.path)?;
    let k = check_k(a.k)?;
    let cfg = core.history_config();
    let digest = file_history_digest(&a, cfg.show_emails);
    let (ctx, resume) = begin(
        core,
        p,
        FILE_HISTORY,
        a.cursor.as_deref(),
        &digest,
        a.snapshot.as_deref(),
    )?;
    let chain = ctx.history_chain.as_ref().ok_or_else(ToolError::internal)?;
    serve_file_history(
        core,
        p,
        &ctx,
        &a,
        resume.as_ref(),
        path,
        k,
        fit_text.then_some(args),
    )
    .inspect_err(|_| {
        chain.set_run(None);
    })
}

#[allow(clippy::too_many_arguments)]
fn serve_file_history(
    core: &Core,
    p: &Principal,
    ctx: &Ctx,
    a: &FileHistoryArgs,
    resume: Option<&Resume>,
    path: &str,
    k: u64,
    text_args: Option<&Value>,
) -> Result<Envelope<FileHistoryResults>, ToolError> {
    let cfg = core.history_config();
    let chain = ctx.history_chain.as_ref().ok_or_else(ToolError::internal)?;
    chain_ok(ctx, &a.repo, resume).map_err(|_| expired(CHAIN_ENDED))?;
    let st = resolve(
        core,
        ctx,
        &a.repo,
        a.ref_name.as_deref(),
        false,
        resume.is_some(),
    )?;
    let repo = st.repo;
    let mut out = FileHistoryResults {
        repo: st.repo_name.clone(),
        ref_name: st.ref_out.clone(),
        path: path.to_owned(),
        indexed_commit: st.tip.as_str().to_owned(),
        merges: "no diff",
        commits: Vec::new(),
        before: None,
        cursor: None,
    };
    let scope = (out.repo.clone(), out.ref_name.clone());
    let w = &st.walker;
    let mut fresh = None;
    let (start, total, metadata) = if let Some(r) = resume {
        let stored = chain.run().ok_or_else(|| expired(CHAIN_ENDED))?;
        let total = stored.run.len();
        let start = usize::try_from(r.n).map_err(|_| expired(CHAIN_ENDED))?;
        if start == 0 || start >= total {
            return Err(expired(CHAIN_ENDED));
        }
        let end = start.saturating_add(k as usize).min(total);
        let (keys, reach) = stored
            .run
            .read(w, start - 1..end)
            .map_err(|_| expired(CHAIN_ENDED))?;
        if keys[0].id.as_str() != r.last {
            return Err(expired(CHAIN_ENDED));
        }
        let ids: Vec<_> = keys.into_iter().skip(1).map(|k| k.id).collect();
        (start, total, w.commits(&ids, &reach))
    } else {
        let e = match w.file_history(&st.tip, path.as_bytes()) {
            Ok(e) => e,
            Err(e) => {
                return match stop_of(e) {
                    Stop::Error(e) => Err(e),
                    Stop::Skip(r, h) => Ok(empty_answer(ctx, (&scope.0, &scope.1), r, h, out)),
                };
            }
        };
        let ids: Vec<_> = e
            .keys()
            .iter()
            .take(k as usize)
            .map(|c| c.id.clone())
            .collect();
        let total = e.len();
        let metadata = if ids.is_empty() {
            Ok(Vec::new())
        } else {
            w.commits(&ids, e.reachable())
        };
        fresh = Some(e);
        (0, total, metadata)
    };
    if resume.is_some() {
        out.before = Some(start as u64);
    }
    let metas = match metadata {
        Ok(m) => m,
        Err(_) if resume.is_some() => return Err(expired(CHAIN_ENDED)),
        Err(e) => {
            return match stop_of(e) {
                Stop::Error(e) => Err(e),
                Stop::Skip(r, h) => Ok(empty_answer(ctx, (&scope.0, &scope.1), r, h, out)),
            };
        }
    };
    let b = ctx.budgets();
    let mut used = 0usize;
    let mut served = start;
    let mut unparsed = 0u64;
    let mut capped = false;
    // Where the page stood after each row, for a page that ends there.
    let mut after_row: Vec<(usize, u64)> = Vec::new();
    for (id, meta) in &metas {
        let Some(m) = meta else {
            unparsed += 1;
            served += 1;
            continue;
        };
        let row = commit_row(id, m, cfg.show_emails, b.line_bytes);
        used += serde_json::to_vec(&row).map_or(usize::MAX / 2, |v| v.len()) + 1;
        if used + CURSOR_RESERVE > b.response_bytes && !out.commits.is_empty() {
            capped = true;
            break;
        }
        out.commits.push(row);
        served += 1;
        after_row.push((served, unparsed));
    }
    let mut one_row_cut = false;
    if let Some(args) = text_args {
        let len = out.commits.len();
        let (n, whole) = crate::tools::rows_that_fit(len, |n| {
            let (at, bad) = if n == len {
                (served, unparsed)
            } else {
                after_row[n - 1]
            };
            let mut o = out.clone();
            o.commits.truncate(n);
            o.cursor = (at < total).then(crate::search_code::cursor_placeholder);
            let env = finish(
                ctx,
                scope.clone(),
                at < total,
                capped || n < len,
                bad,
                None,
                Vec::new(),
                o,
            );
            let v = serde_json::to_value(&env);
            v.is_ok_and(|v| crate::tools::text_fits(FILE_HISTORY, args, &v))
        });
        if n < len {
            (served, unparsed) = after_row[n - 1];
            out.commits.truncate(n);
            capped = true;
        }
        one_row_cut = !whole && n == 1;
    }
    let more = served < total;
    if more && served > 0 {
        if let Some(e) = fresh {
            match core.history_spills.store(&p.id, &e, cfg) {
                Ok(stored) => chain.set_run(Some(stored)),
                Err(reason) => {
                    out.commits.clear();
                    return Ok(spill_refusal(ctx, reason, out));
                }
            }
        }
        let r = Resume {
            tips: tips_digest(ctx, &repo),
            n: served as u64,
            last: metas[served - start - 1].0.as_str().to_owned(),
        };
        let r = serde_json::to_string(&r).map_err(|_| ToolError::internal())?;
        let digest = file_history_digest(a, cfg.show_emails);
        out.cursor = Some(core.put_cursor(p, ctx, FILE_HISTORY, digest, r)?);
    } else {
        chain.set_run(None);
    }
    let mut env = finish(ctx, scope, more, capped, unparsed, None, Vec::new(), out);
    if one_row_cut {
        crate::tools::say_one_row_cut(&mut env.truncation_reason);
    }
    Ok(env)
}

/// The envelope of a page: `complete` only when nothing is left and every
/// row parsed; a cursor page is `k_limit` (or `cap`).
/// `extra`: entries that describe the page without making it short
/// (`line_history`'s path-only rows). A `budget` entry makes it short: one
/// in `budget` stopped the walk or a check, one in `extra` counts rows
/// listed in part, which leaves a page's own stop as the reason.
#[allow(clippy::too_many_arguments)]
fn finish<T: Serialize>(
    ctx: &Ctx,
    scope: (String, String),
    more: bool,
    capped: bool,
    unparsed: u64,
    budget: Option<Skipped>,
    extra: Vec<Skipped>,
    results: T,
) -> Envelope<T> {
    // Fail closed: an entry that is neither informational nor path-only
    // (`merge_side_history`, R123) makes the page short.
    let short = budget.is_some()
        || extra.iter().any(|e| {
            !crate::meta::is_informational(e.reason) && !crate::meta::is_path_only(e.reason)
        });
    let mut skipped = extra;
    if unparsed > 0 {
        let mut s = Skipped::new(
            "history_unavailable",
            SkipScope {
                repo: Some(scope.0),
                ref_name: Some(scope.1),
            },
            "",
            UNAVAILABLE_HINT.to_owned(),
        );
        s.count = Some(unparsed);
        skipped.push(s);
    }
    let why = if let Some(entry) = budget {
        let hint = entry.suggested.hint.clone();
        skipped.push(entry);
        Some(TruncationReason {
            kind: Truncation::Budget,
            hint: Some(hint),
            also: Vec::new(),
        })
    } else if more {
        let end = if capped {
            Truncation::Cap
        } else {
            Truncation::KLimit
        };
        let in_part = skipped.iter().any(|e| e.reason == "budget");
        Some(TruncationReason::new(end, MORE_COMMITS).and(Truncation::Budget, in_part))
    } else {
        // Rows listed in part, on a page nothing else stopped.
        skipped
            .iter()
            .find(|e| e.reason == "budget")
            .map(|e| TruncationReason {
                kind: Truncation::Budget,
                hint: Some(e.suggested.hint.clone()),
                also: Vec::new(),
            })
    };
    let mut env = Envelope::of(ctx, !more && unparsed == 0 && !short, why, skipped, results);
    env.order = ORDER_HISTORY;
    env
}

/// Name what ended a page that `more` rows follow, next to a budget
/// shortfall of the rows it holds.
fn with_page_end(t: TruncationReason, more: bool, capped: bool) -> TruncationReason {
    t.and(Truncation::Cap, more && capped)
        .and(Truncation::KLimit, more && !capped)
}

// ---------------------------------------------------------------- blame

/// `blame`: per line of `path` at the ref, the commit that last changed it.
/// The file must be readable as `read_file` reads it: the same existence
/// check, then the same content-rule refusal, with the same bytes (H4);
/// the lines served are the ref's own, so nothing a rule withholds is.
pub fn blame(
    core: &Core,
    p: &Principal,
    args: &Value,
    fit_text: bool,
) -> Result<Envelope<BlameResults>, ToolError> {
    let a: BlameArgs = parse(args)?;
    let path = canon::path(&a.path)?;
    let cfg = core.history_config();
    let max = u64::from(cfg.blame_max_lines.max(1));
    let start = a.start_line.unwrap_or(1);
    if start == 0 {
        return Err(invalid("start_line is 1-based"));
    }
    if let Some(e) = a.end_line {
        if e < start {
            return Err(invalid("end_line must be at least start_line"));
        }
        if e - start + 1 > max {
            return Err(invalid(format!("at most {max} lines per call"))
                .hint("pass start_line and end_line for a smaller range"));
        }
    }
    let ctx = core.begin(p, a.snapshot.as_deref())?;
    let st = resolve(core, &ctx, &a.repo, a.ref_name.as_deref(), true, false)?;
    let (repo, rname) = (st.repo_name.clone(), st.ref_out.clone());
    let mut out = BlameResults {
        repo: repo.clone(),
        ref_name: rname.clone(),
        path: path.to_owned(),
        indexed_commit: st.tip.as_str().to_owned(),
        total_lines: 0,
        start_line: start,
        end_line: start.saturating_sub(1),
        lines: Vec::new(),
        commits: Default::default(),
    };
    // As read_file: existence first, then the verdict (same errors).
    let content = match start_file(&ctx, &st, path) {
        Ok(c) => c,
        Err(Stop::Error(e)) => return Err(e),
        Err(Stop::Skip(r, h)) => return Ok(empty_answer(&ctx, (&repo, &rname), r, h, out)),
    };
    let lines: Vec<&[u8]> = lanternfish_core::split_lines(&content)
        .map(|(_, l)| l)
        .collect();
    let total = lines.len() as u64;
    out.total_lines = total;
    if total == 0 {
        if start > 1 {
            return Err(invalid(format!(
                "start_line {start} is past the end (0 lines)"
            )));
        }
        let mut env = Envelope::of(&ctx, true, None, Vec::new(), out);
        env.order = ORDER_HISTORY;
        return Ok(env);
    }
    if start > total {
        return Err(invalid(format!(
            "start_line {start} is past the end ({total} lines)"
        )));
    }
    let want_end = a.end_line.unwrap_or(start - 1 + max).min(total);
    // With no end_line the call serves what blame_max_lines allows.
    let short = a.end_line.is_none() && start - 1 + max < total;
    let s = u32::try_from(start).map_err(|_| invalid("start_line is too large"))?;
    let e = u32::try_from(want_end).map_err(|_| invalid("end_line is too large"))?;
    let bl = match st.walker.blame(&st.tip, path.as_bytes(), Some((s, e))) {
        Ok(b) => b,
        Err(err) => {
            return match stop_of(err) {
                Stop::Error(e) => Err(e),
                Stop::Skip(r, h) => Ok(empty_answer(&ctx, (&repo, &rname), r, h, out)),
            };
        }
    };
    // Git's lines must be exactly the requested range of the ref's file;
    // anything else fails closed.
    let expected = (want_end - start + 1) as usize;
    let ordered = bl
        .lines
        .iter()
        .enumerate()
        .all(|(i, l)| u64::from(l.final_line) == start + i as u64);
    if bl.lines.len() != expected || !ordered {
        crate::oplog::internal_cause(
            "history.blame",
            crate::oplog::Cause::kind("history_unavailable"),
        );
        return Ok(empty_answer(
            &ctx,
            (&repo, &rname),
            "history_unavailable",
            UNAVAILABLE_HINT,
            out,
        ));
    }
    let b = ctx.budgets();
    let mut used = 0usize;
    let mut commits_used = 0usize;
    // Per line: how many earlier paths were cut in it and its new commit.
    let mut paths_cut: Vec<u64> = Vec::new();
    let mut capped = false;
    for l in &bl.lines {
        let n = u64::from(l.final_line);
        let raw = lines[(n - 1) as usize];
        let (text, was) = cut(&String::from_utf8_lossy(raw), b.line_bytes);
        let (orig_path, orig_path_cut) = if *l.orig_path == *path.as_bytes() {
            (None, false)
        } else {
            let (p, was) = earlier_path(&l.orig_path);
            (Some(p), was)
        };
        let row = BlameRow {
            line: n,
            commit: l.commit.as_str().to_owned(),
            orig_line: u64::from(l.orig_line),
            orig_path_lossy: orig_path
                .as_deref()
                .is_some_and(|t| lanternfish_core::is_lossy(&l.orig_path, t)),
            orig_path,
            orig_path_cut,
            text_lossy: lanternfish_core::is_lossy(raw, &text),
            text,
            cut: was,
        };
        // The commit this line is the first to name comes with it.
        let commit = if out.commits.contains_key(&row.commit) {
            None
        } else {
            let Some(c) = bl.commits.get(&l.commit) else {
                return Err(crate::oplog::internal_at("history.blame", "invariant"));
            };
            let (subject, _) = subject(&c.message, cfg.show_emails, b.line_bytes);
            Some(BlameCommitView {
                author: person(&c.author, cfg.show_emails, b.line_bytes),
                committer: person(&c.committer, cfg.show_emails, b.line_bytes),
                subject,
                boundary: c.boundary,
                previous: c.previous.as_ref().map(|(id, p)| {
                    let (path, path_cut) = earlier_path(p);
                    Previous {
                        commit: id.as_str().to_owned(),
                        path_lossy: lanternfish_core::is_lossy(p, &path),
                        path,
                        path_cut,
                    }
                }),
            })
        };
        used += json_bytes(&row);
        if let Some(c) = &commit {
            // Its key too: the id, two quotes and a colon.
            commits_used += row.commit.len() + 3 + json_bytes(c);
        }
        // The lines take at most half the response, and with the commits
        // they name at most all of it and the allowance. The first line is
        // always served, with its commit: every field of both is cut at a
        // fixed length.
        let lines_over = used > b.response_bytes / 2;
        let all_over = used + commits_used > b.response_bytes + COMMIT_ALLOWANCE;
        if (lines_over || all_over) && !out.lines.is_empty() {
            capped = true;
            break;
        }
        let mut cut_here = u64::from(orig_path_cut);
        if let Some(c) = commit {
            cut_here += u64::from(c.previous.as_ref().is_some_and(|p| p.path_cut));
            out.commits.insert(row.commit.clone(), c);
        }
        paths_cut.push(cut_here);
        out.lines.push(row);
    }
    let len = out.lines.len();
    // The answer of the first `n` lines.
    let answer = |n: usize| {
        let mut out = out.clone();
        out.lines.truncate(n);
        let named: std::collections::HashSet<&str> =
            out.lines.iter().map(|l| l.commit.as_str()).collect();
        out.commits.retain(|id, _| named.contains(id.as_str()));
        out.end_line = out.lines.last().map_or(start - 1, |l| l.line);
        let paths_cut = paths_cut[..n].iter().sum::<u64>();
        let partial = capped || short || n < len;
        let why = partial.then(|| TruncationReason {
            kind: Truncation::Cap,
            hint: Some(format!(
                "blamed lines {start} to {}; pass start_line {} (and end_line) for the next lines",
                out.end_line,
                out.end_line + 1
            )),
            also: Vec::new(),
        });
        let mut skipped = Vec::new();
        let why = if paths_cut > 0 {
            let hint = format!(
                "{paths_cut} earlier paths are longer than any path a call can name: \
                 orig_path_cut and path_cut mark them; git blame in a clone shows them whole"
            );
            let at = SkipScope {
                repo: Some(repo.clone()),
                ref_name: Some(rname.clone()),
            };
            let mut e = Skipped::new("budget", at, "path", hint.clone());
            e.count = Some(paths_cut);
            skipped.push(e);
            Some(match why {
                Some(t) => t.and(Truncation::Budget, true),
                None => TruncationReason::new(Truncation::Budget, hint),
            })
        } else {
            why
        };
        let complete = why.is_none();
        let mut env = Envelope::of(&ctx, complete, why, skipped, out);
        env.order = ORDER_HISTORY;
        env
    };
    // Where the answer is shown as text, the line its hint names follows
    // the last line of the text.
    let n = if fit_text {
        let fits = |n: usize| {
            let v = serde_json::to_value(answer(n));
            v.is_ok_and(|v| crate::tools::text_fits(BLAME, args, &v))
        };
        crate::tools::rows_that_fit(len, fits).0
    } else {
        len
    };
    Ok(answer(n))
}

// --------------------------------------------------------- line_history

fn line_history_digest(a: &LineHistoryArgs, show_emails: bool) -> [u8; 32] {
    let mut h = blake3::Hasher::new_derive_key("lanternfish-line-history-cursor-v1");
    field(&mut h, a.repo.as_bytes());
    opt_field(&mut h, a.ref_name.as_deref());
    field(&mut h, a.path.as_bytes());
    field(&mut h, &a.start_line.to_le_bytes());
    field(&mut h, &a.end_line.to_le_bytes());
    field(&mut h, &[u8::from(show_emails)]);
    *h.finalize().as_bytes()
}

/// `line_history`: the commits that changed lines `start_line..=end_line`
/// of `path` at the ref (`log -L --no-renames`), each with the line ranges
/// before and after; no patch text (N-L2). Which commit changed a line is
/// git's own line tracking (myers, no indent heuristic); blame uses the
/// heuristic, so the two can differ where lines repeat. At merges every
/// parent is followed. The file must be readable as
/// `read_file` reads it at the ref, and a row's ranges are served only
/// when every present side of the file in that commit is `Index` (H4).
pub fn line_history(
    core: &Core,
    p: &Principal,
    args: &Value,
    fit_text: bool,
) -> Result<Envelope<LineHistoryResults>, ToolError> {
    let a: LineHistoryArgs = parse(args)?;
    let path = canon::path(&a.path)?;
    let k = check_k(a.k)?;
    if a.start_line == 0 {
        return Err(invalid("start_line is 1-based"));
    }
    if a.end_line < a.start_line {
        return Err(invalid("end_line must be at least start_line"));
    }
    let cfg = core.history_config();
    let digest = line_history_digest(&a, cfg.show_emails);
    let (ctx, resume) = begin(
        core,
        p,
        LINE_HISTORY,
        a.cursor.as_deref(),
        &digest,
        a.snapshot.as_deref(),
    )?;
    let chain = ctx.history_chain.as_ref().ok_or_else(ToolError::internal)?;
    serve_line_history(
        core,
        p,
        &ctx,
        &a,
        resume.as_ref(),
        path,
        k,
        fit_text.then_some(args),
    )
    .inspect_err(|_| chain.set_line_run(None))
}

#[allow(clippy::too_many_arguments)]
fn serve_line_history(
    core: &Core,
    p: &Principal,
    ctx: &Ctx,
    a: &LineHistoryArgs,
    resume: Option<&Resume>,
    path: &str,
    k: u64,
    text_args: Option<&Value>,
) -> Result<Envelope<LineHistoryResults>, ToolError> {
    let cfg = core.history_config();
    let chain = ctx.history_chain.as_ref().ok_or_else(ToolError::internal)?;
    chain_ok(ctx, &a.repo, resume).map_err(|_| expired(CHAIN_ENDED))?;
    let st = resolve(
        core,
        ctx,
        &a.repo,
        a.ref_name.as_deref(),
        true,
        resume.is_some(),
    )?;
    let repo = st.repo;
    let (rrepo, rname) = (st.repo_name.clone(), st.ref_out.clone());
    let mut out = LineHistoryResults {
        repo: rrepo.clone(),
        ref_name: rname.clone(),
        path: path.to_owned(),
        indexed_commit: st.tip.as_str().to_owned(),
        start_line: a.start_line,
        end_line: a.start_line.saturating_sub(1),
        merges: "no diff",
        commits: Vec::new(),
        before: None,
        cursor: None,
    };
    let content = match start_file(ctx, &st, path) {
        Ok(c) => c,
        Err(Stop::Error(e)) => return Err(e),
        Err(Stop::Skip(..)) if resume.is_some() => return Err(expired(CHAIN_ENDED)),
        Err(Stop::Skip(r, h)) => return Ok(empty_answer(ctx, (&rrepo, &rname), r, h, out)),
    };
    let total = lanternfish_core::split_lines(&content).count() as u64;
    if a.start_line > total {
        return Err(invalid(format!(
            "start_line {} is past the end ({total} lines)",
            a.start_line
        )));
    }
    let end = a.end_line.min(total);
    out.end_line = end;
    let s = u32::try_from(a.start_line).map_err(|_| invalid("start_line is too large"))?;
    let e = u32::try_from(end).map_err(|_| invalid("end_line is too large"))?;
    let w = &st.walker;
    let walk;
    let fresh;
    let loaded;
    let (rows, start, total, stored_sides) = if let Some(r) = resume {
        fresh = None;
        let (stored, sides) = chain.line_run().ok_or_else(|| expired(CHAIN_ENDED))?;
        let total = stored.run.len();
        let start = usize::try_from(r.n).map_err(|_| expired(CHAIN_ENDED))?;
        if start == 0 || start >= total {
            return Err(expired(CHAIN_ENDED));
        }
        let stop = start.saturating_add(k as usize).min(total);
        loaded = stored
            .run
            .read(w, start - 1..stop)
            .map_err(|_| expired(CHAIN_ENDED))?;
        if loaded[0].commit.as_str() != r.last {
            return Err(expired(CHAIN_ENDED));
        }
        out.before = Some(r.n);
        (&loaded[1..], start, total, Some(sides))
    } else {
        walk = match w.line_walk(&st.tip, path.as_bytes(), s, e, k as usize) {
            Ok(walk) => walk,
            Err(err) => {
                return match stop_of(err) {
                    Stop::Error(e) => Err(e),
                    Stop::Skip(r, h) => Ok(empty_answer(ctx, (&rrepo, &rname), r, h, out)),
                };
            }
        };
        fresh = Some(&walk);
        (walk.first_page(), 0, walk.len(), None)
    };
    let b = ctx.budgets();
    let mut used = 0usize;
    let mut served = start;
    let mut unparsed = 0u64;
    let mut capped = false;
    // Where the page stood after each row, for a page that ends there.
    let mut after_row: Vec<(usize, u64)> = Vec::new();
    let room = b.response_bytes.saturating_sub(CURSOR_RESERVE);
    for row in rows {
        let Some(m) = &row.meta else {
            unparsed += 1;
            served += 1;
            continue;
        };
        // A merge has no diff (LD-H3, I-M6): listed, never with ranges.
        let reason = if m.parents.len() > 1 {
            Some("merge")
        } else {
            let parent = m.parents.first().map(|p| p.as_str());
            ctx.history_side_reason(&repo, parent, row.commit.as_str(), path.as_bytes())?
                .or(row.binary_patch.then_some("binary"))
        };
        // Decided from the number of ranges first, so a view that cannot
        // fit is never built; and by the row alone, so it is the same row
        // on whatever page it falls.
        let may_fit = row.ranges.len().saturating_mul(RANGE_MIN_BYTES) <= room;
        let mut view = LineRow {
            commit: commit_row(&row.commit, m, cfg.show_emails, b.line_bytes),
            ranges: (reason.is_none() && may_fit).then(|| {
                row.ranges
                    .iter()
                    .map(|r| RangeView {
                        old_start: r.old_start,
                        old_len: r.old_len,
                        new_start: r.new_start,
                        new_len: r.new_len,
                    })
                    .collect()
            }),
            reason,
        };
        let mut size = json_bytes(&view);
        let over = reason.is_none() && (!may_fit || size > room);
        if over {
            view.ranges = None;
            view.reason = Some("budget");
            size = json_bytes(&view);
        }
        used += size;
        if used + CURSOR_RESERVE > b.response_bytes && !out.commits.is_empty() {
            capped = true;
            break;
        }
        out.commits.push(view);
        served += 1;
        after_row.push((served, unparsed));
    }
    // R123 (audit F2, review M1 and M3): may the walk have missed commits
    // at a merge? The walker answers once, with the run (it walks every
    // parent where `log -L` may have skipped one, and says `None` when
    // that completed the answer); kept with the run for the later pages.
    // A failed check (a deadline, say) keeps the rows: `None`, disclosed
    // with no count.
    let sides = match (stored_sides, fresh) {
        (Some(s), _) => s,
        (None, Some(walk)) => walk.merge_sides(),
        (None, None) => return Err(ToolError::internal()),
    };
    // R123 (audit F3): of the rows a page lists, those without ranges per
    // reason, and those whose ranges are more than one answer holds.
    type NoRanges = std::collections::BTreeMap<&'static str, u64>;
    let withheld = |rows: &[LineRow]| {
        let (mut m, mut too_many) = (NoRanges::new(), 0u64);
        for r in rows.iter().filter_map(|c| c.reason) {
            match r {
                "merge" => {}
                "budget" => too_many += 1,
                _ => *m.entry(r).or_default() += 1,
            }
        }
        (m, too_many)
    };
    // The envelope of a page of these rows.
    let answer = |out, more: bool, capped: bool, unparsed: u64, rows: &(NoRanges, u64)| {
        let (no_ranges, too_many) = (&rows.0, rows.1);
        let at = || SkipScope {
            repo: Some(rrepo.clone()),
            ref_name: Some(rname.clone()),
        };
        let mut budget = None;
        let mut extra = Vec::new();
        for (&reason, &n) in no_ranges {
            if reason == "not_checked" {
                // The commit's tree diff was cut: a budget shortfall.
                let mut e = Skipped::new(
                    "budget",
                    at(),
                    "path",
                    format!(
                        "{n} listed commits changed too many paths to check this file's ranges \
                         (reason not_checked); read them with read_commit"
                    ),
                );
                e.count = Some(n);
                budget = Some(e);
            } else {
                let mut e = Skipped::new(
                    reason,
                    at(),
                    "path",
                    "listed without line ranges: a side of the change is not searchable text; \
                     read_file each side"
                        .to_owned(),
                );
                e.count = Some(n);
                extra.push(e);
            }
        }
        if too_many > 0 {
            let hint = format!(
                "{too_many} listed commits changed more line ranges than one answer holds \
                 (reason budget); run git log -L on these lines in a clone"
            );
            // One entry per reason and scope is kept, with the first hint: a
            // page short in both ways says both in one.
            match &mut budget {
                Some(e) => {
                    e.count = Some(e.count.unwrap_or(0) + too_many);
                    e.suggested.hint = format!("{}; {hint}", e.suggested.hint);
                }
                None => {
                    let mut e = Skipped::new("budget", at(), "path", hint);
                    e.count = Some(too_many);
                    extra.push(e);
                }
            }
        }
        // A shortfall (design decision on R123 review M2): the rows may be
        // fewer than the commits that changed the lines.
        if sides != Some(MergeSides::None) {
            let mut e = Skipped::new(
                "merge_side_history",
                at(),
                "path",
                "at a merge the line walk follows one parent; commits that changed these lines \
                 on another parent may be missing; file_history lists every commit that changed \
                 the file"
                    .to_owned(),
            );
            e.count = match sides {
                Some(MergeSides::AtMost(n)) => Some(n),
                _ => None,
            };
            extra.push(e);
        }
        let scope = (rrepo.clone(), rname.clone());
        let mut env = finish(ctx, scope, more, capped, unparsed, budget, extra, out);
        env.truncation_reason = env
            .truncation_reason
            .map(|t| with_page_end(t, more, capped));
        env
    };
    let mut no_ranges = withheld(&out.commits);
    let mut one_row_cut = false;
    if let Some(args) = text_args {
        let len = out.commits.len();
        let (n, whole) = crate::tools::rows_that_fit(len, |n| {
            let mut o = out.clone();
            o.commits.truncate(n);
            let env = if n == len {
                o.cursor = (served < total).then(crate::search_code::cursor_placeholder);
                answer(o, served < total, capped, unparsed, &no_ranges)
            } else {
                o.cursor = Some(crate::search_code::cursor_placeholder());
                answer(
                    o,
                    true,
                    true,
                    after_row[n - 1].1,
                    &withheld(&out.commits[..n]),
                )
            };
            let v = serde_json::to_value(&env);
            v.is_ok_and(|v| crate::tools::text_fits(LINE_HISTORY, args, &v))
        });
        if n < len {
            no_ranges = withheld(&out.commits[..n]);
            (served, unparsed) = after_row[n - 1];
            out.commits.truncate(n);
            capped = true;
        }
        one_row_cut = !whole && n == 1;
    }
    let more = served < total;
    if more && served > 0 {
        if let Some(walk) = fresh {
            match core.history_spills.store_lines(&p.id, walk, cfg) {
                Ok(run) => chain.set_line_run(Some((run, sides))),
                Err(reason) => {
                    out.commits.clear();
                    return Ok(spill_refusal(ctx, reason, out));
                }
            }
        }
        let r = Resume {
            tips: tips_digest(ctx, &repo),
            n: served as u64,
            last: rows[served - start - 1].commit.as_str().to_owned(),
        };
        let r = serde_json::to_string(&r).map_err(|_| ToolError::internal())?;
        out.cursor = Some(core.put_cursor(
            p,
            ctx,
            LINE_HISTORY,
            line_history_digest(a, cfg.show_emails),
            r,
        )?);
    } else {
        chain.set_line_run(None);
    }
    let mut env = answer(out, more, capped, unparsed, &no_ranges);
    if one_row_cut {
        crate::tools::say_one_row_cut(&mut env.truncation_reason);
    }
    Ok(env)
}

// ---------------------------------------------------------------- text

/// The concise text of a history answer (`results`).
pub fn concise(tool: &str, r: &Value) -> String {
    let s = |v: &Value, k: &str| v.get(k).and_then(Value::as_str).unwrap_or("").to_owned();
    let mut out = Lines::default();
    let head = format!("{}@{}:{}", s(r, "repo"), s(r, "ref"), s(r, "path"));
    let short = |c: &str| c.chars().take(12).collect::<String>();
    let who = |v: &Value| {
        let name = s(&v["author"], "name");
        let email = s(&v["author"], "email");
        if email.is_empty() {
            name
        } else {
            format!("{name} <{email}>")
        }
    };
    let date = |v: &Value| v["committer"]["time"].as_i64().unwrap_or(0);
    match tool {
        FILE_HISTORY => {
            out.push(format!("{AT_HISTORY_OF}{head} (merges have no diff)"));
            for c in r["commits"].as_array().into_iter().flatten() {
                out.push(format!(
                    "{} {} {} {}",
                    short(&s(c, "commit")),
                    date(c),
                    who(c),
                    s(c, "subject")
                ));
            }
        }
        BLAME => {
            out.push(format!("{AT_BLAME_OF}{head}"));
            for l in r["lines"].as_array().into_iter().flatten() {
                let c = s(l, "commit");
                let meta = &r["commits"][&c];
                // A tab ends the author's name and starts the content.
                let head = format!(
                    "{} {:>5} {}\t",
                    short(&c),
                    l["line"].as_u64().unwrap_or(0),
                    s(&meta["author"], "name").replace('\t', "U+0009"),
                );
                out.quote(&head, &s(l, "text"));
            }
            let lossy = r["lines"]
                .as_array()
                .into_iter()
                .flatten()
                .filter(|l| l["text_lossy"] == json!(true))
                .count();
            if lossy > 0 {
                out.push(format!(
                    "{AT_CUT}in {lossy} of these lines, {}",
                    crate::meta::LOSSY_NOTE
                ));
            }
        }
        LINE_HISTORY => {
            out.push(format!(
                "{AT_HISTORY_OF}{head} lines {}-{} (merges have no diff)",
                r["start_line"].as_u64().unwrap_or(0),
                r["end_line"].as_u64().unwrap_or(0)
            ));
            for c in r["commits"].as_array().into_iter().flatten() {
                let ranges = match c["ranges"].as_array() {
                    Some(v) => v
                        .iter()
                        .map(|x| {
                            format!(
                                "-{},{} +{},{}",
                                x["old_start"], x["old_len"], x["new_start"], x["new_len"]
                            )
                        })
                        .collect::<Vec<_>>()
                        .join(" "),
                    None => format!("(ranges withheld: {})", s(c, "reason")),
                };
                out.push(format!(
                    "{} {} {} {} [{ranges}]",
                    short(&s(c, "commit")),
                    date(c),
                    who(c),
                    s(c, "subject")
                ));
            }
        }
        LIST_COMMITS => {
            out.push(format!(
                "{AT_COMMITS_OF}{}@{} (merges have no diff)",
                s(r, "repo"),
                s(r, "ref")
            ));
            for c in r["commits"].as_array().into_iter().flatten() {
                out.push(format!(
                    "{} {} {} {}",
                    short(&s(c, "commit")),
                    date(c),
                    who(c),
                    s(c, "subject")
                ));
            }
        }
        READ_COMMIT => {
            let a = &r["author"];
            let email = s(a, "email");
            out.push(format!(
                "{AT_COMMIT}{} in {} (changes against {})",
                s(r, "commit"),
                s(r, "repo"),
                s(r, "diff_against")
            ));
            out.push(if email.is_empty() {
                format!(
                    "{AT_AUTHOR}{} {}",
                    s(a, "name"),
                    a["time"].as_i64().unwrap_or(0)
                )
            } else {
                format!(
                    "{AT_AUTHOR}{} <{email}> {}",
                    s(a, "name"),
                    a["time"].as_i64().unwrap_or(0)
                )
            });
            out.push(String::new());
            out.message(&s(r, "message"));
            // Set for the text only (`tools::with_short_message`).
            if let Some(note) = r.get("message_note").and_then(Value::as_str) {
                out.push(note.to_owned());
            }
            out.push(String::new());
            for c in r["changes"].as_array().into_iter().flatten() {
                out.push(format!("{} {}", s(c, "status"), s(c, "path")));
                if let Some(p) = c["patch"].as_str() {
                    out.block(p.to_owned());
                    // R123 (audit F1): the cuts, as compare_revisions says them.
                    let n = |k: &str| c[k].as_u64().unwrap_or(0);
                    if n("cut_lines") > 0 {
                        out.push(format!("{AT_CUT}{} more patch lines", n("cut_lines")));
                    }
                    if n("cut_line_bytes") > 0 {
                        out.push(format!(
                            "{AT_CUT}{} of these patch lines cut at the line byte budget",
                            n("cut_line_bytes")
                        ));
                    }
                    if c["text_lossy"] == json!(true) {
                        out.push(format!(
                            "{AT_CUT}in this patch, {}",
                            crate::meta::LOSSY_NOTE
                        ));
                    }
                } else if c.get("reason").is_some() {
                    out.push(format!("{AT_NO_PATCH}{})", s(c, "reason")));
                }
            }
        }
        _ => {}
    }
    if let Some(c) = r.get("cursor").and_then(Value::as_str) {
        out.push(format!("{AT_MORE}cursor {c}"));
    }
    out.join()
}

// ---------------------------------------------------------- definitions

fn annotations(title: &str) -> Value {
    json!({"title": title, "readOnlyHint": true, "destructiveHint": false,
           "idempotentHint": true, "openWorldHint": false})
}

fn common_props() -> serde_json::Map<String, Value> {
    let v = json!({
        "repo": {"type": "string", "description": "repo id"},
        "ref": {"type": "string", "description": "a ref of repo (a name, as list_refs gives it), or a full commit id reachable from one of its visible refs; default: its default branch"},
        "path": {"type": "string", "description": "the file's path"},
        "snapshot": {"type": "string", "description": "snapshot token from an earlier response (pins the index state)"},
        "response_format": {"type": "string", "enum": ["concise", "detailed"], "default": "concise",
                            "description": "text rendering: concise lines, or the full JSON"},
    });
    v.as_object().cloned().unwrap_or_default()
}

/// The `tools/list` entries of the history tools, in [`TOOL_NAMES`] order.
pub fn definitions() -> Vec<Value> {
    let k = json!({"type": "integer", "minimum": 1, "maximum": MAX_K, "default": DEFAULT_K,
                   "description": "commits per page"});
    let cursor = json!({"type": "string",
        "description": "results.cursor of the previous page, with the same arguments (implies its snapshot)"});
    let line = |d: &str| json!({"type": "integer", "minimum": 1, "description": d});

    let mut fh = common_props();
    fh.insert(
        "path".into(),
        json!({"type": "string", "description": "a file or directory path"}),
    );
    fh.insert("k".into(), k.clone());
    fh.insert("cursor".into(), cursor.clone());

    let mut bl = common_props();
    bl.insert("start_line".into(), line("first line, 1-based (default 1)"));
    bl.insert(
        "end_line".into(),
        line("last line, inclusive (default: as many lines from start_line as the server's per-call bound allows, 500 by default)"),
    );

    let mut lh = common_props();
    lh.insert(
        "start_line".into(),
        line("first line of the range, 1-based"),
    );
    lh.insert("end_line".into(), line("last line of the range, inclusive"));
    lh.insert("k".into(), k.clone());
    lh.insert("cursor".into(), cursor.clone());

    let mut lc = common_props();
    lc.insert(
        "path".into(),
        json!({"type": "string", "description": "only the commits that changed this path (a file, or anything under a directory); merges have no diff and never match"}),
    );
    lc.insert(
        "author".into(),
        json!({"type": "string", "description": "regular expression over the author's \"name <email>\" (the name alone when this server does not show emails), case-insensitive"}),
    );
    lc.insert(
        "before".into(),
        json!({"type": "string", "description": "committer date at or before this ISO 8601 date (YYYY-MM-DD is midnight UTC; or YYYY-MM-DDTHH:MM:SS with Z or an offset); relative dates are refused"}),
    );
    lc.insert(
        "after".into(),
        json!({"type": "string", "description": "committer date at or after this ISO 8601 date, as before"}),
    );
    lc.insert("k".into(), k);
    lc.insert("cursor".into(), cursor.clone());

    let mut rc = common_props();
    rc.remove("ref");
    rc.remove("path");
    rc.insert(
        "commit".into(),
        json!({"type": "string", "description": "a full commit id reachable from one of the repo's visible refs"}),
    );
    rc.insert(
        "patch".into(),
        json!({"type": "boolean", "default": false, "description": "add a unified diff per text file (path-only files get patch null with a reason)"}),
    );
    rc.insert(
        "k".into(),
        json!({"type": "integer", "minimum": 1, "maximum": crate::search_code::MAX_K,
               "default": crate::compare::COMPARE_DEFAULT_K, "description": "changed paths per page"}),
    );
    rc.insert("cursor".into(), cursor);

    let schema = |props: serde_json::Map<String, Value>, req: &[&str]| {
        json!({"type": "object", "properties": props, "required": req,
               "additionalProperties": false})
    };
    vec![
        json!({
            "name": FILE_HISTORY,
            "title": "File history",
            "description": "The commits on a ref's history that changed a path (a file, or anything \
                under a directory), newest first by committer time: id, author, committer and \
                subject. Merges have no diff and are not listed. Renames are not followed: the \
                commit that renamed a file is in the history of both paths. results.cursor \
                continues.\nExample:\n{\"repo\": \"host/acme/api\", \"path\": \"src/config.go\"}",
            "inputSchema": schema(fh, &["repo", "path"]),
            "annotations": annotations("File history"),
        }),
        json!({
            "name": BLAME,
            "title": "Blame a file",
            "description": "For each line of a file at a ref, the commit that last changed it, \
                with that commit's author, committer and subject. At most the server's bound per \
                call (500 lines by default): pass start_line and end_line for a window. The file must be readable with \
                read_file (binary and other path-only files are refused the same way). Merges \
                have no diff of their own.\nExample:\n{\"repo\": \"host/acme/api\", \"path\": \
                \"src/config.go\", \"start_line\": 1, \"end_line\": 80}",
            "inputSchema": schema(bl, &["repo", "path"]),
            "annotations": annotations("Blame a file"),
        }),
        json!({
            "name": LINE_HISTORY,
            "title": "Line history",
            "description": "The commits that changed a range of lines of a file at a ref, newest \
                first, each with the line ranges it changed before and after (no patch text; \
                compare_revisions shows a diff). Renames are not followed. Merges have no diff: \
                a merge that changed the lines is listed with ranges null and reason \
                \"merge\". results.cursor continues.\nExample:\n{\"repo\": \
                \"host/acme/api\", \"path\": \"src/config.go\", \"start_line\": 10, \
                \"end_line\": 20}",
            "inputSchema": schema(lh, &["repo", "path", "start_line", "end_line"]),
            "annotations": annotations("Line history"),
        }),
        json!({
            "name": LIST_COMMITS,
            "title": "List commits",
            "description": "The commits on a ref's history, newest first by committer time, \
                merges included: id, parents, author, committer and subject. Filter by author \
                (a regex), before and after (ISO dates, on the committer date) and path. A merge \
                has no diff, so it never matches path. results.cursor continues.\nExample:\n\
                {\"repo\": \"host/acme/api\", \"author\": \"alice\", \"after\": \"2024-01-01\"}",
            "inputSchema": schema(lc, &["repo"]),
            "annotations": annotations("List commits"),
        }),
        json!({
            "name": READ_COMMIT,
            "title": "Read a commit",
            "description": "One commit: its author, committer and message, then the files it \
                changed against its first parent, as compare_revisions lists them (a root commit \
                against the empty tree; a merge against its first parent only, labelled \
                diff_against \"first parent\"). patch: true adds a unified diff per text file \
                (path-only files get patch null with a reason). results.cursor continues.\n\
                Example:\n{\"repo\": \"host/acme/api\", \"commit\": \"<40 hex>\", \"patch\": true}",
            "inputSchema": schema(rc, &["repo", "commit"]),
            "annotations": annotations("Read a commit"),
        }),
    ]
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The count that rules a view out never rules out one that fits.
    #[test]
    fn a_range_takes_at_least_its_minimum() {
        let r = RangeView {
            old_start: 0,
            old_len: 0,
            new_start: 0,
            new_len: 0,
        };
        assert_eq!(json_bytes(&r), RANGE_MIN_BYTES);
    }

    /// Names, authors and subjects stay on their line; the lines of a
    /// blamed file and a patch are content.
    #[test]
    fn every_name_stays_on_its_line_in_the_history_texts() {
        let commit = json!({"commit": "c1", "author": {"name": "Ann", "email": "a@example.test"},
                            "committer": {"time": 5}, "subject": "Fix", "reason": "budget"});
        let list = json!({"repo": "h/a", "ref": "main", "path": "p.go", "commits": [commit],
                          "start_line": 1, "end_line": 2, "cursor": "k"});
        let mut blame = json!({"repo": "h/a", "ref": "main", "path": "p.go",
            "lines": [{"commit": "c1", "line": 1, "text": "a\r\u{2028}b", "text_lossy": true}],
            "commits": {"c1": {"author": {"name": "Ann"}}}});
        let read = json!({"commit": "c1", "repo": "h/a", "diff_against": "parent",
            "author": {"name": "Ann", "email": "a@example.test", "time": 5}, "message": "m1\r\nm2\n",
            "changes": [{"status": "added", "path": "p.go", "reason": "binary"},
                        {"status": "added", "path": "q.go", "patch": "@@ -0,0 +1 @@\n+a\rb\n"}]});
        // The id is cut to its hex digits; content is checked below.
        let skip = ["commit", "text", "message", "patch"];
        let with = |more: &'static str| [&skip[..], &["reason", more][..]].concat();
        for (tool, r, skip) in [
            (FILE_HISTORY, &list, with("")),
            (LINE_HISTORY, &list, skip.to_vec()),
            (LIST_COMMITS, &list, with("path")),
            (BLAME, &blame, skip.to_vec()),
            (READ_COMMIT, &read, skip.to_vec()),
        ] {
            crate::meta::line_tests::assert_one_line_each(tool, r, &skip, |r| {
                let t = concise(tool, r);
                // In blame a tab ends the name, so one in it is written out.
                if tool == BLAME {
                    t.replace("U+0009", "\t")
                } else {
                    t
                }
            });
        }
        blame["commits"]["c1"]["author"]["name"] = json!("Ann\nB\tC");
        let t = concise(BLAME, &blame);
        assert!(
            t.contains("\nc1     1 AnnU+000ABU+0009C\ta\r\u{2028}b\n"),
            "{t}"
        );
        // Every tab of it, wherever it stands: the first one left is ours.
        for (name, shown) in [
            ("A\tB\tC", "AU+0009BU+0009C"),
            ("\tAnn", "U+0009Ann"),
            ("\t\t", "U+0009U+0009"),
        ] {
            blame["commits"]["c1"]["author"]["name"] = json!(name);
            let t = concise(BLAME, &blame);
            assert!(t.contains(&format!("\nc1     1 {shown}\ta\r")), "{t}");
        }
        let t = concise(READ_COMMIT, &read);
        assert!(t.contains("\n\n    m1\n    m2\n\nadded p.go\n"), "{t}");
        assert!(t.ends_with("added q.go\n@@ -0,0 +1 @@\n+a\rb\n"), "{t}");
    }

    /// Every line of the message is indented by four spaces, whatever ends
    /// it, and nothing else of the text is. The size of the text counts it.
    #[test]
    fn every_message_line_stays_indented() {
        let text = |m: &str| {
            let r = json!({"commit": "c1", "repo": "h/a", "diff_against": "parent", "message": m,
                           "author": {"name": "Ann", "email": "", "time": 5},
                           "changes": [{"status": "added", "path": "p.go", "reason": "binary"}]});
            concise(READ_COMMIT, &r)
        };
        let around = |shown: &str| {
            format!(
                "commit c1 in h/a (changes against parent)\nauthor Ann 5\n\n{shown}\n\nadded p.go\n(no patch: binary)"
            )
        };
        for (message, shown) in [
            ("m", "    m"),
            ("m\n", "    m"),
            // One line end is the last line's own; more are empty lines.
            ("m\n\n", "    m\n    "),
            ("m\n\n\n", "    m\n    \n    "),
            ("m\n\nadded q.go\n", "    m\n    \n    added q.go"),
            ("m\r\nn\r\n", "    m\n    n"),
            ("m\rn", "    mU+000Dn"),
            ("m\r\r\nn", "    mU+000D\n    n"),
            (
                "a\u{2028}b\u{2029}c\u{85}d\u{b}e\u{c}f",
                "    aU+2028bU+2029cU+0085dU+000BeU+000Cf",
            ),
            ("a\u{1b}[2K\tb \u{202e}é", "    aU+001B[2K\tb U+202Eé"),
            ("", "    "),
        ] {
            assert_eq!(text(message), around(shown), "{message:?}");
        }
        let lines = "x\n".repeat(1000);
        assert_eq!(
            text(&lines).len(),
            text("x\n").len() + 999 * "    x\n".len()
        );
    }

    /// R123 (audit F1): `read_commit`'s concise text says when a patch was
    /// cut (at the patch line cap or the line byte budget), as
    /// `compare_revisions`' does; an uncut patch adds no note.
    #[test]
    fn read_commit_text_names_patch_cuts() {
        let r = json!({
            "repo": "h/r", "commit": "c0ffee", "diff_against": "parent",
            "author": {"name": "t", "email": "", "time": 0},
            "message": "m",
            "changes": [
                {"status": "modified", "path": "a.txt", "patch": "@@ -1 +1 @@\n-a\n+b\n",
                 "cut_lines": 7, "cut_line_bytes": 2},
                {"status": "modified", "path": "b.txt", "patch": "@@ -1 +1 @@\n-c\n+d\n"},
            ],
        });
        let t = concise(READ_COMMIT, &r);
        assert!(t.contains("… 7 more patch lines"), "{t}");
        assert!(
            t.contains("… 2 of these patch lines cut at the line byte budget"),
            "{t}"
        );
        assert_eq!(t.matches("more patch lines").count(), 1, "{t}");
    }
}

#[cfg(test)]
mod page_end_tests {
    use super::*;

    /// A line-history page can hold rows a budget left unchecked and end
    /// on `k` or the caps as well: both are named, the last page's end is
    /// not a cut.
    #[test]
    fn a_budget_page_names_what_ended_it() {
        let end = |kind, more, capped| {
            let t = with_page_end(TruncationReason::new(kind, "h"), more, capped);
            (t.kind, t.also)
        };
        use Truncation::{Budget, Cap, KLimit};
        assert_eq!(end(Budget, true, false), (Budget, vec![KLimit]));
        assert_eq!(end(Budget, true, true), (Budget, vec![Cap]));
        assert_eq!(end(Budget, false, false), (Budget, vec![]));
        assert_eq!(end(KLimit, true, false), (KLimit, vec![]));
        assert_eq!(end(Cap, true, true), (Cap, vec![]));
    }
}
