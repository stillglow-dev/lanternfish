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
//!   `pnpm-workspace.yaml`.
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
use crate::model::{
    BuildSystem, Confidence, Constraint, Coordinate, DepSource, Dependency, DiagCode, Diagnostic,
    Ecosystem, Module, ModuleIdx, ModuleRole, Publication, Resolution, Scope, Severity,
    canonical_git_url,
};
use crate::parser::{
    EcosystemParser, FileKind, FileRequest, ParseInput, ParseOutput, ParserGroup, SourceFile,
    basename, classify_role, detect_by_basename, dirname,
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
            "package.json" | "pnpm-workspace.yaml" => Some(FileKind::Manifest),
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
}

/// One parsed `pnpm-workspace.yaml`.
#[derive(Debug, Clone, Default)]
struct PnpmWorkspace {
    file: usize,
    globs: Vec<String>,
    /// catalog name (`default` for `catalog:`) → package → (range, line).
    catalogs: HashMap<String, HashMap<String, (String, u32)>>,
}

/// A locked entry: version (if any), whether it is a workspace link, line.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Locked {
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
    },
    /// pnpm-lock: (importer, section, name) → entry, across every document.
    Pnpm {
        file: usize,
        importers: HashMap<(String, String, String), Locked>,
    },
    /// yarn.lock: descriptor (`name@range`) → entry.
    Yarn {
        file: usize,
        descriptors: HashMap<String, Locked>,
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

        self.link(&pkgs, &workspaces, &locks, globs::MAX_STEPS);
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
        Some(Pkg {
            overrides,
            bundles,
            workspaces_unclear,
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
        let docs = self.read_yaml(i, text, Some(&["packages", "catalog", "catalogs"]));
        let mut ws = PnpmWorkspace {
            file: i,
            ..PnpmWorkspace::default()
        };
        for doc in &docs {
            if let Some(p) = doc.get("packages") {
                ws.globs.extend(
                    p.items()
                        .iter()
                        .filter_map(|n| n.as_str())
                        .map(str::to_string),
                );
            }
            if let Some(c) = doc.get("catalog") {
                ws.catalogs
                    .entry("default".into())
                    .or_default()
                    .extend(catalog_entries(c));
            }
            if let Some(cs) = doc.get("catalogs") {
                for (name, c) in cs.entries() {
                    ws.catalogs
                        .entry(name.clone())
                        .or_default()
                        .extend(catalog_entries(c));
                }
            }
        }
        ws
    }

    fn read_npm_lock(&mut self, i: usize, shrinkwrap: bool, text: &str) -> Option<Lock> {
        let (v, lines) = self.read_json(i, text)?;
        let mut packages = HashMap::new();
        if let Some(Value::Object(m)) = v.get("packages") {
            for (key, entry) in m {
                packages.insert(
                    key.clone(),
                    Locked {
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
                    v1.insert(
                        name.clone(),
                        Locked {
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
        Lock::Pnpm { file: i, importers }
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
        }
    }

    // -----------------------------------------------------------------------
    // Linking: modules, workspaces, publications, dependencies, locks
    // -----------------------------------------------------------------------

    fn link(
        &mut self,
        pkgs: &[Pkg],
        workspaces: &BTreeMap<String, PnpmWorkspace>,
        locks: &BTreeMap<String, Vec<Lock>>,
        steps: usize,
    ) {
        let by_dir: HashMap<&str, usize> = pkgs
            .iter()
            .enumerate()
            .map(|(i, p)| (p.dir.as_str(), i))
            .collect();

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
            .map(|(_, f)| dirname(&f.path))
            .chain(not_given.map(|p| dirname(p)))
            .collect();
        let mut searched = Workspaces::new(pkgs, workspaces, &unread, steps);
        let found: Vec<Workspace<'_>> = pkgs.iter().map(|p| searched.of(&p.dir)).collect();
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

        // Publications and dependencies.
        let mut used_locks: HashSet<usize> = HashSet::new();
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
                used_locks.insert(l.file());
            }
            let catalogs = workspaces.get(root_dir);

            for d in &p.deps {
                let (coord_name, target, constraint, catalog) =
                    self.classify(p, i, d, &by_name, &by_dir, &siblings, catalogs);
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
                if let Some((ws_file, range, line)) = catalog {
                    if self.admit(ws_file) {
                        if let Some(src) = self.src(ws_file) {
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
                                provenance: src.at(Some(line)),
                            });
                        }
                    }
                }
                if matches!(target, Resolution::InternalResolved { .. }) {
                    continue;
                }
                let Some((lock_dir, l)) = lock else { continue };
                let Some(locked) = lookup_lock(l, lock_dir, &p.dir, d) else {
                    continue;
                };
                if locked.link {
                    continue;
                }
                let Some(version) = locked.version.clone() else {
                    continue;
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
        }

        // Lockfiles no package.json claims (e.g. Kotlin/JS `kotlin-js-store`).
        for ls in locks.values() {
            for l in ls {
                if !used_locks.contains(&l.file()) {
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
        self.join_locks(pkgs, &ws_root, &searched, &found);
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
    fn join_locks(
        &mut self,
        pkgs: &[Pkg],
        ws_root: &[&str],
        searched: &Workspaces<'_>,
        found: &[Workspace<'_>],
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
            npm_join::Package {
                dir: dir.to_string(),
                name: p.name.as_deref(),
                version: p.version.as_deref(),
                in_full,
                bundles: p.bundles,
                declared: p.deps.iter().map(|d| declared(p, d)).collect(),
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
                    let mut members_known = !doubted.contains(dir);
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

    /// Coordinate name, resolution, declared constraint and (for `catalog:`)
    /// the catalog entry `(pnpm-workspace file, range, line)` of one
    /// declaration.
    #[allow(clippy::too_many_arguments)]
    fn classify(
        &mut self,
        p: &Pkg,
        i: usize,
        d: &Decl,
        by_name: &HashMap<String, Vec<usize>>,
        by_dir: &HashMap<&str, usize>,
        siblings: &dyn Fn(&str) -> Option<usize>,
        ws: Option<&PnpmWorkspace>,
    ) -> (String, Resolution, Constraint, Option<(usize, String, u32)>) {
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
                // `workspace:other@range` aliases are rare; take the key.
                let target = norm(&d.raw_name);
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
                (d.raw_name.clone(), res, constraint(false), None)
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
                (d.raw_name.clone(), res, constraint(false), None)
            }
            Spec::Git(url) => (
                d.raw_name.clone(),
                Resolution::Unresolved {
                    reason: format!("git dependency: {url}"),
                },
                constraint(false),
                None,
            ),
            Spec::Url(url) => (
                d.raw_name.clone(),
                Resolution::Unresolved {
                    reason: format!("tarball URL dependency: {url}"),
                },
                constraint(false),
                None,
            ),
            Spec::Other(proto) => (
                d.raw_name.clone(),
                Resolution::Unresolved {
                    reason: format!("unsupported {proto} specifier"),
                },
                constraint(false),
                None,
            ),
            Spec::Alias(target, _range) => {
                // `raw` keeps the whole `npm:target@range` text, which the
                // range grammar does not accept; the locked row has the version.
                let res = siblings(&norm(target)).map_or(Resolution::Pending, internal);
                (target.to_string(), res, constraint(false), None)
            }
            Spec::Catalog(name) => {
                let res = siblings(&norm(&d.raw_name)).map_or(Resolution::Pending, internal);
                let entry = ws.and_then(|w| {
                    w.catalogs
                        .get(name)
                        .and_then(|c| c.get(&d.raw_name))
                        .map(|(r, l)| (w.file, r.clone(), *l))
                });
                if entry.is_none() {
                    self.diag(
                        p.file,
                        d.line,
                        Severity::Warn,
                        DiagCode::UnknownCatalogAlias,
                        format!("{}: catalog {name:?} has no entry for it", d.raw_name),
                    );
                }
                (d.raw_name.clone(), res, constraint(false), entry)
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
                (d.raw_name.clone(), res, constraint(parsed), None)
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

fn string_items(a: &[Value]) -> Vec<String> {
    a.iter()
        .filter_map(Value::as_str)
        .map(str::to_string)
        .collect()
}

fn catalog_entries(c: &yaml::Node) -> Vec<(String, (String, u32))> {
    c.entries()
        .iter()
        .filter_map(|(k, v)| Some((k.clone(), (v.as_str()?.to_string(), v.line))))
        .collect()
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
    if let Some(pm) = pm {
        for (prefix, bs) in [
            ("pnpm@", BuildSystem::Pnpm),
            ("yarn@", BuildSystem::Yarn),
            ("bun@", BuildSystem::Bun),
            ("npm@", BuildSystem::Npm),
        ] {
            if pm.starts_with(prefix) {
                return bs;
            }
        }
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
fn lookup_lock<'l>(lock: &'l Lock, lock_dir: &str, dir: &str, d: &Decl) -> Option<&'l Locked> {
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
            let spec = d.spec.trim();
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
    /// `npm:<target>@<range>`.
    Alias(&'a str, &'a str),
    /// `file:`, `link:`, `portal:` or a bare relative path: (prefix, path).
    Path(&'static str, &'a str),
    /// A git URL or hosted shorthand, canonicalized.
    Git(String),
    /// An http(s) tarball URL.
    Url(&'a str),
    /// Some other protocol (`exec:`, `patch:`, `jsr:`, ...).
    Other(&'a str),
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
        // `@scope/name@range` or `name@range`; the range may be absent.
        let at = r.get(1..).and_then(|t| t.find('@')).map(|i| i + 1);
        return match at {
            Some(at) => Spec::Alias(r.get(..at).unwrap_or(r), r.get(at + 1..).unwrap_or("")),
            None => Spec::Alias(r, ""),
        };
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

        fn skip_children(&mut self, indent: usize) {
            while self.lines.get(self.pos).is_some_and(|l| l.indent > indent) {
                self.pos += 1;
            }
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
                    items.push(Node {
                        line: l.no,
                        value: inline(rest, self.max_nesting),
                    });
                    self.skip_children(indent);
                }
            }
            Node {
                line,
                value: Value::Seq(items),
            }
        }

        fn map(&mut self, indent: usize, depth: usize) -> Node {
            let line = self.lines.get(self.pos).map_or(0, |l| l.no);
            let mut entries = Vec::new();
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
                    while self.lines.get(self.pos).is_some_and(|n| {
                        n.indent > indent || (n.indent == indent && is_seq_item(&n.text))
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
                        value: Value::Str(text.join("\n")),
                    }
                } else {
                    let v = inline(&rest, self.max_nesting);
                    self.skip_children(indent);
                    Node {
                        line: l.no,
                        value: v,
                    }
                };
                // Cite the key's line, not its first child's.
                let value = Node {
                    line: l.no,
                    value: value.value,
                };
                entries.push((key, value));
            }
            Node {
                line,
                value: Value::Map(entries),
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

    /// An inline value: flow collection, quoted or plain scalar.
    fn inline(t: &str, max_nesting: usize) -> Value {
        let t = t.trim();
        if t.starts_with('[') || t.starts_with('{') {
            let mut f = Flow {
                b: t.as_bytes(),
                s: t,
                i: 0,
                max: max_nesting,
            };
            if let Some(v) = f.value(0) {
                f.ws();
                if f.i == t.len() {
                    return v;
                }
            }
            return Value::Str(t.to_string());
        }
        if t.starts_with('"') || t.starts_with('\'') {
            if let Some((v, _)) = quoted(t) {
                return Value::Str(v);
            }
        }
        match t {
            "" | "~" | "null" => Value::Null,
            _ => Value::Str(t.to_string()),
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

        fn value(&mut self, depth: usize) -> Option<Value> {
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
                            return Some(Value::Seq(items));
                        }
                        let v = self.value(depth + 1)?;
                        items.push(Node { line: 0, value: v });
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
                    loop {
                        self.ws();
                        if self.b.get(self.i) == Some(&b'}') {
                            self.i += 1;
                            return Some(Value::Map(entries));
                        }
                        let k = match self.scalar(true)? {
                            Value::Str(s) => s,
                            _ => String::new(),
                        };
                        self.ws();
                        let v = if self.b.get(self.i) == Some(&b':') {
                            self.i += 1;
                            self.value(depth + 1)?
                        } else {
                            Value::Null
                        };
                        entries.push((k, Node { line: 0, value: v }));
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

        fn scalar(&mut self, key: bool) -> Option<Value> {
            self.ws();
            let rest = self.s.get(self.i..)?;
            if rest.starts_with('"') || rest.starts_with('\'') {
                let (v, used) = quoted(rest)?;
                self.i += used;
                return Some(Value::Str(v));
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
                "" | "~" | "null" => Value::Null,
                _ => Value::Str(t.to_string()),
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
        assert_eq!(
            classify_spec("npm:@scope/x@^1"),
            Spec::Alias("@scope/x", "^1")
        );
        assert_eq!(classify_spec("npm:x@2"), Spec::Alias("x", "2"));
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
}
