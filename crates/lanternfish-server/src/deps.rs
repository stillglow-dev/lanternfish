//! The opt-in, namespaced dependency toolset `lf_deps_*` (design §6: P5b,
//! outside the frozen default set): `lf_deps_dependents`,
//! `lf_deps_dependencies`, `lf_deps_publishes`, `lf_deps_resolve`,
//! `lf_deps_impact`, and the build-fact tools `lf_deps_build_facts` and
//! `lf_deps_resolved_versions` (design build-facts §6) over
//! [`lanternfish_deps::query`] and [`lanternfish_deps::facts::serve`]
//! against a read-only graph database (`--deps-db`).
//!
//! **Build facts.** Versions are statically resolved per `(repo, ref)`
//! and selected per caller (design build-facts §5.3): a value a hidden
//! publisher supplies reads exactly as one from a publisher outside the
//! corpus. `lf_deps_resolved_versions` rows with no value make the answer
//! `complete: false` with one `unresolved_version` `skipped[]` entry per
//! `(repo, ref)` (a proposed additive reason, like `no_visible_default`).
//!
//! **Visibility (D18).** Every call computes the principal's view through
//! [`Core::begin`] and passes it to the graph as
//! [`Visible::Refs`]: the exact `(repo, full ref name)` pairs the principal
//! may see. The graph removes facts of every other `(repo, ref)` before it
//! counts, ranks or walks anything, and reports a resolution to an invisible
//! publisher as `external`. `Visible::Refs` is used even when every ref is
//! visible, so a restricted and an unrestricted principal run the same code
//! path.
//!
//! **Errors.** Repo arguments go through [`crate::core::Ctx::resolve_repo`]
//! first, so a hidden repo and a nonexistent one give the identical
//! `unknown_repo`. Coordinate and version-range syntax errors are
//! `invalid_argument` carrying only the caller's strings; anything else the
//! graph reports is `internal`, with no detail.
//!
//! **Caps.** `limit` is at most [`MAX_LIMIT`], `max_depth` at most
//! [`MAX_DEPTH`]. With concise text the rendered lines are at most
//! [`MAX_CONCISE_BYTES`] and the structured results at most
//! [`MAX_STRUCTURED_BYTES`]; with detailed text the structured results are
//! at most [`MAX_RESULT_BYTES`]. Past a cap, trailing entries are dropped
//! from both and the envelope says `complete: false` (`cap`).

use std::collections::{BTreeSet, HashSet};
use std::path::Path;
use std::sync::{Arc, Mutex};

use lanternfish_deps::facts::serve as facts;
use lanternfish_deps::facts::store::build_facts_missing;
use lanternfish_deps::facts::{indirect, manifests};
use lanternfish_deps::query::{
    self, Filters, IMPACT_DEFAULT_SCOPES, Visible, parse_asked, parse_coordinate,
};
use lanternfish_deps::version::parse_query_range;
use lanternfish_deps::{Coordinate, Ecosystem, Scope as DepScope};
use rusqlite::Connection;
use serde::Deserialize;
use serde_json::{Value, json};

use crate::core::{Core, Ctx};
use crate::error::{ErrorCode, ToolError};
use crate::meta::{Envelope, SkipScope, Skipped, Truncation, TruncationReason};
use crate::principal::Principal;

/// The tool names, in `tools/list` order.
pub const DEPS_TOOL_NAMES: [&str; 7] = [
    "lf_deps_dependents",
    "lf_deps_dependencies",
    "lf_deps_publishes",
    "lf_deps_resolve",
    "lf_deps_impact",
    "lf_deps_build_facts",
    "lf_deps_resolved_versions",
];

/// Default `limit`.
pub const DEFAULT_LIMIT: usize = 50;
/// Largest `limit`.
pub const MAX_LIMIT: usize = 200;
/// Default `max_depth` of `lf_deps_impact`.
pub const DEFAULT_DEPTH: usize = 8;
/// Largest `max_depth` of `lf_deps_impact`.
pub const MAX_DEPTH: usize = 16;
/// Most bytes of the structured `results` (compact JSON) with
/// `response_format: "detailed"`. Below the text cap
/// ([`crate::tools::MAX_TEXT_BYTES`], 48 KiB) with room for the envelope
/// facts, so a client that shows the model only the text block sees whole
/// results and `complete: false (cap)`.
pub const MAX_RESULT_BYTES: usize = 44 << 10;
/// Most bytes of the concise text body (one line per row). Leaves room
/// in the text cap for the envelope facts (up to 50 `skipped[]` lines),
/// so the body is never cut: rows that do not fit are dropped from the
/// structured results too and the envelope says `complete: false (cap)`.
pub const MAX_CONCISE_BYTES: usize = 32 << 10;

/// The server instructions paragraph for the deps toolset.
pub const DEPS_INSTRUCTIONS: &str = "\
- The lf_deps_* tools answer package-dependency questions from a static \
graph of the manifests and lockfiles (Maven/Gradle, npm, Go, Cargo, PyPI, \
NuGet, git submodules; Bazel files are not read) on the refs it was built \
from: each repo's default branch, or every pinned ref. A visible ref the graph does not cover, \
or that changed since it was built, is reported as a no_dep_graph shortfall. \
Coordinates are ecosystem:name \
(\"maven:com.example:widget\", \"npm:@acme/ui\", \"go:example.com/acme/lib\"). \
lf_deps_dependents: who depends on a coordinate; lf_deps_dependencies: what a \
repo depends on and how each edge resolved; lf_deps_publishes: what a repo \
publishes; lf_deps_resolve: which repo publishes a coordinate; \
lf_deps_impact: transitive dependents of a repo (takes a repo id, not a \
coordinate); lf_deps_build_facts: the version each module of a repo@ref \
actually builds with, and why; lf_deps_resolved_versions: which repos build \
a coordinate at which version, inside or outside a range. Versions marked \
resolved are statically resolved build facts with a citation chain: \
\"range\" means the build tool picks within it, \"unresolved\" says why. \
Every fact cites repo@ref:path#Lline; `hidden` counts what the \
default filters left out. Edges are as declared in source build files; \
published_form says whether the published artifact keeps them (confirmed, \
differs, unchecked) and exposure what its consumers inherit: \
transitive_compile is inherited, transitive_runtime is inherited at run \
time only, conditional only under its note, dropped/bundled/not_transitive/\
not_published are not inherited, and unknown is not settled (never read it \
as absent). The graph is static: confirm with read_file or search_code when \
it matters.";

/// What the four tools that can list indirect packages say about the ones
/// the graph does not hold ([`indirect_skip`]).
const INDIRECT_TEXT: &str = "Indirect packages (pulled in by another package) are held only for \
Go (go 1.17+), uv, poetry and compiled requirements files, NuGet lockfiles and Gradle lockfiles, \
not for npm, yarn, pnpm, bun, Cargo or Maven, nor without a lockfile. When they are asked for and \
a module in scope lacks them, the answer is complete=false with indirect_not_read in skipped: no \
row is then not proof that a package is unused.";

/// A read-only dependency graph, shared by every request.
#[derive(Clone)]
pub struct DepsDb {
    conn: Arc<Mutex<Connection>>,
}

impl std::fmt::Debug for DepsDb {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("DepsDb")
    }
}

impl DepsDb {
    /// Open a `lanternfish-deps build` output read-only.
    pub fn open(path: &Path) -> anyhow::Result<Self> {
        Ok(DepsDb {
            conn: Arc::new(Mutex::new(lanternfish_deps::store::open_read_only(path)?)),
        })
    }

    /// Why the graph has no build facts to answer from, if it has none.
    pub fn build_facts_missing(&self) -> Option<&'static str> {
        let conn = self.conn.lock().ok()?;
        build_facts_missing(&conn)
    }

    pub(crate) fn with<T>(
        &self,
        f: impl FnOnce(&Connection) -> Result<T, ToolError>,
    ) -> Result<T, ToolError> {
        let guard = self
            .conn
            .lock()
            .map_err(|_| crate::oplog::internal_at("deps.lock", "deps_store"))?;
        f(&guard)
    }
}

fn obj(props: Value, required: &[&str]) -> Value {
    json!({
        "type": "object",
        "properties": props,
        "required": required,
        "additionalProperties": false,
    })
}

