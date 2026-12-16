//! The query dialect validator: RE2 ∩ Rust `regex`, on top of
//! [`lanternfish_core::Query::validate`].
//!
//! Every benchmark query must mean the same thing to our engine (Rust
//! `regex::bytes` with `(?-u)`), to Zoekt (Go `regexp`, RE2 syntax) and to the
//! independent oracle (PCRE2 via `grep -P`). The validator runs three checks:
//!
//! 1. **Core contract** — `Query::validate` (no inline flags, no empty match,
//!    no newline, parses).
//! 2. **Rust compiles** — `regex::bytes::Regex::new(query.effective_regex())`
//!    succeeds with default size limits. Lookaround (`(?=`, `(?!`, `(?<=`,
//!    `(?<!`) and backreferences (`\1`) are parse errors in Rust, so they are
//!    rejected here.
//! 3. **RE2 syntax subset** — a walk over the `regex_syntax` AST rejects
//!    syntax that Rust accepts but RE2 rejects or reads differently:
//!    - nested bracketed classes (`[a[bc]]`) and class set operations
//!      (`&&`, `--`, `~~`);
//!    - Unicode classes (`\pL`, `\p{Greek}`), meaningless with Unicode off;
//!    - the Perl space classes `\s` / `\S`: RE2's `\s` is `[\t\n\f\r ]`,
//!      while Rust's ASCII `\s` also includes `\v` (`[[:space:]]` is the
//!      same in both and is allowed);
//!    - the Rust-only word-boundary forms `\b{start}`, `\b{end}`,
//!      `\b{start-half}`, `\b{end-half}`, `\<` and `\>`;
//!    - `\u`/`\U` hex escapes (RE2 only has `\x`), `\x` escapes above 0x7F
//!      (a byte in Rust `(?-u)` and PCRE2, a code point in RE2), and octal
//!      escapes;
//!    - `(?<name>…)` (only `(?P<name>…)` is accepted everywhere);
//!    - repetition counts above 1000 (RE2's limit) and the `{,n}` form, which
//!      RE2 reads as a literal;
//!    - superfluous escapes of `_` or non-punctuation (RE2 only allows
//!      escaping ASCII punctuation).
//!
//!    `\w`, `\d`, `\b` and `\B` are allowed; because the effective regex is
//!    always `(?-u)`, they are ASCII-only, which is also what RE2 means.
//!
//! On top of the syntax checks, [`Severity::Semantic`] issues flag patterns
//! that are valid everywhere but whose **byte** semantics (Rust `(?-u)`)
//! can differ from **UTF-8** semantics (RE2 / Go): any class or `.` that can
//! match a byte ≥ 0x80 (`.`, `[^…]`, `\W`, `\D`, `\S`, high ranges), and
//! case-insensitive queries with non-ASCII literals (RE2 folds Unicode, we
//! fold ASCII only, decision D3). Generated query sets must be free of both
//! errors and semantic issues; hand-written sets may opt out of the
//! semantic check.
//!
//! Not checked here: Unicode case folding of ASCII letters by RE2 `(?i)`
//! (`k` vs U+212A). That is the Zoekt adapter's job under D3, not a property
//! of the pattern text.

use std::fmt;

use lanternfish_core::Query;
use regex_syntax::ast::{self, Ast};
use regex_syntax::hir::{Class, Hir, HirKind};
use serde::Serialize;

/// RE2's maximum repetition count.
pub const RE2_MAX_REPEAT: u32 = 1000;

/// How serious a dialect issue is.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Severity {
    /// Valid everywhere, but byte and UTF-8 semantics may disagree.
    Semantic,
    /// Fails core validation, Rust compilation, or the RE2 syntax subset.
    Error,
}

/// One problem found in a query.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Issue {
    /// Severity.
    pub severity: Severity,
    /// Human-readable description.
    pub message: String,
}

impl fmt::Display for Issue {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let tag = match self.severity {
            Severity::Error => "error",
            Severity::Semantic => "semantic",
        };
        write!(f, "{tag}: {}", self.message)
    }
}

