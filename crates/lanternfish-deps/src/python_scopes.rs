//! The scopes of the entries of a `uv.lock` or `poetry.lock`: for what each
//! version of a package is installed.
//!
//! A search goes from what the project asks for in one scope to all that comes
//! along, and keeps for each entry the environments ([`crate::python_env`])
//! where it is there. An entry has a row for every scope that has it. A marker
//! that is not known leaves an entry in, never out.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque};
use std::rc::Rc;

use crate::model::{Ecosystem, Scope};
use crate::python_env::{Envs, Extras, Set, Told};
use crate::version::{Range, Version};
use crate::work::step;

/// The group of `[project]` and of the main table of Poetry.
pub(crate) const MAIN: &str = "main";
/// Most extras and groups in conflict that are each looked at alone.
const MAX_CONFLICTS: usize = 16;
/// Most rounds in which the version of an older `poetry.lock` is chosen.
const MAX_ROUNDS: usize = 8;

/// A package that another one needs, and of its entries in the lockfile those
/// that can be meant.
#[derive(Debug, Clone, Default)]
pub(crate) struct Need {
    /// Normalized.
    pub(crate) name: String,
    /// uv: the version of the entry, when there are several.
    pub(crate) version: Option<String>,
    /// Poetry: the range; `None` when any version will do, or it is not
    /// understood.
    pub(crate) bound: Option<Range>,
    /// Its condition ([`crate::python_env::Conditions`]).
    pub(crate) when: usize,
    /// The extras that it is needed with, normalized.
    pub(crate) extras: Vec<String>,
    /// Poetry: only an extra of the package that has it needs it.
    pub(crate) optional: bool,
}

impl Need {
    /// Whether the entry `p` of its name can be the one.
    fn may_be(&self, p: &Entry) -> bool {
        if self.version.is_some() && p.version.is_some() {
            return self.version == p.version;
        }
        let version = p.version.as_deref();
        let Some(version) = version.and_then(|v| Version::parse(Ecosystem::Pypi, v)) else {
            return true;
        };
        let bound = self.bound.as_ref();
        bound.is_none_or(|r| r.admits(&version) != Some(false))
    }
}

/// What an entry of a lockfile needs, and what it is there for.
#[derive(Debug, Clone, Default)]
pub(crate) struct Entry {
    /// Normalized.
    pub(crate) name: String,
    pub(crate) version: Option<String>,
    pub(crate) deps: Vec<Need>,
    /// uv: what each extra needs beside them.
    pub(crate) optional: Vec<(String, Vec<Need>)>,
    /// uv: what each dependency group of a project needs.
    pub(crate) dev: Vec<(String, Vec<Need>)>,
    /// Poetry: the names in `deps` that each extra turns on. `None`: the
    /// lockfile does not say.
    pub(crate) extras: Option<HashMap<String, Vec<String>>>,
    pub(crate) groups: Groups,
    /// Poetry: the versions of Python that it is for, as a condition.
    pub(crate) python: usize,
    /// Poetry: only an extra of the project needs it.
    pub(crate) extra: bool,
}

/// What a `poetry.lock` says of the groups that an entry is for.
#[derive(Debug, Clone, Default, PartialEq)]
pub(crate) enum Groups {
    #[default]
    Unsaid,
    /// Before 1.5 there is one word for it: `true` for the project itself, also
    /// when a group needs it too.
    Category(bool),
    /// The groups, each with its condition.
    Said(Vec<(String, usize)>),
}

/// What is asked for in one scope.
#[derive(Debug)]
pub(crate) struct Start<'p> {
    pub(crate) scope: Scope,
    pub(crate) needs: Vec<&'p Need>,
    /// The project itself asks for it, not another member of its workspace.
    pub(crate) own: bool,
    /// Poetry: the group that asks for it, when that is not the project.
    pub(crate) group: Option<String>,
    /// Poetry: the extras of the project that have it, when these are known.
    /// Without any it is optional, and nothing can ask for it.
    pub(crate) extras: Option<Vec<String>>,
    /// uv: the name that this extra or group has in the markers of a lockfile
    /// where it is in conflict with another one.
    pub(crate) item: Option<String>,
}

/// The name that uv gives an extra (`extra`) or a group (`group`) of a package
/// in a marker.
pub(crate) fn conflict_item(kind: &str, package: &str, name: &str) -> String {
    format!("{kind}-{}-{package}-{name}", package.len())
}

/// Scope of a dependency group / Poetry group by its name.
pub(crate) fn group_scope(group: &str) -> Scope {
    if group.to_ascii_lowercase().contains("test") {
        Scope::Test
    } else {
        Scope::Dev
    }
}

/// How certain it is that an entry is there.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum Certainty {
    /// The version of the tool that reads the lockfile decides.
    ByTool,
    /// Another version may be there in its place, as the lockfile does not say
    /// which is.
    Open,
    Certain,
}

type Scopes = BTreeMap<Scope, Certainty>;

/// What an entry of a lockfile is there for.
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum Use {
    /// These scopes, the best one first.
    In(Scopes),
    /// There is a way to it, but on none of the versions of Python and
    /// platforms, or for an optional package that no extra has.
    Nowhere(Scope),
    /// Nothing that is known needs it.
    Unknown,
}

/// The scopes as a search tells them apart: what the project needs to compile
/// is there when it runs.
fn kind_of(s: Scope) -> Scope {
    match s {
        Scope::Compile => Scope::Runtime,
        s => s,
    }
}

/// How certain it is that what is in the environments `at` is there, whichever
/// version of the tool reads their markers.
fn how_in(envs: &Envs, at: &Set) -> Certainty {
    match envs.told_in(at) {
        Told::Always => Certainty::Certain,
        Told::ByVersion => Certainty::ByTool,
        Told::Perhaps => Certainty::Open,
    }
}

/// Where a search came to.
#[derive(Debug, Default)]
struct Reached<'p> {
    /// By node; `None` for nowhere.
    at: Vec<Option<Set>>,
    /// What asks for one of several entries, and where that is certain.
    asked: HashMap<&'p str, Vec<(&'p Need, Set)>>,
    /// Where it is not known whether something is there that has a say in which
    /// of several entries is.
    doubt: Option<Set>,
}

