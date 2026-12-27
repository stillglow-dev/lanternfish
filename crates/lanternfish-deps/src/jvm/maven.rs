//! Maven: `pom.xml` with parent inheritance, `${property}` interpolation,
//! `dependencyManagement` (including `import`-scoped BOMs), `<modules>`
//! aggregation, scopes and `optional`. Parents are looked up inside the
//! snapshot first (`relativePath`, then `group:artifact`), then in an
//! optional corpus-wide [`PomIndex`].

use std::collections::{BTreeMap, HashMap, HashSet};

pub(crate) mod tools;

use super::{Out, at, dep, join, maven_coord, version_constraint, xml};
use crate::facts::maven::{
    CONFIG, Configs, MODEL, MavenConfig, SETTINGS, is_built_in, is_of_the_model, is_same_version,
};
use crate::model::{
    BasisFact, BuildSystem, Confidence, DepSource, DiagCode, Diagnostic, Ecosystem, Module,
    ModuleIdx, ModuleRole, Provenance, Publication, Published, PublishedForm, PublishedHow,
    Resolution, Scope, Severity, SnapshotId, published_why as why,
};
use crate::parser::{Limits, ParseInput, SourceFile, basename, classify_role, dirname};
use crate::work::step;
use tools::{ToolOf, build_classpath, clashes, files_of, has_other_spelling, spelled};

/// Interpolated strings longer than this stop expanding (property bombs).
const MAX_INTERP_LEN: usize = 64 * 1024;

/// A `<dependency>` or `<plugin>` as written.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RawDep {
    /// `groupId`, verbatim.
    pub group: Option<String>,
    /// `artifactId`, verbatim.
    pub artifact: Option<String>,
    /// `version`, verbatim.
    pub version: Option<String>,
    /// `scope`, verbatim.
    pub scope: Option<String>,
    /// `type`, verbatim.
    pub kind: Option<String>,
    /// `classifier`, verbatim, also when it is empty.
    pub classifier: Option<String>,
    /// `optional`, verbatim.
    pub optional: Option<String>,
    /// Line of the element.
    pub line: u32,
    /// Declared inside a `<profile>`.
    pub in_profile: bool,
    /// Which of [`PomModel::profiles`] that is.
    pub profile: Option<usize>,
    /// What the build runs with: where that stands.
    pub tool: Option<ToolOf>,
}

impl RawDep {
    /// Its type and classifier as Maven compares them in two POMs.
    fn spelled(&self) -> String {
        spelled(self.kind.as_deref(), self.classifier.as_deref())
    }

    /// Whether a property is in what names it.
    fn is_computed(&self) -> bool {
        let name = [&self.group, &self.artifact, &self.kind, &self.classifier];
        let plugin = self.tool.as_ref().and_then(|t| t.plugin.as_ref());
        let of_plugin = plugin.is_some_and(|(g, a)| g.contains("${") || a.contains("${"));
        let mut name = name.into_iter().flatten();
        name.any(|s| s.contains("${")) || of_plugin
    }

    /// Whether a parent that is not here can write the same in another way, or
    /// have what stands above it.
    fn hangs_on_parents(&self) -> bool {
        let tool = self.tool.as_ref();
        let below = tool.is_some_and(|t| t.managed);
        below || self.is_computed() || tool.is_some_and(ToolOf::is_merged)
    }
}

/// What a `<profile>` gives the rest of the model.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Profile {
    /// `id`.
    pub id: String,
    /// It can be active without `-P`: its `<activation>` has
    /// `activeByDefault=true` or any condition.
    pub auto: bool,
    /// `<properties>` in order.
    pub properties: Vec<(String, String)>,
}

/// A build plugin that rewrites the published POM (§7.3 of
/// `serving-incremental.md`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Rewriter {
    /// `maven-shade-plugin`: a dependency-reduced POM drops shaded artifacts.
    Shade,
    /// `flatten-maven-plugin`: the flattened POM replaces the project's.
    Flatten,
}

/// The literal, publishing-relevant part of one shade or flatten
/// `<configuration>` (verbatim, uninterpolated).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RewriteCfg {
    /// `createDependencyReducedPom`.
    pub reduced_pom: Option<String>,
    /// `shadedArtifactAttached`.
    pub attached: Option<String>,
    /// `artifactSet/includes/include`.
    pub includes: Option<Vec<String>>,
    /// `artifactSet/excludes/exclude`.
    pub excludes: Option<Vec<String>>,
    /// flatten `pomElements/dependencies`.
    pub pom_dependencies: Option<String>,
    /// flatten `flattenMode`.
    pub flatten_mode: Option<String>,
}

impl RewriteCfg {
    /// `over`'s fields where set, else `self`'s (execution over plugin).
    fn overlay(&self, over: &RewriteCfg) -> RewriteCfg {
        RewriteCfg {
            reduced_pom: over.reduced_pom.clone().or(self.reduced_pom.clone()),
            attached: over.attached.clone().or(self.attached.clone()),
            includes: over.includes.clone().or(self.includes.clone()),
            excludes: over.excludes.clone().or(self.excludes.clone()),
            pom_dependencies: over
                .pom_dependencies
                .clone()
                .or(self.pom_dependencies.clone()),
            flatten_mode: over.flatten_mode.clone().or(self.flatten_mode.clone()),
        }
    }

    fn computed(&self) -> bool {
        let opt = |o: &Option<String>| o.as_deref().is_some_and(|v| v.contains("${"));
        let list = |o: &Option<Vec<String>>| {
            o.as_ref()
                .is_some_and(|v| v.iter().any(|x| x.contains("${")))
        };
        opt(&self.reduced_pom)
            || opt(&self.attached)
            || list(&self.includes)
            || list(&self.excludes)
            || opt(&self.pom_dependencies)
            || opt(&self.flatten_mode)
    }
}

/// One `<execution>` of a rewriting plugin.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RewriteExec {
    /// `<phase>`.
    pub phase: Option<String>,
    /// `<goals><goal>`.
    pub goals: Vec<String>,
    /// Its own `<configuration>`.
    pub cfg: RewriteCfg,
}

/// A shade or flatten plugin declaration.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RewriterDecl {
    /// Which plugin.
    pub kind: Rewriter,
    /// Line of its `artifactId`.
    pub line: u32,
    /// Declared inside a `<profile>`.
    pub in_profile: bool,
    /// Declared under `<pluginManagement>` (configures, does not run).
    pub managed: bool,
    /// `<inherited>`, verbatim.
    pub inherited: Option<String>,
    /// Plugin-level `<configuration>`.
    pub cfg: RewriteCfg,
    /// `<executions>`.
    pub executions: Vec<RewriteExec>,
}

/// A `<parent>` reference.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ParentRef {
    /// `groupId`.
    pub group: String,
    /// `artifactId`.
    pub artifact: String,
    /// `version`.
    pub version: Option<String>,
    /// `relativePath`: `None` when absent (Maven's default `../pom.xml`),
    /// `Some("")` for an explicit empty element (no local lookup).
    pub relative_path: Option<String>,
    /// Line of the element.
    pub line: u32,
}

/// The parts of one POM the graph needs, uninterpolated.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PomModel {
    /// Path in its snapshot.
    pub path: String,
    /// Blob id.
    pub blob_oid: String,
    /// Line of `<project>`.
    pub line: u32,
    /// Own `groupId`.
    pub group: Option<String>,
    /// Own `artifactId`.
    pub artifact: Option<String>,
    /// Own `version`.
    pub version: Option<String>,
    /// `packaging`.
    pub packaging: Option<String>,
    /// `<parent>`.
    pub parent: Option<ParentRef>,
    /// `<properties>` in order.
    pub properties: Vec<(String, String)>,
    /// `<profiles>` in order.
    pub profiles: Vec<Profile>,
    /// `<dependencyManagement><dependencies>` (profiles included).
    pub managed: Vec<RawDep>,
    /// `<dependencies>` (profiles included).
    pub deps: Vec<RawDep>,
    /// `<build><plugins>` (profiles included).
    pub plugins: Vec<RawDep>,
    /// What the build itself runs with, profiles included: the
    /// `<dependencies>` of a plugin, the annotation processors it is
    /// configured with (both in `<pluginManagement>` too), and
    /// `<build><extensions>`.
    pub plugin_deps: Vec<RawDep>,
    /// `<reporting><plugins>` (profiles included). Kept apart from
    /// `plugins`, which also feeds publication detection.
    pub report_plugins: Vec<RawDep>,
    /// `<modules>` entries with their lines (profiles included).
    pub modules: Vec<(String, u32)>,
    /// Shade and flatten declarations (`<plugins>` and `<pluginManagement>`,
    /// profiles included and marked).
    pub rewriters: Vec<RewriterDecl>,
    /// A build extension: a plugin with `<extensions>` (other than a
    /// literal `false`) or a `<build><extensions>` entry, profiles included.
    pub extensions: bool,
    /// Line of the first entity that may stand for a declaration.
    pub entity: Option<u32>,
}

impl PomModel {
    /// `groupId`, falling back to the parent's.
    pub fn group_or_parent(&self) -> Option<&str> {
        self.group
            .as_deref()
            .or(self.parent.as_ref().map(|p| p.group.as_str()))
    }

    /// `version`, falling back to the parent's.
    pub fn version_or_parent(&self) -> Option<&str> {
        self.version
            .as_deref()
            .or(self.parent.as_ref().and_then(|p| p.version.as_deref()))
    }

    /// `(group, artifact)` interpolated with this POM's own properties only.
    fn key(&self, limits: &Limits) -> Option<(String, String)> {
        let props: HashMap<String, String> = self.properties.iter().cloned().collect();
        let g = interp(self.group_or_parent()?, &props, limits.max_indirection).value;
        let a = interp(self.artifact.as_deref()?, &props, limits.max_indirection).value;
        Some((g, a))
    }
}

fn raw_dep(e: &xml::Element, default_group: Option<&str>) -> RawDep {
    RawDep {
        group: e
            .text_of("groupId")
            .map(str::to_string)
            .or(default_group.map(str::to_string)),
        artifact: e.text_of("artifactId").map(str::to_string),
        version: e.text_of("version").map(str::to_string),
        scope: e.text_of("scope").map(str::to_string),
        kind: e.text_of("type").map(str::to_string),
        classifier: e.child("classifier").map(|c| c.text.trim().to_string()),
        optional: e.text_of("optional").map(str::to_string),
        line: artifact_line(e),
        in_profile: false,
        profile: None,
        tool: None,
    }
}

fn texts(e: Option<&xml::Element>, item: &str) -> Option<Vec<String>> {
    e.map(|e| {
        e.children_named(item)
            .map(|c| c.text.trim().to_string())
            .filter(|t| !t.is_empty())
            .collect()
    })
}

fn rewrite_cfg(c: Option<&xml::Element>) -> RewriteCfg {
    let Some(c) = c else {
        return RewriteCfg::default();
    };
    RewriteCfg {
        reduced_pom: c.text_of("createDependencyReducedPom").map(str::to_string),
        attached: c.text_of("shadedArtifactAttached").map(str::to_string),
        includes: texts(c.path(&["artifactSet", "includes"]), "include"),
        excludes: texts(c.path(&["artifactSet", "excludes"]), "exclude"),
        pom_dependencies: c
            .path(&["pomElements", "dependencies"])
            .map(|d| d.text.trim().to_string()),
        flatten_mode: c.text_of("flattenMode").map(str::to_string),
    }
}

fn rewriter_decl(p: &xml::Element, in_profile: bool, managed: bool) -> Option<RewriterDecl> {
    let kind = match p.text_of("artifactId")? {
        "maven-shade-plugin" => Rewriter::Shade,
        "flatten-maven-plugin" => Rewriter::Flatten,
        _ => return None,
    };
    let executions = p
        .child("executions")
        .map(|es| {
            es.children_named("execution")
                .map(|x| RewriteExec {
                    phase: x.text_of("phase").map(str::to_string),
                    goals: texts(x.child("goals"), "goal").unwrap_or_default(),
                    cfg: rewrite_cfg(x.child("configuration")),
                })
                .collect()
        })
        .unwrap_or_default();
    Some(RewriterDecl {
        kind,
        line: artifact_line(p),
        in_profile,
        managed,
        inherited: p.text_of("inherited").map(str::to_string),
        cfg: rewrite_cfg(p.child("configuration")),
        executions,
    })
}

/// The line of `e`'s `<artifactId>` child: the line that names the
/// coordinate (`e`'s own start tag when it has none).
fn artifact_line(e: &xml::Element) -> u32 {
    e.child("artifactId").map_or(e.line, |a| a.line)
}

/// The line of the first entity below `e` that may stand for a declaration,
/// or for a part of one other than its version. Only the elements that a
/// name is read from are looked into: an entity in a description, a version
/// or a property is no declaration. (What a property gives is checked where
/// a name uses it.)
fn entity_line(e: &xml::Element) -> Option<u32> {
    crate::work::step(1);
    // An entity can only stand for whole elements, so it cannot reach out of
    // the element it is in.
    let inside: &[&str] = match e.name.as_str() {
        "project" | "profile" => &[
            "parent",
            "dependencies",
            "dependencyManagement",
            "properties",
            "build",
            "reporting",
            "modules",
            "profiles",
        ],
        "dependencyManagement" => &["dependencies"],
        "build" => &["plugins", "pluginManagement", "extensions"],
        "pluginManagement" | "reporting" => &["plugins"],
        "plugin" => {
            // The configuration of these plugins names packages, or changes
            // which ones are published.
            const CONFIGURED: [&str; 3] = [
                "maven-compiler-plugin",
                "maven-shade-plugin",
                "flatten-maven-plugin",
            ];
            let id = e.text_of("artifactId").unwrap_or("");
            if CONFIGURED.contains(&id) || xml::entity_at(id).is_some() {
                &[
                    "groupId",
                    "artifactId",
                    "dependencies",
                    "executions",
                    "configuration",
                ]
            } else {
                &["groupId", "artifactId", "dependencies"]
            }
        }
        "properties" => &[],
        "executions" => &["execution"],
        "execution" => &["phase", "goals", "configuration"],
        "configuration" => &[
            "annotationProcessorPaths",
            "createDependencyReducedPom",
            "shadedArtifactAttached",
            "artifactSet",
            "pomElements",
            "flattenMode",
        ],
        "dependencies"
        | "plugins"
        | "extensions"
        | "modules"
        | "profiles"
        | "goals"
        | "annotationProcessorPaths"
        | "artifactSet"
        | "includes"
        | "excludes"
        | "pomElements" => {
            return e.entity.or_else(|| e.children.iter().find_map(entity_line));
        }
        // A dependency, a parent, an extension, a processor path, and text.
        _ => &["groupId", "artifactId", "scope", "optional"],
    };
    e.entity.or_else(|| {
        e.children
            .iter()
            .filter(|c| inside.contains(&c.name.as_str()))
            .find_map(entity_line)
    })
}

/// Collect deps / managed / plugins / modules from `<project>` or `<profile>`.
fn collect_section(e: &xml::Element, m: &mut PomModel, profile: Option<usize>) {
    let in_profile = profile.is_some();
    let raw_dep = |e: &xml::Element, group: Option<&str>| RawDep {
        in_profile,
        profile,
        ..raw_dep(e, group)
    };
    if let Some(ds) = e.child("dependencies") {
        m.deps
            .extend(ds.children_named("dependency").map(|d| raw_dep(d, None)));
    }
    if let Some(ps) = e.path(&["build", "plugins"]) {
        for p in ps.children_named("plugin") {
            m.rewriters.extend(rewriter_decl(p, in_profile, false));
            if p.text_of("extensions").is_some_and(|x| x != "false") {
                m.extensions = true;
            }
        }
    }
    if let Some(ps) = e.path(&["build", "pluginManagement", "plugins"]) {
        for p in ps.children_named("plugin") {
            m.rewriters.extend(rewriter_decl(p, in_profile, true));
        }
    }
    if e.path(&["build", "extensions"])
        .is_some_and(|x| x.children_named("extension").next().is_some())
    {
        m.extensions = true;
    }
    if let Some(ds) = e.path(&["dependencyManagement", "dependencies"]) {
        m.managed
            .extend(ds.children_named("dependency").map(|d| raw_dep(d, None)));
    }
    if let Some(ps) = e.path(&["build", "plugins"]) {
        for p in ps.children_named("plugin") {
            m.plugins.push(raw_dep(p, Some("org.apache.maven.plugins")));
        }
    }
    let tools = build_classpath(e).into_iter();
    m.plugin_deps.extend(tools.map(|(d, of)| RawDep {
        tool: Some(of),
        ..raw_dep(d, None)
    }));
    // Report plugins have no `<dependencies>` of their own.
    if let Some(ps) = e.path(&["reporting", "plugins"]) {
        m.report_plugins.extend(
            ps.children_named("plugin")
                .map(|p| raw_dep(p, Some("org.apache.maven.plugins"))),
        );
    }
    if let Some(ms) = e.child("modules") {
        for c in ms.children_named("module") {
            let t = c.text.trim();
            if !t.is_empty() {
                m.modules.push((t.to_string(), c.line));
            }
        }
    }
}

/// Whether an `<activation>` can make its profile active without `-P`.
pub(crate) fn can_be_active(activation: &xml::Element) -> bool {
    activation
        .children
        .iter()
        .any(|c| c.name != "activeByDefault" || c.text.trim().eq_ignore_ascii_case("true"))
}

