//! `read_file`, `list_tree`, `glob` and `list_refs` (design §6, §5.4).
//!
//! All four read a **visible ref's pinned tree** only: a ref is resolved
//! through the principal's view first (§4.2), and its tree is visible as a
//! whole, so "no such path" on a visible ref (`unknown_path`) never depends
//! on anything the principal cannot see. Invisible and nonexistent repos
//! and refs give the uniform `unknown_repo` / `unknown_ref`.
//!
//! ```json
//! {"repo": "fixtures/alpha", "path": "src/main.go", "offset": 1, "limit": 100}
//! {"repo": "fixtures/alpha", "ref": "v1.0", "path": "src", "depth": 2}
//! {"pattern": "**/*.go", "refs": ["refs/heads/*"], "k": 100}
//! {"repo": "fixtures/alpha", "kind": "tag", "contains_commit": "<40 hex>"}
//! ```
//!
//! Path-only entries (binary, too large, LFS pointers, symlinks,
//! submodules) are listed with `searchable: false` and a `reason`, never
//! dropped. Entries whose path is not UTF-8 cannot be named in JSON: they
//! are counted in a `non_utf8_path` `skipped[]` entry and make the answer
//! `complete: false`.

use std::collections::{HashMap, HashSet};

use serde::{Deserialize, Serialize};

use crate::admission::{CancelToken, Class, ClockRun, Stop};
use crate::canon;
use crate::core::{Core, Ctx, RepoHandle};
use crate::error::{ErrorCode, ToolError};
use crate::meta::{Envelope, SkipScope, Skipped, Truncation, TruncationReason};
use crate::page::Asked;
use crate::principal::Principal;
use crate::search_code::{Format, MAX_K, cut_path, long_paths_skip};
use crate::trees::{ItemKind, TreeItem};
use crate::visibility::RefHandle;

const READ_FILE: &str = "read_file";
const GLOB: &str = "glob";
const LIST_REFS: &str = "list_refs";

/// Most lines in one `read_file` window.
pub const MAX_READ_LINES: u64 = 500;
/// Deepest `list_tree` listing.
pub const MAX_TREE_DEPTH: u32 = 3;
/// Most entries in one `list_tree` or `list_refs` answer [T].
pub const MAX_LIST_ENTRIES: usize = 1000;
/// `glob`'s `k` when absent [T].
pub const GLOB_DEFAULT_K: usize = 100;

fn invalid_arg(d: impl Into<String>) -> ToolError {
    ToolError::new(ErrorCode::InvalidArgument).detail(d)
}

fn cut_reason(hint: &str) -> Option<TruncationReason> {
    Some(TruncationReason {
        also: Vec::new(),
        kind: Truncation::Cap,
        hint: Some(hint.to_string()),
    })
}

/// Resolve `ref` for a single-repo tool: absent means `HEAD` (the default
/// branch, only if visible), so an invisible default answers exactly like
/// a nonexistent one.
fn resolve(ctx: &Ctx, repo: &str, rf: Option<&str>) -> Result<(RepoHandle, RefHandle), ToolError> {
    let r = ctx.resolve_repo(repo)?;
    let h = ctx.resolve_ref(&r, rf.unwrap_or("HEAD"))?;
    Ok((r, h))
}

fn non_utf8_skip(ctx: &Ctx, rf: &RefHandle, n: u64, param: &'static str) -> Skipped {
    let (repo, name) = ctx.ref_name(rf);
    Skipped {
        count: Some(n),
        ..Skipped::new(
            "non_utf8_path",
            SkipScope {
                repo: Some(repo.to_string()),
                ref_name: Some(name.to_string()),
            },
            param,
            "these paths are not valid UTF-8 and cannot be named here; read them from a clone"
                .to_string(),
        )
    }
}

fn row_bytes<T: Serialize>(row: &T) -> usize {
    serde_json::to_vec(row).map_or(0, |v| v.len()) + 1
}

// ------------------------------------------------------------- read_file

/// `read_file` arguments.
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ReadFileArgs {
    /// Repo id.
    pub repo: String,
    /// Ref (absent: the default branch).
    #[serde(default, rename = "ref")]
    pub ref_name: Option<String>,
    /// File path.
    pub path: String,
    /// First line, 1-based (default 1).
    #[serde(default)]
    pub offset: Option<u64>,
    /// Lines in the window (default and maximum [`MAX_READ_LINES`]).
    #[serde(default)]
    pub limit: Option<u64>,
    /// Snapshot token.
    #[serde(default)]
    pub snapshot: Option<String>,
    /// `concise` or `detailed`.
    #[serde(default)]
    pub response_format: Option<Format>,
}

/// One `read_file` window.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct FileWindow {
    /// Repo id.
    pub repo: String,
    /// Full ref name.
    #[serde(rename = "ref")]
    pub ref_name: String,
    /// Path.
    pub path: String,
    /// The ref's pinned commit.
    pub indexed_commit: String,
    /// Bytes in the file.
    pub size: u64,
    /// Lines in the file (`split_lines`: `\n` only; a final unterminated
    /// line counts).
    pub total_lines: u64,
    /// First line shown.
    pub offset: u64,
    /// `[number, text]` (lossy UTF-8).
    pub lines: Vec<(u64, String)>,
    /// The next window's `offset`; `null` at the end of the file.
    pub next_offset: Option<u64>,
    /// Lines cut at the line byte budget.
    pub cut_lines: u64,
    /// A text in `lines`, as shown, is not the file's own bytes
    /// ([`lanternfish_core::is_lossy`]); absent otherwise.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub text_lossy: bool,
}

/// Run `read_file`.
pub fn read_file(
    core: &Core,
    p: &Principal,
    a: &ReadFileArgs,
) -> Result<Envelope<FileWindow>, ToolError> {
    read_file_fitted(core, p, a, None)
}

