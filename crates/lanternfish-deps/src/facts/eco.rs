//! Build facts of the lockfile-driven ecosystems (design build-facts §2.3–§2.7):
//! npm / pnpm / yarn, Go, NuGet, Python and Cargo.
//!
//! Every source here lives in the module's own snapshot, so these facts add
//! no cross-repo leak path: a fact is a pure function of one snapshot's
//! files. The pass reuses the parsers' own output (declared rows, and the
//! `locked` rows they already join from the lockfile to each direct
//! dependency) and reads raw files only for what the rows do not carry
//! ([`EcoInput`]: the `go` directive, `replace` / `exclude` lines, `go.sum`
//! corroboration, npm overrides, Cargo `[patch]`, per-framework NuGet lock
//! entries, lockfiles that are present but not parsed).
//!
//! Per module, the sources are its lockfile (when one covers it) then the
//! module itself; [`super::Combine::First`] makes the lockfile beat the
//! declaration for `build` while `declared` keeps the declaration.

use std::cmp::Ordering;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};

use serde::{Deserialize, Serialize};

use super::{
    Candidate, CheckKind, Cite, Combine, Fact, Hop, ModuleFacts, Role, Slot, Source, SourceKind,
    ValueKind,
};
use crate::model::{
    DepSource, Dependency, Diagnostic, Ecosystem, Module, Resolution, SnapshotId, unknown_lock,
};
use crate::parser::{FileKind, NeverIndexContent, ParseOutput, SourceFile};
use crate::python_dotnet::{
    LEFT_OUT_BY_MARKER, OR_NONE, bare_version, has_place, has_row_per_scope, is_left_out,
    is_one_of, left_out_reason, locked_reason, without_doubt,
};
use crate::version::{Version, is_wanted, parse_range};

/// The ecosystems this pass covers.
pub const ECOSYSTEMS: [Ecosystem; 5] = [
    Ecosystem::Npm,
    Ecosystem::Go,
    Ecosystem::Nuget,
    Ecosystem::Pypi,
    Ecosystem::Cargo,
];

/// Lockfiles that are recognized but never parsed (design §2.3, §2.6 gaps):
/// their presence is `lock_unparsed`.
const UNPARSED_LOCKS: [(&str, Ecosystem); 4] = [
    ("bun.lock", Ecosystem::Npm),
    ("bun.lockb", Ecosystem::Npm),
    ("Pipfile.lock", Ecosystem::Pypi),
    ("pdm.lock", Ecosystem::Pypi),
];

/// Entries kept from one `go.sum` (only the required `(module, version)`
/// pairs of the sibling `go.mod`, so the input stays small).
const MAX_GO_SUM_BYTES: u64 = 8 * 1024 * 1024;

fn basename(p: &str) -> &str {
    p.rsplit('/').next().unwrap_or(p)
}

fn dirname(p: &str) -> &str {
    p.rsplit_once('/').map_or("", |(d, _)| d)
}

/// A lockfile the parser group was handed.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub struct LockFile {
    /// Ecosystem.
    pub ecosystem: Ecosystem,
    /// Path.
    pub path: String,
    /// Blob.
    pub blob_oid: String,
}

/// `(old, old_version, new, new_version, line)` of a `replace`.
pub type GoReplace = (String, Option<String>, String, Option<String>, u32);

/// The `go` / `toolchain` directives and `replace` / `exclude` lines of one
/// go.mod or go.work.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct GoMod {
    /// Path of the go.mod / go.work.
    pub path: String,
    /// Blob.
    pub blob_oid: String,
    /// `go 1.21` and its line.
    pub go: Option<(String, u32)>,
    /// `toolchain go1.22.1` and its line.
    pub toolchain: Option<(String, u32)>,
    /// `(old, old_version, new, new_version, line)`.
    pub replaces: Vec<GoReplace>,
    /// `(module, version, line)`.
    pub excludes: Vec<(String, String, u32)>,
    /// The sibling `go.sum`: `(path, blob)` when present.
    pub sum: Option<(String, String)>,
    /// `module version` pairs of this file's requires that have a
    /// `<module> <version>/go.mod` line in the sibling `go.sum`.
    pub sum_present: BTreeSet<String>,
}

/// One npm override / resolution (design §2.3).
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub struct NpmOverride {
    /// The package.json that declares it.
    pub path: String,
    /// Blob.
    pub blob_oid: String,
    /// `overrides`, `resolutions` or `pnpm.overrides`.
    pub field: String,
    /// The (last) package name the override targets, normalized.
    pub name: String,
    /// The override's literal spec, `None` for a nested object.
    pub spec: Option<String>,
    /// Line.
    pub line: u32,
}

/// One literal Cargo `[patch.<registry>]` / `[replace]` entry.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub struct CargoPatch {
    /// The Cargo.toml.
    pub path: String,
    /// Blob.
    pub blob_oid: String,
    /// Crate name, normalized.
    pub name: String,
    /// `path`, `git` or `version`.
    pub how: String,
    /// The literal value.
    pub value: String,
    /// Line.
    pub line: u32,
}

/// One NuGet `packages.lock.json` entry under one target framework.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub struct NugetLockEntry {
    /// The lockfile.
    pub path: String,
    /// Blob.
    pub blob_oid: String,
    /// Target framework moniker.
    pub tfm: String,
    /// Package id, normalized.
    pub id: String,
    /// `Direct`, `Transitive`, `CentralTransitive`, ...
    pub kind: String,
    /// `requested`, when present.
    pub requested: Option<String>,
    /// `resolved`.
    pub resolved: Option<String>,
    /// Line of the entry.
    pub line: Option<u32>,
}

/// What a lockfile records about one declared `(module dir, name)`: the
/// evidence the agreement check classifies a disagreement by.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub struct LockEvidence {
    /// The lockfile.
    pub lock_path: String,
    /// The declaring module's directory.
    pub module_dir: String,
    /// Normalized name.
    pub name: String,
    /// Whether the name occurs anywhere in the lockfile's text. `false` is
    /// definite (a plain substring search); `true` may over-report.
    pub present: bool,
    /// The specifier the lockfile recorded for this importer and name
    /// (pnpm `importers.<dir>.<section>.<name>.specifier`, package-lock
    /// v2/v3 `packages.<dir>.<section>.<name>`, uv `requires-dist`), when
    /// the format records one.
    pub recorded: Option<String>,
    /// The format records importers and has none for this module's
    /// directory (`Some(false)`); `None` when the format records none.
    pub importer_recorded: Option<bool>,
    /// The lockfile resolves the name to a local source (uv / poetry
    /// `editable`, `directory`, `virtual`), which no version pins.
    pub local: bool,
    /// The override the lockfile records as applied to the name (pnpm-lock
    /// `overrides:`).
    pub lock_override: Option<String>,
    /// What the lockfile itself says this importer resolves the name to:
    /// `(None, v)` for an importer-level record (pnpm `importers.<dir>`
    /// `version`, package-lock's nearest `node_modules/<name>` from the
    /// importer's directory up), `(Some(spec), v)` per yarn descriptor.
    pub self_version: Vec<(Option<String>, String)>,
    /// Whether the importer's own lock record lists the dependency: Cargo
    /// (the module's `[[package]]` entry) and package-lock v1 (the
    /// top-level `dependencies`). `None` when the format has no such
    /// record for the module.
    pub listed: Option<bool>,
}

/// `[tool.uv] override-dependencies` of one pyproject.toml: uv installs what
/// they say, whatever a requirement says.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UvOverrides {
    /// The pyproject.toml.
    pub path: String,
    /// Its blob.
    pub blob_oid: String,
    /// It is the root of a workspace, so they are for its members too.
    pub workspace: bool,
    /// Normalized name to what they say of the version, and the line.
    pub of: BTreeMap<String, (String, u32)>,
}

/// What the lockfile ecosystems' facts need beyond the parser rows: one
/// snapshot's raw-file summaries, independent of the snapshot's identity
/// (so cacheable by blob set).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct EcoInput {
    /// Lockfiles the parsers were handed.
    pub lockfiles: Vec<LockFile>,
    /// Lockfiles present but never parsed (`bun.lock`, `Pipfile.lock`, ...),
    /// and those in a format of a version that is not known.
    pub unparsed: Vec<LockFile>,
    /// go.mod / go.work summaries.
    pub go: Vec<GoMod>,
    /// npm overrides / resolutions.
    pub npm_overrides: Vec<NpmOverride>,
    /// The pyproject.toml files with overrides of uv, or the root of a
    /// workspace, by folder.
    pub uv: BTreeMap<String, UvOverrides>,
    /// Cargo patches.
    pub cargo_patches: Vec<CargoPatch>,
    /// Cargo workspaces: `(root dir, members globs, exclude globs)`.
    pub cargo_workspaces: Vec<(String, Vec<String>, Vec<String>)>,
    /// NuGet lock entries per framework (declared ids only).
    pub nuget_locks: Vec<NugetLockEntry>,
    /// Lock evidence for declared names.
    pub evidence: Vec<LockEvidence>,
    /// `(path, line)` of Python declarations whose line carries a PEP 508
    /// marker (`; python_version < "3.8"`).
    pub marker_lines: BTreeSet<(String, u32)>,
}

/// Whether the facts pass wants this file among a non-JVM group's files.
pub fn wants(path: &str) -> bool {
    crate::python_dotnet::is_nuget_lock(path)
        || matches!(
            basename(path),
            "go.mod"
                | "go.work"
                | "go.sum"
                | "package.json"
                | "pnpm-workspace.yaml"
                | "Cargo.toml"
                | "package-lock.json"
                | "npm-shrinkwrap.json"
                | "pnpm-lock.yaml"
                | "yarn.lock"
                | "Cargo.lock"
                | "poetry.lock"
                | "uv.lock"
                | "pyproject.toml"
        )
        || (path.ends_with(".txt") && path.contains("require"))
}

/// Files the facts pass reads that no parser selects: every `go.sum`
/// (regular blobs within the lockfile cap, at most 256 per snapshot). One
/// that `never` matches is left out, with a diagnostic.
pub fn extra_paths(
    entries: &[lanternfish_core::TreeEntry],
    limits: &crate::parser::Limits,
    never: &NeverIndexContent,
) -> (Vec<(String, String)>, Vec<Diagnostic>) {
    use lanternfish_core::EntryMode;
    let mut excluded = Vec::new();
    let paths = entries
        .iter()
        .filter(|e| matches!(e.mode, EntryMode::Regular | EntryMode::Executable))
        .filter(|e| {
            e.size
                .is_some_and(|n| n <= limits.max_lockfile_bytes.min(MAX_GO_SUM_BYTES))
        })
        .filter_map(|e| {
            let p = e.path_str()?;
            (basename(p) == "go.sum" && !p.split('/').any(|s| s == "vendor"))
                .then(|| (p.to_string(), e.oid.clone()))
        })
        .filter(|(p, oid)| {
            let out = never.matches(p);
            if out {
                excluded.push(NeverIndexContent::note(p, oid));
            }
            !out
        })
        .take(256)
        .collect();
    (paths, excluded)
}

/// Lockfiles present in the tree that are never parsed (presence only;
/// nothing is read).
pub fn unparsed_locks(entries: &[lanternfish_core::TreeEntry]) -> Vec<LockFile> {
    use lanternfish_core::EntryMode;
    unparsed_from_paths(
        entries
            .iter()
            .filter(|e| matches!(e.mode, EntryMode::Regular | EntryMode::Executable))
            .filter_map(|e| Some((e.path_str()?, e.oid.as_str()))),
    )
}

/// [`unparsed_locks`] over `(path, blob)` pairs.
pub fn unparsed_from_paths<'a>(paths: impl Iterator<Item = (&'a str, &'a str)>) -> Vec<LockFile> {
    let mut v: Vec<LockFile> = paths
        .filter_map(|(p, oid)| {
            if p.split('/').any(|s| s == "node_modules" || s == "vendor") {
                return None;
            }
            let b = basename(p);
            UNPARSED_LOCKS
                .iter()
                .find(|(n, _)| *n == b)
                .map(|(_, eco)| LockFile {
                    ecosystem: *eco,
                    path: p.to_string(),
                    blob_oid: oid.to_string(),
                })
        })
        .take(1024)
        .collect();
    v.sort();
    v
}

