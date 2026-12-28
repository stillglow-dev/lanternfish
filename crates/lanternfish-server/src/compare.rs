//! `compare_revisions` (design §17.5, S14): the files changed between two
//! revisions of one repo, from a hardened `git diff-tree` of the two root
//! trees on the mirror ([`crate::diff`]), in pages bound to the snapshot
//! lease.
//!
//! ```json
//! {"repo": "fixtures/alpha", "base": "v1.0", "head": "main"}
//! {"repo": "fixtures/alpha", "base": "<40 hex>", "head": "main", "path_glob": "src/**", "patch": true, "k": 50}
//! ```
//!
//! - **Revisions.** `base` and `head` are each a ref (§4.2) or a full
//!   commit id (§4.3). A commit is usable only when it is a visible tip or
//!   reachable from one of **this** repo; anything else (absent, a tag,
//!   tree or blob id, a commit only hidden refs or a fork's shared objects
//!   hold) is the same `unknown_commit`.
//! - **Rows** are every change, path-only files included: `{path, status,
//!   kind, old_mode, new_mode, old_blob, new_blob}`; never dropped.
//!   Non-UTF-8 paths cannot be named: they are counted in a
//!   `non_utf8_path` skip, and the answer says `complete: false`.
//! - **`patch: true`** adds a unified diff (3 context lines, at most
//!   [`PATCH_MAX_LINES`] lines, `cut_lines`) computed in process
//!   ([`crate::patch`]) from the two blobs. A side that is not
//!   content-searchable under the snapshot's `SkipRules` (binary, too large,
//!   symlink, submodule, ...) gets `patch: null` with `reason`, counted in a
//!   path-only `skipped[]` entry. Sizes are read before contents, so an
//!   oversized blob is never read.
//! - **Paging.** At most `k` rows per page, in bytewise path order (git's
//!   recursive tree order). A page that is not the last carries
//!   `results.cursor` (an `lfc1.` token under the lease, §17.1) and
//!   `complete: false` with `k_limit`, `budget` (the batch verification
//!   budget, charged in blob bytes read) or `cap` (response bytes). The
//!   cursor resumes **after the last path returned**. Every page resolves
//!   `base` and `head` again against the current view on the pinned
//!   snapshot, so a revocation applies mid-pagination. A page always holds
//!   at least one row (a first row over the budget or the response cap
//!   loses its patch, with reason `budget`, never its place).
//!
//! Every syntax check runs before the lease, so it is the same answer for
//! every principal.

use serde::{Deserialize, Serialize};

use crate::admission::{CancelToken, Class, ClockRun, Stop};
use crate::canon;
use crate::core::{Core, Ctx, RevDiff, Revision, looks_like_commit};
use crate::diff::{DiffEntry, MAX_DIFF_ENTRIES};
use crate::error::{ErrorCode, ToolError};
use crate::meta::{Envelope, SkipScope, Skipped, Truncation, TruncationReason};
use crate::patch;
use crate::principal::Principal;
use crate::search_code::{Format, MAX_K, cut_path, long_paths_skip};
use lanternfish_core::EntryMode;

/// The tool name (cursors are bound to it).
pub const TOOL: &str = "compare_revisions";
/// `k` when absent [T].
pub const COMPARE_DEFAULT_K: usize = 200;
/// Most lines of one patch [T].
pub const PATCH_MAX_LINES: usize = 400;
/// Context lines around each change.
pub const PATCH_CONTEXT: usize = 3;
/// Most lines (old and new together) one patch is computed over [T]. The
/// diff holds a slice per line and an op per line, so this bounds a row's
/// memory at about 20 MiB besides the two blobs, whatever the content cap
/// (review LOW: a 16 MiB file of newlines is 16 M lines). Past it the patch
/// is `null` with reason `budget`, disclosed in `skipped[]`.
pub const PATCH_MAX_INPUT_LINES: usize = 1 << 19;

