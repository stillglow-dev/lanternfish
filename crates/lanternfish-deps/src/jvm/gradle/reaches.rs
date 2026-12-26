//! Which projects a script has something for, beside the one that it is run for.
//!
//! A build can have as many scripts with something for others as it has projects, and a
//! project asks for those that can say something of it. So they are kept by what they
//! are for ([`Givers`]): for the projects below the one that they are run for, for one
//! project by its path, or for any. A project looks at the ones of those above it, at
//! those that name it, and at the last kind, of which there is a limit that is said.

use std::collections::{HashMap, HashSet};

use super::{Excl, Gradle, On, Placed, Project, Spread, absolute};
use crate::work::step;

/// Most projects that a script names which are told apart.
const MAX_ONES: usize = 64;

/// Most scripts for any project that each one looks at. With more nothing is certain.
pub(in crate::jvm) const MAX_ANY: usize = 256;

/// For which projects a script has something, itself or by one that it applies.
#[derive(Debug, Clone, Default, PartialEq)]
pub(super) struct Reach {
    any: bool,
    /// Those below the one that it is run for.
    below: bool,
    /// These, by the paths in the script.
    ones: Vec<String>,
}

impl Reach {
    pub(super) fn add_any(&mut self) {
        self.any = true;
    }

    pub(super) fn add(&mut self, sp: &Spread) {
        let far = |e: &Excl| matches!(e, Excl::Outside { .. } | Excl::Unlike(_));
        match sp.only() {
            Some(path) => self.add_one(path),
            None if sp.of_root || sp.excl.iter().any(far) => self.any = true,
            None => self.below = true,
        }
    }

    pub(super) fn add_one(&mut self, path: &str) {
        step(self.ones.len());
        if self.any || self.ones.iter().any(|o| o == path) {
            return;
        }
        match self.ones.len() {
            0..MAX_ONES => self.ones.push(path.to_string()),
            _ => (self.any, self.ones) = (true, Vec::new()),
        }
    }

    pub(super) fn add_all(&mut self, to: &[Spread], unknown: bool) {
        self.any |= unknown;
        for sp in to {
            step(1);
            self.add(sp);
        }
    }

    pub(super) fn add_on(&mut self, on: &On) {
        match on {
            On::Own => {}
            On::Spread(sp) => self.add(sp),
            On::Project(path) => self.add_one(path),
            On::Others => self.any = true,
        }
    }

    /// Whether it can have something for the project `path`, whatever one it is run for
    /// that is not above that.
    pub(super) fn is_wide(&self, path: &str) -> bool {
        let is = |o: &String| path.ends_with(o.trim_start_matches(':'));
        self.any || self.ones.iter().any(is)
    }

    /// Whether `of` adds something.
    fn join(&mut self, of: &Reach) -> bool {
        let before = self.clone();
        self.any |= of.any;
        self.below |= of.below;
        for path in &of.ones {
            self.add_one(path);
        }
        *self != before
    }
}

/// Projects, each with a script that is run for it and has something for others.
#[derive(Debug, Default)]
pub(super) struct Givers {
    all: Vec<(usize, usize)>,
    any: Vec<(usize, usize)>,
    /// By the path of the project that the script is run for.
    below: HashMap<String, Vec<(usize, usize)>>,
    /// By the path of the project that it is for.
    ones: HashMap<String, Vec<(usize, usize)>>,
}

