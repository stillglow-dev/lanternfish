//! The `where_else` tool (design §17.3, §17.4): where else a blob, a
//! file's exact content or a snippet occurs, and (`mode: "near"`) which
//! files are near copies of a file.
//!
//! ```json
//! {"target": {"file": {"repo": "fixtures/alpha", "path": "src/http_client.go"}}}
//! {"target": {"blob": "<full hex>"}, "scope": {"repos": ["fixtures/vendorer"]}}
//! {"target": {"snippet": "func healthHandler(w http.ResponseWriter"}}
//! {"target": {"file": {"repo": "fixtures/alpha", "path": "src/http_client.go"}}, "mode": "near"}
//! ```
//!
//! Every answer is a function of the principal's visible view only:
//!
//! - **Exact** (blob, file) lists the scope's visible ref trees and matches
//!   every blob entry with the target id, searchable or not. The index's
//!   blob table is never consulted, so nothing branches on whether a blob
//!   is indexed somewhere (a hidden-only blob, a path-only blob and a blob
//!   that exists nowhere answer alike). Tree and gitlink entries never
//!   match a blob id, so a tree or commit id answers like a random one.
//! - **Snippet** runs the request core with the snippet's longest line as a
//!   literal atom (a superset of the files that hold the snippet) and a
//!   [`PostVerify`] that keeps only files with an exact byte occurrence of
//!   the whole snippet (`memmem`, overlapping starts included).
//! - **Near** reads the target's content only through a visible, searchable
//!   occurrence, takes up to [`NEAR_FINGERPRINTS`] fingerprint lines from
//!   the target alone (no corpus statistics: those would count private
//!   blobs), and keeps visible files holding at least half of them.
//! - Snippet and near answers disclose the scope's path-only files (which
//!   the content search does not read) as `search_code` does: `skipped[]`
//!   entries per (repo, ref, reason), from a listing with a `scope.path`
//!   and from the generation's stored counts without one (absence audit
//!   A4, R114 stage B). Exact answers list path-only entries as rows.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::sync::Arc;

use memchr::memmem;
use serde::{Deserialize, Serialize};

use crate::admission::{CancelToken, Class};
use crate::canon::{self, PathGlob};
use crate::core::{Core, Ctx, PostMatch, PostVerify, RunOpts, Scope, Shown};
use crate::error::{ErrorCode, ToolError};
use crate::meta::{Envelope, SkipScope, Skipped, Truncation, TruncationReason};
use crate::principal::Principal;
use crate::program::{CNode, Filter, FilterGroup, Program};
use crate::search_code::{
    Format, MAX_K, ScopeArg, check_lists, cut_path, long_paths_skip, path_only_skips,
    stored_path_only_counts,
};
use crate::trees::{ItemKind, ItemVerdict, TreeItem};
use crate::visibility::RefHandle;

/// `k` when absent [T].
pub const WHERE_DEFAULT_K: usize = 100;
/// Most bytes of a snippet [T].
pub const MAX_SNIPPET_BYTES: usize = 4 << 10;
/// Most lines of a snippet [T].
pub const MAX_SNIPPET_LINES: usize = 64;
/// Fingerprints per near target, at most [T].
pub const NEAR_FINGERPRINTS: usize = 32;
/// Fewest fingerprints a near target needs [T].
pub const NEAR_MIN_FINGERPRINTS: usize = 4;
/// Shortest fingerprint line, in bytes after trimming [T].
pub const NEAR_MIN_LINE: usize = 12;
/// Longest fingerprint line, in bytes after trimming [T]. Well under the
/// §8.4 pattern limit, so a fingerprint is always a valid atom.
pub const NEAR_MAX_LINE: usize = 512;
/// BLAKE3 `derive_key` context of the fingerprint selection.
const NEAR_KEY_CONTEXT: &str = "lanternfish-near-v1";

fn invalid_arg(d: impl Into<String>) -> ToolError {
    ToolError::new(ErrorCode::InvalidArgument).detail(d)
}

/// `where_else` mode.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum WhereMode {
    /// Byte-identical content.
    Exact,
    /// Near copies (fingerprint lines).
    Near,
}

/// A `file` target.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FileTarget {
    /// Repo id.
    pub repo: String,
    /// Ref (absent: the default branch, as `read_file`).
    #[serde(default, rename = "ref")]
    pub ref_name: Option<String>,
    /// Path.
    pub path: String,
}

/// The target: an object with exactly one key.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
pub enum Target {
    /// A full blob id (40 or 64 hex).
    Blob(String),
    /// A file on a visible ref.
    File(FileTarget),
    /// Literal text (1..=4 KiB, at most 64 lines).
    Snippet(String),
}

/// `where_else` arguments.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WhereArgs {
    /// What to look for.
    pub target: Target,
    /// `exact` (default) or `near`; blob and file targets only.
    #[serde(default)]
    pub mode: Option<WhereMode>,
    /// Repos and path.
    #[serde(default)]
    pub scope: Option<ScopeArg>,
    /// Refs per repo (default: every visible ref, `refs/**`).
    #[serde(default)]
    pub refs: Option<Vec<String>>,
    /// Rows to return (default [`WHERE_DEFAULT_K`], at most [`MAX_K`]).
    #[serde(default)]
    pub k: Option<usize>,
    /// Snapshot token.
    #[serde(default)]
    pub snapshot: Option<String>,
    /// `concise` or `detailed`.
    #[serde(default)]
    pub response_format: Option<Format>,
}

