//! The `followup` output variant of `lf_deps_dependents`,
//! `lf_deps_resolved_versions` and `lf_deps_impact` (design
//! `docs/design/deps-experiment.md` §4.1, §4.2), served only by `--arm
//! deps1_followup`.
//!
//! The graph answer is the `deps1` output, capped as `deps1` caps it less
//! the bytes the follow-up list takes (so no response cap can cut the
//! list; `section_a_cut_by_followup_cap` flags a cut deps1 would not have
//! made), plus one key, `results.follow_up`: at most [`MAX_CALLS`] concrete
//! `search_code` calls, each an `arguments` object `search_code` accepts as
//! is (`syntax: "zoekt"`, `mode: "repo_counts"`), with one fixed `covers`
//! phrase per template. The concise text appends them as numbered lines.
//!
//! **Templates** (frozen, generic, in this order; §4.2):
//! 1. declarations in the ecosystem's build files (rule C aliases);
//! 2. version carriers (`lf_deps_resolved_versions` only; rule V);
//! 3. lockfiles (rule C);
//! 4. BOMs and catalogs (maven only: `g` or `a` in a file that manages
//!    versions; nuget's `Directory.Packages.props` is already a template-1
//!    class);
//! 5. unparsed manifests: rule C in any file, scoped to the visible repos
//!    where the whole post-ACL graph answer reports unparsed constraints,
//!    unresolved build versions or capped facts (at most
//!    [`MAX_SCOPED_REPOS`], and `covers` says "first 20 of N").
//!
//! `lf_deps_impact` gets one template-1 call per published coordinate of
//! the target (its post-ACL `lf_deps_publishes`); past [`MAX_CALLS`] the
//! list keeps the first four and ends with a literal `lf_deps_publishes`
//! call, and `calls_total` / `omitted` say how many were not listed.
//!
//! The aliases are the union arm's ([`crate::deps_union::patterns`]): the
//! atoms are taken from its patterns, so both variants search the same
//! names. Nothing is derived from a task.
//!
//! **Leaks.** Every value comes from the caller's arguments, the constant
//! tables, and the post-ACL graph answer of the same ctx (for impact, the
//! post-ACL `lf_deps_publishes` of the target), so a hidden repo, ref, file
//! or publisher changes nothing.

use std::collections::BTreeSet;

use lanternfish_deps::{Coordinate, Ecosystem};
use serde_json::{Value, json};

use crate::core::Core;
use crate::deps::{self, DepsDb};
use crate::deps_union::{
    self, BAZEL, CARGO, FileClass, GITMODULES, GO_MOD, GO_SOURCE, JS_SOURCE, MAVEN, NUGET,
    PYPI_OTHER, PYPI_REQ, VERSION_CARRIERS, bounded, esc, quote, short_or_generic,
};
use crate::error::ToolError;
use crate::meta::starts::AT_OMITTED;
use crate::meta::{Envelope, Truncation, TruncationReason, one_line_json};
use crate::principal::Principal;

/// The tools the followup arm extends (the union arm's three).
pub const FOLLOWUP_TOOLS: [&str; 3] = deps_union::UNION_TOOLS;
/// Most suggested calls [T] (§4.1).
pub const MAX_CALLS: usize = 5;
/// Most repos the unparsed-manifest call is scoped to (§4.2).
pub const MAX_SCOPED_REPOS: usize = 20;
/// Most bytes of the serialized `follow_up` value; past it, calls are
/// dropped from the end and counted in `omitted`.
pub const MAX_FOLLOWUP_BYTES: usize = 8 << 10;
/// The fixed `why` text.
pub const WHY: &str =
    "the graph only sees parsed manifests on default branches; these searches cover what it cannot";
/// The fixed concise header.
pub const HEADER: &str =
    "-- before answering, run these searches (the graph does not cover them) --";

/// The fixed `covers` phrase of each template.
pub const COVERS: [(&str, &str); 6] = [
    (
        "declarations",
        "declarations the graph did not parse or resolve",
    ),
    (
        "version_carriers",
        "version properties and catalog keys the version may be declared under",
    ),
    ("lockfiles", "lockfile pins"),
    ("boms_catalogs", "BOMs and version catalogs that manage it"),
    (
        "unparsed_manifests",
        "any mention, in the repos where the graph reports unparsed or unresolved manifests",
    ),
    (
        "publishes",
        "the published coordinates not listed above: call lf_deps_dependents on each",
    ),
];