/// Validate one query. An empty result means the query is in the dialect
/// and has identical semantics in every engine.
pub fn check(query: &Query) -> Vec<Issue> {
    let mut issues = Vec::new();
    let mut err = |m: String| {
        issues.push(Issue {
            severity: Severity::Error,
            message: m,
        })
    };
    if let Err(e) = query.validate() {
        err(format!("core: {e}"));
        return issues;
    }
    if let Err(e) = regex::bytes::Regex::new(&query.effective_regex()) {
        err(format!("rust regex: {e}"));
        return issues;
    }
    if query.is_regex {
        match ast::parse::Parser::new().parse(&query.pattern) {
            Ok(a) => re2_ast(&a, &query.pattern, &mut err),
            Err(e) => err(format!("parse: {e}")),
        }
    }
    match query.hir() {
        Ok(hir) => {
            let mut sem = Vec::new();
            semantic_hir(&hir, query.case_sensitive, &mut sem);
            sem.sort();
            sem.dedup();
            issues.extend(sem.into_iter().map(|message| Issue {
                severity: Severity::Semantic,
                message,
            }));
        }
        Err(e) => issues.push(Issue {
            severity: Severity::Error,
            message: format!("hir: {e}"),
        }),
    }
    issues
}

/// `Ok` when [`check`] finds nothing at or above `min`, else the issues.
pub fn validate(query: &Query, min: Severity) -> Result<(), Vec<Issue>> {
    let bad: Vec<Issue> = check(query)
        .into_iter()
        .filter(|i| i.severity >= min)
        .collect();
    if bad.is_empty() { Ok(()) } else { Err(bad) }
}

fn re2_ast(a: &Ast, src: &str, err: &mut impl FnMut(String)) {
    match a {
        Ast::Empty(_) | Ast::Dot(_) => {}
        Ast::Flags(_) => err("inline flags".into()),
        Ast::Literal(lit) => re2_literal(lit, err),
        Ast::Assertion(asr) => {
            use ast::AssertionKind as K;
            match asr.kind {
                K::StartLine
                | K::EndLine
                | K::StartText
                | K::EndText
                | K::WordBoundary
                | K::NotWordBoundary => {}
                _ => err(format!(
                    "word-boundary form {:?} is Rust-only",
                    &src[asr.span.start.offset..asr.span.end.offset]
                )),
            }
        }
        Ast::ClassUnicode(_) => err("Unicode class (\\p) is not allowed".into()),
        Ast::ClassPerl(p) => re2_perl(p, err),
        Ast::ClassBracketed(c) => re2_class_set(&c.kind, true, err),
        Ast::Repetition(r) => {
            if let ast::RepetitionKind::Range(range) = &r.op.kind {
                let (lo, hi) = match *range {
                    ast::RepetitionRange::Exactly(n) => (n, Some(n)),
                    ast::RepetitionRange::AtLeast(n) => (n, None),
                    ast::RepetitionRange::Bounded(m, n) => (m, Some(n)),
                };
                if lo > RE2_MAX_REPEAT || hi.is_some_and(|h| h > RE2_MAX_REPEAT) {
                    err(format!("repetition count above {RE2_MAX_REPEAT}"));
                }
                let text = &src[r.op.span.start.offset..r.op.span.end.offset];
                if text.starts_with("{,") {
                    err(format!("{text:?}: RE2 reads {{,n}} as a literal"));
                }
            }
            re2_ast(&r.ast, src, err);
        }
        Ast::Group(g) => {
            match &g.kind {
                ast::GroupKind::CaptureName {
                    starts_with_p: false,
                    ..
                } => err("named group (?<name>…): use (?P<name>…)".into()),
                ast::GroupKind::NonCapturing(f) if !f.items.is_empty() => {
                    err("inline flags".into())
                }
                _ => {}
            }
            re2_ast(&g.ast, src, err);
        }
        Ast::Alternation(alt) => alt.asts.iter().for_each(|x| re2_ast(x, src, err)),
        Ast::Concat(c) => c.asts.iter().for_each(|x| re2_ast(x, src, err)),
    }
}

fn re2_literal(lit: &ast::Literal, err: &mut impl FnMut(String)) {
    match &lit.kind {
        ast::LiteralKind::Verbatim | ast::LiteralKind::Meta => {}
        ast::LiteralKind::Superfluous => {
            let c = lit.c;
            if !c.is_ascii_punctuation() || c == '_' {
                err(format!("escape \\{c} is not valid RE2"));
            }
        }
        ast::LiteralKind::Octal => err("octal escapes are not allowed".into()),
        ast::LiteralKind::HexFixed(k) | ast::LiteralKind::HexBrace(k) => {
            if *k != ast::HexLiteralKind::X {
                err("only \\x hex escapes are valid RE2".into());
            } else if u32::from(lit.c) >= 0x80 {
                // Rust (?-u) and PCRE2 read \xE9 as the byte 0xE9; RE2/Go read
                // it as U+00E9, i.e. the bytes C3 A9.
                err(format!(
                    "\\x escape above 0x7F (U+{:04X}) is a byte in Rust but a code point in RE2",
                    u32::from(lit.c)
                ));
            }
        }
        ast::LiteralKind::Special(s) => {
            if *s == ast::SpecialLiteralKind::Space {
                err("escaped space (x-mode only)".into());
            }
        }
    }
}