/// [`read_file`]; with `page` (what an agent's call asked) the window ends
/// where one page is full ([`crate::page`]), and `next_offset` is the
/// first line it does not hold.
pub(crate) fn read_file_fitted(
    core: &Core,
    p: &Principal,
    a: &ReadFileArgs,
    page: Option<Asked<'_>>,
) -> Result<Envelope<FileWindow>, ToolError> {
    let path = canon::path(&a.path)?;
    let offset = a.offset.unwrap_or(1);
    let limit = a.limit.unwrap_or(MAX_READ_LINES);
    if offset == 0 {
        return Err(invalid_arg("offset is 1-based"));
    }
    if limit == 0 || limit > MAX_READ_LINES {
        return Err(invalid_arg(format!("limit must be 1..={MAX_READ_LINES}")));
    }
    let ctx = core.begin(p, a.snapshot.as_deref())?;
    let (_, rf) = resolve(&ctx, &a.repo, a.ref_name.as_deref())?;
    let (repo, rname) = ctx.ref_name(&rf);
    let item = ctx.item(&rf, path)?.ok_or_else(|| {
        ToolError::new(ErrorCode::UnknownPath)
            .detail(format!("no file {path:?} at {repo}@{rname}"))
            .hint(crate::toolset::HINT_PATHS.with)
    })?;
    let content = ctx.file_content(&rf, &item)?;
    // One pass: count the lines, keep only the window's (at most `limit`
    // slices). Memory per call is the content plus the window, whatever
    // the content cap: a 16 MiB file of newlines is 16 M lines, and a
    // slice per line would be 256 MB (review LOW).
    let last = offset.saturating_sub(1).saturating_add(limit);
    let mut total = 0u64;
    let mut window: Vec<&[u8]> = Vec::with_capacity(limit.min(MAX_READ_LINES) as usize);
    for (n, l) in lanternfish_core::split_lines(&content) {
        total = n;
        if n >= offset && n <= last {
            window.push(l);
        }
    }
    if offset > total.max(1) {
        return Err(invalid_arg(format!(
            "offset {offset} is past the end ({total} lines)"
        )));
    }
    let b = ctx.budgets();
    let mut used = 0usize;
    let mut lines = Vec::new();
    // Per line: cut at the line byte budget, and shown not as its bytes.
    let mut marks: Vec<(bool, bool)> = Vec::new();
    let mut capped = false;
    let end = (offset - 1 + limit).min(total);
    for n in offset..=end {
        if n == 0 || n > total {
            break;
        }
        let raw = window[(n - offset) as usize];
        let (text, was) = cut(&String::from_utf8_lossy(raw), b.line_bytes);
        used += text.len() + 16;
        if used > b.response_bytes {
            capped = true;
            break;
        }
        marks.push((was, lanternfish_core::is_lossy(raw, &text)));
        lines.push((n, text));
    }
    // The window of the first `n` lines; `capped`: the size ended it.
    let window = |n: usize, capped: bool| {
        let shown_end = offset - 1 + n as u64;
        let w = FileWindow {
            repo: repo.to_string(),
            ref_name: rname.to_string(),
            path: path.to_string(),
            indexed_commit: ctx.indexed_commit(&rf).to_string(),
            size: content.len() as u64,
            total_lines: total,
            offset,
            lines: lines[..n].to_vec(),
            next_offset: (shown_end < total).then_some(shown_end + 1),
            cut_lines: marks[..n].iter().filter(|m| m.0).count() as u64,
            text_lossy: marks[..n].iter().any(|m| m.1),
        };
        Envelope::of(
            &ctx,
            !capped,
            if capped {
                cut_reason("response size cap: continue at next_offset, or lower limit")
            } else {
                None
            },
            Vec::new(),
            w,
        )
    };
    let mut n = lines.len();
    if let Some(asked) = page {
        // Lines are left to the next window until the page holds the rest
        // (at least one, so every window moves on).
        let (shown, _) = crate::tools::rows_that_fit(n, |m| {
            crate::page::fits(READ_FILE, asked, &window(m, capped || m < n))
        });
        if shown < n {
            (n, capped) = (shown, true);
        }
    }
    Ok(window(n, capped))
}

fn cut(s: &str, max: usize) -> (String, bool) {
    if s.len() <= max {
        return (s.to_string(), false);
    }
    let mut end = max;
    while !s.is_char_boundary(end) {
        end -= 1;
    }
    (s[..end].to_string(), true)
}

// ------------------------------------------------------------- list_tree

/// `list_tree` arguments.
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ListTreeArgs {
    /// Repo id.
    pub repo: String,
    /// Ref (absent: the default branch).
    #[serde(default, rename = "ref")]
    pub ref_name: Option<String>,
    /// Directory (absent or `""`: the root).
    #[serde(default)]
    pub path: Option<String>,
    /// Levels below `path` (default 1, at most [`MAX_TREE_DEPTH`]).
    #[serde(default)]
    pub depth: Option<u32>,
    /// Snapshot token.
    #[serde(default)]
    pub snapshot: Option<String>,
    /// `concise` or `detailed`.
    #[serde(default)]
    pub response_format: Option<Format>,
}

/// One `list_tree` entry.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct TreeRow {
    /// Path from the repo root.
    pub path: String,
    /// `path` is longer than any path a call can name, and cut there.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub path_cut: bool,
    /// `file`, `dir`, `symlink`, `submodule` or `other`.
    pub kind: &'static str,
    /// Blob size (files and symlinks).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub size: Option<u64>,
    /// Content-searchable (absent for directories).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub searchable: Option<bool>,
    /// Why not searchable.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<&'static str>,
}

impl TreeRow {
    fn of(i: &TreeItem) -> Self {
        let dir = i.kind == ItemKind::Dir;
        let (path, path_cut) = cut_path(&i.path);
        TreeRow {
            path,
            path_cut,
            kind: i.kind.as_str(),
            size: i.size,
            searchable: (!dir).then(|| i.verdict.reason().is_none()),
            reason: if dir { None } else { i.verdict.reason() },
        }
    }
}

