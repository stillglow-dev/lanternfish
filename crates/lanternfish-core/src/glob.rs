//! The one canonical path glob (server design §4.4), shared by the server's
//! `scope.path` / `file:` arguments and the content rules' operator globs
//! (`docs/design/content-rules.md` §6). Moved here from the server's
//! `canon` module so that the index and the oracles, which do not depend on
//! the server, use the same matcher. `crates/lanternfish-server/tests/fuzz_canon.rs`
//! checks it against a naive reference matcher.
//!
//! Limits are in **bytes**, not characters.

use std::sync::OnceLock;

use regex::{Regex, RegexBuilder};

/// Maximum bytes of a path.
pub const MAX_PATH_LEN: usize = 4096;
/// Maximum bytes of one path segment.
pub const MAX_SEGMENT_LEN: usize = 255;
/// Maximum bytes of a glob pattern.
pub const MAX_GLOB_LEN: usize = 1024;
/// Maximum alternatives after brace expansion (the product across braces).
pub const MAX_GLOB_ALTERNATIVES: usize = 64;

/// A path or glob that breaks a canonical rule: which rule, and the
/// corrected spelling when there is exactly one.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RuleError {
    /// The rule that failed, e.g. `dot_segment` or `unbalanced_brace`.
    pub rule: &'static str,
    /// The corrected spelling, if one exists.
    pub suggestion: Option<String>,
}

impl RuleError {
    fn new(rule: &'static str) -> Self {
        RuleError {
            rule,
            suggestion: None,
        }
    }

    fn suggest(mut self, s: Option<String>) -> Self {
        self.suggestion = s;
        self
    }
}

impl std::fmt::Display for RuleError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "rule: {}", self.rule)?;
        if let Some(s) = &self.suggestion {
            write!(f, " (use `{s}`)")?;
        }
        Ok(())
    }
}

impl std::error::Error for RuleError {}

/// A C0 control or DEL.
pub fn is_ctl(b: u8) -> bool {
    b < 0x20 || b == 0x7f
}

/// The canonical rules for a non-empty repo-relative path (or one glob
/// alternative): no leading, trailing or doubled slash, no `.` or `..`
/// segment, no backslash, no control character, bounded lengths.
pub fn path_rules(s: &str) -> Result<(), RuleError> {
    let bad = |rule| Err(RuleError::new(rule));
    if s.len() > MAX_PATH_LEN {
        return bad("too_long");
    }
    if s.bytes().any(is_ctl) {
        return bad("control_char");
    }
    if s.contains('\\') {
        return bad("backslash");
    }
    let fix = || suggest_path(s);
    if s.starts_with('/') {
        return Err(RuleError::new("leading_slash").suggest(fix()));
    }
    if s.ends_with('/') {
        return Err(RuleError::new("trailing_slash").suggest(fix()));
    }
    for seg in s.split('/') {
        match seg {
            "" => return Err(RuleError::new("empty_segment").suggest(fix())),
            "." => return Err(RuleError::new("dot_segment").suggest(fix())),
            ".." => return bad("dot_dot_segment"),
            _ if seg.len() > MAX_SEGMENT_LEN => return bad("segment_too_long"),
            _ => {}
        }
    }
    Ok(())
}
/// The one obvious corrected spelling: drop leading, trailing and doubled
/// slashes and `.` segments. Never applies `..`.
fn suggest_path(s: &str) -> Option<String> {
    let segs: Vec<&str> = s
        .split('/')
        .filter(|x| !x.is_empty() && *x != ".")
        .collect();
    if segs.is_empty() || segs.contains(&"..") {
        return None;
    }
    Some(segs.join("/"))
}

// ---------------------------------------------------------------- globs

