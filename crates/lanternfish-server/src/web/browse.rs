//! Repository and directory browsing (design `web-ui.md` §15):
//! `/repos?q=…&host=…&after=…` and `/tree?repo=…&ref=…&path=…&at=…`.
//!
//! - **The repository list** is one `list_repos` call (§15.3): the rows,
//!   their states and notes, and the next page's cursor are the tool's.
//!   Rows are grouped by host under one heading each (a host's ids share a
//!   prefix, so they are contiguous in byte order).
//! - **The directory view** is `list_tree` (depth 1), then `list_refs` and
//!   at most one `read_file` (a README) under its snapshot token (§15.4).
//!   Directories first, then every other kind, each in the tool's byte
//!   order. Symlinks and submodules are shown, never followed. A capped
//!   listing says so; the tool has no offset, so there is no paging. The
//!   panel names each of the three answers that is incomplete.
//! - **Search in this directory** (§15.5) is a GET form with an empty
//!   query box and the scope as hidden `repo` and `dir` fields; the search
//!   page builds the exact `repo:` and `file:` filters ([`scope_prefix`]).
//! - Like every page, these render the tools' JSON only, through the
//!   session principal ([`crate::http::run_tools`], transport `ui`).

use std::sync::Arc;
use std::time::{Duration, Instant};

use axum::extract::{Request, State};
use axum::response::Response;
use serde_json::{Value, json};

use crate::error::ErrorCode;
use crate::http::ToolCaller;
use crate::web::file::{Fail, is_cap, ref_switcher};
use crate::web::html::{self, AssetPaths, Html, Section};
use crate::web::session::mask;
use crate::web::url::{FileParams, FindParams, ReposParams, TreeParams, decode_query};
use crate::web::view::{
    Envelope, FileWindow, RefsOut, RepoListRow, ReposOut, ToolErr, TreeListing, TreeRow,
    browse_panel, browse_panel_as, paged_part, part, path_cut_note, person_error, reason_label,
    short_ref,
};
use crate::web::{UiState, page, require_session, run_timed, see_other, timed};

/// README lines shown under a directory [T].
pub const README_LINES: u64 = 200;

/// Rows per repository list page (`list_repos`'s default).
pub const REPOS_PER_PAGE: u64 = 100;

/// The README names looked for, in order of preference (§15.4): exact
/// names, regular files directly in the shown directory only.
pub const README_NAMES: [&str; 8] = [
    "README.md",
    "README",
    "README.txt",
    "README.rst",
    "readme.md",
    "readme",
    "readme.txt",
    "Readme.md",
];

// ----------------------------------------------------------- query terms

/// `field:"<regex>"` in the query string's quoted form: inside quotes
/// `\x` means `x`, so every `\` is doubled and every `"` escaped. The
/// regex itself must already be escaped for its own syntax.
pub fn filter_term(field: &'static str, regex: &str) -> String {
    let mut s = String::with_capacity(regex.len() + field.len() + 4);
    s.push_str(field);
    s.push_str(":\"");
    for c in regex.chars() {
        if c == '\\' || c == '"' {
            s.push('\\');
        }
        s.push(c);
    }
    s.push('"');
    s
}

/// The query prefix of a scoped search (§15.5): exact `repo:` and (below
/// the root) `file:` filters, and a trailing space for the person's own
/// terms.
pub fn scope_prefix(repo: &str, dir: &str) -> String {
    // `@` goes in a character class: the query subset refuses a `repo:`
    // value of the shape `name@rev` (D63 item 4), and `regex::escape`
    // leaves `@` as it is.
    let repo_rx = regex::escape(repo).replace('@', "[@]");
    let mut s = filter_term("repo", &format!("(?-i)^{repo_rx}$"));
    if !dir.is_empty() {
        s.push(' ');
        s.push_str(&filter_term(
            "file",
            &format!("(?-i)^{}/", regex::escape(dir)),
        ));
    }
    s.push(' ');
    s
}

// ------------------------------------------------------------ breadcrumbs

/// Breadcrumbs (§15.2, §15.4): the repo (its root), then every directory
/// of `path` as a `/tree` link at `rf` (verbatim; `None`: the default
/// branch) and pinned at `at`. The last segment is plain: the file itself
/// when `leaf_file`, else the directory being shown. At the root the repo
/// is plain. `show_repo: false` leaves the repository out (the directory
/// view's heading is its root).
pub fn crumbs(
    h: &mut Html,
    repo: &str,
    rf: Option<&str>,
    at: Option<&str>,
    path: &str,
    leaf_file: bool,
    show_repo: bool,
) {
    h.raw("<span class=\"crumbs\">");
    if path.is_empty() {
        h.raw("<span class=\"repo\" aria-current=\"page\">")
            .text(repo)
            .raw("</span></span>");
        return;
    }
    // Under a repository heading (the directory view) the repository is
    // not repeated: the heading is the root.
    if show_repo {
        h.raw("<a class=\"repo\"")
            .attr("href", &TreeParams::of(repo, rf, "").pinned(at).url())
            .raw(">")
            .text(repo)
            .raw("</a>");
    }
    let segs: Vec<&str> = path.split('/').collect();
    for (i, seg) in segs.iter().enumerate() {
        if show_repo || i > 0 {
            h.raw("<span class=\"sep\">/</span>");
        }
        if i + 1 == segs.len() {
            h.raw(if leaf_file {
                "<span class=\"path\" aria-current=\"page\">"
            } else {
                "<span class=\"leaf\" aria-current=\"page\">"
            })
            .text(seg)
            .raw("</span>");
        } else {
            let dir = segs[..=i].join("/");
            h.raw("<a")
                .attr("href", &TreeParams::of(repo, rf, &dir).pinned(at).url())
                .raw(">")
                .text(seg)
                .raw("</a>");
        }
    }
    h.raw("</span>");
}

