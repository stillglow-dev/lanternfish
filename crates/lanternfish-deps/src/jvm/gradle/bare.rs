//! What only projects without a script here use.
//!
//! A block for others (`configure(subprojects.findAll { it.name == 'a' }) { ... }`)
//! can be for projects of which none has a script, and so no module. The rows are
//! then in the module of the script with the block: they are not lost, and are
//! certain when such a project has them for certain. When it is not known which
//! projects there are, one of them may have it, and the row says so.

use std::collections::{HashMap, HashSet};

use super::cond::Asked;
use super::runs::is_same;
use super::{Below, Gradle, Kind, Layout, Names, Project, RawGradleDep, Reached, idents_of};
use crate::work::step;

/// Most questions whether a project has a declaration, for all of them together.
/// Behind it a row is not certain.
const MAX_ASKED: usize = 2_000_000;

/// The row of a declaration that a project without a script has.
#[derive(Debug, Clone, Copy)]
pub(super) struct Row {
    pub(super) script: usize,
    /// The declaration in it.
    pub(super) n: usize,
    /// The one project that has it, by its place in [`Gradle::bare_of`].
    pub(super) of: Option<usize>,
    pub(super) sure: bool,
}

/// The projects without a script that have a declaration.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Found {
    None,
    One { of: usize, sure: bool },
    Several { sure: bool },
}

impl Found {
    fn add(self, of: usize, sure: bool) -> Found {
        match self {
            Found::None => Found::One { of, sure },
            Found::One { sure: s, .. } | Found::Several { sure: s } => {
                Found::Several { sure: s || sure }
            }
        }
    }
}

/// Whether the declaration has something of the project that it is for in it:
/// `implementation "g:x:${project.version}"`.
fn is_of_each(d: &RawGradleDep) -> bool {
    const OWN: &[&str] = &["group", "name", "path", "project", "version"];
    if matches!(d.names, Names::Script) {
        return false;
    }
    d.args.iter().any(|a| {
        step(a.len());
        a.iter().enumerate().any(|(i, t)| match t.kind {
            Kind::Str => {
                let of_root = t.text.contains("rootProject");
                let own = |w: &str| OWN.contains(&w);
                t.text.contains('$') && !of_root && idents_of(&t.text).any(own)
            }
            // `version: x` is a key.
            Kind::Ident => {
                let key = a.get(i + 1).is_some_and(|n| n.is_p(':') || n.is_p('='));
                !key && OWN.contains(&t.text.as_str())
            }
            _ => false,
        })
    })
}

impl Gradle<'_> {
    /// Whether the declaration `d` of the script `k`, which is run for `from`, is
    /// one of `p`: `None` when it is not known.
    fn has_row(&self, from: &Project, k: usize, d: &RawGradleDep, p: &Project) -> Option<bool> {
        step(1);
        let hits = |sp: &&super::Spread| self.excluded(from, p, sp).is_none();
        let mut hit = d.to.iter().filter(hits).peekable();
        if hit.peek().is_none() {
            return Some(false);
        }
        let sure = hit.any(|sp| !self.may_exclude(from, p, sp));
        let of = Asked {
            row: Some(p),
            runs: from,
            turn: None,
        };
        match self.runs(k, d, of) {
            Some(true) if !sure => None,
            runs => runs,
        }
    }

    /// Whether [`Gradle::bare_of`] has every project of the build `root` that has
    /// no script.
    fn knows_all(&self, root: &str) -> bool {
        self.layout(root).is_none_or(Layout::names_all) && !self.has_more_bare(root)
    }
}

impl Reached {
    /// Fill [`Reached::bare`].
    pub(super) fn add_bare(&mut self, g: &Gradle<'_>, all: &Below) {
        let mut left = MAX_ASKED;
        let roots: HashSet<&str> = g.projects.iter().map(|p| &p.root[..]).collect();
        let ones: Vec<_> = roots.into_iter().map(|r| (r, g.bare_of(r))).collect();
        // By build: the projects, so that those below one are found at once.
        let mut by_path: HashMap<&str, Vec<(String, usize, &Project)>> = HashMap::new();
        for (root, bare) in &ones {
            let bare = bare.iter().enumerate();
            let mut of: Vec<_> = bare
                .map(|(i, p)| (Below::key(root, &p.path), i, p))
                .collect();
            step(of.len());
            of.sort_by(|a, b| a.0.cmp(&b.0));
            by_path.insert(root, of);
        }
        for (q, p) in g.projects.iter().enumerate() {
            if p.module.is_none() {
                continue;
            }
            let sorted = by_path.get(&p.root[..]).map_or(&[][..], Vec::as_slice);
            let whole = g.knows_all(&p.root);
            if sorted.is_empty() && whole {
                continue;
            }
            for k in std::iter::once(p.script).chain(p.conventions.iter().copied()) {
                let deps = g.scripts.get(k).map_or(&[][..], |s| &s.facts.deps);
                // Of the declarations of one block the answer is the same.
                let mut last: Option<(&RawGradleDep, Option<Found>)> = None;
                for (n, d) in deps.iter().enumerate() {
                    step(1);
                    let one = |sp: &super::Spread| sp.only().is_some() || sp.template().is_some();
                    if d.to.is_empty() || d.for_unknown || d.to.iter().any(one) {
                        continue;
                    }
                    let found = match last {
                        Some((l, found)) if l.to == d.to && l.conds == d.conds => found,
                        _ => self.look(g, (p, k, d), all, sorted, whole, &mut left),
                    };
                    last = Some((d, found));
                    let (of, sure) = match found {
                        None | Some(Found::None) => continue,
                        Some(Found::One { of, sure }) => (Some(of), sure),
                        Some(Found::Several { sure }) => (None, sure),
                    };
                    let sure = sure && !self.is_idle(q, k, n, d) && !p.maybe.contains(&k);
                    self.is_bare.insert((q, k, n));
                    let rows = self.bare.entry(q).or_default();
                    rows.push(Row {
                        script: k,
                        n,
                        of,
                        sure,
                    });
                }
            }
        }
        self.add_applied(g);
    }

