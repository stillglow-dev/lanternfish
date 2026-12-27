//! Which value a name has for a project.
//!
//! Gradle looks a name up in the script, then in the extra properties of the
//! project, then in those of its parents. The properties of the
//! `gradle.properties` of the project's own folder and of the root are among
//! the extra properties of every project from the start, so they come before
//! what a parent sets.
//!
//! This order is followed here ([`Gradle::find`]). A value is certain when the
//! nearest place that has one gives it whatever happens, before it is used.
//! Otherwise the places behind it count too, and all must agree. A script
//! that sets names which it does not say makes every name of its project
//! uncertain, and so does a value that another project's script gives.

use std::collections::{BTreeSet, HashMap, HashSet};
use std::rc::Rc;

use super::values::{EACH, Values, first_word, merge};
use super::{
    At, Gradle, Kind, Placed, Project, ScriptKind, Tok, Val, basename, dirname, gradle_reach, join,
    lex, logic_dir, script_kind,
};
use crate::work::step;
use gradle_reach::Target;

/// Most names of applied scripts that are kept for the scripts that apply
/// them, over a whole build. Behind it, every name is uncertain.
pub(in crate::jvm) const MAX_GIVEN: usize = 200_000;

/// What one script gives a name.
#[derive(Debug, Clone, PartialEq)]
struct Var {
    /// The script that does it.
    by: usize,
    /// `None` when the value was not seen.
    whole: Option<Val>,
    /// Those of a map, by their names.
    members: HashMap<String, Val>,
    /// It has one value there.
    sure: bool,
    /// It need not be given.
    maybe: bool,
    /// It is used before.
    late: bool,
}

/// Most scripts that a script applies which are looked at one by one for each
/// name that is used.
const MAX_VIA: usize = 8;

/// What a script and those it applies leave in the properties of a project.
#[derive(Debug, Default)]
struct Given {
    vars: HashMap<String, Var>,
    /// The scripts it applies whose names are not among `vars`, and whether
    /// that need not run. Only for a script that nothing applies.
    via: Vec<(usize, bool)>,
    /// It also sets names that are not known.
    opaque: bool,
}

/// What the scripts of a build do in projects of others.
#[derive(Debug, Default)]
struct Away {
    names: HashMap<String, Option<String>>,
    copied: HashSet<String>,
    opaque: bool,
    /// Build logic has projects evaluated in an order of its own.
    turns: bool,
    /// See [`Values::jumps`].
    jumps: bool,
}

/// The builds whose projects a script can reach; `None`: any.
type Builds = BTreeSet<Option<String>>;

/// Add the builds that each script reaches by the scripts that apply it: a
/// script does what it does in the build of the project that applies it.
fn reached(own: Vec<Builds>, applies: &[Vec<usize>]) -> Vec<Builds> {
    let mut all = own;
    let mut todo: Vec<usize> = (0..all.len()).collect();
    while let Some(i) = todo.pop() {
        let Some(from) = all.get(i).cloned() else {
            continue;
        };
        for &t in applies.get(i).into_iter().flatten() {
            step(1 + from.len());
            let Some(of) = all.get_mut(t).filter(|of| !of.is_superset(&from)) else {
                continue;
            };
            // Any build stands for all, so none is added to that.
            if of.contains(&None) {
                continue;
            }
            of.extend(from.iter().cloned());
            if of.len() > super::layout::MAX_BUILDS || of.contains(&None) {
                *of = BTreeSet::from([None]);
            }
            todo.push(t);
        }
    }
    all
}

/// By script: whether `own` holds for it or for one that it applies, itself
/// or through others.
pub(super) fn or_applied(mut own: Vec<bool>, applies: &[Vec<usize>]) -> Vec<bool> {
    own.resize(own.len().max(applies.len()), false);
    let mut by: Vec<Vec<usize>> = vec![Vec::new(); own.len()];
    for (i, to) in applies.iter().enumerate() {
        for &t in to {
            step(1);
            if let Some(b) = by.get_mut(t) {
                b.push(i);
            }
        }
    }
    let mut all = own;
    let mut todo: Vec<usize> = (0..all.len()).filter(|&i| all[i]).collect();
    while let Some(t) = todo.pop() {
        for &i in by.get(t).into_iter().flatten() {
            step(1);
            if let Some(of) = all.get_mut(i).filter(|of| !**of) {
                *of = true;
                todo.push(i);
            }
        }
    }
    all
}

/// The places that give names a value.
#[derive(Default)]
pub(super) struct Places {
    /// By script.
    given: Vec<Rc<Given>>,
    /// By build root; `None`: by build logic, for every build.
    away: HashMap<Option<String>, Away>,
    /// By script: those it applies by path.
    pub(super) applies: Vec<Vec<usize>>,
    /// By script: the script of each of [`super::Facts::froms`], when it is here.
    pub(super) froms: Vec<Vec<Option<usize>>>,
    /// The scripts by path.
    pub(super) script_at: HashMap<String, usize>,
    /// By name: the convention scripts that give it a value.
    conventions: HashMap<String, HashSet<usize>>,
    /// The convention scripts that set names which are not known.
    opaque: HashSet<usize>,
    /// By script: which of the names in [`EACH`] the scripts give a value
    /// that it applies, itself or through others; for one that is applied,
    /// with its own.
    each: Vec<[bool; EACH.len()]>,
    /// By build root with projects whose path is not known: what the scripts
    /// and property files of its projects give, save those of the root.
    strays: HashMap<String, Strays>,
    /// The same for all builds together: a folder that is not known can be
    /// one of another build.
    all: Strays,
    /// By build script: its project.
    pub(super) of_script: HashMap<usize, usize>,
    /// By script: whether one that it applies has other projects evaluated.
    turned: Vec<bool>,
    /// The convention scripts that do, themselves or by one they apply.
    turning: HashSet<usize>,
}

/// What any project of a build may give those below it.
#[derive(Default)]
struct Strays {
    /// By name: the folders of the projects that give it, [`MAX_STRAYS`] at
    /// most.
    names: HashMap<String, Vec<String>>,
    /// The same for the projects that set names which are not known.
    opaque: Vec<String>,
}

/// Stands for the script of a project that has none, see [`Gradle::below`].
pub(super) const NO_SCRIPT: usize = usize::MAX;

/// Two folders, that of the project and that of its root, are left out when
/// they are asked for.
const MAX_STRAYS: usize = 3;

/// Add `dir` to the first few of `all`.
fn add_stray(all: &mut Vec<String>, dir: &str) {
    step(1);
    if all.len() < MAX_STRAYS && !all.iter().any(|d| d == dir) {
        all.push(dir.to_string());
    }
}

