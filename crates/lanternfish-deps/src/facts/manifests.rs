//! Which manifests of an answer's scope were not read, or only in part.
//!
//! A direct dependency and a publication have a row only when the file
//! that declares them was read. A file that does not parse, is not UTF-8
//! (its content or its path), is a link, is over a cap or lost an entry
//! leaves a parser note and no row, so an answer that covers it has to say
//! so, or "no row" reads as "not declared". That holds for every answer,
//! also for one that does not ask for indirect packages
//! ([`super::indirect`] covers those that do).
//!
//! A lockfile declares nothing and is not counted.
//!
//! **Computed declarations.** A file that was read can still leave its
//! dependencies to the build: `install_requires=read(...)`, a Gradle
//! notation held in a variable, a POM property nothing defines. The parser
//! notes it, or keeps a row whose name is not known, and [`computed`] finds
//! those files. So does a script that applies another one or adds a
//! dependency by code, and a file that imports one which was not read or
//! names a member that is not in the snapshot
//! ([`not_in_full`](crate::model::not_in_full)). A value that names no package (`version=read(...)`, a
//! computed version of a known package) is not one of them.
//!
//! **Computed names.** A project whose published name is an expression has no
//! publication, or one under a guess. The parser notes what is known of the
//! name, and [`unnamed`] finds the projects that may publish a package.
//!
//! **Visibility.** As in [`super::indirect`]: only snapshots the caller
//! sees are looked up, and only notes the file itself decides count.

use std::collections::hash_map::Entry;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::ops::Bound;

use anyhow::{Context, Result};
use rusqlite::{Connection, OptionalExtension, params};

use super::Role;
use super::indirect::{
    Query, ecosystem_of, home, is_folder, is_lockfile, is_module_file, read_notes, refs_of,
    uv_roots_above,
};
use crate::model::{Coordinate, Ecosystem, ModuleRole, computed_name, normalize_name, not_in_full};
use crate::parser::{basename, classify_role};
use crate::python_dotnet::{DYNAMIC_DEPENDENCIES, NO_PYTHON_NAME, NO_SETUP_CALL, is_requirements};
use crate::query::Visible;

/// The manifests that were not read in full.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct UnreadManifests {
    /// Every one, as `(repo, full ref, path)` in that order, with its
    /// ecosystem. All of them are the caller's to see.
    pub files: BTreeMap<(String, String, String), Ecosystem>,
    /// What to say of a file beside its name ([`parents`]).
    pub about: BTreeMap<(String, String, String), String>,
}

impl UnreadManifests {
    /// Files per ecosystem name.
    pub fn by_ecosystem(&self) -> BTreeMap<&'static str, u64> {
        let mut n = BTreeMap::new();
        for e in self.files.values() {
            *n.entry(e.as_str()).or_default() += 1;
        }
        n
    }
}

/// The ecosystem whose packages the file `path` can declare; `None` for a
/// lockfile and for a file no parser reads.
fn declares(path: &str) -> Option<Ecosystem> {
    if basename(path) == ".gitmodules" {
        return Some(Ecosystem::GitSubmodule);
    }
    let e = ecosystem_of(path)?;
    let lock = is_lockfile(e, path)
        || matches!(
            basename(path),
            "gradle.lockfile" | "buildscript-gradle.lockfile"
        );
    (!lock).then_some(e)
}

/// The ecosystem of a file with a note that it is not read in full: a
/// lockfile too, when it records a member that the tree does not have.
fn may_declare(path: &str) -> Option<Ecosystem> {
    declares(path).or_else(|| ecosystem_of(path))
}

/// Whether the module a caller names as `module` (a manifest path or a
/// folder) can take declarations from the file `path`: its own files, and
/// those of other folders that its build can read too.
fn bears_on(module: &str, e: Ecosystem, path: &str) -> bool {
    let at = home(e, path);
    if module == path || is_folder(module, at) {
        return true;
    }
    let named = declares(module).is_some();
    let folder = match named {
        true => home(e, module),
        false => module.trim_end_matches('/'),
    };
    let shared = !is_module_file(path);
    if folder == at {
        // Another module's manifest in the same folder is not this one's.
        return shared || !named;
    }
    let above = at.is_empty() || folder.starts_with(&format!("{at}/"));
    // A script, a catalog, a props file or a requirements file can be
    // included from any folder; one made for a test or an example is not.
    let included = shared
        && matches!(
            classify_role(path),
            ModuleRole::Primary | ModuleRole::BuildLogic
        );
    match e {
        // A parent, the root script or a workspace adds to its members.
        Ecosystem::Maven => above || included,
        Ecosystem::Cargo => above,
        Ecosystem::Nuget => included,
        Ecosystem::Pypi => included && is_requirements(path),
        _ => above && shared,
    }
}

/// Whether [`bears_on`] holds for a `path` that was not read. What it says is
/// not known then, so a pyproject.toml above the module may be the root of its
/// workspace, whose `[tool.uv.sources]` say where packages come from.
fn unread_bears_on(module: &str, e: Ecosystem, path: &str) -> bool {
    let folder = match declares(module) {
        Some(Ecosystem::Pypi) => home(e, module),
        // A module of another kind has no such root.
        Some(_) => "",
        None => module.trim_end_matches('/'),
    };
    bears_on(module, e, path) || uv_roots_above(folder).any(|root| root == path)
}

