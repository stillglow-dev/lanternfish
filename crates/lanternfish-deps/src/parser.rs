//! The [`EcosystemParser`] trait, the inputs and outputs it works on, the
//! resource caps, and file selection from a tree listing.
//!
//! Parsers are **pure**: they never touch git, the filesystem, the network or
//! a subprocess. The driver lists the tree, asks each parser which paths it
//! wants ([`EcosystemParser::detect`]), applies the size caps *before*
//! reading any blob, and hands the bytes to [`EcosystemParser::parse`]. That
//! split is the security boundary: hostile repo content only ever reaches
//! bounded, panic-free parsing code.

use std::collections::{HashMap, HashSet};

use lanternfish_core::{EntryMode, GlobListError, SkipReason, SkipRules, TreeEntry, Verdict};
use serde::{Deserialize, Serialize};

use crate::facts::locks::{LockFormat, LockOccurrence, LockReason};
use crate::model::{
    Dependency, DiagCode, Diagnostic, Ecosystem, Module, ModuleRole, Provenance, Publication,
    Severity, SnapshotId,
};
use crate::shared::Shared;

/// Which size cap applies to a requested file.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum FileKind {
    /// A hand-written manifest or settings file.
    Manifest,
    /// A machine-written lockfile (larger).
    Lockfile,
}

/// A path a parser wants to read, with its size class.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct FileRequest {
    /// Path relative to the root tree.
    pub path: String,
    /// Size class.
    pub kind: FileKind,
}

/// The bytes of one requested file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SourceFile {
    /// Path relative to the root tree.
    pub path: String,
    /// Blob id.
    pub blob_oid: String,
    /// Size class it was read under.
    pub kind: FileKind,
    /// Contents (at most the cap for `kind`).
    pub bytes: Vec<u8>,
}

impl SourceFile {
    /// Provenance for a fact at `line` (1-based) in this file.
    pub fn at(&self, line: Option<u32>) -> Provenance {
        Provenance {
            path: self.path.clone(),
            line,
            blob_oid: self.blob_oid.clone(),
        }
    }
}

/// Everything one parser group extracted from one snapshot. Module indices
/// in publications and dependencies refer to `modules`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ParseOutput {
    /// Buildable units found.
    pub modules: Vec<Module>,
    /// Coordinates produced.
    pub publications: Vec<Publication>,
    /// Coordinates consumed.
    pub dependencies: Vec<Dependency>,
    /// Everything that was skipped, capped or not understood.
    pub diagnostics: Shared<Diagnostic>,
    /// NuGet projects' own `DevelopmentDependency` (agent-tools §5.2):
    /// `Some(true)` literally true, `Some(false)` absent or literally
    /// false, `None` not a literal.
    pub dev_dependency: Vec<(crate::model::ModuleIdx, Option<bool>)>,
    /// Lockfiles with their entries and edges, for the lock tables. They
    /// add nothing to `dependencies`: the rows there come from the parsers
    /// as before.
    pub locks: Vec<LockOccurrence>,
    /// The npm and Cargo lockfiles that no parser was given, for the same
    /// tables ([`Selection::locks`]).
    pub unread_locks: Shared<LockOccurrence>,
    /// Gradle: what a module says of a package it depends on, where its rows
    /// do not all say the same or something beside them has a say. The rows
    /// of the package are compared by this.
    pub together: Vec<(
        crate::model::ModuleIdx,
        String,
        Vec<crate::version::Together>,
    )>,
}

impl ParseOutput {
    /// Append another output, re-basing its module indices.
    pub fn extend(&mut self, other: ParseOutput) {
        let base = u32::try_from(self.modules.len()).unwrap_or(u32::MAX);
        let shift = |m: crate::model::ModuleIdx| crate::model::ModuleIdx(m.0.saturating_add(base));
        self.modules.extend(other.modules.into_iter().map(|mut m| {
            m.parent = m.parent.map(shift);
            m
        }));
        self.publications
            .extend(other.publications.into_iter().map(|mut p| {
                p.module = shift(p.module);
                p
            }));
        self.dependencies
            .extend(other.dependencies.into_iter().map(|mut d| {
                d.module = shift(d.module);
                if let crate::model::Resolution::InternalResolved { module } = &mut d.target {
                    *module = shift(*module);
                }
                d
            }));
        self.diagnostics.append(other.diagnostics);
        // They are in force for no module, so there is no index to re-base.
        self.unread_locks.append(other.unread_locks);
        self.dev_dependency
            .extend(other.dev_dependency.into_iter().map(|(m, v)| (shift(m), v)));
        self.together
            .extend(other.together.into_iter().map(|(m, n, t)| (shift(m), n, t)));
        self.locks.extend(other.locks.into_iter().map(|mut l| {
            l.rebase(base);
            l
        }));
    }
}

/// The parser groups, one source file each (design §8).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ParserGroup {
    /// Maven + Gradle: `jvm.rs`.
    Jvm,
    /// npm, pnpm, yarn, bun: `js.rs`.
    Js,
    /// Go + Cargo: `gomod_cargo.rs`.
    GoCargo,
    /// Python + NuGet: `python_dotnet.rs`.
    PythonDotnet,
    /// Git submodules (`.gitmodules` paired with gitlink entries): `gitlink.rs`.
    Gitlink,
}

/// A static, side-effect-free extractor for one group of ecosystems.
///
/// Implementations must not panic on any input, must respect [`Limits`], and
/// must report everything they skip as a [`Diagnostic`].
pub trait EcosystemParser: Send + Sync + std::fmt::Debug {
    /// Which group this is.
    fn group(&self) -> ParserGroup;

    /// The ecosystems whose coordinates it emits.
    fn ecosystems(&self) -> &'static [Ecosystem];

    /// Pick the files to read from a snapshot's full path list (UTF-8 paths
    /// of regular files, in tree order). Called once per snapshot.
    fn detect(&self, paths: &[&str]) -> Vec<FileRequest>;

    /// Extract modules, publications and dependencies from the requested
    /// files of one snapshot. Called once per snapshot with *all* of the
    /// group's files, because resolution inside a repo (Maven parents, Gradle
    /// catalogs, NuGet CPM, Cargo workspaces) needs several files together.
    /// Dependencies come back `Pending` unless an intra-repo link is proven.
    fn parse(&self, input: &ParseInput<'_>) -> ParseOutput;
}

/// A gitlink (submodule commit) entry of the tree. Parsers never see the
/// gitlink as a file; `.gitmodules` maps its path to a URL.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct Gitlink {
    /// Path of the submodule, relative to the root tree. Of one that is not
    /// UTF-8 each part that is not text stands as U+FFFD.
    pub path: String,
    /// Whether the path is UTF-8, so that a U+FFFD in it is one.
    pub is_text: bool,
    /// The pinned commit in the submodule's repo.
    pub commit: String,
}

