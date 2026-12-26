//! The search page (design `web-ui.md` §4.1): `/search?q=…[&k=…][&refs=…]…[&lpf=…][&ctx=…]`.
//!
//! - `q` is a D8 query string (`syntax: "zoekt"` always). An empty `q`
//!   shows the box and a short syntax summary and calls nothing.
//! - **Mode-aware arguments** (§13 A1). The handler compiles the arguments
//!   without `k` and `lines_per_file` (pure) to learn the effective mode,
//!   then adds the default `lines_per_file` (5) only in `matches` mode. An
//!   absent `k` is already the tool's default, so the page never sends a
//!   default `k`. A `k` or `lpf` the user put in the URL is always passed,
//!   and the tool's own refusal is shown.
//! - Empty form fields are absent (`refs=` from a blank box).
//! - "More results" (only on `k_limit`, on a first page) is the same URL
//!   with `k` doubled and a fragment at the first new group; group anchors
//!   are index-based.
//! - **Next page**: when the tool's answer has `cursor`, a plain link to
//!   the same URL with `cursor` set (no JavaScript), as `/symbol`'s. The
//!   page with a cursor makes the same one call with `cursor` added; the
//!   cursor is the tool's (lease-bound, bound to the person, the tool and
//!   its arguments), so a stale or foreign link is the tool's refusal,
//!   shown with a link back to the first page. Every other link of the
//!   page (scope, refs rewrite, context, query help) starts again from
//!   the first page.
//! - **Order** (ranking design §8.5): `order` is sent verbatim when the
//!   URL has it; absent, the server's default applies. Where the server
//!   serves ranked order to the page (`[serve.rank] enabled`, no alt
//!   backend), a list of files has "Order: canonical · ranked" with the
//!   ANSWER's own order marked, never the request's; the other choice
//!   drops the cursor and keeps `k`. The header's box carries no `order`.
//!   An answer whose `order` is `rank` without `rank`, or the reverse, is
//!   refused with the "could not be shown" page ([`order_fits_rank`]), and
//!   so is `rank` on repo counts ([`rank_fits_rows`]) and an `order` other
//!   than `canonical` or `rank` (`view::OrderV`; the nav tools' `nav_role`
//!   is refused here).
//! - The page renders the tool's JSON: groups in the response's order, the
//!   honesty panel, and the tool's error (status: not-found codes 404,
//!   otherwise the API's).

use std::sync::Arc;

use axum::extract::{Request, State};
use axum::response::Response;
use serde_json::{Value, json};

use std::time::{Duration, Instant};

use crate::search_code::{DEFAULT_K, Mode, SearchCodeArgs, compile};
use crate::web::html::{self, AssetPaths, Html};
use crate::web::session::mask;
use crate::web::spans::Matcher;
use crate::web::url::{FileParams, SearchParams, TreeParams, decode_query};
use crate::web::view::INTERNAL;
use crate::web::view::{
    CountRow, Envelope, FileRow, MatchRow, OrderV, SearchRows, ToolErr, error_block, honesty,
    lossy_note, path_cut_note, short_ref, status_of,
};
use crate::web::{UiState, page, require_session, run_timed, timed};

/// Lines shown per file by default [T].
pub const DEFAULT_LPF: u64 = 5;

/// Context lines around each match by default (design §16.2) [T].
pub const DEFAULT_CTX: u64 = 2;

/// The context choices the page offers (§16.2).
const CTX_CHOICES: [u64; 3] = [0, 2, 5];

/// A user-typed numeric parameter: a JSON number when it is one, else the
/// string itself, so the tool's own refusal is what the page shows.
pub(crate) fn typed_number(s: &str) -> Value {
    match s.parse::<u64>() {
        Ok(n) => json!(n),
        Err(_) => json!(s),
    }
}

/// The `search_code` arguments of a search page (§4.1, §13 A1).
pub fn search_args(p: &SearchParams) -> Option<Value> {
    Some(search_args_with_mode(p)?.0)
}

fn search_args_with_mode(p: &SearchParams) -> Option<(Value, Option<Mode>)> {
    let q = sent_query(p)?;
    let mut a = json!({"query": q, "syntax": "zoekt"});
    if !p.refs.is_empty() {
        a["refs"] = json!(p.refs);
    }
    let mode = serde_json::from_value::<SearchCodeArgs>(a.clone())
        .ok()
        .and_then(|sa| compile(&sa).ok())
        .map(|c| c.mode);
    if let Some(k) = &p.k {
        a["k"] = typed_number(k);
    }
    match p.lpf.as_deref() {
        Some("all") => {}
        Some(l) => a["lines_per_file"] = typed_number(l),
        None if mode == Some(Mode::Matches) => a["lines_per_file"] = json!(DEFAULT_LPF),
        None => {}
    }
    // Context is how matches are shown, so it is sent in `matches` mode
    // only (a `ctx` kept in the URL means nothing to a file list).
    if mode == Some(Mode::Matches) {
        a["context"] = match &p.ctx {
            Some(c) => typed_number(c),
            None => json!(DEFAULT_CTX),
        };
    }
    // The order link's choice (ranking design §8.5), verbatim: the tool
    // refuses another value, or `rank` where ranking is off. Absent: the
    // server's default order. Not sent in `repo_counts` mode, where the
    // tool refuses any `order` ("order does not apply to repo_counts",
    // `search_code::effective_order`): like `ctx`, an `order` kept in the
    // URL means nothing to repo counts, which are always canonical.
    if let Some(o) = &p.order
        && mode != Some(Mode::RepoCounts)
    {
        a["order"] = json!(o);
    }
    Some((a, mode))
}

/// The refusal of a `ctx` that is not a whole number from 0 to
/// [`crate::search_code::MAX_CONTEXT`] (pure).
pub fn ctx_error(p: &SearchParams) -> Option<crate::error::ToolError> {
    let c = p.ctx.as_deref()?;
    let ok = c.bytes().all(|b| b.is_ascii_digit())
        && c.parse::<usize>()
            .is_ok_and(|n| n <= crate::search_code::MAX_CONTEXT);
    (!ok).then(|| {
        crate::error::ToolError::new(crate::error::ErrorCode::InvalidArgument).detail(format!(
            "Context lines must be a whole number from 0 to {}.",
            crate::search_code::MAX_CONTEXT
        ))
    })
}