impl EcoInput {
    /// Summaries of one parser group's files (plus the facts-only
    /// `go.sum` extras). Pure.
    pub fn from_files(files: &[SourceFile], group: &ParseOutput) -> Self {
        let mut out = EcoInput::default();
        // Declared names per module directory and ecosystem.
        let mut declared: BTreeMap<(Ecosystem, String), BTreeSet<String>> = BTreeMap::new();
        let mut decl_lines: BTreeSet<(String, u32)> = BTreeSet::new();
        let cargo_names: BTreeMap<String, String> = group
            .modules
            .iter()
            .filter(|m| m.ecosystem == Ecosystem::Cargo)
            .filter_map(|m| Some((m.path.clone(), m.name.clone()?)))
            .collect();
        for d in &group.dependencies {
            if !is_decl(d) {
                continue;
            }
            let Some(m) = group.modules.get(d.module.0 as usize) else {
                continue;
            };
            declared
                .entry((d.coordinate.ecosystem, m.path.clone()))
                .or_default()
                .insert(d.coordinate.name.clone());
            if let (Ecosystem::Pypi, Some(l)) = (d.coordinate.ecosystem, d.provenance.line) {
                decl_lines.insert((d.provenance.path.clone(), l));
            }
        }
        let sums: HashMap<&str, &SourceFile> = files
            .iter()
            .filter(|f| basename(&f.path) == "go.sum")
            .map(|f| (dirname(&f.path), f))
            .collect();
        let unknown: HashSet<&str> = group
            .diagnostics
            .iter()
            .filter(|d| d.message.starts_with(unknown_lock::PREFIX))
            .map(|d| d.provenance.path.as_str())
            .collect();
        for f in files {
            let b = match crate::python_dotnet::is_nuget_lock(&f.path) {
                true => "packages.lock.json",
                false => basename(&f.path),
            };
            let eco = match b {
                "package-lock.json" | "npm-shrinkwrap.json" | "pnpm-lock.yaml" | "yarn.lock" => {
                    Some(Ecosystem::Npm)
                }
                "Cargo.lock" => Some(Ecosystem::Cargo),
                "poetry.lock" | "uv.lock" => Some(Ecosystem::Pypi),
                "packages.lock.json" => Some(Ecosystem::Nuget),
                _ => None,
            };
            if let (Some(e), FileKind::Lockfile) = (eco, f.kind) {
                let lock = LockFile {
                    ecosystem: e,
                    path: f.path.clone(),
                    blob_oid: f.blob_oid.clone(),
                };
                if unknown.contains(f.path.as_str()) {
                    out.unparsed.push(lock);
                    continue;
                }
                out.lockfiles.push(lock);
            }
            let Ok(text) = std::str::from_utf8(&f.bytes) else {
                continue;
            };
            match b {
                "go.mod" | "go.work" => {
                    out.go
                        .push(read_gomod(f, text, sums.get(dirname(&f.path)).copied()));
                }
                "package.json" => read_npm_overrides(&mut out.npm_overrides, f, text),
                "pnpm-workspace.yaml" => read_pnpm_overrides(&mut out.npm_overrides, f, text),
                "pyproject.toml" => {
                    if let Some((of, workspace)) = crate::python_dotnet::uv_overrides(text) {
                        let overrides = UvOverrides {
                            path: f.path.clone(),
                            blob_oid: f.blob_oid.clone(),
                            workspace,
                            of,
                        };
                        out.uv.insert(dirname(&f.path).to_string(), overrides);
                    }
                }
                "Cargo.toml" => {
                    read_cargo_patches(&mut out.cargo_patches, f, text);
                    if let Ok(t) = crate::gomod_cargo::toml::parse(text, 64) {
                        if let Some(w) = t.table("workspace") {
                            let globs = |k: &str| -> Vec<String> {
                                w.array(k)
                                    .unwrap_or_default()
                                    .iter()
                                    .filter_map(|v| match v {
                                        crate::gomod_cargo::toml::Value::Str(s) => Some(s.clone()),
                                        _ => None,
                                    })
                                    .take(4096)
                                    .collect()
                            };
                            out.cargo_workspaces.push((
                                dirname(&f.path).to_string(),
                                globs("members"),
                                globs("exclude"),
                            ));
                        }
                    }
                }
                "packages.lock.json" => read_nuget_lock(&mut out.nuget_locks, f, text),
                _ => {}
            }
            if let (Some(e), FileKind::Lockfile) = (eco, f.kind) {
                lock_evidence(&mut out.evidence, f, text, e, &declared, &cargo_names);
            }
            if b == "pyproject.toml" || b.ends_with(".txt") {
                for (n, line) in text.split('\n').enumerate() {
                    let ln = u32::try_from(n + 1).unwrap_or(u32::MAX);
                    if line.contains(';') && decl_lines.contains(&(f.path.clone(), ln)) {
                        out.marker_lines.insert((f.path.clone(), ln));
                    }
                }
            }
        }
        // NuGet entries: only ids some project declares (the per-framework
        // detail of transitive entries is not used).
        let nuget_ids: BTreeSet<&String> = declared
            .iter()
            .filter(|((e, _), _)| *e == Ecosystem::Nuget)
            .flat_map(|(_, v)| v.iter())
            .collect();
        out.nuget_locks
            .retain(|n| nuget_ids.contains(&n.id) || n.kind == "CentralTransitive");
        out
    }

    /// Append another group's summary.
    pub fn extend(&mut self, other: EcoInput) {
        self.lockfiles.extend(other.lockfiles);
        self.unparsed.extend(other.unparsed);
        self.go.extend(other.go);
        self.npm_overrides.extend(other.npm_overrides);
        self.uv.extend(other.uv);
        self.cargo_patches.extend(other.cargo_patches);
        self.cargo_workspaces.extend(other.cargo_workspaces);
        self.nuget_locks.extend(other.nuget_locks);
        self.evidence.extend(other.evidence);
        self.marker_lines.extend(other.marker_lines);
    }
}

/// Evidence of one lockfile for every declared name of the modules it can
/// cover (its own directory and below).
fn lock_evidence(
    out: &mut Vec<LockEvidence>,
    f: &SourceFile,
    text: &str,
    e: Ecosystem,
    declared: &BTreeMap<(Ecosystem, String), BTreeSet<String>>,
    cargo_names: &BTreeMap<String, String>,
) {
    let ldir = dirname(&f.path);
    let lower = text.to_ascii_lowercase();
    let recorded = recorded_specs(basename(&f.path), text);
    let covered = || {
        let all = declared.iter();
        all.filter(|((de, mdir), _)| *de == e && under(mdir, ldir))
    };
    let spelled = |name: &str| -> Vec<String> {
        match e {
            Ecosystem::Cargo => vec![name.to_string(), name.replace('-', "_")],
            Ecosystem::Pypi => vec![
                name.to_string(),
                name.replace('-', "_"),
                name.replace('-', "."),
            ],
            _ => vec![name.to_ascii_lowercase()],
        }
    };
    let names: HashSet<&str> = covered()
        .flat_map(|(_, names)| names.iter().map(String::as_str))
        .collect();
    // One module can declare thousands of names and the file be as long, so
    // the text and what it records are gone through once for all of them.
    let found = occurring(&lower, names.iter().flat_map(|n| spelled(n)).collect());
    let descriptors = descriptors(&recorded, &names);
    for ((_, mdir), names) in covered() {
        let cargo_deps: Option<HashSet<String>> = cargo_names.get(mdir).and_then(|pkg| {
            let deps = recorded.get(&("\0cargo_pkg".to_string(), pkg.clone()))?;
            let deps = deps.split('\x1f');
            Some(
                deps.map(|d| crate::model::normalize_name(Ecosystem::Cargo, d))
                    .collect(),
            )
        });
        let rel = if mdir == ldir {
            ".".to_string()
        } else if ldir.is_empty() {
            mdir.clone()
        } else {
            mdir[ldir.len() + 1..].to_string()
        };
        for name in names {
            if out.len() > 200_000 {
                return;
            }
            let present = spelled(name).iter().any(|n| found.contains(n));
            let importer_recorded = recorded
                .contains_key(&("\0format".to_string(), String::new()))
                .then(|| recorded.contains_key(&(rel.clone(), "\0importer".to_string())));
            let recorded_spec = recorded
                .get(&(rel.clone(), name.clone()))
                .or_else(|| recorded.get(&("*".to_string(), name.clone())))
                .cloned();
            out.push(LockEvidence {
                lock_path: f.path.clone(),
                module_dir: mdir.clone(),
                name: name.clone(),
                present,
                recorded: recorded_spec,
                importer_recorded,
                local: recorded.contains_key(&("\0local".to_string(), name.clone())),
                lock_override: recorded
                    .get(&("\0override".to_string(), name.clone()))
                    .cloned(),
                self_version: self_versions(&recorded, &descriptors, &rel, name),
                listed: if recorded.contains_key(&("\0v1".to_string(), String::new())) {
                    // package-lock v1 covers its own directory only.
                    (rel == ".")
                        .then(|| recorded.contains_key(&("\0nm\0.".to_string(), name.clone())))
                } else {
                    cargo_deps.as_ref().map(|deps| deps.contains(name))
                },
            });
        }
    }
}

/// Up to this many names are looked for one by one. For more of them a table
/// is as fast or faster.
const FEW_NAMES: usize = 100;

/// One table for the names of [`occurring`] has no more nodes than this and
/// those of one name, which is at most half as long.
const TABLE_NODES: usize = 1 << 15;

/// Which of these occur anywhere in a text. Names that fit in one table are
/// looked for with that, and the text is gone through once. More of them are
/// first looked for by a hash of one end: that goes through the text once or
/// twice for each power of two among their lengths. Only names that have both
/// ends in common with many others, in a text that has those often, can use up
/// the steps for that. What is left then is put in tables, and the text is gone
/// through once for each: the time goes by the product of the two lengths,
/// divided by [`TABLE_NODES`]. Names that are longer than half of that are
/// looked for one by one.
fn occurring(text: &str, names: HashSet<String>) -> HashSet<String> {
    if names.len() <= FEW_NAMES {
        return names.into_iter().filter(|n| text.contains(n)).collect();
    }
    let mut found = HashSet::new();
    let mut names: Vec<String> = names.into_iter().collect();
    if names.iter().map(String::len).sum::<usize>() > TABLE_NODES {
        for end in [End::Last, End::First] {
            names = look_by_end(text.as_bytes(), names, end, &mut found);
        }
    }
    let mut some: Vec<String> = Vec::new();
    let mut nodes = 0;
    for name in names {
        // A table for one or two names takes longer than to look for each.
        if name.len() > TABLE_NODES / 2 {
            if text.contains(&name) {
                found.insert(name);
            }
            continue;
        }
        nodes += name.len();
        some.push(name);
        if nodes >= TABLE_NODES {
            look_for(text, std::mem::take(&mut some), &mut found);
            nodes = 0;
        }
    }
    look_for(text, some, &mut found);
    found
}

/// The end of a name that is looked for first.
#[derive(Clone, Copy)]
enum End {
    First,
    Last,
}

/// Look for names by a hash of so many bytes at one end as the greatest power
/// of two that is in their length (Rabin and Karp). Returns those that it was
/// too much work for.
fn look_by_end(
    text: &[u8],
    names: Vec<String>,
    end: End,
    found: &mut HashSet<String>,
) -> Vec<String> {
    let mut by_size: BTreeMap<usize, Vec<String>> = BTreeMap::new();
    for name in names {
        match name.len().checked_ilog2() {
            Some(log) => by_size.entry(1 << log).or_default().push(name),
            // The empty one is in every text.
            None => {
                found.insert(name);
            }
        }
    }
    let mut steps = text.len().saturating_mul(4);
    let mut left = Vec::new();
    for (size, names) in by_size {
        if size <= text.len() {
            left.extend(look_by_hash(text, names, (size, end), &mut steps, found));
        }
    }
    left
}

/// The same for names of which `size` bytes at that end are hashed. The bytes
/// are compared wherever the hash agrees, so it decides on the time alone.
fn look_by_hash(
    text: &[u8],
    names: Vec<String>,
    (size, end): (usize, End),
    steps: &mut usize,
    found: &mut HashSet<String>,
) -> Vec<String> {
    const BASE: u64 = 0x9e37_79b9_7f4a_7c15;
    let add = |hash: u64, b: u8| hash.wrapping_mul(BASE).wrapping_add(u64::from(b));
    let hash_of = |bytes: &[u8]| bytes.iter().fold(0, |hash, b| add(hash, *b));
    let mut names: Vec<(u64, String)> = names
        .into_iter()
        .map(|name| {
            let bytes = name.as_bytes();
            let bytes = match end {
                End::First => &bytes[..size],
                End::Last => &bytes[bytes.len() - size..],
            };
            (hash_of(bytes), name)
        })
        .collect();
    names.sort_unstable();
    // Most places in the text are passed over by a look at one bit.
    let log = (names.len() * 32).ilog2();
    let bit_of = |hash: u64| (hash.wrapping_mul(BASE) >> (64 - log)) as usize;
    let mut bits = vec![0u64; (1 << log) / 64 + 1];
    for (hash, _) in &names {
        bits[bit_of(*hash) / 64] |= 1 << (bit_of(*hash) % 64);
    }
    // What the byte that is `size` back counts for.
    let gone = (0..size).fold(1u64, |power, _| power.wrapping_mul(BASE));
    let mut hash = 0;
    for (i, b) in text.iter().enumerate() {
        hash = add(hash, *b);
        if i >= size {
            hash = hash.wrapping_sub(gone.wrapping_mul(u64::from(text[i - size])));
        }
        if i + 1 < size || bits[bit_of(hash) / 64] >> (bit_of(hash) % 64) & 1 == 0 {
            continue;
        }
        let first = names.partition_point(|(h, _)| *h < hash);
        *steps = steps.saturating_sub(1);
        for (_, name) in names[first..].iter_mut().take_while(|(h, _)| *h == hash) {
            *steps = steps.saturating_sub(1 + name.len() / 64);
            let is_here = match end {
                End::First => text[i + 1 - size..].starts_with(name.as_bytes()),
                End::Last => text[..=i].ends_with(name.as_bytes()),
            };
            // An empty one is left in the place of a name that was found.
            if is_here && !name.is_empty() {
                found.insert(std::mem::take(name));
            }
            if *steps == 0 {
                break;
            }
        }
        if *steps == 0 {
            let left = names.into_iter().map(|(_, name)| name);
            return left.filter(|name| !name.is_empty()).collect();
        }
    }
    Vec::new()
}

/// The same for the names of one table (Aho and Corasick). It says for each
/// node, which is the start of a name, and each byte where to go on: to the
/// longest end of what was matched that is the start of a name too.
fn look_for(text: &str, names: Vec<String>, found: &mut HashSet<String>) {
    const ROOT: u32 = 0;
    // The bytes that no name has are one kind, the first.
    let mut kind = [0usize; 256];
    let mut kinds = 1;
    for b in names.iter().flat_map(|n| n.bytes()) {
        if kind[usize::from(b)] == 0 {
            kind[usize::from(b)] = kinds;
            kinds += 1;
        }
    }
    // The nodes below each one; the root is below none.
    let mut next: Vec<u32> = vec![ROOT; kinds];
    let ends: Vec<u32> = names
        .iter()
        .map(|name| {
            name.bytes().fold(ROOT, |at, b| {
                let to = at as usize * kinds + kind[usize::from(b)];
                if next[to] == ROOT {
                    next[to] = (next.len() / kinds) as u32;
                    next.resize(next.len() + kinds, ROOT);
                }
                next[to]
            })
        })
        .collect();
    // Where a node has none below it, it goes on like the longest shorter one,
    // which comes before it in this order.
    let mut shorter = vec![ROOT; next.len() / kinds];
    let mut order = vec![ROOT];
    let mut i = 0;
    while let Some(&node) = order.get(i) {
        i += 1;
        for k in 0..kinds {
            let to = node as usize * kinds + k;
            let of_shorter = match node {
                ROOT => ROOT,
                _ => next[shorter[node as usize] as usize * kinds + k],
            };
            match next[to] {
                ROOT => next[to] = of_shorter,
                below => {
                    shorter[below as usize] = of_shorter;
                    order.push(below);
                }
            }
        }
    }
    let mut seen = vec![false; shorter.len()];
    seen[ROOT as usize] = true;
    let mut at = ROOT;
    for b in text.bytes() {
        at = next[at as usize * kinds + kind[usize::from(b)]];
        seen[at as usize] = true;
    }
    for node in order.into_iter().rev() {
        if seen[node as usize] {
            seen[shorter[node as usize] as usize] = true;
        }
    }
    let all = names.into_iter().zip(ends);
    found.extend(all.filter(|(_, end)| seen[*end as usize]).map(|(n, _)| n));
}

