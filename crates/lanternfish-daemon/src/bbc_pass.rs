//! R115 step 2: Bitbucket Cloud permission passes that span rounds (design
//! `docs/design/bbc-multi-round-sweep.md`, cited `§n`).
//!
//! - **A pass** is one complete coverage of the host's live repositories,
//!   across every configured workspace (§3.1). It is one `repo` sweep row,
//!   begun when the pass starts and finished only when every live repo is
//!   settled in it (§3.5): committed, or a disclosed per-repo failure.
//!   `last_repo_sweep` is then the pass start (§3.6).
//! - **A workspace** is read either by R111's bulk sweep, which commits all
//!   of its repos in the round that reads it to the end (the single-round
//!   case of §3.2), or in **mode R**: one consistent per-repo read each,
//!   oldest evidence first, as many as a round's budget allows. A workspace
//!   whose bulk sweep the budget stopped switches to mode R. Mode S (the
//!   segmented bulk sweep) is not built (§8).
//! - **Consistency** (§2): every snapshot is one read of one repo (a bulk
//!   sweep read in one round, or one per-repo read), never assembled from
//!   two rounds.

use std::collections::{BTreeMap, BTreeSet};

use lanternfish_scm::model::{RepoKey, UnixMillis};

/// Failed attempts that end a repo's turn for the pass (N1): a read the
/// budget stopped after it sent calls, or one R111's boundary re-read
/// refused.
pub const ATTEMPTS_MAX: u32 = 2;

/// Why a repo is settled as a per-repo failure for the pass (§3.5, M7).
pub mod cause {
    /// Its read would be older than its committed snapshot: the inventory's
    /// `seen_at` has not advanced past it (L4). No call is spent.
    pub const STALE: &str = "stale";
    /// The host refused its permission read (403): it is `unsynced`. Only
    /// when another read of its workspace answered in the same round.
    pub const UNREADABLE: &str = "unreadable";
    /// Its read failed twice in this pass (N1).
    pub const ATTEMPTS: &str = "attempts";
    /// Its own error: a 404 (moved, L3), a protocol error. Only when
    /// another read of its workspace answered in the same round (M1').
    pub const ERROR: &str = "error";
    /// A suspect repo whose evidence aged out before it resolved (N6).
    pub const SUSPECT_AGED: &str = "suspect_aged_out";
    /// Its read would cost more than the account can ever give one read
    /// (0.75 of the perms limit, §3.7): never attempted.
    pub const TOO_LARGE: &str = "too_large";
}

/// One pass in progress (held in memory; rebuilt from the store at a
/// restart, §3.6).
#[derive(Debug, Clone)]
pub struct Pass {
    /// Its `repo` sweep row.
    pub sweep: i64,
    /// When it began: the sweep row's `started_at`.
    pub started: UnixMillis,
    /// Repos committed in this pass (a `Committed` result, never `Stale`;
    /// M6).
    pub done: BTreeSet<RepoKey>,
    /// Per-repo failures the pass finishes over (§3.5), with the cause.
    pub failed: BTreeMap<RepoKey, &'static str>,
    /// Failed attempts so far (N1).
    pub attempts: BTreeMap<RepoKey, u32>,
    /// Repos whose latest read was in a suspect batch: re-read first, and
    /// the pass stays open until each resolves (§3.5, H1).
    pub suspect: BTreeSet<RepoKey>,
    /// When each suspect repo first joined `suspect` (or its oldest pending
    /// deny key, after a restart): N6 ages it from then, not from its
    /// snapshot's `as_of`, which an agreeing re-read advances (L7).
    pub suspect_since: BTreeMap<RepoKey, UnixMillis>,
    /// Discovery hints seen in this pass, reported when it finishes (S3,
    /// R87): never from a pass that did not finish.
    pub hints: BTreeSet<String>,
    /// Workspaces whose bulk sweep answered in this pass, or whose mode R
    /// discovery listing completed.
    pub answered: BTreeSet<usize>,
    /// The last round start that reached each workspace (the tie-break of
    /// §3.2's workspace order).
    pub reached: BTreeMap<usize, UnixMillis>,
    /// Calls sent per workspace in this pass.
    pub ws_calls: BTreeMap<usize, u64>,
    pub rounds: u32,
    /// Item 16 was found over `max_staleness` while this pass ran, and
    /// said so (review LOW-1): once per pass.
    pub over_bound_warned: bool,
    /// R115 (d), L-a: repos whose last read failed with a host fault. They
    /// go after the rest of their workspace; one that faults again after
    /// another read of it answered in the round fails an attempt (N1).
    pub faulted: BTreeSet<RepoKey>,
    /// R115 (d), L-c: repos whose own error (a 403, a 404, a protocol
    /// error) was held, not settled, for want of answered reads beside it.
    /// When only such repos are left in a workspace, a committed repo of it
    /// is read first as a probe.
    pub held: BTreeSet<RepoKey>,
}

