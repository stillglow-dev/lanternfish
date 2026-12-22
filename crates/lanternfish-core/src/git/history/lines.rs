//! The line walk over every parent (line history across merges).
//!
//! `log -L` follows one parent at a merge whose range is unchanged against
//! it and drops the others, so commits on the dropped sides that changed
//! the lines are never listed. This walk follows every parent. Its input is
//! the file's history graph from `rev-list --topo-order --full-history
//! --parents -- <path>` (git's parent rewriting: only commits that changed
//! the file, plus merges, with each parent replaced by its nearest such
//! ancestor; the file is the same at the replaced parent and at the real
//! one, so the diff across an edge is the same too), and the `-U0` hunks of
//! each edge from `diff-tree --stdin` streams. Ranges are sets of
//! half-open, 0-based line intervals, mapped across each edge as git's line
//! log maps them (`range_set_map_across_diff` in git's `line-log.c`): a hunk
//! whose new side overlaps the set touches it and brings in its whole old
//! side; the rest of the set moves by the hunks before it. A commit reached
//! from several children takes the union of their sets.
//!
//! A union can hold two neighbouring lines that no single side holds
//! together. Every changed or added line in it was still followed along some
//! side, but a pure deletion between those two lines then counts, and the
//! lines it removed are followed too, though no single side would list it.
//! This is kept: `log -L` does the same at a commit it reaches from several
//! children, so leaving it out would list less than git does, and the row's
//! ranges show what was removed between the two lines.
//!
//! The diff is aligned as `log -L` aligns its own (plain myers, no indent
//! heuristic, whatever the configuration), so where `log -L` follows the
//! only path it agrees with this walk.
//!
//! The history is untrusted input: every step over an edge is one linear
//! sweep over its hunks and the set, the live sets together are capped
//! ([`MAX_LIVE`]), the ranges of all rows together too ([`MAX_KEPT`]), and
//! anything that does not read as expected fails the whole walk, which the
//! caller discloses.

use std::collections::HashMap;

use super::{LineRange, Oid, unquote_c};

/// Most intervals the live sets of one walk may hold together.
pub(crate) const MAX_LIVE: usize = 1 << 22;

/// Most line ranges the rows of one walk may hold together (16 MiB of
/// them). A real row has one range, or a few where sides moved the lines
/// apart: over every file of this repository's 304 commits no row has more
/// than one and no walk more than 78. The cap leaves room for 10,000 rows
/// of 100 ranges each. Without it, a repository made to split the range
/// pays for it again in every row: 40 commits below 21 merges took 1.4 GB.
pub(crate) const MAX_KEPT: usize = 1 << 20;

/// A half-open, 0-based line interval.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Iv {
    pub(crate) s: u32,
    pub(crate) e: u32,
}

/// Sorted intervals, none empty, none overlapping or adjacent (git's
/// canonical form).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct RangeSet(Vec<Iv>);

impl RangeSet {
    pub(crate) fn single(s: u32, e: u32) -> RangeSet {
        let mut r = RangeSet::default();
        r.push(Iv { s, e });
        r
    }

    fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    /// Add an interval that starts at or after every one before it.
    fn push(&mut self, iv: Iv) {
        if iv.s >= iv.e {
            return;
        }
        match self.0.last_mut() {
            Some(l) if iv.s <= l.e => l.e = l.e.max(iv.e),
            _ => self.0.push(iv),
        }
    }

    /// The union of two lists of intervals, each sorted by start.
    fn merged(a: &[Iv], b: &[Iv]) -> RangeSet {
        let mut out = RangeSet(Vec::with_capacity(a.len() + b.len()));
        let (mut i, mut j) = (0, 0);
        while i < a.len() || j < b.len() {
            if j == b.len() || (i < a.len() && a[i].s <= b[j].s) {
                out.push(a[i]);
                i += 1;
            } else {
                out.push(b[j]);
                j += 1;
            }
        }
        // A set that shrank must not hold room [`MAX_LIVE`] does not count.
        out.0.shrink_to_fit();
        out
    }
}

/// A `-U0` hunk: its old (parent) and new (target) sides.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Hunk {
    p: Iv,
    t: Iv,
}

