//! RE2 text for the Zoekt backend, emitted from the `regex-syntax` HIR of
//! a content atom (design alt-backends §5.3).
//!
//! Zoekt runs Go `regexp` (RE2 syntax) over **whole files**; lanternfish
//! runs Rust `regex::bytes` with `(?-u)` over **one line at a time**.
//! Sending the Rust pattern text unchanged is wrong in two ways:
//!
//! - **dialect**: constructs Go parses with another meaning. Nested classes
//!   (`[[ab]c]`), class set operations (`[a-z&&[^aeiou]]`), `\s` (Rust's
//!   ASCII `\s` has `\v`, Go's does not);
//! - **lines**: `\A` and `\z` hold at file edges in Go and at line edges
//!   here, and a class with `\n` in it (`\s`, `[^x]`) lets a Go match span
//!   lines. Under a NOT that excludes files lanternfish keeps.
//!
//! So nothing of the pattern text is reused: the HIR is printed as RE2.
//! Classes become flat explicit ranges without `\n`, line anchors become
//! `(?m:^)` / `(?m:$)`, captures become `(?:…)`, and a literal with a `\n`
//! (it can never match one line) becomes a class that never matches. No Go
//! match can then span a newline, and Go and Rust agree on every construct
//! up to **byte versus UTF-8** semantics:
//!
//! - a class that can match a byte ≥ 0x80 is printed with
//!   `\x{80}-\x{10FFFF}` (any non-ASCII code point). Go then consumes a
//!   whole code point (or one invalid byte, as U+FFFD) where Rust consumes
//!   one byte;
//! - a literal byte ≥ 0x80 that is not part of valid UTF-8 is printed the
//!   same way.
//!
//! Each emitted atom carries two verdicts, per line:
//!
//! - **exact**: Go and Rust match the same lines. True unless a non-ASCII
//!   capable class sits outside the form `C*` / `C+` with `C` covering
//!   every byte ≥ 0x80 (a run of such bytes is a run of code points), or
//!   an approximation below was needed. NOT atoms need this.
//! - **superset**: every line Rust matches, Go matches (Go may report
//!   more). True unless a non-ASCII-capable element can be forced to cover
//!   two bytes of one code point (a repetition with a minimum of 2 or more,
//!   two such elements side by side, an invalid UTF-8 literal byte) or
//!   `\B` meets a non-ASCII-capable element. Positive atoms need this.
//!
//! Approximations, all supersets (so `exact` is false): repetition counts
//! above RE2's 1000 are widened, the Rust-only word-edge assertions
//! (`\b{start}`, `\<`, …) become `\b` or nothing.
//!
//! Case: a positive case-insensitive atom keeps Go's `(?i)` over the case
//! sensitive print (Unicode simple folding: extra rows only, and literals
//! keep their trigrams); a negated one is printed from the ASCII-folded HIR
//! without `(?i)`, which is exact.

use lanternfish_core::Query;
use regex_syntax::hir::{Class, Hir, HirKind, Look};

/// RE2's largest repetition count.
const RE2_MAX_REPEAT: u32 = 1000;

/// A class that matches nothing (RE2 accepts the empty class).
const NEVER: &str = r"[^\x{0}-\x{10FFFF}]";

/// The non-ASCII part of a class.
const NON_ASCII: &str = r"\x{80}-\x{10FFFF}";

/// One emitted atom.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Emitted {
    /// RE2 text (not yet quoted for the Zoekt query language).
    pub text: String,
    /// Go and Rust match the same lines.
    pub exact: bool,
    /// Every line Rust matches, Go matches.
    pub superset: bool,
}

/// Emit the RE2 text of content atom `q`, for a positive occurrence
/// (`negated == false`) or one under a NOT.
pub fn atom(q: &Query, negated: bool) -> Result<Emitted, String> {
    let fold = negated && !q.case_sensitive;
    let src = if fold {
        q.effective_regex()
    } else {
        format!("(?-u){}", q.regex_body())
    };
    let hir = regex_syntax::ParserBuilder::new()
        .utf8(false)
        .build()
        .parse(&src)
        .map_err(|e| e.to_string())?;
    let mut e = Emitter {
        out: String::new(),
        exact: true,
        superset: true,
        high: false,
        not_word: false,
    };
    e.node(&hir, true, true, false);
    if e.high && e.not_word {
        e.exact = false;
        e.superset = false;
    }
    let text = if !q.case_sensitive && !fold {
        // Go folds Unicode, lanternfish ASCII only: extra rows.
        e.exact = false;
        format!("(?i){}", e.out)
    } else {
        e.out
    };
    Ok(Emitted {
        text,
        exact: e.exact,
        superset: e.superset,
    })
}

