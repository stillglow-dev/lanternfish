//! The History tab and the Blame view of a file (design `history.md` §7.4,
//! roadmap 2.9; slice S3):
//! `/history?repo=…[&ref=…]&path=…[&lines=a-b][&cursor=…]` and
//! `/blame?repo=…[&ref=…]&path=…[&from=n]`.
//!
//! - **Only when history is served.** The routes exist, and the file view
//!   links to them, only when the server's tool set has history
//!   ([`crate::toolset::Toolset::has_history`]: `[history] enabled` on the
//!   default arm). With history off every page is today's bytes and these
//!   paths answer as any unknown path (`web_history.rs`).
//! - **One read path.** A page makes exactly one call of the server's own
//!   history tool through the UI transport (`file_history`,
//!   `line_history` or `blame`), as the session's principal, under the same
//!   visibility as an agent's call; it reads nothing else, and nothing from
//!   a mirror. The call is a function of the URL alone ([`history_ask`],
//!   [`blame_ask`]).
//! - **The answer as served.** Names, emails, subjects and paths are the
//!   tool's strings, escaped by [`Html::text`]; an email the server
//!   redacted (`show_emails = false`) is empty and the page shows none,
//!   derives none and links none. Times are absolute UTC.
//! - **Honest about partial answers.** The honesty panel shows the
//!   envelope (`complete`, the truncation and its hint, every `skipped[]`
//!   entry, `walked_until`, `history` coverage and `meta`); a page with no
//!   rows says whether that is the whole answer or a stop. A withheld
//!   line range says why (a merge, or a side the content rules refuse).
//! - **Pages follow the tool's cursor** (`results.cursor`, a lease-bound
//!   handle; no snapshot or generation is in any URL). A next-page link
//!   the tool refuses (`snapshot_expired`: the visible refs changed, the
//!   chain expired) is that refusal with a link to start again, never a
//!   short list. Blame pages are line windows (`from`), with no cursor.
//! - **Fail closed.** An answer whose `order` is not `history`, that
//!   carries what these pages do not read (`rank`, the envelope's
//!   `before`/`cursor`), or that does not match the request (repo, path,
//!   line window, rows) is the generic unreadable-answer page.

use std::sync::Arc;
use std::time::{Duration, Instant};

use axum::extract::{Request, State};
use axum::response::Response;
use serde_json::{Value, json};

use crate::web::html::{self, AssetPaths, Html};
use crate::web::lex::Lexer;
use crate::web::search::typed_number;
use crate::web::session::mask;
use crate::web::url::{BlameParams, FileParams, HistoryParams, decode_query, parse_lines};
use crate::web::view::{
    BlameOut, Envelope, FileHistoryOut, LineHistoryOut, OrderV, PersonV, ToolErr, honesty_panel,
    path_cut_note, person_error, person_error_as, status_of, utc,
};
use crate::web::{UiState, page, require_session, run_timed, see_other, timed};

/// Commits asked per History page [T] (the tool's default; its maximum is
/// 200).
pub const HISTORY_K: u64 = 50;

/// What `merges` must say (I-M6); any other value fails the page closed.
const NO_DIFF: &str = "no diff";

/// The page of an answer these pages cannot show (pure text: it names no
/// field, value or count of the answer).
const UNREADABLE: &str = "<section class=\"error\" role=\"alert\"><h2>Internal error</h2><p class=\"meta\">error code <code>internal</code></p><p>The response could not be shown.</p></section>";

