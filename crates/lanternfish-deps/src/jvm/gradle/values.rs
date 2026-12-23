//! What is known of the value of a variable.
//!
//! The scanner keeps the last value that a script gives a variable, and
//! [`super::Gradle::lookup_var`] takes that of the nearest script. A script is
//! not run, so this is one value that the variable can have. [`Values`] says
//! for which names there may be another, and the one place that looks a
//! variable up says so of each value it gives: a package that is named with
//! such a value makes the module one that is not read in full, a version is
//! one that needs evaluation.

use std::collections::{HashMap, HashSet};

use super::rule::{View, assigns};
use super::{Kind, RawGradleDep, Tok, Val, idents_of, split_notation};
use crate::work::step;

/// Names whose value in the script, or in one that sees it, is not certain.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(in crate::jvm) struct Values {
    /// Given more than one value, or one that the scanner did not see.
    pub(super) many: HashSet<String>,
    /// Given one in code that need not run: a branch, a loop, a closure.
    /// Without it the variable has the value of another script.
    pub(super) maybe: HashSet<String>,
    /// Given one in another project.
    pub(super) away: HashSet<String>,
    /// A parameter, or the variable of a loop.
    bound: HashSet<String>,
    /// Where each of these holds, in the order of the first token.
    scopes: Vec<(String, usize, usize)>,
}

/// The variable that `a.b` starts with.
pub(super) fn first_word(name: &str) -> &str {
    name.split('.').next().unwrap_or(name)
}

/// Blocks whose code runs, for the project of the script.
const RUNS: &[&str] = &["allprojects", "buildscript", "ext", "extra"];

/// Blocks for other projects.
const AWAY: &[&str] = &["allprojects", "configure", "project", "subprojects"];

/// What a property that is set on it belongs to the project of the script.
const OWN: &[&str] = &["buildscript", "delegate", "ext", "extra", "project", "this"];

/// Most tokens of a loop without brackets in which its variable is known.
const MAX_LOOP: usize = 64;

/// What the block around a token says of an assignment there.
#[derive(Debug, Clone, Copy, Default)]
struct Block {
    maybe: bool,
    away: bool,
}

impl Values {
    /// Whether a name that `w` is part of can be another in this script.
    pub(super) fn changes(&self, w: &str) -> bool {
        w == "it" || self.many.contains(w) || self.bound.contains(w)
    }

    pub(super) fn of(v: &View<'_>, vars: &HashMap<String, Val>) -> Self {
        let mut out = Values::default();
        let seen: HashSet<&str> = vars
            .keys()
            .flat_map(|k| [k.as_str(), first_word(k)])
            .collect();
        // By name: the one literal that it is given.
        let mut given: HashMap<&str, Option<&str>> = HashMap::new();
        let mut open: Vec<Block> = Vec::new();
        let mut now = Block::default();
        for (i, t) in v.toks.iter().enumerate() {
            step(1);
            if t.is_p('{') {
                open.push(now);
                now = block(v, i, now);
                // `{ a, b -> ...`. The next bracket ends the look.
                let part = |t: &&Tok| {
                    t.kind == Kind::Ident
                        || [',', ':', '.', '?', '(', ')'].iter().any(|&c| t.is_p(c))
                };
                let names = v.toks.get(i + 1..).unwrap_or(&[]).iter().take_while(part);
                let n = names.clone().count();
                step(n);
                if v.p(i + 1 + n, '-') && v.p(i + 2 + n, '>') {
                    let end = v.pair(i).unwrap_or(v.toks.len());
                    for t in names.filter(|t| t.kind == Kind::Ident) {
                        out.bind(&t.text, i, end);
                    }
                }
                continue;
            }
            if t.is_p('}') {
                now = open.pop().unwrap_or_default();
                continue;
            }
            if t.is_p('(') {
                out.parameters(v, i);
                continue;
            }
            let Some(set) = assignment(v, i) else {
                continue;
            };
            let name = set.name;
            out.many.extend(set.of.map(str::to_string));
            let before = given.insert(name, set.value);
            let other = before.is_some_and(|b| b.is_none() || b != set.value);
            if set.adds || other || set.of.is_some() || !seen.contains(name) {
                out.many.insert(name.to_string());
            }
            if now.maybe {
                out.maybe.insert(name.to_string());
            }
            if now.away || set.away {
                out.away.insert(name.to_string());
            }
        }
        out
    }

    fn bind(&mut self, name: &str, from: usize, to: usize) {
        self.bound.insert(name.to_string());
        self.scopes.push((name.to_string(), from, to));
    }

