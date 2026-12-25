//! What the scripts of a Gradle build say beside their dependencies: which
//! values a variable can have, which configuration extends which, and which
//! versions an `eachDependency` rule sets.
//!
//! Nothing is evaluated. A variable that is assigned more than once has each
//! of the values, unless an assignment that always runs comes before anything
//! could read the earlier ones.

use std::collections::{BTreeSet, HashMap, HashSet};

use super::gradle::{
    Kind, NO_MATCH, Tok, Val, call_args, logical_end, split_commas, stmt_start, val_of,
};
use super::gradle_receivers::{BY_NAME as CALLS_BY_NAME, Reader, is_of_the_container, split_twice};

// ---------------------------------------------------------------- blocks

/// Blocks that run once, where they stand, and leave a variable what it is.
const RUN_AT_ONCE: &[&str] = &[
    "ext",
    "extra",
    "allprojects",
    "subprojects",
    "buildscript",
    "project",
    "configure",
    "dependencies",
    "constraints",
    "configurations",
    "repositories",
    "run",
    "with",
    "apply",
    "also",
    "let",
];

/// The callee of the block that opens at `open`: the index of its name, and
/// whether the block is one of a call with arguments.
fn callee(toks: &[Tok], m: &[usize], open: usize) -> Option<(usize, bool)> {
    let last = open.checked_sub(1)?;
    let t = toks.get(last)?;
    if t.is_p(')') {
        let start = m.get(last).copied().filter(|o| *o != NO_MATCH)?;
        let name = start.checked_sub(1)?;
        return (toks.get(name)?.kind == Kind::Ident).then_some((name, true));
    }
    (t.kind == Kind::Ident).then_some((last, false))
}

/// The callee before the `<...>` that ends at `k`: `withType<Configuration>`.
pub(super) fn before_types(toks: &[Tok], k: usize) -> Option<usize> {
    let mut depth = 0usize;
    for back in 0..32 {
        let at = k.checked_sub(back)?;
        let t = toks.get(at)?;
        if t.is_p('>') {
            depth += 1;
        } else if t.is_p('<') {
            depth = depth.checked_sub(1)?;
            if depth == 0 {
                let name = at.checked_sub(1)?;
                return toks
                    .get(name)
                    .filter(|t| t.kind == Kind::Ident)
                    .map(|_| name);
            }
        } else if t.kind != Kind::Ident && !['.', ',', '?', '*'].iter().any(|c| t.is_p(*c)) {
            return None;
        }
    }
    None
}

/// The first token of the chain `a.b(c)?.d` that ends with the name at `end`,
/// and whether a `?.` is in it.
pub(super) fn chain_start(toks: &[Tok], m: &[usize], end: usize) -> (usize, bool) {
    let is = |k: usize, c: char| toks.get(k).is_some_and(|t| t.is_p(c));
    let (mut at, mut safe) = (end, false);
    // Each step goes to the left, and few chains are long.
    for _ in 0..64 {
        let Some(dot) = at.checked_sub(1).filter(|k| is(*k, '.')) else {
            break;
        };
        let mut before = dot.checked_sub(1);
        if let Some(q) = before.filter(|k| is(*k, '?')) {
            safe = true;
            before = q.checked_sub(1);
        }
        // `all*.exclude(...)`
        if let Some(star) = before.filter(|k| is(*k, '*')) {
            before = star.checked_sub(1);
        }
        // `!!.`
        while let Some(k) = before.filter(|k| is(*k, '!')) {
            before = k.checked_sub(1);
        }
        let Some(mut k) = before else {
            break;
        };
        // The brackets of a call and of its closure.
        while is(k, ')') || is(k, ']') || is(k, '}') {
            let start = m.get(k).copied().filter(|o| *o != NO_MATCH && *o > 0);
            let Some(start) = start else {
                return (at, safe);
            };
            at = start;
            // On a line of its own a bracket that is no block starts something
            // new.
            let line = toks.get(start).map_or(0, |t| t.line);
            // `withType<X>().all`
            if let Some(name) = before_types(toks, start - 1).filter(|_| is(start - 1, '>')) {
                k = name;
                continue;
            }
            if !toks
                .get(start - 1)
                .filter(|t| t.line == line || is(start, '{'))
                .is_some_and(|t| t.kind == Kind::Ident || t.is_p(')') || t.is_p(']') || t.is_p('}'))
            {
                return (at, safe);
            }
            k = start - 1;
        }
        if !toks
            .get(k)
            .is_some_and(|t| matches!(t.kind, Kind::Ident | Kind::Str))
        {
            break;
        }
        at = k;
        // `this@all.x`
        if is(k.wrapping_sub(1), '@') && k >= 2 && toks[k - 2].is_id("this") {
            at = k - 2;
        }
    }
    (at, safe)
}

/// Whether the block that opens at `open` is the body of a function, or a
/// closure that is only kept: `def f(x) {`, `fun f(x: Int): String {`,
/// `x = {`.
pub(super) fn is_kept(toks: &[Tok], m: &[usize], open: usize) -> bool {
    let tok = |k: usize| toks.get(k);
    let Some(last) = open.checked_sub(1) else {
        return false;
    };
    if tok(last).is_some_and(|t| t.is_p('=')) {
        return true;
    }
    // A return type: `): String {`, `): List<String> {`.
    let mut end = last;
    for _ in 0..12 {
        match tok(end) {
            Some(t) if t.is_p(':') => break,
            Some(t)
                if t.kind == Kind::Ident
                    || ['<', '>', ',', '?', '.'].iter().any(|c| t.is_p(*c)) =>
            {
                let Some(before) = end.checked_sub(1) else {
                    return false;
                };
                end = before;
            }
            _ => break,
        }
    }
    let end = match tok(end) {
        Some(t) if t.is_p(':') => end.checked_sub(1),
        _ => Some(last),
    };
    let start = end
        .filter(|k| tok(*k).is_some_and(|t| t.is_p(')')))
        .and_then(|k| m.get(k).copied())
        .filter(|o| *o != NO_MATCH);
    let Some(name) = start.and_then(|o| o.checked_sub(1)) else {
        return false;
    };
    let kind = name.checked_sub(1).and_then(tok);
    tok(name).is_some_and(|t| t.kind == Kind::Ident)
        && kind.is_some_and(|k| {
            // `String f(x) {`, and no `else f(x) {`.
            let typed = k.kind == Kind::Ident
                && tok(name).is_some_and(|t| t.line == k.line)
                && !["else", "return", "in", "by"].contains(&k.text.as_str());
            typed || (k.is_p('.') && chain_is_function(toks, m, name))
        })
}

/// `fun Project.f(x) {`.
fn chain_is_function(toks: &[Tok], m: &[usize], name: usize) -> bool {
    let (start, _) = chain_start(toks, m, name);
    let before = start.checked_sub(1).and_then(|k| toks.get(k));
    before.is_some_and(|t| t.is_id("fun"))
}

// ---------------------------------------------------------------- variables

/// Most values of one variable that are told apart.
const MAX_VALUES: usize = 8;

/// The values that a script gives a variable.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct Values {
    /// Each value it can have, with the line of the assignment.
    pub all: Vec<(Val, u32)>,
    /// Whether one of them is assigned in any case.
    pub certain: bool,
}

impl Values {
    fn add(&mut self, val: &Val, line: u32) {
        if self.all.iter().any(|(v, _)| v == val) {
            return;
        }
        if self.all.len() == MAX_VALUES {
            // Too many to follow is as good as computed.
            self.all = vec![(Val::Computed("too many values".to_string()), line)];
        } else {
            self.all.push((val.clone(), line));
        }
    }

