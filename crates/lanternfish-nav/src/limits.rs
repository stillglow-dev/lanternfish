//! Parse limits (docs/design/nav.md §4.4) and the cheap pre-scans that run
//! before tree-sitter sees a byte.
//!
//! Every limit here counts work or bytes, never wall time, so a record is
//! a pure function of `(grammar, content, limits)`; the limits are part of
//! the nav scheme. The wall-clock backstop is not here: it belongs to the
//! supervisor (`WorkerConfig::backstop`) and is deliberately outside the
//! scheme (§4.4).

use std::fmt::Write as _;

use anyhow::{Context, Result, bail};

use crate::lang::Grammar;
use crate::record::Status;

/// The deterministic limits. Defaults are [T] (design §4.4, O17); the
/// parse- and node-budget defaults were set from measured densities (see
/// the "As built" notes in the design).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct NavLimits {
    /// Larger blobs are `too_large` for nav: nav's own parse limit (1 MiB),
    /// independent of the content cap (D42), which may be larger.
    pub max_file_bytes: u32,
    /// A longer line makes the blob `long_lines`.
    pub max_line_bytes: u32,
    /// Bracket (`([{`), Python indent or C preprocessor-conditional nesting
    /// deeper than this makes the blob `too_deep`.
    pub max_nesting: u32,
    /// Parse budget, in progress callbacks (tree-sitter calls back once per
    /// 100 parse operations): `parse_callbacks_floor + len / parse_bytes_per_callback`.
    pub parse_callbacks_floor: u64,
    pub parse_bytes_per_callback: u64,
    /// Tree-size budget: `nodes_floor + nodes_per_kib * len / 1024` nodes.
    pub nodes_floor: u64,
    pub nodes_per_kib: u64,
    /// `QueryCursor::set_match_limit` (in-progress matches, 1..=65536).
    pub query_match_limit: u32,
    /// Query budget, in query progress callbacks (one per 1000 work units):
    /// `query_callbacks_floor + len / query_bytes_per_callback`.
    pub query_callbacks_floor: u64,
    pub query_bytes_per_callback: u64,
    /// Sibling-scan budget: `scan_floor + scan_per_byte * len`. The query
    /// cursor scans forward over a node's later anonymous siblings for
    /// every node it visits (`ts_tree_cursor_current_status`, 0.27.2), so
    /// a long run of anonymous tokens (`))))`, an ERROR node full of
    /// punctuation) costs the square of its length, outside the query
    /// progress callback. `extract` computes that cost before querying.
    pub scan_floor: u64,
    pub scan_per_byte: u64,
}

impl Default for NavLimits {
    fn default() -> Self {
        NavLimits {
            max_file_bytes: 1 << 20,
            max_line_bytes: 64 << 10,
            max_nesting: 1024,
            parse_callbacks_floor: 1_000,
            parse_bytes_per_callback: 8,
            nodes_floor: 16_384,
            nodes_per_kib: 2_048,
            query_match_limit: 4_096,
            query_callbacks_floor: 1_000,
            query_bytes_per_callback: 8,
            scan_floor: 1 << 20,
            scan_per_byte: 16,
        }
    }
}

impl NavLimits {
    /// The parse budget for `len` bytes, in progress callbacks.
    pub fn parse_budget(&self, len: usize) -> u64 {
        self.parse_callbacks_floor + len as u64 / self.parse_bytes_per_callback.max(1)
    }

    /// The node budget for `len` bytes.
    pub fn node_budget(&self, len: usize) -> u64 {
        self.nodes_floor + self.nodes_per_kib * len as u64 / 1024
    }

    /// The query budget for `len` bytes, in query progress callbacks.
    pub fn query_budget(&self, len: usize) -> u64 {
        self.query_callbacks_floor + len as u64 / self.query_bytes_per_callback.max(1)
    }

    /// The sibling-scan budget for `len` bytes.
    pub fn scan_budget(&self, len: usize) -> u64 {
        self.scan_floor
            .saturating_add(self.scan_per_byte.saturating_mul(len as u64))
    }

    /// The canonical text form: the worker's `--limits` argument and the
    /// limits' part of the nav scheme. Field order is fixed.
    pub fn encode(&self) -> String {
        let mut s = String::new();
        for (k, v) in self.fields() {
            if !s.is_empty() {
                s.push(',');
            }
            let _ = write!(s, "{k}={v}");
        }
        s
    }