/// The query string sent to the tool (design §15.5): the box's `q`, after
/// the exact `repo:` and `file:` filters of the page's scope when it has
/// one. `None` without a `q`.
pub fn sent_query(p: &SearchParams) -> Option<String> {
    let q = p.q.as_ref()?;
    Some(match &p.repo {
        Some(r) => format!(
            "{}{q}",
            crate::web::browse::scope_prefix(r, p.dir.as_deref().unwrap_or(""))
        ),
        None => q.clone(),
    })
}

/// `canon`'s suggested spelling after a refusal, if it is a rewrite of
/// the value sent (design §17.4): the refusal has `code`, a suggestion,
/// and the suggestion is a different, non-empty value. The tool's hint
/// text is never parsed.
pub fn canon_suggestion(
    e: crate::canon::CanonError,
    code: crate::error::ErrorCode,
    sent: &str,
) -> Option<String> {
    if e.code != code {
        return None;
    }
    e.suggestion.filter(|s| !s.is_empty() && s != sent)
}

/// The same page with its one `refs` value replaced by `canon`'s
/// suggestion, after an `invalid_ref` refusal (design §17.4): only when
/// exactly one `refs` value was sent and it is not a ref glob (`*` or a
/// leading `!`: those go to `ref_glob`, which never suggests). A function
/// of the request alone.
pub fn refs_rewrite(p: &SearchParams, code: &str) -> Option<SearchParams> {
    if code != "invalid_ref" || p.refs.len() != 1 {
        return None;
    }
    let r = &p.refs[0];
    if crate::web::find::is_ref_glob(r) {
        return None;
    }
    let s = canon_suggestion(
        crate::canon::ref_arg(r).err()?,
        crate::error::ErrorCode::InvalidRef,
        r,
    )?;
    Some(SearchParams {
        refs: vec![s],
        ..p.clone()
    })
}

/// Did this page call the tool (design §17.4, R16)? Not without a `q`,
/// and not when the page refused its own `ctx` first: a function of the
/// parameters alone.
pub fn made_call(p: &SearchParams) -> bool {
    ctx_error(p).is_none() && search_args(p).is_some()
}

/// The copy block of `search_code` as this page sent it (§17.5), when it
/// made a call (R16): from [`search_args`], the function the handler sends.
fn call_block(h: &mut Html, p: &SearchParams) {
    if made_call(p)
        && let Some(a) = search_args(p)
    {
        crate::web::copy::block(h, "search_code", &a, None);
    }
}

/// "How was this read?": the query help page for the same parameters.
pub(crate) fn explain_link(h: &mut Html, p: &SearchParams) {
    h.raw("<a class=\"explainlink\"")
        .attr("href", &p.explain_url())
        .raw(">How was this read?</a>");
}

/// A "Try `X`" link to `url` (a rewrite of one sent value).
pub(crate) fn try_link(h: &mut Html, url: &str, x: &str) {
    h.raw("<p class=\"rewrite\"><a")
        .attr("href", url)
        .raw(">Try <code>")
        .text(x)
        .raw("</code></a></p>");
}