/// What a request asks, once checked (pure).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Ask {
    /// A request the page refuses itself: the message.
    Bad(&'static str),
    /// The tool and its arguments.
    Call(&'static str, Value),
}

/// What a page shows.
#[derive(Debug, Clone, Copy)]
pub enum Outcome<'a> {
    /// The request alone decided the page ([`Ask::Bad`]).
    Asked,
    /// The envelope JSON.
    Ok(&'a Value),
    /// `(status, {"error": …})`.
    Err(u16, &'a Value),
}

fn base_args(repo: &str, rf: Option<&str>, path: &str) -> Value {
    let mut a = json!({"repo": repo, "path": path});
    if let Some(r) = rf {
        a["ref"] = json!(r);
    }
    a
}

/// What the tools read from (S4): `at`, the commit a pinned file view
/// showed, as a commit id in their `ref`; else the request's `ref`.
/// `Err` when `at` is not spelled as a full commit id.
fn tool_ref<'a>(rf: Option<&'a str>, at: Option<&'a str>) -> Result<Option<&'a str>, ()> {
    match at {
        Some(c) if crate::core::looks_like_commit(c) => Ok(Some(c)),
        Some(_) => Err(()),
        None => Ok(rf),
    }
}

/// The ref the answer must name: `at` in lowercase (the tools answer a
/// commit id so), else the request's `ref`.
fn asked_ref(rf: Option<&str>, at: Option<&str>) -> Option<String> {
    match at {
        Some(c) => Some(c.to_ascii_lowercase()),
        None => rf.map(str::to_string),
    }
}

const BAD_AT: &str = "at must be a full commit id.";

/// The call a History page makes (pure: a function of the URL alone).
pub fn history_ask(p: &HistoryParams) -> Ask {
    let (Some(repo), Some(path)) = (&p.repo, &p.path) else {
        return Ask::Bad("A repository and a path are needed.");
    };
    let Ok(rf) = tool_ref(p.ref_name.as_deref(), p.at.as_deref()) else {
        return Ask::Bad(BAD_AT);
    };
    let mut a = base_args(repo, rf, path);
    a["k"] = json!(HISTORY_K);
    let tool = match &p.lines {
        Some(l) => {
            let Some((s, e)) = parse_lines(l) else {
                return Ask::Bad("lines must be a line number n or a range a-b (1-based, a <= b).");
            };
            a["start_line"] = json!(s);
            a["end_line"] = json!(e);
            crate::history::LINE_HISTORY
        }
        None => crate::history::FILE_HISTORY,
    };
    if let Some(c) = &p.cursor {
        a["cursor"] = json!(c);
    }
    Ask::Call(tool, a)
}

/// The call a Blame page makes (pure). `from` goes to the tool verbatim
/// (a number, or the string for the tool to refuse).
pub fn blame_ask(p: &BlameParams) -> Ask {
    let (Some(repo), Some(path)) = (&p.repo, &p.path) else {
        return Ask::Bad("A repository and a path are needed.");
    };
    let Ok(rf) = tool_ref(p.ref_name.as_deref(), p.at.as_deref()) else {
        return Ask::Bad(BAD_AT);
    };
    let mut a = base_args(repo, rf, path);
    a["start_line"] = match &p.from {
        Some(f) => typed_number(f),
        None => json!(1),
    };
    Ask::Call(crate::history::BLAME, a)
}

// ------------------------------------------------------------ fit checks

/// The envelope fields these pages do not read are absent, and `order`
/// is `history`.
pub(super) fn envelope_fits<T>(e: &Envelope<T>) -> bool {
    e.order == OrderV::History
        && e.rank.is_none()
        && e.before.is_none()
        && e.cursor.is_none()
        && e.meta.as_ref().is_none_or(|m| m.merges == NO_DIFF)
}

/// The answer is about what was asked: the same repo and path, and its
/// `before` present exactly on a page reached with a cursor.
fn same_file(asked: (&str, &str), got: (&str, &str)) -> bool {
    asked == got
}

/// The answer's full ref name is the one asked for: with a `ref`, equal to
/// it or ending in `/` and it (a short name the tool resolved); without
/// one, or with `HEAD` (the tools' default), a `refs/` name. Anything else
/// would render one ref's history under links that name another.
pub(super) fn ref_fits(asked: Option<&str>, got: &str) -> bool {
    match asked.filter(|a| !a.is_empty() && *a != "HEAD") {
        Some(a) => got == a || got.strip_suffix(a).is_some_and(|h| h.ends_with('/')),
        None => got.starts_with("refs/"),
    }
}

fn history_fits(p: &HistoryParams, e: &Envelope<FileHistoryOut>) -> bool {
    let r = &e.results;
    envelope_fits(e)
        && r.merges == NO_DIFF
        && same_file(
            (
                p.repo.as_deref().unwrap_or(""),
                p.path.as_deref().unwrap_or(""),
            ),
            (&r.repo, &r.path),
        )
        && ref_fits(
            asked_ref(p.ref_name.as_deref(), p.at.as_deref()).as_deref(),
            &r.ref_name,
        )
        && r.before.is_some() == p.cursor.is_some()
}

fn lines_fit(p: &HistoryParams, e: &Envelope<LineHistoryOut>) -> bool {
    let r = &e.results;
    let Some((s, t)) = p.lines.as_deref().and_then(parse_lines) else {
        return false;
    };
    envelope_fits(e)
        && r.merges == NO_DIFF
        && same_file(
            (
                p.repo.as_deref().unwrap_or(""),
                p.path.as_deref().unwrap_or(""),
            ),
            (&r.repo, &r.path),
        )
        && ref_fits(
            asked_ref(p.ref_name.as_deref(), p.at.as_deref()).as_deref(),
            &r.ref_name,
        )
        && r.before.is_some() == p.cursor.is_some()
        && r.start_line == s
        && r.end_line >= s
        && r.end_line <= t
        && r.commits
            .iter()
            .all(|c| c.ranges.is_some() != c.reason.is_some())
}

fn blame_fits(p: &BlameParams, e: &Envelope<BlameOut>) -> bool {
    let r = &e.results;
    let from = match &p.from {
        Some(f) => f.parse::<u64>().ok(),
        None => Some(1),
    };
    let consecutive = r
        .lines
        .iter()
        .enumerate()
        .all(|(i, l)| l.line == r.start_line + i as u64);
    let last = r
        .lines
        .last()
        .map_or(r.start_line.wrapping_sub(1), |l| l.line);
    let named: std::collections::BTreeSet<&str> =
        r.lines.iter().map(|l| l.commit.as_str()).collect();
    let listed: std::collections::BTreeSet<&str> = r.commits.keys().map(String::as_str).collect();
    envelope_fits(e)
        && same_file(
            (
                p.repo.as_deref().unwrap_or(""),
                p.path.as_deref().unwrap_or(""),
            ),
            (&r.repo, &r.path),
        )
        && ref_fits(
            asked_ref(p.ref_name.as_deref(), p.at.as_deref()).as_deref(),
            &r.ref_name,
        )
        && from == Some(r.start_line)
        && consecutive
        && r.end_line == last
        && r.end_line <= r.total_lines
        && named == listed
}

// ------------------------------------------------------------- rendering

/// Which tab a page is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Tab {
    History,
    Lines,
    Blame,
}

/// The file's tabs: Code, History, Blame (and the lines' history when
/// that is the page). Links carry the request's own `repo`, `ref` and
/// `path`.
fn tabs(
    h: &mut Html,
    repo: &str,
    (rf, pin): (Option<&str>, Option<&str>),
    path: &str,
    at: Tab,
    lines: Option<&str>,
) {
    let file = FileParams {
        repo: Some(repo.to_string()),
        ref_name: rf.map(str::to_string),
        path: Some(path.to_string()),
        at: pin.map(str::to_string),
        ..Default::default()
    };
    let hist = HistoryParams {
        repo: Some(repo.to_string()),
        ref_name: rf.map(str::to_string),
        path: Some(path.to_string()),
        at: pin.map(str::to_string),
        ..Default::default()
    };
    let blame = BlameParams {
        repo: Some(repo.to_string()),
        ref_name: rf.map(str::to_string),
        path: Some(path.to_string()),
        at: pin.map(str::to_string),
        from: None,
    };
    h.raw("<p class=\"navtabs\"><a")
        .attr("href", &file.url())
        .raw(">Code</a> · ");
    if at == Tab::History {
        h.raw("<strong aria-current=\"page\">History</strong>");
    } else {
        h.raw("<a").attr("href", &hist.url()).raw(">History</a>");
    }
    h.raw(" · ");
    if at == Tab::Blame {
        h.raw("<strong aria-current=\"page\">Blame</strong>");
    } else {
        h.raw("<a").attr("href", &blame.url()).raw(">Blame</a>");
    }
    if at == Tab::Lines {
        h.raw(" · <strong aria-current=\"page\">History of lines ")
            .text(lines.unwrap_or(""))
            .raw("</strong>");
    }
    h.raw("</p>");
}

pub(super) fn open_page(
    h: &mut Html,
    title: &str,
    assets: &AssetPaths,
    signed_in: Option<(&str, &str)>,
) {
    html::open(
        h,
        &html::Frame {
            title,
            signed_in,
            query: Some(""),
            refs: &[],
            section: html::Section::Repos,
            scope: None,
        },
        assets,
    );
}

/// The page heading: the answer's repo and path when there is one, else
/// the request's path.
fn heading(h: &mut Html, repo: Option<&str>, (rf, pin): (Option<&str>, Option<&str>), path: &str) {
    h.raw("<h1 class=\"fh\">");
    match repo {
        Some(r) => crate::web::browse::crumbs(h, r, rf, pin, path, true, true),
        None => {
            h.raw("<span class=\"path\">").text(path).raw("</span>");
        }
    }
    h.raw("</h1>");
}

fn short(id: &str) -> String {
    id.chars().take(12).collect()
}

/// A commit id: the short form, the full id as its title.
pub(super) fn commit_id(h: &mut Html, id: &str) {
    h.raw("<code")
        .attr("title", id)
        .raw(">")
        .text(&short(id))
        .raw("</code>");
}

/// A history row's commit, linked to its commit page with patches on: the
/// commit's changes against its first parent, or the empty tree for a
/// root (R89; design history §325 wants the file selected too, which needs
/// a tool change, so that is deferred).
fn commit_page_link(h: &mut Html, repo: &str, id: &str) {
    let href = crate::web::url::link(
        "/commit",
        &[("repo", repo), ("commit", id), ("patch", "true")],
    );
    h.raw("<a").attr("href", &href).raw(">");
    commit_id(h, id);
    h.raw("</a>");
}

/// The compare page for one file between two commits (R89): `base` and
/// `head` are ids a tool answer gave for this repository, and the page
/// checks them again as the session principal. `None` when `path` is not
/// one the compare page can select.
pub(super) fn compare_file_href(repo: &str, base: &str, head: &str, path: &str) -> Option<String> {
    crate::canon::path(path).ok()?;
    Some(crate::web::url::link(
        "/compare",
        &[
            ("repo", repo),
            ("base", base),
            ("head", head),
            ("path", path),
        ],
    ))
}

/// A person as served: the name, the email when the server gave one, and
/// the time with its recorded zone.
pub(super) fn person(h: &mut Html, p: &PersonV) {
    h.raw("<span>").text(&p.name).raw("</span>");
    if !p.email.is_empty() {
        h.raw(" <span class=\"meta\">&lt;")
            .text(&p.email)
            .raw("&gt;</span>");
    }
    if p.cut {
        h.raw(" <span class=\"meta\">(cut at the line length budget)</span>");
    }
    h.raw("<br><span class=\"meta\">")
        .text(&utc(p.time))
        .raw(" (recorded zone ")
        .text(&p.tz)
        .raw(")</span>");
}

pub(super) fn subject(h: &mut Html, s: &str, cut: bool) {
    h.text(s);
    if cut {
        h.raw(" <span class=\"meta\">(cut at the line length budget)</span>");
    }
}

/// Why a line-history row has no ranges, in words (the reason code is
/// shown next to it).
fn withheld_words(reason: &str) -> &'static str {
    match reason {
        "merge" => "a merge: merges have no diff, so no line ranges are shown",
        "binary" => "not shown: a side of the file is not text",
        "file_too_large" => "not shown: a side of the file is too large",
        "excluded_by_config" => "not shown: a side of the file is excluded by the server's rules",
        "not_checked" => "not shown: the change could not be checked",
        "budget" => "not shown: more line ranges than one answer holds",
        _ => "not shown",
    }
}

