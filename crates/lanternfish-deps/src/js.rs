//! JavaScript: npm, pnpm, yarn and bun (`package.json`,
//! `package-lock.json`, `npm-shrinkwrap.json`, `pnpm-lock.yaml`,
//! `pnpm-workspace.yaml`, `yarn.lock`). All emit [`Ecosystem::Npm`]
//! coordinates.
//!
//! What is extracted (design §4.4–§4.5):
//!
//! - **Modules.** One per `package.json`. `parent` is the nearest enclosing
//!   workspace root whose globs (`package.json` `workspaces`, or
//!   `pnpm-workspace.yaml` `packages`) match the module's directory.
//! - **Publications.** `name` + `version`, `Exact`, unless the package is
//!   `"private": true` or its role is not primary.
//! - **Declared dependencies.** `dependencies` → compile, `devDependencies` →
//!   dev, `peerDependencies` → peer, `optionalDependencies` → optional. The
//!   specifier decides the resolution: `workspace:` and `file:`/`link:`/
//!   `portal:` paths resolve internally when the target is a `package.json`
//!   of the same snapshot; a plain range whose name is a sibling in the same
//!   workspace resolves internally (that is how npm and yarn link workspace
//!   members); git, GitHub shorthand and tarball URLs are `Unresolved` with
//!   the URL in the reason; `npm:other@range` aliases target `other`;
//!   `catalog:` additionally yields a `version-catalog` row from
//!   `pnpm-workspace.yaml`, `.yarnrc.yml` or, for bun, the `package.json` of
//!   the root. An entry that is an alias counts like one in `package.json`.
//!   A bundled package that no section lists is a compile dependency on `*`,
//!   as npm up to version 6 takes it. pnpm's `configDependencies` are build dependencies of
//!   the package beside `pnpm-workspace.yaml`.
//! - **What is only noted**: overrides that put one package in the place of
//!   another, package extensions of a package of this repository, yarn
//!   profiles, and settings of pnpm in another file. An override of a version
//!   adds no package. An extension of a package from elsewhere adds to what
//!   that package needs, and no module here declares that: only an answer
//!   about indirect packages can lack it, and for npm none is ever complete.
//! - **What an entry stands for.** An entry of a catalog or an override, and
//!   an `npm:` or `workspace:` specifier, gives a package for certain only in
//!   a form of the list in `entry_of`. Any other form is noted, and so is an
//!   entry that two places give in different ways or that YAML can change (an
//!   anchor, an alias, a tag): the default is that the package is not known.
//! - **Locked versions** for *direct* dependencies only, one `locked` row per
//!   declared row, from the lockfile of the module's workspace root (or its
//!   own directory): package-lock v1–v3 / npm-shrinkwrap, pnpm-lock (every
//!   YAML document, `importers` only) and yarn.lock (v1 and berry).
//!   Transitive lockfile entries are not emitted: the model has no way to
//!   mark a row transitive, and hundreds of them would pollute `impact`.
//!
//! There is no YAML crate in the workspace, so the YAML subset needed here
//! (block mappings and sequences, flow collections on one line, quoted and
//! plain scalars, comments, several documents) is parsed by a small bounded
//! reader in [`yaml`]. Nothing is evaluated and no input can panic.

use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::rc::Rc;

use serde_json::Value;

use crate::facts::locks::join::{cut_files, not_parsed};
use crate::facts::locks::npm::join as npm_join;
use crate::facts::locks::{EdgeKind, LockCaps, LockFormat};
use crate::folders::{Folders, Starts, from_folder};
use crate::globs::{self, Selection, UsedUp, Work};
use crate::members::{self, Members, Syntax};
use crate::model::{
    BuildSystem, Confidence, Constraint, Coordinate, DepSource, Dependency, DiagCode, Diagnostic,
    Ecosystem, Module, ModuleIdx, ModuleRole, Publication, Resolution, Scope, Severity,
    canonical_git_url, not_in_full,
};
use crate::parser::{
    EcosystemParser, FileKind, FileRequest, ParseInput, ParseOutput, ParserGroup, SourceFile,
    basename, classify_role, detect_by_basename, dirname, ups,
};

/// npm / pnpm / yarn / bun extractor.
#[derive(Debug, Default, Clone, Copy)]
pub struct JsParser;

impl EcosystemParser for JsParser {
    fn group(&self) -> ParserGroup {
        ParserGroup::Js
    }

    fn ecosystems(&self) -> &'static [Ecosystem] {
        &[Ecosystem::Npm]
    }

    fn detect(&self, paths: &[&str]) -> Vec<FileRequest> {
        detect_by_basename(paths, |b| match b {
            "package.json" | "pnpm-workspace.yaml" | ".yarnrc.yml" => Some(FileKind::Manifest),
            "package-lock.json" | "npm-shrinkwrap.json" | "pnpm-lock.yaml" | "yarn.lock" => {
                Some(FileKind::Lockfile)
            }
            _ => None,
        })
    }

    fn parse(&self, input: &ParseInput<'_>) -> ParseOutput {
        let mut out = Extractor::new(input).run();
        crate::published::annotate(input, &mut out);
        out
    }
}

// ---------------------------------------------------------------------------
// Parsed files
// ---------------------------------------------------------------------------

/// The `package.json` sections that declare dependencies, with their scope.
const SECTIONS: [(&str, Scope); 4] = [
    ("dependencies", Scope::Compile),
    ("devDependencies", Scope::Dev),
    ("peerDependencies", Scope::Peer),
    ("optionalDependencies", Scope::Optional),
];

/// The sections in the order in which npm looks for a `$name` of `overrides`.
const REFERRED: [&str; 4] = [
    "devDependencies",
    "optionalDependencies",
    "dependencies",
    "peerDependencies",
];

/// One declared dependency of a `package.json`.
#[derive(Debug, Clone)]
struct Decl {
    section: &'static str,
    scope: Scope,
    raw_name: String,
    spec: String,
    line: Option<u32>,
    /// Only `bundleDependencies` names it.
    only_bundled: bool,
}

/// A declaration as the join with a lockfile takes it.
fn declared<'p>(p: &'p Pkg, d: &'p Decl) -> npm_join::Declared<'p> {
    npm_join::Declared {
        kind: match d.scope {
            Scope::Dev => EdgeKind::Dev,
            Scope::Peer => EdgeKind::Peer,
            Scope::Optional => EdgeKind::Optional,
            _ => EdgeKind::Normal,
        },
        name: &d.raw_name,
        spec: &d.spec,
        optional_peer: d.scope == Scope::Peer && p.optional_peers.contains(&d.raw_name),
    }
}

/// One parsed `package.json`.
#[derive(Debug, Clone)]
struct Pkg {
    file: usize,
    dir: String,
    name: Option<String>,
    name_line: Option<u32>,
    version: Option<String>,
    private: bool,
    package_manager: Option<String>,
    /// The tools that `devEngines.packageManager` allows.
    dev_engines: Vec<String>,
    /// `workspaces` globs, if the field is present.
    workspaces: Option<Vec<String>>,
    /// Whether `workspaces` has something that is no glob.
    workspaces_unclear: bool,
    /// The names that `peerDependenciesMeta` marks as optional.
    optional_peers: HashSet<String>,
    overrides: Vec<npm_join::Override>,
    /// Whether it names packages that it brings along.
    bundles: bool,
    deps: Vec<Decl>,
    /// `pnpm.configDependencies`.
    config: Vec<ConfigDep>,
    /// What it changes for the whole workspace. Only that of a root counts.
    changes: Changes,
    /// Its catalogs, as bun reads them.
    catalogs: Catalogs,
    /// The line of `extends`: a yarn profile adds dependencies.
    extends: Option<Option<u32>>,
}

/// catalog name (`default` for `catalog:`) → package → its entry.
type Catalogs = HashMap<String, HashMap<String, CatalogEntry>>;

/// One entry of a catalog.
#[derive(Debug, Clone, PartialEq, Eq)]
struct CatalogEntry {
    spec: String,
    line: u32,
    /// It is read for certain: its text is literal, and no other place of
    /// the file has another entry for the same package.
    sure: bool,
}

/// Add an entry. The tools do not agree on which of two places counts, so
/// two that differ are not sure.
fn add_entry(to: &mut HashMap<String, CatalogEntry>, package: &str, new: CatalogEntry) {
    match to.get_mut(package) {
        Some(old) => old.sure &= new.sure && old.spec == new.spec,
        None => {
            to.insert(package.to_string(), new);
        }
    }
}

/// The catalogs of one file, with the build system that reads them there.
struct CatalogFile<'c> {
    of: BuildSystem,
    file: usize,
    catalogs: &'c Catalogs,
}

/// The entry `package` of the catalog `name` in the files of one root, with
/// its file. The file of the root's own build system goes first. That system
/// is only `known` when the root names it (no parser reads a `bun.lock`):
/// without that, another file with another entry makes it not sure.
fn catalog_entry<'c>(
    files: &[CatalogFile<'c>],
    manager: Manager,
    name: &str,
    package: &str,
) -> Option<FoundEntry<'c>> {
    let own = files.iter().filter(|f| f.of == manager.of);
    let others = files.iter().filter(|f| f.of != manager.of);
    let mut all = own
        .chain(others)
        .filter_map(|f| Some((f, f.catalogs.get(name)?.get(package)?)));
    let (f, first) = all.next()?;
    let same = |(o, e): (&CatalogFile<'_>, &CatalogEntry)| {
        o.of == f.of || (e.sure && e.spec == first.spec)
    };
    Some(FoundEntry {
        file: f.file,
        spec: first.spec.as_str(),
        line: first.line,
        sure: first.sure && (manager.known || all.all(same)),
    })
}

/// What [`catalog_entry`] found.
#[derive(Debug, Clone, Copy)]
struct FoundEntry<'c> {
    file: usize,
    spec: &'c str,
    line: u32,
    sure: bool,
}

/// The package manager of a root.
#[derive(Debug, Clone, Copy)]
struct Manager {
    of: BuildSystem,
    /// The `packageManager` field of the root names it.
    known: bool,
    /// What `npm:word` is.
    word: Word,
}

/// `npm:word`, where `word` can be the name of a package or a tag: a tag of
/// the package that the entry is for in yarn 2 and later, a package in the
/// others.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Word {
    Tag,
    Package,
    Unknown,
}

/// An entry of `overrides` or `resolutions`: the key, the spec (`None` when
/// it is not a literal text) and the line.
type Override = (String, Option<String>, Option<u32>);

/// What a root changes for the packages of its workspace.
#[derive(Debug, Clone, Default)]
struct Changes {
    overrides: Vec<Override>,
    /// The packages that get another dependency by `packageExtensions`.
    extended: Vec<String>,
    /// The line of an extension whose package is not known.
    unread: Option<Option<u32>>,
}

impl Changes {
    fn add_extension(&mut self, key: &str, line: Option<u32>) {
        match override_key(key) {
            Some(name) => self
                .extended
                .push(Coordinate::new(Ecosystem::Npm, name).name),
            None => {
                self.unread.get_or_insert(line);
            }
        }
    }
}

/// The parts of a `.yarnrc.yml` that are read.
#[derive(Debug, Clone, Default)]
struct YarnRc {
    file: usize,
    catalogs: Catalogs,
    changes: Changes,
}

/// A config dependency: name, version (without its checksum), line.
type ConfigDep = (String, Option<String>, Option<u32>);

/// One parsed `pnpm-workspace.yaml`.
#[derive(Debug, Clone, Default)]
struct PnpmWorkspace {
    file: usize,
    globs: Vec<String>,
    catalogs: Catalogs,
    changes: Changes,
    config: Vec<ConfigDep>,
}

/// A locked entry: version (if any), whether it is a workspace link, line.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Locked {
    /// The package, if the entry says which one it is (npm). Without it, it
    /// is the one that is declared.
    name: Option<String>,
    version: Option<String>,
    link: bool,
    line: Option<u32>,
}

/// One parsed lockfile.
#[derive(Debug, Clone)]
enum Lock {
    /// package-lock / npm-shrinkwrap. `packages` is v2/v3 (`""`,
    /// `node_modules/x`, `pkg/node_modules/x`); `v1` is the v1 top-level
    /// `dependencies` map.
    Npm {
        file: usize,
        shrinkwrap: bool,
        packages: HashMap<String, Locked>,
        v1: HashMap<String, Locked>,
        /// Not one of the lockfile versions read here (1 to 3).
        unknown: bool,
    },
    /// pnpm-lock: (importer, section, name) → entry, across every document.
    Pnpm {
        file: usize,
        importers: HashMap<(String, String, String), Locked>,
        /// No document has a lockfile version read here (up to 9).
        unknown: bool,
    },
    /// yarn.lock: descriptor (`name@range`) → entry.
    Yarn {
        file: usize,
        descriptors: HashMap<String, Locked>,
        /// Written by yarn 2 or later.
        berry: bool,
    },
}

impl Lock {
    fn file(&self) -> usize {
        match self {
            Lock::Npm { file, .. } | Lock::Pnpm { file, .. } | Lock::Yarn { file, .. } => *file,
        }
    }

    fn build_system(&self) -> BuildSystem {
        match self {
            Lock::Npm { .. } => BuildSystem::Npm,
            Lock::Pnpm { .. } => BuildSystem::Pnpm,
            Lock::Yarn { .. } => BuildSystem::Yarn,
        }
    }

    /// Whether it lists a package that is no member of the workspace, or
    /// may: a version this parser does not know can hold them anywhere.
    fn lists_packages(&self) -> bool {
        match self {
            Lock::Npm {
                packages,
                v1,
                unknown,
                ..
            } => {
                *unknown
                    || packages
                        .iter()
                        .any(|(k, l)| k.contains("node_modules/") && !l.link)
                    || v1.values().any(|l| !l.link)
            }
            Lock::Pnpm {
                importers, unknown, ..
            } => *unknown || importers.values().any(|l| !l.link),
            Lock::Yarn { descriptors, .. } => descriptors.values().any(|l| !l.link),
        }
    }

    /// Preference among lockfiles in one directory, for a build system.
    fn rank(&self, bs: BuildSystem) -> u8 {
        let shrinkwrap = matches!(
            self,
            Lock::Npm {
                shrinkwrap: true,
                ..
            }
        );
        lock_rank(self.build_system(), shrinkwrap, bs)
    }
}

/// See [`Lock::rank`]; `tool` is the one that wrote the lockfile.
fn lock_rank(tool: BuildSystem, shrinkwrap: bool, bs: BuildSystem) -> u8 {
    let base = match tool {
        BuildSystem::Pnpm => 1,
        BuildSystem::Yarn => 2,
        _ if shrinkwrap => 3,
        _ => 4,
    };
    if tool == bs { base } else { base + 10 }
}

// ---------------------------------------------------------------------------
// Extraction
// ---------------------------------------------------------------------------

#[derive(Debug)]
struct Extractor<'a> {
    input: &'a ParseInput<'a>,
    out: ParseOutput,
    facts: HashMap<usize, usize>,
    capped: HashSet<usize>,
}

impl<'a> Extractor<'a> {
    fn new(input: &'a ParseInput<'a>) -> Self {
        Extractor {
            input,
            out: ParseOutput::default(),
            facts: HashMap::new(),
            capped: HashSet::new(),
        }
    }