    /// Parse [`NavLimits::encode`]'s form. Every field must be present
    /// exactly once, in order.
    pub fn decode(s: &str) -> Result<NavLimits> {
        let mut l = NavLimits::default();
        let names: Vec<&str> = l.fields().iter().map(|(k, _)| *k).collect();
        let parts: Vec<&str> = s.split(',').collect();
        if parts.len() != names.len() {
            bail!("limits: expected {} fields", names.len());
        }
        let mut vals = Vec::with_capacity(parts.len());
        for (part, name) in parts.iter().zip(&names) {
            let (k, v) = part.split_once('=').context("limits: field without '='")?;
            if k != *name {
                bail!("limits: expected field {name}");
            }
            vals.push(v.parse::<u64>().context("limits: not a number")?);
        }
        let u32_of = |v: u64| u32::try_from(v).context("limits: value out of range");
        l.max_file_bytes = u32_of(vals[0])?;
        l.max_line_bytes = u32_of(vals[1])?;
        l.max_nesting = u32_of(vals[2])?;
        l.parse_callbacks_floor = vals[3];
        l.parse_bytes_per_callback = vals[4];
        l.nodes_floor = vals[5];
        l.nodes_per_kib = vals[6];
        l.query_match_limit = u32_of(vals[7])?;
        l.query_callbacks_floor = vals[8];
        l.query_bytes_per_callback = vals[9];
        l.scan_floor = vals[10];
        l.scan_per_byte = vals[11];
        l.check()?;
        Ok(l)
    }

    /// Reject values tree-sitter or the budget arithmetic cannot take.
    pub fn check(&self) -> Result<()> {
        if !(1..=65_536).contains(&self.query_match_limit) {
            bail!("limits: query_match_limit must be in 1..=65536");
        }
        if self.parse_bytes_per_callback == 0 || self.query_bytes_per_callback == 0 {
            bail!("limits: bytes per callback must be positive");
        }
        if self.nodes_per_kib > 1 << 20 {
            bail!("limits: nodes_per_kib too large");
        }
        Ok(())
    }

