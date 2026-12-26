//! The compare page (R20, threat-model U23): two revisions of one
//! repository through one `compare_revisions` call as the session
//! principal per page. The list links each changed file to its patch
//! between the two commit ids the tool resolved; a file view selects its
//! path literally (the UI transport's `path`).
use super::history::{Outcome, bad_query, open_page, ref_fits};
use super::html::{self, AssetPaths, Html};
use super::session::mask;
use super::url::{CompareParams, decode_query};
use super::view::{
    INTERNAL, OrderV, PatchCut, ToolErr, honesty_panel_with_cuts, lossy_note, patch_cut_note,
    path_cut_note, person_error, person_error_as, plain, status_of,
};
use super::{UiState, page, require_session, run_timed, timed};
use crate::core::looks_like_commit;
use axum::extract::{Request, State};
use axum::response::Response;
use serde::Deserialize;
use serde_json::{Value, json};
use std::sync::Arc;
use std::time::{Duration, Instant};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Side {
    commit: String,
    #[serde(rename = "ref")]
    rf: Option<String>,
}

impl Side {
    fn fits(&self, requested: &str) -> bool {
        looks_like_commit(&self.commit)
            && match self.rf.as_deref() {
                None => self.commit.eq_ignore_ascii_case(requested),
                Some(rf) => !looks_like_commit(requested) && ref_fits(Some(requested), rf),
            }
    }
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

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Diff {
    repo: String,
    base: Side,
    head: Side,
    changes: Vec<Change>,
    change_count: u64,
    cursor: Option<String>,
}

fn form(h: &mut Html, p: &CompareParams) {
    h.raw("<form action=\"/compare\" method=\"get\">");
    for (key, label, value) in [
        ("repo", "Repository", &p.repo),
        ("base", "Base revision", &p.base),
        ("head", "Head revision", &p.head),
    ] {
        h.raw("<label>")
            .text(label)
            .raw(" <input required")
            .attr("name", key)
            .value("value", value.as_deref().unwrap_or(""))
            .raw("></label> ");
    }
    h.raw("<button type=\"submit\">Compare</button></form>");
}

/// The change of a row in words (the tool's `A`, `D`, `M`, `T`; `answer`
/// refuses any other).
fn status_word(status: &str) -> &'static str {
    match status {
        "A" => "Added",
        "D" => "Deleted",
        "M" => "Modified",
        _ => "Type changed",
    }
}

fn file_details(h: &mut Html, row: &Change) {
    h.raw("<h2>")
        .text(&row.path)
        .raw("</h2><p>")
        .text(status_word(&row.status))
        .raw(" · ")
        .text(&row.kind)
        .raw("</p>");
    for (side, mode, blob) in [
        ("Base", &row.old_mode, &row.old_blob),
        ("Head", &row.new_mode, &row.new_blob),
    ] {
        if let (Some(mode), Some(blob)) = (mode, blob) {
            h.raw("<p>")
                .text(side)
                .raw(" <code>")
                .text(mode)
                .raw(" ")
                .text(blob)
                .raw("</code></p>");
        }
    }
    if let Some(patch) = &row.patch {
        if patch.is_empty() {
            h.raw("<p>No changed text lines.</p>");
        } else {
            h.raw("<pre><code>")
                .preformatted(patch)
                .raw("</code></pre>");
        }
    } else if let Some(reason) = &row.reason {
        h.raw("<p>Patch unavailable (").text(reason).raw(").</p>");
    }
    patch_cut_note(h, &cut_of(row));
    if row.text_lossy {
        lossy_note(h);
    }
}

/// What the tool cut from `row`'s patch: nothing unless a patch is shown.
fn cut_of(row: &Change) -> PatchCut<'_> {
    let shown = row.patch.is_some();
    PatchCut {
        path: &row.path,
        omitted: if shown { row.cut_lines } else { 0 },
        shortened: if shown { row.cut_line_bytes } else { 0 },
    }
}