/// What a page shows: the tool's envelope, or its error with the page
/// status.
#[derive(Debug, Clone, Copy)]
pub enum Outcome<'a> {
    /// The query box only (no `q`).
    Empty,
    /// The envelope JSON.
    Ok(&'a Value),
    /// Commit metadata from the enabled history search tool.
    CommitHistory(&'a Value),
    /// `(status, {"error": …})`.
    Err(u16, &'a Value),
}

pub(crate) const SYNTAX: &str = "<section class=\"syntax\"><h2>Query syntax</h2><ul>\
<li><code>foo bar</code>: lines with both (terms are regexes)</li>\
<li><code>foo or bar</code>, <code>-foo</code>, <code>(…)</code>, <code>\"a b\"</code></li>\
<li><code>repo:</code>, <code>file:</code>, <code>lang:</code>, <code>content:</code>, <code>case:yes|no|auto</code></li>\
<li><code>select:file</code> lists files, <code>select:repo</code> counts per repo and ref</li>\
<li>refs: a ref or ref glob per box (<code>refs/heads/*</code>, <code>refs/**</code>); blank is each repo's default branch</li>\
<li>Inside quotes, <code>\\</code> escapes the next character: write regex terms unquoted (<code>a\\sb</code>), or double the backslash (<code>\"a\\\\sb\"</code>)</li>\
</ul></section>";

/// The note shown under the box for a query with a backslash inside a
/// quoted value (web UI LOW B5).
const QUOTED_BACKSLASH: &str = "<p class=\"warn\" role=\"note\">This query has a backslash inside quotes. \
Inside quotes, <code>\\</code> escapes the next character, so <code>\"a\\sb\"</code> searches for <code>asb</code>. \
Write regex terms unquoted, or double the backslash.</p>";

/// Does `q` hold a backslash inside a quoted value that escapes an
/// ordinary character (so it is dropped)? Follows the query parser's quote
/// rules (`qs.rs`): outside quotes `\x` is kept and never opens a quote;
/// inside, `\"` and `\\` are the intended escapes and are not flagged. A
/// pure function of `q`: it carries no corpus fact.
pub fn quoted_backslash(q: &str) -> bool {
    let cs: Vec<char> = q.chars().collect();
    let mut quoted = false;
    let mut i = 0;
    while i < cs.len() {
        match (quoted, cs[i]) {
            (false, '\\') => i += 2,
            (false, '"') | (true, '"') => {
                quoted = !quoted;
                i += 1;
            }
            (true, '\\') => match cs.get(i + 1) {
                Some('"') | Some('\\') => i += 2,
                Some(_) => return true,
                None => i += 1,
            },
            _ => i += 1,
        }
    }
    false
}

/// The page of a `search_code` answer the page cannot show (pure text: it
/// names no field, value or count of the answer).
const UNREADABLE: &str = "<section class=\"error\" role=\"alert\"><h2>Internal error</h2><p class=\"meta\">error code <code>internal</code></p><p>The response could not be shown.</p></section>";

/// `order` is `"rank"` exactly when the answer carries `rank` (ranking
/// design §4.6). Both ways a mismatch is a server bug, and the page fails
/// closed on it ([`render`]); the handler logs it.
pub fn order_fits_rank(v: &Value) -> bool {
    let ranked = v.get("order").and_then(Value::as_str) == Some("rank");
    let rank = v.get("rank").is_some_and(|r| !r.is_null());
    ranked == rank
}

/// `rank` never comes with repo counts: `search_code` answers
/// `repo_counts` in canonical order whatever was asked
/// (`search_code::effective_order`). One that does is a server bug, and
/// the page fails closed on it ([`render`]); the handler logs it.
pub fn rank_fits_rows(e: &Envelope<SearchRows>) -> bool {
    e.rank.is_none() || !matches!(e.results, SearchRows::Counts(_))
}

// Empty arrays deserialize as Matches regardless of which mode the caller
// requested. Nonempty rows have a distinct shape for each mode.
fn search_answer(p: &SearchParams, v: &Value) -> Option<Envelope<SearchRows>> {
    let mode = search_args_with_mode(p)?.1?;
    let mut e = serde_json::from_value::<Envelope<SearchRows>>(v.clone()).ok()?;
    match (mode, &e.results) {
        (Mode::RepoCounts, SearchRows::Matches(rows)) if rows.is_empty() => {
            e.results = SearchRows::Counts(Vec::new());
        }
        (Mode::Files, SearchRows::Matches(rows)) if rows.is_empty() => {
            e.results = SearchRows::Files(Vec::new());
        }
        (Mode::Matches, SearchRows::Matches(_))
        | (Mode::Files, SearchRows::Files(_))
        | (Mode::RepoCounts, SearchRows::Counts(_)) => {}
        _ => return None,
    }
    Some(e)
}

/// Render the search page (pure: used by the handler and the tests).
/// Returns the status and the HTML.
///
/// `ranking`: the server serves ranked order to the page (`[serve.rank]
/// enabled`, no alt backend), so a list of files offers the order link
/// (ranking design §8.5). A function of the configuration only.
pub fn render(
    p: &SearchParams,
    o: Outcome<'_>,
    assets: &AssetPaths,
    signed_in: Option<(&str, &str)>,
    ranking: bool,
) -> (u16, String) {
    // The page's own cursor goes only into its next- and first-page
    // links; every other link starts the search again.
    let paged = p;
    let first = p.first_page();
    let p = &first;
    let mut h = Html::new();
    let title = p.q.as_deref().unwrap_or("Search");
    let unscoped = SearchParams {
        repo: None,
        dir: None,
        ..p.clone()
    }
    .url();
    let scope = p.repo.as_deref().map(|repo| html::Scope {
        repo,
        dir: p.dir.as_deref().unwrap_or(""),
        drop_url: &unscoped,
    });
    html::open(
        &mut h,
        &html::Frame {
            title,
            signed_in,
            query: Some(p.q.as_deref().unwrap_or("")),
            refs: &p.refs,
            section: html::Section::Search,
            scope,
        },
        assets,
    );
    h.raw("<h1 class=\"vh\">Search results</h1>");
    // A scoped search says so in words, with the exact query sent in
    // small print (design §15.5).
    if let (Some(sc), Some(sent)) = (&scope, sent_query(p)) {
        h.raw("<p class=\"scopeline\">Searching in <a")
            .attr(
                "href",
                &crate::web::url::TreeParams::of(sc.repo, None, sc.dir).url(),
            )
            .raw(">")
            .text(sc.repo);
        if !sc.dir.is_empty() {
            h.raw("/").text(sc.dir).raw("/");
        }
        h.raw("</a> · <a")
            .attr("href", &unscoped)
            .raw(">search everywhere</a></p><p class=\"meta sent\">Query sent: <code>")
            .text(&sent)
            .raw("</code></p>");
    }
    if p.q.as_deref().is_some_and(quoted_backslash) {
        h.raw(QUOTED_BACKSLASH);
    }
    let status = match o {
        Outcome::Empty => {
            h.raw(SYNTAX);
            200
        }
        Outcome::Err(status, v) => {
            match ToolErr::of(v) {
                Some(e) => {
                    error_block(&mut h, &e);
                    // A next-page link the tool refused (expired with its
                    // index state, another person's, or edited): the way
                    // back, keyed by the request and the code alone.
                    if paged.cursor.is_some()
                        && matches!(e.code.as_str(), "snapshot_expired" | "invalid_argument")
                    {
                        h.raw("<p class=\"more\">This next-page link no longer works: such links expire with the index state they were made for, and work only for the person they were made for. <a")
                            .attr("href", &p.url())
                            .raw(">Start again from the first page</a>.</p>");
                    }
                    if made_call(p) {
                        if let Some(x) = refs_rewrite(p, &e.code) {
                            try_link(&mut h, &x.url(), &x.refs[0]);
                        }
                        h.raw("<p class=\"explain\">");
                        explain_link(&mut h, p);
                        h.raw("</p>");
                    }
                    call_block(&mut h, p);
                }
                None => {
                    h.raw(INTERNAL);
                    call_block(&mut h, p);
                }
            }
            status
        }
        Outcome::CommitHistory(v) => {
            if history_results(&mut h, p, paged.cursor.is_some(), v).is_some() {
                200
            } else {
                h.raw(UNREADABLE);
                call_block(&mut h, p);
                500
            }
        }
        Outcome::Ok(v) => match search_answer(p, v) {
            Some(e)
                if order_fits_rank(v)
                    && rank_fits_rows(&e)
                    && e.order != OrderV::NavRole
                    && crate::web::view::history_free(&e) =>
            {
                results(&mut h, p, paged.cursor.is_some(), ranking, &e);
                200
            }
            _ => {
                // Fail closed: a response the page cannot fully show is
                // not shown in part; nor is one whose `order` and `rank`
                // disagree (a server bug: the page would name one order
                // and show another). The same page for both, naming
                // nothing of the answer.
                h.raw(UNREADABLE);
                call_block(&mut h, p);
                500
            }
        },
    };
    html::close(&mut h);
    (status, h.finish())
}

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct HistoryRow {
    repo: String,
    commit: String,
    subject: String,
    #[serde(default)]
    subject_cut: bool,
    author: super::view::PersonV,
    committer: super::view::PersonV,
}

fn history_results(h: &mut Html, p: &SearchParams, later: bool, value: &Value) -> Option<()> {
    use super::history::{person, subject};
    let args = search_args(p)?;
    if !crate::history::search::request("search_code", &args).is_ok_and(|r| r.is_some()) {
        return None;
    }
    let e: Envelope<Vec<HistoryRow>> = serde_json::from_value(value.clone()).ok()?;
    let coverage = e.history.as_ref()?;
    let meta = e.meta.as_ref()?;
    if e.order != OrderV::History
        || e.rank.is_some()
        || meta.merges != "no diff"
        || (e.complete && (e.cursor.is_some() || e.truncation_reason.is_some()))
        || e.before
            .unwrap_or(0)
            .checked_add(e.results.len() as u64)
            .is_none()
        || (!later && e.before.is_some())
        || coverage.windows(2).any(|w| w[0].repo >= w[1].repo)
        || coverage.iter().any(|c| {
            crate::canon::repo_id(&c.repo).is_err()
                || c.commits_in_scope.is_some_and(|n| n < c.commits_walked)
                || (e.complete && c.commits_in_scope != Some(c.commits_walked))
        })
        || e.results.iter().any(|row| {
            !crate::core::looks_like_commit(&row.commit)
                || coverage
                    .binary_search_by(|c| c.repo.cmp(&row.repo))
                    .is_err()
        })
        || e.results.windows(2).any(|w| {
            let a = &w[0];
            let b = &w[1];
            (std::cmp::Reverse(a.committer.time), &a.repo, &a.commit)
                >= (std::cmp::Reverse(b.committer.time), &b.repo, &b.commit)
        })
    {
        return None;
    }
    let n = e.results.len();
    let shown = if n == 1 {
        "1 commit on this page".to_owned()
    } else {
        format!("{n} commits on this page")
    };
    super::view::honesty_panel(h, &e, &shown, true);
    if n == 0 && e.complete {
        h.raw("<p>No matching commits.</p>");
    }
    call_block(h, p);
    for row in &e.results {
        h.raw("<article><h2>").text(&row.repo).raw(" ");
        super::commits::commit_link(h, &row.repo, &row.commit);
        h.raw(" ");
        subject(h, &row.subject, row.subject_cut);
        h.raw("</h2><p>Author ");
        person(h, &row.author);
        h.raw("</p><p>Committer ");
        person(h, &row.committer);
        h.raw("</p></article>");
    }
    pages(h, p, later, n as u64, &e);
    Some(())
}

/// The file view pinned at a row's `indexed_commit` (§4.1, §4.3), at line
/// `line` when given.
fn pinned(repo: &str, rf: &str, path: &str, commit: &str, line: Option<u64>) -> String {
    let lines = line.map(|n| n.to_string());
    let u = FileParams {
        repo: Some(repo.into()),
        ref_name: Some(rf.into()),
        path: Some(path.into()),
        at: Some(commit.into()),
        lines: lines.clone(),
        from: None,
    }
    .url();
    match lines {
        Some(n) => format!("{u}#L{n}"),
        None => u,
    }
}

/// A result group's heading: `repo / path` on the first line, then the
/// row's ref and the counts (the caller writes them inside `.gm` and
/// closes both with `</span></h2>`), and the directory link last.
fn group_head(h: &mut Html, repo: &str, rf: &str, (path, cut): (&str, bool), commit: &str) {
    let (short, kind) = short_ref(rf);
    // The repo links to its root at the row's ref (design §15.2).
    // A heading per result group (WCAG 1.3.1, design §18); the caller
    // closes it.
    h.raw("<h2 class=\"gh\"><span class=\"gt\"><a class=\"repo\"")
        .attr("href", &TreeParams::of(repo, Some(rf), "").url())
        .raw(">")
        .text(repo)
        .raw("</a><span class=\"sep\"> / </span>");
    if cut {
        h.raw("<span class=\"nolink path\">")
            .text(path)
            .raw("</span>");
        path_cut_note(h, true);
    } else {
        h.raw("<a")
            .attr("href", &pinned(repo, rf, path, commit, None))
            .raw("><span class=\"path\">")
            .text(path)
            .raw("</span></a>");
    }
    h.raw("</span> <span class=\"gm\"><span class=\"ref\"")
        .attr("title", rf)
        .raw(">")
        .text(short)
        .raw("</span> <span class=\"kind\">")
        .raw(kind)
        .raw("</span>");
}

/// The directory link that ends a group's heading line (the root for a
/// top-level file).
fn dir_link(h: &mut Html, repo: &str, rf: &str, path: &str) {
    let dir = path.rsplit_once('/').map_or("", |(d, _)| d);
    h.raw(" <a class=\"dirlink\"")
        .attr("href", &TreeParams::of(repo, Some(rf), dir).url())
        .raw(">browse directory</a>");
}

fn plural(h: &mut Html, n: u64, one: &'static str, many: &'static str) {
    h.num(n).raw(if n == 1 { one } else { many });
}

/// `p` is the first page's parameters; `later`: this page was reached
/// with a cursor; `ranking`: as [`render`]'s.
fn results(h: &mut Html, p: &SearchParams, later: bool, ranking: bool, e: &Envelope<SearchRows>) {
    let (n, one, many) = match &e.results {
        SearchRows::Matches(r) => (r.len(), "file", "files"),
        SearchRows::Files(r) => (r.len(), "file", "files"),
        SearchRows::Counts(r) => (r.len(), "repo and ref row", "repo and ref rows"),
    };
    let shown = format!("{n} {} shown", if n == 1 { one } else { many });
    let fs = facets_of(p, e);
    // Two columns when there is something to filter by: the filter column
    // first, so the reading and keyboard order is the visual order.
    h.raw(if fs.is_some() {
        "<div class=\"sr has-facets\">"
    } else {
        "<div class=\"sr\">"
    });
    if let Some(fs) = &fs {
        facets(h, fs);
    }
    h.raw("<div class=\"sr-main\">");
    honesty(h, e, &shown);
    limits(h, p, &e.results);
    if n == 0 {
        h.raw("<p class=\"empty\">No results. ");
        explain_link(h, p);
        h.raw("</p>");
        h.raw(SYNTAX);
    } else {
        h.raw("<p class=\"explain\">");
        explain_link(h, p);
        h.raw("</p>");
    }
    call_block(h, p);
    match &e.results {
        SearchRows::Matches(rows) => {
            if ranking {
                order_choice(h, p, e.order.as_str());
            }
            if !rows.is_empty() {
                context_choice(h, p);
            }
            let m = search_args(p).and_then(|a| Matcher::for_search(&a));
            matches(h, p, rows, m.as_ref())
        }
        SearchRows::Files(rows) => {
            if ranking {
                order_choice(h, p, e.order.as_str());
            }
            files(h, rows)
        }
        SearchRows::Counts(rows) => counts(h, rows),
    }
    pages(h, p, later, n as u64, e);
    if !later
        && e.truncation_reason
            .as_ref()
            .is_some_and(|t| t.kind == "k_limit")
    {
        let k_now =
            p.k.as_deref()
                .and_then(|k| k.parse::<usize>().ok())
                .unwrap_or(DEFAULT_K);
        if let Some(m) = p.more(k_now) {
            let href = format!("{}#g{k_now}", m.url());
            h.raw("<p class=\"more\"><a")
                .attr("href", &href)
                .raw(">More results (k = ")
                .text(m.k.as_deref().unwrap_or(""))
                .raw(")</a></p>");
        }
    }
    h.raw("</div></div>");
}

/// The limits the page sent with the search, in words, from
/// [`search_args`] (the arguments the handler sends): `k`, lines per file
/// and context lines. A function of the request alone.
fn limits(h: &mut Html, p: &SearchParams, rows: &SearchRows) {
    if matches!(rows, SearchRows::Counts(_)) {
        return; // repo_counts has no k, lines-per-file or context limit.
    }
    let Some(a) = search_args(p) else {
        return;
    };
    h.raw("<p class=\"limits\"><span class=\"lt\">Limits</span> ");
    match a.get("k").and_then(Value::as_u64) {
        Some(k) => {
            h.raw("up to ").num(k).raw(" files (k = ").num(k).raw(")");
        }
        None => {
            h.raw("up to ")
                .num(DEFAULT_K as u64)
                .raw(" files (k = ")
                .num(DEFAULT_K as u64)
                .raw(", the default)");
        }
    }
    if let SearchRows::Matches(_) = rows {
        match a.get("lines_per_file").and_then(Value::as_u64) {
            Some(n) => {
                h.raw(" · up to ").num(n);
                h.raw(if n == 1 {
                    " matching line per file"
                } else {
                    " matching lines per file"
                });
            }
            None => {
                h.raw(" · every matching line per file");
            }
        }
        if let Some(c) = a.get("context").and_then(Value::as_u64) {
            h.raw(" · ").num(c);
            h.raw(if c == 1 {
                " context line"
            } else {
                " context lines"
            });
        }
    }
    h.raw("</p>");
}

/// One value of a filter: its label, the URL that applies it (or, when it
/// is applied, drops it), whether it is applied, and how many result rows
/// have it.
struct Facet {
    label: String,
    hint: Option<&'static str>,
    href: String,
    on: bool,
    n: u64,
}

/// The filter column's lists.
struct Facets {
    repos: Vec<Facet>,
    refs: Vec<Facet>,
    langs: Vec<Facet>,
    /// The counts are exact: the answer is complete and was not cut.
    exact: bool,
}

/// `lang:` can be added to `q` as one more term: not when `q` already has
/// a language, or an `or` (a term after it would bind to one branch only).
fn lang_addable(q: &str) -> bool {
    !q.split_whitespace().any(|t| {
        let t = t.trim_start_matches(['(', '-']);
        t.eq_ignore_ascii_case("or")
            || t.to_ascii_lowercase().starts_with("lang:")
            || t.to_ascii_lowercase().starts_with("l:")
    })
}

/// The one `lang:` (or `l:`) term of `q`, and `q` without it, when that
/// term can be dropped as a whole: a single unnegated term with a plain
/// value, in a query with no `or`, no quotes and no negated group.
fn lang_applied(q: &str) -> Option<(&str, String)> {
    if q.contains('"') {
        return None;
    }
    let mut found = None;
    let mut at = 0;
    let mut prev = "";
    for t in q.split_whitespace() {
        // A negated group: dropping a term inside it changes what it negates.
        if t.starts_with("-(") || (prev == "-" && t.starts_with('(')) {
            return None;
        }
        prev = t;
        let start = at + q[at..].find(t)?;
        at = start + t.len();
        let low = t.to_ascii_lowercase();
        if low == "or" {
            return None;
        }
        let bare = t.trim_start_matches(['(', '-']);
        let bl = bare.to_ascii_lowercase();
        let v = if let Some(v) = bl.strip_prefix("lang:") {
            &bare[bare.len() - v.len()..]
        } else if let Some(v) = bl.strip_prefix("l:") {
            &bare[bare.len() - v.len()..]
        } else {
            continue;
        };
        let plain = !v.is_empty()
            && v.bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"._+#-".contains(&b));
        if found.is_some() || bare.len() != t.len() || !plain {
            return None;
        }
        found = Some((v, start, at));
    }
    let (v, s, e) = found?;
    let rest = format!("{} {}", q[..s].trim_end(), q[e..].trim_start());
    Some((v, rest.trim().to_string()))
}

/// The spelling of a language for a `lang:` term: its name, or its first
/// alias when the name is not one plain word (`go module` → `go.mod`).
fn lang_term(l: &crate::lang::Lang) -> Option<&'static str> {
    let plain = |s: &str| {
        !s.is_empty()
            && s.bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'.' || b == b'_')
    };
    std::iter::once(l.name)
        .chain(l.aliases.iter().copied())
        .find(|s| plain(s))
}

