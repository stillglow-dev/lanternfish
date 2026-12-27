//! Gradle, statically: Groovy and Kotlin DSL scripts are tokenized and only
//! literal shapes are recognized, never evaluated.
//!
//! - `settings.gradle(.kts)`: `rootProject.name`, `include(...)`,
//!   `includeBuild(...)`, `project(":x").projectDir / .name`.
//! - Build scripts (`build.gradle(.kts)` or `<dir>/<dir>.gradle(.kts)`):
//!   `dependencies {}` blocks (string, map, `platform` / `enforcedPlatform`,
//!   `project(":x")`, `projects.x` accessors, `libs.*` catalog accessors and
//!   bundles, `kotlin("x")`), `plugins {}`, `group` / `version`,
//!   `archivesName`, publishing `artifactId` / `coordinates(...)`, simple
//!   `val` / `def` / `ext` string variables, and top-level string
//!   constants of build-logic Kotlin. `dependencies {}` inside the root's
//!   `allprojects {}` / `subprojects {}` / `configure(subprojects.filter
//!   { ... }) {}` land on the projects they configure (minus those the
//!   filter visibly rules out), cited in the root script.
//! - Precompiled convention plugins (`src/main/kotlin/<id>.gradle.kts`):
//!   their `group` / `version` flow into every project that applies them.
//! - `gradle.properties`: `GROUP`, `group`, `VERSION_NAME`, `version`,
//!   `POM_ARTIFACT_ID`, and every key as a variable.
//! - `gradle/<name>.versions.toml`: libraries, bundles, plugins, versions.
//! - `gradle.lockfile`: locked versions.

use std::collections::{BTreeMap, HashMap, HashSet};

use super::gradle_rows::{Builds, Row, RowVersion};
use super::{Out, at, dep, gradle_reach, join, maven_coord, toml, version_constraint};

mod away;
mod bare;
mod cond;
pub(super) mod coords;
mod given;
mod helper;
mod holder;
mod joined;
pub(in crate::jvm) mod known;
mod layout;
mod names;
mod places;
pub(in crate::jvm) mod plugins;
mod pubs;
pub(in crate::jvm) mod reaches;
pub(in crate::jvm) mod rule;
mod runs;
mod unread;
mod values;
use coords::Part;
pub(super) use coords::sets_of_code;
#[cfg(test)]
pub(in crate::jvm) use given::MAX_GIVEN;
use joined::{Here, Heres};
pub(in crate::jvm) use layout::sets_folder;
use layout::{At, Layout, Placed};
pub(in crate::jvm) use places::is_control;
#[cfg(test)]
pub(in crate::jvm) use pubs::MAX_BARE;
#[cfg(test)]
pub(in crate::jvm) use reaches::MAX_ANY;
pub(in crate::jvm) use rule::is_keyword;
#[cfg(test)]
pub(in crate::jvm) use unread::{MAX_CONVENTIONS, MAX_FILTERS, MAX_FOLLOWED};

use crate::model::{
    BuildSystem, Confidence, Constraint, Coordinate, DepSource, DiagCode, Ecosystem, Module,
    ModuleIdx, ModuleRole, Provenance, Publication, Published, Resolution, Scope, Severity,
    computed_name,
};
use crate::parser::{ParseInput, SourceFile, basename, classify_role, dirname, ups};

/// Stands in for an escaped `\$` inside a string literal.
pub(super) const ESCAPED_DOLLAR: char = '\u{E000}';
/// Follows a string without its closing quote, as a token of its own.
const BROKEN: char = '\u{FFFE}';
pub(crate) const NO_MATCH: usize = usize::MAX;
/// Template expansions (references resolved) per top-level value.
pub(super) const EXPANSION_BUDGET: usize = 10_000;
/// Longest expanded string.
pub(super) const MAX_EXPANDED_LEN: usize = 64 * 1024;
/// Marker for a reference abandoned by the budget or length cap.
pub(super) const EXPANSION_CAP: &str = "<expansion cap>";

// ---------------------------------------------------------------- lexer

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Kind {
    Ident,
    Str,
    Num,
    Punct,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Tok {
    pub(crate) kind: Kind,
    pub(crate) text: String,
    pub(crate) line: u32,
    /// A double-quoted string (templates `$x` / `${x}` apply).
    pub(crate) interp: bool,
}

impl Tok {
    pub(crate) fn is_p(&self, c: char) -> bool {
        self.kind == Kind::Punct && self.text.len() == c.len_utf8() && self.text.starts_with(c)
    }

    pub(crate) fn is_id(&self, s: &str) -> bool {
        self.kind == Kind::Ident && self.text == s
    }

    pub(super) fn is_open(&self) -> bool {
        self.is_p('(') || self.is_p('[') || self.is_p('{')
    }
}

/// The brackets that are open where a script is read, for [`Self::ends`].
#[derive(Default)]
struct Opened {
    /// By bracket: its character, and whether it is the head of an `if`, a
    /// `for` or a `while`.
    open: Vec<(char, bool)>,
    /// The last bracket that was closed is such a head.
    head: bool,
    seen: usize,
}

impl Opened {
    /// Whether a line end after `toks`, before `next`, ends a statement.
    fn ends(&mut self, toks: &[Tok], next: char) -> bool {
        for (k, t) in toks.iter().enumerate().skip(self.seen) {
            crate::work::step(1);
            if t.is_open() {
                let before = k.checked_sub(1).and_then(|b| toks.get(b));
                let head = before.is_some_and(|b| {
                    b.kind == Kind::Ident && t.is_p('(') && places::is_control(&b.text)
                });
                self.open.push((t.text.chars().next().unwrap_or('('), head));
            } else if [')', ']', '}'].iter().any(|&c| t.is_p(c)) {
                self.head = self.open.pop().is_some_and(|b| b.1);
            }
        }
        self.seen = toks.len();
        let Some(last) = toks.last() else {
            return false;
        };
        let goes_on = [
            '.', ',', '=', '+', '-', '*', '/', '(', '[', '{', '}', ';', ':', '?', '&', '|', '!',
            '<',
        ];
        self.open.last().is_none_or(|b| b.0 == '{')
            && !goes_on.iter().any(|&c| last.is_p(c))
            && !last.is_id("else")
            && !(last.is_p(')') && self.head)
            && !['.', '?', ':', ',', ')', ']', '}', '=', '&', '|', ';'].contains(&next)
    }
}

pub(crate) fn lex(src: &str, kotlin: bool, max_nesting: usize) -> Vec<Tok> {
    let cs: Vec<char> = src.chars().collect();
    let at = |k: usize| cs.get(k).copied();
    let mut toks = Vec::new();
    let mut i = 0usize;
    let mut line = 1u32;
    // Groovy ends a line, and a comment on it, at a carriage return alone
    // too. Kotlin ends a comment at a line feed only. What cites a line counts
    // line feeds, so such a line end is a `;` here.
    let alone = |i: usize| !kotlin && at(i) == Some('\r') && at(i + 1) != Some('\n');
    let mut returned = false;
    let mut opened = Opened::default();
    while let Some(c) = at(i) {
        let comment = c == '/' && matches!(at(i + 1), Some('/' | '*'));
        if returned && !c.is_whitespace() && !comment {
            returned = false;
            if opened.ends(&toks, c) {
                toks.push(Tok {
                    kind: Kind::Punct,
                    text: ";".into(),
                    line,
                    interp: false,
                });
            }
        }
        if c == '\n' {
            line = line.saturating_add(1);
            i += 1;
            returned = false;
        } else if c.is_whitespace() {
            returned |= alone(i);
            i += 1;
        } else if c == '/' && at(i + 1) == Some('/') {
            while at(i).is_some_and(|c| c != '\n') && !alone(i) {
                i += 1;
            }
        } else if c == '/' && at(i + 1) == Some('*') {
            i += 2;
            let mut depth = 1usize;
            while let Some(c) = at(i) {
                if c == '\n' {
                    line = line.saturating_add(1);
                }
                if c == '*' && at(i + 1) == Some('/') {
                    i += 2;
                    depth -= 1;
                    if depth == 0 {
                        break;
                    }
                    continue;
                }
                if kotlin && c == '/' && at(i + 1) == Some('*') && depth < max_nesting {
                    depth += 1;
                    i += 2;
                    continue;
                }
                i += 1;
            }
        } else if c == '#' && i == 0 && at(1) == Some('!') {
            while at(i).is_some_and(|c| c != '\n') && !alone(i) {
                i += 1;
            }
        } else if c == '"' || c == '\'' {
            let start_line = line;
            let triple = at(i + 1) == Some(c) && at(i + 2) == Some(c);
            let raw = triple && kotlin;
            i += if triple { 3 } else { 1 };
            let mut s = String::new();
            let mut closed = false;
            while let Some(d) = at(i) {
                if triple {
                    if d == c && at(i + 1) == Some(c) && at(i + 2) == Some(c) {
                        i += 3;
                        closed = true;
                        break;
                    }
                } else if d == c {
                    i += 1;
                    closed = true;
                    break;
                } else if d == '\n' {
                    break; // unterminated: stop at the line end
                }
                if d == '\\' && !raw {
                    if let Some((said, end)) = unicode_escape(&cs, i, kotlin) {
                        s.push(if said == '$' { ESCAPED_DOLLAR } else { said });
                        i = end;
                        continue;
                    }
                    match at(i + 1) {
                        Some('$') => s.push(ESCAPED_DOLLAR),
                        Some('n') => s.push('\n'),
                        Some('t') => s.push('\t'),
                        Some('r') => s.push('\r'),
                        Some('b') => s.push('\u{8}'),
                        Some('f') if !kotlin => s.push('\u{c}'),
                        Some('\n') => line = line.saturating_add(1),
                        Some(x) => s.push(x),
                        None => {}
                    }
                    i += 2;
                    continue;
                }
                if c == '"' && d == '$' && at(i + 1) == Some('{') {
                    // Copy a template verbatim, skipping nested strings.
                    s.push_str("${");
                    i += 2;
                    let mut depth = 1usize;
                    while let Some(e) = at(i) {
                        if e == '\n' {
                            line = line.saturating_add(1);
                        }
                        if e == '{' {
                            depth += 1;
                            if depth > max_nesting {
                                break;
                            }
                        } else if e == '}' {
                            depth -= 1;
                            if depth == 0 {
                                s.push('}');
                                i += 1;
                                break;
                            }
                        } else if e == '"' || e == '\'' {
                            s.push(e);
                            i += 1;
                            while let Some(g) = at(i) {
                                s.push(g);
                                i += 1;
                                if g == '\\' {
                                    if let Some(h) = at(i) {
                                        s.push(h);
                                        i += 1;
                                    }
                                    continue;
                                }
                                if g == e || g == '\n' {
                                    break;
                                }
                            }
                            continue;
                        }
                        s.push(e);
                        i += 1;
                    }
                    continue;
                }
                if d == '\n' {
                    line = line.saturating_add(1);
                }
                // `"$a.b"` is `${a}.b` in Kotlin, and `${a.b}` in Groovy.
                if kotlin && c == '"' && d == '$' {
                    let starts = |c: char| c.is_alphabetic() || c == '_';
                    let mut end = i + 1;
                    while at(end).is_some_and(|c| c.is_alphanumeric() || c == '_') {
                        end += 1;
                    }
                    if at(i + 1).is_some_and(starts)
                        && at(end) == Some('.')
                        && at(end + 1).is_some_and(starts)
                    {
                        s.push_str("${");
                        s.extend(cs.get(i + 1..end).unwrap_or_default());
                        s.push('}');
                        i = end;
                        continue;
                    }
                }
                s.push(d);
                i += 1;
            }
            toks.push(Tok {
                kind: Kind::Str,
                text: s,
                line: start_line,
                interp: c == '"',
            });
            if !closed {
                toks.push(Tok {
                    kind: Kind::Punct,
                    text: BROKEN.to_string(),
                    line: start_line,
                    interp: false,
                });
            }
        } else if let Some(end) = (c == '/' && !kotlin && takes_value(&toks))
            .then(|| slashy_end(&cs, i))
            .flatten()
        {
            // Groovy's `/string/`: its quotes and brackets are text.
            toks.push(Tok {
                kind: Kind::Str,
                text: cs.get(i + 1..end).unwrap_or(&[]).iter().collect(),
                line,
                interp: true,
            });
            i = end + 1;
        } else if c == '`' {
            i += 1;
            let mut s = String::new();
            while let Some(d) = at(i) {
                i += 1;
                if d == '`' || d == '\n' {
                    break;
                }
                s.push(d);
            }
            toks.push(Tok {
                kind: Kind::Ident,
                text: s,
                line,
                interp: false,
            });
        } else if c.is_alphabetic() || c == '_' || c == '$' {
            let mut s = String::new();
            while let Some(d) = at(i).filter(|d| d.is_alphanumeric() || *d == '_' || *d == '$') {
                s.push(d);
                i += 1;
            }
            toks.push(Tok {
                kind: Kind::Ident,
                text: s,
                line,
                interp: false,
            });
        } else if c.is_ascii_digit() {
            let mut s = String::new();
            while let Some(d) =
                at(i).filter(|d| d.is_ascii_alphanumeric() || *d == '_' || *d == '.')
            {
                s.push(d);
                i += 1;
            }
            toks.push(Tok {
                kind: Kind::Num,
                text: s,
                line,
                interp: false,
            });
        } else {
            toks.push(Tok {
                kind: Kind::Punct,
                text: c.to_string(),
                line,
                interp: false,
            });
            i += 1;
        }
    }
    toks
}

/// The character that `\u002d` at `at` is, and where it ends. Groovy takes more
/// than one `u`, and up to three octal digits (`\55`) too.
fn unicode_escape(cs: &[char], at: usize, kotlin: bool) -> Option<(char, usize)> {
    let digits = |from: usize, most: usize, radix: u32| {
        let of = cs.get(from..).unwrap_or_default().iter().take(most);
        let all: Vec<u32> = of.map_while(|c| c.to_digit(radix)).collect();
        let value = all.iter().fold(0, |sum, digit| sum * radix + digit);
        (value, all.len())
    };
    let hex = |at: usize| {
        let us = cs.get(at + 1..)?.iter().take_while(|c| **c == 'u').count();
        let from = at + 1 + us;
        let is_one = cs.get(at) == Some(&'\\') && (us == 1 || (us > 1 && !kotlin));
        let (value, count) = digits(from, 4, 16);
        (is_one && count == 4).then_some((value, from + 4))
    };
    if let Some((high, end)) = hex(at) {
        // Two of them can be one character.
        let low = hex(end).filter(|(low, _)| (0xdc00..0xe000).contains(low));
        if let Some((low, end)) = low.filter(|_| (0xd800..0xdc00).contains(&high)) {
            let one = 0x10000 + ((high - 0xd800) << 10) + (low - 0xdc00);
            return Some((char::from_u32(one)?, end));
        }
        return Some((
            char::from_u32(high).unwrap_or(char::REPLACEMENT_CHARACTER),
            end,
        ));
    }
    let most = match cs.get(at + 1)? {
        '0'..='3' => 3,
        '4'..='7' => 2,
        _ => return None,
    };
    let (value, count) = digits(at + 1, most, 8);
    (!kotlin).then_some((char::from_u32(value)?, at + 1 + count))
}

/// Whether a value can start after `toks`, so that a `/` does not divide.
fn takes_value(toks: &[Tok]) -> bool {
    toks.last().is_some_and(|t| {
        t.is_id("return")
            || ['(', ',', '=', '~', '[', '{', ':', '?', '!', ';', '&', '|']
                .iter()
                .any(|&c| t.is_p(c))
    })
}

/// The place of the `/` that ends the `/string/` at `i`, on the same line.
fn slashy_end(cs: &[char], i: usize) -> Option<usize> {
    let mut k = i + 1;
    loop {
        match cs.get(k)? {
            '\n' => return None,
            '\\' => k += 2,
            '/' => return Some(k),
            _ => k += 1,
        }
    }
}

/// For each bracket token, the index of its partner (or [`NO_MATCH`]).
pub(crate) fn matching(toks: &[Tok]) -> Vec<usize> {
    let mut m = vec![NO_MATCH; toks.len()];
    let mut stack: Vec<(char, usize)> = Vec::new();
    for (i, t) in toks.iter().enumerate() {
        if t.kind != Kind::Punct {
            continue;
        }
        let c = t.text.chars().next().unwrap_or(' ');
        let open = match c {
            '(' | '[' | '{' => {
                stack.push((c, i));
                continue;
            }
            ')' => '(',
            ']' => '[',
            '}' => '{',
            _ => continue,
        };
        if let Some(&(o, j)) = stack.last() {
            if o == open {
                stack.pop();
                if let Some(x) = m.get_mut(j) {
                    *x = i;
                }
                if let Some(x) = m.get_mut(i) {
                    *x = j;
                }
            }
        }
    }
    m
}

pub(super) fn text_of(toks: &[Tok]) -> String {
    let mut s = String::new();
    for t in toks {
        match t.kind {
            Kind::Str => {
                s.push('"');
                s.push_str(&t.text);
                s.push('"');
            }
            _ => s.push_str(&t.text),
        }
        if s.len() > 120 {
            s.push('…');
            break;
        }
    }
    s
}

/// [`val_of`], in which a text that is not read keeps its words apart, so that it can
/// be read as a chain: `property("x") as String`.
fn value_of(toks: &[Tok]) -> Val {
    match val_of(toks) {
        Val::Computed(text) if toks.len() <= MAX_NOTATION => {
            let near = toks.windows(2).any(|w| {
                w[0].kind == Kind::Ident && w[1].kind == Kind::Ident
                    || w[0].is_p(')') && w[1].kind == Kind::Ident
            });
            if !near {
                return Val::Computed(text);
            }
            let words: Vec<String> = toks
                .iter()
                .map(|t| text_of(std::slice::from_ref(t)))
                .collect();
            Val::Computed(words.join(" "))
        }
        v => v,
    }
}

/// Split on top-level commas.
pub(crate) fn split_commas(toks: &[Tok]) -> Vec<Vec<Tok>> {
    let mut out = Vec::new();
    let mut cur = Vec::new();
    let mut depth = 0usize;
    for t in toks {
        if t.is_open() {
            depth += 1;
        } else if t.is_p(')') || t.is_p(']') || t.is_p('}') {
            depth = depth.saturating_sub(1);
        } else if depth == 0 && t.is_p(',') {
            out.push(std::mem::take(&mut cur));
            continue;
        }
        cur.push(t.clone());
    }
    if !cur.is_empty() {
        out.push(cur);
    }
    out
}

/// End (exclusive) of the logical line starting at `start`: brackets are
/// skipped whole; the line ends at a newline not preceded by a continuation
/// token, or at `;` / `}` / (when `stop_at_brace`) `{` at depth 0, or at the
/// `else` of an `if` that is in front of `start`.
pub(super) fn logical_end(toks: &[Tok], m: &[usize], start: usize, stop_at_brace: bool) -> usize {
    let mut k = start;
    // The `if`s in it, each of which can have an `else` of its own.
    let mut ifs = 0usize;
    while let Some(t) = toks.get(k) {
        crate::work::step(1);
        if k > start && (t.is_p(';') || t.is_p('}') || (stop_at_brace && t.is_p('{'))) {
            return k;
        }
        if t.is_id("if") {
            ifs += 1;
        } else if t.is_id("else") && k > start {
            let Some(left) = ifs.checked_sub(1) else {
                return k;
            };
            ifs = left;
        }
        let mut last = k;
        if t.is_open() {
            match m.get(k).copied() {
                Some(c) if c != NO_MATCH && c > k => last = c,
                _ => return toks.len(),
            }
        }
        let Some(lt) = toks.get(last) else {
            return toks.len();
        };
        let Some(next) = toks.get(last + 1) else {
            return toks.len();
        };
        // In Groovy a `\` joins the next line to its own.
        let cont = [',', '.', '=', '+', '?', ':', '-', '*', '&', '|', '\\']
            .iter()
            .any(|&c| lt.is_p(c))
            || next.is_p('.')
            || next.is_p('?');
        if next.line > lt.line && !cont {
            return last + 1;
        }
        k = last + 1;
    }
    toks.len()
}

/// Arguments of a call whose callee is at `i`: `callee(...)` or Groovy's
/// command form `callee a, b` on the same line. Returns the argument
/// expressions and the end index.
pub(crate) fn call_args(toks: &[Tok], m: &[usize], i: usize) -> Option<(Vec<Vec<Tok>>, usize)> {
    let callee = toks.get(i)?;
    let next = toks.get(i + 1)?;
    if next.is_p('(') {
        let close = *m.get(i + 1)?;
        if close == NO_MATCH || close <= i + 1 {
            return None;
        }
        let inner = toks.get(i + 2..close)?;
        return Some((split_commas(inner), close + 1));
    }
    if next.line != callee.line || !matches!(next.kind, Kind::Str | Kind::Ident | Kind::Num) {
        return None;
    }
    let end = logical_end(toks, m, i + 1, true);
    let inner = toks.get(i + 1..end)?;
    Some((split_commas(inner), end))
}

/// The arguments of the command form of a call, which start at `i`; at most
/// `max` tokens of them.
pub(super) fn command<'t>(toks: &'t [Tok], m: &[usize], i: usize, max: usize) -> &'t [Tok] {
    let near = toks.get(..toks.len().min(i.saturating_add(max)));
    let near = near.unwrap_or(&[]);
    near.get(i..logical_end(near, m, i, true)).unwrap_or(&[])
}

// ---------------------------------------------------------------- scan

/// A value assigned in a script.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Val {
    /// A string literal (templates expand when `interp`).
    Lit { text: String, interp: bool },
    /// An identifier chain such as `versions.okio`.
    Ref(String),
    /// Anything else, kept as text for the diagnostic.
    Computed(String),
}

impl Val {
    /// Whether it is a text without any name in it.
    fn is_plain(&self) -> bool {
        matches!(self, Val::Lit { text, interp } if !(*interp && text.contains('$')))
    }
}

pub(super) fn val_of(toks: &[Tok]) -> Val {
    match toks {
        [t] if t.kind == Kind::Str => Val::Lit {
            text: t.text.clone(),
            interp: t.interp,
        },
        _ if !toks.is_empty()
            && toks.iter().enumerate().all(|(k, t)| {
                if k % 2 == 0 {
                    t.kind == Kind::Ident
                } else {
                    t.is_p('.')
                }
            })
            && toks.len() % 2 == 1 =>
        {
            Val::Ref(toks.iter().map(|t| t.text.as_str()).collect())
        }
        _ => Val::Computed(text_of(toks)),
    }
}

#[derive(Debug, Clone)]
struct RawGradleDep {
    config: String,
    args: Vec<Vec<Tok>>,
    line: u32,
    buildscript: bool,
    test_set: bool,
    /// Its first token.
    at: usize,
    /// The parameters around it that it is made with.
    bound: Vec<String>,
    /// The projects that it is for, when these are others than that of the
    /// script, or more: one is for each project that one of them reaches.
    to: Vec<Spread>,
    /// Whose names the ones in it are.
    names: Names,
    /// The blocks and loops over projects around it that are not what says which
    /// ones it is for: without a project in one, nothing in it runs.
    within: Vec<Spread>,
    /// Declared for projects that are not known.
    for_unknown: bool,
    /// What a `version { ... }` in its closure says.
    rich: Option<Rich>,
    /// What it is behind, by the place in [`Facts::conds`].
    conds: Vec<usize>,
}

/// A `version { ... }` block of a declaration.
#[derive(Debug, Clone)]
enum Rich {
    /// `strictly 'x'` or `require 'x'` alone.
    Plain(String),
    /// Anything else.
    Other,
}

/// Most tokens of the closure of a declaration that are looked at.
const MAX_OPTIONS: usize = 512;

/// What the closure of a declaration has of a `version { ... }`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum VersionBlock {
    None,
    /// One that always runs: its brackets.
    One(usize, usize),
    /// Several, one under a condition, or a closure that is too long.
    Unclear,
}

/// The `version { ... }` in the closure at `open` of a declaration.
pub(crate) fn version_block(toks: &[Tok], m: &[usize], open: usize) -> VersionBlock {
    let v = rule::View {
        toks,
        m,
        kotlin: false,
    };
    let close = v.pair(open).filter(|&c| v.p(open, '{') && c > open);
    let Some(close) = close else {
        return VersionBlock::None;
    };
    let mut found = VersionBlock::None;
    let mut deep = 0usize;
    for k in open + 1..close.min(open + MAX_OPTIONS) {
        crate::work::step(1);
        let Some(t) = toks.get(k) else { break };
        if t.is_open() {
            deep += 1;
        } else if [')', ']', '}'].iter().any(|&c| t.is_p(c)) {
            deep = deep.saturating_sub(1);
        }
        // A version by any other call is one that is not read.
        let sets = [
            "setVersion",
            "strictly",
            "require",
            "prefer",
            "reject",
            "rejectAll",
        ];
        let inside = matches!(found, VersionBlock::One(_, c) if k < c);
        let named = t.is_id("version") || (!inside && sets.iter().any(|w| t.is_id(w)));
        // `because(version)` only reads one.
        let used = !(v.p(k + 1, '{') || v.p(k + 1, '(') || v.p(k + 1, '='));
        if inside || !named || (used && t.is_id("version")) {
            continue;
        }
        let block = v.p(k + 1, '{').then(|| v.pair(k + 1)).flatten();
        // `version { ... }`, `it.version { ... }`, not behind `if (x)`.
        let start = v.chain_start(k);
        let first = start == k || (start + 2 == k && v.p(k - 1, '.'));
        let begins = v.begins(start)
            && !v.id(start.saturating_sub(1), "else")
            && !v.after_head(start.saturating_sub(1));
        let alone = t.is_id("version") && deep == 0 && first && begins;
        match block.filter(|_| alone && found == VersionBlock::None) {
            Some(c) => found = VersionBlock::One(k + 1, c),
            None => return VersionBlock::Unclear,
        }
    }
    match close > open + MAX_OPTIONS {
        true => VersionBlock::Unclear,
        false => found,
    }
}

/// What the closure at `open` of a declaration says of its version.
fn rich_of(toks: &[Tok], m: &[usize], open: usize) -> Option<Rich> {
    let inner = match version_block(toks, m, open) {
        VersionBlock::None => return None,
        VersionBlock::One(o, c) => toks.get(o + 1..c),
        VersionBlock::Unclear => return Some(Rich::Other),
    };
    let word = |t: &Tok| t.is_id("strictly") || t.is_id("require");
    let value = match inner.unwrap_or(&[]) {
        [w, s] | [w, _, s, _] if word(w) && s.kind == Kind::Str => Some(s),
        _ => None,
    };
    Some(match value.filter(|s| !s.text.contains('$')) {
        Some(s) => Rich::Plain(s.text.clone()),
        None => Rich::Other,
    })
}

/// Which projects of the build a cross-project block configures.
/// Whose the names are that a declaration uses.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Names {
    /// The project that it is for.
    Its,
    /// The project of the script, also when it is for another one:
    /// `project(":x").dependencies { ... }`.
    Script,
    /// One project that is not that of the script, or need not be. Its path,
    /// when that is known.
    Of(Option<String>),
}

/// The projects that a statement in some blocks is for.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Targets {
    /// That of the script.
    Own,
    These(Vec<Spread>),
    Unknown,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct Spread {
    /// The declaring project itself too (`allprojects`).
    with_self: bool,
    /// Those of the root, whatever project the script is of:
    /// `rootProject.allprojects`.
    of_root: bool,
    /// Projects a `configure(... .filter { ... })` predicate rules out.
    excl: Vec<Excl>,
    /// Something else, which is not read, can rule out more of them.
    open: bool,
}

/// Most projects that are read of a list of them.
const MAX_LISTED: usize = 32;

impl Block {
    /// Whether it is one for several projects.
    fn is_cross(&self) -> bool {
        match self.name.as_str() {
            "allprojects" | "subprojects" => true,
            // `x.configure { ... }` is for `x`, a task or the like, and
            // `extensions.configure(X)` for an extension.
            "configure" => !self.head.is_empty() && self.whose != Of::Other,
            _ => false,
        }
    }

    /// Whether it is for all of them (`allprojects`) or for those below one.
    fn with_self(&self) -> Option<bool> {
        let over = match self.name.as_str() {
            "configure" => self.head.first()?.text.as_str(),
            n => n,
        };
        match over {
            "allprojects" => Some(true),
            "subprojects" => Some(false),
            _ => None,
        }
    }

    /// The projects that it is for. `around`: those of the block that it is
    /// in, when that is for others than the project of the script.
    fn spread_in(&self, around: Option<On>) -> Option<Spread> {
        let mut with_self = self.with_self()?;
        let (mut excl, mut open) = filter_exclusions(&self.head);
        let mut of_root = false;
        let anywhere =
            self.whose == Of::Other || self.whose == Of::Here && matches!(around, Some(On::Others));
        let whose = match (&self.whose, around) {
            (Of::Here, Some(On::Project(path))) => Of::project(&path),
            (Of::Here, Some(On::Others)) => Of::Other,
            // `subprojects { allprojects { ... } }` is for the same ones, and
            // `allprojects { subprojects { ... } }` for all but the first.
            (Of::Here, Some(On::Spread(s))) => {
                let whole = |e: &Excl| matches!(e, Excl::Outside { .. });
                if !s.open && s.excl.iter().all(whole) && (s.with_self || with_self) {
                    with_self &= s.with_self;
                    of_root = s.of_root;
                    excl.extend(s.excl.into_iter().map(|e| match e {
                        Excl::Outside { path, .. } => Excl::Outside { path, with_self },
                        e => e,
                    }));
                    Of::Here
                } else {
                    Of::Other
                }
            }
            (of, _) => of.clone(),
        };
        match whose {
            Of::Here => {}
            Of::Project(path) if path == ":" => of_root = true,
            Of::Project(path) => excl.push(Excl::Outside { path, with_self }),
            Of::Other => {
                open = true;
                // Any of the build, and not only those below the one of the script.
                of_root |= anywhere;
            }
        }
        Some(Spread {
            with_self,
            of_root,
            excl,
            open,
        })
    }
}

impl Targets {
    fn of(on: On) -> Targets {
        match on {
            On::Own => Targets::Own,
            On::Spread(s) => Targets::These(vec![s]),
            On::Project(path) => Targets::These(vec![Spread::one(path)]),
            On::Others => Targets::Unknown,
        }
    }

    /// As a list, with one that may leave out any project for what is not
    /// known.
    fn list(self) -> Vec<Spread> {
        match self {
            Targets::Own => Vec::new(),
            Targets::These(all) => all,
            Targets::Unknown => vec![Spread::any()],
        }
    }
}

impl Spread {
    /// The project `path` alone.
    fn one(path: String) -> Spread {
        Spread {
            with_self: true,
            of_root: false,
            excl: vec![Excl::Not(path)],
            open: false,
        }
    }

    /// A project whose path has a variable in it.
    fn like(path: String) -> Spread {
        Spread {
            with_self: true,
            of_root: false,
            excl: vec![Excl::Unlike(path)],
            open: true,
        }
    }

    /// The path with a variable of the one project that it is for.
    fn template(&self) -> Option<&str> {
        self.excl.iter().find_map(|e| match e {
            Excl::Unlike(path) => Some(path.as_str()),
            _ => None,
        })
    }

    /// The path of the project that it is for, when it is one.
    fn only(&self) -> Option<&str> {
        self.excl.iter().find_map(|e| match e {
            Excl::Not(path) => Some(path.as_str()),
            _ => None,
        })
    }

    /// The project that it starts from, `at` being that of the script.
    fn base(&self, at: &Project) -> String {
        let of = self.excl.iter().find_map(|e| match e {
            Excl::Outside { path, .. } => Some(path),
            _ => None,
        });
        match of {
            Some(path) => absolute(at, path),
            None if self.of_root => ":".into(),
            None => at.path.clone(),
        }
    }

    /// Any projects: which is not read.
    fn any() -> Spread {
        Spread {
            with_self: true,
            of_root: false,
            excl: Vec::new(),
            open: true,
        }
    }

    /// Every project, whatever else is said.
    fn is_all(&self) -> bool {
        self.excl.is_empty() && !self.open
    }
}

#[derive(Debug, Clone)]
struct PluginUse {
    id: Option<String>,
    /// The accessor of `alias(libs.plugins.x)`, by its words.
    alias: Option<Vec<String>>,
    version: Option<Val>,
    line: u32,
}

/// The projects that a plugin is applied to.
#[derive(Debug, Clone)]
enum On {
    /// The one of the script.
    Own,
    /// Those of an `allprojects`, `subprojects` or `configure` block.
    Spread(Spread),
    /// `project(":x")`: the path as it is written.
    Project(String),
    /// Others, in a way that is not read.
    Others,
}

/// The project that the argument `args` of a function is, when it is
/// `rootProject` or `project(":x")`.
fn one_project(args: &[Tok]) -> Option<On> {
    match args {
        [p, o, s, c] if p.is_id("project") && o.is_p('(') && c.is_p(')') => {
            Some(match s.kind == Kind::Str && !s.text.contains('$') {
                true => On::Project(s.text.clone()),
                false => On::Others,
            })
        }
        // `project(":x", { ... })`.
        [p, o, s, d, .., c]
            if p.is_id("project")
                && (o.is_p('(') && s.kind == Kind::Str && d.is_p(','))
                && (c.is_p(')') && closes_last(&args[1..])) =>
        {
            Some(match s.text.contains('$') {
                true => On::Others,
                false => On::Project(s.text.clone()),
            })
        }
        [p] if p.is_id("rootProject") => Some(On::Project(":".into())),
        _ => None,
    }
}

/// Whether the bracket that `e` begins with is closed by its last token.
fn closes_last(e: &[Tok]) -> bool {
    let mut open = 0usize;
    let at = e.iter().position(|t| {
        crate::work::step(1);
        match t {
            t if t.is_open() => open += 1,
            t if [')', ']', '}'].iter().any(|&c| t.is_p(c)) => open = open.saturating_sub(1),
            _ => {}
        }
        open == 0
    });
    at.is_some_and(|k| k + 1 == e.len())
}

/// One application of a plugin, in whatever form it is written.
#[derive(Debug, Clone)]
struct Applied {
    /// Its first token.
    at: usize,
    named: gradle_reach::Named,
    line: u32,
    on: On,
    /// In the `plugins` block, which also names the plugin as a dependency.
    block: bool,
    /// What it is behind, by the place in [`Facts::conds`].
    conds: Vec<usize>,
}

/// What one script says, before cross-file resolution.
#[derive(Debug, Clone, Default)]
struct Facts {
    deps: Vec<RawGradleDep>,
    plugins: Vec<PluginUse>,
    /// Every plugin the script applies; not those with `apply false`.
    uses: Vec<Applied>,
    /// Those with `apply false`: only their classes are there.
    off: Vec<gradle_reach::Named>,
    /// Plugins that the `pluginManagement` of a settings script gives a
    /// version.
    managed: Vec<String>,
    applied: Vec<String>,
    apply_from: Vec<String>,
    /// The scripts that it applies, each with the projects that it is for.
    froms: Vec<runs::Applies>,
    /// It applies something that a variable names.
    by_value: bool,
    /// The plugins that its `gradlePlugin` block registers: their ids.
    markers: Vec<pubs::Declared>,
    /// It says that these are not published by themselves, or can say so.
    no_markers: Vec<pubs::Declared>,
    /// The blocks of publications whose names are read there.
    elements: Vec<(usize, usize)>,
    /// Those of them that are for the script: see `Scanner::bound_to`.
    scripts: Vec<usize>,
    /// What gives projects a group or a version, and whether there is more.
    sets: Vec<coords::Sets>,
    sets_over: bool,
    /// Which of the two a settings script gives projects.
    code_sets: Vec<Part>,
    /// The blocks that run later than what is around them, and when; and functions.
    lates: coords::Lates,
    vars: HashMap<String, Val>,
    /// Those of `vars` that are no property of the project: only the script
    /// itself sees them.
    locals: HashSet<String>,
    /// How certain the value of a variable is.
    values: rule::Values,
    /// The blocks that are for other projects than the code around them.
    foreign: values::Nested,
    pub_group: Option<(Val, u32)>,
    pub_artifact: Option<(Val, u32)>,
    pub_version: Option<(Val, u32)>,
    /// `coordinates(g, a, v)` were all literals.
    pub_exact: bool,
    archives_name: Option<(Val, u32)>,
    /// A `publishing {}` / `mavenPublishing {}` block.
    publishing_block: bool,
    /// The publications that it declares, and whether there are more of them.
    pubs: Vec<pubs::Declared>,
    /// The names that it gives archives.
    archives: Vec<pubs::Declared>,
    pubs_over: bool,
    /// The projects of the publishing blocks inside `allprojects {}` /
    /// `subprojects {}` / `configure(...) {}`, of each block.
    all_publishing: Vec<(Spread, Vec<usize>)>,
    /// A publishing block outside any `if` / `else` / `when` branch.
    uncond_publishing_block: bool,
    /// The condition of a publishing block inside a branch.
    cond_publishing: Option<String>,
    /// Plugins applied inside an `if` / `else` / `when` branch, with the
    /// branch condition as written.
    cond_applied: Vec<(String, String)>,
    /// Every plugin that is applied to others, with the projects.
    all_applied_filters: Vec<(String, Spread, Vec<usize>)>,
    /// How many of `applied` are not for the project of the script.
    applied_away: HashMap<String, usize>,
    // Settings only.
    root_name: Option<Val>,
    /// Line of the `rootProject.name = ...` assignment.
    root_name_line: Option<u32>,
    includes: Vec<(String, u32)>,
    include_builds: Vec<String>,
    /// Those of `include_builds` that `pluginManagement` names, by place.
    /// Gradle has the plugins of these for this build only, and before the
    /// settings run.
    managed_builds: Vec<usize>,
    /// `pluginManagement` has an `includeBuild` that was not read.
    managed_unread: bool,
    /// How many `includeBuild` name a build in a way that was read.
    included: usize,
    /// An `includeBuild` that was not.
    include_unread: bool,
    /// The line that gives a project a build file under another name than
    /// those of [`script_kind`].
    build_file: Option<u32>,
    project_dirs: Vec<(String, String)>,
    /// The folders of the projects, as far as they are known.
    layout: Layout,
    /// `project(path).name = "x"`: (path, name, line).
    renames: Vec<(String, String, u32)>,
    helpers: Vec<(String, u32, usize)>,
    /// Boolean parameters (with defaults) of each include helper.
    helper_params: HashMap<String, Vec<(String, bool)>>,
    /// `helper("name", flag = true)` calls: project path, every boolean
    /// parameter's value (default unless passed), line.
    helper_calls: Vec<HelperCall>,
    /// `(line, message)` for constructs that need evaluation.
    notes: Vec<(u32, String)>,
    /// `val bom = platform(...)` of a `dependencies` block. A Kotlin `val`
    /// keeps its value, so a declaration that names it is read with it.
    notations: HashMap<String, Vec<Tok>>,
    /// The `package` of a Kotlin script.
    package: Option<String>,
    /// The declarations that were read, by their tokens (see [`rule`]).
    claims: rule::Claims,
    /// `dependencies` blocks for other projects than that of the script, and
    /// the projects that have their rows, when these are known.
    elsewhere: Vec<(On, Vec<Spread>)>,
    /// The conditions of the script that something stands behind.
    conds: Vec<cond::Cond>,
    /// A settings script that has something for the projects of the build.
    for_projects: bool,
}

#[derive(Debug, Clone)]
struct Block {
    name: String,
    /// `commonMain` in `commonMain.dependencies {`, or a `named("x")` /
    /// `val x by getting` label.
    label: Option<String>,
    pd: usize,
    test_set: bool,
    /// The parenthesized head of an `if (...)` / `configure(...)` block
    /// (capped), for conditional and filtered applications.
    head: Vec<Tok>,
    /// The projects that it is for, when it is a function that takes one and
    /// runs its code as that: `project(":x").with {`.
    of: Option<On>,
    /// What an `allprojects`, `subprojects` or `configure` is called on.
    whose: Of,
    /// The projects of a block for several, when they are known.
    spread: Option<Spread>,
    /// For a `configure(...)` over a list: the projects in it.
    listed: Option<Vec<Spread>>,
    /// What the `dependencies` of another project are called on.
    on: Option<Targets>,
    /// The projects that a loop goes over: `subprojects.each { ... }`.
    over: Vec<Spread>,
    /// The filter in front of the loop is a condition of what is in it.
    picked: bool,
    /// What of the publications of a project it is about.
    holds: Option<holder::Holder>,
    /// Where it starts.
    at: usize,
}

/// What a block for several projects is called on.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Of {
    /// The project of the script, or that of the block around.
    Here,
    /// `project(":x").subprojects { ... }`: its path.
    Project(String),
    Other,
}

impl Of {
    fn project(path: &str) -> Of {
        match path.contains('$') {
            true => Of::Other,
            false => Of::Project(path.to_string()),
        }
    }

    /// What is in front of the word at `k`.
    fn before(toks: &[Tok], m: &[usize], k: usize) -> Of {
        let id =
            |k: Option<usize>, w: &str| k.and_then(|k| toks.get(k)).is_some_and(|t| t.is_id(w));
        let p = |k: Option<usize>, c: char| k.and_then(|k| toks.get(k)).is_some_and(|t| t.is_p(c));
        if !p(k.checked_sub(1), '.') {
            return Of::Here;
        }
        let on = k.checked_sub(2);
        // `it.project.subprojects` is that of another one.
        let first = |k: Option<usize>| !p(k.and_then(|k| k.checked_sub(1)), '.');
        if ["project", "this"].iter().any(|w| id(on, w)) && first(on) {
            return Of::Here;
        }
        // `gradle.allprojects`: those of the build.
        if ["rootProject", "gradle"].iter().any(|w| id(on, w)) {
            return Of::Project(":".into());
        }
        let open = on.filter(|_| p(on, ')')).and_then(|c| m.get(c).copied());
        let open = open.filter(|&o| o != NO_MATCH && Some(o + 2) == on);
        let path = open.and_then(|o| toks.get(o + 1).filter(|s| s.kind == Kind::Str));
        match path.filter(|_| id(open.and_then(|o| o.checked_sub(1)), "project")) {
            Some(s) => Of::project(&s.text),
            None => Of::Other,
        }
    }
}

/// Functions that run a closure as what they are called on, or are given.
const RUN_AS: &[&str] = &["apply", "run", "tap", "with"];

/// The runs that apply a plugin, with the token there, and whether that brings it for
/// certain.
type PluginUses = Vec<(usize, usize, bool)>;

/// By convention script: the run that applies it, the token there, and whether it does so
/// for certain.
type ConventionUses = HashMap<usize, PluginUses>;

/// Most tokens of the type of a variable.
const MAX_TYPE: usize = 16;

/// Most tokens of a notation that is kept by its name.
const MAX_NOTATION: usize = 64;

/// Most publishing blocks for other projects that are read of one script.
const MAX_PUBLISHING: usize = 64;

/// Most head tokens kept per block.
const MAX_HEAD_TOKS: usize = 256;

/// A term of a `configure(subprojects.filter { ... })` predicate that rules
/// projects out. The predicate is a conjunction, so each such term excludes
/// on its own, whatever the other terms say.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Excl {
    /// `it.name != "x"`.
    Name(String),
    /// `it.name != x`, with `x` a constant of build-logic Kotlin.
    NameRef(String),
    /// `!s.contains(it.name)` / `it.name !in s`, with `s` a literal set of
    /// build-logic Kotlin.
    Set(String),
    /// `subprojects - project(":x")`.
    Path(String),
    /// Those that are not below the project `path`, and that itself without
    /// `with_self`: `project(":x") { subprojects { ... } }`.
    Outside { path: String, with_self: bool },
    /// Every one but the project `path`, by the path in the script:
    /// `project(":x") { ... }`.
    Not(String),
    /// Every one that `project(":x_$y")` cannot be, by that path.
    Unlike(String),
}

/// Plugins that publish a project's artifacts.
const PUBLISH_PLUGINS: &[&str] = &[
    "maven-publish",
    "ivy-publish",
    "com.vanniktech.maven.publish",
    "com.vanniktech.maven.publish.base",
    "com.gradle.plugin-publish",
];

/// A settings include-helper call: project path, the value of each of the
/// helper's Boolean parameters, line.
type HelperCall = (String, Vec<(String, bool)>, u32);

/// What [`Gradle::publishing_signal`] found for one project.
#[derive(Debug, Clone, PartialEq, Eq)]
struct PubSignal {
    /// A publishing path reaches the project.
    publish: bool,
    /// The project is an application.
    app: bool,
    /// Why no path reaches it, when that is known (a filter or a condition
    /// settled false).
    reason: Option<String>,
    /// Every path that reaches it is one that a filter of the projects, which
    /// is not read, may leave it out of.
    by_filter: bool,
    /// It is only one since its script stands for projects that have none.
    stands: bool,
}

/// The branch condition under which script facts `f` apply plugin `id`,
/// when every application of it is inside a branch.
fn own_cond(f: &Facts, id: &str) -> Option<String> {
    let all = f.applied.iter().filter(|a| *a == id).count();
    let conds: Vec<&String> = f
        .cond_applied
        .iter()
        .filter(|(a, _)| a == id)
        .map(|(_, c)| c)
        .collect();
    (all > 0 && conds.len() >= all).then(|| conds[0].clone())
}

/// A project name that names a test, docs, sample or benchmark project:
/// the whole name, or its last `-` / `_` / `.` segment, is one of a fixed
/// list. `-test` alone does not count (`kotlinx-coroutines-test` and
/// `tokio-test` are published test libraries); this is only a tie-breaker
/// for publishing applied under a condition that is not evaluated.
pub(crate) fn looks_unpublished(name: &str) -> bool {
    const WHOLE: &[&str] = &["test", "docs", "doc", "documentation", "site", "website"];
    const LAST: &[&str] = &[
        "tests",
        "docs",
        "documentation",
        "samples",
        "sample",
        "examples",
        "example",
        "demo",
        "demos",
        "benchmarks",
        "benchmark",
        "bench",
        "jmh",
        "e2e",
        "it",
    ];
    let n = name.to_lowercase();
    WHOLE.contains(&n.as_str())
        || n.rsplit(['-', '_', '.'])
            .next()
            .is_some_and(|last| LAST.contains(&last))
}

/// Plugins that make a project an application, not a library.
const APP_PLUGINS: &[&str] = &[
    "application",
    "com.android.application",
    "org.springframework.boot",
];

const TRANSPARENT: &[&str] = &[
    "<anon>",
    "if",
    "else",
    "for",
    "while",
    "when",
    "switch",
    "try",
    "catch",
    "finally",
    "forEach",
    "each",
    "forEachIndexed",
    "configureEach",
    "all",
    "let",
    "run",
    "also",
    "apply",
    "with",
    "afterEvaluate",
    "beforeEvaluate",
    "withId",
    "withPlugin",
    "withType",
];

pub(super) const NOT_CONFIGS: &[&str] = &[
    "val",
    "var",
    "def",
    "if",
    "else",
    "for",
    "while",
    "when",
    "switch",
    "case",
    "default",
    "break",
    "continue",
    "return",
    "throw",
    "try",
    "constraints",
    "components",
    "modules",
    "attributesSchema",
    "exclude",
    "because",
    "version",
    "println",
    "print",
    "require",
    "check",
    "error",
    "listOf",
    "setOf",
    "mapOf",
    "arrayOf",
    "dependencies",
    "configurations",
    "apply",
    "fun",
    "import",
    "logger",
];

pub(super) fn is_transparent(name: &str) -> bool {
    TRANSPARENT.contains(&name)
}

/// The condition of the innermost enclosing `if` / `else` / `when` branch,
/// as written (`else` for an else branch).
fn branch_cond(blocks: &[Block]) -> Option<String> {
    blocks
        .iter()
        .rev()
        .find(|b| matches!(b.name.as_str(), "if" | "else" | "when"))
        .map(|b| {
            if b.name == "else" {
                "else".to_string()
            } else {
                text_of(&b.head)
            }
        })
}

/// The projects that `subprojects - project(":x")` takes out, when the head is
/// this and nothing else.
fn without(head: &[Tok]) -> Option<Vec<Excl>> {
    let rest = head.get(1..).filter(|r| !r.is_empty())?;
    let one = |t: &[Tok]| match t {
        [minus, project, open, path, close]
            if minus.is_p('-') && project.is_id("project") && open.is_p('(') && close.is_p(')') =>
        {
            let path = plain_str(path)?;
            Some(Excl::Path(path))
        }
        _ => None,
    };
    rest.chunks(5).map(one).collect()
}

/// The exclusions of a `configure(<x>.filter { <predicate> })` head, or of
/// one with the `findAll` of Groovy, and whether it has anything else that can leave a project out. Only a
/// top-level conjunction is read; any `||` makes the filter opaque (no
/// exclusions).
fn filter_exclusions(head: &[Tok]) -> (Vec<Excl>, bool) {
    // What is behind the cap can be an `||`.
    if head.len() >= MAX_HEAD_TOKS {
        return (Vec::new(), true);
    }
    if let Some(out) = without(head) {
        return (out, false);
    }
    // `configure(subprojects)`, `subprojects { ... }`.
    let mut open = head.len() > 1;
    let Some(f) = head
        .windows(2)
        .position(|w| (w[0].is_id("filter") || w[0].is_id("findAll")) && w[1].is_p('{'))
    else {
        return (Vec::new(), open);
    };
    let body = &head[f + 2..];
    let mut depth = 0usize;
    let mut end = body.len();
    for (k, t) in body.iter().enumerate() {
        if t.is_p('{') || t.is_p('(') || t.is_p('[') {
            depth += 1;
        } else if t.is_p(')') || t.is_p(']') {
            depth = depth.saturating_sub(1);
        } else if t.is_p('}') {
            if depth == 0 {
                end = k;
                break;
            }
            depth -= 1;
        }
    }
    // `subprojects.filter { ... }` is all of it.
    open = f != 2 || !head[1].is_p('.') || end + 1 != body.len();
    let body = &body[..end];
    if body.windows(2).any(|w| w[0].is_p('|') && w[1].is_p('|')) {
        return (Vec::new(), true);
    }
    let is_name =
        |t: &[Tok]| matches!(t, [a, d, n] if a.is_id("it") && d.is_p('.') && n.is_id("name"));
    let mut out = Vec::new();
    for term in body.split(|t| t.is_p('&')).filter(|t| !t.is_empty()) {
        match term {
            // !s.contains(it.name)
            [bang, s, d, c, o, rest @ .., cl]
                if bang.is_p('!')
                    && s.kind == Kind::Ident
                    && d.is_p('.')
                    && c.is_id("contains")
                    && o.is_p('(')
                    && cl.is_p(')')
                    && is_name(rest) =>
            {
                out.push(Excl::Set(s.text.clone()))
            }
            // it.name !in s
            [a, d, n, bang, kw, s]
                if is_name(&[a.clone(), d.clone(), n.clone()])
                    && bang.is_p('!')
                    && kw.is_id("in")
                    && s.kind == Kind::Ident =>
            {
                out.push(Excl::Set(s.text.clone()))
            }
            // it.name != "x" | it.name != x
            [a, d, n, bang, eq, v]
                if is_name(&[a.clone(), d.clone(), n.clone()])
                    && bang.is_p('!')
                    && eq.is_p('=') =>
            {
                if let Some(lit) = plain_str(v) {
                    out.push(Excl::Name(lit));
                } else if v.kind == Kind::Ident {
                    out.push(Excl::NameRef(v.text.clone()));
                } else {
                    open = true;
                }
            }
            _ => open = true,
        }
    }
    (out, open)
}

/// Literal name sets and string constants of a build-logic Kotlin file:
/// `val s = setOf("a", b)` (also `listOf` / `mutableSetOf` /
/// `mutableListOf` / `hashSetOf`) and `[const] val b = "x"`. Elements that
/// are identifiers stay names, resolved against the constants later. The
/// third map holds the constants declared at the top level of the file
/// (outside any `{}`), which build scripts can reference by name.
pub(super) fn scan_name_sets(src: &str, max_nesting: usize) -> NameSets {
    let toks = lex(src, true, max_nesting);
    let m = matching(&toks);
    let mut sets = HashMap::new();
    let mut consts = HashMap::new();
    let mut top = HashMap::new();
    let mut depth = 0usize;
    for (i, t) in toks.iter().enumerate() {
        if t.is_p('{') {
            depth += 1;
        } else if t.is_p('}') {
            depth = depth.saturating_sub(1);
        }
        if !t.is_id("val") {
            continue;
        }
        let (Some(n), Some(eq), Some(v)) = (toks.get(i + 1), toks.get(i + 2), toks.get(i + 3))
        else {
            continue;
        };
        if n.kind != Kind::Ident || !eq.is_p('=') {
            continue;
        }
        if let Some(lit) = plain_str(v) {
            // Only a whole-statement literal (`val x = "a" + y` is computed).
            if toks
                .get(i + 4)
                .is_none_or(|t| t.line != v.line || t.is_p(';'))
            {
                if depth == 0 {
                    top.entry(n.text.clone()).or_insert_with(|| lit.clone());
                }
                consts.entry(n.text.clone()).or_insert(lit);
            }
            continue;
        }
        let ctor = matches!(
            v.text.as_str(),
            "setOf" | "listOf" | "mutableSetOf" | "mutableListOf" | "hashSetOf"
        );
        if v.kind != Kind::Ident || !ctor || !toks.get(i + 4).is_some_and(|t| t.is_p('(')) {
            continue;
        }
        let Some(close) = m
            .get(i + 4)
            .copied()
            .filter(|&c| c != NO_MATCH && c > i + 4)
        else {
            continue;
        };
        let mut elems: Vec<Tok> = toks
            .get(i + 5..close)
            .unwrap_or(&[])
            .iter()
            .filter(|t| !t.is_p(','))
            .cloned()
            .collect();
        // Every element a plain literal or a bare identifier.
        if elems
            .iter()
            .all(|t| plain_str(t).is_some() || t.kind == Kind::Ident)
        {
            // `setOf("a") + others`: an element that no constant gives.
            let rest = logical_end(&toks, &m, close, false) > close + 1;
            elems.extend(toks.get(close + 1).filter(|_| rest).cloned());
            sets.entry(n.text.clone()).or_insert(elems);
        }
    }
    (sets, consts, top)
}

/// Name sets, all string constants, top-level string constants.
pub(super) type NameSets = (
    HashMap<String, Vec<Tok>>,
    HashMap<String, String>,
    HashMap<String, String>,
);

/// The function of projects that is given the closure at `i` as its last
/// argument, and what is in front of that.
fn closure_of<'t>(toks: &'t [Tok], m: &[usize], i: usize) -> Option<(usize, &'t [Tok])> {
    let mut k = i.checked_sub(1)?;
    let is = |k: usize, all: &[&str]| toks.get(k).is_some_and(|t| all.iter().any(|w| t.is_id(w)));
    let end = k;
    if toks.get(k)?.is_p('(') {
        let word = k.checked_sub(1)?;
        return is(word, &["allprojects", "subprojects"]).then_some((word, &[]));
    }
    for _ in 0..MAX_HEAD_TOKS {
        crate::work::step(1);
        k = k.checked_sub(1)?;
        let t = toks.get(k)?;
        if [')', ']', '}'].iter().any(|&c| t.is_p(c)) {
            k = m.get(k).copied().filter(|&o| o < k)?;
        } else if t.is_p('(') {
            let word = k.checked_sub(1)?;
            let args = toks.get(k + 1..end)?;
            return is(word, &["configure", "project"]).then_some((word, args));
        } else if is(k, &["configure", "project"]) && stmt_start(toks, k) {
            // `configure subprojects, { ... }`.
            let command = toks.get(k + 1).is_some_and(|t| !t.is_p('('));
            return command.then_some((k, toks.get(k + 1..end)?));
        }
    }
    // So many that it is not looked at in full: it can be for any project.
    Some((k, toks.get(k..end)?))
}

/// What holds source sets or test suites.
const HOLDERS: &[&str] = &["compilations", "sourceSets", "suites", "testing"];

/// Whether the block whose word is at `word` is for a source set of tests or
/// for a test suite: one that has `test` in one of `names`, in something that
/// holds such ones. The name of anything else, as that of a project, a plugin or
/// a condition, says nothing of the scope.
fn is_test_set(
    toks: &[Tok],
    m: &[usize],
    word: usize,
    names: [Option<&String>; 2],
    blocks: &[Block],
) -> bool {
    let holds = |t: &str| HOLDERS.contains(&t);
    // The chain in front: `sourceSets.named("x").get()`, `val x by sourceSets.y`.
    let mut chain: Vec<&str> = Vec::new();
    let mut k = word;
    while let Some(t) = k.checked_sub(1).and_then(|k| toks.get(k)) {
        crate::work::step(1);
        let next = toks.get(k);
        // The end of another statement.
        if next.is_some_and(|n| n.line != t.line && !n.is_p('.') && !t.is_p('.'))
            || chain.len() > MAX_TYPE
        {
            break;
        }
        k -= 1;
        if t.is_p(')') || t.is_p(']') {
            match m.get(k).copied().filter(|&o| o < k) {
                Some(open) => k = open,
                None => break,
            }
            // The name in the brackets.
            let name = toks.get(k + 1).filter(|t| t.kind == Kind::Str);
            chain.extend(name.map(|t| &t.text[..]));
        } else if t.kind == Kind::Ident && !is_keyword(&t.text) {
            chain.push(&t.text);
        } else if !['.', '=', '?', '!'].iter().any(|&c| t.is_p(c)) && !t.is_id("by") {
            break;
        }
    }
    let own = names.into_iter().flatten().map(String::as_str);
    let around = blocks
        .iter()
        .any(|b| holds(&b.name) || b.label.as_deref().is_some_and(holds));
    let all: Vec<&str> = own.chain(chain).collect();
    // Every suite of `testing` is one by that name.
    (around || all.iter().any(|t| holds(t)))
        && all.iter().any(|t| t.to_lowercase().contains("test"))
}

fn block_info(toks: &[Tok], m: &[usize], i: usize, pd: usize, blocks: &[Block]) -> Block {
    let get = |k: Option<usize>| k.and_then(|k| toks.get(k));
    let mut name = "<anon>".to_string();
    let mut label = None;
    let mut head = Vec::new();
    // The word that is called.
    let mut word = i.checked_sub(1);
    match get(i.checked_sub(1)) {
        Some(p) if p.kind == Kind::Ident => {
            name = p.text.clone();
            if get(i.checked_sub(2)).is_some_and(|t| t.is_p('.')) {
                label = get(i.checked_sub(3))
                    .filter(|t| t.kind == Kind::Ident)
                    .map(|t| t.text.clone());
            } else if get(i.checked_sub(2)).is_some_and(|t| t.is_id("by")) {
                label = get(i.checked_sub(3))
                    .filter(|t| t.kind == Kind::Ident)
                    .map(|t| t.text.clone());
            }
        }
        Some(p) if p.is_p(')') => {
            if let Some(open) = m.get(i - 1).copied().filter(|&o| o != NO_MATCH && o < i) {
                name = "<call>".to_string();
                // Callee before `(`, skipping a generic `<...>` argument list.
                let mut k = open.checked_sub(1);
                if get(k).is_some_and(|t| t.is_p('>')) {
                    let mut depth = 0usize;
                    let stop = open.saturating_sub(32);
                    while let Some(j) = k.filter(|&j| j >= stop) {
                        let Some(t) = toks.get(j) else { break };
                        if t.is_p('>') {
                            depth += 1;
                        } else if t.is_p('<') {
                            depth = depth.saturating_sub(1);
                            if depth == 0 {
                                k = j.checked_sub(1);
                                break;
                            }
                        }
                        k = j.checked_sub(1);
                    }
                }
                if let Some(t) = get(k).filter(|t| t.kind == Kind::Ident) {
                    name = t.text.clone();
                }
                word = k;
                if matches!(name.as_str(), "if" | "configure" | "when") {
                    head = toks
                        .get(open + 1..i - 1)
                        .unwrap_or(&[])
                        .iter()
                        .take(MAX_HEAD_TOKS)
                        .cloned()
                        .collect();
                }
                // `project(':' + x)` names none.
                let whole = name != "project"
                    || get(Some(open + 2)).is_some_and(|t| t.is_p(')') || t.is_p(','));
                label = get(Some(open + 1))
                    .filter(|t| t.kind == Kind::Str && whole)
                    .map(|t| t.text.clone());
                if label.is_none() && get(open.checked_sub(2)).is_some_and(|t| t.is_p('.')) {
                    label = get(open.checked_sub(3))
                        .filter(|t| t.kind == Kind::Ident)
                        .map(|t| t.text.clone());
                }
            }
        }
        // `configure(x, { ... })`, `project(":x", { ... })`, `subprojects({ ... })`.
        Some(p) if p.is_p(',') || p.is_p('(') => {
            if let Some((k, args)) = closure_of(toks, m, i) {
                name = match args.len() < MAX_HEAD_TOKS {
                    true => toks.get(k).map_or(name, |t| t.text.clone()),
                    false => "configure".into(),
                };
                word = Some(k);
                match name.as_str() {
                    "configure" => head = args.to_vec(),
                    _ => label = args.first().and_then(plain_str),
                }
            }
        }
        _ => {}
    }
    // `configure(project.subprojects)`.
    let own = |w: &str| head.first().is_some_and(|t| t.is_id(w));
    let all = |t: &Tok| t.is_id("subprojects") || t.is_id("allprojects");
    if name == "configure"
        && (own("project") || own("this"))
        && head.get(1).is_some_and(|t| t.is_p('.'))
        && head.get(2).is_some_and(all)
    {
        head.drain(..2);
    }
    let test_set = blocks.last().is_some_and(|b| b.test_set)
        || is_test_set(
            toks,
            m,
            word.unwrap_or(i),
            [Some(&name), label.as_ref()],
            blocks,
        );
    Block {
        label,
        pd,
        test_set,
        whose: match name.as_str() {
            "allprojects" | "subprojects" | "configure" => {
                word.map_or(Of::Here, |k| Of::before(toks, m, k))
            }
            _ => Of::Here,
        },
        name,
        head,
        of: None,
        spread: None,
        listed: None,
        on: None,
        over: Vec::new(),
        holds: None,
        picked: false,
        at: i,
    }
}

/// The folder that the argument of `includeBuild` names: a string, also in
/// `file(...)`, `File(...)` or `rootDir.resolve(...)`.
fn included_path(arg: &[Tok]) -> Option<String> {
    let mut path = None;
    for t in arg {
        match t.kind {
            Kind::Str if path.is_none() => path = Some(t.text.as_str()),
            Kind::Ident
                if [
                    "File",
                    "file",
                    "new",
                    "resolve",
                    "rootDir",
                    "rootProject",
                    "projectDir",
                    "settingsDir",
                ]
                .contains(&t.text.as_str()) => {}
            Kind::Punct if ["(", ")", ".", ","].contains(&t.text.as_str()) => {}
            _ => return None,
        }
    }
    let path = path?;
    let below = [
        "$rootDir/",
        "${rootDir}/",
        "$settingsDir/",
        "${settingsDir}/",
        "${rootProject.projectDir}/",
    ];
    let path = below
        .iter()
        .find_map(|b| path.strip_prefix(b))
        .unwrap_or(path);
    (!path.contains('$') && !path.starts_with('/')).then(|| path.to_string())
}

pub(super) fn stmt_start(toks: &[Tok], i: usize) -> bool {
    let Some(t) = toks.get(i) else {
        return false;
    };
    let Some(prev) = i.checked_sub(1).and_then(|k| toks.get(k)) else {
        return true;
    };
    if prev.is_p('{') || prev.is_p('}') || prev.is_p(';') {
        return true;
    }
    if prev.line == t.line {
        return false;
    }
    ![
        '.', ',', '=', '+', '-', '*', '/', '(', '[', ':', '?', '&', '|', '!', '<',
    ]
    .iter()
    .any(|&c| prev.is_p(c))
}

/// The variables of the head of a `for`, with their types, and what it goes over.
fn loop_parts(head: &[Tok]) -> Option<(&[Tok], &[Tok])> {
    let of_type = |t: &Tok| {
        crate::work::step(1);
        t.kind == Kind::Ident || ['.', ',', '<', '>', '?'].iter().any(|&c| t.is_p(c))
    };
    let mut sign = head.iter().position(|t| {
        crate::work::step(1);
        t.is_id("in") || t.is_p(':')
    })?;
    // `for (p: Project in all)`.
    if head[sign].is_p(':') {
        let next = head.get(sign + 1..)?;
        let end = next.iter().position(|t| t.is_id("in"));
        sign += end
            .filter(|&n| next[..n].iter().all(of_type))
            .map_or(0, |n| n + 1);
    }
    Some((head.get(..sign)?, head.get(sign + 1..)?))
}

/// The variable of the head of a `for`, and what it goes over.
fn loop_of(head: &[Tok]) -> Option<(&str, &[Tok])> {
    let (vars, all) = loop_parts(head)?;
    let typed = vars.iter().position(|t| t.is_p(':'));
    let name = vars.get(typed.unwrap_or(vars.len()).checked_sub(1)?)?;
    Some((name.text.as_str(), all))
}

/// The variables that are given a project somewhere, or one of several.
fn holders(toks: &[Tok], m: &[usize]) -> HashSet<String> {
    let mut out = HashSet::new();
    let id = |k: usize, w: &str| toks.get(k).is_some_and(|t| t.is_id(w));
    let p = |k: usize, c: char| toks.get(k).is_some_and(|t| t.is_p(c));
    // How many words that give a project are before each token.
    let mut ones: Vec<usize> = Vec::with_capacity(toks.len());
    let mut n = 0usize;
    for k in 0..toks.len() {
        crate::work::step(1);
        ones.push(n);
        let call = (id(k, "project") || id(k, "findProject")) && p(k + 1, '(');
        n += usize::from(call || id(k, "subprojects") || id(k, "childProjects"));
    }
    for (i, t) in toks.iter().enumerate() {
        crate::work::step(1);
        // `Project p`, `p: Project`.
        if t.is_id("Project") {
            let next = toks
                .get(i + 1)
                .filter(|n| n.kind == Kind::Ident && n.line == t.line);
            out.extend(next.map(|n| n.text.clone()));
            let last = i.checked_sub(2).filter(|_| p(i - 1, ':'));
            let last = last
                .and_then(|k| toks.get(k))
                .filter(|n| n.kind == Kind::Ident);
            out.extend(last.map(|n| n.text.clone()));
        }
        let value = |k: usize| {
            // `rootProject.project(":a")`.
            let k = match ["project", "rootProject"].iter().any(|w| id(k, w)) && p(k + 1, '.') {
                true => k + 2,
                false => k,
            };
            let call = ["project", "findProject"].iter().any(|w| id(k, w)) && p(k + 1, '(');
            let own = ["project", "rootProject"].iter().any(|w| id(k, w)) && !p(k + 1, '.');
            let all = ["allprojects", "childProjects", "subprojects"];
            call || own || all.iter().any(|w| id(k, w))
        };
        // `all = [project(":a")]`, `all = names.collect { project(it) }`.
        let several = |k: usize| {
            // Behind the brackets of the list itself.
            let open = if p(k, '[') { k } else { k + 1 };
            let list = m.get(open).copied().filter(|&c| c != NO_MATCH && c > open);
            let list = list.filter(|_| p(open, '[') || p(open, '('));
            let near = list.unwrap_or(k) + MAX_NOTATION;
            let end = logical_end(toks.get(..near).unwrap_or(toks), m, k, false);
            let made = ["[", "listOf", "setOf"].iter().any(|w| toks[k].text == *w)
                || toks.get(end - 1).is_some_and(|t| t.is_p('}'));
            let one = |k: usize| (id(k, "project") || id(k, "findProject")) && p(k + 1, '(');
            made && (k..end).any(one)
        };
        // `def (a, b) = [project(":a"), project(":b")]`.
        if (id(i, "def") || id(i, "val")) && p(i + 1, '(') {
            let close = m.get(i + 1).copied().filter(|&c| c != NO_MATCH && c > i);
            let close = close.filter(|&c| p(c + 1, '=') && c < i + MAX_NOTATION);
            if let Some(close) = close.filter(|&c| toks.get(c + 2).is_some() && several(c + 2)) {
                let names = toks[i + 2..close].iter().filter(|t| t.kind == Kind::Ident);
                out.extend(names.map(|t| t.text.clone()));
            }
        }
        // `def f() { project(":a") }`, `val a by lazy { project(":a") }`: what has a project
        // in it can give it.
        let made = ["def", "fun", "val", "var"].iter().any(|w| id(i, w));
        let name = toks.get(i + 1).filter(|n| made && n.kind == Kind::Ident);
        if let Some(name) = name {
            let near = toks.get(..i + MAX_NOTATION).unwrap_or(toks);
            let mut end = logical_end(near, m, i, false).max(i + 2);
            let pair = |k: usize| m.get(k).copied().filter(|&c| c != NO_MATCH && c > k);
            // `val a: Project` with the `get() {` in the next line, and a block that is long.
            let gives = end + usize::from(id(end, "get") && p(end + 1, '('));
            if gives > end {
                end = logical_end(near, m, end, false);
            }
            let brace = (i + 2..end.min(toks.len())).find(|&k| p(k, '{'));
            end = end.max(brace.and_then(pair).unwrap_or(0)).min(toks.len());
            let ends = ones.get(end).copied().unwrap_or(n);
            if ends > ones.get(i + 2).copied().unwrap_or(n) {
                out.insert(name.text.clone());
            }
        }
        let given = t.kind == Kind::Ident && p(i + 1, '=') && toks.get(i + 2).is_some();
        if given && !p(i + 2, '=') && several(i + 2) {
            out.insert(t.text.clone());
        }
        if t.kind == Kind::Ident
            && ((p(i + 1, '=') && value(i + 2)) || (id(i + 1, "in") && value(i + 2)))
        {
            out.insert(t.text.clone());
        }
    }
    out
}

/// The variables of a script that are given projects once, at the top of it or
/// in its `ext`, and are not changed: `x = subprojects.findAll { ... }`. The
/// tokens of each value.
fn lists(toks: &[Tok], m: &[usize]) -> HashMap<String, (usize, usize)> {
    let p = |k: usize, c: char| toks.get(k).is_some_and(|t| t.is_p(c));
    let id = |k: usize, all: &[&str]| toks.get(k).is_some_and(|t| all.iter().any(|w| t.is_id(w)));
    let mut out: HashMap<String, Option<(usize, usize)>> = HashMap::new();
    // By open brace, whether what is in it always runs once.
    let mut open: Vec<bool> = Vec::new();
    for (i, t) in toks.iter().enumerate() {
        crate::work::step(1);
        if t.is_p('{') {
            open.push(i > 0 && id(i - 1, &["ext"]));
        } else if t.is_p('}') {
            open.pop();
        }
        if t.kind != Kind::Ident {
            continue;
        }
        let gives = p(i + 1, '=') && !p(i + 2, '=');
        let adds = ['+', '-'].iter().any(|&c| p(i + 1, c)) && p(i + 2, '=')
            || p(i + 1, '<') && p(i + 2, '<')
            || p(i + 1, '.')
                && id(
                    i + 2,
                    &["add", "addAll", "clear", "remove", "removeAll", "retainAll"],
                );
        if adds {
            out.insert(t.text.clone(), None);
        }
        if !gives {
            continue;
        }
        let from = i + 2;
        let whole = from
            + if p(from + 1, '.') && id(from, &["project", "rootProject"]) {
                2
            } else {
                0
            };
        let several = id(whole, &["allprojects", "subprojects"])
            || (p(from, '[') || id(from, &["listOf", "setOf"]) && p(from + 1, '('))
                && id(
                    from + 1 + usize::from(!p(from, '[')),
                    &["project", "rootProject"],
                );
        let once = several && open.iter().all(|x| *x) && !out.contains_key(&t.text);
        let near = toks.get(..from + MAX_HEAD_TOKS).unwrap_or(toks);
        let end = once.then(|| logical_end(near, m, from, false));
        out.insert(t.text.clone(), end.map(|end| (from, end)));
    }
    let all = out.into_iter();
    all.filter_map(|(name, at)| Some((name, at?))).collect()
}

/// By token: the bracket that it stands in, or [`NO_MATCH`].
fn brackets_around(toks: &[Tok], m: &[usize]) -> Vec<usize> {
    let mut open: Vec<usize> = Vec::new();
    let mut out = Vec::with_capacity(toks.len());
    for (i, t) in toks.iter().enumerate() {
        crate::work::step(1);
        while open.last().is_some_and(|&o| m.get(o) == Some(&i)) {
            open.pop();
        }
        out.push(open.last().copied().unwrap_or(NO_MATCH));
        if t.is_open() && m.get(i).is_some_and(|&c| c != NO_MATCH && c > i) {
            open.push(i);
        }
    }
    out
}

struct Scanner<'t> {
    toks: &'t [Tok],
    m: &'t [usize],
    /// By token: the bracket around it, or [`NO_MATCH`].
    up: Vec<usize>,
    kotlin: bool,
    settings: bool,
    /// The variables that hold projects, each given once: the tokens of the value.
    lists: HashMap<String, (usize, usize)>,
    /// See [`Scanner::holds`].
    held: HashSet<String>,
    /// The variables that hold the publications of a project.
    containers: HashSet<String>,
    /// What the conditions up to here are for.
    gates: Vec<cond::Gate>,
    /// Those of [`Facts::conds`] of [`Scanner::gate_for_plugin`].
    eithers: Vec<usize>,
    /// What they are in a block for projects inside another one.
    turned: Vec<cond::Turned>,
    known: cond::Known,
    f: Facts,
}

impl Scanner<'_> {
    fn tok(&self, k: usize) -> Option<&Tok> {
        self.toks.get(k)
    }

    /// The bracket that the one at `close` closes, when there is one.
    fn opens(&self, close: usize) -> Option<usize> {
        self.m.get(close).copied().filter(|&o| o < close)
    }

    /// The projects that the `apply` at `i` is for, inside `blocks`.
    fn on(&self, i: usize, blocks: &[Block]) -> On {
        let all = |with_self| {
            On::Spread(Spread {
                with_self,
                of_root: false,
                excl: Vec::new(),
                open: false,
            })
        };
        let project = |t: Option<&Tok>| match t {
            Some(s) if s.kind == Kind::Str && !s.text.contains('$') => On::Project(s.text.clone()),
            _ => On::Others,
        };
        // What it is called on: `project(":x").pluginManager.apply(...)`.
        let mut k = i;
        for _ in 0..16 {
            let Some(p) = k.checked_sub(1).and_then(|p| self.tok(p)) else {
                break;
            };
            k -= 1;
            if p.is_p('.') || p.is_p('*') || p.is_p('?') || p.is_p('!') {
                continue;
            }
            // Only what is linked by a dot.
            if !self
                .tok(k + 1)
                .is_some_and(|n| ['.', '*', '?', '!', '('].iter().any(|&c| n.is_p(c)))
            {
                break;
            }
            if p.is_p(')') {
                match self.m.get(k) {
                    Some(&o) if o != NO_MATCH && o < k => k = o,
                    _ => break,
                }
                if k > 0 && self.tok(k - 1).is_some_and(|t| t.is_id("project")) {
                    return project(self.tok(k + 1));
                }
                continue;
            }
            match p.text.as_str() {
                "allprojects" => return all(true),
                "subprojects" | "childProjects" => return all(false),
                "rootProject" => return On::Project(":".into()),
                "parent" => return On::Others,
                _ if p.kind != Kind::Ident => break,
                _ => {}
            }
        }
        let mut around = blocks.iter().rev();
        around.find_map(|b| self.others_of(b)).unwrap_or(On::Own)
    }

    /// The same for the `apply` with its first token at `at`, also when a variable
    /// stands for the projects: `subprojects.each { p -> p.apply plugin: "x" }`.
    fn ons(&self, i: usize, at: usize, blocks: &[Block]) -> Vec<On> {
        let v = rule::View {
            toks: self.toks,
            m: self.m,
            kotlin: self.kotlin,
        };
        let first = v.chain_start(at);
        let named = self.tok(first).is_some_and(|t| t.kind == Kind::Ident);
        let bound = self.tok(first).and_then(|t| self.bound_to(&t.text, blocks));
        match bound.and(self.applies(first, blocks)).filter(|_| named) {
            Some((_, Targets::These(all))) => {
                let one = |sp: Spread| match sp.only() {
                    Some(path) => On::Project(path.to_string()),
                    None => On::Spread(sp),
                };
                all.into_iter().map(one).collect()
            }
            Some((_, Targets::Unknown)) => vec![On::Others],
            Some((_, Targets::Own)) => vec![On::Own],
            None => vec![self.on(i, blocks)],
        }
    }

    /// The projects that the block at `i`, of a function in [`RUN_AS`], is
    /// for, when they can be others than that of the code around it.
    fn run_as(&self, i: usize, blocks: &[Block]) -> Option<On> {
        let close = i
            .checked_sub(1)
            .filter(|&c| self.tok(c).is_some_and(|t| t.is_p(')')));
        let open = close.and_then(|c| self.m.get(c).copied().filter(|&o| o < c));
        let word = open.unwrap_or(i).checked_sub(1)?;
        // `with(project(":x")) {`.
        let args = open.zip(close).and_then(|(o, c)| self.toks.get(o + 1..c));
        // Too long to look at in full.
        if args.is_some_and(|a| a.len() > MAX_HEAD_TOKS) {
            return Some(On::Others);
        }
        if let Some(args) = args.filter(|a| !a.is_empty()) {
            const PROJECTS: &[&str] = &["parent", "project", "rootProject", "subprojects"];
            crate::work::step(args.len().min(MAX_HEAD_TOKS));
            let named = |t: &Tok| t.kind == Kind::Ident && PROJECTS.contains(&t.text.as_str());
            if let Some(on) = one_project(args) {
                return Some(on);
            }
            return match args {
                [p] if p.is_id("project") => None,
                _ => {
                    let mut args = args.iter().take(MAX_HEAD_TOKS);
                    args.any(named).then_some(On::Others)
                }
            };
        }
        match self.on(word, &[]) {
            On::Project(path) => Some(On::Project(path)),
            On::Own => {
                // `p.with {`: any variable can be a project. In a
                // `dependencies` block it is none.
                let of = word.checked_sub(2).and_then(|k| self.tok(k));
                let of = of.filter(|t| {
                    let own = ["ext", "extra", "project", "this"].contains(&t.text.as_str());
                    t.kind == Kind::Ident && !own
                });
                let linked = word > 0 && self.tok(word - 1).is_some_and(|t| t.is_p('.'));
                let inside = blocks.iter().any(|b| b.name == "dependencies");
                (of.is_some() && linked && !inside).then_some(On::Others)
            }
            // One of several: `childProjects.a.with {`.
            _ => Some(On::Others),
        }
    }

    /// The projects that the block at `i`, of a function in [`RUN_AS`], is run
    /// as, when it is known to be run as some.
    fn run_on(&self, i: usize, blocks: &[Block]) -> Option<Targets> {
        let word = self.callee(i)?;
        let args = self.toks.get(word + 2..i.checked_sub(1)?);
        match args.filter(|a| !a.is_empty()) {
            Some(args) => self.projects_of(args, blocks),
            None => self.receiver(word, blocks),
        }
    }

    /// The projects that the block `b` is for, when it is one for others than
    /// that around it.
    fn others_of(&self, b: &Block) -> Option<On> {
        let all = |with_self| {
            On::Spread(Spread {
                with_self,
                of_root: false,
                excl: Vec::new(),
                open: false,
            })
        };
        // `subprojects.each { ... }`.
        let by_label = || match b.label.as_deref() {
            Some("allprojects") => Some(all(true)),
            Some("subprojects" | "childProjects") => Some(all(false)),
            _ => None,
        };
        self.run_for(b).or_else(by_label)
    }

    /// The projects that the block `b` is run as, when these are others than
    /// that around it: the names in it are theirs.
    fn run_for(&self, b: &Block) -> Option<On> {
        // A list of one is that one: `configure([rootProject])`.
        if let Some(all) = &b.listed {
            let one = Some(all).filter(|all| all.len() == 1);
            let one = one.and_then(|all| all.first()?.only().map(str::to_string));
            return Some(one.map_or(On::Others, On::Project));
        }
        if b.of.is_some() {
            return b.of.clone();
        }
        match b.name.as_str() {
            "allprojects" | "subprojects" => return b.spread.clone().map(On::Spread),
            // `extensions.configure(X) {` is for that.
            "configure" if self.on_extensions(b.at) => {}
            "configure" if !b.head.is_empty() => {
                let of = b.spread.clone().map(On::Spread);
                return of.or_else(|| one_project(&b.head)).or(Some(On::Others));
            }
            "project" => {
                return Some(match &b.label {
                    Some(l) if !l.contains('$') => On::Project(l.clone()),
                    _ => On::Others,
                });
            }
            "beforeProject" | "afterProject" => return Some(On::Others),
            // These get the build, and in the script of a project a name
            // is still one of that project.
            "projectsLoaded" | "projectsEvaluated" if self.settings => return Some(On::Others),
            _ => {}
        }
        None
    }

    /// Whether the block at `i` is that of a function of the extensions of a project.
    fn on_extensions(&self, i: usize) -> bool {
        const OF: &[&str] = &["extensions", "getExtensions"];
        let word = self.called(i).and_then(|w| w.checked_sub(2));
        let word = word.filter(|&k| self.toks[k + 1].is_p('.'));
        let word = word.and_then(|k| match self.toks[k].is_p(')') {
            true => self.opens(k)?.checked_sub(1),
            false => Some(k),
        });
        word.is_some_and(|k| OF.iter().any(|w| self.toks[k].is_id(w)))
    }

    /// The projects that a statement inside `blocks` is for.
    fn targets(&self, blocks: &[Block]) -> Targets {
        for b in blocks.iter().rev() {
            if let Some(on) = &b.on {
                return on.clone();
            }
            // Of the others that run a block as something, `apply` of a project
            // gives it no project, and what else is there was no project.
            if b.of.is_some() || (b.name == "configure" && !b.is_cross()) {
                if b.name == "project" {
                    let on = b.of.clone().unwrap_or(On::Others);
                    let computed = b
                        .label
                        .as_ref()
                        .filter(|l| l.starts_with(':') && l.contains('$'));
                    return match (on, computed) {
                        (On::Others, Some(path)) => {
                            Targets::These(vec![Spread::like(path.clone())])
                        }
                        (on, _) => Targets::of(on),
                    };
                }
                continue;
            }
            if let Some(all) = &b.listed {
                return Targets::These(all.clone());
            }
            if let Some(on) = self.run_for(b) {
                return Targets::of(on);
            }
        }
        Targets::Own
    }

    /// See [`RawGradleDep::within`]; `to`: [`Self::targets`] of the same.
    fn within(&self, blocks: &[Block], to: &Targets) -> Vec<Spread> {
        let own: &[Spread] = match to {
            Targets::These(all) => all,
            _ => &[],
        };
        let all = blocks.iter().flat_map(|b| b.spread.iter().chain(&b.over));
        let mut out: Vec<Spread> = Vec::new();
        for sp in all {
            if own.contains(sp) || out.contains(sp) {
                continue;
            }
            if out.len() == MAX_LISTED {
                // No project has this path: then it is not certain that it runs.
                out.push(Spread::one("\u{0}".into()));
                break;
            }
            out.push(sp.clone());
        }
        out
    }

    /// The projects that the loop whose block is at `i` goes over, when it is
    /// one over projects.
    fn over(&self, name: &str, i: usize, blocks: &[Block]) -> Vec<Spread> {
        let of = match name {
            "each" | "forEach" | "forEachIndexed" => {
                self.callee(i).and_then(|word| self.receiver(word, blocks))
            }
            "for" => {
                let close = i.checked_sub(1);
                let open = close.and_then(|c| self.m.get(c).copied().filter(|&o| o < c));
                let head = open.zip(close).and_then(|(o, c)| self.toks.get(o + 1..c));
                let all = head.and_then(loop_of).map(|(_, all)| all);
                all.and_then(|all| self.projects_of(all, blocks))
            }
            _ => None,
        };
        match of {
            // One project of a list is there.
            Some(Targets::These(all)) if all.len() == 1 => all,
            _ => Vec::new(),
        }
    }

    /// Whose names the ones of a declaration inside `blocks` are.
    fn names(&self, blocks: &[Block], to: &Targets) -> Names {
        let mut run = blocks
            .iter()
            .rev()
            .filter_map(|b| Some((b, self.run_for(b)?)));
        let around = run.next();
        let listed = around.as_ref().is_some_and(|(b, _)| b.listed.is_some());
        // `subprojects.forEach { p -> p.run { ... } }`: each is run as itself.
        let same = around
            .as_ref()
            .is_some_and(|(b, _)| b.on.as_ref() == Some(to));
        let same = same && matches!(to, Targets::These(_));
        let around = around.map(|(_, on)| on);
        let called = blocks.iter().rev().find(|b| b.name == "dependencies");
        let called = called.is_some_and(|b| b.on.is_some());
        match (around, called) {
            // Each project of a list has its own.
            _ if (listed || same) && !called => Names::Its,
            (Some(On::Others), _) => Names::Of(None),
            (Some(On::Project(path)), _) => Names::Of(Some(path)),
            (Some(On::Spread(s)), true) => match to {
                // `subprojects { p -> p.dependencies { ... } }`.
                Targets::These(all) if *all == [s] => Names::Its,
                _ => Names::Of(None),
            },
            (Some(On::Own) | None, true) => Names::Script,
            (Some(On::Own | On::Spread(_)) | None, _) => Names::Its,
        }
    }

    /// The first token of the expression that ends before the dot at `dot`,
    /// and the end of it.
    fn before(&self, dot: usize) -> Option<(usize, usize)> {
        self.back_from(dot).ok()
    }

    /// The same; when there is none, whether that is since it is too long.
    fn back_from(&self, dot: usize) -> Result<(usize, usize), bool> {
        let p = |k: usize, c: char| self.tok(k).is_some_and(|t| t.is_p(c));
        let mut end = dot;
        while end > 0 && (p(end - 1, '?') || p(end - 1, '!')) {
            end -= 1;
        }
        let mut k = end;
        for _ in 0..MAX_HEAD_TOKS {
            crate::work::step(1);
            let last = k.checked_sub(1).ok_or(false)?;
            if [')', ']', '}'].iter().any(|&c| p(last, c)) {
                let open = self.m.get(last).copied().filter(|&o| o < last);
                k = open.ok_or(false)?;
                // `f(x)`, `f { x }`, `a[x]`; or a list, or what is in brackets.
                let called = k.checked_sub(1).and_then(|k| self.tok(k));
                // `the<X>()`.
                if called.is_some_and(|t| t.is_p('>'))
                    && let Some(word) = self.before_type(k - 1)
                {
                    k = word + 1;
                    continue;
                }
                let called = called.filter(|t| t.kind == Kind::Ident && !is_control(&t.text));
                if called.is_some_and(|t| self.tok(k).is_some_and(|o| o.line == t.line)) {
                    continue;
                }
                // `f(x)[y]`, and not `if (x) [y]`.
                let near = k.checked_sub(1).filter(|&c| {
                    let same = self.toks[c].line == self.toks[k].line;
                    let ends = [')', ']', '}'].iter().any(|&b| p(c, b));
                    p(k, '[') && same && ends
                });
                let head = |c: usize| {
                    let open = self.opens(c).and_then(|o| o.checked_sub(1));
                    open.is_some_and(|w| is_control(&self.toks[w].text))
                };
                if near.is_some_and(|c| !head(c)) {
                    continue;
                }
            } else if self.tok(last).is_some_and(|t| t.kind == Kind::Ident) {
                k = last;
            } else {
                return Err(false);
            }
            let mut linked = k;
            while linked > 0 && (p(linked - 1, '?') || p(linked - 1, '!')) {
                linked -= 1;
            }
            match linked.checked_sub(1).filter(|&d| p(d, '.')) {
                Some(d) => {
                    k = d;
                    while k > 0 && (p(k - 1, '?') || p(k - 1, '!')) {
                        k -= 1;
                    }
                }
                None => return Ok((k, end)),
            }
        }
        Err(true)
    }

    /// The projects that the function at `word`, in `blocks`, is called on, when
    /// it is called on some.
    fn receiver(&self, word: usize, blocks: &[Block]) -> Option<Targets> {
        let dot = word.checked_sub(1)?;
        if !self.tok(dot)?.is_p('.') {
            return None;
        }
        match self.back_from(dot) {
            Ok((from, end)) => self.projects_of(self.toks.get(from..end)?, blocks),
            // What is so long can be any.
            Err(long) => long.then_some(Targets::Unknown),
        }
    }

    /// The projects that the expression `e` in `blocks` gives; `None` when it
    /// says nothing of projects, or is that of the code around it.
    fn projects_of(&self, e: &[Tok], blocks: &[Block]) -> Option<Targets> {
        crate::work::step(e.len());
        let dot = |k: usize| e.get(k).is_some_and(|t| t.is_p('.'));
        let e = match e {
            [t, _, p, _, rest @ ..]
                if t.is_id("this") && p.is_id("project") && dot(1) && dot(3) =>
            {
                rest
            }
            [p, _, rest @ ..] if (p.is_id("project") || p.is_id("this")) && dot(1) => rest,
            _ => e,
        };
        if let [t] = e
            && t.kind == Kind::Ident
        {
            if let Some(of) = self.bound(&t.text, blocks) {
                return Some(of);
            }
            // That of a function, which any project can be given to.
            let at = blocks.last().map_or(0, |b| b.at + 1);
            if self.is_parameter(&t.text, at) {
                return Some(Targets::Unknown);
            }
            // The script itself, whatever the block is for.
            if t.is_id("this") && !self.kotlin {
                return Some(Targets::Own);
            }
        }
        // `p.subprojects`, with `p` for the projects of a block.
        if let [p, d, all] = e
            && d.is_p('.')
            && (all.is_id("allprojects") || all.is_id("subprojects"))
            && let Some(of) = self.bound(&p.text, blocks)
        {
            let on = match &of {
                Targets::Own => On::Own,
                Targets::These(all) => match all.as_slice() {
                    [one] => match one.only() {
                        Some(path) => On::Project(path.to_string()),
                        None => On::Spread(one.clone()),
                    },
                    _ => On::Others,
                },
                Targets::Unknown => On::Others,
            };
            let sp = self
                .block_over(std::slice::from_ref(all), Of::Here)
                .spread_in(Some(on))?;
            // Those of one that a condition picks: which ones is not looked at.
            let some = self.is_picked(&p.text, e, blocks);
            return Some(match sp.open {
                true => Targets::Unknown,
                false => Targets::These(vec![Spread { open: some, ..sp }]),
            });
        }
        if let Some(all) = self.listed(e, blocks, 0) {
            return Some(all);
        }
        const PROJECTS: &[&str] = &[
            "allprojects",
            "childProjects",
            "delegate",
            "findProject",
            "getAllprojects",
            "getChildProjects",
            "getParent",
            "getProject",
            "getRootProject",
            "getSubprojects",
            "owner",
            "parent",
            "project",
            "rootProject",
            "subprojects",
        ];
        let first = e.first()?;
        let own = first.is_id("project") && e.len() == 1;
        let word = |t: &Tok| t.kind == Kind::Ident && PROJECTS.contains(&t.text.as_str());
        // `p.project`, `childProjects.a`; not `rootProject.kotlin.x`.
        let named = e.last().is_some_and(word) || (word(first) && e.len() < 4);
        let held = e.len() == 1 && first.kind == Kind::Ident && self.holds(&first.text);
        let by_index = e.last().is_some_and(|t| t.is_p(']')) && word(first);
        let by_call = e.last().is_some_and(|t| t.is_p(')')) && word(first);
        // `(subprojects - x).findAll { ... }`.
        const SEVERAL: &[&str] = &[
            "allprojects",
            "childProjects",
            "getAllprojects",
            "getChildProjects",
            "getSubprojects",
            "subprojects",
        ];
        let several = |t: &Tok| t.kind == Kind::Ident && SEVERAL.contains(&t.text.as_str());
        // `["a", "b"].collect { project(":$it") }`.
        let gives = |k: usize| {
            let word = e
                .get(k)
                .filter(|t| t.is_id("project") || t.is_id("findProject"));
            let handed = k > 1 && e[k - 1].is_p(':') && e[k - 2].is_p(':');
            word.is_some() && (handed || e.get(k + 1).is_some_and(|t| t.is_p('(')))
        };
        let list = ["arrayOf", "listOf", "setOf"]
            .iter()
            .any(|w| first.is_id(w));
        let made = list || first.is_p('[') || e.last().is_some_and(|t| t.is_p('}'));
        let made = made && (0..e.len()).any(gives);
        // `(p as Project)`.
        let cast = first.is_p('(')
            && e.windows(2)
                .any(|w| w[0].is_id("as") && w[1].is_id("Project"));
        let any = named || held || by_index || by_call || made || cast || e.iter().any(several);
        let any = any || self.is_held(e, word);
        (!own && any).then_some(Targets::Unknown)
    }

    /// Whether the chain of calls `e` ends in a project as far as its words tell: with
    /// the call of a word that `gives` one, or as something of a variable that holds some.
    fn is_held(&self, e: &[Tok], gives: impl Fn(&Tok) -> bool) -> bool {
        // What a project has beside others.
        const OTHER: &[&str] = &[
            "android",
            "configurations",
            "dependencies",
            "ext",
            "extensions",
            "extra",
            "java",
            "kotlin",
            "plugins",
            "publishing",
            "tasks",
        ];
        let mut words: Vec<&Tok> = Vec::new();
        let mut open = 0usize;
        for t in e {
            crate::work::step(1);
            if t.is_open() {
                open += 1;
            } else if [')', ']', '}'].iter().any(|&c| t.is_p(c)) {
                open = open.saturating_sub(1);
            } else if open == 0 && t.kind == Kind::Ident {
                words.push(t);
            }
        }
        let Some((last, before)) = words.split_last() else {
            return false;
        };
        let held = |t: &&Tok| self.holds(&t.text);
        let own = !before.is_empty() && gives(last);
        // `ext.a`, `m.x`, `f()`.
        own || held(last) || before.first().is_some_and(held) && !OTHER.contains(&&*last.text)
    }

    /// Whether a condition decides for which projects the variable `name` of a loop or a
    /// block stands where `e` is: `subprojects.each { p -> if (p.name == "a") { e } }`.
    fn is_picked(&self, name: &str, e: &[Tok], blocks: &[Block]) -> bool {
        let binds = |b: &&Block| {
            crate::work::step(1);
            if b.name == "for" {
                let close = b.at.checked_sub(1);
                let open = close.and_then(|c| self.m.get(c).copied().filter(|&o| o < c));
                let head = open.zip(close).and_then(|(o, c)| self.toks.get(o + 1..c));
                return head.and_then(loop_of).is_some_and(|(n, _)| n == name);
            }
            let (own, last) = self.parameters(b.at);
            match own {
                true => last == Some(name),
                false => name == "it" && !is_control(&b.name) && b.name != "<anon>",
            }
        };
        let Some(b) = blocks.iter().rev().find(binds) else {
            return false;
        };
        // `e` is a part of the script: the place of its first token there.
        let start = self.toks.as_ptr().addr();
        let at = e.as_ptr().addr().checked_sub(start);
        let at = at.map(|n| n / std::mem::size_of::<Tok>());
        let at = at.filter(|&at| at < self.toks.len());
        let at = at.unwrap_or_else(|| blocks.last().map_or(0, |b| b.at + 1));
        // Of more conditions than are kept the last one has all.
        b.picked
            || self.gates.len() >= cond::MAX_GATES
            || self.gates.iter().any(|g| {
                crate::work::step(1);
                g.from() > b.at + 1 && g.has(at)
            })
    }

    /// The projects of `subprojects`, `rootProject`, `project(":x")`, a list of
    /// these, or a sum.
    fn listed(&self, e: &[Tok], blocks: &[Block], depth: usize) -> Option<Targets> {
        if depth > 4 || e.len() >= MAX_HEAD_TOKS {
            return None;
        }
        // At the top of `e`.
        let split = |e: &[Tok], at: char| -> Vec<(usize, usize)> {
            crate::work::step(e.len());
            let (mut out, mut from, mut open) = (Vec::new(), 0usize, 0usize);
            for (k, t) in e.iter().enumerate() {
                if t.is_open() {
                    open += 1;
                } else if [')', ']', '}'].iter().any(|&c| t.is_p(c)) {
                    open = open.saturating_sub(1);
                } else if open == 0 && t.is_p(at) {
                    out.push((from, k));
                    from = k + 1;
                }
            }
            out.push((from, e.len()));
            out
        };
        let join = |parts: Vec<(usize, usize)>| -> Option<Targets> {
            let mut all: Vec<Spread> = Vec::new();
            let several = parts.len() > 1;
            for (from, to) in parts {
                match self.listed(e.get(from..to)?, blocks, depth + 1)? {
                    Targets::These(more) => all.extend(more),
                    // That of the script among others has no name here.
                    Targets::Own if several => return Some(Targets::Unknown),
                    other => return Some(other),
                }
            }
            (!all.is_empty() && all.len() <= MAX_LISTED).then_some(Targets::These(all))
        };
        if let [t] = e
            && let Some(&(from, to)) = self.lists.get(&t.text)
            && t.kind == Kind::Ident
        {
            return self.listed(self.toks.get(from..to)?, &[], depth + 1);
        }
        let sum = split(e, '+');
        if sum.len() > 1 {
            // `a + b - c` takes `c` out of both.
            let less =
                |&(from, to): &(usize, usize)| split(e.get(from..to).unwrap_or(&[]), '-').len() > 1;
            return match sum.iter().skip(1).any(less) {
                true => None,
                false => join(sum),
            };
        }
        let inner = |open: usize| {
            let parts = split(e.get(open + 1..e.len() - 1)?, ',');
            let parts = parts.into_iter().map(|(f, t)| (f + open + 1, t + open + 1));
            join(parts.collect())
        };
        match e {
            // Brackets around all of it.
            [o, rest @ .., c] if o.is_p('(') && c.is_p(')') && split(e, '.').len() == 1 => {
                return self.listed(rest, blocks, depth + 1);
            }
            [o, .., c]
                if o.is_p('[') && c.is_p(']') && split(e, '.').len() == 1 && !self.kotlin =>
            {
                return inner(0);
            }
            [f, o, .., c]
                if ["listOf", "setOf"].iter().any(|w| f.is_id(w))
                    && o.is_p('(')
                    && c.is_p(')')
                    && split(e, '.').len() == 1 =>
            {
                return inner(1);
            }
            _ => {}
        }
        if let Some(on) = one_project(e) {
            return Some(Targets::of(self.in_blocks(on, blocks)));
        }
        // `[project].each {`.
        if depth > 0
            && let [t] = e
            && (t.is_id("project") || t.is_id("this") && self.kotlin)
        {
            return Some(
                self.bound(&t.text, blocks)
                    .unwrap_or_else(|| self.targets(blocks)),
            );
        }
        // `subprojects`, `rootProject.allprojects`, `project(":x").subprojects`.
        let at = split(e, '.');
        let place = |k: usize| at.get(k).and_then(|&(f, t)| e.get(f..t));
        let of_all = |t: &[Tok]| {
            let first = t.first();
            first.is_some_and(|t| t.is_id("subprojects") || t.is_id("allprojects"))
        };
        let (whose, from) = match (place(0)?, place(1)) {
            (first, _) if of_all(first) => (Of::Here, 0),
            (first, Some(next)) if of_all(next) => match one_project(first)? {
                On::Project(path) => (Of::Project(path), at.get(1)?.0),
                _ => (Of::Other, at.get(1)?.0),
            },
            _ => return None,
        };
        let b = self.block_over(e.get(from..)?, whose);
        let around = blocks.iter().rev().find_map(|b| self.run_for(b));
        Some(Targets::These(vec![b.spread_in(around)?]))
    }

    /// The block of `configure(head) { ... }`.
    fn block_over(&self, head: &[Tok], whose: Of) -> Block {
        Block {
            name: "configure".into(),
            label: None,
            pd: 0,
            test_set: false,
            head: head.to_vec(),
            of: None,
            whose,
            spread: None,
            listed: None,
            on: None,
            over: Vec::new(),
            holds: None,
            picked: false,
            at: 0,
        }
    }

    /// The project `on` with a path that counts from that of the script: a
    /// relative one counts from that of the block around.
    fn in_blocks(&self, on: On, blocks: &[Block]) -> On {
        match on {
            On::Project(path) if !path.starts_with(':') => {
                match blocks.iter().rev().find_map(|b| self.run_for(b)) {
                    None | Some(On::Own) => On::Project(path),
                    Some(On::Project(up)) if up == ":" => On::Project(format!(":{path}")),
                    Some(On::Project(up)) => On::Project(format!("{up}:{path}")),
                    _ => On::Others,
                }
            }
            on => on,
        }
    }

    /// The projects that `name` stands for, when it is the parameter of a block
    /// or a loop in `blocks`. One of something else is taken for the project of
    /// the script.
    fn bound(&self, name: &str, blocks: &[Block]) -> Option<Targets> {
        self.bound_to(name, blocks)
            .map(|of| of.unwrap_or(Targets::Own))
    }

    /// The same, with `None` in it for something that is not known to be a
    /// project.
    fn bound_to(&self, name: &str, blocks: &[Block]) -> Option<Option<Targets>> {
        for (k, b) in blocks.iter().enumerate().rev() {
            crate::work::step(1);
            let around = blocks.get(..k)?;
            if b.name == "for" {
                let close = b.at.checked_sub(1)?;
                let open = self.m.get(close).copied().filter(|&o| o < close)?;
                let head = self.toks.get(open + 1..close)?;
                if let Some((n, all)) = loop_of(head)
                    && n == name
                {
                    return Some(self.projects_of(all, around));
                }
                // One of several: `for ((name, p) in childProjects)`.
                if let Some((vars, all)) = loop_parts(head)
                    && vars.iter().any(|t| t.is_id(name))
                {
                    let of = self.projects_of(all, around);
                    return Some(of.map(|_| Targets::Unknown));
                }
                continue;
            }
            if is_control(&b.name) || b.name == "<anon>" {
                continue;
            }
            let (own, last) = self.parameters(b.at);
            let mine = match own {
                true => last == Some(name),
                false => name == "it",
            };
            if !mine && !(own && self.has_parameter(b.at, name)) {
                continue;
            }
            return match b.name.as_str() {
                // The number of the project is the last one there.
                "eachWithIndex" => {
                    let of = self.callee(b.at).and_then(|w| self.receiver(w, around));
                    Some(of.filter(|_| !mine))
                }
                // Another one than that of the project, as far as it is read.
                _ if !mine => {
                    let of = self.called(b.at).and_then(|w| self.receiver(w, around));
                    of.map(|_| Some(Targets::Unknown))
                }
                _ if b.picked => Some(Some(Targets::These(b.over.clone()))),
                "each" | "forEach" | "forEachIndexed" | "onEach" | "let" | "also" => {
                    let word = self.callee(b.at)?;
                    let of = self.receiver(word, around);
                    // `project.also { p -> ... }`.
                    let own = || {
                        let (from, end) = self.before(word.checked_sub(1)?)?;
                        let of = self.toks.get(from..end)?;
                        let is = matches!(of, [t] if t.is_id("project")
                            || t.is_id("this") && self.kotlin);
                        is.then(|| self.targets(around))
                    };
                    // `also { it.version = x }`; what `forEach {` alone goes over is that of
                    // a function or of a block around it.
                    let alone = !self.tok(word.checked_sub(1)?).is_some_and(|t| t.is_p('.'));
                    let held = around.last().and_then(|b| b.holds.as_ref());
                    if let Some(held) = held.filter(|_| alone) {
                        // `publications { each { it.version = x } }` of Groovy runs once,
                        // for the script, and not for the publications.
                        let script = !self.kotlin && b.name == "each";
                        let script = script && held.level == holder::Level::Publications;
                        return Some(script.then(|| self.targets(around)));
                    }
                    // `findAll { ... }.each { ... }` there is the same, when the filter lets it.
                    let level = around
                        .last()
                        .and_then(|b| b.holds.as_ref())
                        .map(|h| h.level);
                    if !self.kotlin && level == Some(holder::Level::Publications) {
                        let start = self.before(word.checked_sub(1)?).map(|(from, _)| from);
                        const PICKS: &[&str] = &["collect", "find", "findAll", "grep"];
                        let picks = |k: usize| PICKS.iter().any(|w| self.toks[k].is_id(w));
                        if start.is_some_and(picks) {
                            return Some(Some(Targets::Unknown));
                        }
                    }
                    if alone && word > 0 {
                        let one = b.name == "let" || b.name == "also";
                        return Some(Some(match one {
                            true => self.targets(around),
                            false => Targets::Unknown,
                        }));
                    }
                    Some(of.or_else(own))
                }
                "afterEvaluate" | "beforeEvaluate" => {
                    let of = self.receiver(self.callee(b.at)?, around);
                    Some(Some(of.unwrap_or_else(|| self.targets(around))))
                }
                "allprojects" | "subprojects" | "configure" | "project" | "with" | "run"
                | "tap" => Some(Some(self.targets(blocks.get(..=k)?))),
                "beforeProject" | "afterProject" => Some(Some(Targets::Unknown)),
                // A function that is not known, called on projects.
                _ => {
                    let of = self.called(b.at).and_then(|w| self.receiver(w, around));
                    of.map(|_| Some(Targets::Unknown))
                }
            };
        }
        None
    }

    /// The word whose block starts at `i`.
    fn callee(&self, i: usize) -> Option<usize> {
        let last = i.checked_sub(1)?;
        match self.tok(last)?.is_p(')') {
            true => self.opens(last)?.checked_sub(1),
            false => Some(last),
        }
    }

    /// Whether the block at `i` names its parameters, and the last one.
    fn parameters(&self, i: usize) -> (bool, Option<&str>) {
        let Some(end) = self.arrow(i) else {
            return (false, None);
        };
        // `Project p`, `p: Project`, and `(k, p)` that is one of two parts.
        let mut open = 0usize;
        let mut name = None;
        let mut typed = false;
        for t in self.toks.get(i + 1..end).unwrap_or(&[]) {
            crate::work::step(1);
            if t.is_p('<') || t.is_p('(') {
                open += 1;
                name = name.filter(|_| t.is_p('<'));
            } else if t.is_p('>') || t.is_p(')') {
                open = open.saturating_sub(1);
            } else if open > 0 {
                continue;
            } else if t.is_p(',') {
                (name, typed) = (None, false);
            } else if t.is_p(':') {
                typed = true;
            } else if t.kind == Kind::Ident && !typed {
                name = Some(t.text.as_str());
            }
        }
        (true, name)
    }

    /// Where the `->` behind the parameters of the block at `i` is.
    fn arrow(&self, i: usize) -> Option<usize> {
        let of_type = [',', ':', '.', '<', '>', '?', '(', ')'];
        for k in i + 1..i + MAX_HEAD_TOKS {
            crate::work::step(1);
            let t = self.tok(k)?;
            if t.is_p('-') {
                return self.tok(k + 1)?.is_p('>').then_some(k);
            }
            if t.kind != Kind::Ident && !of_type.iter().any(|&c| t.is_p(c)) {
                return None;
            }
        }
        None
    }

    /// Whether `name` is one of the parameters that the block at `i` names.
    fn has_parameter(&self, i: usize, name: &str) -> bool {
        let end = self.arrow(i).unwrap_or(i);
        let all = self.toks.get(i + 1..end).unwrap_or(&[]);
        all.iter().any(|t| {
            crate::work::step(1);
            t.is_id(name)
        })
    }

    /// Whether the script has a variable `name` that is given a project.
    fn holds(&self, name: &str) -> bool {
        self.held.contains(name)
    }

    fn run(mut self, max_nesting: usize) -> Facts {
        let applied = gradle_reach::plugins(self.toks, self.m);
        let mut applied = applied.into_iter().peekable();
        let froms = gradle_reach::applied_scripts(self.toks, self.m, self.kotlin);
        let mut froms = froms.into_iter().peekable();
        let mut markers = gradle_reach::registrations(self.toks, self.m);
        markers.sort_by_key(|x| x.0);
        let mut markers = markers.into_iter().peekable();
        let mut blocks: Vec<Block> = Vec::new();
        let mut pd = 0usize;
        let mut skip_until = 0usize;
        let mut i = 0usize;
        while let Some(t) = self.toks.get(i) {
            while let Some((at, line, named)) = applied.next_if(|a| a.0 <= i) {
                let mut ons = self.ons(i, at, &blocks);
                let mut conds = self.conds(i);
                let mut whose = self.whose_apply(at, &blocks);
                if whose == Some(runs::Whose::Script) {
                    ons = vec![On::Own];
                }
                if self.names_others(at) {
                    (ons, whose) = (vec![On::Others], None);
                }
                if whose == Some(runs::Whose::Either) && !matches!(ons.as_slice(), [On::Own]) {
                    self.gate_for_plugin(at, &named, &blocks);
                    self.f.conds.push(cond::Cond::Open);
                    conds.push(self.f.conds.len() - 1);
                    self.f.uses.push(Applied {
                        at,
                        named: named.clone(),
                        line,
                        on: On::Own,
                        block: false,
                        conds: conds.clone(),
                    });
                }
                self.f.uses.extend(ons.into_iter().map(|on| Applied {
                    at,
                    named: named.clone(),
                    line,
                    on,
                    block: false,
                    conds: conds.clone(),
                }));
            }
            while let Some((at, _, target)) = froms.next_if(|a| a.0 <= i) {
                if !self.settings {
                    self.applies_script(at, target, &blocks);
                }
            }
            while let Some((_, id, _)) = markers.next_if(|a| a.0 <= i) {
                if !self.settings {
                    self.marker(i, id, &blocks);
                }
            }
            if t.kind == Kind::Punct {
                if t.is_p('[') && !self.settings {
                    self.sets_indexed(i, &blocks);
                }
                if t.is_p('(') || t.is_p('[') {
                    pd += 1;
                } else if t.is_p(')') || t.is_p(']') {
                    pd = pd.saturating_sub(1);
                } else if t.is_p('{') {
                    let mut b = block_info(self.toks, self.m, i, pd, &blocks);
                    // What a filter of its projects says, when that is read.
                    let mut picked = match b.is_cross() {
                        true => self.picks(i, &mut b, &blocks),
                        false => None,
                    };
                    match b.name.as_str() {
                        // Groovy leaves the names in it to the script.
                        "afterEvaluate" | "beforeEvaluate" if self.kotlin => {
                            b.of = self.run_as(i, &blocks);
                            b.on = self.run_on(i, &blocks);
                        }
                        w if RUN_AS.contains(&w) => {
                            b.of = self.run_as(i, &blocks);
                            // `apply` of a project is for something else, and the names in
                            // it are those of the code around it.
                            match (w, self.run_on(i, &blocks)) {
                                ("apply", Some(_)) => b.of = None,
                                ("apply", None) => {}
                                (_, on) => b.on = on,
                            }
                        }
                        "dependencies" => b.on = self.receiver(i - 1, &blocks),
                        "project" if b.label.is_some() => {
                            let on = self.run_for(&b).unwrap_or(On::Others);
                            b.of = Some(self.in_blocks(on, &blocks));
                        }
                        // The `subprojects` in it are those of the project
                        // that the block around is for.
                        _ if picked.is_some() => {}
                        _ if b.is_cross() => {
                            let mut around = blocks.iter().rev();
                            let around = around.find_map(|x| self.others_of(x));
                            b.spread = b.spread_in(around);
                            if b.name == "configure"
                                && b.spread.as_ref().is_none_or(|s| s.open)
                                && let Some(Targets::These(all)) = self.listed(&b.head, &blocks, 0)
                                && !matches!(all.as_slice(), [sp] if b.spread.as_ref() == Some(sp))
                            {
                                b.spread = None;
                                b.listed = Some(all);
                            }
                        }
                        _ => {}
                    }
                    if matches!(
                        b.name.as_str(),
                        "each" | "forEach" | "forEachIndexed" | "for"
                    ) {
                        b.over = self.over(&b.name, i, &blocks);
                        // `subprojects.findAll { it.name == "x" }.each {`.
                        if !self.settings
                            && b.name != "for"
                            && let Some((sp, cond)) = self.picks_over(i, &blocks)
                        {
                            b.over = vec![sp];
                            b.picked = true;
                            self.pick(i, cond);
                        }
                    }
                    if !self.settings {
                        self.gate_block(i, &mut b, &blocks);
                        self.turn(i, &b, &blocks);
                        if let Some(cond) = picked.take() {
                            self.pick(i, cond);
                        }
                    }
                    if self.others_of(&b).is_some() {
                        let end = self.m.get(i).copied().filter(|&c| c != NO_MATCH);
                        self.f.foreign.add(i, end.unwrap_or(self.toks.len()));
                    }
                    if !self.settings {
                        b.holds = self.holds_what(i, &b, &blocks);
                        if b.holds.is_none() {
                            self.changed(i, &blocks);
                        }
                    }
                    if b.name == "dependencies" && !self.settings {
                        let to = b.on.clone();
                        self.elsewhere(i - 1, &blocks, to.unwrap_or_else(|| self.targets(&blocks)));
                    }
                    if blocks.len() >= max_nesting.saturating_mul(4) {
                        self.f
                            .notes
                            .push((t.line, "block nesting cap hit; rest skipped".into()));
                        (self.f.sets_over, self.f.pubs_over) = (true, true);
                        break;
                    }
                    let around = blocks.last().is_some_and(|b| b.holds.is_some());
                    if let Some(h) = b.holds.as_ref().filter(|_| !around) {
                        let to = h.to.clone();
                        let conds = self.conds(i);
                        // Of more than these, one may publish any project.
                        let all = &mut self.f.all_publishing;
                        let own = matches!(to, Targets::Own);
                        for of in to.list() {
                            match all.len() {
                                0..MAX_PUBLISHING => all.push((of, conds.clone())),
                                MAX_PUBLISHING => all.push((Spread::any(), Vec::new())),
                                _ => {}
                            }
                        }
                        if own {
                            self.f.publishing_block = true;
                            match branch_cond(&blocks) {
                                Some(c) => {
                                    self.f.cond_publishing.get_or_insert(c);
                                }
                                None => self.f.uncond_publishing_block = true,
                            }
                        }
                    }
                    blocks.push(b);
                    if !self.settings {
                        self.late_block(i, &blocks);
                    }
                } else if t.is_p('}') {
                    if let Some(b) = blocks.pop() {
                        pd = b.pd;
                    }
                }
                i += 1;
                continue;
            }
            if t.kind == Kind::Str && !self.settings {
                if ["archivesName", "archivesBaseName"].contains(&t.text.as_str()) {
                    self.archives(i, &blocks);
                }
                self.sets(i, &blocks);
            }
            if t.kind == Kind::Ident && !self.settings {
                self.expression(i);
                self.gate_word(i, &blocks);
                if self.sets(i, &blocks) {
                    self.restored(i);
                }
                self.dotted(i, &blocks);
                self.loose_name(i, &blocks);
                self.automated(i, &blocks);
                self.called_there(i, &blocks);
                if t.is_id("MavenPublication") {
                    self.publication(i, &blocks);
                } else if ["archivesName", "archivesBaseName", "setArchivesBaseName"]
                    .iter()
                    .any(|w| t.is_id(w))
                {
                    self.archives(i, &blocks);
                }
            }
            let base_pd = blocks.last().map_or(0, |b| b.pd);
            if i >= skip_until && pd == base_pd && stmt_start(self.toks, i) {
                if let Some(end) = self.statement(i, &blocks) {
                    skip_until = end;
                }
            }
            i += 1;
        }
        if self.settings {
            let mut all = self.toks.iter();
            self.f.for_projects = all.any(|t| {
                let words = [
                    "allprojects",
                    "beforeProject",
                    "projectsLoaded",
                    "subprojects",
                ];
                words.iter().any(|w| t.is_id(w))
            });
            let named = self.toks.iter().filter(|t| t.is_id("includeBuild"));
            self.f.include_unread = named.count() > self.f.included;
            self.f.managed_unread = self.managed() > self.f.managed_builds.len();
            self.f.build_file = self.build_file();
        }
        let mut applied_at: Vec<usize> = self.f.froms.iter().map(|a| a.at).collect();
        applied_at.extend(self.f.uses.iter().map(|u| u.at));
        applied_at.sort_unstable();
        self.f.lates.applied(&applied_at);
        coords::Lates::open_mixed(&mut self.f.sets, &applied_at);
        // After the nesting cap.
        self.f.uses.extend(applied.map(|(at, line, named)| Applied {
            at,
            named,
            line,
            on: On::Others,
            block: false,
            conds: Vec::new(),
        }));
        self.f
    }

    /// The first line that gives a project a build file which is not read as
    /// one: not `build.gradle`, nor the name of the project.
    fn build_file(&self) -> Option<u32> {
        let own_name = |s: &str| {
            let s = s.strip_suffix(".kts").unwrap_or(s);
            let name = s.strip_suffix(".gradle").and_then(|n| n.strip_prefix('$'));
            name.is_some_and(|n| {
                let n = n.trim_start_matches('{').trim_end_matches('}');
                n.rsplit('.').next() == Some("name")
            })
        };
        // The folder of a project has its name, unless something moves it.
        let moved = self.f.project_dirs.iter().any(|(path, dir)| {
            crate::work::step(1);
            path.rsplit(':').next() != Some(basename(dir))
        });
        let moved = moved || !self.f.renames.is_empty();
        self.toks.iter().enumerate().find_map(|(i, t)| {
            crate::work::step(1);
            if t.is_id("setBuildFileName") {
                return Some(t.line);
            }
            if !t.is_id("buildFileName") || !self.tok(i + 1)?.is_p('=') {
                return None;
            }
            if self.tok(i + 2).is_some_and(|c| c.is_p('=')) {
                return None;
            }
            let end = logical_end(self.toks, self.m, i + 2, true).min(i + 10);
            let known = match self.toks.get(i + 2..end).unwrap_or(&[]) {
                [s] if s.kind == Kind::Str => {
                    let plain = ["build.gradle", "build.gradle.kts"].contains(&s.text.as_str());
                    // `project(":a").buildFileName = "a.gradle"`.
                    let of = i.checked_sub(3).and_then(|k| self.tok(k));
                    let of = of.filter(|p| {
                        p.kind == Kind::Str && self.tok(i - 2).is_some_and(|c| c.is_p(')'))
                    });
                    let leaf = of.and_then(|p| p.text.rsplit(':').next());
                    let named = leaf.is_some_and(|l| {
                        let stem = s.text.strip_suffix(".kts").unwrap_or(&s.text);
                        !l.is_empty() && stem.strip_suffix(".gradle") == Some(l)
                    });
                    plain || ((own_name(&s.text) || named) && !moved)
                }
                [.., d, n, plus, s] if d.is_p('.') && n.is_id("name") && plus.is_p('+') => {
                    [".gradle", ".gradle.kts"].contains(&s.text.as_str()) && !moved
                }
                _ => false,
            };
            (!known).then_some(t.line)
        })
    }

    /// Note that what is declared at `i` is for other projects, if it is. `to`:
    /// those that have the rows.
    fn elsewhere(&mut self, i: usize, blocks: &[Block], to: Targets) {
        match (self.on(i, blocks), to) {
            (On::Own, Targets::Own) => {}
            // A variable stands for them: `p.dependencies { ... }`.
            // That of a function is one that it is called with, which is looked at there.
            (on, Targets::Unknown) => {
                let first = self.before(i.saturating_sub(1)).map_or(i, |(from, _)| from);
                let of = self.toks.get(first).map_or("", |t| t.text.as_str());
                match self.is_parameter(of, i) {
                    false => self.f.elsewhere.push((On::Others, Vec::new())),
                    true if matches!(on, On::Own) => {}
                    true => self.f.elsewhere.push((on, Vec::new())),
                }
            }
            (On::Own, Targets::These(all)) => {
                for sp in &all {
                    let on = match sp.only() {
                        Some(path) => On::Project(path.to_string()),
                        None => On::Spread(sp.clone()),
                    };
                    self.f.elsewhere.push((on, all.clone()));
                }
            }
            (on, Targets::These(all)) => self.f.elsewhere.push((on, all)),
            (on, _) => self.f.elsewhere.push((on, Vec::new())),
        }
    }

    /// Handle a statement starting at `i`; returns the index to skip to.
    fn statement(&mut self, i: usize, blocks: &[Block]) -> Option<usize> {
        let inner = blocks.iter().rev().find(|b| !is_transparent(&b.name));
        let inner_name = inner.map_or("", |b| b.name.as_str());
        let any = |n: &str| blocks.iter().any(|b| b.name == n);
        if self.settings {
            if inner_name == "plugins" {
                return self.plugin_statement(i, any("pluginManagement"), true);
            }
            return self.settings_statement(i, inner_name, any("pluginManagement"));
        }
        if inner_name == "plugins" && !any("pluginManagement") && !any("protobuf") {
            let own = blocks.len() == 1;
            return self.plugin_statement(i, false, own);
        }
        if inner_name == "dependencies" {
            let buildscript = any("buildscript");
            let test_set = inner.is_some_and(|b| b.test_set);
            return self.dep_statement(i, buildscript, test_set, blocks);
        }
        // `p.dependencies.add("implementation", "g:a:v")`.
        if let Some((a, of)) = self.adds(i, blocks) {
            // Any project can have it, or what it adds is not said here.
            if matches!(of, Some(Targets::Unknown)) || !self.adds_text(a) {
                let own = of.unwrap_or_else(|| self.targets(blocks));
                self.elsewhere(a - 2, blocks, own);
                return None;
            }
            let mut within = blocks.to_vec();
            within.push(Block {
                name: "dependencies".into(),
                label: None,
                pd: 0,
                test_set: false,
                head: Vec::new(),
                of: None,
                whose: Of::Here,
                spread: None,
                listed: None,
                on: of,
                over: Vec::new(),
                holds: None,
                picked: false,
                at: a,
            });
            let to = self.targets(&within);
            self.elsewhere(a - 2, blocks, to);
            let end = self.dep_statement(a, any("buildscript"), false, &within);
            if let Some(claim) = self.f.claims.last_mut().filter(|c| c.0 == a) {
                claim.0 = i;
            }
            return end;
        }
        // The Spring plugin's `dependencyManagement { imports { mavenBom x } }`
        // is `platform(x)`.
        if inner_name == "imports"
            && any("dependencyManagement")
            && self.tok(i).is_some_and(|t| t.is_id("mavenBom"))
        {
            let line = self.tok(i)?.line;
            let (args, end) = call_args(self.toks, self.m, i)?;
            let word = |kind, text: &str| Tok {
                kind,
                text: text.into(),
                line,
                interp: false,
            };
            self.f.claims.push((i, end));
            let to = self.targets(blocks);
            self.elsewhere(i, blocks, to.clone());
            for a in args {
                let mut arg = vec![word(Kind::Ident, "platform"), word(Kind::Punct, "(")];
                arg.extend(a);
                arg.push(word(Kind::Punct, ")"));
                self.f.deps.push(RawGradleDep {
                    config: "implementation".into(),
                    args: vec![arg],
                    line,
                    buildscript: false,
                    test_set: false,
                    at: i,
                    bound: Vec::new(),
                    for_unknown: matches!(to, Targets::Unknown),
                    names: self.names(blocks, &to),
                    within: self.within(blocks, &to),
                    to: match &to {
                        Targets::These(all) => all.clone(),
                        _ => Vec::new(),
                    },
                    rich: None,
                    conds: self.conds(i),
                });
            }
            return Some(end);
        }
        // The protobuf plugin's `protoc { artifact = 'g:a:v' }`, and the same
        // for each of its own plugins.
        if any("protobuf") && self.tok(i).is_some_and(|t| t.is_id("artifact")) {
            let line = self.tok(i)?.line;
            let eq = self.tok(i + 1).is_some_and(|t| t.is_p('='));
            let (args, end) = match eq {
                true => {
                    let end = logical_end(self.toks, self.m, i + 2, true);
                    (vec![self.toks.get(i + 2..end)?.to_vec()], end)
                }
                false => call_args(self.toks, self.m, i)?,
            };
            self.f.claims.push((i, end));
            let to = self.targets(blocks);
            self.elsewhere(i, blocks, to.clone());
            self.f.deps.push(RawGradleDep {
                config: "protoc".into(),
                args,
                line,
                buildscript: false,
                test_set: false,
                at: i,
                bound: Vec::new(),
                for_unknown: matches!(to, Targets::Unknown),
                names: self.names(blocks, &to),
                within: self.within(blocks, &to),
                to: match &to {
                    Targets::These(all) => all.clone(),
                    _ => Vec::new(),
                },
                rich: None,
                conds: self.conds(i),
            });
            return Some(end);
        }
        if let Some((a, to)) = self.applies(i, blocks) {
            let either = self.whose_apply(a, blocks) == Some(runs::Whose::Either);
            let before = self.f.applied.len();
            let end = self.apply_statement(a);
            let added = self.f.applied.get(before..).unwrap_or(&[]).to_vec();
            let cond = either.then(|| "the version of Gradle".to_string());
            if let Some(c) = cond.or_else(|| branch_cond(blocks)) {
                self.f
                    .cond_applied
                    .extend(added.iter().map(|id| (id.clone(), c.clone())));
            }
            // `configure(subprojects.filter { ... }) {}` applies to all
            // subprojects except those its predicate visibly rules out (a
            // literal name or a literal name set); what is not read of the
            // filter makes it a condition.
            if !matches!(to, Targets::Own) {
                // Perhaps it is for the project of the script.
                for id in added.iter().filter(|_| !either) {
                    *self.f.applied_away.entry(id.clone()).or_default() += 1;
                }
                let mut conds = self.conds(i);
                if either {
                    self.f.conds.push(cond::Cond::Open);
                    conds.push(self.f.conds.len() - 1);
                }
                for of in to.list() {
                    let all = added.iter();
                    let all = all.map(|id| (id.clone(), of.clone(), conds.clone()));
                    self.f.all_applied_filters.extend(all);
                }
            }
            return end;
        }
        // Strip `project.` qualifiers.
        let mut h = i;
        while self.tok(h).is_some_and(|t| t.is_id("project"))
            && self.tok(h + 1).is_some_and(|t| t.is_p('.'))
        {
            h += 2;
        }
        let publishing = any("publishing") || any("mavenPublishing") || any("publications");
        let top = inner.is_none() || inner_name == "buildscript";
        let all = matches!(inner_name, "allprojects" | "subprojects" | "configure");
        let ext = inner_name == "ext";
        if !(top || all || ext || publishing || inner_name == "base") {
            return None;
        }
        self.assignment(h, top, ext, publishing, inner_name == "base")
    }

    /// The `apply` of the statement at `i`, when it applies a plugin or a
    /// script, and the projects that it does so for: `apply plugin: "x"`,
    /// `plugins.apply("x")`, `project(":x").pluginManager.apply("x")`.
    fn applies(&self, i: usize, blocks: &[Block]) -> Option<(usize, Targets)> {
        let mut k = i;
        for _ in 0..16 {
            let t = self.tok(k).filter(|t| t.kind == Kind::Ident)?;
            let mut next = k + 1;
            if t.is_id("apply") && !self.tok(next).is_some_and(|t| t.is_p('.')) {
                break;
            }
            while self.tok(next).is_some_and(|t| t.is_p('(') || t.is_p('[')) {
                next = self.close(next)? + 1;
            }
            while self.tok(next).is_some_and(|t| t.is_p('?') || t.is_p('!')) {
                next += 1;
            }
            k = next + 1;
            if !self.tok(next)?.is_p('.') {
                return None;
            }
        }
        let a = k;
        if !self.tok(a)?.is_id("apply") {
            return None;
        }
        let by = a.checked_sub(2).filter(|&k| k >= i);
        let by = by.filter(|&k| {
            ["pluginManager", "plugins"]
                .iter()
                .any(|w| self.toks[k].is_id(w))
        });
        let word = by.unwrap_or(a);
        if word == i {
            return Some((a, self.targets(blocks)));
        }
        let (from, end) = self.before(word - 1)?;
        let of = self.toks.get(from..end)?;
        let to = self.projects_of(of, blocks);
        // `project.apply plugin: "x"`.
        let own = matches!(of, [t] if t.is_id("project") || t.is_id("this"));
        match to {
            None if own => Some((a, self.targets(blocks))),
            to => Some((a, to?)),
        }
    }

    /// The `add` of a statement at `i` that adds to the `dependencies` of a project, and
    /// the projects when it names some: `p.dependencies.add("api", x)`.
    fn adds(&self, i: usize, blocks: &[Block]) -> Option<(usize, Option<Targets>)> {
        let mut k = i;
        for _ in 0..16 {
            let t = self.tok(k).filter(|t| t.kind == Kind::Ident)?;
            if t.is_id("dependencies") {
                break;
            }
            let mut next = k + 1;
            while self.tok(next).is_some_and(|t| t.is_p('(') || t.is_p('[')) {
                next = self.close(next)? + 1;
            }
            while self.tok(next).is_some_and(|t| t.is_p('?') || t.is_p('!')) {
                next += 1;
            }
            k = next + 1;
            if !self.tok(next)?.is_p('.') {
                return None;
            }
        }
        let is = |k: usize, w: &str| self.tok(k).is_some_and(|t| t.is_id(w));
        let p = |k: usize, c: char| self.tok(k).is_some_and(|t| t.is_p(c));
        if !(is(k, "dependencies") && p(k + 1, '.') && is(k + 2, "add") && p(k + 3, '(')) {
            return None;
        }
        let (from, end) = match k == i {
            true => (k, k),
            false => self.before(k - 1)?,
        };
        let of = self.toks.get(from..end)?;
        let own = matches!(of, [t] if t.is_id("project") || t.is_id("this") && self.kotlin);
        let own = own || of.is_empty();
        match (!of.is_empty())
            .then(|| self.projects_of(of, blocks))
            .flatten()
        {
            None if own => Some((k + 2, None)),
            to => Some((k + 2, Some(to.unwrap_or(Targets::Unknown)))),
        }
        .filter(|_| self.added(k + 2).len() > 1)
    }

    /// What the `add` at `i` is given.
    fn added(&self, i: usize) -> Vec<Vec<Tok>> {
        let args = self.close(i + 1).and_then(|c| self.toks.get(i + 2..c));
        args.map(split_commas).unwrap_or_default()
    }

    /// Whether it is said there what the `add` at `i` adds, and not by a variable:
    /// `dependencies.add("api", d)`.
    fn adds_text(&self, i: usize) -> bool {
        let args = self.added(i);
        args.get(1)
            .is_some_and(|a| a.len() > 1 || a.iter().any(|t| t.kind == Kind::Str))
    }

    fn close(&self, open: usize) -> Option<usize> {
        self.m
            .get(open)
            .copied()
            .filter(|&c| c != NO_MATCH && c > open)
    }

    /// How many `includeBuild` are in a `pluginManagement` block.
    fn managed(&self) -> usize {
        let mut end = 0usize;
        let mut found = 0usize;
        for (i, t) in self.toks.iter().enumerate() {
            crate::work::step(1);
            if t.is_id("pluginManagement") && self.tok(i + 1).is_some_and(|t| t.is_p('{')) {
                // Without its bracket it goes on to the end.
                end = end.max(self.m.get(i + 1).copied().unwrap_or(NO_MATCH));
            }
            found += usize::from(i < end && t.is_id("includeBuild"));
        }
        found
    }

    fn settings_statement(&mut self, i: usize, inner_name: &str, managed: bool) -> Option<usize> {
        let t = self.tok(i)?.clone();
        if t.is_id("include") {
            let (args, end) = call_args(self.toks, self.m, i)?;
            for a in args {
                match a.as_slice() {
                    [s] if s.kind == Kind::Str && !s.text.contains('$') => {
                        let p = if s.text.starts_with(':') {
                            s.text.clone()
                        } else {
                            format!(":{}", s.text)
                        };
                        self.f.includes.push((p, s.line));
                    }
                    other => self.f.notes.push((
                        t.line,
                        format!("include({}) needs evaluation", text_of(other)),
                    )),
                }
            }
            return Some(end);
        }
        if t.is_id("includeBuild") {
            let (args, end) = call_args(self.toks, self.m, i)?;
            if let Some(path) = args.first().and_then(|a| included_path(a)) {
                if managed {
                    self.f.managed_builds.push(self.f.include_builds.len());
                }
                self.f.include_builds.push(path);
                self.f.included += 1;
            }
            return Some(end);
        }
        if t.is_id("rootProject")
            && self.tok(i + 1).is_some_and(|t| t.is_p('.'))
            && self.tok(i + 2).is_some_and(|t| t.is_id("name"))
        {
            let mut k = i + 3;
            if self.tok(k).is_some_and(|t| t.is_p('=')) {
                k += 1;
            }
            let end = logical_end(self.toks, self.m, k, true);
            self.f.root_name = Some(val_of(self.toks.get(k..end)?));
            self.f.root_name_line = Some(t.line);
            return Some(end);
        }
        if t.is_id("project") && self.tok(i + 1).is_some_and(|t| t.is_p('(')) {
            let close = self
                .m
                .get(i + 1)
                .copied()
                .filter(|&c| c != NO_MATCH && c > i)?;
            let path = self
                .tok(i + 2)
                .filter(|s| s.kind == Kind::Str && close == i + 3)?
                .text
                .clone();
            let prop = self.tok(close + 2)?.clone();
            if !self.tok(close + 1).is_some_and(|t| t.is_p('.'))
                || !self.tok(close + 3).is_some_and(|t| t.is_p('='))
            {
                return None;
            }
            let end = logical_end(self.toks, self.m, close + 4, true);
            let rhs = self.toks.get(close + 4..end)?;
            let strs: Vec<&Tok> = rhs.iter().filter(|t| t.kind == Kind::Str).collect();
            let path = if path.starts_with(':') {
                path
            } else {
                format!(":{path}")
            };
            match (prop.text.as_str(), strs.as_slice()) {
                ("name", [s]) => self.f.renames.push((path, s.text.clone(), s.line)),
                ("projectDir", [.., s]) => self.f.project_dirs.push((path, s.text.clone())),
                (p, _) => self.f.notes.push((
                    t.line,
                    format!("project({path}).{p} = {} needs evaluation", text_of(rhs)),
                )),
            }
            return Some(end);
        }
        if (t.is_id("fun") || t.is_id("def"))
            && self.tok(i + 1).is_some_and(|t| t.kind == Kind::Ident)
            && self.tok(i + 2).is_some_and(|t| t.is_p('('))
        {
            let name = self.tok(i + 1)?.text.clone();
            let close = self
                .m
                .get(i + 2)
                .copied()
                .filter(|&c| c != NO_MATCH && c > i)?;
            // The body is the next `{ ... }`.
            let body_open = (close.saturating_add(1)..self.toks.len().min(close + 8))
                .find(|&k| self.tok(k).is_some_and(|t| t.is_p('{')))?;
            let body_close = self
                .m
                .get(body_open)
                .copied()
                .filter(|&c| c != NO_MATCH && c > body_open)?;
            let includes = self
                .toks
                .get(body_open..body_close.min(self.toks.len()))
                .is_some_and(|b| b.iter().any(|t| t.is_id("include")));
            if includes {
                // `flag: Boolean = false` parameters.
                let params = self.toks.get(i + 3..close).unwrap_or(&[]);
                let flags: Vec<(String, bool)> = params
                    .windows(5)
                    .filter_map(|w| match w {
                        [n, c, ty, eq, v]
                            if n.kind == Kind::Ident
                                && c.is_p(':')
                                && ty.is_id("Boolean")
                                && eq.is_p('=')
                                && (v.is_id("true") || v.is_id("false")) =>
                        {
                            Some((n.text.clone(), v.is_id("true")))
                        }
                        _ => None,
                    })
                    .collect();
                self.f.helper_params.insert(name.clone(), flags);
                self.f.helpers.push((name, t.line, 0));
            }
            return Some(body_close.saturating_add(1));
        }
        if t.kind == Kind::Ident && inner_name.is_empty() {
            if let Some(h) = self.f.helpers.iter_mut().find(|h| h.0 == t.text) {
                h.2 += 1;
                let defaults = self
                    .f
                    .helper_params
                    .get(&t.text)
                    .cloned()
                    .unwrap_or_default();
                if self.tok(i + 1).is_some_and(|n| n.is_p('(')) {
                    let (args, end) = call_args(self.toks, self.m, i)?;
                    let path = match args.first().map(Vec::as_slice) {
                        Some([s]) if s.kind == Kind::Str && !s.text.contains('$') => {
                            if s.text.starts_with(':') {
                                s.text.clone()
                            } else {
                                format!(":{}", s.text)
                            }
                        }
                        _ => return Some(end),
                    };
                    // Every later argument must be `flag = true|false` for a
                    // known flag; a positional or computed argument makes the
                    // call opaque (no settled flags), never a silent default.
                    let mut flags = defaults;
                    for a in args.iter().skip(1) {
                        let set = match a.as_slice() {
                            [k, eq, v] if eq.is_p('=') && (v.is_id("true") || v.is_id("false")) => {
                                flags
                                    .iter_mut()
                                    .find(|f| f.0 == k.text)
                                    .map(|f| f.1 = v.is_id("true"))
                            }
                            _ => None,
                        };
                        if set.is_none() {
                            return Some(end);
                        }
                    }
                    self.f.helper_calls.push((path, flags, t.line));
                    return Some(end);
                }
            }
        }
        None
    }

    /// One entry of a `plugins` block; `managed`: of the one that only gives
    /// versions, in `pluginManagement`. `own`: of the script itself, and not
    /// of a block such as `gradlePlugin`, which describes plugins.
    fn plugin_statement(&mut self, i: usize, managed: bool, own: bool) -> Option<usize> {
        use gradle_reach::Named;
        let t = self.tok(i)?.clone();
        let end = logical_end(self.toks, self.m, i, true);
        let line = self.toks.get(i..end)?;
        // Where the value ends: `id 'x' version '1' apply false`.
        let word = |w: &str| line.iter().skip(1).position(|t| t.is_id(w)).map(|k| k + 1);
        let version = word("version").and_then(|v| {
            let rest = line.get(v + 1..)?;
            let rest = if rest.first().is_some_and(|t| t.is_p('(')) {
                let close = rest.iter().position(|t| t.is_p(')'))?;
                rest.get(1..close)?
            } else {
                let stop = rest
                    .iter()
                    .position(|t| t.is_id("apply"))
                    .unwrap_or(rest.len());
                rest.get(..stop)?
            };
            Some(val_of(rest))
        });
        let off = word("apply").is_some_and(|a| {
            line.get(a + 1..)
                .unwrap_or(&[])
                .iter()
                .take(2)
                .any(|t| t.is_id("false"))
        });
        let first_str = line
            .iter()
            .find(|t| t.kind == Kind::Str)
            .map(|t| t.text.clone());
        let arg: Vec<Tok> = match self.m.get(i + 1) {
            Some(&c) if self.tok(i + 1).is_some_and(|t| t.is_p('(')) => {
                if c == NO_MATCH || c <= i {
                    return None;
                }
                self.toks.get(i + 2..c)?.to_vec()
            }
            _ => {
                let stop = word("version").or(word("apply")).unwrap_or(line.len());
                line.get(1..stop).unwrap_or(&[]).to_vec()
            }
        };
        let mut u = PluginUse {
            id: None,
            alias: None,
            version,
            line: t.line,
        };
        let named = if t.is_id("id") || t.is_id("alias") {
            match gradle_reach::named(&arg) {
                Some(Named::Class(_)) | None => Named::Computed,
                Some(n) => n,
            }
        } else if t.is_id("kotlin") {
            match first_str {
                Some(s) if !s.contains('$') => Named::Id(format!("org.jetbrains.kotlin.{s}")),
                _ => Named::Computed,
            }
        } else if t.is_id("embeddedKotlin") || t.kind != Kind::Ident {
            return Some(end);
        } else {
            // `java`, `java-library`, `maven-publish`: core plugins; or the
            // accessor of a script plugin, `my.conventions`.
            self.f.applied.push(t.text.clone());
            let id = ident_chain(line).join(".");
            if own && !managed && off {
                self.f.off.push(Named::Id(id));
            } else if own && !managed {
                self.f.uses.push(Applied {
                    at: i,
                    named: Named::Id(id),
                    line: t.line,
                    on: On::Own,
                    block: true,
                    conds: Vec::new(),
                });
            }
            return Some(end);
        };
        match &named {
            Named::Id(id) => {
                u.id = Some(id.clone());
                if managed {
                    self.f
                        .managed
                        .extend(u.version.is_some().then(|| id.clone()));
                    return Some(end);
                }
                self.f.applied.push(id.clone());
            }
            Named::Alias(catalog, alias) => {
                // The accessor, less `.get().pluginId`.
                let mut chain = vec![catalog.clone().unwrap_or("libs".into()), "plugins".into()];
                chain.extend(alias.split('.').map(str::to_string));
                u.alias = Some(chain);
            }
            Named::Class(_) | Named::Computed => {}
        }
        if managed {
            return Some(end);
        }
        if own && off {
            self.f.off.push(named);
        } else if own {
            self.f.uses.push(Applied {
                at: i,
                named,
                line: t.line,
                on: On::Own,
                block: true,
                conds: Vec::new(),
            });
        }
        if u.id.is_some() || u.alias.is_some() {
            self.f.plugins.push(u);
        }
        Some(end)
    }

    fn apply_statement(&mut self, i: usize) -> Option<usize> {
        let (args, end) = call_args(self.toks, self.m, i)?;
        for a in &args {
            match a.as_slice() {
                [s] if s.kind == Kind::Str => self.f.applied.push(s.text.clone()),
                [c, ..] | [_, _, c, ..] if c.is_id("MavenPublishPlugin") => {
                    self.f.applied.push("maven-publish".into())
                }
                [k, sep, rest @ ..]
                    if k.kind == Kind::Ident && (sep.is_p(':') || sep.is_p('=')) =>
                {
                    let s = rest.iter().find(|t| t.kind == Kind::Str);
                    match (k.text.as_str(), s) {
                        ("plugin", Some(s)) => self.f.applied.push(s.text.clone()),
                        ("from", Some(s)) if !s.text.contains('$') => {
                            self.f.apply_from.push(s.text.clone())
                        }
                        _ => {}
                    }
                }
                _ => {}
            }
        }
        Some(end)
    }

    /// The name in `configurations["x"](...)`, and the place of its `]`.
    fn indexed_configuration(&self, i: usize) -> Option<(String, usize)> {
        let name = self.tok(i + 2)?;
        let read = self.tok(i + 1)?.is_p('[')
            && name.kind == Kind::Str
            && !name.text.contains('$')
            && self.tok(i + 3)?.is_p(']')
            && self.tok(i + 4)?.is_p('(');
        read.then(|| (name.text.clone(), i + 3))
    }

    fn dep_statement(
        &mut self,
        i: usize,
        buildscript: bool,
        test_set: bool,
        blocks: &[Block],
    ) -> Option<usize> {
        let t = self.tok(i)?.clone();
        // `def v = '1'`: a variable like one outside.
        if (t.is_id("val") || t.is_id("def"))
            && let [Some(n), Some(eq), Some(s)] = [1, 2, 3].map(|k| self.tok(i + k))
            && n.kind == Kind::Ident
            && eq.is_p('=')
            && s.kind == Kind::Str
            && logical_end(self.toks, self.m, i + 3, true) == i + 4
            && !self.f.vars.contains_key(&n.text)
        {
            let (name, value) = (n.text.clone(), s.clone());
            self.f.locals.insert(name.clone());
            self.var(&name, &[value]);
            return None;
        }
        if t.is_id("val") {
            let name = self.tok(i + 1)?.text.clone();
            let read = self.tok(i + 2)?.is_p('=')
                && ["platform", "enforcedPlatform"]
                    .iter()
                    .any(|w| self.tok(i + 3).is_some_and(|t| t.is_id(w)));
            let end = logical_end(self.toks, self.m, i + 3, true);
            self.f.notations.remove(&name);
            if read && end <= i + 3 + MAX_NOTATION {
                let value = self.toks.get(i + 3..end)?.to_vec();
                self.f.notations.insert(name, value);
            }
            return None;
        }
        let (config, mut args, end) = match t.kind {
            Kind::Ident
                if (t.text == "add" || t.text == "addProvider")
                    && self.tok(i + 1).is_some_and(|n| n.is_p('(')) =>
            {
                let (mut args, end) = call_args(self.toks, self.m, i)?;
                let first = args.first()?.clone();
                args.remove(0);
                // A literal configuration name maps as usual; a computed one
                // (`add(runtimeOnly.name, ...)`) is kept with scope `other`
                // instead of dropping the dependency.
                match first.as_slice() {
                    [c] if c.kind == Kind::Str && !c.text.contains('$') => {
                        (c.text.clone(), args, end)
                    }
                    _ => (format!("<computed: {}>", text_of(&first)), args, end),
                }
            }
            Kind::Ident if t.text == "configurations" => {
                let (name, close) = self.indexed_configuration(i)?;
                let (args, end) = call_args(self.toks, self.m, close)?;
                (name, args, end)
            }
            Kind::Ident if NOT_CONFIGS.contains(&t.text.as_str()) || rule::is_keyword(&t.text) => {
                return None;
            }
            Kind::Ident => {
                let (args, end) = call_args(self.toks, self.m, i)?;
                (t.text.clone(), args, end)
            }
            Kind::Str if self.tok(i + 1).is_some_and(|n| n.is_p('(')) => {
                let (args, end) = call_args(self.toks, self.m, i)?;
                (t.text.clone(), args, end)
            }
            _ => return None,
        };
        // The Spring plugin's `dependencyManagement { dependencies { dependency 'g:x:1'
        // } }` gives `g:x` a version where something uses it, and uses nothing.
        if blocks.iter().any(|b| b.name == "dependencyManagement") {
            // With what is in its closure: `dependencySet(...) { entry 'x' }`.
            let open = (i..=end).find(|&k| self.tok(k).is_some_and(|t| t.is_p('{')));
            let close = open.and_then(|k| self.close(k));
            let end = close.map_or(end, |c| end.max(c + 1));
            self.f.claims.push((i, end));
            return Some(end);
        }
        for a in &mut args {
            let value = match a.as_slice() {
                [n] if n.kind == Kind::Ident => self.f.notations.get(&n.text).cloned(),
                _ => None,
            };
            if let (Some(mut value), Some(n)) = (value, a.first()) {
                // Cited where it is used.
                value.iter_mut().for_each(|t| t.line = n.line);
                *a = value;
            }
        }
        // Behind the call, or its last argument.
        let closure = (i..=end).find(|&k| {
            crate::work::step(1);
            self.tok(k).is_some_and(|t| t.is_p('{'))
        });
        let rich = closure.and_then(|k| rich_of(self.toks, self.m, k));
        // A closure alone names nothing.
        if args.iter().any(|a| a.first().is_some_and(|t| !t.is_p('{'))) {
            self.f.claims.push((i, end));
            // The notation's own line: in a call split over lines
            // (`api(\n  variantOf(libs.x) { ... })`) that is where the
            // coordinate is written, not the configuration name.
            let line = args
                .first()
                .and_then(|a| a.first())
                .map_or(t.line, |x| x.line);
            let to = self.targets(blocks);
            self.f.deps.push(RawGradleDep {
                config,
                args,
                line,
                buildscript,
                test_set,
                at: i,
                bound: Vec::new(),
                for_unknown: matches!(to, Targets::Unknown),
                names: self.names(blocks, &to),
                within: self.within(blocks, &to),
                to: match &to {
                    Targets::These(all) => all.clone(),
                    _ => Vec::new(),
                },
                rich,
                conds: self.conds(i),
            });
        }
        Some(end)
    }

    fn assignment(
        &mut self,
        h: usize,
        top: bool,
        ext: bool,
        publishing: bool,
        base: bool,
    ) -> Option<usize> {
        let t = self.tok(h)?.clone();
        let next = self.tok(h + 1)?.clone();
        // `val x = "..."`, `def x = '...'`, `String x = "..."`.
        if (t.is_id("val") || t.is_id("var") || t.is_id("def") || t.is_id("String"))
            && next.kind == Kind::Ident
        {
            let mut k = h + 2;
            // `: String`, `: Map<String, String>`.
            if self.tok(k).is_some_and(|t| t.is_p(':')) {
                let ends = |j: &usize| {
                    let t = self.tok(*j);
                    t.is_none_or(|t| t.is_p('=') || t.is_id("by") || t.is_p('{') || t.is_p('('))
                };
                k = (k..k + MAX_TYPE).find(ends)?;
            }
            if self.tok(k).is_some_and(|t| t.is_p('=')) {
                let end = logical_end(self.toks, self.m, k + 1, true);
                let rhs = self.toks.get(k + 1..end)?;
                if !self.f.vars.contains_key(&next.text) {
                    self.f.locals.insert(next.text.clone());
                }
                self.var(&next.text, rhs);
                return Some(end);
            }
            if self.tok(k).is_some_and(|t| t.is_id("by")) {
                let end = logical_end(self.toks, self.m, k + 1, true);
                let rhs = self.toks.get(k + 1..end)?;
                let block = |j: usize, c| self.tok(k + j).is_some_and(|t| t.is_p(c));
                let name = &next.text;
                match rhs {
                    // `val x by extra("...")`, `by extra { "..." }`.
                    [e, o, s, c]
                        if e.is_id("extra")
                            && o.is_p('(')
                            && s.kind == Kind::Str
                            && c.is_p(')') =>
                    {
                        self.f.locals.remove(name);
                        self.var(name, std::slice::from_ref(s));
                    }
                    [e] if e.is_id("extra") && block(2, '{') => {
                        let value = self.toks.get(k + 3..k + 4).unwrap_or(&[]);
                        let one = block(4, '}') && value.iter().all(|t| t.kind == Kind::Str);
                        self.f.locals.remove(name);
                        self.var(name, if one { value } else { rhs });
                    }
                    [e, ..] if e.is_id("extra") && rhs.len() > 1 => {
                        self.f.locals.remove(name);
                        let text = Val::Computed(text_of(rhs));
                        self.f.vars.insert(name.clone(), text);
                    }
                    // `val x: String by project`: the property of that name.
                    _ => {
                        let words: Vec<&str> = rhs.iter().map(|t| t.text.as_str()).collect();
                        let of = match words.as_slice() {
                            ["project"] => Some("project"),
                            ["rootProject"] => Some("rootProject"),
                            ["extra"] | ["project", ".", "extra"] => Some("ext"),
                            ["rootProject", ".", "extra"] => Some("rootProject.ext"),
                            _ => None,
                        };
                        let value = match of {
                            Some(of) => Val::Ref(format!("{of}.{name}")),
                            None => Val::Computed(text_of(rhs)),
                        };
                        if !self.f.vars.contains_key(name) {
                            self.f.locals.insert(name.clone());
                        }
                        self.f.vars.insert(name.clone(), value);
                    }
                }
                return Some(end);
            }
            return None;
        }
        // `ext.x = ...`, `extra["x"] = ...`, `ext["x"] = ...`, `ext.set("x", ...)`.
        if t.is_id("ext") || t.is_id("extra") || (ext && t.is_id("set")) {
            let (name, k) = if next.is_p('.')
                && self
                    .tok(h + 2)
                    .is_some_and(|t| t.kind == Kind::Ident && t.text != "set")
            {
                (self.tok(h + 2)?.text.clone(), h + 3)
            } else if next.is_p('[')
                && self.tok(h + 2).is_some_and(|t| t.kind == Kind::Str)
                && self.tok(h + 3).is_some_and(|t| t.is_p(']'))
            {
                (self.tok(h + 2)?.text.clone(), h + 4)
            } else {
                let callee = if t.is_id("set") { h } else { h + 2 };
                if !self.tok(callee).is_some_and(|t| t.is_id("set")) {
                    return None;
                }
                let (args, end) = call_args(self.toks, self.m, callee)?;
                if let [n, v] = args.as_slice() {
                    if let [n] = n.as_slice() {
                        if n.kind == Kind::Str {
                            let v = v.clone();
                            self.f.locals.remove(&n.text);
                            self.var(&n.text.clone(), &v);
                        }
                    }
                }
                return Some(end);
            };
            if self.tok(k).is_some_and(|t| t.is_p('=')) {
                let end = logical_end(self.toks, self.m, k + 1, true);
                let rhs = self.toks.get(k + 1..end)?.to_vec();
                self.f.locals.remove(&name);
                self.var(&name, &rhs);
                return Some(end);
            }
            return None;
        }
        if t.kind != Kind::Ident {
            return None;
        }
        // `base.archivesName = ...`, `archivesName.set(...)`.
        let (name, mut k) = if t.is_id("base")
            && next.is_p('.')
            && self.tok(h + 2).is_some_and(|t| t.is_id("archivesName"))
        {
            ("archivesName".to_string(), h + 3)
        } else {
            (t.text.clone(), h + 1)
        };
        if name == "coordinates" && publishing {
            let (args, end) = call_args(self.toks, self.m, h)?;
            let vals: Vec<Val> = args.iter().map(|a| val_of(a)).collect();
            let all_lit = vals.iter().all(|v| matches!(v, Val::Lit { .. }));
            let mut it = vals.into_iter();
            self.f.pub_group = it.next().map(|v| (v, t.line));
            self.f.pub_artifact = it.next().map(|v| (v, t.line));
            self.f.pub_version = it.next().map(|v| (v, t.line));
            self.f.pub_exact = all_lit && self.f.pub_artifact.is_some();
            return Some(end);
        }
        let rhs_start = if self.tok(k).is_some_and(|t| t.is_p('=')) {
            k + 1
        } else if self.tok(k).is_some_and(|t| t.is_p('.'))
            && self.tok(k + 1).is_some_and(|t| t.is_id("set"))
            && self.tok(k + 2).is_some_and(|t| t.is_p('('))
        {
            k += 2;
            let close = self.m.get(k).copied().filter(|&c| c != NO_MATCH && c > k)?;
            let v = val_of(self.toks.get(k + 1..close)?);
            self.set_field(&name, v, t.line, top, ext, publishing, base);
            return Some(close + 1);
        } else if self
            .tok(k)
            .is_some_and(|n| n.kind == Kind::Str && n.line == t.line)
            && !ext
        {
            k // Groovy `group 'x'`
        } else if ext && self.tok(k).is_some_and(|t| t.is_p('=')) {
            k + 1
        } else {
            return None;
        };
        let end = logical_end(self.toks, self.m, rhs_start, true);
        let rhs = self.toks.get(rhs_start..end)?.to_vec();
        if ext {
            self.f.locals.remove(&name);
            self.var(&name, &rhs);
        } else {
            self.set_field(&name, val_of(&rhs), t.line, top, ext, publishing, base);
        }
        Some(end)
    }

    #[allow(clippy::too_many_arguments)]
    fn set_field(
        &mut self,
        name: &str,
        v: Val,
        line: u32,
        top: bool,
        ext: bool,
        publishing: bool,
        base: bool,
    ) {
        let f = &mut self.f;
        let slot = match name {
            // Those of the project: see [`coords`].
            "group" | "version" if top => return,
            "groupId" if publishing => &mut f.pub_group,
            "artifactId" if publishing => &mut f.pub_artifact,
            "version" if publishing => &mut f.pub_version,
            "archivesBaseName" if top => &mut f.archives_name,
            "archivesName" if top || base => &mut f.archives_name,
            _ => {
                if ext {
                    f.vars.insert(name.to_string(), v);
                }
                return;
            }
        };
        if slot.is_none() {
            *slot = Some((v, line));
        }
    }

    /// Record a variable; a Groovy map literal `[k: 'v']` becomes `name.k`.
    fn var(&mut self, name: &str, rhs: &[Tok]) {
        if let (Some(o), Some(c)) = (rhs.first(), rhs.last()) {
            if o.is_p('[') && c.is_p(']') && rhs.len() >= 2 {
                for entry in split_commas(rhs.get(1..rhs.len() - 1).unwrap_or(&[])) {
                    if let [k, sep, v @ ..] = entry.as_slice() {
                        if (k.kind == Kind::Ident || k.kind == Kind::Str) && sep.is_p(':') {
                            self.f.vars.insert(format!("{name}.{}", k.text), val_of(v));
                        }
                    }
                }
                return;
            }
        }
        self.f.vars.insert(name.to_string(), val_of(rhs));
    }
}

fn scan(toks: &[Tok], m: &[usize], kotlin: bool, settings: bool, max_nesting: usize) -> Facts {
    let package = ident_chain(toks.get(1..).unwrap_or(&[])).join(".");
    let package = (kotlin && toks.first().is_some_and(|t| t.is_id("package"))).then_some(package);
    Scanner {
        toks,
        m,
        up: brackets_around(toks, m),
        kotlin,
        settings,
        held: holders(toks, m),
        containers: HashSet::new(),
        lists: lists(toks, m),
        gates: Vec::new(),
        eithers: Vec::new(),
        turned: Vec::new(),
        known: cond::Known::of(&rule::View { toks, m, kotlin }),
        f: Facts {
            package,
            by_value: !gradle_reach::applies_a_value(toks, m).is_empty(),
            ..Facts::default()
        },
    }
    .run(max_nesting)
}

/// What a script of `kind` says, and what it can add beside that.
fn read(
    toks: &[Tok],
    m: &[usize],
    kotlin: bool,
    kind: Option<ScriptKind>,
    max_nesting: usize,
) -> (Facts, gradle_reach::Reach) {
    let settings = matches!(kind, None | Some(ScriptKind::Settings));
    let mut facts = scan(toks, m, kotlin, settings, max_nesting);
    let v = rule::View { toks, m, kotlin };
    if kind == Some(ScriptKind::ScriptPlugin) {
        facts.layout = Layout::of(&v);
    }
    if settings {
        facts.values = rule::Values::of_others(&v, true);
        facts.layout = Layout::of(&v);
        facts.code_sets = sets_of_code(&v);
    } else {
        facts.values = rule::Values::of(&v, &facts.vars, &facts.foreign);
        facts.values.bind_all(&mut facts.deps);
    }
    let of = match settings {
        true => rule::Of::Settings,
        false => rule::Of::Build {
            claims: &facts.claims,
            vars: &facts.vars,
            values: &facts.values,
            convention: kind == Some(ScriptKind::Convention),
        },
    };
    let reach = gradle_reach::of_script(toks, m, kotlin, of);
    (facts, reach)
}

/// [`read`] over a text.
#[cfg(test)]
pub(super) fn reach_of(src: &str, kotlin: bool, kind: ScriptKind) -> gradle_reach::Reach {
    let toks = lex(src, kotlin, 64);
    read(&toks, &matching(&toks), kotlin, Some(kind), 64).1
}

// ------------------------------------------------- build-logic name rules

/// One branch condition of a name rule.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum NameCond {
    StartsWith(String),
    EndsWith(String),
    Equals(String),
}

/// A literal `when` table over a project's name, read from build-logic
/// Kotlin sources (`val Project.artifactGroup get() = toArtifactGroup(name)`
/// with `fun toArtifactGroup(name: String) = when { name.startsWith("x") ->
/// "g" ... else -> "g" }`). It is matched, never evaluated: any branch that
/// is not a literal condition with a literal result rejects the whole table.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct NameRule {
    branches: Vec<(Vec<NameCond>, String)>,
    default: Option<String>,
}

impl NameRule {
    pub(crate) fn apply(&self, name: &str) -> Option<String> {
        for (conds, v) in &self.branches {
            let hit = conds.iter().any(|c| match c {
                NameCond::StartsWith(s) => name.starts_with(s.as_str()),
                NameCond::EndsWith(s) => name.ends_with(s.as_str()),
                NameCond::Equals(s) => name == s,
            });
            if hit {
                return Some(v.clone());
            }
        }
        self.default.clone()
    }
}

/// Most branches in one `when` table.
const MAX_RULE_BRANCHES: usize = 64;

/// A plain string literal (no template).
pub(super) fn plain_str(t: &Tok) -> Option<String> {
    (t.kind == Kind::Str && !(t.interp && t.text.contains('$'))).then(|| t.text.clone())
}

/// Parse `when { <cond> -> "lit" ... }` whose `{` is at `open`, with
/// conditions over `param`.
fn when_table(toks: &[Tok], m: &[usize], open: usize, param: &str) -> Option<NameRule> {
    let close = m
        .get(open)
        .copied()
        .filter(|&c| c != NO_MATCH && c > open)?;
    let body = toks.get(open + 1..close)?;
    let mut rule = NameRule::default();
    let mut k = 0usize;
    while k < body.len() {
        if rule.branches.len() > MAX_RULE_BRANCHES {
            return None;
        }
        // Conditions up to `->`.
        let mut conds = Vec::new();
        let mut is_else = false;
        loop {
            let t = body.get(k)?;
            if t.is_id("else") {
                is_else = true;
                k += 1;
            } else if t.is_id(param) {
                let next = body.get(k + 1)?;
                if next.is_p('=') && body.get(k + 2)?.is_p('=') {
                    conds.push(NameCond::Equals(plain_str(body.get(k + 3)?)?));
                    k += 4;
                } else if next.is_p('.')
                    && body.get(k + 3).is_some_and(|t| t.is_p('('))
                    && body.get(k + 5).is_some_and(|t| t.is_p(')'))
                {
                    let lit = plain_str(body.get(k + 4)?)?;
                    let f = body.get(k + 2)?;
                    conds.push(if f.is_id("startsWith") {
                        NameCond::StartsWith(lit)
                    } else if f.is_id("endsWith") {
                        NameCond::EndsWith(lit)
                    } else {
                        return None;
                    });
                    k += 6;
                } else {
                    return None;
                }
            } else {
                return None;
            }
            let t = body.get(k)?;
            if t.is_p('|') && body.get(k + 1).is_some_and(|t| t.is_p('|')) && !is_else {
                k += 2;
                continue;
            }
            if t.is_p('-') && body.get(k + 1).is_some_and(|t| t.is_p('>')) {
                k += 2;
                break;
            }
            return None;
        }
        let v = plain_str(body.get(k)?)?;
        k += 1;
        if is_else {
            rule.default = Some(v);
        } else {
            rule.branches.push((conds, v));
        }
    }
    (!rule.branches.is_empty()).then_some(rule)
}

/// The `when {` that a definition body starts with: `= when {` or
/// `{ return when {`, at or after `k`. Returns the index of its `{`.
fn when_at(toks: &[Tok], k: usize) -> Option<usize> {
    let mut k = k;
    if toks.get(k)?.is_p('{') && toks.get(k + 1)?.is_id("return") {
        k += 2;
    } else if toks.get(k)?.is_p('=') {
        k += 1;
    } else {
        return None;
    }
    (toks.get(k)?.is_id("when") && toks.get(k + 1)?.is_p('{')).then_some(k + 1)
}

/// Name rules of one build-logic Kotlin file: `Project` extension
/// properties that map the project name through a literal `when` table,
/// directly or through a one-argument function of the same file.
pub(crate) fn scan_name_rules(src: &str, max_nesting: usize) -> HashMap<String, NameRule> {
    let toks = lex(src, true, max_nesting);
    let m = matching(&toks);
    let mut funs: HashMap<String, NameRule> = HashMap::new();
    // property -> Ok(direct rule) | Err(function name)
    let mut props: Vec<(String, Result<NameRule, String>)> = Vec::new();
    for (i, t) in toks.iter().enumerate() {
        if t.is_id("fun") {
            // fun <f>(<param>: String)[: String] = when { ... }
            let (Some(f), Some(open)) = (toks.get(i + 1), toks.get(i + 2)) else {
                continue;
            };
            if f.kind != Kind::Ident || !open.is_p('(') {
                continue;
            }
            let Some(param) = toks.get(i + 3).filter(|t| t.kind == Kind::Ident) else {
                continue;
            };
            let Some(close) = m.get(i + 2).copied().filter(|&c| c != NO_MATCH && c > i) else {
                continue;
            };
            // Exactly one parameter.
            if toks
                .get(i + 3..close)
                .is_none_or(|a| a.iter().any(|t| t.is_p(',')))
            {
                continue;
            }
            let mut k = close + 1;
            if toks.get(k).is_some_and(|t| t.is_p(':')) {
                k += 2;
            }
            if let Some(w) = when_at(&toks, k) {
                if let Some(r) = when_table(&toks, &m, w, &param.text) {
                    funs.entry(f.text.clone()).or_insert(r);
                }
            }
        } else if t.is_id("val")
            && toks.get(i + 1).is_some_and(|t| t.is_id("Project"))
            && toks.get(i + 2).is_some_and(|t| t.is_p('.'))
        {
            // val Project.<p>[: String] get() = when {...} | <f>(name)
            let Some(p) = toks.get(i + 3).filter(|t| t.kind == Kind::Ident) else {
                continue;
            };
            let mut k = i + 4;
            if toks.get(k).is_some_and(|t| t.is_p(':')) {
                k += 2;
            }
            let getter = toks.get(k).is_some_and(|t| t.is_id("get"))
                && toks.get(k + 1).is_some_and(|t| t.is_p('('))
                && toks.get(k + 2).is_some_and(|t| t.is_p(')'));
            if !getter {
                continue;
            }
            k += 3;
            if let Some(w) = when_at(&toks, k) {
                if let Some(r) = when_table(&toks, &m, w, "name") {
                    props.push((p.text.clone(), Ok(r)));
                }
                continue;
            }
            let call = toks.get(k).is_some_and(|t| t.is_p('='))
                && toks.get(k + 2).is_some_and(|t| t.is_p('('))
                && toks.get(k + 3).is_some_and(|t| t.is_id("name"))
                && toks.get(k + 4).is_some_and(|t| t.is_p(')'));
            if let (true, Some(f)) = (call, toks.get(k + 1).filter(|t| t.kind == Kind::Ident)) {
                props.push((p.text.clone(), Err(f.text.clone())));
            }
        }
    }
    let mut out = HashMap::new();
    for (p, r) in props {
        let rule = match r {
            Ok(r) => Some(r),
            Err(f) => funs.get(&f).cloned(),
        };
        if let Some(r) = rule {
            out.entry(p).or_insert(r);
        }
    }
    out
}

/// A build-logic Kotlin source that may define name rules: under
/// `src/main/kotlin/` inside `buildSrc/`, `build-logic/`,
/// `build-settings-logic/` or a top-level `gradle/` tree.
pub(crate) fn is_build_logic_kotlin(path: &str) -> bool {
    if !path.ends_with(".kt") || !format!("/{path}").contains("/src/main/kotlin/") {
        return false;
    }
    let mut segs = path.split('/');
    segs.next() == Some("gradle")
        || path
            .split('/')
            .any(|s| matches!(s, "buildSrc" | "build-logic" | "build-settings-logic"))
}

/// A source of the build logic: a Kotlin one ([`is_build_logic_kotlin`]), or
/// a Java or Groovy one in the same places. A plugin class or a helper in it
/// can add dependencies.
pub(crate) fn is_build_logic_source(path: &str) -> bool {
    if is_build_logic_kotlin(path) {
        return true;
    }
    let ext = [".kt", ".java", ".groovy"];
    ext.iter().any(|x| path.ends_with(x))
        && format!("/{path}").contains("/src/main/")
        && (path.starts_with("gradle/") || logic_dir(path).is_some())
}

/// The folder of the build logic that `path` is in, by its name.
fn logic_dir(path: &str) -> Option<&str> {
    let mut end = 0;
    for s in path.split('/') {
        end += s.len();
        if matches!(
            s,
            "buildSrc"
                | "build-logic"
                | "build-settings-logic"
                | "build-conventions"
                | "build-plugins"
        ) {
            return path.get(..end);
        }
        end += 1;
    }
    None
}

/// Identifiers (whole words) of an expression's text.
pub(super) fn idents_of(text: &str) -> impl Iterator<Item = &str> {
    text.split(|c: char| !(c.is_alphanumeric() || c == '_'))
        .filter(|s| {
            s.chars()
                .next()
                .is_some_and(|c| c.is_alphabetic() || c == '_')
        })
}

// ---------------------------------------------------------------- catalogs

#[derive(Debug, Clone)]
pub(super) struct Versioned {
    pub(super) raw: String,
    pub(super) reason: Option<String>,
}

#[derive(Debug, Clone)]
pub(super) struct CatLib {
    pub(super) group: String,
    pub(super) artifact: String,
    pub(super) version: Option<Versioned>,
    /// The entry of `[versions]` that it takes its version from.
    pub(super) via: Option<String>,
}

#[derive(Debug, Clone)]
pub(super) struct CatPlugin {
    pub(super) id: String,
    pub(super) version: Option<Versioned>,
    pub(super) via: Option<String>,
}

#[derive(Debug, Clone, Default)]
pub(super) struct Catalog {
    pub(super) name: String,
    /// Its file.
    pub(super) path: String,
    /// Directory the catalog serves (the build root that owns `gradle/`).
    pub(super) root: String,
    pub(super) libs: HashMap<String, CatLib>,
    pub(super) bundles: HashMap<String, Vec<String>>,
    pub(super) plugins: HashMap<String, CatPlugin>,
    pub(super) versions: HashMap<String, Versioned>,
}

/// `.`, `-` and `_` are one separator in accessors; case is compared loosely.
pub(crate) fn alias_key(s: &str) -> String {
    s.chars()
        .map(|c| if c == '-' || c == '_' { '.' } else { c })
        .collect::<String>()
        .to_lowercase()
}

/// A rich version as one text: `strictly=1.5;reject=1.6`, or `1.5` where it
/// only says `require`.
pub(super) fn rich_raw(parts: &[(&str, &str)]) -> String {
    match parts {
        [("require", s)] => s.to_string(),
        _ => parts
            .iter()
            .map(|(k, s)| format!("{k}={s}"))
            .collect::<Vec<_>>()
            .join(";"),
    }
}

/// Longest list of rejected versions that is kept as it is written.
const MAX_REJECTED_LEN: usize = 256;

/// What a version of a catalog rejects: `reject = ["1.6", "1.7"]` as
/// `1.6,1.7`, and `rejectAll = true` as `+`, which is every version.
fn rejected(v: &toml::Value) -> Option<String> {
    let all = match v.get("rejectAll") {
        None => false,
        Some(toml::Value::Other(b)) => b != "false",
        Some(_) => true,
    };
    if all {
        return Some("+".to_string());
    }
    match v.get("reject")? {
        toml::Value::Array(list) if list.is_empty() => None,
        toml::Value::Array(list) => {
            let texts: Vec<&str> = list.iter().map(|r| r.as_str().unwrap_or("?")).collect();
            // Every library that refers to the version has a copy of it.
            let long = texts.iter().map(|t| t.len() + 1).sum::<usize>() > MAX_REJECTED_LEN;
            Some(if long { "?".into() } else { texts.join(",") })
        }
        one => Some(one.as_str().unwrap_or("?").to_string()),
    }
}

fn rich_version(v: &toml::Value, versions: &HashMap<String, Versioned>) -> Option<Versioned> {
    match v {
        toml::Value::Str(s) => {
            let (c, reason) = version_constraint(s);
            Some(Versioned { raw: c.raw, reason })
        }
        toml::Value::Table(_) => {
            if let Some(r) = v.get("ref").and_then(toml::Value::as_str) {
                return Some(versions.get(&alias_key(r)).cloned().unwrap_or(Versioned {
                    raw: format!("version.ref={r}"),
                    reason: Some(format!("version.ref {r:?} is not in [versions]")),
                }));
            }
            let rejected = rejected(v);
            let mut parts: Vec<(&str, &str)> = ["strictly", "require", "prefer"]
                .iter()
                .filter_map(|k| Some((*k, v.get(k)?.as_str()?)))
                .collect();
            let principal = parts.first()?.1;
            parts.extend(rejected.as_deref().map(|r| ("reject", r)));
            let raw = rich_raw(&parts);
            let (_, reason) = version_constraint(principal);
            Some(Versioned { raw, reason })
        }
        _ => None,
    }
}

/// The entry of `[versions]` that the library or plugin `t` names.
fn version_ref(t: &toml::Value) -> Option<String> {
    let of = t.get("version")?.get("ref")?.as_str()?;
    Some(alias_key(of))
}

pub(super) fn parse_catalog(
    f: &SourceFile,
    text: &str,
    input: &ParseInput<'_>,
    out: &mut Out<'_>,
) -> Option<Catalog> {
    let doc = match toml::parse(
        text,
        input.limits.max_nesting,
        input.limits.max_facts_per_file,
    ) {
        Ok(d) => d,
        Err(e) => {
            out.diag(
                at(f, e.line),
                Severity::Warn,
                if e.depth_cap {
                    DiagCode::DepthCap
                } else {
                    DiagCode::ParseError
                },
                e.message,
            );
            return None;
        }
    };
    let b = basename(&f.path);
    let dir = dirname(&f.path);
    let mut cat = Catalog {
        path: f.path.clone(),
        name: b.strip_suffix(".versions.toml").unwrap_or(b).to_string(),
        root: if basename(dir) == "gradle" {
            dirname(dir).to_string()
        } else {
            dir.to_string()
        },
        ..Catalog::default()
    };
    let table = |name: &'static str| {
        doc.iter()
            .filter(move |(h, _)| h == name)
            .flat_map(|(_, e)| e.iter())
    };
    for e in table("versions") {
        if let Some(v) = rich_version(&e.value, &HashMap::new()) {
            cat.versions.insert(alias_key(&e.key.join(".")), v);
        }
    }
    for e in table("libraries") {
        let alias = e.key.join(".");
        let lib = match &e.value {
            toml::Value::Str(s) => {
                let mut parts = s.splitn(3, ':');
                let (g, a) = (parts.next(), parts.next());
                let v = parts.next();
                match (g, a) {
                    (Some(g), Some(a)) => Some(CatLib {
                        group: g.to_string(),
                        artifact: a.to_string(),
                        version: v
                            .and_then(|v| rich_version(&toml::Value::Str(v.into()), &cat.versions)),
                        via: None,
                    }),
                    _ => None,
                }
            }
            t @ toml::Value::Table(_) => {
                let ga = match t.get("module").and_then(toml::Value::as_str) {
                    Some(m) => m
                        .split_once(':')
                        .map(|(g, a)| (g.to_string(), a.to_string())),
                    None => t
                        .get("group")
                        .and_then(toml::Value::as_str)
                        .zip(t.get("name").and_then(toml::Value::as_str))
                        .map(|(g, a)| (g.to_string(), a.to_string())),
                };
                ga.map(|(group, artifact)| CatLib {
                    group,
                    artifact,
                    version: t
                        .get("version")
                        .and_then(|v| rich_version(v, &cat.versions)),
                    via: version_ref(t),
                })
            }
            _ => None,
        };
        match lib {
            Some(l) => {
                cat.libs.insert(alias_key(&alias), l);
            }
            None => out.diag(
                at(f, e.line),
                Severity::Warn,
                DiagCode::ParseError,
                format!("catalog library {alias:?} has no group:artifact"),
            ),
        }
    }
    for e in table("bundles") {
        if let toml::Value::Array(items) = &e.value {
            cat.bundles.insert(
                alias_key(&e.key.join(".")),
                items
                    .iter()
                    .filter_map(|i| i.as_str().map(alias_key))
                    .collect(),
            );
        }
    }
    for e in table("plugins") {
        let p = match &e.value {
            toml::Value::Str(s) => {
                let (id, v) = s
                    .split_once(':')
                    .map_or((s.as_str(), None), |(i, v)| (i, Some(v)));
                Some(CatPlugin {
                    id: id.to_string(),
                    version: v
                        .and_then(|v| rich_version(&toml::Value::Str(v.into()), &cat.versions)),
                    via: None,
                })
            }
            t @ toml::Value::Table(_) => {
                t.get("id")
                    .and_then(toml::Value::as_str)
                    .map(|id| CatPlugin {
                        id: id.to_string(),
                        version: t
                            .get("version")
                            .and_then(|v| rich_version(v, &cat.versions)),
                        via: version_ref(t),
                    })
            }
            _ => None,
        };
        if let Some(p) = p {
            cat.plugins.insert(alias_key(&e.key.join(".")), p);
        }
    }
    Some(cat)
}

/// The entries of a `gradle.properties`, each with the line it starts on, in
/// the way that `java.util.Properties` reads them: a name ends at `=`, `:` or
/// a blank, a backslash at the end of a line joins the next one, and one in
/// front of a character stands for that. What is behind a value belongs to
/// it. A byte that is not ASCII is one character.
fn property_entries(text: &str) -> Vec<(String, String, u32)> {
    let bytes: String;
    let text = match text.is_ascii() {
        true => text,
        false => {
            bytes = text.bytes().map(char::from).collect();
            &bytes
        }
    };
    let blank = |c: char| [' ', '\t', '\u{c}'].contains(&c);
    let mut out = Vec::new();
    let mut open: Option<(String, u32)> = None;
    let mut lines = super::java_lines(text).peekable();
    while let Some((n, raw)) = lines.next() {
        crate::work::step(1);
        let line = raw.trim_start_matches(blank);
        if open.is_none() && (line.is_empty() || line.starts_with(['#', '!'])) {
            continue;
        }
        let (mut full, start) = open.take().unwrap_or((String::new(), n));
        let ends = line.bytes().rev().take_while(|&b| b == b'\\').count();
        if ends % 2 == 1 {
            full.push_str(line.get(..line.len() - 1).unwrap_or(""));
            if lines.peek().is_some() {
                open = Some((full, start));
                continue;
            }
        } else {
            full.push_str(line);
        }
        let mut escaped = false;
        let end = full.find(|c: char| {
            let ends = !escaped && (blank(c) || c == '=' || c == ':');
            escaped = !escaped && c == '\\';
            ends
        });
        let (key, rest) = full.split_at(end.unwrap_or(full.len()));
        let rest = rest.trim_start_matches(blank);
        let rest = rest.strip_prefix(['=', ':']).unwrap_or(rest);
        let value = rest.trim_start_matches(blank);
        out.push((unescape(key), unescape(value), start));
    }
    out
}

/// A name or a value of a property file without its backslashes.
fn unescape(s: &str) -> String {
    if !s.contains('\\') {
        return s.to_string();
    }
    let mut out = String::with_capacity(s.len());
    let mut chars = s.chars();
    while let Some(c) = chars.next() {
        if c != '\\' {
            out.push(c);
            continue;
        }
        match chars.next() {
            Some('t') => out.push('\t'),
            Some('n') => out.push('\n'),
            Some('r') => out.push('\r'),
            Some('f') => out.push('\u{c}'),
            Some('u') => {
                let hex: String = chars.by_ref().take(4).collect();
                let c = u32::from_str_radix(&hex, 16).ok().and_then(char::from_u32);
                out.push(c.unwrap_or(char::REPLACEMENT_CHARACTER));
            }
            Some(c) => out.push(c),
            None => {}
        }
    }
    out
}

/// `gradle.properties`: the value of each key.
pub(crate) fn parse_properties(text: &str) -> HashMap<String, String> {
    let all = property_entries(text).into_iter();
    all.map(|(k, v, _)| (k, v)).collect()
}

/// `gradle.properties`: the line each key's (last) entry starts on.
pub(crate) fn property_lines(text: &str) -> HashMap<String, u32> {
    let all = property_entries(text).into_iter();
    all.map(|(k, _, n)| (k, n)).collect()
}

// ---------------------------------------------------------------- model

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ScriptKind {
    Build,
    Settings,
    Convention,
    ScriptPlugin,
}

pub(crate) fn script_kind(path: &str) -> Option<ScriptKind> {
    let b = basename(path);
    let stem = b
        .strip_suffix(".gradle.kts")
        .or_else(|| b.strip_suffix(".gradle"))?;
    if stem == "settings" {
        return Some(ScriptKind::Settings);
    }
    if stem.ends_with(".settings") {
        return None; // settings plugin: no project, no publication
    }
    let p = format!("/{path}");
    if p.contains("/src/main/kotlin/") || p.contains("/src/main/groovy/") {
        return Some(ScriptKind::Convention);
    }
    if stem == "build" || stem == basename(dirname(path)) {
        return Some(ScriptKind::Build);
    }
    Some(ScriptKind::ScriptPlugin)
}

struct Script<'a> {
    file: &'a SourceFile,
    text: &'a str,
    facts: Facts,
}

struct Project {
    script: usize,
    dir: String,
    root: String,
    path: String,
    name: String,
    role: ModuleRole,
    module: Option<ModuleIdx>,
    /// How well `root` and `path` are known.
    placed: Placed,
    /// Other builds that can have a project in its folder; `None`: any.
    others: Vec<Option<String>>,
    /// Whether `name` is known.
    named: bool,
    /// Whether the settings give no project of its build another name in a way
    /// that is not read.
    names_read: bool,
    /// The convention scripts whose rows are the project's, in whatever way
    /// they are applied to it, nearest first.
    conventions: Vec<usize>,
    /// Those of them that it need not have.
    maybe: HashSet<usize>,
}

impl Project {
    /// One of which nothing is known.
    fn none() -> Project {
        Project {
            script: given::NO_SCRIPT,
            dir: String::new(),
            root: String::new(),
            path: String::new(),
            name: String::new(),
            role: ModuleRole::Primary,
            module: None,
            placed: Placed::Below,
            others: Vec::new(),
            named: false,
            names_read: false,
            conventions: Vec::new(),
            maybe: HashSet::new(),
        }
    }

    /// Its folder, or that of its build when it is moved out of that: what
    /// the build has for all counts there.
    fn top_dir(&self) -> &str {
        match under(&self.dir, &self.root) {
            true => &self.dir,
            false => &self.root,
        }
    }
}

/// Where the declaration stands whose values are asked for.
#[derive(Debug, Clone, Default)]
struct Site {
    /// Its script, when it is not that of the project.
    script: Option<usize>,
    /// The parameters around it that it is made with.
    bound: Vec<String>,
    /// Its first token.
    at: Option<usize>,
    /// The project that its script is run for. The block around it can be for
    /// another one.
    runs: Option<usize>,
    /// It need not run where it stands, but some time before the end.
    lazy: bool,
    /// The path of the project that the value is given to.
    gives: Option<String>,
    /// The names in it are those of a project which is not known.
    vague: bool,
}

/// See [`Gradle::has`].
type PluginOf = (String, String, usize, String);

/// See [`Gradle::events`].
type EventsOf = (String, String, usize, coords::Part);

/// See [`Gradle::applied_at`]: a project and a convention script.
type ConventionOf = (String, String, usize, usize);

struct Gradle<'a> {
    limits: &'a crate::parser::Limits,
    scripts: Vec<Script<'a>>,
    settings: BTreeMap<String, usize>,
    conventions: plugins::Conventions,
    /// By script: the convention scripts it applies itself, with their ids.
    applied_scripts: Vec<Vec<(usize, String)>>,
    /// Each script with one of these.
    applied_by: HashSet<(usize, usize)>,
    script_plugins: HashMap<String, usize>,
    props: HashMap<String, HashMap<String, String>>,
    /// Dir -> its `gradle.properties` and the line of each key.
    prop_lines: HashMap<String, (&'a SourceFile, HashMap<String, u32>)>,
    catalogs: Vec<Catalog>,
    /// Folder -> name -> the catalog that serves the scripts below it.
    catalog_at: HashMap<String, HashMap<String, usize>>,
    /// What code changes of the catalogs, by the build that it is for;
    /// `None`: any.
    catalog_changes: HashMap<Option<String>, gradle_reach::CatalogChanges>,
    projects: Vec<Project>,
    included: Vec<String>,
    /// Build-logic `Project` extension properties with a literal name table.
    name_rules: HashMap<String, NameRule>,
    /// By build root: the projects that do something to publish others, each
    /// with the script that does it.
    publishers: HashMap<String, reaches::Givers>,
    /// By script: for which other projects it has something.
    reaches: Vec<reaches::Reach>,
    /// By script, number of an `apply` in it and build: the projects for which that runs
    /// a script with something for others.
    appliers: std::cell::RefCell<HashMap<(usize, usize, String), std::rc::Rc<reaches::Givers>>>,
    /// See [`Self::bare_applied`].
    bare_applied: std::cell::RefCell<HashMap<(usize, usize, String), std::rc::Rc<reaches::Givers>>>,
    /// By build root: the paths of the projects that the settings give another
    /// name, to those that they are included by.
    renamed: HashMap<String, HashMap<String, String>>,
    /// Build-logic literal name sets (`val unpublished = setOf(...)`).
    name_sets: HashMap<String, HashSet<String>>,
    /// Those with an element that is not known.
    open_sets: HashSet<String>,
    /// Build-logic string constants (`val testUtilsModule = "test-utils"`).
    consts: HashMap<String, String>,
    /// Top-level build-logic string constants, visible to build scripts as
    /// plain names (`None`: declared with conflicting values).
    top_consts: HashMap<String, Option<String>>,
    /// Remaining expansion steps for the value being resolved.
    budget: std::cell::Cell<usize>,
    /// The budget or length cap stopped the value being resolved.
    cap_hit: std::cell::Cell<bool>,
    /// The variable that the value being resolved is made with and that can
    /// have another one (see [`values`]).
    unsure: std::cell::RefCell<Option<String>>,
    /// The declaration that is read.
    from: std::cell::RefCell<Site>,
    /// Whether a project has a plugin, by its build, its path, its script and the
    /// id: several can have no script.
    has: std::cell::RefCell<HashMap<PluginOf, Option<bool>>>,
    /// The scripts with something for other projects than their own.
    far: HashSet<usize>,
    /// Those that say something of publications, and those that apply one.
    says: HashSet<usize>,
    asks: HashSet<usize>,
    /// The builds of which a script declares a publication.
    declares: HashSet<String>,
    /// By script: the plugins it applies that publish by themselves, or are not
    /// known, by their place; [`cond::MAX_ITSELF`] at most.
    itself: HashMap<usize, Vec<usize>>,
    /// The builds with a plugin that makes publications of plugins.
    marks: HashSet<String>,
    /// By build root and path: the projects whose publications a script of one below
    /// them gets by the name `publishing`, see [`Self::index_leaks`].
    leaks: HashSet<(String, String)>,
    /// The builds that have more of them than are looked at.
    more_bare: std::cell::RefCell<HashSet<String>>,
    /// By build root: see [`Self::bare`].
    bares: std::cell::RefCell<HashMap<String, std::rc::Rc<Vec<Project>>>>,
    /// By build root, path and script of a project: see [`Self::runs_for`].
    runs: std::cell::RefCell<HashMap<(String, String, usize), std::rc::Rc<runs::Runs>>>,
    /// The builds with something that can apply plugins to any project of them;
    /// `None` before that is known.
    opaque: Option<HashSet<String>>,
    /// The builds whose own code makes publications, and those of which it gives
    /// projects the group of the root; `None`: any build.
    code_publishes: HashSet<Option<String>>,
    hands_group: HashSet<Option<String>>,
    /// The same for their version.
    hands_version: HashSet<Option<String>>,
    /// The builds of which other code than a script gives projects a group or a
    /// version: a plugin class, or a settings script.
    code_sets: HashSet<(Option<String>, coords::Part)>,
    settings_set: HashSet<(Option<String>, coords::Part)>,
    /// By build root: the names that settings give projects.
    renames: HashMap<String, coords::Renames>,
    /// By project: its number in the order in which Gradle goes over those of its build.
    turn_at: HashMap<usize, usize>,
    /// The builds in which a project can be evaluated out of its turn.
    turning: HashSet<String>,
    /// By build root, path and script of a project: see [`Self::has_there`].
    events: std::cell::RefCell<HashMap<EventsOf, std::rc::Rc<coords::Events>>>,
    /// See [`coords::HasOf`].
    nested: std::cell::RefCell<HashMap<coords::HasOf, coords::Has>>,
    /// By script: those of [`Facts::uses`] that can name a convention script that
    /// says something.
    own_uses: Vec<Vec<(usize, Option<usize>)>>,
    /// By project: see [`Self::convention_uses`].
    convention_uses:
        std::cell::RefCell<HashMap<(String, String, usize), std::rc::Rc<ConventionUses>>>,
    /// The scripts of which these are not all.
    many_uses: HashSet<usize>,
    /// Some convention script has something for the names or the publications of those
    /// that apply it.
    plugins_name: bool,
    /// See [`Self::has_any`].
    any_of: std::cell::RefCell<HashMap<(String, String, String), Option<bool>>>,
    /// See [`Gradle::plugin_uses`].
    plugin_uses: std::cell::RefCell<HashMap<PluginOf, std::rc::Rc<PluginUses>>>,
    asked_plugins: std::cell::Cell<usize>,
    /// See [`Gradle::applied_at`].
    applied_at: std::cell::RefCell<HashMap<ConventionOf, Option<(usize, usize)>>>,
    /// How deep a value is being made with others, and how many more statements
    /// are looked at for that.
    deep: std::cell::Cell<usize>,
    reads: std::cell::Cell<usize>,
    /// How many more publications are looked at, for all projects together.
    looks: std::cell::Cell<usize>,
    /// What gives the names of variables their values.
    places: given::Places,
    /// The scripts that are noted as not read in full.
    noted: HashSet<usize>,
    /// Those of others that are noted since a script which is applied has dependencies
    /// for their projects; what else that does is read.
    misses: HashSet<usize>,
    /// The build of a script that is not the nearest one above it, by folder.
    moved_to: HashMap<String, String>,
    /// Project dir -> project.
    root_of: HashMap<String, usize>,
    /// (build root, project path) -> project.
    by_path: HashMap<(String, String), usize>,
    /// (build root, name or dir basename) -> projects.
    by_name: HashMap<(String, String), Vec<usize>>,
    /// (build root, loose accessor) -> projects.
    by_accessor: HashMap<(String, String), Vec<usize>>,
    /// (build root, loose leaf name) -> projects.
    by_leaf: HashMap<(String, String), Vec<usize>>,
}

/// Whether the project path `s`, which has variables in it, can be `path`. What
/// is linked to a variable by a dot can be a part of it.
fn can_be(s: &str, path: &str) -> bool {
    crate::work::step(path.len());
    let word = |c: char| c.is_alphanumeric() || c == '_' || c == '.';
    let mut parts = s.split('$').enumerate().map(|(i, part)| match i {
        0 => part,
        _ => match part.strip_prefix('{') {
            Some(p) => p.split_once('}').map_or("", |(_, rest)| rest),
            None => part.trim_start_matches(word),
        },
    });
    let Some(mut left) = parts.next().and_then(|p| path.strip_prefix(p)) else {
        return false;
    };
    let rest: Vec<&str> = parts.collect();
    let Some((last, between)) = rest.split_last() else {
        return left.is_empty();
    };
    for part in between {
        match left.find(part) {
            Some(at) => left = left.get(at + part.len()..).unwrap_or(""),
            None => return false,
        }
    }
    left.ends_with(last)
}

/// Whether the project `path` is below `base`, or that itself.
fn is_in(path: &str, base: &str, with_self: bool) -> bool {
    match path == base {
        true => with_self,
        false => {
            base == ":"
                || path
                    .strip_prefix(base)
                    .is_some_and(|rest| rest.starts_with(':'))
        }
    }
}

/// The path from the root that `path` is in the script of `from`.
fn absolute(from: &Project, path: &str) -> String {
    if path.starts_with(':') {
        path.to_string()
    } else if from.path == ":" {
        format!(":{path}")
    } else {
        format!("{}:{path}", from.path)
    }
}

/// `dir` equals `anc` or lies under it.
pub(super) fn under(dir: &str, anc: &str) -> bool {
    anc.is_empty() || dir == anc || dir.strip_prefix(anc).is_some_and(|r| r.starts_with('/'))
}

/// The group and the version of a project.
struct Coord {
    group: Option<String>,
    version: Option<String>,
    /// Why a value was not found, or can be another one.
    notes: Vec<String>,
    /// The group can be another one.
    unsure: bool,
    /// It is that of the root project, which Gradle does not hand on: a guess.
    guess: bool,
    /// It is the group that Gradle gives a project which nothing gives one.
    usual: bool,
    /// A project that names this one can be given its name: it is certain, or no
    /// script gives another one.
    settled: bool,
}

/// Why a row is not certain when a filter of the projects that is not read, or
/// one that goes by a name that is not known, can leave its project out.
const BY_FILTER: &str = "needs evaluation: a filter of the projects decides it";

/// Why the version that the variable `name` gives needs evaluation.
fn another_version(name: String) -> String {
    format!("version needs evaluation: {name} can have another value")
}

/// What a version is given that is not worked out.
const RICH_VERSION: &str = "version { ... }";

/// The resolution of one notation.
enum Notation {
    Coord {
        group: String,
        artifact: String,
        version: Option<Versioned>,
        raw: String,
        coord_reason: Option<String>,
        source: DepSource,
        /// The package can be another one: a variable that names it can have
        /// another value.
        unsure: bool,
    },
    Project {
        target: Option<usize>,
        raw: String,
        unsure: bool,
    },
}

impl Notation {
    /// Whether it names a package or a project that is known.
    fn is_named(&self) -> bool {
        match self {
            Notation::Coord { coord_reason, .. } => coord_reason.is_none(),
            Notation::Project { target, .. } => target.is_some(),
        }
    }

    /// Whether the package or the project can be another one.
    fn unsure(&self) -> bool {
        match self {
            Notation::Coord { unsure, .. } | Notation::Project { unsure, .. } => *unsure,
        }
    }
}

impl<'a> Gradle<'a> {
    fn build_root(&self, dir: &str) -> String {
        if let Some(root) = self.moved_to.get(dir) {
            return root.clone();
        }
        let mut d = dir;
        loop {
            if self.settings.contains_key(d) || d.is_empty() {
                return d.to_string();
            }
            d = dirname(d);
        }
    }

    fn settings_facts(&self, root: &str) -> Option<&Facts> {
        self.settings
            .get(root)
            .and_then(|&i| self.scripts.get(i))
            .map(|s| &s.facts)
    }

    fn root_project(&self, root: &str) -> Option<&Project> {
        self.root_of.get(root).and_then(|&i| self.projects.get(i))
    }

    /// Fill the lookup maps.
    fn index_projects(&mut self) {
        let mut accessors = Vec::with_capacity(self.projects.len());
        for p in &self.projects {
            accessors.push(self.accessor_of(p));
        }
        let all = self.projects.iter().zip(accessors).enumerate();
        // Those whose path is known come before those that may have it.
        let (known, rest): (Vec<_>, Vec<_>) =
            all.partition(|(_, (p, _))| p.placed == Placed::Known);
        for (i, (p, acc)) in known.into_iter().chain(rest) {
            self.root_of.entry(p.dir.clone()).or_insert(i);
            self.by_path
                .entry((p.root.clone(), p.path.clone()))
                .or_insert(i);
            let mut names = vec![p.name.clone()];
            if basename(&p.dir) != p.name {
                names.push(basename(&p.dir).to_string());
            }
            for n in names {
                self.by_name.entry((p.root.clone(), n)).or_default().push(i);
            }
            self.by_accessor
                .entry((p.root.clone(), acc))
                .or_default()
                .push(i);
            self.by_leaf
                .entry((p.root.clone(), loose(&p.name)))
                .or_default()
                .push(i);
        }
    }

    /// Property files that `dir` within build `root` has: its own, that of the
    /// root, and those between, which a project below sees last.
    fn prop_chain(&self, dir: &str, root: &str) -> Vec<&HashMap<String, String>> {
        let between = ups(dir).skip(1);
        let between = between.take_while(|d| *d != root && under(d, root));
        let own = [dir, root].into_iter().take(1 + usize::from(dir != root));
        own.chain(between)
            .filter_map(|d| self.props.get(d))
            .collect()
    }

    fn prop(&self, p: &Project, keys: &[&str], own_dir_only: bool) -> Option<String> {
        let chain = if own_dir_only {
            self.props.get(&p.dir).into_iter().collect()
        } else {
            self.prop_chain(&p.dir, &p.root)
        };
        chain
            .iter()
            .find_map(|m| keys.iter().find_map(|k| m.get(*k)).cloned())
            .filter(|v| !v.is_empty())
    }

    /// What `f` resolves, and the variable of it that can have another value.
    fn with_doubt<T>(&self, f: impl FnOnce() -> T) -> (T, Option<String>) {
        let before = self.unsure.take();
        let value = f();
        (value, self.unsure.replace(before))
    }

    /// Whether the code in `here` is Groovy.
    fn is_groovy(&self, here: given::Here<'_>) -> bool {
        let script = self.scripts.get(here.script());
        script.is_some_and(|s| !s.file.path.ends_with(".kts"))
    }

    fn catalog(&self, p: &Project, name: &str) -> Option<&Catalog> {
        self.catalog_of(p, name).0
    }

    /// The catalog `name` of `p`, and whether it can be another one. Gradle
    /// takes that of the folder of the settings. One in a folder below is of
    /// a build that is run there, if at all.
    fn catalog_of(&self, p: &Project, name: &str) -> (Option<&Catalog>, bool) {
        let at = |d: &str| self.catalog_at.get(d)?.get(name).copied();
        let near = ups(p.top_dir()).find_map(|d| Some((d, at(d)?)));
        let Some((dir, near)) = near else {
            return (None, false);
        };
        let inner = dir != p.root && under(dir, &p.root);
        let layout = self.layout(&p.root).filter(|_| inner);
        let named = p.placed == Placed::Known && layout.is_some_and(|l| l.has(&p.path));
        let own = at(&p.root).filter(|_| named);
        let all = |i: usize| self.catalogs.get(i);
        (all(own.unwrap_or(near)), layout.is_some() && own.is_none())
    }

    /// The catalog `name` of the nearest folder at or above `dir` that has
    /// one.
    fn catalog_near(&self, dir: &str, name: &str) -> Option<&Catalog> {
        let i = ups(dir).find_map(|d| self.catalog_at.get(d)?.get(name))?;
        self.catalogs.get(*i)
    }

    /// Whether code of the build can give the entry `alias` of a catalog
    /// another value than its file.
    fn catalog_changed(
        &self,
        p: &Project,
        name: &str,
        table: gradle_reach::Table,
        alias: &str,
    ) -> bool {
        let of = |root: Option<String>| self.catalog_changes.get(&root);
        let mut all = [Some(p.root.clone()), None].into_iter().filter_map(of);
        self.catalog_of(p, name).1
            || (!self.catalog_changes.is_empty() && all.any(|c| c.has(name, table, alias)))
    }

    /// The version `v` of the entry `alias` of a catalog, and whether the
    /// entry itself can be another one.
    fn catalog_version(
        &self,
        p: &Project,
        name: &str,
        (table, alias): (gradle_reach::Table, &str),
        v: &Option<Versioned>,
        via: &Option<String>,
    ) -> (Option<Versioned>, bool) {
        let entry = self.catalog_changed(p, name, table, alias);
        let versions = gradle_reach::Table::Versions;
        // It is not known which build, and so which catalog.
        let entry = entry || p.placed == Placed::Lost;
        let of = |r: &String| self.catalog_changed(p, name, versions, r);
        let mut v = v.clone();
        if entry || via.as_ref().is_some_and(of) {
            let v = v.get_or_insert_with(|| Versioned {
                raw: String::new(),
                reason: None,
            });
            v.reason.get_or_insert_with(|| {
                format!("version needs evaluation: the settings change the catalog {name}")
            });
        }
        (v, entry)
    }

    /// The library `alias` of the catalog `name`.
    fn catalog_lib(&self, p: &Project, name: &str, alias: &str, l: &CatLib, raw: &str) -> Notation {
        let table = gradle_reach::Table::Libraries;
        let (version, unsure) = self.catalog_version(p, name, (table, alias), &l.version, &l.via);
        Notation::Coord {
            group: l.group.clone(),
            artifact: l.artifact.clone(),
            version,
            raw: raw.to_string(),
            coord_reason: None,
            source: DepSource::VersionCatalog,
            unsure,
        }
    }

    /// The plugin `alias` of the catalog `name`.
    fn catalog_plugin(
        &self,
        p: &Project,
        name: &str,
        alias: &str,
        pl: &CatPlugin,
        raw: &str,
    ) -> Notation {
        let table = gradle_reach::Table::Plugins;
        let (version, changed) =
            self.catalog_version(p, name, (table, alias), &pl.version, &pl.via);
        let mut n = plugin_coord(&pl.id, version, raw, DepSource::VersionCatalog);
        if let Notation::Coord { unsure, .. } = &mut n {
            *unsure = changed;
        }
        n
    }

    fn is_catalog_name(&self, p: &Project, name: &str) -> bool {
        self.catalog(p, name).is_some()
    }

    /// Expand `$x` / `${expr}` templates. Returns the text and the
    /// references that could not be expanded.
    fn expand(&self, p: &Project, text: &str, interp: bool) -> (String, Vec<String>) {
        self.expand_at(self.here(p), text, interp, 0)
    }

    /// [`Gradle::expand`] in the place `here`.
    fn expand_at(
        &self,
        here: given::Here<'_>,
        text: &str,
        interp: bool,
        depth: usize,
    ) -> (String, Vec<String>) {
        if depth == 0 {
            self.budget.set(EXPANSION_BUDGET);
            self.cap_hit.set(false);
        }
        let mut out = String::new();
        let mut bad = Vec::new();
        let cs: Vec<char> = text.chars().collect();
        let mut i = 0usize;
        while let Some(&c) = cs.get(i) {
            if c == ESCAPED_DOLLAR {
                out.push('$');
                i += 1;
                continue;
            }
            if !(interp && c == '$') {
                out.push(c);
                i += 1;
                continue;
            }
            let (expr, next) = if cs.get(i + 1) == Some(&'{') {
                let mut d = 0usize;
                let mut j = i + 1;
                while let Some(&e) = cs.get(j) {
                    if e == '{' {
                        d += 1;
                    } else if e == '}' {
                        d = d.saturating_sub(1);
                        if d == 0 {
                            break;
                        }
                    }
                    j += 1;
                }
                (
                    cs.get(i + 2..j.min(cs.len()))
                        .unwrap_or(&[])
                        .iter()
                        .collect::<String>(),
                    j + 1,
                )
            } else {
                let mut j = i + 1;
                while cs.get(j).is_some_and(|c| c.is_alphanumeric() || *c == '_') {
                    j += 1;
                }
                if j == i + 1 {
                    out.push('$');
                    i += 1;
                    continue;
                }
                // Groovy reads `$a.b` as `${a.b}`.
                let starts = |c: &char| c.is_alphabetic() || *c == '_';
                while self.is_groovy(here)
                    && cs.get(j) == Some(&'.')
                    && cs.get(j + 1).is_some_and(starts)
                {
                    j += 1;
                    while cs.get(j).is_some_and(|c| c.is_alphanumeric() || *c == '_') {
                        j += 1;
                    }
                }
                (cs.get(i + 1..j).unwrap_or(&[]).iter().collect(), j)
            };
            let left = self.budget.get();
            if left == 0 {
                self.cap_hit.set(true);
                bad.push(EXPANSION_CAP.to_string());
                break;
            }
            self.budget.set(left - 1);
            match self.resolve_expr(here, expr.trim(), depth) {
                Some(v) if out.len() + v.len() > MAX_EXPANDED_LEN => {
                    bad.push(EXPANSION_CAP.to_string());
                    break;
                }
                Some(v) => out.push_str(&v),
                None => {
                    out.push_str("${");
                    out.push_str(&expr);
                    out.push('}');
                    bad.push(expr.trim().to_string());
                }
            }
            i = next;
        }
        if depth == 0 && self.cap_hit.get() && !bad.iter().any(|b| b == EXPANSION_CAP) {
            bad.push(EXPANSION_CAP.to_string());
        }
        (out, bad)
    }

    fn resolve_val(&self, p: &Project, v: &Val) -> Result<String, String> {
        match v {
            Val::Lit { text, interp } => {
                let (s, bad) = self.expand(p, text, *interp);
                if bad.is_empty() {
                    Ok(s)
                } else {
                    Err(format!("unresolved {}", bad.join(", ")))
                }
            }
            Val::Ref(r) => {
                self.budget.set(EXPANSION_BUDGET);
                self.cap_hit.set(false);
                let v = self.resolve_expr(self.here(p), r, 0);
                if self.cap_hit.get() {
                    return Err(format!("unresolved reference {r} ({EXPANSION_CAP})"));
                }
                v.ok_or_else(|| format!("unresolved reference {r}"))
            }
            Val::Computed(t) => Err(format!("computed expression {t}")),
        }
    }

    /// Accessor of a project for `projects.x.y`, loosely normalized.
    fn accessor_of(&self, pr: &Project) -> String {
        let mut segs: Vec<&str> = pr.path.split(':').filter(|s| !s.is_empty()).collect();
        if let Some(last) = segs.last_mut() {
            *last = &pr.name;
        }
        segs.iter().map(|s| loose(s)).collect::<Vec<_>>().join(".")
    }

    fn find_project(&self, from: &Project, path: &str) -> Option<usize> {
        let path = absolute(from, path);
        if let Some(&i) = self.by_path.get(&(from.root.clone(), path.clone())) {
            return Some(i);
        }
        let leaf = path.rsplit(':').next().unwrap_or("");
        match self
            .by_name
            .get(&(from.root.clone(), leaf.to_string()))
            .map(Vec::as_slice)
        {
            Some([i]) => Some(*i),
            _ => None,
        }
    }

    /// The project `path` of `from`, when it has a script and is no other one.
    fn named(&self, from: &Project, path: Option<&str>) -> Option<&Project> {
        let path = path.filter(|p| !self.is_loose(from, p))?;
        let all = self.projects.get(self.find_project(from, path)?);
        all.filter(|p| p.placed == Placed::Known)
    }

    /// Whether the project `path` of `from` can be another one than
    /// [`Self::find_project`] gives.
    fn is_loose(&self, from: &Project, path: &str) -> bool {
        let unread = self.layout(&from.root).is_some_and(|l| l.unread.is_some());
        let relative = !path.starts_with(':') && from.placed != Placed::Known;
        let at = self.find_project(from, path);
        let at = at.and_then(|i| self.projects.get(i));
        // The settings can give it another folder than that of the script.
        let place = self.at_path(&from.root, &absolute(from, path));
        relative
            || from.placed == Placed::Lost
            || (unread && at.is_none_or(|p| p.placed != Placed::Known))
            || place.loose
            || at.is_some_and(|p| p.dir != place.dir)
    }

    /// Interpret one argument expression of a dependency declaration.
    fn interpret(
        &self,
        p: &Project,
        expr: &[Tok],
        scope: Scope,
        depth: usize,
        out: &mut Vec<(Notation, Scope)>,
        notes: &mut Vec<(DiagCode, String)>,
    ) {
        if expr.is_empty() {
            return;
        }
        // It has no row then, and says so ([`rule`]).
        let open = (
            DiagCode::UnevaluatedExpression,
            crate::model::not_in_full::CODE.to_string(),
        );
        if depth > self.limits.max_indirection {
            notes.push(open);
            return;
        }
        // Strip `project.dependencies.` / `dependencies.` qualifiers.
        let mut e = expr;
        while let [q, dot, rest @ ..] = e {
            if (q.is_id("project") || q.is_id("dependencies") || q.is_id("rootProject"))
                && dot.is_p('.')
                && rest.first().is_some_and(|t| t.kind == Kind::Ident)
            {
                e = rest;
            } else {
                break;
            }
        }
        let Some(head) = e.first() else {
            return;
        };
        if let Some(ns) = self.catalog_helper(p, e, notes) {
            out.extend(ns.into_iter().map(|n| (n, scope)));
            return;
        }
        let call_inner = || -> Option<Vec<Vec<Tok>>> {
            if !e.get(1)?.is_p('(') {
                return None;
            }
            let m = matching(e);
            let close = *m.get(1)?;
            if close == NO_MATCH {
                return None;
            }
            Some(split_commas(e.get(2..close)?))
        };
        if head.kind == Kind::Str {
            if e.len() > 1 {
                out.push((self.computed(e), scope));
                return;
            }
            out.push((self.string_notation(p, head), scope));
            return;
        }
        if head.kind != Kind::Ident {
            out.push((self.computed(e), scope));
            return;
        }
        // `files("a.jar") + x`: more than the first word says.
        let mut deep = 0usize;
        let joined = e.iter().any(|t| {
            if t.is_open() {
                deep += 1;
            } else if t.is_p(')') || t.is_p(']') || t.is_p('}') {
                deep = deep.saturating_sub(1);
            }
            deep == 0 && ['+', '?', '|'].iter().any(|&c| t.is_p(c))
        });
        if joined {
            out.push((self.computed(e), scope));
            return;
        }
        match head.text.as_str() {
            "platform" | "enforcedPlatform" => {
                match call_inner().and_then(|a| a.into_iter().next()) {
                    Some(inner) => {
                        self.interpret(p, &inner, Scope::Import, depth + 1, out, notes);
                    }
                    None => out.push((self.computed(e), Scope::Import)),
                }
            }
            "testFixtures" | "variantOf" => match call_inner().and_then(|a| a.into_iter().next()) {
                Some(inner) => self.interpret(p, &inner, scope, depth + 1, out, notes),
                None => out.push((self.computed(e), scope)),
            },
            "project" if e.get(1).is_some_and(|t| t.is_p('(')) => {
                let args = call_inner().unwrap_or_default();
                let path_tok = args.iter().find_map(|a| match a.as_slice() {
                    [s] if s.kind == Kind::Str => Some(s.clone()),
                    [k, sep, s]
                        if k.is_id("path")
                            && (sep.is_p(':') || sep.is_p('='))
                            && s.kind == Kind::Str =>
                    {
                        Some(s.clone())
                    }
                    _ => None,
                });
                let mut path = None;
                let mut unsure = false;
                if let Some(t) = path_tok {
                    let ((expanded, bad), doubt) =
                        self.with_doubt(|| self.expand(p, &t.text, t.interp));
                    unsure = doubt.is_some();
                    if bad.is_empty() {
                        path = Some(expanded);
                    } else {
                        let raw = format!("project({:?})", t.text.replace(ESCAPED_DOLLAR, "$"));
                        out.push((
                            Notation::Coord {
                                group: String::new(),
                                artifact: raw.clone(),
                                version: None,
                                raw,
                                coord_reason: Some(format!(
                                    "project path needs evaluation: {}",
                                    bad.iter()
                                        .map(|b| format!("${{{b}}}"))
                                        .collect::<Vec<_>>()
                                        .join(", ")
                                )),
                                source: DepSource::Declared,
                                unsure: false,
                            },
                            scope,
                        ));
                        return;
                    }
                }
                match path {
                    Some(path) => out.push((
                        Notation::Project {
                            target: self.find_project(p, &path),
                            raw: format!("project({path:?})"),
                            unsure: unsure || self.is_loose(p, &path),
                        },
                        scope,
                    )),
                    None => out.push((self.computed(e), scope)),
                }
            }
            "kotlin" if e.get(1).is_some_and(|t| t.is_p('(')) => {
                let args = call_inner().unwrap_or_default();
                let strs: Vec<&Tok> = args
                    .iter()
                    .filter_map(|a| match a.as_slice() {
                        [s] if s.kind == Kind::Str => Some(s),
                        _ => None,
                    })
                    .collect();
                match strs.as_slice() {
                    [m, rest @ ..] => {
                        let version = rest.first().map(|v| {
                            let ((s, bad), doubt) =
                                self.with_doubt(|| self.expand(p, &v.text, v.interp));
                            let (c, reason) = version_constraint(&s);
                            let reason = reason.or(doubt.map(another_version));
                            Versioned {
                                raw: if bad.is_empty() {
                                    c.raw
                                } else {
                                    v.text.clone()
                                },
                                reason: if bad.is_empty() {
                                    reason
                                } else {
                                    Some(format!("unresolved {}", bad.join(", ")))
                                },
                            }
                        });
                        out.push((
                            Notation::Coord {
                                group: "org.jetbrains.kotlin".into(),
                                artifact: format!("kotlin-{}", m.text),
                                version,
                                raw: format!("kotlin({:?})", m.text),
                                coord_reason: None,
                                source: DepSource::Declared,
                                unsure: false,
                            },
                            scope,
                        ));
                    }
                    [] => out.push((self.computed(e), scope)),
                }
            }
            "files" | "fileTree" | "gradleApi" | "gradleTestKit" | "localGroovy" | "zipTree"
            | "layout" | "sourceSets" | "configurations" | "components" => {}
            // A package of another ecosystem has no row here.
            "npm" => notes.push(open),
            "projects" if e.get(1).is_some_and(|t| t.is_p('.')) => {
                let chain = ident_chain(e.get(2..).unwrap_or(&[]));
                let want = chain
                    .iter()
                    .filter(|s| !matches!(s.as_str(), "dependencyProject" | "get"))
                    .map(|s| loose(s))
                    .collect::<Vec<_>>()
                    .join(".");
                let unique = |m: &HashMap<(String, String), Vec<usize>>, k: String| match m
                    .get(&(p.root.clone(), k))
                    .map(Vec::as_slice)
                {
                    Some([i]) => Some(*i),
                    _ => None,
                };
                // Flat accessors for nested directories (custom settings
                // DSLs) fall back to a unique leaf name.
                let target = unique(&self.by_accessor, want.clone()).or_else(|| {
                    (chain.len() == 1)
                        .then(|| unique(&self.by_leaf, want.clone()))
                        .flatten()
                });
                out.push((
                    Notation::Project {
                        target,
                        raw: format!("projects.{}", chain.join(".")),
                        unsure: false,
                    },
                    scope,
                ));
            }
            name if e.get(1).is_some_and(|t| t.is_p('.')) && self.is_catalog_name(p, name) => {
                let Some(cat) = self.catalog(p, name) else {
                    return;
                };
                let mut chain = ident_chain(e.get(2..).unwrap_or(&[]));
                while chain
                    .last()
                    .is_some_and(|s| matches!(s.as_str(), "get" | "asProvider"))
                {
                    chain.pop();
                }
                let raw = format!("{name}.{}", chain.join("."));
                match chain.first().map(String::as_str) {
                    Some("bundles") => {
                        let key = alias_key(&chain.get(1..).unwrap_or(&[]).join("."));
                        let changed =
                            self.catalog_changed(p, name, gradle_reach::Table::Bundles, &key);
                        match cat.bundles.get(&key) {
                            Some(members) => {
                                for m in members {
                                    match cat.libs.get(m) {
                                        Some(l) => {
                                            let mut n = self.catalog_lib(p, name, m, l, &raw);
                                            if let Notation::Coord { unsure, .. } = &mut n {
                                                *unsure |= changed;
                                            }
                                            out.push((n, scope));
                                        }
                                        None => {
                                            notes.push((
                                                DiagCode::UnknownCatalogAlias,
                                                format!("bundle {raw} names unknown library {m:?}"),
                                            ));
                                            out.push((unknown_alias(m), scope));
                                        }
                                    }
                                }
                            }
                            None => {
                                notes.push((
                                    DiagCode::UnknownCatalogAlias,
                                    format!("{raw} is not a bundle of catalog {name}"),
                                ));
                                out.push((unknown_alias(&raw), scope));
                            }
                        }
                    }
                    Some("versions") => out.push((unknown_alias(&raw), scope)),
                    Some("plugins") => {
                        // `libs.plugins.x.markerCoordinates`: an extension of
                        // the build that makes the dependency of the plugin.
                        let marker = |s: &String| s.to_lowercase().contains("marker");
                        if chain.len() > 2 && chain.last().is_some_and(marker) {
                            chain.pop();
                        }
                        let key = alias_key(&chain.get(1..).unwrap_or(&[]).join("."));
                        let n = match cat.plugins.get(&key) {
                            Some(pl) => self.catalog_plugin(p, name, &key, pl, &raw),
                            None => unknown_alias(&raw),
                        };
                        out.push((n, scope));
                    }
                    _ => {
                        let key = alias_key(&chain.join("."));
                        match cat.libs.get(&key) {
                            Some(l) => out.push((self.catalog_lib(p, name, &key, l, &raw), scope)),
                            None => {
                                notes.push((
                                    DiagCode::UnknownCatalogAlias,
                                    format!("{raw} is not in catalog {name}"),
                                ));
                                out.push((unknown_alias(&raw), scope));
                            }
                        }
                    }
                }
            }
            _ => {
                // Map notation inside one expression is handled by the
                // caller; non-coordinate file collections are skipped.
                let t = text_of(e);
                if t.ends_with(".output") || t.ends_with(".outputs") || t.contains("sourceSets") {
                    return;
                }
                out.push((self.computed(e), scope));
            }
        }
    }

    /// `helper("alias")` where `"alias"` names an entry of the catalog:
    /// repo-defined lookups such as `library("x")`, `dependencyFromLibs("x")`
    /// or `libs.findLibrary("x").get()`. A guess, so it is noted.
    fn catalog_helper(
        &self,
        p: &Project,
        e: &[Tok],
        notes: &mut Vec<(DiagCode, String)>,
    ) -> Option<Vec<Notation>> {
        const NOT_HELPERS: &[&str] = &[
            "project",
            "kotlin",
            "platform",
            "enforcedPlatform",
            "testFixtures",
            "files",
            "fileTree",
            "npm",
            "add",
        ];
        let j = (0..e.len()).find(|&j| {
            e.get(j).is_some_and(|t| t.kind == Kind::Ident)
                && e.get(j + 1).is_some_and(|t| t.is_p('('))
                && e.get(j + 2).is_some_and(|t| t.kind == Kind::Str)
                && e.get(j + 3).is_some_and(|t| t.is_p(')'))
        })?;
        let callee = e.get(j)?;
        let alias = e.get(j + 2)?;
        if NOT_HELPERS.contains(&callee.text.as_str()) || alias.text.contains('$') {
            return None;
        }
        let qualifier_ok = e
            .get(..j)?
            .iter()
            .all(|t| t.kind == Kind::Ident || t.is_p('.'));
        let tail_ok = e
            .get(j + 4..)?
            .iter()
            .all(|t| t.is_p('.') || t.is_p('(') || t.is_p(')') || t.is_p('!') || t.is_id("get"));
        if !qualifier_ok || !tail_ok {
            return None;
        }
        let cat_name = e
            .first()
            .filter(|t| j > 0 && self.is_catalog_name(p, &t.text))
            .map_or("libs", |t| t.text.as_str());
        let cat = self.catalog(p, cat_name)?;
        let key = alias_key(&alias.text);
        let raw = text_of(e);
        let found: Vec<Notation> = if callee.text.to_lowercase().contains("bundle") {
            cat.bundles
                .get(&key)?
                .iter()
                .filter_map(|m| Some(self.catalog_lib(p, cat_name, m, cat.libs.get(m)?, &raw)))
                .collect()
        } else {
            vec![self.catalog_lib(p, cat_name, &key, cat.libs.get(&key)?, &raw)]
        };
        notes.push((
            DiagCode::UnevaluatedExpression,
            format!(
                "{raw}: read as catalog alias {:?} of {cat_name} through helper {}",
                alias.text, callee.text
            ),
        ));
        Some(found)
    }

    fn computed(&self, e: &[Tok]) -> Notation {
        let t = text_of(e);
        Notation::Coord {
            group: String::new(),
            artifact: t.clone(),
            version: None,
            raw: t.clone(),
            coord_reason: Some(format!("computed Gradle notation: {t}")),
            source: DepSource::Declared,
            unsure: false,
        }
    }

    /// `"g:a[:v[:classifier]][@ext]"`, with templates.
    fn string_notation(&self, p: &Project, s: &Tok) -> Notation {
        let parts = split_notation(&s.text);
        let mut exp: Vec<(String, Vec<String>)> = Vec::with_capacity(parts.len());
        let mut doubts = Vec::with_capacity(parts.len());
        for x in &parts {
            let (e, doubt) = self.with_doubt(|| self.expand(p, x, s.interp));
            exp.push(e);
            doubts.push(doubt);
        }
        if let Some(last) = exp.last_mut() {
            if let Some(i) = last.0.find('@') {
                last.0.truncate(i);
            }
        }
        let raw = s.text.replace(ESCAPED_DOLLAR, "$");
        // `group:artifact[:version[:classifier]][@ext]`: at most four parts.
        let (g, a) = match (exp.first(), exp.get(1)) {
            (Some(g), Some(a)) if exp.len() <= 4 => (g, a),
            _ => {
                return Notation::Coord {
                    group: String::new(),
                    artifact: raw.clone(),
                    version: None,
                    raw: raw.clone(),
                    coord_reason: Some(format!("not group:artifact notation: {raw:?}")),
                    source: DepSource::Declared,
                    unsure: false,
                };
            }
        };
        let mut bad: Vec<String> = g.1.clone();
        bad.extend(a.1.iter().cloned());
        let coord_reason = (!bad.is_empty()).then(|| {
            format!(
                "group or artifact needs evaluation: {}",
                bad.iter()
                    .map(|b| format!("${{{b}}}"))
                    .collect::<Vec<_>>()
                    .join(", ")
            )
        });
        let version = exp.get(2).filter(|v| !v.0.is_empty()).map(|(v, vbad)| {
            if vbad.is_empty() {
                let (c, reason) = version_constraint(v);
                let doubt = doubts.get(2).cloned().flatten();
                Versioned {
                    raw: c.raw,
                    reason: reason.or(doubt.map(another_version)),
                }
            } else {
                Versioned {
                    raw: parts
                        .get(2)
                        .cloned()
                        .unwrap_or_default()
                        .replace(ESCAPED_DOLLAR, "$"),
                    reason: Some(format!(
                        "version needs evaluation: {}",
                        vbad.iter()
                            .map(|b| format!("${{{b}}}"))
                            .collect::<Vec<_>>()
                            .join(", ")
                    )),
                }
            }
        });
        Notation::Coord {
            group: g.0.clone(),
            artifact: a.0.clone(),
            version,
            raw,
            coord_reason,
            source: DepSource::Declared,
            unsure: doubts.iter().take(2).any(Option::is_some),
        }
    }

    /// Map notation `group: 'g', name: 'a', version: 'v'` (Groovy `:`,
    /// Kotlin `=`), spread over the call's arguments.
    fn map_notation(&self, p: &Project, args: &[Vec<Tok>]) -> Option<Notation> {
        let mut fields: HashMap<String, &[Tok]> = HashMap::new();
        for a in args {
            if let [k, sep, v @ ..] = a.as_slice() {
                if k.kind == Kind::Ident && (sep.is_p(':') || sep.is_p('=')) {
                    fields.insert(k.text.clone(), v);
                }
            }
        }
        // `implementation(dependencyNotation = "g:a:1")`.
        let Some(name) = fields.get("name") else {
            return Some(self.computed(args.first()?));
        };
        let get = |k: &str| {
            let v = fields.get(k)?;
            Some(self.with_doubt(|| self.resolve_val(p, &val_of(v))))
        };
        let (g, of_group) = get("group").unwrap_or((Ok(String::new()), None));
        let (a, of_name) = self.with_doubt(|| self.resolve_val(p, &val_of(name)));
        let raw = args
            .iter()
            .map(|a| text_of(a))
            .collect::<Vec<_>>()
            .join(", ");
        let coord_reason = match (&g, &a) {
            (Ok(_), Ok(_)) => None,
            (Err(e), _) | (_, Err(e)) => Some(format!("map notation needs evaluation: {e}")),
        };
        let version = get("version").map(|(v, doubt)| match v {
            Ok(s) => {
                let (c, reason) = version_constraint(&s);
                Versioned {
                    raw: c.raw,
                    reason: reason.or(doubt.map(another_version)),
                }
            }
            Err(e) => Versioned {
                raw: fields
                    .get("version")
                    .map(|t| text_of(t))
                    .unwrap_or_default(),
                reason: Some(e),
            },
        });
        Some(Notation::Coord {
            group: g.clone().unwrap_or_default(),
            artifact: a.clone().unwrap_or_else(|_| text_of(name)),
            version,
            raw,
            coord_reason,
            source: DepSource::Declared,
            unsure: of_group.or(of_name).is_some(),
        })
    }

    /// Effective group / version for `p`, with the reason a value could
    /// not be found when a computed one was in the way.
    /// Each says also when it can be another one.
    /// `named`: with what a publication of its script says of itself.
    fn coordinate_of(&self, p: &Project, named: bool) -> Coord {
        let mut notes = Vec::new();
        let facts = self
            .scripts
            .get(p.script)
            .map(|s| &s.facts)
            .filter(|_| named);
        let group = self.has(p, Part::Group);
        let mut usual = group.sure && !group.given;
        let given = group.given && !(group.code || group.likely);
        let rule = || {
            let own = self.set_values(p, Part::Group);
            own.into_iter().find_map(|v| self.name_rule_group(p, v))
        };
        let (mut group, mut unsure) = match group.sure {
            true => (group.value, false),
            false => match rule() {
                Some(g) => (Some(g), false),
                None => {
                    // One that a variable leaves open is a name with a doubt.
                    if group.given && group.by.is_none() {
                        notes.push(format!("group of {}: it needs evaluation", p.path));
                    }
                    (group.value, true)
                }
            },
        };
        // What the publication says comes first.
        if let Some((v, _)) = facts.and_then(|f| f.pub_group.as_ref()) {
            usual = false;
            match self.with_doubt(|| self.read(p, v)) {
                (Some(g), doubt) if !g.is_empty() => (group, unsure) = (Some(g), doubt.is_some()),
                _ => match self.name_rule_group(p, v) {
                    Some(g) => (group, unsure) = (Some(g), false),
                    None => {
                        notes.push(format!("group of {}: it needs evaluation", p.path));
                        unsure = true;
                    }
                },
            }
        }
        let mut has = self.has(p, Part::Version);
        if let Some((v, _)) = facts.and_then(|f| f.pub_version.as_ref()) {
            let (value, by) = self.with_doubt(|| self.read(p, v));
            has = coords::Has {
                sure: value.is_some() && by.is_none(),
                value,
                given: true,
                by,
                ..coords::Has::default()
            };
        }
        let mut version = has.value;
        if !has.sure && has.given {
            match has.by.filter(|_| version.is_some()) {
                Some(by) => {
                    notes.push(format!(
                        "version of {}: {by} can have another value",
                        p.path
                    ));
                }
                None => {
                    version = None;
                    notes.push(format!("version of {}: needs evaluation", p.path));
                }
            }
        }
        let some = group.is_some();
        Coord {
            settled: !(unsure && given),
            guess: unsure && some,
            usual,
            group,
            version: version.filter(|v| !v.is_empty()),
            notes,
            unsure: unsure && some,
        }
    }

    /// The group that Gradle gives a project which nothing gives one: the name of
    /// the root project and the path of the project above. `None`: not known.
    fn default_group(&self, p: &Project) -> Option<String> {
        let root = self.root_project(&p.root)?;
        let read = self.opaque.as_ref().is_some_and(|o| !o.contains(&p.root));
        let plain = self.renamed.get(&p.root).is_none_or(HashMap::is_empty);
        let known = read && plain && root.named && root.path == ":" && p.names_read;
        if !known || p.placed != Placed::Known || self.noted.contains(&p.script) || p.path == ":" {
            return None;
        }
        let above = p.path.rsplit_once(':').map(|(up, _)| up)?;
        Some(format!("{}{}", root.name, above.replace(':', ".")))
    }

    /// A computed group that names exactly one build-logic name rule
    /// (`group = artifactGroup`, `x.getOrElse(artifactGroup)`): the rule
    /// applied to the project name.
    fn name_rule_group(&self, p: &Project, v: &Val) -> Option<String> {
        let text = match v {
            Val::Ref(r) | Val::Computed(r) => r.as_str(),
            Val::Lit { .. } => return None,
        };
        let mut hits: Vec<&NameRule> = idents_of(text)
            .filter_map(|id| self.name_rules.get(id))
            .collect();
        hits.dedup();
        match hits.as_slice() {
            [r] => r.apply(&p.name).filter(|g| !g.is_empty()),
            _ => None,
        }
    }

    /// Plugin ids a script applies, with `alias(libs.plugins.x)` resolved
    /// through the catalog that serves `p`.
    fn own_plugin_ids(&self, p: &Project, script: usize) -> Vec<String> {
        let mut ids = self.plugin_ids(p, script);
        if let Some(f) = self.scripts.get(script).map(|s| &s.facts) {
            let own = |id: &String| {
                let away = f.applied_away.get(id);
                away.is_none_or(|&n| f.applied.iter().filter(|a| *a == id).count() > n)
            };
            if !f.applied_away.is_empty() {
                ids.retain(own);
            }
        }
        ids
    }

    /// What the scripts of the build of `p` do to publish other projects than
    /// their own: the project whose script it is, the script, the projects,
    /// and the plugin, when it is not a block.
    fn for_others_of<'g>(
        &'g self,
        p: &'g Project,
    ) -> impl Iterator<Item = (&'g Project, usize, &'g Spread, Option<&'g String>)> {
        let all = self.scripts_for(p).into_iter();
        all.filter_map(|(at, s, _)| {
            crate::work::step(1);
            Some((at, s, &self.scripts.get(s)?.facts))
        })
        .flat_map(move |(at, s, f)| {
            let blocks = f.all_publishing.iter().map(|(sp, c)| (sp, None, c));
            let plugins = f.all_applied_filters.iter();
            let plugins = plugins.map(|(id, sp, c)| (sp, Some(id), c));
            let all = blocks.chain(plugins);
            // One whose condition does not hold for it does nothing to it.
            let all = all.filter(move |(sp, _, conds)| {
                let of = cond::Asked {
                    row: Some(p),
                    runs: at,
                    turn: None,
                };
                let to = std::slice::from_ref(*sp);
                conds.is_empty() || self.holds(s, conds, to, of) != Some(false)
            });
            all.map(move |(sp, id, _)| (at, s, sp, id))
        })
    }

    /// See [`Gradle::publishers`].
    fn index_publishers(&mut self) {
        let mut out: HashMap<String, reaches::Givers> = HashMap::new();
        for (q, p) in self.projects.iter().enumerate() {
            let own = p.conventions.iter().copied().chain([p.script]);
            for s in own.filter(|s| self.far.contains(s)) {
                crate::work::step(1);
                let to = out.entry(p.root.clone()).or_default();
                self.add_giver(to, (q, p), s);
            }
        }
        self.publishers = out;
    }

    fn plugin_ids(&self, p: &Project, script: usize) -> Vec<String> {
        let Some(sc) = self.scripts.get(script) else {
            return Vec::new();
        };
        let mut ids = sc.facts.applied.clone();
        for u in &sc.facts.plugins {
            let Some(chain) = &u.alias else { continue };
            if let (Some(cat), Some("plugins")) = (chain.first(), chain.get(1).map(String::as_str))
            {
                if let Some(pl) = self.catalog(p, cat).and_then(|c| {
                    c.plugins
                        .get(&alias_key(&chain.get(2..).unwrap_or(&[]).join(".")))
                }) {
                    ids.push(pl.id.clone());
                }
            }
        }
        ids
    }

    /// Whether `p` visibly publishes, from the publishing paths that reach
    /// it: a publishing plugin or block in its script, an applied convention
    /// or script plugin, or the root's `allprojects` / `subprojects` /
    /// `configure(...)`. A path through an `if` / `else` / `when` branch is
    /// conditional; a `configure(subprojects.filter { ... })` path that
    /// visibly rules the project out does not reach it.
    fn publishing_signal(&self, p: &Project) -> PubSignal {
        let mut paths: Vec<Option<String>> = Vec::new();
        // Those that a filter may leave the project out of.
        let mut open: Vec<Option<String>> = Vec::new();
        let mut filtered: Vec<String> = Vec::new();
        let mut app = false;
        // A path that is not only there since its script stands for others.
        let mut own = false;
        let mut scripts: Vec<(usize, Option<String>)> = Vec::new();
        for (from, s, sure) in self.scripts_for(p) {
            if runs::is_same(from, p) && !p.conventions.contains(&s) {
                let cond = (!sure && s != p.script).then(|| "a condition".to_string());
                scripts.push((s, cond));
            }
        }
        if scripts.len() > unread::MAX_CONVENTIONS {
            paths.push(None);
        }
        let mut reached = scripts.clone();
        for (s, cond) in &scripts {
            reached.extend(self.conventions_cond(*s, cond.clone()));
        }
        for (s, cond) in &reached {
            let direct = self.direct_publishing(p, *s, cond);
            own |= !direct.is_empty();
            paths.extend(direct);
            app |= self
                .own_plugin_ids(p, *s)
                .iter()
                .any(|i| APP_PLUGINS.contains(&i.as_str()));
        }
        for (at, s, sp, id) in self.for_others_of(p) {
            crate::work::step(usize::from(id.is_none()));
            let Some(rf) = self.scripts.get(s).map(|s| &s.facts) else {
                continue;
            };
            // The script stands for the projects that have none.
            let stays = || {
                at.script == p.script
                    && s == p.script
                    && !self.projects.iter().any(|r| {
                        let other = r.root == p.root && r.script != p.script;
                        other && self.excluded(at, r, sp).is_none()
                    })
            };
            let why = self.excluded(at, p, sp).filter(|_| !stays());
            if let Some(why) = why {
                // One block for another project says nothing of this one.
                if sp.only().is_none() {
                    filtered.push(why);
                }
                continue;
            }
            own |= self.excluded(at, p, sp).is_none();
            let paths = match self.may_exclude(at, p, sp) {
                true => &mut open,
                false => &mut paths,
            };
            let Some(id) = id else {
                paths.push(None);
                continue;
            };
            let cond = rf
                .cond_applied
                .iter()
                .find(|(c, _)| c == id)
                .map(|(_, c)| c.clone());
            if PUBLISH_PLUGINS.contains(&id.as_str()) {
                paths.push(cond.clone());
            }
            if let Some(c) = self.convention_of(s, id) {
                let mut via = vec![(c, cond.clone())];
                via.extend(self.conventions_cond(c, cond.clone()));
                for (s, cond) in &via {
                    paths.extend(self.direct_publishing(p, *s, cond));
                }
            }
        }
        let by_filter = !paths.iter().any(Option::is_none);
        paths.extend(open);
        if paths.iter().any(Option::is_none) {
            return PubSignal {
                publish: true,
                stands: !own,
                app,
                reason: None,
                by_filter,
            };
        }
        if paths.is_empty() {
            filtered.sort();
            filtered.dedup();
            return PubSignal {
                publish: false,
                stands: false,
                app,
                reason: filtered.first().cloned(),
                by_filter: false,
            };
        }
        // Only conditional paths: settle the condition statically, or not at
        // all.
        let mut conds: Vec<String> = paths.into_iter().flatten().collect();
        conds.sort();
        conds.dedup();
        let mut unknown = false;
        let mut falses = Vec::new();
        for c in &conds {
            match self.eval_cond(p, c) {
                Some((true, _)) => {
                    return PubSignal {
                        publish: true,
                        stands: !own,
                        app,
                        reason: None,
                        by_filter: false,
                    };
                }
                Some((false, why)) => falses.push(why),
                None => unknown = true,
            }
        }
        if !unknown {
            return PubSignal {
                publish: false,
                stands: false,
                app,
                reason: Some(falses.join("; ")),
                by_filter: false,
            };
        }
        if looks_unpublished(&p.name) {
            return PubSignal {
                publish: false,
                stands: false,
                app,
                reason: Some(format!(
                    "publishing is applied only under `if ({})`, which is not evaluated, \
                     and the project name {:?} names a test / docs / sample / benchmark project",
                    conds.join(" | "),
                    p.name
                )),
                by_filter: false,
            };
        }
        PubSignal {
            publish: true,
            stands: !own,
            app,
            reason: None,
            by_filter: false,
        }
    }

    /// The publishing paths that script `s` (reached under `cond`) adds: a
    /// publishing block or plugin of its own.
    fn direct_publishing(
        &self,
        p: &Project,
        s: usize,
        cond: &Option<String>,
    ) -> Vec<Option<String>> {
        let Some(sc) = self.scripts.get(s) else {
            return Vec::new();
        };
        let f = &sc.facts;
        let mut out = Vec::new();
        if f.publishing_block {
            out.push(if f.uncond_publishing_block {
                cond.clone()
            } else {
                cond.clone().or_else(|| f.cond_publishing.clone())
            });
        }
        for id in self.own_plugin_ids(p, s) {
            if PUBLISH_PLUGINS.contains(&id.as_str()) {
                out.push(cond.clone().or_else(|| own_cond(f, &id)));
            }
        }
        out
    }

    /// Convention plugins applied by `script`, transitively, with the first
    /// branch condition on the way (`None`: reached unconditionally; an
    /// unconditional route wins over a conditional one).
    fn conventions_cond(
        &self,
        script: usize,
        cond: Option<String>,
    ) -> Vec<(usize, Option<String>)> {
        let mut best: HashMap<usize, Option<String>> = HashMap::new();
        let mut order = Vec::new();
        let mut frontier = vec![(script, cond, 0usize)];
        let mut followed = 0usize;
        while let Some((s, c, d)) = frontier.pop() {
            if d > self.limits.max_indirection {
                continue;
            }
            let Some(sc) = self.scripts.get(s) else {
                continue;
            };
            for (next, id) in self.applied_scripts.get(s).into_iter().flatten() {
                crate::work::step(1);
                // The project has a note then: see `unread`.
                followed += 1;
                if followed > unread::MAX_FOLLOWED {
                    break;
                }
                let next = *next;
                let nc = c.clone().or_else(|| own_cond(&sc.facts, id));
                let improves = match best.get(&next) {
                    None => true,
                    Some(Some(_)) => nc.is_none(),
                    Some(None) => false,
                };
                if improves {
                    if !best.contains_key(&next) {
                        order.push(next);
                    }
                    best.insert(next, nc.clone());
                    frontier.push((next, nc, d + 1));
                }
            }
        }
        order
            .into_iter()
            .map(|s| (s, best.get(&s).cloned().flatten()))
            .collect()
    }

    /// Why `excl` rules project `p` out, if it does.
    /// `at`: the project whose script has the block.
    fn excluded(&self, at: &Project, p: &Project, sp: &Spread) -> Option<String> {
        if p.placed != Placed::Known {
            return None;
        }
        if sp.only().is_none() && (at.path == ":" || at.placed == Placed::Known) {
            let outside = sp.excl.iter().any(|e| matches!(e, Excl::Outside { .. }));
            let base = sp.base(at);
            let base = if outside { ":" } else { base.as_str() };
            if !is_in(&p.path, base, sp.with_self || outside) {
                return Some(format!("not one of the projects of {base:?}"));
            }
        }
        for e in &sp.excl {
            match e {
                Excl::Path(_) | Excl::Outside { .. } | Excl::Not(_) if !p.names_read => {}
                Excl::Unlike(path) if p.names_read && !can_be(path, &p.path) => {
                    return Some(format!("not `project({path:?})`"));
                }
                Excl::Not(path) if self.path_in(at, p, path) != p.path => {
                    return Some(format!("not `project({path:?})`"));
                }
                Excl::Path(path) if self.path_in(at, p, path) == p.path => {
                    return Some(format!(
                        "taken out by `- project({path:?})` of the publishing `configure(...)`"
                    ));
                }
                Excl::Outside { path, with_self } => {
                    let top = self.path_in(at, p, path);
                    if !is_in(&p.path, &top, *with_self) {
                        return Some(format!(
                            "not below `project({path:?})`, whose projects the publishing block is for"
                        ));
                    }
                }
                // The others go by its name.
                _ if !p.named => {}
                Excl::Name(n) if *n == p.name => {
                    return Some(
                        "excluded by name from the publishing `configure(subprojects.filter { ... })`"
                            .to_string(),
                    );
                }
                Excl::NameRef(r) if self.consts.get(r) == Some(&p.name) => {
                    return Some(format!(
                        "excluded from the publishing `configure(subprojects.filter {{ ... }})` by `{r}`"
                    ));
                }
                Excl::Set(set) => {
                    let hit = self
                        .name_sets
                        .get(set)
                        .is_some_and(|names| names.contains(&p.name));
                    if hit {
                        return Some(format!(
                            "listed in the build-logic name set `{set}`, which the publishing \
                             `configure(subprojects.filter {{ ... }})` rules out"
                        ));
                    }
                }
                _ => {}
            }
        }
        None
    }

    /// Whether a block for the projects `sp`, which do not [exclude](Self::excluded)
    /// `p`, may leave it out all the same.
    fn may_exclude(&self, at: &Project, p: &Project, sp: &Spread) -> bool {
        let known = |e: &Excl| match e {
            Excl::Path(_) | Excl::Outside { .. } | Excl::Not(_) => p.names_read,
            Excl::Unlike(_) => false,
            Excl::Name(_) => p.named,
            Excl::NameRef(r) => p.named && self.consts.contains_key(r),
            Excl::Set(s) => {
                p.named && self.name_sets.contains_key(s) && !self.open_sets.contains(s)
            }
        };
        let all = p.placed == Placed::Known && sp.excl.iter().all(known);
        let from = at.path == ":" || at.placed == Placed::Known && p.placed == Placed::Known;
        sp.open || !(sp.excl.is_empty() || all) || !(from || sp.of_root)
    }

    /// [`Self::path_before`] of the path that `path` is in the script of `at`.
    fn path_in(&self, at: &Project, p: &Project, path: &str) -> String {
        let path = absolute(at, path);
        self.path_before(p, &path).to_string()
    }

    /// The path that the settings include the project `path` by, of the build
    /// of `p`: one with another name has that in its path, and those below it
    /// keep theirs.
    fn path_before<'s>(&'s self, p: &Project, path: &'s str) -> &'s str {
        if self.renamed.is_empty() {
            return path;
        }
        let of = self.renamed.get(&p.root).and_then(|all| all.get(path));
        of.map_or(path, String::as_str)
    }

    /// Settle a branch condition for `p`: `project.isX` / `isX` / `X` where
    /// the settings include helper has a Boolean parameter `x` (JUnit's
    /// `includeProject(name, mavenized = true)` behind `project.isMavenized`).
    /// `None` when the condition is anything else.
    fn eval_cond(&self, p: &Project, cond: &str) -> Option<(bool, String)> {
        let c = cond.trim();
        let c = c
            .strip_prefix("project.")
            .or_else(|| c.strip_prefix("this."))
            .unwrap_or(c);
        if c.is_empty() || !c.chars().all(|ch| ch.is_ascii_alphanumeric() || ch == '_') {
            return None;
        }
        let stem = c
            .strip_prefix("is")
            .filter(|r| r.starts_with(|ch: char| ch.is_ascii_uppercase()))
            .unwrap_or(c);
        let mut chars = stem.chars();
        let param: String = chars
            .next()
            .map(|f| f.to_ascii_lowercase())
            .into_iter()
            .chain(chars)
            .collect();
        let settings = self
            .settings
            .get(&p.root)
            .and_then(|&s| self.scripts.get(s))?;
        let (path, flags, line) = settings
            .facts
            .helper_calls
            .iter()
            .find(|(path, _, _)| *path == p.path)?;
        let &(_, v) = flags.iter().find(|(n, _)| *n == param)?;
        let cite = format!("{}#L{line}", settings.file.path);
        Some((
            v,
            format!(
                "publishing is applied only under `if ({cond})`, and the settings include of {path} \
                 leaves `{param}` {v} ({cite})"
            ),
        ))
    }

    /// The artifactId of `p`, whether it is exact, and the line that
    /// declares it: the `POM_ARTIFACT_ID` property, the publication's
    /// `artifactId` / `archivesName` in the project's script, or else the
    /// settings line that names the project (`include(":x")`,
    /// `project(":x").name = ...`, `rootProject.name = ...`). Last, whether
    /// the script gives one that is not known, so that this one is a guess.
    fn artifact_of(&self, p: &Project) -> (String, bool, Option<Provenance>, bool) {
        if let Some(a) = self.prop(p, &["POM_ARTIFACT_ID"], true) {
            let at_line = self
                .prop_lines
                .get(&p.dir)
                .and_then(|(f, m)| m.get("POM_ARTIFACT_ID").map(|&l| at(f, l)));
            return (a, false, at_line, false);
        }
        let sc = self.scripts.get(p.script);
        let facts = sc.map(|s| &s.facts);
        let mut computed = false;
        for v in [
            facts.and_then(|f| f.pub_artifact.as_ref()),
            facts.and_then(|f| f.archives_name.as_ref()),
        ]
        .into_iter()
        .flatten()
        {
            match self.with_doubt(|| self.resolve_val(p, &v.0)) {
                (Ok(s), doubt) if !s.is_empty() => {
                    return (
                        s,
                        facts.is_some_and(|f| f.pub_exact) && doubt.is_none(),
                        sc.map(|sc| at(sc.file, v.1)),
                        computed || doubt.is_some(),
                    );
                }
                (Ok(_), _) => {}
                (Err(_), _) => computed = true,
            }
        }
        let computed = computed || p.placed != Placed::Known || !p.names_read;
        (p.name.clone(), false, self.name_provenance(p), computed)
    }

    /// The settings line that gives `p` its name, following the same order
    /// as project discovery: a `project(path).name = ...` rename, the root
    /// project's literal `rootProject.name`, then the `include` of its path.
    /// `None` for a project no settings file names (a build file found with
    /// no settings, or an include that needs evaluation).
    fn name_provenance(&self, p: &Project) -> Option<Provenance> {
        let sc = self
            .settings
            .get(&p.root)
            .and_then(|&i| self.scripts.get(i))?;
        let f = &sc.facts;
        if let Some((_, _, l)) = f.renames.iter().find(|(path, ..)| *path == p.path) {
            return Some(at(sc.file, *l));
        }
        if p.path == ":" {
            return match (&f.root_name, f.root_name_line) {
                (Some(Val::Lit { .. }), Some(l)) => Some(at(sc.file, l)),
                _ => None,
            };
        }
        if let Some((_, l)) = f.includes.iter().find(|(path, _)| *path == p.path) {
            return Some(at(sc.file, *l));
        }
        // The fallbacks below match on a name or directory, not a project
        // path. A bare leaf name names this project only when no other
        // project of the same build shares it (`html/core` and
        // `html/eap/core` are both `core`); the directory relative to the
        // settings file is specific to it.
        let rel = p
            .dir
            .strip_prefix(p.root.as_str())
            .unwrap_or(&p.dir)
            .trim_start_matches('/');
        let rel = (!rel.is_empty()).then_some(rel);
        let leaf_unique = !self
            .projects
            .iter()
            .any(|o| o.root == p.root && o.dir != p.dir && o.name == p.name);
        // An include helper (`module("integration/x")`, `includeProject("x")`):
        // its first argument is the project path, or a directory whose last
        // segment is the project name.
        let calls: Vec<u32> = f
            .helper_calls
            .iter()
            .filter(|(path, _, _)| {
                *path == p.path
                    || path.replace('/', ":") == p.path
                    || rel.is_some_and(|r| path.trim_start_matches(':') == r)
                    || (leaf_unique && path.rsplit([':', '/']).next() == Some(p.name.as_str()))
            })
            .map(|(_, _, l)| *l)
            .collect();
        if let [l] = calls.as_slice() {
            return Some(at(sc.file, *l));
        }
        // A custom settings DSL (`+"ktor-server-core"`, `module(":x", "dir")`):
        // the one line that holds the project's name (leaf unique), or else
        // its directory, as a whole string literal.
        let unique_line = |lit: &str| {
            let quoted = [format!("\"{lit}\""), format!("'{lit}'")];
            let mut hits = sc
                .text
                .lines()
                .enumerate()
                .filter(|(_, l)| quoted.iter().any(|q| l.contains(q.as_str())));
            match (hits.next(), hits.next()) {
                (Some((i, _)), None) => u32::try_from(i + 1).ok().map(|l| at(sc.file, l)),
                _ => None,
            }
        };
        let by_name = leaf_unique.then(|| unique_line(&p.name)).flatten();
        by_name.or_else(|| rel.and_then(unique_line))
    }
}

/// A non-empty Maven groupId / artifactId made only of the characters
/// Maven accepts there (`[A-Za-z0-9_.-]`): a task group such as
/// `"Coverage reports"` or an empty root-project name never is one.
fn maven_id_part(s: &str) -> bool {
    !s.is_empty()
        && s.chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | '-'))
}

pub(super) fn ident_chain(toks: &[Tok]) -> Vec<String> {
    let mut out = Vec::new();
    let mut expect_ident = true;
    for t in toks {
        if expect_ident && t.kind == Kind::Ident {
            out.push(t.text.clone());
            expect_ident = false;
        } else if !expect_ident && t.is_p('.') {
            expect_ident = true;
        } else {
            break;
        }
    }
    out
}

/// Lowercase with `-`, `_` and `.` removed (project-accessor matching).
pub(super) fn loose(s: &str) -> String {
    s.chars()
        .filter(|c| !matches!(c, '-' | '_' | '.'))
        .flat_map(char::to_lowercase)
        .collect()
}

/// Split a string notation on `:` outside `${...}` templates.
pub(super) fn split_notation(s: &str) -> Vec<String> {
    let mut parts = vec![String::new()];
    let mut depth = 0usize;
    let mut prev = ' ';
    for c in s.chars() {
        if c == '{' && prev == '$' {
            depth += 1;
        } else if c == '}' && depth > 0 {
            depth -= 1;
        }
        if c == ':' && depth == 0 {
            parts.push(String::new());
        } else if let Some(last) = parts.last_mut() {
            last.push(c);
        }
        prev = c;
        if parts.len() > 8 {
            break;
        }
    }
    parts
}

fn unknown_alias(raw: &str) -> Notation {
    Notation::Coord {
        group: String::new(),
        artifact: raw.to_string(),
        version: None,
        raw: raw.to_string(),
        coord_reason: Some(format!("unknown catalog alias {raw}")),
        source: DepSource::VersionCatalog,
        unsure: false,
    }
}

fn plugin_coord(id: &str, version: Option<Versioned>, raw: &str, source: DepSource) -> Notation {
    Notation::Coord {
        group: id.to_string(),
        artifact: format!("{id}.gradle.plugin"),
        version,
        raw: raw.to_string(),
        coord_reason: None,
        source,
        unsure: false,
    }
}

/// Configurations of code-quality, coverage, documentation and API-check
/// plugins: the tool's own classpath, never part of the artifact
/// (lowercased).
const TOOL_CONFIGS: &[&str] = &[
    "checkstyle",
    "pmd",
    "pmdaux",
    "spotbugs",
    "spotbugsplugins",
    "spotbugsslf4j",
    "codenarc",
    "jacocoagent",
    "jacocoant",
    "detekt",
    "detektplugins",
    "ktlint",
    "ktlintruleset",
    "ktlintreporter",
    "errorprone",
    "errorprone_javac",
    "errorpronejavac",
    "lintchecks",
    "lintpublish",
    "signature",
    "forbiddenapis",
    "pitest",
    "japicmp",
    "revapi",
    "kover",
    "asciidoctor",
    "asciidoctorext",
    "asciidoctorgems",
    "antora",
    "javadocclasspath",
    "protoc",
];

/// Map a Gradle configuration name to a scope. Every known configuration is
/// mapped explicitly: the core and plugin configurations, plus the source-set
/// grammar `<sourceSet>{Implementation, Api, CompileOnly, CompileOnlyApi,
/// RuntimeOnly, AnnotationProcessor}` (`commonMainApi`,
/// `jvmMainImplementation`, `debugImplementation`, feature variants).
/// Anything else is a configuration defined in build code (`osgiVerification`,
/// a helper function called inside `dependencies {}`) and maps to
/// [`Scope::Other`], never to compile.
pub(crate) fn config_scope(config: &str, buildscript: bool, test_set: bool) -> Scope {
    let c = config.to_lowercase();
    if buildscript || c == "classpath" {
        return Scope::Build;
    }
    if TOOL_CONFIGS.contains(&c.as_str()) || (c.starts_with("dokka") && c.ends_with("plugin")) {
        return Scope::BuildPlugin;
    }
    if matches!(c.as_str(), "developmentonly" | "testanddevelopmentonly")
        || c.starts_with("jmh")
        || c.contains("benchmark")
    {
        return Scope::Dev;
    }
    if c.contains("test") || test_set {
        return Scope::Test;
    }
    if c.contains("annotationprocessor")
        || c.starts_with("kapt")
        || c.starts_with("ksp")
        || c == "corelibrarydesugaring"
        || c.contains("compilerpluginclasspath")
        || (c.starts_with("kotlin") && c.ends_with("classpath"))
    {
        return Scope::Build;
    }
    // Source-set suffixes keep their camel-case hump, so a custom `openapi`
    // configuration is not read as `<open>Api`.
    let suffix = |s: &str| c == s.to_lowercase() || config.ends_with(s);
    if suffix("CompileOnly") || suffix("CompileOnlyApi") || c.starts_with("provided") {
        return Scope::Provided;
    }
    if suffix("RuntimeOnly") || suffix("RuntimeClasspath") || c == "runtime" || c == "shadow" {
        return Scope::Runtime;
    }
    if suffix("Implementation")
        || suffix("Api")
        || suffix("CompileClasspath")
        || c == "compile"
        // Conventional names for dependencies bundled into the artifact.
        || matches!(c.as_str(), "embedded" | "shadowed" | "shaded" | "bundled")
    {
        return Scope::Compile;
    }
    if c == "optional" {
        return Scope::Optional;
    }
    Scope::Other
}

/// The scope of a `gradle.lockfile` line: the most impact-relevant scope
/// among the configurations it lists (`compileClasspath,testRuntimeClasspath`
/// is compile). An empty list keeps the historical compile default.
pub(crate) fn lock_scope(confs: &str, buildscript: bool) -> Scope {
    if buildscript {
        return Scope::Build;
    }
    confs
        .split(',')
        .map(str::trim)
        .filter(|c| !c.is_empty())
        .map(|c| config_scope(c, false, false))
        .min_by_key(|&s| crate::query::scope_rank(crate::store::kebab(&s).as_str()))
        .unwrap_or(Scope::Compile)
}

// ---------------------------------------------------------------- extract

/// What is known of the scripts, the projects and the values of `files`, with
/// the lockfiles among these.
/// The scripts of projects, with the name that each project has and whether that
/// is certain.
pub(crate) type ProjectNames<'n> = HashMap<&'n str, (&'n str, bool)>;

fn load<'a>(
    files: &[(&'a SourceFile, &'a str)],
    input: &ParseInput<'a>,
    named: &ProjectNames<'_>,
    out: &mut Out<'_>,
) -> (Gradle<'a>, Vec<(&'a SourceFile, &'a str)>) {
    let limits = input.limits;
    let mut g = Gradle {
        limits,
        scripts: Vec::new(),
        settings: BTreeMap::new(),
        conventions: plugins::Conventions::default(),
        applied_scripts: Vec::new(),
        applied_by: HashSet::new(),
        script_plugins: HashMap::new(),
        props: HashMap::new(),
        prop_lines: HashMap::new(),
        catalogs: Vec::new(),
        catalog_at: HashMap::new(),
        catalog_changes: HashMap::new(),
        projects: Vec::new(),
        included: Vec::new(),
        name_rules: HashMap::new(),
        publishers: HashMap::new(),
        reaches: Vec::new(),
        appliers: std::cell::RefCell::default(),
        bare_applied: std::cell::RefCell::default(),
        renamed: HashMap::new(),
        name_sets: HashMap::new(),
        open_sets: HashSet::new(),
        consts: HashMap::new(),
        top_consts: HashMap::new(),
        budget: std::cell::Cell::new(EXPANSION_BUDGET),
        cap_hit: std::cell::Cell::new(false),
        unsure: std::cell::RefCell::new(None),
        from: std::cell::RefCell::default(),
        has: std::cell::RefCell::default(),
        far: HashSet::new(),
        says: HashSet::new(),
        asks: HashSet::new(),
        declares: HashSet::new(),
        itself: HashMap::new(),
        marks: HashSet::new(),
        leaks: HashSet::new(),
        bares: std::cell::RefCell::default(),
        more_bare: std::cell::RefCell::default(),
        runs: std::cell::RefCell::default(),
        opaque: None,
        code_publishes: HashSet::new(),
        hands_group: HashSet::new(),
        hands_version: HashSet::new(),
        code_sets: HashSet::new(),
        settings_set: HashSet::new(),
        renames: HashMap::new(),
        turn_at: HashMap::new(),
        turning: HashSet::new(),
        events: std::cell::RefCell::default(),
        nested: std::cell::RefCell::default(),
        own_uses: Vec::new(),
        convention_uses: std::cell::RefCell::default(),
        many_uses: HashSet::new(),
        plugins_name: false,
        any_of: std::cell::RefCell::default(),
        plugin_uses: std::cell::RefCell::default(),
        asked_plugins: std::cell::Cell::new(0),
        applied_at: std::cell::RefCell::default(),
        deep: std::cell::Cell::new(0),
        reads: std::cell::Cell::new(coords::MAX_READS),
        looks: std::cell::Cell::new(MAX_LOOKS),
        places: given::Places::default(),
        noted: HashSet::new(),
        misses: HashSet::new(),
        moved_to: HashMap::new(),
        root_of: HashMap::new(),
        by_path: HashMap::new(),
        by_name: HashMap::new(),
        by_accessor: HashMap::new(),
        by_leaf: HashMap::new(),
    };
    let mut build_scripts = Vec::new();
    let mut lockfiles = Vec::new();
    let mut found = unread::Files::default();
    let mut name_sets: HashMap<String, Vec<Tok>> = HashMap::new();
    let mut catalog_files: HashMap<&str, usize> = HashMap::new();
    let mut catalog_names: Vec<(&str, String, String)> = Vec::new();
    let mut catalog_changes: Vec<(&str, gradle_reach::CatalogChanges)> = Vec::new();
    for (f, text) in files {
        let b = basename(&f.path);
        if b == "gradle.properties" {
            g.props
                .insert(dirname(&f.path).to_string(), parse_properties(text));
            g.prop_lines
                .insert(dirname(&f.path).to_string(), (*f, property_lines(text)));
            continue;
        }
        if b.ends_with(".versions.toml") {
            if let Some(c) = parse_catalog(f, text, input, out) {
                let i = g.catalogs.len();
                let at = g.catalog_at.entry(c.root.clone()).or_default();
                at.entry(c.name.clone()).or_insert(i);
                catalog_files.insert(f.path.as_str(), i);
                g.catalogs.push(c);
            }
            continue;
        }
        if b.ends_with(".lockfile") {
            lockfiles.push((*f, *text));
            continue;
        }
        if is_build_logic_source(&f.path) {
            let kotlin = b.ends_with(".kt");
            let max = limits.max_nesting;
            found.logic.push(unread::LogicSource {
                dir: f.path.split("/src/main/").next().unwrap_or("").to_string(),
                of: gradle_reach::of_source(text, kotlin, max),
            });
            if !kotlin {
                continue;
            }
        }
        if b.ends_with(".kt") {
            for (k, r) in scan_name_rules(text, limits.max_nesting) {
                g.name_rules.entry(k).or_insert(r);
            }
            let (sets, consts, top) = scan_name_sets(text, limits.max_nesting);
            for (k, v) in sets {
                name_sets.entry(k).or_insert(v);
            }
            for (k, v) in consts {
                g.consts.entry(k).or_insert(v);
            }
            // Two files giving one name different values: neither is used.
            for (k, v) in top {
                g.top_consts
                    .entry(k)
                    .and_modify(|old| {
                        if old.as_deref() != Some(v.as_str()) {
                            *old = None;
                        }
                    })
                    .or_insert(Some(v));
            }
            continue;
        }
        let kind =
            script_kind(&f.path).map(|kind| match (kind, named.contains_key(f.path.as_str())) {
                (ScriptKind::Convention | ScriptKind::ScriptPlugin, true) => ScriptKind::Build,
                (ScriptKind::Build, false) => ScriptKind::ScriptPlugin,
                (kind, _) => kind,
            });
        let kotlin = b.ends_with(".kts");
        let toks = lex(text, kotlin, limits.max_nesting);
        let m = matching(&toks);
        let (facts, reach) = read(&toks, &m, kotlin, kind, limits.max_nesting);
        found.reach.insert(f.path.as_str(), reach);
        let Some(kind) = kind else {
            let changes = gradle_reach::catalog_changes(&toks, &m, kotlin);
            catalog_changes.push((f.path.as_str(), changes));
            found.settings_plugins.push((f.path.as_str(), facts));
            continue;
        };
        let ids = gradle_reach::registered(&toks, &m);
        let dir = dirname(&f.path);
        if kind == ScriptKind::Settings {
            let named = gradle_reach::catalogs(&toks, &m);
            catalog_names.extend(named.into_iter().map(|(name, path)| (dir, name, path)));
        }
        // A script that settings apply has them in the same way.
        if kind == ScriptKind::Settings
            || toks
                .iter()
                .any(|t| t.is_id("dependencyResolutionManagement"))
        {
            let changes = gradle_reach::catalog_changes(&toks, &m, kotlin);
            catalog_changes.push((f.path.as_str(), changes));
        }
        found
            .registered
            .extend(ids.into_iter().map(|(id, class)| (dir, id, class)));
        for (line, msg) in &facts.notes {
            out.diag(
                at(f, *line),
                Severity::Info,
                DiagCode::UnevaluatedExpression,
                msg.clone(),
            );
        }
        let idx = g.scripts.len();
        match kind {
            ScriptKind::Settings => {
                let dir = dirname(&f.path).to_string();
                for b in &facts.include_builds {
                    if let Some(p) = join(&dir, b) {
                        g.included.push(p);
                    }
                }
                for (name, line, calls) in &facts.helpers {
                    out.diag(
                        at(f, *line),
                        Severity::Info,
                        DiagCode::UnevaluatedExpression,
                        format!(
                            "{calls} include(s) go through helper {name}(...); projects come from build files instead"
                        ),
                    );
                }
                g.settings.insert(dir, idx);
            }
            ScriptKind::Convention => {
                let stem = b
                    .strip_suffix(".gradle.kts")
                    .or_else(|| b.strip_suffix(".gradle"))
                    .unwrap_or(b);
                g.conventions.add(stem.to_string(), &f.path, idx);
                // A script in a package has it in its id.
                if let Some(package) = &facts.package {
                    let id = format!("{package}.{stem}");
                    g.conventions.add(id, &f.path, idx);
                }
            }
            ScriptKind::ScriptPlugin => {
                g.script_plugins.insert(f.path.clone(), idx);
            }
            ScriptKind::Build => build_scripts.push(idx),
        }
        g.scripts.push(Script {
            file: f,
            text,
            facts,
        });
    }

    // `create("x") { from(files("a.versions.toml")) }` in settings.
    for (dir, name, path) in catalog_names {
        let file = join(dir, &path);
        if let Some(&i) = file.as_deref().and_then(|p| catalog_files.get(p)) {
            let at = g.catalog_at.entry(dir.to_string()).or_default();
            at.insert(name, i);
        }
    }
    let of_settings = g.settings.iter().filter_map(|(root, &s)| {
        let f = &g.scripts.get(s)?.facts;
        Some((Some(root.clone()), &f.code_sets))
    });
    let plugins = found.settings_plugins.iter();
    let plugins = plugins.map(|(path, f)| (g.serves(path), &f.code_sets));
    let all = of_settings.chain(plugins);
    let all = all.flat_map(|(of, parts)| parts.iter().map(move |part| (of.clone(), *part)));
    g.settings_set = all.collect();
    for l in &found.logic {
        let of = g.serves(&format!("{}/src", l.dir));
        if l.of.publishes {
            g.code_publishes.insert(of.clone());
        }
        for part in &l.of.sets {
            g.code_sets.insert((of.clone(), *part));
        }
        if l.of.hands_version {
            g.hands_version.insert(of.clone());
        }
        if l.of.hands_group {
            g.hands_group.insert(of);
        }
    }
    for l in found.logic.iter().filter(|l| l.of.catalogs) {
        let all = gradle_reach::CatalogChanges::any();
        let of = g.serves(&format!("{}/src", l.dir));
        g.catalog_changes.entry(of).or_default().extend(all);
    }
    for (path, changes) in catalog_changes.into_iter().filter(|c| !c.1.is_empty()) {
        let of = g.serves(path);
        g.catalog_changes.entry(of).or_default().extend(changes);
    }
    // The elements of a name set that are constants, by their value.
    for (set, elems) in name_sets {
        let value = |t: &Tok| plain_str(t).or_else(|| g.consts.get(&t.text).cloned());
        let names: HashSet<String> = elems.iter().filter_map(value).collect();
        if elems.iter().any(|t| value(t).is_none()) {
            g.open_sets.insert(set.clone());
        }
        g.name_sets.insert(set, names);
    }

    // Projects.
    g.moved_elsewhere(&found);
    for (root, &s) in &g.settings {
        let Some(sc) = g.scripts.get(s) else {
            continue;
        };
        for (path, name, _) in &sc.facts.renames {
            crate::work::step(1);
            if let Some((up, _)) = path.rsplit_once(':') {
                let all = g.renamed.entry(root.clone()).or_default();
                all.entry(format!("{up}:{name}")).or_insert(path.clone());
            }
        }
        let Some(line) = sc.facts.layout.renames else {
            continue;
        };
        // 0: another script does it.
        out.diag(
            sc.file.at((line > 0).then_some(line)),
            Severity::Info,
            DiagCode::UnevaluatedExpression,
            "the settings may give projects other names; no name is certain".into(),
        );
    }
    let layouts = g.layouts();
    let mut moved_to = HashMap::new();
    for &s in &build_scripts {
        let Some(sc) = g.scripts.get(s) else {
            continue;
        };
        let dir = dirname(&sc.file.path).to_string();
        let layout::Place {
            root,
            path: placed_at,
            placed,
            others,
        } = g.place(&layouts, &dir);
        let settings = g.settings_facts(&root);
        let rel = if root.is_empty() {
            dir.clone()
        } else {
            dir.strip_prefix(&root)
                .unwrap_or("")
                .trim_start_matches('/')
                .to_string()
        };
        let names_read = g.layout(&root).is_none_or(|l| l.renames.is_none());
        let known = placed_at.as_deref().filter(|_| placed == Placed::Known);
        // The last part of the path is the name.
        let leaf = known.and_then(|p| p.rsplit(':').next());
        let leaf = leaf.filter(|l| !l.is_empty() && !l.contains('/'));
        let leaf = leaf.map(str::to_string);
        // A guess, when it is not known.
        let path = placed_at
            .or_else(|| {
                settings?.project_dirs.iter().find_map(|(p, d)| {
                    (join(&root, d).as_deref() == Some(dir.as_str())).then(|| p.clone())
                })
            })
            .unwrap_or_else(|| {
                if rel.is_empty() {
                    ":".to_string()
                } else {
                    format!(":{}", rel.replace('/', ":"))
                }
            });
        let name = settings
            .and_then(|st| {
                st.renames
                    .iter()
                    .find_map(|(p, n, _)| (*p == path).then(|| n.clone()))
            })
            .or_else(|| {
                (path == ":")
                    .then(|| {
                        settings.and_then(|st| match &st.root_name {
                            Some(Val::Lit { text, .. }) => Some(text.clone()),
                            _ => None,
                        })
                    })
                    .flatten()
            })
            .or(leaf);
        // The rows know more ways in which settings name a project.
        let of_rows = named.get(sc.file.path.as_str()).filter(|_| path != ":");
        let is_sure = name.is_some() && placed == Placed::Known && names_read;
        let of_rows = of_rows.filter(|(_, is_certain)| *is_certain || !is_sure);
        let name = of_rows.map(|(name, _)| name.to_string()).or(name);
        let name = name.unwrap_or_else(|| basename(&dir).to_string());
        // A root project without a name in its settings has that of the folder
        // of the checkout.
        let own_name = path != ":"
            || settings.is_some_and(
                |st| matches!(&st.root_name, Some(Val::Lit { text, .. }) if !text.contains('$')),
            );
        let mut role = classify_role(&sc.file.path);
        if role == ModuleRole::Primary
            && (g.included.iter().any(|inc| under(&dir, inc)) || basename(&root) == "buildSrc")
        {
            role = ModuleRole::BuildLogic;
        }
        g.projects.push(Project {
            script: s,
            dir,
            root,
            path,
            name,
            role,
            module: None,
            named: placed == Placed::Known && names_read && own_name,
            names_read,
            placed,
            others,
            conventions: Vec::new(),
            maybe: HashSet::new(),
        });
    }

    for p in &g.projects {
        if g.build_root(&p.dir) != p.root {
            moved_to.insert(p.dir.clone(), p.root.clone());
        }
    }
    g.moved_to = moved_to;
    g.index_projects();
    let logic = found.logic.iter().map(|l| {
        let file = format!("{}/src", l.dir);
        (g.serves(&file), l.of.values.clone())
    });
    let plugins = found.settings_plugins.iter();
    let plugins = plugins.map(|(path, f)| (g.serves(path), f.values.clone()));
    let logic: Vec<_> = logic.chain(plugins).collect();
    g.index_values(&found.reach, logic.into_iter());
    g.link(&found, input.symlinks, input.gitlinks, out);
    g.index_turns();
    g.index_runs();
    g.index_publishers();
    g.note_applied(out);
    g.index_plugins();
    g.index_leaks();
    (g, lockfiles)
}

/// The judgement of the rows on the values in build scripts, for the build
/// facts, which are made from the same scripts.
pub(crate) struct Judge<'a> {
    g: Gradle<'a>,
    /// The project of each build script, by path.
    of: HashMap<&'a str, usize>,
    /// By script and first token: the declarations for another project, with
    /// its path (see [`RawGradleDep::others`]).
    others: HashMap<(usize, usize), Option<String>>,
    /// Those that the project of the script does not have, or may not have.
    away: HashSet<(usize, usize)>,
    /// Those of the project of the script that a condition decides on.
    open: HashSet<(usize, usize)>,
    /// The projects that have some of the script of another one.
    reached: HashSet<usize>,
}

/// What a name in a build script stands for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Judged {
    /// One value, whatever happens.
    Certain(String),
    /// It can have another one than is written.
    Doubtful,
    /// Nothing that was read gives it one.
    Unknown,
}

impl<'a> Judge<'a> {
    /// `named`: the scripts of projects.
    pub(crate) fn new(
        files: &'a [SourceFile],
        input: &ParseInput<'a>,
        named: &ProjectNames<'_>,
    ) -> Self {
        let texts: Vec<(&SourceFile, &str)> = files
            .iter()
            .filter_map(|f| Some((f, std::str::from_utf8(&f.bytes).ok()?)))
            .map(|(f, t)| (f, t.strip_prefix('\u{FEFF}').unwrap_or(t)))
            .collect();
        let (mut g, _) = load(&texts, input, named, &mut Out::new(input.limits));
        for (i, p) in g.projects.iter_mut().enumerate() {
            p.module = u32::try_from(i).ok().map(ModuleIdx);
        }
        let scripts = g.projects.iter().enumerate();
        let of = scripts
            .filter_map(|(i, p)| Some((g.scripts.get(p.script)?.file.path.as_str(), i)))
            .collect();
        let given = Reached::new(&g);
        let given = &given;
        let far = |i: &usize| {
            given.bare.contains_key(i) || given.of(&g, *i).any(|(_, _, _, at, _, _)| at != *i)
        };
        let reached = (0..g.projects.len()).filter(far).collect();
        let mut away = HashSet::new();
        let mut open = HashSet::new();
        for (i, p) in g.projects.iter().enumerate() {
            let deps = g.scripts.get(p.script).map_or(&[][..], |s| &s.facts.deps);
            for (n, d) in deps.iter().enumerate() {
                crate::work::step(1);
                if given.is_bare.contains(&(i, p.script, n)) {
                    away.insert((p.script, d.at));
                    continue;
                }
                let own = d.to.iter().any(|sp| match sp.only() {
                    Some(path) => given.one(&g, p, path) == Some(i),
                    None => g.excluded(p, p, sp).is_none() && !g.may_exclude(p, p, sp),
                });
                let own = own && !given.is_idle(i, p.script, n, d);
                let kept = matches!(given.kept(i, p.script, n, d), Kept::Sure);
                let runs = g.runs(p.script, d, asked(p, (p, true), d, own));
                if d.for_unknown || !(own || kept) || runs == Some(false) {
                    away.insert((p.script, d.at));
                } else if runs.is_none() {
                    open.insert((p.script, d.at));
                }
            }
        }
        let mut others = HashMap::new();
        for p in &g.projects {
            let deps = g.scripts.get(p.script).map_or(&[][..], |s| &s.facts.deps);
            for d in deps {
                crate::work::step(1);
                let path = match (&d.names, d.to.as_slice()) {
                    (Names::Script, _) | (Names::Its, []) => continue,
                    (Names::Of(path), _) => path.clone(),
                    (Names::Its, all) => {
                        let mut all_of = all.iter();
                        if all_of.any(|sp| sp.with_self && g.excluded(p, p, sp).is_none()) {
                            continue;
                        }
                        let one = Some(all).filter(|a| a.len() == 1);
                        one.and_then(|a| a[0].only()).map(str::to_string)
                    }
                };
                others.insert((p.script, d.at), path);
            }
        }
        Judge {
            g,
            of,
            others,
            away,
            open,
            reached,
        }
    }

    /// Whether `script` is the build script of a project.
    pub(crate) fn has(&self, script: &str) -> bool {
        self.of.contains_key(script)
    }

    /// Whether the statement at the token `at` of `script` declares something
    /// that the project of the script does not have for certain.
    pub(crate) fn is_away(&self, script: &str, at: usize) -> bool {
        let script = self.project(script).map(|p| p.script);
        script.is_some_and(|s| self.away.contains(&(s, at)))
    }

    /// Whether a condition decides on that statement.
    pub(crate) fn is_open(&self, script: &str, at: usize) -> bool {
        let script = self.project(script).map(|p| p.script);
        script.is_some_and(|s| self.open.contains(&(s, at)))
    }

    /// The version of the package `row` in the statement that starts at the
    /// token `at` of `script`, as the row of the project of that script has it,
    /// and why it is not certain. `None`: the statement is not read here.
    pub(crate) fn version(
        &self,
        script: &str,
        at: usize,
        row: &RowVersion,
    ) -> Option<(String, Option<String>)> {
        let g = &self.g;
        let p = self.project(script)?;
        let all = &g.scripts.get(p.script)?.facts.deps;
        let d = all.get(all.binary_search_by(|d| d.at.cmp(&at)).ok()?)?;
        let before = g.from.replace(Site {
            script: Some(p.script),
            bound: d.bound.clone(),
            at: Some(at),
            runs: self.of.get(script).copied(),
            lazy: false,
            gives: None,
            vague: false,
        });
        let mut ns = Vec::new();
        for a in d
            .args
            .iter()
            .filter(|a| !a.first().is_some_and(|t| t.is_p('{')))
        {
            g.interpret(p, a, Scope::Compile, 0, &mut ns, &mut Vec::new());
        }
        g.from.replace(before);
        let here = ns.into_iter().find_map(|(n, _)| match n {
            Notation::Coord {
                group,
                artifact,
                version,
                ..
            } if format!("{group}:{artifact}") == row.name => version,
            _ => None,
        })?;
        let of = Versioned {
            raw: row.raw.clone(),
            reason: row.reason.clone(),
        };
        let one = joined::version(
            of,
            joined::By {
                the_script: row.of_the_script,
                is_placed: is_placed(p),
            },
            here,
        );
        Some((one.raw, one.reason))
    }

    /// Whether the project of `script` has declarations of another script.
    pub(crate) fn is_reached(&self, script: &str) -> bool {
        self.of
            .get(script)
            .is_some_and(|i| self.reached.contains(i))
    }

    fn project(&self, script: &str) -> Option<&Project> {
        self.g.projects.get(*self.of.get(script)?)
    }

    /// What the expression `expr` of a template stands for in the statement
    /// that starts at the token `at` of `script`.
    pub(crate) fn value(&self, script: &str, at: usize, expr: &str) -> Judged {
        let g = &self.g;
        let Some(p) = self.project(script) else {
            return Judged::Unknown;
        };
        let values = g.scripts.get(p.script).map(|s| &s.facts.values);
        let bound = idents_of(expr).filter(|w| values.is_some_and(|v| v.binds(w, at)));
        let bound: Vec<String> = bound.map(str::to_string).collect();
        g.budget.set(EXPANSION_BUDGET);
        g.cap_hit.set(false);
        // What is declared for another project has the values of that.
        let other = self.others.get(&(p.script, at));
        let before = g.from.replace(Site {
            script: Some(p.script),
            bound,
            at: Some(at),
            runs: self.of.get(script).copied(),
            lazy: false,
            gives: None,
            vague: other.is_some_and(Option::is_none),
        });
        let any = other.map(|_| g.below(g.root_project(&p.root).unwrap_or(p)));
        let of = other.and_then(|path| g.named(p, path.as_deref()));
        let of = of.or(any.as_ref()).unwrap_or(p);
        let (value, doubt) = g.with_doubt(|| g.resolve_expr(g.here(of), expr, 0));
        g.from.replace(before);
        match value.filter(|_| !g.cap_hit.get()) {
            Some(_) if doubt.is_some() => Judged::Doubtful,
            Some(v) => Judged::Certain(v),
            None => {
                let word = values::first_word(expr.trim());
                let own = g.scripts.get(p.script).map(|s| &s.facts);
                let given = own.is_some_and(|f| {
                    f.vars.contains_key(word) || f.values.names(word) || f.locals.contains(word)
                });
                match given {
                    true => Judged::Doubtful,
                    false => Judged::Unknown,
                }
            }
        }
    }

    /// The files of the catalogs that a script in `dir` can use, by their
    /// names there.
    pub(crate) fn catalogs(&self, dir: &str) -> BTreeMap<&str, &str> {
        let mut out = BTreeMap::new();
        let project = self.g.root_of.get(dir);
        let project = project.and_then(|&i| self.g.projects.get(i));
        for d in ups(project.map_or(dir, Project::top_dir)) {
            for (name, i) in self.g.catalog_at.get(d).into_iter().flatten() {
                let of = project.and_then(|p| self.g.catalog(p, name));
                if let Some(c) = of.or_else(|| self.g.catalogs.get(*i)) {
                    out.entry(name.as_str()).or_insert(c.path.as_str());
                }
            }
        }
        out
    }

    /// Whether the settings can give the library or the plugin `alias` of a
    /// catalog, or the bundle that has it, another value in `script`.
    pub(crate) fn catalog_changed(&self, script: &str, catalog: &str, entry: Entry<'_>) -> bool {
        use gradle_reach::Table;
        let Some(p) = self.project(script) else {
            return false;
        };
        let (table, alias) = match entry {
            Entry::Library(a) => (Table::Libraries, a),
            Entry::Plugin(a) => (Table::Plugins, a),
            Entry::Bundle(a) => (Table::Bundles, a),
        };
        let cat = self.g.catalog(p, catalog);
        let via = cat.and_then(|c| match entry {
            Entry::Library(a) => c.libs.get(a)?.via.as_deref(),
            Entry::Plugin(a) => c.plugins.get(a)?.via.as_deref(),
            Entry::Bundle(_) => None,
        });
        // It is not known which build, and so which catalog.
        p.placed == Placed::Lost
            || self.g.catalog_changed(p, catalog, table, alias)
            || via.is_some_and(|v| self.g.catalog_changed(p, catalog, Table::Versions, v))
    }
}

/// An entry of a version catalog, by its alias.
#[derive(Debug, Clone, Copy)]
pub(crate) enum Entry<'e> {
    Library(&'e str),
    Plugin(&'e str),
    Bundle(&'e str),
}

pub(crate) fn extract(files: &[(&SourceFile, &str)], input: &ParseInput<'_>, out: &mut Out<'_>) {
    let limits = input.limits;
    let mut said = Out::new(limits);
    let builds = Builds::new(files, input, &mut said);
    let (mut g, lockfiles) = load(files, input, &builds.scripts(), out);
    for d in std::mem::take(&mut said.out.diagnostics) {
        let of_rows = super::gradle_rows::NOTES
            .iter()
            .any(|n| d.message.contains(n));
        if of_rows {
            out.diag(d.provenance, d.severity, d.code, d.message);
        }
    }

    // Modules.
    for i in 0..g.projects.len() {
        let Some(p) = g.projects.get(i) else {
            continue;
        };
        let Some(sc) = g.scripts.get(p.script) else {
            continue;
        };
        let m = out.module(Module {
            ecosystem: Ecosystem::Maven,
            build_system: BuildSystem::Gradle,
            path: p.dir.clone(),
            manifest_path: sc.file.path.clone(),
            name: Some(p.name.clone()),
            role: p.role,
            parent: None,
            // The settings line that names the project (the build script,
            // file-only, when no settings line does).
            provenance: g.name_provenance(p).unwrap_or_else(|| sc.file.at(None)),
        });
        if let Some(p) = g.projects.get_mut(i) {
            p.module = m;
        }
    }
    for p in &g.projects {
        if let (Some(m), Some(Some(r))) = (p.module, g.root_project(&p.root).map(|r| r.module)) {
            out.set_parent(m, r);
        }
    }

    // Publications. A build in which some project visibly publishes
    // (publishing plugin or block, directly or through conventions) only
    // publishes those projects; a build with no visible signal keeps the
    // inferred coordinates, except for applications.
    let signals: Vec<PubSignal> = g.projects.iter().map(|p| g.publishing_signal(p)).collect();
    let mut build_publishes: HashSet<&str> = HashSet::new();
    for (p, sig) in g.projects.iter().zip(&signals) {
        if sig.publish {
            build_publishes.insert(p.root.as_str());
        }
    }
    // What is published for projects that have no script here.
    let mut bare: Vec<(Project, Vec<pubs::Found>)> = Vec::new();
    for root in g
        .publishers
        .keys()
        .collect::<std::collections::BTreeSet<_>>()
    {
        let all = g.bare(root).into_iter();
        let root_script = || g.root_project(root).and_then(|r| g.scripts.get(r.script));
        if g.more_bare.borrow().contains(root)
            && let Some(sc) = root_script()
        {
            let most = pubs::MAX_BARE;
            out.diag(
                sc.file.at(None),
                Severity::Warn,
                DiagCode::CountCap,
                format!("more than {most} projects without a script; the rest were not read"),
            );
            let any = format!("{0}:{0}", computed_name::ANY);
            let code = DiagCode::UnevaluatedExpression;
            out.diag(
                sc.file.at(None),
                Severity::Info,
                code,
                computed_name::note(&any),
            );
            let rest = crate::model::not_in_full::APPLIED.into();
            out.diag(sc.file.at(None), Severity::Info, code, rest);
        }
        // Its script stands for all of them when no other project has one.
        let alone = g.projects.iter().filter(|q| q.root == *root).count() < 2;
        for p in all {
            let pubs::Has {
                all: found, held, ..
            } = g.found(&p);
            if found.is_empty() && !held && !alone && g.publishing_signal(&p).publish {
                let of = g.coordinate_of(&p, false);
                let group = of.group.filter(|_| !of.unsure);
                let group = group.unwrap_or_else(|| computed_name::ANY.into());
                if let Some(sc) = g.root_project(root).and_then(|r| g.scripts.get(r.script)) {
                    out.diag(
                        sc.file.at(None),
                        Severity::Info,
                        DiagCode::UnevaluatedExpression,
                        computed_name::note(&format!("{group}:{}", p.name)),
                    );
                }
            }
            bare.push((p, found));
        }
    }
    bare.retain(|(_, all)| !all.is_empty());
    for (p, _) in &bare {
        let own = g.projects.iter().find(|q| q.root == p.root);
        build_publishes.extend(own.map(|q| q.root.as_str()));
    }
    let mut published: HashMap<usize, Coordinate> = HashMap::new();
    let mut by_coord: HashMap<Coordinate, ModuleIdx> = HashMap::new();
    for (i, p) in g.projects.iter().enumerate() {
        let (Some(module), Some(sc)) = (p.module, g.scripts.get(p.script)) else {
            continue;
        };
        let Coord {
            group,
            version,
            notes,
            unsure,
            usual,
            settled,
            ..
        } = g.coordinate_of(p, true);
        let (artifact, exact, artifact_at, computed) = g.artifact_of(p);
        let multi = g
            .projects
            .iter()
            .any(|q| q.root == p.root && q.dir != p.dir);
        let is_root = p.path == ":";
        if let Some(gr) = group.as_ref().filter(|_| settled) {
            published.insert(i, maven_coord(gr, &artifact));
        }
        if p.role != ModuleRole::Primary {
            continue;
        }
        let sig = signals.get(i).cloned().unwrap_or(PubSignal {
            stands: false,
            publish: true,
            app: false,
            reason: None,
            by_filter: false,
        });
        let pubs::Has {
            all: found,
            held,
            over,
        } = g.found(p);
        let some = found.iter().any(|f| f.sure);
        let itself = found.is_empty() && g.publishes_itself(p);
        let none = found.is_empty() && !itself && !over && (held || sig.publish);
        if none && !sig.stands && g.has_none(p, held) {
            out.diag(
                sc.file.at(None),
                Severity::Info,
                DiagCode::UnevaluatedExpression,
                format!(
                    "project {}: no publication that a script declares is one of it; no publication",
                    p.path
                ),
            );
            continue;
        }
        // It says nothing of a project that nothing publishes.
        let group = group.filter(|_| !usual || sig.publish || !found.is_empty());
        // A root with projects below it publishes nothing by itself, unless it
        // says so.
        if is_root && multi && !some {
            if !found.is_empty() || (sig.publish && !sig.stands) {
                let name = match (&group, computed || unsure) {
                    (Some(group), false) => format!("{group}:{artifact}"),
                    _ => format!("{0}:{0}", computed_name::ANY),
                };
                out.diag(
                    sc.file.at(None),
                    Severity::Info,
                    DiagCode::UnevaluatedExpression,
                    computed_name::note(&name),
                );
            }
            continue;
        }
        // The script publishes others in the place of its own project.
        if sig.stands && bare.iter().any(|(q, _)| q.root == p.root) {
            continue;
        }
        if some || (sig.publish && !found.is_empty()) {
            let of = g.coordinate_of(p, false);
            let mut names = publish(out, &g, p, module, &of, &found, sig.by_filter);
            for coord in &names {
                by_coord.entry(coord.clone()).or_insert(module);
            }
            if !names.is_empty() {
                // Of several, the one with the name of the project is meant by it.
                let own = |c: &Coordinate| c.name.rsplit(':').next() == Some(p.name.as_str());
                let main = names.iter().position(own).unwrap_or(0);
                published.insert(i, names.swap_remove(main));
            }
            continue;
        }
        if sig.by_filter {
            out.diag(
                sc.file.at(None),
                Severity::Info,
                DiagCode::UnevaluatedExpression,
                crate::model::publish_unknown::note(&p.path),
            );
        } else if sig.publish && !itself {
            out.diag(
                sc.file.at(None),
                Severity::Info,
                DiagCode::UnevaluatedExpression,
                crate::model::publish_unknown::undeclared(&p.path),
            );
        }
        // What is not read can publish it.
        if !sig.publish && over && found.is_empty() && build_publishes.contains(p.root.as_str()) {
            out.diag(
                sc.file.at(None),
                Severity::Info,
                DiagCode::UnevaluatedExpression,
                crate::model::publish_unknown::undeclared(&p.path),
            );
            continue;
        }
        // A settled reason (a filter or condition that visibly rules the
        // project out) is itself a publishing signal of the build.
        if !sig.publish
            && (sig.app || sig.reason.is_some() || build_publishes.contains(p.root.as_str()))
        {
            let why = match (&sig.reason, sig.app) {
                (Some(r), _) => format!(": {r}"),
                (None, true) => " is an application and applies no publishing plugin".to_string(),
                (None, false) => {
                    " applies no publishing plugin or block (other projects of this build do)"
                        .to_string()
                }
            };
            out.diag(
                sc.file.at(None),
                Severity::Info,
                DiagCode::UnevaluatedExpression,
                format!("project {}{why}; no publication", p.path),
            );
            continue;
        }
        // Of a project without a group, the module has the project's name.
        // Another note says it of a group that stands in for one that is not read.
        let fallback = group.is_some() && notes.iter().any(|n| n.starts_with("group of"));
        if computed || unsure && !fallback || (group.is_none() && artifact != p.name) {
            let known = if computed {
                computed_name::ANY
            } else {
                &artifact
            };
            let of = group.as_deref().filter(|_| !unsure);
            let name = format!("{}:{known}", of.unwrap_or(computed_name::ANY));
            out.diag(
                sc.file.at(None),
                Severity::Info,
                DiagCode::UnevaluatedExpression,
                computed_name::note(&name),
            );
        }
        let Some(group) = group else {
            for n in notes {
                out.diag(
                    sc.file.at(None),
                    Severity::Info,
                    DiagCode::UnevaluatedExpression,
                    n,
                );
            }
            out.diag(
                sc.file.at(None),
                Severity::Info,
                DiagCode::UnevaluatedExpression,
                format!("no static group for project {}; no publication", p.path),
            );
            continue;
        };
        if !maven_id_part(&group) || !maven_id_part(&artifact) {
            out.diag(
                sc.file.at(None),
                Severity::Info,
                DiagCode::UnevaluatedExpression,
                format!(
                    "project {} has no valid Maven coordinate ({group:?}:{artifact:?}); no publication",
                    p.path
                ),
            );
            continue;
        }
        let coord = maven_coord(&group, &artifact);
        for n in notes.iter().filter(|n| n.starts_with("group of")) {
            out.diag(
                sc.file.at(None),
                Severity::Warn,
                DiagCode::UnevaluatedExpression,
                format!("{n}; published as {coord} through a fallback group, which may be wrong"),
            );
        }
        for n in notes.iter().filter(|n| n.starts_with("version of ")) {
            out.diag(
                sc.file.at(None),
                Severity::Info,
                DiagCode::UnevaluatedExpression,
                n.clone(),
            );
        }
        by_coord.entry(coord.clone()).or_insert(module);
        out.publication(Publication {
            module,
            coordinate: coord,
            version,
            confidence: if exact && !unsure && !sig.by_filter {
                Confidence::Exact
            } else {
                Confidence::Inferred
            },
            // The line that declares the artifactId (TODO: a project that no
            // settings file names, or whose include needs evaluation, still
            // cites its build file without a line).
            provenance: artifact_at.unwrap_or_else(|| sc.file.at(None)),
        });
    }

    for (p, found) in &bare {
        // The module of the script, or that of the root when others apply it.
        let giver = |f: &pubs::Found| {
            let of = g.places.of_script.get(&f.script);
            g.projects.get(*of?)?.module
        };
        let root = || g.root_project(&p.root).and_then(|r| r.module);
        let Some(module) = found.iter().find_map(giver).or_else(root) else {
            continue;
        };
        let of = g.coordinate_of(p, false);
        for coord in publish(out, &g, p, module, &of, found, false) {
            by_coord.entry(coord).or_insert(module);
        }
    }

    // Dependencies.
    let shape_of = |sc: &Script<'_>| {
        super::gradle_published::shape(sc.text, sc.file.path.ends_with(".kts"), limits.max_nesting)
    };
    // Each project script's shape, read once. A cross-project block in any
    // other project script of the same build (`subprojects {}` of an
    // intermediate parent, `project(":x") {}` or `configure(...) {}` from
    // anywhere) may apply plugins to, or rewrite the publication of, a
    // project: every project of that build loses its rule-based verdicts.
    // The settings script's `gradle.allprojects {}` / `beforeProject {}`
    // counts too.
    let shapes: HashMap<usize, super::gradle_published::Shape> = g
        .projects
        .iter()
        .map(|p| p.script)
        .chain(g.settings.values().copied())
        .filter_map(|i| g.scripts.get(i).map(|sc| (i, shape_of(sc))))
        .collect();
    let cross_scripts: Vec<(&str, usize)> = g
        .projects
        .iter()
        .filter(|p| shapes.get(&p.script).is_some_and(|sh| sh.cross_project))
        .map(|p| (p.root.as_str(), p.script))
        .chain(
            g.settings
                .iter()
                .filter(|(_, i)| {
                    shapes
                        .get(i)
                        .is_some_and(|sh| sh.cross_project || sh.rewrites)
                })
                .map(|(root, i)| (root.as_str(), *i)),
        )
        .collect();
    let mut names: HashMap<&str, Coordinate> = HashMap::new();
    let mut by_script: HashMap<&str, usize> = HashMap::new();
    for (i, p) in g.projects.iter().enumerate() {
        if let (Some(_), Some(sc)) = (p.module, g.scripts.get(p.script)) {
            let name = coordinate_of_project(p, published.get(&i));
            names.insert(sc.file.path.as_str(), name);
            by_script.insert(sc.file.path.as_str(), i);
        }
    }
    let mut rows = builds.rows(&names);
    let capped = std::mem::take(&mut rows.capped);
    for f in &capped {
        out.diag(
            f.at(None),
            Severity::Warn,
            DiagCode::CountCap,
            "too many blocks for other projects; some of their dependencies are left out".into(),
        );
    }
    // The declarations that are noted as ones that a filter decides.
    let mut by_filter: HashSet<(usize, usize, String)> = HashSet::new();
    let given = &Reached::new(&g);
    // What is read here of the declarations that `rows` has.
    let mut here = Heres::default();
    let mut forms = Vec::new();
    // The declarations behind a condition, and whether a project has one.
    let mut behind: HashMap<(usize, usize), bool> = HashMap::new();
    // What is left of [`MAX_FAR`], and the scripts that are noted for it.
    let mut far = MAX_FAR;
    let mut full: HashSet<usize> = HashSet::new();
    for (i, p) in g.projects.iter().enumerate() {
        let (Some(module), Some(sc)) = (p.module, g.scripts.get(p.script)) else {
            continue;
        };
        let f = sc.file;
        // Published form (agent-tools §5.1): the project's precondition and
        // its own script's shape. Every input is in this snapshot.
        let own_shape = shapes.get(&p.script).cloned().unwrap_or_default();
        let root_cross = cross_scripts
            .iter()
            .any(|(root, i)| *root == p.root && *i != p.script);
        let mut ids = g.plugin_ids(p, p.script);
        // A catalog alias that names no catalog plugin is an unknown plugin.
        let aliases = sc
            .facts
            .plugins
            .iter()
            .filter(|u| u.alias.is_some())
            .count();
        if ids.len() < sc.facts.applied.len() + aliases {
            ids.push("<unresolved plugin alias>".into());
        }
        let pre = super::gradle_published::precondition(
            &ids,
            !p.conventions.is_empty(),
            !sc.facts.apply_from.is_empty(),
            root_cross,
            &own_shape,
        );
        // Plugins.
        for u in &sc.facts.plugins {
            let note = |out: &mut Out<'_>, n: &Notation| {
                emit(
                    out,
                    &g,
                    module,
                    n,
                    Scope::Build,
                    f,
                    u.line,
                    &published,
                    &by_coord,
                    None,
                    false,
                )
            };
            if let Some(chain) = &u.alias {
                if let (Some(cat_name), Some("plugins")) =
                    (chain.first(), chain.get(1).map(String::as_str))
                {
                    let raw = chain.join(".");
                    let alias = alias_key(&chain.get(2..).unwrap_or(&[]).join("."));
                    match g.catalog(p, cat_name).and_then(|c| c.plugins.get(&alias)) {
                        // An in-repo convention plugin.
                        Some(pl) if g.conventions.has(&pl.id) => {}
                        Some(pl) => {
                            note(out, &g.catalog_plugin(p, cat_name, &alias, pl, &raw));
                        }
                        None => {
                            out.diag(
                                at(f, u.line),
                                Severity::Warn,
                                DiagCode::UnknownCatalogAlias,
                                format!("{raw} is not in a catalog"),
                            );
                        }
                    }
                }
                continue;
            }
            let Some(id) = &u.id else {
                continue;
            };
            if !id.contains('.') || g.conventions.has(id) {
                continue; // core or in-repo convention plugin
            }
            let version = u
                .version
                .as_ref()
                .map(|v| match g.with_doubt(|| g.resolve_val(p, v)) {
                    (Ok(s), doubt) => {
                        let (c, reason) = version_constraint(&s);
                        Versioned {
                            raw: c.raw,
                            reason: reason.or(doubt.map(another_version)),
                        }
                    }
                    (Err(e), _) => Versioned {
                        raw: match v {
                            Val::Lit { text, .. } => text.clone(),
                            Val::Ref(r) | Val::Computed(r) => r.clone(),
                        },
                        reason: Some(e),
                    },
                });
            let n = plugin_coord(id, version, &format!("id({id:?})"), DepSource::Declared);
            note(out, &n);
        }
        // Declarations, then those of applied convention plugins (cited
        // in the convention file), then the build root's cross-project
        // blocks that reach this project (cited in the root script). The
        // root keeps the blocks that include itself, and those that reach
        // no project found in the build (never dropped for want of one).
        let root = g.root_project(&p.root).filter(|r| r.script != p.script);
        let mut sources: Vec<(usize, &Script<'_>)> = vec![(p.script, sc)];
        let conventions = p.conventions.iter();
        sources.extend(conventions.filter_map(|&c| Some((c, g.scripts.get(c)?))));
        let own = sources.iter().flat_map(|&(k, s)| {
            let all = s.facts.deps.iter().enumerate();
            let all = all.filter(move |(n, _)| !given.is_bare.contains(&(i, k, *n)));
            all.filter_map(move |(n, d)| match given.kept(i, k, n, d) {
                Kept::No => None,
                Kept::Sure => Some((d, s.file, k, i, None, false, None)),
                Kept::Unsure => Some((d, s.file, k, i, None, true, None)),
            })
        });
        let reached = given.of(&g, i);
        let reached = reached.map(|(d, f, k, q, by, open)| (d, f, k, q, by, open, None));
        // Those of projects that have no script here.
        let bare_ones = g.bare_of(&p.root);
        let bare_rows = given.bare.get(&i).into_iter().flatten();
        let bare_rows = bare_rows.filter_map(|r| {
            let s = g.scripts.get(r.script)?;
            Some((
                s.facts.deps.get(r.n)?,
                s.file,
                r.script,
                i,
                None,
                !r.sure,
                Some(r),
            ))
        });
        // The first declaration of a package that can be another one.
        let mut unsure: Option<Provenance> = None;
        let below = g.below(p);
        let any = g.below(root.unwrap_or(p));
        // `whose`: the project whose script it is.
        for (d, f, k, whose, by, open, row) in own.chain(reached).chain(bare_rows) {
            crate::work::step(1);
            // Its rows are over the cap, which is said once.
            if out.is_capped(&f.path) {
                continue;
            }
            // Those of a root script have the cap of a file alone.
            if whose != i && root.is_none_or(|r| r.script != k) {
                if far == 0 {
                    let is_said = capped.iter().any(|c| c.path == f.path);
                    if full.insert(k) && !is_said {
                        out.diag(
                            f.at(None),
                            Severity::Warn,
                            DiagCode::CountCap,
                            format!(
                                "more than {MAX_FAR} rows for other projects; the rest were dropped"
                            ),
                        );
                    }
                    continue;
                }
                far -= 1;
            }
            let Some(from) = g.projects.get(whose) else {
                continue;
            };
            // `None`: a condition that is not read decides on it.
            let runs = match row {
                // It was asked for that.
                Some(_) => Some(true),
                None => g.runs(k, d, asked(p, (from, k == from.script), d, by.is_some())),
            };
            // A convention script that the project need not have.
            let runs = match runs {
                Some(true) if row.is_none() && whose == i && p.maybe.contains(&k) => None,
                runs => runs,
            };
            if !d.conds.is_empty() {
                let some = behind.entry((k, d.at)).or_insert(false);
                *some |= runs != Some(false);
            }
            if runs == Some(false) {
                here.not.insert((i, (f.path.clone(), d.at)));
                continue;
            }
            let of_other = (k != p.script).then_some(k);
            let bare = row.and_then(|r| bare_ones.get(r.of?));
            let of = match (&d.names, by.is_some()) {
                (Names::Script, _) => from,
                (Names::Its, _) if bare.is_some() => bare.unwrap_or(p),
                (Names::Of(path), true) => g.named(from, path.as_deref()).unwrap_or(&any),
                (Names::Its, true) => p,
                // It stays here, as no project that it is for has a script.
                (names, false) => match (names, d.to.as_slice()) {
                    (Names::Of(path), _) => g.named(from, path.as_deref()).unwrap_or(&any),
                    (_, []) => p,
                    (_, [sp]) if sp.only().is_some() => g.named(from, sp.only()).unwrap_or(&any),
                    (_, [sp]) if sp.base(from) == p.path => &below,
                    _ => &any,
                },
            };
            g.from.replace(Site {
                script: Some(k),
                bound: d.bound.clone(),
                at: Some(d.at),
                // A block of another script is run with that.
                runs: Some(whose),
                lazy: false,
                gives: None,
                vague: by.is_some() && matches!(d.names, Names::Of(None)),
            });
            let scope = config_scope(&d.config, d.buildscript, d.test_set);
            let mut ns: Vec<(Notation, Scope)> = Vec::new();
            let mut notes: Vec<(DiagCode, String)> = Vec::new();
            if scope == Scope::Other {
                notes.push((
                    DiagCode::UnevaluatedExpression,
                    format!(
                        "configuration {:?} is not a known Gradle configuration (defined in build code?); scope other",
                        d.config
                    ),
                ));
            }
            let is_map = d.args.first().is_some_and(|a| {
                matches!(a.as_slice(), [k, sep, ..] if k.kind == Kind::Ident && (sep.is_p(':') || sep.is_p('=')))
            });
            if is_map {
                if let Some(n) = g.map_notation(of, &d.args) {
                    ns.push((n, scope));
                }
            } else {
                for a in &d.args {
                    // Kotlin named / trailing lambda args are not notations.
                    if a.first().is_some_and(|t| t.is_p('{')) {
                        continue;
                    }
                    g.interpret(of, a, scope, 0, &mut ns, &mut notes);
                }
            }
            let filtered = open || d.for_unknown || runs.is_none();
            let by_what = match runs {
                None => cond::BY_CONDITION,
                _ if row.is_some() && !d.conds.is_empty() => cond::BY_CONDITION,
                Some(_) => BY_FILTER,
            };
            for (n, _) in &mut ns {
                if let (Notation::Coord { version, .. }, Some(rich)) = (&mut *n, &d.rich) {
                    *version = Some(match rich {
                        Rich::Plain(v) => {
                            let (c, reason) = version_constraint(v);
                            Versioned { raw: c.raw, reason }
                        }
                        Rich::Other => Versioned {
                            raw: version.take().map(|v| v.raw).unwrap_or_default(),
                            reason: Some(format!("version needs evaluation: {RICH_VERSION}")),
                        },
                    });
                }
                if !filtered {
                    continue;
                }
                // A row that says itself that it is not certain, or a note.
                match n {
                    Notation::Coord {
                        version: Some(v), ..
                    } => {
                        let why = format!("whether it is used here {by_what}");
                        v.reason.get_or_insert(why);
                    }
                    Notation::Coord { raw, .. } | Notation::Project { raw, .. } => {
                        if by_filter.insert((k, d.at, raw.clone())) {
                            notes.push((
                                DiagCode::UnevaluatedExpression,
                                format!("whether {raw} is used here {by_what}"),
                            ));
                        }
                    }
                }
            }
            if unsure.is_none() && ns.iter().any(|(n, _)| n.unsure()) {
                let line = of_other.is_none().then_some(d.line);
                unsure = Some(sc.file.at(line));
            }
            // Who has it and its version are said with the rows of the build.
            if rows.read.contains(&(f.path.clone(), d.at)) {
                here.add(
                    i,
                    (f.path.clone(), d.at),
                    Here {
                        filtered,
                        is_kept: by.is_none()
                            && row.is_none()
                            && (d.for_unknown || !d.to.is_empty()),
                        is_loose: !(from.names_read && p.names_read)
                            || !d.within.is_empty()
                            || (whose == i && p.maybe.contains(&k)),
                        is_unread: row.is_some_and(|r| r.of.is_none()),
                        by_what,
                        ns,
                        notes,
                        row: Row {
                            file: f,
                            line: d.line,
                            at: d.at,
                            config: d.config.clone(),
                            buildscript: d.buildscript,
                            test_set: d.test_set,
                            is_known: false,
                            is_of_bare: false,
                            is_kept: false,
                            of_the_script: false,
                            sometimes: false,
                            ns: Vec::new(),
                            notes: Vec::new(),
                        },
                    },
                );
                continue;
            }
            for (code, msg) in notes {
                out.diag(at(f, d.line), severity_of(code), code, msg);
            }
            let verdict = match &pre {
                _ if d.buildscript || d.test_set => None,
                None => None,
                // A row from a convention plugin or the root's
                // cross-project block: the precondition already failed.
                Some(_) if f.path != sc.file.path || whose != i => Some(Published::unchecked(
                    crate::model::published_why::CONVENTION_PLUGIN,
                    Vec::new(),
                )),
                Some(pre) => {
                    super::gradle_published::row_verdict(pre, &own_shape, &d.config, d.line)
                }
            };
            let verdict = verdict.map(|v| unsettled(v, filtered));
            for (n, s) in ns {
                // Platform rows keep today's verdict (`not_computed`).
                let v = verdict.clone().filter(|_| s != Scope::Import);
                emit(
                    out, &g, module, &n, s, f, d.line, &published, &by_coord, v, filtered,
                );
            }
        }
        g.from.take();
        forms.push((i, module, pre, own_shape));
        // One note says it of the whole script.
        let noted = g.noted.contains(&p.script) && !g.misses.contains(&p.script);
        if let Some(at) = unsure.filter(|_| !noted) {
            out.diag(
                at,
                Severity::Info,
                DiagCode::UnevaluatedExpression,
                crate::model::not_in_full::CODE.into(),
            );
        }
    }

    let is_read: HashSet<joined::Place> = (g.scripts.iter())
        .flat_map(|s| s.facts.deps.iter().map(|d| (s.file.path.clone(), d.at)))
        .collect();
    let mut placed = joined::Placed::default();
    for (script, of) in &rows.of {
        let i = by_script.get(script.as_str());
        for row in of {
            let place = (row.file.path.clone(), row.at);
            if !i.is_some_and(|i| here.rules_out(*i, row, &place)) {
                placed.add(place, row.is_known);
            }
        }
    }
    let mut changed = joined::Changed::default();
    for (i, module, pre, own_shape) in forms {
        let Some(sc) = g.projects.get(i).and_then(|p| g.scripts.get(p.script)) else {
            continue;
        };
        let of = rows.of.remove(sc.file.path.as_str()).unwrap_or_default();
        // Also where it is for others: the project whose script it is does not
        // come to it.
        let not = |place: &joined::Place| {
            let by = |script: &str| rows.not.get(script).is_some_and(|all| all.contains(place));
            by(&sc.file.path) || by(&place.0)
        };
        for (row, here, may_not) in here.join(i, of, &placed, not, |place| is_read.contains(place))
        {
            crate::work::step(1);
            let f = row.file;
            if out.is_capped(&f.path) {
                continue;
            }
            let verdict = match &pre {
                _ if row.buildscript || row.test_set => None,
                None => None,
                Some(_) if f.path != sc.file.path => Some(Published::unchecked(
                    crate::model::published_why::CONVENTION_PLUGIN,
                    Vec::new(),
                )),
                Some(pre) => {
                    super::gradle_published::row_verdict(pre, &own_shape, &row.config, row.line)
                }
            };
            let verdict = verdict.map(|v| unsettled(v, may_not));
            let (here_ns, mut notes, by_what) = match here {
                Some(here) => (here.ns, here.notes, here.by_what),
                None if row.sometimes => (Vec::new(), Vec::new(), cond::BY_CONDITION),
                None => (Vec::new(), Vec::new(), BY_FILTER),
            };
            let by = by_whom(&g.projects[i], &row);
            let was_open = row.sometimes || !row.is_known;
            let before = joined::versions(&row.ns);
            let ns = row.ns.into_iter();
            let ns = ns.map(|(n, s)| (joined::notation(n, &by_script), s));
            let ns: Vec<(Notation, Scope)> = ns.collect();
            let mut ns = joined::notations(ns, by, here_ns);
            for note in row.notes {
                if !notes.contains(&note) {
                    notes.push(note);
                }
            }
            changed.add(&sc.file.path, before, &ns, may_not && !was_open);
            for (n, _) in ns.iter_mut().filter(|_| may_not) {
                match n {
                    Notation::Coord {
                        version: Some(v), ..
                    } => {
                        let why = format!("whether it is used here {by_what}");
                        v.reason.get_or_insert(why);
                    }
                    Notation::Coord { raw, .. } | Notation::Project { raw, .. } => {
                        let script = g.scripts.iter().position(|s| s.file.path == f.path);
                        if by_filter.insert((script.unwrap_or(0), row.at, raw.clone())) {
                            notes.push((
                                DiagCode::UnevaluatedExpression,
                                format!("whether {raw} is used here {by_what}"),
                            ));
                        }
                    }
                }
            }
            for (code, msg) in notes {
                out.diag(at(f, row.line), severity_of(code), code, msg);
            }
            for (n, s) in ns {
                let v = verdict.clone().filter(|_| s != Scope::Import);
                emit(
                    out, &g, module, &n, s, f, row.line, &published, &by_coord, v, may_not,
                );
            }
        }
    }

    // What holds for no project that was found is not dropped without a word.
    let mut none: Vec<(usize, usize)> = behind
        .into_iter()
        .filter_map(|(at, some)| (!some).then_some(at))
        .collect();
    none.sort_unstable();
    for (k, first) in none {
        let Some(sc) = g.scripts.get(k) else { continue };
        let all = &sc.facts.deps;
        let found = all.partition_point(|d| d.at < first);
        if let Some(d) = all.get(found).filter(|d| d.at == first) {
            let what = d.args.iter().map(|a| text_of(a)).collect::<Vec<_>>();
            out.diag(
                at(sc.file, d.line),
                Severity::Info,
                DiagCode::UnevaluatedExpression,
                format!(
                    "{} {} is behind a condition that holds for no project here",
                    d.config,
                    what.join(", ")
                ),
            );
        }
    }

    for (script, name, together) in rows.together {
        let p = by_script.get(script.as_str());
        if let Some(module) = p.and_then(|i| g.projects.get(*i)?.module) {
            let together = changed.of(&script, &name, together);
            out.together(module, name, together);
        }
    }

    // Lockfiles.
    for (f, text) in lockfiles {
        let dir = dirname(&f.path);
        let Some(module) = g
            .projects
            .iter()
            .find(|p| p.dir == dir)
            .and_then(|p| p.module)
        else {
            out.diag(
                f.at(None),
                Severity::Info,
                DiagCode::ParseError,
                crate::model::unclaimed_lock::GRADLE.into(),
            );
            continue;
        };
        let buildscript = basename(&f.path).starts_with("buildscript");
        for (line_no, line) in super::java_lines(text) {
            let l = line.trim();
            if l.is_empty() || l.starts_with('#') || l.starts_with("empty=") {
                continue;
            }
            let (gav, confs) = l.split_once('=').unwrap_or((l, ""));
            let mut it = gav.split(':');
            let (Some(gr), Some(a), Some(v)) = (it.next(), it.next(), it.next()) else {
                out.diag(
                    at(f, line_no),
                    Severity::Warn,
                    DiagCode::ParseError,
                    format!("not a g:a:v lock line: {l:?}"),
                );
                continue;
            };
            let scope = lock_scope(confs, buildscript);
            let coord = maven_coord(gr, a);
            let target = match by_coord.get(&coord) {
                Some(&m) if m != module => Resolution::InternalResolved { module: m },
                _ => Resolution::Pending,
            };
            let mut d = dep(
                module,
                coord,
                format!("{gr}:{a}"),
                None,
                scope,
                DepSource::Locked,
                target,
                at(f, line_no),
            );
            d.locked_version = Some(v.to_string());
            out.dependency(d);
        }
    }
}

/// Give `module` the publications `found` of the project `p`, whose own names are
/// `of`: those that are certain, or all of them when none is. The others have a
/// note, and so has each whose name is not known. `by_filter`: a filter decides
/// whether there is one. A project with a script here, which is not the root of
/// others, has its own name for a guess when the name of none is known. The
/// names.
fn publish(
    out: &mut Out<'_>,
    g: &Gradle<'_>,
    p: &Project,
    module: ModuleIdx,
    of: &Coord,
    found: &[pubs::Found],
    by_filter: bool,
) -> Vec<Coordinate> {
    let some = found.iter().any(|f| f.sure);
    let bare = p.module.is_none();
    let below = |q: &Project| q.root == p.root && q.dir != p.dir;
    let mut guess = !bare
        && found.iter().all(|f| f.artifact.is_none() && !f.lost)
        && !(p.path == ":" && g.projects.iter().any(below));
    let mut names: Vec<Coordinate> = Vec::new();
    let mut noted: Vec<String> = Vec::new();
    for f in found {
        let Some(sc) = g.scripts.get(f.script) else {
            continue;
        };
        // The project that has the note: that of the script, for one without.
        let own = g.scripts.get(p.script).unwrap_or(sc);
        let note = |out: &mut Out<'_>, text: String| {
            let code = DiagCode::UnevaluatedExpression;
            out.diag(own.file.at(None), Severity::Info, code, text);
        };
        let group = f.group.as_ref().or(of.group.as_ref());
        // A guess stays, with a note that says so.
        let guessed = (of.guess && f.group.is_none() || f.doubt) && !f.lost;
        let group = group.filter(|_| !f.lost && (f.group.is_some() || !of.unsure || guessed));
        let known = |s: Option<&String>, guess: bool| {
            let s = s.filter(|s| !guess && maven_id_part(s));
            s.map_or(computed_name::ANY, String::as_str).to_string()
        };
        let guess_name = f.guess || f.artifact.is_none();
        let name = known(group, guessed);
        let name = format!("{name}:{}", known(f.artifact.as_ref(), guess_name));
        // One that need not be there and has the name of one that is says nothing.
        let again = |o: &pubs::Found| {
            crate::work::step(1);
            o.is_settled() && (&o.group, &o.artifact) == (&f.group, &f.artifact)
        };
        let named = f.artifact.is_some() && !(f.lost || f.guess || f.doubt);
        if !f.sure && named && found.iter().any(again) {
            continue;
        }
        let sure = f.sure || !(some || bare);
        let artifact = match &f.artifact {
            None if std::mem::take(&mut guess) => Some(&p.name),
            own => own.as_ref(),
        };
        let (Some(group), Some(artifact), true) = (group, artifact, sure) else {
            note(out, computed_name::note(&name));
            continue;
        };
        if !(maven_id_part(group) && maven_id_part(artifact)) {
            let what = format!("({group:?}:{artifact:?})");
            let path = &p.path;
            note(
                out,
                format!("project {path} has no valid Maven coordinate {what}; no publication"),
            );
            continue;
        }
        if guessed || guess_name {
            note(out, computed_name::note(&name));
            if bare {
                continue;
            }
        }
        let coord = maven_coord(group, artifact);
        if names.contains(&coord) {
            continue;
        }
        if !f.sure {
            note(
                out,
                match by_filter {
                    true => crate::model::publish_unknown::note(&p.path),
                    false => crate::model::publish_unknown::by_condition(&p.path),
                },
            );
        }
        let version = match f.open {
            true => None,
            false => f.version.clone().or_else(|| of.version.clone()),
        };
        // Said once for the project.
        let open = format!("version of {}: needs evaluation", p.path);
        let notes = of.notes.iter().filter(|n| n.starts_with("version of "));
        let notes = notes.filter(|_| !f.open && f.version.is_none()).cloned();
        for text in notes.chain(f.open.then_some(open)) {
            if !noted.contains(&text) {
                note(out, text.clone());
                noted.push(text);
            }
        }
        let named = *artifact == p.name;
        let line = named.then(|| g.name_provenance(p)).flatten();
        out.publication(Publication {
            module,
            coordinate: coord.clone(),
            version,
            confidence: Confidence::Inferred,
            provenance: line.unwrap_or_else(|| at(sc.file, f.line)),
        });
        names.push(coord);
    }
    names
}

/// The project that the conditions of `d` are asked for, when its row is one of
/// `p`. `by`: `p` is one of those that it is for, and does not only keep it. `own`:
/// the script is that of the project `runs`.
fn asked<'g>(
    p: &'g Project,
    (runs, own): (&'g Project, bool),
    d: &RawGradleDep,
    by: bool,
) -> cond::Asked<'g> {
    cond::Asked {
        row: (by || d.to.is_empty()).then_some(p),
        runs,
        turn: own.then_some(runs),
    }
}

/// Whether the project of a script has the row of a declaration of it.
enum Kept {
    No,
    Sure,
    /// It may not have it.
    Unsure,
}

/// A project, and a script of it with declarations for others.
type Giver = (usize, usize);

/// Most entries of [`Reached`]. What is over that stays with the project of the
/// script, and is not certain.
pub(in crate::jvm) const MAX_GIVERS: usize = 100_000;

/// Most rows that scripts other than that of the root give to other projects.
pub(in crate::jvm) const MAX_FAR: usize = 200_000;

/// Most projects that are looked at for them.
const MAX_LOOKS: usize = 20_000_000;

/// The declarations that scripts have for other projects than their own.
#[derive(Default)]
struct Reached {
    /// By build and the project that the blocks start from: the scripts, each
    /// with its project.
    by_base: HashMap<(String, String), Vec<Giver>>,
    /// By project: the declarations for it alone, by project, script and place.
    alone: HashMap<usize, Vec<(usize, usize, usize, usize)>>,
    /// By build: the scripts that a project may be meant in whose place is not
    /// known.
    by_root: HashMap<String, Vec<Giver>>,
    /// The declarations, by project, script and place, that stay where they
    /// are, and whether that is for sure.
    kept: HashMap<(usize, usize, usize), bool>,
    /// Those in a block or a loop that may have no project to run for.
    idle: HashSet<(usize, usize, usize)>,
    /// The scripts, each with its project, that were not looked at to the end:
    /// nothing in them is certain.
    over: HashSet<Giver>,
    /// The scripts that several projects have, which do the same to others.
    shared: HashSet<usize>,
    /// By project: the declarations of its scripts that only projects without a
    /// script have, for which it keeps the row; and those by script and place.
    bare: HashMap<usize, Vec<bare::Row>>,
    is_bare: HashSet<(usize, usize, usize)>,
}

/// The projects of the builds, so that those below one are found at once.
struct Below {
    /// By build and path, with a sign for the colon that comes before all others.
    known: Vec<(String, usize)>,
    /// By build: those whose path is not known.
    loose: HashMap<String, Vec<usize>>,
    looks: std::cell::Cell<usize>,
}

impl Below {
    fn new(g: &Gradle<'_>) -> Self {
        let mut known = Vec::new();
        let mut loose: HashMap<String, Vec<usize>> = HashMap::new();
        for (i, p) in g.projects.iter().enumerate() {
            crate::work::step(1);
            match p.placed {
                Placed::Known => known.push((Self::key(&p.root, &p.path), i)),
                _ => loose.entry(p.root.clone()).or_default().push(i),
            }
        }
        known.sort_unstable();
        Below {
            known,
            loose,
            looks: std::cell::Cell::new(MAX_LOOKS),
        }
    }

    fn key(root: &str, path: &str) -> String {
        let path = path.trim_end_matches(':').replace(':', "\u{1}");
        format!("{root}\u{0}{path}")
    }

    /// Whether `test` is true for a project that can be `base` or below it.
    fn any(&self, g: &Gradle<'_>, root: &str, base: &str, test: impl Fn(&Project) -> bool) -> bool {
        let look = |i: usize| {
            crate::work::step(1);
            self.looks.set(self.looks.get().saturating_sub(1));
            g.projects.get(i).is_some_and(&test)
        };
        let own = Self::key(root, base);
        let next = format!("{own}\u{1}");
        let from = self.known.partition_point(|(k, _)| *k < own);
        let known = self.known.get(from..).unwrap_or(&[]).iter();
        let known = known.take_while(|(k, _)| *k == own || k.starts_with(&next));
        known.clone().any(|&(_, i)| look(i))
            || self.loose.get(root).into_iter().flatten().any(|&i| look(i))
    }
}

/// Whether the build of `p` has a project for sure that `sp`, in the script of
/// `p`, is for.
fn has_some(g: &Gradle<'_>, all: &Below, p: &Project, sp: &Spread) -> bool {
    let base = sp.base(p);
    let base = g.path_before(p, &base);
    // Or one without a script.
    let below = |l: &Layout| l.has_below(base);
    all.any(g, &p.root, base, |r| {
        g.excluded(p, r, sp).is_none() && !g.may_exclude(p, r, sp)
    }) || sp.is_all() && (sp.with_self || g.layout(&p.root).is_none_or(below))
}

impl Reached {
    fn new(g: &Gradle<'_>) -> Self {
        let mut out = Reached::default();
        let mut left = MAX_GIVERS;
        let all = Below::new(g);
        let mut givers: HashSet<(String, String, usize)> = HashSet::new();
        for (q, p) in g.projects.iter().enumerate() {
            if p.module.is_none() {
                continue;
            }
            for k in std::iter::once(p.script).chain(p.conventions.iter().copied()) {
                crate::work::step(1);
                let deps = g.scripts.get(k).map_or(&[][..], |s| &s.facts.deps);
                let mut bases: HashSet<String> = HashSet::new();
                // Of the declarations of one block the answer is the same.
                let mut last: Option<(&[Spread], Option<bool>)> = None;
                let mut around: Option<(&[Spread], bool)> = None;
                let far = |d: &RawGradleDep| !d.to.is_empty() || !d.within.is_empty();
                for (n, d) in deps.iter().enumerate().filter(|(_, d)| far(d)) {
                    crate::work::step(1);
                    if left == 0 || all.looks.get() == 0 {
                        out.over.insert((q, k));
                        break;
                    }
                    let runs = match around {
                        _ if d.within.is_empty() => true,
                        Some((of, runs)) if *of == d.within => runs,
                        _ => d.within.iter().all(|sp| has_some(g, &all, p, sp)),
                    };
                    around = Some((&d.within, runs));
                    if !runs {
                        left = left.saturating_sub(1);
                        out.idle.insert((q, k, n));
                    }
                    for (part, sp) in d.to.iter().enumerate() {
                        // It stays where it is.
                        if sp.template().is_some() {
                            continue;
                        }
                        if let Some(path) = sp.only() {
                            if let Some(to) = out.one(g, p, path) {
                                left = left.saturating_sub(1);
                                out.alone.entry(to).or_default().push((q, k, n, part));
                            }
                            continue;
                        }
                        let base = sp.base(p);
                        let base = g.path_before(p, &base).to_string();
                        if !bases.insert(base.clone()) {
                            continue;
                        }
                        // The same script does the same for each that has it.
                        if givers.insert((p.root.clone(), base.clone(), k)) {
                            left = left.saturating_sub(1);
                            let of = out.by_base.entry((p.root.clone(), base)).or_default();
                            of.push((q, k));
                        } else {
                            out.shared.insert(k);
                        }
                    }
                    let kept = match &last {
                        _ if d.to.is_empty() => None,
                        Some((to, kept)) if *to == d.to.as_slice() => *kept,
                        _ => out.stays(g, &all, q, p, &d.to),
                    };
                    last = Some((&d.to, kept));
                    if let Some(sure) = kept {
                        left = left.saturating_sub(1);
                        out.kept.insert((q, k, n), sure);
                    }
                }
                if !bases.is_empty() && givers.insert((p.root.clone(), String::new(), k)) {
                    out.by_root.entry(p.root.clone()).or_default().push((q, k));
                }
            }
        }
        out.add_bare(g, &all);
        out
    }

    /// Whether the declaration `d`, the one at `n` of the script `k` of the
    /// project `q`, may not be reached.
    fn is_idle(&self, q: usize, k: usize, n: usize, d: &RawGradleDep) -> bool {
        self.idle.contains(&(q, k, n))
            || self.over.contains(&(q, k))
            || (d.names == Names::Script && self.shared.contains(&k))
    }

    /// The project `path` of the script of `from`, when it is known and has a
    /// module.
    fn one(&self, g: &Gradle<'_>, from: &Project, path: &str) -> Option<usize> {
        if (!from.names_read && path != ":") || (from.path != ":" && from.placed != Placed::Known) {
            return None;
        }
        let path = g.path_in(from, from, path);
        let to = g.named(from, Some(&path))?;
        let to = g.places.of_script.get(&to.script).copied()?;
        g.projects.get(to)?.module.map(|_| to)
    }

    /// Whether what is for `to` in a script of the project `p` stays there,
    /// since some of these have no script here; and then whether for sure.
    fn stays(
        &self,
        g: &Gradle<'_>,
        all: &Below,
        q: usize,
        p: &Project,
        to: &[Spread],
    ) -> Option<bool> {
        let mut sure: Option<bool> = None;
        for sp in to {
            if sp.template().is_some() {
                // The path of the root is known, whatever the names are.
                let can = all.any(g, &p.root, ":", |r| {
                    r.path != ":" && r.module.is_some() && g.excluded(p, r, sp).is_none()
                });
                sure = Some(sure.unwrap_or(true) && !can);
                continue;
            }
            let (found, known) = match sp.only() {
                Some(path) => {
                    let found = self.one(g, p, path);
                    if found == Some(q) {
                        continue;
                    }
                    let full = g.path_in(p, p, path);
                    let known = p.names_read
                        && (p.path == ":" || p.placed == Placed::Known)
                        && !g.is_loose(p, &full);
                    // Or none beside the root has a script.
                    let other = |r: &Project| r.module.is_some() && r.path != ":";
                    let known = known || full != ":" && !all.any(g, &p.root, ":", other);
                    (found.is_some(), known)
                }
                None => {
                    if sp.with_self && g.excluded(p, p, sp).is_none() {
                        continue;
                    }
                    let base = sp.base(p);
                    let base = g.path_before(p, &base);
                    let found = all.any(g, &p.root, base, |r| {
                        r.module.is_some() && g.excluded(p, r, sp).is_none()
                    });
                    // With no project below it is for none.
                    let below = |l: &Layout| l.has_more() || l.has_below(base);
                    let some = g.layout(&p.root).is_none_or(below);
                    (found, sp.is_all() && some)
                }
            };
            if !found {
                sure = Some(sure.unwrap_or(true) && known);
            }
        }
        sure
    }

    /// What the project `q` keeps of the declaration `d`, the one at `n` of the
    /// script `k`.
    fn kept(&self, q: usize, k: usize, n: usize, d: &RawGradleDep) -> Kept {
        if d.to.is_empty() && d.within.is_empty() {
            return Kept::Sure;
        }
        let idle = self.is_idle(q, k, n, d);
        match self.kept.get(&(q, k, n)) {
            None if self.over.contains(&(q, k)) => Kept::Unsure,
            _ if d.to.is_empty() && !idle => Kept::Sure,
            None if d.to.is_empty() => Kept::Unsure,
            Some(true) if idle => Kept::Unsure,
            None => Kept::No,
            Some(true) => Kept::Sure,
            Some(false) => Kept::Unsure,
        }
    }

    /// The declarations that are for the project `i`: with the file, the
    /// script, the project of that, and whether it may be left out.
    fn of<'g>(
        &'g self,
        g: &'g Gradle<'g>,
        i: usize,
    ) -> impl Iterator<
        Item = (
            &'g RawGradleDep,
            &'g SourceFile,
            usize,
            usize,
            Option<&'g Spread>,
            bool,
        ),
    > {
        let p = g.projects.get(i);
        let mut givers: Vec<Giver> = Vec::new();
        if let Some(p) = p {
            match p.placed {
                Placed::Known => {
                    let mut path = p.path.as_str();
                    loop {
                        crate::work::step(1);
                        let key = (p.root.clone(), path.to_string());
                        givers.extend(self.by_base.get(&key).into_iter().flatten());
                        path = match path.rsplit_once(':') {
                            _ if path == ":" || path.is_empty() => break,
                            Some(("", _)) | None => ":",
                            Some((up, _)) => up,
                        };
                    }
                    givers.sort_unstable();
                    givers.dedup();
                }
                _ => givers.extend(self.by_root.get(&p.root).into_iter().flatten()),
            }
        }
        let spread = givers.into_iter().flat_map(move |(q, k)| {
            let deps = g.scripts.get(k).map_or(&[][..], |s| &s.facts.deps);
            let all = deps.iter().enumerate().filter(|(_, d)| !d.to.is_empty());
            all.filter_map(move |(n, d)| {
                crate::work::step(1);
                let (p, from) = (p?, g.projects.get(q)?);
                let mut to =
                    d.to.iter()
                        .filter(|sp| sp.only().is_none() && sp.template().is_none());
                // For sure by one of them, or perhaps.
                let hits = |sp: &&Spread| g.excluded(from, p, sp).is_none();
                let first = to.find(hits)?;
                let sure = |sp: &&Spread| hits(sp) && !g.may_exclude(from, p, sp);
                let by = std::iter::once(first).chain(to).find(sure);
                // One of the others is for it alone, and for sure.
                let own = |sp: &Spread| sp.only().and_then(|path| self.one(g, from, path));
                if by.is_none() && d.to.iter().any(|sp| own(sp) == Some(i)) {
                    return None;
                }
                Some((
                    d,
                    g.scripts.get(k)?.file,
                    k,
                    q,
                    by.or(Some(first)),
                    by.is_none() || self.is_idle(q, k, n, d),
                ))
            })
        });
        let alone = self.alone.get(&i).into_iter().flatten();
        let alone = alone.filter_map(move |&(q, k, n, part)| {
            let s = g.scripts.get(k)?;
            let d = s.facts.deps.get(n)?;
            let open = self.is_idle(q, k, n, d);
            Some((d, s.file, k, q, d.to.get(part), open))
        });
        spread.chain(alone)
    }
}

fn severity_of(code: DiagCode) -> Severity {
    match code {
        DiagCode::UnevaluatedExpression => Severity::Info,
        _ => Severity::Warn,
    }
}

/// What a filter decides is not settled for the artifact either.
fn unsettled(v: Published, filtered: bool) -> Published {
    match filtered && v.form != crate::model::PublishedForm::Unchecked {
        true => Published::unchecked(crate::model::published_why::CONVENTION_PLUGIN, Vec::new()),
        false => v,
    }
}

fn by_whom(p: &Project, row: &Row<'_>) -> joined::By {
    joined::By {
        the_script: row.of_the_script,
        // Little is known of a project without a script, and the build logic is a
        // build of its own.
        is_placed: is_placed(p) && !row.is_of_bare && basename(&p.root) != "buildSrc",
    }
}

/// Whether it is known which project of which build it is.
fn is_placed(p: &Project) -> bool {
    p.placed == Placed::Known && p.others.is_empty()
}

/// The coordinate of a project: the one that it publishes, or one by its path.
fn coordinate_of_project(p: &Project, published: Option<&Coordinate>) -> Coordinate {
    published.cloned().unwrap_or_else(|| {
        let name = format!("{}{}", basename(&p.root), p.path);
        Coordinate::new(Ecosystem::Maven, &name)
    })
}

#[allow(clippy::too_many_arguments)]
fn emit(
    out: &mut Out<'_>,
    g: &Gradle<'_>,
    module: ModuleIdx,
    n: &Notation,
    scope: Scope,
    f: &SourceFile,
    line: u32,
    published: &HashMap<usize, Coordinate>,
    by_coord: &HashMap<Coordinate, ModuleIdx>,
    verdict: Option<Published>,
    use_unknown: bool,
) {
    match n {
        Notation::Coord {
            group,
            artifact,
            version,
            raw,
            coord_reason,
            source,
            ..
        } => {
            let constraint = version.as_ref().map(|v| Constraint {
                raw: v.raw.clone(),
                parsed: v.reason.is_none(),
            });
            let capped = coord_reason
                .iter()
                .chain(version.iter().filter_map(|v| v.reason.as_ref()))
                .any(|r| r.contains(EXPANSION_CAP));
            if capped {
                out.diag(
                    at(f, line),
                    Severity::Warn,
                    DiagCode::DepthCap,
                    format!("{raw}: template expansion hit the work or length cap"),
                );
            }
            if let (Some(v), None) = (version, coord_reason) {
                if let Some(r) = &v.reason {
                    out.diag(
                        at(f, line),
                        Severity::Info,
                        DiagCode::UnevaluatedExpression,
                        format!("{group}:{artifact}: {r}"),
                    );
                }
            }
            let (coordinate, target) = match coord_reason {
                Some(reason) => (
                    if group.is_empty() {
                        Coordinate::new(Ecosystem::Maven, artifact)
                    } else {
                        maven_coord(group, artifact)
                    },
                    Resolution::Unresolved {
                        reason: reason.clone(),
                    },
                ),
                None => {
                    let c = maven_coord(group, artifact);
                    let t = match by_coord.get(&c) {
                        Some(&m) if m != module => Resolution::InternalResolved { module: m },
                        _ => Resolution::Pending,
                    };
                    (c, t)
                }
            };
            let mut d = dep(
                module,
                coordinate,
                raw.clone(),
                constraint,
                scope,
                *source,
                target,
                at(f, line),
            );
            d.published = verdict;
            d.use_unknown = use_unknown;
            out.dependency(d);
        }
        Notation::Project { target, raw, .. } => {
            let (coordinate, resolution) =
                match target.and_then(|t| g.projects.get(t).map(|p| (t, p))) {
                    Some((t, tp)) => {
                        let c = coordinate_of_project(tp, published.get(&t));
                        match tp.module {
                            Some(m) => (c, Resolution::InternalResolved { module: m }),
                            None => (c, Resolution::Pending),
                        }
                    }
                    None => (
                        Coordinate::new(Ecosystem::Maven, raw),
                        Resolution::Unresolved {
                            reason: format!("{raw} matches no project in this build"),
                        },
                    ),
                };
            if matches!(resolution, Resolution::InternalResolved { module: m } if m == module) {
                return;
            }
            let mut d = dep(
                module,
                coordinate,
                raw.clone(),
                None,
                scope,
                DepSource::Declared,
                resolution,
                at(f, line),
            );
            d.published = verdict;
            d.use_unknown = use_unknown;
            out.dependency(d);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::super::normalize_path;
    use super::*;

    fn ids(toks: &[Tok]) -> Vec<&str> {
        toks.iter().map(|t| t.text.as_str()).collect()
    }

    #[test]
    fn lexer_handles_strings_templates_and_comments() {
        let src = "// c\n/* a /* b */ x */ api(\"g:a:${v(\"x\")}\") 'lit$' \"\\$no\" `java-library` 1.2\n";
        let t = lex(src, true, 8);
        assert_eq!(
            ids(&t),
            [
                "api",
                "(",
                "g:a:${v(\"x\")}",
                ")",
                "lit$",
                "\u{E000}no",
                "java-library",
                "1.2"
            ]
        );
        assert!(t[2].interp && !t[4].interp);
        assert_eq!(t[0].line, 2);
        // A value ends before the dot in Kotlin.
        let of = |kotlin| lex("\"$a.b:$c.\"", kotlin, 8)[0].text.clone();
        assert_eq!(
            (of(true), of(false)),
            ("${a}.b:$c.".into(), "$a.b:$c.".into())
        );
        // Groovy does not nest block comments.
        let g = lex("/* a /* b */ x", false, 8);
        assert_eq!(ids(&g), ["x"]);
        // Never panics on truncated input.
        let src = "dependencies { implementation(\"a:b:${x}\") '''q''' \"\"\"r\"\"\" }";
        for i in 0..=src.len() {
            if let Some(s) = src.get(..i) {
                let toks = lex(s, true, 8);
                let _ = scan(&toks, &matching(&toks), true, false, 8);
                let toks = lex(s, false, 8);
                let _ = scan(&toks, &matching(&toks), false, true, 8);
            }
        }
    }

    #[test]
    fn split_notation_respects_templates() {
        assert_eq!(split_notation("g:a:${x:y}"), ["g", "a", "${x:y}"]);
        assert_eq!(split_notation("g:a"), ["g", "a"]);
    }

    #[test]
    fn scope_from_configuration_names() {
        assert_eq!(config_scope("implementation", false, false), Scope::Compile);
        assert_eq!(config_scope("api", false, false), Scope::Compile);
        assert_eq!(
            config_scope("testImplementation", false, false),
            Scope::Test
        );
        assert_eq!(
            config_scope("androidTestImplementation", false, false),
            Scope::Test
        );
        assert_eq!(config_scope("compileOnly", false, false), Scope::Provided);
        assert_eq!(config_scope("runtimeOnly", false, false), Scope::Runtime);
        assert_eq!(config_scope("kapt", false, false), Scope::Build);
        assert_eq!(config_scope("ksp", false, false), Scope::Build);
        assert_eq!(
            config_scope("annotationProcessor", false, false),
            Scope::Build
        );
        assert_eq!(config_scope("classpath", true, false), Scope::Build);
        assert_eq!(config_scope("implementation", false, true), Scope::Test);
        // Legacy and source-set configurations.
        assert_eq!(config_scope("compile", false, false), Scope::Compile);
        assert_eq!(config_scope("testCompile", false, false), Scope::Test);
        assert_eq!(config_scope("commonMainApi", false, false), Scope::Compile);
        assert_eq!(
            config_scope("jvmMainImplementation", false, false),
            Scope::Compile
        );
        assert_eq!(
            config_scope("debugImplementation", false, false),
            Scope::Compile
        );
        assert_eq!(
            config_scope("compileOnlyApi", false, false),
            Scope::Provided
        );
        assert_eq!(
            config_scope("jvmMainCompileOnly", false, false),
            Scope::Provided
        );
        assert_eq!(
            config_scope("providedCompile", false, false),
            Scope::Provided
        );
        assert_eq!(config_scope("runtime", false, false), Scope::Runtime);
        assert_eq!(config_scope("shadow", false, false), Scope::Runtime);
        assert_eq!(config_scope("shadowed", false, false), Scope::Compile);
        assert_eq!(config_scope("optional", false, false), Scope::Optional);
        assert_eq!(config_scope("testFixturesApi", false, false), Scope::Test);
        // Tooling and development-only configurations are never compile.
        for tool in [
            "checkstyle",
            "pmd",
            "spotbugsPlugins",
            "jacocoAgent",
            "detektPlugins",
        ] {
            assert_eq!(
                config_scope(tool, false, false),
                Scope::BuildPlugin,
                "{tool}"
            );
        }
        assert_eq!(
            config_scope("dokkaHtmlPlugin", false, false),
            Scope::BuildPlugin
        );
        assert_eq!(config_scope("developmentOnly", false, false), Scope::Dev);
        assert_eq!(config_scope("jmh", false, false), Scope::Dev);
        assert_eq!(config_scope("jmhImplementation", false, false), Scope::Dev);
        // Configurations defined in build code are not guessed.
        for custom in ["osgiVerification", "openapi", "javaagent", "myHelper"] {
            assert_eq!(config_scope(custom, false, false), Scope::Other, "{custom}");
        }
    }

    #[test]
    fn lockfile_scope_takes_the_strongest_configuration() {
        assert_eq!(
            lock_scope("compileClasspath,testRuntimeClasspath", false),
            Scope::Compile
        );
        assert_eq!(lock_scope("runtimeClasspath", false), Scope::Runtime);
        assert_eq!(
            lock_scope("testCompileClasspath,testRuntimeClasspath", false),
            Scope::Test
        );
        assert_eq!(lock_scope("checkstyle", false), Scope::BuildPlugin);
        assert_eq!(lock_scope("osgiVerification", false), Scope::Other);
        assert_eq!(lock_scope("", false), Scope::Compile);
        assert_eq!(lock_scope("compileClasspath", true), Scope::Build);
    }

    #[test]
    fn script_kinds_from_paths() {
        assert_eq!(script_kind("build.gradle.kts"), Some(ScriptKind::Build));
        assert_eq!(script_kind("a/build.gradle"), Some(ScriptKind::Build));
        assert_eq!(script_kind("settings.gradle"), Some(ScriptKind::Settings));
        assert_eq!(
            script_kind("junit-bom/junit-bom.gradle.kts"),
            Some(ScriptKind::Build)
        );
        assert_eq!(
            script_kind("build-logic/src/main/kotlin/okhttp.base-conventions.gradle.kts"),
            Some(ScriptKind::Convention)
        );
        assert_eq!(
            script_kind("gradle/publish.gradle"),
            Some(ScriptKind::ScriptPlugin)
        );
        assert_eq!(script_kind("x/y.settings.gradle.kts"), None);
        assert_eq!(script_kind("pom.xml"), None);
    }

    #[test]
    fn properties_parse() {
        let p = parse_properties("# c\nGROUP=com.x\nVERSION_NAME : 1.0\nlong=a\\\n  b\n!bang\n");
        assert_eq!(p.get("GROUP").map(String::as_str), Some("com.x"));
        assert_eq!(p.get("VERSION_NAME").map(String::as_str), Some("1.0"));
        assert_eq!(p.get("long").map(String::as_str), Some("ab"));
        assert_eq!(p.len(), 3);
    }

    #[test]
    fn normalize_helpers() {
        assert_eq!(normalize_path("a/./b/../c").as_deref(), Some("a/c"));
        assert_eq!(normalize_path("../x"), None);
        assert_eq!(
            loose("mockwebserver3-junit5"),
            loose("mockwebserver3Junit5")
        );
        assert_eq!(alias_key("okhttp-client"), alias_key("okhttp.client"));
        assert_eq!(alias_key("kotlin_stdLib"), "kotlin.stdlib");
    }
}
