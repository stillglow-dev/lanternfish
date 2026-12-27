//! The statements and expressions of a settings script, as far as they are of
//! a known form.
//!
//! [`parsed`] knows a closed list of statements and expressions, those of
//! [`Stmt`] and [`Expr`]. A statement in which one token is of no form that is
//! listed is [`Stmt::Unread`] as a whole: all that is kept of it are the words
//! in it, by which `gradle_unroll.rs` finds what it can change. Nothing is
//! passed over.

use std::rc::Rc;

use super::gradle::{ESCAPED_DOLLAR, Kind, NO_MATCH, Tok, lex, logical_end, matching};

/// How deep blocks, brackets and texts stand in one another.
const MAX_NEST: usize = 48;

/// How far the parameters of a closure and the types of a call are looked for.
const NEAR: usize = 96;

/// Some statements, in their order.
pub(super) type Block = Rc<Vec<Stmt>>;

#[derive(Debug, Clone)]
pub(super) enum Stmt {
    Expr(Expr),
    /// `def x = 1`, `val x by y`, `def (a, b) = x`.
    Let {
        names: Vec<String>,
        /// The names are for the parts of the value.
        apart: bool,
        value: Option<Expr>,
    },
    /// `a.b = c`, `a += b`.
    Set {
        to: Expr,
        op: Option<char>,
        value: Expr,
    },
    If(Expr, Block, Option<Block>),
    For {
        names: Vec<String>,
        /// The names are for the parts of an element.
        apart: bool,
        of: Expr,
        body: Block,
    },
    Leave(Leave, Option<Expr>),
    Function(Rc<Function>),
    /// Each of these may be run, any number of times.
    Sometimes(Parts, Vec<Block>),
    /// It says nothing: `import x`.
    Nothing,
    /// A class, which does something only where it is named.
    Class(String, Words),
    Unread(Words),
}

/// What the parts are of that may be run.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Parts {
    /// `while`, `do`
    Loop,
    Switch,
    When,
    Try,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum Leave {
    /// `return`, `return@each`
    Return(Option<String>),
    Break,
    Continue,
    Throw,
}

/// The words of something that is not read, those in its texts too.
#[derive(Debug, Clone, Default)]
pub(super) struct Words(pub Vec<String>);

/// A function or a closure.
#[derive(Debug, Clone)]
pub(super) struct Function {
    pub name: String,
    /// It has the names around it and may have an `it`.
    pub closure: bool,
    /// `None`: a closure that says none, and has `it`.
    pub params: Option<Vec<Param>>,
    /// The type that it extends: `fun Settings.f()`.
    pub extends: bool,
    pub body: Block,
    /// Its body is an expression, whose value it gives back.
    pub short: bool,
    /// `val x get() = y`
    pub getter: bool,
}

#[derive(Debug, Clone)]
pub(super) struct Param {
    /// Several for `(a, b)`.
    pub names: Vec<String>,
    pub apart: bool,
    pub default: Option<Expr>,
    /// `vararg x`, `String... x`
    pub rest: bool,
}

#[derive(Debug, Clone)]
pub(super) struct Arg {
    pub name: Option<String>,
    /// `*x`
    pub spread: bool,
    pub value: Expr,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Dot {
    Plain,
    /// `?.`
    Safe,
    /// `*.`
    Each,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Op {
    And,
    Or,
    Is,
    IsNot,
    In,
    NotIn,
    Plus,
    Minus,
    /// `<<`
    Push,
    /// `a to b`
    To,
    /// `..`
    Range,
    /// `?:`
    Else,
    /// One that only reads, and whose value is not worked out: `<`, `=~`.
    Reads,
}

#[derive(Debug, Clone)]
pub(super) enum Piece {
    Text(String),
    Of(Expr),
}

#[derive(Debug, Clone)]
pub(super) enum Expr {
    /// A text, and whether values are filled in.
    Text(Vec<Piece>, bool),
    Number(i64),
    Flag(bool),
    Null,
    Name(String),
    List(Vec<Arg>),
    Map(Vec<(Expr, Expr)>),
    Closure(Rc<Function>),
    Member(Box<Expr>, Dot, String),
    /// `f(x)`, `a.f(x) { ... }`: a closure is the last argument.
    Call(Option<(Box<Expr>, Dot)>, String, Vec<Arg>),
    /// `f(x)(y)`
    Invoke(Box<Expr>, Vec<Arg>),
    Index(Box<Expr>, Vec<Expr>),
    Not(Box<Expr>),
    Two(Op, Box<Expr>, Box<Expr>),
    /// `a ? b : c`, `if (a) b else c`
    Choice(Box<Expr>, Box<Expr>, Box<Expr>),
    As(Box<Expr>, String),
    New(String, Vec<Arg>),
    /// `::f`, `this.&f`
    Handle(String),
    /// `x::f`
    HandleOf(Box<Expr>, String),
    /// `if`, `when` and `try` have a value in Kotlin, and so has an assignment
    /// in Groovy.
    Do(Rc<Stmt>),
    /// Of a form that is known to change nothing itself, with what is in it.
    Of(Vec<Expr>),
    /// What a text is filled in with that is of no known form.
    Unread(Words),
}

/// The statements of a script.
pub(super) fn parsed(toks: &[Tok], kotlin: bool) -> Block {
    let joined = (!kotlin).then(|| one_line(toks)).flatten();
    let toks = joined.as_deref().unwrap_or(toks);
    let m = matching(toks);
    let mut reader = Reader {
        toks,
        m: &m,
        kotlin,
        depth: 0,
        end: toks.len(),
        branches: false,
    };
    Rc::new(reader.statements(0, toks.len()))
}

/// `toks` with the lines as one that a `\` joins. `None`: there are none.
fn one_line(toks: &[Tok]) -> Option<Vec<Tok>> {
    let joins = |k: usize| {
        let next = toks.get(k + 1).map(|t| t.line);
        toks[k].is_p('\\') && next.is_some_and(|line| line > toks[k].line)
    };
    if !(0..toks.len()).any(joins) {
        return None;
    }
    let mut out = Vec::with_capacity(toks.len());
    let mut less = 0;
    for (k, t) in toks.iter().enumerate() {
        if joins(k) {
            less += toks.get(k + 1).map_or(0, |next| next.line - t.line);
            continue;
        }
        let line = t.line - less;
        out.push(Tok { line, ..t.clone() });
    }
    Some(out)
}

struct Reader<'t> {
    toks: &'t [Tok],
    m: &'t [usize],
    kotlin: bool,
    depth: usize,
    /// Where the block ends that is read.
    end: usize,
    /// It is one of the branches of `when` that is read, and no block in it.
    branches: bool,
}

/// What is read and where it ends. `None`: it is of no form that is known.
type Read<T> = Option<(T, usize)>;

/// Calls whose type counts, and the name of the argument that has it.
const TYPED: &[&str] = &["the", "configure"];
pub(super) const TYPE: &str = "<type>";

const PRIMITIVES: &[&str] = &["boolean", "int", "long", "double", "float", "char", "byte"];

/// Words before a declaration that make no difference to it.
const HOW: &[&str] = &[
    "private",
    "public",
    "protected",
    "static",
    "internal",
    "inline",
    "final",
    "const",
    "lateinit",
];

/// Words that no name is.
const KEYWORDS: &[&str] = &[
    "if",
    "else",
    "for",
    "while",
    "do",
    "when",
    "switch",
    "case",
    "default",
    "try",
    "catch",
    "finally",
    "return",
    "break",
    "continue",
    "throw",
    "def",
    "val",
    "var",
    "fun",
    "class",
    "interface",
    "enum",
    "trait",
    "object",
    "import",
    "package",
    "new",
    "in",
    "as",
    "instanceof",
    "is",
    "typealias",
    "abstract",
    "synchronized",
    "assert",
    "super",
];

/// Whether a word is one of the language, where a name can stand too.
fn is_keyword(t: &Tok, kotlin: bool) -> bool {
    let other: &[&str] = if kotlin {
        &[
            "new",
            "def",
            "switch",
            "case",
            "default",
            "assert",
            "instanceof",
            "enum",
            "trait",
            "synchronized",
            "final",
            "abstract",
            "catch",
            "finally",
            "import",
        ]
    } else {
        &["val", "var", "fun", "when", "object", "is", "typealias"]
    };
    KEYWORDS.contains(&t.text.as_str()) && !other.contains(&t.text.as_str())
}

/// The words of `toks`, those in texts too.
pub(super) fn words(toks: &[Tok]) -> Words {
    let mut out = Vec::new();
    for t in toks {
        if t.kind == Kind::Ident {
            out.push(t.text.clone());
        } else if t.interp && t.text.contains('$') {
            let word = |c: char| c.is_alphanumeric() || c == '_';
            let all = t.text.split(|c| !word(c)).filter(|w| !w.is_empty());
            out.extend(all.map(str::to_string));
        }
    }
    Words(out)
}

impl Reader<'_> {
    fn tok(&self, k: usize) -> Option<&Tok> {
        self.toks.get(k).filter(|_| k < self.end)
    }