/// One table of commit rows (both history kinds): commit, subject,
/// author, committer, and with `lines` the ranges each changed.
fn rows_head(h: &mut Html, lines: bool) {
    h.raw("<table class=\"list\"><thead><tr><th scope=\"col\">commit</th><th scope=\"col\">subject</th><th scope=\"col\">author</th><th scope=\"col\">committer</th>");
    if lines {
        h.raw("<th scope=\"col\">lines changed</th>");
    }
    h.raw("</tr></thead><tbody>");
}

/// Where this page is in the history, and the links to the next and
/// first pages: plain links, no JavaScript.
fn pages(h: &mut Html, p: &HistoryParams, before: u64, n: u64, next: Option<&str>) {
    if before == 0 && next.is_none() {
        return;
    }
    h.raw("<p class=\"more\">");
    if n > 0 {
        h.raw("This page shows commits ")
            .num(before + 1)
            .raw(" to ")
            .num(before + n)
            .raw(".");
    } else {
        h.raw("This page shows no commits.");
    }
    if let Some(c) = next {
        let mut np = p.clone();
        np.cursor = Some(c.to_string());
        h.raw(" <a rel=\"next\"")
            .attr("href", &np.url())
            .raw(">Next page</a>");
    }
    if p.cursor.is_some() {
        h.raw(" <a")
            .attr("href", &p.first_page().url())
            .raw(">First page</a>");
    }
    h.raw("</p>");
}

