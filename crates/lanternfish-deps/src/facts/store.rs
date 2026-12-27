//! Build-fact tables of the graph store (design §5.1).
//!
//! The tables are additive: the dependency graph's own tables are
//! untouched. A module's value sources and every candidate are stored, not
//! one winner, so the query layer can run [`super::select`] for each
//! principal (design §5.2, §5.3).
//!
//! Differences from the §5.1 sketch, all additive:
//! - `bf_module` holds the per-module digest, reasons and input list (the
//!   sketch put the digest on each fact; it is per module input set).
//! - `bf_source` has one `tie = 0` row per source (the source itself) plus
//!   one row per publisher, and carries `local`, `under_*` and notes.
//! - `bf_candidate` and `bf_hop` have an ordinal `n`: one source can supply
//!   several candidates (per chain path, per declaration), and `needs`.
//! - `bf_fact` carries `combine`, the declaring line and notes.
//!
//! `bf_pin` and `bf_pin_ref` are filled by [`super::pins`]. The lock tables
//! (`bf_lock*`) hold the types of [`super::locks`]: the content of a
//! lockfile once per build ([`LockSink`]), which snapshot has it and where
//! its modules start with that snapshot's other rows.

use std::collections::HashMap;

use anyhow::{Context, Result};
use rusqlite::{Connection, OptionalExtension, params};

use super::locks::{FinishedLocks, LockContent, LockFormat, LockGraph};
use super::{
    Candidate, CheckKind, Cite, Combine, Fact, Hop, ModuleFacts, Publisher, Role, Slot, Source,
    SourceKind, ValueKind,
};
use crate::model::{Ecosystem, Scope, SnapshotId};
use crate::version::Together;

