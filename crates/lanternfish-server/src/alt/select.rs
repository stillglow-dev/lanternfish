//! From everything a backend found to a [`SearchOutcome`] (design §3.1):
//! canonical `(repo, ref, path)` order, `per_repo_limit`, `k`, inexact
//! refs, `complete` and the truncation precedence of
//! [`crate::core::Ctx::run`] (`budget`, then `k_limit`, then `repo_cap`;
//! `render` adds `cap`).
//!
//! `Ctx::run` stays normative: `tests/alt_seam.rs` feeds this function the
//! exhaustive native groups and requires `Ctx::run`'s answer at every k.
//!
//! **`per_repo_limit` with `k`.** `Ctx::run` verifies whole documents
//! (blobs) in the order of their smallest group and stops once k + 1
//! surviving groups precede the next document. A repo counts as capped
//! only if its (N+1)-th group was verified before that stop. With the full
//! match set in hand, this function replays exactly that traversal,
//! grouping occurrences by blob id from the catalog's tree listings (a path
//! the catalog does not hold is its own blob), so `repo_cap` entries and
//! `exact_topk` agree with the native engine.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::sync::Arc;

use crate::alt::{Found, ShortfallKind};
use crate::core::{Ctx, Group, RunOpts, Scope, SearchOutcome, SearchStats};
use crate::error::ToolError;
use crate::meta::{SkipScope, Skipped, Truncation};
use crate::trees::TreeListing;
use crate::visibility::RefHandle;

type Key = (String, String, String);

/// `per_repo_limit` bookkeeping over group positions in canonical order
/// (the same rules as the core's: survivors are the first N groups per
/// repo among those seen).
struct RepoCaps {
    n: usize,
    per_repo: HashMap<usize, BTreeSet<usize>>,
    survivors: BTreeSet<usize>,
}

impl RepoCaps {
    fn new(n: usize) -> Self {
        RepoCaps {
            n,
            per_repo: HashMap::new(),
            survivors: BTreeSet::new(),
        }
    }

    fn add(&mut self, repo: usize, key: usize) {
        let set = self.per_repo.entry(repo).or_default();
        if !set.insert(key) {
            return;
        }
        if set.range(..key).count() < self.n {
            self.survivors.insert(key);
        }
        if let Some(out) = set.iter().nth(self.n) {
            self.survivors.remove(out);
        }
    }

    fn dominated(&self, repo: usize, key: usize) -> bool {
        self.per_repo
            .get(&repo)
            .filter(|s| s.len() > self.n)
            .and_then(|s| s.iter().nth(self.n - 1))
            .is_some_and(|nth| key > *nth)
    }

    fn nth_survivor(&self, i: usize) -> Option<usize> {
        self.survivors.iter().nth(i).copied()
    }
}