    fn src(&self, file: usize) -> Option<&'a SourceFile> {
        self.input.files.get(file)
    }

    fn diag(
        &mut self,
        file: usize,
        line: Option<u32>,
        severity: Severity,
        code: DiagCode,
        message: impl Into<String>,
    ) {
        if let Some(src) = self.src(file) {
            self.out.diagnostics.push(Diagnostic {
                provenance: src.at(line),
                severity,
                code,
                message: message.into(),
            });
        }
    }

    /// Count one fact against `file`'s cap; false (plus one diagnostic) once
    /// the cap is reached.
    fn admit(&mut self, file: usize) -> bool {
        let n = self.facts.entry(file).or_insert(0);
        if *n < self.input.limits.max_facts_per_file {
            *n += 1;
            return true;
        }
        if self.capped.insert(file) {
            let cap = self.input.limits.max_facts_per_file;
            self.diag(
                file,
                None,
                Severity::Warn,
                DiagCode::CountCap,
                format!("more than {cap} facts in this file; the rest were dropped"),
            );
        }
        false
    }

    fn run(mut self) -> ParseOutput {
        let mut pkgs: Vec<Pkg> = Vec::new();
        let mut workspaces: BTreeMap<String, PnpmWorkspace> = BTreeMap::new();
        let mut yarnrcs: BTreeMap<String, YarnRc> = BTreeMap::new();
        let mut locks: BTreeMap<String, Vec<Lock>> = BTreeMap::new();

        let files: &'a [SourceFile] = self.input.files;
        for (i, f) in files.iter().enumerate() {
            let Some(text) = self.text_of(i, f) else {
                continue;
            };
            let dir = dirname(&f.path).to_string();
            match basename(&f.path) {
                "package.json" => {
                    if let Some(p) = self.read_package_json(i, dir, text) {
                        pkgs.push(p);
                    }
                }
                "pnpm-workspace.yaml" => {
                    let ws = self.read_pnpm_workspace(i, text);
                    workspaces.insert(dir, ws);
                }
                ".yarnrc.yml" => {
                    let rc = self.read_yarnrc(i, text);
                    yarnrcs.insert(dir, rc);
                }
                "package-lock.json" | "npm-shrinkwrap.json" => {
                    let shrinkwrap = basename(&f.path) == "npm-shrinkwrap.json";
                    if let Some(l) = self.read_npm_lock(i, shrinkwrap, text) {
                        locks.entry(dir).or_default().push(l);
                    }
                }
                "pnpm-lock.yaml" => {
                    let l = self.read_pnpm_lock(i, text);
                    locks.entry(dir).or_default().push(l);
                }
                "yarn.lock" => {
                    let l = self.read_yarn_lock(i, text);
                    locks.entry(dir).or_default().push(l);
                }
                _ => {}
            }
        }

        self.link(&pkgs, &workspaces, &yarnrcs, &locks, globs::MAX_STEPS);
        self.out
    }

    /// UTF-8 text of a file (BOM stripped), or a diagnostic.
    fn text_of(&mut self, i: usize, f: &'a SourceFile) -> Option<&'a str> {
        match std::str::from_utf8(&f.bytes) {
            Ok(t) => Some(t.strip_prefix('\u{feff}').unwrap_or(t)),
            Err(e) => {
                self.diag(
                    i,
                    None,
                    Severity::Warn,
                    DiagCode::NotUtf8,
                    format!("not UTF-8: {e}"),
                );
                None
            }
        }
    }

    /// Parse JSON under the nesting cap, with key lines.
    fn read_json(&mut self, i: usize, text: &str) -> Option<(Value, json_lines::KeyLines)> {
        let lines = json_lines::scan(text);
        if lines.max_depth > self.input.limits.max_nesting {
            let (d, cap) = (lines.max_depth, self.input.limits.max_nesting);
            self.diag(
                i,
                None,
                Severity::Warn,
                DiagCode::DepthCap,
                format!("JSON nesting {d} exceeds the cap of {cap}"),
            );
            return None;
        }
        match serde_json::from_str::<Value>(text) {
            Ok(v) if v.is_object() => Some((v, lines)),
            Ok(_) => {
                self.diag(
                    i,
                    None,
                    Severity::Warn,
                    DiagCode::ParseError,
                    "top-level JSON value is not an object",
                );
                None
            }
            Err(e) => {
                let line = u32::try_from(e.line()).ok().filter(|l| *l > 0);
                self.diag(
                    i,
                    line,
                    Severity::Warn,
                    DiagCode::ParseError,
                    format!("invalid JSON: {e}"),
                );
                None
            }
        }
    }

    fn read_package_json(&mut self, i: usize, dir: String, text: &str) -> Option<Pkg> {
        let (v, lines) = self.read_json(i, text)?;
        let str_field = |k: &str| v.get(k).and_then(Value::as_str).map(str::to_string);
        let name = str_field("name").filter(|n| !n.trim().is_empty());
        let private = match v.get("private") {
            Some(Value::Bool(b)) => *b,
            Some(Value::String(s)) => s == "true",
            _ => false,
        };
        let workspaces = match v.get("workspaces") {
            None => None,
            Some(Value::Array(a)) => Some(string_items(a)),
            Some(Value::Object(o)) => Some(
                o.get("packages")
                    .and_then(Value::as_array)
                    .map(|a| string_items(a))
                    .unwrap_or_default(),
            ),
            Some(_) => {
                self.diag(
                    i,
                    lines.get("workspaces", None),
                    Severity::Warn,
                    DiagCode::ParseError,
                    "`workspaces` is neither an array nor an object",
                );
                None
            }
        };
        let is_list = |v: Option<&Value>| match v {
            None => true,
            Some(Value::Array(a)) => a.iter().all(Value::is_string),
            Some(_) => false,
        };
        let workspaces_unclear = match v.get("workspaces") {
            Some(Value::Object(o)) => !is_list(o.get("packages")),
            other => !is_list(other),
        };
        let mut deps = Vec::new();
        for (section, scope) in SECTIONS {
            match v.get(section) {
                None | Some(Value::Null) => {}
                Some(Value::Object(m)) => {
                    for (raw_name, spec) in m {
                        let spec = match spec {
                            Value::String(s) => s.clone(),
                            other => {
                                self.diag(
                                    i,
                                    lines.get(section, Some(raw_name)),
                                    Severity::Warn,
                                    DiagCode::ParseError,
                                    format!(
                                        "{section}.{raw_name}: specifier is not a string ({other})"
                                    ),
                                );
                                continue;
                            }
                        };
                        if raw_name.trim().is_empty() {
                            continue;
                        }
                        deps.push(Decl {
                            section,
                            scope,
                            raw_name: raw_name.clone(),
                            spec,
                            line: lines.get(section, Some(raw_name)),
                            only_bundled: false,
                        });
                    }
                }
                Some(_) => self.diag(
                    i,
                    lines.get(section, None),
                    Severity::Warn,
                    DiagCode::ParseError,
                    format!("`{section}` is not an object"),
                ),
            }
        }
        let optional_peers = v
            .get("peerDependenciesMeta")
            .and_then(Value::as_object)
            .into_iter()
            .flatten()
            .filter(|(_, meta)| meta.get("optional").and_then(Value::as_bool) == Some(true))
            .map(|(name, _)| name.clone())
            .collect();
        // One tool or a list of them, each with its `name`.
        let dev_engines = match v.get("devEngines").and_then(|e| e.get("packageManager")) {
            Some(Value::Array(all)) => all.as_slice(),
            Some(one) => std::slice::from_ref(one),
            None => &[],
        };
        let dev_engines = dev_engines
            .iter()
            .filter_map(|tool| tool.get("name")?.as_str())
            .map(str::to_string)
            .collect();
        let mut overrides = Vec::new();
        if let Some(rules) = v.get("overrides") {
            read_overrides(rules, None, &v, &mut HashMap::new(), &mut overrides);
        }
        let bundles = ["bundleDependencies", "bundledDependencies"]
            .iter()
            .filter_map(|key| v.get(key))
            .any(|names| match names {
                Value::Null | Value::Bool(false) => false,
                Value::Array(names) => !names.is_empty(),
                _ => true,
            });
        // npm up to version 6 takes a bundled package that is in no section as
        // one more of the `dependencies`. Later versions do not install it.
        let bundled = ["bundleDependencies", "bundledDependencies"]
            .into_iter()
            .find(|k| v.get(k).is_some_and(|b| b.is_array()));
        if let Some(key) = bundled {
            let mut known: HashSet<String> = deps.iter().map(|d| d.raw_name.clone()).collect();
            let names = v.get(key).and_then(Value::as_array).into_iter().flatten();
            for name in names.filter_map(Value::as_str) {
                if !name.trim().is_empty() && known.insert(name.to_string()) {
                    deps.push(Decl {
                        section: "dependencies",
                        scope: Scope::Compile,
                        raw_name: name.to_string(),
                        spec: "*".into(),
                        line: lines.get(key, None),
                        only_bundled: true,
                    });
                }
            }
        }
        let pnpm = v.get("pnpm");
        let inner = |k: &str| pnpm.and_then(|p| p.get(k));
        let mut changes = Changes::default();
        for (o, top, second) in [
            (v.get("overrides"), "overrides", None),
            (v.get("resolutions"), "resolutions", None),
            (inner("overrides"), "pnpm", Some("overrides")),
        ] {
            let line = lines.get(top, second);
            for (k, v) in o.and_then(Value::as_object).into_iter().flatten() {
                each_override(k, v, &mut |k, spec| {
                    changes
                        .overrides
                        .push((k.to_string(), spec.map(str::to_string), line));
                });
            }
        }
        for (e, top, second) in [
            (v.get("packageExtensions"), "packageExtensions", None),
            (
                inner("packageExtensions"),
                "pnpm",
                Some("packageExtensions"),
            ),
        ] {
            for (k, e) in e.and_then(Value::as_object).into_iter().flatten() {
                let adds = |k: &&str| match e.get(k) {
                    None | Some(Value::Null) => false,
                    Some(Value::Object(d)) => !d.is_empty(),
                    Some(_) => true,
                };
                if ADDS.iter().any(adds) {
                    changes.add_extension(k, lines.get(top, second));
                }
            }
        }
        let config = inner("configDependencies")
            .and_then(Value::as_object)
            .into_iter()
            .flatten()
            .map(|(name, c)| {
                let version = c
                    .as_str()
                    .or_else(|| c.get("integrity").and_then(Value::as_str));
                (
                    name.clone(),
                    version.map(config_version),
                    lines.get("pnpm", Some("configDependencies")),
                )
            })
            .collect();
        let extends = v
            .get("extends")
            .and_then(Value::as_array)
            .is_some_and(|a| !a.is_empty())
            .then(|| lines.get("extends", None));
        Some(Pkg {
            overrides,
            bundles,
            workspaces_unclear,
            config,
            changes,
            catalogs: bun_catalogs(&v, text),
            extends,
            file: i,
            dir,
            name_line: name.as_ref().and_then(|_| lines.get("name", None)),
            name,
            version: str_field("version"),
            private,
            package_manager: str_field("packageManager"),
            dev_engines,
            workspaces,
            optional_peers,
            deps,
        })
    }

    fn read_yaml(&mut self, i: usize, text: &str, top: Option<&[&str]>) -> Vec<yaml::Node> {
        let parsed = yaml::parse(text, top, self.input.limits.max_nesting);
        if parsed.depth_hit {
            let cap = self.input.limits.max_nesting;
            self.diag(
                i,
                None,
                Severity::Warn,
                DiagCode::DepthCap,
                format!("YAML nesting exceeds the cap of {cap}; deeper content skipped"),
            );
        }
        if parsed.unparsed > 0 {
            self.diag(
                i,
                parsed.first_unparsed,
                Severity::Info,
                DiagCode::ParseError,
                format!(
                    "{} YAML line(s) outside the supported subset were skipped",
                    parsed.unparsed
                ),
            );
        }
        parsed.docs
    }

    fn read_pnpm_workspace(&mut self, i: usize, text: &str) -> PnpmWorkspace {
        const LISTS: [&str; 1] = ["packages"];
        const MAPS: [&str; 6] = [
            "catalog",
            "catalogs",
            "configDependencies",
            "overrides",
            "packageExtensions",
            "include",
        ];
        let top = [&LISTS[..], &MAPS[..]].concat();
        let skipped = self.out.diagnostics.len();
        let docs = self.read_yaml(i, text, Some(&top));
        // Lines that were skipped, or a value of another shape than the key
        // has: a collection over several lines, an alias.
        let mut unread = (self.out.diagnostics.len() > skipped).then_some(None);
        for doc in &docs {
            for (key, n) in doc.entries() {
                let known = match &n.value {
                    yaml::Value::Null => true,
                    yaml::Value::Seq(items) => {
                        LISTS.contains(&key.as_str())
                            && items.iter().all(|x| {
                                (x.as_str().is_some() && !x.odd) || x.value == yaml::Value::Null
                            })
                    }
                    yaml::Value::Map(m) => {
                        // The entry of a catalog or an override is judged
                        // where it counts.
                        let literal = |n: &yaml::Node| {
                            !n.odd && n.entries().iter().all(|(k, n)| k != "<<" && !n.odd)
                        };
                        MAPS.contains(&key.as_str())
                            && m.iter().all(|(k, n)| {
                                k != "<<" && (key != "configDependencies" || literal(n))
                            })
                    }
                    yaml::Value::Str(_) => false,
                };
                if !known {
                    unread.get_or_insert(Some(n.line));
                }
            }
        }
        let mut notes: Vec<(Option<u32>, &str)> = Vec::new();
        notes.extend(unread.map(|line| (line, not_in_full::SECTION)));
        for doc in &docs {
            // Settings from elsewhere: one of the sections above, or any. A
            // catalog says nothing of a package before a `catalog:` uses it,
            // and one without its entry here is noted there.
            let away = |(_, what): &(String, yaml::Node)| {
                what.items().is_empty()
                    || what.items().iter().any(|s| {
                        let section = s.as_str().map(|s| s.split('.').next().unwrap_or(s));
                        section.is_none_or(|s| {
                            s.is_empty()
                                || s.contains('*')
                                || (top.contains(&s) && !matches!(s, "catalog" | "catalogs"))
                        })
                    })
            };
            if let Some(inc) = doc.get("include")
                && inc.entries().iter().any(away)
            {
                notes.push((Some(inc.line), not_in_full::SECTION));
            }
        }
        for (line, msg) in notes {
            let code = DiagCode::UnevaluatedExpression;
            self.diag(i, line, Severity::Info, code, msg);
        }
        let mut ws = PnpmWorkspace {
            file: i,
            ..PnpmWorkspace::default()
        };
        for doc in &docs {
            ws.changes.overrides.extend(yaml_overrides(doc));
            yaml_extensions(doc, &mut ws.changes);
            if let Some(p) = doc.get("packages") {
                ws.globs.extend(
                    p.items()
                        .iter()
                        .filter_map(|n| n.as_str())
                        .map(str::to_string),
                );
            }
            for (name, c) in doc
                .get("configDependencies")
                .map_or(&[][..], |c| c.entries())
            {
                if name == "<<" {
                    continue;
                }
                let version = c
                    .as_str()
                    .or_else(|| c.get("integrity").and_then(yaml::Node::as_str));
                ws.config
                    .push((name.clone(), version.map(config_version), Some(c.line)));
            }
        }
        ws.catalogs = yaml_catalogs(&docs);
        ws
    }

    /// The catalogs (yarn 4.10) and package extensions of a `.yarnrc.yml`.
    fn read_yarnrc(&mut self, i: usize, text: &str) -> YarnRc {
        let skipped = self.out.diagnostics.len();
        let docs = self.read_yaml(i, text, Some(&["catalog", "catalogs", "packageExtensions"]));
        let mut unread = (self.out.diagnostics.len() > skipped).then_some(None);
        for (_, n) in docs.iter().flat_map(yaml::Node::entries) {
            let known = match &n.value {
                yaml::Value::Null => true,
                yaml::Value::Map(m) => m.iter().all(|(k, _)| k != "<<"),
                _ => false,
            };
            if !known {
                unread.get_or_insert(Some(n.line));
            }
        }
        if let Some(line) = unread {
            let code = DiagCode::UnevaluatedExpression;
            self.diag(i, line, Severity::Info, code, not_in_full::SECTION);
        }
        let mut changes = Changes::default();
        for doc in &docs {
            yaml_extensions(doc, &mut changes);
        }
        YarnRc {
            file: i,
            catalogs: yaml_catalogs(&docs),
            changes,
        }
    }

    fn read_npm_lock(&mut self, i: usize, shrinkwrap: bool, text: &str) -> Option<Lock> {
        let (v, lines) = self.read_json(i, text)?;
        let mut packages = HashMap::new();
        if let Some(Value::Object(m)) = v.get("packages") {
            for (key, entry) in m {
                let folder = key.rsplit_once("node_modules/").map(|(_, name)| name);
                let name = entry.get("name").and_then(Value::as_str).or(folder);
                packages.insert(
                    key.clone(),
                    Locked {
                        name: name.map(str::to_string),
                        version: entry
                            .get("version")
                            .and_then(Value::as_str)
                            .map(str::to_string),
                        link: entry.get("link").and_then(Value::as_bool).unwrap_or(false),
                        line: lines.get("packages", Some(key)),
                    },
                );
            }
        }
        let mut v1 = HashMap::new();
        if packages.is_empty() {
            if let Some(Value::Object(m)) = v.get("dependencies") {
                for (name, entry) in m {
                    let version = entry.get("version").and_then(Value::as_str);
                    let alias = version.and_then(crate::facts::locks::npm::alias);
                    let (package, version) = match alias {
                        Some((package, version)) => (package, Some(version)),
                        None => (name.as_str(), version),
                    };
                    v1.insert(
                        name.clone(),
                        Locked {
                            name: Some(package.to_string()),
                            link: version.is_some_and(|s| s.starts_with("file:")),
                            version: version.map(str::to_string),
                            line: lines.get("dependencies", Some(name)),
                        },
                    );
                }
            }
        }
        Some(Lock::Npm {
            file: i,
            shrinkwrap,
            packages,
            v1,
            unknown: v
                .get("lockfileVersion")
                .is_some_and(|n| !matches!(n.as_u64(), Some(1..=3))),
        })
    }

    fn read_pnpm_lock(&mut self, i: usize, text: &str) -> Lock {
        let sections = [
            "importers",
            "lockfileVersion",
            "specifiers",
            "dependencies",
            "devDependencies",
            "optionalDependencies",
        ];
        let docs = self.read_yaml(i, text, Some(&sections));
        let mut importers = HashMap::new();
        for doc in &docs {
            let v5 = doc
                .get("lockfileVersion")
                .and_then(yaml::Node::as_str)
                .is_some_and(|s| s.starts_with('5'));
            let mut add = |importer: &str, node: &yaml::Node| {
                for (section, _) in SECTIONS {
                    let Some(sec) = node.get(section) else {
                        continue;
                    };
                    for (name, entry) in sec.entries() {
                        // v6+: {specifier, version}; v5: a bare version
                        // (specifier in the sibling `specifiers` map).
                        let raw = entry
                            .get("version")
                            .and_then(yaml::Node::as_str)
                            .or_else(|| entry.as_str());
                        let Some(raw) = raw else { continue };
                        let link = raw.starts_with("link:")
                            || raw.starts_with("file:")
                            || raw.starts_with("workspace:");
                        importers.insert(
                            (importer.to_string(), section.to_string(), name.clone()),
                            Locked {
                                name: None,
                                version: (!link).then(|| pnpm_version(raw, v5)),
                                link,
                                line: Some(entry.line),
                            },
                        );
                    }
                }
            };
            match doc.get("importers") {
                Some(imps) => {
                    for (importer, node) in imps.entries() {
                        add(importer, node);
                    }
                }
                // Single-project lockfiles (v5/v6) keep the sections at the top.
                None => add(".", doc),
            }
        }
        let known = |d: &yaml::Node| {
            d.get("lockfileVersion")
                .and_then(yaml::Node::as_str)
                .and_then(|v| v.split('.').next()?.parse::<u32>().ok())
                .is_some_and(|major| major <= 9)
        };
        Lock::Pnpm {
            file: i,
            importers,
            unknown: !docs.iter().any(known),
        }
    }

    fn read_yarn_lock(&mut self, i: usize, text: &str) -> Lock {
        let berry = text.lines().any(|l| l.starts_with("__metadata:"));
        let mut descriptors = HashMap::new();
        if berry {
            for doc in self.read_yaml(i, text, None) {
                for (key, node) in doc.entries() {
                    if key == "__metadata" {
                        continue;
                    }
                    let version = node.get("version").and_then(yaml::Node::as_str);
                    let resolution = node
                        .get("resolution")
                        .and_then(yaml::Node::as_str)
                        .unwrap_or("");
                    let link = resolution.contains("@workspace:")
                        || resolution.contains("@link:")
                        || resolution.contains("@portal:");
                    for d in key.split(',').map(str::trim).filter(|d| !d.is_empty()) {
                        descriptors.insert(
                            d.to_string(),
                            Locked {
                                name: None,
                                version: version.filter(|_| !link).map(str::to_string),
                                link,
                                line: Some(node.line),
                            },
                        );
                    }
                }
            }
        } else {
            descriptors = yarn_v1::parse(text);
        }
        Lock::Yarn {
            file: i,
            descriptors,
            berry,
        }
    }

    // -----------------------------------------------------------------------
    // Linking: modules, workspaces, publications, dependencies, locks
    // -----------------------------------------------------------------------

    fn link(
        &mut self,
        pkgs: &[Pkg],
        workspaces: &BTreeMap<String, PnpmWorkspace>,
        yarnrcs: &BTreeMap<String, YarnRc>,
        locks: &BTreeMap<String, Vec<Lock>>,
        steps: usize,
    ) {
        let by_dir: HashMap<&str, usize> = pkgs
            .iter()
            .enumerate()
            .map(|(i, p)| (p.dir.as_str(), i))
            .collect();
        let mut hidden = self.note_members(pkgs, workspaces, locks);

        // Each module's workspace root directory and parent module.
        let read: HashSet<usize> = pkgs.iter().map(|p| p.file).collect();
        let is_root = |p: &str| matches!(basename(p), "package.json" | "pnpm-workspace.yaml");
        let files: &'a [SourceFile] = self.input.files;
        let not_read = files
            .iter()
            .enumerate()
            .filter(|(i, f)| match basename(&f.path) {
                "package.json" => !read.contains(i),
                "pnpm-workspace.yaml" => std::str::from_utf8(&f.bytes).is_err(),
                _ => false,
            });
        let not_given = self.input.unread.iter().filter(|p| is_root(p));
        let unread: Vec<&str> = not_read
            .map(|(_, f)| f.path.as_str())
            .chain(not_given.map(String::as_str))
            .collect();
        let folders: Vec<&str> = unread.iter().map(|p| dirname(p)).collect();
        let mut searched = Workspaces::new(pkgs, workspaces, &folders, steps);
        let found: Vec<Workspace<'_>> = pkgs.iter().map(|p| searched.of(&p.dir)).collect();
        // One that is there and not read can be a member as well.
        let manifests = unread.iter().filter(|p| basename(p) == "package.json");
        for dir in manifests.map(|p| dirname(p)) {
            let of = searched.of(dir);
            let root = match of {
                Workspace::Member(root) | Workspace::Unknown(root) => Some(root),
                Workspace::None => None,
            };
            hidden.extend(root.map(str::to_string));
            hidden.extend(searched.in_doubt(dir, root).map(str::to_string));
        }
        let ws_root: Vec<&str> = pkgs
            .iter()
            .zip(&found)
            .map(|(p, of)| match of {
                Workspace::Member(root) => root,
                Workspace::None | Workspace::Unknown(_) => p.dir.as_str(),
            })
            .collect();
        self.note_unknown(pkgs, &by_dir, workspaces, &found);

        let mut by_name: HashMap<String, Vec<usize>> = HashMap::new();
        for (i, p) in pkgs.iter().enumerate() {
            if let Some(n) = &p.name {
                by_name
                    .entry(Coordinate::new(Ecosystem::Npm, n).name)
                    .or_default()
                    .push(i);
            }
        }

        // Modules.
        for (i, p) in pkgs.iter().enumerate() {
            let Some(src) = self.src(p.file) else {
                continue;
            };
            let root_dir = ws_root.get(i).copied().unwrap_or(&p.dir);
            let parent = (root_dir != p.dir)
                .then(|| by_dir.get(root_dir))
                .flatten()
                .map(|&r| ModuleIdx(u32::try_from(r).unwrap_or(u32::MAX)));
            let bs = build_system(root_dir, &by_dir, pkgs, workspaces, locks);
            let module = Module {
                ecosystem: Ecosystem::Npm,
                build_system: bs,
                path: p.dir.clone(),
                manifest_path: src.path.clone(),
                name: p.name.clone(),
                role: classify_role(&src.path),
                parent,
                // The `"name"` line; a package with no name has no line
                // that declares it.
                provenance: src.at(p.name.as_ref().and(p.name_line)),
            };
            // Modules are never dropped by the fact cap: dependency and
            // publication indices refer to them positionally.
            self.admit(p.file);
            self.out.modules.push(module);
        }

        // The files with catalogs for a root. bun has them in its package.json.
        let catalogs_at = |dir: &str| -> Vec<CatalogFile<'_>> {
            let file = |of, file, catalogs| CatalogFile { of, file, catalogs };
            let pnpm = workspaces
                .get(dir)
                .map(|w| file(BuildSystem::Pnpm, w.file, &w.catalogs));
            // yarn takes the settings of the folders above too.
            let yarn = ups(dir)
                .filter_map(|d| yarnrcs.get(d))
                .map(|rc| file(BuildSystem::Yarn, rc.file, &rc.catalogs));
            let bun = by_dir.get(dir).and_then(|&i| pkgs.get(i));
            let bun = bun.map(|p| file(BuildSystem::Bun, p.file, &p.catalogs));
            pnpm.into_iter().chain(yarn).chain(bun).collect()
        };

        let manager_at = |dir: &str| {
            let of = build_system(dir, &by_dir, pkgs, workspaces, locks);
            let root = by_dir.get(dir).and_then(|&i| pkgs.get(i));
            let named = root.and_then(|p| p.package_manager.as_deref());
            let known = named.and_then(manager_named).is_some();
            let locks = locks.get(dir).map_or(&[][..], Vec::as_slice);
            let berry = match named.and_then(|n| n.strip_prefix("yarn@")) {
                Some(version) => !version.starts_with("1."),
                None => locks
                    .iter()
                    .any(|l| matches!(l, Lock::Yarn { berry: true, .. })),
            };
            // As [`other_tool_folders`] has it, `devEngines` can name another
            // tool than the lockfile is from.
            let other = root.is_some_and(|p| {
                let engines = p.dev_engines.iter();
                p.package_manager.is_none()
                    && engines
                        .into_iter()
                        .any(|t| manager_named(&format!("{t}@")) != Some(of))
            });
            let word = match of {
                _ if other => Word::Unknown,
                BuildSystem::Yarn if berry => Word::Tag,
                _ if known || !locks.is_empty() => Word::Package,
                _ => Word::Unknown,
            };
            Manager { of, known, word }
        };

        // Publications and dependencies.
        // Lockfiles in use, and whether a package.json that uses it declares
        // anything. An example's declarations do not speak for the lockfile
        // of the project around it.
        let mut used_locks: BTreeMap<usize, (&Lock, bool)> = BTreeMap::new();
        for (i, p) in pkgs.iter().enumerate() {
            let midx = ModuleIdx(u32::try_from(i).unwrap_or(u32::MAX));
            let role = self
                .out
                .modules
                .get(i)
                .map_or(ModuleRole::Primary, |m| m.role);
            let bs = self
                .out
                .modules
                .get(i)
                .map_or(BuildSystem::Npm, |m| m.build_system);
            if let Some(name) = &p.name {
                let publishable = !p.private && role == ModuleRole::Primary;
                if publishable && !is_valid_npm_name(name) {
                    self.diag(
                        p.file,
                        p.name_line,
                        Severity::Info,
                        DiagCode::ParseError,
                        format!("{name:?} is not a valid npm package name; not a publication"),
                    );
                } else if publishable && self.admit(p.file) {
                    let prov = self.src(p.file).map(|s| s.at(p.name_line));
                    if let Some(provenance) = prov {
                        self.out.publications.push(Publication {
                            module: midx,
                            coordinate: Coordinate::new(Ecosystem::Npm, name),
                            version: p.version.clone(),
                            confidence: Confidence::Exact,
                            provenance,
                        });
                    }
                }
            }

            let root_dir = ws_root.get(i).copied().unwrap_or(&p.dir);
            let siblings = |target: &str| -> Option<usize> {
                by_name.get(target).and_then(|c| {
                    c.iter()
                        .copied()
                        .find(|&j| j != i && ws_root.get(j).copied() == Some(root_dir))
                })
            };
            let lock = choose_lock(root_dir, &p.dir, bs, locks);
            if let Some((_, l)) = lock {
                let speaks = !p.deps.is_empty()
                    && (role == ModuleRole::Primary
                        || self
                            .src(l.file())
                            .is_some_and(|s| classify_role(&s.path) != ModuleRole::Primary));
                used_locks.entry(l.file()).or_insert((l, false)).1 |= speaks;
            }
            let catalogs = catalogs_at(root_dir);
            let manager = manager_at(root_dir);
            // Why the package of a row is not certain.
            let mut unsure: BTreeSet<&str> = BTreeSet::new();

            for d in &p.deps {
                let catalog = match classify_spec(d.spec.trim()) {
                    Spec::Catalog(name) => {
                        let entry = catalog_entry(&catalogs, manager, name, &d.raw_name);
                        // It may be an alias: the package is not known then.
                        match entry {
                            None => {
                                unsure.insert(not_in_full::CATALOG);
                            }
                            Some(e) if !(e.sure && given(&d.raw_name, e.spec, manager).1) => {
                                unsure.insert(not_in_full::ENTRY);
                            }
                            Some(_) => {}
                        }
                        entry
                    }
                    Spec::Npm(_) | Spec::Workspace(_) => {
                        if !given(&d.raw_name, &d.spec, manager).1 {
                            unsure.insert(not_in_full::ENTRY);
                        }
                        None
                    }
                    _ => None,
                };
                let catalog_spec = catalog.map(|e| e.spec);
                let (coord_name, target, constraint) =
                    self.classify(p, i, d, manager, &by_name, &by_dir, &siblings, catalog_spec);
                let coordinate = Coordinate::new(Ecosystem::Npm, &coord_name);
                if self.admit(p.file) {
                    if let Some(src) = self.src(p.file) {
                        self.out.dependencies.push(Dependency {
                            published: None,
                            module: midx,
                            coordinate: coordinate.clone(),
                            raw_name: d.raw_name.clone(),
                            constraint: Some(constraint),
                            locked_version: None,
                            scope: d.scope,
                            source: DepSource::Declared,
                            target: target.clone(),
                            provenance: src.at(d.line),
                        });
                    }
                }
                if let Some(e) = catalog {
                    let range = e.spec.to_string();
                    if self.admit(e.file) {
                        if let Some(src) = self.src(e.file) {
                            self.out.dependencies.push(Dependency {
                                published: None,
                                module: midx,
                                coordinate: coordinate.clone(),
                                raw_name: d.raw_name.clone(),
                                constraint: Some(Constraint {
                                    parsed: is_semver_range(&range),
                                    raw: range,
                                }),
                                locked_version: None,
                                scope: d.scope,
                                source: DepSource::VersionCatalog,
                                target: target.clone(),
                                provenance: src.at(Some(e.line)),
                            });
                        }
                    }
                }
                if matches!(target, Resolution::InternalResolved { .. }) {
                    continue;
                }
                let Some((lock_dir, l)) = lock else { continue };
                let spec = catalog.map_or(d.spec.as_str(), |e| e.spec);
                let Some(locked) = lookup_lock(l, lock_dir, &p.dir, d, spec) else {
                    continue;
                };
                if locked.link {
                    continue;
                }
                let Some(version) = locked.version.clone() else {
                    continue;
                };
                // npm can have another package there than the one asked for:
                // an override gives it, or an alias of the root has that name.
                let name = locked.name.as_ref();
                let there = name.map(|n| Coordinate::new(Ecosystem::Npm, n));
                let (coordinate, target) = match there {
                    Some(there) if there != coordinate => (there, Resolution::Pending),
                    _ => (coordinate, target),
                };
                if self.admit(l.file()) {
                    if let Some(src) = self.src(l.file()) {
                        self.out.dependencies.push(Dependency {
                            published: None,
                            module: midx,
                            coordinate,
                            raw_name: d.raw_name.clone(),
                            constraint: None,
                            locked_version: Some(version),
                            scope: d.scope,
                            source: DepSource::Locked,
                            target,
                            provenance: src.at(locked.line),
                        });
                    }
                }
            }
            for msg in unsure {
                let code = DiagCode::UnevaluatedExpression;
                self.diag(p.file, None, Severity::Info, code, msg);
            }
        }

        // pnpm installs its config dependencies before all others, for the
        // settings and hooks of the root.
        let of_workspaces = workspaces
            .iter()
            .map(|(dir, ws)| (ws.file, by_dir.get(dir.as_str()).copied(), &ws.config));
        let of_packages = pkgs
            .iter()
            .enumerate()
            .map(|(i, p)| (p.file, Some(i), &p.config));
        for (file, at, config) in of_workspaces.chain(of_packages) {
            let Some(at) = at else {
                if !config.is_empty() {
                    let code = DiagCode::UnevaluatedExpression;
                    self.diag(file, None, Severity::Info, code, not_in_full::SECTION);
                }
                continue;
            };
            for (name, version, line) in config {
                if !self.admit(file) {
                    break;
                }
                if let Some(src) = self.src(file) {
                    self.out.dependencies.push(Dependency {
                        published: None,
                        module: ModuleIdx(u32::try_from(at).unwrap_or(u32::MAX)),
                        coordinate: Coordinate::new(Ecosystem::Npm, name),
                        raw_name: name.clone(),
                        constraint: version.as_ref().map(|v| Constraint {
                            raw: v.clone(),
                            parsed: is_semver_range(v),
                        }),
                        locked_version: None,
                        scope: Scope::Build,
                        source: DepSource::Declared,
                        target: Resolution::Pending,
                        provenance: src.at(*line),
                    });
                }
            }
        }
        let mut extended: BTreeSet<usize> = BTreeSet::new();
        let roots = pkgs.iter().enumerate().filter_map(|(i, p)| {
            let root = ws_root.get(i).copied() == Some(p.dir.as_str());
            root.then_some((p.file, p.dir.as_str(), &p.changes))
        });
        let of_pnpm = workspaces
            .iter()
            .map(|(dir, ws)| (ws.file, dir.as_str(), &ws.changes));
        // yarn takes the extensions of the folders above too.
        let of_yarn = yarnrcs
            .iter()
            .map(|(dir, rc)| (rc.file, dir.as_str(), &rc.changes));
        for (file, dir, changes) in roots.chain(of_pnpm).chain(of_yarn) {
            if let Some(line) = changes.unread {
                let code = DiagCode::UnevaluatedExpression;
                self.diag(file, line, Severity::Info, code, not_in_full::SECTION);
            }
            if !changes.overrides.is_empty() {
                let files = catalogs_at(dir);
                let manager = manager_at(dir);
                let of_root = by_dir.get(dir).and_then(|&i| pkgs.get(i));
                let mut of_root_by: HashMap<&str, Vec<&str>> = HashMap::new();
                for d in of_root.iter().flat_map(|p| &p.deps) {
                    of_root_by.entry(&d.raw_name).or_default().push(&d.spec);
                }
                let mut all = changes.overrides.iter();
                let elsewhere = all.find(|(key, spec, _)| {
                    crate::work::step(1);
                    let same = |spec: &str| {
                        let to = override_key(key)?;
                        // A folder of the repository has the name of its
                        // package.
                        let folder = || {
                            let at = join_rel(dir, folder_of(spec)?)?;
                            let found = pkgs.get(*by_dir.get(at.as_str())?)?;
                            let norm = |n: &str| Coordinate::new(Ecosystem::Npm, n).name;
                            Some(norm(found.name.as_deref()?) == norm(to))
                        };
                        (keeps(to, spec, &files, manager, &of_root_by) || folder() == Some(true))
                            .then_some(())
                    };
                    spec.as_deref().and_then(same).is_none()
                });
                if let Some((.., line)) = elsewhere {
                    let code = DiagCode::UnevaluatedExpression;
                    self.diag(file, *line, Severity::Info, code, not_in_full::ELSEWHERE);
                }
            }
            // An extension also counts for a package of the repository.
            for name in &changes.extended {
                crate::work::step(1);
                extended.extend(by_name.get(name).into_iter().flatten());
            }
        }
        for (i, p) in pkgs.iter().enumerate() {
            for (line, there) in [
                (p.extends.flatten(), p.extends.is_some()),
                (None, extended.contains(&i)),
            ] {
                if there {
                    let code = DiagCode::UnevaluatedExpression;
                    self.diag(p.file, line, Severity::Info, code, not_in_full::SECTION);
                }
            }
        }

        // Lockfiles of packages no package.json read here declares: a
        // workspace member that is not in the tree, or an outdated file.
        for (file, (l, declared)) in used_locks.iter() {
            if !declared && l.lists_packages() {
                self.diag(
                    *file,
                    None,
                    Severity::Info,
                    DiagCode::ParseError,
                    crate::model::unclaimed_lock::NPM_UNDECLARED,
                );
            }
        }

        // Lockfiles no package.json claims (e.g. Kotlin/JS `kotlin-js-store`).
        for ls in locks.values() {
            for l in ls {
                if !used_locks.contains_key(&l.file()) {
                    self.diag(
                        l.file(),
                        None,
                        Severity::Info,
                        DiagCode::ParseError,
                        crate::model::unclaimed_lock::NPM,
                    );
                }
            }
        }

        // For the lockfiles it counts as well what the search cannot see.
        let found: Vec<Workspace<'_>> = found
            .into_iter()
            .zip(pkgs)
            .map(|(of, p)| {
                let root = match of {
                    Workspace::Member(root) => Some(root),
                    Workspace::None => None,
                    Workspace::Unknown(_) => return of,
                };
                searched
                    .in_doubt(&p.dir, root)
                    .map_or(of, Workspace::Unknown)
            })
            .collect();
        self.join_locks(pkgs, &ws_root, &searched, &found, &hidden);
    }

    /// Say at a workspace that its globs were not compared with every
    /// package below it.
    fn note_unknown(
        &mut self,
        pkgs: &[Pkg],
        by_dir: &HashMap<&str, usize>,
        pnpm: &BTreeMap<String, PnpmWorkspace>,
        found: &[Workspace<'_>],
    ) {
        let mut said: BTreeSet<&str> = BTreeSet::new();
        for of in found {
            if let Workspace::Unknown(folder) = of {
                said.insert(folder);
            }
        }
        for folder in said {
            let own = by_dir.get(folder).and_then(|&i| pkgs.get(i));
            let files = [own.map(|p| p.file), pnpm.get(folder).map(|ws| ws.file)];
            for file in files.into_iter().flatten() {
                self.diag(
                    file,
                    None,
                    Severity::Warn,
                    DiagCode::CountCap,
                    "too many workspace globs and packages to compare them all; \
                     which packages are members is not known",
                );
            }
        }
    }

    /// Fill [`ParseOutput::locks`]: every lockfile, and under each the
    /// modules it is in force for.
    ///
    /// The lockfile in force is the one [`choose_lock`] takes, but here a
    /// file that could not be read counts too. The tool uses it all the
    /// same, so another lockfile must not answer in its place.
    ///
    /// `hidden`: the workspaces that can have a member behind a link, or one
    /// whose manifest was not read. What the lockfile should hold of that
    /// member is not known.
    fn join_locks(
        &mut self,
        pkgs: &[Pkg],
        ws_root: &[&str],
        searched: &Workspaces<'_>,
        found: &[Workspace<'_>],
        hidden: &HashSet<String>,
    ) {
        let files: &'a [SourceFile] = self.input.files;
        let mut given: BTreeMap<&str, Vec<Given>> = BTreeMap::new();
        for (i, f) in files.iter().enumerate() {
            let (tool, shrinkwrap) = match basename(&f.path) {
                "package-lock.json" => (BuildSystem::Npm, false),
                "npm-shrinkwrap.json" => (BuildSystem::Npm, true),
                "pnpm-lock.yaml" => (BuildSystem::Pnpm, false),
                "yarn.lock" => (BuildSystem::Yarn, false),
                _ => continue,
            };
            let dir = given.entry(dirname(&f.path)).or_default();
            dir.push((i, tool, shrinkwrap));
        }
        if given.is_empty() {
            return;
        }
        let not_npm = other_tool_folders(pkgs, files);
        // By the place of their folder, and whether that uses another tool.
        let given_at: HashMap<usize, (&Vec<Given>, bool)> = given
            .iter()
            .filter_map(|(dir, locks)| {
                let at = searched.folders.find(dir)?;
                Some((at, (locks, not_npm.contains(dir))))
            })
            .collect();
        // The workspaces of which it is not known whether they name a package.
        let doubted: HashSet<&str> = found
            .iter()
            .filter_map(|of| match of {
                Workspace::Unknown(folder) => Some(*folder),
                _ => None,
            })
            .collect();
        let by_dir: HashMap<&str, &Pkg> = pkgs.iter().map(|p| (p.dir.as_str(), p)).collect();
        let left = RefCell::new(Work::new(globs::MAX_STEPS));
        let mut in_force: HashMap<usize, Vec<usize>> = HashMap::new();
        for (i, p) in pkgs.iter().enumerate() {
            let bs = self
                .out
                .modules
                .get(i)
                .map_or(BuildSystem::Npm, |m| m.build_system);
            if bs == BuildSystem::Bun {
                // Its lockfile is not read, and one of another tool beside
                // it does not say what bun installs.
                continue;
            }
            let root = ws_root.get(i).copied().unwrap_or(&p.dir);
            // The root's tool installs its members too. A member that names
            // one of its own does not use npm's file beside it.
            let root_other = not_npm.contains(root);
            let pick = |locks: &Vec<Given>, other: bool| {
                locks
                    .iter()
                    .filter(|(_, tool, _)| !((root_other || other) && *tool == BuildSystem::Npm))
                    .min_by_key(|(_, tool, shrinkwrap)| lock_rank(*tool, *shrinkwrap, bs))
                    .map(|(file, ..)| *file)
            };
            let mut lock = [root, p.dir.as_str()]
                .into_iter()
                .find_map(|d| pick(given.get(d)?, not_npm.contains(d)));
            // Where the workspace is not known, any one above can be it. The
            // nearest lockfile then says that the package is not compared.
            if lock.is_none() && matches!(found.get(i), Some(Workspace::Unknown(_))) {
                lock = searched.above(&p.dir).find_map(|at| {
                    let (locks, other) = given_at.get(&at)?;
                    pick(locks, *other)
                });
            }
            if let Some(file) = lock {
                in_force.entry(file).or_default().push(i);
            }
        }

        let cut = cut_files(&self.out.diagnostics);
        let in_full = |p: &Pkg| files.get(p.file).is_some_and(|f| !cut.contains(&f.path));
        fn declare<'p>(p: &'p Pkg, dir: &str, in_full: bool) -> npm_join::Package<'p> {
            let of = |only_bundled: bool| {
                let deps = p.deps.iter().filter(|d| d.only_bundled == only_bundled);
                deps.map(|d| declared(p, d)).collect()
            };
            npm_join::Package {
                dir: dir.to_string(),
                name: p.name.as_deref(),
                version: p.version.as_deref(),
                in_full,
                bundles: p.bundles,
                declared: of(false),
                only_bundled: of(true),
            }
        }
        let package = |p, dir: &str| declare(p, dir, in_full(p));
        let midx = |i: usize| ModuleIdx(u32::try_from(i).unwrap_or(u32::MAX));
        for (dir, locks) in &given {
            for (file, tool, _) in locks {
                let Some(src) = files.get(*file) else {
                    continue;
                };
                let of = in_force.remove(file).unwrap_or_default();
                let of = of.iter().filter_map(|i| Some((*i, pkgs.get(*i)?)));
                let format = match tool {
                    BuildSystem::Pnpm => LockFormat::Pnpm,
                    BuildSystem::Yarn => LockFormat::Yarn,
                    _ => LockFormat::Npm,
                };
                let occurrence = if format == LockFormat::Npm {
                    let mut members_known = !doubted.contains(dir) && !hidden.contains(*dir);
                    let mut manifests: Vec<npm_join::Manifest<'_>> = Vec::new();
                    for (i, p) in of {
                        let in_force = !matches!(found.get(i), Some(Workspace::Unknown(_)));
                        members_known &= in_force;
                        manifests.push(npm_join::Manifest {
                            module: midx(i),
                            // A lockfile in force is in the module's folder
                            // or in one above it.
                            package: package(p, from_folder(dir, &p.dir)),
                            in_force,
                        });
                    }
                    let root = by_dir.get(dir);
                    let rest = npm_join::Rest {
                        overrides: root.map_or(&[], |p| &p.overrides),
                        members_known: members_known && root.is_some(),
                        work: &left,
                    };
                    let other = |rel: &str| {
                        let folder = join_rel(dir, rel)?;
                        let p = by_dir.get(folder.as_str())?;
                        // Many lockfiles can lead to one package.
                        let mut left = left.borrow_mut();
                        left.spend(1 + 16 * p.deps.len()).ok()?;
                        Some(package(p, rel))
                    };
                    npm_join::occurrence(
                        src,
                        &manifests,
                        rest,
                        other,
                        self.input.limits,
                        &LockCaps::DEFAULT,
                    )
                } else {
                    not_parsed(
                        src,
                        format,
                        of.map(|(i, p)| (midx(i), in_full(p), !p.deps.is_empty())),
                    )
                };
                self.out.locks.push(occurrence);
            }
        }
    }

    /// Note the workspace members that have no `package.json` here: one that
    /// is named and not in the tree, one that is a symbolic link, and one
    /// that only a lockfile has. Returns the folders of the workspaces that
    /// can have a member behind a link.
    fn note_members(
        &mut self,
        pkgs: &[Pkg],
        workspaces: &BTreeMap<String, PnpmWorkspace>,
        locks: &BTreeMap<String, Vec<Lock>>,
    ) -> HashSet<String> {
        let have: HashSet<&str> = self
            .input
            .files
            .iter()
            .filter(|f| basename(&f.path) == "package.json")
            .map(|f| dirname(&f.path))
            .collect();
        let has = |dir: &str, member: &str| {
            crate::work::step(1);
            join_rel(dir, member).is_some_and(|p| have.contains(p.as_str()))
        };
        let own = pkgs
            .iter()
            .filter(|p| p.workspaces.is_some() || p.workspaces_unclear)
            .map(|p| {
                let globs = p.workspaces.as_deref().unwrap_or(&[]);
                (p.file, p.dir.as_str(), globs, p.workspaces_unclear)
            });
        let pnpm = workspaces
            .iter()
            .map(|(dir, ws)| (ws.file, dir.as_str(), &ws.globs[..], false));
        let (files, all): (Vec<usize>, Vec<members::Workspace<'_>>) = own
            .chain(pnpm)
            .map(|(file, dir, globs, unclear)| {
                let mut members = Members::new(globs.iter().map(String::as_str), Syntax::Npm);
                if unclear {
                    members = members.not_all();
                }
                let exclude = HashSet::new();
                (
                    file,
                    members::Workspace {
                        dir,
                        members,
                        exclude,
                    },
                )
            })
            .unzip();
        // An installed package is no member.
        let links: Vec<String> = self
            .input
            .symlinks
            .iter()
            .filter(|l| !l.split('/').any(|s| s == "node_modules"))
            .cloned()
            .collect();
        let found = members::notes(&all, &links, &have);
        let hidden = all.iter().zip(&found).filter(|(_, found)| found.hidden);
        let hidden = hidden.map(|(w, _)| w.dir.to_string()).collect();
        let mut notes: Vec<(usize, &str)> = files
            .into_iter()
            .zip(found)
            .filter_map(|(file, found)| Some((file, found.note?)))
            .collect();
        for (dir, l) in locks
            .iter()
            .flat_map(|(d, ls)| ls.iter().map(move |l| (d, l)))
        {
            let gone = match l {
                Lock::Npm { packages, .. } => packages.iter().any(|(k, l)| {
                    !k.is_empty() && !l.link && !k.contains("node_modules") && !has(dir, k)
                }),
                Lock::Pnpm { importers, .. } => {
                    importers.keys().any(|(i, ..)| i != "." && !has(dir, i))
                }
                Lock::Yarn { .. } => false,
            };
            if gone {
                notes.push((l.file(), crate::model::not_in_full::LOCKED_MEMBER));
            }
        }
        for (file, msg) in notes {
            self.diag(
                file,
                None,
                Severity::Info,
                DiagCode::UnevaluatedExpression,
                msg,
            );
        }
        hidden
    }

    /// Coordinate name, resolution and declared constraint of one declaration;
    /// `entry` is the spec in its catalog, for `catalog:`.
    #[allow(clippy::too_many_arguments)]
    fn classify(
        &mut self,
        p: &Pkg,
        i: usize,
        d: &Decl,
        manager: Manager,
        by_name: &HashMap<String, Vec<usize>>,
        by_dir: &HashMap<&str, usize>,
        siblings: &dyn Fn(&str) -> Option<usize>,
        entry: Option<&str>,
    ) -> (String, Resolution, Constraint) {
        let internal = |j: usize| Resolution::InternalResolved {
            module: ModuleIdx(u32::try_from(j).unwrap_or(u32::MAX)),
        };
        let constraint = |parsed: bool| Constraint {
            raw: d.spec.clone(),
            parsed,
        };
        let norm = |n: &str| Coordinate::new(Ecosystem::Npm, n).name;
        let spec = d.spec.trim();
        match classify_spec(spec) {
            Spec::Workspace(rest) => {
                let name = given(&d.raw_name, spec, manager).0;
                let target = norm(name);
                let res = siblings(&target)
                    .or_else(|| {
                        by_name
                            .get(&target)
                            .and_then(|c| c.iter().copied().find(|&j| j != i))
                    })
                    .map(internal)
                    .unwrap_or_else(|| Resolution::Unresolved {
                        reason: format!(
                            "workspace:{rest} but no package named {target} in this snapshot"
                        ),
                    });
                (name.to_string(), res, constraint(false))
            }
            Spec::Path(kind, path) => {
                let res = match join_rel(&p.dir, path) {
                    Some(dir) => match by_dir.get(dir.as_str()) {
                        Some(&j) if j != i => internal(j),
                        _ => Resolution::Unresolved {
                            reason: format!(
                                "{kind}{path}: no package.json at {dir:?} in this snapshot"
                            ),
                        },
                    },
                    None => Resolution::Unresolved {
                        reason: format!("{kind}{path}: path leaves the repository"),
                    },
                };
                (d.raw_name.clone(), res, constraint(false))
            }
            Spec::Git(url) => (
                d.raw_name.clone(),
                Resolution::Unresolved {
                    reason: format!("git dependency: {url}"),
                },
                constraint(false),
            ),
            Spec::Url(url) => (
                d.raw_name.clone(),
                Resolution::Unresolved {
                    reason: format!("tarball URL dependency: {url}"),
                },
                constraint(false),
            ),
            Spec::Other(proto) => (
                d.raw_name.clone(),
                Resolution::Unresolved {
                    reason: format!("unsupported {proto} specifier"),
                },
                constraint(false),
            ),
            Spec::Npm(_) => {
                let target = given(&d.raw_name, spec, manager).0;
                // `raw` keeps the whole `npm:target@range` text, which the
                // range grammar does not accept; the locked row has the version.
                let res = siblings(&norm(target)).map_or(Resolution::Pending, internal);
                (target.to_string(), res, constraint(false))
            }
            Spec::Catalog(name) => {
                if entry.is_none() {
                    self.diag(
                        p.file,
                        d.line,
                        Severity::Warn,
                        DiagCode::UnknownCatalogAlias,
                        format!("{}: catalog {name:?} has no entry for it", d.raw_name),
                    );
                }
                // An alias there is what it is in the manifest.
                let target = entry.map_or(d.raw_name.as_str(), |spec| {
                    given(&d.raw_name, spec, manager).0
                });
                let res = siblings(&norm(target)).map_or(Resolution::Pending, internal);
                (target.to_string(), res, constraint(false))
            }
            Spec::Range(range) => {
                let res = siblings(&norm(&d.raw_name)).map_or(Resolution::Pending, internal);
                let parsed = is_semver_range(range);
                if !parsed {
                    self.diag(
                        p.file,
                        d.line,
                        Severity::Info,
                        DiagCode::ParseError,
                        format!(
                            "{}.{}: {range:?} is not a semver range (dist-tag?)",
                            d.section, d.raw_name
                        ),
                    );
                }
                (d.raw_name.clone(), res, constraint(parsed))
            }
        }
    }
}

