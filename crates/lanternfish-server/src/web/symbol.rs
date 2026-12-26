//! The symbol page (design `web-ui.md` §16.3):
//! `/symbol?sym=…[&kind=references][&repo=…][&ref=…][&in=all]`.
//!
//! - One `lf_nav_definitions` or `lf_nav_references` call per page, made
//!   only when the server has nav on and the request is well formed (both
//!   decided by the request and the configuration alone, before any call).
//! - Everything shown is the tool's: rows, exact counts, order, the "N
//!   more" figure and the honesty panel, all computed post-ACL over what
//!   the person can read (nav.md §8.2). The page adds no call that depends
//!   on an answer, so a symbol defined only where the person cannot read
//!   looks exactly like a symbol with no definition.
//! - Labels say what they are: by name, not type-checked. A `definition`
//!   row is a syntactic definition capture; nothing is called *the*
//!   definition.
//! - **Next page** (D47 item 3): when the tool's answer has
//!   `results.cursor`, a plain link to the same URL with `cursor` set
//!   (no JavaScript). The page with a cursor makes the same one call with
//!   `cursor` added; the cursor is the tool's (lease-bound, bound to the
//!   person, the tool and its arguments), so a stale or foreign link is
//!   the tool's refusal, shown with a link back to the first page.

use std::sync::Arc;

use axum::extract::{Request, State};
use axum::response::Response;
use serde_json::{Value, json};

use std::time::{Duration, Instant};

use crate::web::html::{self, AssetPaths, Html};
use crate::web::session::mask;
use crate::web::url::{FileParams, SymbolParams, TreeParams, decode_query};
use crate::web::view::{
    Envelope, NavOut, NavRowV, ToolErr, browse_panel, path_cut_note, person_error, short_ref,
    status_of, unparsed_words,
};
use crate::web::{UiState, page, require_session, run_timed, timed};

/// Rows asked per page [T] (the tool's maximum is 200).
pub const SYMBOL_LIMIT: u64 = 100;

