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
    /// Given one in another project: the plain string, when it is always
    /// that.
    pub(super) away: HashMap<String, Option<String>>,
    /// Given to every other project, by a block over all that the script
    /// always runs: the plain string, when it is always that.
    pub(super) spread: HashMap<String, Option<String>>,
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
    /// The same for other projects.
    pub(super) opaque_away: bool,
    /// Has other projects evaluated before the end of the script.
    pub(super) turns: bool,
    /// The lines with an `apply` for other projects, and those with one that
    /// need not run.
    pub(super) apply_away: HashSet<u32>,
    pub(super) apply_maybe: HashSet<u32>,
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
const RUNS: &[&str] = &["allprojects", "buildscript", "ext"];

/// Blocks for other projects, beside those on one (see [`other_project`]).
const AWAY: &[&str] = &["allprojects", "configure", "subprojects"];

/// What a property that is set on it belongs to the project of the script.
const OWN: &[&str] = &[
    "buildscript",
    "delegate",
    "ext",
    "extensions",
    "extra",
    "project",
    "this",
];

/// The names of the extra properties of a project.
const EXTRA: &[&str] = &["ext", "extra", "extraProperties"];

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

    pub(super) fn of(v: &View<'_>, vars: &HashMap<String, Val>) -> Self {
        let mut out = Values::default();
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
        for (i, t) in v.toks.iter().enumerate() {
            step(1);
            if (t.is_id("import") || t.is_id("package")) && stmt_start(v.toks, i) {
                import = t.line;
            }
            if t.line == import {
                continue;
            }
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
                now = open.pop().unwrap_or(now);
                continue;
            }
            if t.is_p('(') {
                out.parameters(v, i);
                continue;
            }
            if t.is_id("apply") {
                let start = v.chain_start(i);
                if now.away
                    || other_project(v, start)
                    || (start != i && !OWN.contains(&v.text(start)))
                {
                    out.apply_away.insert(t.line);
                }
                if now.maybe {
                    out.apply_maybe.insert(t.line);
                }
            }
            if let Some(away) = names_unknown(v, i, now) {
                out.opaque |= !away;
                out.opaque_away |= away;
            }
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
                for w in templates(&t.text).flat_map(idents_of) {
                    step(1);
                    if !set_in[usize::from(!now.first)].contains(w) {
                        used[usize::from(!now.first)].insert(w);
                    }
                }
            } else if t.kind == Kind::Str {
                // `property("x")`.
                names[0] = Some(&t.text);
            }
            let set = assignment(v, i);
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
            let away = now.away || set.away;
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
                    merge(&mut out.spread, name, value.clone());
                }
                merge(&mut out.away, name, value);
                if let Some(of) = set.of {
                    merge(&mut out.away, of, None);
                }
            } else if let Some(of) = set.of.filter(|of| !maps.contains(of)) {
                // The map of another script, or a variable that is a project.
                merge(&mut out.away, of, None);
                if set.direct {
                    merge(&mut out.away, name, None);
                }
            }
        }
        // What another project does first can come before the rest of this
        // script.
        out.turns = v.toks.iter().any(|t| {
            step(1);
            t.is_id("evaluationDependsOn") || t.is_id("evaluationDependsOnChildren")
        });
        out
    }

    /// What code that is no script of a project sets in projects: only the
    /// names that are extra properties. `settings`: those outside of every
    /// block are of the settings.
    pub(in crate::jvm) fn of_others(v: &View<'_>, settings: bool) -> Self {
        let mut out = Values::default();
        let mut open: Vec<Block> = Vec::new();
        let mut now = Block {
            shadowed: shadows(v),
            class: !settings,
            ..Block::default()
        };
        let mut import = 0u32;
        for (i, t) in v.toks.iter().enumerate() {
            step(1);
            if (t.is_id("import") || t.is_id("package")) && stmt_start(v.toks, i) {
                import = t.line;
            }
            if t.line == import {
                continue;
            }
            if t.is_p('{') {
                open.push(now);
                now = block(v, i, now);
                continue;
            }
            if t.is_p('}') {
                now = open.pop().unwrap_or(now);
                continue;
            }
            // `gradle.startParameter.projectProperties = ...`.
            if t.is_id("projectProperties") {
                let put = v.p(i + 1, '.') && v.text(i + 2).starts_with("put");
                out.opaque_away |= put || v.p(i + 1, '[') || v.p(i + 1, '=');
            }
            out.opaque_away |= t.is_id("setProjectProperties");
            if settings && open.is_empty() && v.text(v.chain_start(i)) != "gradle" {
                continue;
            }
            out.opaque_away |= names_unknown(v, i, now).is_some();
            if let Some(set) = assignment(v, i).filter(|s| s.extra || now.extra) {
                merge(&mut out.away, set.name, set.value.map(str::to_string));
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
    let start = v.text(head.start);
    let single = head.word == Some(head.start);
    Block {
        maybe: out.maybe || !RUNS.contains(&word),
        away: out.away || AWAY.contains(&word) || other_project(v, head.start),
        extra: EXTRA.contains(&word) || EXTRA.contains(&start),
        top: false,
        spread: single
            && !v.p(i.wrapping_sub(1), ')')
            && ((out.top && ["allprojects", "subprojects"].contains(&word))
                || (out.spread && word == "ext")),
        first: out.first || (single && ["buildscript", "plugins"].contains(&word)),
        shadowed: out.shadowed,
        class: out.class,
    }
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
    if b.is_id("in") || v.defined_here(i) {
        return false;
    }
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

/// Whether the code at `i` sets properties whose names it does not say, and
/// whether that is in another project: `ext[k] = v`, `setProperty(k, v)`, and
/// anything that is given the properties as a whole.
fn names_unknown(v: &View<'_>, i: usize, now: Block) -> Option<bool> {
    let t = v.toks.get(i)?;
    let start = v.chain_start(i);
    let of = v.text(start);
    let on = |own: &[&str]| now.away || other_project(v, start) || !own.contains(&of);
    let plain = |k: usize| {
        let s = v.toks.get(k).filter(|s| s.kind == Kind::Str);
        s.is_some_and(|s| !(s.interp && s.text.contains('$')))
    };
    let member = i > 0 && v.p(i - 1, '.');
    // `"$k" = v`, `project."$k" = v`.
    if t.kind == Kind::Str {
        let sets = v.p(i + 1, '=') && assigns(v, i + 1) && !plain(i);
        let own = member || stmt_start(v.toks, i);
        return (sets && own).then(|| member && on(OWN));
    }
    if t.kind != Kind::Ident {
        return None;
    }
    let word = t.text.as_str();
    let given = |k: usize| k + usize::from(v.p(k, '('));
    let args = |k: usize| v.p(k, '(') || (!v.kotlin && v.called(k - 1));
    // What can be a project by its name.
    let project = |w: &str| {
        w.to_lowercase().contains("project") || ["it", "p", "target", "this"].contains(&w)
    };
    if ["setProperty", "setVariable"].contains(&word) && args(i + 1) {
        // Properties of the machine, of a file or of an object.
        let other = match now.class {
            true => !member || !project(of),
            false => member && (of == "System" || of.to_lowercase().contains("prop")),
        };
        return (!plain(given(i + 1)) && !other).then(|| member && on(OWN));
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
        return (!plain(first) && !typed).then(|| on(OWN));
    }
    // `project[k] = v`, `this[k] = v`.
    let whole = ["project", "rootProject"].contains(&word) || (word == "this" && !now.class);
    if whole && !member && v.p(i + 1, '[') {
        let c = v.pair(i + 1)?;
        let sets = v.p(c + 1, '=') && assigns(v, c + 1);
        return (sets && !(plain(i + 2) && c == i + 3)).then(|| on(OWN));
    }
    let all = EXTRA.contains(&word)
        || ["ExtraPropertiesExtension", "getExt", "getExtraProperties"].contains(&word);
    if !all || v.defined_here(i) || v.p(i + 1, ':') || (now.shadowed && !member) {
        return None;
    }
    let own: &[&str] = &[
        OWN,
        &["getExt", "getExtraProperties", "ExtraPropertiesExtension"],
    ]
    .concat();
    let away = || on(own);
    let mut k = i + 1;
    if word.starts_with("get") {
        k = v.pair(k).map_or(k, |c| c + 1);
    }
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
    // `with(ext) { ... }`, `configure(ext) { ... }`.
    let block = start > 1
        && v.p(start - 1, '(')
        && ["configure", "with"].iter().any(|w| v.id(start - 2, w))
        && v.p(k, ')')
        && v.p(k + 1, '{');
    // `getByType(ExtraPropertiesExtension).set("x", v)`.
    let class = word.starts_with(char::is_uppercase);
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
    let theirs = member && !link(start) && !project(of) && v.text(i) != "extraProperties";
    // `ExtraPropertiesExtension ext = p.getExtensions().getExtraProperties()`.
    let named =
        now.class && start > 1 && v.p(start - 1, '=') && { EXTRA.contains(&v.text(start - 2)) };
    (value && !block && !theirs && !named && (member || !now.class)).then(away)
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
    /// An extra property, beyond doubt: `ext.x = `, `setProperty("x", v)`.
    extra: bool,
    /// The value is the same property of another project.
    copies: bool,
    /// Of the variable itself: `p.x = `, not `p.y.x = `.
    direct: bool,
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
        let away = start.is_some_and(|s| other_project(v, s) || (on && !OWN.contains(&v.text(s))));
        // `project.x = `, `this.x = `: a property of the project itself.
        let own = of.is_some_and(|k| {
            Some(k) == start && ["project", "this", "delegate"].contains(&v.text(k))
        });
        let of_at = of;
        let of = word.filter(|_| !on && !own);
        Some(Set {
            name: v.text(name),
            of,
            value,
            adds,
            away,
            extra: on,
            copies: false,
            direct: of.is_some() && of_at == start,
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
            let away = i > 1 && v.p(i - 1, '.') && other_project(v, v.chain_start(i));
            let extra = extension || t.is_id("setProperty");
            return sets.map(|s| Set {
                away: s.away || away,
                extra: s.extra || extra,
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
