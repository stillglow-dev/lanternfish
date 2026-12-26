//! The file finder (design `web-ui.md` §17.3): `/find?q=…&repo=…&ref=…&k=…`.
//!
//! - **One box, two forms**, decided from `q` alone. Text holding any of
//!   `* ? [ ] { }` is a path glob, sent verbatim (the glob form). Any other
//!   text is wrapped as `**/*<q>*` (the name form): it finds files whose
//!   *name* (last segment) contains the text. The page always shows the
//!   pattern it sent. Matching is case-sensitive, as the tool's is.
//! - **One `glob` call** with `pattern`, plus `scope.repos` for `repo`,
//!   `refs` for `ref` and `k` when given; nothing else and no default `k`.
//!   An empty `q` calls nothing.
//! - Rows are the tool's, in its order, under one heading per repo and
//!   ref. Files link to the file view pinned at the row's commit; symlinks,
//!   submodules and other kinds are shown, never linked. The honesty panel
//!   names every cut: `k_limit` gets a "more" link that doubles `k`, `cap`
//!   a notice without one (doubling `k` cannot pass it).
//! - A refusal is the person-facing error block. A rewrite link appears
//!   only where `canon`, run on the one value the page sent, suggests a
//!   spelling (§17.4); the hint text is never parsed.

use std::sync::Arc;
use std::time::{Duration, Instant};

use axum::extract::{Request, State};
use axum::response::Response;
use serde_json::{Value, json};

use crate::canon;
use crate::error::ErrorCode;
use crate::file_tools::GLOB_DEFAULT_K;
use crate::http::ToolCaller;
use crate::web::file::Fail;
use crate::web::html::{self, AssetPaths, Html, Section};
use crate::web::search::{canon_suggestion, try_link, typed_number};
use crate::web::session::mask;
use crate::web::url::{FileParams, FindParams, TreeParams, decode_query};
use crate::web::view::{
    Envelope, GlobRowV, INTERNAL, ToolErr, browse_panel, path_cut_note, person_error, short_ref,
};
use crate::web::{UiState, page, require_session, run_timed, timed};

/// The characters that make `q` a glob (§17.3).
pub const GLOB_META: [char; 6] = ['*', '?', '[', ']', '{', '}'];

/// Is `q` in the glob form (it holds a glob metacharacter)?
pub fn is_glob_form(q: &str) -> bool {
    q.contains(GLOB_META)
}

/// The pattern sent for `q`: `q` itself in the glob form, `**/*q*` in the
/// name form. The name form wraps only text without metacharacters, so
/// nothing ever needs escaping.
pub fn pattern_of(q: &str) -> String {
    if is_glob_form(q) {
        q.to_string()
    } else {
        format!("**/*{q}*")
    }
}

/// What the pattern sent for `q` matches, in words (§17.3). A name-form
/// text holding `/` spans a directory boundary: `**/*cmd/ma*` is a
/// directory ending in `cmd` holding a file whose name starts with `ma`,
/// never a file name containing `cmd/ma`.
pub fn form_label(q: &str) -> &'static str {
    if is_glob_form(q) {
        "a glob over the whole path"
    } else if q.contains('/') {
        "paths, not file names: the text before the first / ends a directory name, the text after the last / starts the file name"
    } else {
        "files whose name contains the text"
    }
}

/// The `glob` arguments of a finder page; `None` without a `q` (no call).
pub fn find_args(p: &FindParams) -> Option<Value> {
    let q = p.q.as_deref()?;
    let mut a = json!({ "pattern": pattern_of(q) });
    if let Some(r) = &p.repo {
        a["scope"] = json!({ "repos": [r] });
    }
    if let Some(r) = &p.ref_name {
        a["refs"] = json!([r]);
    }
    if let Some(k) = &p.k {
        a["k"] = typed_number(k);
    }
    Some(a)
}

/// Is a `refs` value one the tools read as a ref glob (`*`, or a leading
/// `!`)? `ref_glob` never suggests a spelling.
pub fn is_ref_glob(r: &str) -> bool {
    r.starts_with('!') || r.contains('*')
}

