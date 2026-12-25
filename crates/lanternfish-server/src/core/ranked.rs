//! Phase A selection of ranked order (ranking design §4.2, §8.3): the
//! best k + 1 groups by `(score desc, key asc)`, with `per_repo_limit` N
//! the best k + 1 **cap survivors** (each repo's N best groups).
//!
//! Every verified group is offered once. The global set holds at most
//! k + 1 groups (exhaustive: every survivor that fits in the byte budget,
//! [`Held`]), so memory is bounded by k, not by the number of matches; a
//! group's text is built only when it enters the global set. Per repo, only
//! the `(score, key)` of its N best groups and a count of its verified
//! groups are kept.
//!
//! The global set is exactly the best k + 1 survivors at every step. A
//! repo's set pushes a survivor out only for a better group of the same
//! repo, which takes its place: if the old one was in the global set, the
//! new one ranks above it and enters; if it was not, it was below the
//! (k+1)-th held group and removing it changes nothing. So the (k+1)-th
//! held score never falls, and a group dropped from the global set never
//! comes back.

use std::cmp::Reverse;
use std::collections::{BTreeSet, HashMap};

use super::held::{Bytes, Held};
use super::room::Taken;
use super::{Group, Key};
use crate::snapshot::DocId;

/// The rank order of a group: score descending, then canonical key.
pub(super) type RankKey = (Reverse<u64>, Key);

/// Phase A's selector.
pub(super) struct Ranked<'a> {
    /// `per_repo_limit`.
    n: Option<usize>,
    /// Repo → (verified groups, its N best rank keys).
    per_repo: HashMap<u32, (u64, BTreeSet<RankKey>)>,
    /// The best k + 1 survivors (exhaustive: all).
    global: Held<'a, RankKey>,
}

impl<'a> Ranked<'a> {
    pub(super) fn new(k: Option<usize>, per_repo_limit: Option<usize>, bytes: Bytes<'a>) -> Self {
        Ranked {
            n: per_repo_limit,
            per_repo: HashMap::new(),
            global: Held::new(k.map(|k| k + 1), bytes),
        }
    }

    /// Offer a verified group of `repo`, of document `doc`; `make` builds
    /// it (with its text) only if it enters the global set.
    pub(super) fn offer(
        &mut self,
        repo: u32,
        rk: RankKey,
        doc: DocId,
        make: impl FnOnce() -> Group,
    ) {
        if let Some(n) = self.n {
            let (count, best) = self.per_repo.entry(repo).or_default();
            *count += 1;
            best.insert(rk);
            if best.len() > n {
                let out = best.pop_last().unwrap_or(rk);
                if out == rk {
                    // Not among its repo's N best: never a survivor.
                    return;
                }
                self.global.remove(&out);
            }
        }
        self.global.insert(rk, doc, make);
    }

    /// Repos with more than N verified groups (`repo_cap`).
    pub(super) fn capped(&self) -> impl Iterator<Item = u32> + '_ {
        let n = self.n.unwrap_or(usize::MAX) as u64;
        self.per_repo
            .iter()
            .filter(move |(_, (c, _))| *c > n)
            .map(|(r, _)| *r)
    }

    /// The survivors that are held.
    pub(super) fn held(&self) -> &Held<'a, RankKey> {
        &self.global
    }

    /// The held groups in rank order, and the shared room they take.
    pub(super) fn into_groups(self) -> (Vec<Group>, Taken) {
        self.global.into_groups()
    }
}