/// Parse one POM. Errors come back as a ready diagnostic.
pub fn parse_pom(
    path: &str,
    blob_oid: &str,
    text: &str,
    limits: &Limits,
) -> Result<PomModel, Diagnostic> {
    let root = xml::parse(text, limits.max_nesting, limits.max_facts_per_file).map_err(|e| {
        Diagnostic {
            provenance: Provenance {
                path: path.to_string(),
                line: Some(e.line),
                blob_oid: blob_oid.to_string(),
            },
            severity: Severity::Warn,
            code: if e.depth_cap {
                DiagCode::DepthCap
            } else {
                DiagCode::ParseError
            },
            message: e.message,
        }
    })?;
    if root.name != "project" {
        return Err(Diagnostic {
            provenance: Provenance {
                path: path.to_string(),
                line: Some(root.line),
                blob_oid: blob_oid.to_string(),
            },
            severity: Severity::Warn,
            code: DiagCode::ParseError,
            message: format!("root element is <{}>, not <project>", root.name),
        });
    }
    let mut m = PomModel {
        path: path.to_string(),
        blob_oid: blob_oid.to_string(),
        line: artifact_line(&root),
        group: root.text_of("groupId").map(str::to_string),
        artifact: root.text_of("artifactId").map(str::to_string),
        version: root.text_of("version").map(str::to_string),
        packaging: root.text_of("packaging").map(str::to_string),
        entity: entity_line(&root),
        ..PomModel::default()
    };
    if let Some(p) = root.child("parent") {
        if let (Some(g), Some(a)) = (p.text_of("groupId"), p.text_of("artifactId")) {
            m.parent = Some(ParentRef {
                group: g.to_string(),
                artifact: a.to_string(),
                version: p.text_of("version").map(str::to_string),
                relative_path: p.child("relativePath").map(|r| r.text.trim().to_string()),
                line: artifact_line(p),
            });
        }
    }
    let properties = |e: &xml::Element| -> Vec<(String, String)> {
        let of = e.child("properties").into_iter().flat_map(|p| &p.children);
        of.map(|c| (c.name.clone(), c.text.trim().to_string()))
            .collect()
    };
    m.properties = properties(&root);
    collect_section(&root, &mut m, None);
    if let Some(profiles) = root.child("profiles") {
        for p in profiles.children_named("profile") {
            let auto = p.child("activation").is_some_and(can_be_active);
            let i = m.profiles.len();
            m.profiles.push(Profile {
                id: p.text_of("id").unwrap_or("").to_string(),
                auto,
                properties: properties(p),
            });
            collect_section(p, &mut m, Some(i));
        }
    }
    Ok(m)
}

/// The result of interpolating one string.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Interp {
    pub value: String,
    /// Names of `${...}` references with no value.
    pub unresolved: Vec<String>,
    /// The indirection or length cap stopped expansion.
    pub capped: bool,
}

/// Expand `${name}` references from `props`, at most `max_depth` rounds.
pub(crate) fn interp(s: &str, props: &HashMap<String, String>, max_depth: usize) -> Interp {
    interp_with(s, |name| props.get(name).map(String::as_str), max_depth)
}

/// [`interp`] with the value of each name from `get`.
fn interp_with<'p>(s: &str, get: impl Fn(&str) -> Option<&'p str>, max_depth: usize) -> Interp {
    let mut cur = s.to_string();
    let mut unresolved: Vec<String> = Vec::new();
    for _ in 0..=max_depth {
        if !cur.contains("${") {
            return Interp {
                value: cur,
                unresolved,
                capped: false,
            };
        }
        let mut next = String::with_capacity(cur.len());
        let mut changed = false;
        let mut rest = cur.as_str();
        while let Some(i) = rest.find("${") {
            next.push_str(rest.get(..i).unwrap_or(""));
            let after = rest.get(i + 2..).unwrap_or("");
            let Some(end) = after.find('}') else {
                next.push_str(rest.get(i..).unwrap_or(""));
                rest = "";
                break;
            };
            let name = after.get(..end).unwrap_or("");
            match get(name) {
                Some(v) if next.len() + v.len() > MAX_INTERP_LEN => {
                    return Interp {
                        value: s.to_string(),
                        unresolved,
                        capped: true,
                    };
                }
                Some(v) => {
                    next.push_str(v);
                    changed = true;
                }
                None => {
                    if !unresolved.iter().any(|u| u == name) {
                        unresolved.push(name.to_string());
                    }
                    next.push_str("${");
                    next.push_str(name);
                    next.push('}');
                }
            }
            rest = after.get(end + 1..).unwrap_or("");
        }
        next.push_str(rest);
        if next.len() > MAX_INTERP_LEN {
            return Interp {
                value: s.to_string(),
                unresolved,
                capped: true,
            };
        }
        cur = next;
        if !changed {
            return Interp {
                value: cur,
                unresolved,
                capped: false,
            };
        }
    }
    Interp {
        value: cur,
        unresolved,
        capped: true,
    }
}

/// Every POM of a corpus, by `group:artifact`, for parents and BOMs that
/// live in another repo. Build it with [`PomIndex::add_snapshot`] over every
/// snapshot before running [`super::JvmCorpusParser`].
#[derive(Debug, Clone, Default)]
pub struct PomIndex {
    /// `(repo_id, ref_name, pom)`.
    poms: Vec<(String, String, PomModel)>,
    by_ga: HashMap<(String, String), Vec<usize>>,
}

/// Outcome of an index lookup.
enum Found<'a> {
    /// `(repo, ref, pom)`.
    One(&'a str, &'a str, &'a PomModel),
    Many(Vec<String>),
    None,
}

impl PomIndex {
    /// An empty index.
    pub fn new() -> Self {
        Self::default()
    }

    /// Add every parseable `pom.xml` among `files` (one snapshot's JVM files).
    pub fn add_snapshot(&mut self, snapshot: &SnapshotId, files: &[SourceFile], limits: &Limits) {
        for f in files {
            if basename(&f.path) != "pom.xml" {
                continue;
            }
            let Ok(text) = std::str::from_utf8(&f.bytes) else {
                continue;
            };
            if let Ok(m) = parse_pom(&f.path, &f.blob_oid, text, limits) {
                self.add_at(&snapshot.repo_id, &snapshot.ref_name, m, limits);
            }
        }
    }

    /// Add one parsed POM of `repo_id` (at an unnamed ref).
    pub fn add(&mut self, repo_id: &str, pom: PomModel, limits: &Limits) {
        self.add_at(repo_id, "", pom, limits);
    }

    /// Add one parsed POM of `repo_id` at `ref_name`.
    pub fn add_at(&mut self, repo_id: &str, ref_name: &str, pom: PomModel, limits: &Limits) {
        if let Some(key) = pom.key(limits) {
            self.by_ga.entry(key).or_default().push(self.poms.len());
            self.poms
                .push((repo_id.to_string(), ref_name.to_string(), pom));
        }
    }

    /// Number of POMs indexed.
    pub fn len(&self) -> usize {
        self.poms.len()
    }

    /// Whether the index is empty.
    pub fn is_empty(&self) -> bool {
        self.poms.is_empty()
    }

    /// Find `g:a` (preferring version `v`) outside `exclude_repo`, or
    /// inside `prefer_repo` first.
    fn find(
        &self,
        g: &str,
        a: &str,
        v: Option<&str>,
        exclude_repo: Option<&str>,
        prefer_repo: Option<&str>,
    ) -> Found<'_> {
        let Some(ids) = self.by_ga.get(&(g.to_string(), a.to_string())) else {
            return Found::None;
        };
        let cands: Vec<&(String, String, PomModel)> = ids
            .iter()
            .filter_map(|&i| self.poms.get(i))
            .filter(|(r, _, _)| Some(r.as_str()) != exclude_repo)
            .collect();
        if let Some(pr) = prefer_repo {
            if let Some((r, rf, p)) = cands.iter().find(|(r, _, _)| r == pr) {
                return Found::One(r, rf, p);
            }
        }
        let by_version: Vec<&&(String, String, PomModel)> = cands
            .iter()
            .filter(|(_, _, p)| v.is_some() && p.version_or_parent() == v)
            .collect();
        let pick = if by_version.is_empty() {
            cands.iter().collect::<Vec<_>>()
        } else {
            by_version
        };
        let mut repos: Vec<String> = pick.iter().map(|(r, _, _)| r.clone()).collect();
        repos.sort();
        repos.dedup();
        match (pick.first(), repos.len()) {
            (Some((r, rf, p)), 1) => Found::One(r, rf, p),
            (_, 0) => Found::None,
            _ => Found::Many(repos),
        }
    }
}

/// Where a POM in a resolved chain lives.
#[derive(Clone, Copy)]
enum Loc<'a> {
    /// Index into this snapshot's POMs.
    Local(usize),
    /// Another repo's POM from the index: `(repo, ref)`.
    Corpus(&'a str, &'a str),
}

/// One POM's inheritance chain, self first.
struct Chain<'a> {
    links: Vec<(Loc<'a>, &'a PomModel)>,
    /// The first parent that could not be found anywhere.
    missing_parent: Option<ParentRef>,
    /// Several corpus repos publish the parent.
    ambiguous_parent: Option<(ParentRef, Vec<String>)>,
    /// The first link that has another version than its child names: Maven
    /// looks for that one elsewhere.
    other: Option<usize>,
    capped: bool,
}

impl Chain<'_> {
    /// Why what the link `i` gives is not certain.
    fn doubt(&self, i: usize) -> Option<String> {
        let other = self.other.is_some_and(|o| i >= o);
        let link = self.links.get(i).filter(|_| other)?;
        let name = link.1.artifact.as_deref().unwrap_or("?");
        Some(format!("another version of the parent {name}"))
    }

    /// What stands above the links that are known: Maven has a parent there
    /// that is not here, or another one.
    fn open(&self) -> Option<String> {
        let missing = self.missing_parent.as_ref();
        let away = missing.or(self.ambiguous_parent.as_ref().map(|p| &p.0));
        away.map(|p| format!("the parent {}:{}, which is not here", p.group, p.artifact))
            .or_else(|| self.other.and_then(|i| self.doubt(i)))
            .or_else(|| self.capped.then(|| "a parent that is not read".into()))
    }
}

struct Ctx<'a> {
    snapshot: &'a SnapshotId,
    poms: &'a [PomModel],
    /// What the options of the build say, by the folder of the
    /// `.mvn/maven.config`, and which of these a local POM has.
    configs: &'a HashMap<&'a str, MavenConfig>,
    config_at: Vec<Option<&'a str>>,
    by_path: HashMap<&'a str, usize>,
    by_ga: HashMap<(String, String), Vec<usize>>,
    index: Option<&'a PomIndex>,
    limits: &'a Limits,
}

impl<'a> Ctx<'a> {
    fn local_by_ga(&self, g: &str, a: &str) -> Option<usize> {
        match self.by_ga.get(&(g.to_string(), a.to_string())) {
            Some(v) if v.len() == 1 => v.first().copied(),
            _ => None,
        }
    }

    /// Find the parent of `child` (at `loc`).
    fn parent_of(&self, loc: Loc<'a>, child: &'a PomModel, pr: &ParentRef) -> Found2<'a> {
        match loc {
            Loc::Local(_) => {
                let rel = pr.relative_path.as_deref().unwrap_or("../pom.xml");
                if !rel.is_empty() {
                    let target = if rel.ends_with(".xml") {
                        join(dirname(&child.path), rel)
                    } else {
                        join(dirname(&child.path), &format!("{rel}/pom.xml"))
                    };
                    if let Some(&i) = target.as_deref().and_then(|t| self.by_path.get(t)) {
                        if let Some(p) = self.poms.get(i) {
                            if p.key(self.limits) == Some((pr.group.clone(), pr.artifact.clone())) {
                                return Found2::Loc(Loc::Local(i), p);
                            }
                        }
                    }
                }
                if let Some(i) = self.local_by_ga(&pr.group, &pr.artifact) {
                    if let Some(p) = self.poms.get(i) {
                        return Found2::Loc(Loc::Local(i), p);
                    }
                }
                self.corpus(&pr.group, &pr.artifact, pr.version.as_deref(), None)
            }
            Loc::Corpus(repo, _) => {
                self.corpus(&pr.group, &pr.artifact, pr.version.as_deref(), Some(repo))
            }
        }
    }

    fn corpus(&self, g: &str, a: &str, v: Option<&str>, prefer: Option<&'a str>) -> Found2<'a> {
        let Some(index) = self.index else {
            return Found2::None;
        };
        match index.find(g, a, v, Some(&self.snapshot.repo_id), prefer) {
            Found::One(r, rf, p) => Found2::Loc(Loc::Corpus(r, rf), p),
            Found::Many(rs) => Found2::Many(rs),
            Found::None => Found2::None,
        }
    }

    /// What `.mvn/maven.config` says for the POM at `loc`.
    fn config(&self, loc: Loc<'a>) -> Option<&'a MavenConfig> {
        match loc {
            Loc::Local(i) => self.configs.get(self.config_at.get(i).copied().flatten()?),
            Loc::Corpus(..) => None,
        }
    }

    /// Whether `p`, at `loc`, has the version that the reference `pr` names,
    /// as far as both say it.
    fn is_version(&self, loc: Loc<'a>, p: &PomModel, pr: &ParentRef) -> bool {
        let (Some(want), Some(has)) = (pr.version.as_deref(), p.version_or_parent()) else {
            return true;
        };
        let own = p.properties.iter();
        let mut props: HashMap<&str, &str> = own.map(|(k, v)| (k.as_str(), v.as_str())).collect();
        if let Some(c) = self.config(loc) {
            let known = c.props.iter().filter(|p| !c.maybe.contains(&p.0));
            props.extend(known.map(|(k, v, _)| (k.as_str(), v.as_str())));
        }
        let max = self.limits.max_indirection;
        is_same_version(want, has, |s| {
            interp_with(s, |n| props.get(n).copied(), max).value
        })
    }

    fn chain(&self, start: Loc<'a>, pom: &'a PomModel) -> Chain<'a> {
        let mut c = Chain {
            links: vec![(start, pom)],
            missing_parent: None,
            ambiguous_parent: None,
            other: None,
            capped: false,
        };
        let mut seen: HashSet<*const PomModel> = HashSet::new();
        seen.insert(pom as *const PomModel);
        let (mut loc, mut cur) = (start, pom);
        while let Some(pr) = &cur.parent {
            if c.links.len() > self.limits.max_indirection {
                c.capped = true;
                break;
            }
            match self.parent_of(loc, cur, pr) {
                Found2::Loc(l, p) => {
                    if !seen.insert(p as *const PomModel) {
                        c.capped = true;
                        break;
                    }
                    if c.other.is_none() && !self.is_version(l, p, pr) {
                        c.other = Some(c.links.len());
                    }
                    c.links.push((l, p));
                    loc = l;
                    cur = p;
                }
                Found2::Many(rs) => {
                    c.ambiguous_parent = Some((pr.clone(), rs));
                    break;
                }
                Found2::None => {
                    c.missing_parent = Some(pr.clone());
                    break;
                }
            }
        }
        c
    }
}

enum Found2<'a> {
    Loc(Loc<'a>, &'a PomModel),
    Many(Vec<String>),
    None,
}

/// The key of an entry of `dependencyManagement`: group, artifact, and the
/// type and classifier when it is no plain jar.
type ManagedKey = (String, String, String);

/// The version that `dependencyManagement` gives.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Managed {
    /// Raw when it is of this chain, expanded when it is of a BOM, which has
    /// properties of its own. `None` when the entry has none: it stands above
    /// what comes later all the same.
    version: Option<String>,
    /// What can give it another version.
    doubt: Option<String>,
}

/// An import of a BOM.
struct BomRef {
    group: String,
    artifact: String,
    version: Option<String>,
    /// The profile it is in, and whether that can be active.
    by: Option<String>,
    auto: bool,
    /// What can make it the import of another BOM.
    doubt: Option<String>,
}

/// The group and the artifact of a name, as far as they are known.
type Vague = (Option<String>, Option<String>);

/// Most entries with a name that is not known that are compared with the
/// others. With more, no other is certain.
const MAX_VAGUE: usize = 32;

/// A dependency as it is written: group, artifact and variant.
type Written<'p> = (&'p str, &'p str, String);

/// Effective (inherited + interpolated) view of one POM.
struct Effective<'a> {
    /// The options of the build.
    config: Option<&'a MavenConfig>,
    /// The POM names a parent.
    has_parent: bool,
    props: HashMap<String, String>,
    /// The names in `props` that can have another value, and what gives them
    /// one.
    doubts: HashMap<String, String>,
    group: Option<String>,
    artifact: Option<String>,
    version: Option<String>,
    managed: BTreeMap<ManagedKey, Managed>,
    /// Those that the chain writes in two ways, with other versions.
    twice: HashSet<ManagedKey>,
    /// Corpus repo the parent chain reached, if any.
    corpus_parent: Option<String>,
    /// What can manage more than `managed` says, because it is not here: a
    /// parent or a BOM, also one that an imported BOM has. Direct entries
    /// stand above it, and everything that comes later does not. (One that
    /// writes the name with a property does not stand above a parent, see
    /// [`written_twice`]. That a parent which is not here writes it so,
    /// nothing says.) The same goes for a dependency.
    open: Option<String>,
    /// The entries whose name is not known, and what it hangs on.
    vague: Vec<(Vague, String)>,
    capped: bool,
}

/// Most imported BOMs followed for one POM.
const MAX_BOM_IMPORTS: usize = 256;

/// Most dependencies of parents with a computed name that are looked at for
/// one POM. One with more is noted.
const MAX_RENAMED: usize = 64;

/// Whether the profile `p` can be active: by itself, or with the `-P` of
/// `.mvn/maven.config`.
fn is_auto(p: &Profile, config: Option<&MavenConfig>) -> bool {
    p.auto || config.is_some_and(|c| c.profiles.contains(&p.id))
}

/// What says that a profile gives a value.
fn by_profile(p: &Profile) -> String {
    format!("profile {:?}", p.id)
}

