//! Build facts as a principal sees them (design build-facts §6).
//!
//! Every answer here is computed **after** visibility: a fact of a
//! `(repo, ref)` the caller cannot see is never read, and every stored fact
//! is passed through [`select`] with the caller's visible set, so a value
//! supplied by a hidden publisher reads exactly as one supplied by a
//! publisher outside the corpus (design §5.3). Counts, groupings, buckets
//! and order are computed from those selections only.
//!
//! Three entry points:
//! - [`build_facts`]: the facts of one repo@ref (`lf_deps_build_facts`);
//! - [`resolved_versions`]: one coordinate across the corpus, with the
//!   three-bucket range rule (`lf_deps_resolved_versions`);
//! - [`edge_resolved`]: the selected `build` value of one dependency row,
//!   for the `resolved` field of `lf_deps_dependents` / `_dependencies` /
//!   `_impact` edges.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};

use anyhow::{Result, bail};
use rusqlite::{Connection, OptionalExtension, params};
use serde::Serialize;

use super::eco::LOWEST_APPLICABLE;
use super::{Fact, Selection, Slot, Source, select};
use crate::model::{Coordinate, Ecosystem, SDK_BASELINE, Scope};
use crate::python_dotnet::{
    LEFT_OUT_BY_MARKER, NOT_IN_PROJECT_CODE, NOT_SAID, is_one_of, locked_reason, version_in_reason,
};
use crate::query::{self, EdgeOut, Visible, cite, scope_rank};
use crate::version::{Asked, Rules};

/// Module reasons whose cause can lie in another snapshot's content (a
/// corpus parent or BOM): shown to a restricted caller only when every
/// publisher of the module's sources is visible, so they are a function of
/// visible snapshots (otherwise they are left out; design §15).
/// `bom_cap` / `source_cap` / `managed_cap` are budgeted per owner and
/// reported here only for the module's own content (a publisher's shows
/// through its cap sentinels and notes, in the worlds that use it), so they
/// are not listed. `corpus_cap` (the module-wide memory ceiling) is shown
/// to everyone: an incomplete answer is never silent.
const CORPUS_REASONS: [&str; 4] = [
    "bom_cycle",
    "bom_depth_cap",
    "parent_cycle",
    "parent_depth_cap",
];

/// One cited step of a value's chain.
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct HopCite {
    /// `declares`, `managed_entry`, `bom_import`, `lock`, ...
    pub role: String,
    /// `repo@ref:path#Lline`.
    pub cite: String,
    /// The property name, the import, ...
    #[serde(skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
}

/// One slot of a fact as the caller sees it.
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct SelOut {
    /// The value; absent when unresolved.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub value: Option<String>,
    /// exact | range | unresolved.
    pub kind: String,
    /// What supplied it: declared, managed, lockfile, catalog, ...
    pub source: String,
    /// Why, when unresolved (`external_bom g:a:V`, `dynamic_version`, ...).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    /// The cited chain, declaring line first.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub chain: Vec<HopCite>,
    /// Other visible publishers that supply the same value.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub also: Vec<String>,
    /// Notes collected on the walk (`unknown_platform g:a:V`, ...).
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub notes: Vec<String>,
    /// How far the value settles what is installed.
    #[serde(skip)]
    settles: Settles,
    /// Whose rules the module's constraints go by.
    #[serde(skip)]
    rules: Rules,
}

impl SelOut {
    fn of(s: &Selection, settles: Settles, rules: Rules) -> Self {
        SelOut {
            settles,
            rules,
            value: s.value.clone(),
            kind: s.kind.as_str().to_string(),
            source: s.source.clone(),
            reason: s.reason.clone(),
            chain: s
                .hops
                .iter()
                .map(|h| HopCite {
                    role: h.role.clone(),
                    cite: h.at.render(),
                    note: h.note.clone(),
                })
                .collect(),
            also: s.also.clone(),
            notes: s.notes.clone(),
        }
    }

    fn same_value(&self, o: &SelOut) -> bool {
        self.value == o.value && self.kind == o.kind && self.reason == o.reason
    }
}

/// Whether a reason, which has what it is about after its code, is `code`.
fn has_code(reason: Option<&str>, code: &str) -> bool {
    reason.and_then(|r| r.split_whitespace().next()) == Some(code)
}

/// The selected `build` value of an edge, compact (design §6.3).
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct ResolvedOut {
    /// The value; absent when unresolved.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub value: Option<String>,
    /// exact | range | unresolved.
    pub kind: String,
    /// What supplied it.
    pub source: String,
    /// Why, when unresolved.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    /// The line that supplied the value.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cite: Option<String>,
    /// Walk notes.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub notes: Vec<String>,
    /// How far the value settles what is installed.
    #[serde(skip)]
    settles: Settles,
    /// Whose rules the module's constraints go by.
    #[serde(skip)]
    rules: Rules,
}

/// The note on the version of a dependency that the module may not have.
pub const USE_UNKNOWN: &str = "use_unknown";

/// How far a `build` value settles which version is installed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(super) enum Settles {
    /// As its kind says.
    #[default]
    AsStated,
    /// The value is the lowest version that may be installed: a NuGet
    /// reference to `2.0.0` that no lockfile pins. (What a Gradle build
    /// declares is one by its [`Rules`].)
    AtLeast,
    /// Something else in the build replaces it, or may: an npm override or a
    /// Cargo patch, whose result no lockfile shows, or what only an evaluation
    /// of the build can tell.
    Replaced,
}

impl Settles {
    fn of(fact: &Fact, build: &Selection) -> Settles {
        let noted = |test: fn(&str) -> bool| fact.notes.iter().any(|n| test(n));
        if build.source == "lockfile" {
            Settles::AsStated
        } else if noted(|n| n.starts_with("override ") || n.starts_with("patched ")) {
            Settles::Replaced
        } else if build.kind == super::ValueKind::Exact && noted(|n| n == LOWEST_APPLICABLE) {
            Settles::AtLeast
        } else {
            Settles::AsStated
        }
    }
}

impl ResolvedOut {
    /// Whether it is that of a requirement for versions of Python which the
    /// project leaves out: no version is missing.
    pub fn is_left_out(&self) -> bool {
        has_code(self.reason.as_deref(), LEFT_OUT_BY_MARKER)
    }

    /// Whether it is that of a lockfile which does not say that it is there.
    pub(crate) fn is_not_said(&self) -> bool {
        self.source == "locked" && self.kind == "range"
            || has_code(self.reason.as_deref(), NOT_SAID)
    }

    /// Whether every tool installs something for the requirement.
    pub(crate) fn may_be_built(&self) -> bool {
        !self.is_left_out() && !has_code(self.reason.as_deref(), NOT_IN_PROJECT_CODE)
    }

    fn of(s: &Selection, settles: Settles, rules: Rules) -> Self {
        ResolvedOut {
            settles,
            rules,
            value: s.value.clone(),
            kind: s.kind.as_str().to_string(),
            source: s.source.clone(),
            reason: s.reason.clone(),
            cite: supplier(&s.hops).map(|h| h.at.render()),
            notes: s.notes.clone(),
        }
    }
}

/// The hop that supplied a value: the last one that is not the declaring
/// line or a condition (a lower-bound aggregate sorts its hops by role),
/// else the declaring line.
fn supplier(hops: &[super::Hop]) -> Option<&super::Hop> {
    hops.iter()
        .rev()
        .find(|h| h.role != "declares" && h.role != "condition")
        .or_else(|| hops.first())
}

/// A fact's slots for one caller. `None`: the fact does not exist for it
/// (every candidate comes from publishers it cannot see).
struct Viewed {
    build: Selection,
    settles: Settles,
    declared: Option<Selection>,
    consumer: Option<Selection>,
}

fn view(fact: &Fact, sources: &[Source], vis: &Visible) -> Option<Viewed> {
    let seen = |r: &str, f: &str| vis.sees_ref(r, f);
    let has = |slot: Slot| fact.candidates.iter().any(|c| c.slot == slot);
    let build = select(sources, fact, Slot::Build, &seen)?;
    let declared = if has(Slot::Declared) {
        select(sources, fact, Slot::Declared, &seen)
    } else {
        None
    };
    let consumer = if has(Slot::Consumer) {
        select(sources, fact, Slot::Consumer, &seen)
    } else {
        None
    };
    Some(Viewed {
        settles: Settles::of(fact, &build),
        build,
        declared,
        consumer,
    })
}

/// Per-call cache of module sources (one read per module, not per fact).
struct Sources<'c> {
    conn: &'c Connection,
    cache: HashMap<i64, Vec<Source>>,
}

impl<'c> Sources<'c> {
    fn new(conn: &'c Connection) -> Self {
        Sources {
            conn,
            cache: HashMap::new(),
        }
    }

    fn get(&mut self, module_id: i64) -> Result<&[Source]> {
        if !self.cache.contains_key(&module_id) {
            let s = super::store::read_sources(self.conn, module_id)?;
            self.cache.insert(module_id, s);
        }
        Ok(self.cache.get(&module_id).map_or(&[], Vec::as_slice))
    }
}

/// Whether every publisher of every source is visible (or the caller sees
/// everything): then the module's corpus-dependent reasons are what the
/// corpus of visible snapshots alone would give.
fn all_publishers_visible(sources: &[Source], vis: &Visible) -> bool {
    matches!(vis, Visible::All)
        || sources.iter().all(|s| {
            s.publishers
                .iter()
                .all(|p| vis.sees_ref(&p.repo_id, &p.ref_name))
        })
}

/// The module reasons a caller may see.
fn visible_reasons(reasons: Vec<String>, sources: &[Source], vis: &Visible) -> Vec<String> {
    if all_publishers_visible(sources, vis) {
        return reasons;
    }
    reasons
        .into_iter()
        .filter(|r| !CORPUS_REASONS.contains(&r.as_str()))
        .collect()
}

/// The selected `build` value of dependency row `dep_id` for `vis`, from
/// the build fact that row declares. `None` when the graph has no build
/// facts, the row has no fact (bazel, gitlink, a transitive lock row, ...)
/// or the fact does not exist for the caller.
pub fn edge_resolved(conn: &Connection, dep_id: i64, vis: &Visible) -> Result<Option<ResolvedOut>> {
    if !super::store::has_build_facts(conn) {
        return Ok(None);
    }
    // Two requirements on one line can have one row for both: one that no
    // version of Python has comes last.
    let row: Option<(i64, i64, String)> = conn
        .prepare_cached(
            "SELECT f.id, f.module_id, m.manifest_path
               FROM bf_fact f JOIN module m ON m.id = f.module_id
              WHERE f.dependency_id = ?1
              ORDER BY f.condition IS NOT NULL, f.condition,
                       EXISTS (SELECT 1 FROM bf_candidate c
                                WHERE c.fact_id = f.id AND c.slot = 'build'
                                  AND substr(c.reason, 1, length(?2)) = ?2), f.id LIMIT 1",
        )?
        .query_row(params![dep_id, LEFT_OUT_BY_MARKER], |r| {
            Ok((r.get(0)?, r.get(1)?, r.get(2)?))
        })
        .optional()?;
    let Some((fid, mid, manifest)) = row else {
        return Ok(None);
    };
    let Some(fact) = super::store::read_fact(conn, fid)? else {
        return Ok(None);
    };
    let sources = super::store::read_sources(conn, mid)?;
    let rules = Rules::of(fact.ecosystem, &manifest);
    Ok(view(&fact, &sources, vis).map(|v| ResolvedOut::of(&v.build, v.settles, rules)))
}

