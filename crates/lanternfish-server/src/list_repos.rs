//! `list_repos`: the repositories in the caller's view, one row each, in
//! byte order of their ids, paged by an `after` cursor (design `web-ui.md`
//! §15, agent-tools reference).
//!
//! - **Rows.** A repository is a row when the principal can read at least
//!   one of its refs, or when the view names it in a state of its own:
//!   synced but not indexed yet, never fetched, held by lanternfish with
//!   nothing served, unavailable on its code host, or empty. These are the
//!   same sets the default search scope draws on ([`Ctx::visible_repos`]
//!   and the pending view, which holds only entries visible to the
//!   principal), so an unreadable repository is never a row, never moves a
//!   page boundary, and never changes a byte of the answer.
//! - **Filters** (`host`, `match`, `prefix`, `after`) are applied to the
//!   candidate ids before the page is cut, and are compared only with the
//!   request's own strings. `match` is a literal substring, ASCII
//!   case-insensitive (non-ASCII bytes compare exactly); `prefix` is
//!   literal and case-sensitive; `after` lists ids strictly greater in
//!   byte order; `host` is the id's first segment (repo ids are
//!   `<host>/<path>`, P7), compared exactly.
//! - **States and notes.** Each row's D37 entries (`repo_held`,
//!   `repo_unavailable`, `sync_error`, `index_stale`, `ref_not_indexed` of
//!   the repository or its default branch, `ref_stale` of its default
//!   branch only) are in its `notes`, with the codes
//!   and hints of `skipped[]`. The envelope's `skipped[]` carries the same
//!   entries (capped as always); the rows are authoritative, so a capped
//!   `skipped[]` never drops a repository. Holds and lag states reach a
//!   principal only as the pending view admits them (`Repo` mode: granted
//!   the repository; a `Classes` reader is told none).
//! - **Scope (D37).** The request is scoped to the listed rows: each row's
//!   repository and its default branch (when readable), and no other ref
//!   of it, so a stale non-default ref is not a note. A state of a
//!   repository outside the page never makes it short.
//! - **Size.** Each row is counted at its serialised size, notes included,
//!   against the response budget; a page that reaches it is cut there like
//!   a page at `limit` (`next_after`, a `cap` truncation). A row cut for
//!   size leaves the scope again with its notes; the next page starts at
//!   it.
//! - **Cost.** Candidates come from [`Ctx::visible_repos`] (one visibility
//!   probe per indexed repository of the snapshot, the same work as the
//!   default search scope; it does not depend on the window) and the
//!   principal's pending view. Per-row work (default branch, notes) is
//!   done for the listed page only.

use serde::{Deserialize, Serialize};

use crate::admission::CancelToken;
use crate::core::{Core, Ctx};
use crate::error::{ErrorCode, ToolError};
use crate::meta::{Envelope, Skipped, Truncation, TruncationReason, with_view_disclosures};
use crate::principal::Principal;
use crate::search_code::Format;
use crate::visibility::NotIndexed;

/// `limit` when absent.
pub const DEFAULT_LIMIT: usize = 100;
/// Most rows in one answer.
pub const MAX_LIMIT: usize = 500;
/// Bytes kept for the envelope's own fields when sizing a page.
const ENVELOPE_RESERVE: usize = 4096;
/// Longest `host`, `match`, `prefix` or `after` value (a repo id's limit).
pub const MAX_ARG_LEN: usize = crate::canon::MAX_REPO_LEN;

/// `list_repos` arguments.
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ListReposArgs {
    /// Only repositories on this host (the id's first segment), exactly.
    #[serde(default)]
    pub host: Option<String>,
    /// Only ids containing this literal, ASCII case-insensitive.
    #[serde(default, rename = "match")]
    pub matching: Option<String>,
    /// Only ids starting with this literal, case-sensitive.
    #[serde(default)]
    pub prefix: Option<String>,
    /// Only ids strictly after this one in byte order (the previous
    /// answer's `next_after`).
    #[serde(default)]
    pub after: Option<String>,
    /// Most rows, 1..=[`MAX_LIMIT`].
    #[serde(default)]
    pub limit: Option<u64>,
    /// Snapshot token.
    #[serde(default)]
    pub snapshot: Option<String>,
    /// `concise` or `detailed`.
    #[serde(default)]
    pub response_format: Option<Format>,
}

