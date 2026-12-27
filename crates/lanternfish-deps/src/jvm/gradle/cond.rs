//! Conditions around a declaration, and for which projects they hold.
//!
//! A condition is read only when all of it is understood: the name or the path
//! of a project against plain strings, `rootProject`, `true` and `false`, put
//! together by `!`, `&&` and `||`, in an `if`, a `when` or a `switch`. Then a
//! declaration behind it is one of the projects for which it holds. Behind any
//! other condition it stays, and says that it may not be there.
//!
//! What counts as a condition is listed: the branches of `if`, `when` and
//! `switch`, a `while`, a `catch`, a block that is called with `?.`, one that
//! waits for a plugin (`withPlugin`, `withId`, `withType`), a function or a kept
//! closure that nothing calls for sure, and what is behind a `return` or a
//! `continue` that such a condition decides. A loop over something else than
//! projects is none: that its list is empty is not said.
//!
//! Every place of a script that a condition is for is a [`Gate`]: a range of
//! tokens. A declaration has all that it stands in.

use super::places::is_control;
use super::rule::View;
use std::collections::{HashMap, HashSet};

use super::gradle_reach::Named;
use super::{
    Applied, Block, Gradle, Kind, NO_MATCH, On, Placed, Project, RawGradleDep, Scanner, Spread,
    Targets, Tok, logical_end, plain_str, stmt_start,
};
use crate::work::step;

/// Why a row is not certain that stands behind a condition which is not read.
pub(super) const BY_CONDITION: &str = "needs evaluation: a condition decides it";

/// Most tokens of a condition that is read.
const MAX_TOKS: usize = 128;

/// Most variables of the name of a property that are told apart in one script.
const MAX_LOCALS: usize = 64;

/// How deep the brackets of one can be.
const MAX_DEPTH: usize = 8;

/// Most branches of a `when` or a `switch`, and most `else if` in a row.
const MAX_BRANCHES: usize = 32;

/// Most gates that a place can stand in. With more nothing is known there.
pub(super) const MAX_GATES: usize = 48;

/// Most plugins of a script of which each is asked whether it publishes.
pub(super) const MAX_ITSELF: usize = 64;

/// The plugins that make publications of the plugins of a project.
pub(super) const MARKS: &[&str] = &[
    "java-gradle-plugin",
    "com.gradle.plugin-publish",
    "kotlin-dsl",
];

/// Most projects of a build whose conditions are asked for a block in a block.
const MAX_AROUND: usize = 256;

/// Most tokens of a loop in which a `break` is looked for.
const MAX_LOOP: usize = 1024;

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum Cond {
    Known(bool),
    /// Not understood.
    Open,
    Not(Box<Cond>),
    All(Vec<Cond>),
    Any(Vec<Cond>),
    /// The name, or with `path` the path, of a project of `of`.
    Is {
        of: Targets,
        path: bool,
        test: Test,
    },
    /// A project of `of` has the plugin.
    Has {
        of: Targets,
        plugin: String,
    },
    /// A project of `of` is configured after that of the script: `beforeEvaluate {`.
    Later(Targets),
    /// The build has one of the projects of each: what is for others in blocks over
    /// these runs only then.
    Needs(Vec<Vec<Spread>>),
    /// The build has the project of this path: `findProject(":x")?.let {`.
    There(String),
    /// It holds for one of the projects of the block around that the one that is
    /// asked for can be reached from: `subprojects { if (c) subprojects { ... } }`.
    Some {
        around: Spread,
        from: From,
        cond: Box<Cond>,
    },
}

/// From which of the projects of a block around a block in it reaches one.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum From {
    /// From each: `rootProject.subprojects { ... }`.
    Any,
    /// From those above it, and with `true` from itself.
    Above(bool),
}

/// What the conditions around a block for projects are for the tokens in it.
#[derive(Debug, Clone)]
pub(super) struct Turned {
    from: usize,
    to: usize,
    /// The place of a condition, and of that for the block.
    conds: Vec<(usize, usize)>,
}

/// What a name is compared with.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum Test {
    /// It is one of these.
    In(Vec<String>),
    Starts(String),
    Ends(String),
    Contains(String),
}

impl Test {
    fn holds(&self, s: &str) -> bool {
        match self {
            Test::In(all) => {
                step(all.len());
                all.iter().any(|x| x == s)
            }
            Test::Starts(x) => s.starts_with(x.as_str()),
            Test::Ends(x) => s.ends_with(x.as_str()),
            Test::Contains(x) => s.contains(x.as_str()),
        }
    }
}

impl Cond {
    /// The projects of a block that it asks about, when these are one set of
    /// several; `Err` when there are more sets.
    fn loops(&self) -> Result<Option<&Spread>, ()> {
        step(1);
        match self {
            Cond::Known(_) | Cond::Open | Cond::There(_) | Cond::Needs(_) | Cond::Some { .. } => {
                Ok(None)
            }
            Cond::Not(c) => c.loops(),
            Cond::All(all) | Cond::Any(all) => {
                let mut found = None;
                for c in all {
                    match (found, c.loops()?) {
                        (_, None) => {}
                        (None, of) => found = of,
                        (Some(a), Some(b)) if a == b => {}
                        _ => return Err(()),
                    }
                }
                Ok(found)
            }
            Cond::Is { of, .. } | Cond::Has { of, .. } | Cond::Later(of) => match of {
                Targets::These(all) => match all.as_slice() {
                    [one] => Ok(Some(one).filter(|s| s.only().is_none())),
                    _ => Err(()),
                },
                _ => Ok(None),
            },
        }
    }

    /// Whether a part of it is not understood.
    fn is_open(&self) -> bool {
        step(1);
        match self {
            Cond::Open => true,
            Cond::Not(c) => c.is_open(),
            Cond::Some { cond, .. } => cond.is_open(),
            Cond::All(all) | Cond::Any(all) => all.iter().any(Cond::is_open),
            _ => false,
        }
    }

    fn not(self) -> Cond {
        match self {
            Cond::Known(b) => Cond::Known(!b),
            Cond::Open => Cond::Open,
            Cond::Not(c) => *c,
            c => Cond::Not(Box::new(c)),
        }
    }
}

/// The tokens `from..to` of a script, which run only when `cond` holds: its
/// place in [`super::Facts::conds`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct Gate {
    from: usize,
    to: usize,
    cond: usize,
}

impl Gate {
    pub(super) fn from(&self) -> usize {
        self.from
    }

    /// Whether the token at `at` is behind the condition.
    pub(super) fn has(&self, at: usize) -> bool {
        self.from <= at && at < self.to
    }
}

/// A function of the script: its block, its parameters, and whether it is one
/// for a project (`fun Project.f()`).
#[derive(Debug, Clone)]
pub(super) struct Function {
    from: usize,
    to: usize,
    params: Vec<String>,
    /// It is one of a project: `fun Project.f()`, or has none in front of it.
    project: bool,
    /// The function that it stands in.
    around: Option<usize>,
    /// It has no block: `fun f() = x`.
    expression: bool,
}

/// Most places that are kept of one name.
const MAX_USED: usize = 4;

/// What is known of a script before its conditions are read.
#[derive(Debug, Default)]
pub(super) struct Known {
    /// The words `name`, `path` and `project` that the script gives another
    /// meaning.
    shadowed: Vec<&'static str>,
    /// The functions that the script itself calls, and always.
    called: HashSet<String>,
    functions: Vec<Function>,
    /// By word: where it stands, and once more for each text with it in it. For the
    /// names of functions.
    uses: HashMap<String, Vec<usize>>,
    /// The words `group` and `version` as variables of the script: which one, and
    /// from where to where.
    locals: Vec<(&'static str, usize, usize)>,
}

impl Known {
    /// Whether the word `w` at `i` is a variable of the script.
    pub(super) fn is_local(&self, w: &str, i: usize) -> bool {
        self.locals.iter().any(|&(own, from, to)| {
            step(1);
            own == w && from <= i && i < to
        })
    }

    /// The innermost function that `at` stands in, when that has no block of its own:
    /// where it starts, and whether it is one of a project.
    pub(super) fn expression_at(&self, at: usize) -> Option<(usize, bool)> {
        let f = &self.functions[self.innermost(at)?];
        f.expression.then_some((f.from, f.project))
    }

    /// The place of the innermost function that `at` stands in.
    fn innermost(&self, at: usize) -> Option<usize> {
        let mut k = self
            .functions
            .partition_point(|f| f.from < at)
            .checked_sub(1);
        while let Some(f) = k.map(|k| &self.functions[k]) {
            step(1);
            if at < f.to {
                break;
            }
            k = f.around;
        }
        k
    }

    /// The one place where the function `name`, whose code is `from..to`, is called.
    fn call(&self, name: &str, from: usize, to: usize) -> Option<usize> {
        match self.uses.get(name)?.as_slice() {
            // Where it is made is before its code.
            [made, one] if *made < from && to < *one => Some(*one),
            _ => None,
        }
    }

    /// Whether the block at `i` is that of a function, or a closure that is kept;
    /// and then whether the names in it can be those of a project.
    pub(super) fn function_at(&self, i: usize) -> Option<bool> {
        let found = self.functions.binary_search_by_key(&i, |f| f.from).ok();
        found.map(|k| self.functions[k].project)
    }

    /// The functions that `at` stands in, from the inside out.
    fn functions_around(&self, at: usize) -> impl Iterator<Item = &Function> {
        let last = self
            .functions
            .partition_point(|f| f.from < at)
            .checked_sub(1);
        let all = std::iter::successors(last, |&k| self.functions[k].around);
        let all = all.map(|k| &self.functions[k]);
        all.filter(move |f| at < f.to)
    }

    /// Keep that the word `w` stands at `i`, when it is one of [`Self::uses`].
    fn used(&mut self, w: &str, i: usize) {
        if let Some(all) = self.uses.get_mut(w).filter(|all| all.len() < MAX_USED) {
            all.push(i);
        }
    }