/// The properties of a chain, the child's first, with those that a profile
/// which can be active may change. A profile stands above the POM it is in,
/// and below a child of that. What the child gives settles a name.
fn properties(
    chain: &Chain<'_>,
    config: Option<&MavenConfig>,
) -> (HashMap<String, String>, HashMap<String, String>) {
    let mut props: HashMap<String, String> = HashMap::new();
    let mut doubts: HashMap<String, String> = HashMap::new();
    for (i, (_, p)) in chain.links.iter().enumerate().rev() {
        let other = chain.doubt(i);
        for (k, v) in &p.properties {
            step(1);
            match &other {
                Some(by) => doubts.insert(k.clone(), by.clone()),
                None => doubts.remove(k),
            };
            props.insert(k.clone(), v.clone());
        }
        for profile in p.profiles.iter().filter(|p| is_auto(p, config)) {
            for (k, v) in &profile.properties {
                step(1);
                if props.get(k) != Some(v) {
                    doubts.insert(k.clone(), by_profile(profile));
                }
            }
        }
    }
    (props, doubts)
}

impl Effective<'_> {
    /// What the value of `s` hangs on that can have another one, for a
    /// declaration in the profile `of` of the POM `me`.
    fn doubt(&self, s: &str, me: &PomModel, of: Option<usize>) -> Option<String> {
        let mut seen: HashSet<String> = HashSet::new();
        let mut open = vec![s.to_string()];
        while let Some(s) = open.pop() {
            for part in s.split("${").skip(1) {
                step(1);
                let Some((name, _)) = part.split_once('}') else {
                    continue;
                };
                if !seen.insert(name.to_string()) {
                    continue;
                }
                let own = self.of_profile(me, of, name);
                let by = match own {
                    // A part of the POM that is not read, or a property.
                    _ if is_of_the_model(name) && !self.is_own(name) => Some(MODEL.to_string()),
                    _ if self.config.is_some_and(|c| c.maybe.contains(name)) => {
                        Some(CONFIG.to_string())
                    }
                    _ if self.config.is_some_and(|c| c.settings) && !self.is_own(name) => {
                        Some(SETTINGS.to_string())
                    }
                    // The profile is active, and so can be another one.
                    Some(v) => other_profile(me, of, name, v, self.config),
                    None => self.doubts.get(name).cloned(),
                };
                if let Some(by) = by {
                    return Some(format!("{name}, by {by}"));
                }
                let value = own.or(self.props.get(name).map(String::as_str));
                open.extend(value.map(str::to_string));
            }
        }
        None
    }

    /// Expand `s` as it is written in the profile `of` of the POM `me`.
    fn expand(&self, s: &str, me: &PomModel, of: Option<usize>, max: usize) -> Interp {
        let get = |name: &str| {
            let own = self.of_profile(me, of, name);
            own.or_else(|| self.props.get(name).map(String::as_str))
        };
        interp_with(s, get, max)
    }

    /// The value that an option gives the property `name`. It stands above
    /// every POM and profile.
    fn option(&self, name: &str) -> Option<&str> {
        let c = self.config.filter(|_| !self.is_own(name))?;
        c.value(name).map(|v| v.0)
    }

    /// Whether `name` is what the POM says of itself. No property and no
    /// option of that name counts then.
    fn is_own(&self, name: &str) -> bool {
        is_built_in(name, self.has_parent)
    }

    /// The property `name` of the profile `of` of `me`, when it counts.
    fn of_profile<'p>(&self, me: &'p PomModel, of: Option<usize>, name: &str) -> Option<&'p str> {
        of_profile(me, of, name).filter(|_| self.option(name).is_none() && !self.is_own(name))
    }
}

/// The property `name` of the profile `of` of `me`.
fn of_profile<'p>(me: &'p PomModel, of: Option<usize>, name: &str) -> Option<&'p str> {
    let p = me.profiles.get(of?)?;
    step(p.properties.len());
    let mut own = p.properties.iter().rev();
    own.find(|(k, _)| k == name).map(|(_, v)| v.as_str())
}

/// Another profile than `of` that can be active and gives `name` another
/// value than `value`.
fn other_profile(
    me: &PomModel,
    of: Option<usize>,
    name: &str,
    value: &str,
    config: Option<&MavenConfig>,
) -> Option<String> {
    let others = me.profiles.iter().enumerate();
    let mut others = others.filter(|(i, p)| Some(*i) != of && is_auto(p, config));
    others
        .find(|(_, p)| {
            step(p.properties.len());
            p.properties.iter().any(|(k, v)| k == name && v != value)
        })
        .map(|(_, p)| by_profile(p))
}

/// The part of the key of `d` beside its name; `expand` gives a text its
/// properties.
fn variant(d: &RawDep, mut expand: impl FnMut(&str) -> String) -> String {
    let mut of = |s: &Option<String>| s.as_deref().map(|s| expand(s.trim())).unwrap_or_default();
    let (kind, class) = (of(&d.kind), of(&d.classifier));
    let kind = if kind.is_empty() { "jar" } else { &kind };
    match (kind, class.as_str()) {
        ("jar", "") => String::new(),
        (k, c) => format!("{k}:{c}"),
    }
}

/// The files that `d` can be, see [`files_of`].
fn files_as(d: &RawDep, mut expand: impl FnMut(&str) -> String) -> (String, Option<String>) {
    let mut of = |s: &Option<String>| s.as_deref().map(|s| expand(s.trim()));
    let (kind, class) = (of(&d.kind).unwrap_or_default(), of(&d.classifier));
    files_of(&kind, class.as_deref())
}

/// Most profiles that give a property in the name of an entry which are looked
/// at one by one: with `entries` of these, or fewer than [`MAX_NAMED`] in all.
pub(crate) fn max_naming(entries: usize) -> usize {
    const MAX_NAMING: usize = 16;
    MAX_NAMING.max(MAX_NAMED / entries.max(1))
}

/// Most entries that are looked at for it, each once for a profile.
const MAX_NAMED: usize = 200_000;

/// The names of the properties that `texts` use, also by the value of another
/// one. `defined`: the properties, each as often as something gives it.
pub(crate) fn properties_in<'s>(
    texts: impl Iterator<Item = &'s str>,
    defined: impl Iterator<Item = (&'s str, &'s str)>,
) -> HashSet<&'s str> {
    let used = |s: &'s str| {
        step(1);
        let parts = s.split("${").skip(1);
        parts.filter_map(|part| part.split_once('}').map(|(name, _)| name))
    };
    let mut out: HashSet<&str> = HashSet::new();
    let mut open: Vec<&str> = texts.flat_map(used).collect();
    if open.is_empty() {
        return out;
    }
    let mut values: HashMap<&str, Vec<&str>> = HashMap::new();
    for (name, value) in defined.filter(|(_, v)| v.contains("${")) {
        step(1);
        values.entry(name).or_default().push(value);
    }
    while let Some(name) = open.pop() {
        if out.insert(name) {
            let of = values.get(name).into_iter().flatten();
            open.extend(of.flat_map(|v| used(v)));
        }
    }
    out
}

/// The entries of one name, as [`written_twice`] has seen them.
struct Twice<'p> {
    name: Written<'p>,
    version: Option<&'p str>,
    /// Another one is written in another way.
    names: bool,
    /// Another one has another version.
    versions: bool,
}

/// The names that the entries `of` the POMs of a chain write in more than one
/// way, with other versions. Maven merges the entries of a parent and a child
/// as they are written, so both are left. Of two dependencies Maven 3 then
/// takes the higher version and Maven 4 the last one, which is that of the
/// parent. An entry of a profile that can be active is one of its POM.
/// `deps`: these are dependencies, of which each file has one version. `ip`: the
/// value of a text with the properties of a profile of the module, if any. One
/// can give an entry that is written elsewhere the name of another.
fn written_twice<'a>(
    chain: &Chain<'a>,
    config: Option<&MavenConfig>,
    of: impl Fn(&'a PomModel) -> &'a [RawDep],
    deps: bool,
    mut ip: impl FnMut(&str, Option<usize>) -> String,
) -> HashSet<ManagedKey> {
    let computed = |s: &Option<String>| s.as_deref().is_some_and(|s| s.contains("${"));
    let mut all = chain.links.iter().flat_map(|(_, p)| of(p));
    if !all.any(|d| {
        step(1);
        let (kind, class) = (d.kind.as_deref(), d.classifier.as_deref());
        computed(&d.group) || computed(&d.artifact) || has_other_spelling(kind, class, deps)
    }) {
        return HashSet::new();
    }
    let poms = || chain.links.iter().map(|(_, p)| *p);
    let texts = poms().flat_map(&of);
    let texts = texts.flat_map(|d| [&d.group, &d.artifact, &d.kind, &d.classifier]);
    let defined = poms().flat_map(|p| {
        let more = p.profiles.iter().map(|x| &x.properties);
        std::iter::once(&p.properties).chain(more).flatten()
    });
    let defined = defined.map(|(k, v)| (&k[..], &v[..]));
    let named = properties_in(texts.flatten().map(String::as_str), defined);
    let profiles = poms().next().map_or(&[][..], |p| &p.profiles);
    let given = profiles.iter().enumerate().filter(|(_, x)| {
        step(x.properties.len());
        x.properties.iter().any(|(k, _)| named.contains(&k[..]))
    });
    let given: Vec<Option<usize>> = std::iter::once(None)
        .chain(given.map(|(i, _)| Some(i)))
        .collect();
    let mut out = HashSet::new();
    let most = max_naming(poms().map(|p| of(p).len()).sum());
    for &profile in given.iter().take(most + 1) {
        let seen = written_in(chain, config, &of, deps, profile, |s| ip(s, profile));
        // One that is not looked at can do it to each of them.
        let more = given.len() > most + 1;
        let twice = seen
            .into_iter()
            .filter(|(_, t)| more || (t.names && t.versions));
        out.extend(twice.map(|(k, _)| k));
    }
    out
}

/// What [`written_twice`] sees with the properties of `profile`.
fn written_in<'a>(
    chain: &Chain<'a>,
    config: Option<&MavenConfig>,
    of: &impl Fn(&'a PomModel) -> &'a [RawDep],
    deps: bool,
    profile: Option<usize>,
    mut ip: impl FnMut(&str) -> String,
) -> HashMap<ManagedKey, Twice<'a>> {
    let is_import = |d: &RawDep| d.scope.as_deref() == Some("import");
    let mut seen: HashMap<ManagedKey, Twice<'_>> = HashMap::new();
    // What a POM nearer to the child has replaces the same further up.
    let mut settled: HashSet<Written<'_>> = HashSet::new();
    for (link, (_, p)) in chain.links.iter().enumerate() {
        let mut own = Vec::new();
        for d in of(p) {
            step(1);
            let (Some(g), Some(a)) = (&d.group, &d.artifact) else {
                continue;
            };
            let name = (g.as_str(), a.as_str(), d.spelled());
            let in_it = link == 0 && profile.is_some() && d.profile == profile;
            let by = d.profile.and_then(|i| p.profiles.get(i));
            if is_import(d)
                || by.is_some_and(|x| !in_it && !is_auto(x, config))
                || settled.contains(&name)
            {
                continue;
            }
            if by.is_none() {
                own.push(name.clone());
            }
            let version = d.version.as_deref();
            let (first, second) = match deps {
                true => files_as(d, &mut ip),
                false => (variant(d, &mut ip), None),
            };
            for of in std::iter::once(first).chain(second) {
                let key = (ip(g), ip(a), of);
                match seen.get_mut(&key) {
                    Some(t) => {
                        t.names |= t.name != name;
                        t.versions |= t.version != version;
                    }
                    None => {
                        let new = Twice {
                            name: name.clone(),
                            version,
                            names: false,
                            versions: false,
                        };
                        seen.insert(key, new);
                    }
                }
            }
        }
        settled.extend(own);
    }
    seen
}

/// Whether the text `s`, as it is written, can be `of`: a property in it can
/// be anything.
pub(crate) fn can_stand_for(s: &str, of: &str) -> bool {
    step(1 + of.len());
    let mut parts = s.split("${").enumerate().map(|(i, part)| match i {
        0 => part,
        _ => part.split_once('}').map_or("", |(_, rest)| rest),
    });
    let Some(mut left) = parts.next().and_then(|p| of.strip_prefix(p)) else {
        return false;
    };
    let rest: Vec<&str> = parts.collect();
    let Some((last, between)) = rest.split_last() else {
        return left.is_empty();
    };
    for part in between {
        match left.find(part) {
            Some(at) => left = left.get(at + part.len()..).unwrap_or(""),
            None => return false,
        }
    }
    left.ends_with(last)
}

/// Mark the imports that a profile which can be active replaces by another
/// version of the BOM. `imports`: those of each POM, the nearest first.
fn replaced_imports<'i>(imports: impl Iterator<Item = &'i mut Vec<BomRef>>) {
    // By BOM: a version that such a profile imports, and whether there are
    // more.
    let mut by_profile: HashMap<(String, String), (Option<String>, String, bool)> = HashMap::new();
    for of_pom in imports {
        for r in of_pom.iter().filter(|r| r.auto) {
            step(1);
            let Some(by) = &r.by else { continue };
            let key = (r.group.clone(), r.artifact.clone());
            let new = || (r.version.clone(), by.clone(), false);
            let first = by_profile.entry(key).or_insert_with(new);
            first.2 |= first.0 != r.version;
        }
        if by_profile.is_empty() {
            continue;
        }
        for r in of_pom.iter_mut().filter(|r| r.doubt.is_none()) {
            step(1);
            let first = by_profile.get(&(r.group.clone(), r.artifact.clone()));
            if let Some((_, by, _)) = first.filter(|(v, _, more)| *more || *v != r.version) {
                r.doubt = Some(by.clone());
            }
        }
    }
}

/// An entry whose name is not known can be one for each name that it fits.
fn fit(
    managed: &mut BTreeMap<ManagedKey, Managed>,
    vague: &[(Vague, String)],
    of: impl Fn(&ManagedKey) -> bool,
) {
    let Some((_, first)) = vague.first() else {
        return;
    };
    for (k, m) in managed.iter_mut().filter(|(_, m)| m.doubt.is_none()) {
        step(1 + vague.len().min(MAX_VAGUE));
        let mut fits = vague.iter().filter(|((g, a), _)| {
            g.as_ref().is_none_or(|g| *g == k.0) && a.as_ref().is_none_or(|a| *a == k.1)
        });
        let by = match vague.len() > MAX_VAGUE {
            true => Some(first),
            false => fits.next().map(|(_, by)| by),
        };
        if let Some(by) = by.filter(|_| of(k)) {
            m.doubt = Some(by.clone());
        }
    }
}

/// The BOMs that were read for one POM, by name.
#[derive(Default)]
struct Visited {
    main: HashSet<(String, String)>,
    /// Those that a profile imports.
    profiles: HashSet<(String, String)>,
}

/// What a POM is named, and its properties: [`effective`] without what is managed.
fn named<'a>(ctx: &Ctx<'a>, chain: &Chain<'a>, config: Option<&'a MavenConfig>) -> Effective<'a> {
    let Some(&(_, me)) = chain.links.first() else {
        return Effective {
            config,
            has_parent: false,
            props: HashMap::new(),
            doubts: HashMap::new(),
            group: None,
            artifact: None,
            version: None,
            managed: BTreeMap::new(),
            twice: HashSet::new(),
            corpus_parent: None,
            open: None,
            vague: Vec::new(),
            capped: false,
        };
    };
    let (mut props, mut doubts) = properties(chain, config);
    let group = me.group_or_parent().map(str::to_string);
    let version = me.version_or_parent().map(str::to_string);
    let artifact = me.artifact.clone();
    let open = chain.open();
    let has_parent = me.parent.is_some();
    // `${project.version}` is what the POM says of itself, whatever property
    // has that name. The short `${version}` comes last: any property of that
    // name counts, also one of a parent that is not here.
    let parent = me.parent.as_ref();
    let own = [
        ("groupId", group.as_deref()),
        ("artifactId", artifact.as_deref()),
        ("version", version.as_deref()),
        ("parent.groupId", parent.map(|p| p.group.as_str())),
        ("parent.artifactId", parent.map(|p| p.artifact.as_str())),
        ("parent.version", parent.and_then(|p| p.version.as_deref())),
    ];
    for (k, v) in own {
        let Some(v) = v else { continue };
        for prefix in ["project.", "pom."] {
            doubts.remove(&format!("{prefix}{k}"));
            props.insert(format!("{prefix}{k}"), v.to_string());
        }
        if !props.contains_key(k) {
            props.insert(k.to_string(), v.to_string());
            if let Some(by) = &open {
                doubts.entry(k.to_string()).or_insert_with(|| by.clone());
            }
        }
    }
    let packaging = me.packaging.as_deref().unwrap_or("jar");
    for k in ["project.packaging", "pom.packaging"] {
        doubts.remove(k);
        props.insert(k.to_string(), packaging.to_string());
    }
    // The short one is that of the first POM that Maven reads, see
    // [`is_of_the_model`].
    props.insert("packaging".into(), packaging.to_string());
    // Options stand above the rest. What is not certain of them is asked for
    // in [`Effective::doubt`].
    for (k, v, _) in config.iter().flat_map(|c| &c.props) {
        if !is_built_in(k, has_parent) && !is_of_the_model(k) {
            doubts.remove(k);
            props.insert(k.clone(), v.clone());
        }
    }
    let mut eff = Effective {
        config,
        has_parent,
        props,
        doubts,
        group: None,
        artifact: None,
        version: None,
        managed: BTreeMap::new(),
        twice: HashSet::new(),
        corpus_parent: None,
        open: None,
        vague: Vec::new(),
        capped: false,
    };
    let mut capped = chain.capped;
    let mut ip = |s: &str| {
        let r = interp(s, &eff.props, ctx.limits.max_indirection);
        capped |= r.capped;
        r.value
    };
    let group = group.map(|g| ip(&g));
    let artifact = artifact.map(|a| ip(&a));
    let version = version.map(|v| ip(&v));
    eff.group = group;
    eff.artifact = artifact;
    eff.version = version;
    eff.capped = capped;
    eff
}