/// One occurrence.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct WhereRow {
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
    /// Snippet: the line on which an occurrence starts.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub line: Option<u64>,
    /// Blob and file targets: `file`, `symlink`, `submodule` or `other`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub kind: Option<&'static str>,
    /// Blob and file targets: content-searchable here.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub searchable: Option<bool>,
    /// `exact` or `near`.
    #[serde(rename = "match")]
    pub match_kind: WhereMode,
    /// Near: fingerprints this file holds.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub matched: Option<u64>,
    /// Near: the target's fingerprints.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub of: Option<u64>,
}

/// A `where_else` answer.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct WhereOut {
    /// The effective mode.
    pub mode: WhereMode,
    /// A file target's blob id (it is visible: the file is).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub blob: Option<String>,
    /// Rows found, before `k` and the response cap.
    pub occurrence_count: u64,
    /// The rows: canonical `(repo, ref, path[, line])` order; near rows by
    /// `matched` descending first.
    pub occurrences: Vec<WhereRow>,
}

/// What exact matching looks for.
#[derive(Debug, Clone, PartialEq, Eq)]
struct ExactId {
    /// Lowercase full hex.
    oid: String,
    /// A gitlink's commit (a submodule target), else a blob.
    gitlink: bool,
}

impl ExactId {
    fn matches_kind(&self, kind: ItemKind, oid: &str) -> bool {
        let kind_ok = match kind {
            ItemKind::File | ItemKind::Symlink | ItemKind::Other => !self.gitlink,
            ItemKind::Submodule => self.gitlink,
            ItemKind::Dir => false,
        };
        kind_ok && oid == self.oid
    }

    fn matches(&self, i: &TreeItem) -> bool {
        self.matches_kind(i.kind, &i.oid)
    }
}

/// A blob id argument: full hex of either algorithm, lowercased. Depends on
/// the request alone.
fn blob_id(s: &str) -> Result<String, ToolError> {
    if (s.len() == 40 || s.len() == 64) && s.bytes().all(|b| b.is_ascii_hexdigit()) {
        Ok(s.to_ascii_lowercase())
    } else {
        Err(invalid_arg("target.blob must be a full blob id")
            .hint("40 hex characters (SHA-1) or 64 (SHA-256); glob or list_tree show ids"))
    }
}

/// Validate a snippet; returns it without one trailing `\n`.
fn snippet_text(s: &str) -> Result<&str, ToolError> {
    let t = s.strip_suffix('\n').unwrap_or(s);
    if t.trim().is_empty() {
        return Err(invalid_arg("target.snippet is empty or only whitespace"));
    }
    if t.len() > MAX_SNIPPET_BYTES {
        return Err(invalid_arg(format!(
            "target.snippet is {} bytes; the limit is {MAX_SNIPPET_BYTES}",
            t.len()
        ))
        .hint("use its most distinctive lines"));
    }
    if t.split('\n').count() > MAX_SNIPPET_LINES {
        return Err(invalid_arg(format!(
            "target.snippet has more than {MAX_SNIPPET_LINES} lines"
        ))
        .hint("use its most distinctive lines"));
    }
    Ok(t)
}

fn literal(pattern: &str) -> lanternfish_core::Query {
    lanternfish_core::Query {
        id: "where_else".into(),
        class: lanternfish_core::QueryClass::C1,
        pattern: pattern.into(),
        is_regex: false,
        case_sensitive: true,
        filters: Default::default(),
        k: None,
    }
}

fn row_of(ctx: &Ctx, rf: &RefHandle, path: &str, m: WhereMode) -> WhereRow {
    let (repo, name) = ctx.ref_name(rf);
    WhereRow {
        repo: repo.to_string(),
        ref_name: name.to_string(),
        path: path.to_string(),
        path_cut: false,
        indexed_commit: ctx.indexed_commit(rf).to_string(),
        line: None,
        kind: None,
        searchable: None,
        match_kind: m,
        matched: None,
        of: None,
    }
}

/// The row of an exact occurrence.
fn exact_row(ctx: &Ctx, rf: &RefHandle, i: &TreeItem) -> WhereRow {
    let mut r = row_of(ctx, rf, &i.path, WhereMode::Exact);
    r.kind = Some(i.kind.as_str());
    r.searchable = Some(i.verdict == ItemVerdict::Searchable);
    r
}

/// The scope's refs in canonical `(repo, ref)` order.
fn sorted_refs<'a>(ctx: &Ctx, scope: &'a Scope) -> Vec<&'a RefHandle> {
    let mut v: Vec<&RefHandle> = scope.refs().iter().collect();
    v.sort_by(|a, b| {
        let (ra, na) = ctx.ref_name(a);
        let (rb, nb) = ctx.ref_name(b);
        (ra.as_bytes(), na.as_bytes()).cmp(&(rb.as_bytes(), nb.as_bytes()))
    });
    v
}

