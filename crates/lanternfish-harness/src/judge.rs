//! Judging answers against truth in bounded memory.
//!
//! Exhaustive truth on T0 runs to tens of millions of lines per query
//! (C7-dev-000097: 17.6M), so neither the truth nor a diff of it may be
//! materialized as a [`lanternfish_core::HitSet`]. Instead:
//!
//! - truth is a **stream** of `(group, lines)` in canonical order, read
//!   lazily from the compact cache ([`lanternfish_oracle::truth::TruthReader`],
//!   which checks order and digests as it reads). A group of *oversized*
//!   truth carries only its line count and group digest
//!   ([`GroupLines::Summary`]); it is compared by digest, and any difference
//!   is counted as a lower bound ([`Merge::lower_bound`]);
//! - an exhaustive engine answer is **streamed** group by group in canonical
//!   order ([`lanternfish_core::Engine::search_stream`]) into a
//!   [`StreamMerge`], which advances the truth stream in step and keeps
//!   **counts** plus at most [`SAMPLES`] example keys of each kind, so
//!   memory is one truth group plus one answer group;
//! - a top-k answer (at most k groups), or an in-memory one, is reduced to
//!   an [`Answer`]: one entry per `(repo, ref, path)` group with its sorted
//!   line numbers, which [`merge`] pushes through the same [`StreamMerge`].
//!
//! The oracle agreement checks still compare digests ([`Answer::summary`])
//! first: equal digests are agreement, and no merge runs at all.

use std::collections::BTreeMap;

use lanternfish_core::{GroupKey, Hit, HitKey};
pub use lanternfish_oracle::truth::GroupLines;
use lanternfish_oracle::truth::{DigestBuilder, SetSummary, group_digest};

/// Example keys kept per kind of difference.
pub const SAMPLES: usize = 5;

/// An answer as sorted groups of sorted, distinct line numbers.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Answer {
    groups: Vec<(GroupKey, Vec<u64>)>,
    lines: usize,
}

impl Answer {
    /// Reduce `hits` (any order, duplicates allowed). Consumes them so that
    /// their strings move instead of being cloned; line text is dropped.
    pub fn from_hits(hits: Vec<Hit>) -> Self {
        let mut map: BTreeMap<GroupKey, Vec<u64>> = BTreeMap::new();
        for h in hits {
            let g = GroupKey {
                repo: h.repo,
                ref_name: h.ref_name,
                path: h.path,
            };
            map.entry(g).or_default().push(h.line_number);
        }
        Self::from_map(map)
    }

    /// From hit keys (any order, duplicates allowed).
    pub fn from_keys(keys: impl IntoIterator<Item = HitKey>) -> Self {
        let mut map: BTreeMap<GroupKey, Vec<u64>> = BTreeMap::new();
        for k in keys {
            let g = GroupKey {
                repo: k.repo,
                ref_name: k.ref_name,
                path: k.path,
            };
            map.entry(g).or_default().push(k.line_number);
        }
        Self::from_map(map)
    }

