//! The file view (design `web-ui.md` §4.2, §4.3):
//! `/file?repo=…&ref=…&path=…[&at=<commit>][&lines=a[-b]][&from=n]`.
//!
//! - **Windows under one snapshot.** A page is up to [`PAGE_LINES`] lines,
//!   read as `read_file` windows of [`MAX_READ_LINES`]. The first window's
//!   `snapshot` token is passed to every later window and to `list_refs`,
//!   so the lines, the header and the ref switcher come from one index
//!   state. Reading follows `next_offset` and never looks at `complete`
//!   (a `perm_stale` disclosure also clears it). A window cut by the
//!   response cap is continued like any other. A later window that fails
//!   (`snapshot_expired` after an eviction, say) makes the page that
//!   error's page: never the windows read so far, never windows from two
//!   states. A window that makes no progress (one line over the response
//!   cap) stops the page, and the honesty panel says `cap`.
//! - **Which window.** `from` starts the page there (passed verbatim, so
//!   the tool refuses a bad or past-the-end value). Otherwise `lines=a[-b]`
//!   picks the page that holds `a`; when `a` is past the end the page makes
//!   one more `read_file` call at `offset = a` and shows the tool's own
//!   `invalid_argument`, also when the page holding `a` starts past the end
//!   (`a > PAGE_LINES`). A range end past the end only clamps the marking.
//! - **Commit-pinned permalinks** (§4.3, steps 0–3). `at` goes through
//!   `canon::commit_id` before any call. Step 1 reads the ref; an equal
//!   `indexed_commit` is "pinned". `unknown_repo` and `unknown_ref` end
//!   there. `unknown_path`, or a different commit, goes to step 2:
//!   `list_refs` (under step 1's token when there is one) and the first
//!   other visible ref, in name order, whose commit is `at`; the page is
//!   then read from that ref. Otherwise step 3: the tip under a notice that
//!   the pinned version is not available, or the `unknown_path` page under
//!   the same notice; a capped `list_refs` says that not all refs could be
//!   checked. When step 1 answered `unknown_path` and the asked ref (the
//!   default branch with no `ref`) is itself at `at`, the page is that
//!   `unknown_path` under a notice saying the path is not at the pinned
//!   commit ([`Pin::AtPinNoPath`]). The handler never looks `at` up: it
//!   only compares it with strings from the principal's own answers.
//! - **Ref switcher.** A GET form over the `list_refs` answer (branches,
//!   then tags, the default marked). When the list is capped
//!   (`truncation_reason.kind == "cap"`) the form is a text box instead
//!   and says so.
//! - **Links** carry the request's own `repo`, `ref` and `path` strings,
//!   with `at` in canonical form; the permalink names the shown ref and
//!   its commit. No snapshot token is put in any URL.
//! - **Long windows** (roadmap 2.7). A window of more than [`LINE_CHUNK`]
//!   lines is split into one `tbody` per [`LINE_CHUNK`] lines, and the
//!   table gets the classes `long` and `d<N>` (N = digits of the last line
//!   number). `app.css` lets the browser skip rendering off-screen chunks
//!   (`content-visibility: auto`) where find-in-page still finds their
//!   text; the served text is the same either way. A window of at most
//!   [`LINE_CHUNK`] lines is the one-`tbody` table it always was.

use std::cell::RefCell;
use std::sync::Arc;
use std::time::{Duration, Instant};

use axum::extract::{Request, State};
use axum::response::Response;
use serde_json::{Value, json};

use crate::canon;
use crate::error::{ErrorCode, ToolError};
use crate::file_tools::MAX_READ_LINES;
use crate::http::ToolCaller;
use crate::web::html::{self, AssetPaths, Html};
use crate::web::lex::Lexer;
use crate::web::search::typed_number;
use crate::web::session::mask;
use crate::web::url::{FileParams, SymbolParams, decode_query, parse_lines};
use crate::web::view::{
    Envelope, FileWindow, OutlineEntryV, OutlineOut, RefsOut, ToolErr, Truncation, honesty_panel,
    person_error, short_ref, status_of, unparsed_words,
};
use crate::web::{UiState, page, require_session, run_timed, see_other, timed};

/// Most lines on one file page [T] (§13 A6).
pub const PAGE_LINES: u64 = 2000;

/// Lines per `tbody` chunk of a long window (roadmap 2.7). `app.css`
/// estimates a skipped chunk's height as `150em`: this many rows at the
/// table's 13px/1.5 line height. Change both together.
pub const LINE_CHUNK: usize = 100;

/// A page that is a tool's error: the page status, the code and the
/// error JSON (`{"error": …}`).
#[derive(Debug, Clone, PartialEq)]
pub struct Fail {
    /// Page status (§3).
    pub status: u16,
    /// The tool's code.
    pub code: ErrorCode,
    /// `ToolError::to_json`.
    pub error: Value,
}

impl Fail {
    pub(crate) fn of(e: &ToolError) -> Fail {
        Fail {
            status: status_of(e.code),
            code: e.code,
            error: e.to_json(),
        }
    }

    /// The `internal` failure: a response the page cannot show in full.
    pub fn internal() -> Fail {
        Fail::of(&ToolError::internal())
    }
}

/// What a commit-pinned link turned into (§4.3).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Pin {
    /// No `at`.
    None,
    /// Step 1: the ref is at `at`.
    Exact,
    /// Step 2: the asked ref moved; the page shows `shown`, which is at
    /// `at`. `asked` is the request's own `ref` (absent: default branch).
    Moved {
        /// The request's `ref`.
        asked: Option<String>,
        /// The ref shown.
        shown: String,
    },
    /// Step 3: no visible ref is at `at`; `partial` when `list_refs` was
    /// capped, so not every ref was checked.
    Unavailable {
        /// The ref list was capped.
        partial: bool,
    },
    /// Step 1 answered `unknown_path` and the asked ref (the default branch
    /// when no `ref` was given) is still at `at`: the pinned version is
    /// available, and the path does not exist in it (web UI LOW
    /// B6). The page stays that `unknown_path`.
    AtPinNoPath {
        /// The asked ref's full name, from `list_refs`.
        shown: String,
    },
}