/// The first rows of an answer, and the number of all. A blob can stand at
/// very many paths, so rows that will not be shown are not held.
struct Rows {
    order: fn(&WhereRow, &WhereRow) -> std::cmp::Ordering,
    /// Rows asked for.
    k: usize,
    first: Vec<WhereRow>,
    count: u64,
}

impl Rows {
    fn new(mode: WhereMode, k: usize) -> Self {
        Rows {
            order: match mode {
                WhereMode::Near => |a, b| b.matched.cmp(&a.matched).then_with(|| canonical(a, b)),
                WhereMode::Exact => canonical,
            },
            k,
            first: Vec::new(),
            count: 0,
        }
    }

    fn push(&mut self, r: WhereRow) {
        self.count += 1;
        self.first.push(r);
        if self.first.len() >= 2 * self.k.max(512) {
            self.keep();
        }
    }

    fn keep(&mut self) {
        self.first.sort_by(self.order);
        self.first.truncate(self.k);
    }
}

/// The outcome of a tree scan.
#[derive(Debug, Default)]
struct Scan {
    skipped: Vec<Skipped>,
    /// The listing budget cut the scan.
    cut: bool,
    /// Some entries could not be checked (non-UTF-8 paths).
    short: bool,
    /// Tree entries listed (charged).
    charged: u64,
}

/// Exact matching by tree scan (design §17.3, steps 2 and 3): every entry
/// of the scope's visible refs whose id is `id`, given to `found` in
/// canonical order.
/// Listings are charged to the listing budget in entries, refs in
/// canonical order; refs past it get a `budget` skip each. A ref of a repo
/// whose ids have another length cannot hold `id` and is not listed.
fn exact_scan(
    ctx: &Ctx,
    scope: &Scope,
    id: &ExactId,
    path: Option<&PathGlob>,
    cancel: &CancelToken,
    found: &mut dyn FnMut(&RefHandle, &TreeItem) -> Result<(), ToolError>,
) -> Result<Scan, ToolError> {
    let budget = ctx.budgets().listing_entries;
    let mut charged = 0u64;
    let mut out = Scan::default();
    for rf in sorted_refs(ctx, scope) {
        if ctx.oid_len(&ctx.repo_of(rf)) != id.oid.len() {
            continue;
        }
        let (repo, name) = ctx.ref_name(rf);
        let at = SkipScope {
            repo: Some(repo.to_string()),
            ref_name: Some(name.to_string()),
        };
        if !out.cut {
            if cancel.check().is_some() {
                return Err(ToolError::new(ErrorCode::Cancelled));
            }
            let Some(tree) = ctx.listing(rf)? else {
                out.short = true;
                out.skipped.push(ctx.not_listed_skip(rf, "scope"));
                continue;
            };
            charged = charged.saturating_add(tree.items.len() as u64);
            if charged <= budget {
                for i in &tree.items {
                    if id.matches(i) && path.is_none_or(|g| g.matches(&i.path)) {
                        found(rf, i)?;
                    }
                }
                // Matching entries that cannot be named are counted, never
                // dropped.
                let non_utf8 = tree
                    .non_utf8_ids
                    .iter()
                    .filter(|(raw, kind, oid)| {
                        id.matches_kind(*kind, oid) && path.is_none_or(|g| g.may_match_raw(raw))
                    })
                    .count() as u64;
                if non_utf8 > 0 {
                    out.short = true;
                    out.skipped.push(Skipped {
                        count: Some(non_utf8),
                        ..Skipped::new(
                            "non_utf8_path",
                            at,
                            "scope",
                            "these occurrences have paths that are not valid UTF-8 and \
                             cannot be named here; find them in a clone"
                                .to_string(),
                        )
                    });
                }
                continue;
            }
            out.cut = true;
        }
        out.skipped.push(Skipped::new(
            "budget",
            at,
            "scope",
            "this ref was not listed (listing budget); narrow scope or refs".to_string(),
        ));
    }
    out.charged = charged;
    Ok(out)
}

/// Snippet verification: an exact byte occurrence of the whole snippet;
/// reports each line on which an occurrence starts.
#[derive(Debug)]
struct SnippetCheck {
    needle: Vec<u8>,
}

impl PostVerify for SnippetCheck {
    fn check(&self, content: &[u8]) -> Option<PostMatch> {
        let finder = memmem::Finder::new(&self.needle);
        let mut lines = BTreeSet::new();
        let mut at = 0;
        let mut line = 1u64;
        let mut counted = 0;
        // Overlapping starts too: `a\na` occurs twice in `a\na\na`.
        while let Some(i) = finder.find(&content[at..]) {
            let pos = at + i;
            line += memchr::memchr_iter(b'\n', &content[counted..pos]).count() as u64;
            counted = pos;
            lines.insert(line);
            at = pos + 1;
            if at >= content.len() {
                break;
            }
        }
        (!lines.is_empty()).then(|| PostMatch {
            score: lines.len() as u64,
            lines: lines.into_iter().collect(),
        })
    }
}

/// Lines of `content` trimmed of ASCII whitespace.
fn trimmed_lines(content: &[u8]) -> impl Iterator<Item = (u64, &[u8])> {
    lanternfish_core::split_lines(content).map(|(n, l)| (n, l.trim_ascii()))
}