/// Of each name the yarn descriptors: the specifier, and the version.
type Descriptors<'r> = HashMap<&'r str, Vec<(&'r str, &'r str)>>;

fn descriptors<'r>(
    recorded: &'r HashMap<(String, String), String>,
    names: &HashSet<&str>,
) -> Descriptors<'r> {
    let longest = names.iter().map(|n| n.len()).max().unwrap_or(0);
    let mut out: Descriptors<'r> = HashMap::new();
    for ((k1, k2), v) in recorded {
        let Some(d) = k2.strip_prefix("\0v\0").filter(|_| k1 == "*") else {
            continue;
        };
        let ends = d.match_indices('@').map(|(at, _)| at);
        for at in ends.take_while(|at| *at <= longest) {
            if names.contains(&d[..at]) {
                out.entry(&d[..at]).or_default().push((&d[at + 1..], v));
            }
        }
    }
    out
}

/// What the lock itself resolves `name` to for the importer at `rel`
/// (see [`LockEvidence::self_version`]).
fn self_versions(
    recorded: &HashMap<(String, String), String>,
    descriptors: &Descriptors<'_>,
    rel: &str,
    name: &str,
) -> Vec<(Option<String>, String)> {
    let mut out = Vec::new();
    if let Some(v) = recorded.get(&(rel.to_string(), format!("\0v\0{name}"))) {
        out.push((None, v.clone()));
    }
    // package-lock: npm resolves from the importer's directory upward.
    let mut dir = rel.to_string();
    for _ in 0..64 {
        if let Some(v) = recorded.get(&(format!("\0nm\0{dir}"), name.to_string())) {
            out.push((None, v.clone()));
            break;
        }
        if dir == "." {
            break;
        }
        dir = match dir.rsplit_once('/') {
            Some((p, _)) => p.to_string(),
            None => ".".to_string(),
        };
    }
    // yarn: every descriptor of the name.
    for (sp, v) in descriptors.get(name).into_iter().flatten() {
        out.push((Some(sp.to_string()), v.to_string()));
    }
    out.sort();
    out.truncate(16);
    out
}

/// `(importer dir relative to the lock, name) → specifier` as the
/// lockfile recorded it, for the formats that record one: pnpm-lock
/// (`importers`, or the v5 top-level `specifiers`), package-lock v2/v3
/// (`packages[""]` / `packages["<dir>"]`) and uv.lock (`requires-dist` of
/// the editable / virtual root packages, importer `.`).
fn recorded_specs(base: &str, text: &str) -> HashMap<(String, String), String> {
    let mut out = HashMap::new();
    match base {
        "pnpm-lock.yaml" => {
            let mut in_importers = false;
            let mut in_specifiers = false;
            let mut in_overrides = false;
            let mut importer = String::new();
            let mut name = String::new();
            for raw in text.lines() {
                if out.len() > 200_000 {
                    break;
                }
                let indent = raw.len() - raw.trim_start().len();
                let t = raw.trim();
                if t.is_empty() || t.starts_with('#') {
                    continue;
                }
                let unq = |s: &str| s.trim().trim_matches(['\'', '"']).to_string();
                if indent == 0 {
                    in_importers = t == "importers:";
                    in_specifiers = t == "specifiers:";
                    in_overrides = t == "overrides:";
                    continue;
                }
                // The overrides pnpm applied (from package.json
                // `pnpm.overrides` or pnpm-workspace.yaml `overrides`).
                if in_overrides && indent == 2 {
                    if let Some((k, v)) = t.split_once(": ") {
                        let target = norm_npm(override_target(&unq(k)));
                        out.insert(("\0override".to_string(), target), unq(v));
                    }
                    continue;
                }
                if in_specifiers && indent == 2 {
                    if let Some((k, v)) = t.split_once(": ") {
                        out.insert((".".to_string(), norm_npm(&unq(k))), unq(v));
                    }
                    continue;
                }
                if !in_importers {
                    continue;
                }
                match indent {
                    2 => {
                        importer = unq(t.trim_end_matches(':'));
                        out.insert(("\0format".to_string(), String::new()), String::new());
                        out.insert((importer.clone(), "\0importer".to_string()), String::new());
                    }
                    6 => name = norm_npm(&unq(t.trim_end_matches(':'))),
                    8 => {
                        if let Some(v) = t.strip_prefix("specifier:") {
                            out.insert((importer.clone(), name.clone()), unq(v));
                        } else if let Some(v) = t.strip_prefix("version:") {
                            let v = unq(v);
                            let v = v.split('(').next().unwrap_or("").to_string();
                            if !v.starts_with("link:") && !v.is_empty() {
                                out.insert((importer.clone(), format!("\0v\0{name}")), v);
                            }
                        }
                    }
                    _ => {}
                }
            }
        }
        "package-lock.json" | "npm-shrinkwrap.json" => {
            let Ok(v) = serde_json::from_str::<serde_json::Value>(text) else {
                return out;
            };
            let Some(pk) = v.get("packages").and_then(|p| p.as_object()) else {
                // v1: the top-level `dependencies` are what the root
                // importer resolves each name to (no specifier recorded).
                if let Some(deps) = v.get("dependencies").and_then(|d| d.as_object()) {
                    out.insert(("\0v1".to_string(), String::new()), String::new());
                    for (n, d) in deps.iter().take(200_000) {
                        if let Some(ver) = d.get("version").and_then(|x| x.as_str()) {
                            out.insert(("\0nm\0.".to_string(), norm_npm(n)), ver.to_string());
                        }
                    }
                }
                return out;
            };
            for (dir, p) in pk {
                if let Some(i) = dir.rfind("node_modules/") {
                    if let Some(v) = p.get("version").and_then(|v| v.as_str()) {
                        // `<importer dir>/node_modules/<name>`, keyed for the
                        // nearest-first lookup.
                        let owner = dir[..i].trim_end_matches('/');
                        let owner = if owner.is_empty() { "." } else { owner };
                        let n = &dir[i + "node_modules/".len()..];
                        out.insert((format!("\0nm\0{owner}"), norm_npm(n)), v.to_string());
                    }
                    continue;
                }
                let importer = if dir.is_empty() { "." } else { dir.as_str() };
                out.insert(("\0format".to_string(), String::new()), String::new());
                out.insert(
                    (importer.to_string(), "\0importer".to_string()),
                    String::new(),
                );
                for sec in [
                    "dependencies",
                    "devDependencies",
                    "optionalDependencies",
                    "peerDependencies",
                ] {
                    if let Some(o) = p.get(sec).and_then(|x| x.as_object()) {
                        for (n, spec) in o {
                            if let Some(sp) = spec.as_str() {
                                out.insert((importer.to_string(), norm_npm(n)), sp.to_string());
                            }
                        }
                    }
                }
            }
        }
        "Cargo.lock" => {
            // Each local package's `dependencies` names (version and source
            // suffixes dropped), `\x1f`-joined.
            let mut name: Option<String> = None;
            let mut local = true;
            let mut deps: Vec<String> = Vec::new();
            let mut in_deps = false;
            let flush = |out: &mut HashMap<(String, String), String>,
                         name: &mut Option<String>,
                         local: bool,
                         deps: &mut Vec<String>| {
                if let (Some(n), true) = (name.take(), local) {
                    out.insert(("\0cargo_pkg".to_string(), n), deps.join("\x1f"));
                }
                deps.clear();
            };
            for raw in text.lines() {
                let t = raw.trim();
                if t == "[[package]]" {
                    flush(&mut out, &mut name, local, &mut deps);
                    local = true;
                    in_deps = false;
                    continue;
                }
                if let Some(n) = t.strip_prefix("name = \"") {
                    if name.is_none() {
                        name = n.split('"').next().map(str::to_string);
                    }
                } else if t.starts_with("source = ") {
                    local = false;
                } else if t.starts_with("dependencies = [") {
                    in_deps = !t.ends_with(']');
                    for d in t.trim_start_matches("dependencies = [").split(',') {
                        let d = d.trim().trim_matches([']', '"', ' ']);
                        if let Some(n) = d.split_whitespace().next() {
                            deps.push(n.to_string());
                        }
                    }
                } else if in_deps {
                    if t.starts_with(']') {
                        in_deps = false;
                    } else if let Some(n) = t.trim_matches([',', '"']).split_whitespace().next() {
                        deps.push(n.to_string());
                    }
                }
                if out.len() > 200_000 {
                    break;
                }
            }
            flush(&mut out, &mut name, local, &mut deps);
        }
        "yarn.lock" => {
            // Descriptor headers: `"a@^1", a@^1.2:` (v1), `"a@npm:^1":` (berry).
            let mut specs: HashMap<String, Vec<String>> = HashMap::new();
            let mut current: Vec<(String, String)> = Vec::new();
            for raw in text.lines() {
                if raw.starts_with("  version") {
                    let v = raw
                        .trim()
                        .trim_start_matches("version")
                        .trim_start_matches(':')
                        .trim()
                        .trim_matches('"')
                        .to_string();
                    for (n, sp) in current.drain(..) {
                        out.insert(("*".to_string(), format!("\0v\0{n}@{sp}")), v.clone());
                    }
                    continue;
                }
                if raw.starts_with([' ', '#'])
                    || !raw.ends_with(':')
                    || raw.starts_with("__metadata")
                {
                    continue;
                }
                current.clear();
                for desc in raw.trim_end_matches(':').split(", ") {
                    let d = desc.trim().trim_matches('"');
                    let start = usize::from(d.starts_with('@'));
                    let Some(i) = d[start..].find('@') else {
                        continue;
                    };
                    let (n, spec) = (&d[..start + i], &d[start + i + 1..]);
                    let spec = spec.strip_prefix("npm:").unwrap_or(spec);
                    specs.entry(norm_npm(n)).or_default().push(spec.to_string());
                    current.push((norm_npm(n), spec.to_string()));
                }
                if specs.len() > 200_000 {
                    break;
                }
            }
            for (n, v) in specs {
                // Every descriptor of the name, `\x1f`-joined: the manifest's
                // spec agrees when it is one of them.
                out.insert(("*".to_string(), n), v.join("\x1f"));
            }
        }
        "uv.lock" | "poetry.lock" => {
            // Local packages: `source = { editable | directory | virtual = ".." }`
            // (uv), `[package.source] type = "directory"` (poetry).
            let mut name: Option<String> = None;
            for raw in text.lines() {
                let t = raw.trim();
                if t == "[[package]]" {
                    name = None;
                } else if let Some(n) = t.strip_prefix("name = \"") {
                    if name.is_none() {
                        name = n
                            .split('"')
                            .next()
                            .map(|n| crate::model::normalize_name(Ecosystem::Pypi, n));
                    }
                } else if (t.starts_with("source = { editable")
                    || t.starts_with("source = { directory")
                    || t.starts_with("source = { virtual")
                    || t == "type = \"directory\"")
                    && name.is_some()
                {
                    if let Some(n) = &name {
                        out.insert(("\0local".to_string(), n.clone()), String::new());
                    }
                }
            }
            if base == "poetry.lock" {
                return out;
            }
            // `[package.metadata] requires-dist = [ { name = "x", specifier = ">=1" }, ... ]`
            // and `[package.metadata.requires-dev]` groups, one per line.
            let mut in_meta = false;
            for raw in text.lines() {
                let t = raw.trim();
                if t.starts_with('[') {
                    in_meta = t.starts_with("[package.metadata");
                    continue;
                }
                if !in_meta || !t.starts_with('{') {
                    continue;
                }
                let field = |k: &str| {
                    let i = t.find(&format!("{k} = \""))?;
                    let rest = &t[i + k.len() + 4..];
                    rest.split('"').next().map(str::to_string)
                };
                if let (Some(n), Some(sp)) = (field("name"), field("specifier")) {
                    out.insert(
                        (
                            ".".to_string(),
                            crate::model::normalize_name(Ecosystem::Pypi, &n),
                        ),
                        sp,
                    );
                }
            }
        }
        _ => {}
    }
    out
}

fn norm_npm(n: &str) -> String {
    crate::model::normalize_name(Ecosystem::Npm, n)
}

fn read_gomod(f: &SourceFile, text: &str, sum: Option<&SourceFile>) -> GoMod {
    let parsed = crate::gomod_cargo::gomod::parse(text);
    let mut g = GoMod {
        path: f.path.clone(),
        blob_oid: f.blob_oid.clone(),
        ..GoMod::default()
    };
    for (n, raw) in text.split('\n').enumerate() {
        let line = u32::try_from(n + 1).unwrap_or(u32::MAX);
        let t = raw.split("//").next().unwrap_or("").trim();
        let mut it = t.split_whitespace();
        match (it.next(), it.next(), it.next()) {
            (Some("go"), Some(v), None) if g.go.is_none() => g.go = Some((v.to_string(), line)),
            (Some("toolchain"), Some(v), None) if g.toolchain.is_none() => {
                g.toolchain = Some((v.to_string(), line));
            }
            _ => {}
        }
    }
    g.replaces = parsed
        .replaces
        .iter()
        .map(|r| {
            (
                r.old.clone(),
                r.old_version.clone(),
                r.new.clone(),
                r.new_version.clone(),
                r.line,
            )
        })
        .collect();
    g.excludes = parsed.excludes.clone();
    if let Some(s) = sum {
        g.sum = Some((s.path.clone(), s.blob_oid.clone()));
        let want: HashSet<(&str, &str)> = parsed
            .requires
            .iter()
            .map(|r| (r.path.as_str(), r.version.as_str()))
            .collect();
        if let Ok(st) = std::str::from_utf8(&s.bytes) {
            for l in st.lines() {
                let mut it = l.split_whitespace();
                if let (Some(m), Some(v)) = (it.next(), it.next()) {
                    let v = v.strip_suffix("/go.mod").unwrap_or(v);
                    if want.contains(&(m, v)) {
                        g.sum_present.insert(format!("{m} {v}"));
                    }
                }
            }
        }
    }
    g
}