/// A file that manages versions (a pom `<dependencyManagement>`, a
/// catalog section).
const BOM_MARKER: &str =
    r"(?:<dependencyManagement>|^\s*\[(?:versions|libraries|bundles|plugins)\])";

const MAVEN_DECL: &[FileClass] = &[
    MAVEN[0], MAVEN[1], MAVEN[2], MAVEN[3], MAVEN[4], BAZEL[0], BAZEL[1], BAZEL[2],
];
const MAVEN_LOCKS: &[FileClass] = &[MAVEN[5], BAZEL[3]];
const MAVEN_BOMS: &[FileClass] = &[MAVEN[0], MAVEN[4], MAVEN[2]];
const NPM_DECL: &[FileClass] = &[("npm_manifest", r"(^|/)package\.json$"), JS_SOURCE[0]];
const NPM_LOCKS: &[FileClass] = &[(
    "npm_lockfile",
    r"(^|/)(package-lock\.json|npm-shrinkwrap\.json|yarn\.lock|pnpm-lock\.yaml)$",
)];
const GO_DECL: &[FileClass] = &[("go_mod", r"(^|/)(go\.mod|go\.work)$"), GO_SOURCE[0]];
const GO_LOCKS: &[FileClass] = &[("go_sum", r"(^|/)go\.sum$"), GO_MOD[1]];
const PYPI_DECL: &[FileClass] = &[PYPI_REQ[0], PYPI_OTHER[0]];
const PYPI_LOCKS: &[FileClass] = &[PYPI_OTHER[1]];
const CARGO_DECL: &[FileClass] = &[CARGO[0]];
const CARGO_LOCKS: &[FileClass] = &[CARGO[1]];
const NUGET_DECL: &[FileClass] = &[
    NUGET[0],
    ("nuget_packages_config", r"(^|/)packages\.config$"),
    NUGET[2],
];
const NUGET_LOCKS: &[FileClass] = &[("nuget_lockfile", r"(^|/)packages\.lock\.json$")];
const BAZEL_LOCKS: &[FileClass] = &[("bazel_lock", r"(^|/)MODULE\.bazel\.lock$")];

/// The template class tables, as hashed by [`rules_digest`].
pub const RULES: &[(&str, &[FileClass])] = &[
    ("maven_decl", MAVEN_DECL),
    ("maven_locks", MAVEN_LOCKS),
    ("maven_boms", MAVEN_BOMS),
    ("version_carriers", VERSION_CARRIERS),
    ("npm_decl", NPM_DECL),
    ("npm_locks", NPM_LOCKS),
    ("go_decl", GO_DECL),
    ("go_locks", GO_LOCKS),
    ("pypi_decl", PYPI_DECL),
    ("pypi_locks", PYPI_LOCKS),
    ("cargo_decl", CARGO_DECL),
    ("cargo_locks", CARGO_LOCKS),
    ("nuget_decl", NUGET_DECL),
    ("nuget_locks", NUGET_LOCKS),
    ("gitmodules", GITMODULES),
    ("bazel", BAZEL),
    ("bazel_locks", BAZEL_LOCKS),
];

/// One template filled for one coordinate.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Template {
    /// The template id (a [`COVERS`] key).
    pub id: &'static str,
    /// The file classes (`None`: any file).
    pub classes: Option<&'static [FileClass]>,
    /// Content regexes; a file matches when each matches some line.
    pub atoms: Vec<String>,
    /// `case:yes` or `case:no`.
    pub case_sensitive: bool,
}

impl Template {
    /// The `search_code` query string (`syntax: "zoekt"`).
    pub fn query(&self) -> String {
        let mut q = String::from(if self.case_sensitive {
            "case:yes"
        } else {
            "case:no"
        });
        if let Some(classes) = self.classes {
            let alts: Vec<String> = classes.iter().map(|(_, re)| format!("(?:{re})")).collect();
            q.push_str(" file:");
            q.push_str(&quote(&alts.join("|")));
        }
        for a in &self.atoms {
            q.push(' ');
            q.push_str(&quote(a));
        }
        q
    }
}

