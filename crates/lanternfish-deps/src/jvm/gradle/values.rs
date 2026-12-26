//! What is known of the value of a variable.
//!
//! A script is not run. The scanner keeps the last value that a script gives
//! a variable, and [`super::given`] finds the scripts and property files that
//! can give a project one. A value is certain only when every place that can
//! set the name is known and they agree. So [`Values`] lists the few forms
//! that are understood ([`assignment`]); a name that is given a value in any
//! other way has more than one ([`Values::many`]), and code that sets names
//! which it does not say ([`names_unknown`]) makes every name uncertain.
//!
//! **Whose property it is** follows the same rule. A script can set one in
//! any project of the build, and there are more ways to get at a project than
//! can be listed. So the ways that are listed are those that stay with the
//! project of the script: the blocks in [`same_project`] and the words before
//! a property in [`LINKS`]. In any other block, and behind any other word, a
//! value is one that some project of the build may get.
//!
//! A package that is named with such a value makes the module one that is not
//! read in full, a version is one that needs evaluation.

use std::collections::{HashMap, HashSet};

use super::rule::{View, assigns};
use super::{Kind, RawGradleDep, Tok, Val, idents_of, split_notation, stmt_start};
use crate::work::step;

/// Names whose value in the script, or in one that sees it, is not certain.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(in crate::jvm) struct Values {
    /// Given more than one value, or one that the scanner did not see.
    pub(super) many: HashSet<String>,
    /// Given one in code that need not run: a branch, a loop, a closure.
    /// Without it the variable has the value of another script.
    pub(super) maybe: HashSet<String>,
    /// Given one in a project that may be another one: the plain string, when
    /// it is always that.
    pub(super) away: HashMap<String, Option<String>>,
    /// Given to every other project, by a block over all that the script
    /// always runs: where it does so first, and the plain string, when it is
    /// always that.
    pub(super) spread: HashMap<String, (usize, Option<String>)>,
    /// Given that of another project in others: `subprojects { ext.x =
    /// rootProject.x }`.
    pub(super) copied: HashSet<String>,
    /// Given one as a property, beside a variable of the script.
    pub(super) extra: HashSet<String>,
    /// Used before the script gives it a value.
    pub(super) late: HashSet<String>,
    /// By name: where the script first gives it a value, when it is late.
    pub(super) from: HashMap<String, usize>,
    /// Handed on as a whole, so that what is in it can change elsewhere.
    pub(super) shared: HashSet<String>,
    /// Sets properties of its project whose names are not known.
    pub(super) opaque: bool,
    /// The same for projects that may be others.
    pub(super) opaque_away: bool,
    /// Has other projects evaluated before the end of the script: from where
    /// on. In a block it is where the outermost one starts, since a block
    /// over projects gets to the next one after it.
    pub(super) turns: Option<usize>,
    /// Has one evaluated by `x.evaluate()`, which does not see to the projects
    /// above that one.
    pub(super) jumps: bool,
    /// The lines with an `apply` that may be for other projects, and those
    /// with one that need not run.
    pub(super) apply_away: HashSet<u32>,
    pub(super) apply_maybe: HashSet<u32>,
    /// A parameter, or the variable of a loop.
    bound: HashSet<String>,
    /// Where each of these holds, in the order of the first token.
    scopes: Vec<(String, usize, usize)>,
    /// The same by name, [`MAX_DECLARED`] at most.
    bound_at: HashMap<String, Vec<(usize, usize)>>,
    /// By name: the blocks that declare a variable with it. The scanner does
    /// not see each of them: `def (a, b) = f()`, `final a = '1'`.
    /// With whether it is given a value there.
    declared: HashMap<String, Vec<(usize, usize, bool)>>,
    /// By name of [`EACH`]: where the script first gives its own project a
    /// value, and the plain string, when it is always that.
    pub(super) each: HashMap<String, (usize, Option<String>)>,
    /// By name: where a variable of the script is first given its value. One
    /// that is given another later is in `many`.
    pub(super) made: HashMap<String, Made>,
}

/// Where a variable is given its value.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct Made {
    /// The `=` or the `by` before the value.
    pub(super) at: usize,
    /// The block for other projects that this is in, see [`Nested`].
    pub(super) block: Option<usize>,
}

/// Blocks that can stand in each other, in the order of their first tokens.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(super) struct Nested {
    /// The first and the last token, and the block around it.
    all: Vec<(usize, usize, Option<usize>)>,
}

impl Nested {
    /// Add the block from `from` to `to`, which is behind all others or in
    /// them.
    pub(super) fn add(&mut self, from: usize, to: usize) {
        let around = self.around(from);
        self.all.push((from, to, around));
    }

    /// Whether some block has both `a` and `b` in it.
    pub(super) fn both(&self, a: usize, b: usize) -> bool {
        let mut k = self.around(a);
        while let Some((from, to, around)) = k.and_then(|k| self.all.get(k)) {
            step(1);
            if *from <= b && b <= *to {
                return true;
            }
            k = *around;
        }
        false
    }

    /// The innermost block that the token `at` is in.
    pub(super) fn around(&self, at: usize) -> Option<usize> {
        let mut k = self.all.partition_point(|b| b.0 <= at).checked_sub(1);
        while let Some((_, to, around)) = k.and_then(|k| self.all.get(k)) {
            step(1);
            if at <= *to {
                break;
            }
            k = *around;
        }
        k
    }
}

/// The variable that `a.b` starts with.
pub(super) fn first_word(name: &str) -> &str {
    name.split('.').next().unwrap_or(name)
}

/// Blocks whose code runs whatever happens.
const RUNS: &[&str] = &["allprojects", "buildscript", "ext"];

/// The names of the extra properties of a project.
const EXTRA: &[&str] = &["ext", "extra", "extraProperties"];

/// What can stand before a property that is one of the project of the script,
/// also in a chain: `project.ext.x`, `this.project.extensions.extraProperties`.
const LINKS: &[&str] = &[
    "buildscript",
    "delegate",
    "ext",
    "extensions",
    "extra",
    "extraProperties",
    "owner",
    "project",
    "this",
];

/// The same as functions without an argument.
const GETS: &[&str] = &[
    "getExt",
    "getExtensions",
    "getExtraProperties",
    "getProject",
];

/// Functions that run their closure for each of some things and leave the
/// names in it to the code around.
const OVER: &[&str] = &[
    "any",
    "collect",
    "each",
    "eachWithIndex",
    "every",
    "find",
    "findAll",
    "forEach",
    "forEachIndexed",
    "onEach",
    "repeat",
    "times",
];

/// Names that every project has of its own: a parent's are not seen.
pub(super) const EACH: &[&str] = &["description", "group", "status", "version"];

/// Most blocks that are kept for the variables of one name.
const MAX_DECLARED: usize = 16;

/// Functions that give the property they are told the name of a value.
const SETS: &[&str] = &["put", "set", "setProperty", "setVariable"];

