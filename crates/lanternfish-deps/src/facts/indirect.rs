//! Which modules use indirect packages the graph does not hold.
//!
//! A parser stores what it reads. For Go, Python and NuGet a lockfile (or
//! a `go.mod` from go 1.17 on) is stored entry by entry, so a package that
//! only another package pulls in has a row. For npm and Cargo only the
//! direct dependencies are stored, and with no lockfile the indirect set
//! is not in the source at all. An answer that was asked to count indirect
//! packages has to say so, or "no row" reads as "not used".
//!
//! The decision is made per module from what the graph already holds:
//!
//! | Ecosystem | Read in full when |
//! |---|---|
//! | npm, Cargo | never (only direct lockfile entries are stored) |
//! | Maven | never (a POM names direct dependencies, and a parent more) |
//! | Gradle | a lockfile in force covers every declared dependency |
//! | Go | `go.mod` says go 1.17 or later, outside a `go.work` |
//! | PyPI | every file that declares is locked: a manifest by a `uv.lock` or `poetry.lock` that lists every package it declares, a requirements file by being compiled |
//! | NuGet | `packages.lock.json` lists every declared package, or only `packages.config` declares |
//!
//! A module that declares nothing has nothing indirect, and one with a
//! file that could not be read in full is not read. Whatever cannot be
//! decided counts as not read.
//!
//! **Build requirements.** No lockfile of Python records what a package of
//! `[build-system] requires` pulls in, unless it lists the package for another
//! reason, with the extras that the build asks for, and no file says whether it
//! pulls in anything. A module that lacks nothing else is no unread one:
//! [`Unread::build`] names the packages.
//!
//! **Files without a module.** A manifest that does not parse and a
//! lockfile no manifest claims give no module, only a parser note. Each
//! place with such files counts like a module ([`Unread::unclaimed`]).
//!
//! **Visibility.** Only snapshots the caller sees are looked up. A module
//! is judged by facts its own snapshot decides: its rows' files, sources
//! and names, its own lockfiles and parser warnings. How a row resolved
//! across repositories, and the reasons a parent or a platform elsewhere
//! can cause, are never read.

use std::cell::OnceCell;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};

use anyhow::Result;
use rusqlite::{Connection, OptionalExtension, params};

use super::manifests::UnreadManifests;
use crate::js::PNPMFILES;
use crate::jvm::gradle::is_build_logic_source;
use crate::model::{
    Ecosystem, ModuleRole, computed_name, normalize_name, not_in_full, unclaimed_lock,
};
use crate::parser::{basename, classify_role, dirname, ups};
use crate::python_dotnet::{
    extras_of, is_dotnet_file, is_msbuild_project, is_nuget_lock, is_requirements, is_user_file,
    py_module_dir,
};
use crate::query::{self, Visible};
use crate::work::step;

/// The modules an answer covers.
#[derive(Debug, Clone, Copy, Default)]
pub struct Query<'a> {
    /// Only this ecosystem (`None`: every one).
    pub ecosystem: Option<Ecosystem>,
    /// Only these `(repo, full ref)` pairs (`None`: every visible one).
    pub refs: Option<&'a HashSet<(String, String)>>,
    /// Only the module with this manifest path or directory, whatever its
    /// role.
    pub module: Option<&'a str>,
    /// Count fixture, example, vendored and build-logic modules too.
    pub include_nonprimary: bool,
}

/// The modules whose indirect packages are not all in the graph.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Unread {
    /// Modules, per `(repo, ref)`, and places with files that gave no
    /// module ([`Self::unclaimed`]).
    pub modules: u64,
    /// Distinct repositories of those modules.
    pub repos: u64,
    /// Those with a lockfile that is not read in full.
    pub locked: u64,
    /// Those with a lockfile or compiled file that may not list every
    /// package.
    pub partial: u64,
    /// Those that are no module: a manifest that does not parse, or a
    /// folder with a lockfile no manifest claims. What they declare is not
    /// in the graph either. The modules in none of the three have no
    /// lockfile that lists every package.
    pub unclaimed: u64,
    /// Modules per ecosystem name.
    pub by_ecosystem: BTreeMap<String, u64>,
    /// The manifests of the modules that lack nothing but what their build
    /// requirements may pull in, each with the names of these. They are not
    /// among [`Self::modules`].
    pub build: UnreadManifests,
}

/// Why a module is not read in full.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Gap {
    /// What these build requirements pull in is not known; nothing else is
    /// missing.
    Build(BTreeSet<String>),
    /// A lockfile lists the packages, and is not read in full.
    Locked,
    /// A lockfile or compiled file is read, and may not list them all.
    Partial,
    /// Nothing lists them.
    NoLock,
}

/// The ecosystem of a file a parser reads, by its name; `None` for a file
/// that names no package.
pub(super) fn ecosystem_of(path: &str) -> Option<Ecosystem> {
    let b = basename(path);
    match b {
        "package.json" | "pnpm-workspace.yaml" | ".yarnrc.yml" | ".npmrc" => {
            return Some(Ecosystem::Npm);
        }
        b if PNPMFILES.contains(&b) => return Some(Ecosystem::Npm),
        _ if crate::js::is_rush_file(path) => return Some(Ecosystem::Npm),
        "go.mod" | "go.work" => return Some(Ecosystem::Go),
        "Cargo.toml" => return Some(Ecosystem::Cargo),
        "pyproject.toml" | "setup.cfg" | "setup.py" | "Pipfile" => return Some(Ecosystem::Pypi),
        "pom.xml" | "gradle.properties" | "gradle.lockfile" | "buildscript-gradle.lockfile" => {
            return Some(Ecosystem::Maven);
        }
        _ => {}
    }
    if let Some(e) = [Ecosystem::Npm, Ecosystem::Cargo, Ecosystem::Pypi]
        .into_iter()
        .find(|e| is_lockfile(*e, path))
    {
        return Some(e);
    }
    if is_build_logic_source(path) || super::maven::is_config(path) {
        Some(Ecosystem::Maven)
    } else if is_dotnet_file(path) {
        Some(Ecosystem::Nuget)
    } else if is_requirements(path) {
        Some(Ecosystem::Pypi)
    } else if [".gradle", ".gradle.kts", ".versions.toml", ".kt"]
        .iter()
        .any(|x| b.ends_with(x))
    {
        Some(Ecosystem::Maven)
    } else {
        None
    }
}

