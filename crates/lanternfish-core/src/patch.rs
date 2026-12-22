//! In-process unified diffs for `compare_revisions` with `patch: true`
//! (p5-server design §17.5), and the one diff implementation history uses
//! in the product and in its oracle (history design §3.1, I-M3). Moved
//! here from `lanternfish-server` unchanged; the server re-exports it.
//!
//! Patches are computed here from the two blobs' bytes, never by `git
//! diff`, so repo attributes, textconv and external diff drivers cannot
//! apply. The line diff is Myers' greedy O((N+M)·D) algorithm (from the
//! 1986 paper) after trimming the common prefix and suffix, bounded at
//! [`MAX_EDITS`] edits [T]: past it, the changed middle is reported as one
//! delete-all / insert-all block. That is still a correct patch (it applies
//! and reproduces the new side), only not a minimal one, and it bounds
//! memory at about `MAX_EDITS²` integers.
//!
//! Lines are split at `\n` and keep it, so a missing final newline is a
//! difference (`\ No newline at end of file`, as git prints it).

/// Edits past which the middle is one replace block [T].
pub const MAX_EDITS: usize = 1024;

/// One line operation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Op {
    /// `old[i] == new[j]`.
    Equal(usize, usize),
    /// `old[i]` removed.
    Delete(usize),
    /// `new[j]` added.
    Insert(usize),
}

/// How many entries [`lines`] returns for `b`, without allocating.
pub fn line_count(b: &[u8]) -> usize {
    let nl = b.iter().filter(|&&c| c == b'\n').count();
    nl + usize::from(b.last().is_some_and(|&c| c != b'\n'))
}

/// Lines of `b`, each with its `\n` (the last may lack one).
pub fn lines(b: &[u8]) -> Vec<&[u8]> {
    b.split_inclusive(|&c| c == b'\n').collect()
}

/// An edit script turning `a` into `b`: minimal when it needs at most
/// `max_edits` inserts and deletes after the common prefix and suffix,
/// else a valid non-minimal one.
pub fn diff_lines(a: &[&[u8]], b: &[&[u8]], max_edits: usize) -> Vec<Op> {
    let pre = a.iter().zip(b).take_while(|(x, y)| x == y).count();
    let suf = a[pre..]
        .iter()
        .rev()
        .zip(b[pre..].iter().rev())
        .take_while(|(x, y)| x == y)
        .count();
    let (am, bm) = (&a[pre..a.len() - suf], &b[pre..b.len() - suf]);
    let mut ops: Vec<Op> = (0..pre).map(|i| Op::Equal(i, i)).collect();
    match myers(am, bm, max_edits) {
        Some(mid) => ops.extend(mid.into_iter().map(|o| match o {
            Op::Equal(i, j) => Op::Equal(i + pre, j + pre),
            Op::Delete(i) => Op::Delete(i + pre),
            Op::Insert(j) => Op::Insert(j + pre),
        })),
        None => {
            ops.extend((0..am.len()).map(|i| Op::Delete(i + pre)));
            ops.extend((0..bm.len()).map(|j| Op::Insert(j + pre)));
        }
    }
    let (ae, be) = (a.len() - suf, b.len() - suf);
    ops.extend((0..suf).map(|i| Op::Equal(ae + i, be + i)));
    ops
}