/// `compare_revisions` arguments.
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CompareArgs {
    /// Repo id.
    pub repo: String,
    /// Ref or full commit id.
    pub base: String,
    /// Ref or full commit id.
    pub head: String,
    /// Only paths matching this glob (§4.4).
    #[serde(default)]
    pub path_glob: Option<String>,
    /// Exact repository-relative path selected on the web compare page.
    /// Set by the UI transport after decoding its own arguments.
    #[serde(skip)]
    pub literal_path: Option<String>,
    /// Add a unified diff per text file.
    #[serde(default)]
    pub patch: bool,
    /// Rows per page (default [`COMPARE_DEFAULT_K`]).
    #[serde(default)]
    pub k: Option<usize>,
    /// The `cursor` of the previous page.
    #[serde(default)]
    pub cursor: Option<String>,
    /// Snapshot token.
    #[serde(default)]
    pub snapshot: Option<String>,
    /// `concise` or `detailed`.
    #[serde(default)]
    pub response_format: Option<Format>,
    /// The base is the empty tree, not `base` (which must then be empty):
    /// a root commit against nothing (design history §3.1, S4's
    /// `read_commit`). Never deserialized, so no tool argument can name
    /// the empty tree and every arm's schema is unchanged; set only by the
    /// server's own callers.
    #[serde(skip)]
    pub base_empty_tree: bool,
}

/// One side's revision, as resolved.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct RevOut {
    /// The commit.
    pub commit: String,
    /// The full ref name, when the argument was a ref.
    #[serde(rename = "ref", skip_serializing_if = "Option::is_none")]
    pub ref_name: Option<String>,
}

fn is_zero(n: &u64) -> bool {
    *n == 0
}

/// One changed path.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ChangeRow {
    /// Path.
    pub path: String,
    /// `path` is longer than any path a call can name, and cut there.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub path_cut: bool,
    /// `A`, `D`, `M` or `T` (type change).
    pub status: &'static str,
    /// What the path is on the head side (the base side for `D`): `file`,
    /// `symlink`, `submodule` or `other`.
    pub kind: &'static str,
    /// Base mode (octal), `null` for `A`.
    pub old_mode: Option<String>,
    /// Head mode (octal), `null` for `D`.
    pub new_mode: Option<String>,
    /// Base object id, `null` for `A`.
    pub old_blob: Option<String>,
    /// Head object id, `null` for `D`.
    pub new_blob: Option<String>,
    /// With `patch: true`: the unified diff, or `null` (see `reason`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub patch: Option<Option<String>>,
    /// Why `patch` is `null`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<&'static str>,
    /// Patch lines left out past [`PATCH_MAX_LINES`].
    #[serde(skip_serializing_if = "is_zero")]
    pub cut_lines: u64,
    /// Patch lines cut at the line byte budget.
    #[serde(skip_serializing_if = "is_zero")]
    pub cut_line_bytes: u64,
    /// A line of `patch`, as shown, is not the file's own bytes
    /// ([`lanternfish_core::is_lossy`]); absent otherwise.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub text_lossy: bool,
}

/// A `compare_revisions` page.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct CompareOut {
    /// Repo id.
    pub repo: String,
    /// The base revision.
    pub base: RevOut,
    /// The head revision.
    pub head: RevOut,
    /// Changed paths that can be listed (UTF-8, matching `path_glob`), over
    /// the whole diff, not this page.
    pub change_count: u64,
    /// This page's rows.
    pub changes: Vec<ChangeRow>,
    /// Pass as `cursor` for the next page; absent on the last page.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cursor: Option<String>,
}

/// What a cursor stores: names and hex only, never internal ids (a lease's
/// pin may move to another internal generation, which renumbers them).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct Resume {
    repo: String,
    base: String,
    head: String,
    /// Hex of the last returned path's bytes.
    after: String,
}

fn invalid_arg(d: impl Into<String>) -> ToolError {
    ToolError::new(ErrorCode::InvalidArgument).detail(d)
}

fn hex(b: &[u8]) -> String {
    b.iter().map(|x| format!("{x:02x}")).collect()
}