impl Strays {
    fn add(&mut self, name: &str, dir: &str) {
        match self.names.get_mut(name) {
            Some(all) => add_stray(all, dir),
            None => {
                step(1);
                self.names.insert(name.to_string(), vec![dir.to_string()]);
            }
        }
    }
}

/// Fill [`Places::each`] from what each script gives itself. A script changes
/// once for each name at most.
fn each_applied(own: Vec<[bool; EACH.len()]>, applies: &[Vec<usize>]) -> Vec<[bool; EACH.len()]> {
    let mut by: Vec<Vec<usize>> = vec![Vec::new(); own.len()];
    for (i, to) in applies.iter().enumerate() {
        for &t in to {
            step(1);
            if let Some(b) = by.get_mut(t) {
                b.push(i);
            }
        }
    }
    let mut all = own;
    let mut todo: Vec<usize> = (0..all.len()).collect();
    while let Some(t) = todo.pop() {
        let Some(&has) = all.get(t) else { continue };
        for &i in by.get(t).into_iter().flatten() {
            step(1);
            let Some(of) = all.get_mut(i) else { continue };
            let more = std::array::from_fn(|k| of[k] || has[k]);
            if *of != more {
                *of = more;
                todo.push(i);
            }
        }
    }
    all
}

/// How a name is written.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum How {
    /// `x`: also a variable of the script.
    Name,
    /// `project.x`, `property("x")`.
    Property,
    /// `ext.x`: not one of a parent.
    Own,
    /// `providers.gradleProperty("x")`.
    Gradle,
}

/// Whose property it is.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Whose {
    Mine,
    /// `this.x`: in Groovy the script, whatever project the block around is
    /// for.
    This,
    Root,
    Parent,
    /// `project(":x")`.
    At(String),
}

/// One use of a name.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Use {
    whose: Whose,
    how: How,
    name: String,
    /// It says what stands in when there is none.
    other: bool,
}

/// Where a value is used.
#[derive(Clone, Copy)]
pub(super) struct Here<'p> {
    /// The project whose code it is.
    project: &'p Project,
    /// The one that the script is run for. A block in it can be for another.
    runs: &'p Project,
    /// The script that has the code.
    script: usize,
    /// Not in the value of another variable.
    top: bool,
    /// The first token of the declaration there, when it is known.
    at: Option<usize>,
}

impl Here<'_> {
    pub(super) fn script(&self) -> usize {
        self.script
    }
}

/// What a name has.
enum Got<'g> {
    /// A value that a script gives, and the place it is made in.
    Val(&'g Val, Here<'g>),
    /// The property `name` of the value there: `v.x` with `v = rootProject.v`.
    Of(String, Here<'g>),
    /// Of a property file.
    Text(&'g str),
    /// One that was worked out.
    Own(String),
    /// One that was not seen.
    Unknown,
}

impl Got<'_> {
    /// The string, when it is a plain one.
    fn plain(&self) -> Option<&str> {
        match self {
            Got::Val(Val::Lit { text, interp }, _) => {
                (!(*interp && text.contains('$'))).then_some(text)
            }
            Got::Text(t) => Some(t),
            Got::Own(t) => Some(t.as_str()),
            _ => None,
        }
    }

    /// Whether both are the same value whatever happens.
    fn agrees(&self, with: &Got<'_>) -> bool {
        match (self.plain(), with.plain()) {
            (Some(a), Some(b)) => a == b,
            (None, None) => match (self, with) {
                (Got::Val(a, x), Got::Val(b, y)) => a == b && x.script == y.script,
                (Got::Of(a, x), Got::Of(b, y)) => a == b && x.script == y.script,
                _ => false,
            },
            _ => false,
        }
    }
}

/// Names that every project has and nothing sets.
pub(super) const FIXED: &[&str] = &[
    "buildDir",
    "buildFile",
    "childProjects",
    "displayName",
    "gradle",
    "layout",
    "logger",
    "name",
    "parent",
    "path",
    "project",
    "projectDir",
    "providers",
    "rootDir",
    "rootProject",
    "tasks",
];

/// Files of a build that are applied by a path, by path.
pub(super) fn target_of(
    at: &HashMap<&str, usize>,
    dir: &str,
    root: &str,
    target: &Target,
) -> Option<usize> {
    let places = match target {
        Target::Near(p) => vec![join(dir, p), join(root, p)],
        Target::Root(p) => vec![join(root, p)],
        Target::Unknown => Vec::new(),
    };
    let mut places = places.iter().flatten();
    places.find_map(|p| at.get(p.as_str()).copied())
}