    fn is(&self, k: usize, c: char) -> bool {
        self.tok(k).is_some_and(|t| t.is_p(c))
    }

    fn word(&self, k: usize) -> Option<&str> {
        self.tok(k)
            .filter(|t| t.kind == Kind::Ident)
            .map(|t| t.text.as_str())
    }

    fn is_word(&self, k: usize, word: &str) -> bool {
        self.tok(k).is_some_and(|t| t.is_id(word))
    }

    fn close(&self, k: usize) -> Option<usize> {
        self.m
            .get(k)
            .copied()
            .filter(|c| *c != NO_MATCH && *c > k && *c < self.end)
    }

    /// Whether the token at `k` is on the line of the one before it.
    fn same_line(&self, k: usize) -> bool {
        let line = |k: usize| self.toks.get(k).map(|t| t.line);
        k > 0 && k < self.end && line(k) == line(k - 1)
    }

    /// The operator at `k`, by its characters, where they stand together.
    fn op(&self, k: usize, op: &str) -> bool {
        op.chars().enumerate().all(|(i, c)| self.is(k + i, c))
    }

    /// Whether a statement can end before the token at `k`.
    fn ends(&self, k: usize) -> bool {
        k >= self.end || self.is(k, ';') || self.is(k, '}') || !self.same_line(k)
    }

    /// Whether the token at `k`, which is on a line of its own, goes on with
    /// what is before it.
    fn goes_on(&self, k: usize) -> bool {
        let first = [
            '.', '?', ':', '&', '|', '=', '<', '>', '*', '/', '%', '^', ',', ')', ']',
        ];
        let of_a_branch = |w: &str| self.branches && ["in", "is"].contains(&w);
        if self
            .word(k + usize::from(self.is(k, '!')))
            .is_some_and(of_a_branch)
        {
            return false;
        }
        first.iter().any(|c| self.is(k, *c))
            || self.op(k, "!=")
            || (self.is(k, '!') && self.word(k + 1).is_some_and(|w| ["in", "is"].contains(&w)))
            || (self.word(k)).is_some_and(|w| ["as", "in", "instanceof", "to", "is"].contains(&w))
    }

    // -------------------------------------------------------- statements

    fn statements(&mut self, a: usize, b: usize) -> Vec<Stmt> {
        let mut out = Vec::new();
        let around = std::mem::replace(&mut self.end, b);
        let branches = std::mem::replace(&mut self.branches, false);
        let mut k = a;
        while k < b {
            if self.is(k, ';') {
                k += 1;
                continue;
            }
            let read = if self.depth < MAX_NEST {
                self.statement(k)
            } else {
                None
            };
            // Nothing stands between it and the next one.
            let read = read.filter(|(_, end)| {
                *end > k && self.ends(*end) && !self.is(*end, '}') && !self.goes_on(*end)
            });
            let (one, end) = read.unwrap_or_else(|| {
                let end = self.end_of(k);
                (Stmt::Unread(words(&self.toks[k..end])), end)
            });
            out.push(one);
            k = end;
        }
        self.end = around;
        self.branches = branches;
        out
    }

    /// Where a statement at `k` ends that is not read.
    fn end_of(&self, k: usize) -> usize {
        let mut end = logical_end(self.toks, self.m, k, false).max(k + 1);
        while end < self.end && !self.is(end, ';') && self.goes_on(end) {
            end = logical_end(self.toks, self.m, end, false).max(end + 1);
        }
        // Brackets that nothing closes, or that nothing opens.
        if self.is(end, '}') || self.depth >= MAX_NEST {
            return self.end;
        }
        end.min(self.end)
    }

    /// The block or the one statement at `k`.
    fn body(&mut self, k: usize) -> Read<Block> {
        if self.is(k, '{') {
            let end = self.close(k)?;
            return Some((self.block(k + 1, end), end + 1));
        }
        self.depth += 1;
        let read = self.statement(k).filter(|(_, end)| {
            self.is_word(*end, "else") || (self.ends(*end) && !self.goes_on(*end))
        });
        self.depth -= 1;
        // `else` belongs to the `if` before it.
        let (one, end) = read?;
        Some((Rc::new(vec![one]), end))
    }

    fn block(&mut self, a: usize, b: usize) -> Block {
        self.depth += 1;
        let out = self.statements(a, b);
        self.depth -= 1;
        Rc::new(out)
    }

