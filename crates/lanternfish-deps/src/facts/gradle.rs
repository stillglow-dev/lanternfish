//! Gradle build facts (design §2.2).
//!
//! Gradle resolves conflicts by taking the **highest** version across the
//! whole graph, so a declared `"g:a:1.2"` is a requirement (a lower bound),
//! not the selected version. A fact is `exact` only when:
//! - a `gradle.lockfile` lists the coordinate (`build` slot);
//! - the declaration is `strictly` (`{ strictly("1.2") }`, `"1.2!!"`, a
//!   catalog `strictly`);
//! - an `enforcedPlatform(...)` with known content manages it;
//! - it is forced: `resolutionStrategy { force("g:a:1.2") }`, or
//!   `eachDependency { if (requested.group == "g" && requested.name == "a")
//!   useVersion("1.2") }` with literal predicates and version.
//!
//! Otherwise the fact is a `range`: `>=` the highest of the direct
//! requirement, `constraints {}` entries, `platform(...)` recommendations
//! and catalog `require` / `prefer` values. An unknown `platform` does not
//! block (the lower bound stays true and is noted); an unknown
//! `enforcedPlatform` does, as `external_platform`. Dynamic versions
//! (`1.+`, `latest.release`) without a lock and unexpanded references are
//! `unresolved` with a reason, never guessed.
//!
//! A value that a script or a property gives counts only when the dependency
//! rows take it as certain too: both ask [`Judge`], which knows every script
//! of the build. The same holds for an entry of a version catalog that the
//! settings change, and for a `version { ... }` that need not run.
//!
//! Scripts are tokenized only, never evaluated. Version catalogs, rich
//! versions, `gradle.properties`, script variables (`val` / `def` / `ext`)
//! and literal Kotlin constants of build logic (`object Versions { const
//! val x = "1.2" }` referenced as `Versions.x`) are read as literals.
//! Cross-repo platforms bind to a Maven BOM published in the corpus at the
//! exact version; only the content inside the BOM's own snapshot is read
//! (a nested corpus parent or import is an unknown nested source).

use std::cmp::Ordering;
use std::collections::{BTreeMap, BTreeSet, HashMap};

use super::maven::MavenCorpus;
use super::{
    Candidate, CheckKind, Cite, Combine, Fact, Hop, ModuleFacts, Publisher, Role, Slot, Source,
    SourceKind, ValueKind, select,
};
use crate::jvm::gradle::{
    Entry, Judge, Judged, Kind, NO_MATCH, ScriptKind, Tok, VersionBlock, alias_key, call_args,
    config_scope, is_build_logic_source, lex, lock_scope, matching, property_lines, script_kind,
    split_commas, version_block,
};
use crate::jvm::{join, toml, version_constraint};
use crate::model::{Ecosystem, Scope, SnapshotId};
use crate::parser::{Limits, ParseInput, SourceFile, basename, dirname};
use crate::version::{Scheme, Version};

/// Most facts per module from platforms and lock-only entries.
pub const MAX_GRADLE_FACTS: usize = 8192;

/// A catalog version, rich or plain, with its line.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CatVersion {
    /// `strictly`.
    pub strictly: Option<String>,
    /// `require` (or the plain string).
    pub require: Option<String>,
    /// `prefer`.
    pub prefer: Option<String>,
    /// `reject`.
    pub reject: Vec<String>,
    /// Line of the entry that states it.
    pub line: u32,
    /// `version.ref` key and the line of the `[versions]` entry.
    pub via: Option<(String, u32)>,
}

/// A catalog library.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CatLib {
    /// `group`.
    pub group: String,
    /// `name`.
    pub artifact: String,
    /// The version, if any.
    pub version: Option<CatVersion>,
    /// Line of the library entry.
    pub line: u32,
}

/// One `gradle/<name>.versions.toml`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Catalog {
    /// Accessor name (`libs`).
    pub name: String,
    /// The build root it serves.
    pub root: String,
    /// Path and blob.
    pub path: String,
    /// Blob id.
    pub blob_oid: String,
    /// Libraries by accessor key.
    pub libs: HashMap<String, CatLib>,
    /// Bundles by accessor key.
    pub bundles: HashMap<String, Vec<String>>,
    /// `[versions]` by accessor key.
    pub versions: HashMap<String, CatVersion>,
    /// `[plugins]` by accessor key.
    pub plugins: HashMap<String, CatPlugin>,
}

/// A catalog plugin (`[plugins]`).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CatPlugin {
    /// Plugin id.
    pub id: String,
    /// The version, if any.
    pub version: Option<CatVersion>,
    /// Line of the plugin entry.
    pub line: u32,
}

fn rich(v: &toml::Value, line: u32, versions: &HashMap<String, CatVersion>) -> Option<CatVersion> {
    match v {
        toml::Value::Str(s) => Some(plain_version(s, line)),
        toml::Value::Table(_) => {
            if let Some(r) = v.get("ref").and_then(toml::Value::as_str) {
                let mut base = versions.get(&alias_key(r)).cloned()?;
                let def_line = base.line;
                base.line = line;
                base.via = Some((r.to_string(), def_line));
                return Some(base);
            }
            let get = |k: &str| v.get(k).and_then(toml::Value::as_str).map(str::to_string);
            let reject = match v.get("reject") {
                Some(toml::Value::Str(s)) => vec![s.clone()],
                Some(toml::Value::Array(a)) => a
                    .iter()
                    .filter_map(|x| x.as_str().map(str::to_string))
                    .collect(),
                _ => Vec::new(),
            };
            let cv = CatVersion {
                strictly: get("strictly"),
                require: get("require"),
                prefer: get("prefer"),
                reject,
                line,
                via: None,
            };
            (cv.strictly.is_some() || cv.require.is_some() || cv.prefer.is_some()).then_some(cv)
        }
        _ => None,
    }
}

fn plain_version(s: &str, line: u32) -> CatVersion {
    let (s, strict) = match s.strip_suffix("!!") {
        Some(x) => (x, true),
        None => (s, false),
    };
    CatVersion {
        strictly: strict.then(|| s.to_string()),
        require: (!strict).then(|| s.to_string()),
        line,
        ..CatVersion::default()
    }
}

/// Parse a version catalog. `None` when it is not valid TOML.
pub fn parse_catalog(path: &str, blob_oid: &str, text: &str, limits: &Limits) -> Option<Catalog> {
    let doc = toml::parse(text, limits.max_nesting, limits.max_facts_per_file).ok()?;
    let b = basename(path);
    let dir = dirname(path);
    let mut cat = Catalog {
        name: b.strip_suffix(".versions.toml").unwrap_or(b).to_string(),
        root: if basename(dir) == "gradle" {
            dirname(dir).to_string()
        } else {
            dir.to_string()
        },
        path: path.to_string(),
        blob_oid: blob_oid.to_string(),
        ..Catalog::default()
    };
    let table = |name: &'static str| {
        doc.iter()
            .filter(move |(h, _)| h == name)
            .flat_map(|(_, e)| e.iter())
    };
    for e in table("versions") {
        if let Some(v) = rich(&e.value, e.line, &HashMap::new()) {
            cat.versions.insert(alias_key(&e.key.join(".")), v);
        }
    }
    for e in table("libraries") {
        let alias = alias_key(&e.key.join("."));
        let lib = match &e.value {
            toml::Value::Str(s) => {
                let mut parts = s.splitn(3, ':');
                match (parts.next(), parts.next()) {
                    (Some(g), Some(a)) => Some(CatLib {
                        group: g.to_string(),
                        artifact: a.to_string(),
                        version: parts.next().map(|v| plain_version(v, e.line)),
                        line: e.line,
                    }),
                    _ => None,
                }
            }
            t @ toml::Value::Table(_) => {
                let ga = match t.get("module").and_then(toml::Value::as_str) {
                    Some(m) => m
                        .split_once(':')
                        .map(|(g, a)| (g.to_string(), a.to_string())),
                    None => t
                        .get("group")
                        .and_then(toml::Value::as_str)
                        .zip(t.get("name").and_then(toml::Value::as_str))
                        .map(|(g, a)| (g.to_string(), a.to_string())),
                };
                ga.map(|(group, artifact)| CatLib {
                    group,
                    artifact,
                    version: t
                        .get("version")
                        .and_then(|v| rich(v, e.line, &cat.versions)),
                    line: e.line,
                })
            }
            _ => None,
        };
        if let Some(l) = lib {
            cat.libs.insert(alias, l);
        }
    }
    for e in table("plugins") {
        let alias = alias_key(&e.key.join("."));
        let pl = match &e.value {
            toml::Value::Str(s) => {
                let (id, v) = s
                    .split_once(':')
                    .map_or((s.as_str(), None), |(i, v)| (i, Some(v)));
                Some(CatPlugin {
                    id: id.to_string(),
                    version: v.map(|v| plain_version(v, e.line)),
                    line: e.line,
                })
            }
            t @ toml::Value::Table(_) => {
                t.get("id")
                    .and_then(toml::Value::as_str)
                    .map(|id| CatPlugin {
                        id: id.to_string(),
                        version: t
                            .get("version")
                            .and_then(|v| rich(v, e.line, &cat.versions)),
                        line: e.line,
                    })
            }
            _ => None,
        };
        if let Some(pl) = pl {
            cat.plugins.insert(alias, pl);
        }
    }
    for e in table("bundles") {
        if let toml::Value::Array(items) = &e.value {
            cat.bundles.insert(
                alias_key(&e.key.join(".")),
                items
                    .iter()
                    .filter_map(|i| i.as_str().map(alias_key))
                    .collect(),
            );
        }
    }
    Some(cat)
}

/// A `gradle.lockfile` line.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LockLine {
    /// `group:artifact`.
    pub name: String,
    /// Locked version.
    pub version: String,
    /// Configurations listed.
    pub confs: Vec<String>,
    /// Line.
    pub line: u32,
}

/// A `gradle.lockfile`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Lockfile {
    /// Path.
    pub path: String,
    /// Blob.
    pub blob_oid: String,
    /// `buildscript-gradle.lockfile`.
    pub buildscript: bool,
    /// Entries.
    pub lines: Vec<LockLine>,
}

fn parse_lockfile(path: &str, blob_oid: &str, text: &str, cap: usize) -> Lockfile {
    let mut lines = Vec::new();
    for (line, l) in crate::jvm::java_lines(text) {
        let l = l.trim();
        if l.is_empty() || l.starts_with('#') || l.starts_with("empty=") {
            continue;
        }
        if lines.len() >= cap {
            break;
        }
        let (gav, confs) = l.split_once('=').unwrap_or((l, ""));
        let mut it = gav.split(':');
        if let (Some(g), Some(a), Some(v)) = (it.next(), it.next(), it.next()) {
            lines.push(LockLine {
                name: format!("{g}:{a}"),
                version: v.to_string(),
                confs: confs
                    .split(',')
                    .map(str::trim)
                    .filter(|c| !c.is_empty())
                    .map(str::to_string)
                    .collect(),
                line,
            });
        }
    }
    Lockfile {
        path: path.to_string(),
        blob_oid: blob_oid.to_string(),
        buildscript: basename(path).starts_with("buildscript"),
        lines,
    }
}

/// A text file of the snapshot (scripts, properties, build-logic Kotlin).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Text {
    /// Path.
    pub path: String,
    /// Blob.
    pub blob_oid: String,
    /// Content.
    pub text: String,
}

/// One snapshot's Gradle input.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GradleSnapshot {
    /// The snapshot.
    pub snapshot: SnapshotId,
    /// Build scripts (`build.gradle(.kts)`, `<dir>/<dir>.gradle(.kts)`).
    pub scripts: Vec<Text>,
    /// Directories holding a settings script (build roots).
    pub roots: Vec<String>,
    /// Settings scripts (read for `pluginManagement` plugin versions).
    pub settings: Vec<Text>,
    /// Version catalogs.
    pub catalogs: Vec<Catalog>,
    /// `gradle.properties` files.
    pub properties: Vec<Text>,
    /// Lockfiles.
    pub locks: Vec<Lockfile>,
    /// Build-logic Kotlin sources (for literal constants).
    pub kotlin: Vec<Text>,
    /// Convention / script plugins present (paths).
    pub plugin_scripts: Vec<String>,
    /// Every file that can give a value, as [`Judge`] reads them.
    pub files: std::sync::Arc<Vec<SourceFile>>,
}

