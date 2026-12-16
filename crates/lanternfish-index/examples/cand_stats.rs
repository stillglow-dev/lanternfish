//! P2.1 measurement helper: per-query gram-filter statistics for an index,
//! compared document by document against a reference (trigram) index built
//! from the same manifest.
//!
//! ```text
//! cargo run --release -p lanternfish-index --example cand_stats -- \
//!     <reference index dir> <index dir> <queries.jsonl> > stats.jsonl
//! ```
//!
//! For each query it plans and evaluates exactly as `Index::search` does
//! (index's own scheme, repo filter applied after the gram filter), without
//! verifying the candidates, so memory stays small even for queries with
//! tens of millions of hits. It then runs the verifier on the symmetric
//! difference of the two candidate sets. Because verification and expansion
//! are the same code for both indexes, the exhaustive results are equal if
//! and only if no document in that difference matches; any such document is
//! reported (`fn_docs` = matching docs the index filtered out but the
//! reference kept; `ref_fn_docs` = the reverse).
//!
//! Output: one JSON object per query on stdout.

use std::path::PathBuf;

use anyhow::{Context, Result, ensure};
use lanternfish_core::Query;
use lanternfish_index::reader::Index;
use lanternfish_index::search::{Planned, Verifier};
use roaring::RoaringBitmap;

fn planned(idx: &Index, q: &Query) -> Result<Planned> {
    idx.plan_and_eval(&q.hir()?)
}

/// Candidate docs after the repo filter, as `Index::search` computes them.
fn candidates(idx: &Index, q: &Query) -> Result<(RoaringBitmap, Planned)> {
    let p = planned(idx, q)?;
    let mut set: RoaringBitmap = match &p.cands {
        None => (0..idx.n_docs()).collect(),
        Some(v) => v.iter().copied().collect(),
    };
    if let Some(wanted) = &q.filters.repo {
        let mut allowed = RoaringBitmap::new();
        for r in wanted {
            if let Some(i) = idx.repo_index(r) {
                allowed |= idx.repo_docs(i);
            }
        }
        set &= allowed;
    }
    Ok((set, p))
}

fn main() -> Result<()> {
    let args: Vec<String> = std::env::args().collect();
    ensure!(
        args.len() == 4,
        "usage: cand_stats <reference index dir> <index dir> <queries.jsonl>"
    );
    let reference = Index::open(&PathBuf::from(&args[1]), None).context("opening reference")?;
    let idx = Index::open(&PathBuf::from(&args[2]), None).context("opening index")?;
    ensure!(
        reference.meta().blobs == idx.meta().blobs,
        "the two indexes do not hold the same documents in the same order"
    );
    let queries = lanternfish_core::query::read_queries_jsonl(&args[3])?;
    for q in &queries {
        q.validate()?;
        let (c, p) = candidates(&idx, q)?;
        let (rc, _) = candidates(&reference, q)?;
        let mut bytes = 0u64;
        for d in &c {
            bytes += idx.content(d)?.len() as u64;
        }
        let verifier = Verifier::new(q)?;
        let mut lines = Vec::new();
        let mut matches = |doc: u32| -> Result<bool> {
            lines.clear();
            verifier.matching_lines(reference.content(doc)?, &mut lines);
            Ok(!lines.is_empty())
        };
        let mut fn_docs = Vec::new();
        for d in &(&rc - &c) {
            if matches(d)? {
                fn_docs.push(d);
            }
        }
        let mut ref_fn_docs = Vec::new();
        let only_idx = &c - &rc;
        for d in &only_idx {
            if matches(d)? {
                ref_fn_docs.push(d);
            }
        }
        println!(
            "{}",
            serde_json::json!({
                "id": q.id,
                "class": q.class,
                "scheme": idx.scheme().describe(),
                "candidates": c.len(),
                "ref_candidates": rc.len(),
                "bytes_to_verify": bytes,
                "plan_grams": p.grams,
                "full_scan": p.full_scan,
                "only_in_index": only_idx.len(),
                "only_in_reference": (&rc - &c).len(),
                "fn_docs": fn_docs,
                "ref_fn_docs": ref_fn_docs,
            })
        );
    }
    Ok(())
}