/// The build-fact tables.
pub const BF_SCHEMA: &str = r#"
CREATE TABLE bf_module(
  module_id INTEGER PRIMARY KEY,
  snapshot_id INTEGER NOT NULL,
  manifest_path TEXT NOT NULL,
  input_digest TEXT NOT NULL,       -- BLAKE3 of the resolver version and every input (§5.4)
  reasons TEXT NOT NULL,            -- JSON [reason]: coordinate-independent qualifiers
  inputs TEXT NOT NULL              -- JSON [[repo, ref, path, blob]]
);
CREATE TABLE bf_source(
  module_id INTEGER NOT NULL,
  seq INTEGER NOT NULL,             -- precedence order, 0 first
  tie INTEGER NOT NULL,             -- 0 = the source itself; 1.. = alternative publishers
  kind TEXT NOT NULL,               -- self|lockfile|parent|bom|platform|enforced_platform|catalog
  blocking INTEGER NOT NULL,
  local INTEGER NOT NULL,           -- 1: content always known (same snapshot)
  ga TEXT, version TEXT,
  cite_repo TEXT NOT NULL, cite_ref TEXT NOT NULL,
  cite_path TEXT NOT NULL, cite_line INTEGER, cite_blob TEXT NOT NULL,
  under_seq INTEGER, under_tie INTEGER,
  notes TEXT NOT NULL,              -- JSON [note]
  PRIMARY KEY(module_id, seq, tie)
);
CREATE TABLE bf_fact(
  id INTEGER PRIMARY KEY,
  snapshot_id INTEGER NOT NULL,
  module_id INTEGER NOT NULL,
  dependency_id INTEGER,            -- declaring row when role='direct', when it joins
  ecosystem TEXT NOT NULL, name TEXT NOT NULL,
  scope TEXT NOT NULL, condition TEXT,
  role TEXT NOT NULL,               -- direct|managed|lock_only|constraint
  check_kind TEXT NOT NULL,
  combine TEXT NOT NULL,            -- first|max_lower_bound
  decl_repo TEXT, decl_ref TEXT, decl_path TEXT, decl_line INTEGER, decl_blob TEXT,
  notes TEXT NOT NULL,
  input_digest TEXT NOT NULL
);
CREATE TABLE bf_candidate(
  fact_id INTEGER NOT NULL,
  slot TEXT NOT NULL,               -- build|declared|consumer
  rank INTEGER NOT NULL,            -- = bf_source.seq of the supplying source
  tie INTEGER NOT NULL,             -- = bf_source.tie (alternative publisher)
  n INTEGER NOT NULL,               -- ordinal within the fact
  value TEXT, kind TEXT NOT NULL,   -- exact|range|unresolved
  source TEXT NOT NULL,
  reason TEXT,
  needs TEXT NOT NULL,              -- JSON [[seq, tie]]
  scope TEXT,                       -- the supplying entry's own scope (managed); NULL: the fact's
  unless TEXT,                      -- JSON [[seq, tie]]; NULL: none
  PRIMARY KEY(fact_id, n)
);
CREATE TABLE bf_hop(
  fact_id INTEGER NOT NULL, n INTEGER NOT NULL, seq INTEGER NOT NULL,
  role TEXT NOT NULL,
  repo_id TEXT NOT NULL, ref_name TEXT NOT NULL, path TEXT NOT NULL, line INTEGER,
  blob_oid TEXT NOT NULL, note TEXT,
  PRIMARY KEY(fact_id, n, seq)
);
-- One parsed lockfile content. Holds nothing about who has it: every query
-- starts from the caller's snapshots and comes here through
-- bf_lockfile.lock_id, never from a blob, a name or an id.
CREATE TABLE bf_lock(
  id INTEGER PRIMARY KEY,
  blob_oid TEXT NOT NULL,
  format TEXT NOT NULL,             -- npm|yarn|pnpm|cargo
  format_version TEXT,              -- as stated, at most 64 bytes
  entries_state TEXT NOT NULL,      -- read|partial|not_read
  edges_state TEXT NOT NULL,        -- read|partial|not_read, from the bytes alone
  entries_reason TEXT,              -- each the first that applies (locks::LockReason)
  edges_reason TEXT,
  skipped INTEGER NOT NULL,         -- entries or lines skipped
  dangling INTEGER NOT NULL,        -- stated edges with no target in the file; for yarn
                                    -- classic, not those whose key is missing: only the
                                    -- occurrence can judge them
  UNIQUE(blob_oid, format)
);
-- One installed instance. n: ordinal in file order.
CREATE TABLE bf_lock_entry(
  lock_id INTEGER NOT NULL, n INTEGER NOT NULL,
  name TEXT NOT NULL,               -- normalised coordinate name; pnpm importer: its path
  version TEXT NOT NULL,            -- '' when not stated
  src INTEGER,                      -- NULL registry | 1 local | 2 git | 3 other
  flags INTEGER,                    -- as stated: 1 dev, 2 optional, 4 peer, 8 tool,
                                    -- 16 devOptional, 32 replaced; NULL: nothing stated
  line INTEGER,
  PRIMARY KEY(lock_id, n)
) WITHOUT ROWID;
CREATE TABLE bf_lock_edge(
  lock_id INTEGER NOT NULL, child INTEGER NOT NULL, parent INTEGER NOT NULL,
  kind INTEGER NOT NULL,            -- 0 normal, 1 optional, 2 peer, 3 dev, 4 not stated,
                                    -- 6 optional peer; +8 one_of
  PRIMARY KEY(lock_id, child, parent, kind)
) WITHOUT ROWID;
-- One occurrence: every recognised lockfile in the tree, read or not.
CREATE TABLE bf_lockfile(
  id INTEGER PRIMARY KEY,
  snapshot_id INTEGER NOT NULL, path TEXT NOT NULL,
  format TEXT NOT NULL, blob_oid TEXT NOT NULL,
  lock_id INTEGER,                  -- NULL: not read in THIS snapshot
  entries_state TEXT NOT NULL,      -- each the worse of bf_lock's and this snapshot's;
  edges_state TEXT NOT NULL,        -- not_read when lock_id is NULL
  entries_reason TEXT, edges_reason TEXT,
  UNIQUE(snapshot_id, path)
);
-- The lockfile in force for a module, and whether its starts are known.
-- Come here from the caller's modules (snapshot, module, then module_id).
-- No index leads from a lockfile to its modules, on purpose: that way round
-- scans the whole table, and the time would tell of hidden repositories.
CREATE TABLE bf_lock_module(
  module_id INTEGER PRIMARY KEY, lockfile_id INTEGER NOT NULL,
  roots_state TEXT NOT NULL, reason TEXT
);
CREATE TABLE bf_lock_root(
  module_id INTEGER NOT NULL, entry INTEGER NOT NULL,
  kind INTEGER NOT NULL,            -- 5: the module's own entry; else the edge kind of a
                                    -- direct dependency
  PRIMARY KEY(module_id, entry, kind)
) WITHOUT ROWID;
-- Yarn: entries whose parents may be exchanged, two or more per group.
-- grp: ordinal of the loose name.
CREATE TABLE bf_lock_loose(
  lockfile_id INTEGER NOT NULL, entry INTEGER NOT NULL, grp INTEGER NOT NULL,
  PRIMARY KEY(lockfile_id, entry, grp)
) WITHOUT ROWID;
CREATE TABLE bf_together(
  module_id INTEGER NOT NULL,
  name TEXT NOT NULL,               -- a Maven coordinate the module depends on
  ways TEXT NOT NULL,               -- JSON [Together]: all that a Gradle module says of it
  PRIMARY KEY(module_id, name)
) WITHOUT ROWID;
CREATE TABLE bf_pin(
  dependency_id INTEGER PRIMARY KEY,
  target_repo_id TEXT, commit_id TEXT NOT NULL,
  state TEXT NOT NULL
);
CREATE TABLE bf_pin_ref(
  target_repo_id TEXT NOT NULL, commit_id TEXT NOT NULL, ref_name TEXT NOT NULL,
  relation TEXT NOT NULL, version_key TEXT, distance INTEGER,
  PRIMARY KEY(target_repo_id, commit_id, ref_name, relation)
);
CREATE INDEX bf_fact_coord ON bf_fact(ecosystem, name);
CREATE INDEX bf_fact_snapshot ON bf_fact(snapshot_id);
CREATE INDEX bf_fact_module ON bf_fact(module_id);
CREATE INDEX bf_fact_dependency ON bf_fact(dependency_id);
CREATE INDEX bf_lock_entry_name ON bf_lock_entry(lock_id, name);
CREATE INDEX bf_lock_loose_grp ON bf_lock_loose(lockfile_id, grp);
CREATE INDEX bf_hop_repo ON bf_hop(repo_id, ref_name);
"#;

