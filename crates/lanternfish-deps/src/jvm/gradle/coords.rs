//! The group and the version that the scripts of a build give a project.
//!
//! Every statement that gives a project one of the two is kept ([`Sets`]), with
//! the projects that it is for and what it is behind. For a project they are put
//! in the order in which Gradle runs them, and the last one that runs counts:
//! the script of a project runs after those of the projects above it and of
//! those before it by depth and path ([`super::names::by_turn`]), a script that is applied runs in its place, and
//! `afterEvaluate` runs when the script of its project is done.
//!
//! What is not certain is never the value for certain: a statement behind a
//! condition that is not read, one for projects that are not known, two whose
//! order is open. The same goes for a value that is used on the way
//! (`"${project.version}-x"`), which is the one that the project has there.

use std::cmp::Ordering;
use std::collections::{HashMap, HashSet};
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

/// How often a block that waits for a plugin stands in another one, for the question
/// whether a project has a plugin by then. Behind it that is not known.
const MAX_ASKED: usize = 3;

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
    /// Just before the script of the project that it is for.
    Before,
    /// When the script of the project that it is for is done.
    Its,
    /// When the script that it is in is done.
    Script,
    /// When all scripts are.
    End,
    /// When a project has this plugin: at once, when it has it by then. With `true` the
    /// project that it is for, and else that of the script.
    With(&'static str, bool),
    /// It is not known.
    Open,
}

impl When {
    /// When something that runs `inner` runs in a block that runs then itself. One that
    /// waits in another one comes after all that are known by then.
    fn then(self, inner: When) -> When {
        match (self, inner) {
            (When::Now, w) | (w, When::Now) => w,
            _ => When::Open,
        }
    }
}

/// A part of a script that does not run in its place.
#[derive(Debug, Clone)]
struct Late {
    from: usize,
    to: usize,
    /// The one around it.
    around: Option<usize>,
    is: Later,
}

#[derive(Debug, Clone, Copy)]
enum Later {
    /// A block that runs then; that of a function around it does not count.
    Block(When),
    /// The code of a function, with the one place where it is called.
    Code(Option<usize>),
}

/// The parts of a script that do not run in their place, by their first tokens.
#[derive(Debug, Clone, Default)]
pub(super) struct Lates {
    all: Vec<Late>,
    /// The blocks for projects in a block for several others: they run once for each
    /// of these. With the first and the last token of the outermost one of those.
    mixed: super::values::Nested,
    around: Vec<Range>,
    /// The loops over something else than projects.
    loops: super::values::Nested,
    /// The outermost blocks that run for several projects, and whether one of them
    /// applies something.
    several: Vec<(usize, usize, bool)>,
}

/// The first and the last token of a block.
type Range = (usize, usize);

impl Lates {
    /// Add a part, which is behind all others or in them.
    fn add(&mut self, from: usize, to: usize, is: Later) {
        let around = self.around(from);
        self.all.push(Late {
            from,
            to,
            around,
            is,
        });
    }

    /// Add the code of a function that is called at `call`, and nowhere else.
    pub(super) fn code(&mut self, from: usize, to: usize, call: Option<usize>) {
        self.add(from, to, Later::Code(call));
    }

    /// The blocks that run once for each of several projects, in which `at` stands and
    /// is for others than each of these: the outermost.
    fn mixed(&self, at: usize) -> Option<Range> {
        self.mixed
            .around(at)
            .and_then(|k| self.around.get(k))
            .copied()
    }

    /// Something for others in a block that also applies scripts has no place among what
    /// these do. `at`: the places where scripts are applied, in their order.
    pub(super) fn open_mixed(sets: &mut [Sets], at: &[usize]) {
        for s in sets {
            step(1);
            let Some((from, to)) = s.mixed else { continue };
            let next = at.get(at.partition_point(|&a| a < from));
            if next.is_some_and(|&a| a < to) {
                s.when = When::Open;
            }
        }
    }

    /// Whether `at` stands in a loop over something else than projects.
    pub(super) fn is_looped(&self, at: usize) -> bool {
        self.loops.around(at).is_some()
    }

    pub(super) fn is_mixed(&self, at: usize) -> bool {
        self.mixed(at).is_some()
    }

    /// The outermost block for several projects that `at` stands in, and whether it
    /// applies something.
    fn several(&self, at: usize) -> Option<(usize, usize, bool)> {
        let k = self.several.partition_point(|b| b.0 <= at).checked_sub(1)?;
        self.several.get(k).copied().filter(|b| at < b.1)
    }

    /// Fill what [`Self::several`] says of scripts and plugins; `at`: where these are
    /// applied, in their order.
    pub(super) fn applied(&mut self, at: &[usize]) {
        for b in &mut self.several {
            step(1);
            let next = at.get(at.partition_point(|&a| a < b.0));
            b.2 = next.is_some_and(|&a| a < b.1);
        }
    }

    /// Whether both stand in one loop over something else than projects.
    fn in_loop(&self, a: usize, b: usize) -> bool {
        self.loops.both(a, b)
    }

    /// The innermost part that `at` is in.
    fn around(&self, at: usize) -> Option<usize> {
        let mut k = self.all.partition_point(|l| l.from <= at).checked_sub(1);
        while let Some(l) = k.and_then(|k| self.all.get(k)) {
            step(1);
            if at < l.to {
                break;
            }
            k = l.around;
        }
        k
    }

    /// When the token `at` runs, and the one in whose place it does. `own`: when it
    /// runs in the function that it is in, when that is known.
    fn time(&self, mut at: usize, mut own: Option<When>) -> (When, usize) {
        let mut out = When::Now;
        for _ in 0..=MAX_DEEP {
            let mut k = self.around(at);
            let mut when = own.take();
            let mut code = None;
            while let Some(l) = k.and_then(|k| self.all.get(k)) {
                step(1);
                match l.is {
                    Later::Block(w) => {
                        when.get_or_insert(w);
                    }
                    Later::Code(call) => {
                        code = Some(call);
                        break;
                    }
                }
                k = l.around;
            }
            out = when.unwrap_or_default().then(out);
            match code {
                None => return (out, at),
                Some(None) => break,
                Some(Some(call)) => at = call,
            }
        }
        (When::Open, at)
    }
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
    mixed: Option<Range>,
}