/// A `list_tree` answer.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct TreeListingOut {
    /// Repo id.
    pub repo: String,
    /// Full ref name.
    #[serde(rename = "ref")]
    pub ref_name: String,
    /// The ref's pinned commit.
    pub indexed_commit: String,
    /// The directory listed.
    pub path: String,
    /// Entries, sorted by path bytewise.
    pub entries: Vec<TreeRow>,
    /// Entries of the same listing on the earlier pages: present on a
    /// page reached with a cursor only (lane `list-tree-cursor`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub before: Option<u64>,
    /// Pass as `cursor` for the next page; absent on the last page and
    /// wherever the cursor is not offered.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cursor: Option<String>,
}

/// The tool name (cursors are bound to it).
pub const LIST_TREE: &str = "list_tree";

/// How a `list_tree` call pages: the default arm's agent transports
/// (lane `list-tree-cursor`). Elsewhere no answer carries a cursor, and
/// `cursor` is not an argument at all.
#[derive(Debug, Clone, Default)]
pub struct TreePaging {
    /// The `cursor` argument: the previous page's `results.cursor`.
    pub cursor: Option<String>,
    /// The call's arguments when its text rendering is read (an agent
    /// transport): a page then also fits one page of the client whole
    /// ([`crate::page`]), so the next page starts after the last entry the
    /// text showed.
    pub text_args: Option<serde_json::Value>,
    /// The form of the answer the call asked for: the page fits it
    /// ([`crate::page`]).
    pub form: crate::tools::AnswerForm,
    /// The page is fitted and no cursor is offered (a live evaluation
    /// arm's agents): the listing is as [`list_tree`]'s, cut where the
    /// page is full, with [`TREE_CAP_HINT`].
    pub no_cursor: bool,
}

/// The truncation hint of a capped listing without a cursor (unchanged
/// on the evaluation arms).
pub const TREE_CAP_HINT: &str = "entry cap: list a deeper path, lower depth, or use glob";

/// The truncation hint of a capped page that has a cursor.
pub const TREE_CURSOR_HINT: &str = "entry cap: pass results.cursor as cursor for the next page, \
     or list a deeper path, lower depth, or use glob";

/// Bytes kept free in a page that may carry a cursor: `,"cursor":"lfc1.`
/// with 22 characters and `"`, and `,"before":` with 20 digits, with room
/// to spare.
const TREE_CURSOR_RESERVE: usize = 80;

/// Where a `list_tree` page resumes, stored under the lease (never sent):
/// the listing's commit and the last returned entry's path, names and hex
/// only (a lease's pin may move to a renumbered generation).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct TreeResume {
    commit: String,
    after: String,
}

/// The cursor's argument digest: `repo` and `ref` as given, the
/// canonical directory and the effective depth. `snapshot` and
/// `response_format` may change between pages.
fn tree_digest(a: &ListTreeArgs, dir: &str, depth: u32) -> [u8; 32] {
    let field = |h: &mut blake3::Hasher, b: &[u8]| {
        h.update(&(b.len() as u64).to_le_bytes());
        h.update(b);
    };
    let mut h = blake3::Hasher::new_derive_key("lanternfish-list-tree-cursor-v1");
    field(&mut h, a.repo.as_bytes());
    match a.ref_name.as_deref() {
        Some(r) => {
            field(&mut h, b"+");
            field(&mut h, r.as_bytes());
        }
        None => field(&mut h, b"-"),
    }
    field(&mut h, dir.as_bytes());
    field(&mut h, &depth.to_le_bytes());
    *h.finalize().as_bytes()
}

/// A stand-in of a cursor token's exact length, so the text cap sees the
/// bytes the real token will take.
fn cursor_placeholder() -> String {
    format!("{}{}", crate::lease::CURSOR_PREFIX, "A".repeat(22))
}

/// Run `list_tree` (no cursor: the evaluation arms and the web UI).
pub fn list_tree(
    core: &Core,
    p: &Principal,
    a: &ListTreeArgs,
) -> Result<Envelope<TreeListingOut>, ToolError> {
    list_tree_paged(core, p, a, None)
}