    pub(super) fn of(v: &View<'_>) -> Self {
        let mut out = Known::default();
        for (i, t) in v
            .toks
            .iter()
            .enumerate()
            .filter(|(_, t)| t.kind == Kind::Ident)
        {
            step(1);
            // `def f(`, `fun f(`, `f = {`.
            let made = v.p(i + 1, '(') && i > 0 && v.toks[i - 1].kind == Kind::Ident
                || v.p(i + 1, '(') && i > 0 && v.p(i - 1, '.')
                || v.p(i + 1, '=') && v.p(i + 2, '{')
                // `val f: Project.() -> Unit = {`, `def f = closureOf {`.
                || i > 0 && ["val", "var", "def"].iter().any(|w| v.id(i - 1, w));
            if made {
                out.uses.entry(t.text.clone()).or_default();
            }
        }
        // By open brace, whether it is that of an `if` or the like.
        let mut open: Vec<bool> = Vec::new();
        // And where each starts.
        let mut starts: Vec<usize> = Vec::new();
        let mut left = false;
        for (i, t) in v.toks.iter().enumerate() {
            step(1);
            if t.is_p('{') {
                let last = i.checked_sub(1);
                let word = ["else", "try", "do", "finally"];
                let word = last.is_some_and(|k| word.iter().any(|w| v.id(k, w)));
                open.push(word || last.is_some_and(|k| v.p(k, ')') && v.after_head(k)));
                starts.push(i);
            } else if t.is_p('}') {
                open.pop();
                starts.pop();
            }
            if t.kind == Kind::Str && t.interp && t.text.contains('$') {
                for w in super::idents_of(&t.text) {
                    out.used(w, i);
                }
            }
            if t.kind != Kind::Ident {
                continue;
            }
            out.used(&t.text, i);
            left |= t.is_id("return") && open.iter().all(|c| *c);
            if open.is_empty() && !left && v.p(i + 1, '(') && stmt_start(v.toks, i) {
                out.called.insert(t.text.clone());
            }
            for word in ["group", "version"] {
                if t.is_id(word) && declares(v, i) {
                    // A parameter is one in the block behind it.
                    let own = v.p(i + 1, '=') || v.p(i + 1, ':') || stmt_start(v.toks, i + 1);
                    let end = starts.last().and_then(|&k| v.pair(k)).filter(|_| own);
                    let end = end.filter(|&e| e > i).unwrap_or(v.toks.len());
                    if out.locals.len() < MAX_LOCALS {
                        out.locals.push((word, i, end));
                    } else {
                        // Of more than these, one of that name from here on is one.
                        let rest = out.locals.get(MAX_LOCALS..).unwrap_or(&[]);
                        if !rest.iter().any(|l| l.0 == word) {
                            out.locals.push((word, i, v.toks.len()));
                        }
                    }
                }
            }
            for word in ["name", "path", "project"] {
                if t.is_id(word) && declares(v, i) && !out.shadowed.contains(&word) {
                    out.shadowed.push(word);
                }
            }
        }
        out
    }
}

/// The function `fun f() = x` of Kotlin with its `fun` at `i`: where its value starts and
/// ends, its parameters, and whether it is one for something: `fun Project.f() = x`.
fn expression(v: &View<'_>, i: usize) -> Option<(usize, usize, Vec<String>, bool)> {
    let of_type = |t: &Tok| {
        step(1);
        let signs = ['.', ',', '<', '>', '?', ':'];
        t.kind == Kind::Ident || signs.iter().any(|&c| t.is_p(c))
    };
    let near = |from: usize| {
        let all = v.toks.iter().skip(from).take(super::MAX_HEAD_TOKS);
        from + all.take_while(|t| of_type(t)).count()
    };
    let open = near(i + 1);
    let close = v.pair(open).filter(|&c| v.p(open, '(') && c > open)?;
    let sign = near(close + 1);
    if !v.p(sign, '=') {
        return None;
    }
    let args = v.toks.get(open + 1..close)?.iter();
    let params = args.filter(|t| t.kind == Kind::Ident);
    let of = open > 1 && v.toks.get(i + 1..open)?.iter().any(|t| t.is_p('.'));
    let end = logical_end(v.toks, v.m, sign + 1, false);
    Some((sign, end, params.map(|t| t.text.clone()).collect(), of))
}

/// Whether the word at `i` is a variable or a parameter that is declared there.
fn declares(v: &View<'_>, i: usize) -> bool {
    let Some(last) = v.back(i, 1) else {
        return false;
    };
    let line = v.toks.get(i).map(|t| t.line);
    // `def name`, `String name`; not `return name`, `x in name`.
    let typed = last.kind == Kind::Ident
        && Some(last.line) == line
        && !["return", "in", "is", "as", "case", "else", "instanceof"]
            .iter()
            .any(|w| last.is_id(w));
    // `Map<String, String> name`, `String[] name = `.
    let generic = (last.is_p('>') && !v.back(i, 2).is_some_and(|t| t.is_p('-')) || last.is_p(']'))
        && v.p(i + 1, '=')
        && !v.p(i + 2, '=');
    // `for (name in x)`, `{ name -> `, `{ name, x -> `, `(name, x) ->`.
    let looped = v.id(i + 1, "in") && v.back(i, 2).is_some_and(|t| t.is_id("for"));
    let arrow = v.p(i + 1, '-') && v.p(i + 2, '>') && !v.p(i.saturating_sub(1), '.');
    let listed = (last.is_p('{') || last.is_p(',')) && v.p(i + 1, ',') && {
        let all = v.toks.iter().skip(i + 1).take(super::MAX_HEAD_TOKS);
        let of_type = [',', ':', '.', '<', '>', '?'];
        let part = |t: &&Tok| t.kind == Kind::Ident || of_type.iter().any(|&c| t.is_p(c));
        let n = all.take_while(part).count();
        step(n);
        n == super::MAX_HEAD_TOKS || v.p(i + 1 + n, '-') && v.p(i + 2 + n, '>')
    };
    // `fun f(name: String)`, `def f(name) {`.
    let of_kotlin = v.kotlin && v.p(i + 1, ':') && (last.is_p('(') || last.is_p(','));
    let plain = last.is_p('(')
        && v.p(i + 1, ')')
        && v.p(i + 2, '{')
        && v.back(i, 3).is_some_and(|t| t.is_id("def"));
    // `project ->` of a closure over projects is one: see `Scanner::bound`.
    (typed || generic || looped || arrow || listed || of_kotlin || plain)
        && !(v.id(i, "project") && (looped || arrow || typed))
}

/// The end (exclusive) of the statement at `from`, which can be a block or an
/// `if` with all its branches.
pub(super) fn statement_end(v: &View<'_>, mut from: usize) -> Option<usize> {
    // The `if`s that can still have an `else`.
    let mut ifs = 0usize;
    for _ in 0..2 * MAX_BRANCHES {
        step(1);
        let mut end = if v.p(from, '{') {
            v.pair(from).filter(|&c| c > from)? + 1
        } else if ["if", "for", "while"].iter().any(|w| v.id(from, w)) && v.p(from + 1, '(') {
            ifs += usize::from(v.id(from, "if"));
            from = v.pair(from + 1).filter(|&c| c > from)? + 1;
            continue;
        } else {
            logical_end(v.toks, v.m, from, false)
        };
        if v.p(end, ';') && is_else(v, end + 1) {
            end += 1;
        }
        if ifs == 0 || !is_else(v, end) {
            return Some(end);
        }
        ifs -= 1;
        from = end + 1;
    }
    None
}

/// Whether the word at `k` is the `else` of an `if`, and not that of a `when`.
fn is_else(v: &View<'_>, k: usize) -> bool {
    v.id(k, "else") && !(v.p(k + 1, '-') && v.p(k + 2, '>'))
}

/// The parts of `e` between the signs `at`, written twice, at the top of it.
fn parts(e: &[Tok], at: char) -> Vec<&[Tok]> {
    let (mut out, mut from, mut open, mut k) = (Vec::new(), 0usize, 0usize, 0usize);
    while let Some(t) = e.get(k) {
        step(1);
        if t.is_open() {
            open += 1;
        } else if is_close(t) {
            open = open.saturating_sub(1);
        } else if open == 0 && t.is_p(at) && e.get(k + 1).is_some_and(|n| n.is_p(at)) {
            out.push(e.get(from..k).unwrap_or(&[]));
            from = k + 2;
            k += 1;
        }
        k += 1;
    }
    out.push(e.get(from..).unwrap_or(&[]));
    out
}

fn is_close(t: &Tok) -> bool {
    [')', ']', '}'].iter().any(|&c| t.is_p(c))
}

/// Whether brackets are around all of `e`.
fn wrapped(e: &[Tok]) -> bool {
    if !e.first().is_some_and(|t| t.is_p('(')) {
        return false;
    }
    let mut open = 0usize;
    for (k, t) in e.iter().enumerate() {
        step(1);
        if t.is_open() {
            open += 1;
        } else if is_close(t) {
            open = open.saturating_sub(1);
        }
        if open == 0 {
            return k + 1 == e.len();
        }
    }
    false
}

/// Whether the top of `e` has a sign that binds less than `||`: `x ? a : b`,
/// `a ?: b`, `x = y`, `a -> b`.
fn has_more(e: &[Tok]) -> bool {
    let mut open = 0usize;
    let p = |k: usize, c: char| e.get(k).is_some_and(|t| t.is_p(c));
    for (k, t) in e.iter().enumerate() {
        step(1);
        if t.is_open() {
            open += 1;
        } else if is_close(t) {
            open = open.saturating_sub(1);
        }
        if open > 0 {
            continue;
        }
        let before = |c: char| k > 0 && p(k - 1, c);
        let compares =
            p(k + 1, '=') || ['=', '!', '<', '>', '~'].iter().any(|&c| before(c)) || p(k + 1, '~');
        if ['?', ':', ',', ';'].iter().any(|&c| t.is_p(c)) || (t.is_p('=') && !compares) {
            return true;
        }
        if t.is_p('-') && p(k + 1, '>') {
            return true;
        }
    }
    false
}

/// The plain strings of `['a', 'b']`, `listOf("a", "b")` or `setOf("a")`.
fn strings(e: &[Tok]) -> Option<Vec<String>> {
    let inner = match e {
        [o, rest @ .., c] if o.is_p('[') && c.is_p(']') => rest,
        [f, o, rest @ .., c]
            if ["listOf", "setOf"].iter().any(|w| f.is_id(w)) && o.is_p('(') && c.is_p(')') =>
        {
            rest
        }
        _ => return None,
    };
    let mut out = Vec::new();
    for (k, t) in inner.iter().enumerate() {
        step(1);
        match k % 2 {
            0 => out.push(plain_str(t)?),
            _ if t.is_p(',') => {}
            _ => return None,
        }
    }
    Some(out)
}

/// A plugin by the name of its class.
fn plugin_of_class(name: &str) -> Option<&'static str> {
    Some(match name {
        "ApplicationPlugin" => "application",
        "BasePlugin" => "base",
        "GroovyPlugin" => "groovy",
        "IvyPublishPlugin" => "ivy-publish",
        "JavaBasePlugin" => "java-base",
        "JavaGradlePluginPlugin" => "java-gradle-plugin",
        "JavaLibraryPlugin" => "java-library",
        "JavaPlatformPlugin" => "java-platform",
        "JavaPlugin" => "java",
        "MavenPublishPlugin" => "maven-publish",
        "ScalaPlugin" => "scala",
        "WarPlugin" => "war",
        _ => return None,
    })
}

