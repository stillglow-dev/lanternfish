//! Translating a query regex (Rust syntax, read under `(?-u)`) into a PCRE2
//! pattern for GNU `grep -P` with `LC_ALL=C` (non-UTF mode).
//!
//! The independent oracle must not share matching code with the `regex`
//! crate. This module only borrows the regex-syntax **parser** to read the
//! query text into an AST; it never builds HIR or a matcher. All semantics
//! are decided here, explicitly, and then executed by PCRE2.
//!
//! What the translation pins down (the `(?-u)` byte dialect):
//! - a verbatim non-ASCII character, and any `\x{..}`/`\u..` escape, is its
//!   UTF-8 byte sequence, emitted as one atomic group `(?:\xC3\xA9)` (PCRE2
//!   in non-UTF mode would otherwise repeat only the last byte of `é+`);
//! - `\xHH` (two fixed digits) is the single byte `HH`;
//! - every class (`.`, `\d`, `\s`, `\w`, POSIX `[:..:]`, brackets) is
//!   computed here as an explicit 256-entry byte set and emitted as a positive
//!   byte-range class, so PCRE2's own class tables and newline convention
//!   never matter. `.` is every byte but `\n`; `\s` is `[\t\n\v\f\r ]`;
//!   `\w` is `[0-9A-Za-z_]`;
//! - case-insensitivity is passed to grep as `-i` (ASCII-only in the C
//!   locale). Classes are case-folded **before** negation, item by item and
//!   for the whole bracket, so `[^a]` under `-i` excludes both `a` and `A`;
//! - `^`/`\A` and `$`/`\z` become `^` and `$`: grep matches one line at a
//!   time, without its `\n`, so a `\r` before `\n` stays part of the line.
//!
//! - a repetition in **leading position** (nothing, not even an assertion,
//!   before it) is reduced to its minimum count, which is equivalent for
//!   "does this line match" and removes PCRE2's backtracking from every
//!   start position (see `translate_leading`).
//!
//! Anything outside this whitelist (class set operations, nested classes,
//! `\<`/`\>`/`\b{..}`, Unicode classes, octal, inline flags) is an error, never
//! a guess.

use anyhow::{bail, ensure};
use regex_syntax::ast::{self, Ast, ClassSet, ClassSetItem, LiteralKind};

/// A set of bytes.
#[derive(Clone, Copy, PartialEq, Eq)]
struct ByteSet([bool; 256]);

impl std::fmt::Debug for ByteSet {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.emit())
    }
}

impl ByteSet {
    const fn empty() -> Self {
        ByteSet([false; 256])
    }

    fn range(lo: u8, hi: u8) -> Self {
        let mut s = Self::empty();
        s.add_range(lo, hi);
        s
    }

    fn add_range(&mut self, lo: u8, hi: u8) {
        for b in lo..=hi {
            self.0[b as usize] = true;
        }
    }

    fn union(&mut self, other: &ByteSet) {
        for (a, b) in self.0.iter_mut().zip(other.0.iter()) {
            *a |= *b;
        }
    }

    fn negate(&mut self) {
        for a in &mut self.0 {
            *a = !*a;
        }
    }

    /// ASCII simple case folding: add the other case of every ASCII letter.
    fn fold(&mut self) {
        for b in b'A'..=b'Z' {
            let (u, l) = (b as usize, b.to_ascii_lowercase() as usize);
            let any = self.0[u] || self.0[l];
            self.0[u] = any;
            self.0[l] = any;
        }
    }

    fn fold_and_negate(&mut self, case_insensitive: bool, negated: bool) {
        if case_insensitive {
            self.fold();
        }
        if negated {
            self.negate();
        }
    }

    /// A positive PCRE2 class (or `(?!)` when empty). `\n` is always left
    /// out: lines never contain it, and leaving it out keeps a match inside
    /// one line whatever buffer strategy grep uses.
    fn emit(&self) -> String {
        let mut set = *self;
        set.0[b'\n' as usize] = false;
        let set = set;
        let mut out = String::from("[");
        let mut any = false;
        let mut b = 0usize;
        while b < 256 {
            if !set.0[b] {
                b += 1;
                continue;
            }
            let lo = b;
            while b + 1 < 256 && set.0[b + 1] {
                b += 1;
            }
            any = true;
            out.push_str(&format!("\\x{lo:02X}"));
            if b > lo {
                out.push_str(&format!("-\\x{b:02X}"));
            }
            b += 1;
        }
        if !any {
            return "(?!)".to_owned();
        }
        out.push(']');
        out
    }
}