impl Sets {
    /// Add the projects that it is for.
    pub(super) fn reach(&self, to: &mut super::reaches::Reach) {
        to.add_all(&self.to, self.for_unknown);
    }

    /// Whether it is for others than the project of the script.
    pub(super) fn is_away(&self) -> bool {
        !self.to.is_empty() || self.for_unknown
    }
}

/// Blocks that run what is in them as what is around them.
const SAME: &[&str] = &[
    "afterEvaluate",
    "also",
    "beforeEvaluate",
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
        let word = self.before_type(word);
        let word = word.filter(|&k| self.tok(k).is_some_and(|t| t.is_id("withType")));
        word.is_some_and(|k| {
            k > 1
                && self.toks[k - 1].is_p('.')
                && ["pluginManager", "plugins"]
                    .iter()
                    .any(|w| self.toks[k - 2].is_id(w))
        })
    }

    /// The projects whose group a `group` alone in `blocks` is; `None` when it is
    /// that of a task or of something else.
    fn whose_name(&self, at: usize, blocks: &[Block], part: Part) -> Option<Targets> {
        // `fun Project.f() = run { version = x }`.
        let within = self.known.expression_at(at).filter(|e| e.1);
        for (k, b) in blocks.iter().enumerate().rev() {
            step(1);
            if within.is_some_and(|(from, _)| b.at < from) {
                return Some(Targets::Unknown);
            }
            // What a publication is given in its block is its own, also in that of
            // `create<MavenPublication>("x").apply {`.
            if self.is_element(b) {
                return None;
            }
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
                    // What it is run as is no project, as far as it is read.
                    (None, Some(On::Others)) => return self.unknown_in(b, blocks, part),
                    (None, Some(on)) => return Some(Targets::of(on.clone())),
                    (None, None) => continue,
                }
            }
            if name == "configure" {
                if b.head.is_empty() || !b.is_cross() || self.is_task(&b.head) {
                    return self.unknown_in(b, blocks, part);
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
                return self.unknown_in(b, blocks, part);
            }
        }
        Some(match within {
            Some(_) => Targets::Unknown,
            None => Targets::Own,
        })
    }

    /// Whether `b` is the block of a publication.
    pub(super) fn is_element(&self, b: &Block) -> bool {
        step(1);
        let at = self.f.elements.partition_point(|e| e.0 < b.at);
        let is = self.f.elements.get(at).is_some_and(|e| e.0 == b.at);
        is && self.f.scripts.binary_search(&b.at).is_err()
    }

    /// Whose the name is in the block `b` of `blocks`, which is not known: when what the
    /// block is for has no such property, it is that of the project around. `None`: it
    /// has one.
    fn unknown_in(&self, b: &Block, blocks: &[Block], part: Part) -> Option<Targets> {
        // Extensions of the usual plugins with a version of their own.
        const VERSIONED: &[&str] = &[
            "cmake",
            "compileSdk",
            "javafx",
            "ktlint",
            "minSdk",
            "minecraft",
            "node",
            "pluginConfiguration",
            "targetSdk",
        ];
        let name = b.name.as_str();
        let around = blocks.iter().rev().skip_while(|x| x.at != b.at).nth(1);
        let level = around.and_then(|b| b.holds.as_ref()).map(|h| h.level);
        let published = level == Some(super::holder::Level::Publications);
        let own = match part {
            // Only a task has a group.
            Part::Group => self.of_task(b) || blocks.iter().any(|b| b.name == "tasks"),
            Part::Version => VERSIONED.contains(&name),
        };
        // What a class of the script has is its own.
        let own = own || blocks.iter().any(|b| self.is_class(b.at));
        if name == "ext" && !self.kotlin || published || own {
            return None;
        }
        // `project(":x").f {` with a function that is not known.
        let word = self.called(b.at);
        let of = word.and_then(|w| self.receiver(w, around_of(b, blocks)));
        if of.is_some_and(|of| of != Targets::Own) {
            return Some(Targets::Unknown);
        }
        Some(self.targets(blocks))
    }

    /// Whether the block at `i` is that of a class: `abstract class X : DefaultTask() {`.
    fn is_class(&self, i: usize) -> bool {
        let mut k = i;
        for _ in 0..super::MAX_HEAD_TOKS {
            step(1);
            let Some(last) = k.checked_sub(1) else { break };
            let t = &self.toks[last];
            if ["class", "enum", "interface", "object"]
                .iter()
                .any(|w| t.is_id(w))
            {
                return true;
            }
            if ['{', '}', ';', '='].iter().any(|&c| t.is_p(c)) {
                break;
            }
            let close = t.is_p(')') || t.is_p(']');
            let open = self.m.get(last).copied().filter(|&o| close && o < last);
            k = open.unwrap_or(last);
        }
        false
    }

    /// Whether the block `b` is for tasks, by the words in front of it.
    fn of_task(&self, b: &Block) -> bool {
        const MAKES: &[&str] = &["creating", "register", "registering"];
        let from = b.at.saturating_sub(super::MAX_TYPE);
        let line = self.toks[b.at].line;
        let near = (from..b.at)
            .rev()
            .take_while(|&k| self.toks[k].line == line);
        // `create<NpmTask>("x") {`.
        let kind = |t: &Tok| {
            let kinds = [
                "Exec", "Task", "Test", "Zip", "Tar", "Copy", "Jar", "Javadoc",
            ];
            t.kind == Kind::Ident && kinds.iter().any(|k| t.text.ends_with(k))
        };
        let last = self.callee(b.at);
        let word = last.and_then(|k| self.before_type(k));
        let of_type = word
            .zip(last)
            .and_then(|(w, k)| self.toks.get(w + 1..k + 1));
        let of_type = of_type.is_some_and(|all| all.iter().any(kind));
        let name = word
            .map(|k| &self.toks[k])
            .filter(|t| t.kind == Kind::Ident);
        let named =
            of_type || name.is_some_and(|t| self.is_task(std::slice::from_ref(t)) || kind(t));
        let given = b.name == "configure" && self.is_task(&b.head);
        named
            || given
            || near.clone().any(|k| {
                step(1);
                let t = &self.toks[k];
                t.is_id("tasks") || t.is_id("task") || MAKES.iter().any(|w| t.is_id(w))
            })
    }

    /// Whether what is in the block `b` runs in its place, as far as that is known.
    fn runs_at_once(&self, b: &Block, around: &[Block]) -> bool {
        // Blocks of a script that Gradle runs when it gets to them, and those of the
        // plugins with places for dependencies.
        const NOW: &[&str] = &[
            "android",
            "artifacts",
            "base",
            "constraints",
            "create",
            "creating",
            "dependencies",
            "dependencyManagement",
            "ext",
            "getting",
            "gradlePlugin",
            "imports",
            "java",
            "kotlin",
            "mavenPublishing",
            "plugins",
            "pluginManagement",
            "protobuf",
            "publications",
            "publishing",
            "repositories",
            "sourceSets",
            "suites",
            "targets",
            "testing",
        ];
        let name = b.name.as_str();
        let known = super::runs::runs_here(b) || SAME.contains(&name) || NOW.contains(&name);
        let inside = |w: &str| around.iter().any(|x| x.name == w);
        // Of a block in one of these, as `commonMain { ... }` or `implementation(x) { ... }`.
        let part = ["dependencies", "kotlin", "sourceSets"]
            .iter()
            .any(|w| inside(w));
        let lazy = [
            "all",
            "configureEach",
            "named",
            "register",
            "registering",
            "whenObjectAdded",
        ];
        (known || b.holds.is_some() || b.of.is_some() || part) && !lazy.contains(&name)
    }

    /// Whether `b` is the block of a function with a type that need not run in its place:
    /// `tasks.withType<Jar> {`.
    fn is_typed(&self, b: &Block) -> bool {
        const NOW: &[&str] = &["configure", "the"];
        let last = b.at.checked_sub(1).filter(|&k| self.toks[k].is_p('>'));
        let Some(last) = last.filter(|_| b.name == "<anon>" && b.holds.is_none()) else {
            return false;
        };
        // `x -> {`.
        if last > 0 && self.toks[last - 1].is_p('-') || self.waits_for_plugin(b) {
            return false;
        }
        let word = self.before_type(last);
        !word.is_some_and(|k| NOW.iter().any(|w| self.toks[k].is_id(w)))
    }

    /// Whether the block `b` of an `apply` applies something itself.
    fn applies_there(&self, b: &Block) -> bool {
        let Some(word) = self.held_apply(b) else {
            return false;
        };
        let froms = self.f.froms.partition_point(|a| a.at < word);
        let uses = self.f.uses.partition_point(|u| u.at < word);
        self.f.froms.get(froms).is_some_and(|a| a.at == word)
            || self.f.uses.get(uses).is_some_and(|u| u.at == word)
    }

    /// When a statement in `blocks` for the projects `to` runs.
    pub(super) fn when(&self, blocks: &[Block], to: &Targets) -> When {
        let mut out = When::Now;
        for (k, b) in blocks.iter().enumerate().rev() {
            step(1);
            let name = b.name.as_str();
            let around = blocks.get(..k).unwrap_or(&[]);
            // What a function does runs where that is called.
            if self.known.function_at(b.at).is_some() {
                break;
            }
            let now = match name {
                "projectsEvaluated" | "whenReady" => When::End,
                "afterEvaluate" | "beforeEvaluate" => {
                    let word = self.callee(b.at);
                    let of = word.and_then(|w| self.receiver(w, around));
                    let of = of.unwrap_or_else(|| self.targets(around));
                    match of {
                        Targets::Unknown => When::Open,
                        of if of == *to && name == "beforeEvaluate" => When::Before,
                        of if of == *to => When::Its,
                        Targets::Own if name == "afterEvaluate" => When::Script,
                        _ => When::Open,
                    }
                }
                w if LATER.contains(&w) || self.waits_for_plugin(b) => {
                    match self.waits(b.at, around) {
                        Some(Cond::Has { of, plugin }) => {
                            let its = of == *to;
                            let id = super::cond::brings(&plugin).and_then(|all| all.first());
                            let id = id.filter(|_| its || of == Targets::Own);
                            id.map_or(When::Open, |id| When::With(id, its))
                        }
                        _ => When::Open,
                    }
                }
                // What it applies is applied at its end.
                "apply" if self.applies_there(b) => When::Open,
                _ if self.is_typed(b) => When::Open,
                _ if self.runs_at_once(b, around) => continue,
                _ => When::Open,
            };
            out = now.then(out);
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
                match self.toks.get(i + 2) {
                    Some(s) if s.kind == Kind::Str && !s.text.contains('$') => {
                        match Part::of(&s.text) {
                            Some(part) => (part, Some(i + 4)),
                            None => return false,
                        }
                    }
                    // It can be either.
                    _ => return self.sets_some(i, false, blocks),
                }
            }
            "setProperty" if v.p(i + 1, '(') => return self.sets_some(i, false, blocks),
            // `setProperty 'version', '7'`.
            "setProperty" if !self.kotlin && v.called(i) => {
                let plain = self.toks.get(i + 1).and_then(super::plain_str);
                match plain.filter(|_| v.p(i + 2, ',')) {
                    Some(name) => match Part::of(&name) {
                        Some(part) => (part, Some(i + 3)),
                        None => return false,
                    },
                    None => return self.sets_some(i, false, blocks),
                }
            }
            // `project(":a")."$x" = y`.
            text if t.kind == Kind::Str && t.interp && text.contains('$') => {
                let sets = v.p(i + 1, '=') && !v.p(i + 2, '=');
                if sets && i > 0 && v.p(i - 1, '.') {
                    self.sets_some(i, false, blocks);
                }
                return false;
            }
            _ => return false,
        };
        // `project["version"] = x`, `project."version" = x`.
        let text = t.kind == Kind::Str;
        let dotted = text && i > 0 && v.p(i - 1, '.');
        let indexed = text && i > 1 && v.p(i - 1, '[') && v.p(i + 1, ']');
        if text && !(dotted || indexed) {
            return false;
        }
        let rest = |from: usize| {
            self.toks
                .get(from..logical_end(self.toks, self.m, from, true))
        };
        let value = match call {
            Some(from) if v.p(i + 1, '(') => {
                v.pair(i + 1).and_then(|close| self.toks.get(from..close))
            }
            // `setVersion '7'`.
            Some(from) if !self.kotlin && v.called(i) => {
                rest(if t.is_id("setProperty") { from } else { i + 1 })
            }
            Some(_) => return false,
            None if indexed && v.p(i + 2, '=') && !v.p(i + 3, '=') => rest(i + 3),
            None if indexed => return false,
            None if v.p(i + 1, '=') && !v.p(i + 2, '=') => rest(i + 2),
            None if v.p(i + 2, '=') && (v.p(i + 1, '+') || v.p(i + 1, '-')) => None,
            None if !self.kotlin && !v.p(i + 1, '(') && v.called(i) => rest(i + 1),
            // `version('1')`.
            None if !self.kotlin && v.p(i + 1, '(') => {
                let close = v.pair(i + 1).filter(|&c| c > i);
                let end = logical_end(self.toks, self.m, i, true);
                let whole = close.is_some_and(|c| c + 1 == end);
                close
                    .filter(|_| whole)
                    .and_then(|c| self.toks.get(i + 2..c))
            }
            None => return false,
        };
        // `project[` is in front of the name.
        let link = if indexed { i - 1 } else { i };
        let first = match (indexed, i.checked_sub(1).filter(|&d| v.p(d, '.'))) {
            (true, _) => self.before(link).map(|(from, _)| from),
            (_, Some(dot)) => self.before(dot).map(|(from, _)| from),
            _ => Some(i),
        };
        let first = first.unwrap_or_else(|| v.chain_start(i));
        // `(version = '2')`.
        let wrapped = first > 0 && v.p(first - 1, '(');
        let wrapped = wrapped && (first < 2 || v.begins(first - 1));
        let starts = v.begins(first) || first > 0 && v.after_head(first - 1);
        if !starts && !wrapped {
            let last = first.checked_sub(1).and_then(|k| self.toks.get(k));
            // `f(group = "x")`, `def version = '1'`.
            // In Groovy `f(version = '1')` sets it, but for `def f(version = '1') {`.
            let made = |o: usize| {
                let end = v.pair(o).is_some_and(|c| v.p(c + 1, '{'));
                end && o > 1
                    && v.toks[o - 1].kind == Kind::Ident
                    && v.toks[o - 2].kind == Kind::Ident
            };
            let given = !self.kotlin && first > 0 && v.p(first - 1, '(') && !made(first - 1);
            let other = |t: &Tok| {
                t.kind != Kind::Punct
                    || t.is_p('(') && !given
                    || [',', '['].iter().any(|&c| t.is_p(c))
            };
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
            true if self.known.is_local(part.word(), i) => None,
            true => self.whose_name(i, blocks, part),
            false => self.called_on(link, indexed, blocks, part),
        };
        let Some(to) = of else { return false };
        let mut conds = self.conds(i);
        let runs = |b: &Block| {
            super::runs::runs_here(b)
                || b.name == "whenReady"
                || b.of.is_some()
                || b.holds.is_some()
                || self.known.function_at(b.at).is_some()
        } && !self.is_typed(b);
        if !starts || !blocks.iter().all(runs) {
            self.f.conds.push(Cond::Open);
            conds.push(self.f.conds.len() - 1);
        }
        self.needs(blocks, &to, &mut conds);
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
            mixed: self.mixed_in(blocks, &to),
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

    /// Keep what `project[name] = x` with the bracket at `i` sets, when the name is not
    /// read.
    pub(super) fn sets_indexed(&mut self, i: usize, blocks: &[Block]) {
        let p = |k: usize, c: char| self.tok(k).is_some_and(|t| t.is_p(c));
        let Some(close) = self.m.get(i).copied().filter(|&c| c > i && !self.kotlin) else {
            return;
        };
        let plain = close == i + 2 && self.tok(i + 1).and_then(super::plain_str).is_some();
        let sets = close != super::NO_MATCH && p(close + 1, '=') && !p(close + 2, '=');
        if sets && !plain && close > i + 1 {
            self.sets_some(i, true, blocks);
        }
    }

    /// Keep that the word at `i` sets a property whose name is not read: it can be both.
    /// `indexed`: that is the bracket of `project[name] = x`.
    fn sets_some(&mut self, i: usize, indexed: bool, blocks: &[Block]) -> bool {
        let dotted = indexed || i > 0 && self.toks[i - 1].is_p('.');
        for part in [Part::Group, Part::Version] {
            let of = match dotted {
                false => self.whose_name(i, blocks, part),
                true => self.called_on(i, indexed, blocks, part),
            };
            let Some(to) = of else { continue };
            self.f.conds.push(Cond::Open);
            let mut conds = self.conds(i);
            conds.push(self.f.conds.len() - 1);
            let found = Sets {
                at: i,
                part,
                value: None,
                for_unknown: matches!(to, Targets::Unknown),
                names: Names::Script,
                when: self.when(blocks, &to),
                mixed: self.mixed_in(blocks, &to),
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
        }
        false
    }

    /// Whose names the ones in the value of `x.group = value` are: those of the code
    /// around, whatever `x` is. `to`: the projects that `x` stands for.
    pub(super) fn names_around(&self, blocks: &[Block], to: &Targets) -> Names {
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

    /// The projects that the block `b` runs for, when these are several.
    fn several<'b>(&self, b: &'b Block) -> Option<&'b [Spread]> {
        let set = match (&b.spread, &b.listed) {
            _ if !b.over.is_empty() => b.over.as_slice(),
            (Some(sp), _) => std::slice::from_ref(sp),
            (None, Some(all)) => all.as_slice(),
            // Any.
            (None, None) if matches!(self.run_for(b), Some(On::Others)) && b.is_cross() => &[],
            (None, None) => return None,
        };
        (!matches!(set, [sp] if sp.only().is_some())).then_some(set)
    }

    /// The outermost of the blocks that run once for each of several projects around
    /// something for `to`, when that is not for each of these itself.
    pub(super) fn mixed_in(&self, blocks: &[Block], to: &Targets) -> Option<Range> {
        // One in another one runs more than once, also when both are for the same.
        let own = |set: &[Spread]| matches!(to, Targets::These(all) if all == set);
        let mut all = blocks.iter().filter_map(|b| {
            step(1);
            Some((b, self.several(b)?))
        });
        let (found, set) = all.next()?;
        if own(set) && all.next().is_none() {
            return None;
        }
        let end = self.m.get(found.at).copied().unwrap_or(super::NO_MATCH);
        Some((found.at, end))
    }

    /// Something for others than the projects of a block around it runs when there is
    /// one of these. `conds`: those of the statement, which gets one more.
    pub(super) fn needs(&mut self, blocks: &[Block], to: &Targets, conds: &mut Vec<usize>) {
        if self.mixed_in(blocks, to).is_none() {
            return;
        }
        let all = blocks.iter().filter_map(|b| self.several(b));
        let own = |set: &&[Spread]| matches!(to, Targets::These(all) if all == set);
        let all = all.filter(|set| !set.is_empty() && !own(set));
        let all: Vec<Vec<Spread>> = all.map(<[Spread]>::to_vec).collect();
        if !all.is_empty() {
            self.f.conds.push(Cond::Needs(all));
            conds.push(self.f.conds.len() - 1);
        }
    }

    /// Whether the block `b` is a loop over something that is not known to be one thing.
    fn is_loop(&self, b: &Block) -> bool {
        const LOOPS: &[&str] = &[
            "each",
            "eachWithIndex",
            "for",
            "forEach",
            "forEachIndexed",
            "onEach",
            "repeat",
            "times",
            "while",
        ];
        if !LOOPS.contains(&b.name.as_str()) || !b.over.is_empty() {
            return false;
        }
        // `[x].each {`, `listOf(x).forEach {`.
        let word = self.callee(b.at).and_then(|w| w.checked_sub(1));
        let of = word.filter(|&d| self.toks[d].is_p('.'));
        let of = of.and_then(|d| self.before(d));
        let of = of
            .and_then(|(from, end)| self.toks.get(from..end))
            .unwrap_or(&[]);
        let inner = match of {
            [o, rest @ .., c] if o.is_p('[') && c.is_p(']') => rest,
            [f, o, rest @ .., c]
                if (f.is_id("listOf") || f.is_id("setOf")) && o.is_p('(') && c.is_p(')') =>
            {
                rest
            }
            _ => return true,
        };
        super::split_commas(inner).len() != 1
    }

    /// Keep when the block at `i`, the last one of `blocks`, runs.
    pub(super) fn late_block(&mut self, i: usize, blocks: &[Block]) {
        let end = self.m.get(i).copied().unwrap_or(super::NO_MATCH);
        if let Some((last, around)) = blocks.split_last() {
            if self.is_loop(last) {
                self.f.lates.loops.add(i, end);
            }
            let outer = !around.iter().any(|b| self.several(b).is_some());
            if outer && self.several(last).is_some() {
                self.f.lates.several.push((i, end, false));
            }
            let to = self.targets(blocks);
            let to = match last.over.is_empty() {
                true => to,
                false => Targets::These(last.over.clone()),
            };
            if let Some(range) = self.mixed_in(around, &to) {
                self.f.lates.mixed.add(i, end);
                self.f.lates.around.push(range);
            }
        }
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
        self.f.lates.add(i, end, Later::Block(when));
    }

    /// The projects that the word at `i` is called on: `project(":x").group`.
    /// `None` when that is something else, as a task.
    fn called_on(&self, i: usize, indexed: bool, blocks: &[Block], part: Part) -> Option<Targets> {
        let mut dot = if indexed { i } else { i.checked_sub(1)? };
        // `subprojects*.group`.
        if dot > 0 && self.toks[dot - 1].is_p('*') {
            dot -= 1;
        }
        let (from, end) = match self.back_from(dot) {
            Ok(found) => found,
            // What is so long can be any project.
            Err(long) => return long.then_some(Targets::Unknown),
        };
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
                None if t.is_id("this") => return self.whose_name(i, blocks, part),
                None if t.is_id("project") => return Some(self.targets(blocks)),
                None => {}
            }
        }
        if let Some(to) = self.projects_of(of, blocks) {
            return Some(to);
        }
        // What a class of the script has by the usual names of one.
        if let [t] = of
            && blocks.iter().any(|b| self.is_class(b.at))
        {
            let name = t.text.to_lowercase();
            let is = name == "p" || name == "target" || name.contains("project");
            return is.then_some(Targets::Unknown);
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
        can.then_some(Targets::Unknown)
    }
}