/// Run `list_tree`; `paging` where the cursor is offered.
///
/// A listing is one directory of one ref's pinned tree, whose entries are
/// sorted by path bytewise; a page after a cursor lists the entries after
/// the cursor's last path, so pages concatenate to the one uncut listing.
/// Every page resolves `repo` and `ref` again through the caller's view
/// recomputed on the pinned snapshot, so a revocation answers exactly as
/// a fresh call does. Nothing but [`TreeResume`] is stored.
pub fn list_tree_paged(
    core: &Core,
    p: &Principal,
    a: &ListTreeArgs,
    paging: Option<&TreePaging>,
) -> Result<Envelope<TreeListingOut>, ToolError> {
    let dir = canon::dir_path(a.path.as_deref().unwrap_or(""))?;
    let depth = a.depth.unwrap_or(1);
    if depth == 0 || depth > MAX_TREE_DEPTH {
        return Err(invalid_arg(format!("depth must be 1..={MAX_TREE_DEPTH}")));
    }
    let digest = tree_digest(a, dir, depth);
    // Where the cursor is offered.
    let cursors = paging.is_some_and(|pg| !pg.no_cursor);
    let (ctx, resume) = match paging.and_then(|pg| pg.cursor.as_deref()) {
        // Unknown, garbage, foreign, evicted and expired cursors are one
        // `snapshot_expired` (lease.rs); another call's live cursor is
        // `invalid_argument`, reachable by its owner only.
        Some(cur) => {
            let (ctx, r) = core.begin_cursor(p, cur, LIST_TREE, &digest, a.snapshot.as_deref())?;
            let r: TreeResume = serde_json::from_str(&r).map_err(|_| ToolError::internal())?;
            (ctx, Some(r))
        }
        None => (core.begin(p, a.snapshot.as_deref())?, None),
    };
    let (_, rf) = resolve(&ctx, &a.repo, a.ref_name.as_deref())?;
    let listing = ctx.listing(&rf)?;
    let listed = listing.is_some();
    let tree = listing.unwrap_or_default();
    let (repo, rname) = ctx.ref_name(&rf);
    let commit = ctx.indexed_commit(&rf).to_string();
    if let Some(r) = &resume
        && r.commit != commit
    {
        // Equal view generations pin equal commits (design §7.3), so only
        // the cursor's owner could reach this, after their view changed.
        return Err(
            invalid_arg("the listed ref is no longer at the cursor's commit")
                .hint("repeat without cursor"),
        );
    }
    if !dir.is_empty() {
        let found = if listed {
            tree.get(dir).cloned()
        } else {
            ctx.item(&rf, dir)?
        };
        match found {
            None => {
                return Err(ToolError::new(ErrorCode::UnknownPath)
                    .detail(format!("no directory {dir:?} at {repo}@{rname}"))
                    .hint("list_tree with a parent path, or glob"));
            }
            Some(i) if i.kind != ItemKind::Dir => {
                return Err(ToolError::new(ErrorCode::NotADirectory)
                    .detail(format!("{dir:?} is a {}", i.kind.as_str()))
                    .hint("use read_file"));
            }
            Some(_) => {}
        }
    }
    let prefix = if dir.is_empty() {
        String::new()
    } else {
        format!("{dir}/")
    };
    let within = |rest: &[u8]| rest.iter().filter(|&&b| b == b'/').count() < depth as usize;
    let b = ctx.budgets();
    // A page that may carry a cursor keeps its bytes free and always
    // holds one entry (progress), as the nav and search cursors do.
    let reserve = if cursors { TREE_CURSOR_RESERVE } else { 0 };
    let mut used = 0usize;
    let mut entries = Vec::new();
    // The whole path of each entry, for the cursor.
    let mut whole: Vec<&str> = Vec::new();
    let mut before = 0u64;
    let mut capped = false;
    for i in &tree.items {
        let Some(rest) = i.path.strip_prefix(prefix.as_str()) else {
            continue;
        };
        if !within(rest.as_bytes()) {
            continue;
        }
        // Items are sorted by path bytewise (`trees.rs`): the earlier
        // pages' entries are exactly those at or before the cursor's path.
        if resume
            .as_ref()
            .is_some_and(|r| i.path.as_bytes() <= r.after.as_bytes())
        {
            before += 1;
            continue;
        }
        let row = TreeRow::of(i);
        used += row_bytes(&row);
        let over = used + reserve > b.response_bytes && !(cursors && entries.is_empty());
        if entries.len() >= MAX_LIST_ENTRIES || over {
            capped = true;
            break;
        }
        entries.push(row);
        whole.push(&i.path);
    }
    let non_utf8 = tree
        .non_utf8
        .iter()
        .filter(|raw| raw.strip_prefix(prefix.as_bytes()).is_some_and(&within))
        .count() as u64;
    let mut skipped = Vec::new();
    if non_utf8 > 0 {
        // On every page: the listing as a whole cannot name them.
        skipped.push(non_utf8_skip(&ctx, &rf, non_utf8, "path"));
    }
    if !listed {
        skipped.push(ctx.not_listed_skip(&rf, "path"));
    }
    let mut out = TreeListingOut {
        repo: repo.to_string(),
        ref_name: rname.to_string(),
        indexed_commit: commit.clone(),
        path: dir.to_string(),
        entries,
        before: resume.as_ref().map(|_| before),
        cursor: None,
    };
    let envelope = |out: TreeListingOut, capped: bool, hint: &str| {
        let mut skipped = skipped.clone();
        let paths_cut = out.entries.iter().filter(|e| e.path_cut).count() as u64;
        if paths_cut > 0 {
            let at = SkipScope {
                repo: Some(out.repo.clone()),
                ref_name: Some(out.ref_name.clone()),
            };
            skipped.push(long_paths_skip(at, paths_cut));
        }
        Envelope::of(
            &ctx,
            !capped && listed && non_utf8 + paths_cut == 0,
            if capped { cut_reason(hint) } else { None },
            skipped,
            out,
        )
    };
    let Some(pg) = paging else {
        return Ok(envelope(out, capped, TREE_CAP_HINT));
    };
    let page_hint = if cursors {
        TREE_CURSOR_HINT
    } else {
        TREE_CAP_HINT
    };
    // On an agent transport a page also fits one page whole
    // ([`crate::page`]): trailing entries are dropped (`cap`) until the
    // answer, with the cursor's bytes, fits, so the next page starts after
    // the last entry the agent read.
    if let Some(args) = &pg.text_args {
        // The most entries that fit, at least one.
        let (shown, _) = crate::tools::rows_that_fit(out.entries.len(), |n| {
            let mut page = out.clone();
            page.entries.truncate(n);
            let capped = capped || n < out.entries.len();
            page.cursor = (cursors && capped && n > 0).then(cursor_placeholder);
            crate::page::fits(
                LIST_TREE,
                (args, pg.form),
                &envelope(page, capped, page_hint),
            )
        });
        if shown < out.entries.len() {
            out.entries.truncate(shown);
            capped = true;
        }
    }
    if cursors
        && capped
        && let Some(last) = out.entries.len().checked_sub(1)
    {
        let r = TreeResume {
            commit,
            after: whole[last].to_string(),
        };
        let r = serde_json::to_string(&r).map_err(|_| ToolError::internal())?;
        out.cursor = Some(core.put_cursor(p, &ctx, LIST_TREE, digest, r)?);
    }
    let hint = if out.cursor.is_some() {
        TREE_CURSOR_HINT
    } else {
        TREE_CAP_HINT
    };
    Ok(envelope(out, capped, hint))
}

// ------------------------------------------------------------------ glob

/// `glob`'s scope: repos only (the pattern is the path predicate).
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GlobScope {
    /// Repo ids; absent = every visible repo.
    #[serde(default)]
    pub repos: Option<Vec<String>>,
}