impl Pass {
    pub fn new(sweep: i64, started: UnixMillis) -> Self {
        Self {
            sweep,
            started,
            done: BTreeSet::new(),
            failed: BTreeMap::new(),
            attempts: BTreeMap::new(),
            suspect: BTreeSet::new(),
            suspect_since: BTreeMap::new(),
            hints: BTreeSet::new(),
            answered: BTreeSet::new(),
            reached: BTreeMap::new(),
            ws_calls: BTreeMap::new(),
            rounds: 0,
            over_bound_warned: false,
            faulted: BTreeSet::new(),
            held: BTreeSet::new(),
        }
    }

    /// `k`'s latest read was suspect, or it has pending deny keys: it is
    /// re-read first and holds the pass open until it resolves (§3.5).
    pub fn mark_suspect(&mut self, k: &RepoKey, at: UnixMillis) {
        self.suspect.insert(k.clone());
        self.suspect_since.entry(k.clone()).or_insert(at);
    }

    /// `k` resolved (or left the pass).
    pub fn clear_suspect(&mut self, k: &RepoKey) {
        self.suspect.remove(k);
        self.suspect_since.remove(k);
    }

    /// Committed or failed in this pass.
    pub fn settled(&self, k: &RepoKey) -> bool {
        self.done.contains(k) || self.failed.contains_key(k)
    }

    /// A failed attempt at `k`; true when that ends its turn (N1).
    pub fn attempt_failed(&mut self, k: &RepoKey) -> bool {
        let n = self.attempts.entry(k.clone()).or_default();
        *n += 1;
        if *n >= ATTEMPTS_MAX {
            self.failed.insert(k.clone(), cause::ATTEMPTS);
            true
        } else {
            false
        }
    }

    /// The share of workspace `ws`'s live repos settled in this pass (1
    /// for a workspace with none).
    pub fn progress(&self, ws_of: &BTreeMap<RepoKey, Option<usize>>, ws: usize) -> f64 {
        let mine: Vec<&RepoKey> = ws_of
            .iter()
            .filter(|(_, w)| **w == Some(ws))
            .map(|(k, _)| k)
            .collect();
        if mine.is_empty() {
            return 1.0;
        }
        mine.iter().filter(|k| self.settled(k)).count() as f64 / mine.len() as f64
    }

    /// §3.2's workspace order for a round: least progress first; ties to
    /// the workspace whose last round start is oldest (never reached
    /// first), never by index alone twice running (R111 review L1).
    pub fn ws_order(&self, ws_of: &BTreeMap<RepoKey, Option<usize>>, n: usize) -> Vec<usize> {
        let mut v: Vec<(f64, i64, usize)> = (0..n)
            .map(|ws| {
                (
                    self.progress(ws_of, ws),
                    self.reached.get(&ws).map_or(i64::MIN, |t| t.0),
                    ws,
                )
            })
            .collect();
        v.sort_by(|a, b| a.0.total_cmp(&b.0).then(a.1.cmp(&b.1)).then(a.2.cmp(&b.2)));
        v.into_iter().map(|(_, _, ws)| ws).collect()
    }

