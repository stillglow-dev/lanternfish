//! A brute-force self-check: scan every unique `Index` blob of a manifest
//! with `regex::bytes` and expand through the occurrences, then diff against
//! the index. This shares the `regex` crate with the verifier, so it checks
//! the index plumbing (grams, planner, postings, expansion), not regex
//! semantics; the oracle lane's independent oracle covers those.

use std::collections::HashMap;

use anyhow::{Context, Result};
use lanternfish_core::{
    BlobKey, Hit, HitSet, Manifest, Query, SkipRules, split_lines, walk_manifest,
};
use regex::bytes::Regex;

/// Exhaustive truth for each query (same order), by brute force.
pub fn brute_force(
    manifest: &Manifest,
    rules: &SkipRules,
    queries: &[Query],
) -> Result<Vec<HitSet>> {
    let regexes = queries
        .iter()
        .map(|q| {
            q.validate()?;
            Regex::new(&q.effective_regex()).with_context(|| format!("query {}", q.id))
        })
        .collect::<Result<Vec<_>>>()?;
    // Per blob, per query: matching line numbers (only non-empty stored).
    let mut per_blob: HashMap<BlobKey, Vec<(usize, Vec<u64>)>> = HashMap::new();
    let mut occs = Vec::new();
    walk_manifest(manifest, rules, |item| {
        if let Some(content) = item.content {
            let mut found = Vec::new();
            for (qi, re) in regexes.iter().enumerate() {
                let lines: Vec<u64> = split_lines(content)
                    .filter(|(_, l)| re.is_match(l))
                    .map(|(n, _)| n)
                    .collect();
                if !lines.is_empty() {
                    found.push((qi, lines));
                }
            }
            per_blob.insert(item.occ.blob.clone(), found);
        }
        if item.verdict.is_indexed() {
            occs.push(item.occ.clone());
        }
        Ok(())
    })?;
    let mut out = vec![HitSet::new(); queries.len()];
    for o in &occs {
        let Some(found) = per_blob.get(&o.blob) else {
            continue;
        };
        for (qi, lines) in found {
            if !queries[*qi].filters.matches_repo(&o.repo_id) {
                continue;
            }
            for &n in lines {
                out[*qi].insert(Hit {
                    repo: o.repo_id.clone(),
                    ref_name: o.ref_name.clone(),
                    path: o.path.clone(),
                    line_number: n,
                    line_text: None,
                });
            }
        }
    }
    Ok(out)
}

/// What [`catalog`] compared.
#[derive(Debug, Clone, Default, PartialEq, serde::Serialize)]
pub struct CatalogCheck {
    /// Indexed occurrences the walk reported.
    pub walk_occurrences: u64,
    /// Occurrences the catalog expansion produced.
    pub expanded_occurrences: u64,
    /// Walk occurrences the expansion is missing (false negatives).
    pub missing: u64,
    /// Expanded occurrences the walk does not have.
    pub extra: u64,
    /// Repos whose doc bitmap differs from the walk's.
    pub repo_bitmap_mismatches: u64,
    /// Up to 20 differing `(repo, ref, path, blob)` occurrences, each
    /// prefixed with `-` (missing) or `+` (extra).
    pub examples: Vec<String>,
    /// Seconds spent expanding every doc (non-gating on the dev box).
    pub expand_secs: f64,
    /// Seconds spent walking the manifest.
    pub walk_secs: f64,
}

impl CatalogCheck {
    /// True when the expansion equals the walk exactly.
    pub fn is_exact(&self) -> bool {
        self.missing == 0 && self.extra == 0 && self.repo_bitmap_mismatches == 0
    }
}