fn covers(id: &str) -> &'static str {
    COVERS
        .iter()
        .find(|(k, _)| *k == id)
        .map(|(_, v)| *v)
        .unwrap_or("")
}

/// The atom of the union pattern of `kind` (its first), if any.
fn atom(pats: &[deps_union::Pattern], kind: &str) -> Option<String> {
    pats.iter()
        .find(|p| p.kind == kind)
        .and_then(|p| p.atoms.first().cloned())
}

/// `(?:a|b|...)` over the atoms that exist.
fn any(atoms: &[Option<String>]) -> Option<String> {
    let v: Vec<&str> = atoms.iter().flatten().map(String::as_str).collect();
    match v.len() {
        0 => None,
        1 => Some(v[0].to_string()),
        _ => Some(format!("(?:{})", v.join("|"))),
    }
}

/// Templates 1 to 4 for `c` and `tool` (template 5 is [`unparsed`]), in
/// order. A pure function of the coordinate.
pub fn templates(tool: &str, c: &Coordinate) -> Vec<Template> {
    let pats = deps_union::patterns(tool, c);
    let t = |id, classes, atoms: Vec<Option<String>>, case_sensitive| -> Option<Template> {
        let atoms: Option<Vec<String>> = atoms.into_iter().collect();
        atoms.map(|atoms| Template {
            id,
            classes: Some(classes),
            atoms,
            case_sensitive,
        })
    };
    let n = c.name.as_str();
    let mut out: Vec<Option<Template>> = Vec::new();
    match c.ecosystem {
        Ecosystem::Maven => {
            let Some((g, a)) = n.split_once(':') else {
                return Vec::new();
            };
            let label = atom(&pats, "bazel_label");
            let (ga, ag) = (bounded(&esc(a)), bounded(&esc(g)));
            out.push(t(
                "declarations",
                MAVEN_DECL,
                vec![
                    any(&[Some(ga.clone()), label.clone()]),
                    any(&[Some(ag.clone()), label]),
                ],
                true,
            ));
            if tool == "lf_deps_resolved_versions" {
                out.push(t(
                    "version_carriers",
                    VERSION_CARRIERS,
                    vec![any(&[
                        atom(&pats, "version_property"),
                        atom(&pats, "catalog_version_key"),
                    ])],
                    true,
                ));
            }
            out.push(t(
                "lockfiles",
                MAVEN_LOCKS,
                vec![atom(&pats, "group_artifact")],
                true,
            ));
            let name = if short_or_generic(a) {
                ag
            } else {
                format!("(?:{ag}|{ga})")
            };
            out.push(t(
                "boms_catalogs",
                MAVEN_BOMS,
                vec![Some(name), Some(BOM_MARKER.to_string())],
                true,
            ));
        }
        Ecosystem::Npm => {
            let q = atom(&pats, "quoted_name");
            out.push(t(
                "declarations",
                NPM_DECL,
                vec![any(&[q.clone(), atom(&pats, "import")])],
                true,
            ));
            out.push(t(
                "lockfiles",
                NPM_LOCKS,
                vec![any(&[q, atom(&pats, "lockfile_name_at")])],
                true,
            ));
        }
        Ecosystem::Go => {
            let m = atom(&pats, "module_path");
            out.push(t(
                "declarations",
                GO_DECL,
                vec![any(&[m.clone(), atom(&pats, "import_path_prefix")])],
                true,
            ));
            out.push(t("lockfiles", GO_LOCKS, vec![m], true));
        }
        Ecosystem::Pypi => {
            let k = atom(&pats, "quoted_or_key");
            out.push(t(
                "declarations",
                PYPI_DECL,
                vec![any(&[atom(&pats, "requirement_line"), k.clone()])],
                false,
            ));
            out.push(t("lockfiles", PYPI_LOCKS, vec![k], false));
        }
        Ecosystem::Cargo => {
            let a = atom(&pats, "crate_key_or_name");
            out.push(t("declarations", CARGO_DECL, vec![a.clone()], true));
            out.push(t("lockfiles", CARGO_LOCKS, vec![a], true));
        }
        Ecosystem::Nuget => {
            let a = atom(&pats, "package_id");
            out.push(t("declarations", NUGET_DECL, vec![a.clone()], false));
            out.push(t("lockfiles", NUGET_LOCKS, vec![a], false));
        }
        Ecosystem::GitSubmodule => {
            out.push(t(
                "declarations",
                GITMODULES,
                vec![atom(&pats, "url_path")],
                true,
            ));
        }
        Ecosystem::Bazel => {
            let a = atom(&pats, "module_name");
            out.push(t("declarations", BAZEL, vec![a.clone()], true));
            out.push(t("lockfiles", BAZEL_LOCKS, vec![a], true));
        }
    }
    out.into_iter().flatten().collect()
}