impl Gradle<'_> {
    /// Add the script `s`, which is run for the project `p` at the place `q`.
    pub(super) fn add_giver(&self, to: &mut Givers, (q, p): (usize, &Project), s: usize) {
        let Some(reach) = self.reaches.get(s) else {
            return;
        };
        to.all.push((q, s));
        // A path in the script need not be the one that the project has.
        let plain = self.renamed.get(&p.root).is_none_or(HashMap::is_empty);
        if reach.any || p.placed != Placed::Known || !(plain || reach.ones.is_empty()) {
            to.any.push((q, s));
            return;
        }
        if reach.below {
            to.below.entry(p.path.clone()).or_default().push((q, s));
        }
        for path in &reach.ones {
            step(1);
            to.ones.entry(absolute(p, path)).or_default().push((q, s));
        }
    }

    /// Those of `from` that can say something of `p`, and whether there are more.
    pub(super) fn givers_of(&self, from: &Givers, p: &Project) -> (Vec<(usize, usize)>, bool) {
        let known = p.placed == Placed::Known && p.names_read;
        let (mut out, over) = match known {
            true if from.any.len() <= MAX_ANY => (from.any.clone(), false),
            true => (Vec::new(), true),
            false if from.all.len() <= MAX_ANY => (from.all.clone(), false),
            false => (Vec::new(), true),
        };
        if known {
            out.extend(from.ones.get(&p.path).into_iter().flatten());
            for path in ups_of(&p.path) {
                step(1);
                out.extend(from.below.get(path).into_iter().flatten());
            }
        }
        step(out.len());
        out.sort_unstable();
        out.dedup();
        (out, over)
    }

    /// Whether `test` holds for a project above `p`, with a script or without one.
    pub(super) fn any_above(&self, p: &Project, test: impl Fn(&Project) -> bool) -> bool {
        let bare = self.bare_of(&p.root);
        ups_of(&p.path).skip(1).any(|path| {
            step(1);
            let own = self.by_path.get(&(p.root.clone(), path.to_string()));
            let own = own.and_then(|&q| self.projects.get(q));
            let at = bare.binary_search_by(|b| b.path.as_str().cmp(path));
            let bare = at.ok().and_then(|k| bare.get(k));
            own.or(bare).is_some_and(&test)
        })
    }

    /// Fill [`Gradle::reaches`]. `far`: the scripts with something for others.
    pub(super) fn index_reaches(&mut self, far: &HashSet<usize>) {
        let mut out: Vec<Reach> = vec![Reach::default(); self.scripts.len()];
        // By script: those that apply it for their own project.
        let mut by: Vec<Vec<usize>> = vec![Vec::new(); self.scripts.len()];
        for &s in far {
            let (Some(sc), Some(to)) = (self.scripts.get(s), out.get_mut(s)) else {
                continue;
            };
            let f = &sc.facts;
            let lists = [&f.pubs, &f.archives, &f.markers, &f.no_markers];
            for d in lists.into_iter().flatten() {
                to.add_all(&d.to, d.for_unknown);
            }
            for d in &f.sets {
                d.reach(to);
            }
            for u in &f.uses {
                step(1);
                to.add_on(&u.on);
                // One with something for others does that in the place of each.
                let named = match &u.named {
                    super::gradle_reach::Named::Id(id) => self.convention_of(s, id),
                    _ => None,
                };
                if named.is_some_and(|c| far.contains(&c)) {
                    to.add_any();
                }
            }
            let spreads = f.all_publishing.iter().map(|x| &x.0);
            let spreads = spreads.chain(f.all_applied_filters.iter().map(|x| &x.1));
            for sp in spreads {
                step(1);
                to.add(sp);
            }
            let own = self.places.of_script.contains_key(&s);
            let targets = self.places.froms.get(s).into_iter().flatten();
            for (a, t) in f.froms.iter().zip(targets) {
                a.reach(to);
                // One from the folder of a project, or one with something for others in the
                // place of each: that is not followed here.
                let near = a.is_near() && (a.is_away() || !own);
                let far_one = t.is_some_and(|t| far.contains(&t));
                if near || a.is_away() && far_one {
                    to.add_any();
                } else if let Some(all) = t.filter(|_| far_one).and_then(|t| by.get_mut(t)) {
                    all.push(s);
                }
            }
        }
        // What a script applies is run for the same project.
        let mut todo: Vec<usize> = far.iter().copied().collect();
        while let Some(t) = todo.pop() {
            let Some(of) = out.get(t).cloned() else {
                continue;
            };
            for &s in by.get(t).into_iter().flatten() {
                step(1 + of.ones.len());
                if out.get_mut(s).is_some_and(|to| to.join(&of)) {
                    todo.push(s);
                }
            }
        }
        self.reaches = out;
    }
}

/// The path of a project, and those of the projects above it.
pub(super) fn ups_of(path: &str) -> impl Iterator<Item = &str> {
    std::iter::successors(Some(path), |p| up_of(p))
}

/// The path of the project above the one at `path`.
pub(super) fn up_of(path: &str) -> Option<&str> {
    let (up, _) = path.rsplit_once(':').filter(|_| path != ":")?;
    Some(if up.is_empty() { ":" } else { up })
}