/// Nothing listed: the whole answer, or a stop the panel explains.
fn none_listed(h: &mut Html, complete: bool, what: &'static str) {
    if complete {
        h.raw("<p class=\"empty\">No commit on this ref's history changed ")
            .raw(what)
            .raw(".</p>");
    } else {
        h.raw("<p class=\"empty\">No commits are shown, and the answer is incomplete: see above for why.</p>");
    }
}

fn file_history_body(h: &mut Html, p: &HistoryParams, e: &Envelope<FileHistoryOut>) {
    let r = &e.results;
    h.raw("<p class=\"meta\">The commits on <code>")
        .text(&r.ref_name)
        .raw("</code> at ");
    commit_id(h, &r.indexed_commit);
    h.raw(
        " that changed this path, newest first by committer time. Merges are not listed (merges: ",
    )
    .text(&r.merges)
    .raw(").</p>");
    let before = r.before.unwrap_or(0);
    let n = r.commits.len() as u64;
    let shown = if n == 0 {
        "no commits".to_string()
    } else {
        format!("commits {} to {}", before + 1, before + n)
    };
    honesty_panel(h, e, &shown, false);
    if r.commits.is_empty() {
        none_listed(h, e.complete, "this path");
    } else {
        rows_head(h, false);
        for c in &r.commits {
            h.raw("<tr><td>");
            commit_page_link(h, &r.repo, &c.commit);
            h.raw("</td><td>");
            subject(h, &c.subject, c.subject_cut);
            h.raw("</td><td>");
            person(h, &c.author);
            h.raw("</td><td>");
            person(h, &c.committer);
            h.raw("</td></tr>");
        }
        h.raw("</tbody></table>");
    }
    pages(h, p, before, n, r.cursor.as_deref());
}