/// Template 5: template 1's atoms in any file.
pub fn unparsed(tool: &str, c: &Coordinate) -> Option<Template> {
    templates(tool, c)
        .into_iter()
        .find(|t| t.id == "declarations")
        .map(|t| Template {
            id: "unparsed_manifests",
            classes: None,
            ..t
        })
}

/// The visible repos where the (whole, post-ACL) graph answer reports
/// unparsed constraints, unresolved build versions or capped facts.
pub fn gap_repos(results: &Value, skipped: &[crate::meta::Skipped]) -> BTreeSet<String> {
    let mut out = BTreeSet::new();
    for sk in skipped {
        if matches!(sk.reason, "no_visible_default" | "unknown_ref") {
            continue;
        }
        if let Some(r) = &sk.scope.repo {
            out.insert(r.clone());
        }
    }
    let rows = |k: &str| {
        results[k]
            .as_array()
            .map(|a| a.iter().collect::<Vec<_>>())
            .unwrap_or_default()
    };
    for r in rows("results") {
        let unparsed = r["declared"]
            .as_array()
            .is_some_and(|d| d.iter().any(|f| f["parsed"] == json!(false)));
        let unresolved = r["resolved"]["kind"] == "unresolved";
        if unparsed || unresolved {
            if let Some(repo) = r["repo"].as_str() {
                out.insert(repo.to_string());
            }
        }
    }
    for r in rows("unresolved") {
        if let Some(repo) = r["repo"].as_str() {
            out.insert(repo.to_string());
        }
    }
    out
}

/// One suggested `search_code` call.
fn search_call(t: &Template, refs: Option<&Value>, repos: Option<&[String]>) -> Value {
    let mut a = json!({"query": t.query(), "syntax": "zoekt", "mode": "repo_counts"});
    if let Some(repos) = repos {
        a["scope"] = json!({"repos": repos});
    }
    if let Some(refs) = refs {
        a["refs"] = refs.clone();
    }
    json!({"tool": "search_code", "arguments": a, "covers": covers(t.id)})
}

/// The `follow_up` value for a coordinate tool.
pub fn for_coordinate(
    tool: &str,
    c: &Coordinate,
    refs: Option<&Value>,
    gaps: &BTreeSet<String>,
) -> Value {
    let mut calls: Vec<Value> = templates(tool, c)
        .iter()
        .map(|t| search_call(t, refs, None))
        .collect();
    if !gaps.is_empty()
        && let Some(t) = unparsed(tool, c)
    {
        let repos: Vec<String> = gaps.iter().take(MAX_SCOPED_REPOS).cloned().collect();
        let mut call = search_call(&t, refs, Some(&repos));
        if gaps.len() > MAX_SCOPED_REPOS {
            call["covers"] = json!(format!(
                "{} (first {MAX_SCOPED_REPOS} of {})",
                covers(t.id),
                gaps.len()
            ));
        }
        calls.push(call);
    }
    finish(calls, None)
}

/// The `follow_up` value for `lf_deps_impact` on `repo`, which publishes
/// `coords` (visible, sorted).
pub fn for_impact(repo: &str, coords: &[String]) -> Value {
    let mut calls = Vec::new();
    for c in coords {
        let Ok(parsed) = lanternfish_deps::query::parse_coordinate(c) else {
            continue;
        };
        if let Some(t) = templates("lf_deps_impact", &parsed)
            .into_iter()
            .find(|t| t.id == "declarations")
        {
            let mut call = search_call(&t, None, None);
            call["coordinate"] = json!(c);
            calls.push(call);
        }
    }
    finish(calls, Some(repo))
}