/// Everything a file page shows, built from tool answers only.
#[derive(Debug, Clone)]
pub struct FileView {
    /// The page's lines and merged envelope, or the error page.
    pub page: Result<Envelope<FileWindow>, Fail>,
    /// The ref switcher's list (present when `page` is `Ok`).
    pub refs: Option<Envelope<RefsOut>>,
    /// The permalink outcome.
    pub pin: Pin,
    /// `at`, canonical.
    pub at: Option<String>,
    /// `lines`, parsed.
    pub sel: Option<(u64, u64)>,
    /// The symbol outline (design §16.3): `None` when the server has nav
    /// off (no call is made), else the `lf_nav_outline` answer.
    pub outline: Option<Result<Envelope<OutlineOut>, Fail>>,
}

impl FileView {
    fn failed(f: Fail) -> FileView {
        FileView {
            page: Err(f),
            refs: None,
            pin: Pin::None,
            at: None,
            sel: None,
            outline: None,
        }
    }
}

pub(crate) fn is_cap(t: &Option<Truncation>) -> bool {
    t.as_ref().is_some_and(|t| t.kind == "cap")
}

/// Is a window whole apart from a response-cap cut that the page
/// continues? Any `skipped[]` entry (a `perm_stale` disclosure) keeps it
/// incomplete.
fn window_ok(w: &Envelope<FileWindow>) -> bool {
    w.complete || (is_cap(&w.truncation_reason) && w.skipped.is_empty())
}

/// Fold window `w` into `page` (the windows so far). The page's envelope
/// keeps: `complete` only if every window is whole apart from continued
/// cap cuts; any truncation other than `cap`; the union of `skipped[]`;
/// the permission fields of the stalest window; the largest index lag
/// (unknown if any is unknown).
fn fold(page: &mut Envelope<FileWindow>, w: Envelope<FileWindow>) -> Result<(), Fail> {
    let (a, b) = (&page.results, &w.results);
    let next_line = a.offset + a.lines.len() as u64;
    let same = a.repo == b.repo
        && a.ref_name == b.ref_name
        && a.path == b.path
        && a.indexed_commit == b.indexed_commit
        && a.size == b.size
        && a.total_lines == b.total_lines
        && page.snapshot == w.snapshot
        && page.generation == w.generation
        && b.offset == next_line;
    if !same {
        return Err(Fail::internal());
    }
    page.complete = page.complete && window_ok(&w);
    if page.truncation_reason.is_none() && !is_cap(&w.truncation_reason) {
        page.truncation_reason = w.truncation_reason.clone();
    }
    page.exact_topk &= w.exact_topk;
    for s in &w.skipped {
        if !page.skipped.contains(s) {
            page.skipped.push(s.clone());
        }
    }
    if w.perm_staleness_s > page.perm_staleness_s {
        page.perm_staleness_s = w.perm_staleness_s;
        page.perm_as_of = w.perm_as_of.clone();
        page.perm_source = w.perm_source.clone();
    }
    page.index_lag_s = match (page.index_lag_s, w.index_lag_s) {
        (Some(x), Some(y)) => Some(x.max(y)),
        _ => None,
    };
    let r = w.results;
    page.results.lines.extend(r.lines);
    page.results.cut_lines += r.cut_lines;
    page.results.text_lossy |= r.text_lossy;
    page.results.next_offset = r.next_offset;
    Ok(())
}

fn file_args(repo: Option<&str>, rf: Option<&str>, path: Option<&str>) -> Value {
    let mut a = json!({});
    if let Some(r) = repo {
        a["repo"] = json!(r);
    }
    if let Some(r) = rf {
        a["ref"] = json!(r);
    }
    if let Some(p) = path {
        a["path"] = json!(p);
    }
    a
}

/// Read one page: `read_file` windows from `start` (a JSON number, or the
/// user's string for the tool to refuse) up to [`PAGE_LINES`] lines, all
/// under one snapshot token (`snapshot`, or the first window's).
pub fn read_page(
    call: &mut ToolCaller<'_>,
    repo: Option<&str>,
    rf: Option<&str>,
    path: Option<&str>,
    start: Value,
    snapshot: Option<&str>,
) -> Result<Envelope<FileWindow>, Fail> {
    let mut snap = snapshot.map(str::to_string);
    let mut offset = start;
    let mut limit = MAX_READ_LINES;
    let mut page: Option<Envelope<FileWindow>> = None;
    // Every window but a stalled one adds at least one line.
    for _ in 0..=PAGE_LINES {
        let mut a = file_args(repo, rf, path);
        a["offset"] = offset.clone();
        a["limit"] = json!(limit);
        if let Some(s) = &snap {
            a["snapshot"] = json!(s);
        }
        let v = call("read_file", &a).map_err(|e| Fail::of(&e))?;
        let mut w: Envelope<FileWindow> =
            crate::web::view::plain(v).map_err(|_| Fail::internal())?;
        if offset.as_u64() != Some(w.results.offset)
            || w.results
                .lines
                .iter()
                .enumerate()
                .any(|(i, (n, _))| *n != w.results.offset + i as u64)
        {
            return Err(Fail::internal());
        }
        let at = w.results.offset;
        let next = w.results.next_offset;
        let stalled = w.results.lines.is_empty() && next.is_some();
        let stall_hint = w.truncation_reason.clone();
        match page.as_mut() {
            None => {
                snap = Some(w.snapshot.clone());
                w.complete = window_ok(&w);
                if is_cap(&w.truncation_reason) {
                    w.truncation_reason = None;
                }
                page = Some(w);
            }
            Some(p) => fold(p, w)?,
        }
        let Some(p) = page.as_mut() else {
            return Err(Fail::internal());
        };
        let page_end = p.results.offset.saturating_add(PAGE_LINES - 1);
        match next {
            None => return page.ok_or_else(Fail::internal),
            Some(_) if stalled => {
                // No progress (one line over the response cap): stop, and
                // say why.
                p.complete = false;
                p.truncation_reason = Some(stall_hint.unwrap_or(Truncation {
                    kind: "cap".into(),
                    hint: None,
                    also: Vec::new(),
                }));
                return page.ok_or_else(Fail::internal);
            }
            Some(n) if n <= at => return Err(Fail::internal()),
            Some(n) if n > page_end => return page.ok_or_else(Fail::internal),
            Some(n) => {
                offset = json!(n);
                limit = MAX_READ_LINES.min(page_end - n + 1);
            }
        }
    }
    Err(Fail::internal())
}