fn line_history_body(h: &mut Html, p: &HistoryParams, e: &Envelope<LineHistoryOut>) {
    let r = &e.results;
    h.raw("<p class=\"meta\">The commits on <code>")
        .text(&r.ref_name)
        .raw("</code> at ");
    commit_id(h, &r.indexed_commit);
    h.raw(" that changed lines ")
        .num(r.start_line)
        .raw("–")
        .num(r.end_line)
        .raw(", in git's line-log order, with the line ranges before (−) and after (+) each change. Renames are not followed. Merges: ")
        .text(&r.merges)
        .raw(".</p>");
    let before = r.before.unwrap_or(0);
    let n = r.commits.len() as u64;
    let shown = if n == 0 {
        "no commits".to_string()
    } else {
        format!("commits {} to {}", before + 1, before + n)
    };
    honesty_panel(h, e, &shown, false);
    if r.commits.is_empty() {
        none_listed(h, e.complete, "these lines");
    } else {
        rows_head(h, true);
        for c in &r.commits {
            h.raw("<tr><td>");
            commit_page_link(h, &r.repo, &c.commit);
            h.raw("</td><td>");
            subject(h, &c.subject, c.subject_cut);
            h.raw("</td><td>");
            person(h, &c.author);
            h.raw("</td><td>");
            person(h, &c.committer);
            h.raw("</td><td>");
            match (&c.ranges, &c.reason) {
                (Some(rs), _) => {
                    h.raw("<code>");
                    for (i, x) in rs.iter().enumerate() {
                        if i > 0 {
                            h.raw(", ");
                        }
                        h.raw("−")
                            .num(x.old_start)
                            .raw(",")
                            .num(x.old_len)
                            .raw(" +")
                            .num(x.new_start)
                            .raw(",")
                            .num(x.new_len);
                    }
                    h.raw("</code>");
                }
                (None, why) => {
                    let why = why.as_deref().unwrap_or("");
                    h.raw("<span class=\"meta\">")
                        .raw(withheld_words(why))
                        .raw(" (<code>")
                        .text(why)
                        .raw("</code>)</span>");
                }
            }
            h.raw("</td></tr>");
        }
        h.raw("</tbody></table>");
    }
    pages(h, p, before, n, r.cursor.as_deref());
}

/// The way back from a refused next-page link: keyed by the request and
/// the code alone.
fn restart(h: &mut Html, p: &HistoryParams, code: &str) {
    if p.cursor.is_some() && matches!(code, "snapshot_expired" | "invalid_argument") {
        h.raw("<p class=\"more\">This next-page link no longer works: the history it continued cannot be continued (the refs you can read changed, or the link expired, or it was made for someone else). Nothing after the earlier pages is shown. <a")
            .attr("href", &p.first_page().url())
            .raw(">Start again from the first page</a>.</p>");
    }
}

fn bad(h: &mut Html, m: &'static str) {
    h.raw("<section class=\"error\" role=\"alert\"><h2>Bad request</h2><p>")
        .raw(m)
        .raw("</p></section>");
}

/// Render a History page (pure). Returns the status and the HTML.
pub fn render_history(
    p: &HistoryParams,
    o: Outcome<'_>,
    assets: &AssetPaths,
    signed_in: Option<(&str, &str)>,
) -> (u16, String) {
    let mut h = Html::new();
    let path = p.path.as_deref().unwrap_or("");
    let title = format!("History of {path}");
    open_page(&mut h, &title, assets, signed_in);
    let ask = history_ask(p);
    let tab = if p.lines.is_some() {
        Tab::Lines
    } else {
        Tab::History
    };
    let status = match o {
        Outcome::Asked => {
            heading(&mut h, None, (None, None), path);
            match ask {
                Ask::Bad(m) => bad(&mut h, m),
                Ask::Call(..) => bad(&mut h, "This page needs a repository and a path."),
            }
            400
        }
        Outcome::Err(status, v) => {
            heading(&mut h, None, (None, None), path);
            if let Some(repo) = &p.repo {
                tabs(
                    &mut h,
                    repo,
                    (p.ref_name.as_deref(), p.at.as_deref()),
                    path,
                    tab,
                    p.lines.as_deref(),
                );
            }
            match ToolErr::of(v) {
                Some(e) if e.code == "snapshot_expired" => {
                    // Not "reload": a next-page link fails the same way
                    // again, and a first page is read afresh.
                    person_error_as(
                        &mut h,
                        &e,
                        if p.cursor.is_some() {
                            "This next page cannot be shown: the history it continued can no longer be continued as it was."
                        } else {
                            "The history could not be read just now. Try again."
                        },
                    );
                    restart(&mut h, p, &e.code);
                }
                Some(e) => {
                    person_error(&mut h, &e);
                    restart(&mut h, p, &e.code);
                }
                None => {
                    h.raw(crate::web::view::INTERNAL);
                }
            }
            call_block(&mut h, &ask);
            status
        }
        Outcome::Ok(v) => {
            let shown = if p.lines.is_some() {
                serde_json::from_value::<Envelope<LineHistoryOut>>(v.clone())
                    .ok()
                    .filter(|e| lines_fit(p, e))
                    .map(|e| {
                        let r = &e.results;
                        heading(
                            &mut h,
                            Some(&r.repo),
                            (p.ref_name.as_deref(), p.at.as_deref()),
                            &r.path,
                        );
                        tabs(
                            &mut h,
                            &r.repo,
                            (p.ref_name.as_deref(), p.at.as_deref()),
                            &r.path,
                            tab,
                            p.lines.as_deref(),
                        );
                        line_history_body(&mut h, p, &e);
                    })
            } else {
                serde_json::from_value::<Envelope<FileHistoryOut>>(v.clone())
                    .ok()
                    .filter(|e| history_fits(p, e))
                    .map(|e| {
                        let r = &e.results;
                        heading(
                            &mut h,
                            Some(&r.repo),
                            (p.ref_name.as_deref(), p.at.as_deref()),
                            &r.path,
                        );
                        tabs(
                            &mut h,
                            &r.repo,
                            (p.ref_name.as_deref(), p.at.as_deref()),
                            &r.path,
                            tab,
                            None,
                        );
                        file_history_body(&mut h, p, &e);
                    })
            };
            match shown {
                Some(()) => 200,
                None => {
                    heading(&mut h, None, (None, None), path);
                    h.raw(UNREADABLE);
                    call_block(&mut h, &ask);
                    500
                }
            }
        }
    };
    html::close(&mut h);
    (status, h.finish())
}