fn unhex(s: &str) -> Option<Vec<u8>> {
    if s.len() % 2 != 0 {
        return None;
    }
    (0..s.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(s.get(i..i + 2)?, 16).ok())
        .collect()
}

/// The revision spelling as the cursor digest sees it: lowercase for a
/// commit id, as given for a ref. Syntax errors are refused here, before
/// any lease.
fn rev_spelling(s: &str) -> Result<String, ToolError> {
    if looks_like_commit(s) {
        Ok(canon::commit_id(s)?)
    } else {
        canon::ref_arg(s)?;
        Ok(s.to_string())
    }
}

/// The cursor's argument digest: everything that changes the row list.
/// `k`, `snapshot` and `response_format` may change between pages.
fn args_digest(a: &CompareArgs, base: &str, head: &str) -> [u8; 32] {
    let mut h = blake3::Hasher::new_derive_key("lanternfish-compare-cursor-v1");
    let mut field = |b: &[u8]| {
        h.update(&(b.len() as u64).to_le_bytes());
        h.update(b);
    };
    field(a.repo.as_bytes());
    field(base.as_bytes());
    field(head.as_bytes());
    match &a.path_glob {
        Some(g) => {
            field(b"g");
            field(g.as_bytes());
        }
        None => field(b"-"),
    }
    field(&[u8::from(a.patch)]);
    // Only when set, so every existing digest is unchanged.
    if a.base_empty_tree {
        field(b"empty-tree-base");
    }
    if let Some(path) = &a.literal_path {
        field(b"literal-path");
        field(path.as_bytes());
    }
    *h.finalize().as_bytes()
}

fn mode_kind(mode: &str) -> &'static str {
    match EntryMode::from_octal(mode) {
        Some(EntryMode::Regular | EntryMode::Executable) => "file",
        Some(EntryMode::Symlink) => "symlink",
        Some(EntryMode::Gitlink) => "submodule",
        Some(EntryMode::Tree) | Some(EntryMode::Other(_)) | None => "other",
    }
}

fn path_only_reason(kind: &str) -> Option<&'static str> {
    match kind {
        "file" => None,
        "symlink" => Some("symlink"),
        "submodule" => Some("submodule"),
        _ => Some("unsupported_mode"),
    }
}

fn status_name(s: u8) -> &'static str {
    match s {
        b'A' => "A",
        b'D' => "D",
        b'M' => "M",
        _ => "T",
    }
}

fn row_of(e: &DiffEntry, path: &str) -> ChangeRow {
    let shown = e.new.as_ref().or(e.old.as_ref()).expect("a side");
    let (path, path_cut) = cut_path(path);
    ChangeRow {
        path,
        path_cut,
        status: status_name(e.status),
        kind: mode_kind(&shown.mode),
        old_mode: e.old.as_ref().map(|s| s.mode.clone()),
        new_mode: e.new.as_ref().map(|s| s.mode.clone()),
        old_blob: e.old.as_ref().map(|s| s.oid.clone()),
        new_blob: e.new.as_ref().map(|s| s.oid.clone()),
        patch: None,
        reason: None,
        cut_lines: 0,
        cut_line_bytes: 0,
        text_lossy: false,
    }
}

fn row_bytes(row: &ChangeRow) -> usize {
    serde_json::to_vec(row).map_or(0, |v| v.len()) + 1
}

/// What filling one row's patch did.
enum PatchFill {
    /// The patch (or a path-only `null`) is set.
    Done,
    /// Reading the blobs would pass the verification budget.
    OverBudget,
    /// The sides have more than [`PATCH_MAX_INPUT_LINES`] lines together:
    /// `null` with reason `budget` is set.
    TooManyLines,
    /// Git's memory or time limit stopped the read of a side: `null` with
    /// reason `budget` is set.
    GitLimit,
}

/// The sides of entry `i` present in the diff: `(index, new side?)`.
fn sides_of(e: &DiffEntry, i: usize) -> Vec<(usize, bool)> {
    let mut v = Vec::with_capacity(2);
    if e.old.is_some() {
        v.push((i, false));
    }
    if e.new.is_some() {
        v.push((i, true));
    }
    v
}