/// The `tools/list` entries of the deps toolset.
pub fn definitions() -> Vec<Value> {
    let ann = |title: &str| {
        json!({"title": title, "readOnlyHint": true, "destructiveHint": false,
               "idempotentHint": true, "openWorldHint": false})
    };
    let def = |name: &str, title: &str, desc: String, schema: Value| {
        json!({"name": name, "title": title, "description": desc,
               "inputSchema": schema, "annotations": ann(title)})
    };
    let coord = "package coordinate ecosystem:name, ecosystem one of maven, npm, go, cargo, \
                 pypi, nuget, git-submodule (e.g. maven:com.example:widget, \
                 npm:@acme/ui, go:example.com/acme/lib); a Go package path resolves to its \
                 module by prefix";
    let common = || {
        json!({
            "limit": {"type": "integer", "minimum": 1, "maximum": MAX_LIMIT, "default": DEFAULT_LIMIT,
                      "description": "most entries returned"},
            "include_nonprimary": {"type": "boolean", "default": false,
                      "description": "also count fixture, example, vendored and build-logic modules"},
            "snapshot": {"type": "string", "description": "snapshot token from an earlier response (pins the view)"},
            "response_format": {"type": "string", "enum": ["concise", "detailed"], "default": "concise",
                      "description": "text rendering: compact JSON of the results, or the full envelope"},
        })
    };
    let with = |extra: Value, required: &[&str]| {
        let mut props = common();
        if let (Some(p), Value::Object(e)) = (props.as_object_mut(), extra) {
            p.extend(e);
        }
        obj(props, required)
    };
    let repo = json!({"type": "string", "description": "repo id, e.g. host/owner/name"});
    vec![
        def(
            "lf_deps_dependents",
            "Package dependents",
            format!(
                "Which repos and modules depend on a package coordinate (on the refs the \
                 graph was built from; a visible ref not covered, or changed, is reported as \
                 a no_dep_graph shortfall), with declared and locked versions and a repo@ref:path#Lline citation per \
                 edge. Other repos first. hidden counts what the default filters left out. \
                 Edges are as declared in source build files; published_form says whether \
                 the published artifact keeps them; do not treat differs/unchecked edges as \
                 confirmed dependencies. resolved is the statically resolved build version \
                 (range: the build tool picks within it; unresolved: says why); \
                 version_range compares it. {INDIRECT_TEXT} Default limit {DEFAULT_LIMIT}.\nExamples:\n\
                 {{\"coordinate\": \"maven:com.example:widget\"}}\n\
                 {{\"coordinate\": \"npm:@acme/ui\", \"version_range\": \"<2.1.0\", \"include_transitive\": true}}"
            ),
            with(
                json!({
                    "coordinate": {"type": "string", "description": coord},
                    "include_transitive": {"type": "boolean", "default": false,
                        "description": "also count the indirect packages the graph holds (see indirect_not_read)"},
                    "version_range": {"type": "string",
                        "description": "keep dependents whose locked (else declared) version is in this range, in the ecosystem's grammar"},
                }),
                &["coordinate"],
            ),
        ),
        def(
            "lf_deps_dependencies",
            "Repo dependencies",
            format!(
                "Everything a repo's modules depend on (on the refs the graph was built from; \
                 a visible ref not covered, or changed, is reported as a no_dep_graph \
                 shortfall), and how each edge resolved: cross-repo (to the corpus repo that publishes it), ambiguous, \
                 unresolved or external, with citations and parser diagnostics. \
                 Edges are as declared in source build files; published_form says whether \
                 the published artifact keeps them; do not treat differs/unchecked edges as \
                 confirmed dependencies. resolved is the statically resolved build version \
                 (range: the build tool picks within it; unresolved: says why). \
                 {INDIRECT_TEXT} Default limit {DEFAULT_LIMIT}.\nExamples:\n\
                 {{\"repo\": \"host/acme/api\"}}\n\
                 {{\"repo\": \"host/acme/api\", \"include_internal\": true, \"limit\": 100}}"
            ),
            with(
                json!({
                    "repo": repo,
                    "include_transitive": {"type": "boolean", "default": false,
                        "description": "also list the indirect packages the graph holds (see indirect_not_read)"},
                    "include_internal": {"type": "boolean", "default": false,
                        "description": "also list same-repo edges"},
                }),
                &["repo"],
            ),
        ),
        def(
            "lf_deps_publishes",
            "Repo publications",
            "The package coordinates a repo publishes from its manifests (on the refs the graph \
             was built from; a visible ref not covered, or changed, is reported as a \
             no_dep_graph shortfall), with how many other repos depend on each, and the modules that publish nothing \
             with why.\nExample: {\"repo\": \"host/acme/widget\"}"
                .into(),
            with(
                json!({
                    "repo": repo,
                    "include_transitive": {"type": "boolean", "default": false,
                        "description": "not supported: the counts are of repos that declare the coordinate. true answers the same, with complete=false and indirect_not_counted in skipped"},
                }),
                &["repo"],
            ),
        ),
        def(
            "lf_deps_resolve",
            "Resolve coordinate",
            "Which corpus repo (if any) publishes a coordinate: in-corpus, ambiguous \
             (several publishers, forks clustered), external (depended on, published by no \
             corpus repo) or unknown, with confidence and citations.\nExamples:\n\
             {\"coordinate\": \"maven:com.example:widget\"}\n\
             {\"coordinate\": \"go:example.com/acme/lib/retry\"}"
                .into(),
            obj(
                json!({
                    "coordinate": {"type": "string", "description": coord},
                    "snapshot": {"type": "string", "description": "snapshot token from an earlier response (pins the view)"},
                    "response_format": {"type": "string", "enum": ["concise", "detailed"], "default": "concise",
                        "description": "text rendering: compact JSON of the results, or the full envelope"},
                }),
                &["coordinate"],
            ),
        ),
        def(
            "lf_deps_impact",
            "Change impact",
            format!(
                "Transitive dependents of a repo (a repo id, not a coordinate): a \
                 breadth-first walk over reverse cross-repo edges between the refs the graph \
                 was built from (a visible ref not covered, or changed, is reported as a \
                 no_dep_graph shortfall), nearest first, with depth and one cited witness path per dependent. Follows \
                 compile, runtime, provided, peer and build edges by default; \
                 excluded_by_scope lists dependents only other scopes reach. Edges are as \
                 declared in source build files: each hop's published_form says whether the \
                 published artifact keeps it, link whether the module the previous hop \
                 consumed reaches the declaring module, and path_form is the worst along the \
                 path; do not treat differs/unchecked paths as confirmed. Nothing is pruned \
                 for it. Each hop's resolved is the statically resolved build version. max_depth \
                 1..={MAX_DEPTH} (default {DEFAULT_DEPTH}).\nExamples:\n\
                 {{\"repo\": \"host/acme/widget\"}}\n\
                 {{\"repo\": \"host/acme/widget\", \"max_depth\": 2, \"include_test\": true}}"
            ),
            with(
                json!({
                    "repo": repo,
                    "max_depth": {"type": "integer", "minimum": 1, "maximum": MAX_DEPTH, "default": DEFAULT_DEPTH},
                    "include_transitive": {"type": "boolean", "default": false,
                        "description": "not supported: the walk follows declared edges only. true answers the same, with complete=false and indirect_not_counted in skipped"},
                    "include_test": {"type": "boolean", "default": false,
                        "description": "also follow test, dev and BOM-import edges"},
                    "include_build_plugin": {"type": "boolean", "default": false,
                        "description": "also follow build-plugin edges"},
                    "include_other": {"type": "boolean", "default": false,
                        "description": "also follow unmapped Gradle configurations"},
                }),
                &["repo"],
            ),
        ),
        def(
            "lf_deps_build_facts",
            "Build facts",
            format!(
                "The version each module of a repo@ref actually builds with (lockfile beats \
                 declaration), what the declarations alone give, and the cited chain that \
                 supplies it (properties, parents, BOMs, catalogs, platforms, CPM, lockfiles), \
                 statically, without running the build. kind exact | range (the build tool \
                 picks within it) | unresolved (reason says why, e.g. external_bom g:a:V). \
                 Submodule pins map the gitlink commit to tags. {INDIRECT_TEXT} Default limit \
                 {DEFAULT_LIMIT}.\nExamples:\n\
                 {{\"repo\": \"host/acme/api\", \"coordinate\": \"maven:org.example:codec\"}}\n\
                 {{\"repo\": \"host/acme/api\", \"ref\": \"v3.2.0\", \"module\": \"svc/pom.xml\"}}"
            ),
            obj(
                json!({
                    "repo": repo,
                    "ref": {"type": "string", "description": "branch or tag (default: the default branch)"},
                    "module": {"type": "string", "description": "a module's manifest path or directory"},
                    "coordinate": {"type": "string", "description": coord},
                    "scope": {"type": "string", "description": "only this scope (compile, runtime, test, ...)"},
                    "include_lock_only": {"type": "boolean", "default": false,
                        "description": "also list the indirect packages the graph holds (see indirect_not_read)"},
                    "include_nonprimary": {"type": "boolean", "default": false,
                        "description": "also list fixture, example, vendored and build-logic modules"},
                    "limit": {"type": "integer", "minimum": 1, "maximum": MAX_LIMIT, "default": DEFAULT_LIMIT,
                        "description": "most facts returned"},
                    "snapshot": {"type": "string", "description": "snapshot token from an earlier response (pins the view)"},
                    "response_format": {"type": "string", "enum": ["concise", "detailed"], "default": "concise",
                        "description": "text rendering: one line per fact, or the full envelope with every chain"},
                }),
                &["repo"],
            ),
        ),
        def(
            "lf_deps_resolved_versions",
            "Resolved versions",
            format!(
                "Which repos build a coordinate at which statically resolved version, across \
                 default branches (or refs). With range, rows are split into inside, outside \
                 and maybe (a range that straddles it, or not comparable); outside=true \
                 (default) returns outside plus maybe rows, never dropping maybe. Unresolved \
                 rows are listed with reasons and make the answer complete=false. Counts are \
                 per bucket. {INDIRECT_TEXT} Default limit {DEFAULT_LIMIT}.\nExamples:\n\
                 {{\"coordinate\": \"maven:org.example:codec\", \"range\": \"[1.16,)\"}}\n\
                 {{\"coordinate\": \"npm:lodash\", \"range\": \">=4.17.21\", \"group_by\": \"repo\"}}"
            ),
            obj(
                json!({
                    "coordinate": {"type": "string", "description": coord},
                    "range": {"type": "string", "description": "version range R in the ecosystem's grammar"},
                    "outside": {"type": "boolean", "default": true,
                        "description": "with range: list outside (true) or inside (false) rows; maybe rows are always listed"},
                    "refs": {"type": "array", "items": {"type": "string"},
                        "description": "branches, tags or globs (refs/heads/release/*); default: default branches"},
                    "scope": {"type": "string", "description": "only this scope (compile, runtime, test, ...)"},
                    "include_lock_only": {"type": "boolean", "default": true,
                        "description": "also count the indirect packages the graph holds (see indirect_not_read)"},
                    "include_nonprimary": {"type": "boolean", "default": false,
                        "description": "also count fixture, example, vendored and build-logic modules"},
                    "group_by": {"type": "string", "enum": ["version", "repo"], "default": "version",
                        "description": "row order: by bucket and version, or by repo"},
                    "limit": {"type": "integer", "minimum": 1, "maximum": MAX_LIMIT, "default": DEFAULT_LIMIT,
                        "description": "most rows returned"},
                    "snapshot": {"type": "string", "description": "snapshot token from an earlier response (pins the view)"},
                    "response_format": {"type": "string", "enum": ["concise", "detailed"], "default": "concise",
                        "description": "text rendering: one line per row, or the full envelope"},
                }),
                &["coordinate"],
            ),
        ),
    ]
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct DependentsArgs {
    coordinate: String,
    version_range: Option<String>,
    limit: Option<usize>,
    include_nonprimary: Option<bool>,
    include_transitive: Option<bool>,
    snapshot: Option<String>,
    #[allow(dead_code)]
    response_format: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct RepoArgs {
    repo: String,
    include_internal: Option<bool>,
    limit: Option<usize>,
    include_nonprimary: Option<bool>,
    include_transitive: Option<bool>,
    snapshot: Option<String>,
    #[allow(dead_code)]
    response_format: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct PublishesArgs {
    repo: String,
    limit: Option<usize>,
    include_nonprimary: Option<bool>,
    include_transitive: Option<bool>,
    snapshot: Option<String>,
    #[allow(dead_code)]
    response_format: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct ResolveArgs {
    coordinate: String,
    snapshot: Option<String>,
    #[allow(dead_code)]
    response_format: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct ImpactArgs {
    repo: String,
    max_depth: Option<usize>,
    include_test: Option<bool>,
    include_build_plugin: Option<bool>,
    include_other: Option<bool>,
    limit: Option<usize>,
    include_nonprimary: Option<bool>,
    include_transitive: Option<bool>,
    snapshot: Option<String>,
    #[allow(dead_code)]
    response_format: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct BuildFactsArgs {
    repo: String,
    #[serde(rename = "ref")]
    ref_name: Option<String>,
    module: Option<String>,
    coordinate: Option<String>,
    scope: Option<String>,
    include_lock_only: Option<bool>,
    include_nonprimary: Option<bool>,
    limit: Option<usize>,
    snapshot: Option<String>,
    #[allow(dead_code)]
    response_format: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct ResolvedVersionsArgs {
    coordinate: String,
    range: Option<String>,
    outside: Option<bool>,
    refs: Option<Vec<String>>,
    scope: Option<String>,
    include_lock_only: Option<bool>,
    include_nonprimary: Option<bool>,
    group_by: Option<String>,
    limit: Option<usize>,
    snapshot: Option<String>,
    #[allow(dead_code)]
    response_format: Option<String>,
}

fn scope_arg(s: Option<&str>) -> Result<Vec<DepScope>, ToolError> {
    match s {
        None => Ok(Vec::new()),
        Some(x) => serde_json::from_value::<DepScope>(Value::String(x.trim().to_string()))
            .map(|sc| vec![sc])
            .map_err(|_| {
                invalid(format!("unknown scope {x:?}")).hint(
                    "one of compile, runtime, provided, peer, build, optional, import, test, dev, \
                     build-plugin, other",
                )
            }),
    }
}

/// `unresolved_version` `skipped[]` entries, one per `(repo, ref)` of the
/// unresolved rows. The hint names only reason classes the rows carry.
fn unresolved_skips(rows: &[(String, String, String)]) -> Vec<Skipped> {
    let mut by: std::collections::BTreeMap<
        (String, String),
        (u64, std::collections::BTreeSet<String>),
    > = std::collections::BTreeMap::new();
    for (repo, rf, reason) in rows {
        let e = by.entry((repo.clone(), rf.clone())).or_default();
        e.0 += 1;
        let class = reason.split_whitespace().next().unwrap_or("unknown");
        e.1.insert(class.to_string());
    }
    by.into_iter()
        .map(|((repo, rf), (count, classes))| {
            let external = classes.iter().any(|c| c.starts_with("external_"));
            let hint = format!(
                "build version not statically resolved ({}); the unresolved rows cite the line{}",
                classes.into_iter().collect::<Vec<_>>().join(", "),
                if external {
                    " that names the parent / BOM / platform: read it, or index that \
                     coordinate's release tag"
                } else {
                    ": read it with read_file"
                }
            );
            let mut sk = Skipped::new(
                "unresolved_version",
                SkipScope {
                    repo: Some(repo),
                    ref_name: Some(rf),
                },
                "read_file",
                hint,
            );
            sk.count = Some(count);
            sk
        })
        .collect()
}

/// `unresolved_version` `skipped[]` entries for modules whose facts a cap
/// cut short (one per `(repo, ref)`, `count` = modules): a fact for the
/// coordinate may be missing there, so the answer is never silently short.
fn capped_skips(rows: &[(String, String, String)]) -> Vec<Skipped> {
    let mut by: std::collections::BTreeMap<
        (String, String),
        (u64, std::collections::BTreeSet<String>),
    > = std::collections::BTreeMap::new();
    for (repo, rf, reason) in rows {
        let e = by.entry((repo.clone(), rf.clone())).or_default();
        e.0 += 1;
        e.1.insert(
            reason
                .split_whitespace()
                .next()
                .unwrap_or("cap")
                .to_string(),
        );
    }
    by.into_iter()
        .map(|((repo, rf), (count, classes))| {
            let hint = format!(
                "build facts of {count} module(s) were cut short ({}); a value for this \
                 coordinate may be missing there: read the module's build files",
                classes.into_iter().collect::<Vec<_>>().join(", ")
            );
            let mut sk = Skipped::new(
                "unresolved_version",
                SkipScope {
                    repo: Some(repo),
                    ref_name: Some(rf),
                },
                "read_file",
                hint,
            );
            sk.count = Some(count);
            sk
        })
        .collect()
}

/// The `indirect_not_read` shortfall of an answer that was asked to count
/// indirect packages: the modules it covers whose indirect packages the
/// graph does not hold in full, and the dependency files that gave no
/// module ([`indirect::unread`]). One entry however
/// many modules, so it never crowds out the others. `scope` is the
/// `(repo, ref)` of a tool that answers for one. `None` when nothing is
/// missing, and on the frozen deps arms, whose answers stay as they were.
///
/// Beside it the `build_requirements_not_read` one: the modules that lack
/// nothing but what their build requirements may pull in, which no file says.
/// Not for a question whose `scopes` leave the build out (empty: every scope).
fn indirect_skip(
    core: &Core,
    conn: &Connection,
    q: &indirect::Query<'_>,
    scopes: &[DepScope],
    vis: &Visible,
    scope: Option<(&str, &str)>,
) -> Result<Vec<Skipped>, ToolError> {
    if core.toolset().arm().is_frozen_deps() {
        return Ok(Vec::new());
    }
    let u = indirect::unread(conn, q, vis)
        .map_err(|_| crate::oplog::internal_at("deps.indirect", "deps_store"))?;
    let build = files_skip(
        "build_requirements_not_read",
        "Python project(s)",
        "have build requirements, named in brackets, that no lockfile lists. Whether these pull in \
         other packages is not in the files; one that they do pull in has no row here",
        &u.build,
        scope,
    );
    let asked = scopes.is_empty() || scopes.contains(&DepScope::Build);
    Ok(indirect_entry(&u, scope)
        .into_iter()
        .chain(build.filter(|_| asked))
        .collect())
}

/// The entry itself; `None` when nothing is missing.
fn indirect_entry(u: &indirect::Unread, scope: Option<(&str, &str)>) -> Option<Skipped> {
    if u.modules == 0 {
        return None;
    }
    let per: Vec<String> = u
        .by_ecosystem
        .iter()
        .map(|(e, n)| format!("{e} {n}"))
        .collect();
    let mut why = Vec::new();
    if u.locked > 0 {
        why.push(format!(
            "{} with a lockfile that is not read in full (search it with search_code)",
            u.locked
        ));
    }
    let none = u.modules - u.locked - u.partial - u.unclaimed;
    if none > 0 {
        why.push(format!("{none} with no lockfile that lists every package"));
    }
    if u.partial > 0 {
        why.push(format!(
            "{} with a lockfile or compiled file that may not list every package",
            u.partial
        ));
    }
    // What such a file declares is not in the graph either.
    let mut what = "module(s)";
    if u.unclaimed > 0 {
        what = "module(s) or unclaimed dependency file(s)";
        why.push(format!(
            "{} dependency file(s) that gave no module (a lockfile without its manifest, or a \
             file that could not be read; search with search_code)",
            u.unclaimed
        ));
    }
    let mut sk = Skipped::new(
        "indirect_not_read",
        SkipScope {
            repo: scope.map(|s| s.0.to_string()),
            ref_name: scope.map(|s| s.1.to_string()),
        },
        "search_code",
        format!(
            "indirect packages are missing for {} {what} in {} repo(s) ({}): {}; a package \
             with no row here may still be used there",
            u.modules,
            u.repos,
            per.join(", "),
            why.join(", ")
        ),
    );
    sk.count = Some(u.modules);
    Some(sk)
}

/// The `manifest_not_read` shortfall: the manifests `queries` cover that
/// were not read in full ([`manifests::unread`]), so a direct dependency
/// or a publication may have no row. With `indirect` the answer was asked
/// for indirect packages too, and [`indirect_skip`] already counts these
/// files; only `.gitmodules`, which it leaves out, is looked at then.
/// One entry, however many files; `None` on the frozen deps arms.
fn manifest_skip(
    core: &Core,
    conn: &Connection,
    queries: &[indirect::Query<'_>],
    vis: &Visible,
    scope: Option<(&str, &str)>,
    indirect: bool,
) -> Result<Option<Skipped>, ToolError> {
    if core.toolset().arm().is_frozen_deps() {
        return Ok(None);
    }
    let submodule = Ecosystem::GitSubmodule;
    let queries: Vec<indirect::Query<'_>> = queries
        .iter()
        .filter(|q| !indirect || q.ecosystem.is_none_or(|e| e == submodule))
        .map(|q| indirect::Query {
            ecosystem: if indirect {
                Some(submodule)
            } else {
                q.ecosystem
            },
            ..*q
        })
        .collect();
    unread_files(conn, &queries, vis, scope)
}

fn unread_files(
    conn: &Connection,
    queries: &[indirect::Query<'_>],
    vis: &Visible,
    scope: Option<(&str, &str)>,
) -> Result<Option<Skipped>, ToolError> {
    let u = manifests::unread(conn, queries, vis)
        .map_err(|_| crate::oplog::internal_at("deps.manifests", "deps_store"))?;
    Ok(files_skip(
        "manifest_not_read",
        "manifest(s)",
        "could not be read in full; what they declare may have no row here, read a link or an \
         escaped path in a clone and search the others with search_code",
        &u,
        scope,
    ))
}

/// The `computed_dependency` shortfall: the manifests `queries` cover that
/// leave a dependency for the build to name or to add, or that point to a
/// file or a member which was not read ([`manifests::computed`]).
/// `None` on the frozen deps arms, and for an answer asked for indirect
/// packages: [`indirect_skip`] counts such a file unless a lockfile lists
/// every package.
fn computed_skip(
    core: &Core,
    conn: &Connection,
    queries: &[indirect::Query<'_>],
    vis: &Visible,
    scope: Option<(&str, &str)>,
    indirect: bool,
) -> Result<Option<Skipped>, ToolError> {
    if indirect || core.toolset().arm().is_frozen_deps() {
        return Ok(None);
    }
    computed_files(conn, queries, vis, scope)
}

fn computed_files(
    conn: &Connection,
    queries: &[indirect::Query<'_>],
    vis: &Visible,
    scope: Option<(&str, &str)>,
) -> Result<Option<Skipped>, ToolError> {
    let u = manifests::computed(conn, queries, vis)
        .map_err(|_| crate::oplog::internal_at("deps.computed", "deps_store"))?;
    Ok(files_skip(
        "computed_dependency",
        "file(s)",
        "may declare dependencies that are not read here (the build names or adds them, or they \
         are in a file or a member that was not read), so these may have no row; read the files",
        &u,
        scope,
    ))
}

/// The `parent_not_read` shortfall: the POMs `queries` cover whose parent is
/// in no snapshot the caller sees ([`manifests::parents`]); and the
/// `inherited_not_listed` one: those whose parent is, and hands down
/// dependencies that have a row for the parent only. As [`computed_skip`],
/// none on the frozen deps arms and for an answer asked for indirect
/// packages, which counts every Maven module.
fn parent_skip(
    core: &Core,
    conn: &Connection,
    queries: &[indirect::Query<'_>],
    vis: &Visible,
    scope: Option<(&str, &str)>,
    indirect: bool,
) -> Result<Vec<Skipped>, ToolError> {
    if indirect || core.toolset().arm().is_frozen_deps() {
        return Ok(Vec::new());
    }
    parent_files(conn, queries, vis, scope)
}

fn parent_files(
    conn: &Connection,
    queries: &[indirect::Query<'_>],
    vis: &Visible,
    scope: Option<(&str, &str)>,
) -> Result<Vec<Skipped>, ToolError> {
    let (unseen, inherited) = manifests::parents(conn, queries, vis)
        .map_err(|_| crate::oplog::internal_at("deps.parents", "deps_store"))?;
    let unseen = files_skip(
        "parent_not_read",
        "POM(s)",
        "have a parent that no repository you can see here publishes; what they inherit from it \
         has no row. To have the parent read, add the repository that publishes the parent, named in \
         brackets as the POM writes it, to the corpus and rebuild the graph",
        &unseen,
        scope,
    );
    let inherited = files_skip(
        "inherited_not_listed",
        "POM(s)",
        "inherit dependencies from a parent in another repository, named in brackets as the POM \
         writes it; these have a row for the parent only, ask lf_deps_resolve who publishes it \
         and lf_deps_dependencies about that repository",
        &inherited,
        scope,
    );
    Ok(unseen.into_iter().chain(inherited).collect())
}

/// What the direct answers of the deps tools disclose of the files that
/// `queries` cover: not read in full, or with declarations that have no row.
/// For the tools that take repositories from the graph as their scope.
fn declared_gaps(
    conn: &Connection,
    queries: &[indirect::Query<'_>],
    vis: &Visible,
) -> Result<Vec<Skipped>, ToolError> {
    let mut out: Vec<Skipped> = Vec::new();
    out.extend(unread_files(conn, queries, vis, None)?);
    out.extend(computed_files(conn, queries, vis, None)?);
    out.extend(parent_files(conn, queries, vis, None)?);
    Ok(out)
}

/// Why the repositories that the one with `refs` depends on, by `rows`, may
/// not be all, for a tool that takes them as its scope.
pub(crate) fn dependencies_gaps(
    conn: &Connection,
    refs: &HashSet<(String, String)>,
    rows: &[query::EdgeOut],
    vis: &Visible,
) -> Result<Vec<Skipped>, ToolError> {
    let own = [indirect::Query {
        refs: Some(refs),
        include_nonprimary: true,
        ..Default::default()
    }];
    let mut out = declared_gaps(conn, &own, vis)?;
    // `rows` has the indirect packages that the graph holds. Where a lockfile
    // lists others, a repository that publishes one is not in the scope.
    let [q] = &own;
    let locks = indirect::unread_locks(conn, q, vis)
        .map_err(|_| crate::oplog::internal_at("deps.indirect", "deps_store"))?;
    out.extend(indirect_entry(&locks, None));
    out.extend(publisher_files(conn, rows, &own, vis)?);
    out.extend(older_graph(conn));
    Ok(out)
}

/// Why the repositories that depend on `repo`, with `refs`, may not be all.
pub(crate) fn dependents_gaps(
    conn: &Connection,
    repo: &str,
    refs: &HashSet<(String, String)>,
    vis: &Visible,
) -> Result<Vec<Skipped>, ToolError> {
    let repos = BTreeSet::from([repo.to_string()]);
    let mut out = dependents_files(conn, &repos, refs, true, vis)?;
    out.extend(older_graph(conn));
    Ok(out)
}

/// The files for which the repositories that depend on one of `repos`, with
/// `refs`, may not be all. With `include_nonprimary` those of tests, examples
/// and the like count too.
fn dependents_files(
    conn: &Connection,
    repos: &BTreeSet<String>,
    refs: &HashSet<(String, String)>,
    include_nonprimary: bool,
    vis: &Visible,
) -> Result<Vec<Skipped>, ToolError> {
    let own = indirect::Query {
        refs: Some(refs),
        include_nonprimary,
        ..Default::default()
    };
    let others: Vec<indirect::Query<'_>> = query::published_ecosystems(conn, repos, vis)
        .map_err(|_| crate::oplog::internal_at("deps.published", "deps_store"))?
        .into_iter()
        .map(|e| indirect::Query {
            ecosystem: Some(e),
            include_nonprimary,
            ..Default::default()
        })
        .collect();
    // Their own manifests say what they publish, those of the others who uses
    // it.
    let all: Vec<indirect::Query<'_>> = std::iter::once(own).chain(others.clone()).collect();
    let mut out: Vec<Skipped> = Vec::new();
    out.extend(unread_files(conn, &all, vis, None)?);
    out.extend(name_files(conn, &[own], None, vis)?);
    out.extend(computed_files(conn, &others, vis, None)?);
    out.extend(parent_files(conn, &others, vis, None)?);
    Ok(out)
}

/// The ecosystems that `published` is in.
fn ecosystems_of(published: &[query::PublicationOut]) -> BTreeSet<Ecosystem> {
    published
        .iter()
        .filter_map(|p| p.coordinate.split_once(':')?.0.parse().ok())
        .collect()
}

/// The `computed_name` shortfall: the projects `queries` cover whose name
/// only the build knows ([`manifests::unnamed`]), so that what they publish
/// has no row, or a wrong one; with `asked`, those that may publish one of
/// these packages. `None` on the frozen deps arms.
fn name_skip(
    core: &Core,
    conn: &Connection,
    queries: &[indirect::Query<'_>],
    asked: Option<&manifests::Names>,
    vis: &Visible,
) -> Result<Option<Skipped>, ToolError> {
    if core.toolset().arm().is_frozen_deps() {
        return Ok(None);
    }
    name_files(conn, queries, asked, vis)
}

fn name_files(
    conn: &Connection,
    queries: &[indirect::Query<'_>],
    asked: Option<&manifests::Names>,
    vis: &Visible,
) -> Result<Option<Skipped>, ToolError> {
    let u = manifests::unnamed(conn, queries, asked, vis)
        .map_err(|_| crate::oplog::internal_at("deps.unnamed", "deps_store"))?;
    Ok(files_skip(
        "computed_name",
        "file(s)",
        "have a project name that only the build knows, so the package they publish has no row \
         here or one under another name; read the files",
        &u,
        None,
    ))
}

/// The `publisher_not_read` shortfall of the edges in `rows` that read
/// `external`: a visible repository may publish the package and not be known
/// for it, because its manifest was not read or has a computed name. `own`
/// covers the files that the answer names already.
fn publisher_skip(
    core: &Core,
    conn: &Connection,
    rows: &[query::EdgeOut],
    own: &[indirect::Query<'_>],
    vis: &Visible,
) -> Result<Option<Skipped>, ToolError> {
    if core.toolset().arm().is_frozen_deps() {
        return Ok(None);
    }
    publisher_files(conn, rows, own, vis)
}

fn publisher_files(
    conn: &Connection,
    rows: &[query::EdgeOut],
    own: &[indirect::Query<'_>],
    vis: &Visible,
) -> Result<Option<Skipped>, ToolError> {
    let external: Vec<Coordinate> = rows
        .iter()
        .filter(|r| r.resolution.kind == "external")
        .filter_map(|r| {
            let (e, name) = r.coordinate.split_once(':')?;
            Some(Coordinate::new(e.parse().ok()?, name))
        })
        .filter(|c| c.ecosystem != Ecosystem::GitSubmodule)
        .collect();
    let ecosystems: BTreeSet<Ecosystem> = external.iter().map(|c| c.ecosystem).collect();
    let asked = manifests::Names::from_iter(&external);
    let queries: Vec<indirect::Query<'_>> = ecosystems
        .into_iter()
        .map(|e| indirect::Query {
            ecosystem: Some(e),
            ..Default::default()
        })
        .collect();
    let find = || -> anyhow::Result<manifests::UnreadManifests> {
        let mut u = manifests::unread(conn, &queries, vis)?;
        let named = manifests::unread(conn, own, vis)?;
        u.files.retain(|k, _| !named.files.contains_key(k));
        u.files
            .extend(manifests::unnamed(conn, &queries, Some(&asked), vis)?.files);
        Ok(u)
    };
    let u = find().map_err(|_| crate::oplog::internal_at("deps.publishers", "deps_store"))?;
    Ok(files_skip(
        "publisher_not_read",
        "manifest(s)",
        "could not be read in full or have a computed name; a package shown as external may be \
         published there, read the files",
        &u,
        None,
    ))
}

/// The `build_fact_missing` shortfall of `lf_deps_build_facts`: declarations
/// that have a row and no fact ([`manifests::without_fact`]). `None` on the
/// frozen deps arms.
fn fact_skip(
    core: &Core,
    conn: &Connection,
    at: (&str, &str),
    q: &indirect::Query<'_>,
    coordinate: Option<&lanternfish_deps::Coordinate>,
    vis: &Visible,
) -> Result<Option<Skipped>, ToolError> {
    if core.toolset().arm().is_frozen_deps() {
        return Ok(None);
    }
    let u = manifests::without_fact(conn, at, q, coordinate, vis)
        .map_err(|_| crate::oplog::internal_at("deps.without_fact", "deps_store"))?;
    Ok(files_skip(
        "build_fact_missing",
        "file(s)",
        "declare dependencies that have no build fact here (a platform, a convention plugin, a \
         block for other projects, a tool of the build); lf_deps_dependencies lists them, or read \
         the files",
        &u,
        Some(at),
    ))
}

/// The `dep_graph_outdated` shortfall: the graph was built by an older
/// version, which did not note every file it could not read. It says the
/// same to every caller. `None` on the frozen deps arms.
fn outdated_skip(core: &Core, conn: &Connection) -> Option<Skipped> {
    if core.toolset().arm().is_frozen_deps() {
        return None;
    }
    older_graph(conn)
}

fn older_graph(conn: &Connection) -> Option<Skipped> {
    let current = lanternfish_deps::facts::store::is_current(conn);
    (!current).then(dep_graph_outdated_skip)
}

/// The entry itself, for any tool that reads the graph.
pub(crate) fn dep_graph_outdated_skip() -> Skipped {
    Skipped::new(
        "dep_graph_outdated",
        SkipScope::default(),
        "search_code",
        "the dependency graph was built by an older version and may miss declarations without \
         saying so; the operator has to rebuild it with lanternfish-deps build, until then search \
         the manifests with search_code"
            .into(),
    )
}

/// Most characters of what is said of one file beside its name.
const MAX_ABOUT_CHARS: usize = 200;

/// Most bytes of file names in one entry; the first one is always named.
const MAX_NAMED_BYTES: usize = 1 << 10;

/// One `skipped[]` entry over `u.files`: how many, of which ecosystems, and
/// the first of them by repo, ref and path. With no `scope` it has the one
/// of the files, when they share it. `None` for no file.
fn files_skip(
    reason: &'static str,
    noun: &str,
    why: &str,
    u: &manifests::UnreadManifests,
    scope: Option<(&str, &str)>,
) -> Option<Skipped> {
    let ((repo, rf, _), _) = u.files.first_key_value()?;
    let one = u.files.keys().all(|(r, n, _)| (r, n) == (repo, rf));
    let scope = scope.or(one.then_some((repo.as_str(), rf.as_str())));
    let per: Vec<String> = u
        .by_ecosystem()
        .iter()
        .map(|(e, n)| format!("{e} {n}"))
        .collect();
    let mut named = String::new();
    let mut left = u.files.len();
    // A path is repository content: it stays on its line.
    let line = |s: &str| -> String {
        s.chars()
            .flat_map(|c| match c.is_control() {
                true => c.escape_default().collect::<Vec<_>>(),
                false => vec![c],
            })
            .collect()
    };
    for key in u.files.keys() {
        let (r, n, p) = key;
        let mut at = line(&query::cite(r, n, p, None));
        if let Some(about) = u.about.get(key) {
            // So is a coordinate, and nothing says how long it is.
            let short: String = about.chars().take(MAX_ABOUT_CHARS).collect();
            let more = if short.len() < about.len() { "..." } else { "" };
            at.push_str(&format!(" ({}{more})", line(&short)));
        }
        if !named.is_empty() {
            if named.len() + at.len() > MAX_NAMED_BYTES {
                break;
            }
            named.push_str(", ");
        }
        named.push_str(&at);
        left -= 1;
    }
    if left > 0 {
        named.push_str(&format!(" and {left} more"));
    }
    let mut sk = Skipped::new(
        reason,
        SkipScope {
            repo: scope.map(|s| s.0.to_string()),
            ref_name: scope.map(|s| s.1.to_string()),
        },
        "search_code",
        format!(
            "{} {noun} ({}) {why}: {named}",
            u.files.len(),
            per.join(", ")
        ),
    );
    sk.count = Some(u.files.len() as u64);
    Some(sk)
}

fn parse<T: serde::de::DeserializeOwned>(args: &Value) -> Result<T, ToolError> {
    let v = match args {
        Value::Null => json!({}),
        v => v.clone(),
    };
    serde_json::from_value(v).map_err(|e| {
        ToolError::new(ErrorCode::InvalidArgument)
            .detail(e.to_string())
            .hint("see the tool's input schema")
    })
}

fn invalid(detail: String) -> ToolError {
    ToolError::new(ErrorCode::InvalidArgument).detail(detail)
}

fn in_range(name: &str, v: Option<usize>, default: usize, max: usize) -> Result<usize, ToolError> {
    match v.unwrap_or(default) {
        n if (1..=max).contains(&n) => Ok(n),
        n => Err(invalid(format!("{name} must be 1..={max}, got {n}"))),
    }
}

fn filters(
    limit: Option<usize>,
    nonprimary: Option<bool>,
    transitive: Option<bool>,
) -> Result<Filters, ToolError> {
    Ok(Filters {
        limit: in_range("limit", limit, DEFAULT_LIMIT, MAX_LIMIT)?,
        include_nonprimary: nonprimary.unwrap_or(false),
        include_transitive: transitive.unwrap_or(false),
        include_internal: false,
        scopes: Vec::new(),
    })
}

/// The package a caller asks about. One of Bazel is refused: no parser reads
/// its files. The frozen deps arms take it, as they did.
fn coordinate(core: &Core, s: &str) -> Result<lanternfish_deps::Coordinate, ToolError> {
    if core.toolset().arm().is_frozen_deps() {
        return parse_coordinate(s).map_err(|e| {
            invalid(e.to_string()).hint(
                "ecosystem:name with ecosystem one of maven, npm, go, cargo, pypi, nuget, bazel, \
                 git-submodule",
            )
        });
    }
    parse_asked(s).map_err(|e| {
        invalid(e.to_string()).hint(
            "ecosystem:name with ecosystem one of maven, npm, go, cargo, pypi, nuget, \
             git-submodule; for Bazel, search MODULE.bazel, WORKSPACE and BUILD files with \
             search_code",
        )
    })
}

/// The principal's view as `(repo id, full ref name)` pairs (D18).
fn visible(ctx: &Ctx) -> Visible {
    let mut pairs = HashSet::new();
    for repo in ctx.visible_repos() {
        for rf in ctx.visible_refs(&repo) {
            let (r, name) = ctx.ref_name(&rf);
            pairs.insert((r.to_string(), name.to_string()));
        }
    }
    Visible::Refs(pairs)
}

/// How many of the caller's visible refs the graph does not cover (A7,
/// D104): no snapshot, or a snapshot of another commit than the one the
/// index serves (the ref changed since the build). It iterates the
/// caller's visible refs, never graph rows, so a hidden ref (with or
/// without a snapshot, stale or not) changes neither the count nor the
/// text.
pub(crate) fn refs_not_in_graph(db: &DepsDb, ctx: &Ctx) -> Result<u64, ToolError> {
    Ok(uncovered_refs(db, ctx)?.len() as u64)
}

/// The caller's visible refs the graph does not cover, as `(repo id,
/// full ref name)` ([`refs_not_in_graph`] counts them). Only visible refs
/// are looked up, so the set never holds a hidden one.
pub(crate) fn uncovered_refs(
    db: &DepsDb,
    ctx: &Ctx,
) -> Result<HashSet<(String, String)>, ToolError> {
    let built = db.with(|conn| {
        query::snapshot_refs(conn)
            .map_err(|_| crate::oplog::internal_at("deps.snapshots", "deps_store"))
    })?;
    let mut out = HashSet::new();
    for r in ctx.visible_repos() {
        for rf in ctx.visible_refs(&r) {
            let (id, name) = ctx.ref_name(&rf);
            let covered = built
                .get(&(id.to_string(), name.to_string()))
                .is_some_and(|commit| commit == ctx.indexed_commit(&rf));
            if !covered {
                out.insert((id.to_string(), name.to_string()));
            }
        }
    }
    Ok(out)
}

/// The `build_facts_not_computed` shortfall of an answer that build facts are
/// part of, on a graph without build facts of this version. It is a property
/// of the graph: every caller gets the same entry.
fn build_facts_skip(conn: &Connection) -> Option<Skipped> {
    let why = build_facts_missing(conn)?;
    Some(Skipped::new(
        "build_facts_not_computed",
        SkipScope::default(),
        "search_code",
        why.to_string(),
    ))
}

/// The aggregate `no_dep_graph` shortfall for `n` visible refs the graph
/// does not cover. It has no scope: every graph tool's answer draws on
/// the whole view (`dependent_repos`, how an edge resolved).
pub(crate) fn no_dep_graph_skip(n: u64) -> Skipped {
    let hint = if n == 1 {
        "1 visible ref is not in the dependency graph or has changed since it was built; \
         search it with search_code"
            .to_string()
    } else {
        format!(
            "{n} visible refs are not in the dependency graph or have changed since it was \
             built; search them with search_code"
        )
    };
    let mut sk = Skipped::new(
        "no_dep_graph",
        SkipScope {
            repo: None,
            ref_name: None,
        },
        "search_code",
        hint,
    );
    sk.count = Some(n);
    sk
}

/// A visible repo the graph has no record of. The repo is visible, so
/// saying so reveals nothing.
fn not_in_graph(repo: &str) -> ToolError {
    ToolError::new(ErrorCode::UnknownRepo)
        .detail(format!("no dependency graph for {repo:?}"))
        .hint("the graph covers the repos of the manifest it was built from")
}

/// Map a graph error on a visible repo: a missing repo is
/// [`not_in_graph`], anything else `internal`.
fn graph_err(repo: &str) -> impl Fn(anyhow::Error) -> ToolError + '_ {
    move |e| {
        if e.to_string().starts_with("unknown repo") {
            not_in_graph(repo)
        } else {
            crate::oplog::internal_at("deps.graph", "deps_store")
        }
    }
}

fn to_value<T: serde::Serialize>(v: &T) -> Result<Value, ToolError> {
    serde_json::to_value(v).map_err(|_| ToolError::internal())
}

fn bytes(v: &Value) -> usize {
    serde_json::to_vec(v).map_or(usize::MAX, |b| b.len())
}

/// Most bytes of the structured `results` when the text is concise: the
/// concise text (one line per row) must fit [`MAX_CONCISE_BYTES`], and the
/// structured content, which carries every field, may be larger up to
/// this bound.
pub const MAX_STRUCTURED_BYTES: usize = 96 << 10;

/// Response caps of a deps answer's `results`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Caps {
    /// Concise text body bytes.
    pub concise: usize,
    /// Structured JSON bytes when the text is concise.
    pub structured: usize,
    /// JSON bytes when the text is detailed (the text is that JSON).
    pub detailed: usize,
}

/// The caps of every arm but the union arm.
pub const CAPS: Caps = Caps {
    concise: MAX_CONCISE_BYTES,
    structured: MAX_STRUCTURED_BYTES,
    detailed: MAX_RESULT_BYTES,
};

/// Whether `v` (a tool's `results`) is over its budget: with concise
/// text (`tool` given), the concise rendering over `caps.concise` or
/// the JSON over `caps.structured`; with detailed text, the JSON over
/// `caps.detailed` (the detailed text is that JSON). With [`CAPS`]:
/// [`MAX_CONCISE_BYTES`], [`MAX_STRUCTURED_BYTES`], [`MAX_RESULT_BYTES`].
fn over(v: &Value, concise: Option<&str>, caps: Caps) -> bool {
    match concise {
        Some(tool) => {
            bytes(v) > caps.structured || crate::deps_text::concise(tool, v).len() > caps.concise
        }
        None => bytes(v) > caps.detailed,
    }
}

/// Drop trailing entries of `lists` (in that order of preference: the
/// longest list first) until `v` fits its budget ([`over`]). Returns
/// whether anything was dropped; the graph's own `truncated` is set too.
pub(crate) fn cap_results(
    v: &mut Value,
    lists: &[&str],
    concise: Option<&str>,
    caps: Caps,
) -> bool {
    let mut cut = false;
    while over(v, concise, caps) {
        if !drop_tail(v, lists) {
            break;
        }
        cut = true;
    }
    if cut && let Some(t) = v.get_mut("truncated") {
        *t = Value::Bool(true);
    }
    cut
}

/// Drop the trailing eighth (at least one entry) of the longest non-empty
/// list of `lists` in `v`; false when every one is empty.
fn drop_tail(v: &mut Value, lists: &[&str]) -> bool {
    let longest = lists
        .iter()
        .filter_map(|k| {
            v.get(*k)
                .and_then(Value::as_array)
                .filter(|a| !a.is_empty())
                .map(|a| (a.len(), *k))
        })
        .max();
    let Some((_, k)) = longest else {
        return false;
    };
    match v.get_mut(k).and_then(Value::as_array_mut) {
        Some(a) => {
            let drop = (a.len() / 8).max(1);
            a.truncate(a.len() - drop);
            true
        }
        None => false,
    }
}

/// Shrink a deps experiment arm's `results` until the tool's whole text
/// of the envelope `build` makes fits the text cap uncut
/// ([`crate::tools::text_fits`]): the graph section's `lists` first, by
/// [`cap_results`]' rule, then the rows of `results[extra]` (the arm's own
/// section). The served text is the pretty envelope or the concise text
/// plus every envelope fact, either of which can outgrow the per-section
/// byte caps, and the text cut ([`crate::tools`]) removes the end, where
/// the arm's own section is. `build(results, graph_cut, extra_cut)` makes
/// the envelope for the cuts so far. Stops when nothing is left to cut
/// (the facts alone can exceed the cap); the text cut then applies, with
/// its explicit marker. Returns the final envelope.
pub(crate) fn fit_text(
    tool: &str,
    args: &Value,
    results: &mut Value,
    lists: &[&str],
    extra: Option<&str>,
    build: &dyn Fn(&Value, bool, bool) -> Result<Value, ToolError>,
) -> Result<Value, ToolError> {
    let (mut a, mut b) = (false, false);
    loop {
        let env = build(results, a, b)?;
        if crate::tools::text_fits(tool, args, &env) {
            return Ok(env);
        }
        if drop_tail(results, lists) {
            a = true;
            if let Some(t) = results.get_mut("truncated") {
                *t = Value::Bool(true);
            }
            continue;
        }
        let rows = extra.and_then(|k| results.get_mut(k));
        if let Some(sec) = rows
            && drop_tail(sec, &["rows"])
        {
            b = true;
            if let Some(t) = sec.get_mut("truncated") {
                *t = Value::Bool(true);
            }
            continue;
        }
        return Ok(env);
    }
}

/// The graph half of one deps call: the tool's `results` before the
/// response caps, with the shortfalls the envelope reports.
pub(crate) struct GraphPart {
    /// The tool's results (the graph output), uncapped.
    pub results: Value,
    /// The graph cut its list at `limit`.
    pub truncated: bool,
    /// `lf_deps_impact` stopped at `max_depth`.
    pub depth_capped: bool,
    /// The list keys the response cap may cut, in preference order.
    pub lists: &'static [&'static str],
    /// Shortfalls other than truncation (unresolved build versions, refs
    /// with no visible default branch).
    pub skipped: Vec<Skipped>,
    /// Whether `skipped` makes the answer incomplete.
    pub incomplete: bool,
}

/// Call one deps tool for `p`. `db` is `None` only when the arm has no
/// deps tools, in which case the caller never gets here.
pub fn call(
    core: &Core,
    db: &DepsDb,
    p: &Principal,
    tool: &str,
    args: &Value,
) -> Result<Value, ToolError> {
    let (g, ctx) = graph(core, db, p, tool, args, None, false)?;
    let Some(ctx) = ctx else {
        return Err(crate::oplog::internal_at("deps.snapshot", "invariant"));
    };
    finish(&ctx, tool, args, g)
}

/// Run one deps tool's graph query. With `pinned`, it runs on that ctx
/// (and returns no ctx); otherwise on a new one from [`Core::begin`],
/// returned with the part. `unbounded` lifts `limit` and nothing else, so
/// the union arm can compare against the whole post-ACL graph answer
/// (design deps-experiment §2.1).
pub(crate) fn graph(
    core: &Core,
    db: &DepsDb,
    p: &Principal,
    tool: &str,
    args: &Value,
    pinned: Option<&Ctx>,
    unbounded: bool,
) -> Result<(GraphPart, Option<Ctx>), ToolError> {
    let begin = |snapshot: Option<&str>| -> Result<Option<Ctx>, ToolError> {
        match pinned {
            Some(_) => Ok(None),
            None => core.begin(p, snapshot).map(Some),
        }
    };
    let lift = |f: &mut Filters| {
        if unbounded {
            f.limit = usize::MAX;
        }
    };
    let mut skipped: Vec<Skipped> = Vec::new();
    let mut incomplete = false;
    // A7: the tool answers from the graph's snapshots over the whole
    // visible view (false for a tool that takes refs).
    let mut from_graph = false;
    // (results, limit truncated, depth capped, list keys the cap may cut)
    let (results, truncated, depth_capped, lists, owned): (
        Value,
        bool,
        bool,
        &'static [&'static str],
        Option<Ctx>,
    ) = match tool {
        "lf_deps_dependents" => {
            let a: DependentsArgs = parse(args)?;
            let c = coordinate(core, &a.coordinate)?;
            if let Some(r) = &a.version_range
                && parse_query_range(c.ecosystem, r).is_none()
            {
                return Err(invalid(format!(
                    "cannot parse {r:?} as a {} version range",
                    c.ecosystem.as_str()
                )));
            }
            let mut f = filters(a.limit, a.include_nonprimary, a.include_transitive)?;
            lift(&mut f);
            let owned = begin(a.snapshot.as_deref())?;
            let ctx = pinned
                .or(owned.as_ref())
                .ok_or_else(|| crate::oplog::internal_at("deps.snapshot", "invariant"))?;
            let vis = visible(ctx);
            from_graph = true;
            let (out, short) = db.with(|conn| {
                let out = query::dependents(conn, &c, a.version_range.as_deref(), &f, &vis)
                    .map_err(|_| crate::oplog::internal_at("deps.dependents", "deps_store"))?;
                let q = indirect::Query {
                    ecosystem: Some(c.ecosystem),
                    include_nonprimary: f.include_nonprimary,
                    ..Default::default()
                };
                let ask = f.include_transitive;
                let short = match ask {
                    true => indirect_skip(core, conn, &q, &f.scopes, &vis, None)?,
                    false => Vec::new(),
                };
                let files = manifest_skip(core, conn, &[q], &vis, None, ask)?;
                let computed = computed_skip(core, conn, &[q], &vis, None, ask)?;
                let parents = parent_skip(core, conn, &[q], &vis, None, ask)?;
                let all = short
                    .into_iter()
                    .chain(files)
                    .chain(computed)
                    .chain(parents);
                Ok((out, all.collect::<Vec<_>>()))
            })?;
            incomplete |= !short.is_empty();
            skipped.extend(short);
            let t = out.truncated;
            (to_value(&out)?, t, false, &["results"], owned)
        }
        "lf_deps_dependencies" => {
            let a: RepoArgs = parse(args)?;
            let mut f = filters(a.limit, a.include_nonprimary, a.include_transitive)?;
            f.include_internal = a.include_internal.unwrap_or(false);
            lift(&mut f);
            let owned = begin(a.snapshot.as_deref())?;
            let ctx = pinned
                .or(owned.as_ref())
                .ok_or_else(|| crate::oplog::internal_at("deps.snapshot", "invariant"))?;
            // Its answer spans the graph (second leak review, LOW b).
            ctx.see_whole_view();
            let repo = ctx.resolve_repo(&a.repo)?;
            let id = ctx.repo_name(&repo).to_string();
            let vis = visible(ctx);
            from_graph = true;
            let refs: HashSet<(String, String)> = ctx
                .visible_refs(&repo)
                .iter()
                .map(|rf| (id.clone(), ctx.ref_name(rf).1.to_string()))
                .collect();
            let (out, short) = db.with(|conn| {
                let out = query::dependencies(conn, &id, &f, &vis).map_err(graph_err(&id))?;
                let q = indirect::Query {
                    refs: Some(&refs),
                    include_nonprimary: f.include_nonprimary,
                    ..Default::default()
                };
                let ask = f.include_transitive;
                let short = match ask {
                    true => indirect_skip(core, conn, &q, &f.scopes, &vis, None)?,
                    false => Vec::new(),
                };
                let files = manifest_skip(core, conn, &[q], &vis, None, ask)?;
                let computed = computed_skip(core, conn, &[q], &vis, None, ask)?;
                let parents = parent_skip(core, conn, &[q], &vis, None, ask)?;
                let all = short
                    .into_iter()
                    .chain(files)
                    .chain(computed)
                    .chain(parents)
                    .chain(publisher_skip(core, conn, &out.results, &[q], &vis)?);
                Ok((out, all.collect::<Vec<_>>()))
            })?;
            incomplete |= !short.is_empty();
            skipped.extend(short);
            let t = out.truncated;
            (to_value(&out)?, t, false, &["results"], owned)
        }
        "lf_deps_publishes" => {
            let a: PublishesArgs = parse(args)?;
            let mut f = filters(a.limit, a.include_nonprimary, a.include_transitive)?;
            lift(&mut f);
            let owned = begin(a.snapshot.as_deref())?;
            let ctx = pinned
                .or(owned.as_ref())
                .ok_or_else(|| crate::oplog::internal_at("deps.snapshot", "invariant"))?;
            // Its answer spans the graph (second leak review, LOW b).
            ctx.see_whole_view();
            let repo = ctx.resolve_repo(&a.repo)?;
            let id = ctx.repo_name(&repo).to_string();
            let vis = visible(ctx);
            from_graph = true;
            let refs: HashSet<(String, String)> = ctx
                .visible_refs(&repo)
                .iter()
                .map(|rf| (id.clone(), ctx.ref_name(rf).1.to_string()))
                .collect();
            let (out, files) =
                db.with(|conn| {
                    let out = query::publishes(conn, &id, &f, &vis).map_err(graph_err(&id))?;
                    // Its own manifests say what it publishes; those of every
                    // repo in the same ecosystems, who depends on it.
                    let mut queries = vec![indirect::Query {
                        refs: Some(&refs),
                        include_nonprimary: f.include_nonprimary,
                        ..Default::default()
                    }];
                    queries.extend(ecosystems_of(&out.results).into_iter().map(|e| {
                        indirect::Query {
                            ecosystem: Some(e),
                            include_nonprimary: f.include_nonprimary,
                            ..Default::default()
                        }
                    }));
                    let files = manifest_skip(core, conn, &queries, &vis, None, false)?;
                    // What it publishes does not rest on what it depends on.
                    let others = queries.get(1..).unwrap_or_default();
                    let computed = computed_skip(core, conn, others, &vis, None, false)?;
                    let parents = parent_skip(core, conn, others, &vis, None, false)?;
                    let own = queries.get(..1).unwrap_or_default();
                    let names = name_skip(core, conn, own, None, &vis)?;
                    let all = files.into_iter().chain(names).chain(computed);
                    Ok((out, all.chain(parents).collect::<Vec<_>>()))
                })?;
            incomplete |= !files.is_empty();
            skipped.extend(files);
            // The counts leave out every indirect row, whatever the graph
            // holds, so a call that asks for them is always told.
            if f.include_transitive && !core.toolset().arm().is_frozen_deps() {
                incomplete = true;
                skipped.push(Skipped::new(
                    "indirect_not_counted",
                    SkipScope::default(),
                    "include_transitive",
                    "the counts are of repos that declare the coordinate: a repo that uses it only \
                     through another package's lockfile entry is not counted; ask \
                     lf_deps_dependents with include_transitive for the coordinate"
                        .into(),
                ));
            }
            let t = out.truncated || out.non_publishing.len() < out.non_publishing_total;
            (
                to_value(&out)?,
                t,
                false,
                &["results", "non_publishing"],
                owned,
            )
        }
        "lf_deps_resolve" => {
            let a: ResolveArgs = parse(args)?;
            let c = coordinate(core, &a.coordinate)?;
            let owned = begin(a.snapshot.as_deref())?;
            let ctx = pinned
                .or(owned.as_ref())
                .ok_or_else(|| crate::oplog::internal_at("deps.snapshot", "invariant"))?;
            let vis = visible(ctx);
            from_graph = true;
            let (out, files) = db.with(|conn| {
                let out = query::resolve(conn, &c, &vis)
                    .map_err(|_| crate::oplog::internal_at("deps.resolve", "deps_store"))?;
                // A publisher whose manifest was not read is not found.
                let q = indirect::Query {
                    ecosystem: Some(c.ecosystem),
                    ..Default::default()
                };
                let files = manifest_skip(core, conn, &[q], &vis, None, false)?;
                // How many repositories depend on it rests on these.
                let computed = computed_skip(core, conn, &[q], &vis, None, false)?;
                let parents = parent_skip(core, conn, &[q], &vis, None, false)?;
                let asked = manifests::Names::from_iter([&c]);
                let names = name_skip(core, conn, &[q], Some(&asked), &vis)?;
                let all = files.into_iter().chain(names).chain(computed);
                Ok((out, all.chain(parents).collect::<Vec<_>>()))
            })?;
            incomplete |= !files.is_empty();
            skipped.extend(files);
            (
                to_value(&out)?,
                false,
                false,
                &["candidates", "non_source_copies"],
                owned,
            )
        }
        "lf_deps_impact" => {
            let a: ImpactArgs = parse(args)?;
            let mut f = filters(a.limit, a.include_nonprimary, a.include_transitive)?;
            let depth = in_range("max_depth", a.max_depth, DEFAULT_DEPTH, MAX_DEPTH)?;
            lift(&mut f);
            let mut follow = IMPACT_DEFAULT_SCOPES.to_vec();
            if a.include_test.unwrap_or(false) {
                follow.extend([DepScope::Test, DepScope::Dev, DepScope::Import]);
            }
            if a.include_build_plugin.unwrap_or(false) {
                follow.push(DepScope::BuildPlugin);
            }
            if a.include_other.unwrap_or(false) {
                follow.push(DepScope::Other);
            }
            follow.sort();
            follow.dedup();
            let owned = begin(a.snapshot.as_deref())?;
            let ctx = pinned
                .or(owned.as_ref())
                .ok_or_else(|| crate::oplog::internal_at("deps.snapshot", "invariant"))?;
            // Its answer spans the graph (second leak review, LOW b).
            ctx.see_whole_view();
            let repo = ctx.resolve_repo(&a.repo)?;
            let id = ctx.repo_name(&repo).to_string();
            let vis = visible(ctx);
            from_graph = true;
            let (out, files) = db.with(|conn| {
                let out =
                    query::impact(conn, &id, &follow, depth, &f, &vis).map_err(graph_err(&id))?;
                if core.toolset().arm().is_frozen_deps() {
                    return Ok((out, Vec::new()));
                }
                // Whose dependents were looked for: a file that hides one of
                // these hides those behind it too.
                let refs: HashSet<(String, String)> = match &vis {
                    Visible::Refs(all) => all
                        .iter()
                        .filter(|(r, _)| out.followed.contains(r))
                        .cloned()
                        .collect(),
                    _ => return Err(crate::oplog::internal_at("deps.visible", "invariant")),
                };
                let files =
                    dependents_files(conn, &out.followed, &refs, f.include_nonprimary, &vis)?;
                Ok((out, files))
            })?;
            incomplete |= !files.is_empty();
            skipped.extend(files);
            // The walk never follows an indirect row, whatever the graph
            // holds, so a call that asks for them is always told.
            if f.include_transitive && !core.toolset().arm().is_frozen_deps() {
                incomplete = true;
                skipped.push(Skipped::new(
                    "indirect_not_counted",
                    SkipScope::default(),
                    "include_transitive",
                    "impact follows declared edges only: a repo that uses a package only through \
                     another package's lockfile entry is not counted; ask lf_deps_dependents with \
                     include_transitive for each coordinate the repo publishes"
                        .into(),
                ));
            }
            let t = out.truncated || out.excluded_by_scope.len() < out.excluded_total;
            let d = out.depth_capped;
            (
                to_value(&out)?,
                t,
                d,
                &["results", "excluded_by_scope"],
                owned,
            )
        }
        "lf_deps_build_facts" => {
            let a: BuildFactsArgs = parse(args)?;
            let limit = in_range("limit", a.limit, DEFAULT_LIMIT, MAX_LIMIT)?;
            let coordinate = a
                .coordinate
                .as_deref()
                .map(|s| coordinate(core, s))
                .transpose()?;
            let scopes = scope_arg(a.scope.as_deref())?;
            let owned = begin(a.snapshot.as_deref())?;
            let ctx = pinned
                .or(owned.as_ref())
                .ok_or_else(|| crate::oplog::internal_at("deps.snapshot", "invariant"))?;
            let repo = ctx.resolve_repo(&a.repo)?;
            let rf = ctx.resolve_ref(&repo, a.ref_name.as_deref().unwrap_or("HEAD"))?;
            let (id, ref_name) = {
                let (r, n) = ctx.ref_name(&rf);
                (r.to_string(), n.to_string())
            };
            let vis = visible(ctx);
            let ff = facts::FactFilters {
                module: a.module,
                coordinate,
                scopes,
                include_lock_only: a.include_lock_only.unwrap_or(false),
                include_nonprimary: a.include_nonprimary.unwrap_or(false),
                limit,
            };
            let (out, short) = db.with(|conn| {
                let out = facts::build_facts(conn, &id, &ref_name, &ff, &vis).map_err(|e| {
                    if e.to_string().starts_with("no snapshot") {
                        ToolError::new(ErrorCode::UnknownRef)
                            .detail(format!("no dependency graph for {id}@{ref_name}"))
                            .hint("the graph covers the refs of the manifest it was built from")
                    } else {
                        graph_err(&id)(e)
                    }
                })?;
                let refs = HashSet::from([(id.clone(), ref_name.clone())]);
                let q = indirect::Query {
                    ecosystem: ff.coordinate.as_ref().map(|c| c.ecosystem),
                    refs: Some(&refs),
                    module: ff.module.as_deref(),
                    include_nonprimary: ff.include_nonprimary,
                };
                let ask = ff.include_lock_only;
                let at = Some((id.as_str(), ref_name.as_str()));
                let short = match ask {
                    true => indirect_skip(core, conn, &q, &ff.scopes, &vis, at)?,
                    false => Vec::new(),
                };
                let files = manifest_skip(core, conn, &[q], &vis, at, ask)?;
                let computed = computed_skip(core, conn, &[q], &vis, at, ask)?;
                let parents = parent_skip(core, conn, &[q], &vis, at, ask)?;
                let here = (id.as_str(), ref_name.as_str());
                let facts = fact_skip(core, conn, here, &q, ff.coordinate.as_ref(), &vis)?;
                let all = short
                    .into_iter()
                    .chain(files)
                    .chain(computed)
                    .chain(parents)
                    .chain(facts);
                Ok((out, all.collect::<Vec<_>>()))
            })?;
            incomplete |= !short.is_empty();
            skipped.extend(short);
            if !out.capped_at.is_empty() {
                incomplete = true;
                skipped.extend(capped_skips(&out.capped_at));
            }
            let t = out.truncated;
            (to_value(&out)?, t, false, &["results", "pins"], owned)
        }
        "lf_deps_resolved_versions" => {
            let a: ResolvedVersionsArgs = parse(args)?;
            let c = coordinate(core, &a.coordinate)?;
            if let Some(r) = &a.range
                && parse_query_range(c.ecosystem, r).is_none()
            {
                return Err(invalid(format!(
                    "cannot parse {r:?} as a {} version range",
                    c.ecosystem.as_str()
                )));
            }
            let mut limit = in_range("limit", a.limit, DEFAULT_LIMIT, MAX_LIMIT)?;
            if unbounded {
                limit = usize::MAX;
            }
            let scopes = scope_arg(a.scope.as_deref())?;
            let by_repo = match a.group_by.as_deref() {
                None | Some("version") => false,
                Some("repo") => true,
                Some(o) => {
                    return Err(invalid(format!(
                        "group_by must be version or repo, got {o:?}"
                    )));
                }
            };
            let owned = begin(a.snapshot.as_deref())?;
            let ctx = pinned
                .or(owned.as_ref())
                .ok_or_else(|| crate::oplog::internal_at("deps.snapshot", "invariant"))?;
            let scope = ctx.scope_where(None, a.refs.as_deref(), &|_| true)?;
            let pairs: HashSet<(String, String)> = scope
                .refs()
                .iter()
                .map(|h| {
                    let (r, n) = ctx.ref_name(h);
                    (r.to_string(), n.to_string())
                })
                .collect();
            if !scope.skipped.is_empty() {
                incomplete = true;
                skipped.extend(scope.skipped.iter().cloned());
            }
            let vis = visible(ctx);
            let rf = facts::RvFilters {
                range: a.range,
                outside: a.outside.unwrap_or(true),
                refs: Some(pairs),
                scopes,
                include_lock_only: a.include_lock_only.unwrap_or(true),
                include_nonprimary: a.include_nonprimary.unwrap_or(false),
                by_repo,
                limit,
            };
            let (out, short) = db.with(|conn| {
                let out = facts::resolved_versions(conn, &c, &rf, &vis).map_err(|_| {
                    crate::oplog::internal_at("deps.resolved_versions", "deps_store")
                })?;
                let q = indirect::Query {
                    ecosystem: Some(c.ecosystem),
                    refs: rf.refs.as_ref(),
                    module: None,
                    include_nonprimary: rf.include_nonprimary,
                };
                let ask = rf.include_lock_only;
                let short = match ask {
                    true => indirect_skip(core, conn, &q, &rf.scopes, &vis, None)?,
                    false => Vec::new(),
                };
                let files = manifest_skip(core, conn, &[q], &vis, None, ask)?;
                let computed = computed_skip(core, conn, &[q], &vis, None, ask)?;
                let parents = parent_skip(core, conn, &[q], &vis, None, ask)?;
                let all = short
                    .into_iter()
                    .chain(files)
                    .chain(computed)
                    .chain(parents);
                Ok((out, all.collect::<Vec<_>>()))
            })?;
            incomplete |= !short.is_empty();
            skipped.extend(short);
            if !out.unresolved_at.is_empty() {
                incomplete = true;
                skipped.extend(unresolved_skips(&out.unresolved_at));
            }
            if !out.capped_at.is_empty() {
                incomplete = true;
                skipped.extend(capped_skips(&out.capped_at));
            }
            let t = out.truncated;
            (to_value(&out)?, t, false, &["results", "unresolved"], owned)
        }
        _ => return Err(crate::oplog::internal_at("deps.tool", "invariant")),
    };
    // A7 (R123, D104): a visible ref with no graph snapshot, or one that
    // changed since the build, was never looked at as served, so the
    // answer may be short. Counted over the caller's visible refs only (a
    // hidden ref never enters the count); not on the frozen deps arms
    // (D44). Once per call: `deps_union` and `deps_followup` call `graph`
    // twice and would sum two entries, which is safe only because their
    // arms (`is_union`, `is_followup`) are frozen deps arms. A live union
    // arm must count once per answer instead.
    debug_assert!(
        !(core.toolset().arm().is_union() || core.toolset().arm().is_followup())
            || core.toolset().arm().is_frozen_deps(),
        "A7: a live union/followup arm would count no_dep_graph twice"
    );
    if let Some(old) = db.with(|conn| Ok(outdated_skip(core, conn)))? {
        incomplete = true;
        skipped.push(old);
    }
    let with_facts = matches!(
        tool,
        "lf_deps_dependents"
            | "lf_deps_dependencies"
            | "lf_deps_impact"
            | "lf_deps_build_facts"
            | "lf_deps_resolved_versions"
    );
    if with_facts && !core.toolset().arm().is_frozen_deps() {
        let missing = db.with(|conn| Ok(build_facts_skip(conn)))?;
        incomplete |= missing.is_some();
        skipped.extend(missing);
    }
    if from_graph && !core.toolset().arm().is_frozen_deps() {
        let ctx = pinned
            .or(owned.as_ref())
            .ok_or_else(|| crate::oplog::internal_at("deps.snapshot", "invariant"))?;
        let n = refs_not_in_graph(db, ctx)?;
        if n > 0 {
            incomplete = true;
            skipped.push(no_dep_graph_skip(n));
        }
    }
    Ok((
        GraphPart {
            results,
            truncated,
            depth_capped,
            lists,
            skipped,
            incomplete,
        },
        owned,
    ))
}

/// Cap a graph part to the response budgets and wrap it in the envelope.
fn finish(ctx: &Ctx, tool: &str, args: &Value, mut g: GraphPart) -> Result<Value, ToolError> {
    let (reason, _) = reason(&mut g, tool, args, CAPS, ctx.names_every_cut());
    to_value(&Envelope::of(
        ctx,
        reason.is_none() && !g.incomplete,
        reason,
        g.skipped,
        g.results,
    ))
}

/// Cap `g.results` to `caps` and say why the answer is short, if it is;
/// the flag says whether the cap cut anything. `every_cut`: the arm names
/// every cut ([`Ctx::names_every_cut`]).
pub(crate) fn reason(
    g: &mut GraphPart,
    tool: &str,
    args: &Value,
    caps: Caps,
    every_cut: bool,
) -> (Option<TruncationReason>, bool) {
    let (truncated, depth_capped) = (g.truncated, g.depth_capped);
    let concise =
        (args.get("response_format").and_then(Value::as_str) != Some("detailed")).then_some(tool);
    let capped = cap_results(&mut g.results, g.lists, concise, caps);
    let first = if capped {
        let mut hint = "response size cap: lower limit, narrow with version_range, or drop include_transitive / include_nonprimary".to_owned();
        // `max_depth` is a `cap` too, so `also` cannot name it here.
        if depth_capped && every_cut {
            hint.push_str(&format!(
                "; dependents exist beyond max_depth too (at most {MAX_DEPTH})"
            ));
        }
        Some((Truncation::Cap, hint))
    } else if truncated {
        Some((
            Truncation::KLimit,
            format!("raise limit (at most {MAX_LIMIT})"),
        ))
    } else if depth_capped {
        Some((
            Truncation::Cap,
            format!("dependents exist beyond max_depth; raise it (at most {MAX_DEPTH})"),
        ))
    } else {
        None
    };
    let reason = first.map(|(kind, hint)| {
        TruncationReason::new(kind, hint)
            .and(Truncation::KLimit, truncated)
            .and(Truncation::Cap, depth_capped)
    });
    (reason, capped)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The concise cap holds for the text as shown, where a control
    /// character takes six bytes.
    #[test]
    fn cap_measures_the_text_as_shown() {
        let tool = "lf_deps_dependencies";
        let row = json!({"coordinate": format!("npm:{}", "\u{7f}".repeat(60)), "scopes": [],
                         "role": "primary", "resolution": {"kind": "external"},
                         "declared": [{"cite": "h/a@main:p#L1", "value": "1"}]});
        let mut v = json!({"repo": "h/a", "truncated": false, "results": vec![row; 200]});
        let shown = crate::deps_text::concise(tool, &v);
        assert!(shown.len() > MAX_CONCISE_BYTES);
        assert!(shown.replace("U+007F", "x").len() < MAX_CONCISE_BYTES);
        assert!(cap_results(&mut v, &["results"], Some(tool), CAPS));
        assert!(crate::deps_text::concise(tool, &v).len() <= MAX_CONCISE_BYTES);
        assert_eq!(v["truncated"], json!(true));
        assert!(!v["results"].as_array().unwrap().is_empty());
    }

    /// So does the fit of the whole text: rows go until it is served uncut,
    /// also where the names alone, as they are, would have fitted.
    #[test]
    fn a_text_is_fitted_as_it_is_shown() {
        let tool = "lf_deps_impact";
        let args = json!({});
        let row = |i: usize| json!({"repo": format!("h/{i}{}", "\u{7f}".repeat(60)), "depth": 1});
        let mut results = json!({"repo": "h/a", "truncated": false,
                                 "results": (0..200).map(row).collect::<Vec<_>>()});
        let build = |r: &Value, _: bool, _: bool| {
            Ok(json!({"complete": true, "results": r, "skipped": [], "snapshot": "lfs1.t"}))
        };
        let whole = build(&results, false, false).unwrap();
        let shown = crate::deps_text::concise(tool, &results);
        assert!(!crate::tools::text_fits(tool, &args, &whole));
        assert!(shown.replace("U+007F", "x").len() < MAX_CONCISE_BYTES);
        let env = fit_text(tool, &args, &mut results, &["results"], None, &build).unwrap();
        assert!(crate::tools::text_fits(tool, &args, &env));
        assert_eq!(env["results"]["truncated"], json!(true));
        let left = env["results"]["results"].as_array().unwrap().len();
        assert!(left > 0 && left < 200, "{left}");
    }

    #[test]
    fn cap_cuts_the_longest_list_and_flags_it() {
        let big: Vec<Value> = (0..5000)
            .map(|i| json!({"cite": "x".repeat(80), "i": i}))
            .collect();
        let mut v = json!({"truncated": false, "results": big, "other": [1, 2]});
        assert!(cap_results(&mut v, &["results", "other"], None, CAPS));
        assert!(bytes(&v) <= MAX_RESULT_BYTES);
        assert_eq!(v["truncated"], json!(true));
        assert_eq!(v["other"], json!([1, 2]));
        let mut small = json!({"truncated": false, "results": [1]});
        assert!(!cap_results(&mut small, &["results"], None, CAPS));
        assert_eq!(small["truncated"], json!(false));
    }

    /// `limit`, `max_depth` and the response cap can each cut one answer:
    /// all are named (`max_depth` is a `cap`).
    #[test]
    fn every_cut_of_a_graph_answer_is_named() {
        use Truncation::{Cap, KLimit};
        let small = || json!({"truncated": false, "results": [1]});
        let big = || {
            let rows = vec!["x".repeat(80); 5000];
            json!({"truncated": false, "results": rows})
        };
        let told = |results, truncated, depth_capped, every_cut| {
            let mut g = GraphPart {
                results,
                truncated,
                depth_capped,
                lists: &["results"],
                skipped: Vec::new(),
                incomplete: false,
            };
            let args = json!({"response_format": "detailed"});
            let (t, _) = reason(&mut g, "lf_deps_impact", &args, CAPS, every_cut);
            t.map(|t| (t.kind, t.also, t.hint.unwrap()))
        };
        let why = |results, truncated, depth_capped| {
            told(results, truncated, depth_capped, true).map(|(kind, also, _)| (kind, also))
        };
        assert_eq!(why(small(), false, false), None);
        assert_eq!(why(small(), true, false), Some((KLimit, vec![])));
        assert_eq!(why(small(), false, true), Some((Cap, vec![])));
        assert_eq!(why(small(), true, true), Some((KLimit, vec![Cap])));
        assert_eq!(why(big(), false, false), Some((Cap, vec![])));
        assert_eq!(why(big(), false, true), Some((Cap, vec![])));
        assert_eq!(why(big(), true, false), Some((Cap, vec![KLimit])));
        // The size and `max_depth` have one name, so the hint tells them
        // apart; a frozen arm keeps the hint it had.
        let deeper = |depth_capped, every_cut| {
            let (_, _, hint) = told(big(), false, depth_capped, every_cut).unwrap();
            assert!(hint.starts_with("response size cap: "), "{hint}");
            hint.contains("max_depth")
        };
        assert!(deeper(true, true));
        assert!(!deeper(false, true));
        assert!(!deeper(true, false));
    }

    #[test]
    fn concise_text_is_capped_on_its_own_lines() {
        // Rows whose JSON is far larger than their concise line.
        let row = json!({"repo": "r", "module": "m", "role": "primary", "kind": "package",
            "coordinate": "npm:x", "scopes": ["compile"], "transitive": false,
            "declared": [{"value": "^1", "source": "declared", "scope": "compile",
                          "cite": "r@main:package.json#L3", "parsed": true}],
            "resolution": {"kind": "external"}, "compat": "unknown",
            "exposure": "not_published", "pad": "p".repeat(300)});
        let big = || {
            json!({"coordinate": "npm:x", "publisher": {"status": "external", "candidates": []},
                   "total": 120, "total_repos": 1, "truncated": false, "hidden": {},
                   "results": vec![row.clone(); 120]})
        };
        let mut c = big();
        assert!(!cap_results(
            &mut c,
            &["results"],
            Some("lf_deps_dependents"),
            CAPS
        ));
        assert_eq!(c["results"].as_array().unwrap().len(), 120);
        let mut d = big();
        assert!(cap_results(&mut d, &["results"], None, CAPS));
        assert!(d["results"].as_array().unwrap().len() < 120);
        assert_eq!(d["truncated"], json!(true));
    }

    #[test]
    fn definitions_follow_the_freeze_rules() {
        let d = definitions();
        assert_eq!(d.len(), DEPS_TOOL_NAMES.len());
        for (def, name) in d.iter().zip(DEPS_TOOL_NAMES) {
            assert_eq!(def["name"], json!(name));
            assert_eq!(def["inputSchema"]["additionalProperties"], json!(false));
        }
    }
}