/// Whether a file of this name is a module of its own. The others belong
/// to the module of their folder.
pub(super) fn is_module_file(path: &str) -> bool {
    matches!(
        basename(path),
        "package.json" | "go.mod" | "Cargo.toml" | "pom.xml" | "build.gradle" | "build.gradle.kts"
    ) || is_msbuild_project(path)
        || is_user_file(path)
}

/// The folder of the module a file belongs to.
pub(super) fn home(eco: Ecosystem, path: &str) -> &str {
    match eco {
        Ecosystem::Pypi => py_module_dir(path),
        // `.mvn/maven.config` is for the POM beside `.mvn`.
        Ecosystem::Maven if super::maven::is_config(path) => dirname(dirname(path)),
        _ => dirname(path),
    }
}

/// Lockfile names per ecosystem whose presence says the entries exist in
/// the source.
pub(super) fn is_lockfile(eco: Ecosystem, path: &str) -> bool {
    let b = basename(path);
    match eco {
        Ecosystem::Npm => matches!(
            b,
            "package-lock.json"
                | "npm-shrinkwrap.json"
                | "pnpm-lock.yaml"
                | "yarn.lock"
                | "bun.lock"
                | "bun.lockb"
        ),
        Ecosystem::Cargo => b == "Cargo.lock",
        Ecosystem::Pypi => matches!(b, "uv.lock" | "poetry.lock" | "pdm.lock" | "Pipfile.lock"),
        Ecosystem::Nuget => is_nuget_lock(path),
        _ => false,
    }
}

/// Module reasons of a Gradle script's own content after which its
/// lockfile may not cover what the build uses. The reasons a platform in
/// another repository can cause are left out on purpose.
const GRADLE_OPEN: [&str; 9] = [
    "computed_config",
    "computed_dependency",
    "computed_platform",
    "convention_plugin",
    "cross_project_config",
    "lock_cap",
    "lockfile_without_locking",
    "nesting_cap",
    "script_plugin",
];

/// One module row.
struct Module {
    id: i64,
    ecosystem: Ecosystem,
    gradle: bool,
    path: String,
    manifest: String,
    role: String,
}

/// Files of one snapshot. A module is asked for its own by its folder, not
/// by a look at every file.
#[derive(Default)]
pub(super) struct Files {
    pub(super) all: BTreeSet<String>,
    /// Those that are no module of their own, by ecosystem and folder.
    shared: HashMap<Ecosystem, HashMap<String, Vec<String>>>,
    /// The folders of the lockfiles among them.
    locks: HashMap<Ecosystem, HashSet<String>>,
}

impl Files {
    fn insert(&mut self, p: String) {
        if self.all.contains(&p) {
            return;
        }
        if let Some(e) = ecosystem_of(&p) {
            if is_lockfile(e, &p) {
                let folders = self.locks.entry(e).or_default();
                folders.insert(dirname(&p).to_string());
            }
            if !is_module_file(&p) {
                let folders = self.shared.entry(e).or_default();
                let at = folders.entry(home(e, &p).to_string()).or_default();
                at.push(p.clone());
            }
        }
        self.all.insert(p);
    }

    /// The files that the module `m` is read from.
    fn of<'f>(&'f self, m: &'f Module) -> impl Iterator<Item = &'f str> {
        step(1);
        let own = (ecosystem_of(&m.manifest) == Some(m.ecosystem))
            .then(|| self.all.get(&m.manifest))
            .flatten();
        let shared = self.shared.get(&m.ecosystem).and_then(|s| s.get(&m.path));
        let shared = shared.into_iter().flatten().filter(|p| **p != m.manifest);
        own.into_iter()
            .chain(shared)
            .inspect(|_| step(1))
            .map(String::as_str)
    }

    /// Whether `path` is one of them.
    fn has(&self, path: &str) -> bool {
        self.all.contains(path)
    }

    /// Whether `m` is read from any of them.
    fn any_of(&self, m: &Module) -> bool {
        self.of(m).next().is_some()
    }
}

/// The parser's notes of one snapshot that bear on whether a file was
/// read.
#[derive(Default)]
pub(super) struct Notes {
    /// Files something was dropped from, unclaimed lockfiles included.
    pub(super) cut: Files,
    /// Files with an expression the parser does not evaluate.
    computed: Files,
    /// Those of them that name a NuGet package by such an expression.
    unnamed: Files,
    /// Files that may declare a dependency elsewhere or by code
    /// ([`not_in_full`]). A lockfile does not settle what they add: it can be
    /// for another configuration, or older. No lockfile has the
    /// `setup_requires` of a setup.py either.
    pub(super) open: Files,
    /// The folders of the Python projects that are members of a uv workspace
    /// whose root is not the first folder, with that of the root
    /// ([`DiagCode::WorkspaceRoot`](crate::model::DiagCode::WorkspaceRoot)).
    roots: HashMap<String, String>,
}

impl Notes {
    /// The places above the Python project in `folder` where a pyproject.toml
    /// can say where its packages come from: not those above the root of its
    /// workspace, when that was read.
    pub(super) fn uv_roots(&self, folder: &str) -> impl Iterator<Item = String> {
        let root = self.roots.get(folder);
        uv_roots_above(folder).take_while(move |p| root.is_none_or(|r| dirname(p) != r))
    }
}

/// What one file of a module contributes.
#[derive(Default)]
struct FileRows {
    /// Locked entries.
    locked: i64,
    /// Declared packages.
    declared: i64,
    /// Those of them that only build the project.
    build: i64,
    /// Declared packages, references to a project of the same snapshot
    /// left out.
    packages: i64,
    /// Entries with no exact version, such references left out.
    loose: i64,
}

/// The `(repo, full ref)` pairs `q` covers, of those `vis` sees.
pub(super) fn refs_of(
    conn: &Connection,
    q: &Query<'_>,
    vis: &Visible,
) -> Result<Vec<(String, String)>> {
    Ok(match (q.refs, vis) {
        (Some(r), _) => r
            .iter()
            .filter(|(repo, name)| vis.sees_ref(repo, name))
            .cloned()
            .collect(),
        (None, Visible::Refs(v)) => v.iter().cloned().collect(),
        (None, _) => query::snapshot_refs(conn)?
            .into_keys()
            .filter(|(repo, name)| vis.sees_ref(repo, name))
            .collect(),
    })
}

/// The modules of `q` that `vis` sees whose indirect packages the graph
/// does not hold in full.
pub fn unread(conn: &Connection, q: &Query<'_>, vis: &Visible) -> Result<Unread> {
    find(conn, q, vis, false)
}

