//! The group and the version that the scripts of a build give a project.
//!
//! Every statement that gives a project one of the two is kept ([`Sets`]), with
//! the projects that it is for and what it is behind. For a project they are put
//! in the order in which Gradle runs them, and the last one that runs counts:
//! the script of a project runs after those of the projects above it and of
//! those before it by path, a script that is applied runs in its place, and
//! `afterEvaluate` runs when the script of its project is done.
//!
//! What is not certain is never the value for certain: a statement behind a
//! condition that is not read, one for projects that are not known, two whose
//! order is open. The same goes for a value that is used on the way
//! (`"${project.version}-x"`), which is the one that the project has there.

use std::cmp::Ordering;
use std::collections::HashSet;
use std::rc::Rc;

use super::cond::{Asked, Cond};
use super::places::is_control;
use super::runs::is_same;
use super::{
    Block, Gradle, Kind, Layout, Names, On, Placed, Project, RUN_AS, Scanner, Site, Spread,
    Targets, Tok, Val, logical_end,
};
use crate::work::step;

/// Most statements that are kept of one script. Behind them nothing is certain.
const MAX_SETS: usize = 256;

/// Most of them that are put in their order for one project.
const MAX_EVENTS: usize = 64;

/// How deep the value of one can be made with that of another.
const MAX_DEEP: usize = 6;

/// Most statements that are looked at for values, for all projects together.
pub(super) const MAX_READS: usize = 2_000_000;

/// The group or the version.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(in crate::jvm) enum Part {
    Group,
    Version,
}

impl Part {
    pub(super) fn of(name: &str) -> Option<Part> {
        match name {
            "group" => Some(Part::Group),
            "version" => Some(Part::Version),
            _ => None,
        }
    }

    pub(super) fn word(self) -> &'static str {
        match self {
            Part::Group => "group",
            Part::Version => "version",
        }
    }
}

/// When a statement runs.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(super) enum When {
    /// In its place in the script.
    #[default]
    Now,
    /// When the script of the project that it is for is done.
    Its,
    /// When the script that it is in is done.
    Script,
    /// When all scripts are.
    End,
    /// It is not known.
    Open,
}

/// A statement that gives projects a group or a version.
#[derive(Debug, Clone)]
pub(super) struct Sets {
    at: usize,
    part: Part,
    /// `None`: it is not read.
    value: Option<Val>,
    /// The projects that it is for; none: that of the script.
    to: Vec<Spread>,
    for_unknown: bool,
    names: Names,
    /// What it is behind, by the place in [`super::Facts::conds`].
    conds: Vec<usize>,
    when: When,
}

impl Sets {
    /// Whether it is for others than the project of the script.
    pub(super) fn is_away(&self) -> bool {
        !self.to.is_empty() || self.for_unknown
    }
}

/// Blocks that run what is in them as what is around them.
const SAME: &[&str] = &[
    "afterEvaluate",
    "also",
    "buildscript",
    "each",
    "eachWithIndex",
    "forEach",
    "forEachIndexed",
    "let",
    "onEach",
    "projectsEvaluated",
    "repeat",
    "times",
    "whenReady",
    "withId",
    "withPlugin",
];

/// Blocks that run at some time while the scripts do.
const LATER: &[&str] = &[
    "beforeProject",
    "afterProject",
    "beforeEvaluate",
    "withId",
    "withPlugin",
    "withType",
];