/// What only reads a map.
const READS_MAP: &[&str] = &[
    "any",
    "collect",
    "collectEntries",
    "containsKey",
    "containsValue",
    "each",
    "entrySet",
    "every",
    "find",
    "findAll",
    "forEach",
    "get",
    "isEmpty",
    "keySet",
    "size",
    "toString",
    "values",
];

/// Most tokens of a loop without brackets in which its variable is known.
const MAX_LOOP: usize = 64;

/// What the block around a token says of an assignment there.
#[derive(Debug, Clone, Copy, Default)]
struct Block {
    maybe: bool,
    /// Not known to be of the project of the script.
    away: bool,
    /// The names that are set in it are properties: `ext { ... }`.
    extra: bool,
    /// It runs before the rest of the script.
    first: bool,
    /// At the top of the script.
    top: bool,
    /// Directly in an `allprojects` or `subprojects` block at the top.
    spread: bool,
    /// `ext` is a variable of the code.
    shadowed: bool,
    /// In a class, where a name alone is nothing of a project.
    class: bool,
    /// In a function, which sees no variable of the script.
    method: bool,
    /// In code that a branch without brackets, or what leaves the code around
    /// it, can keep from running.
    gated: bool,
    /// The block of an `if`, a loop and the like.
    control: bool,
    /// The block of a loop or a `switch`.
    ends: bool,
    /// What can leave the code up to here, so that the rest need not run.
    left: Left,
}

/// How far code that need not run to its end is left.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord)]
enum Left {
    #[default]
    No,
    /// `break`, `continue`: the loop.
    Loop,
    /// `return`: the closure, the function or the script.
    All,
}

impl Block {
    /// The block around `self`, which ends here.
    fn close(self, out: Block) -> Block {
        let left = match self.left {
            _ if !self.control => Left::No,
            Left::Loop if self.ends => Left::No,
            left => left,
        };
        Block {
            left: out.left.max(left),
            ..out
        }
    }
}

/// The end of the statement that an `if`, a loop or an `else` at `i` is for,
/// when that has no brackets.
pub(super) fn branch_end(v: &View<'_>, i: usize) -> Option<usize> {
    let from = match v.text(i) {
        "else" | "do" => i + 1,
        "for" | "if" | "while" => v.pair(i + 1).filter(|_| v.p(i + 1, '('))? + 1,
        _ => return None,
    };
    let word = v.toks.get(i).is_some_and(|t| t.kind == Kind::Ident);
    let member = i > 0 && v.p(i - 1, '.');
    // The end of `do { ... } while (x)`; and a branch in the branch, which has
    // an end of its own.
    let next = v.toks.get(from)?;
    let inner = next.kind == Kind::Ident && super::places::is_control(&next.text);
    if !word || member || next.is_p('{') || next.is_p(';') || inner {
        return None;
    }
    Some(super::logical_end(v.toks, v.m, from, false))
}

/// Whether what starts at `start` is a part of an expression that need not
/// get to it: `x && (ext.a = 1)`, `x ? ext.set("a", 1) : 2`.
fn in_expression(v: &View<'_>, start: usize) -> bool {
    let before = start.checked_sub(1);
    before.is_some_and(|b| ['(', '&', '|', '?', ':'].iter().any(|&c| v.p(b, c)))
}

/// The first token of the assignment `set`, which was found at `i`.
fn set_start(v: &View<'_>, i: usize, set: &Set<'_>) -> usize {
    match v.p(i, '=') {
        true if set.at > 1 && v.p(set.at - 1, '[') => v.chain_start(set.at - 2),
        true => v.chain_start(set.at),
        // `val x: String? by extra("1")`.
        false if v.id(i, "by") => set.at,
        false => v.chain_start(i),
    }
}

/// Whether the code has a variable of its own with the name `ext`:
/// `def ext = ...`, `Type ext`.
fn shadows(v: &View<'_>) -> bool {
    v.toks.iter().enumerate().any(|(i, t)| {
        step(1);
        t.is_id("ext")
            && v.back(i, 1).is_some_and(|b| {
                b.kind == Kind::Ident && b.line == t.line && !super::rule::is_keyword(&b.text)
                    || ["def", "val", "var"].iter().any(|w| b.is_id(w))
            })
            && (v.p(i + 1, '=') || v.p(i + 1, ',') || v.p(i + 1, ')'))
    })
}

impl Values {
    /// Whether a name that `w` is part of can be another in this script.
    pub(super) fn changes(&self, w: &str) -> bool {
        w == "it" || self.many.contains(w) || self.bound.contains(w)
    }

    /// Whether the script declares a variable `w` that holds at the token
    /// `at`.
    pub(super) fn declares(&self, w: &str, at: Option<usize>) -> bool {
        let all = self.declared.get(w).map(Vec::as_slice).unwrap_or(&[]);
        step(all.len());
        all.len() >= MAX_DECLARED || {
            let mut all = all.iter();
            all.any(|&(from, to, _)| at.is_none_or(|a| from <= a && a <= to))
        }
    }

    /// Whether a variable `w` that is given its value where it is declared
    /// holds at the token `at`.
    pub(super) fn holds(&self, w: &str, at: Option<usize>) -> bool {
        let all = self.declared.get(w).map(Vec::as_slice).unwrap_or(&[]);
        step(all.len());
        let mut all = all.iter();
        at.is_some_and(|a| all.any(|&(from, to, given)| given && from <= a && a <= to))
    }

    /// The parameters and the variables that the code declares, with the
    /// place in which each holds.
    fn declarations(&mut self, v: &View<'_>) {
        let mut open: Vec<usize> = Vec::new();
        for (i, t) in v.toks.iter().enumerate() {
            step(1);
            if t.is_p('{') {
                let end = v.pair(i).unwrap_or(v.toks.len());
                open.push(end);
                // `{ a, b -> ...`. The next bracket ends the look.
                let part = |t: &&Tok| {
                    t.kind == Kind::Ident
                        || [',', ':', '.', '?', '(', ')'].iter().any(|&c| t.is_p(c))
                };
                let names = v.toks.get(i + 1..).unwrap_or(&[]).iter().take_while(part);
                let n = names.clone().count();
                step(n);
                if v.p(i + 1 + n, '-') && v.p(i + 2 + n, '>') {
                    for t in names.filter(|t| t.kind == Kind::Ident) {
                        self.bind(&t.text, i, end);
                    }
                }
            } else if t.is_p('}') {
                open.pop();
            } else if t.is_p('(') {
                let end = open.last().copied().unwrap_or(v.toks.len());
                self.parameters(v, i, end);
            } else if declaration(v, i) {
                let end = open.last().copied().unwrap_or(v.toks.len());
                self.declare(&t.text, i, end, v.p(i + 1, '='));
            }
        }
    }