/// `input_digest` (design §5.4): BLAKE3 over the resolver version and the
/// sorted input list.
pub fn input_digest(m: &ModuleFacts) -> String {
    blake3::hash(m.input_key().as_bytes()).to_hex().to_string()
}

fn json<T: serde::Serialize>(v: &T) -> Result<String> {
    serde_json::to_string(v).context("serialize")
}

fn kebab<T: serde::Serialize>(v: &T) -> String {
    crate::store::kebab(v)
}

fn combine_name(c: Combine) -> &'static str {
    match c {
        Combine::First => "first",
        Combine::MaxLowerBound => "max_lower_bound",
    }
}

/// Write one module's facts. `module_id` / `snapshot_id` are the graph's
/// ids; `dependency_of` maps a direct fact to its declaring dependency row.
pub fn write_module(
    conn: &Connection,
    snapshot_id: i64,
    module_id: i64,
    m: &ModuleFacts,
    dependency_of: &dyn Fn(&Fact) -> Option<i64>,
) -> Result<()> {
    let digest = input_digest(m);
    conn.prepare_cached(
        "INSERT INTO bf_module(module_id, snapshot_id, manifest_path, input_digest, reasons, inputs)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
    )?
    .execute(params![
        module_id,
        snapshot_id,
        m.manifest_path,
        digest,
        json(&m.reasons)?,
        json(&m.inputs)?
    ])?;
    let mut ins_src = conn.prepare_cached(
        "INSERT INTO bf_source(module_id, seq, tie, kind, blocking, local, ga, version,
           cite_repo, cite_ref, cite_path, cite_line, cite_blob, under_seq, under_tie, notes)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16)",
    )?;
    for s in &m.sources {
        ins_src.execute(params![
            module_id,
            s.seq,
            0,
            s.kind.as_str(),
            s.blocking,
            s.local,
            s.ga,
            s.version,
            s.cite.repo_id,
            s.cite.ref_name,
            s.cite.path,
            s.cite.line,
            s.cite.blob_oid,
            s.under.map(|u| u.0),
            s.under.map(|u| u.1),
            json(&s.notes)?
        ])?;
        for (k, p) in s.publishers.iter().enumerate() {
            ins_src.execute(params![
                module_id,
                s.seq,
                k as i64 + 1,
                s.kind.as_str(),
                s.blocking,
                s.local,
                s.ga,
                s.version,
                p.at.repo_id,
                p.at.ref_name,
                p.at.path,
                p.at.line,
                p.at.blob_oid,
                Option::<i64>::None,
                Option::<i64>::None,
                json(&p.notes)?
            ])?;
        }
    }
    let mut ins_fact = conn.prepare_cached(
        "INSERT INTO bf_fact(snapshot_id, module_id, dependency_id, ecosystem, name, scope,
           condition, role, check_kind, combine, decl_repo, decl_ref, decl_path, decl_line,
           decl_blob, notes, input_digest)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17)",
    )?;
    let mut ins_cand = conn.prepare_cached(
        "INSERT INTO bf_candidate(fact_id, slot, rank, tie, n, value, kind, source, reason, needs,
           scope, unless)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12)",
    )?;
    let mut ins_hop = conn.prepare_cached(
        "INSERT INTO bf_hop(fact_id, n, seq, role, repo_id, ref_name, path, line, blob_oid, note)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)",
    )?;
    for f in &m.facts {
        let d = f.declared_at.as_ref();
        ins_fact.execute(params![
            snapshot_id,
            module_id,
            dependency_of(f),
            f.ecosystem.as_str(),
            f.name,
            kebab(&f.scope),
            f.condition,
            f.role.as_str(),
            f.check.as_str(),
            combine_name(f.combine),
            d.map(|c| c.repo_id.as_str()),
            d.map(|c| c.ref_name.as_str()),
            d.map(|c| c.path.as_str()),
            d.and_then(|c| c.line),
            d.map(|c| c.blob_oid.as_str()),
            json(&f.notes)?,
            digest
        ])?;
        let fid = conn.last_insert_rowid();
        for (n, c) in f.candidates.iter().enumerate() {
            ins_cand.execute(params![
                fid,
                c.slot.as_str(),
                c.rank,
                c.tie,
                n as i64,
                c.value,
                c.kind.as_str(),
                c.source,
                c.reason,
                json(&c.needs)?,
                c.scope.as_ref().map(kebab),
                match c.unless.is_empty() {
                    true => None,
                    false => Some(json(&c.unless)?),
                }
            ])?;
            for (k, h) in c.hops.iter().enumerate() {
                ins_hop.execute(params![
                    fid,
                    n as i64,
                    k as i64,
                    h.role,
                    h.at.repo_id,
                    h.at.ref_name,
                    h.at.path,
                    h.at.line,
                    h.at.blob_oid,
                    h.note
                ])?;
            }
        }
    }
    Ok(())
}

fn parse<T: serde::de::DeserializeOwned>(s: &str) -> Result<T> {
    serde_json::from_str(s).with_context(|| format!("bad stored value {s:?}"))
}

