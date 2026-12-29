//! `list_commits` and `read_commit` (design `history.md` §7.3, slice S4),
//! served with the other history tools on the default arm when history is
//! on.
//!
//! - **`list_commits`** walks one start (a visible ref's pinned tip, or a
//!   commit id proved usable, H1/H3) in §3.1's order (committer time
//!   descending, then id), merges included; with `path`, the non-merge
//!   commits whose diff against their parent changes it (a merge has no
//!   diff, LD-H3, so it never matches a path). `author`, `before` and
//!   `after` filter; `message` needs content search, which is off (S5), and
//!   is refused with one fixed text. Pages share one ordered run and are
//!   bound to the repo's visible tip set (H8), as S2's are.
//! - **`read_commit`** proves the commit usable (the same check as a
//!   commit id in `ref`), reads its metadata from the raw object (the
//!   canonical text form, H5 applied), then pages `compare_revisions`'
//!   rows against its first parent, or against the empty tree for a root
//!   (`CompareArgs::base_empty_tree`). A merge's diff is labelled "first
//!   parent" (I-M6). Every patch side is under the content rules (H4,
//!   `compare::fill_patch`).

use serde::Deserialize;
use serde_json::{Value, json};

use super::*;
use crate::admission::CancelToken;
use crate::compare::{self, COMPARE_DEFAULT_K, CompareArgs};
use lanternfish_core::git::history::spill::TimedOid;

/// `list_commits`.
pub const LIST_COMMITS: &str = "list_commits";
/// `read_commit`.
pub const READ_COMMIT: &str = "read_commit";

/// Most commits one `list_commits` call walks [T] (design history §3.3:
/// 200,000, interactive; S5 measures and resizes).
pub const LIST_WALK_COMMITS: usize = 200_000;
/// Most bytes of one message `read_commit` serves [T] (P21: 64 KiB
/// rendered, the rest cut with a marker, `message_cut`).
pub const MESSAGE_MAX_BYTES: usize = 64 << 10;

/// The hint of a `read_commit` answer whose message was cut (P21).
pub const MESSAGE_CUT_HINT: &str =
    "the commit message is longer than 64 KiB: message_cut marks it, and the rest is not served";
/// The hint of a `read_commit` answer whose message was cut because its
/// JSON form is much longer than its text (control characters).
pub const MESSAGE_FIT_HINT: &str = "the commit message takes more than its share of one answer: \
     message_cut marks it, and the rest is not served";
/// The hint when the message made room for a patch.
pub const MESSAGE_ROOM_HINT: &str = "the commit message is cut to leave room for a patch: \
     message_cut marks it; repeat without patch for more of it";
/// What a message keeps, by its size in JSON, when it makes room for a
/// patch.
const MESSAGE_ROOM_BYTES: usize = 4 << 10;
/// Most parents one row of `list_commits`, or `read_commit`, names.
pub const PARENTS_MAX: usize = 100;
/// Commits whose metadata is read per `cat-file --batch` while filtering.
const META_BATCH: usize = 512;
/// Most bytes of an `author` pattern.
const AUTHOR_MAX_BYTES: usize = 1024;

/// The one refusal of `message` (design history §3.3: content search over
/// history is off; S5 builds it).
pub const CONTENT_SEARCH_OFF: &str = "content search over history is off on this server";

// ------------------------------------------------------------------ args

/// `list_commits` arguments.
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ListCommitsArgs {
    /// Repo id.
    pub repo: String,
    /// A ref of repo, or a usable commit id (absent: its default branch).
    #[serde(default, rename = "ref")]
    pub ref_name: Option<String>,
    /// Regex over `name <email>` (names only with `show_emails = false`),
    /// case-insensitive.
    #[serde(default)]
    pub author: Option<String>,
    /// Committer time at or before this ISO 8601 date.
    #[serde(default)]
    pub before: Option<String>,
    /// Committer time at or after this ISO 8601 date.
    #[serde(default)]
    pub after: Option<String>,
    /// Only commits that changed this path (non-merges).
    #[serde(default)]
    pub path: Option<String>,
    /// Rows per page.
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

/// `read_commit` arguments.
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ReadCommitArgs {
    /// Repo id.
    pub repo: String,
    /// A full commit id, usable under p5-server §4.3(b).
    pub commit: String,
    /// Add a unified diff per text file.
    #[serde(default)]
    pub patch: bool,
    /// Changed paths per page.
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

/// One `list_commits` row.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ListRow {
    /// The commit and its metadata.
    #[serde(flatten)]
    pub commit: CommitRow,
    /// Parent ids, in order: the first [`PARENTS_MAX`].
    pub parents: Vec<String>,
    /// How many parents the commit has, when `parents` is cut.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub parent_count: Option<u64>,
    /// `parents` was cut at [`PARENTS_MAX`].
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub parents_cut: bool,
}

/// A `list_commits` page.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ListCommitsResults {
    /// Repo id.
    pub repo: String,
    /// Full ref name, or the commit id the walk started at.
    #[serde(rename = "ref")]
    pub ref_name: String,
    /// The path filter, when given.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
    /// The walk's first commit.
    pub indexed_commit: String,
    /// Always `"no diff"` (I-M6): merges are listed, but have no diff, so
    /// never match `path`.
    pub merges: &'static str,
    /// The commits, newest first.
    pub commits: Vec<ListRow>,
    /// Rows served by earlier pages of this chain.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub before: Option<u64>,
    /// Pass as `cursor` for the next page.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cursor: Option<String>,
}

