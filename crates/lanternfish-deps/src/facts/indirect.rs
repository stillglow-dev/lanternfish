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
//! | PyPI | every file that declares is locked: a manifest by `uv.lock` or `poetry.lock`, a requirements file by being compiled |
//! | NuGet | `packages.lock.json`, or only `packages.config` declares |
//!
//! A module that declares nothing has nothing indirect, unless a file of
//! it could not be read. Whatever cannot be decided counts as not read.
//!
//! **Visibility.** Only snapshots the caller sees are looked up. A module
//! is judged by facts its own snapshot decides: its rows' files, sources
//! and names, its own lockfiles and parser warnings. How a row resolved
//! across repositories, and the reasons a parent or a platform elsewhere
//! can cause, are never read.

use std::collections::{BTreeMap, BTreeSet, HashSet};

use anyhow::Result;
use rusqlite::{Connection, OptionalExtension, params};

use crate::model::Ecosystem;
use crate::query::{self, Visible};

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
    /// Modules, per `(repo, ref)`.
    pub modules: u64,
    /// Distinct repositories of those modules.
    pub repos: u64,
    /// Those with a lockfile that is not read in full; the others have
    /// none that lists every package.
    pub locked: u64,
    /// Modules per ecosystem name.
    pub by_ecosystem: BTreeMap<String, u64>,
}

/// Lockfile names per ecosystem whose presence says the entries exist in
/// the source.
fn is_lockfile(eco: Ecosystem, path: &str) -> bool {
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
        Ecosystem::Nuget => b == "packages.lock.json",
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

fn basename(p: &str) -> &str {
    p.rsplit('/').next().unwrap_or(p)
}

fn dirname(p: &str) -> &str {
    p.rsplit_once('/').map_or("", |(d, _)| d)
}

/// One module row.
struct Module {
    id: i64,
    ecosystem: Ecosystem,
    gradle: bool,
    path: String,
    manifest: String,
}

/// The parser's notes of one snapshot that bear on whether a file was
/// read.
#[derive(Default)]
struct Notes {
    /// Files something was dropped from.
    cut: HashSet<String>,
    /// Files with an expression the parser does not evaluate.
    computed: HashSet<String>,
}

/// What one file of a module contributes.
#[derive(Default)]
struct FileRows {
    /// Locked entries.
    locked: i64,
    /// Declared packages.
    declared: i64,
    /// Declared packages, references to a project of the same snapshot
    /// left out.
    packages: i64,
}

/// The modules of `q` that `vis` sees whose indirect packages the graph
/// does not hold in full.
pub fn unread(conn: &Connection, q: &Query<'_>, vis: &Visible) -> Result<Unread> {
    let refs: Vec<(String, String)> = match (q.refs, vis) {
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
    };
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
        let mut notes: Option<Notes> = None;
        let rows: Vec<(i64, String, String, String, String, String)> = mods
            .query_map(params![sid, eco], |r| {
                Ok((
                    r.get(0)?,
                    r.get(1)?,
                    r.get(2)?,
                    r.get(3)?,
                    r.get(4)?,
                    r.get(5)?,
                ))
            })?
            .collect::<rusqlite::Result<_>>()?;
        for (id, ecosystem, build, path, manifest, role) in rows {
            let wanted = match q.module {
                Some(m) => m == manifest || m == path || m.trim_end_matches('/') == path,
                None => q.include_nonprimary || role == "primary",
            };
            let Ok(ecosystem) = ecosystem.parse::<Ecosystem>() else {
                continue;
            };
            // A submodule pin names a repository, not a package set.
            if !wanted || ecosystem == Ecosystem::GitSubmodule {
                continue;
            }
            let m = Module {
                id,
                ecosystem,
                gradle: build == "gradle",
                path,
                manifest,
            };
            let notes = match &mut notes {
                Some(n) => n,
                None => notes.insert(read_notes(conn, sid)?),
            };
            let Some(locked) = module_unread(conn, &m, notes, facts)? else {
                continue;
            };
            out.modules += 1;
            out.locked += u64::from(locked);
            *out.by_ecosystem
                .entry(m.ecosystem.as_str().to_string())
                .or_default() += 1;
            repos.insert(repo);
        }
    }
    out.repos = repos.len() as u64;
    Ok(out)
}