/// Those of [`unread`] that have a lockfile, so that the source lists indirect
/// packages which the graph does not hold: for an answer that takes what the
/// graph holds of them without being asked for all of them.
pub fn unread_locks(conn: &Connection, q: &Query<'_>, vis: &Visible) -> Result<Unread> {
    find(conn, q, vis, true)
}

fn find(conn: &Connection, q: &Query<'_>, vis: &Visible, locks_only: bool) -> Result<Unread> {
    let refs = refs_of(conn, q, vis)?;
    let facts = super::store::has_build_facts(conn);
    let eco = q.ecosystem.map(Ecosystem::as_str);
    let mut out = Unread::default();
    let mut repos: BTreeSet<&str> = BTreeSet::new();
    let mut snap =
        conn.prepare_cached("SELECT id FROM snapshot WHERE repo_id = ?1 AND ref_name = ?2")?;
    let mut mods = conn.prepare_cached(
        "SELECT id, ecosystem, build_system, path, manifest_path, role FROM module
          WHERE snapshot_id = ?1 AND (?2 IS NULL OR ecosystem = ?2)",
    )?;
    for (repo, name) in &refs {
        let Some(sid) = snap
            .query_row(params![repo, name], |r| r.get::<_, i64>(0))
            .optional()?
        else {
            continue;
        };
        let notes = read_notes(conn, sid)?;
        let mods: Vec<Module> = mods
            .query_map(params![sid, eco], |r| {
                Ok((
                    r.get::<_, String>(1)?,
                    Module {
                        id: r.get(0)?,
                        ecosystem: Ecosystem::Bazel,
                        gradle: r.get::<_, String>(2)? == "gradle",
                        path: r.get(3)?,
                        manifest: r.get(4)?,
                        role: r.get(5)?,
                    },
                ))
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?
            .into_iter()
            .filter_map(|(e, m)| {
                Some(Module {
                    ecosystem: e.parse().ok()?,
                    ..m
                })
            })
            .collect();
        let shared = Shared::new(conn, sid);
        let mut add = |ecosystem: Ecosystem, n: u64| {
            out.modules += n;
            *out.by_ecosystem
                .entry(ecosystem.as_str().to_string())
                .or_default() += n;
            repos.insert(repo);
        };
        for m in &mods {
            let wanted = match q.module {
                Some(w) => w == m.manifest || is_folder(w, &m.path),
                None => q.include_nonprimary || m.role == "primary",
            };
            // A submodule pin names a repository, not a package set.
            if !wanted || m.ecosystem == Ecosystem::GitSubmodule {
                continue;
            }
            let Some(gap) = module_unread(conn, &shared, m, &mods, &notes, facts)? else {
                continue;
            };
            match gap {
                // No lockfile lists either of the two.
                Gap::NoLock | Gap::Build(_) if locks_only => continue,
                Gap::Build(names) => {
                    let at = (repo.clone(), name.clone(), m.manifest.clone());
                    out.build.files.insert(at.clone(), m.ecosystem);
                    let names: Vec<String> = names.into_iter().collect();
                    out.build.about.insert(at, names.join(", "));
                    continue;
                }
                Gap::Locked => out.locked += 1,
                Gap::Partial => out.partial += 1,
                Gap::NoLock => {}
            }
            add(m.ecosystem, 1);
        }
        for ((ecosystem, _), n) in unclaimed(q, &mods, &notes, locks_only) {
            add(ecosystem, n);
            out.unclaimed += n;
        }
    }
    out.repos = repos.len() as u64;
    Ok(out)
}

/// Whether a caller's `module` names the folder `path`.
pub(super) fn is_folder(module: &str, path: &str) -> bool {
    module == path || module.trim_end_matches('/') == path
}

/// The dependency files of one snapshot that were not read and belong to
/// no module, by ecosystem and folder: one per manifest, and one for a
/// folder with other files only. With `locks_only`, the folders with a
/// lockfile, each of them once.
fn unclaimed<'n>(
    q: &Query<'_>,
    mods: &[Module],
    notes: &'n Notes,
    locks_only: bool,
) -> BTreeMap<(Ecosystem, &'n str), u64> {
    let mut manifests: BTreeMap<(Ecosystem, &str), u64> = BTreeMap::new();
    let mut own: HashSet<(Ecosystem, &str)> = HashSet::new();
    let mut folders: HashSet<(Ecosystem, &str)> = HashSet::new();
    for m in mods {
        step(1);
        own.insert((m.ecosystem, &m.manifest));
        folders.insert((m.ecosystem, &m.path));
    }
    for p in notes.cut.all.union(&notes.open.all) {
        step(1);
        let Some(e) = ecosystem_of(p) else { continue };
        if locks_only && !is_lockfile(e, p) {
            continue;
        }
        let folder = home(e, p);
        let wanted = match q.module {
            Some(w) => w == p || is_folder(w, folder),
            None => q.include_nonprimary || classify_role(p) == ModuleRole::Primary,
        };
        let claimed =
            own.contains(&(e, p)) || (!is_module_file(p) && folders.contains(&(e, folder)));
        if wanted && q.ecosystem.is_none_or(|x| x == e) && !claimed {
            *manifests.entry((e, folder)).or_default() += u64::from(is_module_file(p));
        }
    }
    for n in manifests.values_mut() {
        *n = (*n).max(1);
    }
    manifests
}

/// What the parsers noted about the files of one snapshot. A new kind of
/// note is one more code or message here. Left out: how far the properties
/// and parents of a POM were followed, which the file alone does not
/// decide.
pub(super) fn read_notes(conn: &Connection, snapshot: i64) -> Result<Notes> {
    let mut n = Notes::default();
    let mut st = conn.prepare_cached(
        "SELECT DISTINCT path, code, message LIKE 'package id % needs evaluation',
                substr(message, 1, length(?6)) = ?6
                 OR message LIKE 'setup(setup_requires=%' FROM diagnostic
          WHERE snapshot_id = ?1
            AND ((code IN ('unevaluated-expression', 'package-place')
                  AND substr(message, 1, length(?7)) != ?7)
                 OR (severity = 'warn' AND code IN ('size-cap', 'depth-cap', 'count-cap',
                                                    'parse-error', 'not-utf8', 'missing-blob',
                                                    'symlink', 'excluded-by-config')
                     AND NOT (code = 'depth-cap' AND path LIKE '%pom.xml'
                              AND message LIKE '%property expansion deeper than %'))
                 OR (code = 'parse-error' AND message IN (?2, ?3, ?4, ?5)))",
    )?;
    let [npm, undeclared, cargo, gradle] = unclaimed_lock::ALL;
    let args = params![
        snapshot,
        npm,
        undeclared,
        cargo,
        gradle,
        not_in_full::PREFIX,
        // The name of a project says nothing of what it uses.
        computed_name::PREFIX
    ];
    let rows = st.query_map(args, |r| {
        Ok((
            r.get(0)?,
            r.get::<_, String>(1)?,
            r.get(2)?,
            r.get::<_, bool>(3)?,
        ))
    })?;
    for r in rows {
        let (path, code, unnamed, open): (String, _, bool, _) = r?;
        if open {
            n.open.insert(path.clone());
        }
        if matches!(code.as_str(), "unevaluated-expression" | "package-place") {
            if unnamed {
                n.unnamed.insert(path.clone());
            }
            n.computed.insert(path);
        } else {
            n.cut.insert(path);
        }
    }
    let mut st = conn.prepare_cached(
        "SELECT path, message FROM diagnostic
          WHERE snapshot_id = ?1 AND code = 'workspace-root'",
    )?;
    for r in st.query_map(params![snapshot], |r| {
        Ok((r.get::<_, String>(0)?, r.get(1)?))
    })? {
        let (path, root) = r?;
        n.roots.insert(dirname(&path).to_string(), root);
    }
    // An npm or Cargo lockfile that is a link, or whose path is not UTF-8,
    // has no note: its own row says so, also when the build facts are of
    // another version. Without any there are no lockfile tables.
    if super::store::has_fact_tables(conn) && super::store::has_lock_facts(conn) {
        let mut st = conn.prepare_cached(
            "SELECT path FROM bf_lockfile
              WHERE snapshot_id = ?1 AND entries_reason IN ('symlink', 'not_utf8')",
        )?;
        for path in st.query_map(params![snapshot], |r| r.get::<_, String>(0))? {
            let path = path?;
            // Such a path stands between quotes.
            let bare = path.strip_prefix('"').and_then(|p| p.strip_suffix('"'));
            n.cut.insert(bare.unwrap_or(&path).to_string());
        }
    }
    Ok(n)
}

/// The places above the Python project in `folder` where a pyproject.toml can
/// be the root of its workspace.
pub(super) fn uv_roots_above(folder: &str) -> impl Iterator<Item = String> {
    let above = (!folder.is_empty()).then(|| ups(dirname(folder)));
    above.into_iter().flatten().map(|d| {
        step(1);
        match d.is_empty() {
            true => "pyproject.toml".into(),
            false => format!("{d}/pyproject.toml"),
        }
    })
}

/// Why the graph does not hold every indirect package of `m`. `None`: it
/// does, or there is none.
fn module_unread(
    conn: &Connection,
    shared: &Shared<'_>,
    m: &Module,
    mods: &[Module],
    notes: &Notes,
    facts: bool,
) -> Result<Option<Gap>> {
    // One above that was not read can take the packages of `m` from elsewhere.
    let root_cut =
        || m.ecosystem == Ecosystem::Pypi && notes.uv_roots(&m.path).any(|p| notes.cut.has(&p));
    let cut = notes.cut.any_of(m) || notes.open.any_of(m) || root_cut();
    let computed = notes.computed.any_of(m);
    let any_row = || -> Result<bool> {
        Ok(conn
            .prepare_cached("SELECT 1 FROM dependency WHERE module_id = ?1")?
            .exists(params![m.id])?)
    };
    let files = match m.ecosystem {
        Ecosystem::Pypi | Ecosystem::Nuget => file_rows(conn, m)?,
        _ => BTreeMap::new(),
    };
    let mut build = BTreeSet::new();
    let whole = !cut
        && match m.ecosystem {
            // What a parent POM adds is not decided by this snapshot, so a
            // POM that declares nothing is not known to use nothing.
            Ecosystem::Maven if !m.gradle => false,
            Ecosystem::Maven => {
                facts
                    && !gradle_open(conn, m)?
                    && if any_row()? {
                        gradle_locked(conn, m)?
                    } else {
                        !computed
                    }
            }
            Ecosystem::Go if any_row()? => facts && go_lists_all(conn, m)?,
            Ecosystem::Pypi if !files.is_empty() => {
                let read = python_locked(conn, shared, m, mods, &files, notes, facts)?;
                build = read.clone().unwrap_or_default();
                read.is_some()
            }
            Ecosystem::Nuget if !files.is_empty() => {
                nuget_locked(conn, shared, m, mods, &files, notes)?
            }
            Ecosystem::Npm | Ecosystem::Cargo | Ecosystem::Bazel if any_row()? => false,
            // A `bun.lock` is known to be there, and not what it lists.
            Ecosystem::Npm => !computed && facts && !unparsed_lock(conn, m)?,
            _ => !computed,
        };
    if whole {
        return Ok((!build.is_empty()).then_some(Gap::Build(build)));
    }
    Ok(Some(gap_of(conn, shared, m, &files, notes)?))
}

/// Whether `m` has a lockfile no parser reads.
fn unparsed_lock(conn: &Connection, m: &Module) -> Result<bool> {
    Ok(conn
        .prepare_cached(
            "SELECT 1 FROM bf_module WHERE module_id = ?1 AND reasons LIKE '%\"lock_unparsed %'",
        )?
        .exists(params![m.id])?)
}

/// Why `m`, which is not read in full, is not.
fn gap_of(
    conn: &Connection,
    shared: &Shared<'_>,
    m: &Module,
    files: &BTreeMap<String, FileRows>,
    notes: &Notes,
) -> Result<Gap> {
    // These say what they list completely or not at all; a file that does
    // not is not a lockfile the reader could search.
    if matches!(m.ecosystem, Ecosystem::Maven | Ecosystem::Go) {
        return Ok(Gap::NoLock);
    }
    let lock = |p: &str| is_lockfile(m.ecosystem, p);
    let cut_lock = notes.cut.locks.get(&m.ecosystem);
    if cut_lock.is_some_and(|folders| folders.contains(&m.path)) {
        return Ok(Gap::Locked);
    }
    let read = matches!(m.ecosystem, Ecosystem::Pypi | Ecosystem::Nuget);
    let row: Option<(String, String)> = if super::store::has_fact_tables(conn) {
        conn.prepare_cached("SELECT inputs, reasons FROM bf_module WHERE module_id = ?1")?
            .query_row(params![m.id], |r| Ok((r.get(0)?, r.get(1)?)))
            .optional()?
    } else {
        None
    };
    let locked = match row {
        Some((inputs, reasons)) => {
            let inputs: Vec<(String, String, String, String)> =
                serde_json::from_str(&inputs).unwrap_or_default();
            let reasons: Vec<String> = serde_json::from_str(&reasons).unwrap_or_default();
            reasons.iter().any(|r| r.starts_with("lock_unparsed "))
                || (!read && inputs.iter().any(|(_, _, p, _)| lock(p)))
        }
        None if read => false,
        None => conn
            .prepare_cached("SELECT 1 FROM dependency WHERE module_id = ?1 AND source = 'locked'")?
            .exists(params![m.id])?,
    };
    if locked {
        return Ok(Gap::Locked);
    }
    if files.values().any(|f| f.locked > 0) || shared.in_uv_workspace(m)? {
        return Ok(Gap::Partial);
    }
    Ok(Gap::NoLock)
}

/// What the modules of one snapshot look up in the others. Each is read
/// once, for the first module that asks.
struct Shared<'c> {
    conn: &'c Connection,
    snapshot: i64,
    /// The folders whose Python module has rows of a `uv.lock` in it.
    uv_locks: OnceCell<HashSet<String>>,
    /// The normalized names of the Python projects.
    projects: OnceCell<HashSet<String>>,
}

