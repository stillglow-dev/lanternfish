//! The `union` output variant of `lf_deps_dependents`,
//! `lf_deps_resolved_versions` and `lf_deps_impact` (design
//! `docs/design/deps-experiment.md` §2), served only by `--arm
//! deps1_union`.
//!
//! The graph answer (section A) is the `deps1` output, each row marked
//! `provenance: "graph"`. Section B, `results.text_candidates`, is an
//! exhaustive text sweep for fixed per-ecosystem aliases of the caller's
//! coordinate: the `(repo, ref, path)` files that matched and that no row
//! of the **whole** post-ACL graph answer (before `limit`) cites, each with
//! its first matching line.
//!
//! **Patterns.** Every alias pattern is a `search_code` query string
//! (`syntax: "zoekt"`), echoed in `swept.patterns` and compiled by
//! [`crate::search_code::compile`] from exactly that string, so the echo
//! is what ran. "Exhaustive" holds over those patterns only; the alias
//! rules ([`patterns`]) are generic per-ecosystem constants ([`RULES`]),
//! never derived from a task. Rules C (the coordinate) and V (version
//! carriers, `lf_deps_resolved_versions` only) are built; rule P (names
//! visible publishers define) and the catalog hop are not, and `swept`
//! says so (`publisher_rule: false`, `catalog_hop: false`).
//!
//! **One run per pattern.** `file:` must be a top-level AND in the D8
//! subset, so patterns with different file classes cannot share one
//! [`Program`]; each runs alone, exhaustively (batch class), and all share
//! one verification budget per call (the batch cap, as `search_sets`).
//! Once spent, every later pattern is unrun on every ref of the scope.
//!
//! **Never silently short.** A ref with unverified candidates (budget,
//! deadline), a pattern left unrun, and a file in a swept class that is
//! path-only in a way that could hide text (too large, LFS, unclassified,
//! a non-UTF-8 path) each give a `skipped[]` entry and `complete: false`.
//! Section B rows cut by the response cap leave `total_files`,
//! `total_repos` and `new_repos` exact, set `truncated`, and make the
//! answer `complete: false` (`cap`).
//!
//! **Leaks.** Every value comes from the caller's arguments, the constant
//! rule table, [`Ctx::run`] / [`Ctx::tree`] on the call's ctx, and the
//! post-ACL graph answer of the same ctx (for impact, the post-ACL
//! `lf_deps_publishes` of the target), so a hidden repo, ref, file or
//! publisher changes nothing.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use lanternfish_deps::query::cite;
use lanternfish_deps::{Coordinate, Ecosystem};
use serde::Serialize;
use serde_json::{Value, json};

use crate::admission::{CancelToken, Class};
use crate::core::{Core, Ctx, RunOpts, Scope, Shown};
use crate::deps::{self, Caps, DepsDb};
use crate::error::{ErrorCode, ToolError};
use crate::meta::{Envelope, SkipScope, Skipped, Suggested, Truncation, TruncationReason};
use crate::principal::Principal;
use crate::program::Program;
use crate::search_code::{Mode, SearchCodeArgs, Syntax, compile, cut_cite};
use crate::trees::{ItemKind, TreeListing};
use crate::visibility::RefHandle;

/// The tools the union arm extends.
pub const UNION_TOOLS: [&str; 3] = [
    "lf_deps_dependents",
    "lf_deps_resolved_versions",
    "lf_deps_impact",
];
/// Most published coordinates `lf_deps_impact` sweeps [T].
pub const MAX_IMPACT_COORDINATES: usize = 8;
/// Section A's caps in the union arm (§2.5) [T]: concise text, structured
/// JSON with concise text, and JSON with detailed text.
pub const SECTION_A_CAPS: Caps = Caps {
    concise: 24 << 10,
    structured: 64 << 10,
    detailed: 32 << 10,
};
/// Section B's caps (§2.5) [T], in the same order.
pub const SECTION_B_CAPS: Caps = Caps {
    concise: 10 << 10,
    structured: 28 << 10,
    detailed: 10 << 10,
};
/// Most bytes of a row's `line` (cut on a UTF-8 boundary).
pub const MAX_LINE_BYTES: usize = 200;
/// Generic names swept only with qualifying context [T] (§2.3).
pub const STOPLIST: [&str; 11] = [
    "core", "common", "api", "util", "utils", "client", "server", "lib", "test", "parent", "bom",
];
/// Path-only reasons that may hide text: `verify_claims`'s own list.
const BLOCKING: [&str; 5] = crate::claims::BLOCKING_PATH_ONLY;

// ---------------------------------------------------------------------------
// The rule table (§2.3)
// ---------------------------------------------------------------------------

/// A file class: a name and a path regex (`file:` syntax, unanchored).
pub type FileClass = (&'static str, &'static str);

pub(crate) const MAVEN: &[FileClass] = &[
    ("maven_pom", r"(^|/)pom\.xml$"),
    ("gradle", r"\.gradle(\.kts)?$"),
    ("gradle_catalog", r"\.versions\.toml$"),
    ("properties", r"\.properties$"),
    ("bom", r"\.bom$"),
    ("lockfile", r"\.lockfile$"),
];
pub(crate) const BAZEL: &[FileClass] = &[
    ("bazel_build", r"(^|/)BUILD(\.bazel)?$"),
    ("bazel_workspace", r"(^|/)(WORKSPACE[^/]*|MODULE\.bazel)$"),
    ("bazel_bzl", r"\.bzl$"),
    ("maven_install", r"(^|/)maven_install\.json$"),
];
const MAVEN_AND_BAZEL: &[FileClass] = &[
    MAVEN[0], MAVEN[1], MAVEN[2], MAVEN[3], MAVEN[4], MAVEN[5], BAZEL[0], BAZEL[1], BAZEL[2],
    BAZEL[3],
];
pub(crate) const VERSION_CARRIERS: &[FileClass] = &[
    ("maven_pom", r"(^|/)pom\.xml$"),
    ("properties", r"\.properties$"),
    ("gradle_catalog", r"\.versions\.toml$"),
    ("build_src", r"(^|/)buildSrc/"),
    ("gradle", r"\.gradle(\.kts)?$"),
];
pub(crate) const CATALOG: &[FileClass] = &[("gradle_catalog", r"\.versions\.toml$")];
pub(crate) const NPM_MANIFEST: &[FileClass] = &[(
    "npm_manifest",
    r"(^|/)(package\.json|package-lock\.json|npm-shrinkwrap\.json)$",
)];
pub(crate) const NPM_LOCK: &[FileClass] =
    &[("npm_lockfile", r"(^|/)(yarn\.lock|pnpm-lock\.yaml)$")];