/// The blocks around the block `b`, which is one of `blocks`.
fn around_of<'b>(b: &Block, blocks: &'b [Block]) -> &'b [Block] {
    let at = blocks.iter().position(|x| {
        step(1);
        x.at == b.at
    });
    blocks.get(..at.unwrap_or(0)).unwrap_or(&[])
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
pub(super) struct Mark<'g> {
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
    /// See [`Lates::mixed`].
    mixed: Option<Range>,
}

impl Mark<'_> {
    /// The same for a statement that is for others than its block is.
    pub(super) fn mixed_or(self, own: Option<Range>) -> Self {
        let mixed = own.or(self.mixed);
        Mark { mixed, ..self }
    }
}

/// The names that settings give projects.
#[derive(Debug, Default)]
pub(super) struct Renames {
    /// The path that a project is included by, to that with its name.
    to: HashMap<String, String>,
    /// One of them is above others.
    above: bool,
}

/// The place that reads one of the two.
#[derive(Clone, Copy)]
pub(super) struct Reader<'g> {
    /// The project that the script is run for.
    pub(super) runs: &'g Project,
    pub(super) script: usize,
    pub(super) at: usize,
    /// It reads that of another project than the one that it is for.
    pub(super) other: bool,
}

/// A project: its build root, its path and its script.
type Which = (String, String, usize);