impl<'c> Shared<'c> {
    fn new(conn: &'c Connection, snapshot: i64) -> Self {
        Shared {
            conn,
            snapshot,
            uv_locks: OnceCell::new(),
            projects: OnceCell::new(),
        }
    }

    /// The set in `cell`, filled from the one column of `sql` on first use.
    fn set<'s>(
        &self,
        cell: &'s OnceCell<HashSet<String>>,
        sql: &str,
        of: fn(String) -> String,
    ) -> Result<&'s HashSet<String>> {
        if let Some(s) = cell.get() {
            return Ok(s);
        }
        let mut st = self.conn.prepare_cached(sql)?;
        let mut all = HashSet::new();
        for r in st.query_map(params![self.snapshot], |r| r.get(0))? {
            step(1);
            all.insert(of(r?));
        }
        Ok(cell.get_or_init(|| all))
    }

    /// Whether a folder above `m` has a `uv.lock`: the lockfile of a
    /// workspace `m` may be a member of.
    fn in_uv_workspace(&self, m: &Module) -> Result<bool> {
        if m.ecosystem != Ecosystem::Pypi || m.path.is_empty() {
            return Ok(false);
        }
        let locks = self.set(
            &self.uv_locks,
            "SELECT DISTINCT d.path FROM dependency d JOIN module m ON m.id = d.module_id
              WHERE d.snapshot_id = ?1 AND m.ecosystem = 'pypi' AND d.source = 'locked'
                AND d.path = CASE m.path WHEN '' THEN '' ELSE m.path || '/' END || 'uv.lock'",
            |p| dirname(&p).to_string(),
        )?;
        Ok(!locks.is_empty()
            && ups(dirname(&m.path)).any(|d| {
                step(1);
                locks.contains(d)
            }))
    }

    /// Whether a Python project of the snapshot has this normalized name.
    fn has_project(&self, name: &str) -> Result<bool> {
        let all = self.set(
            &self.projects,
            "SELECT name FROM module WHERE snapshot_id = ?1 AND ecosystem = 'pypi'
                AND name IS NOT NULL",
            |n| normalize_name(Ecosystem::Pypi, &n),
        )?;
        Ok(all.contains(name))
    }
}