struct Emitter {
    out: String,
    exact: bool,
    superset: bool,
    /// A non-ASCII-capable element was printed.
    high: bool,
    /// `\B` was printed.
    not_word: bool,
}

/// The class's ASCII ranges without `\n`, whether it can match a byte (or
/// code point) ≥ 0x80, and whether it covers every byte ≥ 0x80.
fn class_parts(c: &Class) -> (Vec<(u32, u32)>, bool, bool) {
    let ranges: Vec<(u32, u32)> = match c {
        Class::Bytes(b) => b
            .ranges()
            .iter()
            .map(|r| (u32::from(r.start()), u32::from(r.end())))
            .collect(),
        Class::Unicode(u) => u
            .ranges()
            .iter()
            .map(|r| (r.start() as u32, r.end() as u32))
            .collect(),
    };
    let mut ascii = Vec::new();
    for &(lo, hi) in &ranges {
        let hi = hi.min(0x7F);
        if lo > hi {
            continue;
        }
        // Drop '\n': no line holds one.
        if lo <= 0x0A && 0x0A <= hi {
            if lo < 0x0A {
                ascii.push((lo, 0x09));
            }
            if hi > 0x0A {
                ascii.push((0x0B, hi));
            }
        } else {
            ascii.push((lo, hi));
        }
    }
    let high = ranges.iter().any(|&(_, hi)| hi >= 0x80);
    let full_high = match c {
        Class::Bytes(_) => {
            // Ranges are sorted and non-overlapping.
            let mut next = 0x80u32;
            for &(lo, hi) in &ranges {
                if hi < next {
                    continue;
                }
                if lo > next {
                    break;
                }
                next = hi + 1;
            }
            next > 0xFF
        }
        Class::Unicode(u) => u
            .ranges()
            .iter()
            .any(|r| (r.start() as u32) <= 0x80 && (r.end() as u32) >= 0x10FFFF),
    };
    (ascii, high, full_high)
}

fn print_class(ascii: &[(u32, u32)], high: bool, out: &mut String) {
    if ascii.is_empty() && !high {
        out.push_str(NEVER);
        return;
    }
    out.push('[');
    for &(lo, hi) in ascii {
        if lo == hi {
            out.push_str(&format!(r"\x{{{lo:x}}}"));
        } else {
            out.push_str(&format!(r"\x{{{lo:x}}}-\x{{{hi:x}}}"));
        }
    }
    if high {
        out.push_str(NON_ASCII);
    }
    out.push(']');
}

fn push_char(c: char, out: &mut String) {
    if c.is_ascii_alphanumeric() || c == ' ' || c == '_' || !c.is_ascii() {
        out.push(c);
    } else if c.is_ascii_punctuation() {
        out.push('\\');
        out.push(c);
    } else {
        out.push_str(&format!(r"\x{{{:x}}}", c as u32));
    }
}

/// Strip captures.
fn bare(h: &Hir) -> &Hir {
    match h.kind() {
        HirKind::Capture(c) => bare(&c.sub),
        _ => h,
    }
}

/// Never matches a byte ≥ 0x80.
fn ascii_only(h: &Hir) -> bool {
    match h.kind() {
        HirKind::Empty | HirKind::Look(_) => true,
        HirKind::Literal(l) => l.0.is_ascii(),
        HirKind::Class(c) => !class_parts(c).1,
        HirKind::Capture(c) => ascii_only(&c.sub),
        HirKind::Repetition(r) => ascii_only(&r.sub),
        HirKind::Concat(xs) | HirKind::Alternation(xs) => xs.iter().all(ascii_only),
    }
}

/// Whatever `h` matches starts (`start`) or ends at a code point
/// boundary, in both engines.
fn on_boundary(h: &Hir, start: bool) -> bool {
    match h.kind() {
        HirKind::Empty | HirKind::Look(_) => true,
        HirKind::Literal(l) => std::str::from_utf8(&l.0).is_ok(),
        HirKind::Class(c) => !class_parts(c).1,
        HirKind::Capture(c) => on_boundary(&c.sub, start),
        HirKind::Alternation(xs) => xs.iter().all(|x| on_boundary(x, start)),
        HirKind::Concat(xs) => {
            let edge = if start { xs.first() } else { xs.last() };
            edge.is_none_or(|x| on_boundary(x, start))
        }
        HirKind::Repetition(r) => ascii_only(&r.sub) || star_form(h),
    }
}

/// `C*` or `C+` with `C` a class covering every byte ≥ 0x80 (or none):
/// exact under UTF-8.
fn star_form(h: &Hir) -> bool {
    let HirKind::Repetition(r) = h.kind() else {
        return false;
    };
    if r.min > 1 || r.max.is_some() {
        return false;
    }
    match bare(&r.sub).kind() {
        HirKind::Class(c) => {
            let (_, high, full) = class_parts(c);
            !high || full
        }
        _ => false,
    }
}