/// Whether the Gradle facts pass reads `path`.
pub fn wants(path: &str) -> bool {
    let b = basename(path);
    b.ends_with(".gradle")
        || b.ends_with(".gradle.kts")
        || b.ends_with(".versions.toml")
        || b == "gradle.properties"
        || b == "gradle.lockfile"
        || b == "buildscript-gradle.lockfile"
        || is_logic_kotlin(path)
        || is_build_logic_source(path)
}

fn is_logic_kotlin(path: &str) -> bool {
    path.ends_with(".kt")
        && path
            .split('/')
            .any(|s| matches!(s, "buildSrc" | "build-logic" | "build-settings-logic"))
}

/// The files that [`Judge`] reads: none when no build script is there.
fn judged(files: &[SourceFile]) -> Vec<SourceFile> {
    let build = |f: &SourceFile| wants(&f.path) && script_kind(&f.path) == Some(ScriptKind::Build);
    if !files.iter().any(build) {
        return Vec::new();
    }
    let lock = |f: &SourceFile| f.path.ends_with(".lockfile");
    let files = files.iter().filter(|f| wants(&f.path) && !lock(f));
    files.cloned().collect()
}

impl GradleSnapshot {
    /// Read every Gradle input of `files`.
    pub fn from_files(snapshot: &SnapshotId, files: &[SourceFile], limits: &Limits) -> Self {
        let mut s = GradleSnapshot {
            snapshot: snapshot.clone(),
            scripts: Vec::new(),
            roots: Vec::new(),
            settings: Vec::new(),
            catalogs: Vec::new(),
            properties: Vec::new(),
            locks: Vec::new(),
            kotlin: Vec::new(),
            plugin_scripts: Vec::new(),
            files: std::sync::Arc::new(judged(files)),
        };
        for f in files {
            if !wants(&f.path) {
                continue;
            }
            let Ok(text) = std::str::from_utf8(&f.bytes) else {
                continue;
            };
            let text = text.strip_prefix('\u{FEFF}').unwrap_or(text);
            let t = Text {
                path: f.path.clone(),
                blob_oid: f.blob_oid.clone(),
                text: text.to_string(),
            };
            let b = basename(&f.path);
            if b.ends_with(".versions.toml") {
                if let Some(c) = parse_catalog(&f.path, &f.blob_oid, text, limits) {
                    s.catalogs.push(c);
                }
            } else if b == "gradle.properties" {
                s.properties.push(t);
            } else if b == "gradle.lockfile" || b == "buildscript-gradle.lockfile" {
                s.locks.push(parse_lockfile(
                    &f.path,
                    &f.blob_oid,
                    text,
                    limits.max_facts_per_file,
                ));
            } else if f.path.ends_with(".kt") {
                if is_logic_kotlin(&f.path) {
                    s.kotlin.push(t);
                }
            } else if !is_build_logic_source(&f.path) {
                match script_kind(&f.path) {
                    Some(ScriptKind::Build) => s.scripts.push(t),
                    Some(ScriptKind::Settings) => {
                        s.roots.push(dirname(&f.path).to_string());
                        s.settings.push(t);
                    }
                    Some(ScriptKind::Convention | ScriptKind::ScriptPlugin) => {
                        s.plugin_scripts.push(f.path.clone())
                    }
                    None => {}
                }
            }
        }
        s.scripts.sort_by(|a, b| a.path.cmp(&b.path));
        s.roots.sort();
        s.settings.sort_by(|a, b| a.path.cmp(&b.path));
        s.catalogs.sort_by(|a, b| a.path.cmp(&b.path));
        s
    }

    /// The build root of `path`: the nearest ancestor holding a settings
    /// script, else the snapshot root.
    fn root_of(&self, path: &str) -> String {
        // They are sorted.
        let is_root = |d: &&str| self.roots.binary_search_by(|r| r.as_str().cmp(d)).is_ok();
        let mut ups = crate::parser::ups(dirname(path));
        ups.find(is_root).unwrap_or("").to_string()
    }

    fn cite(&self, path: &str, line: Option<u32>, blob: &str) -> Cite {
        Cite::new(&self.snapshot, path, line, blob)
    }