/// The module's dependency rows by file. `res_via = 'parser'` rows were
/// resolved by the module's own parser, so they do not depend on what else
/// is in the graph.
fn file_rows(conn: &Connection, m: &Module) -> Result<BTreeMap<String, FileRows>> {
    let mut st = conn.prepare_cached(
        "SELECT path, SUM(source = 'locked'),
                SUM(source != 'locked'),
                SUM(source != 'locked' AND ecosystem = 'pypi' AND scope = 'build'),
                SUM(source != 'locked' AND NOT (res_via = 'parser' AND constraint_raw IS NULL
                                                AND res_kind = 'internal-resolved')),
                SUM(CASE WHEN locked_version IS NOT NULL
                           OR (constraint_raw LIKE '==%' AND constraint_raw NOT GLOB '*[,* ;]*')
                           OR (res_via = 'parser' AND constraint_raw IS NULL
                               AND res_kind = 'internal-resolved')
                         THEN 0 ELSE 1 END)
           FROM dependency WHERE module_id = ?1 GROUP BY path",
    )?;
    let rows = st
        .query_map(params![m.id], |r| {
            Ok((
                r.get(0)?,
                FileRows {
                    locked: r.get(1)?,
                    declared: r.get(2)?,
                    build: r.get(3)?,
                    packages: r.get(4)?,
                    loose: r.get(5)?,
                },
            ))
        })?
        .collect::<rusqlite::Result<_>>()?;
    Ok(rows)
}

/// Whether the lockfile or compiled file `lock` lists every package the
/// files `declaring` of `m` declare. Left out: a project of the same
/// snapshot, whose packages the lockfile lists instead of itself.
///
/// `None`: it does not. Else the build requirements of a Python project that it
/// does not list, or not with each extra; it has no place for them.
fn covers(
    conn: &Connection,
    shared: &Shared<'_>,
    m: &Module,
    mods: &[Module],
    lock: &str,
    declaring: impl Fn(&str) -> bool,
) -> Result<Option<BTreeSet<String>>> {
    let mut st = conn.prepare_cached(
        "SELECT DISTINCT path, name, raw_name, scope = 'build' FROM dependency
          WHERE module_id = ?1 AND source NOT IN ('locked', 'sdk-baseline')
            AND NOT (res_via = 'parser' AND constraint_raw IS NULL
                     AND res_kind = 'internal-resolved')
            -- No tool installs what is for other versions of Python.
            AND NOT (ecosystem = 'pypi' AND COALESCE(constraint_raw, '') LIKE '%; %')
            AND (name NOT IN (SELECT name FROM dependency WHERE module_id = ?1 AND path = ?2)
                 OR (ecosystem = 'pypi' AND scope = 'build' AND raw_name LIKE '%[%'))",
    )?;
    let mut entry = conn.prepare_cached(
        "SELECT raw_name FROM dependency WHERE module_id = ?1 AND path = ?2 AND name = ?3",
    )?;
    let missing: Vec<(String, String, String, bool)> = st
        .query_map(params![m.id, lock], |r| {
            Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?))
        })?
        .collect::<rusqlite::Result<_>>()?;
    let mut unlisted = BTreeSet::new();
    for (path, name, raw, build) in missing {
        // `ProjectReference` rows keep the project's path as their name.
        if !declaring(&path) || (m.ecosystem == Ecosystem::Nuget && is_msbuild_project(&raw)) {
            continue;
        }
        let python = m.ecosystem == Ecosystem::Pypi;
        if python && mods.iter().any(|o| o.id != m.id) && shared.has_project(&name)? {
            continue;
        }
        if !(python && build) {
            return Ok(None);
        }
        // The entries of one package all have the same extras.
        let listed: Option<String> = entry
            .query_row(params![m.id, lock, name], |r| r.get(0))
            .optional()?;
        let Some(listed) = listed else {
            unlisted.insert(name);
            continue;
        };
        let has: HashSet<&str> = extras_of(&listed).collect();
        let lacks: Vec<&str> = extras_of(&raw).filter(|e| !has.contains(e)).collect();
        if !lacks.is_empty() {
            unlisted.insert(format!("{name}[{}]", lacks.join(",")));
        }
    }
    Ok(Some(unlisted))
}

