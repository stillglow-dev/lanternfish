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

use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque};
use std::rc::Rc;

use anyhow::{Result, bail};
use rusqlite::{Connection, OptionalExtension, Row, params};
use serde::Serialize;

use crate::model::{Coordinate, Ecosystem, Scope, canonical_git_url};
use crate::resolve::ForkClusters;
use crate::version::{Range, Version, parse_range};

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
    /// Whether facts of `repo` at `ref_name` may be shown. Of a repo as a
    /// whole [`in_graph`] says whether an answer may name it.
    pub fn sees_ref(&self, repo: &str, ref_name: &str) -> bool {
        match self {
            Visible::All => true,
            Visible::Only(s) => s.contains(repo),
            Visible::Refs(s) => s.contains(&(repo.to_string(), ref_name.to_string())),
        }
    }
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
    pub(crate) res_via: String,
    pub(crate) res_repo: Option<String>,
    pub(crate) res_manifest: Option<String>,
    pub(crate) res_reason: Option<String>,
    pub(crate) compat: String,
    pub(crate) compat_note: Option<String>,
    pub(crate) path: String,
    pub(crate) line: Option<u32>,
    /// Stored `published_{form,how,why}`.
    pub(crate) published: StoredPublished,
}

const DEP_SELECT: &str =
    "SELECT d.id, s.repo_id, s.ref_name, m.id, m.manifest_path, m.name, m.role,
    d.ecosystem, d.name, d.constraint_raw, d.constraint_parsed, d.locked_version, d.scope, d.source,
    d.lock_only, d.res_kind, d.res_repo_id, d.res_manifest_path, d.res_reason, d.compat,
    d.compat_note, d.path, d.line, m.path, d.res_via";
const DEP_FROM: &str =
    "FROM dependency d JOIN module m ON m.id = d.module_id JOIN snapshot s ON s.id = d.snapshot_id";

/// Stored `published_{form,how,why}` of one row.
pub(crate) type StoredPublished = (Option<String>, Option<String>, Option<String>);

/// The `published_{form,how,why}` columns.
fn published_cols(alias: &str) -> String {
    format!("{alias}.published_form, {alias}.published_how, {alias}.published_why")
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
/// the corpus is (`unchecked` / `external_parent`).
pub(crate) fn masked_published(
    conn: &Connection,
    dep_id: i64,
    stored: &StoredPublished,
    vis: &Visible,
) -> Result<Option<PubVerdict>> {
    use crate::model::published_why as why;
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
    if stored.2.as_deref() == Some(why::PACKAGE_METADATA_UNKNOWN) {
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
    let (kind, res_module, of): (String, Option<i64>, _) = conn
        .prepare_cached(
            "SELECT d.res_kind, d.res_module_id, s.repo_id, d.ecosystem, d.name, d.res_via,
                    d.res_repo_id
               FROM dependency d JOIN snapshot s ON s.id = d.snapshot_id WHERE d.id = ?1",
        )?
        .query_row(params![dep_id], |r| {
            let of = Crossing {
                repo: r.get(2)?,
                ecosystem: r.get(3)?,
                name: r.get(4)?,
                via: r.get(5)?,
                res_repo: r.get(6)?,
            };
            Ok((r.get(0)?, r.get(1)?, of))
        })?;
    let modules: Vec<i64> = match kind.as_str() {
        "cross-repo" | "ambiguous" if !matches!(vis, Visible::All) => Targets::new(conn, vis)
            .unranked(&of)?
            .iter()
            .filter_map(|t| t.publisher.as_ref().map(|p| p.module))
            .collect(),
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
        res_via: r.get(24)?,
        published: (r.get(25)?, r.get(26)?, r.get(27)?),
    })
}

pub(crate) fn dep_rows(
    conn: &Connection,
    where_sql: &str,
    p: &[&dyn rusqlite::ToSql],
) -> Result<Vec<DepRow>> {
    let cols = published_cols("d");
    let sql = format!("{DEP_SELECT}, {cols} {DEP_FROM} WHERE {where_sql} ORDER BY d.id");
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

/// In a note: the caller sees a tag of a candidate or of its cluster, or any
/// default branch, that git could not read. So another one may be the upstream.
const FORK_RANK_INCOMPLETE: &str = "fork_rank_incomplete";

/// The fork clusters that one caller sees, and which of the refs that they see
/// could not be read.
#[derive(Debug, Default)]
pub(crate) struct ForkView {
    clusters: ForkClusters,
    /// Repos with such a tag.
    unread: HashSet<String>,
    /// There is such a default branch. Its repo can belong to any cluster.
    root_unread: bool,
}

impl ForkView {
    /// The notes for an answer that shows these repos as candidates.
    fn notes<'c>(&self, shown: impl IntoIterator<Item = &'c str>) -> Vec<String> {
        let open = |repo: &str| match self.clusters.cluster_of(repo) {
            Some(c) => {
                let mut of = self.clusters.clusters[c].iter();
                of.any(|r| self.unread.contains(r))
            }
            None => self.unread.contains(repo),
        };
        let open = shown.into_iter().any(|r| self.root_unread || open(r));
        let note = open.then(|| FORK_RANK_INCOMPLETE.to_string());
        note.into_iter().collect()
    }
}

/// The fork clusters as `vis` sees them (R44): recomputed by
/// [`ForkClusters::detect`] over only the pinned refs `vis` admits, so a
/// ref the caller cannot see never moves the upstream, `is_fork` or a
/// cluster. [`Visible::All`] reads the stored clusters, which are the same
/// computation over every ref. Every graph that is opened has the per-ref
/// inputs; one that has lost them gives an error, never an answer without forks.
pub(crate) fn fork_view(conn: &Connection, vis: &Visible) -> Result<ForkView> {
    if matches!(vis, Visible::All) {
        let mut st = conn
            .prepare_cached("SELECT cluster, repo_id FROM fork_cluster ORDER BY cluster, rank")?;
        let mut clusters: BTreeMap<i64, Vec<String>> = BTreeMap::new();
        for r in st.query_map([], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?)))? {
            let (c, repo) = r?;
            clusters.entry(c).or_default().push(repo);
        }
        let of = "SELECT DISTINCT repo_id FROM fork_ref WHERE tag_unread";
        let mut st = conn.prepare_cached(of)?;
        let rows = st.query_map([], |r| r.get(0))?;
        let unread = rows.collect::<rusqlite::Result<_>>()?;
        let any = "SELECT EXISTS (SELECT 1 FROM fork_repo WHERE root_unread)";
        let root_unread = conn.query_row(any, [], |r| r.get(0))?;
        return Ok(ForkView {
            clusters: ForkClusters::from_clusters(clusters.into_values().collect()),
            unread,
            root_unread,
        });
    }
    let mut metas: BTreeMap<String, crate::RepoMeta> = BTreeMap::new();
    let mut st = conn.prepare_cached(
        "SELECT repo_id, default_branch, first_parent_root, root_unread FROM fork_repo
          ORDER BY repo_id",
    )?;
    for r in st.query_map([], |r| {
        Ok((
            r.get::<_, String>(0)?,
            r.get::<_, String>(1)?,
            r.get::<_, Option<String>>(2)?,
            r.get::<_, bool>(3)?,
        ))
    })? {
        let (repo, default_branch, root, root_unread) = r?;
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
                    root_unread,
                    ..crate::History::default()
                },
            },
        );
    }
    let mut st = conn.prepare_cached(
        "SELECT repo_id, ref_name, commit_id, tag_time, tag_unread FROM fork_ref
          ORDER BY repo_id, seq",
    )?;
    for r in st.query_map([], |r| {
        Ok((
            r.get::<_, String>(0)?,
            r.get::<_, String>(1)?,
            r.get::<_, String>(2)?,
            r.get::<_, Option<i64>>(3)?,
            r.get::<_, bool>(4)?,
        ))
    })? {
        let (repo, name, commit, time, unread) = r?;
        if let Some(m) = metas.get_mut(&repo) {
            if let Some(t) = time {
                m.history.tag_times.insert(name.clone(), t);
            }
            if unread {
                m.history.tags_unread.insert(name.clone());
            }
            m.ref_names.push(name);
            m.ref_commits.push(commit);
        }
    }
    let visible: Vec<crate::RepoMeta> = metas
        .values()
        .filter_map(|m| m.visible(|n| vis.sees_ref(&m.repo_id, n)))
        .collect();
    let unread = visible.iter().filter(|m| !m.history.tags_unread.is_empty());
    let unread = unread.map(|m| m.repo_id.clone());
    Ok(ForkView {
        unread: unread.collect(),
        root_unread: visible.iter().any(|m| m.history.root_unread),
        clusters: ForkClusters::detect(&visible),
    })
}

/// [`fork_view`], computed at most once per answer and only when a row
/// needs it.
pub(crate) struct Forks<'a> {
    conn: &'a Connection,
    vis: &'a Visible,
    cell: std::cell::OnceCell<ForkView>,
}

impl<'a> Forks<'a> {
    pub(crate) fn new(conn: &'a Connection, vis: &'a Visible) -> Self {
        Forks {
            conn,
            vis,
            cell: std::cell::OnceCell::new(),
        }
    }

    fn get(&self) -> Result<&ForkView> {
        if let Some(f) = self.cell.get() {
            return Ok(f);
        }
        let f = fork_view(self.conn, self.vis)?;
        Ok(self.cell.get_or_init(|| f))
    }
}

/// The stored candidates of row `dep_id`, best first, for a caller who sees
/// every ref.
fn stored_candidates(conn: &Connection, dep_id: i64) -> Result<Vec<CandidateOut>> {
    // Each candidate cites the publication of the dependency's coordinate in
    // the candidate module (the first one, if a module repeats it).
    let mut st = conn.prepare_cached(
        "SELECT c.repo_id, c.manifest_path, c.version, c.confidence, c.is_fork,
                (SELECT s.ref_name || char(31) || p.path || char(31) || IFNULL(p.line, '')
                   FROM publication p JOIN snapshot s ON s.id = p.snapshot_id
                  WHERE p.module_id = c.module_id AND p.ecosystem = d.ecosystem AND p.name = d.name
                  ORDER BY p.id LIMIT 1)
           FROM dep_candidate c JOIN dependency d ON d.id = c.dependency_id
          WHERE c.dependency_id = ?1 ORDER BY c.rank",
    )?;
    let rows = st.query_map(params![dep_id], |r| {
        let repo: String = r.get(0)?;
        let at: Option<String> = r.get(5)?;
        let cite = at.and_then(|a| {
            let mut it = a.split('\u{1f}');
            let (ref_name, path, line) = (it.next()?, it.next()?, it.next()?);
            Some(cite(&repo, ref_name, path, line.parse().ok()))
        });
        Ok(CandidateOut {
            repo,
            manifest_path: r.get(1)?,
            version: r.get(2)?,
            confidence: r.get(3)?,
            is_fork: r.get(4)?,
            cite,
        })
    })?;
    Ok(rows.collect::<rusqlite::Result<_>>()?)
}

/// What a dependency row says about where it comes from: its repo and
/// coordinate, and the stored `res_{via,repo_id}`.
struct Crossing {
    repo: String,
    ecosystem: String,
    name: String,
    via: String,
    res_repo: Option<String>,
}

/// An indexed publication the caller sees.
struct Publisher {
    repo: String,
    default_ref: bool,
    module: i64,
    manifest_path: String,
    version: Option<String>,
    confidence: String,
    cite: String,
}

/// A repo that a dependency of another one comes from.
struct Target {
    repo: String,
    is_fork: bool,
    /// What it publishes the coordinate with. `None`: the row names the repo
    /// by its URL, and no ref the caller sees publishes the coordinate.
    publisher: Option<Rc<Publisher>>,
}

/// Who publishes one coordinate, in the order of the graph.
type Publishers = Rc<Vec<Rc<Publisher>>>;