fn list_refs(
    call: &mut ToolCaller<'_>,
    repo: Option<&str>,
    snapshot: Option<&str>,
) -> Result<Envelope<RefsOut>, Fail> {
    let mut a = file_args(repo, None, None);
    if let Some(s) = snapshot {
        a["snapshot"] = json!(s);
    }
    let v = call("list_refs", &a).map_err(|e| Fail::of(&e))?;
    crate::web::view::plain(v).map_err(|_| Fail::internal())
}

/// Build a file page from tool answers (pure apart from `call`, which
/// makes the tool calls as the session's principal). `nav`: the server has
/// code navigation on, so the page asks for the file's outline (one call,
/// whatever the file holds, once the page itself is shown).
pub fn build(call: &mut ToolCaller<'_>, p: &FileParams, nav: bool) -> FileView {
    build_traced(call, p, nav).0
}

/// [`build`], and the call the page's copy block shows (§17.5 R5) as
/// `{"name", "arguments"}` with the arguments exactly as sent: the
/// `read_file` call that returned the first window shown, or the call
/// whose refusal the page shows. Recorded where the page's answer or
/// error is assigned. `None` when no call was made (a bad `lines` or
/// `at`).
pub fn build_traced(
    call: &mut ToolCaller<'_>,
    p: &FileParams,
    nav: bool,
) -> (FileView, Option<Value>) {
    let log: RefCell<Vec<(String, Value)>> = RefCell::new(Vec::new());
    let (v, shown) = {
        let mut rec = |tool: &str, a: &Value| {
            log.borrow_mut().push((tool.to_string(), a.clone()));
            call(tool, a)
        };
        build_inner(&mut rec, p, nav, &log)
    };
    let shown = shown.and_then(|i| {
        log.borrow()
            .get(i)
            .map(|(t, a)| json!({"name": t, "arguments": a}))
    });
    (v, shown)
}

/// The index of the last call made so far.
fn last(log: &RefCell<Vec<(String, Value)>>) -> Option<usize> {
    log.borrow().len().checked_sub(1)
}

fn build_inner(
    call: &mut ToolCaller<'_>,
    p: &FileParams,
    nav: bool,
    log: &RefCell<Vec<(String, Value)>>,
) -> (FileView, Option<usize>) {
    let mut sel = None;
    if let Some(l) = &p.lines {
        match parse_lines(l) {
            Some(s) => sel = Some(s),
            None => {
                return (
                    FileView::failed(Fail::of(
                        &ToolError::new(ErrorCode::InvalidArgument).detail(
                            "lines must be a line number n or a range a-b (1-based, a <= b)",
                        ),
                    )),
                    None,
                );
            }
        }
    }
    // Step 0: the request alone decides a malformed `at`.
    let at = match p.at.as_deref().map(canon::commit_id).transpose() {
        Ok(a) => a,
        Err(e) => return (FileView::failed(Fail::of(&ToolError::from(e))), None),
    };
    let (repo, rf, path) = (p.repo.as_deref(), p.ref_name.as_deref(), p.path.as_deref());
    let start = match (&p.from, sel) {
        (Some(f), _) => typed_number(f),
        (None, Some((a, _))) => json!((a - 1) / PAGE_LINES * PAGE_LINES + 1),
        (None, None) => json!(1),
    };
    let mut v = FileView {
        page: Err(Fail::internal()),
        refs: None,
        pin: Pin::None,
        at: at.clone(),
        sel,
        outline: None,
    };
    // Step 1. Its shown call: the first window's, or the failing one.
    let i1 = log.borrow().len();
    let mut first = read_page(call, repo, rf, path, start.clone(), None);
    let mut first_shown = if first.is_ok() { Some(i1) } else { last(log) };
    // Set in every arm below, where the page's answer is assigned.
    let mut shown: Option<usize>;
    // `lines=a` past the end on a later page: the page start is past the
    // end too, so step 1's refusal names the page start. The tool's own
    // refusal for `a` is the one to show (web UI LOW B3).
    if let (Err(f), Some((a, _)), None) = (&first, sel, &p.from)
        && f.code == ErrorCode::InvalidArgument
        && a > PAGE_LINES
    {
        let mut args = file_args(repo, rf, path);
        args["offset"] = json!(a);
        args["limit"] = json!(1);
        // Only the same refusal class replaces step 1's: a probe that
        // answers (the file grew in between) or fails otherwise keeps it.
        if let Err(e) = call("read_file", &args)
            && e.code == ErrorCode::InvalidArgument
        {
            first = Err(Fail::of(&e));
            first_shown = last(log);
        }
    }
    v.page = match (&at, first) {
        (None, r) => {
            shown = first_shown;
            r
        }
        (Some(at), Ok(pg)) if pg.results.indexed_commit == *at => {
            v.pin = Pin::Exact;
            shown = first_shown;
            Ok(pg)
        }
        (Some(at), r) if r.is_ok() || matches!(&r, Err(f) if f.code == ErrorCode::UnknownPath) => {
            // Step 2: another visible ref at `at`, under step 1's token
            // when there is one.
            let snap = r.as_ref().ok().map(|pg| pg.snapshot.clone());
            match list_refs(call, repo, snap.as_deref()) {
                Err(f) => {
                    shown = last(log);
                    Err(f)
                }
                Ok(rs) => {
                    // Never the ref step 1 read: by its resolved name when
                    // step 1 answered, else by every full name the asked
                    // name can stand for.
                    let current = r.as_ref().ok().map(|pg| pg.results.ref_name.clone());
                    let is_asked = |name: &str| match (&current, rf) {
                        (Some(c), _) => name == c,
                        (None, Some(a)) => {
                            name == a
                                || ["refs/", "refs/heads/", "refs/tags/"]
                                    .iter()
                                    .any(|pre| name.strip_prefix(pre) == Some(a))
                        }
                        (None, None) => false,
                    };
                    // The asked ref still at `at` with no such path: no
                    // other ref at `at` can have it (same commit, same
                    // tree), and nothing has moved. With no `ref`,
                    // `is_asked` never matches; the asked ref is then the
                    // default branch (web UI LOW B6). Every `list_refs` row
                    // on main is a served ref (pending ones are skips).
                    let asked_at_pin = r
                        .as_ref()
                        .err()
                        .filter(|f| f.code == ErrorCode::UnknownPath)
                        .and_then(|_| {
                            rs.results.refs.iter().find(|x| {
                                if rf.is_some() {
                                    is_asked(&x.name)
                                } else {
                                    x.is_default
                                }
                            })
                        })
                        .filter(|x| x.commit == *at)
                        .map(|x| x.name.clone());
                    if let Some(name) = asked_at_pin {
                        v.refs = Some(rs);
                        v.pin = Pin::AtPinNoPath { shown: name };
                        shown = first_shown;
                        r
                    } else {
                        let hit = rs
                            .results
                            .refs
                            .iter()
                            .find(|x| x.commit == *at && !is_asked(&x.name))
                            .map(|x| x.name.clone());
                        let partial = is_cap(&rs.truncation_reason);
                        let token = rs.snapshot.clone();
                        v.refs = Some(rs);
                        match hit {
                            Some(name) => {
                                let i2 = log.borrow().len();
                                match read_page(call, repo, Some(&name), path, start, Some(&token))
                                {
                                    Ok(pg) => {
                                        v.pin = Pin::Moved {
                                            asked: p.ref_name.clone(),
                                            shown: name,
                                        };
                                        shown = Some(i2);
                                        Ok(pg)
                                    }
                                    // The path is not at the pinned commit
                                    // either: step 3, over step 1's answer.
                                    Err(f) if f.code == ErrorCode::UnknownPath => {
                                        v.pin = Pin::Unavailable { partial };
                                        shown = first_shown;
                                        r
                                    }
                                    // Any other refusal is shown as itself,
                                    // under no pin notice.
                                    Err(f) => {
                                        shown = last(log);
                                        Err(f)
                                    }
                                }
                            }
                            // Step 3.
                            None => {
                                v.pin = Pin::Unavailable { partial };
                                shown = first_shown;
                                r
                            }
                        }
                    }
                }
            }
        }
        (Some(_), r) => {
            shown = first_shown;
            r
        }
    };
    let Ok(pg) = &v.page else {
        v.refs = None;
        return (v, shown);
    };
    // `lines` past the end: the tool's own refusal for that offset.
    if let Some((a, _)) = sel
        && p.from.is_none()
        && a > pg.results.total_lines.max(1)
    {
        let mut args = file_args(repo, Some(&pg.results.ref_name), path);
        args["offset"] = json!(a);
        args["limit"] = json!(1);
        args["snapshot"] = json!(pg.snapshot);
        v.page = Err(match call("read_file", &args) {
            Err(e) => Fail::of(&e),
            Ok(_) => Fail::internal(),
        });
        shown = last(log);
        v.refs = None;
        return (v, shown);
    }
    // The ref switcher, under the page's token.
    if v.refs.is_none() {
        let token = pg.snapshot.clone();
        match list_refs(call, repo, Some(&token)) {
            Ok(rs) => v.refs = Some(rs),
            Err(f) => {
                v.page = Err(f);
                shown = last(log);
            }
        }
    }
    // The outline of the file shown, under the page's token (§16.3).
    if nav && let Ok(pg) = &v.page {
        let a = json!({
            "repo": pg.results.repo,
            "ref": pg.results.ref_name,
            "path": pg.results.path,
            "snapshot": pg.snapshot,
        });
        v.outline = Some(
            call(crate::nav::OUTLINE, &a)
                .map_err(|e| Fail::of(&e))
                .and_then(|v| crate::web::view::plain(v).map_err(|_| Fail::internal())),
        );
    }
    (v, shown)
}