/// Every declaring file is locked. A `uv.lock` or `poetry.lock` that lists
/// every package the manifests declare counts for all of them, and so does
/// none when they declare build requirements only and no lockfile is there that
/// is not read. A manifest that names only those can still leave its dependencies to the build (`dynamic`), which has
/// no row. That is also why a compiled requirements file never counts for a
/// manifest.
///
/// `None`: one is not. Else the build requirements that no lockfile lists.
fn python_locked(
    conn: &Connection,
    shared: &Shared<'_>,
    m: &Module,
    mods: &[Module],
    files: &BTreeMap<String, FileRows>,
    notes: &Notes,
    facts: bool,
) -> Result<Option<BTreeSet<String>>> {
    let manifest = |p: &str| matches!(basename(p), "pyproject.toml" | "setup.cfg" | "setup.py");
    let mut locked: Option<BTreeSet<String>> = None;
    for (p, f) in files {
        if is_lockfile(m.ecosystem, p) && f.locked > 0 {
            let found = covers(conn, shared, m, mods, p, manifest)?;
            // One that lists them all settles it.
            if let Some(b) = found
                && locked.as_ref().is_none_or(|a| b.len() < a.len())
            {
                locked = Some(b);
            }
        }
    }
    // A manifest that computes its requirements may declare packages no row
    // shows; a lockfile lists them. A requirements file with such a note
    // names something that was not followed, or only looks compiled.
    let mut open = notes.computed.of(m);
    if open.any(|p| !(locked.is_some() && manifest(p))) {
        return Ok(None);
    }
    let mut builds = files.iter().filter(|(p, _)| manifest(p));
    if locked.is_none()
        && builds.all(|(_, f)| f.declared == f.build)
        && !(facts && unparsed_lock(conn, m)?)
    {
        // The empty path has no rows: nothing is listed.
        locked = covers(conn, shared, m, mods, "", manifest)?;
    }
    // A compiled file has a version for everything it lists.
    let compiled = |p: &str| files.get(p).is_some_and(|f| f.locked > 0 && f.loose == 0);
    for (p, _) in files.iter().filter(|(_, f)| f.declared > 0) {
        let whole = if manifest(p) {
            locked.is_some()
        } else if compiled(p) {
            true
        } else if let Some(stem) = p.strip_suffix(".in") {
            // The source of a compiled file.
            let txt = format!("{stem}.txt");
            let covered = covers(conn, shared, m, mods, &txt, |d| d == p)?;
            compiled(&txt) && covered.is_some_and(|b| b.is_empty())
        } else {
            false
        };
        if !whole {
            return Ok(None);
        }
    }
    // A requirements file of locked rows only.
    let whole = files
        .iter()
        .all(|(p, f)| f.locked == 0 || is_lockfile(m.ecosystem, p) || compiled(p));
    Ok(whole.then(|| locked.unwrap_or_default()))
}

/// `packages.lock.json` lists every package, when it lists the declared
/// ones. So does `packages.config`, when no other file of the project
/// names one, a computed id included.
fn nuget_locked(
    conn: &Connection,
    shared: &Shared<'_>,
    m: &Module,
    mods: &[Module],
    files: &BTreeMap<String, FileRows>,
    notes: &Notes,
) -> Result<bool> {
    for (p, f) in files {
        if is_lockfile(m.ecosystem, p) && f.locked > 0 {
            return Ok(covers(conn, shared, m, mods, p, |_| true)?.is_some());
        }
    }
    let config = |p: &str| basename(p).eq_ignore_ascii_case("packages.config");
    let unnamed = notes.unnamed.any_of(m);
    Ok(!unnamed
        && files.keys().any(|p| config(p))
        && files.iter().all(|(p, f)| f.packages == 0 || config(p)))
}

/// `go.mod` lists every module of the build from go 1.17 on. The graph
/// keeps that as the kind of each requirement's value: exact when the file
/// decides it, a lower bound before 1.17 or inside a `go.work`.
fn go_lists_all(conn: &Connection, m: &Module) -> Result<bool> {
    let (exact, bound): (i64, i64) = conn
        .prepare_cached(
            "SELECT COALESCE(SUM(c.kind = 'exact' AND c.source != 'replace'), 0),
                    COALESCE(SUM(c.kind = 'range'), 0)
               FROM bf_fact f JOIN bf_candidate c ON c.fact_id = f.id
              WHERE f.module_id = ?1 AND f.ecosystem = 'go' AND f.name != 'go:toolchain'",
        )?
        .query_row(params![m.id], |r| Ok((r.get(0)?, r.get(1)?)))?;
    Ok(exact > 0 && bound == 0)
}

/// Whether the module's own script says something its lockfile may not
/// cover.
fn gradle_open(conn: &Connection, m: &Module) -> Result<bool> {
    let reasons: Option<String> = conn
        .prepare_cached("SELECT reasons FROM bf_module WHERE module_id = ?1")?
        .query_row(params![m.id], |r| r.get(0))
        .optional()?;
    let Some(reasons) = reasons else {
        return Ok(true);
    };
    let Ok(reasons) = serde_json::from_str::<Vec<String>>(&reasons) else {
        return Ok(true);
    };
    Ok(reasons
        .iter()
        .any(|r| GRADLE_OPEN.contains(&r.split_whitespace().next().unwrap_or(""))))
}