/// Fill `row`'s patch for entry `i`, charging blob bytes to `used`.
fn fill_patch(
    ctx: &Ctx,
    d: &RevDiff,
    i: usize,
    row: &mut ChangeRow,
    used: &mut u64,
    budget: u64,
) -> Result<PatchFill, ToolError> {
    let e = &d.diff().entries[i];
    let sides = sides_of(e, i);
    let side = |new: bool| if new { e.new.as_ref() } else { e.old.as_ref() };
    // Non-files first: no blob is read for them.
    for &(_, new) in &sides {
        if let Some(r) = path_only_reason(mode_kind(&side(new).expect("side").mode)) {
            row.patch = Some(None);
            row.reason = Some(r);
            return Ok(PatchFill::Done);
        }
    }
    let rules = ctx.content_rules();
    let sizes = ctx.side_sizes(d, &sides)?;
    let mut total = 0u64;
    for (&(_, new), size) in sides.iter().zip(&sizes) {
        let s = side(new).expect("side");
        let size = size.ok_or_else(ToolError::internal)?;
        let mode = EntryMode::from_octal(&s.mode).ok_or_else(ToolError::internal)?;
        if let Some(v) = rules.pre_classify(mode, size, &e.path)
            && let Some(r) = v.reason()
        {
            row.patch = Some(None);
            row.reason = Some(crate::trees::reason_name(r));
            return Ok(PatchFill::Done);
        }
        total += size;
    }
    if used.saturating_add(total) > budget {
        return Ok(PatchFill::OverBudget);
    }
    *used += total;
    let Some(contents) = ctx.side_contents(d, &sides)? else {
        row.patch = Some(None);
        row.reason = Some("budget");
        return Ok(PatchFill::GitLimit);
    };
    for (&(_, new), c) in sides.iter().zip(&contents) {
        let mode = EntryMode::from_octal(&side(new).expect("side").mode)
            .ok_or_else(ToolError::internal)?;
        if let Some(r) = rules.classify(mode, c.len() as u64, &e.path, c).reason() {
            row.patch = Some(None);
            row.reason = Some(crate::trees::reason_name(r));
            return Ok(PatchFill::Done);
        }
    }
    let empty = Vec::new();
    let (old, new) = match (e.old.is_some(), e.new.is_some()) {
        (true, true) => (&contents[0], &contents[1]),
        (true, false) => (&contents[0], &empty),
        (false, true) => (&empty, &contents[0]),
        (false, false) => return Err(ToolError::internal()),
    };
    // Counted without allocating, before the diff allocates per line.
    if patch::line_count(old) + patch::line_count(new) > PATCH_MAX_INPUT_LINES {
        row.patch = Some(None);
        row.reason = Some("budget");
        return Ok(PatchFill::TooManyLines);
    }
    let p = patch::unified(
        old,
        new,
        PATCH_CONTEXT,
        PATCH_MAX_LINES,
        ctx.budgets().line_bytes,
    );
    row.patch = Some(Some(p.text));
    row.cut_lines = p.cut_lines;
    row.cut_line_bytes = p.cut_line_bytes;
    row.text_lossy = p.lossy;
    Ok(PatchFill::Done)
}

fn rev_out(r: &Revision) -> RevOut {
    RevOut {
        commit: r.commit().to_string(),
        ref_name: r.ref_name().map(str::to_string),
    }
}

fn repo_skip(
    ctx_repo: &str,
    reason: &'static str,
    count: Option<u64>,
    param: &'static str,
    hint: &str,
) -> Skipped {
    Skipped {
        count,
        ..Skipped::new(
            reason,
            SkipScope {
                repo: Some(ctx_repo.to_string()),
                ref_name: None,
            },
            param,
            hint.to_string(),
        )
    }
}