/// Where dependencies on other repos come from, for a caller who does not see
/// every ref, within one answer.
///
/// The build stores one publisher for each repo and row, chosen over every
/// ref. The caller may not see that one and yet see another ref of the repo
/// that publishes the same. So the choice of [`crate::resolve`] (steps 2 and
/// 4) is made again here, among the publications the caller sees.
struct Targets<'a> {
    conn: &'a Connection,
    vis: &'a Visible,
    forks: Forks<'a>,
    /// By ecosystem and name.
    publishers: RefCell<HashMap<(String, String), Publishers>>,
    /// The repos that the caller sees with the clone URL of the key.
    by_url: RefCell<HashMap<String, Rc<Vec<String>>>>,
}

impl<'a> Targets<'a> {
    fn new(conn: &'a Connection, vis: &'a Visible) -> Self {
        Targets {
            conn,
            vis,
            forks: Forks::new(conn, vis),
            publishers: RefCell::default(),
            by_url: RefCell::default(),
        }
    }

    /// The repos with the clone URL of `repo`, itself included, as far as the
    /// caller sees them, by repo id. A row that names a URL holds one of them.
    fn of_url(&self, repo: &str) -> Result<Rc<Vec<String>>> {
        if let Some(of) = self.by_url.borrow().get(repo) {
            return Ok(of.clone());
        }
        let mut st = self.conn.prepare_cached(
            "SELECT o.repo_id FROM repo_same_url r JOIN repo_same_url o ON o.url = r.url
              WHERE r.repo_id = ?1 ORDER BY o.repo_id",
        )?;
        let rows = st.query_map(params![repo], |r| r.get(0))?;
        let mut of: Vec<String> = rows.collect::<rusqlite::Result<_>>()?;
        if of.is_empty() {
            of.push(repo.to_string());
        }
        if !matches!(self.vis, Visible::All) {
            let mut seen = Vec::with_capacity(of.len());
            for r in of {
                if in_graph(self.conn, &r, self.vis)? {
                    seen.push(r);
                }
            }
            of = seen;
        }
        let of = Rc::new(of);
        let mut by_url = self.by_url.borrow_mut();
        by_url.insert(repo.to_string(), of.clone());
        Ok(of)
    }

    /// Whether what is stored for a row is its answer: the caller sees every
    /// ref, and the row does not stand for several repos with one URL.
    fn as_stored(&self, via: &str, res_repo: Option<&str>) -> Result<bool> {
        Ok(matches!(self.vis, Visible::All)
            && match res_repo {
                Some(repo) if via == "git-url" => self.of_url(repo)?.len() < 2,
                _ => true,
            })
    }

    /// Who publishes a coordinate, as far as the caller sees.
    fn publishers(&self, ecosystem: &str, name: &str) -> Result<Publishers> {
        let key = (ecosystem.to_string(), name.to_string());
        if let Some(p) = self.publishers.borrow().get(&key) {
            return Ok(p.clone());
        }
        let mut st = self.conn.prepare_cached(
            "SELECT s.repo_id, s.ref_name,
                    (SELECT f.default_branch FROM fork_repo f WHERE f.repo_id = s.repo_id),
                    p.module_id, m.manifest_path, p.version, p.confidence, p.path, p.line
               FROM publication p JOIN module m ON m.id = p.module_id
               JOIN snapshot s ON s.id = p.snapshot_id
              WHERE p.ecosystem = ?1 AND p.name = ?2 AND p.indexed = 1 ORDER BY p.id",
        )?;
        let mut all = Vec::new();
        let mut rows = st.query(params![ecosystem, name])?;
        while let Some(r) = rows.next()? {
            let (repo, ref_name): (String, String) = (r.get(0)?, r.get(1)?);
            if !self.vis.sees_ref(&repo, &ref_name) {
                continue;
            }
            let default: Option<String> = r.get(2)?;
            let path: String = r.get(7)?;
            all.push(Rc::new(Publisher {
                default_ref: default.as_deref() == Some(ref_name.as_str()),
                module: r.get(3)?,
                manifest_path: r.get(4)?,
                version: r.get(5)?,
                confidence: r.get(6)?,
                cite: cite(&repo, &ref_name, &path, r.get(8)?),
                repo,
            }));
        }
        let all = Rc::new(all);
        self.publishers.borrow_mut().insert(key, all.clone());
        Ok(all)
    }

    /// The notes for these candidates of a row.
    fn notes(&self, of: &[CandidateOut]) -> Result<Vec<String>> {
        if of.is_empty() {
            return Ok(Vec::new());
        }
        Ok(self.forks.get()?.notes(of.iter().map(|c| c.repo.as_str())))
    }

    /// The repos that a `cross-repo` or `ambiguous` row comes from, by repo
    /// id. None: to the caller it is external.
    fn unranked(&self, of: &Crossing) -> Result<Vec<Target>> {
        let all = self.publishers(&of.ecosystem, &of.name)?;
        let target = |repo: &str, publisher: Option<&Rc<Publisher>>| Target {
            repo: repo.to_string(),
            is_fork: false,
            publisher: publisher.cloned(),
        };
        if of.via == "git-url" {
            let Some(repo) = &of.res_repo else {
                return Ok(Vec::new());
            };
            let mut first: HashMap<&str, &Rc<Publisher>> = HashMap::new();
            for p in all.iter() {
                first.entry(p.repo.as_str()).or_insert(p);
            }
            let repos = self.of_url(repo)?;
            let of_url = |r: &String| target(r, first.get(r.as_str()).copied());
            return Ok(repos.iter().map(of_url).collect());
        }
        // Other refs of the row's own repo are not a source.
        let mut best: BTreeMap<&str, &Rc<Publisher>> = BTreeMap::new();
        for p in all.iter().filter(|p| p.repo != of.repo) {
            let key = |p: &Publisher| {
                let path = p.manifest_path.clone();
                (!p.default_ref, p.confidence != "exact", path.len(), path)
            };
            let old = best.entry(p.repo.as_str()).or_insert(p);
            if key(p) < key(old) {
                *old = p;
            }
        }
        Ok(best.into_iter().map(|(r, p)| target(r, Some(p))).collect())
    }

    /// [`Targets::unranked`], best first (non-fork upstream, exact, repo id,
    /// as [`crate::resolve::rank_candidates`]).
    fn of(&self, of: &Crossing) -> Result<Vec<Target>> {
        let mut out = self.unranked(of)?;
        // Only with two or more visible ones are `is_fork` and the order
        // shown; stored ambiguity depends on hidden publishers, so a smaller
        // answer must not cost a fork view either (R44: no timing class).
        if out.len() > 1 {
            let fc = self.forks.get()?;
            for t in &mut out {
                t.is_fork = fc.clusters.is_fork(&t.repo);
            }
            let inferred = |t: &Target| {
                let p = t.publisher.as_ref();
                p.is_some_and(|p| p.confidence != "exact")
            };
            out.sort_by(|a, b| {
                (a.is_fork, inferred(a), &a.repo).cmp(&(b.is_fork, inferred(b), &b.repo))
            });
        }
        Ok(out)
    }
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
    /// Machine notes (`fork_rank_incomplete`).
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub notes: Vec<String>,
}

/// The resolution of row `r` and its verdict against the published version, as
/// the caller of `targets` sees them.
fn masked_resolution(
    r: &DepRow,
    targets: &Targets,
) -> Result<(ResolutionOut, String, Option<String>)> {
    let stored = !matches!(r.res_kind.as_str(), "cross-repo" | "ambiguous")
        || targets.as_stored(&r.res_via, r.res_repo.as_deref())?;
    let gitlink = r.ecosystem == Ecosystem::GitSubmodule.as_str();
    if stored {
        let mut out = ResolutionOut {
            kind: r.res_kind.clone(),
            repo: r.res_repo.clone(),
            manifest_path: r.res_manifest.clone().filter(|m| !m.is_empty()),
            reason: r
                .res_reason
                .clone()
                .filter(|_| r.res_kind == "unresolved" || (r.res_kind == "external" && gitlink)),
            candidates: match r.res_kind.as_str() {
                "ambiguous" => stored_candidates(targets.conn, r.id)?,
                _ => Vec::new(),
            },
            notes: Vec::new(),
        };
        out.notes = targets.notes(&out.candidates)?;
        return Ok((out, r.compat.clone(), r.compat_note.clone()));
    }
    let of = targets.of(&Crossing {
        repo: r.repo.clone(),
        ecosystem: r.ecosystem.clone(),
        name: r.name.clone(),
        via: r.res_via.clone(),
        res_repo: r.res_repo.clone(),
    })?;
    // The stored verdict compares with the row's best publisher over every
    // ref (D18): compare again with the best one the caller sees.
    let best = of.first().and_then(|t| t.publisher.as_ref());
    let (compat, note) = crate::version::compat(
        r.ecosystem.parse().map_err(anyhow::Error::msg)?,
        r.constraint_raw.as_deref(),
        r.locked.as_deref(),
        best.and_then(|p| p.version.as_deref()),
    );
    let mut out = external();
    match of.as_slice() {
        // A submodule of a repo the caller cannot see reads exactly like one
        // of a repo outside the corpus (D18).
        [] => out.reason = gitlink.then(|| crate::gitlink::NO_CORPUS_REPO.into()),
        [one] => {
            out.kind = "cross-repo".into();
            out.repo = Some(one.repo.clone());
            out.manifest_path = one.publisher.as_ref().map(|p| p.manifest_path.clone());
        }
        many => {
            out.kind = "ambiguous".into();
            let shown = |t: &Target| {
                let Some(p) = &t.publisher else {
                    // Named by its URL only.
                    return CandidateOut {
                        repo: t.repo.clone(),
                        manifest_path: String::new(),
                        version: None,
                        confidence: "exact".into(),
                        is_fork: t.is_fork,
                        cite: None,
                    };
                };
                CandidateOut {
                    repo: t.repo.clone(),
                    manifest_path: p.manifest_path.clone(),
                    version: p.version.clone(),
                    confidence: p.confidence.clone(),
                    is_fork: t.is_fork,
                    cite: Some(p.cite.clone()),
                }
            };
            out.candidates = many.iter().map(shown).collect();
            out.notes = targets.notes(&out.candidates)?;
        }
    }
    Ok((out, compat.as_str().to_string(), note))
}

fn external() -> ResolutionOut {
    ResolutionOut {
        kind: "external".into(),
        repo: None,
        manifest_path: None,
        reason: None,
        candidates: Vec::new(),
        notes: Vec::new(),
    }
}

/// A version fact with its citation.
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct VersionFact {
    /// Constraint text or locked version.
    pub value: String,
    /// declared | locked | version-catalog | bom-managed | central-package | workspace-inherited.
    pub source: String,
    /// Scope of this fact.
    pub scope: String,
    /// Whether the constraint parsed in the ecosystem's grammar (declared only).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub parsed: Option<bool>,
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
}

impl EdgeOut {
    fn best_scope(&self) -> u8 {
        self.scopes.first().map_or(11, |s| scope_rank(s))
    }
}

