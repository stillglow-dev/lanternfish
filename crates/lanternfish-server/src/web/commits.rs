//! Repository commit lists and single-commit pages, through the session's
//! ordinary history tool calls. Only a served row supplies a commit link.
use super::history::{
    Outcome, bad_query, commit_id, envelope_fits, open_page, person, ref_fits, subject,
};
use super::html::{self, AssetPaths, Html};
use super::url::{decode_query, link};
use super::view::{
    Envelope, OrderV, PatchCut, PersonV, ToolErr, honesty_panel, honesty_panel_with_cuts,
    lossy_note, patch_cut_note, path_cut_note, person_error, status_of,
};
use super::{UiState, page, require_session, run_timed, timed};
use crate::core::looks_like_commit;
use axum::extract::{Request, State};
use axum::response::Response;
use serde::Deserialize;
use serde_json::{Value, json};
use std::sync::Arc;
use std::time::{Duration, Instant};

/// The two commit pages.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    /// `/commits`: `list_commits`.
    List,
    /// `/commit`: `read_commit`.
    Detail,
}

impl Kind {
    fn route(self) -> &'static str {
        match self {
            Self::List => "/commits",
            Self::Detail => "/commit",
        }
    }

    fn keys(self) -> &'static [&'static str] {
        match self {
            Self::List => &["repo", "ref", "author", "before", "after", "path", "cursor"],
            Self::Detail => &["repo", "commit", "patch", "cursor"],
        }
    }

    fn tool(self) -> &'static str {
        match self {
            Self::List => crate::history::LIST_COMMITS,
            Self::Detail => crate::history::READ_COMMIT,
        }
    }
}

struct Params<'a> {
    kind: Kind,
    fields: Vec<(&'static str, &'a str)>,
}

impl<'a> Params<'a> {
    fn new(kind: Kind, query: &'a [(String, String)]) -> Self {
        let fields = kind
            .keys()
            .iter()
            .filter_map(|&key| {
                query
                    .iter()
                    .find(|(k, v)| k == key && !v.is_empty())
                    .map(|(_, v)| (key, v.as_str()))
            })
            .collect();
        Self { kind, fields }
    }

    fn get(&self, key: &str) -> Option<&str> {
        self.fields.iter().find(|(k, _)| *k == key).map(|(_, v)| *v)
    }