/// One D37 entry of a row: the `skipped[]` entry's reason, ref and hint.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct RepoNote {
    /// The `skipped[]` reason.
    pub reason: &'static str,
    /// The ref it is about, if any.
    #[serde(rename = "ref", skip_serializing_if = "Option::is_none")]
    pub ref_name: Option<String>,
    /// What it means and what to do.
    pub hint: String,
}

/// One repository.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct RepoRow {
    /// Repo id.
    pub repo: String,
    /// The id's first segment (`null` for an id without `/`).
    pub host: Option<String>,
    /// The default branch's full name, when the principal can read it and
    /// it is served.
    pub default_ref: Option<String>,
    /// `indexed`, `no_visible_default`, `not_indexed`, `held`,
    /// `unavailable` or `empty`.
    pub state: &'static str,
    /// This repository's D37 entries.
    pub notes: Vec<RepoNote>,
}

/// A `list_repos` answer.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ReposOut {
    /// Rows by id, byte order.
    pub repos: Vec<RepoRow>,
    /// Pass as `after` for the next page; absent on the last page.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub next_after: Option<String>,
}

fn invalid(d: impl Into<String>) -> ToolError {
    ToolError::new(ErrorCode::InvalidArgument).detail(d)
}

fn text_arg<'a>(name: &str, v: &'a Option<String>) -> Result<Option<&'a str>, ToolError> {
    let Some(s) = v.as_deref() else {
        return Ok(None);
    };
    if s.len() > MAX_ARG_LEN {
        return Err(invalid(format!("{name}: at most {MAX_ARG_LEN} bytes")));
    }
    if s.chars().any(char::is_control) {
        return Err(invalid(format!("{name}: no control characters")));
    }
    Ok(Some(s))
}

/// The id's host: its first segment.
pub fn host_of(id: &str) -> Option<&str> {
    id.split_once('/').map(|(h, _)| h)
}

/// ASCII case-insensitive substring test; other bytes compare exactly.
fn contains_ascii_ci(hay: &str, needle: &str) -> bool {
    let (h, n) = (hay.as_bytes(), needle.as_bytes());
    n.is_empty() || h.windows(n.len()).any(|w| w.eq_ignore_ascii_case(n))
}

/// The id filters of `a`, checked.
struct Filters<'a> {
    host: Option<&'a str>,
    matching: Option<&'a str>,
    prefix: Option<&'a str>,
    after: Option<&'a str>,
}

impl Filters<'_> {
    fn keep(&self, id: &str) -> bool {
        self.host.is_none_or(|h| host_of(id) == Some(h))
            && self.matching.is_none_or(|m| contains_ascii_ci(id, m))
            && self.prefix.is_none_or(|p| id.starts_with(p))
            && self.after.is_none_or(|a| id > a)
    }
}

/// Where a candidate comes from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Kind {
    /// Has a served visible ref.
    Served(crate::core::RepoHandle),
    Unavailable,
    HeldUnserved,
    BehindUnserved,
    NotIndexed,
    Empty,
}

/// The tool name.
const NAME: &str = "list_repos";

/// Run `list_repos`.
pub fn list_repos(
    core: &Core,
    p: &Principal,
    a: &ListReposArgs,
    cancel: &CancelToken,
) -> Result<Envelope<ReposOut>, ToolError> {
    list_repos_fitted(core, p, a, cancel, None)
}

