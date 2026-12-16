//! Scoped search over one generation of a spike index (base plus optional
//! overlay, through `lanternfish_index`'s `Generation` building blocks):
//! the index's own planner and verifier, with the `branch:` and `file:`
//! scopes applied per occurrence **before** anything counts toward k (the
//! spike's `Index::search` filters by repo only, so post-filtering its
//! top-k would be silently short).
//!
//! Groups are (repo, ref, path) occurrences, as in D1. They come out in
//! doc-id order: the spike has no static rank.

use std::collections::BTreeMap;
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use lanternfish_core::{Manifest, Query, QueryClass};
use lanternfish_index::generation::Generation;
use lanternfish_index::search::{LineMatch, Verifier};
use rayon::prelude::*;
use roaring::RoaringBitmap;

use crate::scope::Scope;

/// What to return.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mode {
    /// Matching lines, grouped by file, up to k files.
    Matches,
    /// Matching files only, up to k files.
    Files,
    /// Exhaustive per-repo match and file counts.
    RepoCounts,
}

/// A search request.
#[derive(Debug, Clone)]
pub struct Request {
    /// Pattern text.
    pub pattern: String,
    /// Regex (true) or literal.
    pub regex: bool,
    /// Case sensitivity (ASCII-only folding otherwise, D3).
    pub case_sensitive: bool,
    /// Scope.
    pub scope: Scope,
    /// Mode.
    pub mode: Mode,
    /// Files (groups) to return in `Matches` / `Files` mode.
    pub k: usize,
    /// Lines kept per file in `Matches` mode.
    pub lines_per_file: usize,
    /// Wall-clock budget.
    pub budget: Duration,
}

/// One matching file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileHit {
    /// Repo id.
    pub repo: String,
    /// Full ref name.
    pub ref_name: String,
    /// Path.
    pub path: String,
    /// Matching lines in this file.
    pub match_count: usize,
    /// The first `lines_per_file` matches: (line number, text).
    pub lines: Vec<(u64, String)>,
}

/// Per-repo counts.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RepoCount {
    /// Matching (ref, path) files.
    pub files: usize,
    /// Matching lines.
    pub lines: usize,
}

/// Why a response is partial.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Partial {
    /// More than k files matched.
    KLimit,
    /// The budget ran out.
    Budget,
}

/// A search response.
#[derive(Debug, Clone)]
pub struct Response {
    /// Files (Matches / Files mode).
    pub files: Vec<FileHit>,
    /// Counts by repo (RepoCounts mode).
    pub repo_counts: BTreeMap<String, RepoCount>,
    /// `None` iff complete.
    pub partial: Option<Partial>,
    /// Candidate docs after planning and scoping.
    pub candidates: usize,
    /// Wall-clock time.
    pub elapsed: Duration,
}

/// Verification chunk size (docs per parallel batch).
const CHUNK: usize = 256;