fn call_block(h: &mut Html, ask: &Ask) {
    if let Ask::Call(tool, a) = ask {
        crate::web::copy::block(h, tool, a, None);
    }
}

/// After a path that is not valid UTF-8, as shown.
const PATH_LOSSY: &str = " (path not valid UTF-8, shown with U+FFFD)";

/// The window links of a Blame page: the previous `window` lines and the
/// lines after this window.
fn blame_pager(h: &mut Html, p: &BlameParams, r: &BlameOut, window: u64, open: &'static str) {
    let prev = r.start_line > 1;
    let next = r.end_line < r.total_lines && !r.lines.is_empty();
    if !prev && !next {
        return;
    }
    h.raw(open);
    if prev {
        let mut b = p.clone();
        b.from = Some(r.start_line.saturating_sub(window).max(1).to_string());
        h.raw("<a")
            .attr("href", &b.url())
            .raw(">Previous lines</a> ");
    }
    h.raw("<span>lines ")
        .num(r.start_line)
        .raw("–")
        .num(r.end_line)
        .raw(" of ")
        .num(r.total_lines)
        .raw("</span>");
    if next {
        let mut b = p.clone();
        b.from = Some((r.end_line + 1).to_string());
        h.raw(" <a").attr("href", &b.url()).raw(">Next lines</a>");
    }
    h.raw("</nav>");
}