impl Gradle<'_> {
    /// What each script applies (`applies`), with every script that can be meant where one
    /// from the folder of each project is. Behind the scripts there is a place for each
    /// name of these, so that the list grows with the scripts alone.
    fn with_near(&self, applies: &[Vec<usize>]) -> Vec<Vec<usize>> {
        let mut out = applies.to_vec();
        let mut by_name: HashMap<&str, usize> = HashMap::new();
        for (i, s) in self.scripts.iter().enumerate() {
            let own = script_kind(&s.file.path) == Some(ScriptKind::Build);
            for a in s.facts.froms.iter().filter(|a| !own || a.is_away()) {
                step(1);
                if let gradle_reach::Target::Near(path) = &a.target {
                    let next = self.scripts.len() + by_name.len();
                    let at = *by_name.entry(super::basename(path)).or_insert(next);
                    out[i].push(at);
                }
            }
        }
        out.resize(self.scripts.len() + by_name.len(), Vec::new());
        for (i, s) in self.scripts.iter().enumerate() {
            step(1);
            if let Some(&at) = by_name.get(super::basename(&s.file.path)) {
                out[at].push(i);
            }
        }
        out
    }

    /// Fill [`Gradle::places`]. `reach`: what each script applies.
    pub(super) fn index_values(
        &mut self,
        reach: &HashMap<&str, gradle_reach::Reach>,
        logic: impl Iterator<Item = (Option<String>, Values)>,
    ) {
        let mut places = Places::default();
        let mut at: HashMap<&str, usize> = HashMap::new();
        for (i, s) in self.scripts.iter().enumerate() {
            at.insert(s.file.path.as_str(), i);
        }
        // By script: what it applies, with whether that need not run; and
        // whether it applies one that is not found.
        let mut edges: Vec<Vec<(usize, bool)>> = vec![Vec::new(); self.scripts.len()];
        let mut blind = vec![false; self.scripts.len()];
        let mut far: Vec<(usize, Option<usize>)> = Vec::new();
        for (i, s) in self.scripts.iter().enumerate() {
            let path = s.file.path.as_str();
            let dir = dirname(path);
            let root = self.build_root(dir);
            let values = &s.facts.values;
            let mut all = Vec::new();
            for (line, target) in reach.get(path).into_iter().flat_map(|r| &r.applies) {
                step(1);
                let to = target_of(&at, dir, &root, target);
                all.extend(to);
                if values.apply_away.contains(line) {
                    far.push((i, to));
                } else if let Some(to) = to {
                    edges[i].push((to, values.apply_maybe.contains(line)));
                } else {
                    blind[i] = true;
                }
            }
            places.applies.push(all);
            places.froms.push(self.scripts_applied(&at, i));
            places.script_at.insert(path.to_string(), i);
            let applied = script_kind(path) != Some(ScriptKind::Build);
            let gives = |k: usize| applied && values.each.contains_key(EACH[k]);
            places.each.push(std::array::from_fn(gives));
        }
        places.each = each_applied(places.each, &places.applies);
        let own: Vec<bool> = self
            .scripts
            .iter()
            .map(|s| s.facts.values.turns.is_some())
            .collect();
        let with_near = self.with_near(&places.applies);
        let turns = or_applied(own, &with_near);
        let by_applied = |to: &Vec<usize>| to.iter().any(|&t| turns.get(t) == Some(&true));
        places.turned = with_near.iter().map(by_applied).collect();
        let conventions = self.conventions.scripts();
        places.turning = conventions
            .filter(|&c| turns.get(c) == Some(&true))
            .collect();
        let elsewhere = far.iter().filter_map(|f| f.1);
        places.given = self.give(&edges, &blind, &turns, elsewhere);
        let whose = reached(self.whose(), &places.applies);

        // Maps that some script has, which another one hands on.
        let maps: HashSet<&str> = self
            .scripts
            .iter()
            .flat_map(|s| s.facts.vars.keys())
            .filter_map(|k| k.split_once('.').map(|(m, _)| m))
            .collect();
        let all = self.scripts.iter().zip(&whose);
        for (s, build) in all.flat_map(|(s, of)| of.iter().map(move |b| (s, b))) {
            let away = places.away.entry(build.clone()).or_default();
            let values = &s.facts.values;
            for (name, value) in &values.away {
                step(1);
                merge(&mut away.names, name, value.clone());
            }
            for name in values.shared.iter().filter(|n| maps.contains(n.as_str())) {
                step(1);
                merge(&mut away.names, name, None);
            }
            away.copied.extend(values.copied.iter().cloned());
            away.opaque |= values.opaque_away;
            away.jumps |= values.jumps;
        }
        let far = far.iter().flat_map(|&(i, to)| {
            let of = whose.get(i).into_iter().flatten();
            of.map(move |b| (b, to))
        });
        for (build, to) in far {
            let away = places.away.entry(build.clone()).or_default();
            let Some(given) = to.and_then(|t| places.given.get(t)) else {
                away.opaque = true;
                continue;
            };
            away.opaque |= given.opaque;
            for (name, var) in &given.vars {
                step(1);
                let value = match &var.whole {
                    Some(Val::Lit { text, interp }) if var.sure && !interp => Some(text.clone()),
                    _ => None,
                };
                merge(&mut away.names, name, value);
            }
        }
        for (whose, values) in logic {
            let away = places.away.entry(whose).or_default();
            for (name, value) in values.away {
                merge(&mut away.names, &name, value);
            }
            away.opaque |= values.opaque_away;
            away.turns |= values.turns.is_some();
            away.jumps |= values.jumps;
        }
        let conventions: HashSet<usize> = self.conventions.scripts().collect();
        for c in conventions {
            let Some(given) = places.given.get(c) else {
                continue;
            };
            if given.opaque {
                places.opaque.insert(c);
            }
            for name in given.vars.keys() {
                step(1);
                places
                    .conventions
                    .entry(name.clone())
                    .or_default()
                    .insert(c);
            }
        }
        self.places = places;
        let projects = self.projects.iter().enumerate();
        self.places.of_script = projects.map(|(i, p)| (p.script, i)).collect();
        (self.places.strays, self.places.all) = self.strays();
    }

    /// Whether the script of `p` declares something for other projects.
    fn spreads(&self, p: &Project) -> bool {
        let deps = self.scripts.get(p.script).map(|s| &s.facts.deps);
        deps.into_iter().flatten().any(|d| {
            step(1);
            let far = |s: &super::Spread| !s.with_self || s.of_root || s.only().is_some();
            matches!(d.names, super::Names::Of(_)) || d.to.iter().any(far)
        })
    }

    /// Note in `out` what the project `p` gives.
    fn add_strays(&self, out: &mut Strays, p: &Project) {
        let own = self.places.given.get(p.script);
        let via = own.into_iter().flat_map(|g| &g.via).map(|v| v.0);
        let via = via.filter_map(|s| self.places.given.get(s));
        for g in own.into_iter().chain(via) {
            for name in g.vars.keys() {
                out.add(name, &p.dir);
            }
            if g.opaque {
                add_stray(&mut out.opaque, &p.dir);
            }
        }
    }

    /// See [`Places::strays`] and [`Places::all`].
    fn strays(&self) -> (HashMap<String, Strays>, Strays) {
        let loose = self.projects.iter().filter(|p| p.placed != Placed::Known);
        let below = self.projects.iter().filter(|p| self.spreads(p));
        let mut out: HashMap<String, Strays> = loose
            .chain(below)
            .map(|p| (p.root.clone(), Strays::default()))
            .collect();
        let mut all = Strays::default();
        let mut unread = false;
        for root in self.settings.keys() {
            if self.layout(root).is_some_and(|l| l.unread.is_some()) {
                out.entry(root.clone()).or_default();
                unread = true;
            }
        }
        if out.is_empty() {
            return (out, all);
        }
        for p in &self.projects {
            let others = p.others.iter().flatten();
            for root in std::iter::once(&p.root).chain(others) {
                if let Some(strays) = out.get_mut(root).filter(|_| p.dir != *root) {
                    self.add_strays(strays, p);
                }
            }
            if unread {
                self.add_strays(&mut all, p);
            }
        }
        for (dir, props) in &self.props {
            let root = self.build_root(dir);
            let mut of = out.get_mut(&root).filter(|_| *dir != root);
            for name in props.keys() {
                if let Some(strays) = &mut of {
                    strays.add(name, dir);
                }
                if unread {
                    all.add(name, dir);
                }
            }
        }
        // The folders that the settings name and that are of another build.
        let mut left = MAX_GIVEN;
        let mut in_order: Vec<_> = out.iter_mut().collect();
        in_order.sort_by_key(|(root, _)| *root);
        for (root, strays) in in_order {
            let dirs: BTreeSet<String> = self.folders_of(root).collect();
            for dir in dirs {
                if self.build_root(&dir) == *root {
                    continue;
                }
                // Many builds can name one folder.
                let of = self.root_of.get(&dir).and_then(|&i| self.projects.get(i));
                let of = of.and_then(|p| self.places.given.get(p.script));
                let names = of.map_or(0, |g| g.vars.len() + g.via.len());
                let props = self.props.get(&dir).map_or(0, HashMap::len);
                left = left.saturating_sub(1 + names + props);
                if left == 0 {
                    add_stray(&mut strays.opaque, &dir);
                    continue;
                }
                let there = self.root_of.get(&dir);
                if let Some(p) = there.and_then(|&i| self.projects.get(i)) {
                    self.add_strays(strays, p);
                }
                for name in self.props.get(&dir).into_iter().flat_map(HashMap::keys) {
                    strays.add(name, &dir);
                }
            }
        }
        (out, all)
    }

    /// Whether a project of the build of `p`, other than `p` and the root, may
    /// give `key` to those below it.
    fn is_stray(&self, p: &Project, key: &str) -> bool {
        let Some(s) = self.places.strays.get(&p.root) else {
            return p.placed == Placed::Lost;
        };
        let other = |by: &Vec<String>| by.iter().any(|d| *d != p.dir && *d != p.root);
        let gives = |s: &Strays| s.names.get(key).is_some_and(other) || other(&s.opaque);
        let unread = self.layout(&p.root).is_some_and(|l| l.unread.is_some());
        p.placed == Placed::Lost
            || gives(s)
            || (unread && gives(&self.places.all))
            || self.places.conventions.contains_key(key)
            || !self.places.opaque.is_empty()
    }

    /// By script: the builds that it can reach the projects of by itself.
    fn whose(&self) -> Vec<Builds> {
        let all = 0..self.scripts.len();
        let mut out: Vec<Builds> = all.map(|i| BTreeSet::from([self.build_of(i)])).collect();
        for p in &self.projects {
            step(1 + p.others.len());
            if let Some(of) = out.get_mut(p.script) {
                // The build logic is not of the build that it stands in.
                if logic_dir(&p.dir).is_none() {
                    of.insert(Some(p.root.clone()));
                }
                of.extend(p.others.iter().cloned());
            }
        }
        out
    }

    /// The build that the script `i` is in.
    fn build_of(&self, i: usize) -> Option<String> {
        let path = self.scripts.get(i).map_or("", |s| s.file.path.as_str());
        let dir = dirname(path);
        match logic_dir(dir).filter(|_| script_kind(path) == Some(ScriptKind::Build)) {
            // The projects of the build logic are of a build of their own.
            Some(logic) => {
                let root = self.build_root(dir);
                Some(if super::under(&root, logic) {
                    root
                } else {
                    logic.to_string()
                })
            }
            None => self.serves(path),
        }
    }

    /// The build that the file at `path` can reach the projects of: `None`
    /// for one of the build logic that any build can include.
    pub(super) fn serves(&self, path: &str) -> Option<String> {
        let dir = dirname(path);
        match logic_dir(dir) {
            // `buildSrc` is for the build it stands in.
            Some(logic) if basename(logic) == "buildSrc" => Some(self.build_root(dirname(logic))),
            Some(_) => None,
            None => {
                (script_kind(path) != Some(ScriptKind::Convention)).then(|| self.build_root(dir))
            }
        }
    }

    /// By script: what it and the scripts it applies give. `elsewhere`: those
    /// applied to other projects. Each script is looked at once, and [`MAX_GIVEN`] bounds what is copied.
    fn give(
        &self,
        edges: &[Vec<(usize, bool)>],
        blind: &[bool],
        turns: &[bool],
        elsewhere: impl Iterator<Item = usize>,
    ) -> Vec<Rc<Given>> {
        let mut done: Vec<Option<Rc<Given>>> = vec![None; self.scripts.len()];
        let mut open = vec![false; self.scripts.len()];
        let mut left = MAX_GIVEN;
        let mut used: HashSet<usize> = edges.iter().flatten().map(|e| e.0).collect();
        used.extend(self.conventions.scripts());
        used.extend(elsewhere);
        for first in 0..self.scripts.len() {
            // `(script, whether what it applies is done)`.
            let mut todo = vec![(first, false)];
            while let Some((s, ready)) = todo.pop() {
                step(1);
                if done.get(s).is_none_or(Option::is_some) {
                    continue;
                }
                let applied = edges.get(s).map(Vec::as_slice).unwrap_or(&[]);
                if !ready {
                    open[s] = true;
                    todo.push((s, true));
                    let next = applied.iter().map(|e| e.0);
                    todo.extend(next.filter(|&t| !open[t]).map(|t| (t, false)));
                    continue;
                }
                let mut given = self.own_vars(s, turns.get(s) == Some(&true));
                given.opaque |= blind.get(s).copied().unwrap_or(false);
                let few = applied.len() <= MAX_VIA && !used.contains(&s);
                for &(t, maybe) in applied {
                    step(1);
                    // One that applies itself is not known.
                    let Some(Some(g)) = done.get(t) else {
                        given.opaque = true;
                        continue;
                    };
                    given.opaque |= g.opaque;
                    if few {
                        given.via.push((t, maybe));
                        continue;
                    }
                    if g.vars.len() > left {
                        given.opaque = true;
                        continue;
                    }
                    left -= g.vars.len();
                    for (name, var) in &g.vars {
                        step(1);
                        let mut var = var.clone();
                        var.maybe |= maybe;
                        match given.vars.get_mut(name) {
                            Some(v) => {
                                let same = v.whole == var.whole && v.members == var.members;
                                v.sure &= var.sure && same && !refers(&var);
                                v.maybe &= var.maybe;
                            }
                            None => {
                                given.vars.insert(name.clone(), var);
                            }
                        }
                    }
                }
                done[s] = Some(Rc::new(given));
            }
        }
        done.into_iter().map(Option::unwrap_or_default).collect()
    }

    /// What the script `s` itself gives. `turns`: other projects are evaluated
    /// before its end.
    fn own_vars(&self, s: usize, turns: bool) -> Given {
        let Some(sc) = self.scripts.get(s) else {
            return Given::default();
        };
        let f = &sc.facts;
        let mut out = Given {
            opaque: f.values.opaque,
            ..Given::default()
        };
        let new = |key: &str| Var {
            by: s,
            whole: None,
            members: HashMap::new(),
            sure: !f.values.many.contains(key),
            maybe: turns || f.values.maybe.contains(key) || f.values.away.contains_key(key),
            late: f.values.late.contains(key),
        };
        let local = |key: &str| f.locals.contains(key);
        for (name, val) in &f.vars {
            step(1);
            let key = first_word(name);
            if local(key) {
                continue;
            }
            let var = out.vars.entry(key.to_string()).or_insert_with(|| new(key));
            match name.get(key.len() + 1..) {
                Some(rest) => {
                    var.members.insert(rest.to_string(), val.clone());
                }
                None => var.whole = Some(val.clone()),
            }
        }
        for key in f.values.many.iter().filter(|k| !local(k)) {
            step(1);
            out.vars.entry(key.clone()).or_insert_with(|| new(key));
        }
        // A property beside a variable of the script with its name.
        for key in f.values.extra.iter().filter(|k| local(k)) {
            step(1);
            let var = Var {
                sure: false,
                ..new(key)
            };
            out.vars.insert(key.clone(), var);
        }
        out
    }

    /// The projects from `start` up to the root of its build: the path, and
    /// where each is.
    fn up(&self, start: &Project) -> Vec<(String, At)> {
        let root = start.root.as_str();
        let own = At {
            dir: start.dir.clone(),
            project: self.places.of_script.get(&start.script).copied(),
            ..At::default()
        };
        let mut out = vec![(start.path.clone(), own)];
        let mut path = start.path.as_str();
        while path != ":" && !path.is_empty() && out.len() <= self.limits.max_indirection {
            step(1);
            path = match path.rsplit_once(':') {
                Some(("", _)) | None => ":",
                Some((up, _)) => up,
            };
            out.push((path.to_string(), self.at_path(root, path)));
        }
        out
    }

    /// Whether what is in the folder `dir` gives the name `key`, or can.
    fn gives(&self, dir: &str, key: &str) -> bool {
        step(1);
        let there = self.root_of.get(dir).and_then(|&i| self.projects.get(i));
        there.is_some_and(|p| self.is_opaque(p) || !self.givers(p, key).is_empty())
            || self.props.get(dir).is_some_and(|m| m.contains_key(key))
    }

    /// The path of the project whose code the script of `here` is run with: a
    /// block of the root script for another project runs with the root
    /// script, and so does a convention script that it applies to that.
    fn runner<'g>(&'g self, here: Here<'g>) -> &'g str {
        if let Some(&i) = self.places.of_script.get(&here.script) {
            return self.projects.get(i).map_or(":", |p| p.path.as_str());
        }
        let own = here.project;
        step(own.conventions.len());
        let by_root = own.conventions.contains(&here.script)
            && !self.applied_by.contains(&(own.script, here.script));
        if by_root { ":" } else { own.path.as_str() }
    }

    /// The value of the property `key` of the property files that a project
    /// in `dir` has.
    fn property_of(&self, dir: &str, root: &str, key: &str) -> Option<&str> {
        let of = |d: &str| self.props.get(d).and_then(|m| m.get(key));
        of(dir).or_else(|| of(root)).map(String::as_str)
    }

    /// Say that `name` can have another value.
    fn doubt(&self, name: &str) {
        self.unsure.borrow_mut().get_or_insert(name.to_string());
    }

    /// The value of the name that `u` uses in `here`. When it can have another
    /// one there, [`Gradle::unsure`] names it.
    fn find<'g>(&'g self, here: Here<'g>, u: &Use) -> Option<Got<'g>> {
        let name = u.name.as_str();
        let key = first_word(name);
        let rest = name.get(key.len() + 1..);
        let script = self.scripts.get(here.script)?;
        let kotlin = script.file.path.ends_with(".kts");
        if here.top && self.from.borrow().bound.iter().any(|b| b == key) && u.how == How::Name {
            self.doubt(name);
        }
        // What was found, the nearest first.
        let mut found: Vec<Got<'g>> = Vec::new();
        let f = &script.facts;
        if u.how == How::Name {
            if f.locals.contains(key) {
                // Before it, the name is that of a property.
                let from = f.values.from.get(key);
                let late = from.is_some_and(|&d| here.at.is_none_or(|at| at < d));
                // Outside of its block, too.
                let seen = f.values.declares(key, here.at);
                if f.values.many.contains(key) || late || !seen {
                    self.doubt(name);
                }
                let made = self.made(here, key);
                if made.is_none() {
                    self.doubt(name);
                }
                let there = made.unwrap_or(here);
                let mut of = f.vars.get(name).map(|v| Got::Val(v, there));
                if let (None, Some(rest), Some(v)) = (&of, rest, f.vars.get(key)) {
                    of = member(v, rest, there);
                }
                found.push(of.unwrap_or(Got::Unknown));
                if !f.values.maybe.contains(key) || f.values.holds(key, here.at) {
                    return found.pop();
                }
            } else if f.values.declares(key, here.at)
                && (!kotlin || !f.vars.contains_key(key) || f.values.many.contains(key))
            {
                // A variable whose value was not seen, or one beside a property
                // of its name.
                self.doubt(name);
            } else if kotlin && !f.vars.contains_key(name) && !EACH.contains(&name) {
                // A property has to be named as one in Kotlin, unless the
                // script has it as `val x by extra(...)`.
                if let Some(Some(v)) = self.top_consts.get(name) {
                    return Some(Got::Text(v));
                }
                self.doubt(name);
            }
        }
        if FIXED.contains(&key) && found.is_empty() && matches!(u.how, How::Name | How::Property) {
            return None;
        }
        if u.how == How::Gradle {
            let of = self.props.get(&here.project.root)?.get(name)?;
            return Some(Got::Text(of));
        }
        let start = match &u.whose {
            // In Kotlin a name alone is a variable of the script, whatever
            // project the block around it is for.
            Whose::Mine if kotlin && u.how == How::Name && !EACH.contains(&key) => here.runs,
            Whose::This if !kotlin => here.runs,
            Whose::Mine | Whose::This => here.project,
            Whose::Root => {
                if here.project.placed == Placed::Lost {
                    self.doubt(name);
                }
                self.root_project(&here.project.root)?
            }
            Whose::Parent => {
                if here.project.placed != Placed::Known {
                    self.doubt(name);
                }
                let up = self.up(here.project);
                let (_, at) = up.get(1)?;
                if at.loose {
                    self.doubt(name);
                }
                self.projects.get(at.project?)?
            }
            Whose::At(path) => {
                if self.is_loose(here.project, path) {
                    self.doubt(name);
                }
                let at = self.find_project(here.project, path)?;
                self.projects.get(at)?
            }
        };
        let part = super::Part::of(name).filter(|_| u.how != How::Own);
        if let Some(part) = part {
            // A variable of the code has the name, and its value was not seen.
            if u.how == How::Name && f.values.declares(key, here.at) {
                return found.pop();
            }
            return self.coordinate(here, start, part, u.other).or(found.pop());
        }
        let root = start.root.as_str();
        let mut levels = self.up(start);
        // Of a project whose path is not known, the root is above it and any
        // other one can be.
        if start.placed != Placed::Known && levels.len() > 2 {
            levels.drain(1..levels.len() - 1);
        }
        let unread = self.layout(root).is_some_and(|l| l.unread.is_some());
        if u.how == How::Own || EACH.contains(&key) {
            levels.truncate(1);
        }
        let each = EACH.contains(&key) && u.how != How::Own;
        let mut from_root = false;
        let mut there = false;
        let runner = self.runner(here);
        let jumps = self.jumps(root);
        for (k, (path, level)) in levels.iter().enumerate() {
            step(1);
            let p = level.project.and_then(|p| self.projects.get(p));
            let p = if k == 0 { Some(start) } else { p };
            // Another project than the one that is found can be here.
            let loose = match k {
                0 => start.placed != Placed::Known,
                _ => {
                    let known = p.is_some_and(|p| p.placed == Placed::Known);
                    level.loose || (unread && path != ":" && !known)
                }
            };
            // Each folder that it can have by what is read.
            if k > 0 && level.loose {
                let gives = |all: &Vec<String>| all.iter().any(|d| self.gives(d, key));
                if level.other.as_ref().is_none_or(gives) {
                    self.doubt(name);
                }
            }
            let p = p.filter(|_| k == 0 || !loose);
            let dir = if k > 0 && loose {
                root
            } else {
                level.dir.as_str()
            };
            // Its script has run before the code that uses the name.
            let above = path != runner
                && path != &here.project.path
                && (path == ":" || runner.starts_with(&format!("{path}:")));
            let own = p.is_some_and(|p| p.script == here.script);
            let above = above && !p.is_some_and(|p| self.turned_by_convention(p));
            let above = above && (path == ":" || !jumps);
            let mut closed = false;
            let n = found.len();
            if let Some(p) = p.filter(|_| each) {
                let values = self.scripts.get(p.script).map(|s| &s.facts.values);
                if let Some((from, value)) = values.and_then(|v| v.each.get(name)) {
                    found.push(value.as_deref().map_or(Got::Unknown, Got::Text));
                    // Before that, it has the value of another place.
                    let late = own && here.at.is_none_or(|at| at < *from);
                    closed = !late && (own || above);
                    if late || !(own || above) {
                        self.doubt(name);
                    }
                }
                if values.is_some_and(|v| v.turns.is_some()) || self.applies_each(p, key) {
                    self.doubt(name);
                }
            }
            if let Some(p) = p {
                for (var, maybe) in self.givers(p, key) {
                    step(1);
                    if !var.sure && !each {
                        self.doubt(name);
                    }
                    let at = Here {
                        project: p,
                        runs: p,
                        script: var.by,
                        top: false,
                        at: None,
                    };
                    // An extra property does not hide the one that every
                    // project has.
                    if each {
                        let by = self.scripts.get(var.by).map(|s| &s.facts);
                        let extra = |f: &super::Facts| {
                            f.values.extra.contains(key) || f.vars.contains_key(key)
                        };
                        if by.is_some_and(extra) {
                            self.doubt(name);
                        }
                        continue;
                    }
                    let mut of = match rest {
                        Some(r) => var.members.get(r).map(|v| Got::Val(v, at)),
                        None => var.whole.as_ref().map(|v| Got::Val(v, at)),
                    };
                    if let (None, Some(r), Some(v)) = (&of, rest, &var.whole) {
                        of = member(v, r, at);
                    }
                    found.push(of.unwrap_or(Got::Unknown));
                    // It is there for sure when its script has run, or this
                    // is the script and the name is not used before.
                    let before = match var.by == here.script {
                        true => !var.late,
                        false => above && !own,
                    };
                    closed |= before && !var.maybe && !maybe;
                }
                if self.is_opaque(p) {
                    self.doubt(name);
                }
            }
            if start.placed == Placed::Lost && !closed {
                self.doubt(name);
            }
            // What the root script gives all others is there before their
            // own scripts run, save those that it has evaluated before.
            if !closed
                && path != ":"
                && let Some(r) = self.root_project(root)
                && let Some((from, Some(v))) = self.spread_of(r.script, name)
            {
                found.push(Got::Text(v));
                closed = !self.turns_before(r, *from)
                    && (here.script != r.script || here.at.is_some_and(|at| at > *from));
            }
            // One without a script has a property file that is not known.
            if !closed && start.script == NO_SCRIPT && self.is_stray(start, key) {
                self.doubt(name);
            }
            if !closed && let Some(v) = self.property_of(dir, root, name) {
                found.push(Got::Text(v));
                closed = true;
            }
            from_root |= n == 0 && found.len() > n && path == ":";
            there = closed;
            if loose && !closed && !each && self.is_stray(start, key) {
                self.doubt(name);
            }
            if closed {
                break;
            }
        }
        let first = found.first()?;
        // Without a value, a name in [`EACH`] is "unspecified" or the like.
        let may_miss = (u.other || each) && !there;
        if found.iter().skip(1).any(|g| !first.agrees(g)) || may_miss {
            self.doubt(name);
        }
        let logic = logic_dir(&start.dir).map(|l| Some(l.to_string()));
        for away in [None, Some(root.to_string())].into_iter().chain(logic) {
            let Some(away) = self.places.away.get(&away) else {
                continue;
            };
            let other = away
                .names
                .get(key)
                .is_some_and(|v| rest.is_some() || v.is_none() || v.as_deref() != first.plain());
            if other || away.opaque || (away.copied.contains(key) && !from_root) {
                self.doubt(name);
            }
        }
        // One that was not seen makes the next one a guess.
        let known = found.iter().position(|g| !matches!(g, Got::Unknown));
        found.into_iter().nth(known.unwrap_or(0))
    }

    /// The group or the version of `start`, as the code in `here` sees it.
    fn coordinate<'g>(
        &'g self,
        here: Here<'g>,
        start: &'g Project,
        part: super::Part,
        other: bool,
    ) -> Option<Got<'g>> {
        let name = part.word();
        let until = here.at.map(|at| super::coords::Reader {
            runs: here.runs,
            script: here.script,
            at,
            other: !super::runs::is_same(start, here.project),
        });
        let mut has = self.has_there(start, part, until);
        // Code that runs later sees what is there then.
        if here.top && self.from.borrow().lazy {
            let end = self.has_there(start, part, None);
            has.sure &= end.sure && end.value == has.value;
        }
        if !has.sure || other && !has.given || self.from.borrow().vague {
            self.doubt(name);
        }
        // An extra property of the name can be meant.
        let extra = self.givers(start, name).into_iter().any(|(var, _)| {
            step(1);
            let by = self.scripts.get(var.by).map(|s| &s.facts);
            by.is_some_and(|f| f.values.extra.contains(name) || f.vars.contains_key(name))
        });
        if extra {
            self.doubt(name);
        }
        has.value.map(Got::Own)
    }

    /// What the script `s` gives the property `name` of every other project.
    fn spread_of(&self, s: usize, name: &str) -> Option<&(usize, Option<String>)> {
        self.scripts.get(s)?.facts.values.spread.get(name)
    }

    /// Whether the root script of `r` may have projects evaluated before it
    /// gets to the token `at`, itself or by what it applies.
    pub(super) fn turns_before(&self, r: &Project, at: usize) -> bool {
        let of = self.scripts.get(r.script).map(|s| &s.facts.values);
        let own = of.and_then(|v| v.turns).is_some_and(|t| t < at);
        let any = |root: Option<String>| self.places.away.get(&root).is_some_and(|a| a.turns);
        own || self.places.turned.get(r.script) == Some(&true)
            || self.turned_by_convention(r)
            || any(None)
            || any(Some(r.root.clone()))
    }

    /// Whether a script can have a project of the build `root` evaluated before
    /// those above it.
    pub(super) fn jumps(&self, root: &str) -> bool {
        let of = |r: Option<String>| self.places.away.get(&r).is_some_and(|a| a.jumps);
        of(None) || of(Some(root.to_string()))
    }

    fn turned_by_convention(&self, p: &Project) -> bool {
        !self.places.turning.is_empty() && {
            step(p.conventions.len());
            let mut all = p.conventions.iter();
            all.any(|c| self.places.turning.contains(c))
        }
    }

    /// A project of the build of `p` that has no script and is below it: the
    /// one that a block over the projects below `p` runs for when none of them
    /// has a script. Nothing says which folder it has.
    pub(super) fn below(&self, p: &Project) -> Project {
        // No file and no path has this name.
        const NAME: &str = "\u{0}";
        Project {
            script: NO_SCRIPT,
            dir: join(&p.dir, NAME).unwrap_or_default(),
            root: p.root.clone(),
            path: super::absolute(p, NAME),
            name: NAME.to_string(),
            role: p.role,
            module: None,
            placed: match p.placed {
                Placed::Lost => Placed::Lost,
                _ => Placed::Below,
            },
            others: p.others.clone(),
            named: false,
            names_read: p.names_read,
            conventions: Vec::new(),
            maybe: HashSet::new(),
        }
    }

    /// What the scripts of `p` give the name `key`, and whether the script
    /// that does it need not run.
    fn givers<'g>(&'g self, p: &'g Project, key: &str) -> Vec<(&'g Var, bool)> {
        let of = |s: usize| self.places.given.get(s)?.vars.get(key);
        let mut out: Vec<(&Var, bool)> = of(p.script).map(|v| (v, false)).into_iter().collect();
        let own = self.places.given.get(p.script);
        for &(s, maybe) in own.into_iter().flat_map(|g| &g.via) {
            step(1);
            out.extend(of(s).map(|v| (v, maybe)));
        }
        if let Some(by) = self.places.conventions.get(key) {
            step(p.conventions.len());
            let applied = p.conventions.iter().filter(|c| by.contains(c));
            out.extend(applied.filter_map(|&c| Some((of(c)?, false))));
        }
        out
    }

    /// Whether a script that `p` applies gives `key`, one of [`EACH`], a value.
    fn applies_each(&self, p: &Project, key: &str) -> bool {
        let Some(k) = EACH.iter().position(|e| *e == key) else {
            return false;
        };
        step(p.conventions.len());
        let mut all = std::iter::once(&p.script).chain(&p.conventions);
        all.any(|&s| self.places.each.get(s).is_some_and(|e| e[k]))
    }

    /// Whether a script of `p` sets names that are not known.
    fn is_opaque(&self, p: &Project) -> bool {
        self.places.given.get(p.script).is_some_and(|g| g.opaque)
            || (!self.places.opaque.is_empty()
                && p.conventions.iter().any(|c| self.places.opaque.contains(c)))
    }

    /// Where a declaration for `p` uses its values.
    pub(super) fn here<'p>(&'p self, p: &'p Project) -> Here<'p> {
        let from = self.from.borrow();
        let script = from.script.unwrap_or(p.script);
        let runs = from
            .runs
            .or_else(|| self.places.of_script.get(&script).copied());
        Here {
            project: p,
            runs: runs.and_then(|i| self.projects.get(i)).unwrap_or(p),
            script,
            top: true,
            at: from.at,
        }
    }

    /// The place where the variable `name` of the script of `here` is given
    /// its value: it is worked out once, there, whatever project the block is
    /// for that uses it. `None` when it is not known which project that is.
    fn made<'p>(&self, here: Here<'p>, name: &str) -> Option<Here<'p>> {
        let f = &self.scripts.get(here.script)?.facts;
        let made = f.values.made.get(name)?;
        let project = match made.block {
            None => here.runs,
            // Each project of the block has its own.
            of if here.at.is_some_and(|at| f.foreign.around(at) == of) => here.project,
            Some(_) => return None,
        };
        Some(Here {
            project,
            top: false,
            at: Some(made.at),
            ..here
        })
    }

    /// What the expression `expr` of a template, or a chain of names, stands
    /// for in `here`.
    pub(super) fn resolve_expr(&self, here: Here<'_>, expr: &str, depth: usize) -> Option<String> {
        if depth > self.limits.max_indirection {
            return None;
        }
        let toks = lex(expr, false, self.limits.max_nesting);
        let u = usage(&toks)?;
        if let (Some((cat, rest)), Whose::Mine | Whose::Root) = (u.name.split_once('.'), &u.whose)
            && let Some(alias) = rest.strip_prefix("versions.")
            && let Some(c) = self.catalog(here.project, cat)
        {
            let versions = gradle_reach::Table::Versions;
            if self.catalog_changed(here.project, cat, versions, &super::alias_key(alias)) {
                self.doubt(&u.name);
            }
            return c
                .versions
                .get(&super::alias_key(alias))
                .filter(|v| v.reason.is_none())
                .map(|v| v.raw.clone());
        }
        let got = self.find(here, &u);
        // A bare name no script or property defines may be a top-level
        // constant of build-logic Kotlin (`$coreModule`).
        let Some(got) = got else {
            let plain = u.how == How::Name && !u.name.contains('.');
            return plain.then(|| self.top_consts.get(&u.name).cloned().flatten())?;
        };
        match got {
            Got::Text(t) => Some(t.to_string()),
            Got::Own(t) => Some(t),
            Got::Unknown => None,
            Got::Of(expr, at) => self.resolve_expr(at, &expr, depth + 1),
            Got::Val(Val::Lit { text, interp }, at) => {
                let (s, bad) = self.expand_at(at, text, *interp, depth + 1);
                bad.is_empty().then_some(s)
            }
            Got::Val(Val::Ref(r), at) => self.resolve_expr(at, r, depth + 1),
            Got::Val(Val::Computed(_), _) => None,
        }
    }
}