/// The outline panel (design §16.3): never an empty list shown as
/// complete; every "no outline" state says why.
fn outline_panel(h: &mut Html, v: &FileView, b: &FileParams) {
    let Some(o) = &v.outline else {
        h.raw("<p class=\"navnote\">Symbols: code navigation is off on this server.</p>");
        return;
    };
    let e = match o {
        Ok(e) => e,
        Err(f) => {
            h.raw("<p class=\"navnote warn\">Symbols could not be listed (error code <code>")
                .text(f.code.as_str())
                .raw("</code>).</p>");
            return;
        }
    };
    let r = &e.results;
    if r.status != "parsed" {
        h.raw("<p class=\"navnote\">Symbols: none listed, ")
            .raw(if r.status == "nav_unavailable" {
                "navigation data is not available for this index yet"
            } else {
                unparsed_words(&r.status)
            })
            .raw(".</p>");
        return;
    }
    // A partial parse is said wherever the outline is (review: honesty).
    let partial = r.parse_errors || r.in_error_regions > 0;
    let errs = |h: &mut Html| {
        if partial {
            h.raw(" This file did not parse cleanly; definitions inside the broken region may be missing");
            if r.in_error_regions > 0 {
                h.raw(" (")
                    .num(r.in_error_regions)
                    .raw(" found there are not listed)");
            }
            h.raw(".");
        }
    };
    if r.total == 0 {
        h.raw("<p class=\"navnote\">Symbols: no definitions found by name in this file.");
        errs(h);
        h.raw("</p>");
        return;
    }
    h.raw("<details class=\"outline\" id=\"outline\"><summary>Symbols in this file: ")
        .num(r.total)
        .raw(" <span class=\"meta\">(by name, not type-checked")
        .raw(if partial { "; partial parse" } else { "" })
        .raw(")</span></summary>");
    h.raw("<p class=\"meta\">Definitions found by parsing this file.");
    if (r.symbols.len() as u64) < r.total {
        h.raw(" The first ")
            .num(r.symbols.len() as u64)
            .raw(" are listed.");
    }
    errs(h);
    h.raw("</p><ul>");
    for s in &r.symbols {
        h.raw("<li><span class=\"kind\">")
            .text(&s.kind)
            .raw("</span> <a")
            .attr("href", &line_link(b, s.line, s.line))
            .raw("><code>")
            .text(&s.name)
            .raw("</code></a> <span class=\"meta\">line ")
            .num(s.line);
        // Only a name the nav tools take as given gets the two links: a
        // cut, lossy or over-long name would search for something else.
        if linkable(s) {
            let defs = SymbolParams::of(&s.name, "definitions", &r.repo, Some(&r.ref_name));
            let refs = SymbolParams::of(&s.name, "references", &r.repo, Some(&r.ref_name));
            h.raw(" · <a")
                .attr("href", &defs.url())
                .raw(">definitions</a> · <a")
                .attr("href", &refs.url())
                .raw(">references</a>");
        }
        h.raw("</span></li>");
    }
    h.raw("</ul></details>");
}

