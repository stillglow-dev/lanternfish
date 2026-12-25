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
use crate::facts::locks::npm::config::{Engines, Npm, Npmrc};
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
use crate::work::Budget;

mod rush;
pub(crate) use rush::is_file as is_rush_file;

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
        let mut found = detect_by_basename(paths, |b| match b {
            "package.json" | "pnpm-workspace.yaml" | ".yarnrc.yml" => Some(FileKind::Manifest),
            // Only looked at for whether pnpm runs hooks, and for what npm may
            // fetch.
            ".npmrc" => Some(FileKind::Manifest),
            b if PNPMFILES.contains(&b) => Some(FileKind::Manifest),
            "package-lock.json" | "npm-shrinkwrap.json" | "pnpm-lock.yaml" | "yarn.lock" => {
                Some(FileKind::Lockfile)
            }
            // Only looked at for which tool is in use.
            b if BUN_LOCKS.contains(&b) => Some(FileKind::Lockfile),
            _ => None,
        });
        // A bundle, so of the size of a lockfile.
        let plugins = paths.iter().filter(|p| is_yarn_plugin(p));
        found.extend(plugins.map(|p| FileRequest {
            path: (*p).to_string(),
            kind: FileKind::Lockfile,
        }));
        // The hooks among them are asked for above when pnpm has the name too.
        let rush = paths.iter().filter(|p| is_rush_file(p));
        let rush = rush.filter(|p| !PNPMFILES.contains(&basename(p)));
        found.extend(rush.map(|p| FileRequest {
            path: (*p).to_string(),
            kind: FileKind::Manifest,
        }));
        found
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

/// The files with the hooks of pnpm, which can change every dependency.
pub(crate) const PNPMFILES: [&str; 3] = [".pnpmfile.cjs", ".pnpmfile.mjs", "pnpmfile.js"];

/// The files with which npm 12 changes what packages ask for. It looks for
/// them beside the `package.json` of the project. Not read: that one is there
/// is enough.
pub(crate) const NPM_EXTENSIONS: [&str; 2] = [".npm-extension.cjs", ".npm-extension.mjs"];

/// A file for which npm builds a package that has no script for that. No parser
/// asks for it either.
pub(crate) const BINDING_GYP: &str = "binding.gyp";

/// Whether the file at `path` changes what other packages are: one that is
/// there and not read leaves them in doubt.
pub(crate) fn decides(path: &str) -> bool {
    let name = basename(path);
    matches!(
        name,
        "package.json" | "pnpm-workspace.yaml" | ".npmrc" | BINDING_GYP
    ) || NPM_EXTENSIONS.contains(&name)
        || PNPMFILES.contains(&name)
        || is_rush_file(path)
}

/// The lockfiles of bun, whose content is not read.
const BUN_LOCKS: [&str; 2] = ["bun.lock", "bun.lockb"];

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
    /// The tools that `devEngines.packageManager` allows, each once; `None` for
    /// one that is not known.
    dev_engines: Vec<Option<BuildSystem>>,
    /// `workspaces` globs, if the field is present.
    workspaces: Option<Vec<String>>,
    /// Whether `workspaces` has something that is no glob.
    workspaces_unclear: bool,
    /// The names that `peerDependenciesMeta` marks as optional.
    optional_peers: HashSet<String>,
    overrides: Vec<npm_join::Override>,
    /// Whether it names packages that it brings along.
    bundles: bool,
    /// Whether it has `packageExtensions`, also empty ones.
    extends_packages: bool,
    /// Whether its `patchedDependencies` name something.
    patches: bool,
    /// Whether it has a script that npm runs where it installs it from its
    /// folder.
    has_scripts: bool,
    /// Whether npm builds it if it has a [`BINDING_GYP`]. It does not beside a
    /// script for `preinstall` or `install`, but that counts by itself.
    builds_gyp: bool,
    /// What it says of the versions of npm.
    npm: Engines,
    deps: Vec<Decl>,
    /// A key of a section, or a section, is there twice. The last one counts,
    /// but not for bun.
    twice: bool,
    /// `pnpm.configDependencies`.
    config: Vec<ConfigDep>,
    /// What it changes for the whole workspace. Only that of a root counts.
    changes: Changes,
    /// Its catalogs, as bun reads them.
    catalogs: Catalogs,
    /// The line of `extends`: a yarn profile adds dependencies.
    extends: Option<Option<u32>>,
    /// The line of a runtime that pnpm installs as a dependency.
    runtime: Option<Option<u32>>,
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
    /// The first number of its version in the `packageManager` field.
    major: Option<u32>,
    /// All three numbers of that version.
    release: Option<(u32, u32, u32)>,
    /// It is a version before a release (`11.0.0-rc.1`).
    pre: bool,
}

impl Manager {
    /// Whether it is `of` for certain: the root names it, or has the files of
    /// no other one.
    fn is(&self, of: BuildSystem) -> bool {
        self.of == of && self.word != Word::Unknown
    }

    /// Whether it can be bun, which takes the first of two entries for one key
    /// and reads the catalogs of a `package.json`.
    fn may_be_bun(&self) -> bool {
        self.of == BuildSystem::Bun || self.word == Word::Unknown
    }

    /// Whether it is known to compare the name of a package with the one that
    /// is asked for before it uses it for a second key. npm, yarn 1 and bun
    /// look only at the key and the version.
    fn compares_names(&self) -> bool {
        self.is(BuildSystem::Pnpm) || (self.is(BuildSystem::Yarn) && self.word == Word::Tag)
    }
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

/// Where an override is written: the tools read different places.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
enum Field {
    /// `overrides` of a `package.json`: npm and bun.
    Overrides,
    /// `resolutions` of a `package.json`: yarn, pnpm up to version 10 and bun.
    Resolutions,
    /// `pnpm.overrides` of a `package.json`: pnpm up to version 10.
    PnpmOld,
    /// `overrides` of a `pnpm-workspace.yaml`.
    PnpmFile,
}

impl Field {
    const ALL: [Field; 4] = [
        Field::Overrides,
        Field::Resolutions,
        Field::PnpmOld,
        Field::PnpmFile,
    ];
}

/// An entry of an override for a package by the name that manifests use.
#[derive(Debug, Clone)]
struct Direct {
    of: Field,
    /// `None` when it is not a literal text.
    spec: Option<String>,
    /// The key is the name alone: no range, no parent.
    plain: bool,
}

/// The entries of one place for one name. A few are kept: with more, the
/// package is not certain.
#[derive(Debug, Clone, Default)]
struct Few {
    first: Vec<Direct>,
    more: bool,
}

impl Few {
    fn add(&mut self, new: Direct) {
        if self.first.len() < 4 {
            self.first.push(new);
        } else {
            self.more = true;
        }
    }
}

/// For which packages an entry counts.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Under<'k> {
    /// For all of them.
    All,
    /// For the dependencies of this package.
    Package(&'k str),
    /// Not known.
    Open,
}

/// What a root changes for the packages of its workspace.
#[derive(Debug, Clone, Default)]
struct Changes {
    overrides: Vec<Override>,
    /// `pnpm.overrides` or `resolutions` of a `package.json` has an entry.
    of_manifest: bool,
    /// The same by the name that the key ends with, for every package.
    direct: HashMap<(Field, String), Few>,
    /// The same for the dependencies of one package, which goes first.
    below: HashMap<(Field, String, String), Few>,
    /// The entries of `below` for one name.
    nested: HashMap<(Field, String), Few>,
    /// The packages that get another dependency by `packageExtensions`.
    extended: Vec<String>,
    /// The line of an extension whose package is not known.
    unread: Option<Option<u32>>,
}

impl Changes {
    /// `under`: the entry is inside of the one of this package. `top`: it is
    /// inside of none.
    fn add_override(&mut self, of: Field, new: Override, under: Under<'_>, top: bool) {
        crate::work::step(1);
        let (key, spec, _) = &new;
        if let Some(name) = override_key(key) {
            let under = match override_parent(key) {
                Under::All => under,
                parent => parent,
            };
            let direct = Direct {
                of,
                spec: spec.clone(),
                plain: top && name == key,
            };
            match under {
                Under::Package(parent) => {
                    let parent = Coordinate::new(Ecosystem::Npm, parent).name;
                    let all = self.nested.entry((of, name.to_string()));
                    all.or_default().add(direct.clone());
                    let key = (of, parent, name.to_string());
                    self.below.entry(key).or_default().add(direct);
                }
                Under::All | Under::Open => {
                    let key = (of, name.to_string());
                    self.direct.entry(key).or_default().add(direct);
                }
            }
        }
        self.overrides.push(new);
    }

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
    /// It names a file with hooks.
    hooks: bool,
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
        /// What each folder of the workspace asked for when it was written:
        /// `(folder, key)`.
        asked: HashMap<(String, String), String>,
        /// Not one of the lockfile versions read here (1 to 3).
        unknown: bool,
    },
    /// pnpm-lock: (importer, section, name) → entry, across every document.
    Pnpm {
        file: usize,
        importers: HashMap<(String, String, String), Locked>,
        /// The folders of the workspace that it has.
        folders: HashSet<String>,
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

    /// Whether it has the folder `dir` of the workspace at `at`, as far as
    /// it says.
    fn has_folder(&self, at: &str, dir: &str) -> bool {
        let rel = dir.strip_prefix(at).unwrap_or(dir).trim_start_matches('/');
        match self {
            Lock::Npm { packages, .. } => packages.contains_key(rel),
            Lock::Pnpm { folders, .. } => folders.contains(rel),
            Lock::Yarn { .. } => false,
        }
    }

    /// npm: the name of the package that it has for `d`, declared as `spec`
    /// in `dir`, if it was written for that specifier.
    fn taken<'l>(
        &'l self,
        at: &str,
        dir: &str,
        d: &'l Decl,
        spec: &str,
        work: &Budget,
    ) -> Option<&'l str> {
        let Lock::Npm { asked, .. } = self else {
            return None;
        };
        let rel = dir.strip_prefix(at).unwrap_or(dir).trim_start_matches('/');
        let written = asked.get(&(rel.to_string(), d.raw_name.clone()))?;
        let found = lookup_lock(self, at, dir, d, spec, work)?;
        (written == spec).then(|| found.name.as_deref().unwrap_or(&d.raw_name))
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
    /// For what is compared for each package with what is above it.
    work: std::rc::Rc<Budget>,
}

/// The steps of [`Limits::max_steps`] that one here counts as: it is a pattern
/// that is compared, or a name that is looked up.
const STEP: usize = 5;
/// Most workspaces that one package can be a member of.
const MAX_ROOTS: usize = 16;

