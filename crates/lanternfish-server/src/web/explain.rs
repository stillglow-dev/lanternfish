//! Query help (design `web-ui.md` §17.4): `/explain` with exactly
//! `/search`'s parameters.
//!
//! - **The same call, explained.** The page refuses a bad `ctx` first, as
//!   `/search` does, then calls `explain_query` with exactly
//!   [`search_args`]: the JSON `/search` sends for the same URL. An empty
//!   `q` calls nothing.
//! - The answer is shown in words: how the query was read, its content
//!   terms, the refs it will search, the work estimate when the server
//!   reports one, the honesty panel and the syntax summary.
//! - **Two gaps closed here** (§17.1): the scope list stops at 200 names
//!   while the answer stays complete, so the page says "the first 200 of
//!   N"; and on an alt backend the index facts are absent, so the page says
//!   "not reported by this server" and never names the engine.
//! - A scope name links to its directory view only when it splits one way
//!   (§17.4 R3): it holds `@refs/` exactly once.
//! - **Order** (ranking design §8.5): an "Order" fact from `results.rank`
//!   ("ranked (strict profile, weights r2)" or "canonical"), and under a
//!   ranked order a "Weights" fact with the score bound and the whole
//!   table. An answer with `rank` on `repo_counts` is refused as
//!   unreadable ([`rank_fits_mode`]), as is one without `results.rank`
//!   for an explicit `order=rank` outside `repo_counts`
//!   ([`rank_fits_request`]) and an envelope with `rank`, `before` or
//!   `cursor` ([`envelope_fits_explain`]). The page's own form carries
//!   `order`.

use std::sync::Arc;
use std::time::{Duration, Instant};

use axum::extract::{Request, State};
use axum::response::Response;

use crate::http::ToolCaller;
use crate::web::browse::human_size;
use crate::web::file::Fail;
use crate::web::html::{self, AssetPaths, Html, Section};
use crate::web::search::{SYNTAX, ctx_error, refs_rewrite, search_args, sent_query, try_link};
use crate::web::session::mask;
use crate::web::url::{SearchParams, TreeParams, decode_query};
use crate::web::view::{
    Envelope, ExplainOut, ExplainRankV, INTERNAL, OrderV, ToolErr, WeightsV, error_block,
    honesty_panel,
};
use crate::web::{UiState, page, require_session, run_timed, timed};

/// Everything a query help page shows: `None` without a call, else the
/// `explain_query` answer or its error (the page's own `ctx` refusal
/// included).
#[derive(Debug, Clone)]
pub struct ExplainView {
    /// The answer.
    pub page: Option<Result<Envelope<ExplainOut>, Fail>>,
}

/// Build a query help page (pure apart from `call`).
pub fn build(call: &mut ToolCaller<'_>, p: &SearchParams) -> ExplainView {
    if let Some(e) = ctx_error(p) {
        return ExplainView {
            page: Some(Err(Fail::of(&e))),
        };
    }
    let Some(a) = search_args(p) else {
        return ExplainView { page: None };
    };
    let r = call("explain_query", &a)
        .map_err(|e| Fail::of(&e))
        .and_then(|v| crate::web::view::plain::<ExplainOut>(v).map_err(|_| Fail::internal()))
        .and_then(|e| {
            // Fail closed: more names than refs is an answer the page
            // cannot state honestly.
            if (e.results.scope.refs.len() as u64) <= e.results.scope.ref_count {
                Ok(e)
            } else {
                Err(Fail::internal())
            }
        })
        .and_then(|e| {
            // `results.rank` only where an order exists: `repo_counts` has
            // none, and its page shows no Order fact. A mismatch is a
            // server bug, refused as an unreadable answer; the operator
            // log names no query, repository or row.
            if rank_fits_mode(&e.results) {
                Ok(e)
            } else {
                eprintln!(
                    "web /explain: explain_query answer refused: rank present on repo_counts"
                );
                Err(Fail::internal())
            }
        })
        .and_then(|e| {
            // Fields the page does not read (`view::REFUSED`): the
            // envelope's `rank`, `before` and `cursor`, which
            // `explain_query` never sends; and its `order` is canonical.
            if envelope_fits_explain(&e) {
                Ok(e)
            } else {
                eprintln!(
                    "web /explain: explain_query answer refused: envelope order, rank, before or \
                     cursor"
                );
                Err(Fail::internal())
            }
        })
        .and_then(|e| {
            // An explicit `order=rank` outside `repo_counts` is answered
            // with `results.rank` or refused by the tool; an answer without
            // it would make the page say "canonical" for a ranked request.
            if rank_fits_request(p, &e.results) {
                Ok(e)
            } else {
                eprintln!("web /explain: explain_query answer refused: order=rank asked, no rank");
                Err(Fail::internal())
            }
        });
    ExplainView { page: Some(r) }
}

