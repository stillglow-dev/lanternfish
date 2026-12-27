//! Maven build facts (design §2.1).
//!
//! What is modelled, from Maven's documented model-building rules:
//! - **Properties**: `${x}` from the POM and its parent chain (child
//!   first), the `project.*` / `pom.*` / bare built-ins, `project.parent.*`,
//!   and CI-friendly `-Dx=y` user properties in `.mvn/maven.config` (which
//!   beat POM properties). A property defined nowhere visible is
//!   `external_property` (it may come from `-D` or `settings.xml`). Every
//!   substitution is a `property` hop.
//! - **Parent chain**: inside the snapshot first (`relativePath`, then a
//!   unique `group:artifact`), then in the corpus at the **exact** parent
//!   version. Each link is a source.
//! - **dependencyManagement**: the POM's own entries, then the parent chain
//!   nearest first, then imported BOMs, each BOM recursively (its own
//!   entries, its parents, its imports), in the order the importing chain
//!   declares them (nearest link first, declaration order within a link).
//!   A BOM binds only to a snapshot that publishes it at the exact version.
//! - **Blocking**: a parent or BOM whose content is unknown stops the walk
//!   for every coordinate not settled above it ([`super::select`]).
//! - **Kinds**: a literal soft version is `exact` (nearest wins picks the
//!   direct declaration); a versionless direct dependency takes the managed
//!   value; `[1,2)` is a `range`; `LATEST` / `RELEASE` and unexpanded
//!   references are `unresolved` with a reason. Transitive coordinates no
//!   management covers get no fact (Maven has no lockfile).
//! - **Profiles**: the module's own profiles give facts with
//!   `condition = profile:<id>`; activation is never evaluated. A module
//!   profile whose properties change a main-section value (the module's or
//!   an ancestor's) adds a `profile:<id>` fact; when that profile may be
//!   active without `-P` (`<activation>` with activeByDefault=true or any
//!   condition) the default value is `unresolved(profile_dependent <id>)`.
//!   Profiles of parents and BOMs are not applied; their sources carry the
//!   note `profiles_ignored`.
//! - **Management key**: `groupId:artifactId` plus a non-default `type` /
//!   `classifier` (a `test-jar` entry never manages the jar); such a managed
//!   fact's condition names the variant (`type:test-jar`).
//! - **Imports**: inheritance merges dependencyManagement before imports are
//!   processed and before properties are filled in, so an entry of a nearer
//!   link discards a farther link's import with the same key as it is written
//!   (`g:a:type:classifier`). One key twice in one POM: with any management in
//!   a parent the last entry stays, in the place of the first; with none all
//!   stay in the POM itself, and the first counts for its children. Where a
//!   parent in another repository or management in a profile decides that, or
//!   a profile of the POM or of a nearer one has the key too, the answer is
//!   `declared_twice g:a`, and not one of the versions. A `<scope>` that is a
//!   property is not read as an import.
//! - **Inheritance**: `<dependencies>` and `<build><plugins>` of the parent
//!   chain are direct facts of the module (note `inherited`, no
//!   `declared_at`) unless a nearer link declares the same key.
//! - **Plugins**: `build-plugin` facts for declared versions, versionless
//!   ones from `pluginManagement` of the parent chain.

use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};

use super::{
    CAP_SENTINEL, Candidate, Cite, Combine, Fact, Hop, MAX_HOPS, MAX_PUBLISHERS, MAX_SOURCES,
    MAX_SOURCES_TOTAL, MAX_WAY_ENTRIES, MAX_WAYS, MAX_WORLDS, ModuleFacts, PUBLISHER_CAP,
    Publisher, Role, Slot, Source, SourceKind, ValueKind,
};
use crate::jvm::{join, version_constraint, xml};
use crate::model::{Ecosystem, Scope, SnapshotId};
use crate::parser::{Limits, SourceFile, basename, dirname};

/// Most managed facts for the module's own content and for each publisher
/// (spring-boot-dependencies alone manages about a thousand coordinates). There
/// is no total for a module: one publisher would take the room of another.
pub const MAX_MANAGED_FACTS: usize = 8192;
/// Most BOM imports followed per module, across nesting (design §8).
pub const MAX_BOM_IMPORTS: usize = 256;
/// Longest interpolated string.
const MAX_INTERP_LEN: usize = 64 * 1024;

/// A `<dependency>` / `<plugin>` as written.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Entry {
    /// `groupId`.
    pub group: Option<String>,
    /// `artifactId`.
    pub artifact: Option<String>,
    /// `version`.
    pub version: Option<String>,
    /// `scope`.
    pub scope: Option<String>,
    /// `<optional>true</optional>`.
    pub optional: bool,
    /// `type` (`None`: `jar`).
    pub kind: Option<String>,
    /// `classifier`.
    pub classifier: Option<String>,
    /// Line of the `artifactId` (the line that names the coordinate).
    pub line: u32,
}

impl Entry {
    /// Whether it is a BOM import.
    fn is_import(&self) -> bool {
        let kind = self.kind.as_deref().unwrap_or("");
        self.scope.as_deref() == Some("import") && (kind == "pom" || kind.contains("${"))
    }

    /// Maven's management key, with the properties not filled in. An empty
    /// `<classifier>` is not the same as none.
    fn key_as_written(&self) -> String {
        let of = |s: &Option<String>| s.clone().unwrap_or_default();
        let kind = self.kind.as_deref().unwrap_or("jar");
        let mut key = format!("{}:{}:{kind}", of(&self.group), of(&self.artifact));
        if let Some(c) = &self.classifier {
            key = format!("{key}:{c}");
        }
        key
    }

    /// What makes one of two entries with one key differ from the other.
    fn told(&self) -> (Option<&str>, bool) {
        (self.version.as_deref(), self.is_import())
    }

    /// The non-default part of Maven's management key
    /// (`groupId:artifactId:type[:classifier]`): empty for a plain jar.
    fn variant(&self) -> String {
        let t = self
            .kind
            .as_deref()
            .map(str::trim)
            .filter(|t| !t.is_empty())
            .unwrap_or("jar");
        let c = self.classifier.as_deref().map(str::trim).unwrap_or("");
        match (t == "jar", c.is_empty()) {
            (true, true) => String::new(),
            (_, true) => format!("type:{t}"),
            _ => format!("type:{t}:{c}"),
        }
    }
}

/// A fact condition from a profile condition and a management variant.
fn join_cond(cond: Option<&str>, variant: &str) -> Option<String> {
    match (cond, variant.is_empty()) {
        (None, true) => None,
        (Some(c), true) => Some(c.to_string()),
        (None, false) => Some(variant.to_string()),
        (Some(c), false) => Some(format!("{c} {variant}")),
    }
}

/// One section of a POM: the project itself or one profile.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Section {
    /// `<properties>`: name, value, line.
    pub properties: Vec<(String, String, u32)>,
    /// `<dependencyManagement>` entries (imports included).
    pub managed: Vec<Entry>,
    /// `<dependencies>`.
    pub deps: Vec<Entry>,
    /// `<build><plugins>`.
    pub plugins: Vec<Entry>,
    /// `<build><pluginManagement><plugins>`.
    pub plugin_managed: Vec<Entry>,
    /// A profile that may be active without `-P`: its `<activation>` has
    /// `activeByDefault=true` or any condition (jdk, os, file, property).
    pub activation: bool,
}

impl Section {
    fn is_empty(&self) -> bool {
        self.properties.is_empty()
            && self.managed.is_empty()
            && self.deps.is_empty()
            && self.plugins.is_empty()
            && self.plugin_managed.is_empty()
    }
}

/// A `<parent>`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Parent {
    /// `groupId`.
    pub group: String,
    /// `artifactId`.
    pub artifact: String,
    /// `version`.
    pub version: Option<String>,
    /// `relativePath` (`None`: Maven's default `../pom.xml`; `Some("")`: no
    /// local lookup).
    pub relative_path: Option<String>,
    /// Line of the parent's `artifactId`.
    pub line: u32,
}

/// One POM, as the facts pass reads it (lines kept for every hop).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Pom {
    /// Path in its snapshot.
    pub path: String,
    /// Blob id.
    pub blob_oid: String,
    /// Line of the project's `artifactId`.
    pub line: u32,
    /// Own `groupId`.
    pub group: Option<String>,
    /// Own `artifactId`.
    pub artifact: Option<String>,
    /// Own `version` and its line.
    pub version: Option<(String, u32)>,
    /// `<parent>`.
    pub parent: Option<Parent>,
    /// The project section.
    pub main: Section,
    /// `<profiles>`: id, line, section.
    pub profiles: Vec<(String, u32, Section)>,
}

impl Pom {
    fn group_or_parent(&self) -> Option<&str> {
        self.group
            .as_deref()
            .or(self.parent.as_ref().map(|p| p.group.as_str()))
    }

    fn version_or_parent(&self) -> Option<&str> {
        self.version
            .as_ref()
            .map(|(v, _)| v.as_str())
            .or(self.parent.as_ref().and_then(|p| p.version.as_deref()))
    }

    /// How many entries it has, in all sections.
    fn entries(&self) -> usize {
        let of =
            |s: &Section| s.managed.len() + s.deps.len() + s.plugins.len() + s.plugin_managed.len();
        self.profiles
            .iter()
            .fold(of(&self.main), |n, (_, _, s)| n + of(s))
    }

    fn has_profile_content(&self) -> bool {
        self.profiles.iter().any(|(_, _, s)| !s.is_empty())
    }
}

fn entry(e: &xml::Element, default_group: Option<&str>) -> Entry {
    let as_written = |name: &str| e.child(name).map(|c| c.text.trim().to_string());
    Entry {
        group: e
            .text_of("groupId")
            .map(str::to_string)
            .or(default_group.map(str::to_string)),
        artifact: e.text_of("artifactId").map(str::to_string),
        version: e.text_of("version").map(str::to_string),
        scope: e.text_of("scope").map(str::to_string),
        optional: e.text_of("optional") == Some("true"),
        kind: as_written("type"),
        classifier: as_written("classifier"),
        line: e.child("artifactId").map_or(e.line, |a| a.line),
    }
}