/// A `list_commits` page's resume record (server-side, in the lease).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct ListResume {
    /// Digest of the repo's visible tip set when the chain began (H8).
    tips: String,
    /// Commits of the walk consumed so far.
    n: u64,
    /// The last consumed commit, absent before the walk begins.
    last: Option<String>,
    /// Rows served so far.
    rows: u64,
}

/// A `read_commit` page's resume record: the tip set (H8) and the
/// compare page's own record.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct ReadResume {
    tips: String,
    page: String,
}

// ------------------------------------------------------------- dates

/// Days from 1970-01-01 to `y-m-d` (proleptic Gregorian).
fn days_from_civil(y: i64, m: i64, d: i64) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = y - era * 400;
    let mp = (m + 9) % 12;
    let doy = (153 * mp + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

fn days_in_month(y: i64, m: i64) -> i64 {
    match m {
        2 if (y % 4 == 0 && y % 100 != 0) || y % 400 == 0 => 29,
        2 => 28,
        4 | 6 | 9 | 11 => 30,
        _ => 31,
    }
}

/// An ISO 8601 date (LD-H6: absolute only), as seconds since the epoch:
/// `YYYY-MM-DD` (midnight UTC), or `YYYY-MM-DDTHH:MM[:SS]` followed by
/// `Z` or a `±HH:MM` / `±HHMM` offset. Anything else, relative dates
/// included, is `None`.
pub fn parse_date(s: &str) -> Option<i64> {
    let b = s.as_bytes();
    let num = |r: std::ops::Range<usize>| -> Option<i64> {
        let t = b.get(r)?;
        if t.is_empty() || !t.iter().all(u8::is_ascii_digit) {
            return None;
        }
        std::str::from_utf8(t).ok()?.parse().ok()
    };
    if b.len() < 10 || b[4] != b'-' || b[7] != b'-' {
        return None;
    }
    let (y, m, d) = (num(0..4)?, num(5..7)?, num(8..10)?);
    if !(1..=12).contains(&m) || d < 1 || d > days_in_month(y, m) {
        return None;
    }
    let day = days_from_civil(y, m, d) * 86_400;
    if b.len() == 10 {
        return Some(day);
    }
    if b[10] != b'T' || b.len() < 16 || b[13] != b':' {
        return None;
    }
    let (hh, mi) = (num(11..13)?, num(14..16)?);
    let mut i = 16;
    let mut ss = 0;
    if b.get(i) == Some(&b':') {
        ss = num(17..19)?;
        i = 19;
    }
    if hh > 23 || mi > 59 || ss > 59 {
        return None;
    }
    let off = match &b[i..] {
        [b'Z'] => 0,
        [sign @ (b'+' | b'-'), rest @ ..] => {
            let (oh, om) = match rest {
                [a, b2, b':', c, d2] | [a, b2, c, d2] => (num_of(&[*a, *b2])?, num_of(&[*c, *d2])?),
                _ => return None,
            };
            if oh > 23 || om > 59 {
                return None;
            }
            let o = oh * 3600 + om * 60;
            if *sign == b'+' { o } else { -o }
        }
        _ => return None,
    };
    Some(day + hh * 3600 + mi * 60 + ss - off)
}

fn num_of(t: &[u8]) -> Option<i64> {
    if !t.iter().all(u8::is_ascii_digit) {
        return None;
    }
    std::str::from_utf8(t).ok()?.parse().ok()
}

fn date_arg(name: &str, v: Option<&str>) -> Result<Option<i64>, ToolError> {
    v.map(|s| {
        parse_date(s).ok_or_else(|| {
            invalid(format!(
                "{name} takes an ISO 8601 date (YYYY-MM-DD, or YYYY-MM-DDTHH:MM:SS with Z or an offset)"
            ))
            .hint("relative dates are not accepted: they would change meaning between pages")
        })
    })
    .transpose()
}

/// The text `author` matches (H5, R-3): `name <email>` as served, or the
/// served (redacted) name alone when emails are not shown, so a pattern
/// can never probe for an address.
fn author_text(m: &CommitMeta, show_emails: bool) -> String {
    if show_emails {
        format!("{} <{}>", m.author.name, m.author.email)
    } else {
        redact_ident(&m.author).name
    }
}

/// Metadata filters shared by commit listing and commit search. Filtering on
/// the displayed identity keeps email visibility consistent between the two.
pub(super) struct CommitFilter {
    before: Option<i64>,
    after: Option<i64>,
    author: Option<regex::Regex>,
}

impl CommitFilter {
    pub(super) fn new(
        before: Option<&str>,
        after: Option<&str>,
        author: Option<&str>,
        case_sensitive: bool,
    ) -> Result<Self, ToolError> {
        let before = date_arg("before", before)?;
        let after = date_arg("after", after)?;
        let author = author
            .map(|pattern| {
                if pattern.len() > AUTHOR_MAX_BYTES {
                    return Err(invalid(format!(
                        "author is at most {AUTHOR_MAX_BYTES} bytes"
                    )));
                }
                regex::RegexBuilder::new(pattern)
                    .case_insensitive(!case_sensitive)
                    .size_limit(1 << 20)
                    .build()
                    .map_err(|_| invalid("author is not a valid regular expression"))
            })
            .transpose()?;
        Ok(Self {
            before,
            after,
            author,
        })
    }

    pub(super) fn matches_date(&self, t: i64) -> bool {
        self.before.is_none_or(|v| t <= v) && self.after.is_none_or(|v| t >= v)
    }

    pub(super) fn matches_author(&self, meta: &CommitMeta, show_emails: bool) -> bool {
        self.author
            .as_ref()
            .is_none_or(|pattern| pattern.is_match(&author_text(meta, show_emails)))
    }
}

/// The full number of parents, when more than [`PARENTS_MAX`].
fn cut_parent_count(n: usize) -> Option<u64> {
    (n > PARENTS_MAX).then_some(n as u64)
}

/// The hint of `n` listed commits whose parents were cut.
fn parents_hint(n: u64) -> String {
    format!(
        "{n} listed commits have more than {PARENTS_MAX} parents: parents_cut marks them, \
         parent_count is the full number; git rev-list --parents in a clone lists them all"
    )
}

/// [`cut`] by the size of `s` in JSON: the longest prefix that takes at
/// most `max` bytes there.
fn cut_json(s: &str, max: usize) -> (String, bool) {
    let mut used = 0;
    for (i, c) in s.char_indices() {
        used += match c {
            '"' | '\\' | '\u{8}' | '\u{c}' | '\n' | '\r' | '\t' => 2,
            c if c < ' ' => 6,
            c => c.len_utf8(),
        };
        if used > max {
            return (s[..i].to_owned(), true);
        }
    }
    (s.to_owned(), false)
}

// --------------------------------------------------------- list_commits

fn list_digest(a: &ListCommitsArgs, show_emails: bool) -> [u8; 32] {
    let mut h = blake3::Hasher::new_derive_key("lanternfish-list-commits-cursor-v1");
    field(&mut h, a.repo.as_bytes());
    opt_field(&mut h, a.ref_name.as_deref());
    opt_field(&mut h, a.author.as_deref());
    opt_field(&mut h, a.before.as_deref());
    opt_field(&mut h, a.after.as_deref());
    opt_field(&mut h, a.path.as_deref());
    field(&mut h, &[u8::from(show_emails)]);
    *h.finalize().as_bytes()
}

/// `list_commits`: the commits on one start's ancestry, newest first by
/// committer time (§3.1), filtered by `author`, `before`, `after` and
/// `path`.
pub fn list_commits(
    core: &Core,
    p: &Principal,
    args: &Value,
) -> Result<Envelope<ListCommitsResults>, ToolError> {
    list_commits_with_cancel(core, p, args, &CancelToken::new(), false)
}

pub(crate) fn list_commits_with_cancel(
    core: &Core,
    p: &Principal,
    args: &Value,
    cancel: &CancelToken,
    fit_text: bool,
) -> Result<Envelope<ListCommitsResults>, ToolError> {
    // `message` needs content search (S5): one fixed refusal, before
    // anything else is read (null included: the key is the request).
    if args.get("message").is_some() {
        return Err(ToolError::new(ErrorCode::UnsupportedQuery)
            .detail("message is not available here")
            .hint(CONTENT_SEARCH_OFF));
    }
    let a: ListCommitsArgs = parse(args)?;
    let path = a.path.as_deref().map(canon::path).transpose()?;
    let k = check_k(a.k)?;
    let filter = CommitFilter::new(
        a.before.as_deref(),
        a.after.as_deref(),
        a.author.as_deref(),
        false,
    )?;
    let cfg = core.history_config();
    let digest = list_digest(&a, cfg.show_emails);
    let (ctx, resume) = match a.cursor.as_deref() {
        Some(c) => {
            let (ctx, r) = core.begin_cursor(p, c, LIST_COMMITS, &digest, a.snapshot.as_deref())?;
            let r: ListResume = serde_json::from_str(&r).map_err(|_| ToolError::internal())?;
            (ctx, Some(r))
        }
        None => (core.begin_history(p, a.snapshot.as_deref())?, None),
    };
    let chain = ctx.history_chain.as_ref().ok_or_else(ToolError::internal)?;
    let request = ListPage {
        args: &a,
        path,
        k,
        filter,
        digest,
        cancel,
        text_args: fit_text.then_some(args),
    };
    let mut env = serve_list_page(core, p, &ctx, &request, resume.as_ref()).inspect_err(|e| {
        // A cancelled page, and a page refused because another page of the
        // same chain holds it, leave the chain to the page that holds it.
        if e.code != ErrorCode::Cancelled && e.code != ErrorCode::Overloaded {
            chain
                .search
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .take();
        }
    })?;
    env.query_note = a.author.as_deref().and_then(crate::meta::query_note);
    Ok(env)
}

struct ListPage<'a> {
    args: &'a ListCommitsArgs,
    path: Option<&'a str>,
    k: u64,
    filter: CommitFilter,
    digest: [u8; 32],
    cancel: &'a CancelToken,
    /// An agent transport's arguments: the page ends where its text does.
    text_args: Option<&'a Value>,
}