/// What [`Gradle::has_there`] is asked while it works out another value.
#[derive(Debug, PartialEq, Eq, Hash)]
pub(super) struct HasOf {
    project: Which,
    part: Part,
    /// See [`Reader`].
    until: Option<(Which, usize, usize, bool)>,
    /// The value is given to another project.
    other: bool,
    deep: usize,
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
                    turn: self.turn_at(p, r),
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
    pub(super) fn turn_of(&self, a: &Project, b: &Project) -> Option<Ordering> {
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
        self.path_order(a, b)
    }

    /// Which of two projects of one build a block over several gets to first, which is
    /// also the order in which they are configured; `None` when it is not known.
    pub(super) fn path_order(&self, a: &Project, b: &Project) -> Option<Ordering> {
        // One below a project that the settings give another name is sorted by a path
        // that is not that of its parent.
        let names = self.renames.get(&a.root);
        if names.is_some_and(|n| n.above) && !(a.path == ":" || b.path == ":") {
            return None;
        }
        let (x, y) = (self.sorted_path(a), self.sorted_path(b));
        Some(super::names::by_turn(x, y))
    }

    /// The path of `p` with the name that the settings give it.
    fn sorted_path<'g>(&'g self, p: &'g Project) -> &'g str {
        let to = self.renames.get(&p.root).and_then(|n| n.to.get(&p.path));
        to.map_or(p.path.as_str(), String::as_str)
    }