/// `glob` arguments.
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GlobArgs {
    /// A path glob (§4.4) over the full path.
    pub pattern: String,
    /// Repos.
    #[serde(default)]
    pub scope: Option<GlobScope>,
    /// Refs and ref globs (as `search_code`; absent: default branches).
    #[serde(default)]
    pub refs: Option<Vec<String>>,
    /// Most rows (default [`GLOB_DEFAULT_K`], at most [`MAX_K`]).
    #[serde(default)]
    pub k: Option<usize>,
    /// Snapshot token.
    #[serde(default)]
    pub snapshot: Option<String>,
    /// `concise` or `detailed`.
    #[serde(default)]
    pub response_format: Option<Format>,
}

/// One `glob` match (files, symlinks and submodules; never directories).
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct GlobRow {
    /// Repo id.
    pub repo: String,
    /// Full ref name.
    #[serde(rename = "ref")]
    pub ref_name: String,
    /// Path.
    pub path: String,
    /// `path` is longer than any path a call can name, and cut there.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub path_cut: bool,
    /// The ref's pinned commit.
    pub indexed_commit: String,
    /// `file`, `symlink`, `submodule` or `other`.
    pub kind: &'static str,
    /// Content-searchable.
    pub searchable: bool,
    /// Why not searchable.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<&'static str>,
}

/// Run `glob`. Rows are sorted canonically by `(repo, ref, path)`; `k`
/// cuts that order (`k_limit`, exact).
pub fn glob(
    core: &Core,
    p: &Principal,
    a: &GlobArgs,
    cancel: &CancelToken,
) -> Result<Envelope<Vec<GlobRow>>, ToolError> {
    glob_paged(core, p, a, cancel, None, None)
}

/// The truncation hint of a `glob` answer that one page does not hold
/// ([`crate::page`]).
pub const GLOB_PAGE_HINT: &str = "response size cap: narrow the pattern or scope.repos, or lower k";

/// [`GLOB_PAGE_HINT`] of an answer that `k` cut too: no other `k` shows
/// more.
pub const GLOB_PAGE_K_HINT: &str = "response size cap: narrow the pattern or scope.repos";

/// The truncation hint of a `glob` page that `k` cut and that has a cursor.
pub const GLOB_K_CURSOR_HINT: &str =
    "more paths matched: pass cursor for the next page, or raise k, or narrow the pattern";

/// The truncation hint of a `glob` page that a size limit cut and that has
/// a cursor.
pub const GLOB_CAP_CURSOR_HINT: &str =
    "response size cap: pass cursor for the next page, or narrow the pattern or scope.repos";

/// The truncation hint of a `glob` page with a cursor where a budget also
/// left refs unlisted: the cursor reaches the paths found, and no others.
pub const GLOB_BUDGET_CURSOR_HINT: &str = "pass cursor for the rest of the paths found; see \
     skipped[] for the refs not listed, and narrow scope.repos or refs for those";

/// The truncation hint of a `glob` answer that the listing budget stopped
/// and that has no cursor, where other pages have one.
pub const GLOB_BUDGET_LAST_HINT: &str = "no cursor: every path found is shown; for the refs \
     skipped[] lists as not listed, call again with scope.repos or refs naming those";

/// [`GLOB_BUDGET_LAST_HINT`] of an answer that the time budget stopped: a
/// repeat finds the trees it listed ready, and gets further.
pub const GLOB_TIME_LAST_HINT: &str = "no cursor: the time budget stopped the listing; for the \
     refs skipped[] lists as not listed, repeat this call with the same arguments, or name fewer \
     in scope.repos or refs";

/// Why a ref was not listed, where the time of the call ended.
const TIME_BUDGET: &str = "time budget";

/// How a `glob` call pages: the lean arm's agents. Elsewhere no answer
/// carries a cursor, and `cursor` is not an argument at all.
#[derive(Debug, Clone, Default)]
pub(crate) struct GlobPaging {
    /// The `cursor` argument: the previous page's `cursor`.
    pub cursor: Option<String>,
    /// The envelope says how many repositories the call is over
    /// ([`Envelope::scope_repos`]).
    pub count_scope: bool,
}

/// Where a `glob` page resumes, stored under the lease (never sent): the
/// last returned row by names, its path whole where the row shows it cut.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct GlobResume {
    repo: String,
    #[serde(rename = "ref")]
    ref_name: String,
    path: String,
}

/// The cursor's argument digest: the pattern, `scope.repos` and `refs` as
/// given. `k`, `snapshot` and `response_format` may change between pages.
fn glob_digest(a: &GlobArgs, repos: Option<&[String]>) -> [u8; 32] {
    fn field(h: &mut blake3::Hasher, b: &[u8]) {
        h.update(&(b.len() as u64).to_le_bytes());
        h.update(b);
    }
    let mut h = blake3::Hasher::new_derive_key("lanternfish-glob-cursor-v1");
    field(&mut h, a.pattern.as_bytes());
    for list in [repos, a.refs.as_deref()] {
        match list {
            Some(list) => {
                field(&mut h, b"+");
                field(&mut h, &(list.len() as u64).to_le_bytes());
                list.iter().for_each(|x| field(&mut h, x.as_bytes()));
            }
            None => field(&mut h, b"-"),
        }
    }
    *h.finalize().as_bytes()
}