fn section(e: &xml::Element) -> Section {
    let mut s = Section::default();
    if let Some(props) = e.child("properties") {
        s.properties = props
            .children
            .iter()
            .map(|c| (c.name.clone(), c.text.trim().to_string(), c.line))
            .collect();
    }
    if let Some(ds) = e.child("dependencies") {
        s.deps = ds
            .children_named("dependency")
            .map(|d| entry(d, None))
            .collect();
    }
    if let Some(ds) = e.path(&["dependencyManagement", "dependencies"]) {
        s.managed = ds
            .children_named("dependency")
            .map(|d| entry(d, None))
            .collect();
    }
    if let Some(ps) = e.path(&["build", "plugins"]) {
        s.plugins = ps
            .children_named("plugin")
            .map(|p| entry(p, Some("org.apache.maven.plugins")))
            .collect();
    }
    if let Some(ps) = e.path(&["build", "pluginManagement", "plugins"]) {
        s.plugin_managed = ps
            .children_named("plugin")
            .map(|p| entry(p, Some("org.apache.maven.plugins")))
            .collect();
    }
    s
}

/// Parse one POM for the facts pass. `None` when it is not a POM (the
/// dependency graph already reports why).
pub fn parse_pom(path: &str, blob_oid: &str, text: &str, limits: &Limits) -> Option<Pom> {
    let text = text.strip_prefix('\u{FEFF}').unwrap_or(text);
    let root = xml::parse(text, limits.max_nesting, limits.max_facts_per_file).ok()?;
    if root.name != "project" {
        return None;
    }
    let mut p = Pom {
        path: path.to_string(),
        blob_oid: blob_oid.to_string(),
        line: root.child("artifactId").map_or(root.line, |a| a.line),
        group: root.text_of("groupId").map(str::to_string),
        artifact: root.text_of("artifactId").map(str::to_string),
        version: root
            .child("version")
            .map(|v| (v.text.trim().to_string(), v.line))
            .filter(|(v, _)| !v.is_empty()),
        main: section(&root),
        ..Pom::default()
    };
    if let Some(pe) = root.child("parent") {
        if let (Some(g), Some(a)) = (pe.text_of("groupId"), pe.text_of("artifactId")) {
            p.parent = Some(Parent {
                group: g.to_string(),
                artifact: a.to_string(),
                version: pe.text_of("version").map(str::to_string),
                relative_path: pe.child("relativePath").map(|r| r.text.trim().to_string()),
                line: pe.child("artifactId").map_or(pe.line, |a| a.line),
            });
        }
    }
    if let Some(profiles) = root.child("profiles") {
        for pr in profiles.children_named("profile") {
            let id = pr.text_of("id").unwrap_or("").to_string();
            let mut sec = section(pr);
            sec.activation = pr.child("activation").is_some_and(|a| {
                a.children.iter().any(|c| {
                    c.name != "activeByDefault" || c.text.trim().eq_ignore_ascii_case("true")
                })
            });
            p.profiles.push((id, pr.line, sec));
        }
    }
    Some(p)
}

/// `.mvn/maven.config`: `-Dname=value` user properties, one directory.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct MavenConfig {
    /// The directory holding `.mvn/` (the multi-module project root).
    pub dir: String,
    /// Path of the file.
    pub path: String,
    /// Blob id.
    pub blob_oid: String,
    /// `name`, `value`, line.
    pub props: Vec<(String, String, u32)>,
}

/// Parse `.mvn/maven.config` as a literal token list (`-Dx=y`, `-D x=y`,
/// `--define x=y`); every other option is ignored.
pub fn parse_maven_config(path: &str, blob_oid: &str, text: &str) -> MavenConfig {
    let dir = dirname(dirname(path)).to_string();
    let mut props = Vec::new();
    for (n, l) in text.lines().enumerate() {
        let line = u32::try_from(n + 1).unwrap_or(u32::MAX);
        let mut toks = l.split_whitespace();
        while let Some(t) = toks.next() {
            let kv = if let Some(rest) = t.strip_prefix("-D") {
                if rest.is_empty() {
                    toks.next()
                } else {
                    Some(rest)
                }
            } else if t == "--define" {
                toks.next()
            } else {
                None
            };
            if let Some(kv) = kv {
                let (k, v) = kv.split_once('=').unwrap_or((kv, "true"));
                if !k.is_empty() && props.len() < 4096 {
                    props.push((k.to_string(), v.to_string(), line));
                }
            }
        }
    }
    MavenConfig {
        dir,
        path: path.to_string(),
        blob_oid: blob_oid.to_string(),
        props,
    }
}

/// One snapshot's Maven input.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MavenSnapshot {
    /// The snapshot.
    pub snapshot: SnapshotId,
    /// Its POMs.
    pub poms: Vec<Pom>,
    /// Its `.mvn/maven.config` files.
    pub configs: Vec<MavenConfig>,
}

/// Whether the facts pass wants `path` (a POM or `.mvn/maven.config`).
pub fn wants(path: &str) -> bool {
    basename(path) == "pom.xml"
        || path == ".mvn/maven.config"
        || path.ends_with("/.mvn/maven.config")
}

impl MavenSnapshot {
    /// Read every POM and `.mvn/maven.config` of `files`.
    pub fn from_files(snapshot: &SnapshotId, files: &[SourceFile], limits: &Limits) -> Self {
        let mut s = MavenSnapshot {
            snapshot: snapshot.clone(),
            poms: Vec::new(),
            configs: Vec::new(),
        };
        for f in files {
            let Ok(text) = std::str::from_utf8(&f.bytes) else {
                continue;
            };
            if basename(&f.path) == "pom.xml" {
                if let Some(p) = parse_pom(&f.path, &f.blob_oid, text, limits) {
                    s.poms.push(p);
                }
            } else if wants(&f.path) {
                s.configs
                    .push(parse_maven_config(&f.path, &f.blob_oid, text));
            }
        }
        s.poms.sort_by(|a, b| a.path.cmp(&b.path));
        s.configs.sort_by(|a, b| a.path.cmp(&b.path));
        s
    }

    /// The `maven.config` of the nearest enclosing project root of `path`.
    fn config_for(&self, path: &str) -> Option<&MavenConfig> {
        self.configs
            .iter()
            .filter(|c| c.dir.is_empty() || path.starts_with(&format!("{}/", c.dir)))
            .max_by_key(|c| c.dir.len())
    }
}

type PomRef = (usize, usize);
/// `(snapshot, pom, effective version)` of an indexed POM.
type Published = (usize, usize, Option<String>);
/// A user-property / section property: name, value, line.
type Prop = (String, String, u32);
/// One chain path still being extended, with its `under` set.
type Pending = (Vec<Link>, Vec<(u32, u32)>);

/// Every Maven snapshot of a corpus, indexed by `group:artifact` and
/// effective version (design §2: binding only at the exact version).
#[derive(Debug)]
pub struct MavenCorpus<'a> {
    snaps: &'a [MavenSnapshot],
    limits: Limits,
    /// `(group, artifact)` -> `(snapshot, pom, effective version)`.
    by_ga: HashMap<(String, String), Vec<Published>>,
}

impl<'a> MavenCorpus<'a> {
    /// Index `snaps`. A POM's coordinate and version are interpolated with
    /// its own snapshot only (its local parent chain and `maven.config`).
    pub fn new(snaps: &'a [MavenSnapshot], limits: &Limits) -> Self {
        let mut c = MavenCorpus {
            snaps,
            limits: *limits,
            by_ga: HashMap::new(),
        };
        for (si, s) in snaps.iter().enumerate() {
            for (pi, _) in s.poms.iter().enumerate() {
                if let Some((g, a, v)) = c.local_gav((si, pi)) {
                    c.by_ga.entry((g, a)).or_default().push((si, pi, v));
                }
            }
        }
        c
    }