/// The refusal of a page whose chain another page is still walking.
const CHAIN_BUSY: &str = "another page of this history chain is still running";

/// The chain's one archive slot, waited for without ignoring the call's own
/// cancel token or deadline (review C-L6): another page of the same chain
/// can hold it across a whole enumeration.
fn lock_chain_slot<'a>(
    chain: &'a crate::lease::HistoryChain,
    cancel: &CancelToken,
) -> Result<std::sync::MutexGuard<'a, Option<Arc<super::spill::SearchSpill>>>, ToolError> {
    loop {
        match chain.search.try_lock() {
            Ok(guard) => return Ok(guard),
            Err(std::sync::TryLockError::Poisoned(e)) => return Ok(e.into_inner()),
            Err(std::sync::TryLockError::WouldBlock) => {
                if deadline_passed(cancel)? {
                    return Err(ToolError::new(ErrorCode::Overloaded)
                        .detail(CHAIN_BUSY)
                        .hint("retry with the same cursor"));
                }
                std::thread::sleep(std::time::Duration::from_millis(5));
            }
        }
    }
}

fn deadline_passed(cancel: &CancelToken) -> Result<bool, ToolError> {
    match cancel.check() {
        Some(crate::admission::Stop::Cancelled) => Err(ToolError::new(ErrorCode::Cancelled)),
        Some(crate::admission::Stop::Deadline) => Ok(true),
        None => Ok(false),
    }
}