    /// Where each convention script is applied to `q`: the run and the token, and whether
    /// it is for certain.
    fn convention_uses(&self, q: &Project) -> Rc<super::ConventionUses> {
        let key = (q.root.clone(), q.path.clone(), q.script);
        if let Some(had) = self.convention_uses.borrow().get(&key) {
            return Rc::clone(had);
        }
        let runs = self.runs_for(q);
        let mut out: HashMap<usize, Vec<(usize, usize, bool)>> = HashMap::new();
        for (n, r) in runs.all.iter().enumerate() {
            step(1);
            let f = self.scripts.get(r.script).map(|s| &s.facts);
            let (Some(f), Some(from)) = (f, self.run_of(q, r)) else {
                continue;
            };
            for (u, c) in self.uses_of(from, r, f) {
                if let Some(sure) = self.is_applied((from, r.script), u, q) {
                    out.entry(c).or_default().push((n, u.at, sure && r.sure));
                }
            }
        }
        let out = Rc::new(out);
        let kept = Rc::clone(&out);
        self.convention_uses.borrow_mut().insert(key, kept);
        out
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
        let mut all: Vec<(Mark<'_>, bool, (usize, usize))> = Vec::new();
        for &(n, at, sure) in self.convention_uses(q).get(&c).into_iter().flatten() {
            step(1);
            let Some(mark) = self.mark_in(q, n, at, None) else {
                continue;
            };
            if all.len() == MAX_EVENTS {
                return None;
            }
            all.push((mark, sure, (n, at)));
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

    /// When the token `at` of the script runs, and in whose place: see
    /// [`Lates::time`].
    pub(super) fn time_of(&self, script: usize, at: usize, own: Option<When>) -> (When, usize) {
        let found = self.scripts.get(script);
        found.map_or((When::Open, at), |s| s.facts.lates.time(at, own))
    }

    /// The place in time of the token `at` in the run number `run` of `p`; `own`: when
    /// it runs in its script, when that is known.
    pub(super) fn mark_in<'g>(
        &'g self,
        p: &'g Project,
        run: usize,
        at: usize,
        own: Option<When>,
    ) -> Option<Mark<'g>> {
        let r = *self.runs_for(p).all.get(run)?;
        let by = self.turn_in(p, &r)?;
        let from = self.run_of(p, &r)?;
        let (when, at) = self.time_of(r.script, at, own);
        // The place where a function is called can be in another part.
        let when = if r.has(at) { when } else { When::Open };
        // What waits for a plugin that the project has by then runs at once.
        let settle = |when: When, wait: Option<&'g Project>, at: usize| match (when, wait) {
            (When::With(id, _), Some(of)) => {
                let here = Mark {
                    turn: by,
                    by,
                    from,
                    top: r.top,
                    when: When::Now,
                    run: Some(run),
                    of: p,
                    script: r.script,
                    at,
                    mixed: None,
                };
                match self.applied_before(of, id, &here) {
                    Some(true) => When::Now,
                    _ => When::Open,
                }
            }
            (When::With(..), None) => When::Open,
            (when, _) => when,
        };
        let late = settle(r.late, self.of_place(p, r.turn), r.start());
        let when = match (late, when) {
            (When::Now, When::With(_, its)) => settle(when, Some(if its { p } else { from }), at),
            (_, when) => when,
        };
        let (when, turn) = match (late, when) {
            (When::Now, When::Its | When::Before) => (when, p),
            (When::Now, When::Script) => (when, from),
            (When::Now, _) => (when, by),
            (late, When::Now) => (late, self.of_place(p, r.turn)?),
            _ => (When::Open, by),
        };
        Some(Mark {
            turn,
            by,
            from,
            top: r.top,
            when,
            run: Some(run),
            of: p,
            script: r.script,
            mixed: self.mixed_at(r.script, at),
            at,
        })
    }