    fn statement(&mut self, k: usize) -> Read<Stmt> {
        let t = self.tok(k)?;
        if self.is(k, '@') {
            // `@file:Suppress("x")`, `@Suppress("x")`. Others, as `@Field`,
            // change what is behind them.
            let at = k + 1 + 2 * usize::from(self.is_word(k + 1, "file") && self.is(k + 2, ':'));
            let known = ["Suppress", "SuppressWarnings", "Incubating"];
            let mut end = self
                .word(at)
                .filter(|w| known.contains(w))
                .map(|_| at + 1)?;
            if self.is(end, '(') && self.same_line(end) {
                end = self.close(end)? + 1;
            }
            return if self.ends(end) {
                Some((Stmt::Nothing, end))
            } else {
                self.statement(end)
            };
        }
        if t.kind == Kind::Ident {
            match t.text.as_str() {
                "import" | "package" => {
                    let mut end = k + 1;
                    while self.same_line(end) && !self.is(end, ';') {
                        end += 1;
                    }
                    return Some((Stmt::Nothing, end));
                }
                "if" => return self.condition(k),
                "for" => return self.for_loop(k),
                "while" => {
                    let (cond, end) = self.group(k + 1)?;
                    let (body, end) = self.body(end)?;
                    let cond = Rc::new(vec![Stmt::Expr(cond)]);
                    return Some((Stmt::Sometimes(Parts::Loop, vec![cond, body]), end));
                }
                "do" if self.is(k + 1, '{') => {
                    let (body, end) = self.body(k + 1)?;
                    if !self.is_word(end, "while") {
                        return None;
                    }
                    let (cond, end) = self.group(end + 1)?;
                    let cond = Rc::new(vec![Stmt::Expr(cond)]);
                    return Some((Stmt::Sometimes(Parts::Loop, vec![body, cond]), end));
                }
                "try" if self.is(k + 1, '{') => return self.attempt(k),
                "switch" if !self.kotlin => return self.switch(k),
                "when" if self.kotlin => return self.when(k),
                "return" => {
                    let mut at = k + 1;
                    let mut label = None;
                    if self.is(at, '@') && self.same_line(at) {
                        label = Some(self.word(at + 1)?.to_string());
                        at += 2;
                    }
                    let how = Leave::Return(label);
                    if self.ends(at) || self.is_word(at, "else") {
                        return Some((Stmt::Leave(how, None), at));
                    }
                    let (value, end) = self.expr(at)?;
                    return Some((Stmt::Leave(how, Some(value)), end));
                }
                "break" | "continue" => {
                    let end = k + 1;
                    let alone = self.ends(end) || self.is_word(end, "else");
                    let how = if t.text == "break" {
                        Leave::Break
                    } else {
                        Leave::Continue
                    };
                    return alone.then_some((Stmt::Leave(how, None), end));
                }
                "assert" if !self.kotlin => {
                    let (cond, mut end) = self.expr(k + 1)?;
                    let mut all = vec![cond];
                    if self.is(end, ':') {
                        let (text, last) = self.expr(end + 1)?;
                        all.push(text);
                        end = last;
                    }
                    return Some((Stmt::Expr(Expr::Of(all)), end));
                }
                "throw" => {
                    let (value, end) = self.expr(k + 1)?;
                    return Some((Stmt::Leave(Leave::Throw, Some(value)), end));
                }
                _ => {}
            }
            if let Some(found) = self.declaration(k) {
                return found;
            }
        }
        let (to, end) = self.expr(k)?;
        // `a = b`, `a += b`
        let op = ['+', '-', '*', '/', '%']
            .into_iter()
            .find(|c| self.is(end, *c) && self.is(end + 1, '='));
        let eq = end + usize::from(op.is_some());
        if self.is(eq, '=') && !self.is(eq + 1, '=') && !self.is(eq + 1, '~') {
            let is_place = matches!(to, Expr::Name(_) | Expr::Member(..) | Expr::Index(..));
            if !is_place {
                return None;
            }
            let (value, end) = self.command(eq + 1)?;
            return Some((Stmt::Set { to, op, value }, end));
        }
        let (e, end) = self.command_of(to, end)?;
        // A block by itself, or a closure for the call on the line before.
        if matches!(e, Expr::Closure(_)) {
            return None;
        }
        Some((Stmt::Expr(e), end))
    }

    fn condition(&mut self, k: usize) -> Read<Stmt> {
        let (cond, end) = self.group(k + 1)?;
        let (then, end) = self.body(end)?;
        // `if (x) a; else b`
        let at = end + usize::from(self.is(end, ';') && self.is_word(end + 1, "else"));
        if !self.is_word(at, "else") {
            return Some((Stmt::If(cond, then, None), end));
        }
        let (other, end) = self.body(at + 1)?;
        Some((Stmt::If(cond, then, Some(other)), end))
    }

    /// The expression in the brackets that open at `k`.
    fn group(&mut self, k: usize) -> Read<Expr> {
        if !self.is(k, '(') {
            return None;
        }
        let close = self.close(k)?;
        let (e, end) = self.whole(k + 1, close)?;
        Some((e, end + 1))
    }

    /// The expression that all of `toks[a..b]` is.
    fn whole(&mut self, a: usize, b: usize) -> Read<Expr> {
        let around = std::mem::replace(&mut self.end, b);
        let read = self.expr(a);
        self.end = around;
        read.filter(|(_, end)| *end == b)
    }

    fn for_loop(&mut self, k: usize) -> Read<Stmt> {
        if !self.is(k + 1, '(') {
            return None;
        }
        let close = self.close(k + 1)?;
        let mut at = k + 2;
        let mut names = Vec::new();
        let mut apart = false;
        if self.is(at, '(') {
            let end = self.close(at)?;
            (names, apart) = (self.names(at + 1, end)?, true);
            at = end + 1;
        } else if self.kotlin {
            names.push(self.word(at)?.to_string());
            at += 1;
            if self.is(at, ':') {
                at = self.a_type(at + 1)?;
            }
        } else {
            while self
                .word(at)
                .is_some_and(|w| ["final", "def", "var"].contains(&w))
            {
                at += 1;
            }
            // `String x`
            if !(self.is_word(at + 1, "in") || self.is(at + 1, ':')) {
                at = self.a_type(at)?;
            }
            names.push(self.word(at)?.to_string());
            at += 1;
        }
        if !(self.is_word(at, "in") || (!self.kotlin && self.is(at, ':'))) {
            return None;
        }
        let (of, _) = self.whole(at + 1, close)?;
        let (body, end) = self.body(close + 1)?;
        let one = Stmt::For {
            names,
            apart,
            of,
            body,
        };
        Some((one, end))
    }

    /// `try { } catch (e) { } finally { }`
    fn attempt(&mut self, k: usize) -> Read<Stmt> {
        let (body, mut end) = self.body(k + 1)?;
        // Any statement of it can be the last one.
        let mut parts: Vec<Block> = body.iter().map(|s| Rc::new(vec![s.clone()])).collect();
        while self.is_word(end, "catch") && self.is(end + 1, '(') {
            let close = self.close(end + 1)?;
            let (body, next) = self.body(close + 1)?;
            parts.push(body);
            end = next;
        }
        if self.is_word(end, "finally") {
            let (body, next) = self.body(end + 1)?;
            parts.push(body);
            end = next;
        }
        Some((Stmt::Sometimes(Parts::Try, parts), end))
    }

    fn switch(&mut self, k: usize) -> Read<Stmt> {
        let (on, open) = self.group(k + 1)?;
        if !self.is(open, '{') {
            return None;
        }
        let close = self.close(open)?;
        let mut parts = vec![Rc::new(vec![Stmt::Expr(on)])];
        let mut at = open + 1;
        while at < close {
            let is_case = self.is_word(at, "case");
            if !is_case && !(self.is_word(at, "default") && self.is(at + 1, ':')) {
                return None;
            }
            let colon = self.next_at(at + 1, close, |r, k| r.is(k, ':'))?;
            if is_case {
                let (case, _) = self.whole(at + 1, colon)?;
                parts.push(Rc::new(vec![Stmt::Expr(case)]));
            }
            let next = self.next_at(colon + 1, close, |r, k| {
                r.is_word(k, "case") || (r.is_word(k, "default") && r.is(k + 1, ':'))
            });
            let next = next.unwrap_or(close);
            parts.push(self.block(colon + 1, next));
            at = next;
        }
        Some((Stmt::Sometimes(Parts::Switch, parts), close + 1))
    }

