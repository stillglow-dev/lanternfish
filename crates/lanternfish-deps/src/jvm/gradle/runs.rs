//! For which projects the scripts of a build are run.
//!
//! `apply from: x` runs the script `x` for the project that the statement is
//! for: that of the script, or each one of the block that it stands in
//! (`subprojects { apply from: x }`). What `x` declares is then of that project,
//! at the place of the statement; and `x` can apply others in turn.

use std::collections::HashSet;
use std::rc::Rc;

use super::cond::{Asked, Cond};
use super::places::is_control;
use super::rule::View;
use super::{
    Block, Gradle, Placed, Project, RUN_AS, Scanner, Spread, Targets, dirname, gradle_reach, join,
};
use crate::work::step;
use gradle_reach::Target;

/// Most scripts that are applied one by the other.
const MAX_DEEP: usize = 8;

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
}

impl Applies {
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
    /// The tokens of the part.
    lo: usize,
    hi: usize,
    /// It is run for certain.
    pub(super) sure: bool,
}

impl Run {
    /// Whether the word at `at` of the script is in the part.
    pub(super) fn has(&self, at: usize) -> bool {
        self.lo <= at && at < self.hi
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
fn runs_here(b: &Block) -> bool {
    const HERE: &[&str] = &[
        "<anon>",
        "afterEvaluate",
        "allprojects",
        "also",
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

impl Scanner<'_> {
    /// Keep the script `target` that the word `apply` at `at` applies.
    pub(super) fn applies_script(&mut self, at: usize, target: Target, blocks: &[Block]) {
        let v = View {
            toks: self.toks,
            m: self.m,
            kotlin: self.kotlin,
        };
        let first = v.chain_start(at);
        let to = self.applies(first, blocks).map(|(_, to)| to);
        let to = to.unwrap_or(Targets::Unknown);
        let mut conds = self.conds(at);
        // In the block of a task or the like it need not run.
        if !blocks.iter().all(runs_here) {
            self.f.conds.push(Cond::Open);
            conds.push(self.f.conds.len() - 1);
        }
        self.f.froms.push(Applies {
            at,
            target,
            for_unknown: matches!(to, Targets::Unknown),
            to: match to {
                Targets::These(all) => all,
                _ => Vec::new(),
            },
            conds,
        });
    }
}

impl Gradle<'_> {
    /// The project that `r` is run for, `p` being the one that is asked about.
    pub(super) fn run_of<'g>(&'g self, p: &'g Project, r: &Run) -> Option<&'g Project> {
        match r.from {
            ITSELF => Some(p),
            q => self.projects.get(q),
        }
    }

    /// The runs of scripts that can say something of `p`: its own, and those of
    /// other projects with something for others.
    pub(super) fn runs_for(&self, p: &Project) -> Rc<Runs> {
        let key = (p.root.clone(), p.path.clone(), p.script);
        if let Some(had) = self.runs.borrow().get(&key) {
            return Rc::clone(had);
        }
        let mut out = Runs::default();
        let given = self.publishers.get(&p.root).into_iter().flatten();
        // A block for others runs before the scripts of these.
        for &(q, s) in given {
            step(1);
            let Some(from) = self.projects.get(q) else {
                continue;
            };
            if !is_same(from, p) {
                let sure = !from.maybe.contains(&s);
                self.follow((from, q), s, sure, p, 0, &mut out);
            }
        }
        // The convention scripts run before the rest of the script.
        for &c in &p.conventions {
            self.follow((p, ITSELF), c, !p.maybe.contains(&c), p, 0, &mut out);
        }
        self.follow((p, ITSELF), p.script, true, p, 0, &mut out);
        let out = Rc::new(out);
        self.runs.borrow_mut().insert(key, Rc::clone(&out));
        out
    }

    /// Add the parts of the script `s`, which is run for `from`, and those of
    /// what it applies, as far as they can say something of `p`.
    fn follow(
        &self,
        (from, q): (&Project, usize),
        s: usize,
        sure: bool,
        p: &Project,
        deep: usize,
        out: &mut Runs,
    ) {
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
            lo,
            hi,
            sure,
        };
        let mut lo = 0usize;
        // Those that say nothing here are not looked at one by one.
        let some = self.asks.contains(&s);
        for (n, a) in f.froms.iter().enumerate().filter(|_| some) {
            step(1);
            let mut enter = |g: &Self, to: (&Project, usize), sure: bool, out: &mut Runs| {
                let of = Asked {
                    row: Some(to.0),
                    runs: from,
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
            // One with something for others does that in the place of each.
            let next = self.places.froms.get(s).and_then(|all| all.get(n));
            if next.is_some_and(|x| x.is_some_and(|x| self.far.contains(&x))) {
                for (i, x) in self.projects.iter().enumerate() {
                    step(1);
                    if x.root != p.root || is_same(x, p) {
                        continue;
                    }
                    if let Some(all) = hits(x) {
                        enter(self, (x, i), sure && all, out);
                    }
                }
            }
            if let Some(all) = hits(p) {
                enter(self, (p, ITSELF), sure && all, out);
            }
        }
        out.all.push(part(lo, usize::MAX));
    }

    /// The script that the `apply` number `n` of the script `s` runs for `to`: a
    /// path in a block for others is one from the folder of each of these.
    fn target_for(&self, s: usize, n: usize, a: &Applies, to: &Project) -> Option<usize> {
        let near = match &a.target {
            Target::Near(path) if a.is_away() && to.placed == Placed::Known => join(&to.dir, path),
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
            step(1 + f.pubs.len() + f.uses.len());
            !f.all_publishing.is_empty()
                || !f.all_applied_filters.is_empty()
                || f.pubs.iter().chain(&f.archives).any(away)
                || f.uses.iter().any(|u| !matches!(u.on, super::On::Own))
                || f.froms.iter().any(Applies::is_away)
        });
        let says = self.scripts.iter().map(|s| {
            let f = &s.facts;
            let lists = [f.pubs.is_empty(), f.archives.is_empty(), f.uses.is_empty()];
            let more = [f.applied.is_empty(), f.all_publishing.is_empty()];
            let flags = [
                f.publishing_block,
                f.pubs_unread,
                f.no_markers,
                f.group_away,
            ];
            lists.iter().chain(&more).any(|none| !none)
                || flags.contains(&true)
                || !f.markers.is_empty()
                || f.group.is_some()
                || f.all_group.is_some()
        });
        let (away, says): (Vec<bool>, Vec<bool>) = (away.collect(), says.collect());
        // A path in a block for others is one from the folder of each: any script
        // of that name can be meant.
        let mut named: std::collections::HashMap<&str, Vec<usize>> = Default::default();
        for (s, sc) in self.scripts.iter().enumerate() {
            step(1);
            named
                .entry(super::basename(&sc.file.path))
                .or_default()
                .push(s);
        }
        let near = |a: &Applies| -> bool {
            let Target::Near(path) = &a.target else {
                return false;
            };
            let all = named.get(super::basename(path)).into_iter().flatten();
            a.is_away() && all.take(MAX_DEEP).any(|s| says.get(*s) == Some(&true))
        };
        let all = self.scripts.iter().enumerate();
        let near = all.filter(|(_, s)| s.facts.froms.iter().any(near));
        let near: HashSet<usize> = near.map(|(s, _)| s).collect();
        let of = |own: Vec<bool>| -> HashSet<usize> {
            let all = super::given::or_applied(own, &self.places.applies);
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
        self.asks = asks.map(|(s, _)| s).chain(near).collect();
        (self.far, self.says) = (far, says);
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