/// A path glob (§4.4): `*` within a segment, `**` any depth, `?`, `[...]`,
/// `{a,b}`. Compiled to an anchored regex over the full path; `*`, `?` and
/// classes never match `/`, and there is no dotfile special case.
#[derive(Debug, Clone)]
pub struct PathGlob {
    /// The caller's pattern.
    pub pattern: String,
    rx: Regex,
    /// The byte-level form of `rx` for [`PathGlob::may_match_raw`], built
    /// on first use (non-UTF-8 paths are rare).
    raw_src: String,
    raw_rx: OnceLock<Option<regex::bytes::Regex>>,
}

impl PathGlob {
    /// Does `path` match?
    pub fn matches(&self, path: &str) -> bool {
        self.rx.is_match(path)
    }

    /// Could the path `raw` (bytes, not necessarily UTF-8) match? For
    /// counting entries that cannot be named (`non_utf8_path`): the answer
    /// may be `true` for a path no reading would match, never `false` for
    /// one some reading would. It is `true` when:
    /// - the lossy rendering (each invalid sequence as one U+FFFD) matches;
    /// - the pattern matches the bytes with `?`, `*`, a negated class, and
    ///   a class holding a non-ASCII character also taking any single byte
    ///   of 0x80-0xFF (git's own wildmatch reads `?` as one byte);
    /// - the byte form cannot be built;
    /// - the pattern holds a non-ASCII character and `raw` is not
    ///   UTF-8 (R123 review LOW-1). The path's encoding is unknown
    ///   (`caf\xe9.txt` is `café.txt` in Latin-1; Shift-JIS and GBK reuse
    ///   ASCII bytes), so no rendering compares it with the pattern's
    ///   letters: it is counted, never guessed;
    /// - or the pattern holds `?` or a bracket class and `raw` is not
    ///   UTF-8 (R142 final B, LOW-2): such a token takes one character,
    ///   and in a double-byte encoding one character may be two bytes
    ///   whose second is ASCII (`a\x83\x41.txt` is `aア.txt` in
    ///   Shift-JIS), which neither the lossy nor the byte reading sees.
    ///   `*` needs no such rule: the byte regex's `*` takes any run of
    ///   non-`/` bytes, so it matches every concatenation a character
    ///   reading could, and no double-byte encoding has 0x2F as a trail
    ///   byte.
    pub fn may_match_raw(&self, raw: &[u8]) -> bool {
        if std::str::from_utf8(raw).is_err()
            && (!self.pattern.is_ascii() || self.pattern.contains(['?', '[']))
        {
            return true;
        }
        if self.matches(&String::from_utf8_lossy(raw)) {
            return true;
        }
        let rx = self.raw_rx.get_or_init(|| {
            regex::bytes::RegexBuilder::new(&self.raw_src)
                .size_limit(1 << 21)
                .dot_matches_new_line(true)
                .build()
                .ok()
        });
        rx.as_ref().is_none_or(|r| r.is_match(raw))
    }

    /// The regex (for `explain_query`).
    pub fn regex(&self) -> &str {
        self.rx.as_str()
    }
}

impl PartialEq for PathGlob {
    fn eq(&self, o: &Self) -> bool {
        self.pattern == o.pattern
    }
}