/// ASCII class sets, as in POSIX and `(?-u)` Rust.
fn ascii_class(kind: &ast::ClassAsciiKind) -> ByteSet {
    use ast::ClassAsciiKind::*;
    let mut s = ByteSet::empty();
    let ranges: &[(u8, u8)] = match kind {
        Alnum => &[(b'0', b'9'), (b'A', b'Z'), (b'a', b'z')],
        Alpha => &[(b'A', b'Z'), (b'a', b'z')],
        Ascii => &[(0x00, 0x7F)],
        Blank => &[(b'\t', b'\t'), (b' ', b' ')],
        Cntrl => &[(0x00, 0x1F), (0x7F, 0x7F)],
        Digit => &[(b'0', b'9')],
        Graph => &[(b'!', b'~')],
        Lower => &[(b'a', b'z')],
        Print => &[(b' ', b'~')],
        Punct => &[(b'!', b'/'), (b':', b'@'), (b'[', b'`'), (b'{', b'~')],
        Space => &[(b'\t', b'\r'), (b' ', b' ')],
        Upper => &[(b'A', b'Z')],
        Word => &[(b'0', b'9'), (b'A', b'Z'), (b'_', b'_'), (b'a', b'z')],
        Xdigit => &[(b'0', b'9'), (b'A', b'F'), (b'a', b'f')],
    };
    for &(lo, hi) in ranges {
        s.add_range(lo, hi);
    }
    s
}

fn perl_class(c: &ast::ClassPerl) -> ByteSet {
    let mut s = ascii_class(&match c.kind {
        ast::ClassPerlKind::Digit => ast::ClassAsciiKind::Digit,
        ast::ClassPerlKind::Space => ast::ClassAsciiKind::Space,
        ast::ClassPerlKind::Word => ast::ClassAsciiKind::Word,
    });
    // Perl ASCII classes are closed under ASCII case folding.
    if c.negated {
        s.negate();
    }
    s
}

/// The bytes a literal stands for under `(?-u)`.
fn literal_bytes(lit: &ast::Literal) -> anyhow::Result<Vec<u8>> {
    match lit.kind {
        LiteralKind::Octal => bail!("octal escapes are not supported"),
        LiteralKind::HexFixed(ast::HexLiteralKind::X) => {
            // `\xHH`: a raw byte under (?-u).
            Ok(vec![u8::try_from(lit.c)?])
        }
        _ => {
            let mut buf = [0u8; 4];
            Ok(lit.c.encode_utf8(&mut buf).as_bytes().to_vec())
        }
    }
}

/// A literal used inside a bracketed class must be one byte.
fn class_byte(lit: &ast::Literal) -> anyhow::Result<u8> {
    let bytes = literal_bytes(lit)?;
    ensure!(
        bytes.len() == 1,
        "non-ASCII character {:?} in a byte class is not allowed",
        lit.c
    );
    Ok(bytes[0])
}

fn emit_byte(out: &mut String, b: u8) {
    if b.is_ascii_alphanumeric() || b == b'_' {
        out.push(b as char);
    } else {
        out.push_str(&format!("\\x{b:02X}"));
    }
}

fn class_item(item: &ClassSetItem, ci: bool) -> anyhow::Result<ByteSet> {
    Ok(match item {
        ClassSetItem::Empty(_) => ByteSet::empty(),
        ClassSetItem::Literal(l) => {
            let b = class_byte(l)?;
            ByteSet::range(b, b)
        }
        ClassSetItem::Range(r) => {
            let (lo, hi) = (class_byte(&r.start)?, class_byte(&r.end)?);
            ensure!(lo <= hi, "invalid class range");
            ByteSet::range(lo, hi)
        }
        ClassSetItem::Ascii(a) => {
            let mut s = ascii_class(&a.kind);
            s.fold_and_negate(ci, a.negated);
            s
        }
        ClassSetItem::Perl(p) => perl_class(p),
        ClassSetItem::Unicode(_) => bail!("Unicode classes are not supported under (?-u)"),
        ClassSetItem::Bracketed(_) => bail!("nested bracketed classes are not supported"),
        ClassSetItem::Union(u) => {
            let mut s = ByteSet::empty();
            for it in &u.items {
                s.union(&class_item(it, ci)?);
            }
            s
        }
    })
}

