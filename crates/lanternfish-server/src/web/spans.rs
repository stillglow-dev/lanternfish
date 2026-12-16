//! Match spans for the search page (design `web-ui.md` §4.1, OD9).
//!
//! `search_code` returns line text without offsets. The page compiles the
//! same arguments it sent (`search_code::compile`, pure), takes each
//! positive content atom, builds its effective regex under the admission
//! limits (`REGEX_SIZE_LIMIT`, `REGEX_DFA_SIZE_LIMIT`), and finds the
//! non-overlapping matches in each shown line. Spans of all atoms are
//! merged and widened to character boundaries.
//!
//! - **On the raw text.** Spans are byte ranges of the line as the tool
//!   returned it. The writer applies the escaping and the control and
//!   bidirectional placeholders to each segment afterwards, so a
//!   placeholder never shifts a span (§13 A13).
//! - **Decoration only.** A span is a function of the caller's own query
//!   and the returned text; a line with no span (the match lay past the
//!   line cut, or lossy UTF-8 changed the bytes) is still shown. Nothing
//!   here filters, reorders or adds a row, and the work is proportional to
//!   the returned lines.

use regex::bytes::{Regex, RegexBuilder};
use serde_json::Value;

use crate::admission::{REGEX_DFA_SIZE_LIMIT, REGEX_SIZE_LIMIT};
use crate::search_code::{Mode, SearchCodeArgs, compile};

/// The positive content atoms of one search, compiled.
#[derive(Debug, Clone)]
pub struct Matcher {
    atoms: Vec<Regex>,
}

impl Matcher {
    /// The matcher for `search_code` arguments, or `None` when they do not
    /// compile, are not `matches` mode, or an atom's regex is over the
    /// limits (no highlighting then; the rows are unchanged).
    pub fn for_search(args: &Value) -> Option<Matcher> {
        let a: SearchCodeArgs = serde_json::from_value(args.clone()).ok()?;
        let c = compile(&a).ok()?;
        if c.mode != Mode::Matches {
            return None;
        }
        let p = &c.program;
        let mut atoms = Vec::new();
        for (i, q) in p.atoms().iter().enumerate() {
            if !p.is_positive(i) {
                continue;
            }
            let rx = RegexBuilder::new(&q.effective_regex())
                .size_limit(REGEX_SIZE_LIMIT)
                .dfa_size_limit(REGEX_DFA_SIZE_LIMIT)
                .build()
                .ok()?;
            atoms.push(rx);
        }
        Some(Matcher { atoms })
    }

    /// The match spans of `line`: sorted, disjoint, non-empty byte ranges
    /// on character boundaries.
    pub fn spans(&self, line: &str) -> Vec<(usize, usize)> {
        let b = line.as_bytes();
        let mut all: Vec<(usize, usize)> = Vec::new();
        for rx in &self.atoms {
            for m in rx.find_iter(b) {
                if m.start() < m.end() {
                    all.push(widen(line, m.start(), m.end()));
                }
            }
        }
        merge(all)
    }
}

/// Widen `[s, e)` to the character boundaries around it.
fn widen(line: &str, mut s: usize, mut e: usize) -> (usize, usize) {
    while s > 0 && !line.is_char_boundary(s) {
        s -= 1;
    }
    while e < line.len() && !line.is_char_boundary(e) {
        e += 1;
    }
    (s, e)
}

/// Sort and merge overlapping or touching spans.
pub fn merge(mut v: Vec<(usize, usize)>) -> Vec<(usize, usize)> {
    v.sort_unstable();
    let mut out: Vec<(usize, usize)> = Vec::with_capacity(v.len());
    for (s, e) in v {
        match out.last_mut() {
            Some(last) if s <= last.1 => last.1 = last.1.max(e),
            _ => out.push((s, e)),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn m(q: &str) -> Matcher {
        Matcher::for_search(&json!({"query": q, "syntax": "zoekt"})).unwrap()
    }

    #[test]
    fn spans_of_positive_atoms_only() {
        let s = m("foo -bar");
        assert_eq!(s.spans("foo bar foo"), vec![(0, 3), (8, 11)]);
        let s = m("foo or ba.");
        assert_eq!(s.spans("xfoobaz"), vec![(1, 7)], "touching spans merge");
        let s = m("case:no FOO");
        assert_eq!(s.spans("a Foo b"), vec![(2, 5)]);
        assert!(m("zzz").spans("abc").is_empty());
    }

    #[test]
    fn spans_widen_to_char_boundaries() {
        // `(?-u)` regexes match bytes: `.` can match the first byte of a
        // multi-byte character. The span covers the whole character.
        let s = m("a.");
        let line = "xaé";
        let sp = s.spans(line);
        assert_eq!(sp, vec![(1, 4)]);
        for (a, b) in sp {
            assert!(line.is_char_boundary(a) && line.is_char_boundary(b));
        }
    }

    #[test]
    fn no_matcher_outside_matches_mode() {
        assert!(
            Matcher::for_search(&json!({"query": "select:file x", "syntax": "zoekt"})).is_none()
        );
        assert!(Matcher::for_search(&json!({"query": "(", "syntax": "zoekt"})).is_none());
    }
}