/// npm's name rules, leniently (legacy names may contain uppercase): at most
/// 214 bytes, URL-safe characters, an optional `@scope/` prefix, and no
/// leading `.` or `_`.
fn is_valid_npm_name(name: &str) -> bool {
    let ok_part = |s: &str| {
        !s.is_empty()
            && !s.starts_with(['.', '_'])
            && s.chars().all(|c| {
                c.is_ascii_alphanumeric()
                    || matches!(c, '-' | '.' | '_' | '~' | '!' | '*' | '\'' | '(' | ')')
            })
    };
    if name.len() > 214 {
        return false;
    }
    match name.strip_prefix('@') {
        Some(scoped) => scoped
            .split_once('/')
            .is_some_and(|(scope, pkg)| ok_part(scope) && ok_part(pkg)),
        None => ok_part(name),
    }
}

/// What a package extension can add to a package.
const ADDS: [&str; 3] = ["dependencies", "optionalDependencies", "peerDependencies"];

/// What an entry of a catalog, an override or an `npm:` or `workspace:`
/// specifier stands for. Only the forms that are understood completely have a
/// variant of their own.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Entry<'a> {
    /// A range or a tag of the package that the entry is for: `^1.0.0`,
    /// `next`, `npm:^1.0.0`, `workspace:^`.
    Same,
    /// `npm:name@range`, `workspace:name@range`, `npm:@scope/name`, or
    /// `patch:name@range#file`.
    Package(&'a str),
    /// `npm:word`.
    Word(&'a str),
    /// `catalog:name`.
    Catalog(&'a str),
    /// `$name`: what the root has for `name` (overrides only).
    Root(&'a str),
    /// `-`: pnpm takes the dependency away (overrides only).
    Gone,
    /// Anything else.
    Other,
}

fn entry_of(spec: &str) -> Entry<'_> {
    let spec = spec.trim();
    let range = |r: &str| is_semver_range(r) || is_tag(r);
    if let Some(rest) = spec.strip_prefix("npm:") {
        return match name_and_range(rest) {
            _ if is_semver_range(rest) => Entry::Same,
            Some((name, r)) if range(r) => Entry::Package(name),
            Some(_) => Entry::Other,
            None if rest.starts_with('@') && is_valid_npm_name(rest) => Entry::Package(rest),
            None if is_valid_npm_name(rest) => Entry::Word(rest),
            None => Entry::Other,
        };
    }
    // yarn: a patch of that same package.
    if let Some(rest) = spec.strip_prefix("patch:") {
        let source = rest.split('#').next().unwrap_or(rest);
        return match name_and_range(source) {
            Some((name, r)) => {
                let r = r.replacen("%3A", ":", 1);
                match range(r.strip_prefix("npm:").unwrap_or(&r)) {
                    true => Entry::Package(name),
                    false => Entry::Other,
                }
            }
            None => Entry::Other,
        };
    }
    let own = |r: &str| matches!(r, "^" | "~") || is_semver_range(r);
    if let Some(rest) = spec.strip_prefix("workspace:") {
        return match name_and_range(rest) {
            _ if own(rest) => Entry::Same,
            Some((name, r)) if own(r) => Entry::Package(name),
            _ => Entry::Other,
        };
    }
    if let Spec::Catalog(name) = classify_spec(spec) {
        return Entry::Catalog(name);
    }
    match spec.strip_prefix('$') {
        Some(name) if is_valid_npm_name(name) => Entry::Root(name),
        _ if spec == "-" => Entry::Gone,
        _ if range(spec) => Entry::Same,
        _ => Entry::Other,
    }
}

/// The workspaces of a snapshot: folders with globs that name their members.
struct Workspaces<'p> {
    /// The folders of all packages and all workspaces.
    folders: Folders<'p>,
    /// How many parts the path of each has.
    depths: Vec<usize>,
    /// The globs of each folder: those of its `pnpm-workspace.yaml`, and
    /// those of both files.
    globs: Vec<[Option<Selection<'p>>; 2]>,
    /// Of each folder, the folders below which a glob that is not read can
    /// name a package. `""`: all of them, also if the file that would say it
    /// was not read.
    unclear: Vec<Starts>,
    work: Work,
}

/// A lockfile of a folder: the file, its tool, and whether it is a shrinkwrap.
type Given = (usize, BuildSystem, bool);

/// The workspace of a package.
#[derive(Debug, Clone, Copy)]
enum Workspace<'p> {
    /// The package is a member of the one in this folder.
    Member(&'p str),
    None,
    /// The search took too many steps. It ended at this folder.
    Unknown(&'p str),
}

impl<'p> Workspaces<'p> {
    fn new(
        pkgs: &'p [Pkg],
        pnpm: &'p BTreeMap<String, PnpmWorkspace>,
        unread: &[&'p str],
        steps: usize,
    ) -> Self {
        let dirs = pkgs.iter().map(|p| p.dir.as_str());
        let dirs = dirs.chain(unread.iter().copied());
        let folders = Folders::new(dirs.chain(pnpm.keys().map(String::as_str)));
        let mut texts: Vec<[Option<Vec<&str>>; 2]> = vec![[None, None]; folders.len()];
        for p in pkgs {
            if let (Some(at), Some(globs)) = (folders.find(&p.dir), &p.workspaces) {
                let both = texts[at][1].get_or_insert_default();
                both.extend(globs.iter().map(String::as_str));
            }
        }
        for (dir, ws) in pnpm {
            if let Some(at) = folders.find(dir) {
                for of in &mut texts[at] {
                    let all = of.get_or_insert_default();
                    all.extend(ws.globs.iter().map(String::as_str));
                }
            }
        }
        let mut unclear: Vec<Vec<String>> = vec![Vec::new(); folders.len()];
        let all = pkgs.iter().filter(|p| p.workspaces_unclear);
        for dir in all.map(|p| p.dir.as_str()).chain(unread.iter().copied()) {
            if let Some(at) = folders.find(dir) {
                unclear[at].push(String::new());
            }
        }
        for (of, texts) in unclear.iter_mut().zip(&texts) {
            of.extend(
                texts[1]
                    .iter()
                    .flatten()
                    .filter_map(|t| globs::not_read_below(t)),
            );
        }
        let depth = |at| globs::parts(folders.path(at)).len();
        Workspaces {
            depths: (0..folders.len()).map(depth).collect(),
            folders,
            unclear: unclear.into_iter().map(Starts::new).collect(),
            globs: texts
                .into_iter()
                .map(|both| both.map(|t| t.map(Selection::new)))
                .collect(),
            work: Work::new(steps),
        }
    }

    /// pnpm reads only `pnpm-workspace.yaml`: inside a pnpm workspace a
    /// member's own `package.json` `workspaces` field does not make it a
    /// nested root, so pnpm membership wins over it.
    fn of(&mut self, dir: &str) -> Workspace<'p> {
        let Some(at) = self.folders.find(dir) else {
            return Workspace::None;
        };
        let path = globs::parts(dir);
        for which in [0, 1] {
            match self.search(at, &path, which) {
                Workspace::None => {}
                found => return found,
            }
        }
        Workspace::None
    }

    /// The nearest folder above a package that can be its workspace, and it
    /// is not known whether it is. `root`: the one that names it, if there is
    /// one. npm takes the first that does, from the package upwards.
    fn in_doubt(&mut self, dir: &str, root: Option<&str>) -> Option<&'p str> {
        let at = self.folders.find(dir)?;
        let mut next = self.folders.above(at);
        while let Some(above) = next {
            next = self.folders.above(above);
            let folder = self.folders.path(above);
            let of = &self.unclear[above];
            if self.work.spend(1).is_err() || of.has_start_of(from_folder(folder, dir)) {
                return Some(folder);
            }
            if root == Some(folder) {
                return None;
            }
        }
        None
    }

    /// The places of the workspaces above a package, the nearest first.
    fn above(&self, dir: &str) -> impl Iterator<Item = usize> {
        let up = |at: &usize| self.folders.above(*at);
        std::iter::successors(self.folders.find(dir).and_then(|at| up(&at)), up).filter(|at| {
            self.globs[*at].iter().any(Option::is_some) || !self.unclear[*at].is_empty()
        })
    }

    /// The nearest workspace above whose globs name the package.
    fn search(&mut self, at: usize, path: &[&str], which: usize) -> Workspace<'p> {
        // What is installed is no member of a workspace above it.
        let installed = path.iter().rposition(|p| *p == "node_modules");
        let mut next = self.folders.above(at);
        while let Some(root) = next {
            next = self.folders.above(root);
            let folder = self.folders.path(root);
            if self.work.spend(1).is_err() {
                return Workspace::Unknown(folder);
            }
            let Some(globs) = &self.globs[root][which] else {
                continue;
            };
            let depth = self.depths[root];
            if installed.is_some_and(|i| i >= depth) {
                return Workspace::None;
            }
            let rel = from_folder(folder, self.folders.path(at));
            match globs.selects(rel, &path[depth..], &mut self.work) {
                Ok(true) => return Workspace::Member(folder),
                Ok(false) => {}
                Err(UsedUp) => return Workspace::Unknown(folder),
            }
        }
        Workspace::None
    }
}

/// `next`, `beta-2`: a word that can be a dist-tag.
fn is_tag(s: &str) -> bool {
    s.starts_with(|c: char| c.is_ascii_alphabetic())
        && s.chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
}

/// `name@rest` with a name that npm allows.
fn name_and_range(s: &str) -> Option<(&str, &str)> {
    let at = s.get(1..)?.find('@')? + 1;
    let (name, range) = (s.get(..at)?, s.get(at + 1..)?);
    is_valid_npm_name(name).then_some((name, range))
}

/// The package that `spec` gives under the name `key`, and whether that is
/// certain. An entry that points to another place is not.
fn given<'s>(key: &'s str, spec: &'s str, manager: Manager) -> (&'s str, bool) {
    match entry_of(spec) {
        // Only yarn has these; for another tool it can be a path.
        Entry::Package(name) if spec.trim_start().starts_with("patch:") => {
            (name, manager.of == BuildSystem::Yarn)
        }
        Entry::Same => (key, true),
        Entry::Package(name) => (name, true),
        Entry::Word(name) => match manager.word {
            Word::Tag => (key, true),
            Word::Package => (name, true),
            Word::Unknown => (name, false),
        },
        Entry::Catalog(_) | Entry::Root(_) | Entry::Gone | Entry::Other => (key, false),
    }
}