fn serve_list_page(
    core: &Core,
    p: &Principal,
    ctx: &Ctx,
    page: &ListPage<'_>,
    resume: Option<&ListResume>,
) -> Result<Envelope<ListCommitsResults>, ToolError> {
    use super::spill::PageRun;
    use std::time::Instant;
    let chain = ctx.history_chain.as_ref().ok_or_else(ToolError::internal)?;
    let cfg = core.history_config();
    let a = page.args;
    let path = page.path;
    let filter = &page.filter;
    if let Some(r) = resume {
        let h = ctx
            .resolve_repo(&a.repo)
            .map_err(|_| expired(CHAIN_ENDED))?;
        if r.tips != tips_digest(ctx, &h) {
            return Err(expired(CHAIN_ENDED));
        }
    }
    let st = resolve(
        core,
        ctx,
        &a.repo,
        a.ref_name.as_deref(),
        false,
        resume.is_some(),
    )?;
    let mut out = ListCommitsResults {
        repo: st.repo_name.clone(),
        ref_name: st.ref_out.clone(),
        path: path.map(str::to_owned),
        indexed_commit: st.tip.as_str().to_owned(),
        merges: "no diff",
        commits: Vec::new(),
        before: None,
        cursor: None,
    };
    let scope = (out.repo.clone(), out.ref_name.clone());
    let w = &st.walker;
    let _clock = crate::admission::ClockRun::start(
        page.cancel,
        Some(
            w.limits()
                .deadline
                .saturating_duration_since(Instant::now()),
        ),
    );
    // One archive per paging chain. Its first run appears atomically when
    // enumeration finishes. A page whose deadline passed before its walk
    // began can hold an empty archive; a walk killed at its wall cannot.
    let mut slot = lock_chain_slot(chain, page.cancel)?;
    let stored = if resume.is_some() {
        PageRun::stored(slot.as_ref().ok_or_else(|| expired(CHAIN_ENDED))?)?
    } else {
        None
    };
    let run = if let Some(stored) = stored {
        stored
    } else if deadline_passed(page.cancel)? {
        PageRun::Pending
    } else {
        let walked = match path {
            Some(path) => w.file_history(&st.tip, path.as_bytes()),
            None => w.enumerate(std::slice::from_ref(&st.tip)),
        };
        match walked {
            Ok(e) => PageRun::Fresh(e),
            // A walk killed at its wall is terminal (review C1): the next
            // page would run the same walk under the same wall and loop,
            // holding chain slots, until the chain's absolute age. So it is
            // a budget skip with no cursor, and the slot is released.
            Err(e) => {
                slot.take();
                out.before = resume.map(|r| r.rows);
                return match stop_of(e) {
                    Stop::Error(e) => Err(e),
                    Stop::Skip(r, h) => Ok(empty_answer(ctx, (&scope.0, &scope.1), r, h, out)),
                };
            }
        }
    };
    let mut start = 0;
    let mut last = None;
    let mut rows_before = 0;
    if let Some(r) = resume {
        start = usize::try_from(r.n).map_err(|_| expired(CHAIN_ENDED))?;
        // A token at position zero remains valid after another call on the
        // same chain has sealed the run. No earlier row exists to validate.
        if start > 0 {
            if start >= run.len() {
                return Err(expired(CHAIN_ENDED));
            }
            last = run.batch(w, start - 1..start)?.keys.pop();
        }
        if last.as_ref().map(|key| key.id.as_str()) != r.last.as_deref() {
            return Err(expired(CHAIN_ENDED));
        }
        rows_before = r.rows;
        out.before = Some(rows_before);
    }
    let b = ctx.budgets();
    let note = a.author.as_deref().and_then(crate::meta::query_note);
    let mut used = crate::meta::note_bytes(note);
    let mut consumed = start;
    let mut deadline = matches!(run, PageRun::Pending);
    let mut unparsed = 0u64;
    let mut capped = false;
    // Where the walk stood after each row, for a page that ends there.
    let mut after_row: Vec<(usize, TimedOid, u64)> = Vec::new();
    let total = run.len();
    let bound = start.saturating_add(LIST_WALK_COMMITS).min(total);
    'walk: while consumed < bound {
        if deadline_passed(page.cancel)? {
            deadline = true;
            break;
        }
        let end = consumed.saturating_add(META_BATCH).min(bound);
        let batch = run.batch(w, consumed..end)?;
        let ids: Vec<_> = batch
            .keys
            .iter()
            .take_while(|key| filter.after.is_none_or(|t| key.time >= t))
            .filter(|key| filter.before.is_none_or(|t| key.time <= t))
            .map(|key| key.id.clone())
            .collect();
        let mut metadata = match w.commits(&ids, &batch.reach) {
            Ok(m) => m.into_iter(),
            Err(HistoryError::Deadline) => {
                deadline = true;
                break;
            }
            Err(HistoryError::OutputCap) => {
                slot.take();
                out.commits.clear();
                return Ok(empty_answer(
                    ctx,
                    (&scope.0, &scope.1),
                    "budget",
                    BUDGET_HINT,
                    out,
                ));
            }
            Err(_) if resume.is_some() => return Err(expired(CHAIN_ENDED)),
            Err(e) => {
                return match stop_of(e) {
                    Stop::Error(e) => Err(e),
                    Stop::Skip(r, h) => {
                        out.commits.clear();
                        Ok(empty_answer(ctx, (&scope.0, &scope.1), r, h, out))
                    }
                };
            }
        };
        for key in batch.keys {
            if deadline_passed(page.cancel)? {
                deadline = true;
                break 'walk;
            }
            if filter.after.is_some_and(|t| key.time < t) {
                consumed = total;
                break 'walk;
            }
            if filter.before.is_none_or(|t| key.time <= t) {
                let (_, meta) = metadata.next().ok_or_else(ToolError::internal)?;
                match meta {
                    None => unparsed += 1,
                    Some(m) if filter.matches_author(&m, cfg.show_emails) => {
                        if out.commits.len() as u64 >= page.k {
                            break 'walk;
                        }
                        let row = ListRow {
                            commit: commit_row(&key.id, &m, cfg.show_emails, b.line_bytes),
                            parents: m
                                .parents
                                .iter()
                                .take(PARENTS_MAX)
                                .map(|p| p.as_str().to_owned())
                                .collect(),
                            parent_count: cut_parent_count(m.parents.len()),
                            parents_cut: m.parents.len() > PARENTS_MAX,
                        };
                        used += json_bytes(&row);
                        if used + CURSOR_RESERVE > b.response_bytes && !out.commits.is_empty() {
                            capped = true;
                            break 'walk;
                        }
                        out.commits.push(row);
                    }
                    Some(_) => {}
                }
            }
            consumed += 1;
            if out.commits.len() > after_row.len() {
                after_row.push((consumed, key.clone(), unparsed));
            }
            last = Some(key);
        }
    }
    let mut budget = consumed == bound && consumed < total;
    if budget
        && let Some(after) = filter.after
        && run.batch(w, consumed..consumed + 1)?.keys[0].time < after
    {
        consumed = total;
        budget = false;
    }
    budget |= deadline;
    let mut more = deadline || consumed < total;
    let budget_entry = |last: Option<&TimedOid>| {
        let mut entry = Skipped::new(
            "budget",
            SkipScope { repo: Some(scope.0.clone()), ref_name: Some(scope.1.clone()) },
            "",
            "pass results.cursor as cursor to continue the history walk, or narrow with before/after".to_owned(),
        );
        entry.walked_until = last.map(|key| key.time);
        entry
    };
    let parents_cut = |rows: &[ListRow]| rows.iter().filter(|r| r.parents_cut).count() as u64;
    // The page's `budget` entry, and the one of its rows with parents left
    // out where there is no other.
    let entries = |mut cut: Option<Skipped>, parents_cut: u64| {
        let mut extra = Vec::new();
        if parents_cut > 0 {
            let hint = parents_hint(parents_cut);
            // One entry per reason and scope is kept, with the first hint: a
            // page short in both ways says both in one.
            match &mut cut {
                Some(e) => {
                    e.count = Some(parents_cut);
                    e.suggested.hint = format!("{}; {hint}", e.suggested.hint);
                }
                None => {
                    let at = SkipScope {
                        repo: Some(scope.0.clone()),
                        ref_name: Some(scope.1.clone()),
                    };
                    let mut e = Skipped::new("budget", at, "", hint);
                    e.count = Some(parents_cut);
                    extra.push(e);
                }
            }
        }
        (cut, extra)
    };
    let mut one_row_cut = false;
    if let Some(args) = page.text_args {
        let len = out.commits.len();
        let (n, whole) = crate::tools::rows_that_fit(len, |n| {
            let whole = n == len;
            let mut o = out.clone();
            o.commits.truncate(n);
            o.cursor = (more || !whole).then(crate::search_code::cursor_placeholder);
            let (cut, extra) = entries(
                (budget && whole).then(|| budget_entry(last.as_ref())),
                parents_cut(&o.commits),
            );
            let mut env = finish(
                ctx,
                scope.clone(),
                more || !whole,
                capped || !whole,
                if whole { unparsed } else { after_row[n - 1].2 },
                cut,
                extra,
                o,
            );
            env.query_note = note;
            let v = serde_json::to_value(&env);
            v.is_ok_and(|v| crate::tools::text_fits(LIST_COMMITS, args, &v))
        });
        if n < len {
            let (at, key, bad) = after_row.swap_remove(n - 1);
            (consumed, last, unparsed) = (at, Some(key), bad);
            out.commits.truncate(n);
            (more, capped, budget) = (true, true, false);
        }
        one_row_cut = !whole && n == 1;
    }
    if more {
        if let Err(reason) = run.retain(&mut slot, &core.history_spills, &p.id, cfg) {
            slot.take();
            out.commits.clear();
            return Ok(spill_refusal(ctx, reason, out));
        }
        let r = ListResume {
            tips: tips_digest(ctx, &st.repo),
            n: consumed as u64,
            last: last.as_ref().map(|key| key.id.as_str().to_owned()),
            rows: rows_before + out.commits.len() as u64,
        };
        let r = serde_json::to_string(&r).map_err(|_| ToolError::internal())?;
        out.cursor = Some(core.put_cursor(p, ctx, LIST_COMMITS, page.digest, r)?);
    } else {
        slot.take();
    }
    let (cut, extra) = entries(
        budget.then(|| budget_entry(last.as_ref())),
        parents_cut(&out.commits),
    );
    let mut env = finish(ctx, scope.clone(), more, capped, unparsed, cut, extra, out);
    if one_row_cut {
        crate::tools::say_one_row_cut(&mut env.truncation_reason);
    }
    Ok(env)
}