/// Myers' forward greedy search with the per-`d` frontier kept for the
/// backtrack. `None` if more than `dmax` edits are needed.
fn myers(a: &[&[u8]], b: &[&[u8]], dmax: usize) -> Option<Vec<Op>> {
    let (n, m) = (a.len() as isize, b.len() as isize);
    if n == 0 && m == 0 {
        return Some(Vec::new());
    }
    let max = (n + m) as usize;
    let dmax = dmax.min(max) as isize;
    let off = dmax + 1;
    let mut v = vec![0isize; (2 * off + 1) as usize];
    // trace[d][k + d] = furthest x on diagonal k after d edits.
    let mut trace: Vec<Vec<isize>> = Vec::new();
    let mut found = None;
    'outer: for d in 0..=dmax {
        let mut k = -d;
        while k <= d {
            let at = |k: isize| (k + off) as usize;
            let mut x = if k == -d || (k != d && v[at(k - 1)] < v[at(k + 1)]) {
                v[at(k + 1)]
            } else {
                v[at(k - 1)] + 1
            };
            let mut y = x - k;
            while x < n && y < m && a[x as usize] == b[y as usize] {
                x += 1;
                y += 1;
            }
            v[at(k)] = x;
            if x >= n && y >= m {
                trace.push(v[(off - d) as usize..=(off + d) as usize].to_vec());
                found = Some(d);
                break 'outer;
            }
            k += 2;
        }
        trace.push(v[(off - d) as usize..=(off + d) as usize].to_vec());
    }
    let dfound = found?;
    let get = |d: isize, k: isize| trace[d as usize][(k + d) as usize];
    let mut ops = Vec::new();
    let (mut x, mut y) = (n, m);
    for d in (1..=dfound).rev() {
        let k = x - y;
        let down = k == -d || (k != d && get(d - 1, k - 1) < get(d - 1, k + 1));
        let pk = if down { k + 1 } else { k - 1 };
        let px = get(d - 1, pk);
        let py = px - pk;
        let (mx, my) = if down { (px, py + 1) } else { (px + 1, py) };
        while x > mx && y > my {
            x -= 1;
            y -= 1;
            ops.push(Op::Equal(x as usize, y as usize));
        }
        if down {
            ops.push(Op::Insert(py as usize));
        } else {
            ops.push(Op::Delete(px as usize));
        }
        x = px;
        y = py;
    }
    while x > 0 && y > 0 {
        x -= 1;
        y -= 1;
        ops.push(Op::Equal(x as usize, y as usize));
    }
    debug_assert!(x == 0 && y == 0);
    ops.reverse();
    Some(ops)
}

/// A rendered patch.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Patch {
    /// Unified diff text (`@@` hunks only, no file header), lossy UTF-8,
    /// at most `max_lines` lines.
    pub text: String,
    /// Patch lines left out past `max_lines`.
    pub cut_lines: u64,
    /// Patch lines whose text was cut at the line byte budget.
    pub cut_line_bytes: u64,
    /// A line of `text` is not the file's own bytes ([`crate::is_lossy`]).
    pub lossy: bool,
}

const NO_NEWLINE: &str = "\\ No newline at end of file";

fn range(start: usize, len: usize) -> String {
    // Unified-diff convention: an empty range names the line before it.
    let s = if len == 0 { start } else { start + 1 };
    if len == 1 {
        format!("{s}")
    } else {
        format!("{s},{len}")
    }
}