/// The finder with one sent value replaced by `canon`'s suggestion, after
/// a refusal with `code` (§17.4): `invalid_glob` in the glob form only
/// (in the name form the pattern is not the person's text), and
/// `invalid_ref` for a ref that is not a glob. A function of the request
/// alone.
pub fn rewrite(p: &FindParams, code: &str) -> Option<FindParams> {
    match code {
        "invalid_glob" => {
            let q = p.q.as_deref().filter(|q| is_glob_form(q))?;
            let s = canon_suggestion(canon::path_glob(q).err()?, ErrorCode::InvalidGlob, q)?;
            Some(FindParams {
                q: Some(s),
                ..p.clone()
            })
        }
        "invalid_ref" => {
            let r = p.ref_name.as_deref().filter(|r| !is_ref_glob(r))?;
            let s = canon_suggestion(canon::ref_arg(r).err()?, ErrorCode::InvalidRef, r)?;
            Some(FindParams {
                ref_name: Some(s),
                ..p.clone()
            })
        }
        _ => None,
    }
}

/// Everything a finder page shows: `None` without a call, else the
/// `glob` answer or its error.
#[derive(Debug, Clone)]
pub struct FindView {
    /// The answer.
    pub page: Option<Result<Envelope<Vec<GlobRowV>>, Fail>>,
}

/// Build a finder page (pure apart from `call`, which makes the tool call
/// as the session's principal).
pub fn build(call: &mut ToolCaller<'_>, p: &FindParams) -> FindView {
    let Some(a) = find_args(p) else {
        return FindView { page: None };
    };
    let r = call("glob", &a)
        .map_err(|e| Fail::of(&e))
        .and_then(|v| crate::web::view::plain::<Vec<GlobRowV>>(v).map_err(|_| Fail::internal()));
    FindView { page: Some(r) }
}

/// The glob summary shown with an empty box and under a refusal (static).
const GLOB_HELP: &str = "<section class=\"syntax\"><h2>Finding files</h2><ul>\
<li><code>http_client</code>: files whose name contains the text (the pattern sent is <code>**/*http_client*</code>)</li>\
<li><code>*</code> and <code>?</code> match within one path segment; <code>**</code> crosses segments</li>\
<li><code>[abc]</code> is a character class; <code>{a,b}</code> matches either alternative</li>\
<li>A glob matches the whole path from the repository root: <code>src/**/*.go</code>, <code>**/components/**</code></li>\
<li>Matching is case-sensitive. There is no escape character: write a literal <code>*</code>, <code>?</code> or <code>[</code> as a class, such as <code>[*]</code></li>\
</ul></section>";

/// The finder form (§17.3 R8): its own box id (`fq`; the header's box is
/// `q`), then hidden `repo` and `ref` in that order, written with
/// [`Html::value`] so a submission sends the exact names.
fn form(h: &mut Html, p: &FindParams) {
    h.raw("<form class=\"findform\" method=\"get\" action=\"/find\" role=\"search\" aria-label=\"Find a file\"><label for=\"fq\">File name or path glob</label>")
        .raw("<input id=\"fq\" name=\"q\" type=\"search\" autocomplete=\"off\" spellcheck=\"false\" placeholder=\"a file name, or a glob such as src/**/*.go (case-sensitive)\"")
        .value("value", p.q.as_deref().unwrap_or(""))
        .raw(">");
    if let Some(r) = &p.repo {
        h.raw("<input type=\"hidden\" name=\"repo\"")
            .value("value", r)
            .raw(">");
    }
    if let Some(r) = &p.ref_name {
        h.raw("<input type=\"hidden\" name=\"ref\"")
            .value("value", r)
            .raw(">");
    }
    if p.repo.is_some() || p.ref_name.is_some() {
        // The scope as a label, with a link that drops it (R13: a ref
        // without a repository searches every repository that has it).
        let label = match (&p.repo, &p.ref_name) {
            (Some(r), Some(f)) => format!("{r} @ {f}"),
            (Some(r), None) => r.clone(),
            (None, Some(f)) => format!("ref {f}, in every repository that has it"),
            (None, None) => String::new(),
        };
        let drop = FindParams {
            q: p.q.clone(),
            ..Default::default()
        };
        h.raw("<span class=\"chip\">in <span class=\"chip-name\"")
            .attr("title", &label)
            .raw(">")
            .text(&label)
            .raw("</span><a class=\"chip-x\"")
            .attr("href", &drop.url())
            .raw(" title=\"find everywhere\" aria-label=\"find everywhere\">×</a></span>");
    }
    h.raw("<button type=\"submit\">Find</button></form>")
        .raw("<p class=\"meta help\">Plain text finds files whose name contains it; with a <code>/</code> it matches paths instead: the text before the first <code>/</code> ends a directory name and the text after the last <code>/</code> starts the file name. Text with <code>*</code> <code>?</code> <code>[</code> <code>]</code> <code>{</code> <code>}</code> is a glob over the whole path. Matching is case-sensitive. To list files under a directory, use <code>**/components/**</code>.</p>");
}