    /// From groups already in canonical order with strictly increasing
    /// lines (an oracle's grouped answer).
    pub fn from_sorted_groups<'a>(
        groups: impl IntoIterator<Item = (&'a str, &'a str, &'a str, &'a [u64])>,
    ) -> Self {
        let mut lines = 0;
        let groups = groups
            .into_iter()
            .map(|(r, f, p, l)| {
                lines += l.len();
                (
                    GroupKey {
                        repo: r.to_owned(),
                        ref_name: f.to_owned(),
                        path: p.to_owned(),
                    },
                    l.to_vec(),
                )
            })
            .collect();
        Answer { groups, lines }
    }

    fn from_map(map: BTreeMap<GroupKey, Vec<u64>>) -> Self {
        let mut lines = 0;
        let groups = map
            .into_iter()
            .map(|(g, mut v)| {
                v.sort_unstable();
                v.dedup();
                v.shrink_to_fit();
                lines += v.len();
                (g, v)
            })
            .collect();
        Answer { groups, lines }
    }

    /// Distinct lines.
    pub fn len(&self) -> usize {
        self.lines
    }

    /// No lines.
    pub fn is_empty(&self) -> bool {
        self.lines == 0
    }

    /// Distinct groups.
    pub fn group_count(&self) -> usize {
        self.groups.len()
    }

    /// Groups in canonical order.
    pub fn groups(&self) -> &[(GroupKey, Vec<u64>)] {
        &self.groups
    }

    /// The answer as a truth stream (for in-memory truth such as golden).
    pub fn stream(&self) -> impl Iterator<Item = anyhow::Result<(GroupKey, GroupLines)>> + '_ {
        self.groups
            .iter()
            .map(|(g, l)| Ok((g.clone(), GroupLines::Lines(l.clone()))))
    }

    /// The canonical hit-set digest ([`lanternfish_oracle::truth`]).
    pub fn summary(&self) -> anyhow::Result<SetSummary> {
        let mut d = DigestBuilder::new();
        for (g, l) in &self.groups {
            d.push(&g.repo, &g.ref_name, &g.path, l)?;
        }
        Ok(d.finish())
    }
}

/// What a merge of truth against an answer found.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Merge {
    /// Truth lines.
    pub truth_hits: usize,
    /// Truth groups.
    pub truth_groups: usize,
    /// Answer lines.
    pub returned_hits: usize,
    /// Answer groups.
    pub returned_groups: usize,
    /// Truth lines missing from the answer, in total.
    pub missing: usize,
    /// Of those, the ones in groups the answer returned (top-k counts only
    /// these: a top-k answer may omit whole groups).
    pub missing_in_returned_groups: usize,
    /// Answer lines not in the truth.
    pub extra: usize,
    /// Returned groups whose truth lines are not all present.
    pub incomplete_groups: usize,
    /// First missing keys (canonical order).
    pub sample_missing: Vec<HitKey>,
    /// First keys missing from returned groups.
    pub sample_missing_in_returned_groups: Vec<HitKey>,
    /// First extra keys.
    pub sample_extra: Vec<HitKey>,
    /// Some truth groups were known only by count and digest (oversized
    /// truth) and differed: `missing`, `missing_in_returned_groups` and
    /// `extra` are then lower bounds, and those groups are in
    /// `sample_groups_differ` instead of the key samples.
    pub lower_bound: bool,
    /// First groups whose digest differed from an oversized truth group.
    pub sample_groups_differ: Vec<GroupKey>,
}

fn key(repo: &str, ref_name: &str, path: &str, line: u64) -> HitKey {
    HitKey {
        repo: repo.to_owned(),
        ref_name: ref_name.to_owned(),
        path: path.to_owned(),
        line_number: line,
    }
}

fn push_sample(v: &mut Vec<HitKey>, g: (&str, &str, &str), line: u64) {
    if v.len() < SAMPLES {
        v.push(key(g.0, g.1, g.2, line));
    }
}

fn gk(g: &GroupKey) -> (&str, &str, &str) {
    (g.repo.as_str(), g.ref_name.as_str(), g.path.as_str())
}

/// Walk `truth` (canonical order, as [`lanternfish_oracle::truth::TruthReader`]
/// yields it) against `answer`.
pub fn merge(
    truth: impl IntoIterator<Item = anyhow::Result<(GroupKey, GroupLines)>>,
    answer: &Answer,
) -> anyhow::Result<Merge> {
    let mut s = StreamMerge::new(truth);
    for (g, l) in &answer.groups {
        s.push(&g.repo, &g.ref_name, &g.path, l)?;
    }
    s.finish()
}

/// [`merge`] with the answer pushed group by group, in canonical order, as
/// an engine streams it ([`lanternfish_core::Engine::search_stream`]): the
/// truth stream is advanced in step, so memory is one truth group plus the
/// counts and samples, whatever the size of either side. Pushing an
/// answer group that is not strictly after the previous one is an error.
pub struct StreamMerge<I: Iterator<Item = anyhow::Result<(GroupKey, GroupLines)>>> {
    truth: I,
    pending: Option<(GroupKey, GroupLines)>,
    truth_done: bool,
    last: Option<GroupKey>,
    m: Merge,
}