/// Whether an outline name can be searched for as given: the file's own
/// bytes, and a symbol the nav tools accept.
fn linkable(s: &OutlineEntryV) -> bool {
    !s.name_cut
        && !s.name.is_empty()
        && s.name.len() <= crate::nav::MAX_SYMBOL_BYTES
        && !s.name.chars().any(|c| c.is_whitespace() || c.is_control())
}

/// The "Symbols (N)" control in the file header, when there is an
/// outline to open.
fn outline_control(h: &mut Html, v: &FileView) {
    if let Some(Ok(e)) = &v.outline
        && e.results.status == "parsed"
        && e.results.total > 0
    {
        h.raw("<a class=\"symctl\" href=\"#outline\">Symbols (")
            .num(e.results.total)
            .raw(")</a>");
    }
}

// ------------------------------------------------------------- rendering

/// A line as the UI shows it: one trailing `\r` (a CRLF line ending)
/// dropped, so it gets no `U+000D` marker (web UI LOW B2).
/// A `\r` anywhere else keeps its marker. Display only: the tools'
/// output is unchanged.
pub(crate) fn crlf(line: &str) -> &str {
    line.strip_suffix('\r').unwrap_or(line)
}

fn base(p: &FileParams, at: Option<&str>) -> FileParams {
    FileParams {
        repo: p.repo.clone(),
        ref_name: p.ref_name.clone(),
        path: p.path.clone(),
        at: at.map(str::to_string),
        lines: None,
        from: None,
    }
}

fn line_link(base: &FileParams, a: u64, b: u64) -> String {
    let mut l = base.clone();
    l.lines = Some(if a == b {
        a.to_string()
    } else {
        format!("{a}-{b}")
    });
    format!("{}#L{a}", l.url())
}

fn pin_notice(h: &mut Html, v: &FileView, tip: Option<(&str, &str)>) {
    let at = v.at.as_deref().unwrap_or("");
    match &v.pin {
        Pin::None => {}
        Pin::Exact => {
            h.raw("<p class=\"pin\">Pinned at commit <code>")
                .text(at)
                .raw("</code>.</p>");
        }
        Pin::Moved { asked, shown } => {
            h.raw("<p class=\"pin warn\" role=\"status\">");
            match asked {
                Some(a) => {
                    h.raw("<code>").text(a).raw("</code>");
                }
                None => {
                    h.raw("The default branch");
                }
            }
            h.raw(" has moved; shown from <code>")
                .text(shown)
                .raw("</code>, which is at the pinned commit <code>")
                .text(at)
                .raw("</code>.</p>");
        }
        Pin::AtPinNoPath { shown } => {
            h.raw("<p class=\"pin warn\" role=\"status\"><code>")
                .text(shown)
                .raw("</code> is at the pinned commit <code>")
                .text(at)
                .raw("</code>; this path does not exist there.</p>");
        }
        Pin::Unavailable { partial } => {
            h.raw("<p class=\"pin warn\" role=\"alert\">This link was made at commit <code>")
                .text(at)
                .raw("</code>. ");
            if let Some((rf, commit)) = tip {
                h.raw("<code>")
                    .text(rf)
                    .raw("</code> is now at <code>")
                    .text(commit)
                    .raw("</code>, and only ");
            } else {
                h.raw("Only ");
            }
            h.raw("branch and tag tips are indexed, so the pinned version is not available.");
            if tip.is_some() {
                h.raw(" Shown: the current version. Line numbers may have moved.");
            }
            if *partial {
                h.raw(" Not all refs could be checked: the ref list was cut.");
            }
            h.raw("</p>");
        }
    }
}

/// The ref switcher (§4.2, §15.4): a GET form to `action` with hidden
/// `repo` and `path` (absent when `path` is empty) and the refs of the
/// `list_refs` answer, branches then tags, `current` selected. A capped
/// list is a text box instead, and says so.
pub(crate) fn ref_switcher(
    h: &mut Html,
    action: &'static str,
    repo: &str,
    path: &str,
    current: &str,
    refs: &Envelope<RefsOut>,
) {
    h.raw("<form class=\"refsw\" method=\"get\"")
        .attr("action", action)
        .raw("><input type=\"hidden\" name=\"repo\"")
        .value("value", repo)
        .raw(">");
    if !path.is_empty() {
        h.raw("<input type=\"hidden\" name=\"path\"")
            .value("value", path)
            .raw(">");
    }
    h.raw("<label for=\"ref\">ref</label>");
    if is_cap(&refs.truncation_reason) {
        h.raw("<input id=\"ref\" name=\"ref\" type=\"text\" autocomplete=\"off\" spellcheck=\"false\"")
            .value("value", current)
            .raw("><button type=\"submit\">Open</button><span class=\"warn\" role=\"status\">The ref list was cut at ")
            .num(refs.results.refs.len() as u64)
            .raw(" entries; type a ref name.</span>");
    } else {
        h.raw("<select id=\"ref\" name=\"ref\">");
        let branches = refs.results.refs.iter().filter(|r| r.kind != "tag");
        let tags = refs.results.refs.iter().filter(|r| r.kind == "tag");
        for r in branches.chain(tags) {
            // The default branch is offered as "no ref", so switching to it
            // gives the default view's own address.
            h.raw("<option")
                .value("value", if r.is_default { "" } else { &r.name });
            if r.name == current {
                h.raw(" selected");
            }
            let (short, kind) = short_ref(&r.name);
            h.raw(">").text(short).raw(" (").raw(kind);
            if r.is_default {
                h.raw(", default");
            }
            h.raw(")</option>");
        }
        h.raw("</select><button type=\"submit\">Switch</button>");
    }
    h.raw("</form>");
}