/// The manifests that `vis` sees and any of `queries` covers which were
/// not read in full.
pub fn unread(conn: &Connection, queries: &[Query<'_>], vis: &Visible) -> Result<UnreadManifests> {
    scan(
        conn,
        queries,
        vis,
        (declares, unread_bears_on),
        |sid, queries| {
            let notes = read_notes(conn, sid)?;
            // A root that was read leaves nothing to say to one above it.
            let settled = |module: &str, path: &str| {
                let folder = match declares(module) {
                    Some(_) => home(Ecosystem::Pypi, module),
                    None => module.trim_end_matches('/'),
                };
                !bears_on(module, Ecosystem::Pypi, path)
                    && !notes.uv_roots(folder).any(|root| root == path)
            };
            let all = notes.cut.all.iter().filter(|p| {
                basename(p) != "pyproject.toml"
                    || !queries
                        .iter()
                        .all(|q| q.module.is_some_and(|m| settled(m, p)))
            });
            Ok(all.cloned().collect())
        },
    )
}

/// The manifests that `vis` sees and any of `queries` covers which declare
/// a dependency that only the build can name, or may declare one in a place
/// that was not read; and those that take a package with a known name from a
/// place that is not said, which can be a repository.
pub fn computed(
    conn: &Connection,
    queries: &[Query<'_>],
    vis: &Visible,
) -> Result<UnreadManifests> {
    find_computed(conn, queries, vis, true)
}

/// [`computed`] for a question about packages by their name: a place that is
/// not said hides none.
pub fn computed_packages(
    conn: &Connection,
    queries: &[Query<'_>],
    vis: &Visible,
) -> Result<UnreadManifests> {
    find_computed(conn, queries, vis, false)
}

fn find_computed(
    conn: &Connection,
    queries: &[Query<'_>],
    vis: &Visible,
    places: bool,
) -> Result<UnreadManifests> {
    let mut notes = conn.prepare_cached(
        "SELECT DISTINCT path, message FROM diagnostic
          WHERE snapshot_id = ?1
            AND (code = 'unevaluated-expression' OR (?2 AND code = 'package-place'))",
    )?;
    // A Maven or Gradle declaration whose name is not known is a row with a
    // reason. Only the parser gives one, except for a name no repository
    // could have; a project of the same build is no package. The row can be
    // written in another file than that of its module (a convention script):
    // then the answer about the module lacks it too.
    let mut rows = conn.prepare_cached(
        "SELECT DISTINCT d.path, m.manifest_path FROM dependency d
           JOIN module m ON m.id = d.module_id
          WHERE d.snapshot_id = ?1 AND d.res_kind = 'unresolved' AND d.ecosystem = 'maven'
            AND d.source != 'locked' AND d.res_reason NOT LIKE 'malformed %'
            AND d.res_reason NOT LIKE '%matches no project in this build'",
    )?;
    scan(
        conn,
        queries,
        vis,
        (may_declare, bears_on),
        |sid, queries| {
            let mut out = BTreeSet::new();
            for r in notes.query_map(params![sid, places], |r| {
                Ok((r.get(0)?, r.get::<_, String>(1)?))
            })? {
                let (path, message) = r?;
                if hides_dependency(&message) {
                    out.insert(path);
                }
            }
            if queries
                .iter()
                .any(|q| q.ecosystem.is_none_or(|e| e == Ecosystem::Maven))
            {
                for r in rows.query_map(params![sid], |r| Ok((r.get(0)?, r.get(1)?)))? {
                    let (written, module): (String, String) = r?;
                    out.extend([written, module]);
                }
            }
            Ok(out)
        },
    )
}

/// The manifests that `vis` sees and any of `queries` covers whose project
/// has a name that only the build knows: what it publishes has no row, or
/// one under a name that is a guess. With `asked`, only those that may
/// publish one of these packages.
pub fn unnamed(
    conn: &Connection,
    queries: &[Query<'_>],
    asked: Option<&Names>,
    vis: &Visible,
) -> Result<UnreadManifests> {
    let mut notes = conn.prepare_cached(
        "SELECT DISTINCT path, message FROM diagnostic
          WHERE snapshot_id = ?1 AND code = 'unevaluated-expression'",
    )?;
    let mut modules = conn.prepare_cached(
        "SELECT manifest_path, name FROM module
          WHERE snapshot_id = ?1 AND build_system = 'gradle' AND name IS NOT NULL",
    )?;
    scan(conn, queries, vis, (declares, bears_on), |sid, _| {
        let mut out = BTreeSet::new();
        let mut groupless: HashSet<String> = HashSet::new();
        let mut named: HashSet<String> = HashSet::new();
        for r in notes.query_map(params![sid], |r| Ok((r.get(0)?, r.get::<_, String>(1)?)))? {
            crate::work::step(1);
            let (path, message): (String, _) = r?;
            let found = match (NameNote::of(&message), asked) {
                (Some(NameNote::Name(n)), Some(a)) => {
                    named.insert(path.clone());
                    declares(&path).is_some_and(|e| a.may_have(e, &n))
                }
                (Some(NameNote::NoGroup), Some(_)) => {
                    groupless.insert(path);
                    continue;
                }
                (Some(NameNote::Name(_) | NameNote::Group), None) => true,
                // Beside a computed group there is a note of another kind;
                // and a project that gives no group is listed as one that
                // publishes nothing.
                (Some(NameNote::Group), Some(_)) | (Some(NameNote::NoGroup), None) => false,
                (None, _) => false,
            };
            if found {
                out.insert(path);
            }
        }
        // The name in a note is the one its script gives.
        groupless.retain(|p| !named.contains(p));
        if let (Some(a), false) = (asked, groupless.is_empty()) {
            for r in modules.query_map(params![sid], |r| Ok((r.get(0)?, r.get(1)?)))? {
                crate::work::step(1);
                let (path, name): (String, String) = r?;
                let name = format!("{}:{name}", computed_name::ANY);
                if groupless.contains(&path) && a.may_have(Ecosystem::Maven, &name) {
                    out.insert(path);
                }
            }
        }
        Ok(out)
    })
}

/// What a parser's note says of the name a project publishes under.
#[derive(Debug, PartialEq, Eq)]
enum NameNote {
    /// The name, with [`computed_name::ANY`] for what is not known.
    Name(String),
    /// Gradle: no group is given. The module has the rest of the name.
    NoGroup,
    /// Gradle: the group is computed.
    Group,
}

impl NameNote {
    fn of(message: &str) -> Option<NameNote> {
        const ANY: &str = computed_name::ANY;
        if message == NO_PYTHON_NAME || message == NO_SETUP_CALL {
            return Some(NameNote::Name(ANY.into()));
        }
        if let Some(name) = message.strip_prefix(computed_name::PREFIX) {
            return Some(NameNote::Name(name.into()));
        }
        if let Some(rest) = message.strip_prefix("publication coordinate ") {
            let name = rest.split_once(" not determinable").map_or(ANY, |n| n.0);
            return Some(NameNote::Name(pom_name(name)));
        }
        if message.starts_with("no static group for project ") {
            return Some(NameNote::NoGroup);
        }
        if message.starts_with("group of ") {
            let guess = message
                .strip_suffix(" through a fallback group, which may be wrong")
                .and_then(|m| m.rsplit_once(':'));
            return Some(match guess {
                Some((_, artifact)) => NameNote::Name(format!("{ANY}:{artifact}")),
                None => NameNote::Group,
            });
        }
        None
    }
}

/// `group:artifact` of a POM with [`computed_name::ANY`] for a property or
/// an entity that is not expanded, and for a part that is not given (`?`).
fn pom_name(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    let mut rest = raw;
    while let Some(i) = rest.find(['$', '&', '?']) {
        out.push_str(rest.get(..i).unwrap_or_default());
        out.push_str(computed_name::ANY);
        let tail = rest.get(i..).unwrap_or_default();
        let end = match tail.as_bytes().first() {
            Some(b'$') => tail.find('}'),
            Some(b'&') => tail.find(';'),
            _ => Some(0),
        };
        // One that does not end can be anything.
        let Some(end) = end else {
            return computed_name::ANY.into();
        };
        rest = tail.get(end + 1..).unwrap_or_default();
    }
    out + rest
}

/// The packages a caller asks about, kept so that a name of which only a
/// part is known is looked up without a look at each of them.
#[derive(Debug, Clone, Default)]
pub struct Names(BTreeMap<Ecosystem, [Ends; 2]>);

/// Names, and the same names backwards.
#[derive(Debug, Clone, Default)]
struct Ends {
    names: BTreeSet<String>,
    backwards: BTreeSet<String>,
}

impl Ends {
    fn insert(&mut self, name: &str) {
        self.names.insert(name.into());
        self.backwards.insert(name.chars().rev().collect());
    }

    /// Whether one of them may be `name`. A name with an unknown part is
    /// compared by its start and by its end, each with all of them.
    fn may_have(&self, name: &str) -> bool {
        let starts = |all: &BTreeSet<String>, with: &str| {
            let mut from = all.range::<str, _>((Bound::Included(with), Bound::Unbounded));
            from.next().is_some_and(|n| n.starts_with(with))
        };
        let (Some((start, _)), Some((_, end))) = (
            name.split_once(computed_name::ANY),
            name.rsplit_once(computed_name::ANY),
        ) else {
            return self.names.contains(name);
        };
        let end: String = end.chars().rev().collect();
        starts(&self.names, start) && starts(&self.backwards, &end)
    }
}

impl<'c> FromIterator<&'c Coordinate> for Names {
    fn from_iter<I: IntoIterator<Item = &'c Coordinate>>(all: I) -> Self {
        let mut out = Names::default();
        for c in all {
            let [group, rest] = out.0.entry(c.ecosystem).or_default();
            let name = match (c.ecosystem, c.name.split_once(':')) {
                (Ecosystem::Maven, Some((g, a))) => {
                    group.insert(g);
                    a
                }
                _ => &c.name,
            };
            rest.insert(name);
        }
        out
    }
}

impl Names {
    /// Whether one of them may be `name`, of which only a part is known.
    fn may_have(&self, e: Ecosystem, name: &str) -> bool {
        let Some([group, rest]) = self.0.get(&e) else {
            return false;
        };
        if e != Ecosystem::Maven {
            return rest.may_have(&normalize_name(e, name));
        }
        match name.split_once(':') {
            Some((g, a)) => group.may_have(g.trim()) && rest.may_have(a.trim()),
            None => true,
        }
    }
}

/// The POMs that `vis` sees and any of `queries` covers whose `<parent>` is
/// in no snapshot `vis` sees: the dependencies it hands down have no row.
///
/// A parent that only a hidden snapshot publishes counts like one that is
/// nowhere: whether it is published is asked of the visible refs alone, and
/// never read from how the row resolved.
///
/// With each POM comes the coordinate of its parent as the POM writes it,
/// which the caller can read there.
///
/// Second, the POMs whose parent is in a snapshot `vis` sees and hands down
/// dependencies: these have a row for the parent only.
pub fn parents(
    conn: &Connection,
    queries: &[Query<'_>],
    vis: &Visible,
) -> Result<(UnreadManifests, UnreadManifests)> {
    // By path: the parent as it is written, and what is seen of it.
    type Found = BTreeMap<String, (String, Parent)>;
    // By snapshot, which the scan below knows by its number.
    let mut about: Vec<(i64, Found)> = Vec::new();
    // Many POMs have the same parent, and many repositories may publish it.
    let mut known: HashMap<String, Parent> = HashMap::new();
    let mut above = Parents::new(conn, vis);
    let mut rows = conn.prepare_cached(
        "SELECT DISTINCT d.path, d.name, d.raw_name, d.constraint_raw, d.line FROM dependency d
           JOIN module m ON m.id = d.module_id
          WHERE d.snapshot_id = ?1 AND d.ecosystem = 'maven' AND d.scope = 'import'
            AND m.build_system = 'maven' AND d.res_kind != 'internal-resolved'",
    )?;
    let mut found = scan(conn, queries, vis, (declares, bears_on), |sid, queries| {
        let mut out = BTreeSet::new();
        let mut written = BTreeMap::new();
        let maven = Some(Ecosystem::Maven);
        if !queries
            .iter()
            .any(|q| q.ecosystem.is_none() || q.ecosystem == maven)
        {
            return Ok(out);
        }
        let text = |r: &rusqlite::Row<'_>, i| r.get::<_, Option<String>>(i);
        for r in rows.query_map(params![sid], |r| {
            Ok((
                r.get(0)?,
                r.get::<_, String>(1)?,
                text(r, 2)?,
                text(r, 3)?,
                r.get::<_, Option<i64>>(4)?,
            ))
        })? {
            let (path, name, raw, version, line): (String, _, _, _, _) = r?;
            if !above.leaves(sid, &path, line)? {
                continue;
            }
            let seen = match known.get(&name) {
                Some(k) => *k,
                None => {
                    let seen = above.of(&name)?;
                    known.insert(name.clone(), seen);
                    seen
                }
            };
            if seen != Parent::Plain {
                let mut parent = raw.unwrap_or(name);
                if let Some(v) = version {
                    parent.push(':');
                    parent.push_str(&v);
                }
                written.insert(path.clone(), (parent, seen));
                out.insert(path);
            }
        }
        about.push((sid, written));
        Ok(out)
    })?;
    let mut inherited = UnreadManifests::default();
    let mut snapshot =
        conn.prepare_cached("SELECT repo_id, ref_name FROM snapshot WHERE id = ?1")?;
    for (sid, paths) in about {
        if paths.is_empty() {
            continue;
        }
        let (repo, rf): (String, String) =
            snapshot.query_row(params![sid], |r| Ok((r.get(0)?, r.get(1)?)))?;
        for (path, (parent, seen)) in paths {
            let key = (repo.clone(), rf.clone(), path);
            let Some(e) = found.files.get(&key).copied() else {
                continue;
            };
            if seen == Parent::Hands {
                found.files.remove(&key);
                inherited.files.insert(key.clone(), e);
                inherited.about.insert(key, parent);
            } else {
                found.about.insert(key, parent);
            }
        }
    }
    Ok((found, inherited))
}

/// What a caller can see of the parent of a POM.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Parent {
    /// No snapshot the caller sees publishes it, or one above it.
    Unseen,
    /// It declares dependencies, or one above it does. So may one with an
    /// entity that is not expanded.
    Hands,
    /// Neither.
    Plain,
}

/// Most parents that are followed from one POM. A chain that is longer
/// counts as one that hands down dependencies.
const MAX_PARENTS: usize = 64;

/// What the parsers noted on the POMs of one snapshot.
#[derive(Default)]
struct PomNotes {
    /// The path and line of each `<parent>` that leaves the snapshot. Its own
    /// children repeat the note, at a line of their own file that is no such
    /// row.
    external: HashSet<(String, i64)>,
    /// Those with an entity that may stand for a declaration.
    entity: HashSet<String>,
}

/// One POM above another.
struct Pom {
    /// It declares a dependency, or may.
    hands: bool,
    /// Its parent, when that is in the same snapshot.
    modules: Vec<i64>,
    /// The name of its parent, when it is not.
    names: Vec<String>,
}

/// The parents that one question comes across. What the graph has on one, and
/// the notes of one snapshot, are read once, however many POMs are below: a
/// step costs the rows of that parent and no others.
struct Parents<'q> {
    conn: &'q Connection,
    vis: &'q Visible,
    notes: HashMap<i64, PomNotes>,
    poms: HashMap<i64, Pom>,
    /// The modules that publish a name in a snapshot `vis` sees.
    publishers: HashMap<String, Vec<i64>>,
}

impl<'q> Parents<'q> {
    fn new(conn: &'q Connection, vis: &'q Visible) -> Self {
        Parents {
            conn,
            vis,
            notes: HashMap::new(),
            poms: HashMap::new(),
            publishers: HashMap::new(),
        }
    }

    fn notes(&mut self, snapshot: i64) -> Result<&PomNotes> {
        Ok(match self.notes.entry(snapshot) {
            Entry::Occupied(e) => e.into_mut(),
            Entry::Vacant(e) => {
                let mut notes = PomNotes::default();
                let mut st = self.conn.prepare_cached(
                    "SELECT path, line, code = 'external-parent' FROM diagnostic
                      WHERE snapshot_id = ?1 AND (code = 'external-parent' OR message = ?2)",
                )?;
                let mut rows = st.query(params![snapshot, not_in_full::ENTITY])?;
                while let Some(r) = rows.next()? {
                    crate::work::step(1);
                    match (r.get(2)?, r.get(1)?) {
                        (true, Some(line)) => {
                            notes.external.insert((r.get(0)?, line));
                        }
                        (true, None) => {}
                        (false, _) => {
                            notes.entity.insert(r.get(0)?);
                        }
                    }
                }
                e.insert(notes)
            }
        })
    }

    /// Whether the `<parent>` at `line` of `path` is not in its snapshot.
    fn leaves(&mut self, snapshot: i64, path: &str, line: Option<i64>) -> Result<bool> {
        let Some(line) = line else { return Ok(false) };
        let at = (path.to_string(), line);
        Ok(self.notes(snapshot)?.external.contains(&at))
    }

    fn pom(&mut self, module: i64) -> Result<&Pom> {
        if !self.poms.contains_key(&module) {
            crate::work::step(1);
            let conn = self.conn;
            let (snapshot, manifest): (i64, String) = conn
                .prepare_cached("SELECT snapshot_id, manifest_path FROM module WHERE id = ?1")?
                .query_row(params![module], |r| Ok((r.get(0)?, r.get(1)?)))?;
            let declares: bool = conn
                .prepare_cached(
                    "SELECT EXISTS (SELECT 1 FROM dependency
                                     WHERE module_id = ?1
                                       AND scope NOT IN ('import', 'build-plugin')
                                       AND source != 'locked')",
                )?
                .query_row(params![module], |r| r.get(0))?;
            let mut pom = Pom {
                hands: declares || self.notes(snapshot)?.entity.contains(&manifest),
                modules: Vec::new(),
                names: Vec::new(),
            };
            let mut st = conn.prepare_cached(
                "SELECT res_kind = 'internal-resolved', res_module_id, name, path, line
                   FROM dependency WHERE module_id = ?1 AND scope = 'import'",
            )?;
            let mut rows = st.query(params![module])?;
            while let Some(r) = rows.next()? {
                crate::work::step(1);
                let internal: bool = r.get(0)?;
                if !internal && !self.leaves(snapshot, &r.get::<_, String>(3)?, r.get(4)?)? {
                    continue;
                }
                match r.get(1)? {
                    Some(m) if internal => pom.modules.push(m),
                    _ => pom.names.push(r.get(2)?),
                }
            }
            self.poms.insert(module, pom);
        }
        self.poms.get(&module).context("a POM that was just read")
    }

    /// The modules that publish `name`, of those the caller sees.
    fn publishers(&mut self, name: &str) -> Result<&[i64]> {
        if !self.publishers.contains_key(name) {
            let mut st = self.conn.prepare_cached(
                "SELECT s.repo_id, s.ref_name, p.module_id FROM publication p
                   JOIN snapshot s ON s.id = p.snapshot_id
                  WHERE p.ecosystem = 'maven' AND p.name = ?1",
            )?;
            let mut seen = Vec::new();
            let mut rows = st.query(params![name])?;
            while let Some(r) = rows.next()? {
                crate::work::step(1);
                let (repo, rf): (String, String) = (r.get(0)?, r.get(1)?);
                if self.vis.sees_ref(&repo, &rf) {
                    seen.push(r.get(2)?);
                }
            }
            self.publishers.insert(name.to_string(), seen);
        }
        Ok(self.publishers.get(name).map_or(&[], Vec::as_slice))
    }

    /// Follow the parent `name`, and those above it, over the snapshots that
    /// the caller sees: at most [`MAX_PARENTS`], none of them read again.
    fn of(&mut self, name: &str) -> Result<Parent> {
        let mut names = vec![name.to_string()];
        let mut modules: Vec<i64> = Vec::new();
        let mut done: (HashSet<String>, HashSet<i64>) = Default::default();
        loop {
            if done.0.len() + done.1.len() > MAX_PARENTS {
                return Ok(Parent::Hands);
            }
            if let Some(m) = modules.pop() {
                if !done.1.insert(m) {
                    continue;
                }
                let pom = self.pom(m)?;
                if pom.hands {
                    return Ok(Parent::Hands);
                }
                modules.extend(&pom.modules);
                names.extend(pom.names.iter().cloned());
                continue;
            }
            let Some(name) = names.pop() else {
                return Ok(Parent::Plain);
            };
            if done.0.contains(&name) {
                continue;
            }
            let from = self.publishers(&name)?;
            if from.is_empty() {
                return Ok(Parent::Unseen);
            }
            // One more than are followed.
            let room = (MAX_PARENTS + 1).saturating_sub(modules.len());
            modules.extend(from.iter().take(room));
            done.0.insert(name);
        }
    }
}

/// The files of `(repo, ref_name)` with a declaration that has a row and no
/// build fact, of the modules `q` covers and, with one, of `coordinate`.
///
/// Left out: a project of the same repository, a row without a usable name
/// ([`computed`] has it) and, unless `coordinate` is that package, what is
/// no part of a module's classpath: the parent and the imported BOMs of a
/// POM, and the marker of a Gradle plugin.
///
/// Only facts that the snapshot's own files declare are looked at. Another
/// fact for the same package can come from a publisher the caller does not
/// see.
pub fn without_fact(
    conn: &Connection,
    (repo, ref_name): (&str, &str),
    q: &Query<'_>,
    coordinate: Option<&Coordinate>,
    vis: &Visible,
) -> Result<UnreadManifests> {
    let mut out = UnreadManifests::default();
    if !vis.sees_ref(repo, ref_name) || !super::store::has_build_facts(conn) {
        return Ok(out);
    }
    let mut st = conn.prepare_cached(
        "SELECT DISTINCT d.path, d.ecosystem, m.manifest_path, m.path, m.role FROM dependency d
           JOIN module m ON m.id = d.module_id
           JOIN snapshot s ON s.id = d.snapshot_id
          WHERE s.repo_id = ?1 AND s.ref_name = ?2
            AND (?3 IS NULL OR d.ecosystem = ?3) AND (?4 IS NULL OR d.name = ?4)
            AND d.ecosystem != 'git-submodule' AND d.source NOT IN ('locked', 'indirect')
            AND d.res_kind NOT IN ('internal-resolved', 'unresolved')
            AND (?4 IS NOT NULL
                 OR NOT (d.ecosystem = 'maven'
                         AND ((d.scope = 'import' AND m.build_system = 'maven')
                              OR d.name LIKE '%.gradle.plugin')))
            AND NOT EXISTS (SELECT 1 FROM bf_fact f
                             WHERE f.module_id = d.module_id AND f.ecosystem = d.ecosystem
                               AND f.name = d.name AND f.role = ?5
                               AND f.decl_repo = ?1 AND f.decl_ref = ?2)",
    )?;
    let args = params![
        repo,
        ref_name,
        q.ecosystem.map(Ecosystem::as_str),
        coordinate.map(|c| c.name.as_str()),
        Role::Direct.as_str(),
    ];
    let rows = st.query_map(args, |r| {
        Ok((
            r.get::<_, String>(0)?,
            r.get::<_, String>(1)?,
            r.get::<_, String>(2)?,
            r.get::<_, String>(3)?,
            r.get::<_, String>(4)?,
        ))
    })?;
    for r in rows {
        let (path, eco, manifest, folder, role) = r?;
        let wanted = match q.module {
            Some(w) => w == manifest || is_folder(w, &folder),
            None => q.include_nonprimary || role == "primary",
        };
        if let (true, Ok(e)) = (wanted, eco.parse()) {
            out.files
                .insert((repo.to_string(), ref_name.to_string(), path), e);
        }
    }
    Ok(out)
}

/// The MSBuild properties that lead to the toolset's own files. Any other
/// `$(MSBuild...)`, such as `$(MSBuildThisFileDirectory)`, can lead to a file
/// of the project.
pub(crate) const TOOLSET: [&str; 5] = [
    "$(msbuildtoolspath",
    "$(msbuildbinpath",
    "$(msbuildextensionspath",
    "$(vstoolspath",
    "$(vctargetspath",
];

/// Whether a parser's note on an expression it does not evaluate says that
/// a dependency may have no row. The others are about a name, a version or
/// a publication, or about a dependency that has its row.
pub(crate) fn hides_dependency(message: &str) -> bool {
    const STARTS: [&str; 9] = [
        // Python: setup.py, setup.cfg, pyproject.toml, requirements files.
        "setup(extras_require=...) ",
        "setup(tests_require=...) ",
        "setup(setup_requires=...) ",
        "setup(**...) ",
        "setup.py has no setup(...) call",
        "install_requires ",
        "included requirements file ",
        "include \"",
        "URL requirement with no #egg= name",
    ];
    const WHOLE: [&str; 3] = [
        "non-string requirement entry",
        DYNAMIC_DEPENDENCIES,
        "requirements loaded from a file: directive are not followed",
    ];
    if message.starts_with(not_in_full::PREFIX) {
        return true;
    }
    // go.work: a member that is not in the snapshot.
    if message.starts_with("use ") {
        return true;
    }
    if WHOLE.contains(&message) || STARTS.iter().any(|s| message.starts_with(s)) {
        return true;
    }
    // MSBuild: a computed package id, and an import that was not followed.
    // The toolset's own files, which every older project imports, declare
    // no package.
    let m = message.strip_prefix("conditional ").unwrap_or(message);
    if let Some(p) = m.strip_prefix("import \"") {
        let p = p.to_ascii_lowercase();
        return !TOOLSET.iter().any(|t| p.starts_with(t));
    }
    m.starts_with("imported file ") || m.starts_with("package id ")
}

/// The ecosystem that a file counts for, by its path.
type OfPath = fn(&str) -> Option<Ecosystem>;

/// Whether a file counts for a module: see [`bears_on`].
type Bears = fn(&str, Ecosystem, &str) -> bool;

/// The manifests that `vis` sees and any of `queries` covers, of the paths
/// `find` gives for a snapshot (and the queries that cover it): `ecosystem` is
/// that of a path, and `bears` whether it counts for a module.
fn scan(
    conn: &Connection,
    queries: &[Query<'_>],
    vis: &Visible,
    (ecosystem, bears): (OfPath, Bears),
    mut find: impl FnMut(i64, &[&Query<'_>]) -> Result<BTreeSet<String>>,
) -> Result<UnreadManifests> {
    let mut refs: BTreeMap<(String, String), Vec<&Query<'_>>> = BTreeMap::new();
    for q in queries {
        for r in refs_of(conn, q, vis)? {
            refs.entry(r).or_default().push(q);
        }
    }
    let mut out = UnreadManifests::default();
    let mut snap =
        conn.prepare_cached("SELECT id FROM snapshot WHERE repo_id = ?1 AND ref_name = ?2")?;
    for ((repo, name), queries) in &refs {
        let Some(sid) = snap
            .query_row(params![repo, name], |r| r.get::<_, i64>(0))
            .optional()?
        else {
            continue;
        };
        for p in &find(sid, queries)? {
            let Some(e) = ecosystem(p) else { continue };
            let wanted = queries.iter().any(|q| {
                q.ecosystem.is_none_or(|x| x == e)
                    && match q.module {
                        Some(m) => bears(m, e, p),
                        None => q.include_nonprimary || classify_role(p) == ModuleRole::Primary,
                    }
            });
            if wanted {
                out.files.insert((repo.clone(), name.clone(), p.clone()), e);
            }
        }
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::super::tests::{Spec, graph};
    use super::*;
    use crate::work::steps_of;

    #[test]
    fn a_lockfile_declares_nothing() {
        for p in [
            "package-lock.json",
            "a/yarn.lock",
            "Cargo.lock",
            "uv.lock",
            "gradle.lockfile",
            "buildscript-gradle.lockfile",
            "packages.lock.json",
            "README.md",
        ] {
            assert_eq!(declares(p), None, "{p}");
        }
        for (p, e) in [
            ("package.json", Ecosystem::Npm),
            ("packages.config", Ecosystem::Nuget),
            ("requirements.txt", Ecosystem::Pypi),
            ("gradle/libs.versions.toml", Ecosystem::Maven),
            (".gitmodules", Ecosystem::GitSubmodule),
        ] {
            assert_eq!(declares(p), Some(e), "{p}");
        }
    }

    /// The notes of the parsers themselves, so a reworded one is noticed.
    #[test]
    fn a_computed_declaration_is_told_from_a_computed_value() {
        let hides = |path: &str, text: &str| -> bool {
            let file = crate::parser::SourceFile {
                path: path.into(),
                blob_oid: "a".repeat(40),
                bytes: text.as_bytes().to_vec(),
                kind: crate::parser::FileKind::Manifest,
            };
            let snapshot = crate::model::SnapshotId {
                repo_id: "h/r".into(),
                ref_name: "refs/heads/main".into(),
                commit: "c".repeat(40),
            };
            let input = crate::parser::ParseInput {
                snapshot: &snapshot,
                files: &[file],
                unread: &[],
                gitlinks: &[],
                symlinks: &[],
                superproject_url: "",
                limits: &crate::parser::Limits::DEFAULT,
            };
            crate::default_parsers()
                .iter()
                .filter(|p| !p.detect(&[path]).is_empty())
                .flat_map(|p| p.parse(&input).diagnostics)
                .any(|d| hides_dependency(&d.message))
        };
        let setup = |args: &str| format!("from setuptools import setup\nsetup({args})\n");
        let csproj = |body: &str| format!("<Project>{body}</Project>");
        for (path, text, want) in [
            (
                "setup.py",
                setup("name='a', install_requires=read('r')"),
                true,
            ),
            (
                "setup.py",
                setup("name='a', install_requires=['x', Y]"),
                true,
            ),
            (
                "setup.py",
                setup("name='a', install_requires=['x'] + Y"),
                true,
            ),
            ("setup.py", setup("name='a', extras_require=EXTRAS"), true),
            ("setup.py", setup("name='a', **kw"), true),
            ("setup.py", setup("name='a', tests_require=T"), true),
            ("setup.py", setup("name='a', setup_requires=S"), true),
            ("setup.py", "main()\n".into(), true),
            ("setup.py", setup("name='a', version=read('v')"), false),
            (
                "setup.py",
                setup("name=NAME, install_requires=['x']"),
                false,
            ),
            (
                "setup.py",
                setup("name='a', extras_require={}, tests_require=[]"),
                false,
            ),
            (
                "setup.cfg",
                "[options]\ninstall_requires = file: deps.txt\n".into(),
                true,
            ),
            (
                "setup.cfg",
                "[metadata]\nversion = attr: a.v\n".into(),
                false,
            ),
            (
                "pyproject.toml",
                "[project]\nname = 'a'\ndynamic = ['dependencies']\n".into(),
                true,
            ),
            (
                "pyproject.toml",
                "[project]\nname = 'a'\ndynamic = ['version']\n".into(),
                false,
            ),
            (
                "pyproject.toml",
                "[project]\nname = 'a'\ndependencies = ['x', 5]\n".into(),
                true,
            ),
            (
                "requirements.txt",
                "-e git+https://h.invalid/x.git\n".into(),
                true,
            ),
            ("requirements.txt", "-r common.txt\n".into(), true),
            ("requirements.txt", "-r ../common.txt\n".into(), true),
            (
                "requirements.txt",
                "-c common.txt\n-c ../pins.txt\nx==1\n".into(),
                false,
            ),
            (
                "requirements.txt",
                "x @ https://h.invalid/x.tar.gz\n".into(),
                false,
            ),
            (
                "a.csproj",
                csproj("<ItemGroup><PackageReference Include=\"$(X)\" Version=\"1\"/></ItemGroup>"),
                true,
            ),
            (
                "a.csproj",
                csproj("<ItemGroup><PackageReference Include=\"X\" Version=\"$(V)\"/></ItemGroup>"),
                false,
            ),
            (
                "a.csproj",
                csproj("<Import Project=\"$(Root)/deps.props\"/>"),
                true,
            ),
            (
                "a.csproj",
                csproj(
                    "<Import Project=\"$(MSBuildThisFileDirectory)eng/$(Configuration).props\"/>",
                ),
                true,
            ),
            (
                "a.csproj",
                csproj("<Import Project=\"$(MSBUILDTOOLSPATH)/Microsoft.CSharp.targets\"/>"),
                false,
            ),
            (
                "a.csproj",
                csproj("<Import Project=\"$(Root)/deps.props\" Condition=\"'$(Y)' == '1'\"/>"),
                true,
            ),
            ("go.work", "go 1.21\nuse ./gone\n".into(), true),
            ("build.gradle", "apply from: 'gone.gradle'\n".into(), true),
            (
                "build.gradle",
                "dependencies {\n    implementation 'g:a:1'\n}\n".into(),
                false,
            ),
            (
                "a.csproj",
                csproj("<Import Project=\"eng/deps.proj\"/>"),
                true,
            ),
            (
                "a.csproj",
                csproj("<Import Project=\"$(MSBuildToolsPath)\\Microsoft.CSharp.targets\"/>"),
                false,
            ),
        ] {
            assert_eq!(hides(path, &text), want, "{path}: {text}");
        }
    }

    /// The notes of the parsers themselves, as above.
    #[test]
    fn a_note_on_a_name_keeps_what_is_known_of_it() {
        let of = |files: &[(&str, &str)]| -> Vec<NameNote> {
            let files: Vec<_> = files
                .iter()
                .map(|(path, text)| crate::parser::SourceFile {
                    path: (*path).into(),
                    blob_oid: "a".repeat(40),
                    bytes: text.as_bytes().to_vec(),
                    kind: crate::parser::FileKind::Manifest,
                })
                .collect();
            let snapshot = crate::model::SnapshotId {
                repo_id: "h/r".into(),
                ref_name: "refs/heads/main".into(),
                commit: "c".repeat(40),
            };
            let input = crate::parser::ParseInput {
                snapshot: &snapshot,
                files: &files,
                unread: &[],
                gitlinks: &[],
                symlinks: &[],
                superproject_url: "",
                limits: &crate::parser::Limits::DEFAULT,
            };
            let paths: Vec<&str> = files.iter().map(|f| f.path.as_str()).collect();
            crate::default_parsers()
                .iter()
                .filter(|p| !p.detect(&paths).is_empty())
                .flat_map(|p| p.parse(&input).diagnostics)
                .filter_map(|d| NameNote::of(&d.message))
                .collect()
        };
        let name = |n: &str| NameNote::Name(n.into());
        let net = |props: &str| {
            let text = format!("<Project><PropertyGroup>{props}</PropertyGroup></Project>");
            of(&[("App.csproj", text.as_str())])
        };
        let long = "x".repeat(600);
        for (props, want) in [
            ("<PackageId>A.$(X).B</PackageId>", vec![name("A.*.B")]),
            ("<PackageId>$(X)-$(Y)</PackageId>", vec![name("*")]),
            ("<PackageId>$(X</PackageId>", vec![name("*")]),
            (
                &format!("<PackageId>{long}$(X)</PackageId>"),
                vec![name("*")],
            ),
            ("<X>a</X><PackageId>$(X)</PackageId>", vec![]),
            ("<AssemblyName>$(X)</AssemblyName>", vec![name("*")]),
            (
                "<AssemblyName>$(X)</AssemblyName><PackageId>a</PackageId>",
                vec![],
            ),
            ("<Version>$(X)</Version>", vec![]),
            // Neither is a package.
            (
                "<PackageId>$(X)</PackageId><IsPackable>false</IsPackable>",
                vec![],
            ),
            (
                "<PackageId>$(X)</PackageId><OutputType>Exe</OutputType>",
                vec![],
            ),
        ] {
            assert_eq!(net(props), want, "{props}");
        }
        let text =
            "<Project><PropertyGroup><AssemblyName>$(X)</AssemblyName></PropertyGroup></Project>";
        assert_eq!(of(&[("App.Tests.csproj", text)]), []);
        assert_eq!(of(&[("samples/App.csproj", text)]), []);

        let pom = |g: &str, a: &str| {
            let text = format!(
                "<project>{g}<artifactId>{a}</artifactId><version>${{v}}</version></project>"
            );
            of(&[("pom.xml", text.as_str())])
        };
        let g = "<groupId>g.${x:y}.h</groupId>";
        assert_eq!(pom(g, "a"), [name("g.*.h:a")]);
        assert_eq!(pom("", "a${b}"), [name("*:a*")]);
        assert_eq!(pom("<groupId>&g;</groupId>", "a"), [name("*:a")]);
        assert_eq!(pom("<groupId>${g</groupId>", "a"), [name("*")]);
        assert_eq!(pom("<groupId>g</groupId>", "a"), []);

        let gradle = |script: &str| {
            let settings = ("settings.gradle", "rootProject.name = 'app'\n");
            of(&[settings, ("build.gradle", script)])
        };
        assert_eq!(gradle("group = 'g'\n"), []);
        assert_eq!(gradle("plugins { id 'java' }\n"), [NameNote::NoGroup]);
        assert_eq!(
            gradle("group = named()\n"),
            [NameNote::Group, NameNote::NoGroup]
        );
        assert_eq!(
            gradle("group = 'g'\narchivesBaseName = named()\n"),
            [name("g:*")]
        );
        assert_eq!(
            gradle("archivesBaseName = 'a'\n"),
            [name("*:a"), NameNote::NoGroup]
        );
        let fallback = of(&[
            ("settings.gradle", "include 'svc'\n"),
            ("build.gradle", "group = 'g'\n"),
            ("svc/build.gradle", "group = named()\n"),
        ]);
        assert_eq!(fallback, [name("*:svc")]);

        assert_eq!(
            of(&[("setup.py", "from setuptools import setup\nsetup(name=N)\n")]),
            [name("*")]
        );
        assert_eq!(of(&[("setup.py", "main()\n")]), [name("*")]);
    }

    #[test]
    fn a_name_is_compared_by_what_is_known_of_it() {
        let c = Coordinate::new;
        let asked = [
            c(Ecosystem::Maven, "org.ex:left-api"),
            c(Ecosystem::Maven, "org.up:right"),
            c(Ecosystem::Nuget, "Org.Left"),
        ];
        let names: Names = asked.iter().collect();
        for (e, name, want) in [
            (Ecosystem::Maven, "*", true),
            (Ecosystem::Maven, "*:*", true),
            (Ecosystem::Maven, "org.ex:*", true),
            (Ecosystem::Maven, "org.*:left-*", true),
            (Ecosystem::Maven, "org.ex:left", false),
            (Ecosystem::Maven, "*:left", false),
            (Ecosystem::Maven, "*:*-api", true),
            (Ecosystem::Maven, "*:*-spi", false),
            (Ecosystem::Maven, "*:api-*", false),
            (Ecosystem::Maven, "com.*:right", false),
            (Ecosystem::Maven, "org.up:right", true),
            (Ecosystem::Nuget, "ORG.*", true),
            (Ecosystem::Nuget, "org.left", true),
            (Ecosystem::Nuget, "*.right", false),
            (Ecosystem::Pypi, "*", false),
        ] {
            assert_eq!(names.may_have(e, name), want, "{e:?} {name}");
        }
        assert!(!Names::default().may_have(Ecosystem::Maven, "*"));
    }

    #[test]
    fn a_named_module_is_told_of_its_own_files_and_those_above() {
        use Ecosystem::*;
        for (module, e, path, want) in [
            ("svc", Npm, "svc/package.json", true),
            ("svc/", Npm, "svc/package.json", true),
            ("svc/package.json", Npm, "svc/package.json", true),
            ("svc/package.json", Npm, "package.json", false),
            ("svc/package.json", Npm, "pnpm-workspace.yaml", true),
            ("svc/package.json", Npm, "other/package.json", false),
            ("svc/pom.xml", Maven, "pom.xml", true),
            ("svc/build.gradle", Maven, "gradle/libs.versions.toml", true),
            ("svc/pom.xml", Maven, ".mvn/maven.config", true),
            ("svc/pom.xml", Maven, "svc/.mvn/maven.config", true),
            ("svc/pom.xml", Maven, "svc2/pom.xml", false),
            ("svc/Cargo.toml", Cargo, "Cargo.toml", true),
            ("src/App.csproj", Nuget, "Directory.Build.props", true),
            ("src/App.csproj", Nuget, "src/Other.csproj", false),
            ("src/App.csproj", Nuget, "src/packages.config", true),
            ("src", Nuget, "src/Other.csproj", true),
            ("svc/go.mod", Go, "go.work", true),
            ("src/App.csproj", Nuget, "eng/Versions.props", true),
            ("src/App.csproj", Nuget, "tests/bad/Versions.props", false),
            ("svc/pyproject.toml", Pypi, "requirements.txt", true),
            ("svc/pyproject.toml", Pypi, "pyproject.toml", false),
            ("pyproject.toml", Pypi, "requirements.txt", true),
            // Too much: another module's own file, whatever the folder.
            ("svc/package.json", Npm, "other/pnpm-workspace.yaml", false),
            ("svc/package.json", Npm, "svc/a/pnpm-workspace.yaml", false),
            ("svc2/package.json", Npm, "svc/pnpm-workspace.yaml", false),
            ("svc", Npm, "package.json", false),
            ("svc", Npm, "svc2/package.json", false),
            ("pom.xml", Maven, "svc/pom.xml", false),
            ("a/build.gradle", Maven, "b/build.gradle", false),
            ("a/build.gradle", Maven, "test/x/deps.gradle", false),
            ("a/build.gradle", Maven, "examples/x/deps.gradle", false),
            ("a/build.gradle", Maven, "a/build.gradle.kts", false),
            ("Cargo.toml", Cargo, "svc/Cargo.toml", false),
            ("a/Cargo.toml", Cargo, "b/Cargo.toml", false),
            ("a/go.mod", Go, "go.mod", false),
            ("a/go.mod", Go, "b/go.work", false),
            ("src/App.csproj", Nuget, "App.csproj", false),
            ("src/App.csproj", Nuget, "examples/Shared.props", false),
            ("svc/pyproject.toml", Pypi, "setup.py", false),
            ("svc/pyproject.toml", Pypi, "other/setup.cfg", false),
            ("svc/pyproject.toml", Pypi, "tests/requirements.txt", false),
            // Too little: what the build of the module can read.
            ("svc/pom.xml", Maven, "svc/pom.xml", true),
            ("a/b/pom.xml", Maven, "a/pom.xml", true),
            ("a/build.gradle", Maven, "gradle/deps.gradle", true),
            ("a/build.gradle", Maven, "buildSrc/build.gradle", false),
            (
                "a/build.gradle",
                Maven,
                "buildSrc/src/main/groovy/c.gradle",
                true,
            ),
            ("a/b/Cargo.toml", Cargo, "a/Cargo.toml", true),
            ("a/b/go.mod", Go, "a/go.work", true),
            ("a/b", Npm, "a/b/package.json", true),
            ("a/b/package.json", Npm, "a/pnpm-workspace.yaml", true),
            ("svc/pyproject.toml", Pypi, "svc/setup.cfg", true),
            ("svc/pyproject.toml", Pypi, "svc/requirements/dev.txt", true),
            ("svc/pyproject.toml", Pypi, "libs/requirements.txt", true),
        ] {
            assert_eq!(bears_on(module, e, path), want, "{module} {path}");
        }
    }

    /// What is not known of the options of a Maven build is said in the
    /// answers about it, and in those about no other repository.
    #[test]
    fn a_note_on_the_options_of_maven_is_in_the_answer() {
        let app =
            "<project><groupId>g</groupId><artifactId>a</artifactId><version>1</version></project>";
        let files = |config| vec![("pom.xml", app), (".mvn/maven.config", config)];
        let conn = graph(&[
            ("h/a", "refs/heads/main", files("-T4")),
            ("h/hidden", "refs/heads/main", files("-fx.xml")),
        ]);
        let paths = |sees: &[&str], insert: bool| -> Vec<(String, String)> {
            let main = |r: &&str| ((*r).to_string(), "refs/heads/main".to_string());
            let vis = Visible::Refs(sees.iter().map(main).collect());
            let q = [Query::default()];
            let found = match insert {
                true => unread(&conn, &q, &vis),
                false => computed(&conn, &q, &vis),
            };
            let files = found.unwrap().files.into_keys();
            files.map(|(repo, _, path)| (repo, path)).collect()
        };
        let options = |repo: &str| vec![(repo.to_string(), ".mvn/maven.config".to_string())];
        assert_eq!(paths(&["h/hidden"], false), options("h/hidden"));
        assert!(paths(&["h/a"], false).is_empty());
        // One that is a link is not read.
        conn.execute(
            "INSERT INTO diagnostic(snapshot_id, path, blob_oid, severity, code, message)
             SELECT id, '.mvn/maven.config', 'b', 'warn', 'symlink', 'a symbolic link; not followed'
               FROM snapshot WHERE repo_id = 'h/hidden'",
            [],
        )
        .unwrap();
        assert_eq!(paths(&["h/hidden", "h/a"], true), options("h/hidden"));
        assert!(paths(&["h/a"], true).is_empty());
    }

    /// The parent of a POM as a caller sees it, with the parent in another
    /// repository.
    #[test]
    fn a_parent_with_an_entity_may_hand_down_a_dependency() {
        let kind = |body: &str| {
            let parent = format!(
                "<project><groupId>g</groupId><artifactId>p</artifactId><version>1</version>{body}</project>"
            );
            let child = "<project><parent><groupId>g</groupId><artifactId>p</artifactId><version>1</version></parent><artifactId>c</artifactId></project>";
            let main = "refs/heads/main";
            let conn = graph(&[
                ("h/child", main, vec![("pom.xml", child)]),
                ("h/parent", main, vec![("pom.xml", parent.as_str())]),
            ]);
            let q = Query::default();
            let (unseen, inherited) = parents(&conn, &[q], &Visible::All).unwrap();
            (unseen.files.len(), inherited.files.len())
        };
        assert_eq!(kind(""), (0, 0));
        assert_eq!(kind("<modules><module>gone</module></modules>"), (0, 0));
        assert_eq!(kind("<description>&x;</description>"), (0, 0));
        assert_eq!(kind("<dependencies>&x;</dependencies>"), (0, 1));
    }

    /// `name`, with a parent that is no file of its own snapshot.
    fn pom(name: &str, parent: Option<&str>) -> String {
        let id = |n: &str| {
            format!("<groupId>g</groupId><artifactId>{n}</artifactId><version>1</version>")
        };
        let own = match parent {
            Some(p) => format!(
                "<parent>{}<relativePath/></parent><artifactId>{name}</artifactId>",
                id(p)
            ),
            None => id(name),
        };
        format!("<project>{own}<packaging>pom</packaging></project>")
    }

    /// The POMs with a parent that is not seen, and those with one that hands
    /// something down, by name.
    fn found(conn: &Connection, vis: &Visible) -> (Vec<String>, Vec<String>) {
        let (unseen, inherited) = parents(conn, &[Query::default()], vis).unwrap();
        let of = |u: UnreadManifests| {
            let name = |(repo, rf, path)| format!("{repo}@{rf}:{path}");
            u.files.into_keys().map(name).collect()
        };
        (of(unseen), of(inherited))
    }

    /// The graph is read for each parent once per question, whoever is below
    /// it: the work grows with the POMs, not with the POMs times the length
    /// of their chains.
    #[test]
    fn a_question_reads_each_parent_once() {
        /// `(name, parent)` of `n` POMs; the last kind is half of each.
        fn layout(kind: &str, n: usize) -> Vec<(String, Option<String>)> {
            let chain = |i: usize| {
                let up = (i % 60 + 1 < 60 && i + 1 < n).then(|| format!("m{}", i + 1));
                (format!("m{i}"), up)
            };
            let star = |i: usize| (format!("m{i}"), (i + 1 < n).then(|| format!("m{}", n - 1)));
            match kind {
                "chains" => (0..n).map(chain).collect(),
                "star" => (0..n).map(star).collect(),
                _ => (0..n / 2).map(chain).chain((n / 2..n).map(star)).collect(),
            }
        }
        for kind in ["chains", "star", "mix"] {
            let steps = |n: usize| {
                let poms: Vec<(String, String)> = layout(kind, n)
                    .iter()
                    .map(|(name, up)| (format!("{name}/pom.xml"), pom(name, up.as_deref())))
                    .collect();
                let of = |repo: usize| {
                    let mine = poms.iter().skip(repo).step_by(2);
                    mine.map(|(p, t)| (p.as_str(), t.as_str())).collect()
                };
                let main = "refs/heads/main";
                let conn = graph(&[("h/a", main, of(0)), ("h/b", main, of(1))]);
                steps_of(|| {
                    parents(&conn, &[Query::default()], &Visible::All).unwrap();
                })
            };
            let (few, many) = (steps(120), steps(480));
            assert!(many <= 480 * 6, "{kind}: {many} steps for 480 POMs");
            assert!(many <= few * 5, "{kind}: {few} steps, then {many}");
        }
    }

    /// Each parent elsewhere counts twice towards the cap: its name, and the
    /// module that publishes it. A chain over the cap counts as one that hands
    /// something down, for the POMs that are that far below its end.
    #[test]
    fn a_chain_over_the_cap_is_said() {
        for (parents, want) in [(MAX_PARENTS / 2, 0), (MAX_PARENTS / 2 + 1, 1)] {
            let up = |i: usize| (i < parents).then(|| format!("m{}", i + 1));
            let poms: Vec<(String, String)> = (0..=parents)
                .map(|i| {
                    let text = pom(&format!("m{i}"), up(i).as_deref());
                    (format!("m{i}/pom.xml"), text)
                })
                .collect();
            let of = |repo: usize| {
                let mine = poms.iter().skip(repo).step_by(2);
                mine.map(|(p, t)| (p.as_str(), t.as_str())).collect()
            };
            let main = "refs/heads/main";
            let conn = graph(&[("h/a", main, of(0)), ("h/b", main, of(1))]);
            let (unseen, inherited) = found(&conn, &Visible::All);
            assert_eq!((unseen.len(), inherited.len()), (0, want), "{parents}");
        }
    }

    /// A parent that only a ref has which the caller does not see is one that
    /// is nowhere, also when the caller sees another ref of its repository.
    #[test]
    fn a_parent_on_a_hidden_ref_is_not_seen() {
        const HANDS: &str = "<dependencies><dependency><groupId>g</groupId><artifactId>x</artifactId><version>1</version></dependency></dependencies></project>";
        let (main, dev) = ("refs/heads/main", "refs/heads/dev");
        let child = pom("c", Some("p"));
        let other = pom("other", None);
        for (up, all) in [
            (pom("p", None), (0, 0)),
            (pom("p", None).replace("</project>", HANDS), (0, 1)),
            (pom("p", Some("gone")), (2, 0)),
        ] {
            let spec = |with: bool| -> Vec<Spec<'_>> {
                let mut spec = vec![
                    ("h/child", main, vec![("pom.xml", child.as_str())]),
                    ("h/up", main, vec![("pom.xml", other.as_str())]),
                ];
                spec.extend(with.then(|| ("h/up", dev, vec![("pom.xml", up.as_str())])));
                spec
            };
            let with = graph(&spec(true));
            let (unseen, inherited) = found(&with, &Visible::All);
            assert_eq!((unseen.len(), inherited.len()), all, "{up}");
            // Without the ref: the parent is not seen, and the answer and the
            // steps are those of a graph that has no such ref.
            let refs = [("h/child", main), ("h/up", main)];
            let refs = refs.map(|(r, n)| (r.to_string(), n.to_string()));
            let vis = Visible::Refs(refs.into_iter().collect());
            let seen = found(&with, &vis);
            assert_eq!(seen.0, ["h/child@refs/heads/main:pom.xml"], "{up}");
            assert_eq!(seen, found(&graph(&spec(false)), &vis), "{up}");
        }
    }
}