impl Hunk {
    /// From a hunk header: git prints a side's first line 1-based, or,
    /// when the side is empty, the line it follows.
    pub(crate) fn from_header(r: LineRange) -> Option<Hunk> {
        let side = |start: u32, len: u32| -> Option<Iv> {
            let s = if len == 0 {
                start
            } else {
                start.checked_sub(1)?
            };
            Some(Iv {
                s,
                e: s.checked_add(len)?,
            })
        };
        Some(Hunk {
            p: side(r.old_start, r.old_len)?,
            t: side(r.new_start, r.new_len)?,
        })
    }

    /// The hunk that adds every line of `set`: a root, or a parent without
    /// the file.
    fn all_new(set: &RangeSet) -> Hunk {
        Hunk {
            p: Iv { s: 0, e: 0 },
            t: Iv {
                s: 0,
                e: set.0.last().map_or(0, |r| r.e),
            },
        }
    }
}

/// How an edge's diff of the file reads.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum EdgeDiff {
    /// The file is the same at both ends.
    Same,
    /// The parent has no such file: every line is new.
    Added,
    /// The file changed by these hunks, in order.
    Hunks(Vec<Hunk>),
    /// Not a change between two versions of one file (a symlink became the
    /// file, say): a walk that needs this edge fails.
    Unknown,
}

/// The hunks (in order, neither side overlapping) whose new side overlaps
/// `rs`. An empty new side, a pure deletion, overlaps only strictly inside
/// an interval.
fn touched(rs: &RangeSet, hunks: &[Hunk]) -> Vec<Hunk> {
    let mut j = 0;
    let mut out = Vec::new();
    for h in hunks {
        while rs.0.get(j).is_some_and(|r| r.e <= h.t.s) {
            j += 1;
        }
        match rs.0.get(j) {
            None => break,
            Some(r) if r.s < h.t.e => out.push(*h),
            Some(_) => {}
        }
    }
    out
}

/// The parent's set for `rs`, the child's: `rs` less the new sides of
/// `touched`, each piece moved by the net growth of every hunk that starts
/// at or before it, and the old sides of `touched`. `None` when the hunks
/// put a line outside any file.
fn map_across(rs: &RangeSet, hunks: &[Hunk], touched: &[Hunk]) -> Option<RangeSet> {
    let mut kept: Vec<Iv> = Vec::new();
    let (mut h, mut offset) = (0, 0i64);
    let mut keep = |s: u32, e: u32| -> Option<()> {
        if s >= e {
            return Some(());
        }
        while let Some(x) = hunks.get(h).filter(|x| x.t.s <= s) {
            offset += i64::from(x.p.e - x.p.s) - i64::from(x.t.e - x.t.s);
            h += 1;
        }
        kept.push(Iv {
            s: u32::try_from(i64::from(s) + offset).ok()?,
            e: u32::try_from(i64::from(e) + offset).ok()?,
        });
        Some(())
    };
    let mut t = 0;
    for r in &rs.0 {
        let mut s = r.s;
        while s < r.e {
            while touched.get(t).is_some_and(|x| x.t.e <= s) {
                t += 1;
            }
            match touched.get(t).filter(|x| x.t.s < r.e) {
                None => {
                    keep(s, r.e)?;
                    break;
                }
                Some(x) => {
                    keep(s, x.t.s)?;
                    s = x.t.e;
                }
            }
        }
    }
    let old: Vec<Iv> = touched.iter().map(|x| x.p).collect();
    Some(RangeSet::merged(&kept, &old))
}

/// The ranges a touched commit is listed with: for each interval of the
/// child's set that a touched hunk falls in, the interval in the parent
/// (from the first and last such hunk) and in the child, as `log -L`
/// headers read (1-based; an empty parent side is `0,0`).
fn row_ranges(rs: &RangeSet, touched: &[Hunk]) -> Vec<LineRange> {
    let mut out = Vec::new();
    let mut i = 0;
    for r in &rs.0 {
        while touched.get(i).is_some_and(|h| h.t.e <= r.s) {
            i += 1;
        }
        let Some(first) = touched.get(i).filter(|h| h.t.s < r.e) else {
            continue;
        };
        // The last hunk in this interval may reach into the next one.
        while touched.get(i + 1).is_some_and(|h| h.t.s < r.e) {
            i += 1;
        }
        let last = &touched[i];
        let p_s = i64::from(first.p.s) - i64::from(first.t.s.saturating_sub(r.s));
        let p_e = i64::from(last.p.e) + i64::from(r.e.saturating_sub(last.t.e));
        let (old_start, old_len) = if p_e <= 0 {
            (0, 0)
        } else {
            let p_s = p_s.max(0);
            (
                u32::try_from(p_s + 1).unwrap_or(u32::MAX),
                u32::try_from(p_e - p_s).unwrap_or(0),
            )
        };
        out.push(LineRange {
            old_start,
            old_len,
            new_start: r.s + 1,
            new_len: r.e - r.s,
        });
    }
    out
}