/// Everything a parser group gets for one snapshot.
#[derive(Debug, Clone, Copy)]
pub struct ParseInput<'a> {
    /// Which snapshot.
    pub snapshot: &'a SnapshotId,
    /// The group's requested files that passed the caps, in tree order.
    pub files: &'a [SourceFile],
    /// The paths of manifests that are in the tree and not in `files`, where
    /// one that is missing changes what the others mean
    /// ([`unread_manifests`]).
    pub unread: &'a [String],
    /// Every gitlink of the snapshot: for submodule edges, and because a
    /// workspace can have a member in one.
    pub gitlinks: &'a [Gitlink],
    /// The path of every symbolic link of the snapshot ([`symlinks`]). Links
    /// are not followed; a workspace that can have one for a member is noted.
    pub symlinks: &'a [String],
    /// The superproject's clone URL (the manifest's `clone_url`): the base
    /// that relative `.gitmodules` URLs (`../x.git`) resolve against.
    pub superproject_url: &'a str,
    /// Resource caps.
    pub limits: &'a Limits,
}

/// The manifests with these names (or Cargo's own configuration or npm's, or
/// what no parser asks for: the files of code with which npm changes packages or
/// for which it builds one, and beside a configuration of Cargo all that it can
/// include, also a folder that has such a name) of a tree that are not among those
/// given to a parser: too large, past a budget, not in the mirror, a link, or at a
/// path that is not UTF-8 (written as in [`symlinks`]). The tool reads them all the
/// same, and one can be the workspace of the packages below it, or a member of the
/// one above, or be imported by a project, or give its build properties. The
/// components of ASP.NET (`*.razor`) are among them for .NET: no parser reads one,
/// and a project that has one uses a package.
pub fn unread_manifests<'p>(
    group: ParserGroup,
    entries: &[TreeEntry],
    given: impl IntoIterator<Item = &'p str>,
) -> Vec<String> {
    let given: HashSet<&str> = given.into_iter().collect();
    let is_config =
        |e: &TreeEntry| crate::gomod_cargo::is_cargo_config(&String::from_utf8_lossy(&e.path));
    let is_cargo = group == ParserGroup::GoCargo;
    let can_include = is_cargo && entries.iter().any(is_config);
    let mut folders: Vec<String> = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();
    for path in entries.iter().filter(|_| is_cargo).map(|e| &e.path) {
        let path = String::from_utf8_lossy(path);
        for folder in crate::gomod_cargo::folders_for_config(&path, can_include) {
            if !seen.contains(folder) {
                seen.insert(folder.to_string());
                folders.push(folder.to_string());
            }
        }
    }
    entries
        .iter()
        .filter(|e| e.mode != EntryMode::Gitlink)
        .map(|e| String::from_utf8_lossy(&e.path))
        .filter(|p| match group {
            ParserGroup::GoCargo => {
                basename(p) == "Cargo.toml"
                    || crate::gomod_cargo::is_cargo_config(p)
                    || (can_include && crate::gomod_cargo::can_be_included(p))
            }
            ParserGroup::Js => crate::js::decides(p),
            ParserGroup::PythonDotnet => {
                crate::python_dotnet::may_be_read(p)
                    || crate::python_dotnet::is_razor(p)
                    || crate::python_dotnet::is_options(p)
            }
            _ => false,
        })
        .filter(|p| !given.contains(&**p))
        .map(|p| p.into_owned())
        .chain(folders)
        .collect()
}

/// The symbolic links of a tree listing. The listing does not say where one
/// leads, so one with the name of a file (`chart.js`) counts too: it can be a
/// folder. Of a path that is not UTF-8 each part that is not text stands as
/// U+FFFD; whoever compares it has to take that for any text.
pub fn symlinks(entries: &[TreeEntry]) -> Vec<String> {
    entries
        .iter()
        .filter(|e| e.mode == EntryMode::Symlink)
        .map(|e| String::from_utf8_lossy(&e.path).into_owned())
        .collect()
}

/// The gitlink entries of a tree listing, with their paths written as in
/// [`symlinks`]: one that is not text can be the folder of a member too.
pub fn gitlinks(entries: &[TreeEntry]) -> Vec<Gitlink> {
    entries
        .iter()
        .filter(|e| e.mode == EntryMode::Gitlink)
        .map(|e| Gitlink {
            path: String::from_utf8_lossy(&e.path).into_owned(),
            is_text: e.path_str().is_some(),
            commit: e.oid.clone(),
        })
        .collect()
}

/// Resource caps for untrusted input (design §2).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Limits {
    /// Largest manifest read, in bytes.
    pub max_manifest_bytes: u64,
    /// Largest lockfile read, in bytes.
    pub max_lockfile_bytes: u64,
    /// Most files read per snapshot, across all groups.
    pub max_files_per_snapshot: usize,
    /// Most bytes read per snapshot, across all groups. Git stores identical
    /// content once, so a small mirror can list thousands of copies of one
    /// large blob; this bounds what extraction holds in memory at once.
    pub max_snapshot_bytes: u64,
    /// Most facts (modules + publications + dependencies) per file.
    pub max_facts_per_file: usize,
    /// Deepest structural nesting (XML/JSON/TOML/YAML).
    pub max_nesting: usize,
    /// Deepest property interpolation / include / parent chain.
    pub max_indirection: usize,
    /// Most steps to evaluate the MSBuild projects or npm packages of one
    /// snapshot, or to follow its requirements files. Many of them can share
    /// a file, and a short text can stand for a long one. What is left out is
    /// noted.
    pub max_steps: usize,
    /// Most rows that the facts of what the POMs of one snapshot manage may
    /// have in the graph. Each module has all that its parents manage, so a
    /// short text can make very many. What is left out is a module reason, and
    /// a snapshot with little text has less, see
    /// [`crate::facts::maven::managed_rows`].
    pub max_managed_rows: usize,
}