    fn when(&mut self, k: usize) -> Read<Stmt> {
        let mut parts = Vec::new();
        let mut open = k + 1;
        if self.is(open, '(') {
            let close = self.close(open)?;
            // `when (val x = y)` is not read.
            let (on, _) = self.whole(open + 1, close)?;
            parts.push(Rc::new(vec![Stmt::Expr(on)]));
            open = close + 1;
        }
        if !self.is(open, '{') {
            return None;
        }
        let close = self.close(open)?;
        let mut at = open + 1;
        while at < close {
            if self.is(at, ';') {
                at += 1;
                continue;
            }
            let arrow = self.next_at(at, close, |r, k| r.op(k, "->"))?;
            let mut from = at;
            while from < arrow {
                let to = self
                    .next_at(from, arrow, |r, k| r.is(k, ','))
                    .unwrap_or(arrow);
                // `in x`, `!in x`, `is X`
                let not = usize::from(self.is(from, '!'));
                let is = self.is_word(from + not, "is");
                let within = self.is_word(from + not, "in");
                if !(is || self.is_word(from, "else") && to == from + 1) {
                    let from = if within { from + not + 1 } else { from };
                    let (asked, _) = self.whole(from, to)?;
                    parts.push(Rc::new(vec![Stmt::Expr(asked)]));
                }
                from = to + 1;
            }
            // The next branch can start with `is` or `in`.
            let around = std::mem::replace(&mut self.branches, true);
            let read = self.body(arrow + 2);
            self.branches = around;
            let (body, end) = read?;
            parts.push(body);
            at = end;
        }
        Some((Stmt::Sometimes(Parts::When, parts), close + 1))
    }

    /// The first token from `a` on, outside of brackets, that `is` holds of.
    fn next_at(&self, a: usize, b: usize, is: impl Fn(&Self, usize) -> bool) -> Option<usize> {
        let mut k = a;
        while k < b {
            if is(self, k) {
                return Some(k);
            }
            let open = ['(', '[', '{'].iter().any(|c| self.is(k, *c));
            k = if open { self.close(k)? + 1 } else { k + 1 };
        }
        None
    }

    /// Names with commas between them, and their types.
    fn names(&self, a: usize, b: usize) -> Option<Vec<String>> {
        let mut out = Vec::new();
        let mut k = a;
        while k < b {
            if !self.kotlin && self.word(k + 1).is_some() {
                k += 1;
            }
            out.push(self.word(k)?.to_string());
            k += 1;
            if self.kotlin && self.is(k, ':') {
                k = self.a_type(k + 1)?;
            }
            if k < b && !self.is(k, ',') {
                return None;
            }
            k += 1;
        }
        Some(out)
    }

    /// Where the type ends that starts at `k`: `List<String>`, `a.B`, `X[]`,
    /// `String?`, and in Kotlin `(String, Int) -> Unit`.
    fn a_type(&self, k: usize) -> Option<usize> {
        if self.kotlin && self.is(k, '(') {
            let close = self.close(k).filter(|close| *close < k + NEAR)?;
            let mut at = k + 1;
            while at < close {
                // One can have a name.
                let named = self.word(at).is_some() && self.is(at + 1, ':');
                at = self
                    .word(at + 2 * usize::from(named))
                    .and_then(|_| self.a_type(at + 2 * usize::from(named)))?;
                at += usize::from(at < close && self.is(at, ','));
            }
            return self.op(close + 1, "->").then(|| self.a_type(close + 3))?;
        }
        self.word(k)?;
        let mut k = k + 1;
        while self.is(k, '.') && self.word(k + 1).is_some() {
            k += 2;
        }
        if self.is(k, '<') {
            k = self.types(k)?;
        }
        loop {
            if self.is(k, '[') && self.is(k + 1, ']') {
                k += 2;
            } else if self.kotlin && self.is(k, '?') {
                k += 1;
            } else {
                return Some(k);
            }
        }
    }

    /// Where the `<...>` ends that opens at `k`.
    fn types(&self, k: usize) -> Option<usize> {
        let mut depth = 0usize;
        for at in k..(k + NEAR).min(self.end) {
            if self.is(at, '<') {
                depth += 1;
            } else if self.is(at, '>') {
                depth -= 1;
                if depth == 0 {
                    return Some(at + 1);
                }
            } else if self.word(at).is_none()
                && !['.', ',', '?', '*', '[', ']']
                    .iter()
                    .any(|c| self.is(at, *c))
            {
                return None;
            }
        }
        None
    }

    // ------------------------------------------------------ declarations

    /// The variable or the function that is declared at `k`. `Some(None)`: in
    /// a way that is not known.
    fn declaration(&mut self, k: usize) -> Option<Read<Stmt>> {
        let mut at = k;
        while self.word(at).is_some_and(|w| HOW.contains(&w)) && self.word(at + 1).is_some() {
            at += 1;
        }
        let first = self.word(at)?.to_string();
        // `abstract class X {`
        const OF_A_CLASS: &[&str] = &[
            "abstract", "data", "sealed", "open", "static", "private", "internal",
        ];
        const CLASSES: &[&str] = &["class", "interface", "enum", "trait", "object"];
        let mut class = at;
        while self.word(class).is_some_and(|w| OF_A_CLASS.contains(&w)) {
            class += 1;
        }
        if self.word(class).is_some_and(|w| CLASSES.contains(&w))
            && self.word(class + 1).is_some()
            && self.same_line(class + 1)
        {
            return Some(self.class(class));
        }
        const OTHERS: &[&str] = &[
            "typealias",
            "operator",
            "infix",
            "suspend",
            "tailrec",
            "open",
        ];
        if OTHERS.contains(&first.as_str()) && self.word(at + 1).is_some() && self.same_line(at + 1)
        {
            return Some(None);
        }
        if self.kotlin {
            return match first.as_str() {
                "val" | "var" => Some(self.getter(at + 1).or_else(|| self.variable(at + 1))),
                "fun" => Some(self.function(at + 1)),
                _ if at > k => Some(None),
                _ => None,
            };
        }
        // `def x`, `String x`, `List<String> x`, `def f(a) {`
        let mut name = at + 1;
        if first != "def" && first != "var" {
            let mut last = at;
            while self.is(last + 1, '.') && self.word(last + 2).is_some() {
                last += 2;
            }
            let of_a_type = (self.word(last)).is_some_and(|w| w.starts_with(char::is_uppercase))
                || PRIMITIVES.contains(&first.as_str())
                || first == "void";
            name = match self.a_type(at).filter(|_| of_a_type) {
                Some(name) => name,
                None if at > k => return Some(None),
                // `foo x = 1` is one too.
                None if self.word(at + 1).is_some() && self.is(at + 2, '=') => {
                    return (!self.is(at + 3, '=')).then_some(None);
                }
                None => return None,
            };
        } else if self.is(name, '(') {
            return Some(self.variable(name));
        } else if let Some(end) = self.a_type(name).filter(|end| self.word(*end).is_some()) {
            // `def String x`
            name = end;
        }
        let is_name =
            self.word(name).is_some() || self.tok(name).is_some_and(|t| t.kind == Kind::Str);
        if !is_name || !self.same_line(name) || self.is_word(name, "in") {
            return if first == "def" || at > k {
                Some(None)
            } else {
                None
            };
        }
        if ["as", "instanceof"].iter().any(|w| self.is_word(name, w)) {
            return None;
        }
        if self.is(name + 1, '(') && self.same_line(name + 1) {
            return Some(self.function(name));
        }
        Some(self.variable(name))
    }