/// The file's history graph: the listed commits, children before parents.
#[derive(Debug, Default)]
pub(crate) struct Graph {
    ids: Vec<Oid>,
    /// Every edge's parent, as an index into `ids`, by child in order.
    edges: Vec<u32>,
    /// Per commit, the end of its edges in `edges`.
    ends: Vec<usize>,
    /// Per edge, its child.
    child: Vec<u32>,
}

impl Graph {
    /// Parse `rev-list --topo-order --parents`: a line per commit, its id
    /// and its parents'. Every parent must itself be listed, later.
    pub(crate) fn parse(out: &[u8]) -> Option<Graph> {
        let rows = || {
            out.split(|&b| b == b'\n')
                .filter(|l| !l.is_empty())
                .map(|l| l.split(|&b| b == b' '))
        };
        let mut g = Graph::default();
        let mut at: HashMap<&[u8], u32> = HashMap::new();
        for mut f in rows() {
            let id = f.next()?;
            let n = u32::try_from(g.ids.len()).ok()?;
            g.ids.push(Oid::from_bytes(id)?);
            if at.insert(id, n).is_some() {
                return None;
            }
        }
        for (n, mut f) in rows().enumerate() {
            f.next()?;
            let n = u32::try_from(n).ok()?;
            for p in f {
                g.edges.push(*at.get(p).filter(|p| **p > n)?);
                g.child.push(n);
            }
            g.ends.push(g.edges.len());
        }
        (!g.ids.is_empty()).then_some(g)
    }

    /// How many edges there are.
    pub(crate) fn edges(&self) -> usize {
        self.edges.len()
    }

    /// Edge `i`: a commit and one of its parents.
    pub(crate) fn edge(&self, i: usize) -> (&Oid, &Oid) {
        (
            &self.ids[self.child[i] as usize],
            &self.ids[self.edges[i] as usize],
        )
    }
}

/// One listed commit of the walk.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct WalkRow {
    pub(crate) commit: Oid,
    /// Its line ranges; empty for a commit with several parents here. A
    /// merge can have one parent in the file's history (the others lack the
    /// file, or are the same commit for it), so its row may have ranges:
    /// whether a row is a merge is read from its commit object.
    pub(crate) ranges: Vec<LineRange>,
}

/// Walk `g` from its first commit with the lines `start..=end` (1-based).
/// `diff(i)` gives edge `i`'s diff: it is asked for edges in ascending
/// order, each at most once, and only when the child's set is not empty.
/// Rows in the graph's order: commits whose diff touched the set against
/// every parent they have (or that have none). `None` when a diff is, or
/// is [`EdgeDiff::Unknown`], the live sets pass [`MAX_LIVE`], or the rows'
/// ranges pass [`MAX_KEPT`].
pub(crate) fn walk(
    g: &Graph,
    start: u32,
    end: u32,
    mut diff: impl FnMut(usize) -> Option<EdgeDiff>,
) -> Option<Vec<WalkRow>> {
    let mut sets: HashMap<usize, RangeSet> = HashMap::new();
    let first = RangeSet::single(start.checked_sub(1)?, end);
    let mut live = first.0.len();
    sets.insert(0, first);
    let mut rows = Vec::new();
    let mut kept = 0usize;
    for (n, id) in g.ids.iter().enumerate() {
        if sets.is_empty() {
            // No range is live: nothing older can touch it.
            break;
        }
        let Some(set) = sets.remove(&n) else {
            continue;
        };
        live -= set.0.len();
        if set.is_empty() {
            continue;
        }
        let edges = n.checked_sub(1).map_or(0, |p| g.ends[p])..g.ends[n];
        let parents = edges.len();
        let mut changed = 0usize;
        let mut ranges = Vec::new();
        if parents == 0 {
            ranges = row_ranges(&set, &[Hunk::all_new(&set)]);
        }
        for i in edges {
            let (hit, mapped) = match diff(i)? {
                EdgeDiff::Unknown => return None,
                EdgeDiff::Same => (Vec::new(), set.clone()),
                EdgeDiff::Added => (vec![Hunk::all_new(&set)], RangeSet::default()),
                EdgeDiff::Hunks(h) => {
                    let hit = touched(&set, &h);
                    let mapped = map_across(&set, &h, &hit)?;
                    (hit, mapped)
                }
            };
            if !hit.is_empty() {
                changed += 1;
                if parents == 1 {
                    ranges = row_ranges(&set, &hit);
                }
            }
            if !mapped.is_empty() {
                let p = sets.entry(g.edges[i] as usize).or_default();
                live -= p.0.len();
                *p = RangeSet::merged(&p.0, &mapped.0);
                live += p.0.len();
                if live > MAX_LIVE {
                    return None;
                }
            }
        }
        if changed == parents {
            kept += ranges.len();
            if kept > MAX_KEPT {
                return None;
            }
            rows.push(WalkRow {
                commit: id.clone(),
                ranges,
            });
        }
    }
    Some(rows)
}