impl<I: Iterator<Item = anyhow::Result<(GroupKey, GroupLines)>>> std::fmt::Debug
    for StreamMerge<I>
{
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("StreamMerge")
            .field("merge", &self.m)
            .finish()
    }
}

impl<I: Iterator<Item = anyhow::Result<(GroupKey, GroupLines)>>> StreamMerge<I> {
    /// Start a merge against `truth`.
    pub fn new(truth: impl IntoIterator<IntoIter = I>) -> Self {
        StreamMerge {
            truth: truth.into_iter(),
            pending: None,
            truth_done: false,
            last: None,
            m: Merge::default(),
        }
    }

    /// The next truth group, counted on first sight.
    fn peek_truth(&mut self) -> anyhow::Result<Option<&(GroupKey, GroupLines)>> {
        if self.pending.is_none() && !self.truth_done {
            match self.truth.next() {
                None => self.truth_done = true,
                Some(item) => {
                    let (tg, tl) = item?;
                    self.m.truth_groups += 1;
                    self.m.truth_hits += tl.count() as usize;
                    self.pending = Some((tg, tl));
                }
            }
        }
        Ok(self.pending.as_ref())
    }

    /// A truth group the answer does not have at all.
    fn missing_group(m: &mut Merge, tg: &GroupKey, tl: &GroupLines) {
        match tl {
            GroupLines::Summary { count, .. } => {
                // A whole group is missing: exact count, no keys.
                m.missing += *count as usize;
                m.lower_bound = true;
                if m.sample_groups_differ.len() < SAMPLES {
                    m.sample_groups_differ.push(tg.clone());
                }
            }
            GroupLines::Lines(lines) => {
                m.missing += lines.len();
                for &l in lines {
                    push_sample(&mut m.sample_missing, gk(tg), l);
                }
            }
        }
    }

    /// One answer group (strictly after the previous one).
    pub fn push(
        &mut self,
        repo: &str,
        ref_name: &str,
        path: &str,
        alines: &[u64],
    ) -> anyhow::Result<()> {
        let ag = (repo, ref_name, path);
        if let Some(l) = &self.last {
            anyhow::ensure!(
                ag > gk(l),
                "answer out of canonical order: {ag:?} after {:?}",
                gk(l)
            );
        }
        self.last = Some(GroupKey {
            repo: repo.to_owned(),
            ref_name: ref_name.to_owned(),
            path: path.to_owned(),
        });
        self.m.returned_hits += alines.len();
        self.m.returned_groups += 1;
        loop {
            let ord = match self.peek_truth()? {
                None => std::cmp::Ordering::Greater,
                Some((tg, _)) => gk(tg).cmp(&ag),
            };
            match ord {
                std::cmp::Ordering::Less => {
                    let (tg, tl) = self.pending.take().expect("peeked");
                    Self::missing_group(&mut self.m, &tg, &tl);
                }
                std::cmp::Ordering::Greater => {
                    // Not in the truth: every line is extra.
                    self.m.extra += alines.len();
                    for &l in alines {
                        push_sample(&mut self.m.sample_extra, ag, l);
                    }
                    return Ok(());
                }
                std::cmp::Ordering::Equal => {
                    let (tg, tl) = self.pending.take().expect("peeked");
                    Self::same_group(&mut self.m, &tg, tl, alines);
                    return Ok(());
                }
            }
        }
    }