    /// The class whose `class` is at `k`.
    fn class(&mut self, k: usize) -> Read<Stmt> {
        let open = self.next_at(k, self.end, |r, k| r.is(k, '{') || r.is(k, ';'));
        let open = open.filter(|open| self.is(*open, '{'))?;
        let end = self.close(open)? + 1;
        // Without a body it can end anywhere before the next block.
        let head = (k + 1..=open).all(|k| self.same_line(k) || self.is(k - 1, ','));
        let name = self.word(k + 1)?.to_string();
        head.then(|| (Stmt::Class(name, words(&self.toks[k..end])), end))
    }

    /// `val x: T get() = y`, `val Settings.x: T get() { ... }`: the name is at
    /// `k`. It is worked out where it is named.
    fn getter(&mut self, k: usize) -> Read<Stmt> {
        let mut at = self.a_type(k)?;
        let name = self.word(at - 1)?.to_string();
        let extends = at > k + 1;
        if self.is(at, ':') {
            at = self.a_type(at + 1)?;
        }
        if !self.is_word(at, "get") || !self.is(at + 1, '(') {
            return None;
        }
        at = self.close(at + 1)? + 1;
        if self.is(at, ':') {
            at = self.a_type(at + 1)?;
        }
        let short = self.is(at, '=');
        let (body, end) = if short {
            let (value, end) = self.expr(at + 1)?;
            (Rc::new(vec![Stmt::Expr(value)]), end)
        } else if self.is(at, '{') {
            self.body(at)?
        } else {
            return None;
        };
        let of = Function {
            name,
            closure: false,
            params: Some(Vec::new()),
            extends,
            body,
            short,
            getter: true,
        };
        Some((Stmt::Function(Rc::new(of)), end))
    }

    /// The variable whose name is at `k`.
    fn variable(&mut self, k: usize) -> Read<Stmt> {
        let mut names = Vec::new();
        let mut at = k + 1;
        let apart = self.is(k, '(');
        if apart {
            let end = self.close(k)?;
            names = self.names(k + 1, end)?;
            at = end + 1;
        } else {
            names.push(self.word(k)?.to_string());
        }
        if self.kotlin && self.is(at, ':') {
            at = self.a_type(at + 1)?;
        }
        let one = |value| Stmt::Let {
            names,
            apart,
            value,
        };
        if self.is(at, '=') && !self.is(at + 1, '=') {
            let (value, end) = self.command(at + 1)?;
            return Some((one(Some(value)), end));
        }
        if self.kotlin && self.is_word(at, "by") {
            // Whatever gives it its value.
            let (by, end) = self.expr(at + 1)?;
            return Some((one(Some(Expr::Of(vec![by]))), end));
        }
        (self.ends(at) && !self.goes_on(at)).then(|| (one(None), at))
    }

    /// The function whose name is at `k`, or its types in Kotlin.
    fn function(&mut self, k: usize) -> Read<Stmt> {
        let mut at = k;
        if self.is(at, '<') {
            at = self.types(at)?;
        }
        let mut extends = false;
        if self.kotlin {
            let end = self.a_type(at)?;
            // `Project.f`: the name is the last part.
            if self.is(end, '.') && self.word(end + 1).is_some() {
                (extends, at) = (true, end + 1);
            } else if end > at + 1 && self.is(end, '(') {
                (extends, at) = (true, end - 1);
            }
        }
        let name = self.tok(at)?.text.clone();
        let open = at + 1;
        if !self.is(open, '(') {
            return None;
        }
        let close = self.close(open)?;
        let params = self.params(open + 1, close)?;
        let mut at = close + 1;
        if self.kotlin && self.is(at, ':') {
            at = self.a_type(at + 1)?;
        }
        let short = self.kotlin && self.is(at, '=');
        let (body, end) = if short {
            let (value, end) = self.expr(at + 1)?;
            (Rc::new(vec![Stmt::Expr(value)]), end)
        } else if self.is(at, '{') {
            self.body(at)?
        } else {
            return None;
        };
        let of = Function {
            name,
            closure: false,
            params: Some(params),
            extends,
            body,
            short,
            getter: false,
        };
        Some((Stmt::Function(Rc::new(of)), end))
    }

    /// The parameters that all of `toks[a..b]` are.
    fn params(&mut self, a: usize, b: usize) -> Option<Vec<Param>> {
        let mut out = Vec::new();
        let mut k = a;
        while k < b {
            let mut one = Param {
                names: Vec::new(),
                apart: false,
                default: None,
                rest: false,
            };
            if self.is(k, '(') {
                let end = self.close(k)?;
                (one.names, one.apart) = (self.names(k + 1, end)?, true);
                k = end + 1;
            } else if self.kotlin {
                if self.is_word(k, "vararg") {
                    one.rest = true;
                    k += 1;
                }
                one.names.push(self.word(k)?.to_string());
                k += 1;
            } else {
                while self.word(k).is_some_and(|w| ["final", "def"].contains(&w)) {
                    k += 1;
                }
                let ends = |k: usize| k >= b || self.is(k, ',') || self.is(k, '=');
                if !ends(k + 1) {
                    k = self.a_type(k)?;
                    if self.op(k, "...") {
                        one.rest = true;
                        k += 3;
                    }
                }
                one.names.push(self.word(k)?.to_string());
                k += 1;
            }
            if self.kotlin && self.is(k, ':') {
                // `f: (String) -> Unit`, `f: Project.() -> Unit`
                let ends = |r: &Self, k: usize| r.is(k, ',') || r.is(k, '=');
                let whole = self
                    .a_type(k + 1)
                    .filter(|end| *end >= b || ends(self, *end));
                k = whole.or_else(|| self.next_at(k + 1, b, ends)).unwrap_or(b);
            }
            if self.is(k, '=') && k < b {
                let end = self.next_at(k + 1, b, |r, k| r.is(k, ',')).unwrap_or(b);
                one.default = Some(self.whole(k + 1, end)?.0);
                k = end;
            }
            if k < b && !self.is(k, ',') {
                return None;
            }
            out.push(one);
            k += 1;
        }
        Some(out)
    }

    /// The closure whose block opens at `k`.
    fn closure(&mut self, k: usize) -> Read<Expr> {
        let close = self.close(k)?;
        let mut from = k + 1;
        let mut params = None;
        if let Some(arrow) = self.arrow(k + 1, close) {
            params = Some(self.params(k + 1, arrow)?);
            from = arrow + 2;
        }
        let of = Function {
            name: String::new(),
            closure: true,
            params,
            extends: false,
            body: self.block(from, close),
            short: false,
            getter: false,
        };
        Some((Expr::Closure(Rc::new(of)), close + 1))
    }

    /// Where the `->` stands behind the parameters of a closure.
    fn arrow(&self, a: usize, b: usize) -> Option<usize> {
        const AMONG: &[char] = &[',', ':', '<', '>', '?', '.', '(', ')', '[', ']', '=', '*'];
        for k in a..b.min(a + NEAR) {
            if self.op(k, "->") {
                return Some(k);
            }
            let t = self.tok(k)?;
            let may = t.kind != Kind::Punct || AMONG.iter().any(|c| t.is_p(*c));
            if !may
                || is_keyword(t, self.kotlin)
                    && t.kind == Kind::Ident
                    && !["def", "final"].contains(&t.text.as_str())
            {
                return None;
            }
        }
        None
    }

    // ------------------------------------------------------- expressions

    /// An expression, or a call without brackets: `x = file "a"`.
    fn command(&mut self, k: usize) -> Read<Expr> {
        let (e, end) = self.expr(k)?;
        self.command_of(e, end)
    }