    fn args(&self) -> Result<Value, &'static str> {
        if self.get("repo").is_none() {
            return Err("Choose a repository.");
        }
        if self.kind == Kind::Detail && !self.get("commit").is_some_and(looks_like_commit) {
            return Err("A full commit ID is required.");
        }
        let mut args = json!({"k": super::history::HISTORY_K});
        for &(key, value) in &self.fields {
            args[key] = match (key, value) {
                ("patch", "true") => json!(true),
                ("patch", "false") => json!(false),
                ("patch", _) => return Err("The patch option must be true or false."),
                _ => json!(value),
            };
        }
        Ok(args)
    }

    fn url(&self, cursor: Option<&str>, patch: Option<&str>) -> String {
        let mut fields: Vec<_> = self
            .fields
            .iter()
            .copied()
            .filter(|(k, _)| *k != "cursor" && !(patch.is_some() && *k == "patch"))
            .collect();
        if let Some(p) = patch {
            fields.push(("patch", p));
        }
        if let Some(c) = cursor {
            fields.push(("cursor", c));
        }
        link(self.kind.route(), &fields)
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct List {
    repo: String,
    #[serde(rename = "ref")]
    ref_name: String,
    path: Option<String>,
    indexed_commit: String,
    merges: String,
    commits: Vec<Row>,
    before: Option<u64>,
    cursor: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Row {
    commit: String,
    parents: Vec<String>,
    #[serde(default)]
    parent_count: Option<u64>,
    #[serde(default)]
    parents_cut: bool,
    subject: String,
    #[serde(default)]
    subject_cut: bool,
    author: PersonV,
    committer: PersonV,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Detail {
    repo: String,
    commit: String,
    parents: Vec<String>,
    #[serde(default)]
    parent_count: Option<u64>,
    #[serde(default)]
    parents_cut: bool,
    author: PersonV,
    committer: PersonV,
    message: String,
    #[serde(default)]
    message_cut: bool,
    diff_against: String,
    base: String,
    change_count: u64,
    changes: Vec<Change>,
    cursor: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Change {
    path: String,
    #[serde(default)]
    path_cut: bool,
    status: String,
    kind: String,
    old_mode: Option<String>,
    new_mode: Option<String>,
    old_blob: Option<String>,
    new_blob: Option<String>,
    patch: Option<String>,
    reason: Option<String>,
    #[serde(default)]
    cut_lines: u64,
    #[serde(default)]
    cut_line_bytes: u64,
    #[serde(default)]
    text_lossy: bool,
}

/// What the tool cut from `c`'s patch: nothing unless a patch is shown.
fn cut_of(c: &Change) -> PatchCut<'_> {
    let shown = c.patch.is_some();
    PatchCut {
        path: &c.path,
        omitted: if shown { c.cut_lines } else { 0 },
        shortened: if shown { c.cut_line_bytes } else { 0 },
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Unavailable {
    repo: String,
    commit: String,
}

pub(super) fn commit_link(h: &mut Html, repo: &str, id: &str) {
    h.raw("<a")
        .attr("href", &link("/commit", &[("repo", repo), ("commit", id)]))
        .raw(">");
    commit_id(h, id);
    h.raw("</a>");
}

/// The sentence of a commit whose parents the tool cut: how many it has,
/// and how many the answer names.
fn parents_note(h: &mut Html, cut: bool, total: Option<u64>, named: usize) {
    if cut {
        h.raw("<p class=\"meta\">This commit has ")
            .num(total.unwrap_or(0))
            .raw(" parents; the server names only the first ")
            .num(named as u64)
            .raw(".</p>");
    }
}

fn more(h: &mut Html, p: &Params<'_>, cursor: Option<&str>) {
    if let Some(c) = cursor {
        h.raw("<p><a rel=\"next\"")
            .attr("href", &p.url(Some(c), None))
            .raw(">Next page</a></p>");
    }
}

/// Where a `/commits` page is in the walk, and the links to the next and
/// first pages, as `/history` shows them.
fn list_pages(h: &mut Html, p: &Params<'_>, before: u64, n: u64, next: Option<&str>) {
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
        h.raw(" <a rel=\"next\"")
            .attr("href", &p.url(Some(c), None))
            .raw(">Next page</a>");
    }
    if p.get("cursor").is_some() {
        h.raw(" <a")
            .attr("href", &p.url(None, None))
            .raw(">First page</a>");
    }
    h.raw("</p>");
}

fn repo_fits(requested: &str, canonical: &str) -> bool {
    requested == canonical
        || crate::canon::repo_shorthand_suffix(requested)
            .is_some_and(|suffix| canonical.ends_with(&suffix))
}

fn list(h: &mut Html, p: &Params<'_>, v: Value) -> Option<()> {
    let e = serde_json::from_value::<Envelope<List>>(v).ok()?;
    let r = &e.results;
    let rf = p.get("ref");
    if !envelope_fits(&e)
        || r.merges != "no diff"
        || !repo_fits(p.get("repo")?, &r.repo)
        || p.get("path") != r.path.as_deref()
        || r.before.is_some() != p.get("cursor").is_some()
        || r.before
            .unwrap_or(0)
            .checked_add(r.commits.len() as u64)
            .is_none()
        || !looks_like_commit(&r.indexed_commit)
        || !match rf.filter(|s| looks_like_commit(s)) {
            Some(id) => {
                r.ref_name.eq_ignore_ascii_case(id) && r.indexed_commit.eq_ignore_ascii_case(id)
            }
            None => ref_fits(rf, &r.ref_name),
        }
        || r.commits.iter().any(|row| {
            row.parents_cut != row.parent_count.is_some()
                || !looks_like_commit(&row.commit)
                || !row.parents.iter().all(|id| looks_like_commit(id))
        })
    {
        return None;
    }
    h.raw("<h1>Commits in ")
        .text(&r.repo)
        .raw("</h1><p>")
        .text(&r.ref_name)
        .raw(" at ");
    commit_id(h, &r.indexed_commit);
    h.raw("</p><form method=\"get\" action=\"/commits\"><input type=\"hidden\" name=\"repo\"")
        .value("value", &r.repo)
        .raw(">");
    for (key, label) in [
        ("ref", "Ref"),
        ("author", "Author"),
        ("after", "After"),
        ("before", "Before"),
        ("path", "Path"),
    ] {
        h.raw("<label>")
            .text(label)
            .raw(" <input")
            .attr("name", key)
            .value("value", p.get(key).unwrap_or(""))
            .raw("></label> ");
    }
    h.raw("<button>Filter commits</button></form>");
    honesty_panel(
        h,
        &e,
        &format!("{} commits on this page", r.commits.len()),
        true,
    );
    for row in &r.commits {
        h.raw("<article><h2>");
        commit_link(h, &r.repo, &row.commit);
        h.raw(" ");
        subject(h, &row.subject, row.subject_cut);
        h.raw("</h2><p>Author ");
        person(h, &row.author);
        h.raw("</p><p>Committed ")
            .text(&super::view::utc(row.committer.time))
            .raw("</p>");
        parents_note(h, row.parents_cut, row.parent_count, row.parents.len());
        h.raw("</article>");
    }
    list_pages(
        h,
        p,
        r.before.unwrap_or(0),
        r.commits.len() as u64,
        r.cursor.as_deref(),
    );
    Some(())
}

#[derive(Deserialize)]
#[serde(untagged)]
enum Read {
    Detail(Box<Detail>),
    Unavailable(Unavailable),
}

fn detail(h: &mut Html, p: &Params<'_>, v: Value) -> Option<()> {
    let e = serde_json::from_value::<Envelope<Read>>(v).ok()?;
    let (repo, id) = match &e.results {
        Read::Detail(r) => (&r.repo, &r.commit),
        Read::Unavailable(r) => (&r.repo, &r.commit),
    };
    if !repo_fits(p.get("repo")?, repo) || !id.eq_ignore_ascii_case(p.get("commit")?) {
        return None;
    }
    let Read::Detail(r) = &e.results else {
        if !envelope_fits(&e) || e.complete || e.skipped.is_empty() {
            return None;
        }
        h.raw("<h1>Commit unavailable</h1>");
        honesty_panel(h, &e, "No commit details available", true);
        return Some(());
    };
    let against = match r.parents.len() {
        0 => "empty tree",
        1 => "parent",
        _ => "first parent",
    };
    let patches = p.get("patch") == Some("true");
    if e.order != OrderV::Canonical
        || !super::view::history_free(&e)
        || e.rank.is_some()
        || e.cursor.is_some()
        || e.before.is_some()
        || r.diff_against != against
        || r.parents_cut != r.parent_count.is_some()
        || !r.parents.iter().all(|id| looks_like_commit(id))
        || !looks_like_commit(&r.base)
        || r.parents.first().is_some_and(|id| *id != r.base)
        || r.changes.len() as u64 > r.change_count
        || r.changes.iter().any(|c| {
            (!patches && (c.patch.is_some() || c.reason.is_some()))
                || (patches && c.patch.is_some() == c.reason.is_some())
        })
    {
        return None;
    }
    h.raw("<h1>Commit ");
    commit_id(h, id);
    h.raw("</h1><p>")
        .text(repo)
        .raw("</p><pre>")
        .preformatted(&r.message)
        .raw("</pre>");
    if r.message_cut {
        h.raw("<p>The commit message was cut at the size limit.</p>");
    }
    h.raw("<p>Author ");
    person(h, &r.author);
    h.raw("</p><p>Committer ");
    person(h, &r.committer);
    h.raw("</p>");
    if !r.parents.is_empty() {
        h.raw("<p>Parents");
        for id in &r.parents {
            h.raw(" ");
            commit_link(h, repo, id);
        }
        h.raw("</p>");
    }
    parents_note(h, r.parents_cut, r.parent_count, r.parents.len());
    h.raw("<h2>Changed files</h2><p>Compared with ")
        .text(against)
        .raw(" ");
    commit_id(h, &r.base);
    h.raw(" · <a")
        .attr(
            "href",
            &p.url(None, Some(if patches { "false" } else { "true" })),
        )
        .raw(">")
        .text(if patches {
            "Hide patches"
        } else {
            "Show patches"
        })
        .raw("</a></p>");
    let cuts: Vec<PatchCut<'_>> = r.changes.iter().map(cut_of).collect();
    honesty_panel_with_cuts(
        h,
        &e,
        &format!(
            "{} of {} changed files on this page",
            r.changes.len(),
            r.change_count
        ),
        true,
        &cuts,
    );
    for c in &r.changes {
        h.raw("<article><h3>").text(&c.path);
        path_cut_note(h, c.path_cut);
        h.raw("</h3><p>").text(&c.status).raw(" · ").text(&c.kind);
        // The file on the compare page against the first parent (R89). A
        // root commit's base is the empty tree, which the compare page
        // cannot name.
        if !r.parents.is_empty()
            && !c.path_cut
            && let Some(href) = super::history::compare_file_href(repo, &r.base, id, &c.path)
        {
            h.raw(" · <a")
                .attr("href", &href)
                .raw(">Compare this file</a>");
        }
        h.raw("</p>");
        for (label, mode, blob) in [
            ("Before", &c.old_mode, &c.old_blob),
            ("After", &c.new_mode, &c.new_blob),
        ] {
            if let Some(mode) = mode {
                h.raw("<p>")
                    .text(label)
                    .raw(" <code>")
                    .text(mode)
                    .raw("</code>");
                if let Some(blob) = blob {
                    h.raw(" ");
                    commit_id(h, blob);
                }
                h.raw("</p>");
            }
        }
        if let Some(patch) = &c.patch {
            h.raw("<pre>").preformatted(patch).raw("</pre>");
        }
        if let Some(reason) = &c.reason {
            h.raw("<p>Patch unavailable · ").text(reason).raw("</p>");
        }
        patch_cut_note(h, &cut_of(c));
        if c.text_lossy {
            lossy_note(h);
        }
        h.raw("</article>");
    }
    more(h, p, r.cursor.as_deref());
    Some(())
}

/// A commit page (`kind`) for the request `query` and the tool's outcome
/// (`Outcome::Asked` when the request alone decides the page). Pure.
pub fn render(
    kind: Kind,
    query: &[(String, String)],
    o: Outcome<'_>,
    assets: &AssetPaths,
    signed_in: Option<(&str, &str)>,
) -> (u16, String) {
    let p = Params::new(kind, query);
    let mut h = Html::new();
    open_page(
        &mut h,
        if kind == Kind::Detail {
            "Commit"
        } else {
            "Commits"
        },
        assets,
        signed_in,
    );
    let status = match (p.args(), o) {
        (Err(message), _) => {
            h.raw("<h1>Bad request</h1><p>").text(message).raw("</p>");
            400
        }
        (Ok(_), Outcome::Asked) => {
            h.raw(super::view::INTERNAL);
            500
        }
        (Ok(_), Outcome::Ok(v)) => {
            let rendered = match kind {
                Kind::List => list(&mut h, &p, v.clone()),
                Kind::Detail => detail(&mut h, &p, v.clone()),
            };
            if rendered.is_some() {
                200
            } else {
                h.raw(super::view::INTERNAL);
                500
            }
        }
        (Ok(_), Outcome::Err(status, e)) => {
            if let Some(error) = ToolErr::of(e) {
                person_error(&mut h, &error);
            } else {
                h.raw(super::view::INTERNAL);
            }
            if p.get("cursor").is_some() {
                h.raw("<p><a")
                    .attr("href", &p.url(None, None))
                    .raw(">Return to first page</a></p>");
            }
            status
        }
    };
    // The call this page sent (U21), whenever it sent one.
    if !matches!(o, Outcome::Asked)
        && let Ok(args) = p.args()
    {
        crate::web::copy::block(&mut h, kind.tool(), &args, None);
    }
    html::close(&mut h);
    (status, h.finish())
}

async fn serve(st: Arc<UiState>, req: Request, kind: Kind) -> Response {
    let start = Instant::now();
    let s = match require_session(&st, req.headers()) {
        Ok(s) => s,
        Err(n) => return n.answer(&st, req.uri()),
    };
    let csrf = super::session::mask(&s.csrf);
    let who = Some((s.display(), csrf.as_str()));
    let Ok(pairs) = decode_query(req.uri().query().unwrap_or("")) else {
        return timed(bad_query(&st, who), start, Duration::ZERO);
    };
    let args = Params::new(kind, &pairs).args();
    let (status, body, spent) = match args {
        Err(_) => {
            let (status, body) = render(kind, &pairs, Outcome::Asked, &st.assets, who);
            (status, body, Duration::ZERO)
        }
        Ok(args) => {
            let (result, duration) = run_timed(&st, s.principal.clone(), move |call| {
                call(kind.tool(), &args)
            })
            .await;
            let (status, body) = match result.and_then(|v| v) {
                Ok(v) => render(kind, &pairs, Outcome::Ok(&v), &st.assets, who),
                Err(e) => render(
                    kind,
                    &pairs,
                    Outcome::Err(status_of(e.code), &e.to_json()),
                    &st.assets,
                    who,
                ),
            };
            (status, body, duration)
        }
    };
    timed(page(status, body), start, spent)
}

pub(super) async fn commits_page(State(st): State<Arc<UiState>>, req: Request) -> Response {
    serve(st, req, Kind::List).await
}

pub(super) async fn commit_page(State(st): State<Arc<UiState>>, req: Request) -> Response {
    serve(st, req, Kind::Detail).await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn history_pages_accept_resolved_repository_shorthand() {
        assert!(repo_fits("org/repo", "host/org/repo"));
        assert!(repo_fits("host/org/repo", "host/org/repo"));
        assert!(!repo_fits("org/repo", "host/anotherorg/repo"));
        assert!(!repo_fits("other/org/repo", "host/org/repo"));
    }
}