/// The near fingerprints of a target (design §17.4): its trimmed lines of
/// [`NEAR_MIN_LINE`]..=[`NEAR_MAX_LINE`] bytes that hold an ASCII
/// alphanumeric and are valid UTF-8, deduplicated, and of those the
/// [`NEAR_FINGERPRINTS`] with the smallest keyed BLAKE3. From the target
/// alone, so equal targets give equal fingerprints.
pub fn near_fingerprints(content: &[u8]) -> Vec<String> {
    let key = blake3::derive_key(NEAR_KEY_CONTEXT, b"");
    let mut seen: BTreeMap<[u8; 32], String> = BTreeMap::new();
    for (_, l) in trimmed_lines(content) {
        if l.len() < NEAR_MIN_LINE || l.len() > NEAR_MAX_LINE {
            continue;
        }
        if !l.iter().any(u8::is_ascii_alphanumeric) {
            continue;
        }
        let Ok(s) = std::str::from_utf8(l) else {
            continue;
        };
        seen.insert(*blake3::keyed_hash(&key, l).as_bytes(), s.to_string());
    }
    seen.into_values().take(NEAR_FINGERPRINTS).collect()
}

/// Near verification: a file holds a fingerprint when one of its trimmed
/// lines equals it; it matches with at least `threshold` held.
#[derive(Debug)]
struct NearCheck {
    fps: HashMap<Vec<u8>, usize>,
    threshold: usize,
}

impl PostVerify for NearCheck {
    fn check(&self, content: &[u8]) -> Option<PostMatch> {
        let mut held = BTreeSet::new();
        let mut lines = Vec::new();
        for (n, l) in trimmed_lines(content) {
            if let Some(&i) = self.fps.get(l) {
                held.insert(i);
                lines.push(n);
            }
        }
        if held.len() < self.threshold {
            return None;
        }
        Some(PostMatch {
            lines,
            score: held.len() as u64,
        })
    }
}

/// The near threshold: half the fingerprints, rounded up [T].
pub fn near_threshold(f: usize) -> usize {
    f.div_ceil(2)
}

/// Run the core over `scope` with one formula and a post-check. Batch
/// class (exhaustive), so budget cuts are reported per `(repo, ref)`.
/// Files at non-UTF-8 paths that the formula and the post-check match
/// are counted as `non_utf8_path` shortfalls (R107). A file has at most
/// its first `show` lines.
#[allow(clippy::too_many_arguments)]
fn run_post(
    ctx: &Ctx,
    scope: &Scope,
    atoms: Vec<lanternfish_core::Query>,
    path: Option<&PathGlob>,
    post: Arc<dyn PostVerify>,
    show: usize,
    cancel: CancelToken,
) -> Result<Posted, ToolError> {
    let content = if atoms.len() == 1 {
        CNode::Atom(0)
    } else {
        CNode::Or((0..atoms.len()).map(CNode::Atom).collect())
    };
    let mut prog = Program::new(atoms, content, Vec::new())?;
    if let Some(g) = path {
        prog = prog.and_filter(FilterGroup::one(Filter::Path(g.clone())));
    }
    let mut o = ctx.run(
        &prog,
        scope,
        &RunOpts {
            k: None,
            class: Class::Batch,
            line_text: true,
            shown: Some(Shown {
                lines: show,
                ..Shown::FIRST
            }),
            cancel: cancel.clone(),
            per_repo_limit: None,
            post: Some(post.clone()),
            rank: None,
        },
    )?;
    // The scope's disclosure, apart from the content search's own
    // entries:
    // - R107 (audit A1): a file at a non-UTF-8 path is never indexed and
    //   cannot be named; one the same check matches is a shortfall
    //   (`non_utf8_path`), the listing budget charged per distinct tree;
    // - path-only files may hold the text and are not content-searched:
    //   disclosed as `search_code` does (absence audit A4, R114 S4), from a
    //   listing with a path predicate, else from the stored counts.
    let before = o.skipped.len();
    path_only_skips(
        ctx,
        &prog,
        scope,
        &cancel,
        path.is_some(),
        Some(post.as_ref()),
        &mut o,
    )?;
    let hint = if path.is_some() || scope.refs().is_empty() {
        None
    } else {
        stored_path_only_counts(ctx, scope, &mut o)
    };
    let path_only = o.skipped.split_off(before);
    Ok(Posted { o, path_only, hint })
}

/// A content search's outcome, with the disclosure of its scope apart
/// (non-UTF-8 and listing entries, path-only entries, `skipped_hint`).
struct Posted {
    o: crate::core::SearchOutcome,
    path_only: Vec<Skipped>,
    hint: Option<String>,
}

fn canonical(a: &WhereRow, b: &WhereRow) -> std::cmp::Ordering {
    (
        a.repo.as_bytes(),
        a.ref_name.as_bytes(),
        a.path.as_bytes(),
        a.line,
    )
        .cmp(&(
            b.repo.as_bytes(),
            b.ref_name.as_bytes(),
            b.path.as_bytes(),
            b.line,
        ))
}