/// `open` names the landmark: a page has a pager above the lines and one
/// below, and two landmarks of one kind need two names (design §18).
fn pager(h: &mut Html, b: &FileParams, w: &FileWindow, open: &'static str) {
    let first = w.offset;
    let last = first + w.lines.len() as u64 - u64::from(!w.lines.is_empty());
    if first <= 1 && w.next_offset.is_none() {
        return;
    }
    h.raw(open);
    if first > 1 {
        let mut prev = b.clone();
        prev.from = Some(first.saturating_sub(PAGE_LINES).max(1).to_string());
        h.raw("<a").attr("href", &prev.url()).raw(">Previous</a> ");
    }
    h.raw("<span>lines ")
        .num(first)
        .raw("–")
        .num(last)
        .raw(" of ")
        .num(w.total_lines)
        .raw("</span>");
    if let Some(n) = w.next_offset {
        let mut next = b.clone();
        next.from = Some(n.to_string());
        h.raw(" <a").attr("href", &next.url()).raw(">Next</a>");
    }
    h.raw("</nav>");
}

/// What the copy block of a file page needs (§17.5): the call
/// [`build_traced`] recorded (`{"name", "arguments"}`) and the configured
/// public origin the citation's permalink is made absolute with.
#[derive(Debug, Clone, Copy)]
pub struct Shown<'a> {
    /// `{"name", "arguments"}`, the arguments as sent.
    pub call: &'a Value,
    /// `scheme://host[:port]` from the configuration, never a request
    /// header.
    pub origin: &'a str,
}

impl Shown<'_> {
    fn parts(&self) -> Option<(&str, &Value)> {
        Some((self.call["name"].as_str()?, self.call.get("arguments")?))
    }
}

/// Render a file page (pure: used by the handler and the tests). Returns
/// the status and the HTML. No copy block: see [`render_page`].
pub fn render(
    p: &FileParams,
    v: &FileView,
    assets: &AssetPaths,
    signed_in: Option<(&str, &str)>,
) -> (u16, String) {
    render_page(p, v, None, assets, signed_in)
}

/// [`render`] with the copy block of `shown` (§17.5): after the error, or
/// after the honesty panel with the citation of the window shown.
pub fn render_page(
    p: &FileParams,
    v: &FileView,
    shown: Option<Shown<'_>>,
    assets: &AssetPaths,
    signed_in: Option<(&str, &str)>,
) -> (u16, String) {
    render_with(p, v, shown, false, assets, signed_in)
}