    pub(crate) fn join(&mut self, other: &Values) {
        for (val, line) in &other.all {
            self.add(val, *line);
        }
    }

    /// The one value there is, with its line.
    pub(crate) fn only(&self) -> Option<&(Val, u32)> {
        match &self.all[..] {
            [one] => Some(one),
            _ => None,
        }
    }
}

/// The variables of one script by name; an entry of a map is `map.key`, and
/// `map.*` is what may be any of them.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct Vars {
    /// As the script itself reads them.
    pub own: HashMap<String, Values>,
    /// Those that are properties of the project, which its other scripts and
    /// its subprojects read too.
    pub shared: HashMap<String, Values>,
    /// Properties that a block for other projects sets.
    pub cross: HashMap<String, Values>,
    /// Properties that the script sets on the root project by name.
    pub of_root: HashMap<String, Values>,
}

/// One assignment.
struct Site {
    name: String,
    val: Val,
    line: u32,
    /// Where the assignment starts and what it assigns ends.
    from: usize,
    to: usize,
    sometimes: bool,
    /// A property of the project; else a variable of the script.
    shared: bool,
    cross: bool,
    of_root: bool,
    /// `x = 1` alone: `x` must be known from elsewhere.
    bound: bool,
}

const DECLARES: &[&str] = &["val", "var", "def", "final"];

/// The token that opens each block or bracket, and what holds in it, that of
/// the blocks around it too.
struct Open {
    at: usize,
    /// Where in the open ones the innermost block is.
    block: Option<usize>,
    /// Not a block: `(` or `[`.
    bracket: bool,
    /// It may not run, or run later.
    later: bool,
    cross: bool,
    /// Its name has to do with versions.
    weighty: bool,
    /// Directly in `ext {`.
    ext: bool,
    /// Names that mean something else in it.
    hidden: Vec<String>,
}

struct Sites<'t> {
    reader: Reader<'t>,
    toks: &'t [Tok],
    m: &'t [usize],
    sometimes: &'t [bool],
    open: Vec<Open>,
    /// How many open blocks have a name that means something else in them.
    hidden: HashMap<String, usize>,
    /// Where the last assignment ends that was read, and in what block.
    line_end: std::cell::Cell<(usize, usize, usize)>,
    /// How many tokens before each one have to do with versions.
    weighty: Vec<u32>,
    found: Vec<Site>,
}

/// Words of a block that can read a variable for a version.
const WEIGHTY: &[&str] = &[
    "dependencies",
    "constraints",
    "force",
    "useVersion",
    "resolutionStrategy",
    "ext",
    "extra",
    "apply",
];