    fn fields(&self) -> [(&'static str, u64); 12] {
        [
            ("max_file_bytes", u64::from(self.max_file_bytes)),
            ("max_line_bytes", u64::from(self.max_line_bytes)),
            ("max_nesting", u64::from(self.max_nesting)),
            ("parse_callbacks_floor", self.parse_callbacks_floor),
            ("parse_bytes_per_callback", self.parse_bytes_per_callback),
            ("nodes_floor", self.nodes_floor),
            ("nodes_per_kib", self.nodes_per_kib),
            ("query_match_limit", u64::from(self.query_match_limit)),
            ("query_callbacks_floor", self.query_callbacks_floor),
            ("query_bytes_per_callback", self.query_bytes_per_callback),
            ("scan_floor", self.scan_floor),
            ("scan_per_byte", self.scan_per_byte),
        ]
    }
}

/// The pre-checks, in order: size, longest line, nesting. `None` means the
/// blob may be parsed. Linear in the content, no allocation beyond the
/// Python indent stack (bounded by `max_nesting + 1`).
pub fn prescan(grammar: Grammar, content: &[u8], limits: &NavLimits) -> Option<Status> {
    if content.len() as u64 > u64::from(limits.max_file_bytes) {
        return Some(Status::TooLarge);
    }
    let max_line = u64::from(limits.max_line_bytes);
    if content
        .split(|&b| b == b'\n')
        .any(|line| line.len() as u64 > max_line)
    {
        return Some(Status::LongLines);
    }
    let max = u64::from(limits.max_nesting);
    if bracket_depth(content) > max {
        return Some(Status::TooDeep);
    }
    match grammar {
        Grammar::Python if indent_depth(content, max) > max => Some(Status::TooDeep),
        Grammar::C | Grammar::Cpp if preproc_depth(content) > max => Some(Status::TooDeep),
        _ => None,
    }
}

/// The deepest `([{` nesting, counted over every byte (strings and
/// comments too: an over-approximation that can only send a blob to the
/// search tier, never hide a row). Closers below zero are ignored.
fn bracket_depth(content: &[u8]) -> u64 {
    let (mut depth, mut max) = (0u64, 0u64);
    for &b in content {
        match b {
            b'(' | b'[' | b'{' => {
                depth += 1;
                max = max.max(depth);
            }
            b')' | b']' | b'}' => depth = depth.saturating_sub(1),
            _ => {}
        }
    }
    max
}

/// Python block depth: the size of the indent stack (leading spaces and
/// tabs of each non-blank line, tab = one column; only the ordering
/// matters). Stops counting once past `max`.
fn indent_depth(content: &[u8], max: u64) -> u64 {
    let mut stack: Vec<usize> = vec![0];
    for line in content.split(|&b| b == b'\n') {
        let width = line
            .iter()
            .take_while(|&&b| b == b' ' || b == b'\t')
            .count();
        if width == line.len() || line[width] == b'#' || line[width] == b'\r' {
            continue; // blank or comment-only lines do not open blocks
        }
        while stack.last().is_some_and(|&top| top > width) {
            stack.pop();
        }
        if stack.last().is_none_or(|&top| top < width) {
            stack.push(width);
            if stack.len() as u64 - 1 > max {
                break;
            }
        }
    }
    stack.len().saturating_sub(1) as u64
}

/// C preprocessor conditional depth: `#if`, `#ifdef`, `#ifndef` open,
/// `#endif` closes (whitespace allowed around `#`).
fn preproc_depth(content: &[u8]) -> u64 {
    let (mut depth, mut max) = (0u64, 0u64);
    for line in content.split(|&b| b == b'\n') {
        let rest = trim_start(line);
        let Some(rest) = rest.strip_prefix(b"#") else {
            continue;
        };
        let rest = trim_start(rest);
        if rest.starts_with(b"if") {
            depth += 1;
            max = max.max(depth);
        } else if rest.starts_with(b"endif") {
            depth = depth.saturating_sub(1);
        }
    }
    max
}

fn trim_start(s: &[u8]) -> &[u8] {
    let n = s.iter().take_while(|&&b| b == b' ' || b == b'\t').count();
    &s[n..]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn encode_decode_round_trip() {
        let l = NavLimits::default();
        assert_eq!(NavLimits::decode(&l.encode()).unwrap(), l);
        let mut m = l;
        m.max_nesting = 7;
        m.query_match_limit = 1;
        assert_eq!(NavLimits::decode(&m.encode()).unwrap(), m);
        assert_ne!(m.encode(), l.encode());
        assert!(NavLimits::decode("").is_err());
        assert!(NavLimits::decode(&l.encode().replace("max_nesting", "x")).is_err());
        let mut bad = l;
        bad.query_match_limit = 0;
        assert!(NavLimits::decode(&bad.encode()).is_err());
    }

    #[test]
    fn prescan_limits() {
        let l = NavLimits {
            max_file_bytes: 100,
            max_line_bytes: 10,
            max_nesting: 3,
            ..NavLimits::default()
        };
        let g = Grammar::Rust;
        assert_eq!(prescan(g, &[b'a'; 101], &l), Some(Status::TooLarge));
        assert_eq!(prescan(g, b"0123456789\n", &l), None);
        assert_eq!(prescan(g, b"0123456789a\n", &l), Some(Status::LongLines));
        assert_eq!(prescan(g, b"((()))", &l), None);
        assert_eq!(prescan(g, b"(([{", &l), Some(Status::TooDeep));
        assert_eq!(
            prescan(g, b")))(((", &l),
            None,
            "closers below zero ignored"
        );
        let py = b"a\n b\n  c\n   d\n    e\n";
        assert_eq!(prescan(Grammar::Python, py, &l), Some(Status::TooDeep));
        assert_eq!(prescan(Grammar::Python, b"a\n b\n  c\n b\n", &l), None);
        assert_eq!(
            prescan(Grammar::Rust, py, &l),
            None,
            "indent is Python only"
        );
        let pp = b"#if A\n#ifdef B\n # ifndef\n#if D\n"; // each line within 10 bytes
        assert_eq!(prescan(Grammar::C, pp, &l), Some(Status::TooDeep));
        assert_eq!(prescan(Grammar::Cpp, pp, &l), Some(Status::TooDeep));
        assert_eq!(prescan(Grammar::Go, pp, &l), None);
        assert_eq!(
            prescan(Grammar::C, b"#if A\n#endif\n#if B\n#endif\n", &l),
            None
        );
    }
}