    /// The call without brackets that `e` starts, whose arguments are at
    /// `end`. Where there are none it is `e`.
    fn command_of(&mut self, e: Expr, end: usize) -> Read<Expr> {
        let (mut e, mut end) = (e, end);
        while !self.ends(end) && !self.kotlin {
            let Some(t) = self.tok(end) else {
                break;
            };
            if t.is_id("else") {
                break;
            }
            let starts = matches!(t.kind, Kind::Str | Kind::Num)
                || (t.kind == Kind::Ident && (!is_keyword(t, false) || t.is_id("new")));
            if !starts {
                return None;
            }
            // `id "x" version "y"`: each second one is a name.
            let chained = matches!(e, Expr::Call(..)) && t.kind == Kind::Ident;
            let (of, name) = match e {
                e if chained => {
                    let name = t.text.clone();
                    end += 1;
                    if self.ends(end) {
                        return Some((Expr::Member(Box::new(e), Dot::Plain, name), end));
                    }
                    (Some((Box::new(e), Dot::Plain)), name)
                }
                Expr::Name(name) => (None, name),
                Expr::Member(of, dot, name) => (Some((of, dot)), name),
                _ => return None,
            };
            let (args, next) = self.open_args(end)?;
            e = Expr::Call(of, name, args);
            end = next;
        }
        Some((e, end))
    }

    /// The arguments at `k` that no brackets are around.
    fn open_args(&mut self, k: usize) -> Read<Vec<Arg>> {
        let mut out = Vec::new();
        let mut at = k;
        loop {
            let (mut arg, mut end) = self.arg(at)?;
            // `include "a", rootProject.name = "x"`: a comma at the end of a
            // line takes in the next one.
            let is_place = matches!(arg.value, Expr::Member(..)) && arg.name.is_none();
            if is_place && self.is(end, '=') && !self.is(end + 1, '=') && !self.is(end + 1, '~') {
                let (value, last) = self.expr(end + 1)?;
                let set = Stmt::Set {
                    to: arg.value,
                    op: None,
                    value,
                };
                arg.value = Expr::Do(Rc::new(set));
                end = last;
            }
            out.push(arg);
            at = end;
            if !self.is(at, ',') {
                return Some((out, at));
            }
            at += 1;
        }
    }

    fn arg(&mut self, k: usize) -> Read<Arg> {
        let mut at = k;
        let mut name = None;
        let is_text = |t: &Tok| t.kind == Kind::Str && !t.text.contains('$');
        let named = if self.kotlin { '=' } else { ':' };
        if self.is(at + 1, named)
            && !self.is(at + 2, named)
            && let Some(t) = (self.tok(at)).filter(|t| t.kind == Kind::Ident || is_text(t))
        {
            name = Some(t.text.clone());
            at += 2;
        }
        let spread = name.is_none() && self.is(at, '*');
        at += usize::from(spread);
        let (value, end) = self.expr(at)?;
        let arg = Arg {
            name,
            spread,
            value,
        };
        Some((arg, end))
    }

    /// The arguments in the brackets that open at `k`.
    fn args(&mut self, k: usize) -> Read<Vec<Arg>> {
        let close = self.close(k)?;
        let around = std::mem::replace(&mut self.end, close);
        self.depth += 1;
        let mut out = Vec::new();
        let mut at = k + 1;
        let mut whole = self.depth < MAX_NEST;
        while whole && at < close {
            match self.arg(at) {
                Some((arg, end)) if end == close || self.is(end, ',') => {
                    out.push(arg);
                    at = end + 1;
                }
                _ => whole = false,
            }
        }
        self.depth -= 1;
        self.end = around;
        whole.then_some((out, close + 1))
    }

    fn expr(&mut self, k: usize) -> Read<Expr> {
        if self.depth >= MAX_NEST {
            return None;
        }
        self.depth += 1;
        let read = self.choice(k);
        self.depth -= 1;
        read
    }

    /// `a ? b : c`
    fn choice(&mut self, k: usize) -> Read<Expr> {
        let (cond, end) = self.binary(k, 0)?;
        let asks =
            !self.kotlin && self.is(end, '?') && !self.is(end + 1, '.') && !self.is(end + 1, ':');
        if !asks {
            return Some((cond, end));
        }
        let (then, end) = self.expr(end + 1)?;
        if !self.is(end, ':') {
            return None;
        }
        let (other, end) = self.expr(end + 1)?;
        let one = Expr::Choice(Box::new(cond), Box::new(then), Box::new(other));
        Some((one, end))
    }

    /// The operator at `k`, how long it is, and how much it binds.
    fn operator(&self, k: usize) -> Option<(Op, usize, u8)> {
        // `a\n- b` are two statements.
        let line = self.same_line(k);
        let word = self.word(k);
        Some(match () {
            () if self.op(k, "?:") => (Op::Else, 2, 1),
            () if self.op(k, "||") => (Op::Or, 2, 2),
            () if self.op(k, "&&") => (Op::And, 2, 3),
            () if self.op(k, "===") || self.op(k, "!==") => (Op::Reads, 3, 4),
            () if self.op(k, "==~") => (Op::Reads, 3, 4),
            () if self.op(k, "==") => (Op::Is, 2, 4),
            () if self.op(k, "!=") => (Op::IsNot, 2, 4),
            () if self.op(k, "=~") && !self.kotlin => (Op::Reads, 2, 4),
            () if self.op(k, "<<") => (Op::Push, 2, 7),
            () if self.op(k, "<=") || self.op(k, ">=") => (Op::Reads, 2, 5),
            () if self.is(k, '<') || (self.is(k, '>') && !self.is(k + 1, '>')) => (Op::Reads, 1, 5),
            () if word == Some("in") => (Op::In, 1, 5),
            () if self.is(k, '!') && self.is_word(k + 1, "in") && line => (Op::NotIn, 2, 5),
            () if self.op(k, "..") && !self.is(k + 2, '<') && !self.is(k + 2, '.') => {
                (Op::Range, 2, 6)
            }
            () if self.kotlin && word == Some("to") && line => (Op::To, 1, 6),
            () if self.is(k, '+') && line && !self.is(k + 1, '+') && !self.is(k + 1, '=') => {
                (Op::Plus, 1, 8)
            }
            () if self.is(k, '-')
                && line
                && !['-', '=', '>'].iter().any(|c| self.is(k + 1, *c)) =>
            {
                (Op::Minus, 1, 8)
            }
            () if ['*', '/', '%'].iter().any(|c| self.is(k, *c))
                && line
                && !['*', '=', '.'].iter().any(|c| self.is(k + 1, *c)) =>
            {
                (Op::Reads, 1, 9)
            }
            () => return None,
        })
    }