pub(crate) fn fold(conn: &Connection, rows: &[DepRow], vis: &Visible) -> Result<Vec<EdgeOut>> {
    let mut groups: BTreeMap<(i64, String, String), Vec<&DepRow>> = BTreeMap::new();
    for r in rows {
        groups
            .entry((r.module_id, r.ecosystem.clone(), r.name.clone()))
            .or_default()
            .push(r);
    }
    let mut out = Vec::with_capacity(groups.len());
    let targets = Targets::new(conn, vis);
    for g in groups.into_values() {
        let first = g[0];
        let mut scopes: Vec<String> = g.iter().map(|r| r.scope.clone()).collect();
        scopes.sort_by_key(|s| scope_rank(s));
        scopes.dedup();
        let fact = |r: &DepRow, value: String, parsed: Option<bool>| VersionFact {
            value,
            source: r.source.clone(),
            scope: r.scope.clone(),
            parsed,
            cite: cite(&r.repo, &r.ref_name, &r.path, r.line),
        };
        let mut declared = Vec::new();
        let mut locked = Vec::new();
        for r in &g {
            if r.source == "locked" || r.source == "gitlink" {
                if let Some(v) = &r.locked {
                    locked.push(fact(r, v.clone(), None));
                }
            } else {
                let value = r.constraint_raw.clone().unwrap_or_else(|| "(none)".into());
                declared.push(fact(r, value, r.constraint_parsed));
            }
        }
        // The resolution of the most specific (non-locked) fact; locked rows
        // resolve the same coordinate the same way.
        let rep = g
            .iter()
            .find(|r| r.source != "locked")
            .copied()
            .unwrap_or(first);
        let (resolution, compat, note) = masked_resolution(rep, &targets)?;
        // Each row's own verdict, as the caller sees its publisher: another row
        // of the group can come from one that `vis` hides (D18).
        let mut own = Some((compat, note));
        let mut verdicts: Vec<(&DepRow, String, Option<String>)> = Vec::with_capacity(g.len());
        for r in &g {
            let (compat, note) = match own.take_if(|_| r.id == rep.id) {
                Some(own) => own,
                None if targets.as_stored(&r.res_via, r.res_repo.as_deref())? => {
                    (r.compat.clone(), r.compat_note.clone())
                }
                None => {
                    let (_, compat, note) = masked_resolution(r, &targets)?;
                    (compat, note)
                }
            };
            verdicts.push((*r, compat, note));
        }
        // Compat: prefer a locked comparison, then a declared one.
        let visible_target = matches!(
            resolution.kind.as_str(),
            "cross-repo" | "internal-resolved" | "ambiguous"
        );
        let cmp = verdicts
            .iter()
            .filter(|(_, c, _)| c != "unknown")
            .min_by_key(|(r, _, _)| u8::from(r.source != "locked"))
            .or_else(|| verdicts.iter().find(|(_, _, note)| note.is_some()));
        let (compat, compat_note) = match cmp {
            Some((_, c, note)) if visible_target => (c.clone(), note.clone()),
            _ => ("unknown".to_string(), None),
        };
        // Published form: the worst over the declared facts, else over the
        // pins (an edge only pins mention).
        let mut verdicts = Vec::new();
        for pins in [false, true] {
            for r in g.iter().filter(|r| (r.source == "locked") == pins) {
                if let Some(v) = masked_published(conn, r.id, &r.published, vis)? {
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
                match g.iter().find_map(|r| r.locked.as_ref()) {
                    Some(c) => Some(crate::facts::pins::pin_out(conn, target, c, vis)?),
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
            version_unknown: false,
            published_form: published.as_ref().map(|p| p.form.clone()),
            published_how: published.as_ref().and_then(|p| p.how.clone()),
            published_why: published.and_then(|p| p.why),
            exposure: exposure.into(),
            exposure_note: exposure_note.map(str::to_string),
            pin,
            resolved,
        });
    }
    Ok(out)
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
    if manifest.ends_with(".gradle") || manifest.ends_with(".gradle.kts") {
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
        self.scopes.is_empty()
            || scopes
                .iter()
                .any(|s| self.scopes.iter().any(|f| crate::store::kebab(f) == *s))
    }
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
    /// Folded (module, coordinate) entries after filters.
    pub total: usize,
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
            parse_range(eco, r)
                .ok_or_else(|| anyhow::anyhow!("cannot parse {r:?} as a {eco} version range"))?,
        ),
        None => None,
    };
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
    for mut e in fold(conn, &rows, vis)? {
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
        if let Some(range) = &range {
            let m = match &e.resolved {
                Some(r) => {
                    match crate::facts::serve::bucket(eco, &r.kind, r.value.as_deref(), range) {
                        "inside" => Some(true),
                        "outside" => Some(false),
                        _ => None,
                    }
                }
                None => version_match(eco, range, &e),
            };
            match m {
                Some(true) => {}
                Some(false) => {
                    hidden.filtered += 1;
                    continue;
                }
                None => e.version_unknown = true,
            }
        }
        kept.push(e);
    }
    kept.sort_by(|a, b| {
        let own = |e: &EdgeOut| u8::from(publisher_repos.contains(e.repo.as_str()));
        own(a)
            .cmp(&own(b))
            .then_with(|| a.best_scope().cmp(&b.best_scope()))
            .then_with(|| a.transitive.cmp(&b.transitive))
            .then_with(|| a.repo.cmp(&b.repo))
            .then_with(|| a.module.cmp(&b.module))
    });
    let total_repos = kept
        .iter()
        .map(|e| e.repo.as_str())
        .collect::<BTreeSet<_>>()
        .len();
    let total = kept.len();
    kept.truncate(f.limit);
    Ok(DependentsOut {
        coordinate: coordinate.to_string(),
        publisher,
        version_range: version_range.map(str::to_string),
        total_repos,
        total,
        truncated: total > f.limit,
        hidden,
        results: kept,
    })
}