    fn pom(&self, r: PomRef) -> Option<&'a Pom> {
        self.snaps.get(r.0).and_then(|s| s.poms.get(r.1))
    }

    fn snap(&self, si: usize) -> Option<&'a MavenSnapshot> {
        self.snaps.get(si)
    }

    /// The local parent of `r` inside its own snapshot.
    fn local_parent(&self, r: PomRef) -> Option<PomRef> {
        let s = self.snap(r.0)?;
        let p = s.poms.get(r.1)?;
        let pr = p.parent.as_ref()?;
        let rel = pr.relative_path.as_deref().unwrap_or("../pom.xml");
        if !rel.is_empty() {
            let target = if rel.ends_with(".xml") {
                join(dirname(&p.path), rel)
            } else {
                join(dirname(&p.path), &format!("{rel}/pom.xml"))
            };
            if let Some(t) = target {
                if let Some(pi) = s.poms.iter().position(|q| q.path == t) {
                    let q = s.poms.get(pi)?;
                    if self.raw_ga(q) == Some((pr.group.clone(), pr.artifact.clone())) {
                        return Some((r.0, pi));
                    }
                }
            }
        }
        let hits: Vec<usize> = s
            .poms
            .iter()
            .enumerate()
            .filter(|(i, q)| {
                *i != r.1 && self.raw_ga(q) == Some((pr.group.clone(), pr.artifact.clone()))
            })
            .map(|(i, _)| i)
            .collect();
        match hits.as_slice() {
            [one] => Some((r.0, *one)),
            _ => None,
        }
    }

    /// `(group, artifact)` with the POM's own properties only.
    fn raw_ga(&self, p: &Pom) -> Option<(String, String)> {
        let props: HashMap<&str, &str> = p
            .main
            .properties
            .iter()
            .map(|(k, v, _)| (k.as_str(), v.as_str()))
            .collect();
        let g = simple_interp(p.group_or_parent()?, &props, self.limits.max_indirection)?;
        let a = simple_interp(p.artifact.as_deref()?, &props, self.limits.max_indirection)?;
        Some((g, a))
    }

    /// Coordinate and effective version of `r` within its own snapshot.
    fn local_gav(&self, r: PomRef) -> Option<(String, String, Option<String>)> {
        let s = self.snap(r.0)?;
        let p = s.poms.get(r.1)?;
        let mut props: HashMap<&str, &str> = HashMap::new();
        // Local chain, root first so children override.
        let mut chain = vec![r];
        let mut cur = r;
        let mut seen = HashSet::new();
        seen.insert(r);
        while let Some(n) = self.local_parent(cur) {
            if !seen.insert(n) || chain.len() > self.limits.max_indirection {
                break;
            }
            chain.push(n);
            cur = n;
        }
        for link in chain.iter().rev() {
            if let Some(q) = self.pom(*link) {
                for (k, v, _) in &q.main.properties {
                    props.insert(k, v);
                }
            }
        }
        if let Some(c) = s.config_for(&p.path) {
            for (k, v, _) in &c.props {
                props.insert(k, v);
            }
        }
        let (g, a) = self.raw_ga(p)?;
        let v = p
            .version_or_parent()
            .and_then(|v| simple_interp(v, &props, self.limits.max_indirection));
        Some((g, a, v))
    }

    /// Snapshots other than `not_si` that publish `g:a` at exactly `v`,
    /// sorted by `(repo, ref)`, one POM per snapshot, at most
    /// [`MAX_PUBLISHERS`] (hidden ones included: [`MAX_TIES`] applies per
    /// principal in [`super::select`]). The flag says whether more exist.
    pub(crate) fn publishers(
        &self,
        g: &str,
        a: &str,
        v: &str,
        not_si: usize,
    ) -> (Vec<(PomRef, Publisher)>, bool) {
        let Some(hits) = self.by_ga.get(&(g.to_string(), a.to_string())) else {
            return (Vec::new(), false);
        };
        let mut out: BTreeMap<(String, String), (PomRef, Publisher)> = BTreeMap::new();
        for (si, pi, pv) in hits {
            if *si == not_si || pv.as_deref().map(str::trim) != Some(v.trim()) {
                continue;
            }
            let (Some(s), Some(p)) = (self.snap(*si), self.pom((*si, *pi))) else {
                continue;
            };
            let key = (s.snapshot.repo_id.clone(), s.snapshot.ref_name.clone());
            out.entry(key).or_insert_with(|| {
                (
                    (*si, *pi),
                    Publisher {
                        repo_id: s.snapshot.repo_id.clone(),
                        ref_name: s.snapshot.ref_name.clone(),
                        at: Cite::new(&s.snapshot, &p.path, Some(p.line), &p.blob_oid),
                        notes: if p.has_profile_content() {
                            vec![format!("profiles_ignored {g}:{a}:{v}")]
                        } else {
                            Vec::new()
                        },
                    },
                )
            });
        }
        let more = out.len() > MAX_PUBLISHERS;
        (out.into_values().take(MAX_PUBLISHERS).collect(), more)
    }

    /// Facts of every POM of snapshot `si`.
    pub fn resolve_snapshot(&self, si: usize) -> Vec<ModuleFacts> {
        let Some(s) = self.snap(si) else {
            return Vec::new();
        };
        (0..s.poms.len())
            .filter_map(|pi| self.resolve_module((si, pi)))
            .collect()
    }

    /// Facts of one POM.
    pub fn resolve_module(&self, r: PomRef) -> Option<ModuleFacts> {
        let s = self.snap(r.0)?;
        let p = self.pom(r)?;
        let mut b = Builder {
            c: self,
            module: r,
            sources: Vec::new(),
            units: Vec::new(),
            reasons: BTreeSet::new(),
            budgets: HashMap::new(),
            sentinels: 0,
            more_ways: (0, 0),
            inputs: BTreeSet::new(),
        };
        b.sources.push(Source {
            seq: 0,
            kind: SourceKind::SelfModule,
            blocking: true,
            local: true,
            ga: None,
            version: None,
            cite: Cite::new(&s.snapshot, &p.path, Some(p.line), &p.blob_oid),
            publishers: Vec::new(),
            under: None,
            notes: Vec::new(),
        });
        b.expand(0, r, None, Vec::new(), Vec::new(), 0, &mut Vec::new());
        Some(b.facts())
    }
}

/// Plain `${x}` expansion with no provenance (indexing only); `None` when a
/// reference stays unexpanded.
fn simple_interp(s: &str, props: &HashMap<&str, &str>, max_depth: usize) -> Option<String> {
    let mut cur = s.trim().to_string();
    for _ in 0..=max_depth {
        if !cur.contains("${") {
            return Some(cur);
        }
        let mut next = String::new();
        let mut rest = cur.as_str();
        let mut changed = false;
        while let Some(i) = rest.find("${") {
            next.push_str(rest.get(..i).unwrap_or(""));
            let after = rest.get(i + 2..).unwrap_or("");
            let end = after.find('}')?;
            let name = after.get(..end).unwrap_or("");
            next.push_str(props.get(name)?);
            changed = true;
            rest = after.get(end + 1..).unwrap_or("");
        }
        next.push_str(rest);
        if next.len() > MAX_INTERP_LEN || !changed {
            return None;
        }
        cur = next;
    }
    None
}

/// One link of a resolved chain.
#[derive(Debug, Clone)]
struct Link {
    pom: PomRef,
    /// The link's own source.
    seq: u32,
    /// `(seq, tie)` when the link is a cross-repo publisher.
    tag: Option<(u32, u32)>,
    /// Hops from the unit's start to this link (`parent` lines).
    path_hops: Vec<Hop>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum End {
    /// The chain reached a POM with no parent.
    Root,
    /// The chain continues in an unknown source (its seq).
    Unknown(u32),
    /// Cycle or depth cap.
    Capped,
}

#[derive(Debug, Clone)]
struct ChainPath {
    links: Vec<Link>,
    end: End,
}

/// One unit of content: the module itself, or one publisher of one BOM.
#[derive(Debug, Clone)]
struct Unit {
    /// The unit's own `(seq, tie)` when it is a cross-repo publisher.
    tag: Option<(u32, u32)>,
    /// `under` of the unit's start source (implied whenever it is active).
    under: Vec<(u32, u32)>,
    /// Chain paths of this unit.
    paths: Vec<ChainPath>,
    /// `bom_import` hops from the module down to this unit.
    import_hops: Vec<Hop>,
    /// The module itself (profiles and own deps apply).
    is_module: bool,
}

struct Builder<'c, 'a> {
    c: &'c MavenCorpus<'a>,
    module: PomRef,
    sources: Vec<Source>,
    units: Vec<Unit>,
    reasons: BTreeSet<String>,
    /// Per budget owner (`None`: the module's own content; otherwise the
    /// innermost cross-repo publisher a source is read under): imports
    /// followed and sources allocated.
    budgets: HashMap<Option<(u32, u32)>, (usize, usize)>,
    sentinels: usize,
    /// Ways read above [`MAX_WORLDS`] of a chain, and the entries on them.
    more_ways: (usize, usize),
    inputs: BTreeSet<(String, String, String, String)>,
}

/// Cross-repo publishers, as `(seq, tie)`.
type Tags = BTreeSet<(u32, u32)>;

/// Where a property was found.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Hit {
    /// In the POM the unit starts at, or its `maven.config`.
    Start,
    /// In the profile.
    Profile,
    /// In this link of the chain.
    Link(usize),
}

/// A candidate of a managed entry.
#[derive(Debug, Clone)]
struct Held {
    c: Candidate,
    /// For an entry whose value a profile changes: the publishers it takes
    /// for that ([`Builder::uses_profile`]).
    by: Tags,
    /// The place of the entry in its POM: the section, and in its list.
    place: (usize, usize),
}

impl Held {
    fn all(
        cands: Vec<Candidate>,
        by: &Tags,
        place: (usize, usize),
    ) -> impl Iterator<Item = Held> + '_ {
        cands.into_iter().map(move |c| Held {
            c,
            by: by.clone(),
            place,
        })
    }
}

/// An entry's candidates under a profile: the condition, the candidates and
/// [`Held::by`].
type Override = (String, Vec<Candidate>, Tags);

/// An interpolated string with its provenance.
#[derive(Debug, Clone, Default)]
struct Interped {
    value: String,
    hops: Vec<Hop>,
    /// Cross-repo `(seq, tie)`s consulted.
    consulted: BTreeSet<(u32, u32)>,
    /// References left unexpanded.
    missing: Vec<String>,
    /// The lookup fell through into an unknown source (its seq).
    blocked: Option<u32>,
    capped: bool,
}

impl Builder<'_, '_> {
    /// A new source's seq, charged to `owner`. `None` when the owner's
    /// budget or the module's ceiling is spent (the reason is recorded:
    /// local content's caps are module reasons; a publisher's own show only
    /// through its [`CAP_SENTINEL`]s, in the worlds that use it).
    fn next_seq(&mut self, owner: Option<(u32, u32)>) -> Option<u32> {
        if self.sources.len() >= MAX_SOURCES_TOTAL {
            self.reasons.insert("corpus_cap".into());
            return None;
        }
        let b = self.budgets.entry(owner).or_insert((0, 0));
        if b.1 >= MAX_SOURCES {
            if owner.is_none() {
                self.reasons.insert("source_cap".into());
            }
            return None;
        }
        b.1 += 1;
        u32::try_from(self.sources.len()).ok()
    }

    /// One of [`super::WAY_REASONS`], under the publisher `by`.
    fn reason_under(&mut self, reason: &str, by: Option<(u32, u32)>) {
        self.reasons.insert(match by {
            Some((seq, tie)) => format!("{reason} {seq}:{tie}"),
            None => reason.to_string(),
        });
    }

    /// Count one followed import against `owner`.
    fn take_import(&mut self, owner: Option<(u32, u32)>) -> bool {
        let b = self.budgets.entry(owner).or_insert((0, 0));
        if b.0 >= MAX_BOM_IMPORTS {
            if owner.is_none() {
                self.reasons.insert("bom_cap".into());
            }
            return false;
        }
        b.0 += 1;
        true
    }

    /// A blocking unknown source standing for content a cap kept the
    /// resolver from reading: every coordinate not settled above it is
    /// `unresolved(source_cap ...)` in the worlds where it applies.
    fn sentinel(
        &mut self,
        kind: SourceKind,
        ga: String,
        version: Option<String>,
        cite: Cite,
        under: Option<(u32, u32)>,
    ) -> Option<u32> {
        if self.sentinels >= MAX_SOURCES_TOTAL {
            self.reasons.insert("corpus_cap".into());
            return None;
        }
        self.sentinels += 1;
        let seq = u32::try_from(self.sources.len()).ok()?;
        self.sources.push(Source {
            seq,
            kind,
            blocking: true,
            local: false,
            ga: Some(ga),
            version,
            cite,
            publishers: Vec::new(),
            under,
            notes: vec![CAP_SENTINEL.into()],
        });
        Some(seq)
    }

    fn cite(&self, r: PomRef, line: Option<u32>) -> Option<Cite> {
        let s = self.c.snap(r.0)?;
        let p = s.poms.get(r.1)?;
        Some(Cite::new(&s.snapshot, &p.path, line, &p.blob_oid))
    }