// ---------------------------------------------------------- read_commit

fn read_digest(a: &ReadCommitArgs, show_emails: bool) -> [u8; 32] {
    let mut h = blake3::Hasher::new_derive_key("lanternfish-read-commit-cursor-v1");
    field(&mut h, a.repo.as_bytes());
    field(&mut h, a.commit.to_ascii_lowercase().as_bytes());
    field(&mut h, &[u8::from(a.patch)]);
    field(&mut h, &[u8::from(show_emails)]);
    *h.finalize().as_bytes()
}

/// `read_commit`: the commit's metadata (H5 applied), then its changes
/// against its first parent (a root against the empty tree), paged as
/// `compare_revisions` pages them, with patches under the content rules
/// when `patch` is set.
pub fn read_commit(
    core: &Core,
    p: &Principal,
    args: &Value,
    cancel: &CancelToken,
    fit_text: bool,
) -> Result<Envelope<Value>, ToolError> {
    let a: ReadCommitArgs = parse(args)?;
    let k = a.k.unwrap_or(COMPARE_DEFAULT_K as u64);
    if k == 0 || k > crate::search_code::MAX_K as u64 {
        return Err(invalid(format!(
            "k must be in 1..={}",
            crate::search_code::MAX_K
        )));
    }
    let cfg = core.history_config();
    let digest = read_digest(&a, cfg.show_emails);
    let (ctx, resume) = match a.cursor.as_deref() {
        Some(c) => {
            let (ctx, r) = core.begin_cursor(p, c, READ_COMMIT, &digest, a.snapshot.as_deref())?;
            let r: ReadResume = serde_json::from_str(&r).map_err(|_| ToolError::internal())?;
            (ctx, Some(r))
        }
        None => (core.begin_history(p, a.snapshot.as_deref())?, None),
    };
    let repo = ctx.resolve_repo(&a.repo)?;
    // H8 before any spawn.
    if let Some(r) = &resume
        && r.tips != tips_digest(&ctx, &repo)
    {
        return Err(expired(CHAIN_ENDED));
    }
    let repo_name = ctx.repo_name(&repo).to_owned();
    let w = walker_at(core, &ctx, ctx.history_repo_mirror(&repo)?, a.patch)?;
    let u =
        prove(&ctx, &repo, &w, &a.commit).map_err(|e| chain_end_on_resume(e, resume.is_some()))?;
    let id = u.id().as_str().to_owned();
    let skip = |reason: &'static str, hint: &'static str| {
        let results = json!({"repo": repo_name, "commit": id});
        Ok(empty_answer(&ctx, (&repo_name, &id), reason, hint, results))
    };
    let (meta, parents) = match w.commit_meta(&u) {
        Ok(Some(m)) => m,
        Ok(None) => return skip("history_unavailable", UNAVAILABLE_HINT),
        Err(e) => {
            return match stop_of(e) {
                Stop::Error(e) => Err(e),
                Stop::Skip(..) if resume.is_some() => Err(expired(CHAIN_ENDED)),
                Stop::Skip(r, h) => skip(r, h),
            };
        }
    };
    let head_rev = ctx.history_revision(&repo, &w, &u)?;
    let (base, against) = match parents.first() {
        Some(p0) => (
            ctx.history_revision(&repo, &w, p0)?,
            if parents.len() > 1 {
                "first parent"
            } else {
                "parent"
            },
        ),
        None => (ctx.empty_tree_revision(&repo), "empty tree"),
    };
    let ca = CompareArgs {
        repo: repo_name.clone(),
        base: if parents.is_empty() {
            String::new()
        } else {
            base.commit().to_owned()
        },
        head: id.clone(),
        path_glob: None,
        literal_path: None,
        patch: a.patch,
        k: Some(k as usize),
        cursor: None,
        snapshot: None,
        response_format: None,
        base_empty_tree: parents.is_empty(),
    };
    let tips = tips_digest(&ctx, &repo);
    let wrap = |page: String| {
        serde_json::to_string(&ReadResume {
            tips: tips.clone(),
            page,
        })
        .unwrap_or_default()
    };
    let b = ctx.budgets();
    let message = if cfg.show_emails {
        meta.message.clone()
    } else {
        redact_message(&meta.message)
    };
    let (message, over_text) = cut(&message, MESSAGE_MAX_BYTES);
    // At most half the answer, by its size in JSON. Text without control
    // characters at most doubles there, so it stays whole.
    let (mut message, over_json) = cut_json(&message, b.response_bytes / 2);
    let shown: Vec<_> = parents
        .iter()
        .take(PARENTS_MAX)
        .map(|p| p.id().as_str())
        .collect();
    let author = person(&meta.author, cfg.show_emails, b.line_bytes);
    let committer = person(&meta.committer, cfg.show_emails, b.line_bytes);
    let parent_count = cut_parent_count(parents.len());
    let head = |message: &str| compare::PageHead {
        bytes: json_bytes(&(&shown, &author, &committer, message)).saturating_sub(COMMIT_ALLOWANCE),
        skipped: parent_count
            .map(|_| {
                let at = SkipScope {
                    repo: Some(repo_name.clone()),
                    ref_name: Some(id.clone()),
                };
                let mut e = Skipped::new("budget", at, "", parents_hint(1));
                e.count = Some(1);
                e
            })
            .into_iter()
            .collect(),
        ..Default::default()
    };
    // Why the message is cut, if it is.
    let mut why = if over_json {
        Some(MESSAGE_FIT_HINT)
    } else {
        over_text.then_some(MESSAGE_CUT_HINT)
    };
    // The answer of a page with this message.
    let answer = |env: Envelope<compare::CompareOut>, message: &str, why: Option<&str>| {
        let c = env.results;
        let mut results = json!({
            "repo": c.repo,
            "commit": id,
            "parents": shown,
            "author": author,
            "committer": committer,
            "message": message,
            "diff_against": against,
            "base": c.base.commit,
            "change_count": c.change_count,
            "changes": c.changes,
        });
        if let Some(n) = parent_count {
            results["parent_count"] = json!(n);
            results["parents_cut"] = json!(true);
        }
        // A cut message makes the answer partial (never silently): complete is
        // false, and when nothing else cut the page the reason is the cap.
        let mut truncation_reason = env.truncation_reason;
        if let Some(hint) = why {
            results["message_cut"] = json!(true);
            truncation_reason = Some(match truncation_reason {
                Some(t) => t.and(Truncation::Cap, true),
                None => TruncationReason::new(Truncation::Cap, hint),
            });
        }
        if let Some(cur) = c.cursor {
            results["cursor"] = json!(cur);
        }
        Envelope {
            complete: env.complete && why.is_none(),
            truncation_reason,
            exact_topk: env.exact_topk,
            order: env.order,
            rank: env.rank,
            budget_profile: env.budget_profile,
            generation: env.generation,
            snapshot: env.snapshot,
            index_lag_s: env.index_lag_s,
            perm_as_of: env.perm_as_of,
            perm_staleness_s: env.perm_staleness_s,
            perm_source: env.perm_source,
            skipped: env.skipped,
            skipped_hint: env.skipped_hint,
            query_note: env.query_note,
            scope_repos: env.scope_repos,
            before: env.before,
            cursor: env.cursor,
            results,
        }
    };
    let page = |head: &compare::PageHead, message: &str, why: Option<&str>| {
        // The text is judged with the message this page is served with.
        let fits = |env: &Envelope<compare::CompareOut>| {
            serde_json::to_value(answer(env.clone(), message, why))
                .is_ok_and(|v| crate::tools::text_fits(READ_COMMIT, args, &v))
        };
        compare::page(
            core,
            p,
            &ctx,
            (READ_COMMIT, digest),
            resume.as_ref().map(|r| r.page.as_str()),
            &ca,
            repo_name.clone(),
            (&base, &head_rev),
            cancel,
            &wrap,
            head,
            fit_text.then_some(&fits as compare::PageFits<'_>),
        )
    };
    let full = head(&message);
    let mut env = page(&full, &message, why)?;
    if full.crowded.get() {
        // The first patch fits an answer but not beside this message, and
        // no argument names one file: the message gives way.
        let (less, _) = cut_json(&message, MESSAGE_ROOM_BYTES);
        let short = head(&less);
        let again = page(&short, &less, Some(MESSAGE_ROOM_HINT))?;
        if !short.crowded.get() {
            env = again;
            message = less;
            why = Some(MESSAGE_ROOM_HINT);
        }
    }
    Ok(answer(env, &message, why))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The size [`cut_json`] counts is the size the answer has.
    #[test]
    fn cut_json_counts_as_the_serializer_writes() {
        let all: String = (0..0x180)
            .filter_map(char::from_u32)
            .chain(['\u{1f600}'])
            .collect();
        let quoted = |s: &str| serde_json::to_string(s).unwrap().len() - 2;
        let full = quoted(&all);
        assert_eq!(cut_json(&all, full), (all.clone(), false));
        for max in 0..full {
            let (s, was) = cut_json(&all, max);
            assert!(was && quoted(&s) <= max, "{max}");
            let next = all[s.len()..].chars().next().unwrap();
            assert!(quoted(&format!("{s}{next}")) > max, "{max}");
        }
    }
}