/// The plugins that one applies, itself included; `None` for one of which that
/// is not known.
pub(super) fn brings(id: &str) -> Option<&'static [&'static str]> {
    Some(match id {
        "base" => &["base"],
        "java-base" => &["java-base", "base"],
        "java" => &["java", "java-base", "base"],
        "java-library" => &["java-library", "java", "java-base", "base"],
        "java-platform" => &["java-platform", "base"],
        "application" => &["application", "java", "java-base", "base"],
        "groovy" => &["groovy", "java", "java-base", "base"],
        "scala" => &["scala", "java", "java-base", "base"],
        "war" => &["war", "java", "java-base", "base"],
        "maven-publish" => &["maven-publish"],
        "ivy-publish" => &["ivy-publish"],
        "java-gradle-plugin" => &[
            "java-gradle-plugin",
            "java-library",
            "java",
            "java-base",
            "base",
        ],
        "checkstyle" => &["checkstyle"],
        "codenarc" => &["codenarc"],
        "jacoco" => &["jacoco"],
        "pmd" => &["pmd"],
        "distribution" => &["distribution", "base"],
        "idea" => &["idea"],
        "eclipse" => &["eclipse"],
        "signing" => &["signing"],
        "wrapper" => &["wrapper"],
        "org.jetbrains.kotlin.jvm" => &["org.jetbrains.kotlin.jvm", "java", "java-base", "base"],
        _ => return None,
    })
}

/// Whether the plugin makes a publication of the project by itself.
fn by_itself(id: &str) -> bool {
    super::PUBLISH_PLUGINS.contains(&id) && !["maven-publish", "ivy-publish"].contains(&id)
}