/// The file view pinned at a row's commit (§17.3, as search results link).
fn pinned(r: &GlobRowV) -> String {
    FileParams {
        repo: Some(r.repo.clone()),
        ref_name: Some(r.ref_name.clone()),
        path: Some(r.path.clone()),
        at: Some(r.indexed_commit.clone()),
        lines: None,
        from: None,
    }
    .url()
}

fn group_head(h: &mut Html, repo: &str, rf: &str) {
    let (short, kind) = short_ref(rf);
    h.raw("<h2 class=\"gh\"><a class=\"repo\"")
        .attr("href", &TreeParams::of(repo, Some(rf), "").url())
        .raw(">")
        .text(repo)
        .raw("</a> · <span class=\"ref\"")
        .attr("title", rf)
        .raw(">")
        .text(short)
        .raw("</span> <span class=\"kind\">")
        .raw(kind)
        .raw("</span></h2>");
}

fn results(h: &mut Html, p: &FindParams, e: &Envelope<Vec<GlobRowV>>) {
    let rows = &e.results;
    let n = rows.len() as u64;
    let shown = format!("{n} {} shown", if n == 1 { "path" } else { "paths" });
    // Not `paged_part`: the finder has no paging, so a `cap` cut stays
    // an incomplete answer.
    browse_panel(h, e, &shown, &[]);
    call_block(h, p);
    let kind = e.truncation_reason.as_ref().map(|t| t.kind.as_str());
    if kind == Some("cap") {
        h.raw("<p class=\"warn\" role=\"status\">The list stopped at the response size limit; narrow the pattern or scope.</p>");
    }
    if rows.is_empty() {
        // Zero rows say "no match" only for a complete answer; a path
        // that matched but could not be listed (skipped, or a cap cut)
        // must not read as a false negative.
        h.raw(if e.complete {
            "<p class=\"empty\">No paths match.</p>"
        } else {
            "<p class=\"empty\">No paths listed. This answer is incomplete, so paths may match that are not shown; see the panel above.</p>"
        });
    }
    let mut open: Option<(&str, &str)> = None;
    for (i, r) in rows.iter().enumerate() {
        let key = (r.repo.as_str(), r.ref_name.as_str());
        if open != Some(key) {
            if open.is_some() {
                h.raw("</tbody></table></section>");
            }
            h.raw("<section class=\"fgroup\">");
            group_head(h, &r.repo, &r.ref_name);
            // Column headers (WCAG 1.3.1, design §18).
            h.raw("<table class=\"list find\"><thead><tr><th scope=\"col\">path</th><th scope=\"col\">directory</th><th scope=\"col\">kind</th><th scope=\"col\">notes</th></tr></thead><tbody>");
            open = Some(key);
        }
        // The path cell comes first: `o` opens a row's first link (R11).
        h.raw("<tr class=\"r\" tabindex=\"-1\"")
            .attr("id", &format!("r{i}"))
            .raw("><td>");
        if r.kind == "file" && !r.path_cut {
            h.raw("<a")
                .attr("href", &pinned(r))
                .raw("><span class=\"path\">")
                .text(&r.path)
                .raw("</span></a>");
        } else {
            h.raw("<span class=\"nolink path\">")
                .text(&r.path)
                .raw("</span>");
            path_cut_note(h, r.path_cut);
        }
        let dir = r.path.rsplit_once('/').map_or("", |(d, _)| d);
        h.raw("</td><td><a class=\"dirlink\"")
            .attr(
                "href",
                &TreeParams::of(&r.repo, Some(&r.ref_name), dir).url(),
            )
            .raw(">directory</a></td><td class=\"kind\">");
        if r.kind != "file" {
            h.text(&r.kind);
        }
        h.raw("</td><td class=\"meta\">");
        if !r.searchable
            && let Some(why) = r.reason.as_deref().filter(|w| *w != r.kind)
        {
            h.raw("not searchable: ").text(why);
        }
        h.raw("</td></tr>");
    }
    if open.is_some() {
        h.raw("</tbody></table></section>");
    }
    if kind == Some("k_limit") {
        let k_now =
            p.k.as_deref()
                .and_then(|k| k.parse::<usize>().ok())
                .unwrap_or(GLOB_DEFAULT_K);
        if let Some(m) = p.more(k_now) {
            let href = format!("{}#r{k_now}", m.url());
            h.raw("<p class=\"more\"><a")
                .attr("href", &href)
                .raw(">More files (k = ")
                .text(m.k.as_deref().unwrap_or(""))
                .raw(")</a></p>");
        }
    }
}