/// Whether the override of `key` to `spec` is that same package for certain.
fn keeps(
    key: &str,
    spec: &str,
    files: &[CatalogFile<'_>],
    manager: Manager,
    root: &HashMap<&str, Vec<&str>>,
) -> bool {
    let is_key = |spec: &str| {
        let norm = |n: &str| Coordinate::new(Ecosystem::Npm, n).name;
        let (name, sure) = given(key, spec, manager);
        sure && norm(name) == norm(key)
    };
    match entry_of(spec) {
        Entry::Gone => true,
        Entry::Catalog(name) => {
            catalog_entry(files, manager, name, key).is_some_and(|e| e.sure && is_key(e.spec))
        }
        Entry::Root(name) => root
            .get(name)
            .is_some_and(|specs| specs.iter().all(|s| is_key(s))),
        _ => is_key(spec),
    }
}

/// The folder that a `link:`, `file:`, `portal:` or `workspace:` spec names.
fn folder_of(spec: &str) -> Option<&str> {
    let kinds = ["link:", "file:", "portal:", "workspace:"];
    kinds.iter().find_map(|k| spec.trim().strip_prefix(k))
}

/// The package that the key of an override or an extension names, if the key
/// is of a form that is understood.
fn override_key(key: &str) -> Option<&str> {
    Some(crate::facts::eco::override_target(key.trim())).filter(|n| is_valid_npm_name(n))
}

/// Every package that the entry `key` of `overrides` or `resolutions` gives
/// another spec, with that spec if it is a text.
fn each_override(key: &str, v: &Value, f: &mut impl FnMut(&str, Option<&str>)) {
    match v {
        // `"."` is the package of the object itself.
        Value::Object(o) => {
            for (k, v) in o {
                each_override(if k == "." { key } else { k }, v, f);
            }
        }
        v => f(key, v.as_str()),
    }
}

/// `other@range` of a `workspace:` specifier for a package under another name.
/// A range alone and a path name none.
pub(crate) fn workspace_alias(rest: &str) -> Option<(&str, &str)> {
    name_and_range(rest)
}

/// The `overrides` of a document of `pnpm-workspace.yaml`.
fn yaml_overrides(doc: &yaml::Node) -> impl Iterator<Item = Override> + '_ {
    let all = doc.get("overrides").map_or(&[][..], |o| o.entries());
    all.iter().map(|(k, v)| {
        let spec = v.as_str().filter(|_| !v.odd);
        (k.clone(), spec.map(str::to_string), Some(v.line))
    })
}

/// [`yaml_overrides`] of a file, for the facts.
pub(crate) fn workspace_overrides(text: &str, max_nesting: usize) -> Vec<Override> {
    let docs = yaml::parse(text, Some(&["overrides"]), max_nesting).docs;
    docs.iter().flat_map(yaml_overrides).collect()
}

/// The `packageExtensions` of a document that add a dependency.
fn yaml_extensions(doc: &yaml::Node, changes: &mut Changes) {
    let all = doc.get("packageExtensions");
    for (k, e) in all.map_or(&[][..], |e| e.entries()) {
        let adds = match &e.value {
            yaml::Value::Null => false,
            yaml::Value::Map(m) => {
                m.iter().any(|(k, _)| k == "<<") || ADDS.iter().any(|k| has_content(e.get(k)))
            }
            // An alias, or a collection over several lines.
            _ => true,
        };
        if adds && k != "<<" {
            changes.add_extension(k, Some(e.line));
        }
    }
}

/// Whether a YAML value is there and not empty.
fn has_content(n: Option<&yaml::Node>) -> bool {
    n.is_some_and(|n| match &n.value {
        yaml::Value::Null => false,
        yaml::Value::Str(_) => true,
        yaml::Value::Seq(s) => !s.is_empty(),
        yaml::Value::Map(m) => !m.is_empty(),
    })
}

/// `1.0.0+sha512-…` → `1.0.0`: the version of a config dependency.
fn config_version(s: &str) -> String {
    s.split('+').next().unwrap_or(s).trim().to_string()
}

fn string_items(a: &[Value]) -> Vec<String> {
    a.iter()
        .filter_map(Value::as_str)
        .map(str::to_string)
        .collect()
}

/// The `catalog` and `catalogs` of a `pnpm-workspace.yaml` or `.yarnrc.yml`.
fn yaml_catalogs(docs: &[yaml::Node]) -> Catalogs {
    let mut out = Catalogs::new();
    let mut add = |name: &str, c: &yaml::Node| {
        let to = out.entry(name.to_string()).or_default();
        for (package, v) in c.entries() {
            let new = CatalogEntry {
                spec: v.as_str().unwrap_or("").to_string(),
                line: v.line,
                sure: v.as_str().is_some() && !v.odd,
            };
            add_entry(to, package, new);
        }
    };
    for doc in docs {
        if let Some(c) = doc.get("catalog") {
            add("default", c);
        }
        for (name, c) in doc.get("catalogs").map_or(&[][..], |c| c.entries()) {
            add(name, c);
        }
    }
    out
}

/// The `catalog` and `catalogs` of a `package.json`, beside or in its
/// `workspaces`.
fn bun_catalogs(v: &Value, text: &str) -> Catalogs {
    let mut out = Catalogs::new();
    let inside = v.get("workspaces");
    let any = |v: &Value| v.get("catalog").is_some() || v.get("catalogs").is_some();
    if !any(v) && !inside.is_some_and(any) {
        return out;
    }
    let mut seen: HashSet<String> = HashSet::new();
    json_lines::walk(text, |path, line| {
        let path: Vec<&str> = path.iter().map(String::as_str).collect();
        let (at, rest) = match path.as_slice() {
            ["workspaces", rest @ ..] => (inside, rest),
            rest => (Some(v), rest),
        };
        let (catalog, package, spec) = match rest {
            ["catalog", p] => ("default", *p, at.and_then(|v| v.get("catalog")?.get(p))),
            ["catalogs", c, p] => (*c, *p, at.and_then(|v| v.get("catalogs")?.get(c)?.get(p))),
            _ => return,
        };
        if let Some(spec) = spec.and_then(Value::as_str) {
            let to = out.entry(catalog.to_string()).or_default();
            // A key that is there twice has the last value here; not every
            // tool takes that one.
            let new = CatalogEntry {
                spec: spec.to_string(),
                line,
                sure: seen.insert(path.join("\0")),
            };
            add_entry(to, package, new);
        }
    });
    out
}

/// `6.0.1(rollup@4.68.7)` → `6.0.1`; `typescript@7.0.2` (alias) → `7.0.2`;
/// v5 `1.2.3_react@18.0.0` → `1.2.3`.
fn pnpm_version(raw: &str, v5: bool) -> String {
    let mut v = raw.split('(').next().unwrap_or(raw).trim();
    if v5 {
        v = v.split('_').next().unwrap_or(v);
    }
    // v5 keys may be paths like `/foo/1.2.3`.
    if v.starts_with('/') {
        v = v.rsplit('/').next().unwrap_or(v);
    }
    match v.rfind('@') {
        Some(at) if at > 0 => v.get(at + 1..).unwrap_or(v).to_string(),
        _ => v.to_string(),
    }
}

/// The build system that a `packageManager` field names.
fn manager_named(field: &str) -> Option<BuildSystem> {
    let known = [
        ("pnpm@", BuildSystem::Pnpm),
        ("yarn@", BuildSystem::Yarn),
        ("bun@", BuildSystem::Bun),
        ("npm@", BuildSystem::Npm),
    ];
    let mut known = known.into_iter();
    known
        .find(|(prefix, _)| field.starts_with(prefix))
        .map(|(_, bs)| bs)
}

/// The build system of a workspace rooted at `root_dir`.
fn build_system(
    root_dir: &str,
    by_dir: &HashMap<&str, usize>,
    pkgs: &[Pkg],
    workspaces: &BTreeMap<String, PnpmWorkspace>,
    locks: &BTreeMap<String, Vec<Lock>>,
) -> BuildSystem {
    let pm = by_dir
        .get(root_dir)
        .and_then(|&i| pkgs.get(i))
        .and_then(|p| p.package_manager.as_deref());
    if let Some(bs) = pm.and_then(manager_named) {
        return bs;
    }
    if workspaces.contains_key(root_dir) {
        return BuildSystem::Pnpm;
    }
    locks
        .get(root_dir)
        .and_then(|ls| ls.iter().min_by_key(|l| l.rank(BuildSystem::Npm)))
        .map_or(BuildSystem::Npm, Lock::build_system)
}

/// The folders whose own files say that they are installed with another tool
/// than npm. The first that says anything decides: `packageManager`,
/// `devEngines`, then a `pnpm-workspace.yaml`.
fn other_tool_folders<'p>(pkgs: &'p [Pkg], files: &'p [SourceFile]) -> HashSet<&'p str> {
    let mut other: HashSet<&str> = files
        .iter()
        .filter(|f| basename(&f.path) == "pnpm-workspace.yaml")
        .map(|f| dirname(&f.path))
        .collect();
    for p in pkgs {
        let named = p.package_manager.as_deref().map(str::trim);
        let named = named
            .and_then(|t| t.split('@').next())
            .filter(|t| !t.is_empty());
        let uses_npm = match named {
            Some(tool) => tool == "npm",
            None if p.dev_engines.is_empty() => continue,
            None => p.dev_engines.iter().any(|t| t == "npm"),
        };
        if uses_npm {
            other.remove(p.dir.as_str());
        } else {
            other.insert(&p.dir);
        }
    }
    other
}

/// The lockfile that pins a module: its workspace root's, else its own.
fn choose_lock<'l>(
    root_dir: &'l str,
    dir: &'l str,
    bs: BuildSystem,
    locks: &'l BTreeMap<String, Vec<Lock>>,
) -> Option<(&'l str, &'l Lock)> {
    [root_dir, dir].into_iter().find_map(|d| {
        locks
            .get(d)
            .and_then(|ls| ls.iter().min_by_key(|l| l.rank(bs)))
            .map(|l| (d, l))
    })
}

/// The rules of `overrides`, those within others included. `below`: the name
/// that these stand under. `own`: what the project asks for itself, by name.
/// One that gives nothing is kept: it takes a package out of a wider one.
/// Nested as deep as the file, which is capped.
fn read_overrides<'v>(
    rules: &'v Value,
    below: Option<&Rc<str>>,
    manifest: &'v Value,
    own: &mut HashMap<&'v str, Option<Rc<str>>>,
    out: &mut Vec<npm_join::Override>,
) {
    let Value::Object(rules) = rules else {
        return;
    };
    for (key, value) in rules {
        if key == "." {
            continue;
        }
        let at = key.get(1..).and_then(|k| k.find('@')).map(|at| at + 1);
        let name = at.map_or(key.as_str(), |at| &key[..at]);
        // `$name` is what the project itself asks for under that name. npm
        // passes over a section that has an empty text there.
        let mut gives = |v: &'v Value| match v {
            // For npm these leave a dependency as it is. A `$name` that leads
            // to one gives any version.
            Value::String(s) if matches!(s.as_str(), "" | "*") => npm_join::Gives::Nothing,
            Value::String(s) => match s.strip_prefix('$') {
                None => npm_join::Gives::Text(Rc::from(s.as_str())),
                // The text can be long, and many can name it.
                Some(name) => {
                    let find = || {
                        REFERRED
                            .iter()
                            .filter_map(|section| manifest.get(section)?.get(name)?.as_str())
                            .find(|text| !text.is_empty())
                            .map(Rc::from)
                    };
                    let text = own.entry(name).or_insert_with(find).clone();
                    text.map_or(npm_join::Gives::Unclear, npm_join::Gives::Text)
                }
            },
            _ => npm_join::Gives::Unclear,
        };
        let gives = match value {
            Value::Object(inner) => match inner.get(".") {
                Some(own) => gives(own),
                None if at.is_none() => npm_join::Gives::Nothing,
                // npm takes the range of the key.
                None => npm_join::Gives::Unclear,
            },
            other => gives(other),
        };
        out.push(npm_join::Override {
            name: name.to_string(),
            gives,
            for_all: below.is_none() && at.is_none(),
            below: below.cloned(),
        });
        if value.is_object() {
            read_overrides(value, Some(&Rc::from(name)), manifest, own, out);
        }
    }
}

/// The locked entry for a declared dependency of the module at `dir`.
/// `spec` is the one of its catalog, if it has one.
fn lookup_lock<'l>(
    lock: &'l Lock,
    lock_dir: &str,
    dir: &str,
    d: &Decl,
    spec: &str,
) -> Option<&'l Locked> {
    let rel = if lock_dir == dir {
        ""
    } else if lock_dir.is_empty() {
        dir
    } else {
        dir.strip_prefix(lock_dir)?.strip_prefix('/')?
    };
    match lock {
        Lock::Npm { packages, v1, .. } => {
            if packages.is_empty() {
                return rel.is_empty().then(|| v1.get(&d.raw_name)).flatten();
            }
            // Node resolution: the nearest node_modules walking up.
            let mut base = rel;
            loop {
                let key = if base.is_empty() {
                    format!("node_modules/{}", d.raw_name)
                } else {
                    format!("{base}/node_modules/{}", d.raw_name)
                };
                if let Some(e) = packages.get(&key) {
                    return Some(e);
                }
                if base.is_empty() {
                    return None;
                }
                base = dirname(base);
            }
        }
        Lock::Pnpm { importers, .. } => {
            let importer = if rel.is_empty() { "." } else { rel };
            let key = |s: &str| (importer.to_string(), s.to_string(), d.raw_name.clone());
            importers
                .get(&key(d.section))
                .or_else(|| SECTIONS.iter().find_map(|(s, _)| importers.get(&key(s))))
        }
        Lock::Yarn { descriptors, .. } => {
            let spec = spec.trim();
            descriptors
                .get(&format!("{}@{spec}", d.raw_name))
                .or_else(|| descriptors.get(&format!("{}@npm:{spec}", d.raw_name)))
        }
    }
}

/// `dir` joined with a relative `path`, normalized; `None` if it escapes
/// the root or is absolute.
fn join_rel(dir: &str, path: &str) -> Option<String> {
    let path = path.trim();
    if path.starts_with('/') || path.starts_with('~') || path.contains('\\') {
        return None;
    }
    let mut segs: Vec<&str> = dir.split('/').filter(|s| !s.is_empty()).collect();
    for s in path.split('/') {
        match s {
            "" | "." => {}
            ".." => {
                segs.pop()?;
            }
            s => segs.push(s),
        }
    }
    Some(segs.join("/"))
}

// ---------------------------------------------------------------------------
// Specifiers
// ---------------------------------------------------------------------------

