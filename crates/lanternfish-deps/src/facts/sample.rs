//! Hand-check sheets for build facts (design build-facts §9b).
//!
//! **Precision sheet.** Per ecosystem label (`maven`, `gradle`, `npm`,
//! `go`, `nuget`, `pypi`, `cargo`), draw `n` facts in a seeded,
//! recorded pseudo-random order, stratified by `(kind, role)` of the
//! all-visible `build` selection (round-robin over the strata), and print
//! each with the text of every cited line, read back from the mirror by the
//! cited blob (hardened reader). A checker reads the lines and confirms or
//! rejects the value; nothing is built or run.
//!
//! **Recall sheet.** Per label, draw `m` modules the same way and print the
//! module's own manifest (the lines that mention a dependency section or a
//! coordinate are not filtered: the whole file up to a cap) next to its
//! direct facts. The recall universe is the module's **own direct
//! declarations** (what its manifest file lists); management inherited
//! from parents / BOMs / platforms is out of the universe (not feasible to
//! enumerate by hand).
//!
//! The order is `(id * 2654435761 + seed) mod 4294967291` over row ids: a
//! fixed function of the graph and the seed, recorded in the sheet.

use std::collections::{BTreeMap, HashMap};
use std::fmt::Write as _;

use anyhow::{Context, Result};
use lanternfish_core::{BlobReader, GitRepo, Manifest};
use rusqlite::{Connection, params};

use super::{Slot, select_all};

/// The ecosystem label of a fact: Maven facts split by build file.
fn label(eco: &str, manifest: &str) -> String {
    if eco == "maven" && (manifest.ends_with(".gradle") || manifest.ends_with(".gradle.kts")) {
        "gradle".into()
    } else {
        eco.into()
    }
}

fn order(id: i64, seed: u64) -> u64 {
    ((id as u64).wrapping_mul(2_654_435_761).wrapping_add(seed)) % 4_294_967_291
}

struct Mirrors<'m> {
    manifest: &'m Manifest,
    readers: HashMap<String, Option<BlobReader>>,
}

impl Mirrors<'_> {
    fn blob(&mut self, repo: &str, oid: &str) -> Option<Vec<u8>> {
        if !self.readers.contains_key(repo) {
            let r = self
                .manifest
                .repos
                .iter()
                .find(|r| r.repo_id == repo)
                .and_then(|r| GitRepo::open(&r.mirror_path).ok())
                .and_then(|g| g.blob_reader().ok());
            self.readers.insert(repo.to_string(), r);
        }
        self.readers
            .get_mut(repo)
            .and_then(|r| r.as_mut())
            .and_then(|r| r.read(oid).ok().flatten())
    }

    fn line(&mut self, repo: &str, oid: &str, line: Option<u32>) -> String {
        let Some(l) = line else {
            return "(no line)".into();
        };
        let Some(b) = self.blob(repo, oid) else {
            return "(blob unreadable)".into();
        };
        let text = String::from_utf8_lossy(&b);
        match text.lines().nth(l.saturating_sub(1) as usize) {
            Some(t) => {
                let t = t.trim();
                let mut end = t.len().min(200);
                while !t.is_char_boundary(end) {
                    end -= 1;
                }
                t[..end].to_string()
            }
            None => "(past end)".into(),
        }
    }
}

type Head = (
    i64,
    i64,
    String,
    String,
    String,
    String,
    String,
    String,
    String,
);

fn heads(conn: &Connection) -> Result<Vec<Head>> {
    Ok(conn
        .prepare(
            "SELECT f.id, f.module_id, s.repo_id, s.ref_name, m.manifest_path, f.ecosystem,
                    f.name, f.scope, f.role
               FROM bf_fact f JOIN snapshot s ON s.id = f.snapshot_id
               JOIN module m ON m.id = f.module_id",
        )?
        .query_map([], |r| {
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
            ))
        })?
        .collect::<rusqlite::Result<_>>()?)
}