    fn note_input(&mut self, r: PomRef) {
        if let (Some(s), Some(p)) = (self.c.snap(r.0), self.c.pom(r)) {
            self.inputs.insert((
                s.snapshot.repo_id.clone(),
                s.snapshot.ref_name.clone(),
                p.path.clone(),
                p.blob_oid.clone(),
            ));
            if let Some(cfg) = s.config_for(&p.path) {
                self.inputs.insert((
                    s.snapshot.repo_id.clone(),
                    s.snapshot.ref_name.clone(),
                    cfg.path.clone(),
                    cfg.blob_oid.clone(),
                ));
            }
        }
    }

    /// Resolve the chain starting at `start` (whose source `start_seq`
    /// already exists), then its imports, recursively. `ancestry` holds the
    /// `(snapshot, pom)`s of every enclosing unit, for cross-repo cycles.
    #[allow(clippy::too_many_arguments)]
    fn expand(
        &mut self,
        start_seq: u32,
        start: PomRef,
        tag: Option<(u32, u32)>,
        under: Vec<(u32, u32)>,
        import_hops: Vec<Hop>,
        depth: usize,
        ancestry: &mut Vec<PomRef>,
    ) {
        if depth > self.c.limits.max_indirection {
            self.reason_under("bom_depth_cap", under_of(&under));
            return;
        }
        ancestry.push(start);
        let paths = self.chain_paths(start_seq, start, tag, &under, ancestry);
        let is_module = depth == 0;
        self.units.push(Unit {
            tag,
            under: under.clone(),
            paths: paths.clone(),
            import_hops: import_hops.clone(),
            is_module,
        });

        // Imports per path, ordered by (link depth, link seq, import index).
        type Desc = (
            usize,
            u32,
            usize,
            String,
            String,
            String,
            Vec<(u32, u32)>,
            Cite,
            PomRef,
            // It stands for two, of which it is not known which one counts.
            bool,
        );
        let mut descs: Vec<Desc> = Vec::new();
        for path in &paths {
            // Inheritance merges dependencyManagement by key
            // (`g:a:type:classifier`) as it is written, before properties
            // are filled in and imports are processed: an entry of the
            // nearest link discards farther ones. Paths share their
            // prefixes, so a link's nearer links are the same on every path
            // that holds it.
            let mut nearer: HashSet<String> = HashSet::new();
            let mut in_profiles: HashMap<String, Vec<&Entry>> = HashMap::new();
            for (d, link) in path.links.iter().enumerate() {
                let Some(p) = self.c.pom(link.pom) else {
                    continue;
                };
                // The parents between too: the importing link can be a POM of a
                // corpus parent's own snapshot, which is no publisher itself.
                let mut here: BTreeSet<(u32, u32)> = under.iter().copied().chain(tag).collect();
                here.extend(path.links.iter().take(d + 1).filter_map(|l| l.tag));
                for e in p.profiles.iter().flat_map(|(_, _, s)| &s.managed) {
                    in_profiles.entry(e.key_as_written()).or_default().push(e);
                }
                let mut all: BTreeMap<String, Vec<(usize, &Entry)>> = BTreeMap::new();
                for (k, e) in p.main.managed.iter().enumerate() {
                    all.entry(e.key_as_written()).or_default().push((k, e));
                }
                all.retain(|key, _| nearer.insert(key.clone()));
                for (key, of) in all {
                    if !of.iter().any(|(_, e)| e.is_import()) {
                        continue;
                    }
                    let (kept, open) = self.kept(path, d, of);
                    // An entry of a profile takes the place of this one.
                    let other = |p: &&Entry| kept.iter().any(|(_, e)| e.told() != p.told());
                    let twice = open || in_profiles.get(&key).is_some_and(|l| l.iter().any(other));
                    for (n, (k, e)) in kept.into_iter().enumerate() {
                        let (Some(g), Some(a)) = (&e.group, &e.artifact) else {
                            continue;
                        };
                        let Some(cite) = self.cite(link.pom, Some(e.line)) else {
                            continue;
                        };
                        if twice && n == 0 {
                            descs.push((
                                d,
                                link.seq,
                                k,
                                g.trim().to_string(),
                                a.trim().to_string(),
                                String::new(),
                                here.iter().copied().collect(),
                                cite.clone(),
                                link.pom,
                                true,
                            ));
                        }
                        if !e.is_import() {
                            continue;
                        }
                        let gi = self.interp(g, path, d, start, &[]);
                        let ai = self.interp(a, path, d, start, &[]);
                        let vi = e
                            .version
                            .as_deref()
                            .map(|v| self.interp(v, path, d, start, &[]))
                            .unwrap_or_default();
                        if gi.blocked.is_some() || ai.blocked.is_some() || vi.blocked.is_some() {
                            // The chain's unknown parent blocks before any import.
                            continue;
                        }
                        let mut need = here.clone();
                        for x in [&gi, &ai, &vi] {
                            need.extend(x.consulted.iter().copied());
                        }
                        let full_under: Vec<(u32, u32)> = need.into_iter().collect();
                        descs.push((
                            d, link.seq, k, gi.value, ai.value, vi.value, full_under, cite,
                            link.pom, false,
                        ));
                    }
                }
            }
        }
        // What stands for two comes before them.
        descs.sort_by_key(|x| (x.0, x.1, x.2, !x.9));
        type Seen = (u32, usize, Vec<(u32, u32)>, String, String, String, bool);
        let mut seen: HashSet<Seen> = HashSet::new();
        // Owners whose budget ran out in this unit: one sentinel each (it
        // blocks, so later imports of that owner are shadowed anyway).
        let mut spent: HashSet<Option<(u32, u32)>> = HashSet::new();
        for (_, lseq, k, g, a, v, bunder, cite, importer, twice) in descs {
            let same = (
                lseq,
                k,
                bunder.clone(),
                g.clone(),
                a.clone(),
                v.clone(),
                twice,
            );
            if !seen.insert(same) {
                continue;
            }
            let owner = under_of(&bunder);
            if spent.contains(&owner) {
                continue;
            }
            let seq = if self.take_import(owner) {
                self.next_seq(owner)
            } else {
                None
            };
            let Some(seq) = seq else {
                spent.insert(owner);
                self.sentinel(
                    SourceKind::Bom,
                    format!("{g}:{a}"),
                    Some(v.clone()),
                    cite,
                    owner,
                );
                continue;
            };
            if twice {
                self.sources.push(Source {
                    seq,
                    kind: SourceKind::Bom,
                    blocking: true,
                    local: false,
                    ga: Some(format!("{g}:{a}")),
                    version: None,
                    cite,
                    publishers: Vec::new(),
                    under: owner,
                    notes: vec![super::TWICE.into()],
                });
                continue;
            }
            let mut hops = import_hops.clone();
            hops.push(Hop::noted(
                "bom_import",
                cite.clone(),
                format!("{g}:{a}:{v}"),
            ));
            // A BOM in the importer's own snapshot at the requested version.
            let local = self.c.snap(importer.0).and_then(|s| {
                s.poms.iter().enumerate().find_map(|(pi, _)| {
                    let (lg, la, lv) = self.c.local_gav((importer.0, pi))?;
                    (lg == g && la == a && lv.as_deref() == Some(v.as_str()))
                        .then_some((importer.0, pi))
                })
            });
            let notes = |p: Option<&Pom>| -> Vec<String> {
                if p.is_some_and(Pom::has_profile_content) {
                    vec![format!("profiles_ignored {g}:{a}:{v}")]
                } else {
                    Vec::new()
                }
            };
            if let Some(lr) = local {
                if ancestry.contains(&lr) {
                    self.reason_under("bom_cycle", under_of(&bunder));
                    continue;
                }
                self.sources.push(Source {
                    seq,
                    kind: SourceKind::Bom,
                    blocking: true,
                    local: true,
                    ga: Some(format!("{g}:{a}")),
                    version: Some(v.clone()),
                    cite,
                    publishers: Vec::new(),
                    under: under_of(&bunder),
                    notes: notes(self.c.pom(lr)),
                });
                self.note_input(lr);
                self.expand(seq, lr, None, bunder, hops, depth + 1, ancestry);
                continue;
            }
            let (pubs, more) = if v.contains("${") || v.is_empty() {
                (Vec::new(), false)
            } else {
                self.c.publishers(&g, &a, &v, importer.0)
            };
            let pub_poms: Vec<PomRef> = pubs.iter().map(|(r, _)| *r).collect();
            self.sources.push(Source {
                seq,
                kind: SourceKind::Bom,
                blocking: true,
                local: false,
                ga: Some(format!("{g}:{a}")),
                version: Some(v.clone()),
                cite,
                publishers: pubs.into_iter().map(|(_, p)| p).collect(),
                under: under_of(&bunder),
                notes: if more {
                    vec![PUBLISHER_CAP.into()]
                } else {
                    Vec::new()
                },
            });
            if more {
                // Facts only an unstored publisher would supply do not
                // exist: say so (the source's tie_cap already shows this).
                self.reasons.insert(format!("tie_cap {g}:{a}:{v}"));
            }
            for (t0, pr) in pub_poms.into_iter().enumerate() {
                let t = u32::try_from(t0 + 1).unwrap_or(u32::MAX);
                if ancestry.contains(&pr) {
                    self.reason_under("bom_cycle", Some((seq, t)));
                    continue;
                }
                self.note_input(pr);
                let mut u2 = bunder.clone();
                u2.push((seq, t));
                let mut h2 = hops.clone();
                if let Some(c) = self.cite(pr, self.c.pom(pr).map(|p| p.line)) {
                    h2.push(Hop::new("bom", c));
                }
                self.expand(seq, pr, Some((seq, t)), u2, h2, depth + 1, ancestry);
            }
        }
        ancestry.pop();
    }