/// The view of the first POM of `chain`. It has all that its parents and BOMs manage, so
/// it is not to be kept for each POM of a build: many can have the same parents.
fn effective<'a>(
    ctx: &Ctx<'a>,
    chain: &Chain<'a>,
    config: Option<&'a MavenConfig>,
    depth: usize,
    visited: &mut Visited,
) -> Effective<'a> {
    let mut eff = named(ctx, chain, config);
    let Some(&(_, me)) = chain.links.first() else {
        return eff;
    };
    let open = chain.open();
    let max = ctx.limits.max_indirection;
    let mut capped = eff.capped;
    let mut ip = |s: &str| {
        let r = interp(s, &eff.props, max);
        capped |= r.capped;
        r.value
    };

    // Managed versions: root of the chain first, so children override.
    let mut managed: BTreeMap<ManagedKey, Managed> = BTreeMap::new();
    // Those that only a profile gives, and whether several do with other
    // versions.
    let mut gated: HashMap<ManagedKey, (Managed, bool)> = HashMap::new();
    let mut imports: Vec<Vec<BomRef>> = Vec::new();
    // Entries whose name is not known, with the parts of it that are.
    let mut vague: Vec<(Vague, String)> = Vec::new();
    for (i, (_, p)) in chain.links.iter().enumerate().rev() {
        let mut own = Vec::new();
        // The entries of the POM itself, to find one that is there twice.
        let mut here: HashSet<ManagedKey> = HashSet::new();
        for d in &p.managed {
            step(1);
            let (Some(g), Some(a)) = (&d.group, &d.artifact) else {
                continue;
            };
            let unsure = |s: &str| {
                let by = || eff.doubt(s, me, None);
                s.contains("${").then(by).flatten()
            };
            let (raw_g, raw_a) = (g, a);
            let (g, a) = (ip(g), ip(a));
            let by = unsure(raw_g);
            let known_g = (by.is_none() && !g.contains("${")).then(|| g.clone());
            let by_a = unsure(raw_a);
            let known_a = (by_a.is_none() && !a.contains("${")).then(|| a.clone());
            let name = by.or(by_a);
            let profile = d.profile.and_then(|i| p.profiles.get(i));
            if d.scope.as_deref().is_some_and(|s| ip(s).trim() == "import") {
                let doubt = name.or_else(|| d.version.as_deref().and_then(unsure));
                own.push(BomRef {
                    group: g,
                    artifact: a,
                    version: d.version.as_ref().map(|v| ip(v)),
                    by: profile.map(by_profile),
                    auto: profile.is_some_and(|p| is_auto(p, config)),
                    doubt,
                });
                continue;
            }
            let mut of_kind = [&d.kind, &d.classifier].into_iter().flatten();
            let name = name.or_else(|| of_kind.find_map(|s| unsure(s)));
            if name.is_some() || known_g.is_none() || known_a.is_none() {
                let by = name.unwrap_or_else(|| format!("the name {raw_g}:{raw_a}"));
                vague.push(((known_g, known_a), by));
            }
            let key = (g, a, variant(d, &mut ip));
            // A parent that is not here can write the same name in another
            // way: see [`written_twice`].
            let new = Managed {
                version: d.version.clone(),
                doubt: profile
                    .map(by_profile)
                    .or_else(|| chain.doubt(i))
                    .or_else(|| open.clone().filter(|_| d.is_computed())),
            };
            match profile {
                None => {
                    gated.remove(&key);
                    let twice = !here.insert(key.clone());
                    match managed.get_mut(&key) {
                        Some(m) if twice && m.version != new.version => {
                            m.doubt = Some("a second entry".into());
                        }
                        _ => {
                            managed.insert(key, new);
                        }
                    }
                }
                Some(profile) => match managed.get_mut(&key) {
                    Some(m) if m.version != new.version && is_auto(profile, config) => {
                        m.doubt = new.doubt;
                    }
                    Some(_) => {}
                    None => match gated.get_mut(&key) {
                        Some((m, more)) => *more |= m.version != new.version,
                        None => {
                            gated.insert(key, (new, false));
                        }
                    },
                },
            }
        }
        // The nearest first, each in its order.
        imports.push(own);
    }
    replaced_imports(imports.iter_mut().rev());
    let twice = written_twice(
        chain,
        config,
        |p| &p.managed,
        false,
        |s, profile| eff.expand(s, me, profile, max).value,
    );
    for k in &twice {
        if let Some(m) = managed.get_mut(k) {
            m.doubt.get_or_insert_with(|| "a second entry".into());
        }
    }
    let all = |_: &ManagedKey| true;
    fit(&mut managed, &vague, all);
    let direct: HashSet<ManagedKey> = managed.keys().cloned().collect();
    // Imported BOMs contribute below direct entries.
    // What comes before a BOM and is not here can manage the same.
    let mut before = open;
    let mut of_boms: Vec<(Vague, String)> = Vec::new();
    if depth < max {
        for r in imports.into_iter().rev().flatten() {
            let (g, a, v, by) = (r.group, r.artifact, r.version, r.by);
            if visited.main.len() + visited.profiles.len() >= MAX_BOM_IMPORTS {
                // No other one is read for this POM.
                capped = true;
                break;
            }
            // One in a profile hides no later one of the same name, save
            // others in profiles.
            let key = (g.clone(), a.clone());
            let more = match by {
                Some(_) => !visited.main.contains(&key) && visited.profiles.insert(key),
                None => visited.main.insert(key),
            };
            if !more {
                continue;
            }
            let bom = match ctx.local_by_ga(&g, &a) {
                Some(i) => ctx.poms.get(i).map(|p| (Loc::Local(i), p)),
                None => match ctx.corpus(&g, &a, v.as_deref(), None) {
                    Found2::Loc(l, p) => Some((l, p)),
                    _ => None,
                },
            };
            let Some((l, p)) = bom else {
                before.get_or_insert_with(|| format!("the BOM {g}:{a}"));
                continue;
            };
            let sub = effective(ctx, &ctx.chain(l, p), config, depth + 1, visited);
            capped |= sub.capped;
            // Another version of it is another BOM.
            let other = v.is_none() || v != sub.version;
            let other = other.then(|| format!("another version of {g}:{a}"));
            let other = other.or(r.doubt);
            of_boms.extend(sub.vague.iter().take(MAX_VAGUE + 1).cloned());
            let earlier = before.clone();
            // Which has what this one does not. One that is whole itself can
            // have a parent or a BOM that is not here.
            before = before
                .or_else(|| other.clone())
                .or_else(|| sub.open.clone());
            for (k, m) in &sub.managed {
                step(1);
                let raw = m.version.as_deref();
                let r = raw.map(|v| interp(v, &sub.props, max));
                let open = || r.as_ref()?.unresolved.first().cloned();
                let new = Managed {
                    doubt: by
                        .clone()
                        .or_else(|| m.doubt.clone())
                        .or_else(|| sub.doubt(raw?, p, None))
                        .or_else(|| other.clone())
                        .or_else(|| earlier.clone())
                        .or_else(open),
                    version: r.as_ref().map(|r| r.value.clone()),
                };
                managed.entry(k.clone()).or_insert(new);
            }
        }
    } else {
        capped = true;
        before.get_or_insert_with(|| "a BOM that is not read".into());
    }
    for (k, (m, more)) in gated {
        match managed.get_mut(&k) {
            Some(own) if more || own.version != m.version => own.doubt = m.doubt,
            Some(_) => {}
            None => {
                managed.insert(k, m);
            }
        }
    }
    // Those of a BOM stand below what the POM itself has.
    fit(&mut managed, &vague, all);
    fit(&mut managed, &of_boms, |k| !direct.contains(k));
    vague.append(&mut of_boms);
    let corpus_parent = chain.links.iter().find_map(|(l, _)| match l {
        Loc::Corpus(r, _) => Some(r.to_string()),
        Loc::Local(_) => None,
    });
    eff.managed = managed;
    eff.twice = twice;
    eff.corpus_parent = corpus_parent;
    eff.open = before;
    eff.vague = vague;
    eff.capped = capped;
    eff
}

/// The version of a dependency that has the managed one, and where that is
/// from. An entry without one gives none.
fn managed_row(version: Option<String>) -> (Option<String>, DepSource) {
    let source = match version {
        Some(_) => DepSource::BomManaged,
        None => DepSource::Declared,
    };
    (version, source)
}

/// By place: which of [`PomModel::plugin_deps`] of `p` can have another
/// version, or not be there, by what else says it.
fn clashing_tools(
    chain: &Chain<'_>,
    p: &PomModel,
    eff: &Effective<'_>,
    two_names: &HashMap<String, usize>,
    max: usize,
) -> HashSet<usize> {
    if p.plugin_deps.is_empty() {
        return HashSet::new();
    }
    let links = chain.links.iter().enumerate();
    let all = links.flat_map(|(link, (_, q))| q.plugin_deps.iter().map(move |d| (link, *q, d)));
    let all = all.filter_map(|(link, q, d)| {
        step(1);
        let (g, a, of) = (d.group.as_ref()?, d.artifact.as_ref()?, d.tool.as_ref()?);
        // The properties of the profile are those of the module.
        let profile = d.profile.filter(|_| link == 0);
        let auto = d.profile.and_then(|i| q.profiles.get(i));
        let auto = auto.is_some_and(|x| is_auto(x, eff.config));
        if link > 0 && d.in_profile && !auto {
            return None;
        }
        let ip = |s: &str| eff.expand(s, p, profile, max).value;
        let plugin = of.plugin.as_ref();
        let name = |f: &dyn Fn(&str) -> String| {
            plugin.map_or_else(String::new, |(g, a)| format!("{}:{}", f(g), f(a)))
        };
        let (first, second) = files_as(d, ip);
        let of_name = |file: String| format!("{}:{}:{file}", ip(g), ip(a));
        let (plugin, file) = (name(&ip), of_name(first));
        Some(tools::Used {
            of,
            vague: plugin.contains("${") || file.contains("${"),
            plugin,
            file,
            second: second.map(of_name),
            raw: format!("{} {g}:{a}:{}", name(&str::to_string), d.spelled()),
            version: d.version.as_deref(),
            link,
            profile: d.profile,
            auto,
        })
    });
    // Those without a name are left out, and have no row.
    let own = p.plugin_deps.iter().enumerate();
    let own = own.filter(|(_, d)| d.group.is_some() && d.artifact.is_some());
    let own: Vec<usize> = own.map(|(i, _)| i).collect();
    let all: Vec<tools::Used<'_>> = all.collect();
    let at = clashes(&all, two_names).into_keys();
    at.filter_map(|i| own.get(i).copied()).collect()
}

/// The scope of a dependency, from its `optional` and `scope`.
pub(crate) fn maven_scope(optional: Option<&str>, scope: Option<&str>) -> Scope {
    if optional.map(str::trim) == Some("true") {
        return Scope::Optional;
    }
    match scope.map(str::trim) {
        Some("test") => Scope::Test,
        Some("provided") | Some("system") => Scope::Provided,
        Some("runtime") => Scope::Runtime,
        Some("import") => Scope::Import,
        _ => Scope::Compile,
    }
}

/// What a property says that a `scope` or `optional` is behind.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Doubt {
    /// Something with an entity in it.
    Entity,
    /// Nothing: it is not defined, or too deep.
    Undefined,
}

/// The scope of `d` with its properties, and why it is not certain.
fn scope_of(
    d: &RawDep,
    props: &HashMap<String, String>,
    max_depth: usize,
) -> (Scope, Option<Doubt>) {
    let mut doubt = None;
    let mut value = |s: &Option<String>| {
        let s = s.as_deref()?;
        if !s.contains("${") {
            return Some(s.to_string());
        }
        let r = interp(s, props, max_depth);
        if xml::entity_at(&r.value).is_some() {
            doubt = Some(Doubt::Entity);
        } else if r.capped || !r.unresolved.is_empty() {
            doubt = doubt.or(Some(Doubt::Undefined));
        }
        Some(r.value)
    };
    let (optional, scope) = (value(&d.optional), value(&d.scope));
    (maven_scope(optional.as_deref(), scope.as_deref()), doubt)
}

/// Eclipse Tycho packagings (`eclipse-plugin`, `eclipse-feature`,
/// `eclipse-repository`, `eclipse-test-plugin`, `eclipse-target-definition`,
/// `p2-installable-unit`, ...). Their output is a p2 unit or site, consumed
/// through OSGi metadata (`MANIFEST.MF`, `feature.xml`), not a Maven
/// coordinate anyone declares. Packaging is never inherited from a parent,
/// so only the POM's own `<packaging>` counts.
fn is_tycho_packaging(packaging: &str) -> bool {
    packaging.starts_with("eclipse-") || packaging.starts_with("p2-")
}

/// The published-form verdict of one POM's rows (§7.3): a base verdict for
/// rows no rewriter touches, plus the rewriters that run.
struct PomPublish {
    base: Published,
    /// A shade run with a dependency-reduced POM: `(includes, excludes)`
    /// (empty includes: every compile and runtime dependency).
    shade: Option<(Vec<String>, Vec<String>)>,
    /// A flatten run with `<dependencies>remove</dependencies>`.
    flatten_drop: bool,
    /// Flatten runs (any configuration): parent and BOM rows are not settled.
    flatten_runs: bool,
}

/// Whether a shade `artifactSet` pattern (`groupId[:artifactId[:type[:classifier]]]`,
/// `*` wildcards) matches `g:a`. `None` when the pattern cannot be decided
/// statically (a type or classifier part).
pub(crate) fn shade_pattern_matches(pattern: &str, g: &str, a: &str) -> Option<bool> {
    let parts: Vec<&str> = pattern.trim().split(':').collect();
    if parts.len() > 2 && parts[2..].iter().any(|p| *p != "*") {
        return None;
    }
    let pg = parts.first().copied().unwrap_or("*");
    let pa = parts.get(1).copied().unwrap_or("*");
    Some(glob(pg, g) && glob(pa, a))
}

/// `*`-only glob.
fn glob(pat: &str, s: &str) -> bool {
    let Some((first, rest)) = pat.split_once('*') else {
        return pat == s;
    };
    let Some(mut tail) = s.strip_prefix(first) else {
        return false;
    };
    let mut pieces: Vec<&str> = rest.split('*').collect();
    let last = pieces.pop().unwrap_or("");
    for p in pieces {
        match tail.find(p) {
            Some(i) => tail = &tail[i + p.len()..],
            None => return false,
        }
    }
    tail.len() >= last.len() && tail.ends_with(last)
}

/// The corpus POMs of `chain` (other repos), as basis facts. Links in the
/// row's own snapshot are left out: they are visible exactly when the row
/// is, and a parse output never names its own ref (the per-ref extraction
/// cache reuses one output for every ref with the same files).
fn basis_of(chain: &Chain<'_>) -> Vec<BasisFact> {
    chain
        .links
        .iter()
        .skip(1)
        .filter_map(|(l, p)| match l {
            Loc::Local(_) => None,
            Loc::Corpus(repo, rf) => Some(BasisFact {
                repo_id: repo.to_string(),
                ref_name: rf.to_string(),
                path: p.path.clone(),
                blob_oid: p.blob_oid.clone(),
            }),
        })
        .collect()
}

/// The verdict of one POM, from its whole chain. Anything that came from
/// outside the corpus (or that the static reader cannot settle) makes the
/// base `unchecked`; the chain's files are the basis, so a parent the caller
/// cannot see reads exactly like a parent outside the corpus (§7.4).
fn pom_publish(chain: &Chain<'_>, publishes: bool) -> PomPublish {
    let basis = basis_of(chain);
    let fixed = |why: &str| PomPublish {
        base: Published::unchecked(why, basis.clone()),
        shade: None,
        flatten_drop: false,
        flatten_runs: false,
    };
    if chain.missing_parent.is_some() || chain.ambiguous_parent.is_some() {
        return fixed(why::EXTERNAL_PARENT);
    }
    // An entity may stand for a plugin that rewrites the POM.
    if chain.capped || chain.links.iter().any(|(_, p)| p.entity.is_some()) {
        return fixed(why::COMPUTED_CONFIG);
    }
    if !publishes {
        return fixed(why::NOT_PUBLISHED);
    }
    if chain.links.iter().any(|(_, p)| p.extensions) {
        return fixed(why::UNMODELLED_BUILD_EXTENSION);
    }
    let decls: Vec<(usize, &RewriterDecl)> = chain
        .links
        .iter()
        .enumerate()
        .flat_map(|(i, (_, p))| p.rewriters.iter().map(move |d| (i, d)))
        .collect();
    if decls.iter().any(|(_, d)| d.in_profile) {
        return fixed(why::PROFILE_GATED);
    }
    let mut out = PomPublish {
        base: Published::confirmed(basis.clone()),
        shade: None,
        flatten_drop: false,
        flatten_runs: false,
    };
    for kind in [Rewriter::Shade, Rewriter::Flatten] {
        let of_kind: Vec<&(usize, &RewriterDecl)> =
            decls.iter().filter(|(_, d)| d.kind == kind).collect();
        let active: Vec<&RewriterDecl> = of_kind
            .iter()
            .filter(|(_, d)| !d.managed)
            .map(|(_, d)| *d)
            .collect();
        if active.is_empty() {
            continue; // only managed: configured, never run
        }
        // Inheritance controls, merged declarations and pluginManagement
        // configuration of a running plugin are not modelled.
        if of_kind.len() > 1 || of_kind.iter().any(|(_, d)| d.inherited.is_some()) {
            return fixed(why::COMPUTED_CONFIG);
        }
        let d = active[0];
        let goal = match kind {
            Rewriter::Shade => "shade",
            Rewriter::Flatten => "flatten",
        };
        let mut runs = Vec::new();
        for x in &d.executions {
            if x.phase.as_deref().is_some_and(|p| p.contains("${"))
                || x.goals.iter().any(|g| g.contains("${"))
            {
                return fixed(why::COMPUTED_CONFIG);
            }
            if x.goals.iter().any(|g| g == goal) && x.phase.as_deref() != Some("none") {
                runs.push(d.cfg.overlay(&x.cfg));
            }
        }
        let cfg = match runs.as_slice() {
            [] => continue, // declared without a run of its goal
            [one] => one.clone(),
            _ => return fixed(why::COMPUTED_CONFIG),
        };
        if cfg.computed() {
            return fixed(why::COMPUTED_CONFIG);
        }
        match kind {
            Rewriter::Shade => {
                if cfg.attached.as_deref().is_some_and(|a| a != "false") {
                    return fixed(why::COMPUTED_CONFIG);
                }
                match cfg.reduced_pom.as_deref() {
                    None | Some("true") => {
                        out.shade = Some((
                            cfg.includes.unwrap_or_default(),
                            cfg.excludes.unwrap_or_default(),
                        ));
                    }
                    Some("false") => {}
                    Some(_) => return fixed(why::COMPUTED_CONFIG),
                }
            }
            Rewriter::Flatten => {
                out.flatten_runs = true;
                if cfg.pom_dependencies.as_deref() == Some("remove") {
                    out.flatten_drop = true;
                } else {
                    // Every other flatten configuration rewrites the POM in
                    // ways not modelled here.
                    out.base = Published::unchecked(why::COMPUTED_CONFIG, basis.clone());
                }
            }
        }
    }
    out
}

