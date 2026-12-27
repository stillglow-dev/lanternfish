//! Maven build facts (design §2.1).
//!
//! What is modelled, from Maven's documented model-building rules:
//! - **Properties**: `${x}` from the POM and its parent chain (child
//!   first), the `project.*` / `pom.*` built-ins with `project.parent.*`,
//!   which no property changes, the same by their bare names (`${version}`)
//!   when no property of the whole chain has the name, and CI-friendly `-Dx=y` user properties in `.mvn/maven.config` (which
//!   beat POM properties). A property defined nowhere visible is
//!   `external_property` (it may come from `-D` or `settings.xml`). Every
//!   substitution is a `property` hop.
//! - **Parent chain**: inside the snapshot first (`relativePath`, then a
//!   unique `group:artifact`), unless it has another version there, then in the corpus at the **exact** parent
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
//!   The same holds for a value, a managed version and an inherited
//!   dependency that such a profile of a parent or a BOM can change, and for
//!   an entry that a profile declares again. What else the profiles of
//!   parents and BOMs add is not applied; their sources carry the note
//!   `profiles_ignored`. An entry that a section has twice, with two
//!   versions, is `unresolved(declared_twice)`. So is one that the chain
//!   writes in two ways (`${g}:b` beside `org.ex:b`). An entry whose name has
//!   a property hangs on the parents of other repositories, which can write
//!   the name out: it is as unknown as the first one that is not visible.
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
//!   `declared_twice g:a`, and not one of the versions.
//! - **Inheritance**: `<dependencies>` and `<build><plugins>` of the parent
//!   chain are direct facts of the module (note `inherited`, no
//!   `declared_at`) unless a nearer link declares the same key.
//! - **Plugins**: `build-plugin` facts for declared versions, versionless
//!   ones from `pluginManagement` of the parent chain. An imported BOM has
//!   no part in them ([`super::PLUGIN`]).

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};

use super::{
    CAP_SENTINEL, Candidate, Cite, Combine, DECLARED_TWICE, Fact, Hop, MAX_HOPS, MAX_PUBLISHERS,
    MAX_SOURCES, MAX_SOURCES_TOTAL, MAX_WORLDS, ModuleFacts, PLUGIN, PUBLISHER_CAP, Publisher,
    Role, Slot, Source, SourceKind, ValueKind,
};
use crate::jvm::tools::{
    ToolOf, Used, build_classpath, clashes, files_of, has_other_spelling, spelled,
};
use crate::jvm::{
    can_be_active, can_stand_for, java_lines, join, maven_scope, max_naming, properties_in,
    version_constraint, xml,
};
use crate::model::{Ecosystem, Scope, SnapshotId};
use crate::parser::{Limits, SourceFile, basename, dirname};
use crate::version::{Version, parse_range};

/// Most managed facts per module (spring-boot-dependencies alone manages
/// about a thousand coordinates); the rest is a module reason.
pub const MAX_MANAGED_FACTS: usize = 8192;
/// Most managed facts per module, every owner together (memory bound,
/// reported as `corpus_cap`).
pub const MAX_MANAGED_TOTAL: usize = 65536;
/// Rows of managed facts that a snapshot can have however little text it has: what
/// the largest public build that was measured has (`apache/camel`, 5.9 million).
const MANAGED_ROWS: usize = 6_000_000;
/// The same for each byte of its POMs. That build has 1.6.
const MANAGED_ROWS_PER_BYTE: usize = 7;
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
    /// `optional`.
    pub optional: Option<String>,
    /// `type` (`None`: `jar`).
    pub kind: Option<String>,
    /// `classifier`, also when it is empty.
    pub classifier: Option<String>,
    /// What the build runs with: where that stands.
    pub tool: Option<ToolOf>,
    /// `inherited` of a plugin: anything but `true` is `false` for Maven, also
    /// a property.
    pub inherited: Option<bool>,
    /// A plugin with executions.
    pub executions: bool,
    /// Line of the `artifactId` (the line that names the coordinate).
    pub line: u32,
}

impl Entry {
    /// `groupId:artifactId` as they are written.
    fn raw_name(&self) -> String {
        let of = |s: &Option<String>| s.as_deref().map(str::trim).unwrap_or("").to_string();
        format!("{}:{}", of(&self.group), of(&self.artifact))
    }

    /// Its type and classifier as Maven compares them in two POMs.
    fn spelled(&self) -> String {
        spelled(self.kind.as_deref(), self.classifier.as_deref())
    }

    /// All of its name as it is written.
    fn key(&self) -> (String, String) {
        (self.raw_name(), self.spelled())
    }

    /// The same with its type and classifier made by `of`.
    fn with_variant(&self, mut of: impl FnMut(&str) -> String) -> Entry {
        Entry {
            kind: self.kind.as_deref().map(&mut of),
            classifier: self.classifier.as_deref().map(&mut of),
            ..Entry::default()
        }
    }

    /// The files that it can be, when its type and classifier are known: see
    /// [`files_of`].
    fn files(&self) -> (String, Option<String>) {
        let of = |s: &Option<String>| s.as_deref().map(str::trim).map(str::to_string);
        files_of(
            &of(&self.kind).unwrap_or_default(),
            of(&self.classifier).as_deref(),
        )
    }

    /// Whether a parent keeps the plugin for itself. One with executions is
    /// there in its children all the same, with its version.
    fn is_kept(&self) -> bool {
        self.inherited == Some(false) && !self.executions
    }

    /// Whether it is a BOM import.
    fn is_import(&self) -> bool {
        self.scope.as_deref() == Some("import") && self.is_bom()
    }

    /// Whether its type is that of a BOM: one with another type is no import
    /// whatever its scope is.
    fn is_bom(&self) -> bool {
        let kind = self.kind.as_deref().unwrap_or("");
        kind == "pom" || kind.contains("${")
    }

    /// Maven's management key, with the properties not filled in. An empty
    /// `<classifier>` is not the same as none.
    fn key_as_written(&self) -> String {
        format!("{}:{}", self.raw_name(), self.spelled())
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
    /// What the build runs with beside its plugins: their own dependencies,
    /// annotation processors, extensions, and the `<reporting>` plugins.
    pub tools: Vec<Entry>,
    /// A profile that may be active without `-P`: its `<activation>` has
    /// `activeByDefault=true` or any condition (jdk, os, file, property).
    pub activation: bool,
}

impl Section {
    /// Its entries, by where they stand.
    fn entries(&self) -> [(At, &Vec<Entry>); 4] {
        [
            (At::Managed, &self.managed),
            (At::PluginManaged, &self.plugin_managed),
            (At::Dependency, &self.deps),
            (At::Plugin, &self.plugins),
        ]
    }

    fn is_empty(&self) -> bool {
        self.properties.is_empty()
            && self.managed.is_empty()
            && self.deps.is_empty()
            && self.plugins.is_empty()
            && self.plugin_managed.is_empty()
            && self.tools.is_empty()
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
    /// `packaging`.
    pub packaging: Option<String>,
    /// `<parent>`.
    pub parent: Option<Parent>,
    /// The project section.
    pub main: Section,
    /// `<profiles>`: id, line, section.
    pub profiles: Vec<(String, u32, Section)>,
    /// What those that can be active without `-P` give.
    auto: Auto,
}

/// What the profiles of a POM give that can be active without `-P`: the id of
/// the profile and the value, as it is written.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
struct Auto {
    /// By property.
    properties: HashMap<String, Vec<(String, String)>>,
    /// By place (see [`At`]), name and variant of an entry.
    entries: HashMap<EntryKey, Vec<(usize, String, Option<String>)>>,
    /// The entries that the main section has more than once, with other
    /// versions.
    twice: HashSet<EntryKey>,
    /// The same for each profile, by its place.
    twice_in: HashSet<(usize, EntryKey)>,
    /// The plugins that such a profile keeps from the children, and those that
    /// it gives them: by the id of the first one.
    keeps: HashMap<EntryKey, String>,
    gives: HashMap<EntryKey, String>,
}

/// The place of an entry, and its name with its type and classifier, as they
/// are written.
type EntryKey = (At, String, String);

fn entry_key(at: At, e: &Entry) -> EntryKey {
    let (name, kind) = e.key();
    (at, name, kind)
}

/// Where an entry of a POM stands.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
enum At {
    Managed,
    PluginManaged,
    Dependency,
    Plugin,
}

impl Auto {
    fn of(p: &Pom) -> Self {
        let mut out = Auto::default();
        let mut seen: HashMap<EntryKey, &Option<String>> = HashMap::new();
        for (at, list) in p.main.entries() {
            for e in list {
                let key = entry_key(at, e);
                if *seen.entry(key.clone()).or_insert(&e.version) != &e.version {
                    out.twice.insert(key);
                }
            }
        }
        for (i, (_, _, s)) in p.profiles.iter().enumerate() {
            let mut seen: HashMap<EntryKey, &Option<String>> = HashMap::new();
            for (at, list) in s.entries() {
                for e in list {
                    let key = entry_key(at, e);
                    if *seen.entry(key.clone()).or_insert(&e.version) != &e.version {
                        out.twice_in.insert((i, key));
                    }
                }
            }
        }
        for (i, (id, _, s)) in p.profiles.iter().enumerate() {
            if !s.activation {
                continue;
            }
            for (k, v, _) in &s.properties {
                let all = out.properties.entry(k.clone()).or_default();
                all.push((id.clone(), v.clone()));
            }
            for (at, list) in s.entries() {
                for e in list {
                    if e.is_kept() {
                        let first = out.keeps.entry(entry_key(at, e));
                        first.or_insert_with(|| id.clone());
                    } else if e.executions || e.inherited == Some(true) {
                        let first = out.gives.entry(entry_key(at, e));
                        first.or_insert_with(|| id.clone());
                    }
                    let all = out.entries.entry(entry_key(at, e)).or_default();
                    all.push((i, id.clone(), e.version.clone()));
                }
            }
        }
        out
    }

    /// The profile that gives the property `name` another value than `v`.
    fn property(&self, name: &str, v: &str) -> Option<&str> {
        let all = self.properties.get(name)?;
        all.iter().find(|(_, x)| x != v).map(|(id, _)| id.as_str())
    }

    /// Why the entry `e` of the profile `of` is not the only one: the same
    /// profile has it twice, or a later one that can be active has it too.
    fn in_profile(&self, p: &Pom, of: &str, at: At, e: &Entry) -> Option<String> {
        let own = p.profiles.iter().position(|(id, _, _)| id == of)?;
        let key = entry_key(at, e);
        if self.twice_in.contains(&(own, key.clone())) {
            return Some(DECLARED_TWICE.into());
        }
        let all = self.entries.get(&key)?.iter();
        let mut later = all.filter(|(k, _, v)| *k > own && *v != e.version);
        later.next().map(|(_, id, _)| by_profile(id))
    }

    /// Why the plugin `e` of the main section need not give its version to one
    /// without a version that the profile at `own` has.
    fn plugin_for(&self, own: usize, e: &Entry) -> Option<String> {
        let key = entry_key(At::Plugin, e);
        if self.twice.contains(&key) || self.twice_in.contains(&(own, key.clone())) {
            return Some(DECLARED_TWICE.into());
        }
        let mut all = self.entries.get(&key)?.iter();
        let other = all.find(|(_, _, v)| v.is_some() && *v != e.version);
        other.map(|(_, id, _)| by_profile(id))
    }

    /// Why the entry `e` of the main section is not the only one: a profile
    /// has it with another version, or the section itself.
    fn entry(&self, at: At, e: &Entry) -> Option<String> {
        let key = entry_key(at, e);
        if self.twice.contains(&key) {
            return Some(DECLARED_TWICE.into());
        }
        self.profile_of(at, e)
    }