    /// The projects without a script that have the declaration `d`; `None` when one
    /// with a script has it, or may have it, or when none has it.
    fn look(
        &self,
        g: &Gradle<'_>,
        (p, k, d): (&Project, usize, &RawGradleDep),
        all: &Below,
        bare: &[(String, usize, &Project)],
        whole: bool,
        left: &mut usize,
    ) -> Option<Found> {
        let mut found = Found::None;
        let mut looked: HashSet<usize> = HashSet::new();
        for sp in &d.to {
            let base = sp.base(p);
            let base = g.path_before(p, &base);
            let own = Below::key(&p.root, base);
            let next = format!("{own}\u{1}");
            let from = bare.partition_point(|(k, ..)| *k < own);
            let near = bare.get(from..).unwrap_or(&[]).iter();
            for (_, of, r) in near.take_while(|(k, ..)| *k == own || k.starts_with(&next)) {
                if *left == 0 {
                    return Some(Found::Several { sure: false });
                }
                *left -= 1;
                if !looked.insert(*of) {
                    continue;
                }
                match g.has_row(p, k, d, r) {
                    Some(false) => {}
                    has => found = found.add(*of, has == Some(true)),
                }
            }
        }
        if found == Found::None && whole {
            return None;
        }
        // One with a script has the row then, unless it is another one there.
        let has = |sp: &super::Spread| {
            let base = sp.base(p);
            let base = g.path_before(p, &base);
            all.any(g, &p.root, base, |r| {
                r.module.is_some() && g.has_row(p, k, d, r) != Some(false)
            })
        };
        if d.to.iter().any(has) && !(whole && is_of_each(d)) || all.looks.get() == 0 {
            return None;
        }
        match found {
            Found::None if !whole => Some(Found::Several { sure: false }),
            Found::None => None,
            found => Some(found),
        }
    }

    /// The rows of the scripts that are applied to projects without one, and to no
    /// other: `subprojects { if (name == 'a') { apply from: "x.gradle" } }`.
    fn add_applied(&mut self, g: &Gradle<'_>) {
        let mut had: HashSet<(&str, usize)> = HashSet::new();
        for p in g.projects.iter().filter(|p| p.module.is_some()) {
            step(1 + p.conventions.len());
            had.insert((&p.root, p.script));
            had.extend(p.conventions.iter().map(|&c| (p.root.as_str(), c)));
        }
        let roots: std::collections::BTreeSet<&str> =
            g.projects.iter().map(|p| &p.root[..]).collect();
        for root in roots {
            let Some(q) = g.root_of.get(root).copied() else {
                continue;
            };
            if g.projects.get(q).is_none_or(|p| p.module.is_none()) {
                continue;
            }
            let bare = g.bare_of(root);
            // By script: the projects that it is run for.
            let mut runs: std::collections::BTreeMap<usize, Found> = Default::default();
            for (of, p) in bare.iter().enumerate() {
                for (from, s, sure) in g.scripts_for(p) {
                    step(1);
                    if is_same(from, p) && !had.contains(&(root, s)) {
                        let found = runs.entry(s).or_insert(Found::None);
                        *found = found.add(of, sure);
                    }
                }
            }
            for (script, found) in runs {
                let deps = g.scripts.get(script).map_or(&[][..], |s| &s.facts.deps);
                for (n, d) in deps.iter().enumerate().filter(|(_, d)| d.to.is_empty()) {
                    step(1);
                    let (of, sure) = match found {
                        Found::None => continue,
                        Found::One { of, sure } => (Some(of), sure),
                        Found::Several { sure } => (None, sure),
                    };
                    let runs = match of.and_then(|of| bare.get(of)) {
                        Some(p) => {
                            let of = Asked {
                                row: Some(p),
                                runs: p,
                                turn: None,
                            };
                            g.runs(script, d, of)
                        }
                        None if d.conds.is_empty() => Some(true),
                        None => None,
                    };
                    if runs == Some(false) {
                        continue;
                    }
                    let sure = sure && runs == Some(true) && !d.for_unknown;
                    self.bare.entry(q).or_default().push(Row {
                        script,
                        n,
                        of,
                        sure,
                    });
                }
            }
        }
    }
}