/// A tool error on a browse page (person-facing; §15.7), or the fixed
/// internal-error block.
fn fail_block(h: &mut Html, f: &Fail) {
    match ToolErr::of(&f.error) {
        Some(e) => person_error(h, &e),
        None => {
            h.raw(crate::web::view::INTERNAL);
        }
    }
}

// --------------------------------------------------------- repository list

/// A repository list page: the `list_repos` answer, or the error page.
#[derive(Debug, Clone)]
pub struct ReposView {
    /// The answer.
    pub page: Result<Envelope<ReposOut>, Fail>,
}

/// The `list_repos` arguments of a repository list page.
pub fn repos_args(p: &ReposParams) -> Value {
    let mut a = json!({"limit": REPOS_PER_PAGE});
    if let Some(q) = &p.q {
        a["match"] = json!(q);
    }
    if let Some(x) = &p.host {
        a["host"] = json!(x);
    }
    if let Some(x) = &p.after {
        a["after"] = json!(x);
    }
    a
}

/// Build a repository list page (pure apart from `call`).
pub fn build_repos(call: &mut ToolCaller<'_>, p: &ReposParams) -> ReposView {
    let page = call("list_repos", &repos_args(p))
        .map_err(|e| Fail::of(&e))
        .and_then(|v| crate::web::view::plain(v).map_err(|_| Fail::internal()));
    ReposView { page }
}

/// A state in words (§15.3), for the states no note names.
fn state_words(state: &str) -> Option<&'static str> {
    match state {
        "no_visible_default" => Some("default branch not readable"),
        "empty" => Some("no branches or tags on the code host"),
        _ => None,
    }
}

/// Render a repository list page (pure). Returns the status and the HTML.
pub fn render_repos(
    p: &ReposParams,
    v: &ReposView,
    assets: &AssetPaths,
    signed_in: Option<(&str, &str)>,
) -> (u16, String) {
    let mut h = Html::new();
    html::open(
        &mut h,
        &html::Frame {
            title: "Repositories",
            signed_in,
            query: Some(""),
            refs: &[],
            section: Section::Repos,
            scope: None,
        },
        assets,
    );
    h.raw("<h1>Repositories</h1>");
    // The filter: a GET form, so it works without JavaScript; it keeps
    // the host and starts again from the first page.
    h.raw("<form class=\"filter\" method=\"get\" action=\"/repos\" role=\"search\" aria-label=\"Filter repositories\"><label for=\"rq\">Filter</label><input id=\"rq\" name=\"q\" type=\"search\" autocomplete=\"off\" spellcheck=\"false\" placeholder=\"part of a repository name\"")
        .value("value", p.q.as_deref().unwrap_or(""))
        .raw(">");
    if let Some(host) = &p.host {
        h.raw("<input type=\"hidden\" name=\"host\"")
            .value("value", host)
            .raw(">");
    }
    h.raw("<button type=\"submit\">Filter</button></form>");
    if p.host.is_some() || p.q.is_some() || p.after.is_some() {
        h.raw("<p class=\"meta\">");
        if let Some(host) = &p.host {
            h.raw("on <code>").text(host).raw("</code> · ");
        }
        if let Some(q) = &p.q {
            h.raw("names containing <code>").text(q).raw("</code> · ");
        }
        if let Some(a) = &p.after {
            h.raw("after <code>").text(a).raw("</code> · ");
        }
        h.raw("<a href=\"/repos\">All repositories</a></p>");
    }
    let status = match &v.page {
        Err(f) => {
            fail_block(&mut h, f);
            f.status
        }
        Ok(e) => {
            let n = e.results.repos.len() as u64;
            let what = if n == 1 { "repository" } else { "repositories" };
            let next = e.results.next_after.as_ref().map(|after| {
                ReposParams {
                    after: Some(after.clone()),
                    ..p.clone()
                }
                .url()
            });
            // A cut the Next link continues is paging, not a shortfall
            // (design §15.3): the panel stays calm unless something else
            // is short.
            let shown = match &next {
                Some(_) => format!("Showing {n} {what} · more on the next page"),
                None => format!("Showing {n} {what}"),
            };
            match &next {
                Some(_) => browse_panel_as(&mut h, e, paged_part(e), &shown, &[]),
                None => browse_panel(&mut h, e, &shown, &[]),
            }
            // Two pagers, two landmark names (design §18).
            let pager = |h: &mut Html, open: &'static str| {
                if let Some(u) = &next {
                    h.raw(open)
                        .raw("<a")
                        .attr("href", u)
                        .raw(" rel=\"next\">Next page</a></nav>");
                }
            };
            pager(&mut h, "<nav class=\"pager\" aria-label=\"Pages, top\">");
            repo_table(&mut h, p, &e.results.repos);
            pager(&mut h, "<nav class=\"pager\" aria-label=\"Pages, bottom\">");
            200
        }
    };
    html::close(&mut h);
    (status, h.finish())
}

