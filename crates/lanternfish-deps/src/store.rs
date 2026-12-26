//! The SQLite graph store (design §5): one `<tier>.db` per tier.
//!
//! Every fact table carries `snapshot_id`, and `snapshot` carries
//! `(repo_id, ref_name, commit)`, so per-ref graphs need no schema change.
//! Every row keeps `(path, line, blob_oid)` for citation. Dependency rows
//! are stored one per parser fact (no uniqueness on (module, coordinate,
//! source): the same name can appear under two scopes or two versions); the
//! query layer folds them.

use std::path::Path;

use anyhow::{Context, Result};
use rusqlite::{Connection, OpenFlags, params};

use crate::Corpus;
use crate::model::Resolution;
use crate::resolve::{Resolved, Via};

/// Schema version, stored in `meta`. 2: `module.cite_path`. 3:
/// `dependency.published_{form,how,why}` and `published_basis`
/// (`serving-incremental.md` §7.7). 4: build-fact tables
/// (`docs/design/build-facts.md` §5), on top of 3. 8: `bf_pin` by target and
/// commit, and what could not be read for the fork ranking. There is no 5, 6
/// or 7 here.
pub const SCHEMA_VERSION: &str = "8";

/// The layout before `published_form`; [`has_published_form`] tells it.
pub const SCHEMA_VERSION_V2: &str = "2";

/// Every schema [`open_read_only`] opens. In an older graph the submodule pins
/// are of rows, not of repositories: it is refused, never read as one without
/// pins.
pub const READABLE_SCHEMA_VERSIONS: &[&str] = &[SCHEMA_VERSION];