    /// The same for the profiles alone.
    fn profile_of(&self, at: At, e: &Entry) -> Option<String> {
        let mut all = self.entries.get(&entry_key(at, e))?.iter();
        let other = all.find(|(_, _, v)| *v != e.version);
        other.map(|(_, id, _)| by_profile(id))
    }
}

impl Pom {
    /// What the POM says of itself under `name`, and the line.
    fn own(&self, name: &str) -> Option<(String, u32)> {
        let parent = self.parent.as_ref();
        let of = |s: &str| (s.to_string(), parent.map_or(self.line, |p| p.line));
        match name {
            "groupId" => Some((self.group_or_parent()?.to_string(), self.line)),
            "artifactId" => Some((self.artifact.clone()?, self.line)),
            "version" => {
                let above = || parent.and_then(|p| p.version.as_deref()).map(of);
                self.version.clone().or_else(above)
            }
            "packaging" => {
                let of = self.packaging.as_deref().unwrap_or("jar");
                Some((of.to_string(), self.line))
            }
            "parent.groupId" => parent.map(|p| of(&p.group)),
            "parent.artifactId" => parent.map(|p| of(&p.artifact)),
            "parent.version" => parent.and_then(|p| p.version.as_deref()).map(of),
            _ => None,
        }
    }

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
        optional: e.text_of("optional").map(str::to_string),
        kind: as_written("type"),
        classifier: as_written("classifier"),
        tool: None,
        inherited: None,
        executions: false,
        line: e.child("artifactId").map_or(e.line, |a| a.line),
    }
}

fn plugin(e: &xml::Element) -> Entry {
    let inherited = e.child("inherited").map(|i| i.text.trim());
    let executions = e.child("executions");
    Entry {
        inherited: inherited.map(|i| i.eq_ignore_ascii_case("true")),
        executions: executions.is_some_and(|x| x.child("execution").is_some()),
        ..entry(e, Some("org.apache.maven.plugins"))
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
        s.plugins = ps.children_named("plugin").map(plugin).collect();
    }
    if let Some(ps) = e.path(&["build", "pluginManagement", "plugins"]) {
        s.plugin_managed = ps.children_named("plugin").map(plugin).collect();
    }
    s.tools = build_classpath(e)
        .into_iter()
        .map(|(d, of)| Entry {
            tool: Some(of),
            ..entry(d, None)
        })
        .collect();
    if let Some(ps) = e.path(&["reporting", "plugins"]) {
        s.tools.extend(
            ps.children_named("plugin")
                .map(|p| entry(p, Some("org.apache.maven.plugins"))),
        );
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
        packaging: root.text_of("packaging").map(str::to_string),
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
            sec.activation = pr.child("activation").is_some_and(can_be_active);
            p.profiles.push((id, pr.line, sec));
        }
    }
    p.auto = Auto::of(&p);
    Some(p)
}

/// `.mvn/maven.config`: what it adds to every command line of a build.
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
    /// Names that can have another value than `props` says: Maven before 3.9
    /// reads a line with a space in another way.
    pub maybe: BTreeSet<String>,
    /// The profiles that `-P` makes active.
    pub profiles: BTreeSet<String>,
    /// It names a settings file, which can give any property a value.
    pub settings: bool,
    /// The POM that `-f` names in the place of `pom.xml`, with the line.
    pub file: Option<(String, u32)>,
    /// By name: the place in `props` of the one that counts.
    last: HashMap<String, usize>,
}

/// What stands for a settings file in a reason.
pub(crate) const SETTINGS: &str = "the settings file of .mvn/maven.config";
/// What stands for a value of the file itself.
pub(crate) const CONFIG: &str = ".mvn/maven.config";

/// Most options of one `.mvn/maven.config` that are read. With more, no
/// property is certain.
const MAX_OPTIONS: usize = 512;

/// Most of these files, one above the other, that are looked at for a POM.
/// With more, no property is certain.
const MAX_NEAR: usize = 8;

impl MavenConfig {
    /// The value and the line of the property `name`.
    pub(crate) fn value(&self, name: &str) -> Option<(&str, u32)> {
        let (_, v, line) = self.props.get(*self.last.get(name)?)?;
        Some((v, *line))
    }

    /// Fill `last`, when `props` is whole.
    fn index(mut self) -> Self {
        let names = self.props.iter().enumerate();
        self.last = names.map(|(i, p)| (p.0.clone(), i)).collect();
        self
    }

    /// Read the options `args`, each with its line. Those that change no
    /// value are left out.
    fn read(&mut self, args: &[(String, u32)]) {
        // `-Dx`, `-D x` with the value as the next argument, `--define=x`.
        let value = |k: usize, short: &str, long: &str| -> Option<(String, bool)> {
            let arg = args.get(k)?.0.as_str();
            if arg == short || arg == long {
                return args.get(k + 1).map(|a| (a.0.clone(), true));
            }
            let long = arg.strip_prefix(long).and_then(|r| r.strip_prefix('='));
            let short = || {
                let rest = arg.strip_prefix(short).filter(|_| !arg.starts_with("--"))?;
                Some(rest.strip_prefix('=').unwrap_or(rest))
            };
            long.or_else(short).map(|v| (v.to_string(), false))
        };
        let mut k = 0usize;
        while let Some((arg, line)) = args.get(k) {
            let mut used = false;
            if let Some((v, next)) = value(k, "-D", "--define") {
                used = next;
                let (name, v) = v.split_once('=').unwrap_or((&v, "true"));
                if !name.trim().is_empty() {
                    self.props
                        .push((name.trim().to_string(), v.to_string(), *line));
                }
            } else if let Some((v, next)) = value(k, "-P", "--activate-profiles") {
                used = next;
                for id in v.split(',').map(str::trim) {
                    let off = id.starts_with(['!', '-']);
                    let id = id.trim_start_matches(['+', '?']);
                    if !off && !id.is_empty() {
                        self.profiles.insert(id.to_string());
                    }
                }
            } else if value(k, "-gs", "--global-settings").is_some()
                || value(k, "-s", "--settings").is_some()
            {
                self.settings = true;
            } else if !["-fae", "-ff", "-fn"].contains(&arg.as_str())
                && let Some((v, next)) = value(k, "-f", "--file")
            {
                used = next;
                self.file = Some((v.trim().to_string(), *line));
            }
            k += 1 + usize::from(used);
        }
    }
}

/// Parse `.mvn/maven.config`. Maven 3.9 takes each line as one argument, and
/// an older one each word: where the two differ, the value is not certain.
pub fn parse_maven_config(path: &str, blob_oid: &str, text: &str) -> MavenConfig {
    let dir = dirname(dirname(path)).to_string();
    let empty = || MavenConfig {
        dir: dir.clone(),
        path: path.to_string(),
        blob_oid: blob_oid.to_string(),
        ..MavenConfig::default()
    };
    let unquote = |s: &str| -> String {
        let inner = s.strip_prefix('"').and_then(|s| s.strip_suffix('"'));
        inner.unwrap_or(s).to_string()
    };
    let mut lines: Vec<(String, u32)> = Vec::new();
    let mut words: Vec<(String, u32)> = Vec::new();
    for (line, l) in java_lines(text) {
        if l.is_empty() || l.starts_with('#') {
            continue;
        }
        if words.len() >= MAX_OPTIONS {
            break;
        }
        lines.push((unquote(l), line));
        words.extend(l.split_whitespace().map(|w| (unquote(w), line)));
    }
    let long = words.len() > MAX_OPTIONS;
    words.truncate(MAX_OPTIONS);
    let (mut out, mut old) = (empty(), empty());
    out.read(&lines);
    old.read(&words);
    let last = |c: &MavenConfig| -> HashMap<String, String> {
        let of = c.props.iter();
        of.map(|(k, v, _)| (k.clone(), v.clone())).collect()
    };
    let (new, before) = (last(&out), last(&old));
    let names = new.keys().chain(before.keys());
    let differ = names.filter(|k| new.get(*k) != before.get(*k)).cloned();
    out.maybe = differ.collect();
    for p in &old.props {
        if !new.contains_key(&p.0) {
            out.props.push(p.clone());
        }
    }
    // What is behind the cap can set anything.
    out.settings |= old.settings || long || java_lines(text).count() > MAX_OPTIONS;
    out.profiles.append(&mut old.profiles);
    out.file = out.file.or(old.file);
    out.index()
}

/// Every `.mvn/maven.config` of a snapshot, by its folder, and the folders
/// that have a POM.
#[derive(Default)]
pub(crate) struct Configs<'c> {
    by_dir: HashMap<&'c str, &'c MavenConfig>,
    poms: HashSet<&'c str>,
}

impl<'c> Configs<'c> {
    /// `poms`: the path of each POM.
    pub(crate) fn new(all: &'c [MavenConfig], poms: impl Iterator<Item = &'c str>) -> Self {
        Configs {
            by_dir: all.iter().map(|c| (c.dir.as_str(), c)).collect(),
            poms: poms.map(dirname).collect(),
        }
    }

    /// The folder of the file that is nearest to the POM at `path`.
    pub(crate) fn nearest(&self, path: &str) -> Option<&'c str> {
        let mut ups = crate::parser::ups(dirname(path));
        ups.find_map(|d| self.by_dir.get(d).map(|c| c.dir.as_str()))
    }

    /// The options that count for the POMs whose nearest file is that of
    /// `dir`. A build that starts further up takes others, so what these say
    /// is not certain then.
    pub(crate) fn of(&self, dir: &str) -> MavenConfig {
        let ups = crate::parser::ups(dir);
        let mut near = ups.filter_map(|d| self.by_dir.get(d).copied());
        let all: Vec<&MavenConfig> = near.by_ref().take(MAX_NEAR).collect();
        let more = near.next().is_some();
        let near = all;
        let Some(mut out) = near.first().map(|c| (*c).clone()) else {
            return MavenConfig::default();
        };
        let above = crate::parser::ups(dir).skip(1);
        if near.len() == 1 && !above.into_iter().any(|u| self.poms.contains(u)) {
            return out;
        }
        for c in &near {
            out.maybe.extend(c.props.iter().map(|p| p.0.clone()));
            out.maybe.extend(c.maybe.iter().cloned());
            out.profiles.extend(c.profiles.iter().cloned());
            out.settings |= c.settings || more;
        }
        let have: HashSet<String> = out.props.iter().map(|p| p.0.clone()).collect();
        for c in near.iter().skip(1) {
            let more = c.props.iter().filter(|p| !have.contains(&p.0));
            out.props.extend(more.cloned());
        }
        out.index()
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
    /// For each POM what these say for it: an index into `applied`.
    config_at: HashMap<String, usize>,
    applied: Vec<MavenConfig>,
    /// Bytes of its different POMs.
    text: usize,
}

/// Most rows (facts, candidates and hops) that the managed facts of a snapshot may
/// have, when its different POMs have `bytes`. Every module has a fact for each
/// entry of its parents, so the rows grow with the product of the two, and a text of
/// less than a megabyte could fill a graph of many gigabytes.
pub fn managed_rows(bytes: usize, limits: &Limits) -> usize {
    let by_text = bytes.saturating_mul(MANAGED_ROWS_PER_BYTE);
    by_text.max(MANAGED_ROWS).min(limits.max_managed_rows)
}

/// What is left of [`managed_rows`] while the modules of a snapshot are resolved.
struct Room {
    /// For what the snapshot's own POMs manage.
    own: usize,
    /// For what comes from other repositories. The caller may not see these, so
    /// they never take the room of the others.
    others: usize,
}

/// The rows of a managed fact that are the snapshot's own, and the others.
#[derive(Clone, Copy)]
struct Rows {
    own: usize,
    others: usize,
}

impl Room {
    /// Take the room for the managed facts of one module. Those with a part that
    /// there is no room for are left out, all of them: the answer says for which of
    /// the two that is so.
    fn take(&mut self, all: &[Rows]) -> (bool, bool) {
        let own: usize = all.iter().map(|r| r.own).sum();
        let no_own = own > self.own;
        let left = all.iter().filter(|r| !no_own || r.own == 0);
        let others: usize = left.map(|r| r.others).sum();
        let no_others = others > self.others;
        if !no_own {
            self.own -= own;
        }
        if !no_others {
            self.others -= others;
        }
        (no_own, no_others)
    }
}

/// Whether `name` is what a POM says of itself and has a value for, by the
/// long name. No property and no option of that name counts.
pub(crate) fn is_built_in(name: &str, has_parent: bool) -> bool {
    let of = name.strip_prefix("project.").or(name.strip_prefix("pom."));
    of.is_some_and(|r| {
        ["groupId", "artifactId", "version", "packaging"].contains(&r)
            || has_parent && ["parent.groupId", "parent.artifactId", "parent.version"].contains(&r)
    })
}

/// Whether Maven can take `name` from another part of the POM than its
/// properties, or set it itself: then a property of that name need not count.
/// Those of [`is_built_in`] are among them.
pub(crate) fn is_of_the_model(name: &str) -> bool {
    const PARTS: &[&str] = &[
        "groupId",
        "artifactId",
        "version",
        "packaging",
        "parent",
        "modelVersion",
        "id",
        "name",
        "description",
        "url",
        "inceptionYear",
        "organization",
        "licenses",
        "developers",
        "contributors",
        "mailingLists",
        "prerequisites",
        "modules",
        "scm",
        "issueManagement",
        "ciManagement",
        "distributionManagement",
        "properties",
        "dependencyManagement",
        "dependencies",
        "repositories",
        "pluginRepositories",
        "build",
        "reports",
        "reporting",
        "profiles",
        "childProjectUrlInheritAppendPath",
        "modelEncoding",
        "pomFile",
        "projectDirectory",
        "class",
        "basedir",
        "baseUri",
    ];
    if ["basedir", "baseUri", "maven.build.timestamp", "packaging"].contains(&name) {
        return true;
    }
    let of = name.strip_prefix("project.").or(name.strip_prefix("pom."));
    of.is_some_and(|r| PARTS.contains(&r.split(['.', '[', '(']).next().unwrap_or(r)))
}

