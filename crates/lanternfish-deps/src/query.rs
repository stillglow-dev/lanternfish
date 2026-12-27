//! The five agent queries over a built graph (design §7).
//!
//! Every query:
//! - takes a [`Visible`] set and removes invisible facts *before*
//!   counting, ranking or traversal. Visibility is per repo, or per
//!   `(repo, ref)` (D18: an edge is an occurrence of its manifest at
//!   `(repo, ref, path)`): a dependency row is visible when its snapshot's
//!   `(repo, ref)` is, and a publisher when the `(repo, ref)` of its
//!   publishing snapshot is. A resolution that points at an invisible
//!   publisher is reported as `external`, so a private publisher never
//!   leaks;
//! - folds the per-fact rows into one entry per (module, coordinate) while
//!   keeping every fact's citation (`repo@ref:path#Lline`);
//! - is bounded: `limit` entries, with `total` and `truncated` so an agent
//!   knows there is more, and `hidden` counts for what a default filter
//!   left out.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque};

use anyhow::{Result, bail};
use rusqlite::{Connection, OptionalExtension, Row, params};
use serde::Serialize;

use crate::model::{
    Coordinate, Ecosystem, SDK_BASELINE, Scope, canonical_git_url, is_of_sdk, publish_unknown,
};
use crate::python_dotnet::{has_place, is_left_out};
use crate::resolve::ForkClusters;
use crate::version::{Asked, Rules};

/// What a caller may see. `All` is the CLI default; an MCP server passes
/// the caller's grants, as repos or as `(repo, ref)` pairs (`VR(P)`).
#[derive(Debug, Clone, Default)]
pub enum Visible {
    /// Every repo and ref.
    #[default]
    All,
    /// Every ref of these repo ids.
    Only(HashSet<String>),
    /// Only these `(repo id, full ref name)` pairs.
    Refs(HashSet<(String, String)>),
}

impl Visible {
    /// Whether some ref of `repo` may be shown (the repo itself is known to
    /// the caller).
    pub fn sees(&self, repo: &str) -> bool {
        match self {
            Visible::All => true,
            Visible::Only(s) => s.contains(repo),
            Visible::Refs(s) => s.iter().any(|(r, _)| r == repo),
        }
    }

    /// Whether facts of `repo` at `ref_name` may be shown.
    pub fn sees_ref(&self, repo: &str, ref_name: &str) -> bool {
        match self {
            Visible::All => true,
            Visible::Only(s) => s.contains(repo),
            Visible::Refs(s) => s.contains(&(repo.to_string(), ref_name.to_string())),
        }
    }
}

/// Whether the publisher `repo` that dependency row `dep_id` resolves to is
/// visible: per `(repo, ref)` of its publishing snapshot (the cross-repo
/// target module, or the row's `dep_candidate` entries for an ambiguous
/// row) when visibility is per ref, else per repo. A target with no
/// recorded publishing snapshot (a git URL with no publication) falls back
/// to the repo.
fn target_visible(conn: &Connection, dep_id: i64, repo: &str, vis: &Visible) -> Result<bool> {
    if !matches!(vis, Visible::Refs(_)) {
        return Ok(vis.sees(repo));
    }
    let mut st = conn.prepare_cached(
        "SELECT s.ref_name FROM dependency d LEFT JOIN module m ON m.id = d.res_module_id
           LEFT JOIN snapshot s ON s.id = m.snapshot_id
          WHERE d.id = ?1 AND d.res_kind = 'cross-repo' AND d.res_repo_id = ?2
         UNION ALL
         SELECT s.ref_name FROM dep_candidate c LEFT JOIN module m ON m.id = c.module_id
           LEFT JOIN snapshot s ON s.id = m.snapshot_id
          WHERE c.dependency_id = ?1 AND c.repo_id = ?2",
    )?;
    let refs: Vec<Option<String>> = st
        .query_map(params![dep_id, repo], |r| r.get(0))?
        .collect::<rusqlite::Result<_>>()?;
    if refs.is_empty() || refs.iter().any(Option::is_none) {
        return Ok(vis.sees(repo));
    }
    Ok(refs.iter().flatten().any(|rf| vis.sees_ref(repo, rf)))
}

/// `repo@ref:path#Lline`.
pub fn cite(repo: &str, ref_name: &str, path: &str, line: Option<u32>) -> String {
    let r = ref_name.strip_prefix("refs/heads/").unwrap_or(ref_name);
    match line {
        Some(l) => format!("{repo}@{r}:{path}#L{l}"),
        None => format!("{repo}@{r}:{path}"),
    }
}

/// Rank of a scope for ordering (runtime-relevant first).
pub fn scope_rank(s: &str) -> u8 {
    match s {
        "compile" => 0,
        "runtime" => 1,
        "provided" => 2,
        "peer" => 3,
        "build" => 4,
        "optional" => 5,
        "import" => 6,
        "test" => 7,
        "dev" => 8,
        "build-plugin" => 9,
        "other" => 10,
        _ => 11,
    }
}

fn kind_rank(k: &str) -> u8 {
    match k {
        "cross-repo" => 0,
        "ambiguous" => 1,
        "unresolved" => 2,
        "external" => 3,
        "internal-resolved" => 4,
        _ => 5,
    }
}

/// Parse `<ecosystem>:<name>`; Maven names keep their own `:`.
pub fn parse_coordinate(s: &str) -> Result<Coordinate> {
    let Some((eco, name)) = s.split_once(':') else {
        bail!("coordinate must be <ecosystem>:<name>, got {s:?}");
    };
    let eco: Ecosystem = eco.parse().map_err(anyhow::Error::msg)?;
    if name.trim().is_empty() {
        bail!("empty package name in {s:?}");
    }
    Ok(Coordinate::new(eco, name))
}

/// [`parse_coordinate`] for a question to the graph: a package of an
/// ecosystem that no parser reads is refused, since "no row" would read as
/// "not used".
pub fn parse_asked(s: &str) -> Result<Coordinate> {
    let c = parse_coordinate(s)?;
    if c.ecosystem == Ecosystem::Bazel {
        bail!("Bazel files are not read, so the graph has nothing on {s:?}");
    }
    Ok(c)
}

/// One dependency fact joined with its module and snapshot.
#[derive(Debug, Clone)]
pub(crate) struct DepRow {
    pub(crate) id: i64,
    pub(crate) repo: String,
    pub(crate) ref_name: String,
    pub(crate) module_id: i64,
    pub(crate) manifest_path: String,
    pub(crate) module_path: String,
    pub(crate) module_name: Option<String>,
    pub(crate) role: String,
    pub(crate) ecosystem: String,
    pub(crate) name: String,
    pub(crate) constraint_raw: Option<String>,
    pub(crate) constraint_parsed: Option<bool>,
    pub(crate) locked: Option<String>,
    pub(crate) scope: String,
    pub(crate) source: String,
    pub(crate) lock_only: bool,
    pub(crate) res_kind: String,
    pub(crate) res_repo: Option<String>,
    pub(crate) res_manifest: Option<String>,
    pub(crate) res_reason: Option<String>,
    pub(crate) compat: String,
    pub(crate) compat_note: Option<String>,
    pub(crate) path: String,
    pub(crate) line: Option<u32>,
    /// Stored `published_{form,how,why}` (NULL on a v2 graph).
    pub(crate) published: StoredPublished,
    /// Whether the module has it at all needs evaluation.
    pub(crate) use_unknown: bool,
}

const DEP_SELECT: &str =
    "SELECT d.id, s.repo_id, s.ref_name, m.id, m.manifest_path, m.name, m.role,
    d.ecosystem, d.name, d.constraint_raw, d.constraint_parsed, d.locked_version, d.scope, d.source,
    d.lock_only, d.res_kind, d.res_repo_id, d.res_manifest_path, d.res_reason, d.compat,
    d.compat_note, d.path, d.line, m.path";
const DEP_FROM: &str =
    "FROM dependency d JOIN module m ON m.id = d.module_id JOIN snapshot s ON s.id = d.snapshot_id";

/// Stored `published_{form,how,why}` of one row.
pub(crate) type StoredPublished = (Option<String>, Option<String>, Option<String>);

/// The `published_{form,how,why}` columns, or NULLs on a v2 graph.
fn published_cols(conn: &Connection, alias: &str) -> Result<String> {
    Ok(if crate::store::has_published_form(conn)? {
        format!("{alias}.published_form, {alias}.published_how, {alias}.published_why")
    } else {
        "NULL, NULL, NULL".to_string()
    })
}

/// The column that says whether a row is one of `use_unknown`, or 0 on a graph
/// without that table.
fn use_unknown_col(conn: &Connection, alias: &str) -> Result<String> {
    Ok(if crate::store::has_use_unknown(conn)? {
        format!("EXISTS (SELECT 1 FROM use_unknown u WHERE u.dependency_id = {alias}.id)")
    } else {
        "0".to_string()
    })
}

/// Scopes whose rows carry a published form (`Scope::publishable`).
fn publishable_scope(scope: &str) -> bool {
    matches!(
        scope,
        "compile" | "runtime" | "provided" | "optional" | "peer" | "import"
    )
}

/// A published-form verdict as the caller sees it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PubVerdict {
    /// confirmed | differs | unchecked.
    pub form: String,
    /// bundled | dropped | rescoped.
    pub how: Option<String>,
    /// Machine reason.
    pub why: Option<String>,
}

/// Rank of a form for "worst of": differs < unchecked < confirmed.
pub fn form_rank(form: &str) -> u8 {
    match form {
        "differs" => 0,
        "unchecked" => 1,
        "confirmed" => 2,
        _ => 1,
    }
}

/// The stored verdict of dependency row `dep_id`, masked for `vis` (§7.4):
/// for any caller but [`Visible::All`], a verdict with a basis (it rests
/// on a POM of another snapshot) is reported exactly as a parent outside
/// the corpus is (`unchecked` / `external_parent`). On a v2 graph, and on one
/// whose build facts are not of this version, every publishable row is
/// `unchecked` / `not_computed`: the rules of the published form belong to the
/// resolver version too.
pub(crate) fn masked_published(
    conn: &Connection,
    dep_id: i64,
    scope: &str,
    stored: &StoredPublished,
    vis: &Visible,
) -> Result<Option<PubVerdict>> {
    use crate::model::published_why as why;
    if !crate::store::has_published_form(conn)? || !crate::facts::store::has_build_facts(conn) {
        return Ok(publishable_scope(scope).then(|| PubVerdict {
            form: "unchecked".into(),
            how: None,
            why: Some(why::NOT_COMPUTED.into()),
        }));
    }
    let Some(form) = &stored.0 else {
        return Ok(None);
    };
    if !matches!(vis, Visible::All) {
        // Any basis at all, not only a hidden one: which corpus POM a
        // parent lookup lands on (or whether it is ambiguous) depends on
        // every candidate in the corpus, hidden ones included, so even a
        // fully visible basis can differ from the caller's hidden-is-absent
        // corpus. Whether the chain leaves the row's own snapshot depends on
        // that snapshot alone, so this rule is a function of visible facts.
        // TODO(serving-incremental §7.4): re-resolve per caller from stored
        // per-candidate verdicts, so a restricted caller can get
        // `confirmed` / `differs` through a visible corpus parent.
        let mut st =
            conn.prepare_cached("SELECT 1 FROM published_basis WHERE dependency_id = ?1 LIMIT 1")?;
        if st.exists(params![dep_id])? {
            return Ok(Some(PubVerdict {
                form: "unchecked".into(),
                how: None,
                why: Some(why::EXTERNAL_PARENT.into()),
            }));
        }
    }
    if stored.2.as_deref() == Some(why::PACKAGE_METADATA_UNKNOWN)
        && crate::store::has_nuget_dev(conn)?
    {
        if let Some(v) = settle_dev(conn, dep_id, vis)? {
            return Ok(Some(v));
        }
    }
    Ok(Some(PubVerdict {
        form: form.clone(),
        how: stored.1.clone(),
        why: stored.2.clone(),
    }))
}

/// A NuGet reference row stored as `unchecked` / `package_metadata_unknown`
/// (agent-tools §5.2), settled for this caller: over the publishers of its
/// target **the caller can see** (1 to [`crate::facts::MAX_TIES`]), all
/// not development dependencies gives the stored `if_not_dev` verdict, all
/// development dependencies gives `differs` / `dropped` /
/// `development_dependency`; anything else (none visible, too many,
/// disagreement, a non-literal flag) leaves it unknown (`None`). A hidden
/// publisher is never read, so it reads exactly as an absent one.
fn settle_dev(conn: &Connection, dep_id: i64, vis: &Visible) -> Result<Option<PubVerdict>> {
    use crate::model::published_why as why;
    let pending: Option<(String, Option<String>, Option<String>)> = conn
        .prepare_cached("SELECT form, how, why FROM published_if_not_dev WHERE dependency_id = ?1")?
        .query_row(params![dep_id], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
        .optional()?;
    let Some(pending) = pending else {
        return Ok(None);
    };
    let (kind, res_module): (String, Option<i64>) = conn
        .prepare_cached("SELECT res_kind, res_module_id FROM dependency WHERE id = ?1")?
        .query_row(params![dep_id], |r| Ok((r.get(0)?, r.get(1)?)))?;
    let modules: Vec<i64> = match kind.as_str() {
        "internal-resolved" | "cross-repo" => res_module.into_iter().collect(),
        "ambiguous" => conn
            .prepare_cached(
                "SELECT module_id FROM dep_candidate WHERE dependency_id = ?1 AND module_id IS NOT NULL ORDER BY rank",
            )?
            .query_map(params![dep_id], |r| r.get(0))?
            .collect::<rusqlite::Result<_>>()?,
        _ => Vec::new(),
    };
    let mut devs: Vec<Option<i64>> = Vec::new();
    let mut st = conn.prepare_cached(
        "SELECT s.repo_id, s.ref_name, n.dev
           FROM module m JOIN snapshot s ON s.id = m.snapshot_id
           LEFT JOIN nuget_dev_dependency n ON n.module_id = m.id
          WHERE m.id = ?1",
    )?;
    for m in modules {
        let row: Option<(String, String, Option<i64>)> = st
            .query_row(params![m], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
            .optional()?;
        if let Some((repo, rf, dev)) = row {
            if vis.sees_ref(&repo, &rf) {
                devs.push(dev);
            }
        }
    }
    if devs.is_empty() || devs.len() > crate::facts::MAX_TIES {
        return Ok(None);
    }
    Ok(if devs.iter().all(|d| *d == Some(0)) {
        Some(PubVerdict {
            form: pending.0,
            how: pending.1,
            why: pending.2,
        })
    } else if devs.iter().all(|d| *d == Some(1)) {
        Some(PubVerdict {
            form: "differs".into(),
            how: Some("dropped".into()),
            why: Some(why::DEVELOPMENT_DEPENDENCY.into()),
        })
    } else {
        None
    })
}

fn dep_row(r: &Row<'_>) -> rusqlite::Result<DepRow> {
    Ok(DepRow {
        id: r.get(0)?,
        repo: r.get(1)?,
        ref_name: r.get(2)?,
        module_id: r.get(3)?,
        manifest_path: r.get(4)?,
        module_name: r.get(5)?,
        role: r.get(6)?,
        ecosystem: r.get(7)?,
        name: r.get(8)?,
        constraint_raw: r.get(9)?,
        constraint_parsed: r.get(10)?,
        locked: r.get(11)?,
        scope: r.get(12)?,
        source: r.get(13)?,
        lock_only: r.get(14)?,
        res_kind: r.get(15)?,
        res_repo: r.get(16)?,
        res_manifest: r.get(17)?,
        res_reason: r.get(18)?,
        compat: r.get(19)?,
        compat_note: r.get(20)?,
        path: r.get(21)?,
        line: r.get(22)?,
        module_path: r.get(23)?,
        published: (r.get(24)?, r.get(25)?, r.get(26)?),
        use_unknown: r.get(27)?,
    })
}

pub(crate) fn dep_rows(
    conn: &Connection,
    where_sql: &str,
    p: &[&dyn rusqlite::ToSql],
) -> Result<Vec<DepRow>> {
    let cols = published_cols(conn, "d")?;
    let unknown = use_unknown_col(conn, "d")?;
    let sql = format!("{DEP_SELECT}, {cols}, {unknown} {DEP_FROM} WHERE {where_sql} ORDER BY d.id");
    let mut st = conn.prepare(&sql)?;
    let rows = st.query_map(p, dep_row)?;
    Ok(rows.collect::<rusqlite::Result<_>>()?)
}

/// A publisher candidate, as shown to agents.
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct CandidateOut {
    /// Source repo.
    pub repo: String,
    /// Publishing module's manifest.
    pub manifest_path: String,
    /// Published version at the branch HEAD.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub version: Option<String>,
    /// exact | inferred.
    pub confidence: String,
    /// Non-upstream member of a fork cluster.
    pub is_fork: bool,
    /// Where the publication is declared.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cite: Option<String>,
}

/// The fork clusters as `vis` sees them (R44): recomputed by
/// [`ForkClusters::detect`] over only the pinned refs `vis` admits, so a
/// ref the caller cannot see never moves the upstream, `is_fork` or a
/// cluster. [`Visible::All`] reads the stored clusters, which are the same
/// computation over every ref. A graph without the per-ref inputs
/// ([`crate::store::has_fork_refs`]) gives a scoped caller no clusters at
/// all: no candidate is a fork and candidates rank by confidence and id.
pub(crate) fn fork_view(conn: &Connection, vis: &Visible) -> Result<ForkClusters> {
    if matches!(vis, Visible::All) {
        let mut st = conn
            .prepare_cached("SELECT cluster, repo_id FROM fork_cluster ORDER BY cluster, rank")?;
        let mut clusters: BTreeMap<i64, Vec<String>> = BTreeMap::new();
        for r in st.query_map([], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?)))? {
            let (c, repo) = r?;
            clusters.entry(c).or_default().push(repo);
        }
        return Ok(ForkClusters::from_clusters(
            clusters.into_values().collect(),
        ));
    }
    if !crate::store::has_fork_refs(conn)? {
        // TODO(R44): this is silent: a scoped caller on a graph built
        // before R44 is not told that fork ranking is off. Disclose it
        // (an envelope note) or refuse such graphs for scoped callers.
        return Ok(ForkClusters::default());
    }
    let mut metas: BTreeMap<String, crate::RepoMeta> = BTreeMap::new();
    let mut st = conn.prepare_cached(
        "SELECT repo_id, default_branch, first_parent_root FROM fork_repo ORDER BY repo_id",
    )?;
    for r in st.query_map([], |r| {
        Ok((
            r.get::<_, String>(0)?,
            r.get::<_, String>(1)?,
            r.get::<_, Option<String>>(2)?,
        ))
    })? {
        let (repo, default_branch, root) = r?;
        metas.insert(
            repo.clone(),
            crate::RepoMeta {
                repo_id: repo,
                clone_url: String::new(),
                ref_commits: Vec::new(),
                ref_names: Vec::new(),
                default_branch,
                history: crate::History {
                    first_parent_root: root,
                    ..crate::History::default()
                },
            },
        );
    }
    let mut st = conn.prepare_cached(
        "SELECT repo_id, ref_name, commit_id, tag_time FROM fork_ref ORDER BY repo_id, seq",
    )?;
    for r in st.query_map([], |r| {
        Ok((
            r.get::<_, String>(0)?,
            r.get::<_, String>(1)?,
            r.get::<_, String>(2)?,
            r.get::<_, Option<i64>>(3)?,
        ))
    })? {
        let (repo, name, commit, time) = r?;
        if let Some(m) = metas.get_mut(&repo) {
            if let Some(t) = time {
                m.history.tag_times.insert(name.clone(), t);
            }
            m.ref_names.push(name);
            m.ref_commits.push(commit);
        }
    }
    let visible: Vec<crate::RepoMeta> = metas
        .values()
        .filter_map(|m| m.visible(|n| vis.sees_ref(&m.repo_id, n)))
        .collect();
    Ok(ForkClusters::detect(&visible))
}

/// [`fork_view`], computed at most once per answer and only when a row
/// needs it.
pub(crate) struct Forks<'a> {
    conn: &'a Connection,
    vis: &'a Visible,
    cell: std::cell::OnceCell<ForkClusters>,
}

impl<'a> Forks<'a> {
    pub(crate) fn new(conn: &'a Connection, vis: &'a Visible) -> Self {
        Forks {
            conn,
            vis,
            cell: std::cell::OnceCell::new(),
        }
    }

    fn get(&self) -> Result<&ForkClusters> {
        if let Some(f) = self.cell.get() {
            return Ok(f);
        }
        let f = fork_view(self.conn, self.vis)?;
        Ok(self.cell.get_or_init(|| f))
    }
}

