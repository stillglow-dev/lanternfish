//! The stub engine: replays known truth, optionally with an injected fault.
//!
//! It exists to prove the harness itself (strategy P0.4 exit: "the stub
//! engine plugs in with no harness changes"): a faithful replay must pass
//! every check, and each injected fault must be caught.

use std::collections::BTreeMap;
use std::path::Path;
use std::time::Instant;

use anyhow::Context;
use lanternfish_core::{
    Engine, HitSet, IndexStats, Manifest, Query, SearchOpts, SearchResult, SearchStats,
    TruncationReason,
};

use crate::topk::result_from_exhaustive;

/// A deliberate defect for harness self-tests.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum Fault {
    /// Replay faithfully.
    #[default]
    None,
    /// Drop the last hit of every non-empty answer (a false negative).
    DropOneHit,
    /// Add a hit that is not in the truth (a false positive).
    AddOneHit,
    /// Claim a complete answer even when the k limit truncated it.
    LieAboutCompleteness,
    /// Report every answer as budget-truncated.
    Budget,
    /// Fail every search with an error (an adapter failure).
    Error,
}

/// Replays a fixed `query id -> exhaustive truth` table.
#[derive(Debug, Default)]
pub struct StubEngine {
    truth: BTreeMap<String, HitSet>,
    fault: Fault,
}

impl StubEngine {
    /// A stub that answers from `truth` with the given fault.
    pub fn new(truth: BTreeMap<String, HitSet>, fault: Fault) -> Self {
        StubEngine { truth, fault }
    }

    /// A faithful replay of `fixtures/golden.json` (engine name `stub`).
    pub fn golden() -> anyhow::Result<Self> {
        let truth = lanternfish_core::fixtures::golden()
            .context("loading fixtures/golden.json for the stub engine")?
            .into_iter()
            .map(|c| (c.query.id.clone(), c.expected_set()))
            .collect();
        Ok(Self::new(truth, Fault::None))
    }
}

impl Engine for StubEngine {
    fn name(&self) -> &str {
        "stub"
    }

    fn index(&mut self, manifest: &Manifest, _index_dir: &Path) -> anyhow::Result<IndexStats> {
        Ok(IndexStats {
            repos: manifest.repos.len() as u64,
            refs: manifest.ref_count() as u64,
            ..Default::default()
        })
    }

    fn open(&mut self, _manifest: &Manifest, _index_dir: &Path) -> anyhow::Result<()> {
        Ok(())
    }

    fn search(&self, query: &Query, opts: &SearchOpts) -> anyhow::Result<SearchResult> {
        let started = Instant::now();
        if self.fault == Fault::Error {
            anyhow::bail!("stub engine: injected adapter error");
        }
        let mut hits = self
            .truth
            .get(&query.id)
            .cloned()
            .with_context(|| format!("stub engine has no truth for query {:?}", query.id))?;
        match self.fault {
            Fault::DropOneHit => {
                if let Some(last) = hits.keys().last().cloned() {
                    hits = hits.iter().filter(|h| h.key() != last).collect();
                }
            }
            Fault::AddOneHit => {
                hits.insert(lanternfish_core::Hit {
                    repo: "stub/phantom".into(),
                    ref_name: "refs/heads/main".into(),
                    path: "phantom.txt".into(),
                    line_number: 1,
                    line_text: None,
                });
            }
            Fault::None | Fault::LieAboutCompleteness | Fault::Budget | Fault::Error => {}
        }
        let stats = SearchStats {
            elapsed: started.elapsed(),
            ..Default::default()
        };
        let mut result = result_from_exhaustive(hits, query, opts, stats);
        match self.fault {
            Fault::LieAboutCompleteness => {
                result.complete = true;
                result.truncation_reason = None;
            }
            Fault::Budget => {
                result.complete = false;
                result.truncation_reason = Some(TruncationReason::Budget);
            }
            _ => {}
        }
        Ok(result)
    }
}