/// One `diff --git` section while it is read.
#[derive(Default)]
struct Section {
    new_file: bool,
    /// Its old side is the file itself.
    old_ours: bool,
    /// Its new side is the file itself.
    new_ours: bool,
    hunks: Vec<Hunk>,
}

/// Which file a `---` or `+++` line names.
enum Named {
    Ours,
    Below,
    Null,
}

/// Read the name on a `---` or `+++` line: the file, a path below it (the
/// file is a directory on the other side), or `/dev/null`; anything else
/// is not the diff that was asked for. Git ends a name that has a space
/// with a TAB, and quotes one that has a TAB, so a trailing TAB is never
/// part of the name.
fn named(name: &[u8], prefix: &[u8], path: &[u8]) -> Option<Named> {
    let name = name.strip_suffix(b"\t").unwrap_or(name);
    if name == b"/dev/null" {
        return Some(Named::Null);
    }
    let unquoted;
    let name = if name.first() == Some(&b'"') {
        unquoted = unquote_c(name)?;
        &unquoted[..]
    } else {
        name
    };
    let rest = name.strip_prefix(prefix)?.strip_prefix(path)?;
    match rest.first() {
        None => Some(Named::Ours),
        Some(b'/') => Some(Named::Below),
        Some(_) => None,
    }
}

/// Parse a `diff-tree --stdin --always -p -U0` stream for `children`, the
/// child of each edge asked for: each edge opens with its child's id alone
/// on a line, then zero or more `diff --git` sections. The section whose
/// new side is `path` is the file's diff; in it, `new file mode` means the
/// parent has no such file. Sections below `path` (a directory there in
/// one of the two commits) are skipped, and one that deletes `path` itself
/// while another adds it is a change of type, [`EdgeDiff::Unknown`]. Every
/// content line starts with `+`, `-` or `\`, so none can pass for an id
/// line or a section header. `None` for any other line or framing.
pub(crate) fn parse_edge_diffs<'a>(
    out: &[u8],
    children: impl ExactSizeIterator<Item = &'a Oid>,
    path: &[u8],
) -> Option<Vec<EdgeDiff>> {
    let want = children.len();
    let mut children = children;
    let mut res: Vec<EdgeDiff> = Vec::with_capacity(want);
    let mut cur: Option<Section> = None;
    let close = |cur: &mut Option<Section>, res: &mut Vec<EdgeDiff>| -> Option<()> {
        let Some(s) = cur.take() else {
            return Some(());
        };
        let edge = res.last_mut()?;
        if s.new_ours {
            *edge = match edge {
                EdgeDiff::Same if s.new_file => EdgeDiff::Added,
                EdgeDiff::Same => EdgeDiff::Hunks(s.hunks),
                _ => EdgeDiff::Unknown,
            };
        } else if s.old_ours {
            *edge = EdgeDiff::Unknown;
        }
        Some(())
    };
    let body = match out.strip_suffix(b"\n") {
        Some(b) => b,
        None if out.is_empty() && want == 0 => return Some(res),
        None => return None,
    };
    for l in body.split(|&b| b == b'\n') {
        let in_hunks = cur.as_ref().is_some_and(|s| !s.hunks.is_empty());
        if in_hunks && matches!(l.first(), Some(b'+' | b'-' | b'\\')) {
            continue;
        }
        if l.is_empty() {
            // Git's separators. Never content, which has its prefix.
            continue;
        }
        if let Some(h) = l.strip_prefix(b"@@ -") {
            let h = Hunk::from_header(super::parse_hunk_header(h)?)?;
            let s = cur.as_mut()?;
            // In order, as the sweeps need them.
            if s.hunks
                .last()
                .is_some_and(|l| h.p.s < l.p.e || h.t.s < l.t.e)
            {
                return None;
            }
            s.hunks.push(h);
        } else if l.starts_with(b"diff --git ") {
            close(&mut cur, &mut res)?;
            res.last()?;
            cur = Some(Section::default());
        } else if let Some(id) = Oid::from_bytes(l) {
            close(&mut cur, &mut res)?;
            if children.next() != Some(&id) {
                return None;
            }
            res.push(EdgeDiff::Same);
        } else {
            let s = cur.as_mut().filter(|s| s.hunks.is_empty())?;
            if l.starts_with(b"new file mode ") {
                s.new_file = true;
            } else if let Some(name) = l.strip_prefix(b"--- ") {
                s.old_ours = matches!(named(name, b"a/", path)?, Named::Ours);
            } else if let Some(name) = l.strip_prefix(b"+++ ") {
                s.new_ours = matches!(named(name, b"b/", path)?, Named::Ours);
            } else if ![
                &b"index "[..],
                b"deleted file mode ",
                b"old mode ",
                b"new mode ",
            ]
            .iter()
            .any(|p| l.starts_with(p))
            {
                return None;
            }
        }
    }
    close(&mut cur, &mut res)?;
    (res.len() == want).then_some(res)
}