    /// Which of the entries `of` with one key in link `d` count, each with the
    /// place it takes, as Maven merges them. Any management in a parent leaves
    /// the last, in the place of the first; with none the first counts for a
    /// child, and all do in the POM that the unit starts at. `true`: it is not
    /// known which, and all are kept.
    fn kept<'e>(
        &self,
        path: &ChainPath,
        d: usize,
        of: Vec<(usize, &'e Entry)>,
    ) -> (Vec<(usize, &'e Entry)>, bool) {
        let (Some(&first), Some(&last)) = (of.first(), of.last()) else {
            return (of, false);
        };
        if of.iter().all(|(_, e)| e.told() == first.1.told()) {
            return (vec![first], false);
        }
        match self.managed_above(path, d) {
            Some(true) => (vec![(first.0, last.1)], false),
            Some(false) if d > 0 => (vec![first], false),
            Some(false) => (of, false),
            None => (of, true),
        }
    }

    /// Whether a parent of link `d` has any management. `None`: that depends on
    /// a parent in another repository, which not everybody may read, or on a
    /// profile. A profile of link `d` itself is merged into it in the same way,
    /// so it decides as a parent does.
    fn managed_above(&self, path: &ChainPath, d: usize) -> Option<bool> {
        let here = path.links.get(d)?.pom.0;
        let mut open = false;
        for (n, link) in path.links.iter().enumerate().skip(d) {
            if link.pom.0 != here {
                return None;
            }
            let p = self.c.pom(link.pom)?;
            if n > d && !p.main.managed.is_empty() {
                return Some(true);
            }
            open |= p.profiles.iter().any(|(_, _, s)| !s.managed.is_empty());
        }
        (path.end == End::Root && !open).then_some(false)
    }

    /// Whether another way than the first [`MAX_WORLDS`] of a chain is read: so
    /// many are in the whole module, with so many entries on them.
    fn one_more_way(&mut self, links: &[Link]) -> bool {
        let pom = |l: &Link| self.c.pom(l.pom).map_or(0, Pom::entries);
        let entries: usize = links.iter().map(pom).sum();
        self.more_ways.0 += 1;
        self.more_ways.1 = self.more_ways.1.saturating_add(entries);
        self.more_ways.0 <= MAX_WAYS && self.more_ways.1 <= MAX_WAY_ENTRIES
    }

    /// Every chain path from `start`, allocating parent sources.
    fn chain_paths(
        &mut self,
        start_seq: u32,
        start: PomRef,
        tag: Option<(u32, u32)>,
        under: &[(u32, u32)],
        ancestry: &[PomRef],
    ) -> Vec<ChainPath> {
        let mut done: Vec<ChainPath> = Vec::new();
        let first = Link {
            pom: start,
            seq: start_seq,
            tag,
            path_hops: Vec::new(),
        };
        self.note_input(start);
        let mut todo: Vec<Pending> = vec![(vec![first], under.to_vec())];
        while let Some((links, cur_under)) = todo.pop() {
            if done.len() + todo.len() >= MAX_WORLDS && !self.one_more_way(&links) {
                self.reasons.insert("corpus_cap".into());
                done.push(ChainPath {
                    links,
                    end: End::Capped,
                });
                continue;
            }
            let Some(last) = links.last().cloned() else {
                continue;
            };
            let Some(p) = self.c.pom(last.pom) else {
                done.push(ChainPath {
                    links,
                    end: End::Capped,
                });
                continue;
            };
            let Some(pr) = p.parent.clone() else {
                done.push(ChainPath {
                    links,
                    end: End::Root,
                });
                continue;
            };
            if links.len() > self.c.limits.max_indirection {
                self.reason_under("parent_depth_cap", under_of(&cur_under));
                done.push(ChainPath {
                    links,
                    end: End::Capped,
                });
                continue;
            }
            let Some(pcite) = self.cite(last.pom, Some(pr.line)) else {
                continue;
            };
            let mut hops = last.path_hops.clone();
            hops.push(Hop::noted(
                "parent",
                pcite.clone(),
                format!(
                    "{}:{}:{}",
                    pr.group,
                    pr.artifact,
                    pr.version.as_deref().unwrap_or("?")
                ),
            ));
            let owner = under_of(&cur_under);
            let Some(seq) = self.next_seq(owner) else {
                let end = match self.sentinel(
                    SourceKind::Parent,
                    format!("{}:{}", pr.group, pr.artifact),
                    pr.version.clone(),
                    pcite.clone(),
                    owner,
                ) {
                    Some(s) => End::Unknown(s),
                    None => End::Capped,
                };
                done.push(ChainPath { links, end });
                continue;
            };
            if let Some(lp) = self.c.local_parent(last.pom) {
                if links.iter().any(|l| l.pom == lp) || ancestry.contains(&lp) {
                    self.reason_under("parent_cycle", under_of(&cur_under));
                    done.push(ChainPath {
                        links,
                        end: End::Capped,
                    });
                    continue;
                }
                let notes = if self.c.pom(lp).is_some_and(Pom::has_profile_content) {
                    vec![format!(
                        "profiles_ignored {}:{}:{}",
                        pr.group,
                        pr.artifact,
                        pr.version.as_deref().unwrap_or("?")
                    )]
                } else {
                    Vec::new()
                };
                self.sources.push(Source {
                    seq,
                    kind: SourceKind::Parent,
                    blocking: true,
                    local: true,
                    ga: Some(format!("{}:{}", pr.group, pr.artifact)),
                    version: pr.version.clone(),
                    cite: pcite,
                    publishers: Vec::new(),
                    under: under_of(&cur_under),
                    notes,
                });
                self.note_input(lp);
                let mut l2 = links.clone();
                l2.push(Link {
                    pom: lp,
                    seq,
                    tag: None,
                    path_hops: hops,
                });
                todo.push((l2, cur_under));
                continue;
            }
            // Cross-repo, at the exact (CI-friendly-expanded) version.
            let v = pr.version.as_deref().map(|v| {
                let props: HashMap<&str, &str> = self
                    .c
                    .snap(last.pom.0)
                    .and_then(|s| s.config_for(&p.path))
                    .map(|c| {
                        c.props
                            .iter()
                            .map(|(k, v, _)| (k.as_str(), v.as_str()))
                            .collect()
                    })
                    .unwrap_or_default();
                simple_interp(v, &props, self.c.limits.max_indirection)
                    .unwrap_or_else(|| v.to_string())
            });
            let (pubs, more) = match &v {
                Some(v) if !v.contains("${") => {
                    self.c.publishers(&pr.group, &pr.artifact, v, last.pom.0)
                }
                _ => (Vec::new(), false),
            };
            self.sources.push(Source {
                seq,
                kind: SourceKind::Parent,
                blocking: true,
                local: false,
                ga: Some(format!("{}:{}", pr.group, pr.artifact)),
                version: v.clone(),
                cite: pcite,
                publishers: pubs.iter().map(|(_, p)| p.clone()).collect(),
                under: under_of(&cur_under),
                notes: if more {
                    vec![PUBLISHER_CAP.into()]
                } else {
                    Vec::new()
                },
            });
            if more {
                self.reasons.insert(format!(
                    "tie_cap {}:{}:{}",
                    pr.group,
                    pr.artifact,
                    v.as_deref().unwrap_or("?")
                ));
            }
            if pubs.is_empty() {
                done.push(ChainPath {
                    links,
                    end: End::Unknown(seq),
                });
                continue;
            }
            for (t0, (pr_ref, _)) in pubs.into_iter().enumerate() {
                let t = u32::try_from(t0 + 1).unwrap_or(u32::MAX);
                if links.iter().any(|l| l.pom == pr_ref) || ancestry.contains(&pr_ref) {
                    self.reason_under("parent_cycle", Some((seq, t)));
                    done.push(ChainPath {
                        links: links.clone(),
                        end: End::Capped,
                    });
                    continue;
                }
                self.note_input(pr_ref);
                let mut l2 = links.clone();
                let mut h2 = hops.clone();
                if let Some(c) = self.cite(pr_ref, self.c.pom(pr_ref).map(|q| q.line)) {
                    h2.push(Hop::new("parent_pom", c));
                }
                l2.push(Link {
                    pom: pr_ref,
                    seq,
                    tag: Some((seq, t)),
                    path_hops: h2,
                });
                let mut u2 = cur_under.clone();
                u2.push((seq, t));
                todo.push((l2, u2));
            }
        }
        done.sort_by_key(|p| p.links.iter().map(|l| (l.seq, l.tag)).collect::<Vec<_>>());
        done
    }

    /// Interpolate `s` as written in link `at` of `path` (properties of the
    /// unit's chain, child first; `maven.config` of the unit's start POM
    /// first of all). `extra` are profile properties of the module (they
    /// beat POM properties).
    fn interp(
        &self,
        s: &str,
        path: &ChainPath,
        _at: usize,
        unit_start: PomRef,
        extra: &[(String, String, u32)],
    ) -> Interped {
        let mut out = Interped {
            value: s.trim().to_string(),
            ..Interped::default()
        };
        let max = self.c.limits.max_indirection;
        let start_pom = self.c.pom(unit_start);
        let start_snap = self.c.snap(unit_start.0);
        let cfg = start_snap.and_then(|sn| start_pom.and_then(|p| sn.config_for(&p.path)));
        for _ in 0..=max {
            if !out.value.contains("${") {
                return out;
            }
            let mut next = String::new();
            let mut rest = out.value.clone();
            let mut changed = false;
            while let Some(i) = rest.find("${") {
                next.push_str(rest.get(..i).unwrap_or(""));
                let after = rest.get(i + 2..).unwrap_or("").to_string();
                let Some(end) = after.find('}') else {
                    next.push_str(rest.get(i..).unwrap_or(""));
                    rest.clear();
                    break;
                };
                let name = after.get(..end).unwrap_or("").to_string();
                match self.lookup(&name, path, cfg, unit_start, extra, &mut out) {
                    Some((v, _)) => {
                        next.push_str(&v);
                        changed = true;
                    }
                    None => {
                        if !out.missing.contains(&name) {
                            out.missing.push(name.clone());
                        }
                        next.push_str("${");
                        next.push_str(&name);
                        next.push('}');
                    }
                }
                rest = after.get(end + 1..).unwrap_or("").to_string();
                if next.len() > MAX_INTERP_LEN {
                    out.capped = true;
                    return out;
                }
            }
            next.push_str(&rest);
            out.value = next;
            if !changed {
                return out;
            }
        }
        out.capped = true;
        out
    }

    /// `maven.config` as it applies to a unit that starts at `start`.
    fn config_of(&self, start: PomRef) -> Option<&MavenConfig> {
        let p = self.c.pom(start)?;
        self.c.snap(start.0)?.config_for(&p.path)
    }

    fn lookup(
        &self,
        name: &str,
        path: &ChainPath,
        cfg: Option<&MavenConfig>,
        unit_start: PomRef,
        extra: &[(String, String, u32)],
        out: &mut Interped,
    ) -> Option<(String, Hit)> {
        let start_snap = self.c.snap(unit_start.0)?;
        // User properties (`-D` in maven.config) beat the model.
        if let Some(c) = cfg {
            if let Some((_, v, line)) = c.props.iter().rev().find(|(k, _, _)| k == name) {
                out.hops.push(Hop::noted(
                    "property",
                    Cite::new(&start_snap.snapshot, &c.path, Some(*line), &c.blob_oid),
                    format!("{name}={v}"),
                ));
                return Some((v.clone(), Hit::Start));
            }
        }
        // Built-ins of the unit's start POM.
        let me = self.c.pom(unit_start)?;
        let builtin = |k: &str| -> Option<(String, u32)> {
            match k {
                "groupId" => me.group_or_parent().map(|g| (g.to_string(), me.line)),
                "artifactId" => me.artifact.clone().map(|a| (a, me.line)),
                "version" => me.version.clone().or_else(|| {
                    me.parent
                        .as_ref()
                        .and_then(|p| p.version.clone().map(|v| (v, p.line)))
                }),
                _ => None,
            }
        };
        let bare = name
            .strip_prefix("project.")
            .or_else(|| name.strip_prefix("pom."))
            .unwrap_or(name);
        if let Some(rest) = name.strip_prefix("project.parent.") {
            let pr = me.parent.as_ref()?;
            let v = match rest {
                "groupId" => Some(pr.group.clone()),
                "artifactId" => Some(pr.artifact.clone()),
                "version" => pr.version.clone(),
                _ => None,
            };
            if let Some(v) = v {
                out.hops.push(Hop::noted(
                    "property",
                    Cite::new(&start_snap.snapshot, &me.path, Some(pr.line), &me.blob_oid),
                    format!("{name}={v}"),
                ));
                return Some((v, Hit::Start));
            }
        }
        if matches!(bare, "groupId" | "artifactId" | "version")
            && (name.starts_with("project.") || name.starts_with("pom.") || name == bare)
        {
            if let Some((v, line)) = builtin(bare) {
                out.hops.push(Hop::noted(
                    "property",
                    Cite::new(&start_snap.snapshot, &me.path, Some(line), &me.blob_oid),
                    format!("{name}={v}"),
                ));
                return Some((v, Hit::Start));
            }
        }
        // Profile properties of the module.
        if let Some((_, v, line)) = extra.iter().rev().find(|(k, _, _)| k == name) {
            out.hops.push(Hop::noted(
                "property",
                Cite::new(&start_snap.snapshot, &me.path, Some(*line), &me.blob_oid),
                format!("{name}={v}"),
            ));
            return Some((v.clone(), Hit::Profile));
        }
        // The chain, child first.
        for (i, link) in path.links.iter().enumerate() {
            if let Some(t) = link.tag {
                out.consulted.insert(t);
            }
            let Some(p) = self.c.pom(link.pom) else {
                continue;
            };
            if let Some((_, v, line)) = p.main.properties.iter().rev().find(|(k, _, _)| k == name) {
                if let Some(c) = self.cite(link.pom, Some(*line)) {
                    out.hops
                        .push(Hop::noted("property", c, format!("{name}={v}")));
                }
                return Some((v.clone(), Hit::Link(i)));
            }
        }
        if let End::Unknown(seq) = path.end {
            out.blocked = Some(seq);
        }
        None
    }

    /// Whether the version `s`, written in `path`, comes to a property of the
    /// profile with `props`, and then the publishers it takes to get there:
    /// a property between them that a corpus parent defines leads on only for
    /// who sees that parent.
    fn uses_profile(&self, s: &str, path: &ChainPath, props: &[Prop]) -> Option<Tags> {
        let start = path.links.first()?.pom;
        let cfg = self.config_of(start);
        // By how many links it takes, the fewest first.
        let mut texts: BTreeMap<usize, Vec<String>> = BTreeMap::from([(0, vec![s.to_string()])]);
        let mut seen: HashSet<String> = HashSet::new();
        while let Some((links, of)) = texts.pop_first() {
            for name in of.iter().flat_map(|t| references(t)) {
                if !seen.insert(name.to_string()) {
                    continue;
                }
                let mut unused = Interped::default();
                let found = self.lookup(name, path, cfg, start, props, &mut unused);
                let (v, takes) = match found {
                    None => continue,
                    Some((_, Hit::Profile)) => {
                        let first = path.links.iter().take(links);
                        return Some(first.filter_map(|l| l.tag).collect());
                    }
                    Some((v, Hit::Start)) => (v, links),
                    Some((v, Hit::Link(i))) => (v, links.max(i + 1)),
                };
                texts.entry(takes).or_default().push(v);
            }
        }
        None
    }

    /// Turn an interpolated version into a candidate.
    #[allow(clippy::too_many_arguments)]
    fn candidate(
        &self,
        rank: u32,
        tie: u32,
        source: &str,
        vi: &Interped,
        mut hops: Vec<Hop>,
        own: &[(u32, u32)],
    ) -> Vec<Candidate> {
        let needs: Vec<(u32, u32)> = vi
            .consulted
            .iter()
            .copied()
            .filter(|n| !own.contains(n))
            .collect();
        if let Some(bseq) = vi.blocked {
            if let Some(s) = self.sources.get(bseq as usize) {
                let mut needs2 = needs.clone();
                needs2.retain(|n| n.0 != bseq);
                return [Slot::Build, Slot::Declared]
                    .into_iter()
                    .map(|slot| {
                        let mut c = s.unknown_candidate(slot, rank);
                        c.tie = tie;
                        c.needs = needs2.clone();
                        c
                    })
                    .collect();
            }
        }
        hops.extend(vi.hops.iter().cloned());
        let (value, kind, reason) = if vi.capped {
            (
                None,
                ValueKind::Unresolved,
                Some("property_depth_cap".to_string()),
            )
        } else if !vi.missing.is_empty() {
            (
                None,
                ValueKind::Unresolved,
                Some(format!(
                    "external_property {}",
                    vi.missing
                        .iter()
                        .map(|m| format!("${{{m}}}"))
                        .collect::<Vec<_>>()
                        .join(", ")
                )),
            )
        } else {
            classify(&vi.value)
        };
        let reason = if hops.len() > MAX_HOPS {
            hops.truncate(MAX_HOPS);
            Some("chain_cap".to_string())
        } else {
            reason
        };
        let (value, kind) = if reason.as_deref() == Some("chain_cap") {
            (None, ValueKind::Unresolved)
        } else {
            (value, kind)
        };
        [Slot::Build, Slot::Declared]
            .into_iter()
            .map(|slot| Candidate {
                slot,
                rank,
                tie,
                value: value.clone(),
                kind,
                source: source.to_string(),
                reason: reason.clone(),
                hops: hops.clone(),
                needs: needs.clone(),
                scope: None,
                over: None,
            })
            .collect()
    }

    /// Build every fact from the sources and units.
    fn facts(mut self) -> ModuleFacts {
        let snap = self.c.snap(self.module.0).map_or_else(
            || SnapshotId {
                repo_id: String::new(),
                ref_name: String::new(),
                commit: String::new(),
            },
            |s| s.snapshot.clone(),
        );
        let manifest = self
            .c
            .pom(self.module)
            .map(|p| p.path.clone())
            .unwrap_or_default();
        // Managed (and plugin-managed) candidates by (namespace, name,
        // management variant, condition).
        type Key = (bool, String, String, Option<String>);
        let mut managed: BTreeMap<Key, Vec<Held>> = BTreeMap::new();
        // (fact, management variant, whether the entry states its scope)
        type Declared = (Fact, String, bool, Option<Way>, Option<(u32, u32)>);
        // Each with its place: the link, the section, and in its list.
        type Placed = ((usize, usize, usize), Declared);
        let mut direct: Vec<Placed> = Vec::new();
        let units = std::mem::take(&mut self.units);
        let module = self.module;
        // The module's profiles that override properties: their values
        // reach every entry of the module's effective model (its parents'
        // included), not only the profile's own entries.
        let mprofiles: Vec<(String, Vec<Prop>, bool)> = self
            .c
            .pom(module)
            .map(|p| {
                p.profiles
                    .iter()
                    .filter(|(_, _, s)| !s.properties.is_empty())
                    .map(|(id, _, s)| (id.clone(), s.properties.clone(), s.activation))
                    .collect()
            })
            .unwrap_or_default();
        for unit in &units {
            let mut own: Vec<(u32, u32)> = unit.under.clone();
            if let Some(t) = unit.tag {
                own.push(t);
            }
            for path in &unit.paths {
                // Keys already declared nearer on this path (a child's
                // dependency replaces the inherited one).
                let mut declared: HashSet<(bool, String, String)> = HashSet::new();
                for (d, link) in path.links.iter().enumerate() {
                    let Some(p) = self.c.pom(link.pom) else {
                        continue;
                    };
                    let mut own_l = own.clone();
                    if let Some(t) = link.tag {
                        own_l.push(t);
                    }
                    let (rank, tie) = (link.seq, link.tag.map_or(0, |t| t.1));
                    let mut sections: Vec<(Option<String>, &Section, &[Prop])> =
                        vec![(None, &p.main, &[])];
                    if unit.is_module && d == 0 {
                        for (id, _, s) in &p.profiles {
                            sections.push((Some(format!("profile:{id}")), s, &s.properties));
                        }
                    }
                    // Module profiles apply to the main sections of the
                    // module's own chain only (an imported BOM is a model
                    // of its own).
                    let profs: &[(String, Vec<Prop>, bool)] =
                        if unit.is_module { &mprofiles } else { &[] };
                    for (nth, (cond, sec, extra)) in sections.into_iter().enumerate() {
                        let profs = if cond.is_none() { profs } else { &[] };
                        for (plugin, list) in [(false, &sec.managed), (true, &sec.plugin_managed)] {
                            for (k, e) in list.iter().enumerate() {
                                if e.is_import() {
                                    continue;
                                }
                                let Some((name, name_ok)) =
                                    self.name_of(e, path, d, unit, extra, &own_l)
                                else {
                                    continue;
                                };
                                let Some(at) = self.cite(link.pom, Some(e.line)) else {
                                    continue;
                                };
                                let mut hops = unit.import_hops.clone();
                                hops.extend(link.path_hops.iter().cloned());
                                hops.push(Hop::new("managed_entry", at));
                                let source = if unit.tag.is_some() || !unit.is_module {
                                    "bom"
                                } else if d == 0 {
                                    "managed"
                                } else {
                                    "parent"
                                };
                                let (cands, overrides) = match (&e.version, name_ok) {
                                    (_, false) => (unresolved_name(rank, tie, hops), Vec::new()),
                                    (Some(v), true) => self.version_cands(
                                        rank, tie, source, v, path, d, unit, extra, hops, &own_l,
                                        profs,
                                    ),
                                    (None, true) => continue,
                                };
                                let scope = if plugin {
                                    Scope::BuildPlugin
                                } else {
                                    maven_scope(e)
                                };
                                let variant = if plugin { String::new() } else { e.variant() };
                                // Each entry's own scope: a hidden one's must
                                // never become the fact's.
                                let mut cands = cands;
                                let mut overrides = overrides;
                                for c in cands
                                    .iter_mut()
                                    .chain(overrides.iter_mut().flat_map(|(_, o, _)| o.iter_mut()))
                                {
                                    c.scope = Some(scope);
                                }
                                let key = |cond| (plugin, name.clone(), variant.clone(), cond);
                                managed
                                    .entry(key(cond.clone()))
                                    .or_default()
                                    .extend(Held::all(cands, &Tags::new(), (nth, k)));
                                for (pc, oc, by) in overrides {
                                    managed.entry(key(Some(pc))).or_default().extend(Held::all(
                                        oc,
                                        &by,
                                        (nth, k),
                                    ));
                                }
                            }
                        }
                        // Dependencies and plugins: the module's own, and
                        // (main section) those it inherits from its chain.
                        if !unit.is_module {
                            continue;
                        }
                        let own_decl = d == 0 && link.pom == module;
                        if !own_decl && (d == 0 || cond.is_some()) {
                            continue;
                        }
                        for (plugin, list) in [(false, &sec.deps), (true, &sec.plugins)] {
                            for (k, e) in list.iter().enumerate() {
                                let Some((name, name_ok)) =
                                    self.name_of(e, path, d, unit, extra, &own_l)
                                else {
                                    continue;
                                };
                                let Some(at) = self.cite(link.pom, Some(e.line)) else {
                                    continue;
                                };
                                let variant = if plugin { String::new() } else { e.variant() };
                                let key = (plugin, name.clone(), variant.clone());
                                if own_decl {
                                    if cond.is_none() {
                                        declared.insert(key);
                                    }
                                } else if !declared.insert(key) {
                                    continue;
                                }
                                let (r0, t0, source, hops) = if own_decl {
                                    (0, 0, "declared", vec![Hop::new("declares", at.clone())])
                                } else {
                                    let mut h = link.path_hops.clone();
                                    h.push(Hop::new("inherited", at.clone()));
                                    (rank, tie, "inherited", h)
                                };
                                let way =
                                    (!own_decl && name_ok && e.version.is_none()).then(|| {
                                        let links = path.links.iter().take(d + 1);
                                        Way {
                                            hops: hops.clone(),
                                            on: links.filter_map(|l| l.tag).collect(),
                                            scoped: plugin || e.scope.is_some(),
                                        }
                                    });
                                let (cands, overrides) = match (&e.version, name_ok) {
                                    (_, false) => (unresolved_name(r0, t0, hops), Vec::new()),
                                    (Some(v), true) => self.version_cands(
                                        r0, t0, source, v, path, d, unit, extra, hops, &own_l,
                                        profs,
                                    ),
                                    (None, true) => (Vec::new(), Vec::new()),
                                };
                                let mut notes = Vec::new();
                                if plugin {
                                    notes.push("plugin".to_string());
                                }
                                if !own_decl {
                                    notes.push("inherited".to_string());
                                }
                                if !variant.is_empty() {
                                    notes.push(variant.clone());
                                }
                                let mk = |condition: Option<String>, candidates: Vec<Candidate>| {
                                    Fact {
                                        ecosystem: Ecosystem::Maven,
                                        name: name.clone(),
                                        scope: if plugin {
                                            Scope::BuildPlugin
                                        } else {
                                            maven_scope(e)
                                        },
                                        condition,
                                        role: Role::Direct,
                                        check: super::CheckKind::Agree,
                                        combine: Combine::First,
                                        // An inherited dependency is declared in a
                                        // parent: it exists only through that
                                        // parent's candidates.
                                        declared_at: own_decl.then(|| at.clone()),
                                        candidates,
                                        notes: notes.clone(),
                                    }
                                };
                                let scoped = plugin || e.scope.is_some();
                                let own = mk(cond.clone(), cands);
                                let own = (own, variant.clone(), scoped, way, None);
                                direct.push(((d, nth, k), own));
                                for (pc, mut oc, by) in overrides {
                                    for c in &mut oc {
                                        c.over = Some(by.iter().copied().collect());
                                    }
                                    let by = by.last().copied();
                                    let f = mk(Some(pc), oc);
                                    direct.push((
                                        (d, nth, k),
                                        (f, variant.clone(), scoped, None, by),
                                    ));
                                }
                            }
                        }
                    }
                }
            }
        }
        // By their places, not by the way on which they were met first: that can
        // be the way through a parent that a caller does not see.
        for of in managed.values_mut() {
            of.sort_by_key(|h| h.place);
        }
        direct.sort_by_key(|(place, _)| *place);
        // Direct facts declared once per path: fold identical ones (same
        // name, scope, condition, line, variant), merging candidates.
        type FoldKey = (String, Scope, Option<String>, Option<u32>, bool, String);
        type Folded = (Fact, bool, Vec<Way>, Vec<Option<(u32, u32)>>);
        let mut folded: BTreeMap<FoldKey, Folded> = BTreeMap::new();
        for (_, (f, variant, scoped, way, by)) in direct {
            let plugin = f.notes.iter().any(|n| n == "plugin");
            let key = (
                f.name.clone(),
                f.scope,
                f.condition.clone(),
                f.declared_at.as_ref().and_then(|c| c.line),
                plugin,
                variant,
            );
            match folded.get_mut(&key) {
                Some((g, _, ways, all_by)) => {
                    all_by.push(by);
                    for c in f.candidates {
                        if !g.candidates.contains(&c) {
                            g.candidates.push(c);
                        }
                    }
                    ways.extend(way.filter(|w| !ways.contains(w)));
                }
                None => {
                    folded.insert(key, (f, scoped, way.into_iter().collect(), vec![by]));
                }
            }
        }
        let mut facts: Vec<Fact> = Vec::new();
        for ((name, _, cond, _, plugin, variant), (mut f, scoped, ways, by)) in folded {
            f.notes.extend(super::given_by(by));
            // A declared version wins for the direct dependency (management
            // applies to versionless and transitive ones). Otherwise the
            // unconditional management, plus the profile's own for a
            // profile fact.
            if !f.candidates.is_empty() && ways.is_empty() {
                facts.push(f);
                continue;
            }
            let mut extra: Vec<Held> = Vec::new();
            let mut base: Vec<Held> = Vec::new();
            for ((mp, mname, mvar, mcond), cands) in &managed {
                if *mp == plugin && *mname == name && *mvar == variant {
                    if mcond.is_none() {
                        base.extend(cands.iter().cloned());
                    } else if *mcond == cond {
                        extra.extend(cands.iter().cloned());
                    }
                }
            }
            let of_profile = extra.len();
            let managed = overlay(extra, base);
            // What a parent lists without a version has the managed one only
            // where that parent is.
            if !ways.is_empty() {
                // `overlay` keeps each of the others once.
                let once = managed.iter().enumerate().filter(|(i, c)| {
                    *i >= of_profile || !managed.iter().take(*i).any(|other| other == *c)
                });
                let with: Vec<_> = once.map(|(_, c)| (c, self.stands_on(c))).collect();
                for w in &ways {
                    let fits = with.iter().filter(|(_, on)| w.goes_with(on));
                    f.candidates.extend(fits.map(|(c, _)| w.to(c)));
                }
                facts.push(f);
                continue;
            }
            f.candidates = managed;
            // A managed `<scope>` applies to a dependency that states none.
            if scoped {
                for c in &mut f.candidates {
                    c.scope = None;
                }
            }
            facts.push(f);
        }
        // Managed facts are budgeted per owner (the module's own content,
        // or the publisher a candidate comes from): a hidden BOM's entries
        // never push a visible one's out. A dropped fact shows as
        // `managed_cap` on what owned it.
        let mut per_owner: HashMap<Option<(u32, u32)>, usize> = HashMap::new();
        for ((plugin, name, variant, cond), cands) in &managed {
            if *plugin {
                continue;
            }
            let owners: BTreeSet<Option<(u32, u32)>> = cands
                .iter()
                .filter(|h| h.c.slot == Slot::Build)
                .map(|h| self.owner_of(&h.c))
                .collect();
            // Each owner by itself: whether another lists the name too decides
            // nothing for it.
            let (open, full): (Vec<_>, Vec<_>) = owners
                .into_iter()
                .partition(|o| per_owner.get(o).copied().unwrap_or(0) < MAX_MANAGED_FACTS);
            for o in &full {
                self.note_managed_cap(*o);
            }
            if open.is_empty() {
                continue;
            }
            for o in open {
                *per_owner.entry(o).or_insert(0) += 1;
            }
            let mut cands = Cow::Borrowed(cands);
            if !full.is_empty() {
                cands
                    .to_mut()
                    .retain(|h| !full.contains(&self.owner_of(&h.c)));
            }
            let cands = &*cands;
            let scope = self.fact_scope(cands);
            let mut notes = Vec::new();
            let cands = if cond.is_some() {
                // A profile's managed entry sits on top of the unconditional
                // management (and replaces it within the same POM). Only the
                // profile's own makes it a fact.
                notes = super::given_by(cands.iter().map(|h| {
                    let own = (h.c.rank, h.c.tie);
                    let deepest = h.by.last().copied().map_or(own, |by| by.max(own));
                    let source = self.sources.get(deepest.0 as usize);
                    let always = source.is_some_and(|s| s.local && s.under.is_none());
                    (!always).then_some(deepest)
                }));
                let base = managed.get(&(false, name.clone(), variant.clone(), None));
                overlay(cands.clone(), base.cloned().unwrap_or_default())
            } else {
                cands.iter().map(|h| h.c.clone()).collect()
            };
            facts.push(Fact {
                ecosystem: Ecosystem::Maven,
                name: name.clone(),
                scope,
                condition: join_cond(cond.as_deref(), variant),
                role: Role::Managed,
                check: super::CheckKind::Agree,
                combine: Combine::First,
                declared_at: None,
                candidates: cands,
                notes,
            });
        }
        for f in &mut facts {
            super::in_order(&mut f.candidates);
        }
        ModuleFacts {
            snapshot: snap,
            manifest_path: manifest,
            sources: self.sources,
            facts,
            reasons: self.reasons.into_iter().collect(),
            inputs: self.inputs.into_iter().collect(),
        }
    }

    /// The budget owner of a candidate: the publisher it comes from, or the
    /// one its (local) source is read under; `None` for the module's own.
    fn owner_of(&self, c: &Candidate) -> Option<(u32, u32)> {
        if c.tie > 0 {
            return Some((c.rank, c.tie));
        }
        self.sources.get(c.rank as usize).and_then(|s| s.under)
    }

    fn note_managed_cap(&mut self, owner: Option<(u32, u32)>) {
        match owner {
            None => {
                self.reasons.insert("managed_cap".into());
            }
            Some((seq, tie)) => {
                let p = self
                    .sources
                    .get_mut(seq as usize)
                    .and_then(|s| s.publishers.get_mut((tie as usize).checked_sub(1)?));
                if let Some(p) = p {
                    if !p.notes.iter().any(|n| n == "managed_cap") {
                        p.notes.push("managed_cap".into());
                    }
                }
            }
        }
    }

    /// The publishers that `c` comes from or needs, with those that these are
    /// nested under: by the source, the ties.
    fn stands_on(&self, c: &Candidate) -> BTreeMap<u32, BTreeSet<u32>> {
        let mut out: BTreeMap<u32, BTreeSet<u32>> = BTreeMap::new();
        for from in std::iter::once((c.rank, c.tie)).chain(c.needs.iter().copied()) {
            let mut next = Some(from);
            while let Some((seq, tie)) = next {
                if !out.entry(seq).or_default().insert(tie) {
                    break;
                }
                next = self.sources.get(seq as usize).and_then(|s| s.under);
            }
        }
        out
    }

    /// A managed fact's stored scope, from content every principal sees:
    /// the first local entry, else `compile`. The caller is shown the
    /// selected candidate's own scope.
    fn fact_scope(&self, cands: &[Held]) -> Scope {
        cands
            .iter()
            .filter(|h| {
                h.c.slot == Slot::Build
                    && h.c.tie == 0
                    && h.by.is_empty()
                    && self
                        .sources
                        .get(h.c.rank as usize)
                        .is_some_and(|s| s.local && s.under.is_none())
            })
            .min_by_key(|h| h.c.rank)
            .and_then(|h| h.c.scope)
            .unwrap_or(Scope::Compile)
    }

    /// Candidates of a version as written in link `d` of `path`, and, for
    /// each module profile (`profs`) whose properties change its value,
    /// that profile's candidates (`profile:<id>`). When such a profile may
    /// be active without `-P` the default value is not the build's:
    /// `profile_dependent <id>`.
    ///
    /// Two equal values are no change only when no corpus parent has a part
    /// in them beyond those the entry is read from: for who does not see that
    /// parent they are not equal, and the rest must not depend on that.
    #[allow(clippy::too_many_arguments)]
    fn version_cands(
        &self,
        rank: u32,
        tie: u32,
        source: &str,
        v: &str,
        path: &ChainPath,
        d: usize,
        unit: &Unit,
        extra: &[Prop],
        hops: Vec<Hop>,
        own: &[(u32, u32)],
        profs: &[(String, Vec<Prop>, bool)],
    ) -> (Vec<Candidate>, Vec<Override>) {
        let vi = self.interp_in(v, path, d, unit, extra);
        let mut base = self.candidate(rank, tie, source, &vi, hops.clone(), own);
        let mut overrides = Vec::new();
        let mut dependent: Option<&str> = None;
        if v.contains("${") {
            let mut near: Tags = own.iter().copied().collect();
            near.extend(path.links.iter().take(d + 1).filter_map(|l| l.tag));
            let settled = |x: &Interped| x.blocked.is_none() && x.consulted.is_subset(&near);
            for (id, props, auto) in profs {
                let Some(by) = self.uses_profile(v, path, props) else {
                    continue;
                };
                let pv = self.interp_in(v, path, d, unit, props);
                let same = pv.value == vi.value && pv.missing == vi.missing;
                if same && settled(&vi) && settled(&pv) {
                    continue;
                }
                overrides.push((
                    format!("profile:{id}"),
                    self.candidate(rank, tie, source, &pv, hops.clone(), own),
                    by.difference(&own.iter().copied().collect())
                        .copied()
                        .collect(),
                ));
                let further = |t: &(u32, u32)| !near.contains(t) && !vi.consulted.contains(t);
                let same = same && !pv.consulted.iter().any(further);
                if *auto && !same && dependent.is_none() {
                    dependent = Some(id);
                }
            }
        }
        if let Some(id) = dependent {
            for c in &mut base {
                if c.reason.is_none() || c.value.is_some() {
                    c.value = None;
                    c.kind = ValueKind::Unresolved;
                    c.reason = Some(format!("profile_dependent {id}"));
                }
            }
        }
        (base, overrides)
    }

    fn interp_in(
        &self,
        s: &str,
        path: &ChainPath,
        d: usize,
        unit: &Unit,
        extra: &[(String, String, u32)],
    ) -> Interped {
        let start = path.links.first().map_or((0, 0), |l| l.pom);
        let _ = unit;
        self.interp(s, path, d, start, extra)
    }

    /// The coordinate of `e`. The second value is `false` when naming it
    /// needed a cross-repo publisher other than the entry's own source (and
    /// those it is nested under): the name would then depend on content
    /// another principal may not see, so the raw spelling is kept.
    fn name_of(
        &self,
        e: &Entry,
        path: &ChainPath,
        d: usize,
        unit: &Unit,
        extra: &[(String, String, u32)],
        own: &[(u32, u32)],
    ) -> Option<(String, bool)> {
        let (g, a) = (e.group.as_deref()?, e.artifact.as_deref()?);
        let gi = self.interp_in(g, path, d, unit, extra);
        let ai = self.interp_in(a, path, d, unit, extra);
        let ok = gi.missing.is_empty()
            && ai.missing.is_empty()
            && !gi.capped
            && !ai.capped
            && gi
                .consulted
                .iter()
                .chain(ai.consulted.iter())
                .all(|t| own.contains(t));
        if ok {
            Some((format!("{}:{}", gi.value.trim(), ai.value.trim()), true))
        } else {
            Some((format!("{}:{}", g.trim(), a.trim()), false))
        }
    }
}

/// The way to a parent that lists a dependency without a version.
#[derive(Clone, PartialEq)]
struct Way {
    /// From the module to the line in the parent.
    hops: Vec<Hop>,
    /// The parents of other repositories on it, `(seq, tie)`.
    on: Vec<(u32, u32)>,
    /// The line states a scope, so a managed one does not apply.
    scoped: bool,
}

impl Way {
    /// Not where a candidate that stands on these publishers has another one
    /// of a parent that is on this way: only one of them is the parent.
    fn goes_with(&self, on: &BTreeMap<u32, BTreeSet<u32>>) -> bool {
        let other = |(s, t): &(u32, u32)| on.get(s).is_some_and(|all| all.iter().any(|o| o != t));
        !self.on.iter().any(other)
    }