pub(crate) const JS_SOURCE: &[FileClass] = &[("js_source", r"\.(js|mjs|cjs|ts|tsx)$")];
pub(crate) const GO_MOD: &[FileClass] = &[
    ("go_mod", r"(^|/)(go\.mod|go\.sum|go\.work)$"),
    ("go_vendor", r"(^|/)vendor/modules\.txt$"),
];
pub(crate) const GO_SOURCE: &[FileClass] = &[("go_source", r"\.go$")];
pub(crate) const PYPI_REQ: &[FileClass] = &[(
    "pip_requirements",
    r"(^|/)(requirements|constraints)[^/]*\.txt$",
)];
pub(crate) const PYPI_OTHER: &[FileClass] = &[
    (
        "pypi_manifest",
        r"(^|/)(pyproject\.toml|setup\.py|setup\.cfg|Pipfile)$",
    ),
    (
        "pypi_lockfile",
        r"(^|/)(Pipfile\.lock|poetry\.lock|uv\.lock|pdm\.lock)$",
    ),
];
pub(crate) const CARGO: &[FileClass] = &[
    ("cargo_manifest", r"(^|/)Cargo\.toml$"),
    ("cargo_lockfile", r"(^|/)Cargo\.lock$"),
];
pub(crate) const NUGET: &[FileClass] = &[
    (
        "msbuild_project",
        r"\.(csproj|fsproj|vbproj|props|targets)$",
    ),
    (
        "nuget_packages",
        r"(^|/)(packages\.config|packages\.lock\.json)$",
    ),
    ("nuspec", r"\.nuspec$"),
];
pub(crate) const GITMODULES: &[FileClass] = &[("gitmodules", r"(^|/)\.gitmodules$")];

/// Characters that continue a Maven / package name.
const NAME_CHARS: &str = "A-Za-z0-9_.-";
/// Characters that continue a Gradle / Java identifier (a `.` starts the
/// next segment: `ext.widgetVersion`, `rootProject.ext.widgetVersion`).
const IDENT_CHARS: &str = "A-Za-z0-9_-";

/// The constant tables, as hashed by [`rules_digest`].
pub const RULES: &[(&str, &[FileClass])] = &[
    ("maven", MAVEN),
    ("bazel", BAZEL),
    ("version_carriers", VERSION_CARRIERS),
    ("catalog", CATALOG),
    ("npm_manifest", NPM_MANIFEST),
    ("npm_lock", NPM_LOCK),
    ("js_source", JS_SOURCE),
    ("go_mod", GO_MOD),
    ("go_source", GO_SOURCE),
    ("pypi_req", PYPI_REQ),
    ("pypi_other", PYPI_OTHER),
    ("cargo", CARGO),
    ("nuget", NUGET),
    ("gitmodules", GITMODULES),
];

/// One alias pattern: a per-file AND of content regexes over a set of
/// file classes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Pattern {
    /// The coordinate it derives from (`ecosystem:name`).
    pub coordinate: String,
    /// The alias, as echoed.
    pub alias: String,
    /// `coordinate` (rule C) or `version_carrier` (rule V).
    pub from: &'static str,
    /// What form of the alias it is.
    pub kind: &'static str,
    /// The file classes it runs over.
    pub classes: &'static [FileClass],
    /// Content regexes; a file matches when each matches some line.
    pub atoms: Vec<String>,
    /// Case-sensitive content and path matching (`case:yes`), else
    /// ASCII-insensitive (`case:no`).
    pub case_sensitive: bool,
}

impl Pattern {
    /// The `file:` regex: the classes' alternation.
    pub fn path_regex(&self) -> String {
        let alts: Vec<String> = self
            .classes
            .iter()
            .map(|(_, re)| format!("(?:{re})"))
            .collect();
        alts.join("|")
    }

    /// The `search_code` query string (`syntax: "zoekt"`).
    pub fn query(&self) -> String {
        let mut q = String::from(if self.case_sensitive {
            "case:yes"
        } else {
            "case:no"
        });
        q.push_str(" file:");
        q.push_str(&quote(&self.path_regex()));
        for a in &self.atoms {
            q.push(' ');
            q.push_str(&quote(a));
        }
        q
    }

    /// The exhaustive `search_code` arguments that rerun this pattern on
    /// one `(repo, ref)`, as a `skipped[]` hint.
    pub fn search_code_args(&self, repo: &str, rf: &str) -> Value {
        json!({"query": self.query(), "syntax": "zoekt", "mode": "files", "k": null,
               "scope": {"repos": [repo]}, "refs": [rf]})
    }

    /// The first class (in table order) whose regex matches `path`.
    fn class_of(&self, path: &str) -> &'static str {
        for (name, re) in self.classes {
            let ok = regex::RegexBuilder::new(re)
                .case_insensitive(!self.case_sensitive)
                .build()
                .is_ok_and(|r| r.is_match(path));
            if ok {
                return name;
            }
        }
        "other"
    }
}

/// A D8 quoted value: `\` and `"` escaped (the lexer drops one backslash).
pub(crate) fn quote(v: &str) -> String {
    format!("\"{}\"", v.replace('\\', "\\\\").replace('"', "\\\""))
}

/// `name` as a whole name: not preceded or followed by a name character.
pub(crate) fn bounded(name_re: &str) -> String {
    format!("(?:^|[^{NAME_CHARS}]){name_re}(?:[^{NAME_CHARS}]|$)")
}

pub(crate) fn esc(s: &str) -> String {
    regex::escape(s)
}

pub(crate) fn short_or_generic(name: &str) -> bool {
    name.len() < 4 || STOPLIST.contains(&name.to_ascii_lowercase().as_str())
}

/// `name` as a whole identifier: `.` may precede or follow it.
pub(crate) fn bounded_ident(name_re: &str) -> String {
    format!("(?:^|[^{IDENT_CHARS}]){name_re}(?:[^{IDENT_CHARS}]|$)")
}

/// `widget-core` → `widgetCore` (the Gradle `ext` / catalog-accessor
/// spelling).
fn camel(s: &str) -> String {
    let mut out = String::new();
    let mut up = false;
    for c in s.chars() {
        if matches!(c, '-' | '.' | '_') {
            up = true;
        } else if up {
            out.extend(c.to_uppercase());
            up = false;
        } else {
            out.push(c);
        }
    }
    out
}