impl Scanner<'_> {
    /// Whether `configure(x) { ... }` is for a task or the like: by the name of `x`, or
    /// since the script makes one of that name.
    fn is_task(&self, head: &[Tok]) -> bool {
        const TASKS: &[&str] = &["jar", "javadoc", "test", "wrapper"];
        let [t] = head else { return false };
        let w = t.text.as_str();
        let ends = ["Jar", "Javadoc", "Main", "Test"];
        t.kind == Kind::Ident
            && (TASKS.contains(&w)
                || ends.iter().any(|e| w.ends_with(e))
                || w.starts_with("compile")
                || self.toks.windows(2).any(|p| {
                    step(1);
                    p[0].is_id("task") && p[1].is_id(w)
                })
                // `tasks.register('x') {`, and then `configure(x) {`.
                || self.toks.windows(3).any(|p| {
                    let makes = p[0].is_id("register") || p[0].is_id("create");
                    makes && p[1].is_p('(') && p[2].kind == Kind::Str && p[2].text == w
                }))
    }

    /// Whether the variable `name` holds a task, by what the script does with it.
    fn holds_a_task(&self, name: &str) -> bool {
        const OF_TASK: &[&str] = &[
            "args",
            "classpath",
            "dependsOn",
            "doFirst",
            "doLast",
            "enabled",
            "finalizedBy",
            "inputs",
            "mainClass",
            "mustRunAfter",
            "onlyIf",
            "outputs",
        ];
        self.toks.windows(3).any(|p| {
            step(1);
            p[0].is_id(name) && p[1].is_p('.') && OF_TASK.iter().any(|w| p[2].is_id(w))
        })
    }

    /// Whether the block `b` waits for a plugin of a project.
    fn waits_for_plugin(&self, b: &Block) -> bool {
        let Some(word) = self.callee(b.at) else {
            return false;
        };
        let near = word.saturating_sub(super::MAX_TYPE)..=word;
        let mut near = near.filter(|&k| self.tok(k).is_some_and(|t| t.is_id("withType")));
        near.any(|k| {
            k > 1
                && self.toks[k - 1].is_p('.')
                && ["pluginManager", "plugins"]
                    .iter()
                    .any(|w| self.toks[k - 2].is_id(w))
        })
    }

    /// The projects whose group a `group` alone in `blocks` is; `None` when it is
    /// that of a task or of something else.
    fn whose_name(&self, blocks: &[Block]) -> Option<Targets> {
        for (k, b) in blocks.iter().enumerate().rev() {
            step(1);
            let name = b.name.as_str();
            let inner = blocks.get(..=k)?;
            match self.known.function_at(b.at) {
                Some(false) => return None,
                Some(true) if b.of.is_some() => return Some(Targets::Unknown),
                Some(true) => continue,
                None => {}
            }
            if RUN_AS.contains(&name) {
                match (&b.on, &b.of) {
                    (Some(on), _) => return Some(on.clone()),
                    (None, Some(On::Others)) => return None,
                    (None, Some(on)) => return Some(Targets::of(on.clone())),
                    (None, None) => continue,
                }
            }
            if name == "configure" {
                if b.head.is_empty() || !b.is_cross() || self.is_task(&b.head) {
                    return None;
                }
                if matches!(b.head.as_slice(), [p] if p.is_id("project")) {
                    continue;
                }
            }
            if b.listed.is_some() || self.run_for(b).is_some() {
                return Some(self.targets(inner));
            }
            let branch = name == "<anon>" && k > 0 && blocks[k - 1].name == "when";
            let same = is_control(name) || SAME.contains(&name) || branch;
            if !(same || self.waits_for_plugin(b)) {
                return None;
            }
        }
        Some(Targets::Own)
    }

    /// When a statement in `blocks` for the projects `to` runs.
    pub(super) fn when(&self, blocks: &[Block], to: &Targets) -> When {
        let mut out = When::Now;
        for (k, b) in blocks.iter().enumerate().rev() {
            step(1);
            let name = b.name.as_str();
            let around = blocks.get(..k).unwrap_or(&[]);
            let now = match name {
                "projectsEvaluated" | "whenReady" => When::End,
                "afterEvaluate" => {
                    let word = self.callee(b.at);
                    let of = word.and_then(|w| self.receiver(w, around));
                    let of = of.unwrap_or_else(|| self.targets(around));
                    match of {
                        Targets::Unknown => When::Open,
                        of if of == *to => When::Its,
                        Targets::Own => When::Script,
                        _ => When::Open,
                    }
                }
                w if LATER.contains(&w) => When::Open,
                _ if self.waits_for_plugin(b) => When::Open,
                _ => continue,
            };
            // One in another one comes after all that are known by then.
            out = match out {
                When::Now => now,
                _ => When::Open,
            };
        }
        out
    }

    /// Keep what the word at `i` gives projects for a group or a version, when it
    /// does so: `group = x`, `version 'x'`, `project(":x").setGroup(x)`. Whether it
    /// does.
    pub(super) fn sets(&mut self, i: usize, blocks: &[Block]) -> bool {
        let v = super::rule::View {
            toks: self.toks,
            m: self.m,
            kotlin: self.kotlin,
        };
        let Some(t) = self.toks.get(i) else {
            return false;
        };
        // `(the part, the first token of the value in the brackets)`.
        let (part, call) = match t.text.as_str() {
            "group" => (Part::Group, None),
            "version" => (Part::Version, None),
            "setGroup" => (Part::Group, Some(i + 2)),
            "setVersion" => (Part::Version, Some(i + 2)),
            "setProperty" if v.p(i + 1, '(') && v.p(i + 3, ',') => {
                match self.toks.get(i + 2).and_then(|s| Part::of(&s.text)) {
                    Some(part) => (part, Some(i + 4)),
                    None => return false,
                }
            }
            _ => return false,
        };
        let rest = |from: usize| {
            self.toks
                .get(from..logical_end(self.toks, self.m, from, true))
        };
        let value = match call {
            Some(from) if v.p(i + 1, '(') => {
                v.pair(i + 1).and_then(|close| self.toks.get(from..close))
            }
            Some(_) => return false,
            None if v.p(i + 1, '=') && !v.p(i + 2, '=') => rest(i + 2),
            None if v.p(i + 2, '=') && (v.p(i + 1, '+') || v.p(i + 1, '-')) => None,
            None if !self.kotlin && !v.p(i + 1, '(') && v.called(i) => rest(i + 1),
            None => return false,
        };
        let first = v.chain_start(i);
        let starts = v.begins(first) || first > 0 && v.after_head(first - 1);
        if !starts {
            let last = first.checked_sub(1).and_then(|k| self.toks.get(k));
            // `f(group = "x")`, `def version = '1'`.
            let other =
                |t: &Tok| t.kind != Kind::Punct || ['(', ',', '['].iter().any(|&c| t.is_p(c));
            if last.is_some_and(other) {
                return false;
            }
        }
        if blocks
            .iter()
            .any(|b| b.name == "doLast" || b.name == "doFirst")
        {
            return false;
        }
        let of = match first == i {
            true if self.f.locals.contains(part.word()) => None,
            true => self.whose_name(blocks),
            false => self.called_on(i, blocks, part),
        };
        let Some(to) = of else { return false };
        let mut conds = self.conds(i);
        let runs = |b: &Block| {
            super::runs::runs_here(b)
                || b.name == "whenReady"
                || b.of.is_some()
                || self.known.function_at(b.at).is_some()
        };
        if !starts || !blocks.iter().all(runs) {
            self.f.conds.push(Cond::Open);
            conds.push(self.f.conds.len() - 1);
        }
        let found = Sets {
            at: i,
            part,
            value: value.filter(|v| !v.is_empty()).map(super::value_of),
            for_unknown: matches!(to, Targets::Unknown),
            names: match first == i {
                true => self.names(blocks, &to),
                false => self.names_around(blocks, &to),
            },
            when: self.when(blocks, &to),
            to: match to {
                Targets::These(all) => all,
                _ => Vec::new(),
            },
            conds,
        };
        match self.f.sets.len() {
            0..MAX_SETS => self.f.sets.push(found),
            _ => self.f.sets_over = true,
        }
        true
    }

    /// Whose names the ones in the value of `x.group = value` are: those of the code
    /// around, whatever `x` is. `to`: the projects that `x` stands for.
    fn names_around(&self, blocks: &[Block], to: &Targets) -> Names {
        match self.targets(blocks) {
            around if around == *to => self.names(blocks, to),
            Targets::Own => Names::Script,
            Targets::These(all) => match all.as_slice() {
                [one] => Names::Of(one.only().map(str::to_string)),
                _ => Names::Of(None),
            },
            Targets::Unknown => Names::Of(None),
        }
    }

    /// Forget the last statement when it gives a project back what that had, and all
    /// that gave it another one meanwhile: `def old = project.group`, `project.group =
    /// 'x'`, `project.group = old`.
    pub(super) fn restored(&mut self, i: usize) {
        let Some(last) = self.f.sets.last().filter(|s| s.at == i) else {
            return;
        };
        let Some(Val::Ref(name)) = &last.value else {
            return;
        };
        let word = last.part.word();
        let own = |v: &Val| match v {
            Val::Ref(r) => r.strip_prefix("project.").unwrap_or(r) == word,
            Val::Computed(r) => r == &format!("project.{word}.toString()"),
            Val::Lit { .. } => false,
        };
        if !self.f.vars.get(name).is_some_and(own) {
            return;
        }
        let made = (0..i).rev().find(|&k| {
            step(1);
            let is = |k: usize, c: char| self.tok(k).is_some_and(|t| t.is_p(c));
            self.toks[k].is_id(name) && is(k + 1, '=') && !is(k + 2, '=')
        });
        let Some(made) = made else { return };
        let (part, to) = (last.part, last.to.clone());
        self.f
            .sets
            .retain(|s| s.at < made || s.part != part || s.to != to);
    }

    /// Keep when the block at `i`, the last one of `blocks`, runs.
    pub(super) fn late_block(&mut self, i: usize, blocks: &[Block]) {
        let to = self.targets(blocks);
        let last = blocks.last().map_or(&[][..], std::slice::from_ref);
        // Only what this one says; the one around has its own.
        if last.is_empty() || self.when(last, &to) == When::Now {
            return;
        }
        let when = match (self.when(blocks, &to), to) {
            (When::Its, Targets::Own) => When::Script,
            (when, _) => when,
        };
        let end = self.m.get(i).copied().unwrap_or(super::NO_MATCH);
        self.f.lates.push((i, end, when));
    }

    /// The projects that the word at `i` is called on: `project(":x").group`.
    /// `None` when that is something else, as a task.
    fn called_on(&self, i: usize, blocks: &[Block], part: Part) -> Option<Targets> {
        let mut dot = i.checked_sub(1)?;
        // `subprojects*.group`.
        if dot > 0 && self.toks[dot - 1].is_p('*') {
            dot -= 1;
        }
        let (from, end) = self.before(dot)?;
        let of = self.toks.get(from..end)?;
        if let [t] = of
            && t.kind == Kind::Ident
        {
            if self.holds_a_task(&t.text) && !t.is_id("project") {
                return None;
            }
            match self.bound_to(&t.text, blocks) {
                Some(of) => return of,
                None if t.is_id("this") && !self.kotlin => return Some(Targets::Own),
                None if t.is_id("this") => return self.whose_name(blocks),
                None if t.is_id("project") => return Some(self.targets(blocks)),
                None => {}
            }
        }
        if let Some(to) = self.projects_of(of, blocks) {
            return Some(to);
        }
        // A variable whose value can be a project.
        let held = match of {
            [t] if self.f.locals.contains(&t.text) => self.f.vars.get(&t.text),
            _ => None,
        };
        let can = held.is_some_and(|v| match v {
            Val::Computed(v) => v.to_lowercase().contains("project"),
            _ => false,
        });
        (can && part == Part::Group).then_some(Targets::Unknown)
    }
}