impl Limits {
    /// Defaults: comfortably above every T0 file (largest lockfile 610 KB,
    /// largest manifest 36 KB).
    pub const DEFAULT: Limits = Limits {
        max_manifest_bytes: 256 * 1024,
        max_lockfile_bytes: 8 * 1024 * 1024,
        max_files_per_snapshot: 5_000,
        max_snapshot_bytes: 64 * 1024 * 1024,
        max_facts_per_file: 100_000,
        max_nesting: 64,
        max_indirection: 16,
        max_steps: 100_000_000,
        max_managed_rows: 24_000_000,
    };

    /// The size cap for `kind`.
    pub fn cap(&self, kind: FileKind) -> u64 {
        match kind {
            FileKind::Manifest => self.max_manifest_bytes,
            FileKind::Lockfile => self.max_lockfile_bytes,
        }
    }
}

impl Default for Limits {
    fn default() -> Self {
        Limits::DEFAULT
    }
}

/// The last `/`-separated component of `path`.
pub fn basename(path: &str) -> &str {
    path.rsplit('/').next().unwrap_or(path)
}

/// The directory part of `path` (`""` for a root file).
pub fn dirname(path: &str) -> &str {
    path.rsplit_once('/').map_or("", |(d, _)| d)
}

/// `dir` and every folder above it, up to the root (`""`).
pub(crate) fn ups(dir: &str) -> impl Iterator<Item = &str> {
    let mut next = Some(dir);
    std::iter::from_fn(move || {
        crate::work::step(1);
        let d = next?;
        next = (!d.is_empty()).then(|| dirname(d));
        Some(d)
    })
}

/// Classify a module's role from its manifest path (design §4.3). The first
/// matching directory segment from the root wins.
///
/// A segment is matched with its decoration stripped: leading `.` / `_` and
/// trailing `_` (`.fixtures`, `__tests__`, `__fixtures__`), plus the JS
/// test-runner directories `__mocks__` and `__snapshots__`. Any other
/// dot-prefixed (hidden) directory (`.github/actions/x`, `.teamcity`,
/// `.bingo`, `.mise`) holds repo tooling, never a published module: it is
/// [`ModuleRole::BuildLogic`] unless a later segment says fixture, example
/// or vendored.
pub fn classify_role(path: &str) -> ModuleRole {
    // `.mvn/maven.config` has the role of the POM beside `.mvn`.
    let dir = match crate::facts::maven::is_config(path) {
        true => dirname(dirname(path)),
        false => dirname(path),
    };
    let segs: Vec<&str> = dir.split('/').filter(|s| !s.is_empty()).collect();
    let mut hidden = false;
    for (i, raw) in segs.iter().enumerate() {
        let next = segs.get(i + 1).copied();
        let seg = raw.trim_start_matches(['.', '_']).trim_end_matches('_');
        let decorated = seg.len() != raw.len();
        if decorated && matches!(seg, "mocks" | "snapshots") {
            return ModuleRole::Fixture;
        }
        hidden |= raw.starts_with('.');
        match seg {
            "vendor" | "vendored" | "_vendor" | "node_modules" | "bower_components"
            | "third_party" | "third-party" => {
                return ModuleRole::Vendored;
            }
            "testdata"
            | "test-data"
            | "fixtures"
            | "fixture"
            | "platform-tooling-support-tests" => {
                return ModuleRole::Fixture;
            }
            "src" if next == Some("it") => return ModuleRole::Fixture,
            // A top-level or nested `test/` / `tests/` directory holds test
            // projects (serilog `test/TestDummies`, axios `tests/module/*`,
            // grpc-go `test/tools`), never a repo's published modules.
            // `spec/` / `specs/` are the Jasmine / Mocha / RSpec test-suite
            // directories (electron `spec/package.json`, antlr4
            // `runtime/JavaScript/spec/imports/builds/*`).
            "tests" | "test" | "spec" | "specs" => return ModuleRole::Fixture,
            "examples" | "example" | "samples" | "sample" | "benchmarks" | "benchmark" | "docs"
            | "testbed" | "playground" | "packages-private" => {
                return ModuleRole::Example;
            }
            "buildSrc" | "build-logic" | "build-settings-logic" => return ModuleRole::BuildLogic,
            _ => {}
        }
    }
    if hidden {
        ModuleRole::BuildLogic
    } else {
        ModuleRole::Primary
    }
}

/// A file chosen for reading by a parser group.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Selected {
    /// Index of the parser in the slice given to [`select_files`].
    pub parser: usize,
    /// Path.
    pub path: String,
    /// Blob id.
    pub blob_oid: String,
    /// Size class.
    pub kind: FileKind,
}

/// The `never_index_content` globs of the index the graph belongs to. A
/// lockfile that matches is not read: a search does not show its content,
/// and its entries would. Manifests are read all the same.
#[derive(Debug, Clone)]
pub struct NeverIndexContent(SkipRules);

impl Default for NeverIndexContent {
    fn default() -> Self {
        NeverIndexContent(SkipRules::LEGACY_D2)
    }
}

impl NeverIndexContent {
    /// Compile the globs as the index does, so that both exclude the same
    /// paths.
    pub fn new(globs: Vec<String>) -> Result<Self, GlobListError> {
        SkipRules::LEGACY_D2
            .with_globs(Vec::new(), globs)
            .map(NeverIndexContent)
    }

    /// The globs as written.
    pub fn globs(&self) -> Vec<String> {
        self.0.spec().never_index_content
    }

    /// Whether the index leaves out the content at `path`.
    pub fn matches(&self, path: &str) -> bool {
        self.0.path_cap(EntryMode::Regular, path.as_bytes())
            == Err(Verdict::PathOnly(SkipReason::Excluded))
    }

    /// The note on a lockfile that is left out. It does not name the glob,
    /// which may name a private project.
    pub(crate) fn note(path: &str, blob_oid: &str) -> Diagnostic {
        Diagnostic {
            provenance: Provenance {
                path: path.to_string(),
                line: None,
                blob_oid: blob_oid.to_string(),
            },
            severity: Severity::Warn,
            code: DiagCode::ExcludedByConfig,
            message: "the configuration excludes this lockfile's content; not read".into(),
        }
    }
}

/// The format of an npm or Cargo lockfile, by its name, and why it is not
/// read when no reader takes it. `None`: not such a lockfile.
pub fn lock_format(path: &str) -> Option<(LockFormat, LockReason)> {
    let format = match basename(path) {
        "package-lock.json" | "npm-shrinkwrap.json" => LockFormat::Npm,
        "yarn.lock" => LockFormat::Yarn,
        "pnpm-lock.yaml" => LockFormat::Pnpm,
        "Cargo.lock" => LockFormat::Cargo,
        "bun.lock" | "bun.lockb" => LockFormat::Bun,
        b => {
            let branch = b.strip_prefix("pnpm-lock.")?.strip_suffix(".yaml")?;
            return (!branch.is_empty()).then_some((LockFormat::Pnpm, LockReason::BranchLockfile));
        }
    };
    Some((format, LockReason::FormatNotParsed))
}