impl Scanner<'_> {
    fn view(&self) -> View<'_> {
        View {
            toks: self.toks,
            m: self.m,
            kotlin: self.kotlin,
        }
    }

    /// The end of the block at `at`, or of the script.
    fn end_of(&self, at: Option<usize>) -> usize {
        let end = at.and_then(|k| self.m.get(k).copied());
        end.filter(|&c| c != NO_MATCH).unwrap_or(self.toks.len())
    }

    pub(super) fn gate(&mut self, from: usize, to: usize, cond: Cond) {
        if cond == Cond::Known(true) || from >= to {
            return;
        }
        let n = self.f.conds.len();
        if self.gates.len() >= MAX_GATES {
            // Nothing is known in here. The last one starts before this one.
            if let Some(last) = self.gates.last_mut() {
                last.to = last.to.max(to);
                if self.f.conds.last() != Some(&Cond::Open) {
                    self.f.conds.push(Cond::Open);
                }
                last.cond = self.f.conds.len() - 1;
            }
            return;
        }
        self.f.conds.push(cond);
        self.gates.push(Gate { from, to, cond: n });
    }

    /// The conditions that what stands at `i` is behind.
    pub(super) fn conds(&self, i: usize) -> Vec<usize> {
        step(self.gates.len());
        let all = self.gates.iter().filter(|g| g.from <= i && i < g.to);
        let mut all: Vec<usize> = all.map(|g| g.cond).collect();
        for t in self.turned.iter().filter(|t| t.from <= i && i < t.to) {
            step(1 + all.len() * t.conds.len());
            for c in &mut all {
                *c = t.conds.iter().find(|(of, _)| of == c).map_or(*c, |t| t.1);
            }
        }
        all
    }

    /// The filter of the projects of the `configure` block `b` at `i`, when this is
    /// one that is read as a condition: `configure(subprojects.findAll { it.path !=
    /// ":x" })`, also with a variable for them. Then `b` is one for all of them.
    pub(super) fn picks(&self, i: usize, b: &mut Block, blocks: &[Block]) -> Option<Cond> {
        let v = self.view();
        if b.name != "configure" || self.settings {
            return None;
        }
        let close = i.checked_sub(1).filter(|&c| v.p(c, ')'))?;
        let mut from = v.pair(close).filter(|&o| o < close)? + 1;
        let mut to = close;
        // `configure(project.x)`, `configure(x)`.
        let own = ["project", "rootProject", "ext"];
        let first = from
            + if v.p(from + 1, '.') && own.iter().any(|w| v.id(from, w)) {
                2
            } else {
                0
            };
        if first + 1 == to
            && let Some(&(f, t)) = v.toks.get(first).and_then(|t| self.lists.get(&t.text))
        {
            (from, to) = (f, t);
        }
        let (sp, cond, end) = self.filtered(from, to, blocks)?;
        b.spread = Some(sp);
        b.head = self.toks.get(from..end)?.to_vec();
        Some(cond)
    }

    /// The same for the loop whose block is at `i`: the projects, and the condition.
    pub(super) fn picks_over(&self, i: usize, blocks: &[Block]) -> Option<(Spread, Cond)> {
        let word = self.callee(i)?;
        let dot = word.checked_sub(1).filter(|&d| self.toks[d].is_p('.'))?;
        let (from, to) = self.before(dot)?;
        let (sp, cond, _) = self.filtered(from, to, blocks)?;
        Some((sp, cond))
    }

    /// The projects that are filtered in `from..to`, the condition of the filter, and
    /// where the projects end.
    fn filtered(&self, from: usize, to: usize, blocks: &[Block]) -> Option<(Spread, Cond, usize)> {
        let v = self.view();
        let last = to.checked_sub(1).filter(|&c| v.p(c, '}'))?;
        let open = v.pair(last).filter(|&o| from + 1 < o && o < last)?;
        let word = open - 1;
        let turned = v.id(word, "filterNot");
        let filter = turned || v.id(word, "findAll") || v.id(word, "filter");
        if !filter || !v.p(word - 1, '.') {
            return None;
        }
        let of = self.toks.get(from..word - 1)?;
        // Such a filter says itself why it leaves one out.
        let head = self.toks.get(from..to)?;
        if !super::filter_exclusions(head).1 {
            return None;
        }
        let own = self.listed(of, blocks, 0);
        let Targets::These(all) = own.or_else(|| self.projects_of(of, blocks))? else {
            return None;
        };
        let [sp] = all.as_slice() else {
            return None;
        };
        if sp.open {
            return None;
        }
        let mut around = blocks.to_vec();
        around.push(Block {
            name: "each".into(),
            label: None,
            pd: 0,
            test_set: false,
            head: Vec::new(),
            of: None,
            whose: super::Of::Here,
            spread: None,
            listed: None,
            on: None,
            over: all.clone(),
            holds: None,
            picked: false,
            at: open,
        });
        let arrow = (open + 1..last.min(open + 5)).find(|&k| v.p(k, '-') && v.p(k + 1, '>'));
        let from = arrow.map_or(open + 1, |k| k + 2);
        let cond = self.condition(self.toks.get(from..last)?, &around);
        if cond.is_open() {
            return None;
        }
        let cond = if turned { cond.not() } else { cond };
        Some((sp.clone(), cond, word - 1))
    }

    /// Note the filter of the projects of the block at `i`.
    pub(super) fn pick(&mut self, i: usize, cond: Cond) {
        let end = self.end_of(Some(i));
        self.gate(i + 1, end, cond);
    }

    /// From which projects of a block around the block `b` for `s` starts.
    fn starts(&self, b: &Block, s: &Spread, blocks: &[Block]) -> From {
        let outer = blocks.iter().rev().find_map(|x| self.run_for(x));
        match outer {
            Some(On::Spread(_)) if !s.of_root && b.whose == super::Of::Here => {
                From::Above(b.with_self() == Some(true))
            }
            _ => From::Any,
        }
    }

    /// Note what the conditions that the block at `i` is behind are in it, when
    /// it is one for projects inside one for others: `b` in `blocks`.
    pub(super) fn turn(&mut self, i: usize, b: &Block, blocks: &[Block]) {
        self.turned.retain(|t| t.to > i);
        let inner = match (self.run_for(b), b.over.as_slice()) {
            (Some(On::Others), _) | (None, []) => return,
            (Some(On::Own), _) => return,
            (Some(On::Project(_)), _) => From::Any,
            (Some(On::Spread(s)), _) => self.starts(b, &s, blocks),
            (None, [s, ..]) => self.starts(b, s, blocks),
        };
        let named = matches!(self.run_for(b), Some(On::Spread(_)));
        let above = matches!(inner, From::Above(_));
        // What a loop in a block goes over starts from the project of that.
        let unclear = above && !named;
        let active: Vec<usize> = self.conds(i);
        let mut conds = Vec::new();
        for c in active {
            let Some(cond) = self.f.conds.get(c) else {
                continue;
            };
            let new = match cond.loops() {
                Ok(None) => continue,
                Ok(Some(around)) if !unclear => Cond::Some {
                    around: around.clone(),
                    from: inner,
                    cond: Box::new(cond.clone()),
                },
                _ => Cond::Open,
            };
            self.f.conds.push(new);
            conds.push((c, self.f.conds.len() - 1));
        }
        if !conds.is_empty() {
            self.turned.push(Turned {
                from: i + 1,
                to: self.end_of(Some(i)),
                conds,
            });
        }
    }

    /// Forget the gates that end before `i`.
    fn pass(&mut self, i: usize) {
        self.gates.retain(|g| {
            step(1);
            g.to > i
        });
    }

    /// Note what the word at `i`, inside `blocks`, decides on.
    pub(super) fn gate_word(&mut self, i: usize, blocks: &[Block]) {
        let Some(t) = self.toks.get(i) else { return };
        const WORDS: &[&str] = &["break", "continue", "if", "return", "switch", "when"];
        if !WORDS.contains(&t.text.as_str()) {
            return;
        }
        self.pass(i);
        if i > 0 && self.toks.get(i - 1).is_some_and(|b| b.is_p('.')) {
            return;
        }
        match t.text.as_str() {
            "if" => self.gate_if(i, blocks),
            "when" if self.kotlin => self.gate_when(i, blocks),
            "switch" if !self.kotlin => self.gate_switch(i, blocks),
            "return" | "continue" | "break" => self.gate_left(i, blocks),
            _ => {}
        }
    }

    fn gate_if(&mut self, i: usize, blocks: &[Block]) {
        let v = self.view();
        let around = self.end_of(blocks.last().map(|b| b.at));
        let Some(close) = v.pair(i + 1).filter(|_| v.p(i + 1, '(')) else {
            return;
        };
        let cond = self.toks.get(i + 2..close).unwrap_or(&[]);
        let cond = self.condition(cond, blocks);
        let from = close + 1;
        // The end of its own branch, and then that of the rest.
        let own = if v.p(from, '{') {
            v.pair(from).filter(|&c| c > from).map(|c| c + 1)
        } else if ["if", "for", "while"].iter().any(|w| v.id(from, w)) {
            statement_end(&v, from)
        } else {
            Some(logical_end(v.toks, v.m, from, false))
        };
        let Some(own) = own else {
            return self.gate(from, around, Cond::Open);
        };
        let other = match v.p(own, ';') && is_else(&v, own + 1) {
            true => own + 1,
            false => own,
        };
        let rest = is_else(&v, other).then(|| statement_end(&v, other + 1));
        self.gate(from, own, cond.clone());
        match rest {
            None => {}
            Some(Some(end)) => self.gate(other + 1, end, cond.not()),
            Some(None) => self.gate(other + 1, around, Cond::Open),
        }
    }

    fn gate_when(&mut self, i: usize, blocks: &[Block]) {
        let v = self.view();
        let head = v.pair(i + 1).filter(|_| v.p(i + 1, '('));
        let subject = head.and_then(|c| self.toks.get(i + 2..c));
        let open = head.map_or(i + 1, |c| c + 1);
        let Some(end) = v.pair(open).filter(|_| v.p(open, '{')) else {
            return;
        };
        let mut before: Vec<Cond> = Vec::new();
        let mut gates = Vec::new();
        let mut k = open + 1;
        while k < end {
            if v.p(k, ';') {
                k += 1;
                continue;
            }
            // Its `->`.
            let mut a = k;
            while a < end && !(v.p(a, '-') && v.p(a + 1, '>')) {
                step(1);
                let bracket = v.toks.get(a).is_some_and(Tok::is_open);
                a = v.pair(a).filter(|&c| bracket && c > a).unwrap_or(a) + 1;
            }
            let body = statement_end(&v, a + 2).filter(|_| a < end);
            let Some(to) = body.filter(|_| before.len() < MAX_BRANCHES) else {
                gates.push((k, end, Cond::Open));
                break;
            };
            let to = to.min(end);
            let what = self.toks.get(k..a).unwrap_or(&[]);
            let own = match what {
                [e] if e.is_id("else") => Cond::Known(true),
                _ => self.branch(subject, what, blocks),
            };
            let mut all: Vec<Cond> = before.iter().cloned().map(Cond::not).collect();
            all.push(own.clone());
            gates.push((a + 2, to, Cond::All(all)));
            before.push(own);
            k = to.max(a + 2);
        }
        for (from, to, cond) in gates {
            self.gate(from, to, cond);
        }
    }

    /// The condition of the branch `what` of a `when`.
    fn branch(&self, subject: Option<&[Tok]>, what: &[Tok], blocks: &[Block]) -> Cond {
        let Some(subject) = subject else {
            return self.condition(what, blocks);
        };
        let all = super::split_commas(what);
        let one = |e: &Vec<Tok>| match e.as_slice() {
            [t] if t.kind == Kind::Str => plain_str(t).map(|s| vec![s]),
            [i, rest @ ..] if i.is_id("in") => strings(rest),
            _ => None,
        };
        let names: Option<Vec<Vec<String>>> = all.iter().map(one).collect();
        match (names, self.subject(subject, blocks)) {
            (Some(names), Some((of, path))) => Cond::Is {
                of,
                path,
                test: Test::In(names.concat()),
            },
            _ => Cond::Open,
        }
    }

    fn gate_switch(&mut self, i: usize, blocks: &[Block]) {
        let v = self.view();
        let Some(close) = v.pair(i + 1).filter(|_| v.p(i + 1, '(')) else {
            return;
        };
        let subject = self.toks.get(i + 2..close).unwrap_or(&[]);
        let open = close + 1;
        let Some(end) = v.pair(open).filter(|_| v.p(open, '{')) else {
            return;
        };
        // The labels: where each starts, and where its statements do.
        let mut labels: Vec<(usize, usize)> = Vec::new();
        let mut k = open + 1;
        let mut plain = true;
        while k < end {
            step(1);
            let label = (v.id(k, "case") || v.id(k, "default")) && stmt_start_or_label(&v, k);
            if label {
                let mut c = k + 1;
                while c < end && !v.p(c, ':') {
                    step(1);
                    plain &= !(v.p(c, '-') && v.p(c + 1, '>'));
                    let bracket = v.toks.get(c).is_some_and(Tok::is_open);
                    c = v.pair(c).filter(|&p| bracket && p > c).unwrap_or(c) + 1;
                }
                labels.push((k, c + 1));
                k = c;
            }
            let bracket = v.toks.get(k).is_some_and(Tok::is_open);
            k = v.pair(k).filter(|&c| bracket && c > k).unwrap_or(k) + 1;
        }
        let last = labels.len().saturating_sub(1);
        let late = |(n, &(k, _)): (usize, &(usize, usize))| v.id(k, "default") && n != last;
        if !plain || labels.len() > MAX_BRANCHES || labels.iter().enumerate().any(late) {
            return self.gate(open + 1, end, Cond::Open);
        }
        let mut before: Vec<Cond> = Vec::new();
        let mut falls: Option<Cond> = None;
        let mut gates = Vec::new();
        for (n, &(at, from)) in labels.iter().enumerate() {
            let to = labels.get(n + 1).map_or(end, |l| l.0);
            let own = if v.id(at, "default") {
                Cond::Known(true)
            } else {
                let what = self.toks.get(at + 1..from.saturating_sub(1)).unwrap_or(&[]);
                let names = match what {
                    [t] => plain_str(t).map(|s| vec![s]),
                    e => strings(e),
                };
                match (names, self.subject(subject, blocks)) {
                    (Some(names), Some((of, path))) => Cond::Is {
                        of,
                        path,
                        test: Test::In(names),
                    },
                    _ => Cond::Open,
                }
            };
            let mut all: Vec<Cond> = before.iter().cloned().map(Cond::not).collect();
            all.push(own.clone());
            before.push(own);
            let enters = Cond::All(all);
            let runs = match falls.take() {
                Some(from) => Cond::Any(vec![from, enters]),
                None => enters,
            };
            let runs = if n >= 8 && matches!(runs, Cond::Any(_)) {
                Cond::Open
            } else {
                runs
            };
            gates.push((from, to, runs.clone()));
            // Its last statement leaves the `switch`, or it goes on.
            let ends = |k: usize| v.id(k, "break") || v.id(k, "return") || v.id(k, "continue");
            let mut k = from;
            let mut leaves = false;
            while k < to {
                step(1);
                let branch = v.id(k - 1, "else") || v.after_head(k - 1);
                leaves |= ends(k) && !branch && (k == from || stmt_start(v.toks, k));
                let bracket = v.toks.get(k).is_some_and(Tok::is_open);
                k = v.pair(k).filter(|&c| bracket && c > k).unwrap_or(k) + 1;
            }
            if !leaves {
                falls = Some(runs);
            }
        }
        for (from, to, cond) in gates {
            self.gate(from, to, cond);
        }
    }

    /// Note that what is behind the `return`, `continue` or `break` at `i` runs
    /// only when that does not.
    fn gate_left(&mut self, i: usize, blocks: &[Block]) {
        let v = self.view();
        let word = v.toks.get(i).map_or("", |t| t.text.as_str());
        let starts = v.begins(i) || (i > 0 && v.p(i - 1, ')') && v.after_head(i - 1));
        // By itself, and not the branch of an `if`.
        let plain = !(i > 0 && (v.id(i - 1, "else") || v.after_head(i - 1)));
        let name = |b: &Block| b.name.clone();
        let inner = |test: &dyn Fn(&str) -> bool| blocks.iter().rposition(|b| test(&name(b)));
        let label = v.toks.get(i + 2).filter(|_| v.p(i + 1, '@'));
        let is_loop = |n: &str| ["for", "while", "do"].contains(&n);
        let k = match (word, label) {
            ("return", Some(l)) => inner(&|n| n == l.text),
            // A branch of a `when` is a block without a name.
            ("return", None) => {
                let when = |k: usize| k > 0 && blocks.get(k - 1).is_some_and(|b| b.name == "when");
                let all = blocks.iter().enumerate();
                let own = all.rev().find(|(k, b)| {
                    !(is_control(&b.name) || (b.name == "<anon>" && when(*k) && self.kotlin))
                });
                own.map(|(k, _)| k)
            }
            ("continue", None) => inner(&is_loop),
            // That of a `switch` is seen to by its labels, unless a condition in
            // there decides on it.
            ("break", None) => {
                let k = inner(&|n| is_loop(n) || n == "switch");
                match k.and_then(|k| Some((k, blocks.get(k)?))) {
                    Some((k, b)) if b.name == "switch" && k + 1 == blocks.len() && plain => return,
                    Some((k, _)) => Some(k),
                    None => return,
                }
            }
            _ => None,
        };
        let known = k.is_some() || (word == "return" && label.is_none());
        let from = k.and_then(|k| blocks.get(k)).map(|b| b.at);
        let end = match known {
            true => self.end_of(from),
            false => self.end_of(blocks.first().map(|b| b.at)),
        };
        let above = k.map_or(0, |k| k + 1);
        let loops = |b: &Block| ["for", "do", "try", "finally", "while"].contains(&b.name.as_str());
        let between = blocks.get(above..).unwrap_or(&[]);
        let read = known && starts && word != "break" && !between.iter().any(loops);
        let cond = match read {
            true => {
                let inside = |g: &&Gate| {
                    step(1);
                    // What holds up to the end is asked there anyway.
                    let goes_on = g.to >= end;
                    from.is_none_or(|f| g.from > f) && g.from <= i && i < g.to && !goes_on
                };
                let all = self.gates.iter().filter(inside);
                let all = all.filter_map(|g| self.f.conds.get(g.cond).cloned());
                Cond::All(all.collect())
            }
            false => Cond::Open,
        };
        let cond = match cond {
            Cond::All(all) if all.is_empty() => Cond::Known(false),
            c => c.not(),
        };
        // What it returns is run before.
        let word_line = v.toks.get(i).map(|t| t.line);
        let value = v
            .toks
            .get(i + 1)
            .filter(|t| word == "return" && !t.is_p('@'));
        let from = match value.is_some_and(|t| Some(t.line) == word_line) {
            true => logical_end(v.toks, v.m, i + 1, false),
            false => i + 1,
        };
        self.gate(from, end, cond);
    }

    /// Note whether the block at `i`, which is `b` in `blocks`, runs, and what
    /// it is for when it is a function.
    pub(super) fn gate_block(&mut self, i: usize, b: &mut Block, blocks: &[Block]) {
        let end = self.end_of(Some(i));
        self.pass(i);
        if let Some((name, params, project, kept)) = self.function(i) {
            let of_project = !project || self.extends_project(i);
            // A function of a plugin class and the like is called by others.
            let called = blocks.is_empty() && !project && params.iter().all(|p| p == "it");
            let call = self.known.call(&name, i, end);
            let call = call.filter(|&k| self.tok(k + 1).is_some_and(|t| t.is_p('(')));
            // A closure can be given to a function, or be another one then.
            // One that is handed to `subprojects(f)` runs for these.
            let project = project || self.is_handed_on(&name, i, end, kept);
            let known = called && self.known.called.contains(&name);
            if !known || kept && call.is_none() {
                self.gate(i + 1, end, Cond::Open);
            }
            if project {
                b.of = Some(On::Others);
                b.on = Some(Targets::Unknown);
            }
            self.f.lates.code(i, end, call);
            self.known.functions.push(Function {
                from: i,
                to: end,
                params,
                project: of_project,
                around: self.known.innermost(i),
                expression: false,
            });
            return;
        }
        // In Groovy a block that runs later sees the last value of a `for`.
        let late = ["afterEvaluate", "withId", "withPlugin", "withType"];
        let shares = !self.kotlin && blocks.iter().any(|b| b.name == "for");
        // `withType<JavaPlugin> {`.
        let typed = i > 0 && self.toks[i - 1].is_p('>') && b.name == "<anon>";
        let word = if typed { "withType" } else { b.name.as_str() };
        match word {
            "while" | "catch" | "ifPresent" => return self.gate(i + 1, end, Cond::Open),
            // When tasks run, the build is configured; and the projects of a build whose
            // scripts run are loaded.
            "doFirst" | "doLast" => return self.gate(i + 1, end, Cond::Known(false)),
            "projectsLoaded" if self.on_gradle(i) => {
                return self.gate(i + 1, end, Cond::Known(false));
            }
            "beforeEvaluate" => {
                let of = self.callee(i).and_then(|w| self.receiver(w, blocks));
                let of = of.unwrap_or_else(|| self.targets(blocks));
                // One in another one is too late for the same project.
                let again = blocks.iter().any(|b| b.name == "beforeEvaluate");
                let cond = if again { Cond::Open } else { Cond::Later(of) };
                return self.gate(i + 1, end, cond);
            }
            // Something has to ask for a task.
            "named" | "register" | "registering" if self.on_tasks(i) => {
                return self.gate(i + 1, end, Cond::Open);
            }
            w if shares && late.contains(&w) => {
                // So what decided on the block in the loop was for another value.
                let of = blocks.iter().rfind(|b| b.name == "for").map_or(0, |b| b.at);
                let inside = self.gates.iter().filter(|g| g.from > of && i < g.to);
                let open = self.f.conds.len();
                let conds: Vec<(usize, usize)> = inside.map(|g| (g.cond, open)).collect();
                self.f.conds.push(Cond::Open);
                self.turned.push(Turned {
                    from: i + 1,
                    to: end,
                    conds,
                });
                return self.gate(i + 1, end, Cond::Open);
            }
            "for" if self.breaks(i, end) => return self.gate(i + 1, end, Cond::Open),
            "withPlugin" | "withId" | "withType" => {
                if let Some(cond) = self.waits(i, blocks) {
                    self.gate(i + 1, end, cond);
                }
                return;
            }
            _ => {}
        }
        // `x?.let {`: also when that is further up in the chain.
        let mut found = None;
        let safe = self.callee(i).filter(|&w| w > 0).and_then(|word| {
            let dot = self
                .tok(word - 1)
                .filter(|t| t.is_p('.'))
                .map(|_| word - 1)?;
            let from = self
                .before(dot)
                .map_or(dot.saturating_sub(1), |(from, _)| from);
            let mut open = 0usize;
            let all = self.toks.get(from..=dot)?;
            if let [f, o, s, c, _, _] = all
                && f.is_id("findProject")
                && (o.is_p('(') && c.is_p(')'))
            {
                found = plain_str(s).filter(|p| p.starts_with(':'));
            }
            Some(all.windows(2).any(|w| {
                step(1);
                if w[0].is_open() {
                    open += 1;
                } else if is_close(&w[0]) {
                    open = open.saturating_sub(1);
                }
                open == 0 && w[0].is_p('?') && w[1].is_p('.')
            }))
        });
        if safe == Some(true) {
            // `extensions.findByType<PublishingExtension>()?.apply {`.
            let held = self.called(i).and_then(|w| self.held_by(w, blocks));
            let held = held.map(|h| Cond::Has {
                of: h.to,
                plugin: "maven-publish".into(),
            });
            let found = found.map(Cond::There).or(held);
            self.gate(i + 1, end, found.unwrap_or(Cond::Open));
        }
    }

    /// Whether the function whose block is at `i` is one of the build: `gradle.x {`.
    fn on_gradle(&self, i: usize) -> bool {
        let v = self.view();
        let word = self.callee(i).filter(|&w| w > 1 && v.p(w - 1, '.'));
        word.is_some_and(|w| v.id(w - 2, "gradle"))
    }

    /// Whether the block at `i` is that of a task: `tasks.register("x") {`, also with
    /// a type, or `val x by tasks.registering {`.
    fn on_tasks(&self, i: usize) -> bool {
        let from = i.saturating_sub(super::MAX_TYPE);
        let line = self.toks[i].line;
        let mut near = (from..i).rev().take_while(|&k| self.toks[k].line == line);
        near.any(|k| {
            step(1);
            self.toks[k].is_id("tasks") && self.toks[k + 1].is_p('.')
        })
    }

    /// Whether the loop from `open` to `end` has a `break` of its own.
    fn breaks(&self, open: usize, end: usize) -> bool {
        let v = self.view();
        let mut k = open + 1;
        while k < end {
            step(1);
            if k > open + MAX_LOOP || v.id(k, "break") {
                return true;
            }
            let inner = ["for", "switch", "while"].iter().any(|w| v.id(k, w));
            if inner && let Some(c) = v.pair(k + 1).filter(|&c| c > k && v.p(k + 1, '(')) {
                k = v
                    .pair(c + 1)
                    .filter(|&e| e > c && v.p(c + 1, '{'))
                    .unwrap_or(c);
            }
            k += 1;
        }
        false
    }

    /// Keep the function `fun f() = x` of Kotlin with its `fun` at `i`.
    pub(super) fn expression(&mut self, i: usize) {
        if !self.kotlin || !self.toks[i].is_id("fun") {
            return;
        }
        let Some((from, to, params, of)) = expression(&self.view(), i) else {
            return;
        };
        self.gate(from + 1, to, Cond::Open);
        // A closure in its parameters would come behind it.
        if self.toks[i..from].iter().any(|t| t.is_p('{')) {
            return;
        }
        self.f.lates.code(from, to, None);
        self.known.functions.push(Function {
            from,
            to,
            params,
            project: of && self.extends_project(from),
            around: self.known.innermost(from),
            expression: true,
        });
    }

    /// The function whose block is at `i`: its name, its parameters, and whether
    /// it is one for a project; then whether it is a closure that is kept.
    fn function(&self, i: usize) -> Option<(String, Vec<String>, bool, bool)> {
        let v = self.view();
        let last = i.checked_sub(1)?;
        // `x.f = { ... }`: nothing says when it runs. In Kotlin also `val f =
        // Action<Project> { ... }`.
        const KEEPS: &[&str] = &["Action", "closureOf", "delegateClosureOf"];
        let word = self.before_type(last);
        let word = word.filter(|&w| w > 0 && KEEPS.iter().any(|k| v.id(w, k)));
        // `gradle.beforeProject(Action<Project> {`: for any.
        if word.is_some_and(|w| !v.p(w - 1, '=')) {
            return Some((String::new(), vec!["it".into()], true, false));
        }
        // `val f = fun Project.() {`.
        let open = v
            .pair(last)
            .filter(|&o| v.p(last, ')') && o < last && o > 0);
        if open.is_some_and(|o| v.kotlin && (v.p(o - 1, '.') || v.id(o - 1, "fun"))) {
            return Some((String::new(), vec!["it".into()], true, false));
        }
        let last = word.map_or(last, |w| w - 1);
        if v.p(last, '=') && !v.p(last.saturating_sub(1), '=') {
            let named = last.checked_sub(1);
            // `val f: Project.() -> Unit =`.
            let of_type = |t: &Tok| {
                step(1);
                let signs = ['.', ',', '<', '>', '?', ':', '(', ')', '-'];
                t.kind == Kind::Ident || signs.iter().any(|&c| t.is_p(c))
            };
            let from = last.saturating_sub(super::MAX_HEAD_TOKS);
            let mut near = (from..last).rev().take_while(|&k| of_type(&v.toks[k]));
            let made = near.find(|&k| v.kotlin && (v.id(k, "val") || v.id(k, "var")));
            let name = made.map(|k| k + 1).or(named);
            let name = name.and_then(|k| v.toks.get(k));
            let name = name.filter(|t| t.kind == Kind::Ident);
            let name = name.map_or(String::new(), |t| t.text.clone());
            // The parameters with their types.
            let of_type = [',', ':', '.', '<', '>', '?', '='];
            let part = |t: &&Tok| {
                step(1);
                t.kind == Kind::Ident || of_type.iter().any(|&c| t.is_p(c))
            };
            let head = self.toks.get(i + 1..).unwrap_or(&[]);
            let n = head.iter().take_while(part).count();
            let arrow = v.p(i + 1 + n, '-') && v.p(i + 2 + n, '>');
            let params = head.iter().take(if arrow { n } else { 0 });
            let params = params.filter(|t| t.kind == Kind::Ident);
            let mut params: Vec<String> = params.map(|t| t.text.clone()).collect();
            if !arrow {
                params.push("it".into());
            }
            return Some((name, params, false, true));
        }
        // `fun f(): Unit {`.
        let mut close = last;
        if v.kotlin && !v.p(close, ')') {
            let from = close.saturating_sub(super::MAX_HEAD_TOKS);
            let types = |t: &Tok| {
                step(1);
                t.kind == Kind::Ident || ['.', ':', '<', '>', ',', '?'].iter().any(|&c| t.is_p(c))
            };
            let before = (from..=close).rev();
            close = before
                .take_while(|&k| v.toks.get(k).is_some_and(types))
                .last()?;
            close = close
                .checked_sub(1)
                .filter(|&k| v.p(k, ')') && v.p(k + 1, ':'))?;
        }
        let open = v.pair(close).filter(|&o| v.p(close, ')') && o < close)?;
        let word = open.checked_sub(1)?;
        let name = v.toks.get(word).filter(|t| t.kind == Kind::Ident)?;
        let first = match v.p(word.saturating_sub(1), '.') {
            true => v.chain_start(word),
            false => word,
        };
        let before = v.back(first, 1)?;
        let kept = match v.kotlin {
            // `fun <T> f(`; not `p -> if (`.
            true => {
                let types = first.saturating_sub(super::MAX_HEAD_TOKS)..first;
                before.is_id("fun")
                    || before.is_p('>') && types.rev().any(|k| v.id(k, "fun") && v.p(k + 1, '<'))
            }
            // `def f(`, `void f(`, `static Map<A, B> f(`; not `return f(x) {`.
            false => {
                first == word
                    && before.line == name.line
                    && (before.kind == Kind::Ident
                        && !super::is_keyword(&before.text)
                        && !["return", "in", "new", "task"]
                            .iter()
                            .any(|w| before.is_id(w))
                        || before.is_id("def")
                        || before.is_id("void"))
            }
        };
        if !kept {
            return None;
        }
        // `Project p`, `p`, `p: Project`: the names, and no harm in the types.
        let args = self.toks.get(open + 1..close).unwrap_or(&[]).iter();
        step(args.len());
        let params = args.filter(|t| t.kind == Kind::Ident);
        let params = params.map(|t| t.text.clone()).collect();
        Some((name.text.clone(), params, first != word, false))
    }

    /// Whether the function `name`, whose code is `from..to`, is used in another way than
    /// by a call of it: `subprojects(f)`, `configure(x, this.&f)`.
    fn is_handed_on(&self, name: &str, from: usize, to: usize, kept: bool) -> bool {
        let uses = self.known.uses.get(name);
        // Of more than these no more are kept.
        if kept && uses.is_some_and(|all| all.len() >= MAX_USED) {
            return true;
        }
        uses.into_iter().flatten().any(|&k| {
            step(1);
            let next = self.tok(k + 1);
            // `p.f()` runs it as `p`.
            let of =
                k > 0 && self.toks[k - 1].is_p('.') && !(k > 1 && self.toks[k - 2].is_id("this"));
            let called = next.is_some_and(|t| t.is_p('(')) && !(kept && of);
            let given = next.is_some_and(|t| t.is_p('=') || t.is_p(':'));
            let made = given || k + 1 == from;
            !(called || made || from <= k && k < to) && self.toks[k].kind == Kind::Ident
        })
    }

    /// Whether the function whose block is at `i` is one of `Project`, and not of
    /// another type: `fun Test.f() {`.
    fn extends_project(&self, i: usize) -> bool {
        let first = i.saturating_sub(super::MAX_HEAD_TOKS);
        let fun = (first..i).rev().find(|&k| self.toks[k].is_id("fun"));
        // Too far away: it can be.
        if fun.is_none() && self.kotlin {
            return true;
        }
        let head = fun.and_then(|k| self.toks.get(k..i)).unwrap_or(&[]);
        step(head.len());
        let mut head = head.iter().take_while(|t| !t.is_p('('));
        head.any(|t| t.is_id("Project"))
    }

    /// Whether `name` is the parameter of a function that `at` is in.
    pub(super) fn is_parameter(&self, name: &str, at: usize) -> bool {
        self.known.functions_around(at).any(|f| {
            step(1);
            f.params.iter().any(|p| p == name)
        })
    }

    /// The condition of a block that waits for a plugin; `None` when it is
    /// something else of that name (`tasks.withType(X) { ... }`).
    pub(super) fn waits(&self, i: usize, blocks: &[Block]) -> Option<Cond> {
        let v = self.view();
        let last = i.checked_sub(1)?;
        let (word, args) = match v.p(last, ')') {
            true => {
                let open = v.pair(last).filter(|&o| o < last)?;
                let word = match v.p(open.checked_sub(1)?, '>') {
                    // `withType<JavaPlugin>() {`.
                    true => match self.before_type(open - 1)? {
                        k if v.id(k, "withType") => k,
                        _ => return None,
                    },
                    false => open - 1,
                };
                let args = match word + 1 == open {
                    true => self.toks.get(open + 1..last)?,
                    false => self.toks.get(word + 2..open - 1)?,
                };
                (word, args)
            }
            // `withType<JavaPlugin> {`; `withId('x', { ... })` has a comma.
            false if v.p(last, '>') => {
                let word = self.before_type(last).filter(|&k| v.id(k, "withType"))?;
                (word, self.toks.get(word + 2..last)?)
            }
            false => return None,
        };
        let dot = word.checked_sub(1).filter(|&d| v.p(d, '.'))?;
        let holder = dot.checked_sub(1)?;
        if !["plugins", "pluginManager"].iter().any(|w| v.id(holder, w)) {
            return None;
        }
        let plugin = match args {
            [s] if s.kind == Kind::Str => plain_str(s),
            [c, ..] if c.kind == Kind::Ident && v.id(word, "withType") => {
                plugin_of_class(&c.text).map(str::to_string)
            }
            _ => None,
        };
        let of = match holder.checked_sub(1).filter(|&d| v.p(d, '.')) {
            None => self.context(blocks),
            Some(d) => match self.before(d) {
                Some((from, end)) => match self.toks.get(from..end)? {
                    [p] if p.is_id("project") && self.bound("project", blocks).is_none() => {
                        self.context(blocks)
                    }
                    e => self.projects_of(e, blocks),
                },
                None => None,
            },
        };
        Some(match (plugin, of) {
            (Some(plugin), Some(of)) => Cond::Has { of, plugin },
            _ => Cond::Open,
        })
    }

    /// The projects whose names a word in `blocks` has, without a project in
    /// front of it.
    fn context(&self, blocks: &[Block]) -> Option<Targets> {
        for b in blocks.iter().rev() {
            step(1);
            if let Some(all) = &b.listed {
                return Some(Targets::These(all.clone()));
            }
            if let Some(on) = self.run_for(b) {
                return Some(Targets::of(on));
            }
        }
        Some(Targets::Own)
    }

    /// Whether a name alone in `blocks` is that of the project of
    /// [`Self::context`], and not of a task or the like.
    fn is_plain(&self, blocks: &[Block]) -> bool {
        const SAME: &[&str] = &[
            "afterEvaluate",
            "also",
            "beforeEvaluate",
            "buildscript",
            "dependencies",
            "each",
            "eachWithIndex",
            "forEach",
            "forEachIndexed",
            "let",
            "onEach",
            "projectsEvaluated",
            "repeat",
            "times",
            "withId",
        ];
        for (k, b) in blocks.iter().enumerate().rev() {
            step(1);
            if b.listed.is_some() || self.run_for(b).is_some() {
                return true;
            }
            let branch = b.name == "<anon>" && k > 0 && blocks[k - 1].name == "when";
            if !(is_control(&b.name) || SAME.contains(&b.name.as_str()) || branch) {
                return false;
            }
        }
        true
    }

    /// The project whose name, or with `true` whose path, `e` is.
    fn subject(&self, e: &[Tok], blocks: &[Block]) -> Option<(Targets, bool)> {
        let e = match e {
            [rest @ .., n, o, c] if o.is_p('(') && c.is_p(')') => {
                let word = match n.text.as_str() {
                    "getName" => "name",
                    "getPath" => "path",
                    _ => return None,
                };
                return self.subject_of(rest, word, blocks);
            }
            e => e,
        };
        let (word, rest) = e.split_last()?;
        let word = ["name", "path"].into_iter().find(|w| word.is_id(w))?;
        self.subject_of(rest, word, blocks)
    }

    /// The same for the part `of` in front of the word `name` or `path`.
    fn subject_of(&self, of: &[Tok], word: &str, blocks: &[Block]) -> Option<(Targets, bool)> {
        let path = word == "path";
        let shadowed = |w: &str| self.known.shadowed.contains(&w);
        let of = match of {
            [] if shadowed(word) || !self.is_plain(blocks) => return None,
            [] => self.context(blocks)?,
            [rest @ .., dot] if dot.is_p('.') => self.project(rest, blocks)?,
            _ => return None,
        };
        self.told_apart(&of, blocks).then_some((of, path))
    }

    /// The project that the expression `e` is.
    fn project(&self, e: &[Tok], blocks: &[Block]) -> Option<Targets> {
        match e {
            [p, d, r] if p.is_id("project") && d.is_p('.') && r.is_id("rootProject") => {
                Some(Targets::of(On::Project(":".into())))
            }
            [r] if r.is_id("rootProject") => Some(Targets::of(On::Project(":".into()))),
            [t] if t.kind == Kind::Ident => {
                if let Some(of) = self.bound_to(&t.text, blocks) {
                    return of;
                }
                let own = t.is_id("project") && !self.known.shadowed.contains(&"project");
                let this = t.is_id("this") && self.kotlin && self.is_plain(blocks);
                match own || this {
                    true => self.context(blocks),
                    false => None,
                }
            }
            // `project(":x")`, from the root on.
            [p, o, s, c] if p.is_id("project") && o.is_p('(') && c.is_p(')') => {
                let path = plain_str(s).filter(|p| p.starts_with(':'))?;
                Some(Targets::of(On::Project(path)))
            }
            _ => None,
        }
    }

    /// Whether only one of `blocks` goes over the projects `of`, so that one of
    /// them is the one that a declaration is for.
    fn told_apart(&self, of: &Targets, blocks: &[Block]) -> bool {
        let Targets::These(all) = of else {
            return *of != Targets::Unknown;
        };
        if matches!(all.as_slice(), [one] if one.only().is_some()) {
            return true;
        }
        let same = |b: &&Block| {
            step(1);
            let own = match &b.listed {
                Some(l) => l == all,
                None => match self.run_for(b) {
                    Some(On::Spread(s)) => all.as_slice() == [s],
                    _ => false,
                },
            };
            own || (!b.over.is_empty() && b.over == *all)
        };
        blocks.iter().filter(same).count() < 2
    }

    /// The condition that `e` says, inside `blocks`.
    pub(super) fn condition(&self, e: &[Tok], blocks: &[Block]) -> Cond {
        match e.len() > MAX_TOKS {
            true => Cond::Open,
            false => self.condition_in(e, blocks, 0),
        }
    }

    fn condition_in(&self, e: &[Tok], blocks: &[Block], depth: usize) -> Cond {
        if depth > MAX_DEPTH || has_more(e) {
            return Cond::Open;
        }
        for (at, any) in [('|', true), ('&', false)] {
            let all = parts(e, at);
            if all.len() > 1 {
                let all = all.into_iter();
                let all = all.map(|e| self.condition_in(e, blocks, depth + 1));
                return match any {
                    true => Cond::Any(all.collect()),
                    false => Cond::All(all.collect()),
                };
            }
        }
        if wrapped(e) {
            return self.condition_in(&e[1..e.len() - 1], blocks, depth + 1);
        }
        match e {
            [t] if t.is_id("true") => return Cond::Known(true),
            [t] if t.is_id("false") => return Cond::Known(false),
            [not, rest @ ..] if not.is_p('!') => {
                // `!a.b("x")` and `!(...)`; `!a == b` is another thing.
                return match compared(rest).is_some() {
                    true => Cond::Open,
                    false => self.condition_in(rest, blocks, depth + 1).not(),
                };
            }
            _ => {}
        }
        self.comparison(e, blocks).unwrap_or(Cond::Open)
    }

    /// A single comparison.
    fn comparison(&self, e: &[Tok], blocks: &[Block]) -> Option<Cond> {
        let is = |(of, path): (Targets, bool), test: Test| Cond::Is { of, path, test };
        if let Some((left, sign, right)) = compared(e) {
            let cond = match sign {
                Sign::Same | Sign::Other => {
                    let one = |a: &[Tok], b: &[Tok]| match b {
                        [s] => {
                            let of = self.subject(a, blocks)?;
                            Some(is(of, Test::In(vec![plain_str(s)?])))
                        }
                        _ => None,
                    };
                    let cond = one(left, right).or_else(|| one(right, left));
                    cond.or_else(|| self.same_project(left, right, blocks))?
                }
                Sign::In | Sign::NotIn => {
                    is(self.subject(left, blocks)?, Test::In(strings(right)?))
                }
            };
            return Some(match sign {
                Sign::Other | Sign::NotIn => cond.not(),
                _ => cond,
            });
        }
        // `name.startsWith("x")`, `["a", "b"].contains(name)`, `"a".equals(name)`.
        let mut open = 0usize;
        let end = e.len().checked_sub(1).filter(|&k| e[k].is_p(')'))?;
        let at = (0..=end).rev().find(|&k| {
            step(1);
            if is_close(&e[k]) {
                open += 1;
            } else if e[k].is_open() {
                open = open.saturating_sub(1);
            }
            open == 0
        })?;
        let (word, dot) = (e.get(at.checked_sub(1)?)?, e.get(at.checked_sub(2)?)?);
        let (left, arg) = (e.get(..at - 2)?, e.get(at + 1..end)?);
        if !dot.is_p('.') {
            return None;
        }
        if let [s] = arg
            && let Some(s) = plain_str(s)
        {
            let test = match word.text.as_str() {
                "startsWith" => Test::Starts(s),
                "endsWith" => Test::Ends(s),
                "contains" => Test::Contains(s),
                "equals" => Test::In(vec![s]),
                _ => return None,
            };
            return Some(is(self.subject(left, blocks)?, test));
        }
        let names = match (word.text.as_str(), left) {
            ("contains", l) => strings(l)?,
            ("equals", [s]) => vec![plain_str(s)?],
            _ => return None,
        };
        Some(is(self.subject(arg, blocks)?, Test::In(names)))
    }

    /// `project == rootProject`, `it != project(":x")`.
    fn same_project(&self, a: &[Tok], b: &[Tok], blocks: &[Block]) -> Option<Cond> {
        let path = |of: &Targets| match of {
            Targets::These(all) => match all.as_slice() {
                [one] => one.only().map(str::to_string),
                _ => None,
            },
            _ => None,
        };
        let (a, b) = (self.project(a, blocks)?, self.project(b, blocks)?);
        let (of, path) = match (path(&a), path(&b)) {
            (_, Some(p)) => (a, p),
            (Some(p), None) => (b, p),
            _ => return None,
        };
        let test = Test::In(vec![path]);
        let told = self.told_apart(&of, blocks);
        told.then_some(Cond::Is {
            of,
            path: true,
            test,
        })
    }
}