fn re2_perl(p: &ast::ClassPerl, err: &mut impl FnMut(String)) {
    if p.kind == ast::ClassPerlKind::Space {
        err("\\s/\\S differ between RE2 (no \\v) and Rust; use [ \\t]".into());
    }
}

fn re2_class_set(set: &ast::ClassSet, top: bool, err: &mut impl FnMut(String)) {
    match set {
        ast::ClassSet::BinaryOp(_) => err("class set operations (&&, --, ~~)".into()),
        ast::ClassSet::Item(item) => re2_class_item(item, top, err),
    }
}

fn re2_class_item(item: &ast::ClassSetItem, top: bool, err: &mut impl FnMut(String)) {
    use ast::ClassSetItem as I;
    match item {
        I::Empty(_) | I::Range(_) | I::Ascii(_) => {}
        I::Literal(l) => re2_literal(l, err),
        I::Unicode(_) => err("Unicode class (\\p) is not allowed".into()),
        I::Perl(p) => re2_perl(p, err),
        I::Bracketed(b) => {
            if top {
                err("nested bracketed class".into());
            }
            re2_class_set(&b.kind, false, err);
        }
        I::Union(u) => u.items.iter().for_each(|i| re2_class_item(i, top, err)),
    }
}

fn semantic_hir(hir: &Hir, case_sensitive: bool, out: &mut Vec<String>) {
    match hir.kind() {
        HirKind::Empty | HirKind::Look(_) => {}
        HirKind::Literal(lit) => {
            if !case_sensitive && !lit.0.is_ascii() {
                out.push(
                    "case-insensitive non-ASCII literal: RE2 folds Unicode, D3 folds ASCII only"
                        .into(),
                );
            }
        }
        HirKind::Class(c) => {
            let high = match c {
                Class::Bytes(b) => b.ranges().last().is_some_and(|r| r.end() >= 0x80),
                Class::Unicode(u) => u.ranges().last().is_some_and(|r| r.end() as u32 >= 0x80),
            };
            if high {
                out.push(
                    "class or '.' can match a non-ASCII byte: byte vs UTF-8 semantics differ"
                        .into(),
                );
            }
        }
        HirKind::Repetition(r) => semantic_hir(&r.sub, case_sensitive, out),
        HirKind::Capture(c) => semantic_hir(&c.sub, case_sensitive, out),
        HirKind::Concat(hs) | HirKind::Alternation(hs) => {
            hs.iter().for_each(|h| semantic_hir(h, case_sensitive, out))
        }
    }
}

/// The longest run of consecutive literal bytes the regex requires in any
/// concatenation, ignoring classes and repetitions. C7 ("no usable literal")
/// requires this to be below 3, so no trigram is forced by a literal.
pub fn longest_literal_run(hir: &Hir) -> usize {
    match hir.kind() {
        HirKind::Empty | HirKind::Look(_) | HirKind::Class(_) => 0,
        HirKind::Literal(l) => l.0.len(),
        HirKind::Capture(c) => longest_literal_run(&c.sub),
        HirKind::Repetition(r) => {
            if r.min == 0 {
                0
            } else {
                longest_literal_run(&r.sub)
            }
        }
        HirKind::Alternation(hs) => hs.iter().map(longest_literal_run).min().unwrap_or(0),
        HirKind::Concat(hs) => {
            let (mut best, mut cur) = (0, 0);
            for h in hs {
                match h.kind() {
                    HirKind::Literal(l) => cur += l.0.len(),
                    _ => {
                        best = best.max(cur).max(longest_literal_run(h));
                        cur = 0;
                    }
                }
            }
            best.max(cur)
        }
    }
}