fn repo_table(h: &mut Html, p: &ReposParams, rows: &[RepoListRow]) {
    if rows.is_empty() {
        h.raw("<p class=\"empty\">No repositories.</p>");
        return;
    }
    h.raw("<table class=\"list repos\"><colgroup><col><col class=\"c-ref\"><col class=\"c-state\"></colgroup><thead><tr><th scope=\"col\">repository</th><th scope=\"col\">default branch</th><th scope=\"col\">state</th></tr></thead>");
    let mut group: Option<Option<&str>> = None;
    for r in rows {
        let host = r.host.as_deref();
        if group != Some(host) {
            if group.is_some() {
                h.raw("</tbody>");
            }
            group = Some(host);
            h.raw("<tbody>");
            if let Some(host) = host {
                let hp = ReposParams {
                    q: p.q.clone(),
                    host: Some(host.to_string()),
                    after: None,
                };
                h.raw("<tr class=\"host\"><th colspan=\"3\" scope=\"colgroup\"><a")
                    .attr("href", &hp.url())
                    .raw(">")
                    .text(host)
                    .raw("</a></th></tr>");
            }
        }
        // A row with a state to tell is marked beside its name (a rule and
        // the words in the state column, not colour alone).
        let attn = r.state != "indexed" || !r.notes.is_empty();
        h.raw(if attn {
            "<tr class=\"r\" tabindex=\"-1\"><td class=\"attn\">"
        } else {
            "<tr class=\"r\" tabindex=\"-1\"><td>"
        });
        // Only a repository with served content has a directory view.
        let browsable =
            r.default_ref.is_some() || matches!(r.state.as_str(), "indexed" | "no_visible_default");
        if browsable {
            h.raw("<a class=\"repo\"")
                .attr("href", &TreeParams::of(&r.repo, None, "").url())
                .raw(">")
                .text(&r.repo)
                .raw("</a>");
        } else {
            h.raw("<span class=\"repo nolink\">")
                .text(&r.repo)
                .raw("</span>");
        }
        h.raw("</td><td>");
        if let Some(rf) = &r.default_ref {
            h.raw("<span")
                .attr("title", rf)
                .raw(">")
                .text(short_ref(rf).0)
                .raw("</span>");
        }
        h.raw("</td><td class=\"state\">");
        if let Some(w) = state_words(&r.state) {
            h.raw("<span class=\"st\">")
                .raw(w)
                .raw(" <code>")
                .text(&r.state)
                .raw("</code></span>");
        }
        for n in &r.notes {
            h.raw("<span class=\"st note\"");
            h.attr("title", &n.hint);
            h.raw(">");
            match reason_label(&n.reason) {
                Some(l) => {
                    h.raw(l);
                }
                None => {
                    h.text(&n.reason);
                }
            }
            if let Some(rf) = &n.ref_name {
                h.raw(" (").text(short_ref(rf).0).raw(")");
            }
            h.raw(" <code>")
                .text(&n.reason)
                .raw("</code></span><span class=\"hint\">")
                .text(&n.hint)
                .raw("</span>");
        }
        h.raw("</td></tr>");
    }
    h.raw("</tbody></table>");
}

/// `GET /repos`.
pub(crate) async fn repos_page(State(st): State<Arc<UiState>>, req: Request) -> Response {
    let t0 = Instant::now();
    let s = match require_session(&st, req.headers()) {
        Ok(s) => s,
        Err(n) => return n.answer(&st, req.uri()),
    };
    let csrf = mask(&s.csrf);
    let who = Some((s.display(), csrf.as_str()));
    let Ok(pairs) = decode_query(req.uri().query().unwrap_or("")) else {
        return timed(bad_request(&st, who), t0, Duration::ZERO);
    };
    let p = ReposParams::from_pairs(&pairs);
    let q = p.clone();
    let (v, spent) = run_timed(&st, s.principal.clone(), move |call| build_repos(call, &q)).await;
    let v = v.unwrap_or_else(|_| ReposView {
        page: Err(Fail::internal()),
    });
    let (status, body) = render_repos(&p, &v, &st.assets, who);
    timed(page(status, body), t0, spent)
}

fn bad_request(st: &UiState, who: Option<(&str, &str)>) -> Response {
    let mut h = Html::new();
    html::open(
        &mut h,
        &html::Frame {
            title: "Bad request",
            signed_in: who,
            query: Some(""),
            refs: &[],
            section: Section::Repos,
            scope: None,
        },
        &st.assets,
    );
    h.raw("<h1>Bad request</h1><p>The address is not a valid query string.</p>");
    html::close(&mut h);
    page(400, h.finish())
}

// ---------------------------------------------------------- directory view