#[cfg(test)]
mod tests {
    use super::*;

    const A: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
    const B: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";

    fn h(old_start: u32, old_len: u32, new_start: u32, new_len: u32) -> Hunk {
        Hunk::from_header(LineRange {
            old_start,
            old_len,
            new_start,
            new_len,
        })
        .unwrap()
    }

    fn set(v: &[(u32, u32)]) -> RangeSet {
        let mut r = RangeSet::default();
        for &(s, e) in v {
            r.push(Iv { s, e });
        }
        r
    }

    fn map(rs: &RangeSet, hunks: &[Hunk]) -> (Vec<Hunk>, RangeSet) {
        let t = touched(rs, hunks);
        let m = map_across(rs, hunks, &t).unwrap();
        (t, m)
    }

    #[test]
    fn sets_merge_overlapping_and_adjacent() {
        let m = |a: &[(u32, u32)], b: &[(u32, u32)]| RangeSet::merged(&set(a).0, &set(b).0);
        assert_eq!(m(&[(0, 2), (4, 6)], &[(2, 3)]), set(&[(0, 3), (4, 6)]));
        assert_eq!(m(&[(0, 3)], &[(1, 2), (3, 5)]).0, [Iv { s: 0, e: 5 }]);
        assert!(set(&[(2, 2)]).is_empty());
        // One interval left of many holds no room for the others.
        let many: Vec<(u32, u32)> = (0..1000).map(|i| (2 * i, 2 * i + 1)).collect();
        let one = m(&[(0, 2000)], &many);
        assert_eq!(one, set(&[(0, 2000)]));
        assert!(one.0.capacity() < 100, "{}", one.0.capacity());
    }

    #[test]
    fn maps_as_git_line_log() {
        // `log -L4,14` over a commit that deleted old line 7 lists
        // `@@ -4,12 +4,11 @@` (observed on git 2.56.1).
        let rs = RangeSet::single(3, 14);
        let (t, parent) = map(&rs, &[h(7, 1, 6, 0)]);
        assert_eq!(t.len(), 1);
        assert_eq!(parent, set(&[(3, 15)]));
        let r = row_ranges(&rs, &t);
        assert_eq!(
            (r[0].old_start, r[0].old_len, r[0].new_start, r[0].new_len),
            (4, 12, 4, 11)
        );
        // A pure deletion touches only between two lines of the set.
        let (t, _) = map(&RangeSet::single(3, 5), &[h(4, 1, 3, 0)]);
        assert!(t.is_empty(), "deletion before the first line");
        let (t, p) = map(&RangeSet::single(3, 5), &[h(5, 1, 4, 0)]);
        assert_eq!(t.len(), 1);
        assert_eq!(p, set(&[(3, 6)]));
        // An insertion above the set moves it.
        let (t, p) = map(&rs, &[h(1, 0, 2, 2)]);
        assert!(t.is_empty());
        assert_eq!(p, set(&[(1, 12)]));
    }