const SCHEMA: &str = r#"
CREATE TABLE meta(key TEXT PRIMARY KEY, value TEXT NOT NULL);
CREATE TABLE repo(
  repo_id TEXT PRIMARY KEY,
  clone_url TEXT NOT NULL,
  fork_cluster INTEGER,          -- index into fork clusters, NULL if none
  is_fork INTEGER NOT NULL       -- 1 = non-upstream member of a cluster
);
-- The repos that have the clone URL of another one, by its canonical form: the
-- same number for the same URL. A row resolved by URL (`res_via` = git-url)
-- names one of them and stands for all. Additive: without the table each repo
-- stands for itself.
CREATE TABLE repo_same_url(repo_id TEXT PRIMARY KEY, url INTEGER NOT NULL);
CREATE INDEX repo_same_url_url ON repo_same_url(url, repo_id);
CREATE TABLE snapshot(
  id INTEGER PRIMARY KEY,
  repo_id TEXT NOT NULL REFERENCES repo(repo_id),
  ref_name TEXT NOT NULL,
  commit_id TEXT NOT NULL,
  files_read TEXT NOT NULL,      -- JSON {parser group: count}
  UNIQUE(repo_id, ref_name)
);
CREATE TABLE module(
  id INTEGER PRIMARY KEY,
  snapshot_id INTEGER NOT NULL REFERENCES snapshot(id),
  ecosystem TEXT NOT NULL,
  build_system TEXT NOT NULL,
  path TEXT NOT NULL,
  manifest_path TEXT NOT NULL,
  name TEXT,
  role TEXT NOT NULL,
  parent_id INTEGER REFERENCES module(id),
  -- Where the module is declared: the file that names it (the manifest,
  -- or e.g. the Gradle settings file), its line and that file's blob.
  cite_path TEXT NOT NULL,
  line INTEGER,
  blob_oid TEXT NOT NULL
);
CREATE TABLE publication(
  id INTEGER PRIMARY KEY,
  module_id INTEGER NOT NULL REFERENCES module(id),
  snapshot_id INTEGER NOT NULL REFERENCES snapshot(id),
  ecosystem TEXT NOT NULL,
  name TEXT NOT NULL,
  version TEXT,
  confidence TEXT NOT NULL,
  indexed INTEGER NOT NULL,      -- 0 = suppressed (non-primary module)
  path TEXT NOT NULL,
  line INTEGER,
  blob_oid TEXT NOT NULL
);
CREATE TABLE dependency(
  id INTEGER PRIMARY KEY,
  module_id INTEGER NOT NULL REFERENCES module(id),
  snapshot_id INTEGER NOT NULL REFERENCES snapshot(id),
  ecosystem TEXT NOT NULL,
  name TEXT NOT NULL,
  raw_name TEXT NOT NULL,
  constraint_raw TEXT,
  constraint_parsed INTEGER,
  locked_version TEXT,
  scope TEXT NOT NULL,
  source TEXT NOT NULL,
  lock_only INTEGER NOT NULL,    -- locked with no declared sibling: transitive pin
  res_kind TEXT NOT NULL,        -- internal-resolved|cross-repo|external|unresolved|ambiguous
  res_via TEXT NOT NULL,         -- parser|same-snapshot|index|git-url|no-publisher
  res_module_id INTEGER REFERENCES module(id),
  res_repo_id TEXT,
  res_manifest_path TEXT,
  res_reason TEXT,
  compat TEXT NOT NULL,          -- satisfies|outside|unknown
  compat_note TEXT,
  path TEXT NOT NULL,
  line INTEGER,
  blob_oid TEXT NOT NULL,
  published_form TEXT,           -- confirmed|differs|unchecked; NULL = not publishable scope
  published_how TEXT,            -- bundled|dropped|rescoped (differs only)
  published_why TEXT             -- machine reason (differs and unchecked)
);
-- The files a published_form verdict read beyond the row's own file
-- (parent POMs, possibly in other repos): at query time a verdict whose
-- basis the caller cannot see reads as unchecked / external_parent.
CREATE TABLE published_basis(
  dependency_id INTEGER NOT NULL REFERENCES dependency(id),
  repo_id TEXT NOT NULL,
  ref_name TEXT NOT NULL,
  path TEXT NOT NULL,
  blob_oid TEXT NOT NULL
);
CREATE INDEX published_basis_dep ON published_basis(dependency_id);
-- NuGet (agent-tools §5.2): a project's own DevelopmentDependency (1 true,
-- 0 absent or false, NULL not a literal), and the verdict a reference row
-- gets when every publisher of its target the caller can see has dev = 0.
-- Additive: a graph without them reads every such row as stored.
CREATE TABLE nuget_dev_dependency(
  module_id INTEGER PRIMARY KEY REFERENCES module(id),
  dev INTEGER
);
CREATE TABLE published_if_not_dev(
  dependency_id INTEGER PRIMARY KEY REFERENCES dependency(id),
  form TEXT NOT NULL,
  how TEXT,
  why TEXT
);
CREATE TABLE dep_candidate(
  dependency_id INTEGER NOT NULL REFERENCES dependency(id),
  rank INTEGER NOT NULL,
  repo_id TEXT NOT NULL,
  module_id INTEGER REFERENCES module(id),
  manifest_path TEXT NOT NULL,
  version TEXT,
  confidence TEXT NOT NULL,
  is_fork INTEGER NOT NULL,
  PRIMARY KEY(dependency_id, rank)
);
CREATE TABLE diagnostic(
  id INTEGER PRIMARY KEY,
  snapshot_id INTEGER NOT NULL REFERENCES snapshot(id),
  severity TEXT NOT NULL,
  code TEXT NOT NULL,
  message TEXT NOT NULL,
  path TEXT NOT NULL,
  line INTEGER,
  blob_oid TEXT NOT NULL
);
CREATE TABLE fork_cluster(cluster INTEGER NOT NULL, rank INTEGER NOT NULL, repo_id TEXT NOT NULL,
  PRIMARY KEY(cluster, rank));
-- The fork-rank inputs per pinned ref (R44), so the clusters can be
-- recomputed over the refs one caller sees: `fork_cluster` and the
-- `is_fork` columns are the answer for a caller who sees every ref.
-- `root_unread`, `tag_unread`: git could not read the way to the root, the tag.
CREATE TABLE fork_repo(repo_id TEXT PRIMARY KEY, default_branch TEXT NOT NULL,
  first_parent_root TEXT, root_unread INTEGER NOT NULL);