/// Whether a label of a `switch` can start at `k`: `case 'a': case 'b':`.
fn stmt_start_or_label(v: &View<'_>, k: usize) -> bool {
    stmt_start(v.toks, k) || (k > 0 && v.p(k - 1, ':'))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Sign {
    Same,
    Other,
    In,
    NotIn,
}

/// The two sides of the one comparison at the top of `e`.
fn compared(e: &[Tok]) -> Option<(&[Tok], Sign, &[Tok])> {
    let p = |k: usize, c: char| e.get(k).is_some_and(|t| t.is_p(c));
    let mut open = 0usize;
    let mut found = None;
    let mut k = 0usize;
    while let Some(t) = e.get(k) {
        step(1);
        if t.is_open() {
            open += 1;
        } else if is_close(t) {
            open = open.saturating_sub(1);
        }
        let sign = match t {
            _ if open > 0 => None,
            t if t.is_p('=') && p(k + 1, '=') => Some((Sign::Same, 2)),
            t if t.is_p('!') && p(k + 1, '=') => Some((Sign::Other, 2)),
            t if t.is_p('!') && e.get(k + 1).is_some_and(|t| t.is_id("in")) => {
                Some((Sign::NotIn, 2))
            }
            t if t.is_id("in") => Some((Sign::In, 1)),
            _ => None,
        };
        let Some((sign, n)) = sign else {
            k += 1;
            continue;
        };
        // Of several the last one: what is before it is no name then.
        found = Some((e.get(..k)?, sign, e.get(k + n..)?));
        k += n;
    }
    found
}

/// The project that a condition is asked for.
#[derive(Clone, Copy)]
pub(super) struct Asked<'g> {
    /// The project that the row would be of, unless that is not one that the
    /// block is for.
    pub(super) row: Option<&'g Project>,
    /// The project that the script is run for.
    pub(super) runs: &'g Project,
    /// The one in whose turn it is, when that is known.
    pub(super) turn: Option<&'g Project>,
}