/// The visible candidates of row `dep_id`, best first. With `forks`,
/// `is_fork` and the order follow the caller's fork view (non-fork
/// upstream, exact, repo id, as [`crate::resolve::rank_candidates`]);
/// without it (a caller that only counts them) they are as stored.
fn candidates_of(
    conn: &Connection,
    dep_id: i64,
    vis: &Visible,
    forks: Option<&Forks>,
) -> Result<Vec<CandidateOut>> {
    // Each candidate cites the publication of the dependency's coordinate in
    // the candidate module (the first one, if a module repeats it).
    let mut st = conn.prepare_cached(
        "SELECT c.repo_id, c.manifest_path, c.version, c.confidence, c.is_fork,
                (SELECT s.ref_name || char(31) || p.path || char(31) || IFNULL(p.line, '')
                   FROM publication p JOIN snapshot s ON s.id = p.snapshot_id
                  WHERE p.module_id = c.module_id AND p.ecosystem = d.ecosystem AND p.name = d.name
                  ORDER BY p.id LIMIT 1),
                (SELECT s.ref_name FROM module m JOIN snapshot s ON s.id = m.snapshot_id
                  WHERE m.id = c.module_id)
           FROM dep_candidate c JOIN dependency d ON d.id = c.dependency_id
          WHERE c.dependency_id = ?1 ORDER BY c.rank",
    )?;
    let rows = st.query_map(params![dep_id], |r| {
        let repo: String = r.get(0)?;
        let publisher_ref: Option<String> = r.get(6)?;
        let seen = match &publisher_ref {
            Some(rf) => vis.sees_ref(&repo, rf),
            None => vis.sees(&repo),
        };
        let at: Option<String> = r.get(5)?;
        let cite = at.and_then(|a| {
            let mut it = a.split('\u{1f}');
            let (ref_name, path, line) = (it.next()?, it.next()?, it.next()?);
            Some(cite(&repo, ref_name, path, line.parse().ok()))
        });
        Ok((
            seen,
            CandidateOut {
                repo,
                manifest_path: r.get(1)?,
                version: r.get(2)?,
                confidence: r.get(3)?,
                is_fork: r.get(4)?,
                cite,
            },
        ))
    })?;
    let mut out: Vec<CandidateOut> = rows
        .collect::<rusqlite::Result<Vec<_>>>()?
        .into_iter()
        .filter_map(|(seen, c)| seen.then_some(c))
        .collect();
    // Only with two or more visible candidates are `is_fork` and the order
    // shown; stored ambiguity depends on hidden publishers, so a smaller
    // answer must not cost a fork view either (R44: no timing class).
    if let Some(forks) = forks.filter(|_| out.len() > 1) {
        let fc = forks.get()?;
        for c in &mut out {
            c.is_fork = fc.is_fork(&c.repo);
        }
        // Stable: equal keys keep the stored order.
        out.sort_by(|a, b| {
            a.is_fork
                .cmp(&b.is_fork)
                .then_with(|| (a.confidence != "exact").cmp(&(b.confidence != "exact")))
                .then_with(|| a.repo.cmp(&b.repo))
        });
    }
    Ok(out)
}

/// How an edge resolved, after visibility masking.
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct ResolutionOut {
    /// internal-resolved | cross-repo | external | unresolved | ambiguous.
    pub kind: String,
    /// Source repo (internal / cross-repo).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub repo: Option<String>,
    /// Source module's manifest.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub manifest_path: Option<String>,
    /// Why it is unresolved, or why a git-submodule edge is external.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    /// Ambiguous publishers, best first.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub candidates: Vec<CandidateOut>,
}

/// The row's resolution as `vis` sees it, and for an ambiguous row its
/// visible candidates (best first; empty for other kinds).
fn masked_resolution(
    conn: &Connection,
    r: &DepRow,
    vis: &Visible,
    forks: &Forks,
) -> Result<(ResolutionOut, Vec<CandidateOut>)> {
    let mut visible = Vec::new();
    let gitlink = r.ecosystem == Ecosystem::GitSubmodule.as_str();
    let mut out = ResolutionOut {
        kind: r.res_kind.clone(),
        repo: r.res_repo.clone(),
        manifest_path: r.res_manifest.clone().filter(|m| !m.is_empty()),
        reason: r
            .res_reason
            .clone()
            .filter(|_| r.res_kind == "unresolved" || (r.res_kind == "external" && gitlink)),
        candidates: Vec::new(),
    };
    match r.res_kind.as_str() {
        "cross-repo" => {
            let seen = match r.res_repo.as_deref() {
                Some(x) => target_visible(conn, r.id, x, vis)?,
                None => false,
            };
            if !seen {
                out = external();
                // A submodule of a repo the caller cannot see reads exactly like
                // one of a repo outside the corpus (D18).
                if gitlink {
                    out.reason = Some(crate::gitlink::NO_CORPUS_REPO.into());
                }
            }
        }
        "ambiguous" => {
            let c = candidates_of(conn, r.id, vis, Some(forks))?;
            match c.len() {
                0 => out = external(),
                1 => {
                    out.kind = "cross-repo".into();
                    out.repo = Some(c[0].repo.clone());
                    out.manifest_path = Some(c[0].manifest_path.clone());
                }
                _ => out.candidates = c.clone(),
            }
            visible = c;
        }
        _ => {}
    }
    Ok((out, visible))
}

fn external() -> ResolutionOut {
    ResolutionOut {
        kind: "external".into(),
        repo: None,
        manifest_path: None,
        reason: None,
        candidates: Vec::new(),
    }
}

/// A version fact with its citation.
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct VersionFact {
    /// Constraint text or locked version.
    pub value: String,
    /// declared | locked | version-catalog | bom-managed | central-package | workspace-inherited |
    /// sdk | sdk-baseline.
    pub source: String,
    /// Scope of this fact.
    pub scope: String,
    /// Whether the constraint parsed in the ecosystem's grammar (declared only).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub parsed: Option<bool>,
    /// Whether the module has this declaration needs evaluation
    /// ([`EdgeOut::use_unknown_scopes`]).
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub use_unknown: bool,
    /// `repo@ref:path#Lline`.
    pub cite: String,
}

/// One (module, coordinate) edge, folded across its facts.
#[derive(Debug, Clone, Serialize)]
pub struct EdgeOut {
    /// Depending repo.
    pub repo: String,
    /// Depending module's manifest.
    pub module: String,
    /// Depending module's declared name.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub module_name: Option<String>,
    /// Depending module's role.
    pub role: String,
    /// Edge kind (strategy P5b, D19): `package`, or `gitlink` for a git
    /// submodule.
    pub kind: String,
    /// A gitlink's submodule path in the depending repo.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub submodule_path: Option<String>,
    /// `<ecosystem>:<name>`.
    pub coordinate: String,
    /// Every scope it appears under, best first.
    pub scopes: Vec<String>,
    /// Declared constraints (one per fact).
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub declared: Vec<VersionFact>,
    /// Locked versions (one per fact); a gitlink's pinned commit.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub locked: Vec<VersionFact>,
    /// Only pins mention it (lockfile entries, Go `// indirect`): a
    /// transitive pin.
    pub transitive: bool,
    /// Resolution.
    pub resolution: ResolutionOut,
    /// satisfies | outside | unknown: declared/locked vs published@HEAD.
    pub compat: String,
    /// Why.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub compat_note: Option<String>,
    /// Whether the module has this dependency at all needs evaluation: the
    /// build decides it in a way that is not read, for each of `scopes`, or of
    /// those that were asked for. Not a use for certain.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub use_unknown: bool,
    /// Those of `scopes` for which only the build decides it.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub use_unknown_scopes: Vec<String>,
    /// With a version filter: no fact could be compared to the range.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub version_unknown: bool,
    /// Whether the depending module's published artifact keeps this
    /// dependency: confirmed | differs | unchecked (the worst over the
    /// edge's declared facts). Omitted for scopes never published.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub published_form: Option<String>,
    /// With `differs`: bundled | dropped | rescoped.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub published_how: Option<String>,
    /// With `differs` and `unchecked`: the machine reason.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub published_why: Option<String>,
    /// What the published artifact passes on to its consumers (design
    /// build-facts §3), from the same row and caller-visible verdict as
    /// `published_form`: transitive_compile | transitive_runtime |
    /// not_transitive | conditional | bundled | dropped | not_published |
    /// unknown. Annotation only.
    pub exposure: String,
    /// Qualifies `exposure` (peer_required, feature, extra, ...).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub exposure_note: Option<String>,
    /// A gitlink to a visible corpus repo: where the pinned commit sits
    /// among that repo's visible refs (design build-facts §4).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pin: Option<crate::facts::pins::PinOut>,
    /// The statically resolved `build` version of the edge's build fact
    /// (design build-facts §6.3), selected for the caller: what the
    /// repo's own build selects (lockfile beats declaration), with the line
    /// that supplied it. Absent when the edge has no build fact.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub resolved: Option<crate::facts::serve::ResolvedOut>,
    /// Python: the value of each requirement, with its scope, when there is
    /// more than one or a lockfile has another scope: a build has an
    /// environment of its own, and a marker chooses between two on one line.
    /// Empty: `resolved` is all there is, or no range is asked for.
    #[serde(skip)]
    pub by_scope: Vec<(String, crate::facts::serve::ResolvedOut)>,
    /// Python, when a range is asked for: every version of the lockfile, also
    /// one that only another package needs, or another version of Python than
    /// that of the requirement.
    #[serde(skip)]
    pub in_lock: Vec<(String, crate::facts::serve::ResolvedOut)>,
}

impl EdgeOut {
    /// Whether all that is known of it is the earlier release that package
    /// validation compares with: the module does not use that.
    pub fn only_baseline(&self) -> bool {
        let mut all = self.declared.iter().chain(&self.locked).peekable();
        all.peek().is_some() && all.all(|f| f.source == SDK_BASELINE)
    }

    /// Where what is built in a scope that `wanted` takes lies against
    /// `asked` ([`crate::facts::serve::ResolvedOut::bucket`]), one for each
    /// value; `None` for no value.
    pub fn buckets(
        &self,
        asked: &Asked,
        wanted: impl Fn(&str) -> bool,
    ) -> Vec<Option<&'static str>> {
        self.buckets_by(wanted, |r| r.bucket(asked))
    }

    /// [`Self::buckets`] as `bucket` tells them.
    fn buckets_by(
        &self,
        wanted: impl Fn(&str) -> bool,
        bucket: impl Fn(&crate::facts::serve::ResolvedOut) -> &'static str,
    ) -> Vec<Option<&'static str>> {
        if self.by_scope.is_empty() {
            return vec![self.resolved.as_ref().map(bucket)];
        }
        let of: Vec<_> = self.by_scope.iter().filter(|(s, _)| wanted(s)).collect();
        // Beside another requirement, one that no version of Python has says
        // nothing.
        let some = of.iter().any(|(_, r)| !r.is_left_out());
        let of = of.iter().filter(|(_, r)| !some || !r.is_left_out());
        let all: Vec<_> = of.map(|(_, r)| Some(bucket(r))).collect();
        if all.is_empty() { vec![None] } else { all }
    }

    /// [`Self::buckets`] of the versions in [`Self::in_lock`].
    pub fn buckets_in_lock(
        &self,
        asked: &Asked,
        wanted: impl Fn(&str) -> bool,
    ) -> Vec<Option<&'static str>> {
        let bucket = |r: &crate::facts::serve::ResolvedOut| match r.bucket(asked) {
            // One of them may not be there at all.
            "inside" if r.is_not_said() => "maybe",
            found => found,
        };
        self.locked_in(wanted).map(|r| Some(bucket(r))).collect()
    }

    /// The versions of the lockfile that are installed in a scope which
    /// `wanted` takes.
    fn locked_in(
        &self,
        wanted: impl Fn(&str) -> bool,
    ) -> impl Iterator<Item = &crate::facts::serve::ResolvedOut> {
        let of = self.in_lock.iter().filter(move |(s, _)| wanted(s));
        of.map(|(_, r)| r).filter(|r| !r.is_left_out())
    }

    /// Whether a lockfile has it for certain in a scope that `wanted` takes.
    pub fn is_locked(&self, wanted: impl Fn(&str) -> bool) -> bool {
        self.locked_in(wanted).any(|r| !r.is_not_said())
    }

    /// The scopes that it may be installed in for a lockfile.
    pub fn locked_scopes(&self) -> impl Iterator<Item = &str> {
        let of = self.in_lock.iter().filter(|(_, r)| !r.is_left_out());
        of.map(|(s, _)| s.as_str())
    }

    /// Where all that is there in a scope which `wanted` takes lies against
    /// `asked`. A lockfile has a row for each version and scope: beside these a
    /// requirement counts only when no lockfile is for it.
    pub fn buckets_there(
        &self,
        asked: &Asked,
        wanted: impl Fn(&str) -> bool,
    ) -> Vec<Option<&'static str>> {
        let mut found = self.buckets_in_lock(asked, &wanted);
        if found.is_empty() {
            // A version of a lockfile that has it for other scopes alone.
            let elsewhere = self.in_lock.iter().any(|(_, r)| r.is_of_scopes());
            return self.buckets_by(wanted, |r| match r.bucket(asked) {
                "inside" if elsewhere && r.source == "lockfile" => "maybe",
                found => found,
            });
        }
        let one = match (self.by_scope.as_slice(), self.declared.as_slice()) {
            ([], [d]) => self.resolved.as_ref().filter(|_| wanted(&d.scope)),
            _ => None,
        };
        let several = self.by_scope.iter().filter(|(s, _)| wanted(s));
        let own = several.map(|(_, r)| r).chain(one);
        let own = own.filter(|r| r.source != "lockfile" && r.may_be_built());
        found.extend(own.map(|r| Some(r.bucket(asked))));
        found
    }

    /// Whether each requirement of the module in a scope that `wanted` takes is
    /// for versions of Python that its project leaves out, so that nothing
    /// installs the package for it.
    pub fn is_left_out(&self, wanted: impl Fn(&str) -> bool) -> bool {
        if self.by_scope.is_empty() {
            return self.resolved.as_ref().is_some_and(|r| !r.may_be_built());
        }
        let mut of = self.by_scope.iter().filter(|(s, _)| wanted(s)).peekable();
        of.peek().is_some() && of.all(|(_, r)| !r.may_be_built())
    }

    fn best_scope(&self) -> u8 {
        self.scopes.first().map_or(11, |s| scope_rank(s))
    }

    /// Whether some declaration is one of which it is not known whether the
    /// module has it. It can add a scope or a version.
    pub fn some_unknown(&self) -> bool {
        self.declared.iter().any(|d| d.use_unknown)
    }

    /// The scopes in which the module declares it for certain.
    pub fn sure_scopes(&self) -> Vec<&str> {
        let sure = |s: &&String| {
            let mut of = self.declared.iter().filter(|d| d.scope == **s);
            !self.some_unknown() || of.any(|d| !d.use_unknown)
        };
        let all = self.scopes.iter().filter(sure);
        all.map(String::as_str).collect()
    }

    /// Say `use_unknown` for the scopes that are asked for.
    fn ask(&mut self, f: &Filters) {
        let open = |s: &&String| self.use_unknown_scopes.contains(s);
        let mut of = self.scopes.iter().filter(|s| f.has_scope(s));
        self.use_unknown = of.clone().next().is_some() && of.all(|s| open(&s));
    }
}

/// The `compat_note` of every edge of a graph whose build facts are of
/// another version.
pub const COMPAT_OF_ANOTHER_VERSION: &str =
    "compared by the rules of another version of lanternfish-deps: build the graph again";

/// The `compat_note` of an edge that is only an earlier release to compare with.
pub const COMPAT_BASELINE: &str =
    "an earlier release that the package is compared with, not one that is used";

/// The `compat_note` of every edge of a graph that names no version.
pub const COMPAT_OF_NO_VERSION: &str = "the graph does not say by which rules it was compared, as it was built without build facts: \
     build the graph again";

/// Why the stored comparisons of a graph are not repeated, if they are not.
/// It depends on the graph alone.
fn compat_not_served(conn: &Connection) -> Option<&'static str> {
    use crate::facts::store::{NO_BUILD_FACTS, build_facts_missing};
    build_facts_missing(conn).map(|why| match why {
        NO_BUILD_FACTS => COMPAT_OF_NO_VERSION,
        _ => COMPAT_OF_ANOTHER_VERSION,
    })
}

/// The rows `rows`, folded by module and coordinate. Only with `values` do the
/// edges have what [`EdgeOut::buckets`] compares with a range.
pub(crate) fn fold(
    conn: &Connection,
    rows: &[DepRow],
    vis: &Visible,
    values: bool,
) -> Result<Vec<EdgeOut>> {
    let mut groups: BTreeMap<(i64, String, String), Vec<&DepRow>> = BTreeMap::new();
    for r in rows {
        groups
            .entry((r.module_id, r.ecosystem.clone(), r.name.clone()))
            .or_default()
            .push(r);
    }
    let mut out = Vec::with_capacity(groups.len());
    let forks = Forks::new(conn, vis);
    let not_served = compat_not_served(conn);
    for mut g in groups.into_values() {
        // What is certain comes first.
        g.sort_by_key(|r| r.use_unknown);
        let first = g[0];
        let mut scopes: Vec<String> = g.iter().map(|r| r.scope.clone()).collect();
        scopes.sort_by_key(|s| scope_rank(s));
        scopes.dedup();
        let fact = |r: &DepRow, value: String, parsed: Option<bool>| VersionFact {
            value,
            source: r.source.clone(),
            scope: r.scope.clone(),
            parsed,
            use_unknown: r.use_unknown,
            cite: cite(&r.repo, &r.ref_name, &r.path, r.line),
        };
        let mut declared = Vec::new();
        let mut locked = Vec::new();
        for r in &g {
            if r.source == "locked" || r.source == "gitlink" {
                // One without a version is cited all the same.
                let value = r.locked.as_ref().or(r.constraint_raw.as_ref());
                let value = value.cloned().unwrap_or_else(|| "(none)".into());
                locked.push(fact(r, value, None));
            } else {
                let value = r.constraint_raw.clone().unwrap_or_else(|| "(none)".into());
                declared.push(fact(r, value, r.constraint_parsed));
            }
        }
        let mut use_unknown_scopes = scopes.clone();
        use_unknown_scopes.retain(|s| !g.iter().any(|r| r.scope == *s && !r.use_unknown));
        // The resolution of the most specific (non-locked) fact; locked rows
        // resolve the same coordinate the same way.
        // Of several requirements for a Python package, one that says where it
        // comes from counts first, and one that is left out last.
        let rank = |r: &&&DepRow| match r.constraint_raw.as_deref() {
            Some(c) if r.ecosystem == Ecosystem::Pypi.as_str() => {
                let own = c.split(" || ").next().unwrap_or_default();
                2 * u8::from(is_left_out(c)) + u8::from(!has_place(own))
            }
            _ => 1,
        };
        let rep = g
            .iter()
            .filter(|r| r.source != "locked")
            .min_by_key(rank)
            .copied()
            .unwrap_or(first);
        let (resolution, visible) = masked_resolution(conn, rep, vis, &forks)?;
        // The stored verdict of an ambiguous row compares with its best
        // candidate over the whole corpus, which `vis` may hide (D18):
        // compare again with the best visible one.
        let verdicts: Vec<(&DepRow, String, Option<String>)> = if let Some(why) = not_served {
            // Stored by other rules, as the build facts.
            let all = g.iter().copied();
            all.map(|r| (r, "unknown".to_string(), Some(why.to_string())))
                .collect()
        } else if rep.res_kind == "ambiguous" && !matches!(vis, Visible::All) {
            let eco: Ecosystem = rep.ecosystem.parse().map_err(anyhow::Error::msg)?;
            let published = visible.first().and_then(|c| c.version.as_deref());
            let together = match eco {
                Ecosystem::Maven => {
                    crate::facts::store::read_together(conn, first.module_id, &first.name)?
                }
                _ => None,
            };
            g.iter()
                .map(|r| {
                    let (c, note) = match together.as_ref().filter(|_| r.locked.is_none()) {
                        Some(ways) => crate::version::compat_together(ways, published),
                        None => crate::version::compat(
                            eco,
                            Rules::of(eco, &r.manifest_path),
                            r.constraint_raw.as_deref(),
                            r.locked.as_deref(),
                            published,
                        ),
                    };
                    (*r, c.as_str().to_string(), note)
                })
                .collect()
        } else {
            g.iter()
                .map(|r| (*r, r.compat.clone(), r.compat_note.clone()))
                .collect()
        };
        // Compat: prefer a locked comparison, then a declared one. Those of a
        // POM that declares a package more than once may differ, as a
        // classifier or a profile makes them two.
        let visible_target = matches!(
            resolution.kind.as_str(),
            "cross-repo" | "internal-resolved" | "ambiguous"
        );
        // An earlier release to compare with is older than what is published,
        // and that says nothing.
        let used = |r: &DepRow| r.source != SDK_BASELINE;
        let mut others = verdicts.iter().filter(|(r, _, _)| used(r));
        let cmp = others
            .clone()
            .filter(|(_, c, _)| c != "unknown")
            .min_by_key(|(r, _, _)| u8::from(r.source != "locked"))
            .or_else(|| others.find(|(_, _, note)| note.is_some()));
        let differ = first.ecosystem == Ecosystem::Maven.as_str()
            && cmp.is_some_and(|(r, one, _)| {
                r.source != "locked"
                    && (verdicts.iter().filter(|(r, _, _)| used(r)))
                        .any(|(_, c, _)| c != "unknown" && c != one)
            });
        let (compat, compat_note) = match cmp {
            Some(_) if visible_target && differ => (
                "unknown".to_string(),
                Some("the declarations of the package differ".to_string()),
            ),
            Some((_, c, note)) if visible_target => (c.clone(), note.clone()),
            None if visible_target && !g.iter().any(|r| used(r)) => {
                ("unknown".to_string(), Some(COMPAT_BASELINE.to_string()))
            }
            _ => ("unknown".to_string(), None),
        };
        // Published form: the worst over the declared facts, else over the
        // pins (an edge only pins mention).
        let mut verdicts = Vec::new();
        for pins in [false, true] {
            for r in g.iter().filter(|r| (r.source == "locked") == pins) {
                if let Some(v) = masked_published(conn, r.id, &r.scope, &r.published, vis)? {
                    verdicts.push((v, r.scope.as_str()));
                }
            }
            if !verdicts.is_empty() {
                break;
            }
        }
        let chosen = fold_verdicts(verdicts, &first.ecosystem, &first.manifest_path);
        let (exposure, exposure_note) = match &chosen {
            Some((v, scope)) => crate::facts::exposure::exposure(&first.ecosystem, scope, Some(v)),
            None => crate::facts::exposure::exposure(&first.ecosystem, "", None),
        };
        let published = chosen.map(|(v, _)| v);
        let pin = match (&resolution.repo, resolution.kind.as_str()) {
            (Some(target), "cross-repo") if first.ecosystem == Ecosystem::GitSubmodule.as_str() => {
                match g.iter().find_map(|r| r.locked.as_ref().map(|c| (r.id, c))) {
                    Some((id, c)) => Some(crate::facts::pins::pin_out(conn, id, target, c, vis)?),
                    None => None,
                }
            }
            _ => None,
        };
        // The build fact of the most specific declared row, else of any row.
        let mut resolved = crate::facts::serve::edge_resolved(conn, rep.id, vis)?;
        if resolved.is_none() {
            for r in g.iter().filter(|r| r.id != rep.id) {
                resolved = crate::facts::serve::edge_resolved(conn, r.id, vis)?;
                if resolved.is_some() {
                    break;
                }
            }
        }
        let (by_scope, in_lock) = match values && first.ecosystem == Ecosystem::Pypi.as_str() {
            true => {
                let locked = g.iter().filter(|r| r.source == "locked");
                let computed = crate::facts::store::has_build_facts(conn);
                let value = |r: &&DepRow| {
                    let of = crate::facts::serve::graph_value(Ecosystem::Pypi, r, computed);
                    (r.scope.clone(), of)
                };
                // Without a build fact of its own the edge is compared by its
                // rows.
                let declared = match resolved.is_some() {
                    true => values_by_scope(conn, &g, vis)?,
                    false => Vec::new(),
                };
                (declared, locked.map(value).collect())
            }
            false => Default::default(),
        };
        out.push(EdgeOut {
            repo: first.repo.clone(),
            module: first.manifest_path.clone(),
            module_name: first.module_name.clone(),
            role: first.role.clone(),
            kind: edge_kind(&first.ecosystem).into(),
            submodule_path: (first.ecosystem == Ecosystem::GitSubmodule.as_str())
                .then(|| first.module_path.clone()),
            coordinate: format!("{}:{}", first.ecosystem, first.name),
            scopes,
            declared,
            locked,
            transitive: g.iter().all(|r| r.lock_only),
            resolution,
            compat,
            compat_note,
            use_unknown: g.iter().all(|r| r.use_unknown),
            use_unknown_scopes,
            version_unknown: false,
            published_form: published.as_ref().map(|p| p.form.clone()),
            published_how: published.as_ref().and_then(|p| p.how.clone()),
            published_why: published.and_then(|p| p.why),
            exposure: exposure.into(),
            exposure_note: exposure_note.map(str::to_string),
            pin,
            resolved,
            by_scope,
            in_lock,
        });
    }
    Ok(out)
}