impl Sites<'_> {
    fn tok(&self, k: usize) -> Option<&Tok> {
        self.toks.get(k)
    }

    fn is(&self, k: usize, c: char) -> bool {
        self.tok(k).is_some_and(|t| t.is_p(c))
    }

    /// `=`, and no `==`.
    fn assigns(&self, k: usize) -> bool {
        self.is(k, '=') && !self.is(k + 1, '=')
    }

    fn close(&self, k: usize) -> Option<usize> {
        self.m.get(k).copied().filter(|c| *c != NO_MATCH && *c > k)
    }

    fn run(&mut self) {
        for i in 0..self.toks.len() {
            let Some(t) = self.toks.get(i) else {
                break;
            };
            if t.is_p('{') || t.is_p('(') || t.is_p('[') {
                let open = self.opened(i);
                if t.is_p('{') {
                    let around = self.open.last().filter(|o| o.bracket);
                    self.reader.enter(i, around.map(|o| o.at));
                }
                self.open.push(open);
                if t.is_p('{') {
                    self.parameters(i);
                }
            } else if t.is_p('}') || t.is_p(')') || t.is_p(']') {
                if self.m.get(i).is_some_and(|o| *o != NO_MATCH) {
                    let ended = self.open.pop();
                    if t.is_p('}') {
                        self.reader.open.pop();
                    }
                    for name in ended.map_or(Vec::new(), |o| o.hidden) {
                        if let Some(n) = self.hidden.get_mut(&name) {
                            *n -= 1;
                        }
                    }
                }
            } else if t.kind == Kind::Ident && !self.declaration(i) {
                self.assignment(i);
            }
        }
    }

    fn opened(&self, i: usize) -> Open {
        let bracket = !self.is(i, '{');
        let named = callee(self.toks, self.m, i).filter(|_| !bracket);
        let name = named.and_then(|(k, _)| self.tok(k)).map(|t| &t.text[..]);
        let name = name.unwrap_or_default();
        let around = self.open.last();
        let of_projects = matches!(name, "allprojects" | "subprojects" | "configure")
            || (name == "project" && named.is_some_and(|(_, called)| called));
        Open {
            at: i,
            block: match around {
                _ if !bracket => Some(self.open.len()),
                around => around.and_then(|o| o.block),
            },
            bracket,
            later: around.is_some_and(|o| o.later) || (!bracket && !RUN_AT_ONCE.contains(&name)),
            cross: around.is_some_and(|o| o.cross) || of_projects,
            weighty: around.is_some_and(|o| o.weighty) || WEIGHTY.contains(&name),
            ext: matches!(name, "ext" | "extra"),
            hidden: Vec::new(),
        }
    }

    /// The innermost block.
    fn block(&self) -> Option<&Open> {
        self.open.get(self.open.last()?.block?)
    }

    /// Whether the innermost block can read a variable for a version.
    fn is_weighty(&self) -> bool {
        let Some(block) = self.block() else {
            return true;
        };
        let end = self.close(block.at).unwrap_or(self.toks.len());
        let count = |k: usize| self.weighty.get(k).copied().unwrap_or(0);
        count(end) > count(block.at) || self.open.last().is_some_and(|o| o.weighty)
    }

    /// `name` is another variable in the innermost block, which reads no
    /// version.
    fn is_own_in_block(&mut self, name: &str) {
        let block = self.open.last().and_then(|o| o.block);
        if let Some(block) = block.and_then(|b| self.open.get_mut(b)) {
            block.hidden.push(name.to_string());
            *self.hidden.entry(name.to_string()).or_default() += 1;
        }
    }

    /// Where the statement ends whose value starts at `start`. Those on one
    /// line end together.
    fn end_of(&self, start: usize) -> usize {
        let block = self.open.last().map_or(0, |o| o.at + 1);
        let (from, to, of) = self.line_end.get();
        if of == block && from <= start && start < to {
            return to;
        }
        let end = logical_end(self.toks, self.m, start, true);
        self.line_end.set((start, end, block));
        end
    }

    /// `name` means something of its own in the innermost block.
    fn hide(&mut self, name: &str, at: usize) {
        if self.is_weighty() {
            let line = self.tok(at).map_or(0, |t| t.line);
            let val = Val::Computed(name.to_string());
            self.push(name, val, line, (at, at + 1), true, true);
        } else {
            self.is_own_in_block(name);
        }
    }

    /// The parameters of the closure or of the function whose body opens at
    /// `open`, and the variable of a loop: `{ v ->`, `fun f(v: String) {`,
    /// `for (v in list) {`.
    fn parameters(&mut self, open: usize) {
        let mut names: Vec<(String, usize)> = Vec::new();
        let mut k = open + 1;
        while let Some(t) = self.tok(k).filter(|_| k < open + 32) {
            if t.is_p('-') && self.is(k + 1, '>') {
                let idents = (open + 1..k).filter_map(|j| Some((j, self.tok(j)?)));
                names.extend(
                    idents
                        .filter(|(_, t)| t.kind == Kind::Ident)
                        .map(|(j, t)| (t.text.clone(), j)),
                );
                break;
            }
            let part = t.kind == Kind::Ident || [',', ':', '(', ')'].iter().any(|c| t.is_p(*c));
            if !part {
                break;
            }
            k += 1;
        }
        let head = open
            .checked_sub(1)
            .filter(|k| self.is(*k, ')'))
            .and_then(|end| Some((*self.m.get(end)?, end)))
            .filter(|(start, _)| *start != NO_MATCH);
        if let Some((start, end)) = head {
            let kept = is_kept(self.toks, self.m, open);
            let looped = (start.checked_sub(1).and_then(|k| self.tok(k)))
                .is_some_and(|t| t.is_id("for") || t.is_id("catch"));
            for j in start + 1..end {
                let Some(t) = self.tok(j).filter(|t| t.kind == Kind::Ident) else {
                    continue;
                };
                let ends = [',', ')', ':', '='].iter().any(|c| self.is(j + 1, *c));
                let read = self.tok(j + 1).is_some_and(|t| t.is_id("in"));
                if (kept && ends) || (looped && (ends || read)) {
                    names.push((t.text.clone(), j));
                }
            }
        }
        for (name, at) in names {
            self.hide(&name, at);
        }
    }

    /// `def x = ...`, `val x: String = ...`, `String x = ...`,
    /// `val x by extra(...)` and `def (a, b) = ...`.
    fn declaration(&mut self, i: usize) -> bool {
        let Some(t) = self.toks.get(i) else {
            return false;
        };
        let keyword = DECLARES.contains(&t.text.as_str());
        let Some(next) = self.toks.get(i + 1) else {
            return false;
        };
        if keyword && next.is_p('(') {
            if let Some(end) = self.close(i + 1) {
                for j in i + 2..end {
                    let name = self.toks.get(j).filter(|t| t.kind == Kind::Ident);
                    let ends = self.is(j + 1, ',') || self.is(j + 1, ')') || self.is(j + 1, ':');
                    if let Some(name) = name.filter(|_| ends) {
                        let val = Val::Computed(name.text.clone());
                        self.declared(&name.text, val, name.line, (i, end + 1), false);
                    }
                }
            }
            return true;
        }
        if next.kind != Kind::Ident || (keyword && DECLARES.contains(&next.text.as_str())) {
            return keyword;
        }
        // `def String x = ...`
        let typed = |k: usize| {
            let named = self.tok(k).is_some_and(|t| t.kind == Kind::Ident);
            named && self.assigns(k + 1) && self.tok(k).is_some_and(|x| x.line == t.line)
        };
        let name = if keyword && typed(i + 2) {
            i + 2
        } else {
            i + 1
        };
        if !keyword && !(typed(i + 1) && stmt_start(self.toks, i)) {
            return false;
        }
        let Some(var) = self.toks.get(name) else {
            return true;
        };
        let mut k = name + 1;
        if self.is(k, ':') {
            // A type, as `Map<String, String>?`.
            k += 1;
            while self.tok(k).is_some_and(|t| {
                (t.kind == Kind::Ident && !t.is_id("by"))
                    || ['<', '>', ',', '?', '.'].iter().any(|c| t.is_p(*c))
            }) {
                k += 1;
            }
        }
        if self.assigns(k) {
            let end = self.end_of(k + 1);
            self.declared_as(&var.text, k + 1, end, var.line, i);
        } else if self.tok(k).is_some_and(|t| t.is_id("by")) {
            let end = logical_end(self.toks, self.m, k + 1, false);
            let rhs = self.toks.get(k + 1..end).unwrap_or_default();
            // `by extra`, `by project`: a name for what is assigned elsewhere.
            if let [e, open, inner @ .., _] = rhs
                && (open.is_p('(') || open.is_p('{'))
                && e.is_id("extra")
            {
                self.declared(&var.text, val_of(inner), var.line, (i, end), true);
            } else if rhs.iter().any(|t| t.is_p('{')) {
                let val = Val::Computed(var.text.clone());
                self.declared(&var.text, val, var.line, (i, end), false);
            }
        } else if self.block().is_some() {
            self.hide(&var.text, name);
        }
        true
    }

    fn declared_as(&mut self, name: &str, from: usize, to: usize, line: u32, at: usize) {
        let rhs = self.toks.get(from..to).unwrap_or_default();
        for (name, val) in entries(name, rhs) {
            self.declared(&name, val, line, (at, to), false);
        }
    }

    fn declared(&mut self, name: &str, val: Val, line: u32, at: (usize, usize), shared: bool) {
        // One inside a block is another variable, which only the block reads.
        let nested = self.block().is_some_and(|b| !b.ext) && !shared;
        if nested && !self.is_weighty() {
            self.is_own_in_block(name);
            return;
        }
        // After the block the one outside of it is meant again.
        self.push(name, val, line, at, nested, true);
        if let Some(site) = self.found.last_mut().filter(|_| shared) {
            site.shared = true;
        }
    }

    fn push(
        &mut self,
        name: &str,
        val: Val,
        line: u32,
        (from, to): (usize, usize),
        sometimes: bool,
        bound: bool,
    ) {
        let around = self.open.last();
        let later = around.is_some_and(|o| o.later);
        let conditional = self.sometimes.get(from).copied().unwrap_or(true);
        let site = Site {
            name: name.to_string(),
            val,
            line,
            from,
            to,
            sometimes: sometimes || later || conditional,
            shared: false,
            cross: around.is_some_and(|o| o.cross),
            of_root: false,
            bound,
        };
        self.found.push(site);
    }

    /// `x = ...`, `ext.x = ...`, `extra["x"] = ...`, `ext.set("x", ...)`,
    /// `map.key = ...`, `x += ...` at `i`.
    fn assignment(&mut self, i: usize) {
        let before = i.checked_sub(1).and_then(|k| self.tok(k));
        // A part of a chain, a named argument, or the name of a declaration.
        let line = self.tok(i).map_or(0, |t| t.line);
        let named = |p: &Tok| p.kind == Kind::Ident && p.line == line && !p.is_id("else");
        // `p.ext.v = ...`, `project(":x").ext.v = ...`: of another project, or
        // of this one.
        let is_ext = self
            .tok(i)
            .is_some_and(|t| t.is_id("ext") || t.is_id("extra"));
        let after_a_dot = before.is_some_and(|p| p.is_p('.'));
        let place = (is_ext && after_a_dot).then(|| self.reader.statement(i));
        // That of `rootProject.ext` is read from the start of the chain.
        let of_another = place
            .flatten()
            .and_then(|p| p.spread)
            .is_some_and(|s| !s.is_root());
        if (before.is_some_and(|p| p.is_p('.') || named(p)) && !of_another)
            || self.open.last().is_some_and(|o| o.bracket)
        {
            return;
        }
        let mut path: Vec<&str> = Vec::new();
        let mut k = i;
        loop {
            let Some(t) = self.tok(k).filter(|t| t.kind == Kind::Ident) else {
                return;
            };
            path.push(&t.text);
            k += 1;
            while self.is(k, '[')
                && self.tok(k + 1).is_some_and(|t| t.kind == Kind::Str)
                && self.is(k + 2, ']')
            {
                path.push(self.tok(k + 1).map_or("", |t| &t.text));
                k += 3;
            }
            if self.is(k, '.') && self.tok(k + 1).is_some_and(|t| t.kind == Kind::Ident) {
                k += 1;
            } else {
                break;
            }
        }
        let mut shared = self.block().is_some_and(|o| o.ext);
        let mut of_root = false;
        let mut skip = 0;
        for part in &path {
            match *part {
                "ext" | "extra" => shared = true,
                "rootProject" => of_root = true,
                "project" | "this" => {}
                _ => break,
            }
            skip += 1;
        }
        let path = path.split_off(skip);
        let mut sites: Vec<(String, Val, usize)> = Vec::new();
        let computed = |k: usize| Val::Computed(super::gradle::text_of(&self.toks[i..k]));
        let args = |call: usize| call_args(self.toks, self.m, call);
        match &path[..] {
            // `ext["x"] = ...` has its name in the brackets.
            [..] if self.assigns(k) && !path.is_empty() => {
                let end = self.end_of(k + 1);
                let rhs = self.toks.get(k + 1..end).unwrap_or_default();
                let of = entries(&path.join("."), rhs);
                sites.extend(of.into_iter().map(|(name, val)| (name, val, end)));
            }
            [.., "set" | "setProperty" | "put"] => {
                let Some((args, end)) = args(k - 1) else {
                    return;
                };
                let [key, value] = &args[..] else {
                    return;
                };
                if let ([key], true) = (&key[..], key.first().is_some_and(is_text)) {
                    let mut name = path[..path.len() - 1].to_vec();
                    name.push(&key.text);
                    sites.push((name.join("."), val_of(value), end));
                    shared |= path.last() == Some(&"setProperty");
                }
            }
            [map @ .., "putAll" | "clear" | "remove"] if !map.is_empty() => {
                sites.push((format!("{}.*", map.join(".")), computed(k), k + 1));
            }
            [] => {}
            // `x += "1"`, `map << [a: "1"]`.
            _ => {
                let twice = |a, b| self.is(k, a) && self.is(k + 1, b);
                let changed = [('+', '='), ('-', '='), ('?', '='), ('<', '<'), ('+', '+')];
                if changed.into_iter().any(|(a, b)| twice(a, b)) {
                    let name = path.join(".");
                    sites.push((format!("{name}.*"), computed(k), k + 2));
                    sites.push((name, computed(k), k + 2));
                }
            }
        }
        for (name, val, end) in sites {
            let head = name.split('.').next().unwrap_or_default();
            let hidden = !shared && self.hidden.get(head).is_some_and(|n| *n > 0);
            // A version or a group is one of the publication or the like.
            let another = matches!(name.as_str(), "version" | "group")
                && !shared
                && self.open.last().is_some_and(|o| o.later || o.cross);
            if hidden || another {
                continue;
            }
            // Changing a map keeps the rest of it.
            let sometimes = name.ends_with(".*") || of_another;
            self.push(&name, val, line, (i, end), sometimes, shared);
            if let Some(site) = self.found.last_mut() {
                (site.shared, site.of_root) = (shared, of_root && shared);
                site.cross |= of_another;
            }
        }
    }
}