CREATE TABLE fork_ref(repo_id TEXT NOT NULL, seq INTEGER NOT NULL, ref_name TEXT NOT NULL,
  commit_id TEXT NOT NULL, tag_time INTEGER, tag_unread INTEGER NOT NULL,
  PRIMARY KEY(repo_id, seq));
CREATE INDEX dependency_coord ON dependency(ecosystem, name);
CREATE INDEX dependency_module ON dependency(module_id);
CREATE INDEX dependency_snapshot ON dependency(snapshot_id);
CREATE INDEX dependency_res_repo ON dependency(res_repo_id);
CREATE INDEX publication_coord ON publication(ecosystem, name);
CREATE INDEX publication_snapshot ON publication(snapshot_id);
CREATE INDEX module_snapshot ON module(snapshot_id);
CREATE INDEX diagnostic_snapshot ON diagnostic(snapshot_id);
-- Repo-level edges for impact(): one row per cross-repo or ambiguous fact,
-- per candidate repo.
CREATE VIEW repo_edge AS
  SELECT s.repo_id AS src_repo, d.res_repo_id AS dst_repo, d.id AS dependency_id,
         d.scope, m.role, d.lock_only, 0 AS via_ambiguous
    FROM dependency d JOIN module m ON m.id = d.module_id JOIN snapshot s ON s.id = d.snapshot_id
   WHERE d.res_kind = 'cross-repo'
  UNION ALL
  SELECT s.repo_id, c.repo_id, d.id, d.scope, m.role, d.lock_only, 1
    FROM dependency d JOIN dep_candidate c ON c.dependency_id = d.id
    JOIN module m ON m.id = d.module_id JOIN snapshot s ON s.id = d.snapshot_id
   WHERE d.res_kind = 'ambiguous';
"#;

/// The stable kebab-case name of a model enum (as stored).
pub fn kebab<T: serde::Serialize>(v: &T) -> String {
    serde_json::to_value(v)
        .ok()
        .and_then(|v| v.as_str().map(str::to_string))
        .unwrap_or_default()
}

pub fn res_kind_name(r: &Resolution) -> &'static str {
    match r {
        Resolution::Pending => "pending",
        Resolution::InternalResolved { .. } => "internal-resolved",
        Resolution::CrossRepo { .. } => "cross-repo",
        Resolution::External => "external",
        Resolution::Unresolved { .. } => "unresolved",
        Resolution::Ambiguous { .. } => "ambiguous",
    }
}

fn via_str(v: Via) -> &'static str {
    match v {
        Via::Parser => "parser",
        Via::SameSnapshot => "same-snapshot",
        Via::Index => "index",
        Via::GitUrl => "git-url",
        Via::NoPublisher => "no-publisher",
    }
}

/// Write a resolved corpus to a new database at `path`. The file is built
/// next to `path` under a temporary name and renamed into place, so readers
/// never see a half-written graph.
pub fn write(
    path: &Path,
    corpus: &Corpus,
    resolved: &Resolved,
    meta: &[(&str, String)],
) -> Result<()> {
    write_with(path, corpus, resolved, meta, None).map(|_| ())
}

/// [`write`], plus the submodule pins against the mirrors of `pins`
/// ([`crate::facts::pins::write`]) in the same file, before it is renamed into
/// place. Gives how many pins there are.
pub fn write_with(
    path: &Path,
    corpus: &Corpus,
    resolved: &Resolved,
    meta: &[(&str, String)],
    pins: Option<&lanternfish_core::Manifest>,
) -> Result<usize> {
    let tmp = path.with_extension("db.tmp");
    if tmp.exists() {
        std::fs::remove_file(&tmp).with_context(|| format!("remove {}", tmp.display()))?;
    }
    let mut n = 0;
    {
        let mut conn =
            Connection::open(&tmp).with_context(|| format!("create {}", tmp.display()))?;
        write_conn(&mut conn, corpus, resolved, meta)?;
        if let Some(m) = pins {
            n = crate::facts::pins::write(&conn, m, corpus).context("write submodule pins")?;
        }
    }
    std::fs::rename(&tmp, path)
        .with_context(|| format!("rename {} -> {}", tmp.display(), path.display()))?;
    Ok(n)
}