fn blame_body(h: &mut Html, p: &BlameParams, e: &Envelope<BlameOut>, window: u64) {
    let r = &e.results;
    h.raw("<p class=\"meta\">Each line of <code>")
        .text(&r.ref_name)
        .raw("</code> at ");
    commit_id(h, &r.indexed_commit);
    h.raw(" with the commit that last changed it. Whole-file renames are followed; moved or copied lines are not.</p>");
    let shown = if r.lines.is_empty() {
        if r.total_lines == 0 {
            "empty file".to_string()
        } else {
            format!("no lines shown of {}", r.total_lines)
        }
    } else {
        format!("lines {}–{} of {}", r.start_line, r.end_line, r.total_lines)
    };
    honesty_panel(h, e, &shown, false);
    if r.lines.is_empty() {
        h.raw("<p class=\"empty\">")
            .raw(if r.total_lines == 0 {
                "This file is empty."
            } else {
                "No lines are shown, and the answer is incomplete: see above for why."
            })
            .raw("</p>");
        return;
    }
    let file = FileParams {
        repo: p.repo.clone(),
        ref_name: p.ref_name.clone(),
        path: p.path.clone(),
        at: p.at.clone(),
        ..Default::default()
    };
    let line_link = |n: u64| {
        let mut f = file.clone();
        f.lines = Some(n.to_string());
        format!("{}#L{n}", f.url())
    };
    h.raw("<div class=\"codebox\">");
    blame_pager(
        h,
        p,
        r,
        window,
        "<nav class=\"pager\" aria-label=\"Lines, top\">",
    );
    if r.lines.iter().any(|l| l.text_lossy) {
        crate::web::view::lossy_note(h);
    }
    h.raw("<table class=\"code file\"><tbody>");
    let mut lx = Lexer::for_path(&r.path);
    let any_cut = r.lines.iter().any(|l| l.cut);
    let mut prev: Option<&str> = None;
    for l in &r.lines {
        let mut title = format!("line {} in {}", l.orig_line, short(&l.commit));
        if let Some(op) = &l.orig_path {
            title.push_str(" at ");
            title.push_str(op);
            if l.orig_path_cut {
                title.push_str(" (path cut)");
            }
            if l.orig_path_lossy {
                title.push_str(PATH_LOSSY);
            }
        }
        h.raw("<tr")
            .attr("id", &format!("L{}", l.line))
            .raw("><td class=\"meta\"")
            .attr("title", &title)
            .raw(">");
        if prev != Some(l.commit.as_str())
            && let Some(c) = r.commits.get(&l.commit)
        {
            h.raw("<a")
                .attr("href", &format!("#c-{}", l.commit))
                .raw(">");
            commit_id(h, &l.commit);
            h.raw("</a> ").text(&c.author.name).raw(" · ");
            let day: String = utc(c.author.time).chars().take(10).collect();
            h.text(&day);
        }
        prev = Some(l.commit.as_str());
        h.raw("</td><th scope=\"row\"><a")
            .attr("href", &line_link(l.line))
            .raw(">")
            .num(l.line)
            .raw("</a></th><td><code>");
        let text = crate::web::file::crlf(&l.text);
        match lx.as_mut() {
            Some(lx) => {
                if any_cut {
                    lx.reset();
                }
                let spans = lx.line(text);
                h.text_spans(text, &spans, "</span>");
            }
            None => {
                h.text(text);
            }
        }
        h.raw("</code>");
        if l.cut {
            h.raw(" <span class=\"meta\">(cut at the line length budget)</span>");
        }
        h.raw("</td></tr>");
    }
    h.raw("</tbody></table>");
    blame_pager(
        h,
        p,
        r,
        window,
        "<nav class=\"pager\" aria-label=\"Lines, bottom\">",
    );
    h.raw("</div>");
    // Every commit the window names, in order of first appearance.
    h.raw("<h2 class=\"navh\">Commits on this page</h2>");
    rows_head_blame(h);
    let mut seen: Vec<&str> = Vec::new();
    for l in &r.lines {
        if seen.contains(&l.commit.as_str()) {
            continue;
        }
        seen.push(&l.commit);
        let Some(c) = r.commits.get(&l.commit) else {
            continue;
        };
        h.raw("<tr")
            .attr("id", &format!("c-{}", l.commit))
            .raw("><td>");
        commit_page_link(h, &r.repo, &l.commit);
        h.raw("</td><td>");
        subject(h, &c.subject, false);
        h.raw("</td><td>");
        person(h, &c.author);
        h.raw("</td><td>");
        person(h, &c.committer);
        h.raw("</td><td>");
        if c.boundary {
            h.raw("<span class=\"meta\">the first commit of this history (no parent)</span>");
        }
        if let Some(pv) = &c.previous {
            if c.boundary {
                h.raw(" ");
            }
            commit_id(h, &pv.commit);
            h.raw(" at <span class=\"path\">")
                .text(&pv.path)
                .raw("</span>");
            path_cut_note(h, pv.path_cut);
            if pv.path_lossy {
                h.raw(PATH_LOSSY);
            }
            // The file's change in this commit, on the compare page (R89):
            // the path this commit gives it, against `previous`.
            let here = l.orig_path.as_deref().unwrap_or(&r.path);
            // A path that was cut or altered names another file, or none:
            // no link.
            if !l.orig_path_cut
                && !l.orig_path_lossy
                && let Some(href) = compare_file_href(&r.repo, &pv.commit, &l.commit, here)
            {
                h.raw(" · <a").attr("href", &href).raw(">Compare</a>");
                if pv.path != here {
                    h.raw(" <span class=\"meta\">(renamed in this commit: the comparison selects <span class=\"path\">")
                        .text(here)
                        .raw("</span> only, so it shows the file as added)</span>");
                }
            }
        }
        h.raw("</td></tr>");
    }
    h.raw("</tbody></table>");
}

fn rows_head_blame(h: &mut Html) {
    h.raw("<table class=\"list\"><thead><tr><th scope=\"col\">commit</th><th scope=\"col\">subject</th><th scope=\"col\">author</th><th scope=\"col\">committer</th><th scope=\"col\">before it</th></tr></thead><tbody>");
}