/// Expand `{a,b}` alternatives (nested allowed). The cap is on the product.
fn expand_braces(s: &str) -> Result<Vec<String>, &'static str> {
    // Parse into a sequence of literal runs and alternative groups.
    fn parse(
        chars: &[char],
        i: &mut usize,
        depth: usize,
    ) -> Result<Vec<Vec<String>>, &'static str> {
        // Returns a list of "alternatives at this level", each an expanded
        // set of strings. At depth 0 there is a single alternative.
        let mut alts: Vec<Vec<String>> = Vec::new();
        let mut cur: Vec<String> = vec![String::new()];
        while *i < chars.len() {
            let c = chars[*i];
            match c {
                '{' => {
                    *i += 1;
                    let inner = parse(chars, i, depth + 1)?;
                    // `inner` alternatives, each a set; their union.
                    let union: Vec<String> = inner.into_iter().flatten().collect();
                    let mut next = Vec::with_capacity(cur.len() * union.len());
                    for a in &cur {
                        for b in &union {
                            next.push(format!("{a}{b}"));
                            if next.len() > MAX_GLOB_ALTERNATIVES {
                                return Err("too_many_alternatives");
                            }
                        }
                    }
                    cur = next;
                }
                '}' if depth > 0 => {
                    *i += 1;
                    alts.push(cur);
                    return Ok(alts);
                }
                ',' if depth > 0 => {
                    *i += 1;
                    alts.push(std::mem::replace(&mut cur, vec![String::new()]));
                    let total: usize = alts.iter().map(Vec::len).sum();
                    if total > MAX_GLOB_ALTERNATIVES {
                        return Err("too_many_alternatives");
                    }
                }
                '}' => return Err("unbalanced_brace"),
                _ => {
                    for a in &mut cur {
                        a.push(c);
                    }
                    *i += 1;
                }
            }
        }
        if depth > 0 {
            return Err("unbalanced_brace");
        }
        alts.push(cur);
        Ok(alts)
    }
    let chars: Vec<char> = s.chars().collect();
    let mut i = 0;
    let out: Vec<String> = parse(&chars, &mut i, 0)?.into_iter().flatten().collect();
    if out.len() > MAX_GLOB_ALTERNATIVES {
        return Err("too_many_alternatives");
    }
    Ok(out)
}

fn class_char(c: char) -> String {
    format!("\\x{{{:x}}}", c as u32)
}

/// One byte of 0x80-0xFF in a byte-level regex ([`PathGlob::may_match_raw`]).
const HIGH_BYTE: &str = "(?-u:[\\x80-\\xFF])";

/// Translate one brace-free segment (not `**`). `raw`: the byte-level
/// form, where whatever takes one character also takes one high byte.
fn translate_segment(seg: &str, out: &mut String, raw: bool) -> Result<(), &'static str> {
    let any = if raw {
        format!("(?:[^/]|{HIGH_BYTE})")
    } else {
        "[^/]".to_string()
    };
    let chars: Vec<char> = seg.chars().collect();
    let mut i = 0;
    while i < chars.len() {
        match chars[i] {
            '*' => {
                out.push_str(&any);
                out.push('*');
                i += 1;
            }
            '?' => {
                out.push_str(&any);
                i += 1;
            }
            '[' => {
                let mut j = i + 1;
                let negated = matches!(chars.get(j), Some('!') | Some('^'));
                if negated {
                    j += 1;
                }
                let start = j;
                // A `]` right after the opening is a literal.
                if chars.get(j) == Some(&']') {
                    j += 1;
                }
                while j < chars.len() && chars[j] != ']' {
                    j += 1;
                }
                if j >= chars.len() {
                    return Err("unclosed_class");
                }
                // Segments are split on `/` first, so `body` has no `/`.
                let body = &chars[start..j];
                // Byte-level: a negated class, or one that holds a
                // non-ASCII character, also takes any high byte.
                let widen = raw && (negated || body.iter().any(|c| !c.is_ascii()));
                if widen {
                    out.push_str("(?:");
                }
                out.push('[');
                if negated {
                    out.push_str("^/");
                }
                let mut k = 0;
                while k < body.len() {
                    if k + 2 < body.len() && body[k + 1] == '-' {
                        if body[k] > body[k + 2] {
                            return Err("bad_range");
                        }
                        out.push_str(&class_char(body[k]));
                        out.push('-');
                        out.push_str(&class_char(body[k + 2]));
                        k += 3;
                    } else {
                        out.push_str(&class_char(body[k]));
                        k += 1;
                    }
                }
                out.push(']');
                if widen {
                    out.push('|');
                    out.push_str(HIGH_BYTE);
                    out.push(')');
                }
                i = j + 1;
            }
            ']' => return Err("unbalanced_bracket"),
            c => {
                out.push_str(&regex::escape(c.encode_utf8(&mut [0; 4])));
                i += 1;
            }
        }
    }
    Ok(())
}