/// `overrides` (npm), `resolutions` (yarn) and `pnpm.overrides`: each
/// literal leaf, keyed by the last package name of its selector.
fn read_npm_overrides(out: &mut Vec<NpmOverride>, f: &SourceFile, text: &str) {
    let Ok(v) = serde_json::from_str::<serde_json::Value>(text) else {
        return;
    };
    let mut lines: HashMap<Vec<String>, u32> = HashMap::new();
    crate::js::json_lines::walk(text, |path, line| {
        if path.len() <= 8 {
            lines.entry(path.to_vec()).or_insert(line);
        }
    });
    let roots: [(&str, Vec<&str>); 3] = [
        ("overrides", vec!["overrides"]),
        ("resolutions", vec!["resolutions"]),
        ("pnpm.overrides", vec!["pnpm", "overrides"]),
    ];
    for (field, keys) in roots {
        let mut node = &v;
        let mut ok = true;
        for k in &keys {
            match node.get(k) {
                Some(n) => node = n,
                None => {
                    ok = false;
                    break;
                }
            }
        }
        let Some(obj) = node.as_object().filter(|_| ok) else {
            continue;
        };
        let base: Vec<String> = keys.iter().map(|s| s.to_string()).collect();
        walk_override(out, f, field, obj, &base, &lines, 0);
    }
}

/// The `overrides` of a `pnpm-workspace.yaml`.
fn read_pnpm_overrides(out: &mut Vec<NpmOverride>, f: &SourceFile, text: &str) {
    let text = text.strip_prefix('\u{feff}').unwrap_or(text);
    let all = crate::js::workspace_overrides(text, crate::parser::Limits::DEFAULT.max_nesting);
    for (key, spec, line) in all.into_iter().take(4096) {
        out.push(NpmOverride {
            path: f.path.clone(),
            blob_oid: f.blob_oid.clone(),
            field: "overrides".to_string(),
            name: norm_npm(override_target(&key)),
            spec,
            line: line.unwrap_or(0),
        });
    }
}

fn walk_override(
    out: &mut Vec<NpmOverride>,
    f: &SourceFile,
    field: &str,
    obj: &serde_json::Map<String, serde_json::Value>,
    path: &[String],
    lines: &HashMap<Vec<String>, u32>,
    depth: usize,
) {
    if depth > 6 || out.len() > 4096 {
        return;
    }
    for (k, val) in obj {
        let mut p = path.to_vec();
        p.push(k.clone());
        let line = lines.get(&p).copied().unwrap_or(0);
        let name = override_target(k);
        match val {
            serde_json::Value::String(s) => out.push(NpmOverride {
                path: f.path.clone(),
                blob_oid: f.blob_oid.clone(),
                field: field.to_string(),
                name: crate::model::normalize_name(Ecosystem::Npm, name),
                spec: Some(s.clone()),
                line,
            }),
            serde_json::Value::Object(o) => {
                // npm: `{"foo": {".": "1.0.0", "bar": "2"}}`.
                if let Some(serde_json::Value::String(s)) = o.get(".") {
                    out.push(NpmOverride {
                        path: f.path.clone(),
                        blob_oid: f.blob_oid.clone(),
                        field: field.to_string(),
                        name: crate::model::normalize_name(Ecosystem::Npm, name),
                        spec: Some(s.clone()),
                        line,
                    });
                }
                walk_override(out, f, field, o, &p, lines, depth + 1);
            }
            _ => {}
        }
    }
}

/// The package an override selector targets: the last name of `a>b`
/// (pnpm), `**/b` / `a/b` / `a/@s/b` (yarn), `b@1` (npm, pnpm).
pub(crate) fn override_target(k: &str) -> &str {
    // A `>` after ` `, `|`, `@` or at the start is of a range: `b@>1`.
    let b = k.as_bytes();
    let nests = |i: &usize| b[*i] == b'>' && *i > 0 && !matches!(b[i - 1], b' ' | b'|' | b'@');
    let tail = (0..b.len()).rfind(nests).map_or(k, |i| &k[i + 1..]);
    let tail = tail.trim_start_matches("**/");
    let segs: Vec<&str> = tail.split('/').collect();
    let last = match segs.as_slice() {
        [] => tail,
        [.., prev, _] if prev.starts_with('@') => {
            let start = tail.len() - segs[segs.len() - 1].len() - prev.len() - 1;
            &tail[start..]
        }
        [.., l] => l,
    };
    strip_version_selector(last)
}

/// `name@range` → `name` (a scoped `@scope/name@range` keeps its scope).
fn strip_version_selector(s: &str) -> &str {
    let start = usize::from(s.starts_with('@'));
    match s[start..].find('@') {
        Some(i) => &s[..start + i],
        None => s,
    }
}

/// Literal `[patch.<registry>]` and `[replace]` entries of a Cargo.toml.
fn read_cargo_patches(out: &mut Vec<CargoPatch>, f: &SourceFile, text: &str) {
    // A line-oriented reading of the two literal shapes:
    //   [patch.crates-io]            [patch.crates-io.foo]
    //   foo = { path = "../foo" }    path = "../foo"
    let mut section: Option<(bool, Option<String>)> = None; // (is_patch_or_replace, table crate)
    for (n, raw) in text.split('\n').enumerate() {
        if out.len() > 1024 {
            return;
        }
        let line = u32::try_from(n + 1).unwrap_or(u32::MAX);
        let t = raw.trim();
        if t.starts_with('[') {
            let h = t.trim_matches(['[', ']']).trim();
            section = if let Some(rest) = h.strip_prefix("patch.") {
                // `patch.crates-io` or `patch.crates-io.foo` or `patch."https://..".foo`
                let parts = split_dotted(rest);
                Some((true, parts.get(1).cloned()))
            } else if let Some(rest) = h.strip_prefix("replace") {
                let parts = split_dotted(rest.trim_start_matches('.'));
                Some((true, parts.first().cloned()))
            } else {
                None
            };
            continue;
        }
        let Some((true, table)) = section.clone() else {
            continue;
        };
        let Some((k, v)) = t.split_once('=') else {
            continue;
        };
        let k = k.trim().trim_matches('"');
        let v = v.trim();
        let push = |out: &mut Vec<CargoPatch>, name: &str, how: &str, value: &str| {
            out.push(CargoPatch {
                path: f.path.clone(),
                blob_oid: f.blob_oid.clone(),
                name: crate::model::normalize_name(Ecosystem::Cargo, name),
                how: how.to_string(),
                value: value.to_string(),
                line,
            });
        };
        match &table {
            Some(c) => {
                if matches!(k, "path" | "git" | "version") {
                    push(out, c, k, v.trim_matches('"'));
                }
            }
            None => {
                // `foo = { path = "..", ... }` / `"foo:1.0" = { git = ".." }`
                let name = k.split(':').next().unwrap_or(k);
                for how in ["path", "git", "version"] {
                    if let Some(val) = inline_value(v, how) {
                        push(out, name, how, &val);
                        break;
                    }
                }
            }
        }
    }
}

fn split_dotted(s: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut q = false;
    for c in s.chars() {
        match c {
            '"' => q = !q,
            '.' if !q => {
                out.push(std::mem::take(&mut cur));
            }
            _ => cur.push(c),
        }
    }
    if !cur.is_empty() {
        out.push(cur);
    }
    out
}

/// `key = "value"` inside a one-line inline table.
fn inline_value(v: &str, key: &str) -> Option<String> {
    let body = v.strip_prefix('{')?.strip_suffix('}')?;
    for part in body.split(',') {
        let (k, val) = part.split_once('=')?;
        if k.trim() == key {
            return Some(val.trim().trim_matches('"').to_string());
        }
    }
    None
}

fn read_nuget_lock(out: &mut Vec<NugetLockEntry>, f: &SourceFile, text: &str) {
    let text = text.strip_prefix('\u{feff}').unwrap_or(text);
    let Ok(v) = serde_json::from_str::<serde_json::Value>(text) else {
        return;
    };
    let Some(tfms) = v.get("dependencies").and_then(|d| d.as_object()) else {
        return;
    };
    let mut lines: HashMap<(String, String), u32> = HashMap::new();
    crate::js::json_lines::walk(text, |path, line| {
        if let [top, tfm, id] = path {
            if top == "dependencies" {
                lines.entry((tfm.clone(), id.clone())).or_insert(line);
            }
        }
    });
    for (tfm, deps) in tfms {
        let Some(deps) = deps.as_object() else {
            continue;
        };
        for (id, d) in deps {
            if out.len() > 200_000 {
                return;
            }
            let s = |k: &str| d.get(k).and_then(|x| x.as_str()).map(str::to_string);
            out.push(NugetLockEntry {
                path: f.path.clone(),
                blob_oid: f.blob_oid.clone(),
                tfm: tfm.clone(),
                id: crate::model::normalize_name(Ecosystem::Nuget, id),
                kind: s("type").unwrap_or_default(),
                requested: s("requested"),
                resolved: s("resolved"),
                line: lines.get(&(tfm.clone(), id.clone())).copied(),
            });
        }
    }
}

// ---------------------------------------------------------------------------
// Value kinds per ecosystem (design §2.3–§2.7)
// ---------------------------------------------------------------------------

/// The note of a NuGet version that is a minimum: the build takes the lowest
/// published version that is not below it.
pub const LOWEST_APPLICABLE: &str = "nuget_lowest_applicable";

/// The note of a Python `===`: it takes the version with exactly this text.
pub const TEXT_EQUALITY: &str = "pypi_text_equality";

/// A declaration's value: `(value, kind, reason, notes)`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeclValue {
    /// The value as written (alias and marker stripped).
    pub value: Option<String>,
    /// Kind.
    pub kind: ValueKind,
    /// With `Unresolved`.
    pub reason: Option<String>,
    /// Notes (`nuget_lowest_applicable`, ...).
    pub notes: Vec<String>,
}

fn unresolved(reason: &str, raw: &str) -> DeclValue {
    DeclValue {
        value: None,
        kind: ValueKind::Unresolved,
        reason: Some(format!("{reason} {raw}").trim().to_string()),
        notes: Vec::new(),
    }
}

/// A full `major.minor.patch[-pre][+build]` (npm, Cargo): a partial
/// `4` or `1.2` is a range there.
fn is_full_semver(s: &str) -> bool {
    let s = s.strip_prefix('v').unwrap_or(s);
    let core = s.split(['-', '+']).next().unwrap_or("");
    let parts: Vec<&str> = core.split('.').collect();
    parts.len() == 3
        && parts
            .iter()
            .all(|p| !p.is_empty() && p.bytes().all(|b| b.is_ascii_digit()))
        && is_plain_version(s)
}

fn is_plain_version(s: &str) -> bool {
    let s = s.strip_prefix('v').unwrap_or(s);
    !s.is_empty()
        && s.as_bytes()[0].is_ascii_digit()
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b'+'))
        && !s.contains(".x")
        && !s.contains(".X")
}

/// The spec of an npm declaration with an `npm:` alias removed.
fn npm_spec(raw: &str) -> &str {
    match raw.strip_prefix("npm:") {
        // `npm:^1.0.0` is a range of the package itself.
        Some(r) if crate::js::is_semver_range(r) => r,
        Some(r) => {
            let start = usize::from(r.starts_with('@'));
            match r[start..].find('@') {
                Some(i) => &r[start + i + 1..],
                None => "*",
            }
        }
        None => raw,
    }
}

fn is_non_registry_npm(s: &str) -> bool {
    s.contains("://")
        || s.starts_with("git+")
        || s.starts_with("git@")
        || s.starts_with("github:")
        || s.starts_with("gitlab:")
        || s.starts_with("bitbucket:")
        || s.starts_with("file:")
        || s.starts_with("link:")
        || s.starts_with("portal:")
        || s.starts_with("patch:")
        || s.ends_with(".tgz")
        || (s.contains('/') && !s.starts_with('@') && !s.contains(' ') && !s.starts_with('<'))
}

/// What a declaration asks for of the package `name`: `npm:2` of the package
/// `2` is its name alone and says nothing of its version.
fn asked<'r>(eco: Ecosystem, name: &str, raw: Option<&'r str>) -> Option<&'r str> {
    let named = |r: &str| eco == Ecosystem::Npm && r.trim().strip_prefix("npm:") == Some(name);
    raw.map(|r| if named(r) { "*" } else { r })
}

/// The declared value of a constraint, per ecosystem rule.
pub fn decl_value(eco: Ecosystem, raw: Option<&str>, go_exact: bool) -> DeclValue {
    let Some(raw) = raw.map(str::trim).filter(|s| !s.is_empty()) else {
        return match eco {
            // A bare requirement accepts any version.
            Ecosystem::Pypi | Ecosystem::Npm => DeclValue {
                value: Some("*".into()),
                kind: ValueKind::Range,
                reason: None,
                notes: Vec::new(),
            },
            _ => unresolved("no_version", ""),
        };
    };
    let range = |v: &str| DeclValue {
        value: Some(v.to_string()),
        kind: ValueKind::Range,
        reason: None,
        notes: Vec::new(),
    };
    let exact = |v: &str| DeclValue {
        value: Some(v.to_string()),
        kind: ValueKind::Exact,
        reason: None,
        notes: Vec::new(),
    };
    // An unexpanded MSBuild / shell / Maven-style reference is not a version
    // the build selects, whatever the ecosystem.
    if raw.contains("$(") || raw.contains("${") {
        return unresolved("unevaluated_expression", raw);
    }
    match eco {
        Ecosystem::Npm => {
            let s = npm_spec(raw);
            if s.starts_with("workspace:") {
                return unresolved("workspace_link", s);
            }
            if s.starts_with("catalog:") {
                return unresolved("catalog_unresolved", s);
            }
            if is_non_registry_npm(s) {
                return unresolved("non_registry_spec", s);
            }
            let t = s.strip_prefix('=').unwrap_or(s).trim();
            if is_full_semver(t) {
                exact(t.strip_prefix('v').unwrap_or(t))
            } else {
                range(s)
            }
        }
        Ecosystem::Cargo if raw.contains("://") || raw.starts_with("git+") => {
            unresolved("non_registry_spec", raw)
        }
        Ecosystem::Cargo => match raw.strip_prefix('=') {
            Some(v) if is_full_semver(v.trim()) && !v.contains(',') => exact(v.trim()),
            _ => range(raw),
        },
        Ecosystem::Go => {
            if go_exact {
                exact(raw)
            } else {
                range(&format!(">={raw}"))
            }
        }
        Ecosystem::Nuget => {
            if is_plain_version(raw) {
                let mut d = exact(raw);
                d.notes.push(LOWEST_APPLICABLE.into());
                d
            } else if let Some(v) = raw
                .strip_prefix('[')
                .and_then(|r| r.strip_suffix(']'))
                .filter(|v| !v.contains(','))
            {
                exact(v.trim())
            } else if parse_range(Ecosystem::Nuget, raw).is_some() {
                range(raw)
            } else if raw.contains("||")
                && raw.split("||").all(|p| {
                    is_plain_version(p.trim()) || parse_range(Ecosystem::Nuget, p.trim()).is_some()
                })
            {
                // Central versions set under conditions (per TFM): the
                // build selects one of them, which statically is open.
                let mut d = range(raw);
                d.notes.push("conditional_central_version".into());
                d
            } else {
                // A template token (`__PKG_VERSION__`) or anything else NuGet
                // would reject: not a requirement the build can select within.
                unresolved("unparsed_version", raw)
            }
        }
        Ecosystem::Pypi => {
            // No tool installs it, or not every one.
            if let Some(why) = left_out_reason(raw) {
                return unresolved(why, raw);
            }
            let spec = raw.split(';').next().unwrap_or(raw).trim();
            if has_place(spec) || spec.starts_with('@') || spec.contains("://") {
                return unresolved("non_registry_spec", spec);
            }
            if spec.is_empty() {
                return range("*");
            }
            for op in ["===", "=="] {
                if let Some(v) = spec.strip_prefix(op) {
                    let v = v.trim();
                    if !v.contains(',') && !v.contains('*') && !v.is_empty() {
                        let mut d = exact(v);
                        if op == "===" {
                            d.notes.push(TEXT_EQUALITY.into());
                        }
                        return d;
                    }
                }
            }
            range(spec)
        }
        _ => range(raw),
    }
}