/// Whether a lockfile in force covers every dependency the script declares
/// (locking can be switched on for some configurations only).
fn gradle_locked(conn: &Connection, m: &Module) -> Result<bool> {
    let lock: Option<String> = conn
        .prepare_cached(
            "SELECT cite_path FROM bf_source WHERE module_id = ?1 AND kind = 'lockfile'",
        )?
        .query_row(params![m.id], |r| r.get(0))
        .optional()?;
    let Some(lock) = lock else {
        return Ok(false);
    };
    let elsewhere = conn
        .prepare_cached(
            "SELECT 1 FROM bf_fact WHERE module_id = ?1 AND role = 'direct'
                AND (notes LIKE '%\"not_in_lockfile\"%' OR notes LIKE '%\"not_locked_for_scope\"%')",
        )?
        .exists(params![m.id])?;
    if elsewhere {
        return Ok(false);
    }
    let mut locked: HashSet<String> = HashSet::new();
    let mut declared: HashSet<String> = HashSet::new();
    let mut st = conn.prepare_cached(
        "SELECT name, source = 'locked', path FROM dependency WHERE module_id = ?1
            AND NOT (res_via = 'parser' AND res_kind = 'internal-resolved'
                     AND constraint_raw IS NULL AND source != 'locked')",
    )?;
    let rows = st.query_map(params![m.id], |r| {
        Ok((
            r.get::<_, String>(0)?,
            r.get::<_, bool>(1)?,
            r.get::<_, String>(2)?,
        ))
    })?;
    for r in rows {
        let (name, is_lock, path) = r?;
        if !is_lock {
            declared.insert(name);
        } else if path == lock {
            locked.insert(name);
        }
    }
    Ok(declared.is_subset(&locked))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A note on a file the parsers read is attributed to an ecosystem, or
    /// a file that gave no module would go unsaid.
    #[test]
    fn every_file_a_parser_reads_has_an_ecosystem() {
        let paths = [
            "package.json",
            "pnpm-workspace.yaml",
            ".yarnrc.yml",
            "package-lock.json",
            "npm-shrinkwrap.json",
            "pnpm-lock.yaml",
            "yarn.lock",
            "bun.lock",
            "bun.lockb",
            ".npmrc",
            ".pnpmfile.cjs",
            ".pnpmfile.mjs",
            "pnpmfile.js",
            "rush.json",
            "common/config/rush/pnpm-config.json",
            "go.mod",
            "go.work",
            "Cargo.toml",
            "Cargo.lock",
            "pom.xml",
            ".mvn/maven.config",
            "a/.mvn/maven.config",
            "gradle.properties",
            "gradle.lockfile",
            "buildscript-gradle.lockfile",
            "gradle/libs.versions.toml",
            "build.gradle",
            "settings.gradle.kts",
            "buildSrc/src/main/kotlin/Versions.kt",
            "build-logic/x/src/main/java/org/ex/P.java",
            "buildSrc/src/main/groovy/P.groovy",
            "pyproject.toml",
            "setup.cfg",
            "setup.py",
            "uv.lock",
            "poetry.lock",
            "Pipfile",
            "requirements-dev.txt",
            "requirements/base.in",
            "App.csproj",
            "App.fsproj",
            "App.vbproj",
            "Shared.projitems",
            "Directory.Build.props",
            "Directory.Build.targets",
            "packages.config",
            "packages.lock.json",
        ];
        let mut asked: BTreeSet<String> = BTreeSet::new();
        for p in crate::default_parsers() {
            for f in p.detect(&paths) {
                let e = ecosystem_of(&f.path);
                assert!(
                    e.is_some_and(|e| p.ecosystems().contains(&e)),
                    "{}: {e:?}",
                    f.path
                );
                asked.insert(f.path);
            }
        }
        assert_eq!(asked.len(), paths.len(), "{asked:?}");
    }

    /// A linked lockfile counts in its own snapshot and in no other one: what a
    /// caller reads of a repository says nothing of one that is hidden.
    #[test]
    fn a_linked_lockfile_counts_in_its_own_snapshot() {
        let app = r#"{"name": "app", "version": "1.0.0"}"#;
        let conn = super::super::tests::graph(&[
            ("h/a", "refs/heads/main", vec![("package.json", app)]),
            ("h/hidden", "refs/heads/main", vec![("package.json", app)]),
        ]);
        let of = |sees: &[&str]| {
            let main = |r: &&str| ((*r).to_string(), "refs/heads/main".to_string());
            let vis = Visible::Refs(sees.iter().map(main).collect());
            unread(&conn, &Query::default(), &vis).unwrap()
        };
        assert_eq!(of(&["h/a", "h/hidden"]), Unread::default());
        for (path, reason) in [
            ("package-lock.json", "symlink"),
            ("x/Cargo.lock", "not_utf8"),
        ] {
            conn.execute(
                "INSERT INTO bf_lockfile(snapshot_id, path, blob_oid, format, entries_state,
                                         entries_reason, edges_state, edges_reason)
                 SELECT id, ?1, 'b', 'npm', 'not_read', ?2, 'not_read', ?2
                   FROM snapshot WHERE repo_id = 'h/hidden'",
                params![path, reason],
            )
            .unwrap();
        }
        assert_eq!(of(&["h/hidden"]).modules, 2);
        assert_eq!(of(&["h/a"]), Unread::default());
        assert_eq!(of(&["h/a", "h/hidden"]).repos, 1);
        // Build facts of another version take nothing from what is disclosed.
        conn.execute_batch("UPDATE meta SET value = '5' WHERE key = 'bf_resolver_version'")
            .unwrap();
        assert!(!super::super::store::has_build_facts(&conn));
        assert_eq!(of(&["h/hidden"]).modules, 2);
        assert_eq!((of(&["h/a"]).modules, of(&["h/a"]).locked), (1, 0));
        conn.execute_batch("UPDATE meta SET value = '0' WHERE key = 'bf_lock_version'")
            .unwrap();
        assert_eq!(of(&["h/hidden"]).modules, 1);
        let current = "UPDATE meta SET value = ?1 WHERE key = 'bf_resolver_version'";
        conn.execute(current, [super::super::RESOLVER_VERSION])
            .unwrap();
        // The table of another version can have other columns, so it is not
        // looked at.
        conn.execute_batch(
            "UPDATE meta SET value = '0' WHERE key = 'bf_lock_version';
             DROP TABLE bf_lockfile; CREATE TABLE bf_lockfile(other TEXT);",
        )
        .unwrap();
        assert_eq!(of(&["h/hidden"]), Unread::default());
    }

    /// A lockfile that no parser reads is said to be one over a graph of
    /// another version too, and never called "no lockfile".
    #[test]
    fn an_unread_lockfile_is_one_in_a_graph_of_another_version() {
        let app = r#"{"name": "app", "version": "1.0.0", "dependencies": {"x": "^1"}}"#;
        let conn =
            super::super::tests::graph(&[("h/a", "refs/heads/main", vec![("package.json", app)])]);
        // As a build from a mirror with a `bun.lock` has it.
        let sql = "UPDATE bf_module SET reasons = '[\"lock_unparsed bun.lock\"]'";
        assert_eq!(conn.execute(sql, []).unwrap(), 1);
        let of = |f: fn(&Connection, &Query<'_>, &Visible) -> Result<Unread>| {
            f(&conn, &Query::default(), &Visible::All).unwrap()
        };
        let now = (of(unread), of(unread_locks));
        assert_eq!((now.0.locked, now.1.locked), (1, 1));
        conn.execute_batch("UPDATE meta SET value = '5' WHERE key = 'bf_resolver_version'")
            .unwrap();
        assert_eq!((of(unread), of(unread_locks)), now);
    }

    /// Only a note the file itself decides says that it was not read.
    #[test]
    fn a_note_other_files_decide_does_not_cut_a_pom() {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "CREATE TABLE diagnostic(snapshot_id INTEGER, path TEXT, code TEXT, severity TEXT,
                                     message TEXT);
             INSERT INTO diagnostic VALUES
               (1, 'a/pom.xml', 'depth-cap', 'warn',
                'parent chain or property expansion deeper than 64'),
               (1, 'b/pom.xml', 'depth-cap', 'warn',
                'version ${v}: property expansion deeper than 64'),
               (1, 'c/pom.xml', 'depth-cap', 'warn', 'elements nested deeper than 64'),
               (1, 'd/pom.xml', 'parse-error', 'warn', 'unexpected end of file');",
        )
        .unwrap();
        let cut = read_notes(&conn, 1).unwrap().cut.all;
        assert_eq!(
            cut.into_iter().collect::<Vec<_>>(),
            ["c/pom.xml", "d/pom.xml"]
        );
    }

    /// A note is found by the folder of its file: every module and every
    /// note is looked at once.
    #[test]
    fn the_work_grows_with_the_modules_and_the_notes() {
        let steps = |n: usize| {
            let mut notes = Notes::default();
            let mut mods = Vec::new();
            for i in 0..n {
                notes.cut.insert(format!("a{i}/build.gradle"));
                notes.open.insert(format!("a{i}/x.gradle"));
                notes.computed.insert(format!("b{i}/gradle.properties"));
                mods.push(Module {
                    id: 0,
                    ecosystem: Ecosystem::Maven,
                    gradle: true,
                    path: format!("a{i}"),
                    manifest: format!("a{i}/build.gradle"),
                    role: "primary".into(),
                });
            }
            crate::work::steps_of(|| {
                assert!(mods.iter().all(|m| notes.cut.any_of(m)));
                assert!(mods.iter().all(|m| notes.open.any_of(m)));
                assert!(!mods.iter().any(|m| notes.computed.any_of(m)));
                assert!(unclaimed(&Query::default(), &mods, &notes, false).is_empty());
            })
        };
        let (one, two) = (steps(1000), steps(2000));
        assert!(one > 1000 && two < one * 5 / 2, "{one} {two}");
    }

    #[test]
    fn a_module_has_its_manifest_and_the_shared_files_of_its_folder() {
        let m = |e, path: &str, manifest: &str| Module {
            id: 0,
            ecosystem: e,
            gradle: false,
            path: path.into(),
            manifest: manifest.into(),
            role: "primary".into(),
        };
        let mut f = Files::default();
        for p in [
            "a/App.csproj",
            "a/Other.csproj",
            "a/x.props",
            "x.props",
            "a/package.json",
            "a/requirements/dev.txt",
        ] {
            f.insert(p.into());
            f.insert(p.into());
        }
        let of = |m: Module| f.of(&m).map(str::to_string).collect::<Vec<_>>();
        let net = of(m(Ecosystem::Nuget, "a", "a/App.csproj"));
        assert!(net.contains(&"a/App.csproj".into()) && net.contains(&"a/x.props".into()));
        assert!(!net.contains(&"x.props".into()) && !net.contains(&"a/package.json".into()));
        assert_eq!(
            of(m(Ecosystem::Npm, "a", "a/package.json")),
            ["a/package.json"]
        );
        assert_eq!(
            of(m(Ecosystem::Pypi, "a", "a/setup.py")),
            ["a/requirements/dev.txt"]
        );
        assert!(of(m(Ecosystem::Npm, "b", "b/package.json")).is_empty());
    }

    /// What the modules look up in the others is read once for all of them.
    #[test]
    fn python_modules_do_not_read_each_other() {
        let steps = |n: usize, locked: bool| {
            let mut files = vec![(
                "pyproject.toml".to_string(),
                "[project]\nname = \"root\"\ndependencies = [\"left\"]\n".to_string(),
            )];
            let entry = "[[package]]\nname = \"left\"\nversion = \"1.0.0\"\n";
            files.extend(locked.then(|| ("uv.lock".to_string(), entry.to_string())));
            for i in 0..n {
                let next = (i + 1) % n;
                let text =
                    format!("[project]\nname = \"m{i}\"\ndependencies = [\"m{next}\", \"left\"]\n");
                files.push((format!("a/m{i}/pyproject.toml"), text));
                files.push((format!("a/m{i}/poetry.lock"), entry.to_string()));
            }
            let files = files
                .iter()
                .map(|(p, t)| (p.as_str(), t.as_str()))
                .collect();
            let conn = super::super::tests::graph(&[("h/a", "refs/heads/main", files)]);
            let mut found = Unread::default();
            let steps = crate::work::steps_of(|| {
                found = unread(&conn, &Query::default(), &Visible::All).unwrap();
            });
            println!("{n} {locked}: {steps} {found:?}");
            steps
        };
        for locked in [false, true] {
            let (one, two) = (steps(100, locked), steps(200, locked));
            assert!(one > 0 && two < one * 5 / 2, "{locked}: {one}, then {two}");
        }
    }
}