    /// The names in the brackets at `i`, when they are parameters:
    /// `for (x in ...)`, `def f(x)`, `T f(x) {`; and those of
    /// `def (x, y) = ...`, which are given a value.
    fn parameters(&mut self, v: &View<'_>, i: usize) {
        let Some(b) = v.back(i, 1) else { return };
        let all = ["def", "val", "var"].iter().any(|w| b.is_id(w));
        let params = all
            || ["for", "catch"].iter().any(|w| b.is_id(w))
            || (b.kind == Kind::Ident
                && v.back(i, 2).is_some_and(|b| b.kind == Kind::Ident)
                && v.pair(i)
                    .is_some_and(|c| v.p(c + 1, '{') || v.p(c + 1, '=')));
        if !params {
            return;
        }
        let end = scope_end(v, i);
        let mut deep = 0usize;
        for n in v.toks.get(i + 1..).unwrap_or(&[]) {
            step(1);
            deep += usize::from(n.is_p('('));
            if deep >= 3 || n.is_p(')') || n.is_p('{') || n.is_id("in") {
                break;
            }
            if n.kind == Kind::Ident {
                match all {
                    true => {
                        self.many.insert(n.text.clone());
                    }
                    false => self.bind(&n.text, i, end),
                }
            }
        }
    }

    /// Say of each declaration which of the names it is made with are those
    /// of a parameter around it. Both are in the order of the script.
    pub(super) fn bind_all(&self, deps: &mut [RawGradleDep]) {
        let mut scopes = self.scopes.iter().peekable();
        // By name: where the parameters of that name end, the inner last.
        let mut open: HashMap<&str, Vec<usize>> = HashMap::new();
        for d in deps {
            while let Some((name, _, end)) = scopes.next_if(|s| s.1 <= d.at) {
                step(1);
                let ends = open.entry(name).or_default();
                while ends.last().is_some_and(|&e| e < *end) {
                    ends.pop();
                }
                ends.push(*end);
            }
            if open.is_empty() {
                continue;
            }
            let mut bound = Vec::new();
            for t in d.args.iter().flatten() {
                step(1);
                if t.kind == Kind::Punct || (t.kind == Kind::Str && !t.interp) {
                    continue;
                }
                for w in idents_of(&t.text) {
                    let Some(ends) = open.get_mut(w) else {
                        continue;
                    };
                    while ends.last().is_some_and(|&e| e < d.at) {
                        ends.pop();
                    }
                    if !ends.is_empty() {
                        bound.push(w.to_string());
                    }
                }
            }
            d.bound = bound;
        }
    }
}

/// Where the parameters in the brackets at `i` are known: to the end of the
/// block after these, or of the line.
fn scope_end(v: &View<'_>, i: usize) -> usize {
    let Some(c) = v.pair(i) else {
        return v.toks.len();
    };
    if v.p(c + 1, '{') {
        return v.pair(c + 1).unwrap_or(v.toks.len());
    }
    let first = v.toks.get(c + 1).map(|t| t.line);
    let line = (c + 1..c + 1 + MAX_LOOP).find(|&k| {
        step(1);
        v.toks.get(k).map(|t| t.line) != first
    });
    line.unwrap_or(c + 1 + MAX_LOOP)
}

/// What the block at `i` says, which is in one that says `out`.
fn block(v: &View<'_>, i: usize, out: Block) -> Block {
    let head = v.head(i);
    let word = head.word.map_or("", |w| v.text(w));
    Block {
        maybe: out.maybe || !RUNS.contains(&word),
        away: out.away || AWAY.contains(&word) || other_project(v, head.start),
    }
}

/// Whether the chain at `start` is for another project than the script's.
fn other_project(v: &View<'_>, start: usize) -> bool {
    match v.text(start) {
        "evaluationDependsOn" | "findProject" | "parent" | "rootProject" => true,
        "project" => v.p(start + 1, '('),
        _ => false,
    }
}

/// A variable or a property that is given a value.
struct Set<'t> {
    name: &'t str,
    /// The variable whose property it is, when that is not a project.
    of: Option<&'t str>,
    /// A plain string.
    value: Option<&'t str>,
    /// `+=`: the value is more than this.
    adds: bool,
    /// Of another project.
    away: bool,
}

/// The string at `k`, when nothing of the statement follows it.
fn literal<'t>(v: &View<'t>, k: usize, end: bool) -> Option<&'t str> {
    let x = v.toks.get(k).filter(|x| x.kind == Kind::Str)?;
    let alone = match v.toks.get(k + 1) {
        _ if end => v.p(k + 1, ')'),
        None => true,
        Some(n) => n.line > x.line || n.is_p(';') || n.is_p('}'),
    };
    alone.then_some(x.text.as_str())
}