/// Compare the index's catalog expansion of every doc with the indexed
/// occurrences [`walk_manifest`] reports, as multisets of
/// `(doc, ref, path)`, and each repo's doc bitmap with the walk's. This is
/// the oracle's own occurrence set: the rg and grep oracles expand blob
/// hits through exactly this walk.
pub fn catalog(
    manifest: &Manifest,
    rules: &SkipRules,
    index: &crate::Index,
) -> Result<CatalogCheck> {
    let meta = index.meta();
    let ref_idx: HashMap<(&str, &str), u32> = meta
        .refs
        .iter()
        .enumerate()
        .map(|(i, r)| {
            (
                (meta.repos[r.repo as usize].as_str(), r.name.as_str()),
                i as u32,
            )
        })
        .collect();
    let doc_idx: HashMap<&str, u32> = meta
        .blobs
        .iter()
        .enumerate()
        .map(|(i, b)| (b.as_str(), i as u32))
        .collect();
    let mut out = CatalogCheck::default();
    // Occurrences the index cannot even name are missing by definition.
    let mut unnamed: Vec<String> = Vec::new();
    let mut walk: Vec<(u32, u32, u32)> = Vec::new();
    let mut repo_docs: HashMap<u32, roaring::RoaringBitmap> = HashMap::new();
    let t = std::time::Instant::now();
    walk_manifest(manifest, rules, |item| {
        if !item.verdict.is_indexed() {
            return Ok(());
        }
        let o = item.occ;
        out.walk_occurrences += 1;
        let blob = o.blob.to_string();
        let rf = ref_idx.get(&(o.repo_id.as_str(), o.ref_name.as_str()));
        let path = meta.paths.binary_search(&o.path).ok();
        let doc = doc_idx.get(blob.as_str());
        match (rf, path, doc) {
            (Some(&rf), Some(p), Some(&d)) => {
                walk.push((d, rf, p as u32));
                repo_docs
                    .entry(meta.refs[rf as usize].repo)
                    .or_default()
                    .insert(d);
            }
            _ => {
                if unnamed.len() < 20 {
                    unnamed.push(format!("-{} {} {} {blob}", o.repo_id, o.ref_name, o.path));
                }
                out.missing += 1;
            }
        }
        Ok(())
    })?;
    out.walk_secs = t.elapsed().as_secs_f64();
    let t = std::time::Instant::now();
    let mut expander = index.expander()?;
    let mut got: Vec<(u32, u32, u32)> = Vec::with_capacity(walk.len());
    let mut buf = Vec::new();
    for doc in 0..index.n_docs() {
        buf.clear();
        expander.occurrences(doc, &mut buf)?;
        got.extend(buf.iter().map(|&(rf, p)| (doc, rf, p)));
    }
    out.expand_secs = t.elapsed().as_secs_f64();
    out.expanded_occurrences = got.len() as u64;
    walk.sort_unstable();
    got.sort_unstable();
    out.examples = unnamed;
    let name = |sign: char, (d, rf, p): (u32, u32, u32)| {
        let r = &meta.refs[rf as usize];
        format!(
            "{sign}{} {} {} {}",
            meta.repos[r.repo as usize], r.name, meta.paths[p as usize], meta.blobs[d as usize]
        )
    };
    let (mut i, mut j) = (0, 0);
    while i < walk.len() || j < got.len() {
        let ord = match (walk.get(i), got.get(j)) {
            (Some(a), Some(b)) => a.cmp(b),
            (Some(_), None) => std::cmp::Ordering::Less,
            _ => std::cmp::Ordering::Greater,
        };
        match ord {
            std::cmp::Ordering::Equal => {
                i += 1;
                j += 1;
            }
            std::cmp::Ordering::Less => {
                out.missing += 1;
                if out.examples.len() < 20 {
                    out.examples.push(name('-', walk[i]));
                }
                i += 1;
            }
            std::cmp::Ordering::Greater => {
                out.extra += 1;
                if out.examples.len() < 20 {
                    out.examples.push(name('+', got[j]));
                }
                j += 1;
            }
        }
    }
    for repo in 0..meta.repos.len() as u32 {
        let want = repo_docs.remove(&repo).unwrap_or_default();
        if &want != index.repo_docs(repo) {
            out.repo_bitmap_mismatches += 1;
        }
    }
    Ok(out)
}