/// The syntax checks every principal gets the same answer for, before any
/// lease, and the cursor digest.
pub(crate) fn checked_digest(a: &CompareArgs) -> Result<[u8; 32], ToolError> {
    canon::repo_id(&a.repo)?;
    let base_s = if a.base_empty_tree {
        if !a.base.is_empty() {
            return Err(crate::oplog::internal_at("compare.base", "invariant"));
        }
        String::new()
    } else {
        rev_spelling(&a.base)?
    };
    let head_s = rev_spelling(&a.head)?;
    if let Some(path) = &a.literal_path {
        canon::path(path)?;
        if a.path_glob.is_some() {
            return Err(invalid_arg("choose either path or path_glob"));
        }
    }
    a.path_glob.as_deref().map(canon::path_glob).transpose()?;
    let k = a.k.unwrap_or(COMPARE_DEFAULT_K);
    if k == 0 || k > MAX_K {
        return Err(invalid_arg(format!("k must be in 1..={MAX_K}")));
    }
    Ok(args_digest(a, &base_s, &head_s))
}

/// Run `compare_revisions`.
pub fn compare_revisions(
    core: &Core,
    p: &Principal,
    a: &CompareArgs,
    cancel: &CancelToken,
) -> Result<Envelope<CompareOut>, ToolError> {
    compare_revisions_paged(core, p, a, cancel, None, None)
}