/// Resolve a `file` target: its ref, tree item and exact id.
fn resolve_file(ctx: &Ctx, t: &FileTarget) -> Result<(RefHandle, TreeItem), ToolError> {
    let path = canon::path(&t.path)?;
    let repo = ctx.resolve_repo(&t.repo)?;
    let rf = ctx.resolve_ref(&repo, t.ref_name.as_deref().unwrap_or("HEAD"))?;
    let (rname, refname) = ctx.ref_name(&rf);
    let item = ctx.item(&rf, path)?.ok_or_else(|| {
        ToolError::new(ErrorCode::UnknownPath)
            .detail(format!("no file {path:?} at {rname}@{refname}"))
            .hint("glob or list_tree show the paths of this ref")
    })?;
    if item.kind == ItemKind::Dir {
        return Err(ToolError::new(ErrorCode::NotAFile)
            .detail(format!("{path:?} is a directory"))
            .hint("where_else takes a file; glob finds paths"));
    }
    Ok((rf, item))
}

/// What the request asks, validated before the lease (depends on the
/// request alone).
struct Checked<'a> {
    mode: WhereMode,
    k: usize,
    path: Option<PathGlob>,
    snippet: Option<&'a str>,
    blob: Option<String>,
}

fn check(a: &WhereArgs) -> Result<Checked<'_>, ToolError> {
    let repos = a.scope.as_ref().and_then(|s| s.repos.as_deref());
    check_lists(repos, a.refs.as_deref())?;
    let k = a.k.unwrap_or(WHERE_DEFAULT_K);
    if k == 0 || k > MAX_K {
        return Err(invalid_arg(format!("k must be 1..={MAX_K}")));
    }
    let path = a
        .scope
        .as_ref()
        .and_then(|s| s.path.as_deref())
        .map(canon::path_glob)
        .transpose()?;
    let (snippet, blob) = match &a.target {
        Target::Snippet(s) => {
            if a.mode.is_some() {
                return Err(invalid_arg("mode does not apply to a snippet target")
                    .hint("a snippet is always matched exactly; drop mode"));
            }
            (Some(snippet_text(s)?), None)
        }
        Target::Blob(b) => (None, Some(blob_id(b)?)),
        Target::File(f) => {
            canon::path(&f.path)?;
            (None, None)
        }
    };
    Ok(Checked {
        mode: a.mode.unwrap_or(WhereMode::Exact),
        k,
        path,
        snippet,
        blob,
    })
}

/// What one `where_else` run read: for a caller (`verify_claims`) that
/// charges it to a budget shared across one call.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct Meter {
    /// Σ post-ACL verified bytes of its content runs.
    pub(crate) verified_bytes: u64,
    /// Σ tree entries it listed.
    pub(crate) listed: u64,
}

/// Run `where_else`.
pub fn where_else(
    core: &Core,
    p: &Principal,
    a: &WhereArgs,
    cancel: CancelToken,
) -> Result<Envelope<WhereOut>, ToolError> {
    where_else_metered(core, p, a, cancel, &mut Meter::default())
}

/// [`where_else`]; with `page` (what an agent's call asked) trailing rows
/// are left out until the answer fits one page ([`crate::page`]), as the
/// response size cap leaves them out.
pub(crate) fn where_else_fitted(
    core: &Core,
    p: &Principal,
    a: &WhereArgs,
    cancel: CancelToken,
    page: Option<crate::page::Asked<'_>>,
) -> Result<Envelope<WhereOut>, ToolError> {
    where_else_paged(core, p, a, cancel, &mut Meter::default(), page)
}

/// [`where_else`], adding what it read to `m`.
pub(crate) fn where_else_metered(
    core: &Core,
    p: &Principal,
    a: &WhereArgs,
    cancel: CancelToken,
    m: &mut Meter,
) -> Result<Envelope<WhereOut>, ToolError> {
    where_else_paged(core, p, a, cancel, m, None)
}