fn translate_glob(alt: &str, raw: bool) -> Result<String, &'static str> {
    // Byte-level: `**` crosses any byte, valid UTF-8 or not.
    let dot = if raw { "(?s-u:.)" } else { "." };
    // Consecutive `**` segments are one `**`. Collapse them first, so the
    // "last segment" test below sees the real last one (`a/**/**` must be
    // trailing, not `a/(?:.*/)?`, which no valid path matches).
    let mut segs: Vec<&str> = alt.split('/').collect();
    segs.dedup_by(|b, a| *a == "**" && *b == "**");
    let n = segs.len();
    let mut out = String::new();
    let mut skip_sep = false;
    for (i, seg) in segs.iter().enumerate() {
        let last = i == n - 1;
        if *seg == "**" {
            if last {
                if !(i == 0 || skip_sep) {
                    out.push('/');
                }
                out.push_str(dot);
                out.push('*');
            } else {
                if !(i == 0 || skip_sep) {
                    out.push('/');
                }
                out.push_str("(?:");
                out.push_str(dot);
                out.push_str("*/)?");
                skip_sep = true;
            }
            continue;
        }
        if i > 0 && !skip_sep {
            out.push('/');
        }
        skip_sep = false;
        translate_segment(seg, &mut out, raw)?;
    }
    Ok(out)
}