    /// The linear sweeps against the definition, line by line: a line of
    /// the child outside every hunk moves to its parent line, and a hunk
    /// that holds a line of the set (or, empty, falls between two of them)
    /// brings in its whole old side.
    #[test]
    fn sweeps_match_the_definition_line_by_line() {
        use std::collections::BTreeSet;
        let mut x = 0x9e37_79b9_7f4a_7c15u64;
        let mut rnd = |n: u64| {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            (x % n) as u32
        };
        for _ in 0..20_000 {
            let mut rs = RangeSet::default();
            let mut at = rnd(4);
            for _ in 0..rnd(4) + 1 {
                let e = at + 1 + rnd(5);
                rs.push(Iv { s: at, e });
                at = e + 1 + rnd(4);
            }
            let (mut p, mut t) = (rnd(3), 0);
            t += p;
            let mut hunks = Vec::new();
            for _ in 0..rnd(6) {
                let (dp, dt) = (rnd(4), rnd(4));
                if dp + dt > 0 {
                    hunks.push(Hunk {
                        p: Iv { s: p, e: p + dp },
                        t: Iv { s: t, e: t + dt },
                    });
                }
                let gap = 1 + rnd(4);
                (p, t) = (p + dp + gap, t + dt + gap);
            }
            let has = |l: u32| rs.0.iter().any(|r| r.s <= l && l < r.e);
            let mut want_t = Vec::new();
            let mut want: BTreeSet<u32> = BTreeSet::new();
            for h in &hunks {
                let hit = if h.t.s == h.t.e {
                    h.t.s > 0 && has(h.t.s - 1) && has(h.t.s)
                } else {
                    (h.t.s..h.t.e).any(has)
                };
                if hit {
                    want_t.push(*h);
                    want.extend(h.p.s..h.p.e);
                }
            }
            for l in 0..200u32 {
                if has(l) && !hunks.iter().any(|h| h.t.s <= l && l < h.t.e) {
                    let d: i64 = hunks
                        .iter()
                        .filter(|h| h.t.e <= l)
                        .map(|h| i64::from(h.p.e - h.p.s) - i64::from(h.t.e - h.t.s))
                        .sum();
                    want.insert(u32::try_from(i64::from(l) + d).unwrap());
                }
            }
            let (t, m) = map(&rs, &hunks);
            assert_eq!(t, want_t, "{rs:?} {hunks:?}");
            let got: BTreeSet<u32> = m.0.iter().flat_map(|r| r.s..r.e).collect();
            assert_eq!(got, want, "{rs:?} {hunks:?}");
            assert!(m.0.windows(2).all(|w| w[0].e < w[1].s), "{m:?}");
        }
    }

    /// Many hunks against many ranges: linear, so it ends at once. The
    /// product of the two would be 10^11 steps.
    #[test]
    fn many_hunks_and_ranges_are_one_sweep() {
        const N: u32 = 300_000;
        let hunks: Vec<Hunk> = (0..N).map(|i| h(4 * i + 1, 1, 4 * i + 1, 1)).collect();
        let v: Vec<(u32, u32)> = (0..N).map(|i| (4 * i, 4 * i + 2)).collect();
        let rs = set(&v);
        let (t, m) = map(&rs, &hunks);
        assert_eq!(t.len(), N as usize);
        assert_eq!(m, rs);
        assert_eq!(row_ranges(&rs, &t).len(), N as usize);
    }

    #[test]
    fn root_ranges_have_an_empty_parent() {
        let rs = set(&[(1, 3), (10, 12)]);
        let r = row_ranges(&rs, &[Hunk::all_new(&rs)]);
        assert_eq!(r.len(), 2);
        assert_eq!((r[0].old_start, r[0].old_len, r[0].new_start), (0, 0, 2));
        assert_eq!((r[1].old_start, r[1].old_len, r[1].new_start), (0, 0, 11));
    }

    #[test]
    fn graph_wants_every_parent_listed_later() {
        let g = Graph::parse(format!("{A} {B}\n{B}\n").as_bytes()).unwrap();
        assert_eq!(g.edges(), 1);
        assert_eq!(g.edge(0).1.as_str(), B);
        for bad in [
            String::new(),
            format!("{A} {B}\n"),
            format!("{B}\n{A} {B}\n"),
            format!("{A}\n{A}\n"),
            format!("{A} {}\n{B}\n", &B[..12]),
            format!("{A}  {B}\n{B}\n"),
        ] {
            assert!(Graph::parse(bad.as_bytes()).is_none(), "{bad:?}");
        }
    }