/// What kind of thing a `package.json` specifier names.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Spec<'a> {
    /// A semver range or dist-tag.
    Range(&'a str),
    /// `workspace:<range>`.
    Workspace(&'a str),
    /// `catalog:` / `catalog:<name>` (catalog name, `default` if empty).
    Catalog(&'a str),
    /// `npm:<range>` or `npm:<target>@<range>`; [`entry_of`] says which.
    Npm(&'a str),
    /// `file:`, `link:`, `portal:` or a bare relative path: (prefix, path).
    Path(&'static str, &'a str),
    /// A git URL or hosted shorthand, canonicalized.
    Git(String),
    /// An http(s) tarball URL.
    Url(&'a str),
    /// Some other protocol (`exec:`, `patch:`, `jsr:`, ...).
    Other(&'a str),
}

/// The package and the range or tag that an `npm:` specifier gives under
/// another name, as npm reads it. Only a form that [`entry_of`] knows counts:
/// npm refuses the others, and `npm:^1.0.0` too.
pub(crate) fn npm_alias(spec: &str) -> Option<(&str, &str)> {
    let target = spec.trim().strip_prefix("npm:")?;
    match entry_of(spec) {
        Entry::Package(name) => {
            let range = target.get(name.len()..)?;
            Some((name, range.strip_prefix('@').unwrap_or(range)))
        }
        Entry::Word(name) => Some((name, "")),
        _ => None,
    }
}

pub(crate) fn classify_spec(spec: &str) -> Spec<'_> {
    if let Some(r) = spec.strip_prefix("workspace:") {
        return Spec::Workspace(r);
    }
    if let Some(r) = spec.strip_prefix("catalog:") {
        let r = r.trim();
        return Spec::Catalog(if r.is_empty() { "default" } else { r });
    }
    if let Some(r) = spec.strip_prefix("npm:") {
        return Spec::Npm(r);
    }
    for prefix in ["file:", "link:", "portal:"] {
        if let Some(r) = spec.strip_prefix(prefix) {
            return Spec::Path(prefix, r);
        }
    }
    if spec.starts_with("./") || spec.starts_with("../") || spec == "." || spec == ".." {
        return Spec::Path("", spec);
    }
    for (prefix, host) in [
        ("github:", "github.com"),
        ("gitlab:", "gitlab.com"),
        ("bitbucket:", "bitbucket.org"),
        ("gist:", "gist.github.com"),
    ] {
        if let Some(r) = spec.strip_prefix(prefix) {
            let r = r.split('#').next().unwrap_or(r);
            return Spec::Git(canonical_git_url(&format!("{host}/{r}")));
        }
    }
    let is_git = spec.starts_with("git+") || spec.starts_with("git:") || spec.starts_with("git@");
    let is_http = spec.starts_with("http://") || spec.starts_with("https://");
    if is_git || (is_http && spec.split('#').next().is_some_and(|u| u.ends_with(".git"))) {
        let url = spec.strip_prefix("git+").unwrap_or(spec);
        let url = url.split('#').next().unwrap_or(url);
        return Spec::Git(canonical_git_url(url));
    }
    if is_http {
        return Spec::Url(spec);
    }
    if let Some((proto, _)) = spec.split_once(':') {
        if !proto.is_empty() && proto.chars().all(|c| c.is_ascii_alphanumeric()) {
            return Spec::Other(proto);
        }
    }
    // GitHub shorthand `owner/repo[#ref]`.
    let base = spec.split('#').next().unwrap_or(spec);
    if let Some((owner, repo)) = base.split_once('/') {
        let ok = |s: &str| {
            !s.is_empty()
                && !s.starts_with('.')
                && s.chars()
                    .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
        };
        if ok(owner) && ok(repo) && !owner.starts_with('@') {
            return Spec::Git(canonical_git_url(&format!("github.com/{owner}/{repo}")));
        }
    }
    Spec::Range(spec)
}

/// Whether `s` is an npm semver range (node-semver grammar, accepting the
/// common loose forms: a leading `v`, whitespace after an operator).
pub(crate) fn is_semver_range(s: &str) -> bool {
    let s = s.trim();
    if s.is_empty() {
        return true;
    }
    s.split("||").all(|part| {
        let part = part.trim();
        if part.is_empty() {
            return true;
        }
        if let Some((a, b)) = part.split_once(" - ") {
            return is_partial(a.trim()) && is_partial(b.trim());
        }
        let mut pending_op: Option<&str> = None;
        for tok in part.split_whitespace() {
            if tok
                .chars()
                .all(|c| matches!(c, '<' | '>' | '=' | '~' | '^'))
            {
                if pending_op.is_some() || !is_operator(tok) {
                    return false;
                }
                pending_op = Some(tok);
                continue;
            }
            let ok = match pending_op.take() {
                Some(_) => is_partial(tok),
                None => is_comparator(tok),
            };
            if !ok {
                return false;
            }
        }
        pending_op.is_none()
    })
}

fn is_operator(op: &str) -> bool {
    matches!(op, "" | "=" | "<" | ">" | "<=" | ">=" | "~" | "^" | "~>")
}

fn is_comparator(tok: &str) -> bool {
    let op_len = tok
        .find(|c: char| !matches!(c, '<' | '>' | '=' | '~' | '^'))
        .unwrap_or(tok.len());
    let (op, rest) = tok.split_at(op_len);
    is_operator(op) && is_partial(rest)
}

fn is_partial(v: &str) -> bool {
    let v = v.strip_prefix(['v', 'V']).unwrap_or(v);
    let v = v.strip_prefix('=').unwrap_or(v);
    let (main, qualifier) = match v.find(['-', '+']) {
        Some(i) => (&v[..i], Some(&v[i..])),
        None => (v, None),
    };
    let parts: Vec<&str> = main.split('.').collect();
    if parts.is_empty() || parts.len() > 3 {
        return false;
    }
    let part_ok = |p: &str| {
        matches!(p, "x" | "X" | "*") || (!p.is_empty() && p.bytes().all(|b| b.is_ascii_digit()))
    };
    if !parts.iter().all(|p| part_ok(p)) {
        return false;
    }
    match qualifier {
        None => true,
        Some(q) => {
            let ident_ok = |s: &str| {
                !s.is_empty()
                    && s.split('.').all(|id| {
                        !id.is_empty() && id.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
                    })
            };
            let (pre, build) = match q.strip_prefix('-') {
                Some(r) => match r.split_once('+') {
                    Some((p, b)) => (Some(p), Some(b)),
                    None => (Some(r), None),
                },
                None => (None, q.strip_prefix('+')),
            };
            pre.is_none_or(ident_ok) && build.is_none_or(ident_ok)
        }
    }
}

// ---------------------------------------------------------------------------
// JSON key lines
// ---------------------------------------------------------------------------

/// Line numbers of JSON object keys at depth 1 and 2, found by a string-aware
/// scan of the raw text (serde_json keeps no positions), plus the maximum
/// nesting depth.
pub(crate) mod json_lines {
    use std::collections::HashMap;

    /// `(top key, second key or "")` → 1-based line.
    #[derive(Debug, Default)]
    pub(super) struct KeyLines {
        lines: HashMap<(String, String), u32>,
        pub(super) max_depth: usize,
    }

    impl KeyLines {
        pub(super) fn get(&self, top: &str, second: Option<&str>) -> Option<u32> {
            self.lines
                .get(&(top.to_string(), second.unwrap_or("").to_string()))
                .copied()
        }
    }

    #[derive(Debug)]
    struct Frame {
        object: bool,
        expect_key: bool,
        key: Option<String>,
    }

    pub(super) fn scan(text: &str) -> KeyLines {
        let mut lines = HashMap::new();
        let max_depth = walk(text, |path, line| match path {
            [k] => {
                lines.insert((k.clone(), String::new()), line);
            }
            [top, k] => {
                lines.insert((top.clone(), k.clone()), line);
            }
            _ => {}
        });
        KeyLines { lines, max_depth }
    }

    /// Every object key that only objects enclose (no array on its path),
    /// with its key path from the root and 1-based line, in document order,
    /// by a string-aware scan of the raw text. Returns the maximum nesting
    /// depth.
    pub(crate) fn walk(text: &str, mut on_key: impl FnMut(&[String], u32)) -> usize {
        let b = text.as_bytes();
        let mut max_depth = 0usize;
        let mut stack: Vec<Frame> = Vec::new();
        let mut line: u32 = 1;
        let mut i = 0usize;
        while i < b.len() {
            match b[i] {
                b'\n' => line = line.saturating_add(1),
                b'{' | b'[' => {
                    if let Some(f) = stack.last_mut() {
                        f.expect_key = false;
                    }
                    stack.push(Frame {
                        object: b[i] == b'{',
                        expect_key: b[i] == b'{',
                        key: None,
                    });
                    max_depth = max_depth.max(stack.len());
                }
                b'}' | b']' => {
                    stack.pop();
                }
                b',' => {
                    if let Some(f) = stack.last_mut() {
                        f.expect_key = f.object;
                    }
                }
                b'"' => {
                    let start = i;
                    let start_line = line;
                    i += 1;
                    while i < b.len() {
                        match b[i] {
                            b'\\' => i += 1,
                            b'"' => break,
                            b'\n' => line = line.saturating_add(1),
                            _ => {}
                        }
                        i += 1;
                    }
                    let is_key = stack.last().is_some_and(|f| f.object && f.expect_key);
                    if is_key {
                        let raw = text.get(start..=i);
                        let key = raw.and_then(|r| {
                            if r.contains('\\') {
                                serde_json::from_str::<String>(r).ok()
                            } else {
                                r.get(1..r.len().saturating_sub(1)).map(str::to_string)
                            }
                        });
                        if let Some(key) = key {
                            if let Some(f) = stack.last_mut() {
                                f.key = Some(key);
                                f.expect_key = false;
                            }
                            if stack.iter().all(|f| f.object) {
                                let path: Vec<String> =
                                    stack.iter().filter_map(|f| f.key.clone()).collect();
                                if path.len() == stack.len() {
                                    on_key(&path, start_line);
                                }
                            }
                        }
                    }
                }
                _ => {}
            }
            i += 1;
        }
        max_depth
    }
}

// ---------------------------------------------------------------------------
// yarn.lock v1
// ---------------------------------------------------------------------------

mod yarn_v1 {
    use std::collections::HashMap;

    use super::Locked;

    /// Descriptor (`name@range`) → entry. Headers are
    /// `"a@^1", a@^2:` at column 0; `version "x"` follows, indented.
    pub(super) fn parse(text: &str) -> HashMap<String, Locked> {
        let mut out = HashMap::new();
        let mut current: Vec<String> = Vec::new();
        let mut header_line = 0u32;
        for (n, raw) in text.lines().enumerate() {
            let no = u32::try_from(n + 1).unwrap_or(u32::MAX);
            if raw.trim().is_empty() || raw.trim_start().starts_with('#') {
                continue;
            }
            if !raw.starts_with([' ', '\t']) {
                current.clear();
                if let Some(h) = raw.trim_end().strip_suffix(':') {
                    current = h
                        .split(',')
                        .map(|d| unquote(d.trim()))
                        .filter(|d| !d.is_empty())
                        .collect();
                    header_line = no;
                }
                continue;
            }
            // Only the entry's own field (two-space indent), never a nested
            // dependency that happens to be named `version`.
            let own_field = raw.starts_with("  ") && !raw.starts_with("   ");
            if let Some(v) = raw.trim().strip_prefix("version ").filter(|_| own_field) {
                let v = unquote(v.trim());
                for d in &current {
                    out.insert(
                        d.clone(),
                        Locked {
                            name: None,
                            link: v.starts_with("0.0.0-use.local"),
                            version: Some(v.clone()),
                            line: Some(header_line),
                        },
                    );
                }
            }
        }
        out
    }

    fn unquote(s: &str) -> String {
        s.strip_prefix('"')
            .and_then(|r| r.strip_suffix('"'))
            .unwrap_or(s)
            .to_string()
    }
}

// ---------------------------------------------------------------------------
// A bounded YAML subset reader
// ---------------------------------------------------------------------------

/// Block mappings and sequences by indentation, single-line flow collections,
/// quoted and plain scalars, comments and `---` documents. Anchors, tags and
/// multi-line flow collections are kept as plain text or skipped. Recursion
/// is capped at `max_nesting`; nothing panics.
mod yaml {
    /// A YAML value with the 1-based line it starts on.
    #[derive(Debug, Clone, PartialEq, Eq)]
    pub(super) struct Node {
        pub(super) line: u32,
        pub(super) value: Value,
        /// The text is not the value for certain: an anchor, an alias, a tag,
        /// an escape or a line that is not read, or a key that is there twice.
        pub(super) odd: bool,
    }

    /// A YAML value.
    #[derive(Debug, Clone, PartialEq, Eq)]
    pub(super) enum Value {
        Null,
        Str(String),
        Seq(Vec<Node>),
        Map(Vec<(String, Node)>),
    }

    impl Node {
        /// The last entry named `key`, if this is a mapping.
        pub(super) fn get(&self, key: &str) -> Option<&Node> {
            match &self.value {
                Value::Map(m) => m.iter().rev().find(|(k, _)| k == key).map(|(_, v)| v),
                _ => None,
            }
        }

        pub(super) fn as_str(&self) -> Option<&str> {
            match &self.value {
                Value::Str(s) => Some(s),
                _ => None,
            }
        }

        pub(super) fn entries(&self) -> &[(String, Node)] {
            match &self.value {
                Value::Map(m) => m,
                _ => &[],
            }
        }

        pub(super) fn items(&self) -> &[Node] {
            match &self.value {
                Value::Seq(s) => s,
                _ => &[],
            }
        }
    }

    /// The documents of a stream, plus what was skipped.
    #[derive(Debug, Default)]
    pub(super) struct Parsed {
        pub(super) docs: Vec<Node>,
        pub(super) unparsed: usize,
        pub(super) first_unparsed: Option<u32>,
        pub(super) depth_hit: bool,
    }

    #[derive(Debug, Clone)]
    struct Line {
        no: u32,
        indent: usize,
        text: String,
    }

    /// Parse `text`. With `top`, only those top-level keys are kept (the
    /// rest are skipped without building nodes).
    pub(super) fn parse(text: &str, top: Option<&[&str]>, max_nesting: usize) -> Parsed {
        let mut out = Parsed::default();
        let mut doc: Vec<Line> = Vec::new();
        let flush = |doc: &mut Vec<Line>, out: &mut Parsed| {
            if doc.is_empty() {
                return;
            }
            let mut p = Parser {
                lines: std::mem::take(doc),
                pos: 0,
                top,
                max_nesting,
                unparsed: 0,
                first_unparsed: None,
                depth_hit: false,
            };
            let mut node = None;
            while p.pos < p.lines.len() {
                let ind = p.lines[p.pos].indent;
                let n = p.node(ind, 0);
                if node.is_none() {
                    node = Some(n);
                } else {
                    p.skip_unparsed(ind);
                }
            }
            out.unparsed += p.unparsed;
            out.first_unparsed = out.first_unparsed.or(p.first_unparsed);
            out.depth_hit |= p.depth_hit;
            if let Some(n) = node {
                out.docs.push(n);
            }
        };
        for (n, raw) in text.lines().enumerate() {
            let no = u32::try_from(n + 1).unwrap_or(u32::MAX);
            let indent = raw.len() - raw.trim_start_matches(' ').len();
            let body = strip_comment(&raw[indent..]).trim_end();
            if body.is_empty() || body.starts_with('%') {
                continue;
            }
            if indent == 0 && (body == "---" || body.starts_with("--- ") || body == "...") {
                flush(&mut doc, &mut out);
                continue;
            }
            doc.push(Line {
                no,
                indent,
                text: body.to_string(),
            });
        }
        flush(&mut doc, &mut out);
        out
    }

    /// Drop a trailing ` # comment` outside quotes.
    fn strip_comment(s: &str) -> &str {
        if s.starts_with('#') {
            return "";
        }
        let b = s.as_bytes();
        let (mut sq, mut dq) = (false, false);
        let mut i = 0;
        while i < b.len() {
            match b[i] {
                b'\\' if dq => i += 1,
                b'\'' if !dq => sq = !sq,
                b'"' if !sq => dq = !dq,
                b'#' if !sq && !dq && i > 0 && matches!(b[i - 1], b' ' | b'\t') => {
                    return &s[..i];
                }
                _ => {}
            }
            i += 1;
        }
        s
    }

    fn is_seq_item(t: &str) -> bool {
        t == "-" || t.starts_with("- ")
    }

    #[derive(Debug)]
    struct Parser<'t> {
        lines: Vec<Line>,
        pos: usize,
        top: Option<&'t [&'t str]>,
        max_nesting: usize,
        unparsed: usize,
        first_unparsed: Option<u32>,
        depth_hit: bool,
    }

    impl Parser<'_> {
        fn note_unparsed(&mut self, no: u32) {
            self.unparsed += 1;
            self.first_unparsed.get_or_insert(no);
        }

        /// Skip the current line and everything nested under it.
        fn skip_unparsed(&mut self, indent: usize) {
            if let Some(l) = self.lines.get(self.pos) {
                let no = l.no;
                self.note_unparsed(no);
            }
            self.pos += 1;
            self.skip_children(indent);
        }

        /// Whether there were any.
        fn skip_children(&mut self, indent: usize) -> bool {
            let from = self.pos;
            while self.lines.get(self.pos).is_some_and(|l| l.indent > indent) {
                self.pos += 1;
            }
            self.pos > from
        }

        /// The block node whose first line is at `self.pos`, indented `indent`.
        fn node(&mut self, indent: usize, depth: usize) -> Node {
            let line = self.lines.get(self.pos).map_or(0, |l| l.no);
            if depth > self.max_nesting {
                self.depth_hit = true;
                while self.lines.get(self.pos).is_some_and(|l| l.indent >= indent) {
                    self.pos += 1;
                }
                return Node {
                    line,
                    value: Value::Null,
                    odd: true,
                };
            }
            let seq = self
                .lines
                .get(self.pos)
                .is_some_and(|l| is_seq_item(&l.text));
            if seq {
                self.seq(indent, depth)
            } else {
                self.map(indent, depth)
            }
        }

        fn seq(&mut self, indent: usize, depth: usize) -> Node {
            let line = self.lines.get(self.pos).map_or(0, |l| l.no);
            let mut items = Vec::new();
            while let Some(l) = self.lines.get(self.pos).cloned() {
                if l.indent != indent || !is_seq_item(&l.text) {
                    if l.indent > indent {
                        self.skip_unparsed(indent);
                        continue;
                    }
                    break;
                }
                let rest = l.text.get(1..).unwrap_or("").trim_start();
                if rest.is_empty() {
                    self.pos += 1;
                    match self.lines.get(self.pos) {
                        Some(n) if n.indent > indent => {
                            let ind = n.indent;
                            items.push(self.node(ind, depth + 1));
                        }
                        _ => items.push(Node {
                            line: l.no,
                            value: Value::Null,
                            odd: false,
                        }),
                    }
                } else if is_seq_item(rest) || split_key(rest).is_some() {
                    // Compact nested node: re-read the rest of the line as a
                    // block at its own column.
                    let col = indent + (l.text.len() - rest.len());
                    if let Some(slot) = self.lines.get_mut(self.pos) {
                        *slot = Line {
                            no: l.no,
                            indent: col,
                            text: rest.to_string(),
                        };
                    }
                    items.push(self.node(col, depth + 1));
                } else {
                    self.pos += 1;
                    let (value, odd) = inline(rest, self.max_nesting);
                    items.push(Node {
                        line: l.no,
                        value,
                        odd: self.skip_children(indent) || odd,
                    });
                }
            }
            Node {
                line,
                value: Value::Seq(items),
                odd: false,
            }
        }

        fn map(&mut self, indent: usize, depth: usize) -> Node {
            let line = self.lines.get(self.pos).map_or(0, |l| l.no);
            let mut entries = Vec::new();
            let mut keys = std::collections::HashSet::new();
            while let Some(l) = self.lines.get(self.pos).cloned() {
                if l.indent < indent {
                    break;
                }
                if l.indent > indent {
                    self.skip_unparsed(indent);
                    continue;
                }
                if is_seq_item(&l.text) {
                    break;
                }
                let Some((key, rest)) = split_key(&l.text) else {
                    self.skip_unparsed(indent);
                    continue;
                };
                self.pos += 1;
                if depth == 0 && self.top.is_some_and(|t| !t.contains(&key.as_str())) {
                    // Its block, and the end of a list over several lines.
                    while self.lines.get(self.pos).is_some_and(|n| {
                        n.indent > indent
                            || (n.indent == indent
                                && (is_seq_item(&n.text) || n.text.starts_with([']', '}'])))
                    }) {
                        self.pos += 1;
                    }
                    continue;
                }
                let value = if rest.is_empty() {
                    match self.lines.get(self.pos) {
                        Some(n) if n.indent > indent => {
                            let ind = n.indent;
                            self.node(ind, depth + 1)
                        }
                        Some(n) if n.indent == indent && is_seq_item(&n.text) => {
                            self.seq(indent, depth + 1)
                        }
                        _ => Node {
                            line: l.no,
                            value: Value::Null,
                            odd: false,
                        },
                    }
                } else if rest.starts_with('|') || rest.starts_with('>') {
                    let mut text = Vec::new();
                    while let Some(n) = self.lines.get(self.pos) {
                        if n.indent <= indent {
                            break;
                        }
                        text.push(n.text.clone());
                        self.pos += 1;
                    }
                    Node {
                        line: l.no,
                        odd: text.len() != 1,
                        value: Value::Str(text.join("\n")),
                    }
                } else {
                    let (value, odd) = inline(&rest, self.max_nesting);
                    Node {
                        line: l.no,
                        value,
                        odd: self.skip_children(indent) || odd,
                    }
                };
                // Cite the key's line, not its first child's.
                let value = Node {
                    line: l.no,
                    odd: value.odd || !keys.insert(key.clone()),
                    value: value.value,
                };
                entries.push((key, value));
            }
            Node {
                line,
                value: Value::Map(entries),
                odd: false,
            }
        }
    }

    /// Split `key: rest` (quoted or plain key). `None` if the line is not a
    /// mapping entry.
    fn split_key(t: &str) -> Option<(String, String)> {
        let (key, after) = if t.starts_with('"') || t.starts_with('\'') {
            let (k, used) = quoted(t)?;
            (k, t.get(used..)?.trim_start())
        } else {
            if t.starts_with(['?', '[', '{', '&', '*', '!', '|', '>']) {
                return None;
            }
            let i = t
                .find(": ")
                .or_else(|| t.ends_with(':').then(|| t.len() - 1))?;
            (t[..i].trim_end().to_string(), &t[i..])
        };
        let rest = after.strip_prefix(':')?;
        if !rest.is_empty() && !rest.starts_with(' ') {
            return None;
        }
        Some((key, rest.trim().to_string()))
    }

    /// A quoted scalar at the start of `t`: (value, bytes consumed).
    fn quoted(t: &str) -> Option<(String, usize)> {
        let q = t.chars().next()?;
        let mut out = String::new();
        let mut it = t.char_indices().skip(1).peekable();
        while let Some((i, c)) = it.next() {
            if c == q {
                if q == '\'' && it.peek().is_some_and(|&(_, n)| n == '\'') {
                    it.next();
                    out.push('\'');
                    continue;
                }
                return Some((out, i + 1));
            }
            if q == '"' && c == '\\' {
                match it.next().map(|(_, e)| e) {
                    Some('n') => out.push('\n'),
                    Some('t') => out.push('\t'),
                    Some(e) => out.push(e),
                    None => return None,
                }
                continue;
            }
            out.push(c);
        }
        None
    }

    /// Whether the quoted scalar `t` has an escape that [`quoted`] does not
    /// know.
    fn odd_escape(t: &str) -> bool {
        let mut it = t.chars();
        t.starts_with('"')
            && std::iter::from_fn(|| it.find(|c| *c == '\\').map(|_| it.next()))
                .any(|e| !matches!(e, Some('"' | '\\' | '/' | 'n' | 't')))
    }

    /// Whether a plain scalar starts with a sign of YAML: an anchor, an alias,
    /// a tag, or a sign that no plain scalar can start with.
    fn odd_start(t: &str) -> bool {
        t.starts_with(['&', '*', '!', '|', '>', '%', '@', '`', '"', '\''])
    }

    /// An inline value: flow collection, quoted or plain scalar; and whether
    /// it is not certain.
    fn inline(t: &str, max_nesting: usize) -> (Value, bool) {
        let t = t.trim();
        if t.starts_with('[') || t.starts_with('{') {
            let mut f = Flow {
                b: t.as_bytes(),
                s: t,
                i: 0,
                max: max_nesting,
            };
            if let Some((v, _)) = f.value(0) {
                f.ws();
                if f.i == t.len() {
                    return (v, false);
                }
            }
            return (Value::Str(t.to_string()), true);
        }
        if t.starts_with('"') || t.starts_with('\'') {
            if let Some((v, used)) = quoted(t) {
                return (Value::Str(v), used != t.len() || odd_escape(t));
            }
        }
        match t {
            "" | "~" | "null" => (Value::Null, false),
            _ => (Value::Str(t.to_string()), odd_start(t)),
        }
    }

    /// Single-line flow collections.
    #[derive(Debug)]
    struct Flow<'a> {
        b: &'a [u8],
        s: &'a str,
        i: usize,
        max: usize,
    }

    impl Flow<'_> {
        fn ws(&mut self) {
            while self.b.get(self.i).is_some_and(|c| c.is_ascii_whitespace()) {
                self.i += 1;
            }
        }

        fn value(&mut self, depth: usize) -> Option<(Value, bool)> {
            if depth > self.max {
                return None;
            }
            self.ws();
            match self.b.get(self.i)? {
                b'[' => {
                    self.i += 1;
                    let mut items = Vec::new();
                    loop {
                        self.ws();
                        if self.b.get(self.i) == Some(&b']') {
                            self.i += 1;
                            return Some((Value::Seq(items), false));
                        }
                        let (value, odd) = self.value(depth + 1)?;
                        items.push(Node {
                            line: 0,
                            value,
                            odd,
                        });
                        self.ws();
                        match self.b.get(self.i)? {
                            b',' => self.i += 1,
                            b']' => {}
                            _ => return None,
                        }
                    }
                }
                b'{' => {
                    self.i += 1;
                    let mut entries = Vec::new();
                    let mut keys = std::collections::HashSet::new();
                    loop {
                        self.ws();
                        if self.b.get(self.i) == Some(&b'}') {
                            self.i += 1;
                            return Some((Value::Map(entries), false));
                        }
                        let k = match self.scalar(true)? {
                            (Value::Str(s), _) => s,
                            _ => String::new(),
                        };
                        self.ws();
                        let (value, odd) = if self.b.get(self.i) == Some(&b':') {
                            self.i += 1;
                            self.value(depth + 1)?
                        } else {
                            (Value::Null, false)
                        };
                        let node = Node {
                            line: 0,
                            value,
                            odd: odd || !keys.insert(k.clone()),
                        };
                        entries.push((k, node));
                        self.ws();
                        match self.b.get(self.i)? {
                            b',' => self.i += 1,
                            b'}' => {}
                            _ => return None,
                        }
                    }
                }
                _ => self.scalar(false),
            }
        }

        fn scalar(&mut self, key: bool) -> Option<(Value, bool)> {
            self.ws();
            let rest = self.s.get(self.i..)?;
            if rest.starts_with('"') || rest.starts_with('\'') {
                let (v, used) = quoted(rest)?;
                self.i += used;
                return Some((Value::Str(v), odd_escape(rest.get(..used)?)));
            }
            let start = self.i;
            while let Some(&c) = self.b.get(self.i) {
                let stop = matches!(c, b',' | b']' | b'}')
                    || (key
                        && c == b':'
                        && self
                            .b
                            .get(self.i + 1)
                            .is_none_or(|n| n.is_ascii_whitespace()));
                if stop {
                    break;
                }
                self.i += 1;
            }
            let t = self.s.get(start..self.i)?.trim();
            Some(match t {
                "" | "~" | "null" => (Value::Null, false),
                _ => (Value::Str(t.to_string()), odd_start(t)),
            })
        }
    }
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::SnapshotId;
    use crate::parser::Limits;

    fn snapshot() -> SnapshotId {
        SnapshotId {
            repo_id: "example.com/acme/web".into(),
            ref_name: "refs/heads/main".into(),
            commit: "c0ffee".into(),
        }
    }

    fn file(path: &str, text: &str) -> SourceFile {
        let kind = if path.ends_with(".json") && !path.ends_with("-lock.json")
            || path.ends_with("pnpm-workspace.yaml")
        {
            FileKind::Manifest
        } else {
            FileKind::Lockfile
        };
        SourceFile {
            path: path.into(),
            blob_oid: format!("blob-{path}"),
            kind,
            bytes: text.as_bytes().to_vec(),
        }
    }

    fn run_with(files: &[SourceFile], limits: &Limits) -> ParseOutput {
        let snap = snapshot();
        JsParser.parse(&ParseInput {
            snapshot: &snap,
            files,
            unread: &[],
            gitlinks: &[],
            symlinks: &[],
            superproject_url: "",
            limits,
        })
    }

    fn run(files: &[(&str, &str)]) -> ParseOutput {
        let files: Vec<SourceFile> = files.iter().map(|(p, t)| file(p, t)).collect();
        run_with(&files, &Limits::DEFAULT)
    }

    fn module<'o>(out: &'o ParseOutput, path: &str) -> (usize, &'o Module) {
        out.modules
            .iter()
            .enumerate()
            .find(|(_, m)| m.path == path)
            .unwrap_or_else(|| panic!("no module at {path:?}: {:#?}", out.modules))
    }

    fn deps<'o>(
        out: &'o ParseOutput,
        path: &str,
        name: &str,
        source: DepSource,
    ) -> Vec<&'o Dependency> {
        let (i, _) = module(out, path);
        out.dependencies
            .iter()
            .filter(|d| d.module.0 as usize == i && d.coordinate.name == name && d.source == source)
            .collect()
    }

    fn dep<'o>(out: &'o ParseOutput, path: &str, name: &str, source: DepSource) -> &'o Dependency {
        let v = deps(out, path, name, source);
        assert_eq!(v.len(), 1, "{path} {name} {source:?}: {v:#?}");
        v[0]
    }

    fn internal_to(out: &ParseOutput, d: &Dependency) -> String {
        match &d.target {
            Resolution::InternalResolved { module } => out.modules[module.0 as usize].path.clone(),
            other => panic!("not internal: {other:?}"),
        }
    }

    #[test]
    fn modules_cite_their_name_line() {
        let spec = [
            (
                "package.json",
                "{\n  \"private\": true,\n  \"name\": \"root\",\n  \"workspaces\": [\"packages/*\"]\n}\n",
            ),
            (
                "packages/a/package.json",
                "{\n  \"version\": \"1.0.0\",\n  \"name\": \"@x/A\",\n  \"dependencies\": {\n    \"left-pad\": \"^1.3.0\"\n  }\n}\n",
            ),
            (
                "packages/b/package.json",
                "{\n  \"version\": \"1.0.0\"\n}\n",
            ),
        ];
        let out = run(&spec);
        let line = |p: &str| module(&out, p).1.provenance.line;
        assert_eq!(line(""), Some(3));
        assert_eq!(line("packages/a"), Some(3));
        // No "name": nothing declares the module, so no line.
        assert_eq!(line("packages/b"), None);
        assert_eq!(
            crate::audit::assert_cites_name(&spec, &out, |_, _| false),
            4
        );
    }

    #[test]
    fn detects_manifests_and_lockfiles() {
        let paths = [
            "package.json",
            "packages/runtime-core/package.json",
            "pnpm-lock.yaml",
            "pnpm-workspace.yaml",
            "docs/package-lock.json",
            "yarn.lock",
            "tsconfig.json",
        ];
        let got: Vec<_> = JsParser
            .detect(&paths)
            .into_iter()
            .map(|r| (r.path, r.kind))
            .collect();
        assert_eq!(got.len(), 6);
        assert!(got.contains(&("pnpm-lock.yaml".into(), FileKind::Lockfile)));
        assert!(got.contains(&("package.json".into(), FileKind::Manifest)));
    }

    #[test]
    fn package_json_publication_sections_and_lines() {
        let out = run(&[(
            "package.json",
            r#"{
  "name": "@Acme/Widget",
  "version": "1.6.0",
  "dependencies": {
    "follow-redirects": "^1.15.6",
    "form-data": ">= 4.0.0 < 5"
  },
  "devDependencies": { "express": "^5.3.0" },
  "peerDependencies": {
    "react": "^18 || ^19"
  },
  "optionalDependencies": {
    "fsevents": "2.3.x"
  },
  "scripts": { "dependencies": "echo \"dependencies\"" }
}"#,
        )]);
        assert!(out.diagnostics.is_empty(), "{:#?}", out.diagnostics);
        let (_, m) = module(&out, "");
        assert_eq!(m.name.as_deref(), Some("@Acme/Widget"));
        assert_eq!(m.build_system, BuildSystem::Npm);
        assert_eq!(m.role, ModuleRole::Primary);
        assert_eq!(out.publications.len(), 1);
        let p = &out.publications[0];
        assert_eq!(p.coordinate.name, "@acme/widget");
        assert_eq!(p.version.as_deref(), Some("1.6.0"));
        assert_eq!(p.confidence, Confidence::Exact);
        assert_eq!(p.provenance.line, Some(2));

        let d = dep(&out, "", "follow-redirects", DepSource::Declared);
        assert_eq!(d.scope, Scope::Compile);
        assert_eq!(d.provenance.line, Some(5));
        assert_eq!(d.target, Resolution::Pending);
        assert_eq!(
            d.constraint,
            Some(Constraint {
                raw: "^1.15.6".into(),
                parsed: true
            })
        );
        let d = dep(&out, "", "form-data", DepSource::Declared);
        assert!(d.constraint.as_ref().unwrap().parsed);
        let d = dep(&out, "", "express", DepSource::Declared);
        assert_eq!((d.scope, d.provenance.line), (Scope::Dev, Some(8)));
        let d = dep(&out, "", "react", DepSource::Declared);
        assert_eq!((d.scope, d.provenance.line), (Scope::Peer, Some(10)));
        let d = dep(&out, "", "fsevents", DepSource::Declared);
        assert_eq!((d.scope, d.provenance.line), (Scope::Optional, Some(13)));
        assert_eq!(out.dependencies.len(), 5);
        assert_eq!(
            d.provenance.cite(&snapshot()),
            "example.com/acme/web@main:package.json#L13"
        );
    }

    #[test]
    fn private_and_non_primary_packages_do_not_publish() {
        let out = run(&[
            ("package.json", r#"{"name": "root", "private": true}"#),
            ("lib/package.json", r#"{"name": "lib", "private": "true"}"#),
            ("examples/demo/package.json", r#"{"name": "demo"}"#),
            (
                "pkg/package.json",
                r#"{"name": "@scope/pkg", "version": "2.0.0"}"#,
            ),
            ("anon/package.json", r#"{"version": "1.0.0"}"#),
            ("website/package.json", r#"{"name": "my documentation"}"#),
        ]);
        assert_eq!(out.modules.len(), 6);
        assert!(
            out.diagnostics
                .iter()
                .any(|d| d.provenance.path == "website/package.json")
        );
        assert!(is_valid_npm_name("@vue/compiler-core"));
        assert!(is_valid_npm_name("JSONStream"));
        assert!(!is_valid_npm_name("@scope"));
        assert!(!is_valid_npm_name(".hidden"));
        let names: Vec<_> = out
            .publications
            .iter()
            .map(|p| p.coordinate.name.as_str())
            .collect();
        assert_eq!(names, ["@scope/pkg"]);
        assert_eq!(module(&out, "examples/demo").1.role, ModuleRole::Example);
        assert_eq!(module(&out, "anon").1.name, None);
    }

    #[test]
    fn npm_workspaces_parents_and_internal_links() {
        let out = run(&[
            (
                "package.json",
                r#"{"name": "mono", "private": true,
                    "workspaces": ["packages/*", "tools/**", "!tools/legacy"],
                    "devDependencies": {"@m/a": "^1.0.0", "left-pad": "1.3.0"}}"#,
            ),
            (
                "packages/a/package.json",
                r#"{"name": "@m/a", "version": "1.0.0"}"#,
            ),
            (
                "packages/b/package.json",
                r#"{"name": "@m/b", "dependencies": {
                    "@m/a": "workspace:*", "@m/c": "^1", "@m/missing": "workspace:^"}}"#,
            ),
            (
                "tools/x/y/package.json",
                r#"{"name": "@m/c", "dependencies": {"@m/a": "workspace:~"}}"#,
            ),
            ("tools/legacy/package.json", r#"{"name": "legacy"}"#),
            (
                "other/package.json",
                r#"{"name": "other", "dependencies": {"@m/a": "^1"}}"#,
            ),
        ]);
        let (root, _) = module(&out, "");
        for p in ["packages/a", "packages/b", "tools/x/y"] {
            assert_eq!(
                module(&out, p).1.parent,
                Some(ModuleIdx(root as u32)),
                "{p}"
            );
        }
        assert_eq!(module(&out, "tools/legacy").1.parent, None);
        assert_eq!(module(&out, "other").1.parent, None);

        let d = dep(&out, "packages/b", "@m/a", DepSource::Declared);
        assert_eq!(internal_to(&out, d), "packages/a");
        assert!(!d.constraint.as_ref().unwrap().parsed);
        // A plain range on a sibling is linked by npm/yarn workspaces.
        let d = dep(&out, "packages/b", "@m/c", DepSource::Declared);
        assert_eq!(internal_to(&out, d), "tools/x/y");
        let d = dep(&out, "", "@m/a", DepSource::Declared);
        assert_eq!(internal_to(&out, d), "packages/a");
        let d = dep(&out, "packages/b", "@m/missing", DepSource::Declared);
        assert!(
            matches!(&d.target, Resolution::Unresolved { reason } if reason.contains("workspace:^"))
        );
        // Outside the workspace, a same-named package is not linked.
        assert_eq!(
            dep(&out, "other", "@m/a", DepSource::Declared).target,
            Resolution::Pending
        );
        assert_eq!(
            dep(&out, "", "left-pad", DepSource::Declared).target,
            Resolution::Pending
        );
    }

    /// pnpm does not read `workspaces`: a member of its workspace stays one,
    /// also below another member that has that field.
    #[test]
    fn a_pnpm_workspace_is_looked_for_first() {
        let files = [
            ("package.json", r#"{"name": "mono"}"#),
            ("p/a/package.json", r#"{"name": "a", "workspaces": ["b"]}"#),
            ("p/a/b/package.json", r#"{"name": "b"}"#),
            ("pnpm-workspace.yaml", "packages:\n  - \"p/**\"\n"),
        ];
        let parent = |files: &[(&str, &str)]| {
            let out = run(files);
            let parent = module(&out, "p/a/b").1.parent;
            parent.map(|m| out.modules[m.0 as usize].path.clone())
        };
        assert_eq!(parent(&files).as_deref(), Some(""));
        assert_eq!(parent(&files[..3]).as_deref(), Some("p/a"));
    }

    /// The tool installs a workspace from its root, so a lockfile that a
    /// member still has says nothing.
    #[test]
    fn the_lockfile_of_the_root_comes_before_one_of_a_member() {
        let lock = |version: &str| {
            format!(
                r#"{{"lockfileVersion": 3, "packages": {{"": {{}},
                    "node_modules/a": {{"version": "{version}"}}}}}}"#
            )
        };
        let (root, own) = (lock("1.1.0"), lock("1.0.0"));
        let out = run(&[
            ("package.json", r#"{"name": "mono", "workspaces": ["m"]}"#),
            ("package-lock.json", &root),
            (
                "m/package.json",
                r#"{"name": "m", "dependencies": {"a": "^1.0.0"}}"#,
            ),
            ("m/package-lock.json", &own),
        ]);
        let locked = dep(&out, "m", "a", DepSource::Locked);
        assert_eq!(locked.locked_version.as_deref(), Some("1.1.0"));
    }

    #[test]
    fn workspaces_object_form() {
        let out = run(&[
            (
                "package.json",
                r#"{"private": true, "workspaces": {"packages": ["libs/*"], "nohoist": ["**/x"]}}"#,
            ),
            ("libs/one/package.json", r#"{"name": "one"}"#),
        ]);
        assert_eq!(module(&out, "libs/one").1.parent, Some(ModuleIdx(0)));
    }

    #[test]
    fn pnpm_workspace_globs_catalogs_and_nested_roots() {
        // Shaped like prometheus web/ui: react-app is a separate root.
        let out = run(&[
            (
                "web/ui/package.json",
                r#"{"name": "prometheus-io", "private": true, "packageManager": "pnpm@10.0.0",
                    "devDependencies": {"vite": "catalog:", "eslint": "catalog:lint",
                                        "nope": "catalog:"}}"#,
            ),
            (
                "web/ui/pnpm-workspace.yaml",
                "# comment\npackages:\n  - \"mantine-ui\"\n  - 'module/*' # trailing\n\
                 catalog:\n  'vite': ^8.3.8\n  entities: '^7.0.1'\n\
                 catalogs:\n  lint:\n    eslint: ^10.0.0\n\
                 allowBuilds:\n  esbuild: true\n",
            ),
            (
                "web/ui/mantine-ui/package.json",
                r#"{"name": "@prometheus-io/app", "private": true,
                    "dependencies": {"@prometheus-io/codemirror-promql": "workspace:*"}}"#,
            ),
            (
                "web/ui/module/codemirror-promql/package.json",
                r#"{"name": "@prometheus-io/codemirror-promql", "version": "0.300.0"}"#,
            ),
            (
                "web/ui/react-app/package.json",
                r#"{"name": "graph", "private": true, "dependencies": {
                    "@prometheus-io/codemirror-promql": "link:../module/codemirror-promql"}}"#,
            ),
            (
                "web/ui/react-app/pnpm-workspace.yaml",
                "packages: []\npeerDependencyRules:\n  allowedVersions:\n    'a>b': ^1\n",
            ),
        ]);
        let (root, rm) = module(&out, "web/ui");
        assert_eq!(rm.build_system, BuildSystem::Pnpm);
        assert_eq!(
            module(&out, "web/ui/mantine-ui").1.parent,
            Some(ModuleIdx(root as u32))
        );
        assert_eq!(
            module(&out, "web/ui/module/codemirror-promql").1.parent,
            Some(ModuleIdx(root as u32))
        );
        let (_, ra) = module(&out, "web/ui/react-app");
        assert_eq!(ra.parent, None);
        assert_eq!(ra.build_system, BuildSystem::Pnpm);

        let d = dep(
            &out,
            "web/ui/mantine-ui",
            "@prometheus-io/codemirror-promql",
            DepSource::Declared,
        );
        assert_eq!(internal_to(&out, d), "web/ui/module/codemirror-promql");
        let d = dep(
            &out,
            "web/ui/react-app",
            "@prometheus-io/codemirror-promql",
            DepSource::Declared,
        );
        assert_eq!(internal_to(&out, d), "web/ui/module/codemirror-promql");

        let d = dep(&out, "web/ui", "vite", DepSource::Declared);
        assert_eq!(d.constraint.as_ref().unwrap().raw, "catalog:");
        let c = dep(&out, "web/ui", "vite", DepSource::VersionCatalog);
        assert_eq!(
            c.constraint,
            Some(Constraint {
                raw: "^8.3.8".into(),
                parsed: true
            })
        );
        assert_eq!(c.provenance.path, "web/ui/pnpm-workspace.yaml");
        assert_eq!(c.provenance.line, Some(6));
        let c = dep(&out, "web/ui", "eslint", DepSource::VersionCatalog);
        assert_eq!(c.constraint.as_ref().unwrap().raw, "^10.0.0");
        assert!(deps(&out, "web/ui", "nope", DepSource::VersionCatalog).is_empty());
        assert!(
            out.diagnostics
                .iter()
                .any(|d| d.code == DiagCode::UnknownCatalogAlias && d.message.contains("nope"))
        );
        assert_eq!(out.publications.len(), 1);
    }

    #[test]
    fn path_git_url_and_alias_specifiers() {
        let out = run(&[
            (
                "app/package.json",
                r#"{"name": "app", "dependencies": {
                    "lib": "file:../lib",
                    "rel": "../lib",
                    "tgz": "file:vendor/thing-1.0.0.tgz",
                    "esc": "link:../../../outside",
                    "g1": "git+https://github.com/Owner/Repo.git#v1.2.0",
                    "g2": "git+ssh://git@github.com:owner/g2.git",
                    "g3": "github:owner/g3#main",
                    "g4": "owner/g4",
                    "g5": "https://gitlab.com/group/g5.git",
                    "tar": "https://example.com/pkg.tgz",
                    "tsnative": "npm:@typescript/native-preview@^7.0.2",
                    "plain-alias": "npm:lodash",
                    "tagged": "latest",
                    "weird": "exec:./build.sh"
                }}"#,
            ),
            ("lib/package.json", r#"{"name": "the-lib"}"#),
        ]);
        let d = dep(&out, "app", "lib", DepSource::Declared);
        assert_eq!(internal_to(&out, d), "lib");
        let d = dep(&out, "app", "rel", DepSource::Declared);
        assert_eq!(internal_to(&out, d), "lib");
        let unresolved = |name: &str| match &dep(&out, "app", name, DepSource::Declared).target {
            Resolution::Unresolved { reason } => reason.clone(),
            other => panic!("{name}: {other:?}"),
        };
        assert!(unresolved("tgz").contains("no package.json"));
        assert!(unresolved("esc").contains("leaves the repository"));
        assert_eq!(unresolved("g1"), "git dependency: github.com/Owner/Repo");
        assert_eq!(unresolved("g2"), "git dependency: github.com/owner/g2");
        assert_eq!(unresolved("g3"), "git dependency: github.com/owner/g3");
        assert_eq!(unresolved("g4"), "git dependency: github.com/owner/g4");
        assert_eq!(unresolved("g5"), "git dependency: gitlab.com/group/g5");
        assert!(unresolved("tar").starts_with("tarball URL"));
        assert!(unresolved("weird").contains("exec"));

        let d = dep(
            &out,
            "app",
            "@typescript/native-preview",
            DepSource::Declared,
        );
        assert_eq!(d.raw_name, "tsnative");
        assert_eq!(d.target, Resolution::Pending);
        assert!(!d.constraint.as_ref().unwrap().parsed);
        assert_eq!(
            dep(&out, "app", "lodash", DepSource::Declared).raw_name,
            "plain-alias"
        );

        let d = dep(&out, "app", "tagged", DepSource::Declared);
        assert_eq!(d.target, Resolution::Pending);
        assert!(!d.constraint.as_ref().unwrap().parsed);
        assert!(
            out.diagnostics
                .iter()
                .any(|x| x.code == DiagCode::ParseError && x.message.contains("latest"))
        );
    }

    #[test]
    fn package_lock_v3_with_workspaces() {
        let out = run(&[
            (
                "package.json",
                r#"{"name": "root", "private": true, "workspaces": ["packages/*"],
                    "devDependencies": {"express": "^5.3.0", "@m/a": "*"}}"#,
            ),
            (
                "packages/a/package.json",
                r#"{"name": "@m/a", "dependencies": {"debug": "^4", "ms": "^2"}}"#,
            ),
            (
                "package-lock.json",
                r#"{
  "name": "root",
  "lockfileVersion": 3,
  "packages": {
    "": {"name": "root"},
    "node_modules/express": {"version": "5.3.1", "dev": true},
    "node_modules/@m/a": {"resolved": "packages/a", "link": true},
    "node_modules/ms": {"version": "2.1.3"},
    "packages/a/node_modules/debug": {"version": "4.4.0"},
    "node_modules/debug": {"version": "2.6.9"}
  }
}"#,
            ),
        ]);
        let l = dep(&out, "", "express", DepSource::Locked);
        assert_eq!(l.locked_version.as_deref(), Some("5.3.1"));
        assert_eq!(l.scope, Scope::Dev);
        assert_eq!(l.constraint, None);
        assert_eq!(l.provenance.path, "package-lock.json");
        assert_eq!(l.provenance.line, Some(6));
        // Workspace links are internal: no locked row.
        assert!(deps(&out, "", "@m/a", DepSource::Locked).is_empty());
        // Nested node_modules wins over the hoisted copy.
        let l = dep(&out, "packages/a", "debug", DepSource::Locked);
        assert_eq!(l.locked_version.as_deref(), Some("4.4.0"));
        let l = dep(&out, "packages/a", "ms", DepSource::Locked);
        assert_eq!(l.locked_version.as_deref(), Some("2.1.3"));
        assert!(out.diagnostics.is_empty(), "{:#?}", out.diagnostics);
    }

    #[test]
    fn package_lock_v1_and_shrinkwrap_preference() {
        let out = run(&[
            (
                "package.json",
                r#"{"name": "old", "dependencies": {"lodash": "^4.17.0"}}"#,
            ),
            (
                "package-lock.json",
                r#"{"lockfileVersion": 1, "dependencies": {"lodash": {"version": "4.17.20"}}}"#,
            ),
            (
                "npm-shrinkwrap.json",
                r#"{"lockfileVersion": 1, "dependencies": {"lodash": {"version": "4.17.21"}}}"#,
            ),
        ]);
        let l = dep(&out, "", "lodash", DepSource::Locked);
        assert_eq!(l.locked_version.as_deref(), Some("4.17.21"));
        assert_eq!(l.provenance.path, "npm-shrinkwrap.json");
    }

    #[test]
    fn pnpm_lock_v9_multi_document() {
        let lock = "---\nlockfileVersion: '9.0'\n\nimporters:\n\n  .:\n    configDependencies: {}\n    \
packageManagerDependencies:\n      pnpm:\n        specifier: 12.21.0\n        version: 12.21.0\n\n\
packages:\n\n  '@pnpm/exe@12.21.0':\n    resolution: {integrity: sha512-x}\n    cpu: [arm64]\n\n\
---\nlockfileVersion: '9.0'\n\nsettings:\n  autoInstallPeers: true\n\n\
importers:\n\n  .:\n    devDependencies:\n      '@babel/parser':\n        specifier: 'catalog:'\n        \
version: 7.29.12\n      '@rollup/plugin-alias':\n        specifier: ^6.0.1\n        \
version: 6.0.1(rollup@4.68.7)\n      typescript:\n        specifier: npm:@typescript/typescript6@^6.0.2\n        \
version: '@typescript/typescript6@6.0.2'\n\n  packages/shared: {}\n\n  packages/vue:\n    dependencies:\n      \
'@vue/shared':\n        specifier: workspace:*\n        version: link:../shared\n      \
csstype:\n        specifier: ^3.1.3\n        version: 3.1.3\n\npackages:\n\n  csstype@3.1.3:\n    \
resolution: {integrity: sha512-y}\n";
        let out = run(&[
            (
                "package.json",
                r#"{"name": "core", "private": true, "devDependencies": {
                    "@babel/parser": "catalog:", "@rollup/plugin-alias": "^6.0.1",
                    "typescript": "npm:@typescript/typescript6@^6.0.2"}}"#,
            ),
            (
                "pnpm-workspace.yaml",
                "packages:\n  - 'packages/*'\ncatalog:\n  '@babel/parser': ^7.29.12\n",
            ),
            ("pnpm-lock.yaml", lock),
            ("packages/shared/package.json", r#"{"name": "@vue/shared"}"#),
            (
                "packages/vue/package.json",
                r#"{"name": "vue", "dependencies": {"@vue/shared": "workspace:*", "csstype": "^3.1.3"}}"#,
            ),
        ]);
        let issues: Vec<_> = out
            .diagnostics
            .iter()
            .filter(|d| d.severity == Severity::Warn)
            .collect();
        assert!(issues.is_empty(), "{issues:#?}");
        let l = dep(&out, "", "@babel/parser", DepSource::Locked);
        assert_eq!(l.locked_version.as_deref(), Some("7.29.12"));
        assert_eq!(l.provenance.line, Some(29));
        let l = dep(&out, "", "@rollup/plugin-alias", DepSource::Locked);
        assert_eq!(l.locked_version.as_deref(), Some("6.0.1"));
        let l = dep(&out, "", "@typescript/typescript6", DepSource::Locked);
        assert_eq!(l.locked_version.as_deref(), Some("6.0.2"));
        assert_eq!(l.raw_name, "typescript");
        let l = dep(&out, "packages/vue", "csstype", DepSource::Locked);
        assert_eq!(l.locked_version.as_deref(), Some("3.1.3"));
        assert!(deps(&out, "packages/vue", "@vue/shared", DepSource::Locked).is_empty());
        // The pnpm self-management document contributes nothing.
        assert!(out.dependencies.iter().all(|d| d.coordinate.name != "pnpm"));
        assert_eq!(
            module(&out, "packages/vue").1.build_system,
            BuildSystem::Pnpm
        );
    }

    #[test]
    fn yarn_v1_and_berry_locks() {
        let v1 = "# THIS IS AN AUTOGENERATED FILE.\n# yarn lockfile v1\n\n\n\
\"@babel/code-frame@^7.0.0\", \"@babel/code-frame@^7.10.4\":\n  version \"7.27.1\"\n  \
resolved \"https://registry.yarnpkg.com/x.tgz\"\n  dependencies:\n    js-tokens \"^4.0.0\"\n\n\
react@^18.2.0:\n  version \"18.3.1\"\n";
        let out = run(&[
            (
                "bench/package.json",
                r#"{"name": "jsx", "dependencies": {"react": "^18.2.0", "@babel/code-frame": "^7.10.4", "absent": "^1"}}"#,
            ),
            ("bench/yarn.lock", v1),
        ]);
        let (_, m) = module(&out, "bench");
        assert_eq!(m.build_system, BuildSystem::Yarn);
        let l = dep(&out, "bench", "react", DepSource::Locked);
        assert_eq!(l.locked_version.as_deref(), Some("18.3.1"));
        assert_eq!(l.provenance.line, Some(11));
        let l = dep(&out, "bench", "@babel/code-frame", DepSource::Locked);
        assert_eq!(l.locked_version.as_deref(), Some("7.27.1"));
        assert_eq!(l.provenance.line, Some(5));
        assert!(deps(&out, "bench", "absent", DepSource::Locked).is_empty());

        let berry = "# This file is generated by running \"yarn install\".\n\n__metadata:\n  version: 8\n  \
cacheKey: 10c0\n\n\"lodash@npm:^4.17.0, lodash@npm:^4.17.21\":\n  version: 4.17.21\n  \
resolution: \"lodash@npm:4.17.21\"\n  checksum: 10c0/abc\n  languageName: node\n  linkType: hard\n\n\
\"web@workspace:.\":\n  version: 0.0.0-use.local\n  resolution: \"web@workspace:.\"\n";
        let out = run(&[
            (
                "package.json",
                r#"{"name": "web", "packageManager": "yarn@4.1.0", "dependencies": {"lodash": "^4.17.0"}}"#,
            ),
            ("yarn.lock", berry),
        ]);
        let l = dep(&out, "", "lodash", DepSource::Locked);
        assert_eq!(l.locked_version.as_deref(), Some("4.17.21"));
        assert_eq!(l.provenance.line, Some(7));
        assert_eq!(module(&out, "").1.build_system, BuildSystem::Yarn);
    }

    #[test]
    fn orphan_lockfile_is_a_diagnostic_only() {
        let out = run(&[(
            "kotlin-js-store/yarn.lock",
            "# yarn lockfile v1\n\nmocha@^10:\n  version \"10.8.2\"\n",
        )]);
        assert!(out.modules.is_empty() && out.dependencies.is_empty());
        assert_eq!(out.diagnostics.len(), 1);
        assert_eq!(out.diagnostics[0].severity, Severity::Info);
        assert_eq!(
            out.diagnostics[0].provenance.path,
            "kotlin-js-store/yarn.lock"
        );
    }

    #[test]
    fn a_lockfile_of_undeclared_packages_is_noted() {
        let noted = |files: &[(&str, &str)]| {
            run(files)
                .diagnostics
                .iter()
                .any(|d| d.message == crate::model::unclaimed_lock::NPM_UNDECLARED)
        };
        const NAMED: &str = r#"{"name": "app"}"#;
        for (lock, text, want) in [
            (
                "package-lock.json",
                r#"{"lockfileVersion": 3, "packages": {"": {"name": "app"}}}"#,
                false,
            ),
            (
                "package-lock.json",
                r#"{"lockfileVersion": 3, "packages": {"": {}, "m": {}, "node_modules/m": {"link": true}}}"#,
                false,
            ),
            (
                "package-lock.json",
                r#"{"lockfileVersion": 3, "packages": {"": {}, "node_modules/x": {"version": "1.0.0"}}}"#,
                true,
            ),
            (
                "package-lock.json",
                r#"{"lockfileVersion": 1, "dependencies": {"x": {"version": "1.0.0"}}}"#,
                true,
            ),
            ("package-lock.json", r#"{"lockfileVersion": 1}"#, false),
            ("package-lock.json", r#"{"lockfileVersion": 4}"#, true),
            ("yarn.lock", "# yarn lockfile v1\n\n\n", false),
            (
                "yarn.lock",
                "__metadata:\n  version: 8\n\n\"app@workspace:.\":\n  version: 0.0.0-use.local\n  resolution: \"app@workspace:.\"\n",
                false,
            ),
            ("yarn.lock", "x@^1:\n  version \"1.0.0\"\n", true),
            (
                "pnpm-lock.yaml",
                "lockfileVersion: '9.0'\n\nimporters:\n\n  .: {}\n",
                false,
            ),
            (
                "pnpm-lock.yaml",
                "lockfileVersion: 5.4\n\nspecifiers: {}\n",
                false,
            ),
            (
                "pnpm-lock.yaml",
                "lockfileVersion: '6.0'\n\ndependencies:\n  x:\n    specifier: ^1\n    version: 1.0.0\n",
                true,
            ),
            (
                "pnpm-lock.yaml",
                "lockfileVersion: '13.0'\n\nprojects: {}\n",
                true,
            ),
        ] {
            assert_eq!(
                noted(&[("package.json", NAMED), (lock, text)]),
                want,
                "{text}"
            );
            // What a manifest declares is read as before.
            let deps = r#"{"name": "app", "dependencies": {"x": "^1"}}"#;
            assert!(!noted(&[("package.json", deps), (lock, text)]), "{text}");
        }
        let root = r#"{"name": "app", "workspaces": ["*/*"]}"#;
        let member = r#"{"name": "m", "dependencies": {"x": "^1"}}"#;
        let lock = "x@^1:\n  version \"1.0.0\"\n";
        for (at, want) in [
            ("packages/m/package.json", false),
            ("examples/m/package.json", true),
        ] {
            let files = [("package.json", root), (at, member), ("yarn.lock", lock)];
            assert_eq!(noted(&files), want, "{at}");
        }
        let own = [
            ("examples/m/package.json", member),
            ("examples/m/yarn.lock", lock),
        ];
        assert!(!noted(&own));
    }

    #[test]
    fn peer_and_dev_of_same_name_are_two_rows() {
        let out = run(&[(
            "package.json",
            r#"{"name": "plugin", "peerDependencies": {"vue": "^3"}, "devDependencies": {"vue": "^3.5.0"}}"#,
        )]);
        let v = deps(&out, "", "vue", DepSource::Declared);
        let scopes: HashSet<Scope> = v.iter().map(|d| d.scope).collect();
        assert_eq!(scopes, HashSet::from([Scope::Peer, Scope::Dev]));
    }

    #[test]
    fn hostile_inputs_yield_diagnostics_not_panics() {
        let deep = format!("{}{}", "[".repeat(200), "]".repeat(200));
        let files = vec![
            SourceFile {
                path: "bad/package.json".into(),
                blob_oid: "b1".into(),
                kind: FileKind::Manifest,
                bytes: b"{\"name\": \"\xff\xfe\"}".to_vec(),
            },
            file("deep/package.json", &deep),
            file("arr/package.json", "[1, 2]"),
            file("broken/package.json", "{\n\"name\": \"x\",\n"),
            file(
                "typed/package.json",
                r#"{"name": "typed", "dependencies": ["a"], "devDependencies": {"b": 1, "c": "^1"}, "workspaces": 7}"#,
            ),
            file(
                "y/pnpm-workspace.yaml",
                &format!(
                    "packages:\n{}\n  - [unterminated\n\t- tab\n? complex\n",
                    (0..300)
                        .map(|i| format!("{}k{i}:", " ".repeat((i + 1) * 2)))
                        .collect::<Vec<_>>()
                        .join("\n")
                ),
            ),
            file(
                "y/package.json",
                r#"{"name": "y-root", "workspaces": ["*/**/**/**/**/**/**/**/**/**/**/**/**/**/**/**/**/**/**/**/**/**/x"]}"#,
            ),
            file(
                "y/a/b/c/d/e/f/g/h/i/j/k/l/m/n/o/p/package.json",
                r#"{"name": "deep-member"}"#,
            ),
            file("pnpm-lock.yaml", "importers:\n  .:\n    dependencies: {\n"),
            file("yarn.lock", "\"unterminated:\n  version\n"),
        ];
        let out = run_with(&files, &Limits::DEFAULT);
        let codes: Vec<(String, DiagCode)> = out
            .diagnostics
            .iter()
            .map(|d| (d.provenance.path.clone(), d.code))
            .collect();
        assert!(codes.contains(&("bad/package.json".into(), DiagCode::NotUtf8)));
        assert!(codes.contains(&("deep/package.json".into(), DiagCode::DepthCap)));
        assert!(codes.contains(&("arr/package.json".into(), DiagCode::ParseError)));
        assert!(codes.contains(&("broken/package.json".into(), DiagCode::ParseError)));
        assert!(codes.contains(&("y/pnpm-workspace.yaml".into(), DiagCode::DepthCap)));
        let typed: Vec<_> = codes
            .iter()
            .filter(|(p, c)| p == "typed/package.json" && *c == DiagCode::ParseError)
            .collect();
        assert_eq!(typed.len(), 3, "{codes:#?}");
        assert_eq!(
            dep(&out, "typed", "c", DepSource::Declared).scope,
            Scope::Dev
        );
        assert!(
            module(&out, "y/a/b/c/d/e/f/g/h/i/j/k/l/m/n/o/p")
                .1
                .parent
                .is_none()
        );
    }

    #[test]
    fn fact_cap_is_enforced() {
        let deps: Vec<String> = (0..50).map(|i| format!("\"d{i}\": \"^1\"")).collect();
        let text = format!(
            "{{\"name\": \"many\", \"dependencies\": {{{}}}}}",
            deps.join(",")
        );
        let limits = Limits {
            max_facts_per_file: 10,
            ..Limits::DEFAULT
        };
        let out = run_with(&[file("package.json", &text)], &limits);
        assert_eq!(out.modules.len(), 1);
        assert_eq!(out.publications.len() + out.dependencies.len(), 9);
        assert_eq!(
            out.diagnostics
                .iter()
                .filter(|d| d.code == DiagCode::CountCap)
                .count(),
            1
        );
    }

    #[test]
    fn semver_ranges() {
        for ok in [
            "",
            "*",
            "x",
            "1",
            "1.2",
            "1.2.3",
            "^1.2.3",
            "~1.2",
            ">=1.0.0 <2.0.0",
            ">= 4.0.0 < 5",
            "1.2.3 - 2.3.4",
            "^18 || ^19",
            "1.x",
            "2.3.X",
            "v1.2.3",
            "=1.2.3",
            "1.0.0-rc.1",
            "1.0.0+build.5",
            "1.0.0-beta.2+exp.sha.5114f85",
            "~>1.2",
            "<=2",
            ">1 <3 || 5",
        ] {
            assert!(is_semver_range(ok), "{ok:?} should parse");
        }
        for bad in [
            "latest",
            "next",
            "1.2.3.4",
            "^",
            ">=",
            "1.2.a",
            "1.0.0-",
            "abc",
            "^1.2 >",
            "1..2",
            "=<1",
            "1.0.0-be ta",
        ] {
            assert!(!is_semver_range(bad), "{bad:?} should not parse");
        }
    }

    #[test]
    fn spec_classification() {
        assert_eq!(classify_spec("workspace:^"), Spec::Workspace("^"));
        assert_eq!(classify_spec("catalog:"), Spec::Catalog("default"));
        assert_eq!(classify_spec("catalog:react18"), Spec::Catalog("react18"));
        assert_eq!(classify_spec("npm:@scope/x@^1"), Spec::Npm("@scope/x@^1"));
        assert_eq!(classify_spec("link:../a"), Spec::Path("link:", "../a"));
        assert_eq!(classify_spec("portal:./p"), Spec::Path("portal:", "./p"));
        assert_eq!(classify_spec("^1.0.0"), Spec::Range("^1.0.0"));
        assert_eq!(classify_spec("@scope/x"), Spec::Range("@scope/x"));
        assert_eq!(classify_spec("jsr:@std/path"), Spec::Other("jsr"));
        assert_eq!(
            classify_spec("git://github.com/a/b.git#semver:^1"),
            Spec::Git("github.com/a/b".into())
        );
    }

    #[test]
    fn globs() {
        use crate::globs::{Glob, MAX_STEPS, Selection, Work, parts};
        for (glob, path, want) in [
            ("packages/*", "packages/a", true),
            ("packages/*", "packages/a/b", false),
            ("packages/*", "packages", false),
            ("./packages/*/", "packages/a", true),
            ("packages/**", "packages/a/b", true),
            ("**/x", "a/b/x", true),
            ("**/x", "x", true),
            ("mantine-ui", "mantine-ui", true),
            ("pkg-?", "pkg-a", true),
            ("a*c*", "abcde", true),
            ("a*c", "abcd", false),
            (".", "anything", false),
        ] {
            let mut work = Work::new(MAX_STEPS);
            let got = Glob::new(glob).names(&parts(path), &mut work);
            assert_eq!(got, Ok(want), "{glob} {path}");
        }
        let named = |globs: &[&str], path: &str| {
            let mut work = Work::new(MAX_STEPS);
            let all = Selection::new(globs.iter().copied());
            all.selects(path, &parts(path), &mut work).unwrap()
        };
        assert!(named(&["packages/*", "!packages/skip"], "packages/a"));
        assert!(!named(&["packages/*", "!packages/skip"], "packages/skip"));
        assert!(!named(&["!packages/skip"], "packages/a"));
        let mut work = Work::new(MAX_STEPS);
        let long = "a".repeat(200);
        let hostile = Glob::new("*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*b");
        assert_eq!(hostile.names(&[&long], &mut work), Ok(false));
    }

    #[test]
    fn yaml_subset() {
        let text = "a:\n  b: 'x''y'\n  c: \"q\\\"z\" # note\n  d: {integrity: sha, n: [1, 2]}\n\
                    list:\n- one\n- k: v\n  k2: v2\nlast: ~\n";
        let p = yaml::parse(text, None, 64);
        assert_eq!(p.unparsed, 0);
        let doc = &p.docs[0];
        let a = doc.get("a").unwrap();
        assert_eq!(a.get("b").unwrap().as_str(), Some("x'y"));
        assert_eq!(a.get("c").unwrap().as_str(), Some("q\"z"));
        assert_eq!(a.get("c").unwrap().line, 3);
        let d = a.get("d").unwrap();
        assert_eq!(d.get("integrity").unwrap().as_str(), Some("sha"));
        assert_eq!(d.get("n").unwrap().items().len(), 2);
        let list = doc.get("list").unwrap().items();
        assert_eq!(list[0].as_str(), Some("one"));
        assert_eq!(list[1].get("k2").unwrap().as_str(), Some("v2"));
        assert_eq!(doc.get("last").unwrap().value, yaml::Value::Null);
        let filtered = yaml::parse(text, Some(&["last"]), 64);
        assert!(filtered.docs[0].get("a").is_none());
    }

    #[test]
    fn pnpm_versions() {
        assert_eq!(pnpm_version("6.0.1(rollup@4.68.7)", false), "6.0.1");
        assert_eq!(
            pnpm_version("@typescript/typescript6@6.0.2", false),
            "6.0.2"
        );
        assert_eq!(pnpm_version("1.2.3_react@18.0.0", true), "1.2.3");
        assert_eq!(pnpm_version("3.1.3", false), "3.1.3");
    }

    /// T0 counts for this parser group alone. Run with
    /// `cargo test -p lanternfish-deps --release -- --ignored t0_js_counts --nocapture`;
    /// needs the T0 mirrors, so it is ignored by default.
    #[test]
    #[ignore = "needs the T0 mirrors"]
    fn t0_js_counts() {
        let manifest = std::env::var("LANTERNFISH_T0_MANIFEST").unwrap_or_else(|_| {
            lanternfish_core::DataLayout::from_env()
                .manifest("T0")
                .to_string_lossy()
                .into_owned()
        });
        let manifest = lanternfish_core::Manifest::load(std::path::Path::new(&manifest)).unwrap();
        let parsers: [&dyn EcosystemParser; 1] = [&JsParser];
        let mut counts: BTreeMap<String, usize> = BTreeMap::new();
        let mut bump = |k: String| *counts.entry(k).or_default() += 1;
        let mut per_repo: BTreeMap<String, (usize, usize, usize)> = BTreeMap::new();
        let mut total_files = 0usize;
        let mut dump = Vec::new();
        for repo in &manifest.repos {
            let Some(rf) = crate::default_ref(repo) else {
                continue;
            };
            let res = crate::extract_snapshot(repo, rf, &parsers, &Limits::DEFAULT).unwrap();
            let o = &res.output;
            total_files += res.files_read.values().sum::<usize>();
            for m in &o.modules {
                bump(format!("modules.role.{:?}", m.role));
                bump(format!("modules.build.{:?}", m.build_system));
            }
            for _ in &o.publications {
                bump("publications".into());
            }
            for d in &o.dependencies {
                bump(format!("deps.source.{:?}", d.source));
                bump(format!("deps.scope.{:?}", d.scope));
                let kind = match &d.target {
                    Resolution::Pending => "pending",
                    Resolution::InternalResolved { .. } => "internal",
                    Resolution::Unresolved { .. } => "unresolved",
                    _ => "other",
                };
                bump(format!("deps.target.{kind}"));
                if d.constraint.as_ref().is_some_and(|c| !c.parsed) {
                    bump("deps.constraint_unparsed".into());
                }
            }
            for d in &o.diagnostics {
                bump(format!("diag.{:?}.{:?}", d.severity, d.code));
                eprintln!(
                    "diag {}: {:?} {}",
                    d.provenance.cite(&res.snapshot),
                    d.code,
                    d.message
                );
            }
            if !o.modules.is_empty() {
                dump.push(serde_json::json!({
                    "snapshot": res.snapshot,
                    "modules": o.modules,
                    "publications": o.publications,
                    "dependencies": o.dependencies,
                    "diagnostics": o.diagnostics,
                }));
                per_repo.insert(
                    repo.repo_id.clone(),
                    (o.modules.len(), o.publications.len(), o.dependencies.len()),
                );
            }
        }
        let report =
            serde_json::json!({ "files": total_files, "totals": counts, "per_repo": per_repo });
        println!("{}", serde_json::to_string_pretty(&report).unwrap());
        if let Ok(path) = std::env::var("LANTERNFISH_JS_COUNTS_OUT") {
            std::fs::write(path, serde_json::to_string_pretty(&report).unwrap()).unwrap();
        }
        if let Ok(path) = std::env::var("LANTERNFISH_JS_DUMP_OUT") {
            std::fs::write(path, serde_json::to_string_pretty(&dump).unwrap()).unwrap();
        }
    }

    /// The files with a note that they are not read in full.
    fn noted(out: &ParseOutput) -> Vec<&str> {
        out.diagnostics
            .iter()
            .filter(|d| d.message.starts_with(crate::model::not_in_full::PREFIX))
            .map(|d| d.provenance.path.as_str())
            .collect()
    }

    /// `name constraint source line` of every row.
    fn rows(out: &ParseOutput) -> Vec<String> {
        out.dependencies
            .iter()
            .map(|d| {
                let c = d.constraint.as_ref().map_or("", |c| c.raw.as_str());
                let line = d.provenance.line.unwrap_or(0);
                format!("{} {c} {}:{line}", d.coordinate.name, d.provenance.path)
            })
            .collect()
    }

    #[test]
    fn pnpm_config_dependencies_are_rows_of_the_root() {
        let ws = "configDependencies:\n  my-hooks: \"1.0.0+sha512-AbC==\"\n  '@o/plugin': ^2.1.0\n  far:\n    tarball: https://h.invalid/far.tgz\n    integrity: 3.0.0+sha512-xyz\n  flow: {integrity: 4.0.0+sha512-q}\n";
        let want = [
            "my-hooks 1.0.0 pnpm-workspace.yaml:2",
            "@o/plugin ^2.1.0 pnpm-workspace.yaml:3",
            "far 3.0.0 pnpm-workspace.yaml:4",
            "flow 4.0.0 pnpm-workspace.yaml:7",
        ];
        let out = run(&[("package.json", "{}"), ("pnpm-workspace.yaml", ws)]);
        assert_eq!(rows(&out), want);
        assert!(out.dependencies.iter().all(|d| d.scope == Scope::Build));
        assert_eq!(noted(&out), [""; 0]);
        // No package.json that the row could belong to.
        let out = run(&[("pnpm-workspace.yaml", ws)]);
        assert_eq!(
            (rows(&out).len(), noted(&out)),
            (0, vec!["pnpm-workspace.yaml"])
        );
        // pnpm 10 also reads them from package.json.
        let out = run(&[(
            "package.json",
            "{\"pnpm\": {\n\"configDependencies\": {\n\"x\": \"1.0.0+sha512-a\"}}}",
        )]);
        assert_eq!(rows(&out), ["x 1.0.0 package.json:2"]);
        // A value that cannot be read is a row all the same.
        let out = run(&[
            ("package.json", "{}"),
            (
                "pnpm-workspace.yaml",
                "configDependencies:\n  odd:\n    x: 1\n",
            ),
        ]);
        assert_eq!(rows(&out), ["odd  pnpm-workspace.yaml:2"]);
    }

    /// A list or a mapping written in a way the YAML reader does not know.
    #[test]
    fn an_unread_section_of_a_pnpm_workspace_is_noted() {
        for (ws, want) in [
            ("packages:\n  - a\ncatalog:\n  x: 1.0.0\n", false),
            (
                "packages: ['a']\ncatalogs: {b: {x: 1.0.0}}\nother: [\n  1,\n]\n",
                false,
            ),
            ("packages:\n", false),
            ("packages: ['*', '**', '*/x', '*a/b', '!c', '.']\n", false),
            ("configDependencies: {}\n", false),
            ("packages: [\n  'a',\n  'b'\n  ]\n", true),
            ("packages: [\n  'a'\n]\n", true),
            ("packages: *list\n", true),
            ("packages:\n  - *one\n", true),
            ("configDependencies: {\n  x: 1.0.0 }\n", true),
            ("configDependencies:\n  <<: *base\n", true),
            ("overrides:\n  a: 1.0.0\n", false),
            ("overrides:\n  a: npm:b@1.0.0\n", true),
            ("overrides: {\n  a: 'npm:b@1.0.0' }\n", true),
            (
                "packageExtensions:\n  a:\n    dependencies:\n      b: '1'\n",
                false,
            ),
            ("include:\n  ./more.yaml: '*'\n", true),
            ("include:\n  ./more.yaml: [overrides, packages]\n", true),
            (
                "include:\n  ./more.yaml: [nodeLinker]\n  '@o/p': [catalog]\n",
                false,
            ),
        ] {
            let out = run(&[
                ("package.json", "{}"),
                ("a/package.json", "{}"),
                ("pnpm-workspace.yaml", ws),
            ]);
            assert_eq!(!noted(&out).is_empty(), want, "{ws}");
        }
    }

    /// npm takes a bundled package that no section lists as a dependency.
    #[test]
    fn a_bundled_package_is_a_dependency() {
        for (text, want) in [
            (
                r#"{"bundleDependencies": ["a"]}"#,
                vec!["a * package.json:1"],
            ),
            (
                r#"{"bundledDependencies": ["a", "a", 1]}"#,
                vec!["a * package.json:1"],
            ),
            (
                r#"{"dependencies": {"a": "^1"}, "bundleDependencies": ["a"]}"#,
                vec!["a ^1 package.json:1"],
            ),
            (
                r#"{"dependencies": {"a": "^1"}, "bundleDependencies": true}"#,
                vec!["a ^1 package.json:1"],
            ),
        ] {
            assert_eq!(rows(&run(&[("package.json", text)])), want, "{text}");
        }
    }

    /// The root can put one package in the place of another. What it adds to a
    /// package from elsewhere no module here declares.
    #[test]
    fn a_package_that_the_root_adds_elsewhere_is_noted() {
        for (text, want) in [
            (
                r#"{"dependencies": {"a": "1"}, "overrides": {"a": "1.0.0", "b": {".": "2", "c": "$a"}}}"#,
                false,
            ),
            (
                r#"{"overrides": {"a": "npm:a@1.0.0", "@o/b@1": "npm:@o/b@2"}}"#,
                false,
            ),
            (r#"{"overrides": {"a": "npm:b@1.0.0"}}"#, true),
            (r#"{"overrides": {"a": "npm:b"}}"#, true),
            (r#"{"overrides": {"b": {"c": {".": "npm:b@1"}}}}"#, true),
            (r#"{"overrides": {"b": {".": "npm:b@1"}}}"#, false),
            (
                r#"{"resolutions": {"**/a": "npm:a@1", "x/@o/a": "npm:@o/a@1"}}"#,
                false,
            ),
            (r#"{"resolutions": {"@o/a": "npm:a@1"}}"#, true),
            (r#"{"pnpm": {"overrides": {"x>a": "npm:a@1"}}}"#, false),
            (r#"{"pnpm": {"overrides": {"x>a": "npm:x@1"}}}"#, true),
            (
                r#"{"packageExtensions": {"a": {"dependencies": {"b": "1"}}}}"#,
                false,
            ),
            (
                r#"{"packageExtensions": {"a": {"optionalDependencies": {"b": "1"}}}}"#,
                false,
            ),
            (
                r#"{"packageExtensions": {"a": {"peerDependencies": {"b": "1"}}}}"#,
                false,
            ),
            (
                r#"{"packageExtensions": {"a": {"dependencies": {}, "peerDependenciesMeta": {"b": {"optional": true}}}}}"#,
                false,
            ),
            (
                r#"{"pnpm": {"packageExtensions": {"a": {"dependencies": {"b": "1"}}}}}"#,
                false,
            ),
            (r#"{"extends": ["profile"]}"#, true),
            (r#"{"extends": []}"#, false),
        ] {
            let out = run(&[("package.json", text)]);
            assert_eq!(!noted(&out).is_empty(), want, "{text}");
        }
        // Only the root of a workspace can.
        let out = run(&[
            ("package.json", r#"{"workspaces": ["a"]}"#),
            ("a/package.json", r#"{"overrides": {"a": "npm:b@1"}}"#),
        ]);
        assert_eq!(noted(&out), [""; 0]);
    }

    /// A lockfile that records a member the tree does not have. A link of npm
    /// is the place of an installed member.
    #[test]
    fn a_member_that_only_a_lockfile_has_is_noted() {
        let npm = |packages: &str| {
            format!("{{\"lockfileVersion\": 3, \"packages\": {{\"\": {{}}{packages}}}}}")
        };
        let pnpm = |member: &str| {
            format!(
                "lockfileVersion: '9.0'\nimporters:\n  .:\n    dependencies:\n      x:\n        version: 1.0.0\n  {member}:\n    dependencies:\n      x:\n        version: 1.0.0\n"
            )
        };
        for (lock, text, want) in [
            ("package-lock.json", npm(""), false),
            ("package-lock.json", npm(", \"a\": {}"), false),
            ("package-lock.json", npm(", \"gone\": {}"), true),
            (
                "package-lock.json",
                npm(", \"gone\": {\"link\": true}"),
                false,
            ),
            ("package-lock.json", npm(", \"node_modules/x\": {}"), false),
            ("pnpm-lock.yaml", pnpm("a"), false),
            ("pnpm-lock.yaml", pnpm("gone"), true),
        ] {
            let out = run(&[
                ("package.json", r#"{"dependencies": {"x": "1"}}"#),
                ("a/package.json", "{}"),
                (lock, &text),
            ]);
            assert_eq!(noted(&out).contains(&lock), want, "{text}");
        }
    }

    /// Which versions of the format of pnpm-lock.yaml are known.
    #[test]
    fn a_later_pnpm_lockfile_may_list_anything() {
        let unknown = |version: &str| {
            let out = run(&[
                ("package.json", "{}"),
                ("pnpm-lock.yaml", &format!("lockfileVersion: '{version}'\n")),
            ]);
            let msg = crate::model::unclaimed_lock::NPM_UNDECLARED;
            out.diagnostics.iter().any(|d| d.message == msg)
        };
        assert_eq!((unknown("9.0"), unknown("10.0")), (false, true));
    }

    /// What is installed in `node_modules` is no member.
    #[test]
    fn an_installed_link_is_no_member() {
        let noted_with = |link: &str| {
            let files = [
                file("package.json", r#"{"workspaces": ["**"]}"#),
                file("a/package.json", "{}"),
            ];
            let out = JsParser.parse(&ParseInput {
                snapshot: &snapshot(),
                files: &files,
                unread: &[],
                gitlinks: &[],
                symlinks: &[link.to_string()],
                superproject_url: "",
                limits: &Limits::DEFAULT,
            });
            !noted(&out).is_empty()
        };
        assert!(noted_with("b/c"));
        assert!(!noted_with("b/node_modules/c"));
    }

    /// Twice the entries is about twice the work.
    #[test]
    fn the_work_of_overrides_grows_with_the_file() {
        let steps = |n: usize| {
            let all: Vec<String> = (0..n)
                .map(|i| format!("\"p{i}\": \"npm:p{i}@1\""))
                .collect();
            let text = format!("{{\"overrides\": {{{}}}}}", all.join(","));
            crate::work::steps_of(|| {
                run(&[("package.json", &text)]);
            })
        };
        let (one, two) = (steps(1000), steps(2000));
        assert!(one >= 1000 && two < one * 5 / 2, "{one} {two}");
    }

    /// `name raw_name source` of every row.
    fn named(out: &ParseOutput) -> Vec<String> {
        out.dependencies
            .iter()
            .map(|d| format!("{} {} {:?}", d.coordinate.name, d.raw_name, d.source))
            .collect()
    }

    /// An alias in a catalog is the row of the real package, wherever the
    /// catalog is: pnpm, yarn and bun, the default one and one with a name.
    #[test]
    fn an_alias_in_a_catalog_is_one_in_the_manifest() {
        let user = |c: &str| {
            format!(r#"{{"dependencies": {{"vite": "catalog:{c}", "left": "catalog:{c}"}}}}"#)
        };
        let (plain, lint) = (user(""), user("lint"));
        let entries = "vite: npm:rolldown-vite@7.0.0\n";
        let default = format!("catalog:\n  {entries}  left: ^1.0.0\n");
        let named_one = format!("catalogs:\n  lint:\n    {entries}    left: ^1.0.0\n");
        let json = r#"{"vite": "npm:rolldown-vite@7.0.0", "left": "^1.0.0"}"#;
        let ws = r#""workspaces": {"packages": ["a"]"#;
        let bun = [
            (&plain, format!(r#"{{{ws}, "catalog": {json}}}}}"#)),
            (
                &lint,
                format!(r#"{{{ws}, "catalogs": {{"lint": {json}}}}}}}"#),
            ),
            (&plain, format!(r#"{{{ws}}}, "catalog": {json}}}"#)),
            (
                &lint,
                format!(r#"{{{ws}}}, "catalogs": {{"lint": {json}}}}}"#),
            ),
        ];
        let root = r#"{"workspaces": ["a"]}"#;
        let pnpm = |c: &str| format!("packages: ['a']\n{c}");
        let (pnpm_default, pnpm_named) = (pnpm(&default), pnpm(&named_one));
        let mut cases = vec![
            (&plain, vec![("pnpm-workspace.yaml", pnpm_default.as_str())]),
            (&lint, vec![("pnpm-workspace.yaml", pnpm_named.as_str())]),
            (
                &plain,
                vec![("package.json", root), (".yarnrc.yml", default.as_str())],
            ),
            (
                &lint,
                vec![("package.json", root), (".yarnrc.yml", named_one.as_str())],
            ),
        ];
        cases.extend(
            bun.iter()
                .map(|(user, t)| (*user, vec![("package.json", t.as_str())])),
        );
        for (user, mut files) in cases {
            files.push(("a/package.json", user.as_str()));
            let out = run(&files);
            let mut rows = named(&out);
            rows.sort();
            let want = [
                "left left Declared",
                "left left VersionCatalog",
                "rolldown-vite vite Declared",
                "rolldown-vite vite VersionCatalog",
            ];
            assert_eq!(rows, want, "{files:?}");
            let cited = |raw: &str| {
                let mut all = out.dependencies.iter();
                let c = all.find(|d| d.raw_name == raw && d.source == DepSource::VersionCatalog);
                let at = &c.unwrap().provenance;
                let (_, text) = files.iter().find(|(p, _)| *p == at.path).unwrap();
                let line = at.line.unwrap() as usize;
                text.lines().nth(line - 1).unwrap().to_string()
            };
            assert!(cited("vite").contains("rolldown-vite"), "{files:?}");
            assert_eq!(noted(&out), [""; 0], "{files:?}");
        }
    }

    /// The version of an alias in a catalog is in the lockfile under the name
    /// that the manifest uses; yarn has the entry of the catalog there.
    #[test]
    fn an_alias_in_a_catalog_has_its_locked_version() {
        let user = r#"{"packageManager": "PM", "dependencies": {"vite": "catalog:"}}"#;
        let catalog = "catalog:\n  vite: npm:rolldown-vite@^7.0.0\n";
        let pnpm = "lockfileVersion: '9.0'\nimporters:\n  .:\n    dependencies:\n      vite:\n        specifier: 'catalog:'\n        version: rolldown-vite@7.0.1\n";
        let yarn = "__metadata:\n  version: 8\n\n\"vite@npm:rolldown-vite@^7.0.0\":\n  version: 7.0.1\n  resolution: \"rolldown-vite@npm:7.0.1\"\n";
        for (pm, at, lock_at, lock) in [
            ("pnpm@10.0.0", "pnpm-workspace.yaml", "pnpm-lock.yaml", pnpm),
            ("yarn@4.10.0", ".yarnrc.yml", "yarn.lock", yarn),
        ] {
            let user = user.replace("PM", pm);
            let out = run(&[("package.json", &user), (at, catalog), (lock_at, lock)]);
            let locked = out
                .dependencies
                .iter()
                .find(|d| d.source == DepSource::Locked);
            let locked = locked.unwrap_or_else(|| panic!("{pm}: {:?}", named(&out)));
            let got = (&*locked.coordinate.name, locked.locked_version.as_deref());
            assert_eq!(got, ("rolldown-vite", Some("7.0.1")), "{pm}");
        }
    }

    /// The catalog of the build system in use goes before another one.
    #[test]
    fn the_catalog_of_the_build_system_goes_first() {
        let user = r#"{"packageManager": "yarn@4.10.0", "dependencies": {"x": "catalog:"}}"#;
        let out = run(&[
            ("package.json", user),
            ("pnpm-workspace.yaml", "catalog:\n  x: npm:of-pnpm@1\n"),
            (".yarnrc.yml", "catalog:\n  x: npm:of-yarn@1\n"),
        ]);
        assert_eq!(out.dependencies[0].coordinate.name, "of-yarn");
    }

    /// yarn also reads the `.yarnrc.yml` of the folders above, the nearest
    /// first.
    #[test]
    fn a_catalog_of_yarn_counts_below_its_folder() {
        let user = r#"{"dependencies": {"x": "catalog:", "y": "catalog:"}}"#;
        let out = run(&[
            (
                ".yarnrc.yml",
                "catalog:\n  x: npm:far@1\n  y: npm:above@1\n",
            ),
            ("a/.yarnrc.yml", "catalog:\n  x: npm:near@1\n"),
            ("a/b/package.json", user),
        ]);
        let declared = named(&out);
        let declared = declared.iter().filter(|d| d.ends_with("Declared"));
        let want = ["near x Declared", "above y Declared"];
        assert_eq!(declared.collect::<Vec<_>>(), want);
        assert_eq!(noted(&out), [""; 0]);
    }

    /// Without its entry nothing says which package `catalog:` stands for.
    #[test]
    fn a_catalog_entry_that_is_not_here_is_noted() {
        let user = r#"{"dependencies": {"x": "catalog:", "y": "catalog:z"}}"#;
        let ws = "catalog:\n  x: 1.0.0\ncatalogs:\n  z:\n    y: 1.0.0\n";
        for (files, want) in [
            (vec![("pnpm-workspace.yaml", ws)], vec![]),
            (vec![(".yarnrc.yml", ws)], vec![]),
            (vec![], vec!["package.json"]),
            (
                vec![(".yarnrc.yml", "catalog:\n  x: 1.0.0\n")],
                vec!["package.json"],
            ),
            // A catalog that is written in a way that is not read.
            (
                vec![(".yarnrc.yml", "catalog:\n  <<: *all\n  x: 1\n  y: 1\n")],
                vec!["package.json", ".yarnrc.yml"],
            ),
        ] {
            let mut files = files;
            files.push(("package.json", user));
            let mut got = noted(&run(&files))
                .iter()
                .map(|p| p.to_string())
                .collect::<Vec<_>>();
            got.sort_by_key(|p| p != "package.json");
            assert_eq!(got, want, "{files:?}");
        }
        // Other settings of yarn say nothing of a package.
        let rc = "nodeLinker: node-modules\nplugins: [\n  a\n]\n";
        assert_eq!(
            noted(&run(&[("package.json", "{}"), (".yarnrc.yml", rc)])),
            [""; 0]
        );
    }

    /// An override takes the entry of a catalog too, and that can be another
    /// package.
    #[test]
    fn an_override_by_a_catalog_can_be_another_package() {
        let catalogs =
            "catalog:\n  a: npm:b@1\n  c: 1.0.0\ncatalogs:\n  z:\n    a: npm:a@1\n    c: npm:b@1\n";
        for (key, spec, want) in [
            ("a", "catalog:", true),
            ("x>a@1", "catalog:", true),
            ("c", "catalog:", false),
            ("a", "catalog:z", false),
            ("c", "catalog:z", true),
            // No such entry: it can be any package.
            ("d", "catalog:", true),
        ] {
            let ws = format!("{catalogs}overrides:\n  '{key}': '{spec}'\n");
            let out = run(&[("package.json", "{}"), ("pnpm-workspace.yaml", &ws)]);
            let on = if want {
                vec!["pnpm-workspace.yaml"]
            } else {
                vec![]
            };
            assert_eq!(noted(&out), on, "{ws}");
            let on = if want { vec!["package.json"] } else { vec![] };
            for (at, field) in [
                ("pnpm-workspace.yaml", r#""pnpm": {"overrides": O}"#),
                (".yarnrc.yml", r#""resolutions": O"#),
                (
                    "",
                    r#""overrides": O, "catalog": {"a": "npm:b@1", "c": "1.0.0"}, "catalogs": {"z": {"a": "npm:a@1", "c": "npm:b@1"}}"#,
                ),
            ] {
                let o = format!(r#"{{"{key}": "{spec}"}}"#);
                let root = format!("{{{}}}", field.replace('O', &o));
                let mut files = vec![("package.json", root.as_str())];
                files.extend((!at.is_empty()).then_some((at, catalogs)));
                assert_eq!(noted(&run(&files)), on, "{files:?}");
            }
        }
    }

    /// `packageExtensions` changes what the packages that it names need. That
    /// is a declaration here only for a package of this repository, and it is
    /// the one that is noted then.
    #[test]
    fn an_extension_is_noted_on_the_package_that_it_changes() {
        let ext = r#"{"E": {"dependencies": {"b": "1"}}}"#;
        let member = r#"{"name": "@o/a"}"#;
        for (key, want) in [
            ("a", vec![]),
            ("@o/other@*", vec![]),
            ("@o/a", vec!["a/package.json"]),
            ("@o/a@^1", vec!["a/package.json"]),
        ] {
            let ext = ext.replace('E', key);
            let yaml = format!(
                "packages: ['*']\npackageExtensions:\n  '{key}':\n    dependencies:\n      b: '1'\n"
            );
            let top = format!(r#"{{"workspaces": ["*"], "packageExtensions": {ext}}}"#);
            let inner =
                format!(r#"{{"workspaces": ["*"], "pnpm": {{"packageExtensions": {ext}}}}}"#);
            for (at, text) in [
                ("pnpm-workspace.yaml", &yaml),
                ("package.json", &top),
                ("package.json", &inner),
            ] {
                let files = [
                    (at, text.as_str()),
                    ("a/package.json", member),
                    ("z/package.json", "{}"),
                ];
                assert_eq!(noted(&run(&files)), want, "{text}");
            }
        }
    }

    /// `workspace:other@range` is a package under another name, as `npm:` is.
    #[test]
    fn an_alias_of_a_workspace_package_is_that_package() {
        for (spec, name, internal) in [
            ("workspace:@o/other@*", "@o/other", true),
            ("workspace:plain@^1.0.0", "plain", true),
            ("workspace:gone@*", "gone", false),
            ("workspace:*", "x", true),
            ("workspace:^1.0.0", "x", true),
        ] {
            let root = r#"{"workspaces": ["*"]}"#;
            let user = format!(r#"{{"name": "u", "dependencies": {{"x": "{spec}"}}}}"#);
            let out = run(&[
                ("package.json", root),
                ("u/package.json", &user),
                (
                    "o/package.json",
                    r#"{"name": "@o/other", "version": "1.0.0"}"#,
                ),
                ("p/package.json", r#"{"name": "plain", "version": "1.0.0"}"#),
                ("x/package.json", r#"{"name": "x", "version": "1.0.0"}"#),
            ]);
            let d = &out.dependencies[0];
            assert_eq!((&*d.coordinate.name, &*d.raw_name), (name, "x"), "{spec}");
            let is = matches!(d.target, Resolution::InternalResolved { .. });
            assert_eq!(is, internal, "{spec}");
        }
        assert_eq!(workspace_alias("../a@b"), None);
        assert_eq!(workspace_alias(""), None);
    }

    /// Every form of an entry that is understood, and what each stands for.
    #[test]
    fn an_entry_is_certain_only_in_a_known_form() {
        for (spec, want) in [
            ("^1.0.0", Entry::Same),
            (">=1 <2 || 3.x", Entry::Same),
            ("next", Entry::Same),
            ("", Entry::Same),
            ("npm:^1.0.0", Entry::Same),
            ("npm:*", Entry::Same),
            ("npm:>=1 <2", Entry::Same),
            ("npm:b@^1.0.0", Entry::Package("b")),
            ("npm:b@next", Entry::Package("b")),
            ("npm:b@", Entry::Package("b")),
            ("npm:@o/b@1", Entry::Package("@o/b")),
            ("npm:@o/b", Entry::Package("@o/b")),
            ("npm:b", Entry::Word("b")),
            ("npm:b@npm:c@1", Entry::Other),
            ("npm:b@$c", Entry::Other),
            ("npm:B/b", Entry::Other),
            ("workspace:*", Entry::Same),
            ("workspace:^", Entry::Same),
            ("workspace:~", Entry::Same),
            ("workspace:^1.0.0", Entry::Same),
            ("workspace:b@*", Entry::Package("b")),
            ("workspace:@o/b@~", Entry::Package("@o/b")),
            ("workspace:../b", Entry::Other),
            ("workspace:p/b", Entry::Other),
            ("workspace:b@../c", Entry::Other),
            ("patch:b@npm%3A1.0.0#./b.patch", Entry::Package("b")),
            ("patch:@o/b@npm:^1#~/b.patch", Entry::Package("@o/b")),
            ("patch:b@1.0.0#b.patch", Entry::Package("b")),
            ("patch:b@npm:c@1#b.patch", Entry::Other),
            ("patch:b@npm%3Ac@1#b.patch", Entry::Other),
            ("patch:b#b.patch", Entry::Other),
            ("catalog:", Entry::Catalog("default")),
            ("$b", Entry::Root("b")),
            ("$", Entry::Other),
            ("-", Entry::Gone),
            ("*v", Entry::Other),
            ("link:../b", Entry::Other),
            ("file:b", Entry::Other),
            ("o/b", Entry::Other),
            ("github:o/b", Entry::Other),
            ("https://h.invalid/b.tgz", Entry::Other),
            ("jsr:@o/b@1", Entry::Other),
            ("${VERSION}", Entry::Other),
        ] {
            assert_eq!(entry_of(spec), want, "{spec}");
        }
    }

    /// The files of a workspace whose member `a` takes `x` from a catalog
    /// with the entry `spec`, for pnpm, yarn and bun.
    fn with_entry(spec: &str) -> Vec<Vec<(&'static str, String)>> {
        let user = r#"{"dependencies": {"x": "catalog:"}}"#.to_string();
        let yaml = format!("packages: ['*']\ncatalog:\n  x: '{spec}'\n");
        let bun = format!(r#"{{"workspaces": ["*"], "catalog": {{"x": "{spec}"}}}}"#);
        let other = r#"{"name": "other", "version": "1.0.0"}"#.to_string();
        let root = r#"{"workspaces": ["*"]}"#.to_string();
        let mut out = vec![
            vec![("pnpm-workspace.yaml", yaml.clone())],
            vec![("package.json", root), (".yarnrc.yml", yaml)],
            vec![("package.json", bun)],
        ];
        for files in &mut out {
            files.push(("a/package.json", user.clone()));
            files.push(("o/package.json", other.clone()));
        }
        out
    }

    fn run_owned(files: &[(&str, String)]) -> ParseOutput {
        let files: Vec<(&str, &str)> = files.iter().map(|(p, t)| (*p, t.as_str())).collect();
        run(&files)
    }

    /// An entry of a catalog in a form that names no other package for
    /// certain is noted where it is used.
    #[test]
    fn a_catalog_entry_names_its_package_or_is_noted() {
        for (spec, name, sure) in [
            ("npm:^1.0.0", "x", true),
            ("npm:>=1 <2", "x", true),
            ("workspace:other@*", "other", true),
            ("workspace:other@^1.0.0", "other", true),
            ("workspace:^", "x", true),
            ("next", "x", true),
            ("npm:@o/b", "@o/b", true),
            ("workspace:o", "x", false),
            ("link:o", "x", false),
            ("catalog:lint", "x", false),
            ("$other", "x", false),
            // A tag of `x` for yarn, a package for the others.
            ("npm:word", "word", false),
        ] {
            for files in with_entry(spec) {
                let out = run_owned(&files);
                assert_eq!(out.dependencies[0].coordinate.name, name, "{files:?}");
                let want = if sure { vec![] } else { vec!["a/package.json"] };
                assert_eq!(noted(&out), want, "{files:?}");
            }
        }
        // `workspace:other@*` is the package of the repository.
        for files in with_entry("workspace:other@*") {
            let target = &run_owned(&files).dependencies[0].target;
            let is = matches!(target, Resolution::InternalResolved { .. });
            assert!(is, "{files:?}");
        }
    }

    /// The same forms in a manifest.
    #[test]
    fn a_specifier_with_npm_or_workspace_names_its_package_or_is_noted() {
        for (spec, name, sure) in [
            ("npm:^1.0.0", "x", true),
            ("npm:b@^1.0.0", "b", true),
            ("workspace:b@*", "b", true),
            ("workspace:../o", "x", false),
            ("npm:b@npm:c@1", "x", false),
        ] {
            let user = format!(r#"{{"dependencies": {{"x": "{spec}"}}}}"#);
            let out = run(&[("package.json", &user)]);
            assert_eq!(out.dependencies[0].coordinate.name, name, "{spec}");
            let want = if sure { vec![] } else { vec!["package.json"] };
            assert_eq!(noted(&out), want, "{spec}");
        }
    }

    /// `npm:word` is a tag in yarn 2 and later, and a package elsewhere.
    #[test]
    fn a_word_after_npm_depends_on_the_package_manager() {
        let berry = "__metadata:\n  version: 8\n";
        let pnpm = "lockfileVersion: '9.0'\n";
        for (manager, lock, name, sure) in [
            ("yarn@4.1.0", None, "x", true),
            ("yarn@1.22.0", None, "word", true),
            ("pnpm@10.0.0", None, "word", true),
            ("", Some(("yarn.lock", berry)), "x", true),
            (
                "",
                Some(("yarn.lock", "# yarn lockfile v1\n")),
                "word",
                true,
            ),
            ("", Some(("pnpm-lock.yaml", pnpm)), "word", true),
            ("", None, "word", false),
        ] {
            let user = format!(
                r#"{{"packageManager": "{manager}", "dependencies": {{"x": "npm:word"}}}}"#
            );
            let mut files = vec![("package.json", user.as_str())];
            files.extend(lock);
            let out = run(&files);
            assert_eq!(out.dependencies[0].coordinate.name, name, "{files:?}");
            assert_eq!(noted(&out).is_empty(), sure, "{files:?}");
        }
    }

    /// The tools do not take the same one of two entries for a package.
    #[test]
    fn a_catalog_entry_that_is_there_twice_is_noted() {
        let user = r#"{"dependencies": {"x": "catalog:"}}"#;
        let one = r#"{"x": "npm:b@1"}"#;
        let two = r#"{"x": "npm:c@1"}"#;
        let yaml =
            |a: &str, b: &str| format!("catalog:\n  x: {a}\ncatalogs:\n  default:\n    x: {b}\n");
        let bun = |a: &str, b: &str| {
            format!(r#"{{"workspaces": {{"packages": ["a"], "catalog": {a}}}, "catalog": {b}}}"#)
        };
        let twice = r#"{"workspaces": ["a"], "catalog": {"x": "1", "x": "npm:b@1"}}"#;
        for (path, text, sure) in [
            (".yarnrc.yml", yaml("npm:b@1", "npm:c@1"), false),
            (".yarnrc.yml", yaml("npm:b@1", "npm:b@1"), true),
            ("package.json", bun(one, two), false),
            ("package.json", bun(two, one), false),
            ("package.json", bun(one, one), true),
            ("package.json", bun(one, "{}"), true),
            ("package.json", twice.to_string(), false),
            (
                ".yarnrc.yml",
                "catalog:\n  x: 1.0.0\n  x: npm:b@1\n".into(),
                false,
            ),
        ] {
            let mut files = vec![("a/package.json", user), (path, text.as_str())];
            if path != "package.json" {
                files.push(("package.json", r#"{"workspaces": ["a"]}"#));
            }
            let want = if sure { vec![] } else { vec!["a/package.json"] };
            assert_eq!(noted(&run(&files)), want, "{text}");
        }
    }

    /// Two files with a catalog are not sure while nothing says which tool
    /// is in use.
    #[test]
    fn catalogs_of_two_tools_are_sure_with_a_package_manager() {
        for (manager, of_yarn, sure) in [
            ("", "npm:c@1", false),
            ("", "npm:b@1", true),
            ("pnpm@10.0.0", "npm:c@1", true),
        ] {
            let user = format!(
                r#"{{"packageManager": "{manager}", "dependencies": {{"x": "catalog:"}}}}"#
            );
            let rc = format!("catalog:\n  x: {of_yarn}\n");
            let out = run(&[
                ("package.json", &user),
                ("pnpm-workspace.yaml", "catalog:\n  x: npm:b@1\n"),
                (".yarnrc.yml", &rc),
            ]);
            assert_eq!(noted(&out).is_empty(), sure, "{user} {rc}");
            assert_eq!(out.dependencies[0].coordinate.name, "b");
        }
    }

    /// YAML that this reader does not resolve: the entry is noted where it is
    /// used, and its neighbour is not.
    #[test]
    fn an_entry_that_yaml_can_change_is_noted() {
        for (entry, sure) in [
            ("npm:c@1", true),
            ("'npm:c@1' # npm:d@1", true),
            ("\"npm:@s\\/c@1\"", true),
            ("|-\n    npm:c@1", true),
            ("&v npm:c@1", false),
            ("*v", false),
            ("!!str npm:c@1", false),
            ("! npm:c@1", false),
            ("\"npm:\\x63@1\"", false),
            ("npm:c@\n    1", false),
            ("'>=1\n    <2'", false),
            (">-\n    npm:c@\n    1", false),
            ("{a: 1}", false),
            ("'npm:c@1' x", false),
        ] {
            let block = format!("catalog:\n  x: {entry}\n  y: npm:d@1\n");
            let mut all = vec![block];
            if !entry.contains('\n') && !entry.contains('#') {
                all.push(format!("catalog: {{x: {entry}, y: npm:d@1}}\n"));
            }
            for text in all {
                for (path, extra) in [("pnpm-workspace.yaml", ""), (".yarnrc.yml", "")] {
                    let text = format!("{text}{extra}");
                    let used = |name: &str| {
                        let user = format!(r#"{{"dependencies": {{"{name}": "catalog:"}}}}"#);
                        let out = run(&[("package.json", &user), (path, &text)]);
                        let here = noted(&out).contains(&"package.json");
                        (out.dependencies[0].coordinate.name.clone(), here)
                    };
                    assert_eq!(used("x").1, !sure, "{path} {text}");
                    if !entry.ends_with(" x") {
                        assert_eq!(used("y"), ("d".into(), false), "{path} {text}");
                    }
                    let over = text.replace("catalog:", "overrides:");
                    if path == "pnpm-workspace.yaml" && !sure {
                        let out = run(&[("package.json", "{}"), (path, &over)]);
                        assert!(!noted(&out).is_empty(), "{over}");
                    }
                }
            }
        }
    }

    /// An override in a form that is not known to keep the package is noted.
    #[test]
    fn an_override_keeps_its_package_or_is_noted() {
        let deps = r#""dependencies": {"z": "^1", "zz": "npm:c@1", "own": "npm:a@1", "cat": "catalog:"}, "devDependencies": {"z": "npm:c@1", "one": "^2"}"#;
        for (key, spec, kept) in [
            ("a", r#""1.0.0""#, true),
            ("a", r#""npm:^1""#, true),
            ("a", r#""npm:a@^1""#, true),
            ("a", r#""workspace:*""#, true),
            ("a", r#""-""#, true),
            ("a", r#""$one""#, true),
            ("a", r#""$own""#, true),
            ("a", r#""$zz""#, false),
            // One of its two declarations is an alias.
            ("a", r#""$z""#, false),
            ("a", r#""$gone""#, false),
            ("a", r#""$cat""#, false),
            ("a", r#""workspace:b@*""#, false),
            ("a", r#""link:../a""#, false),
            ("a", r#""o/a""#, false),
            ("a", "1", false),
            ("a", r#"{".": "npm:a@1", "b": "1"}"#, true),
            ("a", r#"{"b": "npm:a@1"}"#, false),
            // The key says which package it was.
            ("a@>1", r#""npm:a@2""#, true),
            ("a@>1", r#""npm:b@2""#, false),
            ("a@>=1 <2", r#""npm:a@2""#, true),
            ("a@<1 || >2", r#""npm:a@2""#, true),
            ("p@1>a@>=1", r#""npm:a@2""#, true),
            ("p>@o/a", r#""npm:@o/a@2""#, true),
            ("p>@o/a", r#""npm:a@2""#, false),
            ("**/a", r#""npm:a@2""#, true),
            ("", r#""1""#, false),
            ("a b", r#""1""#, false),
        ] {
            let o = format!(r#"{{"{key}": {spec}}}"#);
            for (field, json) in [
                ("overrides", o.clone()),
                ("resolutions", o.clone()),
                ("pnpm", format!(r#"{{"overrides": {o}}}"#)),
            ] {
                let text = format!(r#"{{{deps}, "catalog": {{"cat": "1"}}, "{field}": {json}}}"#);
                let elsewhere = |out: &ParseOutput| {
                    let mut all = out.diagnostics.iter();
                    all.any(|d| d.message == not_in_full::ELSEWHERE)
                };
                assert_eq!(!elsewhere(&run(&[("package.json", &text)])), kept, "{text}");
                let of_root = format!(r#"{{{deps}, "catalog": {{"cat": "1"}}}}"#);
                let yaml = format!("overrides:\n  '{key}': {spec}\n");
                if spec.starts_with('"') {
                    let files = [("package.json", &*of_root), ("pnpm-workspace.yaml", &*yaml)];
                    assert_eq!(!elsewhere(&run(&files)), kept, "{yaml}");
                }
            }
        }
    }

    /// The extensions of yarn are in its `.yarnrc.yml`, also for the packages
    /// of the repository. One that adds nothing is not noted, and one whose
    /// package is not known is noted itself.
    #[test]
    fn an_extension_adds_to_a_package_of_the_repository() {
        for (key, body, want) in [
            ("m@*", "dependencies: {b: '1'}", "a/package.json"),
            ("m@*", "dependencies: *more", "a/package.json"),
            ("m@*", "peerDependencies: {b: '1'}", "a/package.json"),
            ("m@*", "dependencies: {}", ""),
            ("m@*", "dependencies:", ""),
            ("m@*", "peerDependenciesMeta: {b: {optional: true}}", ""),
            ("m@*", "<<: *more", "a/package.json"),
            ("gone@*", "dependencies: {b: '1'}", ""),
            ("a b", "dependencies: {b: '1'}", "FILE"),
        ] {
            let yaml = format!("packageExtensions:\n  '{key}':\n    {body}\n");
            for at in [".yarnrc.yml", "pnpm-workspace.yaml"] {
                let out = run(&[
                    ("package.json", r#"{"workspaces": ["a"]}"#),
                    ("a/package.json", r#"{"name": "m"}"#),
                    (at, &yaml),
                ]);
                let want = match want {
                    "" => vec![],
                    "FILE" => vec![at],
                    w => vec![w],
                };
                assert_eq!(noted(&out), want, "{at} {yaml}");
            }
        }
        for (body, want) in [
            (r#"{}"#, false),
            (r#"{"dependencies": {}}"#, false),
            (r#"{"dependencies": null}"#, false),
            (r#"{"dependencies": {"b": "1"}}"#, true),
        ] {
            let root = format!(
                r#"{{"workspaces": ["a"], "pnpm": {{"packageExtensions": {{"m": {body}}}}}}}"#
            );
            let out = run(&[
                ("package.json", &root),
                ("a/package.json", r#"{"name": "m"}"#),
            ]);
            assert_eq!(noted(&out).contains(&"a/package.json"), want, "{root}");
        }
    }

    /// A catalog from another file is noted by the `catalog:` that needs it.
    #[test]
    fn an_included_catalog_is_noted_where_it_is_missing() {
        let user = r#"{"dependencies": {"x": "catalog:"}}"#;
        for (sections, entry, want) in [
            ("[catalog]", "x: ^1", vec![]),
            ("[catalogs.lint, catalog]", "x: ^1", vec![]),
            ("[catalog]", "y: ^1", vec!["package.json"]),
            ("[catalog, overrides]", "x: ^1", vec!["pnpm-workspace.yaml"]),
            ("'*'", "x: ^1", vec!["pnpm-workspace.yaml"]),
        ] {
            for source in ["./more.yaml", "'@o/p'"] {
                let ws = format!("catalog:\n  {entry}\ninclude:\n  {source}: {sections}\n");
                let out = run(&[("package.json", user), ("pnpm-workspace.yaml", &ws)]);
                assert_eq!(noted(&out), want, "{ws}");
            }
        }
    }

    /// A catalog that is empty has no entry, and a file that cannot be parsed
    /// is noted.
    #[test]
    fn an_empty_or_broken_catalog_is_noted() {
        let user = r#"{"dependencies": {"x": "catalog:"}}"#;
        for (at, text, want) in [
            (".yarnrc.yml", "catalog: {}\n", vec!["package.json"]),
            (".yarnrc.yml", "catalog:\n", vec!["package.json"]),
            ("pnpm-workspace.yaml", "catalog: {}\n", vec!["package.json"]),
            // The rest is read: `x` has its entry.
            (
                ".yarnrc.yml",
                "catalog:\n  x: ^1\n  what is this\n",
                vec![".yarnrc.yml"],
            ),
        ] {
            let out = run(&[("package.json", user), (at, text)]);
            assert_eq!(noted(&out), want, "{text}");
        }
    }

    /// An override by a folder is the package that is there.
    #[test]
    fn an_override_by_a_folder_is_the_package_in_it() {
        for (spec, kept) in [
            ("link:p/a", true),
            ("file:./p/a", true),
            ("portal:p/a", true),
            ("workspace:p/a", true),
            ("link:p/b", false),
            ("link:p/gone", false),
            ("link:p/unnamed", false),
            ("file:p/a.tgz", false),
            ("p/a", false),
        ] {
            let root = format!(r#"{{"resolutions": {{"a": "{spec}"}}}}"#);
            let out = run(&[
                ("package.json", &root),
                ("p/a/package.json", r#"{"name": "a"}"#),
                ("p/b/package.json", r#"{"name": "b"}"#),
                ("p/unnamed/package.json", "{}"),
            ]);
            assert_eq!(noted(&out).is_empty(), kept, "{spec}");
        }
    }

    /// Only yarn knows `patch:`: for pnpm it is a path.
    #[test]
    fn a_patched_package_is_itself_for_yarn() {
        for (manager, spec, kept) in [
            ("yarn@4.1.0", "patch:a@npm%3A1.0.0#./a.patch", true),
            ("yarn@4.1.0", "patch:b@npm%3A1.0.0#./a.patch", false),
            ("pnpm@10.0.0", "patch:a@npm%3A1.0.0#./a.patch", false),
        ] {
            let root =
                format!(r#"{{"packageManager": "{manager}", "resolutions": {{"a": "{spec}"}}}}"#);
            let out = run(&[("package.json", &root)]);
            assert_eq!(noted(&out).is_empty(), kept, "{root}");
        }
    }
}