/// Everything a directory page shows, built from tool answers only.
#[derive(Debug, Clone)]
pub struct TreeView {
    /// The listing, or the error page.
    pub page: Result<Envelope<TreeListing>, Fail>,
    /// The ref switcher's list (under the listing's token); after
    /// `unknown_ref` or `ref_not_indexed` with `ref` absent, the readable
    /// refs to choose from (at the current snapshot: an error carries no
    /// token).
    pub refs: Option<Result<Envelope<RefsOut>, Fail>>,
    /// The README entry and its first window (or the error reading it).
    pub readme: Option<(String, Result<Envelope<FileWindow>, Fail>)>,
    /// The call the copy block shows (§17.5 R5): the `list_tree` call, or
    /// the follow-up `list_refs` whose refusal is the page; tool and the
    /// arguments as sent. `None` when no call was made.
    pub shown: Option<(&'static str, Value)>,
}

fn tree_args(p: &TreeParams) -> Value {
    let mut a = json!({});
    if let Some(r) = &p.repo {
        a["repo"] = json!(r);
    }
    if let Some(r) = &p.ref_name {
        a["ref"] = json!(r);
    }
    if let Some(x) = &p.path {
        a["path"] = json!(x);
    }
    a
}

fn refs_args(repo: Option<&str>, snapshot: Option<&str>) -> Value {
    let mut a = json!({});
    if let Some(r) = repo {
        a["repo"] = json!(r);
    }
    if let Some(s) = snapshot {
        a["snapshot"] = json!(s);
    }
    a
}

fn refs_call(
    call: &mut ToolCaller<'_>,
    repo: Option<&str>,
    snapshot: Option<&str>,
) -> Result<Envelope<RefsOut>, Fail> {
    let a = refs_args(repo, snapshot);
    let v = call("list_refs", &a).map_err(|e| Fail::of(&e))?;
    crate::web::view::plain(v).map_err(|_| Fail::internal())
}

/// The entry's last segment, if it lies directly in `dir` (depth 1).
fn name_in<'a>(dir: &str, path: &'a str) -> Option<&'a str> {
    let rest = if dir.is_empty() {
        path
    } else {
        path.strip_prefix(dir)?.strip_prefix('/')?
    };
    (!rest.is_empty() && !rest.contains('/')).then_some(rest)
}

/// The README of a listing (§15.4): the first of [`README_NAMES`] that is
/// a searchable regular file directly in the listed directory.
pub fn readme_of(l: &TreeListing) -> Option<&TreeRow> {
    README_NAMES.iter().find_map(|want| {
        l.entries.iter().find(|e| {
            e.kind == "file"
                && !e.path_cut
                && e.searchable == Some(true)
                && name_in(&l.path, &e.path) == Some(*want)
        })
    })
}

/// The canonical `/tree` URL when `path` has a single leading or trailing
/// slash to drop (§15.2), else `None`. Only those two spellings are
/// rewritten; anything else goes to the tool as typed.
pub fn slash_redirect(p: &TreeParams) -> Option<String> {
    let path = p.path.as_deref()?;
    if path.contains("//") {
        return None;
    }
    let mut x = path;
    if let Some(r) = x.strip_prefix('/') {
        x = r;
    }
    if let Some(r) = x.strip_suffix('/') {
        x = r;
    }
    if x.len() == path.len() || x.starts_with('/') || x.ends_with('/') {
        return None;
    }
    let mut c = p.clone();
    c.path = (!x.is_empty()).then(|| x.to_string());
    Some(c.url())
}

/// Build a directory page (pure apart from `call`, which makes the tool
/// calls as the session's principal).
pub fn build_tree(call: &mut ToolCaller<'_>, p: &TreeParams) -> TreeView {
    let mut v = TreeView {
        page: Err(Fail::internal()),
        refs: None,
        readme: None,
        shown: Some(("list_tree", tree_args(p))),
    };
    let listing = call("list_tree", &tree_args(p))
        .map_err(|e| Fail::of(&e))
        .and_then(|v| crate::web::view::plain::<TreeListing>(v).map_err(|_| Fail::internal()))
        .and_then(|l| {
            // Depth 1: every entry lies directly in the listed directory.
            if l.results
                .entries
                .iter()
                .all(|e| e.path_cut || name_in(&l.results.path, &e.path).is_some())
            {
                Ok(l)
            } else {
                Err(Fail::internal())
            }
        });
    match listing {
        Err(f) => {
            // The ref asked for (or the default branch) cannot be shown:
            // offer the readable refs. `unknown_ref` is the same for a
            // hidden ref and an absent one, and an unreadable repository
            // is `unknown_repo`, which gets no list.
            if (f.code == ErrorCode::UnknownRef
                || (f.code == ErrorCode::RefNotIndexed && p.ref_name.is_none()))
                && p.repo.is_some()
            {
                v.refs = Some(refs_call(call, p.repo.as_deref(), None));
            }
            v.page = Err(f);
            v
        }
        Ok(l) => {
            let token = l.snapshot.clone();
            match refs_call(call, p.repo.as_deref(), Some(&token)) {
                Ok(rs) => v.refs = Some(Ok(rs)),
                Err(f) => {
                    v.page = Err(f);
                    v.shown = Some(("list_refs", refs_args(p.repo.as_deref(), Some(&token))));
                    return v;
                }
            }
            if let Some(e) = readme_of(&l.results) {
                let args = json!({
                    "repo": p.repo.as_deref().unwrap_or(""),
                    "ref": l.results.ref_name,
                    "path": e.path,
                    "limit": README_LINES,
                    "snapshot": token,
                });
                let r = call("read_file", &args)
                    .map_err(|e| Fail::of(&e))
                    .and_then(|v| crate::web::view::plain(v).map_err(|_| Fail::internal()));
                v.readme = Some((e.path.clone(), r));
            }
            v.page = Ok(l);
            v
        }
    }
}

/// `host` and the rest of a repo id, for the page heading.
fn split_host(repo: &str) -> (Option<&str>, &str) {
    match repo.split_once('/') {
        Some((h, r)) => (Some(h), r),
        None => (None, repo),
    }
}