/// [`EdgeOut::by_scope`] of the rows `g` of one Python package in one module.
fn values_by_scope(
    conn: &Connection,
    g: &[&DepRow],
    vis: &Visible,
) -> Result<Vec<(String, crate::facts::serve::ResolvedOut)>> {
    let (locked, declared): (Vec<&DepRow>, Vec<&DepRow>) =
        g.iter().copied().partition(|r| r.source == "locked");
    let build = |r: &&DepRow| r.scope == "build";
    if declared.is_empty() || (declared.len() == 1 && !(build(&declared[0]) && !locked.is_empty()))
    {
        return Ok(Vec::new());
    }
    let ids = declared.iter().map(|r| r.id);
    crate::facts::serve::row_values(conn, declared[0].module_id, ids, vis)
}

/// The published-form verdict of an edge from the verdicts of its rows (one
/// module, one coordinate), with the scope of the row it came from.
///
/// - Any `unchecked` row: the edge is `unchecked` (the weakest such row),
///   whatever the definite rows say; an unmodelled row may add or remove
///   anything.
/// - Every row definite and all agree on the exposure: that verdict.
/// - Definite rows that disagree in a Gradle build script: Gradle publishes
///   the union of the configurations (`api` with `compileOnly` is published
///   in `compile` scope, `compileOnly` with `runtimeOnly` in `runtime` scope,
///   `api` with `implementation` in `compile` scope), so the row with the
///   strongest exposure decides. A `compileOnly` (`dropped`) row never hides a row
///   that is published.
/// - Definite rows that disagree anywhere else (a duplicate Maven
///   declaration, where the last one wins, or a duplicate NuGet item):
///   `unchecked` / `computed_config`, never a guess.
fn fold_verdicts<'s>(
    verdicts: Vec<(PubVerdict, &'s str)>,
    ecosystem: &str,
    manifest: &str,
) -> Option<(PubVerdict, &'s str)> {
    use crate::facts::exposure::{exposure, rank};
    let exp = |v: &PubVerdict, scope: &str| rank(exposure(ecosystem, scope, Some(v)).0);
    if verdicts.iter().any(|(v, _)| v.form == "unchecked") {
        return verdicts
            .into_iter()
            .filter(|(v, _)| v.form == "unchecked")
            .min_by_key(|(v, scope)| exp(v, scope));
    }
    let first_exp = verdicts.first().map(|(v, s)| exp(v, s))?;
    if verdicts.iter().all(|(v, s)| exp(v, s) == first_exp) {
        return verdicts
            .into_iter()
            .min_by_key(|(v, scope)| (form_rank(&v.form), exp(v, scope)));
    }
    if is_gradle(manifest) {
        return verdicts
            .into_iter()
            .max_by_key(|(v, scope)| (exp(v, scope), form_rank(&v.form)));
    }
    let scope = verdicts.first().map(|(_, s)| *s)?;
    Some((
        PubVerdict {
            form: "unchecked".into(),
            how: None,
            why: Some(crate::model::published_why::COMPUTED_CONFIG.into()),
        },
        scope,
    ))
}

/// The edge kind of a dependency row's ecosystem: `gitlink` for a git
/// submodule, `package` for every package ecosystem.
pub fn edge_kind(ecosystem: &str) -> &'static str {
    if ecosystem == Ecosystem::GitSubmodule.as_str() {
        "gitlink"
    } else {
        "package"
    }
}

/// What default filters left out.
#[derive(Debug, Clone, Default, Serialize)]
pub struct Hidden {
    /// Edges of non-primary modules (fixtures, vendored copies, examples,
    /// build logic). Pass `include_nonprimary`.
    pub nonprimary: usize,
    /// Lockfile-only transitive pins. Pass `include_transitive`.
    pub transitive: usize,
    /// Same-repo (internal) edges. Pass `include_internal`.
    pub internal: usize,
    /// Filtered out by the version range or the scope filter.
    pub filtered: usize,
}

/// Common filters.
#[derive(Debug, Clone)]
pub struct Filters {
    /// Most entries returned.
    pub limit: usize,
    /// Keep edges of fixture / vendored / example / build-logic modules.
    pub include_nonprimary: bool,
    /// Keep transitive pins (lock-only rows).
    pub include_transitive: bool,
    /// Keep same-repo edges (`dependencies` only).
    pub include_internal: bool,
    /// Keep only these scopes (empty = all).
    pub scopes: Vec<Scope>,
}

impl Default for Filters {
    fn default() -> Self {
        Filters {
            limit: 50,
            include_nonprimary: false,
            include_transitive: false,
            include_internal: false,
            scopes: Vec::new(),
        }
    }
}

impl Filters {
    fn scope_ok(&self, scopes: &[String]) -> bool {
        self.scopes.is_empty() || scopes.iter().any(|s| self.has_scope(s))
    }

    fn has_scope(&self, scope: &str) -> bool {
        let of = |f: &Scope| crate::store::kebab(f) == scope;
        self.scopes.is_empty() || self.scopes.iter().any(of)
    }
}

/// For counts that are left out of an answer when there is nothing to count.
pub(crate) fn is_zero(n: &usize) -> bool {
    *n == 0
}

/// `find_dependents` result.
#[derive(Debug, Clone, Serialize)]
pub struct DependentsOut {
    /// The normalized coordinate.
    pub coordinate: String,
    /// Who publishes it.
    pub publisher: ResolveOut,
    /// The range filter, if any.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub version_range: Option<String>,
    /// Distinct visible depending repos after filters.
    pub total_repos: usize,
    /// Those of them of which no entry is a use for certain.
    #[serde(skip_serializing_if = "is_zero")]
    pub total_repos_use_unknown: usize,
    /// Folded (module, coordinate) entries after filters, but for those of
    /// `total_baselines`.
    pub total: usize,
    /// Entries that are only an earlier release that a package is compared with
    /// (`sdk-baseline`). They are in none of the other numbers, as nothing is
    /// built with one, and stand last in `results`.
    #[serde(skip_serializing_if = "is_zero")]
    pub total_baselines: usize,
    /// Those of them with `use_unknown`.
    #[serde(skip_serializing_if = "is_zero")]
    pub total_use_unknown: usize,
    /// Whether `results` was cut at the limit.
    pub truncated: bool,
    /// What the defaults left out.
    pub hidden: Hidden,
    /// Other repos first, then primary roles, runtime scopes, repo id.
    pub results: Vec<EdgeOut>,
}

/// Which repos and modules depend on `coordinate`, at which declared and
/// locked versions. With `version_range` (the coordinate's ecosystem
/// grammar), an entry stays when a locked version is in the range, or, with
/// no lock, when a declared constraint intersects it; entries with nothing
/// comparable stay and are flagged `version_unknown`.
pub fn dependents(
    conn: &Connection,
    coordinate: &Coordinate,
    version_range: Option<&str>,
    f: &Filters,
    vis: &Visible,
) -> Result<DependentsOut> {
    let eco = coordinate.ecosystem;
    let range = match version_range {
        Some(r) => Some(
            Asked::parse(eco, r)
                .ok_or_else(|| anyhow::anyhow!("cannot parse {r:?} as a {eco} version range"))?,
        ),
        None => None,
    };
    let computed = crate::facts::store::has_build_facts(conn);
    let rows: Vec<DepRow> = dep_rows(
        conn,
        "d.ecosystem = ?1 AND d.name = ?2",
        &[&eco.as_str(), &coordinate.name],
    )?
    .into_iter()
    .filter(|r| vis.sees_ref(&r.repo, &r.ref_name))
    .collect();
    let publisher = resolve(conn, coordinate, vis)?;
    let publisher_repos: HashSet<&str> = publisher
        .candidates
        .iter()
        .map(|c| c.repo.as_str())
        .collect();
    let mut hidden = Hidden::default();
    let mut kept = Vec::new();
    for mut e in fold(conn, &rows, vis, range.is_some())? {
        if !f.include_nonprimary && e.role != "primary" {
            hidden.nonprimary += 1;
            continue;
        }
        if !f.include_transitive && e.transitive {
            hidden.transitive += 1;
            continue;
        }
        if !f.scope_ok(&e.scopes) {
            hidden.filtered += 1;
            continue;
        }
        e.ask(f);
        if let Some(range) = &range {
            let m = if e.resolved.is_none() {
                version_match(eco, range, &e, computed)
            } else {
                let wanted = |s: &str| f.scope_ok(&[s.to_string()]);
                let found = e.buckets_there(range, wanted);
                if found.contains(&Some("inside")) {
                    Some(true)
                } else {
                    let out = found.iter().all(|b| *b == Some("outside"));
                    out.then_some(false)
                }
            };
            match m {
                Some(true) if !e.use_unknown => {}
                // A declaration that is not certain can have another version.
                Some(false) if !e.some_unknown() => {
                    hidden.filtered += 1;
                    continue;
                }
                _ => e.version_unknown = true,
            }
        }
        kept.push(e);
    }
    kept.sort_by(|a, b| {
        let own = |e: &EdgeOut| u8::from(publisher_repos.contains(e.repo.as_str()));
        a.only_baseline()
            .cmp(&b.only_baseline())
            .then_with(|| own(a).cmp(&own(b)))
            .then_with(|| a.best_scope().cmp(&b.best_scope()))
            .then_with(|| a.transitive.cmp(&b.transitive))
            .then_with(|| a.repo.cmp(&b.repo))
            .then_with(|| a.module.cmp(&b.module))
    });
    let repos_of = |all: &mut dyn Iterator<Item = &EdgeOut>| -> usize {
        all.map(|e| e.repo.as_str()).collect::<BTreeSet<_>>().len()
    };
    let all = kept.len();
    let mut used = kept.iter().filter(|e| !e.only_baseline());
    let sure = repos_of(&mut used.clone().filter(|e| !e.use_unknown));
    let total_use_unknown = used.clone().filter(|e| e.use_unknown).count();
    let total = used.clone().count();
    let total_repos = repos_of(&mut used);
    kept.truncate(f.limit);
    Ok(DependentsOut {
        coordinate: coordinate.to_string(),
        publisher,
        version_range: version_range.map(str::to_string),
        total_repos,
        total_repos_use_unknown: total_repos - sure,
        total,
        total_use_unknown,
        total_baselines: all - total,
        truncated: all > f.limit,
        hidden,
        results: kept,
    })
}

/// Whether a manifest is a Gradle build file.
pub(crate) fn is_gradle(manifest: &str) -> bool {
    manifest.ends_with(".gradle") || manifest.ends_with(".gradle.kts")
}

/// Whether an edge without a build fact is in the range. `None`: nothing in
/// it says so, and something in it could not be compared.
fn version_match(eco: Ecosystem, range: &Asked, e: &EdgeOut, computed: bool) -> Option<bool> {
    let rules = Rules::of(eco, &e.module);
    let any = |answers: Vec<Option<bool>>| {
        if answers.contains(&Some(true)) {
            Some(true)
        } else if answers.is_empty() || answers.contains(&None) {
            None
        } else {
            Some(false)
        }
    };
    if !e.locked.is_empty() {
        let place = |l: &VersionFact| range.version(rules, &l.value);
        return any(e.locked.iter().map(place).collect());
    }
    if !computed && can_replace(eco) {
        return None;
    }
    let meets = |d: &VersionFact| match d.parsed {
        // What the build makes of it needs evaluation.
        Some(false) => None,
        _ => range.meets(rules, &d.value),
    };
    any(e.declared.iter().map(meets).collect())
}

/// Whether something else in a manifest can replace what a dependency asks
/// for: npm's overrides, Cargo's patches, Go's `replace` lines. Only the build
/// facts know of them.
pub(crate) fn can_replace(eco: Ecosystem) -> bool {
    matches!(eco, Ecosystem::Npm | Ecosystem::Cargo | Ecosystem::Go)
}

/// A diagnostic, cited.
#[derive(Debug, Clone, Serialize)]
pub struct DiagOut {
    /// info | warn.
    pub severity: String,
    /// Machine code.
    pub code: String,
    /// Detail.
    pub message: String,
    /// Where.
    pub cite: String,
}

/// Diagnostics of a repo: counts and a bounded sample (warnings first).
#[derive(Debug, Clone, Serialize)]
pub struct DiagSummary {
    /// Count per code.
    pub by_code: BTreeMap<String, usize>,
    /// Up to 10, warnings first.
    pub sample: Vec<DiagOut>,
}

/// `find_dependencies` result.
#[derive(Debug, Clone, Serialize)]
pub struct DependenciesOut {
    /// The repo.
    pub repo: String,
    /// Folded entries per resolution kind, after filters.
    pub by_kind: BTreeMap<String, usize>,
    /// Entries after filters.
    pub total: usize,
    /// Those of them with `use_unknown`.
    #[serde(skip_serializing_if = "is_zero")]
    pub total_use_unknown: usize,
    /// Whether `results` was cut at the limit.
    pub truncated: bool,
    /// What the defaults left out.
    pub hidden: Hidden,
    /// Cross-repo first, then ambiguous, unresolved, external, internal.
    pub results: Vec<EdgeOut>,
    /// What the parsers could not tell.
    pub diagnostics: DiagSummary,
}

/// Everything the modules of `repo` depend on, and how each edge resolved.
pub fn dependencies(
    conn: &Connection,
    repo: &str,
    f: &Filters,
    vis: &Visible,
) -> Result<DependenciesOut> {
    if !vis.sees(repo) || !repo_exists(conn, repo)? {
        bail!("unknown repo {repo:?}");
    }
    let rows: Vec<DepRow> = dep_rows(conn, "s.repo_id = ?1", &[&repo])?
        .into_iter()
        .filter(|r| vis.sees_ref(&r.repo, &r.ref_name))
        .collect();
    let mut hidden = Hidden::default();
    let mut kept = Vec::new();
    let mut by_kind: BTreeMap<String, usize> = BTreeMap::new();
    for mut e in fold(conn, &rows, vis, true)? {
        if !f.include_nonprimary && e.role != "primary" {
            hidden.nonprimary += 1;
            continue;
        }
        if !f.include_transitive && e.transitive {
            hidden.transitive += 1;
            continue;
        }
        if !f.scope_ok(&e.scopes) {
            hidden.filtered += 1;
            continue;
        }
        if !f.include_internal && e.resolution.kind == "internal-resolved" {
            hidden.internal += 1;
            continue;
        }
        e.ask(f);
        *by_kind.entry(e.resolution.kind.clone()).or_default() += 1;
        kept.push(e);
    }
    kept.sort_by(|a, b| {
        kind_rank(&a.resolution.kind)
            .cmp(&kind_rank(&b.resolution.kind))
            .then_with(|| a.best_scope().cmp(&b.best_scope()))
            .then_with(|| a.coordinate.cmp(&b.coordinate))
            .then_with(|| a.module.cmp(&b.module))
    });
    let total = kept.len();
    let total_use_unknown = kept.iter().filter(|e| e.use_unknown).count();
    kept.truncate(f.limit);
    Ok(DependenciesOut {
        repo: repo.to_string(),
        by_kind,
        total,
        total_use_unknown,
        truncated: total > f.limit,
        hidden,
        results: kept,
        diagnostics: diagnostics(conn, repo, vis)?,
    })
}

/// The commit of each `(repo id, full ref name)` the graph holds a
/// snapshot of. A visible ref outside this map, or served at another
/// commit, is not covered by the graph: it covers the refs it was built
/// from, as they were then.
pub fn snapshot_refs(conn: &Connection) -> Result<HashMap<(String, String), String>> {
    let mut st = conn.prepare_cached("SELECT repo_id, ref_name, commit_id FROM snapshot")?;
    let rows = st
        .query_map([], |r| Ok(((r.get(0)?, r.get(1)?), r.get(2)?)))?
        .collect::<rusqlite::Result<_>>()?;
    Ok(rows)
}

pub(crate) fn repo_exists(conn: &Connection, repo: &str) -> Result<bool> {
    Ok(conn
        .prepare_cached("SELECT 1 FROM snapshot WHERE repo_id = ?1")?
        .exists(params![repo])?)
}

/// The stored code of [`crate::model::DiagCode::ExternalParent`].
const EXTERNAL_PARENT_DIAG: &str = "external-parent";
/// What a restricted caller reads for any `external-parent` diagnostic.
const EXTERNAL_PARENT_MASKED: &str = "the parent POM is resolved outside this snapshot (or not at all); \
     published_form verdicts that rest on it read external_parent";