/// [`glob`]; with `page` (what an agent's call asked) trailing rows are
/// left out until the answer fits one page ([`crate::page`]), as the
/// response size cap leaves them out; with `paging` a page that leaves out
/// rows it found carries a cursor.
///
/// A page after a cursor lists the same refs again, on the cursor's pinned
/// snapshot and through the caller's view as it is now, and leaves out the
/// rows at or before the cursor's in the answer's one order `(repo, ref,
/// path)`. So the pages hold every row once, and a ref that a budget left
/// unlisted is in `skipped[]` of each page it was not listed for.
pub(crate) fn glob_paged(
    core: &Core,
    p: &Principal,
    a: &GlobArgs,
    cancel: &CancelToken,
    page: Option<Asked<'_>>,
    paging: Option<&GlobPaging>,
) -> Result<Envelope<Vec<GlobRow>>, ToolError> {
    let repos = a.scope.as_ref().and_then(|s| s.repos.as_deref());
    crate::search_code::check_lists(repos, a.refs.as_deref())?;
    let g = canon::path_glob(&a.pattern)?;
    let k = a.k.unwrap_or(GLOB_DEFAULT_K);
    if k == 0 || k > MAX_K {
        return Err(invalid_arg(format!("k must be 1..={MAX_K}")));
    }
    let digest = glob_digest(a, repos);
    let (ctx, resume) = match paging.and_then(|pg| pg.cursor.as_deref()) {
        // The refusals are `list_tree`'s (lease.rs).
        Some(cur) => {
            let (ctx, r) = core.begin_cursor(p, cur, GLOB, &digest, a.snapshot.as_deref())?;
            let r: GlobResume = serde_json::from_str(&r).map_err(|_| ToolError::internal())?;
            (ctx, Some(r))
        }
        None => (core.begin(p, a.snapshot.as_deref())?, None),
    };
    let cursors = paging.is_some();
    let scope = ctx.scope_where(repos, a.refs.as_deref(), &|_| true)?;
    // Now: the answer's own names join the set later.
    let scope_repos = paging
        .filter(|pg| pg.count_scope)
        .map(|_| ctx.scope_repos());
    // The rows of the earlier pages, under the caller's view as it is now.
    let mut before = 0u64;
    let mut rows: Vec<GlobRow> = Vec::new();
    // The first `k` rows in canonical order, and one more to tell that
    // there are more.
    let keep_first = |rows: &mut Vec<GlobRow>| {
        rows.sort_by(|x, y| {
            (x.repo.as_bytes(), x.ref_name.as_bytes(), x.path.as_bytes()).cmp(&(
                y.repo.as_bytes(),
                y.ref_name.as_bytes(),
                y.path.as_bytes(),
            ))
        });
        rows.truncate(k + 1);
    };
    let mut skipped = scope.skipped.clone();
    let mut short = false;
    // Everything here is over visible refs. The listing budget is charged
    // per distinct tree, refs in canonical order, as `search_code` does.
    let mut refs: Vec<&RefHandle> = scope.refs().iter().collect();
    refs.sort_by(|a, b| ctx.ref_name(a).cmp(&ctx.ref_name(b)));
    let b = ctx.budgets();
    // The first listing of a tree is slow, so a call over many refs gets
    // more than the interactive time; but half of the batch time, for one
    // more listing (up to a minute) can start just before the end, and the
    // answer has to come before the request times out.
    let _clock = ClockRun::start(cancel, b.wall(Class::Batch).map(|w| w / 2));
    let mut charged = 0u64;
    let mut trees = HashSet::new();
    // Why the remaining refs are not looked at.
    let mut cut: Option<&'static str> = None;
    for rf in refs {
        if cut.is_none() {
            match cancel.check() {
                Some(Stop::Cancelled) => return Err(ToolError::new(ErrorCode::Cancelled)),
                Some(Stop::Deadline) => cut = Some(TIME_BUDGET),
                None => {}
            }
        }
        let (repo, rname) = ctx.ref_name(rf);
        let not_looked_at = |why: &str| {
            Skipped::new(
                "budget",
                SkipScope {
                    repo: Some(repo.to_string()),
                    ref_name: Some(rname.to_string()),
                },
                "scope",
                format!("this ref was not listed ({why}); narrow scope.repos or refs"),
            )
        };
        if let Some(why) = cut {
            skipped.push(not_looked_at(why));
            continue;
        }
        let Some(tree) = ctx.listing(rf)? else {
            short = true;
            skipped.push(ctx.not_listed_skip(rf, "scope"));
            continue;
        };
        if trees.insert(ctx.tree_key(rf)?) {
            charged = charged.saturating_add(tree.items.len() as u64);
        }
        if charged > b.listing_entries {
            cut = Some("listing budget");
            skipped.push(not_looked_at("listing budget"));
            continue;
        }
        // Is a path of this ref on an earlier page?
        let seen = |path: &str| {
            resume.as_ref().is_some_and(|r| {
                (repo.as_bytes(), rname.as_bytes(), path.as_bytes())
                    <= (r.repo.as_bytes(), r.ref_name.as_bytes(), r.path.as_bytes())
            })
        };
        for i in &tree.items {
            if i.kind != ItemKind::Dir && g.matches(&i.path) {
                if seen(&i.path) {
                    before += 1;
                    continue;
                }
                rows.push(GlobRow {
                    repo: repo.to_string(),
                    ref_name: rname.to_string(),
                    path: i.path.clone(),
                    path_cut: false,
                    indexed_commit: ctx.indexed_commit(rf).to_string(),
                    kind: i.kind.as_str(),
                    searchable: i.verdict.reason().is_none(),
                    reason: i.verdict.reason(),
                });
                // Never every match at once: a tree can have millions.
                if rows.len() >= 2 * MAX_K {
                    keep_first(&mut rows);
                }
            }
        }
        let non_utf8 = tree
            .non_utf8
            .iter()
            .filter(|raw| g.may_match_raw(raw))
            .count() as u64;
        if non_utf8 > 0 {
            short = true;
            skipped.push(non_utf8_skip(&ctx, rf, non_utf8, "pattern"));
        }
    }
    keep_first(&mut rows);
    let mut truncation = cut.map(|why| TruncationReason {
        also: Vec::new(),
        kind: Truncation::Budget,
        hint: Some(
            match (cursors, why) {
                (false, _) => "see skipped[] for the refs not listed; narrow scope.repos or refs",
                (true, TIME_BUDGET) => GLOB_TIME_LAST_HINT,
                (true, _) => GLOB_BUDGET_LAST_HINT,
            }
            .into(),
        ),
    });
    let k_cut = rows.len() > k;
    if k_cut {
        rows.truncate(k);
        truncation = Some(match truncation {
            Some(t) => t.and(Truncation::KLimit, true),
            None => TruncationReason::new(
                Truncation::KLimit,
                "more paths matched: raise k, or narrow the pattern",
            ),
        });
    }
    // A frozen set's answers stay as they were.
    let query_note = match core.toolset().arm().is_frozen() {
        true => None,
        false => crate::meta::query_note(&a.pattern),
    };
    let mut used = crate::meta::note_bytes(query_note);
    let mut keep = rows.len();
    // The whole path of each row that shows it cut, for the cursor.
    let mut whole: HashMap<usize, String> = HashMap::new();
    // As in `list_tree`: room for the cursor, and never a page without a
    // row.
    let reserve = if cursors { TREE_CURSOR_RESERVE } else { 0 };
    for (n, r) in rows.iter_mut().enumerate() {
        let (path, path_cut) = cut_path(&r.path);
        let was = std::mem::replace(&mut r.path, path);
        r.path_cut = path_cut;
        used += row_bytes(r);
        if used + reserve > b.response_bytes && !(cursors && n == 0) {
            keep = n;
            break;
        }
        if path_cut {
            whole.insert(n, was);
        }
    }
    let size_cut = keep < rows.len();
    if keep < rows.len() {
        rows.truncate(keep);
        // With both cuts no other `k` shows more. A frozen arm keeps its
        // hint, as it keeps naming one cut.
        let hint = if k_cut && ctx.names_every_cut() {
            "response size cap: narrow the pattern"
        } else {
            "response size cap: lower k or narrow the pattern"
        };
        truncation = cut_reason(hint).map(|t| {
            t.and(Truncation::KLimit, k_cut)
                .and(Truncation::Budget, cut.is_some())
        });
    }
    // The answer of the first `n` rows.
    let answer = |n: usize| {
        let mut truncation = truncation.clone();
        // Rows were found that this page does not hold.
        let more = cursors && n > 0 && (k_cut || size_cut || n < rows.len());
        if more {
            // The cursor reaches them all: where a size ends the page, the
            // rows after `k` too, so `k` is not named.
            let sized = size_cut || n < rows.len();
            let hint = match (cut.is_some(), sized) {
                (true, _) => GLOB_BUDGET_CURSOR_HINT,
                (false, true) => GLOB_CAP_CURSOR_HINT,
                (false, false) => GLOB_K_CURSOR_HINT,
            };
            truncation = Some(match (sized, cut.is_some()) {
                (true, budget) => {
                    TruncationReason::new(Truncation::Cap, hint).and(Truncation::Budget, budget)
                }
                (false, true) => {
                    TruncationReason::new(Truncation::Budget, hint).and(Truncation::KLimit, true)
                }
                (false, false) => TruncationReason::new(Truncation::KLimit, hint),
            });
        } else if n < rows.len() {
            let hint = if k_cut {
                GLOB_PAGE_K_HINT
            } else {
                GLOB_PAGE_HINT
            };
            truncation = cut_reason(hint).map(|t| {
                t.and(Truncation::KLimit, k_cut)
                    .and(Truncation::Budget, cut.is_some())
            });
        }
        let (mut skipped, mut short) = (skipped.clone(), short);
        for r in rows[..n].iter().filter(|r| r.path_cut) {
            let at = SkipScope {
                repo: Some(r.repo.clone()),
                ref_name: Some(r.ref_name.clone()),
            };
            skipped.push(long_paths_skip(at, 1));
            short = true;
        }
        let complete = truncation.is_none() && !short;
        let mut env = Envelope::of(&ctx, complete, truncation, skipped, rows[..n].to_vec());
        env.absence(n == 0 && before == 0);
        env.query_note = query_note;
        env.scope_repos = scope_repos;
        env.before = resume.as_ref().map(|_| before);
        // Its bytes, until the page is known.
        env.cursor = more.then(cursor_placeholder);
        env
    };
    // Every row is of a ref in the call's scope, so a page of fewer rows
    // is over nothing the whole answer is not.
    let n = match page {
        Some(asked) => {
            crate::tools::rows_that_fit(rows.len(), |n| crate::page::fits(GLOB, asked, &answer(n)))
                .0
        }
        None => rows.len(),
    };
    let mut env = answer(n);
    if env.cursor.is_some()
        && let Some(last) = n.checked_sub(1)
    {
        let row = &rows[last];
        let r = GlobResume {
            repo: row.repo.clone(),
            ref_name: row.ref_name.clone(),
            path: whole.remove(&last).unwrap_or_else(|| row.path.clone()),
        };
        let r = serde_json::to_string(&r).map_err(|_| ToolError::internal())?;
        env.cursor = Some(core.put_cursor(p, &ctx, GLOB, digest, r)?);
    }
    Ok(env)
}