/// The alias patterns of `c` for `tool` (rules C, and V for
/// `lf_deps_resolved_versions`). A pure function of the coordinate.
pub fn patterns(tool: &str, c: &Coordinate) -> Vec<Pattern> {
    let coord = format!("{}:{}", c.ecosystem.as_str(), c.name);
    let p = |alias: String,
             from: &'static str,
             kind: &'static str,
             classes: &'static [FileClass],
             atoms: Vec<String>,
             case_sensitive: bool| Pattern {
        coordinate: coord.clone(),
        alias,
        from,
        kind,
        classes,
        atoms,
        case_sensitive,
    };
    let n = c.name.as_str();
    let mut out = Vec::new();
    match c.ecosystem {
        Ecosystem::Maven => {
            let Some((g, a)) = n.split_once(':') else {
                return out;
            };
            out.push(p(
                n.to_string(),
                "coordinate",
                "group_artifact",
                MAVEN_AND_BAZEL,
                vec![bounded(&esc(n))],
                true,
            ));
            out.push(p(
                format!("{a} AND {g}"),
                "coordinate",
                "artifact_and_group_in_file",
                MAVEN,
                vec![bounded(&esc(a)), bounded(&esc(g))],
                true,
            ));
            let label = format!("{}_{}", g, a).replace(['.', '-'], "_");
            out.push(p(
                format!("@maven//:{label}"),
                "coordinate",
                "bazel_label",
                BAZEL,
                vec![format!(
                    "@[A-Za-z0-9_]+//:{}(?:[^A-Za-z0-9_]|$)",
                    esc(&label)
                )],
                true,
            ));
            if tool == "lf_deps_resolved_versions" {
                let mut names = vec![
                    format!("{a}.version"),
                    format!("{a}-version"),
                    format!("version.{a}"),
                ];
                let last = g.rsplit('.').next().unwrap_or(g);
                if !short_or_generic(last) {
                    names.push(format!("{g}.version"));
                }
                // The camel name is a Gradle identifier: `ext.aVersion`,
                // `extra["aVersion"]`, `$aVersion`, `aVersion.get()`.
                let ident = format!("{}Version", camel(a));
                let alts: Vec<String> = names.iter().map(|x| esc(x)).collect();
                let mut echo = names.clone();
                echo.insert(2, ident.clone());
                out.push(p(
                    echo.join(" | "),
                    "version_carrier",
                    "version_property",
                    VERSION_CARRIERS,
                    vec![format!(
                        "(?:{}|{})",
                        bounded(&format!("(?:{})", alts.join("|"))),
                        bounded_ident(&esc(&ident))
                    )],
                    true,
                ));
                let mut keys: Vec<&str> = Vec::new();
                for k in [a, last] {
                    if !short_or_generic(k) && !keys.contains(&k) {
                        keys.push(k);
                    }
                }
                if !keys.is_empty() {
                    let alts: Vec<String> = keys.iter().map(|x| esc(x)).collect();
                    out.push(p(
                        keys.join(" | "),
                        "version_carrier",
                        "catalog_version_key",
                        CATALOG,
                        vec![format!(r"^\s*(?:{})\s*=", alts.join("|"))],
                        true,
                    ));
                }
            }
        }
        Ecosystem::Npm => {
            let e = esc(n);
            out.push(p(
                format!("\"{n}\""),
                "coordinate",
                "quoted_name",
                NPM_MANIFEST,
                vec![format!("(?:\"|node_modules/){e}\"")],
                false,
            ));
            out.push(p(
                format!("{n}@"),
                "coordinate",
                "lockfile_name_at",
                NPM_LOCK,
                vec![format!(r#"(?:^|[\s"'/,]){e}@"#)],
                false,
            ));
            out.push(p(
                format!("from '{n}"),
                "coordinate",
                "import",
                JS_SOURCE,
                vec![format!(
                    r#"(?:from\s+|require\(\s*|import\(\s*)['"]{e}(?:['"/])"#
                )],
                false,
            ));
        }
        Ecosystem::Go => {
            let e = esc(n);
            out.push(p(
                n.to_string(),
                "coordinate",
                "module_path",
                GO_MOD,
                vec![format!(r#"(?:^|[\s"'(]){e}(?:[\s"'/@]|$)"#)],
                true,
            ));
            out.push(p(
                format!("\"{n}"),
                "coordinate",
                "import_path_prefix",
                GO_SOURCE,
                vec![format!(r#""{e}(?:["/])"#)],
                true,
            ));
        }
        Ecosystem::Pypi => {
            // PEP 503: `-`, `_` and `.` runs are one separator.
            let e = n.split('-').map(esc).collect::<Vec<_>>().join("[-_.]+");
            out.push(p(
                n.to_string(),
                "coordinate",
                "requirement_line",
                PYPI_REQ,
                vec![format!(r"^\s*{e}\s*(?:[=<>!~\[;@ ]|$)")],
                false,
            ));
            out.push(p(
                n.to_string(),
                "coordinate",
                "quoted_or_key",
                PYPI_OTHER,
                // Quoted (pyproject, setup.py, Pipfile keys), a key, a
                // `name =`, and unquoted requirements at a line start or
                // after `=` / `,` (setup.cfg `install_requires` lines).
                vec![format!(
                    r#"(?:["']{e}\s*(?:[=<>!~\[;@ "']|$)|^\s*["']?{e}["']?\s*=|name\s*=\s*["']{e}["']|(?:^|[=,])\s*{e}\s*(?:[=<>!~\[;@ ,]|$))"#
                )],
                false,
            ));
        }
        Ecosystem::Cargo => {
            // Coordinate::new lowercases cargo names and folds `_` to
            // `-`; manifests may spell either, in any case. A key (`e =`,
            // dotted `e.workspace = true`, quoted), a dependency table
            // (`[dependencies.e]`, `[...dependencies.e.features]`), a
            // lockfile `name`, and a renamed dependency's `package`.
            let e = n.split('-').map(esc).collect::<Vec<_>>().join("[-_]");
            out.push(p(
                n.to_string(),
                "coordinate",
                "crate_key_or_name",
                CARGO,
                vec![format!(
                    r#"(?:^\s*"?{e}"?\s*[=.]|dependencies\.{e}[\].]|(?:name|package)\s*=\s*"{e}")"#
                )],
                false,
            ));
        }
        Ecosystem::Nuget => {
            let e = esc(n);
            out.push(p(
                n.to_string(),
                "coordinate",
                "package_id",
                NUGET,
                vec![format!(
                    r#"(?:(?:Include|Update|id)\s*=\s*"{e}"|"{e}"\s*:|<id>{e}</id>)"#
                )],
                false,
            ));
        }
        Ecosystem::GitSubmodule => {
            let path = n.split_once('/').map_or(n, |(_, p)| p);
            if !path.is_empty() {
                out.push(p(
                    path.to_string(),
                    "coordinate",
                    "url_path",
                    GITMODULES,
                    vec![format!(r#"[/:]{}(?:\.git)?/?(?:\s|"|$)"#, esc(path))],
                    true,
                ));
            }
        }
        Ecosystem::Bazel => {
            out.push(p(
                format!("\"{n}\""),
                "coordinate",
                "module_name",
                BAZEL,
                vec![format!("\"{}\"", esc(n))],
                true,
            ));
        }
    }
    out
}

/// One synthetic coordinate per ecosystem, whose patterns the digests
/// hash (so a template change moves them).
pub const SYNTHETIC: [&str; 8] = [
    "maven:org.synthetic.group:synthetic-artifact",
    "npm:@synthetic/pkg",
    "go:example.test/synthetic/mod",
    "pypi:synthetic-pkg",
    "cargo:synthetic-crate",
    "nuget:Synthetic.Pkg",
    "git-submodule:https://example.test/synthetic/repo.git",
    "bazel:synthetic_module",
];

/// The blake3 of the rule table: the class tables, the stoplist and the
/// patterns of one synthetic coordinate per ecosystem (so a template
/// change moves it too). Recorded in the batch manifest (§5).
pub fn rules_digest() -> String {
    let mut h = blake3::Hasher::new();
    for (name, classes) in RULES {
        h.update(name.as_bytes());
        for (c, re) in *classes {
            h.update(format!("\0{c}\0{re}").as_bytes());
        }
        h.update(b"\n");
    }
    for s in STOPLIST {
        h.update(format!("{s}\0").as_bytes());
    }
    for c in SYNTHETIC {
        let Ok(c) = lanternfish_deps::query::parse_coordinate(c) else {
            continue;
        };
        for tool in UNION_TOOLS {
            for p in patterns(tool, &c) {
                h.update(format!("{tool}\0{}\0{}\0{}\n", p.alias, p.kind, p.query()).as_bytes());
            }
        }
    }
    h.finalize().to_hex().to_string()
}

// ---------------------------------------------------------------------------
// The sweep (§2.4)
// ---------------------------------------------------------------------------

/// One matched file: the first matching line over every pattern.
#[derive(Debug, Clone)]
struct Hit {
    line: u64,
    text: String,
    /// `text` is not the file's own bytes.
    lossy: bool,
    pattern: usize,
}

/// What a sweep found, with its shortfalls.
struct SweepOut {
    /// `(repo, full ref, path)` → first evidence.
    files: BTreeMap<(String, String, String), Hit>,
    skipped: Vec<Skipped>,
    complete: bool,
    /// Some ref or pattern went unverified, or its files were not kept,
    /// for budget (not path-only).
    budget_cut: bool,
}

struct Sweep<'a> {
    ctx: &'a Ctx,
    cancel: CancelToken,
    spent: u64,
    listed: u64,
}

impl Sweep<'_> {
    /// The listing of `h`, charged; not kept, for listings share their
    /// room with every request.
    fn tree(&mut self, h: RefHandle) -> Result<Option<Arc<TreeListing>>, ToolError> {
        if self.cancel.check().is_some() {
            return Err(ToolError::new(ErrorCode::Cancelled));
        }
        let t = self.ctx.listing(&h)?;
        let entries = t.as_ref().map_or(0, |t| t.items.len() as u64);
        self.listed = self.listed.saturating_add(entries);
        Ok(t.filter(|_| self.listed <= self.ctx.budgets().listing_entries))
    }

    fn run(&mut self, pats: &[Pattern], scope: &Scope) -> Result<SweepOut, ToolError> {
        let budget = self.ctx.budgets().verify_bytes(Class::Batch);
        let mut files: BTreeMap<(String, String, String), Hit> = BTreeMap::new();
        // (repo, ref) → patterns not verified there.
        let mut unverified: BTreeMap<(String, String), Vec<usize>> = BTreeMap::new();
        // (reason, repo, ref) → path-only files.
        let mut path_only: BTreeMap<(&'static str, String, String), u64> = BTreeMap::new();
        let mut held = 0usize;
        let mut swept: Vec<Program> = Vec::new();
        let mut unlisted: BTreeSet<(String, String)> = BTreeSet::new();
        let names = |h: &RefHandle| {
            let (r, f) = self.ctx.ref_name(h);
            (r.to_string(), f.to_string())
        };
        let refs: Vec<RefHandle> = scope.refs().to_vec();
        for (pi, pat) in pats.iter().enumerate() {
            if self.cancel.check().is_some() {
                return Err(ToolError::new(ErrorCode::Cancelled));
            }
            let prog = program(pat)?;
            if self.spent >= budget {
                for h in &refs {
                    unverified.entry(names(h)).or_default().push(pi);
                }
                continue;
            }
            let opts = RunOpts {
                k: None,
                class: Class::Batch,
                line_text: true,
                shown: Some(Shown {
                    line_bytes: MAX_LINE_BYTES,
                    ..Shown::FIRST
                }),
                cancel: self.cancel.clone(),
                per_repo_limit: None,
                post: None,
                rank: None,
            };
            let o = self.ctx.run(&prog, scope, &opts)?;
            self.spent = self.spent.saturating_add(o.stats.verified_bytes);
            let mut short: BTreeSet<RefHandle> = o.inexact.iter().copied().collect();
            if !o.complete && short.is_empty() && o.truncation.is_some() {
                // Cut without naming refs: every ref of the scope is a
                // lower bound.
                short.extend(refs.iter().copied());
            }
            for h in &short {
                unverified.entry(names(h)).or_default().push(pi);
            }
            for g in &o.groups {
                let (repo, rf) = names(&g.rf);
                let Some((line, text)) = g.lines.first() else {
                    continue;
                };
                let key = (repo, rf, g.path.clone());
                if !files.contains_key(&key) {
                    // All patterns together: past the bound a file is left
                    // out, and its ref is a lower bound for the pattern.
                    let bytes = 256 + key.0.len() + key.1.len() + key.2.len() + MAX_LINE_BYTES;
                    if held.saturating_add(bytes) > self.ctx.budgets().held_bytes {
                        let pis = unverified.entry((key.0, key.1)).or_default();
                        if pis.last() != Some(&pi) {
                            pis.push(pi);
                        }
                        continue;
                    }
                    held += bytes;
                }
                let better = files.get(&key).is_none_or(|h| line < h.line);
                if better {
                    // Of a long line only its beginning is held. When that
                    // ends in `\r`s they are left out here, although more
                    // text may follow them.
                    let shown = cut(text.trim_end_matches(['\r', '\n']), MAX_LINE_BYTES);
                    files.insert(
                        key,
                        Hit {
                            line,
                            lossy: g.is_lossy(line, &shown),
                            text: shown,
                            pattern: pi,
                        },
                    );
                }
            }
            swept.push(prog);
        }
        // Path-only files in a pattern's classes could hide a match.
        if !swept.is_empty() {
            for h in &refs {
                let (repo, rf) = names(h);
                let Some(tree) = self.tree(*h)? else {
                    unlisted.insert((repo, rf));
                    continue;
                };
                let mut count = |r: &'static str| {
                    *path_only.entry((r, repo.clone(), rf.clone())).or_default() += 1;
                };
                for it in &tree.items {
                    if it.kind != ItemKind::Dir
                        && let Some(r) = it.verdict.reason()
                        && let Some(r) = BLOCKING.iter().find(|b| **b == r)
                        && swept.iter().any(|p| p.occ_passes(&repo, &it.path))
                    {
                        count(r);
                    }
                }
                for _ in &tree.non_utf8 {
                    count("non_utf8_path");
                }
            }
        }
        let mut skipped = Vec::new();
        let budget_cut = !unverified.is_empty() || !unlisted.is_empty();
        for ((repo, rf), pis) in &unverified {
            let first = &pats[pis[0]];
            let more = if pis.len() > 1 {
                format!(
                    " ({} patterns unverified here; the others are in swept.patterns)",
                    pis.len()
                )
            } else {
                String::new()
            };
            let mut sk = Skipped::new(
                "budget",
                SkipScope {
                    repo: Some(repo.clone()),
                    ref_name: Some(rf.clone()),
                },
                "search_code",
                format!(
                    "text sweep not fully verified here: run search_code {}{more}",
                    first.search_code_args(repo, rf)
                ),
            );
            sk.count = Some(pis.len() as u64);
            skipped.push(sk);
        }
        for (repo, rf) in &unlisted {
            skipped.push(Skipped::new(
                "budget",
                SkipScope {
                    repo: Some(repo.clone()),
                    ref_name: Some(rf.clone()),
                },
                "scope",
                "path-only files of this ref were not listed (listing budget): glob(...) lists \
                 build files that are not content-searchable"
                    .to_string(),
            ));
        }
        for ((reason, repo, rf), files) in &path_only {
            skipped.push(Skipped {
                walked_until: None,
                reason,
                scope: SkipScope {
                    repo: Some(repo.clone()),
                    ref_name: Some(rf.clone()),
                },
                count: Some(*files),
                suggested: Suggested {
                    param: "scope",
                    hint: format!(
                        "a swept build file is not content-searchable ({reason}); glob(...) \
                         lists these paths; read_file or the build tool settles them"
                    ),
                },
            });
        }
        Ok(SweepOut {
            files,
            complete: skipped.is_empty(),
            skipped,
            budget_cut,
        })
    }
}

/// The program of a pattern, compiled from exactly its echoed query.
pub fn program(p: &Pattern) -> Result<Program, ToolError> {
    let a = SearchCodeArgs {
        query: p.query(),
        syntax: Syntax::Zoekt,
        mode: Some(Mode::Files),
        k: Some(None),
        ..Default::default()
    };
    compile(&a)
        .map(|c| c.program)
        .map_err(|_| ToolError::internal())
}

fn cut(s: &str, max: usize) -> String {
    if s.len() <= max {
        return s.to_string();
    }
    let mut end = max;
    while !s.is_char_boundary(end) {
        end -= 1;
    }
    s[..end].to_string()
}

// ---------------------------------------------------------------------------
// The merge (§2.1, §2.5)
// ---------------------------------------------------------------------------

/// Every cite in `v` (recursively), without its `#Lline`.
fn cites_in(v: &Value, out: &mut BTreeSet<String>) {
    match v {
        Value::Object(o) => {
            for (k, x) in o {
                if k == "cite"
                    && let Some(s) = x.as_str()
                {
                    let s = match s.rsplit_once("#L") {
                        Some((head, l)) if l.bytes().all(|b| b.is_ascii_digit()) => head,
                        _ => s,
                    };
                    out.insert(s.to_string());
                } else {
                    cites_in(x, out);
                }
            }
        }
        Value::Array(a) => {
            for x in a {
                cites_in(x, out);
            }
        }
        _ => {}
    }
}

/// The cites of the graph answer (§2.1, §2.2): every `results` row and
/// every `unresolved` row, at any depth inside them, and the publisher
/// candidates. A publisher's own manifest names the coordinate it
/// declares; the graph cites it, so it is never a text-only dependent
/// (it is counted in `swept_in_graph`).
fn graph_cites(results: &Value) -> BTreeSet<String> {
    let mut out = BTreeSet::new();
    for k in ["results", "unresolved", "publisher"] {
        if let Some(rows) = results.get(k) {
            cites_in(rows, &mut out);
        }
    }
    out
}

/// The repos the graph answer lists without a cite: `lf_deps_impact`'s
/// `excluded_by_scope` (dependents only unfollowed scopes reach, on their
/// default branch, which is the impact sweep's whole scope). A section-B
/// file in one of them is `repo_in_graph` (§2.1: the graph has a row for
/// that repo), never a new repo.
fn graph_repos(results: &Value) -> BTreeSet<String> {
    results
        .get("excluded_by_scope")
        .and_then(Value::as_array)
        .map(|a| {
            a.iter()
                .filter_map(|r| r["repo"].as_str().map(str::to_string))
                .collect()
        })
        .unwrap_or_default()
}

#[derive(Debug, Serialize)]
struct Row {
    repo: String,
    #[serde(rename = "ref")]
    rf: String,
    path: String,
    repo_in_graph: bool,
    provenance: &'static str,
    alias: String,
    file_class: &'static str,
    first_evidence: String,
    line: String,
    /// `line`, as shown, is not the file's own bytes; absent otherwise.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    text_lossy: bool,
}

#[derive(Debug, Serialize)]
struct AliasOut {
    alias: String,
    from: &'static str,
    kind: &'static str,
    coordinate: String,
}

/// Mark every row of the graph section `provenance: "graph"`.
fn mark_graph(results: &mut Value) {
    for k in ["results", "unresolved"] {
        if let Some(rows) = results.get_mut(k).and_then(Value::as_array_mut) {
            for r in rows {
                if let Some(o) = r.as_object_mut() {
                    o.insert("provenance".into(), json!("graph"));
                }
            }
        }
    }
}

/// Section B's value.
fn section_b(
    pats: &[Pattern],
    refs_label: &str,
    depth: Option<u64>,
    sweep: &SweepOut,
    cites: &BTreeSet<String>,
    repos: &BTreeSet<String>,
    concise: bool,
) -> (Value, bool) {
    let mut in_graph = 0u64;
    let mut new = Vec::new();
    let mut known = Vec::new();
    for ((repo, rf, path), hit) in &sweep.files {
        if cites.contains(&cite(repo, rf, path, None)) {
            in_graph += 1;
            continue;
        }
        let prefix = cite(repo, rf, "", None);
        let repo_in_graph = repos.contains(repo) || cites.iter().any(|c| c.starts_with(&prefix));
        let p = &pats[hit.pattern];
        let row = Row {
            repo: repo.clone(),
            rf: rf.clone(),
            path: path.clone(),
            repo_in_graph,
            provenance: "text",
            alias: p.alias.clone(),
            file_class: p.class_of(path),
            first_evidence: cut_cite(cite(repo, rf, path, u32::try_from(hit.line).ok())),
            line: hit.text.clone(),
            text_lossy: hit.lossy,
        };
        if repo_in_graph {
            known.push(row);
        } else {
            new.push(row);
        }
    }
    let total_files = (new.len() + known.len()) as u64;
    let repos: BTreeSet<&str> = new.iter().chain(&known).map(|r| r.repo.as_str()).collect();
    let known_repos: BTreeSet<&str> = known.iter().map(|r| r.repo.as_str()).collect();
    let new_repos = new
        .iter()
        .map(|r| r.repo.as_str())
        .collect::<BTreeSet<_>>()
        .difference(&known_repos)
        .count();
    let total_repos = repos.len();
    let mut aliases: Vec<AliasOut> = Vec::new();
    for p in pats {
        if !aliases
            .iter()
            .any(|a| a.alias == p.alias && a.coordinate == p.coordinate)
        {
            aliases.push(AliasOut {
                alias: p.alias.clone(),
                from: p.from,
                kind: p.kind,
                coordinate: p.coordinate.clone(),
            });
        }
    }
    let mut classes: Vec<&str> = Vec::new();
    for p in pats {
        for (c, _) in p.classes {
            if !classes.contains(c) {
                classes.push(c);
            }
        }
    }
    let mut swept = json!({
        "aliases": aliases,
        "file_classes": classes,
        "refs": refs_label,
        "rules": if pats.iter().any(|p| p.from == "version_carrier") { json!(["C", "V"]) } else { json!(["C"]) },
        "publisher_rule": false,
        "catalog_hop": false,
        "patterns": pats.iter().map(Pattern::query).collect::<Vec<_>>(),
    });
    if let Some(d) = depth {
        swept["depth"] = json!(d);
    }
    let rows: Vec<Value> = new
        .into_iter()
        .chain(known)
        .map(|r| serde_json::to_value(r).unwrap_or(Value::Null))
        .collect();
    let mut v = json!({
        "swept": swept,
        "complete": sweep.complete,
        "total_files": total_files,
        "total_repos": total_repos,
        "new_repos": new_repos,
        "swept_in_graph": in_graph,
        "truncated": false,
        "rows": rows,
    });
    // §2.5: cut rows from the end (known repos go first) to section B's
    // caps; the totals stay exact.
    let over = |v: &Value| {
        let b = serde_json::to_vec(v).map_or(usize::MAX, |b| b.len());
        if concise {
            b > SECTION_B_CAPS.structured
                || crate::deps_text::union_text(v).len() > SECTION_B_CAPS.concise
        } else {
            b > SECTION_B_CAPS.detailed
        }
    };
    let mut cut_any = false;
    while over(&v) {
        let Some(rows) = v["rows"].as_array_mut() else {
            break;
        };
        if rows.is_empty() {
            break;
        }
        let drop = (rows.len() / 8).max(1);
        rows.truncate(rows.len() - drop);
        cut_any = true;
    }
    if cut_any {
        v["truncated"] = json!(true);
    }
    (v, cut_any)
}

/// Call a union tool for `p` (design deps-experiment §2).
pub fn call(
    core: &Core,
    db: &DepsDb,
    p: &Principal,
    tool: &str,
    args: &Value,
    cancel: CancelToken,
) -> Result<Value, ToolError> {
    let (mut g, ctx) = deps::graph(core, db, p, tool, args, None, false)?;
    let Some(ctx) = ctx else {
        return Err(ToolError::internal());
    };
    let ctx = &ctx;
    let (full, _) = deps::graph(core, db, p, tool, args, Some(ctx), true)?;
    let mut cites = graph_cites(&full.results);
    let repos = graph_repos(&full.results);
    let mut extra: Vec<Skipped> = Vec::new();
    // The swept coordinates and the scope (§2.2, §2.4).
    let (pats, scope, refs_label, depth) = match tool {
        "lf_deps_impact" => {
            let repo = args.get("repo").and_then(Value::as_str).unwrap_or("");
            let (pubs, _) = deps::graph(
                core,
                db,
                p,
                "lf_deps_publishes",
                &json!({"repo": repo}),
                Some(ctx),
                true,
            )?;
            // The target's own publishing manifests are graph facts too.
            cites_in(&pubs.results["results"], &mut cites);
            let mut coords: Vec<String> = pubs.results["results"]
                .as_array()
                .map(|a| {
                    a.iter()
                        .filter_map(|r| r["coordinate"].as_str().map(str::to_string))
                        .collect()
                })
                .unwrap_or_default();
            coords.sort();
            coords.dedup();
            if coords.len() > MAX_IMPACT_COORDINATES {
                let rest = coords.len() - MAX_IMPACT_COORDINATES;
                let mut sk = Skipped::new(
                    "cap",
                    SkipScope {
                        repo: pubs.results["repo"].as_str().map(str::to_string),
                        ref_name: None,
                    },
                    "coordinate",
                    format!(
                        "the text sweep covers the first {MAX_IMPACT_COORDINATES} published \
                         coordinates; call lf_deps_dependents on the others (lf_deps_publishes \
                         lists them)"
                    ),
                );
                sk.count = Some(rest as u64);
                extra.push(sk);
                coords.truncate(MAX_IMPACT_COORDINATES);
            }
            let mut pats = Vec::new();
            for c in &coords {
                if let Ok(c) = lanternfish_deps::query::parse_coordinate(c) {
                    pats.extend(patterns(tool, &c));
                }
            }
            let scope = ctx.scope_where(None, None, &|_| true)?;
            (pats, scope, "default branch of every visible repo", Some(1))
        }
        _ => {
            let c = args
                .get("coordinate")
                .and_then(Value::as_str)
                .and_then(|s| lanternfish_deps::query::parse_coordinate(s).ok())
                .ok_or_else(ToolError::internal)?;
            let refs: Option<Vec<String>> = if tool == "lf_deps_resolved_versions" {
                args.get("refs")
                    .and_then(|v| serde_json::from_value(v.clone()).ok())
            } else {
                None
            };
            let scope = ctx.scope_where(None, refs.as_deref(), &|_| true)?;
            let label = if refs.is_some() {
                "the refs argument, on every visible repo"
            } else {
                "default branch of every visible repo"
            };
            (patterns(tool, &c), scope, label, None)
        }
    };
    let mut sweep = Sweep {
        ctx,
        cancel,
        spent: 0,
        listed: 0,
    }
    .run(&pats, &scope)?;
    // The scope's own skips (`no_visible_default`, `unknown_ref`), once;
    // they do not make the sweep incomplete (its universe is the echoed
    // refs), and a `resolved_versions` refs skip is already in section A.
    for sk in &scope.skipped {
        if !g.skipped.contains(sk) {
            sweep.skipped.push(sk.clone());
        }
    }
    let concise = args.get("response_format").and_then(Value::as_str) != Some("detailed");
    // Instrument (§2.5): would deps1's caps have kept what these cut? The
    // probe is deps1's own rows, before the union's `provenance` marks.
    let mut probe = g.results.clone();
    let cut_by_deps1 = deps::cap_results(&mut probe, g.lists, concise.then_some(tool), deps::CAPS);
    mark_graph(&mut g.results);
    let (a_reason, cut_by_union) =
        deps::reason(&mut g, tool, args, SECTION_A_CAPS, ctx.names_every_cut());
    let (b, b_cut) = section_b(&pats, refs_label, depth, &sweep, &cites, &repos, concise);
    let mut results = g.results;
    if let Some(o) = results.as_object_mut() {
        o.insert("text_candidates".into(), b);
    }
    let incomplete = g.incomplete || !sweep.complete || !extra.is_empty();
    let budget_cut = sweep.budget_cut;
    let mut skipped = g.skipped;
    skipped.extend(extra);
    skipped.extend(sweep.skipped);
    // The whole text must fit uncut, or its end (section B) is what the
    // text cut removes (§2.5: section B is delivered by construction).
    let build = |r: &Value, a_fit: bool, b_fit: bool| -> Result<Value, ToolError> {
        let mut r = r.clone();
        let a_cut = cut_by_union || a_fit;
        r["text_candidates"]["section_a_cut_by_union_cap"] = json!(a_cut && !cut_by_deps1);
        let mut reason = a_reason.clone();
        if a_fit && reason.as_ref().is_none_or(|t| t.kind == Truncation::KLimit) {
            reason = Some(TruncationReason {
                also: Vec::new(),
                kind: Truncation::Cap,
                hint: Some(
                    "response size cap: graph rows were cut so the text section fits; lower \
                     limit or use response_format concise"
                        .into(),
                ),
            });
        }
        if reason.is_none() {
            reason = if budget_cut {
                Some(TruncationReason {
                    also: Vec::new(),
                    kind: Truncation::Budget,
                    hint: Some(
                        "the text sweep's verification or listing budget ran out: see skipped[] \
                         for the exact search_code call per ref"
                            .into(),
                    ),
                })
            } else if b_cut || b_fit {
                Some(TruncationReason {
                    also: Vec::new(),
                    kind: Truncation::Cap,
                    hint: Some(
                        "response size cap: text_candidates rows were cut (the totals are \
                         exact); search_code with swept.patterns lists them all"
                            .into(),
                    ),
                })
            } else {
                None
            };
        }
        let complete = reason.is_none() && !incomplete;
        serde_json::to_value(Envelope::of(ctx, complete, reason, skipped.clone(), r))
            .map_err(|_| ToolError::internal())
    };
    deps::fit_text(
        tool,
        args,
        &mut results,
        g.lists,
        Some("text_candidates"),
        &build,
    )
}

/// Whether `tool` is one the union arm extends.
pub fn extends(tool: &str) -> bool {
    UNION_TOOLS.contains(&tool)
}

#[cfg(test)]
mod tests {
    use super::*;
    use lanternfish_deps::query::parse_coordinate;

    fn pats(tool: &str, c: &str) -> Vec<Pattern> {
        patterns(tool, &parse_coordinate(c).unwrap())
    }

    #[test]
    fn every_pattern_compiles_from_its_echo() {
        for c in [
            "maven:com.example:widget",
            "maven:org.acme:core",
            "npm:@acme/ui",
            "npm:left-pad",
            "go:example.com/acme/lib",
            "pypi:Foo_Bar.baz",
            "cargo:serde_json",
            "nuget:Newtonsoft.Json",
            "git-submodule:https://h.example.test/acme/vendor.git",
            "bazel:rules_foo",
            "maven:a\"b:c\\d",
        ] {
            for tool in UNION_TOOLS {
                for p in pats(tool, c) {
                    program(&p).unwrap_or_else(|e| panic!("{c} {}: {e:?}", p.query()));
                }
            }
        }
    }

    #[test]
    fn maven_has_coordinate_and_version_carrier_rules() {
        let d = pats("lf_deps_dependents", "maven:com.example:widget-core");
        assert_eq!(
            d.iter().map(|p| p.kind).collect::<Vec<_>>(),
            [
                "group_artifact",
                "artifact_and_group_in_file",
                "bazel_label"
            ]
        );
        let v = pats("lf_deps_resolved_versions", "maven:com.example:widget-core");
        assert_eq!(v.len(), 5);
        assert!(v[3].alias.contains("widgetCoreVersion"), "{}", v[3].alias);
        assert!(v[3].alias.contains("com.example.version"), "{}", v[3].alias);
        assert_eq!(v[4].alias, "widget-core | example");
        // A generic group segment and artifact are never version keys.
        let g = pats("lf_deps_resolved_versions", "maven:org.acme.common:core");
        assert!(!g[3].alias.contains("org.acme.common.version"));
        assert_eq!(g.len(), 4, "no catalog key pattern for core / common");
    }

    #[test]
    fn case_follows_the_ecosystem() {
        assert!(
            pats("lf_deps_dependents", "pypi:Foo")[0]
                .query()
                .starts_with("case:no ")
        );
        assert!(
            pats("lf_deps_dependents", "nuget:Foo")[0]
                .query()
                .starts_with("case:no ")
        );
        // Coordinate::new lowercases npm and cargo names; manifests keep
        // legacy mixed-case spellings (`JSONStream`).
        assert!(
            pats("lf_deps_dependents", "npm:foo")[0]
                .query()
                .starts_with("case:no ")
        );
        assert!(
            pats("lf_deps_dependents", "cargo:foo")[0]
                .query()
                .starts_with("case:no ")
        );
        assert!(
            pats("lf_deps_dependents", "go:example.com/Foo/bar")[0]
                .query()
                .starts_with("case:yes ")
        );
    }

    /// Whether the pattern (all its atoms, per line as the engine runs
    /// them: `^` / `$` at line bounds) matches `line` at `path`.
    fn hits(p: &Pattern, path: &str, line: &str) -> bool {
        let path_ok = regex::RegexBuilder::new(&p.path_regex())
            .case_insensitive(!p.case_sensitive)
            .build()
            .unwrap()
            .is_match(path);
        path_ok
            && p.atoms.iter().all(|a| {
                regex::RegexBuilder::new(a)
                    .case_insensitive(!p.case_sensitive)
                    .multi_line(true)
                    .build()
                    .unwrap()
                    .is_match(line)
            })
    }

    fn any_hit(tool: &str, c: &str, path: &str, line: &str) -> bool {
        pats(tool, c).iter().any(|p| hits(p, path, line))
    }

    #[test]
    fn the_aliases_cover_the_listed_forms() {
        let d = "lf_deps_dependents";
        let v = "lf_deps_resolved_versions";
        // npm: a legacy mixed-case name, which the coordinate lowercases.
        for (path, line) in [
            ("package.json", r#"    "JSONStream": "^1.3.5","#),
            ("yarn.lock", r#""JSONStream@^1.3.5":"#),
            ("src/a.js", "const j = require('JSONStream');"),
        ] {
            assert!(any_hit(d, "npm:JSONStream", path, line), "{path}: {line}");
        }
        // cargo: dotted workspace keys, quoted keys, tables, renames, `_`.
        for (path, line) in [
            ("crates/a/Cargo.toml", "serde.workspace = true"),
            (
                "Cargo.toml",
                r#"serde = { version = "1", features = ["derive"] }"#,
            ),
            ("Cargo.toml", r#""serde" = "1""#),
            ("Cargo.toml", "[dependencies.serde]"),
            (
                "Cargo.toml",
                "[target.'cfg(unix)'.dependencies.serde.features]",
            ),
            (
                "Cargo.toml",
                r#"json = { package = "serde", version = "1" }"#,
            ),
            ("Cargo.lock", r#"name = "serde""#),
        ] {
            assert!(any_hit(d, "cargo:serde", path, line), "{path}: {line}");
        }
        assert!(any_hit(
            d,
            "cargo:serde_json",
            "Cargo.toml",
            "Serde_Json.workspace = true"
        ));
        assert!(any_hit(
            d,
            "cargo:serde-json",
            "Cargo.toml",
            "serde_json = \"1\""
        ));
        // pypi: setup.cfg continuation lines and inline lists.
        for (path, line) in [
            ("setup.cfg", "    foo-bar>=1.0"),
            ("setup.cfg", "    Foo_Bar"),
            ("setup.cfg", "install_requires = foo.bar>=1.0"),
            ("setup.cfg", "install_requires = other, foo-bar"),
            ("pyproject.toml", r#"dependencies = ["foo-bar (>=1.0)"]"#),
            ("requirements.txt", "foo_bar==2.0"),
        ] {
            assert!(any_hit(d, "pypi:foo-bar", path, line), "{path}: {line}");
        }
        // maven rule V: `ext.` / `extra[...]` / `$` spellings of the camel
        // name, and the dotted property names.
        for (path, line) in [
            ("build.gradle", "ext.widgetCoreVersion = '1.2'"),
            (
                "build.gradle",
                "    rootProject.ext.widgetCoreVersion = '1.2'",
            ),
            ("build.gradle.kts", r#"val v by extra["widgetCoreVersion"]"#),
            (
                "sub/build.gradle",
                r#"implementation "com.example:widget-core:$widgetCoreVersion""#,
            ),
            ("gradle.properties", "widget-core.version=1.2"),
            ("pom.xml", "<widget-core.version>1.2</widget-core.version>"),
        ] {
            assert!(
                any_hit(v, "maven:com.example:widget-core", path, line),
                "{path}: {line}"
            );
        }
    }

    #[test]
    fn the_aliases_stay_whole_names() {
        let d = "lf_deps_dependents";
        let v = "lf_deps_resolved_versions";
        for (path, line) in [
            ("Cargo.toml", "serde_json.workspace = true"),
            ("Cargo.toml", "serde_json = \"1\""),
            ("Cargo.toml", "[dependencies.serde_json]"),
            ("Cargo.toml", r#"json = { package = "serde_json" }"#),
        ] {
            assert!(!any_hit(d, "cargo:serde", path, line), "{path}: {line}");
        }
        for (path, line) in [
            ("setup.cfg", "    foo-bar-baz>=1.0"),
            ("setup.cfg", "    xfoo-bar"),
            ("requirements.txt", "foo-barx==1"),
        ] {
            assert!(!any_hit(d, "pypi:foo-bar", path, line), "{path}: {line}");
        }
        assert!(!any_hit(
            d,
            "npm:jsonstream",
            "package.json",
            r#""jsonstream2": "1""#
        ));
        for line in [
            "ext.widgetCoreVersionX = '1'",
            "ext.otherwidgetCoreVersion = '1'",
            "big-widget-core.version=1",
        ] {
            assert!(
                !any_hit(v, "maven:com.example:widget-core", "build.gradle", line),
                "{line}"
            );
        }
    }

    #[test]
    fn the_digest_is_stable() {
        assert_eq!(rules_digest(), rules_digest());
        assert_eq!(rules_digest().len(), 64);
    }

    #[test]
    fn cites_lose_their_line() {
        let v = json!({"results": [{"declared": [{"cite": "h/a@main:p/pom.xml#L12"}],
                                    "resolved": {"cite": "h/a@main:gradle.properties"}}],
                       "publisher": {"candidates": [{"cite": "h/p@main:pom.xml#L1"}]},
                       "hidden": {"cite": "not-a-row@main:x"}});
        let c = graph_cites(&v);
        assert_eq!(
            c.into_iter().collect::<Vec<_>>(),
            [
                "h/a@main:gradle.properties",
                "h/a@main:p/pom.xml",
                "h/p@main:pom.xml"
            ]
        );
    }

    #[test]
    fn lines_cut_on_char_boundaries() {
        let s = "é".repeat(150);
        let c = cut(&s, MAX_LINE_BYTES);
        assert!(c.len() <= MAX_LINE_BYTES && s.starts_with(&c));
    }
}