fn read_notes(conn: &Connection, snapshot: i64) -> Result<Notes> {
    let mut n = Notes::default();
    let mut st = conn.prepare_cached(
        "SELECT DISTINCT path, code FROM diagnostic
          WHERE snapshot_id = ?1
            AND (code = 'unevaluated-expression'
                 OR (severity = 'warn' AND code IN ('size-cap', 'depth-cap', 'count-cap',
                                                    'parse-error', 'not-utf8', 'missing-blob')))",
    )?;
    let rows = st.query_map(params![snapshot], |r| {
        Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
    })?;
    for r in rows {
        let (path, code) = r?;
        if code == "unevaluated-expression" {
            n.computed.insert(path);
        } else {
            n.cut.insert(path);
        }
    }
    Ok(n)
}

/// `None`: every indirect package of `m` is in the graph (or it has none).
/// `Some(locked)`: not so, and whether a lockfile lists them.
fn module_unread(
    conn: &Connection,
    m: &Module,
    notes: &Notes,
    facts: bool,
) -> Result<Option<bool>> {
    let own = |p: &String| *p == m.manifest || dirname(p) == m.path;
    let unreadable = || notes.cut.iter().chain(&notes.computed).any(own);
    let any_row = || -> Result<bool> {
        Ok(conn
            .prepare_cached("SELECT 1 FROM dependency WHERE module_id = ?1")?
            .exists(params![m.id])?)
    };
    let whole = match m.ecosystem {
        // What a parent POM adds is not decided by this snapshot, so a POM
        // that declares nothing is not known to use nothing.
        Ecosystem::Maven if !m.gradle => false,
        Ecosystem::Maven => {
            if facts {
                let open = gradle_open(conn, m)?;
                if any_row()? {
                    !open && gradle_locked(conn, m, notes)?
                } else {
                    !open && !unreadable()
                }
            } else {
                false
            }
        }
        Ecosystem::Go if any_row()? => {
            facts && !notes.cut.contains(&m.manifest) && go_lists_all(conn, m)?
        }
        Ecosystem::Pypi | Ecosystem::Nuget => {
            let files = file_rows(conn, m)?;
            if files.is_empty() {
                !unreadable()
            } else if m.ecosystem == Ecosystem::Pypi {
                python_locked(m, &files, notes)
            } else {
                nuget_locked(&files, notes)
            }
        }
        Ecosystem::Npm | Ecosystem::Cargo | Ecosystem::Bazel if any_row()? => false,
        _ => !unreadable(),
    };
    if whole {
        return Ok(None);
    }
    Ok(Some(has_lockfile(conn, m, notes, facts)?))
}

/// Whether a lockfile of `m` is in the source.
fn has_lockfile(conn: &Connection, m: &Module, notes: &Notes, facts: bool) -> Result<bool> {
    // These say what they list completely or not at all; a file that does
    // not is not a lockfile the reader could search.
    if matches!(m.ecosystem, Ecosystem::Maven | Ecosystem::Go) {
        return Ok(false);
    }
    let lock = |p: &str| is_lockfile(m.ecosystem, p);
    if notes.cut.iter().any(|p| lock(p) && dirname(p) == m.path) {
        return Ok(true);
    }
    if facts {
        let row: Option<(String, String)> = conn
            .prepare_cached("SELECT inputs, reasons FROM bf_module WHERE module_id = ?1")?
            .query_row(params![m.id], |r| Ok((r.get(0)?, r.get(1)?)))
            .optional()?;
        if let Some((inputs, reasons)) = row {
            let inputs: Vec<(String, String, String, String)> =
                serde_json::from_str(&inputs).unwrap_or_default();
            let reasons: Vec<String> = serde_json::from_str(&reasons).unwrap_or_default();
            // A manifest a requirement file sits beside is covered by that
            // lockfile: what is missing is the part it does not list.
            let unparsed = reasons.iter().any(|r| r.starts_with("lock_unparsed "));
            let read = matches!(m.ecosystem, Ecosystem::Pypi | Ecosystem::Nuget);
            return Ok(unparsed || (!read && inputs.iter().any(|(_, _, p, _)| lock(p))));
        }
    }
    if matches!(m.ecosystem, Ecosystem::Pypi | Ecosystem::Nuget) {
        return Ok(false);
    }
    Ok(conn
        .prepare_cached("SELECT 1 FROM dependency WHERE module_id = ?1 AND source = 'locked'")?
        .exists(params![m.id])?)
}