    fn binary(&mut self, k: usize, least: u8) -> Read<Expr> {
        let (mut left, mut end) = self.unary(k)?;
        loop {
            // `x as String`, `x instanceof String`, `x is String`
            if self.is_word(end, "as") && least <= 10 {
                let at = end + 1 + usize::from(self.is(end + 1, '?'));
                let last = self.a_type(at)?;
                let of: String = self.toks.get(at..last)?.iter().map(|t| &*t.text).collect();
                (left, end) = (Expr::As(Box::new(left), of), last);
                continue;
            }
            let is = if self.kotlin { "is" } else { "instanceof" };
            let not = usize::from(self.is(end, '!'));
            if self.is_word(end + not, is) && least <= 5 {
                let last = self.a_type(end + not + 1)?;
                (left, end) = (Expr::Of(vec![left]), last);
                continue;
            }
            // `x name y` is `x.name(y)`.
            let infix = (self.word(end)).filter(|_| self.kotlin && self.same_line(end));
            if least <= 6
                && let Some(name) =
                    infix.filter(|w| !KEYWORDS.contains(w) && *w != "to" && *w != "by")
            {
                let name = name.to_string();
                self.depth += 1;
                let right = (self.depth < MAX_NEST)
                    .then(|| self.binary(end + 1, 7))
                    .flatten();
                self.depth -= 1;
                let (value, last) = right?;
                let arg = Arg {
                    name: None,
                    spread: false,
                    value,
                };
                left = Expr::Call(Some((Box::new(left), Dot::Plain)), name, vec![arg]);
                end = last;
                continue;
            }
            let Some((op, long, binds)) = self.operator(end).filter(|(_, _, b)| *b >= least) else {
                return Some((left, end));
            };
            // Each takes what binds more on its right; `?:` starts there anew.
            let next = if op == Op::Else { binds } else { binds + 1 };
            self.depth += 1;
            let right = (self.depth < MAX_NEST)
                .then(|| self.binary(end + long, next))
                .flatten();
            self.depth -= 1;
            let (right, last) = right?;
            (left, end) = (Expr::Two(op, Box::new(left), Box::new(right)), last);
        }
    }

    fn unary(&mut self, k: usize) -> Read<Expr> {
        if self.is(k, '!') {
            self.depth += 1;
            let read = (self.depth < MAX_NEST).then(|| self.unary(k + 1)).flatten();
            self.depth -= 1;
            let (e, end) = read?;
            return Some((Expr::Not(Box::new(e)), end));
        }
        if self.is(k, '-') && self.tok(k + 1).is_some_and(|t| t.kind == Kind::Num) {
            return Some((Expr::Of(Vec::new()), k + 2));
        }
        let (e, end) = self.first(k)?;
        self.behind(e, end)
    }

    /// What an expression starts with.
    fn first(&mut self, k: usize) -> Read<Expr> {
        let t = self.tok(k)?;
        match t.kind {
            Kind::Str => Some((self.text(&t.clone())?, k + 1)),
            Kind::Num => {
                // `1..3` is one token.
                if let Some((a, b)) = t.text.split_once("..") {
                    let plain = |n: &str| n == "0" || !n.starts_with('0');
                    let known = |n: &str| n.parse::<i64>().ok().filter(|_| plain(n));
                    let (Some(a), Some(b)) = (known(a), known(b)) else {
                        return Some((Expr::Of(Vec::new()), k + 1));
                    };
                    let two = |n| Box::new(Expr::Number(n));
                    return Some((Expr::Two(Op::Range, two(a), two(b)), k + 1));
                }
                // `010` is eight, and `1_0`, `0x1` and `1L` are not read.
                let plain = t.text == "0" || !t.text.starts_with('0');
                let n = t.text.parse().ok().filter(|_| plain);
                let n = n.map_or(Expr::Of(Vec::new()), Expr::Number);
                Some((n, k + 1))
            }
            Kind::Ident => match t.text.as_str() {
                "true" | "false" => Some((Expr::Flag(t.text == "true"), k + 1)),
                "null" => Some((Expr::Null, k + 1)),
                "new" if !self.kotlin => {
                    let at = k + 1;
                    let end = self.a_type(at)?;
                    // `new String[0]` is an empty list.
                    if self.is(end, '[') {
                        let close = self.close(end)?;
                        let (_, _) = self.whole(end + 1, close)?;
                        return Some((Expr::Of(Vec::new()), close + 1));
                    }
                    if !self.is(end, '(') {
                        return None;
                    }
                    let mut name = String::new();
                    for t in self.toks.get(at..end)? {
                        if t.is_p('<') {
                            break;
                        }
                        name.push_str(&t.text);
                    }
                    let (args, end) = self.args(end)?;
                    // One with a body is a class.
                    if self.is(end, '{') && self.same_line(end) {
                        return None;
                    }
                    Some((Expr::New(name, args), end))
                }
                "if" | "when" | "try" | "throw" | "return" if self.kotlin => {
                    let (one, end) = self.statement(k)?;
                    Some((Expr::Do(Rc::new(one)), end))
                }
                "this" if self.is(k + 1, '@') && self.kotlin => None,
                _ if is_keyword(t, self.kotlin) => None,
                _ => Some((Expr::Name(t.text.clone()), k + 1)),
            },
            Kind::Punct if t.is_p('(') => {
                let (e, end) = self.group(k)?;
                // `(String) x`
                let of_a_type = matches!(&e, Expr::Name(n) if n.starts_with(char::is_uppercase));
                let casts = of_a_type && !self.kotlin && self.same_line(end);
                let starts = |t: &Tok| matches!(t.kind, Kind::Ident | Kind::Str) || t.is_p('(');
                if casts
                    && let Expr::Name(to) = &e
                    && self.tok(end).is_some_and(starts)
                    && !self.tok(end).is_some_and(|t| is_keyword(t, false))
                {
                    let to = to.clone();
                    let (of, end) = self.unary(end)?;
                    return Some((Expr::As(Box::new(of), to), end));
                }
                Some((e, end))
            }
            Kind::Punct if t.is_p('[') && !self.kotlin => self.list(k),
            Kind::Punct if t.is_p('{') => self.closure(k),
            // `~/x.*/`
            Kind::Punct if (t.is_p('/') || t.is_p('~')) && !self.kotlin => {
                let open = k + usize::from(t.is_p('~'));
                if !self.is(open, '/') {
                    let (e, end) = self.first(open)?;
                    return Some((Expr::Of(vec![e]), end));
                }
                let mut end = open + 1;
                while !self.is(end, '/') {
                    // Brackets that are not closed in it close others.
                    let open = ['(', '[', '{'].iter().any(|c| self.is(end, *c));
                    let is_text = self.tok(end)?.kind == Kind::Str;
                    end = if open { self.close(end)? } else { end };
                    if is_text || !self.same_line(end) {
                        return None;
                    }
                    end += 1;
                }
                Some((Expr::Of(Vec::new()), end + 1))
            }
            Kind::Punct if self.op(k, "::") && self.word(k + 2).is_some() => {
                Some((Expr::Handle(self.word(k + 2)?.to_string()), k + 3))
            }
            Kind::Punct => None,
        }
    }

    /// `[a, b]`, `[a: b]`, `[:]`
    fn list(&mut self, k: usize) -> Read<Expr> {
        let close = self.close(k)?;
        if self.is(k + 1, ':') && close == k + 2 {
            return Some((Expr::Map(Vec::new()), close + 1));
        }
        let around = std::mem::replace(&mut self.end, close);
        self.depth += 1;
        let read = self.elements(k + 1, close);
        self.depth -= 1;
        self.end = around;
        Some((read?, close + 1))
    }