    fn declare(&mut self, name: &str, from: usize, to: usize, given: bool) {
        let all = self.declared.entry(name.to_string()).or_default();
        if all.len() < MAX_DECLARED {
            all.push((from, to, given));
        }
    }

    /// `foreign`: the blocks for other projects.
    pub(super) fn of(v: &View<'_>, vars: &HashMap<String, Val>, foreign: &Nested) -> Self {
        let mut out = Values::default();
        out.declarations(v);
        let code = Code::new(v, &out);
        let seen: HashSet<&str> = vars
            .keys()
            .flat_map(|k| [k.as_str(), first_word(k)])
            .collect();
        // Names that hold a map: something can be put in it.
        let maps: HashSet<&str> = vars
            .keys()
            .filter_map(|k| k.split_once('.').map(|(m, _)| m))
            .collect();
        // By name: the one literal that it is given.
        let mut given: HashMap<&str, Option<&str>> = HashMap::new();
        // By name, whether it is used in what runs first and in the rest, up
        // to here; and whether it is set there.
        let mut used: [HashSet<&str>; 2] = Default::default();
        let mut set_in: [HashSet<&str>; 2] = Default::default();
        let mut open: Vec<Block> = Vec::new();
        let mut now = Block {
            shadowed: shadows(v),
            top: true,
            ..Block::default()
        };
        let mut import = 0u32;
        // Where the last statement ends that need not run.
        let mut branch = 0usize;
        for (i, t) in v.toks.iter().enumerate() {
            step(1);
            if (t.is_id("import") || t.is_id("package")) && stmt_start(v.toks, i) {
                import = t.line;
            }
            if t.line == import {
                // More can stand on the line of an import.
                import = if t.is_p(';') { 0 } else { import };
                continue;
            }
            if t.is_p('}') {
                now = open.pop().map_or(now, |out| now.close(out));
                continue;
            }
            let around = now;
            let gated = now.gated || now.left != Left::No || i < branch;
            let now = &mut now;
            if gated {
                now.gated = true;
                now.maybe = true;
            }
            if t.is_p('{') {
                open.push(around);
                *now = code.block(i, *now);
                continue;
            }
            let here = Block {
                spread: now.spread && !now.gated,
                ..*now
            };
            *now = around;
            if t.is_p('(') {
                continue;
            }
            if i >= branch {
                branch = branch_end(v, i).unwrap_or(branch);
            }
            if t.kind == Kind::Ident && !(i > 0 && v.p(i - 1, '.')) {
                now.left = now.left.max(match t.text.as_str() {
                    "break" | "continue" => Left::Loop,
                    "return" => Left::All,
                    _ => Left::No,
                });
            }
            let now = here;
            if t.is_id("apply") {
                if now.away || !code.of_script(i) || names_others(v, i) {
                    out.apply_away.insert(t.line);
                }
                if now.maybe {
                    out.apply_maybe.insert(t.line);
                }
            }
            if let Some(away) = code.names_unknown(i, now) {
                out.opaque |= !away;
                out.opaque_away |= away;
            }
            out.own_name(&code, i, now);
            let mut names: [Option<&str>; 2] = [None, None];
            if t.kind == Kind::Ident {
                names[0] = Some(&t.text);
                if maps.contains(t.text.as_str()) || !seen.contains(t.text.as_str()) {
                    match hands_on(v, i) {
                        true if maps.contains(t.text.as_str()) => {
                            out.many.insert(t.text.clone());
                        }
                        true => {
                            out.shared.insert(t.text.clone());
                        }
                        false => {}
                    }
                }
            } else if t.kind == Kind::Str && t.interp && t.text.contains('$') {
                for w in templates(&t.text, !v.kotlin).flat_map(idents_of) {
                    step(1);
                    if !set_in[usize::from(!now.first)].contains(w) {
                        used[usize::from(!now.first)].insert(w);
                    }
                }
            } else if t.kind == Kind::Str {
                // `property("x")`.
                names[0] = Some(&t.text);
            }
            let set = code.assignment(i);
            if let Some(n) = names[0].take() {
                // The word that is given a value here is no use of it.
                let target = is_target(v, i);
                let pass = usize::from(!now.first);
                if !target && !set_in[pass].contains(n) {
                    used[pass].insert(n);
                }
            }
            let Some(set) = set else {
                continue;
            };
            let name = set.name;
            let mut now = now;
            if in_expression(v, set_start(v, i, &set)) {
                now.maybe = true;
                now.spread = false;
            }
            // A variable of the code is a property of nothing.
            let local = set.plain && !now.extra && {
                let here = declaration(v, set.at) || (!now.method && out.declares(name, Some(i)));
                here && !out.is_extra(v, set.at)
            };
            // Also `val x: String by project`. One that is no variable of the
            // script is not asked for.
            if set.plain && !now.extra {
                let made = out.made.entry(name.to_string());
                made.or_insert_with(|| Made {
                    at: i,
                    block: foreign.around(i),
                });
            }
            // `def x; ext { x = 1 }` gives the variable a value.
            let hidden = set.plain && now.extra && !v.kotlin && !now.method;
            if hidden && out.declares(name, Some(i)) {
                out.many.insert(name.to_string());
                out.extra.insert(name.to_string());
                merge(&mut out.away, name, None);
                continue;
            }
            let away = !local && (now.away || set.away);
            if set.copies {
                if away {
                    out.copied.insert(name.to_string());
                    continue;
                }
            } else {
                out.many.extend(set.of.map(str::to_string));
            }
            let pass = usize::from(!now.first);
            if used[pass].contains(name) || (pass == 1 && used[0].contains(name)) {
                out.late.insert(name.to_string());
                out.from.entry(name.to_string()).or_insert(i);
            }
            set_in[pass].insert(name);
            let before = given.insert(name, set.value);
            let other = before.is_some_and(|b| b.is_none() || b != set.value);
            if set.adds || other || set.of.is_some() || !seen.contains(name) {
                out.many.insert(name.to_string());
            }
            if set.extra || now.extra {
                out.extra.insert(name.to_string());
            }
            if now.maybe {
                out.maybe.insert(name.to_string());
            }
            if away {
                let value = set.value.filter(|_| !set.adds).map(str::to_string);
                if now.spread && !set.away {
                    merge_from(&mut out.spread, name, i, value.clone());
                }
                merge(&mut out.away, name, value);
                if let Some(of) = set.of {
                    merge(&mut out.away, of, None);
                }
            } else if let Some(of) = set.of.filter(|of| !maps.contains(of)) {
                // The map of another script, or a variable that is a project.
                merge(&mut out.away, of, None);
                merge(&mut out.away, name, None);
            }
        }
        out.turns = turns(v);
        out.jumps = (0..v.toks.len()).any(|i| evaluates(v, i));
        out
    }