/// Write a resolved corpus into an empty connection.
pub fn write_conn(
    conn: &mut Connection,
    corpus: &Corpus,
    resolved: &Resolved,
    meta: &[(&str, String)],
) -> Result<()> {
    conn.execute_batch("PRAGMA journal_mode=OFF; PRAGMA synchronous=OFF;")?;
    conn.execute_batch(SCHEMA).context("create schema")?;
    conn.execute_batch(crate::facts::store::BF_SCHEMA)
        .context("create build-fact schema")?;
    let tx = conn.transaction()?;
    {
        let mut ins_meta = tx.prepare("INSERT INTO meta(key, value) VALUES (?1, ?2)")?;
        ins_meta.execute(params!["schema_version", SCHEMA_VERSION])?;
        ins_meta.execute(params![
            "bf_resolver_version",
            crate::facts::RESOLVER_VERSION
        ])?;
        for (k, v) in meta {
            ins_meta.execute(params![k, v])?;
        }
        let mut ins_repo = tx.prepare(
            "INSERT INTO repo(repo_id, clone_url, fork_cluster, is_fork) VALUES (?1, ?2, ?3, ?4)",
        )?;
        for r in &corpus.repos {
            let cluster = resolved.forks.cluster_of(&r.repo_id).map(|c| c as i64);
            ins_repo.execute(params![
                r.repo_id,
                r.clone_url,
                cluster,
                resolved.forks.is_fork(&r.repo_id)
            ])?;
        }
        let mut shared: Vec<Vec<usize>> = crate::resolve::repos_by_url(&corpus.repos)
            .into_values()
            .filter(|of| of.len() > 1)
            .collect();
        shared.sort();
        let mut ins_url = tx.prepare("INSERT INTO repo_same_url(repo_id, url) VALUES (?1, ?2)")?;
        for (n, of) in shared.iter().enumerate() {
            for r in of.iter().filter_map(|&i| corpus.repos.get(i)) {
                ins_url.execute(params![r.repo_id, n as i64])?;
            }
        }
        let mut ins_fc =
            tx.prepare("INSERT INTO fork_cluster(cluster, rank, repo_id) VALUES (?1, ?2, ?3)")?;
        for (ci, c) in resolved.forks.clusters.iter().enumerate() {
            for (rank, r) in c.iter().enumerate() {
                ins_fc.execute(params![ci as i64, rank as i64, r])?;
            }
        }

        let mut ins_fr = tx.prepare(
            "INSERT INTO fork_repo(repo_id, default_branch, first_parent_root, root_unread) VALUES (?1, ?2, ?3, ?4)",
        )?;
        let mut ins_fref = tx.prepare(
            "INSERT INTO fork_ref(repo_id, seq, ref_name, commit_id, tag_time, tag_unread) VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
        )?;
        for r in &corpus.repos {
            ins_fr.execute(params![
                r.repo_id,
                r.default_branch,
                r.history.first_parent_root,
                r.history.root_unread
            ])?;
            for (i, (name, commit)) in r.ref_names.iter().zip(&r.ref_commits).enumerate() {
                ins_fref.execute(params![
                    r.repo_id,
                    i as i64,
                    name,
                    commit,
                    r.history.tag_times.get(name),
                    r.history.tags_unread.contains(name)
                ])?;
            }
        }

        let mut ins_snap = tx.prepare(
            "INSERT INTO snapshot(repo_id, ref_name, commit_id, files_read) VALUES (?1, ?2, ?3, ?4)",
        )?;
        let mut ins_mod = tx.prepare(
            "INSERT INTO module(snapshot_id, ecosystem, build_system, path, manifest_path, name, role, cite_path, line, blob_oid)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)",
        )?;
        let mut set_parent = tx.prepare("UPDATE module SET parent_id = ?1 WHERE id = ?2")?;
        let mut ins_pub = tx.prepare(
            "INSERT INTO publication(module_id, snapshot_id, ecosystem, name, version, confidence, indexed, path, line, blob_oid)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)",
        )?;
        let mut ins_diag = tx.prepare(
            "INSERT INTO diagnostic(snapshot_id, severity, code, message, path, line, blob_oid)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
        )?;

        // Global module ids per snapshot, needed before dependencies (which
        // may point at modules of other snapshots).
        let mut module_ids: Vec<Vec<i64>> = Vec::with_capacity(corpus.snapshots.len());
        let mut snap_ids: Vec<i64> = Vec::with_capacity(corpus.snapshots.len());
        for (si, s) in corpus.snapshots.iter().enumerate() {
            let files = serde_json::to_string(&s.files_read)?;
            ins_snap.execute(params![
                s.snapshot.repo_id,
                s.snapshot.ref_name,
                s.snapshot.commit,
                files
            ])?;
            let sid = tx.last_insert_rowid();
            snap_ids.push(sid);
            let mut ids = Vec::with_capacity(s.output.modules.len());
            for m in &s.output.modules {
                ins_mod.execute(params![
                    sid,
                    m.ecosystem.as_str(),
                    kebab(&m.build_system),
                    m.path,
                    m.manifest_path,
                    m.name,
                    kebab(&m.role),
                    m.provenance.path,
                    m.provenance.line,
                    m.provenance.blob_oid
                ])?;
                ids.push(tx.last_insert_rowid());
            }
            for (m, id) in s.output.modules.iter().zip(&ids) {
                if let Some(p) = m.parent.and_then(|p| ids.get(p.0 as usize)) {
                    set_parent.execute(params![p, id])?;
                }
            }
            for (pi, p) in s.output.publications.iter().enumerate() {
                let Some(&mid) = ids.get(p.module.0 as usize) else {
                    continue;
                };
                let indexed = resolved
                    .indexed
                    .get(si)
                    .and_then(|f| f.get(pi))
                    .copied()
                    .unwrap_or(false);
                ins_pub.execute(params![
                    mid,
                    sid,
                    p.coordinate.ecosystem.as_str(),
                    p.coordinate.name,
                    p.version,
                    kebab(&p.confidence),
                    indexed,
                    p.provenance.path,
                    p.provenance.line,
                    p.provenance.blob_oid
                ])?;
            }
            for (m, dev) in &s.output.dev_dependency {
                if let Some(&mid) = ids.get(m.0 as usize) {
                    tx.prepare_cached(
                        "INSERT OR REPLACE INTO nuget_dev_dependency(module_id, dev) VALUES (?1, ?2)",
                    )?
                    .execute(params![mid, dev])?;
                }
            }
            for d in &s.output.diagnostics {
                ins_diag.execute(params![
                    sid,
                    kebab(&d.severity),
                    kebab(&d.code),
                    d.message,
                    d.provenance.path,
                    d.provenance.line,
                    d.provenance.blob_oid
                ])?;
            }
            module_ids.push(ids);
        }

        let mut ins_dep = tx.prepare(
            "INSERT INTO dependency(module_id, snapshot_id, ecosystem, name, raw_name, constraint_raw,
               constraint_parsed, locked_version, scope, source, lock_only, res_kind, res_via,
               res_module_id, res_repo_id, res_manifest_path, res_reason, compat, compat_note,
               path, line, blob_oid, published_form, published_how, published_why)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17,
                     ?18, ?19, ?20, ?21, ?22, ?23, ?24, ?25)",
        )?;
        let mut ins_basis = tx.prepare(
            "INSERT INTO published_basis(dependency_id, repo_id, ref_name, path, blob_oid)
             VALUES (?1, ?2, ?3, ?4, ?5)",
        )?;
        let mut ins_cand = tx.prepare(
            "INSERT INTO dep_candidate(dependency_id, rank, repo_id, module_id, manifest_path, version, confidence, is_fork)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
        )?;
        let mut dep_ids: crate::facts::store::DepIds = std::collections::HashMap::new();
        for (si, s) in corpus.snapshots.iter().enumerate() {
            let ids = &module_ids[si];
            for (di, d) in s.output.dependencies.iter().enumerate() {
                let Some(&mid) = ids.get(d.module.0 as usize) else {
                    continue;
                };
                let annot = resolved.annots.get(si).and_then(|a| a.get(di));
                let gid = |snap: usize, m: crate::model::ModuleIdx| {
                    module_ids
                        .get(snap)
                        .and_then(|v| v.get(m.0 as usize))
                        .copied()
                };
                let (res_module, res_repo, res_manifest, res_reason) = match &d.target {
                    Resolution::InternalResolved { module } => (
                        ids.get(module.0 as usize).copied(),
                        Some(s.snapshot.repo_id.clone()),
                        s.output
                            .modules
                            .get(module.0 as usize)
                            .map(|m| m.manifest_path.clone()),
                        None,
                    ),
                    Resolution::CrossRepo {
                        repo_id,
                        manifest_path,
                    } => (
                        annot
                            .and_then(|a| a.candidates.first())
                            .and_then(|c| gid(c.snap, c.module)),
                        Some(repo_id.clone()),
                        Some(manifest_path.clone()),
                        None,
                    ),
                    Resolution::Unresolved { reason } => (None, None, None, Some(reason.clone())),
                    Resolution::Ambiguous { candidates } => (
                        None,
                        None,
                        None,
                        Some(format!("{} publishers", candidates.len())),
                    ),
                    Resolution::External => (
                        None,
                        None,
                        None,
                        annot.and_then(|a| a.external_reason.clone()),
                    ),
                    Resolution::Pending => (None, None, None, None),
                };
                ins_dep.execute(params![
                    mid,
                    snap_ids[si],
                    d.coordinate.ecosystem.as_str(),
                    d.coordinate.name,
                    d.raw_name,
                    d.constraint.as_ref().map(|c| c.raw.as_str()),
                    d.constraint.as_ref().map(|c| c.parsed),
                    d.locked_version,
                    kebab(&d.scope),
                    kebab(&d.source),
                    annot.is_some_and(|a| a.lock_only),
                    res_kind_name(&d.target),
                    via_str(annot.map_or(Via::Parser, |a| a.via)),
                    res_module,
                    res_repo,
                    res_manifest,
                    res_reason,
                    annot.map_or("unknown", |a| a.compat.as_str()),
                    annot.and_then(|a| a.compat_note.as_deref()),
                    d.provenance.path,
                    d.provenance.line,
                    d.provenance.blob_oid,
                    d.published.as_ref().map(|p| p.form.as_str()),
                    d.published.as_ref().and_then(|p| p.how).map(|h| h.as_str()),
                    d.published.as_ref().and_then(|p| p.why.as_deref()),
                ])?;
                let dep_id = tx.last_insert_rowid();
                for b in d.published.iter().flat_map(|p| &p.basis) {
                    ins_basis
                        .execute(params![dep_id, b.repo_id, b.ref_name, b.path, b.blob_oid])?;
                }
                if let Some(v) = d.published.as_ref().and_then(|p| p.if_not_dev.as_deref()) {
                    tx.prepare_cached(
                        "INSERT INTO published_if_not_dev(dependency_id, form, how, why)
                         VALUES (?1, ?2, ?3, ?4)",
                    )?
                    .execute(params![
                        dep_id,
                        v.form.as_str(),
                        v.how.map(|h| h.as_str()),
                        v.why.as_deref()
                    ])?;
                }
                if d.coordinate.ecosystem != crate::model::Ecosystem::GitSubmodule
                    && !d.source.is_pin()
                {
                    dep_ids
                        .entry((
                            mid,
                            d.provenance.path.clone(),
                            d.coordinate.name.clone(),
                            d.provenance.line,
                        ))
                        .or_insert(dep_id);
                }
                let ambiguous = matches!(d.target, Resolution::Ambiguous { .. });
                if let Some(a) = annot.filter(|_| ambiguous) {
                    for (rank, c) in a.candidates.iter().enumerate() {
                        ins_cand.execute(params![
                            dep_id,
                            rank as i64,
                            c.repo_id,
                            gid(c.snap, c.module),
                            c.manifest_path,
                            c.version,
                            kebab(&c.confidence),
                            c.is_fork
                        ])?;
                    }
                }
            }
        }
        // Build facts (design build-facts §5, §7 phase 2).
        crate::facts::store::write_corpus(&tx, corpus, &snap_ids, &module_ids, &dep_ids)
            .context("write build facts")?;
    }
    tx.commit()?;
    conn.execute_batch("ANALYZE;")?;
    Ok(())
}