/// Whether the value at `k` is the same property of another project:
/// `ext.x = rootProject.x`.
fn copies(v: &View<'_>, name: usize, mut k: usize) -> bool {
    let first = k;
    while ["ext", "extra", "parent", "project", "rootProject"].contains(&v.text(k))
        && v.p(k + 1, '.')
    {
        step(1);
        k += 2;
    }
    let ends = match (v.toks.get(k), v.toks.get(k + 1)) {
        (Some(t), Some(n)) => n.line > t.line && !n.is_p('.') || n.is_p('}') || n.is_p(';'),
        (t, None) => t.is_some(),
        _ => false,
    };
    k > first && ends && v.text(k) == v.text(name)
}

/// The assignment at `i`: at the `=` of `x = `, `ext.x = `, `ext["x"] = `,
/// `x += ` and `x.y = `, or at the name of the function in `ext.set("x", v)`,
/// `setProperty("x", v)` and `x.put("y", v)`, or at `by extra(v)`.
fn assignment<'t>(v: &View<'t>, i: usize) -> Option<Set<'t>> {
    let t = v.toks.get(i)?;
    // The word that the name at `k`, or the bracket there, hangs on.
    let owner = |k: usize, dot: bool| -> Option<usize> {
        match dot {
            true => k.checked_sub(2).filter(|_| v.p(k - 1, '.')).map(|b| {
                if v.p(b, '?') {
                    b - usize::from(b > 0)
                } else {
                    b
                }
            }),
            false => k.checked_sub(1),
        }
    };
    let set = |name: usize, of: Option<usize>, value, adds| {
        let word = of.map(|k| v.text(k));
        let start = of.map(|k| v.chain_start(k));
        let on = word.is_some_and(|w| ["ext", "extra"].contains(&w));
        let away = start.is_some_and(|s| other_project(v, s) || (on && !OWN.contains(&v.text(s))));
        let of = word.filter(|w| {
            !["ext", "extra", "project", "rootProject", "this"].contains(w) && !w.is_empty()
        });
        Some(Set {
            name: v.text(name),
            of,
            value,
            adds,
            away,
        })
    };
    if t.is_p('=') && assigns(v, i) {
        let mut at = i.checked_sub(1)?;
        let adds = ['+', '-', '*'].iter().any(|&c| v.p(at, c));
        if adds {
            at = i.checked_sub(2)?;
        }
        if v.p(at, ']') {
            let open = v.pair(at)?;
            return set(
                at.checked_sub(1)?,
                owner(open, false),
                literal(v, i + 1, false),
                adds,
            );
        }
        // `f(x = 1)` names an argument in Kotlin.
        let argument = at > 0 && (v.p(at - 1, '(') || v.p(at - 1, ','));
        if v.kotlin && argument || copies(v, at, i + 1) {
            return None;
        }
        return set(at, owner(at, true), literal(v, i + 1, false), adds);
    }
    if ["put", "set", "setProperty"].iter().any(|w| t.is_id(w)) {
        let name = i + 1 + usize::from(v.p(i + 1, '('));
        let named = v.toks.get(name).is_some_and(|n| n.kind == Kind::Str);
        if named && v.p(name + 1, ',') {
            return set(
                name,
                owner(i, true),
                literal(v, name + 2, name > i + 1),
                false,
            );
        }
    }
    if t.is_id("by") && v.id(i + 1, "extra") && v.p(i + 2, '(') {
        return set(i.checked_sub(1)?, None, literal(v, i + 3, true), false);
    }
    None
}

/// Whether the package that the declaration `args` names hangs on a name
/// that `changes`.
pub(super) fn hangs_on(args: &[Tok], changes: &impl Fn(&str) -> bool) -> bool {
    let of = |k: usize| -> Option<&str> {
        let sep = args.get(k.checked_sub(1)?)?;
        (sep.is_p(':') || sep.is_p('='))
            .then(|| args.get(k.checked_sub(2)?).map(|t| t.text.as_str()))?
    };
    args.iter().enumerate().any(|(k, t)| {
        step(1);
        match t.kind {
            // `group: g, name: n`.
            Kind::Ident => matches!(of(k), Some("group" | "name")) && changes(&t.text),
            Kind::Str if t.interp && t.text.contains('$') && of(k) != Some("version") => {
                let parts = split_notation(&t.text);
                parts
                    .iter()
                    .take(2)
                    .any(|p| templates(p).any(|e| idents_of(e).any(changes)))
            }
            _ => false,
        }
    })
}

/// The expressions of the templates in `s`: `a` of `$a`, `a.b` of `${a.b}`.
fn templates(s: &str) -> impl Iterator<Item = &str> {
    s.split('$')
        .skip(1)
        .map(|part| match part.strip_prefix('{') {
            Some(p) => p.split_once('}').map_or(p, |(e, _)| e),
            None => part
                .split(|c: char| !(c.is_alphanumeric() || c == '_'))
                .next()
                .unwrap_or(""),
        })
}