/// The repository heading (§15.4): `host / name`, the name linking to the
/// repository's root at the shown ref.
fn repo_heading(h: &mut Html, repo: &str, rf: Option<&str>, at: Option<&str>) {
    let (host, rest) = split_host(repo);
    h.raw("<h1 class=\"rh\">");
    if let Some(host) = host {
        h.raw("<span class=\"rh-host\">")
            .text(host)
            .raw("</span><span class=\"sep\"> / </span>");
    }
    h.raw("<a class=\"rh-name\"")
        .attr("href", &TreeParams::of(repo, rf, "").pinned(at).url())
        .raw(">")
        .text(rest)
        .raw("</a></h1>");
}

/// Render a directory page (pure). Returns the status and the HTML.
pub fn render_tree(
    p: &TreeParams,
    v: &TreeView,
    assets: &AssetPaths,
    signed_in: Option<(&str, &str)>,
) -> (u16, String) {
    render_tree_with_history(p, v, false, assets, signed_in)
}

fn render_tree_with_history(
    p: &TreeParams,
    v: &TreeView,
    history: bool,
    assets: &AssetPaths,
    signed_in: Option<(&str, &str)>,
) -> (u16, String) {
    let mut h = Html::new();
    let title = match &v.page {
        Ok(l) if l.results.path.is_empty() => l.results.repo.clone(),
        Ok(l) => format!("{}/{}", l.results.repo, l.results.path),
        // An error page is titled by what went wrong (a function of the
        // code alone) and the request's own strings.
        Err(f) => {
            let what =
                ToolErr::of(&f.error).map_or("Error", |e| crate::web::view::error_heading(&e.code));
            match (&p.repo, &p.path) {
                (Some(r), Some(x)) => format!("{what}: {r}/{x}"),
                (Some(r), None) => format!("{what}: {r}"),
                _ => "Choose a repository".to_string(),
            }
        }
    };
    html::open(
        &mut h,
        &html::Frame {
            title: &title,
            signed_in,
            query: Some(""),
            refs: &[],
            section: Section::Repos,
            scope: None,
        },
        assets,
    );
    let status = match &v.page {
        Err(f) => {
            // The same header as a listing, from the request's own strings.
            if let Some(repo) = &p.repo {
                repo_heading(&mut h, repo, p.ref_name.as_deref(), p.at.as_deref());
                if let Some(path) = &p.path {
                    h.raw("<p class=\"fh\">");
                    crumbs(
                        &mut h,
                        repo,
                        p.ref_name.as_deref(),
                        p.at.as_deref(),
                        path,
                        false,
                        false,
                    );
                    h.raw("</p>");
                }
            }
            match &p.repo {
                Some(_) => fail_block(&mut h, f),
                // No repository named: not an error a person made, just a
                // page without its subject.
                None => {
                    h.raw("<h1>Choose a repository</h1><p>A directory page shows one repository. <a href=\"/repos\">See the repositories you can read</a>.</p><details class=\"tech\"><summary>Technical details</summary><p class=\"meta\">error code <code>")
                        .text(&ToolErr::of(&f.error).map_or_else(String::new, |e| e.code))
                        .raw("</code></p></details>");
                }
            }
            if f.code == ErrorCode::NotADirectory
                && let (Some(repo), Some(path)) = (&p.repo, &p.path)
            {
                let fp = FileParams {
                    repo: Some(repo.clone()),
                    ref_name: p.ref_name.clone(),
                    path: Some(path.clone()),
                    ..Default::default()
                };
                h.raw("<p><a")
                    .attr("href", &fp.url())
                    .raw(">Open as a file</a></p>");
            }
            if let (Some(rs), Some(repo)) = (&v.refs, &p.repo) {
                ref_choices(&mut h, repo, p.path.as_deref().unwrap_or(""), rs);
            }
            if let Some((tool, a)) = &v.shown {
                crate::web::copy::block(&mut h, tool, a, None);
            }
            f.status
        }
        Ok(l) => {
            tree_body(&mut h, p, v, l, history);
            200
        }
    };
    html::close(&mut h);
    (status, h.finish())
}

/// The readable refs as links, after the default branch could not be
/// shown with `ref` absent; or what kept them from being listed.
fn ref_choices(h: &mut Html, repo: &str, path: &str, rs: &Result<Envelope<RefsOut>, Fail>) {
    h.raw("<section class=\"choices\"><h2>Readable branches and tags</h2>");
    let rs = match rs {
        Ok(rs) => rs,
        Err(f) => {
            h.raw("<p class=\"warn\" role=\"status\">The readable branches and tags could not be listed.</p>");
            fail_block(h, f);
            h.raw("</section>");
            return;
        }
    };
    browse_panel(h, rs, &format!("{} shown", rs.results.refs.len()), &[]);
    if rs.results.refs.is_empty() {
        h.raw("<p class=\"empty\">None.</p>");
    } else {
        h.raw("<ul class=\"refs\">");
        let branches = rs.results.refs.iter().filter(|r| r.kind != "tag");
        let tags = rs.results.refs.iter().filter(|r| r.kind == "tag");
        for r in branches.chain(tags) {
            let (short, kind) = short_ref(&r.name);
            h.raw("<li><a")
                .attr("href", &TreeParams::of(repo, Some(&r.name), path).url())
                .raw(">")
                .text(short)
                .raw("</a> <span class=\"kind\">")
                .raw(kind)
                .raw("</span></li>");
        }
        h.raw("</ul>");
    }
    h.raw("</section>");
}