/// How a locked version relates to a declaration (design §1 `check`).
/// `None` when the declaration could not be compared.
pub fn compare(eco: Ecosystem, decl: &DeclValue, locked: &str) -> Option<CheckKind> {
    let v = decl.value.as_deref()?;
    let lv = Version::parse(eco, locked)?;
    if decl.kind == ValueKind::Exact {
        let order = is_wanted(&Version::parse(eco, v)?, &lv)?;
        // `===1.0` does not take `1.0.0`, and a lockfile need not keep the
        // text of the version it names.
        let by_text = decl.notes.iter().any(|n| n == TEXT_EQUALITY);
        if by_text && order == Ordering::Equal && !v.eq_ignore_ascii_case(locked.trim()) {
            return None;
        }
        return Some(if order == Ordering::Equal {
            CheckKind::Agree
        } else if eco == Ecosystem::Nuget && order == Ordering::Greater {
            // NuGet's lowest-applicable: a higher resolved version is
            // the documented NU1603 fallback, still inside `>= v`.
            CheckKind::LockWithinRange
        } else {
            CheckKind::LockOutsideDeclared
        });
    }
    if v == "*" {
        return Some(CheckKind::LockWithinRange);
    }
    Some(if parse_range(eco, v)?.admits(&lv)? {
        CheckKind::LockWithinRange
    } else {
        CheckKind::LockOutsideDeclared
    })
}

// ---------------------------------------------------------------------------
// Resolution: per module, pair declared and locked rows
// ---------------------------------------------------------------------------

const SEQ_LOCK: u32 = 0;
const SEQ_SELF: u32 = 1;

fn is_decl(d: &Dependency) -> bool {
    matches!(
        d.source,
        DepSource::Declared
            | DepSource::CentralPackage
            | DepSource::WorkspaceInherited
            | DepSource::Sdk
            | DepSource::SdkBaseline
    )
}

fn source_label(d: &Dependency) -> &'static str {
    match d.source {
        DepSource::CentralPackage => "cpm",
        DepSource::WorkspaceInherited => "workspace",
        DepSource::VersionCatalog => "catalog",
        DepSource::Sdk | DepSource::SdkBaseline => d.source.as_str(),
        _ => "declared",
    }
}

/// Whether `dir` is `anc` or below it.
fn under(dir: &str, anc: &str) -> bool {
    anc.is_empty() || dir == anc || dir.strip_prefix(anc).is_some_and(|r| r.starts_with('/'))
}

/// The go.mod summary that governs a Go module, and the go.work above it.
fn go_files<'e>(eco: &'e EcoInput, m: &Module) -> (Option<&'e GoMod>, Option<&'e GoMod>) {
    let own = eco.go.iter().find(|g| g.path == m.manifest_path);
    let work = eco
        .go
        .iter()
        .filter(|g| basename(&g.path) == "go.work" && under(&m.path, dirname(&g.path)))
        .max_by_key(|g| g.path.len());
    (own, work)
}

/// The `replace` lines of one file for one module.
#[derive(Debug, Default)]
struct GoReplaces<'e> {
    /// The first few, for the hops.
    some: Vec<&'e GoReplace>,
    /// One of them is for one version only.
    versioned: bool,
    /// The first for each version, and for all of them.
    of: HashMap<Option<&'e str>, &'e GoReplace>,
}

/// The `replace` lines of a snapshot, by file and module: every requirement
/// is looked up, so the lines are gone through once for all of them.
type GoIndex<'e> = HashMap<(&'e str, &'e str), GoReplaces<'e>>;

fn go_index(eco: &EcoInput) -> GoIndex<'_> {
    let mut out = GoIndex::new();
    for g in &eco.go {
        for r in &g.replaces {
            let of = out.entry((g.path.as_str(), r.0.as_str())).or_default();
            if of.some.len() < 4 {
                of.some.push(r);
            }
            of.versioned |= r.1.is_some();
            of.of.entry(r.1.as_deref()).or_insert(r);
        }
    }
    out
}

/// What a `replace` makes of the requirement `name raw`, direct or
/// `// indirect`: the note, the value the build uses, and the hops to it.
/// `None` when no `replace` applies.
///
/// The precedence is that of cmd/go, not file order: a go.work replace of the
/// module overrides every go.mod replace of it; within one file a
/// version-specific replace beats a module-wide one.
fn go_replaced<'e>(
    index: &GoIndex<'e>,
    (own, work): (Option<&'e GoMod>, Option<&'e GoMod>),
    name: &str,
    raw: Option<&str>,
    hops: &[Hop],
    snapshot: &SnapshotId,
) -> Option<(String, DeclValue, Vec<Hop>)> {
    let of = |g: Option<&'e GoMod>| Some((g?, index.get(&(g?.path.as_str(), name))?));
    let (g, all) = of(work).or_else(|| of(own))?;
    let hop = |r: &GoReplace| {
        let at = Cite::new(snapshot, &g.path, Some(r.4), &g.blob_oid);
        Hop::noted("replace", at, format!("replaced_by {}", r.2))
    };
    let mut hops = hops.to_vec();
    // Inside a go.work the build selects a version at or above the require
    // (MVS over every member), so whether a version-specific replace applies
    // is not known statically.
    if work.is_some() && all.versioned {
        hops.extend(all.some.iter().map(|r| hop(r)));
        let note = "go_work_replace_uncertain";
        return Some((note.into(), unresolved(note, raw.unwrap_or("")), hops));
    }
    let versioned = raw.and_then(|v| all.of.get(&Some(v)));
    let hit = versioned.or_else(|| all.of.get(&None))?;
    hops.push(hop(hit));
    let (_, _, new, version, _) = hit;
    let value = match version {
        Some(v) => DeclValue {
            value: Some(format!("{new}@{v}")),
            kind: ValueKind::Exact,
            reason: None,
            notes: Vec::new(),
        },
        None => unresolved("local_replace", new),
    };
    Some((format!("replaced_by {new}"), value, hops))
}

/// `go 1.17` or later: the go.mod lists the whole build list (pruned graph).
fn go_exact(own: Option<&GoMod>) -> bool {
    own.and_then(|g| g.go.as_ref())
        .and_then(|(v, _)| {
            let mut it = v.split('.');
            let major: u32 = it.next()?.parse().ok()?;
            let minor: u32 = it.next().unwrap_or("0").parse().ok()?;
            Some(major > 1 || (major == 1 && minor >= 17))
        })
        .unwrap_or(false)
}

/// Per module of one snapshot, its facts. Returns `(module index, facts)`.
pub fn resolve_snapshot(
    eco: &EcoInput,
    output: &ParseOutput,
    snapshot: &SnapshotId,
) -> Vec<(usize, ModuleFacts)> {
    let mut by_module: BTreeMap<u32, Vec<&Dependency>> = BTreeMap::new();
    for d in &output.dependencies {
        if ECOSYSTEMS.contains(&d.coordinate.ecosystem) {
            by_module.entry(d.module.0).or_default().push(d);
        }
    }
    let go = go_index(eco);
    let mut out = Vec::new();
    for (mi, m) in output.modules.iter().enumerate() {
        if !ECOSYSTEMS.contains(&m.ecosystem) {
            continue;
        }
        let rows = by_module
            .get(&u32::try_from(mi).unwrap_or(u32::MAX))
            .cloned()
            .unwrap_or_default();
        out.push((mi, module_facts(eco, &go, output, snapshot, m, &rows)));
    }
    out
}

/// Whether a crate directory belongs to a Cargo workspace of the snapshot:
/// a workspace root itself, or matched by a root's `members` globs (one
/// `*` per segment) and not by its `exclude`. With no workspace at all,
/// a crate is its own root.
fn cargo_member(eco: &EcoInput, dir: &str) -> bool {
    if eco.cargo_workspaces.is_empty() {
        return true;
    }
    eco.cargo_workspaces.iter().any(|(root, members, exclude)| {
        if dir == root {
            return true;
        }
        let rel = if root.is_empty() {
            dir
        } else {
            match dir
                .strip_prefix(root.as_str())
                .and_then(|r| r.strip_prefix('/'))
            {
                Some(r) => r,
                None => return false,
            }
        };
        let hit = |g: &String| {
            let g = g.trim_end_matches('/');
            let gs: Vec<&str> = g.split('/').collect();
            let rs: Vec<&str> = rel.split('/').collect();
            gs.len() == rs.len() && gs.iter().zip(&rs).all(|(p, s)| seg_match(p, s))
        };
        members.iter().any(hit) && !exclude.iter().any(hit)
    })
}

/// One path segment against a glob segment with `*` wildcards.
fn seg_match(p: &str, s: &str) -> bool {
    // Untrusted globs: bound the backtracking.
    if p.len() > 256 || s.len() > 256 || p.matches('*').count() > 4 {
        return false;
    }
    match p.split_once('*') {
        None => p == s,
        Some((pre, rest)) => {
            let Some(after) = s.strip_prefix(pre) else {
                return false;
            };
            if rest.is_empty() {
                return true;
            }
            (0..=after.len())
                .filter(|&i| after.is_char_boundary(i))
                .any(|i| seg_match(rest, &after[i..]))
        }
    }
}

/// The workspace root of a module (topmost parent of its ecosystem).
fn root_of<'o>(output: &'o ParseOutput, m: &'o Module) -> &'o Module {
    let mut cur = m;
    let mut guard = 0;
    while let Some(p) = cur.parent {
        guard += 1;
        let Some(pm) = output.modules.get(p.0 as usize) else {
            break;
        };
        if pm.ecosystem != m.ecosystem || guard > 64 {
            break;
        }
        cur = pm;
    }
    cur
}

/// Lockfiles that should cover module `m` (design §2.3: npm / Cargo at the
/// workspace root or the module's own directory; Python / NuGet in the
/// module's own directory).
fn covering<'e>(list: &'e [LockFile], output: &ParseOutput, m: &Module) -> Vec<&'e LockFile> {
    let root = root_of(output, m);
    list.iter()
        .filter(|l| l.ecosystem == m.ecosystem)
        .filter(|l| {
            let d = dirname(&l.path);
            d == m.path
                || (matches!(m.ecosystem, Ecosystem::Npm | Ecosystem::Cargo) && d == root.path)
        })
        .collect()
}