fn is_text(t: &Tok) -> bool {
    t.kind == Kind::Str && !t.text.contains('$')
}

/// Whether the tokens are one pair of brackets and what is in it.
fn is_one_group(toks: Option<&[Tok]>) -> bool {
    let Some(toks) = toks else {
        return false;
    };
    let m = super::gradle::matching(toks);
    m.first()
        .is_some_and(|end| *end != NO_MATCH && end + 1 == toks.len())
}

/// The value of `name`, or those of its entries where it is a map literal:
/// `[a: '1', b: '2']`.
fn entries(name: &str, rhs: &[Tok]) -> Vec<(String, Val)> {
    // `x ? "1" : "2"`, `if (x) "1" else "2"`: one of the two.
    if let [head @ .., a, between, b] = rhs
        && a.kind == Kind::Str
        && b.kind == Kind::Str
        && match (head.first(), head.last()) {
            (Some(_), Some(ask)) if ask.is_p('?') => between.is_p(':'),
            (Some(first), Some(close)) if close.is_p(')') => {
                first.is_id("if") && between.is_id("else") && is_one_group(head.get(1..))
            }
            _ => false,
        }
    {
        let of = |t: &Tok| (name.to_string(), val_of(std::slice::from_ref(t)));
        return vec![of(a), of(b)];
    }
    let mut out = vec![(name.to_string(), val_of(rhs))];
    if let [open, inner @ .., close] = rhs
        && open.is_p('[')
        && close.is_p(']')
    {
        for entry in split_commas(inner) {
            if let [key, colon, value @ ..] = &entry[..]
                && matches!(key.kind, Kind::Ident | Kind::Str)
                && colon.is_p(':')
            {
                out.push((format!("{name}.{}", key.text), val_of(value)));
            }
        }
    } else if let [make, open, inner @ .., close] = rhs
        && (make.is_id("mapOf") || make.is_id("mutableMapOf"))
        && open.is_p('(')
        && close.is_p(')')
    {
        // `mapOf("a" to "1")`
        for entry in split_commas(inner) {
            if let [key, to, value @ ..] = &entry[..]
                && is_text(key)
                && to.is_id("to")
            {
                out.push((format!("{name}.{}", key.text), val_of(value)));
            }
        }
    } else if let Some((_, val @ Val::Computed(_))) = out.first() {
        // It may be a map, whose entries are not known then.
        let entries = (format!("{name}.*"), val.clone());
        out.push(entries);
    }
    out
}

/// `map.key` for `map["key"]`.
pub(crate) fn of_a_map(expr: &str) -> Option<String> {
    let (map, rest) = expr.strip_suffix(']')?.split_once('[')?;
    let quote = rest.chars().next().filter(|c| matches!(c, '"' | '\''))?;
    let key = rest.strip_prefix(quote)?.strip_suffix(quote)?;
    let word = |s: &str, more: &str| {
        !s.is_empty()
            && s.chars()
                .all(|c| c.is_alphanumeric() || c == '_' || more.contains(c))
    };
    let of_a_project = ["ext", "extra", "properties"]
        .iter()
        .any(|name| map.rsplit('.').next() == Some(name));
    (word(map, ".") && word(key, "-.") && !of_a_project).then(|| format!("{map}.{key}"))
}

/// The name of a property that an expression reads by a text:
/// `property("x")`, `extra["x"]`, `providers.gradleProperty("x")`. `None`: it
/// is no such call, as `props.getProperty("x")` of a file that the script
/// reads, or `System.getProperty("x")`.
pub(crate) fn property_name(expr: &str) -> Option<&str> {
    let expr = expr.trim();
    let open = expr.find(['(', '['])?;
    let (call, rest) = expr.split_at(open);
    if call.is_empty() {
        // `(property("x") as String)`
        return property_name(expr.strip_prefix('(')?.strip_suffix(')')?);
    }
    let (on, name) = call.rsplit_once('.').unwrap_or(("", call));
    let of_a_project = |on: &str| {
        let mut parts = on.split('.').filter(|p| !p.is_empty());
        parts.all(|p| matches!(p, "project" | "rootProject" | "this"))
    };
    let on_its_own = |on: &str| {
        let on = on.strip_suffix("ext").or(on.strip_suffix("extra"));
        on.is_some_and(of_a_project)
    };
    let known = match name {
        "property" | "findProperty" | "getProperty" | "ext" | "extra" | "properties"
        | "hasProperty" => of_a_project(on) || on_its_own(on),
        "get" | "getOrNull" => on_its_own(on),
        "gradleProperty" => on.rsplit('.').next() == Some("providers"),
        _ => false,
    };
    let quote = rest
        .get(1..2)
        .filter(|q| known && ["\"", "'"].contains(q))?;
    let (key, after) = rest.get(2..)?.split_once(quote)?;
    let close = if rest.starts_with('(') { ')' } else { ']' };
    let after = after.trim_start().strip_prefix(close)?.trim();
    if name == "hasProperty" {
        // `hasProperty("x") ? x : "1.5"`
        let read = after.strip_prefix('?')?.split_once(':')?.0.trim();
        return (read == key || property_name(read) == Some(key)).then_some(key);
    }
    // What a value that is there goes through unchanged: `.toString()`, a
    // default, and not `.replace(...)`.
    let same = [
        "!!",
        "as String?",
        "as String",
        ".toString()",
        "?.toString()",
        ".get()",
        ".orNull",
        ".trim()",
    ];
    let mut left = after;
    while let Some(more) = same.iter().find_map(|s| left.strip_prefix(s)) {
        left = more.trim_start();
    }
    let default = ["?:", ".getOrElse(", ".orElse("];
    (left.is_empty() || default.iter().any(|d| left.starts_with(d))).then_some(key)
}