/// Why a row is not searchable, unless it only repeats its kind.
fn note_of(x: &TreeRow) -> Option<&str> {
    x.reason.as_deref().filter(|r| *r != x.kind)
}

/// Bytes as a person reads them: `n B`, `n.n KB`, `n.n MB` (1024-based).
pub fn human_size(n: u64) -> String {
    const K: f64 = 1024.0;
    let f = n as f64;
    if n < 1024 {
        format!("{n} B")
    } else if f < K * K {
        format!("{:.1} KB", f / K)
    } else if f < K * K * K {
        format!("{:.1} MB", f / (K * K))
    } else {
        format!("{:.1} GB", f / (K * K * K))
    }
}

fn tree_body(h: &mut Html, p: &TreeParams, v: &TreeView, e: &Envelope<TreeListing>, history: bool) {
    let l = &e.results;
    let rf = p.ref_name.as_deref();
    let at = p.at.as_deref();
    // Header: host / name; ref switcher and commit on one line; then the
    // breadcrumbs (§15.4).
    h.raw("<header class=\"repohead\">");
    repo_heading(h, &l.repo, rf, at);
    h.raw("<div class=\"fmeta\">");
    let refs = v.refs.as_ref().and_then(|r| r.as_ref().ok());
    if let Some(refs) = refs {
        ref_switcher(h, "/tree", &l.repo, &l.path, &l.ref_name, refs);
    }
    let short: String = l.indexed_commit.chars().take(12).collect();
    h.raw("<span class=\"commit\"")
        .attr("title", &l.indexed_commit)
        .raw(">")
        .text(&short)
        .raw("</span>");
    if history {
        let href = crate::web::url::link("/commits", &[("repo", &l.repo), ("ref", &l.ref_name)]);
        h.raw(" <a").attr("href", &href).raw(">Commits</a>");
    }
    h.raw(" <a")
        .attr(
            "href",
            &super::url::link("/compare", &[("repo", &l.repo), ("head", &l.ref_name)]),
        )
        .raw(">Compare revisions</a></div>");
    if !l.path.is_empty() {
        h.raw("<p class=\"fh\">");
        crumbs(h, &l.repo, rf, at, &l.path, false, false);
        h.raw("</p>");
    }
    h.raw("</header>");
    // A pin carried from a file view (LOW-4): compared with the listing's
    // own commit only.
    if let Some(at) = at {
        let pin: String = at.chars().take(12).collect();
        if at.eq_ignore_ascii_case(&l.indexed_commit) {
            h.raw("<p class=\"meta\">Showing commit <span class=\"commit\">")
                .text(&pin)
                .raw("</span>, the commit this link was pinned to; files open at it too.</p>");
        } else {
            h.raw(
                "<p class=\"warn\" role=\"status\">Showing the current tip <span class=\"commit\">",
            )
            .text(&short)
            .raw("</span>, not the commit this link was pinned to (<span class=\"commit\">")
            .text(&pin)
            .raw("</span>). Directories are listed at a branch or tag tip only, and files opened from here show that tip too. <a")
            .attr(
                "href",
                &TreeParams {
                    at: None,
                    ..p.clone()
                }
                .url(),
            )
            .raw(">Drop the pin</a></p>");
        }
    }
    // Search in this directory (§15.5): an empty box, the scope as a label
    // and hidden fields.
    let drop = crate::web::url::SearchParams::default().url();
    // The form and its button are named for their scope: the header's
    // form and button are "Search code" and "Search" (design §18).
    let here = if l.path.is_empty() {
        "Search in this repository"
    } else {
        "Search in this directory"
    };
    h.raw("<form class=\"insearch\" method=\"get\" action=\"/search\" role=\"search\" aria-label=\"")
        .raw(here)
        .raw("\"><label for=\"sq\">")
        .raw(here)
        .raw("</label><input id=\"sq\" name=\"q\" type=\"search\" autocomplete=\"off\" spellcheck=\"false\" placeholder=\"code, a name, a regex\">");
    html::scope_chip(
        h,
        &html::Scope {
            repo: &l.repo,
            dir: &l.path,
            drop_url: &drop,
        },
    );
    if rf.is_some() {
        h.raw("<input type=\"hidden\" name=\"refs\"")
            .value("value", &l.ref_name)
            .raw(">");
    }
    h.raw("<button type=\"submit\" aria-label=\"")
        .raw(here)
        .raw("\">Search</button></form>");
    // The finder in this repository (design §17.2): the request's own
    // `repo` and `ref`, never `at` (the finder lists tips).
    h.raw("<p class=\"findhere\"><a id=\"findhere\"")
        .attr(
            "href",
            &FindParams::scoped(p.repo.as_deref(), p.ref_name.as_deref()).url(),
        )
        .raw(">Find a file in this repository</a></p>");
    let n = l.entries.len() as u64;
    let shown = format!("{n} {}", if n == 1 { "entry" } else { "entries" });
    let mut extra = Vec::new();
    if let Some(Ok(rs)) = &v.refs {
        extra.push(part("the ref list", rs));
    }
    if let Some((_, Ok(w))) = &v.readme {
        extra.push(part("the README", w));
    }
    browse_panel(h, e, &shown, &extra);
    if let Some((tool, a)) = &v.shown {
        crate::web::copy::block(h, tool, a, None);
    }
    if is_cap(&e.truncation_reason) {
        h.raw("<p class=\"warn\" role=\"status\">The first ")
            .num(n)
            .raw(" entries by name; this directory has more, and they cannot be listed here. Search in it, or open a subdirectory.</p>");
    }
    // Directories first, then every other kind, each in the tool's order.
    let dirs = l.entries.iter().filter(|x| x.kind == "dir");
    let rest = l.entries.iter().filter(|x| x.kind != "dir");
    // The notes column (why a file is not searchable) only when a row has
    // one that does not just repeat its kind.
    let notes = l.entries.iter().any(|x| note_of(x).is_some());
    h.raw("<table class=\"list tree\"><colgroup><col><col class=\"c-kind\"><col class=\"c-size\">");
    if notes {
        h.raw("<col class=\"c-notes\">");
    }
    h.raw("</colgroup><thead><tr><th scope=\"col\">name</th><th scope=\"col\">kind</th><th scope=\"col\" class=\"size\">size</th>");
    if notes {
        h.raw("<th scope=\"col\">notes</th>");
    }
    h.raw("</tr></thead><tbody>");
    if !l.path.is_empty() {
        let parent = l.path.rsplit_once('/').map_or("", |(d, _)| d);
        h.raw("<tr class=\"r\" tabindex=\"-1\"><td><a")
            .attr(
                "href",
                &TreeParams::of(&l.repo, rf, parent).pinned(at).url(),
            )
            .raw(" title=\"parent directory\">..</a></td><td class=\"kind\">dir</td><td></td>");
        if notes {
            h.raw("<td></td>");
        }
        h.raw("</tr>");
    }
    for x in dirs.chain(rest) {
        let name = name_in(&l.path, &x.path).unwrap_or(&x.path);
        h.raw("<tr class=\"r\" tabindex=\"-1\"><td>");
        match x.kind.as_str() {
            _ if x.path_cut => {
                h.raw("<span class=\"nolink\">").text(name).raw("</span>");
                path_cut_note(h, true);
            }
            "dir" => {
                h.raw("<a")
                    .attr(
                        "href",
                        &TreeParams::of(&l.repo, rf, &x.path).pinned(at).url(),
                    )
                    .raw(">")
                    .text(name)
                    .raw("/</a>");
            }
            "file" => {
                // Pinned at the commit shown: files open pinned to it, as
                // a file view's permalink does (LOW-4). Otherwise at the
                // tip, which the note above says.
                let fp = match at.filter(|a| a.eq_ignore_ascii_case(&l.indexed_commit)) {
                    Some(a) => FileParams {
                        repo: Some(l.repo.clone()),
                        ref_name: Some(l.ref_name.clone()),
                        path: Some(x.path.clone()),
                        at: Some(a.to_string()),
                        ..Default::default()
                    },
                    None => FileParams {
                        repo: Some(l.repo.clone()),
                        ref_name: p.ref_name.clone(),
                        path: Some(x.path.clone()),
                        ..Default::default()
                    },
                };
                h.raw("<a")
                    .attr("href", &fp.url())
                    .raw(">")
                    .text(name)
                    .raw("</a>");
            }
            // Symlinks and submodules are shown as what they are, never
            // followed.
            _ => {
                h.raw("<span class=\"nolink\">").text(name).raw("</span>");
            }
        }
        // The kind in words for everything but a plain file.
        h.raw("</td><td class=\"kind\">");
        if x.kind != "file" {
            h.text(&x.kind);
        }
        h.raw("</td><td class=\"size\">");
        if let Some(s) = x.size
            && x.kind == "file"
        {
            h.raw("<span")
                .attr("title", &format!("{s} bytes"))
                .raw(">")
                .text(&human_size(s))
                .raw("</span>");
        }
        h.raw("</td>");
        if notes {
            h.raw("<td class=\"meta\">");
            if let Some(r) = note_of(x) {
                h.text(r);
            }
            h.raw("</td>");
        }
        h.raw("</tr>");
    }
    h.raw("</tbody></table>");
    if l.entries.is_empty() {
        h.raw("<p class=\"empty\">This directory is empty.</p>");
    }
    if let Some((path, r)) = &v.readme {
        readme(h, p, &l.repo, path, r);
    }
}