/// Cap the list (§4.1): past [`MAX_CALLS`], keep the first `MAX_CALLS - 1`
/// and end with a `lf_deps_publishes` call for impact, or the first
/// `MAX_CALLS` otherwise; never silently: `calls_total` and `omitted`.
fn finish(mut calls: Vec<Value>, impact_repo: Option<&str>) -> Value {
    let total = calls.len();
    if total > MAX_CALLS {
        match impact_repo {
            Some(repo) => {
                calls.truncate(MAX_CALLS - 1);
                calls.push(
                    json!({"tool": "lf_deps_publishes", "arguments": {"repo": repo},
                                  "covers": covers("publishes")}),
                );
            }
            None => calls.truncate(MAX_CALLS),
        }
    }
    let mut v = json!({"required": true, "why": WHY, "calls": calls,
                       "calls_total": total, "omitted": 0});
    while serde_json::to_vec(&v).map_or(0, |b| b.len()) > MAX_FOLLOWUP_BYTES {
        match v["calls"].as_array_mut() {
            Some(a) if !a.is_empty() => {
                a.pop();
            }
            _ => break,
        }
    }
    let shown = v["calls"]
        .as_array()
        .map(|a| a.iter().filter(|c| c["tool"] == "search_code").count())
        .unwrap_or(0);
    v["omitted"] = json!(total.saturating_sub(shown));
    v
}

/// The concise text of `follow_up`.
pub fn text(fu: &Value) -> String {
    let mut out = vec![HEADER.to_string()];
    if let Some(calls) = fu["calls"].as_array() {
        for (i, c) in calls.iter().enumerate() {
            out.push(format!(
                "{}. {} {}",
                i + 1,
                c["tool"].as_str().unwrap_or(""),
                one_line_json(&serde_json::to_string(&c["arguments"]).unwrap_or_default())
            ));
        }
    }
    let omitted = fu["omitted"].as_u64().unwrap_or(0);
    if omitted > 0 {
        out.push(format!(
            "{AT_OMITTED}{omitted} of {} searches not listed: the list is capped)",
            fu["calls_total"].as_u64().unwrap_or(0)
        ));
    }
    out.join("\n")
}

/// Call a followup tool for `p` (design deps-experiment §4).
pub fn call(
    core: &Core,
    db: &DepsDb,
    p: &Principal,
    tool: &str,
    args: &Value,
) -> Result<Value, ToolError> {
    let (mut g, ctx) = deps::graph(core, db, p, tool, args, None, false)?;
    let Some(ctx) = ctx else {
        return Err(crate::oplog::internal_at("deps.followup", "invariant"));
    };
    let ctx = &ctx;
    let fu = match tool {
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
            let id = pubs.results["repo"].as_str().unwrap_or(repo).to_string();
            for_impact(&id, &coords)
        }
        _ => {
            let (full, _) = deps::graph(core, db, p, tool, args, Some(ctx), true)?;
            let c = args
                .get("coordinate")
                .and_then(Value::as_str)
                .and_then(|s| lanternfish_deps::query::parse_coordinate(s).ok())
                .ok_or_else(|| crate::oplog::internal_at("deps.followup", "invariant"))?;
            let refs = if tool == "lf_deps_resolved_versions" {
                args.get("refs").filter(|v| !v.is_null())
            } else {
                None
            };
            let gaps = gap_repos(&full.results, &full.skipped);
            for_coordinate(tool, &c, refs, &gaps)
        }
    };
    // Section A as deps1 caps it, less the room the follow-up list takes, so
    // the structured caps can never cut the list; then section A is cut
    // further until the whole text (concise text plus envelope facts, or
    // the pretty JSON) fits the text cap uncut, since the text cut removes
    // the end, where the list is. A cut deps1 would not have made is
    // flagged (instrument).
    let mut fu = fu;
    let f_struct = serde_json::to_vec(&fu).map_or(0, |b| b.len());
    let f_pretty = serde_json::to_string_pretty(&json!({"ok": {"results": {"follow_up": &fu}}}))
        .map_or(0, |s| s.len());
    let caps = deps::Caps {
        concise: deps::MAX_CONCISE_BYTES,
        structured: deps::MAX_STRUCTURED_BYTES.saturating_sub(f_struct),
        detailed: deps::MAX_RESULT_BYTES.saturating_sub(f_pretty),
    };
    let concise = args.get("response_format").and_then(Value::as_str) != Some("detailed");
    let mut probe = g.results.clone();
    let cut_by_deps1 = deps::cap_results(&mut probe, g.lists, concise.then_some(tool), deps::CAPS);
    let (reason, cut) = deps::reason(&mut g, tool, args, caps, ctx.names_every_cut());
    fu["section_a_cut_by_followup_cap"] = json!(cut && !cut_by_deps1);
    let mut results = g.results;
    if let Some(o) = results.as_object_mut() {
        o.insert("follow_up".into(), fu);
    }
    let (incomplete, skipped) = (g.incomplete, g.skipped);
    let build = |r: &Value, a_fit: bool, _: bool| -> Result<Value, ToolError> {
        let mut r = r.clone();
        let mut reason = reason.clone();
        if a_fit {
            r["follow_up"]["section_a_cut_by_followup_cap"] = json!(!cut_by_deps1);
            if reason.as_ref().is_none_or(|t| t.kind == Truncation::KLimit) {
                reason = Some(TruncationReason {
                    also: Vec::new(),
                    kind: Truncation::Cap,
                    hint: Some(
                        "response size cap: graph rows were cut so the follow-up list fits; \
                         lower limit"
                            .into(),
                    ),
                });
            }
        }
        serde_json::to_value(Envelope::of(
            ctx,
            reason.is_none() && !incomplete,
            reason,
            skipped.clone(),
            r,
        ))
        .map_err(|_| ToolError::internal())
    };
    deps::fit_text(tool, args, &mut results, g.lists, None, &build)
}