    /// Facts of every build script of the snapshot. `maven` binds
    /// cross-repo platforms (Maven BOMs) at the exact version.
    pub fn resolve(
        &self,
        maven: Option<(&MavenCorpus<'_>, usize)>,
        limits: &Limits,
    ) -> Vec<ModuleFacts> {
        let judge = Judge::new(
            &self.files,
            &ParseInput {
                snapshot: &self.snapshot,
                files: &self.files,
                unread: &[],
                gitlinks: &[],
                symlinks: &[],
                superproject_url: "",
                limits,
            },
        );
        self.scripts
            .iter()
            .map(|s| self.resolve_script(s, maven, &judge, limits))
            .collect()
    }

    fn resolve_script(
        &self,
        script: &Text,
        maven: Option<(&MavenCorpus<'_>, usize)>,
        judge: &Judge<'_>,
        limits: &Limits,
    ) -> ModuleFacts {
        let root = self.root_of(&script.path);
        let dir = dirname(&script.path).to_string();
        let env = Env::new(self, judge, &root, &dir, limits);
        let mut reasons: BTreeSet<String> = BTreeSet::new();
        let mut inputs: BTreeSet<(String, String, String, String)> = BTreeSet::new();
        let snap = &self.snapshot;
        let input =
            |inputs: &mut BTreeSet<(String, String, String, String)>, path: &str, blob: &str| {
                inputs.insert((
                    snap.repo_id.clone(),
                    snap.ref_name.clone(),
                    path.to_string(),
                    blob.to_string(),
                ));
            };
        input(&mut inputs, &script.path, &script.blob_oid);
        for c in env.catalogs.values() {
            input(&mut inputs, &c.path, &c.blob_oid);
        }
        for (p, b, _) in &env.props {
            input(&mut inputs, p, b);
        }
        let parsed = scan(script, &env, self, limits);
        reasons.extend(parsed.reasons.iter().cloned());
        // Cross-project configuration in a script of this build's root or of
        // an ancestor project (an intermediate `subprojects {}` /
        // `allprojects {}`) lands on projects the facts do not attribute it
        // to.
        let ancestor = |d: &str| d == dir || d.is_empty() || dir.starts_with(&format!("{d}/"));
        for other in &self.scripts {
            if self.root_of(&other.path) == root
                && ancestor(dirname(&other.path))
                && other.path != script.path
            {
                let o = scan(
                    other,
                    &Env::new(self, judge, &root, &root, limits),
                    self,
                    limits,
                );
                if o.cross_project {
                    reasons.insert("cross_project_config".into());
                }
            }
        }
        if parsed.cross_project && dir != root || judge.is_reached(&script.path) {
            reasons.insert("cross_project_config".into());
        }
        // A precompiled convention plugin (`<id>.gradle(.kts)` under
        // `src/main/kotlin|groovy`) applied by id can add dependencies,
        // constraints and resolution rules the facts do not see.
        let convention_ids: BTreeSet<&str> = self
            .plugin_scripts
            .iter()
            .filter(|p| format!("/{p}").contains("/src/main/"))
            .filter_map(|p| {
                let b = basename(p);
                b.strip_suffix(".gradle.kts")
                    .or_else(|| b.strip_suffix(".gradle"))
            })
            .collect();
        if parsed
            .applied_plugins
            .iter()
            .any(|id| convention_ids.contains(id.as_str()))
        {
            reasons.insert("convention_plugin".into());
        }
        if parsed.script_plugin {
            reasons.insert("script_plugin".into());
        }

        let mut sources: Vec<Source> = Vec::new();
        let script_cite = self.cite(&script.path, None, &script.blob_oid);
        let lock = self
            .locks
            .iter()
            .find(|l| dirname(&l.path) == dir && !l.buildscript);
        // Gradle reads a lockfile only when dependency locking is enabled.
        // Without visible evidence in this build's scripts the lockfile is
        // not a build value (the declaration's lower bound still holds).
        let locking = |t: &Text| {
            t.text.contains("dependencyLocking") || t.text.contains("lockAllConfigurations")
        };
        let lock = match lock {
            Some(l)
                if !(locking(script)
                    || self
                        .scripts
                        .iter()
                        .any(|o| self.root_of(&o.path) == root && locking(o))) =>
            {
                input(&mut inputs, &l.path, &l.blob_oid);
                reasons.insert(format!("lockfile_without_locking {}", l.path));
                None
            }
            other => other,
        };
        let lock_seq = lock.map(|l| {
            input(&mut inputs, &l.path, &l.blob_oid);
            push_local(
                &mut sources,
                SourceKind::Lockfile,
                self.cite(&l.path, None, &l.blob_oid),
            )
        });
        let force_seq = (!parsed.forces.is_empty())
            .then(|| push_local(&mut sources, SourceKind::SelfModule, script_cite.clone()));
        let self_seq = push_local(&mut sources, SourceKind::SelfModule, script_cite.clone());

        // candidates by (name) for the self source, from declarations and
        // constraints.
        type Key = (String, Scope, Role);
        let mut facts: BTreeMap<Key, Fact> = BTreeMap::new();
        let mut self_cands: BTreeMap<String, Vec<Candidate>> = BTreeMap::new();
        let mut self_versions: BTreeMap<String, Vec<(ValueKind, String)>> = BTreeMap::new();
        let mut platforms: Vec<&Decl> = Vec::new();
        for d in &parsed.decls {
            if d.platform.is_some() {
                platforms.push(d);
                continue;
            }
            let at = self.cite(&script.path, Some(d.line), &script.blob_oid);
            let role = if d.constraint {
                Role::Constraint
            } else {
                Role::Direct
            };
            let key = (d.name.clone(), d.scope, role);
            facts.entry(key).or_insert_with(|| Fact {
                ecosystem: Ecosystem::Maven,
                name: d.name.clone(),
                scope: d.scope,
                condition: None,
                role,
                check: CheckKind::NoLock,
                combine: Combine::MaxLowerBound,
                declared_at: Some(at.clone()),
                candidates: Vec::new(),
                notes: Vec::new(),
            });
            if let Some(v) = &d.version {
                let mut hops = vec![Hop::noted(
                    if d.constraint {
                        "constraint"
                    } else {
                        "declares"
                    },
                    at,
                    d.config.clone(),
                )];
                hops.extend(v.hops.iter().cloned());
                let c = Candidate {
                    slot: Slot::Declared,
                    rank: self_seq,
                    tie: 0,
                    value: v.value.clone(),
                    kind: v.kind,
                    source: v.source.clone(),
                    reason: v.reason.clone(),
                    hops,
                    needs: Vec::new(),
                    unless: Vec::new(),
                    scope: None,
                };
                if let Some(val) = &v.value {
                    self_versions
                        .entry(d.name.clone())
                        .or_default()
                        .push((v.kind, val.clone()));
                }
                self_cands.entry(d.name.clone()).or_default().push(c);
                if !v.notes.is_empty() {
                    for f in facts.values_mut().filter(|f| f.name == d.name) {
                        f.notes.extend(v.notes.iter().cloned());
                    }
                }
            }
        }

        // Platforms, in declaration order.
        let mut platform_cands: BTreeMap<String, Vec<Candidate>> = BTreeMap::new();
        for d in platforms {
            let Some(p) = &d.platform else {
                continue;
            };
            let kind = if p.enforced {
                SourceKind::EnforcedPlatform
            } else {
                SourceKind::Platform
            };
            let cite = self.cite(&script.path, Some(d.line), &script.blob_oid);
            let seq = u32::try_from(sources.len()).unwrap_or(u32::MAX);
            match &p.target {
                PlatformTarget::Project(proj) => {
                    let pdir = project_dir(&root, proj);
                    let bom = self.scripts.iter().find(|s| {
                        dirname(&s.path) == pdir && script_kind(&s.path) == Some(ScriptKind::Build)
                    });
                    sources.push(Source {
                        seq,
                        kind,
                        blocking: p.enforced,
                        local: bom.is_some(),
                        ga: Some(proj.clone()),
                        version: None,
                        cite: cite.clone(),
                        publishers: Vec::new(),
                        under: None,
                        notes: Vec::new(),
                    });
                    let Some(bom) = bom else {
                        continue;
                    };
                    input(&mut inputs, &bom.path, &bom.blob_oid);
                    let benv = Env::new(self, judge, &root, dirname(&bom.path), limits);
                    let bp = scan(bom, &benv, self, limits);
                    for c in bp
                        .decls
                        .iter()
                        .filter(|c| c.constraint || c.platform.is_none())
                    {
                        let Some(v) = &c.version else {
                            continue;
                        };
                        let mut hops = vec![
                            Hop::new("platform", cite.clone()),
                            Hop::new(
                                "constraint",
                                self.cite(&bom.path, Some(c.line), &bom.blob_oid),
                            ),
                        ];
                        hops.extend(v.hops.iter().cloned());
                        let (value, vkind) = platform_value(v, p.enforced);
                        platform_cands
                            .entry(c.name.clone())
                            .or_default()
                            .push(Candidate {
                                slot: Slot::Declared,
                                rank: seq,
                                tie: 0,
                                value,
                                kind: vkind,
                                source: "platform".into(),
                                reason: v.reason.clone(),
                                hops,
                                needs: Vec::new(),
                                unless: Vec::new(),
                                scope: None,
                            });
                    }
                }
                PlatformTarget::Coord {
                    group,
                    artifact,
                    version,
                } => {
                    let (pubs, more): (Vec<(usize, Publisher, ModuleFacts)>, bool) =
                        match (maven, version) {
                            (Some((mc, si)), Some(v)) if v.kind != ValueKind::Unresolved => {
                                let raw = v.value.as_deref().unwrap_or("");
                                let raw = raw.trim_start_matches(">=");
                                mc.platform_publishers(group, artifact, raw, si)
                            }
                            _ => (Vec::new(), false),
                        };
                    let vlabel = version
                        .as_ref()
                        .and_then(|v| v.value.clone())
                        .map(|v| v.trim_start_matches(">=").to_string());
                    sources.push(Source {
                        seq,
                        kind,
                        blocking: p.enforced,
                        local: false,
                        ga: Some(format!("{group}:{artifact}")),
                        version: vlabel.clone(),
                        cite: cite.clone(),
                        publishers: pubs.iter().map(|(_, p, _)| p.clone()).collect(),
                        under: None,
                        notes: if more {
                            vec![super::PUBLISHER_CAP.into()]
                        } else {
                            Vec::new()
                        },
                    });
                    if more {
                        reasons.insert(format!(
                            "tie_cap {group}:{artifact}:{}",
                            vlabel.as_deref().unwrap_or("?")
                        ));
                    }
                    for (t0, (_, publ, bom)) in pubs.iter().enumerate() {
                        let tie = u32::try_from(t0 + 1).unwrap_or(u32::MAX);
                        for (path, blob) in bom
                            .inputs
                            .iter()
                            .filter(|i| i.0 == publ.repo_id && i.1 == publ.ref_name)
                            .map(|i| (&i.2, &i.3))
                        {
                            inputs.insert((
                                publ.repo_id.clone(),
                                publ.ref_name.clone(),
                                path.clone(),
                                blob.clone(),
                            ));
                        }
                        // Only the content inside the BOM's own snapshot:
                        // selecting with nothing visible stops at every
                        // corpus parent or import, whoever the principal is.
                        for f in bom.facts.iter().filter(|f| f.role == Role::Managed) {
                            let Some(sel) = select(&bom.sources, f, Slot::Build, &|_, _| false)
                            else {
                                continue;
                            };
                            if sel.kind == ValueKind::Unresolved {
                                continue;
                            }
                            let mut hops = vec![Hop::new("platform", cite.clone())];
                            hops.extend(sel.hops.iter().cloned());
                            let (value, vkind) = match (&sel.value, p.enforced) {
                                (Some(v), true) => (Some(v.clone()), sel.kind),
                                (Some(v), false) if sel.kind == ValueKind::Exact => {
                                    (Some(format!(">={v}")), ValueKind::Range)
                                }
                                (v, _) => (v.clone(), sel.kind),
                            };
                            platform_cands
                                .entry(f.name.clone())
                                .or_default()
                                .push(Candidate {
                                    slot: Slot::Declared,
                                    rank: seq,
                                    tie,
                                    value,
                                    kind: vkind,
                                    source: "platform".into(),
                                    reason: None,
                                    hops,
                                    needs: Vec::new(),
                                    unless: Vec::new(),
                                    scope: None,
                                });
                        }
                        // The BOM's own corpus parents / imports are unknown
                        // to this pass: a nested unknown source after it.
                        if let Some(nested) = bom.sources.iter().find(|s| !s.local) {
                            let nseq = u32::try_from(sources.len()).unwrap_or(u32::MAX);
                            sources.push(Source {
                                seq: nseq,
                                kind,
                                blocking: p.enforced,
                                local: false,
                                ga: nested.ga.clone(),
                                version: nested.version.clone(),
                                cite: nested.cite.clone(),
                                publishers: Vec::new(),
                                under: Some((seq, tie)),
                                notes: Vec::new(),
                            });
                        }
                    }
                }
            }
        }

        // Version-less `kotlin("x")` (agent-tools §5.3): after every other
        // source, so a lock, force, constraint or platform decides first.
        // `coreLibrariesVersion` wins over the plugin version; the plugin
        // version (`kgp_default`, [T]) only for the stdlib / test / reflect
        // family. Everything read is local content (this build's own
        // scripts, settings and catalog), visible exactly when the module is.
        let kdefault: BTreeSet<String> = parsed
            .decls
            .iter()
            .filter(|d| d.kotlin_default)
            .map(|d| d.name.clone())
            .collect();
        let mut kotlin_cands: BTreeMap<String, Vec<Candidate>> = BTreeMap::new();
        if !kdefault.is_empty() {
            let mut kgp = parsed.kgp.clone();
            let mut core = parsed.core_libs.clone();
            let root_env = Env::new(self, judge, &root, &root, limits);
            if dir != root {
                if let Some(rs) = self.scripts.iter().find(|o| {
                    dirname(&o.path) == root && script_kind(&o.path) == Some(ScriptKind::Build)
                }) {
                    input(&mut inputs, &rs.path, &rs.blob_oid);
                    let o = scan(rs, &root_env, self, limits);
                    kgp.extend(o.kgp);
                    core.extend(o.core_libs);
                }
            }
            for st in self.settings.iter().filter(|t| dirname(&t.path) == root) {
                input(&mut inputs, &st.path, &st.blob_oid);
                kgp.extend(scan(st, &root_env, self, limits).kgp);
            }
            let kseq = push_local(&mut sources, SourceKind::SelfModule, script_cite.clone());
            let cand = |value: Option<String>, source: &str, hops: Vec<Hop>| {
                let (value, kind, reason) = match value {
                    Some(v) => (Some(format!(">={v}")), ValueKind::Range, None),
                    None => (
                        None,
                        ValueKind::Unresolved,
                        Some(format!("unevaluated_expression {source}")),
                    ),
                };
                Candidate {
                    slot: Slot::Declared,
                    rank: kseq,
                    tie: 0,
                    value,
                    kind,
                    source: source.into(),
                    reason,
                    hops,
                    needs: Vec::new(),
                    unless: Vec::new(),
                    scope: None,
                }
            };
            let unresolved = |reason: String, hops: Vec<Hop>| Candidate {
                slot: Slot::Declared,
                rank: kseq,
                tie: 0,
                value: None,
                kind: ValueKind::Unresolved,
                source: "kgp_default".into(),
                reason: Some(reason),
                hops,
                needs: Vec::new(),
                unless: Vec::new(),
                scope: None,
            };
            for name in &kdefault {
                let x = name
                    .strip_prefix("org.jetbrains.kotlin:kotlin-")
                    .unwrap_or("");
                // A contributor in this snapshot (a constraint, a catalog
                // or a project platform) answers without the default; a
                // cross-repo platform never decides whether the default is
                // added, so a hidden one cannot change the answer.
                let local = self_cands.contains_key(name)
                    || platform_cands
                        .get(name)
                        .is_some_and(|cs| cs.iter().any(|c| c.tie == 0));
                let mut cs = Vec::new();
                if !core.is_empty() {
                    for k in &core {
                        cs.push(cand(
                            k.value.clone(),
                            "core_libraries_version",
                            k.hops.clone(),
                        ));
                    }
                } else if kgp.is_empty() {
                    if !local {
                        cs.push(unresolved("kotlin_plugin_version".into(), Vec::new()));
                    }
                } else if kgp_family(x) {
                    for k in &kgp {
                        cs.push(cand(k.value.clone(), "kgp_default", k.hops.clone()));
                    }
                } else if !local {
                    let vs: BTreeSet<&str> =
                        kgp.iter().filter_map(|k| k.value.as_deref()).collect();
                    let hops = kgp.iter().flat_map(|k| k.hops.iter().cloned()).collect();
                    cs.push(unresolved(
                        format!(
                            "kgp_default_unverified {}",
                            vs.into_iter().collect::<Vec<_>>().join(",")
                        ),
                        hops,
                    ));
                }
                kotlin_cands.insert(name.clone(), cs);
            }
        }

        // Lockfile values (build slot only).
        let mut lock_vals: BTreeMap<String, Vec<&LockLine>> = BTreeMap::new();
        if let Some(l) = lock {
            for ll in &l.lines {
                lock_vals.entry(ll.name.clone()).or_default().push(ll);
            }
        }

        // Managed facts: platform entries and force rules.
        let mut managed: BTreeSet<String> = platform_cands.keys().cloned().collect();
        for fr in &parsed.forces {
            if let (Some(g), Some(a)) = (&fr.group, &fr.name) {
                managed.insert(format!("{g}:{a}"));
            }
        }
        // Budgeted per owner (the script's own content, or one platform
        // publisher), as for Maven: a hidden platform's entries never push
        // a visible one's out.
        let mut n = 0usize;
        let mut per_owner: BTreeMap<Option<(u32, u32)>, usize> = BTreeMap::new();
        for name in managed {
            let owners: BTreeSet<Option<(u32, u32)>> = platform_cands
                .get(&name)
                .map(|cs| {
                    cs.iter()
                        .map(|c| (c.tie > 0).then_some((c.rank, c.tie)))
                        .collect()
                })
                .unwrap_or_else(|| [None].into_iter().collect());
            let open: Vec<Option<(u32, u32)>> = owners
                .iter()
                .copied()
                .filter(|o| per_owner.get(o).copied().unwrap_or(0) < MAX_GRADLE_FACTS)
                .collect();
            if open.is_empty() {
                for o in owners {
                    match o {
                        None => {
                            reasons.insert("managed_cap".into());
                        }
                        Some((seq, tie)) => {
                            if let Some(p) = sources
                                .iter_mut()
                                .find(|s| s.seq == seq)
                                .and_then(|s| s.publishers.get_mut((tie as usize).checked_sub(1)?))
                            {
                                if !p.notes.iter().any(|x| x == "managed_cap") {
                                    p.notes.push("managed_cap".into());
                                }
                            }
                        }
                    }
                }
                continue;
            }
            n += 1;
            if n > super::maven::MAX_MANAGED_TOTAL {
                reasons.insert("corpus_cap".into());
                break;
            }
            for o in open {
                *per_owner.entry(o).or_insert(0) += 1;
            }
            facts
                .entry((name.clone(), Scope::Compile, Role::Managed))
                .or_insert_with(|| Fact {
                    ecosystem: Ecosystem::Maven,
                    name: name.clone(),
                    scope: Scope::Compile,
                    condition: None,
                    role: Role::Managed,
                    check: CheckKind::NoLock,
                    combine: Combine::MaxLowerBound,
                    declared_at: None,
                    candidates: Vec::new(),
                    notes: Vec::new(),
                });
        }

        // Lock-only facts: every locked coordinate the script does not
        // declare (a managed one included: a managed fact exists only
        // through its platform, so it never carries the lock).
        let declared: BTreeSet<String> = facts
            .keys()
            .filter(|k| k.2 != Role::Managed)
            .map(|k| k.0.clone())
            .collect();
        if let Some(l) = lock {
            let mut n = 0usize;
            for ll in &l.lines {
                if declared.contains(&ll.name) {
                    continue;
                }
                n += 1;
                if n > MAX_GRADLE_FACTS {
                    reasons.insert("lock_cap".into());
                    break;
                }
                let scope = lock_scope(&ll.confs.join(","), false);
                facts
                    .entry((ll.name.clone(), scope, Role::LockOnly))
                    .or_insert_with(|| Fact {
                        ecosystem: Ecosystem::Maven,
                        name: ll.name.clone(),
                        scope,
                        condition: Some(format!("lock:{}", ll.confs.join(","))),
                        role: Role::LockOnly,
                        check: CheckKind::LockOnly,
                        combine: Combine::First,
                        declared_at: None,
                        candidates: Vec::new(),
                        notes: Vec::new(),
                    });
            }
        }

        // Fill candidates.
        let lock_cite = |ll: &LockLine| {
            lock.map(|l| self.cite(&l.path, Some(ll.line), &l.blob_oid))
                .unwrap_or_else(|| script_cite.clone())
        };
        for ((name, scope, role), f) in facts.iter_mut() {
            let mut cands: Vec<Candidate> = Vec::new();
            // Lock. Not on a managed fact: it must exist only through its
            // platform or force rule, or a hidden platform's management
            // would show as a fact of its own.
            let lock_here = if *role == Role::Managed {
                None
            } else {
                lock_seq
            };
            if let (Some(seq), Some(lines)) = (lock_here, lock_vals.get(name)) {
                // Only a line locked for this scope's configurations: a
                // coordinate locked elsewhere says nothing about this one.
                let pick = if *role == Role::LockOnly {
                    let cond = f.condition.as_deref().and_then(|c| c.strip_prefix("lock:"));
                    lines
                        .iter()
                        .copied()
                        .find(|ll| Some(ll.confs.join(",").as_str()) == cond)
                } else {
                    lock_pick(lines, *scope)
                };
                if pick.is_none() {
                    f.notes.push("not_locked_for_scope".into());
                }
                if let Some(ll) = pick {
                    let distinct: BTreeSet<&str> =
                        lines.iter().map(|l| l.version.as_str()).collect();
                    if distinct.len() > 1 {
                        f.notes.push(format!(
                            "lock_differs_by_configuration {}",
                            distinct.into_iter().collect::<Vec<_>>().join(",")
                        ));
                    }
                    cands.push(Candidate {
                        slot: Slot::Build,
                        rank: seq,
                        tie: 0,
                        value: Some(ll.version.clone()),
                        kind: ValueKind::Exact,
                        source: "lockfile".into(),
                        reason: None,
                        hops: vec![Hop::noted("lock", lock_cite(ll), ll.confs.join(","))],
                        needs: Vec::new(),
                        unless: Vec::new(),
                        scope: None,
                    });
                }
            }
            if *role == Role::LockOnly {
                f.candidates = cands;
                continue;
            }
            // Force.
            if let Some(seq) = force_seq {
                for fr in &parsed.forces {
                    if fr.matches(name) {
                        let mut both = slots(Candidate {
                            slot: Slot::Declared,
                            rank: seq,
                            tie: 0,
                            value: Some(fr.version.clone()),
                            kind: ValueKind::Exact,
                            source: "force".into(),
                            reason: None,
                            hops: vec![Hop::new(
                                "force",
                                self.cite(&script.path, Some(fr.line), &script.blob_oid),
                            )],
                            needs: Vec::new(),
                            unless: Vec::new(),
                            scope: None,
                        });
                        cands.append(&mut both);
                    }
                }
            }
            // Self (declarations and constraints of the script); not on a
            // managed fact, for the same reason as the lock.
            if *role != Role::Managed {
                for c in self_cands.get(name).into_iter().flatten() {
                    cands.extend(slots(c.clone()));
                }
            }
            for c in platform_cands.get(name).into_iter().flatten() {
                cands.extend(slots(c.clone()));
            }
            if *role == Role::Direct {
                for c in kotlin_cands.get(name).into_iter().flatten() {
                    cands.extend(slots(c.clone()));
                }
            }
            // Check: the lock against the script's own declaration only
            // (local content, so it can never reflect a hidden platform).
            f.check = match (lock_seq.is_some(), lock_vals.get(name)) {
                (false, _) => CheckKind::NoLock,
                (true, None) => {
                    f.notes.push("not_in_lockfile".into());
                    CheckKind::NoLock
                }
                (true, Some(lines)) => match lock_pick(lines, f.scope) {
                    Some(ll) => check_lock(&ll.version, self_versions.get(name).map(Vec::as_slice)),
                    None => CheckKind::NoLock,
                },
            };
            f.candidates = cands;
        }
        let mut facts: Vec<Fact> = facts.into_values().collect();
        for f in &mut facts {
            f.candidates.sort_by(|a, b| {
                (a.slot, a.rank, a.tie, &a.value).cmp(&(b.slot, b.rank, b.tie, &b.value))
            });
            f.candidates.dedup();
            f.notes.sort();
            f.notes.dedup();
        }
        ModuleFacts {
            snapshot: self.snapshot.clone(),
            manifest_path: script.path.clone(),
            sources,
            facts,
            reasons: reasons.into_iter().collect(),
            inputs: inputs.into_iter().collect(),
        }
    }
}

fn push_local(sources: &mut Vec<Source>, kind: SourceKind, cite: Cite) -> u32 {
    let seq = u32::try_from(sources.len()).unwrap_or(u32::MAX);
    sources.push(Source {
        seq,
        kind,
        blocking: true,
        local: true,
        ga: None,
        version: None,
        cite,
        publishers: Vec::new(),
        under: None,
        notes: Vec::new(),
    });
    seq
}

/// A declared-slot candidate in both slots (Gradle `build` = `declared`
/// unless a lockfile covers the key).
fn slots(c: Candidate) -> Vec<Candidate> {
    let mut b = c.clone();
    b.slot = Slot::Build;
    let mut d = c;
    d.slot = Slot::Declared;
    vec![b, d]
}

/// The lock line of a coordinate for `scope`'s configurations, if any.
fn lock_pick<'l>(lines: &[&'l LockLine], scope: Scope) -> Option<&'l LockLine> {
    let want = lock_confs(scope);
    lines
        .iter()
        .copied()
        .find(|ll| ll.confs.iter().any(|c| want.contains(&c.as_str())))
}