/// The envelope of an `explain_query` answer is canonical and carries no
/// `rank`, `before` or `cursor` (`meta.rs` `Envelope::of`; explain runs no
/// search and has no pages). The page does not read those three, so one
/// present fails it closed (`view::REFUSED`); nor does it show the
/// envelope's `order` (`view::NOT_SHOWN`), so any value but `canonical`
/// fails it closed too.
pub fn envelope_fits_explain(e: &Envelope<ExplainOut>) -> bool {
    e.order == OrderV::Canonical && e.rank.is_none() && e.before.is_none() && e.cursor.is_none()
}

/// A request with `order=rank` gets `results.rank` unless the mode is
/// `repo_counts` (`search_code::effective_order`: ranked or refused, never
/// canonical, on every arm, with ranking off and on an alt backend alike).
pub fn rank_fits_request(p: &SearchParams, x: &ExplainOut) -> bool {
    p.order.as_deref() != Some("rank") || x.rank.is_some() || x.mode == "repo_counts"
}

/// `explain_query`'s `rank` is present only when the mode is not
/// `repo_counts` (rank-ui design). The search page's `order` and
/// `rank` tie does not apply here: this envelope is always canonical.
pub fn rank_fits_mode(x: &ExplainOut) -> bool {
    x.rank.is_none() || x.mode != "repo_counts"
}

/// A scope name split into `(repo, ref)` when it holds `@refs/` exactly
/// once; any other name cannot be split with certainty (§17.4 R3).
pub fn split_scope_name(name: &str) -> Option<(&str, &str)> {
    if name.matches("@refs/").count() != 1 {
        return None;
    }
    let i = name.find("@refs/")?;
    Some((&name[..i], &name[i + 1..]))
}

fn mode_words(mode: &str) -> &'static str {
    match mode {
        "matches" => "matching lines",
        "files" => "files",
        "repo_counts" => "counts per repository and ref",
        _ => "a mode this page does not know",
    }
}

fn fact(h: &mut Html, term: &'static str) {
    h.raw("<dt>").raw(term).raw("</dt><dd>");
}

/// The "Weights" fact under the Order fact (rank-ui design): the
/// score bound and every constant of the weight table, one compact line.
/// The destructuring names every field with no `..`, so a field added to
/// [`WeightsV`] fails to compile until it is shown here.
fn weights_fact(h: &mut Html, r: &ExplainRankV) {
    let WeightsV {
        version,
        w_intr,
        w_bm25,
        w_word,
        w_case,
        w_def,
        w_file,
        w_path,
        w_src,
        w_test,
        w_docs,
        w_defref,
        w_depth,
        w_rec,
        k1,
        b,
        avgdl,
        dl_cap,
        depth_cap,
        span_lines,
        long_line,
        marker_window,
        w_dup,
        open_corpus,
    } = &r.weights;
    fact(h, "Weights");
    h.raw("table ").text(version).raw(" · d_max ").num(r.d_max);
    for (name, v) in [
        ("w_intr", w_intr),
        ("w_bm25", w_bm25),
        ("w_word", w_word),
        ("w_case", w_case),
        ("w_def", w_def),
        ("w_file", w_file),
        ("w_path", w_path),
        ("w_src", w_src),
        ("w_test", w_test),
        ("w_docs", w_docs),
        ("w_defref", w_defref),
        ("w_depth", w_depth),
        ("w_rec", w_rec),
        ("w_dup", w_dup),
        ("k1", k1),
        ("b", b),
        ("avgdl", avgdl),
        ("dl_cap", dl_cap),
        ("depth_cap", depth_cap),
        ("span_lines", span_lines),
        ("long_line", long_line),
        ("marker_window", marker_window),
    ] {
        h.raw(" · ").raw(name).raw(" ").num(*v);
        // The table's mean length orders strict only: under open, BM25
        // reads the index's own (rank-ui review).
        if name == "avgdl" && *open_corpus {
            h.raw(" (strict; open uses the corpus's own)");
        }
    }
    h.raw(" · open_corpus ")
        .raw(if *open_corpus { "yes" } else { "no" })
        .raw("</dd>");
}