/// One of the statements for a project, by its places.
#[derive(Debug, Clone)]
struct Event {
    /// The run of [`super::runs::Runs`] that has it.
    run: usize,
    n: usize,
    /// It runs for certain, and for this project.
    sure: bool,
    /// It is for this project, whether it runs or not.
    its: bool,
}

/// The statements of one part for one project.
#[derive(Debug, Default)]
pub(super) struct Events {
    all: Vec<Event>,
    /// There can be more of them.
    over: bool,
}

/// A place in the time of a build.
#[derive(Clone, Copy)]
struct Mark<'g> {
    /// The project after whose script, or in whose script, it is.
    turn: &'g Project,
    /// The project whose script it is in, itself or by one that this applies.
    by: &'g Project,
    /// The one that the script is run for.
    from: &'g Project,
    /// The convention script that is run there, with all that it applies.
    top: Option<usize>,
    when: When,
    /// The number of the run, among those of the project `of`.
    run: Option<usize>,
    of: &'g Project,
    script: usize,
    at: usize,
}

/// What a project has for a group or a version.
#[derive(Debug, Clone, Default)]
pub(super) struct Has {
    /// A guess, unless `sure`.
    pub(super) value: Option<String>,
    pub(super) sure: bool,
    /// It is certain but for the code of the build, which can give it another.
    pub(super) code: bool,
    /// All that is read of it says this value, and what can give it another one is
    /// for other projects, as far as the folders tell.
    pub(super) likely: bool,
    /// Something gives it one.
    pub(super) given: bool,
    /// The variable that alone makes it uncertain.
    pub(super) by: Option<String>,
}