    fn diffs(out: &str, n: usize, path: &str) -> Option<Vec<EdgeDiff>> {
        let c = vec![Oid::parse(A).unwrap(); n];
        parse_edge_diffs(out.as_bytes(), c.iter(), path.as_bytes())
    }

    #[test]
    fn edge_diff_stream_frames_by_edge() {
        let out = format!(
            "{A}\ndiff --git a/f b/f\nindex 1..2 100644\n--- a/f\n+++ b/f\n\
             @@ -3 +3,3 @@ ctx\n-x\n+--- a/f\n+{A}\n+\n\
             {A}\n\
             {A}\ndiff --git a/f/x b/f/x\ndeleted file mode 100644\nindex 1..0\n\
             --- a/f/x\n+++ /dev/null\n@@ -1 +0,0 @@\n-q\n\
             diff --git a/f b/f\nnew file mode 100644\nindex 0..1\n--- /dev/null\n\
             +++ b/f\n@@ -0,0 +1 @@\n+q\n\\ No newline at end of file\n"
        );
        assert_eq!(
            diffs(&out, 3, "f").unwrap(),
            [
                EdgeDiff::Hunks(vec![h(3, 1, 3, 3)]),
                EdgeDiff::Same,
                EdgeDiff::Added
            ]
        );
        // More or fewer edges than asked, or a line that is not known.
        assert!(diffs(&out, 2, "f").is_none());
        assert!(diffs(&format!("{A}\n"), 2, "f").is_none());
        assert!(diffs(&format!("{B}\n"), 1, "f").is_none());
        assert!(diffs("", 1, "f").is_none());
        let bin = format!("{A}\ndiff --git a/f b/f\nBinary files a/f and b/f differ\n");
        assert!(diffs(&bin, 1, "f").is_none());
        // Hunks out of order.
        let bad = format!(
            "{A}\ndiff --git a/f b/f\n--- a/f\n+++ b/f\n@@ -5 +5 @@\n-a\n+b\n@@ -3 +3 @@\n-a\n+b\n"
        );
        assert!(diffs(&bad, 1, "f").is_none());
    }

    /// Git ends a name that has a space with a TAB, quoted or not. A name
    /// that is not the file's is never read as "the file is the same".
    #[test]
    fn edge_diff_names_are_read_or_refused() {
        let out = |old: &str, new: &str| {
            format!(
                "{A}\ndiff --git x y\nindex 1..2 100644\n--- {old}\n+++ {new}\n@@ -1 +1 @@\n-a\n+b\n"
            )
        };
        let hunk = [EdgeDiff::Hunks(vec![h(1, 1, 1, 1)])];
        let spaced = out("a/my f\t", "b/my f\t");
        assert_eq!(diffs(&spaced, 1, "my f").unwrap(), hunk);
        let quoted = out("\"a/\\303\\251 f\"\t", "\"b/\\303\\251 f\"\t");
        assert_eq!(diffs(&quoted, 1, "\u{e9} f").unwrap(), hunk);
        assert!(diffs(&out("a/g", "b/g"), 1, "f").is_none());
        assert!(diffs(&out("a/fg", "b/fg"), 1, "f").is_none());
    }

    /// The graph of `levels` diamonds (a merge, its two parents, then the
    /// next merge) above a line of `n` commits, the last of them the root.
    fn diamonds(levels: u32, n: u32) -> String {
        let id = |i: u32| format!("{i:040x}");
        let mut out = String::new();
        for l in 0..levels {
            let (m, a, b, next) = (3 * l, 3 * l + 1, 3 * l + 2, 3 * l + 3);
            out += &format!("{} {} {}\n", id(m), id(a), id(b));
            out += &format!("{} {}\n{} {}\n", id(a), id(next), id(b), id(next));
        }
        for i in 3 * levels..3 * levels + n - 1 {
            out += &format!("{} {}\n", id(i), id(i + 1));
        }
        out + &format!("{}\n", id(3 * levels + n - 1))
    }