/// The values of the build facts of the dependency rows `ids`, all of the
/// module `module_id`, each with its scope and without its line. Two
/// requirements on one line can have one row for both.
pub(crate) fn row_values(
    conn: &Connection,
    module_id: i64,
    ids: impl IntoIterator<Item = i64>,
    vis: &Visible,
) -> Result<Vec<(String, ResolvedOut)>> {
    if !super::store::has_build_facts(conn) {
        return Ok(Vec::new());
    }
    let sources = super::store::read_sources(conn, module_id)?;
    // Rows of one file that follow each other are read together.
    let mut runs: Vec<(i64, i64)> = Vec::new();
    for id in ids {
        match runs.last_mut() {
            Some((_, last)) if *last + 1 == id => *last = id,
            _ => runs.push((id, id)),
        }
    }
    let mut out = Vec::new();
    for run in runs {
        for (scope, fact) in super::store::read_values(conn, run)? {
            if let Some(v) = view(&fact, &sources, vis) {
                let rules = Rules::of(fact.ecosystem, "");
                out.push((scope, ResolvedOut::of(&v.build, v.settles, rules)));
            }
        }
    }
    Ok(out)
}

impl SelOut {
    /// [`ResolvedOut::is_left_out`].
    pub fn is_left_out(&self) -> bool {
        has_code(self.reason.as_deref(), LEFT_OUT_BY_MARKER)
    }

    /// Where the value lies against a range: `inside`, `outside`, `maybe`
    /// or `unresolved`.
    pub fn bucket(&self, asked: &Asked) -> &'static str {
        bucket(
            &self.kind,
            self.value.as_deref(),
            self.settles,
            self.rules,
            asked,
        )
    }

    /// The version that an entry of a `poetry.lock` has, also when it is not said
    /// whether the entry is installed.
    pub fn version_in_poetry_lock(&self) -> Option<&str> {
        let at = self.chain.last()?.cite.rsplit_once("#L")?.0;
        if at.rsplit(['/', ':']).next() != Some("poetry.lock") {
            return None;
        }
        match &self.reason {
            Some(why) if has_code(Some(why), NOT_SAID) => version_in_reason(why),
            Some(_) => None,
            None => self.value.as_deref().filter(|_| self.kind == "exact"),
        }
    }
}

impl ResolvedOut {
    /// Where the value lies against a range: `inside`, `outside`, `maybe`
    /// or `unresolved`. A version of a lockfile that may not be there is outside
    /// all the same when the range does not have it.
    pub fn bucket(&self, asked: &Asked) -> &'static str {
        let found = bucket(
            &self.kind,
            self.value.as_deref(),
            self.settles,
            self.rules,
            asked,
        );
        let locked = self.reason.as_deref().and_then(version_in_reason);
        let kind = |v| if is_one_of(v) { "range" } else { "exact" };
        match locked.map(|v| bucket(kind(v), Some(v), Settles::AsStated, self.rules, asked)) {
            Some("outside") if found == "unresolved" => "outside",
            Some("inside" | "maybe") if self.is_not_said() => "maybe",
            _ => found,
        }
    }

    /// Whether a line of a `uv.lock` or `poetry.lock` supplied the value: these
    /// have a row for each scope that a version is there for.
    pub(crate) fn is_of_scopes(&self) -> bool {
        let at = self.cite.as_deref();
        let path = at.and_then(|c| c.rsplit_once("#L")).map(|(p, _)| p);
        path.is_some_and(|p| {
            let name = p.rsplit(['/', ':']).next();
            matches!(name, Some("uv.lock" | "poetry.lock"))
        })
    }
}

/// Where a `build` value lies against a range (design §6.2): `inside`,
/// `outside`, `maybe` (a range that intersects without being contained, or
/// a value that cannot be compared) or `unresolved`. `outside` is said only
/// when it is certain: someone reads it as "not affected".
pub(super) fn bucket(
    kind: &str,
    value: Option<&str>,
    settles: Settles,
    rules: Rules,
    asked: &Asked,
) -> &'static str {
    let value = value.map(str::trim).filter(|v| !v.is_empty());
    let Some(v) = value.filter(|_| kind != "unresolved") else {
        return "unresolved";
    };
    let place = match (settles, kind) {
        (Settles::Replaced, _) => None,
        (Settles::AtLeast, _) => asked.at_least(rules, v),
        // An exact value that is no version is no range either.
        (Settles::AsStated, "exact") => asked.version(rules, v),
        (Settles::AsStated, _) => asked.constraint(rules, v),
    };
    let said = |place| match place {
        Some(true) => "inside",
        Some(false) => "outside",
        None => "maybe",
    };
    match place {
        // Alternatives of a Python package that are no one range: where each of
        // them lies.
        None if asked.is_of(Ecosystem::Pypi)
            && settles == Settles::AsStated
            && kind != "exact"
            && v.contains("||") =>
        {
            let mut all = v.split("||").map(|p| said(asked.constraint(rules, p)));
            let first = all.next().unwrap_or("maybe");
            if all.all(|b| b == first) {
                first
            } else {
                "maybe"
            }
        }
        place => said(place),
    }
}

// ---------------------------------------------------------------------------
// lf_deps_build_facts
// ---------------------------------------------------------------------------

/// Filters of [`build_facts`].
#[derive(Debug, Clone)]
pub struct FactFilters {
    /// A module's manifest path or directory.
    pub module: Option<String>,
    /// Only this coordinate.
    pub coordinate: Option<Coordinate>,
    /// Only these scopes (empty = all).
    pub scopes: Vec<Scope>,
    /// Keep transitive lockfile entries (`role = lock_only`).
    pub include_lock_only: bool,
    /// Keep fixture / example / vendored / build-logic modules.
    pub include_nonprimary: bool,
    /// Most facts returned.
    pub limit: usize,
}

/// One fact of a repo@ref.
#[derive(Debug, Clone, Serialize)]
pub struct FactOut {
    /// The module's manifest.
    pub module: String,
    /// `<ecosystem>:<name>`.
    pub coordinate: String,
    /// Scope.
    pub scope: String,
    /// Static qualifier (Gradle configuration, profile, TFM, ...).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub condition: Option<String>,
    /// direct | managed | lock_only | constraint.
    pub role: String,
    /// How `build` and `declared` relate.
    pub check: String,
    /// What the repo's own build selects (lockfile beats declaration).
    pub build: SelOut,
    /// What the declarations alone resolve to; omitted when equal to
    /// `build`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub declared: Option<SelOut>,
    /// The requirement the published artifact states to consumers.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub consumer: Option<SelOut>,
    /// The declaring line, for a direct fact.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub declared_at: Option<String>,
    /// Fact notes.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub notes: Vec<String>,
    /// The declaring edge's published form, when it has one.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub published_form: Option<String>,
    /// What the published artifact passes on (design §3), for a declared
    /// edge.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub exposure: Option<String>,
}

/// A module's coordinate-independent reasons.
#[derive(Debug, Clone, Serialize)]
pub struct ModuleReasons {
    /// The module's manifest.
    pub module: String,
    /// `computed_config`, `convention_plugin`, `lock_unparsed <path>`, ...
    pub reasons: Vec<String>,
}

/// What the defaults left out.
#[derive(Debug, Clone, Default, Serialize, PartialEq, Eq)]
pub struct FactHidden {
    /// Facts of non-primary modules. Pass `include_nonprimary`.
    pub nonprimary: usize,
    /// Transitive lockfile entries. Pass `include_lock_only`.
    pub lock_only: usize,
    /// Left out by the scope or module filter.
    pub filtered: usize,
}

/// [`build_facts`] result.
#[derive(Debug, Clone, Serialize)]
pub struct BuildFactsOut {
    /// The repo.
    pub repo: String,
    /// The full ref name.
    #[serde(rename = "ref")]
    pub ref_name: String,
    /// `false`: the graph has no build facts of this version; every value is
    /// `not_computed`.
    pub computed: bool,
    /// Why not, and what to do.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub not_computed: Option<&'static str>,
    /// Facts after filters.
    pub total: usize,
    /// Whether `results` was cut at the limit.
    pub truncated: bool,
    /// What the defaults left out.
    pub hidden: FactHidden,
    /// Facts: by module, then direct, managed, constraint, lock-only, then
    /// coordinate.
    pub results: Vec<FactOut>,
    /// Modules of `results` with coordinate-independent reasons; every
    /// fact of such a module is qualified by them.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub module_reasons: Vec<ModuleReasons>,
    /// Submodule pins of the snapshot (design §4), when no coordinate or a
    /// `git-submodule:` one is asked for.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub pins: Vec<EdgeOut>,
    /// `(repo, ref, reason)` of every module asked for whose managed facts are
    /// not all stored, also of one without any row in `results`, so the answer
    /// is incomplete (for `skipped[]`).
    #[serde(skip)]
    pub capped_at: Vec<(String, String, String)>,
}

fn role_rank(r: &str) -> u8 {
    match r {
        "direct" => 0,
        "managed" => 1,
        "constraint" => 2,
        _ => 3,
    }
}

fn snapshot_id(conn: &Connection, repo: &str, ref_name: &str) -> Result<Option<i64>> {
    Ok(conn
        .prepare_cached("SELECT id FROM snapshot WHERE repo_id = ?1 AND ref_name = ?2")?
        .query_row(params![repo, ref_name], |r| r.get(0))
        .map(Some)
        .or_else(|e| match e {
            rusqlite::Error::QueryReturnedNoRows => Ok(None),
            e => Err(e),
        })?)
}

/// The published verdict and exposure of dependency row `dep_id`, masked
/// for `vis` exactly as the edges are.
fn edge_exposure(
    conn: &Connection,
    dep_id: i64,
    vis: &Visible,
) -> Result<(Option<String>, Option<String>)> {
    let rows = query::dep_rows(conn, "d.id = ?1", &[&dep_id])?;
    let Some(r) = rows.first() else {
        return Ok((None, None));
    };
    let v = query::masked_published(conn, r.id, &r.scope, &r.published, vis)?;
    let (e, _) = super::exposure::exposure(&r.ecosystem, &r.scope, v.as_ref());
    Ok((v.map(|p| p.form), Some(e.to_string())))
}