    /// A truth group the answer also has.
    fn same_group(m: &mut Merge, tg: &GroupKey, tl: GroupLines, alines: &[u64]) {
        let tlines = match tl {
            GroupLines::Lines(l) => l,
            GroupLines::Summary { count, digest } => {
                let count = count as usize;
                if group_digest(&tg.repo, &tg.ref_name, &tg.path, alines) != digest {
                    m.lower_bound = true;
                    m.incomplete_groups += 1;
                    if m.sample_groups_differ.len() < SAMPLES {
                        m.sample_groups_differ.push(tg.clone());
                    }
                    let (miss, extra) = match alines.len().cmp(&count) {
                        std::cmp::Ordering::Less => (count - alines.len(), 0),
                        std::cmp::Ordering::Greater => (0, alines.len() - count),
                        std::cmp::Ordering::Equal => (1, 1),
                    };
                    m.missing += miss;
                    m.missing_in_returned_groups += miss;
                    m.extra += extra;
                }
                return;
            }
        };
        let g = gk(tg);
        let (mut i, mut j) = (0, 0);
        let mut incomplete = false;
        while i < tlines.len() || j < alines.len() {
            match (tlines.get(i).copied(), alines.get(j).copied()) {
                (Some(t), Some(a)) if t == a => {
                    i += 1;
                    j += 1;
                }
                (Some(t), Some(a)) if t > a => {
                    m.extra += 1;
                    push_sample(&mut m.sample_extra, g, a);
                    j += 1;
                }
                (Some(t), _) => {
                    incomplete = true;
                    m.missing += 1;
                    m.missing_in_returned_groups += 1;
                    push_sample(&mut m.sample_missing, g, t);
                    push_sample(&mut m.sample_missing_in_returned_groups, g, t);
                    i += 1;
                }
                (None, Some(a)) => {
                    m.extra += 1;
                    push_sample(&mut m.sample_extra, g, a);
                    j += 1;
                }
                (None, None) => unreachable!("loop condition"),
            }
        }
        if incomplete {
            m.incomplete_groups += 1;
        }
    }