/// The stable name back to the enum (stored names are `as_str` / kebab).
fn enum_of<T: serde::de::DeserializeOwned>(name: &str) -> Result<T> {
    serde_json::from_value(serde_json::Value::String(name.to_string()))
        .with_context(|| format!("unknown stored name {name:?}"))
}

fn source_kind(s: &str) -> Result<SourceKind> {
    Ok(match s {
        "self" => SourceKind::SelfModule,
        "lockfile" => SourceKind::Lockfile,
        "parent" => SourceKind::Parent,
        "bom" => SourceKind::Bom,
        "platform" => SourceKind::Platform,
        "enforced_platform" => SourceKind::EnforcedPlatform,
        "catalog" => SourceKind::Catalog,
        o => anyhow::bail!("unknown source kind {o:?}"),
    })
}

/// Read one module's facts back. `None` when the module has none (or the
/// graph predates build facts: the caller reports `not_computed`).
pub fn read_module(
    conn: &Connection,
    module_id: i64,
    snapshot: &SnapshotId,
) -> Result<Option<ModuleFacts>> {
    let head: Option<(String, String, String)> = conn
        .query_row(
            "SELECT manifest_path, reasons, inputs FROM bf_module WHERE module_id = ?1",
            params![module_id],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .optional()?;
    let Some((manifest_path, reasons, inputs)) = head else {
        return Ok(None);
    };
    let sources = read_sources(conn, module_id)?;
    let ids: Vec<i64> = conn
        .prepare_cached("SELECT id FROM bf_fact WHERE module_id = ?1 ORDER BY id")?
        .query_map(params![module_id], |r| r.get(0))?
        .collect::<rusqlite::Result<_>>()?;
    let mut facts: Vec<Fact> = Vec::with_capacity(ids.len());
    for id in ids {
        if let Some(f) = read_fact(conn, id)? {
            facts.push(f);
        }
    }
    Ok(Some(ModuleFacts {
        snapshot: snapshot.clone(),
        manifest_path,
        sources,
        facts,
        reasons: parse(&reasons)?,
        inputs: parse(&inputs)?,
    }))
}

/// The coordinate-independent reasons of one module (`bf_module.reasons`);
/// empty when the module has no facts.
pub fn read_reasons(conn: &Connection, module_id: i64) -> Result<Vec<String>> {
    let r: Option<String> = conn
        .prepare_cached("SELECT reasons FROM bf_module WHERE module_id = ?1")?
        .query_row(params![module_id], |r| r.get(0))
        .optional()?;
    match r {
        Some(s) => parse(&s),
        None => Ok(Vec::new()),
    }
}

/// One module's value sources, in precedence order, each with its
/// publishers.
pub fn read_sources(conn: &Connection, module_id: i64) -> Result<Vec<Source>> {
    let mut sources: Vec<Source> = Vec::new();
    let mut q = conn.prepare_cached(
        "SELECT seq, tie, kind, blocking, local, ga, version, cite_repo, cite_ref, cite_path,
                cite_line, cite_blob, under_seq, under_tie, notes
           FROM bf_source WHERE module_id = ?1 ORDER BY seq, tie",
    )?;
    let rows = q.query_map(params![module_id], |r| {
        Ok((
            r.get::<_, u32>(0)?,
            r.get::<_, u32>(1)?,
            r.get::<_, String>(2)?,
            r.get::<_, bool>(3)?,
            r.get::<_, bool>(4)?,
            r.get::<_, Option<String>>(5)?,
            r.get::<_, Option<String>>(6)?,
            Cite {
                repo_id: r.get(7)?,
                ref_name: r.get(8)?,
                path: r.get(9)?,
                line: r.get(10)?,
                blob_oid: r.get(11)?,
            },
            r.get::<_, Option<u32>>(12)?,
            r.get::<_, Option<u32>>(13)?,
            r.get::<_, String>(14)?,
        ))
    })?;
    for row in rows {
        let (seq, tie, kind, blocking, local, ga, version, cite, us, ut, notes) = row?;
        if tie == 0 {
            sources.push(Source {
                seq,
                kind: source_kind(&kind)?,
                blocking,
                local,
                ga,
                version,
                cite,
                publishers: Vec::new(),
                under: us.zip(ut),
                notes: parse(&notes)?,
            });
        } else if let Some(s) = sources.last_mut().filter(|s| s.seq == seq) {
            s.publishers.push(Publisher {
                repo_id: cite.repo_id.clone(),
                ref_name: cite.ref_name.clone(),
                at: cite,
                notes: parse(&notes)?,
            });
        }
    }
    Ok(sources)
}

/// One fact with every candidate and hop. `None` for an unknown id.
pub fn read_fact(conn: &Connection, fact_id: i64) -> Result<Option<Fact>> {
    type Head = (
        String,
        String,
        String,
        Option<String>,
        String,
        String,
        String,
        Option<String>,
        Option<String>,
        Option<String>,
        Option<u32>,
        Option<String>,
        String,
    );
    let head: Option<Head> = conn
        .prepare_cached(
            "SELECT ecosystem, name, scope, condition, role, check_kind, combine,
                    decl_repo, decl_ref, decl_path, decl_line, decl_blob, notes
               FROM bf_fact WHERE id = ?1",
        )?
        .query_row(params![fact_id], |r| {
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
                r.get(11)?,
                r.get(12)?,
            ))
        })
        .optional()?;
    let Some((eco, name, scope, condition, role, check, combine, dr, dref, dp, dl, db, notes)) =
        head
    else {
        return Ok(None);
    };
    // A graph written before candidates carried a scope and `unless` has no
    // such columns: read NULL (the fact's scope, and none) instead.
    let mut qc = conn
        .prepare_cached(
            "SELECT n, slot, rank, tie, value, kind, source, reason, needs, scope, unless
               FROM bf_candidate WHERE fact_id = ?1 ORDER BY n",
        )
        .or_else(|_| {
            conn.prepare_cached(
                "SELECT n, slot, rank, tie, value, kind, source, reason, needs, NULL, NULL
                   FROM bf_candidate WHERE fact_id = ?1 ORDER BY n",
            )
        })?;
    let mut qh = conn.prepare_cached(
        "SELECT n, role, repo_id, ref_name, path, line, blob_oid, note
           FROM bf_hop WHERE fact_id = ?1 ORDER BY n, seq",
    )?;
    let mut hops_by_n: std::collections::HashMap<i64, Vec<Hop>> = std::collections::HashMap::new();
    for h in qh.query_map(params![fact_id], |r| {
        Ok((
            r.get::<_, i64>(0)?,
            Hop {
                role: r.get(1)?,
                at: Cite {
                    repo_id: r.get(2)?,
                    ref_name: r.get(3)?,
                    path: r.get(4)?,
                    line: r.get(5)?,
                    blob_oid: r.get(6)?,
                },
                note: r.get(7)?,
            },
        ))
    })? {
        let (n, hop) = h?;
        hops_by_n.entry(n).or_default().push(hop);
    }
    let cands: Vec<_> = qc
        .query_map(params![fact_id], |r| {
            Ok((
                r.get::<_, i64>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, u32>(2)?,
                r.get::<_, u32>(3)?,
                r.get::<_, Option<String>>(4)?,
                r.get::<_, String>(5)?,
                r.get::<_, String>(6)?,
                r.get::<_, Option<String>>(7)?,
                r.get::<_, String>(8)?,
                r.get::<_, Option<String>>(9)?,
                r.get::<_, Option<String>>(10)?,
            ))
        })?
        .collect::<rusqlite::Result<_>>()?;
    let mut candidates = Vec::with_capacity(cands.len());
    for (n, slot, rank, tie, value, kind, source, reason, needs, cscope, unless) in cands {
        candidates.push(Candidate {
            slot: enum_of::<Slot>(&slot)?,
            rank,
            tie,
            value,
            kind: enum_of::<ValueKind>(&kind)?,
            source,
            reason,
            hops: hops_by_n.remove(&n).unwrap_or_default(),
            needs: parse(&needs)?,
            unless: unless
                .as_deref()
                .map(parse)
                .transpose()?
                .unwrap_or_default(),
            scope: cscope.as_deref().map(enum_of::<Scope>).transpose()?,
        });
    }
    let declared_at = match (dr, dref, dp, db) {
        (Some(repo_id), Some(ref_name), Some(path), Some(blob_oid)) => Some(Cite {
            repo_id,
            ref_name,
            path,
            line: dl,
            blob_oid,
        }),
        _ => None,
    };
    Ok(Some(Fact {
        ecosystem: eco
            .parse::<Ecosystem>()
            .map_err(|e| anyhow::anyhow!("{e}"))?,
        name,
        scope: enum_of::<Scope>(&scope)?,
        condition,
        role: enum_of::<Role>(&role)?,
        check: enum_of::<CheckKind>(&check)?,
        combine: enum_of::<Combine>(&combine)?,
        declared_at,
        candidates,
        notes: parse(&notes)?,
    }))
}