/// [`list_repos`]; with `page` (what an agent's call asked) the listing
/// stops where one page is full ([`crate::page`]), and `next_after` is its
/// last row.
pub(crate) fn list_repos_fitted(
    core: &Core,
    p: &Principal,
    a: &ListReposArgs,
    cancel: &CancelToken,
    page: Option<crate::page::Asked<'_>>,
) -> Result<Envelope<ReposOut>, ToolError> {
    let f = Filters {
        host: text_arg("host", &a.host)?,
        matching: text_arg("match", &a.matching)?,
        prefix: text_arg("prefix", &a.prefix)?,
        after: text_arg("after", &a.after)?,
    };
    if f.host.is_some_and(|h| h.contains('/') || h.is_empty()) {
        return Err(invalid("host: one non-empty segment, without '/'"));
    }
    let limit = match a.limit {
        None => DEFAULT_LIMIT,
        Some(n) if (1..=MAX_LIMIT as u64).contains(&n) => n as usize,
        Some(_) => return Err(invalid(format!("limit: 1 to {MAX_LIMIT}"))),
    };
    let ctx = core.begin(p, a.snapshot.as_deref())?;
    // Scoped from the start: an empty page discloses nothing.
    ctx.note_scope(None);
    let cands = candidates(&ctx, &f);
    if cancel.check().is_some() {
        return Err(ToolError::new(ErrorCode::Cancelled));
    }
    let more = cands.len() > limit;
    let budget = ctx.budgets().response_bytes;
    let mut rows: Vec<RepoRow> = Vec::new();
    let mut own: Vec<Skipped> = Vec::new();
    for (id, kind) in cands.into_iter().take(limit) {
        rows.push(row(&ctx, &id, kind, &mut own));
    }
    // Notes: every disclosure of a listed repository, uncapped.
    let all = with_view_disclosures(own.clone(), &ctx);
    for r in &mut rows {
        r.notes = all
            .iter()
            .filter(|s| s.scope.repo.as_deref() == Some(r.repo.as_str()))
            .map(|s| RepoNote {
                reason: s.reason,
                ref_name: s.scope.ref_name.clone(),
                hint: s.suggested.hint.clone(),
            })
            .collect();
    }
    // The response budget over the real rows (LOW-2): the rows, plus the
    // envelope, `skipped[]` (at most the same entries as the notes) and the
    // cursor, are kept under it; the first row always stays.
    let mut used = ENVELOPE_RESERVE;
    let mut keep = 0;
    for r in &rows {
        let n = serde_json::to_vec(r).map_or(usize::MAX / 4, |v| v.len());
        let skips: usize = r
            .notes
            .iter()
            .map(|x| x.hint.len() + r.repo.len() + 160)
            .sum();
        used = used.saturating_add(n + skips + r.repo.len());
        if used > budget && keep > 0 {
            break;
        }
        keep += 1;
    }
    let mut cut = more || keep < rows.len();
    // The page of `rows`, the first of the listing; `cut`: more follow.
    let page_of = |rows: &[RepoRow], cut: bool| {
        // Disclosures of a dropped row leave with it.
        let own: Vec<Skipped> = own
            .iter()
            .filter(|s| {
                s.scope
                    .repo
                    .as_deref()
                    .is_none_or(|r| rows.iter().any(|x| x.repo == r))
            })
            .cloned()
            .collect();
        let next_after = if cut {
            rows.last().map(|r| r.repo.clone())
        } else {
            None
        };
        let reason = next_after.as_ref().map(|_| TruncationReason {
            also: Vec::new(),
            kind: Truncation::Cap,
            hint: Some("more repositories: pass next_after as after".to_string()),
        });
        Envelope::of(
            &ctx,
            reason.is_none(),
            reason,
            own,
            ReposOut {
                repos: rows.to_vec(),
                next_after,
            },
        )
    };
    // A row that leaves takes its scope with it.
    let forget = |from: usize, to: usize| {
        for r in &rows[from..to] {
            ctx.forget_scope(&r.repo);
        }
    };
    forget(keep, rows.len());
    // One page of it ([`crate::page`]): the most rows that fit, as the
    // other tools find them. The first row always stays.
    if let Some(asked) = page.filter(|_| keep > 1) {
        let fits = |n: usize, cut: bool| crate::page::fits(NAME, asked, &page_of(&rows[..n], cut));
        let (mut n, _) = crate::tools::rows_that_fit(keep, |n| fits(n, cut || n < keep));
        // That was measured with the scope of every row; the page that is
        // sent is over its own rows only, and is measured as it is sent.
        loop {
            forget(n, keep);
            cut |= n < keep;
            keep = n;
            if keep <= 1 || fits(keep, cut) {
                break;
            }
            n = keep - 1;
        }
    }
    Ok(page_of(&rows[..keep], cut))
}