impl Reached<'_> {
    fn has(&self, i: usize) -> bool {
        self.at.get(i).is_some_and(Option::is_some)
    }

    fn set(&self, i: usize) -> Option<&Set> {
        self.at.get(i)?.as_ref()
    }
}

struct Search<'p> {
    pkgs: &'p [Entry],
    by_name: &'p HashMap<&'p str, Vec<usize>>,
    /// The entry of the project itself. What it needs is there anyway, and
    /// only with `through` followed when something needs the project.
    root: &'p [bool],
    /// A group that names the project has all that it needs, also alone.
    through: bool,
    envs: Envs,
    /// The entries, and all that they need.
    size: usize,
    /// An entry, and past them an entry with an extra.
    nodes: Vec<(usize, Option<&'p str>)>,
    with_extra: HashMap<(usize, &'p str), usize>,
    /// The entries that a need can mean, by its address.
    meant: HashMap<*const Need, Rc<[usize]>>,
    /// Those that none of several entries fits.
    unfit: HashSet<*const Need>,
    /// The names of what does not take each of several entries, or brings
    /// something along that does not.
    choosy: HashSet<&'p str>,
    /// Steps that are left for a search and for all of them, and whether there
    /// were too few.
    budget: usize,
    total: usize,
    cut: bool,
}

impl<'p> Search<'p> {
    /// Take `n` steps; `false` when they are not left.
    fn spend(&mut self, n: usize) -> bool {
        step(n);
        self.budget = self.budget.saturating_sub(n);
        self.total = self.total.saturating_sub(n);
        self.cut |= self.budget.min(self.total) == 0;
        !self.cut
    }

    fn entries(&self, name: &str) -> &'p [usize] {
        self.by_name.get(name).map_or(&[], Vec::as_slice)
    }

    /// The entries that `need` can mean. Of one entry only the name counts, and
    /// so it does when none fits: the lockfile can be older than what asks for
    /// it.
    fn meant(&mut self, need: &'p Need) -> Rc<[usize]> {
        if let Some(known) = self.meant.get(&std::ptr::from_ref(need)) {
            return known.clone();
        }
        let all = self.entries(&need.name);
        let mut fit: Vec<usize> = Vec::new();
        if all.len() > 1 && self.spend(all.len()) {
            fit.extend(all.iter().filter(|i| need.may_be(&self.pkgs[**i])));
        }
        let none = fit.is_empty();
        let fit: Rc<[usize]> = if none { all.into() } else { fit.into() };
        if none && all.len() > 1 {
            self.unfit.insert(need);
        }
        self.meant.insert(need, fit.clone());
        fit
    }

    /// What the node `n` needs.
    fn needs(&self, n: usize) -> Vec<&'p Need> {
        let (i, extra) = self.nodes[n];
        let p = &self.pkgs[i];
        let Some(extra) = extra else {
            return p.deps.iter().filter(|d| !d.optional).collect();
        };
        let mut all: Vec<&Need> = Vec::new();
        for (e, needs) in &p.optional {
            all.extend(needs.iter().filter(|_| e == extra));
        }
        let optional = p.deps.iter().filter(|d| d.optional);
        match &p.extras {
            None => all.extend(optional),
            Some(extras) => {
                let names = extras.get(extra).into_iter().flatten();
                let names: HashSet<&str> = names.map(String::as_str).collect();
                all.extend(optional.filter(|d| names.contains(d.name.as_str())));
            }
        }
        all
    }

    /// All that comes along with `first`, in the environments of `allowed` for
    /// each entry.
    fn reach(
        &mut self,
        first: &[&'p Need],
        extras: &Extras<'_>,
        allowed: Option<&[Set]>,
    ) -> Reached<'p> {
        self.budget = (self.size + first.len()) * 64 + (1 << 14);
        let mut out = Reached::default();
        let mut todo: Vec<Option<Set>> = Vec::new();
        let mut queue: VecDeque<usize> = VecDeque::new();
        let all = self.envs.all();
        // `None` for the project.
        let mut from: Option<usize> = None;
        loop {
            let (needs, delta) = match from {
                None => (first.to_vec(), all.clone()),
                Some(n) => match todo[n].take() {
                    Some(delta) => (self.needs(n), delta),
                    None => (Vec::new(), self.envs.none()),
                },
            };
            for need in needs {
                let meant = self.meant(need);
                let cost = self.envs.cost(need.when, extras);
                if !self.spend(1 + meant.len() + cost) {
                    return out;
                }
                let met = self.envs.met(need.when, extras);
                let there = delta.and(&met.may);
                if there.is_empty() {
                    continue;
                }
                let all = self.entries(&need.name).len();
                if meant.len() < all || self.choosy.contains(need.name.as_str()) {
                    let unsure = there.without(&met.sure);
                    let doubt = out.doubt.get_or_insert_with(|| self.envs.none());
                    *doubt = doubt.or(&unsure);
                }
                if all > 1 {
                    let asked = out.asked.entry(&need.name).or_default();
                    asked.push((need, delta.and(&met.sure)));
                }
                for &i in meant.iter() {
                    let there = match allowed {
                        Some(allowed) => there.and(&allowed[i]),
                        None => there.clone(),
                    };
                    if there.is_empty() {
                        continue;
                    }
                    let with = need.extras.iter().map(|e| Some(e.as_str()));
                    for extra in std::iter::once(None).chain(with) {
                        let n = match extra {
                            None if self.root[i] && !self.through => continue,
                            None => i,
                            Some(e) => {
                                let next = self.nodes.len();
                                let n = *self.with_extra.entry((i, e)).or_insert(next);
                                if n == next {
                                    self.nodes.push((i, extra));
                                }
                                n
                            }
                        };
                        if out.at.len() <= n {
                            out.at.resize(self.nodes.len(), None);
                            todo.resize(self.nodes.len(), None);
                        }
                        let new = match &out.at[n] {
                            Some(had) => there.without(had),
                            None => there.clone(),
                        };
                        if new.is_empty() {
                            continue;
                        }
                        let add = |s: &mut Option<Set>| {
                            *s = Some(s.as_ref().map_or_else(|| new.clone(), |s| s.or(&new)));
                        };
                        add(&mut out.at[n]);
                        if todo[n].is_none() {
                            queue.push_back(n);
                        }
                        add(&mut todo[n]);
                    }
                }
            }
            from = queue.pop_front();
            if from.is_none() {
                return out;
            }
        }
    }

    /// The names of [`Self::choosy`].
    fn find_choosy(&mut self) {
        self.budget = self.size * 64 + (1 << 14);
        let pkgs = self.pkgs;
        let mut asked_by: HashMap<&str, Vec<&'p str>> = HashMap::new();
        let mut queue: Vec<&'p str> = Vec::new();
        for p in pkgs {
            step(1 + p.deps.len());
            for need in &p.deps {
                if self.cut {
                    return;
                }
                asked_by.entry(&need.name).or_default().push(&p.name);
                if self.meant(need).len() < self.entries(&need.name).len() {
                    queue.push(&p.name);
                }
            }
        }
        while let Some(name) = queue.pop() {
            if self.choosy.insert(name) {
                queue.extend(asked_by.remove(name).into_iter().flatten());
            }
        }
    }

    /// Without markers, versions and what an extra turns on: whether there is
    /// any way from `first` to each entry.
    fn wide(&self, first: &[&'p Need]) -> Vec<bool> {
        let mut seen: HashSet<&str> = HashSet::new();
        let mut queue: Vec<&str> = first.iter().map(|n| n.name.as_str()).collect();
        while let Some(name) = queue.pop() {
            if !seen.insert(name) {
                continue;
            }
            for i in self.entries(name).iter().filter(|i| !self.root[**i]) {
                let p = &self.pkgs[*i];
                let extra = p.optional.iter().flat_map(|(_, needs)| needs);
                let all = p.deps.iter().chain(extra);
                queue.extend(all.map(|n| n.name.as_str()));
                step(1 + p.deps.len());
            }
        }
        let entries = self.pkgs.iter().zip(self.root);
        entries
            .map(|(p, root)| !root && seen.contains(p.name.as_str()))
            .collect()
    }

    /// Of `found` the entries that `first` names, on whatever environment, and
    /// what these bring along.
    fn named(&mut self, first: &[&'p Need], found: &Reached<'p>) -> Vec<bool> {
        let mut seen = vec![false; self.pkgs.len()];
        let mut todo: Vec<&'p Need> = first.to_vec();
        let pkgs = self.pkgs;
        while let Some(need) = todo.pop() {
            for &i in self.meant(need).iter().filter(|i| found.has(**i)) {
                if !std::mem::replace(&mut seen[i], true) {
                    step(1 + pkgs[i].deps.len());
                    todo.extend(&pkgs[i].deps);
                }
            }
        }
        seen
    }

    /// Of `found`, where each entry is that the names in `first` lead to by the
    /// names of what they need, whatever the markers and versions of that.
    fn brought(&mut self, first: &[&'p Need], found: &Reached<'p>) -> Vec<Set> {
        let mut at = vec![self.envs.none(); self.pkgs.len()];
        let mut todo: Vec<(&'p str, Set)> = Vec::new();
        todo.extend(first.iter().map(|n| (n.name.as_str(), self.envs.all())));
        let pkgs = self.pkgs;
        self.budget = self.size * 64 + (1 << 14);
        while let Some((name, from)) = todo.pop() {
            for &i in self.entries(name) {
                let Some(there) = found.set(i) else { continue };
                let new = from.and(there).without(&at[i]);
                if new.is_empty() {
                    continue;
                }
                if !self.spend(1 + pkgs[i].deps.len()) {
                    return at;
                }
                at[i] = at[i].or(&new);
                todo.extend(pkgs[i].deps.iter().map(|d| (d.name.as_str(), new.clone())));
            }
        }
        at
    }

    /// Which of several versions Poetry installs with `first` where its
    /// lockfile does not say. What has to be there refuses some; of the others
    /// it takes the highest, unless one of those refuses another one. Which it
    /// takes then depends on the order in which it looks at them.
    fn chosen(&mut self, first: &[&'p Need], extras: &Extras<'_>) -> Choice {
        let of: Vec<usize> = self.pkgs.iter().map(|p| p.python).collect();
        let mut left: Vec<Set> = of
            .into_iter()
            .map(|python| self.envs.met(python, extras).may.clone())
            .collect();
        let several = self.by_name.iter().filter(|(_, all)| all.len() > 1);
        let mut several: Vec<(&str, &'p [usize])> =
            several.map(|(name, all)| (*name, all.as_slice())).collect();
        several.sort_unstable();
        let mut firm = Vec::new();
        let mut alone: Vec<Set> = Vec::new();
        // What is there whatever is not known.
        let mut known: Option<Vec<Option<Set>>> = None;
        let mut doubt = self.envs.none();
        for _ in 0..MAX_ROUNDS {
            // Where only one is left it is there.
            let mut only = left.clone();
            for (_, all) in &several {
                let (mut one, mut two) = (self.envs.none(), self.envs.none());
                for i in *all {
                    two = two.or(&one.and(&left[*i]));
                    one = one.or(&left[*i]);
                }
                for i in *all {
                    only[*i] = left[*i].without(&two);
                }
            }
            let found = self.reach(first, extras, Some(&only));
            alone = only;
            let Some(refused) = self.refused(&found) else {
                return self.open();
            };
            let mut changed = false;
            for (i, refused) in refused {
                changed |= !left[i].and(&refused).is_empty();
                left[i] = left[i].without(&refused);
            }
            match self.leave_out_unmet(&several, &mut left, extras) {
                Some(more) => changed |= more,
                None => return self.open(),
            }
            doubt = found.doubt.map_or(doubt.clone(), |d| d.or(&doubt));
            known.get_or_insert_with(|| found.at.clone());
            firm = found.at;
            if !changed {
                break;
            }
        }
        let known = known.unwrap_or_default();
        for (i, firm) in firm.iter_mut().enumerate() {
            let Some(firm) = firm else { continue };
            *firm = firm.without(&doubt);
            if let Some(Some(known)) = known.get(i) {
                *firm = firm.or(known);
            }
        }
        let mut rest = left.clone();
        let mut open = self.envs.none();
        let mut rounds = 0..MAX_ROUNDS;
        let (highest, found) = loop {
            if rounds.next().is_none() {
                return self.open();
            }
            let mut highest = rest.clone();
            for (_, all) in &several {
                self.keep_highest(all, &mut highest, &mut open);
            }
            let found = self.reach(first, extras, Some(&highest));
            let Some(refused) = self.refused(&found) else {
                return self.open();
            };
            let mut changed = false;
            if let Some(doubt) = &found.doubt {
                open = open.or(doubt);
            }
            for (i, refused) in refused {
                let refused = refused.and(&highest[i]);
                let taken = found.set(i).map(|s| s.and(&refused));
                let taken = taken.unwrap_or_else(|| self.envs.none());
                // It was taken for something else, or nothing takes it.
                open = open.or(&taken);
                let never = refused.without(&taken);
                changed |= !never.is_empty();
                rest[i] = rest[i].without(&never);
            }
            if !changed {
                break (highest, found);
            }
        };
        for (name, asked) in &found.asked {
            // Where none is left the lockfile is not for this project.
            let any = self
                .entries(name)
                .iter()
                .fold(self.envs.none(), |all, i| all.or(&left[*i]));
            for (need, there) in asked {
                let there = match self.unfit.contains(&std::ptr::from_ref(*need)) {
                    true => there.clone(),
                    false => there.without(&any),
                };
                open = open.or(&there);
            }
        }
        let allowed = highest.iter().map(|s| s.or(&open)).collect();
        Choice {
            allowed,
            open,
            firm,
            alone,
            left,
        }
    }

    /// Of several entries of a name, one that needs what none of the entries in
    /// `left` is cannot be there: take it out of `left`, and say whether there
    /// was any. `None` when no steps are left.
    fn leave_out_unmet(
        &mut self,
        several: &[(&str, &'p [usize])],
        left: &mut [Set],
        extras: &Extras<'_>,
    ) -> Option<bool> {
        let pkgs = self.pkgs;
        let mut changed = false;
        for &i in several.iter().flat_map(|(_, all)| *all) {
            for need in pkgs[i].deps.iter().filter(|d| !d.optional) {
                let meant = self.meant(need);
                if meant.is_empty() {
                    continue;
                }
                let cost = self.envs.cost(need.when, extras);
                if !self.spend(1 + meant.len() + cost) {
                    return None;
                }
                let any = meant
                    .iter()
                    .fold(self.envs.none(), |all, i| all.or(&left[*i]));
                let sure = &self.envs.met(need.when, extras).sure;
                let unmet = left[i].and(sure).without(&any);
                if !unmet.is_empty() {
                    left[i] = left[i].without(&unmet);
                    changed = true;
                }
            }
        }
        Some(changed)
    }

    /// Leave of the entries `all` of one name in `of` the highest version for
    /// each environment. Where one is not understood that is `open`.
    fn keep_highest(&self, all: &[usize], of: &mut [Set], open: &mut Set) {
        let version = |i: usize| {
            let v = self.pkgs[i].version.as_deref();
            v.and_then(|v| Version::parse(Ecosystem::Pypi, v))
        };
        let mut order: Vec<_> = all.iter().map(|i| (*i, version(*i))).collect();
        let known = order.iter().all(|(_, v)| v.is_some());
        order.sort_by(|a, b| b.1.partial_cmp(&a.1).unwrap_or(std::cmp::Ordering::Equal));
        let mut higher = self.envs.none();
        for (i, _) in order {
            let all = of[i].clone();
            if !known {
                *open = open.or(&all.and(&higher));
            }
            of[i] = all.without(&higher);
            higher = higher.or(&all);
        }
    }

    /// Any version may be there.
    fn open(&self) -> Choice {
        Choice {
            allowed: vec![self.envs.all(); self.pkgs.len()],
            open: self.envs.all(),
            firm: Vec::new(),
            alone: vec![self.envs.none(); self.pkgs.len()],
            left: vec![self.envs.all(); self.pkgs.len()],
        }
    }

    /// The entries that something which was found does not take, and where;
    /// `None` when no steps are left.
    fn refused(&mut self, found: &Reached<'p>) -> Option<Vec<(usize, Set)>> {
        let mut out: HashMap<usize, Set> = HashMap::new();
        for (name, asked) in &found.asked {
            let all = self.entries(name);
            for (need, there) in asked {
                let meant = self.meant(need);
                if !self.spend(all.len()) {
                    return None;
                }
                // Both are in order.
                for i in all.iter().filter(|i| meant.binary_search(i).is_err()) {
                    let refused = out.entry(*i).or_insert_with(|| self.envs.none());
                    *refused = refused.or(there);
                }
            }
        }
        (!self.cut).then(|| out.into_iter().collect())
    }
}

/// Which of several versions are there.
struct Choice {
    /// Where each entry may be.
    allowed: Vec<Set>,
    /// Where that is not certain.
    open: Set,
    /// Where an entry is there whichever versions are chosen.
    firm: Vec<Option<Set>>,
    /// Where an entry is the only one of its name that can be there.
    alone: Vec<Set>,
    /// Where nothing that is there for certain refuses it.
    left: Vec<Set>,
}

impl Choice {
    /// Whether the entry `i` is there for certain in one of the environments
    /// `at` where it was found. `firm` is what comes along whichever versions
    /// are chosen.
    fn is_certain(&self, envs: &Envs, i: usize, at: &Set, firm: &Reached<'_>) -> bool {
        let mut sure = at.without(&self.open);
        let known = self.firm.get(i).and_then(Option::as_ref);
        if let (Some(known), Some(firm)) = (known, firm.set(i)) {
            sure = sure.or(&known.and(at).and(firm));
        }
        !sure.is_empty() && envs.told_in(&sure) == Told::Always
    }
}

/// The extras as Poetry reads them in the needs of a package: an extra that is
/// asked for turns a need on by its name, and the marker says no more of it.
fn of_poetry<'t>() -> Extras<'t> {
    Extras {
        id: usize::MAX - 1,
        on: Vec::new(),
        off: Rc::default(),
        rest: Some(true),
    }
}

/// What each of `pkgs` is there for, and whether a search was cut short.
/// `root` marks the entries of the project itself, and `conflicts` are the
/// extras and groups of which only one can be there.
pub(crate) fn uses<'p>(
    pkgs: &'p [Entry],
    by_name: &'p HashMap<&'p str, Vec<usize>>,
    root: &'p [bool],
    starts: &[Start<'p>],
    envs: Envs,
    conflicts: &[Vec<String>],
    poetry: bool,
) -> (Vec<Use>, bool) {
    let size = pkgs.len() + pkgs.iter().map(|p| p.deps.len()).sum::<usize>();
    let mut search = Search {
        pkgs,
        by_name,
        root,
        through: false,
        envs,
        size,
        nodes: (0..pkgs.len()).map(|i| (i, None)).collect(),
        with_extra: HashMap::new(),
        meant: HashMap::new(),
        unfit: HashSet::new(),
        choosy: HashSet::new(),
        budget: 0,
        total: size * 512 + (1 << 20),
        cut: false,
    };
    let mut scopes: Vec<Scopes> = vec![Scopes::new(); pkgs.len()];
    let mut never = vec![false; pkgs.len()];
    if poetry {
        search.find_choosy();
        never = uses_of_poetry(&mut search, starts, &mut scopes);
    } else {
        uses_of_uv(&mut search, starts, conflicts, &mut scopes);
    }
    let of_kind = |kind: Scope| -> Vec<&'p Need> {
        let of = starts.iter().filter(|s| kind_of(s.scope) == kind);
        of.flat_map(|s| s.needs.iter().copied()).collect()
    };
    let kinds: BTreeSet<Scope> = starts.iter().map(|s| kind_of(s.scope)).collect();
    if search.cut {
        // What was found stands, and all that may be there is added.
        for &kind in &kinds {
            let there = search.wide(&of_kind(kind));
            for i in (0..pkgs.len()).filter(|i| there[*i] && says(&pkgs[*i], kind)) {
                scopes[i].entry(kind).or_insert(Certainty::Open);
            }
        }
    }
    for s in &mut scopes {
        // One row for what the project needs itself.
        if s.contains_key(&Scope::Compile) {
            s.remove(&Scope::Runtime);
        }
    }
    let every: Vec<&Need> = kinds.iter().flat_map(|k| of_kind(*k)).collect();
    let mut a_way: Option<Vec<bool>> = None;
    let mut out = Vec::with_capacity(pkgs.len());
    for (i, found) in scopes.into_iter().enumerate() {
        out.push(if !found.is_empty() {
            Use::In(found)
        } else if never[i] {
            Use::Nowhere(Scope::Optional)
        } else if pkgs[i].groups != Groups::Unsaid
            || a_way.get_or_insert_with(|| search.wide(&every))[i]
        {
            Use::Nowhere(Scope::Dev)
        } else {
            Use::Unknown
        });
    }
    (out, search.cut)
}

/// Whether what the lockfile says of the groups of `p` leaves `kind` open.
fn says(p: &Entry, kind: Scope) -> bool {
    let main = matches!(kind, Scope::Runtime | Scope::Optional);
    match &p.groups {
        Groups::Unsaid => true,
        Groups::Category(of_main) => *of_main || !main,
        Groups::Said(all) if main => all.iter().any(|(g, _)| g == MAIN),
        Groups::Said(all) => all.iter().any(|(g, _)| g != MAIN && group_scope(g) == kind),
    }
}

/// Mark what the project itself asks for at run time.
fn mark_direct<'p>(
    search: &mut Search<'p>,
    starts: &[Start<'p>],
    extras: &Extras<'_>,
    found: &Reached<'p>,
    scopes: &mut [Scopes],
) {
    let own = starts.iter().filter(|s| s.own && s.scope == Scope::Compile);
    for need in own.flat_map(|s| &s.needs) {
        let met = search.envs.met(need.when, extras);
        for i in search.meant(need).iter().copied() {
            let there = found.set(i).is_some_and(|s| !s.and(&met.may).is_empty());
            if there && let Some(certain) = scopes[i].get(&Scope::Runtime).copied() {
                scopes[i].insert(Scope::Compile, certain);
            }
        }
    }
}

fn uses_of_uv<'p>(
    search: &mut Search<'p>,
    starts: &[Start<'p>],
    conflicts: &[Vec<String>],
    scopes: &mut [Scopes],
) {
    let (mut apart, mut together): (Vec<(&Start<'p>, &str)>, Vec<&Start<'p>>) = Default::default();
    for s in starts {
        match s.item.as_deref().filter(|i| search.envs.has_extra(i)) {
            Some(item) => apart.push((s, item)),
            None => together.push(s),
        }
    }
    if apart.len() > MAX_CONFLICTS {
        // Any of them may be there.
        together.extend(apart.drain(..).map(|(s, _)| s));
    }
    let off = apart.iter().map(|(_, item)| item.to_string());
    let off: Rc<HashSet<String>> = Rc::new(off.collect());
    let kinds: BTreeSet<Scope> = starts.iter().map(|s| kind_of(s.scope)).collect();
    let needs = |of: &[&Start<'p>], kind: Scope| -> Vec<&'p Need> {
        let of = of.iter().filter(|s| kind_of(s.scope) == kind);
        of.flat_map(|s| s.needs.iter().copied()).collect()
    };
    let none = Extras {
        id: 0,
        on: Vec::new(),
        off: off.clone(),
        rest: None,
    };
    let of_group = |kind: Scope| matches!(kind, Scope::Test | Scope::Dev);
    for &kind in &kinds {
        search.through = of_group(kind);
        let found = search.reach(&needs(&together, kind), &none, None);
        mark(&search.envs, &found, kind, scopes);
        if kind == Scope::Runtime {
            mark_direct(search, starts, &none, &found, scopes);
        }
    }
    search.through = false;
    let run = needs(&together, Scope::Runtime);
    for (k, (start, item)) in apart.iter().enumerate() {
        let on = Extras {
            id: k + 1,
            on: vec![item],
            ..none.clone()
        };
        let kind = kind_of(start.scope);
        search.through = of_group(kind);
        let found = search.reach(&start.needs, &on, None);
        search.through = false;
        mark(&search.envs, &found, kind, scopes);
        // What the project needs can have another version beside it.
        let beside = search.reach(&run, &on, None);
        for (i, s) in scopes.iter_mut().enumerate() {
            if let Some(there) = beside.set(i)
                && !s.contains_key(&Scope::Runtime)
            {
                add(s, kind, how_in(&search.envs, there));
            }
        }
    }
    // What is there only with two of them, of different sets.
    let mut id = apart.len();
    for (k, (start, item)) in apart.iter().enumerate() {
        for (second, other) in &apart[k + 1..] {
            let one_of =
                |set: &Vec<String>| [item, other].iter().all(|i| set.iter().any(|s| s == *i));
            if conflicts.iter().any(one_of) || !scopes.iter().any(BTreeMap::is_empty) {
                continue;
            }
            id += 1;
            let on = Extras {
                id,
                on: vec![item, other],
                ..none.clone()
            };
            let mut all = needs(&together, Scope::Runtime);
            all.extend(start.needs.iter().chain(&second.needs));
            let found = search.reach(&all, &on, None);
            for (i, s) in scopes.iter_mut().enumerate() {
                if let Some(there) = found.set(i).filter(|_| s.is_empty()) {
                    s.insert(kind_of(start.scope), how_in(&search.envs, there));
                }
            }
        }
    }
}

/// Add `scope` to each entry that was found, and how certain it is that it is
/// there.
fn mark(envs: &Envs, found: &Reached<'_>, scope: Scope, scopes: &mut [Scopes]) {
    for (i, s) in scopes.iter_mut().enumerate() {
        if let Some(there) = found.set(i) {
            add(s, scope, how_in(envs, there));
        }
    }
}

/// Add `scope` to each entry that was found, where that is not certain.
fn open(found: &Reached<'_>, scope: Scope, scopes: &mut [Scopes]) {
    for (i, s) in scopes.iter_mut().enumerate() {
        if found.has(i) {
            add(s, scope, Certainty::Open);
        }
    }
}

fn add(scopes: &mut Scopes, scope: Scope, how: Certainty) {
    let had = scopes.entry(scope).or_insert(how);
    *had = how.max(*had);
}

/// One way in which Poetry installs a project.
struct Way<'p> {
    /// What is looked at.
    from: Vec<&'p Need>,
    /// All that has a say in the versions. For a lockfile without groups that is
    /// also what is optional and was not asked for, but for a marker that names
    /// an extra: Poetry 2 looks at it and Poetry 1 does not. An entry is there
    /// for certain when it is for both.
    with: Vec<Vec<&'p Need>>,
    /// Whether an entry that is there in this way is there for its scope.
    /// Otherwise it may be, with more than the scope itself.
    decides: bool,
}

/// What a project of Poetry asks for.
struct Wanted<'p> {
    run: Vec<&'p Need>,
    /// By extra.
    extras: Vec<Vec<&'p Need>>,
    /// Optional, and of no extra.
    lone: Vec<&'p Need>,
    /// What is optional, and that without a marker that names an extra.
    optional: Vec<&'p Need>,
    plain: Vec<&'p Need>,
    groups: Vec<(Scope, Vec<&'p Need>)>,
}

/// The needs of all of `of`, each once.
fn all_of<'p>(of: &[&[&'p Need]]) -> Vec<&'p Need> {
    let mut seen: HashSet<*const Need> = HashSet::new();
    let all = of.iter().flat_map(|n| n.iter().copied());
    all.filter(|n| seen.insert(std::ptr::from_ref(*n)))
        .collect()
}

impl<'p> Wanted<'p> {
    fn of(starts: &[Start<'p>], envs: &Envs) -> Self {
        let mut out = Wanted {
            run: Vec::new(),
            extras: Vec::new(),
            lone: Vec::new(),
            optional: Vec::new(),
            plain: Vec::new(),
            groups: Vec::new(),
        };
        let mut extras: BTreeMap<&str, Vec<&Need>> = BTreeMap::new();
        let mut groups: BTreeMap<(Scope, Option<&str>), Vec<&Need>> = BTreeMap::new();
        for s in starts {
            let needs = s.needs.iter().copied();
            match (kind_of(s.scope), &s.extras) {
                (Scope::Runtime, _) => out.run.extend(needs),
                (Scope::Optional, Some(of)) if of.is_empty() => out.lone.extend(needs),
                (Scope::Optional, of) => {
                    let unsaid = [String::new()];
                    for e in of.as_deref().unwrap_or(&unsaid) {
                        let e = of.iter().flatten().find(|o| *o == e);
                        let of = extras.entry(e.map_or("", String::as_str)).or_default();
                        of.extend(needs.clone());
                    }
                }
                (kind, _) => {
                    let of = groups.entry((kind, s.group.as_deref())).or_default();
                    of.extend(needs);
                }
            }
        }
        out.extras = extras.into_values().collect();
        out.groups = groups.into_iter().map(|((k, _), n)| (k, n)).collect();
        let mut optional: Vec<&[&Need]> = out.extras.iter().map(Vec::as_slice).collect();
        optional.push(&out.lone);
        out.optional = all_of(&optional);
        let plain = out.optional.iter().filter(|n| !envs.names_extra(n.when));
        out.plain = plain.copied().collect();
        out
    }

    /// Whether the extras that are asked for have a say in the versions.
    fn extras_count(&self) -> bool {
        self.plain.len() < self.optional.len()
    }

    /// The ways to what is there for `kind`; with `several` also those that
    /// change only which version is.
    fn ways(&self, kind: Scope, several: bool) -> Vec<Way<'p>> {
        // For both versions of Poetry.
        let both = |needs: &[&'p Need]| {
            let mut all = vec![all_of(&[&self.run, needs, &self.optional])];
            if self.extras_count() {
                all.push(all_of(&[&self.run, needs, &self.plain]));
            }
            all
        };
        let way = |from: &[&'p Need], with: Vec<Vec<&'p Need>>, decides: bool| Way {
            from: from.to_vec(),
            with,
            decides,
        };
        let groups: Vec<&[&Need]> = self.groups.iter().map(|(_, n)| n.as_slice()).collect();
        let every = all_of(&groups);
        let few = self.groups.len() <= MAX_CONFLICTS && self.extras.len() <= MAX_CONFLICTS;
        let mut out = Vec::new();
        match kind {
            Scope::Runtime => {
                out.push(way(&self.run, both(&[]), true));
                if several && few {
                    for e in self.extras.iter().filter(|_| self.extras_count()) {
                        let with = all_of(&[&self.run, e, &self.plain]);
                        out.push(way(&self.run, vec![with], false));
                    }
                    for g in &groups {
                        out.push(way(&self.run, both(g), false));
                    }
                }
                if several && !every.is_empty() {
                    out.push(way(&self.run, both(&every), false));
                }
            }
            Scope::Optional => {
                let extras: Vec<&[&Need]> = self.extras.iter().map(Vec::as_slice).collect();
                let from = all_of(&extras);
                let with = all_of(&[&self.run, &self.optional]);
                out.push(way(&from, vec![with.clone()], true));
                if several && few {
                    for e in extras.iter().filter(|_| self.extras_count()) {
                        let with = all_of(&[&self.run, e, &self.plain]);
                        out.push(way(e, vec![with], false));
                    }
                    for g in &groups {
                        out.push(way(&from, vec![all_of(&[&with, g])], false));
                    }
                }
                if several && !every.is_empty() {
                    out.push(way(&from, vec![all_of(&[&with, &every])], false));
                }
            }
            _ => {
                let own = self.groups.iter().filter(|(k, _)| *k == kind);
                let own: Vec<&[&Need]> = own.map(|(_, n)| n.as_slice()).collect();
                if several && few {
                    for g in &own {
                        out.push(way(g, vec![g.to_vec()], true));
                        out.push(way(g, both(g), true));
                    }
                }
                out.push(way(&all_of(&own), both(&every), true));
            }
        }
        out
    }

    /// Whether [`Self::ways`] leaves out a way to install some of the extras
    /// and groups together.
    fn has_more(&self) -> bool {
        let extras = if self.extras_count() {
            self.extras.len()
        } else {
            0
        };
        extras + self.groups.len() > 2
    }
}

/// The names of what the needs `from` bring along whichever of the entries of a
/// name is there. For the packages of an extra Poetry 1 goes from name to name,
/// and looks at one entry of each alone.
fn by_every_entry<'p>(search: &Search<'p>, from: &[&'p Need]) -> HashSet<&'p str> {
    let mut seen: HashSet<&str> = HashSet::new();
    let mut queue: Vec<&str> = from.iter().map(|n| n.name.as_str()).collect();
    while let Some(name) = queue.pop() {
        if !seen.insert(name) {
            continue;
        }
        let needs = |i: &usize| -> HashSet<&'p str> {
            let deps = &search.pkgs[*i].deps;
            step(1 + deps.len());
            deps.iter().map(|d| d.name.as_str()).collect()
        };
        let all = search.entries(name).iter().map(needs);
        let all = all.reduce(|a, b| a.intersection(&b).copied().collect());
        queue.extend(all.into_iter().flatten());
    }
    seen
}

/// Mark what is there for each scope. The answer has the entries that only an
/// optional package brings which no extra has: no Poetry installs these for a
/// lockfile without groups.
fn uses_of_poetry<'p>(
    search: &mut Search<'p>,
    starts: &[Start<'p>],
    scopes: &mut [Scopes],
) -> Vec<bool> {
    let pkgs = search.pkgs;
    let extras = of_poetry();
    // The extras of the project itself, in the marker of an entry.
    let own = |id: usize, rest: Option<bool>| Extras {
        id,
        on: Vec::new(),
        off: Rc::default(),
        rest,
    };
    let (without, with) = (own(0, Some(false)), own(1, None));
    // Where the lockfile has an entry for a scope.
    let allowed = |search: &mut Search<'p>, kind: Scope| -> Vec<Set> {
        let mut all = Vec::with_capacity(pkgs.len());
        for p in pkgs {
            all.push(match &p.groups {
                _ if !says(p, kind) => search.envs.none(),
                Groups::Unsaid | Groups::Category(_) => search.envs.all(),
                Groups::Said(groups) => {
                    let main = matches!(kind, Scope::Runtime | Scope::Optional);
                    let extras = if kind == Scope::Optional {
                        &with
                    } else {
                        &without
                    };
                    let mut there = search.envs.none();
                    for (g, when) in groups {
                        if (g == MAIN) == main && (main || group_scope(g) == kind) {
                            there = there.or(&search.envs.met(*when, extras).may);
                        }
                    }
                    there
                }
            });
        }
        all
    };
    let wanted = Wanted::of(starts, &search.envs);
    let said = |p: &Entry| matches!(p.groups, Groups::Said(_));
    let plain = |i: &usize| !said(&pkgs[*i]);
    let mut names = search.by_name.values();
    let several = names.any(|all| all.len() > 1 && all.iter().any(plain));
    let of_extras = all_of(&wanted.extras.iter().map(Vec::as_slice).collect::<Vec<_>>());
    let by_every = by_every_entry(search, &of_extras);
    let by_any: HashSet<&str> = {
        let there = search.wide(&of_extras);
        let all = pkgs.iter().zip(there).filter(|(_, there)| *there);
        all.map(|(p, _)| p.name.as_str()).collect()
    };
    let mut chosen: HashMap<Vec<*const Need>, Rc<Choice>> = HashMap::new();
    let mut choose = |search: &mut Search<'p>, with: &[&'p Need]| -> Rc<Choice> {
        let mut key: Vec<_> = with.iter().map(|n| std::ptr::from_ref(*n)).collect();
        key.sort_unstable();
        let known = chosen.entry(key);
        known
            .or_insert_with(|| Rc::new(search.chosen(with, &extras)))
            .clone()
    };
    let within = |of: &[Set], there: &[Set]| -> Vec<Set> {
        let both = of.iter().zip(there);
        both.map(|(a, b)| a.and(b)).collect()
    };
    let mut never = vec![false; pkgs.len()];
    // Whether anything that is asked for names an entry or what brings it.
    let every: Vec<&Need> = starts.iter().flat_map(|s| s.needs.clone()).collect();
    let mut a_way: Option<Vec<bool>> = None;
    for kind in [Scope::Runtime, Scope::Optional, Scope::Test, Scope::Dev] {
        let there = allowed(search, kind);
        for way in wanted.ways(kind, several) {
            if !several {
                let found = search.reach(&way.from, &extras, Some(&there));
                mark(&search.envs, &found, kind, scopes);
                if kind == Scope::Runtime {
                    mark_direct(search, starts, &extras, &found, scopes);
                }
                continue;
            }
            let mut here: Vec<Option<Certainty>> = vec![None; pkgs.len()];
            let mut all = Vec::with_capacity(way.with.len());
            for with in &way.with {
                let choice = choose(search, with);
                let both = within(&choice.allowed, &there);
                let found = search.reach(&way.from, &extras, Some(&both));
                let alone = within(&choice.alone, &there);
                let firm = search.reach(&way.from, &extras, Some(&alone));
                all.push((found, choice, firm));
            }
            for (i, here) in here.iter_mut().enumerate() {
                let is = |(found, choice, firm): &(Reached<'p>, Rc<Choice>, Reached<'p>)| {
                    Some(choice.is_certain(&search.envs, i, found.set(i)?, firm))
                };
                if all.iter().any(|a| is(a).is_some()) {
                    let certain = way.decides && all.iter().all(|a| is(a) == Some(true));
                    *here = Some(match certain {
                        true => Certainty::Certain,
                        false => Certainty::Open,
                    });
                }
            }
            for (i, (s, here)) in scopes.iter_mut().zip(here).enumerate() {
                let every = by_every.contains(pkgs[i].name.as_str());
                let one = kind == Scope::Optional && !every;
                if let Some(how) = here {
                    add(s, kind, if one { Certainty::Open } else { how });
                }
            }
            if kind == Scope::Runtime {
                for (found, ..) in &all {
                    mark_direct(search, starts, &extras, found, scopes);
                }
            }
        }
        if several && wanted.has_more() {
            // With some of the extras and groups each may be there that what is
            // looked at does not refuse itself.
            let mut from: Vec<Vec<&Need>> = match kind {
                Scope::Runtime => vec![wanted.run.clone()],
                Scope::Optional => wanted.extras.clone(),
                _ => {
                    let own = wanted.groups.iter().filter(|(k, _)| *k == kind);
                    own.map(|(_, needs)| needs.clone()).collect()
                }
            };
            if from.len() > MAX_CONFLICTS {
                // All that may be there with one of them.
                let every: Vec<&[&Need]> = from.iter().map(Vec::as_slice).collect();
                let every = all_of(&every);
                let found = search.reach(&every, &extras, Some(&there));
                open(&found, kind, scopes);
                from.clear();
            }
            for from in from {
                let left = within(&choose(search, &from).left, &there);
                let found = search.reach(&from, &extras, Some(&left));
                open(&found, kind, scopes);
                if kind == Scope::Runtime {
                    mark_direct(search, starts, &extras, &found, scopes);
                }
            }
        }
        if kind != Scope::Optional && !wanted.optional.is_empty() && !pkgs.iter().any(said) {
            // Poetry takes an entry for one that is not optional when the project
            // or a group names it too, also under a marker that is not met. What
            // is optional alone is installed there then, with what it needs.
            let own = match kind {
                Scope::Runtime => wanted.run.clone(),
                _ => {
                    let own = wanted.groups.iter().filter(|(k, _)| *k == kind);
                    all_of(&own.map(|(_, n)| n.as_slice()).collect::<Vec<_>>())
                }
            };
            let there = match several {
                true => {
                    let with = all_of(&[&wanted.run, &own, &wanted.optional]);
                    within(&choose(search, &with).allowed, &there)
                }
                false => there.clone(),
            };
            let found = search.reach(&wanted.optional, &extras, Some(&there));
            let named = search.named(&own, &found);
            for (s, _) in scopes.iter_mut().zip(named).filter(|(_, named)| *named) {
                add(s, kind, Certainty::Open);
            }
        }
        if kind == Scope::Optional && !pkgs.iter().any(said) {
            // What an extra brings goes by names, and an entry that is there for
            // another optional package is installed with it.
            let with = all_of(&[&wanted.run, &wanted.optional]);
            let there = match several {
                true => within(&choose(search, &with).allowed, &there),
                false => there.clone(),
            };
            let found = search.reach(&with, &extras, Some(&there));
            let named = search.brought(&of_extras, &found);
            for (i, s) in scopes.iter_mut().enumerate() {
                let name = pkgs[i].name.as_str();
                if !pkgs[i].extra || s.contains_key(&kind) || !found.has(i) {
                    continue;
                }
                let how = match (by_every.contains(name), !named[i].is_empty()) {
                    _ if several && by_any.contains(name) => Certainty::Open,
                    (true, true) => how_in(&search.envs, &named[i]),
                    // Poetry 1.8 also follows what is not there.
                    (true, false) => Certainty::ByTool,
                    (false, _) => continue,
                };
                add(s, kind, how);
            }
        }
        if kind == Scope::Optional && !wanted.lone.is_empty() {
            let found = search.reach(&wanted.lone, &extras, None);
            for (i, never) in never.iter_mut().enumerate() {
                *never = found.has(i);
            }
        }
        // What the project or something optional names, or what these bring. The
        // lockfile can have it for the project itself without a marker, where
        // only an extra leads to it, or no environment.
        let named = match kind == Scope::Runtime && pkgs.iter().any(said) {
            true => search.wide(&all_of(&[&wanted.run, &wanted.optional])),
            false => vec![false; pkgs.len()],
        };
        // The lockfile knows better than what was found.
        for (i, p) in pkgs.iter().enumerate() {
            let run = scopes[i].contains_key(&Scope::Runtime);
            let missing = !scopes[i].contains_key(&kind) && !there[i].is_empty();
            let add = match &p.groups {
                Groups::Unsaid => {
                    p.extra
                        && kind == Scope::Optional
                        && scopes[i].is_empty()
                        && !a_way.get_or_insert_with(|| search.wide(&every))[i]
                }
                Groups::Said(_) => missing && !(kind == Scope::Optional && run),
                Groups::Category(main) => {
                    let none = scopes[i].is_empty() && !never[i];
                    let run = kind == Scope::Runtime;
                    missing && none && (kind == Scope::Dev || *main && !(run && p.extra))
                }
            };
            // A Poetry that goes by the groups in the lockfile installs it, from
            // version 2.3 on. One that chooses the versions again does not,
            // unless something needs it that is not known here.
            let how = match (p.extra || named[i]) && kind == Scope::Runtime {
                true => Certainty::ByTool,
                false => Certainty::Certain,
            };
            if add {
                scopes[i].insert(kind, how);
            }
        }
    }
    never
}