fn module_facts(
    eco: &EcoInput,
    go: &GoIndex<'_>,
    output: &ParseOutput,
    snapshot: &SnapshotId,
    m: &Module,
    rows: &[&Dependency],
) -> ModuleFacts {
    let e = m.ecosystem;
    let cite = |p: &crate::model::Provenance| Cite::new(snapshot, &p.path, p.line, &p.blob_oid);
    let mut inputs: BTreeSet<(String, String, String, String)> = BTreeSet::new();
    let mut add_input = |path: &str, blob: &str| {
        inputs.insert((
            snapshot.repo_id.clone(),
            snapshot.ref_name.clone(),
            path.to_string(),
            blob.to_string(),
        ));
    };
    add_input(&m.manifest_path, &m.provenance.blob_oid);
    let mut reasons: BTreeSet<String> = BTreeSet::new();

    let decls: Vec<&Dependency> = rows.iter().copied().filter(|d| is_decl(d)).collect();
    let mut locks: Vec<&Dependency> = rows
        .iter()
        .copied()
        .filter(|d| d.source == DepSource::Locked)
        .collect();
    let mut lockv: Vec<String> = locks
        .iter()
        .map(|l| l.locked_version.clone().unwrap_or_default())
        .collect();
    let n_real_locks = locks.len();
    // Python: an exact `==` pin in a file that also holds lock rows (a
    // pip-compile output, a hand-pinned requirements file) is both a
    // declaration and the lock entry for the module's other declarations.
    let pin_paths: BTreeSet<String> = if e == Ecosystem::Pypi {
        locks.iter().map(|l| l.provenance.path.clone()).collect()
    } else {
        BTreeSet::new()
    };
    let mut pin_rows: Vec<*const Dependency> = Vec::new();
    for d in rows.iter().copied() {
        if !is_decl(d) || !pin_paths.contains(&d.provenance.path) {
            continue;
        }
        let dv = decl_value(e, d.constraint.as_ref().map(|c| c.raw.as_str()), false);
        if let (ValueKind::Exact, Some(v)) = (dv.kind, dv.value) {
            pin_rows.push(d as *const Dependency);
            locks.push(d);
            lockv.push(v);
        }
    }
    let indirect: Vec<&Dependency> = rows
        .iter()
        .copied()
        .filter(|d| d.source == DepSource::Indirect)
        .collect();
    let catalogs: Vec<&Dependency> = rows
        .iter()
        .copied()
        .filter(|d| d.source == DepSource::VersionCatalog)
        .collect();

    // Lock coverage. Cargo: the parser emits lock rows exactly for the
    // packages a lockfile has an entry for, so a module without rows is
    // not covered (a crate outside the workspace members), unless the
    // parser reported its entry missing (a stale lockfile).
    let cargo_stale = e == Ecosystem::Cargo
        && cargo_member(eco, &m.path)
        && m.name.as_deref().is_some_and(|n| {
            let want = format!("no lock entry for workspace package {n} ");
            output
                .diagnostics
                .iter()
                .any(|g| g.provenance.path.ends_with("Cargo.lock") && g.message.starts_with(&want))
        });
    let mut parsed_cover = covering(&eco.lockfiles, output, m);
    if e == Ecosystem::Cargo && locks.is_empty() && !cargo_stale {
        parsed_cover.clear();
    }
    let npm_lock_kinds: BTreeSet<&str> = parsed_cover
        .iter()
        .filter(|l| l.ecosystem == Ecosystem::Npm)
        .map(|l| l.path.as_str())
        .collect();
    let role_note = (m.role != crate::model::ModuleRole::Primary)
        .then(|| format!("module_role {}", crate::store::kebab(&m.role)));
    let unparsed_cover = covering(&eco.unparsed, output, m);
    let mut lock_paths: BTreeSet<(String, String)> = locks
        .iter()
        .map(|l| (l.provenance.path.clone(), l.provenance.blob_oid.clone()))
        .collect();
    for l in &parsed_cover {
        lock_paths.insert((l.path.clone(), l.blob_oid.clone()));
    }
    for (p, b) in &lock_paths {
        add_input(p, b);
    }
    let covered = !lock_paths.is_empty();
    let lock_cite = lock_paths
        .iter()
        .next()
        .map(|(p, b)| Cite::new(snapshot, p, None, b));
    for l in &unparsed_cover {
        add_input(&l.path, &l.blob_oid);
        if !covered {
            reasons.insert(format!("lock_unparsed {}", l.path));
        }
    }

    // uv: the overrides of the project, and of the nearest root of a workspace
    // above it. That the project is a member is not looked at: an override too
    // many only leaves more versions open.
    let above = crate::parser::ups(dirname(&m.path)).filter_map(|d| eco.uv.get(d));
    let above = above.filter(|_| !m.path.is_empty()).find(|o| o.workspace);
    let uv_files: Vec<&UvOverrides> = match e == Ecosystem::Pypi {
        true => eco.uv.get(&m.path).into_iter().chain(above).collect(),
        false => Vec::new(),
    };

    // Go: directive kind, replace, exclude, go.sum.
    let (go_own, go_work) = if e == Ecosystem::Go {
        go_files(eco, m)
    } else {
        (None, None)
    };
    // Inside a go.work the build runs MVS over every `use`d module, so a
    // member's require is only a lower bound (outside the `use` list the
    // build fails).
    let gexact = go_exact(go_own) && go_work.is_none();
    if let Some(g) = go_own {
        if let Some((p, b)) = &g.sum {
            add_input(p, b);
        }
    }
    if let Some(w) = go_work {
        add_input(&w.path, &w.blob_oid);
    }

    let mut sources = Vec::new();
    if let Some(c) = &lock_cite {
        sources.push(Source {
            seq: SEQ_LOCK,
            kind: SourceKind::Lockfile,
            blocking: false,
            local: true,
            ga: None,
            version: None,
            cite: c.clone(),
            publishers: Vec::new(),
            under: None,
            notes: Vec::new(),
        });
    }
    sources.push(Source {
        seq: SEQ_SELF,
        kind: SourceKind::SelfModule,
        blocking: false,
        local: true,
        ga: None,
        version: None,
        cite: cite(&m.provenance),
        publishers: Vec::new(),
        under: None,
        notes: Vec::new(),
    });

    // Lock rows by name; a lock row is used by at most one fact.
    let mut lock_by_name: HashMap<&str, Vec<usize>> = HashMap::new();
    for (i, l) in locks.iter().enumerate() {
        lock_by_name
            .entry(l.coordinate.name.as_str())
            .or_default()
            .push(i);
    }
    let mut used = vec![false; locks.len()];
    for u in used.iter_mut().skip(n_real_locks) {
        *u = true;
    }
    let mut facts = Vec::new();
    // The versions in the lockfiles that the declarations of a name get.
    let mut selected: HashMap<&str, HashSet<&str>> = HashMap::new();
    // What requirements files ask for: no `uv.lock` or `poetry.lock` is for them.
    let mut beside: HashMap<&str, Vec<DeclValue>> = HashMap::new();

    for d in &decls {
        let name = d.coordinate.name.as_str();
        // NuGet project references and other non-package rows carry no
        // version and resolve inside the snapshot: not a build fact.
        if e == Ecosystem::Nuget
            && d.constraint.is_none()
            && matches!(d.target, Resolution::InternalResolved { .. })
        {
            continue;
        }
        let raw = d.constraint.as_ref().map(|c| c.raw.as_str());
        let is_pin = pin_rows.contains(&(*d as *const Dependency));
        let mut hops = vec![Hop::new("declares", cite(&d.provenance))];
        let mut notes: BTreeSet<String> = BTreeSet::new();
        let mut label = source_label(d).to_string();
        let mut dv = decl_value(e, asked(e, name, raw), gexact);

        // NuGet: a condition that is not evaluated decides whether the row
        // counts, or its version.
        if e == Ecosystem::Nuget
            && dv.kind == ValueKind::Exact
            && d.constraint.as_ref().is_some_and(|c| !c.parsed)
        {
            notes.insert("conditional_declaration".into());
        }

        // npm `catalog:`: the catalog row of the same module and name.
        if e == Ecosystem::Npm && raw.is_some_and(|r| npm_spec(r).starts_with("catalog:")) {
            // The same package can be there twice, once under an alias.
            let of = |c: &&&Dependency| c.coordinate.name == name && c.raw_name == d.raw_name;
            if let Some(c) = catalogs.iter().find(of) {
                hops.push(Hop::new("catalog", cite(&c.provenance)));
                add_input(&c.provenance.path, &c.provenance.blob_oid);
                let of_entry = c.constraint.as_ref().map(|c| c.raw.as_str());
                dv = decl_value(e, asked(e, name, of_entry), gexact);
                label = "catalog".into();
            }
        }
        // npm `workspace:` / internal file links: the member's version.
        let internal = matches!(d.target, Resolution::InternalResolved { .. });
        let mut consumer: Option<(DeclValue, Vec<Hop>)> = None;
        if e == Ecosystem::Npm && internal {
            if let Resolution::InternalResolved { module } = d.target {
                let member_pub = output
                    .publications
                    .iter()
                    .find(|p| p.module == module && p.version.is_some());
                let spec = raw.map(npm_spec).unwrap_or("");
                if let Some(p) = member_pub {
                    let ver = p.version.clone().unwrap_or_default();
                    let mhop = Hop::noted("workspace", cite(&p.provenance), "member version");
                    add_input(&p.provenance.path, &p.provenance.blob_oid);
                    if let Some(w) = spec.strip_prefix("workspace:") {
                        let w = crate::js::workspace_alias(w).map_or(w, |(_, range)| range);
                        let rewritten = match w {
                            "*" | "" => ver.clone(),
                            "^" => format!("^{ver}"),
                            "~" => format!("~{ver}"),
                            other => other.to_string(),
                        };
                        let k = if rewritten == ver {
                            ValueKind::Exact
                        } else {
                            ValueKind::Range
                        };
                        consumer = Some((
                            DeclValue {
                                value: Some(rewritten),
                                kind: k,
                                reason: None,
                                notes: Vec::new(),
                            },
                            vec![hops[0].clone(), mhop.clone()],
                        ));
                    }
                    // The build links the member itself.
                    dv = DeclValue {
                        value: Some(ver),
                        kind: ValueKind::Exact,
                        reason: None,
                        notes: vec!["workspace_member".into()],
                    };
                    hops.push(mhop);
                    label = "workspace".into();
                }
            }
        }
        if e == Ecosystem::Go {
            let replaced = go_replaced(go, (go_own, go_work), name, raw, &hops, snapshot);
            if let Some((note, bv, bh)) = replaced {
                notes.insert(note);
                // The replace is the build's value; declared keeps the require.
                facts.push(make_fact(
                    e,
                    d,
                    Role::Direct,
                    CheckKind::Agree,
                    &dv,
                    &label,
                    &hops,
                    Some((&bv, "replace", bh, SEQ_SELF)),
                    None,
                    notes,
                    snapshot,
                ));
                continue;
            }
            for (x, xv, line) in go_own.map(|g| g.excludes.as_slice()).unwrap_or(&[]) {
                if x == name {
                    notes.insert(format!("exclude {xv} (line {line})"));
                }
            }
            if let Some(g) = go_own {
                if g.sum.is_some() {
                    let key = format!("{name} {}", raw.unwrap_or(""));
                    notes.insert(if g.sum_present.contains(&key) {
                        "sum_present".into()
                    } else {
                        "sum_missing".into()
                    });
                }
            }
            if go_own.is_some_and(|g| g.go.is_none()) {
                notes.insert("no_go_directive".into());
            }
            if go_work.is_some() {
                notes.insert("go_work_mvs".into());
            }
            facts.push(make_fact(
                e,
                d,
                Role::Direct,
                CheckKind::Agree,
                &dv,
                &label,
                &hops,
                None,
                None,
                notes,
                snapshot,
            ));
            continue;
        }
        for n in &dv.notes {
            notes.insert(n.clone());
        }

        // Python requirements files are not covered by poetry.lock /
        // uv.lock: only rows of the same file (a pip-compile output) lock
        // them, and an exact `==` there is itself the pin.
        let py_req = e == Ecosystem::Pypi
            && !matches!(
                basename(&d.provenance.path),
                "pyproject.toml" | "setup.cfg" | "setup.py"
            );
        if py_req && !raw.is_some_and(is_left_out) {
            beside.entry(name).or_default().push(dv.clone());
        }

        if is_pin {
            notes.insert("requirements_pin".into());
            facts.push(make_fact(
                e,
                d,
                Role::Direct,
                CheckKind::Agree,
                &dv,
                &label,
                &hops,
                None,
                None,
                notes,
                snapshot,
            ));
            continue;
        }
        // Build requirements (`[build-system] requires`, `setup_requires`)
        // are installed in an isolated build environment that no Python
        // lockfile records.
        if e == Ecosystem::Pypi && d.scope == crate::model::Scope::Build {
            notes.insert("build_requires_not_locked".into());
            facts.push(make_fact(
                e,
                d,
                Role::Direct,
                CheckKind::NoLock,
                &dv,
                &label,
                &hops,
                None,
                None,
                notes,
                snapshot,
            ));
            continue;
        }
        if py_req
            && dv.kind == ValueKind::Exact
            && !locks
                .iter()
                .any(|l| l.provenance.path == d.provenance.path && !std::ptr::eq(*l, *d))
        {
            notes.insert("requirements_pin".into());
            facts.push(make_fact(
                e,
                d,
                Role::Direct,
                CheckKind::Agree,
                &dv,
                &label,
                &hops,
                None,
                None,
                notes,
                snapshot,
            ));
            continue;
        }
        if let Some(r) = &role_note {
            notes.insert(r.clone());
        }
        if d.provenance
            .line
            .is_some_and(|l| eco.marker_lines.contains(&(d.provenance.path.clone(), l)))
        {
            notes.insert("marker".into());
        }
        if npm_lock_kinds.len() > 1 {
            notes.insert("multiple_lockfiles".into());
        }
        if cargo_stale {
            notes.insert("stale_lock_member_missing".into());
        }
        let mut self_v: BTreeSet<String> = BTreeSet::new();
        for ev in eco
            .evidence
            .iter()
            .filter(|ev| ev.module_dir == m.path && ev.name == name)
            .filter(|ev| {
                parsed_cover.iter().any(|l| l.path == ev.lock_path)
                    || lock_paths.iter().any(|(p, _)| *p == ev.lock_path)
            })
        {
            if !ev.present {
                notes.insert(format!("lock_absent {}", ev.lock_path));
            }
            if let (Some(rec), Some(r)) = (&ev.recorded, raw) {
                notes.insert(if rec.split('\x1f').any(|x| x.trim() == r.trim()) {
                    "lock_spec_same".to_string()
                } else {
                    format!("lock_spec_differs {}", rec.replace('\x1f', " | "))
                });
            }
            if ev.importer_recorded == Some(false) {
                notes.insert(format!("lock_importer_absent {}", ev.lock_path));
            }
            if ev.local {
                notes.insert("lock_local_source".into());
            }
            if ev.listed == Some(false) {
                notes.insert(format!("lock_entry_lacks_dependency {}", ev.lock_path));
            }
            if let Some(o) = &ev.lock_override {
                notes.insert(format!("override pnpm-lock {o}"));
            }
            for (sp, v) in &ev.self_version {
                if sp.is_none() || sp.as_deref().map(str::trim) == raw.map(str::trim) {
                    self_v.insert(v.clone());
                }
            }
        }
        // Pair with a lock row. Every lock row of the name is a candidate:
        // one package declared in several sections (dependency groups,
        // extras, dev and normal) has one lock entry.
        // What no version of Python of the project has is there for others.
        let no_python =
            e == Ecosystem::Pypi && raw.and_then(left_out_reason) == Some(LEFT_OUT_BY_MARKER);
        let cands: Vec<usize> = lock_by_name
            .get(name)
            .filter(|_| !no_python)
            .map(|v| {
                v.iter()
                    .copied()
                    .filter(|&i| !std::ptr::eq(locks[i], *d))
                    .filter(|&i| !py_req || locks[i].provenance.path == d.provenance.path)
                    .collect()
            })
            .unwrap_or_default();
        let pick = pick_lock(e, &dv, &cands, &lockv, d, &locks);
        let picked = match &pick {
            Pick::None => &[][..],
            Pick::One(i) => std::slice::from_ref(i),
            Pick::Many(is) => is,
        };
        if !picked.is_empty() {
            let of = picked.iter().flat_map(|&i| versions_of(e, &lockv[i]));
            selected.entry(name).or_default().extend(of);
        }
        let check;
        let mut build: Option<(DeclValue, &str, Vec<Hop>, u32)> = None;
        match pick {
            Pick::One(i) => {
                let l = locks[i];
                used[i] |= !apart(l, d);
                let lv = lockv[i].clone();
                if self_v.contains(&lv) {
                    notes.insert("lock_self_resolves_to_entry".into());
                }
                check = if dv.kind == ValueKind::Unresolved {
                    if internal || label == "workspace" {
                        CheckKind::Agree
                    } else {
                        CheckKind::LockUnchecked
                    }
                } else {
                    compare(e, &dv, without_doubt(&lv)).unwrap_or(CheckKind::LockUnchecked)
                };
                let mut bh = hops.clone();
                bh.push(Hop::new("lock", cite(&l.provenance)));
                if e == Ecosystem::Pypi
                    && !matches!(basename(&l.provenance.path), "uv.lock" | "poetry.lock")
                {
                    notes.insert("lock_from_compiled_requirements".into());
                }
                build = Some((locked_value(lv), "lockfile", bh, SEQ_LOCK));
            }
            Pick::Many(is) => {
                // Several locked versions fit (uv / poetry marker forks, a
                // crate under two semver-incompatible requirements): the
                // build value is the set, never one guessed point.
                let mut vs: Vec<String> = Vec::new();
                let mut bh = hops.clone();
                for &i in &is {
                    let l = locks[i];
                    used[i] |= !apart(l, d);
                    let of = without_doubt(&lockv[i]).split(" || ");
                    vs.extend(of.map(str::to_string));
                    bh.push(Hop::new("lock", cite(&l.provenance)));
                }
                vs.sort();
                vs.dedup();
                // One version can have a row for each of two scopes.
                if vs.len() > 1 {
                    notes.insert("lock_multi_version".into());
                }
                let all_in = vs
                    .iter()
                    .map(|v| compare(e, &dv, v))
                    .collect::<Option<Vec<_>>>();
                check = match all_in {
                    Some(cs) if cs.iter().all(|c| *c != CheckKind::LockOutsideDeclared) => {
                        CheckKind::LockWithinRange
                    }
                    Some(_) => CheckKind::LockOutsideDeclared,
                    None => CheckKind::LockUnchecked,
                };
                let k = if vs.len() == 1 {
                    ValueKind::Exact
                } else {
                    ValueKind::Range
                };
                // One that is there for certain is enough.
                let mut doubts = is.iter().map(|&i| locked_reason(&lockv[i]).is_some());
                let value = match doubts.all(|d| d) {
                    true => locked_value(all_in_doubt(&vs, is.iter().map(|&i| &*lockv[i]))),
                    false => DeclValue {
                        value: Some(vs.join(" || ")),
                        kind: k,
                        reason: None,
                        notes: Vec::new(),
                    },
                };
                build = Some((value, "lockfile", bh, SEQ_LOCK));
            }
            Pick::None => {
                check = if internal {
                    // A workspace / path link: the build uses the member
                    // itself, which no lock entry pins.
                    CheckKind::Agree
                } else if d.source == DepSource::SdkBaseline {
                    // A lockfile lists what is used.
                    CheckKind::NoLock
                } else if covered && !py_req && !raw.is_some_and(is_left_out) {
                    CheckKind::LockMissing
                } else if !unparsed_cover.is_empty() {
                    CheckKind::LockUnparsed
                } else {
                    CheckKind::NoLock
                };
            }
        }
        // Overrides / patches the agreement check explains by.
        if e == Ecosystem::Npm {
            let root = root_of(output, m);
            // The tools look an override up by the name in the manifest, which
            // is not that of the package for an alias.
            let key = crate::model::normalize_name(e, &d.raw_name);
            for o in &eco.npm_overrides {
                if o.name == key && (dirname(&o.path) == root.path || dirname(&o.path) == m.path) {
                    notes.insert(format!(
                        "override {} {}",
                        o.field,
                        o.spec.as_deref().unwrap_or("{…}")
                    ));
                    hops.push(Hop::noted(
                        "override",
                        Cite::new(snapshot, &o.path, Some(o.line), &o.blob_oid),
                        o.field.clone(),
                    ));
                    add_input(&o.path, &o.blob_oid);
                }
            }
        }
        if e == Ecosystem::Pypi && !py_req {
            for o in &uv_files {
                // One that says the same changes nothing.
                let found = o.of.get(name);
                let Some((said, line)) = found.filter(|(said, _)| raw != Some(said)) else {
                    continue;
                };
                notes.insert(format!("uv_override {said}"));
                let at = Cite::new(snapshot, &o.path, Some(*line), &o.blob_oid);
                hops.push(Hop::noted("override", at, said.clone()));
                add_input(&o.path, &o.blob_oid);
                // Without a lockfile either of the two may be what is built:
                // an override can have a marker, and pip knows none.
                let before = match &build {
                    Some((_, "lockfile", ..)) => continue,
                    Some((v, ..)) => v.value.clone(),
                    None if dv.kind == ValueKind::Unresolved => continue,
                    None => Some(raw.map_or("*", str::trim).to_string()),
                };
                let all = before.map(|b| format!("{b} || {said}"));
                let all = all.unwrap_or_else(|| format!("@ {said}"));
                let bv = match has_place(&all) {
                    true => unresolved("non_registry_spec", &all),
                    false => DeclValue {
                        value: Some(all),
                        kind: ValueKind::Range,
                        reason: None,
                        notes: Vec::new(),
                    },
                };
                build = Some((bv, "override", hops.clone(), SEQ_SELF));
            }
        }
        if e == Ecosystem::Cargo {
            let root = root_of(output, m);
            for p in &eco.cargo_patches {
                if p.name == name && (dirname(&p.path) == root.path || dirname(&p.path) == m.path) {
                    notes.insert(format!("patched {} {}", p.how, p.value));
                    hops.push(Hop::noted(
                        "patch",
                        Cite::new(snapshot, &p.path, Some(p.line), &p.blob_oid),
                        format!("{} {}", p.how, p.value),
                    ));
                    add_input(&p.path, &p.blob_oid);
                }
            }
        }
        let build_ref = build.as_ref().map(|(v, s, h, r)| (v, *s, h.clone(), *r));
        facts.push(make_fact(
            e,
            d,
            Role::Direct,
            check,
            &dv,
            &label,
            &hops,
            build_ref,
            consumer.as_ref().map(|(v, h)| (v, h.clone())),
            notes,
            snapshot,
        ));
    }

    // Cargo resolves dev-dependencies only for workspace members: a path
    // dependency outside the members has its normal dependencies locked
    // and none of its dev-dependencies.
    if e == Ecosystem::Cargo {
        let has_lock = |f: &Fact| {
            f.candidates
                .iter()
                .any(|c| c.slot == Slot::Build && c.rank == SEQ_LOCK)
        };
        let dev = |f: &Fact| f.scope == crate::model::Scope::Dev && f.role == Role::Direct;
        let normal_locked = facts.iter().any(|f| !dev(f) && has_lock(f));
        let dev_locked = facts.iter().any(|f| dev(f) && has_lock(f));
        if normal_locked && !dev_locked {
            for f in facts
                .iter_mut()
                .filter(|f| dev(f) && f.check == CheckKind::LockMissing)
            {
                f.notes.push("dev_deps_not_locked".into());
            }
        }
    }

    // Locked rows no declaration claimed: transitive pins.
    for (i, l) in locks.iter().enumerate() {
        if used[i] {
            continue;
        }
        let lv = lockv[i].clone();
        let hop = Hop::new("lock", cite(&l.provenance));
        let bv = match lv.is_empty() {
            // A project that is built with this one.
            true => unresolved("lock_without_version", ""),
            false => locked_value(lv),
        };
        // Beside a declaration for which the lockfile has a version, or that is
        // for a version itself, one that is another one.
        let name = l.coordinate.name.as_str();
        let (got, asked) = (selected.get(name), beside.get(name));
        let is_other = |v: &str| {
            let of = |d: &DeclValue| (d.kind, compare(e, d, v));
            let asked: Vec<_> = asked.into_iter().flatten().map(of).collect();
            let left_out = |c: &Option<CheckKind>| *c == Some(CheckKind::LockOutsideDeclared);
            // Where every file asks for another one that is said, also when the
            // project itself gets this one.
            if !asked.is_empty() && asked.iter().all(|(_, c)| left_out(c)) {
                return true;
            }
            let same = (ValueKind::Exact, Some(CheckKind::Agree));
            got.is_some_and(|got| !got.contains(v)) && !asked.contains(&same)
        };
        let other = versions_of(e, &lockv[i]).all(is_other);
        let mut notes = BTreeSet::new();
        if other {
            notes.insert("declared_name_other_version".to_string());
        }
        facts.push(lock_only_fact(e, l, &bv, vec![hop], SEQ_LOCK, notes));
    }
    // Go `// indirect` requires: transitive, but part of the build list.
    for d in &indirect {
        let raw = d.constraint.as_ref().map(|c| c.raw.as_str());
        let dv = decl_value(e, raw, gexact);
        let mut notes = BTreeSet::new();
        let hops = vec![Hop::new("declares", cite(&d.provenance))];
        let name = d.coordinate.name.as_str();
        if let Some((note, bv, bh)) = go_replaced(go, (go_own, go_work), name, raw, &hops, snapshot)
        {
            notes.insert(note);
            let replace = Some((&bv, "replace", bh, SEQ_SELF));
            let mut f = make_fact(
                e,
                d,
                Role::LockOnly,
                CheckKind::LockOnly,
                &dv,
                "declared",
                &hops,
                replace,
                None,
                notes,
                snapshot,
            );
            f.declared_at = None;
            facts.push(f);
            continue;
        }
        if let Some(g) = go_own {
            if g.sum.is_some() {
                let key = format!("{} {}", d.coordinate.name, raw.unwrap_or(""));
                notes.insert(if g.sum_present.contains(&key) {
                    "sum_present".into()
                } else {
                    "sum_missing".into()
                });
            }
        }
        facts.push(lock_only_fact(e, d, &dv, hops, SEQ_SELF, notes));
    }
    // NuGet: packages.lock.json per framework adds the TFM condition and
    // the lock type (design §2.5); the rows above carry the
    // framework-merged pins.
    if e == Ecosystem::Nuget {
        let mine: Vec<&NugetLockEntry> = eco
            .nuget_locks
            .iter()
            .filter(|n| dirname(&n.path) == m.path)
            .collect();
        let tfms: BTreeSet<&str> = mine.iter().map(|n| n.tfm.as_str()).collect();
        if tfms.len() > 1 {
            for f in facts.iter_mut() {
                let per: BTreeSet<String> = mine
                    .iter()
                    .filter(|n| n.id == f.name)
                    .filter_map(|n| Some(format!("tfm:{}={}", n.tfm, n.resolved.as_deref()?)))
                    .collect();
                if per.len() > 1 {
                    f.notes.push(format!(
                        "per_tfm {}",
                        per.into_iter().collect::<Vec<_>>().join(" ")
                    ));
                }
            }
        }
        for n in &mine {
            if n.kind == "CentralTransitive" {
                for f in facts
                    .iter_mut()
                    .filter(|f| f.name == n.id && f.role == Role::LockOnly)
                {
                    f.role = Role::Managed;
                }
            }
        }
    }
    if e == Ecosystem::Go {
        if let Some(g) = go_own {
            if let Some((tc, line)) = &g.toolchain {
                let c = Cite::new(snapshot, &g.path, Some(*line), &g.blob_oid);
                let v = tc.strip_prefix("go").unwrap_or(tc).to_string();
                let cand = |slot| Candidate {
                    slot,
                    rank: SEQ_SELF,
                    tie: 0,
                    value: Some(v.clone()),
                    kind: ValueKind::Exact,
                    source: "declared".into(),
                    reason: None,
                    hops: vec![Hop::new("declares", c.clone())],
                    needs: Vec::new(),
                    unless: Vec::new(),
                    scope: None,
                };
                facts.push(Fact {
                    ecosystem: Ecosystem::Go,
                    name: "go:toolchain".into(),
                    scope: crate::model::Scope::Build,
                    condition: None,
                    role: Role::Direct,
                    check: CheckKind::Agree,
                    combine: Combine::First,
                    declared_at: Some(c.clone()),
                    candidates: vec![cand(Slot::Declared), cand(Slot::Build)],
                    notes: Vec::new(),
                });
            }
        }
    }

    ModuleFacts {
        snapshot: snapshot.clone(),
        manifest_path: m.manifest_path.clone(),
        sources,
        facts,
        reasons: reasons.into_iter().collect(),
        inputs: inputs.into_iter().collect(),
    }
}