/// [`render_page`] with `history`: the server serves history (design
/// history §7.4), so the file header links to the History tab and the
/// Blame view. With it false the page is [`render_page`]'s, byte for byte.
pub fn render_with(
    p: &FileParams,
    v: &FileView,
    shown: Option<Shown<'_>>,
    history: bool,
    assets: &AssetPaths,
    signed_in: Option<(&str, &str)>,
) -> (u16, String) {
    let mut h = Html::new();
    let title = match &v.page {
        Ok(pg) => pg.results.path.as_str(),
        Err(_) => p.path.as_deref().unwrap_or("File"),
    };
    html::open(
        &mut h,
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
    let b = base(p, v.at.as_deref());
    let status = match &v.page {
        Err(f) => {
            h.raw("<h1 class=\"fh\"><span class=\"path\">")
                .text(p.path.as_deref().unwrap_or(""))
                .raw("</span></h1>");
            pin_notice(&mut h, v, None);
            match ToolErr::of(&f.error) {
                Some(e) => person_error(&mut h, &e),
                None => {
                    h.raw(crate::web::view::INTERNAL);
                }
            }
            if f.code == ErrorCode::InvalidArgument && p.repo.is_some() && p.path.is_some() {
                h.raw("<p><a")
                    .attr("href", &b.url())
                    .raw(">Go to line 1</a></p>");
            }
            if let Some((tool, a)) = shown.as_ref().and_then(Shown::parts) {
                crate::web::copy::block(&mut h, tool, a, None);
            }
            f.status
        }
        Ok(pg) => {
            file_body(&mut h, p, v, pg, &b, shown, history);
            200
        }
    };
    html::close(&mut h);
    (status, h.finish())
}

/// The History tab and Blame view links (design history §7.4, S3), only
/// when the server serves history: at the ref the crumbs link to (the
/// request's own, or the ref shown for a permalink), the blame window at
/// the selection or the page's first line, and with a selection the
/// history of those lines. On a permalink (`at`) the links carry `at` as
/// the commit whose lines the page shows (S4): the history tools read
/// that commit (a commit id in their `ref`), so the line numbers carried
/// are that commit's, whatever the ref has done since.
fn history_links(h: &mut Html, v: &FileView, w: &FileWindow, rf: Option<&str>, pinned: bool) {
    let at = pinned.then(|| w.indexed_commit.clone());
    let hist = crate::web::url::HistoryParams {
        repo: Some(w.repo.clone()),
        ref_name: rf.map(str::to_string),
        path: Some(w.path.clone()),
        at: at.clone(),
        ..Default::default()
    };
    let from = match v.sel {
        Some((a, _)) => Some(a),
        None => (w.offset > 1).then_some(w.offset),
    };
    let blame = crate::web::url::BlameParams {
        repo: Some(w.repo.clone()),
        ref_name: rf.map(str::to_string),
        path: Some(w.path.clone()),
        at,
        from: from.map(|n| n.to_string()),
    };
    h.raw("<a id=\"history\"")
        .attr("href", &hist.url())
        .raw(">History</a><a id=\"blame\"")
        .attr("href", &blame.url())
        .raw(">Blame</a>");
    if let Some((a, b)) = v.sel {
        let lines = if a == b {
            a.to_string()
        } else {
            format!("{a}-{b}")
        };
        let lh = crate::web::url::HistoryParams {
            lines: Some(lines.clone()),
            ..hist
        };
        h.raw("<a id=\"linehistory\"")
            .attr("href", &lh.url())
            .raw(">History of lines ")
            .text(&lines)
            .raw("</a>");
    }
}

/// "Go to line" (§17.6): a GET form to `/file` with one hidden `to`, the
/// canonical `/file` URL of the request's own `repo`, `ref` and `path` and
/// the canonical `at` (`b`, the page's base; built by [`FileParams::url`],
/// so ASCII), and the box `jump`. The
/// handler answers it with a 303 to that URL with `lines` and `#L<a>`.
/// One hidden field, not four: a page keeps one `repo` and one `path`
/// input (the ref switcher's), which `web_file.rs` checks.
fn jump_form(h: &mut Html, p: &FileParams) {
    let to = FileParams {
        lines: None,
        from: None,
        ..p.clone()
    }
    .url();
    h.raw(
        "<form class=\"jump\" method=\"get\" action=\"/file\"><input type=\"hidden\" name=\"to\"",
    )
    .value("value", &to)
    .raw(">");
    h.raw("<label for=\"jump\">Go to line</label> <input id=\"jump\" name=\"jump\" type=\"text\" inputmode=\"numeric\" size=\"7\" autocomplete=\"off\" spellcheck=\"false\" placeholder=\"n or a-b\"> <button type=\"submit\">Go</button></form>");
}

fn file_body(
    h: &mut Html,
    p: &FileParams,
    v: &FileView,
    pg: &Envelope<FileWindow>,
    b: &FileParams,
    shown_call: Option<Shown<'_>>,
    history: bool,
) {
    let w = &pg.results;
    // Every directory of the path links to its view (§15.2): at the
    // request's own ref, or at the ref shown when a permalink was opened.
    // A pinned view's directories carry the commit shown, so the
    // directory page can say whether it shows that commit (LOW-4).
    let (crumb_ref, crumb_at) = if p.at.is_some() {
        (Some(w.ref_name.as_str()), Some(w.indexed_commit.as_str()))
    } else {
        (p.ref_name.as_deref(), None)
    };
    h.raw("<h1 class=\"fh\">");
    crate::web::browse::crumbs(h, &w.repo, crumb_ref, crumb_at, &w.path, true, true);
    h.raw("</h1><div class=\"fmeta\">");
    if let Some(refs) = &v.refs {
        ref_switcher(h, "/file", &w.repo, &w.path, &w.ref_name, refs);
    }
    let short: String = w.indexed_commit.chars().take(12).collect();
    let mut perma = FileParams {
        repo: Some(w.repo.clone()),
        ref_name: Some(w.ref_name.clone()),
        path: Some(w.path.clone()),
        at: Some(w.indexed_commit.clone()),
        lines: None,
        from: None,
    };
    let perma_base = perma.url();
    perma.lines = p.lines.clone();
    // With a selection, the fragment scrolls the reader to it.
    let perma_href = match v.sel {
        Some((a, _)) => format!("{}#L{a}", perma.url()),
        None => perma.url(),
    };
    h.raw("<span class=\"commit\"")
        .attr("title", &w.indexed_commit)
        .raw(">")
        .text(&short)
        .raw("</span><span class=\"fsize\">")
        .num(w.size)
        .raw(" bytes · ")
        .num(w.total_lines)
        .raw(if w.total_lines == 1 {
            " line"
        } else {
            " lines"
        })
        .raw("</span><a id=\"permalink\"")
        .attr("href", &perma_href)
        .attr("data-base", &perma_base)
        .raw(">Permalink</a>");
    // The finder in this repository (design §17.2): the request's own
    // `repo` and `ref`, never `at` (the finder lists tips).
    h.raw("<a id=\"findhere\"")
        .attr(
            "href",
            &crate::web::url::FindParams::scoped(p.repo.as_deref(), p.ref_name.as_deref()).url(),
        )
        .raw(">Find a file in this repository</a>");
    if history {
        history_links(h, v, w, crumb_ref, p.at.is_some());
    }
    outline_control(h, v);
    jump_form(h, b);
    h.raw("</div>");
    pin_notice(h, v, Some((&w.ref_name, &w.indexed_commit)));
    let shown = match w.lines.first().zip(w.lines.last()) {
        Some(((a, _), (z, _))) => format!("lines {a}–{z} of {}", w.total_lines),
        None if w.total_lines == 0 => "empty file".to_string(),
        None => format!("no lines shown of {}", w.total_lines),
    };
    honesty_panel(h, pg, &shown, false);
    if let Some(s) = &shown_call
        && let Some((tool, a)) = s.parts()
    {
        let cite = crate::web::copy::Cite {
            repo: &w.repo,
            ref_name: &w.ref_name,
            path: &w.path,
            commit: &w.indexed_commit,
            sel: v.sel,
            permalink: &perma_href,
            origin: s.origin,
        };
        crate::web::copy::block(h, tool, a, Some(&cite));
    }
    outline_panel(h, v, b);
    h.raw("<div class=\"codebox\">");
    pager(h, b, w, "<nav class=\"pager\" aria-label=\"Pages, top\">");
    if w.cut_lines > 0 {
        h.raw("<p class=\"cut\">")
            .num(w.cut_lines)
            .raw(if w.cut_lines == 1 {
                " line cut at the line length budget"
            } else {
                " lines cut at the line length budget"
            })
            .raw("</p>");
    }
    if w.text_lossy {
        crate::web::view::lossy_note(h);
    }
    let (sa, sb) = v.sel.unwrap_or((0, 0));
    let muted = matches!(v.pin, Pin::Unavailable { .. });
    // A long window is split into chunks the browser may skip rendering
    // while off screen (module doc, "Long windows"). `d<N>` gives every
    // chunk the gutter width of the widest line number, so the chunks,
    // laid out separately, line up.
    // TODO(2.7): app.css has `d3`..`d7`; a window past line 9,999,999
    // gets per-chunk gutters (ragged, still correct).
    let long = w.lines.len() > LINE_CHUNK;
    h.raw("<table class=\"code file");
    if let Some((last, _)) = w.lines.last().filter(|_| long) {
        h.raw(" long d")
            .num(last.checked_ilog10().map_or(1, |d| u64::from(d) + 1));
    }
    h.raw("\"").attr("data-base", &b.url()).raw("><tbody>");
    let mut lx = Lexer::for_path(&w.path);
    for (i, (n, text)) in w.lines.iter().enumerate() {
        let n = *n;
        if i > 0 && i % LINE_CHUNK == 0 {
            h.raw("</tbody><tbody>");
        }
        let text = crlf(text);
        h.raw("<tr").attr("id", &format!("L{n}"));
        if n >= sa && n <= sb {
            h.raw(if muted {
                " class=\"sel old\""
            } else {
                " class=\"sel\""
            });
        }
        h.raw("><th scope=\"row\"><a")
            .attr("href", &line_link(b, n, n))
            .raw(">")
            .num(n)
            .raw("</a></th><td><code>");
        match lx.as_mut() {
            Some(lx) => {
                // A cut line ends mid-token: with any cut in the page,
                // every line is lexed on its own.
                if w.cut_lines > 0 {
                    lx.reset();
                }
                let spans = lx.line(text);
                h.text_spans(text, &spans, "</span>");
            }
            None => {
                h.text(text);
            }
        }
        h.raw("</code></td></tr>");
    }
    h.raw("</tbody></table>");
    pager(
        h,
        b,
        w,
        "<nav class=\"pager\" aria-label=\"Pages, bottom\">",
    );
    h.raw("</div>");
}

/// `GET /file`.
pub(crate) async fn file_page(State(st): State<Arc<UiState>>, req: Request) -> Response {
    let t0 = Instant::now();
    let s = match require_session(&st, req.headers()) {
        Ok(s) => s,
        Err(n) => return n.answer(&st, req.uri()),
    };
    let csrf = mask(&s.csrf);
    let who = Some((s.display(), csrf.as_str()));
    let Ok(pairs) = decode_query(req.uri().query().unwrap_or("")) else {
        let mut h = Html::new();
        html::open(
            &mut h,
            &html::Frame {
                title: "Bad request",
                signed_in: who,
                query: Some(""),
                refs: &[],
                section: html::Section::Repos,
                scope: None,
            },
            &st.assets,
        );
        h.raw("<h1>Bad request</h1><p>The address is not a valid query string.</p>");
        html::close(&mut h);
        return timed(page(400, h.finish()), t0, Duration::ZERO);
    };
    let p = FileParams::from_pairs(&pairs);
    // "Go to line" (§17.6): before the empty-`ref` 303, which would drop
    // it, and before any call. A function of the request alone.
    // Keyed on the names being present, not on their values: an empty box
    // (`to=...&jump=`) or a bare `to` is a form submission too, and `p`
    // holds no repo or path then, so it must never reach a call.
    let has = |n: &str| pairs.iter().any(|(k, _)| k == n);
    if has("jump") || has("to") {
        let to = pairs
            .iter()
            .find(|(k, _)| k == "to")
            .map(|(_, v)| v.as_str());
        let target = match first(&pairs, "jump") {
            Some(j) => jump_target(&p, to, j),
            None => jump_none(&p, to),
        };
        return match target {
            Some(to) => see_other(&to),
            None => timed(bad_line(&st, who), t0, Duration::ZERO),
        };
    }
    if crate::web::url::empty_ref(&pairs) {
        return see_other(&p.url());
    }
    let q = p.clone();
    let nav = st.core.toolset().has_nav();
    let history = st.core.toolset().has_history();
    let (r, spent) = run_timed(&st, s.principal.clone(), move |call| {
        build_traced(call, &q, nav)
    })
    .await;
    let (v, call) = r.unwrap_or_else(|_| (FileView::failed(Fail::internal()), None));
    let shown = call.as_ref().map(|c| Shown {
        call: c,
        origin: st.public.origin(),
    });
    let (status, body) = render_with(&p, &v, shown, history, &st.assets, who);
    timed(page(status, body), t0, spent)
}

/// The first non-empty value of `name` (empty values are absent).
fn first<'a>(pairs: &'a [(String, String)], name: &str) -> Option<&'a str> {
    pairs
        .iter()
        .find(|(k, v)| k == name && !v.is_empty())
        .map(|(_, v)| v.as_str())
}