impl Gradle<'_> {
    /// Whether the conditions `at` of the script `k` hold for a declaration for
    /// the projects `to`; `None` when that is not known.
    pub(super) fn holds(
        &self,
        k: usize,
        at: &[usize],
        to: &[Spread],
        of: Asked<'_>,
    ) -> Option<bool> {
        let conds = self.scripts.get(k).map_or(&[][..], |s| &s.facts.conds);
        let mut all = Some(true);
        for c in at {
            match conds.get(*c).and_then(|c| self.cond_holds(c, to, of)) {
                Some(false) => return Some(false),
                Some(true) => {}
                None => all = None,
            }
        }
        all
    }

    /// The same for a declaration.
    pub(super) fn runs(&self, k: usize, d: &RawGradleDep, of: Asked<'_>) -> Option<bool> {
        self.holds(k, &d.conds, &d.to, of)
    }

    fn cond_holds<'g>(&'g self, c: &Cond, to: &[Spread], of: Asked<'g>) -> Option<bool> {
        step(1);
        match c {
            Cond::Known(b) => Some(*b),
            Cond::Open => None,
            Cond::Not(c) => self.cond_holds(c, to, of).map(|b| !b),
            Cond::All(all) => {
                let mut out = Some(true);
                for c in all {
                    match self.cond_holds(c, to, of) {
                        Some(false) => return Some(false),
                        Some(true) => {}
                        None => out = None,
                    }
                }
                out
            }
            Cond::Any(all) => {
                let mut out = Some(false);
                for c in all {
                    match self.cond_holds(c, to, of) {
                        Some(true) => return Some(true),
                        Some(false) => {}
                        None => out = None,
                    }
                }
                out
            }
            Cond::Is {
                of: which,
                path,
                test,
            } => {
                let named = match which {
                    Targets::These(all) => match all.as_slice() {
                        [one] => one.only(),
                        _ => None,
                    },
                    _ => None,
                };
                if let Some(at) = named {
                    return self.path_of(of.runs, at, *path).map(|s| test.holds(&s));
                }
                let p = self.asked(which, to, of)?;
                let known = match path {
                    true => {
                        let plain = self.renamed.get(&p.root).is_none_or(|r| r.is_empty());
                        p.placed == Placed::Known && p.names_read && plain
                    }
                    false => p.named,
                };
                let value = if *path { &p.path } else { &p.name };
                known.then(|| test.holds(value))
            }
            Cond::Later(which) => {
                let turn = self.turn_of(self.asked(which, to, of)?, of.turn?)?;
                Some(turn == std::cmp::Ordering::Greater)
            }
            Cond::Needs(all) => {
                let mut out = Some(true);
                for sps in all {
                    match self.has_any(of.runs, sps) {
                        Some(false) => return Some(false),
                        Some(true) => {}
                        None => out = None,
                    }
                }
                out
            }
            // One that has no script need not be there.
            Cond::There(path) => self.named(of.runs, Some(path)).map(|_| true),
            Cond::Some { around, from, cond } => self.some_holds((around, *from, cond), of),
            Cond::Has { of: which, plugin } => {
                let p = self.asked(which, to, of)?;
                self.has_plugin(p, plugin)
            }
        }
    }

    /// Whether a block over `sps` in a script that is run for `from` runs for some
    /// project.
    fn has_any(&self, from: &Project, sps: &[Spread]) -> Option<bool> {
        let key = (from.root.clone(), from.path.clone(), format!("{sps:?}"));
        step(key.2.len() / 16);
        if let Some(had) = self.any_of.borrow().get(&key) {
            return *had;
        }
        let bare = self.bare_of(&from.root);
        let all = self.projects.iter().filter(|q| q.root == from.root);
        let mut out = Some(false);
        for q in all.chain(bare.iter()) {
            step(1);
            let mut hit = sps.iter().filter(|sp| self.excluded(from, q, sp).is_none());
            let mut hit = hit.by_ref().peekable();
            if hit.peek().is_none() {
                continue;
            }
            if hit.any(|sp| !self.may_exclude(from, q, sp)) {
                out = Some(true);
                break;
            }
            out = None;
        }
        let known = self.layout(&from.root).is_none_or(super::Layout::names_all);
        let known = known && !self.has_more_bare(&from.root);
        let out = out.filter(|has| *has || known);
        self.any_of.borrow_mut().insert(key, out);
        out
    }

    /// Whether `cond` holds for one of the projects of `around` that the row is
    /// reached from.
    fn some_holds(
        &self,
        (around, by, cond): (&Spread, From, &Cond),
        of: Asked<'_>,
    ) -> Option<bool> {
        let root = &of.runs.root;
        let bare = self.bare_of(root);
        let all = self.projects.iter().filter(|q| q.root == *root);
        let all = all.chain(bare.iter());
        // It is asked for each row.
        if self.projects.len() + bare.len() > MAX_AROUND {
            return None;
        }
        let row = match by {
            From::Any => None,
            From::Above(itself) => Some((of.row?, itself)),
        };
        let mut out = Some(false);
        for q in all {
            step(1);
            if let Some((p, itself)) = row {
                if p.placed != Placed::Known || q.placed != Placed::Known {
                    out = None;
                    continue;
                }
                if !super::is_in(&p.path, &q.path, itself) {
                    continue;
                }
            }
            if self.excluded(of.runs, q, around).is_some() {
                continue;
            }
            let of = Asked {
                row: Some(q),
                runs: of.runs,
                turn: None,
            };
            let sure = !self.may_exclude(of.runs, q, around);
            match self.cond_holds(cond, std::slice::from_ref(around), of) {
                Some(true) if sure => return Some(true),
                Some(false) => {}
                _ => out = None,
            }
        }
        out
    }

    /// The one of `which` that the row is of.
    fn asked<'g>(&'g self, which: &Targets, to: &[Spread], of: Asked<'g>) -> Option<&'g Project> {
        let one = match which {
            Targets::These(all) if all.len() == 1 => all[0].only(),
            _ => None,
        };
        if one == Some(":") {
            return self.root_project(&of.runs.root).filter(|r| r.path == ":");
        }
        if one.is_some() {
            return self.named(of.runs, one);
        }
        match which {
            Targets::Own => Some(of.runs),
            Targets::These(all) if all.as_slice() == to => of.row,
            _ => None,
        }
    }

    /// The path of the project `at`, by that in the script of `from`, or its
    /// name.
    fn path_of(&self, from: &Project, at: &str, path: bool) -> Option<String> {
        if at == ":" {
            return match path {
                true => Some(":".into()),
                false => {
                    let root = self.root_project(&from.root)?;
                    (root.path == ":" && root.named).then(|| root.name.clone())
                }
            };
        }
        // A script names a project by the path that it has in the end, so the last part
        // of that is its name, also when the settings give it one.
        let placed = from.placed == Placed::Known || at.starts_with(':');
        if !(from.names_read && placed) {
            return None;
        }
        let whole = super::absolute(from, at);
        Some(match path {
            true => whole,
            false => whole.rsplit(':').next()?.to_string(),
        })
    }

    /// Whether the project `p` has the plugin `id`.
    pub(super) fn has_plugin(&self, p: &Project, id: &str) -> Option<bool> {
        self.opaque.as_ref()?;
        let key = (p.root.clone(), p.path.clone(), p.script, id.to_string());
        if let Some(had) = self.has.borrow().get(&key) {
            return *had;
        }
        // One that waits for another one in turn is not followed.
        self.has.borrow_mut().insert(key.clone(), None);
        let has = self.look_for(p, id);
        self.has.borrow_mut().insert(key, has);
        has
    }

    fn look_for(&self, p: &Project, id: &str) -> Option<bool> {
        let mut all = true;
        let is = |found: &str| found == id || brings(found).is_some_and(|b| b.contains(&id));
        if self.runs_for(p).over {
            return None;
        }
        let own = self.scripts_for(p).into_iter();
        for (_, s, sure) in own.filter(|(from, ..)| super::runs::is_same(from, p)) {
            let f = self.scripts.get(s).map(|s| &s.facts)?;
            for u in &f.uses {
                step(1);
                if !matches!(u.on, On::Own) {
                    continue;
                }
                let of = Asked {
                    row: Some(p),
                    runs: p,
                    turn: None,
                };
                let runs = self.holds(s, &u.conds, &[], of);
                if runs == Some(false) {
                    continue;
                }
                match self.plugin_id(p, &u.named) {
                    Some(found) => {
                        if is(&found) && sure && runs == Some(true) {
                            return Some(true);
                        }
                        let own = self.convention_of(s, &found).is_some();
                        all &= !is(&found) && (own || brings(&found).is_some());
                    }
                    None => all = false,
                }
            }
        }
        // What the scripts of others give it.
        for (from, s, always) in self.scripts_for(p) {
            let Some(f) = self.scripts.get(s).map(|s| &s.facts) else {
                continue;
            };
            for u in &f.uses {
                step(1);
                let sp = match &u.on {
                    On::Own => continue,
                    On::Spread(sp) => sp.clone(),
                    On::Project(path) => Spread::one(path.clone()),
                    On::Others => {
                        all = false;
                        continue;
                    }
                };
                if self.excluded(from, p, &sp).is_some() {
                    continue;
                }
                let of = Asked {
                    row: Some(p),
                    runs: from,
                    turn: None,
                };
                let runs = self.holds(s, &u.conds, std::slice::from_ref(&sp), of);
                if runs == Some(false) {
                    continue;
                }
                let sure = always && runs == Some(true) && !self.may_exclude(from, p, &sp);
                match self.plugin_id(from, &u.named) {
                    Some(found) => {
                        if is(&found) && sure {
                            return Some(true);
                        }
                        let own = self.convention_of(s, &found).is_some();
                        all &= !is(&found) && (own || brings(&found).is_some());
                    }
                    None => all = false,
                }
            }
        }
        let read = p.placed == Placed::Known && !self.noted.contains(&p.script);
        let opaque = self.opaque.as_ref().is_none_or(|o| o.contains(&p.root));
        (all && read && !opaque).then_some(false)
    }

    /// Whether `p` has a plugin that makes a publication by itself, or can have
    /// one of the code of the build, when that makes some.
    pub(super) fn publishes_itself(&self, p: &Project) -> bool {
        let builds = [None, Some(p.root.clone())];
        let code = builds.iter().any(|b| self.code_publishes.contains(b));
        let mut all = self.scripts_for(p).into_iter();
        all.any(|(from, s, _)| {
            let uses = self.scripts.get(s).map(|s| s.facts.uses.as_slice());
            let at = self.itself.get(&s).map_or(&[][..], Vec::as_slice);
            // Behind the cap a project is one of which it is not known.
            at.len() > MAX_ITSELF
                || at.iter().any(|&n| {
                    step(1);
                    let Some(u) = uses.and_then(|all| all.get(n)) else {
                        return false;
                    };
                    let for_it = match &u.on {
                        On::Own => super::runs::is_same(from, p),
                        On::Spread(sp) => self.excluded(from, p, sp).is_none(),
                        On::Project(path) => {
                            let one = Spread::one(path.clone());
                            self.excluded(from, p, &one).is_none()
                        }
                        On::Others => true,
                    };
                    let id = self.plugin_id(from, &u.named);
                    for_it && (code || id.as_deref().is_some_and(by_itself))
                })
        })
    }

    /// The id of the plugin that the script of `p` names.
    pub(super) fn plugin_id(&self, p: &Project, named: &Named) -> Option<String> {
        match named {
            Named::Id(id) => Some(id.clone()),
            Named::Alias(catalog, alias) => {
                let c = self.catalog(p, catalog.as_deref().unwrap_or("libs"))?;
                Some(c.plugins.get(&super::alias_key(alias))?.id.clone())
            }
            Named::Class(name) => plugin_of_class(name).map(str::to_string),
            Named::Computed => None,
        }
    }

    /// Fill what [`Self::has_plugin`] asks for.
    pub(super) fn index_plugins(&mut self) {
        let mut opaque: HashSet<String> = HashSet::new();
        for (root, &s) in &self.settings {
            let f = self.scripts.get(s).map(|s| &s.facts);
            if f.is_none_or(|f| !f.uses.is_empty() || !f.apply_from.is_empty() || f.for_projects) {
                opaque.insert(root.clone());
            }
        }
        let mut declares: HashSet<String> = HashSet::new();
        let mut marking: HashSet<String> = HashSet::new();
        let mut itself: HashMap<usize, Vec<usize>> = HashMap::new();
        // Each script is looked at once for each build.
        let mut seen: HashSet<(&str, usize)> = HashSet::new();
        for p in &self.projects {
            let own = p.conventions.iter().copied().chain([p.script]);
            let mut all: Vec<usize> = own.filter(|&s| seen.insert((&p.root, s))).collect();
            while let Some(s) = all.pop() {
                step(1);
                let Some(f) = self.scripts.get(s).map(|s| &s.facts) else {
                    continue;
                };
                // One that is not known can apply more, also to others.
                let known = |u: &Applied| {
                    step(1);
                    self.plugin_id(p, &u.named).is_some_and(|id| {
                        brings(&id).is_some() || self.convention_of(s, &id).is_some()
                    })
                };
                let next = self.places.froms.get(s).into_iter().flatten();
                let all_here = next.clone().enumerate().all(|(n, t)| {
                    t.is_some() || f.froms.get(n).is_some_and(|a| self.has_near(p, s, n, a))
                });
                let here = all_here && !f.by_value;
                if !here || !f.uses.iter().all(known) {
                    opaque.insert(p.root.clone());
                }
                let ids = |u: &Applied| self.plugin_id(p, &u.named);
                let marks = |u: &Applied| ids(u).is_some_and(|id| MARKS.contains(&&*id));
                if f.uses.iter().any(marks) {
                    marking.insert(p.root.clone());
                }
                let all_uses = f.uses.iter().enumerate();
                let asked =
                    all_uses.filter(|(_, u)| ids(u).is_none_or(|id| by_itself(&id)) || !known(u));
                let asked: Vec<usize> = asked.map(|(n, _)| n).take(MAX_ITSELF + 1).collect();
                if !asked.is_empty() {
                    itself.entry(s).or_insert(asked);
                }
                if f.pubs.iter().any(super::pubs::Declared::makes) {
                    declares.insert(p.root.clone());
                }
                all.extend(next.flatten().filter(|s| seen.insert((&p.root, **s))));
            }
        }
        self.declares = declares;
        self.itself = itself;
        self.marks = marking;
        self.opaque = Some(opaque);
    }
}