/// Canonicalize and compile a path glob.
pub fn path_glob(s: &str) -> Result<PathGlob, RuleError> {
    let bad = |rule| Err(RuleError::new(rule));
    if s.is_empty() {
        return bad("empty");
    }
    if s.len() > MAX_GLOB_LEN {
        return bad("too_long");
    }
    let alts = match expand_braces(s) {
        Ok(a) => a,
        Err(rule) => return bad(rule),
    };
    let mut parts = Vec::with_capacity(alts.len());
    let mut raw_parts = Vec::with_capacity(alts.len());
    for a in &alts {
        if a.is_empty() {
            return bad("empty_alternative");
        }
        path_rules(a).map_err(|e| RuleError {
            // A suggestion computed on one expansion would not be the
            // caller's pattern; drop it.
            suggestion: if alts.len() == 1 { e.suggestion } else { None },
            ..e
        })?;
        match (translate_glob(a, false), translate_glob(a, true)) {
            (Ok(r), Ok(raw)) => {
                parts.push(r);
                raw_parts.push(raw);
            }
            (Err(rule), _) | (_, Err(rule)) => return bad(rule),
        }
    }
    let rx = format!("^(?:{})$", parts.join("|"));
    // `.` must match `\n`: git allows newlines in file names, and `**` has
    // to cross them (otherwise `**/x` silently misses `a\nb/x`).
    let rx = RegexBuilder::new(&rx)
        .size_limit(1 << 20)
        .dot_matches_new_line(true)
        .build()
        .map_err(|_| RuleError::new("too_complex"))?;
    Ok(PathGlob {
        pattern: s.to_string(),
        rx,
        raw_src: format!("^(?:{})$", raw_parts.join("|")),
        raw_rx: OnceLock::new(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// R123 (absence audit A6): [`PathGlob::may_match_raw`] is true when
    /// either the lossy or the byte reading matches, and the string form
    /// is unchanged.
    #[test]
    fn may_match_raw_takes_either_reading() {
        let cut = b"x-\xe2\x82.txt"; // two bytes, one U+FFFD
        let e_ff = b"\xc3\xa9-\xff.txt"; // valid `e` acute, then 0xFF
        let deep = b"a/\xff/c/b.go";
        for (pattern, raw, want) in [
            ("x-??.txt", &cut[..], true),
            ("x-?.txt", &cut[..], true),
            ("x-*.txt", &cut[..], true),
            ("x-[!a][!a].txt", &cut[..], true),
            // R142 final B, LOW-2: `?` or a class against a path that is
            // not UTF-8 is counted.
            ("x-[ab]?.txt", &cut[..], true),
            ("x-[\u{e9}]?.txt", &cut[..], true),
            ("??-?.txt", &e_ff[..], true),
            ("?-?.txt", &e_ff[..], true),
            // `*` alone: the byte regex decides (no reading ends in `.go`).
            ("*.go", &cut[..], false),
            ("y-??.txt", &cut[..], true),
            ("x-???.txt", &cut[..], true),
            ("**", &deep[..], true),
            ("a/**/b.go", &deep[..], true),
            ("a/*/c/*.go", &deep[..], true),
            ("a/?/c/b.go", &deep[..], true),
            ("a/*/b.go", &deep[..], false),
            ("{a,z}/**", &deep[..], true),
        ] {
            let g = path_glob(pattern).unwrap();
            assert_eq!(g.may_match_raw(raw), want, "{pattern} on {raw:?}");
        }
        // The string matcher is the one it was.
        let g = path_glob("src/**/*.go").unwrap();
        assert_eq!(g.regex(), "^(?:src/(?:.*/)?[^/]*\\.go)$");
        let g = path_glob("a/[!x]?/**").unwrap();
        assert_eq!(g.regex(), "^(?:a/[^/\\x{78}][^/]/.*)$");
    }

    /// R142 final B, LOW-2: `a\x83\x41.txt` is `aア.txt` in Shift-JIS
    /// (trail byte 0x41 is `A`). A rendering's character count can differ
    /// from its byte count, so a path that is not UTF-8 is counted for a
    /// pattern with `?` or a bracket class. `*` crosses any byte already:
    /// the byte regex decides. A UTF-8 path is compared as text.
    #[test]
    fn may_match_raw_counts_a_non_utf8_path_for_a_count_sensitive_pattern() {
        let sjis = &b"a\x83\x41.txt"[..];
        for (pattern, raw, want) in [
            ("a?.txt", sjis, true),
            ("a[!x].txt", sjis, true),
            ("a[a-z].txt", sjis, true),
            ("{a,b}?.txt", sjis, true),
            ("a*.txt", sjis, true),
            ("b*.txt", sjis, false),
            ("a.txt", sjis, false),
            ("a?.txt", "a\u{30a2}A.txt".as_bytes(), false),
            ("a?.txt", "a\u{30a2}.txt".as_bytes(), true),
        ] {
            let g = path_glob(pattern).unwrap();
            assert_eq!(g.may_match_raw(raw), want, "{pattern} on {raw:?}");
        }
    }

    /// R123 review LOW-1: `caf\xe9.txt` is `café.txt` in Latin-1. A
    /// pattern with a non-ASCII letter cannot be compared with a path of
    /// unknown encoding, so the path counts (it is never guessed). An
    /// ASCII pattern is unchanged, and a UTF-8 path is compared as text.
    #[test]
    fn may_match_raw_counts_a_non_utf8_path_for_a_non_ascii_pattern() {
        for (pattern, raw, want) in [
            ("caf\u{e9}.txt", &b"caf\xe9.txt"[..], true),
            ("**/caf\u{e9}*", &b"d/caf\xe9-1.txt"[..], true),
            ("\u{65e5}.txt", &b"\x93\xfa.txt"[..], true),
            ("cafe.txt", &b"caf\xe9.txt"[..], false),
            ("caf\u{e9}.txt", "caf\u{e9}.txt".as_bytes(), true),
            ("caf\u{e9}.txt", "cafe.txt".as_bytes(), false),
        ] {
            let g = path_glob(pattern).unwrap();
            assert_eq!(g.may_match_raw(raw), want, "{pattern} on {raw:?}");
        }
    }
}