fn body(h: &mut Html, p: &SearchParams, e: &Envelope<ExplainOut>) {
    let x = &e.results;
    // 2. How it was read.
    h.raw("<section class=\"explain-read\"><h2>How it was read</h2><dl class=\"facts\">");
    fact(h, "Syntax");
    h.text(&x.syntax).raw("</dd>");
    fact(h, "Shows");
    h.raw(mode_words(&x.mode))
        .raw(" (")
        .text(&x.mode)
        .raw(")</dd>");
    fact(h, "How many");
    match x.k {
        Some(k) => {
            h.raw("the first ").num(k).raw(" files");
        }
        None => {
            h.raw("every match (batch)");
        }
    }
    h.raw("</dd>");
    fact(h, "Class");
    h.text(&x.class).raw("</dd>");
    // The order the search would use (ranking design §8.5): ranked names
    // its profile and weight version; no score exists to show.
    // `repo_counts` has no order.
    if x.mode != "repo_counts" {
        fact(h, "Order");
        match &x.rank {
            Some(r) => {
                h.raw("ranked (")
                    .raw(r.profile.as_str())
                    .raw(" profile, weights ")
                    .text(&r.version)
                    .raw(")");
            }
            None => {
                h.raw("canonical");
            }
        }
        h.raw("</dd>");
        if let Some(r) = &x.rank {
            weights_fact(h, r);
        }
    }
    h.raw("</dl>");
    if p.repo.is_some()
        && let Some(sent) = sent_query(p)
    {
        h.raw("<p class=\"meta sent\">Query sent: <code>")
            .text(&sent)
            .raw("</code></p>");
    }
    h.raw("</section>");
    // 3. Content terms.
    h.raw("<section class=\"explain-terms\"><h2>Content terms</h2>");
    if x.atoms.is_empty() {
        h.raw(
            "<p class=\"empty\">No content terms: the query matches on names and filters only.</p>",
        );
    } else {
        let index = x.atoms.iter().any(|a| a.full_scan.is_some());
        // In a narrow window the table scrolls sideways in its own box
        // (`.tscroll`) rather than break a word inside a cell.
        h.raw("<div class=\"tscroll\" role=\"region\" aria-label=\"Content terms\" tabindex=\"0\"><table class=\"list terms\"><thead><tr><th scope=\"col\">term</th><th scope=\"col\">kind</th><th scope=\"col\">case</th><th scope=\"col\">role</th><th scope=\"col\">regex run</th>");
        if index {
            h.raw("<th scope=\"col\">index</th>");
        }
        // Gram leaves, from the index backend only (rank-ui design).
        let grams = x.atoms.iter().any(|a| a.grams.is_some());
        if grams {
            h.raw("<th scope=\"col\">grams</th>");
        }
        h.raw("</tr></thead><tbody>");
        for a in &x.atoms {
            h.raw("<tr><td><code>")
                .text(&a.pattern)
                .raw("</code></td><td>")
                .raw(if a.regex { "regex" } else { "literal" })
                .raw("</td><td>")
                .raw(if a.case_sensitive {
                    "case-sensitive"
                } else {
                    "case-insensitive"
                })
                .raw("</td><td>")
                .raw(if a.positive { "included" } else { "excluded" })
                .raw("</td><td><code>")
                .text(&a.effective_regex)
                .raw("</code></td>");
            if index {
                h.raw("<td>");
                match a.full_scan {
                    Some(true) => {
                        h.raw("reads every file in scope");
                    }
                    Some(false) => {
                        h.raw("uses the index");
                    }
                    None => {
                        h.raw("not reported by this server");
                    }
                }
                h.raw("</td>");
            }
            if grams {
                h.raw("<td>");
                match a.grams {
                    Some(n) => {
                        h.num(n);
                    }
                    None => {
                        h.raw("not reported by this server");
                    }
                }
                h.raw("</td>");
            }
            h.raw("</tr>");
        }
        h.raw("</tbody></table></div>");
    }
    h.raw("</section>");
    // 4. What it will search.
    let listed = x.scope.refs.len() as u64;
    h.raw("<section class=\"explain-scope\"><h2>What it will search</h2><p>")
        .num(x.scope.ref_count)
        .raw(if x.scope.ref_count == 1 {
            " ref"
        } else {
            " refs"
        });
    if listed < x.scope.ref_count {
        h.raw(" · the first ")
            .num(listed)
            .raw(" of ")
            .num(x.scope.ref_count)
            .raw(", in name order, are listed");
    }
    h.raw("</p>");
    if !x.scope.refs.is_empty() {
        h.raw("<ul class=\"scope-refs\">");
        for name in &x.scope.refs {
            h.raw("<li>");
            match split_scope_name(name) {
                Some((repo, rf)) => {
                    h.raw("<a")
                        .attr("href", &TreeParams::of(repo, Some(rf), "").url())
                        .raw(">")
                        .text(name)
                        .raw("</a>");
                }
                None => {
                    h.text(name);
                }
            }
            h.raw("</li>");
        }
        h.raw("</ul>");
    }
    h.raw("</section>");
    // 5. Work estimate.
    h.raw("<section class=\"explain-work\"><h2>Work estimate</h2>");
    match &x.candidates {
        Some(c) => {
            h.raw("<p>Candidate files: ")
                .num(c.docs)
                .raw(" (")
                .text(&human_size(c.bytes))
                .raw("), counted over what you can read.</p>");
        }
        None => {
            h.raw("<p>Candidate files: not reported by this server.</p>");
        }
    }
    match &x.budgets {
        Some(b) => {
            h.raw("<p>Budgets: ")
                .text(&human_size(b.verify_bytes))
                .raw(" verified for this class; ")
                .text(&human_size(b.candidate_bytes))
                .raw(" of candidates for an exhaustive interactive search; ")
                .text(&human_size(b.response_bytes))
                .raw(" of response.</p>");
        }
        None => {
            h.raw("<p>Budgets: not reported by this server.</p>");
        }
    }
    if !x.warnings.is_empty() {
        h.raw("<ul class=\"warnings\">");
        for w in &x.warnings {
            h.raw("<li class=\"warn\">").text(w).raw("</li>");
        }
        h.raw("</ul>");
    }
    h.raw("</section>");
    // 6. The honesty panel.
    let shown = format!(
        "{} {} in scope",
        x.scope.ref_count,
        if x.scope.ref_count == 1 {
            "ref"
        } else {
            "refs"
        }
    );
    honesty_panel(h, e, &shown, false);
}