/// The filter column of a result page (design brief §3): the repositories,
/// refs and languages of the rows shown, each a link to the same search
/// narrowed by the parameters the page already has (`repo`, `refs`) or by
/// one `lang:` term. Counts are files shown (for a ref, its files on that
/// ref), given only when the answer is complete and uncut, when they are
/// every matching file. `None` when
/// there is nothing to filter (no rows, or per-repo counts).
fn facets_of(p: &SearchParams, e: &Envelope<SearchRows>) -> Option<Facets> {
    let rows: Vec<(&str, &str, &str)> = match &e.results {
        SearchRows::Matches(r) => r
            .iter()
            .map(|x| (x.repo.as_str(), x.ref_name.as_str(), x.path.as_str()))
            .collect(),
        SearchRows::Files(r) => r
            .iter()
            .map(|x| (x.repo.as_str(), x.ref_name.as_str(), x.path.as_str()))
            .collect(),
        SearchRows::Counts(_) => return None,
    };
    if rows.is_empty() {
        return None;
    }
    let exact = e.complete && e.truncation_reason.is_none();
    let fresh = SearchParams {
        k: None,
        ..p.clone()
    };
    // A row is one file on one ref. Repositories and languages count
    // files, each (repo, path) once however many refs it is on; a ref
    // counts its own rows, which are its files.
    let mut files: std::collections::BTreeSet<(&str, &str)> = Default::default();
    let mut repos: std::collections::BTreeMap<&str, u64> = Default::default();
    let mut refs: std::collections::BTreeMap<&str, u64> = Default::default();
    let mut langs: std::collections::BTreeMap<&'static str, u64> = Default::default();
    for (repo, rf, path) in &rows {
        *refs.entry(rf).or_default() += 1;
        if !files.insert((repo, path)) {
            continue;
        }
        *repos.entry(repo).or_default() += 1;
        if let Some(t) = crate::lang::LANGS
            .iter()
            .find(|l| l.matches(path))
            .and_then(lang_term)
        {
            *langs.entry(t).or_default() += 1;
        }
    }
    let repos = repos
        .into_iter()
        .map(|(r, n)| {
            let on = p.repo.as_deref() == Some(r) && p.dir.is_none();
            let to = SearchParams {
                repo: (!on).then(|| r.to_string()),
                dir: None,
                ..fresh.clone()
            };
            Facet {
                label: r.to_string(),
                hint: None,
                href: to.url(),
                on,
                n,
            }
        })
        .collect();
    let refs = refs
        .into_iter()
        .map(|(rf, n)| {
            let on = p.refs.len() == 1 && p.refs[0] == rf;
            let (short, kind) = short_ref(rf);
            let to = SearchParams {
                refs: if on { Vec::new() } else { vec![rf.to_string()] },
                ..fresh.clone()
            };
            Facet {
                label: short.to_string(),
                hint: Some(kind),
                href: to.url(),
                on,
                n,
            }
        })
        .collect();
    let q = p.q.as_deref().unwrap_or("");
    let langs = if let Some((t, rest)) = lang_applied(q) {
        vec![Facet {
            label: t.to_string(),
            hint: None,
            href: SearchParams {
                q: Some(rest),
                ..fresh.clone()
            }
            .url(),
            on: true,
            n: files.len() as u64,
        }]
    } else if lang_addable(q) {
        langs
            .into_iter()
            .map(|(t, n)| Facet {
                label: t.to_string(),
                hint: None,
                href: SearchParams {
                    q: Some(format!("{q} lang:{t}")),
                    ..fresh.clone()
                }
                .url(),
                on: false,
                n,
            })
            .collect()
    } else {
        Vec::new()
    };
    Some(Facets {
        repos,
        refs,
        langs,
        exact,
    })
}