/// Open a graph database read-only.
pub fn open_read_only(path: &Path) -> Result<Connection> {
    let conn = Connection::open_with_flags(
        path,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )
    .with_context(|| format!("open {}", path.display()))?;
    let v: String = conn
        .query_row(
            "SELECT value FROM meta WHERE key = 'schema_version'",
            [],
            |r| r.get(0),
        )
        .with_context(|| format!("{} is not a lanternfish-deps graph", path.display()))?;
    anyhow::ensure!(
        READABLE_SCHEMA_VERSIONS.contains(&v.as_str()),
        "graph schema {v} is not one of {READABLE_SCHEMA_VERSIONS:?} (read-only); rebuild it"
    );
    Ok(conn)
}

/// What is to be said of a graph that was built with other rules than those
/// of this program ([`crate::facts::RESOLVER_VERSION`]), or that does not say
/// with which. `None` for one with the same rules.
pub fn other_rules(conn: &Connection) -> Result<Option<String>> {
    let mut st = conn.prepare("SELECT value FROM meta WHERE key = 'bf_resolver_version'")?;
    let of = st.query_map([], |r| r.get::<_, String>(0))?.next();
    let own = crate::facts::RESOLVER_VERSION;
    let of = match of.transpose()? {
        Some(v) if v == own => return Ok(None),
        Some(v) => format!("with version {v} of the rules"),
        None => "without a version of the rules".to_string(),
    };
    Ok(Some(format!(
        "this graph was built {of}, and this program has version {own}; \
         run `lanternfish-deps build` again"
    )))
}