fn where_else_paged(
    core: &Core,
    p: &Principal,
    a: &WhereArgs,
    cancel: CancelToken,
    m: &mut Meter,
    page: Option<crate::page::Asked<'_>>,
) -> Result<Envelope<WhereOut>, ToolError> {
    let c = check(a)?;
    let ctx = core.begin(p, a.snapshot.as_deref())?;
    let repos = a.scope.as_ref().and_then(|s| s.repos.as_deref());
    let all = ["refs/**".to_string()];
    let scope = ctx.scope_where(repos, Some(a.refs.as_deref().unwrap_or(&all)), &|_| true)?;
    let mut skipped = scope.skipped.clone();
    let note = match &a.target {
        Target::Snippet(s) => crate::meta::query_note(s),
        _ => None,
    };
    let mut complete = true;
    let mut budget_cut = false;
    let mut echo_blob = None;
    let mut skipped_hint = None;

    let mut rows = Rows::new(c.mode, c.k);
    match (&a.target, c.mode) {
        (Target::Snippet(_), _) => {
            let text = c.snippet.unwrap_or_default();
            // Any file holding the snippet holds its longest line.
            let longest = text.split('\n').max_by_key(|l| l.len()).unwrap_or_default();
            let Posted { o, path_only, hint } = run_post(
                &ctx,
                &scope,
                vec![literal(longest)],
                c.path.as_ref(),
                Arc::new(SnippetCheck {
                    needle: text.as_bytes().to_vec(),
                }),
                c.k,
                cancel,
            )?;
            m.verified_bytes = m.verified_bytes.saturating_add(o.stats.verified_bytes);
            complete &= o.complete;
            budget_cut |= o.truncation == Some(Truncation::Budget);
            skipped = o.skipped;
            skipped.extend(path_only);
            skipped_hint = hint;
            // Groups are in canonical order, and so are the rows.
            for g in &o.groups {
                let show = c.k.saturating_sub(rows.first.len());
                for (n, _) in g.lines.iter().take(show) {
                    let mut r = row_of(&ctx, &g.rf, &g.path, WhereMode::Exact);
                    r.line = Some(n);
                    rows.first.push(r);
                }
                rows.count += g.match_count;
            }
        }
        (target, mode) => {
            let (id, near_content) = match target {
                Target::File(f) => {
                    let (rf, item) = resolve_file(&ctx, f)?;
                    let id = ExactId {
                        oid: item.oid.clone(),
                        gitlink: item.kind == ItemKind::Submodule,
                    };
                    echo_blob = (!id.gitlink).then(|| id.oid.clone());
                    let content = match mode {
                        WhereMode::Exact => None,
                        WhereMode::Near => Some(ctx.file_content(&rf, &item)?),
                    };
                    (id, content)
                }
                _ => {
                    let id = ExactId {
                        oid: c.blob.clone().unwrap_or_default(),
                        gitlink: false,
                    };
                    let content = match mode {
                        WhereMode::Exact => None,
                        WhereMode::Near => {
                            match near_target(&ctx, &id, &cancel, &mut skipped, m)? {
                                NearTarget::Content(b) => Some(b),
                                NearTarget::NotVisible => {
                                    return Ok(envelope(
                                        &ctx, c.mode, None, true, None, skipped, rows, note, None,
                                        page,
                                    ));
                                }
                                NearTarget::Cut => {
                                    return Ok(envelope(
                                        &ctx,
                                        c.mode,
                                        None,
                                        false,
                                        Some(Truncation::Budget),
                                        skipped,
                                        rows,
                                        note,
                                        None,
                                        page,
                                    ));
                                }
                            }
                        }
                    };
                    (id, content)
                }
            };
            let mut listed = |scan: Scan, skipped: &mut Vec<Skipped>| {
                m.listed = m.listed.saturating_add(scan.charged);
                complete &= !scan.cut && !scan.short;
                budget_cut |= scan.cut;
                skipped.extend(scan.skipped);
            };
            match near_content {
                None => {
                    let scan =
                        exact_scan(&ctx, &scope, &id, c.path.as_ref(), &cancel, &mut |rf, i| {
                            rows.push(exact_row(&ctx, rf, i));
                            Ok(())
                        })?;
                    listed(scan, &mut skipped);
                }
                Some(content) => {
                    let fps = near_fingerprints(&content);
                    if fps.len() < NEAR_MIN_FINGERPRINTS {
                        return Err(invalid_arg(format!(
                            "too little distinctive text: {} fingerprint lines, at least \
                             {NEAR_MIN_FINGERPRINTS} needed",
                            fps.len()
                        ))
                        .hint("use mode exact, or a snippet"));
                    }
                    let of = fps.len() as u64;
                    let threshold = near_threshold(fps.len());
                    let atoms = fps.iter().map(|f| literal(f)).collect();
                    let check = NearCheck {
                        fps: fps
                            .iter()
                            .enumerate()
                            .map(|(i, f)| (f.as_bytes().to_vec(), i))
                            .collect(),
                        threshold,
                    };
                    let Posted { o, path_only, hint } = run_post(
                        &ctx,
                        &scope,
                        atoms,
                        c.path.as_ref(),
                        Arc::new(check),
                        1,
                        cancel.clone(),
                    )?;
                    // The groups are in the scan's order, by names.
                    let at = |rf: &RefHandle, path: &str| {
                        let (repo, name) = ctx.ref_name(rf);
                        let want = (repo.as_bytes(), name.as_bytes(), path.as_bytes());
                        o.groups.binary_search_by(|g| {
                            let (repo, name) = ctx.ref_name(&g.rf);
                            (repo.as_bytes(), name.as_bytes(), g.path.as_bytes()).cmp(&want)
                        })
                    };
                    // The groups that are exact occurrences too.
                    let mut exact: HashMap<usize, (&'static str, bool)> = HashMap::new();
                    let scan =
                        exact_scan(&ctx, &scope, &id, c.path.as_ref(), &cancel, &mut |rf, i| {
                            if let Ok(gi) = at(rf, &i.path) {
                                let searchable = i.verdict == ItemVerdict::Searchable;
                                exact.insert(gi, (i.kind.as_str(), searchable));
                                return Ok(());
                            }
                            // Exact occurrences the content search cannot
                            // see (path-only, e.g. a symlink with the same
                            // bytes) hold every fingerprint.
                            let mut r = exact_row(&ctx, rf, i);
                            r.matched = Some(of);
                            r.of = Some(of);
                            rows.push(r);
                            Ok(())
                        })?;
                    listed(scan, &mut skipped);
                    m.verified_bytes = m.verified_bytes.saturating_add(o.stats.verified_bytes);
                    complete &= o.complete;
                    budget_cut |= o.truncation == Some(Truncation::Budget);
                    // The core's skips repeat the scope's; keep its budget
                    // entries only; the scope's disclosure (R107's
                    // shortfalls, path-only entries) comes apart. A near
                    // copy that is also an exact one at a non-UTF-8 path is
                    // counted by both checks: the sum is high, never low.
                    skipped.extend(o.skipped.into_iter().filter(|s| s.reason == "budget"));
                    skipped.extend(path_only);
                    skipped_hint = hint;
                    for (gi, g) in o.groups.iter().enumerate() {
                        let mut r = match exact.get(&gi) {
                            None => row_of(&ctx, &g.rf, &g.path, WhereMode::Near),
                            Some((kind, searchable)) => {
                                let mut r = row_of(&ctx, &g.rf, &g.path, WhereMode::Exact);
                                r.kind = Some(kind);
                                r.searchable = Some(*searchable);
                                r
                            }
                        };
                        r.matched = Some(g.score);
                        r.of = Some(of);
                        rows.push(r);
                    }
                }
            }
        }
    }
    let truncation = budget_cut.then_some(Truncation::Budget);
    // The hint goes in with the rest: a page is measured as it is sent.
    Ok(envelope(
        &ctx,
        c.mode,
        echo_blob,
        complete,
        truncation,
        skipped,
        rows,
        note,
        skipped_hint,
        page,
    ))
}

/// Places at which a near blob target is read before giving up.
const NEAR_TARGET_READS: usize = 256;

enum NearTarget {
    Content(Vec<u8>),
    NotVisible,
    Cut,
}

/// A near blob target's content, read only through its first visible,
/// searchable occurrence in canonical order over every visible ref (not
/// the scope: the target is what is compared, the scope is where). No
/// visible occurrence is the uniform empty answer; only path-only ones is
/// `not_text` with the first one's reason.
fn near_target(
    ctx: &Ctx,
    id: &ExactId,
    cancel: &CancelToken,
    skipped: &mut Vec<Skipped>,
    m: &mut Meter,
) -> Result<NearTarget, ToolError> {
    let everywhere = ctx.all_refs_scope(None);
    let mut content = None;
    let mut first_err: Option<ToolError> = None;
    // What cannot be read: the same blob is as unreadable at its other
    // paths, unless the content rules look at the path.
    let mut unreadable = HashSet::new();
    let mut reads = 0usize;
    let scan = exact_scan(ctx, &everywhere, id, None, cancel, &mut |rf, item| {
        let like = (ctx.repo_of(rf), item.kind.as_str(), item.verdict.reason());
        if content.is_some() || unreadable.contains(&like) || reads > NEAR_TARGET_READS {
            return Ok(());
        }
        reads += 1;
        match ctx.file_content(rf, item) {
            Ok(c) => content = Some(c),
            Err(e) if matches!(e.code, ErrorCode::NotText | ErrorCode::NotAFile) => {
                if item.verdict.reason() != Some("unclassified") {
                    unreadable.insert(like);
                }
                first_err.get_or_insert(e);
            }
            Err(e) => return Err(e),
        }
        Ok(())
    })?;
    m.listed = m.listed.saturating_add(scan.charged);
    if let Some(c) = content {
        return Ok(NearTarget::Content(c));
    }
    if reads > NEAR_TARGET_READS {
        skipped.push(Skipped::new(
            "budget",
            SkipScope::default(),
            "target",
            "the target was not text at the first places it was read; name it as a file \
             (repo, ref, path)"
                .to_string(),
        ));
        return Ok(NearTarget::Cut);
    }
    if scan.cut {
        // A cut scan that found no readable occurrence cannot tell.
        skipped.extend(scan.skipped);
        return Ok(NearTarget::Cut);
    }
    match first_err {
        // Every visible occurrence is path-only.
        Some(e) => Err(e),
        None => Ok(NearTarget::NotVisible),
    }
}

#[allow(clippy::too_many_arguments)]
fn envelope(
    ctx: &Ctx,
    mode: WhereMode,
    blob: Option<String>,
    mut complete: bool,
    mut truncation: Option<Truncation>,
    skipped: Vec<Skipped>,
    mut rows: Rows,
    query_note: Option<&'static str>,
    skipped_hint: Option<String>,
    page: Option<crate::page::Asked<'_>>,
) -> Envelope<WhereOut> {
    rows.keep();
    let occurrence_count = rows.count;
    let mut rows = rows.first;
    let k_cut = occurrence_count > rows.len() as u64;
    if k_cut {
        complete = false;
        truncation.get_or_insert(Truncation::KLimit);
    }
    let b = ctx.budgets();
    let mut used = crate::meta::note_bytes(query_note);
    // The rows `k` left.
    let all = rows.len();
    let mut keep = all;
    for (n, r) in rows.iter_mut().enumerate() {
        // Only now: until here the whole path is part of a row's key.
        (r.path, r.path_cut) = cut_path(&r.path);
        used += serde_json::to_vec(r).map_or(0, |v| v.len()) + 1;
        if used > b.response_bytes {
            keep = n;
            break;
        }
    }
    rows.truncate(keep);
    // The answer of the first `n` rows; `occurrence_count` is of the rows
    // found, whatever the page holds.
    let answer = |n: usize| {
        let (mut complete, mut truncation, mut skipped) = (complete, truncation, skipped.clone());
        let cap_cut = n < all;
        if cap_cut {
            complete = false;
            if matches!(truncation, None | Some(Truncation::KLimit)) {
                truncation = Some(Truncation::Cap);
            }
        }
        for r in rows[..n].iter().filter(|r| r.path_cut) {
            let at = SkipScope {
                repo: Some(r.repo.clone()),
                ref_name: Some(r.ref_name.clone()),
            };
            skipped.push(long_paths_skip(at, 1));
            complete = false;
        }
        let hint = truncation.map(|t| match t {
            Truncation::KLimit => "more occurrences: raise k, or narrow scope or refs",
            Truncation::Budget => "see skipped[] for what was not checked; narrow scope or refs",
            // With both cuts a lower `k` shows no more. A frozen arm keeps its
            // hint, as it keeps naming one cut.
            Truncation::Cap if k_cut && ctx.names_every_cut() => {
                "response size cap: narrow scope or refs"
            }
            Truncation::Cap => "response size cap: lower k, or narrow scope or refs",
            Truncation::RepoCap => "per-repo limit",
        });
        let mut env = Envelope::of(
            ctx,
            complete,
            truncation.map(|kind| {
                TruncationReason::new(kind, hint.unwrap_or_default())
                    .and(Truncation::KLimit, k_cut)
                    .and(Truncation::Cap, cap_cut)
            }),
            skipped,
            WhereOut {
                mode,
                blob: blob.clone(),
                occurrence_count,
                occurrences: rows[..n].to_vec(),
            },
        );
        // R121: no occurrence anywhere in scope is an absence answer.
        env.absence(occurrence_count == 0);
        env.query_note = query_note;
        // Before the page is measured: the facts print it.
        env.skipped_hint = skipped_hint.clone();
        env
    };
    // Every row is of a ref in the call's scope, so a page of fewer rows
    // is over nothing the whole answer is not.
    let n = match page {
        Some(asked) => {
            crate::tools::rows_that_fit(rows.len(), |n| {
                crate::page::fits("where_else", asked, &answer(n))
            })
            .0
        }
        None => rows.len(),
    };
    answer(n)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn snippet_check_counts_overlapping_starts() {
        let c = SnippetCheck {
            needle: b"a\na".to_vec(),
        };
        assert_eq!(c.check(b"a\na\na").unwrap().lines, vec![1, 2]);
        assert_eq!(c.check(b"xa\nay\n").unwrap().lines, vec![1]);
        assert!(c.check(b"a\nb\na").is_none());
        let one = SnippetCheck {
            needle: b"aa".to_vec(),
        };
        assert_eq!(one.check(b"aaa\naa").unwrap().lines, vec![1, 2]);
    }

    #[test]
    fn fingerprints_depend_on_the_target_alone() {
        let a = b"  short\n\tpackage main\nfunc NewHttpClient(base string) *HttpClient {\n\
                  ------------\nfunc NewHttpClient(base string) *HttpClient {  \n";
        let f = near_fingerprints(a);
        // Trimmed, deduplicated, >= 12 bytes, with an alphanumeric.
        assert_eq!(f.len(), 2, "{f:?}");
        assert!(f.contains(&"package main".to_string()));
        assert_eq!(near_fingerprints(a), f);
        // Order of lines does not change the set.
        let b = b"func NewHttpClient(base string) *HttpClient {\npackage main\n";
        let mut g = near_fingerprints(b);
        let mut f2 = f.clone();
        g.sort();
        f2.sort();
        assert_eq!(g, f2);
        // At most NEAR_FINGERPRINTS, the same subset for any line order.
        let many: String = (0..100).map(|i| format!("line number {i:04}\n")).collect();
        let rev: String = (0..100)
            .rev()
            .map(|i| format!("line number {i:04}\n"))
            .collect();
        let x = near_fingerprints(many.as_bytes());
        assert_eq!(x.len(), NEAR_FINGERPRINTS);
        assert_eq!(x, near_fingerprints(rev.as_bytes()));
        assert_eq!(near_threshold(32), 16);
        assert_eq!(near_threshold(5), 3);
    }

    #[test]
    fn near_check_needs_half_the_fingerprints() {
        let fps: HashMap<Vec<u8>, usize> = ["alpha line one", "beta line two", "gamma line 3"]
            .iter()
            .enumerate()
            .map(|(i, s)| (s.as_bytes().to_vec(), i))
            .collect();
        let c = NearCheck { fps, threshold: 2 };
        let m = c
            .check(b"  alpha line one\nx\n\tbeta line two\r\nalpha line one\n")
            .unwrap();
        assert_eq!(m.score, 2);
        assert_eq!(m.lines, vec![1, 3, 4]);
        assert!(c.check(b"alpha line one\nalpha line one!\n").is_none());
    }
}