/// The variables of a script.
pub(crate) fn vars(toks: &[Tok], m: &[usize], sometimes: &[bool], kotlin: bool) -> Vars {
    let mut weighty = Vec::with_capacity(toks.len() + 1);
    let mut count = 0u32;
    for t in toks {
        weighty.push(count);
        let counts = t.kind == Kind::Ident && WEIGHTY.contains(&t.text.as_str());
        count += u32::from(counts);
    }
    weighty.push(count);
    let mut sites = Sites {
        reader: Reader::new(toks, m, kotlin),
        toks,
        m,
        sometimes,
        open: Vec::new(),
        hidden: HashMap::new(),
        line_end: std::cell::Cell::new((0, 0, 0)),
        weighty,
        found: Vec::new(),
    };
    sites.run();
    let found = sites.found;
    // Where the ones that are assigned again are read.
    let mut again: HashMap<&str, usize> = HashMap::new();
    for site in &found {
        let head = site.name.split('.').next().unwrap_or_default();
        *again.entry(head).or_default() += 1;
    }
    again.retain(|_, n| *n > 1);
    let mut read: HashMap<&str, Vec<usize>> = HashMap::new();
    if !again.is_empty() {
        for (i, t) in toks.iter().enumerate() {
            if t.kind == Kind::Ident {
                if let Some((name, _)) = again.get_key_value(t.text.as_str()) {
                    read.entry(name).or_default().push(i);
                }
            } else if t.kind == Kind::Str && t.text.contains('$') {
                let word = |c: char| !(c.is_alphanumeric() || c == '_');
                for text in t.text.split(word) {
                    if let Some((name, _)) = again.get_key_value(text) {
                        read.entry(name).or_default().push(i);
                    }
                }
            }
        }
    }
    let known: HashSet<&str> = (found.iter())
        .filter(|s| s.bound)
        .map(|s| s.name.split('.').next().unwrap_or_default())
        .collect();
    // `x = 1` for the property `ext.x` changes that.
    let properties: HashSet<&str> = (found.iter())
        .filter(|s| s.shared && !s.of_root && !s.cross)
        .map(|s| s.name.split('.').next().unwrap_or_default())
        .collect();
    let mut out = Vars::default();
    let mut last: HashMap<&str, usize> = HashMap::new();
    let mut before: Option<(&str, usize)> = None;
    for site in &found {
        let head = site.name.split('.').next().unwrap_or_default();
        let from = last.insert(head, site.to).unwrap_or(0);
        let same = before.replace((site.name.as_str(), site.to));
        let same = same == Some((site.name.as_str(), site.to));
        let unread = || {
            let at = read.get(head).map_or(&[][..], Vec::as_slice);
            let next = at.partition_point(|i| *i < from);
            at.get(next).is_none_or(|i| *i >= site.from)
        };
        let mut into = vec![&mut out.own];
        if site.of_root {
            into.push(&mut out.of_root);
        } else if site.cross && site.shared {
            into.push(&mut out.cross);
        } else if site.shared || properties.contains(head) || !known.contains(head) {
            into.push(&mut out.shared);
        }
        let replaces = !site.sometimes && !same && unread();
        for map in into {
            let values = map.entry(site.name.clone()).or_default();
            if replaces {
                *values = Values::default();
            }
            values.add(&site.val, site.line);
            values.certain |= !site.sometimes;
        }
    }
    out
}

// ---------------------------------------------------------------- configurations

/// What a script says of the configurations of its project.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct Extends {
    /// `sub extendsFrom sup`, and whether a condition decides on it.
    pub pairs: Vec<(String, String, bool)>,
    /// The configurations that the script makes.
    pub made: BTreeSet<String>,
    /// The source sets that it makes.
    pub sets: BTreeSet<String>,
    /// An `extendsFrom` that is not understood.
    pub unread: bool,
}

/// The configuration that an expression names: `mine`, `"mine"`,
/// `configurations.mine`, `configurations["mine"]`,
/// `configurations.named("mine")`, each also with `.get()`.
fn configuration(toks: &[Tok]) -> Option<String> {
    let mut e = toks;
    while let [rest @ .., dot, get, open, close] = e {
        if !(dot.is_p('.') && get.is_id("get") && open.is_p('(') && close.is_p(')')) {
            break;
        }
        e = rest;
    }
    if let [project, dot, rest @ ..] = e
        && project.is_id("project")
        && dot.is_p('.')
    {
        e = rest;
    }
    let name = match e {
        [one] => one,
        [all, dot, one] if all.is_id("configurations") && dot.is_p('.') => {
            return text_or_name(one).filter(|name| !is_of_the_container(name));
        }
        [all, open, one, close]
            if all.is_id("configurations") && open.is_p('[') && close.is_p(']') =>
        {
            one
        }
        [all, dot, by, open, one, close]
            if all.is_id("configurations")
                && dot.is_p('.')
                && open.is_p('(')
                && close.is_p(')')
                && CALLS_BY_NAME.contains(&by.text.as_str()) =>
        {
            one
        }
        _ => return None,
    };
    // In brackets a name is a variable.
    if e.len() == 1 {
        text_or_name(name)
    } else {
        is_text(name).then(|| name.text.clone())
    }
}

fn text_or_name(t: &Tok) -> Option<String> {
    (t.kind == Kind::Ident || is_text(t)).then(|| t.text.clone())
}

/// The configuration that the block opening at `open` configures, when it is
/// one: `mine {` inside `configurations {`, `configurations.named("mine") {`,
/// `val mine by configurations.creating {`.
fn configured(toks: &[Tok], m: &[usize], open: usize, outer: bool) -> Option<String> {
    let last = open.checked_sub(1)?;
    let (name, _) = callee(toks, m, open).or_else(|| {
        // `configurations["mine"] {`
        let start = m.get(last).copied().filter(|o| *o != NO_MATCH)?;
        Some((start.checked_sub(1)?, true))
    })?;
    let (start, _) = chain_start(toks, m, name);
    if matches!(toks.get(name)?.text.as_str(), "creating" | "registering") {
        return before_by(toks, start).map(|t| t.text.clone());
    }
    let chain = toks.get(start..open)?;
    if chain.first()?.is_id("configurations") {
        return (chain.len() > 1).then(|| configuration(chain)).flatten();
    }
    if !outer {
        return None;
    }
    match chain {
        [one] if is_of_the_container(&one.text) => None,
        [one] => Some(one.text.clone()),
        [by, open, one, close] if open.is_p('(') && close.is_p(')') && is_text(one) => {
            (CALLS_BY_NAME.contains(&by.text.as_str())).then(|| one.text.clone())
        }
        _ => None,
    }
}

/// The name of `val mine by ...` and `val mine: Configuration by ...`, whose
/// value starts at `start`.
fn before_by(toks: &[Tok], start: usize) -> Option<&Tok> {
    let by = start.checked_sub(1)?;
    let last = by.checked_sub(1).filter(|_| toks[by].is_id("by"))?;
    let typed = last.checked_sub(2).filter(|_| toks[last - 1].is_p(':'));
    toks.get(typed.unwrap_or(last))
}

/// Words in `configurations {}` that name no configuration.
const OF_ALL: &[&str] = &["all", "configureEach", "each", "matching", "if", "else"];