/// The byte set of an AST that always matches exactly one byte: a one-byte
/// literal, `.`, a class, or a group or alternation made only of those
/// (`(a|b)`, `(?:[a-z]|_)`). Sets are case-folded under `ci`, which is what
/// grep's `-i` does to them anyway. `None` for anything else.
fn single_byte_set(ast: &Ast, ci: bool) -> anyhow::Result<Option<ByteSet>> {
    Ok(match ast {
        Ast::Literal(lit) => {
            let bytes = literal_bytes(lit)?;
            if bytes.len() != 1 {
                return Ok(None);
            }
            let mut s = ByteSet::range(bytes[0], bytes[0]);
            s.fold_and_negate(ci, false);
            Some(s)
        }
        Ast::Dot(_) => {
            let mut s = ByteSet::range(b'\n', b'\n');
            s.negate();
            Some(s)
        }
        Ast::ClassPerl(p) => Some(perl_class(p)),
        Ast::ClassBracketed(b) => match &b.kind {
            ClassSet::Item(item) => {
                let mut s = class_item(item, ci)?;
                s.fold_and_negate(ci, b.negated);
                Some(s)
            }
            ClassSet::BinaryOp(_) => None,
        },
        Ast::Group(g) => {
            if let ast::GroupKind::NonCapturing(flags) = &g.kind
                && !flags.items.is_empty()
            {
                return Ok(None);
            }
            single_byte_set(&g.ast, ci)?
        }
        Ast::Alternation(a) => {
            let mut set = ByteSet::empty();
            for sub in &a.asts {
                let Some(s) = single_byte_set(sub, ci)? else {
                    return Ok(None);
                };
                set.union(&s);
            }
            Some(set)
        }
        _ => None,
    })
}

/// The set as one bare class, unless it is empty (then `(?!)`, which must
/// stay grouped under a quantifier).
fn bare_class(set: Option<ByteSet>) -> Option<String> {
    set.map(|s| s.emit()).filter(|e| e.starts_with('['))
}

/// Emit `inner` followed by the quantifier `suffix`.
///
/// A single-byte atom is repeated bare (`[a-z]+`, not `(?:[a-z])+`): PCRE2
/// only auto-possessifies a bare atom, and without that `[a-z]+[A-Z]`
/// backtracks quadratically on a long lowercase line (seconds per 100 kB
/// line). The empty class `(?!)` and multi-byte sequences stay grouped. A
/// group or an alternation of single bytes (`(a|b)+`) is folded into one
/// bare class for the same reason: `(?:(?:a|b))+Bcd` backtracks for minutes
/// on a 600 kB line of `a`.
fn emit_repeated(inner_ast: &Ast, ci: bool, suffix: &str, out: &mut String) -> anyhow::Result<()> {
    let mut inner = String::new();
    let single_byte_atom = match inner_ast {
        Ast::Group(_) | Ast::Alternation(_) => match bare_class(single_byte_set(inner_ast, ci)?) {
            Some(class) => {
                inner = class;
                true
            }
            None => false,
        },
        _ => false,
    };
    if !single_byte_atom {
        translate_ast(inner_ast, ci, &mut inner)?;
    }
    let single_byte_atom = single_byte_atom
        || match inner_ast {
            Ast::Dot(_) | Ast::ClassPerl(_) | Ast::ClassBracketed(_) => inner.starts_with('['),
            Ast::Literal(lit) => literal_bytes(lit)?.len() == 1,
            _ => false,
        };
    if single_byte_atom {
        out.push_str(&inner);
    } else {
        out.push_str("(?:");
        out.push_str(&inner);
        out.push(')');
    }
    out.push_str(suffix);
    Ok(())
}

/// The minimum count of a repetition.
fn min_count(r: &ast::Repetition) -> u32 {
    match &r.op.kind {
        ast::RepetitionKind::ZeroOrOne | ast::RepetitionKind::ZeroOrMore => 0,
        ast::RepetitionKind::OneOrMore => 1,
        ast::RepetitionKind::Range(
            ast::RepetitionRange::Exactly(n)
            | ast::RepetitionRange::AtLeast(n)
            | ast::RepetitionRange::Bounded(n, _),
        ) => *n,
    }
}