    /// What code that is no script of a project sets in projects: only the
    /// names that are extra properties. `settings`: those outside of every
    /// block are of the settings.
    pub(in crate::jvm) fn of_others(v: &View<'_>, settings: bool) -> Self {
        let mut out = Values::default();
        out.declarations(v);
        let code = Code::new(v, &out);
        out.turns = turns(v);
        out.jumps = (0..v.toks.len()).any(|i| evaluates(v, i));
        let mut open: Vec<Block> = Vec::new();
        let mut now = Block {
            shadowed: shadows(v),
            class: !settings,
            away: true,
            ..Block::default()
        };
        let mut import = 0u32;
        for (i, t) in v.toks.iter().enumerate() {
            step(1);
            if (t.is_id("import") || t.is_id("package")) && stmt_start(v.toks, i) {
                import = t.line;
            }
            if t.line == import {
                // More can stand on the line of an import.
                import = if t.is_p(';') { 0 } else { import };
                continue;
            }
            if t.is_p('{') {
                open.push(now);
                now = code.block(i, now);
                continue;
            }
            if t.is_p('}') {
                now = open.pop().unwrap_or(now);
                continue;
            }
            // `gradle.startParameter.projectProperties = ...`.
            if ["getProjectProperties", "projectProperties"].contains(&t.text.as_str()) {
                let after = i + 1 + usize::from(v.p(i + 1, '(')) * 2;
                let read = v.p(after, '.') && {
                    let m = v.text(after + 1);
                    ["containsKey", "each", "forEach", "get", "getOrDefault"].contains(&m)
                };
                out.opaque_away |= !read;
            }
            out.opaque_away |= t.is_id("setProjectProperties");
            if settings && open.is_empty() && v.text(v.chain_start(i)) != "gradle" {
                continue;
            }
            out.opaque_away |= code.names_unknown(i, now).is_some();
            // In settings a name in a block can be one of the project that
            // the block is for, and in a class that of a project is.
            let counts = |s: &Set<'_>| {
                let local = s.plain && out.declares(s.name, Some(i));
                s.extra || now.extra || (settings && !local) || s.of.is_some_and(project_name)
            };
            if let Some(set) = code.assignment(i).filter(counts) {
                merge(&mut out.away, set.name, set.value.map(str::to_string));
            }
        }
        out
    }

    fn bind(&mut self, name: &str, from: usize, to: usize) {
        self.bound.insert(name.to_string());
        self.scopes.push((name.to_string(), from, to));
        let all = self.bound_at.entry(name.to_string()).or_default();
        if all.len() < MAX_DECLARED {
            all.push((from, to));
        }
    }

    /// The names in the brackets at `i`, when they are parameters:
    /// `for (x in ...)`, `def f(x)`, `T f(x) {`; and those of
    /// `def (x, y) = ...`, which are given a value.
    fn parameters(&mut self, v: &View<'_>, i: usize, block: usize) {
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
                        self.declare(&n.text, i, block, false);
                    }
                    false => self.bind(&n.text, i, end),
                }
            }
        }
    }

    /// Note what the token `i` gives the project of the script for a name in
    /// [`EACH`].
    fn own_name(&mut self, code: &Code<'_, '_>, i: usize, now: Block) {
        let v = code.v;
        let word = v.text(i);
        if ["setGroup", "setStatus", "setVersion"].contains(&word) {
            let name = word.trim_start_matches("set").to_lowercase();
            merge(&mut self.away, &name, None);
            return;
        }
        // `version '1'`.
        let command = EACH.contains(&word)
            && !v.kotlin
            && (v.begins(i) || (i > 0 && v.after_head(i - 1)))
            && v.toks.get(i + 1).is_some_and(|n| n.kind == Kind::Str);
        let (name, value) = if command {
            (word, literal(v, i + 1, false))
        } else {
            match code.assignment(i) {
                Some(s) if s.of.is_none() && !s.extra && !s.away && EACH.contains(&s.name) => {
                    if s.plain && (declaration(v, s.at) || self.declares(s.name, Some(i))) {
                        return;
                    }
                    (s.name, s.value.filter(|_| !s.adds))
                }
                _ => return,
            }
        };
        let mut now = now;
        if let Some(set) = code.assignment(i)
            && in_expression(v, set_start(v, i, &set))
        {
            now.maybe = true;
            now.spread = false;
        }
        if now.extra {
            return;
        }
        if now.away {
            if command && now.spread {
                merge_from(&mut self.spread, name, i, value.map(str::to_string));
            }
            if command {
                merge(&mut self.away, name, value.map(str::to_string));
            }
            return;
        }
        let value = value.filter(|_| !now.maybe).map(str::to_string);
        match self.each.get_mut(name) {
            Some((_, v)) if *v != value => *v = None,
            Some(_) => {}
            None => {
                self.each.insert(name.to_string(), (i, value));
            }
        }
    }

    /// Whether the variable at `at` is also a property: `val x by extra(1)`.
    fn is_extra(&self, v: &View<'_>, at: usize) -> bool {
        v.kotlin && self.extra_by(v, at)
    }

    fn extra_by(&self, v: &View<'_>, at: usize) -> bool {
        (at + 1..at + 1 + MAX_LOOP)
            .take_while(|&k| {
                step(1);
                !v.p(k, '=') && v.toks.get(k).map(|t| t.line) == v.toks.get(at).map(|t| t.line)
            })
            .any(|k| v.id(k, "by"))
    }

    /// Whether the script gives the name `w` a value, or declares it.
    pub(super) fn names(&self, w: &str) -> bool {
        self.many.contains(w) || self.declared.contains_key(w) || self.bound.contains(w)
    }

    /// Whether `w` is a parameter that holds at the token `at`.
    pub(super) fn binds(&self, w: &str, at: usize) -> bool {
        let all = self.bound_at.get(w).map(Vec::as_slice).unwrap_or(&[]);
        step(all.len());
        all.len() >= MAX_DECLARED || all.iter().any(|&(from, to)| from <= at && at <= to)
    }

    /// The words of `text` that are parameters around the token `at`.
    pub(super) fn bound_in(&self, text: &str, at: usize) -> Vec<String> {
        let words = idents_of(text).filter(|w| self.binds(w, at));
        words.map(str::to_string).collect()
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

/// Add what `name` is given in another project to `all`.
pub(super) fn merge(all: &mut HashMap<String, Option<String>>, name: &str, value: Option<String>) {
    match all.get_mut(name) {
        Some(v) if *v != value => *v = None,
        Some(_) => {}
        None => {
            all.insert(name.to_string(), value);
        }
    }
}

/// The same with the place `at` of the first.
fn merge_from(
    all: &mut HashMap<String, (usize, Option<String>)>,
    name: &str,
    at: usize,
    value: Option<String>,
) {
    let (_, v) = all
        .entry(name.to_string())
        .or_insert_with(|| (at, value.clone()));
    if *v != value {
        *v = None;
    }
}

/// Whether `x.evaluate()` is at `i`.
fn evaluates(v: &View<'_>, i: usize) -> bool {
    step(1);
    v.id(i, "evaluate") && i > 0 && v.p(i - 1, '.') && v.p(i + 1, '(')
}

/// See [`Values::turns`]. What another project does first can come before the
/// rest of the script.
fn turns(v: &View<'_>) -> Option<usize> {
    let mut deep = 0usize;
    let mut start = 0usize;
    for (i, t) in v.toks.iter().enumerate() {
        step(1);
        if t.is_p('{') {
            start = if deep == 0 { i } else { start };
            deep += 1;
        } else if t.is_p('}') {
            deep = deep.saturating_sub(1);
        }
        if evaluates(v, i)
            || t.is_id("evaluationDependsOn")
            || t.is_id("evaluationDependsOnChildren")
        {
            return Some(if deep == 0 { i } else { start });
        }
    }
    None
}

/// Whether the word at `i` is what an assignment gives a value.
fn is_target(v: &View<'_>, i: usize) -> bool {
    let at = i + 1;
    let index = v.p(at, ']') && i > 1 && v.p(i - 1, '[');
    let at = at + usize::from(index);
    let sign = ['+', '-', '*'].iter().any(|&c| v.p(at, c));
    // `x += y` uses it too.
    if !sign && v.p(at, '=') && assigns(v, at) {
        return true;
    }
    if v.id(at, "by") || (v.p(at, ':') && i > 0 && ["val", "var"].iter().any(|w| v.id(i - 1, w))) {
        return true;
    }
    // `set("x", v)`.
    let open = i.checked_sub(1).filter(|&o| v.p(o, '('));
    let of = open.and_then(|o| o.checked_sub(1)).or(i.checked_sub(1));
    v.p(at, ',') && of.is_some_and(|k| SETS.contains(&v.text(k)))
}

/// Whether the word at `i`, when it holds a map, is handed to something that
/// can change what is in it. A map is read by `m.x`, `m["x"]` and the
/// functions in [`READS_MAP`].
fn hands_on(v: &View<'_>, i: usize) -> bool {
    if v.kotlin || super::rule::is_keyword(v.text(i)) {
        return false;
    }
    // The property of something else.
    if i > 1 && v.p(i - 1, '.') {
        let of = v.text(i - 2);
        if !(EXTRA.contains(&of) || ["project", "rootProject", "this"].contains(&of)) {
            return false;
        }
    }
    let mut k = i + 1;
    while v.p(k, '?') && v.p(k + 1, '.') {
        k += 1;
    }
    if v.p(k, '.') {
        let m = v.text(k + 1);
        let called = v.p(k + 2, '(') || v.p(k + 2, '{');
        return called && !READS_MAP.contains(&m);
    }
    if v.p(k, '[') || v.p(k, ':') || v.p(k, '=') || v.p(k, '{') || v.p(k, '(') {
        return false;
    }
    if v.p(k, '<') && v.p(k + 1, '<') {
        return true;
    }
    // `def x`, `for (e in x)`, `ext.x = x`.
    let start = v.chain_start(i);
    let Some(b) = v.back(start, 1) else {
        return false;
    };
    let ends = v.toks.get(k).is_none_or(|n| {
        n.kind == Kind::Punct && !n.is_p('.') || v.toks.get(i).is_some_and(|t| n.line > t.line)
    });
    let given = b.is_p('=') && v.text(start.saturating_sub(2)) != v.text(i);
    let argument = b.is_p('(') || b.is_p(',') || b.is_id("return");
    let command = b.kind == Kind::Ident
        && !super::rule::is_keyword(&b.text)
        && v.toks.get(i).is_some_and(|t| t.line == b.line);
    ends && (given || argument || command)
}

/// Whether the word at `i` is declared there as a variable: `def x`,
/// `val x`, `final x`, `Type x`, `List<T> x`.
fn declaration(v: &View<'_>, i: usize) -> bool {
    let (Some(t), Some(b)) = (v.toks.get(i), v.back(i, 1)) else {
        return false;
    };
    if t.kind != Kind::Ident || super::rule::is_keyword(&t.text) {
        return false;
    }
    if ["val", "var", "def", "fun", "final"]
        .iter()
        .any(|w| b.is_id(w))
    {
        return true;
    }
    let plain = ["boolean", "double", "int", "long"].iter();
    let named = b.kind == Kind::Ident
        && (b.text.starts_with(char::is_uppercase) || plain.clone().any(|w| b.is_id(w)));
    let ends = v
        .toks
        .get(i + 1)
        .is_none_or(|n| n.line > t.line || ['=', ',', ')', ';', '}'].iter().any(|&c| n.is_p(c)));
    !v.kotlin && b.line == t.line && ends && (named || ends_type(v, i - 1))
}

/// Whether a type with more than a name ends at `k`: `List<String>`,
/// `String[]`.
fn ends_type(v: &View<'_>, k: usize) -> bool {
    let class = |k: Option<usize>| k.is_some_and(|k| v.text(k).starts_with(char::is_uppercase));
    if v.p(k, ']') {
        return k > 1 && v.p(k - 1, '[') && class(k.checked_sub(2));
    }
    let mut deep = 0usize;
    for j in (k.saturating_sub(16)..=k).rev() {
        step(1);
        let part = |t: &Tok| t.kind == Kind::Ident || [',', '.', '?'].iter().any(|&c| t.is_p(c));
        if v.p(j, '>') {
            deep += 1;
        } else if deep == 0 {
            return false;
        } else if v.p(j, '<') {
            deep -= 1;
            if deep == 0 {
                return class(j.checked_sub(1));
            }
        } else if !v.toks.get(j).is_some_and(part) {
            return false;
        }
    }
    false
}

/// Whether `w` is a usual name for a project.
fn project_name(w: &str) -> bool {
    w.to_lowercase().contains("project") || ["it", "p", "parent", "target", "this"].contains(&w)
}

/// Whether the `apply` at `i` says what it applies something to: `to: x`.
fn names_others(v: &View<'_>, i: usize) -> bool {
    const MAX: usize = 512;
    let close = v.pair(i + 1).filter(|_| v.p(i + 1, '(') || v.p(i + 1, '{'));
    let args = match close {
        Some(c) => v.toks.get(i + 2..c).unwrap_or(&[]),
        None => super::command(v.toks, v.m, i + 1, MAX),
    };
    step(args.len().min(MAX));
    let from = i + 1 + usize::from(close.is_some());
    args.len() >= MAX
        || args.iter().take(MAX).enumerate().any(|(k, t)| {
            // `"from" to x` is a pair of Kotlin.
            let pair = v.kotlin && v.ends_value(from + k) && !v.p(from + k + 1, '=');
            t.text == "to" && (t.kind == Kind::Str || (t.kind == Kind::Ident && !pair))
        })
}

/// The tokens of a file, with the names that its own variables have.
struct Code<'v, 't> {
    v: &'v View<'t>,
    /// The variables, parameters and functions that it declares.
    own: HashSet<&'v str>,
    /// Those that are made as a map or as an object.
    made: HashSet<&'v str>,
}

impl<'v, 't> Code<'v, 't> {
    fn new(v: &'v View<'t>, values: &Values) -> Self {
        const MAKES: &[&str] = &["hashMapOf", "linkedMapOf", "mapOf", "mutableMapOf", "new"];
        let mut code = Code {
            v,
            own: HashSet::new(),
            made: HashSet::new(),
        };
        for (i, t) in v.toks.iter().enumerate() {
            step(1);
            let declared = values.declared.contains_key(&t.text);
            if t.kind != Kind::Ident || !(declared || values.bound.contains(&t.text)) {
                continue;
            }
            code.own.insert(&t.text);
            let made = v.p(i + 1, '=') && (v.p(i + 2, '[') || MAKES.contains(&v.text(i + 2)));
            if declared && made && declaration(v, i) {
                code.made.insert(&t.text);
            }
        }
        code
    }

    /// The first token of the chain that ends at `k`, when it is the project
    /// of the script or its extra properties, in one of the ways in
    /// [`LINKS`] and [`GETS`].
    fn mine(&self, k: usize) -> Option<usize> {
        let v = self.v;
        let mut k = k;
        for _ in 0..16 {
            step(1);
            while k > 0 && (v.p(k, '!') || v.p(k, '?')) {
                k -= 1;
            }
            let mut w = k;
            if v.p(k, ')') {
                let o = v.pair(k).filter(|&o| o > 0 && o < k)?;
                w = o - 1;
                let by_class = v.id(w, "getByType")
                    && (o..k)
                        .take(MAX_LOOP)
                        .any(|c| v.id(c, "ExtraPropertiesExtension"));
                step(MAX_LOOP.min(k - o));
                if !(by_class || (GETS.contains(&v.text(w)) && o + 1 == k)) {
                    return None;
                }
            } else if !LINKS.contains(&v.text(w))
                || v.toks.get(w).is_none_or(|t| t.kind != Kind::Ident)
                || self.own.contains(v.text(w))
            {
                return None;
            }
            match w.checked_sub(1).filter(|&d| v.p(d, '.')) {
                Some(d) => k = d.checked_sub(1)?,
                None => return Some(w),
            }
        }
        None
    }

    /// Whether what stands before the dot in front of the word at `i` is the
    /// project of the script, or nothing is there.
    fn of_script(&self, i: usize) -> bool {
        match i.checked_sub(1).filter(|&d| self.v.p(d, '.')) {
            Some(d) => d.checked_sub(1).is_some_and(|k| self.mine(k).is_some()),
            None => true,
        }
    }

    /// Whether a property that is set in the block at `i` is one of the same
    /// project as around it. `i` is behind the word at `w`.
    fn same_project(&self, i: usize, w: usize) -> bool {
        let v = self.v;
        let word = v.text(w);
        let member = w > 0 && v.p(w - 1, '.');
        if self.own.contains(word) || v.toks.get(w).is_none_or(|t| t.kind != Kind::Ident) {
            return false;
        }
        // The value in the brackets before it: `with(x) {`.
        let args = i.checked_sub(1).filter(|&c| v.p(c, ')'));
        let args = args.and_then(|c| Some((v.pair(c)?, c)));
        let args = args.filter(|(o, c)| o + 1 < *c);
        if super::places::is_control(word) {
            return !member;
        }
        if OVER.contains(&word) || (v.kotlin && ["also", "let"].contains(&word)) {
            return true;
        }
        match word {
            "ext" | "extra" => self.mine(w).is_some(),
            "afterEvaluate" | "allprojects" | "beforeEvaluate" | "buildscript" => self.of_script(w),
            "apply" | "configure" | "run" | "tap" | "with" => match args {
                Some((o, c)) => self.of_script(w) && self.mine(c - 1) == Some(o + 1),
                None => self.of_script(w) && (member || word == "run" || word == "apply"),
            },
            "withId" | "withPlugin" => w.checked_sub(2).is_some_and(|m| {
                member && ["pluginManager", "plugins"].contains(&v.text(m)) && self.of_script(m)
            }),
            _ => false,
        }
    }

    /// What the block at `i` says, which is in one that says `out`.
    fn block(&self, i: usize, out: Block) -> Block {
        let v = self.v;
        let head = v.head(i);
        let word = head.word.map_or("", |w| v.text(w));
        let start = v.text(head.start);
        let single = head.word == Some(head.start);
        // `x -> { ... }` of a `when`.
        let arm = v.kotlin && i > 1 && v.p(i - 1, '>') && v.p(i - 2, '-');
        let same = arm || head.word.is_some_and(|w| self.same_project(i, w));
        let spread = single && !out.gated && !v.p(i.wrapping_sub(1), ')') && {
            let all = ["allprojects", "subprojects"].contains(&word) && !self.own.contains(word);
            (out.top && all) || (out.spread && word == "ext")
        };
        Block {
            maybe: out.maybe || !RUNS.contains(&word),
            // What a block over the projects gives is not only for this one.
            away: out.away || !same || word == "allprojects",
            extra: EXTRA.contains(&word) || EXTRA.contains(&start),
            top: false,
            spread,
            first: out.first || (single && ["buildscript", "plugins"].contains(&word)),
            shadowed: out.shadowed,
            class: out.class,
            method: out.method || head.word.is_some_and(|w| v.defined_here(w)),
            gated: out.gated,
            control: super::places::is_control(word),
            ends: ["do", "for", "switch", "while"].contains(&word),
            left: Left::No,
        }
    }

    /// Whether the variable `w` can hold a project: nothing in the file says
    /// that it holds something else.
    fn can_be_project(&self, w: &str, class: bool) -> bool {
        if class || project_name(w) || LINKS.contains(&w) {
            return project_name(w) || w == "delegate" || w == "owner";
        }
        self.own.contains(w) && !self.made.contains(w)
    }

    /// Whether the code at `i` sets properties whose names it does not say,
    /// and whether that is in a project that may be another one: `ext[k] = v`,
    /// `setProperty(k, v)`, and anything that is given the properties as a
    /// whole.
    fn names_unknown(&self, i: usize, now: Block) -> Option<bool> {
        let v = self.v;
        let t = v.toks.get(i)?;
        let start = v.chain_start(i);
        let of = v.text(start);
        let plain = |k: usize| {
            let s = v.toks.get(k).filter(|s| s.kind == Kind::Str);
            s.is_some_and(|s| !(s.interp && s.text.contains('$')))
        };
        let member = i > 0 && v.p(i - 1, '.');
        // Of what stands before the word.
        let before = || now.away || !self.of_script(i);
        // `"$k" = v`, `project."$k" = v`.
        if t.kind == Kind::Str {
            let sets = v.p(i + 1, '=') && assigns(v, i + 1) && !plain(i);
            let own = member || stmt_start(v.toks, i);
            return (sets && own).then(before);
        }
        if t.kind != Kind::Ident {
            return None;
        }
        let word = t.text.as_str();
        let given = |k: usize| k + usize::from(v.p(k, '('));
        let args = |k: usize| v.p(k, '(') || (!v.kotlin && v.called(k - 1));
        if ["setProperty", "setVariable"].contains(&word) && args(i + 1) {
            // Properties of the machine, of a file or of an object.
            let other = match now.class {
                true => !member || !project_name(of),
                false => member && (of == "System" || of.to_lowercase().contains("prop")),
            };
            return (!plain(given(i + 1)) && !other).then(before);
        }
        // A script that is run, and a function that is called by its name.
        let runs = (word == "evaluate" && !member && args(i + 1) && !v.p(i + 2, ')'))
            || (["invokeMethod", "putAt"].contains(&word) && member && args(i + 1));
        let engine = [
            "Eval",
            "GroovyClassLoader",
            "GroovyScriptEngine",
            "GroovyShell",
            "ScriptEngineManager",
        ]
        .contains(&word);
        if !now.class && (engine || (runs && !v.defined_here(i))) {
            return Some(true);
        }
        if word == "apply" && !now.class && self.applies_a_value(i) {
            return Some(true);
        }
        if word == "set" && !member && now.extra && args(i + 1) {
            return (!plain(given(i + 1))).then_some(now.away);
        }
        // `extensions.add(k, v)`, also with the type before the name.
        if word == "add" && !now.class && member && i > 1 && v.id(i - 2, "extensions") {
            let first = given(i + 1);
            let comma = (first..first + MAX_LOOP).find(|&k| {
                step(1);
                v.p(k, ',')
            });
            let typed = comma.is_some_and(|c| plain(c + 1) && !v.p(c + 2, ')'));
            return (!plain(first) && !typed).then(before);
        }
        // `project[k] = v`, `this[k] = v`.
        if v.p(i + 1, '[') && !EXTRA.contains(&word) {
            let c = v.pair(i + 1)?;
            let sets = v.p(c + 1, '=') && assigns(v, c + 1) && !(plain(i + 2) && c == i + 3);
            let mine = !now.away && self.mine(i).is_some();
            return (sets && self.can_be_project(word, now.class)).then_some(!mine);
        }
        let all = EXTRA.contains(&word)
            || ["ExtraPropertiesExtension", "getExt", "getExtraProperties"].contains(&word);
        if !all || v.defined_here(i) || v.p(i + 1, ':') || (now.shadowed && !member) {
            return None;
        }
        let class = word.starts_with(char::is_uppercase);
        let mut k = i + 1;
        if word.starts_with("get") {
            k = v.pair(k).map_or(k, |c| c + 1);
        }
        let last = k.checked_sub(1);
        let away = || {
            let ends = match class {
                // `getByType(ExtraPropertiesExtension)`.
                true => (i + 1..i + 9).find(|&k| v.p(k, ')')),
                false => last,
            };
            now.away || ends.is_none_or(|k| self.mine(k).is_none())
        };
        while (v.p(k, '?') || v.p(k, '!')) && !v.p(k + 1, '=') {
            k += 1;
        }
        if v.p(k, '{') || (start > 0 && v.id(start - 1, "by")) {
            return None;
        }
        if v.p(k, '=') {
            // `ext = "jar"` of an artifact.
            return (member && assigns(v, k)).then(away);
        }
        if v.p(k, '[') {
            let c = v.pair(k)?;
            let mut e = c + 1;
            e += usize::from(['+', '-', '*'].iter().any(|&s| v.p(e, s)));
            let sets = v.p(e, '=') && assigns(v, e);
            return (sets && !(plain(k + 1) && c == k + 2)).then(away);
        }
        if v.p(k, '.') {
            let m = v.toks.get(k + 1)?;
            if m.kind == Kind::Str {
                let sets = v.p(k + 2, '=') && assigns(v, k + 2);
                return (sets && !plain(k + 1)).then(away);
            }
            let set = ["set", "setProperty"].contains(&m.text.as_str());
            let unknown = set && !plain(given(k + 2));
            return (unknown || ["putAll", "setProperties"].contains(&m.text.as_str())).then(away);
        }
        // `ext(f)`; its own closure is looked at like the block.
        if v.p(k, '(') && !class {
            return (!v.p(k + 1, '{')).then(away);
        }
        // `with(ext) { ... }`, `configure(ext) { ... }`.
        let block = start > 1
            && v.p(start - 1, '(')
            && ["configure", "with"].iter().any(|w| v.id(start - 2, w))
            && v.p(k, ')')
            && v.p(k + 1, '{');
        // `getByType(ExtraPropertiesExtension).set("x", v)`.
        if class {
            // `ExtraPropertiesExtension x`: only the type.
            let named = v.toks.get(k).is_some_and(|n| n.kind == Kind::Ident);
            return (!named && class_use(v, k)).then(away);
        }
        let value = v.toks.get(k).is_none_or(|n| {
            n.kind == Kind::Punct && ![':', '('].iter().any(|&c| n.is_p(c)) || n.line > t.line
        });
        // `libs.a.extra`, and in a class any variable.
        let link = |at: usize| v.p(at + 1, '.') && at + 2 == i;
        let theirs = member && !link(start) && !project_name(of) && v.text(i) != "extraProperties";
        // `ExtraPropertiesExtension ext = p.getExtensions().getExtraProperties()`.
        let named =
            now.class && start > 1 && v.p(start - 1, '=') && { EXTRA.contains(&v.text(start - 2)) };
        (value && !block && !theirs && !named && (member || !now.class)).then(away)
    }

    /// Whether the `apply` at `i` is given something that does not say what
    /// is applied: `apply(options())`.
    fn applies_a_value(&self, i: usize) -> bool {
        const MAX: usize = 512;
        let v = self.v;
        let of = v.back(i, 2).map_or("", |t| t.text.as_str());
        let own = match v.back(i, 1) {
            Some(b) if b.is_p('.') => project_name(of),
            _ => v.begins(i),
        };
        if !own || v.p(i + 1, '{') || v.defined_here(i) {
            return false;
        }
        let args = match v.pair(i + 1).filter(|_| v.p(i + 1, '(')) {
            Some(c) => v.toks.get(i + 2..c).unwrap_or(&[]),
            None => super::command(v.toks, v.m, i + 1, MAX),
        };
        step(args.len().min(MAX));
        let says = args.iter().take(MAX).any(|t| {
            t.kind != Kind::Punct && ["from", "plugin", "type"].contains(&t.text.as_str())
        });
        let named = matches!(args, [s] if s.kind == Kind::Str);
        !args.is_empty() && !says && !named
    }
}

/// Whether what follows the class of the extra properties, up to `k`, hands
/// them on: `getByType(ExtraPropertiesExtension)` without a `.set("x", v)`.
fn class_use(v: &View<'_>, mut k: usize) -> bool {
    // `::class`, `.class`, `::class.java`.
    for _ in 0..8 {
        step(1);
        let name = ["class", "java"].contains(&v.text(k));
        if !(name || v.p(k, ':') || v.p(k, '.') || v.p(k, '>') || v.p(k, '(')) {
            break;
        }
        k += 1;
    }
    if !v.p(k, ')') || !v.p(k + 1, '.') {
        return true;
    }
    let plain = |k: usize| {
        let s = v.toks.get(k).filter(|s| s.kind == Kind::Str);
        s.is_some_and(|s| !(s.interp && s.text.contains('$')))
    };
    let first = k + 3 + usize::from(v.p(k + 3, '('));
    !["get", "has", "set"].contains(&v.text(k + 2)) || !plain(first)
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
    /// An extra property, beyond doubt: `ext.x = `, `setProperty("x", v)`.
    extra: bool,
    /// The value is the same property of another project.
    copies: bool,
    /// Its name.
    at: usize,
    /// Only its name: nothing says whose it is.
    plain: bool,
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

impl<'t> Code<'_, 't> {
    /// The assignment at `i`: at the `=` of `x = `, `ext.x = `, `ext["x"] = `,
    /// `x += ` and `x.y = `, or at the name of the function in `ext.set("x", v)`,
    /// `setProperty("x", v)` and `x.put("y", v)`, or at `by extra(v)`.
    fn assignment(&self, i: usize) -> Option<Set<'t>> {
        let v = self.v;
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
            // `getByType(ExtraPropertiesExtension).x`, `getExt().x`.
            let call = of
                .filter(|&k| v.p(k, ')'))
                .and_then(|c| Some((v.pair(c)?, c)));
            let named = call.filter(|(o, c)| {
                let class = (*o..*c)
                    .take(MAX_LOOP)
                    .any(|k| v.id(k, "ExtraPropertiesExtension"));
                step(c - o);
                let before = o.checked_sub(1).map_or("", |k| v.text(k));
                class || ["getExt", "getExtraProperties"].contains(&before)
            });
            let word = of.map(|k| v.text(k));
            let start = of.map(|k| v.chain_start(k));
            let on = named.is_some() || word.is_some_and(|w| EXTRA.contains(&w));
            let mine = of.is_none_or(|k| self.mine(k).is_some());
            // `project.x = `, `this.x = `: a property of the project itself.
            let own = mine && !on;
            let to_project = on || start.is_some_and(|s| project_name(v.text(s)));
            Some(Set {
                name: v.text(name),
                of: word.filter(|_| !on && !own),
                value,
                adds,
                away: to_project && !mine,
                extra: on,
                copies: false,
                at: name,
                plain: of.is_none(),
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
                // `x[k] = v`: any of the map.
                if open + 2 != at || v.toks.get(open + 1).is_none_or(|k| k.kind != Kind::Str) {
                    let map = owner(open, false).filter(|&m| !EXTRA.contains(&v.text(m)))?;
                    return set(map, Some(map), None, true);
                }
                return set(
                    at.checked_sub(1)?,
                    owner(open, false),
                    literal(v, i + 1, false),
                    adds,
                );
            }
            // `f(x = 1)` names an argument in Kotlin.
            let argument = at > 0 && (v.p(at - 1, '(') || v.p(at - 1, ','));
            if v.kotlin && argument {
                return None;
            }
            let at = declared(v, at);
            let copies = copies(v, at, i + 1);
            let set = set(at, owner(at, true), literal(v, i + 1, false), adds);
            return set.map(|s| Set { copies, ..s });
        }
        // `extensions.add("x", v)`: read like a property.
        let extension = ["add", "create"].iter().any(|w| t.is_id(w))
            && i > 1
            && v.p(i - 1, '.')
            && v.id(i - 2, "extensions");
        if extension || SETS.iter().any(|w| t.is_id(w)) {
            let name = i + 1 + usize::from(v.p(i + 1, '('));
            let named = v.toks.get(name).is_some_and(|n| n.kind == Kind::Str);
            if named && v.p(name + 1, ',') {
                let of = owner(i, true).filter(|_| !extension && !t.is_id("setProperty"));
                let value = literal(v, name + 2, name > i + 1);
                let sets = set(name, of, value, extension);
                let away = !self.of_script(i);
                let extra = extension || t.is_id("setProperty");
                return sets.map(|s| Set {
                    away: s.away || away,
                    extra: s.extra || extra,
                    plain: false,
                    ..s
                });
            }
        }
        if v.kotlin && t.is_id("by") {
            let name = declared(v, i.checked_sub(1)?);
            let value = (v.id(i + 1, "extra") && v.p(i + 2, '('))
                .then(|| literal(v, i + 3, true))
                .flatten();
            let value = value.or_else(|| {
                let block = v.id(i + 1, "extra") && v.p(i + 2, '{') && v.p(i + 4, '}');
                let s = v.toks.get(i + 3).filter(|s| block && s.kind == Kind::Str);
                s.map(|s| s.text.as_str())
            });
            return set(name, None, value, false);
        }
        None
    }
}