/// The module's dependency rows by file. `res_via = 'parser'` rows were
/// resolved by the module's own parser, so they do not depend on what else
/// is in the graph.
fn file_rows(conn: &Connection, m: &Module) -> Result<BTreeMap<String, FileRows>> {
    let mut st = conn.prepare_cached(
        "SELECT path, SUM(source = 'locked'),
                SUM(source != 'locked'),
                SUM(source != 'locked' AND NOT (res_via = 'parser' AND constraint_raw IS NULL
                                                AND res_kind = 'internal-resolved'))
           FROM dependency WHERE module_id = ?1 GROUP BY path",
    )?;
    let rows = st
        .query_map(params![m.id], |r| {
            Ok((
                r.get(0)?,
                FileRows {
                    locked: r.get(1)?,
                    declared: r.get(2)?,
                    packages: r.get(3)?,
                },
            ))
        })?
        .collect::<rusqlite::Result<_>>()?;
    Ok(rows)
}

/// Every declaring file is locked. A `uv.lock` or `poetry.lock` counts for
/// the whole manifest, although it does not record what the build
/// requirements (`[build-system] requires`) pull in. Without one those
/// count like any other declaration: a manifest that names only them can
/// still leave its dependencies to the build (`dynamic`), which has no row.
fn python_locked(m: &Module, files: &BTreeMap<String, FileRows>, notes: &Notes) -> bool {
    let is_lock = |p: &str| matches!(basename(p), "uv.lock" | "poetry.lock");
    if notes.cut.iter().any(|p| is_lock(p) && dirname(p) == m.path) {
        return false;
    }
    let has = |p: &str| files.get(p).is_some_and(|f| f.locked > 0) && !notes.cut.contains(p);
    let manifest = |p: &str| matches!(basename(p), "pyproject.toml" | "setup.cfg" | "setup.py");
    let locked = files.keys().any(|p| is_lock(p) && has(p));
    // A manifest that could not be read, or computes its requirements, may
    // declare packages no row shows.
    let unread = notes
        .cut
        .iter()
        .chain(&notes.computed)
        .any(|p| manifest(p) && dirname(p) == m.path);
    if unread && !locked {
        return false;
    }
    files.iter().filter(|(_, f)| f.declared > 0).all(|(p, _)| {
        if manifest(p) {
            return locked;
        }
        // A compiled file lists everything; its `.in` source is covered
        // by it.
        has(p)
            || p.strip_suffix(".in")
                .is_some_and(|stem| has(&format!("{stem}.txt")))
    })
}

/// `packages.lock.json` lists every package. So does `packages.config`,
/// when no other file of the project names one.
fn nuget_locked(files: &BTreeMap<String, FileRows>, notes: &Notes) -> bool {
    let whole = |p: &str| !notes.cut.contains(p);
    let lock = files
        .iter()
        .any(|(p, f)| basename(p) == "packages.lock.json" && f.locked > 0 && whole(p));
    let config = |p: &str| basename(p) == "packages.config" && whole(p);
    lock || (files.keys().any(|p| config(p))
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
fn gradle_locked(conn: &Connection, m: &Module, notes: &Notes) -> Result<bool> {
    let lock: Option<String> = conn
        .prepare_cached(
            "SELECT cite_path FROM bf_source WHERE module_id = ?1 AND kind = 'lockfile'",
        )?
        .query_row(params![m.id], |r| r.get(0))
        .optional()?;
    let Some(lock) = lock.filter(|l| !notes.cut.contains(l)) else {
        return Ok(false);
    };
    if notes.cut.contains(&m.manifest) {
        return Ok(false);
    }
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