    /// The managed candidate `c`, for what stands at the end of this way.
    fn to(&self, c: &Candidate) -> Candidate {
        let mut c = c.clone();
        c.hops.splice(0..0, self.hops.iter().cloned());
        // The way first and in its order.
        let more = std::mem::replace(&mut c.needs, self.on.clone());
        c.needs
            .extend(more.into_iter().filter(|n| !self.on.contains(n)));
        if self.scoped {
            c.scope = None;
        }
        c
    }
}

/// `top` over `base`: a base candidate from a source (`rank`, `tie`) that
/// `top` already supplies is replaced (a profile entry replaces the same
/// key of its own POM). Where parents lead to what `top` has, that depends on
/// who asks, so both are kept ([`Candidate::over`]).
fn overlay(top: Vec<Held>, base: Vec<Held>) -> Vec<Candidate> {
    let mut have: HashSet<(Slot, u32, u32)> = HashSet::new();
    let mut out: Vec<Candidate> = Vec::new();
    for Held { mut c, by, .. } in top {
        if by.is_empty() {
            have.insert((c.slot, c.rank, c.tie));
        }
        c.over = Some(by.into_iter().collect());
        out.push(c);
    }
    for Held { c, .. } in base {
        if !have.contains(&(c.slot, c.rank, c.tie)) && !out.contains(&c) {
            out.push(c);
        }
    }
    out
}

/// The names in the `${name}`s of `s`.
fn references(s: &str) -> impl Iterator<Item = &str> {
    s.split("${")
        .skip(1)
        .filter_map(|x| x.split_once('}'))
        .map(|(name, _)| name)
}

fn under_of(u: &[(u32, u32)]) -> Option<(u32, u32)> {
    // The deepest enclosing publisher: the selector walks `under` upwards
    // through each source's own `under`, so the innermost one suffices for
    // the chain; extra conditions (from interpolation) are carried by the
    // candidates' `needs`.
    u.iter().max_by_key(|(s, _)| *s).copied()
}

fn unresolved_name(rank: u32, tie: u32, hops: Vec<Hop>) -> Vec<Candidate> {
    [Slot::Build, Slot::Declared]
        .into_iter()
        .map(|slot| Candidate {
            slot,
            rank,
            tie,
            value: None,
            kind: ValueKind::Unresolved,
            source: "declared".into(),
            reason: Some("coordinate_needs_evaluation".into()),
            hops: hops.clone(),
            needs: Vec::new(),
            scope: None,
            over: None,
        })
        .collect()
}

/// Kind of a fully expanded Maven version.
fn classify(v: &str) -> (Option<String>, ValueKind, Option<String>) {
    let t = v.trim();
    if t == "LATEST" || t == "RELEASE" {
        return (
            None,
            ValueKind::Unresolved,
            Some(format!("dynamic_version {t}")),
        );
    }
    let (c, reason) = version_constraint(t);
    match reason {
        None if t.starts_with('[') || t.starts_with('(') => (Some(c.raw), ValueKind::Range, None),
        None => (Some(c.raw), ValueKind::Exact, None),
        Some(r) => (
            None,
            ValueKind::Unresolved,
            Some(format!("unevaluated_expression {r}")),
        ),
    }
}

fn maven_scope(e: &Entry) -> Scope {
    if e.optional {
        return Scope::Optional;
    }
    match e.scope.as_deref().map(str::trim) {
        Some("test") => Scope::Test,
        Some("provided") | Some("system") => Scope::Provided,
        Some("runtime") => Scope::Runtime,
        Some("import") => Scope::Import,
        _ => Scope::Compile,
    }
}