/// Translate `ast` in **leading position**: nothing, not even an assertion,
/// precedes it in any match, and a line matches when *some* match exists.
///
/// There a repetition `X{n,m}` (also `X*`, `X+`, `X?`, lazy or not) can be
/// replaced by `X{n}`: if `X^k S` matches at `i` for some `k ≥ n`, then
/// `X^n S` matches where the last `n` repetitions start, and conversely.
/// With `n = 0` the element vanishes and the next one becomes leading. So
/// `(ab)+c` becomes `abc` and `(?:ab|ba)*ZC$` becomes `ZC$`, which removes
/// PCRE2's quadratic backtracking from every start position of a long line
/// (`(?:ab)+c` on a 1 MiB `abab…` line ran for over a minute). The rewrite
/// stops at the first element that is not a repetition; groups and
/// alternation branches in leading position are rewritten recursively.
fn translate_leading(ast: &Ast, ci: bool, out: &mut String) -> anyhow::Result<()> {
    match ast {
        Ast::Repetition(r) => match min_count(r) {
            0 => Ok(()),
            1 => match &*r.ast {
                // One copy: the copy itself is leading.
                Ast::Group(_) | Ast::Alternation(_) | Ast::Concat(_)
                    if bare_class(single_byte_set(&r.ast, ci)?).is_none() =>
                {
                    out.push_str("(?:");
                    translate_leading(&r.ast, ci, out)?;
                    out.push(')');
                    Ok(())
                }
                inner => emit_repeated(inner, ci, "", out),
            },
            n => emit_repeated(&r.ast, ci, &format!("{{{n}}}"), out),
        },
        Ast::Group(g) => {
            if let ast::GroupKind::NonCapturing(flags) = &g.kind {
                ensure!(flags.items.is_empty(), "inline flags are not allowed");
            }
            out.push_str("(?:");
            translate_leading(&g.ast, ci, out)?;
            out.push(')');
            Ok(())
        }
        Ast::Alternation(a) => {
            if let Some(class) = bare_class(single_byte_set(ast, ci)?) {
                out.push_str(&class);
                return Ok(());
            }
            out.push_str("(?:");
            for (i, sub) in a.asts.iter().enumerate() {
                if i > 0 {
                    out.push('|');
                }
                translate_leading(sub, ci, out)?;
            }
            out.push(')');
            Ok(())
        }
        Ast::Concat(c) => {
            let mut rest = c.asts.iter().skip_while(|a| matches!(a, Ast::Empty(_)));
            while let Some(first) = rest.next() {
                let vanishes = matches!(first, Ast::Repetition(r) if min_count(r) == 0);
                if vanishes {
                    continue;
                }
                translate_leading(first, ci, out)?;
                for sub in rest {
                    translate_ast(sub, ci, out)?;
                }
                break;
            }
            Ok(())
        }
        _ => translate_ast(ast, ci, out),
    }
}