/// The place of a lockfile and its content decide the rest.
impl std::hash::Hash for LockOccurrence {
    fn hash<H: std::hash::Hasher>(&self, state: &mut H) {
        (&self.path, &self.blob_oid, self.format).hash(state);
    }
}

/// The occurrence of a lockfile that is not read here; `None` when the file
/// is not an npm or Cargo lockfile.
pub(crate) fn unread_lock(path: &str, blob_oid: &str, why: LockReason) -> Option<LockOccurrence> {
    let (format, _) = lock_format(path)?;
    Some(LockOccurrence::unread(
        path.to_string(),
        blob_oid.to_string(),
        format,
        why,
    ))
}

/// The occurrence of a lockfile that is a link, or whose path is not UTF-8;
/// `None` for every other entry. Only the entry itself is looked at: the
/// target of a link is not read.
///
/// A path that is not UTF-8 is written as git quotes it
/// (`"x\377/yarn.lock"`). No two paths are written alike, and none like a
/// UTF-8 path of a lockfile, which does not end in a quote. The exclusion
/// globs do not apply to it, here as in the index.
fn odd_lock(e: &TreeEntry, never: &NeverIndexContent) -> Option<LockOccurrence> {
    let link = e.mode == EntryMode::Symlink;
    if e.mode == EntryMode::Gitlink || (!link && e.path_str().is_some()) {
        return None;
    }
    let (format, _) = lock_format(&String::from_utf8_lossy(&e.path))?;
    let why = if e.path_str().is_some_and(|p| never.matches(p)) {
        LockReason::ExcludedByConfig
    } else if link {
        LockReason::Symlink
    } else {
        LockReason::NotUtf8
    };
    let path = e
        .path_str()
        .map_or_else(|| format!("\"{}\"", escaped(&e.path)), str::to_string);
    Some(LockOccurrence::unread(path, e.oid.clone(), format, why))
}

/// What [`select_files`] decided.
#[derive(Debug, Clone, Default)]
pub struct Selection {
    /// The files to read, in parser then tree order.
    pub selected: Vec<Selected>,
    /// The files that were asked for and are not read.
    pub diagnostics: Vec<Diagnostic>,
    /// The npm and Cargo lockfiles that no parser will be given.
    pub locks: Vec<LockOccurrence>,
}

impl Selection {
    fn skip(&mut self, sel: &Selected, code: DiagCode, message: String, why: LockReason) {
        self.diagnostics.push(Diagnostic {
            provenance: Provenance {
                path: sel.path.clone(),
                line: None,
                blob_oid: sel.blob_oid.clone(),
            },
            severity: Severity::Warn,
            code,
            message,
        });
        self.locks
            .extend(unread_lock(&sel.path, &sel.blob_oid, why));
    }
}

/// The note on a manifest that is a link, or whose path is not UTF-8, and on
/// such a lockfile of Python, NuGet or Gradle; `None` for every other entry.
/// npm's and Cargo's lockfiles have a row that says it ([`odd_lock`]). Only the entry itself is looked at: the
/// target of a link is not read, also when it is a manifest of the same
/// tree, which then says nothing about this place.
///
/// A path that is not UTF-8 is written [`escaped`]. The folders and the
/// name keep their place in it, so the rules on paths apply to it.
fn odd_file(
    e: &TreeEntry,
    parsers: &[&dyn EcosystemParser],
    never: &NeverIndexContent,
) -> Option<Diagnostic> {
    let link = e.mode == EntryMode::Symlink;
    if e.mode == EntryMode::Gitlink || (!link && e.path_str().is_some()) {
        return None;
    }
    let path = e
        .path_str()
        .map_or_else(|| escaped(&e.path), str::to_string);
    let kind = parsers
        .iter()
        .flat_map(|p| p.detect(&[&path]))
        .map(|r| r.kind)
        .find(|k| *k == FileKind::Manifest || lock_format(&path).is_none())?;
    if kind == FileKind::Lockfile && e.path_str().is_some_and(|p| never.matches(p)) {
        return Some(NeverIndexContent::note(&path, &e.oid));
    }
    Some(Diagnostic {
        provenance: Provenance {
            path,
            line: None,
            blob_oid: e.oid.clone(),
        },
        severity: Severity::Warn,
        code: match link {
            true => DiagCode::Symlink,
            false => DiagCode::NotUtf8,
        },
        message: match link {
            true => "a symbolic link; not followed".into(),
            false => "the path is not UTF-8; not read".into(),
        },
    })
}

/// `path` as git writes it between quotes, with every byte outside
/// printable ASCII in octal (`x\377/pom.xml`). No two paths are written
/// alike.
fn escaped(path: &[u8]) -> String {
    let mut s = String::new();
    for &b in path {
        match b {
            b'"' | b'\\' => s.extend(['\\', char::from(b)]),
            b' '..=b'~' => s.push(char::from(b)),
            _ => s.push_str(&format!("\\{b:03o}")),
        }
    }
    s
}