impl Gradle<'_> {
    /// The statements that can give `p` its `part`.
    fn events(&self, p: &Project, part: Part) -> Rc<Events> {
        let key = (p.root.clone(), p.path.clone(), p.script, part);
        if let Some(had) = self.events.borrow().get(&key) {
            return Rc::clone(had);
        }
        let runs = self.runs_for(p);
        let mut out = Events {
            over: runs.over,
            ..Events::default()
        };
        for (run, r) in runs.all.iter().enumerate() {
            step(1);
            let (Some(f), Some(from)) = (
                self.scripts.get(r.script).map(|s| &s.facts),
                self.run_of(p, r),
            ) else {
                continue;
            };
            out.over |= f.sets_over;
            for (n, d) in f.sets.iter().enumerate() {
                step(1);
                if d.part != part || !r.has(d.at) {
                    continue;
                }
                let mut sure = !d.for_unknown;
                if !d.to.is_empty() {
                    let hits = |sp: &&Spread| self.excluded(from, p, sp).is_none();
                    let mut hit = d.to.iter().filter(hits).peekable();
                    if hit.peek().is_none() {
                        continue;
                    }
                    sure &= hit.any(|sp| !self.may_exclude(from, p, sp));
                } else if !r.is_own() && !d.for_unknown {
                    continue;
                }
                let its = sure;
                sure &= r.sure;
                let of = Asked {
                    row: Some(p),
                    runs: from,
                };
                match self.holds(r.script, &d.conds, &d.to, of) {
                    Some(false) => continue,
                    Some(true) => {}
                    None => sure = false,
                }
                match out.all.len() {
                    0..MAX_EVENTS => out.all.push(Event { run, n, sure, its }),
                    _ => out.over = true,
                }
            }
        }
        let out = Rc::new(out);
        self.events.borrow_mut().insert(key, Rc::clone(&out));
        out
    }

    /// Whether the script of `a` runs before that of `b`; `None` when it is not
    /// known.
    fn turn_of(&self, a: &Project, b: &Project) -> Option<Ordering> {
        if is_same(a, b) || a.path == b.path && a.root == b.root {
            return Some(Ordering::Equal);
        }
        if a.root != b.root {
            return None;
        }
        // The root comes first, whatever the place of the other one is.
        let top = |p: &Project| p.path == ":" && p.placed == Placed::Known;
        let placed = |p: &Project| p.placed == Placed::Known;
        let below = |p: &Project| p.path != ":" && p.placed != Placed::Lost;
        if !(placed(a) && placed(b) || top(a) && below(b) || below(a) && top(b)) {
            return None;
        }
        if self.turning.contains(&a.root) {
            // One above another one is configured first, whatever asks for that.
            let above = if super::is_in(&b.path, &a.path, false) {
                a
            } else if super::is_in(&a.path, &b.path, false) {
                b
            } else {
                return None;
            };
            let jumps = above.path != ":" && self.jumps(&a.root);
            if jumps || self.turns_before(above, usize::MAX) {
                return None;
            }
        }
        let deep = |p: &Project| match p.path.as_str() {
            ":" => 0,
            path => path.matches(':').count(),
        };
        Some((deep(a), &a.path).cmp(&(deep(b), &b.path)))
    }

    /// Where the convention script `c` is applied to `q` first: the run of
    /// [`super::runs::Runs`], and the token. `None`: that is not known.
    fn applied_at(&self, q: &Project, c: usize) -> Option<(usize, usize)> {
        let key = (q.root.clone(), q.path.clone(), q.script, c);
        if let Some(had) = self.applied_at.borrow().get(&key) {
            return *had;
        }
        // One that waits for itself has no place.
        self.applied_at.borrow_mut().insert(key.clone(), None);
        let runs = self.runs_for(q);
        let mut all: Vec<(Mark<'_>, bool, (usize, usize))> = Vec::new();
        for (n, r) in runs.all.iter().enumerate() {
            step(1);
            let f = self.scripts.get(r.script).map(|s| &s.facts);
            let (Some(f), Some(from)) = (f, self.run_of(q, r)) else {
                continue;
            };
            for (u, _) in self.uses_of(from, r, f).filter(|x| x.1 == c) {
                let Some(sure) = self.is_applied((from, r.script), u, q) else {
                    continue;
                };
                let Some(mark) = self.mark_in(q, n, self.when_at(r.script, u.at), u.at) else {
                    continue;
                };
                if all.len() == MAX_EVENTS {
                    return None;
                }
                all.push((mark, sure && r.sure, (n, u.at)));
            }
        }
        let first = |x: &(Mark<'_>, bool, (usize, usize))| {
            let before = |y: &(Mark<'_>, bool, (usize, usize))| {
                x.2 == y.2 || self.in_order(&x.0, &y.0) == Some(Ordering::Less)
            };
            all.iter().all(before)
        };
        let place = match all.as_slice() {
            [one] => Some(one.2),
            // It is applied once: a later one does nothing.
            all => all.iter().find(|x| x.1 && first(x)).map(|x| x.2),
        };
        self.applied_at.borrow_mut().insert(key, place);
        place
    }

    /// When the token `at` of the script runs.
    pub(super) fn when_at(&self, script: usize, at: usize) -> When {
        self.scripts.get(script).map_or(When::Open, |s| {
            let mut all = s.facts.lates.iter().rev();
            let found = all.find(|(from, to, _)| {
                step(1);
                *from <= at && at < *to
            });
            found.map_or(When::Now, |x| x.2)
        })
    }

    /// The place in time of the token `at` in the run number `run` of `p`.
    fn mark_in<'g>(
        &'g self,
        p: &'g Project,
        run: usize,
        when: When,
        at: usize,
    ) -> Option<Mark<'g>> {
        let r = *self.runs_for(p).all.get(run)?;
        let by = self.turn_in(p, &r)?;
        let from = self.run_of(p, &r)?;
        Some(Mark {
            turn: match when {
                When::Its => p,
                When::Script => from,
                _ => by,
            },
            by,
            from,
            top: r.top,
            when,
            run: Some(run),
            of: p,
            script: r.script,
            at,
        })
    }

    /// The place `m` in a convention script as one in the script that applies it.
    fn outside<'g>(&'g self, m: &Mark<'g>) -> Option<Mark<'g>> {
        let (run, at) = self.applied_at(m.from, m.top?)?;
        let script = self.runs_for(m.from).all.get(run)?.script;
        let mut out = self.mark_in(m.from, run, self.when_at(script, at), at)?;
        match (m.when, out.when) {
            (When::Now, _) => {}
            (_, When::Now) => (out.when, out.turn) = (m.when, m.turn),
            _ => out.when = When::Open,
        }
        Some(out)
    }

    /// The place, and those of the scripts around it from the inside out.
    fn around<'g>(&'g self, m: &Mark<'g>) -> Vec<Mark<'g>> {
        let mut all = vec![*m];
        while let Some(next) = all.last().and_then(|m| self.outside(m)) {
            step(1);
            all.push(next);
            if all.len() > MAX_DEEP {
                break;
            }
        }
        all
    }

    /// Which of two places comes first; `None` when it is not known.
    fn in_order(&self, a: &Mark<'_>, b: &Mark<'_>) -> Option<Ordering> {
        // What is in convention scripts comes where these are applied.
        let same = |a: &Mark<'_>, b: &Mark<'_>| {
            a.top == b.top && (a.top.is_none() || is_same(a.from, b.from))
        };
        if same(a, b) {
            return self.in_one(a, b);
        }
        let (a, b) = (self.around(a), self.around(b));
        let mut pairs = a.iter().flat_map(|x| b.iter().map(move |y| (x, y)));
        let (x, y) = pairs.find(|(x, y)| same(x, y))?;
        self.in_one(x, y)
    }

    /// The same for two that are in the same convention script, or in none.
    fn in_one(&self, a: &Mark<'_>, b: &Mark<'_>) -> Option<Ordering> {
        step(1);
        if a.when == When::Open || b.when == When::Open {
            return None;
        }
        let end = |m: &Mark<'_>| m.when == When::End;
        match (end(a), end(b)) {
            (false, false) => {}
            (true, true) => {}
            (x, _) => return Some(if x { Ordering::Greater } else { Ordering::Less }),
        }
        if !end(a) {
            match self.turn_of(a.turn, b.turn) {
                Some(Ordering::Equal) => {}
                other => return other,
            }
            let late = |m: &Mark<'_>| m.when != When::Now;
            if late(a) != late(b) {
                return Some(late(a).cmp(&late(b)));
            }
        }
        match self.turn_of(a.by, b.by) {
            Some(Ordering::Equal) => {}
            other => return other,
        }
        match (self.run_in(a, b.of), b.run) {
            (Some(x), Some(y)) if x != y => Some(x.cmp(&y)),
            (Some(_), Some(_)) => Some(a.at.cmp(&b.at)),
            _ => {
                let (x, y) = (a.run?, self.run_in(b, a.of)?);
                Some((x, a.at).cmp(&(y, b.at)))
            }
        }
    }

    /// The number of the run that the place `m` is in among those of `of`.
    fn run_in(&self, m: &Mark<'_>, of: &Project) -> Option<usize> {
        if is_same(m.of, of) {
            return m.run;
        }
        let runs = self.runs_for(of);
        // A place of another project is one that applies a plugin, which the first run of
        // a script does.
        runs.all.iter().position(|r| {
            step(1);
            let same = self.run_of(of, r).is_some_and(|q| is_same(q, m.from));
            same && r.script == m.script && r.top == m.top && r.has(m.at)
        })
    }

    /// The place in time of the token `at` of the script that `site` is in, for
    /// `p`; `runs`: the project that the script is run for.
    fn mark_of<'g>(
        &'g self,
        p: &'g Project,
        runs: &'g Project,
        script: usize,
        at: usize,
    ) -> Mark<'g> {
        let when = self.when_at(script, at);
        let all = self.runs_for(p);
        let mut found = all.all.iter().enumerate().filter(|(_, r)| {
            step(1);
            let same = self.run_of(p, r).is_some_and(|q| is_same(q, runs));
            same && r.script == script && r.has(at)
        });
        let first = found.next();
        // A script that is run twice is in two places.
        let again = found.next().is_some();
        let own = script == runs.script;
        let by = first.and_then(|(_, r)| self.turn_in(p, r)).unwrap_or(runs);
        Mark {
            turn: match when {
                When::Its => p,
                When::Script => runs,
                _ => by,
            },
            by,
            from: runs,
            top: first.map_or((!own).then_some(script), |(_, r)| r.top),
            when: if again { When::Open } else { when },
            run: first.map(|(n, _)| n),
            of: p,
            script,
            at,
        }
    }

    /// The group or the version that `p` has at the end, or where the token
    /// `at.2` of the script `at.1` runs, which is run for the project `at.0`.
    pub(super) fn has_there(
        &self,
        p: &Project,
        part: Part,
        until: Option<(&Project, usize, usize)>,
    ) -> Has {
        let deep = self.deep.get();
        let events = self.events(p, part);
        let n = events.all.len();
        let left = self.reads.get();
        if deep >= MAX_DEEP || left < 1 + n {
            return Has {
                given: true,
                ..Has::default()
            };
        }
        self.reads.set(left - 1 - n);
        self.deep.set(deep + 1);
        let out = self.has_in(p, part, &events, until);
        self.deep.set(deep);
        out
    }

    fn has_in(
        &self,
        p: &Project,
        part: Part,
        events: &Events,
        until: Option<(&Project, usize, usize)>,
    ) -> Has {
        let runs = self.runs_for(p);
        let mark = |e: &Event| -> Option<(Mark<'_>, &Sets)> {
            let r = runs.all.get(e.run)?;
            let d = self.scripts.get(r.script)?.facts.sets.get(e.n)?;
            Some((self.mark_in(p, e.run, d.when, d.at)?, d))
        };
        let for_other = {
            let from = self.from.borrow();
            from.gives.as_ref().is_some_and(|path| *path != p.path)
        };
        // `allprojects { ... }` begins with the root project.
        let first = |d: &Sets| {
            let all = |sp: &Spread| sp.with_self && sp.excl.is_empty() && !sp.open;
            p.path == ":" && matches!(d.to.as_slice(), [sp] if all(sp))
        };
        let reader = until.map(|(runs, s, at)| self.mark_of(p, runs, s, at));
        let mut all: Vec<(Mark<'_>, &Sets, bool, bool)> = Vec::new();
        for e in &events.all {
            let Some((m, d)) = mark(e) else { continue };
            let sure = match &reader {
                None => e.sure,
                Some(r) => match self.in_order(&m, r) {
                    Some(Ordering::Less) => e.sure,
                    // What it gives another project, before this one or after it.
                    Some(Ordering::Equal) if for_other => e.sure && first(d),
                    Some(_) => continue,
                    None => false,
                },
            };
            all.push((m, d, sure, e.its));
        }
        // What one that runs for certain comes after says nothing more.
        let counts = |m: &Mark<'_>| {
            let mut later = all.iter().filter(|x| x.2);
            !later.any(|x| self.in_order(m, &x.0) == Some(Ordering::Less))
        };
        let last: Vec<&(Mark<'_>, &Sets, bool, bool)> =
            all.iter().filter(|x| counts(&x.0)).collect();
        let settled = last.iter().any(|x| x.2);
        let mut out = Has {
            sure: !events.over && !self.is_no_project(p),
            given: !all.is_empty() || events.over,
            ..Has::default()
        };
        let mut values: Vec<Option<String>> = Vec::new();
        // Those that are for another project, perhaps, are no guess.
        let mut guesses: Vec<Option<String>> = Vec::new();
        if !settled {
            let (first, given) = self.first_value(p, part);
            out.given |= given;
            values.push(first.clone());
            guesses.push(first);
        }
        for (m, d, _, its) in &last {
            let (value, doubt) = self.value_of(p, m, d);
            if doubt.is_some() {
                out.by = doubt;
            }
            values.push(value.clone());
            guesses.push(value.filter(|_| *its));
        }
        // Of those the last one, for a guess.
        let same = values.windows(2).all(|w| w[0] == w[1]);
        let known = values.iter().all(Option::is_some);
        if !(out.sure && same && known) {
            out.by = None;
        }
        out.sure &= same && known;
        let near = last.iter().zip(values.iter().skip(usize::from(!settled)));
        let near = near.filter(|((m, _, _, its), _)| {
            *its || super::under(&p.dir, &m.from.dir) && m.from.path != ":"
        });
        let near: Vec<&Option<String>> = near.map(|x| x.1).collect();
        out.likely =
            near.first().is_some_and(|v| v.is_some()) && near.windows(2).all(|w| w[0] == w[1]);
        let one = near.first().filter(|_| out.likely).map(|v| (*v).clone());
        let sure_one = last.iter().rposition(|x| x.2);
        let sure_one = sure_one.and_then(|k| values.get(k)?.clone());
        out.value = match same {
            _ if one.is_some() => one.flatten(),
            true => values.pop().flatten(),
            false => sure_one.or_else(|| guesses.into_iter().flatten().next_back()),
        };
        out.sure &= out.by.is_none();
        out.code = out.sure && self.set_elsewhere(p, part);
        out.sure &= !out.code;
        // One that was given before, for a guess.
        if out.value.is_none() && settled && part == Part::Group {
            let mut before = all.iter().rev().filter(|x| x.3);
            out.value = before.find_map(|(m, d, ..)| self.value_of(p, m, d).0);
            if out.value.is_none() {
                out.value = Some(self.first_value(p, part))
                    .filter(|x| x.1)
                    .and_then(|x| x.0);
            }
            out.likely |= out.value.is_some();
        }
        out
    }

    /// Whether the script of `p` is in a folder that no project of its build has, as
    /// far as the settings say: it can be one that others apply.
    fn is_no_project(&self, p: &Project) -> bool {
        let named = |l: &Layout| l.has(&p.path) || l.has_below(&p.path);
        p.path != ":"
            && p.script != super::given::NO_SCRIPT
            && (self.layout(&p.root)).is_some_and(|l| l.names_all() && !named(l))
    }

    /// Whether code that is no script of a project can give `p` one: a settings
    /// script, or a plugin class of the build when `p` has a plugin that can be it.
    fn set_elsewhere(&self, p: &Project, part: Part) -> bool {
        let builds = [None, Some(p.root.clone())];
        let any = |all: &HashSet<(Option<String>, Part)>| {
            builds.iter().any(|b| all.contains(&(b.clone(), part)))
        };
        any(&self.settings_set) || any(&self.code_sets) && self.has_own_plugin(p)
    }

    /// What `p` has before any script runs, and whether a file gives it. `None`: it
    /// is not known, or a version that nothing gives.
    fn first_value(&self, p: &Project, part: Part) -> (Option<String>, bool) {
        let own = [p.dir.as_str(), p.root.as_str()];
        let of = |d: &str| self.props.get(d)?.get(part.word()).cloned();
        let shared = match part {
            Part::Group => "GROUP",
            Part::Version => "VERSION_NAME",
        };
        let given = own.into_iter().find_map(of);
        let given = given.or_else(|| self.prop(p, &[shared], false));
        match (given.filter(|v| !v.is_empty()), part) {
            (Some(v), _) => (Some(v), true),
            (None, Part::Version) => (None, false),
            (None, Part::Group) if p.path == ":" => (Some(String::new()), false),
            (None, Part::Group) => (self.default_group(p), false),
        }
    }

    /// The value that `d` gives `p`, and the variable of it that can have
    /// another one.
    fn value_of(&self, p: &Project, m: &Mark<'_>, d: &Sets) -> (Option<String>, Option<String>) {
        let Some(v) = &d.value else {
            return (None, None);
        };
        let one = matches!(d.to.as_slice(), [sp] if sp.only().is_some());
        let of = match &d.names {
            Names::Its => Some(p),
            Names::Of(Some(_)) if one => Some(p),
            // Of one of several projects only a plain text is known.
            Names::Of(None) if d.for_unknown || v.is_plain() => Some(p),
            Names::Of(None) => None,
            Names::Script => Some(m.from),
            Names::Of(path) => self.named(m.from, path.as_deref()),
        };
        let Some(of) = of else { return (None, None) };
        let site = Site {
            script: Some(m.script),
            bound: match v {
                Val::Lit { text, .. } | Val::Ref(text) | Val::Computed(text) => self
                    .scripts
                    .get(m.script)
                    .map_or_else(Vec::new, |s| s.facts.values.bound_in(text, d.at)),
            },
            at: Some(d.at),
            runs: self.places.of_script.get(&m.from.script).copied(),
            lazy: false,
            gives: Some(p.path.clone()),
        };
        let before = self.from.replace(site);
        let budget = (self.budget.get(), self.cap_hit.get());
        let (value, doubt) = self.with_doubt(|| self.read(of, v));
        self.budget.set(budget.0.min(self.budget.get()));
        self.cap_hit.set(budget.1);
        self.from.replace(before);
        (value, doubt)
    }

    /// The text of `v` in the place that is read, with the names of the project
    /// `of` in it.
    pub(super) fn read(&self, of: &Project, v: &Val) -> Option<String> {
        let name = of.named.then_some(of.name.as_str());
        let whose = |text: &str| match text.trim_end_matches("()") {
            "name" | "project.name" | "project.getName" => Some(name.map(str::to_string)),
            "rootProject.name" | "project.rootProject.name" => {
                let root = self.root_project(&of.root).filter(|r| r.named);
                Some(root.map(|r| r.name.clone()))
            }
            _ => None,
        };
        match v {
            Val::Ref(r) | Val::Computed(r) if whose(r).is_some() => whose(r).flatten(),
            Val::Computed(text) => {
                self.budget.set(super::EXPANSION_BUDGET);
                self.cap_hit.set(false);
                let value = self.resolve_expr(self.here(of), text, 0);
                value.filter(|_| !self.cap_hit.get())
            }
            v => {
                let v = self.with_names(Some(of), v, name)?;
                self.resolve_val(of, &v).ok()
            }
        }
    }

    /// What the scripts give `p` for `part`, as it is written.
    pub(super) fn set_values(&self, p: &Project, part: Part) -> Vec<&Val> {
        let runs = self.runs_for(p);
        let all = self.events(p, part);
        let all = all.all.iter().filter_map(|e| {
            let s = runs.all.get(e.run)?.script;
            self.scripts.get(s)?.facts.sets.get(e.n)?.value.as_ref()
        });
        all.collect()
    }

    /// Whether `p` has a plugin that can be one of the code of the build.
    fn has_own_plugin(&self, p: &Project) -> bool {
        self.scripts_for(p).into_iter().any(|(from, s, _)| {
            let Some(f) = self.scripts.get(s).map(|s| &s.facts) else {
                return false;
            };
            f.uses.iter().any(|u| {
                step(1);
                let for_it = match &u.on {
                    On::Own => is_same(from, p),
                    On::Spread(sp) => self.excluded(from, p, sp).is_none(),
                    On::Project(path) => {
                        let one = Spread::one(path.clone());
                        self.excluded(from, p, &one).is_none()
                    }
                    On::Others => true,
                };
                if !for_it {
                    return false;
                }
                let Some(id) = self.plugin_id(from, &u.named) else {
                    return true;
                };
                // One with a version comes from outside.
                let versioned =
                    |x: &super::PluginUse| x.version.is_some() && x.id.as_ref() == Some(&id);
                super::cond::brings(&id).is_none()
                    && !self.conventions.contains_key(&id)
                    && !f.plugins.iter().any(versioned)
            })
        })
    }

    /// Whether the code of the build gives `p` the `part` of the root project: some
    /// of it does so, and `p` has a plugin that can be one of that.
    fn is_handed(&self, p: &Project, part: Part) -> bool {
        let all = match part {
            Part::Group => &self.hands_group,
            Part::Version => &self.hands_version,
        };
        let builds = [None, Some(p.root.clone())];
        builds.iter().any(|b| all.contains(b)) && self.has_own_plugin(p)
    }

    /// The `part` of `p` when every script has run. When nothing gives it one, the
    /// code of the build may hand on that of the root.
    pub(super) fn has(&self, p: &Project, part: Part) -> Has {
        let mut own = self.has_there(p, part, None);
        own.value = own.value.filter(|v| !v.is_empty());
        let root = self.root_project(&p.root).filter(|r| r.script != p.script);
        let Some(root) = root else { return own };
        if own.given {
            // What gives it one is not read: that of the root, for a guess.
            if own.value.is_none() && part == Part::Group {
                let of_root = self.has_there(root, part, None).value;
                own.value = of_root.filter(|v| !v.is_empty());
                own.sure = false;
            }
            return own;
        }
        let handed = self.is_handed(p, part);
        if !handed && (own.value.is_some() || part == Part::Version) {
            return own;
        }
        // Gradle hands nothing on: a guess, unless code does it.
        let of_root = self.has_there(root, part, None);
        match of_root.value.filter(|v| !v.is_empty()) {
            Some(value) => Has {
                sure: handed && (of_root.sure || of_root.code),
                value: Some(value),
                ..of_root
            },
            None => own,
        }
    }

    /// Fill [`Gradle::turning`].
    pub(super) fn index_turns(&mut self) {
        let mut out: HashSet<String> = HashSet::new();
        for p in &self.projects {
            step(1);
            if self.turns_before(p, usize::MAX) {
                out.insert(p.root.clone());
            }
        }
        self.turning = out;
    }
}