/// The build facts of the dependency rows `first` to `last`, for their build
/// values, each with its scope: only the candidates of that slot, without hops, and no check
/// or role ([`CheckKind::NoLock`], [`Role::Direct`]). One look into the store
/// for all of them, since a file can have thousands of rows for one package.
pub(super) fn read_values(
    conn: &Connection,
    (first, last): (i64, i64),
) -> Result<Vec<(String, Fact)>> {
    let mut st = conn.prepare_cached(
        "SELECT f.id, f.ecosystem, f.name, f.scope, f.condition, f.combine,
                f.notes, f.decl_repo, f.decl_ref, f.decl_path, f.decl_line, f.decl_blob,
                c.rank, c.tie, c.value, c.kind, c.source, c.reason, c.needs, c.unless
           FROM bf_fact f JOIN bf_candidate c ON c.fact_id = f.id
          WHERE f.dependency_id BETWEEN ?1 AND ?2 AND c.slot = 'build'
          ORDER BY f.dependency_id, f.id, c.n",
    )?;
    let mut rows = st.query(params![first, last])?;
    let mut out: Vec<(i64, String, Fact)> = Vec::new();
    while let Some(r) = rows.next()? {
        let id: i64 = r.get(0)?;
        let text = |i: usize| r.get::<_, String>(i);
        if out.last().is_none_or(|(last, ..)| *last != id) {
            let declared_at = match r.get::<_, Option<String>>(7)? {
                Some(repo_id) => Some(Cite {
                    repo_id,
                    ref_name: text(8)?,
                    path: text(9)?,
                    line: r.get(10)?,
                    blob_oid: text(11)?,
                }),
                None => None,
            };
            let fact = Fact {
                ecosystem: text(1)?
                    .parse::<Ecosystem>()
                    .map_err(|e| anyhow::anyhow!("{e}"))?,
                name: text(2)?,
                scope: Scope::Compile,
                condition: r.get(4)?,
                role: Role::Direct,
                check: CheckKind::NoLock,
                combine: enum_of::<Combine>(&text(5)?)?,
                declared_at,
                candidates: Vec::new(),
                notes: parse(&text(6)?)?,
            };
            out.push((id, text(3)?, fact));
        }
        if let Some((.., fact)) = out.last_mut() {
            fact.candidates.push(Candidate {
                slot: Slot::Build,
                rank: r.get(12)?,
                tie: r.get(13)?,
                value: r.get(14)?,
                kind: enum_of::<ValueKind>(&text(15)?)?,
                source: text(16)?,
                reason: r.get(17)?,
                hops: Vec::new(),
                needs: parse(&text(18)?)?,
                unless: match r.get::<_, Option<String>>(19)? {
                    Some(unless) => parse(&unless)?,
                    None => Vec::new(),
                },
                scope: None,
            });
        }
    }
    Ok(out.into_iter().map(|(_, s, f)| (s, f)).collect())
}