/// Run every parser's `detect` over a tree listing, leave out the lockfiles
/// that `never` matches and apply the size and count caps, without reading
/// anything. What is left out becomes a diagnostic. Symlinks, gitlinks and
/// non-UTF-8 paths are never offered to parsers: a manifest or a lockfile
/// among the first and the last becomes a diagnostic too, but an npm or Cargo
/// lockfile among them has its occurrence and no diagnostic.
pub fn select_files(
    entries: &[TreeEntry],
    parsers: &[&dyn EcosystemParser],
    limits: &Limits,
    never: &NeverIndexContent,
) -> Selection {
    let files: Vec<&TreeEntry> = entries
        .iter()
        .filter(|e| {
            matches!(
                e.mode,
                EntryMode::Regular | EntryMode::Executable | EntryMode::Other(_)
            ) && e.path_str().is_some()
        })
        .collect();
    let paths: Vec<&str> = files.iter().filter_map(|e| e.path_str()).collect();
    let by_path: HashMap<&str, &TreeEntry> = files
        .iter()
        .filter_map(|e| Some((e.path_str()?, *e)))
        .collect();

    // Every request that names a selectable file, in parser then tree order.
    let mut out = Selection {
        diagnostics: entries
            .iter()
            .filter_map(|e| odd_file(e, parsers, never))
            .collect(),
        ..Selection::default()
    };
    let mut cands: Vec<(Selected, u64)> = Vec::new();
    let mut requested: HashSet<&str> = HashSet::new();
    for (pi, parser) in parsers.iter().enumerate() {
        for req in parser.detect(&paths) {
            let Some((path, entry)) = by_path.get_key_value(req.path.as_str()) else {
                continue;
            };
            requested.insert(path);
            let size = entry.size.unwrap_or(0);
            let sel = Selected {
                parser: pi,
                path: req.path,
                blob_oid: entry.oid.clone(),
                kind: req.kind,
            };
            if sel.kind == FileKind::Lockfile && never.matches(&sel.path) {
                out.diagnostics
                    .push(NeverIndexContent::note(&sel.path, &sel.blob_oid));
                out.locks.extend(unread_lock(
                    &sel.path,
                    &sel.blob_oid,
                    LockReason::ExcludedByConfig,
                ));
                continue;
            }
            if size > limits.cap(sel.kind) {
                let message = format!(
                    "{size} bytes exceeds the {:?} cap of {}",
                    sel.kind,
                    limits.cap(sel.kind)
                );
                out.skip(&sel, DiagCode::SizeCap, message, LockReason::SizeCap);
                continue;
            }
            cands.push((sel, size));
        }
    }
    // Lockfiles that no parser asks for: known by name only, never read.
    for e in &files {
        let Some(path) = e.path_str().filter(|p| !requested.contains(p)) else {
            continue;
        };
        let Some((_, why)) = lock_format(path) else {
            continue;
        };
        let why = if never.matches(path) {
            LockReason::ExcludedByConfig
        } else {
            why
        };
        out.locks.extend(unread_lock(path, &e.oid, why));
    }
    out.locks
        .extend(entries.iter().filter_map(|e| odd_lock(e, never)));

    // Admit manifests before lockfiles, so a pile of large lockfiles cannot
    // starve the small files that define modules, under the count cap and
    // the snapshot byte budget.
    let mut admit = vec![false; cands.len()];
    let mut count = 0usize;
    let mut bytes = 0u64;
    for kind in [FileKind::Manifest, FileKind::Lockfile] {
        for (i, (sel, size)) in cands.iter().enumerate() {
            if sel.kind != kind {
                continue;
            }
            if count >= limits.max_files_per_snapshot {
                let message = format!(
                    "more than {} dependency files in this snapshot",
                    limits.max_files_per_snapshot
                );
                out.skip(sel, DiagCode::CountCap, message, LockReason::SnapshotBudget);
                continue;
            }
            match bytes.checked_add(*size) {
                Some(b) if b <= limits.max_snapshot_bytes => bytes = b,
                _ => {
                    let message = format!(
                        "{size} bytes would take this snapshot past its {} byte budget",
                        limits.max_snapshot_bytes
                    );
                    out.skip(sel, DiagCode::SizeCap, message, LockReason::SnapshotBudget);
                    continue;
                }
            }
            count += 1;
            if let Some(a) = admit.get_mut(i) {
                *a = true;
            }
        }
    }
    out.selected = cands
        .into_iter()
        .zip(admit)
        .filter_map(|((sel, _), ok)| ok.then_some(sel))
        .collect();
    out
}