impl<'a> Extractor<'a> {
    fn new(input: &'a ParseInput<'a>) -> Self {
        Extractor {
            input,
            out: ParseOutput::default(),
            facts: HashMap::new(),
            capped: HashSet::new(),
            work: std::rc::Rc::new(Budget::new(input.limits.max_steps / STEP)),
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
        // The folders with a file or a setting for hooks of pnpm.
        let mut hooks: HashSet<String> = HashSet::new();
        // Those with a lockfile of bun.
        let mut bun: HashSet<String> = HashSet::new();

        let files: &'a [SourceFile] = self.input.files;
        let plugins = files.iter().filter(|f| is_yarn_plugin(&f.path));
        let harmless: HashSet<&str> = plugins
            .filter(|f| leaves_dependencies(&f.bytes))
            .map(|f| f.path.as_str())
            .collect();
        for (i, f) in files.iter().enumerate() {
            if is_yarn_plugin(&f.path) {
                continue;
            }
            if BUN_LOCKS.contains(&basename(&f.path)) {
                bun.insert(dirname(&f.path).to_string());
                continue;
            }
            if PNPMFILES.contains(&basename(&f.path)) {
                hooks.insert(dirname(&f.path).to_string());
                continue;
            }
            // Read below, as they allow comments.
            if is_rush_file(&f.path) {
                continue;
            }
            let dir = dirname(&f.path).to_string();
            let Some(text) = self.text_of(i, f) else {
                if is_npmrc(&f.path) {
                    hooks.insert(dir);
                }
                continue;
            };
            match basename(&f.path) {
                "package.json" => {
                    if let Some(p) = self.read_package_json(i, dir, text) {
                        if p.config.iter().any(|(name, ..)| is_plugin(name)) {
                            hooks.insert(p.dir.clone());
                        }
                        pkgs.push(p);
                    }
                }
                "pnpm-workspace.yaml" => {
                    let ws = self.read_pnpm_workspace(i, text);
                    if ws.hooks || ws.config.iter().any(|(name, ..)| is_plugin(name)) {
                        hooks.insert(dir.clone());
                    }
                    workspaces.insert(dir, ws);
                }
                ".yarnrc.yml" => {
                    let rc = self.read_yarnrc(i, text, &harmless);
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
                ".npmrc" if names_a_pnpmfile(text) => {
                    hooks.insert(dir);
                }
                _ => {}
            }
        }

        // A `.npmrc` that is there and not read can name such a file.
        let unread = self.input.unread.iter();
        let unread = unread.filter(|p| PNPMFILES.contains(&basename(p)) || is_npmrc(p));
        hooks.extend(unread.map(|p| dirname(p).to_string()));
        let rush = self.read_rush();
        self.link(&pkgs, &workspaces, &yarnrcs, &locks, &hooks, &bun, &rush);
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
        // Each of them once: the list can be long, and many packages can have
        // the same root.
        let mut tools: Vec<Option<BuildSystem>> = Vec::new();
        for name in dev_engines.iter().filter_map(|t| t.get("name")?.as_str()) {
            crate::work::step(1);
            let is_name = !name.contains('@');
            let tool = manager_named(&format!("{name}@")).filter(|_| is_name);
            if !tools.contains(&tool) {
                tools.push(tool);
            }
        }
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
        let patches = match v.get("patchedDependencies") {
            None | Some(Value::Null | Value::Bool(_) | Value::Number(_)) => false,
            Some(Value::String(s)) => !s.is_empty(),
            Some(Value::Array(all)) => !all.is_empty(),
            Some(Value::Object(all)) => !all.is_empty(),
        };
        let runs = |name: &str| {
            let script = v.get("scripts").and_then(|s| s.get(name));
            script.is_some_and(|s| !matches!(s, Value::Null) && s.as_str() != Some(""))
        };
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
        for (o, top, second, of) in [
            (v.get("overrides"), "overrides", None, Field::Overrides),
            (
                v.get("resolutions"),
                "resolutions",
                None,
                Field::Resolutions,
            ),
            (
                inner("overrides"),
                "pnpm",
                Some("overrides"),
                Field::PnpmOld,
            ),
        ] {
            let line = lines.get(top, second);
            for (k, v) in o.and_then(Value::as_object).into_iter().flatten() {
                changes.of_manifest |= of != Field::Overrides;
                let top = v.is_string();
                each_override(Under::All, k, v, &mut |under, k, spec| {
                    let new = (k.to_string(), spec.map(str::to_string), line);
                    changes.add_override(of, new, under, top);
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
        let runtime = ["devEngines", "engines"].into_iter().find(|k| {
            let all = v.get(k).and_then(|e| e.get("runtime"));
            let list = all.and_then(Value::as_array).map(Vec::as_slice);
            let list = list.or_else(|| all.map(std::slice::from_ref));
            let mut list = list.unwrap_or_default().iter();
            list.any(|r| r.get("onFail").and_then(Value::as_str) == Some("download"))
        });
        let runtime = runtime.map(|k| lines.get(k, Some("runtime")));
        Some(Pkg {
            overrides,
            bundles,
            extends_packages: v.get("packageExtensions").is_some(),
            patches,
            has_scripts: ["preinstall", "install", "postinstall", "prepare"]
                .iter()
                .any(|name| runs(name)),
            builds_gyp: v.get("gypfile") != Some(&Value::Bool(false)),
            npm: Engines::of(&v),
            workspaces_unclear,
            config,
            changes,
            runtime,
            catalogs: bun_catalogs(&v, text),
            extends,
            file: i,
            dir,
            name_line: name.as_ref().and_then(|_| lines.get("name", None)),
            name,
            version: str_field("version"),
            private,
            package_manager: str_field("packageManager"),
            dev_engines: tools,
            workspaces,
            optional_peers,
            deps,
            twice: SECTIONS.iter().any(|(s, _)| lines.twice(s)),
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
        const HOOKS: [&str; 2] = ["pnpmfile", "globalPnpmfile"];
        let top = [&LISTS[..], &MAPS[..], &HOOKS[..]].concat();
        let skipped = self.out.diagnostics.len();
        let docs = self.read_yaml(i, text, Some(&top));
        // Lines that were skipped, or a value of another shape than the key
        // has: a collection over several lines, an alias.
        let mut unread = (self.out.diagnostics.len() > skipped).then_some(None);
        for doc in &docs {
            for (key, n) in doc.entries() {
                if HOOKS.contains(&key.as_str()) {
                    continue;
                }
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
            ws.hooks |= HOOKS.iter().any(|k| doc.get(k).is_some());
            for new in yaml_overrides(doc) {
                ws.changes
                    .add_override(Field::PnpmFile, new, Under::All, true);
            }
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
    fn read_yarnrc(&mut self, i: usize, text: &str, harmless: &HashSet<&str>) -> YarnRc {
        const YARNRC: [&str; 5] = [
            "catalog",
            "catalogs",
            "packageExtensions",
            "plugins",
            "defaultProtocol",
        ];
        let skipped = self.out.diagnostics.len();
        let docs = self.read_yaml(i, text, Some(&YARNRC));
        let mut unread = (self.out.diagnostics.len() > skipped).then_some(None);
        for (key, n) in docs.iter().flat_map(yaml::Node::entries) {
            let known = match &n.value {
                yaml::Value::Null => true,
                _ if key == "plugins" => {
                    let path = self.src(i).map_or("", |s| s.path.as_str());
                    all_harmless(n, dirname(path), harmless)
                }
                _ if key == "defaultProtocol" => !n.odd && n.as_str() == Some("npm:"),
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
        let mut asked = HashMap::new();
        if let Some(Value::Object(m)) = v.get("packages") {
            for (key, entry) in m {
                let folder = key.rsplit_once("node_modules/").map(|(_, name)| name);
                let name = package_of(m, entry).or_else(|| folder.map(str::to_string));
                let own = SECTIONS.iter().filter(|_| !key.contains("node_modules/"));
                for (name, spec) in own.filter_map(|(s, _)| entry.get(s)?.as_object()).flatten() {
                    if let Some(spec) = spec.as_str() {
                        asked.insert((key.clone(), name.clone()), spec.to_string());
                    }
                }
                packages.insert(
                    key.clone(),
                    Locked {
                        name,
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
            asked,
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
        let mut folders = HashSet::new();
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
                        folders.insert(importer.clone());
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
            folders,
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

    #[allow(clippy::too_many_arguments)]
    fn link(
        &mut self,
        pkgs: &[Pkg],
        workspaces: &BTreeMap<String, PnpmWorkspace>,
        yarnrcs: &BTreeMap<String, YarnRc>,
        locks: &BTreeMap<String, Vec<Lock>>,
        hooks: &HashSet<String>,
        bun: &HashSet<String>,
        rush: &rush::Rush,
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
        let steps = globs::MAX_STEPS.min(self.input.limits.max_steps);
        let mut searched = Workspaces::new(pkgs, workspaces, &folders, steps);
        let mut found: Vec<Workspace<'_>> = pkgs.iter().map(|p| searched.of(&p.dir)).collect();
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
        let manager_at = |dir: &str| manager_of(dir, &by_dir, pkgs, workspaces, locks, bun);
        // Workspace roots by folder. pnpm reads only `pnpm-workspace.yaml`:
        // inside a pnpm workspace a member's own `package.json` `workspaces`
        // field does not make it a nested root, so pnpm membership wins over
        // it.
        let mut roots: HashMap<&str, Root> = HashMap::new();
        let mut root = |dir, globs: &[String], pnpm: bool| {
            let of = roots.entry(dir).or_insert_with(|| Root {
                manager: manager_at(dir),
                pnpm: None,
                own: None,
            });
            let globs = Some(Globs::new(globs));
            match pnpm {
                true => of.pnpm = globs,
                false => of.own = globs,
            }
        };
        for p in pkgs {
            if let Some(g) = &p.workspaces {
                root(p.dir.as_str(), g, false);
            }
        }
        for (dir, ws) in workspaces {
            root(dir.as_str(), &ws.globs, true);
        }
        // This search tells the tools apart and says which other roots a package
        // can have. Both take their steps from one limit. Where that is used
        // up, the workspace of the package is not known.
        let mut places: Vec<Place<'_>> = Vec::with_capacity(pkgs.len());
        for (p, of) in pkgs.iter().zip(&mut found) {
            places.push(match *of {
                Workspace::Unknown(folder) => Place::unknown(&p.dir, folder),
                _ => place_of(&p.dir, &roots, &mut searched.work).unwrap_or_else(|folder| {
                    *of = Workspace::Unknown(folder);
                    Place::unknown(&p.dir, folder)
                }),
            });
        }
        self.note_unknown(pkgs, &by_dir, workspaces, &found);
        let work = self.work.clone();
        // Each module's workspace root directory.
        let ws_root: Vec<&str> = places.iter().map(|p| p.root).collect();
        let managers: HashMap<&str, Manager> = places
            .iter()
            .flat_map(Place::all)
            .map(|dir| (dir, manager_at(dir)))
            .collect();
        let manager_at = |dir: &str| match managers.get(dir) {
            Some(m) => *m,
            None => manager_of(dir, &by_dir, pkgs, workspaces, locks, bun),
        };

        let mut by_name: HashMap<String, Vec<usize>> = HashMap::new();
        for (i, p) in pkgs.iter().enumerate() {
            if let Some(n) = &p.name {
                by_name
                    .entry(Coordinate::new(Ecosystem::Npm, n).name)
                    .or_default()
                    .push(i);
            }
        }

        // The first two of each name in a workspace: one can be who asks.
        let mut by_root: HashMap<&str, HashMap<&str, Vec<usize>>> = HashMap::new();
        for (name, all) in &by_name {
            for &i in all {
                let Some(root) = ws_root.get(i) else { continue };
                let same = by_root.entry(root).or_default().entry(name).or_default();
                if same.len() < 2 {
                    same.push(i);
                }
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

        // npm, yarn 1 and bun give a member the package that another one has
        // under the same key, or the member that has the key as its name, when
        // its version fits: they do not compare the names. By root and key:
        // the one package that all of them name, if it is one.
        let mut same_key: HashMap<(&str, &str), Option<String>> = HashMap::new();
        for (p, place) in pkgs.iter().zip(&places) {
            for root in place.all() {
                let manager = manager_at(root);
                if manager.compares_names() {
                    continue;
                }
                let mut add = |key, name: &str| {
                    crate::work::step(1);
                    same_key
                        .entry((root, key))
                        .and_modify(|one| {
                            if one.as_deref() != Some(name) {
                                *one = None;
                            }
                        })
                        .or_insert_with(|| Some(name.to_string()));
                };
                if let Some(name) = p.name.as_deref().filter(|_| root != p.dir) {
                    add(name, name);
                }
                // bun: an entry of a catalog counts for its key also where no
                // `catalog:` uses it.
                if root == p.dir && manager.may_be_bun() {
                    for (key, e) in p.catalogs.values().flatten() {
                        add(key.as_str(), given(key, &e.spec, manager).0);
                    }
                }
                let mut catalogs = None;
                for d in &p.deps {
                    let spec = d.spec.trim();
                    let name = match classify_spec(spec) {
                        Spec::Catalog(name) => {
                            let files = catalogs.get_or_insert_with(|| catalogs_at(root));
                            match catalog_entry(files, manager, name, &d.raw_name) {
                                Some(e) => given(&d.raw_name, e.spec, manager).0,
                                None => continue,
                            }
                        }
                        Spec::Path(_, path) => name_in(&p.dir, path, pkgs, &by_dir).unwrap_or(spec),
                        Spec::Git(_) | Spec::Url(_) => spec,
                        _ => given(&d.raw_name, spec, manager).0,
                    };
                    add(d.raw_name.as_str(), name);
                    if p.twice && manager.may_be_bun() {
                        add(d.raw_name.as_str(), "");
                    }
                }
            }
        }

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
            let place = places.get(i);
            let siblings = |target: &str| -> Option<usize> {
                let same = by_root.get(&root_dir)?.get(target)?;
                same.iter().copied().find(|&j| j != i)
            };
            // A lockfile that does not have the folder is not its own, when it
            // may be no member.
            let lock = choose_lock(root_dir, &p.dir, bs, locks).filter(|(at, l)| {
                *at == p.dir || place.is_none_or(|p| p.sure) || l.has_folder(at, &p.dir)
            });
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
            unsure.extend(rush.notes(&p.dir, p.name.as_deref()));
            let all_roots = || place.into_iter().flat_map(Place::all);
            if all_roots().any(|root| {
                let of = manager_at(root);
                hooks.contains(root) && (of.of == BuildSystem::Pnpm || of.word == Word::Unknown)
            }) {
                unsure.insert(not_in_full::HOOKS);
            }
            if p.twice && manager.may_be_bun() {
                unsure.insert(not_in_full::ENTRY);
            }
            if place.is_some_and(|p| p.cut) {
                unsure.insert(not_in_full::WORK);
            }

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
                // Another workspace may have another entry.
                if let Some(e) = catalog
                    && let Spec::Catalog(name) = classify_spec(d.spec.trim())
                    && all_roots().filter(|r| *r != root_dir).any(|root| {
                        let files = catalogs_at(root);
                        let other = catalog_entry(&files, manager_at(root), name, &d.raw_name);
                        other.is_none_or(|o| o.spec != e.spec)
                    })
                {
                    unsure.insert(not_in_full::ENTRY);
                }
                if let Spec::Range(range) = classify_spec(d.spec.trim())
                    && !(is_semver_range(range) || is_tag(range))
                {
                    unsure.insert(not_in_full::ENTRY);
                }
                // The package of a folder, a repository or an archive has the
                // name that its own manifest gives.
                if let Some(false) = self.names_itself(p, d, manager, pkgs, &by_dir) {
                    unsure.insert(not_in_full::ENTRY);
                }
                let catalog_spec = catalog.map(|e| e.spec);
                let (mut coord_name, mut target, constraint) = self.classify(
                    p,
                    i,
                    d,
                    manager,
                    pkgs,
                    &by_name,
                    &by_dir,
                    &siblings,
                    catalog_spec,
                );
                let change_at = |root: &str| {
                    let of_root = by_dir.get(root).and_then(|&i| pkgs.get(i));
                    let of_pnpm = workspaces.get(root).map(|w| &w.changes);
                    let mut all = of_root.map(|p| &p.changes).into_iter().chain(of_pnpm);
                    if all.all(|c| c.overrides.is_empty()) {
                        return Change::None;
                    }
                    let over = Overrides {
                        changes: of_root
                            .map(|p| &p.changes)
                            .into_iter()
                            .chain(of_pnpm)
                            .collect(),
                        manager: manager_at(root),
                        of_root,
                        work: &work,
                    };
                    let own;
                    let catalogs = match root == root_dir {
                        true => &catalogs,
                        false => {
                            own = catalogs_at(root);
                            &own
                        }
                    };
                    over.of(d, &coord_name, p, root == p.dir, catalogs)
                };
                let mut change = change_at(root_dir);
                if all_roots().any(|root| root != root_dir && change_at(root) != change)
                    || (place.is_some_and(Place::may_be_alone) && change != Change::None)
                {
                    change = Change::Open;
                }
                match change {
                    Change::None => {}
                    Change::To(name) => {
                        let norm = Coordinate::new(Ecosystem::Npm, &name).name;
                        target = siblings(&norm).map_or(Resolution::Pending, |j| {
                            Resolution::InternalResolved {
                                module: ModuleIdx(u32::try_from(j).unwrap_or(u32::MAX)),
                            }
                        });
                        coord_name = name;
                    }
                    Change::Open => {
                        unsure.insert(not_in_full::ELSEWHERE);
                    }
                }
                let coordinate = Coordinate::new(Ecosystem::Npm, &coord_name);
                if !manager.compares_names() {
                    // npm: the lockfile has the name of the package that it
                    // took. One written for another specifier does not count.
                    let taken = lock.and_then(|(at, l)| {
                        l.taken(at, &p.dir, d, catalog.map_or(&d.spec, |e| e.spec), &work)
                    });
                    let norm = |n: &str| Coordinate::new(Ecosystem::Npm, n).name;
                    let clash = |root| same_key.get(&(root, d.raw_name.as_str())) == Some(&None);
                    let open = match taken {
                        Some(name) => norm(name) != coordinate.name,
                        // npm also takes a package of that name which another
                        // package brings. The root comes first.
                        None => {
                            let alias = norm(&d.raw_name) != coordinate.name;
                            let npm = manager.of == BuildSystem::Npm && catalog.is_none();
                            all_roots().any(clash) || (alias && npm && root_dir != p.dir)
                        }
                    };
                    if open && d.scope != Scope::Peer {
                        unsure.insert(not_in_full::ENTRY);
                    }
                }
                if self.admit(p.file) {
                    if let Some(src) = self.src(p.file) {
                        self.out.dependencies.push(Dependency {
                            use_unknown: false,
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
                                use_unknown: false,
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
                let Some(locked) = lookup_lock(l, lock_dir, &p.dir, d, spec, &work) else {
                    if !work.spend(0) {
                        unsure.insert(not_in_full::WORK);
                    }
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
                            use_unknown: false,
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
                        use_unknown: false,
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
            let pnpm = places.get(i).is_some_and(|place| {
                let of = manager_at(place.root);
                of.of == BuildSystem::Pnpm || of.word == Word::Unknown
            });
            for (line, there) in [
                (p.extends.flatten(), p.extends.is_some()),
                (p.runtime.flatten(), p.runtime.is_some() && pnpm),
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
            .zip(pkgs.iter().zip(&places))
            .map(|(of, (p, place))| {
                let root = match of {
                    Workspace::Member(root) => Some(root),
                    Workspace::None => None,
                    Workspace::Unknown(_) => return of,
                };
                // A lockfile is compared only where both searches come to the
                // same workspace for certain. npm takes the nearest that names
                // the package, so one further up does not count.
                let mut apart = None;
                if !place.nearest || place.root != root.unwrap_or(&p.dir) {
                    let roots = place.all().chain(root).filter(|r| *r != p.dir);
                    for root in roots {
                        apart.get_or_insert(root);
                        hidden.insert(root.to_string());
                    }
                }
                searched
                    .in_doubt(&p.dir, root)
                    .or(apart)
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

        let cut = cut_files(&self.out.diagnostics.as_slice());
        let in_full = |p: &Pkg| files.get(p.file).is_some_and(|f| !cut.contains(&f.path));
        let is_gyp = |path: &&String| basename(path) == BINDING_GYP;
        let gyps = self.input.unread.iter().filter(is_gyp);
        let gyps: HashSet<&str> = gyps.map(|path| dirname(path)).collect();
        fn declare<'p>(
            p: &'p Pkg,
            dir: &str,
            in_full: bool,
            has_gyp: bool,
        ) -> npm_join::Package<'p> {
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
                has_scripts: p.has_scripts || (has_gyp && p.builds_gyp),
                declared: of(false),
                only_bundled: of(true),
            }
        }
        let has_gyp = |p: &Pkg| gyps.contains(p.dir.as_str());
        let package = |p, dir: &str| declare(p, dir, in_full(p), has_gyp(p));
        // Of a folder with that name npm says that it cannot read the file.
        let away = self.input.gitlinks.iter().map(|g| &g.path);
        let extended: HashSet<&str> = (self.input.unread.iter().chain(away))
            .filter(|p| NPM_EXTENSIONS.contains(&basename(p)))
            .map(|p| dirname(p))
            .collect();
        // One that is there counts, whether it was read or not: a link, one that
        // is too large.
        let unread = self.input.unread.iter().filter(|p| is_npmrc(p));
        let read = files.iter().filter(|f| is_npmrc(&f.path));
        let npmrcs: HashMap<&str, Npmrc<'_>> = unread
            .map(|p| (dirname(p), Npmrc::Unread))
            .chain(read.map(|f| (dirname(&f.path), Npmrc::of(&f.bytes))))
            .collect();
        let midx = |i: usize| ModuleIdx(u32::try_from(i).unwrap_or(u32::MAX));
        for (dir, locks) in &given {
            let npmrc = npmrcs.get(dir).copied().unwrap_or(Npmrc::Absent);
            let npm = Npm::of(by_dir.get(dir).map(|p| p.npm).unwrap_or_default(), npmrc);
            for (file, tool, shrinkwrap) in locks {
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
                    let mut is_changed = extended.contains(dir) || npm.has_extension_file();
                    // npm 12 installs from the other file, if there is one.
                    let mut others = locks
                        .iter()
                        .filter(|(_, tool, shrinkwrap)| *tool == BuildSystem::Npm && !shrinkwrap);
                    let is_copied = others
                        .any(|(other, ..)| files.get(*other).is_some_and(|f| f.bytes == src.bytes));
                    for (i, p) in of {
                        // npm refuses patches in a member.
                        is_changed |= p.patches;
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
                        is_changed: is_changed
                            || root.is_some_and(|p| p.extends_packages || p.patches),
                        only_older: *shrinkwrap && !is_copied && !npm.is_older,
                        npm: &npm,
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
    /// is named and not in the tree, one that is a symbolic link or in
    /// a submodule, and one that only a lockfile has. Returns the folders of
    /// the workspaces that can have a member behind a link or in a submodule.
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
        let own = |l: &&String| !l.split('/').any(|s| s == "node_modules");
        let links: Vec<String> = self.input.symlinks.iter().filter(own).cloned().collect();
        let submodules = self.input.gitlinks.iter().map(|g| &g.path);
        let submodules: Vec<String> = submodules.filter(own).cloned().collect();
        let found = members::notes_with_submodules(&all, &links, &submodules, &have);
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

    /// Whether the package that `d` takes from a folder, a repository or an
    /// archive has a name that is known here; `None` for any other specifier.
    fn names_itself(
        &self,
        p: &Pkg,
        d: &Decl,
        manager: Manager,
        pkgs: &[Pkg],
        by_dir: &HashMap<&str, usize>,
    ) -> Option<bool> {
        let spec = d.spec.trim();
        match classify_spec(spec) {
            Spec::Path(_, path) => Some(name_in(&p.dir, path, pkgs, by_dir).is_some()),
            Spec::Git(_) | Spec::Url(_) => Some(false),
            Spec::Other(_) => Some(given(&d.raw_name, spec, manager).1),
            _ => None,
        }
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
        pkgs: &[Pkg],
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
                // It has the name that is in the folder, whatever the key says.
                let name = name_in(&p.dir, path, pkgs, by_dir);
                let name = name.unwrap_or(&d.raw_name).to_string();
                (name, res, constraint(false))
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
                given(&d.raw_name, spec, manager).0.to_string(),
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

/// Whether `path` is a plugin in a repository that uses yarn 2 or later.
fn is_yarn_plugin(path: &str) -> bool {
    let at = path.starts_with(".yarn/plugins/") || path.contains("/.yarn/plugins/");
    at && [".cjs", ".js"].iter().any(|x| path.ends_with(x))
}

/// Whether a plugin of yarn has no hook that can change a dependency. The
/// names of hooks stay as they are in a bundle. A protocol that a plugin adds
/// is noted where a specifier uses it.
fn leaves_dependencies(plugin: &[u8]) -> bool {
    const HOOKS: [&str; 2] = ["reduceDependency", "registerPackageExtensions"];
    std::str::from_utf8(plugin).is_ok_and(|text| !HOOKS.iter().any(|h| text.contains(h)))
}

/// Whether every plugin in the `plugins` of a `.yarnrc.yml` in `dir` is one of
/// `harmless`.
fn all_harmless(plugins: &yaml::Node, dir: &str, harmless: &HashSet<&str>) -> bool {
    !plugins.odd
        && !plugins.items().is_empty()
        && plugins.items().iter().all(|p| {
            let path = match p.as_str() {
                Some(_) => Some(p),
                None => p.get("path").filter(|path| !path.odd),
            };
            path.filter(|_| !p.odd)
                .and_then(|p| join_rel(dir, p.as_str()?))
                .is_some_and(|p| harmless.contains(p.as_str()))
        })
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
    /// `npm:word`, also when the word is `2` or `1.1.1`.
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
            Some((name, r)) if range(r) => Entry::Package(name),
            Some(_) => Entry::Other,
            None if rest.starts_with('@') && is_valid_npm_name(rest) => Entry::Package(rest),
            None if rest != "*" && is_valid_npm_name(rest) => Entry::Word(rest),
            // Some tools ask for a package of that name, which cannot be; for
            // the others it is a range.
            None if is_semver_range(rest) => Entry::Same,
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
    let archive = [".tgz", ".tar.gz", ".tar"].iter().any(|x| s.ends_with(x));
    !archive
        && s.starts_with(|c: char| c.is_ascii_alphabetic())
        && s.chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
}

/// `name@rest` with a name that npm allows.
pub(crate) fn name_and_range(s: &str) -> Option<(&str, &str)> {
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
        Entry::Word(name) => {
            let range = is_semver_range(name);
            match (manager.word, manager.of) {
                // With a space beside it, some read a name and some a range.
                _ if spec != spec.trim() => (key, false),
                (Word::Tag, _) => (key, true),
                (Word::Unknown, _) => (if range { key } else { name }, false),
                // pnpm: up to version 10 `2` and `1.1.1` are always names, and
                // from 12 on they are ranges.
                (_, BuildSystem::Pnpm) if range => match manager.major {
                    Some(..=10) => (name, true),
                    major => (key, major.is_some_and(|m| m > 11)),
                },
                // bun: `2` is a name, and `1.1.1` a version.
                (_, BuildSystem::Bun) if range => match name.split('.').count() {
                    1 => (name, true),
                    parts => (key, parts == 3),
                },
                _ => (name, true),
            }
        }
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

/// The name that the `package.json` in the folder `path` gives.
fn name_in<'p>(
    dir: &str,
    path: &str,
    pkgs: &'p [Pkg],
    by_dir: &HashMap<&str, usize>,
) -> Option<&'p str> {
    let at = join_rel(dir, path)?;
    pkgs.get(*by_dir.get(at.as_str())?)?.name.as_deref()
}

/// What the overrides of the root make of a declaration.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Change {
    /// It stays the package that it is.
    None,
    /// It is this package.
    To(String),
    /// It may be another package.
    Open,
}

/// The overrides of one root.
struct Overrides<'c> {
    changes: Vec<&'c Changes>,
    manager: Manager,
    /// The manifest of the root.
    of_root: Option<&'c Pkg>,
    work: &'c Budget,
}

impl Overrides<'_> {
    /// Whether the version is one before the release of 11.0.0.
    fn before_11(&self) -> bool {
        self.manager.pre && self.manager.release == Some((11, 0, 0))
    }

    /// Whether the package manager reads `f`; `None` when that is not known.
    fn reads(&self, f: Field) -> Option<bool> {
        let (of, major) = (self.manager.of, self.manager.major);
        match (of, f) {
            _ if self.manager.word == Word::Unknown => None,
            (BuildSystem::Npm, _) => Some(f == Field::Overrides),
            (BuildSystem::Yarn, _) => Some(f == Field::Resolutions),
            (BuildSystem::Bun, _) => Some(matches!(f, Field::Overrides | Field::Resolutions)),
            (BuildSystem::Pnpm, Field::Overrides) => Some(false),
            // Later versions have it in the `pnpm-workspace.yaml` only. That
            // changed on the way to 11.0.0.
            (BuildSystem::Pnpm, Field::PnpmOld | Field::Resolutions) => match major? {
                11 if self.before_11() => None,
                major => Some(major < 11),
            },
            // From 10.5.1 on. Up to version 10 one entry in the manifest of the
            // root takes the place of all of them, for whatever package it is.
            (BuildSystem::Pnpm, Field::PnpmFile) => {
                let replaced = self.of_root.is_some_and(|p| p.changes.of_manifest);
                match major? {
                    11 if replaced && self.before_11() => None,
                    10 if replaced => Some(false),
                    10 => self.manager.release.map(|r| r >= (10, 5, 1)),
                    major => Some(major > 10),
                }
            }
            _ => None,
        }
    }

    /// What they make of the dependency `d` of `p`, which is the package `now`
    /// without them. An override replaces the whole specifier: over
    /// `"a": "npm:b@1"`, `a: 1.1.0` is the package `a`. `at_root`: `p` is the
    /// root.
    fn of(
        &self,
        d: &Decl,
        now: &str,
        p: &Pkg,
        at_root: bool,
        catalogs: &[CatalogFile<'_>],
    ) -> Change {
        let norm = |n: &str| Coordinate::new(Ecosystem::Npm, n).name;
        let now = norm(now);
        // The packages that it can be: `None` for one that is not known.
        let mut all: Vec<(Option<String>, bool)> = Vec::new();
        let own = p.name.as_deref().map(norm);
        for f in Field::ALL {
            let read = self.reads(f);
            if read == Some(false) {
                continue;
            }
            for c in &self.changes {
                let direct = c.direct.get(&(f, d.raw_name.clone()));
                // Where the names are not compared, a package that one below
                // another gets can also be the one of `d`.
                let own = own.clone().filter(|_| !c.below.is_empty());
                let below = match self.manager.compares_names() {
                    true => own.and_then(|own| c.below.get(&(f, own, d.raw_name.clone()))),
                    false => c.nested.get(&(f, d.raw_name.clone())),
                };
                for few in direct.into_iter().chain(below) {
                    if few.more {
                        all.push((None, false));
                    }
                    for o in &few.first {
                        let to = self.gives(o, d, &now, at_root, catalogs);
                        all.extend(to.map(|(to, sure)| (to, sure && read == Some(true))));
                    }
                }
            }
        }
        if all.iter().all(|(to, _)| to.as_ref() == Some(&now)) {
            return Change::None;
        }
        match all.as_slice() {
            [first @ (Some(to), true), rest @ ..] if rest.iter().all(|o| o == first) => {
                Change::To(to.clone())
            }
            _ => Change::Open,
        }
    }

    /// The package that the override `o` gives for `d`, and whether that is
    /// certain. `None` when it changes nothing.
    fn gives(
        &self,
        o: &Direct,
        d: &Decl,
        now: &str,
        at_root: bool,
        catalogs: &[CatalogFile<'_>],
    ) -> Option<(Option<String>, bool)> {
        let manager = self.manager;
        let spec = o.spec.as_deref().map(str::trim);
        // npm leaves the specifier as it is then.
        let nothing = o.of == Field::Overrides && matches!(spec, Some("*" | ""));
        if nothing && manager.is(BuildSystem::Npm) {
            return None;
        }
        let entry = match spec.map(entry_of) {
            Some(Entry::Root(name)) => {
                let deps = self.of_root.into_iter().flat_map(|p| &p.deps);
                let deps = deps.take_while(|_| self.work.spend(1));
                let mut specs = deps.filter(|d| d.raw_name == name).map(|d| d.spec.as_str());
                let one = specs.next().filter(|_| specs.next().is_none());
                one.filter(|_| self.work.spend(0))
            }
            Some(Entry::Catalog(name)) => {
                let found = catalog_entry(catalogs, manager, name, &d.raw_name);
                found.filter(|e| e.sure).map(|e| e.spec)
            }
            _ => spec,
        };
        let to = entry.and_then(|spec| match given(&d.raw_name, spec, manager) {
            (name, true) => Some(Coordinate::new(Ecosystem::Npm, name).name),
            _ => None,
        });
        if nothing && to.as_deref() == Some(now) {
            return None;
        }
        // For its own packages npm refuses such an override, and yarn 1 may
        // not use it.
        let of_member = !at_root || manager.of == BuildSystem::Pnpm || manager.word == Word::Tag;
        // yarn 1 leaves out a tag, with a warning.
        let v1 = manager.of == BuildSystem::Yarn && manager.word == Word::Package;
        let used = !v1 || entry.is_some_and(|s| s.starts_with("npm:") || is_semver_range(s));
        // bun was not compared.
        let space = o.spec.as_deref() != spec;
        let known = manager.of != BuildSystem::Bun && used && !space;
        Some((to, o.plain && of_member && known))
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
/// `under` is the package that it is inside of.
fn each_override<'v>(
    under: Under<'v>,
    key: &'v str,
    v: &'v Value,
    f: &mut impl FnMut(Under<'v>, &str, Option<&str>),
) {
    match v {
        // `"."` is the package of the object itself.
        Value::Object(o) => {
            let inside = override_key(key).map_or(Under::Open, Under::Package);
            for (k, v) in o {
                match k.as_str() {
                    "." => each_override(under, key, v, f),
                    k => each_override(inside, k, v, f),
                }
            }
        }
        v => f(under, key, v.as_str()),
    }
}

/// The package whose dependencies the key of an override is for: `a` in
/// `a>b` (pnpm), `a/b` and `a/**/b` (yarn).
fn override_parent(key: &str) -> Under<'_> {
    let key = key.trim();
    let Some(end) = override_key(key).and_then(|name| {
        // The key ends with the name, or with the name and a range.
        let at = key.rfind(name)?;
        key.get(..at)
    }) else {
        return Under::Open;
    };
    if end.is_empty() || end == "**/" {
        return Under::All;
    }
    let parent = match (end.strip_suffix('>'), end.strip_suffix('/')) {
        (Some(p), _) => override_key(p),
        (_, Some(p)) => {
            let mut p = p;
            while let Some(shorter) = p.strip_suffix("/**") {
                p = shorter;
            }
            override_key(p)
        }
        _ => None,
    };
    parent.map_or(Under::Open, Under::Package)
}

/// The name that a `package-lock.json` gives the package of `entry`, where it
/// is not the one of its key. That of a link is in the entry of its folder,
/// or is the name of the folder.
fn package_of(all: &serde_json::Map<String, Value>, entry: &Value) -> Option<String> {
    let name = |e: &Value| e.get("name").and_then(Value::as_str).map(str::to_string);
    if entry.get("link").and_then(Value::as_bool) != Some(true) {
        return name(entry);
    }
    let folder = entry.get("resolved").and_then(Value::as_str)?;
    all.get(folder).and_then(name).or_else(|| {
        let own = basename(folder);
        let scope = basename(dirname(folder));
        Some(match scope.starts_with('@') {
            true => format!("{scope}/{own}"),
            false => own.to_string(),
        })
    })
}

/// Whether a config dependency of pnpm is one whose hooks it runs, by the
/// names that it goes by.
fn is_plugin(name: &str) -> bool {
    let own = name.rsplit('/').next().unwrap_or(name);
    own.starts_with("pnpm-plugin-") || name.starts_with("@pnpm/plugin-")
}

fn is_npmrc(path: &str) -> bool {
    basename(path) == ".npmrc"
}

/// Whether the settings in a `.npmrc` name a file with hooks of pnpm.
fn names_a_pnpmfile(text: &str) -> bool {
    text.lines().any(|l| {
        let l = l.trim();
        let key = l.split_once('=').map_or("", |(k, _)| k.trim());
        matches!(key, "pnpmfile" | "global-pnpmfile")
    })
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

/// A folder with a workspace, and the patterns of its members.
struct Root {
    manager: Manager,
    /// Those of its `pnpm-workspace.yaml`.
    pnpm: Option<Globs>,
    /// Those of its `package.json`.
    own: Option<Globs>,
}

/// The workspace of a package.
#[derive(Debug)]
struct Place<'r> {
    /// The folder of its root; its own for one that is no member.
    root: &'r str,
    /// Other roots that take it in, or may.
    others: Vec<&'r str>,
    /// Whether it is one of `root` for certain, and of no other.
    sure: bool,
    /// Whether it is one of `root` for certain, and of none nearer to it.
    nearest: bool,
    /// It may be a member of none.
    alone: bool,
    /// There were more to compare it with than are.
    cut: bool,
}

impl<'r> Place<'r> {
    /// For a search that took too many steps and ended at the folder `at`.
    fn unknown(dir: &'r str, at: &'r str) -> Self {
        Place {
            root: dir,
            others: vec![at],
            sure: false,
            nearest: false,
            alone: true,
            cut: true,
        }
    }

    fn all(&self) -> impl Iterator<Item = &'r str> + '_ {
        std::iter::once(self.root).chain(self.others.iter().copied())
    }

    fn may_be_alone(&self) -> bool {
        self.alone
    }
}

/// The workspace that takes in the package in `dir`: the nearest root above
/// it whose patterns name it for certain, one of pnpm before the others, or
/// one that may. `Err`: the folder at which the steps were used up.
fn place_of<'r>(
    dir: &'r str,
    roots: &HashMap<&'r str, Root>,
    work: &mut Work,
) -> Result<Place<'r>, &'r str> {
    let (all, mut cut) = claims(dir, roots, work)?;
    let first = all.iter().min_by_key(|c| c.rank);
    let rank = first.map_or(u8::MAX, |c| c.rank);
    let root = first.filter(|_| rank < LEFT_OUT).map_or(dir, |c| c.root);
    // What a package below a pnpm workspace says of its own members does not
    // count there.
    let inside = |c: &Claim<'_>| rank == 0 && !c.pnpm && c.root.len() > root.len();
    let mut others: Vec<&str> = all
        .iter()
        .filter(|c| c.root != root && !inside(c))
        .map(|c| c.root)
        .collect();
    // The root can be a member itself: yarn 2 and later then have one
    // workspace of both.
    let mut top = root;
    while rank > 0 && top != dir && others.len() < MAX_ROOTS {
        let (above, more) = claims(top, roots, work)?;
        cut |= more;
        let Some(next) = above.first() else { break };
        if !others.contains(&next.root) {
            others.push(next.root);
        }
        top = next.root;
    }
    let certain = rank < 2 || all.is_empty();
    Ok(Place {
        root,
        sure: others.is_empty() && certain && !cut,
        nearest: certain && !cut && others.iter().all(|o| o.len() <= root.len()),
        alone: rank >= 2 && root != dir,
        others,
        cut,
    })
}

/// From this rank on a [`Claim`] is most likely none.
const LEFT_OUT: u8 = 4;

/// A root that takes in a folder, or may.
struct Claim<'r> {
    root: &'r str,
    /// By its `pnpm-workspace.yaml`.
    pnpm: bool,
    /// The least is the best: for certain, then perhaps, then those whose `!`
    /// most likely leaves it out; of these, pnpm goes first.
    rank: u8,
}

/// The roots above `dir` that take it in, or may, the nearest first; and
/// whether there may be more than these. `Err`: the root at which the steps
/// were used up.
fn claims<'r>(
    dir: &'r str,
    roots: &HashMap<&'r str, Root>,
    work: &mut Work,
) -> Result<(Vec<Claim<'r>>, bool), &'r str> {
    let mut all = Vec::new();
    // Taken apart once, however many roots there are above it.
    let parts: Vec<Vec<char>> = dir.split('/').map(|s| s.chars().collect()).collect();
    let names: Vec<&str> = dir.split('/').collect();
    let installed = names.iter().rposition(|s| *s == "node_modules");
    for (i, above) in ups(dir).filter(|d| *d != dir).enumerate() {
        // Each is looked up by its path.
        work.spend(above.len() / 256).map_err(|UsedUp| above)?;
        let Some(root) = roots.get(above) else {
            continue;
        };
        let depth = parts.len().saturating_sub(i + 1);
        if installed.is_some_and(|at| at >= depth) {
            break;
        }
        if all.len() >= MAX_ROOTS {
            return Ok((all, true));
        }
        let path = dir.strip_prefix(above).unwrap_or(dir);
        let path = path.strip_prefix('/').unwrap_or(path);
        let rel = parts.get(depth..).unwrap_or_default();
        let mut rank = |g: &Option<Globs>, pnpm: bool| {
            let Some(g) = g else {
                return Ok::<_, &str>(None);
            };
            let rank = match g
                .takes(path, rel, root.manager, work)
                .map_err(|UsedUp| above)?
            {
                Member::Yes => 0,
                Member::Perhaps => 2,
                Member::LeftOut => LEFT_OUT,
                Member::No => return Ok(None),
            };
            let rank = rank + u8::from(!pnpm);
            Ok(Some(Claim {
                root: above,
                pnpm,
                rank,
            }))
        };
        let found = [rank(&root.pnpm, true)?, rank(&root.own, false)?];
        all.extend(found.into_iter().flatten().min_by_key(|c| c.rank));
    }
    Ok((all, false))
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

/// The package manager of the root `dir`. It is known when the root names it,
/// or has the files of one only.
fn manager_of(
    dir: &str,
    by_dir: &HashMap<&str, usize>,
    pkgs: &[Pkg],
    workspaces: &BTreeMap<String, PnpmWorkspace>,
    locks: &BTreeMap<String, Vec<Lock>>,
    bun: &HashSet<String>,
) -> Manager {
    let mut of = build_system(dir, by_dir, pkgs, workspaces, locks);
    let root = by_dir.get(dir).and_then(|&i| pkgs.get(i));
    let named = root.and_then(|p| p.package_manager.as_deref());
    let known = named.and_then(manager_named).is_some();
    let version = named.filter(|_| known).and_then(|n| n.split_once('@'));
    let major = version.and_then(|(_, v)| {
        let end = v.find(|c: char| !c.is_ascii_digit()).unwrap_or(v.len());
        v.get(..end)?.parse::<u32>().ok()
    });
    let release = version.and_then(|(_, v)| {
        let v = v.split(['-', '+']).next()?;
        let mut all = v.splitn(3, '.').map(|n| n.parse::<u32>().ok());
        Some((all.next()??, all.next()??, all.next()??))
    });
    let pre = version.is_some_and(|(_, v)| {
        let v = v.split('+').next().unwrap_or("");
        v.contains('-')
    });
    let locks = locks.get(dir).map_or(&[][..], Vec::as_slice);
    let berry = match (known, major) {
        (true, Some(major)) => major > 1,
        (true, None) => true,
        _ => locks
            .iter()
            .any(|l| matches!(l, Lock::Yarn { berry: true, .. })),
    };
    let some = !locks.is_empty() || workspaces.contains_key(dir);
    let mut one = some && locks.iter().all(|l| l.build_system() == of);
    if !known && bun.contains(dir) {
        // Beside the files of another tool it is not known which is in use.
        one = !some;
        if one {
            of = BuildSystem::Bun;
        }
    }
    // As [`other_tool_folders`] has it, `devEngines` can name another tool than
    // the files are from.
    let other = root.is_some_and(|p| {
        let mut engines = p.dev_engines.iter();
        p.package_manager.is_none() && engines.any(|tool| *tool != Some(of))
    });
    let word = match of {
        _ if other || !(known || one) => Word::Unknown,
        BuildSystem::Yarn if berry => Word::Tag,
        _ => Word::Package,
    };
    Manager {
        of,
        known,
        word,
        major,
        release,
        pre,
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
            None => p.dev_engines.contains(&Some(BuildSystem::Npm)),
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
    work: &Budget,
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
                if !work.spend_text(base.len()) {
                    return None;
                }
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
// Workspace globs
// ---------------------------------------------------------------------------

/// The patterns of the members of a workspace. The tools read them with
/// different libraries: what all of them read in the same way is known, and
/// for a folder that depends on anything else it is not known whether it is a
/// member.
#[derive(Debug, Default)]
struct Globs {
    all: Vec<Glob>,
    /// Some were left out.
    more: bool,
}

/// Whether a folder is a member of a workspace.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Member {
    Yes,
    No,
    /// By a pattern that is not understood, or that the tools do not read in
    /// the same way.
    Perhaps,
    /// A pattern takes it in and one with `!` leaves it out: which of them
    /// counts depends on the tool.
    LeftOut,
}

/// One pattern.
#[derive(Debug)]
struct Glob {
    /// It starts with `!`.
    no: bool,
    /// It starts with more than one.
    twice: bool,
    segs: Vec<Seg>,
    /// Written in a form that the tools do not agree on: a match says that
    /// it may match.
    open: bool,
    /// Only the folders at the start were read; what follows matches
    /// anything, over this many segments if that is known.
    rest: Option<Option<usize>>,
    /// A `/` stood in `{...}`, which bun does not read.
    slashes: bool,
    /// It has no wildcard.
    literal: bool,
    /// The folder that it names, if it is only one.
    folder: Option<String>,
}

/// A segment of a pattern.
#[derive(Debug)]
enum Seg {
    /// `**`.
    Any,
    One(Vec<Tok>),
}

#[derive(Debug, PartialEq, Eq)]
enum Tok {
    Lit(char),
    /// `?`.
    One,
    /// `*`.
    Star,
    /// `[a-z_]`.
    Class(Vec<(char, char)>),
}

impl Seg {
    /// `None` for a form that is not known.
    fn new(s: &str) -> Option<Seg> {
        if s == "**" {
            return Some(Seg::Any);
        }
        let mut out = Vec::new();
        let mut rest = s.chars();
        while let Some(c) = rest.next() {
            out.push(match c {
                '*' => Tok::Star,
                '?' => Tok::One,
                '[' => {
                    let (inner, after) = rest.as_str().split_once(']')?;
                    rest = after.chars();
                    let plain = |c: &char| c.is_ascii_alphanumeric() || matches!(c, '_' | '.');
                    let mut set = Vec::new();
                    let mut chars = inner.chars().peekable();
                    while let Some(a) = chars.next().filter(plain) {
                        let to = match chars.next_if_eq(&'-') {
                            Some(_) => chars.next().filter(plain)?,
                            None => a,
                        };
                        set.push((a, to));
                    }
                    if set.is_empty() || !inner.ends_with(|c| plain(&c)) || chars.next().is_some() {
                        return None;
                    }
                    Tok::Class(set)
                }
                '{' | '}' | '(' | ')' | ']' | '\\' | '|' => return None,
                c => Tok::Lit(c),
            });
        }
        // `*(a)` and the like have a bracket; `!a` in a segment is a name.
        Some(Seg::One(out))
    }

    /// Whether the folder name `s` matches. A wildcard at the start does not
    /// take in a name that starts with a dot.
    fn takes(&self, s: &[char], work: &mut Work) -> Result<bool, UsedUp> {
        work.spend(1)?;
        let Seg::One(p) = self else {
            return Ok(s.first() != Some(&'.'));
        };
        let dot = s.first() == Some(&'.');
        if dot && !matches!(p.first(), Some(Tok::Lit('.'))) {
            return Ok(false);
        }
        crate::work::step(1);
        let one = |t: &Tok, c: char| match t {
            Tok::Lit(l) => *l == c,
            Tok::One => true,
            Tok::Star => false,
            Tok::Class(set) => set.iter().any(|(a, b)| (*a..=*b).contains(&c)),
        };
        let (mut pi, mut si) = (0usize, 0usize);
        let mut star: Option<(usize, usize)> = None;
        while let Some(&c) = s.get(si) {
            work.spend(1)?;
            match (p.get(pi), star) {
                (Some(Tok::Star), _) => {
                    star = Some((pi, si));
                    pi += 1;
                }
                (Some(t), _) if one(t, c) => {
                    pi += 1;
                    si += 1;
                }
                (_, Some((sp, ss))) => {
                    pi = sp + 1;
                    si = ss + 1;
                    star = Some((sp, si));
                }
                _ => return Ok(false),
            }
        }
        let mut rest = p.get(pi..).unwrap_or_default().iter();
        Ok(rest.all(|t| *t == Tok::Star))
    }
}

impl Glob {
    fn new(no: bool, pattern: &str, slashes: bool) -> Self {
        let p = pattern.trim();
        let mut open = p.len() != pattern.len() || p.starts_with('/');
        let mut p = p.trim_start_matches('/');
        if let Some(short) = p.strip_suffix("/package.json") {
            (p, open) = (short, true);
        }
        let mut out = Glob {
            no,
            twice: false,
            segs: Vec::new(),
            open,
            rest: None,
            slashes,
            literal: !p.contains(['*', '?', '[']),
            folder: None,
        };
        // Where a bracket that is not understood may go over a `/`.
        let brackets = p.contains(['{', '(', '\\', '[']);
        let parts: Vec<&str> = p.split('/').filter(|s| !matches!(*s, "" | ".")).collect();
        for (i, s) in parts.iter().enumerate() {
            let seg = match *s {
                ".." if matches!(out.segs.last(), Some(Seg::One(_))) => {
                    out.segs.pop();
                    continue;
                }
                ".." => None,
                s if out.segs.len() >= 64 || s.len() > 1024 => None,
                s => Seg::new(s),
            };
            let Some(seg) = seg else {
                let after = parts.get(i..).unwrap_or_default();
                let whole = |s: &&str| {
                    let n = |c| s.matches(c).count();
                    n('{') == n('}') && n('(') == n(')') && n('[') == n(']')
                };
                let counted =
                    brackets && after.iter().all(|s| whole(s) && *s != "**" && *s != "..");
                out.rest = Some(counted.then_some(after.len()));
                break;
            };
            out.segs.push(seg);
        }
        if out.literal && out.rest.is_none() {
            let name = |s: &Seg| match s {
                Seg::Any => None,
                Seg::One(toks) => toks
                    .iter()
                    .map(|t| match t {
                        Tok::Lit(c) => Some(*c),
                        _ => None,
                    })
                    .collect::<Option<String>>(),
            };
            let parts: Option<Vec<String>> = out.segs.iter().map(name).collect();
            out.folder = parts.map(|p| p.join("/"));
        }
        out
    }

    /// Whether it names the folder `path` with the parts `rel`: `None` when it
    /// may.
    fn names(
        &self,
        path: &str,
        rel: &[Vec<char>],
        manager: Manager,
        work: &mut Work,
    ) -> Result<Option<bool>, UsedUp> {
        work.spend(1)?;
        if self.folder.as_ref().is_some_and(|f| f != path) {
            return Ok(Some(false));
        }
        if let Some(n) = self.rest {
            let after = match n {
                Some(n) => n..=n,
                None => 0..=rel.len(),
            };
            for n in after {
                if let Some(end) = rel.len().checked_sub(n)
                    && self.matches(&self.segs, rel.get(..end).unwrap_or_default(), work)?
                {
                    return Ok(None);
                }
            }
            return Ok(Some(false));
        }
        if !self.matches(&self.segs, rel, work)? {
            return Ok(Some(false));
        }
        // `a/**` names `a` too, but not for yarn 2 and later.
        let last = matches!(self.segs.last(), Some(Seg::Any));
        let itself = last && {
            let short = self.segs.get(..self.segs.len() - 1).unwrap_or_default();
            !short.is_empty() && self.matches(short, rel, work)?
        };
        let differs = itself && !matches!(manager.of, BuildSystem::Npm | BuildSystem::Pnpm)
            || (itself && manager.word == Word::Unknown);
        let bun = self.slashes && (manager.of == BuildSystem::Bun || manager.word == Word::Unknown);
        let twice = self.twice && !manager.is(BuildSystem::Npm);
        Ok((!self.open && !differs && !bun && !twice).then_some(true))
    }

    /// Dynamic programming over segments, so hostile patterns stay
    /// polynomial.
    fn matches(&self, ps: &[Seg], ss: &[Vec<char>], work: &mut Work) -> Result<bool, UsedUp> {
        crate::work::step(1);
        let any = ps.iter().any(|p| matches!(p, Seg::Any));
        if !any && ps.len() != ss.len() {
            return Ok(false);
        }
        // dp[j] = ps[i..] matches ss[j..], computed for i from the end.
        let mut dp = vec![false; ss.len() + 1];
        dp[ss.len()] = true;
        for p in ps.iter().rev() {
            work.spend(1 + ss.len())?;
            let mut next = vec![false; ss.len() + 1];
            for j in (0..=ss.len()).rev() {
                let mut one = |then: bool| match ss.get(j).filter(|_| then) {
                    Some(s) => p.takes(s, work),
                    None => Ok(false),
                };
                let after = |v: &[bool]| v.get(j + 1).copied().unwrap_or(false);
                next[j] = match p {
                    Seg::Any => dp[j] || one(after(&next))?,
                    Seg::One(_) => one(after(&dp))?,
                };
            }
            if !next.contains(&true) {
                return Ok(false);
            }
            dp = next;
        }
        Ok(dp[0])
    }
}

impl Globs {
    /// Most patterns of one workspace, each of `{a,b}` counted.
    const MAX: usize = 4096;

    fn new(globs: &[String]) -> Self {
        let mut out = Globs::default();
        for g in globs {
            crate::work::step(1);
            // npm takes `!!` back again. Of the others that is not known.
            let bare = g.trim_start_matches('!');
            let bangs = g.len() - bare.len();
            let (no, g) = (!bangs.is_multiple_of(2), bare);
            let all = match g.contains('{') {
                true => crate::members::alternatives(g),
                false => None,
            };
            // Without the text in `{...}` that has no `/`.
            let slashes = all.is_some() && in_braces(g).contains('/');
            let all = all.unwrap_or_else(|| vec![g.to_string()]);
            for g in all {
                if out.all.len() >= Self::MAX {
                    out.more = true;
                    return out;
                }
                let mut glob = Glob::new(no, &g, slashes);
                glob.twice = bangs > 1;
                out.all.push(glob);
            }
        }
        out
    }

    /// Whether they take in the folder `path` with the parts `rel`.
    fn takes(
        &self,
        path: &str,
        rel: &[Vec<char>],
        manager: Manager,
        work: &mut Work,
    ) -> Result<Member, UsedUp> {
        let mut in_for_certain = false;
        let mut may = self.more;
        // After the last `!` that names it, one without a wildcard does.
        let mut again = false;
        // For certain, and perhaps.
        let mut out: [Option<usize>; 2] = [None; 2];
        let mut last_in = None;
        for (i, g) in self.all.iter().enumerate() {
            let certain = match g.names(path, rel, manager, work)? {
                Some(false) => continue,
                named => named.is_some(),
            };
            if g.no {
                out[usize::from(!certain)] = Some(i);
                again = false;
                continue;
            }
            again = certain && g.literal && in_for_certain && out != [None; 2];
            in_for_certain |= certain;
            may |= !certain;
            last_in = Some(i);
        }
        if !(in_for_certain || may) {
            return Ok(Member::No);
        }
        let held = match in_for_certain {
            true => Member::Yes,
            false => Member::Perhaps,
        };
        if out == [None; 2] {
            return Ok(held);
        }
        let certain = |b: bool| if b { Member::No } else { Member::LeftOut };
        Ok(match manager.of {
            _ if manager.word == Word::Unknown => Member::LeftOut,
            // yarn 1 does not know `!`.
            BuildSystem::Yarn if manager.word == Word::Package => held,
            BuildSystem::Yarn | BuildSystem::Pnpm => certain(out[0].is_some()),
            BuildSystem::Npm if again => Member::Yes,
            BuildSystem::Npm => certain(out[0] > last_in),
            _ => Member::LeftOut,
        })
    }
}

/// What stands in the braces of `s`.
fn in_braces(s: &str) -> String {
    let mut depth = 0usize;
    s.chars()
        .filter(|c| {
            match c {
                '{' => depth += 1,
                '}' => depth = depth.saturating_sub(1),
                _ => {}
            }
            depth > 0
        })
        .collect()
}

// ---------------------------------------------------------------------------
// JSON key lines
// ---------------------------------------------------------------------------

/// Line numbers of JSON object keys at depth 1 and 2, found by a string-aware
/// scan of the raw text (serde_json keeps no positions), plus the maximum
/// nesting depth.
pub(crate) mod json_lines {
    use std::collections::{HashMap, HashSet};

    /// `(top key, second key or "")` → 1-based line.
    #[derive(Debug, Default)]
    pub(super) struct KeyLines {
        lines: HashMap<(String, String), u32>,
        pub(super) max_depth: usize,
        /// The top keys that are there twice, or have a key twice.
        twice: HashSet<String>,
    }

    impl KeyLines {
        pub(super) fn twice(&self, top: &str) -> bool {
            self.twice.contains(top)
        }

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
        let mut twice = HashSet::new();
        let max_depth = walk(text, |path, line| {
            let (top, k) = match path {
                [k] => (k, String::new()),
                [top, k] => (top, k.clone()),
                _ => return,
            };
            if lines.insert((top.clone(), k), line).is_some() {
                twice.insert(top.clone());
            }
        });
        KeyLines {
            lines,
            max_depth,
            twice,
        }
    }

    /// The longest path that a caller of [`walk`] looks at.
    const MAX_PATH: usize = 5;

    /// Every object key that only objects enclose (no array on its path),
    /// with its key path from the root and 1-based line, in document order,
    /// by a string-aware scan of the raw text. Only paths of up to
    /// [`MAX_PATH`] keys. Returns the maximum nesting depth.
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
                            if stack.len() <= MAX_PATH && stack.iter().all(|f| f.object) {
                                crate::work::step(stack.len());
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
        // Two rows for the package that the folder has, by its own name.
        let of_folder = out
            .dependencies
            .iter()
            .filter(|d| d.coordinate.name == "the-lib" && internal_to(&out, d) == "lib");
        let keys: Vec<_> = of_folder.map(|d| d.raw_name.as_str()).collect();
        assert_eq!(keys, ["lib", "rel"]);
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
        let npm = Manager {
            of: BuildSystem::Npm,
            known: true,
            word: Word::Package,
            major: None,
            release: None,
            pre: false,
        };
        let takes = |globs: &[&str], rel: &str| {
            let globs: Vec<String> = globs.iter().map(|g| (*g).to_string()).collect();
            let parts: Vec<Vec<char>> = rel.split('/').map(|s| s.chars().collect()).collect();
            let mut work = Work::new(MAX_STEPS);
            Globs::new(&globs)
                .takes(rel, &parts, npm, &mut work)
                .unwrap()
        };
        let skip = ["packages/*", "!packages/skip"];
        assert_eq!(takes(&skip, "packages/a"), Member::Yes);
        assert_eq!(takes(&skip, "packages/skip"), Member::No);
        assert_eq!(takes(&["!packages/skip"], "packages/a"), Member::No);
        assert_eq!(takes(&["!!packages/*"], "packages/a"), Member::Yes);
        let hostile = "*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*b";
        assert_eq!(takes(&[hostile], &"a".repeat(200)), Member::No);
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

    /// The packages of a submodule are not in the tree, and npm finds them
    /// where the submodule is checked out: a lockfile above one that a glob
    /// can name is not reported as read.
    #[test]
    fn a_submodule_that_can_be_a_member_leaves_the_lockfile_in_doubt() {
        use crate::facts::locks::StartsState;
        let lock = r#"{"lockfileVersion":3,"packages":{
            "":{"dependencies":{"a":"1"}},
            "node_modules/a":{"version":"1.2.0"},
            "node_modules/p":{"resolved":"p","link":true},
            "p":{"version":"1.0.0"}}}"#;
        let run_with = |globs: &str, submodule: Option<&str>| {
            let root = format!(r#"{{"workspaces":[{globs}],"dependencies":{{"a":"1"}}}}"#);
            let files = [
                file("package.json", &root),
                file("p/package.json", r#"{"name":"p","version":"1.0.0"}"#),
                file("package-lock.json", lock),
            ];
            let gitlinks: Vec<crate::parser::Gitlink> = submodule
                .iter()
                .map(|path| crate::parser::Gitlink {
                    path: path.to_string(),
                    is_text: true,
                    commit: "c".repeat(40),
                })
                .collect();
            let out = JsParser.parse(&ParseInput {
                snapshot: &snapshot(),
                files: &files,
                unread: &[],
                gitlinks: &gitlinks,
                symlinks: &[],
                superproject_url: "",
                limits: &Limits::DEFAULT,
            });
            let gone = crate::model::not_in_full::MEMBER;
            let noted = out.diagnostics.iter().any(|d| d.message == gone);
            (noted, out.locks[0].modules[0].state == StartsState::Read)
        };
        let (read, doubt) = ((false, true), (true, false));
        let globs = r#""p","packages/*""#;
        assert_eq!(run_with(globs, None), read);
        assert_eq!(run_with(globs, Some("packages/sub")), doubt);
        assert_eq!(run_with(globs, Some("packages")), doubt);
        assert_eq!(
            run_with(r#""p","packages/sub/x""#, Some("packages/sub")),
            doubt
        );
        assert_eq!(run_with(globs, Some("third/sub")), read);
        assert_eq!(run_with(r#""p","**""#, Some("node_modules/sub")), read);
        let without = r#""p","packages/*","!packages/sub""#;
        assert_eq!(run_with(without, Some("packages/sub")), read);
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
        let rc = "nodeLinker: node-modules\nlogFilters: [\n  a\n]\n";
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
                // Only pnpm has a `pnpm-workspace.yaml`.
                let sure = sure || (name == "word" && files[0].0 == "pnpm-workspace.yaml");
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

    /// A package from a folder has the name that its own manifest gives. Where
    /// that is not read, and for a repository or an archive, the package is not
    /// known.
    #[test]
    fn a_package_from_elsewhere_has_the_name_it_gives_itself() {
        for (spec, name, sure) in [
            ("file:../odd", "real", true),
            ("link:../odd", "real", true),
            ("portal:../odd/", "real", true),
            ("../odd", "real", true),
            ("file:../same", "x", true),
            ("file:../unnamed", "x", false),
            ("file:../gone", "x", false),
            ("file:../../../out", "x", false),
            ("file:x-1.0.0.tgz", "x", false),
            ("https://h.invalid/x.tgz", "x", false),
            ("git+https://h.invalid/o/x.git", "x", false),
            ("github:o/x", "x", false),
            ("o/x", "x", false),
            ("exec:./x.js", "x", false),
            ("^1.0.0", "x", true),
        ] {
            let user = format!(r#"{{"dependencies": {{"x": "{spec}"}}}}"#);
            let out = run(&[
                ("app/package.json", &user),
                ("odd/package.json", r#"{"name": "real"}"#),
                ("same/package.json", r#"{"name": "x"}"#),
                ("unnamed/package.json", "{}"),
            ]);
            assert_eq!(out.dependencies[0].coordinate.name, name, "{spec}");
            assert_eq!(out.dependencies[0].raw_name, "x", "{spec}");
            let want = if sure {
                vec![]
            } else {
                vec!["app/package.json"]
            };
            assert_eq!(noted(&out), want, "{spec}");
        }
        // Only yarn knows `patch:`.
        for (manager, sure) in [("yarn@4.1.0", true), ("npm@10.0.0", false)] {
            let user = format!(
                r#"{{"packageManager": "{manager}", "dependencies": {{"x": "patch:y@npm%3A1.0.0#./y.patch"}}}}"#
            );
            let out = run(&[("package.json", &user)]);
            assert_eq!(out.dependencies[0].coordinate.name, "y", "{user}");
            assert_eq!(noted(&out).is_empty(), sure, "{user}");
        }
    }

    /// An override replaces the whole specifier: over an alias it is again the
    /// package of the key. Each line is what the tool was seen to install, for
    /// a member and for the root; `?` where that is not settled.
    #[test]
    fn an_override_over_an_alias_is_what_each_tool_installs() {
        const NPM: &str = "npm@10.9.0";
        const PNPM: &str = "pnpm@10.0.0";
        const YARN: &str = "yarn@4.1.0";
        const OLD: &str = "yarn@1.22.22";
        const ALIAS: &str = "npm:b@^1";
        for (manager, field, over, spec, member, root) in [
            (NPM, "overrides", r#""a": "1.1.0""#, ALIAS, "a", "b ?"),
            (NPM, "overrides", r#""a": "npm:c@^1""#, ALIAS, "c ?", "b ?"),
            (NPM, "overrides", r#""a": "npm:c@^1""#, "^1", "c ?", "a ?"),
            (NPM, "overrides", r#""a@^1": "1.1.0""#, ALIAS, "b ?", "b ?"),
            (
                NPM,
                "overrides",
                r#""m": {"a": "1.1.0"}"#,
                ALIAS,
                "b ?",
                "b ?",
            ),
            (NPM, "overrides", r#""b": "1.0.0""#, ALIAS, "b ?", "b"),
            (NPM, "overrides", r#""a": "npm:b@1.0.0""#, ALIAS, "b ?", "b"),
            (NPM, "overrides", r#""a": "$z""#, ALIAS, "c ?", "b ?"),
            (NPM, "overrides", r#""a": "$gone""#, ALIAS, "b ?", "b ?"),
            (NPM, "resolutions", r#""a": "1.1.0""#, ALIAS, "b ?", "b"),
            (PNPM, "pnpm", r#""a": "1.1.0""#, ALIAS, "a", "a"),
            (PNPM, "pnpm", r#""a": "npm:c@^1""#, "^1", "c", "c"),
            (PNPM, "pnpm", r#""a": "catalog:""#, ALIAS, "d", "d"),
            (PNPM, "pnpm", r#""a": "-""#, ALIAS, "b ?", "b ?"),
            (PNPM, "pnpm", r#""m>a": "1.1.0""#, ALIAS, "b ?", "b"),
            (PNPM, "pnpm", r#""a": 1"#, ALIAS, "b ?", "b ?"),
            (PNPM, "resolutions", r#""a": "1.1.0""#, ALIAS, "a", "a"),
            (PNPM, "overrides", r#""a": "1.1.0""#, ALIAS, "b", "b"),
            (YARN, "resolutions", r#""a": "1.1.0""#, ALIAS, "a", "a"),
            (YARN, "resolutions", r#""a": "next""#, ALIAS, "a", "a"),
            (YARN, "resolutions", r#""m/a": "1.1.0""#, ALIAS, "b ?", "b"),
            (YARN, "overrides", r#""a": "1.1.0""#, ALIAS, "b", "b"),
            (OLD, "resolutions", r#""a": "1.1.0""#, ALIAS, "a", "b ?"),
            (OLD, "resolutions", r#""a": "npm:c@^1""#, ALIAS, "c", "b ?"),
            (OLD, "resolutions", r#""a": "next""#, ALIAS, "b ?", "b ?"),
            (
                "bun@1.2.0",
                "overrides",
                r#""a": "1.1.0""#,
                ALIAS,
                "b ?",
                "b ?",
            ),
            ("", "overrides", r#""a": "1.1.0""#, ALIAS, "b ?", "b ?"),
        ] {
            let over = match field {
                "pnpm" => format!(r#""pnpm": {{"overrides": {{{over}}}}}"#),
                field => format!(r#""{field}": {{{over}}}"#),
            };
            let deps = |root: bool| {
                let spec = if root { spec } else { "1" };
                let key = if root { "a" } else { "o" };
                format!(
                    r#""devDependencies": {{"z": "npm:c@1"}}, "dependencies": {{"{key}": "{spec}"}}"#
                )
            };
            let catalog = "packages: ['m']\ncatalog:\n  a: npm:d@1\n";
            for (at_root, want) in [(false, member), (true, root)] {
                let top = format!(
                    r#"{{"packageManager": "{manager}", "workspaces": ["m"], {over}, {}}}"#,
                    deps(at_root)
                );
                let of_member = match at_root {
                    true => r#"{"name": "m"}"#.to_string(),
                    false => format!(r#"{{"name": "m", "dependencies": {{"a": "{spec}"}}}}"#),
                };
                let mut files = vec![
                    ("package.json", top.as_str()),
                    ("m/package.json", of_member.as_str()),
                ];
                if manager == PNPM {
                    files.push(("pnpm-workspace.yaml", catalog));
                }
                let out = run(&files);
                let path = files[usize::from(!at_root)].0;
                let mut rows = out.dependencies.iter();
                let row = rows.find(|d| d.raw_name == "a").unwrap();
                let open = out.diagnostics.iter().any(|d| {
                    [not_in_full::ELSEWHERE, not_in_full::ENTRY].contains(&d.message.as_str())
                        && d.provenance.path == path
                        && d.provenance.line.is_none()
                });
                let got = format!("{}{}", row.coordinate.name, if open { " ?" } else { "" });
                assert_eq!(got, want, "{top} {of_member}");
            }
        }
        // The same from a `pnpm-workspace.yaml`, and to a package of the
        // repository.
        let out = run(&[
            (
                "package.json",
                r#"{"packageManager": "pnpm@10.5.1", "dependencies": {"a": "npm:b@1"}}"#,
            ),
            ("m/package.json", r#"{"name": "a"}"#),
            (
                "pnpm-workspace.yaml",
                "packages: ['m']\noverrides:\n  a: 1.1.0\n",
            ),
            ("pnpm-lock.yaml", "lockfileVersion: '9.0'\n"),
        ]);
        let row = &out.dependencies[0];
        assert_eq!((row.coordinate.name.as_str(), noted(&out)), ("a", vec![]));
        assert_eq!(internal_to(&out, row), "m");
    }

    /// pnpm reads the overrides in a `pnpm-workspace.yaml` from 10.5.1 on, as
    /// a run of each of these versions shows. Where the repository does not
    /// give the version, it may be either.
    #[test]
    fn an_older_pnpm_does_not_read_the_overrides_of_its_workspace_file() {
        for (manager, want) in [
            ("pnpm@7.33.7", "a"),
            ("pnpm@8.15.9", "a"),
            ("pnpm@9.15.9", "a"),
            ("pnpm@10.0.0", "a"),
            ("pnpm@10.4.1", "a"),
            ("pnpm@10.5.0", "a"),
            ("pnpm@10.5.0+sha512.10a", "a"),
            ("pnpm@10.5.1", "b"),
            ("pnpm@10.5.2+sha512.1a", "b"),
            ("pnpm@10.28.0", "b"),
            ("pnpm@11.0.0", "b"),
            ("pnpm@12.0.0", "b"),
            ("pnpm@9", "a"),
            ("pnpm@10", "a ?"),
            ("pnpm@10.5", "a ?"),
            ("pnpm@10.x.1", "a ?"),
            ("pnpm@^10.6.0", "a ?"),
            ("pnpm@latest", "a ?"),
            ("pnpm@", "a ?"),
            ("", "a ?"),
        ] {
            let top = format!(r#"{{"packageManager": "{manager}"}}"#);
            let files = [
                ("package.json", top.as_str()),
                ("m/package.json", r#"{"dependencies": {"a": "^1"}}"#),
                (
                    "pnpm-workspace.yaml",
                    "packages: ['m']\noverrides:\n  a: npm:b@1.0.0\n",
                ),
                ("pnpm-lock.yaml", "lockfileVersion: '9.0'\n"),
            ];
            assert_eq!(named_row(&files, "m/package.json", "a"), want, "{manager}");
        }
    }

    /// Up to version 10 of pnpm one override in the manifest of the root takes
    /// the place of all in its `pnpm-workspace.yaml`, for whatever package it
    /// is. That holds for each release from 10.5.1 to 10.34.10, as a run of
    /// each shows, and changed before the release of 11.0.0.
    #[test]
    fn an_override_in_the_manifest_takes_the_place_of_those_in_the_workspace_file() {
        const OLD: &str = r#""pnpm": {"overrides": {"z": "1.0.0"}}"#;
        const RES: &str = r#""resolutions": {"z": "1.0.0"}"#;
        const SAME: &str = r#""resolutions": {"a": "npm:c@1.0.0"}"#;
        const NPM: &str = r#""overrides": {"z": "1.0.0"}"#;
        const NONE: &str = r#""pnpm": {"overrides": {}}, "resolutions": {}"#;
        const OTHER: &str = r#""pnpm": {"onlyBuiltDependencies": ["z"]}"#;
        for (manager, manifest, want) in [
            ("pnpm@10.5.1", OLD, "a"),
            ("pnpm@10.5.1", RES, "a"),
            ("pnpm@10.5.1", SAME, "c"),
            ("pnpm@10.5.1", NPM, "b"),
            ("pnpm@10.5.1", NONE, "b"),
            ("pnpm@10.5.1", OTHER, "b"),
            ("pnpm@10.34.10", OLD, "a"),
            ("pnpm@10.34.10", RES, "a"),
            ("pnpm@10.34.10", SAME, "c"),
            ("pnpm@10.14.0-0", OLD, "a"),
            ("pnpm@10.14.0-0", NONE, "b"),
            ("pnpm@10.5.0", OLD, "a"),
            ("pnpm@9.15.9", SAME, "c"),
            // Before 10.5.1 or after it, none of them counts.
            ("pnpm@10", OLD, "a"),
            ("pnpm@11.0.0", OLD, "b"),
            ("pnpm@11.0.0", RES, "b"),
            ("pnpm@11.0.0", SAME, "b"),
            ("pnpm@11.0.0+sha512.1-a", SAME, "b"),
            ("pnpm@12.31.0", SAME, "b"),
            // On the way to 11.0.0 it was both.
            ("pnpm@11.0.0-alpha.16", OLD, "a ?"),
            ("pnpm@11.0.0-rc.5", SAME, "a ?"),
            ("pnpm@11.0.0-rc.5", NONE, "b"),
            ("pnpm@11.1.0-rc.5", SAME, "b"),
            ("pnpm@latest", OLD, "a ?"),
        ] {
            let top = format!(r#"{{"packageManager": "{manager}", {manifest}}}"#);
            let files = [
                ("package.json", top.as_str()),
                ("m/package.json", r#"{"dependencies": {"a": "^1"}}"#),
                (
                    "pnpm-workspace.yaml",
                    "packages: ['m']\noverrides:\n  a: npm:b@1.0.0\n",
                ),
            ];
            let row = named_row(&files, "m/package.json", "a");
            assert_eq!(row, want, "{manager} {manifest}");
        }
        // That of a member does not count.
        let member = format!(r#"{{"dependencies": {{"a": "^1"}}, {OLD}}}"#);
        let files = [
            ("package.json", r#"{"packageManager": "pnpm@10.20.0"}"#),
            ("m/package.json", member.as_str()),
            (
                "pnpm-workspace.yaml",
                "packages: ['m']\noverrides:\n  a: npm:b@1.0.0\n",
            ),
        ];
        assert_eq!(named_row(&files, "m/package.json", "a"), "b");
    }

    /// Before the release of 11.0.0 pnpm stopped reading the overrides of the
    /// manifest: the alphas read them and the betas do not, as a run of
    /// 11.0.0-alpha.0 to 11.0.0-rc.5 shows. The workspace file has none here.
    #[test]
    fn the_overrides_of_the_manifest_are_open_for_pnpm_11_before_its_release() {
        for set in [
            r#""pnpm": {"overrides": {"a": "npm:b@1.0.0"}}"#,
            r#""resolutions": {"a": "npm:b@1.0.0"}"#,
        ] {
            for (version, want) in [
                ("10.34.10", "b"),
                ("11.0.0-alpha.0", "a ?"),
                ("11.0.0-alpha.16", "a ?"),
                ("11.0.0-beta.0", "a ?"),
                ("11.0.0-rc.5", "a ?"),
                ("11.0.0", "a"),
            ] {
                let top = format!(r#"{{"packageManager": "pnpm@{version}", {set}}}"#);
                let files = [
                    ("package.json", top.as_str()),
                    ("pnpm-workspace.yaml", "packages: ['m']\n"),
                    ("m/package.json", r#"{"dependencies": {"a": "1.0.0"}}"#),
                ];
                let row = named_row(&files, "m/package.json", "a");
                assert_eq!(row, want, "{version} {set}");
            }
        }
    }

    /// Two overrides that do not agree.
    #[test]
    fn two_overrides_of_one_package_are_not_certain() {
        for (other, want) in [("1.1.0", vec![]), ("npm:c@1", vec!["package.json"; 2])] {
            let top = format!(
                r#"{{"packageManager": "pnpm@10.0.0", "dependencies": {{"a": "^1"}}, "pnpm": {{"overrides": {{"a": "1.0.0"}}}}, "resolutions": {{"a": "{other}"}}}}"#
            );
            assert_eq!(noted(&run(&[("package.json", &top)])), want, "{top}");
        }
    }

    /// npm and yarn 1 give two members one package for the same key, although
    /// they name different ones.
    #[test]
    fn one_key_for_two_packages_is_not_certain_with_npm_and_yarn_1() {
        const ALIAS: &str = "npm:b@^1";
        for (manager, top, member, sure) in [
            ("npm@10.9.0", "npm:c@1", ALIAS, false),
            // As another package may bring the real `a`.
            ("npm@10.9.0", "npm:b@1.1.0", ALIAS, false),
            ("yarn@1.22.22", "npm:b@1.1.0", ALIAS, true),
            ("npm@10.9.0", "^2", "^1", true),
            ("npm@10.9.0", ALIAS, "^1", false),
            ("npm@10.9.0", "file:./f", ALIAS, false),
            ("yarn@1.22.22", ALIAS, "^1", false),
            ("yarn@4.1.0", ALIAS, "^1", true),
            ("pnpm@10.0.0", "npm:c@1", ALIAS, true),
        ] {
            let top = format!(
                r#"{{"packageManager": "{manager}", "workspaces": ["m"], "dependencies": {{"a": "{top}"}}}}"#
            );
            let member = format!(r#"{{"name": "m", "dependencies": {{"a": "{member}"}}}}"#);
            let out = run(&[
                ("package.json", &top),
                ("m/package.json", &member),
                ("f/package.json", r#"{"name": "a"}"#),
            ]);
            assert_eq!(noted(&out).is_empty(), sure, "{top}");
        }
    }

    /// Without the name of the tool, two files with the same entry agree only
    /// when both are read for certain.
    #[test]
    fn an_entry_of_two_files_is_sure_when_both_are() {
        let user = r#"{"dependencies": {"x": "catalog:"}}"#;
        for (other, sure) in [
            ("npm:b@1", true),
            ("npm:b@1\n  x: npm:b@1", false),
            ("npm:c@1", false),
        ] {
            let rc = format!("catalog:\n  x: {other}\n");
            let out = run(&[
                ("package.json", user),
                ("pnpm-workspace.yaml", "catalog:\n  x: npm:b@1\n"),
                (".yarnrc.yml", &rc),
            ]);
            assert_eq!(noted(&out).is_empty(), sure, "{rc}");
        }
    }

    /// Settings in a shape that is not known may hold anything.
    #[test]
    fn settings_in_another_shape_are_noted() {
        let member = r#"{"name": "m"}"#;
        for body in [r#""x""#, "1", r#"["b"]"#] {
            let top = format!(
                r#"{{"workspaces": ["a"], "packageExtensions": {{"m": {{"dependencies": {body}}}}}}}"#
            );
            let out = run(&[("package.json", &top), ("a/package.json", member)]);
            assert_eq!(noted(&out), ["a/package.json"], "{top}");
        }
        for (yaml, want) in [
            ("packageExtensions:\n  m: *more\n", vec!["a/package.json"]),
            ("packageExtensions:\n  m:\n", vec![]),
            // An entry of a catalog or an override is judged where it counts;
            // a config dependency has its row from here.
            ("catalog:\n  x: *v\n", vec![]),
            (
                "configDependencies:\n  x: *v\n",
                vec!["pnpm-workspace.yaml"],
            ),
            ("overrides:\n  x: &v 1.0.0\n", vec!["pnpm-workspace.yaml"]),
            ("overrides:\n  x: 1.0.0\n", vec![]),
            (
                "overrides:\n  x: 1.1.0\n  x: 1.0.0\n",
                vec!["pnpm-workspace.yaml"],
            ),
            ("include:\n  ./o.yaml: []\n", vec!["pnpm-workspace.yaml"]),
            ("include:\n  ./o.yaml: ['']\n", vec!["pnpm-workspace.yaml"]),
            (
                "include:\n  ./o.yaml: ['over*']\n",
                vec!["pnpm-workspace.yaml"],
            ),
            ("include:\n  ./o.yaml: [other]\n", vec![]),
        ] {
            let yaml = format!("packages: ['a']\n{yaml}");
            let out = run(&[
                ("package.json", "{}"),
                ("a/package.json", member),
                ("pnpm-workspace.yaml", &yaml),
            ]);
            assert_eq!(noted(&out), want, "{yaml}");
        }
    }

    /// An entry of a list that goes on in the next line.
    #[test]
    fn a_member_that_goes_on_in_the_next_line_is_noted() {
        for (list, want) in [
            ("packages:\n  - a\n", vec![]),
            ("packages:\n  - a\n      b\n", vec!["pnpm-workspace.yaml"]),
        ] {
            let out = run(&[
                ("package.json", "{}"),
                ("a/package.json", "{}"),
                ("pnpm-workspace.yaml", list),
            ]);
            assert_eq!(noted(&out), want, "{list}");
        }
    }

    /// An override by an entry of a catalog that is not certain.
    #[test]
    fn an_override_by_an_open_entry_is_noted() {
        for (entry, kept) in [
            ("1.0.0", true),
            ("1.0.0\n  a: 1.0.0", false),
            ("npm:b@1", false),
        ] {
            let ws = format!("catalog:\n  a: {entry}\noverrides:\n  a: 'catalog:'\n");
            let out = run(&[("package.json", "{}"), ("pnpm-workspace.yaml", &ws)]);
            assert_eq!(noted(&out).is_empty(), kept, "{ws}");
        }
    }

    /// The same key twice, and a text that goes on or starts in an odd way.
    #[test]
    fn a_key_that_is_there_twice_or_goes_on_is_odd() {
        let user = r#"{"dependencies": {"x": "catalog:"}}"#;
        for (text, sure) in [
            ("catalog:\n  x: npm:b@1\n  y: 1\n", true),
            ("catalog:\n  x: npm:b@1\n  x: npm:b@1\n", false),
            ("catalog: {x: 'npm:b@1', y: 1}\n", true),
            ("catalog: {x: 'npm:b@1', x: 'npm:b@1'}\n", false),
            ("catalog:\n  x: npm:b@1\n    2\n", false),
            ("catalog:\n  x: 'npm:b@1'\n    2\n", false),
            ("catalog: {x: %npm:b@1}\n", false),
            ("catalog:\n  x: `npm:b@1\n", false),
        ] {
            let out = run(&[("package.json", user), ("pnpm-workspace.yaml", text)]);
            assert_eq!(noted(&out).is_empty(), sure, "{text}");
        }
    }

    /// `name`, or `name ?` when the file is noted, of the row `raw` in `path`.
    fn named_row(files: &[(&str, &str)], path: &str, raw: &str) -> String {
        let out = run(files);
        let row = out
            .dependencies
            .iter()
            .find(|d| d.raw_name == raw && d.provenance.path == path)
            .unwrap();
        let open = noted(&out).contains(&path);
        format!("{}{}", row.coordinate.name, if open { " ?" } else { "" })
    }

    const TOOLS: [&str; 5] = [
        "npm@10.9.0",
        "yarn@1.22.22",
        "bun@1.4.0",
        "pnpm@10.0.0",
        "yarn@4.1.0",
    ];

    /// The version of a member is enough for npm, yarn 1 and bun to take it
    /// for a key that has its name.
    #[test]
    fn a_member_with_the_name_of_a_key_can_take_its_place() {
        for (tool, want) in TOOLS.into_iter().zip(["b ?", "b ?", "b ?", "b", "b"]) {
            for spec in ["npm:b@^2", "file:../f"] {
                let top = format!(r#"{{"packageManager": "{tool}", "workspaces": ["m", "a"]}}"#);
                let member = format!(r#"{{"dependencies": {{"a": "{spec}"}}}}"#);
                let files = [
                    ("package.json", top.as_str()),
                    ("pnpm-workspace.yaml", "packages: ['m', 'a']\n"),
                    ("a/package.json", r#"{"name": "a", "version": "2.0.0"}"#),
                    ("f/package.json", r#"{"name": "b"}"#),
                    ("m/package.json", member.as_str()),
                ];
                let files = match tool.starts_with("pnpm") {
                    true => files.to_vec(),
                    false => files
                        .iter()
                        .filter(|f| f.0 != "pnpm-workspace.yaml")
                        .copied()
                        .collect(),
                };
                assert_eq!(
                    named_row(&files, "m/package.json", "a"),
                    want,
                    "{tool} {spec}"
                );
            }
        }
    }

    #[test]
    fn one_key_for_two_packages_is_not_certain_with_bun_or_an_unknown_tool() {
        for (tool, sure) in [
            ("bun@1.4.0", false),
            ("", false),
            ("pnpm@10.0.0", true),
            ("yarn@4.1.0", true),
        ] {
            let top = format!(
                r#"{{"packageManager": "{tool}", "workspaces": ["m", "n"], "catalog": {{"a": "npm:b@^2"}}}}"#
            );
            for spec in ["npm:b@^2", "catalog:"] {
                let n = format!(r#"{{"dependencies": {{"a": "{spec}"}}}}"#);
                let mut files = vec![
                    ("package.json", top.as_str()),
                    ("m/package.json", r#"{"dependencies": {"a": "^2"}}"#),
                    ("n/package.json", n.as_str()),
                ];
                let catalog = "packages: ['m', 'n']\ncatalog:\n  a: npm:b@^2\n";
                if tool.starts_with("pnpm") {
                    files.push(("pnpm-workspace.yaml", catalog));
                }
                if tool.starts_with("yarn") {
                    files.push((".yarnrc.yml", "catalog:\n  a: npm:b@^2\n"));
                }
                let want = if sure {
                    vec![]
                } else {
                    vec!["m/package.json", "n/package.json"]
                };
                assert_eq!(noted(&run(&files)), want, "{tool} {spec}");
            }
        }
    }

    /// npm can give an alias of a member the real package of that name when
    /// another package brings it. The lockfile says which one it is.
    #[test]
    fn an_alias_of_a_member_is_certain_with_the_lockfile_of_npm() {
        let top = r#"{"packageManager": "npm@10.9.0", "workspaces": ["m"], "dependencies": {"z": "npm:b@^2"}}"#;
        let member = r#"{"name": "m", "dependencies": {"a": "npm:b@^2"}}"#;
        let lock = |spec: &str, name: &str| {
            format!(
                r#"{{"lockfileVersion": 3, "packages": {{"": {{"workspaces": ["m"]}}, "m": {{"dependencies": {{"a": "{spec}"}}}}, "node_modules/a": {{{name}"version": "2.0.0"}}}}}}"#
            )
        };
        for (lock, want) in [
            (None, "b ?"),
            (Some(lock("npm:b@^2", r#""name": "b", "#)), "b"),
            (Some(lock("npm:b@^2", "")), "b ?"),
            (Some(lock("^2", r#""name": "b", "#)), "b ?"),
        ] {
            let mut files = vec![("package.json", top), ("m/package.json", member)];
            files.extend(lock.as_deref().map(|l| ("package-lock.json", l)));
            assert_eq!(named_row(&files, "m/package.json", "a"), want, "{lock:?}");
            assert_eq!(named_row(&files, "package.json", "z"), "b", "{lock:?}");
        }
    }

    /// What the root changes counts for the folders that its patterns name.
    /// What each tool takes in was tried.
    #[test]
    fn an_override_counts_for_every_member_that_a_pattern_names() {
        const NO: &str = "a";
        const YES: &str = "b";
        const OPEN: &str = "a ?";
        let of = |tool: &str, globs: &str, dir: &str| {
            let pnpm = tool.starts_with("pnpm");
            let top = match pnpm {
                true => format!(r#"{{"packageManager": "{tool}"}}"#),
                false => format!(
                    r#"{{"packageManager": "{tool}", "workspaces": [{globs}], "overrides": {{"a": "npm:b@1"}}, "resolutions": {{"a": "npm:b@1"}}}}"#
                ),
            };
            let ws = format!("packages: [{globs}]\noverrides:\n  a: npm:b@1\n");
            let path = format!("{dir}/package.json");
            let mut files = vec![
                ("package.json", top.as_str()),
                (path.as_str(), r#"{"dependencies": {"a": "^1"}}"#),
            ];
            if pnpm {
                files.push(("pnpm-workspace.yaml", ws.as_str()));
            }
            named_row(&files, &path, "a")
        };
        for (globs, dir, want) in [
            (r#""p/*""#, "p/m", YES),
            (r#""p/*""#, "p/.m", NO),
            (r#""p/**""#, "p/.m/x", NO),
            (r#""p/.*""#, "p/.m", YES),
            (r#""p/{m,n}""#, "p/m", YES),
            (r#""p/{m,n}""#, "p/o", NO),
            (r#""{p,q}/*""#, "q/m", YES),
            (r#""p/{m,{n,o}}""#, "p/o", YES),
            (r#""p/[mn]""#, "p/m", YES),
            (r#""p/[mn]""#, "p/o", NO),
            (r#""p/[a-m]""#, "p/c", YES),
            (r#""p/[a-m]""#, "p/z", NO),
            (r#""p/{m,x/y}""#, "p/x/y", YES),
            // The tools do not agree on these.
            (r#""p/[!m]""#, "p/n", OPEN),
            (r#""p/[!m]""#, "q/n", NO),
            (r#""p/a{1..2}""#, "p/a1", OPEN),
            (r#""p/a{1..2}""#, "q/a1", NO),
            (r#""p/@(m|n)""#, "p/m", OPEN),
            (r#""p/!(m)""#, "p/n", OPEN),
            (r#""/p/m""#, "p/m", OPEN),
        ] {
            for tool in ["npm@10.9.0", "pnpm@10.5.1", "yarn@4.1.0"] {
                // Without a lockfile an alias is not certain with npm.
                let want = match tool.starts_with("npm") && want == YES {
                    true => "b ?",
                    false => want,
                };
                assert_eq!(of(tool, globs, dir), want, "{tool} {globs} {dir}");
            }
        }
        // What `!` leaves out depends on the tool and on the order.
        let (last, first) = (r#""p/*", "!p/m""#, r#""!p/m", "p/*""#);
        let again = r#""p/*", "!p/m", "p/m""#;
        for (tool, globs, want) in [
            ("npm@10.9.0", last, NO),
            ("npm@10.9.0", again, YES),
            ("npm@10.9.0", first, OPEN),
            ("pnpm@10.5.1", last, NO),
            ("pnpm@10.5.1", again, NO),
            ("pnpm@10.5.1", first, NO),
            ("yarn@4.1.0", again, NO),
            ("yarn@1.22.22", last, YES),
            ("yarn@1.22.22", first, YES),
        ] {
            let open = |want: &str| match tool.starts_with("npm") && want == YES {
                true => "b ?".to_string(),
                false => want.to_string(),
            };
            assert_eq!(of(tool, globs, "p/m"), open(want), "{tool} {globs}");
            assert_eq!(of(tool, globs, "p/n"), open(YES), "{tool} {globs}");
        }
    }

    /// A folder that two workspaces take in is installed with one of them.
    #[test]
    fn a_member_of_two_workspaces_can_have_the_override_of_either() {
        for (outer, inner, want) in [
            (r#""a": "npm:b@1""#, r#""z": "1""#, "a ?"),
            (r#""z": "1""#, r#""a": "npm:b@1""#, "a ?"),
            (r#""z": "1""#, r#""z": "2""#, "a"),
        ] {
            let top = format!(
                r#"{{"packageManager": "yarn@4.1.0", "workspaces": ["p/*"], "resolutions": {{{outer}}}}}"#
            );
            let mid = format!(
                r#"{{"packageManager": "yarn@4.1.0", "workspaces": ["s"], "resolutions": {{{inner}}}}}"#
            );
            let files = [
                ("package.json", top.as_str()),
                ("p/m/package.json", mid.as_str()),
                ("p/m/s/package.json", r#"{"dependencies": {"a": "^1"}}"#),
            ];
            assert_eq!(
                named_row(&files, "p/m/s/package.json", "a"),
                want,
                "{top} {mid}"
            );
        }
    }

    /// The search for the workspaces of a package has a limit. Wherever it
    /// ends, the answer is the whole one, or the workspace is noted and the
    /// package that its root can change is not certain.
    #[test]
    fn a_search_for_a_workspace_that_ends_early_is_said() {
        let root = r#"{"packageManager": "yarn@4.1.0", "workspaces": ["q/*", "**/[a-c]?*"],
                       "resolutions": {"a": "npm:b@1"}}"#;
        let member = r#"{"dependencies": {"a": "^1"}}"#;
        let files = [("package.json", root), ("p/bcd/package.json", member)];
        let at = |steps: usize| {
            crate::globs::MOST.set(steps);
            let is_cap = |d: &Diagnostic| {
                d.code == DiagCode::CountCap && d.provenance.path == "package.json"
            };
            let said = run(&files).diagnostics.iter().any(is_cap);
            let row = named_row(&files, "p/bcd/package.json", "a");
            crate::globs::MOST.set(usize::MAX);
            (said, row)
        };
        assert_eq!(at(usize::MAX), (false, "b".to_string()));
        let mut cut = 0;
        for steps in 0..200 {
            match at(steps) {
                (true, row) => {
                    cut += 1;
                    assert!(row.ends_with('?'), "{steps}: {row}");
                }
                (false, row) => assert_eq!(row, "b", "{steps}"),
            }
        }
        assert!((5..200).contains(&cut), "{cut}");
    }

    /// Overrides inside of others do not hide the one that counts, wherever
    /// it is written.
    #[test]
    fn overrides_below_other_packages_do_not_hide_one_for_all() {
        let nested: Vec<String> = (0..9)
            .map(|i| format!(r#""x{i}": {{"a": "npm:c@1"}}"#))
            .collect();
        let nested = nested.join(", ");
        for (tool, more, want) in [
            ("npm@10.9.0", r#""a": "npm:b@1""#, "a ?"),
            ("npm@10.9.0", r#""q": "1""#, "a ?"),
            ("pnpm@10.0.0", r#""q": "1""#, "b"),
            ("yarn@4.1.0", r#""q": "1""#, "b"),
        ] {
            let field = if tool.starts_with("npm") {
                r#""pnpm": {"overrides": {"a": "npm:z@1"}}"#
            } else {
                r#""pnpm": {"overrides": {"a": "npm:b@1"}}, "resolutions": {"a": "npm:b@1"}"#
            };
            let top = format!(
                r#"{{"packageManager": "{tool}", "workspaces": ["m"], "overrides": {{{nested}, {more}}}, {field}}}"#
            );
            let mut files = vec![
                ("package.json", top.as_str()),
                ("m/package.json", r#"{"dependencies": {"a": "^1"}}"#),
            ];
            if tool.starts_with("pnpm") {
                files.push(("pnpm-workspace.yaml", "packages: ['m']\n"));
            }
            assert_eq!(named_row(&files, "m/package.json", "a"), want, "{tool}");
        }
    }

    /// An override below a package changes what that package declares, and
    /// that has rows only when it is one of the repository.
    #[test]
    fn an_override_below_a_package_concerns_that_package() {
        for (tool, field, over) in [
            (
                "pnpm@10.0.0",
                "pnpm",
                r#"{"overrides": {"other>a@>=3": "-"}}"#,
            ),
            (
                "pnpm@10.0.0",
                "pnpm",
                r#"{"overrides": {"other@1>a": "npm:b@1"}}"#,
            ),
            ("yarn@4.1.0", "resolutions", r#"{"other/a": "npm:b@1"}"#),
            (
                "yarn@1.22.22",
                "resolutions",
                r#"{"other/**/a": "npm:b@1"}"#,
            ),
            ("npm@10.9.0", "overrides", r#"{"other": {"a": "npm:b@1"}}"#),
            (
                "npm@10.9.0",
                "overrides",
                r#"{"q": {"other@1": {"a": "npm:b@1"}}}"#,
            ),
        ] {
            // npm and yarn 1 can use it for others too.
            let others = match tool.starts_with("npm") || tool.starts_with("yarn@1") {
                true => "a ?",
                false => "a",
            };
            for (name, want) in [("m", others), ("other", "a ?")] {
                let top = format!(
                    r#"{{"packageManager": "{tool}", "workspaces": ["m"], "{field}": {over}}}"#
                );
                let member = format!(r#"{{"name": "{name}", "dependencies": {{"a": "^3"}}}}"#);
                let mut files = vec![
                    ("package.json", top.as_str()),
                    ("m/package.json", member.as_str()),
                ];
                if tool.starts_with("pnpm") {
                    files.push(("pnpm-workspace.yaml", "packages: ['m']\n"));
                }
                assert_eq!(
                    named_row(&files, "m/package.json", "a"),
                    want,
                    "{tool} {over}"
                );
            }
        }
    }

    /// npm leaves a package alone that an override gives `*` or nothing.
    #[test]
    fn an_override_with_a_star_changes_nothing_for_npm() {
        for (tool, spec, want) in [
            ("npm@10.9.0", "*", "b"),
            ("npm@10.9.0", "", "b"),
            // The lockfile was written without it.
            ("npm@10.9.0", "1.x", "a ?"),
            ("", "*", "b ?"),
        ] {
            let top = format!(
                r#"{{"packageManager": "{tool}", "workspaces": ["m"], "overrides": {{"a": "{spec}"}}}}"#
            );
            let lock = r#"{"lockfileVersion": 3, "packages": {"m": {"dependencies": {"a": "npm:b@^1"}}, "node_modules/a": {"name": "b", "version": "1.0.0"}}}"#;
            let mut files = vec![
                ("package.json", top.as_str()),
                ("m/package.json", r#"{"dependencies": {"a": "npm:b@^1"}}"#),
            ];
            if !tool.is_empty() {
                files.push(("package-lock.json", lock));
            }
            assert_eq!(
                named_row(&files, "m/package.json", "a"),
                want,
                "{tool} {spec}"
            );
        }
    }

    /// The hooks of pnpm can change every dependency of the workspace.
    #[test]
    fn a_pnpmfile_is_noted_on_the_packages_that_it_governs() {
        let yaml = "packages: ['m']\n";
        let all = vec!["m/package.json", "package.json"];
        for (path, text, want) in [
            ("x", "", vec![]),
            (".pnpmfile.cjs", "", all.clone()),
            (".pnpmfile.mjs", "", all.clone()),
            ("pnpmfile.js", "", all.clone()),
            // Not that of the workspace.
            ("m/.pnpmfile.cjs", "", vec![]),
            (".npmrc", "node-linker=hoisted\n", vec![]),
            (".npmrc", "; pnpmfile=a.cjs\n", vec![]),
            (".npmrc", " pnpmfile = hooks/a.cjs\n", all.clone()),
            (".npmrc", "global-pnpmfile=a.cjs\n", all.clone()),
            (
                "pnpm-workspace.yaml",
                "packages: ['m']\npnpmfile: a.cjs\n",
                all.clone(),
            ),
            (
                "pnpm-workspace.yaml",
                "packages: ['m']\npnpmfile:\n  - a.cjs\n",
                all.clone(),
            ),
            (
                "pnpm-workspace.yaml",
                "packages: ['m']\nconfigDependencies:\n  pnpm-plugin-x: 1.0.0\n",
                all.clone(),
            ),
            (
                "pnpm-workspace.yaml",
                "packages: ['m']\nconfigDependencies:\n  '@o/pnpm-plugin-x': 1.0.0\n",
                all.clone(),
            ),
            (
                "pnpm-workspace.yaml",
                "packages: ['m']\nconfigDependencies:\n  x: 1.0.0\n",
                vec![],
            ),
        ] {
            let mut files = vec![
                ("package.json", "{}"),
                ("m/package.json", r#"{"dependencies": {"a": "1"}}"#),
                ("z/package.json", "{}"),
                (path, text),
            ];
            if path != "pnpm-workspace.yaml" {
                files.push(("pnpm-workspace.yaml", yaml));
            }
            let out = run(&files);
            let mut got = noted(&out);
            got.sort_unstable();
            assert_eq!(got, want, "{path} {text}");
        }
        // One that is there and not read may be anything.
        let snapshot = snapshot();
        for path in PNPMFILES {
            for (at, want) in [("", 1), ("other/", 0)] {
                let top = r#"{"packageManager": "pnpm@10.0.0", "dependencies": {"a": "1"}}"#;
                let out = JsParser.parse(&ParseInput {
                    snapshot: &snapshot,
                    files: &[file("package.json", top)],
                    unread: &[format!("{at}{path}")],
                    gitlinks: &[],
                    symlinks: &[],
                    superproject_url: "",
                    limits: &Limits::DEFAULT,
                });
                assert_eq!(noted(&out).len(), want, "{at}{path}");
            }
        }
        // So may a `.npmrc`, which can name such a file: a link, one that is too
        // large, and one that is no text. It is that of the workspace.
        let member = file("m/package.json", r#"{"dependencies": {"a": "1"}}"#);
        for (tool, at, want) in [
            ("pnpm@10.0.0", "", &["package.json", "m/package.json"][..]),
            ("pnpm@10.0.0", "m/", &[]),
            ("npm@10.9.0", "", &[]),
        ] {
            let top = format!(
                r#"{{"packageManager": "{tool}", "workspaces": ["m"], "dependencies": {{"a": "1"}}}}"#
            );
            let of = |unread: &[String], npmrc: Option<&[u8]>| {
                let mut files = vec![
                    file("package.json", &top),
                    member.clone(),
                    file("pnpm-workspace.yaml", yaml),
                ];
                files.extend(npmrc.map(|bytes| SourceFile {
                    bytes: bytes.to_vec(),
                    ..file(&format!("{at}.npmrc"), "")
                }));
                let out = JsParser.parse(&ParseInput {
                    snapshot: &snapshot,
                    files: &files,
                    unread,
                    gitlinks: &[],
                    symlinks: &[],
                    superproject_url: "",
                    limits: &Limits::DEFAULT,
                });
                let mut got: Vec<String> = noted(&out).iter().map(|p| p.to_string()).collect();
                got.sort_by_key(|p| p.len());
                got
            };
            assert_eq!(of(&[], None), [""; 0], "{tool}");
            assert_eq!(of(&[], Some(b"a=b\n")), [""; 0], "{tool}");
            assert_eq!(of(&[format!("{at}.npmrc")], None), want, "{tool} {at}");
            assert_eq!(of(&[], Some(b"# \xfc\n")), want, "{tool} {at}");
        }
        // Another tool does not read it.
        for (tool, want) in [("npm@10.9.0", 0), ("", 1)] {
            let top = format!(r#"{{"packageManager": "{tool}"}}"#);
            let files = [("package.json", top.as_str()), (".pnpmfile.cjs", "")];
            assert_eq!(noted(&run(&files)).len(), want, "{tool}");
        }
    }

    /// A plugin of yarn can change every dependency, by a hook with a known
    /// name.
    #[test]
    fn a_plugin_of_yarn_that_may_change_a_dependency_is_noted() {
        let of = |path: &str| {
            format!("plugins:\n  - checksum: 1\n    path: {path}\n    spec: 'https://h/x.js'\n")
        };
        for (dir, text, want) in [
            ("", "nodeLinker: pnp\n".to_string(), false),
            ("", "defaultProtocol: 'npm:'\n".into(), false),
            ("", "defaultProtocol: 'patch:'\n".into(), true),
            ("", of(".yarn/plugins/good.cjs"), false),
            ("", "plugins:\n  - ./.yarn/plugins/good.cjs\n".into(), false),
            ("", of(".yarn/plugins/bad.cjs"), true),
            ("", of(".yarn/plugins/more.cjs"), true),
            ("", of(".yarn/plugins/gone.cjs"), true),
            (
                "",
                of(".yarn/plugins/good.cjs") + "  - .yarn/plugins/bad.cjs\n",
                true,
            ),
            ("", "plugins: [a.cjs]\n".into(), true),
            ("", "plugins: *x\n".into(), true),
            ("w/", of(".yarn/plugins/own.cjs"), false),
            ("w/", of(".yarn/plugins/good.cjs"), true),
        ] {
            let rc = format!("{dir}.yarnrc.yml");
            let all = [
                ("package.json", "{}"),
                (".yarn/plugins/good.cjs", "hooks:{afterAllInstalled:a}"),
                ("w/.yarn/plugins/own.cjs", "hooks:{}"),
                (".yarn/plugins/bad.cjs", "hooks:{reduceDependency:a}"),
                (".yarn/plugins/more.cjs", "{registerPackageExtensions:a}"),
                (rc.as_str(), text.as_str()),
            ];
            let paths: Vec<&str> = all.iter().map(|f| f.0).collect();
            assert_eq!(JsParser.detect(&paths).len(), all.len());
            let out = run(&all);
            let want = if want { vec![rc.as_str()] } else { vec![] };
            assert_eq!(noted(&out), want, "{text}");
        }
    }

    /// A word that is no range and no tag is most often a path.
    #[test]
    fn a_specifier_that_is_no_range_and_no_tag_is_noted() {
        for (spec, sure) in [
            ("^1.0.0", true),
            ("", true),
            ("latest", true),
            ("1 || >=2 <3", true),
            ("x.tgz", false),
            ("a/b/c", false),
            ("/abs/x", false),
            ("~/x", false),
            ("not a range", false),
        ] {
            let text = format!(r#"{{"dependencies": {{"a": "{spec}"}}}}"#);
            assert_eq!(
                noted(&run(&[("package.json", &text)])).is_empty(),
                sure,
                "{spec}"
            );
        }
    }

    /// The lockfile of bun says which tool is in use, unless there are files
    /// of another one.
    #[test]
    fn the_lockfile_of_bun_names_the_tool() {
        let over = r#"{"dependencies": {"a": "npm:b"}}"#;
        let pnpm = ("pnpm-lock.yaml", "lockfileVersion: '9.0'\n");
        for (more, want) in [
            (vec![], "b ?"),
            (vec![("bun.lock", "")], "b"),
            (vec![("bun.lockb", "")], "b"),
            (vec![("bun.lock", ""), pnpm], "b ?"),
        ] {
            let mut files = vec![("package.json", over)];
            files.extend(more);
            assert_eq!(named_row(&files, "package.json", "a"), want, "{files:?}");
            let system = run(&files).modules[0].build_system;
            assert_ne!(system, BuildSystem::Bun);
        }
    }

    /// pnpm makes a runtime that it downloads a dependency.
    #[test]
    fn a_runtime_that_pnpm_installs_is_noted() {
        const NODE: &str = r#"{"name": "node", "version": "^24", "onFail": "download"}"#;
        for (tool, engines, want) in [
            (
                "pnpm@10.21.0",
                format!(r#""devEngines": {{"runtime": {NODE}}}"#),
                1,
            ),
            (
                "pnpm@10.21.0",
                format!(r#""devEngines": {{"runtime": [{NODE}]}}"#),
                1,
            ),
            (
                "pnpm@10.21.0",
                format!(r#""engines": {{"runtime": {NODE}}}"#),
                1,
            ),
            ("pnpm@10.21.0", r#""engines": {"node": "^24"}"#.into(), 0),
            (
                "pnpm@10.21.0",
                r#""devEngines": {"runtime": {"name": "node", "onFail": "warn"}}"#.into(),
                0,
            ),
            (
                "npm@10.9.0",
                format!(r#""devEngines": {{"runtime": {NODE}}}"#),
                0,
            ),
        ] {
            let text = format!(r#"{{"packageManager": "{tool}", {engines}}}"#);
            assert_eq!(
                noted(&run(&[("package.json", &text)])).len(),
                want,
                "{text}"
            );
        }
    }

    /// bun takes the first of two entries for one key, the others the last.
    #[test]
    fn a_dependency_that_is_there_twice_is_not_certain_with_bun() {
        let twice = r#""dependencies": {"a": "npm:b@1", "a": "^1"}"#;
        let section = r#""dependencies": {"b": "1"}, "dependencies": {"a": "^1"}"#;
        let one = r#""dependencies": {"a": "^1"}, "devDependencies": {"a": "^1"}"#;
        for (tool, deps, want) in [
            ("bun@1.4.0", twice, "a ?"),
            ("bun@1.4.0", section, "a ?"),
            ("bun@1.4.0", one, "a"),
            ("", twice, "a ?"),
            ("npm@10.9.0", twice, "a"),
            ("pnpm@10.0.0", section, "a"),
        ] {
            let text = format!(r#"{{"packageManager": "{tool}", {deps}}}"#);
            let files = [("package.json", text.as_str())];
            assert_eq!(named_row(&files, "package.json", "a"), want, "{text}");
        }
        // An entry of a catalog that nothing uses is one of them.
        for (entry, want) in [("npm:b@1", "a ?"), ("^2", "a")] {
            let top = format!(
                r#"{{"packageManager": "bun@1.4.0", "dependencies": {{"a": "^1"}}, "catalogs": {{"c": {{"a": "{entry}"}}}}}}"#
            );
            let files = [("package.json", top.as_str())];
            assert_eq!(named_row(&files, "package.json", "a"), want, "{top}");
        }
        // Another member can get the same package.
        let top = format!(r#"{{"packageManager": "bun@1.4.0", "workspaces": ["m"], {twice}}}"#);
        let files = [
            ("package.json", top.as_str()),
            ("m/package.json", r#"{"dependencies": {"a": "^1"}}"#),
        ];
        assert_eq!(named_row(&files, "m/package.json", "a"), "a ?");
    }

    /// `$name` of a package that the root has twice, and a catalog entry that
    /// is not sure.
    #[test]
    fn an_override_by_something_that_is_there_twice_is_not_certain() {
        for (deps, over, entry, want) in [
            (r#""z": "npm:c@1""#, "$z", "npm:b@1", "c"),
            (
                r#""z": "npm:c@1"}, "devDependencies": {"z": "npm:c@1""#,
                "$z",
                "npm:b@1",
                "a ?",
            ),
            (r#""y": "1""#, "$z", "npm:b@1", "a ?"),
            (r#""y": "1""#, "catalog:", "npm:b@1", "b"),
            (r#""y": "1""#, "catalog:", "npm:b@1\n  a: npm:b@1", "a ?"),
            (r#""y": "1""#, "catalog:", "&x npm:b@1", "a ?"),
        ] {
            let top = format!(r#"{{"packageManager": "pnpm@10.5.1", "dependencies": {{{deps}}}}}"#);
            let ws =
                format!("packages: ['m']\ncatalog:\n  a: {entry}\noverrides:\n  a: '{over}'\n");
            let files = [
                ("package.json", top.as_str()),
                ("m/package.json", r#"{"dependencies": {"a": "^1"}}"#),
                ("pnpm-workspace.yaml", ws.as_str()),
            ];
            assert_eq!(named_row(&files, "m/package.json", "a"), want, "{top} {ws}");
        }
    }

    /// The work of patterns and of overrides below packages grows with the
    /// files.
    #[test]
    fn the_work_of_patterns_and_nested_overrides_grows_with_the_files() {
        let braces = "{a,b}".repeat(30);
        let steps = |n: usize| {
            let nested: Vec<String> = (0..n)
                .map(|i| format!(r#""p{i}": {{"a": "npm:c@1"}}, "m{i}>a": "npm:c@1""#))
                .collect();
            let top = format!(
                r#"{{"workspaces": ["p/*", "{braces}/x"], "overrides": {{{}}}}}"#,
                nested.join(",")
            );
            let member = |i: usize| {
                let text = format!(r#"{{"name": "m{i}", "dependencies": {{"a": "npm:b@1"}}}}"#);
                (format!("p/{i}/package.json"), text)
            };
            let mut files = vec![("package.json".to_string(), top)];
            files.extend((0..n).map(member));
            let files: Vec<SourceFile> = files.iter().map(|(p, t)| file(p, t)).collect();
            crate::work::steps_of(|| {
                run_with(&files, &Limits::DEFAULT);
            })
        };
        let (one, two) = (steps(300), steps(600));
        assert!(one >= 300 && two < one * 5 / 2, "{one} {two}");
    }

    /// `npm:2` is the package `2`, except where the tool reads a range: what
    /// npm 10.9, yarn 1.22 and 4.19, bun 1.4 and pnpm 8 to 12 install.
    #[test]
    fn a_number_after_npm_can_be_the_name_of_a_package() {
        for (manager, two, version) in [
            ("npm@10.9.9", ("2", true), ("1.1.1", true)),
            ("yarn@1.22.22", ("2", true), ("1.1.1", true)),
            ("pnpm@8.15.9", ("2", true), ("1.1.1", true)),
            ("pnpm@10.28.0", ("2", true), ("1.1.1", true)),
            // Version 11 changed it on the way.
            ("pnpm@11.0.0", ("x", false), ("x", false)),
            ("pnpm@12.30.1", ("x", true), ("x", true)),
            ("yarn@4.19.0", ("x", true), ("x", true)),
            ("bun@1.4.5", ("2", true), ("x", true)),
            ("", ("x", false), ("x", false)),
        ] {
            for (spec, (name, sure)) in [("npm:2", two), ("npm:1.1.1", version)] {
                let root = format!(
                    r#"{{"name": "r", "packageManager": "{manager}", "dependencies": {{"x": "{spec}"}}}}"#
                );
                let out = run(&[("package.json", &root)]);
                assert_eq!(
                    out.dependencies[0].coordinate.name, name,
                    "{manager} {spec}"
                );
                assert_eq!(noted(&out).is_empty(), sure, "{manager} {spec}");
                // The same by an override of the root.
                let field = match manager.split('@').next() {
                    Some("npm") => "overrides",
                    Some("yarn") => "resolutions",
                    _ => continue,
                };
                let root = format!(
                    r#"{{"name": "r", "packageManager": "{manager}", "workspaces": ["m"], "{field}": {{"x": "{spec}"}}}}"#
                );
                let member = r#"{"name": "m", "dependencies": {"x": "^2"}}"#;
                let out = run(&[("package.json", &root), ("m/package.json", member)]);
                assert_eq!(
                    out.dependencies[0].coordinate.name, name,
                    "{manager} {spec}"
                );
            }
        }
        // A range that is no name is one of the package itself, or refused.
        let out = run(&[("package.json", r#"{"dependencies": {"x": "npm:^1"}}"#)]);
        assert_eq!(out.dependencies[0].coordinate.name, "x");
        assert_eq!(noted(&out), [""; 0]);
    }

    /// A package below many workspaces is compared with a few of them, and
    /// says so.
    #[test]
    fn a_package_in_many_workspaces_is_noted() {
        let nested = |n: usize| -> Vec<(String, &str)> {
            let root =
                r#"{"workspaces": ["**"], "dependencies": {"x": "1"}, "overrides": {"y": "2"}}"#;
            (0..n)
                .map(|i| (format!("{}package.json", "n/".repeat(i)), root))
                .collect()
        };
        let run_n = |n: usize| {
            let files = nested(n);
            let files: Vec<(&str, &str)> = files.iter().map(|(p, t)| (p.as_str(), *t)).collect();
            run(&files)
        };
        let cut = |out: &ParseOutput| {
            out.diagnostics
                .iter()
                .filter(|d| d.message == not_in_full::WORK)
                .count()
        };
        assert_eq!(cut(&run_n(10)), 0);
        assert!(cut(&run_n(60)) > 30);
    }

    /// There is an end to the patterns that are compared.
    #[test]
    fn packages_over_the_most_work_are_noted() {
        let globs: Vec<String> = (0..50).map(|i| format!("\"p/*{i}*a/x\"")).collect();
        let root = format!(r#"{{"workspaces": [{}]}}"#, globs.join(","));
        let mut files = vec![file("package.json", &root)];
        files.extend((0..100).map(|i| {
            file(
                &format!("p/m{i}/x/package.json"),
                r#"{"dependencies": {"x": "1"}}"#,
            )
        }));
        let cut = |max_steps| {
            let limits = Limits {
                max_steps,
                ..Limits::DEFAULT
            };
            let out = run_with(&files, &limits);
            out.diagnostics
                .iter()
                .filter(|d| d.message == not_in_full::WORK)
                .count()
        };
        assert_eq!(cut(Limits::DEFAULT.max_steps), 0);
        assert!(cut(5_000) > 50);
    }

    /// The scan of a JSON text keeps no path that nothing looks at.
    #[test]
    fn a_deep_json_text_takes_linear_work() {
        let steps = |n: usize| {
            let text = format!("{}1{}", "{\"a\":".repeat(n), "}".repeat(n));
            crate::work::steps_of(|| assert_eq!(json_lines::walk(&text, |_, _| ()), n))
        };
        assert_eq!(steps(20_000), steps(100));
    }

    /// pnpm reads `resolutions` up to version 10: what 7.33, 8.15, 9.15, 10.34,
    /// 11.0, 11.29 and 12.30 install.
    #[test]
    fn pnpm_11_does_not_read_resolutions() {
        for (manager, want) in [
            ("pnpm@7.33.5", "ms"),
            ("pnpm@9.15.9", "ms"),
            ("pnpm@10.34.10", "ms"),
            ("pnpm@11.0.0", "is-odd"),
            ("pnpm@11.29.1", "is-odd"),
            ("pnpm@12.30.1", "is-odd"),
            ("pnpm@latest", "is-odd ?"),
        ] {
            let root = format!(
                r#"{{"name": "r", "packageManager": "{manager}", "dependencies": {{"ms": "npm:is-odd@3.0.1"}}, "resolutions": {{"ms": "2.1.3"}}}}"#
            );
            let files = [("package.json", root.as_str())];
            assert_eq!(named_row(&files, "package.json", "ms"), want, "{manager}");
            // For a member, the other way round.
            let root = format!(
                r#"{{"name": "r", "packageManager": "{manager}", "resolutions": {{"ms": "npm:is-odd@3.0.1"}}}}"#
            );
            let member = r#"{"name": "m", "dependencies": {"ms": "2.1.3"}}"#;
            let files = [
                ("package.json", root.as_str()),
                ("pnpm-workspace.yaml", "packages: ['m']\n"),
                ("m/package.json", member),
            ];
            let want = match want {
                "ms" => "is-odd",
                "is-odd" => "ms",
                _ => "ms ?",
            };
            assert_eq!(named_row(&files, "m/package.json", "ms"), want, "{manager}");
        }
        // Only the files of pnpm say which tool it is.
        let root = r#"{"name": "r", "dependencies": {"ms": "npm:is-odd@3.0.1"}, "resolutions": {"ms": "2.1.3"}}"#;
        let files = [
            ("package.json", root),
            ("pnpm-lock.yaml", "lockfileVersion: '9.0'\n"),
        ];
        assert_eq!(named_row(&files, "package.json", "ms"), "is-odd ?");
    }

    /// The hooks, overrides and extensions of Rush count for the projects that
    /// it lists.
    #[test]
    fn the_settings_of_rush_are_noted_on_its_projects() {
        let rush = |version: &str| {
            format!(
                "/* Rush */ {{ {version}\n \"projects\": [ // all\n {{\"packageName\": \"a\", \"projectFolder\": \"apps/a\"}}, ]}}"
            )
        };
        let pnpm = rush(r#""pnpmVersion": "9.15.9","#);
        let config = "common/config/rush/pnpm-config.json";
        for (path, text, want) in [
            ("x.json", "{}", false),
            ("common/config/rush/.pnpmfile.cjs", "", true),
            ("common/config/rush/pnpmfile.js", "", true),
            ("common/config/subspaces/s/.pnpmfile-subspace.cjs", "", true),
            (
                config,
                "{ /* \"globalOverrides\": {\"b\": \"npm:c@1\"} */ }",
                false,
            ),
            (config, "{\"globalOverrides\": {}, }", false),
            (
                config,
                r#"{"globalOverrides": {"b": "1.2.3", "d>b": "^2"}}"#,
                false,
            ),
            (
                config,
                r#"{"globalOverrides": {"b": "npm:c@1"}} // x"#,
                true,
            ),
            (
                config,
                r#"{"globalOverrides": {"b": "workspace:c@*"}}"#,
                true,
            ),
            (config, r#"{"globalOverrides": "b"}"#, true),
            (
                config,
                r#"{"globalPackageExtensions": {"a": {"dependencies": {"b": "1"}}}}"#,
                true,
            ),
            (
                config,
                r#"{"globalPackageExtensions": {"z": {"dependencies": {"b": "1"}}}}"#,
                false,
            ),
            (
                config,
                r#"{"globalPackageExtensions": {"a": {"dependencies": {}}}}"#,
                false,
            ),
            (
                config,
                r#"{"unsupportedPackageJsonSettings": {"dependencies": {"b": "1"}}}"#,
                true,
            ),
            (config, r#"{"unsupportedPackageJsonSettings": {}}"#, false),
            (config, "{", true),
        ] {
            let files = [
                ("rush.json", pnpm.as_str()),
                (
                    "apps/a/package.json",
                    r#"{"name": "a", "dependencies": {"b": "1"}}"#,
                ),
                (
                    "apps/other/package.json",
                    r#"{"name": "o", "dependencies": {"b": "1"}}"#,
                ),
                (path, text),
            ];
            let of: Vec<&str> = if want {
                vec!["apps/a/package.json"]
            } else {
                vec![]
            };
            assert_eq!(noted(&run(&files)), of, "{path} {text}");
        }
        // The tools without these settings.
        for version in [
            r#""npmVersion": "6.14.15","#,
            r#""yarnVersion": "1.22.22","#,
        ] {
            let text = rush(version);
            let files = [
                ("rush.json", text.as_str()),
                ("apps/a/package.json", r#"{"name": "a"}"#),
                ("common/config/rush/.pnpmfile.cjs", ""),
            ];
            assert_eq!(noted(&run(&files)), [""; 0]);
        }
        // Files that are there and not given.
        let snapshot = snapshot();
        for unread in ["common/config/rush/.pnpmfile.cjs", config, ".pnpmfile.cjs"] {
            let files = [
                file("rush.json", &pnpm),
                file("apps/a/package.json", r#"{"name": "a"}"#),
                file("package.json", r#"{"packageManager": "pnpm@9.0.0"}"#),
            ];
            let out = JsParser.parse(&ParseInput {
                snapshot: &snapshot,
                files: &files,
                unread: &[unread.to_string()],
                gitlinks: &[],
                symlinks: &[],
                superproject_url: "",
                limits: &Limits::DEFAULT,
            });
            let want = match unread {
                ".pnpmfile.cjs" => "package.json",
                _ => "apps/a/package.json",
            };
            assert_eq!(noted(&out), [want], "{unread}");
        }
    }

    /// Of a `rush.json` that is there and not read it is not known what it lists.
    #[test]
    fn below_a_rush_file_that_is_not_read_every_package_is_noted() {
        const A: &str = r#"{"name": "a", "dependencies": {"b": "1"}}"#;
        let hooks = "common/config/rush/.pnpmfile.cjs";
        let config = "common/config/subspaces/s/pnpm-config.json";
        let all = ["apps/a/package.json", "tools/package.json"];
        let of = |root: &str, given: &[(&str, &str)], unread: &[&str]| {
            let mut files: Vec<(String, &str)> = vec![
                ("package.json".into(), A),
                (format!("{root}apps/a/package.json"), A),
                (format!("{root}tools/package.json"), r#"{"name": "t"}"#),
                // Rush installs what is in one of these by itself.
                (format!("{root}common/autoinstallers/a/package.json"), A),
            ];
            files.extend(given.iter().map(|(p, t)| (format!("{root}{p}"), *t)));
            let files: Vec<SourceFile> = files.iter().map(|(p, t)| file(p, t)).collect();
            let unread: Vec<String> = unread.iter().map(|p| format!("{root}{p}")).collect();
            let out = JsParser.parse(&ParseInput {
                snapshot: &snapshot(),
                files: &files,
                unread: &unread,
                gitlinks: &[],
                symlinks: &[],
                superproject_url: "",
                limits: &Limits::DEFAULT,
            });
            let strip = |p: &str| p.strip_prefix(root).unwrap_or(p).to_string();
            let mut got: Vec<String> = noted(&out).into_iter().map(strip).collect();
            got.sort();
            got.dedup();
            got
        };
        for root in ["", "w/", "w/x/"] {
            // It is a link or too large, and the settings are given or not.
            assert_eq!(of(root, &[(hooks, "")], &["rush.json"]), all, "{root}");
            assert_eq!(of(root, &[], &["rush.json", hooks]), all, "{root}");
            assert_eq!(of(root, &[], &["rush.json", config]), all, "{root}");
            // It is no JSON.
            let broken = [("rush.json", "{"), (hooks, "")];
            assert_eq!(of(root, &broken, &[]), all, "{root}");
            // Settings that change nothing, no settings, and no `rush.json`.
            let over = r#"{"globalOverrides": {"b": "npm:c@1"}}"#;
            assert_eq!(of(root, &[(config, over)], &["rush.json"]), all, "{root}");
            let one = r#"{"globalPackageExtensions": {"a": {"dependencies": {"b": "1"}}}}"#;
            let given = of(root, &[(config, one)], &["rush.json"]);
            assert_eq!(given, all[..1], "{root}");
            assert_eq!(of(root, &[(config, "{}")], &["rush.json"]), [""; 0]);
            assert_eq!(of(root, &[], &["rush.json"]), [""; 0], "{root}");
            assert_eq!(of(root, &[(hooks, "")], &[]), [""; 0], "{root}");
            // One that is read and is for npm.
            let npm = [("rush.json", r#"{"npmVersion": "6.0.0"}"#), (hooks, "")];
            assert_eq!(of(root, &npm, &[]), [""; 0], "{root}");
        }
        // The settings of another folder say nothing.
        let other = [("w/common/config/rush/.pnpmfile.cjs", "")];
        assert_eq!(of("", &other, &["rush.json"]), [""; 0]);
        assert_eq!(of("w/", &[(hooks, "")], &["a/rush.json"]), [""; 0]);
        // Only a folder of that kind is left out.
        for at in [
            "common/autoinstallers/a/b",
            "x/autoinstallers/a",
            "autoinstallers/a",
        ] {
            let path = format!("{at}/package.json");
            let given = of("", &[(hooks, ""), (&path, A)], &["rush.json"]);
            assert!(given.contains(&path), "{given:?}");
        }
    }

    /// The files that the parser asks for, each once.
    #[test]
    fn the_files_of_rush_and_the_hooks_of_pnpm_are_asked_for_once() {
        let all = [
            ".npmrc",
            ".pnpmfile.cjs",
            "common/config/rush/.pnpmfile.cjs",
            "common/config/rush/pnpm-config.json",
            "common/config/subspaces/s/.pnpmfile-subspace.cjs",
            "package.json",
            "pnpm-workspace.yaml",
            "rush.json",
        ];
        // The last ones are no files of Rush, or not read.
        let others = [
            "config/pnpm-config.json",
            ".npm-extension.cjs",
            "binding.gyp",
        ];
        let paths: Vec<&str> = all.iter().chain(&others).copied().collect();
        let mut asked: Vec<String> = Vec::new();
        for request in JsParser.detect(&paths) {
            assert_eq!(request.kind, FileKind::Manifest, "{}", request.path);
            asked.push(request.path);
        }
        asked.sort();
        assert_eq!(asked, all);
    }

    /// Every project that Rush lists has one note.
    #[test]
    fn many_files_of_rush_keep_the_notes_few() {
        let listed: Vec<String> = (0..50)
            .map(|i| format!(r#"{{"projectFolder": "p{i}"}}"#))
            .collect();
        let text = format!(
            r#"{{"pnpmVersion": "9.0.0", "projects": [{}]}}"#,
            listed.join(",")
        );
        let mut files = vec![
            file("rush.json", &text),
            file("common/config/rush/.pnpmfile.cjs", ""),
        ];
        files.extend((0..50).map(|i| file(&format!("p{i}/package.json"), "{}")));
        let out = run_with(&files, &Limits::DEFAULT);
        assert_eq!(noted(&out).len(), 50);
    }

    /// With npm the last of two entries counts, for every member.
    #[test]
    fn a_dependency_that_is_there_twice_is_the_last_one_for_npm() {
        let twice = r#""dependencies": {"a": "npm:b@1", "a": "^1"}"#;
        for (tool, want) in [
            ("npm@10.9.0", "a"),
            ("yarn@1.22.22", "a"),
            ("bun@1.4.0", "a ?"),
        ] {
            let top = format!(r#"{{"packageManager": "{tool}", "workspaces": ["m"], {twice}}}"#);
            let files = [
                ("package.json", top.as_str()),
                ("m/package.json", r#"{"dependencies": {"a": "^1"}}"#),
            ];
            for path in ["package.json", "m/package.json"] {
                assert_eq!(named_row(&files, path, "a"), want, "{tool} {path}");
            }
        }
    }

    /// A plugin of pnpm among the config dependencies of a `package.json`.
    #[test]
    fn a_plugin_in_a_package_json_is_noted() {
        for (name, want) in [("pnpm-plugin-x", 1), ("@pnpm/plugin-x", 1), ("x", 0)] {
            let root = format!(
                r#"{{"packageManager": "pnpm@10.0.0", "pnpm": {{"configDependencies": {{"{name}": "1.0.0"}}}}, "dependencies": {{"a": "1"}}}}"#
            );
            let out = run(&[("package.json", &root)]);
            assert_eq!(noted(&out).len(), want, "{name}");
        }
    }

    /// A lockfile entry that there was no work left to look up may be of
    /// another package.
    #[test]
    fn a_lockfile_that_is_not_looked_up_to_the_end_is_noted() {
        let deps: Vec<String> = (0..200).map(|i| format!(r#""a{i}": "1""#)).collect();
        let text = format!(r#"{{"name": "r", "dependencies": {{{}}}}}"#, deps.join(","));
        let packages: Vec<String> = (0..200)
            .map(|i| format!(r#""node_modules/a{i}": {{"version": "1.0.0"}}"#))
            .collect();
        let lock = format!(
            r#"{{"lockfileVersion": 3, "packages": {{"": {{"name": "r"}}, {}}}}}"#,
            packages.join(",")
        );
        let files = [
            file("package.json", &text),
            file("package-lock.json", &lock),
        ];
        let run = |max_steps| {
            let limits = Limits {
                max_steps,
                ..Limits::DEFAULT
            };
            let out = run_with(&files, &limits);
            let locked = |d: &&Dependency| d.source == DepSource::Locked;
            let said = out
                .diagnostics
                .iter()
                .any(|d| d.message == not_in_full::WORK);
            (out.dependencies.iter().filter(locked).count(), said)
        };
        assert_eq!(run(Limits::DEFAULT.max_steps), (200, false));
        let mut cut = 0;
        for max in (5..1_500).step_by(50) {
            let (locked, said) = run(max);
            assert_eq!(locked < 200, said, "{max} {locked}");
            cut += usize::from(said);
        }
        assert!(cut > 5, "{cut}");
    }
}