/// Resolvable configurations a lockfile lists for a declared scope.
fn lock_confs(scope: Scope) -> &'static [&'static str] {
    match scope {
        Scope::Compile | Scope::Provided | Scope::Optional => {
            &["compileClasspath", "runtimeClasspath"]
        }
        Scope::Runtime => &["runtimeClasspath"],
        Scope::Test => &["testCompileClasspath", "testRuntimeClasspath"],
        Scope::Build => &["annotationProcessor", "kapt"],
        _ => &[],
    }
}

fn check_lock(locked: &str, declared: Option<&[(ValueKind, String)]>) -> CheckKind {
    let Some(decl) = declared.filter(|d| !d.is_empty()) else {
        return CheckKind::Agree;
    };
    let Some(lv) = Version::read(Scheme::Gradle, locked) else {
        return CheckKind::LockUnchecked;
    };
    let mut read = true;
    let mut equal = true;
    for (k, v) in decl {
        let bare = v.trim_start_matches(">=");
        let order = Version::read(Scheme::Gradle, bare).and_then(|dv| lv.order(&dv));
        match (k, order) {
            (ValueKind::Exact, Some(o)) if o != Ordering::Equal => {
                return CheckKind::LockOutsideDeclared;
            }
            (ValueKind::Exact, Some(_)) => {}
            (ValueKind::Range, Some(o)) if v.starts_with(">=") => {
                if o == Ordering::Less {
                    return CheckKind::LockOutsideDeclared;
                }
                equal &= o == Ordering::Equal;
            }
            // `[1.0,2.0)`, `1.+`: not compared here.
            _ => read = false,
        }
    }
    if !read {
        CheckKind::LockUnchecked
    } else if equal {
        CheckKind::Agree
    } else {
        CheckKind::LockWithinRange
    }
}

fn platform_value(v: &VersionInfo, enforced: bool) -> (Option<String>, ValueKind) {
    match (&v.value, v.kind, enforced) {
        (Some(x), ValueKind::Range, true) => (
            Some(x.trim_start_matches(">=").to_string()),
            ValueKind::Exact,
        ),
        (x, k, _) => (x.clone(), k),
    }
}

/// `:a:b` -> `<root>/a/b` (Gradle's default project directory).
fn project_dir(root: &str, proj: &str) -> String {
    let rel = proj.trim_start_matches(':').replace(':', "/");
    join(root, &rel).unwrap_or(rel)
}

// ---------------------------------------------------------------- env

/// A `gradle.properties`: path, blob, key -> (value, line).
type PropsFile = (String, String, HashMap<String, (String, u32)>);

/// What a script can refer to: catalogs, properties, build-logic constants.
struct Env<'s> {
    /// By the name that the settings give them.
    catalogs: BTreeMap<String, &'s Catalog>,
    /// `(path, blob, key -> (value, line))`, project dir first.
    props: Vec<PropsFile>,
    /// `Versions.x` / `x` -> (value, cite).
    consts: HashMap<String, (String, Cite)>,
    judge: &'s Judge<'s>,
    snapshot: &'s SnapshotId,
    max_depth: usize,
}

impl<'s> Env<'s> {
    fn new(
        s: &'s GradleSnapshot,
        judge: &'s Judge<'s>,
        root: &str,
        dir: &str,
        limits: &Limits,
    ) -> Self {
        let of = judge.catalogs(dir).into_iter();
        let catalogs = of
            .filter_map(|(name, path)| {
                // They are in the order of their paths.
                let at = s.catalogs.binary_search_by(|c| c.path.as_str().cmp(path));
                Some((name.to_string(), s.catalogs.get(at.ok()?)?))
            })
            .collect();
        let mut props = Vec::new();
        for d in [dir, root] {
            let want = if d.is_empty() {
                "gradle.properties".to_string()
            } else {
                format!("{d}/gradle.properties")
            };
            if props.iter().any(|(p, _, _)| *p == want) {
                continue;
            }
            if let Some(t) = s.properties.iter().find(|t| t.path == want) {
                let lines = property_lines(&t.text);
                let vals = crate::jvm::gradle::parse_properties(&t.text);
                let m = vals
                    .into_iter()
                    .map(|(k, v)| {
                        let l = lines.get(&k).copied().unwrap_or(1);
                        (k, (v, l))
                    })
                    .collect();
                props.push((t.path.clone(), t.blob_oid.clone(), m));
            }
        }
        let mut consts: HashMap<String, (String, Cite)> = HashMap::new();
        // Those that two files give another value.
        let mut two: BTreeSet<String> = BTreeSet::new();
        for k in &s.kotlin {
            let under_root = root.is_empty() || k.path.starts_with(&format!("{root}/"));
            if !under_root {
                continue;
            }
            for (name, v, line) in kotlin_consts(&k.text, limits.max_nesting) {
                if consts.get(&name).is_some_and(|c| c.0 != v) {
                    two.insert(name.clone());
                }
                consts
                    .entry(name)
                    .or_insert((v, Cite::new(&s.snapshot, &k.path, Some(line), &k.blob_oid)));
            }
        }
        consts.retain(|name, _| !two.contains(name));
        Env {
            catalogs,
            props,
            consts,
            judge,
            snapshot: &s.snapshot,
            max_depth: limits.max_indirection,
        }
    }

    fn catalog(&self, name: &str) -> Option<&'s Catalog> {
        self.catalogs.get(name).copied()
    }
}

/// Literal string constants of build-logic Kotlin: `const val x = "1"` /
/// `val x = "1"` at top level (`x`) or in an `object O { }` (`O.x`).
fn kotlin_consts(text: &str, max_nesting: usize) -> Vec<(String, String, u32)> {
    let toks = lex(text, true, max_nesting);
    let m = matching(&toks);
    let mut out = Vec::new();
    // (object name, close index) stack.
    let mut objs: Vec<(String, usize)> = Vec::new();
    let mut depth_close: Vec<usize> = Vec::new();
    let mut i = 0;
    while let Some(t) = toks.get(i) {
        while objs.last().is_some_and(|(_, c)| i > *c) {
            objs.pop();
        }
        while depth_close.last().is_some_and(|c| i > *c) {
            depth_close.pop();
        }
        if t.is_id("object") {
            if let (Some(n), Some(open)) = (toks.get(i + 1), toks.get(i + 2)) {
                if n.kind == Kind::Ident && open.is_p('{') {
                    if let Some(&c) = m.get(i + 2).filter(|c| **c != NO_MATCH) {
                        objs.push((n.text.clone(), c));
                        i += 3;
                        continue;
                    }
                }
            }
        }
        if t.is_p('{') && !objs.iter().any(|(_, c)| m.get(i) == Some(c)) {
            if let Some(&c) = m.get(i).filter(|c| **c != NO_MATCH) {
                depth_close.push(c);
            }
        }
        if t.is_id("val") && depth_close.is_empty() {
            let (n, eq, v) = (toks.get(i + 1), toks.get(i + 2), toks.get(i + 3));
            if let (Some(n), Some(eq), Some(v)) = (n, eq, v) {
                if n.kind == Kind::Ident
                    && eq.is_p('=')
                    && v.kind == Kind::Str
                    && !v.text.contains('$')
                {
                    let name = match objs.last() {
                        Some((o, _)) => format!("{o}.{}", n.text),
                        None => n.text.clone(),
                    };
                    out.push((name, v.text.clone(), v.line));
                }
            }
        }
        i += 1;
    }
    out
}