pub(crate) fn extends(toks: &[Tok], m: &[usize], sometimes: &[bool]) -> Extends {
    let mut out = Extends::default();
    // Variables, which can be a configuration of another name.
    let mut variables: HashSet<&str> = HashSet::new();
    for (i, t) in toks.iter().enumerate() {
        let assigned = toks.get(i + 1).is_some_and(|n| n.is_p('='));
        let declared = i.checked_sub(1).and_then(|k| toks.get(k));
        if assigned
            && t.kind == Kind::Ident
            && declared.is_some_and(|d| d.kind == Kind::Ident && d.line == t.line)
        {
            variables.insert(&t.text);
        }
    }
    let is_variable = |e: &[Tok]| matches!(e, [one, ..] if variables.contains(one.text.as_str()));
    // For each open block whether it is `configurations {`, `sourceSets {`,
    // and the configuration it is for.
    #[derive(Default)]
    struct Block {
        all: bool,
        sets: bool,
        one: Option<String>,
    }
    let mut open: Vec<Block> = Vec::new();
    // Where the arguments end that were read last.
    let mut read = 0;
    for (i, t) in toks.iter().enumerate() {
        if t.is_p('{') {
            let outer = open.last().is_some_and(|b| b.all);
            let name = callee(toks, m, i).and_then(|(k, _)| toks.get(k));
            let is = |s: &str| name.is_some_and(|n| n.is_id(s));
            open.push(Block {
                all: is("configurations"),
                sets: is("sourceSets"),
                one: configured(toks, m, i, outer),
            });
            continue;
        }
        if t.is_p('}') {
            open.pop();
            continue;
        }
        if t.kind != Kind::Ident {
            continue;
        }
        let (inner_all, inner_sets) = open.last().map_or((false, false), |b| (b.all, b.sets));
        let next = toks.get(i + 1);
        let alone =
            next.is_none_or(|n| n.line > t.line || n.is_p('{') || n.is_p('}') || n.is_p(';'));
        if (inner_all || inner_sets) && alone && stmt_start(toks, i) {
            if !OF_ALL.contains(&t.text.as_str()) {
                let into = if inner_all {
                    &mut out.made
                } else {
                    &mut out.sets
                };
                into.insert(t.text.clone());
            }
            continue;
        }
        match t.text.as_str() {
            "create" | "register" | "maybeCreate" | "creating" | "registering" => {
                let (start, _) = chain_start(toks, m, i);
                let of = |name: &str, inner: bool| {
                    toks.get(start).is_some_and(|t| t.is_id(name)) || (inner && start == i)
                };
                let name = if t.text.ends_with("ing") {
                    // `val mine by configurations.creating`
                    before_by(toks, start)
                } else {
                    let k = i + 1 + usize::from(next.is_some_and(|n| n.is_p('(')));
                    toks.get(k).filter(|t| is_text(t))
                };
                let Some(name) = name.map(|t| t.text.clone()) else {
                    continue;
                };
                if of("configurations", inner_all) {
                    out.made.insert(name);
                } else if of("sourceSets", inner_sets) {
                    out.sets.insert(name);
                }
            }
            "extendsFrom" | "setExtendsFrom" if i >= read => {
                let (start, _) = chain_start(toks, m, i);
                let sub = if start < i {
                    (toks.get(start..i - 1).filter(|e| !is_variable(e))).and_then(configuration)
                } else {
                    open.last().and_then(|b| b.one.clone())
                };
                let args = call_args(toks, m, i).map(|(args, end)| {
                    read = end;
                    args
                });
                let sups: Option<Vec<String>> = args.and_then(|a| {
                    let of = a
                        .iter()
                        .map(|a| configuration(a).filter(|_| !is_variable(a)));
                    of.collect()
                });
                let (Some(sub), Some(sups)) = (sub, sups) else {
                    out.unread = true;
                    continue;
                };
                let sometimes = sometimes.get(i).copied().unwrap_or(true);
                out.pairs
                    .extend(sups.into_iter().map(|sup| (sub.clone(), sup, sometimes)));
            }
            _ => {}
        }
    }
    out
}

// ---------------------------------------------------------------- eachDependency

/// `if (requested.group == "g" && requested.name == "a") useVersion("1.5")`.
#[derive(Debug, Clone)]
pub(crate) struct Use {
    pub group: Option<String>,
    pub name: Option<String>,
    /// The argument of `useVersion`.
    pub version: Vec<Tok>,
    pub line: u32,
    /// The condition says more than the group and the name.
    pub partly: bool,
    /// And it can hold for some requests of a package only.
    pub by_request: bool,
}

/// What of a rule can change a version.
const CHANGES: &[&str] = &["useVersion", "useTarget", "return"];

/// The rules of `eachDependency {}`, whose body is `toks[a..b]`. `None`: they
/// are not all of that form.
pub(crate) fn each_dependency(toks: &[Tok], m: &[usize], a: usize, b: usize) -> Option<Vec<Use>> {
    let changes = |t: &Tok| t.kind == Kind::Ident && CHANGES.contains(&t.text.as_str());
    let mut out = Vec::new();
    let mut k = a;
    while k < b {
        let t = toks.get(k)?;
        if !t.is_id("if") {
            if changes(t) {
                // `useVersion("1.5")` alone is for every package.
                let alone = toks.get(a..b)?.iter().filter(|t| changes(t)).count() == 1;
                let (args, _) = call_args(toks, m, k).filter(|_| alone && t.is_id("useVersion"))?;
                let [version] = &args[..] else {
                    return None;
                };
                let whole = toks
                    .get(a..k)?
                    .iter()
                    .all(|t| !t.is_p('{') && !t.is_p('?') && !t.is_p('&') && !t.is_p('|'));
                return whole.then(|| {
                    vec![Use {
                        group: None,
                        name: None,
                        version: version.clone(),
                        line: t.line,
                        partly: false,
                        by_request: false,
                    }]
                });
            }
            k += 1;
            continue;
        }
        let close = m.get(k + 1).copied().filter(|c| *c != NO_MATCH && *c < b)?;
        let head = k;
        let mut end = close + 1;
        let body = if toks.get(end)?.is_p('{') {
            let start = end + 1;
            end = m.get(end).copied().filter(|c| *c != NO_MATCH && *c < b)?;
            start..end
        } else {
            let start = end;
            end = logical_end(toks, m, start, false).min(b);
            start..end
        };
        k = end;
        let first = body.start;
        let body = toks.get(body)?;
        if !body.iter().any(changes) {
            continue;
        }
        // Nothing but calls that stand for themselves.
        if body.iter().filter(|t| changes(t)).count() > 1
            || body
                .iter()
                .any(|t| t.is_id("if") || t.is_p('{') || t.is_p('?'))
        {
            return None;
        }
        let at = first + body.iter().position(|t| t.is_id("useVersion"))?;
        let (args, _) = call_args(toks, m, at)?;
        let [version] = &args[..] else {
            return None;
        };
        let (group, name, partly, by_name) = predicate(toks.get(head + 2..close)?)?;
        out.push(Use {
            group,
            name,
            version: version.clone(),
            line: toks.get(at)?.line,
            partly,
            by_request: !by_name,
        });
        // Whether an `else` is run is known only from the first condition.
        let otherwise = (k..b).find(|j| !toks.get(*j).is_some_and(|t| t.is_p('}') || t.is_p(';')));
        if otherwise.is_some_and(|j| toks.get(j).is_some_and(|t| t.is_id("else"))) {
            let more = toks.get(k..b)?.iter().any(changes);
            return (!more).then_some(out);
        }
    }
    Some(out)
}