/// The verdict of one row of a POM with verdict `pp`. `ga` is the row's
/// interpolated `(group, artifact)`, `None` when it did not resolve.
fn row_published(
    pp: &PomPublish,
    scope: Scope,
    in_profile: bool,
    ga: Option<(&str, &str)>,
) -> Option<Published> {
    if !scope.publishable() {
        return None;
    }
    let basis = || pp.base.basis.clone();
    if pp.base.form != PublishedForm::Confirmed {
        return Some(pp.base.clone());
    }
    if in_profile {
        return Some(Published::unchecked(why::PROFILE_GATED, basis()));
    }
    if scope == Scope::Import {
        // The parent and imported BOMs: flatten rewrites both.
        if pp.flatten_runs {
            return Some(Published::unchecked(why::COMPUTED_CONFIG, basis()));
        }
        return Some(pp.base.clone());
    }
    if pp.flatten_drop {
        return Some(Published::differs(
            PublishedHow::Dropped,
            why::FLATTEN_REMOVES_DEPENDENCIES,
            basis(),
        ));
    }
    if let Some((includes, excludes)) = &pp.shade {
        match scope {
            Scope::Compile | Scope::Runtime => {
                let Some((g, a)) = ga else {
                    return Some(Published::unchecked(why::COMPUTED_CONFIG, basis()));
                };
                let any = |pats: &[String]| -> Option<bool> {
                    let mut hit = false;
                    for p in pats {
                        hit |= shade_pattern_matches(p, g, a)?;
                    }
                    Some(hit)
                };
                let (Some(inc), Some(exc)) = (any(includes), any(excludes)) else {
                    return Some(Published::unchecked(why::COMPUTED_CONFIG, basis()));
                };
                if (includes.is_empty() || inc) && !exc {
                    return Some(Published::differs(
                        PublishedHow::Bundled,
                        why::SHADE_REDUCED_POM,
                        basis(),
                    ));
                }
            }
            // Whether shade bundles optional dependencies is not modelled.
            Scope::Optional => {
                return Some(Published::unchecked(why::COMPUTED_CONFIG, basis()));
            }
            _ => {}
        }
    }
    Some(pp.base.clone())
}

/// [`row_published`] of a row whose scope may be another one, which settles
/// nothing.
fn published(
    pp: &PomPublish,
    scope: Scope,
    in_profile: bool,
    ga: Option<(&str, &str)>,
    doubt: Option<Doubt>,
) -> Option<Published> {
    match doubt {
        Some(_) => Some(Published::unchecked(
            why::COMPUTED_CONFIG,
            pp.base.basis.clone(),
        )),
        None => row_published(pp, scope, in_profile, ga),
    }
}