/// What the request asks, once checked (pure).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Ask {
    /// No `sym`: the form only.
    Form,
    /// A request the page refuses itself: the message.
    Bad(&'static str),
    /// The tool and its arguments.
    Call(&'static str, Value),
}

/// Whether the page lists definitions (else references).
fn is_defs(p: &SymbolParams) -> bool {
    p.kind.as_deref() != Some("references")
}

/// Whether the page searches one repository (else all).
fn in_repo(p: &SymbolParams) -> bool {
    match p.scope.as_deref() {
        Some("all") => false,
        Some(_) => true,
        None => p.repo.is_some(),
    }
}

/// The call a request makes (pure: a function of the URL alone).
pub fn ask(p: &SymbolParams) -> Ask {
    let Some(sym) = &p.sym else {
        return Ask::Form;
    };
    if !matches!(p.kind.as_deref(), None | Some("definitions" | "references")) {
        return Ask::Bad("kind must be definitions or references.");
    }
    if !matches!(p.scope.as_deref(), None | Some("repo" | "all")) {
        return Ask::Bad("in must be repo or all.");
    }
    let tool = if is_defs(p) {
        "lf_nav_definitions"
    } else {
        "lf_nav_references"
    };
    let mut a = json!({"symbol": sym, "limit": SYMBOL_LIMIT});
    if in_repo(p) {
        let Some(repo) = &p.repo else {
            return Ask::Bad("Choose a repository, or search all of them (in=all).");
        };
        a["repo"] = json!(repo);
        if let Some(r) = &p.ref_name {
            a["ref"] = json!(r);
        }
    }
    if let Some(c) = &p.cursor {
        a["cursor"] = json!(c);
    }
    Ask::Call(tool, a)
}

/// The copy block of the call this page sent (§17.5): [`ask`]'s call,
/// which is exactly what the handler sends. Shown only with an answer or a
/// tool's refusal ([`Outcome::Ok`], [`Outcome::Err`]), which exist only
/// after the call was made (R16).
fn call_block(h: &mut Html, p: &SymbolParams) {
    if let Ask::Call(tool, a) = ask(p) {
        crate::web::copy::block(h, tool, &a, None);
    }
}

/// What a page shows.
#[derive(Debug, Clone, Copy)]
pub enum Outcome<'a> {
    /// Nav is off on this server.
    Off,
    /// The request alone decided the page.
    Asked,
    /// The envelope JSON.
    Ok(&'a Value),
    /// `(status, {"error": …})`.
    Err(u16, &'a Value),
}

/// The role of a row, in words.
fn role_words(r: &NavRowV) -> String {
    match r.role.as_str() {
        "definition" => format!(
            "{} definition (syntactic, by name)",
            r.kind.as_deref().unwrap_or("a")
        ),
        "code" => "in code (by name)".into(),
        "comment" => "in a comment".into(),
        "string" => "in a string".into(),
        _ => format!(
            "not parsed: {}",
            unparsed_words(r.reason.as_deref().unwrap_or(""))
        ),
    }
}

fn form(h: &mut Html, p: &SymbolParams) {
    h.raw("<form class=\"symform\" method=\"get\" action=\"/symbol\"><label for=\"sym\">Symbol</label> <input id=\"sym\" name=\"sym\" type=\"text\" autocomplete=\"off\" spellcheck=\"false\"")
        .value("value", p.sym.as_deref().unwrap_or(""))
        .raw(">");
    for (name, v) in [
        ("kind", &p.kind),
        ("repo", &p.repo),
        ("ref", &p.ref_name),
        ("in", &p.scope),
    ] {
        if let Some(v) = v {
            h.raw("<input type=\"hidden\"")
                .attr("name", name)
                .value("value", v)
                .raw(">");
        }
    }
    h.raw(" <button type=\"submit\">Find</button></form>");
}

/// The definitions/references switch and the scope switch.
fn switches(h: &mut Html, p: &SymbolParams) {
    // Every switch starts a new search: its first page.
    let p = &p.first_page();
    let mut d = p.clone();
    d.kind = None;
    let mut r = p.clone();
    r.kind = Some("references".into());
    h.raw("<p class=\"navtabs\">");
    if is_defs(p) {
        h.raw("<strong aria-current=\"page\">Definitions</strong> · <a")
            .attr("href", &r.url())
            .raw(">References</a>");
    } else {
        h.raw("<a")
            .attr("href", &d.url())
            .raw(">Definitions</a> · <strong aria-current=\"page\">References</strong>");
    }
    h.raw("</p><p class=\"meta\">");
    match (&p.repo, in_repo(p)) {
        (Some(repo), true) => {
            let mut all = p.clone();
            all.scope = Some("all".into());
            h.raw("In <a")
                .attr(
                    "href",
                    &TreeParams::of(repo, p.ref_name.as_deref(), "").url(),
                )
                .raw(">")
                .text(repo);
            if let Some(rf) = &p.ref_name {
                h.raw("</a> at <span class=\"ref\"")
                    .attr("title", rf)
                    .raw(">")
                    .text(short_ref(rf).0)
                    .raw("</span>");
            } else {
                h.raw("</a> (default branch)");
            }
            h.raw(" · <a")
                .attr("href", &all.url())
                .raw(">search all repositories</a>");
        }
        (Some(repo), false) => {
            let mut one = p.clone();
            one.scope = None;
            h.raw("In every repository you can read (default branches) · <a")
                .attr("href", &one.url())
                .raw(">only ")
                .text(repo)
                .raw("</a>");
        }
        (None, _) => {
            h.raw("In every repository you can read (default branches)");
        }
    }
    h.raw("</p>");
}

fn occurrences(h: &mut Html, n: u64) {
    h.num(n).raw(if n == 1 {
        " occurrence"
    } else {
        " occurrences"
    });
}

fn body(h: &mut Html, p: &SymbolParams, e: &Envelope<NavOut>) {
    let r = &e.results;
    let c = &r.counts;
    let sym = p.sym.as_deref().unwrap_or("");
    // Selected rows on earlier pages (a page reached by "Next page").
    let before = c.before.unwrap_or(0);
    let shown = format!(
        "{} of {} occurrence{} shown",
        c.returned,
        c.rows,
        if c.rows == 1 { "" } else { "s" }
    );
    browse_panel(h, e, &shown, &[]);
    call_block(h, p);
    h.raw("<p class=\"meta\">By name, not type-checked: every place this exact name occurs as a whole word in what you can read, each labelled from a syntax parse of its file. A label is not a resolved reference.</p>");
    // Path-only files (binary, too large, symlinks) were not searched
    // (nav.md §7.2 step 6): said here in the open, not only in the panel,
    // whether the answer counted them (stored per-ref counts or a listing,
    // R114 stage B) or could only say so (`skipped_hint`).
    if e.skipped_hint.is_some()
        || e.skipped
            .iter()
            .any(|s| crate::meta::is_path_only(&s.reason))
    {
        h.raw("<p class=\"meta\">Files indexed by path only (binary, very large, symlinks and the like) are not searched by name, so a definition in one would not be listed.</p>");
    }
    if r.nav != "available" {
        h.raw("<p class=\"warn\" role=\"note\">Navigation data is not available for this index yet, so nothing below is labelled from a parse: these are the places the name occurs.</p>");
    }
    let role = |k: &str| c.by_role.get(k).copied().unwrap_or(0);
    // The counts, in words, from the tool's exact figures.
    h.raw("<p class=\"navcounts\">");
    occurrences(h, c.rows);
    h.raw(" in ")
        .num(r.coverage.files)
        .raw(if r.coverage.files == 1 {
            " file"
        } else {
            " files"
        });
    if c.rows > 0 {
        h.raw(": ");
        let parts = [
            (
                "definition",
                " syntactic definition",
                " syntactic definitions",
            ),
            ("code", " in code", " in code"),
            ("comment", " in a comment", " in comments"),
            ("string", " in a string", " in strings"),
            ("unparsed", " not parsed", " not parsed"),
        ];
        let mut first = true;
        for (k, one, many) in parts {
            let n = role(k);
            if n == 0 {
                continue;
            }
            if !first {
                h.raw(", ");
            }
            first = false;
            h.num(n).raw(if n == 1 { one } else { many });
        }
    }
    h.raw(".</p>");
    let searched = if e.complete {
        ""
    } else {
        " in what was searched"
    };
    if c.rows == 0 {
        h.raw("<p class=\"empty\">The name does not occur")
            .raw(searched)
            .raw(".</p>");
        return;
    }
    // The rows in two parts, from the tool's own role labels: the
    // syntactic definitions, and every other occurrence. The Definitions
    // tab leads with the first, the References tab with the second; the
    // other part follows, collapsed and labelled. Within a part, rows are
    // grouped by file in path and line order. Nothing is added: the same
    // rows, regrouped.
    let (defs, others): (Vec<&NavRowV>, Vec<&NavRowV>) =
        r.results.iter().partition(|x| x.role == "definition");
    let def_head = "Syntactic definitions (by name)";
    let other_head = "Other occurrences (not definitions)";
    if is_defs(p) {
        h.raw("<h2 class=\"navh\">").raw(def_head).raw("</h2>");
        if defs.is_empty() && before > 0 && role("definition") > 0 {
            // Definitions come first in this order, so they were all on
            // the earlier pages.
            h.raw("<p class=\"empty\">None on this page: the syntactic definitions are listed first, on the earlier pages.</p>");
        } else if defs.is_empty() {
            h.raw("<p class=\"empty\">No syntactic definition found by name")
                .raw(searched)
                .raw(". The other places the name occurs are listed under \u{201c}")
                .raw(other_head)
                .raw(
                    "\u{201d}; a definition the parser does not recognise would be among them.</p>",
                );
        } else {
            rows_table(h, &defs, sym);
        }
        part(h, other_head, &others, sym, defs.is_empty());
    } else {
        h.raw("<h2 class=\"navh\">").raw(other_head).raw("</h2>");
        if others.is_empty() {
            h.raw("<p class=\"empty\">None shown: every occurrence shown is a syntactic definition.</p>");
        } else {
            rows_table(h, &others, sym);
        }
        part(h, def_head, &defs, sym, false);
    }
    pages(h, p, before, c.returned, c.selected, r.cursor.as_deref());
}

/// Where this page is in the answer, and the links to the next and first
/// pages (D47 item 3): plain links, no JavaScript.
fn pages(
    h: &mut Html,
    p: &SymbolParams,
    before: u64,
    returned: u64,
    selected: u64,
    next: Option<&str>,
) {
    if before + returned >= selected && before == 0 {
        return;
    }
    h.raw("<p class=\"more\">");
    if returned > 0 {
        h.raw("This page shows occurrences ")
            .num(before + 1)
            .raw(" to ")
            .num(before + returned)
            .raw(" of ")
            .num(selected)
            .raw(".");
    } else {
        h.raw("This page shows none of the ")
            .num(selected)
            .raw(" occurrences.");
    }
    match next {
        Some(cur) => {
            let mut n = p.clone();
            n.cursor = Some(cur.to_string());
            h.raw(" <a rel=\"next\"")
                .attr("href", &n.url())
                .raw(">Next page</a>");
        }
        None if before + returned < selected => {
            // A cut the tool cannot page (a budget or deadline stop):
            // said plainly, with the honesty panel above saying why.
            h.raw(" The rest cannot be shown as a next page.");
            if in_repo(p) {
                h.raw(" The search page finds every occurrence of the name.");
            } else {
                h.raw(" Choose one repository to see the others in it.");
            }
        }
        None => {}
    }
    if p.cursor.is_some() {
        h.raw(" <a")
            .attr("href", &p.first_page().url())
            .raw(">First page</a>");
    }
    h.raw("</p>");
}

/// A collapsed part of the page with its rows (`open` when the page has
/// nothing above it).
fn part(h: &mut Html, head: &str, rows: &[&NavRowV], sym: &str, open: bool) {
    if rows.is_empty() {
        return;
    }
    h.raw(if open {
        "<details class=\"navpart\" open><summary>"
    } else {
        "<details class=\"navpart\"><summary>"
    })
    .text(head)
    .raw(": ")
    .num(rows.len() as u64)
    .raw(" shown</summary>");
    rows_table(h, rows, sym);
    h.raw("</details>");
}

/// Where `sym` is in `text`, the shown line of `row`. The row's offsets
/// are the raw line's. In an altered text each U+FFFD (3 bytes) stands for
/// 1 to 3 raw bytes, so the name lies at the raw offset or up to 2 bytes
/// later per U+FFFD before it. The places are the tool's own
/// ([`crate::nav::occurrences`]: whole words, overlapping ones included), so
/// the right one is always among them. `None` (no mark) when several fit, or
/// when the line was cut and the place may lie past the cut.
fn symbol_span(row: &NavRowV, text: &str, sym: &str) -> Option<(usize, usize)> {
    let (a, b) = (row.col_start as usize, row.col_end as usize);
    if !row.text_lossy {
        return (a < b && text.get(a..b).is_some()).then_some((a, b));
    }
    if row.line_cut || sym.is_empty() {
        return None;
    }
    let places = crate::nav::occurrences(text.as_bytes(), sym.as_bytes());
    let mut fits = places.into_iter().filter(|&at| {
        let altered = text[..at].matches(char::REPLACEMENT_CHARACTER).count();
        (a..=a + 2 * altered).contains(&at)
    });
    let at = fits.next()?;
    fits.next().is_none().then_some((at, at + sym.len()))
}

/// Rows grouped by file, in path and line order.
fn rows_table(h: &mut Html, rows: &[&NavRowV], sym: &str) {
    let mut rows = rows.to_vec();
    rows.sort_by(|x, y| {
        (&x.repo, &x.ref_name, &x.path, x.line, x.col_start).cmp(&(
            &y.repo,
            &y.ref_name,
            &y.path,
            y.line,
            y.col_start,
        ))
    });
    h.raw("<table class=\"code navrows\"><tbody>");
    let mut last: Option<(&str, &str, &str)> = None;
    for row in rows {
        let key = (row.repo.as_str(), row.ref_name.as_str(), row.path.as_str());
        let pinned = |line: Option<u64>| FileParams {
            repo: Some(row.repo.clone()),
            ref_name: Some(row.ref_name.clone()),
            path: Some(row.path.clone()),
            at: None,
            lines: line.map(|n| n.to_string()),
            from: None,
        };
        if last != Some(key) {
            let (short, _) = short_ref(&row.ref_name);
            h.raw("<tr class=\"fileh\"><td colspan=\"3\"><a class=\"repo\"")
                .attr(
                    "href",
                    &TreeParams::of(&row.repo, Some(&row.ref_name), "").url(),
                )
                .raw(">")
                .text(&row.repo)
                .raw("</a> · <span class=\"ref\"")
                .attr("title", &row.ref_name)
                .raw(">")
                .text(short)
                .raw("</span> · ");
            if row.path_cut {
                h.raw("<span class=\"nolink path\">")
                    .text(&row.path)
                    .raw("</span>");
                path_cut_note(h, true);
            } else {
                h.raw("<a")
                    .attr("href", &pinned(None).url())
                    .raw("><span class=\"path\">")
                    .text(&row.path)
                    .raw("</span></a>");
            }
            h.raw("</td></tr>");
            last = Some(key);
        }
        let text = crate::web::file::crlf(&row.line_text);
        let spans: Vec<(usize, usize, &'static str)> = symbol_span(row, text, sym)
            .map(|(a, b)| (a, b, "<mark>"))
            .into_iter()
            .collect();
        let link = format!("{}#L{}", pinned(Some(row.line)).url(), row.line);
        // `tr.r`: j/k move between rows, o/Enter open the line (app.js).
        h.raw("<tr class=\"r\" tabindex=\"-1\"><th scope=\"row\">");
        if row.path_cut {
            h.num(row.line);
        } else {
            h.raw("<a")
                .attr("href", &link)
                .raw(">")
                .num(row.line)
                .raw("</a>");
        }
        h.raw("</th><td class=\"role\">")
            .text(&role_words(row))
            .raw("</td><td><code>")
            .text_spans(text, &spans, "</mark>")
            .raw("</code>");
        if row.text_lossy {
            h.raw("<span class=\"meta\">")
                .raw(crate::meta::LOSSY_MARK)
                .raw("</span>");
        }
        h.raw("</td></tr>");
    }
    h.raw("</tbody></table>");
}

/// Render a symbol page (pure). Returns the status and the HTML.
pub fn render(
    p: &SymbolParams,
    o: Outcome<'_>,
    assets: &AssetPaths,
    signed_in: Option<(&str, &str)>,
) -> (u16, String) {
    let mut h = Html::new();
    let sym = p.sym.as_deref().unwrap_or("");
    let title = if sym.is_empty() {
        "Symbol".to_string()
    } else if is_defs(p) {
        format!("Definitions of {sym}")
    } else {
        format!("References to {sym}")
    };
    html::open(
        &mut h,
        &html::Frame {
            title: &title,
            signed_in,
            query: Some(""),
            refs: &[],
            section: html::Section::Search,
            scope: None,
        },
        assets,
    );
    h.raw("<h1 class=\"fh\">");
    if sym.is_empty() {
        h.raw("Find a symbol");
    } else {
        h.raw(if is_defs(p) {
            "Definitions of "
        } else {
            "References to "
        })
        .raw("<code>")
        .text(sym)
        .raw("</code>");
    }
    h.raw("</h1>");
    let status = match o {
        Outcome::Off => {
            h.raw("<p class=\"empty\">Code navigation is off on this server.</p>");
            404
        }
        Outcome::Asked => match ask(p) {
            Ask::Bad(m) => {
                h.raw("<section class=\"error\" role=\"alert\"><h2>Bad request</h2><p>")
                    .raw(m)
                    .raw("</p></section>");
                form(&mut h, p);
                400
            }
            _ => {
                form(&mut h, p);
                200
            }
        },
        Outcome::Err(status, v) => {
            switches(&mut h, p);
            match ToolErr::of(v) {
                Some(e) => {
                    person_error(&mut h, &e);
                    // A next-page link the tool refused (expired with its
                    // index state, another person's, or edited): the way
                    // back, keyed by the request and the code alone.
                    if p.cursor.is_some()
                        && matches!(e.code.as_str(), "snapshot_expired" | "invalid_argument")
                    {
                        h.raw("<p class=\"more\">This next-page link no longer works: such links expire with the index state they were made for, and work only for the person they were made for. <a")
                            .attr("href", &p.first_page().url())
                            .raw(">Start again from the first page</a>.</p>");
                    }
                }
                None => {
                    h.raw(crate::web::view::INTERNAL);
                }
            }
            call_block(&mut h, p);
            status
        }
        Outcome::Ok(v) => match serde_json::from_value::<Envelope<NavOut>>(v.clone()) {
            Ok(e) if crate::web::view::history_free(&e) => {
                switches(&mut h, p);
                body(&mut h, p, &e);
                200
            }
            _ => {
                h.raw("<section class=\"error\" role=\"alert\"><h2>Internal error</h2><p class=\"meta\">error code <code>internal</code></p><p>The response could not be shown.</p></section>");
                call_block(&mut h, p);
                500
            }
        },
    };
    html::close(&mut h);
    (status, h.finish())
}

/// `GET /symbol`.
pub(crate) async fn symbol_page(State(st): State<Arc<UiState>>, req: Request) -> Response {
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
    let p = SymbolParams::from_pairs(&pairs);
    if !st.core.toolset().has_nav() {
        let (status, body) = render(&p, Outcome::Off, &st.assets, who);
        return timed(page(status, body), t0, Duration::ZERO);
    }
    let Ask::Call(tool, args) = ask(&p) else {
        let (status, body) = render(&p, Outcome::Asked, &st.assets, who);
        return timed(page(status, body), t0, Duration::ZERO);
    };
    let (r, spent) = run_timed(&st, s.principal.clone(), move |call| call(tool, &args)).await;
    let r = r.and_then(|x| x);
    let (status, body) = match &r {
        Ok(o) => render(&p, Outcome::Ok(o), &st.assets, who),
        Err(e) => render(
            &p,
            Outcome::Err(status_of(e.code), &e.to_json()),
            &st.assets,
            who,
        ),
    };
    timed(page(status, body), t0, spent)
}