/// What stands for that in a reason.
pub(crate) const MODEL: &str = "the POM itself";

/// Whether the facts pass wants `path` (a POM or `.mvn/maven.config`).
pub fn wants(path: &str) -> bool {
    basename(path) == "pom.xml" || is_config(path)
}

/// Whether `path` is a file with options for every Maven build of its folder.
pub(crate) fn is_config(path: &str) -> bool {
    path == ".mvn/maven.config" || path.ends_with("/.mvn/maven.config")
}

impl MavenSnapshot {
    /// Read every POM and `.mvn/maven.config` of `files`.
    pub fn from_files(snapshot: &SnapshotId, files: &[SourceFile], limits: &Limits) -> Self {
        let mut s = MavenSnapshot {
            snapshot: snapshot.clone(),
            poms: Vec::new(),
            configs: Vec::new(),
            config_at: HashMap::new(),
            applied: Vec::new(),
            text: 0,
        };
        let mut seen: HashSet<&str> = HashSet::new();
        for f in files {
            let Ok(text) = std::str::from_utf8(&f.bytes) else {
                continue;
            };
            if basename(&f.path) == "pom.xml" {
                if let Some(p) = parse_pom(&f.path, &f.blob_oid, text, limits) {
                    s.poms.push(p);
                    if seen.insert(&f.blob_oid) {
                        s.text += f.bytes.len();
                    }
                }
            } else if wants(&f.path) && !s.configs.iter().any(|c| c.path == f.path) {
                s.configs
                    .push(parse_maven_config(&f.path, &f.blob_oid, text));
            }
        }
        s.poms.sort_by(|a, b| a.path.cmp(&b.path));
        s.configs.sort_by(|a, b| a.path.cmp(&b.path));
        s.apply_configs();
        s
    }

    /// Fill `config_at`, and count the profiles that `-P` makes active as
    /// those that can be.
    fn apply_configs(&mut self) {
        if self.configs.is_empty() {
            return;
        }
        let paths: Vec<String> = self.poms.iter().map(|p| p.path.clone()).collect();
        let configs = Configs::new(&self.configs, paths.iter().map(String::as_str));
        // By the folder of the file.
        let mut same: HashMap<&str, usize> = HashMap::new();
        for p in &mut self.poms {
            let Some(dir) = configs.nearest(&p.path) else {
                continue;
            };
            let at = *same.entry(dir).or_insert_with(|| {
                self.applied.push(configs.of(dir));
                self.applied.len() - 1
            });
            self.config_at.insert(p.path.clone(), at);
            let Some(c) = self.applied.get(at) else {
                continue;
            };
            let mut more = false;
            for (id, _, section) in &mut p.profiles {
                if c.profiles.contains(id) && !section.activation {
                    section.activation = true;
                    more = true;
                }
            }
            if more {
                p.auto = Auto::of(p);
            }
        }
    }

    /// What `.mvn/maven.config` says for the POM at `path`.
    fn config_for(&self, path: &str) -> Option<&MavenConfig> {
        self.applied.get(*self.config_at.get(path)?)
    }

    /// The properties of [`MavenSnapshot::config_for`] that are certain.
    fn user_props(&self, path: &str) -> impl Iterator<Item = (&str, &str)> {
        let c = self.config_for(path);
        c.into_iter().flat_map(|c| {
            let known = c.props.iter().filter(|p| !c.maybe.contains(&p.0));
            known.map(|(k, v, _)| (k.as_str(), v.as_str()))
        })
    }
}

/// Whether the version `want` of a reference to a parent is the version `has`
/// of a POM, with the properties that `of` gives them. One with a property
/// that is not known is only the same when both are written alike.
pub(crate) fn is_same_version(want: &str, has: &str, of: impl Fn(&str) -> String) -> bool {
    if want.trim() == has.trim() {
        return true;
    }
    let (want, has) = (of(want), of(has));
    if want.starts_with(['[', '(']) {
        let range = parse_range(Ecosystem::Maven, &want);
        let version = Version::parse(Ecosystem::Maven, &has);
        // What cannot be told is not the same version.
        return range
            .zip(version)
            .is_some_and(|(r, v)| r.admits(&v) == Some(true));
    }
    want == has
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
                    if self.raw_ga(q) == Some((pr.group.clone(), pr.artifact.clone()))
                        && self.is_version(s, q, pr)
                    {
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
                *i != r.1
                    && self.raw_ga(q) == Some((pr.group.clone(), pr.artifact.clone()))
                    && self.is_version(s, q, pr)
            })
            .map(|(i, _)| i)
            .collect();
        match hits.as_slice() {
            [one] => Some((r.0, *one)),
            _ => None,
        }
    }

    /// Whether `q` has the version that the reference `pr` names, as far as
    /// both say it: Maven looks for another version elsewhere.
    fn is_version(&self, s: &MavenSnapshot, q: &Pom, pr: &Parent) -> bool {
        let mut props: HashMap<&str, &str> = q
            .main
            .properties
            .iter()
            .map(|(k, v, _)| (k.as_str(), v.as_str()))
            .collect();
        props.extend(s.user_props(&q.path));
        let of = |v: &str| {
            let known = simple_interp(v, &props, self.limits.max_indirection);
            known.unwrap_or_else(|| v.trim().to_string())
        };
        match (pr.version.as_deref(), q.version_or_parent()) {
            (Some(want), Some(has)) => is_same_version(want, has, of),
            _ => true,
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
        props.extend(s.user_props(&p.path));
        let (g, a) = self.raw_ga(p)?;
        let v = p
            .version_or_parent()
            .and_then(|v| simple_interp(v, &props, self.limits.max_indirection));
        Some((g, a, v))
    }

    /// The first POM of the snapshot `si` that is `g:a` at exactly `v`.
    fn local_pom(&self, si: usize, g: &str, a: &str, v: &str) -> Option<PomRef> {
        let all = self.by_ga.get(&(g.to_string(), a.to_string()))?;
        // They are in the order of the snapshots.
        let from = all.partition_point(|(s, _, _)| *s < si);
        let mut own = all.iter().skip(from).take_while(|(s, _, _)| *s == si);
        let found = own.find(|(_, _, has)| {
            crate::work::step(1);
            has.as_deref() == Some(v)
        });
        found.map(|(s, p, _)| (*s, *p))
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
        self.modules_of(si).collect()
    }

    /// The same, one after the other: all of them can be more than the memory
    /// holds. The managed facts are those there is room for ([`managed_rows`]).
    pub fn modules_of(&self, si: usize) -> impl Iterator<Item = ModuleFacts> + '_ {
        let (n, text) = self.snap(si).map_or((0, 0), |s| (s.poms.len(), s.text));
        let rows = managed_rows(text, &self.limits);
        let mut room = Room {
            own: rows,
            others: rows,
        };
        (0..n).filter_map(move |pi| self.resolve_within((si, pi), &mut room))
    }

    /// Facts of one POM.
    pub fn resolve_module(&self, r: PomRef) -> Option<ModuleFacts> {
        let mut room = Room {
            own: usize::MAX,
            others: usize::MAX,
        };
        self.resolve_within(r, &mut room)
    }

    /// The same with the managed facts that there is `room` for.
    fn resolve_within(&self, r: PomRef, room: &mut Room) -> Option<ModuleFacts> {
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
        let none = (Vec::new(), Vec::new(), None);
        b.expand(0, r, None, none, 0, &mut Vec::new());
        Some(b.facts(room))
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
    /// Why it need not count: a profile imports it or another version of it.
    gate: Option<String>,
}

/// Managed (and plugin-managed) candidates by (namespace, name, management
/// variant, condition).
type ManagedCands = BTreeMap<ManagedKey, (Scope, Vec<Candidate>)>;
type ManagedKey = (bool, String, String, Option<String>);

/// An entry whose name is not known.
struct Vague {
    /// The parts of the name that are known.
    group: Option<String>,
    artifact: Option<String>,
    /// It is of the module or a parent, and not of a BOM.
    module: bool,
}

/// Most entries with a name that is not known that are compared with the
/// others. With more, no other is certain.
const MAX_VAGUE: usize = 32;

/// The name of an entry, and its type and classifier.
type Named = (String, String);

/// The entries of one name in the POMs of a chain, which are added the
/// nearest first. Maven merges the entries of a parent and a child as they
/// are written, so both are left. Of two dependencies Maven 3 then takes the
/// higher version and Maven 4 the last one, which is that of the parent.
#[derive(Default)]
struct Twice {
    seen: HashMap<Named, Written>,
    /// As they are written: what a nearer POM has replaces the same further
    /// up.
    settled: HashSet<Named>,
    /// Those of the POM that is read now.
    own: Vec<Named>,
}

/// The entries of one name.
struct Written {
    /// How the first one is written, and its version.
    name: Named,
    version: Option<String>,
    /// Another one is written in another way.
    names: bool,
    /// Another one has another version.
    versions: bool,
    /// The first link up to which both are so.
    upto: Option<usize>,
}

impl Twice {
    /// `link`: where the entry is. `gated`: it is in a profile that can be
    /// active.
    fn add(&mut self, name: Named, e: &Entry, link: usize, gated: bool) {
        let raw = e.key();
        if self.settled.contains(&raw) {
            return;
        }
        let of = self.seen.entry(name);
        let of = of.or_insert_with(|| Written {
            name: raw.clone(),
            version: e.version.clone(),
            names: false,
            versions: false,
            upto: None,
        });
        of.names |= of.name != raw;
        of.versions |= of.version != e.version;
        if of.names && of.versions {
            of.upto.get_or_insert(link);
        }
        if !gated {
            self.own.push(raw);
        }
    }

    fn end_of_pom(&mut self) {
        self.settled.extend(self.own.drain(..));
    }

    /// The names that are written in two ways, with other versions, and the
    /// link up to which that is so.
    fn clashes(self) -> HashMap<Named, usize> {
        let all = self.seen.into_iter();
        all.filter_map(|(name, x)| Some((name, x.upto?))).collect()
    }
}

/// What the rest of a chain can make of its entries: see [`Builder::above`].
#[derive(Default)]
struct Clashes<'p> {
    /// The names that are written in two ways, with other versions, and the
    /// link up to which that is so.
    names: HashMap<Named, usize>,
    /// Dependencies whose name is not known, and the link of each: one can
    /// be for the same package. [`MAX_VAGUE`] and one more at most.
    nameless: Vec<(&'p Entry, usize)>,
}

/// What stands above one entry and can give it another version.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
struct Above {
    /// It is so whoever asks.
    twice: bool,
    /// See [`Candidate::unless`].
    unless: Vec<(u32, u32)>,
    /// The parents of other repositories, which can write its name in another
    /// way.
    needs: Vec<(u32, u32)>,
    /// The parent that is not here and can do so.
    unknown: Option<u32>,
}

/// The entries `of` the POM `p` and of its profiles that can be active, and
/// whether each is of a profile.
fn with_profiles<'p>(
    p: &'p Pom,
    of: impl Fn(&'p Section) -> &'p [Entry] + Copy + 'p,
) -> impl Iterator<Item = (&'p Entry, bool)> {
    let more = p.profiles.iter().filter(|(_, _, s)| s.activation);
    let more = more.flat_map(move |(_, _, s)| of(s).iter().map(|e| (e, true)));
    of(&p.main).iter().map(|e| (e, false)).chain(more)
}

/// The version that every place gives a plugin, the nearest first, as it is
/// written, and the first link that has another one.
#[derive(Default)]
struct Agreed<'p>(HashMap<String, (&'p str, Option<usize>)>);

impl<'p> Agreed<'p> {
    fn add(&mut self, name: &str, e: &'p Entry, link: usize) {
        let Some(v) = e.version.as_deref() else {
            return;
        };
        match self.0.get_mut(name) {
            Some((first, other)) if *first != v => *other = other.or(Some(link)),
            Some(_) => {}
            None => {
                self.0.insert(name.to_string(), (v, None));
            }
        }
    }
}

/// One entry of a plugin: the link, whether it is in a `<pluginManagement>`,
/// and its name and version as they are written.
#[derive(PartialEq, Eq)]
struct Gives {
    link: usize,
    managed: bool,
    name: Named,
    version: Option<String>,
}

/// The first link up to which another entry than `e`, which a parent has in its
/// `<plugins>` at the link `d`, can give the plugin its version, when not all of
/// `of` say the same. A `<plugins>` further up does it for an `e` without a
/// version, and one that writes the name in another way for each `e`: both
/// stand above every `<pluginManagement>`.
fn other_plugin(of: &[Gives], e: &Entry, d: usize) -> Option<usize> {
    crate::work::step(of.len());
    let name = e.key();
    let bare = e.version.is_none();
    let mut others = of.iter().filter(|g| !g.managed);
    let first = others.find(|g| g.name != name || (bare && g.link >= d && g.version.is_some()))?;
    let mut all = of.iter().filter(|g| g.version.is_some());
    let version = match bare {
        true => &all.clone().next()?.version,
        false => &e.version,
    };
    let other = all.find(|g| g.version != *version)?;
    Some(first.link.max(other.link))
}