// ------------------------------------------------------------- list_refs

/// `list_refs`' `kind`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RefKind {
    /// `refs/heads/*`.
    Branch,
    /// `refs/tags/*`.
    Tag,
}

/// `list_refs` arguments.
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ListRefsArgs {
    /// Repo id.
    pub repo: String,
    /// Branches or tags only.
    #[serde(default)]
    pub kind: Option<RefKind>,
    /// A ref glob over full names (`refs/heads/release/*`; `!` excludes).
    #[serde(default)]
    pub glob: Option<String>,
    /// Only refs whose pinned tip contains this commit (full hex).
    #[serde(default)]
    pub contains_commit: Option<String>,
    /// Snapshot token.
    #[serde(default)]
    pub snapshot: Option<String>,
    /// `concise` or `detailed`.
    #[serde(default)]
    pub response_format: Option<Format>,
}

/// One visible ref.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct RefRow {
    /// Full name.
    pub name: String,
    /// `branch` or `tag`.
    pub kind: &'static str,
    /// The pinned commit.
    pub commit: String,
    /// The repo's default branch (false on every ref when the default is
    /// not visible).
    pub is_default: bool,
    /// Indexed in this snapshot (every listed ref is, today).
    pub indexed: bool,
}

/// A `list_refs` answer.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct RefsOut {
    /// Repo id.
    pub repo: String,
    /// The commit filter, echoed (canonical form).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub contains_commit: Option<String>,
    /// Refs by name.
    pub refs: Vec<RefRow>,
}

