//! Oracle cross-check of the zero-hit class (C8).
//!
//! The generator keeps a C8 candidate only if its own brute-force
//! measurement (`corpus::measure`) finds no hit. That measurement shares the
//! `regex` crate with the engine, so before a set is accepted every C8 query
//! is re-run through both oracles of the `lanternfish-oracle` crate: ripgrep and
//! the independent GNU `grep -P`. Any hit, or any incomplete answer, is a
//! hard error: it means the generator's measurement and the oracles disagree,
//! and silently dropping the query would hide that.

use std::path::Path;

use anyhow::{Context, Result, bail};
use lanternfish_core::{Engine, Manifest, Query, QueryClass, SearchOpts};
use lanternfish_oracle::{GrepOracle, RgOracle};

use crate::Generated;

/// Outcome of a successful zero-hit check.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ZeroHitCheck {
    /// C8 queries checked (dev plus held-out).
    pub checked: usize,
    /// True if the rg oracle index had to be built (false: reopened).
    pub indexed: bool,
    /// Why an existing index was not reopened (it was cleared and rebuilt):
    /// stale, built under other rules, or a store file failed its digest.
    pub rebuilt_because: Option<String>,
}

/// Every C8 query in `g` (dev, then held-out).
pub fn zero_hit_queries(g: &Generated) -> Vec<&Query> {
    [&g.dev, &g.heldout]
        .into_iter()
        .filter_map(|m| m.get(&QueryClass::C8))
        .flatten()
        .collect()
}

/// Check that every C8 query in `g` has zero hits under both oracles.
///
/// `index_dir` is the rg oracle's index directory for `manifest` (the CLI
/// passes `DataLayout::index_dir("rg", tier)`, which the harness shares). An
/// existing index there is reopened, which re-checks it against `manifest`
/// and its provenance and re-hashes every store blob; one that does not
/// reopen is cleared and rebuilt from git (the reason is reported), and a
/// missing one is built. The grep oracle reuses the same materialized
/// blobs, so content is copied at most once.
pub fn verify_zero_hit(
    manifest: &Manifest,
    g: &Generated,
    index_dir: &Path,
) -> Result<ZeroHitCheck> {
    let queries = zero_hit_queries(g);
    if queries.is_empty() {
        return Ok(ZeroHitCheck {
            checked: 0,
            indexed: false,
            rebuilt_because: None,
        });
    }
    let mut rg = RgOracle::legacy_d2();
    let mut rebuilt_because = None;
    let indexed = match rg.open(manifest, index_dir) {
        Ok(()) => false,
        Err(e) => {
            if index_dir.exists() {
                rebuilt_because = Some(format!("{e:#}"));
                std::fs::remove_dir_all(index_dir)
                    .with_context(|| format!("clearing {}", index_dir.display()))?;
            }
            std::fs::create_dir_all(index_dir)
                .with_context(|| format!("creating {}", index_dir.display()))?;
            rg.index(manifest, index_dir)
                .with_context(|| format!("building the rg oracle index {}", index_dir.display()))?;
            true
        }
    };
    let loaded = rg
        .inner()
        .loaded()
        .context("rg oracle has no loaded index")?
        .clone();
    let grep = GrepOracle::with_loaded(loaded, rg.inner().rules().clone());
    let oracles: [&dyn Engine; 2] = [&rg, &grep];
    let mut bad = Vec::new();
    for q in &queries {
        for o in oracles {
            let r = o
                .search(q, &SearchOpts::exhaustive())
                .with_context(|| format!("oracle {} failed on C8 query {}", o.name(), q.id))?;
            if !r.complete {
                bad.push(format!(
                    "{} ({:?}): oracle {} answer incomplete ({:?})",
                    q.id,
                    q.pattern,
                    o.name(),
                    r.truncation_reason
                ));
            } else if !r.hits.is_empty() {
                bad.push(format!(
                    "{} ({:?}): oracle {} found {} hit(s)",
                    q.id,
                    q.pattern,
                    o.name(),
                    r.hits.len()
                ));
            }
        }
    }
    if !bad.is_empty() {
        bail!(
            "{} C8 zero-hit check failure(s); the generator's measurement disagrees with the \
             oracles:\n  {}",
            bad.len(),
            bad.join("\n  ")
        );
    }
    Ok(ZeroHitCheck {
        checked: queries.len(),
        indexed,
        rebuilt_because,
    })
}