/// Whether a property is in what names `e`.
fn is_computed(e: &Entry) -> bool {
    let of = [&e.group, &e.artifact, &e.kind, &e.classifier];
    let plugin = e.tool.as_ref().and_then(|t| t.plugin.as_ref());
    let of_plugin = plugin.is_some_and(|(g, a)| g.contains("${") || a.contains("${"));
    let mut of = of.into_iter().flatten();
    of.any(|s| s.contains("${")) || of_plugin
}

/// By link, list and place in it: a plugin of a parent that the children need
/// not have, and why. `None`: they have none.
type Kept = HashMap<(usize, At, usize), Option<String>>;

/// The publishers that the unit itself is read from.
fn owners(unit: &Unit) -> Vec<(u32, u32)> {
    let mut own = unit.under.clone();
    own.extend(unit.tag);
    own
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
    inputs: BTreeSet<(String, String, String, String)>,
}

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
    /// The profile of a POM that was looked at which can give another value.
    dependent: Option<String>,
    capped: bool,
}

impl Interped {
    /// Whether the value is known, from what the publishers `own` have and
    /// what every principal sees.
    fn is_known(&self, own: &[(u32, u32)]) -> bool {
        self.missing.is_empty()
            && !self.capped
            // What a profile can change is not known either.
            && self.dependent.is_none()
            && xml::entity_at(&self.value).is_none()
            && self.consulted.iter().all(|t| own.contains(t))
    }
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
    /// `at`: the unit's `under`, `import_hops` and `gate`. Whether all of it
    /// was read, as far as every principal sees it: what is not can manage
    /// what a later import does.
    fn expand(
        &mut self,
        start_seq: u32,
        start: PomRef,
        tag: Option<(u32, u32)>,
        at: (Vec<(u32, u32)>, Vec<Hop>, Option<String>),
        depth: usize,
        ancestry: &mut Vec<PomRef>,
    ) -> bool {
        let (under, import_hops, gate) = at;
        if depth > self.c.limits.max_indirection {
            self.reasons.insert("bom_depth_cap".into());
            return false;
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
            gate: gate.clone(),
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
            Option<String>,
            // It stands for two, of which it is not known which one counts.
            bool,
        );
        let mut descs: Vec<Desc> = Vec::new();
        // Whether an entry of link `d` is an import, also when its scope is a
        // property.
        let imports = |e: &Entry, path: &ChainPath, d: usize| {
            let scope = e.scope.as_deref().filter(|_| e.is_bom());
            scope.is_some_and(|s| self.interp(s, path, d, start, &[]).value.trim() == "import")
        };
        for path in &paths {
            // The import `e` in place `k` of link `d`; `id`: of that profile.
            let read = |g: &str,
                        a: &str,
                        (d, link, k): (usize, &Link, usize),
                        e: &Entry,
                        id: Option<&String>,
                        here: &BTreeSet<(u32, u32)>|
             -> Option<Desc> {
                let cite = self.cite(link.pom, Some(e.line))?;
                let of = |s: &Option<String>| {
                    let s = s.as_deref();
                    s.map(|s| self.interp(s, path, d, start, &[]))
                        .unwrap_or_default()
                };
                let (si, vi) = (of(&e.scope), of(&e.version));
                let gi = self.interp(g, path, d, start, &[]);
                let ai = self.interp(a, path, d, start, &[]);
                if gi.blocked.is_some() || ai.blocked.is_some() || vi.blocked.is_some() {
                    // The chain's unknown parent blocks before any import.
                    return None;
                }
                let mut need = here.clone();
                let mut part = None;
                for x in [&si, &gi, &ai, &vi] {
                    need.extend(x.consulted.iter().copied());
                    part = part.or(x.dependent.iter().next());
                }
                let by = id.or(part).map(|id| by_profile(id));
                let need: Vec<(u32, u32)> = need.into_iter().collect();
                Some((
                    d, link.seq, k, gi.value, ai.value, vi.value, need, cite, link.pom, by, false,
                ))
            };
            // Inheritance merges dependencyManagement by key
            // (`g:a:type:classifier`) as it is written, before properties
            // are filled in and imports are processed: an entry of the
            // nearest link discards farther ones. Paths share their
            // prefixes, so a link's nearer links are the same on every path
            // that holds it.
            let mut nearer: HashSet<String> = HashSet::new();
            let mut in_profiles: HashMap<String, Vec<&Entry>> = HashMap::new();
            // The place of each import that counts, by its key.
            let mut placed: HashMap<String, (usize, usize)> = HashMap::new();
            let mut gated: HashMap<String, Vec<String>> = HashMap::new();
            for (d, link) in path.links.iter().enumerate() {
                let Some(p) = self.c.pom(link.pom) else {
                    continue;
                };
                // Implied by the importing link being active.
                let here: BTreeSet<(u32, u32)> =
                    under.iter().copied().chain(tag).chain(link.tag).collect();
                for e in p.profiles.iter().flat_map(|(_, _, s)| &s.managed) {
                    in_profiles.entry(e.key_as_written()).or_default().push(e);
                }
                let mut all: BTreeMap<String, Vec<(usize, &Entry)>> = BTreeMap::new();
                for (k, e) in p.main.managed.iter().enumerate() {
                    crate::work::step(1);
                    all.entry(e.key_as_written()).or_default().push((k, e));
                }
                all.retain(|key, _| nearer.insert(key.clone()));
                for (key, of) in all {
                    if !of.iter().any(|(_, e)| imports(e, path, d)) {
                        continue;
                    }
                    let (kept, open) = self.imports_kept(path, d, of);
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
                                None,
                                true,
                            ));
                        }
                        if !imports(e, path, d) {
                            continue;
                        }
                        descs.extend(read(g, a, (d, link, k), e, None, &here));
                        placed.insert(key.clone(), (d, k));
                    }
                }
                // What a profile imports that can be active comes behind the
                // imports of its POM, or in the place of the one that it
                // replaces. One of each of two versions is enough.
                let more = p.profiles.iter().filter(|(_, _, s)| s.activation);
                let more = more.flat_map(|(id, _, s)| s.managed.iter().map(move |e| (id, e)));
                for (n, (id, e)) in more.enumerate() {
                    crate::work::step(1);
                    let (Some(g), Some(a)) = (&e.group, &e.artifact) else {
                        continue;
                    };
                    if !imports(e, path, d) {
                        continue;
                    }
                    let k = p.main.managed.len() + n;
                    let Some(mut x) = read(g, a, (d, link, k), e, Some(id), &here) else {
                        continue;
                    };
                    let key = e.key_as_written();
                    let place = placed.get(&key).copied();
                    let versions = gated.entry(key).or_default();
                    if versions.len() >= 2 || versions.contains(&x.5) {
                        continue;
                    }
                    match place {
                        // One nearer replaces it.
                        Some((at, _)) if at < d => continue,
                        Some((_, k)) => x.2 = k,
                        None => {}
                    }
                    versions.push(x.5.clone());
                    descs.push(x);
                }
            }
        }
        // What stands for two comes before them.
        descs.sort_by_key(|x| (x.0, x.1, x.2, !x.10));
        type Seen = (u32, usize, Vec<(u32, u32)>, String, String, String, bool);
        let mut seen: HashSet<Seen> = HashSet::new();
        // Owners whose budget ran out in this unit: one sentinel each (it
        // blocks, so later imports of that owner are shadowed anyway).
        let mut spent: HashSet<Option<(u32, u32)>> = HashSet::new();
        let local = |p: &ChainPath| p.links.iter().all(|l| l.tag.is_none());
        let mut whole = !paths.iter().any(|p| local(p) && p.end == End::Capped);
        for (_, lseq, k, g, a, v, bunder, cite, importer, by, twice) in descs {
            let cut = || (!whole).then(|| "not_read_in_full".to_string());
            let by = gate.clone().or(by).or_else(cut);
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
            let local = self.c.local_pom(importer.0, &g, &a, &v);
            let notes = |p: Option<&Pom>| -> Vec<String> {
                if p.is_some_and(Pom::has_profile_content) {
                    vec![format!("profiles_ignored {g}:{a}:{v}")]
                } else {
                    Vec::new()
                }
            };
            if let Some(lr) = local {
                if ancestry.contains(&lr) {
                    self.reasons.insert("bom_cycle".into());
                    whole = false;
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
                whole &= self.expand(seq, lr, None, (bunder, hops, by), depth + 1, ancestry);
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
                    self.reasons.insert("bom_cycle".into());
                    continue;
                }
                self.note_input(pr);
                let mut u2 = bunder.clone();
                u2.push((seq, t));
                let mut h2 = hops.clone();
                if let Some(c) = self.cite(pr, self.c.pom(pr).map(|p| p.line)) {
                    h2.push(Hop::new("bom", c));
                }
                let at = (u2, h2, by.clone());
                self.expand(seq, pr, Some((seq, t)), at, depth + 1, ancestry);
            }
        }
        ancestry.pop();
        whole
    }

    /// Which of the entries `of` with one key in link `d` count, each with the
    /// place it takes, as Maven merges them. Any management in a parent leaves
    /// the last, in the place of the first; with none the first counts for a
    /// child, and all do in the POM that the unit starts at. `true`: it is not
    /// known which, and all are kept.
    fn imports_kept<'e>(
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
            if done.len() + todo.len() >= MAX_WORLDS {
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
                self.reasons.insert("parent_depth_cap".into());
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
                    self.reasons.insert("parent_cycle".into());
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
                    .map(|s| s.user_props(&p.path).collect())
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
                    self.reasons.insert("parent_cycle".into());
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
                    Some(v) => {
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

    fn lookup(
        &self,
        name: &str,
        path: &ChainPath,
        cfg: Option<&MavenConfig>,
        unit_start: PomRef,
        extra: &[(String, String, u32)],
        out: &mut Interped,
    ) -> Option<String> {
        let start_snap = self.c.snap(unit_start.0)?;
        // User properties (`-D` in maven.config) beat the model, but not what
        // a POM says of itself.
        let me = self.c.pom(unit_start)?;
        let built_in = is_built_in(name, me.parent.is_some());
        let own = built_in || is_of_the_model(name);
        if let Some(c) = cfg.filter(|_| !own) {
            let settings = c.settings.then_some(SETTINGS);
            let other = c.maybe.contains(name).then_some(CONFIG).or(settings);
            if out.dependent.is_none() {
                out.dependent = other.map(str::to_string);
            }
            if let Some((v, line)) = c.value(name) {
                out.hops.push(Hop::noted(
                    "property",
                    Cite::new(&start_snap.snapshot, &c.path, Some(line), &c.blob_oid),
                    format!("{name}={v}"),
                ));
                return Some(v.to_string());
            }
        }
        // What the unit's start POM says of itself, by the long name.
        let long = name.strip_prefix("project.").or(name.strip_prefix("pom."));
        if let Some((v, line)) = long.and_then(|n| me.own(n)) {
            out.hops.push(Hop::noted(
                "property",
                Cite::new(&start_snap.snapshot, &me.path, Some(line), &me.blob_oid),
                format!("{name}={v}"),
            ));
            return Some(v);
        }
        // Another part of it, which is not read, stands above a property.
        if out.dependent.is_none() && is_of_the_model(name) {
            out.dependent = Some(MODEL.to_string());
        }
        // Profile properties of the module.
        if let Some((_, v, line)) = extra.iter().rev().find(|(k, _, _)| k == name) {
            out.hops.push(Hop::noted(
                "property",
                Cite::new(&start_snap.snapshot, &me.path, Some(*line), &me.blob_oid),
                format!("{name}={v}"),
            ));
            // Another profile can be active too.
            if out.dependent.is_none() {
                out.dependent = me.auto.property(name, v).map(str::to_string);
            }
            return Some(v.clone());
        }
        // The chain, child first.
        for link in &path.links {
            if let Some(t) = link.tag {
                out.consulted.insert(t);
            }
            let Some(p) = self.c.pom(link.pom) else {
                continue;
            };
            let own = p.main.properties.iter().rev().find(|(k, _, _)| k == name);
            // A profile of this POM stands above the value that it has.
            let value = own.map_or("", |(_, v, _)| v.as_str());
            if out.dependent.is_none()
                && let Some(id) = p.auto.property(name, value)
            {
                out.dependent = Some(id.to_string());
            }
            if let Some((_, v, line)) = own {
                if let Some(c) = self.cite(link.pom, Some(*line)) {
                    out.hops
                        .push(Hop::noted("property", c, format!("{name}={v}")));
                }
                return Some(v.clone());
            }
        }
        match path.end {
            End::Unknown(seq) => out.blocked = Some(seq),
            End::Capped => out.capped = true,
            // The short name is that of the POM, when no property has it.
            End::Root => {
                if let Some((v, line)) = me.own(name) {
                    out.hops.push(Hop::noted(
                        "property",
                        Cite::new(&start_snap.snapshot, &me.path, Some(line), &me.blob_oid),
                        format!("{name}={v}"),
                    ));
                    return Some(v);
                }
            }
        }
        None
    }

    /// What the POMs of `path` write in two ways in the lists that `of` gives.
    /// `deps`: these are dependencies.
    fn clashes<'s>(
        &'s self,
        unit: &Unit,
        path: &ChainPath,
        of: impl Fn(&'s Section) -> &'s [Entry] + Copy + 's,
        deps: bool,
    ) -> Clashes<'s> {
        let mut out = Clashes::default();
        let poms = || path.links.iter().map(|l| self.c.pom(l.pom));
        let any = |p: &'s Pom| {
            with_profiles(p, of).any(|(e, _)| {
                let (kind, class) = (e.kind.as_deref(), e.classifier.as_deref());
                is_computed(e) || has_other_spelling(kind, class, deps)
            })
        };
        if !poms().flatten().any(any) {
            return out;
        }
        // A profile of the module can give what is written elsewhere another
        // name, and then two entries are one.
        let module = path.links.first().and_then(|l| self.c.pom(l.pom));
        let profiles = module.map_or(&[][..], |p| &p.profiles);
        let texts = poms().flatten().flat_map(|p| with_profiles(p, of));
        let texts = texts.flat_map(|(e, _)| [&e.group, &e.artifact, &e.kind, &e.classifier]);
        let sections = poms().flatten().flat_map(|p| {
            let more = p.profiles.iter().map(|(_, _, s)| s);
            std::iter::once(&p.main).chain(more)
        });
        let defined = sections.flat_map(|s| s.properties.iter().map(|(k, v, _)| (&k[..], &v[..])));
        let named = properties_in(texts.flatten().map(String::as_str), defined);
        let gives = |s: &&'s Section| s.properties.iter().any(|(k, _, _)| named.contains(&k[..]));
        let given: Vec<&Section> = profiles.iter().map(|(_, _, s)| s).filter(gives).collect();
        let entries = poms().flatten().map(|p| with_profiles(p, of).count());
        let most = max_naming(entries.sum());
        let more = given.len() > most;
        let all = std::iter::once(None).chain(given.into_iter().map(Some));
        for profile in all.take(most + 1) {
            let written = self.written(unit, path, of, deps, profile, &mut out);
            // One that is not looked at can do it to each of them.
            if more {
                out.names
                    .extend(written.seen.keys().map(|k| (k.clone(), 0)));
            }
            for (name, upto) in written.clashes() {
                let at = out.names.entry(name).or_insert(upto);
                *at = upto.min(*at);
            }
        }
        out
    }

    /// The entries of [`Self::clashes`] with the properties of `profile`, one of
    /// the module.
    fn written<'s>(
        &'s self,
        unit: &Unit,
        path: &ChainPath,
        of: impl Fn(&'s Section) -> &'s [Entry] + Copy + 's,
        deps: bool,
        profile: Option<&'s Section>,
        out: &mut Clashes<'s>,
    ) -> Twice {
        let extra: &[Prop] = profile.map_or(&[], |s| &s.properties);
        let mut written = Twice::default();
        let mut own = owners(unit);
        for (d, link) in path.links.iter().enumerate() {
            own.extend(link.tag);
            let Some(p) = self.c.pom(link.pom) else {
                continue;
            };
            // Its own entries are among them when it can be active without `-P`.
            let more = profile.filter(|s| d == 0 && !s.activation);
            let more = more.into_iter().flat_map(of).map(|e| (e, true));
            for (e, gated) in with_profiles(p, of).chain(more) {
                crate::work::step(1);
                if self.scope_of(e, path, d, unit, extra, &own) == Scope::Import {
                    continue;
                }
                let kind = self.variant_of(e, path, d, unit, extra, &own);
                match (self.name_of(e, path, d, unit, extra, &own), kind) {
                    (Some((name, true)), Some(kind)) => {
                        let (first, second) = match deps {
                            true => kind.files(),
                            false => (kind.variant(), None),
                        };
                        for of in std::iter::once(first).chain(second) {
                            written.add((name.clone(), of), e, d, gated);
                        }
                    }
                    (Some(_), _)
                        if deps && profile.is_none() && out.nameless.len() <= MAX_VAGUE =>
                    {
                        out.nameless.push((e, d));
                    }
                    _ => {}
                }
            }
            written.end_of_pom();
        }
        written
    }

    /// The plugins of the parents in `path` that say `<inherited>false</inherited>`.
    /// With one goes what a parent further up writes alike, unless that has
    /// executions: these stay, and the plugin with them.
    fn kept(&self, path: &ChainPath) -> Kept {
        const LISTS: [At; 2] = [At::Plugin, At::PluginManaged];
        let list = |p: &'_ Pom, at: At| {
            match at {
                At::Plugin => p.main.plugins.iter(),
                _ => p.main.plugin_managed.iter(),
            }
            .map(move |e| (entry_key(at, e), e.is_kept(), e.executions))
            .collect::<Vec<_>>()
        };
        let mut out = Kept::new();
        let poms = || {
            let links = path.links.iter().enumerate().skip(1);
            links.filter_map(|(d, l)| Some((d, self.c.pom(l.pom)?)))
        };
        let any = |p: &Pom| {
            let mut all = p.main.plugins.iter().chain(&p.main.plugin_managed);
            crate::work::step(p.main.plugins.len() + p.main.plugin_managed.len());
            !p.auto.keeps.is_empty() || all.any(Entry::is_kept)
        };
        if !poms().any(|(_, p)| any(p)) {
            return out;
        }
        // The last link that has executions for a plugin.
        let mut runs: HashMap<EntryKey, usize> = HashMap::new();
        for (d, p) in poms() {
            let main = LISTS.into_iter().flat_map(|at| list(p, at));
            let main = main.filter(|(_, _, runs)| *runs).map(|(key, _, _)| key);
            for key in main.chain(p.auto.gives.keys().cloned()) {
                crate::work::step(1);
                runs.insert(key, d);
            }
        }
        // What stands above a link and is not here, or not for everyone.
        let closed = path.end == End::Root;
        let far = path.links.iter().rposition(|l| l.tag.is_some());
        let far = if closed { far.unwrap_or(0) } else { usize::MAX };
        // What a parent nearer to the module keeps.
        let mut over: HashMap<EntryKey, Option<String>> = HashMap::new();
        for (d, p) in poms() {
            let mut own: Vec<(EntryKey, Option<String>)> = Vec::new();
            for at in LISTS {
                for (nth, (key, is_kept, has_runs)) in list(p, at).into_iter().enumerate() {
                    crate::work::step(1);
                    if let Some(why) = over.get(&key) {
                        out.insert((d, at, nth), why.clone());
                        continue;
                    }
                    let why = match is_kept {
                        true => match p.auto.gives.get(&key) {
                            Some(id) => Some(by_profile(id)),
                            None if far > d || runs.get(&key).is_some_and(|r| *r > d) => {
                                Some(NOT_INHERITED.to_string())
                            }
                            None => None,
                        },
                        false => match p.auto.keeps.get(&key).filter(|_| !has_runs) {
                            Some(id) => Some(by_profile(id)),
                            None => continue,
                        },
                    };
                    out.insert((d, at, nth), why.clone());
                    own.push((key, why));
                }
            }
            let kept = p.auto.keeps.iter();
            let kept = kept.map(|(key, id)| (key.clone(), Some(by_profile(id))));
            for (key, why) in own.into_iter().chain(kept) {
                over.entry(key).or_insert(why);
            }
        }
        out
    }

    /// By name: how the module writes a build plugin, whether it is one of
    /// several ways or has no version, and the first link above the module
    /// that can give it another version: any that has one, for a plugin
    /// without a version here, and one that writes the name in another way.
    /// `twice`: see [`Self::plugins_twice`]; what the parents name in another
    /// way is added.
    fn plugins_of_parents(
        &self,
        unit: &Unit,
        path: &ChainPath,
        twice: &mut HashMap<String, usize>,
    ) -> HashMap<String, usize> {
        let mut here: HashMap<String, (String, Option<&str>, bool)> = HashMap::new();
        let mut agreed = Agreed::default();
        let mut out: HashMap<String, usize> = HashMap::new();
        let mut own = owners(unit);
        for (d, link) in path.links.iter().enumerate() {
            own.extend(link.tag);
            let Some(p) = self.c.pom(link.pom) else {
                continue;
            };
            if d == 0 {
                let profiles = p.profiles.iter().map(|(_, _, s)| (&s.properties[..], s));
                let none: &[Prop] = &[];
                for (extra, s) in profiles.chain([(none, &p.main)]) {
                    for e in &s.plugins {
                        crate::work::step(1);
                        if let Some((name, true)) = self.name_of(e, path, 0, unit, extra, &own) {
                            let version = e.version.as_deref();
                            let new = || (e.raw_name(), version, false);
                            agreed.add(&name, e, 0);
                            let first = here.entry(name).or_insert_with(new);
                            first.2 |=
                                first.0 != e.raw_name() || first.1 != version || version.is_none();
                        }
                    }
                }
                if here.is_empty() {
                    return out;
                }
                let profiles = p.profiles.iter().map(|(_, _, s)| (&s.properties[..], s));
                for (extra, s) in profiles.chain([(none, &p.main)]) {
                    for e in &s.plugin_managed {
                        crate::work::step(1);
                        if let Some((name, true)) = self.name_of(e, path, 0, unit, extra, &own) {
                            agreed.add(&name, e, 0);
                        }
                    }
                }
                continue;
            }
            for (e, _) in with_profiles(p, |s| &s.plugin_managed) {
                crate::work::step(1);
                if let Some((name, true)) = self.name_of(e, path, d, unit, &[], &own)
                    && here.contains_key(&name)
                {
                    agreed.add(&name, e, d);
                }
            }
            for (e, _) in with_profiles(p, |s| &s.plugins) {
                crate::work::step(1);
                if let Some((name, true)) = self.name_of(e, path, d, unit, &[], &own)
                    && let Some((raw, version, any)) = here.get(&name)
                {
                    let other = *raw != e.raw_name();
                    if other {
                        twice.entry(name.clone()).or_insert(d);
                    }
                    let theirs = e.version.as_deref();
                    if *version != theirs && (other || *any && theirs.is_some()) {
                        out.entry(name.clone()).or_insert(d);
                    }
                    agreed.add(&name, e, d);
                }
            }
        }
        // The same text has one value, wherever it stands: a plugin without a
        // version here has another one only where two of these differ. Both have
        // to be seen for that.
        out.retain(|name, link| {
            let bare = here
                .get(name)
                .is_some_and(|(_, version, _)| version.is_none());
            match agreed.0.get(name).filter(|_| bare) {
                Some((_, Some(other))) => *link = (*other).max(*link),
                Some((_, None)) => return false,
                None => {}
            }
            true
        });
        out
    }

    /// By name: the entries of a plugin, the nearest first, without those that a
    /// child does not have.
    fn plugin_versions(
        &self,
        unit: &Unit,
        path: &ChainPath,
        kept: &Kept,
    ) -> HashMap<String, Vec<Gives>> {
        let mut out: HashMap<String, Vec<Gives>> = HashMap::new();
        let mut own = owners(unit);
        for (link, l) in path.links.iter().enumerate() {
            own.extend(l.tag);
            let Some(p) = self.c.pom(l.pom) else {
                continue;
            };
            let managed = with_profiles(p, |s| &s.plugin_managed);
            let managed = managed.enumerate().map(|x| (x, At::PluginManaged));
            let plugins = with_profiles(p, |s| &s.plugins);
            let plugins = plugins.enumerate().map(|x| (x, At::Plugin));
            for ((nth, (e, gated)), at) in managed.chain(plugins) {
                crate::work::step(1);
                let managed = matches!(at, At::PluginManaged);
                // Those of the POM come before those of its profiles.
                if !gated && matches!(kept.get(&(link, at, nth)), Some(None)) {
                    continue;
                }
                if let Some((name, true)) = self.name_of(e, path, link, unit, &[], &own) {
                    let of = out.entry(name).or_default();
                    let gives = Gives {
                        link,
                        managed,
                        name: e.key(),
                        version: e.version.clone(),
                    };
                    if of.last() != Some(&gives) {
                        of.push(gives);
                    }
                }
            }
        }
        out
    }

    /// The build plugins that the module names in two ways, and whether with
    /// other versions. One without a version can have that of a parent.
    fn plugins_twice(&self, unit: &Unit, path: &ChainPath) -> HashMap<String, bool> {
        let mut out: HashMap<String, bool> = HashMap::new();
        let own = owners(unit);
        let Some(p) = path.links.first().and_then(|l| self.c.pom(l.pom)) else {
            return out;
        };
        if !with_profiles(p, |s| &s.plugins).any(|(e, _)| is_computed(e)) {
            return out;
        }
        let mut seen: HashMap<String, (&Entry, bool)> = HashMap::new();
        // One whose name is not known can be each that it fits.
        let mut loose: Vec<&Entry> = Vec::new();
        for (e, _) in with_profiles(p, |s| &s.plugins) {
            crate::work::step(1);
            let name = match self.name_of(e, path, 0, unit, &[], &own) {
                Some((name, true)) => name,
                Some(_) if loose.len() <= MAX_VAGUE => {
                    loose.push(e);
                    continue;
                }
                _ => continue,
            };
            let (first, names) = seen.entry(name.clone()).or_insert((e, false));
            *names |= first.raw_name() != e.raw_name();
            if *names {
                *out.entry(name).or_default() |= first.version != e.version;
            }
        }
        for (name, (first, _)) in seen {
            let (g, a) = name.split_once(':').unwrap_or((&name, ""));
            let fits =
                |s: &Option<String>, of: &str| s.as_deref().is_some_and(|s| can_stand_for(s, of));
            let far = loose.len() > MAX_VAGUE;
            let all = loose.iter();
            for e in all.filter(|e| far || fits(&e.group, g) && fits(&e.artifact, a)) {
                *out.entry(name.clone()).or_default() |= far || e.version != first.version;
            }
        }
        out
    }

    /// By the place of the section (the profiles follow the POM) and in it:
    /// which of [`Section::tools`] of the module can have another version, or
    /// not be there, by what else says it, and the first link up to which that
    /// is so.
    fn clashing_tools(
        &self,
        unit: &Unit,
        path: &ChainPath,
        twice: &HashMap<String, usize>,
    ) -> HashMap<(usize, usize), usize> {
        let mut all: Vec<Used<'_>> = Vec::new();
        let mut at: Vec<(usize, usize)> = Vec::new();
        let mut own = owners(unit);
        for (d, link) in path.links.iter().enumerate() {
            own.extend(link.tag);
            let Some(p) = self.c.pom(link.pom) else {
                continue;
            };
            let main = std::iter::once((None, &p.main));
            let more = p.profiles.iter().map(|(_, _, s)| s).enumerate();
            let more = more.map(|(i, s)| (Some(i), s));
            for (profile, s) in main.chain(more) {
                let auto = profile.is_some() && s.activation;
                if d > 0 && profile.is_some() && !auto {
                    continue;
                }
                // The properties of the profile are those of the module.
                let extra: &[Prop] = match profile {
                    Some(_) if d == 0 => &s.properties,
                    _ => &[],
                };
                for (nth, e) in s.tools.iter().enumerate() {
                    crate::work::step(1);
                    let Some(of) = &e.tool else { continue };
                    let known = |s: &str| {
                        let r = self.interp_in(s, path, d, unit, extra);
                        r.is_known(&own).then(|| r.value.trim().to_string())
                    };
                    let name = self.name_of(e, path, d, unit, extra, &own);
                    let Some((name, named)) = name else { continue };
                    let kind = self.variant_of(e, path, d, unit, extra, &own);
                    let (raw_g, raw_a) = of.plugin.as_ref().map_or(("", ""), |(g, a)| (g, a));
                    let plugin = known(raw_g).zip(known(raw_a));
                    let vague = !named || kind.is_none() || plugin.is_none();
                    let plugin = match plugin {
                        Some((g, a)) => format!("{g}:{a}"),
                        None => format!("{raw_g}:{raw_a}"),
                    };
                    let (first, second) = kind.map_or_else(|| e.files(), |k| k.files());
                    if d == 0 {
                        at.push((profile.map_or(0, |i| i + 1), nth));
                    }
                    let (raw, spelled) = e.key();
                    all.push(Used {
                        of,
                        vague,
                        plugin,
                        file: format!("{name}:{first}"),
                        second: second.map(|kind| format!("{name}:{kind}")),
                        raw: format!("{raw_g}:{raw_a} {raw}:{spelled}"),
                        version: e.version.as_deref(),
                        link: d,
                        profile,
                        auto,
                    });
                }
            }
            if at.is_empty() {
                return HashMap::new();
            }
        }
        let found = clashes(&all, twice).into_iter();
        found
            .filter_map(|(i, to)| Some((*at.get(i)?, to)))
            .collect()
    }

    /// What stands above the entry `e` of the link `d` of `path`: Maven merges
    /// the entries of a parent and a child as they are written, see [`Twice`].
    /// `clash`: the link up to which there is another one for the same.
    /// `nameless`: see [`Clashes::nameless`]. `open`: a parent stands above it
    /// however it is written. `own`: the publishers that the entry has anyway.
    #[allow(clippy::too_many_arguments)]
    fn above(
        &self,
        path: &ChainPath,
        d: usize,
        e: &Entry,
        name: &str,
        clash: Option<usize>,
        nameless: &[(&Entry, usize)],
        open: bool,
        own: &[(u32, u32)],
    ) -> Above {
        let mut out = Above::default();
        let tags = |to: usize| -> Vec<(u32, u32)> {
            let links = path.links.iter().take(to + 1).filter_map(|l| l.tag);
            links.filter(|t| !own.contains(t)).collect()
        };
        let clash = clash.map(|to| to.max(d));
        let (g, a) = name.split_once(':').unwrap_or((name, ""));
        let mut nameless = nameless.iter().enumerate();
        let nameless = nameless.find(|(k, (x, at))| {
            let of =
                |s: &Option<String>, of: &str| s.as_deref().is_some_and(|s| can_stand_for(s, of));
            *k >= MAX_VAGUE
                // One nearer to the module replaces what is written alike.
                || ((x.key() != e.key() || *at < d)
                    && x.version != e.version
                    && of(&x.group, g)
                    && of(&x.artifact, a))
        });
        let nameless = nameless.map(|(_, (_, to))| d.max(*to));
        if let Some(to) = clash.into_iter().chain(nameless).min() {
            crate::work::step(path.links.len());
            out.unless = tags(to);
            out.twice = out.unless.is_empty();
        }
        // Nothing says how a parent that is not here writes a name.
        let merged = e.tool.as_ref().is_some_and(ToolOf::is_merged);
        if !out.twice && (open || is_computed(e) || merged) {
            crate::work::step(path.links.len());
            out.needs = tags(path.links.len());
            match path.end {
                End::Root => {}
                End::Unknown(seq) => out.unknown = Some(seq),
                End::Capped => out.twice = out.needs.is_empty() && out.unless.is_empty(),
            }
        }
        out
    }

    /// Say of `cands` what `above` can make of them.
    fn under(&self, above: &Above, cands: &mut [Candidate]) {
        if above.twice {
            depends(cands, DECLARED_TWICE);
            return;
        }
        for c in cands.iter_mut().filter(|c| c.value.is_some()) {
            if let Some(s) = above.unknown.and_then(|seq| self.sources.get(seq as usize)) {
                let mut unknown = s.unknown_candidate(c.slot, c.rank);
                unknown.tie = c.tie;
                unknown.scope = c.scope;
                unknown.needs = std::mem::take(&mut c.needs);
                *c = unknown;
            }
            for n in above.needs.iter().rev() {
                if !c.needs.contains(n) {
                    c.needs.insert(0, *n);
                }
            }
            // Both are the first ones of one way up: the shorter holds more.
            let more = !above.unless.is_empty();
            if more && (c.unless.is_empty() || above.unless.len() < c.unless.len()) {
                c.unless.clone_from(&above.unless);
            }
        }
    }

    /// Mark what an entry whose name is not known can stand for too.
    ///
    /// Only entries that every principal sees are looked at.
    fn unsettle(&self, units: &[Unit], managed: &mut ManagedCands) {
        let mut vague: Vec<Vague> = Vec::new();
        let mut of_module: HashSet<u32> = HashSet::new();
        for unit in units.iter().filter(|u| u.under.is_empty()) {
            let Some(path) = unit.paths.first() else {
                continue;
            };
            let local = path.links.iter().take_while(|l| l.tag.is_none());
            let local: Vec<(usize, &Link)> = local.enumerate().collect();
            if unit.is_module {
                of_module.extend(local.iter().map(|(_, l)| l.seq));
            }
            for (d, link) in local {
                let Some(p) = self.c.pom(link.pom) else {
                    continue;
                };
                for (e, _) in with_profiles(p, |s| &s.managed) {
                    crate::work::step(1);
                    let (Some(g), Some(a), Some(_)) = (&e.group, &e.artifact, &e.version) else {
                        continue;
                    };
                    if !is_computed(e) || self.scope_of(e, path, d, unit, &[], &[]) == Scope::Import
                    {
                        continue;
                    }
                    let known = |s: &str| {
                        let r = self.interp_in(s, path, d, unit, &[]);
                        r.is_known(&[]).then(|| r.value.trim().to_string())
                    };
                    let (group, artifact) = (known(g), known(a));
                    if group.is_none() || artifact.is_none() {
                        vague.push(Vague {
                            group,
                            artifact,
                            module: unit.is_module,
                        });
                    }
                }
            }
        }
        if vague.is_empty() {
            return;
        }
        let fits = |v: &Vague, name: &str, seq: u32| {
            let (g, a) = name.split_once(':').unwrap_or((name, ""));
            (v.module || !of_module.contains(&seq))
                && (vague.len() > MAX_VAGUE
                    || v.group.as_ref().is_none_or(|x| x == g)
                        && v.artifact.as_ref().is_none_or(|x| x == a))
        };
        for ((plugin, name, _, _), (_, cands)) in managed.iter_mut() {
            if *plugin {
                continue;
            }
            for c in cands {
                crate::work::step(1 + vague.len().min(MAX_VAGUE));
                let mut of = vague.iter().take(match vague.len() > MAX_VAGUE {
                    true => vague.len(),
                    false => MAX_VAGUE,
                });
                if of.any(|v| fits(v, name, c.rank)) {
                    depends(std::slice::from_mut(c), UNNAMED);
                }
            }
        }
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
        } else if let Some(id) = &vi.dependent {
            (None, ValueKind::Unresolved, Some(by_profile(id)))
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
        let build = Candidate {
            slot: Slot::Build,
            rank,
            tie,
            value,
            kind,
            source: source.to_string(),
            reason,
            hops,
            needs,
            unless: Vec::new(),
            scope: None,
        };
        let declared = Candidate {
            slot: Slot::Declared,
            ..build.clone()
        };
        vec![build, declared]
    }

    /// Build every fact from the sources and units.
    fn facts(mut self, room: &mut Room) -> ModuleFacts {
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
        let mut managed: ManagedCands = BTreeMap::new();
        // (fact, management variant, whether the entry states its scope, what
        // stands above it, and which entry it is: the variant as it is
        // written, and of a plugin the place)
        let mut direct: Vec<(Fact, (String, bool, Above, String))> = Vec::new();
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
            let own = owners(unit);
            for path in &unit.paths {
                let of_managed = self.clashes(unit, path, |s| &s.managed, false);
                let of_deps = match unit.is_module {
                    true => self.clashes(unit, path, |s| &s.deps, true),
                    false => Clashes::default(),
                };
                let twice = match unit.is_module {
                    true => self.plugins_twice(unit, path),
                    false => HashMap::new(),
                };
                let mut names: HashMap<String, usize> =
                    twice.keys().map(|name| (name.clone(), 0)).collect();
                let of_parents = match unit.is_module {
                    true => self.plugins_of_parents(unit, path, &mut names),
                    false => HashMap::new(),
                };
                let of_tools = match unit.is_module {
                    true => self.clashing_tools(unit, path, &names),
                    false => HashMap::new(),
                };
                let kept = match unit.is_module {
                    true => self.kept(path),
                    false => Kept::new(),
                };
                let versions = match unit.is_module {
                    true => self.plugin_versions(unit, path, &kept),
                    false => HashMap::new(),
                };
                // Keys already declared nearer on this path (a child's
                // dependency replaces the inherited one).
                let mut declared: HashSet<(bool, String, String)> = HashSet::new();
                for (d, link) in path.links.iter().enumerate() {
                    let Some(p) = self.c.pom(link.pom) else {
                        continue;
                    };
                    // A parent is only there with those that lead to it.
                    let mut own_l = own.clone();
                    own_l.extend(path.links.iter().take(d + 1).filter_map(|l| l.tag));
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
                    // What only a profile manages, which can be active, comes
                    // before the entries of a POM further up and of a BOM.
                    let main: HashSet<EntryKey> = p
                        .auto
                        .entries
                        .keys()
                        .next()
                        .into_iter()
                        .flat_map(|_| {
                            let own = p.main.managed.iter().map(|e| (At::Managed, e));
                            let plugins = p.main.plugin_managed.iter();
                            own.chain(plugins.map(|e| (At::PluginManaged, e)))
                        })
                        .map(|(at, e)| entry_key(at, e))
                        .collect();
                    for (id, _, sec) in p.profiles.iter().filter(|(_, _, s)| s.activation) {
                        let own = sec.managed.iter().map(|e| (At::Managed, e));
                        let plugins = sec.plugin_managed.iter();
                        for (at, e) in own.chain(plugins.map(|e| (At::PluginManaged, e))) {
                            let plugin = at == At::PluginManaged;
                            if plugin && !unit.is_module {
                                break;
                            }
                            // An entry without a version is one too.
                            if (plugin && e.version.is_none()) || main.contains(&entry_key(at, e)) {
                                continue;
                            }
                            // A child stands above the profile of a parent.
                            let extra: &[Prop] = match unit.is_module && d == 0 {
                                true => &sec.properties,
                                false => &[],
                            };
                            let scope = match plugin {
                                true => Scope::BuildPlugin,
                                false => self.scope_of(e, path, d, unit, extra, &own_l),
                            };
                            let name = self.name_of(e, path, d, unit, extra, &own_l);
                            let Some((name, true)) = name.filter(|_| scope != Scope::Import) else {
                                continue;
                            };
                            let Some(cite) = self.cite(link.pom, Some(e.line)) else {
                                continue;
                            };
                            let mut hops = unit.import_hops.clone();
                            hops.extend(link.path_hops.iter().cloned());
                            hops.push(Hop::new("managed_entry", cite));
                            let mut cands = unresolved_name(rank, tie, hops);
                            depends(&mut cands, &by_profile(id));
                            for c in &mut cands {
                                c.scope = Some(scope);
                            }
                            let variant = match plugin {
                                true => String::new(),
                                false => self.shown(e, path, d, unit, extra, &own_l),
                            };
                            managed
                                .entry((plugin, name, variant, None))
                                .or_insert((scope, Vec::new()))
                                .1
                                .extend(cands);
                        }
                    }
                    // The plugins of the module with a version, by their name.
                    let of_main: HashMap<String, &Entry> = match unit.is_module && d == 0 {
                        true => {
                            let all = p.main.plugins.iter();
                            let all = all.filter(|e| e.version.is_some());
                            all.map(|e| (e.raw_name(), e)).collect()
                        }
                        false => HashMap::new(),
                    };
                    // The place of the section: the profiles follow the POM.
                    for (cond_at, (cond, sec, extra)) in sections.into_iter().enumerate() {
                        let profs = if cond.is_none() { profs } else { &[] };
                        // What a profile that can be active has in the place
                        // of an entry of the main section.
                        let profile = cond.as_deref().and_then(|c| c.strip_prefix("profile:"));
                        let gated = |at: At, e: &Entry| match profile {
                            Some(id) => p.auto.in_profile(p, id, at, e),
                            None => p.auto.entry(at, e),
                        };
                        for (plugin, list) in [(false, &sec.managed), (true, &sec.plugin_managed)] {
                            for (nth, e) in list.iter().enumerate() {
                                // An import brings no plugins.
                                if plugin && !unit.is_module {
                                    break;
                                }
                                // One that is not handed down gives no version,
                                // which the plugin of the child has to say.
                                let is_kept = match plugin && cond.is_none() {
                                    true => kept.get(&(d, At::PluginManaged, nth)),
                                    false => None,
                                };
                                let is_kept = is_kept.map(|why| {
                                    why.clone().unwrap_or_else(|| NOT_INHERITED.to_string())
                                });
                                let scope = match plugin {
                                    true => Scope::BuildPlugin,
                                    false => self.scope_of(e, path, d, unit, extra, &own_l),
                                };
                                if scope == Scope::Import && e.is_bom() {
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
                                    // A dependency has none from it, nor from
                                    // what stands behind it.
                                    (None, true) if !plugin => {
                                        let mut none = unresolved_name(rank, tie, hops);
                                        depends(&mut none, NO_VERSION);
                                        (none, Vec::new())
                                    }
                                    (None, true) => continue,
                                };
                                let mut cands = cands;
                                let at = if plugin {
                                    At::PluginManaged
                                } else {
                                    At::Managed
                                };
                                let mut overrides = overrides;
                                let why = gated(at, e).or_else(|| unit.gate.clone());
                                let why = is_kept.or(why);
                                if let Some(why) = why.filter(|_| name_ok) {
                                    depends(&mut cands, &why);
                                    depends_too(&mut overrides, &why, d == 0);
                                }
                                let variant = match plugin {
                                    true => String::new(),
                                    false => self.shown(e, path, d, unit, extra, &own_l),
                                };
                                if !plugin && name_ok {
                                    let to = of_managed.names.get(&(name.clone(), variant.clone()));
                                    let above = self.above(
                                        path,
                                        d,
                                        e,
                                        &name,
                                        to.copied(),
                                        &[],
                                        false,
                                        &own_l,
                                    );
                                    self.under(&above, &mut cands);
                                    for (_, o) in &mut overrides {
                                        self.under(&above, o);
                                    }
                                }
                                // Each entry's own scope: a hidden one's must
                                // never become the fact's.
                                for c in cands
                                    .iter_mut()
                                    .chain(overrides.iter_mut().flat_map(|(_, o)| o.iter_mut()))
                                {
                                    c.scope = Some(scope);
                                }
                                managed
                                    .entry((plugin, name.clone(), variant.clone(), cond.clone()))
                                    .or_insert((scope, Vec::new()))
                                    .1
                                    .extend(cands);
                                for (pc, oc) in overrides {
                                    managed
                                        .entry((plugin, name.clone(), variant.clone(), Some(pc)))
                                        .or_insert((scope, Vec::new()))
                                        .1
                                        .extend(oc);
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
                        for (plugin, tool, list) in [
                            (false, false, &sec.deps),
                            (true, false, &sec.plugins),
                            (true, true, &sec.tools),
                        ] {
                            // A parent's are its own: only what a module
                            // declares itself is listed.
                            if tool && !own_decl {
                                continue;
                            }
                            for (nth, e) in list.iter().enumerate() {
                                let is_kept = match plugin && !own_decl {
                                    true => kept.get(&(d, At::Plugin, nth)),
                                    false => None,
                                };
                                if is_kept.is_some_and(Option::is_none) {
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
                                // A profile that names no version leaves that
                                // of the POM.
                                let of_pom = match plugin && !tool && e.version.is_none() {
                                    true => cond_at
                                        .checked_sub(1)
                                        .and_then(|own| Some((own, *of_main.get(&e.raw_name())?))),
                                    false => None,
                                };
                                let variant = match plugin {
                                    true => String::new(),
                                    false => self.shown(e, path, d, unit, extra, &own_l),
                                };
                                let key = (plugin, name.clone(), variant.clone());
                                if own_decl {
                                    if cond.is_none() && !tool {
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
                                let mut hops = hops;
                                let line = of_pom.map(|(_, m)| Some(m.line));
                                let of_line = line.and_then(|line| self.cite(link.pom, line));
                                hops.extend(of_line.map(|at| Hop::new("declares", at)));
                                let version = match of_pom {
                                    Some((_, m)) => &m.version,
                                    None => &e.version,
                                };
                                let (cands, overrides) = match (version, name_ok) {
                                    (_, false) => (unresolved_name(r0, t0, hops), Vec::new()),
                                    (Some(v), true) => self.version_cands(
                                        r0, t0, source, v, path, d, unit, extra, hops, &own_l,
                                        profs,
                                    ),
                                    (None, true) => (Vec::new(), Vec::new()),
                                };
                                let (mut cands, mut overrides) = (cands, overrides);
                                let kind = if plugin { At::Plugin } else { At::Dependency };
                                // A profile nearer to the module replaces
                                // what it inherits.
                                let nearer = || {
                                    let above = path.links.iter().take(d);
                                    let mut above = above.filter_map(|l| self.c.pom(l.pom));
                                    above.find_map(|q| q.auto.profile_of(kind, e))
                                };
                                let why = match of_pom {
                                    Some((own, m)) => p.auto.plugin_for(own, m),
                                    None => gated(kind, e).or_else(nearer),
                                };
                                let why = is_kept.cloned().flatten().or(why);
                                if let Some(why) = why.filter(|_| name_ok && !tool) {
                                    if cands.is_empty() {
                                        cands = unresolved_name(r0, t0, Vec::new());
                                    }
                                    depends(&mut cands, &why);
                                    depends_too(&mut overrides, &why, d == 0);
                                }
                                // It is another file when what names that has
                                // another value.
                                let kind = self.doubt_of_kind(e, path, d, unit, extra, &own_l);
                                if let Some(why) = kind.filter(|_| name_ok && !plugin) {
                                    depends(&mut cands, &why);
                                    depends_too(&mut overrides, &why, d == 0);
                                }
                                let mut notes = Vec::new();
                                if plugin {
                                    notes.push(PLUGIN.to_string());
                                }
                                if !own_decl {
                                    notes.push("inherited".to_string());
                                }
                                if !variant.is_empty() {
                                    notes.push(variant.clone());
                                }
                                let scope = self.scope_of(e, path, d, unit, extra, &own_l);
                                let mk = |condition: Option<String>, candidates: Vec<Candidate>| {
                                    Fact {
                                        ecosystem: Ecosystem::Maven,
                                        name: name.clone(),
                                        scope: match plugin {
                                            true => Scope::BuildPlugin,
                                            false => scope,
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
                                let entry = match plugin {
                                    true => format!("{cond_at}:{nth}:{tool}"),
                                    false => e.variant(),
                                };
                                let above = match !plugin && name_ok {
                                    true => {
                                        let kind = self.variant_of(e, path, d, unit, extra, &own_l);
                                        let files = kind.map(|k| k.files());
                                        let files =
                                            files.into_iter().flat_map(|(first, second)| {
                                                std::iter::once(first).chain(second)
                                            });
                                        let to = files
                                            .filter_map(|f| of_deps.names.get(&(name.clone(), f)));
                                        let to = to.min();
                                        let all = &of_deps.nameless;
                                        self.above(
                                            path,
                                            d,
                                            e,
                                            &name,
                                            to.copied(),
                                            all,
                                            false,
                                            &own_l,
                                        )
                                    }
                                    false if tool && name_ok && e.tool.is_some() => {
                                        let to = of_tools.get(&(cond_at, nth)).copied();
                                        let below = e.tool.as_ref().is_some_and(|t| t.managed);
                                        self.above(path, d, e, &name, to, &[], below, &own_l)
                                    }
                                    // The `<plugins>` of a parent stands above
                                    // every `<pluginManagement>`.
                                    false if own_decl && !tool && name_ok => {
                                        let of = twice.get(&name);
                                        let two = of.is_some_and(|versions| *versions);
                                        let bare = version.is_none();
                                        let to = of_parents.get(&name).copied();
                                        let to = if two { Some(0) } else { to };
                                        self.above(path, d, e, &name, to, &[], bare, &own_l)
                                    }
                                    // One without a version has that of a parent
                                    // further up, before a `<pluginManagement>`.
                                    false if !tool && name_ok => {
                                        let to = versions.get(&name);
                                        let to = to.and_then(|of| other_plugin(of, e, d));
                                        let bare = e.version.is_none();
                                        match to.is_some() || bare {
                                            true => {
                                                self.above(path, d, e, &name, to, &[], bare, &own_l)
                                            }
                                            false => Above::default(),
                                        }
                                    }
                                    false => Above::default(),
                                };
                                self.under(&above, &mut cands);
                                let of = (variant.clone(), scoped, above.clone(), entry.clone());
                                direct.push((mk(cond.clone(), cands), of));
                                for (pc, mut oc) in overrides {
                                    self.under(&above, &mut oc);
                                    let of =
                                        (variant.clone(), scoped, above.clone(), entry.clone());
                                    direct.push((mk(Some(pc), oc), of));
                                }
                            }
                        }
                    }
                }
            }
        }
        self.unsettle(&units, &mut managed);
        // Direct facts declared once per path: fold identical ones (same
        // name, scope, condition, line, variant), merging candidates.
        type FoldKey = (
            String,
            Scope,
            Option<String>,
            Option<u32>,
            bool,
            String,
            String,
        );
        let mut folded: BTreeMap<FoldKey, (Fact, bool, Vec<Above>)> = BTreeMap::new();
        for (f, (variant, scoped, above, entry)) in direct {
            let plugin = f.notes.iter().any(|n| n == PLUGIN);
            let key = (
                f.name.clone(),
                f.scope,
                f.condition.clone(),
                f.declared_at.as_ref().and_then(|c| c.line),
                plugin,
                variant,
                entry,
            );
            match folded.get_mut(&key) {
                Some((g, _, all)) => {
                    if !all.contains(&above) {
                        all.push(above);
                    }
                    for c in f.candidates {
                        if !g.candidates.contains(&c) {
                            g.candidates.push(c);
                        }
                    }
                }
                None => {
                    folded.insert(key, (f, scoped, vec![above]));
                }
            }
        }
        // The profiles of the module that import a BOM.
        let of_module = self.c.pom(module);
        let importing: HashSet<String> = of_module
            .into_iter()
            .flat_map(|p| &p.profiles)
            .filter(|(_, _, s)| {
                let mut scopes = s.managed.iter().filter_map(|e| e.scope.as_deref());
                scopes.any(|s| s == "import" || s.contains("${"))
            })
            .map(|(id, _, _)| id.clone())
            .collect();
        let mut facts: Vec<Fact> = Vec::new();
        for ((name, _, cond, _, plugin, variant, _), (mut f, scoped, above)) in folded {
            // A declared version wins for the direct dependency (management
            // applies to versionless and transitive ones). Otherwise the
            // unconditional management, plus the profile's own for a
            // profile fact.
            if !f.candidates.is_empty() {
                facts.push(f);
                continue;
            }
            let mut extra: Vec<Candidate> = Vec::new();
            let mut base: Vec<Candidate> = Vec::new();
            for ((mp, mname, mvar, mcond), (_, cands)) in &managed {
                if *mp == plugin && *mname == name && *mvar == variant {
                    if mcond.is_none() {
                        base.extend(cands.iter().cloned());
                    } else if *mcond == cond {
                        extra.extend(cands.iter().cloned());
                    }
                }
            }
            // One for each way up, as with a version of its own.
            let managed = overlay(extra, base);
            for a in &above {
                let mut all = managed.clone();
                self.under(a, &mut all);
                for c in all {
                    if !f.candidates.contains(&c) {
                        f.candidates.push(c);
                    }
                }
            }
            let profile = cond.as_deref().and_then(|c| c.strip_prefix("profile:"));
            if let Some(id) = profile.filter(|id| importing.contains(*id)) {
                let of_bom = f.candidates.iter_mut().filter(|c| c.source == "bom");
                for c in of_bom {
                    depends(std::slice::from_mut(c), &by_profile(id));
                }
            }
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
        let mut n_managed = 0usize;
        let mut per_owner: HashMap<Option<(u32, u32)>, usize> = HashMap::new();
        let mut kept: Vec<(&ManagedKey, &Vec<Candidate>)> = Vec::new();
        for (key, (_, cands)) in &managed {
            let (plugin, ..) = key;
            if *plugin {
                continue;
            }
            let owners: BTreeSet<Option<(u32, u32)>> = cands
                .iter()
                .filter(|c| c.slot == Slot::Build)
                .map(|c| self.owner_of(c))
                .collect();
            let open: Vec<Option<(u32, u32)>> = owners
                .iter()
                .copied()
                .filter(|o| per_owner.get(o).copied().unwrap_or(0) < MAX_MANAGED_FACTS)
                .collect();
            if open.is_empty() {
                for o in &owners {
                    self.note_managed_cap(*o);
                }
                continue;
            }
            n_managed += 1;
            if n_managed > MAX_MANAGED_TOTAL {
                self.reasons.insert("corpus_cap".into());
                break;
            }
            for o in open {
                *per_owner.entry(o).or_insert(0) += 1;
            }
            kept.push((key, cands));
        }
        // Counted before they are made: most of the work for a module that has no
        // room is to make them.
        let rows: Vec<Rows> = kept
            .iter()
            .map(|((_, name, variant, cond), cands)| {
                let base = cond.is_some().then(|| {
                    let key = (false, name.clone(), variant.clone(), None);
                    managed.get(&key).map(|(_, base)| base)
                });
                self.rows_of(cands.iter().chain(base.flatten().into_iter().flatten()))
            })
            .collect();
        let (no_own, no_others) = room.take(&rows);
        for (is_so, reason) in [(no_own, "managed_cap"), (no_others, "corpus_cap")] {
            if is_so {
                self.reasons.insert(reason.into());
            }
        }
        for (((_, name, variant, cond), cands), rows) in kept.into_iter().zip(rows) {
            if no_own && rows.own > 0 || no_others && rows.others > 0 {
                continue;
            }
            let scope = self.fact_scope(cands);
            let mut cands = cands.clone();
            if cond.is_some() {
                // A profile's managed entry sits on top of the unconditional
                // management (and replaces it within the same POM).
                if let Some((_, base)) = managed.get(&(false, name.clone(), variant.clone(), None))
                {
                    cands = overlay(cands, base.clone());
                }
            }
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
                notes: Vec::new(),
            });
        }
        for f in &mut facts {
            f.candidates.sort_by(|a, b| {
                (a.slot, a.rank, a.tie, &a.value, &a.needs)
                    .cmp(&(b.slot, b.rank, b.tie, &b.value, &b.needs))
            });
            f.candidates.dedup();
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

    /// The rows of a managed fact with these candidates.
    fn rows_of<'c>(&self, cands: impl Iterator<Item = &'c Candidate>) -> Rows {
        let mut rows = Rows { own: 0, others: 0 };
        for c in cands {
            match self.owner_of(c) {
                None => rows.own += 1 + c.hops.len(),
                Some(_) => rows.others += 1 + c.hops.len(),
            }
        }
        match rows.own {
            0 => rows.others += 1,
            _ => rows.own += 1,
        }
        rows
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

    /// A managed fact's stored scope, from content every principal sees:
    /// the first local candidate, else `compile`. Its scope is what the entry
    /// says, whatever its version needs. The caller is shown the selected
    /// candidate's own scope.
    fn fact_scope(&self, cands: &[Candidate]) -> Scope {
        cands
            .iter()
            .filter(|c| {
                c.slot == Slot::Build
                    && c.tie == 0
                    && self
                        .sources
                        .get(c.rank as usize)
                        .is_some_and(|s| s.local && s.under.is_none())
            })
            .min_by_key(|c| c.rank)
            .and_then(|c| c.scope)
            .unwrap_or(Scope::Compile)
    }

    /// Candidates of a version as written in link `d` of `path`, and, for
    /// each module profile (`profs`) whose properties change its value,
    /// that profile's candidates (`profile:<id>`). When such a profile may
    /// be active without `-P` the default value is not the build's:
    /// `profile_dependent <id>`.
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
    ) -> (Vec<Candidate>, Vec<(String, Vec<Candidate>)>) {
        let vi = self.interp_in(v, path, d, unit, extra);
        let mut base = self.candidate(rank, tie, source, &vi, hops.clone(), own);
        let mut overrides = Vec::new();
        let mut dependent: Option<&str> = None;
        if v.contains("${") {
            for (id, props, auto) in profs {
                let pv = self.interp_in(v, path, d, unit, props);
                if pv.value == vi.value && pv.missing == vi.missing {
                    continue;
                }
                overrides.push((
                    format!("profile:{id}"),
                    self.candidate(rank, tie, source, &pv, hops.clone(), own),
                ));
                if *auto && dependent.is_none() {
                    dependent = Some(id);
                }
            }
        }
        if let Some(id) = dependent {
            depends(&mut base, &by_profile(id));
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
        let ok = gi.is_known(own) && ai.is_known(own);
        if ok {
            Some((format!("{}:{}", gi.value.trim(), ai.value.trim()), true))
        } else {
            Some((format!("{}:{}", g.trim(), a.trim()), false))
        }
    }

    /// The type and the classifier of `e` with their properties, when they are
    /// known like a name, see [`Self::name_of`].
    fn variant_of(
        &self,
        e: &Entry,
        path: &ChainPath,
        d: usize,
        unit: &Unit,
        extra: &[(String, String, u32)],
        own: &[(u32, u32)],
    ) -> Option<Entry> {
        let mut known = true;
        let of = e.with_variant(|s| {
            if !s.contains("${") {
                return s.to_string();
            }
            let r = self.interp_in(s, path, d, unit, extra);
            known &= r.is_known(own);
            r.value.trim().to_string()
        });
        known.then_some(of)
    }

    /// The profile that can give the type or the classifier of `e` another
    /// value.
    fn doubt_of_kind(
        &self,
        e: &Entry,
        path: &ChainPath,
        d: usize,
        unit: &Unit,
        extra: &[(String, String, u32)],
        own: &[(u32, u32)],
    ) -> Option<String> {
        let of = [&e.kind, &e.classifier].into_iter().flatten();
        of.filter(|s| s.contains("${")).find_map(|s| {
            let r = self.interp_in(s, path, d, unit, extra);
            let known = r.consulted.iter().all(|t| own.contains(t));
            r.dependent.filter(|_| known).map(|id| by_profile(&id))
        })
    }

    /// [`Entry::variant`] with its properties, or as it is written.
    fn shown(
        &self,
        e: &Entry,
        path: &ChainPath,
        d: usize,
        unit: &Unit,
        extra: &[(String, String, u32)],
        own: &[(u32, u32)],
    ) -> String {
        let of = self.variant_of(e, path, d, unit, extra, own);
        of.map_or_else(|| e.variant(), |v| v.variant())
    }

    /// The scope of `e`, with the properties that name it. Like the name, one
    /// that needs a publisher of another repository is not looked up, and
    /// neither is one that is not known: the graph says that of the row.
    fn scope_of(
        &self,
        e: &Entry,
        path: &ChainPath,
        d: usize,
        unit: &Unit,
        extra: &[(String, String, u32)],
        own: &[(u32, u32)],
    ) -> Scope {
        let value = |s: &Option<String>| {
            let s = s.as_deref()?;
            if !s.contains("${") {
                return Some(s.to_string());
            }
            let r = self.interp_in(s, path, d, unit, extra);
            let known = r.missing.is_empty() && !r.capped;
            (known && r.consulted.iter().all(|t| own.contains(t))).then_some(r.value)
        };
        maven_scope(value(&e.optional).as_deref(), value(&e.scope).as_deref())
    }
}

/// `top` over `base`: a base candidate from a source (`rank`, `tie`) that
/// `top` already supplies is replaced (a profile entry replaces the same
/// key of its own POM).
fn overlay(top: Vec<Candidate>, base: Vec<Candidate>) -> Vec<Candidate> {
    let mut out = top;
    let have: HashSet<(Slot, u32, u32)> = out.iter().map(|c| (c.slot, c.rank, c.tie)).collect();
    for c in base {
        if !have.contains(&(c.slot, c.rank, c.tie)) && !out.contains(&c) {
            out.push(c);
        }
    }
    out
}

fn under_of(u: &[(u32, u32)]) -> Option<(u32, u32)> {
    // The deepest enclosing publisher: the selector walks `under` upwards
    // through each source's own `under`, so the innermost one suffices for
    // the chain; extra conditions (from interpolation) are carried by the
    // candidates' `needs`.
    u.iter().max_by_key(|(s, _)| *s).copied()
}

/// Why a dependency has no version of a managed entry that has none.
const NO_VERSION: &str = "managed_without_version";

/// Why a coordinate that is not known has no value.
const UNNAMED: &str = "coordinate_needs_evaluation";

/// Why a plugin of a parent need not be there, which says that it is not
/// inherited: something above it can have executions for it. And why one of
/// `<pluginManagement>` gives no version.
const NOT_INHERITED: &str = "not_inherited";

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
            reason: Some(UNNAMED.into()),
            hops: hops.clone(),
            needs: Vec::new(),
            unless: Vec::new(),
            scope: None,
        })
        .collect()
}

/// The reason of a value that the profile `id` can change.
fn by_profile(id: &str) -> String {
    format!("profile_dependent {id}")
}

/// Say of the candidates `cands` that they can have another value, for
/// `reason`.
fn depends(cands: &mut [Candidate], reason: &str) {
    for c in cands {
        let unnamed = c.reason.as_deref() == Some(UNNAMED);
        if c.reason.is_none() || c.value.is_some() || unnamed {
            c.value = None;
            c.kind = ValueKind::Unresolved;
            c.reason = Some(reason.to_string());
        }
    }
}

/// The same for what the profiles of the module make of a value. `own`: the
/// entry is one of the module, and the profile of `reason`, which has another
/// in its place, has a fact for that.
fn depends_too(overrides: &mut Vec<(String, Vec<Candidate>)>, reason: &str, own: bool) {
    overrides.retain(|(cond, _)| {
        let id = cond.strip_prefix("profile:").map(by_profile);
        !own || id.as_deref() != Some(reason)
    });
    for (_, cands) in overrides {
        depends(cands, reason);
    }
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