    /// Drain the rest of the truth (all missing) and return the counts.
    pub fn finish(mut self) -> anyhow::Result<Merge> {
        while self.peek_truth()?.is_some() {
            let (tg, tl) = self.pending.take().expect("peeked");
            Self::missing_group(&mut self.m, &tg, &tl);
        }
        Ok(self.m)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use lanternfish_core::HitSet;

    fn h(repo: &str, path: &str, line: u64) -> Hit {
        Hit {
            repo: repo.into(),
            ref_name: "refs/heads/main".into(),
            path: path.into(),
            line_number: line,
            line_text: Some("text".into()),
        }
    }

    fn set(v: &[Hit]) -> HitSet {
        v.iter().cloned().collect()
    }

    #[test]
    fn merge_matches_hitset_diff_and_topk() {
        let truth = vec![
            h("a", "p", 1),
            h("a", "p", 2),
            h("a", "q", 1),
            h("b", "x", 4),
            h("c", "z", 9),
        ];
        let actual = vec![
            h("a", "p", 2),
            h("a", "p", 2),
            h("a", "p", 3),
            h("a", "o", 1),
            h("c", "z", 9),
            h("d", "d", 1),
        ];
        let t = Answer::from_hits(truth.clone());
        let a = Answer::from_hits(actual.clone());
        let m = merge(t.stream(), &a).unwrap();
        let diff = HitSet::diff(&set(&truth), &set(&actual));
        assert_eq!(m.missing, diff.missing.len());
        assert_eq!(m.sample_missing, diff.missing);
        assert_eq!(m.extra, diff.extra.len());
        assert_eq!(m.sample_extra, diff.extra);
        let check = HitSet::check_topk(&set(&truth), &set(&actual), 2);
        assert_eq!(m.incomplete_groups, check.incomplete_groups.len());
        assert_eq!(m.returned_groups, check.groups_returned);
        assert_eq!(m.truth_groups, 4);
        assert_eq!(m.truth_hits, 5);
        assert_eq!(m.returned_hits, 5);
        assert_eq!(m.missing_in_returned_groups, 1);
        assert_eq!(
            m.sample_missing_in_returned_groups,
            vec![h("a", "p", 1).key()]
        );
        let exact = merge(t.stream(), &t).unwrap();
        assert_eq!((exact.missing, exact.extra), (0, 0));
    }

    #[test]
    fn stream_merge_refuses_out_of_order_answers() {
        let t = Answer::from_hits(vec![h("a", "p", 1), h("b", "q", 2)]);
        let mut s = StreamMerge::new(t.stream());
        s.push("b", "refs/heads/main", "q", &[2]).unwrap();
        assert!(s.push("a", "refs/heads/main", "p", &[1]).is_err());
        let mut s = StreamMerge::new(t.stream());
        s.push("a", "refs/heads/main", "p", &[1]).unwrap();
        assert!(s.push("a", "refs/heads/main", "p", &[1]).is_err());
    }

    #[test]
    fn samples_are_capped() {
        let truth: Vec<Hit> = (1..=10_000).map(|n| h("a", "p", n)).collect();
        let m = merge(Answer::from_hits(truth).stream(), &Answer::default()).unwrap();
        assert_eq!(m.missing, 10_000);
        assert_eq!(m.sample_missing.len(), SAMPLES);
    }

    #[test]
    fn oversized_groups_are_judged_by_digest() {
        let truth = vec![
            h("a", "p", 1),
            h("a", "p", 2),
            h("a", "q", 1),
            h("b", "x", 4),
        ];
        let t = Answer::from_hits(truth.clone());
        // Summarize every truth group, as oversized truth stores it.
        let summarized: Vec<anyhow::Result<(GroupKey, GroupLines)>> = t
            .groups()
            .iter()
            .map(|(g, l)| {
                Ok((
                    g.clone(),
                    GroupLines::Summary {
                        count: l.len() as u64,
                        digest: group_digest(&g.repo, &g.ref_name, &g.path, l),
                    },
                ))
            })
            .collect();
        let exact = merge(summarized.iter().map(clone_item), &t).unwrap();
        assert_eq!(
            (exact.missing, exact.extra, exact.lower_bound),
            (0, 0, false)
        );
        assert_eq!(exact.truth_hits, 4);

        // One line missing from a returned group, one changed line, one
        // whole group absent, one extra group.
        let actual = vec![h("a", "p", 1), h("a", "q", 2), h("c", "z", 1)];
        let a = Answer::from_hits(actual);
        let m = merge(summarized.iter().map(clone_item), &a).unwrap();
        assert!(m.lower_bound);
        // a/p: 1 missing; a/q: equal counts, digest differs: >= 1 and >= 1;
        // b/x: 1 missing (whole group); c/z: 1 extra.
        assert_eq!(m.missing, 3);
        assert_eq!(m.missing_in_returned_groups, 2);
        assert_eq!(m.extra, 2);
        assert_eq!(m.incomplete_groups, 2);
        assert_eq!(m.sample_groups_differ.len(), 3);
        // The same answer against full lines is exact, and no smaller.
        let full = merge(t.stream(), &a).unwrap();
        assert!(!full.lower_bound);
        assert!(full.missing >= m.missing && full.extra >= m.extra);
    }

    fn clone_item(
        r: &anyhow::Result<(GroupKey, GroupLines)>,
    ) -> anyhow::Result<(GroupKey, GroupLines)> {
        match r {
            Ok(v) => Ok(v.clone()),
            Err(e) => Err(anyhow::anyhow!("{e}")),
        }
    }

    #[test]
    fn answer_digest_is_the_canonical_digest() {
        let hits = vec![
            h("b", "x", 1),
            h("a", "p", 2),
            h("a", "p", 1),
            h("a", "p", 1),
        ];
        let a = Answer::from_hits(hits);
        let keys: Vec<(GroupKey, Vec<u64>)> = a.groups().to_vec();
        let want =
            lanternfish_oracle::truth::digest_unsorted(keys.iter().map(|(g, l)| (g, l.as_slice())))
                .unwrap();
        assert_eq!(a.summary().unwrap(), want);
        let b = Answer::from_sorted_groups(a.groups().iter().map(|(g, l)| {
            (
                g.repo.as_str(),
                g.ref_name.as_str(),
                g.path.as_str(),
                l.as_slice(),
            )
        }));
        assert_eq!(a, b);
    }
}