/// The copy block of the `glob` call (§17.5): [`find_args`], exactly what
/// [`build`] sends. Rendered only on a page with an answer or a refusal.
fn call_block(h: &mut Html, p: &FindParams) {
    if let Some(a) = find_args(p) {
        crate::web::copy::block(h, "glob", &a, None);
    }
}

/// Render a finder page (pure). Returns the status and the HTML.
pub fn render(
    p: &FindParams,
    v: &FindView,
    assets: &AssetPaths,
    signed_in: Option<(&str, &str)>,
) -> (u16, String) {
    let mut h = Html::new();
    let title = match &p.q {
        Some(q) => format!("Find {q}"),
        None => "Find a file".to_string(),
    };
    html::open(
        &mut h,
        &html::Frame {
            title: &title,
            signed_in,
            query: Some(""),
            refs: &[],
            section: Section::Find,
            scope: None,
        },
        assets,
    );
    h.raw("<h1>Find a file</h1>");
    form(&mut h, p);
    let status = match &v.page {
        None => {
            h.raw(GLOB_HELP);
            200
        }
        Some(r) => {
            if let Some(q) = &p.q {
                h.raw("<p class=\"meta sent\">Pattern sent: <code>")
                    .text(&pattern_of(q))
                    .raw("</code> · ")
                    .raw(form_label(q))
                    .raw("</p>");
            }
            match r {
                Err(f) => {
                    match ToolErr::of(&f.error) {
                        Some(e) => {
                            person_error(&mut h, &e);
                            if let Some(x) = rewrite(p, &e.code) {
                                let shown = match e.code.as_str() {
                                    "invalid_ref" => x.ref_name.clone(),
                                    _ => x.q.clone(),
                                };
                                try_link(&mut h, &x.url(), shown.as_deref().unwrap_or(""));
                            }
                        }
                        None => {
                            h.raw(INTERNAL);
                        }
                    }
                    call_block(&mut h, p);
                    h.raw(GLOB_HELP);
                    f.status
                }
                Ok(e) => {
                    results(&mut h, p, e);
                    200
                }
            }
        }
    };
    html::close(&mut h);
    (status, h.finish())
}