fn answer(h: &mut Html, value: Value, p: &CompareParams) -> Option<()> {
    let e = plain::<Diff>(value).ok()?;
    let d = &e.results;
    let exact = p.path.as_deref();
    let repo = p.repo.as_deref()?;
    let repo_fits = d.repo == repo
        || crate::canon::repo_shorthand_suffix(repo).is_some_and(|s| d.repo.ends_with(&s));
    if e.order != OrderV::Canonical
        || e.rank.is_some()
        || e.cursor.is_some()
        || e.before.is_some()
        || !repo_fits
        || !d.base.fits(p.base.as_deref()?)
        || !d.head.fits(p.head.as_deref()?)
        || d.change_count < d.changes.len() as u64
        || (exact.is_some() && (d.change_count > 1 || d.cursor.is_some()))
        || d.changes.iter().any(|r| {
            !matches!(r.status.as_str(), "A" | "D" | "M" | "T")
                || !matches!(r.kind.as_str(), "file" | "symlink" | "submodule" | "other")
                || exact.is_some_and(|s| s != r.path)
                || match exact {
                    Some(_) => r.patch.is_some() == r.reason.is_some(),
                    None => r.patch.is_some() || r.reason.is_some(),
                }
        })
    {
        return None;
    }
    // File links describe precisely the trees that supplied this list, even
    // if a branch tip advances before the reader selects a file.
    let pinned = CompareParams {
        repo: Some(d.repo.clone()),
        base: Some(d.base.commit.clone()),
        head: Some(d.head.commit.clone()),
        ..Default::default()
    };
    h.raw("<p>")
        .text(&d.repo)
        .raw(" · Base <code>")
        .text(&d.base.commit)
        .raw("</code> · Head <code>")
        .text(&d.head.commit)
        .raw("</code></p>");
    if exact.is_some() {
        h.raw("<p><a")
            .attr("href", &pinned.url())
            .raw(">All changed files</a></p>");
    }
    if d.changes.is_empty() {
        h.raw("<p>")
            .text(if e.complete {
                "No changed files match this comparison."
            } else {
                "No changed files were returned on this page."
            })
            .raw("</p>");
    } else if exact.is_some() {
        file_details(h, &d.changes[0]);
    } else {
        h.raw("<table class=\"list\"><thead><tr><th scope=\"col\">Change</th><th scope=\"col\">Path</th></tr></thead><tbody>");
        for row in &d.changes {
            h.raw("<tr><td>")
                .text(status_word(&row.status))
                .raw("</td><td>");
            if !row.path_cut && crate::canon::path(&row.path).is_ok() {
                let target = CompareParams {
                    path: Some(row.path.clone()),
                    ..pinned.clone()
                };
                h.raw("<a")
                    .attr("href", &target.url())
                    .raw(">")
                    .text(&row.path)
                    .raw("</a>");
            } else {
                h.text(&row.path);
                path_cut_note(h, row.path_cut);
            }
            h.raw("</td></tr>");
        }
        h.raw("</tbody></table>");
    }
    if let Some(cursor) = &d.cursor {
        let next = CompareParams {
            cursor: Some(cursor.clone()),
            ..p.clone()
        };
        h.raw("<p><a rel=\"next\"")
            .attr("href", &next.url())
            .raw(">Next page</a></p>");
    }
    let cuts: Vec<PatchCut<'_>> = d.changes.iter().map(cut_of).collect();
    honesty_panel_with_cuts(
        h,
        &e,
        &format!(
            "{} of {} changed paths shown",
            d.changes.len(),
            d.change_count
        ),
        false,
        &cuts,
    );
    Some(())
}

/// The arguments of the page's one `compare_revisions` call, or `None`
/// when the request names no complete comparison (the form alone).
fn args_of(p: &CompareParams) -> Option<Value> {
    let (repo, base, head) = (p.repo.as_ref()?, p.base.as_ref()?, p.head.as_ref()?);
    let mut args = json!({"repo":repo,"base":base,"head":head,"patch":p.path.is_some()});
    if let Some(path) = &p.path {
        args["path"] = json!(path);
    }
    if let Some(cursor) = &p.cursor {
        args["cursor"] = json!(cursor);
    }
    Some(args)
}

/// The compare page for the request `query` and the tool's outcome
/// (`Outcome::Asked`: no call was made, the form alone), as status and
/// HTML. Pure, so canned answers can be tested.
pub fn render(
    query: &[(String, String)],
    o: Outcome<'_>,
    assets: &AssetPaths,
    signed_in: Option<(&str, &str)>,
) -> (u16, String) {
    let p = CompareParams::from_pairs(query);
    let mut h = Html::new();
    open_page(&mut h, "Compare revisions", assets, signed_in);
    h.raw("<h1>Compare revisions</h1>");
    form(&mut h, &p);
    let status = match o {
        Outcome::Asked => 200,
        Outcome::Ok(value) => {
            if answer(&mut h, value.clone(), &p).is_some() {
                200
            } else {
                h.raw(INTERNAL);
                500
            }
        }
        Outcome::Err(status, e) => {
            match ToolErr::of(e) {
                // Not "reload": the same next-page link fails the same way
                // again; the first page is read afresh.
                Some(err) if err.code == "snapshot_expired" && p.cursor.is_some() => {
                    person_error_as(
                        &mut h,
                        &err,
                        "This next page cannot be shown: the comparison it continued can no \
                         longer be continued as it was.",
                    )
                }
                Some(err) => person_error(&mut h, &err),
                None => {
                    h.raw(INTERNAL);
                }
            }
            if p.cursor.is_some() {
                let first = CompareParams {
                    cursor: None,
                    ..p.clone()
                };
                h.raw("<p><a")
                    .attr("href", &first.url())
                    .raw(">Start comparison again</a></p>");
            }
            status
        }
    };
    // The call this page sent (U21), whenever it sent one.
    if !matches!(o, Outcome::Asked)
        && let Some(args) = args_of(&p)
    {
        crate::web::copy::block(&mut h, crate::compare::TOOL, &args, None);
    }
    html::close(&mut h);
    (status, h.finish())
}

pub(super) async fn compare_page(State(st): State<Arc<UiState>>, req: Request) -> Response {
    let started = Instant::now();
    let s = match require_session(&st, req.headers()) {
        Ok(s) => s,
        Err(n) => return n.answer(&st, req.uri()),
    };
    let csrf = mask(&s.csrf);
    let who = Some((s.display(), csrf.as_str()));
    let Ok(pairs) = decode_query(req.uri().query().unwrap_or("")) else {
        return timed(bad_query(&st, who), started, Duration::ZERO);
    };
    let Some(args) = args_of(&CompareParams::from_pairs(&pairs)) else {
        let (status, body) = render(&pairs, Outcome::Asked, &st.assets, who);
        return timed(page(status, body), started, Duration::ZERO);
    };
    let (result, spent) = run_timed(&st, s.principal.clone(), move |call| {
        call(crate::compare::TOOL, &args)
    })
    .await;
    let (status, body) = match result.and_then(|x| x) {
        Ok(v) => render(&pairs, Outcome::Ok(&v), &st.assets, who),
        Err(e) => render(
            &pairs,
            Outcome::Err(status_of(e.code), &e.to_json()),
            &st.assets,
            who,
        ),
    };
    timed(page(status, body), started, spent)
}