    fn mixed_at(&self, script: usize, at: usize) -> Option<Range> {
        self.scripts.get(script)?.facts.lates.mixed(at)
    }

    /// Whether `p` has the plugin `id`, which brings no other one to know of, where `at`
    /// is; `None` when that is not known.
    pub(super) fn applied_before(&self, p: &Project, id: &str, at: &Mark<'_>) -> Option<bool> {
        // One that waits for another one in turn is not followed.
        let asked = self.asked_plugins.get();
        if asked >= MAX_ASKED {
            return None;
        }
        self.asked_plugins.set(asked + 1);
        let out = self.applied_by_then(p, id, at);
        self.asked_plugins.set(asked);
        out
    }

    fn applied_by_then(&self, p: &Project, id: &str, at: &Mark<'_>) -> Option<bool> {
        let mut out = Some(false);
        for &(run, use_at, brings) in self.plugin_uses(p, id).iter() {
            step(1);
            let mark = self.mark_in(p, run, use_at, None);
            match mark.and_then(|m| self.in_order(&m, at)) {
                Some(Ordering::Less) if brings => return Some(true),
                Some(Ordering::Equal | Ordering::Greater) => {}
                _ => out = None,
            }
        }
        out
    }

    /// Where the scripts apply the plugin `id` to `p`, or one that can bring it: the run
    /// and the token, for each that is certain, and whether it brings it for certain.
    fn plugin_uses(&self, p: &Project, id: &str) -> Rc<Vec<(usize, usize, bool)>> {
        let key = (p.root.clone(), p.path.clone(), p.script, id.to_string());
        if let Some(had) = self.plugin_uses.borrow().get(&key) {
            return Rc::clone(had);
        }
        let runs = self.runs_for(p);
        let mut out = Vec::new();
        for (n, r) in runs.all.iter().enumerate() {
            step(1);
            let f = self.scripts.get(r.script).map(|s| &s.facts);
            let (Some(f), Some(from)) = (f, self.run_of(p, r)) else {
                continue;
            };
            for u in f.uses.iter().filter(|u| r.has(u.at)) {
                step(1);
                let found = self.plugin_id(from, &u.named);
                // One that is not known can bring it.
                let known = found.as_deref().and_then(super::cond::brings);
                if known.is_none_or(|all| all.contains(&id))
                    && r.sure
                    && self.is_applied((from, r.script), u, p) == Some(true)
                {
                    out.push((n, u.at, known.is_some()));
                }
            }
        }
        let out = Rc::new(out);
        let kept = Rc::clone(&out);
        self.plugin_uses.borrow_mut().insert(key, kept);
        out
    }