/// `GET /find`.
pub(crate) async fn find_page(State(st): State<Arc<UiState>>, req: Request) -> Response {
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
                section: Section::Find,
                scope: None,
            },
            &st.assets,
        );
        h.raw("<h1>Bad request</h1><p>The address is not a valid query string.</p>");
        html::close(&mut h);
        return timed(page(400, h.finish()), t0, Duration::ZERO);
    };
    let p = FindParams::from_pairs(&pairs);
    let (v, spent) = if find_args(&p).is_none() {
        (FindView { page: None }, Duration::ZERO)
    } else {
        let q = p.clone();
        let (v, d) = run_timed(&st, s.principal.clone(), move |call| build(call, &q)).await;
        (
            v.unwrap_or_else(|_| FindView {
                page: Some(Err(Fail::internal())),
            }),
            d,
        )
    };
    let (status, body) = render(&p, &v, &st.assets, who);
    timed(page(status, body), t0, spent)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fp(q: &str) -> FindParams {
        FindParams {
            q: Some(q.into()),
            ..Default::default()
        }
    }

    #[test]
    fn forms_and_arguments() {
        assert_eq!(pattern_of("http_client"), "**/*http_client*");
        assert_eq!(pattern_of("cmd/ma"), "**/*cmd/ma*");
        assert_eq!(pattern_of("src/*.go"), "src/*.go");
        for g in ["a*", "a?", "[ab]", "x]", "{a,b}", "}"] {
            assert!(is_glob_form(g), "{g}");
        }
        assert_eq!(find_args(&fp("x")).unwrap(), json!({"pattern": "**/*x*"}));
        let p = FindParams {
            q: Some("*.go".into()),
            repo: Some("r".into()),
            ref_name: Some("main".into()),
            k: Some("7".into()),
        };
        assert_eq!(
            find_args(&p).unwrap(),
            json!({"pattern": "*.go", "scope": {"repos": ["r"]}, "refs": ["main"], "k": 7})
        );
        let bad_k = FindParams {
            k: Some("x".into()),
            ..fp("a")
        };
        assert_eq!(find_args(&bad_k).unwrap()["k"], json!("x"));
        assert!(find_args(&FindParams::default()).is_none());
    }

    /// The rewrite links follow `canon`'s own suggestions (§17.4): a
    /// change in `canon` fails here instead of links silently vanishing.
    #[test]
    fn rewrites_follow_canon() {
        let q = |p: Option<FindParams>| p.and_then(|p| p.q);
        assert_eq!(
            q(rewrite(&fp("/src/*.go"), "invalid_glob")).as_deref(),
            Some("src/*.go")
        );
        assert_eq!(
            q(rewrite(&fp("src//x*"), "invalid_glob")).as_deref(),
            Some("src/x*")
        );
        assert_eq!(
            q(rewrite(&fp("./a*"), "invalid_glob")).as_deref(),
            Some("a*")
        );
        // The name form: the pattern is not the person's text.
        assert!(rewrite(&fp("a//b"), "invalid_glob").is_none());
        // `..` never gets a suggestion; nor a code the page does not map.
        assert!(rewrite(&fp("../a*"), "invalid_glob").is_none());
        assert!(rewrite(&fp("/src/*.go"), "invalid_ref").is_none());
        let at = FindParams {
            ref_name: Some("@".into()),
            ..fp("x")
        };
        assert_eq!(
            rewrite(&at, "invalid_ref").unwrap().ref_name.as_deref(),
            Some("HEAD")
        );
        let globbed = FindParams {
            ref_name: Some("!@".into()),
            ..fp("x")
        };
        assert!(rewrite(&globbed, "invalid_ref").is_none());
        // The rewrite keeps the other parameters.
        let full = FindParams {
            q: Some("/a*".into()),
            repo: Some("r".into()),
            ref_name: Some("main".into()),
            k: Some("3".into()),
        };
        assert_eq!(
            rewrite(&full, "invalid_glob").unwrap().url(),
            "/find?q=a%2A&repo=r&ref=main&k=3"
        );
    }
}