/// Apply order, limits and shortfalls (see the module docs). Groups
/// outside `scope` are a backend bug: `internal`.
pub fn select(
    ctx: &Ctx,
    found: Found,
    scope: &Scope,
    opts: &RunOpts,
) -> Result<SearchOutcome, ToolError> {
    let in_scope: BTreeSet<RefHandle> = scope.refs().iter().copied().collect();
    let mut out = SearchOutcome {
        tally: Vec::new(),
        groups: Vec::new(),
        complete: true,
        truncation: None,
        skipped: scope.skipped.clone(),
        inexact: Vec::new(),
        repo_capped: false,
        stats: SearchStats::default(),
        timed_out: false,
        no_room: false,
        past_k: false,
        verified: Vec::new(),
        taken: Default::default(),
    };
    let mut keyed: Vec<(Key, Group)> = Vec::with_capacity(found.groups.len());
    for g in found.groups {
        if !in_scope.contains(&g.rf) {
            return Err(ToolError::internal());
        }
        let (repo, rf) = ctx.ref_name(&g.rf);
        keyed.push(((repo.to_string(), rf.to_string(), g.path.clone()), g));
    }
    keyed.sort_by(|a, b| a.0.cmp(&b.0));
    keyed.dedup_by(|a, b| a.0 == b.0);

    // Shortfalls: one entry per (ref, reason), refs inexact.
    let mut per_ref: BTreeMap<(RefHandle, &'static str), (ShortfallKind, Option<u64>)> =
        BTreeMap::new();
    for s in &found.shortfall {
        let refs: Vec<RefHandle> = match s.rf {
            Some(h) if in_scope.contains(&h) => vec![h],
            Some(_) => return Err(ToolError::internal()),
            None => scope.refs().to_vec(),
        };
        for h in refs {
            let e = per_ref
                .entry((h, s.kind.reason()))
                .or_insert((s.kind, None));
            if let Some(c) = s.count {
                e.1 = Some(e.1.unwrap_or(0) + c);
            }
        }
    }
    if !per_ref.is_empty() {
        let mut inexact: BTreeSet<RefHandle> = BTreeSet::new();
        for ((h, reason), (kind, count)) in per_ref {
            let (repo, name) = ctx.ref_name(&h);
            out.skipped.push(Skipped {
                count,
                ..Skipped::new(
                    reason,
                    SkipScope {
                        repo: Some(repo.to_string()),
                        ref_name: Some(name.to_string()),
                    },
                    "scope",
                    kind.hint().to_string(),
                )
            });
            inexact.insert(h);
        }
        out.inexact = inexact.into_iter().collect();
        out.complete = false;
        out.truncation = Some(Truncation::Budget);
    }

    let mut groups: Vec<Group> = match opts.per_repo_limit {
        None => keyed.into_iter().map(|(_, g)| g).collect(),
        Some(n) => {
            let (kept, capped) = replay_caps(ctx, &keyed, n, opts.k)?;
            for repo in capped {
                out.skipped.push(Skipped::new(
                    "repo_cap",
                    SkipScope {
                        repo: Some(repo),
                        ref_name: None,
                    },
                    "scope.repos",
                    "per_repo_limit reached; search this repo alone for the rest".to_string(),
                ));
                out.repo_capped = true;
            }
            let keep: BTreeSet<usize> = kept.into_iter().collect();
            keyed
                .into_iter()
                .enumerate()
                .filter(|(i, _)| keep.contains(i))
                .map(|(_, (_, g))| g)
                .collect()
        }
    };
    if let Some(k) = opts.k
        && groups.len() > k
    {
        groups.truncate(k);
        out.complete = false;
        out.past_k = true;
        if out.truncation.is_none() {
            out.truncation = Some(Truncation::KLimit);
        }
    }
    if out.repo_capped {
        out.complete = false;
        if out.truncation.is_none() {
            out.truncation = Some(Truncation::RepoCap);
        }
    }
    out.groups = groups;
    Ok(out)
}

/// Replay `Ctx::run`'s document traversal under `per_repo_limit = n`
/// over `keyed` (sorted canonically). Returns the surviving positions and
/// the capped repo ids, sorted.
fn replay_caps(
    ctx: &Ctx,
    keyed: &[(Key, Group)],
    n: usize,
    k: Option<usize>,
) -> Result<(Vec<usize>, Vec<String>), ToolError> {
    // Repo index per position.
    let mut repo_ids: HashMap<&str, usize> = HashMap::new();
    let repo_of: Vec<usize> = keyed
        .iter()
        .map(|((repo, _, _), _)| {
            let next = repo_ids.len();
            *repo_ids.entry(repo.as_str()).or_insert(next)
        })
        .collect();
    // Documents: positions grouped by blob id. Positions are canonical
    // ranks, so a doc's first position is its min key.
    let mut trees: HashMap<RefHandle, Arc<TreeListing>> = HashMap::new();
    let mut docs: BTreeMap<String, Vec<usize>> = BTreeMap::new();
    for (i, (_, g)) in keyed.iter().enumerate() {
        let tree = match trees.get(&g.rf) {
            Some(t) => t.clone(),
            None => {
                let t = ctx.tree(&g.rf)?;
                trees.insert(g.rf, t.clone());
                t
            }
        };
        let blob = tree
            .items
            .binary_search_by(|it| it.path.as_str().cmp(g.path.as_str()))
            .ok()
            .map(|j| format!("b{}", tree.items[j].oid))
            .unwrap_or_else(|| format!("p{i}"));
        docs.entry(blob).or_default().push(i);
    }
    let mut order: Vec<Vec<usize>> = docs.into_values().collect();
    order.sort_by_key(|d| d[0]);
    let mut caps = RepoCaps::new(n);
    let target = k.map(|k| k + 1);
    for doc in &order {
        if let Some(t) = target
            && caps.nth_survivor(t - 1).is_some_and(|top| doc[0] > top)
        {
            break;
        }
        if doc.iter().all(|&i| caps.dominated(repo_of[i], i)) {
            continue;
        }
        for &i in doc {
            caps.add(repo_of[i], i);
        }
    }
    let mut capped: Vec<String> = caps
        .per_repo
        .iter()
        .filter(|(_, s)| s.len() > n)
        .map(|(r, _)| {
            repo_ids
                .iter()
                .find(|(_, v)| *v == r)
                .map(|(name, _)| name.to_string())
                .unwrap_or_default()
        })
        .collect();
    capped.sort_unstable();
    Ok((caps.survivors.into_iter().collect(), capped))
}