fn readme(
    h: &mut Html,
    p: &TreeParams,
    repo: &str,
    path: &str,
    r: &Result<Envelope<FileWindow>, Fail>,
) {
    let fp = FileParams {
        repo: Some(repo.to_string()),
        ref_name: p.ref_name.clone(),
        path: Some(path.to_string()),
        ..Default::default()
    };
    let name = path.rsplit_once('/').map_or(path, |(_, n)| n);
    h.raw("<section class=\"readme\" aria-label=\"README\"><h2><a")
        .attr("href", &fp.url())
        .raw(">")
        .text(name)
        .raw("</a></h2>");
    match r {
        Err(f) => fail_block(h, f),
        Ok(w) => {
            let x = &w.results;
            let shown = x.lines.len() as u64;
            // Lines left out are named here; any other shortfall of the
            // read is named in the panel above ("the README").
            if shown < x.total_lines || x.cut_lines > 0 {
                h.raw("<p class=\"meta\">Lines 1–")
                    .num(shown)
                    .raw(" of ")
                    .num(x.total_lines);
                if x.cut_lines > 0 {
                    h.raw(" (")
                        .num(x.cut_lines)
                        .raw(" cut at the line length budget)");
                }
                h.raw("; <a")
                    .attr("href", &fp.url())
                    .raw(">open the file</a> for the rest.</p>");
            }
            if !w.complete {
                h.raw("<p class=\"warn\" role=\"status\">This README may not be complete; see the panel above.</p>");
            }
            if x.text_lossy {
                crate::web::view::lossy_note(h);
            }
            h.raw("<pre class=\"readme-text\">");
            for (_, t) in &x.lines {
                h.text(t).raw("\n");
            }
            h.raw("</pre>");
        }
    }
    h.raw("</section>");
}