/// The build facts of `repo` at `ref_name` (design §6.1), as `vis` sees
/// them. The caller has already checked that `(repo, ref_name)` is visible;
/// an invisible or absent one is an error here too.
pub fn build_facts(
    conn: &Connection,
    repo: &str,
    ref_name: &str,
    ff: &FactFilters,
    vis: &Visible,
) -> Result<BuildFactsOut> {
    if !vis.sees_ref(repo, ref_name) || !query::repo_exists(conn, repo)? {
        bail!("unknown repo {repo:?}");
    }
    let Some(sid) = snapshot_id(conn, repo, ref_name)? else {
        bail!("no snapshot {repo}@{ref_name}");
    };
    let not_computed = super::store::build_facts_missing(conn);
    let mut out = BuildFactsOut {
        repo: repo.to_string(),
        ref_name: ref_name.to_string(),
        computed: not_computed.is_none(),
        not_computed,
        total: 0,
        truncated: false,
        hidden: FactHidden::default(),
        results: Vec::new(),
        module_reasons: Vec::new(),
        pins: Vec::new(),
        capped_at: Vec::new(),
    };
    let module_ok = |manifest: &str, path: &str| {
        ff.module
            .as_deref()
            .is_none_or(|m| m == manifest || m == path || m.trim_end_matches('/') == path)
    };
    // Pins (gitlink rows): no build fact, served through the edge fold.
    let pins_wanted = ff
        .coordinate
        .as_ref()
        .is_none_or(|c| c.ecosystem == Ecosystem::GitSubmodule);
    if pins_wanted {
        let eco = Ecosystem::GitSubmodule.as_str();
        let rows: Vec<_> = query::dep_rows(conn, "s.id = ?1 AND d.ecosystem = ?2", &[&sid, &eco])?
            .into_iter()
            .filter(|r| {
                ff.coordinate.as_ref().is_none_or(|c| c.name == r.name)
                    && (module_ok(&r.manifest_path, &r.module_path)
                        || ff.module.as_deref() == Some(r.module_path.as_str()))
            })
            .collect();
        out.pins = query::fold(conn, &rows, vis, false)?;
    }
    if !out.computed {
        return Ok(out);
    }
    let mut sql = String::from(
        "SELECT f.id, f.module_id, m.manifest_path, m.path, m.role, f.role, f.scope,
                f.dependency_id
           FROM bf_fact f JOIN module m ON m.id = f.module_id
          WHERE f.snapshot_id = ?1",
    );
    let (eco_s, name_s);
    let mut p: Vec<&dyn rusqlite::ToSql> = vec![&sid];
    if let Some(c) = &ff.coordinate {
        eco_s = c.ecosystem.as_str().to_string();
        name_s = c.name.clone();
        sql.push_str(" AND f.ecosystem = ?2 AND f.name = ?3");
        p.push(&eco_s);
        p.push(&name_s);
    }
    sql.push_str(" ORDER BY f.id");
    type Head = (
        i64,
        i64,
        String,
        String,
        String,
        String,
        String,
        Option<i64>,
    );
    let heads: Vec<Head> = conn
        .prepare(&sql)?
        .query_map(p.as_slice(), |r| {
            Ok((
                r.get(0)?,
                r.get(1)?,
                r.get(2)?,
                r.get(3)?,
                r.get(4)?,
                r.get(5)?,
                r.get(6)?,
                r.get(7)?,
            ))
        })?
        .collect::<rusqlite::Result<_>>()?;
    let scope_names: Vec<String> = ff.scopes.iter().map(crate::store::kebab).collect();
    let mut src = Sources::new(conn);
    let mut kept: Vec<(i64, FactOut)> = Vec::new();
    for (fid, mid, manifest, mpath, mrole, frole, fscope, dep) in heads {
        let Some(fact) = super::store::read_fact(conn, fid)? else {
            continue;
        };
        let sources = src.get(mid)?;
        // Existence first: a fact the caller cannot see is not counted
        // anywhere, hidden counts included.
        let Some(v) = view(&fact, sources, vis) else {
            continue;
        };
        if !module_ok(&manifest, &mpath) {
            out.hidden.filtered += 1;
            continue;
        }
        if ff.module.is_none() && !ff.include_nonprimary && mrole != "primary" {
            out.hidden.nonprimary += 1;
            continue;
        }
        if !ff.include_lock_only && frole == "lock_only" {
            out.hidden.lock_only += 1;
            continue;
        }
        // The selected candidate's own scope (a managed entry's), never
        // one only a hidden publisher supplies.
        let fscope = v
            .build
            .scope
            .as_ref()
            .map(crate::store::kebab)
            .unwrap_or(fscope);
        if !scope_names.is_empty() && !scope_names.contains(&fscope) {
            out.hidden.filtered += 1;
            continue;
        }
        let rules = Rules::of(fact.ecosystem, &manifest);
        let build = SelOut::of(&v.build, v.settles, rules);
        let declared = v
            .declared
            .as_ref()
            .map(|s| SelOut::of(s, Settles::AsStated, rules))
            .filter(|d| !d.same_value(&build));
        let (published_form, exposure) = match dep {
            Some(d) => edge_exposure(conn, d, vis)?,
            None => (None, None),
        };
        kept.push((
            mid,
            FactOut {
                module: manifest,
                coordinate: format!("{}:{}", fact.ecosystem.as_str(), fact.name),
                scope: fscope,
                condition: fact.condition.clone(),
                role: frole,
                check: fact.check.as_str().to_string(),
                build,
                declared,
                consumer: v
                    .consumer
                    .as_ref()
                    .map(|s| SelOut::of(s, Settles::AsStated, rules)),
                declared_at: fact.declared_at.as_ref().map(super::Cite::render),
                notes: fact.notes.clone(),
                published_form,
                exposure,
            },
        ));
    }
    kept.sort_by(|(_, a), (_, b)| {
        a.module
            .cmp(&b.module)
            .then_with(|| role_rank(&a.role).cmp(&role_rank(&b.role)))
            .then_with(|| a.coordinate.cmp(&b.coordinate))
            .then_with(|| scope_rank(&a.scope).cmp(&scope_rank(&b.scope)))
            .then_with(|| a.condition.cmp(&b.condition))
    });
    out.total = kept.len();
    out.truncated = kept.len() > ff.limit;
    kept.truncate(ff.limit);
    let mut mods: BTreeMap<String, i64> = BTreeMap::new();
    for (mid, f) in &kept {
        mods.entry(f.module.clone()).or_insert(*mid);
    }
    for (module, mid) in mods {
        let reasons = super::store::read_reasons(conn, mid)?;
        let reasons = visible_reasons(reasons, src.get(mid)?, vis);
        if !reasons.is_empty() {
            out.module_reasons.push(ModuleReasons { module, reasons });
        }
    }
    if ff
        .coordinate
        .as_ref()
        .is_none_or(|c| c.ecosystem == Ecosystem::Maven)
    {
        let mut st = conn.prepare(
            "SELECT b.reasons, m.manifest_path, m.path, m.role
               FROM bf_module b JOIN module m ON m.id = b.module_id
              WHERE b.snapshot_id = ?1 AND b.reasons != '[]' ORDER BY b.module_id",
        )?;
        let mut rows = st.query(params![sid])?;
        while let Some(r) = rows.next()? {
            let text = |i| r.get::<_, String>(i);
            let (manifest, mpath, mrole) = (text(1)?, text(2)?, text(3)?);
            let every = ff.module.is_some() || ff.include_nonprimary;
            if !module_ok(&manifest, &mpath) || !every && mrole != "primary" {
                continue;
            }
            let reasons: Vec<String> = serde_json::from_str(&text(0)?).unwrap_or_default();
            let cut = reasons
                .into_iter()
                .filter(|r| matches!(r.as_str(), "managed_cap" | "corpus_cap"));
            let at = |r| (repo.to_string(), ref_name.to_string(), r);
            out.capped_at.extend(cut.map(at));
        }
    }
    out.results = kept.into_iter().map(|(_, f)| f).collect();
    Ok(out)
}

// ---------------------------------------------------------------------------
// The static model of one snapshot (agent-tools §2.3 completeness blockers)
// ---------------------------------------------------------------------------

/// What a caller may know about how complete the static model of one
/// `(repo, ref)` snapshot is (design agent-tools §2.3): whether build facts
/// were computed, and **every** module's caller-visible reasons, including
/// modules with no fact at all (a Gradle module whose dependencies all come
/// from a convention plugin has no rows, so [`build_facts`] would show no
/// reason for it).
#[derive(Debug, Clone, Serialize)]
pub struct SnapshotModel {
    /// The graph has build facts of this version.
    pub computed: bool,
    /// Why not, and what to do.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub not_computed: Option<&'static str>,
    /// Modules of the snapshot.
    pub modules: usize,
    /// Modules with at least one caller-visible reason, by manifest.
    pub module_reasons: Vec<ModuleReasons>,
}

/// The [`SnapshotModel`] of `repo` at `ref_name` as `vis` sees it; `None`
/// when the graph has no snapshot of that ref. The caller has already
/// checked that `(repo, ref_name)` is visible; an invisible one is an error
/// here too, exactly like an absent repo.
pub fn snapshot_model(
    conn: &Connection,
    repo: &str,
    ref_name: &str,
    vis: &Visible,
) -> Result<Option<SnapshotModel>> {
    if !vis.sees_ref(repo, ref_name) || !query::repo_exists(conn, repo)? {
        bail!("unknown repo {repo:?}");
    }
    let Some(sid) = snapshot_id(conn, repo, ref_name)? else {
        return Ok(None);
    };
    let not_computed = super::store::build_facts_missing(conn);
    let computed = not_computed.is_none();
    let mods: Vec<(i64, String)> = conn
        .prepare("SELECT id, manifest_path FROM module WHERE snapshot_id = ?1 ORDER BY manifest_path, id")?
        .query_map(params![sid], |r| Ok((r.get(0)?, r.get(1)?)))?
        .collect::<rusqlite::Result<_>>()?;
    let mut out = SnapshotModel {
        computed,
        not_computed,
        modules: mods.len(),
        module_reasons: Vec::new(),
    };
    if !computed {
        return Ok(Some(out));
    }
    for (mid, module) in mods {
        let reasons = super::store::read_reasons(conn, mid)?;
        if reasons.is_empty() {
            continue;
        }
        let sources = super::store::read_sources(conn, mid)?;
        let reasons = visible_reasons(reasons, &sources, vis);
        if !reasons.is_empty() {
            out.module_reasons.push(ModuleReasons { module, reasons });
        }
    }
    Ok(Some(out))
}

// ---------------------------------------------------------------------------
// lf_deps_resolved_versions
// ---------------------------------------------------------------------------

/// Filters of [`resolved_versions`].
#[derive(Debug, Clone)]
pub struct RvFilters {
    /// The range R, in the coordinate's ecosystem grammar.
    pub range: Option<String>,
    /// With a range: return `outside` and `maybe` rows (default), or
    /// `inside` and `maybe` rows.
    pub outside: bool,
    /// Only these `(repo, full ref)` pairs (`None` = every visible one).
    pub refs: Option<HashSet<(String, String)>>,
    /// Only these scopes (empty = all).
    pub scopes: Vec<Scope>,
    /// Keep transitive lockfile entries (default on).
    pub include_lock_only: bool,
    /// Keep fixture / example / vendored / build-logic modules.
    pub include_nonprimary: bool,
    /// Order rows by repo instead of by version.
    pub by_repo: bool,
    /// Most rows returned (per list).
    pub limit: usize,
}

/// One module's build value of the coordinate.
#[derive(Debug, Clone, Serialize)]
pub struct RvRow {
    /// Repo.
    pub repo: String,
    /// Full ref name.
    #[serde(rename = "ref")]
    pub ref_name: String,
    /// The module's manifest.
    pub module: String,
    /// Scope.
    pub scope: String,
    /// Static qualifier.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub condition: Option<String>,
    /// direct | managed | lock_only | constraint | graph (a dependency row
    /// with no build fact: locked, else declared, value).
    pub role: String,
    /// The `build` value.
    pub build: ResolvedOut,
    /// inside | outside | maybe | unresolved (with a range).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub bucket: Option<String>,
}

impl RvRow {
    /// Whether the module may not have the dependency in this scope at all
    /// ([`EdgeOut::use_unknown_scopes`]).
    fn use_unknown(&self) -> bool {
        self.build.notes.iter().any(|n| n == USE_UNKNOWN)
    }
}