// ---------------------------------------------------------------- scan

/// A resolved version as written.
#[derive(Debug, Clone, PartialEq, Eq)]
struct VersionInfo {
    value: Option<String>,
    kind: ValueKind,
    source: String,
    reason: Option<String>,
    hops: Vec<Hop>,
    notes: Vec<String>,
}

/// A `prefer` with no `require` / `strictly`: Gradle's weakest opinion. It
/// adds no requirement and yields to any other one, lower ones included, so
/// it bounds nothing.
fn prefer_only(mut v: VersionInfo) -> VersionInfo {
    if v.kind != ValueKind::Unresolved {
        let p = v.value.take().unwrap_or_default();
        v.reason = Some(format!("prefer_only {}", p.trim_start_matches(">=")));
        v.kind = ValueKind::Unresolved;
    }
    v
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum PlatformTarget {
    Project(String),
    Coord {
        group: String,
        artifact: String,
        version: Option<VersionInfo>,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct PlatformDecl {
    enforced: bool,
    target: PlatformTarget,
}

/// One dependency or constraint statement.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Decl {
    name: String,
    config: String,
    scope: Scope,
    constraint: bool,
    line: u32,
    version: Option<VersionInfo>,
    platform: Option<PlatformDecl>,
    /// A version-less `kotlin("x")` (agent-tools §5.3): its default comes
    /// from `coreLibrariesVersion` or the Kotlin Gradle plugin version.
    kotlin_default: bool,
}

/// A Kotlin Gradle plugin (KGP) version statement, or a literal
/// `coreLibrariesVersion` (agent-tools §5.3).
#[derive(Debug, Clone, PartialEq, Eq)]
struct KotlinVersion {
    /// The literal version; `None`: written but not a literal.
    value: Option<String>,
    /// Hops that supplied it (the statement, then any template or catalog).
    hops: Vec<Hop>,
}

/// A `force` / literal `eachDependency` rule.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Force {
    group: Option<String>,
    name: Option<String>,
    version: String,
    line: u32,
}

impl Force {
    fn matches(&self, coord: &str) -> bool {
        let (g, a) = coord.split_once(':').unwrap_or((coord, ""));
        self.group.as_deref().is_none_or(|x| x == g) && self.name.as_deref().is_none_or(|x| x == a)
    }
}

#[derive(Debug, Default)]
struct Scanned {
    decls: Vec<Decl>,
    forces: Vec<Force>,
    reasons: BTreeSet<String>,
    cross_project: bool,
    applied_plugins: Vec<String>,
    /// `apply(from = ...)` / `apply from: ...`: a script the facts do not
    /// follow.
    script_plugin: bool,
    /// Kotlin Gradle plugin versions this script states.
    kgp: Vec<KotlinVersion>,
    /// `coreLibrariesVersion = "V"` statements.
    core_libs: Vec<KotlinVersion>,
}

#[derive(Debug, Clone, Copy, Default)]
struct Ctx {
    deps: bool,
    constraints: bool,
    buildscript: bool,
    resolution: bool,
    /// In the `dependencyManagement` of the Spring plugin, whose entries give a
    /// version and are no use.
    managed: bool,
}

const NOT_CONFIG: &[&str] = &[
    "val",
    "var",
    "def",
    "if",
    "else",
    "for",
    "while",
    "when",
    "return",
    "throw",
    "try",
    "exclude",
    "because",
    "version",
    "println",
    "print",
    "require",
    "check",
    "error",
    "listOf",
    "setOf",
    "mapOf",
    "arrayOf",
    "apply",
    "fun",
    "import",
    "logger",
    "platform",
    "enforcedPlatform",
    "project",
    "files",
    "fileTree",
    "add",
    "attributes",
    "capabilities",
    "components",
    "modules",
    "testFixtures",
    "kotlin",
    "gradleApi",
    "localGroovy",
    "gradleTestKit",
];

struct Scanner<'a> {
    toks: Vec<Tok>,
    m: Vec<usize>,
    env: &'a Env<'a>,
    script: &'a Text,
    vars: HashMap<String, (String, u32)>,
    /// The names that a script gives a value more than once, or in a way
    /// that is not read. Only looked at in a script of no project.
    changed: BTreeSet<String>,
    /// The first token of the statement that is read.
    at: std::cell::Cell<usize>,
    out: Scanned,
    kotlin: bool,
}

fn scan(script: &Text, env: &Env<'_>, _s: &GradleSnapshot, limits: &Limits) -> Scanned {
    let kotlin = script.path.ends_with(".kts");
    let toks = lex(&script.text, kotlin, limits.max_nesting);
    let m = matching(&toks);
    let mut sc = Scanner {
        toks,
        m,
        env,
        script,
        vars: HashMap::new(),
        changed: BTreeSet::new(),
        at: std::cell::Cell::new(0),
        out: Scanned::default(),
        kotlin,
    };
    sc.collect_vars();
    if !env.judge.has(&script.path) {
        sc.changed = sc.changed_names();
    }
    sc.out.script_plugin = sc.toks.windows(3).any(|w| {
        w.first().is_some_and(|t| t.is_id("apply")) && w.iter().skip(1).any(|t| t.is_id("from"))
    });
    let n = sc.toks.len();
    sc.walk(0, n, Ctx::default(), 0);
    sc.kotlin_versions();
    sc.out
}

/// Whether module `kotlin-<x>` is in the family whose version-less
/// `kotlin("x")` follows the Kotlin Gradle plugin version (agent-tools
/// §5.3, [T]): the standard library, test and reflect artifacts.
fn kgp_family(x: &str) -> bool {
    x.starts_with("stdlib") || x.starts_with("test") || x == "reflect" || x == "annotations-common"
}

/// Kotlin Gradle plugin artifact (`buildscript` classpath).
const KGP_ARTIFACT: &str = "org.jetbrains.kotlin:kotlin-gradle-plugin";