fn translate_ast(ast: &Ast, ci: bool, out: &mut String) -> anyhow::Result<()> {
    match ast {
        Ast::Empty(_) => {}
        Ast::Flags(_) => bail!("inline flags are not allowed"),
        Ast::Literal(lit) => {
            let bytes = literal_bytes(lit)?;
            if bytes.len() == 1 {
                emit_byte(out, bytes[0]);
            } else {
                out.push_str("(?:");
                for b in bytes {
                    emit_byte(out, b);
                }
                out.push(')');
            }
        }
        Ast::Dot(_) => {
            let mut s = ByteSet::range(b'\n', b'\n');
            s.negate();
            out.push_str(&s.emit());
        }
        Ast::Assertion(a) => {
            use ast::AssertionKind::*;
            out.push_str(match a.kind {
                StartLine | StartText => "^",
                EndLine | EndText => "$",
                WordBoundary => "\\b",
                NotWordBoundary => "\\B",
                _ => bail!("assertion {:?} is not supported", a.kind),
            });
        }
        Ast::ClassUnicode(_) => bail!("Unicode classes are not supported under (?-u)"),
        Ast::ClassPerl(p) => out.push_str(&perl_class(p).emit()),
        Ast::ClassBracketed(b) => {
            let mut s = match &b.kind {
                ClassSet::Item(item) => class_item(item, ci)?,
                ClassSet::BinaryOp(_) => bail!("class set operations are not supported"),
            };
            s.fold_and_negate(ci, b.negated);
            out.push_str(&s.emit());
        }
        Ast::Repetition(r) => {
            let mut suffix = match &r.op.kind {
                ast::RepetitionKind::ZeroOrOne => "?".to_owned(),
                ast::RepetitionKind::ZeroOrMore => "*".to_owned(),
                ast::RepetitionKind::OneOrMore => "+".to_owned(),
                ast::RepetitionKind::Range(ast::RepetitionRange::Exactly(n)) => format!("{{{n}}}"),
                ast::RepetitionKind::Range(ast::RepetitionRange::AtLeast(n)) => format!("{{{n},}}"),
                ast::RepetitionKind::Range(ast::RepetitionRange::Bounded(n, m)) => {
                    format!("{{{n},{m}}}")
                }
            };
            if !r.greedy {
                suffix.push('?');
            }
            emit_repeated(&r.ast, ci, &suffix, out)?;
        }
        Ast::Group(g) => {
            if let ast::GroupKind::NonCapturing(flags) = &g.kind {
                ensure!(flags.items.is_empty(), "inline flags are not allowed");
            }
            out.push_str("(?:");
            translate_ast(&g.ast, ci, out)?;
            out.push(')');
        }
        Ast::Alternation(a) => {
            if let Some(class) = bare_class(single_byte_set(ast, ci)?) {
                out.push_str(&class);
                return Ok(());
            }
            out.push_str("(?:");
            for (i, sub) in a.asts.iter().enumerate() {
                if i > 0 {
                    out.push('|');
                }
                translate_ast(sub, ci, out)?;
            }
            out.push(')');
        }
        Ast::Concat(c) => {
            for sub in &c.asts {
                translate_ast(sub, ci, out)?;
            }
        }
    }
    Ok(())
}

