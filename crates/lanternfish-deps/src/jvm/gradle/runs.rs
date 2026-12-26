//! For which projects the scripts of a build are run.
//!
//! `apply from: x` runs the script `x` for the project that the statement is
//! for: that of the script, or each one of the block that it stands in
//! (`subprojects { apply from: x }`). What `x` declares is then of that project,
//! at the place of the statement; and `x` can apply others in turn.

use std::cmp::Ordering;
use std::collections::{HashMap, HashSet};
use std::rc::Rc;

use super::cond::{Asked, Cond};
use super::coords::When;
use super::places::is_control;
use super::reaches::Givers;
use super::rule::View;
use super::{
    Block, Gradle, Kind, On, Placed, Project, RUN_AS, Scanner, Spread, Targets, dirname,
    gradle_reach, join,
};
use crate::work::step;
use gradle_reach::{Named, Target};

/// Most scripts that are applied one by the other.
const MAX_DEEP: usize = 8;

/// Most uses of convention scripts in one script whose order is followed.
const MAX_USES: usize = 64;

/// Most runs of scripts that are kept for one project.
const MAX_RUNS: usize = 4_096;

/// A script that a script applies by its path.
#[derive(Debug, Clone)]
pub(super) struct Applies {
    /// The word `apply`.
    pub(super) at: usize,
    pub(super) target: Target,
    /// The projects that it is applied to; none: that of the script.
    pub(super) to: Vec<Spread>,
    for_unknown: bool,
    /// What it is behind, by the place in [`super::Facts::conds`].
    conds: Vec<usize>,
    /// It is run once for each of several other projects.
    mixed: bool,
}

impl Applies {
    /// Add the projects that it is for.
    pub(super) fn reach(&self, to: &mut super::reaches::Reach) {
        to.add_all(&self.to, self.for_unknown);
    }

    /// Whether the script is one from the folder of the project.
    pub(super) fn is_near(&self) -> bool {
        matches!(&self.target, Target::Near(_))
    }

    /// Whether it is for others than the project of the script.
    pub(super) fn is_away(&self) -> bool {
        !self.to.is_empty() || self.for_unknown
    }
}

/// Stands for the project that is asked about, in [`Run::from`].
const ITSELF: usize = usize::MAX;

/// A part of a script that is run for a project.
#[derive(Debug, Clone, Copy)]
pub(super) struct Run {
    /// The project that it is run for, by its place, or [`ITSELF`].
    from: usize,
    pub(super) script: usize,
    /// The convention script that is followed there, itself or by one that it
    /// applies.
    pub(super) top: Option<usize>,
    /// The project in whose turn it is run, by its place, or [`ITSELF`]: that of
    /// the script that applies it.
    by: usize,
    /// The tokens of the part.
    lo: usize,
    hi: usize,
    /// It is run for certain.
    pub(super) sure: bool,
    /// When it is run, when a block that runs later applies it, itself or by another
    /// one; then `turn` is the project with whose script that has to do.
    pub(super) late: When,
    pub(super) turn: usize,
}

/// How a script is run, for [`Gradle::follow`].
#[derive(Clone, Copy)]
struct How<'g> {
    /// The project that it is run for, and its place.
    from: &'g Project,
    q: usize,
    /// See [`Run`].
    top: Option<usize>,
    by: usize,
    late: When,
    turn: usize,
}

impl Run {
    /// Whether the word at `at` of the script is in the part.
    pub(super) fn has(&self, at: usize) -> bool {
        self.lo <= at && at < self.hi
    }

    /// Its first token.
    pub(super) fn start(&self) -> usize {
        self.lo
    }

    /// The token behind its last one: for all but the last part of a script, where that
    /// applies the next one.
    pub(super) fn end(&self) -> usize {
        self.hi
    }

    /// Whether it is run for the project itself that is asked about.
    pub(super) fn is_own(&self) -> bool {
        self.from == ITSELF
    }
}

/// The runs that can say something of one project, in their order.
#[derive(Debug, Default)]
pub(super) struct Runs {
    pub(super) all: Vec<Run>,
    /// There can be more of them.
    pub(super) over: bool,
    /// One is not run for it, by its condition.
    pub(super) held: bool,
}

/// The words of blocks that run at once, or for each project.
pub(super) fn runs_here(b: &Block) -> bool {
    const HERE: &[&str] = &[
        "<anon>",
        "afterEvaluate",
        "allprojects",
        "also",
        "beforeEvaluate",
        "buildscript",
        "configure",
        "each",
        "forEach",
        "let",
        "project",
        "projectsEvaluated",
        "subprojects",
        "withId",
        "withPlugin",
        "withType",
    ];
    is_control(&b.name) || HERE.contains(&b.name.as_str()) || RUN_AS.contains(&b.name.as_str())
}