impl Scanner<'_> {
    fn tok(&self, i: usize) -> Option<&Tok> {
        self.toks.get(i)
    }

    fn close(&self, i: usize) -> Option<usize> {
        self.m.get(i).copied().filter(|c| *c != NO_MATCH && *c > i)
    }

    /// `val|var|def x [: T] = "lit"`, `ext.x = "lit"`, `ext["x"] = "lit"`,
    /// `extra["x"] = "lit"`, and `x = "lit"` inside `ext { }`.
    fn collect_vars(&mut self) {
        let mut ext_close: Option<usize> = None;
        for i in 0..self.toks.len() {
            let Some(t) = self.toks.get(i) else {
                break;
            };
            if ext_close.is_some_and(|c| i > c) {
                ext_close = None;
            }
            if (t.is_id("ext") || t.is_id("extra")) && self.tok(i + 1).is_some_and(|x| x.is_p('{'))
            {
                ext_close = self.close(i + 1);
                continue;
            }
            let lit_at = |k: usize| -> Option<(String, u32)> {
                let v = self.toks.get(k)?;
                (v.kind == Kind::Str).then(|| (v.text.clone(), v.line))
            };
            if t.is_id("val") || t.is_id("var") || t.is_id("def") {
                let Some(n) = self.tok(i + 1).filter(|n| n.kind == Kind::Ident) else {
                    continue;
                };
                let mut k = i + 2;
                if self.tok(k).is_some_and(|x| x.is_p(':')) {
                    k += 2;
                }
                if self.tok(k).is_some_and(|x| x.is_p('='))
                    && !self.tok(k + 1).is_some_and(|x| x.is_p('='))
                {
                    if let Some(v) = lit_at(k + 1) {
                        self.vars.insert(n.text.clone(), v);
                    }
                }
                continue;
            }
            if (t.is_id("ext") || t.is_id("extra")) && self.tok(i + 1).is_some_and(|x| x.is_p('.'))
            {
                if let (Some(n), Some(eq)) = (self.tok(i + 2), self.tok(i + 3)) {
                    if n.kind == Kind::Ident && eq.is_p('=') {
                        if let Some(v) = lit_at(i + 4) {
                            self.vars.insert(n.text.clone(), v);
                        }
                    }
                }
                continue;
            }
            if (t.is_id("ext") || t.is_id("extra")) && self.tok(i + 1).is_some_and(|x| x.is_p('['))
            {
                if let (Some(n), Some(cl), Some(eq)) =
                    (self.tok(i + 2), self.tok(i + 3), self.tok(i + 4))
                {
                    if n.kind == Kind::Str && cl.is_p(']') && eq.is_p('=') {
                        if let Some(v) = lit_at(i + 5) {
                            self.vars.insert(n.text.clone(), v);
                        }
                    }
                }
                continue;
            }
            if ext_close.is_some() && t.kind == Kind::Ident {
                let prev_ok = i == 0
                    || self
                        .tok(i - 1)
                        .is_some_and(|p| p.is_p('{') || p.line < t.line || p.is_p(';'));
                if prev_ok && self.tok(i + 1).is_some_and(|x| x.is_p('=')) {
                    if let Some(v) = lit_at(i + 2) {
                        self.vars.insert(t.text.clone(), v);
                    }
                }
            }
        }
    }

    /// See [`Scanner::changed`].
    fn changed_names(&self) -> BTreeSet<String> {
        let mut given: BTreeMap<&str, usize> = BTreeMap::new();
        for (i, t) in self.toks.iter().enumerate() {
            let next = |k: usize, c: char| self.tok(i + k).is_some_and(|x| x.is_p(c));
            let sign = ['+', '-', '*'].iter().any(|&c| next(1, c)) && next(2, '=');
            let equal = next(1, '=') && !next(2, '=');
            let index = next(1, ']') && next(2, '=') && !next(3, '=');
            // `ext.set("x", v)`.
            let set = t.kind == Kind::Str && next(1, ',');
            if t.kind != Kind::Punct && (sign || equal || index || set) {
                *given.entry(&t.text).or_insert(0) += 1 + usize::from(sign);
            }
        }
        let many = given.into_iter().filter(|(_, n)| *n > 1);
        many.map(|(name, _)| name.to_string()).collect()
    }

    /// The identifier chain ending at `j` going forward from `i`.
    fn chain_end(&self, i: usize) -> (usize, String) {
        let mut j = i;
        let mut s = self.tok(i).map(|t| t.text.clone()).unwrap_or_default();
        while self.tok(j + 1).is_some_and(|t| t.is_p('.'))
            && self.tok(j + 2).is_some_and(|t| t.kind == Kind::Ident)
        {
            j += 2;
            s.push('.');
            s.push_str(self.tok(j).map(|t| t.text.as_str()).unwrap_or(""));
        }
        (j, s)
    }

    fn walk(&mut self, lo: usize, hi: usize, ctx: Ctx, depth: usize) {
        if depth > 64 {
            self.out.reasons.insert("nesting_cap".into());
            return;
        }
        let mut i = lo;
        while i < hi {
            let Some(t) = self.tok(i).cloned() else {
                break;
            };
            if t.kind != Kind::Ident {
                i += 1;
                continue;
            }
            self.at.set(i);
            // A chain preceded by `.` is a member access we already saw.
            if i > 0 && self.tok(i - 1).is_some_and(|p| p.is_p('.')) {
                i += 1;
                continue;
            }
            let (j, chain) = self.chain_end(i);
            let name = self.tok(j).map(|t| t.text.clone()).unwrap_or_default();
            let next = self.tok(j + 1).cloned();
            match next {
                Some(n) if n.is_p('{') => {
                    let Some(close) = self.close(j + 1) else {
                        i = j + 1;
                        continue;
                    };
                    self.block(&name, &chain, j + 2, close, ctx, depth, t.line);
                    i = close + 1;
                }
                Some(n) if n.is_p('(') => {
                    let Some(close) = self.close(j + 1) else {
                        i = j + 1;
                        continue;
                    };
                    let closure = self
                        .tok(close + 1)
                        .filter(|x| x.is_p('{'))
                        .and_then(|_| self.close(close + 1).map(|c| (close + 2, c)));
                    let after = closure.map_or(close + 1, |(_, c)| c + 1);
                    if name == "force" && (ctx.resolution || chain.contains("resolutionStrategy")) {
                        let args = call_args(&self.toks, &self.m, j)
                            .map(|a| a.0)
                            .unwrap_or_default();
                        self.force(&args, t.line);
                    } else if ctx.deps && i == j && !NOT_CONFIG.contains(&name.as_str()) {
                        let args = call_args(&self.toks, &self.m, j)
                            .map(|a| a.0)
                            .unwrap_or_default();
                        self.dependency(&name, &args, closure, ctx, t.line);
                    } else if name == "plugins" || name == "id" || name == "alias" {
                        if let Some(Some(s)) = self
                            .tok(j + 2)
                            .map(|x| (x.kind == Kind::Str).then(|| x.text.clone()))
                        {
                            self.out.applied_plugins.push(s);
                        }
                        if let Some((a, b)) = closure {
                            self.walk(a, b, ctx, depth + 1);
                        }
                    } else if let Some((a, b)) = closure {
                        self.block(&name, &chain, a, b, ctx, depth, t.line);
                    }
                    i = after;
                }
                Some(n)
                    if (n.kind == Kind::Str || n.kind == Kind::Ident)
                        && n.line == t.line
                        && !self.kotlin =>
                {
                    // Groovy command form: `implementation "g:a:v"`,
                    // `resolutionStrategy.force "g:a:v"`.
                    if name == "force" && (ctx.resolution || chain.contains("resolutionStrategy")) {
                        let (args, end) = call_args(&self.toks, &self.m, j).unwrap_or_default();
                        self.force(&args, t.line);
                        i = end.max(j + 1);
                    } else if ctx.deps && i == j && !NOT_CONFIG.contains(&name.as_str()) {
                        let (args, end) = call_args(&self.toks, &self.m, j).unwrap_or_default();
                        let closure = self
                            .tok(end)
                            .filter(|x| x.is_p('{'))
                            .and_then(|_| self.close(end).map(|c| (end + 1, c)));
                        self.dependency(&name, &args, closure, ctx, t.line);
                        i = closure.map_or(end.max(j + 1), |(_, c)| c + 1);
                    } else if name == "id" {
                        if n.kind == Kind::Str {
                            self.out.applied_plugins.push(n.text.clone());
                        }
                        i = j + 1;
                    } else {
                        i = j + 1;
                    }
                }
                _ => i = j + 1,
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn block(
        &mut self,
        name: &str,
        chain: &str,
        a: usize,
        b: usize,
        ctx: Ctx,
        depth: usize,
        line: u32,
    ) {
        let mut c = ctx;
        match name {
            "dependencies" => {
                c.deps = true;
                c.constraints = ctx.managed;
            }
            "dependencyManagement" => c.managed = true,
            "constraints" if ctx.deps => c.constraints = true,
            "buildscript" => c.buildscript = true,
            "resolutionStrategy" => c.resolution = true,
            "eachDependency" => {
                self.each_dependency(a, b, line);
                return;
            }
            "allprojects" | "subprojects" | "configure" => {
                let body: Vec<&Tok> = self
                    .toks
                    .get(a..b)
                    .map(|s| s.iter().collect())
                    .unwrap_or_default();
                if body.iter().any(|t| {
                    t.is_id("dependencies") || t.is_id("resolutionStrategy") || t.is_id("force")
                }) {
                    self.out.cross_project = true;
                }
                return;
            }
            "version" if ctx.deps => return,
            _ => {
                if chain.ends_with("resolutionStrategy") {
                    c.resolution = true;
                }
            }
        }
        self.walk(a, b, c, depth + 1);
    }

    fn force(&mut self, args: &[Vec<Tok>], line: u32) {
        for a in args {
            let Some(s) = self.literal(a) else {
                self.out.reasons.insert("computed_config".into());
                continue;
            };
            let parts: Vec<&str> = s.value.as_deref().unwrap_or("").split(':').collect();
            if let [g, n, v] = parts.as_slice() {
                self.out.forces.push(Force {
                    group: Some((*g).to_string()),
                    name: Some((*n).to_string()),
                    version: (*v).to_string(),
                    line,
                });
            } else {
                self.out.reasons.insert("computed_config".into());
            }
        }
    }

    /// `eachDependency { if (<literal predicate>) useVersion("v") }`. Any
    /// other shape is a module reason (`computed_config`).
    fn each_dependency(&mut self, a: usize, b: usize, _line: u32) {
        let mut found = false;
        let mut k = a;
        while k < b {
            let Some(t) = self.tok(k) else {
                break;
            };
            if t.is_id("useVersion") {
                found = true;
                let line = t.line;
                let v = self
                    .tok(k + 2)
                    .filter(|x| x.kind == Kind::Str && !x.text.contains('$'))
                    .map(|x| x.text.clone())
                    .or_else(|| {
                        self.tok(k + 1)
                            .filter(|x| x.kind == Kind::Str && !x.text.contains('$'))
                            .map(|x| x.text.clone())
                    });
                // The nearest `if (...)` before it, within the block.
                let mut cond: Option<(usize, usize)> = None;
                let mut q = k;
                while q > a {
                    q -= 1;
                    if self.tok(q).is_some_and(|x| x.is_id("if"))
                        && self.tok(q + 1).is_some_and(|x| x.is_p('('))
                    {
                        if let Some(c) = self.close(q + 1) {
                            if c < k {
                                cond = Some((q + 2, c));
                            }
                        }
                        break;
                    }
                }
                let pred = cond.and_then(|(x, y)| self.predicate(x, y));
                match (v, pred) {
                    (Some(v), Some((g, n))) if g.is_some() || n.is_some() => {
                        self.out.forces.push(Force {
                            group: g,
                            name: n,
                            version: v,
                            line,
                        });
                    }
                    _ => {
                        self.out.reasons.insert("computed_config".into());
                    }
                }
            }
            k += 1;
        }
        if !found {
            self.out.reasons.insert("computed_config".into());
        }
    }

    /// `requested.group == "g" && requested.name == "a"` (any receiver
    /// before `requested`). `None` for anything else.
    fn predicate(&self, a: usize, b: usize) -> Option<(Option<String>, Option<String>)> {
        let toks = self.toks.get(a..b)?;
        let mut g = None;
        let mut n = None;
        // Split on `&&`.
        let mut terms: Vec<Vec<&Tok>> = vec![Vec::new()];
        let mut k = 0;
        while let Some(t) = toks.get(k) {
            if t.is_p('&') && toks.get(k + 1).is_some_and(|x| x.is_p('&')) {
                terms.push(Vec::new());
                k += 2;
                continue;
            }
            if let Some(last) = terms.last_mut() {
                last.push(t);
            }
            k += 1;
        }
        for term in terms {
            let eq = term.windows(2).position(|w| {
                w.first().is_some_and(|x| x.is_p('=')) && w.get(1).is_some_and(|x| x.is_p('='))
            })?;
            let lhs: String = term.get(..eq)?.iter().map(|t| t.text.as_str()).collect();
            let rhs = term.get(eq + 2..)?;
            let [lit] = rhs else {
                return None;
            };
            if lit.kind != Kind::Str || lit.text.contains('$') {
                return None;
            }
            let field = lhs
                .rsplit("requested.")
                .next()
                .filter(|_| lhs.contains("requested."))?;
            match field {
                "group" | "module.group" => g = Some(lit.text.clone()),
                "name" | "module.name" => n = Some(lit.text.clone()),
                _ => return None,
            }
        }
        Some((g, n))
    }

    /// A string argument with templates expanded.
    fn literal(&self, arg: &[Tok]) -> Option<VersionInfo> {
        let [t] = arg else {
            return None;
        };
        if t.kind != Kind::Str {
            return None;
        }
        let (value, hops, bad) = self.expand(&t.text, t.interp || self.kotlin, 0);
        if bad.is_some() {
            return None;
        }
        Some(VersionInfo {
            value: Some(value),
            kind: ValueKind::Exact,
            source: "declared".into(),
            reason: None,
            hops,
            notes: Vec::new(),
        })
    }

    /// Expand `$x` / `${x}` templates. Returns the value, hops, and the
    /// first reference that could not be expanded.
    fn expand(&self, s: &str, interp: bool, depth: usize) -> (String, Vec<Hop>, Option<String>) {
        if !interp || !s.contains('$') {
            return (s.to_string(), Vec::new(), None);
        }
        if depth > self.env.max_depth {
            return (s.to_string(), Vec::new(), Some("expansion_depth".into()));
        }
        let mut out = String::new();
        let mut hops = Vec::new();
        let mut bad = None;
        let cs: Vec<char> = s.chars().collect();
        let mut i = 0;
        while let Some(&c) = cs.get(i) {
            if c != '$' {
                out.push(c);
                i += 1;
                continue;
            }
            let (expr, next) = if cs.get(i + 1) == Some(&'{') {
                let mut k = i + 2;
                while cs.get(k).is_some_and(|c| *c != '}') {
                    k += 1;
                }
                (
                    cs.get(i + 2..k)
                        .map(|x| x.iter().collect::<String>())
                        .unwrap_or_default(),
                    k + 1,
                )
            } else {
                let mut k = i + 1;
                while cs
                    .get(k)
                    .is_some_and(|c| c.is_alphanumeric() || *c == '_' || *c == '.')
                {
                    k += 1;
                }
                let mut e: String = cs
                    .get(i + 1..k)
                    .map(|x| x.iter().collect())
                    .unwrap_or_default();
                // `$x.` at the end of a sentence: the dot is not part of it.
                while e.ends_with('.') {
                    e.pop();
                }
                let used = e.chars().count();
                (e, i + 1 + used)
            };
            match self.resolve_ref(expr.trim(), depth) {
                Some((v, mut h)) => {
                    out.push_str(&v);
                    hops.append(&mut h);
                }
                None => {
                    if bad.is_none() {
                        bad = Some(expr.trim().to_string());
                    }
                    out.push('$');
                    out.push('{');
                    out.push_str(expr.trim());
                    out.push('}');
                }
            }
            i = next;
        }
        (out, hops, bad)
    }

    /// Resolve a reference: script variable, catalog version, build-logic
    /// constant, `gradle.properties` key (bare or `property("x")`). Only a
    /// value that the rows take as certain counts.
    fn resolve_ref(&self, expr: &str, depth: usize) -> Option<(String, Vec<Hop>)> {
        let judge = self.env.judge;
        if !judge.has(&self.script.path) {
            let words = expr.split(|c: char| !(c.is_alphanumeric() || c == '_'));
            let changes = words.into_iter().any(|w| self.changed.contains(w));
            return self.written(expr, depth).filter(|_| !changes);
        }
        if depth > 0 {
            // The whole was judged.
            return self.written(expr, depth);
        }
        match judge.value(&self.script.path, self.at.get(), expr) {
            // With the lines that say it, when they are among those read here.
            Judged::Certain(v) => Some(match self.written(expr, depth) {
                Some((w, hops)) if w == v => (v, hops),
                _ => (v, Vec::new()),
            }),
            Judged::Doubtful => None,
            // `Versions.x`: a constant of the build logic.
            Judged::Unknown => {
                let v = self.env.consts.get(expr.trim())?;
                expr.contains('.').then(|| self.constant(expr.trim(), v))
            }
        }
    }

    fn constant(&self, key: &str, (v, cite): &(String, Cite)) -> (String, Vec<Hop>) {
        let hop = Hop::noted("constant", cite.clone(), format!("{key}={v}"));
        (v.clone(), vec![hop])
    }

    /// The value of a reference as the files here say it.
    fn written(&self, expr: &str, depth: usize) -> Option<(String, Vec<Hop>)> {
        let e = expr
            .trim()
            .trim_end_matches(".get()")
            .trim_end_matches("!!")
            .trim();
        // property("x") / project.property("x") / extra["x"] / findProperty("x")
        let key: String = if let Some(q) = e.find(['"', '\'']) {
            let rest = e.get(q + 1..)?;
            let end = rest.find(['"', '\''])?;
            rest.get(..end)?.to_string()
        } else {
            e.strip_prefix("project.").unwrap_or(e).to_string()
        };
        if let Some((v, line)) = self.vars.get(&key) {
            let (x, mut h, bad) = self.expand(v, true, depth + 1);
            if bad.is_some() {
                return None;
            }
            let mut hops = vec![Hop::noted(
                "property",
                Cite::new(
                    self.env.snapshot,
                    &self.script.path,
                    Some(*line),
                    &self.script.blob_oid,
                ),
                format!("{key}={x}"),
            )];
            hops.append(&mut h);
            return Some((x, hops));
        }
        // libs.versions.x
        let parts: Vec<&str> = key.split('.').collect();
        if let [cat, "versions", rest @ ..] = parts.as_slice() {
            let c = self.env.catalog(cat)?;
            let cv = c.versions.get(&alias_key(&rest.join(".")))?;
            // A prefer-only version is no requirement: not substituted.
            let v = cv.strictly.clone().or(cv.require.clone())?;
            return Some((
                v.clone(),
                vec![Hop::noted(
                    "catalog",
                    Cite::new(self.env.snapshot, &c.path, Some(cv.line), &c.blob_oid),
                    format!("{}={v}", rest.join(".")),
                )],
            ));
        }
        if let Some(c) = self.env.consts.get(&key) {
            return Some(self.constant(&key, c));
        }
        for (path, blob, m) in &self.env.props {
            if let Some((v, line)) = m.get(&key) {
                return Some((
                    v.clone(),
                    vec![Hop::noted(
                        "property",
                        Cite::new(self.env.snapshot, path, Some(*line), blob),
                        format!("{key}={v}"),
                    )],
                ));
            }
        }
        None
    }

    fn dependency(
        &mut self,
        config: &str,
        args: &[Vec<Tok>],
        closure: Option<(usize, usize)>,
        ctx: Ctx,
        line: u32,
    ) {
        // It is for another project, or may be.
        let judge = self.env.judge;
        if judge.is_away(&self.script.path, self.at.get()) {
            self.out.cross_project = true;
            return;
        }
        let scope = match ctx.managed {
            true => Scope::Compile,
            false => config_scope(config, ctx.buildscript, false),
        };
        let rich = closure
            .map(|(a, b)| self.rich_closure(a, b))
            .unwrap_or_default();
        let Some(first) = args.first() else {
            return;
        };
        // platform(...) / enforcedPlatform(...)
        if let [f, open, ..] = first.as_slice() {
            if (f.is_id("platform") || f.is_id("enforcedPlatform")) && open.is_p('(') {
                let enforced = f.is_id("enforcedPlatform");
                let inner_end = first.len().saturating_sub(1);
                let inner: Vec<Tok> = first
                    .get(2..inner_end)
                    .map(<[Tok]>::to_vec)
                    .unwrap_or_default();
                let target = self.platform_target(&inner);
                match target {
                    Some(t) => self.out.decls.push(Decl {
                        name: match &t {
                            PlatformTarget::Project(p) => format!("project{p}"),
                            PlatformTarget::Coord {
                                group, artifact, ..
                            } => format!("{group}:{artifact}"),
                        },
                        config: config.to_string(),
                        scope: Scope::Import,
                        constraint: false,
                        line,
                        version: None,
                        kotlin_default: false,
                        platform: Some(PlatformDecl {
                            enforced,
                            target: t,
                        }),
                    }),
                    None => {
                        self.out.reasons.insert("computed_platform".into());
                    }
                }
                return;
            }
        }
        if let Some((name, v, default)) = self.kotlin_notation(first) {
            let v = rich.clone().or(v);
            self.out.decls.push(Decl {
                name,
                config: config.to_string(),
                scope,
                constraint: ctx.constraints,
                line,
                kotlin_default: default && v.is_none() && !ctx.constraints,
                version: v,
                platform: None,
            });
            return;
        }
        let coords = self.notation(args);
        if coords.is_empty() {
            if !first
                .iter()
                .any(|t| t.is_id("project") || t.is_id("files") || t.is_id("fileTree"))
            {
                self.out.reasons.insert("computed_dependency".into());
            }
            return;
        }
        for (name, mut v) in coords {
            if let Some(r) = &rich {
                v = Some(r.clone());
            }
            self.out.decls.push(Decl {
                name,
                config: config.to_string(),
                scope,
                constraint: ctx.constraints,
                line,
                version: v,
                platform: None,
                kotlin_default: false,
            });
        }
    }

    /// `kotlin("x")` / `kotlin("x", "V")`: `org.jetbrains.kotlin:kotlin-x`,
    /// with `>=V` (an ordinary requirement) or no version (`true`: the
    /// default applies). `None` when `arg` is not that call; a call whose
    /// module is not a literal is a computed dependency.
    fn kotlin_notation(&mut self, arg: &[Tok]) -> Option<(String, Option<VersionInfo>, bool)> {
        let [k, open, inner @ .., close] = arg else {
            return None;
        };
        if !(k.is_id("kotlin") && open.is_p('(') && close.is_p(')')) {
            return None;
        }
        let parts = split_commas(inner);
        let strs: Option<Vec<&Tok>> = parts
            .iter()
            .map(|p| match p.as_slice() {
                [s] if s.kind == Kind::Str => Some(s),
                _ => None,
            })
            .collect();
        let (m, v) = match strs.as_deref() {
            Some([m]) => (*m, None),
            Some([m, v]) => (*m, Some(*v)),
            _ => {
                self.out.reasons.insert("computed_dependency".into());
                return None;
            }
        };
        if m.text.contains('$') || m.text.is_empty() {
            self.out.reasons.insert("computed_dependency".into());
            return None;
        }
        let name = format!("org.jetbrains.kotlin:kotlin-{}", m.text);
        let Some(v) = v else {
            return Some((name, None, true));
        };
        let (s, hops, bad) = self.expand(&v.text, v.interp || self.kotlin, 0);
        let mut vi = self.version_info(&s, false, "declared", hops, Vec::new());
        if let Some(b) = bad {
            vi.value = None;
            vi.kind = ValueKind::Unresolved;
            vi.reason = Some(format!("unevaluated_expression ${{{b}}}"));
        }
        Some((name, Some(vi), false))
    }

    /// The version token(s) after a `version` keyword at `i`: `"V"` or
    /// `("V")`. `Some(None)`: a version written but not a literal.
    fn version_after(&self, i: usize) -> Option<KotlinVersion> {
        let kw = self.tok(i)?;
        self.at.set(i);
        if !kw.is_id("version") {
            return None;
        }
        let at = Cite::new(
            self.env.snapshot,
            &self.script.path,
            Some(kw.line),
            &self.script.blob_oid,
        );
        let lit = match (self.tok(i + 1), self.tok(i + 2), self.tok(i + 3)) {
            (Some(s), _, _) if s.kind == Kind::Str => Some(s),
            (Some(o), Some(s), Some(c)) if o.is_p('(') && s.kind == Kind::Str && c.is_p(')') => {
                Some(s)
            }
            _ => None,
        };
        let Some(t) = lit else {
            return Some(KotlinVersion {
                value: None,
                hops: vec![Hop::new("kotlin_plugin", at)],
            });
        };
        let (v, mut hops, bad) = self.expand(&t.text, t.interp || self.kotlin, 0);
        hops.insert(0, Hop::new("kotlin_plugin", at));
        Some(KotlinVersion {
            value: (bad.is_none() && !v.trim().is_empty()).then(|| v.trim().to_string()),
            hops,
        })
    }

    /// Kotlin Gradle plugin versions and `coreLibrariesVersion` statements
    /// of this script (agent-tools §5.3). Plugin requests: `kotlin("x")
    /// version "V"`, `id("org.jetbrains.kotlin.x") version "V"` (and the
    /// Groovy command form), a catalog `alias(libs.plugins.x)` whose id is
    /// a Kotlin plugin; the `buildscript` classpath `kotlin-gradle-plugin`.
    fn kotlin_versions(&mut self) {
        let n = self.toks.len();
        let mut kgp = Vec::new();
        let mut core = Vec::new();
        for i in 0..n {
            let Some(t) = self.tok(i) else { break };
            if t.kind != Kind::Ident || (i > 0 && self.tok(i - 1).is_some_and(|p| p.is_p('.'))) {
                continue;
            }
            let str_at = |k: usize| self.tok(k).filter(|x| x.kind == Kind::Str);
            let paren_str = || {
                (self.tok(i + 1).is_some_and(|o| o.is_p('('))
                    && self.tok(i + 3).is_some_and(|c| c.is_p(')')))
                .then(|| str_at(i + 2))
                .flatten()
            };
            if t.is_id("kotlin") && paren_str().is_some() {
                if let Some(v) = self.version_after(i + 4) {
                    kgp.push(v);
                }
            } else if t.is_id("id") {
                let (id, next) = match paren_str() {
                    Some(s) => (Some(s), i + 4),
                    None => (str_at(i + 1), i + 2),
                };
                if id.is_some_and(|s| s.text.starts_with("org.jetbrains.kotlin.")) {
                    if let Some(v) = self.version_after(next) {
                        kgp.push(v);
                    }
                }
            } else if t.is_id("alias") && self.tok(i + 1).is_some_and(|o| o.is_p('(')) {
                let Some(close) = self.close(i + 1) else {
                    continue;
                };
                let chain: Vec<&str> = self
                    .toks
                    .get(i + 2..close)
                    .unwrap_or(&[])
                    .iter()
                    .filter(|x| x.kind == Kind::Ident)
                    .map(|x| x.text.as_str())
                    .collect();
                let [cat, "plugins", rest @ ..] = chain.as_slice() else {
                    continue;
                };
                let Some(c) = self.env.catalog(cat) else {
                    continue;
                };
                let Some(pl) = c.plugins.get(&alias_key(&rest.join("."))) else {
                    continue;
                };
                if !pl.id.starts_with("org.jetbrains.kotlin.") {
                    continue;
                }
                let at = |line: u32| Cite::new(self.env.snapshot, &c.path, Some(line), &c.blob_oid);
                let mut hops = vec![
                    Hop::new(
                        "kotlin_plugin",
                        Cite::new(
                            self.env.snapshot,
                            &self.script.path,
                            Some(t.line),
                            &self.script.blob_oid,
                        ),
                    ),
                    Hop::new("catalog", at(pl.line)),
                ];
                let alias = alias_key(&rest.join("."));
                let changed = {
                    let of = Entry::Plugin(&alias);
                    self.env.judge.catalog_changed(&self.script.path, cat, of)
                };
                let value = pl.version.as_ref().filter(|_| !changed).and_then(|cv| {
                    if let Some((key, line)) = &cv.via {
                        hops.push(Hop::noted("catalog_version", at(*line), key.clone()));
                    }
                    cv.strictly.clone().or_else(|| cv.require.clone())
                });
                if pl.version.is_some() {
                    kgp.push(KotlinVersion { value, hops });
                }
            } else if t.is_id("coreLibrariesVersion") {
                self.at.set(i);
                let k = if self.tok(i + 1).is_some_and(|e| e.is_p('=')) {
                    i + 2
                } else {
                    i + 1
                };
                let at = Cite::new(
                    self.env.snapshot,
                    &self.script.path,
                    Some(t.line),
                    &self.script.blob_oid,
                );
                let mut hops = vec![Hop::new("core_libraries_version", at)];
                let value = match str_at(k) {
                    Some(s) => {
                        let (v, h, bad) = self.expand(&s.text, s.interp || self.kotlin, 0);
                        hops.extend(h);
                        (bad.is_none() && !v.trim().is_empty()).then(|| v.trim().to_string())
                    }
                    None => None,
                };
                core.push(KotlinVersion { value, hops });
            }
        }
        // `buildscript { dependencies { classpath("...:kotlin-gradle-plugin:V") } }`.
        for d in &self.out.decls {
            if d.name == KGP_ARTIFACT && d.scope == Scope::Build {
                let at = Cite::new(
                    self.env.snapshot,
                    &self.script.path,
                    Some(d.line),
                    &self.script.blob_oid,
                );
                let mut hops = vec![Hop::new("kotlin_plugin", at)];
                let value = d.version.as_ref().and_then(|v| {
                    hops.extend(v.hops.iter().cloned());
                    v.value
                        .as_deref()
                        .map(|x| x.trim_start_matches(">=").to_string())
                });
                kgp.push(KotlinVersion { value, hops });
            }
        }
        self.out.kgp = kgp;
        self.out.core_libs = core;
    }

    fn platform_target(&self, inner: &[Tok]) -> Option<PlatformTarget> {
        if let [p, open, s, close] = inner {
            if p.is_id("project") && open.is_p('(') && close.is_p(')') && s.kind == Kind::Str {
                return Some(PlatformTarget::Project(s.text.clone()));
            }
        }
        let coords = self.notation(&split_commas(inner));
        let [(name, v)] = coords.as_slice() else {
            return None;
        };
        let (g, a) = name.split_once(':')?;
        Some(PlatformTarget::Coord {
            group: g.to_string(),
            artifact: a.to_string(),
            version: v.clone(),
        })
    }

    /// `{ version { strictly("1.2") } }`, `{ version { require "1.2" } }`,
    /// `{ isForce = true }` / `{ force = true }` on the declaration.
    fn rich_closure(&self, a: usize, b: usize) -> Option<VersionInfo> {
        let unclear = || {
            Some(VersionInfo {
                value: None,
                kind: ValueKind::Unresolved,
                source: "declared".into(),
                reason: Some("unevaluated_expression version { ... }".into()),
                hops: Vec::new(),
                notes: Vec::new(),
            })
        };
        let (a, b) = match version_block(&self.toks, &self.m, a.checked_sub(1)?) {
            VersionBlock::None => (a, a),
            VersionBlock::One(o, c) => (o + 1, c.min(b)),
            VersionBlock::Unclear => return unclear(),
        };
        // Each of its statements is a call with values that are written there.
        let inner = self.toks.get(a..b).unwrap_or(&[]);
        let calls = ["strictly", "require", "prefer", "reject", "rejectAll"];
        let plain = inner.iter().all(|t| match t.kind {
            Kind::Ident => calls.iter().any(|w| t.is_id(w)),
            Kind::Str => true,
            _ => ['(', ')', ',', ';'].iter().any(|&c| t.is_p(c)),
        });
        let twice = calls.iter().take(3).any(|w| {
            let of = inner.iter().filter(|t| t.is_id(w));
            of.count() > 1
        });
        if !plain || twice {
            return unclear();
        }
        let mut strictly = None;
        let mut require = None;
        let mut prefer = None;
        let mut reject = Vec::new();
        let mut k = a;
        while k < b {
            let Some(t) = self.tok(k) else {
                break;
            };
            let lit = |o: usize| {
                self.tok(k + o)
                    .filter(|x| x.kind == Kind::Str)
                    .map(|x| (x.text.clone(), x.line))
            };
            let val = lit(2).or_else(|| lit(1));
            match t.text.as_str() {
                "strictly" if t.kind == Kind::Ident => strictly = val,
                "require" if t.kind == Kind::Ident => require = val,
                "prefer" if t.kind == Kind::Ident => prefer = val,
                "reject" if t.kind == Kind::Ident => {
                    if let Some((v, _)) = val {
                        reject.push(v);
                    }
                }
                _ => {}
            }
            k += 1;
        }
        let at = |line: u32| {
            Cite::new(
                self.env.snapshot,
                &self.script.path,
                Some(line),
                &self.script.blob_oid,
            )
        };
        let mut notes: Vec<String> = reject.iter().map(|r| format!("reject {r}")).collect();
        if let Some((v, line)) = strictly {
            return Some(self.version_info(
                &v,
                true,
                "strictly",
                vec![Hop::new("strictly", at(line))],
                notes,
            ));
        }
        if let Some((v, line)) = require {
            return Some(self.version_info(
                &v,
                false,
                "declared",
                vec![Hop::new("require", at(line))],
                notes,
            ));
        }
        if let Some((v, line)) = prefer {
            notes.push("prefer".into());
            return Some(prefer_only(self.version_info(
                &v,
                false,
                "declared",
                vec![Hop::new("prefer", at(line))],
                notes,
            )));
        }
        None
    }

    /// Classify a Gradle version string.
    fn version_info(
        &self,
        raw: &str,
        strict: bool,
        source: &str,
        hops: Vec<Hop>,
        notes: Vec<String>,
    ) -> VersionInfo {
        let (s, strict) = match raw.strip_suffix("!!") {
            Some(x) => (x.trim(), true),
            None => (raw.trim(), strict),
        };
        let (value, kind, reason) = if s.contains('$') {
            (
                None,
                ValueKind::Unresolved,
                Some(format!("unevaluated_expression {s}")),
            )
        } else if s.ends_with('+') || s.starts_with("latest.") {
            (
                None,
                ValueKind::Unresolved,
                Some(format!("dynamic_version {s}")),
            )
        } else if s.starts_with('[') || s.starts_with('(') || s.starts_with(']') {
            (Some(s.to_string()), ValueKind::Range, None)
        } else if s.is_empty() {
            (None, ValueKind::Unresolved, Some("no_version".into()))
        } else if version_constraint(raw.strip_suffix("!!").unwrap_or(raw))
            .1
            .is_some()
        {
            // The row says the same: Gradle finds no such version, or it is
            // none that is known here.
            (
                None,
                ValueKind::Unresolved,
                Some(format!("unevaluated_expression {raw:?}")),
            )
        } else if strict {
            (Some(s.to_string()), ValueKind::Exact, None)
        } else {
            (Some(format!(">={s}")), ValueKind::Range, None)
        };
        VersionInfo {
            value,
            kind,
            source: if strict {
                "strictly".into()
            } else {
                source.to_string()
            },
            reason,
            hops,
            notes,
        }
    }

    /// Coordinates of a dependency notation: `"g:a[:v]"`, Groovy map /
    /// Kotlin named `group`/`name`/`version`, catalog accessors and bundles.
    fn notation(&self, args: &[Vec<Tok>]) -> Vec<(String, Option<VersionInfo>)> {
        let Some(first) = args.first() else {
            return Vec::new();
        };
        // "g:a:v"
        if let [t] = first.as_slice() {
            if t.kind == Kind::Str {
                let (s, hops, bad) = self.expand(&t.text, t.interp || self.kotlin, 0);
                let parts: Vec<&str> = s.split(':').collect();
                return match parts.as_slice() {
                    [g, a] if !g.contains('$') && !a.contains('$') => {
                        vec![(format!("{g}:{a}"), None)]
                    }
                    [g, a, v, ..] if !g.contains('$') && !a.contains('$') => {
                        let v = v.split('@').next().unwrap_or(v);
                        let mut vi = self.version_info(v, false, "declared", hops, Vec::new());
                        if let Some(b) = bad {
                            vi.value = None;
                            vi.kind = ValueKind::Unresolved;
                            vi.reason = Some(format!("unevaluated_expression ${{{b}}}"));
                        }
                        vec![(format!("{g}:{a}"), Some(vi))]
                    }
                    _ => Vec::new(),
                };
            }
        }
        // Map / named-argument notation.
        let mut kv: HashMap<String, &Tok> = HashMap::new();
        for a in args {
            if let [k, sep, v] = a.as_slice() {
                if k.kind == Kind::Ident && (sep.is_p(':') || sep.is_p('=')) && v.kind == Kind::Str
                {
                    kv.insert(k.text.clone(), v);
                }
            }
        }
        if let (Some(g), Some(n)) = (kv.get("group"), kv.get("name")) {
            let (g, _, gb) = self.expand(&g.text, g.interp || self.kotlin, 0);
            let (n, _, nb) = self.expand(&n.text, n.interp || self.kotlin, 0);
            if gb.is_some() || nb.is_some() {
                return Vec::new();
            }
            let v = kv.get("version").map(|v| {
                let (s, hops, bad) = self.expand(&v.text, v.interp || self.kotlin, 0);
                let mut vi = self.version_info(&s, false, "declared", hops, Vec::new());
                if let Some(b) = bad {
                    vi.value = None;
                    vi.kind = ValueKind::Unresolved;
                    vi.reason = Some(format!("unevaluated_expression ${{{b}}}"));
                }
                vi
            });
            return vec![(format!("{g}:{n}"), v)];
        }
        // Catalog accessor: libs.x.y / libs.bundles.x (optionally `.get()`).
        let idents: Vec<&Tok> = first.iter().collect();
        let is_chain = !idents.is_empty()
            && idents.iter().enumerate().all(|(k, t)| {
                if k % 2 == 0 {
                    t.kind == Kind::Ident
                } else {
                    t.is_p('.')
                }
            });
        let chain: Vec<&str> = if is_chain {
            idents.iter().step_by(2).map(|t| t.text.as_str()).collect()
        } else if let [.., a, b, c] = idents.as_slice() {
            // `libs.x.get()`
            if a.is_id("get") && b.is_p('(') && c.is_p(')') {
                first
                    .get(..first.len().saturating_sub(4))
                    .unwrap_or(&[])
                    .iter()
                    .filter(|t| t.kind == Kind::Ident)
                    .map(|t| t.text.as_str())
                    .collect()
            } else {
                Vec::new()
            }
        } else {
            Vec::new()
        };
        if let [cat, rest @ ..] = chain.as_slice() {
            let Some(c) = self.env.catalog(cat) else {
                return Vec::new();
            };
            if let ["bundles", b @ ..] = rest {
                let Some(items) = c.bundles.get(&alias_key(&b.join("."))) else {
                    return Vec::new();
                };
                let b = alias_key(&b.join("."));
                let changed = self.changed_entry(cat, Entry::Bundle(&b));
                return items
                    .iter()
                    .filter_map(|k| Some((k, c.libs.get(k)?)))
                    .map(|(k, l)| {
                        let changed = changed || self.changed_entry(cat, Entry::Library(k));
                        (
                            format!("{}:{}", l.group, l.artifact),
                            self.catalog_version(c, l, changed),
                        )
                    })
                    .collect();
            }
            let alias = alias_key(&rest.join("."));
            if let Some(l) = c.libs.get(&alias) {
                let changed = self.changed_entry(cat, Entry::Library(&alias));
                return vec![(
                    format!("{}:{}", l.group, l.artifact),
                    self.catalog_version(c, l, changed),
                )];
            }
        }
        Vec::new()
    }

    /// Whether the settings can give an entry of a catalog another value.
    fn changed_entry(&self, catalog: &str, entry: Entry<'_>) -> bool {
        let judge = self.env.judge;
        judge.catalog_changed(&self.script.path, catalog, entry)
    }

    /// `changed`: see [`Scanner::changed_entry`].
    fn catalog_version(&self, c: &Catalog, l: &CatLib, changed: bool) -> Option<VersionInfo> {
        if changed {
            let at = Cite::new(self.env.snapshot, &c.path, Some(l.line), &c.blob_oid);
            return Some(VersionInfo {
                value: None,
                kind: ValueKind::Unresolved,
                source: "catalog".into(),
                reason: Some("unevaluated_expression versionCatalogs { ... }".into()),
                hops: vec![Hop::new("catalog", at)],
                notes: Vec::new(),
            });
        }
        let cv = l.version.as_ref()?;
        let at = |line: u32| Cite::new(self.env.snapshot, &c.path, Some(line), &c.blob_oid);
        let mut hops = vec![Hop::new("catalog", at(l.line))];
        if let Some((key, line)) = &cv.via {
            hops.push(Hop::noted("catalog_version", at(*line), key.clone()));
        }
        let mut notes: Vec<String> = cv.reject.iter().map(|r| format!("reject {r}")).collect();
        let mut vi = if let Some(s) = &cv.strictly {
            self.version_info(s, true, "catalog", hops, notes)
        } else if let Some(s) = &cv.require {
            self.version_info(s, false, "catalog", hops, notes)
        } else {
            notes.push("prefer".into());
            prefer_only(self.version_info(
                cv.prefer.as_deref().unwrap_or(""),
                false,
                "catalog",
                hops,
                notes,
            ))
        };
        if vi.source == "strictly" {
            vi.source = "catalog_strictly".into();
        }
        Some(vi)
    }
}

impl MavenCorpus<'_> {
    /// Snapshots other than `not_si` that publish Maven BOM `g:a` at exactly
    /// `v`, with the BOM's facts (resolved as a module), sorted by
    /// `(repo, ref)`.
    pub fn platform_publishers(
        &self,
        g: &str,
        a: &str,
        v: &str,
        not_si: usize,
    ) -> (Vec<(usize, Publisher, ModuleFacts)>, bool) {
        let (pubs, more) = self.publishers(g, a, v, not_si);
        (
            pubs.into_iter()
                .filter_map(|(r, p)| Some((r.0, p, self.resolve_module(r)?)))
                .collect(),
            more,
        )
    }
}