/// A package that a rule names, or all of a group: `org.x*` is each group that
/// starts so.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Package {
    pub group: Option<String>,
    pub name: Option<String>,
}

impl Package {
    /// That of `g:a` and `g:a:1.5`.
    fn of(text: &str) -> Option<Package> {
        let mut parts = text.split(':');
        let part = |part: Option<&str>| {
            let known = part.filter(|p| !p.is_empty() && !p.contains(['$', '*', ' ']))?;
            Some(known.to_string())
        };
        Some(Package {
            group: Some(part(parts.next())?),
            name: Some(part(parts.next())?),
        })
    }

    /// What is known of one that a script computes: `"g:$name:1.5"`.
    pub(crate) fn of_text(arg: &[Tok]) -> Option<Package> {
        let [one] = arg else {
            return None;
        };
        let (group, rest) = (one.text.split_once(':')).filter(|_| one.kind == Kind::Str)?;
        if group.is_empty() || rest.is_empty() || group.contains(['$', '*', ' ', '{']) {
            return None;
        }
        Some(Package::of(&one.text).unwrap_or(Package {
            group: Some(group.to_string()),
            name: None,
        }))
    }
}

/// The packages of `add('api', 'g:a:1.5')` and the like. `None`: some of what
/// is added cannot be read.
pub(crate) fn added_by(args: &[Vec<Tok>]) -> Option<Vec<Package>> {
    const CALLS: &[&str] = &["project", "dependencies", "create", "add", "platform", "it"];
    let toks = || args.iter().flatten();
    let known = toks().all(|t| match t.kind {
        Kind::Ident => CALLS.contains(&t.text.as_str()),
        Kind::Punct => !t.is_p('{') && !t.is_p('+'),
        _ => true,
    });
    let texts = toks().filter(|t| t.kind == Kind::Str);
    // `'api'` names the configuration.
    let of: Option<Vec<Package>> = (texts.filter(|t| t.text.contains([':', '$'])))
        .map(|t| Package::of(&t.text))
        .collect();
    of.filter(|of| known && !of.is_empty() && of.len() <= MAX_PACKAGES)
}

/// The packages that a `dependencySubstitution` or a `componentSelection`
/// named at `i` is about: those it takes away and those it puts there. `None`:
/// it may be any.
pub(crate) fn replaced(toks: &[Tok], m: &[usize], i: usize) -> Option<Vec<Package>> {
    const CALLS: &[&str] = &[
        "substitute",
        "using",
        "with",
        "by",
        "because",
        "project",
        "platform",
        "variant",
        "withoutClassifier",
        "withoutArtifactSelectors",
        "if",
        "else",
    ];
    let is = |k: usize, c: char| toks.get(k).is_some_and(|t| t.is_p(c));
    let close = |k: usize| m.get(k).copied().filter(|c| *c != NO_MATCH && *c > k);
    let (from, to) = match () {
        () if is(i + 1, '{') => (i + 2, close(i + 1)?),
        () if is(i + 1, '(') => (i + 2, close(i + 1)?),
        () if is(i + 1, '.') => (i + 2, logical_end(toks, m, i + 2, false)),
        () => return None,
    };
    if to.saturating_sub(from) > 8 * MAX_BODY {
        return None;
    }
    let selects = toks.get(i)?.is_id("componentSelection");
    let of_all = |k: usize| {
        let end = close(k + 1).filter(|_| is(k + 1, '{'))?;
        changed(toks, m, k + 2, end)
    };
    if !selects && !toks.get(i)?.is_id("dependencySubstitution") {
        return None;
    }
    let mut out = Vec::new();
    let mut k = from;
    while k < to {
        let t = toks.get(k)?;
        let next = toks.get(k + 1).filter(|_| k + 1 < to);
        let called = next.is_some_and(|n| {
            n.is_p('(') || n.is_p('{') || (n.kind == Kind::Str && n.line == t.line)
        });
        k += 1;
        // A name that is only read, as a parameter, does nothing.
        if t.kind != Kind::Ident || !called {
            // `substitute x`
            if t.is_id("substitute")
                && !next.is_some_and(|n| n.is_id("module") || n.is_id("project"))
            {
                return None;
            }
            continue;
        }
        let of = if selects { "withModule" } else { "module" };
        if t.is_id(of) {
            let (args, end) = call_args(toks, m, k - 1)?;
            let [one] = args.first()?.as_slice() else {
                return None;
            };
            out.push(Package::of(&one.text).filter(|_| one.kind == Kind::Str)?);
            // The rule for it may say anything.
            let rule = end.max(k);
            k = if selects && is(rule, '{') {
                close(rule)?
            } else {
                k
            };
        } else if t.is_id("all") && !selects {
            // `all { if (it.requested.group == "g") it.useTarget(...) }`
            out.extend(of_all(k - 1)?);
            k = close(k)?;
        } else if (t.is_id("substitute") && !is(k, '('))
            || selects
            || !CALLS.contains(&t.text.as_str())
        {
            return None;
        }
    }
    let known = !out.is_empty() || from == to;
    (known && out.len() <= MAX_PACKAGES).then_some(out)
}

/// The packages whose version a rule of `eachDependency {}` may set that is
/// not followed, whose body is `toks[a..b]`: each call that sets one is behind
/// a condition that asks for them. `None`: it may be any.
pub(crate) fn changed(toks: &[Tok], m: &[usize], a: usize, b: usize) -> Option<Vec<Package>> {
    if b.saturating_sub(a) > MAX_BODY {
        return None;
    }
    // Other names of what is asked for: `def module = it.requested`.
    let mut names: Vec<&str> = Vec::new();
    for k in a..b {
        let is = |k: usize| toks.get(k).is_some_and(|t| t.is_p('='));
        let name = toks.get(k).filter(|t| t.kind == Kind::Ident);
        if let Some(name) = name.filter(|_| is(k + 1) && !is(k + 2)) {
            // No more than such a value has: many can stand on one line.
            let near = toks.get(..b.min(k + 32)).unwrap_or(toks);
            let end = logical_end(near, m, k + 2, false).min(b);
            let value = toks.get(k + 2..end).unwrap_or_default();
            // In brackets it is a type: `(ModuleComponentSelector) it.requested`.
            if value.last().is_some_and(|t| t.is_id("requested")) && !name.is_id("requested") {
                names.push(&name.text);
            }
        }
    }
    // The conditions, and what is run only where they hold.
    let mut branches: Vec<(usize, usize, Vec<Package>)> = Vec::new();
    for k in (a..b).filter(|k| toks.get(*k).is_some_and(|t| t.is_id("if"))) {
        let close = m.get(k + 1).copied().filter(|c| *c != NO_MATCH && *c < b)?;
        let body = close + 1;
        let end = if toks.get(body)?.is_p('{') {
            m.get(body).copied().filter(|c| *c != NO_MATCH)?
        } else {
            logical_end(toks, m, body, false)
        };
        if let Some(of) = asked_for(toks.get(k + 2..close)?, &names) {
            branches.push((body, end, of));
        }
    }
    let mut out: Vec<Package> = Vec::new();
    for k in a..b {
        let t = toks.get(k)?;
        if t.kind != Kind::Ident || !["useVersion", "useTarget"].contains(&t.text.as_str()) {
            continue;
        }
        let around = branches
            .iter()
            .rev()
            .find(|(from, to, _)| *from <= k && k < *to);
        out.extend(around?.2.iter().cloned());
        if t.is_id("useTarget") {
            let (args, _) = call_args(toks, m, k)?;
            match args.first()?.as_slice() {
                [one] => out.push(Package::of(&one.text).filter(|_| one.kind == Kind::Str)?),
                [project, open, ..] if project.is_id("project") && open.is_p('(') => {}
                _ => return None,
            }
        }
        if out.len() > MAX_PACKAGES {
            return None;
        }
    }
    out.dedup();
    (!out.is_empty()).then_some(out)
}

