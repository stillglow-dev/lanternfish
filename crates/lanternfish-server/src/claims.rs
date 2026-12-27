//! `verify_claims` (design `docs/design/agent-tools.md` §2): check a batch
//! of typed claims about repos against the engine's facts, with a verdict,
//! a reason code from a closed vocabulary, minimal cited evidence, and a
//! check of the agent's own citation.
//!
//! **Verdicts are lopsided on purpose (§1.1).** `supported` needs one
//! positive witness the engine holds. `contradicted` needs a complete
//! negative (an exhaustive run over the claimed `(repo, ref)` with nothing
//! skipped and nothing path-only that could hold the subject; or a graph
//! with a snapshot for the ref, no module reason and no unmodelled text
//! mention) or a definite counter-witness (a definite exposure, a resolved
//! version outside the range). Everything else is `unverifiable` with a
//! code from [`REASON_CODES`]. Transitive `depends_on` and every `vendors`
//! claim are never `contradicted`.
//! A verdict that rests on there being no other row (every version is
//! inside, none is, nothing declares it) is `unverifiable` /
//! `model_incomplete` when the ref's indirect packages are not all in the
//! graph, or a dependency file of it gave no module
//! ([`indirect::unread`]); one that a found row settles stands. Not
//! on the frozen deps arms.
//!
//! **Leaks (§1.2).** Every fact comes from a post-ACL entry point of one
//! [`Ctx`]: [`Ctx::run`], [`Ctx::tree`], [`where_else`] pinned to the same
//! snapshot, and the `lanternfish_deps` query and fact functions with a
//! [`Visible::Refs`] that is the caller's view **less the claimed repo's
//! other refs** (a strict subset of the view, so a claim is answered from
//! the claimed ref alone and nothing hidden enters). A hidden repo, ref or
//! path reads exactly like an absent one: `unknown_target` with one fixed
//! reason text. Reasons are fixed templates filled only with caller strings
//! and visible names; no error detail or stored diagnostic text is
//! forwarded. Claims keep their input order; nothing is ranked.
//!
//! **Cost (§1.3, §2.6).** At most [`MAX_CLAIMS`] claims. Content runs share
//! one verification-byte budget per call (the batch cap): the post-ACL
//! `verified_bytes` of every run are summed in input order, and once the
//! sum reaches the cap every later claim that needs a run is
//! `unverifiable` / `budget` (a claim's own run may cross the cap, so the
//! call verifies at most the cap plus one run's budget). Tree listings are
//! charged in entries against `listing_entries`. A run that is not complete
//! is `budget`, never a negative. `budget` and `cap` make the envelope
//! `complete: false`; every other `unverifiable` is a finished answer.
//!
//! **Graph coverage (D104).** The graph covers the refs it was built
//! from, as they were then. A claim whose ref has no snapshot, or a
//! snapshot of another commit than the one served, is `unverifiable` /
//! `no_dep_graph`. Once any claim read the graph, the caller's visible
//! refs it does not cover (over the whole view, as the `lf_deps_*` tools
//! count them; never a hidden ref) are one aggregate `no_dep_graph` entry
//! in `skipped[]`, and the envelope is `complete: false`. Not on the
//! frozen deps arms.

// A claim's verdict is the error arm of its early exits on purpose.
#![allow(clippy::result_large_err)]

use std::collections::{BTreeMap, HashSet};

use lanternfish_deps::Coordinate;
use lanternfish_deps::Scope as DepScope;
use lanternfish_deps::facts::serve as facts;
use lanternfish_deps::facts::{indirect, manifests};
use lanternfish_deps::model::{DepSource, SDK_BASELINE, is_of_sdk};
use lanternfish_deps::query::{
    self, DependenciesOut, EdgeOut, Filters, IMPACT_DEFAULT_SCOPES, ImpactOut, Visible, cite,
    parse_coordinate,
};
use lanternfish_deps::version::Asked;
use regex::bytes::Regex;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::admission::{CancelToken, Class};
use crate::core::{Core, Ctx, RunOpts, SearchOutcome, Shown};
use crate::deps::DepsDb;
use crate::error::{ErrorCode, ToolError};
use crate::meta::starts::AT_CLAIM;
use crate::meta::{Envelope, SkipScope, Skipped, Truncation, TruncationReason};
use crate::principal::Principal;
use crate::program::{Filter, FilterGroup, Program};
use crate::search_code::{ScopeArg, SearchCodeArgs, Syntax, compile_unscoped as compile, cut_cite};
use crate::trees::ItemKind;
use crate::visibility::RefHandle;
use crate::where_else::{FileTarget, Meter, Target, WhereArgs, WhereMode, where_else_metered};

/// The tool name.
pub const NAME: &str = "verify_claims";
/// Most claims per call [T].
pub const MAX_CLAIMS: usize = 25;
/// Most bytes of a reason line.
pub const MAX_REASON_BYTES: usize = 160;
/// Most evidence citations per claim.
pub const MAX_EVIDENCE: usize = 3;
/// Most `qualifiers.values` rows of `resolved_version_in_range`.
pub const MAX_VALUES: usize = 5;
/// Most bytes of the concise text body.
pub const MAX_CONCISE_BYTES: usize = 32 << 10;
/// Most bytes of the structured results.
pub const MAX_STRUCTURED_BYTES: usize = 96 << 10;
/// Row limit of the graph queries a claim makes; a query cut at it is
/// `unverifiable` / `cap`.
const GRAPH_LIMIT: usize = 100_000;
/// Depth of the transitive walk ([`crate::deps::MAX_DEPTH`]).
const WALK_DEPTH: usize = crate::deps::MAX_DEPTH;
/// What one transitive walk (`resolve` + `impact` over the graph) is
/// charged against [`crate::admission::Budgets::graph_units`] [T]: a fixed
/// weight, never the size of the graph it scans (which holds hidden
/// content), so at most `graph_units / ROUTE_WALK_UNITS` walks run per call.
pub const ROUTE_WALK_UNITS: u64 = 2_000_000;

/// The closed reason vocabulary (design §2.4): `(verdict, code)`.
pub const REASON_CODES: [(&str, &str); 32] = [
    ("supported", "match"),
    ("supported", "edge"),
    ("supported", "path"),
    ("supported", "fact_inside"),
    ("supported", "exposed"),
    ("supported", "published"),
    ("supported", "copy"),
    ("contradicted", "no_match_complete"),
    ("contradicted", "no_edge_complete"),
    ("contradicted", "exposure_mismatch"),
    ("contradicted", "fact_outside"),
    ("contradicted", "not_exposed"),
    ("contradicted", "not_published_complete"),
    ("unverifiable", "unknown_target"),
    ("unverifiable", "invalid_claim"),
    ("unverifiable", "budget"),
    ("unverifiable", "cap"),
    ("unverifiable", "path_only_in_scope"),
    ("unverifiable", "no_dep_graph"),
    ("unverifiable", "model_incomplete"),
    ("unverifiable", "unmodelled_mention"),
    ("unverifiable", "route_drops"),
    ("unverifiable", "route_unchecked"),
    ("unverifiable", "exposure_unknown"),
    ("unverifiable", "no_fact"),
    ("unverifiable", "fact_maybe"),
    ("unverifiable", "fact_unresolved"),
    ("unverifiable", "publication_not_found"),
    ("unverifiable", "no_copy_found"),
    ("unverifiable", "perm_stale"),
    ("unverifiable", "setup_skipped"),
    ("unverifiable", "index_stale"),
];

/// The one reason text of `index_stale` (index-lag port A5): the claimed
/// ref, or a ref the graph read, is behind what was synced from its code
/// host, or not indexed yet. Names nothing beyond the claim's own target.
pub const INDEX_STALE_REASON: &str = "the index is behind the code host for a ref this answer \
     rests on (see skipped[] and index_lag_s); re-check after the index catches up";

/// The one reason text of `perm_stale`. Host-level only: it never names a
/// repo or ref the graph touched.
pub const PERM_STALE_REASON: &str = "permissions for a code host are stale or not yet \
     probed (see skipped[] perm_stale): a ref this negative rests on may be hidden; re-check \
     after the next permission sync";

/// The one reason text of `setup_skipped` (R175). Names no directory.
pub const SETUP_SKIPPED_REASON: &str = "the setup that configured this server skipped \
     directories that may hold repositories (see skipped[] setup_skipped): a repository this \
     negative rests on may not be searched";

/// The one reason text of `unknown_target`, whatever is hidden or absent.
pub const UNKNOWN_TARGET: &str = "repo or ref not found";

/// Path-only reasons that may hide text: they block `contradicted` (and a
/// `search_sets` false).
///
/// `excluded_by_config` (a `never_index_content` glob) blocks too: the
/// file's content was never indexed, so it could hold the text, and an
/// absence cannot be asserted over it (docs/design/content-rules.md §7).
/// So does `binary` (R122, absence audit A2): a NUL in the first bytes is
/// also what UTF-16 text and some logs and exports look like. `symlink`,
/// `submodule` and `unsupported_mode` hold no content and do not block.
/// `deps_union` uses this list too.
pub(crate) const BLOCKING_PATH_ONLY: [&str; 5] = [
    "binary",
    "file_too_large",
    "excluded_by_config",
    "lfs_pointer",
    "unclassified",
];

/// Build files the `depends_on` text belt searches (every ecosystem the
/// graph reads; broad on purpose: a hit only ever makes a claim
/// `unverifiable`).
const BUILD_FILES: &str = r"(?i)(^|/)(pom\.xml|[^/]*\.gradle|[^/]*\.gradle\.kts|[^/]*\.toml|[^/]*\.properties|package\.json|go\.mod|cargo\.toml|setup\.py|setup\.cfg|pipfile|requirements[^/]*\.txt|[^/]*\.(cs|fs|vb)proj|[^/]*\.props|[^/]*\.targets|packages\.config|build|build\.bazel|workspace|workspace\.bazel|module\.bazel|[^/]*\.bzl|\.gitmodules)$";

/// Diagnostic codes that do not make a snapshot's declarations incomplete.
/// `workspace-root` says that a project was found to be a member, and
/// `package-place` is about a package that has its row.
const HARMLESS_DIAGS: [&str; 3] = ["unpaired-gitlink", "workspace-root", "package-place"];

// ---------------------------------------------------------------------------
// Definition
// ---------------------------------------------------------------------------

/// The `tools/list` entry.
pub fn definition() -> Value {
    let s = |d: &str| json!({"type": "string", "description": d});
    let content = json!({
        "type": "object",
        "description": "contains: a search_code-shaped subject (literal by default with \
                        syntax pattern; with syntax zoekt, bare and content: terms are regexes \
                        unless regex: false, and regex: terms and repo:/file: values are always \
                        regexes)",
        "properties": {
            "query": s("the text, regex or query string"),
            "syntax": {"type": "string", "enum": ["pattern", "zoekt"], "default": "pattern"},
            "regex": {"type": "boolean"},
            "case_sensitive": {"type": "boolean",
                               "description": "default: true with syntax pattern; with syntax \
                                               zoekt, case:auto (each term is case-sensitive \
                                               iff it has an uppercase character outside a \
                                               regex escape) unless this or a case: term sets \
                                               it"},
            "scope": {"type": "object", "properties": {"path": s("path glob")},
                      "additionalProperties": false},
        },
        "required": ["query"],
        "additionalProperties": false,
    });
    let dep = json!({
        "type": "object",
        "description": "depends_on: coordinate eco:name[@range]; via direct|transitive|any; \
                        exposure compile|runtime|any; scope runtime|dev|build|all",
        "properties": {
            "coordinate": s("eco:name, optionally @range"),
            "via": {"type": "string", "enum": ["direct", "transitive", "any"], "default": "any"},
            "exposure": {"type": "string", "enum": ["compile", "runtime", "any"], "default": "any"},
            "scope": {"type": "string", "enum": ["runtime", "dev", "build", "all"], "default": "runtime"},
        },
        "required": ["coordinate"],
        "additionalProperties": false,
    });
    let rv = json!({
        "type": "object",
        "description": "resolved_version_in_range: the statically resolved build version",
        "properties": {
            "coordinate": s("eco:name"),
            "range": s("version range in the ecosystem's grammar"),
            "module": s("a module's manifest path or directory"),
            "quantifier": {"type": "string", "enum": ["all", "any"], "default": "all"},
            "include_lock_only": {"type": "boolean", "default": true,
                "description": "count indirect packages too. Where the graph does not hold them all (npm, Cargo, Maven, no lockfile), a claim about every version is then unverifiable; false checks direct dependencies only"},
        },
        "required": ["coordinate", "range"],
        "additionalProperties": false,
    });
    let exposes = json!({
        "type": "object",
        "description": "exposes: the artifact publication, published from repo@ref, passes dependency to its consumers",
        "properties": {
            "publication": s("eco:name the repo publishes"),
            "dependency": s("eco:name"),
            "exposure": {"type": "string", "enum": ["compile", "runtime", "any"], "default": "any"},
        },
        "required": ["publication", "dependency"],
        "additionalProperties": false,
    });
    let publishes = json!({
        "type": "object",
        "description": "publishes: the repo publishes this coordinate",
        "properties": {"coordinate": s("eco:name")},
        "required": ["coordinate"],
        "additionalProperties": false,
    });
    let vendors = json!({
        "type": "object",
        "description": "vendors: exactly one of source (repo@ref:path copied here), snippet \
                        (≤ 4 KiB) or coordinate (a git submodule)",
        "properties": {
            "source": s("repo@ref:path"),
            "snippet": s("literal text"),
            "coordinate": s("git-submodule:<url> or eco:name"),
        },
        "additionalProperties": false,
    });
    let claim = json!({
        "type": "object",
        "properties": {
            "id": s("echoed back (default: the claim's index)"),
            "repo": s("host/owner/name, optionally @ref (default: the default branch)"),
            "kind": {"type": "string", "enum": ["contains", "depends_on", "resolved_version_in_range",
                                                "exposes", "publishes", "vendors"]},
            "subject": {"description": "kind-specific", "anyOf": [content, dep, rv, exposes, publishes, vendors]},
            "cite": s("your own citation repo@ref:path#Lline (checked, never changes the verdict)"),
        },
        "required": ["repo", "kind", "subject"],
        "additionalProperties": false,
    });
    json!({
        "name": NAME,
        "title": "Verify claims",
        "description": format!(
            "Check your draft answer's claims before you submit: up to {MAX_CLAIMS} typed claims \
             about repos (contains, depends_on, resolved_version_in_range, exposes, publishes, \
             vendors), each answered supported (with cited evidence), contradicted (only on a \
             complete negative or a definite counter-witness) or unverifiable with a reason code. \
             unverifiable is not contradicted: it says what the engine could not settle. A \
             transitive depends_on is never contradicted; route_drops names the hop that loses \
             the dependency. cite is checked: not_evidence comes with better_cite.\nExamples:\n\
             {{\"claims\": [{{\"repo\": \"host/acme/app\", \"kind\": \"contains\", \"subject\": {{\"query\": \"RetryPolicy\"}}}}]}}\n\
             {{\"claims\": [{{\"repo\": \"host/acme/app@main\", \"kind\": \"depends_on\", \"subject\": {{\"coordinate\": \"maven:org.example:codec\", \"via\": \"direct\"}}, \"cite\": \"host/acme/app@main:svc/pom.xml#L41\"}}]}}\n\
             {{\"claims\": [{{\"repo\": \"host/acme/api\", \"kind\": \"resolved_version_in_range\", \"subject\": {{\"coordinate\": \"npm:lodash\", \"range\": \">=4.17.21\"}}}}]}}"
        ),
        "inputSchema": {
            "type": "object",
            "properties": {
                "claims": {"type": "array", "items": claim, "minItems": 1, "maxItems": MAX_CLAIMS},
                "snapshot": s("snapshot token from an earlier response (pins the view)"),
                "response_format": {"type": "string", "enum": ["concise", "detailed"], "default": "concise",
                    "description": "text rendering: one line per claim, or the full envelope"},
            },
            "required": ["claims"],
            "additionalProperties": false,
        },
        "annotations": {"title": "Verify claims", "readOnlyHint": true, "destructiveHint": false,
                        "idempotentHint": true, "openWorldHint": false},
    })
}