/// Whether the value of `var` is made with others.
fn refers(var: &Var) -> bool {
    var.whole
        .iter()
        .chain(var.members.values())
        .any(|v| match v {
            Val::Lit { text, interp } => *interp && text.contains('$'),
            _ => true,
        })
}

/// The property `rest` of the value `v`.
fn member<'g>(v: &Val, rest: &str, at: Here<'g>) -> Option<Got<'g>> {
    match v {
        Val::Ref(r) => Some(Got::Of(format!("{r}.{rest}"), at)),
        _ => None,
    }
}

/// The name that the whole expression `toks` uses, and how. `None` for any
/// other expression: it is not evaluated.
fn usage(toks: &[Tok]) -> Option<Use> {
    let id = |k: usize| toks.get(k).filter(|t| t.kind == Kind::Ident);
    let is = |k: usize, s: &str| toks.get(k).is_some_and(|t| t.is_id(s));
    let p = |k: usize, c: char| toks.get(k).is_some_and(|t| t.is_p(c));
    let string = |k: usize| {
        let s = toks.get(k).filter(|t| t.kind == Kind::Str)?;
        (!s.text.contains('$') && !s.text.contains('.')).then(|| s.text.clone())
    };
    // `("x")`, `["x"]` at `k`.
    let named = |k: usize| {
        let closed = (p(k, '(') && p(k + 2, ')')) || (p(k, '[') && p(k + 2, ']'));
        string(k + 1).filter(|_| closed)
    };
    let mut whose = Whose::Mine;
    let mut how = How::Name;
    let mut k = 0usize;
    // Whose it is.
    for _ in 0..8 {
        step(1);
        let mut dot = k + 1;
        while p(dot, '!') || (p(dot, '?') && p(dot + 1, '.')) {
            dot += 1;
        }
        if (is(k, "project") || is(k, "findProject")) && p(k + 1, '(') {
            let path = toks.get(k + 2).filter(|t| t.kind == Kind::Str)?;
            if path.text.contains('$') || !p(k + 3, ')') || !p(k + 4, '.') {
                return None;
            }
            (whose, how, k) = (Whose::At(path.text.clone()), How::Property, k + 5);
        } else if !p(dot, '.') {
            break;
        } else if is(k, "project") || is(k, "this") {
            if is(k, "this") && whose == Whose::Mine && how == How::Name {
                whose = Whose::This;
            }
            (how, k) = (How::Property, dot + 1);
        } else if is(k, "rootProject") {
            (whose, how, k) = (Whose::Root, How::Property, dot + 1);
        } else if is(k, "parent") && whose == Whose::Mine {
            (whose, how, k) = (Whose::Parent, How::Property, dot + 1);
        } else {
            break;
        }
    }
    let text = id(k)?.text.as_str();
    let mut end = k + 1;
    let mut name = None;
    if ["property", "findProperty", "getProperty"].contains(&text) && p(end, '(') {
        name = Some(named(end)?);
        how = How::Property;
        end += 3;
    } else if text == "properties" && how == How::Name {
        // In a `dependencies` block, those of the block.
        return None;
    } else if ["ext", "extra", "properties"].contains(&text) {
        how = match text {
            "properties" => How::Property,
            _ => How::Own,
        };
        if p(end, '?') && p(end + 1, '.') {
            end += 1;
        }
        if p(end, '[') {
            name = Some(named(end)?);
            end += 3;
        } else if !p(end, '.') {
            return None;
        } else if ["get", "getProperty", "getAt"]
            .iter()
            .any(|w| is(end + 1, w))
            && p(end + 2, '(')
        {
            name = Some(named(end + 2)?);
            end += 5;
        } else {
            k = end + 1;
        }
    } else if text == "providers" && p(end, '.') && is(end + 1, "gradleProperty") {
        name = Some(named(end + 2)?);
        how = How::Gradle;
        end += 5;
    }
    let mut name = match name {
        Some(n) => n,
        None => {
            end = k + 1;
            id(k)?.text.clone()
        }
    };
    // `.x`, `["x"]`, and what gives the same value.
    loop {
        step(1);
        if p(end, '!') && p(end + 1, '!') {
            end += 2;
        } else if p(end, '?') && p(end + 1, '.') {
            end += 1;
        } else if let Some(m) = named(end).filter(|_| p(end, '[')) {
            name = format!("{name}.{m}");
            end += 3;
        } else if p(end, '.') {
            let m = id(end + 1)?;
            if p(end + 2, '(') {
                let same = ["get", "toString", "getOrNull"].contains(&m.text.as_str());
                if !same || !p(end + 3, ')') {
                    // `.getOrElse("x")`: what stands in when there is none.
                    let other = ["getOrElse", "orElse"].contains(&m.text.as_str());
                    return other.then_some(Use {
                        whose,
                        how,
                        name,
                        other,
                    });
                }
                end += 4;
            } else if m.text == "orNull" {
                end += 2;
            } else {
                name = format!("{name}.{}", m.text);
                end += 2;
            }
        } else {
            break;
        }
    }
    if is(end, "as") && is(end + 1, "String") {
        end += 2 + usize::from(p(end + 2, '?') && !p(end + 3, ':'));
    }
    // `?: "x"`, and nothing that takes the whole for a condition.
    let other = p(end, '?') && p(end + 1, ':') && !toks.iter().skip(end + 2).any(|t| t.is_p('?'));
    (end == toks.len() || other).then_some(Use {
        whose,
        how,
        name,
        other,
    })
}