/// Run `list_refs`. `contains_commit` checks reachability from each
/// visible tip of this repo on the mirror; an absent commit, a commit
/// reachable only from invisible refs and an unrelated commit all give the
/// same empty list.
pub fn list_refs(
    core: &Core,
    p: &Principal,
    a: &ListRefsArgs,
    cancel: &CancelToken,
) -> Result<Envelope<RefsOut>, ToolError> {
    list_refs_fitted(core, p, a, cancel, None)
}

/// [`list_refs`]; with `page` (what an agent's call asked) trailing refs
/// are left out until the answer fits one page ([`crate::page`]), as the
/// entry cap leaves them out.
pub(crate) fn list_refs_fitted(
    core: &Core,
    p: &Principal,
    a: &ListRefsArgs,
    cancel: &CancelToken,
    page: Option<Asked<'_>>,
) -> Result<Envelope<RefsOut>, ToolError> {
    let glob = a.glob.as_deref().map(canon::ref_glob).transpose()?;
    let commit = a
        .contains_commit
        .as_deref()
        .map(canon::commit_id)
        .transpose()?;
    let ctx = core.begin(p, a.snapshot.as_deref())?;
    let repo = ctx.resolve_repo(&a.repo)?;
    let kind_ok = |name: &str| match a.kind {
        None => true,
        Some(RefKind::Branch) => name.starts_with("refs/heads/"),
        Some(RefKind::Tag) => name.starts_with("refs/tags/"),
    };
    // TM-G10: visible refs of this repo that are synced but not served
    // yet, under the same kind and glob filters (with `contains_commit`
    // too: their commits are not known to the served generation).
    let mut pending = ctx.pending_skips(&repo, &|name| {
        kind_ok(name) && glob.as_ref().is_none_or(|g| g.matches(name) != g.negated)
    });
    // R117: branches and tags whose names cannot be stored are never
    // listed; their count is (whatever the filters: their names are not
    // known to match or not).
    pending.extend(ctx.unnameable_skip(&repo));
    if let Some(c) = &commit
        && c.len() != ctx.oid_len(&repo)
    {
        return Err(ToolError::new(ErrorCode::InvalidCommit).detail(format!(
            "this repo's commit ids are {} hex characters",
            ctx.oid_len(&repo)
        )));
    }
    let mut refs: Vec<RefHandle> = ctx
        .visible_refs(&repo)
        .into_iter()
        .filter(|h| {
            let name = ctx.ref_name(h).1;
            kind_ok(name) && glob.as_ref().is_none_or(|g| g.matches(name) != g.negated)
        })
        .collect();
    // Refs of which it is not known whether they contain the commit.
    let mut open = 0u64;
    if let Some(c) = &commit {
        if cancel.check().is_some() {
            return Err(ToolError::new(ErrorCode::Cancelled));
        }
        let keep = ctx.refs_containing(&refs, c, cancel)?;
        if cancel.check() == Some(crate::admission::Stop::Cancelled) {
            return Err(ToolError::new(ErrorCode::Cancelled));
        }
        open = keep.iter().filter(|k| k.is_none()).count() as u64;
        refs = refs
            .into_iter()
            .zip(keep)
            .filter_map(|(h, k)| (k == Some(true)).then_some(h))
            .collect();
    }
    let b = ctx.budgets();
    let mut used = 0usize;
    let mut rows = Vec::new();
    let mut capped = false;
    for h in &refs {
        let name = ctx.ref_name(h).1;
        let row = RefRow {
            name: name.to_string(),
            kind: if name.starts_with("refs/tags/") {
                "tag"
            } else {
                "branch"
            },
            commit: ctx.indexed_commit(h).to_string(),
            is_default: ctx.is_default(h),
            indexed: true,
        };
        used += row_bytes(&row);
        if rows.len() >= MAX_LIST_ENTRIES || used > b.response_bytes {
            capped = true;
            break;
        }
        // D37: a listed row is a ref this answer is over.
        ctx.note_ref(h);
        rows.push(row);
    }
    if open > 0 {
        let at = SkipScope {
            repo: Some(ctx.repo_name(&repo).to_string()),
            ref_name: None,
        };
        let hint = "the history of these refs is too long to walk in one call: whether they \
                    contain the commit is not known; pass glob or kind"
            .to_string();
        pending.push(Skipped {
            count: Some(open),
            ..Skipped::new("budget", at, "contains_commit", hint)
        });
    }
    // R121 (review M2): a filtered listing that lists nothing is an
    // absence ("no branch holds this commit", "no tag"); an unnameable
    // ref may be the one, so the `refs_unnameable` entry makes it short.
    let filtered = commit.is_some() || a.kind.is_some() || glob.is_some();
    // The answer of the first `n` refs; `capped`: more passed the filters.
    let answer = |n: usize, capped: bool| {
        let out = RefsOut {
            repo: ctx.repo_name(&repo).to_string(),
            contains_commit: commit.clone(),
            refs: rows[..n].to_vec(),
        };
        let mut env = Envelope::of(
            &ctx,
            !capped && open == 0,
            if capped {
                cut_reason("entry cap: pass kind or glob")
            } else {
                None
            },
            pending.clone(),
            out,
        );
        env.absence(filtered && n == 0);
        env
    };
    let mut n = rows.len();
    if let Some(asked) = page {
        // Measured with every row's ref noted: a page of fewer refs
        // discloses no more than that, so it fits too.
        let (shown, _) = crate::tools::rows_that_fit(n, |m| {
            crate::page::fits(LIST_REFS, asked, &answer(m, capped || m < n))
        });
        if shown < n {
            (n, capped) = (shown, true);
            // D37: the answer is over the refs it lists, and no others.
            ctx.forget_scope(ctx.repo_name(&repo));
            for h in &refs[..n] {
                ctx.note_ref(h);
            }
        }
    }
    Ok(answer(n, capped))
}