/// A detect helper: request every path whose basename satisfies `pick`.
pub fn detect_by_basename(
    paths: &[&str],
    mut pick: impl FnMut(&str) -> Option<FileKind>,
) -> Vec<FileRequest> {
    paths
        .iter()
        .filter_map(|p| {
            pick(basename(p)).map(|kind| FileRequest {
                path: (*p).to_string(),
                kind,
            })
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// What a parser says of `files` beside a link at `link`: its rows, and its
    /// notes with their files.
    fn beside_a_link(
        parser: &dyn EcosystemParser,
        files: &[(&str, &str)],
        link: Option<&str>,
    ) -> Vec<String> {
        let entry = |mode, path: &str| TreeEntry {
            mode,
            oid: "0".into(),
            size: Some(1),
            path: path.as_bytes().to_vec(),
        };
        let regular = files.iter().map(|(p, _)| entry(EntryMode::Regular, p));
        let mut entries: Vec<TreeEntry> = regular.collect();
        entries.extend(link.map(|p| entry(EntryMode::Symlink, p)));
        let given = files.iter().map(|(p, _)| *p);
        let out = parser.parse(&ParseInput {
            snapshot: &SnapshotId {
                repo_id: "h/r".into(),
                ref_name: "refs/heads/main".into(),
                commit: "0".into(),
            },
            files: &files
                .iter()
                .map(|(path, text)| SourceFile {
                    kind: FileKind::Manifest,
                    path: (*path).to_string(),
                    blob_oid: "0".into(),
                    bytes: text.as_bytes().to_vec(),
                })
                .collect::<Vec<_>>(),
            unread: &unread_manifests(parser.group(), &entries, given),
            gitlinks: &[],
            symlinks: &[],
            superproject_url: "",
            limits: &Limits::DEFAULT,
        });
        let rows = out.dependencies.iter().map(|d| d.coordinate.name.clone());
        let notes = out.diagnostics.iter();
        let notes = notes.map(|d| format!("{}: {}", d.provenance.path, d.message));
        rows.chain(notes).collect()
    }

    /// Each kind of file that can change what others say is told to its parser
    /// when it is there and not given, and the parser says so of the files that
    /// it can change.
    #[test]
    fn a_file_that_matters_and_is_not_given_is_disclosed() {
        use crate::js::JsParser;
        use crate::model::not_in_full::{HOOKS, IMPORTED, OPTIONS, SECTION};
        use crate::python_dotnet::PythonDotnetParser;
        const PNPM: &str =
            r#"{"name": "r", "packageManager": "pnpm@10.0.0", "dependencies": {"b": "1"}}"#;
        const RUSH: &str = "{ // all\n \"pnpmVersion\": \"9.15.9\", \"projects\": [{\"packageName\": \"a\", \"projectFolder\": \"apps/a\"},] }";
        const A: &str = r#"{"name": "a", "dependencies": {"b": "1"}}"#;
        const WEB: &str = "<Project Sdk=\"Microsoft.NET.Sdk.Web\"><PropertyGroup><TargetFramework>net10.0</TargetFramework></PropertyGroup></Project>";
        const EXISTS: &str = "<Project><Import Project=\"docs/c.props\" Condition=\"Exists('docs/c.props')\"/></Project>";
        let rush = [("rush.json", RUSH), ("apps/a/package.json", A)];
        let js: &dyn EcosystemParser = &JsParser;
        let net: &dyn EcosystemParser = &PythonDotnetParser;
        for (parser, files, link, more) in [
            (
                js,
                &[("package.json", PNPM)][..],
                ".pnpmfile.cjs",
                format!("package.json: {HOOKS}"),
            ),
            (
                js,
                &rush,
                "common/config/rush/pnpm-config.json",
                format!("apps/a/package.json: {SECTION}"),
            ),
            (
                js,
                &rush,
                "common/config/subspaces/s/.pnpmfile-subspace.cjs",
                format!("apps/a/package.json: {HOOKS}"),
            ),
            (
                net,
                &[("App.csproj", EXISTS)],
                "docs/c.props",
                format!("App.csproj: {IMPORTED}"),
            ),
            (
                net,
                &[("App.csproj", WEB)],
                "Pages/Home.razor",
                "microsoft.aspnetcore.app.internal.assets".to_string(),
            ),
            (
                net,
                &[("App.csproj", WEB)],
                "Directory.Build.rsp",
                format!("App.csproj: {OPTIONS}"),
            ),
        ] {
            let without = beside_a_link(parser, files, None);
            assert!(!without.contains(&more), "{link} {without:?}");
            let with = beside_a_link(parser, files, Some(link));
            assert!(with.contains(&more), "{link} {with:?}");
        }
        // The comments in the settings of Rush are no reason for a note.
        assert_eq!(beside_a_link(js, &rush, None), ["b"]);
        // This one can take a package from its workspace, which a lockfile
        // rests on.
        let of = |link| beside_a_link(js, &[("m/package.json", A)], link);
        let entry = TreeEntry {
            mode: EntryMode::Symlink,
            oid: "0".into(),
            size: Some(1),
            path: b"pnpm-workspace.yaml".to_vec(),
        };
        let told = unread_manifests(ParserGroup::Js, &[entry], ["m/package.json"]);
        assert_eq!(told, ["pnpm-workspace.yaml"]);
        // No parser has a use for these.
        for link in ["README.md", "a.razor", "x.props", "Cargo.toml"] {
            assert_eq!(of(None), of(Some(link)), "{link}");
        }
    }

    /// What is told to the parsers of a tree with these links and folders.
    fn told(group: ParserGroup, links: &[&str]) -> Vec<String> {
        let entry = |path: &&str| TreeEntry {
            mode: EntryMode::Symlink,
            oid: "0".into(),
            size: Some(1),
            path: path.as_bytes().to_vec(),
        };
        let entries: Vec<TreeEntry> = links.iter().map(entry).collect();
        unread_manifests(group, &entries, [])
    }

    /// Every file that can change what others say, by the parser that is told of it
    /// when it is there and not given.
    #[test]
    fn each_file_that_decides_is_told_to_its_parser_alone() {
        let js = [
            "package.json",
            "pnpm-workspace.yaml",
            "a/.npmrc",
            "binding.gyp",
            ".npm-extension.cjs",
            ".npm-extension.mjs",
            ".pnpmfile.cjs",
            ".pnpmfile.mjs",
            "a/pnpmfile.js",
            "rush.json",
            "a/rush.json",
            "common/config/rush/pnpm-config.json",
            "common/config/rush/.pnpmfile.cjs",
            "common/config/subspaces/s/pnpm-config.json",
            "common/config/subspaces/s/.pnpmfile-subspace.cjs",
        ];
        let cargo = ["Cargo.toml", ".cargo/config.toml", "a/.cargo/config"];
        let net = [
            "Directory.Build.rsp",
            "Pages/Home.razor",
            "Directory.Build.props",
        ];
        let all: Vec<&str> = [&js[..], &cargo, &net].concat();
        // Each alone: beside a configuration of Cargo more files count.
        let of = |group| -> Vec<&str> {
            let is_told = |path: &&&str| !told(group, &[**path]).is_empty();
            all.iter().filter(is_told).copied().collect()
        };
        assert_eq!(of(ParserGroup::Js), js);
        assert_eq!(of(ParserGroup::GoCargo), cargo);
        assert_eq!(of(ParserGroup::PythonDotnet), net);
        for path in [
            "pnpm-config.json",
            "config/rush/pnpm-config.json",
            "README.md",
        ] {
            assert_eq!(told(ParserGroup::Js, &[path]), [""; 0], "{path}");
        }
    }

    /// A folder in the place of a file counts for Cargo, which fails then. The
    /// files of pnpm, Rush and .NET count only as files, also in such a folder and
    /// beside a configuration of Cargo.
    #[test]
    fn a_folder_with_the_name_of_a_file_counts_for_cargo_alone() {
        let links = [
            ".cargo/config.toml/rush.json",
            ".pnpmfile.cjs/a",
            "rush.json/b",
            "more.toml/.npmrc",
            "more.toml/Directory.Build.rsp",
            "Directory.Build.rsp/c.toml",
        ];
        let of = |group| told(group, &links);
        assert_eq!(of(ParserGroup::Js), [links[0], links[3]]);
        assert_eq!(of(ParserGroup::PythonDotnet), [links[4]]);
        // No file is Cargo's configuration here, so nothing can be included.
        assert_eq!(of(ParserGroup::GoCargo), [".cargo/config.toml"]);
        let mut beside = links.to_vec();
        beside[0] = ".cargo/config.toml";
        assert_eq!(
            told(ParserGroup::GoCargo, &beside),
            [
                ".cargo/config.toml",
                "Directory.Build.rsp/c.toml",
                "more.toml"
            ]
        );
    }

    #[test]
    fn roles_follow_path_segments() {
        let r = classify_role;
        assert_eq!(r("go.mod"), ModuleRole::Primary);
        assert_eq!(r("api/go.mod"), ModuleRole::Primary);
        assert_eq!(r("vendor/github.com/x/y/go.work"), ModuleRole::Vendored);
        assert_eq!(
            r("maven-resolver-demos/plugin/src/it/resolve-artifact/pom.xml"),
            ModuleRole::Fixture
        );
        assert_eq!(r("examples/helloworld/go.mod"), ModuleRole::Example);
        assert_eq!(
            r("platform-tooling-support-tests/projects/a/settings.gradle.kts"),
            ModuleRole::Fixture
        );
        assert_eq!(r("tests/resources/sub/.gitmodules"), ModuleRole::Fixture);
        assert_eq!(r("samples/Foo/Foo.csproj"), ModuleRole::Example);
        assert_eq!(r("build-logic/build.gradle.kts"), ModuleRole::BuildLogic);
        // Only whole segments count.
        assert_eq!(r("my-vendored-lib/Cargo.toml"), ModuleRole::Primary);
        assert_eq!(r("src/main/pom.xml"), ModuleRole::Primary);
        assert_eq!(
            r("test/TestDummies/TestDummies.csproj"),
            ModuleRole::Fixture
        );
        assert_eq!(r("tests/module/cjs/package.json"), ModuleRole::Fixture);
        assert_eq!(r("testbed/package.json"), ModuleRole::Example);
        assert_eq!(
            r("packages-private/sfc-playground/src/download/template/package.json"),
            ModuleRole::Example
        );
        assert_eq!(r("node_modules/x/package.json"), ModuleRole::Vendored);
        // Decorated segments: dot / underscore prefixes and dunder suffixes.
        assert_eq!(
            r("pnpr/.fixtures/packages/@pnpm.e2e/circular-symbol/3.1.1/package.json"),
            ModuleRole::Fixture
        );
        assert_eq!(r("e2e/__tests__/a/package.json"), ModuleRole::Fixture);
        assert_eq!(
            r("packages/x/__fixtures__/y/package.json"),
            ModuleRole::Fixture
        );
        assert_eq!(
            r("packages/x/__mocks__/y/package.json"),
            ModuleRole::Fixture
        );
        assert_eq!(r("src/__snapshots__/package.json"), ModuleRole::Fixture);
        assert_eq!(r("_examples/demo/go.mod"), ModuleRole::Example);
        // Other hidden directories hold repo tooling.
        assert_eq!(r(".github/actions/x/package.json"), ModuleRole::BuildLogic);
        assert_eq!(r(".teamcity/pom.xml"), ModuleRole::BuildLogic);
        assert_eq!(r(".bingo/golangci-lint.mod"), ModuleRole::BuildLogic);
        // A later segment still wins over the hidden-directory default.
        assert_eq!(r(".github/test/x/package.json"), ModuleRole::Fixture);
        assert_eq!(r("spec/package.json"), ModuleRole::Fixture);
        assert_eq!(
            r("runtime/JavaScript/spec/imports/builds/node-esm-ts/package.json"),
            ModuleRole::Fixture
        );
        assert_eq!(r("openapi-spec/package.json"), ModuleRole::Primary);
        // Undecorated look-alikes and underscore-only names stay primary.
        assert_eq!(r("mocks/package.json"), ModuleRole::Primary);
        assert_eq!(r("_asm/go.mod"), ModuleRole::Primary);
        assert_eq!(r("packages/_internal/package.json"), ModuleRole::Primary);
        // Names that merely contain "test" stay primary.
        assert_eq!(r("tokio-test/Cargo.toml"), ModuleRole::Primary);
        assert_eq!(
            r("kotlinx-coroutines-test/build.gradle.kts"),
            ModuleRole::Primary
        );
    }

    fn entry(mode: EntryMode, path: &str, size: u64) -> TreeEntry {
        TreeEntry {
            mode,
            oid: "0".repeat(40),
            size: Some(size),
            path: path.as_bytes().to_vec(),
        }
    }

    fn select(
        entries: &[TreeEntry],
        parsers: &[&dyn EcosystemParser],
        limits: &Limits,
    ) -> (Vec<Selected>, Vec<Diagnostic>) {
        let s = select_files(entries, parsers, limits, &NeverIndexContent::default());
        (s.selected, s.diagnostics)
    }

    /// Every link counts, also one with the name of a file, and one whose name
    /// is not text.
    #[test]
    fn every_link_is_given() {
        let mut entries = vec![
            entry(EntryMode::Symlink, "p/chart.js", 1),
            entry(EntryMode::Symlink, "p/LICENSE", 1),
            entry(EntryMode::Regular, "p/x", 1),
        ];
        entries.push(TreeEntry {
            path: b"p/\xff".to_vec(),
            ..entry(EntryMode::Symlink, "", 1)
        });
        assert_eq!(
            symlinks(&entries),
            ["p/chart.js", "p/LICENSE", "p/\u{FFFD}"]
        );
        entries.push(TreeEntry {
            path: b"p/\xff/package.json".to_vec(),
            ..entry(EntryMode::Regular, "", 1)
        });
        let unread = unread_manifests(ParserGroup::Js, &entries, []);
        assert_eq!(unread, ["p/\u{FFFD}/package.json"]);
    }

    /// A linked lockfile of Python, NuGet or Gradle has a note. One of npm or
    /// Cargo has its row, and one that the configuration excludes says that.
    #[test]
    fn a_linked_lockfile_is_noted() {
        let names = [
            "a/uv.lock",
            "a/poetry.lock",
            "a/packages.lock.json",
            "a/gradle.lockfile",
            "a/package-lock.json",
            "a/Cargo.lock",
        ];
        let entries: Vec<TreeEntry> = names
            .iter()
            .map(|n| entry(EntryMode::Symlink, n, 1))
            .collect();
        let parsers = crate::default_parsers();
        let parsers: Vec<&dyn EcosystemParser> = parsers.iter().map(|p| &**p).collect();
        let codes = |never: &NeverIndexContent| -> Vec<(String, DiagCode)> {
            let s = select_files(&entries, &parsers, &Limits::DEFAULT, never);
            assert!(s.selected.is_empty() && s.locks.len() == 2);
            let notes = s.diagnostics.into_iter();
            notes.map(|d| (d.provenance.path, d.code)).collect()
        };
        let want = |code| -> Vec<(String, DiagCode)> {
            names[..4]
                .iter()
                .map(|n| ((*n).to_string(), code))
                .collect()
        };
        assert_eq!(
            codes(&NeverIndexContent::default()),
            want(DiagCode::Symlink)
        );
        let all = NeverIndexContent::new(vec!["a/**".into()]).unwrap();
        assert_eq!(codes(&all), want(DiagCode::ExcludedByConfig));
    }

    #[test]
    fn select_applies_caps_and_skips_links() {
        let entries = vec![
            entry(EntryMode::Regular, "go.mod", 100),
            entry(EntryMode::Symlink, "lib/go.mod", 10),
            entry(EntryMode::Symlink, "lib/Cargo.lock", 10),
            entry(EntryMode::Symlink, "lib/main.go", 10),
            entry(EntryMode::Regular, "big/go.mod", 300 * 1024),
            entry(EntryMode::Regular, "Cargo.lock", 300 * 1024),
            TreeEntry {
                mode: EntryMode::Regular,
                oid: "1".repeat(40),
                size: Some(5),
                path: b"bad\xff\"\\\n/go.mod".to_vec(),
            },
            TreeEntry {
                mode: EntryMode::Symlink,
                oid: "2".repeat(40),
                size: Some(5),
                path: b"\xfe/Cargo.toml".to_vec(),
            },
            TreeEntry {
                mode: EntryMode::Regular,
                oid: "3".repeat(40),
                size: Some(5),
                path: b"bad\xff/main.go".to_vec(),
            },
        ];
        let parser = crate::gomod_cargo::GoCargoParser;
        let parsers: [&dyn EcosystemParser; 1] = [&parser];
        let (sel, diags) = select(&entries, &parsers, &Limits::DEFAULT);
        let paths: Vec<_> = sel.iter().map(|s| s.path.as_str()).collect();
        assert_eq!(paths, ["go.mod", "Cargo.lock"]);
        let notes: Vec<_> = diags
            .iter()
            .map(|d| (d.provenance.path.as_str(), d.code))
            .collect();
        assert_eq!(
            notes,
            [
                ("lib/go.mod", DiagCode::Symlink),
                (r#"bad\377\"\\\012/go.mod"#, DiagCode::NotUtf8),
                (r"\376/Cargo.toml", DiagCode::Symlink),
                ("big/go.mod", DiagCode::SizeCap),
            ]
        );
        assert!(diags.iter().all(|d| d.severity == Severity::Warn));

        // A submodule is no file, whatever it is called.
        let odd = TreeEntry {
            path: b"\xff/go.mod".to_vec(),
            ..entry(EntryMode::Gitlink, "", 0)
        };
        let named = [entry(EntryMode::Gitlink, "vendor/go.mod", 0), odd];
        let (none, notes) = select(&named, &parsers, &Limits::DEFAULT);
        assert!(none.is_empty() && notes.is_empty(), "{notes:?}");

        // A workspace can have a member in it all the same.
        // Two paths that read the same are told apart.
        let same = entry(EntryMode::Gitlink, "\u{FFFD}/go.mod", 0);
        let links = gitlinks(&[&named[..], &[same]].concat());
        let links: Vec<_> = links.iter().map(|g| (g.path.as_str(), g.is_text)).collect();
        assert_eq!(
            links,
            [
                ("vendor/go.mod", true),
                ("\u{FFFD}/go.mod", false),
                ("\u{FFFD}/go.mod", true)
            ]
        );

        let mut with_link = entries.clone();
        with_link.push(TreeEntry {
            mode: EntryMode::Gitlink,
            oid: "a".repeat(40),
            size: None,
            path: b"third_party/googletest".to_vec(),
        });
        let (sel2, _) = select(&with_link, &parsers, &Limits::DEFAULT);
        assert_eq!(sel2.len(), sel.len());
        assert_eq!(
            gitlinks(&with_link),
            [Gitlink {
                path: "third_party/googletest".into(),
                is_text: true,
                commit: "a".repeat(40)
            }]
        );

        let tight = Limits {
            max_files_per_snapshot: 1,
            ..Limits::DEFAULT
        };
        let (sel, diags) = select(&entries, &parsers, &tight);
        assert_eq!(sel.len(), 1);
        assert!(diags.iter().any(|d| d.code == DiagCode::CountCap));
    }

    #[test]
    fn snapshot_byte_budget_bounds_duplicate_blobs() {
        // One 7 MB lockfile blob listed in many directories, plus small
        // manifests that come after the lockfiles in tree order.
        let mut entries = Vec::new();
        for d in 0..20 {
            entries.push(entry(
                EntryMode::Regular,
                &format!("d{d:02}/Cargo.lock"),
                7 * 1024 * 1024,
            ));
        }
        for d in 0..20 {
            entries.push(entry(
                EntryMode::Regular,
                &format!("d{d:02}/Cargo.toml"),
                1000,
            ));
        }
        let parser = crate::gomod_cargo::GoCargoParser;
        let parsers: [&dyn EcosystemParser; 1] = [&parser];
        let limits = Limits {
            max_snapshot_bytes: 30 * 1024 * 1024,
            ..Limits::DEFAULT
        };
        let (sel, diags) = select(&entries, &parsers, &limits);
        let total: u64 = sel
            .iter()
            .map(|s| {
                if s.kind == FileKind::Lockfile {
                    7 * 1024 * 1024
                } else {
                    1000
                }
            })
            .sum();
        assert!(total <= limits.max_snapshot_bytes);
        // Every manifest is admitted; only lockfiles are dropped.
        assert_eq!(
            sel.iter().filter(|s| s.kind == FileKind::Manifest).count(),
            20
        );
        assert_eq!(
            sel.iter().filter(|s| s.kind == FileKind::Lockfile).count(),
            4
        );
        assert_eq!(
            diags.iter().filter(|d| d.code == DiagCode::SizeCap).count(),
            16
        );
        // Selection stays in tree order.
        let paths: Vec<&str> = sel.iter().map(|s| s.path.as_str()).collect();
        let mut sorted = paths.clone();
        sorted.sort_by_key(|p| entries.iter().position(|e| e.path == p.as_bytes()));
        assert_eq!(paths, sorted);
    }

    #[test]
    fn path_helpers() {
        assert_eq!(basename("a/b/go.mod"), "go.mod");
        assert_eq!(basename("go.mod"), "go.mod");
        assert_eq!(dirname("a/b/go.mod"), "a/b");
        assert_eq!(dirname("go.mod"), "");
    }

    /// What one parser says of lockfiles that no parser was given is kept beside
    /// what another one does.
    #[test]
    fn outputs_are_joined_whole() {
        let of = |path: &str| ParseOutput {
            unread_locks: vec![unread_lock(path, "b", LockReason::SizeCap).unwrap()].into(),
            ..ParseOutput::default()
        };
        let mut all = of("a/Cargo.lock");
        all.extend(of("b/package-lock.json"));
        let paths: Vec<&str> = all.unread_locks.iter().map(|l| l.path.as_str()).collect();
        assert_eq!(paths, ["a/Cargo.lock", "b/package-lock.json"]);
    }

    #[test]
    fn limits_pick_cap_by_kind() {
        let l = Limits::DEFAULT;
        assert_eq!(l.cap(FileKind::Manifest), 256 * 1024);
        assert_eq!(l.cap(FileKind::Lockfile), 8 * 1024 * 1024);
    }
}