    /// The place `m` in a convention script as one in the script that applies it.
    fn outside<'g>(&'g self, m: &Mark<'g>) -> Option<Mark<'g>> {
        let (run, at) = self.applied_at(m.from, m.top?)?;
        let mut out = self.mark_in(m.from, run, at, None)?;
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
    pub(super) fn in_order(&self, a: &Mark<'_>, b: &Mark<'_>) -> Option<Ordering> {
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
            let place = |m: &Mark<'_>| match m.when {
                When::Before => 0,
                When::Now => 1,
                _ => 2,
            };
            // A convention script can be applied in the turn of another project, before what
            // it has for the start of its own.
            let early = place(a) == 0 || place(b) == 0;
            if place(a) != place(b) {
                let known = !(early && a.top.is_some());
                return known.then_some(place(a).cmp(&place(b)));
            }
        }
        match self.turn_of(a.by, b.by) {
            Some(Ordering::Equal) => {}
            other => return other,
        }
        // One that runs once for each project of a block around both.
        let has = |a: &Mark<'_>, b: &Mark<'_>| {
            a.script == b.script && a.mixed.is_some_and(|(from, to)| from <= b.at && b.at < to)
        };
        if has(a, b) || has(b, a) {
            return None;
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

    /// Whether both places are in one loop that can run more than once.
    fn again(&self, a: &Mark<'_>, b: &Mark<'_>) -> bool {
        let f = self.scripts.get(a.script).map(|s| &s.facts);
        a.script == b.script && f.is_some_and(|f| f.lates.in_loop(a.at, b.at))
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
        // Those of `p`, and else those of the project whose script it is.
        for of in [p, runs] {
            let all = self.runs_for(of);
            let mut found = all.all.iter().enumerate().filter(|(_, r)| {
                step(1);
                let same = self.run_of(of, r).is_some_and(|q| is_same(q, runs));
                same && r.script == script && r.has(at)
            });
            let first = found.next();
            // A script that is run twice is in two places.
            let again = found.next().is_some();
            let mark = first.and_then(|(n, _)| self.mark_in(of, n, at, None));
            if let Some(mark) = mark {
                return Mark {
                    when: if again { When::Open } else { mark.when },
                    ..mark
                };
            }
        }
        let (when, at) = self.time_of(script, at, None);
        Mark {
            turn: match when {
                When::Its | When::Before => p,
                _ => runs,
            },
            by: runs,
            from: runs,
            top: (script != runs.script).then_some(script),
            when,
            run: None,
            of: p,
            script,
            mixed: self.mixed_at(script, at),
            at,
        }
    }

    /// The group or the version that `p` has at the end, or where the one
    /// that `until` names runs.
    pub(super) fn has_there(&self, p: &Project, part: Part, until: Option<Reader<'_>>) -> Has {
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
        // One that is made with others is asked for by each of these again: what it is
        // depends on the place, and on how deep it is asked for.
        let from = self.from.borrow().gives.as_ref() != Some(&p.path);
        let key = (deep > 0).then(|| HasOf {
            project: (p.root.clone(), p.path.clone(), p.script),
            part,
            until: until.map(|r| {
                let runs = (r.runs.root.clone(), r.runs.path.clone(), r.runs.script);
                (runs, r.script, r.at, r.other)
            }),
            other: from,
            deep,
        });
        if let Some(had) = key
            .as_ref()
            .and_then(|k| self.nested.borrow().get(k).cloned())
        {
            return had;
        }
        self.reads.set(left - 1 - n);
        self.deep.set(deep + 1);
        let out = self.has_in(p, part, &events, until);
        self.deep.set(deep);
        if let Some(key) = key {
            self.nested.borrow_mut().insert(key, out.clone());
        }
        out
    }

    fn has_in(&self, p: &Project, part: Part, events: &Events, until: Option<Reader<'_>>) -> Has {
        let runs = self.runs_for(p);
        let mark = |e: &Event| -> Option<(Mark<'_>, &Sets)> {
            let r = runs.all.get(e.run)?;
            let d = self.scripts.get(r.script)?.facts.sets.get(e.n)?;
            let m = self.mark_in(p, e.run, d.at, Some(d.when))?;
            Some((m.mixed_or(d.mixed), d))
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
        // The block for several around one that reads the project: what it gives that one is
        // there when it gets to the others.
        let mut begun = None;
        // The same block when it applies something: that has no place among what it does.
        let mut applied = None;
        let reader = until.map(|r| {
            let mark = self.mark_of(p, r.runs, r.script, r.at);
            let several = |s: &super::Script<'_>| s.facts.lates.several(r.at);
            let around = self.scripts.get(r.script).and_then(several);
            begun = around.filter(|_| for_other && mark.when == When::Now);
            // One that reads another project does so once for each of a block around it.
            match around.filter(|_| r.other) {
                Some((from, to, applies)) => {
                    applied = applies.then_some((from, to));
                    Mark {
                        mixed: Some((from, to)),
                        ..mark
                    }
                }
                None => mark,
            }
        });
        let mut all: Vec<(Mark<'_>, &Sets, bool, bool)> = Vec::new();
        for e in &events.all {
            let Some((m, d)) = mark(e) else { continue };
            let sure = match &reader {
                None => e.sure,
                Some(r)
                    if begun.is_some_and(|(from, to, _)| from <= m.at && m.at < to)
                        && (m.script == r.script && m.when == When::Now)
                        && first(d) =>
                {
                    e.sure
                }
                Some(r)
                    if applied.is_some_and(|to| self.is_applied_in(&runs, e.run, &m, r, to)) =>
                {
                    false
                }
                Some(r) => match self.in_order(&m, r) {
                    // The next time around it is before that.
                    Some(Ordering::Equal | Ordering::Greater) if self.again(&m, r) => false,
                    Some(Ordering::Less) => e.sure,
                    // What it gives another project, before this one or after it.
                    Some(Ordering::Equal) if for_other => e.sure && first(d),
                    Some(_) => continue,
                    None => false,
                },
            };
            all.push((m, d, sure, e.its));
        }
        // The last one that runs for certain, as far as the order is known: most others are
        // before that one, and are not compared with each other.
        let less = |a: &Mark<'_>, b: &Mark<'_>| self.in_order(a, b) == Some(Ordering::Less);
        let mut last = None;
        for x in all.iter().filter(|x| x.2) {
            if last.is_none_or(|l| less(l, &x.0)) {
                last = Some(&x.0);
            }
        }
        // What one that runs for certain comes after says nothing more.
        let counts = |m: &Mark<'_>| {
            let mut later = all.iter().filter(|x| x.2);
            !(last.is_some_and(|l| less(m, l)) || later.any(|x| less(m, &x.0)))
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

    /// Whether the place `m`, in the run number `run` of `runs`, is in a script or a plugin
    /// that the block `range` around the reader `r` applies, or can be.
    fn is_applied_in(
        &self,
        runs: &super::runs::Runs,
        run: usize,
        m: &Mark<'_>,
        r: &Mark<'_>,
        range: Range,
    ) -> bool {
        let inside = |at: usize| range.0 <= at && at < range.1;
        if m.script == r.script && m.top == r.top {
            return false;
        }
        if self.turn_of(m.by, r.by) != Some(Ordering::Equal) {
            return false;
        }
        // Where the plugin that it is of is applied.
        if m.top.is_some() && m.top != r.top {
            let places = self.around(m);
            let mut there = places.iter().filter(|x| x.script == r.script);
            return there.next().is_none_or(|x| inside(x.at));
        }
        // The part of the script in front of it ends where that is applied.
        let before = runs.all.get(..run).unwrap_or(&[]).iter().rev();
        let mut before = before.filter(|x| {
            step(1);
            x.script == r.script
        });
        before.next().is_none_or(|x| inside(x.end()))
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
            vague: false,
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
                    && self.convention_of(s, &id).is_none()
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

    /// Fill [`Gradle::turning`] and [`Gradle::renames`].
    pub(super) fn index_turns(&mut self) {
        let mut names: HashMap<String, Renames> = HashMap::new();
        for (root, all) in &self.renamed {
            let to = all.iter().map(|(new, old)| (old.clone(), new.clone()));
            let to: HashMap<String, String> = to.collect();
            step(to.len());
            let known = self.layout(root).into_iter().flat_map(Layout::sure_paths);
            let own = self.projects.iter().filter(|p| p.root == *root);
            let mut all = known.chain(own.map(|p| p.path.as_str()));
            let above = all.any(|p| {
                let mut up = p;
                while let Some((next, _)) = up.rsplit_once(':') {
                    step(1);
                    if to.contains_key(next) {
                        return true;
                    }
                    up = next;
                }
                false
            });
            names.insert(root.clone(), Renames { to, above });
        }
        self.renames = names;
        let mut turn_at: HashMap<usize, usize> = HashMap::new();
        let mut turns: HashMap<String, Vec<usize>> = HashMap::new();
        for (i, p) in self.projects.iter().enumerate() {
            step(1);
            turns.entry(p.root.clone()).or_default().push(i);
        }
        for all in turns.values_mut() {
            let path = |i: &usize| self.projects.get(*i).map_or("", |p| self.sorted_path(p));
            all.sort_by(|a, b| super::names::by_turn(path(a), path(b)));
            for (n, &i) in all.iter().enumerate() {
                turn_at.insert(i, n);
            }
        }
        self.turn_at = turn_at;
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