/// See [`Scanner::whose_apply`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Whose {
    /// That of the script.
    Script,
    /// That of the script up to Gradle 8, and that of the block since Gradle 9.
    Either,
}

impl Scanner<'_> {
    /// For which project the bare word `apply` of Groovy at `at` is, when it can be
    /// another one than that of the blocks around it. A script has a method of that
    /// name, and in a closure of `afterEvaluate` or of a loop that is found first.
    pub(super) fn whose_apply(&self, at: usize, blocks: &[Block]) -> Option<Whose> {
        const PLAIN: &[&str] = &[
            "afterEvaluate",
            "beforeEvaluate",
            "each",
            "eachWithIndex",
            "forEach",
            "projectsEvaluated",
            "withId",
        ];
        const FOR_ONE: &[&str] = &[
            "allprojects",
            "configure",
            "project",
            "subprojects",
            "tap",
            "with",
            "withPlugin",
        ];
        let called = at.checked_sub(1).and_then(|k| self.toks.get(k));
        let bare = self.toks.get(at).is_some_and(|t| t.is_id("apply"));
        if self.kotlin || !bare || called.is_some_and(|t| t.is_p('.')) {
            return None;
        }
        let mut plain = false;
        for b in blocks.iter().rev() {
            step(1);
            let name = b.name.as_str();
            plain |= PLAIN.contains(&name);
            if FOR_ONE.contains(&name) {
                return plain.then_some(Whose::Either);
            }
        }
        plain.then_some(Whose::Script)
    }

    /// What is behind the `apply` of a publishing plugin that is for either project,
    /// in the same closure, is for the other one only when that has the plugin.
    pub(super) fn gate_for_plugin(&mut self, at: usize, named: &Named, blocks: &[Block]) {
        let Named::Id(id) = named else { return };
        if !super::PUBLISH_PLUGINS.contains(&id.as_str()) {
            return;
        }
        let end = blocks.iter().rev().find(|b| !is_control(&b.name));
        let end = end.and_then(|b| self.m.get(b.at)).copied();
        let of = self.applies(at, blocks).map(|(_, to)| to);
        if let (Some(end), Some(of)) = (end, of) {
            let plugin = id.clone();
            self.eithers.push(self.f.conds.len());
            self.gate(at + 1, end, Cond::Has { of, plugin });
        }
    }

    /// Whether the `apply` at `at` says for what it is: `apply from: x, to: subprojects`.
    pub(super) fn names_others(&self, at: usize) -> bool {
        let v = View {
            toks: self.toks,
            m: self.m,
            kotlin: self.kotlin,
        };
        let end = match v.pair(at + 1).filter(|&c| c > at) {
            Some(close) => close,
            None => {
                let near = self.toks.get(..at + super::MAX_HEAD_TOKS);
                super::logical_end(near.unwrap_or(self.toks), self.m, at, true)
            }
        };
        let mut k = at + 1;
        let mut deep = false;
        while k < end {
            step(1);
            // The next one has its own turn.
            if v.id(k, "apply") {
                return false;
            }
            // In the brackets of the call, and in no others.
            let inner = v.pair(k).filter(|&c| c > k && deep);
            deep = true;
            let gives = match self.kotlin {
                true => v.p(k + 1, '(') && v.begins(k),
                false => v.p(k + 1, ':') || v.p(k + 1, '(') || v.called(k),
            };
            // `mapOf("from" to x, "to" to y)`.
            let named = self.toks[k].kind == Kind::Str && self.toks[k].text == "to";
            if v.id(k, "to") && gives || named && v.id(k + 1, "to") {
                return true;
            }
            k = inner.unwrap_or(k) + 1;
        }
        false
    }

    /// Whether one of `blocks` is that of `project.apply { ... }` in Kotlin: what is
    /// applied in it is applied at its end, also by another `apply { ... }` there.
    fn waits_for_end(&self, blocks: &[Block]) -> bool {
        self.kotlin
            && blocks.iter().any(|b| {
                step(1);
                b.name == "apply" && self.held_apply(b).is_some()
            })
    }

    /// The word `apply` of the block `b` when that says what is applied to a project,
    /// and is not the function of Kotlin that runs a block as anything.
    pub(super) fn held_apply(&self, b: &Block) -> Option<usize> {
        let word =
            b.at.checked_sub(1)
                .filter(|&w| self.toks[w].is_id("apply"))?;
        let dot = word.checked_sub(1).filter(|&d| self.toks[d].is_p('.'));
        let of = dot.and_then(|d| d.checked_sub(1));
        let own = of.is_none_or(|k| self.toks[k].is_id("project") || self.toks[k].is_id("this"));
        (dot.is_none() || own).then_some(word)
    }

    /// Keep the script `target` that the word `apply` at `at` applies.
    pub(super) fn applies_script(&mut self, at: usize, target: Target, blocks: &[Block]) {
        let v = View {
            toks: self.toks,
            m: self.m,
            kotlin: self.kotlin,
        };
        let first = v.chain_start(at);
        let to = self.applies(first, blocks).map(|(_, to)| to);
        let to = to.filter(|_| !self.names_others(at));
        let to = to.unwrap_or(Targets::Unknown);
        let mut conds = self.conds(at);
        self.needs(blocks, &to, &mut conds);
        // In the block of a task or the like it need not run.
        if !blocks.iter().all(runs_here) {
            self.f.conds.push(Cond::Open);
            conds.push(self.f.conds.len() - 1);
        }
        if self.whose_apply(at, blocks) == Some(Whose::Either) {
            self.f.conds.push(Cond::Open);
            conds.push(self.f.conds.len() - 1);
            self.f.froms.push(Applies {
                at,
                target: target.clone(),
                for_unknown: false,
                to: Vec::new(),
                conds: conds.clone(),
                mixed: false,
            });
        }
        self.f.froms.push(Applies {
            at,
            target,
            for_unknown: matches!(to, Targets::Unknown),
            mixed: self.mixed_in(blocks, &to).is_some() || self.waits_for_end(blocks),
            to: match to {
                Targets::These(all) => all,
                _ => Vec::new(),
            },
            conds,
        });
    }
}