/// `GET /tree`.
pub(crate) async fn tree_page(State(st): State<Arc<UiState>>, req: Request) -> Response {
    let t0 = Instant::now();
    let s = match require_session(&st, req.headers()) {
        Ok(s) => s,
        Err(n) => return n.answer(&st, req.uri()),
    };
    let csrf = mask(&s.csrf);
    let who = Some((s.display(), csrf.as_str()));
    let Ok(pairs) = decode_query(req.uri().query().unwrap_or("")) else {
        return timed(bad_request(&st, who), t0, Duration::ZERO);
    };
    let p = TreeParams::from_pairs(&pairs);
    if crate::web::url::empty_ref(&pairs) {
        return see_other(&p.url());
    }
    // `path=docs/` or `path=/docs`: the canonical address (§15.2), from
    // the request's own string, before any tool call.
    if let Some(to) = slash_redirect(&p) {
        return see_other(&to);
    }
    // `at` is a commit id or nothing: a bad one is refused before any call.
    if let Some(at) = &p.at
        && let Err(e) = crate::canon::commit_id(at)
    {
        let v = TreeView {
            page: Err(Fail::of(&crate::error::ToolError::from(e))),
            refs: None,
            readme: None,
            shown: None,
        };
        let (status, body) = render_tree(&p, &v, &st.assets, who);
        return timed(page(status, body), t0, Duration::ZERO);
    }
    let q = p.clone();
    let (v, spent) = run_timed(&st, s.principal.clone(), move |call| build_tree(call, &q)).await;
    let v = v.unwrap_or_else(|_| TreeView {
        page: Err(Fail::internal()),
        refs: None,
        readme: None,
        shown: None,
    });
    let (status, body) =
        render_tree_with_history(&p, &v, st.core.toolset().has_history(), &st.assets, who);
    timed(page(status, body), t0, spent)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn filter_terms_quote_for_the_query_string() {
        assert_eq!(filter_term("repo", r#"a\.b"c"#), r#"repo:"a\\.b\"c""#);
        assert_eq!(
            scope_prefix("h/x.y", "d/e f"),
            r#"repo:"(?-i)^h/x\\.y$" file:"(?-i)^d/e f/" "#
        );
        assert_eq!(scope_prefix("r", ""), r#"repo:"(?-i)^r$" "#);
    }

    #[test]
    fn readme_names() {
        let l = |paths: &[(&str, &str, bool)]| TreeListing {
            repo: "r".into(),
            ref_name: "refs/heads/main".into(),
            indexed_commit: "c".into(),
            path: "d".into(),
            entries: paths
                .iter()
                .map(|(p, k, s)| TreeRow {
                    path_cut: false,
                    path: p.to_string(),
                    kind: k.to_string(),
                    size: Some(1),
                    searchable: (*k != "dir").then_some(*s),
                    reason: None,
                })
                .collect(),
        };
        // README.md beats README-dev.txt and readme.md; a dir, a symlink
        // and an unsearchable file never count; readme_parser.rs is not
        // a README.
        let x = l(&[
            ("d/README-dev.txt", "file", true),
            ("d/README.md", "symlink", true),
            ("d/README.txt", "file", false),
            ("d/ReadMe", "dir", true),
            ("d/readme.md", "file", true),
            ("d/readme_parser.rs", "file", true),
        ]);
        assert_eq!(readme_of(&x).unwrap().path, "d/readme.md");
        let y = l(&[
            ("d/README-dev.txt", "file", true),
            ("d/README.md", "file", true),
            ("d/readme.md", "file", true),
        ]);
        assert_eq!(readme_of(&y).unwrap().path, "d/README.md");
        assert!(readme_of(&l(&[("d/readme_parser.rs", "file", true)])).is_none());
    }

    #[test]
    fn slashes_redirect_once() {
        let t = |path: &str| {
            slash_redirect(&TreeParams {
                repo: Some("r".into()),
                path: Some(path.into()),
                ..Default::default()
            })
        };
        assert_eq!(t("docs/").as_deref(), Some("/tree?repo=r&path=docs"));
        assert_eq!(t("/docs").as_deref(), Some("/tree?repo=r&path=docs"));
        assert_eq!(t("/docs/").as_deref(), Some("/tree?repo=r&path=docs"));
        assert_eq!(t("/").as_deref(), Some("/tree?repo=r"));
        assert_eq!(t("docs"), None);
        assert_eq!(t("docs//"), None, "only one slash is dropped");
        assert_eq!(t("//docs"), None);
        assert_eq!(t("a//b/"), None);
        assert_eq!(t("//"), None);
    }

    #[test]
    fn sizes() {
        assert_eq!(human_size(0), "0 B");
        assert_eq!(human_size(1023), "1023 B");
        assert_eq!(human_size(1536), "1.5 KB");
        assert_eq!(human_size(1048576), "1.0 MB");
    }
}