enum Pick {
    None,
    One(usize),
    Many(Vec<usize>),
}

/// The versions that an entry of a lockfile may stand for.
fn versions_of(e: Ecosystem, locked: &str) -> impl Iterator<Item = &str> {
    let python = e == Ecosystem::Pypi;
    let version = if python { bare_version(locked) } else { locked };
    // Of the others none has several.
    version.split(if python { " || " } else { "\0" })
}

/// The versions `all` of the rows `locked` of a lockfile, none of which is
/// there for certain, with what is said of them.
pub(super) fn all_in_doubt<'t>(all: &[String], locked: impl Iterator<Item = &'t str>) -> String {
    let doubt = |v: &'t str| &v[bare_version(v).len()..];
    let doubts: BTreeSet<&str> = locked.map(doubt).collect();
    let one = doubts.first().filter(|_| doubts.len() == 1);
    format!("{}{}", all.join(" || "), one.unwrap_or(&OR_NONE))
}

/// The value of an entry of a lockfile.
fn locked_value(version: String) -> DeclValue {
    if let Some(why) = locked_reason(&version) {
        return unresolved(why, &version);
    }
    let kind = match is_one_of(&version) {
        true => ValueKind::Range,
        false => ValueKind::Exact,
    };
    DeclValue {
        value: Some(version),
        kind,
        reason: None,
        notes: Vec::new(),
    }
}

/// Whether the locked row `l` is there for another scope than `d` asks in: it
/// says something of its own then.
fn apart(l: &Dependency, d: &Dependency) -> bool {
    use crate::model::Scope;
    let kind = |s: Scope| match s {
        Scope::Compile => Scope::Runtime,
        s => s,
    };
    has_row_per_scope(l) && kind(l.scope) != kind(d.scope)
}