/// Emit modules, publications and dependencies for every POM in `files`.
///
/// `options`: every `.mvn/maven.config`.
pub(crate) fn extract(
    files: &[(&SourceFile, &str)],
    options: &[(&SourceFile, MavenConfig)],
    input: &ParseInput<'_>,
    index: Option<&PomIndex>,
    out: &mut Out<'_>,
) {
    let limits = input.limits;
    let mut poms: Vec<PomModel> = Vec::new();
    let mut sources: Vec<&SourceFile> = Vec::new();
    for (f, text) in files {
        match parse_pom(&f.path, &f.blob_oid, text, limits) {
            Ok(m) => {
                poms.push(m);
                sources.push(f);
            }
            Err(d) => out.diag(d.provenance, d.severity, d.code, d.message),
        }
    }
    if poms.is_empty() {
        return;
    }
    let given: Vec<MavenConfig> = options.iter().map(|o| o.1.clone()).collect();
    let all = Configs::new(&given, poms.iter().map(|p| p.path.as_str()));
    let config_at: Vec<Option<&str>> = poms.iter().map(|p| all.nearest(&p.path)).collect();
    let used: HashSet<&str> = config_at.iter().copied().flatten().collect();
    let configs: HashMap<&str, MavenConfig> = used.iter().map(|d| (*d, all.of(d))).collect();
    // `-f x.xml`: the build is that of another file.
    for (f, c) in options {
        let Some((path, line)) = &c.file else {
            continue;
        };
        let read = [path.clone(), format!("{path}/pom.xml")].iter().any(|p| {
            let p = join(&c.dir, p);
            p.is_some_and(|p| sources.iter().any(|s| s.path == p))
        });
        if !read {
            out.diag(
                at(f, *line),
                Severity::Info,
                DiagCode::UnevaluatedExpression,
                crate::model::not_in_full::BUILD_FILE.into(),
            );
        }
    }
    let mut ctx = Ctx {
        snapshot: input.snapshot,
        poms: &poms,
        configs: &configs,
        config_at: config_at.clone(),
        by_path: poms
            .iter()
            .enumerate()
            .map(|(i, p)| (p.path.as_str(), i))
            .collect(),
        by_ga: HashMap::new(),
        index,
        limits,
    };
    for (i, p) in poms.iter().enumerate() {
        if let Some(k) = p.key(limits) {
            ctx.by_ga.entry(k).or_default().push(i);
        }
    }

    // Modules first, so parents and internal links can point at them.
    let mut chains = Vec::with_capacity(poms.len());
    let mut names = Vec::with_capacity(poms.len());
    let mut idxs: Vec<Option<ModuleIdx>> = Vec::with_capacity(poms.len());
    for (i, p) in poms.iter().enumerate() {
        let chain = ctx.chain(Loc::Local(i), p);
        let eff = named(&ctx, &chain, ctx.config(Loc::Local(i)));
        let f = sources.get(i).copied();
        let prov = f.map_or_else(
            || Provenance {
                path: p.path.clone(),
                line: Some(p.line),
                blob_oid: p.blob_oid.clone(),
            },
            |f| at(f, p.line),
        );
        idxs.push(out.module(Module {
            ecosystem: Ecosystem::Maven,
            build_system: BuildSystem::Maven,
            path: dirname(&p.path).to_string(),
            manifest_path: p.path.clone(),
            name: eff.artifact.clone(),
            role: classify_role(&p.path),
            parent: None,
            provenance: prov,
        }));
        chains.push(chain);
        names.push((eff.group, eff.artifact));
    }

    // Aggregators (<modules>) win over inheritance parents for Module.parent.
    let mut aggregator: HashMap<usize, usize> = HashMap::new();
    for (i, p) in poms.iter().enumerate() {
        for (m, _) in &p.modules {
            let target = if m.ends_with(".xml") {
                join(dirname(&p.path), m)
            } else {
                join(dirname(&p.path), &format!("{m}/pom.xml"))
            };
            if let Some(&c) = target.as_deref().and_then(|t| ctx.by_path.get(t)) {
                aggregator.entry(c).or_insert(i);
            }
        }
    }
    let paths: HashSet<&str> = files.iter().map(|(f, _)| f.path.as_str()).collect();
    for (p, f) in poms.iter().zip(&sources) {
        if let Some(line) = p.entity {
            out.diag(
                at(f, line),
                Severity::Info,
                DiagCode::UnevaluatedExpression,
                crate::model::not_in_full::ENTITY.into(),
            );
        }
        // A `<module>` with no POM at its place, or with one of another name.
        let gone = p.modules.iter().find(|(m, _)| {
            let pom = match m.ends_with(".xml") {
                true => join(dirname(&p.path), m),
                false => join(dirname(&p.path), &format!("{m}/pom.xml")),
            };
            pom.is_none_or(|t| !paths.contains(t.as_str()))
        });
        if let Some((_, line)) = gone {
            out.diag(
                at(f, *line),
                Severity::Info,
                DiagCode::UnevaluatedExpression,
                crate::model::not_in_full::MEMBER.into(),
            );
        }
    }
    for i in 0..poms.len() {
        let parent = aggregator.get(&i).copied().or_else(|| {
            chains.get(i).and_then(|c| {
                c.links.get(1).and_then(|(l, _)| match l {
                    Loc::Local(j) => Some(*j),
                    Loc::Corpus(..) => None,
                })
            })
        });
        if let (Some(Some(m)), Some(Some(pm))) = (idxs.get(i), parent.and_then(|j| idxs.get(j))) {
            out.set_parent(*m, *pm);
        }
    }

    // Sibling coordinates for internal resolution.
    let mut sibling: HashMap<(String, String), ModuleIdx> = HashMap::new();
    for (i, name) in names.iter().enumerate() {
        if let ((Some(g), Some(a)), Some(Some(m))) = (name, idxs.get(i)) {
            if !g.contains("${") && !a.contains("${") {
                sibling.entry((g.clone(), a.clone())).or_insert(*m);
            }
        }
    }

    for (i, p) in poms.iter().enumerate() {
        let (Some(Some(module)), Some(f), Some(chain)) =
            (idxs.get(i), sources.get(i), chains.get(i))
        else {
            continue;
        };
        let mut visited = Visited::default();
        if let Some(k) = p.key(limits) {
            visited.main.insert(k);
        }
        let config = ctx.config(Loc::Local(i));
        let eff = &effective(&ctx, chain, config, 0, &mut visited);
        let module = *module;
        let role = classify_role(&p.path);
        let max = limits.max_indirection;
        let ext_note = chain.missing_parent.as_ref().map(|pr| {
            format!(
                " (parent {}:{}:{} is outside the {})",
                pr.group,
                pr.artifact,
                pr.version.as_deref().unwrap_or("?"),
                if index.is_some() { "corpus" } else { "repo" }
            )
        });
        let ext_note = ext_note.as_deref().unwrap_or("");
        if eff.capped {
            out.diag(
                at(f, p.line),
                Severity::Warn,
                DiagCode::DepthCap,
                format!("parent chain or property expansion deeper than {max}"),
            );
        }

        // The parent itself is an edge: changing it changes this module.
        // Its published form is settled below, once publication is known.
        let parent_row = out.out.dependencies.len();
        if let Some(pr) = &p.parent {
            let target = match chain.links.get(1) {
                Some((Loc::Local(j), _)) => match idxs.get(*j) {
                    Some(Some(m)) => Resolution::InternalResolved { module: *m },
                    _ => Resolution::Pending,
                },
                _ if [&pr.group, &pr.artifact]
                    .iter()
                    .any(|n| xml::entity_at(n).is_some()) =>
                {
                    Resolution::Unresolved {
                        reason: "the name has an XML entity, which is not expanded".into(),
                    }
                }
                _ => Resolution::Pending,
            };
            let constraint = pr.version.as_deref().map(|v| version_constraint(v).0);
            out.dependency(dep(
                module,
                maven_coord(&pr.group, &pr.artifact),
                format!("{}:{}", pr.group, pr.artifact),
                constraint,
                Scope::Import,
                DepSource::Declared,
                target,
                at(f, pr.line),
            ));
            if let Some(mp) = &chain.missing_parent {
                out.diag(
                    at(f, mp.line),
                    Severity::Info,
                    DiagCode::ExternalParent,
                    format!(
                        "parent {}:{}:{} is not in the {}; its properties and managed versions are unknown",
                        mp.group,
                        mp.artifact,
                        mp.version.as_deref().unwrap_or("?"),
                        if index.is_some() { "corpus" } else { "repo" }
                    ),
                );
            } else if let Some((ap, repos)) = &chain.ambiguous_parent {
                out.diag(
                    at(f, ap.line),
                    Severity::Warn,
                    DiagCode::ExternalParent,
                    format!(
                        "parent {}:{} is published by several corpus repos ({}); not inherited",
                        ap.group,
                        ap.artifact,
                        repos.join(", ")
                    ),
                );
            } else if let Some(r) = &eff.corpus_parent {
                out.diag(
                    at(f, pr.line),
                    Severity::Info,
                    DiagCode::ExternalParent,
                    format!("parent chain continues in corpus repo {r}"),
                );
            }
        }

        let mut publishes = false;
        // Publication. `maven.deploy.skip` (inherited through the parent
        // chain, overridable per module) keeps a module out of deployment.
        let deploy_skip = eff
            .props
            .get("maven.deploy.skip")
            .map(|v| interp(v, &eff.props, max).value);
        // Deploy plugins that do not go through maven-deploy-plugin may
        // ignore the property: then it settles nothing.
        let other_deployer = chain.links.iter().any(|(_, pom)| {
            pom.plugins.iter().any(|d| {
                matches!(
                    d.artifact.as_deref(),
                    Some("nexus-staging-maven-plugin" | "central-publishing-maven-plugin")
                )
            })
        });
        let tycho = p
            .packaging
            .as_deref()
            .map(str::trim)
            .filter(|k| is_tycho_packaging(k));
        if role == ModuleRole::Primary && tycho.is_some() {
            out.diag(
                at(f, p.line),
                Severity::Info,
                DiagCode::UnevaluatedExpression,
                format!(
                    "packaging {} is an Eclipse Tycho (p2) unit, not a Maven artifact; no publication",
                    tycho.unwrap_or_default()
                ),
            );
        } else if role == ModuleRole::Primary
            && !other_deployer
            && deploy_skip.as_deref().map(str::trim) == Some("true")
        {
            out.diag(
                at(f, p.line),
                Severity::Info,
                DiagCode::UnevaluatedExpression,
                "maven.deploy.skip is true for this module (own or inherited property); no publication"
                    .into(),
            );
        } else if role == ModuleRole::Primary {
            match (&eff.group, &eff.artifact) {
                // `&name;` is an XML entity reference, left unexpanded (no
                // DTD processing): never part of a real coordinate.
                (Some(g), Some(a))
                    if !g.contains("${")
                        && !a.contains("${")
                        && !g.contains('&')
                        && !a.contains('&') =>
                {
                    let literal =
                        |s: &Option<String>| s.as_deref().is_some_and(|s| !s.contains("${"));
                    let exact = literal(&p.group) && literal(&p.artifact);
                    let version = match eff.version.as_deref() {
                        Some(v)
                            if v.contains('&')
                                || v.contains('$')
                                || p.version_or_parent()
                                    .is_some_and(|v| eff.doubt(v, p, None).is_some()) =>
                        {
                            out.diag(
                                at(f, p.line),
                                Severity::Warn,
                                DiagCode::UnevaluatedExpression,
                                format!(
                                    "publication version {v:?} is an unexpanded reference or can be another one; version unknown"
                                ),
                            );
                            None
                        }
                        v => v.map(str::to_string),
                    };
                    let name = [&p.group_or_parent(), &p.artifact.as_deref()];
                    let doubt = name
                        .iter()
                        .any(|s| s.is_some_and(|s| eff.doubt(s, p, None).is_some()));
                    if doubt {
                        out.diag(
                            at(f, p.line),
                            Severity::Info,
                            DiagCode::UnevaluatedExpression,
                            crate::model::computed_name::note(&format!(
                                "{0}:{0}",
                                crate::model::computed_name::ANY
                            )),
                        );
                    }
                    publishes = true;
                    out.publication(Publication {
                        module,
                        coordinate: maven_coord(g, a),
                        version,
                        confidence: if exact && !doubt {
                            Confidence::Exact
                        } else {
                            Confidence::Inferred
                        },
                        provenance: at(f, p.line),
                    });
                }
                (g, a) => out.diag(
                    at(f, p.line),
                    Severity::Warn,
                    DiagCode::UnevaluatedExpression,
                    format!(
                        "publication coordinate {}:{} not determinable{ext_note}",
                        g.as_deref().unwrap_or("?"),
                        a.as_deref().unwrap_or("?")
                    ),
                ),
            }
        }

        let pp = pom_publish(chain, publishes);
        if p.parent.is_some() {
            if let Some(d) = out.out.dependencies.get_mut(parent_row) {
                d.published = row_published(&pp, d.scope, false, None);
            }
        }

        // Dependencies, imported BOMs, build and reporting plugins and the
        // build plugins' own dependencies (`build-plugin` scope: the build's
        // tooling, not the artifact's classpath).
        // A dependency of a parent has another name here, when it is named
        // with a property that this POM changes. The row of the parent has
        // the parent's.
        let mut named = chain.links.iter().skip(1).flat_map(|(_, q)| {
            let computed = |s: &Option<String>| s.as_deref().is_some_and(|s| s.contains("${"));
            let of = q.deps.iter();
            of.filter(move |d| {
                step(1);
                let profile = d.profile.and_then(|i| q.profiles.get(i));
                profile.is_none_or(|p| is_auto(p, eff.config))
                    && (computed(&d.group) || computed(&d.artifact))
            })
            .map(move |d| (q, d))
        });
        let renamed = named.by_ref().take(MAX_RENAMED).any(|(q, d)| {
            let theirs = |n: &str| {
                step(q.properties.len());
                let mut own = q.properties.iter().rev();
                own.find(|(k, _)| k == n).map(|(_, v)| v.as_str())
            };
            let name = |s: &Option<String>| {
                let s = s.as_deref().unwrap_or("");
                let other = interp_with(s, theirs, max);
                let own = p
                    .profiles
                    .iter()
                    .any(|x| is_auto(x, eff.config) && !x.properties.is_empty())
                    || eff.config.is_some();
                s.contains("${")
                    && (other.value != eff.expand(s, p, None, max).value
                        || (own && eff.doubt(s, p, None).is_some()))
            };
            name(&d.group) || name(&d.artifact)
        });
        if renamed || named.next().is_some() {
            out.diag(
                at(f, p.line),
                Severity::Info,
                DiagCode::UnevaluatedExpression,
                crate::model::not_in_full::SECTION.into(),
            );
        }

        // What this POM declares again, by the name as it is written, also
        // in a profile, and what they manage for their own dependencies.
        let mut redeclared: HashMap<Written<'_>, Vec<(String, String)>> = HashMap::new();
        // The last profile that can be active and declares it, and what each
        // profile declares itself, by its place.
        let mut last_of: HashMap<Written<'_>, (usize, String)> = HashMap::new();
        let mut in_profile: HashMap<(usize, Written<'_>), (String, bool)> = HashMap::new();
        for d in &p.deps {
            step(1);
            let by = match d.profile.and_then(|i| p.profiles.get(i)) {
                None => Some("a second declaration".to_string()),
                Some(x) => is_auto(x, eff.config).then(|| by_profile(x)),
            };
            if let (Some(i), Some(g), Some(a)) = (d.profile, &d.group, &d.artifact) {
                let name = || (g.as_str(), a.as_str(), d.spelled());
                let version = d.version.clone().unwrap_or_default();
                if by.is_some() {
                    last_of.insert(name(), (i, version.clone()));
                }
                let first = in_profile.entry((i, name()));
                let first = first.or_insert_with(|| (version.clone(), false));
                first.1 |= first.0 != version;
            }
            if let (Some(g), Some(a), Some(by)) = (&d.group, &d.artifact, by) {
                let all = redeclared.entry((g, a, d.spelled())).or_default();
                // One other version than the first is enough.
                let version = d.version.clone().unwrap_or_default();
                if all.len() < 2 && all.iter().all(|(v, _)| *v != version) {
                    all.push((version, by));
                }
            }
        }
        let twice = written_twice(
            chain,
            eff.config,
            |q| &q.deps,
            true,
            |s, profile| eff.expand(s, p, profile, max).value,
        );
        // Dependencies whose name is not known: each can be one for the same
        // package.
        let active = |q: &PomModel, d: &RawDep| {
            let of = d.profile.and_then(|i| q.profiles.get(i));
            of.is_none_or(|x| is_auto(x, eff.config))
        };
        let nameless = chain.links.iter().flat_map(|(_, q)| {
            let all = q.deps.iter().filter(move |d| active(q, d));
            all.filter_map(|d| Some((d.group.as_ref()?, d.artifact.as_ref()?, d)))
        });
        let nameless = nameless.filter(|(g, a, d)| {
            step(1);
            let kind = [&d.kind, &d.classifier].into_iter().flatten();
            [*g, *a].into_iter().chain(kind).any(|s| {
                let open = || eff.expand(s, p, None, max).value.contains("${");
                s.contains("${") && (open() || eff.doubt(s, p, None).is_some())
            })
        });
        let nameless: Vec<_> = nameless.take(MAX_VAGUE + 1).collect();
        let mut gated: HashMap<(usize, ManagedKey), &Option<String>> = HashMap::new();
        // The last profile that can be active and manages it.
        let mut last_managed: HashMap<ManagedKey, (usize, &Option<String>)> = HashMap::new();
        for d in &p.managed {
            step(1);
            if let (Some(i), Some(g), Some(a)) = (d.profile, &d.group, &d.artifact) {
                let v = &d.version;
                let name = |s: &str| eff.expand(s, p, d.profile, max).value;
                let key = (name(g), name(a), variant(d, name));
                if p.profiles.get(i).is_some_and(|x| is_auto(x, eff.config)) {
                    last_managed.insert(key.clone(), (i, v));
                }
                gated.insert((i, key), v);
            }
        }
        // The build plugins that the POM has with two versions: Maven merges
        // them, and one counts.
        let mut plugins: HashMap<(String, String), (&RawDep, bool, bool)> = HashMap::new();
        for d in p.plugins.iter().filter(|d| active(p, d)) {
            step(1);
            if let (Some(g), Some(a)) = (&d.group, &d.artifact) {
                let name = |s: &str| eff.expand(s, p, d.profile, max).value;
                let first = plugins.entry((name(g), name(a)));
                let first = first.or_insert((d, false, false));
                let e = first.0;
                // A profile that says no version leaves that of its POM. Of
                // two in one list the last counts, also with none, and one
                // that is written in another way can have that of a parent.
                let raw = (&e.group, &e.artifact) != (&d.group, &d.artifact);
                let both = e.version.is_some() && d.version.is_some();
                let both = both || e.profile == d.profile;
                first.1 |= e.version != d.version && (both || raw);
                first.2 |= raw;
                if e.version.is_none() {
                    first.0 = d;
                }
            }
        }
        // One whose name is not known can be each that it fits.
        let loose: Vec<(String, String, &RawDep)> = plugins
            .iter()
            .filter(|((g, a), _)| g.contains("${") || a.contains("${"))
            .map(|((g, a), x)| (g.clone(), a.clone(), x.0))
            .take(MAX_VAGUE + 1)
            .collect();
        for ((g, a), x) in &mut plugins {
            let far = loose.len() > MAX_VAGUE;
            let fits = loose.iter().filter(|(h, b, d)| {
                !std::ptr::eq(*d, x.0) && can_stand_for(h, g) && can_stand_for(b, a)
            });
            for (_, _, d) in fits {
                x.1 |= d.version != x.0.version;
                x.2 = true;
            }
            x.1 |= far;
            x.2 |= far;
        }
        // A parent that names one in another way.
        if !plugins.is_empty() {
            for (_, q) in chain.links.iter().skip(1) {
                for d in q.plugins.iter().filter(|d| active(q, d)) {
                    step(1);
                    if let (Some(g), Some(a)) = (&d.group, &d.artifact) {
                        let name = |s: &str| eff.expand(s, p, None, max).value;
                        if let Some(first) = plugins.get_mut(&(name(g), name(a))) {
                            let e = first.0;
                            let raw = (&e.group, &e.artifact) != (&d.group, &d.artifact);
                            first.1 |= raw && e.version != d.version;
                            first.2 |= raw;
                        }
                    }
                }
            }
        }
        let mut imports = Vec::new();
        for d in &p.managed {
            let (scope, doubt) = scope_of(d, &eff.props, max);
            if scope == Scope::Import {
                imports.push(d);
            }
            // It can be the import of a BOM, which has a row.
            let note = match doubt {
                Some(Doubt::Entity) => crate::model::not_in_full::ENTITY,
                Some(Doubt::Undefined) => crate::model::not_in_full::SECTION,
                None => continue,
            };
            out.diag(
                at(f, d.line),
                Severity::Info,
                DiagCode::UnevaluatedExpression,
                note.into(),
            );
        }
        let twice_there = |d: &RawDep| {
            let name = |s: &str| eff.expand(s, p, d.profile, max).value;
            let (Some(g), Some(a)) = (&d.group, &d.artifact) else {
                return false;
            };
            active(p, d) && plugins.get(&(name(g), name(a))).is_some_and(|x| x.1)
        };
        let two_names: HashMap<String, usize> = plugins
            .iter()
            .filter(|(_, x)| x.2)
            .map(|((g, a), _)| (format!("{g}:{a}"), 0))
            .collect();
        let tools_there = clashing_tools(chain, p, eff, &two_names, max);
        let of_tools = p.plugin_deps.iter().enumerate();
        let rows = p
            .deps
            .iter()
            .map(|d| (d, false, false))
            .chain(imports.into_iter().map(|d| (d, false, false)))
            .chain(p.plugins.iter().map(|d| (d, true, twice_there(d))))
            .chain(of_tools.map(|(i, d)| (d, true, tools_there.contains(&i))))
            .chain(p.report_plugins.iter().map(|d| (d, true, false)));
        for (d, plugin, twice_there) in rows {
            let (Some(rg), Some(ra)) = (&d.group, &d.artifact) else {
                out.diag(
                    at(f, d.line),
                    Severity::Warn,
                    DiagCode::ParseError,
                    "dependency without groupId or artifactId".into(),
                );
                continue;
            };
            let of = d.profile;
            let g = eff.expand(rg, p, of, max);
            let a = eff.expand(ra, p, of, max);
            let raw_name = format!("{rg}:{ra}");
            // Another package, when what names it has another value.
            let renamed = eff.doubt(rg, p, of).or_else(|| eff.doubt(ra, p, of));
            if let Some(by) = &renamed {
                out.diag(
                    at(f, d.line),
                    Severity::Info,
                    DiagCode::UnevaluatedExpression,
                    format!("{raw_name}: its name can be another one: {by}"),
                );
                out.diag(
                    at(f, d.line),
                    Severity::Info,
                    DiagCode::UnevaluatedExpression,
                    crate::model::not_in_full::SECTION.into(),
                );
            }
            let (scope, doubt) = match plugin {
                true => (Scope::BuildPlugin, None),
                false => scope_of(d, &eff.props, max),
            };
            if let Some(doubt) = doubt {
                let note = match doubt {
                    Doubt::Entity => crate::model::not_in_full::ENTITY.to_string(),
                    Doubt::Undefined => {
                        format!("{raw_name}: its scope needs evaluation{ext_note}")
                    }
                };
                let code = DiagCode::UnevaluatedExpression;
                out.diag(at(f, d.line), Severity::Info, code, note);
            }
            let mut unresolved: Vec<String> = g.unresolved.clone();
            unresolved.extend(a.unresolved.iter().cloned());
            if g.capped || a.capped {
                out.diag(
                    at(f, d.line),
                    Severity::Warn,
                    DiagCode::DepthCap,
                    format!("{raw_name}: property expansion deeper than {max}"),
                );
            }
            let entity = xml::entity_at(&g.value).or(xml::entity_at(&a.value));
            if !unresolved.is_empty() || g.capped || a.capped || entity.is_some() {
                let reason = if g.capped || a.capped {
                    "property expansion hit the depth cap".to_string()
                } else if unresolved.is_empty() {
                    "the name has an XML entity, which is not expanded".to_string()
                } else {
                    format!(
                        "property {} undefined{ext_note}",
                        unresolved
                            .iter()
                            .map(|u| format!("${{{u}}}"))
                            .collect::<Vec<_>>()
                            .join(", ")
                    )
                };
                let constraint = d.version.as_deref().map(|v| {
                    let mut c = version_constraint(&eff.expand(v, p, of, max).value).0;
                    c.raw = v.to_string();
                    // The row has the text as it is written.
                    c.parsed &= !v.contains("${");
                    c
                });
                let mut row = dep(
                    module,
                    maven_coord(&g.value, &a.value),
                    raw_name,
                    constraint,
                    scope,
                    DepSource::Declared,
                    Resolution::Unresolved { reason },
                    at(f, d.line),
                );
                row.published = published(&pp, scope, d.in_profile, None, doubt);
                out.dependency(row);
                continue;
            }
            // The same dependency again replaces this one.
            let own = (rg.as_str(), ra.as_str(), d.spelled());
            let again = redeclared.get(&own).filter(|_| !plugin && of.is_none());
            let written = d.version.as_deref().unwrap_or("");
            let again = again.and_then(|all| all.iter().find(|(v, _)| v != written));
            let mut doubt_of = again.map(|(_, by)| by.clone());
            if let Some(i) = of.filter(|_| !plugin) {
                // Of two in one profile the last counts, and so does that of
                // a later profile which can be active too.
                let own = (rg.as_str(), ra.as_str(), d.spelled());
                let later = last_of.get(&own).filter(|(j, v)| *j > i && v != written);
                if let Some(x) = later.and_then(|(j, _)| p.profiles.get(*j)) {
                    doubt_of = Some(by_profile(x));
                } else if in_profile.get(&(i, own)).is_some_and(|x| x.1) {
                    doubt_of = Some("a second declaration".into());
                }
            }
            if !twice.is_empty() && !plugin && doubt_of.is_none() {
                let (first, second) = files_as(d, |s| eff.expand(s, p, of, max).value);
                let mut all = std::iter::once(first).chain(second);
                if all.any(|kind| twice.contains(&(g.value.clone(), a.value.clone(), kind))) {
                    doubt_of = Some("a second declaration".into());
                }
            }
            if !plugin && doubt_of.is_none() {
                let mut all = nameless.iter().take(MAX_VAGUE);
                let other = all.find(|(x, y, e)| {
                    ((*x, *y) != (rg, ra) || e.spelled() != d.spelled())
                        && e.version != d.version
                        && can_stand_for(x, &g.value)
                        && can_stand_for(y, &a.value)
                });
                let other = other.or(nameless.get(MAX_VAGUE));
                doubt_of = other.map(|(x, y, _)| format!("the dependency {x}:{y}"));
            }
            if twice_there {
                doubt_of = Some("a second declaration".into());
            }
            // A parent that is not here can declare the same and write the
            // name in another way.
            // The `<plugins>` of it stands above a `<pluginManagement>` here.
            if d.hangs_on_parents() {
                doubt_of = doubt_of.or_else(|| chain.open());
            }
            // Another file, when what names that has another value.
            if !plugin && doubt_of.is_none() {
                let mut kind = [&d.kind, &d.classifier].into_iter().flatten();
                doubt_of = kind.find_map(|s| eff.doubt(s, p, of));
            }
            let (version, source) = match &d.version {
                Some(v) => (Some(v.clone()), DepSource::Declared),
                None if !plugin => {
                    let kind = variant(d, |s| eff.expand(s, p, of, max).value);
                    let unknown = kind.contains("${");
                    let key = (g.value.clone(), a.value.clone(), kind);
                    // The profile's own entry, then that of the chain.
                    let own = of.and_then(|i| gated.get(&(i, key.clone())));
                    match (own, eff.managed.get(&key)) {
                        (Some(v), _) => {
                            let later = last_managed.get(&key);
                            let later = later.filter(|(j, w)| of < Some(*j) && w != v);
                            let by = later.and_then(|(j, _)| p.profiles.get(*j));
                            doubt_of = doubt_of.or_else(|| by.map(by_profile));
                            if doubt_of.is_none() && eff.twice.contains(&key) {
                                doubt_of = Some("a second entry".into());
                            }
                            managed_row((*v).clone())
                        }
                        (None, Some(m)) => {
                            doubt_of = doubt_of.or_else(|| m.doubt.clone());
                            managed_row(m.version.clone())
                        }
                        // One with a type or classifier that is not known.
                        (None, None) if unknown => {
                            let (g, a, _) = key;
                            let first = (g.clone(), a.clone(), String::new());
                            let any = eff.managed.range(first..).next();
                            let any = any.filter(|(k, _)| k.0 == g && k.1 == a);
                            doubt_of = Some("its classifier".into());
                            managed_row(any.and_then(|(_, m)| m.version.clone()))
                        }
                        (None, None) => (None, DepSource::Declared),
                    }
                }
                None => (None, DepSource::Declared),
            };
            let constraint = version.map(|v| {
                let iv = eff.expand(&v, p, of, max);
                if iv.capped {
                    out.diag(
                        at(f, d.line),
                        Severity::Warn,
                        DiagCode::DepthCap,
                        format!("version {v}: property expansion deeper than {max}"),
                    );
                }
                let (mut c, reason) = version_constraint(&iv.value);
                if reason.is_some() {
                    c.raw = v.clone();
                }
                let by = doubt_of.or_else(|| eff.doubt(&v, p, of));
                let other = by.map(|by| format!("version can be another one: {by}"));
                if let Some(reason) = reason.or(other) {
                    c.parsed = false;
                    out.diag(
                        at(f, d.line),
                        Severity::Info,
                        DiagCode::UnevaluatedExpression,
                        format!("{g}:{a}: {reason}{ext_note}", g = g.value, a = a.value),
                    );
                }
                c
            });
            let target = match sibling.get(&(g.value.clone(), a.value.clone())) {
                _ if renamed.is_some() => Resolution::Unresolved {
                    reason: "its name can be another one".into(),
                },
                Some(&m) if m != module => Resolution::InternalResolved { module: m },
                _ => Resolution::Pending,
            };
            let mut row = dep(
                module,
                maven_coord(&g.value, &a.value),
                raw_name,
                constraint,
                scope,
                source,
                target,
                at(f, d.line),
            );
            row.published = published(
                &pp,
                scope,
                d.in_profile,
                Some((g.value.as_str(), a.value.as_str())),
                doubt,
            );
            out.dependency(row);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn interpolation_resolves_nested_and_reports_missing() {
        let props: HashMap<String, String> = [
            ("a".to_string(), "${b}-x".to_string()),
            ("b".to_string(), "1".to_string()),
        ]
        .into_iter()
        .collect();
        let r = interp("${a}/${zz}", &props, 4);
        assert_eq!(r.value, "1-x/${zz}");
        assert_eq!(r.unresolved, ["zz"]);
        assert!(!r.capped);

        let cyc: HashMap<String, String> = [
            ("a".to_string(), "${b}".to_string()),
            ("b".to_string(), "${a}".to_string()),
        ]
        .into_iter()
        .collect();
        assert!(interp("${a}", &cyc, 4).capped);

        let bomb: HashMap<String, String> = [("a".to_string(), "${a}${a}".to_string())]
            .into_iter()
            .collect();
        assert!(interp("${a}", &bomb, 64).capped);
    }

    #[test]
    fn parse_pom_reads_sections_and_profiles() {
        let src = r#"<project>
  <parent><groupId>p</groupId><artifactId>pa</artifactId><version>1</version><relativePath/></parent>
  <artifactId>me</artifactId>
  <properties><x.version>2</x.version></properties>
  <dependencies><dependency><groupId>g</groupId><artifactId>a</artifactId></dependency></dependencies>
  <build><plugins><plugin><artifactId>maven-jar-plugin</artifactId></plugin></plugins></build>
  <profiles><profile><modules><module>extra</module></modules>
    <dependencies><dependency><groupId>g</groupId><artifactId>b</artifactId><optional>true</optional></dependency></dependencies>
  </profile></profiles>
</project>"#;
        let m = parse_pom("pom.xml", "b", src, &Limits::DEFAULT).unwrap();
        assert_eq!(m.group_or_parent(), Some("p"));
        assert_eq!(m.version_or_parent(), Some("1"));
        assert_eq!(
            m.parent.as_ref().unwrap().relative_path.as_deref(),
            Some("")
        );
        assert_eq!(m.properties, [("x.version".to_string(), "2".to_string())]);
        assert_eq!(m.deps.len(), 2);
        assert_eq!(m.deps[1].optional.as_deref(), Some("true"));
        assert_eq!(
            m.plugins[0].group.as_deref(),
            Some("org.apache.maven.plugins")
        );
        assert_eq!(m.modules, [("extra".to_string(), 7)]);
        assert!(parse_pom("pom.xml", "b", "<settings/>", &Limits::DEFAULT).is_err());
    }

    fn read(spec: &[(&str, &str)]) -> crate::parser::ParseOutput {
        let files: Vec<SourceFile> = spec
            .iter()
            .map(|(p, t)| SourceFile {
                path: (*p).into(),
                blob_oid: "a".repeat(40),
                kind: crate::parser::FileKind::Manifest,
                bytes: t.as_bytes().to_vec(),
            })
            .collect();
        let snapshot = SnapshotId {
            repo_id: "h/r".into(),
            ref_name: "refs/heads/main".into(),
            commit: "c".repeat(40),
        };
        crate::parser::EcosystemParser::parse(
            &super::super::JvmParser,
            &ParseInput {
                snapshot: &snapshot,
                files: &files,
                unread: &[],
                gitlinks: &[],
                symlinks: &[],
                superproject_url: "",
                limits: &Limits::DEFAULT,
            },
        )
    }

    /// The lines with a note that the POM is not read in full.
    fn noted(pom: &str) -> Vec<u32> {
        read(&[("pom.xml", pom)])
            .diagnostics
            .iter()
            .filter(|d| d.message.starts_with(crate::model::not_in_full::PREFIX))
            .filter_map(|d| d.provenance.line)
            .collect()
    }

    const DOCTYPE: &str = "<!DOCTYPE project [<!ENTITY x SYSTEM \"x.xml\">]>\n";

    fn pom(body: &str) -> String {
        format!(
            "{DOCTYPE}<project><groupId>g</groupId><artifactId>a</artifactId><version>1</version>\n{body}\n</project>\n"
        )
    }

    /// An entity is not expanded, so what it stands for is not known.
    #[test]
    fn an_entity_that_can_hold_a_declaration_is_noted() {
        for body in [
            "&x;",
            "<dependencies>&x;</dependencies>",
            "<dependencies>&a-name-that-is-longer-than-most;</dependencies>",
            "<dependencies><dependency><groupId>g</groupId><artifactId>b</artifactId></dependency>&x;</dependencies>",
            "<dependencies><dependency>&x;<groupId>g</groupId><artifactId>b</artifactId></dependency></dependencies>",
            "<dependencyManagement>&x;</dependencyManagement>",
            "<dependencyManagement><dependencies>&x;</dependencies></dependencyManagement>",
            "<dependencyManagement><dependencies><dependency><groupId>g</groupId><artifactId>b</artifactId><scope>&x;</scope></dependency></dependencies></dependencyManagement>",
            "<parent>&x;</parent>",
            "<parent><groupId>&x;</groupId><artifactId>p</artifactId><version>1</version></parent>",
            "<properties>&x;</properties>",
            "<modules>&x;</modules>",
            "<modules><module>&x;</module></modules>",
            "<profiles>&x;</profiles>",
            "<profiles><profile>&x;</profile></profiles>",
            "<profiles><profile><dependencies>&x;</dependencies></profile></profiles>",
            "<build>&x;</build>",
            "<build><plugins>&x;</plugins></build>",
            "<build><plugins><plugin>&x;</plugin></plugins></build>",
            "<build><plugins><plugin><artifactId>p</artifactId><dependencies>&x;</dependencies></plugin></plugins></build>",
            "<build><pluginManagement><plugins>&x;</plugins></pluginManagement></build>",
            "<build><extensions>&x;</extensions></build>",
            "<build><extensions><extension>&x;</extension></extensions></build>",
            "<build><plugins><plugin><artifactId>maven-compiler-plugin</artifactId><configuration>&x;</configuration></plugin></plugins></build>",
            "<build><plugins><plugin><artifactId>maven-compiler-plugin</artifactId><configuration><annotationProcessorPaths>&x;</annotationProcessorPaths></configuration></plugin></plugins></build>",
            "<build><plugins><plugin><artifactId>maven-compiler-plugin</artifactId><executions>&x;</executions></plugin></plugins></build>",
            "<build><plugins><plugin><artifactId>maven-shade-plugin</artifactId><executions><execution><configuration><artifactSet>&x;</artifactSet></configuration></execution></executions></plugin></plugins></build>",
            "<reporting><plugins>&x;</plugins></reporting>",
        ] {
            let mut lines = noted(&pom(body));
            lines.dedup();
            assert_eq!(lines, [3], "{body}");
        }
    }

    /// Each place that is looked into, by an entity in it alone.
    #[test]
    fn every_place_that_is_looked_into_has_its_effect() {
        let plugin = |id: &str, more: &str| {
            format!(
                "<build><plugins><plugin><artifactId>{id}</artifactId>{more}</plugin></plugins></build>"
            )
        };
        let shade = |more: &str| plugin("maven-shade-plugin", more);
        let run = |more: &str| {
            shade(&format!(
                "<executions><execution>{more}</execution></executions>"
            ))
        };
        let set = |more: &str| shade(&format!("<configuration>{more}</configuration>"));
        let dep =
            |more: &str| format!("<dependencies><dependency>{more}</dependency></dependencies>");
        let profile = |more: &str| format!("<profiles><profile>{more}</profile></profiles>");
        const B: &str = "<groupId>g</groupId><artifactId>b</artifactId>";
        for body in [
            // The runs of a plugin, and what these are set to.
            run("<phase>&x;</phase>"),
            run("<goals>&x;</goals>"),
            run("<goals><goal>&x;</goal></goals>"),
            run("<configuration>&x;</configuration>"),
            set("<createDependencyReducedPom>&x;</createDependencyReducedPom>"),
            set("<shadedArtifactAttached>&x;</shadedArtifactAttached>"),
            set("<artifactSet><includes>&x;</includes></artifactSet>"),
            set("<artifactSet><includes><include>&x;</include></includes></artifactSet>"),
            set("<artifactSet><excludes>&x;</excludes></artifactSet>"),
            set("<artifactSet><excludes><exclude>&x;</exclude></excludes></artifactSet>"),
            plugin(
                "flatten-maven-plugin",
                "<configuration><flattenMode>&x;</flattenMode></configuration>",
            ),
            plugin(
                "flatten-maven-plugin",
                "<configuration><pomElements><dependencies>&x;</dependencies></pomElements></configuration>",
            ),
            plugin(
                "flatten-maven-plugin",
                "<configuration><pomElements>&x;</pomElements></configuration>",
            ),
            // Its name, which says whether these count.
            plugin("&x;", ""),
            plugin("p", "<groupId>&x;</groupId>"),
            // The names of a dependency and of a parent.
            dep("<groupId>&x;</groupId><artifactId>b</artifactId>"),
            dep("<groupId>g</groupId><artifactId>&x;</artifactId>"),
            dep(&format!("{B}<scope>&x;</scope>")),
            dep(&format!("{B}<optional>&x;</optional>")),
            "<parent><groupId>g</groupId><artifactId>&x;</artifactId></parent>".to_string(),
            // The parts of a profile.
            profile("<build>&x;</build>"),
            profile("<dependencyManagement>&x;</dependencyManagement>"),
            profile("<modules>&x;</modules>"),
            profile("<properties>&x;</properties>"),
            profile("<reporting>&x;</reporting>"),
        ] {
            assert_eq!(noted(&pom(&body)).first(), Some(&3), "{body}");
        }
        for body in [
            plugin("p", "<configuration>&x;</configuration>"),
            plugin("p", "<executions>&x;</executions>"),
            run("<id>&x;</id>"),
            set("<finalName>&x;</finalName>"),
            set("<createSourcesJar>&x;</createSourcesJar>"),
            dep(&format!("{B}<type>&x;</type>")),
            profile("<id>&x;</id>"),
        ] {
            assert_eq!(noted(&pom(&body)), [0; 0], "{body}");
        }
        // The configuration of a plugin whose name is not known can be that
        // of any: the note is on the name, and there is only that one.
        let first = "<build><plugins><plugin>\n<configuration>&x;</configuration>\n<artifactId>&y;</artifactId></plugin></plugins></build>";
        assert_eq!(noted(&pom(first)).first(), Some(&4));
    }

    /// Text, a version and what no build reads a name from hold none; the
    /// five entities of XML and a character by its number are known.
    #[test]
    fn an_entity_that_holds_no_declaration_is_not_noted() {
        const DEP: &str =
            "<dependencies><dependency><groupId>g</groupId><artifactId>b</artifactId>";
        for body in [
            "<name>R&eacute;sum&eacute;</name><description>a&nbsp;b &x;</description>",
            "<organization><name>&copy; A</name></organization>",
            "<developers><developer><name>&x;</name></developer></developers>",
            "<licenses>&x;</licenses>",
            "<properties><v>&x;</v></properties>",
            "<dependencies><!-- &x; --><![CDATA[&x;]]>&amp;&lt;&gt;&quot;&apos;&#65;&#x42;& x;</dependencies>",
            &format!("{DEP}<version>&x;</version></dependency></dependencies>"),
            &format!("{DEP}<exclusions>&x;</exclusions></dependency></dependencies>"),
            "<build><finalName>&x;</finalName></build>",
            "<build><plugins><plugin><artifactId>p</artifactId><configuration>&x;</configuration></plugin></plugins></build>",
        ] {
            assert_eq!(noted(&pom(body)), [0; 0], "{body}");
        }
    }

    /// A name with an entity in it, directly or by a property, is no name.
    #[test]
    fn a_name_with_an_entity_is_not_known() {
        for (props, name) in [
            ("", "<groupId>g</groupId><artifactId>&x;</artifactId>"),
            ("", "<groupId>&x;.b</groupId><artifactId>b</artifactId>"),
            (
                "<n>&x;</n>",
                "<groupId>g</groupId><artifactId>${n}</artifactId>",
            ),
        ] {
            let out = read(&[(
                "pom.xml",
                &pom(&format!(
                    "<properties>{props}</properties><dependencies><dependency>{name}</dependency></dependencies>"
                )),
            )]);
            let [row] = out.dependencies.as_slice() else {
                panic!("{name}: {:?}", out.dependencies);
            };
            assert!(
                matches!(&row.target, Resolution::Unresolved { .. }),
                "{name}: {:?}",
                row.target
            );
        }
    }

    /// So is a parent, which is noted too.
    #[test]
    fn a_parent_with_an_entity_is_not_known() {
        for (name, known) in [
            ("<groupId>g</groupId><artifactId>p</artifactId>", true),
            ("<groupId>&x;</groupId><artifactId>p</artifactId>", false),
            ("<groupId>g</groupId><artifactId>&x;</artifactId>", false),
        ] {
            let parent = format!("<parent>{name}<version>&x;</version></parent>");
            let out = read(&[("pom.xml", &pom(&parent))]);
            let target = &out.dependencies[0].target;
            let unresolved = matches!(target, Resolution::Unresolved { .. });
            assert_eq!(unresolved, !known, "{name}: {target:?}");
        }
    }

    /// Twice the POM is about twice the work.
    #[test]
    fn the_work_of_entities_grows_with_the_pom() {
        for part in ["&amp;", "&amp", "<module>m&amp;</module>", "<!---->&", "&;"] {
            let steps = |n: usize| {
                let body = format!("<modules>{}</modules>", part.repeat(n));
                crate::work::steps_of(|| {
                    parse_pom("pom.xml", "b", &pom(&body), &Limits::DEFAULT).unwrap();
                })
            };
            let (one, two) = (steps(1000), steps(2000));
            assert!(one > 1000 && two < one * 5 / 2, "{part}: {one} {two}");
        }
    }

    /// The scope and `optional` say which rows there are and what they mean:
    /// a property is looked up, and an entity that it holds is noted.
    #[test]
    fn a_scope_behind_a_property_is_read_or_noted() {
        let run = |props: &str, more: &str| {
            let dep = format!(
                "<properties>{props}</properties><dependencies><dependency><groupId>g</groupId><artifactId>b</artifactId>{more}</dependency></dependencies>"
            );
            let out = read(&[("pom.xml", &pom(&dep))]);
            let said = out.diagnostics.len();
            (out.dependencies[0].scope, noted(&pom(&dep)).len(), said)
        };
        for (props, more, scope, notes, said) in [
            ("<s>test</s>", "<scope>${s}</scope>", Scope::Test, 0, 0),
            ("<s> test </s>", "<scope> ${s} </scope>", Scope::Test, 0, 0),
            (
                "<s>true</s>",
                "<optional>${s}</optional>",
                Scope::Optional,
                0,
                0,
            ),
            (
                "<s>false</s>",
                "<optional>${s}</optional>",
                Scope::Compile,
                0,
                0,
            ),
            ("<s>&x;</s>", "<scope>${s}</scope>", Scope::Compile, 1, 1),
            (
                "<s>&x;</s>",
                "<optional>${s}</optional>",
                Scope::Compile,
                1,
                1,
            ),
            (
                "<r>&x;</r><s>${r}</s>",
                "<scope>${s}</scope>",
                Scope::Compile,
                1,
                1,
            ),
            ("", "<scope>&x;</scope>", Scope::Compile, 1, 1),
            ("", "<optional>&x;</optional>", Scope::Compile, 1, 1),
            // Not known, and said so.
            ("", "<scope>${s}</scope>", Scope::Compile, 0, 1),
            ("", "<optional>${s}</optional>", Scope::Compile, 0, 1),
            ("<s>&x;</s>", "<scope>test</scope>", Scope::Test, 0, 0),
        ] {
            let got = run(props, more);
            assert_eq!(got, (scope, notes, said), "{props} {more}");
        }
        // One that may be the import of a BOM, which has a row.
        let bom = |props: &str, scope: &str| {
            let body = format!(
                "<properties>{props}</properties><dependencyManagement><dependencies><dependency><groupId>g</groupId><artifactId>b</artifactId><version>1</version><type>pom</type><scope>{scope}</scope></dependency></dependencies></dependencyManagement>"
            );
            let out = read(&[("pom.xml", &pom(&body))]);
            (out.dependencies.len(), noted(&pom(&body)).len())
        };
        assert_eq!(bom("", "import"), (1, 0));
        assert_eq!(bom("<s>import</s>", "${s}"), (1, 0));
        assert_eq!(bom("<s>test</s>", "${s}"), (0, 0));
        assert_eq!(bom("<s>&x;</s>", "${s}"), (0, 1));
        assert_eq!(bom("", "${s}"), (0, 1));
    }

    /// A character by its number is that character, however long the number
    /// is, and a number that is none is an entity.
    #[test]
    fn a_character_by_its_number_is_read_or_noted() {
        for (name, want, notes) in [
            ("b&#65;", "g:bA", 0),
            ("b&#0000000000000065;", "g:bA", 0),
            ("b&#x0000000000000041;", "g:bA", 0),
            ("b&#99999999999999;", "g:b&#99999999999999;", 1),
            ("b&#xD800;", "g:b&#xD800;", 1),
            ("b&#x110000;", "g:b&#x110000;", 1),
            ("b&#0;", "g:b&#0;", 1),
            ("b&#zz;", "g:b&#zz;", 1),
        ] {
            let dep = format!(
                "<dependencies><dependency><groupId>g</groupId><artifactId>{name}</artifactId></dependency></dependencies>"
            );
            let out = read(&[("pom.xml", &pom(&dep))]);
            let row = &out.dependencies[0];
            assert_eq!(row.coordinate.name, want, "{name}");
            assert_eq!(noted(&pom(&dep)).len(), notes, "{name}");
            let known = !matches!(row.target, Resolution::Unresolved { .. });
            assert_eq!(known, notes == 0, "{name}");
        }
    }

    /// A shade or flatten plugin may be among what an entity stands for.
    #[test]
    fn a_pom_with_an_entity_has_no_settled_published_form() {
        const DEP: &str = "<dependencies><dependency><groupId>g</groupId><artifactId>b</artifactId><version>1</version></dependency></dependencies>";
        for (more, want) in [
            ("", PublishedForm::Confirmed),
            (
                "<build><plugins>&x;</plugins></build>",
                PublishedForm::Unchecked,
            ),
        ] {
            let out = read(&[("pom.xml", &pom(&format!("{DEP}{more}")))]);
            let form = out.dependencies[0].published.as_ref().map(|p| p.form);
            assert_eq!(form, Some(want), "{more}");
        }
    }

    const LEFT: &str = "<groupId>x</groupId><artifactId>left</artifactId>";

    fn dep_of(rest: &str) -> String {
        format!("<dependency>{LEFT}{rest}</dependency>\n")
    }

    fn deps_of(all: &str) -> String {
        format!("<dependencies>\n{all}</dependencies>\n")
    }

    fn manages(all: &str) -> String {
        format!(
            "<dependencyManagement>{}</dependencyManagement>\n",
            deps_of(all)
        )
    }

    const ON: &str = "<activation><jdk>[17,)</jdk></activation>";

    fn profile(id: &str, body: &str) -> String {
        format!("<profile><id>{id}</id>{body}</profile>\n")
    }

    fn profiles(all: &str) -> String {
        format!("<profiles>{all}</profiles>\n")
    }

    /// The versions of `x:left` in the POM `app`, each with whether it is
    /// certain. `more`: other files of the repository.
    fn versions(app: &str, more: &[(&str, &str)]) -> Vec<(Option<String>, bool)> {
        let app = format!("<project><modelVersion>4.0.0</modelVersion>{app}</project>");
        let mut files = vec![("app/pom.xml", app.as_str())];
        files.extend(more);
        let out = read(&files);
        let rows = out
            .dependencies
            .iter()
            .filter(|d| d.provenance.path == "app/pom.xml" && d.coordinate.name == "x:left");
        rows.map(|d| {
            let c = d.constraint.as_ref();
            (c.map(|c| c.raw.clone()), c.is_none_or(|c| c.parsed))
        })
        .collect()
    }

    fn one(v: &str, certain: bool) -> Vec<(Option<String>, bool)> {
        vec![(Some(v.to_string()), certain)]
    }

    const ME: &str = "<groupId>g</groupId><artifactId>app</artifactId><version>1</version>\n";
    const V1: &str = "<properties><v>1</v></properties>\n";
    const V2: &str = "<properties><v>2</v></properties>\n";

    /// A profile that can be active without `-P` can change what a version
    /// is made with.
    #[test]
    fn a_version_that_a_profile_can_change_is_not_certain() {
        let uses = deps_of(&dep_of("<version>${v}</version>"));
        let run = |rest: &str| versions(&format!("{ME}{V1}{uses}{rest}"), &[]);
        assert_eq!(run(""), one("1", true));
        for on in [
            ON,
            "<activation><activeByDefault>true</activeByDefault></activation>",
            "<activation><property><name>!x</name></property></activation>",
            "<activation><activeByDefault>false</activeByDefault><jdk>17</jdk></activation>",
        ] {
            assert_eq!(
                run(&profiles(&profile("p", &format!("{on}{V2}")))),
                one("1", false)
            );
            // The same value, and another name.
            assert_eq!(
                run(&profiles(&profile("p", &format!("{on}{V1}")))),
                one("1", true)
            );
            let other = format!("{on}<properties><w>2</w></properties>");
            assert_eq!(run(&profiles(&profile("p", &other))), one("1", true));
        }
        for off in [
            "",
            "<activation><activeByDefault>false</activeByDefault></activation>",
        ] {
            assert_eq!(
                run(&profiles(&profile("p", &format!("{off}{V2}")))),
                one("1", true)
            );
        }
        // Behind another property.
        let app = format!(
            "{ME}<properties><v>${{w}}</v><w>1</w></properties>{uses}{}",
            profiles(&profile(
                "p",
                &format!("{ON}<properties><w>2</w></properties>")
            ))
        );
        assert_eq!(versions(&app, &[]), one("1", false));
        // The version of the project itself is no property.
        let app = format!(
            "{ME}{}{}",
            deps_of(&dep_of("<version>${project.version}</version>")),
            profiles(&profile(
                "p",
                &format!("{ON}<properties><version>2</version></properties>")
            ))
        );
        assert_eq!(versions(&app, &[]), one("1", true));
    }

    /// A dependency of a profile has the properties of that profile.
    #[test]
    fn a_dependency_of_a_profile_has_its_values() {
        let uses = deps_of(&dep_of("<version>${v}</version>"));
        let run = |all: &str| versions(&format!("{ME}{V1}{}", profiles(all)), &[]);
        let own = profile("p", &format!("{V2}{uses}"));
        assert_eq!(run(&own), one("2", true));
        assert_eq!(
            run(&profile("p", &format!("{ON}{V2}{uses}"))),
            one("2", true)
        );
        assert_eq!(run(&profile("p", &uses)), one("1", true));
        // Another profile can be active with it.
        let q = |v: &str| profile("q", &format!("{ON}<properties><v>{v}</v></properties>"));
        assert_eq!(run(&format!("{own}{}", q("3"))), one("2", false));
        assert_eq!(run(&format!("{own}{}", q("2"))), one("2", true));
        assert_eq!(
            run(&format!("{}{}", profile("p", &uses), q("3"))),
            one("1", false)
        );
        // What it manages is for it alone.
        let body = format!(
            "{V2}{}{}",
            manages(&dep_of("<version>${v}</version>")),
            deps_of(&dep_of(""))
        );
        assert_eq!(run(&profile("p", &body)), one("2", true));
    }

    /// The parent's profiles stand below what the child itself has.
    #[test]
    fn a_profile_of_a_parent_counts_up_to_the_child() {
        let parent = |rest: &str| {
            format!(
                "<project><groupId>g</groupId><artifactId>p</artifactId><version>1</version>\n{rest}</project>"
            )
        };
        let me = "<parent><groupId>g</groupId><artifactId>p</artifactId><version>1</version></parent>\n<artifactId>app</artifactId>\n";
        let uses = deps_of(&dep_of("<version>${v}</version>"));
        let gate = profiles(&profile("p", &format!("{ON}{V2}")));
        let p = parent(&format!("{V1}{gate}"));
        let run = |app: &str, p: &str| versions(&format!("{me}{app}"), &[("pom.xml", p)]);
        assert_eq!(run(&uses, &p), one("1", false));
        assert_eq!(run(&uses, &parent(V1)), one("1", true));
        let own = format!("<properties><v>3</v></properties>\n{uses}");
        assert_eq!(run(&own, &p), one("3", true));
        // A parent of another version is another POM.
        let other = parent(V1).replace("<version>1</version>", "<version>7</version>");
        assert_eq!(run(&uses, &other), one("1", false));
        assert_eq!(run(&own, &other), one("3", true));
        let managed = other.replace(V1, &manages(&dep_of("<version>1</version>")));
        assert_eq!(run(&deps_of(&dep_of("")), &managed), one("1", false));
        // The same version, behind a property.
        let same = parent("<properties><v>1</v><r>1</r></properties>").replacen(
            "<version>1</version>",
            "<version>${r}</version>",
            1,
        );
        assert_eq!(run(&uses, &same), one("1", true));
    }

    /// What manages a dependency: the nearest entry of its name, type and
    /// classifier, then the BOMs in their order.
    #[test]
    fn a_managed_version_is_that_of_the_same_entry() {
        let managed = |all: &str| {
            let app = format!("{ME}{V1}{}{}", manages(all), deps_of(&dep_of("")));
            versions(&app, &[])
        };
        let v = |v: &str, kind: &str| dep_of(&format!("<version>{v}</version>{kind}"));
        const TEST: &str = "<type>test-jar</type>";
        const CLASS: &str = "<classifier>c</classifier>";
        assert_eq!(managed(&v("1", "")), one("1", true));
        assert_eq!(managed(&v("1", "<type>jar</type>")), one("1", true));
        assert_eq!(
            managed(&format!("{}{}", v("1", ""), v("2", TEST))),
            one("1", true)
        );
        assert_eq!(
            managed(&format!("{}{}", v("1", ""), v("2", CLASS))),
            one("1", true)
        );
        assert_eq!(managed(&v("2", TEST)), [(None, true)]);
        assert_eq!(
            managed(&format!("{}{}", v("1", ""), v("2", ""))),
            one("1", false)
        );
        assert_eq!(
            managed(&format!("{}{}", v("1", ""), v("1", ""))),
            one("1", true)
        );
        // A classifier behind a property, and one that is not known.
        let class = |c: &str| {
            let one = dep_of(&format!("<version>1</version><classifier>{c}</classifier>"));
            let app = format!(
                "{ME}<properties><c>a</c></properties>{}{}",
                manages(&one),
                deps_of(&dep_of("<classifier>${c}</classifier>"))
            );
            versions(&app, &[])
        };
        assert_eq!(class("a"), one("1", true));
        assert_eq!(class("${c}"), one("1", true));
        assert_eq!(class("b"), [(None, true)]);
        let app = format!(
            "{ME}{}{}",
            manages(&v("1", CLASS)),
            deps_of(&dep_of("<classifier>${none}</classifier>"))
        );
        assert_eq!(versions(&app, &[]), one("1", false));
        // An entry of a profile.
        let run = |own: &str, gate: &str| {
            let app = format!(
                "{ME}{own}{}{}",
                deps_of(&dep_of("")),
                profiles(&profile("p", gate))
            );
            versions(&app, &[])
        };
        let gate = manages(&v("2", ""));
        let on = format!("{ON}{gate}");
        assert_eq!(run(&manages(&v("1", "")), &on), one("1", false));
        assert_eq!(run(&manages(&v("1", "")), &gate), one("1", true));
        assert_eq!(run(&manages(&v("2", "")), &on), one("2", true));
        assert_eq!(run("", &on), one("2", false));
        // A dependency that is there again.
        let twice =
            |a: &str, b: &str| versions(&format!("{ME}{}", deps_of(&format!("{a}{b}"))), &[]);
        let sure = |rows: Vec<(Option<String>, bool)>| rows.iter().all(|r| r.1);
        assert!(!sure(twice(&v("1", ""), &v("2", ""))));
        assert!(sure(twice(&v("1", ""), &v("2", TEST))));
        let again = |on: &str, b: &str| {
            let gate = profile("p", &format!("{on}{}", deps_of(b)));
            let app = format!("{ME}{}{}", deps_of(&v("1", "")), profiles(&gate));
            versions(&app, &[])[0].clone()
        };
        assert_eq!(again(ON, &v("2", "")), (Some("1".into()), false));
        assert_eq!(again(ON, &v("1", "")), (Some("1".into()), true));
        assert_eq!(again("", &v("2", "")), (Some("1".into()), true));
        // The one of the profile is what the profile says.
        let gate = profile("p", &format!("{ON}{}", deps_of(&v("2", ""))));
        let app = format!("{ME}{}{}", deps_of(&v("1", "")), profiles(&gate));
        assert_eq!(versions(&app, &[])[1], (Some("2".into()), true));
        // A plugin has the name of a dependency.
        let plugin = format!(
            "<build><plugins><plugin>{LEFT}<version>3</version></plugin></plugins></build>"
        );
        let app = format!("{app}{plugin}");
        assert!(versions(&app, &[]).contains(&(Some("3".into()), true)));
        // Two versions on one line are two rows.
        let line = format!("{}{}", v("1", ""), v("2", "")).replace('\n', "");
        assert_eq!(versions(&format!("{ME}{}", deps_of(&line)), &[]).len(), 2);
    }

    /// A BOM is read with its own properties, the nearest and first one
    /// first, and one that is not here can hold anything.
    #[test]
    fn a_bom_has_its_own_properties_and_its_place() {
        let bom = |name: &str, rest: &str| {
            format!(
                "<project><groupId>g</groupId><artifactId>{name}</artifactId><version>1</version>\n{rest}</project>"
            )
        };
        let import = |name: &str, v: &str| {
            format!(
                "<dependency><groupId>g</groupId><artifactId>{name}</artifactId><version>{v}</version><type>pom</type><scope>import</scope></dependency>\n"
            )
        };
        let entry = dep_of("<version>${v}</version>");
        let one_bom = bom("a", &format!("{V1}{}", manages(&entry)));
        let two = bom("b", &format!("{V2}{}", manages(&entry)));
        let none = bom("b", "");
        let all =
            |app: &str, a: &str, b: &str| versions(app, &[("a/pom.xml", a), ("b/pom.xml", b)]);
        let app = |imports: &str| {
            let own = "<properties><v>9</v></properties>\n";
            format!("{ME}{own}{}{}", manages(imports), deps_of(&dep_of("")))
        };
        let (a, b) = (import("a", "1"), import("b", "1"));
        assert_eq!(all(&app(&a), &one_bom, &two), one("1", true));
        assert_eq!(
            all(&app(&format!("{a}{b}")), &one_bom, &two),
            one("1", true)
        );
        assert_eq!(
            all(&app(&format!("{b}{a}")), &one_bom, &two),
            one("2", true)
        );
        assert_eq!(
            all(&app(&format!("{b}{a}")), &one_bom, &none),
            one("1", true)
        );
        // A property of the BOM that its profile can change, or that it
        // does not have.
        let gate = profiles(&profile("p", &format!("{ON}{V2}")));
        let gated = one_bom.replace("</project>", &format!("{gate}</project>"));
        assert_eq!(all(&app(&a), &gated, &two), one("1", false));
        assert!(!all(&app(&a), &one_bom.replace(V1, ""), &two)[0].1);
        // One that is not here, or not in this version, before it.
        let gone = import("gone", "1");
        assert_eq!(
            all(&app(&format!("{gone}{a}")), &one_bom, &two),
            one("1", false)
        );
        assert_eq!(
            all(&app(&format!("{a}{gone}")), &one_bom, &two),
            one("1", true)
        );
        assert_eq!(
            all(&app(&import("a", "2")), &one_bom, &two),
            one("1", false)
        );
        let later = format!("{}{a}", import("b", "2"));
        assert_eq!(all(&app(&later), &one_bom, &none), one("1", false));
        // One that only a profile imports.
        let gate = profiles(&profile("p", &format!("{ON}{}", manages(&a))));
        let own = format!("{ME}{}{gate}", deps_of(&dep_of("")));
        assert_eq!(all(&own, &one_bom, &two), one("1", false));
        // The child's comes before the parent's.
        let parent = bom("p", &manages(&b));
        let app = format!(
            "<parent><groupId>g</groupId><artifactId>p</artifactId><version>1</version></parent>\n<artifactId>app</artifactId>\n{}{}",
            manages(&a),
            deps_of(&dep_of(""))
        );
        let more = [
            ("pom.xml", parent.as_str()),
            ("a/pom.xml", &one_bom),
            ("b/pom.xml", &two),
        ];
        assert_eq!(versions(&app, &more), one("1", true));
    }

    /// A name that a profile can change, and one that a child does.
    #[test]
    fn a_name_that_can_be_another_is_noted() {
        let notes = |files: &[(&str, &str)], path: &str| {
            let out = read(files);
            let of = out.diagnostics.iter().filter(|d| {
                d.provenance.path == path && d.message == crate::model::not_in_full::SECTION
            });
            of.count()
        };
        let named = "<dependency><groupId>x</groupId><artifactId>left_${v}</artifactId><version>1</version></dependency>\n";
        let app = |rest: &str| format!("<project>{ME}{V1}{}{rest}</project>", deps_of(named));
        let gate = |on: &str| profiles(&profile("p", &format!("{on}{V2}")));
        assert_eq!(notes(&[("pom.xml", &app(""))], "pom.xml"), 0);
        assert_eq!(notes(&[("pom.xml", &app(&gate("")))], "pom.xml"), 0);
        assert_eq!(notes(&[("pom.xml", &app(&gate(ON)))], "pom.xml"), 1);
        // The dependency of a parent has the child's values.
        let child = |rest: &str| {
            format!(
                "<project><parent><groupId>g</groupId><artifactId>app</artifactId><version>1</version></parent>\n<artifactId>c</artifactId>{rest}</project>"
            )
        };
        let of = |parent: &str, rest: &str| {
            let files = [("pom.xml", parent), ("c/pom.xml", &child(rest))];
            notes(&files, "c/pom.xml")
        };
        assert_eq!(of(&app(""), ""), 0);
        assert_eq!(of(&app(""), V1), 0);
        assert_eq!(of(&app(""), V2), 1);
        // The last of two properties with one name counts.
        let two = app("").replace(V1, "<properties><v>1</v><v>2</v></properties>");
        assert_eq!(of(&two, V2), 0);
        assert_eq!(of(&two, V1), 1);
        assert_eq!(of(&app(""), &gate(ON)), 1);
        assert_eq!(of(&app(""), &gate("")), 0);
        let plain = app("").replace("left_${v}", "left");
        assert_eq!(of(&plain, V2), 0);
        let in_profile = |on: &str| {
            let gate = profiles(&profile("q", &format!("{on}{}", deps_of(named))));
            format!("<project>{ME}{V1}{gate}</project>")
        };
        assert_eq!(of(&in_profile(ON), V2), 1);
        assert_eq!(of(&in_profile(""), V2), 0);
        let many = |n: usize| app("").replace(named, &named.repeat(n));
        assert_eq!(of(&many(MAX_RENAMED), ""), 0);
        assert_eq!(of(&many(MAX_RENAMED + 1), ""), 1);
    }

    /// A name that never ends has no usable row.
    #[test]
    fn a_name_that_is_too_deep_is_not_known() {
        let run = |g: &str, a: &str| {
            let pom = format!(
                "<project>{ME}<properties><a>${{b}}</a><b>${{a}}</b></properties>{}</project>",
                deps_of(&format!(
                    "<dependency><groupId>{g}</groupId><artifactId>{a}</artifactId><version>1</version></dependency>"
                ))
            );
            let out = read(&[("pom.xml", &pom)]);
            matches!(out.dependencies[0].target, Resolution::Unresolved { .. })
        };
        assert!(!run("x", "left"));
        assert!(run("${a}", "left"));
        assert!(run("x", "${a}"));
    }

    /// What a module publishes under a value that can be another.
    #[test]
    fn a_publication_with_such_a_value_says_so() {
        let run = |name: &str, version: &str| {
            let gate = profiles(&profile("p", &format!("{ON}{V2}")));
            let pom = format!(
                "<project><groupId>g</groupId><artifactId>{name}</artifactId><version>{version}</version>\n{V1}{gate}</project>"
            );
            let out = read(&[("pom.xml", &pom)]);
            let named = out
                .diagnostics
                .iter()
                .any(|d| d.message.starts_with(crate::model::computed_name::PREFIX));
            let p = out.publications[0].clone();
            (p.coordinate.name, p.version, named)
        };
        assert_eq!(run("a", "1"), ("g:a".into(), Some("1".into()), false));
        assert_eq!(run("a", "${v}"), ("g:a".into(), None, false));
        assert_eq!(run("a_${v}", "1"), ("g:a_1".into(), Some("1".into()), true));
    }
}