/// Whether the word at `i` gives a project one of the two in code that is no
/// script of a project: `project.group = x`, `target.setVersion(x)`. A task has a
/// group too, so only the usual names of a project count.
fn gives_a_project(v: &super::rule::View<'_>, i: usize) -> Option<Part> {
    let t = v.toks.get(i)?;
    let part = match t.text.as_str() {
        "group" | "setGroup" => Part::Group,
        "version" | "setVersion" => Part::Version,
        "setProperty" => Part::of(&v.toks.get(i + 2)?.text)?,
        _ => return None,
    };
    let sets = match t.text.starts_with("set") {
        true => v.p(i + 1, '('),
        false => v.p(i + 1, '=') && !v.p(i + 2, '='),
    };
    let last = i.checked_sub(2).filter(|_| v.p(i - 1, '.'));
    let last = match last.filter(|&k| v.p(k, ')')) {
        // `getProject().setGroup(x)`, `project(":x").group = y`.
        Some(k) => v.pair(k).and_then(|o| o.checked_sub(1)),
        None => last,
    };
    let of = last.map(|k| v.text(k).to_lowercase());
    let is = match of {
        Some(of) => of == "target" || of == "p" || of.contains("project"),
        // Directly in the block of `allprojects { ... }`.
        None => {
            v.begins(i) && {
                let mut k = i;
                let mut open = None;
                while let Some(last) = k.checked_sub(1) {
                    step(1);
                    k = last;
                    if v.p(k, '{') {
                        open = Some(k);
                        break;
                    }
                    let close = [')', ']', '}'].iter().any(|&c| v.p(k, c));
                    k = v.pair(k).filter(|&o| close && o < k).unwrap_or(k);
                }
                let word = open.and_then(|k| k.checked_sub(1));
                let words = ["allprojects", "beforeProject", "subprojects"];
                word.is_some_and(|k| words.iter().any(|w| v.id(k, w)))
            }
        }
    };
    (sets && is).then_some(part)
}

/// What of the two the code `v`, which is no script of a project, gives projects.
pub(in crate::jvm) fn sets_of_code(v: &super::rule::View<'_>) -> Vec<Part> {
    let mut out = Vec::new();
    for i in 0..v.toks.len() {
        step(1);
        let part = gives_a_project(v, i).filter(|part| !out.contains(part));
        out.extend(part);
        if out.len() == 2 {
            break;
        }
    }
    out
}