/// Counts per bucket.
#[derive(Debug, Clone, Default, Serialize, PartialEq, Eq)]
pub struct Buckets {
    /// In R.
    pub inside: usize,
    /// Out of R.
    pub outside: usize,
    /// Cannot tell (a range that straddles R, or not comparable).
    pub maybe: usize,
    /// No value.
    pub unresolved: usize,
}

impl Buckets {
    fn add(&mut self, b: &str) {
        match b {
            "inside" => self.inside += 1,
            "outside" => self.outside += 1,
            "maybe" => self.maybe += 1,
            _ => self.unresolved += 1,
        }
    }
}

/// One distinct build value, and with a range one of its buckets: a value
/// that lies outside for one repository and is `maybe` for another, where an
/// override can replace it, is two groups, each with its own counts.
#[derive(Debug, Clone, Serialize)]
pub struct VersionGroup {
    /// The value (`(unresolved)` for none).
    pub value: String,
    /// exact | range | unresolved.
    pub kind: String,
    /// The bucket of every one of its rows, with a range.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub bucket: Option<String>,
    /// Rows with it.
    pub rows: usize,
    /// Distinct repos with it.
    pub repos: usize,
}

/// What the defaults left out.
#[derive(Debug, Clone, Default, Serialize, PartialEq, Eq)]
pub struct RvHidden {
    /// Rows of non-primary modules. Pass `include_nonprimary`.
    pub nonprimary: usize,
    /// Transitive lockfile rows. Pass `include_lock_only`.
    pub lock_only: usize,
    /// Left out by the scope filter.
    pub filtered: usize,
    /// With a range: rows of the bucket not asked for (`inside` by
    /// default).
    pub other_bucket: usize,
}

/// [`resolved_versions`] result.
#[derive(Debug, Clone, Serialize)]
pub struct RvOut {
    /// The normalized coordinate.
    pub coordinate: String,
    /// The range, if any.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub range: Option<String>,
    /// Which side of the range `results` holds: outside | inside.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub side: Option<String>,
    /// `false`: no build facts of this version in the graph; every row is a
    /// `graph` row.
    pub computed: bool,
    /// Why not, and what to do.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub not_computed: Option<&'static str>,
    /// Rows per bucket (with a range).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub rows: Option<Buckets>,
    /// Distinct repos per bucket (with a range).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub repos: Option<Buckets>,
    /// Distinct repos over every row.
    pub total_repos: usize,
    /// Those of them of which no row is a use for certain.
    #[serde(skip_serializing_if = "query::is_zero")]
    pub total_repos_use_unknown: usize,
    /// Distinct build values, by bucket with a range, most rows first (at
    /// most 50).
    pub versions: Vec<VersionGroup>,
    /// Such groups in all.
    pub versions_total: usize,
    /// Rows in `results` before the limit, but for those of `total_baselines`.
    pub total: usize,
    /// Rows there with an earlier release that a package is compared with
    /// (`sdk-baseline`). They are in none of the other numbers and in no group of
    /// `versions`, as nothing is built with one.
    #[serde(skip_serializing_if = "query::is_zero")]
    pub total_baselines: usize,
    /// Those of them that are not a use for certain (the note `use_unknown`).
    #[serde(skip_serializing_if = "query::is_zero")]
    pub total_use_unknown: usize,
    /// Whether `results` was cut at the limit.
    pub truncated: bool,
    /// What the defaults left out.
    pub hidden: RvHidden,
    /// The rows asked for: with a range, `outside` (or `inside`) plus
    /// every `maybe` row; without, every resolved row.
    pub results: Vec<RvRow>,
    /// Rows with no value, with their reasons; they make the answer
    /// incomplete.
    pub unresolved: Vec<RvRow>,
    /// Unresolved rows in all.
    pub unresolved_total: usize,
    /// `(repo, ref, reason)` of every unresolved row (for `skipped[]`).
    #[serde(skip)]
    pub unresolved_at: Vec<(String, String, String)>,
    /// `(repo, ref, reason)` of every in-scope module whose facts a cap
    /// (or an ignored lockfile) cut short: a fact for this coordinate may
    /// be missing there, so the answer is incomplete (for `skipped[]`).
    #[serde(skip)]
    pub capped_at: Vec<(String, String, String)>,
}

/// Module reasons that mean facts were left out (not merely qualified).
fn is_cap_reason(r: &str) -> bool {
    let class = r.split_whitespace().next().unwrap_or("");
    matches!(
        class,
        "bom_cap"
            | "source_cap"
            | "managed_cap"
            | "corpus_cap"
            | "tie_cap"
            | "lock_cap"
            | "lockfile_without_locking"
    )
}

fn bucket_rank(b: Option<&str>) -> u8 {
    match b {
        Some("outside") => 0,
        Some("maybe") => 1,
        Some("inside") => 2,
        _ => 3,
    }
}

/// How a build fact writes the version `v` of a row: in Gradle `1` is a lower
/// bound, `>=1`, and `1!!` is 1 alone.
fn as_fact(manifest: &str, v: &str) -> String {
    let gradle = manifest.ends_with(".gradle") || manifest.ends_with(".gradle.kts");
    match v.strip_suffix("!!") {
        Some(v) if gradle => v.to_string(),
        None if gradle && !v.contains(['[', ']', '(', ')', ',', '+', '>']) => format!(">={v}"),
        _ => v.to_string(),
    }
}

/// The graph's own value of a dependency row with no build fact: locked,
/// else the declared constraint as a range. Without build facts nothing says
/// whether an override, a patch or a `replace` changes what npm, Cargo and Go
/// are given.
pub(crate) fn graph_value(eco: Ecosystem, r: &query::DepRow, computed: bool) -> ResolvedOut {
    let rules = Rules::of(eco, &r.manifest_path);
    let c = Some(cite(&r.repo, &r.ref_name, &r.path, r.line));
    let of_python = r.ecosystem == Ecosystem::Pypi.as_str();
    let why = r.locked.as_deref().filter(|_| of_python);
    let why = why.and_then(|l| Some(format!("{} {l}", locked_reason(l)?)));
    match (&r.locked, &r.constraint_raw) {
        _ if why.is_some() => ResolvedOut {
            value: None,
            kind: "unresolved".into(),
            source: "locked".into(),
            reason: why,
            cite: c,
            notes: Vec::new(),
            settles: Settles::AsStated,
            rules,
        },
        (Some(l), _) if !l.is_empty() => ResolvedOut {
            value: Some(l.clone()),
            kind: if of_python && is_one_of(l) {
                "range".into()
            } else {
                "exact".into()
            },
            source: "locked".into(),
            reason: None,
            cite: c,
            notes: Vec::new(),
            settles: Settles::AsStated,
            rules,
        },
        (_, Some(d)) if !d.trim().is_empty() => ResolvedOut {
            value: Some(d.clone()),
            kind: "range".into(),
            source: match r.source.as_str() {
                SDK_BASELINE => SDK_BASELINE.into(),
                _ => "declared".into(),
            },
            reason: None,
            cite: c,
            notes: Vec::new(),
            // `Some(false)`: what the build makes of it needs evaluation.
            settles: if r.constraint_parsed == Some(false) || !computed && query::can_replace(eco) {
                Settles::Replaced
            } else {
                Settles::AsStated
            },
            rules,
        },
        _ => ResolvedOut {
            value: None,
            kind: "unresolved".into(),
            source: "declared".into(),
            reason: Some("no_version".into()),
            cite: c,
            notes: Vec::new(),
            settles: Settles::AsStated,
            rules,
        },
    }
}