/// Candidate ids passing the filters, in byte order, each with where it
/// comes from. Only repositories the principal can read: served ones from
/// the view, the rest from the pending view (all visible by construction).
fn candidates(ctx: &Ctx, f: &Filters<'_>) -> Vec<(String, Kind)> {
    let mut m: std::collections::BTreeMap<String, Kind> = std::collections::BTreeMap::new();
    for r in ctx.visible_repos() {
        let id = ctx.repo_name(&r);
        if f.keep(id) {
            m.insert(id.to_string(), Kind::Served(r));
        }
    }
    if let Some(pv) = ctx.view().pending() {
        // Priority when a repository is in more than one set: unavailable
        // (nothing of it is served), then held, then the rest.
        for id in pv.empty_repos.iter().filter(|id| f.keep(id)) {
            m.entry(id.clone()).or_insert(Kind::Empty);
        }
        for id in pv.unindexed_repos.iter().filter(|id| f.keep(id)) {
            if !pv.held_repos.contains_key(id) {
                m.entry(id.clone()).or_insert(Kind::NotIndexed);
            }
        }
        for id in pv.behind_repos.keys().filter(|id| f.keep(id)) {
            if !matches!(m.get(id), Some(Kind::Served(_))) {
                m.insert(id.clone(), Kind::BehindUnserved);
            }
        }
        for (id, h) in pv.held_repos.iter().filter(|(id, _)| f.keep(id)) {
            if !h.served {
                m.insert(id.clone(), Kind::HeldUnserved);
            }
        }
        for id in pv.unavailable_repos.keys().filter(|id| f.keep(id)) {
            m.insert(id.clone(), Kind::Unavailable);
        }
    }
    m.into_iter().collect()
}

/// One listed row (notes filled in later), recording its scope.
fn row(ctx: &Ctx, id: &str, kind: Kind, own: &mut Vec<Skipped>) -> RepoRow {
    // The row is about the repository and its default branch only: a lag
    // of another of its refs is not this answer's (LOW-3).
    ctx.note_scope_refs_listed(id);
    let pv = ctx.view().pending();
    let held = pv.is_some_and(|p| p.held_repos.contains_key(id));
    let mut default_ref = None;
    let state = match kind {
        Kind::Unavailable => "unavailable",
        Kind::HeldUnserved => "held",
        Kind::BehindUnserved => "not_indexed",
        Kind::Empty => "empty",
        Kind::NotIndexed => {
            own.push(ctx.repo_not_indexed_skip(id));
            "not_indexed"
        }
        Kind::Served(r) => {
            match ctx.resolve_ref(&r, "HEAD") {
                Ok(h) => default_ref = Some(ctx.ref_name(&h).1.to_string()),
                Err(e) if e.code == ErrorCode::RefNotIndexed => {
                    // The default branch is visible and not served yet:
                    // its own `ref_not_indexed`, as `list_refs` gives it.
                    let full = pv.and_then(|p| {
                        p.default_moved.get(id).cloned().or_else(|| {
                            p.refs_of(id)?
                                .iter()
                                .find(|(_, x)| x.default)
                                .map(|(n, _)| n.clone())
                        })
                    });
                    if let Some(full) = full {
                        own.extend(ctx.pending_skips(&r, &|n| n == full));
                    }
                }
                // Not readable (or absent): the repository is listed for
                // its other refs.
                Err(_) => {}
            }
            // A readable default, or one that is pending or moved (its
            // own note says so), is `indexed`.
            let pending_default = pv.and_then(|p| p.refs_of(id)).is_some_and(|rs| {
                rs.values()
                    .any(|x| x.default && x.why == NotIndexed::Indexing)
            }) || pv.is_some_and(|p| p.default_moved.contains_key(id));
            if held {
                "held"
            } else if default_ref.is_some() || pending_default {
                "indexed"
            } else {
                "no_visible_default"
            }
        }
    };
    RepoRow {
        repo: id.to_string(),
        host: host_of(id).map(str::to_string),
        default_ref,
        state,
        notes: Vec::new(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ascii_ci_substring() {
        assert!(contains_ascii_ci("Host/Alpha", "alpha"));
        assert!(contains_ascii_ci("h/x", ""));
        assert!(!contains_ascii_ci("h/Ä", "ä"), "non-ASCII compares exactly");
        assert!(contains_ascii_ci("h/Ä", "Ä"));
    }

    #[test]
    fn filters() {
        let f = Filters {
            host: Some("h"),
            matching: Some("AL"),
            prefix: Some("h/a"),
            after: Some("h/alpha"),
        };
        assert!(f.keep("h/alpha-fork"));
        assert!(!f.keep("h/alpha"), "after is strict");
        assert!(!f.keep("g/alpha-fork"));
        assert!(!f.keep("h/beta"));
        assert_eq!(host_of("a/b/c"), Some("a"));
        assert_eq!(host_of("abc"), None);
    }
}