/// [`compare_revisions`]; with `text_args` (an agent transport's arguments)
/// a page also ends where its text does, and with `fit` (what an agent's
/// call asked) where one page is full ([`crate::page`]).
pub(crate) fn compare_revisions_paged(
    core: &Core,
    p: &Principal,
    a: &CompareArgs,
    cancel: &CancelToken,
    text_args: Option<&serde_json::Value>,
    fit: Option<crate::page::Asked<'_>>,
) -> Result<Envelope<CompareOut>, ToolError> {
    // Syntax first, before any lease: the same answer for every principal.
    let digest = checked_digest(a)?;
    let (ctx, resume) = match &a.cursor {
        Some(c) => {
            let (ctx, r) = core.begin_cursor(p, c, TOOL, &digest, a.snapshot.as_deref())?;
            (ctx, Some(r))
        }
        None => (core.begin(p, a.snapshot.as_deref())?, None),
    };
    let repo = ctx.resolve_repo(&a.repo)?;
    let base = if a.base_empty_tree {
        ctx.empty_tree_revision(&repo)
    } else {
        ctx.resolve_revision(&repo, &a.base)?
    };
    let head = ctx.resolve_revision(&repo, &a.head)?;
    let repo_name = ctx.repo_name(&repo).to_string();
    // A fitted page is under the text cap too.
    let text_args = text_args.or(fit.map(|(args, _)| args));
    let fits = text_args.map(|args| {
        move |env: &Envelope<CompareOut>| {
            let text =
                || serde_json::to_value(env).is_ok_and(|v| crate::tools::text_fits(TOOL, args, &v));
            match fit {
                // A page keeps one row whatever its size: that row "fits"
                // while its text is whole, so `page` says that a text is
                // cut only of one that is.
                Some(asked) => {
                    crate::page::fits(TOOL, asked, env)
                        || (env.results.changes.len() <= 1 && text())
                }
                None => text(),
            }
        }
    });
    page(
        core,
        p,
        &ctx,
        (TOOL, digest),
        resume.as_deref(),
        a,
        repo_name,
        (&base, &head),
        cancel,
        &|r| r,
        &PageHead::default(),
        fits.as_ref().map(|f| f as PageFits<'_>),
    )
}

/// Does the text of this page fit?
pub(crate) type PageFits<'a> = &'a dyn Fn(&Envelope<CompareOut>) -> bool;

/// Why the budget left out a row's patch.
#[derive(Clone, Copy)]
enum Left {
    Bytes,
    Lines,
    Git,
}

/// What the caller of [`page`] puts in the same answer besides the page.
#[derive(Default)]
pub(crate) struct PageHead {
    /// Bytes of it to count against the response limit.
    pub(crate) bytes: usize,
    /// What it left out: each entry makes the answer incomplete.
    pub(crate) skipped: Vec<Skipped>,
    /// Set by [`page`] when the first patch was left out only because of
    /// `bytes`: the caller can say less and ask again.
    pub(crate) crowded: std::cell::Cell<bool>,
}

/// One page of the changes from `base` to `head` (two revisions this
/// `ctx` minted), under the cursor binding `(tool, digest)`: the rows,
/// patches, paging and skips of `compare_revisions`, shared with
/// `read_commit` (design history §7.3), which resolves its own two
/// revisions (a commit the history walker proved usable and its first
/// parent, or the empty tree for a root). `wrap` makes the stored resume
/// record from this page's own (the identity for `compare_revisions`).
/// `fits`, where the page is shown as text: trailing rows are left to the
/// next page until its text does.
#[allow(clippy::too_many_arguments)]
pub(crate) fn page(
    core: &Core,
    p: &Principal,
    ctx: &Ctx,
    (tool, digest): (&'static str, [u8; 32]),
    resume: Option<&str>,
    a: &CompareArgs,
    repo_name: String,
    (base, head): (&Revision, &Revision),
    cancel: &CancelToken,
    wrap: &dyn Fn(String) -> String,
    beside: &PageHead,
    fits: Option<PageFits<'_>>,
) -> Result<Envelope<CompareOut>, ToolError> {
    let glob = a.path_glob.as_deref().map(canon::path_glob).transpose()?;
    let k = a.k.unwrap_or(COMPARE_DEFAULT_K);
    let resume: Option<Resume> = resume
        .map(serde_json::from_str)
        .transpose()
        .map_err(|_| ToolError::internal())?;
    let after = match &resume {
        None => None,
        Some(r) => {
            if r.repo != repo_name || r.base != base.commit() || r.head != head.commit() {
                return Err(invalid_arg(
                    "the cursor's revisions no longer resolve to the same commits",
                )
                .hint("repeat without cursor"));
            }
            Some(unhex(&r.after).ok_or_else(ToolError::internal)?)
        }
    };
    let d = ctx.tree_diff(base, head)?;
    let entries = &d.diff().entries;

    // The listable changes: UTF-8 paths matching the glob. Non-UTF-8 paths
    // are counted whatever the glob (it cannot be applied to them; a count
    // that may be high is never a false negative). An exact UTF-8 path
    // cannot equal a non-UTF-8 byte sequence.
    let mut non_utf8 = 0u64;
    let mut listable: Vec<(usize, &str)> = Vec::new();
    for (i, e) in entries.iter().enumerate() {
        match std::str::from_utf8(&e.path) {
            Ok(path) => {
                if a.literal_path
                    .as_deref()
                    .is_none_or(|wanted| wanted == path)
                    && glob.as_ref().is_none_or(|g| g.matches(path))
                {
                    listable.push((i, path));
                }
            }
            Err(_) if a.literal_path.is_none() => non_utf8 += 1,
            Err(_) => {}
        }
    }
    let start = match &after {
        None => 0,
        Some(b) => listable.partition_point(|(_, path)| path.as_bytes() <= b.as_slice()),
    };

    let b = ctx.budgets();
    let budget = b.verify_bytes(Class::Batch);
    let mut used = 0u64;
    let mut resp = beside.bytes;
    let mut rows: Vec<ChangeRow> = Vec::new();
    let mut stop: Option<Truncation> = None;
    // Per row: its full path (the row's own may be cut), and why its patch
    // was left out if the budget did it.
    let mut of_rows: Vec<(&str, Left)> = Vec::new();
    // The page's rows are diffs between commits the caller can read: the
    // call's time budget runs for them (admission.rs), batch class.
    let _clock = ClockRun::start(cancel, b.wall(Class::Batch));
    for &(i, path) in &listable[start..] {
        if rows.len() >= k {
            stop = Some(Truncation::KLimit);
            break;
        }
        match cancel.check() {
            Some(Stop::Cancelled) => return Err(ToolError::new(ErrorCode::Cancelled)),
            Some(Stop::Deadline) if !rows.is_empty() => {
                stop = Some(Truncation::Budget);
                break;
            }
            _ => {}
        }
        let mut row = row_of(&entries[i], path);
        let mut left = Left::Bytes;
        if a.patch {
            match fill_patch(ctx, &d, i, &mut row, &mut used, budget)? {
                PatchFill::Done => {}
                PatchFill::TooManyLines => left = Left::Lines,
                PatchFill::GitLimit => left = Left::Git,
                PatchFill::OverBudget if rows.is_empty() => {
                    row.patch = Some(None);
                    row.reason = Some("budget");
                }
                PatchFill::OverBudget => {
                    stop = Some(Truncation::Budget);
                    break;
                }
            }
        }
        let mut rb = row_bytes(&row);
        if resp + rb > b.response_bytes {
            if !rows.is_empty() {
                stop = Some(Truncation::Cap);
                break;
            }
            if row.patch.as_ref().is_some_and(Option::is_some) {
                beside.crowded.set(rb <= b.response_bytes);
                row.patch = Some(None);
                row.reason = Some("budget");
                row.cut_lines = 0;
                row.cut_line_bytes = 0;
                row.text_lossy = false;
                rb = row_bytes(&row);
            }
        }
        resp += rb;
        of_rows.push((path, left));
        rows.push(row);
    }
    // The page of the first `n` rows; `cursor`: more follow.
    let answer = |n: usize, stop: Option<Truncation>, cursor: Option<String>| {
        let mut budget_nulls = 0u64;
        let mut line_nulls = 0u64;
        let mut git_nulls = 0u64;
        let mut paths_cut = 0u64;
        let mut skipped: Vec<Skipped> = Vec::new();
        for (row, (_, left)) in rows[..n].iter().zip(&of_rows) {
            match (row.reason, left) {
                (Some("budget"), Left::Lines) => line_nulls += 1,
                (Some("budget"), Left::Git) => git_nulls += 1,
                (Some("budget"), Left::Bytes) => budget_nulls += 1,
                (Some(r), _) => skipped.push(repo_skip(
                    &repo_name,
                    r,
                    Some(1),
                    "patch",
                    "no patch for path-only files; read_file each side, or diff them in a clone",
                )),
                (None, _) => {}
            }
            paths_cut += u64::from(row.path_cut);
        }
        let beside_cut = !beside.skipped.is_empty();
        skipped.extend(beside.skipped.iter().cloned());
        if d.diff().truncated {
            skipped.push(repo_skip(
                &repo_name,
                "budget",
                None,
                "base",
                &if d.diff().stopped_early && entries.is_empty() {
                    "the diff is too large to read: none of its changed paths are known; compare \
                     closer revisions, or diff them in a clone"
                        .to_string()
                } else if d.diff().stopped_early {
                    format!(
                        "the diff is too large to read whole: only the first {} changed paths are \
                         known and listed; compare closer revisions, or diff them in a clone",
                        entries.len()
                    )
                } else {
                    format!(
                        "the diff has more than {MAX_DIFF_ENTRIES} changed paths and only those are listed; compare closer revisions"
                    )
                },
            ));
        }
        if budget_nulls > 0 {
            skipped.push(repo_skip(
                &repo_name,
                "budget",
                Some(budget_nulls),
                if tool == TOOL { "path_glob" } else { "patch" },
                if tool == TOOL {
                    "patch left out by the budget; repeat with path_glob naming the file"
                } else {
                    // No path_glob to narrow with: the patch is over the budget
                    // by itself.
                    "patch left out by the budget; read_file each side, or diff them in a clone"
                },
            ));
        }
        if git_nulls > 0 {
            skipped.push(repo_skip(
                &repo_name,
                "budget",
                Some(git_nulls),
                "patch",
                "patch left out: git reached its memory or time limit reading a side; diff them in a clone",
            ));
        }
        if paths_cut > 0 {
            let at = SkipScope {
                repo: Some(repo_name.clone()),
                ref_name: None,
            };
            skipped.push(long_paths_skip(at, paths_cut));
        }
        if line_nulls > 0 {
            skipped.push(repo_skip(
                &repo_name,
                "budget",
                Some(line_nulls),
                "patch",
                &format!(
                    "patch left out: the two sides have more than {PATCH_MAX_INPUT_LINES} lines \
                     together; read_file each side, or diff them in a clone"
                ),
            ));
        }
        if non_utf8 > 0 {
            skipped.push(repo_skip(
                &repo_name,
                "non_utf8_path",
                Some(non_utf8),
                "path_glob",
                "these changed paths are not valid UTF-8 and cannot be named here; diff them in a clone",
            ));
        }
        let budget_cut = d.diff().truncated
            || budget_nulls + line_nulls + git_nulls + paths_cut > 0
            || beside_cut;
        let truncation = match (&cursor, stop) {
            (Some(_), Some(kind)) => Some(
                TruncationReason::new(kind, "more changes: pass results.cursor as cursor")
                    .and(Truncation::Budget, budget_cut),
            ),
            _ if budget_cut => Some(TruncationReason {
                also: Vec::new(),
                kind: Truncation::Budget,
                hint: Some("see skipped[]".into()),
            }),
            _ => None,
        };
        let complete = truncation.is_none() && non_utf8 == 0;
        let out = CompareOut {
            repo: repo_name.clone(),
            base: rev_out(base),
            head: rev_out(head),
            change_count: listable.len() as u64,
            changes: rows[..n].to_vec(),
            cursor,
        };
        Envelope::of(ctx, complete, truncation, skipped, out)
    };
    let (mut n, mut one_row_cut) = (rows.len(), false);
    if let Some(fits) = fits {
        let (shown, whole) = crate::tools::rows_that_fit(n, |n| {
            let stop = if n < rows.len() {
                Some(Truncation::Cap)
            } else {
                stop
            };
            let cursor = stop.map(|_| crate::search_code::cursor_placeholder());
            fits(&answer(n, stop, cursor))
        });
        if shown < n {
            (n, stop) = (shown, Some(Truncation::Cap));
        }
        one_row_cut = !whole && n == 1;
    }
    // A stop with nothing left after it is not a stop.
    let cursor = match stop {
        Some(_) if n > 0 => {
            let r = Resume {
                repo: repo_name.clone(),
                base: base.commit().to_string(),
                head: head.commit().to_string(),
                after: hex(of_rows[n - 1].0.as_bytes()),
            };
            let s = serde_json::to_string(&r).map_err(|_| ToolError::internal())?;
            Some(core.put_cursor(p, ctx, tool, digest, wrap(s))?)
        }
        _ => None,
    };
    let more = cursor.is_some();
    let mut env = answer(n, stop, cursor);
    if one_row_cut && more {
        crate::tools::say_one_row_cut(&mut env.truncation_reason);
    }
    Ok(env)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hex_round_trips_any_bytes() {
        for b in [&b""[..], b"a", b"src/\xff\x00x", "é/ü".as_bytes()] {
            assert_eq!(unhex(&hex(b)).unwrap(), b);
        }
        assert!(unhex("abc").is_none());
        assert!(unhex("zz").is_none());
    }

    #[test]
    fn digest_ignores_paging_fields_only() {
        let a = CompareArgs {
            repo: "r".into(),
            base: "main".into(),
            head: "v1".into(),
            ..Default::default()
        };
        let d = args_digest(&a, "main", "v1");
        let mut b = a.clone();
        b.k = Some(3);
        b.snapshot = Some("x".into());
        b.response_format = Some(Format::Detailed);
        assert_eq!(args_digest(&b, "main", "v1"), d);
        let mut c = a.clone();
        c.patch = true;
        assert_ne!(args_digest(&c, "main", "v1"), d);
        let mut c = a.clone();
        c.path_glob = Some("".into());
        assert_ne!(args_digest(&c, "main", "v1"), d);
        let mut literal = a.clone();
        literal.literal_path = Some("a*".into());
        c.path_glob = literal.literal_path.clone();
        assert_ne!(
            args_digest(&literal, "main", "v1"),
            args_digest(&c, "main", "v1")
        );
        assert_ne!(args_digest(&literal, "main", "v1"), d);
        assert_ne!(args_digest(&a, "v1", "main"), d);
    }
}