/// Which visible `(repo, ref)`s build `coordinate` at which version (design
/// §6.2), optionally split by a range into `inside` / `outside` / `maybe`.
/// Rows are build facts, plus dependency rows whose module has no build
/// fact for the coordinate that the caller can see (so no edge
/// `lf_deps_dependents` lists over the same refs is ever missing here).
pub fn resolved_versions(
    conn: &Connection,
    coordinate: &Coordinate,
    rf: &RvFilters,
    vis: &Visible,
) -> Result<RvOut> {
    let eco = coordinate.ecosystem;
    let range = match &rf.range {
        Some(r) => Some(
            Asked::parse(eco, r)
                .ok_or_else(|| anyhow::anyhow!("cannot parse {r:?} as a {eco} version range"))?,
        ),
        None => None,
    };
    let not_computed = super::store::build_facts_missing(conn);
    let computed = not_computed.is_none();
    let in_refs = |repo: &str, rf_name: &str| {
        vis.sees_ref(repo, rf_name)
            && rf
                .refs
                .as_ref()
                .is_none_or(|s| s.contains(&(repo.to_string(), rf_name.to_string())))
    };
    let scope_names: Vec<String> = rf.scopes.iter().map(crate::store::kebab).collect();
    let mut hidden = RvHidden::default();
    // (row, module role) of every candidate row after visibility.
    let mut rows: Vec<RvRow> = Vec::new();
    let mut with_fact: HashSet<i64> = HashSet::new();
    // The declared values of these facts, by scope.
    let mut fact_vals: HashSet<(i64, String, Option<String>)> = HashSet::new();
    let keep = |row: RvRow, mrole: &str, hidden: &mut RvHidden, rows: &mut Vec<RvRow>| {
        if !rf.include_nonprimary && mrole != "primary" {
            hidden.nonprimary += 1;
        } else if !rf.include_lock_only && row.role == "lock_only" {
            hidden.lock_only += 1;
        } else if !scope_names.is_empty() && !scope_names.contains(&row.scope) {
            hidden.filtered += 1;
        } else {
            rows.push(row);
        }
    };
    if computed {
        type Head = (i64, i64, String, String, String, String, String, String);
        let heads: Vec<Head> = conn
            .prepare(
                "SELECT f.id, f.module_id, s.repo_id, s.ref_name, m.manifest_path, m.role,
                        f.role, f.scope
                   FROM bf_fact f JOIN snapshot s ON s.id = f.snapshot_id
                   JOIN module m ON m.id = f.module_id
                  WHERE f.ecosystem = ?1 AND f.name = ?2 ORDER BY f.id",
            )?
            .query_map(params![eco.as_str(), coordinate.name], |r| {
                Ok((
                    r.get(0)?,
                    r.get(1)?,
                    r.get(2)?,
                    r.get(3)?,
                    r.get(4)?,
                    r.get(5)?,
                    r.get(6)?,
                    r.get(7)?,
                ))
            })?
            .collect::<rusqlite::Result<_>>()?;
        let mut src = Sources::new(conn);
        for (fid, mid, repo, ref_name, manifest, mrole, frole, fscope) in heads {
            if !in_refs(&repo, &ref_name) {
                continue;
            }
            let Some(fact) = super::store::read_fact(conn, fid)? else {
                continue;
            };
            let Some(v) = view(&fact, src.get(mid)?, vis) else {
                continue;
            };
            let fscope = v
                .build
                .scope
                .as_ref()
                .map(crate::store::kebab)
                .unwrap_or(fscope);
            // Only a fact the caller sees replaces the module's graph rows
            // below: a fact that exists only through a hidden publisher
            // (a managed entry of a hidden BOM) must leave the graph row
            // in place, exactly as when that publisher is absent and the
            // fact was never stored.
            with_fact.insert(mid);
            // What a platform manages is no use.
            if matches!(frole.as_str(), "direct" | "lock_only") {
                let value = v.declared.as_ref().unwrap_or(&v.build).value.clone();
                fact_vals.insert((mid, fscope.clone(), value));
            }
            let rules = Rules::of(eco, &manifest);
            keep(
                RvRow {
                    repo,
                    ref_name,
                    module: manifest,
                    scope: fscope,
                    condition: fact.condition.clone(),
                    role: frole,
                    build: ResolvedOut::of(&v.build, v.settles, rules),
                    bucket: None,
                },
                &mrole,
                &mut hidden,
                &mut rows,
            );
        }
    }
    // Dependency rows with no build fact in their module (bazel, gitlinks,
    // npm transitive lock rows, a graph without facts).
    let mut seen_graph: HashSet<(i64, String, Option<String>)> = HashSet::new();
    let mut graph_rows = query::dep_rows(
        conn,
        "d.ecosystem = ?1 AND d.name = ?2",
        &[&eco.as_str(), &coordinate.name],
    )?;
    // Of two alike, the one that is certain stays.
    graph_rows.sort_by_key(|r| r.use_unknown);
    for r in graph_rows {
        // A fact says nothing of another scope that the module may use it in,
        // or of another version.
        let known = with_fact.contains(&r.module_id) && !r.use_unknown;
        if known || !in_refs(&r.repo, &r.ref_name) {
            continue;
        }
        let mut val = graph_value(eco, &r, computed);
        let of_fact = val.value.as_deref().map(|v| as_fact(&r.manifest_path, v));
        if fact_vals.contains(&(r.module_id, r.scope.clone(), of_fact)) {
            continue;
        }
        if r.use_unknown {
            val.settles = Settles::Replaced;
            val.notes.push(USE_UNKNOWN.into());
        }
        if !seen_graph.insert((r.module_id, r.scope.clone(), val.value.clone())) {
            continue;
        }
        let role = if r.lock_only { "lock_only" } else { "graph" };
        keep(
            RvRow {
                repo: r.repo.clone(),
                ref_name: r.ref_name.clone(),
                module: r.manifest_path.clone(),
                scope: r.scope.clone(),
                condition: None,
                role: role.into(),
                build: val,
                bucket: None,
            },
            &r.role,
            &mut hidden,
            &mut rows,
        );
    }
    // A managed fact repeats the module's direct value for the same
    // coordinate; keep it only when it says something else (a managed
    // version for transitive uses that differs from the declared one).
    let mut direct_vals: HashMap<(String, String, String), HashSet<Option<String>>> =
        HashMap::new();
    for r in rows
        .iter()
        .filter(|r| r.role != "managed" && !r.use_unknown())
    {
        direct_vals
            .entry((r.repo.clone(), r.ref_name.clone(), r.module.clone()))
            .or_default()
            .insert(r.build.value.clone());
    }
    rows.retain(|r| {
        r.role != "managed"
            || direct_vals
                .get(&(r.repo.clone(), r.ref_name.clone(), r.module.clone()))
                .is_none_or(|vals| !vals.contains(&r.build.value))
    });
    // Buckets.
    let mut counts = Buckets::default();
    let mut repo_b: BTreeMap<&'static str, BTreeSet<String>> = BTreeMap::new();
    let is_used = |r: &RvRow| r.build.source != SDK_BASELINE;
    for row in &mut rows {
        let b = match &range {
            Some(r) => row.build.bucket(r),
            None if row.build.kind == "unresolved" => "unresolved",
            None => "",
        };
        if range.is_some() {
            if is_used(row) {
                counts.add(b);
                repo_b.entry(b).or_default().insert(row.repo.clone());
            }
            row.bucket = Some(b.to_string());
        } else if b == "unresolved" {
            row.bucket = None;
        }
    }
    let repos_of = |all: &mut dyn Iterator<Item = &RvRow>| -> usize {
        all.map(|r| r.repo.as_str()).collect::<BTreeSet<_>>().len()
    };
    let mut used = rows.iter().filter(|r| is_used(r));
    let sure = repos_of(&mut used.clone().filter(|r| !r.use_unknown()));
    let total_repos = repos_of(&mut used);
    // Version groups.
    type Key = (String, String, Option<String>);
    let mut groups: BTreeMap<Key, (usize, BTreeSet<String>)> = BTreeMap::new();
    for row in rows.iter().filter(|r| is_used(r)) {
        let value = row
            .build
            .value
            .clone()
            .unwrap_or_else(|| "(unresolved)".into());
        let key = (value, row.build.kind.clone(), row.bucket.clone());
        let g = groups.entry(key).or_default();
        g.0 += 1;
        g.1.insert(row.repo.clone());
    }
    let mut versions: Vec<VersionGroup> = groups
        .into_iter()
        .map(|((value, kind, bucket), (n, repos))| VersionGroup {
            value,
            kind,
            bucket,
            rows: n,
            repos: repos.len(),
        })
        .collect();
    versions.sort_by(|a, b| {
        b.rows
            .cmp(&a.rows)
            .then_with(|| a.value.cmp(&b.value))
            .then_with(|| a.kind.cmp(&b.kind))
            .then_with(|| bucket_rank(a.bucket.as_deref()).cmp(&bucket_rank(b.bucket.as_deref())))
    });
    let versions_total = versions.len();
    versions.truncate(50);
    // Split.
    let (mut unresolved, mut results): (Vec<RvRow>, Vec<RvRow>) = rows
        .into_iter()
        .partition(|r| r.build.kind == "unresolved" || r.build.value.is_none());
    if range.is_some() {
        let want = if rf.outside { "outside" } else { "inside" };
        let before = results.len();
        results.retain(|r| matches!(r.bucket.as_deref(), Some(b) if b == want || b == "maybe"));
        hidden.other_bucket = before - results.len();
    }
    let order = |a: &RvRow, b: &RvRow| {
        let by_loc = a
            .repo
            .cmp(&b.repo)
            .then_with(|| a.ref_name.cmp(&b.ref_name))
            .then_with(|| a.module.cmp(&b.module))
            .then_with(|| scope_rank(&a.scope).cmp(&scope_rank(&b.scope)))
            .then_with(|| a.condition.cmp(&b.condition))
            .then_with(|| a.build.value.cmp(&b.build.value));
        if rf.by_repo {
            by_loc
        } else {
            bucket_rank(a.bucket.as_deref())
                .cmp(&bucket_rank(b.bucket.as_deref()))
                .then_with(|| a.build.value.cmp(&b.build.value))
                .then_with(|| a.build.kind.cmp(&b.build.kind))
                .then_with(|| by_loc)
        }
    };
    results.sort_by(order);
    unresolved.sort_by(|a, b| {
        a.build
            .reason
            .cmp(&b.build.reason)
            .then_with(|| a.repo.cmp(&b.repo))
            .then_with(|| a.ref_name.cmp(&b.ref_name))
            .then_with(|| a.module.cmp(&b.module))
            .then_with(|| scope_rank(&a.scope).cmp(&scope_rank(&b.scope)))
    });
    let all = results.len();
    let total = results.iter().filter(|r| is_used(r)).count();
    let total_use_unknown = results.iter().filter(|r| r.use_unknown()).count();
    let unresolved_total = unresolved.len();
    let unresolved_at = unresolved
        .iter()
        .filter(|r| !r.build.is_left_out())
        .map(|r| {
            (
                r.repo.clone(),
                r.ref_name.clone(),
                r.build
                    .reason
                    .clone()
                    .unwrap_or_else(|| "no_version".into()),
            )
        })
        .collect();
    // Modules in scope whose facts were cut short by a cap the caller is
    // shown: a fact for this coordinate may be missing there.
    let mut capped_at: Vec<(String, String, String)> = Vec::new();
    if computed {
        type CapRow = (i64, String, String, String, String);
        let capped: Vec<CapRow> = conn
            .prepare(
                "SELECT b.module_id, s.repo_id, s.ref_name, m.role, b.reasons
                   FROM bf_module b JOIN snapshot s ON s.id = b.snapshot_id
                   JOIN module m ON m.id = b.module_id
                  WHERE b.reasons != '[]' ORDER BY b.module_id",
            )?
            .query_map([], |r| {
                Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?))
            })?
            .collect::<rusqlite::Result<_>>()?;
        let mut src = Sources::new(conn);
        for (mid, repo, ref_name, mrole, reasons) in capped {
            if !in_refs(&repo, &ref_name) || (!rf.include_nonprimary && mrole != "primary") {
                continue;
            }
            let reasons: Vec<String> = serde_json::from_str(&reasons).unwrap_or_default();
            if !reasons.iter().any(|r| is_cap_reason(r)) {
                continue;
            }
            for r in visible_reasons(reasons, src.get(mid)?, vis) {
                if is_cap_reason(&r) {
                    capped_at.push((repo.clone(), ref_name.clone(), r));
                }
            }
        }
    }
    results.truncate(rf.limit);
    unresolved.truncate(rf.limit);
    let repos = range.as_ref().map(|_| Buckets {
        inside: repo_b.get("inside").map_or(0, BTreeSet::len),
        outside: repo_b.get("outside").map_or(0, BTreeSet::len),
        maybe: repo_b.get("maybe").map_or(0, BTreeSet::len),
        unresolved: repo_b.get("unresolved").map_or(0, BTreeSet::len),
    });
    Ok(RvOut {
        coordinate: coordinate.to_string(),
        range: rf.range.clone(),
        side: range
            .as_ref()
            .map(|_| if rf.outside { "outside" } else { "inside" }.to_string()),
        computed,
        not_computed,
        rows: range.as_ref().map(|_| counts),
        repos,
        total_repos,
        total_repos_use_unknown: total_repos - sure,
        versions,
        versions_total,
        total,
        total_use_unknown,
        total_baselines: all - total,
        truncated: all > rf.limit || unresolved_total > rf.limit,
        hidden,
        results,
        unresolved,
        unresolved_total,
        unresolved_at,
        capped_at,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn r(eco: Ecosystem, s: &str) -> Asked {
        Asked::parse(eco, s).unwrap()
    }

    fn stated(kind: &str, value: Option<&str>, range: &Asked) -> &'static str {
        bucket(kind, value, Settles::AsStated, Rules::Ecosystem, range)
    }

    /// Alternatives of Python that are no one range are each compared.
    #[test]
    fn alternatives_are_in_one_bucket_only_together() {
        let py = Ecosystem::Pypi;
        let range = r(py, ">=2");
        for (value, want) in [
            (">=3 || ^2 || ==2.5", "inside"),
            ("<1 || ==1.5", "outside"),
            (">=1 || ==3.0", "maybe"),
            (">=1 || <3", "maybe"),
            (">=1 || !=5", "maybe"),
            (">=1 || what", "maybe"),
            ("<1 || what", "maybe"),
        ] {
            assert_eq!(stated("range", Some(value), &range), want, "{value}");
        }
    }

    #[test]
    fn three_buckets() {
        let npm = Ecosystem::Npm;
        let rr = r(npm, ">=1.16.0");
        assert_eq!(stated("exact", Some("1.15.0"), &rr), "outside");
        assert_eq!(stated("exact", Some("1.16.0"), &rr), "inside");
        assert_eq!(stated("range", Some("^1.12.0"), &rr), "maybe");
        assert_eq!(stated("range", Some("^2.0.0"), &rr), "inside");
        assert_eq!(stated("range", Some("~1.12.0"), &rr), "outside");
        assert_eq!(stated("range", Some("latest"), &rr), "maybe");
        assert_eq!(stated("unresolved", None, &rr), "unresolved");
        // Go: comparators over v-prefixed versions.
        let go = Ecosystem::Go;
        let gr = r(go, ">=v0.38.0");
        assert_eq!(stated("exact", Some("v0.37.0"), &gr), "outside");
        assert_eq!(stated("exact", Some("v0.38.1"), &gr), "inside");
        assert_eq!(stated("range", Some(">=v0.30.0"), &gr), "maybe");
        assert!(Asked::parse(go, ">=0.38.0 <v0.40.0").is_some());
        // Gradle lower bounds.
        let mvn = Ecosystem::Maven;
        let mr = r(mvn, "[1.16,)");
        assert_eq!(stated("range", Some(">=1.12"), &mr), "maybe");
        assert_eq!(stated("range", Some(">=1.17"), &mr), "inside");
        let below = r(mvn, "[1.0,1.5)");
        assert_eq!(stated("range", Some(">=1.12"), &below), "outside");
        assert_eq!(stated("range", Some(">=1.2, >=x.y"), &mr), "maybe");
        // An exact value the grammar cannot read is never "outside".
        assert_eq!(stated("exact", Some("1.0.0 || 2.0.0"), &rr), "maybe");
    }

    /// The graph of repositories with these files.
    fn graph(repos: &[(&str, &[(&str, &str)])]) -> Connection {
        let mut corpus = crate::Corpus {
            repos: vec![],
            snapshots: vec![],
            repos_without_default_ref: vec![],
            history_unavailable: vec![],
        };
        for (repo, files) in repos {
            let snapshot = crate::model::SnapshotId {
                repo_id: repo.to_string(),
                ref_name: "refs/heads/main".into(),
                commit: format!("c-{repo}"),
            };
            corpus.repos.push(crate::RepoMeta {
                repo_id: repo.to_string(),
                clone_url: format!("https://{repo}.git"),
                ref_commits: vec![snapshot.commit.clone()],
                ref_names: vec![snapshot.ref_name.clone()],
                default_branch: snapshot.ref_name.clone(),
                history: Default::default(),
            });
            let read = crate::snapshot_from_files(&snapshot, files);
            corpus.snapshots.push(read);
        }
        let resolved = crate::resolve::resolve(&mut corpus);
        let mut conn = Connection::open_in_memory().unwrap();
        crate::store::write_conn(&mut conn, &corpus, &resolved, &[]).unwrap();
        conn
    }

    fn ask(conn: &Connection, coordinate: &str, range: &str, vis: &Visible) -> RvOut {
        let filters = RvFilters {
            range: Some(range.to_string()),
            outside: true,
            refs: None,
            scopes: Vec::new(),
            include_lock_only: true,
            include_nonprimary: false,
            by_repo: false,
            limit: 10,
        };
        let c = query::parse_coordinate(coordinate).unwrap();
        resolved_versions(conn, &c, &filters, vis).unwrap()
    }

    /// The bucket of the only value of `coordinate`, for each range.
    fn buckets_in(conn: &Connection, coordinate: &str, ranges: &[&str]) -> Vec<String> {
        let one = |range: &&str| {
            let out = ask(conn, coordinate, range, &Visible::All);
            assert_eq!(out.versions.len(), 1, "{range}");
            out.versions[0].bucket.clone().unwrap()
        };
        ranges.iter().map(one).collect()
    }

    /// The buckets of `coordinate` in a repository with these files, one for
    /// each range.
    fn buckets(files: &[(&str, &str)], coordinate: &str, ranges: &[&str]) -> Vec<String> {
        buckets_in(&graph(&[("h/app", files)]), coordinate, ranges)
    }

    const RANGES: [&str; 4] = [
        "[1.0.0,3.0.0)",
        "[2.5.0,3.0.0)",
        "[1.0.0,2.0.0)",
        "[2.0.0,)",
    ];

    fn csproj(version: &str) -> String {
        format!(
            r#"<Project Sdk="Microsoft.NET.Sdk">
  <PropertyGroup><TargetFramework>net8.0</TargetFramework></PropertyGroup>
  <ItemGroup><PackageReference Include="Acme.Json" Version="{version}" /></ItemGroup>
</Project>"#
        )
    }

    /// `Version="2.0.0"` asks for the lowest published version from 2.0.0 on.
    #[test]
    fn a_nuget_version_without_a_lockfile_is_a_minimum() {
        let of = |files: &[(&str, &str)]| buckets(files, "nuget:acme.json", &RANGES);
        assert_eq!(
            of(&[("App.csproj", &csproj("2.0.0"))]),
            ["maybe", "maybe", "outside", "inside"]
        );
        assert_eq!(
            of(&[("App.csproj", &csproj("[2.0.0]"))]),
            ["inside", "outside", "outside", "inside"]
        );
        let lock = r#"{"version": 1, "dependencies": {"net8.0": {"Acme.Json":
            {"type": "Direct", "requested": "[2.0.0, )", "resolved": "2.0.0"}}}}"#;
        assert_eq!(
            of(&[
                ("App.csproj", &csproj("2.0.0")),
                ("packages.lock.json", lock)
            ]),
            ["inside", "outside", "outside", "inside"]
        );
    }

    /// The `FSharp.Core` that the SDK adds has an open version; one that the
    /// project gives it is a minimum like any other, and a lockfile settles
    /// both.
    #[test]
    fn the_core_library_of_fsharp_is_open_or_a_minimum() {
        let of = |body: &str, lock: Option<&str>| {
            let project = format!(r#"<Project Sdk="Microsoft.NET.Sdk">{body}</Project>"#);
            let mut files = vec![("App.fsproj", project.as_str())];
            files.extend(lock.map(|text| ("packages.lock.json", text)));
            buckets(&files, "nuget:fsharp.core", &RANGES)
        };
        let update =
            r#"<ItemGroup><PackageReference Update="FSharp.Core" Version="2.0.0"/></ItemGroup>"#;
        let property = "<PropertyGroup><FSharpCoreImplicitPackageVersion>2.0.0</FSharpCoreImplicitPackageVersion></PropertyGroup>";
        assert_eq!(of("", None), ["unresolved"; 4]);
        for given in [update, property] {
            assert_eq!(of(given, None), ["maybe", "maybe", "outside", "inside"]);
        }
        let lock = r#"{"version": 1, "dependencies": {"net8.0": {"FSharp.Core":
            {"type": "Direct", "requested": "[2.0.0, )", "resolved": "2.0.0"}}}}"#;
        for given in ["", update, property] {
            assert_eq!(
                of(given, Some(lock)),
                ["inside", "outside", "outside", "inside"]
            );
        }
    }

    /// An override decides over the declaration, and without a lockfile what
    /// comes of it is not known.
    #[test]
    fn an_npm_override_without_a_lockfile_settles_nothing() {
        let of = |rest: &str| {
            let manifest = format!(
                r#"{{"name":"app","version":"1.0.0","dependencies":{{"x":"1.2.0"}}{rest}}}"#
            );
            buckets(
                &[("package.json", &manifest)],
                "npm:x",
                &["^1.0.0", ">=2.0.0"],
            )
        };
        assert_eq!(of(""), ["inside", "outside"]);
        assert_eq!(of(r#","overrides":{"x":"2.0.0"}"#), ["maybe", "maybe"]);
    }

    #[test]
    fn a_maven_service_pack_is_in_the_range_of_its_release() {
        let pom = "<project><modelVersion>4.0.0</modelVersion><groupId>g</groupId>\
            <artifactId>app</artifactId><version>1</version><dependencies><dependency>\
            <groupId>org.acme</groupId><artifactId>a</artifactId><version>1.0.0.SP1</version>\
            </dependency></dependencies></project>";
        assert_eq!(
            buckets(
                &[("pom.xml", pom)],
                "maven:org.acme:a",
                &["[1.0.0,2.0.0)", "(,1.0.0]"]
            ),
            ["inside", "outside"]
        );
    }

    /// A value that has no certain place, and one that is not what is
    /// installed, is `maybe` for every range: never `outside`.
    #[test]
    fn what_cannot_be_told_is_maybe() {
        // In the order, and still not what `<1.0` takes.
        let pypi = r(Ecosystem::Pypi, "<1.0");
        assert_eq!(stated("exact", Some("1.0rc1"), &pypi), "maybe");
        assert_eq!(stated("exact", Some("0.9"), &pypi), "inside");
        assert_eq!(stated("exact", Some("a-commit"), &pypi), "maybe");
        // Read as a range, this would be certainly outside.
        let npm = r(Ecosystem::Npm, ">=3.0.0");
        assert_eq!(stated("range", Some("1.0.0 || 2.0.0"), &npm), "outside");
        assert_eq!(stated("exact", Some("1.0.0 || 2.0.0"), &npm), "maybe");
        for (settles, want) in [(Settles::AsStated, "outside"), (Settles::Replaced, "maybe")] {
            for kind in ["exact", "range"] {
                let got = bucket(kind, Some("1.0.0"), settles, Rules::Ecosystem, &npm);
                assert_eq!(got, want, "{settles:?} {kind}");
            }
        }
    }

    #[test]
    fn a_cargo_patch_without_a_lockfile_settles_nothing() {
        let of = |rest: &str| {
            let manifest = format!(
                "[package]\nname = \"app\"\nversion = \"1.0.0\"\n\
                 [dependencies]\nx = \"=1.2.0\"\n{rest}"
            );
            let files = [("Cargo.toml", manifest.as_str()), ("src/lib.rs", "")];
            buckets(&files, "cargo:x", &["^1", ">=2"])
        };
        assert_eq!(of(""), ["inside", "outside"]);
        let patch = "[patch.crates-io]\nx = { path = \"../x\" }\n";
        assert_eq!(of(patch), ["maybe", "maybe"]);
    }

    fn gradle(version: &str) -> String {
        format!(
            "plugins {{ java }}\ndependencyLocking {{ lockAllConfigurations() }}\n\
             dependencies {{ implementation(\"org.acme:a:{version}\") }}\n"
        )
    }

    const LOCK: &str = "org.acme:a:1.0.0.SP1=compileClasspath,runtimeClasspath\nempty=\n";

    /// Gradle takes `1.0.0` over `1.0.0.SP1`, and `1.5.0-rc` over `1.5`;
    /// Maven has both the other way round.
    #[test]
    fn a_gradle_minimum_goes_by_the_order_of_gradle() {
        let of = |version: &str, range: &str| {
            let files = [("build.gradle.kts", gradle(version))];
            let files = files.each_ref().map(|(p, t)| (*p, t.as_str()));
            buckets(&files, "maven:org.acme:a", &[range]).remove(0)
        };
        assert_eq!(of("1.0.0.SP1", "(,1.0.0]"), "maybe");
        assert_eq!(of("1.0.0.SP1", "(1.0.0,)"), "maybe");
        assert_eq!(of("1.0.0.SP1", "(,0.9]"), "outside");
        assert_eq!(of("1.0.0.SP1", "[0.9,)"), "inside");
        // `1.0.0.0-rc` is above it for Gradle, and below for Maven.
        assert_eq!(of("1.0.0", "(,1.0.0)"), "maybe");
        assert_eq!(of("1.2.1", "(,1.2.1)"), "maybe");
        assert_eq!(of("2.1-1", "(,2.1-1)"), "maybe");
        assert_eq!(of("1.0.1", "(,1.0.0]"), "outside");
        assert_eq!(of("1.5", "(,1.5)"), "maybe");
        assert_eq!(of("1.6", "[1.0,1.5)"), "outside");
        // The upper end of a declared range does not hold.
        assert_eq!(of("[1.0,2.0)", "[3.0,4.0)"), "maybe");
        assert_eq!(of("[1.0,2.0)", "[0.5,2.0)"), "maybe");
        assert_eq!(of("[1.0,2.0)", "(,0.9]"), "outside");
        assert_eq!(of("]1.0,2.0[", "(,0.9]"), "outside");
        assert_eq!(of("]1.0,2.0[", "[3.0,4.0)"), "maybe");
    }

    #[test]
    fn a_locked_gradle_version_needs_both_orders() {
        let script = gradle("1.0.0.SP1");
        let files = [
            ("build.gradle.kts", script.as_str()),
            ("gradle.lockfile", LOCK),
        ];
        let ranges = ["(,1.0.0]", "(,2.0.0]", "[2.0.0,)"];
        assert_eq!(
            buckets(&files, "maven:org.acme:a", &ranges),
            ["maybe", "inside", "outside"]
        );
    }

    /// The filter of dependents and the comparison with what is published
    /// know the tool of the module too.
    #[test]
    fn edges_of_a_gradle_module_need_both_orders() {
        let pom = |name: &str, version: &str, rest: &str| {
            format!(
                "<project><modelVersion>4.0.0</modelVersion><groupId>org.acme</groupId>\
                 <artifactId>{name}</artifactId><version>{version}</version>{rest}</project>"
            )
        };
        let on_a = "<dependencies><dependency><groupId>org.acme</groupId>\
            <artifactId>a</artifactId><version>1.0.0.SP1</version></dependency></dependencies>";
        let (lib, maven) = (pom("a", "1.0.0", ""), pom("m", "1", on_a));
        let script = gradle("1.0.0.SP1");
        let (lib, maven) = ([("pom.xml", lib.as_str())], [("pom.xml", maven.as_str())]);
        let script = [("build.gradle.kts", script.as_str())];
        let c = query::parse_coordinate("maven:org.acme:a").unwrap();
        let some = Visible::Only(["h/g", "h/m", "h/lib"].map(String::from).into());
        for repos in [
            &[
                ("h/g", &script[..]),
                ("h/m", &maven[..]),
                ("h/lib", &lib[..]),
            ][..],
            // A second publisher: what a caller sees is compared anew.
            &[
                ("h/g", &script[..]),
                ("h/m", &maven[..]),
                ("h/lib", &lib[..]),
                ("h/other", &lib[..]),
            ],
        ] {
            let conn = graph(repos);
            let f = query::Filters::default();
            let out = query::dependents(&conn, &c, Some("(,1.0.0]"), &f, &some).unwrap();
            let kept: Vec<_> = out.results.iter().map(|e| e.repo.as_str()).collect();
            assert_eq!((kept, out.hidden.filtered), (vec!["h/g"], 1));
            assert!(out.results[0].version_unknown);
            let out = query::dependents(&conn, &c, None, &f, &some).unwrap();
            let compat = |repo: &str| {
                let e = out.results.iter().find(|e| e.repo == repo).unwrap();
                (e.compat.clone(), e.compat_note.clone().unwrap())
            };
            assert_eq!(compat("h/m").0, "outside");
            let (verdict, note) = compat("h/g");
            assert_eq!(verdict, "unknown");
            assert!(note.contains("Maven and Gradle order it"), "{note}");
        }
    }

    /// All that a script says of a package counts for each of its rows, also
    /// where what a caller sees is compared anew.
    #[test]
    fn an_edge_is_compared_with_all_the_script_says() {
        let pom = |v: &str| {
            format!(
                "<project><modelVersion>4.0.0</modelVersion><groupId>org.acme</groupId>\
                 <artifactId>a</artifactId><version>{v}</version></project>"
            )
        };
        let row = "implementation('org.acme:a:1.4')";
        for (rest, want) in [
            ("", "satisfies"),
            (
                "constraints { implementation('org.acme:a') { version { strictly '1.5' } } }",
                "outside",
            ),
            (
                "constraints { implementation('org.acme:a') { version { reject '1.6' } } }",
                "outside",
            ),
            (
                "constraints { implementation('org.acme:a') { version { reject x } } }",
                "unknown",
            ),
            ("api('org.acme:a:1.5!!')", "outside"),
            ("if (x) { api('org.acme:a:1.5!!') }", "unknown"),
            ("testImplementation('org.acme:a:1.7')", "unknown"),
            (
                "constraints { implementation('org.acme:a:1.5') }",
                "satisfies",
            ),
        ] {
            let script = format!(
                "plugins {{ id 'java-library' }}\ndependencies {{\n  {row}\n  {rest}\n}}\n"
            );
            let (seen, hidden) = (pom("1.6"), pom("1.5"));
            let (app, lib, other) = (
                [("build.gradle", script.as_str())],
                [("pom.xml", seen.as_str())],
                [("pom.xml", hidden.as_str())],
            );
            let one = graph(&[("h/app", &app), ("h/lib", &lib)]);
            let two = graph(&[("h/app", &app), ("h/lib", &lib), ("h/z", &other)]);
            let some = Visible::Only(["h/app", "h/lib"].map(String::from).into());
            for (conn, vis) in [(&one, &Visible::All), (&one, &some), (&two, &some)] {
                let f = query::Filters::default();
                let out = query::dependencies(conn, "h/app", &f, vis).unwrap();
                assert_eq!(out.results[0].compat, want, "{rest}");
            }
        }
    }

    /// A POM that has a package twice, in two versions, settles nothing.
    #[test]
    fn two_declarations_of_a_pom_that_differ_settle_nothing() {
        let dep = |v: &str, more: &str| {
            format!(
                "\n<dependency><groupId>org.acme</groupId><artifactId>a</artifactId>\
                     <version>{v}</version>{more}</dependency>"
            )
        };
        let pom = |name: &str, v: &str, deps: &str| {
            format!(
                "<project><modelVersion>4.0.0</modelVersion><groupId>org.acme</groupId>\
                     <artifactId>{name}</artifactId><version>{v}</version>\
                     <dependencies>{deps}</dependencies></project>"
            )
        };
        let lib = pom("a", "1.6", "");
        for (second, want) in [("1.5", "unknown"), ("1.6", "satisfies")] {
            let twice = dep("1.6", "") + &dep(second, "<classifier>x</classifier>");
            let app = pom("app", "1", &twice);
            let conn = graph(&[
                ("h/app", &[("pom.xml", app.as_str())]),
                ("h/lib", &[("pom.xml", lib.as_str())]),
            ]);
            let f = query::Filters::default();
            let out = query::dependencies(&conn, "h/app", &f, &Visible::All).unwrap();
            let e = &out.results[0];
            assert_eq!(e.compat, want, "{second}");
        }
    }

    /// The same without a build fact, from the rows of the graph.
    #[test]
    fn a_gradle_version_in_the_graph_alone_is_a_minimum() {
        let files = [("build.gradle.kts", gradle("1.5"))];
        let files = files.each_ref().map(|(p, t)| (*p, t.as_str()));
        let conn = graph(&[("h/app", &files)]);
        conn.execute_batch("DELETE FROM bf_fact").unwrap();
        let of = |range: &str| {
            let out = ask(&conn, "maven:org.acme:a", range, &Visible::All);
            assert_eq!(out.results.len() + out.hidden.other_bucket, 1);
            assert!(out.computed);
            out.versions[0].bucket.clone().unwrap()
        };
        assert_eq!(of("[1.6,2)"), "maybe");
        assert_eq!(of("(,1.4]"), "outside");
        assert_eq!(of("[1.4,)"), "inside");
    }

    /// The same with the build facts of another version.
    fn of_another_version(files: &[(&str, &str)]) -> Connection {
        let conn = graph(&[("h/app", files)]);
        conn.execute_batch("UPDATE meta SET value = '18' WHERE key = 'bf_resolver_version'")
            .unwrap();
        conn
    }

    /// A value that a statement gives which need not run is not certain, by
    /// its fact and, when the facts are of another version, by its row.
    #[test]
    fn a_gradle_value_that_need_not_be_set_has_no_side() {
        let of = |more: &str| {
            let script = format!(
                "plugins {{ id 'java' }}\next.v = '1.0'\n{more}\
                 dependencies {{ implementation \"org.acme:a:$v\" }}\n"
            );
            let files = [("build.gradle", script.as_str())];
            let ranges = ["(,0.5]", "[0.5,)"];
            let c = "maven:org.acme:a";
            let now = buckets(&files, c, &ranges);
            (now, buckets_in(&of_another_version(&files), c, &ranges))
        };
        let sure = ["outside", "inside"].map(String::from).to_vec();
        assert_eq!(of(""), (sure.clone(), sure));
        let (now, then) = of("if (project.hasProperty('x')) ext.v = '0.1'\n");
        for got in [now, then] {
            assert!(
                got.iter().all(|b| b == "maybe" || b == "unresolved"),
                "{got:?}"
            );
        }
    }

    /// The same for a version that a BOM gives which comes after a parent from
    /// outside of the repository.
    #[test]
    fn a_maven_version_that_another_bom_may_give_has_no_side() {
        let bom = "<project><groupId>o</groupId><artifactId>bom</artifactId><version>1</version>\
            <packaging>pom</packaging><dependencyManagement><dependencies><dependency>\
            <groupId>org.acme</groupId><artifactId>a</artifactId><version>1.0</version>\
            </dependency></dependencies></dependencyManagement></project>";
        let import = |name: &str| {
            format!(
                "<dependency><groupId>o</groupId><artifactId>{name}</artifactId>\
                 <version>1</version><type>pom</type><scope>import</scope></dependency>"
            )
        };
        let of = |imports: &str| {
            let app = format!(
                "<project><groupId>o</groupId><artifactId>app</artifactId><version>1</version>\
                 <dependencyManagement><dependencies>{imports}</dependencies></dependencyManagement>\
                 <dependencies><dependency><groupId>org.acme</groupId><artifactId>a</artifactId>\
                 </dependency></dependencies></project>"
            );
            let files = [("pom.xml", app.as_str()), ("bom/pom.xml", bom)];
            let conn = graph(&[("h/app", &files)]);
            let out = ask(&conn, "maven:org.acme:a", "[2.0,)", &Visible::All);
            let rows = out.rows.unwrap();
            (rows.outside, rows.maybe + rows.unresolved)
        };
        let sure = of(&import("bom"));
        assert!(sure.0 > 0 && sure.1 == 0, "{sure:?}");
        let (outside, open) = of(&(import("elsewhere") + &import("bom")));
        // The BOM manages the package for itself, and that stays certain.
        assert!(open > 0 && outside < sure.0, "{outside} {open}");
    }

    /// A `replace` gives another module, and only the facts know of it.
    #[test]
    fn a_go_replace_has_no_side_in_either_graph() {
        let of = |more: &str| {
            let text =
                format!("module h/app\ngo 1.22\nrequire example.com/x v1.2.0 // indirect\n{more}");
            let files = [("go.mod", text.as_str())];
            let (c, ranges) = ("go:example.com/x", [">=v2.0.0", ">=v1.0.0"]);
            let now = buckets(&files, c, &ranges);
            (now, buckets_in(&of_another_version(&files), c, &ranges))
        };
        let open = ["maybe"; 2].map(String::from).to_vec();
        let (now, then) = of("");
        assert_eq!(now[1], "inside");
        assert_eq!(then, open);
        let replaced = of("replace example.com/x => example.com/y v3.0.0\n");
        assert_eq!(replaced, (open.clone(), open));
    }

    /// The facts of one repository go by the rules of its tool too, in every
    /// slot.
    #[test]
    fn build_facts_of_a_gradle_module_are_a_minimum() {
        let pom = "<project><modelVersion>4.0.0</modelVersion><groupId>g</groupId>\
            <artifactId>app</artifactId><version>1</version><dependencies><dependency>\
            <groupId>org.acme</groupId><artifactId>a</artifactId><version>1.2.1</version>\
            </dependency></dependencies></project>";
        let script = gradle("1.2.1");
        let conn = graph(&[
            ("h/g", &[("build.gradle.kts", script.as_str())]),
            ("h/m", &[("pom.xml", pom)]),
        ]);
        let ff = FactFilters {
            module: None,
            coordinate: None,
            scopes: Vec::new(),
            include_lock_only: true,
            include_nonprimary: true,
            limit: 10,
        };
        let of = |repo: &str, range: &str| {
            let out = build_facts(&conn, repo, "refs/heads/main", &ff, &Visible::All).unwrap();
            let asked = r(Ecosystem::Maven, range);
            let one = &out.results[..];
            assert_eq!(one.len(), 1);
            one[0].build.bucket(&asked)
        };
        for (range, in_gradle, in_maven) in [
            ("(,1.2.1)", "maybe", "outside"),
            ("[1.3,2)", "maybe", "outside"),
            ("[1.2.1,2)", "maybe", "inside"),
            ("(,1.2.0]", "outside", "outside"),
        ] {
            assert_eq!(of("h/g", range), in_gradle, "{range}");
            assert_eq!(of("h/m", range), in_maven, "{range}");
        }
    }

    /// Without a build fact an npm or Cargo declaration is still settled when
    /// the graph has the facts of this version, which would name an override.
    #[test]
    fn an_npm_or_cargo_row_without_a_fact_is_settled() {
        let npm = r#"{"name":"a","version":"1.0.0","dependencies":{"x":"1.2.0"}}"#;
        let cargo = "[package]\nname = \"app\"\nversion = \"1.0.0\"\n\
                     [dependencies]\nx = \"=1.2.0\"\n";
        for (files, coordinate) in [
            (&[("package.json", npm)][..], "npm:x"),
            (&[("Cargo.toml", cargo), ("src/lib.rs", "")][..], "cargo:x"),
        ] {
            let conn = graph(&[("h/app", files)]);
            conn.execute_batch("DELETE FROM bf_fact").unwrap();
            let got = buckets_in(&conn, coordinate, &["^1.0.0", ">=2.0.0"]);
            assert_eq!(got, ["inside", "outside"], "{coordinate}");
            conn.execute_batch("DELETE FROM meta WHERE key = 'bf_resolver_version'")
                .unwrap();
            let got = buckets_in(&conn, coordinate, &["^1.0.0", ">=2.0.0"]);
            assert_eq!(got, ["maybe", "maybe"], "{coordinate}");
        }
    }

    /// More groups than are listed: the total counts all of them, and those
    /// with as many rows come by value, kind and bucket.
    #[test]
    fn version_groups_are_counted_before_the_cut_and_have_one_order() {
        let manifest = |version: &str, rest: &str| {
            format!(r#"{{"name":"a","version":"1.0.0","dependencies":{{"x":"{version}"}}{rest}}}"#)
        };
        let overridden = r#","overrides":{"x":"9.0.0"}"#;
        let mut texts: Vec<(String, String)> = (10..68)
            .map(|n| (format!("h/r{n}"), manifest(&format!("1.{n}.0"), "")))
            .collect();
        // The same value again, where an override may replace it.
        texts.push(("h/s".into(), manifest("1.10.0", overridden)));
        for turned in [false, true] {
            if turned {
                texts.reverse();
            }
            let files: Vec<[(&str, &str); 1]> = texts
                .iter()
                .map(|(_, t)| [("package.json", t.as_str())])
                .collect();
            let repos: Vec<(&str, &[(&str, &str)])> = texts
                .iter()
                .zip(&files)
                .map(|((repo, _), f)| (repo.as_str(), &f[..]))
                .collect();
            let out = ask(&graph(&repos), "npm:x", ">=2.0.0", &Visible::All);
            assert_eq!((out.versions.len(), out.versions_total), (50, 59));
            let got: Vec<(&str, &str)> = out
                .versions
                .iter()
                .map(|g| (g.value.as_str(), g.bucket.as_deref().unwrap()))
                .collect();
            assert_eq!(
                got[..3],
                [
                    ("1.10.0", "outside"),
                    ("1.10.0", "maybe"),
                    ("1.11.0", "outside")
                ]
            );
            assert!(got.is_sorted_by_key(|(value, _)| *value), "{got:?}");
        }
    }

    /// One value, `outside` in one repository and `maybe` in another: two
    /// groups, whose counts add up to those of the buckets.
    #[test]
    fn a_group_of_versions_has_one_bucket() {
        let plain = r#"{"name":"a","version":"1.0.0","dependencies":{"x":"1.2.0"}}"#;
        let overridden = r#"{"name":"b","version":"1.0.0","dependencies":{"x":"1.2.0"},
            "overrides":{"x":"2.0.0"}}"#;
        let (plain, overridden) = ([("package.json", plain)], [("package.json", overridden)]);
        for order in [
            [
                ("h/a", &plain[..]),
                ("h/b", &overridden[..]),
                ("h/c", &plain[..]),
            ],
            [
                ("h/a", &overridden[..]),
                ("h/b", &plain[..]),
                ("h/c", &plain[..]),
            ],
        ] {
            let out = ask(&graph(&order), "npm:x", ">=2.0.0", &Visible::All);
            let groups: Vec<(&str, &str, usize, usize)> = out
                .versions
                .iter()
                .map(|g| {
                    (
                        g.value.as_str(),
                        g.bucket.as_deref().unwrap(),
                        g.rows,
                        g.repos,
                    )
                })
                .collect();
            assert_eq!(
                groups,
                [("1.2.0", "outside", 2, 2), ("1.2.0", "maybe", 1, 1)]
            );
            assert_eq!(out.versions_total, 2);
            let rows = out.rows.unwrap();
            assert_eq!((rows.outside, rows.maybe), (2, 1));
        }
    }

    /// The build facts of another version are not served, and every caller is
    /// told so in the same words.
    #[test]
    fn build_facts_of_another_version_are_not_computed() {
        let manifest = r#"{"name":"a","version":"1.0.0","dependencies":{"x":"1.2.0"}}"#;
        let files = [("package.json", manifest)];
        let conn = graph(&[("h/a", &files), ("h/b", &files)]);
        let one = Visible::Refs(HashSet::from([(
            "h/a".to_string(),
            "refs/heads/main".to_string(),
        )]));
        let ff = FactFilters {
            module: None,
            coordinate: None,
            scopes: Vec::new(),
            include_lock_only: true,
            include_nonprimary: true,
            limit: 10,
        };
        let main = "refs/heads/main";
        let facts = |vis: &Visible| build_facts(&conn, "h/a", main, &ff, vis).unwrap();
        assert_eq!((facts(&one).not_computed, facts(&one).total), (None, 1));
        let out = ask(&conn, "npm:x", ">=2.0.0", &one);
        assert_eq!((out.not_computed, out.rows.unwrap().outside), (None, 1));
        for (sql, why) in [
            (
                "UPDATE meta SET value = '5' WHERE key = 'bf_resolver_version'",
                super::super::store::OTHER_BUILD_FACTS,
            ),
            (
                "UPDATE meta SET value = '700' WHERE key = 'bf_resolver_version'",
                super::super::store::OTHER_BUILD_FACTS,
            ),
            (
                "DELETE FROM meta WHERE key = 'bf_resolver_version'",
                super::super::store::NO_BUILD_FACTS,
            ),
        ] {
            conn.execute_batch(sql).unwrap();
            assert!(why.contains("build it again"));
            for vis in [&Visible::All, &one] {
                let f = facts(vis);
                assert_eq!((f.computed, f.not_computed, f.total), (false, Some(why), 0));
                let m = snapshot_model(&conn, "h/a", main, vis).unwrap().unwrap();
                assert_eq!((m.computed, m.not_computed), (false, Some(why)));
                // An override would not be seen now.
                let out = ask(&conn, "npm:x", ">=2.0.0", vis);
                assert_eq!((out.computed, out.not_computed), (false, Some(why)));
                let rows = out.rows.unwrap();
                assert_eq!((rows.outside, rows.maybe), (0, out.total_repos));
            }
        }
    }

    /// Every query that shows an edge, and the count of what is not read, go
    /// without the build facts of another version.
    #[test]
    fn each_query_goes_without_the_facts_of_another_version() {
        use crate::facts::indirect;
        let lib = r#"{"name":"lib","version":"2.0.0"}"#;
        let app = r#"{"name":"app","version":"1.0.0","dependencies":{"lib":"1.2.0"}}"#;
        let go_mod = "module example.com/m\n\ngo 1.21\n\nrequire example.com/x v1.2.0\n";
        let conn = graph(&[
            ("h/lib", &[("package.json", lib)]),
            ("h/app", &[("package.json", app)]),
            ("h/go", &[("go.mod", go_mod)]),
        ]);
        let some = Visible::Only(["h/app", "h/lib", "h/go"].map(String::from).into());
        let refs = Visible::Refs(HashSet::from(
            ["h/app", "h/lib", "h/go"].map(|r| (r.to_string(), "refs/heads/main".to_string())),
        ));
        let row: i64 = conn
            .query_row(
                "SELECT dependency_id FROM bf_fact WHERE dependency_id IS NOT NULL LIMIT 1",
                [],
                |r| r.get(0),
            )
            .unwrap();
        let edges = |vis: &Visible| {
            let f = query::Filters::default();
            let c = query::parse_coordinate("npm:lib").unwrap();
            let up = query::dependents(&conn, &c, None, &f, vis).unwrap().results;
            let down = query::dependencies(&conn, "h/app", &f, vis)
                .unwrap()
                .results;
            assert_eq!((up.len(), down.len()), (1, 1));
            [up, down].map(|mut e| {
                let e = e.remove(0);
                (e.resolved.is_some(), e.compat, e.compat_note)
            })
        };
        let unread = |vis: &Visible| {
            let q = indirect::Query {
                ecosystem: Some(Ecosystem::Go),
                refs: None,
                module: None,
                include_nonprimary: true,
            };
            indirect::unread(&conn, &q, vis).unwrap().modules
        };
        let views = [&Visible::All, &some, &refs];
        for vis in views {
            for (resolved, compat, _) in edges(vis) {
                assert_eq!((resolved, compat.as_str()), (true, "outside"));
            }
            assert!(edge_resolved(&conn, row, vis).unwrap().is_some());
            assert_eq!(unread(vis), 0);
        }
        for (sql, why) in [
            (
                "UPDATE meta SET value = '5' WHERE key = 'bf_resolver_version'",
                query::COMPAT_OF_ANOTHER_VERSION,
            ),
            (
                "DELETE FROM meta WHERE key = 'bf_resolver_version'",
                query::COMPAT_OF_NO_VERSION,
            ),
        ] {
            conn.execute_batch(sql).unwrap();
            for vis in views {
                for edge in edges(vis) {
                    assert_eq!(edge, (false, "unknown".into(), Some(why.into())));
                }
                assert!(edge_resolved(&conn, row, vis).unwrap().is_none());
                assert_eq!(unread(vis), 1);
            }
        }
    }
}