impl Emitter {
    /// `left` / `right`: the neighbours are on code point boundaries.
    /// `multi`: inside a repetition that can force two adjacent copies.
    fn node(&mut self, h: &Hir, left: bool, right: bool, multi: bool) {
        match h.kind() {
            HirKind::Empty => self.out.push_str("(?:)"),
            HirKind::Literal(l) => {
                if l.0.contains(&b'\n') {
                    self.out.push_str(NEVER);
                    return;
                }
                for chunk in l.0.utf8_chunks() {
                    chunk
                        .valid()
                        .chars()
                        .for_each(|c| push_char(c, &mut self.out));
                    for _ in chunk.invalid() {
                        self.high = true;
                        self.exact = false;
                        self.superset = false;
                        self.out.push('[');
                        self.out.push_str(NON_ASCII);
                        self.out.push(']');
                    }
                }
            }
            HirKind::Class(c) => {
                let (ascii, high, _) = class_parts(c);
                if high {
                    self.high = true;
                    self.exact = false;
                    if !(left && right) || multi {
                        self.superset = false;
                    }
                }
                print_class(&ascii, high, &mut self.out);
            }
            HirKind::Look(look) => self.look(*look),
            HirKind::Capture(c) => {
                self.out.push_str("(?:");
                self.node(&c.sub, left, right, multi);
                self.out.push(')');
            }
            HirKind::Concat(xs) => {
                for (i, x) in xs.iter().enumerate() {
                    let l = if i == 0 {
                        left
                    } else {
                        on_boundary(&xs[i - 1], false)
                    };
                    let r = if i + 1 == xs.len() {
                        right
                    } else {
                        on_boundary(&xs[i + 1], true)
                    };
                    self.node(x, l, r, multi);
                }
            }
            HirKind::Alternation(xs) => {
                self.out.push_str("(?:");
                for (i, x) in xs.iter().enumerate() {
                    if i > 0 {
                        self.out.push('|');
                    }
                    self.node(x, left, right, multi);
                }
                self.out.push(')');
            }
            HirKind::Repetition(r) => {
                if star_form(h) {
                    let HirKind::Class(c) = bare(&r.sub).kind() else {
                        unreachable!("star_form checked the class");
                    };
                    let (ascii, high, _) = class_parts(c);
                    self.high |= high;
                    print_class(&ascii, high, &mut self.out);
                    self.out.push(if r.min == 0 { '*' } else { '+' });
                    return;
                }
                // The sub repeats next to itself unless it is a single
                // class with a minimum of at most 1 (a run of k bytes is
                // then at most k code points, at least one when k ≥ 1).
                let single_class = matches!(bare(&r.sub).kind(), HirKind::Class(_));
                let one = r.max == Some(1);
                let sub_multi = multi || r.min > 1 || !(one || single_class);
                let (sl, sr) = if one || single_class {
                    (left, right)
                } else {
                    (false, false)
                };
                self.out.push_str("(?:");
                self.node(&r.sub, sl, sr, sub_multi);
                self.out.push(')');
                let mut min = r.min;
                let mut max = r.max;
                if min > RE2_MAX_REPEAT {
                    min = RE2_MAX_REPEAT;
                    self.exact = false;
                }
                if max.is_some_and(|m| m > RE2_MAX_REPEAT) {
                    max = None;
                    self.exact = false;
                }
                match (min, max) {
                    (0, None) => self.out.push('*'),
                    (1, None) => self.out.push('+'),
                    (0, Some(1)) => self.out.push('?'),
                    (n, None) => self.out.push_str(&format!("{{{n},}}")),
                    (n, Some(m)) if n == m => self.out.push_str(&format!("{{{n}}}")),
                    (n, Some(m)) => self.out.push_str(&format!("{{{n},{m}}}")),
                }
            }
        }
    }