fn facet_list(h: &mut Html, title: &'static str, fs: &[Facet], exact: bool) {
    if fs.is_empty() {
        return;
    }
    h.raw("<section class=\"facet\"><h3>")
        .raw(title)
        .raw("</h3><ul>");
    for f in fs {
        h.raw("<li><a").attr("href", &f.href);
        if f.on {
            h.raw(" aria-current=\"true\"");
        }
        h.raw(">");
        if f.on {
            h.raw("<span class=\"vh\">Remove filter: </span>");
        }
        h.raw("<span class=\"fname\"")
            .attr("title", &f.label)
            .raw(">")
            .text(&f.label)
            .raw("</span>");
        if let Some(k) = f.hint {
            h.raw(" <span class=\"kind\">").raw(k).raw("</span>");
        }
        if exact {
            h.raw(" <span class=\"n\">").num(f.n);
            h.raw(if f.n == 1 {
                "<span class=\"vh\"> file</span>"
            } else {
                "<span class=\"vh\"> files</span>"
            });
            h.raw("</span>");
        }
        h.raw("</a></li>");
    }
    h.raw("</ul></section>");
}

fn facets(h: &mut Html, fs: &Facets) {
    h.raw("<aside class=\"facets\" aria-labelledby=\"facets-h\"><h2 id=\"facets-h\">Filter results</h2>");
    facet_list(h, "Repositories", &fs.repos, fs.exact);
    facet_list(h, "Refs", &fs.refs, fs.exact);
    facet_list(h, "Languages", &fs.langs, fs.exact);
    h.raw(if fs.exact {
        "<p class=\"facet-note\">Counts are files, each once however many refs it is on, and exact: the results are complete.</p>"
    } else {
        "<p class=\"facet-note\">From the files shown. No counts: the results are not complete.</p>"
    });
    h.raw("</aside>");
}