/// Render a Blame page (pure). `window`: the server's `blame_max_lines`,
/// for the "Previous lines" link.
pub fn render_blame(
    p: &BlameParams,
    o: Outcome<'_>,
    window: u64,
    assets: &AssetPaths,
    signed_in: Option<(&str, &str)>,
) -> (u16, String) {
    let mut h = Html::new();
    let path = p.path.as_deref().unwrap_or("");
    let title = format!("Blame of {path}");
    open_page(&mut h, &title, assets, signed_in);
    let ask = blame_ask(p);
    let status = match o {
        Outcome::Asked => {
            heading(&mut h, None, (None, None), path);
            match ask {
                Ask::Bad(m) => bad(&mut h, m),
                Ask::Call(..) => bad(&mut h, "This page needs a repository and a path."),
            }
            400
        }
        Outcome::Err(status, v) => {
            heading(&mut h, None, (None, None), path);
            if let Some(repo) = &p.repo {
                tabs(
                    &mut h,
                    repo,
                    (p.ref_name.as_deref(), p.at.as_deref()),
                    path,
                    Tab::Blame,
                    None,
                );
            }
            match ToolErr::of(v) {
                Some(e) if e.code == "snapshot_expired" => person_error_as(
                    &mut h,
                    &e,
                    "The history could not be read just now. Try again.",
                ),
                Some(e) => person_error(&mut h, &e),
                None => {
                    h.raw(crate::web::view::INTERNAL);
                }
            }
            call_block(&mut h, &ask);
            status
        }
        Outcome::Ok(v) => match serde_json::from_value::<Envelope<BlameOut>>(v.clone()) {
            Ok(e) if blame_fits(p, &e) => {
                let r = &e.results;
                heading(
                    &mut h,
                    Some(&r.repo),
                    (p.ref_name.as_deref(), p.at.as_deref()),
                    &r.path,
                );
                tabs(
                    &mut h,
                    &r.repo,
                    (p.ref_name.as_deref(), p.at.as_deref()),
                    &r.path,
                    Tab::Blame,
                    None,
                );
                blame_body(&mut h, p, &e, window);
                200
            }
            _ => {
                heading(&mut h, None, (None, None), path);
                h.raw(UNREADABLE);
                call_block(&mut h, &ask);
                500
            }
        },
    };
    html::close(&mut h);
    (status, h.finish())
}

// --------------------------------------------------------------- handlers

pub(super) fn bad_query(st: &UiState, who: Option<(&str, &str)>) -> Response {
    let mut h = Html::new();
    open_page(&mut h, "Bad request", &st.assets, who);
    h.raw("<h1>Bad request</h1><p>The address is not a valid query string.</p>");
    html::close(&mut h);
    page(400, h.finish())
}

/// `GET /history` (registered only when history is served).
pub(crate) async fn history_page(State(st): State<Arc<UiState>>, req: Request) -> Response {
    let t0 = Instant::now();
    let s = match require_session(&st, req.headers()) {
        Ok(s) => s,
        Err(n) => return n.answer(&st, req.uri()),
    };
    let csrf = mask(&s.csrf);
    let who = Some((s.display(), csrf.as_str()));
    let Ok(pairs) = decode_query(req.uri().query().unwrap_or("")) else {
        return timed(bad_query(&st, who), t0, Duration::ZERO);
    };
    let p = HistoryParams::from_pairs(&pairs);
    if crate::web::url::empty_ref(&pairs) {
        return see_other(&p.url());
    }
    let Ask::Call(tool, args) = history_ask(&p) else {
        let (status, body) = render_history(&p, Outcome::Asked, &st.assets, who);
        return timed(page(status, body), t0, Duration::ZERO);
    };
    let (r, spent) = run_timed(&st, s.principal.clone(), move |call| call(tool, &args)).await;
    let (status, body) = match &r.and_then(|x| x) {
        Ok(o) => {
            let out = render_history(&p, Outcome::Ok(o), &st.assets, who);
            if out.0 == 500 {
                // Operator log only: a fixed text, never the request or a row.
                eprintln!("web /history: {tool} answer refused: it does not fit the request");
            }
            out
        }
        Err(e) => render_history(
            &p,
            Outcome::Err(status_of(e.code), &e.to_json()),
            &st.assets,
            who,
        ),
    };
    timed(page(status, body), t0, spent)
}

/// `GET /blame` (registered only when history is served).
pub(crate) async fn blame_page(State(st): State<Arc<UiState>>, req: Request) -> Response {
    let t0 = Instant::now();
    let s = match require_session(&st, req.headers()) {
        Ok(s) => s,
        Err(n) => return n.answer(&st, req.uri()),
    };
    let csrf = mask(&s.csrf);
    let who = Some((s.display(), csrf.as_str()));
    let Ok(pairs) = decode_query(req.uri().query().unwrap_or("")) else {
        return timed(bad_query(&st, who), t0, Duration::ZERO);
    };
    let p = BlameParams::from_pairs(&pairs);
    if crate::web::url::empty_ref(&pairs) {
        return see_other(&p.url());
    }
    let window = u64::from(st.core.history_config().blame_max_lines.max(1));
    let Ask::Call(tool, args) = blame_ask(&p) else {
        let (status, body) = render_blame(&p, Outcome::Asked, window, &st.assets, who);
        return timed(page(status, body), t0, Duration::ZERO);
    };
    let (r, spent) = run_timed(&st, s.principal.clone(), move |call| call(tool, &args)).await;
    let (status, body) = match &r.and_then(|x| x) {
        Ok(o) => {
            let out = render_blame(&p, Outcome::Ok(o), window, &st.assets, who);
            if out.0 == 500 {
                eprintln!("web /blame: blame answer refused: it does not fit the request");
            }
            out
        }
        Err(e) => render_blame(
            &p,
            Outcome::Err(status_of(e.code), &e.to_json()),
            window,
            &st.assets,
            who,
        ),
    };
    timed(page(status, body), t0, spent)
}