/// Translate the regex `body` (a query's regex pattern, without flags) to a
/// PCRE2 pattern for `grep -P` under `LC_ALL=C`. Pass `case_insensitive`
/// exactly when grep will be run with `-i`.
// TODO: PCRE2's compile-size limit makes large counted repetitions of groups
// (e.g. `(n.){2000}`) fail loudly in grep; the queries lane's dialect validator should
// cap repetition and reject the unsupported constructs listed above.
pub fn to_pcre2(body: &str, case_insensitive: bool) -> anyhow::Result<String> {
    let ast = ast::parse::Parser::new()
        .parse(body)
        .map_err(|e| anyhow::anyhow!("parsing {body:?}: {e}"))?;
    let mut out = String::new();
    translate_leading(&ast, case_insensitive, &mut out)
        .map_err(|e| anyhow::anyhow!("translating {body:?} to PCRE2: {e}"))?;
    ensure!(
        !out.is_empty(),
        "translating {body:?} to PCRE2: the pattern can match the empty string"
    );
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn t(body: &str) -> String {
        to_pcre2(body, false).unwrap()
    }

    /// Translate `x<body>`: `body` is then not in leading position, so this
    /// shows the plain translation; returns it without the `x`.
    fn inner(body: &str) -> String {
        let out = to_pcre2(&format!("x{body}"), false).unwrap();
        out.strip_prefix('x').unwrap().to_owned()
    }

    #[test]
    fn literals_and_groups() {
        assert_eq!(t("abc_9"), "abc_9");
        assert_eq!(t("a.b"), "a[\\x00-\\x09\\x0B-\\xFF]b");
        assert_eq!(t("\\{x\\}"), "\\x7Bx\\x7D");
        assert_eq!(inner("é+"), "(?:(?:\\xC3\\xA9))+");
        assert_eq!(t("\\xE9"), "\\xE9");
        assert_eq!(t("\\x{E9}"), "(?:\\xC3\\xA9)");
        assert_eq!(t("\\v"), "\\x0B");
        assert_eq!(inner("(foo|bar)?"), "(?:(?:(?:foo|bar)))?");
        assert_eq!(t("(?P<n>a)"), "(?:a)");
        assert_eq!(inner("a{2,5}?"), "a{2,5}?");
        assert_eq!(t("ab+"), "ab+");
        assert_eq!(inner("[a-z]+[A-Z]"), "[\\x61-\\x7A]+[\\x41-\\x5A]");
        assert_eq!(inner(".*"), "[\\x00-\\x09\\x0B-\\xFF]*");
        assert_eq!(inner("[\\n]*"), "(?:(?!))*");
        assert_eq!(inner("(ab)+"), "(?:(?:ab))+");
        assert_eq!(t("^a$"), "^a$");
        assert_eq!(t("\\Aa\\z"), "^a$");
        assert_eq!(t("\\ba\\B"), "\\ba\\B");
        // Groups and alternations of single bytes repeat as one bare class.
        assert_eq!(inner("(a|b)+Bcd"), "[\\x61-\\x62]+Bcd");
        assert_eq!(inner("(?:[a-z]|_)*"), "[\\x5F\\x61-\\x7A]*");
        assert_eq!(inner("(a)+"), "[\\x61]+");
        assert_eq!(t("a|b"), "[\\x61-\\x62]");
        assert_eq!(inner("(a|bc)+"), "(?:(?:(?:a|bc)))+");
        assert_eq!(inner("(a|é)+"), "(?:(?:(?:a|(?:\\xC3\\xA9))))+");
        assert_eq!(inner("([\\n]|[\\n])+"), "(?:(?:(?:(?!)|(?!))))+");
        assert_eq!(
            to_pcre2("x(a|B)+", true).unwrap(),
            "x[\\x41-\\x42\\x61-\\x62]+"
        );
    }

    #[test]
    fn leading_repetitions_are_reduced_to_their_minimum() {
        // The finding: `(ab)+c` backtracked for over a minute per 1 MiB line.
        assert_eq!(t("(ab)+c"), "(?:(?:ab))c");
        assert_eq!(t("(ab)+ZC"), "(?:(?:ab))ZC");
        assert_eq!(t("(?:ab|ba)*ZC$"), "ZC$");
        assert_eq!(t("a*b+c"), "bc");
        assert_eq!(
            t("[a-z]+[a-z0-9]+X"),
            "[\\x61-\\x7A][\\x30-\\x39\\x61-\\x7A]+X"
        );
        assert_eq!(t("a{3,}b"), "a{3}b");
        assert_eq!(t("(?:ab){2,5}?c"), "(?:(?:ab)){2}c");
        assert_eq!(t("(?:a+b)+c"), "(?:(?:ab))c");
        assert_eq!(t("(x+|y)z"), "(?:(?:x|y))z");
        assert_eq!(t("a+|b*c"), "(?:a|c)");
        assert_eq!(t("é+x"), "(?:(?:\\xC3\\xA9))x");
        assert_eq!(t("(ab)+"), "(?:(?:ab))");
        // Not leading: an anchor or a word boundary comes first.
        assert_eq!(t("^(ab)+c"), "^(?:(?:ab))+c");
        assert_eq!(t("\\b(ab)+c"), "\\b(?:(?:ab))+c");
        assert_eq!(t("x(ab)+c"), "x(?:(?:ab))+c");
        // Under -i the reduced pattern is still folded by grep itself.
        assert_eq!(
            to_pcre2("(a|B)+c", true).unwrap(),
            "[\\x41-\\x42\\x61-\\x62]c"
        );
    }

    #[test]
    fn classes() {
        assert_eq!(t("\\d"), "[\\x30-\\x39]");
        assert_eq!(t("\\s"), "[\\x09\\x0B-\\x0D\\x20]");
        assert_eq!(t("[\\n]"), "(?!)");
        assert_eq!(t("[^\\x00-\\xFF]"), "(?!)");
        assert_eq!(t("[[:^alpha:]0]"), t("[^A-Za-z]"));
        // Case folding happens before negation.
        assert_eq!(
            to_pcre2("[^a]", true).unwrap(),
            to_pcre2("[^aA]", false).unwrap()
        );
        // [[:^lower:]] folds at the item: non-letters, not everything.
        assert_eq!(
            to_pcre2("[[:^lower:]]", true).unwrap(),
            to_pcre2("[^A-Za-z]", false).unwrap()
        );
    }

    #[test]
    fn rejects_unsupported() {
        for bad in [
            "[a-z&&[^aeiou]]",
            "[a[bc]]",
            "\\<foo",
            "foo\\>",
            "\\b{start}x",
            "\\pL",
            "[é]",
            "(?i)a",
            "(?i:a)",
            "(",
        ] {
            assert!(to_pcre2(bad, false).is_err(), "{bad}");
        }
    }
}