/// Where this page is in the answer, and the links to the next and first
/// pages: plain links, no JavaScript (as `/symbol`'s).
fn pages<T>(h: &mut Html, p: &SearchParams, later: bool, shown: u64, e: &Envelope<T>) {
    if e.cursor.is_none() && !later {
        return;
    }
    let before = e.before.unwrap_or(0);
    h.raw("<p class=\"more\">");
    if shown > 0 {
        h.raw("This page shows results ")
            .num(before + 1)
            .raw(" to ")
            .num(before + shown)
            .raw(".");
    } else if before == 0 && e.order == OrderV::History {
        h.raw("No commits to show on this page.");
    } else {
        h.raw("This page shows no results after the ")
            .num(before)
            .raw(" on the earlier pages.");
    }
    if let Some(cur) = &e.cursor {
        let mut n = p.clone();
        n.cursor = Some(cur.clone());
        h.raw(" <a rel=\"next\"")
            .attr("href", &n.url())
            .raw(">Next page</a>");
    }
    if later {
        h.raw(" <a").attr("href", &p.url()).raw(">First page</a>");
    }
    h.raw("</p>");
}

/// Most bytes of a results page whose line numbers are links [T]. Each
/// link repeats the file's path, which can be thousands of bytes, so many
/// matching lines in such a file would make a very large page. Past it the numbers are shown without a link.
const LINKED_BYTES: usize = 8 << 20;