/// The lockfile contents a build has stored so far, by blob and format.
#[derive(Debug, Default)]
pub struct LockStore {
    known: HashMap<(String, LockFormat), StoredLock>,
}

/// One stored content: see [`LockContent::Stored`].
#[derive(Debug, Clone, Copy)]
struct StoredLock {
    lock_id: i64,
    edges: u64,
    digest: [u8; 32],
}

/// Takes the graphs of a build and stores each content once, so that none
/// has to stay in memory: a corpus and an [`crate::ExtractCache`] then hold
/// only ids. Made by [`crate::store::GraphWriter::locks`].
#[derive(Debug)]
pub struct LockSink<'a> {
    conn: &'a Connection,
    store: &'a mut LockStore,
}

fn count(n: u64) -> i64 {
    i64::try_from(n).unwrap_or(i64::MAX)
}

impl<'a> LockSink<'a> {
    pub(crate) fn new(conn: &'a Connection, store: &'a mut LockStore) -> Self {
        LockSink { conn, store }
    }

    /// Store a graph, unless this build has already stored the blob's.
    ///
    /// The bytes alone decide a graph. If two graphs of one blob differ, a
    /// reader took something from elsewhere, and whichever came first would
    /// speak for the other's repository: that is an error, never a choice.
    pub fn store(&mut self, blob_oid: &str, g: &LockGraph) -> Result<LockContent> {
        let digest = g.digest();
        let key = (blob_oid.to_string(), g.format);
        let stored = match self.store.known.get(&key) {
            Some(s) => {
                anyhow::ensure!(
                    s.digest == digest,
                    "two readings of lockfile blob {blob_oid} differ"
                );
                *s
            }
            None => {
                let s = StoredLock {
                    lock_id: insert_graph(self.conn, blob_oid, g)?,
                    edges: g.edges.len() as u64,
                    digest,
                };
                self.store.known.insert(key, s);
                s
            }
        };
        Ok(LockContent::Stored {
            lock_id: stored.lock_id,
            edges: stored.edges,
            digest: stored.digest,
        })
    }
}

fn insert_graph(conn: &Connection, blob_oid: &str, g: &LockGraph) -> Result<i64> {
    let st = g.status();
    conn.prepare_cached(
        "INSERT INTO bf_lock(blob_oid, format, format_version, entries_state, edges_state,
           entries_reason, edges_reason, skipped, dangling)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
    )?
    .execute(params![
        blob_oid,
        g.format.as_str(),
        g.format_version,
        st.entries_state().as_str(),
        st.edges_state().as_str(),
        st.entries_reason().map(|r| r.as_str()),
        st.edges_reason().map(|r| r.as_str()),
        count(g.skipped),
        count(g.dangling)
    ])?;
    let id = conn.last_insert_rowid();
    let mut entry = conn.prepare_cached(
        "INSERT INTO bf_lock_entry(lock_id, n, name, version, src, flags, line)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
    )?;
    for (n, e) in g.entries.iter().enumerate() {
        entry.execute(params![
            id,
            n as i64,
            e.name,
            e.version,
            e.source.code(),
            e.flags,
            e.line
        ])?;
    }
    let mut edge = conn.prepare_cached(
        "INSERT INTO bf_lock_edge(lock_id, child, parent, kind) VALUES (?1, ?2, ?3, ?4)",
    )?;
    for e in &g.edges {
        edge.execute(params![id, e.child, e.parent, e.kind_code()])?;
    }
    Ok(id)
}