/// The instructions bullet.
pub const INSTRUCTIONS: &str = "\n- verify_claims checks your draft answer's claims (contains, \
depends_on, resolved_version_in_range, exposes, publishes, vendors) before you submit: \
supported comes with evidence, contradicted only from a complete negative or a definite \
counter-witness; unverifiable is not contradicted (the reason code says what was not settled). \
Exposure decides what consumers inherit: dropped, bundled and not_transitive are not \
inherited; transitive_runtime is inherited at run time only.";

// ---------------------------------------------------------------------------
// Arguments and results
// ---------------------------------------------------------------------------

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct Args {
    claims: Vec<Value>,
    snapshot: Option<String>,
    #[allow(dead_code)]
    response_format: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct ClaimIn {
    /// Echoed from the raw claim (so a malformed claim keeps its id).
    #[allow(dead_code)]
    id: Option<String>,
    repo: String,
    kind: String,
    subject: Value,
    cite: Option<String>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct PathScope {
    path: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct ContainsSubject {
    query: String,
    #[serde(default)]
    syntax: Syntax,
    regex: Option<bool>,
    case_sensitive: Option<bool>,
    scope: Option<PathScope>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct DependsSubject {
    coordinate: String,
    via: Option<String>,
    exposure: Option<String>,
    scope: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct RangeSubject {
    coordinate: String,
    range: String,
    module: Option<String>,
    quantifier: Option<String>,
    include_lock_only: Option<bool>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct ExposesSubject {
    publication: String,
    dependency: String,
    exposure: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct CoordSubject {
    coordinate: String,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct VendorsSubject {
    source: Option<String>,
    snippet: Option<String>,
    coordinate: Option<String>,
}

/// One claim's answer.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct ClaimOut {
    /// The caller's id, or the claim's index.
    pub id: String,
    /// The kind (as given).
    pub kind: String,
    /// The repo: the visible repo id, or the caller's string.
    pub repo: String,
    /// The resolved full ref name, when visible.
    #[serde(rename = "ref", skip_serializing_if = "Option::is_none")]
    pub ref_name: Option<String>,
    /// supported | contradicted | unverifiable.
    pub verdict: &'static str,
    /// From [`REASON_CODES`].
    pub reason_code: &'static str,
    /// One line, at most [`MAX_REASON_BYTES`].
    pub reason: String,
    /// At most [`MAX_EVIDENCE`] citations, every one visible.
    pub evidence: Vec<String>,
    /// ok | not_evidence | not_found (with a `cite`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cite_check: Option<&'static str>,
    /// The minimal witness, when the cite is not one.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub better_cite: Option<String>,
    /// Kind-specific qualifiers.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub qualifiers: Option<Value>,
}

/// A verdict before the claim's echo fields are attached.
#[derive(Debug, Clone)]
struct V {
    verdict: &'static str,
    code: &'static str,
    reason: String,
    evidence: Vec<String>,
    /// Further citations a `cite` may name to be `ok` (chains, hops).
    accept: Vec<String>,
    qualifiers: Option<Value>,
}

impl V {
    fn new(verdict: &'static str, code: &'static str, reason: impl Into<String>) -> Self {
        debug_assert!(REASON_CODES.contains(&(verdict, code)), "{verdict} {code}");
        V {
            verdict,
            code,
            reason: reason.into(),
            evidence: Vec::new(),
            accept: Vec::new(),
            qualifiers: None,
        }
    }
    fn sup(code: &'static str, reason: impl Into<String>) -> Self {
        V::new("supported", code, reason)
    }
    fn con(code: &'static str, reason: impl Into<String>) -> Self {
        V::new("contradicted", code, reason)
    }
    fn unv(code: &'static str, reason: impl Into<String>) -> Self {
        V::new("unverifiable", code, reason)
    }
    fn ev(mut self, e: impl IntoIterator<Item = String>) -> Self {
        for c in e {
            if !self.evidence.contains(&c) && self.evidence.len() < MAX_EVIDENCE {
                self.evidence.push(c);
            }
        }
        self
    }
    fn acc(mut self, e: impl IntoIterator<Item = String>) -> Self {
        self.accept.extend(e);
        self
    }
    fn q(mut self, v: Value) -> Self {
        self.qualifiers = Some(v);
        self
    }
}

fn budget_v() -> V {
    V::unv(
        "budget",
        "the call's verification budget ran out before this claim was settled",
    )
}

/// Why no claim that rests on a missing row is settled over the graph of
/// another version.
const OUTDATED: &str = "the dependency graph was built by an older version and may miss \
                        declarations without saying so; it has to be rebuilt";

/// The verdict of a claim that rests on no other row, over a ref whose
/// indirect packages are not all in the graph.
fn indirect_gap_v(at: &str) -> V {
    V::unv(
        "model_incomplete",
        format!("the graph does not hold every indirect package of {at}; one may differ"),
    )
}

/// No parser reads Bazel files, so a missing row settles nothing.
fn no_bazel_v() -> V {
    V::unv(
        "model_incomplete",
        "Bazel files are not read, so the graph has nothing on a Bazel module",
    )
}

fn invalid_v(why: &str) -> V {
    V::unv("invalid_claim", format!("invalid claim: {why}"))
}

fn no_graph_v(repo: &str, rf: &str) -> V {
    V::unv(
        "no_dep_graph",
        format!(
            "no dependency graph for {}; the graph covers the refs it was built from",
            short(repo, rf)
        ),
    )
}

/// The claimed ref has a snapshot, but of another commit than the one
/// the index serves: the graph's facts about it are not the served ref's.
fn stale_graph_v(repo: &str, rf: &str) -> V {
    V::unv(
        "no_dep_graph",
        format!(
            "{} has changed since the dependency graph was built",
            short(repo, rf)
        ),
    )
}

/// `repo@shortref`.
fn short(repo: &str, rf: &str) -> String {
    format!("{repo}@{}", rf.strip_prefix("refs/heads/").unwrap_or(rf))
}

/// Cut `s` to at most `max` bytes on a char boundary, with an ellipsis.
fn cut(s: &str, max: usize) -> String {
    if s.len() <= max {
        return s.to_string();
    }
    let mut end = max.saturating_sub('…'.len_utf8());
    while !s.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}…", &s[..end])
}

/// The `why` of an `invalid_claim` reason for a subject the parser
/// refuses: "code: detail (hint)". A hint is never cut: when the whole
/// reason would pass [`MAX_REASON_BYTES`], the hint's quoted rewrite is
/// left out ([`crate::qs::hint_without_rewrite`]), and if that is still
/// too long the hint is left out. Only the detail can still be cut
/// ([`cut`]), when it alone is too long.
fn refusal_why(code: &str, detail: Option<&str>, hint: Option<&str>) -> String {
    let head = match detail {
        Some(d) => format!("{code}: {d}"),
        None => code.to_string(),
    };
    let fits = |h: &str| {
        let why = format!("{head} ({h})");
        ("invalid claim: ".len() + why.len() <= MAX_REASON_BYTES).then_some(why)
    };
    hint.and_then(|h| fits(h).or_else(|| crate::qs::hint_without_rewrite(h).and_then(fits)))
        .unwrap_or(head)
}

// ---------------------------------------------------------------------------
// The call
// ---------------------------------------------------------------------------

/// The resolved target of a claim.
struct Tgt {
    rf: RefHandle,
    id: String,
    ref_name: String,
}

/// Per-call state: the context, the shared budgets and the skips.
/// `search_sets` dep terms reuse it ([`Call::new`], [`Call::depends_on_ref`])
/// so a set query and its claims share one budget.
pub(crate) struct Call<'a> {
    core: &'a Core,
    p: &'a Principal,
    ctx: &'a Ctx,
    db: Option<&'a DepsDb>,
    cancel: CancelToken,
    /// Σ post-ACL verified bytes of every run so far.
    pub(crate) spent: u64,
    /// Σ tree entries listed so far.
    pub(crate) listed: u64,
    /// Σ graph work units so far (`Budgets::graph_units`).
    pub(crate) graph: u64,
    skipped: Vec<Skipped>,
    /// The caller's `(repo, ref)` pairs.
    pairs: HashSet<(String, String)>,
    /// The graph coverage rule applies (D104): not on a frozen deps arm,
    /// whose answers stay as they were.
    coverage: bool,
    /// Whether a claim read the graph (a call that never did has nothing
    /// to disclose about it).
    graph_read: bool,
    /// The caller's visible refs the graph does not cover, loaded on the
    /// first graph read ([`crate::deps::uncovered_refs`]).
    uncovered: Option<HashSet<(String, String)>>,
    /// Whether another version built the graph, once looked up.
    outdated: Option<bool>,
}

/// A call-level failure (cancellation, internal): fails the whole call.
type Fatal = ToolError;

/// The `perm_stale` rule for negatives (merge of `lane/e2e`): under a
/// host-level `perm_stale` disclosure the view may lack refs the caller is
/// entitled to, so a `contradicted` that rests on post-ACL graph facts
/// (masked resolutions, publications, exposures, dev settlement read from
/// other refs) is `unverifiable` (`perm_stale`). A content negative
/// (`no_match_complete`) reads only the claimed ref, which was resolved as
/// visible; an under-grant hides whole refs, never part of a visible one,
/// so it stays definite. R175: a `setup_skipped` disclosure is the same
/// kind of shortfall (whole repositories missing from the view) and
/// answers `unverifiable` (`setup_skipped`) under the same rule;
/// `perm_stale` wins when both are present.
fn stale_guard(ctx: &Ctx, v: V) -> V {
    if v.verdict != "contradicted" || v.code == "no_match_complete" {
        return v;
    }
    let (code, reason) = if ctx.view().perm_stale().is_some() {
        ("perm_stale", PERM_STALE_REASON)
    } else if ctx.view().setup_skipped().is_some() {
        ("setup_skipped", SETUP_SKIPPED_REASON)
    } else {
        return v;
    };
    V {
        verdict: "unverifiable",
        code,
        reason: reason.to_string(),
        ..v
    }
}

/// The index-lag rule for negatives (index-lag port A5, scoped by review
/// item 4): a `contradicted` must not rest on content the index has not
/// caught up with. It rests on the claimed ref (its content, or its graph
/// snapshot: declarations, publications, build facts are read for that
/// ref only, `dvis` masking the rest), so it is `unverifiable` /
/// `index_stale` when that ref trails the store or its repo has a
/// repo-level lag (`sync_error`, `index_stale`). A graph negative also
/// rests on every other repo its evidence cites (a value-supplying line
/// of a fact chain, a declaring line elsewhere): any lag in one of those
/// repos blocks it too. Nothing else in the view does: no `contradicted`
/// code reads the whole view (a transitive route is never `contradicted`;
/// a publisher lookup only feeds `unverifiable` codes). Only the
/// principal's own view is consulted. No time bound applies (the design
/// decision on the 30 s bound concerns search `complete`).
///
/// A `supported` verdict over the same lag keeps its verdict (its
/// evidence is a witness that exists at the served commit, named by the
/// cites) but is never silent about it: `qualifiers.index_stale` is
/// `true` (review item 6; additive).
fn lag_guard(ctx: &Ctx, t: &Tgt, mut v: V) -> V {
    if v.verdict != "contradicted" && v.verdict != "supported" {
        return v;
    }
    let view = ctx.view();
    let lags = view.ref_may_lag(&t.id, &t.ref_name)
        || v.evidence
            .iter()
            .chain(v.accept.iter())
            .filter_map(|c| c.split_once('@').map(|(repo, _)| repo))
            .any(|repo| repo != t.id && view.repo_may_lag(repo));
    if !lags {
        return v;
    }
    if v.verdict == "supported" {
        let mut q = match v.qualifiers.take() {
            Some(Value::Object(m)) => m,
            _ => serde_json::Map::new(),
        };
        q.insert("index_stale".into(), Value::Bool(true));
        v.qualifiers = Some(Value::Object(q));
        return v;
    }
    V {
        verdict: "unverifiable",
        code: "index_stale",
        reason: INDEX_STALE_REASON.to_string(),
        ..v
    }
}

fn index_stale_v() -> V {
    V::unv("index_stale", INDEX_STALE_REASON)
}

fn fatal(e: &ToolError) -> bool {
    matches!(e.code, ErrorCode::Cancelled | ErrorCode::Internal)
}

/// Run `verify_claims` for `p`. `db` is the deps arm's graph.
pub fn call(
    core: &Core,
    db: Option<&DepsDb>,
    p: &Principal,
    args: &Value,
    cancel: CancelToken,
) -> Result<Value, ToolError> {
    let a: Args = serde_json::from_value(match args {
        Value::Null => json!({}),
        v => v.clone(),
    })
    .map_err(|e| {
        ToolError::new(ErrorCode::InvalidArgument)
            .detail(e.to_string())
            .hint("see the tool's input schema")
    })?;
    if a.claims.is_empty() || a.claims.len() > MAX_CLAIMS {
        return Err(ToolError::new(ErrorCode::InvalidArgument)
            .detail(format!("claims must hold 1..={MAX_CLAIMS} claims"))
            .hint("split the claims over several calls"));
    }
    let ctx = core.begin(p, a.snapshot.as_deref())?;
    let mut c = Call::new(core, db, p, &ctx, cancel);
    let mut results = Vec::with_capacity(a.claims.len());
    for (i, raw) in a.claims.iter().enumerate() {
        results.push(c.claim(i, raw)?);
    }
    let concise = args.get("response_format").and_then(Value::as_str) != Some("detailed");
    let over_budget = |rs: &[ClaimOut]| rs.iter().any(|r| r.reason_code == "budget");
    // Before the cap: it may turn every budget claim into a cap one.
    let budget_cut = over_budget(&results);
    let query_note = a.claims.iter().find_map(crate::meta::query_note_in);
    let capped = cap(&mut results, concise, crate::meta::note_bytes(query_note));
    let budget = over_budget(&results);
    let reason = cut_reason(budget, budget_cut, capped);
    let mut skipped = std::mem::take(&mut c.skipped);
    // D104: verdicts drawn from the graph rest on the refs it covers; a
    // visible ref it does not cover is disclosed, as by the deps tools.
    let short = c.graph_shortfall()?;
    let whole = short.is_empty();
    skipped.extend(short);
    serde_json::to_value(Envelope {
        query_note,
        ..Envelope::of(&ctx, reason.is_none() && whole, reason, skipped, results)
    })
    .map_err(|_| ToolError::internal())
}

/// Why the answer is short: `budget` when a claim shown says so, else
/// `cap`; each names the other when it cut too. `budget_cut`: a claim ran
/// out of budget, shown or since turned into a `cap` one.
fn cut_reason(budget: bool, budget_cut: bool, capped: bool) -> Option<TruncationReason> {
    if budget {
        let hint = "the call's verification budget ran out: re-run the budget claims alone, or \
                    narrow their scope.path";
        Some(TruncationReason::new(Truncation::Budget, hint).and(Truncation::Cap, capped))
    } else if capped {
        let hint = "response size cap: re-run the cap claims in another call";
        Some(TruncationReason::new(Truncation::Cap, hint).and(Truncation::Budget, budget_cut))
    } else {
        None
    }
}

/// Turn trailing claims into `cap` until the results fit beside a note of
/// `note` bytes. Returns whether any was cut.
fn cap(results: &mut [ClaimOut], concise_text: bool, note: usize) -> bool {
    let over = |r: &[ClaimOut]| {
        let v = serde_json::to_value(r).unwrap_or(Value::Null);
        serde_json::to_vec(&v).map_or(usize::MAX, |b| b.len().saturating_add(note))
            > MAX_STRUCTURED_BYTES
            || (concise_text && concise(&v).len() + note > MAX_CONCISE_BYTES)
    };
    let mut cut_any = false;
    let mut i = results.len();
    while i > 0 && over(results) {
        i -= 1;
        let r = &mut results[i];
        r.verdict = "unverifiable";
        r.reason_code = "cap";
        r.reason = "the response size cap was reached before this claim".into();
        r.evidence.clear();
        r.cite_check = None;
        r.better_cite = None;
        r.qualifiers = None;
        cut_any = true;
    }
    cut_any
}

/// One claim's verdict, for a caller outside this module.
#[derive(Debug, Clone)]
pub(crate) struct Checked {
    pub(crate) verdict: &'static str,
    pub(crate) code: &'static str,
    pub(crate) evidence: Vec<String>,
}

/// The visible refs' tree items passing `keep` whose content is not
/// searchable: `(blocking, per reason)`. Paths that are not UTF-8 cannot be
/// matched against a path scope, so each counts as blocking.
pub(crate) fn path_only_counts(
    tree: &crate::trees::TreeListing,
    keep: &dyn Fn(&str) -> bool,
) -> (u64, BTreeMap<&'static str, u64>) {
    let mut block = 0u64;
    let mut info: BTreeMap<&'static str, u64> = BTreeMap::new();
    for i in &tree.items {
        if i.kind == ItemKind::Dir || !keep(&i.path) {
            continue;
        }
        if let Some(r) = i.verdict.reason() {
            if BLOCKING_PATH_ONLY.contains(&r) {
                block += 1;
            }
            *info.entry(r).or_default() += 1;
        }
    }
    block += tree.non_utf8.len() as u64;
    (block, info)
}

impl<'a> Call<'a> {
    /// A checker over `ctx` with fresh budgets.
    pub(crate) fn new(
        core: &'a Core,
        db: Option<&'a DepsDb>,
        p: &'a Principal,
        ctx: &'a Ctx,
        cancel: CancelToken,
    ) -> Self {
        let mut pairs = HashSet::new();
        for repo in ctx.visible_repos() {
            for rf in ctx.visible_refs(&repo) {
                let (r, n) = ctx.ref_name(&rf);
                pairs.insert((r.to_string(), n.to_string()));
            }
        }
        Call {
            core,
            p,
            ctx,
            db,
            cancel,
            spent: 0,
            listed: 0,
            graph: 0,
            skipped: Vec::new(),
            pairs,
            coverage: !core.toolset().arm().is_frozen_deps(),
            graph_read: false,
            uncovered: None,
            outdated: None,
        }
    }

    /// A `depends_on` claim about the visible ref `rf` (the `search_sets`
    /// dep term). Without a graph, `no_dep_graph`.
    pub(crate) fn depends_on_ref(
        &mut self,
        rf: RefHandle,
        subject: &Value,
    ) -> Result<Checked, ToolError> {
        let (id, name) = self.ctx.ref_name(&rf);
        let t = Tgt {
            rf,
            id: id.to_string(),
            ref_name: name.to_string(),
        };
        let v = if self.db.is_none() {
            V::unv("no_dep_graph", "this server has no dependency graph")
        } else {
            self.depends_on(&t, subject)?
        };
        let v = lag_guard(self.ctx, &t, stale_guard(self.ctx, v));
        Ok(Checked {
            verdict: v.verdict,
            code: v.code,
            evidence: v.evidence.into_iter().map(cut_cite).collect(),
        })
    }
}

impl Call<'_> {
    fn claim(&mut self, i: usize, raw: &Value) -> Result<ClaimOut, Fatal> {
        let echo_id = raw
            .get("id")
            .and_then(Value::as_str)
            .map_or_else(|| i.to_string(), str::to_string);
        let echo_kind = raw
            .get("kind")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string();
        let echo_repo = raw
            .get("repo")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string();
        let out = |repo: String, ref_name: Option<String>, v: V| ClaimOut {
            id: echo_id.clone(),
            kind: echo_kind.clone(),
            repo,
            ref_name,
            verdict: v.verdict,
            reason_code: v.code,
            reason: cut(&v.reason, MAX_REASON_BYTES),
            evidence: v.evidence.into_iter().map(cut_cite).collect(),
            cite_check: None,
            better_cite: None,
            qualifiers: v.qualifiers,
        };
        let c: ClaimIn = match serde_json::from_value(raw.clone()) {
            Ok(c) => c,
            Err(e) => {
                return Ok(out(echo_repo, None, invalid_v(&e.to_string())));
            }
        };
        let (repo_arg, ref_arg) = match c.repo.split_once('@') {
            Some((r, f)) => (r.to_string(), Some(f.to_string())),
            None => (c.repo.clone(), None),
        };
        let t = match self.target(&repo_arg, ref_arg.as_deref()) {
            Ok(t) => t,
            Err(v) => return Ok(out(repo_arg, None, v)),
        };
        let v = match c.kind.as_str() {
            "contains" => self.contains(&t, &c.subject)?,
            "depends_on" | "resolved_version_in_range" | "exposes" | "publishes" | "vendors"
                if self.db.is_none() && c.kind != "vendors" =>
            {
                V::unv("no_dep_graph", "this server has no dependency graph")
            }
            "depends_on" => self.depends_on(&t, &c.subject)?,
            "resolved_version_in_range" => self.in_range(&t, &c.subject)?,
            "exposes" => self.exposes(&t, &c.subject)?,
            "publishes" => self.publishes(&t, &c.subject)?,
            "vendors" => self.vendors(&t, &c.subject)?,
            other => invalid_v(&format!("unknown kind {other:?}")),
        };
        let v = lag_guard(self.ctx, &t, stale_guard(self.ctx, v));
        if v.code == "budget" {
            self.skipped.push(Skipped::new(
                "budget",
                SkipScope {
                    repo: Some(t.id.clone()),
                    ref_name: Some(t.ref_name.clone()),
                },
                "claims",
                "the claim was not settled within the call's budget: re-run it alone".into(),
            ));
        }
        let (cite_check, better) = match &c.cite {
            None => (None, None),
            Some(ci) => {
                let (chk, better) = self.check_cite(&t, &c.kind, &c.subject, &v, ci)?;
                (Some(chk), better)
            }
        };
        let mut o = out(t.id.clone(), Some(t.ref_name.clone()), v);
        o.cite_check = cite_check;
        o.better_cite = better;
        Ok(o)
    }

    /// Resolve the claimed repo and ref. Every hidden or absent target is
    /// the same `unknown_target`; syntax errors are `invalid_claim`.
    fn target(&self, repo: &str, rf: Option<&str>) -> Result<Tgt, V> {
        let unknown = || V::unv("unknown_target", UNKNOWN_TARGET);
        let r = match self.ctx.resolve_repo(repo) {
            Ok(r) => r,
            Err(e) if e.code == ErrorCode::InvalidRepo => {
                return Err(invalid_v("malformed repo id"));
            }
            // A5: a visible repo not indexed yet (the error is only minted
            // from the principal's own pending view).
            Err(e) if e.code == ErrorCode::RefNotIndexed => return Err(index_stale_v()),
            Err(_) => return Err(unknown()),
        };
        let h = match self.ctx.resolve_ref(&r, rf.unwrap_or("HEAD")) {
            Ok(h) => h,
            Err(e) if e.code == ErrorCode::InvalidRef => {
                return Err(invalid_v("malformed ref"));
            }
            Err(e) if e.code == ErrorCode::AmbiguousRef => {
                return Err(invalid_v("the ref names both a branch and a tag"));
            }
            // A5: a visible ref synced but not indexed yet (a policy drop
            // stays `unknown_target`: retrying will not help).
            Err(e) if e.code == ErrorCode::RefNotIndexed && e.hint.is_some() => {
                return Err(index_stale_v());
            }
            Err(_) => return Err(unknown()),
        };
        let (id, name) = self.ctx.ref_name(&h);
        Ok(Tgt {
            rf: h,
            id: id.to_string(),
            ref_name: name.to_string(),
        })
    }

    // -----------------------------------------------------------------------
    // Content runs
    // -----------------------------------------------------------------------

    fn over_budget(&self) -> bool {
        self.spent >= self.ctx.budgets().verify_bytes(Class::Batch)
    }

    /// Whether the call's graph work budget is spent.
    pub(crate) fn graph_over_budget(&self) -> bool {
        self.graph >= self.ctx.budgets().graph_units
    }

    fn charge_graph(&mut self, units: usize) {
        self.graph = self.graph.saturating_add(units as u64);
    }

    /// Run `prog` over the claimed ref. `None`: the shared budget is spent
    /// (nothing ran). A claim-level error is `Err(Ok(v))`.
    fn run(
        &mut self,
        t: &Tgt,
        prog: &Program,
        k: Option<usize>,
    ) -> Result<Option<SearchOutcome>, Result<V, Fatal>> {
        self.run_shown(t, prog, k, Some(Shown::FIRST))
    }

    /// [`Checker::run`], with the lines of a file that are wanted.
    #[allow(clippy::result_large_err)]
    fn run_shown(
        &mut self,
        t: &Tgt,
        prog: &Program,
        k: Option<usize>,
        shown: Option<Shown>,
    ) -> Result<Option<SearchOutcome>, Result<V, Fatal>> {
        if self.over_budget() {
            return Ok(None);
        }
        let scope = self
            .ctx
            .scope_where(
                Some(std::slice::from_ref(&t.id)),
                Some(std::slice::from_ref(&t.ref_name)),
                &|_| true,
            )
            .map_err(Err)?;
        let opts = RunOpts {
            k,
            class: if k.is_some() {
                Class::Interactive
            } else {
                Class::Batch
            },
            line_text: true,
            shown,
            cancel: self.cancel.clone(),
            per_repo_limit: None,
            post: None,
            rank: None,
        };
        match self.ctx.run(prog, &scope, &opts) {
            Ok(o) => {
                self.spent = self.spent.saturating_add(o.stats.verified_bytes);
                Ok(Some(o))
            }
            Err(e) if fatal(&e) => Err(Err(e)),
            Err(e) => Err(Ok(invalid_v(&format!(
                "the subject cannot run ({})",
                e.code.as_str()
            )))),
        }
    }

    /// Files of the claimed ref's tree passing `keep` whose content is not
    /// searchable: `(blocking, informational per reason)`; `None` when the
    /// listing budget is spent or the tree is too large to list.
    #[allow(clippy::type_complexity)]
    fn path_only(
        &mut self,
        t: &Tgt,
        keep: &dyn Fn(&str) -> bool,
    ) -> Result<Option<(u64, BTreeMap<&'static str, u64>)>, Fatal> {
        let Some(tree) = self.ctx.listing(&t.rf)? else {
            return Ok(None);
        };
        self.listed = self.listed.saturating_add(tree.items.len() as u64);
        if self.listed > self.ctx.budgets().listing_entries {
            return Ok(None);
        }
        Ok(Some(path_only_counts(&tree, keep)))
    }

    // -----------------------------------------------------------------------
    // contains
    // -----------------------------------------------------------------------

    fn contains_program(subject: &Value) -> Result<Program, V> {
        let s: ContainsSubject =
            serde_json::from_value(subject.clone()).map_err(|e| invalid_v(&e.to_string()))?;
        let a = SearchCodeArgs {
            query: s.query,
            syntax: s.syntax,
            regex: s.regex,
            case_sensitive: s.case_sensitive,
            scope: Some(ScopeArg {
                repos: None,
                path: s.scope.and_then(|p| p.path),
            }),
            k: Some(None),
            ..Default::default()
        };
        let c = compile(&a).map_err(|e| {
            invalid_v(&refusal_why(
                e.code.as_str(),
                e.detail.as_deref(),
                e.hint.as_deref(),
            ))
        })?;
        Ok(c.program)
    }

    fn contains(&mut self, t: &Tgt, subject: &Value) -> Result<V, Fatal> {
        let prog = match Self::contains_program(subject) {
            Ok(p) => p,
            Err(v) => return Ok(v),
        };
        if !prog.repo_may_pass(&t.id) {
            return Ok(invalid_v(
                "the query's repo: filter excludes the claimed repo",
            ));
        }
        let at = short(&t.id, &t.ref_name);
        let witness = |o: &SearchOutcome| {
            o.groups.first().map(|g| {
                let line = g.lines.first().map(|(n, _)| n as u32);
                cite(&t.id, &t.ref_name, &g.path, line)
            })
        };
        // The cheap supporting check.
        let o = match self.run(t, &prog, Some(1)) {
            Ok(Some(o)) => o,
            Ok(None) => return Ok(budget_v()),
            Err(r) => return r,
        };
        if let Some(w) = witness(&o) {
            return Ok(V::sup("match", format!("matched in {at}")).ev([w]));
        }
        // The exhaustive negative check.
        let o = match self.run(t, &prog, None) {
            Ok(Some(o)) => o,
            Ok(None) => return Ok(budget_v()),
            Err(r) => return r,
        };
        if let Some(w) = witness(&o) {
            return Ok(V::sup("match", format!("matched in {at}")).ev([w]));
        }
        if !o.complete || !o.inexact.is_empty() {
            return Ok(budget_v());
        }
        let id = t.id.clone();
        let Some((block, info)) = self.path_only(t, &|p| prog.occ_passes(&id, p))? else {
            return Ok(budget_v());
        };
        let q = json!({"path_only": info});
        if block > 0 {
            return Ok(V::unv(
                "path_only_in_scope",
                format!(
                    "{block} file(s) in scope of {at} could hold the text but are not \
                     content-searchable (too large, LFS or unclassified)"
                ),
            )
            .q(q));
        }
        let v = V::con(
            "no_match_complete",
            format!("no match in the indexed text of {at} (searched exhaustively)"),
        );
        Ok(if info.is_empty() { v } else { v.q(q) })
    }

    // -----------------------------------------------------------------------
    // Citation check (§2.5)
    // -----------------------------------------------------------------------

    fn check_cite(
        &mut self,
        t: &Tgt,
        kind: &str,
        subject: &Value,
        v: &V,
        ci: &str,
    ) -> Result<(&'static str, Option<String>), Fatal> {
        let better = || v.evidence.first().cloned().map(cut_cite);
        let Some((repo, rf, path, line)) = parse_cite(ci) else {
            return Ok(("not_found", better()));
        };
        // Review item 6: a cite into a visible repo or ref the index has
        // not caught up with is `index_stale` (additive value), not
        // `not_found`: it may well hold the evidence on the host. Only
        // `NotIndexed::Indexing` errors carry a hint (core
        // `not_indexed_error`): a policy drop has none; a held repo (D37)
        // is checked by name. Both stay `not_found`, since neither is
        // indexed until the operator or the host changes something.
        let pending = |e: &ToolError| {
            e.code == ErrorCode::RefNotIndexed && e.hint.is_some() && !self.ctx.is_held(repo)
        };
        let r = match self.ctx.resolve_repo(repo) {
            Ok(r) => r,
            Err(e) if e.code == ErrorCode::RefNotIndexed && self.ctx.is_behind(repo) => {
                return Ok(("index_stale", better()));
            }
            Err(e) if pending(&e) => return Ok(("index_stale", better())),
            Err(_) => return Ok(("not_found", better())),
        };
        let h = match self.ctx.resolve_ref(&r, rf) {
            Ok(h) => h,
            Err(e) if pending(&e) => return Ok(("index_stale", better())),
            Err(_) => return Ok(("not_found", better())),
        };
        let (rid, rname) = {
            let (a, b) = self.ctx.ref_name(&h);
            (a.to_string(), b.to_string())
        };
        // A served ref that trails the store: an absent path or a line
        // that does not hold the evidence may be there on the host.
        let stale = self.ctx.view().ref_may_lag(&rid, &rname);
        let miss = |c: &'static str| if stale { "index_stale" } else { c };
        let item = self.ctx.item(&h, path)?;
        if item.is_none_or(|i| i.kind == ItemKind::Dir) {
            return Ok((miss("not_found"), better()));
        }
        if v.verdict != "supported" {
            return Ok((miss("not_evidence"), better()));
        }
        if kind == "contains" {
            // The cite holds a matching line of the same subject.
            if rid != t.id || rname != t.ref_name {
                return Ok((miss("not_evidence"), better()));
            }
            let Ok(prog) = Self::contains_program(subject) else {
                return Ok((miss("not_evidence"), better()));
            };
            let exact = Regex::new(&format!("^{}$", regex::escape(path)))
                .map_err(|_| ToolError::internal())?;
            let prog = prog.and_filter(FilterGroup::one(Filter::File(exact)));
            // The number of every line.
            let numbers = Shown {
                lines: usize::MAX,
                ..Shown::FIRST
            };
            let o = match self.run_shown(t, &prog, Some(1), Some(numbers)) {
                Ok(Some(o)) => o,
                Ok(None) => return Ok((miss("not_evidence"), better())),
                Err(Err(e)) => return Err(e),
                Err(Ok(_)) => return Ok((miss("not_evidence"), better())),
            };
            let ok = o.groups.first().is_some_and(|g| {
                line.is_none_or(|l| g.lines.iter().any(|(n, _)| n == u64::from(l)))
            });
            return Ok(if ok {
                ("ok", None)
            } else {
                (miss("not_evidence"), better())
            });
        }
        let want = cite(&rid, &rname, path, line);
        let prefix = cite(&rid, &rname, path, None);
        let ok = v.evidence.iter().chain(v.accept.iter()).any(|e| {
            *e == want
                || (line.is_none()
                    && (e == &prefix
                        || e.strip_prefix(prefix.as_str())
                            .is_some_and(|rest| rest.starts_with("#L"))))
        });
        Ok(if ok {
            ("ok", None)
        } else {
            (miss("not_evidence"), better())
        })
    }

    // -----------------------------------------------------------------------
    // The graph
    // -----------------------------------------------------------------------

    /// The caller's view less the claimed repo's other refs (a strict
    /// subset of the view).
    fn dvis(&mut self, t: &Tgt) -> Visible {
        self.graph_read = true;
        self.charge_graph(self.pairs.len().saturating_add(1));
        Visible::Refs(
            self.pairs
                .iter()
                .filter(|(r, f)| *r != t.id || *f == t.ref_name)
                .cloned()
                .collect(),
        )
    }

    fn db(&self) -> Result<&DepsDb, Fatal> {
        self.db
            .ok_or_else(|| crate::oplog::internal_at("claims.db", "invariant"))
    }

    /// The snapshot model of the claimed ref: `Err(v)` with the claim's
    /// `no_dep_graph` verdict when the graph has no snapshot of it (or no
    /// record of the repo), or (D104) a snapshot of another commit than
    /// the one the index serves.
    fn model(&mut self, t: &Tgt, vis: &Visible) -> Result<Result<facts::SnapshotModel, V>, Fatal> {
        let m =
            self.db()?.with(
                |conn| match facts::snapshot_model(conn, &t.id, &t.ref_name, vis) {
                    Ok(m) => Ok(m),
                    Err(e) if e.to_string().starts_with("unknown repo") => Ok(None),
                    Err(_) => Err(crate::oplog::internal_at(
                        "claims.snapshot_model",
                        "deps_store",
                    )),
                },
            )?;
        let Some(m) = m else {
            return Ok(Err(no_graph_v(&t.id, &t.ref_name)));
        };
        if self.coverage
            && self
                .uncovered()?
                .contains(&(t.id.clone(), t.ref_name.clone()))
        {
            return Ok(Err(stale_graph_v(&t.id, &t.ref_name)));
        }
        Ok(Ok(m))
    }

    /// The caller's visible refs the graph does not cover (loaded once).
    fn uncovered(&mut self) -> Result<&HashSet<(String, String)>, Fatal> {
        if self.uncovered.is_none() {
            let db = self.db()?;
            self.uncovered = Some(crate::deps::uncovered_refs(db, self.ctx)?);
        }
        self.uncovered
            .as_ref()
            .ok_or_else(|| crate::oplog::internal_at("claims.uncovered", "invariant"))
    }

    /// The call's aggregate `no_dep_graph` shortfall (D104): once a claim
    /// read the graph, the caller's visible refs it does not cover, over
    /// the whole view, as the `lf_deps_*` tools count them. A hidden ref
    /// never enters the count. `None` on a frozen deps arm, when no claim
    /// read the graph, or when every visible ref is covered.
    ///
    /// With it the entry of a graph that an earlier version built
    /// (`dep_graph_outdated`): its notes lack what this version looks for.
    pub(crate) fn graph_shortfall(&mut self) -> Result<Vec<Skipped>, Fatal> {
        if !self.coverage || !self.graph_read || self.db.is_none() {
            return Ok(Vec::new());
        }
        let mut out = Vec::new();
        if self.outdated()? {
            out.push(crate::deps::dep_graph_outdated_skip());
        }
        let n = self.uncovered()?.len() as u64;
        if n > 0 {
            out.push(crate::deps::no_dep_graph_skip(n));
        }
        Ok(out)
    }

    /// Whether another version built the graph (looked up once). Then the
    /// absence of a row, or of a note on a file, settles nothing. `false` on
    /// a frozen deps arm.
    fn outdated(&mut self) -> Result<bool, Fatal> {
        if !self.coverage {
            return Ok(false);
        }
        if let Some(o) = self.outdated {
            return Ok(o);
        }
        let o = self
            .db()?
            .with(|conn| Ok(!lanternfish_deps::facts::store::is_current(conn)))?;
        self.outdated = Some(o);
        Ok(o)
    }

    /// Why a verdict on `eco` that rests on there being no other row is not
    /// settled: dependency files of the claimed ref gave no module, or
    /// (with `indirect`) it uses indirect packages the graph does not hold; with
    /// `build` those of its build requirements count too. Its primary modules are asked about, or `module`. Always `None` on a
    /// frozen deps arm.
    fn indirect_gap(
        &mut self,
        t: &Tgt,
        vis: &Visible,
        eco: lanternfish_deps::Ecosystem,
        module: Option<&str>,
        indirect: bool,
        build: bool,
    ) -> Result<Option<V>, Fatal> {
        if !self.coverage {
            return Ok(None);
        }
        if self.outdated()? {
            return Ok(Some(V::unv("model_incomplete", OUTDATED)));
        }
        self.charge_graph(1);
        let refs = HashSet::from([(t.id.clone(), t.ref_name.clone())]);
        let q = indirect::Query {
            ecosystem: Some(eco),
            refs: Some(&refs),
            module,
            include_nonprimary: false,
        };
        let u = self.db()?.with(|conn| {
            indirect::unread(conn, &q, vis)
                .map_err(|_| crate::oplog::internal_at("claims.indirect", "deps_store"))
        })?;
        let at = short(&t.id, &t.ref_name);
        let builds = u.build.files.first_key_value().filter(|_| build);
        Ok(if indirect && u.modules > 0 {
            Some(indirect_gap_v(&at))
        } else if u.unclaimed > 0 {
            Some(V::unv(
                "model_incomplete",
                format!("a dependency file of {at} gave no module; what it names is not known"),
            ))
        } else if let Some(v) = self.not_read(t, vis, eco, module)? {
            Some(v)
        } else if let (true, Some(((repo, rf, path), _))) = (indirect, builds) {
            let at = cite(repo, rf, path, None);
            let why = format!("what the build requirements in {at} pull in is not known");
            Some(V::unv("model_incomplete", why).ev([at]))
        } else {
            None
        })
    }

    fn dependencies(
        &self,
        t: &Tgt,
        vis: &Visible,
        internal: bool,
    ) -> Result<DependenciesOut, Fatal> {
        let f = Filters {
            limit: GRAPH_LIMIT,
            include_nonprimary: true,
            include_transitive: true,
            include_internal: internal,
            scopes: Vec::new(),
        };
        self.db()?.with(|conn| {
            query::dependencies(conn, &t.id, &f, vis)
                .map_err(|_| crate::oplog::internal_at("claims.dependencies", "deps_store"))
        })
    }

    /// Why the snapshot's declarations may be incomplete, if they may.
    fn incomplete(
        &mut self,
        model: &facts::SnapshotModel,
        deps: &DependenciesOut,
    ) -> Result<Option<String>, Fatal> {
        Ok(match self.outdated()? {
            true => Some(OUTDATED.into()),
            false => Self::unmodelled(model, deps),
        })
    }

    fn unmodelled(model: &facts::SnapshotModel, deps: &DependenciesOut) -> Option<String> {
        if let Some(why) = model.not_computed {
            return Some(format!(
                "the graph has no build-fact model to check completeness ({why})"
            ));
        }
        if let Some(m) = model.module_reasons.first() {
            return Some(format!(
                "module {} is not fully modelled ({})",
                m.module,
                m.reasons.join(", ")
            ));
        }
        if let Some(code) = deps
            .diagnostics
            .by_code
            .keys()
            .find(|c| !HARMLESS_DIAGS.contains(&c.as_str()))
        {
            return Some(format!("the build files have parser diagnostics ({code})"));
        }
        None
    }

    /// Why there may be one more declaration of `eco` in the claimed ref, or
    /// in `module`, than the graph has rows with a usable name: the files that
    /// the direct answers of the deps tools name as not read in full. `None`
    /// on a frozen deps arm.
    fn not_read(
        &mut self,
        t: &Tgt,
        vis: &Visible,
        eco: lanternfish_deps::Ecosystem,
        module: Option<&str>,
    ) -> Result<Option<V>, Fatal> {
        if !self.coverage {
            return Ok(None);
        }
        if eco == lanternfish_deps::Ecosystem::Bazel {
            return Ok(Some(no_bazel_v()));
        }
        self.charge_graph(1);
        let refs = HashSet::from([(t.id.clone(), t.ref_name.clone())]);
        let q = [indirect::Query {
            ecosystem: Some(eco),
            refs: Some(&refs),
            module,
            include_nonprimary: true,
        }];
        let first = self.db()?.with(|conn| {
            let find = || -> anyhow::Result<Option<(String, String, String)>> {
                let (unseen, inherited) = manifests::parents(conn, &q, vis)?;
                let all = [
                    manifests::unread(conn, &q, vis)?,
                    manifests::computed_packages(conn, &q, vis)?,
                    unseen,
                    inherited,
                ];
                Ok(all
                    .into_iter()
                    .find_map(|mut u| u.files.pop_first())
                    .map(|f| f.0))
            };
            find().map_err(|_| crate::oplog::internal_at("claims.not_read", "deps_store"))
        })?;
        Ok(first.map(|(repo, rf, path)| {
            let at = cite(&repo, &rf, &path, None);
            let why = format!("{at} may declare more than the graph has rows for");
            V::unv("model_incomplete", why).ev([at])
        }))
    }

    /// The text belt (§2.3 check 4): a mention of `needle` in a build
    /// file of the claimed ref, or a build file whose content is not
    /// searchable. `Ok(None)` when there is none.
    fn mention(&mut self, t: &Tgt, needle: &str) -> Result<Option<V>, Fatal> {
        let q = lanternfish_core::Query {
            id: "belt".into(),
            class: lanternfish_core::QueryClass::C1,
            pattern: needle.to_string(),
            is_regex: false,
            case_sensitive: false,
            filters: Default::default(),
            k: None,
        };
        let files = Regex::new(BUILD_FILES).map_err(|_| ToolError::internal())?;
        let prog = Program::single(q)
            .map_err(|_| ToolError::internal())?
            .and_filter(FilterGroup::one(Filter::File(files.clone())));
        let o = match self.run(t, &prog, None) {
            Ok(Some(o)) => o,
            Ok(None) => return Ok(Some(budget_v())),
            Err(Err(e)) => return Err(e),
            Err(Ok(_)) => return Ok(Some(budget_v())),
        };
        if let Some(g) = o.groups.first() {
            let line = g.lines.first().map(|(n, _)| n as u32);
            let c = cite(&t.id, &t.ref_name, &g.path, line);
            return Ok(Some(
                V::unv(
                    "unmodelled_mention",
                    format!("a build file mentions {needle:?} but the graph has no such edge"),
                )
                .ev([c]),
            ));
        }
        if !o.complete || !o.inexact.is_empty() {
            return Ok(Some(budget_v()));
        }
        let Some((block, _)) = self.path_only(t, &|p| files.is_match(p.as_bytes()))? else {
            return Ok(Some(budget_v()));
        };
        if block > 0 {
            return Ok(Some(V::unv(
                "path_only_in_scope",
                format!("{block} build file(s) are not content-searchable"),
            )));
        }
        Ok(None)
    }

    /// The completeness conditions (2)–(4) of a negative graph answer.
    fn complete_negative(
        &mut self,
        t: &Tgt,
        model: &facts::SnapshotModel,
        deps: &DependenciesOut,
        c: &Coordinate,
    ) -> Result<Option<V>, Fatal> {
        if let Some(why) = self.incomplete(model, deps)? {
            return Ok(Some(V::unv("model_incomplete", why)));
        }
        let vis = self.dvis(t);
        if let Some(v) = self.not_read(t, &vis, c.ecosystem, None)? {
            return Ok(Some(v));
        }
        self.mention(t, last_segment(c))
    }

    // -----------------------------------------------------------------------
    // depends_on
    // -----------------------------------------------------------------------

    fn depends_on(&mut self, t: &Tgt, subject: &Value) -> Result<V, Fatal> {
        let s: DependsSubject = match serde_json::from_value(subject.clone()) {
            Ok(s) => s,
            Err(e) => return Ok(invalid_v(&e.to_string())),
        };
        let (craw, range) = split_range(&s.coordinate);
        let c = match parse_coordinate(craw) {
            Ok(c) => c,
            Err(_) => return Ok(invalid_v("malformed coordinate")),
        };
        let range = match range {
            None => None,
            Some(r) => match Asked::parse(c.ecosystem, r) {
                Some(rr) => Some((r.to_string(), rr)),
                None => return Ok(invalid_v("malformed version range")),
            },
        };
        let via = s.via.as_deref().unwrap_or("any");
        let want = s.exposure.as_deref().unwrap_or("any");
        let scope = s.scope.as_deref().unwrap_or("runtime");
        if !matches!(via, "direct" | "transitive" | "any")
            || !matches!(want, "compile" | "runtime" | "any")
            || !matches!(scope, "runtime" | "dev" | "build" | "all")
        {
            return Ok(invalid_v("via, exposure or scope out of range"));
        }
        if self.graph_over_budget() {
            return Ok(budget_v());
        }
        let vis = self.dvis(t);
        let model = match self.model(t, &vis)? {
            Ok(m) => m,
            Err(v) => return Ok(v),
        };
        let deps = self.dependencies(t, &vis, true)?;
        self.charge_graph(model.modules.saturating_add(deps.results.len()));
        if deps.truncated {
            return Ok(V::unv(
                "cap",
                "the repo has more edges than one claim reads",
            ));
        }
        let cs = c.to_string();
        let edges: Vec<&EdgeOut> = deps
            .results
            .iter()
            .filter(|e| same_coordinate(&e.coordinate, &c) && !e.only_baseline())
            .collect();
        let at = short(&t.id, &t.ref_name);
        // What a lockfile says of a scope is not what the project declares: the
        // package can be there at run time for another one. Nor is it there in
        // the scope of an entry that nothing installs.
        let python = c.ecosystem == lanternfish_deps::Ecosystem::Pypi;
        let own_only = via == "direct" && python;
        let scopes_of = |e: &EdgeOut| -> Vec<String> {
            if !python || (own_only && e.declared.is_empty()) {
                return e.scopes.clone();
            }
            let mut all: Vec<String> = e.declared.iter().map(|f| f.scope.clone()).collect();
            if !own_only {
                all.extend(e.locked_scopes().map(str::to_string));
            }
            all
        };
        let in_scope = |e: &EdgeOut| scopes_of(e).iter().any(|x| scope_ok(scope, x));
        let direct: Vec<&EdgeOut> = edges
            .iter()
            .copied()
            .filter(|e| !e.transitive && e.role == "primary" && in_scope(e))
            .collect();
        // One that the module may not have in the scope settles nothing, either
        // way. What it may have in another scope is no matter.
        let open = |d: &query::VersionFact| d.use_unknown && scope_ok(scope, &d.scope);
        let unknown = direct.iter().copied().find(|e| e.declared.iter().any(open));
        let sure = |e: &&EdgeOut| e.sure_scopes().iter().any(|x| scope_ok(scope, x));
        let direct: Vec<&EdgeOut> = direct.into_iter().filter(sure).collect();
        let mut held: Option<V> = None;
        if via != "transitive"
            && let Some(e) = unknown
        {
            held = Some(use_unknown_v(&at, &cs).ev(edge_cites(e)));
        }
        if via != "transitive" && !direct.is_empty() {
            let verdict = direct_verdict(
                &direct,
                (want, scope, own_only),
                range.as_ref(),
                c.ecosystem,
                &at,
                &cs,
            );
            let settled = matches!(&verdict, DirectV::Done(v) if v.verdict == "supported");
            if let (true, "any", "any", None) = (!settled, via, want, &range) {
                // It is there for another package that needs it.
                let there = |e: &&&EdgeOut| e.is_locked(|s| built_in(scope, s));
                if let Some(e) = direct.iter().find(there) {
                    let why = format!("{at} pins {cs} in a lockfile (transitive)");
                    return Ok(V::sup("path", why).ev(edge_cites(e)));
                }
            }
            match verdict {
                // No row found is in the range, or has the exposure, but
                // one that was not read may: a declaration in a file that
                // gave no module, or (any route) an indirect copy.
                DirectV::Done(v)
                    if matches!(v.code, "fact_outside" | "exposure_mismatch")
                        && unknown.is_some() => {}
                DirectV::Done(v) if matches!(v.code, "fact_outside" | "exposure_mismatch") => {
                    match self.indirect_gap(
                        t,
                        &vis,
                        c.ecosystem,
                        None,
                        via == "any",
                        scope_ok(scope, "build"),
                    )? {
                        Some(gap) => held = Some(gap.ev(v.evidence)),
                        None => return Ok(v),
                    }
                }
                DirectV::Done(v) => return Ok(v),
                // The fact is not looked at, not missing.
                DirectV::Hold(v)
                    if v.code == "no_fact" && !model.computed && self.outdated()? =>
                {
                    held = Some(V::unv("model_incomplete", OUTDATED).ev(v.evidence));
                }
                DirectV::Hold(v) => held = Some(v),
            }
        }
        if via == "direct" {
            if let Some(v) = held {
                return Ok(v);
            }
            // Declared somewhere other than a primary module in scope.
            let other: Vec<&EdgeOut> = edges.iter().copied().filter(|e| !e.transitive).collect();
            if let Some(e) = other.first() {
                if let Some(n) = other.iter().find(|e| e.role != "primary") {
                    return Ok(V::unv(
                        "model_incomplete",
                        format!("{cs} is declared by a non-primary module of {at}"),
                    )
                    .ev(edge_cites(n)));
                }
                if let Some(u) = other
                    .iter()
                    .find(|e| e.scopes.iter().any(|x| !mapped_scope(x)))
                {
                    return Ok(V::unv(
                        "model_incomplete",
                        format!("{at} declares {cs} in an unmapped configuration"),
                    )
                    .ev(edge_cites(u)));
                }
                if let Some(v) = self.complete_negative(t, &model, &deps, &c)? {
                    return Ok(v);
                }
                return Ok(V::con(
                    "exposure_mismatch",
                    format!(
                        "{at} declares {cs} only in scope {}",
                        scopes_of(e).join("/")
                    ),
                )
                .ev(edge_cites(e)));
            }
            if let Some(v) = self.complete_negative(t, &model, &deps, &c)? {
                return Ok(v);
            }
            return Ok(V::con(
                "no_edge_complete",
                format!("no module of {at} declares {cs} (complete static model)"),
            ));
        }
        // Transitive: a lockfile pin, then a walk from the publisher. What a
        // Python project needs to run is there for its development too.
        let for_dev = |e: &EdgeOut| python && scopes_of(e).iter().any(|x| built_in(scope, x));
        let pins: Vec<&EdgeOut> = edges
            .iter()
            .copied()
            .filter(|e| e.transitive && (in_scope(e) || for_dev(e)))
            .filter(|e| !python || e.is_locked(|s| built_in(scope, s)))
            .collect();
        if let Some(e) = pins.first()
            && want == "any"
        {
            match range.as_ref() {
                None => {
                    return Ok(V::sup(
                        "path",
                        format!("{at} pins {cs} in a lockfile (transitive)"),
                    )
                    .ev(edge_cites(e)));
                }
                Some((rs, rr)) => {
                    // Of a Python package each version has a scope of its own.
                    let inside = |e: &&&EdgeOut| match e.in_lock.is_empty() {
                        true => {
                            let r = e.resolved.as_ref();
                            r.is_some_and(|r| r.bucket(rr) == "inside")
                        }
                        false => {
                            let found = e.buckets_in_lock(rr, |s| built_in(scope, s));
                            found.contains(&Some("inside"))
                        }
                    };
                    let first = if python { pins.len() } else { 1 };
                    if let Some(e) = pins.iter().take(first).find(inside) {
                        return Ok(V::sup(
                            "path",
                            format!("{at} pins {cs} inside {rs} in a lockfile"),
                        )
                        .ev(edge_cites(e)));
                    }
                }
            }
        }
        let v = self.route(t, &vis, &c, want, scope)?;
        if v.verdict == "supported" && range.is_some() {
            return Ok(V::unv(
                "no_fact",
                format!(
                    "a route reaches {cs}, but its version in {at} is not settled; check \
                     resolved_version_in_range"
                ),
            )
            .ev(v.evidence));
        }
        Ok(match held {
            Some(h) if v.verdict != "supported" => h,
            _ => v,
        })
    }

    /// The transitive witness route of `c` into the claimed repo: resolve
    /// the publisher, walk `impact` from it, and read the hops.
    fn route(
        &mut self,
        t: &Tgt,
        vis: &Visible,
        c: &Coordinate,
        want: &str,
        scope: &str,
    ) -> Result<V, Fatal> {
        let cs = c.to_string();
        let at = short(&t.id, &t.ref_name);
        if self.graph_over_budget() {
            return Ok(budget_v());
        }
        let res = self.db()?.with(|conn| {
            query::resolve(conn, c, vis)
                .map_err(|_| crate::oplog::internal_at("claims.resolve", "deps_store"))
        })?;
        // `resolve` reads the coordinate's (visible) candidates only.
        self.charge_graph(res.candidates.len().saturating_add(1));
        let publishers: Vec<&str> = {
            let mut v: Vec<&str> = res.candidates.iter().map(|x| x.repo.as_str()).collect();
            v.sort_unstable();
            v.dedup();
            v
        };
        let [publisher] = publishers.as_slice() else {
            return Ok(V::unv(
                "route_unchecked",
                format!(
                    "{cs} has {} corpus publisher(s); routes through packages outside the \
                     corpus are not modelled",
                    if publishers.is_empty() {
                        "no".to_string()
                    } else {
                        publishers.len().to_string()
                    }
                ),
            ));
        };
        if *publisher == t.id {
            return Ok(V::unv(
                "route_unchecked",
                format!("{at} publishes {cs} itself"),
            ));
        }
        let mut follow = IMPACT_DEFAULT_SCOPES.to_vec();
        if matches!(scope, "dev" | "all") {
            follow.extend([DepScope::Test, DepScope::Dev, DepScope::Import]);
        }
        if matches!(scope, "build" | "all") {
            follow.push(DepScope::BuildPlugin);
        }
        follow.sort();
        follow.dedup();
        // Only a walk that runs is charged its fixed weight.
        if self.graph_over_budget() {
            return Ok(budget_v());
        }
        self.charge_graph(ROUTE_WALK_UNITS as usize);
        let f = Filters {
            limit: GRAPH_LIMIT,
            include_nonprimary: false,
            include_transitive: false,
            include_internal: false,
            scopes: Vec::new(),
        };
        let out = self.db()?.with(|conn| {
            query::impact(conn, publisher, &follow, WALK_DEPTH, &f, vis)
                .map_err(|_| crate::oplog::internal_at("claims.impact", "deps_store"))
        })?;
        self.charge_graph(out.results.len());
        let Some(r) = out.results.iter().find(|r| r.repo == t.id) else {
            if out.truncated || out.depth_capped {
                return Ok(V::unv("cap", "the transitive walk was cut by its caps"));
            }
            return Ok(V::unv(
                "route_unchecked",
                format!("no route from {cs} into {at} found in the graph"),
            ));
        };
        Ok(route_verdict(r, &cs, &at, want, scope))
    }

    // -----------------------------------------------------------------------
    // resolved_version_in_range
    // -----------------------------------------------------------------------

    fn in_range(&mut self, t: &Tgt, subject: &Value) -> Result<V, Fatal> {
        let s: RangeSubject = match serde_json::from_value(subject.clone()) {
            Ok(s) => s,
            Err(e) => return Ok(invalid_v(&e.to_string())),
        };
        let Ok(c) = parse_coordinate(&s.coordinate) else {
            return Ok(invalid_v("malformed coordinate"));
        };
        let Some(range) = Asked::parse(c.ecosystem, &s.range) else {
            return Ok(invalid_v("malformed version range"));
        };
        let all = match s.quantifier.as_deref() {
            None | Some("all") => true,
            Some("any") => false,
            Some(_) => return Ok(invalid_v("quantifier must be all or any")),
        };
        let vis = self.dvis(t);
        let model = match self.model(t, &vis)? {
            Ok(m) => m,
            Err(v) => return Ok(v),
        };
        let ff = facts::FactFilters {
            module: s.module.clone(),
            coordinate: Some(c.clone()),
            scopes: Vec::new(),
            include_lock_only: s.include_lock_only.unwrap_or(true),
            include_nonprimary: false,
            limit: GRAPH_LIMIT,
        };
        let out = self.db()?.with(|conn| {
            facts::build_facts(conn, &t.id, &t.ref_name, &ff, &vis)
                .map_err(|_| crate::oplog::internal_at("claims.build_facts", "deps_store"))
        })?;
        let at = short(&t.id, &t.ref_name);
        let cs = c.to_string();
        if out.truncated {
            return Ok(V::unv(
                "cap",
                "the repo has more build facts than one claim reads",
            ));
        }
        if let Some(why) = out.not_computed {
            return Ok(V::unv("model_incomplete", why));
        }
        if out.results.iter().all(|f| f.build.source == SDK_BASELINE) {
            return Ok(V::unv(
                "no_fact",
                format!("no build fact for {cs} in {at}; check depends_on"),
            ));
        }
        // Every module of the snapshot (in the claim's module, when one is
        // named), not only those with a row: a module whose facts a cap cut
        // short, or whose declarations are not all modelled (a computed
        // coordinate or version, a convention or script plugin,
        // cross-project configuration), may have no row for the coordinate.
        // A definite witness (all: one row outside; any: one row inside)
        // stands; a verdict over every row does not.
        let in_module = |m: &str| {
            s.module.as_deref().is_none_or(|want| {
                let w = want.trim_end_matches('/');
                m == want || m == w || w.is_empty() || m.starts_with(&format!("{w}/"))
            })
        };
        let mut gap: Option<(&'static str, String)> = model
            .module_reasons
            .iter()
            .filter(|m| in_module(&m.module))
            .flat_map(|m| m.reasons.iter().map(move |r| (m, r)))
            .min_by_key(|(_, r)| !is_cap_reason(r))
            .map(|(m, r)| {
                if is_cap_reason(r) {
                    (
                        "cap",
                        format!("build facts of a module of {at} were cut short"),
                    )
                } else {
                    (
                        "model_incomplete",
                        format!(
                            "module {} is not fully modelled ({})",
                            m.module,
                            r.split_whitespace().next().unwrap_or_default()
                        ),
                    )
                }
            });
        if gap.is_none() {
            let module = ff.module.as_deref();
            gap = self
                .indirect_gap(t, &vis, c.ecosystem, module, ff.include_lock_only, true)?
                .map(|v| (v.code, v.reason));
        }
        let capped = gap.is_some();
        let gap_v = || {
            let (code, why) = gap.clone().unwrap_or_default();
            V::unv(code, why)
        };
        // Beside another one, a requirement for versions of Python that the
        // project leaves out says nothing.
        let some = out.results.iter().any(|f| !f.build.is_left_out());
        // Nothing is built with what is only downloaded to compare with.
        let rows: Vec<(&facts::FactOut, &'static str)> = out
            .results
            .iter()
            .filter(|f| f.build.source != SDK_BASELINE)
            .filter(|f| !some || !f.build.is_left_out())
            .map(|f| (f, f.build.bucket(&range)))
            .collect();
        let values: Vec<Value> = rows
            .iter()
            .take(MAX_VALUES)
            .map(|(f, b)| {
                let mut v = json!({"module": f.module, "value": f.build.value, "kind": f.build.kind, "bucket": b});
                if is_of_sdk(&f.build.source) {
                    v["source"] = json!(f.build.source);
                }
                v
            })
            .collect();
        let q = json!({"values": values, "more": rows.len().saturating_sub(MAX_VALUES)});
        let chain = |f: &facts::FactOut| -> Vec<String> {
            let mut v: Vec<String> = Vec::new();
            if let Some(first) = f.build.chain.first() {
                v.push(first.cite.clone());
            }
            if let Some(last) = f.build.chain.last() {
                v.push(last.cite.clone());
            }
            v
        };
        let accept: Vec<String> = rows
            .iter()
            .flat_map(|(f, _)| f.build.chain.iter().map(|h| h.cite.clone()))
            .collect();
        let first_of = |b: &str| rows.iter().find(|(_, x)| *x == b).map(|(f, _)| *f);
        let rs = &s.range;
        // A `poetry.lock` can leave open whether one of its scopes has a version.
        // When another one has it for certain and no row names another version,
        // what is built is that one.
        let one_version = first_of("inside").is_some_and(|f| {
            let version = f.build.version_in_poetry_lock();
            let same = |r: &facts::FactOut| r.build.version_in_poetry_lock() == version;
            version.is_some() && rows.iter().all(|(r, _)| same(r))
        });
        let v = if all {
            if let Some(f) = first_of("outside") {
                V::con(
                    "fact_outside",
                    format!(
                        "{at} builds {cs} at {} in {}, outside {rs}",
                        f.build.value.as_deref().unwrap_or("?"),
                        f.module
                    ),
                )
                .ev(chain(f))
            } else if (one_version || rows.iter().all(|(_, b)| *b == "inside")) && capped {
                gap_v()
            } else if one_version || rows.iter().all(|(_, b)| *b == "inside") {
                V::sup(
                    "fact_inside",
                    format!("every build of {cs} in {at} is inside {rs}"),
                )
                .ev(chain(first_of("inside").unwrap_or(rows[0].0)))
            } else if let Some(f) = first_of("maybe") {
                V::unv(
                    "fact_maybe",
                    format!(
                        "{} in {} may or may not be inside {rs}",
                        value_of(f),
                        f.module
                    ),
                )
                .ev(chain(f))
            } else {
                let f = first_of("unresolved").unwrap_or(rows[0].0);
                V::unv(
                    "fact_unresolved",
                    format!(
                        "the build version of {cs} in {} is not statically resolved",
                        f.module
                    ),
                )
                .ev(chain(f))
            }
        } else if let Some(f) = first_of("inside") {
            V::sup(
                "fact_inside",
                format!(
                    "{at} builds {cs} at {} in {}, inside {rs}",
                    value_of(f),
                    f.module
                ),
            )
            .ev(chain(f))
        } else if rows.iter().all(|(_, b)| *b == "outside") && !capped {
            V::con(
                "fact_outside",
                format!("every build of {cs} in {at} is outside {rs}"),
            )
            .ev(chain(rows[0].0))
        } else if let Some(f) = first_of("maybe") {
            V::unv(
                "fact_maybe",
                format!(
                    "{} in {} may or may not be inside {rs}",
                    value_of(f),
                    f.module
                ),
            )
            .ev(chain(f))
        } else if capped {
            gap_v()
        } else {
            let f = first_of("unresolved").unwrap_or(rows[0].0);
            V::unv(
                "fact_unresolved",
                format!(
                    "the build version of {cs} in {} is not statically resolved",
                    f.module
                ),
            )
            .ev(chain(f))
        };
        Ok(v.acc(accept).q(q))
    }

    // -----------------------------------------------------------------------
    // publishes
    // -----------------------------------------------------------------------

    fn publishes(&mut self, t: &Tgt, subject: &Value) -> Result<V, Fatal> {
        let s: CoordSubject = match serde_json::from_value(subject.clone()) {
            Ok(s) => s,
            Err(e) => return Ok(invalid_v(&e.to_string())),
        };
        let Ok(c) = parse_coordinate(&s.coordinate) else {
            return Ok(invalid_v("malformed coordinate"));
        };
        if self.coverage && c.ecosystem == lanternfish_deps::Ecosystem::Bazel {
            return Ok(no_bazel_v());
        }
        let vis = self.dvis(t);
        let model = match self.model(t, &vis)? {
            Ok(m) => m,
            Err(v) => return Ok(v),
        };
        let pubs = self.publications(t, &vis)?;
        let at = short(&t.id, &t.ref_name);
        let cs = c.to_string();
        if let Some(p) = published(&pubs, &c) {
            if p.publish_unknown {
                let why = format!("whether {} of {at} is published needs evaluation", p.module);
                return Ok(V::unv("model_incomplete", why).ev([p.cite.clone()]));
            }
            return Ok(V::sup(
                "published",
                format!("{at} publishes {cs} from {}", p.module),
            )
            .ev([p.cite.clone()]));
        }
        if pubs.truncated || pubs.non_publishing.len() < pubs.non_publishing_total {
            return Ok(V::unv(
                "cap",
                "the repo has more modules than one claim reads",
            ));
        }
        // A publication coordinate assembled by convention (inherited
        // groupId, Gradle group + path, csproj stem) or computed may be the
        // claimed one under another spelling.
        if let Some(p) = pubs.results.iter().find(|p| {
            p.coordinate
                .starts_with(&format!("{}:", c.ecosystem.as_str()))
                && (p.confidence != "exact" || p.coordinate.contains('$'))
        }) {
            return Ok(V::unv(
                "model_incomplete",
                format!(
                    "{at} publishes {} by convention ({}); the claimed coordinate may be it",
                    p.coordinate, p.confidence
                ),
            )
            .ev([p.cite.clone()]));
        }
        if let Some(n) = pubs
            .non_publishing
            .iter()
            .find(|n| n.ecosystem == c.ecosystem.as_str())
        {
            return Ok(V::unv(
                "model_incomplete",
                format!(
                    "module {} of {at} publishes nothing the graph recognizes",
                    n.module
                ),
            )
            .ev([n.cite.clone()]));
        }
        let deps = self.dependencies(t, &vis, false)?;
        if let Some(why) = self.incomplete(&model, &deps)? {
            return Ok(V::unv("model_incomplete", why));
        }
        Ok(V::con(
            "not_published_complete",
            format!("no module of {at} publishes {cs} (complete static model)"),
        ))
    }

    fn publications(&self, t: &Tgt, vis: &Visible) -> Result<query::PublishesOut, Fatal> {
        let f = Filters {
            limit: GRAPH_LIMIT,
            include_nonprimary: false,
            include_transitive: false,
            include_internal: false,
            scopes: Vec::new(),
        };
        self.db()?.with(|conn| {
            query::publishes(conn, &t.id, &f, vis)
                .map_err(|_| crate::oplog::internal_at("claims.publishes", "deps_store"))
        })
    }

    // -----------------------------------------------------------------------
    // exposes
    // -----------------------------------------------------------------------

    fn exposes(&mut self, t: &Tgt, subject: &Value) -> Result<V, Fatal> {
        let s: ExposesSubject = match serde_json::from_value(subject.clone()) {
            Ok(s) => s,
            Err(e) => return Ok(invalid_v(&e.to_string())),
        };
        let (Ok(pc), Ok(dc)) = (
            parse_coordinate(&s.publication),
            parse_coordinate(&s.dependency),
        ) else {
            return Ok(invalid_v("malformed coordinate"));
        };
        let want = s.exposure.as_deref().unwrap_or("any");
        if !matches!(want, "compile" | "runtime" | "any") {
            return Ok(invalid_v("exposure must be compile, runtime or any"));
        }
        if self.coverage && pc.ecosystem == lanternfish_deps::Ecosystem::Bazel {
            return Ok(no_bazel_v());
        }
        let vis = self.dvis(t);
        let model = match self.model(t, &vis)? {
            Ok(m) => m,
            Err(v) => return Ok(v),
        };
        let at = short(&t.id, &t.ref_name);
        let (ps, ds) = (pc.to_string(), dc.to_string());
        let pubs = self.publications(t, &vis)?;
        let Some(publ) = published(&pubs, &pc) else {
            return Ok(V::unv(
                "publication_not_found",
                format!("{at} has no publication {ps} in the graph (it may be computed)"),
            ));
        };
        let module = publ.module.clone();
        let deps = self.dependencies(t, &vis, true)?;
        if deps.truncated {
            return Ok(V::unv(
                "cap",
                "the repo has more edges than one claim reads",
            ));
        }
        let declared: Vec<&EdgeOut> = deps
            .results
            .iter()
            .filter(|e| !e.transitive && same_coordinate(&e.coordinate, &dc) && !e.only_baseline())
            .collect();
        let own = declared.iter().find(|e| e.module == module);
        if let Some(e) = own.filter(|e| e.use_unknown) {
            return Ok(use_unknown_v(&at, &ds).ev(edge_cites(e)));
        }
        if let Some(e) = own {
            let v = match exposure_meets(&e.exposure, want, true) {
                Meets::Yes => V::sup("exposed", format!("{ps} passes {ds} on as {}", e.exposure)),
                Meets::No => V::con(
                    "not_exposed",
                    format!("{ps} passes {ds} on as {}", e.exposure),
                ),
                Meets::Unknown => V::unv(
                    "exposure_unknown",
                    format!(
                        "whether {ps} passes {ds} on is not settled ({})",
                        e.exposure
                    ),
                ),
            };
            return Ok(v
                .ev(edge_cites(e))
                .ev([publ.cite.clone()])
                .q(json!({"exposure": e.exposure, "published_form": e.published_form})));
        }
        if let Some(e) = declared.first() {
            // TODO(agent-tools §2.3 exposes, internal case): read impact's
            // link / link_exposure for the publishing module's internal
            // route to the declaring module instead of stopping here.
            return Ok(V::unv(
                "exposure_unknown",
                format!(
                    "{ds} is declared by {}, not by {ps}'s module; the internal link is not checked",
                    e.module
                ),
            )
            .ev(edge_cites(e)));
        }
        if let Some(v) = self.complete_negative(t, &model, &deps, &dc)? {
            return Ok(v);
        }
        // No consumer gets what the build of a package needs.
        let build = false;
        if let Some(v) = self.indirect_gap(t, &vis, dc.ecosystem, Some(&module), true, build)? {
            return Ok(v.ev([publ.cite.clone()]));
        }
        Ok(V::con(
            "not_exposed",
            format!("no module of {at} declares {ds} (complete static model)"),
        )
        .ev([publ.cite.clone()]))
    }

    // -----------------------------------------------------------------------
    // vendors
    // -----------------------------------------------------------------------

    fn vendors(&mut self, t: &Tgt, subject: &Value) -> Result<V, Fatal> {
        let s: VendorsSubject = match serde_json::from_value(subject.clone()) {
            Ok(s) => s,
            Err(e) => return Ok(invalid_v(&e.to_string())),
        };
        let at = short(&t.id, &t.ref_name);
        match (s.source, s.snippet, s.coordinate) {
            (Some(src), None, None) => {
                let Some((repo, rf, path, _)) = parse_cite(&src) else {
                    return Ok(invalid_v("source must be repo@ref:path"));
                };
                let file = Target::File(FileTarget {
                    repo: repo.to_string(),
                    ref_name: Some(rf.to_string()),
                    path: path.to_string(),
                });
                // The source itself is not a copy.
                let skip = (repo, rf, path);
                let mut cut = false;
                for mode in [WhereMode::Exact, WhereMode::Near] {
                    match self.where_rows(t, file.clone(), mode, Some(skip))? {
                        Where::Rows(rows, complete) => {
                            if let Some(c) = rows.first() {
                                let m = if mode == WhereMode::Exact {
                                    "exact"
                                } else {
                                    "near"
                                };
                                let a = if mode == WhereMode::Exact { "an" } else { "a" };
                                return Ok(V::sup("copy", format!("{at} holds {a} {m} copy"))
                                    .ev([c.clone()])
                                    .acc(rows)
                                    .q(json!({"match": m})));
                            }
                            cut |= !complete;
                        }
                        Where::Unknown => {
                            return Ok(V::unv("unknown_target", "source not found"));
                        }
                        Where::Invalid(v) => return Ok(v),
                    }
                }
                Ok(if cut {
                    budget_v()
                } else {
                    V::unv(
                        "no_copy_found",
                        format!(
                            "no exact or near copy in {at}; a renamed, edited or downloaded \
                             copy can fall below the thresholds"
                        ),
                    )
                })
            }
            (None, Some(snip), None) => {
                match self.where_rows(t, Target::Snippet(snip), WhereMode::Exact, None)? {
                    Where::Rows(rows, complete) => Ok(match rows.first() {
                        Some(c) => V::sup("copy", format!("{at} holds the snippet"))
                            .ev([c.clone()])
                            .acc(rows.clone())
                            .q(json!({"match": "exact"})),
                        None if !complete => budget_v(),
                        None => V::unv(
                            "no_copy_found",
                            format!("the snippet is not in {at}; an edited copy can differ"),
                        ),
                    }),
                    Where::Unknown => Ok(V::unv("unknown_target", UNKNOWN_TARGET)),
                    Where::Invalid(v) => Ok(v),
                }
            }
            (None, None, Some(co)) => {
                let Ok(c) = parse_coordinate(&co) else {
                    return Ok(invalid_v("malformed coordinate"));
                };
                if self.db.is_none() {
                    return Ok(V::unv(
                        "no_dep_graph",
                        "this server has no dependency graph",
                    ));
                }
                let vis = self.dvis(t);
                if let Err(v) = self.model(t, &vis)? {
                    return Ok(v);
                }
                let deps = self.dependencies(t, &vis, true)?;
                let cs = c.to_string();
                if let Some(e) = deps
                    .results
                    .iter()
                    .find(|e| e.kind == "gitlink" && same_coordinate(&e.coordinate, &c))
                {
                    return Ok(V::sup("copy", format!("{at} pins {cs} as a git submodule"))
                        .ev(edge_cites(e))
                        .q(json!({"match": "gitlink"})));
                }
                Ok(V::unv(
                    "no_copy_found",
                    format!(
                        "no gitlink to {cs} in {at}; a copied or downloaded package is not modelled"
                    ),
                ))
            }
            _ => Ok(invalid_v(
                "give exactly one of source, snippet or coordinate",
            )),
        }
    }

    /// `where_else` over the claimed ref, pinned to this call's snapshot.
    fn where_rows(
        &mut self,
        t: &Tgt,
        target: Target,
        mode: WhereMode,
        skip: Option<(&str, &str, &str)>,
    ) -> Result<Where, Fatal> {
        if self.over_budget() || self.listed > self.ctx.budgets().listing_entries {
            return Ok(Where::Rows(Vec::new(), false));
        }
        // `mode` applies to blob and file targets only.
        let mode = (!matches!(target, Target::Snippet(_))).then_some(mode);
        let a = WhereArgs {
            target,
            mode,
            scope: Some(ScopeArg {
                repos: Some(vec![t.id.clone()]),
                path: None,
            }),
            refs: Some(vec![t.ref_name.clone()]),
            k: Some(MAX_EVIDENCE + 1),
            snapshot: Some(self.ctx.snapshot_token().to_string()),
            response_format: None,
        };
        // What it reads is charged to this call's shared budgets, so a
        // batch of vendors claims verifies at most the cap plus one run.
        let mut m = Meter::default();
        let res = where_else_metered(self.core, self.p, &a, self.cancel.clone(), &mut m);
        self.spent = self.spent.saturating_add(m.verified_bytes);
        self.listed = self.listed.saturating_add(m.listed);
        let env = match res {
            Ok(env) => env,
            Err(e) if fatal(&e) || e.code == ErrorCode::SnapshotExpired => return Err(e),
            Err(e)
                if matches!(
                    e.code,
                    ErrorCode::UnknownRepo
                        | ErrorCode::UnknownRef
                        // Not served yet (TM-G10): unverifiable, never a
                        // refusal of the subject.
                        | ErrorCode::RefNotIndexed
                        | ErrorCode::UnknownPath
                        | ErrorCode::NotAFile
                        | ErrorCode::NotText
                ) =>
            {
                return Ok(Where::Unknown);
            }
            Err(e) => {
                return Ok(Where::Invalid(invalid_v(&format!(
                    "where_else refused the subject ({})",
                    e.code.as_str()
                ))));
            }
        };
        let skip_resolved = skip.and_then(|(r, f, p)| {
            let rh = self.ctx.resolve_repo(r).ok()?;
            let h = self.ctx.resolve_ref(&rh, f).ok()?;
            let (a, b) = self.ctx.ref_name(&h);
            Some((a.to_string(), b.to_string(), p.to_string()))
        });
        let rows: Vec<String> = env
            .results
            .occurrences
            .iter()
            .filter(|r| {
                skip_resolved
                    .as_ref()
                    .is_none_or(|(a, b, p)| !(r.repo == *a && r.ref_name == *b && r.path == *p))
            })
            .map(|r| cite(&r.repo, &r.ref_name, &r.path, r.line.map(|l| l as u32)))
            .collect();
        Ok(Where::Rows(rows, env.complete))
    }
}

enum Where {
    /// Citations (the source itself left out) and whether the search was
    /// complete.
    Rows(Vec<String>, bool),
    /// The source does not resolve for the caller.
    Unknown,
    /// The subject was refused.
    Invalid(V),
}

// ---------------------------------------------------------------------------
// Pure helpers
// ---------------------------------------------------------------------------

/// `repo@ref:path[#Lline]` → `(repo, ref, path, line)`. Repo ids hold no
/// `@`; ref names hold no `:`.
fn parse_cite(s: &str) -> Option<(&str, &str, &str, Option<u32>)> {
    let (repo, rest) = s.split_once('@')?;
    let (rf, rest) = rest.split_once(':')?;
    let (path, line) = match rest.rsplit_once("#L") {
        Some((p, l)) if !l.is_empty() && l.bytes().all(|b| b.is_ascii_digit()) => {
            (p, Some(l.parse().ok()?))
        }
        _ => (rest, None),
    };
    if repo.is_empty() || rf.is_empty() || path.is_empty() {
        return None;
    }
    Some((repo, rf, path, line))
}

/// `eco:name@range` → (`eco:name`, range). An npm scope's leading `@` is
/// part of the name.
/// Check a `depends_on` coordinate (`eco:name[@range]`) as the claim
/// would: `Err` names what is malformed.
pub(crate) fn check_dep_coordinate(s: &str) -> Result<(), &'static str> {
    let (craw, range) = split_range(s);
    let c = parse_coordinate(craw).map_err(|_| "malformed coordinate")?;
    match range {
        Some(r) if Asked::parse(c.ecosystem, r).is_none() => Err("malformed version range"),
        _ => Ok(()),
    }
}

fn split_range(s: &str) -> (&str, Option<&str>) {
    let Some((eco, name)) = s.split_once(':') else {
        return (s, None);
    };
    match name.rfind('@') {
        Some(i) if i > 0 => (&s[..eco.len() + 1 + i], Some(&name[i + 1..])),
        _ => (s, None),
    }
}

/// Whether the graph's coordinate `s` is the claimed `c`. A Go package
/// path is served by the module whose path is a prefix of it ending at
/// `/` (as `lf_deps_resolve` resolves it).
fn same_coordinate(s: &str, c: &Coordinate) -> bool {
    parse_coordinate(s).is_ok_and(|x| {
        x == *c
            || (x.ecosystem == lanternfish_deps::Ecosystem::Go
                && c.ecosystem == x.ecosystem
                && c.name
                    .strip_prefix(x.name.as_str())
                    .is_some_and(|rest| rest.starts_with('/')))
    })
}

/// Scopes the graph maps definitely (`other` is an unmapped Gradle
/// configuration, which may extend any of them).
fn mapped_scope(s: &str) -> bool {
    matches!(
        s,
        "compile"
            | "runtime"
            | "provided"
            | "peer"
            | "optional"
            | "test"
            | "dev"
            | "build"
            | "build-plugin"
            | "import"
    )
}

/// The segment of a coordinate's name the text belt searches.
fn last_segment(c: &Coordinate) -> &str {
    c.name
        .rsplit([':', '/'])
        .find(|s| !s.is_empty())
        .unwrap_or(&c.name)
}

/// Whether an edge scope counts for a claim scope.
fn scope_ok(claim: &str, edge: &str) -> bool {
    match claim {
        "all" => true,
        "dev" => matches!(edge, "test" | "dev"),
        "build" => matches!(edge, "build" | "build-plugin"),
        _ => matches!(
            edge,
            "compile" | "runtime" | "provided" | "peer" | "optional"
        ),
    }
}

fn is_cap_reason(r: &str) -> bool {
    r.split_whitespace()
        .next()
        .is_some_and(|w| w.ends_with("_cap"))
}

fn value_of(f: &facts::FactOut) -> &str {
    f.build.value.as_deref().unwrap_or("?")
}

/// The declaring citations of an edge.
fn edge_cites(e: &EdgeOut) -> Vec<String> {
    let mut v: Vec<String> = e
        .declared
        .iter()
        .chain(e.locked.iter())
        .map(|f| f.cite.clone())
        .collect();
    if let Some(r) = e.resolved.as_ref().and_then(|r| r.cite.clone()) {
        v.push(r);
    }
    v
}

/// Whether no file writes the dependency: the .NET SDK adds it.
fn of_sdk(e: &EdgeOut) -> bool {
    !e.declared.is_empty()
        && e.declared
            .iter()
            .all(|f| f.source == DepSource::Sdk.as_str())
}

/// The qualifiers of a direct edge.
fn direct_q(e: &EdgeOut) -> Value {
    let mut q = json!({"exposure": e.exposure, "via": "direct"});
    if of_sdk(e) {
        q["source"] = json!(DepSource::Sdk.as_str());
    }
    q
}

enum Meets {
    Yes,
    No,
    Unknown,
}

/// Whether an exposure meets a claimed one. Definite failures come only
/// from verdicts the caller sees (SV§7.4 masks a hidden basis to
/// `unknown`). `not_published` is definite for `exposes` (the claim names
/// a publication, §2.3) and not for `depends_on`, where it means the
/// declaring module publishes nothing (no `confirmed` / `differs`
/// verdict exists to read).
fn exposure_meets(e: &str, want: &str, published_claim: bool) -> Meets {
    match (e, want) {
        ("transitive_compile", _) => Meets::Yes,
        ("transitive_runtime", "runtime" | "any") => Meets::Yes,
        ("transitive_runtime", "compile") => Meets::No,
        ("dropped" | "bundled" | "not_transitive", _) => Meets::No,
        ("not_published", _) if published_claim => Meets::No,
        _ => Meets::Unknown,
    }
}

enum DirectV {
    /// The final verdict.
    Done(V),
    /// A verdict to fall back on when no transitive route settles more.
    Hold(V),
}

fn use_unknown_v(at: &str, cs: &str) -> V {
    V::unv(
        "model_incomplete",
        format!("whether the module of {at} that names {cs} has it needs evaluation"),
    )
}

/// The publication of `c`: of several, one of which it is certain that it is
/// one.
fn published<'p>(
    pubs: &'p query::PublishesOut,
    c: &Coordinate,
) -> Option<&'p query::PublicationOut> {
    let mut all = pubs
        .results
        .iter()
        .filter(|p| same_coordinate(&p.coordinate, c));
    let first = all.clone().next();
    all.find(|p| !p.publish_unknown).or(first)
}

/// Whether what has the scope `s` is there in `scope`: the project itself is
/// installed for its development too.
fn built_in(scope: &str, s: &str) -> bool {
    scope_ok(scope, s) || (scope == "dev" && matches!(s, "compile" | "runtime"))
}

fn direct_verdict(
    direct: &[&EdgeOut],
    (want, scope, own_only): (&str, &str, bool),
    range: Option<&(String, Asked)>,
    eco: lanternfish_deps::Ecosystem,
    at: &str,
    cs: &str,
) -> DirectV {
    // The exposure axis.
    let mut cands: Vec<&EdgeOut> = Vec::new();
    let mut definite_no: Option<&EdgeOut> = None;
    let mut unknown: Option<&EdgeOut> = None;
    for e in direct {
        if want == "any" {
            cands.push(e);
            continue;
        }
        match exposure_meets(&e.exposure, want, false) {
            Meets::Yes => cands.push(e),
            Meets::No => {
                definite_no.get_or_insert(e);
            }
            Meets::Unknown => {
                unknown.get_or_insert(e);
            }
        }
    }
    if cands.is_empty() {
        if let Some(e) = unknown {
            return DirectV::Hold(
                V::unv(
                    "exposure_unknown",
                    format!("{at} declares {cs}, but its exposure is {}", e.exposure),
                )
                .ev(edge_cites(e)),
            );
        }
        let e = definite_no.unwrap_or(direct[0]);
        return DirectV::Done(
            V::con(
                "exposure_mismatch",
                format!(
                    "{at} declares {cs} with exposure {}, not {want}",
                    e.exposure
                ),
            )
            .ev(edge_cites(e))
            .q(json!({"exposure": e.exposure})),
        );
    }
    let Some((rs, rr)) = range else {
        let python = eco == lanternfish_deps::Ecosystem::Pypi;
        let asked = |e: &EdgeOut| {
            let here = e.declared.iter().any(|f| scope_ok(scope, &f.scope));
            (here || !python) && !e.is_left_out(|s| scope_ok(scope, s))
        };
        let locked = |e: &EdgeOut| python && !own_only && e.is_locked(|s| built_in(scope, s));
        let Some(e) = cands.iter().find(|e| asked(e) || locked(e)) else {
            return DirectV::Hold(
                V::unv(
                    "fact_unresolved",
                    format!("{at} declares {cs}, but may not install it for that"),
                )
                .ev(edge_cites(cands[0])),
            );
        };
        return DirectV::Done(
            V::sup(
                "edge",
                match of_sdk(e) {
                    true => format!(
                        "the .NET SDK adds {cs} to {at} ({})",
                        e.sure_scopes().join("/")
                    ),
                    false => format!("{at} declares {cs} ({})", e.sure_scopes().join("/")),
                },
            )
            .ev(edge_cites(e))
            .q(direct_q(e)),
        );
    };
    let buckets: Vec<(&EdgeOut, &str)> = cands
        .iter()
        .flat_map(|e| {
            let left_out = e.is_left_out(|s| scope_ok(scope, s));
            // For what is there the lockfile has a word for each scope, and for
            // what is declared each requirement.
            let mut found = match own_only {
                true => e.buckets(rr, |s| built_in(scope, s)),
                false => e.buckets_there(rr, |s| built_in(scope, s)),
            };
            if left_out && own_only {
                // What another scope installs is not what this one asks for.
                let inside = found.iter_mut().filter(|b| **b == Some("inside"));
                inside.for_each(|b| *b = None);
            }
            found.into_iter().map(|b| (*e, b.unwrap_or("no_fact")))
        })
        .collect();
    if let Some((e, _)) = buckets.iter().find(|(_, b)| *b == "inside") {
        if !e.declared.is_empty() && !e.declared.iter().any(|f| scope_ok(scope, &f.scope)) {
            // It is there for another package that needs it.
            let why = format!("{at} pins {cs} inside {rs} in a lockfile");
            return DirectV::Done(V::sup("path", why).ev(edge_cites(e)));
        }
        return DirectV::Done(
            V::sup("edge", format!("{at} declares {cs}, built inside {rs}"))
                .ev(edge_cites(e))
                .q(direct_q(e)),
        );
    }
    if buckets.iter().all(|(_, b)| *b == "outside") {
        let e = buckets[0].0;
        return DirectV::Done(
            V::con("fact_outside", format!("{at} builds {cs} outside {rs}")).ev(edge_cites(e)),
        );
    }
    let (e, b) = buckets
        .iter()
        .find(|(_, b)| *b != "outside")
        .copied()
        .unwrap_or(buckets[0]);
    let code = match b {
        "maybe" => "fact_maybe",
        "unresolved" => "fact_unresolved",
        _ => "no_fact",
    };
    DirectV::Hold(
        V::unv(
            code,
            format!("{at} declares {cs}; its build version against {rs} is not settled"),
        )
        .ev(edge_cites(e)),
    )
}

/// The verdict of an `impact` witness path into the claimed repo
/// (`path[0].from` is the claimed repo, the last hop reaches the
/// publisher). Hop 0 is the claimed repo's own declaration: its published
/// form concerns the claimed repo's consumers, not the claim. Every later
/// hop is an artifact the claimed repo consumes: it must pass the
/// dependency on.
fn route_verdict(r: &ImpactOut, cs: &str, at: &str, want: &str, scope: &str) -> V {
    let hops = &r.path;
    let Some(last) = hops.last() else {
        return V::unv("route_unchecked", format!("no route into {at}"));
    };
    if hops.len() < 2 {
        return V::unv(
            "route_unchecked",
            format!("the nearest route from {cs} into {at} is a direct edge"),
        );
    }
    let all_cites: Vec<String> = hops.iter().map(|h| h.cite.clone()).collect();
    if !last.coordinate.eq_ignore_ascii_case(cs) && !coord_eq(&last.coordinate, cs) {
        return V::unv(
            "route_unchecked",
            format!(
                "the route found reaches {}'s publisher through {}, not {cs}",
                last.to, last.coordinate
            ),
        )
        .ev([hops[0].cite.clone(), last.cite.clone()])
        .acc(all_cites);
    }
    if let Some(h) = hops.iter().find(|h| h.use_unknown) {
        return use_unknown_v(&h.from, &h.coordinate)
            .ev([hops[0].cite.clone(), h.cite.clone(), last.cite.clone()])
            .acc(all_cites);
    }
    if !scope_ok(scope, &hops[0].scope) {
        return V::unv(
            "route_unchecked",
            format!("the route found starts in scope {}", hops[0].scope),
        )
        .ev([hops[0].cite.clone()])
        .acc(all_cites);
    }
    let mut runtime_only: Option<usize> = None;
    for (i, h) in hops.iter().enumerate().skip(1) {
        let n = i + 1;
        let linked = match h.link.as_deref() {
            Some("same_module") | None => None,
            Some("internal") => h.link_exposure.as_deref(),
            Some(_) => {
                return V::unv(
                    "route_unchecked",
                    format!(
                        "hop {n}: inside {}, the module consumed is not linked to the one \
                         declaring {}",
                        h.from, h.coordinate
                    ),
                )
                .ev([hops[0].cite.clone(), h.cite.clone(), last.cite.clone()])
                .acc(all_cites);
            }
        };
        for e in [Some(h.exposure.as_str()), linked].into_iter().flatten() {
            match e {
                "dropped" | "bundled" | "not_transitive" => {
                    let what = if linked == Some(e) {
                        format!("{}'s published artifact loses its own module ({e})", h.from)
                    } else {
                        format!("{} passes {} on as {e}", h.from, h.coordinate)
                    };
                    return V::unv(
                        "route_drops",
                        format!("the only route found loses it at hop {n}: {what}"),
                    )
                    .ev([hops[0].cite.clone(), h.cite.clone(), last.cite.clone()])
                    .acc(all_cites)
                    .q(json!({"hop": n, "exposure": e}));
                }
                "transitive_compile" => {}
                "transitive_runtime" => {
                    runtime_only.get_or_insert(n);
                }
                _ => {
                    return V::unv(
                        "route_unchecked",
                        format!(
                            "hop {n}: whether {} passes {} on is not settled ({e})",
                            h.from, h.coordinate
                        ),
                    )
                    .ev([hops[0].cite.clone(), h.cite.clone(), last.cite.clone()])
                    .acc(all_cites);
                }
            }
        }
    }
    let compile_start = matches!(hops[0].scope.as_str(), "compile" | "provided");
    if want == "compile" && (runtime_only.is_some() || !compile_start) {
        let n = runtime_only.unwrap_or(1);
        return V::unv(
            "route_drops",
            format!("the only route found reaches {cs} at run time only (hop {n})"),
        )
        .ev([hops[0].cite.clone(), last.cite.clone()])
        .acc(all_cites)
        .q(json!({"hop": n, "exposure": "transitive_runtime"}));
    }
    let deciding = runtime_only.map_or(last, |n| &hops[n - 1]);
    V::sup(
        "path",
        format!("{at} reaches {cs} through {} hop(s)", hops.len()),
    )
    .ev([hops[0].cite.clone(), last.cite.clone(), deciding.cite.clone()])
    .acc(all_cites)
    .q(json!({"via": "transitive", "depth": r.depth,
              "exposure": if runtime_only.is_some() { "transitive_runtime" } else { "transitive_compile" }}))
}

fn coord_eq(a: &str, b: &str) -> bool {
    match (parse_coordinate(a), parse_coordinate(b)) {
        (Ok(x), Ok(y)) => x == y,
        _ => false,
    }
}

// ---------------------------------------------------------------------------
// Concise text
// ---------------------------------------------------------------------------

fn st<'a>(v: &'a Value, k: &str) -> &'a str {
    v.get(k).and_then(Value::as_str).unwrap_or("")
}

/// One line per claim (design §2.2), whatever its values hold
/// ([`crate::meta::one_line`]).
pub fn concise(results: &Value) -> String {
    let mut out = Vec::new();
    for r in results.as_array().map(Vec::as_slice).unwrap_or_default() {
        let at = match r.get("ref").and_then(Value::as_str) {
            Some(rf) => short(st(r, "repo"), rf),
            None => st(r, "repo").to_string(),
        };
        let mut line = format!(
            "{AT_CLAIM}{}] {} {} {} {at} — {}",
            st(r, "id"),
            st(r, "verdict"),
            st(r, "reason_code"),
            st(r, "kind"),
            st(r, "reason")
        );
        let ev: Vec<&str> = r
            .get("evidence")
            .and_then(Value::as_array)
            .map(|a| a.iter().filter_map(Value::as_str).collect())
            .unwrap_or_default();
        if !ev.is_empty() {
            line.push_str(&format!(" | {}", ev.join(", ")));
        }
        if let Some(c) = r.get("cite_check").and_then(Value::as_str) {
            line.push_str(&format!("  cite:{c}"));
            if let Some(b) = r.get("better_cite").and_then(Value::as_str) {
                line.push_str(&format!(" → {b}"));
            }
        }
        out.push(line);
    }
    crate::meta::join_lines(&out)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Results that are exactly full without a note lose a claim with one.
    #[test]
    fn the_results_leave_room_for_the_query_note() {
        let claims = |n: usize| {
            vec![ClaimOut {
                id: "0".into(),
                kind: "contains".into(),
                repo: "h/r".into(),
                ref_name: None,
                verdict: "supported",
                reason_code: "found",
                reason: String::new(),
                evidence: vec!["x".repeat(n)],
                cite_check: None,
                better_cite: None,
                qualifiers: None,
            }]
        };
        let size = serde_json::to_vec(&claims(0)).unwrap().len();
        let full = || claims(MAX_STRUCTURED_BYTES - size);
        assert!(!cap(&mut full(), false, 0));
        let note = crate::meta::note_bytes(crate::meta::query_note("\u{FFFD}"));
        assert!(note > 0);
        assert!(cap(&mut full(), false, note));

        // The text has a limit of its own.
        let fits = |n: &usize| !cap(&mut claims(*n), true, 0);
        let most = (0..=MAX_CONCISE_BYTES).rev().find(fits).unwrap();
        assert!(!cap(&mut claims(most), false, note));
        assert!(cap(&mut claims(most), true, note));
    }

    #[test]
    fn cites_parse() {
        assert_eq!(
            parse_cite("h/a/b@main:src/x.rs#L12"),
            Some(("h/a/b", "main", "src/x.rs", Some(12)))
        );
        assert_eq!(
            parse_cite("h/a/b@refs/tags/v1:a#b.txt"),
            Some(("h/a/b", "refs/tags/v1", "a#b.txt", None))
        );
        assert_eq!(parse_cite("h/a/b:main"), None);
        assert_eq!(parse_cite("h/a/b@main:"), None);
    }

    #[test]
    fn every_value_of_a_claim_stays_on_its_line() {
        let r = json!([
            {"id": "c1", "verdict": "supported", "reason_code": "declared", "kind": "depends_on",
             "repo": "h/a", "ref": "refs/heads/main", "reason": "declares lib ^1",
             "evidence": ["h/a@main:p#L1", "h/a@main:q#L2"], "cite_check": "moved",
             "better_cite": "h/a@main:p#L3"},
            {"id": "c2", "verdict": "unverifiable", "reason_code": "cap", "kind": "contains",
             "repo": "h/b", "reason": "cut"}
        ]);
        crate::meta::line_tests::assert_one_line_each("claims", &r, &[], concise);
        assert_eq!(
            concise(&r),
            "[c1] supported declared depends_on h/a@main — declares lib ^1 | h/a@main:p#L1, \
             h/a@main:q#L2  cite:moved → h/a@main:p#L3\n\
             [c2] unverifiable cap contains h/b — cut"
        );
    }

    #[test]
    fn ranges_split_after_the_name() {
        assert_eq!(
            split_range("npm:@acme/ui@^1.2"),
            ("npm:@acme/ui", Some("^1.2"))
        );
        assert_eq!(split_range("npm:@acme/ui"), ("npm:@acme/ui", None));
        assert_eq!(split_range("maven:g:a@[1,2)"), ("maven:g:a", Some("[1,2)")));
        assert_eq!(split_range("maven:g:a"), ("maven:g:a", None));
    }

    #[test]
    fn last_segments() {
        let c = parse_coordinate("maven:org.example:codec").unwrap();
        assert_eq!(last_segment(&c), "codec");
        let c = parse_coordinate("npm:@acme/ui").unwrap();
        assert_eq!(last_segment(&c), "ui");
        let c = parse_coordinate("go:example.com/acme/lib").unwrap();
        assert_eq!(last_segment(&c), "lib");
    }

    #[test]
    fn reasons_are_cut_on_a_char_boundary() {
        let s = "é".repeat(200);
        let c = cut(&s, MAX_REASON_BYTES);
        assert!(c.len() <= MAX_REASON_BYTES);
        assert!(c.ends_with('…'));
        // A three-byte char whose boundary falls at the old cut's first
        // try but not at its slice: this panicked before.
        for pad in 0..3 {
            let s = format!("{}{}", "a".repeat(pad), "€".repeat(100));
            let c = cut(&s, MAX_REASON_BYTES);
            assert!(c.len() <= MAX_REASON_BYTES, "{pad}");
            assert!(c.len() >= MAX_REASON_BYTES - 2 - '…'.len_utf8(), "{pad}");
            assert!(c.ends_with('…'), "{pad}");
        }
        // A four-byte char, at each offset (backlog R60's test gap).
        for pad in 0..4 {
            let s = format!("{}{}", "a".repeat(pad), "😀".repeat(60));
            let c = cut(&s, MAX_REASON_BYTES);
            assert!(c.len() <= MAX_REASON_BYTES, "{pad}");
            assert!(c.len() >= MAX_REASON_BYTES - 3 - '…'.len_utf8(), "{pad}");
            assert!(c.ends_with('…'), "{pad}");
        }
        // Every limit from the ellipsis up, over one-, two-, three- and
        // four-byte chars: within the limit, a prefix of the text, and
        // never more than three bytes short of the room there was.
        let s = "aé€😀".repeat(8);
        for max in '…'.len_utf8()..=s.len() + 1 {
            let c = cut(&s, max);
            assert!(c.len() <= max, "{max}");
            if s.len() <= max {
                assert_eq!(c, s, "{max}");
                continue;
            }
            let body = c.strip_suffix('…').unwrap();
            assert!(s.starts_with(body), "{max}");
            assert!(body.len() + 3 >= max - '…'.len_utf8(), "{max}");
        }
    }

    /// The reason of a refused subject: the whole hint, the hint without
    /// its quoted rewrite, or no hint; never a cut one.
    #[test]
    fn a_refusal_hint_is_whole_or_absent() {
        let reason = |q: &str| {
            let e = crate::qs::parse(q, Default::default()).unwrap_err();
            let why = refusal_why(e.code.as_str(), e.detail.as_deref(), e.hint.as_deref());
            cut(&format!("invalid claim: {why}"), MAX_REASON_BYTES)
        };
        // Whole: 160 bytes exactly.
        let r = reason("Repo:x");
        assert_eq!(
            r,
            "invalid claim: unsupported_query: `Repo:` is not a field (to search for this \
             text, write `\"Repo:x\"`; field names are lower-case, so for the field write \
             `repo:`)"
        );
        assert_eq!(r.len(), MAX_REASON_BYTES);
        // One byte more, or a multi-byte value: the rewrite is left out.
        // And a one-byte term whose rewrite is escaped (backlog R60):
        // `"Repo:\\."` is two bytes longer than `"Repo:x"`, so it is
        // left out whole, not cut.
        // A `\` gives two readings (R60, M1); both go, whole.
        for q in ["Repo:xy", "Repo:é", "Repo:日本語", "Repo:.", r"Repo:\."] {
            assert_eq!(
                reason(q),
                "invalid claim: unsupported_query: `Repo:` is not a field (field names are \
                 lower-case, so for the field write `repo:`)",
                "{q}"
            );
        }
        // The general sentence in place of a rewrite is left out the same way.
        assert_eq!(
            reason(&format!("Repo:{}", "x".repeat(300))),
            "invalid claim: unsupported_query: `Repo:` is not a field (field names are \
             lower-case, so for the field write `repo:`)"
        );
        // The commit and context hints do not fit even without the rewrite:
        // no hint, for a short, a long and a multi-byte term.
        for (q, n) in [
            ("author:alice", "author"),
            (&*format!("author:{}", "a".repeat(300)), "author"),
            ("m:日本語", "m"),
            ("type:diff", "type"),
        ] {
            assert_eq!(
                reason(q),
                format!("invalid claim: unsupported_query: `{n}:` is not in the query subset"),
                "{q}"
            );
        }
        assert_eq!(
            reason("context:é"),
            "invalid claim: unsupported_query: `context:` is not in the query subset"
        );
        // A detail too long on its own is cut (it echoes the caller's
        // value); the hint is not sent at all.
        let r = reason(&format!("repo:{}@v1", "€".repeat(60)));
        assert!(r.len() <= MAX_REASON_BYTES && r.ends_with('…'), "{r}");
        assert!(
            r.starts_with("invalid claim: unsupported_query: `repo:€€"),
            "{r}"
        );
        assert!(!r.contains('('), "{r}");
    }

    #[test]
    fn the_definition_is_closed() {
        let d = definition();
        assert_eq!(d["name"], json!(NAME));
        assert_eq!(d["inputSchema"]["additionalProperties"], json!(false));
    }

    #[test]
    fn codes_are_unique() {
        let mut seen = HashSet::new();
        for (_, c) in REASON_CODES {
            assert!(seen.insert(c), "{c}");
        }
    }
}

#[cfg(test)]
mod cut_tests {
    use super::*;

    /// The concise cap holds for the text as shown, where a control
    /// character takes six bytes: trailing claims become `cap`.
    #[test]
    fn cap_measures_the_text_as_shown() {
        let one = ClaimOut {
            id: "a".into(),
            kind: "contains".into(),
            repo: "h/a".into(),
            ref_name: None,
            verdict: "supported",
            reason_code: "found",
            reason: "r".into(),
            evidence: vec!["\u{7f}".repeat(400)],
            cite_check: None,
            better_cite: None,
            qualifiers: None,
        };
        let mut claims = vec![one; MAX_CLAIMS];
        let text = |c: &[ClaimOut]| concise(&serde_json::to_value(c).unwrap());
        assert!(text(&claims).len() > MAX_CONCISE_BYTES);
        assert!(text(&claims).replace("U+007F", "x").len() < MAX_CONCISE_BYTES);
        assert!(cap(&mut claims, true, 0));
        assert!(text(&claims).len() <= MAX_CONCISE_BYTES);
        assert_eq!(claims[0].reason_code, "found");
        assert_eq!(claims[MAX_CLAIMS - 1].reason_code, "cap");
    }

    #[test]
    fn both_cuts_are_named() {
        use Truncation::{Budget, Cap};
        let of = |b, was, c| cut_reason(b, was, c).map(|t| (t.kind, t.also));
        assert_eq!(of(true, true, true), Some((Budget, vec![Cap])));
        assert_eq!(of(true, true, false), Some((Budget, vec![])));
        assert_eq!(of(false, true, true), Some((Cap, vec![Budget])));
        assert_eq!(of(false, false, true), Some((Cap, vec![])));
        assert_eq!(of(false, false, false), None);
    }
}