    fn look(&mut self, look: Look) {
        match look {
            Look::Start | Look::StartLF | Look::StartCRLF => self.out.push_str("(?m:^)"),
            Look::End | Look::EndLF | Look::EndCRLF => self.out.push_str("(?m:$)"),
            Look::WordAscii => self.out.push_str(r"\b"),
            Look::WordAsciiNegate => {
                self.not_word = true;
                self.out.push_str(r"\B");
            }
            // Start or end of a word implies a boundary: a superset.
            Look::WordStartAscii | Look::WordEndAscii => {
                self.exact = false;
                self.out.push_str(r"\b");
            }
            // Half boundaries and the Unicode forms (unreachable under
            // `(?-u)`): dropped, a superset.
            _ => {
                self.exact = false;
                self.out.push_str("(?:)");
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use lanternfish_core::QueryClass;

    fn q(p: &str, cs: bool) -> Query {
        Query {
            id: "t".into(),
            class: QueryClass::C1,
            pattern: p.into(),
            is_regex: true,
            case_sensitive: cs,
            filters: Default::default(),
            k: None,
        }
    }

    fn pos(p: &str) -> Emitted {
        atom(&q(p, true), false).unwrap()
    }

    fn neg(p: &str) -> Emitted {
        atom(&q(p, true), true).unwrap()
    }

    #[test]
    fn literals_and_escapes() {
        let e = pos(r"a\.b\{x\}_ y");
        assert_eq!(e.text, r"a\.b\{x\}_ y");
        assert!(e.exact && e.superset);
        assert_eq!(pos("caf\u{e9}").text, "caf\u{e9}");
        assert!(pos("caf\u{e9}").exact);
        assert_eq!(pos(r"a\x00b").text, r"a\x{0}b");
        assert_eq!(pos(r"a\tb").text, r"a\x{9}b");
    }

    #[test]
    fn rust_only_classes_are_flattened() {
        // Go reads `[[ab]c]at` as {[,a,b} then "c]at".
        assert_eq!(pos("[[ab]c]at").text, r"[\x{61}-\x{63}]at");
        assert_eq!(
            pos("[a-z&&[^aeiou]]at").text,
            r"[\x{62}-\x{64}\x{66}-\x{68}\x{6a}-\x{6e}\x{70}-\x{74}\x{76}-\x{7a}]at"
        );
        assert_eq!(pos("[a-c--b]x").text, r"[\x{61}\x{63}]x");
    }

    #[test]
    fn space_class_keeps_vt_and_drops_newline() {
        assert_eq!(pos(r"vt\ssep").text, r"vt[\x{9}\x{b}-\x{d}\x{20}]sep");
        let e = neg(r"world\s+world");
        assert_eq!(e.text, r"world[\x{9}\x{b}-\x{d}\x{20}]+world");
        assert!(e.exact);
        let e = neg("world[^z]world");
        assert!(
            e.text
                .contains(r"\x{0}-\x{9}\x{b}-\x{79}\x{7b}-\x{7f}\x{80}-\x{10FFFF}")
        );
        assert!(
            !e.exact,
            "a lone [^z] is a byte in Rust, a code point in Go"
        );
        assert!(e.superset);
    }

    #[test]
    fn text_anchors_are_line_anchors() {
        assert_eq!(pos(r"\Afoo").text, "(?m:^)foo");
        assert_eq!(pos(r"o\z").text, "o(?m:$)");
        assert_eq!(pos("^foo$").text, "(?m:^)foo(?m:$)");
        assert!(neg(r"\Afoo").exact);
    }

    #[test]
    fn byte_versus_code_point() {
        // Star runs over every non-ASCII byte: exact.
        for p in [r#""[^"]*""#, "a.*b", "a.+b", r"x\W*y"] {
            let e = neg(p);
            assert!(e.exact && e.superset, "{p}: {e:?}");
        }
        // A lone `.` between boundaries: a superset only.
        for p in ["a.b", "foo.bar", "a.?b", "a.{0,3}b", ".x", "(?:a|.)b"] {
            let e = pos(p);
            assert!(!e.exact && e.superset, "{p}: {e:?}");
        }
        // Two bytes of one code point: neither.
        for p in [
            "a..b",
            "a.{2}b",
            "a[^x]{2,}b",
            r"\xE9",
            "(?:a.)+b",
            r"\B.+x",
        ] {
            let e = pos(p);
            assert!(!e.exact && !e.superset, "{p}: {e:?}");
        }
        // A partial high range is widened: superset, not exact.
        let e = pos(r"a[\x80-\xBF]b");
        assert_eq!(e.text, r"a[\x{80}-\x{10FFFF}]b");
        assert!(!e.exact && e.superset);
    }

    #[test]
    fn case() {
        let e = atom(&q("Kelvin", false), false).unwrap();
        assert_eq!(e.text, "(?i)Kelvin");
        assert!(!e.exact && e.superset);
        let e = atom(&q("Ke", false), true).unwrap();
        assert_eq!(e.text, r"[\x{4b}\x{6b}][\x{45}\x{65}]");
        assert!(e.exact);
    }

    #[test]
    fn approximations() {
        let e = pos("a{1001}");
        assert_eq!(e.text, "(?:a){1000,}");
        assert!(!e.exact && e.superset);
        let e = pos(r"\b{start}foo");
        assert_eq!(e.text, r"\bfoo");
        assert!(!e.exact && e.superset);
        assert_eq!(pos(r"a\nb|c").text, format!("(?:{NEVER}|c)"));
        assert_eq!(pos("(?:ab)+c").text, "(?:ab)+c");
    }
}