/// Most packages that one rule is kept for by their names, and the longest rule
/// that is looked through for them, in tokens.
const MAX_PACKAGES: usize = 256;
const MAX_BODY: usize = 2048;

/// The packages for which a condition can hold. `None`: it may be any.
fn asked_for(toks: &[Tok], names: &[&str]) -> Option<Vec<Package>> {
    let mut out = Vec::new();
    for one in split_twice(toks, '|') {
        let mut found = None;
        for term in split_twice(one, '&') {
            if let Some(of) = asked_by_term(term, names) {
                // Any of them has to hold; the one that says the most.
                let better = found.as_ref().is_none_or(|f: &Vec<Package>| {
                    f.iter().any(|p| p.name.is_none()) && of.iter().all(|p| p.name.is_some())
                });
                if better {
                    found = Some(of);
                }
            }
        }
        out.extend(found?);
    }
    Some(out)
}

/// `d.requested.group == "g"`, `it.requested.name in ["a", "b"]`,
/// `requested.group.startsWith("g")`.
fn asked_by_term(term: &[Tok], names: &[&str]) -> Option<Vec<Package>> {
    let lead = |lhs: &[Tok]| -> Option<bool> {
        let (field, on) = lhs.split_last()?;
        let of = on.iter().filter(|t| !t.is_p('.'));
        let all = of.map(|t| (t.kind == Kind::Ident).then_some(t.text.as_str()));
        let all: Option<Vec<&str>> = all.collect();
        let all = all?;
        let of = match &all[..] {
            [of @ .., "module"] if !of.is_empty() => of,
            of => of,
        };
        let known = match of {
            ["requested"] | [_, "requested"] => true,
            [name] => names.contains(name),
            _ => false,
        };
        match field.text.as_str() {
            "group" if known => Some(true),
            "name" if known => Some(false),
            _ => None,
        }
    };
    let one = |group: bool, text: &str| match group {
        true => Package {
            group: Some(text.to_string()),
            name: None,
        },
        false => Package {
            group: None,
            name: Some(text.to_string()),
        },
    };
    match term {
        [lhs @ .., a, b, text] if a.is_p('=') && b.is_p('=') && is_text(text) => {
            Some(vec![one(lead(lhs)?, &text.text)])
        }
        [lhs @ .., dot, call, open, text, close]
            if dot.is_p('.')
                && call.is_id("startsWith")
                && open.is_p('(')
                && close.is_p(')')
                && is_text(text) =>
        {
            (lead(lhs)?).then(|| vec![one(true, &format!("{}*", text.text))])
        }
        [.., close] if close.is_p(']') => {
            let at = term.iter().position(|t| t.is_id("in"))?;
            let group = lead(term.get(..at)?)?;
            let [open, inner @ .., _] = term.get(at + 1..)? else {
                return None;
            };
            let texts = split_commas(inner).into_iter().map(|e| match &e[..] {
                [text] if is_text(text) => Some(one(group, &text.text)),
                _ => None,
            });
            texts.collect::<Option<Vec<_>>>().filter(|_| open.is_p('['))
        }
        _ => None,
    }
}

/// The group and the name that a condition asks for, and whether it asks for
/// more. `None`: it may hold for any other.
///
/// The last value says whether the rest goes by the group and the name too.
type Predicate = (Option<String>, Option<String>, bool, bool);

/// What a condition on the group and the name is made of.
const BY_NAME: &[&str] = &[
    "it",
    "requested",
    "details",
    "module",
    "group",
    "name",
    "startsWith",
    "endsWith",
    "contains",
    "equals",
];

fn predicate(toks: &[Tok]) -> Option<Predicate> {
    // With a `||` anywhere no part has to hold.
    if toks.iter().any(|t| t.is_p('|') || t.is_p('?')) {
        return None;
    }
    let (mut group, mut name, mut partly, mut by_name) = (None, None, false, true);
    let mut terms: Vec<Vec<&Tok>> = vec![Vec::new()];
    let mut depth = 0usize;
    for t in toks {
        if t.is_p('(') || t.is_p('{') || t.is_p('[') {
            depth += 1;
        } else if t.is_p(')') || t.is_p('}') || t.is_p(']') {
            depth = depth.saturating_sub(1);
        }
        if t.is_p('&') && depth == 0 {
            terms.push(Vec::new());
        } else if let Some(last) = terms.last_mut() {
            last.push(t);
        }
    }
    for term in terms.iter().filter(|t| !t.is_empty()) {
        let part = match &term[..] {
            [lhs @ .., a, b, text] if a.is_p('=') && b.is_p('=') && is_text(text) => {
                let lhs: String = lhs.iter().map(|t| t.text.as_str()).collect();
                let of = lhs.strip_prefix("it.").unwrap_or(&lhs);
                let of = of.split_once("requested.").filter(|(before, _)| {
                    before.is_empty()
                        || before
                            .strip_suffix('.')
                            .is_some_and(|b| b.chars().all(|c| c.is_alphanumeric() || c == '_'))
                });
                of.and_then(|(_, field)| match field {
                    "group" | "module.group" => Some((true, text.text.clone())),
                    "name" | "module.name" => Some((false, text.text.clone())),
                    _ => None,
                })
            }
            _ => None,
        };
        match part {
            Some((true, text)) if group.as_ref().is_none_or(|g| *g == text) => group = Some(text),
            Some((false, text)) if name.as_ref().is_none_or(|n| *n == text) => name = Some(text),
            _ => {
                partly = true;
                // One that asks for the version holds for some requests of a
                // package and not for others.
                by_name &= term.iter().all(|t| {
                    t.kind != Kind::Ident || BY_NAME.contains(&t.text.as_str()) || t.text.len() == 1
                });
            }
        }
    }
    (group.is_some() || name.is_some()).then_some((group, name, partly, by_name))
}

/// `"g:a:" + v` as one template, `"g:a:${v}"`. `None`: no such sum.
pub(crate) fn concatenated(toks: &[Tok]) -> Option<Tok> {
    let first = toks.first().filter(|t| t.kind == Kind::Str)?;
    let mut text = String::new();
    let mut part: Vec<&Tok> = Vec::new();
    let mut depth = 0usize;
    let mut parts = 0;
    let mut flush = |part: &mut Vec<&Tok>| {
        parts += 1;
        match &part[..] {
            [] => return false,
            [one] if one.kind == Kind::Str && one.interp => text.push_str(&one.text),
            [one] if one.kind == Kind::Str => {
                let plain = one
                    .text
                    .replace('$', &super::gradle::ESCAPED_DOLLAR.to_string());
                text.push_str(&plain);
            }
            chain => {
                let names = chain.iter().all(|t| t.kind == Kind::Ident || t.is_p('.'));
                let expr: String = chain.iter().map(|t| t.text.as_str()).collect();
                // Any other expression is one that no name stands for.
                text.push_str(&if names {
                    format!("${{{expr}}}")
                } else {
                    "${?}".to_string()
                });
            }
        }
        part.clear();
        true
    };
    for t in toks {
        if t.is_p('(') || t.is_p('[') || t.is_p('{') {
            depth += 1;
        } else if t.is_p(')') || t.is_p(']') || t.is_p('}') {
            depth = depth.saturating_sub(1);
        }
        if t.is_p('+') && depth == 0 {
            if !flush(&mut part) {
                return None;
            }
        } else {
            part.push(t);
        }
    }
    let whole = flush(&mut part) && parts > 1;
    whole.then_some(Tok {
        kind: Kind::Str,
        text,
        line: first.line,
        interp: true,
    })
}