/// Which unused lock rows of the same name belong to declaration `d`.
fn pick_lock(
    e: Ecosystem,
    dv: &DeclValue,
    cands: &[usize],
    lockv: &[String],
    d: &Dependency,
    locks: &[&Dependency],
) -> Pick {
    match cands {
        [] => Pick::None,
        [i] => Pick::One(*i),
        _ => {
            let checks: Vec<(usize, Option<CheckKind>)> = cands
                .iter()
                .map(|&i| (i, compare(e, dv, &lockv[i])))
                .collect();
            let with = |test: &dyn Fn(usize, Option<CheckKind>) -> bool| -> Vec<usize> {
                checks
                    .iter()
                    .filter(|(i, c)| test(*i, *c))
                    .map(|(i, _)| *i)
                    .collect()
            };
            // One from a URL or a path is not to be compared: it may be the
            // one that is installed, also beside one that fits.
            let placed = |i: usize| e == Ecosystem::Pypi && has_place(&lockv[i]);
            let fit = |c| matches!(c, Some(CheckKind::Agree | CheckKind::LockWithinRange));
            let among = |near: &dyn Fn(usize) -> bool| {
                let here = |i: usize| {
                    near(i)
                        && !(e == Ecosystem::Pypi
                            && locked_reason(&lockv[i]) == Some(LEFT_OUT_BY_MARKER))
                };
                match checks.iter().any(|(i, c)| here(*i) && fit(*c)) {
                    true => with(&|i, c| here(i) && (fit(c) || placed(i))),
                    // None is certain to fit: each that could not be compared
                    // may be the one.
                    false => with(&|i, c| here(i) && c.is_none()),
                }
            };
            // Each version that is there in the scope of `d`, for some version
            // of Python, may be the one; without any, those of other scopes, for
            // what the project runs with first those that it runs with.
            use crate::model::Scope;
            let runs = |s: Scope| matches!(s, Scope::Compile | Scope::Runtime | Scope::Optional);
            let mut fits = among(&|i| !apart(locks[i], d));
            if fits.is_empty() {
                fits = among(&|i| runs(locks[i].scope) == runs(d.scope));
            }
            if fits.is_empty() {
                fits = among(&|_| true);
            }
            if cands.iter().any(|i| has_row_per_scope(locks[*i])) {
                return match fits.as_slice() {
                    [] => Pick::One(cands[0]),
                    [i] => Pick::One(*i),
                    _ => Pick::Many(fits),
                };
            }
            let same_scope: Vec<usize> = fits
                .iter()
                .copied()
                .filter(|&i| locks[i].scope == d.scope)
                .collect();
            match (fits.as_slice(), same_scope.as_slice()) {
                ([i], _) | (_, [i]) => Pick::One(*i),
                ([], _) => {
                    // Nothing fits: the first in lock order, so the
                    // disagreement is reported, not hidden.
                    Pick::One(cands[0])
                }
                (_, _) => {
                    fits.sort_unstable();
                    Pick::Many(fits)
                }
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn make_fact(
    e: Ecosystem,
    d: &Dependency,
    role: Role,
    check: CheckKind,
    dv: &DeclValue,
    label: &str,
    hops: &[Hop],
    build: Option<(&DeclValue, &str, Vec<Hop>, u32)>,
    consumer: Option<(&DeclValue, Vec<Hop>)>,
    notes: BTreeSet<String>,
    snapshot: &SnapshotId,
) -> Fact {
    let cand = |slot, rank, v: &DeclValue, source: &str, hops: Vec<Hop>| Candidate {
        slot,
        rank,
        tie: 0,
        value: v.value.clone(),
        kind: v.kind,
        source: source.to_string(),
        reason: v.reason.clone(),
        hops: hops.into_iter().take(super::MAX_HOPS).collect(),
        needs: Vec::new(),
        unless: Vec::new(),
        scope: None,
    };
    let mut candidates = vec![cand(Slot::Declared, SEQ_SELF, dv, label, hops.to_vec())];
    if let Some((bv, src, bh, rank)) = build {
        candidates.push(cand(Slot::Build, rank, bv, src, bh));
    }
    // The declaration is the build's fallback when no lock supplies it.
    if !candidates
        .iter()
        .any(|c| c.slot == Slot::Build && c.rank == SEQ_SELF)
    {
        candidates.push(cand(Slot::Build, SEQ_SELF, dv, label, hops.to_vec()));
    }
    if let Some((cv, ch)) = consumer {
        candidates.push(cand(Slot::Consumer, SEQ_SELF, cv, "workspace", ch));
    }
    Fact {
        ecosystem: e,
        name: d.coordinate.name.clone(),
        scope: d.scope,
        condition: None,
        role,
        check,
        combine: Combine::First,
        declared_at: Some(Cite::new(
            snapshot,
            &d.provenance.path,
            d.provenance.line,
            &d.provenance.blob_oid,
        )),
        candidates,
        notes: notes.into_iter().collect(),
    }
}

fn lock_only_fact(
    e: Ecosystem,
    l: &Dependency,
    bv: &DeclValue,
    hops: Vec<Hop>,
    rank: u32,
    notes: BTreeSet<String>,
) -> Fact {
    Fact {
        ecosystem: e,
        name: l.coordinate.name.clone(),
        scope: l.scope,
        condition: None,
        role: Role::LockOnly,
        check: CheckKind::LockOnly,
        combine: Combine::First,
        declared_at: None,
        candidates: vec![Candidate {
            slot: Slot::Build,
            rank,
            tie: 0,
            value: bv.value.clone(),
            kind: bv.kind,
            source: if rank == SEQ_LOCK {
                "lockfile".into()
            } else {
                "declared".into()
            },
            reason: bv.reason.clone(),
            hops,
            needs: Vec::new(),
            unless: Vec::new(),
            scope: None,
        }],
        notes: notes.into_iter().collect(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Whether there are few names or many, each is found if it is anywhere in
    /// the text: also at the end of another one, and with no break between.
    #[test]
    fn many_names_are_found_like_one() {
        let text = "abcabd xaby_z\"aa-b\"\u{e9}\u{e8} bcab";
        let mut names: HashSet<String> = [
            "",
            "q",
            "abd",
            "cabd",
            "bcabd",
            "abcabe",
            "z\"aa",
            "\u{e9}\u{e8}",
            "\u{e8}\u{e9}",
            "bcabd x",
        ]
        .map(str::to_string)
        .into();
        // Every text of up to three of these letters, most of them not there.
        let letters = ["a", "b", "c", "d", "y"];
        for a in letters {
            for b in letters {
                names.extend(letters.map(|c| format!("{a}{b}{c}")));
                names.insert(format!("{a}{b}"));
            }
        }
        assert!(names.len() > FEW_NAMES);
        let want: HashSet<String> = names
            .iter()
            .filter(|n| text.contains(*n))
            .cloned()
            .collect();
        assert!(want.len() > 15 && want.len() < names.len());
        assert_eq!(occurring(text, names.clone()), want);
        assert_eq!(occurring("", names), HashSet::from([String::new()]));
        let few = HashSet::from(["abd".to_string(), "q".to_string()]);
        assert_eq!(occurring(text, few), HashSet::from(["abd".to_string()]));
    }

    /// A byte that no name has is not taken for one that a name has.
    #[test]
    fn a_byte_that_no_name_has_ends_a_match() {
        let of = |text: &str| {
            let mut found = HashSet::new();
            look_for(text, vec!["abc".to_string()], &mut found);
            found.len()
        };
        assert_eq!(of("?bc"), 0);
        assert_eq!(of("ab?"), 0);
        assert_eq!(of("?abc?"), 1);
    }

    /// Texts and names of a few letters, so that names have ends in common and
    /// lie in each other, and names of all lengths up to more than the text.
    #[test]
    fn names_that_pass_one_table_are_found_like_one() {
        let mut state = 7u32;
        let mut random = |below: usize| {
            state = state.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            (state >> 8) as usize % below
        };
        for letters in [&["a", "b"][..], &["a", "b", "-", "\u{e9}", "c", "d"]] {
            let text: Vec<&str> = (0..700).map(|_| letters[random(letters.len())]).collect();
            let mut names = HashSet::from([String::new()]);
            for i in 0..3000 {
                let length = 1 + random([4, 12, 40, 300][i % 4]);
                let from = random(text.len() - length);
                let mut name = text[from..from + length].to_vec();
                if i % 3 > 0 {
                    name[random(length)] = letters[random(letters.len())];
                }
                names.insert(name.concat());
            }
            names.insert(text.concat());
            names.insert(text.concat() + "a");
            let text = text.concat();
            assert!(names.iter().map(String::len).sum::<usize>() > 2 * TABLE_NODES);
            let there = names.iter().filter(|n| text.contains(*n));
            let there: HashSet<String> = there.cloned().collect();
            let absent = names.len() - there.len();
            assert!(
                there.len() > 400 && absent > 400,
                "{} {absent}",
                there.len()
            );
            assert_eq!(occurring(&text, names.clone()), there);
            for end in [End::First, End::Last] {
                let mut found = HashSet::new();
                let all = names.iter().cloned().collect();
                let left = look_by_end(text.as_bytes(), all, end, &mut found);
                assert!(left.iter().all(|name| !found.contains(name)));
                found.extend(left.into_iter().filter(|name| text.contains(&**name)));
                assert_eq!(found, there);
            }
        }
    }

    /// A name can be all of the text.
    #[test]
    fn a_name_as_long_as_the_text_is_found_by_its_end() {
        for end in [End::First, End::Last] {
            let mut found = HashSet::new();
            let names = ["abcd", "abce", "abcda"].map(str::to_string).to_vec();
            assert!(look_by_end(b"abcd", names, end, &mut found).is_empty());
            assert_eq!(found, HashSet::from(["abcd".to_string()]));
        }
    }

    /// Names that have both ends in common, and a text with nothing else, take
    /// no more steps than there are. The tables find what is left.
    #[test]
    fn names_that_take_too_many_steps_are_found_too() {
        let text = vec!["a".repeat(250); 8].join("b");
        let names: HashSet<String> = (128..=400).map(|i| "a".repeat(i)).collect();
        for end in [End::First, End::Last] {
            let mut found = HashSet::new();
            let all = names.iter().cloned().collect();
            assert!(!look_by_end(text.as_bytes(), all, end, &mut found).is_empty());
        }
        let there = names.iter().filter(|n| n.len() <= 250).cloned().collect();
        assert_eq!(occurring(&text, names), there);
        // Names that are too long for a table.
        let text = vec!["a".repeat(TABLE_NODES); 2].join("b");
        let names = (0..120).map(|i| "a".repeat(TABLE_NODES - 60 + i));
        let names: HashSet<String> = names.collect();
        let there = names.iter().filter(|n| n.len() <= TABLE_NODES);
        let there: HashSet<String> = there.cloned().collect();
        assert_eq!(there.len(), 61);
        assert_eq!(occurring(&text, names), there);
    }

    /// A yarn descriptor belongs to each declared name that ends before an `@`.
    #[test]
    fn descriptors_are_found_by_name() {
        let recorded = [
            ("*", "\0v\0@s/a@npm:b@1"),
            ("*", "\0v\0c@2"),
            (".", "\0v\0c@3"),
            ("*", "c"),
        ]
        .map(|(k1, k2)| ((k1.to_string(), k2.to_string()), "9".to_string()));
        let recorded = HashMap::from(recorded);
        let of = descriptors(&recorded, &HashSet::from(["@s/a", "c", "s/a"]));
        assert_eq!(of.len(), 2);
        assert_eq!(of["@s/a"], [("npm:b@1", "9")]);
        assert_eq!(of["c"], [("2", "9")]);
    }

    /// Names that end in more than one table are all found, also one that is
    /// longer than a table.
    #[test]
    fn many_long_names_are_found_in_a_text() {
        let long = "x".repeat(TABLE_NODES + 1);
        let mut names: HashSet<String> = (0..8000).map(|i| format!("name-{i}-of-many")).collect();
        names.insert(long.clone());
        let bytes: usize = names.iter().map(String::len).sum();
        assert!(bytes > 3 * TABLE_NODES);
        let there = ["name-7-of-many", "name-1999-of-many", &long];
        let text = format!("a {} b", there.join("-"));
        let want: HashSet<String> = there.map(str::to_string).into();
        assert_eq!(occurring(&text, names), want);
    }

    /// A name that is too long for a table is found like any other, whether the
    /// names are few enough for one table or are first looked for by their ends.
    #[test]
    fn a_name_that_is_too_long_for_a_table_is_found() {
        let short = || (0..FEW_NAMES).map(|i| format!("n{i}-"));
        let here = "x".repeat(TABLE_NODES / 2 + 1);
        let absent = "x".repeat(TABLE_NODES / 2) + "y";
        let text = format!("a n7-{here} b");
        for (long, is_here) in [(&here, true), (&absent, false)] {
            let names: HashSet<String> = short().chain([long.clone()]).collect();
            assert!(names.len() > FEW_NAMES);
            assert!(names.iter().map(String::len).sum::<usize>() <= TABLE_NODES);
            let found = occurring(&text, names);
            assert!(found.contains("n7-"));
            assert_eq!(found.contains(long), is_here);
            assert_eq!(found.len(), 1 + usize::from(is_here));
        }
        let names: HashSet<String> = short().chain([here.clone(), absent]).collect();
        assert!(names.iter().map(String::len).sum::<usize>() > TABLE_NODES);
        let want = HashSet::from(["n7-".to_string(), here]);
        assert_eq!(occurring(&text, names), want);
    }

    /// The evidence of a lockfile for one name that the project declares:
    /// whether it occurs, and whether it is listed.
    fn evidence(e: Ecosystem, path: &str, text: &str, name: &str) -> (bool, Option<bool>) {
        let file = SourceFile {
            path: path.into(),
            blob_oid: "b1".into(),
            kind: FileKind::Lockfile,
            bytes: text.as_bytes().to_vec(),
        };
        let names = BTreeSet::from([name.to_string()]);
        let declared = BTreeMap::from([((e, String::new()), names)]);
        let cargo_names = BTreeMap::from([(String::new(), "app".to_string())]);
        let mut out = Vec::new();
        lock_evidence(&mut out, &file, text, e, &declared, &cargo_names);
        assert_eq!(out.len(), 1);
        (out[0].present, out[0].listed)
    }

    /// Each ecosystem has its own ways to write one name.
    #[test]
    fn a_name_is_found_as_the_lockfile_writes_it() {
        let cargo = |dependency: &str, name: &str| {
            let text = format!(
                "version = 4\n\n[[package]]\nname = \"app\"\nversion = \"0.1.0\"\n\
                 dependencies = [\n \"{dependency}\",\n]\n"
            );
            evidence(Ecosystem::Cargo, "Cargo.lock", &text, name)
        };
        assert_eq!(cargo("serde_json", "serde-json"), (true, Some(true)));
        assert_eq!(cargo("serde-json", "serde-json"), (true, Some(true)));
        assert_eq!(cargo("serde.json", "serde-json"), (false, Some(false)));
        let python = |written: &str| {
            let text = format!("[[package]]\nname = \"{written}\"\nversion = \"1.0\"\n");
            evidence(Ecosystem::Pypi, "poetry.lock", &text, "zope-event-x").0
        };
        assert!(python("zope-event-x"));
        assert!(python("zope_event_x"));
        assert!(python("Zope.Event.X"));
        assert!(!python("zope event x"));
        let npm =
            r#"{"lockfileVersion":3,"packages":{"node_modules/JSONStream":{"version":"1.0.0"}}}"#;
        let found = |name| evidence(Ecosystem::Npm, "package-lock.json", npm, name).0;
        assert!(found("JSONStream"));
        assert!(found("jsonstream"));
        assert!(!found("json-stream"));
    }
}