fn matches(h: &mut Html, p: &SearchParams, rows: &[MatchRow], m: Option<&Matcher>) {
    if rows.is_empty() {
        return;
    }
    h.raw("<ol class=\"results\">");
    for (i, r) in rows.iter().enumerate() {
        h.raw("<li class=\"g\" tabindex=\"-1\"")
            .attr("id", &format!("g{i}"))
            .raw(">");
        group_head(
            h,
            &r.repo,
            &r.ref_name,
            (&r.path, r.path_cut),
            &r.indexed_commit,
        );
        h.raw(" <span class=\"mc\">");
        plural(h, r.match_count, " matching line", " matching lines");
        h.raw("</span>");
        if r.cut_lines > 0 {
            h.raw(" <span class=\"cut\">");
            plural(h, r.cut_lines, " line cut", " lines cut");
            h.raw("</span>");
        }
        if r.context_cut_lines > 0 {
            h.raw(" <span class=\"cut\">");
            plural(
                h,
                r.context_cut_lines,
                " context line cut",
                " context lines cut",
            );
            h.raw("</span>");
        }
        dir_link(h, &r.repo, &r.ref_name, &r.path);
        h.raw("</span></h2><table class=\"code\"><tbody>");
        // Matched and context lines in line order; a window that touches
        // or overlaps the next is one block (§16.2).
        let mut all: Vec<(u64, bool, &str)> = r
            .lines
            .iter()
            .map(|(n, t)| (*n, true, t.as_str()))
            .chain(r.context.iter().map(|(n, t)| (*n, false, t.as_str())))
            .collect();
        all.sort_by_key(|x| x.0);
        let mut prev: Option<u64> = None;
        for (n, hit, text) in all {
            if !r.context.is_empty() && prev.is_some_and(|p| n > p + 1) {
                h.raw("<tr class=\"gap\"><th scope=\"row\">⋯</th><td></td></tr>");
            }
            prev = Some(n);
            let text = crate::web::file::crlf(text);
            let spans: Vec<(usize, usize, &'static str)> = if hit {
                m.map(|m| m.spans(text))
                    .unwrap_or_default()
                    .into_iter()
                    .map(|(a, b)| (a, b, "<mark>"))
                    .collect()
            } else {
                Vec::new()
            };
            h.raw(if hit { "<tr>" } else { "<tr class=\"ctx\">" })
                .raw("<th scope=\"row\">");
            if r.path_cut || h.written() > LINKED_BYTES {
                h.num(n);
            } else {
                h.raw("<a")
                    .attr(
                        "href",
                        &pinned(&r.repo, &r.ref_name, &r.path, &r.indexed_commit, Some(n)),
                    )
                    .raw(">")
                    .num(n)
                    .raw("</a>");
            }
            h.raw("</th><td><code>")
                .text_spans(text, &spans, "</mark>")
                .raw("</code></td></tr>");
        }
        h.raw("</tbody></table>");
        if r.text_lossy {
            lossy_note(h);
        }
        if let Some(why) = &r.context_cut {
            h.raw("<p class=\"omitted\">Context stops here: this file and the files after it are shown without context lines, ")
                .raw(match why.as_str() {
                    "response_size" => "to keep the response within its size limit",
                    "unreadable" => "because this file could not be read again for them",
                    "deadline" => "because the search ran out of time for them",
                    _ => "for a reason this page does not know",
                })
                .raw(". Every matching line is still shown.</p>");
        }
        if r.lines_omitted > 0 && p.lpf.as_deref() == Some("all") {
            // Asked for every line already: these did not fit the answer.
            h.raw("<p class=\"omitted\">");
            plural(
                h,
                r.lines_omitted,
                " more matching line in this file does not fit this page",
                " more matching lines in this file do not fit this page",
            );
            h.raw("</p>");
        } else if r.lines_omitted > 0 {
            let mut all = p.clone();
            all.lpf = Some("all".into());
            h.raw("<p class=\"omitted\"><a")
                .attr("href", &all.url())
                .raw(">+");
            plural(
                h,
                r.lines_omitted,
                " more matching line in this file",
                " more matching lines in this file",
            );
            h.raw("</a></p>");
        }
        h.raw("</li>");
    }
    h.raw("</ol>");
}

/// "Order: canonical · ranked" (ranking design §8.5): the answer's own
/// order marked, the other a link to the first page of the same search in
/// it (`k` kept; a cursor belongs to its order). Never on `repo_counts`,
/// which has no order.
fn order_choice(h: &mut Html, p: &SearchParams, now: &str) {
    h.raw("<p class=\"ctxchoice\">Order:");
    for (i, (o, label)) in [("canonical", "canonical"), ("rank", "ranked")]
        .into_iter()
        .enumerate()
    {
        h.raw(if i == 0 { " " } else { " · " });
        if o == now {
            h.raw("<strong aria-current=\"true\">")
                .raw(label)
                .raw("</strong>");
        } else {
            let q = SearchParams {
                order: Some(o.to_string()),
                ..p.first_page()
            };
            h.raw("<a")
                .attr("href", &q.url())
                .raw(">")
                .raw(label)
                .raw("</a>");
        }
    }
    h.raw("</p>");
}

/// "Context lines: 0 · 2 · 5", links to the same search (§16.2).
fn context_choice(h: &mut Html, p: &SearchParams) {
    let now = p
        .ctx
        .as_deref()
        .and_then(|c| c.parse::<u64>().ok())
        .unwrap_or(DEFAULT_CTX);
    h.raw("<p class=\"ctxchoice\">Context lines:");
    for (i, c) in CTX_CHOICES.iter().enumerate() {
        h.raw(if i == 0 { " " } else { " · " });
        if *c == now {
            h.raw("<strong aria-current=\"true\">")
                .num(*c)
                .raw("</strong>");
        } else {
            let mut q = p.clone();
            q.ctx = (*c != DEFAULT_CTX).then(|| c.to_string());
            h.raw("<a")
                .attr("href", &q.url())
                .raw(">")
                .num(*c)
                .raw("</a>");
        }
    }
    h.raw("</p>");
}

fn files(h: &mut Html, rows: &[FileRow]) {
    if rows.is_empty() {
        return;
    }
    h.raw("<ol class=\"results\">");
    for (i, r) in rows.iter().enumerate() {
        h.raw("<li class=\"g\" tabindex=\"-1\"")
            .attr("id", &format!("g{i}"))
            .raw(">");
        group_head(
            h,
            &r.repo,
            &r.ref_name,
            (&r.path, r.path_cut),
            &r.indexed_commit,
        );
        h.raw(" <span class=\"mc\">");
        plural(h, r.match_count, " matching line", " matching lines");
        h.raw("</span>");
        dir_link(h, &r.repo, &r.ref_name, &r.path);
        h.raw("</span></h2></li>");
    }
    h.raw("</ol>");
}