    fn elements(&mut self, a: usize, b: usize) -> Option<Expr> {
        let mut list = Vec::new();
        let mut map = Vec::new();
        let mut k = a;
        while k < b {
            let spread = self.is(k, '*');
            // `[a: 1]` has the text for its key, and `[(a): 1]` the value.
            let named = self.word(k).filter(|_| self.is(k + 1, ':'));
            let (key, end) = match named {
                Some(name) => (
                    Expr::Text(vec![Piece::Text(name.to_string())], false),
                    k + 1,
                ),
                None => self.expr(k + usize::from(spread))?,
            };
            if self.is(end, ':') && !spread {
                let (value, end) = self.expr(end + 1)?;
                map.push((key, value));
                k = end;
            } else {
                list.push(Arg {
                    name: None,
                    spread,
                    value: key,
                });
                k = end;
            }
            if k < b && !self.is(k, ',') {
                return None;
            }
            k += 1;
        }
        match (list.is_empty(), map.is_empty()) {
            (_, true) => Some(Expr::List(list)),
            (true, false) => Some(Expr::Map(map)),
            (false, false) => None,
        }
    }

    /// What stands behind `e`: `.name`, `(args)`, `[x]`, `{ ... }`.
    fn behind(&mut self, e: Expr, k: usize) -> Read<Expr> {
        let (mut e, mut k) = (e, k);
        loop {
            if self.op(k, "!!") {
                if !self.kotlin {
                    return None;
                }
                k += 2;
                continue;
            }
            let dot = match () {
                () if self.is(k, '.') && !self.is(k + 1, '.') => Some((Dot::Plain, k + 1)),
                () if self.op(k, "?.") => Some((Dot::Safe, k + 2)),
                () if self.op(k, "*.") && !self.kotlin && self.same_line(k) => {
                    Some((Dot::Each, k + 2))
                }
                () => None,
            };
            if self.op(k, "::") && self.same_line(k) && self.word(k + 2).is_some() {
                let name = self.word(k + 2)?.to_string();
                e = Expr::HandleOf(Box::new(e), name);
                k += 3;
                continue;
            }
            if let Some((dot, at)) = dot {
                // `this.&f`
                if self.is(at, '&') && matches!(&e, Expr::Name(n) if n == "this") {
                    e = Expr::Handle(self.word(at + 1)?.to_string());
                    k = at + 2;
                    continue;
                }
                let t = self.tok(at)?;
                let is_name = t.kind == Kind::Ident
                    || (t.kind == Kind::Str && !(t.interp && t.text.contains('$')) && !self.kotlin);
                if !is_name {
                    return None;
                }
                let name = t.text.clone();
                e = Expr::Member(Box::new(e), dot, name);
                k = at + 1;
                continue;
            }
            // Behind a call on a line of its own a new statement starts.
            if !self.same_line(k) {
                return Some((e, k));
            }
            let mut open = k;
            let mut of_type = None;
            if self.is(k, '<')
                && matches!(e, Expr::Name(_) | Expr::Member(..))
                && let Some(end) = self.types(k)
                && (self.is(end, '(') || self.is(end, '{'))
            {
                open = end;
                // `the<X>()`, `configure<X> { ... }`: the last part of the type.
                let mut names = (k + 1..end).filter_map(|k| self.word(k));
                of_type = names.next_back().map(|name| Arg {
                    name: Some(TYPE.to_string()),
                    spread: false,
                    value: Expr::Name(name.to_string()),
                });
                let typed = |e: &Expr| matches!(e, Expr::Name(n) if TYPED.contains(&n.as_str()));
                of_type = of_type.filter(|_| typed(&e));
            }
            if self.is(open, '(') {
                let (mut args, end) = self.args(open)?;
                args.splice(0..0, of_type);
                e = called(e, args)?;
                k = end;
                continue;
            }
            if self.is(open, '{') {
                if !matches!(e, Expr::Name(_) | Expr::Member(..) | Expr::Call(..)) {
                    return None;
                }
                let (closure, end) = self.closure(open)?;
                let last = Arg {
                    name: None,
                    spread: false,
                    value: closure,
                };
                e = match e {
                    Expr::Call(of, name, mut args) => {
                        // Two of them: `f { } { }`.
                        args.push(last);
                        Expr::Call(of, name, args)
                    }
                    e => called(e, of_type.into_iter().chain([last]).collect())?,
                };
                k = end;
                continue;
            }
            if self.is(k, '[') {
                let close = self.close(k)?;
                let (args, end) = self.args(k)?;
                if end != close + 1
                    || args.is_empty()
                    || args.iter().any(|a| a.name.is_some() || a.spread)
                {
                    return None;
                }
                let at = args.into_iter().map(|a| a.value).collect();
                e = Expr::Index(Box::new(e), at);
                k = end;
                continue;
            }
            return Some((e, k));
        }
    }

    /// A text, with the expressions that are filled in.
    fn text(&mut self, t: &Tok) -> Option<Expr> {
        let plain = |s: &str| Piece::Text(s.replace(ESCAPED_DOLLAR, "$"));
        if !t.interp || !t.text.contains('$') {
            return Some(Expr::Text(vec![plain(&t.text)], false));
        }
        let mut out = Vec::new();
        let mut filled = false;
        let mut rest = t.text.as_str();
        while let Some((before, after)) = rest.split_once('$') {
            if !before.is_empty() {
                out.push(plain(before));
            }
            let Some((expr, more)) = value_at(after, self.kotlin) else {
                out.push(plain("$"));
                rest = after;
                continue;
            };
            let toks = lex(expr, self.kotlin, 4);
            let m = matching(&toks);
            let mut inner = Reader {
                toks: &toks,
                m: &m,
                kotlin: self.kotlin,
                depth: self.depth + 1,
                end: toks.len(),
                branches: false,
            };
            let read = inner.expr(0).filter(|(_, end)| *end == toks.len());
            let e = read.map_or_else(|| Expr::Unread(words(&toks)), |(e, _)| e);
            out.push(Piece::Of(e));
            filled = true;
            rest = more;
        }
        if !rest.is_empty() {
            out.push(plain(rest));
        }
        Some(Expr::Text(out, filled))
    }
}

/// `e(args)`
fn called(e: Expr, args: Vec<Arg>) -> Option<Expr> {
    Some(match e {
        Expr::Name(name) => Expr::Call(None, name, args),
        Expr::Member(of, dot, name) => Expr::Call(Some((of, dot)), name, args),
        e @ (Expr::Call(..) | Expr::Invoke(..) | Expr::Closure(_) | Expr::Index(..)) => {
            Expr::Invoke(Box::new(e), args)
        }
        _ => return None,
    })
}

/// The expression behind a `$` in a text, and what follows it. `None`: there is
/// none.
fn value_at(after: &str, kotlin: bool) -> Option<(&str, &str)> {
    if let Some(inner) = after.strip_prefix('{') {
        let mut depth = 0usize;
        for (i, c) in inner.char_indices() {
            match c {
                '{' => depth += 1,
                '}' if depth == 0 => return Some((inner.get(..i)?, inner.get(i + 1..)?)),
                '}' => depth -= 1,
                _ => {}
            }
        }
        return None;
    }
    let word = |c: char| c.is_alphanumeric() || c == '_';
    if !after.starts_with(|c: char| c.is_alphabetic() || c == '_') {
        return None;
    }
    let mut end = after.find(|c| !word(c)).unwrap_or(after.len());
    // `$a.b` is one value in Groovy. The lexer has told the dot of Kotlin's
    // apart.
    while !kotlin
        && let Some(more) = after.get(end..).and_then(|t| t.strip_prefix('.'))
        && more.starts_with(|c: char| c.is_alphabetic() || c == '_')
    {
        end = after.len() - more.len() + more.find(|c| !word(c)).unwrap_or(more.len());
    }
    Some(after.split_at(end))
}