/// Write the lockfiles of one snapshot. `module_ids` are the graph's ids of
/// the snapshot's modules, by position.
pub fn write_locks(
    sink: &mut LockSink<'_>,
    snapshot_id: i64,
    module_ids: &[i64],
    locks: &FinishedLocks,
) -> Result<()> {
    let conn = sink.conn;
    for l in locks.as_slice() {
        let content = match &l.content {
            LockContent::Graph(g) => sink.store(&l.blob_oid, g)?,
            other => other.clone(),
        };
        let lock_id = match content {
            LockContent::Stored { lock_id, .. } => {
                // The id was given out during extraction. In another
                // database it would name another repository's lockfile.
                let ours = conn
                    .prepare_cached(
                        "SELECT 1 FROM bf_lock WHERE id = ?1 AND blob_oid = ?2 AND format = ?3",
                    )?
                    .exists(params![lock_id, l.blob_oid, l.format.as_str()])?;
                anyhow::ensure!(ours, "a lockfile's content is not in this database");
                Some(lock_id)
            }
            LockContent::Graph(_) | LockContent::NotRead => None,
        };
        conn.prepare_cached(
            "INSERT INTO bf_lockfile(snapshot_id, path, format, blob_oid, lock_id, entries_state,
               edges_state, entries_reason, edges_reason)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
        )?
        .execute(params![
            snapshot_id,
            l.path,
            l.format.as_str(),
            l.blob_oid,
            lock_id,
            l.status.entries_state().as_str(),
            l.status.edges_state().as_str(),
            l.status.entries_reason().map(|r| r.as_str()),
            l.status.edges_reason().map(|r| r.as_str())
        ])?;
        let lockfile_id = conn.last_insert_rowid();
        let mut loose = conn.prepare_cached(
            "INSERT INTO bf_lock_loose(lockfile_id, entry, grp) VALUES (?1, ?2, ?3)",
        )?;
        for r in &l.loose {
            loose.execute(params![lockfile_id, r.entry, r.group])?;
        }
        let mut module = conn.prepare_cached(
            "INSERT INTO bf_lock_module(module_id, lockfile_id, roots_state, reason)
             VALUES (?1, ?2, ?3, ?4)",
        )?;
        let mut root = conn.prepare_cached(
            "INSERT INTO bf_lock_root(module_id, entry, kind) VALUES (?1, ?2, ?3)",
        )?;
        for m in &l.modules {
            // A module without a row counts as one whose lockfile is not
            // read, so leaving one out hides nothing.
            let Some(&mid) = module_ids.get(m.module.0 as usize) else {
                continue;
            };
            module.execute(params![
                mid,
                lockfile_id,
                m.state.state().as_str(),
                m.state.reason().map(|r| r.as_str())
            ])?;
            for s in &m.starts {
                root.execute(params![mid, s.entry, s.kind.code()])?;
            }
        }
    }
    Ok(())
}

/// Delete the contents that no snapshot reads: extraction stores a graph
/// before the snapshot's edge budget decides whether it is kept.
pub fn drop_unused_locks(conn: &Connection) -> Result<()> {
    for (table, id) in [
        ("bf_lock_edge", "lock_id"),
        ("bf_lock_entry", "lock_id"),
        ("bf_lock", "id"),
    ] {
        conn.execute(
            &format!(
                "DELETE FROM {table} WHERE {id} IN (
                   SELECT id FROM bf_lock WHERE id NOT IN (
                     SELECT lock_id FROM bf_lockfile WHERE lock_id IS NOT NULL))"
            ),
            [],
        )?;
    }
    Ok(())
}

/// Counts of the build-fact pass, for the build report.
#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize)]
pub struct BfStats {
    /// Modules with facts written.
    pub modules: u64,
    /// Facts written.
    pub facts: u64,
    /// Modules the resolver produced that match no graph module (skipped).
    pub unmatched: u64,
}

/// Declaring dependency rows by `(module, path, name, line)`: a module can
/// span several files (a directory of requirements files), so the line
/// alone does not name the row.
pub type DepIds = std::collections::HashMap<(i64, String, String, Option<u32>), i64>;

/// What modules say of a package all in all, where the rows do not.
fn write_together(
    conn: &Connection,
    together: &[(crate::model::ModuleIdx, String, Vec<Together>)],
    ids: &[i64],
) -> Result<()> {
    let mut insert = conn.prepare_cached(
        "INSERT OR REPLACE INTO bf_together(module_id, name, ways) VALUES (?1, ?2, ?3)",
    )?;
    for (module, name, ways) in together {
        if let Some(id) = ids.get(module.0 as usize) {
            insert.execute(params![id, name, serde_json::to_string(ways)?])?;
        }
    }
    Ok(())
}

/// What the module of an edge says of the package all in all. `None`: each
/// row stands for itself.
pub(crate) fn read_together(
    conn: &Connection,
    module: i64,
    name: &str,
) -> Result<Option<Vec<Together>>> {
    let ways: Option<String> = conn
        .prepare_cached("SELECT ways FROM bf_together WHERE module_id = ?1 AND name = ?2")?
        .query_row(params![module, name], |r| r.get(0))
        .optional()?;
    ways.map(|w| Ok(serde_json::from_str(&w)?)).transpose()
}

/// The dependency row of `f`: that of a direct declaration, or of a
/// requirement that is not one and whose fact says something else than the
/// row, because it is replaced. Any other pin speaks for itself.
fn row_of(dep_ids: &DepIds, module: i64, f: &Fact) -> Option<i64> {
    let at = match f.role {
        Role::Direct => f.declared_at.as_ref(),
        Role::LockOnly => {
            let mut all = f.candidates.iter();
            let declared = all.find(|c| c.slot == Slot::Declared)?;
            declared.hops.first().map(|h| &h.at)
        }
        _ => None,
    }?;
    at.line?;
    let key = (module, at.path.clone(), f.name.clone(), at.line);
    dep_ids.get(&key).copied()
}