/// The copy block of the `explain_query` call (§17.5): `search_args(p)`,
/// exactly what [`build`] sends; none when the page refused its own `ctx`
/// and made no call (R16).
fn call_block(h: &mut Html, p: &SearchParams) {
    if crate::web::search::made_call(p)
        && let Some(a) = search_args(p)
    {
        crate::web::copy::block(h, "explain_query", &a, None);
    }
}

/// Render a query help page (pure). Returns the status and the HTML.
pub fn render(
    p: &SearchParams,
    v: &ExplainView,
    assets: &AssetPaths,
    signed_in: Option<(&str, &str)>,
) -> (u16, String) {
    let mut h = Html::new();
    let title = match &p.q {
        Some(q) => format!("How {q} is read"),
        None => "Query help".to_string(),
    };
    let unscoped = SearchParams {
        repo: None,
        dir: None,
        ..p.clone()
    }
    .explain_url();
    let scope = p.repo.as_deref().map(|repo| html::Scope {
        repo,
        dir: p.dir.as_deref().unwrap_or(""),
        drop_url: &unscoped,
    });
    html::open(
        &mut h,
        &html::Frame {
            title: &title,
            signed_in,
            query: Some(p.q.as_deref().unwrap_or("")),
            refs: &p.refs,
            section: Section::Search,
            scope,
        },
        assets,
    );
    h.raw("<h1>How this query is read</h1>");
    form(&mut h, p);
    // 1. Run this search.
    if p.q.is_some() {
        h.raw("<p class=\"run\"><a")
            .attr("href", &p.url())
            .raw(">Run this search</a></p>");
    }
    let status = match &v.page {
        None => {
            h.raw("<p>Type a query in the box under the heading and press Explain to see how it is read. The box at the top of the page runs a search.</p>");
            200
        }
        Some(Err(f)) => {
            match ToolErr::of(&f.error) {
                Some(e) => {
                    error_block(&mut h, &e);
                    if let Some(x) = refs_rewrite(p, &e.code) {
                        try_link(&mut h, &x.explain_url(), &x.refs[0]);
                    }
                }
                None => {
                    h.raw(INTERNAL);
                }
            }
            call_block(&mut h, p);
            f.status
        }
        Some(Ok(e)) => {
            body(&mut h, p, e);
            call_block(&mut h, p);
            200
        }
    };
    // 7. The syntax summary: always, and above all under a refusal.
    h.raw(SYNTAX);
    html::close(&mut h);
    (status, h.finish())
}