/// Diagnostic counts and a sample for `repo`, over its visible refs only.
fn diagnostics(conn: &Connection, repo: &str, vis: &Visible) -> Result<DiagSummary> {
    let mut st = conn.prepare(
        "SELECT g.severity, g.code, g.message, s.ref_name, g.path, g.line, g.id
           FROM diagnostic g JOIN snapshot s ON s.id = g.snapshot_id
          WHERE s.repo_id = ?1",
    )?;
    type DiagRow = (String, String, String, String, String, Option<u32>, i64);
    let mut rows: Vec<DiagRow> = st
        .query_map(params![repo], |r| -> rusqlite::Result<DiagRow> {
            Ok((
                r.get(0)?,
                r.get(1)?,
                r.get(2)?,
                r.get(3)?,
                r.get(4)?,
                r.get(5)?,
                r.get(6)?,
            ))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?
        .into_iter()
        .filter(|r| vis.sees_ref(repo, &r.3))
        .map(|mut r| {
            // Where a parent lookup went depends on every corpus POM with
            // the parent's GA, hidden ones included (the messages name the
            // repos it reached or found ambiguous): a restricted caller
            // reads one text whether it was found, ambiguous or missing.
            if r.1 == EXTERNAL_PARENT_DIAG && !matches!(vis, Visible::All) {
                r.0 = "info".into();
                r.2 = EXTERNAL_PARENT_MASKED.into();
            }
            r
        })
        .collect();
    let mut by_code = BTreeMap::new();
    for r in &rows {
        *by_code.entry(r.1.clone()).or_insert(0usize) += 1;
    }
    // Warnings first, then by path and line (no line first), then by id.
    rows.sort_by(|a, b| {
        u8::from(a.0 != "warn")
            .cmp(&u8::from(b.0 != "warn"))
            .then_with(|| a.4.cmp(&b.4))
            .then_with(|| a.5.cmp(&b.5))
            .then_with(|| a.6.cmp(&b.6))
    });
    let sample = rows
        .into_iter()
        .take(10)
        .map(
            |(severity, code, message, ref_name, path, line, _)| DiagOut {
                severity,
                code,
                message,
                cite: cite(repo, &ref_name, &path, line),
            },
        )
        .collect();
    Ok(DiagSummary { by_code, sample })
}

/// A publication of a repo.
#[derive(Debug, Clone, Serialize)]
pub struct PublicationOut {
    /// `<ecosystem>:<name>`.
    pub coordinate: String,
    /// Version at the branch HEAD.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub version: Option<String>,
    /// exact | inferred.
    pub confidence: String,
    /// Publishing module's manifest.
    pub module: String,
    /// Where.
    pub cite: String,
    /// Whether it is published at all needs evaluation: the build decides it
    /// in a way that is not read.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub publish_unknown: bool,
    /// Visible other repos with a (non-transitive) edge to it.
    pub dependent_repos: usize,
    /// Those of them of which no edge is a use for certain
    /// ([`EdgeOut::use_unknown`]).
    #[serde(skip_serializing_if = "is_zero")]
    pub dependent_repos_use_unknown: usize,
}

/// A module that publishes nothing, with why.
#[derive(Debug, Clone, Serialize)]
pub struct NonPublishingOut {
    /// Manifest.
    pub module: String,
    /// Ecosystem.
    pub ecosystem: String,
    /// Role.
    pub role: String,
    /// Why.
    pub reason: String,
    /// Where the module is declared.
    pub cite: String,
}

/// `publishes` result.
#[derive(Debug, Clone, Serialize)]
pub struct PublishesOut {
    /// The repo.
    pub repo: String,
    /// Publications.
    pub total: usize,
    /// Whether `results` was cut at the limit.
    pub truncated: bool,
    /// Most-depended-on first.
    pub results: Vec<PublicationOut>,
    /// Modules that publish nothing.
    pub non_publishing_total: usize,
    /// Up to `limit` of them, primary modules first.
    pub non_publishing: Vec<NonPublishingOut>,
}

/// The first note like `pattern` on each file of `repo`, by snapshot and path.
/// No index has the path of a note, so they are read once for all files.
fn notes_like(
    conn: &Connection,
    repo: &str,
    pattern: &str,
) -> Result<HashMap<(i64, String), String>> {
    let mut st = conn.prepare(
        "SELECT d.snapshot_id, d.path, d.message
           FROM diagnostic d JOIN snapshot s ON s.id = d.snapshot_id
          WHERE s.repo_id = ?1 AND d.message LIKE ?2
          ORDER BY d.id",
    )?;
    let mut out = HashMap::new();
    for r in st.query_map(params![repo, pattern], |r| {
        Ok(((r.get(0)?, r.get(1)?), r.get(2)?))
    })? {
        let (at, message) = r?;
        out.entry(at).or_insert(message);
    }
    crate::work::step_sql(&st);
    Ok(out)
}

/// The package coordinates `repo` produces (primary modules only), with how
/// many other repos use each, and the modules that produce nothing.
pub fn publishes(
    conn: &Connection,
    repo: &str,
    f: &Filters,
    vis: &Visible,
) -> Result<PublishesOut> {
    if !vis.sees(repo) || !repo_exists(conn, repo)? {
        bail!("unknown repo {repo:?}");
    }
    let users = dependent_repos_by_coordinate(conn, vis)?;
    let open = notes_like(conn, repo, &format!("{}%", publish_unknown::PREFIX))?;
    let mut st = conn.prepare(
        "SELECT p.ecosystem, p.name, p.version, p.confidence, m.manifest_path, s.ref_name, p.path, p.line,
                m.snapshot_id
           FROM publication p JOIN module m ON m.id = p.module_id JOIN snapshot s ON s.id = p.snapshot_id
          WHERE s.repo_id = ?1 AND p.indexed = 1",
    )?;
    let mut results = st
        .query_map(params![repo], |r| {
            let eco: String = r.get(0)?;
            let name: String = r.get(1)?;
            Ok((
                eco,
                name,
                r.get::<_, Option<String>>(2)?,
                r.get::<_, String>(3)?,
                r.get::<_, String>(4)?,
                r.get::<_, String>(5)?,
                r.get::<_, String>(6)?,
                r.get::<_, Option<u32>>(7)?,
                r.get::<_, i64>(8)?,
            ))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?
        .into_iter()
        .filter(|row| vis.sees_ref(repo, &row.5))
        .map(
            |(eco, name, version, confidence, module, ref_name, path, line, snapshot)| {
                let at = (snapshot, module);
                let publish_unknown = open.contains_key(&at);
                let (_, module) = at;
                let of = users.get(&(eco.clone(), name.clone()));
                let others = of.into_iter().flatten().filter(|(r, _)| r.as_str() != repo);
                let dependent_repos = others.clone().count();
                PublicationOut {
                    coordinate: format!("{eco}:{name}"),
                    version,
                    confidence,
                    module,
                    cite: cite(repo, &ref_name, &path, line),
                    publish_unknown,
                    dependent_repos,
                    dependent_repos_use_unknown: others.filter(|(_, sure)| !**sure).count(),
                }
            },
        )
        .collect::<Vec<_>>();
    crate::work::step_sql(&st);
    results.sort_by(|a, b| {
        b.dependent_repos
            .cmp(&a.dependent_repos)
            .then_with(|| a.coordinate.cmp(&b.coordinate))
    });
    let total = results.len();
    results.truncate(f.limit);

    let whys = notes_like(conn, repo, "%; no publication")?;
    let mut st = conn.prepare(
        "SELECT m.manifest_path, m.ecosystem, m.role,
                (SELECT COUNT(*) FROM publication p WHERE p.module_id = m.id) AS n_pub,
                m.name, s.ref_name, m.line, m.cite_path, m.snapshot_id
           FROM module m JOIN snapshot s ON s.id = m.snapshot_id
          WHERE s.repo_id = ?1 AND m.ecosystem <> 'git-submodule'
            AND NOT EXISTS (SELECT 1 FROM publication p WHERE p.module_id = m.id AND p.indexed = 1)
          ORDER BY CASE m.role WHEN 'primary' THEN 0 ELSE 1 END, m.manifest_path",
    )?;
    let mut non = st
        .query_map(params![repo], |r| {
            let role: String = r.get(2)?;
            let n_pub: i64 = r.get(3)?;
            let name: Option<String> = r.get(4)?;
            // The parser's own "...; no publication" diagnostic, when it
            // left one (e.g. a Gradle project with no publishing plugin).
            let at: (i64, String) = (r.get(8)?, r.get(0)?);
            let why = whys.get(&at);
            let reason = if role != "primary" {
                if n_pub > 0 {
                    format!("{role} module: its publication is not indexed as a source")
                } else {
                    format!("{role} module: never publishes")
                }
            } else if let Some(w) = why {
                w.trim_end_matches("; no publication").to_string()
            } else if name.is_none() {
                "aggregator / workspace root or unnamed module".to_string()
            } else {
                "declared not publishable (private, publish = false, IsPackable=false, \
                 test or app project) or no static identity"
                    .to_string()
            };
            let (_, module) = at;
            let ref_name: String = r.get(5)?;
            let cite_path: String = r.get(7)?;
            let cite = cite(repo, &ref_name, &cite_path, r.get(6)?);
            Ok((
                vis.sees_ref(repo, &ref_name),
                NonPublishingOut {
                    module,
                    ecosystem: r.get(1)?,
                    role,
                    reason,
                    cite,
                },
            ))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?
        .into_iter()
        .filter_map(|(seen, n)| seen.then_some(n))
        .collect::<Vec<_>>();
    crate::work::step_sql(&st);
    let non_total = non.len();
    non.truncate(f.limit);
    Ok(PublishesOut {
        repo: repo.to_string(),
        total,
        truncated: total > f.limit,
        results,
        non_publishing_total: non_total,
        non_publishing: non,
    })
}

/// The ecosystems of what `repos` publish, over the refs that `vis` sees, and
/// git submodules: these take a repository itself, whatever it publishes.
pub fn published_ecosystems(
    conn: &Connection,
    repos: &BTreeSet<String>,
    vis: &Visible,
) -> Result<BTreeSet<Ecosystem>> {
    let mut st = conn.prepare(
        "SELECT DISTINCT p.ecosystem, s.repo_id, s.ref_name
           FROM publication p JOIN snapshot s ON s.id = p.snapshot_id
          WHERE p.indexed = 1",
    )?;
    let mut out = BTreeSet::new();
    out.extend((!repos.is_empty()).then_some(Ecosystem::GitSubmodule));
    for r in st.query_map([], |r| {
        Ok((
            r.get::<_, String>(0)?,
            r.get::<_, String>(1)?,
            r.get::<_, String>(2)?,
        ))
    })? {
        let (eco, repo, ref_name) = r?;
        if repos.contains(&repo) && vis.sees_ref(&repo, &ref_name) {
            out.extend(eco.parse::<Ecosystem>());
        }
    }
    Ok(out)
}

/// Repos, and whether some edge of each is a use for certain.
type Users = BTreeMap<String, bool>;

/// (ecosystem, name) -> visible repos with a non-transitive edge to it.
fn dependent_repos_by_coordinate(
    conn: &Connection,
    vis: &Visible,
) -> Result<HashMap<(String, String), Users>> {
    let unknown = use_unknown_col(conn, "d")?;
    let mut st = conn.prepare(&format!(
        "SELECT DISTINCT d.ecosystem, d.name, s.repo_id, s.ref_name, {unknown} FROM dependency d
           JOIN snapshot s ON s.id = d.snapshot_id JOIN module m ON m.id = d.module_id
          WHERE d.res_kind IN ('cross-repo', 'ambiguous') AND d.lock_only = 0 AND m.role = 'primary'
            AND d.source <> '{SDK_BASELINE}'",
    ))?;
    let mut out: HashMap<(String, String), Users> = HashMap::new();
    for r in st.query_map([], |r| {
        Ok((
            r.get::<_, String>(0)?,
            r.get::<_, String>(1)?,
            r.get::<_, String>(2)?,
            r.get::<_, String>(3)?,
            r.get::<_, bool>(4)?,
        ))
    })? {
        let (e, n, repo, ref_name, unknown) = r?;
        if vis.sees_ref(&repo, &ref_name) {
            *out.entry((e, n)).or_default().entry(repo).or_default() |= !unknown;
        }
    }
    Ok(out)
}

/// Visible repos with a non-transitive edge from a primary module to
/// (`eco`, `name`), less `exclude`. Then whether one has it only as an earlier
/// release that a package is compared with, which is no use.
fn dependent_repos_of(
    conn: &Connection,
    eco: &str,
    name: &str,
    exclude: &[CandidateOut],
    vis: &Visible,
) -> Result<(Users, bool)> {
    let unknown = use_unknown_col(conn, "d")?;
    let mut st = conn.prepare_cached(&format!(
        "SELECT DISTINCT s.repo_id, s.ref_name, {unknown}, d.source = '{SDK_BASELINE}' FROM dependency d JOIN snapshot s ON s.id = d.snapshot_id
           JOIN module m ON m.id = d.module_id
          WHERE d.ecosystem = ?1 AND d.name = ?2 AND d.lock_only = 0 AND m.role = 'primary'",
    ))?;
    // D18 at (repo, ref): a dependent counts only through a visible ref.
    let rows = st
        .query_map(params![eco, name], |r| {
            Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?))
        })?
        .collect::<rusqlite::Result<Vec<(String, String, bool, bool)>>>()?;
    let mut out = Users::new();
    let mut compared = false;
    for (r, rf, unknown, baseline) in rows {
        if vis.sees_ref(&r, &rf) && !exclude.iter().any(|c| c.repo == r) {
            match baseline {
                true => compared = true,
                false => *out.entry(r).or_default() |= !unknown,
            }
        }
    }
    Ok((out, compared))
}

fn resolve_status(candidates: usize, dependents: usize) -> &'static str {
    match candidates {
        0 if dependents == 0 => "unknown",
        0 => "external",
        1 => "in-corpus",
        _ => "ambiguous",
    }
}

/// `resolve` for a git-submodule coordinate: the visible corpus repos whose
/// canonical clone URL it is.
fn resolve_clone_url(
    conn: &Connection,
    coordinate: &Coordinate,
    vis: &Visible,
) -> Result<ResolveOut> {
    let eco = coordinate.ecosystem.as_str();
    let mut st =
        conn.prepare_cached("SELECT repo_id, clone_url, is_fork FROM repo ORDER BY repo_id")?;
    let candidates: Vec<CandidateOut> = st
        .query_map([], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, bool>(2)?,
            ))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?
        .into_iter()
        .filter(|(repo, url, _)| vis.sees(repo) && canonical_git_url(url) == coordinate.name)
        .map(|(repo, _, _stored)| CandidateOut {
            is_fork: false,
            repo,
            manifest_path: String::new(),
            version: None,
            confidence: "exact".into(),
            cite: None,
        })
        .collect();
    // `is_fork` as the caller's fork view has it, not as stored (R44).
    let mut candidates = candidates;
    if !candidates.is_empty() {
        let fc = fork_view(conn, vis)?;
        for c in &mut candidates {
            c.is_fork = fc.is_fork(&c.repo);
        }
    }
    let (dep_repos, _) = dependent_repos_of(conn, eco, &coordinate.name, &candidates, vis)?;
    Ok(ResolveOut {
        coordinate: coordinate.to_string(),
        matched: coordinate.to_string(),
        match_kind: "clone-url".into(),
        status: resolve_status(candidates.len(), dep_repos.len()).into(),
        candidates,
        fork_clusters: Vec::new(),
        non_source_copies: Vec::new(),
        dependent_repos: dep_repos.len(),
        dependent_repos_use_unknown: dep_repos.values().filter(|sure| !**sure).count(),
    })
}

/// A non-primary copy of a coordinate (vendored, fixture, example).
#[derive(Debug, Clone, Serialize)]
pub struct CopyOut {
    /// Repo.
    pub repo: String,
    /// Role of the module.
    pub role: String,
    /// Where.
    pub cite: String,
}

/// `resolve` result.
#[derive(Debug, Clone, Serialize)]
pub struct ResolveOut {
    /// The coordinate asked for, normalized.
    pub coordinate: String,
    /// The publication it matched (differs for a Go package path).
    pub matched: String,
    /// exact | go-module-prefix | clone-url.
    #[serde(rename = "match")]
    pub match_kind: String,
    /// in-corpus | ambiguous | external (others depend on it, nobody here
    /// publishes it) | unknown (never seen).
    pub status: String,
    /// Publishers, best first (non-fork upstream, exact, repo id).
    pub candidates: Vec<CandidateOut>,
    /// Fork clusters among the candidates (upstream first).
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub fork_clusters: Vec<Vec<String>>,
    /// Non-primary copies that do not count as sources.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub non_source_copies: Vec<CopyOut>,
    /// Visible repos that depend on it (non-transitive, primary modules).
    pub dependent_repos: usize,
    /// Those of them of which no edge is a use for certain
    /// ([`EdgeOut::use_unknown`]).
    #[serde(skip_serializing_if = "is_zero")]
    pub dependent_repos_use_unknown: usize,
}

/// Which repo (and module) is the source of `coordinate`. A Go package path
/// falls back to the longest module path that is a prefix of it. A
/// git-submodule coordinate (a canonical clone URL) is matched against the
/// corpus repos' clone URLs, not publications (match `clone-url`).
pub fn resolve(conn: &Connection, coordinate: &Coordinate, vis: &Visible) -> Result<ResolveOut> {
    let eco = coordinate.ecosystem.as_str();
    if coordinate.ecosystem == Ecosystem::GitSubmodule {
        return resolve_clone_url(conn, coordinate, vis);
    }
    let mut tries = vec![coordinate.name.clone()];
    if coordinate.ecosystem == Ecosystem::Go {
        let mut p = coordinate.name.as_str();
        while let Some((head, _)) = p.rsplit_once('/') {
            tries.push(head.to_string());
            p = head;
        }
    }
    let mut st = conn.prepare_cached(
        "SELECT s.repo_id, m.manifest_path, p.version, p.confidence, r.is_fork, s.ref_name, p.path,
                p.line, p.indexed, m.role, r.fork_cluster
           FROM publication p JOIN module m ON m.id = p.module_id JOIN snapshot s ON s.id = p.snapshot_id
           JOIN repo r ON r.repo_id = s.repo_id
          WHERE p.ecosystem = ?1 AND p.name = ?2",
    )?;
    type PubRow = (
        String,
        String,
        Option<String>,
        String,
        bool,
        String,
        String,
        Option<u32>,
        bool,
        String,
        Option<i64>,
    );
    let mut matched = coordinate.name.clone();
    let mut rows: Vec<PubRow> = Vec::new();
    for (i, t) in tries.iter().enumerate() {
        rows = st
            .query_map(params![eco, t], |r| -> rusqlite::Result<PubRow> {
                Ok((
                    r.get(0)?,
                    r.get(1)?,
                    r.get(2)?,
                    r.get(3)?,
                    r.get(4)?,
                    r.get(5)?,
                    r.get(6)?,
                    r.get(7)?,
                    r.get(8)?,
                    r.get(9)?,
                    r.get(10)?,
                ))
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?
            .into_iter()
            .filter(|r| vis.sees_ref(&r.0, &r.5))
            .collect();
        if !rows.is_empty() || i + 1 == tries.len() {
            matched = t.clone();
            break;
        }
    }
    if rows.is_empty() {
        matched = coordinate.name.clone();
    }
    let mut per_repo: BTreeMap<String, CandidateOut> = BTreeMap::new();
    let mut copies = Vec::new();
    let mut clusters: BTreeSet<usize> = BTreeSet::new();
    let forks = Forks::new(conn, vis);
    for (
        repo,
        manifest,
        version,
        confidence,
        _stored_is_fork,
        ref_name,
        path,
        line,
        indexed,
        role,
        _stored_cluster,
    ) in rows
    {
        let c = cite(&repo, &ref_name, &path, line);
        if !indexed {
            copies.push(CopyOut {
                repo,
                role,
                cite: c,
            });
            continue;
        }
        // The caller's fork view, not the stored corpus-wide one (R44).
        let fc = forks.get()?;
        let is_fork = fc.is_fork(&repo);
        if let Some(cl) = fc.cluster_of(&repo) {
            clusters.insert(cl);
        }
        let cand = CandidateOut {
            repo: repo.clone(),
            manifest_path: manifest,
            version,
            confidence,
            is_fork,
            cite: Some(c),
        };
        let better = per_repo.get(&repo).is_none_or(|old| {
            (old.confidence != "exact" && cand.confidence == "exact")
                || (old.confidence == cand.confidence
                    && cand.manifest_path.len() < old.manifest_path.len())
        });
        if better {
            per_repo.insert(repo, cand);
        }
    }
    let mut candidates: Vec<CandidateOut> = per_repo.into_values().collect();
    candidates.sort_by(|a, b| {
        a.is_fork
            .cmp(&b.is_fork)
            .then_with(|| (a.confidence != "exact").cmp(&(b.confidence != "exact")))
            .then_with(|| a.repo.cmp(&b.repo))
    });
    let mut fork_clusters = Vec::new();
    for cl in clusters {
        let members: Vec<String> = forks.get()?.clusters[cl]
            .iter()
            .filter(|r| vis.sees(r))
            .cloned()
            .collect();
        if members.len() > 1 {
            fork_clusters.push(members);
        }
    }
    let (dep_repos, compared) = dependent_repos_of(conn, eco, &matched, &candidates, vis)?;
    // One that packages are only compared with is known here all the same.
    let status = resolve_status(candidates.len(), dep_repos.len() + usize::from(compared));
    Ok(ResolveOut {
        coordinate: coordinate.to_string(),
        match_kind: if matched == coordinate.name {
            "exact"
        } else {
            "go-module-prefix"
        }
        .into(),
        matched: format!("{eco}:{matched}"),
        status: status.into(),
        candidates,
        fork_clusters,
        non_source_copies: copies,
        dependent_repos: dep_repos.len(),
        dependent_repos_use_unknown: dep_repos.values().filter(|sure| !**sure).count(),
    })
}

/// One hop of an impact witness path: `from` depends on `to`.
#[derive(Debug, Clone, Serialize)]
pub struct HopOut {
    /// Depending repo.
    pub from: String,
    /// Depended-on repo.
    pub to: String,
    /// What `from` depends on.
    pub coordinate: String,
    /// `package` or `gitlink` ([`edge_kind`]).
    pub kind: String,
    /// Scope of that edge.
    pub scope: String,
    /// `sdk` ([`VersionFact::source`]): no file writes the dependency.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub source: Option<String>,
    /// The dependency fact.
    pub cite: String,
    /// Whether `from`'s published artifact keeps this dependency (omitted
    /// for scopes never published, e.g. build).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub published_form: Option<String>,
    /// With `differs`: bundled | dropped | rescoped.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub published_how: Option<String>,
    /// With `differs` and `unchecked`: the machine reason.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub published_why: Option<String>,
    /// Every hop after the first: whether, inside `from`, the module that
    /// publishes the coordinate the previous hop consumed reaches the
    /// module that declares this hop's dependency: `same_module`,
    /// `internal` (through same-snapshot edges in the followed scopes) or
    /// `unlinked` (the walk continues on repo-level adjacency only; never
    /// pruned).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub link: Option<String>,
    /// With `internal`: the best published form any internal path reaches
    /// the declaring module with (the worst hop along that path).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub link_form: Option<String>,
    /// What `from`'s published artifact passes on for this hop's
    /// dependency (design build-facts §3; [`EdgeOut::exposure`]).
    pub exposure: String,
    /// Qualifies `exposure`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub exposure_note: Option<String>,
    /// With `internal`: the exposure at the hop of that internal path where
    /// its worst form is reached (`bundled` / `dropped` when the module the
    /// consumer gets does not pass the declaring module on).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub link_exposure: Option<String>,
    /// Whether `from` has this dependency at all needs evaluation
    /// ([`EdgeOut::use_unknown`]), or one of those that `link` goes through.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub use_unknown: bool,
    /// The followed scopes for which that is so
    /// ([`EdgeOut::use_unknown_scopes`]), beside the one of this hop too.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub use_unknown_scopes: Vec<String>,
    /// The statically resolved `build` version of this hop's dependency
    /// ([`EdgeOut::resolved`]).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub resolved: Option<crate::facts::serve::ResolvedOut>,
}

/// Hops of a witness path per published form.
#[derive(Debug, Clone, Default, Serialize, PartialEq, Eq)]
pub struct FormCounts {
    /// Hops whose published artifact keeps the dependency.
    pub confirmed: usize,
    /// Hops whose published artifact drops, bundles or rescopes it.
    pub differs: usize,
    /// Hops not settled (unset forms and `unlinked` hops count here).
    pub unchecked: usize,
}

/// A transitive dependent.
#[derive(Debug, Clone, Serialize)]
pub struct ImpactOut {
    /// The dependent repo.
    pub repo: String,
    /// Hops from the changed repo.
    pub depth: usize,
    /// Distinct coordinates this repo uses from the next repo on its path.
    pub edges: usize,
    /// Those of them that are not a use for certain in any followed scope.
    #[serde(skip_serializing_if = "is_zero")]
    pub edges_use_unknown: usize,
    /// Some hop of the witness path went through an ambiguous coordinate.
    pub via_ambiguous: bool,
    /// Some hop of the witness path is not a use for certain
    /// ([`HopOut::use_unknown`]): neither is this dependent.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub use_unknown: bool,
    /// One witness path, from this repo down to the changed repo.
    pub path: Vec<HopOut>,
    /// The worst published form along `path` (differs < unchecked <
    /// confirmed): `differs` means some hop's published artifact does not
    /// carry the dependency as declared. Annotation only; nothing is
    /// pruned.
    pub path_form: String,
    /// `path`'s hops per form.
    pub path_form_counts: FormCounts,
}

/// `impact` result.
#[derive(Debug, Clone, Serialize)]
pub struct ImpactResult {
    /// The changed repo.
    pub repo: String,
    /// Scopes followed.
    pub scopes: Vec<String>,
    /// Depth cap.
    pub max_depth: usize,
    /// Dependents found.
    pub total: usize,
    /// Those of them with `use_unknown`.
    #[serde(skip_serializing_if = "is_zero")]
    pub total_use_unknown: usize,
    /// Repos outside `results` with a package that is only compared with an
    /// earlier release of the changed repo or of a result (`sdk-baseline`):
    /// nothing is built with that, so no such step is followed.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub baselines: Vec<BaselineOut>,
    /// Size of `baselines` before the limit cut it.
    #[serde(skip_serializing_if = "is_zero")]
    pub total_baselines: usize,
    /// Whether `results` was cut at the limit.
    pub truncated: bool,
    /// Dependents exist beyond `max_depth`.
    pub depth_capped: bool,
    /// Dependents that the changed repo itself (transitively) depends on:
    /// the graph has a cycle through them.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub cycles_through: Vec<String>,
    /// Nearest first, then most edges, then repo id.
    pub results: Vec<ImpactOut>,
    /// Repos outside `results` that depend directly on the changed repo or
    /// on a result through an edge in a scope that was not followed (test,
    /// `build-plugin`, `other`, ...), with those scopes. Re-run with them in
    /// `scopes` to follow them; nothing is dropped silently.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub excluded_by_scope: Vec<ExcludedOut>,
    /// Size of `excluded_by_scope` before the limit cut it.
    pub excluded_total: usize,
    /// The changed repo and those within reach whose own dependents were
    /// looked for, whatever the limit cut. No part of the answer: it says
    /// what the answer rests on.
    #[serde(skip)]
    pub followed: BTreeSet<String>,
}

/// A repo that only compares a package with an earlier release.
#[derive(Debug, Clone, Serialize, PartialEq, Eq, PartialOrd, Ord)]
pub struct BaselineOut {
    /// The repo.
    pub repo: String,
    /// What it compares with.
    pub coordinate: String,
    /// `sdk-baseline` ([`VersionFact::source`]).
    pub source: String,
    /// The project.
    pub cite: String,
}

/// A dependent that only unfollowed scopes connect.
#[derive(Debug, Clone, Serialize)]
pub struct ExcludedOut {
    /// The dependent repo.
    pub repo: String,
    /// The scopes of its edges into the impact set, ranked.
    pub scopes: Vec<String>,
    /// Those of them in which no edge is a use for certain
    /// ([`EdgeOut::use_unknown`]).
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub use_unknown_scopes: Vec<String>,
}

/// The default scopes `impact` follows (design §7): compile, runtime,
/// provided, peer, build. Test, dev, optional and import (BOM) edges are
/// opt-in.
pub const IMPACT_DEFAULT_SCOPES: [Scope; 5] = [
    Scope::Compile,
    Scope::Runtime,
    Scope::Provided,
    Scope::Peer,
    Scope::Build,
];

#[derive(Debug, Clone)]
struct Edge {
    src: String,
    dst: String,
    coordinate: String,
    scope: String,
    via_ambiguous: bool,
    cite: String,
    /// Declaring module (in `src`).
    src_module: i64,
    /// Publishing module in `dst`, when the graph knows it.
    dst_module: Option<i64>,
    published: Option<PubVerdict>,
    /// The dependency row.
    dep_id: i64,
    /// See [`HopOut::source`].
    source: Option<String>,
    use_unknown: bool,
}

/// Deepest `impact` traversal honoured; larger requests are clamped.
pub const MAX_IMPACT_DEPTH: usize = 4096;

/// Transitive dependents of `repo`: a breadth-first walk over reverse
/// cross-repo edges (ambiguous edges count toward every candidate and are
/// marked), with a visited set (cycle-safe), a depth cap, and one cited
/// witness path per dependent. Lockfile-only pins never form edges.
pub fn impact(
    conn: &Connection,
    repo: &str,
    scopes: &[Scope],
    max_depth: usize,
    f: &Filters,
    vis: &Visible,
) -> Result<ImpactResult> {
    if !vis.sees(repo) || !repo_exists(conn, repo)? {
        bail!("unknown repo {repo:?}");
    }
    // Caller-controlled (an MCP parameter): no witness path is longer than
    // the number of repos, so clamp it, and keep every comparison below
    // overflow-free.
    let max_depth = max_depth.min(MAX_IMPACT_DEPTH);
    let scope_names: Vec<String> = scopes.iter().map(crate::store::kebab).collect();
    let cols = published_cols(conn, "d")?;
    let unknown = use_unknown_col(conn, "d")?;
    let mut st = conn.prepare(&format!(
        "SELECT e.src_repo, e.dst_repo, e.scope, e.role, e.lock_only, e.via_ambiguous,
                d.ecosystem, d.name, s.ref_name, d.path, d.line, d.id,
                d.module_id, CASE WHEN e.via_ambiguous = 0 THEN d.res_module_id END,
                {cols}, d.source, {unknown}
           FROM repo_edge e JOIN dependency d ON d.id = e.dependency_id
           JOIN snapshot s ON s.id = d.snapshot_id"
    ))?;
    let mut rev: HashMap<String, Vec<Edge>> = HashMap::new();
    // dst -> (src, scope, use_unknown) for edges dropped only because of their
    // scope.
    let mut unfollowed: HashMap<String, Vec<(String, String, bool)>> = HashMap::new();
    // dst -> src of those that only compare a package with an earlier release.
    let mut compared: HashMap<String, Vec<BaselineOut>> = HashMap::new();
    for r in st.query_map([], |r| {
        Ok((
            r.get::<_, String>(0)?,
            r.get::<_, String>(1)?,
            r.get::<_, String>(2)?,
            r.get::<_, String>(3)?,
            r.get::<_, bool>(4)?,
            r.get::<_, bool>(5)?,
            r.get::<_, String>(6)?,
            r.get::<_, String>(7)?,
            r.get::<_, String>(8)?,
            r.get::<_, String>(9)?,
            r.get::<_, Option<u32>>(10)?,
            r.get::<_, i64>(11)?,
            r.get::<_, i64>(12)?,
            r.get::<_, Option<i64>>(13)?,
            (
                r.get::<_, Option<String>>(14)?,
                r.get::<_, Option<String>>(15)?,
                r.get::<_, Option<String>>(16)?,
            ),
            r.get::<_, String>(17)?,
            r.get::<_, bool>(18)?,
        ))
    })? {
        let (
            src,
            dst,
            scope,
            role,
            lock_only,
            amb,
            eco,
            name,
            ref_name,
            path,
            line,
            dep_id,
            src_module,
            dst_module,
            stored,
            source,
            use_unknown,
        ) = r?;
        if lock_only
            || src == dst
            || !vis.sees_ref(&src, &ref_name)
            || (!f.include_nonprimary && role != "primary")
            || !target_visible(conn, dep_id, &dst, vis)?
        {
            continue;
        }
        if source == SDK_BASELINE {
            compared.entry(dst).or_default().push(BaselineOut {
                coordinate: format!("{eco}:{name}"),
                cite: cite(&src, &ref_name, &path, line),
                repo: src,
                source,
            });
            continue;
        }
        // An ambiguous fact with one visible candidate is a plain edge to
        // the caller, as `dependencies` shows it (D18).
        let amb = amb
            && (matches!(vis, Visible::All) || candidates_of(conn, dep_id, vis, None)?.len() > 1);
        if !scope_names.contains(&scope) {
            let all = unfollowed.entry(dst).or_default();
            all.push((src, scope, use_unknown));
            continue;
        }
        let cite = cite(&src, &ref_name, &path, line);
        let published = masked_published(conn, dep_id, &scope, &stored, vis)?;
        // An ambiguous fact's publisher in `dst`: its best-ranked candidate
        // module there whose snapshot the caller may see.
        let dst_module = match dst_module {
            Some(m) => Some(m),
            None if amb => visible_candidate_module(conn, dep_id, &dst, vis)?,
            None => None,
        };
        rev.entry(dst.clone()).or_default().push(Edge {
            src,
            dst,
            coordinate: format!("{eco}:{name}"),
            scope,
            via_ambiguous: amb,
            cite,
            src_module,
            dst_module,
            published,
            dep_id,
            source: Some(source).filter(|s| is_of_sdk(s)),
            use_unknown,
        });
    }
    // Deterministic witness choice: a use for certain, best scope, then an unambiguous fact,
    // then the strongest exposure and form (parallel rows of one scope, e.g.
    // Gradle `api` and `implementation` of one coordinate: the dependency is
    // published as the strongest of them, so the strongest is a witness),
    // then coordinate, then cite.
    let witness_form = |e: &Edge| {
        let eco = e.coordinate.split(':').next().unwrap_or("");
        let (x, _) = crate::facts::exposure::exposure(eco, &e.scope, e.published.as_ref());
        (
            crate::facts::exposure::rank(x),
            e.published.as_ref().map_or(1, |p| form_rank(&p.form)),
        )
    };
    for v in rev.values_mut() {
        v.sort_by(|a, b| {
            a.src
                .cmp(&b.src)
                .then_with(|| a.use_unknown.cmp(&b.use_unknown))
                .then_with(|| scope_rank(&a.scope).cmp(&scope_rank(&b.scope)))
                .then_with(|| a.via_ambiguous.cmp(&b.via_ambiguous))
                .then_with(|| witness_form(b).cmp(&witness_form(a)))
                .then_with(|| a.coordinate.cmp(&b.coordinate))
                .then_with(|| a.cite.cmp(&b.cite))
        });
    }
    // Forward reachability from `repo`, to name cycles.
    let mut fwd: HashMap<&str, Vec<&str>> = HashMap::new();
    for e in rev.values().flatten() {
        fwd.entry(e.src.as_str()).or_default().push(e.dst.as_str());
    }
    let mut reach: HashSet<&str> = HashSet::new();
    let mut q: VecDeque<&str> = VecDeque::from([repo]);
    while let Some(n) = q.pop_front() {
        for &m in fwd.get(n).into_iter().flatten() {
            if reach.insert(m) {
                q.push_back(m);
            }
        }
    }

    struct Seen {
        depth: usize,
        parent: Option<(String, usize)>, // (dst repo, index into rev[dst])
        edges: usize,
        edges_unknown: usize,
        unknown_scopes: Vec<String>,
        amb: bool,
    }
    let mut seen: HashMap<String, Seen> = HashMap::new();
    seen.insert(
        repo.to_string(),
        Seen {
            depth: 0,
            parent: None,
            edges: 0,
            edges_unknown: 0,
            unknown_scopes: Vec::new(),
            amb: false,
        },
    );
    let mut q: VecDeque<String> = VecDeque::from([repo.to_string()]);
    let mut depth_capped = false;
    while let Some(dst) = q.pop_front() {
        let (d, amb) = seen.get(&dst).map_or((0, false), |s| (s.depth, s.amb));
        let Some(edges) = rev.get(&dst) else { continue };
        let mut i = 0;
        while i < edges.len() {
            let src = &edges[i].src;
            let mut j = i;
            while j < edges.len() && &edges[j].src == src {
                j += 1;
            }
            if !seen.contains_key(src) {
                if d >= max_depth {
                    depth_capped = true;
                } else {
                    let coords: HashSet<&str> =
                        edges[i..j].iter().map(|e| e.coordinate.as_str()).collect();
                    let sure = edges[i..j].iter().filter(|e| !e.use_unknown);
                    let sure: HashSet<&str> = sure.map(|e| e.coordinate.as_str()).collect();
                    seen.insert(
                        src.clone(),
                        Seen {
                            depth: d + 1,
                            parent: Some((dst.clone(), i)),
                            edges: coords.len(),
                            edges_unknown: coords.len() - sure.len(),
                            unknown_scopes: unknown_scopes(&edges[i..j]),
                            amb: amb || edges[i].via_ambiguous,
                        },
                    );
                    q.push_back(src.clone());
                }
            }
            i = j;
        }
    }
    let mut results: Vec<ImpactOut> = seen
        .iter()
        .filter(|(r, _)| r.as_str() != repo)
        .map(|(r, s)| {
            let mut path = Vec::new();
            let mut cur = r.clone();
            let mut guard = 0;
            while let Some(Seen {
                parent: Some((dst, idx)),
                unknown_scopes,
                ..
            }) = seen.get(&cur)
            {
                guard += 1;
                if guard > max_depth.saturating_add(1) {
                    break;
                }
                if let Some(e) = rev.get(dst).and_then(|v| v.get(*idx)) {
                    let (exposure, exposure_note) = crate::facts::exposure::exposure(
                        e.coordinate.split(':').next().unwrap_or(""),
                        &e.scope,
                        e.published.as_ref(),
                    );
                    path.push((
                        e,
                        HopOut {
                            from: e.src.clone(),
                            to: e.dst.clone(),
                            coordinate: e.coordinate.clone(),
                            kind: edge_kind(e.coordinate.split(':').next().unwrap_or("")).into(),
                            scope: e.scope.clone(),
                            source: e.source.clone(),
                            cite: e.cite.clone(),
                            published_form: e.published.as_ref().map(|p| p.form.clone()),
                            published_how: e.published.as_ref().and_then(|p| p.how.clone()),
                            published_why: e.published.as_ref().and_then(|p| p.why.clone()),
                            link: None,
                            link_form: None,
                            exposure: exposure.into(),
                            exposure_note: exposure_note.map(str::to_string),
                            link_exposure: None,
                            use_unknown: e.use_unknown,
                            use_unknown_scopes: unknown_scopes.clone(),
                            resolved: None,
                        },
                    ));
                }
                cur = dst.clone();
            }
            (r.clone(), s.depth, (s.edges, s.edges_unknown), s.amb, path)
        })
        .collect::<Vec<_>>()
        .into_iter()
        .map(|(r, depth, (edges, edges_use_unknown), amb, hops)| {
            let mut path: Vec<HopOut> = Vec::with_capacity(hops.len());
            let mut counts = FormCounts::default();
            let mut worst = 2u8;
            for (k, (e, mut hop)) in hops.iter().cloned().enumerate() {
                hop.resolved = crate::facts::serve::edge_resolved(conn, e.dep_id, vis)?;
                if k > 0 {
                    let prev = hops[k - 1].0;
                    // Over uses that are certain, when they reach it.
                    let link = |all| link_of(conn, prev.dst_module, e, &scope_names, vis, all);
                    let mut found = link(false)?;
                    if found.0 == "unlinked" && crate::store::has_use_unknown(conn)? {
                        found = link(true)?;
                        hop.use_unknown |= found.0 != "unlinked";
                    }
                    let (link, link_form, link_exposure) = found;
                    hop.link = Some(link.into());
                    hop.link_form = link_form;
                    hop.link_exposure = link_exposure;
                }
                let mut rank = hop.published_form.as_deref().map_or(1, form_rank);
                if hop.use_unknown {
                    rank = rank.min(1);
                }
                match (hop.link.as_deref(), hop.link_form.as_deref()) {
                    (Some("unlinked"), _) => rank = rank.min(1),
                    (Some("internal"), Some(f)) => rank = rank.min(form_rank(f)),
                    _ => {}
                }
                match rank {
                    0 => counts.differs += 1,
                    2 => counts.confirmed += 1,
                    _ => counts.unchecked += 1,
                }
                worst = worst.min(rank);
                path.push(hop);
            }
            Ok(ImpactOut {
                repo: r,
                depth,
                edges,
                edges_use_unknown,
                via_ambiguous: amb,
                use_unknown: path.iter().any(|h| h.use_unknown),
                path,
                path_form: ["differs", "unchecked", "confirmed"][worst as usize].into(),
                path_form_counts: counts,
            })
        })
        .collect::<Result<_>>()?;
    results.sort_by(|a, b| {
        a.depth
            .cmp(&b.depth)
            .then_with(|| b.edges.cmp(&a.edges))
            .then_with(|| a.repo.cmp(&b.repo))
    });
    let mut cycles_through: Vec<String> = results
        .iter()
        .filter(|x| reach.contains(x.repo.as_str()))
        .map(|x| x.repo.clone())
        .collect();
    cycles_through.sort();
    // By scope: whether some edge is a use for certain.
    let mut excluded: BTreeMap<String, BTreeMap<String, bool>> = BTreeMap::new();
    for dst in seen.keys() {
        for (src, scope, unknown) in unfollowed.get(dst).into_iter().flatten() {
            if !seen.contains_key(src) {
                let of = excluded.entry(src.clone()).or_default();
                *of.entry(scope.clone()).or_default() |= !unknown;
            }
        }
    }
    let mut excluded_by_scope: Vec<ExcludedOut> = excluded
        .into_iter()
        .map(|(repo, of)| {
            let mut scopes: Vec<String> = of.keys().cloned().collect();
            scopes.sort_by_key(|s| scope_rank(s));
            let mut use_unknown_scopes = scopes.clone();
            use_unknown_scopes.retain(|s| of.get(s) == Some(&false));
            ExcludedOut {
                repo,
                scopes,
                use_unknown_scopes,
            }
        })
        .collect();
    let compared = seen.keys().filter_map(|dst| compared.get(dst)).flatten();
    let compared = compared.filter(|of| !seen.contains_key(&of.repo)).cloned();
    let mut baselines: Vec<BaselineOut> = compared.collect::<BTreeSet<_>>().into_iter().collect();
    baselines.dedup_by(|a, b| a.repo == b.repo);
    let total_baselines = baselines.len();
    baselines.truncate(f.limit);
    let followed = seen.iter().filter(|(_, s)| s.depth < max_depth);
    let followed = followed.map(|(r, _)| r.clone()).collect();
    let excluded_total = excluded_by_scope.len();
    excluded_by_scope.truncate(f.limit);
    let total = results.len();
    let total_use_unknown = results.iter().filter(|r| r.use_unknown).count();
    results.truncate(f.limit);
    Ok(ImpactResult {
        repo: repo.to_string(),
        scopes: scope_names,
        max_depth,
        total,
        total_use_unknown,
        baselines,
        total_baselines,
        truncated: total > f.limit,
        depth_capped,
        cycles_through,
        results,
        excluded_by_scope,
        excluded_total,
        followed,
    })
}

/// The scopes in which the module of the first edge of `all`, those of one
/// repo, may have its coordinate, and does not for certain.
fn unknown_scopes(all: &[Edge]) -> Vec<String> {
    let mut scopes: BTreeMap<&str, bool> = BTreeMap::new();
    for e in all {
        let first = &all[0];
        if e.src_module == first.src_module && e.coordinate == first.coordinate {
            *scopes.entry(e.scope.as_str()).or_default() |= !e.use_unknown;
        }
    }
    scopes.retain(|_, sure| !*sure);
    let mut out: Vec<String> = scopes.into_keys().map(str::to_string).collect();
    out.sort_by_key(|s| scope_rank(s));
    out
}

/// The best-ranked `dep_candidate` module of row `dep_id` in `repo` whose
/// snapshot `vis` may see.
fn visible_candidate_module(
    conn: &Connection,
    dep_id: i64,
    repo: &str,
    vis: &Visible,
) -> Result<Option<i64>> {
    let mut st = conn.prepare_cached(
        "SELECT c.module_id, s.ref_name FROM dep_candidate c
           JOIN module m ON m.id = c.module_id JOIN snapshot s ON s.id = m.snapshot_id
          WHERE c.dependency_id = ?1 AND c.repo_id = ?2 ORDER BY c.rank",
    )?;
    let rows: Vec<(i64, String)> = st
        .query_map(params![dep_id, repo], |r| Ok((r.get(0)?, r.get(1)?)))?
        .collect::<rusqlite::Result<_>>()?;
    Ok(rows
        .into_iter()
        .find(|(_, rf)| vis.sees_ref(repo, rf))
        .map(|(m, _)| m))
}

/// The link of hop `e` given the module `publisher` that published the
/// coordinate the previous hop consumed (§7.5): `same_module`, `internal`
/// with the best form an internal path reaches `e`'s declaring module with,
/// or `unlinked`. Internal edges are same-snapshot `internal-resolved` rows
/// in the followed `scopes`, never pins; their forms are masked for `vis`.
/// Rows whose use is not known count only with `all`.
fn link_of(
    conn: &Connection,
    publisher: Option<i64>,
    e: &Edge,
    scopes: &[String],
    vis: &Visible,
    all: bool,
) -> Result<(&'static str, Option<String>, Option<String>)> {
    let Some(start) = publisher else {
        return Ok(("unlinked", None, None));
    };
    if start == e.src_module {
        return Ok(("same_module", None, None));
    }
    let cols = published_cols(conn, "d")?;
    let unknown = use_unknown_col(conn, "d")?;
    let mut st = conn.prepare_cached(&format!(
        "SELECT d.id, d.res_module_id, d.scope, {cols}, d.ecosystem
           FROM dependency d
          WHERE d.module_id = ?1 AND d.res_kind = 'internal-resolved' AND d.lock_only = 0
            AND d.res_module_id IS NOT NULL AND d.snapshot_id =
                (SELECT snapshot_id FROM module WHERE id = ?1)
            AND (?2 OR NOT {unknown})"
    ))?;
    // Max-min search: the best "worst form" any internal path reaches each
    // module with (ranks: differs 0, unchecked 1, confirmed 2).
    // With each module, the exposure at the hop of its best path where that
    // path's worst form is first reached (`None` only for the start).
    let mut best: HashMap<i64, u8> = HashMap::from([(start, 2u8)]);
    let mut at: HashMap<i64, Option<&'static str>> = HashMap::from([(start, None)]);
    let mut q: VecDeque<i64> = VecDeque::from([start]);
    let mut visits = 0usize;
    while let Some(m) = q.pop_front() {
        visits += 1;
        if visits > 100_000 {
            break;
        }
        let here = best.get(&m).copied().unwrap_or(0);
        let here_exp = at.get(&m).copied().flatten();
        let rows: Vec<(i64, i64, String, StoredPublished, String)> = st
            .query_map(params![m, all], |r| {
                Ok((
                    r.get(0)?,
                    r.get(1)?,
                    r.get(2)?,
                    (r.get(3)?, r.get(4)?, r.get(5)?),
                    r.get(6)?,
                ))
            })?
            .collect::<rusqlite::Result<_>>()?;
        for (id, next, scope, stored, eco) in rows {
            if !scopes.contains(&scope) {
                continue;
            }
            let v = masked_published(conn, id, &scope, &stored, vis)?;
            let f = v.as_ref().map_or(1, |v| form_rank(&v.form));
            let (hop_exp, _) = crate::facts::exposure::exposure(&eco, &scope, v.as_ref());
            let via = here.min(f);
            // The exposure where the worst form is reached: this hop when it
            // lowers the path's form (or is the first hop), else the carried one.
            let via_exp = if f < here || here_exp.is_none() {
                Some(hop_exp)
            } else {
                here_exp
            };
            if best.get(&next).is_none_or(|&b| via > b) {
                best.insert(next, via);
                at.insert(next, via_exp);
                q.push_back(next);
            }
        }
    }
    Ok(match best.get(&e.src_module) {
        Some(&r) => (
            "internal",
            Some(["differs", "unchecked", "confirmed"][r as usize].to_string()),
            at.get(&e.src_module).copied().flatten().map(str::to_string),
        ),
        None => ("unlinked", None, None),
    })
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use super::*;
    use crate::model::{
        BuildSystem, Confidence, Constraint, DepSource, Dependency, Module, ModuleIdx, ModuleRole,
        Provenance, Publication, Resolution, SnapshotId,
    };
    use crate::parser::ParseOutput;
    use crate::{Corpus, RepoMeta, SnapshotResult, resolve, store};

    fn prov(path: &str, line: u32) -> Provenance {
        Provenance {
            path: path.into(),
            line: Some(line),
            blob_oid: "b".into(),
        }
    }

    struct Repo {
        id: &'static str,
        out: ParseOutput,
    }

    impl Repo {
        fn new(id: &'static str) -> Self {
            Repo {
                id,
                out: ParseOutput::default(),
            }
        }

        fn module(&mut self, eco: Ecosystem, manifest: &str, role: ModuleRole) -> u32 {
            self.out.modules.push(Module {
                ecosystem: eco,
                build_system: BuildSystem::Npm,
                path: crate::parser::dirname(manifest).into(),
                manifest_path: manifest.into(),
                name: Some(manifest.into()),
                role,
                parent: None,
                provenance: prov(manifest, 1),
            });
            (self.out.modules.len() - 1) as u32
        }

        fn publish(&mut self, m: u32, c: &str, v: Option<&str>) {
            let manifest = self.out.modules[m as usize].manifest_path.clone();
            self.out.publications.push(Publication {
                module: ModuleIdx(m),
                coordinate: parse_coordinate(c).unwrap(),
                version: v.map(str::to_string),
                confidence: Confidence::Exact,
                provenance: prov(&manifest, 2),
            });
        }

        fn depend(&mut self, m: u32, c: &str, constraint: &str, scope: Scope, source: DepSource) {
            let manifest = self.out.modules[m as usize].manifest_path.clone();
            let line = self.out.dependencies.len() as u32 + 10;
            let coordinate = parse_coordinate(c).unwrap();
            self.out.dependencies.push(Dependency {
                use_unknown: false,
                published: None,
                module: ModuleIdx(m),
                raw_name: coordinate.name.clone(),
                coordinate,
                constraint: (source != DepSource::Locked).then(|| Constraint {
                    raw: constraint.into(),
                    parsed: true,
                }),
                locked_version: (source == DepSource::Locked).then(|| constraint.to_string()),
                scope,
                source,
                target: Resolution::Pending,
                provenance: prov(&manifest, line),
            });
        }
    }

    /// lib <- app (compile ^1.2, locked 1.4.0) ; lib <- tool (test only) ;
    /// a <-> b cycle, and app -> a ; go module `example.com/m` in `gomod`;
    /// app vendors a copy of lib.
    fn graph() -> Connection {
        let mut lib = Repo::new("h/lib");
        let m = lib.module(Ecosystem::Npm, "package.json", ModuleRole::Primary);
        lib.publish(m, "npm:lib", Some("1.5.0"));

        let mut app = Repo::new("h/app");
        let m = app.module(Ecosystem::Npm, "package.json", ModuleRole::Primary);
        app.out.diagnostics.push(crate::model::Diagnostic {
            provenance: Provenance {
                line: None,
                ..prov("package.json", 1)
            },
            severity: crate::model::Severity::Info,
            code: crate::model::DiagCode::UnevaluatedExpression,
            message: "project :app is an application and applies no publishing plugin; \
                      no publication"
                .into(),
        });
        app.depend(m, "npm:lib", "^1.2.0", Scope::Compile, DepSource::Declared);
        app.depend(m, "npm:lib", "1.4.0", Scope::Compile, DepSource::Locked);
        app.depend(m, "npm:a", "^1", Scope::Compile, DepSource::Declared);
        app.depend(m, "npm:deep", "1.0.0", Scope::Compile, DepSource::Locked);
        let v = app.module(
            Ecosystem::Npm,
            "node_modules/lib/package.json",
            ModuleRole::Vendored,
        );
        app.publish(v, "npm:lib", Some("0.0.1"));
        app.depend(v, "npm:left-pad", "^1", Scope::Compile, DepSource::Declared);

        let mut tool = Repo::new("h/tool");
        let m = tool.module(Ecosystem::Npm, "package.json", ModuleRole::Primary);
        tool.depend(m, "npm:lib", "^2", Scope::Dev, DepSource::Declared);

        let mut a = Repo::new("h/a");
        let m = a.module(Ecosystem::Npm, "package.json", ModuleRole::Primary);
        a.publish(m, "npm:a", Some("1.0.0"));
        a.depend(m, "npm:b", "^1", Scope::Compile, DepSource::Declared);
        a.depend(m, "npm:lib", "^1", Scope::Compile, DepSource::Declared);
        let mut b = Repo::new("h/b");
        let m = b.module(Ecosystem::Npm, "package.json", ModuleRole::Primary);
        b.publish(m, "npm:b", Some("1.0.0"));
        b.depend(m, "npm:a", "^1", Scope::Compile, DepSource::Declared);
        // lint uses b only as build tooling and through a custom (unknown)
        // configuration: neither is followed by default.
        let mut lint = Repo::new("h/lint");
        let m = lint.module(Ecosystem::Npm, "package.json", ModuleRole::Primary);
        lint.depend(m, "npm:b", "^1", Scope::Other, DepSource::Declared);
        lint.depend(m, "npm:b", "^1", Scope::BuildPlugin, DepSource::Declared);

        // An upstream and its fork both publish `dup`; app uses it.
        app.depend(0, "npm:dup", "^2", Scope::Compile, DepSource::Declared);
        let mut up = Repo::new("h/z-up");
        let m = up.module(Ecosystem::Npm, "package.json", ModuleRole::Primary);
        up.publish(m, "npm:dup", Some("2.1.0"));
        let mut fork = Repo::new("h/a-fork");
        let m = fork.module(Ecosystem::Npm, "package.json", ModuleRole::Primary);
        fork.publish(m, "npm:dup", Some("2.0.0"));

        let mut gomod = Repo::new("h/gomod");
        let m = gomod.module(Ecosystem::Go, "go.mod", ModuleRole::Primary);
        gomod.publish(m, "go:example.com/m", None);

        let repos = [lib, app, tool, a, b, lint, up, fork, gomod];
        let mut corpus = Corpus {
            repos: repos
                .iter()
                .map(|r| {
                    let mut meta = RepoMeta {
                        repo_id: r.id.into(),
                        clone_url: format!("https://{}.git", r.id),
                        ref_commits: vec![format!("c-{}", r.id)],
                        ref_names: vec!["refs/heads/main".into()],
                        default_branch: "refs/heads/main".into(),
                        history: Default::default(),
                    };
                    // The fork shares the upstream's v1 tag; only the
                    // upstream has the newer v2 (no mirror history here, so
                    // fork-rank rule 2, the newest pinned release tag,
                    // decides).
                    if r.id == "h/z-up" || r.id == "h/a-fork" {
                        meta.ref_commits.push("shared".into());
                        meta.ref_names.push("refs/tags/v1".into());
                    }
                    if r.id == "h/z-up" {
                        meta.ref_commits.push("c-v2".into());
                        meta.ref_names.push("refs/tags/v2".into());
                    }
                    meta
                })
                .collect(),
            snapshots: repos
                .into_iter()
                .map(|r| SnapshotResult {
                    snapshot: SnapshotId {
                        repo_id: r.id.into(),
                        ref_name: "refs/heads/main".into(),
                        commit: "c".into(),
                    },
                    files_read: BTreeMap::new(),
                    bytes_read: 0,
                    output: r.out,
                    facts: Default::default(),
                })
                .collect(),
            repos_without_default_ref: vec![],
            history_unavailable: vec![],
        };
        let resolved = resolve::resolve(&mut corpus);
        let mut conn = Connection::open_in_memory().unwrap();
        store::write_conn(&mut conn, &corpus, &resolved, &[("tier", "test".into())]).unwrap();
        conn
    }

    /// Every `(repo, ref)` snapshot of [`ref_graph`].
    const REF_GRAPH_ALL: [(&str, &str); 8] = [
        ("h/lib", "refs/heads/main"),
        ("h/lib", "refs/heads/secret"),
        ("h/app", "refs/heads/main"),
        ("h/app", "refs/heads/private"),
        ("h/user", "refs/heads/main"),
        ("h/user", "refs/heads/private"),
        ("h/fork", "refs/heads/main"),
        ("h/fork", "refs/heads/secret"),
    ];

    /// The main branches of [`ref_graph`].
    const REF_GRAPH_MAIN: [(&str, &str); 4] = [
        ("h/lib", "refs/heads/main"),
        ("h/app", "refs/heads/main"),
        ("h/user", "refs/heads/main"),
        ("h/fork", "refs/heads/main"),
    ];

    /// A per-ref graph: `h/lib` publishes `npm:lib` on main and on a
    /// private branch (another version, plus a private dependency), and
    /// `h/app` depends on it from main and from a private branch. Some facts
    /// exist only on a private ref, with no visible duplicate: `npm:secret-only`
    /// is published only on lib's private branch; `h/user` depends on
    /// `npm:lib` only from its private branch; `npm:other` (no publisher) is
    /// depended on only from app's private branch; and `npm:dup` is published
    /// on lib's main and on `h/fork`'s private branch, so app's main-branch
    /// edge to it is ambiguous with one candidate on a private ref. `keep`
    /// selects which `(repo, ref)` snapshots are built.
    fn ref_graph(keep: &[(&str, &str)]) -> Connection {
        let mk = |id: &'static str, rf: &str| {
            let mut r = Repo::new(id);
            let m = r.module(Ecosystem::Npm, "package.json", ModuleRole::Primary);
            match (id, rf) {
                ("h/lib", "refs/heads/main") => {
                    r.publish(m, "npm:lib", Some("1.5.0"));
                    r.publish(m, "npm:dup", Some("1.0.0"));
                }
                ("h/user" | "h/fork", "refs/heads/main") => {}
                ("h/user", _) => r.depend(m, "npm:lib", "^9", Scope::Compile, DepSource::Declared),
                ("h/fork", _) => r.publish(m, "npm:dup", Some("2.0.0")),
                ("h/lib", _) => {
                    r.publish(m, "npm:lib", Some("9.9.9"));
                    r.publish(m, "npm:secret-only", Some("3.0.0"));
                    r.depend(
                        m,
                        "npm:secret-dep",
                        "^1",
                        Scope::Compile,
                        DepSource::Declared,
                    );
                    // A private module that never publishes.
                    r.module(Ecosystem::Npm, "secret/package.json", ModuleRole::Primary);
                }
                ("h/app", "refs/heads/main") => {
                    r.depend(m, "npm:lib", "^1.2.0", Scope::Compile, DepSource::Declared);
                    r.depend(m, "npm:dup", "^1", Scope::Compile, DepSource::Declared);
                }
                _ => {
                    r.depend(m, "npm:lib", "^9", Scope::Compile, DepSource::Declared);
                    r.depend(m, "npm:other", "^1", Scope::Compile, DepSource::Declared);
                }
            }
            if rf != "refs/heads/main" {
                r.out.diagnostics.push(crate::model::Diagnostic {
                    provenance: prov("secret-diag.json", 1),
                    severity: crate::model::Severity::Warn,
                    code: crate::model::DiagCode::SizeCap,
                    message: "secret".into(),
                });
            }
            r
        };
        let snaps: Vec<(&'static str, &str)> = REF_GRAPH_ALL
            .iter()
            .copied()
            .filter(|p| keep.contains(p))
            .collect();
        let mut corpus = Corpus {
            repos: ["h/lib", "h/app", "h/user", "h/fork"]
                .iter()
                .map(|id| {
                    let refs: Vec<String> = snaps
                        .iter()
                        .filter(|(r, _)| r == id)
                        .map(|(_, rf)| rf.to_string())
                        .collect();
                    RepoMeta {
                        repo_id: id.to_string(),
                        clone_url: format!("https://{id}.git"),
                        ref_commits: refs.iter().map(|r| format!("c-{id}-{r}")).collect(),
                        ref_names: refs,
                        default_branch: "refs/heads/main".into(),
                        history: Default::default(),
                    }
                })
                .collect(),
            snapshots: snaps
                .iter()
                .map(|&(id, rf)| SnapshotResult {
                    snapshot: SnapshotId {
                        repo_id: id.into(),
                        ref_name: rf.into(),
                        commit: format!("c-{id}-{rf}"),
                    },
                    files_read: BTreeMap::new(),
                    bytes_read: 0,
                    output: mk(id, rf).out,
                    facts: Default::default(),
                })
                .collect(),
            repos_without_default_ref: vec![],
            history_unavailable: vec![],
        };
        let resolved = resolve::resolve(&mut corpus);
        let mut conn = Connection::open_in_memory().unwrap();
        store::write_conn(&mut conn, &corpus, &resolved, &[("tier", "test".into())]).unwrap();
        conn
    }

    /// Every query's JSON over a graph, under `vis`.
    fn all_queries(conn: &Connection, vis: &Visible) -> String {
        let f = Filters {
            include_internal: true,
            ..Filters::default()
        };
        let lib = parse_coordinate("npm:lib").unwrap();
        let out = [
            serde_json::to_string(&dependents(conn, &lib, None, &f, vis).unwrap()).unwrap(),
            serde_json::to_string(&dependencies(conn, "h/app", &f, vis).unwrap()).unwrap(),
            serde_json::to_string(&dependencies(conn, "h/lib", &f, vis).unwrap()).unwrap(),
            serde_json::to_string(&publishes(conn, "h/lib", &f, vis).unwrap()).unwrap(),
            serde_json::to_string(&resolve(conn, &lib, vis).unwrap()).unwrap(),
            serde_json::to_string(
                &impact(conn, "h/lib", &IMPACT_DEFAULT_SCOPES, 8, &f, vis).unwrap(),
            )
            .unwrap(),
        ];
        out.join("\n")
    }

    /// Queries that reach facts present only on a private ref (see
    /// [`ref_graph`]): each fails the differential if one of the per-ref
    /// filters falls back to repo level. They name private coordinates, so
    /// they are kept out of the leak check over [`all_queries`].
    fn private_only_queries(conn: &Connection, vis: &Visible) -> String {
        let f = Filters {
            include_internal: true,
            ..Filters::default()
        };
        let c = |s: &str| parse_coordinate(s).unwrap();
        let out = [
            // Publication rows on a private ref only.
            serde_json::to_string(&resolve(conn, &c("npm:secret-only"), vis).unwrap()).unwrap(),
            // A dependent only on a private ref decides external vs unknown.
            serde_json::to_string(&resolve(conn, &c("npm:other"), vis).unwrap()).unwrap(),
            // An ambiguous row whose second candidate is on a private ref.
            serde_json::to_string(&resolve(conn, &c("npm:dup"), vis).unwrap()).unwrap(),
            serde_json::to_string(&dependents(conn, &c("npm:dup"), None, &f, vis).unwrap())
                .unwrap(),
            serde_json::to_string(&dependencies(conn, "h/user", &f, vis).unwrap()).unwrap(),
            serde_json::to_string(&publishes(conn, "h/fork", &f, vis).unwrap()).unwrap(),
        ];
        out.join("\n")
    }

    /// D18 differential: adding the invisible `(repo, ref)` snapshots to the
    /// graph changes no byte of any response to a caller who sees only the
    /// main branches; and ref-level visibility is finer than repo-level.
    #[test]
    fn invisible_refs_change_no_response() {
        let full = ref_graph(&REF_GRAPH_ALL);
        let only_main = ref_graph(&REF_GRAPH_MAIN);
        let vis = Visible::Refs(
            REF_GRAPH_MAIN
                .iter()
                .map(|(r, f)| (r.to_string(), f.to_string()))
                .collect(),
        );
        let a = all_queries(&full, &vis);
        let b = all_queries(&only_main, &vis);
        assert_eq!(a, b);
        assert_eq!(
            private_only_queries(&full, &vis),
            private_only_queries(&only_main, &vis)
        );
        // The private-only facts are really there for a repo-level caller,
        // so the equality above is not vacuous.
        let c = |s: &str| parse_coordinate(s).unwrap();
        let repo_vis = only(&["h/lib", "h/app", "h/user", "h/fork"]);
        assert_eq!(
            resolve(&full, &c("npm:secret-only"), &vis).unwrap().status,
            "unknown"
        );
        assert_eq!(
            resolve(&full, &c("npm:secret-only"), &repo_vis)
                .unwrap()
                .status,
            "in-corpus"
        );
        assert_eq!(
            resolve(&full, &c("npm:other"), &vis).unwrap().status,
            "unknown"
        );
        assert_eq!(
            resolve(&full, &c("npm:other"), &repo_vis).unwrap().status,
            "external"
        );
        assert_eq!(
            resolve(&full, &c("npm:dup"), &vis).unwrap().status,
            "in-corpus"
        );
        assert_eq!(
            resolve(&full, &c("npm:dup"), &repo_vis).unwrap().status,
            "ambiguous"
        );
        let f = Filters::default();
        let p = publishes(&full, "h/lib", &f, &vis).unwrap();
        let lib = p
            .results
            .iter()
            .find(|r| r.coordinate == "npm:lib")
            .unwrap();
        assert_eq!(lib.dependent_repos, 1);
        let p = publishes(&full, "h/lib", &f, &repo_vis).unwrap();
        let lib = p
            .results
            .iter()
            .find(|r| r.coordinate == "npm:lib")
            .unwrap();
        assert_eq!(lib.dependent_repos, 2);
        let users = |v: &Visible| -> Vec<String> {
            impact(&full, "h/lib", &IMPACT_DEFAULT_SCOPES, 8, &f, v)
                .unwrap()
                .results
                .into_iter()
                .map(|r| r.repo)
                .collect()
        };
        assert_eq!(users(&vis), ["h/app"]);
        assert_eq!(users(&repo_vis), ["h/app", "h/user"]);
        // The visible edge is still there, resolved to lib's main branch.
        assert!(a.contains("h/app@main:package.json"), "{a}");
        assert!(a.contains("\"cross-repo\""), "{a}");
        // Nothing of the private refs leaks.
        for secret in [
            "secret",
            "private",
            "9.9.9",
            "2.0.0",
            "3.0.0",
            "npm:other",
            "h/fork",
            "h/user",
        ] {
            assert!(!a.contains(secret), "{secret} leaked: {a}");
        }
        // Repo-level grants see both refs.
        let repos = all_queries(&full, &only(&["h/lib", "h/app"]));
        assert!(repos.contains("9.9.9") && repos.contains("h/app@private"));
        // The publisher on another visible ref does not stand in for an
        // invisible default branch: app@main's edge to lib is masked.
        let no_lib_main = Visible::Refs(
            [("h/app", "refs/heads/main"), ("h/lib", "refs/heads/secret")]
                .iter()
                .map(|(r, f)| (r.to_string(), f.to_string()))
                .collect(),
        );
        let deps = dependencies(&full, "h/app", &Filters::default(), &no_lib_main).unwrap();
        assert!(
            deps.results.iter().all(|e| e.resolution.kind == "external"),
            "{:?}",
            deps.results
        );
    }

    fn only(repos: &[&str]) -> Visible {
        Visible::Only(repos.iter().map(|s| s.to_string()).collect())
    }

    #[test]
    fn dependents_fold_facts_rank_and_filter() {
        let conn = graph();
        let c = parse_coordinate("npm:lib").unwrap();
        let out = dependents(&conn, &c, None, &Filters::default(), &Visible::All).unwrap();
        assert_eq!(out.publisher.status, "in-corpus");
        assert_eq!(out.publisher.candidates[0].repo, "h/lib");
        // Vendored copy is not a source and its module is hidden by default.
        assert_eq!(out.publisher.non_source_copies.len(), 1);
        let repos: Vec<_> = out.results.iter().map(|e| e.repo.as_str()).collect();
        assert_eq!(repos, ["h/a", "h/app", "h/tool"]);
        let app = &out.results[1];
        assert_eq!(app.declared[0].value, "^1.2.0");
        assert_eq!(app.declared[0].cite, "h/app@main:package.json#L10");
        assert_eq!(app.locked[0].value, "1.4.0");
        assert_eq!(app.resolution.kind, "cross-repo");
        // Locked 1.4.0 vs published 1.5.0.
        assert_eq!(app.compat, "outside");
        assert_eq!(out.results[2].scopes, ["dev"]);

        // Range filter: locked 1.4.0 is in ^1.3; tool's ^2 does not meet <1.5.
        let r = dependents(
            &conn,
            &c,
            Some(">=1.3 <1.5"),
            &Filters::default(),
            &Visible::All,
        )
        .unwrap();
        let repos: Vec<_> = r.results.iter().map(|e| e.repo.as_str()).collect();
        assert_eq!(repos, ["h/a", "h/app"]);
        assert_eq!(r.hidden.filtered, 1);
        assert!(
            dependents(
                &conn,
                &c,
                Some("not a range"),
                &Filters::default(),
                &Visible::All
            )
            .is_err()
        );

        // Limit and visibility.
        let f = Filters {
            limit: 1,
            ..Filters::default()
        };
        let r = dependents(&conn, &c, None, &f, &only(&["h/lib", "h/tool"])).unwrap();
        assert_eq!(r.total, 1);
        assert_eq!(r.results[0].repo, "h/tool");
        assert!(!r.truncated);
        let r = dependents(&conn, &c, None, &f, &Visible::All).unwrap();
        assert!(r.truncated);
        assert_eq!(r.total, 3);
    }

    #[test]
    fn dependencies_mask_invisible_sources() {
        let conn = graph();
        let out = dependencies(&conn, "h/app", &Filters::default(), &Visible::All).unwrap();
        assert_eq!(out.by_kind.get("cross-repo"), Some(&2));
        assert_eq!(out.by_kind.get("ambiguous"), Some(&1));
        let dup = out
            .results
            .iter()
            .find(|e| e.coordinate == "npm:dup")
            .unwrap();
        let repos: Vec<_> = dup
            .resolution
            .candidates
            .iter()
            .map(|c| c.repo.as_str())
            .collect();
        // Non-fork upstream first, although its id sorts last.
        assert_eq!(repos, ["h/z-up", "h/a-fork"]);
        assert!(dup.resolution.candidates[1].is_fork);
        assert_eq!(
            dup.resolution.candidates[0].cite.as_deref(),
            Some("h/z-up@main:package.json#L2")
        );
        assert_eq!(dup.compat, "satisfies");
        // Hiding the fork leaves a single, cross-repo publisher.
        let one = dependencies(
            &conn,
            "h/app",
            &Filters::default(),
            &only(&["h/app", "h/z-up"]),
        )
        .unwrap();
        let dup = one
            .results
            .iter()
            .find(|e| e.coordinate == "npm:dup")
            .unwrap();
        assert_eq!(dup.resolution.kind, "cross-repo");
        assert_eq!(dup.resolution.repo.as_deref(), Some("h/z-up"));
        let r = resolve(&conn, &parse_coordinate("npm:dup").unwrap(), &Visible::All).unwrap();
        assert_eq!(r.status, "ambiguous");
        assert_eq!(
            r.fork_clusters,
            [vec!["h/z-up".to_string(), "h/a-fork".to_string()]]
        );
        assert_eq!(out.hidden.nonprimary, 1);
        assert_eq!(out.hidden.transitive, 1);
        let hidden = dependencies(
            &conn,
            "h/app",
            &Filters::default(),
            &only(&["h/app", "h/a"]),
        )
        .unwrap();
        let lib = hidden
            .results
            .iter()
            .find(|e| e.coordinate == "npm:lib")
            .unwrap();
        assert_eq!(lib.resolution.kind, "external");
        assert_eq!(lib.resolution.repo, None);
        assert_eq!(lib.compat, "unknown");
        assert!(dependencies(&conn, "h/app", &Filters::default(), &only(&["h/a"])).is_err());
    }

    #[test]
    fn publishes_and_resolve() {
        let conn = graph();
        let p = publishes(&conn, "h/lib", &Filters::default(), &Visible::All).unwrap();
        assert_eq!(p.results[0].coordinate, "npm:lib");
        // a, app and tool (any scope counts).
        assert_eq!(p.results[0].dependent_repos, 3);
        let p = publishes(&conn, "h/app", &Filters::default(), &Visible::All).unwrap();
        assert_eq!(p.total, 0);
        assert_eq!(p.non_publishing_total, 2);
        assert!(p.non_publishing.iter().any(|n| n.role == "vendored"));
        // The parser's reason is surfaced, not a generic guess.
        let root = p
            .non_publishing
            .iter()
            .find(|n| n.module == "package.json")
            .unwrap();
        assert_eq!(
            root.reason,
            "project :app is an application and applies no publishing plugin"
        );
        assert!(
            p.non_publishing
                .iter()
                .any(|n| n.cite == "h/app@main:node_modules/lib/package.json#L1")
        );

        let r = resolve(
            &conn,
            &parse_coordinate("go:example.com/m/sub/pkg").unwrap(),
            &Visible::All,
        )
        .unwrap();
        assert_eq!(r.match_kind, "go-module-prefix");
        assert_eq!(r.matched, "go:example.com/m");
        assert_eq!(r.status, "in-corpus");
        let r = resolve(
            &conn,
            &parse_coordinate("npm:left-pad").unwrap(),
            &Visible::All,
        )
        .unwrap();
        assert_eq!(r.status, "unknown"); // only a vendored module uses it
        // The publisher is invisible: the caller sees what app sees, an
        // external package.
        let r = resolve(
            &conn,
            &parse_coordinate("npm:lib").unwrap(),
            &only(&["h/app"]),
        )
        .unwrap();
        assert_eq!(r.status, "external");
        assert!(r.candidates.is_empty());
    }

    #[test]
    fn impact_is_transitive_cycle_safe_and_capped() {
        let conn = graph();
        let f = Filters::default();
        let out = impact(&conn, "h/lib", &IMPACT_DEFAULT_SCOPES, 8, &f, &Visible::All).unwrap();
        let got: Vec<_> = out
            .results
            .iter()
            .map(|r| (r.repo.as_str(), r.depth))
            .collect();
        // tool is dev-only: excluded by default scopes.
        assert_eq!(got, [("h/a", 1), ("h/app", 1), ("h/b", 2)]);
        let b = &out.results[2];
        assert_eq!(b.path.len(), 2);
        assert_eq!(b.path[0].from, "h/b");
        assert_eq!(b.path[1].to, "h/lib");
        assert!(b.path[0].cite.starts_with("h/b@main:package.json#L"));
        assert!(out.cycles_through.is_empty());
        // What the default scopes left out is named, not dropped silently.
        let excluded: Vec<_> = out
            .excluded_by_scope
            .iter()
            .map(|e| (e.repo.as_str(), e.scopes.clone()))
            .collect();
        assert_eq!(
            excluded,
            [
                (
                    "h/lint",
                    vec!["build-plugin".to_string(), "other".to_string()]
                ),
                ("h/tool", vec!["dev".to_string()]),
            ]
        );
        // Opting in follows them.
        let mut scopes = IMPACT_DEFAULT_SCOPES.to_vec();
        scopes.push(Scope::BuildPlugin);
        let tooling = impact(&conn, "h/lib", &scopes, 8, &f, &Visible::All).unwrap();
        let lint = tooling.results.iter().find(|r| r.repo == "h/lint").unwrap();
        assert_eq!(
            (lint.depth, lint.path[0].scope.as_str()),
            (3, "build-plugin")
        );
        assert_eq!(tooling.excluded_by_scope.len(), 1);
        assert_eq!(out.excluded_total, 2);
        let cut = impact(
            &conn,
            "h/lib",
            &IMPACT_DEFAULT_SCOPES,
            8,
            &Filters {
                limit: 1,
                ..Filters::default()
            },
            &Visible::All,
        )
        .unwrap();
        assert_eq!((cut.excluded_by_scope.len(), cut.excluded_total), (1, 2));
        let other = impact(&conn, "h/b", &[Scope::Other], 8, &f, &Visible::All).unwrap();
        assert_eq!(other.results[0].repo, "h/lint");

        let out = impact(&conn, "h/a", &IMPACT_DEFAULT_SCOPES, 8, &f, &Visible::All).unwrap();
        assert_eq!(out.cycles_through, ["h/b"]);
        let capped = impact(&conn, "h/lib", &IMPACT_DEFAULT_SCOPES, 1, &f, &Visible::All).unwrap();
        assert!(capped.depth_capped);
        assert_eq!(capped.total, 2);
        let with_test = impact(
            &conn,
            "h/lib",
            &[Scope::Compile, Scope::Dev],
            8,
            &f,
            &Visible::All,
        )
        .unwrap();
        assert_eq!(with_test.total, 4);
        // Invisible repos are removed before traversal: b is only reachable through a.
        let vis = impact(
            &conn,
            "h/lib",
            &IMPACT_DEFAULT_SCOPES,
            8,
            &f,
            &only(&["h/lib", "h/b", "h/app"]),
        )
        .unwrap();
        let got: Vec<_> = vis.results.iter().map(|r| r.repo.as_str()).collect();
        assert_eq!(got, ["h/app"]);

        // A caller-supplied usize::MAX neither overflows nor loses the
        // witness paths.
        let huge = impact(
            &conn,
            "h/lib",
            &IMPACT_DEFAULT_SCOPES,
            usize::MAX,
            &f,
            &Visible::All,
        )
        .unwrap();
        assert_eq!(huge.total, 3);
        assert!(huge.results.iter().all(|r| !r.path.is_empty()));
        assert_eq!(huge.results[2].path.len(), 2);
        assert_eq!(huge.max_depth, MAX_IMPACT_DEPTH);
    }

    #[test]
    fn cites_and_coordinates() {
        assert_eq!(
            cite("r", "refs/heads/main", "a/go.mod", Some(3)),
            "r@main:a/go.mod#L3"
        );
        assert_eq!(
            cite("r", "refs/tags/v1", "go.mod", None),
            "r@refs/tags/v1:go.mod"
        );
        let c = parse_coordinate("maven:com.squareup.okhttp3:okhttp").unwrap();
        assert_eq!(c.name, "com.squareup.okhttp3:okhttp");
        assert_eq!(
            parse_coordinate("pypi:Flask_SQLAlchemy").unwrap().name,
            "flask-sqlalchemy"
        );
        assert!(parse_coordinate("gradle:x").is_err());
        assert!(parse_coordinate("npm:").is_err());
        assert!(parse_coordinate("okhttp").is_err());
    }

    /// Parse `.gitmodules` fixtures with the real parser, then resolve,
    /// store and query them.
    fn gitlink_graph() -> Connection {
        use crate::gitlink::GitlinkParser;
        use crate::parser::{EcosystemParser, FileKind, Gitlink, Limits, ParseInput, SourceFile};
        // (repo id, clone url, .gitmodules, gitlinks)
        type Spec<'a> = (&'a str, &'a str, Option<&'a str>, &'a [(&'a str, &'a str)]);
        let spec: [Spec<'_>; 5] = [
            (
                "github.com/o/super",
                "https://github.com/o/super.git",
                Some(
                    "[submodule \"googletest\"]\n\tpath = third_party/googletest\n\
                     \turl = https://github.com/google/googletest.git\n\
                     [submodule \"lib\"]\n\tpath = ext/lib\n\turl = ../lib.git\n\
                     [submodule \"depot\"]\n\tpath = deps/depot\n\
                     \turl = https://chromium.googlesource.com/chromium/tools/depot_tools.git\n\
                     [submodule \"cases\"]\n\tpath = src/test/resources/cases\n\
                     \turl = git@github.com:o/cases.git\n\
                     [submodule \"up\"]\n\tpath = up\n\turl = ../../../up.git\n\
                     [submodule \"self\"]\n\tpath = docs-site\n\turl = ../super\n",
                ),
                &[
                    ("third_party/googletest", "a1"),
                    ("ext/lib", "b2"),
                    ("deps/depot", "c3"),
                    ("src/test/resources/cases", "d4"),
                    ("up", "e5"),
                    ("docs-site", "f6"),
                ],
            ),
            (
                "github.com/o/app",
                "https://github.com/o/app",
                Some(
                    "[submodule \"s\"]\n\tpath = vendor/super\n\turl = https://GitHub.com/o/super\n",
                ),
                &[("vendor/super", "99")],
            ),
            (
                "github.com/google/googletest",
                "https://github.com/google/googletest.git",
                None,
                &[],
            ),
            ("github.com/o/lib", "git@github.com:o/lib.git", None, &[]),
            (
                "github.com/o/cases",
                "https://github.com/o/cases.git",
                None,
                &[],
            ),
        ];
        let mut corpus = Corpus::default();
        for (id, url, text, links) in spec {
            let snapshot = SnapshotId {
                repo_id: id.into(),
                ref_name: "refs/heads/main".into(),
                commit: "c".into(),
            };
            let files: Vec<SourceFile> = text
                .map(|t| SourceFile {
                    path: ".gitmodules".into(),
                    blob_oid: "b".into(),
                    kind: FileKind::Manifest,
                    bytes: t.as_bytes().to_vec(),
                })
                .into_iter()
                .collect();
            let gitlinks: Vec<Gitlink> = links
                .iter()
                .map(|(p, c)| Gitlink {
                    path: (*p).into(),
                    is_text: true,
                    commit: (*c).into(),
                })
                .collect();
            let output = GitlinkParser.parse(&ParseInput {
                snapshot: &snapshot,
                files: &files,
                unread: &[],
                gitlinks: &gitlinks,
                symlinks: &[],
                superproject_url: url,
                limits: &Limits::DEFAULT,
            });
            corpus.repos.push(RepoMeta {
                repo_id: id.into(),
                clone_url: url.into(),
                ref_commits: vec![format!("c-{id}")],
                ref_names: vec!["refs/heads/main".into()],
                default_branch: "refs/heads/main".into(),
                history: Default::default(),
            });
            corpus.snapshots.push(SnapshotResult {
                snapshot,
                files_read: BTreeMap::new(),
                bytes_read: 0,
                output,
                facts: Default::default(),
            });
        }
        let resolved = resolve::resolve(&mut corpus);
        let mut conn = Connection::open_in_memory().unwrap();
        store::write_conn(&mut conn, &corpus, &resolved, &[("tier", "test".into())]).unwrap();
        conn
    }

    #[test]
    fn gitlink_edges_resolve_by_clone_url_and_flow_through_queries() {
        let conn = gitlink_graph();
        let all = Visible::All;
        let f = Filters::default();
        let deps = dependencies(&conn, "github.com/o/super", &f, &all).unwrap();
        let by: BTreeMap<&str, &EdgeOut> = deps
            .results
            .iter()
            .map(|e| (e.submodule_path.as_deref().unwrap(), e))
            .collect();
        assert_eq!(deps.hidden.nonprimary, 1, "the test-data submodule");
        assert_eq!(by.len(), 5);
        let gt = by["third_party/googletest"];
        assert_eq!(
            (gt.kind.as_str(), gt.coordinate.as_str(), gt.role.as_str()),
            (
                "gitlink",
                "git-submodule:github.com/google/googletest",
                "primary"
            )
        );
        assert_eq!(gt.module, ".gitmodules");
        assert_eq!(gt.module_name.as_deref(), Some("googletest"));
        assert_eq!(gt.scopes, ["compile"]);
        assert_eq!(gt.resolution.kind, "cross-repo");
        assert_eq!(
            gt.resolution.repo.as_deref(),
            Some("github.com/google/googletest")
        );
        assert_eq!(gt.resolution.manifest_path, None);
        assert!(gt.declared.is_empty());
        assert_eq!(gt.locked.len(), 1);
        assert_eq!(gt.locked[0].value, "a1");
        assert_eq!(gt.locked[0].source, "gitlink");
        assert_eq!(gt.locked[0].cite, "github.com/o/super@main:.gitmodules#L3");
        assert!(!gt.transitive);
        // Relative URL against the superproject's clone URL.
        let lib = by["ext/lib"];
        assert_eq!(lib.coordinate, "git-submodule:github.com/o/lib");
        assert_eq!(lib.resolution.repo.as_deref(), Some("github.com/o/lib"));
        // External rows keep a reason.
        let depot = by["deps/depot"];
        assert_eq!(depot.resolution.kind, "external");
        assert_eq!(
            depot.resolution.reason.as_deref(),
            Some(crate::gitlink::NO_CORPUS_REPO)
        );
        let up = by["up"];
        assert_eq!(up.resolution.kind, "external");
        assert!(
            up.resolution
                .reason
                .as_deref()
                .unwrap()
                .contains("climbs above")
        );
        assert_eq!(up.coordinate, "git-submodule:../../../up.git");
        let me = by["docs-site"];
        assert_eq!(
            (me.resolution.kind.as_str(), me.resolution.reason.as_deref()),
            ("external", Some(crate::gitlink::SELF_URL))
        );

        // impact follows gitlinks by default, transitively.
        let out = impact(
            &conn,
            "github.com/google/googletest",
            &IMPACT_DEFAULT_SCOPES,
            8,
            &f,
            &all,
        )
        .unwrap();
        let got: Vec<_> = out
            .results
            .iter()
            .map(|r| (r.repo.as_str(), r.depth))
            .collect();
        assert_eq!(got, [("github.com/o/super", 1), ("github.com/o/app", 2)]);
        let hop = &out.results[1].path[0];
        assert_eq!(
            (
                hop.kind.as_str(),
                hop.coordinate.as_str(),
                hop.cite.as_str()
            ),
            (
                "gitlink",
                "git-submodule:github.com/o/super",
                "github.com/o/app@main:.gitmodules#L3"
            )
        );
        // A test-data submodule is a fixture: only with include_nonprimary.
        let cases = |f: &Filters| {
            impact(
                &conn,
                "github.com/o/cases",
                &IMPACT_DEFAULT_SCOPES,
                8,
                f,
                &all,
            )
            .unwrap()
            .total
        };
        assert_eq!(cases(&f), 0);
        let nonprimary = Filters {
            include_nonprimary: true,
            ..Filters::default()
        };
        assert_eq!(cases(&nonprimary), 2);

        // dependents / resolve by any spelling of the URL.
        let c = parse_coordinate("git-submodule:git@github.com:google/googletest.git").unwrap();
        let d = dependents(&conn, &c, None, &f, &all).unwrap();
        assert_eq!(d.total_repos, 1);
        assert_eq!(d.results[0].repo, "github.com/o/super");
        assert_eq!(d.publisher.status, "in-corpus");
        assert_eq!(d.publisher.match_kind, "clone-url");
        assert_eq!(
            d.publisher.candidates[0].repo,
            "github.com/google/googletest"
        );
        let r = resolve(
            &conn,
            &parse_coordinate("git-submodule:chromium.googlesource.com/chromium/tools/depot_tools")
                .unwrap(),
            &all,
        )
        .unwrap();
        assert_eq!((r.status.as_str(), r.dependent_repos), ("external", 1));

        // D18: a submodule of an invisible repo reads like one of a repo
        // outside the corpus.
        let vis = only(&["github.com/o/super"]);
        let masked = dependencies(&conn, "github.com/o/super", &f, &vis).unwrap();
        let gt = masked
            .results
            .iter()
            .find(|e| e.submodule_path.as_deref() == Some("third_party/googletest"))
            .unwrap();
        let depot = masked
            .results
            .iter()
            .find(|e| e.submodule_path.as_deref() == Some("deps/depot"))
            .unwrap();
        assert_eq!(
            serde_json::to_value(&gt.resolution).unwrap(),
            serde_json::to_value(&depot.resolution).unwrap()
        );
        let r = resolve(&conn, &c, &vis).unwrap();
        assert!(r.candidates.is_empty());
        assert_eq!(r.status, "external");
        // D18 at (repo, ref): the superproject's dependent row counts only
        // through a visible ref of it.
        let refs = |rf: &str| {
            Visible::Refs(
                [
                    ("github.com/o/super".to_string(), rf.to_string()),
                    (
                        "github.com/google/googletest".to_string(),
                        "refs/heads/main".to_string(),
                    ),
                ]
                .into_iter()
                .collect(),
            )
        };
        let seen = resolve(&conn, &c, &refs("refs/heads/main")).unwrap();
        assert_eq!(
            (seen.status.as_str(), seen.dependent_repos),
            ("in-corpus", 1)
        );
        let other = resolve(&conn, &c, &refs("refs/tags/v1")).unwrap();
        assert_eq!(
            (other.status.as_str(), other.dependent_repos),
            ("in-corpus", 0)
        );

        // Submodule checkouts are not package modules that fail to publish.
        let p = publishes(&conn, "github.com/o/super", &f, &all).unwrap();
        assert_eq!((p.total, p.non_publishing_total), (0, 0));
    }

    /// Where the only edge to `coordinate` goes with a version filter:
    /// `Some(true)` kept, `Some(false)` left out, `None` kept as unknown.
    fn filtered(
        eco: Ecosystem,
        manifest: &str,
        coordinate: &str,
        rows: &[(&str, DepSource)],
        range: &str,
    ) -> Option<bool> {
        let conn = one_edge(eco, manifest, coordinate, rows);
        filtered_in(&conn, coordinate, range)
    }

    /// The graph of one repository whose only edge has these rows.
    fn one_edge(
        eco: Ecosystem,
        manifest: &str,
        coordinate: &str,
        rows: &[(&str, DepSource)],
    ) -> Connection {
        let mut app = Repo::new("h/app");
        let m = app.module(eco, manifest, ModuleRole::Primary);
        for (value, source) in rows {
            app.depend(m, coordinate, value, Scope::Compile, *source);
        }
        graph_of(vec![app])
    }

    /// The graph of these repositories, each with its default branch.
    fn graph_of(all: Vec<Repo>) -> Connection {
        let main = || "refs/heads/main".to_string();
        let metas = all.iter().map(|r| RepoMeta {
            repo_id: r.id.into(),
            clone_url: format!("https://{}.git", r.id),
            ref_commits: vec!["c".into()],
            ref_names: vec![main()],
            default_branch: main(),
            history: Default::default(),
        });
        let mut corpus = Corpus {
            repos: metas.collect(),
            repos_without_default_ref: vec![],
            history_unavailable: vec![],
            ..Corpus::default()
        };
        let snapshots = all.into_iter().map(|r| SnapshotResult {
            snapshot: SnapshotId {
                repo_id: r.id.into(),
                ref_name: main(),
                commit: "c".into(),
            },
            files_read: BTreeMap::new(),
            bytes_read: 0,
            output: r.out,
            facts: Default::default(),
        });
        corpus.snapshots = snapshots.collect();
        let resolved = resolve::resolve(&mut corpus);
        let mut conn = Connection::open_in_memory().unwrap();
        store::write_conn(&mut conn, &corpus, &resolved, &[]).unwrap();
        conn
    }

    /// Many modules with many notes each: what `publishes` reads grows with the
    /// size of the graph, for those that publish and for those that do not.
    #[test]
    fn publishes_reads_the_notes_of_a_repository_once() {
        let note = |path: &str, message: String| crate::model::Diagnostic {
            provenance: prov(path, 1),
            severity: crate::model::Severity::Info,
            code: crate::model::DiagCode::UnevaluatedExpression,
            message,
        };
        let conn = |n: usize, publish: bool| {
            let mut r = Repo::new("h/many");
            for i in 0..n {
                let path = format!("p{i}/A.csproj");
                let m = r.module(Ecosystem::Nuget, &path, ModuleRole::Primary);
                if publish {
                    r.publish(m, &format!("nuget:p{i}"), None);
                }
                for k in 0..20 {
                    r.out.diagnostics.push(note(&path, format!("note {k}")));
                }
                if i % 3 == 0 {
                    let open = publish_unknown::note(&path);
                    let why = |k: usize| format!("reason {k} of {i}; no publication");
                    let more = [open, why(1), why(2)].map(|m| note(&path, m));
                    r.out.diagnostics.extend(more);
                }
            }
            graph_of(vec![r])
        };
        let f = Filters {
            limit: usize::MAX,
            ..Filters::default()
        };
        for publish in [true, false] {
            let steps = |n: usize| {
                let conn = conn(n, publish);
                crate::work::steps_of(|| {
                    let out = publishes(&conn, "h/many", &f, &Visible::All).unwrap();
                    let of = |path: &str| {
                        path.trim_matches(|c: char| !c.is_ascii_digit())
                            .parse::<usize>()
                            .unwrap()
                    };
                    assert_eq!(
                        (out.total, out.non_publishing_total),
                        if publish { (n, 0) } else { (0, n) }
                    );
                    for p in &out.results {
                        assert_eq!(p.publish_unknown, of(&p.module) % 3 == 0, "{p:?}");
                    }
                    for p in &out.non_publishing {
                        // The first of the two.
                        let i = of(&p.module);
                        let first = p.reason == format!("reason 1 of {i}");
                        assert_eq!(first, i % 3 == 0, "{p:?}");
                    }
                })
            };
            let (few, many) = (steps(40), steps(160));
            assert!(many < 6 * few, "{publish}: {few} {many}");
        }
    }

    /// An earlier release that a package is only compared with: nothing counts it,
    /// and each answer names who does so.
    #[test]
    fn an_earlier_release_to_compare_with_is_no_use() {
        let uses = |id: &'static str, rows: &[(&str, DepSource)]| {
            let mut r = Repo::new(id);
            let m = r.module(Ecosystem::Nuget, "A.csproj", ModuleRole::Primary);
            for (name, source) in rows {
                r.depend(m, name, "1.0.0", Scope::Compile, *source);
            }
            r
        };
        let old = ("nuget:old", DepSource::SdkBaseline);
        let mut lib = Repo::new("h/old");
        let m = lib.module(Ecosystem::Nuget, "Old.csproj", ModuleRole::Primary);
        lib.publish(m, "nuget:old", Some("2.0.0"));
        let conn = graph_of(vec![
            uses("h/both", &[old, ("nuget:old", DepSource::Declared)]),
            uses("h/base", &[old, ("nuget:gone", DepSource::SdkBaseline)]),
            lib,
            uses("h/use", &[("nuget:old", DepSource::Declared)]),
        ]);
        let (c, all) = (parse_coordinate("nuget:old").unwrap(), Visible::All);
        let f = Filters::default();
        let out = dependents(&conn, &c, None, &f, &all).unwrap();
        let numbers = (out.total, out.total_repos, out.total_baselines);
        assert_eq!(numbers, (2, 2, 1));
        let repos: Vec<&str> = out.results.iter().map(|e| e.repo.as_str()).collect();
        assert_eq!(repos, ["h/both", "h/use", "h/base"]);
        assert_eq!(out.publisher.dependent_repos, 2);
        // It is there when the limit cuts others.
        let one = Filters {
            limit: 2,
            ..f.clone()
        };
        let out = dependents(&conn, &c, None, &one, &all).unwrap();
        assert!(out.truncated && out.total_baselines == 1);

        let out = publishes(&conn, "h/old", &f, &all).unwrap();
        assert_eq!(out.results[0].dependent_repos, 2);
        let scopes = &IMPACT_DEFAULT_SCOPES;
        let out = impact(&conn, "h/old", scopes, 5, &f, &all).unwrap();
        let repos: Vec<&str> = out.results.iter().map(|r| r.repo.as_str()).collect();
        assert_eq!((repos, out.total_baselines), (vec!["h/both", "h/use"], 1));
        let only = &out.baselines[0];
        let said = [&only.repo, &only.coordinate, &only.source].map(String::as_str);
        assert_eq!(said, ["h/base", "nuget:old", "sdk-baseline"]);
        // Who may not see the repository learns nothing of it.
        let some = ["h/both", "h/old", "h/use"].map(|r| (r.to_string(), "refs/heads/main".into()));
        let some = Visible::Refs(some.into_iter().collect());
        let out = impact(&conn, "h/old", scopes, 5, &f, &some).unwrap();
        assert_eq!((out.total_baselines, out.baselines), (0, vec![]));

        // Known here, and used by none.
        let gone = parse_coordinate("nuget:gone").unwrap();
        let out = super::resolve(&conn, &gone, &all).unwrap();
        assert_eq!((out.status.as_str(), out.dependent_repos), ("external", 0));
    }

    fn filtered_in(conn: &Connection, coordinate: &str, range: &str) -> Option<bool> {
        let c = parse_coordinate(coordinate).unwrap();
        let out = dependents(conn, &c, Some(range), &Filters::default(), &Visible::All).unwrap();
        match &out.results[..] {
            [] => {
                assert_eq!(out.hidden.filtered, 1);
                Some(false)
            }
            [e] => (!e.version_unknown).then_some(true),
            more => panic!("{more:?}"),
        }
    }

    #[test]
    fn a_locked_version_that_cannot_be_read_is_not_outside() {
        let npm = |rows: &[(&str, DepSource)]| {
            filtered(Ecosystem::Npm, "package.json", "npm:x", rows, "^1.0.0")
        };
        let (locked, declared) = (DepSource::Locked, DepSource::Declared);
        assert_eq!(npm(&[("^1", declared), ("1.2.0", locked)]), Some(true));
        assert_eq!(npm(&[("^1", declared), ("2.0.0", locked)]), Some(false));
        assert_eq!(npm(&[("^2", declared), ("a-commit", locked)]), None);
        // Another lock that is outside does not settle it.
        assert_eq!(
            npm(&[("^1", declared), ("2.0.0", locked), ("a-commit", locked)]),
            None
        );
    }

    /// Gradle takes a declared version or any above it; a `pom.xml` takes it.
    #[test]
    fn a_declared_version_is_a_minimum_in_a_gradle_build() {
        let of = |manifest: &str, range: &str| {
            let rows = [("1.5", DepSource::Declared)];
            filtered(Ecosystem::Maven, manifest, "maven:g:a", &rows, range)
        };
        assert_eq!(of("build.gradle.kts", "[1.6,2)"), Some(true));
        assert_eq!(of("build.gradle.kts", "[1.0,1.4)"), Some(false));
        // Gradle takes `1.5.0-rc` over `1.5`, and Maven has it in the range.
        assert_eq!(of("build.gradle.kts", "[1.0,1.5)"), None);
        assert_eq!(of("pom.xml", "[1.6,2)"), Some(false));
        assert_eq!(of("pom.xml", "[1.5,2)"), Some(true));
    }

    /// Where the orders of Maven and Gradle disagree, the filter cannot tell.
    #[test]
    fn a_gradle_build_is_filtered_by_both_orders() {
        let of = |manifest: &str, source: DepSource, range: &str| {
            let rows = [("1.0.0.SP1", DepSource::Declared), ("1.0.0.SP1", source)];
            filtered(Ecosystem::Maven, manifest, "maven:g:a", &rows, range)
        };
        for source in [DepSource::Declared, DepSource::Locked] {
            assert_eq!(of("build.gradle", source, "(,1.0.0]"), None);
            assert_eq!(of("build.gradle", source, "(,0.9]"), Some(false));
            assert_eq!(of("build.gradle", source, "[0.9,2)"), Some(true));
            assert_eq!(of("pom.xml", source, "(,1.0.0]"), Some(false));
        }
    }

    /// A declared range is read as its manifest is, not as a question: npm
    /// has no commas, and a pom's bare version is that version.
    #[test]
    fn a_declared_range_is_read_by_the_grammar_of_the_manifest() {
        let of = |eco, manifest: &str, declared: &str, range: &str| {
            let coordinate = format!("{}:g:a", eco);
            let coordinate = match eco {
                Ecosystem::Maven => coordinate.as_str(),
                _ => "npm:x",
            };
            let rows = [(declared, DepSource::Declared)];
            filtered(eco, manifest, coordinate, &rows, range)
        };
        let npm = Ecosystem::Npm;
        assert_eq!(
            of(npm, "package.json", ">=2.0.0 <3.0.0", "^1.0.0"),
            Some(false)
        );
        assert_eq!(of(npm, "package.json", ">=2.0.0, <3.0.0", "^1.0.0"), None);
        assert_eq!(of(npm, "package.json", ">=1.0.0, <3.0.0", "^1.0.0"), None);
        let maven = Ecosystem::Maven;
        assert_eq!(of(maven, "pom.xml", "[2.0,3.0)", "[1.0,2.0)"), Some(false));
        assert_eq!(
            of(maven, "pom.xml", "[2.0,3.0),[1.0,2.0)", "[1.0,2.0)"),
            None
        );
    }

    /// A version that only an evaluation of the build can tell is not said to
    /// be in a range or outside of it; one from a lockfile is.
    #[test]
    fn a_declaration_that_needs_evaluation_is_not_filtered() {
        for (eco, manifest, c, value, range) in [
            (Ecosystem::Maven, "pom.xml", "maven:g:a", "1.0", "[2.0,)"),
            (
                Ecosystem::Maven,
                "build.gradle",
                "maven:g:a",
                "3.0",
                "[1.0,2.0)",
            ),
            (Ecosystem::Nuget, "App.csproj", "nuget:x", "[1.0]", "[2.0,)"),
        ] {
            for (source, then) in [
                (DepSource::Declared, None),
                (DepSource::Locked, Some(false)),
            ] {
                let value = match source {
                    DepSource::Locked => value.trim_matches(['[', ']']),
                    _ => value,
                };
                let rows = [(value, DepSource::Declared), (value, source)];
                let conn = one_edge(eco, manifest, c, &rows);
                conn.execute_batch("DELETE FROM bf_fact").unwrap();
                assert_eq!(filtered_in(&conn, c, range), Some(false), "{manifest}");
                conn.execute_batch("UPDATE dependency SET constraint_parsed = 0")
                    .unwrap();
                assert_eq!(filtered_in(&conn, c, range), then, "{manifest} {source:?}");
            }
        }
    }

    /// Without build facts nobody knows of an override or a patch, and what
    /// was compared by other rules is not repeated.
    #[test]
    fn a_graph_of_another_version_settles_less() {
        let (declared, locked) = (DepSource::Declared, DepSource::Locked);
        for (eco, manifest, c, rows, now, then) in [
            (
                Ecosystem::Npm,
                "package.json",
                "npm:x",
                [("2.0.0", declared)],
                Some(false),
                None,
            ),
            (
                Ecosystem::Cargo,
                "Cargo.toml",
                "cargo:x",
                [("=2.0.0", declared)],
                Some(false),
                None,
            ),
            (
                Ecosystem::Go,
                "go.mod",
                "go:example.com/x",
                [("v2.0.0", declared)],
                Some(false),
                None,
            ),
            (
                Ecosystem::Npm,
                "package.json",
                "npm:x",
                [("2.0.0", locked)],
                Some(false),
                Some(false),
            ),
            (
                Ecosystem::Pypi,
                "setup.py",
                "pypi:x",
                [("==2.0.0", declared)],
                Some(false),
                Some(false),
            ),
        ] {
            let conn = one_edge(eco, manifest, c, &rows);
            // A lone lockfile row is transitive: count it too.
            let asked = |conn: &Connection| {
                let range = if eco == Ecosystem::Pypi {
                    "<2"
                } else {
                    "^1.0.0"
                };
                let f = Filters {
                    include_transitive: true,
                    ..Filters::default()
                };
                let c = parse_coordinate(c).unwrap();
                let out = dependents(conn, &c, Some(range), &f, &Visible::All).unwrap();
                out.results
                    .first()
                    .map_or(Some(false), |e| (!e.version_unknown).then_some(true))
            };
            assert_eq!(asked(&conn), now, "{c} {rows:?}");
            conn.execute_batch("UPDATE meta SET value = '5' WHERE key = 'bf_resolver_version'")
                .unwrap();
            assert_eq!(asked(&conn), then, "{c} {rows:?}");
        }
        let conn = graph();
        let of = |vis: &Visible| {
            let c = parse_coordinate("npm:lib").unwrap();
            let out = dependents(&conn, &c, None, &Filters::default(), vis).unwrap();
            let app = out.results.into_iter().find(|e| e.repo == "h/app").unwrap();
            (app.compat, app.compat_note)
        };
        let some = Visible::Only(["h/app".to_string(), "h/lib".to_string()].into());
        assert_eq!(of(&Visible::All).0, "outside");
        conn.execute_batch("UPDATE meta SET value = '5' WHERE key = 'bf_resolver_version'")
            .unwrap();
        for vis in [&Visible::All, &some] {
            let want = (
                "unknown".to_string(),
                Some(COMPAT_OF_ANOTHER_VERSION.to_string()),
            );
            assert_eq!(of(vis), want);
        }
    }
}