/// Run `req` against generation `g`, whose manifest is `m`.
pub fn run(g: &Generation, m: &Manifest, req: &Request) -> Result<Response> {
    let started = Instant::now();
    let deadline = started + req.budget;
    let query = Query {
        id: "mcp".into(),
        class: QueryClass::C1,
        pattern: req.pattern.clone(),
        is_regex: req.regex,
        case_sensitive: req.case_sensitive,
        filters: Default::default(),
        k: None,
    };
    query.validate().map_err(|e| {
        anyhow::anyhow!(
            "{e} (patterns use Rust regex syntax with Unicode off; no lookaround or \
             backreferences; set literal=true to search for the text as-is)"
        )
    })?;
    let live = g.live_refs();
    // Ref mask over the generation's live refs: repo, branch scope.
    let repos = req.scope.repos(m)?;
    let mut ref_ok = vec![false; live.len()];
    let mut in_scope = RoaringBitmap::new();
    for (i, rm) in live.iter().enumerate() {
        if let Some(r) = repos.iter().find(|r| r.repo_id == rm.repo)
            && req.scope.ref_ok(r, &rm.name)
        {
            ref_ok[i] = true;
            in_scope.insert(u32::try_from(i).context("ref count")?);
        }
    }
    if in_scope.is_empty() {
        anyhow::bail!(
            "unknown_ref: no indexed ref in the scope matches branch:{}; call list_refs(repo) \
             to see each repo's refs",
            req.scope.branch.join(",")
        );
    }
    // Path mask, computed lazily per path id.
    let mut path_ok: Vec<Option<bool>> = vec![None; g.n_paths() as usize];

    let verifier = Verifier::new(&query)?;
    let hir = query.hir()?;
    let planned = g.plan(&hir)?;
    // Exactly the docs with an occurrence on an in-scope ref.
    let allowed = g.docs_of_refs(&in_scope)?;
    let cands: Vec<u32> = match planned.cands {
        None => allowed.iter().collect(),
        Some(mut v) => {
            v.retain(|d| allowed.contains(*d));
            v
        }
    };

    let mut resp = Response {
        files: Vec::new(),
        repo_counts: BTreeMap::new(),
        partial: None,
        candidates: 0,
        elapsed: Duration::ZERO,
    };
    // Keep only docs with at least one in-scope occurrence (cheap; avoids
    // verifying content no in-scope file has).
    let mut scoped: Vec<(u32, Vec<(u32, u32)>)> = Vec::new();
    let mut expander = g.expander()?;
    let mut all = Vec::new();
    for &doc in &cands {
        let mut occs = Vec::new();
        all.clear();
        expander.occurrences(doc, &mut all)?;
        for &(rf, p) in &all {
            if !ref_ok.get(rf as usize).copied().unwrap_or(false) {
                continue;
            }
            let slot = path_ok
                .get_mut(p as usize)
                .context("path id out of range")?;
            let ok = match *slot {
                Some(ok) => ok,
                None => *slot.insert(req.scope.path_ok(g.path(p)?)),
            };
            if ok {
                occs.push((rf, p));
            }
        }
        if !occs.is_empty() {
            scoped.push((doc, occs));
        }
    }
    resp.candidates = scoped.len();

    'outer: for batch in scoped.chunks(CHUNK) {
        if Instant::now() >= deadline {
            resp.partial = Some(Partial::Budget);
            break;
        }
        // Each doc is read (and its checksum checked) once.
        let verified: Vec<Result<(&[u8], Vec<LineMatch>)>> = batch
            .par_iter()
            .map(|(doc, _)| {
                let content = g.content(*doc)?;
                let mut lines = Vec::new();
                verifier.matching_lines(content, &mut lines);
                Ok((content, lines))
            })
            .collect();
        for ((_doc, occs), v) in batch.iter().zip(verified) {
            let (content, lines) = v?;
            if lines.is_empty() {
                continue;
            }
            for &(rf, p) in occs {
                let rm = &live[rf as usize];
                let repo = &rm.repo;
                match req.mode {
                    Mode::RepoCounts => {
                        let c = resp.repo_counts.entry(repo.clone()).or_default();
                        c.files += 1;
                        c.lines += lines.len();
                    }
                    Mode::Matches | Mode::Files => {
                        if resp.files.len() >= req.k {
                            resp.partial = Some(Partial::KLimit);
                            break 'outer;
                        }
                        let keep = if req.mode == Mode::Matches {
                            req.lines_per_file
                        } else {
                            0
                        };
                        resp.files.push(FileHit {
                            repo: repo.clone(),
                            ref_name: rm.name.clone(),
                            path: g.path(p)?.to_owned(),
                            match_count: lines.len(),
                            lines: lines
                                .iter()
                                .take(keep)
                                .map(|(n, r)| {
                                    (
                                        *n,
                                        String::from_utf8_lossy(&content[r.clone()]).into_owned(),
                                    )
                                })
                                .collect(),
                        });
                    }
                }
            }
        }
    }
    resp.elapsed = started.elapsed();
    Ok(resp)
}