impl<'g> How<'g> {
    /// In the turn of the project itself.
    fn of(from: &'g Project, q: usize, top: Option<usize>) -> How<'g> {
        How {
            from,
            q,
            top,
            by: q,
            late: When::Now,
            turn: q,
        }
    }
}

impl Gradle<'_> {
    /// The project at the place `q`, `p` being the one that is asked about.
    pub(super) fn of_place<'g>(&'g self, p: &'g Project, q: usize) -> Option<&'g Project> {
        match q {
            ITSELF => Some(p),
            q => self.projects.get(q),
        }
    }

    /// The project that `r` is run for, `p` being the one that is asked about.
    pub(super) fn run_of<'g>(&'g self, p: &'g Project, r: &Run) -> Option<&'g Project> {
        self.of_place(p, r.from)
    }

    /// The project in whose turn `r` is run, `p` being the one that is asked about.
    pub(super) fn turn_in<'g>(&'g self, p: &'g Project, r: &Run) -> Option<&'g Project> {
        self.of_place(p, r.by)
    }

    /// The project in whose turn what is in the run `r` stands, when it runs in its
    /// place. Of a convention script it is not asked where it is applied.
    pub(super) fn turn_at<'g>(&'g self, p: &'g Project, r: &Run) -> Option<&'g Project> {
        let now = r.late == When::Now && r.top.is_none();
        self.turn_in(p, r).filter(|_| now)
    }

    /// The runs of scripts that can say something of `p`: its own, and those of
    /// other projects with something for others.
    pub(super) fn runs_for(&self, p: &Project) -> Rc<Runs> {
        let key = (p.root.clone(), p.path.clone(), p.script);
        if let Some(had) = self.runs.borrow().get(&key) {
            return Rc::clone(had);
        }
        let mut out = Runs::default();
        let given = self.publishers.get(&p.root);
        let (given, more) = given.map_or((Vec::new(), false), |g| self.givers_of(g, p));
        out.over |= more;
        // A block for others runs before the scripts of these.
        for (q, s) in given {
            step(1);
            let Some(from) = self.projects.get(q) else {
                continue;
            };
            if !is_same(from, p) {
                let sure = !from.maybe.contains(&s);
                let top = (s != from.script).then_some(s);
                self.follow(How::of(from, q, top), s, sure, p, 0, &mut out);
            }
        }
        let mut seen: HashSet<usize> = p.conventions.iter().copied().collect();
        self.add_conventions(p, 0, &mut seen, &mut out);
        let own = out.all.len();
        for &c in &p.conventions {
            let sure = !p.maybe.contains(&c);
            self.follow(How::of(p, ITSELF, Some(c)), c, sure, p, 0, &mut out);
        }
        self.follow(How::of(p, ITSELF, None), p.script, true, p, 0, &mut out);
        // Those of the scripts that its own applies by their path, and those at the end of
        // a longer row than its convention scripts are kept of.
        self.add_conventions(p, own, &mut seen, &mut out);
        let out = Rc::new(out);
        self.runs.borrow_mut().insert(key, Rc::clone(&out));
        out
    }