/// A unified diff from `old` to `new` with `context` lines of context,
/// cut at `max_lines` patch lines; each line's text is cut at
/// `line_bytes` bytes (at a character boundary).
pub fn unified(
    old: &[u8],
    new: &[u8],
    context: usize,
    max_lines: usize,
    line_bytes: usize,
) -> Patch {
    let (a, b) = (lines(old), lines(new));
    let ops = diff_lines(&a, &b, MAX_EDITS);
    // Hunks: maximal runs of ops whose changes are within 2·context of
    // each other, padded with context.
    let changed: Vec<usize> = ops
        .iter()
        .enumerate()
        .filter(|(_, o)| !matches!(o, Op::Equal(..)))
        .map(|(i, _)| i)
        .collect();
    let mut hunks: Vec<(usize, usize)> = Vec::new();
    for &i in &changed {
        let lo = i.saturating_sub(context);
        let hi = (i + context + 1).min(ops.len());
        match hunks.last_mut() {
            Some(h) if lo <= h.1 => h.1 = hi,
            _ => hunks.push((lo, hi)),
        }
    }
    // Only the first `max_lines` patch lines are formatted; the rest are
    // counted (`total`), so memory is bounded by `max_lines`, not by the
    // file (review LOW).
    let mut out: Vec<String> = Vec::new();
    let mut total = 0usize;
    let mut cut_line_bytes = 0u64;
    let mut any_lossy = false;
    let mut push = |out: &mut Vec<String>, total: &mut usize, prefix: char, l: &[u8]| {
        let (body, nl) = match l.strip_suffix(b"\n") {
            Some(x) => (x, true),
            None => (l, false),
        };
        // Borrowed for valid UTF-8: no allocation for a line not shown.
        let lossy = String::from_utf8_lossy(body);
        let cut = lossy.len() > line_bytes;
        if cut {
            cut_line_bytes += 1;
        }
        *total += 1;
        if out.len() < max_lines {
            let mut t = lossy.into_owned();
            if cut {
                let mut end = line_bytes;
                while !t.is_char_boundary(end) {
                    end -= 1;
                }
                t.truncate(end);
            }
            any_lossy |= crate::is_lossy(body, &t);
            out.push(format!("{prefix}{t}"));
        }
        if !nl {
            *total += 1;
            if out.len() < max_lines {
                out.push(NO_NEWLINE.to_string());
            }
        }
    };
    for (lo, hi) in hunks {
        // The first old / new line of the hunk, 0-based.
        let (mut os, mut ns) = (None, None);
        let (mut ol, mut nl) = (0usize, 0usize);
        for o in &ops[lo..hi] {
            match *o {
                Op::Equal(i, j) => {
                    os.get_or_insert(i);
                    ns.get_or_insert(j);
                    ol += 1;
                    nl += 1;
                }
                Op::Delete(i) => {
                    os.get_or_insert(i);
                    ol += 1;
                }
                Op::Insert(j) => {
                    ns.get_or_insert(j);
                    nl += 1;
                }
            }
        }
        // A side with no line in the hunk starts where the other side's
        // position maps to: count the ops before the hunk.
        let before = &ops[..lo];
        let a_before = before
            .iter()
            .filter(|o| !matches!(o, Op::Insert(_)))
            .count();
        let b_before = before
            .iter()
            .filter(|o| !matches!(o, Op::Delete(_)))
            .count();
        total += 1;
        if out.len() < max_lines {
            out.push(format!(
                "@@ -{} +{} @@",
                range(os.unwrap_or(a_before), ol),
                range(ns.unwrap_or(b_before), nl)
            ));
        }
        for o in &ops[lo..hi] {
            match *o {
                Op::Equal(i, _) => push(&mut out, &mut total, ' ', a[i]),
                Op::Delete(i) => push(&mut out, &mut total, '-', a[i]),
                Op::Insert(j) => push(&mut out, &mut total, '+', b[j]),
            }
        }
    }
    let cut_lines = total.saturating_sub(max_lines) as u64;
    let mut text = out.join("\n");
    if !text.is_empty() {
        text.push('\n');
    }
    Patch {
        text,
        cut_lines,
        cut_line_bytes,
        lossy: any_lossy,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn line_count_is_the_number_of_lines() {
        for b in [
            &b""[..],
            b"\n",
            b"a",
            b"a\n",
            b"a\nb",
            b"a\nb\n",
            b"\n\n\n",
            b"x\n\ny",
        ] {
            assert_eq!(line_count(b), lines(b).len(), "{b:?}");
        }
    }

    /// Only `max_lines` patch lines are rendered; the counts are those of
    /// the whole patch.
    #[test]
    fn rendering_stops_at_max_lines_and_counts_the_rest() {
        let old: String = (0..50).map(|i| format!("o{i}\n")).collect();
        let new: String = (0..50).map(|i| format!("n{i}\n")).collect();
        let full = unified(old.as_bytes(), new.as_bytes(), 3, usize::MAX, 1);
        let cut = unified(old.as_bytes(), new.as_bytes(), 3, 7, 1);
        let full_lines: Vec<&str> = full.text.lines().collect();
        assert_eq!(cut.text.lines().collect::<Vec<_>>(), full_lines[..7]);
        assert_eq!(cut.cut_lines as usize, full_lines.len() - 7);
        assert_eq!(cut.cut_line_bytes, full.cut_line_bytes);
    }

    /// `lossy` is about the lines rendered, as rendered: not one past
    /// `max_lines`, not a byte past the line cut, not a real U+FFFD.
    #[test]
    fn lossy_is_about_the_shown_text() {
        let new = b"abc\xe9\nplain\n";
        assert!(unified(b"", new, 3, 10, 100).lossy);
        assert!(!unified(b"", new, 3, 10, 3).lossy);
        assert!(!unified(b"", new, 3, 1, 100).lossy);
        assert!(!unified(b"", "a \u{FFFD}\n".as_bytes(), 3, 10, 100).lossy);
        // A real one before the invalid byte, and a cut sequence.
        assert!(unified(b"", b"\xef\xbf\xbd\xe9\n", 3, 10, 100).lossy);
        assert!(unified(b"", b"a\xef\xbf\n", 3, 10, 100).lossy);
    }

    /// Apply `ops` to `a`, checking every `Equal`.
    fn apply_ops<'x>(a: &[&'x [u8]], b: &[&'x [u8]], ops: &[Op]) -> Vec<&'x [u8]> {
        let (mut i, mut j) = (0, 0);
        let mut out = Vec::new();
        for o in ops {
            match *o {
                Op::Equal(x, y) => {
                    assert_eq!((x, y), (i, j));
                    assert_eq!(a[x], b[y]);
                    out.push(a[x]);
                    i += 1;
                    j += 1;
                }
                Op::Delete(x) => {
                    assert_eq!(x, i);
                    i += 1;
                }
                Op::Insert(y) => {
                    assert_eq!(y, j);
                    out.push(b[y]);
                    j += 1;
                }
            }
        }
        assert_eq!((i, j), (a.len(), b.len()));
        out
    }

    fn lcs(a: &[&[u8]], b: &[&[u8]]) -> usize {
        let mut t = vec![vec![0usize; b.len() + 1]; a.len() + 1];
        for i in (0..a.len()).rev() {
            for j in (0..b.len()).rev() {
                t[i][j] = if a[i] == b[j] {
                    t[i + 1][j + 1] + 1
                } else {
                    t[i + 1][j].max(t[i][j + 1])
                };
            }
        }
        t[0][0]
    }

    /// Apply a unified patch (as [`unified`] writes it) to `old`.
    pub(crate) fn apply(old: &[u8], patch: &str) -> Vec<u8> {
        let a = lines(old);
        let mut out: Vec<u8> = Vec::new();
        let mut pos = 0usize;
        let pl: Vec<&str> = patch.lines().collect();
        let mut i = 0;
        while i < pl.len() {
            let h = pl[i];
            assert!(h.starts_with("@@ -"), "{h}");
            let old_start: usize = h[4..].split([',', ' ']).next().unwrap().parse().unwrap();
            let old_len: usize = h[4..]
                .split(' ')
                .next()
                .unwrap()
                .split_once(',')
                .map_or(1, |(_, l)| l.parse().unwrap());
            let first = if old_len == 0 {
                old_start
            } else {
                old_start - 1
            };
            while pos < first {
                out.extend_from_slice(a[pos]);
                pos += 1;
            }
            i += 1;
            while i < pl.len() && !pl[i].starts_with("@@ ") {
                let l = pl[i];
                let nonl = pl.get(i + 1) == Some(&NO_NEWLINE);
                let body = &l[1..];
                match &l[..1] {
                    " " | "-" => {
                        let want = a[pos];
                        let w = want.strip_suffix(b"\n").unwrap_or(want);
                        assert_eq!(w, body.as_bytes());
                        assert_eq!(nonl, !want.ends_with(b"\n"));
                        if l.starts_with(' ') {
                            out.extend_from_slice(want);
                        }
                        pos += 1;
                    }
                    "+" => {
                        out.extend_from_slice(body.as_bytes());
                        if !nonl {
                            out.push(b'\n');
                        }
                    }
                    other => panic!("bad patch line {other:?}"),
                }
                i += if nonl { 2 } else { 1 };
            }
        }
        while pos < a.len() {
            out.extend_from_slice(a[pos]);
            pos += 1;
        }
        out
    }

    #[test]
    fn random_scripts_are_minimal_and_valid() {
        let mut s = 0x9e37_79b9_7f4a_7c15u64;
        let mut rnd = |n: u64| {
            s ^= s << 13;
            s ^= s >> 7;
            s ^= s << 17;
            s % n
        };
        let alphabet: [&[u8]; 4] = [b"a\n", b"b\n", b"c\n", b"d"];
        for _ in 0..3000 {
            let na = rnd(12) as usize;
            let nb = rnd(12) as usize;
            let a: Vec<&[u8]> = (0..na).map(|_| alphabet[rnd(4) as usize]).collect();
            let b: Vec<&[u8]> = (0..nb).map(|_| alphabet[rnd(4) as usize]).collect();
            let ops = diff_lines(&a, &b, MAX_EDITS);
            assert_eq!(apply_ops(&a, &b, &ops), b);
            let edits = ops.iter().filter(|o| !matches!(o, Op::Equal(..))).count();
            assert_eq!(edits, na + nb - 2 * lcs(&a, &b), "{a:?} -> {b:?}");
            // A tiny bound falls back to a valid replace block.
            let ops = diff_lines(&a, &b, 1);
            assert_eq!(apply_ops(&a, &b, &ops), b);
        }
    }

    #[test]
    fn unified_patches_apply() {
        let cases: [(&str, &str); 9] = [
            ("", ""),
            ("", "a\nb\n"),
            ("a\nb\n", ""),
            ("a\nb\nc\n", "a\nB\nc\n"),
            ("a\nb", "a\nb\n"),
            ("a\nb\n", "a\nb"),
            (
                "1\n2\n3\n4\n5\n6\n7\n8\n9\n10\n11\n12\n",
                "1\nX\n3\n4\n5\n6\n7\n8\n9\n10\nY\n12\n",
            ),
            ("x\n", "y\n"),
            ("same\n", "same\n"),
        ];
        for (o, n) in cases {
            let p = unified(o.as_bytes(), n.as_bytes(), 3, 10_000, 10_000);
            assert_eq!(p.cut_lines, 0);
            assert_eq!(
                apply(o.as_bytes(), &p.text),
                n.as_bytes(),
                "{o:?} -> {n:?}\n{}",
                p.text
            );
        }
        // Two far-apart changes are two hunks; close ones merge.
        let p = unified(
            b"1\n2\n3\n4\n5\n6\n7\n8\n9\n10\n11\n12\n",
            b"1\nX\n3\n4\n5\n6\n7\n8\n9\n10\nY\n12\n",
            3,
            10_000,
            10_000,
        );
        assert_eq!(p.text.matches("@@ ").count(), 2, "{}", p.text);
        assert!(
            p.text.starts_with("@@ -1,5 +1,5 @@\n 1\n-2\n+X\n"),
            "{}",
            p.text
        );
        let p = unified(b"a\nb\n", b"", 3, 10_000, 10_000);
        assert_eq!(p.text, "@@ -1,2 +0,0 @@\n-a\n-b\n");
        let p = unified(b"a", b"a\n", 3, 10_000, 10_000);
        assert_eq!(
            p.text,
            "@@ -1 +1 @@\n-a\n\\ No newline at end of file\n+a\n"
        );
    }

    #[test]
    fn caps_count_what_they_cut() {
        let old: String = (0..100).map(|i| format!("{i}\n")).collect();
        let new: String = (0..100).map(|i| format!("{}\n", i * 7)).collect();
        let p = unified(old.as_bytes(), new.as_bytes(), 3, 10, 10_000);
        assert_eq!(p.text.lines().count(), 10);
        assert!(p.cut_lines > 0);
        let full = unified(old.as_bytes(), new.as_bytes(), 3, 100_000, 10_000);
        assert_eq!(p.cut_lines as usize + 10, full.text.lines().count());
        let p = unified(b"", "é".repeat(10).as_bytes(), 3, 10, 3);
        assert_eq!(p.text, "@@ -0,0 +1 @@\n+é\n\\ No newline at end of file\n");
        assert_eq!(p.cut_line_bytes, 1);
    }
}