fn version_match(eco: Ecosystem, range: &Range, e: &EdgeOut) -> Option<bool> {
    let locked: Vec<Version> = e
        .locked
        .iter()
        .filter_map(|l| Version::parse(&l.value))
        .collect();
    if !locked.is_empty() {
        return Some(locked.iter().any(|v| range.contains(v)));
    }
    let declared: Vec<Range> = e
        .declared
        .iter()
        .filter_map(|d| parse_range(eco, &d.value))
        .collect();
    if declared.is_empty() {
        return None;
    }
    Some(declared.iter().any(|d| d.intersects(range)))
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
    if !in_graph(conn, repo, vis)? {
        bail!("unknown repo {repo:?}");
    }
    let rows: Vec<DepRow> = dep_rows(conn, "s.repo_id = ?1", &[&repo])?
        .into_iter()
        .filter(|r| vis.sees_ref(&r.repo, &r.ref_name))
        .collect();
    let mut hidden = Hidden::default();
    let mut kept = Vec::new();
    let mut by_kind: BTreeMap<String, usize> = BTreeMap::new();
    for e in fold(conn, &rows, vis)? {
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
    kept.truncate(f.limit);
    Ok(DependenciesOut {
        repo: repo.to_string(),
        by_kind,
        total,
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

/// Whether `repo` is in the graph for this caller: the graph was built with
/// a ref of it that `vis` sees, read or only recorded (a graph of the default
/// branches has the names of the other refs too). A repo of which it has only
/// other refs is one that is not there, also for who sees it elsewhere.
pub(crate) fn in_graph(conn: &Connection, repo: &str, vis: &Visible) -> Result<bool> {
    let mut st = conn.prepare_cached(
        "SELECT ref_name FROM snapshot WHERE repo_id = ?1
          UNION ALL SELECT ref_name FROM fork_ref WHERE repo_id = ?1",
    )?;
    let mut rows = st.query(params![repo])?;
    while let Some(r) = rows.next()? {
        if vis.sees_ref(repo, r.get_ref(0)?.as_str()?) {
            return Ok(true);
        }
    }
    Ok(false)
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
    /// Visible other repos with a (non-transitive) edge to it.
    pub dependent_repos: usize,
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

/// The package coordinates `repo` produces (primary modules only), with how
/// many other repos use each, and the modules that produce nothing.
pub fn publishes(
    conn: &Connection,
    repo: &str,
    f: &Filters,
    vis: &Visible,
) -> Result<PublishesOut> {
    if !in_graph(conn, repo, vis)? {
        bail!("unknown repo {repo:?}");
    }
    let users = dependent_repos_by_coordinate(conn, vis)?;
    let mut st = conn.prepare(
        "SELECT p.ecosystem, p.name, p.version, p.confidence, m.manifest_path, s.ref_name, p.path, p.line
           FROM publication p JOIN module m ON m.id = p.module_id JOIN snapshot s ON s.id = p.snapshot_id
          WHERE s.repo_id = ?1 AND p.indexed = 1 ORDER BY p.id",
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
            ))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?
        .into_iter()
        .filter(|row| vis.sees_ref(repo, &row.5))
        .map(
            |(eco, name, version, confidence, module, ref_name, path, line)| {
                let dependent_repos = users
                    .get(&(eco.clone(), name.clone()))
                    .map_or(0, |s| s.iter().filter(|r| r.as_str() != repo).count());
                PublicationOut {
                    coordinate: format!("{eco}:{name}"),
                    version,
                    confidence,
                    module,
                    cite: cite(repo, &ref_name, &path, line),
                    dependent_repos,
                }
            },
        )
        .collect::<Vec<_>>();
    results.sort_by(|a, b| {
        b.dependent_repos
            .cmp(&a.dependent_repos)
            .then_with(|| a.coordinate.cmp(&b.coordinate))
    });
    let total = results.len();
    results.truncate(f.limit);

    let mut st = conn.prepare(
        "SELECT m.manifest_path, m.ecosystem, m.role,
                (SELECT COUNT(*) FROM publication p WHERE p.module_id = m.id) AS n_pub,
                m.name, s.ref_name, m.line, m.cite_path,
                (SELECT d.message FROM diagnostic d
                  WHERE d.snapshot_id = m.snapshot_id AND d.path = m.manifest_path
                    AND d.message LIKE '%; no publication'
                  ORDER BY d.id LIMIT 1) AS why
           FROM module m JOIN snapshot s ON s.id = m.snapshot_id
          WHERE s.repo_id = ?1 AND m.ecosystem <> 'git-submodule'
            AND NOT EXISTS (SELECT 1 FROM publication p WHERE p.module_id = m.id AND p.indexed = 1)
          ORDER BY CASE m.role WHEN 'primary' THEN 0 ELSE 1 END, m.manifest_path, m.id",
    )?;
    let mut non = st
        .query_map(params![repo], |r| {
            let role: String = r.get(2)?;
            let n_pub: i64 = r.get(3)?;
            let name: Option<String> = r.get(4)?;
            // The parser's own "...; no publication" diagnostic, when it
            // left one (e.g. a Gradle project with no publishing plugin).
            let why: Option<String> = r.get(8)?;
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
            let module: String = r.get(0)?;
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

/// (ecosystem, name) -> visible repos with a non-transitive edge to it, of
/// those that to the caller come from another repo: they see a ref of one that
/// publishes the name. If not, it is external to them. By git URL the repo
/// itself is enough: it need not publish the name.
///
/// The publishers are read once, so there is no look-up for each row.
fn dependent_repos_by_coordinate(
    conn: &Connection,
    vis: &Visible,
) -> Result<HashMap<(String, String), BTreeSet<String>>> {
    let mut publishers: HashMap<(String, String), BTreeSet<String>> = HashMap::new();
    let mut st = conn.prepare(
        "SELECT p.ecosystem, p.name, s.repo_id, s.ref_name
           FROM publication p JOIN snapshot s ON s.id = p.snapshot_id WHERE p.indexed = 1",
    )?;
    let mut rows = st.query([])?;
    while let Some(r) = rows.next()? {
        let (repo, ref_name): (String, String) = (r.get(2)?, r.get(3)?);
        if vis.sees_ref(&repo, &ref_name) {
            let of = publishers.entry((r.get(0)?, r.get(1)?)).or_default();
            of.insert(repo);
        }
    }
    let mut st = conn.prepare(
        "SELECT d.ecosystem, d.name, s.repo_id, s.ref_name, d.res_repo_id, d.res_via
           FROM dependency d
           JOIN snapshot s ON s.id = d.snapshot_id JOIN module m ON m.id = d.module_id
          WHERE d.res_kind IN ('cross-repo', 'ambiguous') AND d.lock_only = 0
            AND m.role = 'primary'",
    )?;
    let targets = Targets::new(conn, vis);
    let mut out: HashMap<(String, String), BTreeSet<String>> = HashMap::new();
    let mut rows = st.query([])?;
    while let Some(r) = rows.next()? {
        let (repo, ref_name): (String, String) = (r.get(2)?, r.get(3)?);
        if !vis.sees_ref(&repo, &ref_name) {
            continue;
        }
        let of = (r.get(0)?, r.get(1)?);
        let (from, via): (Option<String>, String) = (r.get(4)?, r.get(5)?);
        let seen = match via.as_str() {
            "git-url" => match from {
                Some(from) => !targets.of_url(&from)?.is_empty(),
                None => false,
            },
            _ => publishers
                .get(&of)
                .is_some_and(|p| p.iter().any(|p| *p != repo)),
        };
        if seen {
            out.entry(of).or_default().insert(repo);
        }
    }
    Ok(out)
}

/// Visible repos with a non-transitive edge from a primary module to
/// (`eco`, `name`), less `exclude`.
fn dependent_repos_of(
    conn: &Connection,
    eco: &str,
    name: &str,
    exclude: &[CandidateOut],
    vis: &Visible,
) -> Result<BTreeSet<String>> {
    let mut st = conn.prepare_cached(
        "SELECT DISTINCT s.repo_id, s.ref_name FROM dependency d JOIN snapshot s ON s.id = d.snapshot_id
           JOIN module m ON m.id = d.module_id
          WHERE d.ecosystem = ?1 AND d.name = ?2 AND d.lock_only = 0 AND m.role = 'primary'",
    )?;
    // D18 at (repo, ref): a dependent counts only through a visible ref.
    Ok(st
        .query_map(params![eco, name], |r| {
            Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
        })?
        .collect::<rusqlite::Result<Vec<(String, String)>>>()?
        .into_iter()
        .filter(|(r, rf)| vis.sees_ref(r, rf) && !exclude.iter().any(|c| &c.repo == r))
        .map(|(r, _)| r)
        .collect())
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
    let mut st = conn.prepare_cached("SELECT repo_id, clone_url FROM repo ORDER BY repo_id")?;
    let mut candidates: Vec<CandidateOut> = Vec::new();
    let mut rows = st.query([])?;
    while let Some(r) = rows.next()? {
        let (repo, url): (String, String) = (r.get(0)?, r.get(1)?);
        if canonical_git_url(&url) != coordinate.name
            || !(matches!(vis, Visible::All) || in_graph(conn, &repo, vis)?)
        {
            continue;
        }
        candidates.push(CandidateOut {
            is_fork: false,
            repo,
            manifest_path: String::new(),
            version: None,
            confidence: "exact".into(),
            cite: None,
        });
    }
    // `is_fork` as the caller's fork view has it, not as stored (R44).
    let mut notes = Vec::new();
    if !candidates.is_empty() {
        let fc = fork_view(conn, vis)?;
        for c in &mut candidates {
            c.is_fork = fc.clusters.is_fork(&c.repo);
        }
        notes = fc.notes(candidates.iter().map(|c| c.repo.as_str()));
    }
    let dep_repos = dependent_repos_of(conn, eco, &coordinate.name, &candidates, vis)?;
    Ok(ResolveOut {
        coordinate: coordinate.to_string(),
        matched: coordinate.to_string(),
        match_kind: "clone-url".into(),
        status: resolve_status(candidates.len(), dep_repos.len()).into(),
        candidates,
        fork_clusters: Vec::new(),
        non_source_copies: Vec::new(),
        dependent_repos: dep_repos.len(),
        notes,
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
    /// Machine notes (`fork_rank_incomplete`).
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub notes: Vec<String>,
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
          WHERE p.ecosystem = ?1 AND p.name = ?2 ORDER BY p.id",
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
        let fc = &forks.get()?.clusters;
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
        // Of repos with a ref that the caller sees ([`fork_view`]).
        let members = forks.get()?.clusters.clusters[cl].clone();
        if members.len() > 1 {
            fork_clusters.push(members);
        }
    }
    let dep_repos = dependent_repos_of(conn, eco, &matched, &candidates, vis)?;
    let status = resolve_status(candidates.len(), dep_repos.len());
    let notes = match candidates.as_slice() {
        [] => Vec::new(),
        some => forks.get()?.notes(some.iter().map(|c| c.repo.as_str())),
    };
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
        notes,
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
    /// Some hop of the witness path went through an ambiguous coordinate.
    pub via_ambiguous: bool,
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
}

/// A dependent that only unfollowed scopes connect.
#[derive(Debug, Clone, Serialize)]
pub struct ExcludedOut {
    /// The dependent repo.
    pub repo: String,
    /// The scopes of its edges into the impact set, ranked.
    pub scopes: Vec<String>,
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
    if !in_graph(conn, repo, vis)? {
        bail!("unknown repo {repo:?}");
    }
    // Caller-controlled (an MCP parameter): no witness path is longer than
    // the number of repos, so clamp it, and keep every comparison below
    // overflow-free.
    let max_depth = max_depth.min(MAX_IMPACT_DEPTH);
    let scope_names: Vec<String> = scopes.iter().map(crate::store::kebab).collect();
    let cols = published_cols("d");
    let mut st = conn.prepare(&format!(
        "SELECT e.src_repo, e.dst_repo, e.scope, e.role, e.lock_only, e.via_ambiguous,
                d.ecosystem, d.name, s.ref_name, d.path, d.line, d.id,
                d.module_id, CASE WHEN e.via_ambiguous = 0 THEN d.res_module_id END,
                {cols}, d.res_via, d.res_repo_id
           FROM repo_edge e JOIN dependency d ON d.id = e.dependency_id
           JOIN snapshot s ON s.id = d.snapshot_id"
    ))?;
    let targets = Targets::new(conn, vis);
    let mut rev: HashMap<String, Vec<Edge>> = HashMap::new();
    // dst -> (src, scope) for edges dropped only because of their scope.
    let mut unfollowed: HashMap<String, Vec<(String, String)>> = HashMap::new();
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
            (r.get::<_, String>(17)?, r.get::<_, Option<String>>(18)?),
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
            (via, res_repo),
        ) = r?;
        if lock_only
            || src == dst
            || !vis.sees_ref(&src, &ref_name)
            || (!f.include_nonprimary && role != "primary")
        {
            continue;
        }
        // An ambiguous fact with one visible candidate is a plain edge to
        // the caller, as `dependencies` shows it (D18). The publisher in `dst`
        // is that of a ref the caller sees.
        // A row that names a URL is an edge to each repo that has it.
        let of = Crossing {
            repo: src.clone(),
            ecosystem: eco.clone(),
            name: name.clone(),
            via,
            res_repo,
        };
        let to: Vec<(String, bool, Option<i64>)> =
            if targets.as_stored(&of.via, of.res_repo.as_deref())? {
                let module = match dst_module {
                    None if amb => stored_candidate_module(conn, dep_id, &dst)?,
                    of => of,
                };
                vec![(dst, amb, module)]
            } else {
                let all = targets.unranked(&of)?;
                let several = all.len() > 1;
                let to = all
                    .into_iter()
                    .filter(|t| of.via == "git-url" || t.repo == dst);
                to.map(|t| (t.repo, several, t.publisher.map(|p| p.module)))
                    .collect()
            };
        if to.is_empty() {
            continue;
        }
        if !scope_names.contains(&scope) {
            for (dst, ..) in to {
                let of = unfollowed.entry(dst).or_default();
                of.push((src.clone(), scope.clone()));
            }
            continue;
        }
        let cite = cite(&src, &ref_name, &path, line);
        let published = masked_published(conn, dep_id, &stored, vis)?;
        for (dst, via_ambiguous, dst_module) in to {
            rev.entry(dst.clone()).or_default().push(Edge {
                src: src.clone(),
                dst,
                coordinate: format!("{eco}:{name}"),
                scope: scope.clone(),
                via_ambiguous,
                cite: cite.clone(),
                src_module,
                dst_module,
                published: published.clone(),
                dep_id,
            });
        }
    }
    // Deterministic witness choice: best scope, then an unambiguous fact,
    // then the strongest exposure and form (parallel rows of one scope, e.g.
    // Gradle `api` and `implementation` of one coordinate: the dependency is
    // published as the strongest of them, so the strongest is a witness),
    // then coordinate, then cite, then the order of the graph: two modules can
    // have a dependency on the same line.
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
                .then_with(|| scope_rank(&a.scope).cmp(&scope_rank(&b.scope)))
                .then_with(|| a.via_ambiguous.cmp(&b.via_ambiguous))
                .then_with(|| witness_form(b).cmp(&witness_form(a)))
                .then_with(|| a.coordinate.cmp(&b.coordinate))
                .then_with(|| a.cite.cmp(&b.cite))
                .then_with(|| a.dep_id.cmp(&b.dep_id))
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
        amb: bool,
    }
    let mut seen: HashMap<String, Seen> = HashMap::new();
    seen.insert(
        repo.to_string(),
        Seen {
            depth: 0,
            parent: None,
            edges: 0,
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
                    seen.insert(
                        src.clone(),
                        Seen {
                            depth: d + 1,
                            parent: Some((dst.clone(), i)),
                            edges: coords.len(),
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
                            cite: e.cite.clone(),
                            published_form: e.published.as_ref().map(|p| p.form.clone()),
                            published_how: e.published.as_ref().and_then(|p| p.how.clone()),
                            published_why: e.published.as_ref().and_then(|p| p.why.clone()),
                            link: None,
                            link_form: None,
                            exposure: exposure.into(),
                            exposure_note: exposure_note.map(str::to_string),
                            link_exposure: None,
                            resolved: None,
                        },
                    ));
                }
                cur = dst.clone();
            }
            (r.clone(), s.depth, s.edges, s.amb, path)
        })
        .collect::<Vec<_>>()
        .into_iter()
        .map(|(r, depth, edges, amb, hops)| {
            let mut path: Vec<HopOut> = Vec::with_capacity(hops.len());
            let mut counts = FormCounts::default();
            let mut worst = 2u8;
            for (k, (e, mut hop)) in hops.iter().cloned().enumerate() {
                hop.resolved = crate::facts::serve::edge_resolved(conn, e.dep_id, vis)?;
                if k > 0 {
                    let prev = hops[k - 1].0;
                    let (link, link_form, link_exposure) =
                        link_of(conn, prev.dst_module, e, &scope_names, vis)?;
                    hop.link = Some(link.into());
                    hop.link_form = link_form;
                    hop.link_exposure = link_exposure;
                }
                let mut rank = hop.published_form.as_deref().map_or(1, form_rank);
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
                via_ambiguous: amb,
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
    let mut excluded: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for dst in seen.keys() {
        for (src, scope) in unfollowed.get(dst).into_iter().flatten() {
            if !seen.contains_key(src) {
                excluded.entry(src.clone()).or_default().push(scope.clone());
            }
        }
    }
    let mut excluded_by_scope: Vec<ExcludedOut> = excluded
        .into_iter()
        .map(|(repo, mut scopes)| {
            scopes.sort_by_key(|s| scope_rank(s));
            scopes.dedup();
            ExcludedOut { repo, scopes }
        })
        .collect();
    let excluded_total = excluded_by_scope.len();
    excluded_by_scope.truncate(f.limit);
    let total = results.len();
    results.truncate(f.limit);
    Ok(ImpactResult {
        repo: repo.to_string(),
        scopes: scope_names,
        max_depth,
        total,
        truncated: total > f.limit,
        depth_capped,
        cycles_through,
        results,
        excluded_by_scope,
        excluded_total,
    })
}

/// The best-ranked `dep_candidate` module of row `dep_id` in `repo`.
fn stored_candidate_module(conn: &Connection, dep_id: i64, repo: &str) -> Result<Option<i64>> {
    let mut st = conn.prepare_cached(
        "SELECT module_id FROM dep_candidate
          WHERE dependency_id = ?1 AND repo_id = ?2 AND module_id IS NOT NULL
          ORDER BY rank LIMIT 1",
    )?;
    let of = st.query_row(params![dep_id, repo], |r| r.get(0));
    Ok(of.optional()?)
}

/// The link of hop `e` given the module `publisher` that published the
/// coordinate the previous hop consumed (§7.5): `same_module`, `internal`
/// with the best form an internal path reaches `e`'s declaring module with,
/// or `unlinked`. Internal edges are same-snapshot `internal-resolved` rows
/// in the followed `scopes`, never pins; their forms are masked for `vis`.
fn link_of(
    conn: &Connection,
    publisher: Option<i64>,
    e: &Edge,
    scopes: &[String],
    vis: &Visible,
) -> Result<(&'static str, Option<String>, Option<String>)> {
    let Some(start) = publisher else {
        return Ok(("unlinked", None, None));
    };
    if start == e.src_module {
        return Ok(("same_module", None, None));
    }
    let cols = published_cols("d");
    let mut st = conn.prepare_cached(&format!(
        "SELECT d.id, d.res_module_id, d.scope, {cols}, d.ecosystem
           FROM dependency d
          WHERE d.module_id = ?1 AND d.res_kind = 'internal-resolved' AND d.lock_only = 0
            AND d.res_module_id IS NOT NULL AND d.snapshot_id =
                (SELECT snapshot_id FROM module WHERE id = ?1)"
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
            .query_map(params![m], |r| {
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
            let v = masked_published(conn, id, &stored, vis)?;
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
        // A publisher whose default branch the caller cannot see publishes
        // from the refs they do see, as if it had no others.
        let seen = [("h/app", "refs/heads/main"), ("h/lib", "refs/heads/secret")];
        let no_lib_main = Visible::Refs(
            seen.iter()
                .map(|(r, f)| (r.to_string(), f.to_string()))
                .collect(),
        );
        let deps = |g| dependencies(g, "h/app", &Filters::default(), &no_lib_main).unwrap();
        let lib = &deps(&full).results[0];
        assert_eq!(lib.coordinate, "npm:lib");
        assert_eq!(lib.resolution.repo.as_deref(), Some("h/lib"));
        assert_eq!(
            format!("{:?}", deps(&full)),
            format!("{:?}", deps(&ref_graph(&seen)))
        );
    }

    /// Where a dependency comes from is chosen among the refs the caller sees,
    /// by name and by git URL: the answers are those of a graph with these only.
    #[test]
    fn a_dependency_comes_from_the_refs_that_are_seen() {
        let (main, next) = ("refs/heads/main", "refs/heads/next");
        // The same paths as on `next`: only the order of the refs decides.
        let rel = "refs/heads/rel";
        let build = |keep: &dyn Fn(&str, &str) -> bool| {
            let mut snaps: Vec<(&'static str, &str, ParseOutput)> = Vec::new();
            for (id, rf, names) in [
                ("h/lib", main, &[("lib/package.json", "lib", "1.0.0")][..]),
                (
                    "h/lib",
                    next,
                    &[
                        ("other/lib/package.json", "lib", "2.0.0"),
                        ("package.json", "late", "2.0.0"),
                    ],
                ),
                (
                    "h/lib",
                    rel,
                    &[
                        ("other/lib/package.json", "lib", "4.0.0"),
                        ("package.json", "late", "odd one"),
                    ],
                ),
                ("h/two", main, &[("package.json", "two", "1.0.0")]),
                (
                    "h/two",
                    next,
                    &[
                        ("package.json", "lib", "3.0.0"),
                        ("late/package.json", "late", "odd two"),
                    ],
                ),
            ] {
                let mut r = Repo::new(id);
                for (path, name, version) in names {
                    let m = r.module(Ecosystem::Npm, path, ModuleRole::Primary);
                    r.publish(m, &format!("npm:{name}"), Some(version));
                    // The way goes on through the module that publishes it.
                    let of = ["npm:base", "npm:two"][usize::from(id == "h/lib")];
                    r.depend(m, of, "^1", Scope::Compile, DepSource::Declared);
                }
                snaps.push((id, rf, r.out));
            }
            let mut base = Repo::new("h/base");
            let m = base.module(Ecosystem::Npm, "package.json", ModuleRole::Primary);
            base.publish(m, "npm:base", Some("1.0.0"));
            snaps.push(("h/base", main, base.out));
            for (id, url) in [("h/app", None), ("h/git", Some("https://h/lib.git"))] {
                let mut r = Repo::new(id);
                let m = r.module(Ecosystem::Npm, "package.json", ModuleRole::Primary);
                for name in ["npm:lib", "npm:late", "npm:nobody"] {
                    r.depend(m, name, "^1", Scope::Compile, DepSource::Declared);
                    if let Some(url) = url {
                        r.out.dependencies.last_mut().unwrap().target = Resolution::Unresolved {
                            reason: format!("git dependency: {url}"),
                        };
                    }
                }
                snaps.push((id, main, r.out));
            }
            snaps.retain(|(id, rf, _)| keep(id, rf));
            let mut repos: Vec<RepoMeta> = Vec::new();
            for (id, rf, _) in &snaps {
                if repos.last().is_none_or(|r| r.repo_id != *id) {
                    repos.push(RepoMeta {
                        repo_id: id.to_string(),
                        clone_url: format!("https://{id}.git"),
                        ref_commits: Vec::new(),
                        ref_names: Vec::new(),
                        default_branch: main.into(),
                        history: Default::default(),
                    });
                }
                let r = repos.last_mut().unwrap();
                r.ref_commits.push(format!("c-{id}-{rf}"));
                r.ref_names.push(rf.to_string());
            }
            let snapshots = snaps.into_iter().map(|(id, rf, output)| SnapshotResult {
                snapshot: SnapshotId {
                    repo_id: id.into(),
                    ref_name: rf.into(),
                    commit: format!("c-{id}-{rf}"),
                },
                files_read: BTreeMap::new(),
                bytes_read: 0,
                output,
                facts: Default::default(),
            });
            let mut corpus = Corpus {
                repos,
                snapshots: snapshots.collect(),
                repos_without_default_ref: vec![],
                history_unavailable: vec![],
            };
            let resolved = resolve::resolve(&mut corpus);
            let mut conn = Connection::open_in_memory().unwrap();
            store::write_conn(&mut conn, &corpus, &resolved, &[]).unwrap();
            conn
        };
        let f = Filters::default();
        let ask = |conn: &Connection, vis: &Visible| {
            let mut out = Vec::new();
            for repo in ["h/app", "h/git", "h/lib", "h/two", "h/base"] {
                let d = dependencies(conn, repo, &f, vis);
                let p = publishes(conn, repo, &f, vis);
                let i = impact(conn, repo, &IMPACT_DEFAULT_SCOPES, 9, &f, vis);
                let json = |x: Result<String>| x.unwrap_or_else(|e| e.to_string());
                out.push(json(d.map(|x| serde_json::to_string_pretty(&x).unwrap())));
                out.push(json(p.map(|x| serde_json::to_string_pretty(&x).unwrap())));
                out.push(json(i.map(|x| serde_json::to_string_pretty(&x).unwrap())));
            }
            for name in ["npm:lib", "npm:late", "npm:two", "npm:base", "npm:nobody"] {
                let c = parse_coordinate(name).unwrap();
                let d = dependents(conn, &c, None, &f, vis).unwrap();
                out.push(serde_json::to_string_pretty(&d).unwrap());
            }
            out
        };
        let full = build(&|_, _| true);
        let refs = [
            ("h/lib", main),
            ("h/lib", next),
            ("h/lib", rel),
            ("h/two", main),
            ("h/two", next),
        ];
        let others = [("h/base", main), ("h/app", main), ("h/git", main)];
        let (mut crossing, mut ambiguous) = (0, 0);
        // Versions that are none are quoted as they are written.
        let mut quoted: BTreeSet<&str> = BTreeSet::new();
        // What `lib` publishes, by the refs of it that are seen.
        let mut chosen: BTreeMap<u32, BTreeSet<String>> = BTreeMap::new();
        for hidden in 0u32..1 << refs.len() {
            let mut seen = others.to_vec();
            let shown = refs.iter().enumerate();
            seen.extend(
                shown
                    .filter(|(i, _)| hidden & (1 << i) == 0)
                    .map(|(_, r)| *r),
            );
            let of = |(id, rf): &(&str, &str)| (id.to_string(), rf.to_string());
            let vis = Visible::Refs(seen.iter().map(of).collect());
            let want = ask(&build(&|id, rf| seen.contains(&(id, rf))), &Visible::All);
            for (got, want) in ask(&full, &vis).iter().zip(&want) {
                assert_eq!(got, want, "hidden {hidden:05b}");
            }
            for repo in ["h/app", "h/git"] {
                for e in dependencies(&full, repo, &f, &vis).unwrap().results {
                    let r = &e.resolution;
                    let of = |c: &CandidateOut| c.repo == "h/lib";
                    let version = r
                        .candidates
                        .iter()
                        .find(|c| of(c))
                        .map(|c| c.version.clone());
                    for odd in ["odd one", "odd two"] {
                        let of = format!("{odd:?} is not a plain version");
                        if e.compat_note.as_ref().is_some_and(|n| n.contains(&of)) {
                            quoted.insert(odd);
                        }
                    }
                    let note = e.compat_note.filter(|_| r.repo.as_deref() == Some("h/lib"));
                    let said = version.flatten().or(note);
                    let said = said.map(|v| {
                        v.split(' ')
                            .rfind(|v| v.ends_with(".0.0"))
                            .map(str::to_string)
                    });
                    if let Some(v) = said.flatten() {
                        let of = format!("{repo} {} {v}", e.coordinate);
                        chosen.entry(!hidden & 0b111).or_default().insert(of);
                    }
                }
            }
            let all = want.join("\n");
            crossing += usize::from(all.contains("\"cross-repo\""));
            ambiguous += usize::from(all.contains("\"ambiguous\""));
        }
        // Both kinds are there, so the comparison is not an empty one.
        assert!(crossing > 8 && ambiguous > 4, "{crossing} {ambiguous}");
        assert_eq!(quoted.len(), 2, "{quoted:?}");
        // Of several refs seen it is the default branch, else the first one,
        // whatever is hidden: one version for each name.
        for (seen, lib) in [(0b111, "1.0.0"), (0b110, "2.0.0"), (0b100, "4.0.0")] {
            let of: Vec<&str> = chosen[&seen]
                .iter()
                .filter_map(|c| c.strip_prefix("h/app npm:lib "))
                .collect();
            assert_eq!(of, [lib], "{seen:03b}");
        }
    }

    /// Of two rows for one package the verdict is that of a publisher that the
    /// caller sees, whichever row comes first and whatever the other one is.
    #[test]
    fn the_verdict_of_each_row_is_that_of_its_own_visible_publisher() {
        let main = "refs/heads/main";
        // `own`: an example in the repository has the name too. `publishers`: how
        // many others do.
        let build = |own: bool, publishers: usize, own_first: bool, keep: &dyn Fn(&str) -> bool| {
            let mut app = Repo::new("h/app");
            let m = app.module(Ecosystem::Npm, "package.json", ModuleRole::Primary);
            let lib = app.module(Ecosystem::Npm, "lib/package.json", ModuleRole::Example);
            if own {
                app.publish(lib, "npm:lib", Some("1.0.0"));
            }
            let rows = [("^1", own), ("^2", false)];
            let rows = if own_first { rows } else { [rows[1], rows[0]] };
            for (constraint, internal) in rows {
                app.depend(
                    m,
                    "npm:lib",
                    constraint,
                    Scope::Compile,
                    DepSource::Declared,
                );
                if internal {
                    let row = app.out.dependencies.last_mut().unwrap();
                    row.target = Resolution::InternalResolved {
                        module: ModuleIdx(lib),
                    };
                }
            }
            app.depend(m, "npm:lib", "5.0.0", Scope::Compile, DepSource::Locked);
            let mut repos = vec![app];
            for (id, version) in [("h/one", "3.3.3"), ("h/two", "2.2.2")]
                .into_iter()
                .take(publishers)
                .filter(|(id, _)| keep(id))
            {
                let mut r = Repo::new(id);
                let m = r.module(Ecosystem::Npm, "package.json", ModuleRole::Primary);
                r.publish(m, "npm:lib", Some(version));
                repos.push(r);
            }
            let mut corpus = Corpus {
                repos: repos
                    .iter()
                    .map(|r| RepoMeta {
                        repo_id: r.id.into(),
                        clone_url: format!("https://{}.git", r.id),
                        ref_commits: vec![format!("c-{}", r.id)],
                        ref_names: vec![main.into()],
                        default_branch: main.into(),
                        history: Default::default(),
                    })
                    .collect(),
                snapshots: repos
                    .into_iter()
                    .map(|r| SnapshotResult {
                        snapshot: SnapshotId {
                            repo_id: r.id.into(),
                            ref_name: main.into(),
                            commit: format!("c-{}", r.id),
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
            store::write_conn(&mut conn, &corpus, &resolved, &[]).unwrap();
            conn
        };
        let f = Filters {
            include_internal: true,
            ..Filters::default()
        };
        let lib = parse_coordinate("npm:lib").unwrap();
        let ask = |conn: &Connection, vis: &Visible| {
            let deps = dependencies(conn, "h/app", &f, vis).unwrap();
            let users = dependents(conn, &lib, None, &f, vis).unwrap();
            let all = (deps.results, users.results);
            serde_json::to_string_pretty(&all).unwrap()
        };
        let mut told = 0;
        for own in [true, false] {
            for publishers in 1..3 {
                for own_first in [true, false] {
                    let full = build(own, publishers, own_first, &|_| true);
                    for hidden in [&["h/one", "h/two"][..], &["h/one"], &["h/two"], &[]] {
                        let seen = |id: &str| !hidden.contains(&id);
                        let ids = ["h/app", "h/one", "h/two"]
                            .into_iter()
                            .filter(|id| seen(id));
                        let refs = ids.clone().map(|id| (id.to_string(), main.to_string()));
                        let part = build(own, publishers, own_first, &seen);
                        let want = ask(&part, &Visible::All);
                        told += usize::from(want.contains("compat_note"));
                        for vis in [
                            Visible::Refs(refs.collect()),
                            Visible::Only(ids.map(str::to_string).collect()),
                        ] {
                            let case = format!("{own} {publishers} {own_first} {hidden:?} {vis:?}");
                            assert_eq!(ask(&full, &vis), want, "{case}");
                        }
                    }
                }
            }
        }
        // Verdicts are told at all, so the comparison is not an empty one.
        assert!(told > 8, "{told}");
    }

    /// Rows that are equal in all that they are sorted by come in the order of
    /// the graph, whatever other repositories it holds.
    #[test]
    fn equal_rows_keep_their_order_in_graphs_of_any_size() {
        const REFS: [&str; 4] = [
            "refs/heads/main",
            "refs/heads/dev",
            "refs/heads/z",
            "refs/tags/v1",
        ];
        // `h/a` publishes one package on four refs, with a copy of it in a
        // folder. `h/b` depends on it on one line of two modules, each with a
        // package of its own, and `h/c` on one of these. `others` more
        // repositories publish `each` packages.
        let build = |others: usize, each: usize, same: bool| {
            let mut corpus = Corpus::default();
            let mut add = |id: String, refs: &[&str], out: &dyn Fn(usize) -> ParseOutput| {
                let commits = refs.iter().map(|r| format!("{id}-{r}"));
                corpus.repos.push(RepoMeta {
                    repo_id: id.clone(),
                    clone_url: format!("https://{id}.git"),
                    ref_commits: commits.collect(),
                    ref_names: refs.iter().map(|r| r.to_string()).collect(),
                    default_branch: refs[0].into(),
                    history: Default::default(),
                });
                for (n, r) in refs.iter().enumerate() {
                    corpus.snapshots.push(SnapshotResult {
                        snapshot: SnapshotId {
                            repo_id: id.clone(),
                            ref_name: r.to_string(),
                            commit: format!("{id}-{r}"),
                        },
                        files_read: BTreeMap::new(),
                        bytes_read: 0,
                        output: out(n),
                        facts: Default::default(),
                    });
                }
            };
            add("h/a".into(), &REFS, &|n| {
                let mut r = Repo::new("h/a");
                let m = r.module(Ecosystem::Npm, "package.json", ModuleRole::Primary);
                r.publish(m, "npm:lib", Some(&format!("1.0.{n}")));
                let v = r.module(Ecosystem::Npm, "v/package.json", ModuleRole::Vendored);
                r.publish(v, "npm:lib", Some("1.0.0"));
                r.module(Ecosystem::Npm, "w/package.json", ModuleRole::Primary);
                r.out
            });
            add("h/b".into(), &REFS[..1], &|_| {
                let mut r = Repo::new("h/b");
                for (file, name) in [("x/package.json", "npm:x"), ("y/package.json", "npm:y")] {
                    let m = r.module(Ecosystem::Npm, file, ModuleRole::Primary);
                    r.publish(m, name, Some("1.0.0"));
                    r.depend(m, "npm:lib", "^1", Scope::Compile, DepSource::Declared);
                    let of = r.out.dependencies.last_mut().unwrap();
                    of.provenance = prov("both.json", 7);
                }
                r.out
            });
            add("h/c".into(), &REFS[..1], &|_| {
                let mut r = Repo::new("h/c");
                let m = r.module(Ecosystem::Npm, "package.json", ModuleRole::Primary);
                r.depend(m, "npm:y", "^1", Scope::Compile, DepSource::Declared);
                r.out
            });
            for n in 0..others {
                add(format!("h/o{n:03}"), &REFS[..1], &|_| {
                    let mut r = Repo::new("h/o");
                    let m = r.module(Ecosystem::Npm, "package.json", ModuleRole::Primary);
                    for k in 0..each {
                        let own = format!("npm:o{n}-{k}");
                        r.publish(m, if same { "npm:lib" } else { &own }, Some("1.0.0"));
                    }
                    r.depend(m, "npm:x", "^1", Scope::Compile, DepSource::Declared);
                    r.out
                });
            }
            let resolved = resolve::resolve(&mut corpus);
            let mut conn = Connection::open_in_memory().unwrap();
            store::write_conn(&mut conn, &corpus, &resolved, &[]).unwrap();
            conn
        };
        let mut refs: HashSet<(String, String)> = REFS
            .iter()
            .map(|r| ("h/a".to_string(), r.to_string()))
            .collect();
        refs.extend(["h/b", "h/c"].map(|id| (id.to_string(), REFS[0].to_string())));
        let vis = Visible::Refs(refs);
        let told = |conn: &Connection| {
            let lib = parse_coordinate("npm:lib").unwrap();
            let mut out = Vec::new();
            for limit in [1, 3, 100] {
                let f = Filters {
                    limit,
                    include_nonprimary: true,
                    ..Filters::default()
                };
                let text = |v: serde_json::Result<String>| v.unwrap();
                let p = publishes(conn, "h/a", &f, &vis).unwrap();
                out.push(text(serde_json::to_string_pretty(&p)));
                let d = dependents(conn, &lib, None, &f, &vis).unwrap();
                out.push(text(serde_json::to_string_pretty(&d)));
                let i = impact(conn, "h/a", &IMPACT_DEFAULT_SCOPES, 5, &f, &vis).unwrap();
                out.push(text(serde_json::to_string_pretty(&i)));
            }
            let r = resolve(conn, &lib, &vis).unwrap();
            out.push(serde_json::to_string_pretty(&r).unwrap());
            out
        };
        let alone = told(&build(0, 0, false));
        // The last `impact`, that of the highest limit.
        let all = &alone[alone.len() - 2];
        assert!(all.contains("h/c"), "{all}");
        for others in [1, 5, 50] {
            for each in [0, 1, 20] {
                for same in [false, true] {
                    let got = told(&build(others, each, same));
                    for (n, (x, y)) in got.iter().zip(&alone).enumerate() {
                        assert_eq!(x, y, "answer {n}, {others} others with {each}, {same}");
                    }
                }
            }
        }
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

    /// How many repositories depend on a package that several others publish:
    /// the number itself, for who sees all of them, some, and one publisher.
    #[test]
    fn a_dependency_with_several_publishers_is_counted_for_each_repository() {
        const PUBLISHERS: [&str; 3] = ["h/p1", "h/p2", "h/p3"];
        const ALL: [&str; 6] = ["h/p1", "h/p2", "h/p3", "h/a", "h/b", "h/c"];
        let main = "refs/heads/main";
        let build = |keep: &[&str]| {
            let mut corpus = Corpus::default();
            for id in ALL.into_iter().filter(|id| keep.contains(id)) {
                let mut r = Repo::new(id);
                // Two modules of `h/a` depend on it: still one repository.
                let files = ["package.json", "more/package.json"];
                for file in &files[..if id == "h/a" { 2 } else { 1 }] {
                    let m = r.module(Ecosystem::Npm, file, ModuleRole::Primary);
                    if PUBLISHERS.contains(&id) {
                        r.publish(m, "npm:dup", Some("1.0.0"));
                    } else {
                        r.depend(m, "npm:dup", "^1", Scope::Compile, DepSource::Declared);
                    }
                }
                let commit = format!("c-{id}");
                corpus.repos.push(RepoMeta {
                    repo_id: id.to_string(),
                    clone_url: format!("https://{id}.git"),
                    ref_commits: vec![commit.clone()],
                    ref_names: vec![main.into()],
                    default_branch: main.into(),
                    history: Default::default(),
                });
                corpus.snapshots.push(SnapshotResult {
                    snapshot: SnapshotId {
                        repo_id: id.into(),
                        ref_name: main.into(),
                        commit,
                    },
                    files_read: BTreeMap::new(),
                    bytes_read: 0,
                    output: r.out,
                    facts: Default::default(),
                });
            }
            let resolved = resolve::resolve(&mut corpus);
            let mut conn = Connection::open_in_memory().unwrap();
            store::write_conn(&mut conn, &corpus, &resolved, &[]).unwrap();
            conn
        };
        let f = Filters::default();
        let full = build(&ALL);
        let stored: i64 = full
            .query_row(
                "SELECT COUNT(*) FROM dependency WHERE res_kind = 'ambiguous'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(stored, 4);
        for (seen, kind, count) in [
            (&ALL[..], "ambiguous", 3),
            (&["h/p1", "h/p2", "h/a", "h/b"][..], "ambiguous", 2),
            (&["h/p1", "h/a"][..], "cross-repo", 1),
        ] {
            let refs = seen.iter().map(|id| (id.to_string(), main.to_string()));
            let mut asked = vec![(&full, only(seen)), (&full, Visible::Refs(refs.collect()))];
            // The same number from a graph of what is seen and no more.
            let alone = build(seen);
            asked.push((&alone, Visible::All));
            for (conn, vis) in &asked {
                let a = dependencies(conn, "h/a", &f, vis).unwrap();
                assert_eq!(a.results[0].resolution.kind, kind, "{seen:?}");
                for id in PUBLISHERS.iter().filter(|id| seen.contains(id)) {
                    let p = publishes(conn, id, &f, vis).unwrap();
                    assert_eq!(p.results.len(), 1, "{id} {seen:?}");
                    let n = p.results[0].dependent_repos;
                    assert_eq!(n, count, "dependents of {id}, seen: {seen:?}");
                }
            }
        }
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
                    commit: (*c).into(),
                })
                .collect();
            let output = GitlinkParser.parse(&ParseInput {
                snapshot: &snapshot,
                files: &files,
                gitlinks: &gitlinks,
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

    /// One ref of a repo: `(repo, clone URL, ref, version of lib, URLs)`. For
    /// each URL it has a submodule, and an npm and a Cargo dependency on `lib`.
    type AtUrl = (
        &'static str,
        &'static str,
        &'static str,
        Option<&'static str>,
        Vec<&'static str>,
    );

    /// What one ref has that an `AtUrl` does not say: a copy of the npm `lib`
    /// in a folder, a module that publishes nothing, and `more` npm packages of
    /// its first module, each of a name of its own or each `lib` once more.
    #[derive(Clone, Copy, Debug, Default)]
    struct Beyond {
        copy: bool,
        idle: bool,
        more: usize,
        same: bool,
    }

    fn url_graph(refs: &[AtUrl]) -> Connection {
        url_graph_with(refs, &[])
    }

    /// The graph of `refs`, of which the first ones have what `beyond` says.
    fn url_graph_with(refs: &[AtUrl], beyond: &[Beyond]) -> Connection {
        use crate::gitlink::GitlinkParser;
        use crate::parser::{EcosystemParser, FileKind, Gitlink, Limits, ParseInput, SourceFile};
        let mut corpus = Corpus::default();
        for (at, (id, url, rf, version, links)) in refs.iter().enumerate() {
            let mut r = Repo::new(id);
            for (eco, file) in [
                (Ecosystem::Npm, "package.json"),
                (Ecosystem::Cargo, "Cargo.toml"),
            ] {
                let m = r.module(eco, file, ModuleRole::Primary);
                let lib = format!("{}:lib", eco.as_str());
                if version.is_some() {
                    r.publish(m, &lib, *version);
                }
                for of in links {
                    let spec = format!("git+{of}");
                    r.depend(m, &lib, &spec, Scope::Compile, DepSource::Declared);
                    let d = r.out.dependencies.last_mut().unwrap();
                    d.constraint.as_mut().unwrap().parsed = false;
                    if eco == Ecosystem::Npm {
                        let reason = format!("git dependency: {of}");
                        d.target = Resolution::Unresolved { reason };
                    }
                }
            }
            let more = beyond.get(at).copied().unwrap_or_default();
            if more.copy {
                let copy = r.module(Ecosystem::Npm, "v/package.json", ModuleRole::Vendored);
                r.publish(copy, "npm:lib", Some("1.0.0"));
            }
            if more.idle {
                r.module(Ecosystem::Npm, "w/package.json", ModuleRole::Primary);
            }
            for k in 0..more.more {
                let own = format!("npm:{}-{k}", id.replace('/', "-"));
                r.publish(0, if more.same { "npm:lib" } else { &own }, Some("1.0.0"));
            }
            let snapshot = SnapshotId {
                repo_id: id.to_string(),
                ref_name: rf.to_string(),
                commit: format!("c-{id}-{rf}"),
            };
            let (mut text, mut gitlinks) = (String::new(), Vec::new());
            for (n, of) in links.iter().enumerate() {
                text += &format!("[submodule \"s{n}\"]\n\tpath = s{n}\n\turl = {of}\n");
                gitlinks.push(Gitlink {
                    path: format!("s{n}"),
                    commit: "a1".into(),
                });
            }
            let files = [SourceFile {
                path: ".gitmodules".into(),
                blob_oid: "b".into(),
                kind: FileKind::Manifest,
                bytes: text.into_bytes(),
            }];
            r.out.extend(GitlinkParser.parse(&ParseInput {
                snapshot: &snapshot,
                files: &files,
                gitlinks: &gitlinks,
                superproject_url: url,
                limits: &Limits::DEFAULT,
            }));
            if corpus.repos.last().is_none_or(|r| r.repo_id != *id) {
                corpus.repos.push(RepoMeta {
                    repo_id: id.to_string(),
                    clone_url: url.to_string(),
                    ref_commits: Vec::new(),
                    ref_names: Vec::new(),
                    default_branch: "refs/heads/main".into(),
                    history: Default::default(),
                });
            }
            let repo = corpus.repos.last_mut().unwrap();
            repo.ref_commits.push(snapshot.commit.clone());
            repo.ref_names.push(rf.to_string());
            corpus.snapshots.push(SnapshotResult {
                snapshot,
                files_read: BTreeMap::new(),
                bytes_read: 0,
                output: r.out,
                facts: Default::default(),
            });
        }
        let resolved = resolve::resolve(&mut corpus);
        let mut conn = Connection::open_in_memory().unwrap();
        store::write_conn(&mut conn, &corpus, &resolved, &[]).unwrap();
        conn
    }

    /// Each answer about the repos `ids`, and about what they name.
    fn url_answers(conn: &Connection, ids: &[&str], vis: &Visible) -> Vec<String> {
        let f = Filters {
            include_internal: true,
            ..Filters::default()
        };
        url_answers_with(conn, ids, vis, &f)
    }

    /// The same answers, asked with `f`.
    fn url_answers_with(
        conn: &Connection,
        ids: &[&str],
        vis: &Visible,
        f: &Filters,
    ) -> Vec<String> {
        fn json<T: Serialize>(x: Result<T>) -> String {
            match x {
                Ok(x) => serde_json::to_string_pretty(&x).unwrap(),
                Err(e) => e.to_string(),
            }
        }
        let mut out = Vec::new();
        for id in ids {
            out.push(json(dependencies(conn, id, f, vis)));
            out.push(json(publishes(conn, id, f, vis)));
            out.push(json(impact(conn, id, &IMPACT_DEFAULT_SCOPES, 9, f, vis)));
        }
        for c in [
            "npm:lib",
            "cargo:lib",
            "git-submodule:host/x/lib",
            "git-submodule:host/y/lib",
        ] {
            let c = parse_coordinate(c).unwrap();
            out.push(json(dependents(conn, &c, None, f, vis)));
            out.push(json(resolve(conn, &c, vis)));
        }
        out
    }

    /// The clone URLs of the made-up worlds: three spellings of one, two of
    /// another and one that stands alone.
    const WORLD_URLS: [&str; 6] = [
        "https://host/x/lib.git",
        "https://host:8443/x/lib",
        "ssh://git@host:7999/x/lib.git",
        "git@host:y/lib.git",
        "http://HOST:81/y/lib/",
        "https://host/z.git",
    ];

    /// The draws of the world of one number: `below(n)` is the next of them.
    fn world_draws(seed: u64) -> impl FnMut(u64) -> usize {
        let mut state = seed.wrapping_mul(0x9e37_79b9_7f4a_7c15) | 1;
        move |n| {
            state = state
                .wrapping_mul(6_364_136_223_846_793_005)
                .wrapping_add(1_442_695_040_888_963_407);
            ((state >> 33) % n) as usize
        }
    }

    /// Several repos can have one clone URL, as those of two servers on one host
    /// that differ in the scheme or the port. A dependency by that URL comes
    /// from each of them that the caller sees, wherever the others stand.
    #[test]
    fn a_dependency_by_url_comes_from_each_repository_that_is_seen() {
        let main = "refs/heads/main";
        let pairs = [
            ("https://host/x/lib.git", "https://host/x/lib.git"),
            ("https://host:8443/x/lib.git", "https://host:9443/x/lib.git"),
            ("http://host/x/lib", "ssh://git@host:7999/x/lib.git"),
        ];
        for (one, two) in pairs {
            // One stands before the repo that asks, and one after it.
            let refs: [AtUrl; 3] = [
                ("h/a", one, main, Some("1.0.0"), vec![]),
                ("h/m", "https://host/m", main, None, vec![one]),
                ("h/z", two, main, Some("2.0.0"), vec![]),
            ];
            let full = url_graph(&refs);
            for seen in [&["h/a", "h/z"][..], &["h/a"], &["h/z"], &[]] {
                let mut shown = vec!["h/m"];
                shown.extend(seen);
                let vis = only(&shown);
                let of = format!("{one} {two}, {seen:?} seen");
                let f = Filters::default();
                let rows = dependencies(&full, "h/m", &f, &vis).unwrap().results;
                for c in ["git-submodule:host/x/lib", "npm:lib", "cargo:lib"] {
                    let e = rows.iter().find(|e| e.coordinate == c).unwrap();
                    let r = &e.resolution;
                    let mut from: Vec<&str> = r.repo.as_deref().into_iter().collect();
                    from.extend(r.candidates.iter().map(|c| c.repo.as_str()));
                    assert_eq!(from, seen, "{of}: {c} {r:?}");
                    let kind = ["external", "cross-repo", "ambiguous"][seen.len()];
                    assert_eq!(r.kind, kind, "{of}: {c}");
                }
                for id in seen {
                    let i = impact(&full, id, &IMPACT_DEFAULT_SCOPES, 9, &f, &vis).unwrap();
                    let by: Vec<&str> = i.results.iter().map(|r| r.repo.as_str()).collect();
                    assert_eq!(by, ["h/m"], "{of}: impact of {id}");
                }
                let kept = refs.iter().filter(|r| shown.contains(&r.0));
                let kept = url_graph(&kept.cloned().collect::<Vec<_>>());
                let ids = ["h/a", "h/m", "h/z"];
                let absent = url_answers(&kept, &ids, &Visible::All);
                for (hidden, absent) in url_answers(&full, &ids, &vis).iter().zip(&absent) {
                    assert_eq!(hidden, absent, "{of}");
                }
            }
        }
    }

    /// A repo that names its own URL means itself, whoever else has that URL and
    /// whether the caller sees the other one.
    #[test]
    fn a_repository_that_names_its_own_url_means_itself() {
        let (main, own) = ("refs/heads/main", "https://host:8443/x/lib.git");
        for (id, publishes) in [("h/a", None), ("h/a", Some("1.0.0")), ("h/z", None)] {
            let me: AtUrl = ("h/m", own, main, publishes, vec![own]);
            let other: AtUrl = (id, "http://host/x/lib", main, Some("2.0.0"), vec![]);
            let mut refs = vec![me.clone(), other];
            refs.sort_by_key(|r| r.0);
            let full = url_graph(&refs);
            let absent = url_answers(&url_graph(&[me]), &["h/m", id], &Visible::All);
            let hidden = url_answers(&full, &["h/m", id], &only(&["h/m"]));
            assert_eq!(hidden, absent, "{id} {publishes:?}");
            let f = Filters {
                include_internal: true,
                ..Filters::default()
            };
            for vis in [Visible::All, only(&["h/m"]), only(&["h/m", id])] {
                let rows = dependencies(&full, "h/m", &f, &vis).unwrap().results;
                assert_eq!(rows.len(), 3, "{rows:#?}");
                for e in &rows {
                    let r = &e.resolution;
                    let inside = publishes.is_some() && e.kind == "package";
                    let kind = match e.coordinate.as_str() {
                        _ if inside => "internal-resolved",
                        // Left as it was read, as it always was.
                        "npm:lib" => "unresolved",
                        _ => "external",
                    };
                    assert_eq!(r.kind, kind, "{id}: {} {r:?}", e.coordinate);
                    if e.kind == "gitlink" {
                        assert_eq!(r.reason.as_deref(), Some(crate::gitlink::SELF_URL));
                    }
                }
                let i = impact(&full, "h/m", &IMPACT_DEFAULT_SCOPES, 9, &f, &vis);
                assert!(i.unwrap().results.is_empty());
            }
        }
    }

    /// The graph says who shares a URL, whether a caller sees them or not. No
    /// answer to a caller depends on those that they do not see: no row, number
    /// or error.
    #[test]
    fn who_shares_a_url_is_told_only_of_repositories_that_are_seen() {
        let main = "refs/heads/main";
        let url = "https://host/x/lib.git";
        let refs: Vec<AtUrl> = vec![
            ("h/a", url, main, Some("1.0.0"), vec![]),
            ("h/m", "https://host/m", main, None, vec![url]),
            ("h/z", "http://host:81/x/lib", main, Some("2.0.0"), vec![]),
        ];
        let ids = ["h/a", "h/m", "h/z", "h/none"];
        for seen in [&["h/m"][..], &["h/a", "h/m"], &["h/m", "h/z"], &["h/a"]] {
            let vis = only(seen);
            let conn = url_graph(&refs);
            let before = url_answers(&conn, &ids, &vis);
            let group: i64 = conn
                .query_row("SELECT url FROM repo_same_url LIMIT 1", [], |r| r.get(0))
                .unwrap();
            // More of them, before and after the others.
            for n in 0..40 {
                let id = format!("{}/hidden-{n}", ["a", "z"][n % 2]);
                let row = params![id, group];
                conn.execute(
                    "INSERT INTO repo_same_url(repo_id, url) VALUES (?1, ?2)",
                    row,
                )
                .unwrap();
            }
            let after = url_answers(&conn, &ids, &vis);
            assert_eq!(after, before, "{seen:?}");
            assert!(!after.concat().contains("hidden-"), "{seen:?}");
            // Nor on those that the graph has and the caller does not see.
            for id in ids.iter().filter(|id| !seen.contains(id)) {
                conn.execute("DELETE FROM repo_same_url WHERE repo_id = ?1", [id])
                    .unwrap();
            }
            if seen.contains(&"h/a") {
                // The row holds the first repo, `h/a`.
                assert_eq!(url_answers(&conn, &ids, &vis), before, "{seen:?}");
            }
        }
    }

    /// Made-up repos of which many have one clone URL, also that of a repo that
    /// names itself: each answer is the same with those that are not seen and
    /// without them. `LF_URL_WORLDS` says how many worlds.
    #[test]
    fn repositories_of_one_url_that_are_not_seen_are_as_absent() {
        const IDS: [&str; 6] = ["h/a", "h/b", "h/c", "h/d", "h/e", "h/f"];
        const URLS: [&str; 6] = WORLD_URLS;
        const REFS: [&str; 2] = ["refs/heads/main", "refs/heads/next"];
        let worlds = std::env::var("LF_URL_WORLDS").ok();
        let worlds: u64 = worlds.and_then(|n| n.parse().ok()).unwrap_or(300);
        // How often a URL that a seen repo names is that of: one that is seen
        // and a hidden one; two that are seen; only hidden ones; the repo
        // itself and a hidden one.
        let mut drawn = [0u64; 4];
        for world in 0..worlds {
            let mut below = world_draws(world);
            let mut refs: Vec<AtUrl> = Vec::new();
            for id in IDS.iter().take(3 + below(4)) {
                let url = URLS[below(6)];
                for rf in REFS.iter().take(1 + below(2)) {
                    let version = [None, Some("1.0.0"), Some("2.0.0")][below(3)];
                    let links = (0..below(3)).map(|_| URLS[below(6)]).collect();
                    refs.push((id, url, rf, version, links));
                }
            }
            let full = url_graph(&refs);
            for _ in 0..4 {
                let kept: Vec<AtUrl> = refs.iter().filter(|_| below(5) < 3).cloned().collect();
                let seen = kept.iter().map(|r| (r.0.to_string(), r.2.to_string()));
                let vis = Visible::Refs(seen.collect());
                let hidden = url_answers(&full, &IDS, &vis);
                let absent = url_answers(&url_graph(&kept), &IDS, &Visible::All);
                for (hidden, absent) in hidden.iter().zip(&absent) {
                    assert_eq!(hidden, absent, "world {world}: {refs:?}\nseen: {kept:?}");
                }
                for (id, _, _, _, links) in &kept {
                    for of in links {
                        let of = canonical_git_url(of);
                        let with = |all: &[AtUrl]| -> BTreeSet<&str> {
                            let all = all.iter().filter(|r| canonical_git_url(r.1) == of);
                            all.map(|r| r.0).collect()
                        };
                        let (all, seen) = (with(&refs), with(&kept));
                        let hides = all.len() > seen.len();
                        drawn[0] += u64::from(seen.len() == 1 && hides);
                        drawn[1] += u64::from(seen.len() > 1 && !seen.contains(id));
                        drawn[2] += u64::from(seen.is_empty() && hides);
                        drawn[3] += u64::from(seen.contains(id) && hides);
                    }
                }
            }
        }
        println!("URLS: {worlds} worlds, drawn {drawn:?}");
        assert!(drawn.iter().all(|n| *n >= worlds / 10), "{drawn:?}");
    }

    /// Made-up repos with rows that are equal in all that they are sorted by:
    /// one module on several refs, a package that a module and a copy of it
    /// both publish, modules that publish nothing. With them stands a crowd
    /// that no caller sees, of repos with many packages. Each answer, also a
    /// short one and one with the modules that are not primary, is the same
    /// with those that are not seen and without them. `LF_ROW_WORLDS` says how
    /// many worlds.
    #[test]
    fn equal_rows_of_seen_refs_come_as_without_a_crowd_that_is_not_seen() {
        const IDS: [&str; 4] = ["h/a", "h/b", "h/c", "h/d"];
        const CROWD: [&str; 40] = [
            "h/o00", "h/o01", "h/o02", "h/o03", "h/o04", "h/o05", "h/o06", "h/o07", "h/o08",
            "h/o09", "h/o10", "h/o11", "h/o12", "h/o13", "h/o14", "h/o15", "h/o16", "h/o17",
            "h/o18", "h/o19", "h/o20", "h/o21", "h/o22", "h/o23", "h/o24", "h/o25", "h/o26",
            "h/o27", "h/o28", "h/o29", "h/o30", "h/o31", "h/o32", "h/o33", "h/o34", "h/o35",
            "h/o36", "h/o37", "h/o38", "h/o39",
        ];
        const URLS: [&str; 6] = WORLD_URLS;
        // Not in the order of their names.
        const REFS: [&str; 4] = [
            "refs/heads/main",
            "refs/heads/dev",
            "refs/heads/z",
            "refs/tags/v1",
        ];
        let worlds = std::env::var("LF_ROW_WORLDS").ok();
        let worlds: u64 = worlds.and_then(|n| n.parse().ok()).unwrap_or(150);
        // How often a caller sees: a repo on three or more refs; a package of
        // a module and of a copy of it on one ref; a module that publishes
        // nothing on two or more refs of a repo; ten or more hidden repos with
        // ten times the publications that are seen, of names of their own; the
        // same, each of them `lib`.
        let mut drawn = [0u64; 5];
        for world in 0..worlds {
            let mut below = world_draws(world + (1 << 40));
            let mut refs: Vec<AtUrl> = Vec::new();
            let mut beyond: Vec<Beyond> = Vec::new();
            for id in IDS.iter().take(2 + below(3)) {
                let url = URLS[below(6)];
                let (count, first) = (1 + below(4), below(4));
                for k in 0..count {
                    let version = [None, Some("1.0.0"), Some("2.0.0")][below(3)];
                    let links = (0..below(3)).map(|_| URLS[below(6)]).collect();
                    refs.push((id, url, REFS[(first + k) % 4], version, links));
                    beyond.push(Beyond {
                        copy: below(2) == 0,
                        idle: below(2) == 0,
                        more: below(3),
                        same: below(2) == 0,
                    });
                }
            }
            let front = refs.len();
            let (crowd, each) = (5 + below(36), [0, 1, 5, 20][below(4)]);
            let same = below(2) == 0;
            for id in CROWD.iter().take(crowd) {
                let version = [None, Some("1.0.0"), Some("2.0.0")][below(3)];
                let links = (0..below(2)).map(|_| URLS[below(6)]).collect();
                refs.push((id, URLS[below(6)], REFS[0], version, links));
                beyond.push(Beyond {
                    more: each,
                    same,
                    ..Beyond::default()
                });
            }
            let full = url_graph_with(&refs, &beyond);
            let ids = [IDS[0], IDS[1], IDS[2], IDS[3], CROWD[0]];
            for _ in 0..4 {
                let keep: Vec<usize> = (0..front).filter(|_| below(5) < 3).collect();
                let kept: Vec<AtUrl> = keep.iter().map(|n| refs[*n].clone()).collect();
                let more: Vec<Beyond> = keep.iter().map(|n| beyond[*n]).collect();
                let seen = kept.iter().map(|r| (r.0.to_string(), r.2.to_string()));
                let vis = Visible::Refs(seen.collect());
                let part = url_graph_with(&kept, &more);
                let f = Filters {
                    limit: [1, 3, 50][below(3)],
                    include_internal: true,
                    include_nonprimary: true,
                    ..Filters::default()
                };
                let hidden = url_answers_with(&full, &ids, &vis, &f);
                let absent = url_answers_with(&part, &ids, &Visible::All, &f);
                for (hidden, absent) in hidden.iter().zip(&absent) {
                    assert_eq!(
                        hidden, absent,
                        "world {world}, limit {}: {refs:?}\n{beyond:?}\nseen: {kept:?}",
                        f.limit
                    );
                }
                let on = |id: &str, which: &dyn Fn(&AtUrl, &Beyond) -> bool| {
                    let of = kept.iter().zip(&more);
                    of.filter(|(r, b)| r.0 == id && which(r, b)).count()
                };
                let idle =
                    |id: &str| on(id, &|_, b| b.idle) > 1 || on(id, &|r, _| r.3.is_none()) > 1;
                let packages = |r: &AtUrl, b: &Beyond| {
                    2 * usize::from(r.3.is_some()) + usize::from(b.copy) + b.more
                };
                let all: usize = refs.iter().zip(&beyond).map(|(r, b)| packages(r, b)).sum();
                let seen: usize = kept.iter().zip(&more).map(|(r, b)| packages(r, b)).sum();
                let many = !kept.is_empty() && crowd >= 10 && all - seen >= 10 * seen.max(1);
                drawn[0] += u64::from(IDS.iter().any(|id| on(id, &|_, _| true) > 2));
                drawn[1] += u64::from(kept.iter().zip(&more).any(|(r, b)| r.3.is_some() && b.copy));
                drawn[2] += u64::from(IDS.iter().any(|id| idle(id)));
                drawn[3] += u64::from(many && !same);
                drawn[4] += u64::from(many && same);
            }
        }
        println!("ROWS: {worlds} worlds, drawn {drawn:?}");
        assert!(drawn.iter().all(|n| *n >= worlds / 4), "{drawn:?}");
    }

    /// A graph that has lost the table of the clone URLs is not answered from
    /// as one in which every URL is that of a single repo: a row that names a
    /// URL gives an error, for a caller of some refs and for one who sees all.
    /// A graph of an older layout is refused when it is opened, so here the
    /// table goes away under an open graph.
    #[test]
    fn a_graph_without_the_clone_urls_is_not_answered_from() {
        const URL: &str = "https://host/x/lib.git";
        const MAIN: &str = "refs/heads/main";
        let refs: Vec<AtUrl> = vec![
            ("h/a", URL, MAIN, Some("1.0.0"), vec![]),
            ("h/b", URL, MAIN, Some("2.0.0"), vec![]),
            ("h/c", "https://host/z.git", MAIN, None, vec![URL]),
        ];
        let f = Filters::default();
        let seen = refs.iter().map(|r| (r.0.to_string(), r.2.to_string()));
        for vis in [Visible::Refs(seen.collect()), Visible::All] {
            let conn = url_graph(&refs);
            assert!(dependencies(&conn, "h/c", &f, &vis).is_ok());
            conn.execute_batch("DROP TABLE repo_same_url;").unwrap();
            let told = dependencies(&conn, "h/c", &f, &vis).map(|d| d.total);
            let why = format!("{:#}", told.unwrap_err());
            assert!(why.contains("repo_same_url"), "{why}");
        }
    }
}