    /// Whether the plugin `u` of a script that is run for `from` is applied to `p`,
    /// and that for certain; `None` when it is not.
    pub(super) fn is_applied(
        &self,
        (from, s): (&Project, usize),
        u: &super::Applied,
        p: &Project,
    ) -> Option<bool> {
        let hits = |sp: &Spread| {
            let hit = self.excluded(from, p, sp).is_none();
            hit.then(|| !self.may_exclude(from, p, sp))
        };
        let (sure, to) = match &u.on {
            On::Own if is_same(from, p) => (true, Vec::new()),
            On::Own => return None,
            On::Spread(sp) => (hits(sp)?, vec![sp.clone()]),
            On::Project(path) => {
                let sp = Spread::one(path.clone());
                (hits(&sp)?, vec![sp])
            }
            On::Others => (false, Vec::new()),
        };
        let of = Asked {
            row: Some(p),
            runs: from,
            turn: None,
        };
        match self.holds(s, &u.conds, &to, of) {
            Some(false) => None,
            runs => Some(sure && runs == Some(true)),
        }
    }

    /// The uses of convention scripts in the part `r` of a script with `f`, which is
    /// run for `from`: each with the script.
    pub(super) fn uses_of<'g>(
        &'g self,
        from: &'g Project,
        r: &'g Run,
        f: &'g super::Facts,
    ) -> impl Iterator<Item = (&'g super::Applied, usize)> {
        let all = self.own_uses.get(r.script).into_iter().flatten();
        let all = all.filter_map(|&(n, c)| Some((f.uses.get(n)?, c)));
        let all = all.filter(|(u, _)| {
            step(1);
            r.has(u.at)
        });
        all.filter_map(|(u, c)| {
            let of = || self.convention_of(r.script, &self.plugin_id(from, &u.named)?);
            Some((u, c.or_else(of)?))
        })
    }

    /// Add the convention scripts that the runs of `out` from the one at `done` apply to
    /// `p` and that are not among `seen`, and those that these apply.
    fn add_conventions(
        &self,
        p: &Project,
        mut done: usize,
        seen: &mut HashSet<usize>,
        out: &mut Runs,
    ) {
        let mut others: HashSet<(usize, usize)> = HashSet::new();
        while done < out.all.len() {
            let mut found: Vec<(usize, bool)> = Vec::new();
            // Those that another project has by a script that it applies by its path.
            let mut away: Vec<(usize, usize, bool)> = Vec::new();
            let runs = out.all.get(done..).unwrap_or(&[]).to_vec();
            for r in &runs {
                step(1);
                out.over |= self.many_uses.contains(&r.script);
                let f = self.scripts.get(r.script).map(|s| &s.facts);
                let (Some(f), Some(from)) = (f, self.run_of(p, r)) else {
                    continue;
                };
                // One whose name is not known can be any of them.
                let uses = self.own_uses.get(r.script).into_iter().flatten();
                let uses = uses.filter(|(_, c)| c.is_none() && self.plugins_name);
                let uses = uses.filter_map(|&(n, _)| f.uses.get(n));
                out.over |= uses.filter(|u| r.has(u.at)).any(|u| {
                    step(1);
                    self.plugin_id(from, &u.named).is_none()
                        && self.is_applied((from, r.script), u, p).is_some()
                });
                for (u, c) in self.uses_of(from, r, f) {
                    // One with something for others does that for each that has it.
                    // Those that are not followed leave it open.
                    let own = matches!(u.on, On::Own);
                    // Its own project is seen to when it is one of its convention scripts.
                    let other = !is_same(from, p) && !from.conventions.contains(&c);
                    if own
                        && other
                        && self.far.contains(&c)
                        && let Some(sure) = self.is_applied((from, r.script), u, from)
                    {
                        away.push((r.from, c, sure && r.sure));
                    }
                    if !out.over && self.far.contains(&c) && !own {
                        let wide = self.reaches.get(c).is_some_and(|r| r.is_wide(&p.path));
                        out.over |= wide
                            || self.any_above(p, |x| {
                                !x.conventions.contains(&c)
                                    && self.is_applied((from, r.script), u, x).is_some()
                            });
                    }
                    if seen.contains(&c) {
                        continue;
                    }
                    let Some(sure) = self.is_applied((from, r.script), u, p) else {
                        continue;
                    };
                    let sure = sure && r.sure;
                    match found.iter_mut().find(|x| x.0 == c) {
                        Some(x) => x.1 |= sure,
                        None => found.push((c, sure)),
                    }
                }
            }
            done = out.all.len();
            for (q, c, sure) in away {
                if let Some(from) = self.projects.get(q).filter(|_| others.insert((q, c))) {
                    self.follow(How::of(from, q, Some(c)), c, sure, p, 0, out);
                }
            }
            for (c, sure) in found {
                seen.insert(c);
                self.follow(How::of(p, ITSELF, Some(c)), c, sure, p, 0, out);
            }
        }
    }

    /// Add the parts of the script `s`, which is run for `from`, and those of
    /// what it applies, as far as they can say something of `p`.
    fn follow(&self, how: How<'_>, s: usize, sure: bool, p: &Project, deep: usize, out: &mut Runs) {
        let How { from, q, .. } = how;
        let Some(f) = self.scripts.get(s).map(|s| &s.facts) else {
            return;
        };
        if q != ITSELF && !self.far.contains(&s) {
            return;
        }
        if deep > MAX_DEEP || out.all.len() >= MAX_RUNS {
            out.over = true;
            return;
        }
        let part = |lo, hi| Run {
            from: q,
            script: s,
            top: how.top,
            by: how.by,
            lo,
            hi,
            sure,
            late: how.late,
            turn: how.turn,
        };
        let here = how.late == When::Now && how.top.is_none();
        let mut lo = 0usize;
        // Those that say nothing here are not looked at one by one.
        let some = self.asks.contains(&s);
        for (n, a) in f.froms.iter().enumerate().filter(|_| some) {
            step(1);
            let mut enter = |g: &Self, to: (&Project, usize), sure: bool, out: &mut Runs| {
                let of = Asked {
                    row: Some(to.0),
                    runs: from,
                    turn: g.of_place(p, how.by).filter(|_| here),
                };
                let runs = g.holds(s, &a.conds, &a.to, of);
                let next = g.target_for(s, n, a, to.0);
                let next = next.filter(|x| runs != Some(false) && g.says.contains(x));
                out.held |= runs == Some(false) && is_same(to.0, p);
                let Some(next) = next else {
                    return;
                };
                if lo < a.at {
                    out.all.push(part(lo, a.at));
                    lo = a.at;
                }
                // What a function applies is not followed to where that is called.
                let (when, place) = g.time_of(s, a.at, None);
                // Nor is it said which time around a loop it is.
                let mixed = f.lates.is_mixed(a.at) || f.lates.is_looped(a.at) || a.mixed;
                let when = if place == a.at && !mixed {
                    when
                } else {
                    When::Open
                };
                let (late, turn) = match (how.late, when) {
                    (late, When::Now) => (late, how.turn),
                    (When::Now, When::Its) => (When::Script, to.1),
                    (When::Now, When::Before) => (when, to.1),
                    (When::Now, When::With(_, true)) => (when, to.1),
                    (When::Now, _) => (when, q),
                    _ => (When::Open, q),
                };
                let to = How {
                    from: to.0,
                    q: to.1,
                    late,
                    turn,
                    ..how
                };
                g.follow(to, next, sure && runs == Some(true), p, deep + 1, out);
            };
            if !a.is_away() {
                enter(self, (from, q), sure, out);
                continue;
            }
            // Whether it is for `x`, and that for certain.
            let hits = |x: &Project| -> Option<bool> {
                if a.for_unknown {
                    return Some(false);
                }
                let hit = a.to.iter();
                let hit = hit.filter(|sp| self.excluded(from, x, sp).is_none());
                let mut hit = hit.peekable();
                hit.peek()?;
                Some(hit.any(|sp| !self.may_exclude(from, x, sp)))
            };
            // One with something for others does that in the place of each, and these come
            // in the order in which Gradle goes over them.
            let next = self.places.froms.get(s).and_then(|all| all.get(n));
            let far = next.is_some_and(|x| x.is_some_and(|x| self.far.contains(&x)));
            let far = far || a.is_near() && !self.far.is_empty();
            let mut mine = hits(p);
            if far {
                let (mut all, more) = self.givers_of(&self.appliers_of(s, n, a, &p.root), p);
                out.over |= more;
                all.sort_by_key(|(i, _)| self.turn_at.get(i));
                for (i, _) in all {
                    step(1);
                    let Some(x) = self.projects.get(i).filter(|x| !is_same(x, p)) else {
                        continue;
                    };
                    let Some(all) = hits(x) else { continue };
                    let order = self.path_order(p, x);
                    out.over |= order.is_none();
                    if order.is_some_and(Ordering::is_le)
                        && let Some(all) = mine.take()
                    {
                        enter(self, (p, ITSELF), sure && all, out);
                    }
                    enter(self, (x, i), sure && all, out);
                }
                // One without a script here does it too, and is not followed.
                let (bare, more) = self.givers_of(&self.bare_applied(from, s, n, a), p);
                let all = self.bare_of(&p.root);
                let other = |i: &usize| all.get(*i).is_some_and(|b| b.path != p.path);
                out.over |= more || bare.iter().any(|(i, _)| other(i));
            }
            if let Some(all) = mine {
                enter(self, (p, ITSELF), sure && all, out);
            }
        }
        out.all.push(part(lo, usize::MAX));
    }

    /// Whether the `apply` number `n` of the script `s`, which is run for `from`, names a
    /// script from the folder of each project that it is for, and all these are here.
    pub(super) fn has_near(&self, from: &Project, s: usize, n: usize, a: &Applies) -> bool {
        let bare = self.bare_of(&from.root);
        let all = self.projects.iter().filter(|x| x.root == from.root);
        a.is_near()
            && !a.to.is_empty()
            && !a.for_unknown
            && all.chain(bare.iter()).all(|x| {
                step(1);
                let hit = a.to.iter().any(|sp| self.excluded(from, x, sp).is_none());
                !hit || self.target_for(s, n, a, x).is_some()
            })
    }

    /// The projects of the build `root` for which the `apply` number `n` of the script `s`
    /// would run one that has something for others.
    fn appliers_of(&self, s: usize, n: usize, a: &Applies, root: &str) -> Rc<Givers> {
        let key = (s, n, root.to_string());
        if let Some(had) = self.appliers.borrow().get(&key) {
            return Rc::clone(had);
        }
        let mut out = Givers::default();
        for (i, x) in self
            .projects
            .iter()
            .enumerate()
            .filter(|x| x.1.root == root)
        {
            step(1);
            let own = self.target_for(s, n, a, x);
            if let Some(own) = own.filter(|o| self.far.contains(o)) {
                self.add_giver(&mut out, (i, x), own);
            }
        }
        let out = Rc::new(out);
        self.appliers.borrow_mut().insert(key, Rc::clone(&out));
        out
    }

    /// The same for the projects without a script, when `s` is run for `from`: by their
    /// place in [`Self::bare_of`].
    fn bare_applied(&self, from: &Project, s: usize, n: usize, a: &Applies) -> Rc<Givers> {
        let key = (s, n, format!("{}\u{1}{}", from.root, from.path));
        if let Some(had) = self.bare_applied.borrow().get(&key) {
            return Rc::clone(had);
        }
        let mut out = Givers::default();
        for (i, x) in self.bare_of(&from.root).iter().enumerate() {
            step(1);
            let own = self.target_for(s, n, a, x);
            let hit = || a.to.iter().any(|sp| self.excluded(from, x, sp).is_none());
            if let Some(own) = own.filter(|o| self.far.contains(o))
                && (a.for_unknown || hit())
            {
                self.add_giver(&mut out, (i, x), own);
            }
        }
        let out = Rc::new(out);
        self.bare_applied.borrow_mut().insert(key, Rc::clone(&out));
        out
    }

    /// The script that the `apply` number `n` of the script `s` runs for `to`: a
    /// path is one from the folder of the project, also in a script of another
    /// folder.
    fn target_for(&self, s: usize, n: usize, a: &Applies, to: &Project) -> Option<usize> {
        let near = match &a.target {
            Target::Near(path) if to.placed == Placed::Known => join(&to.dir, path),
            _ => None,
        };
        let near = near.and_then(|p| self.places.script_at.get(&p).copied());
        near.or_else(|| *self.places.froms.get(s)?.get(n)?)
    }

    /// The scripts that are run for `p` itself, and those of others that can say
    /// something of it: the project, the script, and whether it is run for
    /// certain. Each once.
    pub(super) fn scripts_for<'g>(&'g self, p: &'g Project) -> Vec<(&'g Project, usize, bool)> {
        let runs = self.runs_for(p);
        let mut at: HashSet<(usize, usize, bool)> = HashSet::new();
        for r in &runs.all {
            step(1);
            at.insert((r.from, r.script, r.sure));
        }
        let mut seen: HashSet<(usize, usize)> = HashSet::new();
        let first = runs.all.iter().filter(|r| seen.insert((r.from, r.script)));
        first
            .filter_map(|r| {
                let sure = at.contains(&(r.from, r.script, true));
                Some((self.run_of(p, r)?, r.script, sure))
            })
            .collect()
    }

    /// Fill what [`Self::runs_for`] goes by: which scripts have something for
    /// other projects than the one that they are run for, themselves or by one
    /// that they apply; and which have anything about publications.
    pub(super) fn index_runs(&mut self) {
        let away = self.scripts.iter().map(|s| {
            let f = &s.facts;
            let away = |d: &super::pubs::Declared| !d.to.is_empty() || d.for_unknown;
            step(1 + f.pubs.len() + f.uses.len() + f.sets.len());
            !f.all_publishing.is_empty()
                || !f.all_applied_filters.is_empty()
                || f.pubs.iter().chain(&f.archives).any(away)
                || f.markers.iter().chain(&f.no_markers).any(away)
                || f.sets.iter().any(super::coords::Sets::is_away)
                || f.uses.iter().any(|u| !matches!(u.on, super::On::Own))
                || f.froms.iter().any(Applies::is_away)
        });
        let says = self.scripts.iter().map(|s| {
            let f = &s.facts;
            let lists = [f.pubs.is_empty(), f.archives.is_empty(), f.uses.is_empty()];
            let more = [f.applied.is_empty(), f.all_publishing.is_empty()];
            let flags = [f.publishing_block, f.pubs_over, f.sets_over];
            lists.iter().chain(&more).any(|none| !none)
                || flags.contains(&true)
                || !f.markers.is_empty()
                || !f.no_markers.is_empty()
                || !f.sets.is_empty()
                || !f.deps.is_empty()
        });
        let (away, says): (Vec<bool>, Vec<bool>) = (away.collect(), says.collect());
        // A path in a block for others is one from the folder of each: any script
        // of that name can be meant.
        let mut named: HashMap<&str, Vec<usize>> = HashMap::new();
        for (s, sc) in self.scripts.iter().enumerate() {
            step(1);
            named
                .entry(super::basename(&sc.file.path))
                .or_default()
                .push(s);
        }
        // Those that can be meant by a path, also by one of another apply: by its name.
        let mut speaks: HashMap<&str, bool> = HashMap::new();
        let mut near_all: HashSet<usize> = HashSet::new();
        for (i, s) in self.scripts.iter().enumerate() {
            // In a build script that is the folder of the script.
            let other = !self.places.of_script.contains_key(&i);
            for a in s.facts.froms.iter().filter(|a| other || a.is_away()) {
                step(1);
                let Target::Near(path) = &a.target else {
                    continue;
                };
                let name = super::basename(path);
                let some = speaks.entry(name).or_insert_with(|| {
                    let mut all = named.get(name).into_iter().flatten();
                    all.any(|s| {
                        step(1);
                        says.get(*s) == Some(&true)
                    })
                });
                if *some {
                    near_all.insert(i);
                }
            }
        }
        let near = near_all;
        // A script that is applied by its path has what its convention scripts have.
        let mut applies = self.places.applies.clone();
        let own_plugins: HashSet<usize> = self.conventions.scripts().collect();
        let own = own_plugins.iter().filter_map(|&s| self.scripts.get(s));
        self.plugins_name = own.into_iter().any(|s| {
            step(1);
            let f = &s.facts;
            let none = [
                f.sets.is_empty() && f.froms.is_empty(),
                f.pubs.is_empty() && f.archives.is_empty(),
                f.markers.is_empty() && f.no_markers.is_empty(),
                f.all_publishing.is_empty() && !f.publishing_block,
            ];
            none.contains(&false) || f.sets_over || f.pubs_over
        });
        for (s, to) in applies.iter_mut().enumerate() {
            let by_path = !self.places.of_script.contains_key(&s) && !own_plugins.contains(&s);
            let uses = self
                .scripts
                .get(s)
                .filter(|_| by_path && !own_plugins.is_empty());
            for u in uses.into_iter().flat_map(|s| &s.facts.uses) {
                step(1);
                if let gradle_reach::Named::Id(id) = &u.named {
                    to.extend(self.convention_of(s, id));
                }
            }
        }
        let of = |own: Vec<bool>| -> HashSet<usize> {
            let all = super::given::or_applied(own, &applies);
            let all = all.into_iter().enumerate().filter(|(_, is)| *is);
            all.map(|(s, _)| s).collect()
        };
        let (far, says) = (of(away), of(says));
        let next = self.places.froms.iter().enumerate();
        let asks = next.filter(|(_, all)| {
            let mut all = all.iter().flatten();
            all.any(|x| {
                step(1);
                says.contains(x)
            })
        });
        self.asks = asks.map(|(s, _)| s).chain(near.iter().copied()).collect();
        self.index_reaches(&far);
        (self.far, self.says) = (far, says);
        let own = self.scripts.iter().enumerate().map(|(s, sc)| {
            let uses = sc.facts.uses.iter().enumerate().filter(|(_, u)| {
                step(1);
                match &u.named {
                    gradle_reach::Named::Id(id) => {
                        let c = self.convention_of(s, id);
                        c.is_some_and(|c| self.says.contains(&c))
                    }
                    gradle_reach::Named::Alias(..) | gradle_reach::Named::Computed => {
                        !self.conventions.is_empty()
                    }
                    // The class that Gradle makes of `a.b-c.gradle`: `ABCPlugin`.
                    gradle_reach::Named::Class(name) => {
                        let own = name.strip_suffix("Plugin").map(super::loose);
                        own.is_some_and(|own| self.conventions.has_class(&own))
                    }
                }
            });
            // One that is there again does nothing more.
            let mut seen: HashSet<String> = HashSet::new();
            let uses = uses.filter(|(_, u)| {
                let (when, place) = self.time_of(s, u.at, None);
                let when = (when, (place != u.at).then_some(place));
                let key = format!("{when:?} {:?} {:?} {:?}", u.named, u.on, u.conds);
                step(key.len() / 16);
                seen.insert(key)
            });
            let uses = uses.map(|(n, u)| match &u.named {
                gradle_reach::Named::Id(id) => (n, self.convention_of(s, id)),
                _ => (n, None),
            });
            uses.take(MAX_USES + 1).collect()
        });
        let own: Vec<Vec<(usize, Option<usize>)>> = own.collect();
        let many = own.iter().enumerate().filter(|(_, n)| n.len() > MAX_USES);
        self.many_uses = many.map(|(s, _)| s).collect();
        self.own_uses = own;
    }

    /// Note the projects for which a script is run by its path that has dependencies for
    /// them, whatever applies it.
    pub(super) fn note_applied(&mut self, out: &mut super::Out<'_>) {
        let mut plugins: HashSet<usize> = self.script_plugins.values().copied().collect();
        // The rows of a convention script are there for those that are known to have it.
        let own: HashSet<usize> = self.conventions.scripts().collect();
        plugins.extend(&own);
        let of = |s: usize| self.scripts.get(s).map_or(&[][..], |s| &s.facts.deps);
        // By script: whether it has some for its own project, and those for others.
        let some = plugins.iter().map(|&s| {
            step(1 + of(s).len());
            let own = of(s).iter().any(|d| d.to.is_empty());
            let away: Vec<usize> = (0..of(s).len())
                .filter(|&n| !of(s)[n].to.is_empty())
                .collect();
            (s, (own, away))
        });
        let some: HashMap<usize, (bool, Vec<usize>)> = some.collect();
        let any = some.values().any(|(own, away)| *own || !away.is_empty());
        let mut found = Vec::new();
        for p in self.projects.iter().filter(|_| any) {
            if self.noted.contains(&p.script) {
                continue;
            }
            let runs = self.runs_for(p);
            let has = |r: &Run| {
                step(1);
                let (Some((its, away)), Some(from)) = (some.get(&r.script), self.run_of(p, r))
                else {
                    return false;
                };
                if own.contains(&r.script) && from.conventions.contains(&r.script) {
                    return false;
                }
                let hits = |n: &usize| {
                    step(1);
                    let d = &of(r.script)[*n];
                    let hit = |sp: &Spread| self.excluded(from, p, sp).is_none();
                    d.for_unknown || d.to.iter().any(hit)
                };
                *its && r.is_own() || away.iter().any(hits)
            };
            if runs.over || runs.all.iter().any(has) {
                found.push(p.script);
            }
        }
        for s in found {
            if let Some(sc) = self.scripts.get(s).filter(|_| self.misses.insert(s)) {
                out.diag(
                    sc.file.at(None),
                    crate::model::Severity::Info,
                    crate::model::DiagCode::UnevaluatedExpression,
                    crate::model::not_in_full::APPLIED.into(),
                );
            }
        }
    }

    /// The scripts that the script `s` applies, for [`super::given::Places::froms`].
    pub(super) fn scripts_applied(
        &self,
        at: &std::collections::HashMap<&str, usize>,
        s: usize,
    ) -> Vec<Option<usize>> {
        let Some(sc) = self.scripts.get(s) else {
            return Vec::new();
        };
        let dir = dirname(&sc.file.path);
        let root = self.build_root(dir);
        let all = sc.facts.froms.iter();
        all.map(|a| super::given::target_of(at, dir, &root, &a.target))
            .collect()
    }
}

/// Whether both are the same project of the same build.
pub(super) fn is_same(a: &Project, b: &Project) -> bool {
    a.root == b.root && a.path == b.path && a.script == b.script
}