/// The precision sheet (Markdown).
pub fn precision_sheet(
    conn: &Connection,
    manifest: &Manifest,
    per_label: usize,
    seed: u64,
) -> Result<String> {
    let mut mirrors = Mirrors {
        manifest,
        readers: HashMap::new(),
    };
    let mut by_label: BTreeMap<String, Vec<Head>> = BTreeMap::new();
    for h in heads(conn)? {
        by_label.entry(label(&h.5, &h.4)).or_default().push(h);
    }
    let mut out = String::new();
    writeln!(
        out,
        "# Build-fact precision sheet\n\nseed {seed}, {per_label} per label, order (id*2654435761+seed) mod 4294967291, stratified round-robin over (kind, role)\n"
    )?;
    for (lab, mut hs) in by_label {
        hs.sort_by_key(|h| (order(h.0, seed), h.0));
        // Stratify by (kind, role) of the all-visible build selection.
        let mut strata: BTreeMap<(String, String), Vec<(Head, super::Selection)>> = BTreeMap::new();
        // Enough candidates per stratum to fill the quota.
        for h in hs.into_iter().take(per_label * 40) {
            let Some(f) = super::store::read_fact(conn, h.0)? else {
                continue;
            };
            let src = super::store::read_sources(conn, h.1)?;
            let Some(sel) = select_all(&src, &f, Slot::Build) else {
                continue;
            };
            strata
                .entry((sel.kind.as_str().to_string(), h.8.clone()))
                .or_default()
                .push((h, sel));
        }
        let mut picked = Vec::new();
        let mut idx = 0;
        while picked.len() < per_label {
            let mut any = false;
            for v in strata.values() {
                if let Some(x) = v.get(idx) {
                    if picked.len() < per_label {
                        picked.push(x.clone());
                    }
                    any = true;
                }
            }
            if !any {
                break;
            }
            idx += 1;
        }
        writeln!(out, "## {lab} ({} sampled)\n", picked.len())?;
        for (i, (h, sel)) in picked.iter().enumerate() {
            let r = h.3.strip_prefix("refs/heads/").unwrap_or(&h.3);
            writeln!(
                out,
                "### {lab}-{i:02} fact {}\n`{}@{r}:{}` `{}:{}` {} {}\n\nbuild: **{}** {} via {}{}\n",
                h.0,
                h.2,
                h.4,
                h.5,
                h.6,
                h.7,
                h.8,
                sel.value.as_deref().unwrap_or("-"),
                sel.kind.as_str(),
                sel.source,
                sel.reason
                    .as_deref()
                    .map(|x| format!(" ({x})"))
                    .unwrap_or_default()
            )?;
            for hop in &sel.hops {
                let text = mirrors.line(&hop.at.repo_id, &hop.at.blob_oid, hop.at.line);
                writeln!(
                    out,
                    "- {} `{}`{}\n  `{}`",
                    hop.role,
                    hop.at.render(),
                    hop.note
                        .as_deref()
                        .map(|n| format!(" ({n})"))
                        .unwrap_or_default(),
                    text
                )?;
            }
            if !sel.notes.is_empty() {
                writeln!(out, "- notes: {}", sel.notes.join("; "))?;
            }
            writeln!(out)?;
        }
    }
    Ok(out)
}

/// The recall sheet (Markdown).
pub fn recall_sheet(
    conn: &Connection,
    manifest: &Manifest,
    per_label: usize,
    seed: u64,
    max_lines: usize,
) -> Result<String> {
    let mut mirrors = Mirrors {
        manifest,
        readers: HashMap::new(),
    };
    // Modules with at least one direct fact, by label.
    let mods: Vec<(i64, String, String, String, String, String)> = conn
        .prepare(
            "SELECT DISTINCT m.id, s.repo_id, s.ref_name, m.manifest_path,
                    COALESCE((SELECT g.decl_blob FROM bf_fact g WHERE g.module_id = m.id
                                AND g.decl_path = m.manifest_path LIMIT 1), m.blob_oid),
                    f.ecosystem
               FROM bf_fact f JOIN module m ON m.id = f.module_id
               JOIN snapshot s ON s.id = m.snapshot_id
              WHERE f.role = 'direct' AND m.role = 'primary'",
        )?
        .query_map([], |r| {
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
    let mut by_label: BTreeMap<String, Vec<_>> = BTreeMap::new();
    for m in mods {
        by_label.entry(label(&m.5, &m.3)).or_default().push(m);
    }
    let mut out = String::new();
    writeln!(
        out,
        "# Build-fact recall sheet\n\nseed {seed}, {per_label} primary modules per label; universe = the module's own direct declarations\n"
    )?;
    for (lab, mut ms) in by_label {
        ms.sort_by_key(|m| (order(m.0, seed), m.0));
        ms.dedup_by_key(|m| m.0);
        writeln!(out, "## {lab}\n")?;
        for (i, m) in ms.iter().take(per_label).enumerate() {
            let r = m.2.strip_prefix("refs/heads/").unwrap_or(&m.2);
            writeln!(
                out,
                "### {lab}-r{i:02} module {} `{}@{r}:{}`\n",
                m.0, m.1, m.3
            )?;
            let facts: Vec<(String, String, Option<u32>, String)> = conn
                .prepare(
                    "SELECT f.name, f.scope, f.decl_line, f.ecosystem FROM bf_fact f
                      WHERE f.module_id = ?1 AND f.role = 'direct' ORDER BY f.decl_line, f.name",
                )?
                .query_map(params![m.0], |r| {
                    Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?))
                })?
                .collect::<rusqlite::Result<_>>()?;
            writeln!(out, "direct facts ({}):", facts.len())?;
            for (name, scope, line, _) in &facts {
                writeln!(
                    out,
                    "- L{} {name} {scope}",
                    line.map_or("?".into(), |l| l.to_string())
                )?;
            }
            let body = mirrors
                .blob(&m.1, &m.4)
                .map(|b| String::from_utf8_lossy(&b).into_owned())
                .context("manifest blob")
                .unwrap_or_else(|_| "(blob unreadable)".into());
            writeln!(out, "\nmanifest:\n```")?;
            for (k, l) in body.lines().take(max_lines).enumerate() {
                writeln!(out, "{:4} {l}", k + 1)?;
            }
            if body.lines().count() > max_lines {
                writeln!(out, "… ({} more lines)", body.lines().count() - max_lines)?;
            }
            writeln!(out, "```\n")?;
        }
    }
    Ok(out)
}