/// Resolve and write the build facts of a whole corpus (design §7 phase
/// 2), joining each module to the graph's module row by manifest path and
/// each direct fact to its dependency row by `(module, name, line)`.
pub fn write_corpus(
    conn: &Connection,
    corpus: &crate::Corpus,
    snap_ids: &[i64],
    module_ids: &[Vec<i64>],
    dep_ids: &DepIds,
) -> Result<BfStats> {
    let inputs: Vec<super::FactsInput> = corpus
        .snapshots
        .iter()
        .map(|s| {
            let mut f = s.facts.clone();
            f.rebind(&s.snapshot);
            f
        })
        .collect();
    let all = super::resolve_corpus(&inputs, &crate::parser::Limits::DEFAULT);
    let mut stats = BfStats::default();
    // Lockfile ecosystems (design §2.3-§2.7): per snapshot, joined to the
    // graph's module rows by position.
    for (si, s) in corpus.snapshots.iter().enumerate() {
        let (Some(&sid), Some(ids)) = (snap_ids.get(si), module_ids.get(si)) else {
            continue;
        };
        write_together(conn, &s.output.together, ids)?;
        for (mi, mf) in super::eco::resolve_snapshot(&s.facts.eco, &s.output, &s.snapshot) {
            let Some(&mid) = ids.get(mi) else {
                stats.unmatched += 1;
                continue;
            };
            let dep = |f: &Fact| row_of(dep_ids, mid, f);
            write_module(conn, sid, mid, &mf, &dep)?;
            stats.modules += 1;
            stats.facts += mf.facts.len() as u64;
        }
    }
    for (si, mods) in all.iter().enumerate() {
        let (Some(s), Some(&sid), Some(ids)) = (
            corpus.snapshots.get(si),
            snap_ids.get(si),
            module_ids.get(si),
        ) else {
            continue;
        };
        for mf in mods {
            let mid = s
                .output
                .modules
                .iter()
                .position(|m| {
                    m.ecosystem == Ecosystem::Maven && m.manifest_path == mf.manifest_path
                })
                .and_then(|i| ids.get(i).copied());
            let Some(mid) = mid else {
                stats.unmatched += 1;
                continue;
            };
            let dep = |f: &Fact| row_of(dep_ids, mid, f);
            write_module(conn, sid, mid, mf, &dep)?;
            stats.modules += 1;
            stats.facts += mf.facts.len() as u64;
        }
    }
    Ok(stats)
}

/// Whether the graph was built by this version of the parsers and resolvers.
/// An older one lacks notes on files that were not read, so its answers can
/// look whole when they are not.
pub fn is_current(conn: &Connection) -> bool {
    build_facts_missing(conn).is_none()
}

/// Why a graph without `meta.bf_resolver_version` has no build facts.
pub const NO_BUILD_FACTS: &str =
    "the graph was built without build facts: build it again with lanternfish-deps build";

/// Why the build facts of another version are not used.
pub const OTHER_BUILD_FACTS: &str = "the graph's build facts are of another version of \
     lanternfish-deps, whose rules differ: build it again with lanternfish-deps build";

/// Why a graph has no build facts to answer from, or `None` when it has them:
/// `meta.bf_resolver_version` is the version whose rules this program
/// applies. What other rules gave is not mixed with its answers. This depends
/// on the graph alone, never on who asks. Every build-fact field is then
/// `not_computed`.
pub fn build_facts_missing(conn: &Connection) -> Option<&'static str> {
    // Asked once for each row: the statement is kept.
    let version = conn
        .prepare_cached("SELECT value FROM meta WHERE key = 'bf_resolver_version'")
        .and_then(|mut s| s.query_row([], |r| r.get::<_, String>(0)));
    match version {
        Ok(v) if v == super::RESOLVER_VERSION => None,
        Err(rusqlite::Error::QueryReturnedNoRows) => Some(NO_BUILD_FACTS),
        _ => Some(OTHER_BUILD_FACTS),
    }
}

/// Whether a graph has build facts of this version ([`build_facts_missing`]).
pub fn has_build_facts(conn: &Connection) -> bool {
    build_facts_missing(conn).is_none()
}

/// Whether a graph has the tables of build facts, of any version. Facts of
/// another version still show that a lockfile is there which was not read.
/// They prove nothing whole, and no value is taken from them.
pub fn has_fact_tables(conn: &Connection) -> bool {
    build_facts_missing(conn) != Some(NO_BUILD_FACTS)
}

/// Whether a graph carries usable lock tables: `meta.bf_lock_version` has
/// the value this version writes. Older graphs have empty tables with two
/// of the same names, so neither a table nor an empty answer from one
/// proves anything. When this is false, no lock table may be read and the
/// lock data is `not_computed`.
pub fn has_lock_facts(conn: &Connection) -> bool {
    conn.query_row(
        "SELECT value FROM meta WHERE key = 'bf_lock_version'",
        [],
        |r| r.get::<_, String>(0),
    )
    .is_ok_and(|v| v == super::locks::LOCK_VERSION)
}