/// The name of the declaration that the word at `at` is the type of, in
/// `val x: List<String> = `, or `at`.
fn declared(v: &View<'_>, at: usize) -> usize {
    if !v.kotlin {
        return at;
    }
    let mut k = at;
    for _ in 0..16 {
        step(1);
        let Some(b) = k.checked_sub(1) else { break };
        // A type goes on in the next line only inside of its brackets.
        let same = v.toks.get(b).map(|t| t.line) == v.toks.get(k).map(|t| t.line);
        if !(same || v.p(b, '<') || v.p(b, ',')) {
            break;
        }
        if v.p(b, ':') {
            let val = b > 1 && ["val", "var"].iter().any(|w| v.id(b - 2, w));
            return if val { b - 1 } else { at };
        }
        let part = v.toks.get(b).is_some_and(|t| {
            t.kind == Kind::Ident || ['<', '>', ',', '?', '.', '*'].iter().any(|&c| t.is_p(c))
        });
        if !part || v.id(b, "val") || v.id(b, "var") {
            break;
        }
        k = b;
    }
    at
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
                    .any(|p| templates(p, true).any(|e| idents_of(e).any(changes)))
            }
            _ => false,
        }
    })
}

/// The expressions of the templates in `s`: `a` of `$a`, `a.b` of `${a.b}`,
/// and with `dots`, as in Groovy, of `$a.b`.
fn templates(s: &str, dots: bool) -> impl Iterator<Item = &str> {
    s.split('$')
        .skip(1)
        .map(move |part| match part.strip_prefix('{') {
            Some(p) => p.split_once('}').map_or(p, |(e, _)| e),
            None => part
                .split(|c: char| !(c.is_alphanumeric() || c == '_' || (dots && c == '.')))
                .next()
                .unwrap_or(""),
        })
}