/// Whether every class in the regex is "wide" (at least `min` members), so
/// no small class can be expanded into a short literal set.
pub fn classes_are_wide(hir: &Hir, min: u32) -> bool {
    match hir.kind() {
        HirKind::Empty | HirKind::Look(_) | HirKind::Literal(_) => true,
        HirKind::Class(Class::Bytes(b)) => {
            b.ranges()
                .iter()
                .map(|r| u32::from(r.end()) - u32::from(r.start()) + 1)
                .sum::<u32>()
                >= min
        }
        HirKind::Class(Class::Unicode(u)) => {
            u.ranges()
                .iter()
                .map(|r| r.end() as u32 - r.start() as u32 + 1)
                .sum::<u32>()
                >= min
        }
        HirKind::Capture(c) => classes_are_wide(&c.sub, min),
        HirKind::Repetition(r) => classes_are_wide(&r.sub, min),
        HirKind::Concat(hs) | HirKind::Alternation(hs) => {
            hs.iter().all(|h| classes_are_wide(h, min))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use lanternfish_core::{Filters, QueryClass};

    fn q(pattern: &str, is_regex: bool, case_sensitive: bool) -> Query {
        Query {
            id: "t".into(),
            class: QueryClass::C6,
            pattern: pattern.into(),
            is_regex,
            case_sensitive,
            filters: Filters::default(),
            k: None,
        }
    }

    fn errors(p: &str) -> Vec<Issue> {
        check(&q(p, true, true))
            .into_iter()
            .filter(|i| i.severity == Severity::Error)
            .collect()
    }

    fn ok(p: &str) {
        assert_eq!(check(&q(p, true, true)), vec![], "{p:?} should be clean");
    }

    #[test]
    fn accepts_common_dialect() {
        for p in [
            r"func [A-Za-z0-9_]+Handler\(",
            r"[A-Z]{3}[0-9]+",
            r"fooClient|FooClient|foo_client",
            r"\bfoo\b",
            r"\w+\.\d{2,1000}",
            r"(?:ab|cd)+e",
            r"(?P<name>abc)",
            r"^[ \t]*def [a-z_]+:$",
            r"\x41\x{42}",
            r"[[:alpha:]_]+[[:digit:]]",
            r"a\-b\#c\&d\~e",
            r"\Afoo\z",
            r"a+?b*?",
        ] {
            ok(p);
        }
        // Literals are escaped by core; every escape is RE2-valid punctuation.
        assert_eq!(check(&q("!= nil { [x] -> #a ~b &c", false, true)), vec![]);
    }

    #[test]
    fn rejects_lookaround_and_backrefs() {
        assert!(!errors(r"foo(?=bar)").is_empty());
        assert!(!errors(r"foo(?!bar)").is_empty());
        assert!(!errors(r"(?<=x)foo").is_empty());
        assert!(!errors(r"(a)\1").is_empty());
    }

    #[test]
    fn rejects_rust_only_syntax() {
        for p in [
            r"[a-z&&[^aeiou]]",
            r"[a-z--b]",
            r"[a~~b]",
            r"[a[bc]]",
            r"\pL+",
            r"\p{Greek}",
            r"\sfoo",
            r"a\Sb",
            r"\b{start}foo",
            r"foo\b{end}",
            r"\<foo\>",
            r"\u{41}b",
            r"\U00000041b",
            r"(?<name>abc)",
            r"caf\xE9",
            r"caf\x{e9}",
            r"[\xE9]x",
            r"a{1001}",
            r"a{2,1001}",
            r"xa{,3}",
            r"a\_b",
            r"(?i)abc",
        ] {
            assert!(!errors(p).is_empty(), "{p:?} should be rejected");
        }
    }

    #[test]
    fn semantic_byte_vs_utf8() {
        let sem = |p: &str, cs: bool| {
            check(&q(p, true, cs))
                .into_iter()
                .any(|i| i.severity == Severity::Semantic)
        };
        assert!(sem("a.b", true));
        assert!(sem("[^a]x", true));
        assert!(sem(r"\Wx", true));
        assert!(sem(r"\Dx", true));
        assert!(!sem(r"[A-Za-z]x", true));
        assert!(!sem("caf\u{e9}", true));
        assert!(sem("caf\u{e9}", false));
        assert!(!sem("cafe", false));
        assert!(validate(&q("a.b", true, true), Severity::Error).is_ok());
        assert!(validate(&q("a.b", true, true), Severity::Semantic).is_err());
    }

    #[test]
    fn literal_runs() {
        let run = |p: &str| longest_literal_run(&q(p, true, true).hir().unwrap());
        assert_eq!(run(r"[A-Z]{3}[0-9]+"), 0);
        assert_eq!(run(r"[a-z]+_[a-z]+"), 1);
        assert_eq!(run(r"0x[0-9a-f]+"), 2);
        assert!(run(r"abc[0-9]") >= 3);
        assert!(run(r"x(?:abcd|efgh)") >= 3);
        let wide = |p: &str| classes_are_wide(&q(p, true, true).hir().unwrap(), 10);
        assert!(wide(r"[A-Z]{3}[0-9]+"));
        assert!(!wide(r"[ab]{3}"));
    }
}