fn counts(h: &mut Html, rows: &[CountRow]) {
    if rows.is_empty() {
        return;
    }
    // In a narrow window the table scrolls sideways in its own box
    // (`.tscroll`) rather than break a word inside a cell.
    h.raw("<div class=\"tscroll\" role=\"region\" aria-label=\"Counts by repository and ref\" tabindex=\"0\"><table class=\"counts\"><thead><tr><th scope=\"col\">repo</th><th scope=\"col\">ref</th><th scope=\"col\">commit</th><th scope=\"col\">matching lines</th><th scope=\"col\">files</th><th scope=\"col\">exact</th></tr></thead><tbody>");
    for (i, r) in rows.iter().enumerate() {
        let (short, kind) = short_ref(&r.ref_name);
        // The commit counted, as the browse and file pages show one: the
        // first twelve characters, the whole in the title (rank-ui).
        let commit: String = r.indexed_commit.chars().take(12).collect();
        h.raw("<tr class=\"g\" tabindex=\"-1\"")
            .attr("id", &format!("g{i}"))
            .raw("><td><a")
            .attr(
                "href",
                &TreeParams::of(&r.repo, Some(&r.ref_name), "").url(),
            )
            .raw(">")
            .text(&r.repo)
            .raw("</a></td><td")
            .attr("title", &r.ref_name)
            .raw(">")
            .text(short)
            .raw(" <span class=\"kind\">")
            .raw(kind)
            .raw("</span></td><td><span class=\"commit\"")
            .attr("title", &r.indexed_commit)
            .raw(">")
            .text(&commit)
            .raw("</span></td><td>")
            .num(r.match_count)
            .raw("</td><td>")
            .num(r.file_count)
            .raw("</td><td>")
            .raw(if r.exact { "exact" } else { "lower bound" })
            .raw("</td></tr>");
    }
    h.raw("</tbody></table></div>");
}

/// `GET /search`.
pub(crate) async fn search_page(State(st): State<Arc<UiState>>, req: Request) -> Response {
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
                section: html::Section::Search,
                scope: None,
            },
            &st.assets,
        );
        h.raw("<h1>Bad request</h1><p>The address is not a valid query string.</p>");
        html::close(&mut h);
        return timed(page(400, h.finish()), t0, Duration::ZERO);
    };
    let p = SearchParams::from_pairs(&pairs);
    let ranking = st.core.rank_config().enabled && st.core.backend_name().is_none();
    // `ctx` is the page's own parameter: checked here, in plain words,
    // before any call (browser round 2).
    if let Some(e) = ctx_error(&p) {
        let (status, body) = render(
            &p,
            Outcome::Err(400, &e.to_json()),
            &st.assets,
            who,
            ranking,
        );
        return timed(page(status, body), t0, Duration::ZERO);
    }
    let Some(mut args) = search_args(&p) else {
        let (status, body) = render(&p, Outcome::Empty, &st.assets, who, ranking);
        return timed(page(status, body), t0, Duration::ZERO);
    };
    // A next-page link: the same one call, with the tool's cursor.
    if let Some(c) = &p.cursor {
        args["cursor"] = json!(c);
    }
    // Through `run_tools`, as every page, so `tool` in `Server-Timing`
    // means the same everywhere (§17.6 R12).
    let (r, tool) = run_timed(&st, s.principal.clone(), move |call| {
        call("search_code", &args)
    })
    .await;
    let r = r.and_then(|x| x);
    let (status, body) = match &r {
        Ok(o)
            if st.core.toolset().has_history()
                && o.get("order").and_then(Value::as_str) == Some("history") =>
        {
            render(&p, Outcome::CommitHistory(o), &st.assets, who, ranking)
        }
        Ok(o) => {
            if !order_fits_rank(o) {
                // Operator log only: the two facts, never the query, a
                // repository, a ref or a row.
                eprintln!(
                    "web /search: search_code answer refused: order is rank: {}, rank present: {}",
                    o.get("order").and_then(Value::as_str) == Some("rank"),
                    o.get("rank").is_some_and(|r| !r.is_null()),
                );
            } else if let Some(e) = search_answer(&p, o) {
                // Operator log only, as above.
                if !rank_fits_rows(&e) {
                    eprintln!(
                        "web /search: search_code answer refused: rank present on repo_counts"
                    );
                } else if e.order == OrderV::NavRole {
                    eprintln!("web /search: search_code answer refused: order is nav_role");
                } else if !crate::web::view::history_free(&e) {
                    eprintln!("web /search: search_code answer refused: history fields");
                }
            }
            render(&p, Outcome::Ok(o), &st.assets, who, ranking)
        }
        Err(e) => render(
            &p,
            Outcome::Err(status_of(e.code), &e.to_json()),
            &st.assets,
            who,
            ranking,
        ),
    };
    timed(page(status, body), t0, tool)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn env(rows: Value) -> Envelope<SearchRows> {
        serde_json::from_value(json!({
            "complete": true, "truncation_reason": null, "exact_topk": true,
            "order": "canonical", "generation": "g", "snapshot": "s",
            "index_lag_s": null, "perm_as_of": "t", "perm_staleness_s": 0,
            "perm_source": "static", "skipped": [], "results": rows,
        }))
        .unwrap()
    }

    fn row(rf: &str, path: &str) -> Value {
        json!({"repo": "acme/pay", "ref": rf, "path": path,
               "indexed_commit": "c", "match_count": 1})
    }

    #[test]
    fn a_file_on_two_refs_counts_once_per_repo_and_once_per_ref() {
        let e = env(json!([
            row("refs/heads/main", "src/a.rs"),
            row("refs/tags/v1", "src/a.rs"),
        ]));
        let p = SearchParams {
            q: Some("needle".into()),
            ..Default::default()
        };
        let f = facets_of(&p, &e).unwrap();
        assert!(f.exact);
        let n = |v: &[Facet]| v.iter().map(|x| (x.label.clone(), x.n)).collect::<Vec<_>>();
        assert_eq!(n(&f.repos), [("acme/pay".to_string(), 1)]);
        assert_eq!(n(&f.refs), [("main".to_string(), 1), ("v1".to_string(), 1)]);
        assert_eq!(n(&f.langs), [("rust".to_string(), 1)]);
    }

    #[test]
    fn an_applied_language_is_shown_with_a_link_that_drops_it() {
        assert_eq!(
            lang_applied("foo lang:go bar"),
            Some(("go", "foo bar".to_string()))
        );
        assert_eq!(lang_applied("L:rust x"), Some(("rust", "x".to_string())));
        assert_eq!(lang_applied("a lang:go or b"), None);
        assert_eq!(lang_applied("a -lang:go"), None);
        assert_eq!(lang_applied("\"x lang:go\""), None);
        assert_eq!(lang_applied("lang:go lang:rust"), None);
        assert_eq!(lang_applied("needle"), None);
        assert_eq!(lang_applied("-( foo lang:go )"), None);
        assert_eq!(lang_applied("- ( foo lang:go )"), None);
        assert_eq!(
            lang_applied("( foo lang:go )"),
            Some(("go", "( foo )".to_string()))
        );
    }
}