/// Whether `tool` is one the followup arm extends.
pub fn extends(tool: &str) -> bool {
    FOLLOWUP_TOOLS.contains(&tool)
}

/// The blake3 of the followup rule table: the class tables, the fixed
/// phrases and caps, the union rule digest (whose aliases it reuses), and
/// the templates of one synthetic coordinate per ecosystem. Recorded in
/// the batch manifest (§5).
pub fn rules_digest() -> String {
    let mut h = blake3::Hasher::new();
    h.update(deps_union::rules_digest().as_bytes());
    for (name, classes) in RULES {
        h.update(name.as_bytes());
        for (c, re) in *classes {
            h.update(format!("\0{c}\0{re}").as_bytes());
        }
        h.update(b"\n");
    }
    for (k, v) in COVERS {
        h.update(format!("{k}\0{v}\n").as_bytes());
    }
    h.update(
        format!(
            "{MAX_CALLS}\0{MAX_SCOPED_REPOS}\0{MAX_FOLLOWUP_BYTES}\0{WHY}\0{HEADER}\0{BOM_MARKER}\n"
        )
        .as_bytes(),
    );
    for c in deps_union::SYNTHETIC {
        let Ok(c) = lanternfish_deps::query::parse_coordinate(c) else {
            continue;
        };
        for tool in FOLLOWUP_TOOLS {
            for t in templates(tool, &c).iter().chain(unparsed(tool, &c).iter()) {
                h.update(format!("{tool}\0{}\0{}\n", t.id, t.query()).as_bytes());
            }
        }
    }
    h.finalize().to_hex().to_string()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::search_code::{SearchCodeArgs, compile};
    use lanternfish_deps::query::parse_coordinate;

    const COORDS: [&str; 11] = [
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
    ];

    fn all_calls(fu: &Value) -> Vec<Value> {
        fu["calls"].as_array().unwrap().clone()
    }

    #[test]
    fn every_call_is_a_valid_search_code_call() {
        let gaps: BTreeSet<String> = ["h/a".to_string()].into();
        for c in COORDS {
            let parsed = parse_coordinate(c).unwrap();
            for tool in ["lf_deps_dependents", "lf_deps_resolved_versions"] {
                let fu = for_coordinate(tool, &parsed, Some(&json!(["refs/heads/*"])), &gaps);
                let calls = all_calls(&fu);
                assert!(!calls.is_empty(), "{c} {tool}");
                assert!(calls.len() <= MAX_CALLS, "{c} {tool}: {}", calls.len());
                assert_eq!(fu["omitted"], json!(0), "{c} {tool}");
                for call in calls {
                    assert_eq!(call["tool"], "search_code");
                    let a: SearchCodeArgs = serde_json::from_value(call["arguments"].clone())
                        .unwrap_or_else(|e| panic!("{c}: {e}: {call}"));
                    compile(&a).unwrap_or_else(|e| panic!("{c}: {e:?}: {call}"));
                    assert!(!call["covers"].as_str().unwrap().is_empty());
                }
            }
        }
    }

    #[test]
    fn maven_resolved_versions_fills_all_five_templates_in_order() {
        let c = parse_coordinate("maven:com.example:widget-core").unwrap();
        let gaps: BTreeSet<String> = ["h/b".to_string()].into();
        let fu = for_coordinate("lf_deps_resolved_versions", &c, None, &gaps);
        let covers: Vec<&str> = fu["calls"]
            .as_array()
            .unwrap()
            .iter()
            .map(|c| c["covers"].as_str().unwrap())
            .collect();
        let want: Vec<&str> = COVERS[..5].iter().map(|(_, v)| *v).collect();
        assert_eq!(covers, want);
        assert_eq!(
            fu["calls"][4]["arguments"]["scope"],
            json!({"repos": ["h/b"]})
        );
        // dependents has no version-carrier template.
        let d = for_coordinate("lf_deps_dependents", &c, None, &BTreeSet::new());
        assert_eq!(d["calls"].as_array().unwrap().len(), 3);
    }

    #[test]
    fn the_unparsed_call_is_cut_at_twenty_repos_and_says_so() {
        let c = parse_coordinate("npm:left-pad").unwrap();
        let gaps: BTreeSet<String> = (0..25).map(|i| format!("h/r{i:02}")).collect();
        let fu = for_coordinate("lf_deps_dependents", &c, None, &gaps);
        let last = fu["calls"].as_array().unwrap().last().unwrap().clone();
        assert_eq!(
            last["arguments"]["scope"]["repos"]
                .as_array()
                .unwrap()
                .len(),
            20
        );
        assert!(
            last["covers"]
                .as_str()
                .unwrap()
                .ends_with("(first 20 of 25)")
        );
    }

    #[test]
    fn impact_overflow_ends_with_a_publishes_call() {
        let coords: Vec<String> = (0..7).map(|i| format!("npm:pkg-{i}")).collect();
        let fu = for_impact("h/lib", &coords);
        let calls = all_calls(&fu);
        assert_eq!(calls.len(), MAX_CALLS);
        assert_eq!(fu["calls_total"], json!(7));
        assert_eq!(fu["omitted"], json!(3));
        assert_eq!(
            calls[4],
            json!({"tool": "lf_deps_publishes", "arguments": {"repo": "h/lib"},
                   "covers": covers("publishes")})
        );
        for c in &calls[..4] {
            assert_eq!(c["tool"], "search_code");
        }
        let few = for_impact("h/lib", &coords[..3]);
        assert_eq!(all_calls(&few).len(), 3);
        assert_eq!(few["omitted"], json!(0));
    }

    #[test]
    fn generic_artifacts_are_not_swept_alone_in_boms() {
        let c = parse_coordinate("maven:org.acme:core").unwrap();
        let t = templates("lf_deps_dependents", &c);
        let bom = t.iter().find(|t| t.id == "boms_catalogs").unwrap();
        assert!(!bom.atoms[0].contains("core"), "{}", bom.atoms[0]);
    }

    #[test]
    fn the_text_lists_every_call() {
        let c = parse_coordinate("maven:com.example:widget").unwrap();
        let fu = for_coordinate("lf_deps_dependents", &c, None, &BTreeSet::new());
        let t = text(&fu);
        assert!(t.starts_with(HEADER));
        assert_eq!(t.lines().count(), 1 + fu["calls"].as_array().unwrap().len());
        assert!(t.contains("\n1. search_code {"));
    }

    #[test]
    fn the_digest_is_stable() {
        assert_eq!(rules_digest(), rules_digest());
        assert_ne!(rules_digest(), deps_union::rules_digest());
    }
}