    /// Live repos not yet settled (`live` is every repo the pass must
    /// cover).
    pub fn unsettled<'a>(&self, live: impl IntoIterator<Item = &'a RepoKey>) -> usize {
        live.into_iter().filter(|k| !self.settled(k)).count()
    }

    /// The finish rule (§3.5, M7): every live repo settled, no suspect repo
    /// unresolved, every bulk workspace answered, and not a host whose
    /// every read failed (R52's M2).
    pub fn finishes<'a>(
        &self,
        live: impl IntoIterator<Item = &'a RepoKey>,
        bulk_ws_unanswered: bool,
    ) -> bool {
        self.unsettled(live) == 0
            && self.suspect.is_empty()
            && !bulk_ws_unanswered
            && !(self.done.is_empty() && !self.failed.is_empty())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use lanternfish_scm::model::{HostId, HostRepoId};

    fn k(n: u32) -> RepoKey {
        RepoKey::new(
            HostId::new("bbc").unwrap(),
            HostRepoId::new(format!("{{d0000000-0000-4000-8000-{n:012}}}")).unwrap(),
        )
    }

    /// Test 19's order rule: least progress first, then the workspace
    /// reached longest ago, so a large workspace 0 that stopped the last
    /// round never goes first again while workspace 1 is behind.
    /// Mutations: "start every round at workspace 0", "break ties by
    /// index".
    #[test]
    fn workspaces_go_least_progress_then_oldest_reached() {
        let mut ws_of = BTreeMap::new();
        for i in 0..10 {
            ws_of.insert(k(i), Some(0));
        }
        ws_of.insert(k(100), Some(1));
        let mut p = Pass::new(1, UnixMillis(0));
        // Both at 0 %, neither reached: index decides only the first time.
        assert_eq!(p.ws_order(&ws_of, 2), [0, 1]);
        // Workspace 0 was reached (and stopped the round) with 1 of 10
        // done: workspace 1 (0 %) goes first.
        p.reached.insert(0, UnixMillis(10));
        p.done.insert(k(0));
        assert_eq!(p.ws_order(&ws_of, 2), [1, 0]);
        // A tie at 0 % with workspace 0 reached last: workspace 1 first.
        p.done.clear();
        assert_eq!(p.ws_order(&ws_of, 2), [1, 0]);
        // Workspace 1 done: workspace 0 first.
        p.done.insert(k(100));
        p.reached.insert(1, UnixMillis(20));
        assert_eq!(p.ws_order(&ws_of, 2), [0, 1]);
    }

    /// M7 and R52's M2: per-repo failures do not block the pass, a host
    /// whose every read failed does, and so does an unresolved suspect
    /// repo.
    #[test]
    fn the_finish_rule() {
        let live = [k(1), k(2)];
        let mut p = Pass::new(1, UnixMillis(0));
        assert!(!p.finishes(&live, false));
        p.failed.insert(k(1), cause::ERROR);
        p.failed.insert(k(2), cause::ERROR);
        assert!(!p.finishes(&live, false), "every read failed: host down");
        p.failed.remove(&k(2));
        p.done.insert(k(2));
        assert!(p.finishes(&live, false));
        assert!(!p.finishes(&live, true), "a bulk workspace did not answer");
        p.suspect.insert(k(2));
        assert!(!p.finishes(&live, false), "a suspect repo holds it open");
    }

    #[test]
    fn two_failed_attempts_end_a_repos_turn() {
        let mut p = Pass::new(1, UnixMillis(0));
        assert!(!p.attempt_failed(&k(1)));
        assert!(!p.settled(&k(1)));
        assert!(p.attempt_failed(&k(1)));
        assert_eq!(p.failed.get(&k(1)), Some(&cause::ATTEMPTS));
    }
}