/// [`open_read_only`], for what serves the graph: one that was built with
/// other rules is refused ([`other_rules`]).
pub fn open_current(path: &Path) -> Result<Connection> {
    let conn = open_read_only(path)?;
    if let Some(why) = other_rules(&conn)? {
        anyhow::bail!("{}: {why}", path.display());
    }
    Ok(conn)
}

/// Whether `conn`'s graph carries the per-ref fork-rank inputs (R44;
/// graphs built before them do not, and then a scoped caller gets no fork
/// ranking at all).
pub fn has_fork_refs(conn: &Connection) -> rusqlite::Result<bool> {
    conn.prepare_cached("SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = 'fork_ref'")?
        .exists([])
}

/// Whether `conn`'s graph says which repos have the same clone URL.
pub fn has_same_url(conn: &Connection) -> rusqlite::Result<bool> {
    conn.prepare_cached(
        "SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = 'repo_same_url'",
    )?
    .exists([])
}

/// Whether `conn`'s graph carries the NuGet development-dependency tables
/// (agent-tools §5.2; graphs built before them do not).
pub fn has_nuget_dev(conn: &Connection) -> rusqlite::Result<bool> {
    conn.prepare_cached(
        "SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = 'published_if_not_dev'",
    )?
    .exists([])
}

/// Whether `conn`'s graph carries `published_form` (schema 3 or later).
/// A schema-2 graph reads every publishable row as `unchecked` /
/// `not_computed`.
pub fn has_published_form(conn: &Connection) -> rusqlite::Result<bool> {
    let v: String = conn
        .prepare_cached("SELECT value FROM meta WHERE key = 'schema_version'")?
        .query_row([], |r| r.get(0))?;
    Ok(v != SCHEMA_VERSION_V2)
}