/// The page's own form (the header's box runs a search): a GET to
/// `/explain` with its own box id (`eq`; the header's is `q`), then the
/// request's other search parameters as hidden inputs in `url.rs` order,
/// written with [`Html::value`] so a submission sends the exact values.
fn form(h: &mut Html, p: &SearchParams) {
    h.raw("<form class=\"findform explainform\" method=\"get\" action=\"/explain\" role=\"search\" aria-label=\"Explain a query\"><label for=\"eq\">Query to explain</label>")
        .raw("<input id=\"eq\" name=\"q\" type=\"search\" autocomplete=\"off\" spellcheck=\"false\"")
        .value("value", p.q.as_deref().unwrap_or(""))
        .raw(">");
    let mut hidden = |name: &'static str, v: &str| {
        h.raw("<input type=\"hidden\"")
            .attr("name", name)
            .value("value", v)
            .raw(">");
    };
    for (name, v) in [("repo", &p.repo), ("dir", &p.dir), ("k", &p.k)] {
        if let Some(v) = v {
            hidden(name, v);
        }
    }
    for r in &p.refs {
        hidden("refs", r);
    }
    for (name, v) in [("lpf", &p.lpf), ("ctx", &p.ctx), ("order", &p.order)] {
        if let Some(v) = v {
            hidden(name, v);
        }
    }
    h.raw("<button type=\"submit\">Explain</button></form>");
}

/// `GET /explain`.
pub(crate) async fn explain_page(State(st): State<Arc<UiState>>, req: Request) -> Response {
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
                section: Section::Search,
                scope: None,
            },
            &st.assets,
        );
        h.raw("<h1>Bad request</h1><p>The address is not a valid query string.</p>");
        html::close(&mut h);
        return timed(page(400, h.finish()), t0, Duration::ZERO);
    };
    let p = SearchParams::from_pairs(&pairs);
    // No call without a `q` or with a bad `ctx` (both pure).
    let (v, spent) = match (ctx_error(&p), search_args(&p)) {
        (Some(e), _) => (
            ExplainView {
                page: Some(Err(Fail::of(&e))),
            },
            Duration::ZERO,
        ),
        (None, None) => (ExplainView { page: None }, Duration::ZERO),
        (None, Some(_)) => {
            let q = p.clone();
            let (v, d) = run_timed(&st, s.principal.clone(), move |call| build(call, &q)).await;
            (
                v.unwrap_or_else(|_| ExplainView {
                    page: Some(Err(Fail::internal())),
                }),
                d,
            )
        }
    };
    let (status, body) = render(&p, &v, &st.assets, who);
    timed(page(status, body), t0, spent)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scope_names_split_only_one_way() {
        assert_eq!(
            split_scope_name("h/a@refs/heads/main"),
            Some(("h/a", "refs/heads/main"))
        );
        assert_eq!(
            split_scope_name("h/a@b@refs/heads/x@y"),
            Some(("h/a@b", "refs/heads/x@y"))
        );
        assert_eq!(split_scope_name("h/x@refs/y@refs/heads/main"), None);
        assert_eq!(split_scope_name("h/a@HEAD"), None);
    }
}