    /// Repeated diamonds, each side of which shifts the lines differently,
    /// double the live intervals. Past [`MAX_LIVE`] the walk fails; it does
    /// not go on with fewer.
    #[test]
    fn live_intervals_are_capped() {
        let run = |levels: u32| {
            let g = Graph::parse(diamonds(levels, 1).as_bytes()).unwrap();
            // Edges per level: to `a`, to `b`, from `a`, from `b`.
            walk(&g, 1, 1, |i| {
                Some(if i % 4 == 1 {
                    // The child lacks lines the parent has above the set.
                    EdgeDiff::Hunks(vec![h(1, 2 << (i / 4), 0, 0)])
                } else {
                    EdgeDiff::Same
                })
            })
        };
        let rows = run(10).unwrap();
        assert_eq!(rows.len(), 1, "the root alone adds the lines");
        assert_eq!(rows[0].ranges.len(), 1 << 10);
        assert!(run(23).is_none());
    }

    /// [`MAX_LIVE`] on its own. The last commit is a merge of two parents
    /// without the file: it ends every interval and its row has no ranges,
    /// so [`MAX_KEPT`] never counts one.
    #[test]
    fn live_intervals_are_capped_when_no_row_keeps_them() {
        let run = |levels: u32| {
            let (a, b) = ("e".repeat(40), "f".repeat(40));
            let graph = diamonds(levels, 1);
            let graph = format!("{} {a} {b}\n{a}\n{b}\n", graph.trim_end());
            let g = Graph::parse(graph.as_bytes()).unwrap();
            walk(&g, 1, 1, |i| {
                Some(match u32::try_from(i).unwrap() {
                    i if i >= 4 * levels => EdgeDiff::Added,
                    i if i % 4 == 1 => EdgeDiff::Hunks(vec![h(1, 2 << (i / 4), 0, 0)]),
                    _ => EdgeDiff::Same,
                })
            })
        };
        // Exactly the cap, then twice it.
        let levels = MAX_LIVE.ilog2();
        assert_eq!(1 << levels, MAX_LIVE);
        let rows = run(levels).unwrap();
        assert_eq!(rows.len(), 1);
        assert!(rows[0].ranges.is_empty());
        assert!(run(levels + 1).is_none());
    }

    /// The ranges the rows keep are capped too. Ten diamonds make 1024 live
    /// intervals, far below [`MAX_LIVE`], and each commit below them changes
    /// every one: a row of 1024 ranges per commit.
    #[test]
    fn kept_ranges_are_capped() {
        const LEVELS: u32 = 10;
        const PER_ROW: u32 = 1 << LEVELS;
        let every: Vec<Hunk> = (0..PER_ROW)
            .map(|k| h(2 * k + 1, 1, 2 * k + 1, 1))
            .collect();
        // `n` commits below the diamonds, the last of them the root.
        let run = |n: u32| {
            let g = Graph::parse(diamonds(LEVELS, n).as_bytes()).unwrap();
            walk(&g, 1, 1, |i| {
                Some(match u32::try_from(i).unwrap() {
                    i if i >= 4 * LEVELS => EdgeDiff::Hunks(every.clone()),
                    i if i % 4 == 1 => EdgeDiff::Hunks(vec![h(1, 2 << (i / 4), 0, 0)]),
                    _ => EdgeDiff::Same,
                })
            })
        };
        let fit = u32::try_from(MAX_KEPT).unwrap() / PER_ROW;
        let rows = run(fit).unwrap();
        assert_eq!(rows.iter().map(|r| r.ranges.len()).sum::<usize>(), MAX_KEPT);
        assert!(run(fit + 1).is_none());
    }

    #[test]
    fn a_change_of_type_is_unknown() {
        let out = format!(
            "{A}\ndiff --git a/f b/f\ndeleted file mode 120000\nindex 1..0\n--- a/f\n\
             +++ /dev/null\n@@ -1 +0,0 @@\n-t\n\\ No newline at end of file\n\
             diff --git a/f b/f\nnew file mode 100644\nindex 0..1\n--- /dev/null\n\
             +++ b/f\n@@ -0,0 +1 @@\n+q\n"
        );
        assert_eq!(diffs(&out, 1, "f").unwrap(), [EdgeDiff::Unknown]);
        let g = Graph::parse(format!("{A} {B}\n{B}\n").as_bytes()).unwrap();
        assert!(walk(&g, 1, 1, |_| Some(EdgeDiff::Unknown)).is_none());
    }
}