/// Where "Go to line" goes (§17.6): the canonical `/file` URL with
/// `repo`, `ref`, `path` and `at` taken from `to` (the form's hidden
/// field, a `/file` URL, rebuilt and never used as given) or, without
/// `to`, from the request itself (an empty `ref` is absent either way);
/// `lines` rebuilt from the parsed value, no `from`, and `#L<a>`. `None`
/// when `jump` is not `n` or `a-b`, or `to` is not a `/file` URL. A
/// function of the request alone.
pub fn jump_target(p: &FileParams, to: Option<&str>, jump: &str) -> Option<String> {
    let (a, b) = parse_lines(jump)?;
    let base = match to {
        None => p.clone(),
        Some(t) => to_params(t)?,
    };
    let to = FileParams {
        lines: Some(if a == b {
            a.to_string()
        } else {
            format!("{a}-{b}")
        }),
        from: None,
        ..base
    };
    Some(format!("{}#L{a}", to.url()))
}

/// The 303 target of a "Go to line" submission with an empty box: the
/// file the form was on, with no selection; `None` (the page's 400) when
/// `to` is given and is not a `/file` URL. Without `to`, the request's own
/// parameters, an empty `ref` dropped. A function of the request alone.
pub fn jump_none(p: &FileParams, to: Option<&str>) -> Option<String> {
    let base = match to {
        None => p.clone(),
        Some(t) => to_params(t)?,
    };
    Some(
        FileParams {
            lines: None,
            from: None,
            ..base
        }
        .url(),
    )
}

/// The `/file` parameters inside a form's `to`, rebuilt; `None` when `to`
/// is not a `/file` URL.
fn to_params(t: &str) -> Option<FileParams> {
    let q = match t.strip_prefix("/file") {
        Some("") => "",
        Some(r) => r.strip_prefix('?')?,
        None => return None,
    };
    Some(FileParams::from_pairs(&decode_query(q).ok()?))
}

/// The page's own 400 for a `jump` that is not a line or a range.
fn bad_line(st: &UiState, who: Option<(&str, &str)>) -> Response {
    let mut h = Html::new();
    html::open(
        &mut h,
        &html::Frame {
            title: "Bad request",
            signed_in: who,
            query: Some(""),
            refs: &[],
            section: html::Section::Repos,
            scope: None,
        },
        &st.assets,
    );
    h.raw("<h1>Bad request</h1><p>Line must be a number n or a range a-b.</p><p class=\"meta\">A form address that is not a file view is refused the same way.</p>");
    html::close(&mut h);
    page(400, h.finish())
}
